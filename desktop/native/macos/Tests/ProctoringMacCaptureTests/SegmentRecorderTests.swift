import AVFoundation
import CoreMedia
import CoreVideo
import Darwin
import Foundation
import XCTest
@testable import ProctoringMacCapture

private final class EventBox: @unchecked Sendable {
    private let lock = NSLock()
    private var storage: [SegmentRecorderEvent] = []

    func append(_ event: SegmentRecorderEvent) {
        lock.lock()
        storage.append(event)
        lock.unlock()
    }

    func snapshot() -> [SegmentRecorderEvent] {
        lock.lock()
        defer { lock.unlock() }
        return storage
    }
}

final class SegmentRecorderTests: XCTestCase {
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
        let origin: UInt64 = 5_000_000_000
        let events = EventBox()
        let recorder = try SegmentRecorder(
            sessionID: sessionID,
            originNanoseconds: origin,
            outputDirectory: root,
            onEvent: { event in events.append(event) }
        )

        for second in [0, 1, 30, 31] {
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

    private func eventType(_ json: String) throws -> String {
        let object = try XCTUnwrap(JSONSerialization.jsonObject(with: Data(json.utf8)) as? [String: Any])
        return try XCTUnwrap(object["type"] as? String)
    }
}
