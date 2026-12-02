import AVFoundation
import CoreMedia
import CoreVideo
import Darwin
import Foundation
import XCTest
import AudioToolbox
@testable import ProctoringMacCapture

private final class EventBox: @unchecked Sendable {
    private let lock = NSLock()
    private var storage: [SegmentRecorderEvent] = []
    private var coverageGapCount = 0

    @discardableResult
    func append(_ event: SegmentRecorderEvent) -> Int {
        lock.lock()
        storage.append(event)
        if case .coverageGap = event { coverageGapCount += 1 }
        let gapOrdinal = coverageGapCount
        lock.unlock()
        return gapOrdinal
    }

    func snapshot() -> [SegmentRecorderEvent] {
        lock.lock()
        defer { lock.unlock() }
        return storage
    }
}

final class SegmentRecorderTests: XCTestCase {
    func testSampleIntervalEndSaturatesInsteadOfWrapping() {
        XCTAssertEqual(sampleIntervalEnd(startNanoseconds: 10, durationNanoseconds: 0), 11)
        XCTAssertEqual(sampleIntervalEnd(startNanoseconds: UInt64.max - 5, durationNanoseconds: 10), UInt64.max)
    }

    func testDroppedSampleCoverageIncludesLossBeforeFirstAcceptedSample() {
        XCTAssertEqual(
            droppedSampleCoverageRange(
                lastAcceptedEndNanoseconds: 100,
                firstDroppedTimestampNanoseconds: 120,
                resumedAtNanoseconds: 150
            ),
            100..<150
        )
        XCTAssertEqual(
            droppedSampleCoverageRange(
                lastAcceptedEndNanoseconds: nil,
                firstDroppedTimestampNanoseconds: 120,
                resumedAtNanoseconds: 150
            ),
            120..<150
        )
        XCTAssertNil(droppedSampleCoverageRange(
            lastAcceptedEndNanoseconds: nil,
            firstDroppedTimestampNanoseconds: 120,
            resumedAtNanoseconds: 120
        ))
    }

    func testRepeatedCoverageEventsTrimPreviouslyReportedGapIntervals() {
        XCTAssertEqual(
            unreportedCoverageGapRange(
                startNanoseconds: 100,
                endNanoseconds: 200,
                lastReportedEndNanoseconds: 150
            ),
            150..<200
        )
        XCTAssertNil(unreportedCoverageGapRange(
            startNanoseconds: 100,
            endNanoseconds: 150,
            lastReportedEndNanoseconds: 150
        ))
        XCTAssertEqual(
            unreportedCoverageGapRange(
                startNanoseconds: 250,
                endNanoseconds: 300,
                lastReportedEndNanoseconds: 200
            ),
            250..<300
        )
    }

    func testMonotonicTimerFinalizesSilentSourceAndReportsMissingCoverage() throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("proctoring-silent-segment-test-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: root) }
        let events = EventBox()
        let finalized = expectation(description: "silent source segment is finalized by timer")
        let gapReported = expectation(description: "silent source coverage gap is reported")
        let recorder = try SegmentRecorder(
            sessionID: UUID(),
            originNanoseconds: currentHostTimeNanoseconds(),
            outputDirectory: root,
            segmentDurationSeconds: 1,
            onEvent: { event in
                let gapOrdinal = events.append(event)
                if case .finalized = event { finalized.fulfill() }
                if case .coverageGap = event, gapOrdinal == 1 { gapReported.fulfill() }
            }
        )
        let start = currentHostTimeNanoseconds()
        recorder.consume(.sample(try syntheticFrame(timestampNs: start, frameIndex: 0)))

        wait(for: [finalized, gapReported], timeout: 5)
        let gaps = events.snapshot().compactMap { event -> CaptureCoverageGap? in
            if case .coverageGap(let gap) = event { return gap }
            return nil
        }
        XCTAssertGreaterThanOrEqual(gaps.count, 1)
        for interval in gaps {
            XCTAssertEqual(interval.sourceID, "display:synthetic")
            XCTAssertEqual(interval.reason, "source produced no samples after start or recovery")
            XCTAssertLessThanOrEqual(interval.endedAtMs - interval.startedAtMs, 1_000)
        }
        for (previous, next) in zip(gaps, gaps.dropFirst()) {
            XCTAssertGreaterThanOrEqual(next.startedAtMs, previous.endedAtMs)
        }
        recorder.stop()
    }

    func testStartedSourceWithoutFirstSampleGetsBoundedCoverageGap() throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("proctoring-no-first-sample-test-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: root) }
        let events = EventBox()
        let gapReported = expectation(description: "started source without a frame gets bounded intervals")
        gapReported.expectedFulfillmentCount = 2
        let origin = currentHostTimeNanoseconds()
        let recorder = try SegmentRecorder(
            sessionID: UUID(),
            originNanoseconds: origin,
            outputDirectory: root,
            onEvent: { event in
                let gapOrdinal = events.append(event)
                if case .coverageGap = event, gapOrdinal <= 2 { gapReported.fulfill() }
            }
        )
        recorder.consume(.coverage(.sourceStarted(sourceID: "display:no-frame", atNanoseconds: origin)))

        wait(for: [gapReported], timeout: 3)
        let gaps = events.snapshot().compactMap { event -> CaptureCoverageGap? in
            if case .coverageGap(let gap) = event { return gap }
            return nil
        }
        let gap = try XCTUnwrap(gaps.first)
        XCTAssertEqual(gap.sourceID, "display:no-frame")
        XCTAssertEqual(gap.startedAtMs, 0)
        XCTAssertGreaterThan(gap.endedAtMs, gap.startedAtMs)
        XCTAssertGreaterThanOrEqual(gaps.count, 2)
        for interval in gaps {
            XCTAssertLessThanOrEqual(interval.endedAtMs - interval.startedAtMs, 1_000,
                                     "timer emits no more than one second per interval")
        }
        XCTAssertGreaterThanOrEqual(gaps[1].startedAtMs, gaps[0].endedAtMs,
                                    "successive silence intervals do not overlap")
        XCTAssertTrue(events.snapshot().allSatisfy { event in
            if case .finalized = event { return false }
            return true
        }, "source without samples has no segment to finalize")
        recorder.stop()
    }

    func testFFIEventQueuePreservesEventOrderAndReportsOverflow() throws {
        let queue = CaptureEventQueue(capacity: 4)
        let segment = FinalizedCaptureSegment(
            objectID: UUID(),
            sourceID: "display:1",
            segmentIndex: 0,
            startedAtMs: 0,
            endedAtMs: 30_000,
            contentType: "video/mp4",
            url: URL(fileURLWithPath: "/tmp/segment.mp4"),
            sizeBytes: 128
        )
        let gap = CaptureCoverageGap(sourceID: "display:1", startedAtMs: 10, endedAtMs: 20, reason: "fixture gap")
        let events: [SegmentRecorderEvent] = [
            .finalized(segment),
            .coverageGap(gap),
            .sourceFailure(sourceID: "camera:1", reason: "fixture failure", preservedTemporaryFile: nil),
        ]
        for event in events {
            queue.push(try XCTUnwrap(captureEventJSON(event)))
        }
        let orderedTypes = try (0..<events.count).map { _ -> String in
            try eventType(XCTUnwrap(queue.next(timeoutMilliseconds: 0)))
        }
        XCTAssertEqual(orderedTypes, ["segmentFinalized", "coverageGap", "sourceFailure"])

        // The queue is fixed-size. A fifth event replaces the newest queued
        // record with an explicit failure marker instead of silently growing.
        queue.push("{\"type\":\"one\"}")
        queue.push("{\"type\":\"two\"}")
        queue.push("{\"type\":\"three\"}")
        queue.push("{\"type\":\"four\"}")
        queue.push("{\"type\":\"five\"}")
        XCTAssertEqual(try eventType(XCTUnwrap(queue.next(timeoutMilliseconds: 0))), "one")
        XCTAssertEqual(try eventType(XCTUnwrap(queue.next(timeoutMilliseconds: 0))), "two")
        XCTAssertEqual(try eventType(XCTUnwrap(queue.next(timeoutMilliseconds: 0))), "three")
        let overflow = try XCTUnwrap(queue.next(timeoutMilliseconds: 0))
        XCTAssertEqual(try eventType(overflow), "sourceFailure")
        XCTAssertTrue(overflow.contains("overflow"))
        queue.close()
        XCTAssertNil(queue.next(timeoutMilliseconds: 0))
    }

    func testSyntheticVideoProducesReadableH264Mp4AndRotatesAtThirtySeconds() async throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("proctoring-segment-test-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: root) }
        let sessionID = UUID()
        let origin = currentHostTimeNanoseconds()
        let events = EventBox()
        let recorder = try SegmentRecorder(
            sessionID: sessionID,
            originNanoseconds: origin,
            outputDirectory: root,
            onEvent: { event in events.append(event) }
        )

        for second in [0, 1] {
            let timestamp = origin + UInt64(second) * 1_000_000_000
            recorder.consume(.sample(try syntheticFrame(timestampNs: timestamp, frameIndex: second)))
        }
        // Segment closure is driven by the independent monotonic timer poll,
        // without requiring a sample at the 30-second boundary.
        recorder.flushDueSegments(nowNanoseconds: origin + 30_000_000_000)
        for second in [30, 31] {
            let timestamp = origin + UInt64(second) * 1_000_000_000
            recorder.consume(.sample(try syntheticFrame(timestampNs: timestamp, frameIndex: second)))
        }
        recorder.stop()

        let segments = events.snapshot().compactMap { event -> FinalizedCaptureSegment? in
            if case .finalized(let segment) = event { return segment }
            return nil
        }
        XCTAssertEqual(segments.count, 2)
        XCTAssertEqual(segments.map(\.contentType), ["video/mp4", "video/mp4"])
        XCTAssertEqual(segments.map(\.segmentIndex), [0, 1])
        XCTAssertEqual(segments.map(\.startedAtMs), [0, 30_000])
        for segment in segments {
            XCTAssertTrue(FileManager.default.fileExists(atPath: segment.url.path))
            XCTAssertGreaterThan(segment.sizeBytes, 0)
            let sidecarURL = segment.url.deletingPathExtension().appendingPathExtension("metadata.json")
            XCTAssertTrue(FileManager.default.fileExists(atPath: sidecarURL.path))
            let metadata = try XCTUnwrap(
                JSONSerialization.jsonObject(with: Data(contentsOf: sidecarURL)) as? [String: Any]
            )
            XCTAssertEqual(metadata["schemaVersion"] as? Int, 1)
            XCTAssertEqual(metadata["objectId"] as? String, segment.objectID.uuidString.lowercased())
            XCTAssertEqual(metadata["sourceId"] as? String, segment.sourceID)
            XCTAssertEqual(metadata["segmentIndex"] as? Int, Int(segment.segmentIndex))
            XCTAssertEqual(metadata["startedAtMs"] as? Int64, segment.startedAtMs)
            XCTAssertEqual(metadata["endedAtMs"] as? Int64, segment.endedAtMs)
            XCTAssertEqual(metadata["contentType"] as? String, segment.contentType)
            XCTAssertEqual(metadata["mediaFileName"] as? String, segment.url.lastPathComponent)
            XCTAssertEqual(metadata["sizeBytes"] as? Int64, segment.sizeBytes)
            try await assertReadableVideo(at: segment.url)
            if let export = ProcessInfo.processInfo.environment["PROCTORING_FMP4_EXPORT_DIR"] {
                try FileManager.default.createDirectory(atPath: export, withIntermediateDirectories: true)
                try FileManager.default.copyItem(at: segment.url,
                    to: URL(fileURLWithPath: export).appendingPathComponent("video-\(segment.segmentIndex).mp4"))
            }
        }
    }

    func testSyntheticAudioExportsAndDecodesCMAFWithoutPrimingOrPaddingDrift() async throws {
        guard let inputPath = ProcessInfo.processInfo.environment["PROCTORING_FMP4_AUDIO_INPUT"] else {
            throw XCTSkip("PROCTORING_FMP4_AUDIO_INPUT not set")
        }
        let asset = AVURLAsset(url: URL(fileURLWithPath: inputPath))
        let audioTracks = try await asset.loadTracks(withMediaType: .audio)
        let track = try XCTUnwrap(audioTracks.first)
        let reader = try AVAssetReader(asset: asset)
        let output = AVAssetReaderTrackOutput(track: track, outputSettings: [AVFormatIDKey: kAudioFormatLinearPCM])
        XCTAssertTrue(reader.canAdd(output)); reader.add(output)
        XCTAssertTrue(reader.startReading())
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("proctoring-audio-segment-test-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: root) }
        let sessionID = UUID()
        let events = EventBox()
        // AVAssetReader fixture timestamps begin at media time zero, so use a
        // zero test origin. Live capture uses the shared CoreMedia host clock.
        let origin: UInt64 = 0
        let recorder = try SegmentRecorder(sessionID: sessionID, originNanoseconds: origin,
            outputDirectory: root, onEvent: { event in events.append(event) })
        while let buffer = output.copyNextSampleBuffer() {
            let pts = CMSampleBufferGetPresentationTimeStamp(buffer)
            let offset = CMTimeConvertScale(pts, timescale: 1_000_000_000, method: .default).value
            recorder.consume(.sample(CaptureSample(source: .microphone, sourceID: "microphone:synthetic",
                timestampNanoseconds: origin + UInt64(max(offset, 0)), width: 0, height: 0, bytesPerRow: 0,
                formatDescription: "PCM", nativeSampleBuffer: buffer,
                payloadByteCount: CMSampleBufferGetTotalSampleSize(buffer))))
        }
        recorder.stop()
        let segment = try XCTUnwrap(events.snapshot().compactMap { event -> FinalizedCaptureSegment? in
            if case .finalized(let value) = event { return value }; return nil
        }.first)
        XCTAssertGreaterThan(segment.sizeBytes, 0)
        try await assertReadableAudio(at: segment.url, expectedDurationMs: segment.endedAtMs - segment.startedAtMs)
        if let export = ProcessInfo.processInfo.environment["PROCTORING_FMP4_EXPORT_DIR"] {
            try FileManager.default.createDirectory(atPath: export, withIntermediateDirectories: true)
            try FileManager.default.copyItem(at: segment.url,
                to: URL(fileURLWithPath: export).appendingPathComponent("audio.mp4"))
        }
    }

    func testCIVirtualCaptureFixtureWritesStableFMP4Manifest() async throws {
        guard let outputPath = ProcessInfo.processInfo.environment["PROCTORING_VIRTUAL_MEDIA_DIR"] else {
            throw XCTSkip("PROCTORING_VIRTUAL_MEDIA_DIR not set")
        }
        guard let inputPath = ProcessInfo.processInfo.environment["PROCTORING_FMP4_AUDIO_INPUT"] else {
            throw XCTSkip("PROCTORING_FMP4_AUDIO_INPUT not set")
        }
        let durationSeconds = max(1, Int(ProcessInfo.processInfo.environment["PROCTORING_VIRTUAL_DURATION_SECONDS"] ?? "30") ?? 30)
        let segmentDurationSeconds = UInt32(max(1, Int(ProcessInfo.processInfo.environment["PROCTORING_VIRTUAL_SEGMENT_SECONDS"] ?? "5") ?? 5))
        let windowCount = (durationSeconds + Int(segmentDurationSeconds) - 1) / Int(segmentDurationSeconds)
        let segmentDurationNanoseconds = UInt64(segmentDurationSeconds) * 1_000_000_000

        let audioAsset = AVURLAsset(url: URL(fileURLWithPath: inputPath))
        let audioTracks = try await audioAsset.loadTracks(withMediaType: .audio)
        let audioReader = try AVAssetReader(asset: audioAsset)
        let audioOutput = AVAssetReaderTrackOutput(
            track: try XCTUnwrap(audioTracks.first),
            outputSettings: [AVFormatIDKey: kAudioFormatLinearPCM]
        )
        XCTAssertTrue(audioReader.canAdd(audioOutput))
        audioReader.add(audioOutput)
        XCTAssertTrue(audioReader.startReading())

        // Keep the independent host-clock timer ahead of the entire fixture
        // while preserving session-relative PTS.
        let origin = currentHostTimeNanoseconds() + UInt64(durationSeconds + 3_600) * 1_000_000_000
        let videoSourceIDs = (1...4).map { "display:synthetic-\($0)" } + ["camera:synthetic"]
        let interruptionStartNanoseconds = UInt64(durationSeconds) * 500_000_000
        let recoveryNanoseconds = interruptionStartNanoseconds + 250_000_000
        var decodedAudioSamples: [CMSampleBuffer] = []
        while let buffer = audioOutput.copyNextSampleBuffer() {
            decodedAudioSamples.append(buffer)
        }
        XCTAssertEqual(audioReader.status, .completed)
        XCTAssertFalse(decodedAudioSamples.isEmpty)
        decodedAudioSamples.sort {
            CMTimeCompare(CMSampleBufferGetPresentationTimeStamp($0), CMSampleBufferGetPresentationTimeStamp($1)) < 0
        }
        let audioClipDurationNanoseconds = try audioDurationNanoseconds(decodedAudioSamples)

        let outputDirectory = URL(fileURLWithPath: outputPath, isDirectory: true)
        let manifest = try CIVirtualCaptureEncoder.encodeStreaming(
            sessionID: UUID(uuidString: "00000000-0000-4000-8000-000000000001")!,
            originNanoseconds: origin,
            outputDirectory: outputDirectory,
            segmentDurationSeconds: segmentDurationSeconds,
            produceSamples: { consume in
                for window in 0..<windowCount {
                    let windowDurationSeconds = min(
                        Int(segmentDurationSeconds),
                        durationSeconds - window * Int(segmentDurationSeconds)
                    )
                    let frameCount = windowDurationSeconds * 30
                    for frameIndex in 0..<frameCount {
                        for sourceID in videoSourceIDs {
                            let frameOffset = UInt64(frameIndex) * 1_000_000_000 / 30
                            let timestampOffset = UInt64(window) * segmentDurationNanoseconds + frameOffset
                            if sourceID == "display:synthetic-3",
                               timestampOffset >= interruptionStartNanoseconds,
                               timestampOffset < recoveryNanoseconds {
                                continue
                            }
                            let timestamp = origin + timestampOffset
                            try consume(CIVirtualCaptureInput(
                                sourceID: sourceID,
                                timestampNanoseconds: timestamp,
                                sampleBuffer: try syntheticFrame(
                                    timestampNs: timestamp,
                                    frameIndex: window * Int(segmentDurationSeconds) * 30 + frameIndex
                                ).nativeSampleBuffer
                            ))
                        }
                        // Preserve 30fps media timestamps while giving the
                        // five independent real-time writers extra wall-clock
                        // drain time on loaded CI hosts.
                        Thread.sleep(forTimeInterval: 1.0 / 30.0 + 0.012)
                    }
                }
                for sourceID in ["microphone:synthetic", "systemAudio:synthetic"] {
                    for window in 0..<windowCount {
                        let windowStart = origin + UInt64(window) * segmentDurationNanoseconds
                        let windowDurationNanoseconds = UInt64(min(
                            Int(segmentDurationSeconds),
                            durationSeconds - window * Int(segmentDurationSeconds)
                        )) * 1_000_000_000
                        var clipOffset: UInt64 = 0
                        while clipOffset < windowDurationNanoseconds {
                            for buffer in decodedAudioSamples {
                                let presentation = CMSampleBufferGetPresentationTimeStamp(buffer)
                                let offset = CMTimeConvertScale(presentation, timescale: 1_000_000_000, method: .default).value
                                let sampleOffset = clipOffset + UInt64(max(offset, 0))
                                let sampleDuration = sampleDurationNanoseconds(buffer)
                                guard sampleOffset < windowDurationNanoseconds,
                                      sampleOffset + sampleDuration <= windowDurationNanoseconds else { continue }
                                let timestamp = windowStart + sampleOffset
                                try consume(CIVirtualCaptureInput(
                                    sourceID: sourceID,
                                    timestampNanoseconds: timestamp,
                                    sampleBuffer: try sampleBuffer(
                                        buffer,
                                        shiftingPresentationByNanoseconds: windowStart + clipOffset
                                    )
                                ))
                                Thread.sleep(forTimeInterval: 0.005)
                            }
                            clipOffset += audioClipDurationNanoseconds
                        }
                    }
                }
            }
        )
        XCTAssertEqual(manifest.schemaVersion, 1)
        XCTAssertEqual(manifest.format, "fmp4")
        let sourceIDs = ["camera:synthetic"] + (1...4).map { "display:synthetic-\($0)" }
            + ["microphone:synthetic", "systemAudio:synthetic"]
        XCTAssertEqual(manifest.objects.count, sourceIDs.count * windowCount)
        XCTAssertEqual(Set(manifest.objects.map(\.sourceID)), Set(sourceIDs))
        for sourceID in sourceIDs {
            let sourceObjects = manifest.objects.filter { $0.sourceID == sourceID }
            XCTAssertEqual(sourceObjects.map(\.segmentIndex), (0..<windowCount).map(UInt64.init))
            XCTAssertEqual(sourceObjects.map(\.fileName), (0..<windowCount).map { "\(sourceID.replacingOccurrences(of: ":", with: "-"))-\($0).mp4" })
            for object in sourceObjects {
                let windowStartOffset = UInt64(object.segmentIndex) * segmentDurationNanoseconds
                let windowDurationSeconds = min(
                    Int(segmentDurationSeconds),
                    durationSeconds - Int(object.segmentIndex) * Int(segmentDurationSeconds)
                )
                let windowEndOffset = windowStartOffset + UInt64(windowDurationSeconds) * 1_000_000_000
                var firstIncludedFrameOffset = windowStartOffset
                if sourceID == "display:synthetic-3", windowStartOffset == interruptionStartNanoseconds {
                    let localFrameCount = windowDurationSeconds * 30
                    firstIncludedFrameOffset = (0..<localFrameCount).map { frameIndex in
                        windowStartOffset + UInt64(frameIndex) * 1_000_000_000 / 30
                    }.first { $0 >= recoveryNanoseconds } ?? windowStartOffset
                    firstIncludedFrameOffset = max(firstIncludedFrameOffset, windowStartOffset)
                }
                let expectedStartedAtMs = Int64(firstIncludedFrameOffset / 1_000_000)
                let expectedEndedAtMs = Int64(windowEndOffset / 1_000_000)
                XCTAssertEqual(object.startedAtMs, expectedStartedAtMs)
                let tolerance: Int64 = object.contentType == "video/mp4" ? 2 : 200
                XCTAssertLessThanOrEqual(
                    abs(object.endedAtMs - expectedEndedAtMs),
                    tolerance
                )
            }
        }

        for object in manifest.objects {
            let url = outputDirectory.appendingPathComponent(object.fileName)
            let data = try Data(contentsOf: url)
            XCTAssertEqual(Int64(data.count), object.sizeBytes)
            XCTAssertGreaterThan(data.count, 0)
            XCTAssertTrue(hasCMAFInitializationAndMediaSegments(data), "\(object.fileName) should contain fMP4 init and media boxes")
            let windowStartOffset = UInt64(object.segmentIndex) * segmentDurationNanoseconds
            let windowDurationSeconds = min(
                Int(segmentDurationSeconds),
                durationSeconds - Int(object.segmentIndex) * Int(segmentDurationSeconds)
            )
            var expectedVideoFrames: Int?
            if object.contentType == "video/mp4" {
                let includedFrames = (0..<(windowDurationSeconds * 30)).filter { frameIndex in
                    let timestampOffset = windowStartOffset + UInt64(frameIndex) * 1_000_000_000 / 30
                    return object.sourceID != "display:synthetic-3"
                        || timestampOffset < interruptionStartNanoseconds
                        || timestampOffset >= recoveryNanoseconds
                }
                expectedVideoFrames = includedFrames.count
            }
            let expectedDurationMs = object.endedAtMs - object.startedAtMs
            let windowEndOffset = windowStartOffset + UInt64(windowDurationSeconds) * 1_000_000_000
            let expectedInterruptionGap = object.sourceID == "display:synthetic-3"
                && windowStartOffset < interruptionStartNanoseconds
                && windowEndOffset >= recoveryNanoseconds
            try await assertReadableMedia(
                at: url,
                contentType: object.contentType,
                expectedVideoFrames: expectedVideoFrames,
                expectedDurationMs: expectedDurationMs,
                expectedInterruptionGap: expectedInterruptionGap
            )
        }
        let manifestURL = outputDirectory.appendingPathComponent("manifest.json")
        let manifestOnDisk = try JSONDecoder().decode(CIVirtualCaptureEncoder.Manifest.self, from: Data(contentsOf: manifestURL))
        XCTAssertEqual(manifestOnDisk.objects.map(\.fileName), manifest.objects.map(\.fileName))
    }

    private func syntheticFrame(timestampNs: UInt64, frameIndex: Int) throws -> CaptureSample {
        let width = 320
        let height = 240
        var pixelBuffer: CVPixelBuffer?
        let attributes: [String: Any] = [
            kCVPixelBufferCGImageCompatibilityKey as String: true,
            kCVPixelBufferCGBitmapContextCompatibilityKey as String: true,
            kCVPixelBufferIOSurfacePropertiesKey as String: [:],
        ]
        XCTAssertEqual(
            CVPixelBufferCreate(
                kCFAllocatorDefault,
                width,
                height,
                kCVPixelFormatType_32BGRA,
                attributes as CFDictionary,
                &pixelBuffer
            ),
            kCVReturnSuccess
        )
        let frameBuffer = try XCTUnwrap(pixelBuffer)
        XCTAssertEqual(CVPixelBufferLockBaseAddress(frameBuffer, []), kCVReturnSuccess)
        defer { CVPixelBufferUnlockBaseAddress(frameBuffer, []) }
        let rowBytes = CVPixelBufferGetBytesPerRow(frameBuffer)
        let base = try XCTUnwrap(CVPixelBufferGetBaseAddress(frameBuffer))
        memset(base, Int32((frameIndex * 53) % 255), rowBytes * height)

        var format: CMVideoFormatDescription?
        XCTAssertEqual(
            CMVideoFormatDescriptionCreateForImageBuffer(
                allocator: kCFAllocatorDefault,
                imageBuffer: frameBuffer,
                formatDescriptionOut: &format
            ),
            noErr
        )
        let duration = CMTime(value: 1, timescale: 30)
        let pts = CMTime(value: Int64(timestampNs), timescale: 1_000_000_000)
        var timing = CMSampleTimingInfo(duration: duration, presentationTimeStamp: pts, decodeTimeStamp: .invalid)
        var sampleBuffer: CMSampleBuffer?
        XCTAssertEqual(
            CMSampleBufferCreateReadyWithImageBuffer(
                allocator: kCFAllocatorDefault,
                imageBuffer: frameBuffer,
                formatDescription: try XCTUnwrap(format),
                sampleTiming: &timing,
                sampleBufferOut: &sampleBuffer
            ),
            noErr
        )
        return CaptureSample(
            source: .display,
            sourceID: "display:synthetic",
            timestampNanoseconds: timestampNs,
            width: width,
            height: height,
            bytesPerRow: rowBytes,
            formatDescription: "BGRA",
            nativeSampleBuffer: try XCTUnwrap(sampleBuffer),
            payloadByteCount: rowBytes * height
        )
    }

    private func assertReadableVideo(at url: URL) async throws {
        let asset = AVURLAsset(url: url)
        let tracks = try await asset.loadTracks(withMediaType: .video)
        XCTAssertEqual(tracks.count, 1)
        let reader = try AVAssetReader(asset: asset)
        let output = AVAssetReaderTrackOutput(track: try XCTUnwrap(tracks.first), outputSettings: [
            kCVPixelBufferPixelFormatTypeKey as String: kCVPixelFormatType_32BGRA,
        ])
        XCTAssertTrue(reader.canAdd(output))
        reader.add(output)
        XCTAssertTrue(reader.startReading())
        let decoded = try XCTUnwrap(output.copyNextSampleBuffer(), "MP4 should decode through AVAssetReader")
        XCTAssertEqual(
            Int64((CMTimeGetSeconds(CMSampleBufferGetPresentationTimeStamp(decoded)) * 1_000).rounded()),
            0,
            "each independently playable segment should begin at media time zero"
        )
    }

    private func assertReadableAudio(at url: URL, expectedDurationMs: Int64) async throws {
        let asset = AVURLAsset(url: url)
        let tracks = try await asset.loadTracks(withMediaType: .audio)
        XCTAssertEqual(tracks.count, 1)
        let reader = try AVAssetReader(asset: asset)
        let output = AVAssetReaderTrackOutput(track: try XCTUnwrap(tracks.first), outputSettings: [
            AVFormatIDKey: kAudioFormatLinearPCM,
        ])
        XCTAssertTrue(reader.canAdd(output))
        reader.add(output)
        XCTAssertTrue(reader.startReading())

        var firstPresentation: CMTime?
        var decodedEnd = CMTime.invalid
        var decodedSamples = 0
        while let sample = output.copyNextSampleBuffer() {
            let presentation = CMSampleBufferGetPresentationTimeStamp(sample)
            let duration = CMSampleBufferGetDuration(sample)
            if firstPresentation == nil { firstPresentation = presentation }
            decodedEnd = CMTimeAdd(presentation, duration)
            decodedSamples += CMSampleBufferGetNumSamples(sample)
        }
        XCTAssertEqual(reader.status, .completed, "AAC output should decode to PCM")
        XCTAssertGreaterThan(decodedSamples, 0)
        let firstMs = try XCTUnwrap(firstPresentation).seconds * 1_000
        XCTAssertLessThanOrEqual(abs(firstMs), 2, "AAC priming should be trimmed at object time zero")
        let decodedDurationMs = CMTimeGetSeconds(decodedEnd) * 1_000
        XCTAssertTrue(decodedDurationMs.isFinite)
        XCTAssertLessThanOrEqual(abs(decodedDurationMs - Double(expectedDurationMs)), 50,
                                 "AAC padding should not extend the decoded object beyond one codec frame")
    }

    private func assertReadableMedia(
        at url: URL,
        contentType: String,
        expectedVideoFrames: Int?,
        expectedDurationMs: Int64,
        expectedInterruptionGap: Bool
    ) async throws {
        let asset = AVURLAsset(url: url)
        let type: AVMediaType = contentType == "video/mp4" ? .video : .audio
        let tracks = try await asset.loadTracks(withMediaType: type)
        XCTAssertEqual(tracks.count, 1)
        let reader = try AVAssetReader(asset: asset)
        let outputSettings: [String: Any] = type == .video
            ? [kCVPixelBufferPixelFormatTypeKey as String: kCVPixelFormatType_32BGRA]
            : [AVFormatIDKey: kAudioFormatLinearPCM]
        let output = AVAssetReaderTrackOutput(track: try XCTUnwrap(tracks.first), outputSettings: outputSettings)
        XCTAssertTrue(reader.canAdd(output))
        reader.add(output)
        XCTAssertTrue(reader.startReading())
        var decodedCount = 0
        var firstPresentation: CMTime?
        var decodedEnd = CMTime.invalid
        var previousPresentation: CMTime?
        var presentationGaps: [Double] = []
        while let sample = output.copyNextSampleBuffer() {
            decodedCount += 1
            let presentation = CMSampleBufferGetPresentationTimeStamp(sample)
            if firstPresentation == nil { firstPresentation = presentation }
            if let previousPresentation {
                let gap = CMTimeSubtract(presentation, previousPresentation)
                presentationGaps.append(gap.seconds)
                decodedEnd = presentation
            }
            let duration = CMSampleBufferGetDuration(sample)
            if duration.isNumeric && duration.seconds > 0 {
                decodedEnd = CMTimeAdd(presentation, duration)
            }
            previousPresentation = presentation
        }
        XCTAssertEqual(reader.status, .completed, "\(url.lastPathComponent) should decode with AVAssetReader")
        XCTAssertGreaterThan(decodedCount, 0)
        if let expectedVideoFrames {
            XCTAssertEqual(decodedCount, expectedVideoFrames, "\(url.lastPathComponent) should retain the 30fps frame cadence")
            let largeGaps = presentationGaps.filter { $0 > 1.5 / 30.0 }
            if expectedInterruptionGap {
                XCTAssertEqual(largeGaps.count, 1, "only the injected interruption may create a multi-frame gap")
                if let interruptionGap = largeGaps.first {
                    XCTAssertLessThanOrEqual(abs(interruptionGap - 9.0 / 30.0), 0.002,
                                             "the injected interruption should span exactly the omitted 8 frame ticks")
                }
            } else {
                XCTAssertTrue(largeGaps.isEmpty, "\(url.lastPathComponent) must not contain a multi-frame video gap")
            }
            if let previousPresentation {
                decodedEnd = CMTimeAdd(previousPresentation, CMTime(value: 1, timescale: 30))
            }
        }
        let firstMs = try XCTUnwrap(firstPresentation).seconds * 1_000
        XCTAssertLessThanOrEqual(abs(firstMs), 2, "each fMP4 object should decode from media time zero")
        let endMs = decodedEnd.seconds * 1_000
        XCTAssertTrue(endMs.isFinite)
        XCTAssertLessThanOrEqual(abs(endMs - Double(expectedDurationMs)), type == .video ? 2 : 50,
                                 "decoded media should span its declared window interval")
    }

    private func sampleBuffer(_ sample: CMSampleBuffer, shiftingPresentationByNanoseconds offset: UInt64) throws -> CMSampleBuffer {
        var needed: CMItemCount = 0
        XCTAssertEqual(CMSampleBufferGetSampleTimingInfoArray(sample, entryCount: 0, arrayToFill: nil, entriesNeededOut: &needed), noErr)
        var timings = [CMSampleTimingInfo](repeating: CMSampleTimingInfo(duration: .invalid, presentationTimeStamp: .invalid, decodeTimeStamp: .invalid), count: Int(needed))
        XCTAssertEqual(timings.withUnsafeMutableBufferPointer { buffer in
            CMSampleBufferGetSampleTimingInfoArray(sample, entryCount: needed, arrayToFill: buffer.baseAddress, entriesNeededOut: nil)
        }, noErr)
        let shift = CMTime(value: Int64(offset), timescale: 1_000_000_000)
        for index in timings.indices {
            if timings[index].presentationTimeStamp.isNumeric {
                timings[index].presentationTimeStamp = CMTimeAdd(timings[index].presentationTimeStamp, shift)
            }
            if timings[index].decodeTimeStamp.isNumeric {
                timings[index].decodeTimeStamp = CMTimeAdd(timings[index].decodeTimeStamp, shift)
            }
        }
        var copy: CMSampleBuffer?
        let status = timings.withUnsafeBufferPointer { buffer in
            CMSampleBufferCreateCopyWithNewTiming(
                allocator: kCFAllocatorDefault,
                sampleBuffer: sample,
                sampleTimingEntryCount: needed,
                sampleTimingArray: buffer.baseAddress!,
                sampleBufferOut: &copy
            )
        }
        XCTAssertEqual(status, noErr)
        return try XCTUnwrap(copy)
    }

    private func sampleDurationNanoseconds(_ sample: CMSampleBuffer) -> UInt64 {
        let duration = CMSampleBufferGetDuration(sample)
        guard duration.isNumeric, duration.seconds > 0 else { return 0 }
        let nanoseconds = CMTimeConvertScale(duration, timescale: 1_000_000_000, method: .roundTowardPositiveInfinity)
        return UInt64(max(nanoseconds.value, 0))
    }

    private func audioDurationNanoseconds(_ samples: [CMSampleBuffer]) throws -> UInt64 {
        var latestEnd = CMTime.zero
        for sample in samples {
            let presentation = CMSampleBufferGetPresentationTimeStamp(sample)
            let duration = CMSampleBufferGetDuration(sample)
            guard presentation.isNumeric, duration.isNumeric, duration.seconds > 0 else { continue }
            latestEnd = CMTimeMaximum(latestEnd, CMTimeAdd(presentation, duration))
        }
        let nanoseconds = CMTimeConvertScale(latestEnd, timescale: 1_000_000_000, method: .roundTowardPositiveInfinity)
        guard nanoseconds.isNumeric, nanoseconds.value > 0 else { throw XCTSkip("Audio fixture has no measurable duration") }
        return UInt64(nanoseconds.value)
    }

    private func hasCMAFInitializationAndMediaSegments(_ data: Data) -> Bool {
        var offset = 0
        var boxTypes = Set<String>()
        while offset + 8 <= data.count {
            let size32 = data[offset..<(offset + 4)].reduce(UInt32(0)) { ($0 << 8) | UInt32($1) }
            let type = String(data: data[(offset + 4)..<(offset + 8)], encoding: .ascii) ?? ""
            let headerSize = size32 == 1 ? 16 : 8
            let boxSize: UInt64
            if size32 == 1 {
                guard offset + 16 <= data.count else { return false }
                boxSize = data[(offset + 8)..<(offset + 16)].reduce(UInt64(0)) { ($0 << 8) | UInt64($1) }
            } else if size32 == 0 {
                boxSize = UInt64(data.count - offset)
            } else {
                boxSize = UInt64(size32)
            }
            guard boxSize >= UInt64(headerSize), boxSize <= UInt64(data.count - offset) else { return false }
            boxTypes.insert(type)
            offset += Int(boxSize)
        }
        return offset == data.count && boxTypes.contains("ftyp") && boxTypes.contains("moov")
            && boxTypes.contains("moof") && boxTypes.contains("mdat")
    }

    private func eventType(_ json: String) throws -> String {
        let object = try XCTUnwrap(JSONSerialization.jsonObject(with: Data(json.utf8)) as? [String: Any])
        return try XCTUnwrap(object["type"] as? String)
    }

    private func currentHostTimeNanoseconds() -> UInt64 {
        let value = CMTimeConvertScale(CMClockGetTime(CMClockGetHostTimeClock()),
                                       timescale: 1_000_000_000, method: .default).value
        return UInt64(max(value, 0))
    }
}
