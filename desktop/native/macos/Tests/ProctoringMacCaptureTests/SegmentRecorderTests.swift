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
