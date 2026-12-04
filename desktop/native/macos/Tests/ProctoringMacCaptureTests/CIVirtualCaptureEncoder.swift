import AVFoundation
import CoreMedia
import CoreVideo
import Foundation
import VideoToolbox
@testable import ProctoringMacCapture

/// One deterministic media input for the CI-only virtual capture fixture.
/// This type lives in the SwiftPM test module and is not linked into the app
/// library or exposed through the normal capture FFI.
public struct CIVirtualCaptureInput: @unchecked Sendable {
    public let sourceID: String
    public let timestampNanoseconds: UInt64
    public let sampleBuffer: CMSampleBuffer

    public init(sourceID: String, timestampNanoseconds: UInt64, sampleBuffer: CMSampleBuffer) {
        self.sourceID = sourceID
        self.timestampNanoseconds = timestampNanoseconds
        self.sampleBuffer = sampleBuffer
    }
}

/// Encodes supplied deterministic samples with the production `SegmentRecorder`
/// and writes stable, source/window-named fMP4 files for Rust CI consumers.
public enum CIVirtualCaptureEncoder {
    public struct Object: Codable, Sendable {
        public let sourceID: String
        public let segmentIndex: UInt64
        public let contentType: String
        public let fileName: String
        public let startedAtMs: Int64
        public let endedAtMs: Int64
        public let sizeBytes: Int64

        private enum CodingKeys: String, CodingKey {
            case sourceID = "sourceId"
            case segmentIndex, contentType, fileName, startedAtMs, endedAtMs, sizeBytes
        }
    }

    public struct Manifest: Codable, Sendable {
        public let schemaVersion: Int
        public let format: String
        public let objects: [Object]
    }

    private final class EventBuffer: @unchecked Sendable {
        private let lock = NSLock()
        private var events: [SegmentRecorderEvent] = []

        func append(_ event: SegmentRecorderEvent) {
            lock.lock()
            events.append(event)
            lock.unlock()
        }

        func snapshot() -> [SegmentRecorderEvent] {
            lock.lock()
            defer { lock.unlock() }
            return events
        }
    }

    public static func encode(
        samples: [CIVirtualCaptureInput],
        sessionID: UUID = UUID(),
        originNanoseconds: UInt64 = 0,
        outputDirectory: URL,
        segmentDurationSeconds: UInt32 = 30
    ) throws -> Manifest {
        try encodeStreaming(
            sessionID: sessionID,
            originNanoseconds: originNanoseconds,
            outputDirectory: outputDirectory,
            segmentDurationSeconds: segmentDurationSeconds
        ) { consume in
            for sample in samples { try consume(sample) }
        }
    }

    /// Streams inputs directly into `SegmentRecorder` so long virtual runs do
    /// not retain every synthetic pixel buffer in memory. The producer must
    /// supply samples in nondecreasing timestamp order for each source.
    public static func encodeStreaming(
        sessionID: UUID = UUID(),
        originNanoseconds: UInt64 = 0,
        outputDirectory: URL,
        segmentDurationSeconds: UInt32 = 30,
        sequentialSources: Bool = false,
        produceSamples: (_ consume: (CIVirtualCaptureInput) throws -> Void) throws -> Void
    ) throws -> Manifest {
        let events = EventBuffer()
        let stagingDirectory = FileManager.default.temporaryDirectory
            .appendingPathComponent("proctoring-virtual-capture-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: stagingDirectory) }
        let recorder = try SegmentRecorder(
            sessionID: sessionID,
            originNanoseconds: originNanoseconds,
            outputDirectory: stagingDirectory,
            segmentDurationSeconds: segmentDurationSeconds,
            onEvent: { events.append($0) }
        )
        defer { recorder.stop() }
        var lastTimestampBySource: [String: UInt64] = [:]

        // Keep fixture encoding independent of the hosted VM's hardware encoder.
        let videoEncoderSpecification = [kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder as String: false]
        var currentSourceID: String?
        try produceSamples { sample in
            if sequentialSources, let currentSourceID, currentSourceID != sample.sourceID {
                recorder.finishVirtualFixtureSource(currentSourceID)
            }
            currentSourceID = sample.sourceID
            if let previous = lastTimestampBySource[sample.sourceID], sample.timestampNanoseconds < previous {
                throw FixtureError.nonMonotonicSource(
                    sourceID: sample.sourceID,
                    previousNanoseconds: previous,
                    currentNanoseconds: sample.timestampNanoseconds
                )
            }
            lastTimestampBySource[sample.sourceID] = sample.timestampNanoseconds
            let buffer = sample.sampleBuffer
            let isVideo = CMSampleBufferGetImageBuffer(buffer) != nil
            let width: Int
            let height: Int
            let bytesPerRow: Int
            let format: String
            if isVideo, let image = CMSampleBufferGetImageBuffer(buffer) {
                width = CVPixelBufferGetWidth(image)
                height = CVPixelBufferGetHeight(image)
                bytesPerRow = CVPixelBufferGetBytesPerRow(image)
                format = "BGRA"
            } else {
                width = 0
                height = 0
                bytesPerRow = 0
                format = "PCM"
            }
            let source: CaptureSource
            if isVideo {
                source = sample.sourceID.hasPrefix("camera:") ? .camera : .display
            } else {
                source = sample.sourceID.hasPrefix("systemAudio:") ? .systemAudio : .microphone
            }
            let captureSample = CaptureSample(
                source: source,
                sourceID: sample.sourceID,
                timestampNanoseconds: sample.timestampNanoseconds,
                width: width,
                height: height,
                bytesPerRow: bytesPerRow,
                formatDescription: format,
                nativeSampleBuffer: buffer,
                payloadByteCount: isVideo ? bytesPerRow * height : CMSampleBufferGetTotalSampleSize(buffer)
            )
            recorder.consumeVirtualFixtureSample(captureSample, videoEncoderSpecification: videoEncoderSpecification)
        }
        recorder.stop()
        guard !lastTimestampBySource.isEmpty else { throw FixtureError.noSamples }

        let eventSnapshot = events.snapshot()
        let coverageGaps = eventSnapshot.compactMap { event -> String? in
            if case .coverageGap(let gap) = event {
                return "\(gap.sourceID) [\(gap.startedAtMs), \(gap.endedAtMs)]: \(gap.reason)"
            }
            return nil
        }
        guard coverageGaps.isEmpty else {
            throw FixtureError.unexpectedCoverageGaps(coverageGaps.joined(separator: "; "))
        }
        let sourceFailures = eventSnapshot.compactMap { event -> String? in
            if case .sourceFailure(let sourceID, let reason, _) = event { return "\(sourceID): \(reason)" }
            return nil
        }
        guard sourceFailures.isEmpty else {
            throw FixtureError.encodingFailed(sourceFailures.joined(separator: "; "))
        }

        let finalized = eventSnapshot.compactMap { event -> FinalizedCaptureSegment? in
            if case .finalized(let segment) = event { return segment }
            return nil
        }.sorted {
            if $0.sourceID == $1.sourceID { return $0.segmentIndex < $1.segmentIndex }
            return $0.sourceID < $1.sourceID
        }
        guard !finalized.isEmpty else {
            let failures = events.snapshot().compactMap { event -> String? in
                if case .sourceFailure(_, let reason, _) = event { return reason }
                return nil
            }
            throw FixtureError.encodingFailed(failures.joined(separator: "; "))
        }

        try FileManager.default.createDirectory(at: outputDirectory, withIntermediateDirectories: true)
        var objects: [Object] = []
        for segment in finalized {
            let fileName = "\(segment.sourceID.fileSlug)-\(segment.segmentIndex).mp4"
            let destination = outputDirectory.appendingPathComponent(fileName)
            if FileManager.default.fileExists(atPath: destination.path) {
                try FileManager.default.removeItem(at: destination)
            }
            try FileManager.default.copyItem(at: segment.url, to: destination)
            objects.append(Object(
                sourceID: segment.sourceID,
                segmentIndex: segment.segmentIndex,
                contentType: segment.contentType,
                fileName: fileName,
                startedAtMs: segment.startedAtMs,
                endedAtMs: segment.endedAtMs,
                sizeBytes: segment.sizeBytes
            ))
        }

        let manifest = Manifest(schemaVersion: 1, format: "fmp4", objects: objects)
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
        let manifestData = try encoder.encode(manifest)
        try manifestData.write(to: outputDirectory.appendingPathComponent("manifest.json"), options: .atomic)
        return manifest
    }

    private enum FixtureError: Error, LocalizedError {
        case noSamples
        case nonMonotonicSource(sourceID: String, previousNanoseconds: UInt64, currentNanoseconds: UInt64)
        case unexpectedCoverageGaps(String)
        case encodingFailed(String)

        var errorDescription: String? {
            switch self {
            case .noSamples: return "virtual capture fixture has no input samples"
            case .nonMonotonicSource(let sourceID, let previous, let current):
                return "virtual capture fixture timestamps are out of order for \(sourceID): \(current) follows \(previous)"
            case .unexpectedCoverageGaps(let gaps): return "virtual capture fixture contains unexpected coverage gaps: \(gaps)"
            case .encodingFailed(let reason): return "virtual capture fixture encoding failed: \(reason)"
            }
        }
    }
}

private extension String {
    var fileSlug: String {
        let allowed = CharacterSet.alphanumerics.union(CharacterSet(charactersIn: "-_"))
        let slug = unicodeScalars.map { allowed.contains($0) ? Character($0) : "-" }.reduce(into: "") { $0.append($1) }
        return slug.trimmingCharacters(in: CharacterSet(charactersIn: "-"))
    }
}
