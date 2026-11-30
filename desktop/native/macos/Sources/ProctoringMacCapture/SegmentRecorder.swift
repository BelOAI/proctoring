import AVFoundation
import CoreMedia
import Foundation
import Darwin

public struct FinalizedCaptureSegment: Sendable {
    public let objectID: UUID
    public let sourceID: String
    public let segmentIndex: UInt64
    public let startedAtMs: Int64
    public let endedAtMs: Int64
    public let contentType: String
    public let url: URL
    public let sizeBytes: Int64
}

public struct CaptureCoverageGap: Sendable {
    public let sourceID: String
    public let startedAtMs: Int64
    public let endedAtMs: Int64
    public let reason: String
}

public enum SegmentRecorderEvent: Sendable {
    case finalized(FinalizedCaptureSegment)
    case coverageGap(CaptureCoverageGap)
    case sourceFailure(sourceID: String, reason: String, preservedTemporaryFile: URL?)
}

private struct SegmentMetadataSidecar: Codable {
    let schemaVersion: Int
    let sessionId: String
    let objectId: String
    let sourceId: String
    let segmentIndex: UInt64
    let startedAtMs: Int64
    let endedAtMs: Int64
    let contentType: String
    let mediaFileName: String
    let sizeBytes: Int64
}

private final class ActiveSegment {
    let objectID: UUID
    let windowIndex: UInt64
    let temporaryURL: URL
    let finalURL: URL
    let contentType: String
    let writer: AVAssetWriter
    let input: AVAssetWriterInput
    let firstTimestampNs: UInt64
    var lastEndTimestampNs: UInt64

    init(
        objectID: UUID,
        windowIndex: UInt64,
        temporaryURL: URL,
        finalURL: URL,
        contentType: String,
        writer: AVAssetWriter,
        input: AVAssetWriterInput,
        firstTimestampNs: UInt64,
        lastEndTimestampNs: UInt64
    ) {
        self.objectID = objectID
        self.windowIndex = windowIndex
        self.temporaryURL = temporaryURL
        self.finalURL = finalURL
        self.contentType = contentType
        self.writer = writer
        self.input = input
        self.firstTimestampNs = firstTimestampNs
        self.lastEndTimestampNs = lastEndTimestampNs
    }
}

/// Encodes the coordinator's bounded native sample queue to one MP4 per
/// source and segment. Call `consume` and `stop` from one dedicated engine
/// worker, never from an AVFoundation callback or UI/async-runtime thread.
/// `CaptureCoordinator` provides the bounded upstream queue (64 events and
/// 128 MiB); this sink does not create another unbounded sample queue.
public final class SegmentRecorder {
    public typealias EventHandler = @Sendable (SegmentRecorderEvent) -> Void

    private let sessionID: UUID
    private let originNanoseconds: UInt64
    private let outputDirectory: URL
    private let segmentDurationNanoseconds: UInt64
    private let eventHandler: EventHandler
    private var active: [String: ActiveSegment] = [:]
    private var nextSegmentIndex: [String: UInt64] = [:]
    private var lastEndNanoseconds: [String: UInt64] = [:]
    private var pendingDroppedCounts: [String: UInt64] = [:]
    private var stopped = false

    public init(
        sessionID: UUID,
        originNanoseconds: UInt64,
        outputDirectory: URL,
        segmentDurationSeconds: UInt32 = 30,
        onEvent: @escaping EventHandler
    ) throws {
        guard segmentDurationSeconds > 0 else {
            throw SegmentRecorderError.invalidConfiguration("segment duration must be positive")
        }
        self.sessionID = sessionID
        self.originNanoseconds = originNanoseconds
        self.outputDirectory = outputDirectory
        self.segmentDurationNanoseconds = UInt64(segmentDurationSeconds) * 1_000_000_000
        self.eventHandler = onEvent
        try FileManager.default.createDirectory(at: outputDirectory, withIntermediateDirectories: true)
    }

    public func consume(_ event: CaptureEvent) {
        guard !stopped else { return }
        switch event {
        case .sample(let sample): consume(sample)
        case .coverage(let coverage): consume(coverage)
        }
    }

    /// Finalizes all active MP4s. Temporary files are kept if AVAssetWriter or
    /// the final atomic rename fails; failures are reported with their path.
    public func stop() {
        guard !stopped else { return }
        stopped = true
        for sourceID in active.keys.sorted() {
            finalize(sourceID: sourceID)
        }
    }

    private func consume(_ sample: CaptureSample) {
        guard sample.timestampNanoseconds >= originNanoseconds else {
            eventHandler(.sourceFailure(
                sourceID: sample.sourceID,
                reason: "sample timestamp precedes the session clock origin",
                preservedTemporaryFile: active[sample.sourceID]?.temporaryURL
            ))
            return
        }

        let timestamp = sample.timestampNanoseconds
        let sampleEnd = max(timestamp &+ sampleDurationNanoseconds(sample.nativeSampleBuffer), timestamp &+ 1)
        if let priorEnd = lastEndNanoseconds[sample.sourceID], timestamp > priorEnd {
            let dropped = pendingDroppedCounts.removeValue(forKey: sample.sourceID) ?? 0
            let threshold: UInt64 = sample.source == .microphone || sample.source == .systemAudio
                ? 100_000_000
                : 100_000_000
            if dropped > 0 || timestamp - priorEnd > threshold {
                emitGap(sourceID: sample.sourceID, startNs: priorEnd, endNs: timestamp,
                        reason: dropped > 0 ? "capture queue dropped \(dropped) samples" : "sample timestamp discontinuity")
            }
        }

        let elapsed = timestamp - originNanoseconds
        let windowIndex = elapsed / segmentDurationNanoseconds
        if let current = active[sample.sourceID], current.windowIndex != windowIndex {
            finalize(sourceID: sample.sourceID)
        }

        do {
            if active[sample.sourceID] == nil {
                active[sample.sourceID] = try makeSegment(for: sample, windowIndex: windowIndex)
            }
            guard let segment = active[sample.sourceID] else { return }
            if !segment.input.isReadyForMoreMediaData {
                pendingDroppedCounts[sample.sourceID, default: 0] += 1
                lastEndNanoseconds[sample.sourceID] = sampleEnd
                return
            }
            let normalizedSample = try sampleBufferNormalizedToSessionOrigin(
                sample.nativeSampleBuffer,
                originNanoseconds: originNanoseconds
            )
            guard segment.input.append(normalizedSample) else {
                let reason = segment.writer.error?.localizedDescription ?? "AVAssetWriter rejected a sample"
                fail(sourceID: sample.sourceID, reason: reason)
                return
            }
            segment.lastEndTimestampNs = max(segment.lastEndTimestampNs, sampleEnd)
            lastEndNanoseconds[sample.sourceID] = sampleEnd
        } catch {
            fail(sourceID: sample.sourceID, reason: error.localizedDescription)
        }
    }

    private func consume(_ coverage: CaptureCoverage) {
        switch coverage {
        case .samplesDropped(let sourceID, let atNanoseconds, let count):
            if let lastEnd = lastEndNanoseconds[sourceID], atNanoseconds > lastEnd {
                emitGap(sourceID: sourceID, startNs: lastEnd, endNs: atNanoseconds,
                        reason: "capture queue dropped \(count) samples")
            }
            pendingDroppedCounts.removeValue(forKey: sourceID)
        case .sourceInterrupted(let sourceID, let atNanoseconds, let reason):
            if let lastEnd = lastEndNanoseconds[sourceID], atNanoseconds > lastEnd {
                emitGap(sourceID: sourceID, startNs: lastEnd, endNs: atNanoseconds, reason: reason)
            }
        case .sourceUnavailable(let sourceID, let atNanoseconds, let reason):
            if let lastEnd = lastEndNanoseconds[sourceID], atNanoseconds > lastEnd {
                emitGap(sourceID: sourceID, startNs: lastEnd, endNs: atNanoseconds, reason: reason)
            }
            finalize(sourceID: sourceID)
        case .sourceStarted, .sourceRecovered:
            break
        }
    }

    private func makeSegment(for sample: CaptureSample, windowIndex: UInt64) throws -> ActiveSegment {
        let sourceID = sample.sourceID
        let originalPresentation = CMSampleBufferGetPresentationTimeStamp(sample.nativeSampleBuffer)
        guard originalPresentation.isValid && originalPresentation.isNumeric else {
            throw SegmentRecorderError.writer("sample has no numeric presentation timestamp")
        }
        let index = nextSegmentIndex[sourceID, default: 0]
        let objectID = UUID()
        let temporaryURL = outputDirectory
            .appendingPathComponent(sessionID.uuidString, isDirectory: true)
            .appendingPathComponent(".\(objectID.uuidString).pending.mp4")
        let finalURL = temporaryURL.deletingLastPathComponent()
            .appendingPathComponent("\(objectID.uuidString).mp4")
        try FileManager.default.createDirectory(
            at: temporaryURL.deletingLastPathComponent(),
            withIntermediateDirectories: true
        )
        let writer = try AVAssetWriter(outputURL: temporaryURL, fileType: .mp4)
        writer.shouldOptimizeForNetworkUse = true
        let formatHint = CMSampleBufferGetFormatDescription(sample.nativeSampleBuffer)
        let settings = try outputSettings(for: sample)
        let input = AVAssetWriterInput(mediaType: mediaType(for: sample.source),
                                       outputSettings: settings,
                                       sourceFormatHint: formatHint)
        input.expectsMediaDataInRealTime = true
        guard writer.canAdd(input) else {
            throw SegmentRecorderError.writer("AVAssetWriter cannot add the \(sample.source.rawValue) input")
        }
        writer.add(input)
        guard writer.startWriting() else {
            throw SegmentRecorderError.writer(writer.error?.localizedDescription ?? "AVAssetWriter failed to start")
        }
        let presentation = CMTime(value: Int64(sample.timestampNanoseconds - originNanoseconds), timescale: 1_000_000_000)
        // The MP4 file is independently playable; segment metadata preserves
        // its session-relative placement for synchronized playback.
        writer.startSession(atSourceTime: presentation)
        nextSegmentIndex[sourceID] = index + 1
        return ActiveSegment(
            objectID: objectID,
            windowIndex: windowIndex,
            temporaryURL: temporaryURL,
            finalURL: finalURL,
            contentType: sample.source == .display || sample.source == .camera ? "video/mp4" : "audio/mp4",
            writer: writer,
            input: input,
            firstTimestampNs: sample.timestampNanoseconds,
            lastEndTimestampNs: sample.timestampNanoseconds
        )
    }

    private func outputSettings(for sample: CaptureSample) throws -> [String: Any] {
        switch sample.source {
        case .display, .camera:
            guard sample.width > 0, sample.height > 0,
                  sample.width <= 8_192, sample.height <= 8_192,
                  sample.width * sample.height <= (64 * 1_024 * 1_024 / 4) else {
                throw SegmentRecorderError.writer("video dimensions exceed the 64 MiB frame bound")
            }
            let pixels = sample.width * sample.height
            let bitRate = min(12_000_000, max(1_000_000, pixels * 5))
            return [
                AVVideoCodecKey: AVVideoCodecType.h264,
                AVVideoWidthKey: sample.width,
                AVVideoHeightKey: sample.height,
                AVVideoCompressionPropertiesKey: [
                    AVVideoAverageBitRateKey: bitRate,
                    AVVideoExpectedSourceFrameRateKey: 30,
                    AVVideoMaxKeyFrameIntervalKey: 60,
                    AVVideoAllowFrameReorderingKey: false,
                ],
            ]
        case .microphone, .systemAudio:
            guard let format = CMSampleBufferGetFormatDescription(sample.nativeSampleBuffer),
                  let asbd = CMAudioFormatDescriptionGetStreamBasicDescription(format)?.pointee,
                  asbd.mSampleRate > 0, asbd.mChannelsPerFrame > 0 else {
                throw SegmentRecorderError.writer("audio sample has no valid stream format")
            }
            return [
                AVFormatIDKey: kAudioFormatMPEG4AAC,
                AVSampleRateKey: asbd.mSampleRate,
                AVNumberOfChannelsKey: Int(asbd.mChannelsPerFrame),
                AVEncoderBitRateKey: 128_000,
            ]
        }
    }

    private func finalize(sourceID: String) {
        guard let segment = active.removeValue(forKey: sourceID) else { return }
        segment.input.markAsFinished()
        let completed = DispatchSemaphore(value: 0)
        segment.writer.finishWriting { completed.signal() }
        guard completed.wait(timeout: .now() + 15) == .success else {
            eventHandler(.sourceFailure(
                sourceID: sourceID,
                reason: "AVAssetWriter did not finish within 15 seconds",
                preservedTemporaryFile: segment.temporaryURL
            ))
            return
        }
        guard segment.writer.status == .completed,
              FileManager.default.fileExists(atPath: segment.temporaryURL.path) else {
            eventHandler(.sourceFailure(
                sourceID: sourceID,
                reason: segment.writer.error?.localizedDescription ?? "AVAssetWriter did not produce a complete MP4",
                preservedTemporaryFile: segment.temporaryURL
            ))
            return
        }
        do {
            let file = try FileHandle(forWritingTo: segment.temporaryURL)
            try file.synchronize()
            try file.close()
            guard Darwin.rename(segment.temporaryURL.path, segment.finalURL.path) == 0 else {
                throw SegmentRecorderError.fileSystem("atomic rename failed (errno \(errno))")
            }
            try synchronizeDirectory(segment.finalURL.deletingLastPathComponent())
            let attributes = try FileManager.default.attributesOfItem(atPath: segment.finalURL.path)
            let size = (attributes[.size] as? NSNumber)?.int64Value ?? 0
            guard size > 0 else { throw SegmentRecorderError.fileSystem("finalized MP4 is empty") }
            let startedAtMs = timelineMilliseconds(segment.firstTimestampNs)
            let endedAtMs = max(startedAtMs + 1, timelineMilliseconds(segment.lastEndTimestampNs))
            let segmentIndex = nextSegmentIndex[sourceID, default: 1] - 1
            try writeMetadataSidecar(
                for: segment,
                sourceID: sourceID,
                segmentIndex: segmentIndex,
                startedAtMs: startedAtMs,
                endedAtMs: endedAtMs,
                sizeBytes: size
            )
            eventHandler(.finalized(FinalizedCaptureSegment(
                objectID: segment.objectID,
                sourceID: sourceID,
                segmentIndex: segmentIndex,
                startedAtMs: startedAtMs,
                endedAtMs: endedAtMs,
                contentType: segment.contentType,
                url: segment.finalURL,
                sizeBytes: size
            )))
        } catch {
            let preservedURL = FileManager.default.fileExists(atPath: segment.finalURL.path)
                ? segment.finalURL
                : segment.temporaryURL
            eventHandler(.sourceFailure(sourceID: sourceID, reason: error.localizedDescription,
                                        preservedTemporaryFile: preservedURL))
        }
    }

    private func writeMetadataSidecar(
        for segment: ActiveSegment,
        sourceID: String,
        segmentIndex: UInt64,
        startedAtMs: Int64,
        endedAtMs: Int64,
        sizeBytes: Int64
    ) throws {
        let metadata = SegmentMetadataSidecar(
            schemaVersion: 1,
            sessionId: sessionID.uuidString.lowercased(),
            objectId: segment.objectID.uuidString.lowercased(),
            sourceId: sourceID,
            segmentIndex: segmentIndex,
            startedAtMs: startedAtMs,
            endedAtMs: endedAtMs,
            contentType: segment.contentType,
            mediaFileName: segment.finalURL.lastPathComponent,
            sizeBytes: sizeBytes
        )
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.sortedKeys]
        let contents = try encoder.encode(metadata)
        let directory = segment.finalURL.deletingLastPathComponent()
        let sidecarURL = segment.finalURL.deletingPathExtension().appendingPathExtension("metadata.json")
        let temporaryURL = directory.appendingPathComponent(".\(segment.objectID.uuidString).metadata.pending")
        guard FileManager.default.createFile(
            atPath: temporaryURL.path,
            contents: contents,
            attributes: [.posixPermissions: 0o600]
        ) else {
            throw SegmentRecorderError.fileSystem("could not create segment metadata sidecar")
        }
        let file = try FileHandle(forWritingTo: temporaryURL)
        try file.synchronize()
        try file.close()
        guard Darwin.rename(temporaryURL.path, sidecarURL.path) == 0 else {
            throw SegmentRecorderError.fileSystem("metadata sidecar atomic rename failed (errno \(errno))")
        }
        try synchronizeDirectory(directory)
    }

    private func fail(sourceID: String, reason: String) {
        let failed = active.removeValue(forKey: sourceID)
        eventHandler(.sourceFailure(sourceID: sourceID, reason: reason,
                                    preservedTemporaryFile: failed?.temporaryURL))
    }

    private func emitGap(sourceID: String, startNs: UInt64, endNs: UInt64, reason: String) {
        guard endNs > startNs,
              startNs >= originNanoseconds,
              endNs >= originNanoseconds else { return }
        let startedAtMs = Int64((startNs - originNanoseconds) / 1_000_000)
        eventHandler(.coverageGap(CaptureCoverageGap(
            sourceID: sourceID,
            startedAtMs: startedAtMs,
            endedAtMs: max(startedAtMs + 1, Int64((endNs - originNanoseconds) / 1_000_000)),
            reason: reason
        )))
    }

    private func timelineMilliseconds(_ timestamp: UInt64) -> Int64 {
        Int64((timestamp >= originNanoseconds ? timestamp - originNanoseconds : 0) / 1_000_000)
    }

    private func sampleDurationNanoseconds(_ sampleBuffer: CMSampleBuffer) -> UInt64 {
        let duration = CMSampleBufferGetDuration(sampleBuffer)
        guard duration.isValid, duration.isNumeric, duration.value > 0 else { return 0 }
        let nanoseconds = CMTimeConvertScale(duration, timescale: 1_000_000_000, method: .default).value
        return nanoseconds > 0 ? UInt64(nanoseconds) : 0
    }

    private func mediaType(for source: CaptureSource) -> AVMediaType {
        source == .display || source == .camera ? .video : .audio
    }
}

/// AVAssetWriter receives session-relative timestamps so independent source
/// files share the same zero point. Capture keeps the original monotonic
/// timestamps for gap accounting and recovery metadata.
private func sampleBufferNormalizedToSessionOrigin(_ sampleBuffer: CMSampleBuffer, originNanoseconds: UInt64) throws -> CMSampleBuffer {
    var needed: CMItemCount = 0
    var status = CMSampleBufferGetSampleTimingInfoArray(
        sampleBuffer,
        entryCount: 0,
        arrayToFill: nil,
        entriesNeededOut: &needed
    )
    guard status == noErr, needed > 0 else {
        throw SegmentRecorderError.writer("could not read sample timing information")
    }
    var timings = [CMSampleTimingInfo](repeating: CMSampleTimingInfo(duration: .invalid, presentationTimeStamp: .invalid, decodeTimeStamp: .invalid), count: Int(needed))
    status = timings.withUnsafeMutableBufferPointer { buffer in
        CMSampleBufferGetSampleTimingInfoArray(
            sampleBuffer,
            entryCount: needed,
            arrayToFill: buffer.baseAddress,
            entriesNeededOut: nil
        )
    }
    guard status == noErr else {
        throw SegmentRecorderError.writer("could not copy sample timing information")
    }
    let origin = CMTime(value: Int64(originNanoseconds), timescale: 1_000_000_000)
    for index in timings.indices {
        if timings[index].presentationTimeStamp.isValid && timings[index].presentationTimeStamp.isNumeric {
            timings[index].presentationTimeStamp = CMTimeSubtract(timings[index].presentationTimeStamp, origin)
        }
        if timings[index].decodeTimeStamp.isValid && timings[index].decodeTimeStamp.isNumeric {
            timings[index].decodeTimeStamp = CMTimeSubtract(timings[index].decodeTimeStamp, origin)
        }
    }
    var copy: CMSampleBuffer?
    status = timings.withUnsafeBufferPointer { buffer in
        CMSampleBufferCreateCopyWithNewTiming(
            allocator: kCFAllocatorDefault,
            sampleBuffer: sampleBuffer,
            sampleTimingEntryCount: needed,
            sampleTimingArray: buffer.baseAddress!,
            sampleBufferOut: &copy
        )
    }
    guard status == noErr, let copy else {
        throw SegmentRecorderError.writer("could not normalize sample timestamps")
    }
    return copy
}

private enum SegmentRecorderError: Error, LocalizedError {
    case invalidConfiguration(String)
    case writer(String)
    case fileSystem(String)

    var errorDescription: String? {
        switch self {
        case .invalidConfiguration(let message), .writer(let message), .fileSystem(let message): message
        }
    }
}

private func synchronizeDirectory(_ url: URL) throws {
    let descriptor = Darwin.open(url.path, O_RDONLY)
    guard descriptor >= 0 else {
        throw SegmentRecorderError.fileSystem("could not open output directory for fsync (errno \(errno))")
    }
    defer { _ = Darwin.close(descriptor) }
    guard Darwin.fsync(descriptor) == 0 else {
        throw SegmentRecorderError.fileSystem("could not fsync output directory (errno \(errno))")
    }
}
