import AVFoundation
import CoreMedia
import Foundation
import Darwin
import UniformTypeIdentifiers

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

/// Durable identity and timeline binding written before AVAssetWriter starts.
/// It lets the next launch account for a temporary MP4 without guessing its
/// source or interval from its object ID.
private struct SegmentRecoverySidecar: Codable {
    let schemaVersion: Int
    var state: String
    let sessionId: String
    let objectId: String
    let sourceId: String
    let segmentIndex: UInt64
    let timelineOriginNanoseconds: UInt64
    let firstTimestampNanoseconds: UInt64
    var lastAcceptedTimestampNanoseconds: UInt64
    let startedAtMs: Int64
    let contentType: String
    let pendingMediaFileName: String
    let finalMediaFileName: String
    var interruptionEventAtMs: Int64?
    var partialMediaPresent: Bool?
    var safeByteLength: UInt64?
    var safeEndTimestampNanoseconds: UInt64?
}

private struct SourceSilenceCoverage {
    var nextGapStartNanoseconds: UInt64
    var gapIsActive: Bool
}

private final class ActiveSegment {
    let objectID: UUID
    let windowIndex: UInt64
    let temporaryURL: URL
    let finalURL: URL
    let recoveryURL: URL
    var lastRecoveryCheckpointAtNs: UInt64
    let contentType: String
    let writer: AVAssetWriter
    let input: AVAssetWriterInput
    let outputSink: CMAFSegmentOutputSink
    let firstTimestampNs: UInt64
    let closeDeadlineNanoseconds: UInt64
    var lastEndTimestampNs: UInt64

    init(
        objectID: UUID,
        windowIndex: UInt64,
        temporaryURL: URL,
        finalURL: URL,
        recoveryURL: URL,
        contentType: String,
        writer: AVAssetWriter,
        input: AVAssetWriterInput,
        outputSink: CMAFSegmentOutputSink,
        firstTimestampNs: UInt64,
        closeDeadlineNanoseconds: UInt64,
        lastEndTimestampNs: UInt64
    ) {
        self.objectID = objectID
        self.windowIndex = windowIndex
        self.temporaryURL = temporaryURL
        self.finalURL = finalURL
        self.recoveryURL = recoveryURL
        self.lastRecoveryCheckpointAtNs = firstTimestampNs
        self.contentType = contentType
        self.writer = writer
        self.input = input
        self.outputSink = outputSink
        self.firstTimestampNs = firstTimestampNs
        self.closeDeadlineNanoseconds = closeDeadlineNanoseconds
        self.lastEndTimestampNs = lastEndTimestampNs
    }
}

/// AVAssetWriter's segment delegate takes over file output. Persist each CMAF
/// initialization/media segment in callback order to the object's staging file.
private final class CMAFSegmentOutputSink: NSObject, AVAssetWriterDelegate, @unchecked Sendable {
    private let destination: URL
    private let recoveryURL: URL
    private let firstTimestampNs: UInt64
    private let lock = NSLock()
    private var handle: FileHandle?
    private var failure: String?
    private var recoverySidecar: SegmentRecoverySidecar

    init(destination: URL, recoveryURL: URL, recoverySidecar: SegmentRecoverySidecar,
         firstTimestampNs: UInt64) {
        self.destination = destination
        self.recoveryURL = recoveryURL
        self.recoverySidecar = recoverySidecar
        self.firstTimestampNs = firstTimestampNs
    }

    func assetWriter(_ writer: AVAssetWriter, didOutputSegmentData segmentData: Data,
                     segmentType: AVAssetSegmentType, segmentReport: AVAssetSegmentReport?) {
        lock.lock(); defer { lock.unlock() }
        guard failure == nil else { return }
        do {
            if handle == nil {
                if !FileManager.default.fileExists(atPath: destination.path),
                   !FileManager.default.createFile(atPath: destination.path, contents: nil,
                                                   attributes: [.posixPermissions: 0o600]) {
                    throw SegmentRecorderError.fileSystem("could not create CMAF staging object")
                }
                handle = try FileHandle(forWritingTo: destination)
            }
            try handle?.seekToEnd()
            try handle?.write(contentsOf: segmentData)
            try handle?.synchronize()
            if segmentType == .separable,
               let report = segmentReport,
               let track = report.trackReports.first,
               track.earliestPresentationTimeStamp.isNumeric,
               track.duration.isNumeric {
                let endpoint = CMTimeAdd(track.earliestPresentationTimeStamp, track.duration)
                let scaled = CMTimeConvertScale(endpoint, timescale: 1_000_000_000, method: .roundTowardPositiveInfinity)
                if scaled.isNumeric, scaled.value > 0,
                   UInt64(scaled.value) <= UInt64.max - firstTimestampNs,
                   let handle {
                    let safeEnd = firstTimestampNs + UInt64(scaled.value)
                    recoverySidecar.safeByteLength = handle.offsetInFile
                    recoverySidecar.safeEndTimestampNanoseconds = safeEnd
                    recoverySidecar.lastAcceptedTimestampNanoseconds = max(
                        recoverySidecar.lastAcceptedTimestampNanoseconds, safeEnd
                    )
                    try writeRecoverySidecar(recoverySidecar, to: recoveryURL)
                }
            }
        } catch { failure = error.localizedDescription }
    }

    func persistAcceptedTimestamp(_ timestampNanoseconds: UInt64) throws {
        lock.lock(); defer { lock.unlock() }
        guard failure == nil else { throw SegmentRecorderError.fileSystem("CMAF output failed: \(failure!)") }
        recoverySidecar.lastAcceptedTimestampNanoseconds = max(
            recoverySidecar.lastAcceptedTimestampNanoseconds, timestampNanoseconds
        )
        try writeRecoverySidecar(recoverySidecar, to: recoveryURL)
    }

    func finish() throws {
        lock.lock(); defer { lock.unlock() }
        if let failure { throw SegmentRecorderError.fileSystem("CMAF segment output failed: \(failure)") }
        guard let handle else { throw SegmentRecorderError.fileSystem("AVAssetWriter emitted no CMAF data") }
        try handle.synchronize()
        try handle.close()
        self.handle = nil
    }
}

/// Encodes the coordinator's bounded native sample queue to one MP4 per
/// source and segment. Calls are serialized on a private queue so deadline
/// finalization cannot race sample appends. `CaptureCoordinator` provides the
/// bounded upstream queue (64 events and 128 MiB); this sink does not create
/// another unbounded sample queue.
public final class SegmentRecorder {
    public typealias EventHandler = @Sendable (SegmentRecorderEvent) -> Void
    private let expectedSilenceNanoseconds: UInt64 = 1_000_000_000
    private let maximumGapIntervalNanoseconds: UInt64 = 1_000_000_000

    private let sessionID: UUID
    private let originNanoseconds: UInt64
    private let outputDirectory: URL
    private let segmentDurationNanoseconds: UInt64
    private let eventHandler: EventHandler
    private let stateQueue = DispatchQueue(label: "by.beloai.proctoring.segment-recorder")
    private let rotationTimer: DispatchSourceTimer
    private var active: [String: ActiveSegment] = [:]
    private var nextSegmentIndex: [String: UInt64] = [:]
    private var lastEndNanoseconds: [String: UInt64] = [:]
    private var pendingDroppedCounts: [String: UInt64] = [:]
    private var firstPendingDroppedTimestampNanoseconds: [String: UInt64] = [:]
    private var lastPendingDroppedEndNanoseconds: [String: UInt64] = [:]
    private var lastReportedGapEndNanoseconds: [String: UInt64] = [:]
    private var silenceCoverage: [String: SourceSilenceCoverage] = [:]
    private var stopped = false

    public init(
        sessionID: UUID,
        originNanoseconds: UInt64,
        outputDirectory: URL,
        nextSegmentIndices: [String: UInt64] = [:],
        segmentDurationSeconds: UInt32 = 30,
        onEvent: @escaping EventHandler
    ) throws {
        guard segmentDurationSeconds > 0 else {
            throw SegmentRecorderError.invalidConfiguration("segment duration must be positive")
        }
        self.sessionID = sessionID
        self.originNanoseconds = originNanoseconds
        self.outputDirectory = outputDirectory
        self.nextSegmentIndex = nextSegmentIndices
        self.segmentDurationNanoseconds = UInt64(segmentDurationSeconds) * 1_000_000_000
        self.eventHandler = onEvent
        try FileManager.default.createDirectory(at: outputDirectory, withIntermediateDirectories: true)
        let timer = DispatchSource.makeTimerSource(queue: stateQueue)
        self.rotationTimer = timer
        timer.schedule(deadline: .now() + .milliseconds(100), repeating: .milliseconds(100), leeway: .milliseconds(20))
        timer.setEventHandler { [weak self] in
            guard let self else { return }
            self.flushDueSegmentsOnQueue(nowNanoseconds: hostTimeNanoseconds())
        }
        timer.resume()
    }

    public func consume(_ event: CaptureEvent) {
        stateQueue.sync {
            guard !stopped else { return }
            switch event {
            case .sample(let sample): consume(sample)
            case .coverage(let coverage): consume(coverage)
            }
        }
    }

    /// Test-target-only backpressure path for synthetic CI inputs. Live capture
    /// continues to drop samples when the writer is not ready; deterministic
    /// fixture producers wait for the writer so host scheduling cannot create
    /// artificial coverage gaps.
    func consumeVirtualFixtureSample(_ sample: CaptureSample, videoEncoderSpecification: [String: Bool]) {
        stateQueue.sync {
            guard !stopped else { return }
            consume(sample, fixtureVideoEncoderSpecification: videoEncoderSpecification)
        }
    }

    // CI can encode deterministic sources one at a time on runner VMs with a
    // limited VideoToolbox encoder pool.
    func finishVirtualFixtureSource(_ sourceID: String) {
        stateQueue.sync { finalize(sourceID: sourceID) }
    }

    /// Deterministic/manual deadline check using the same monotonic clock as
    /// capture timestamps. A recorder-owned timer calls this check while live.
    public func flushDueSegments(nowNanoseconds: UInt64) {
        stateQueue.sync { flushDueSegmentsOnQueue(nowNanoseconds: nowNanoseconds) }
    }

    private func flushDueSegmentsOnQueue(nowNanoseconds: UInt64) {
        guard !stopped else { return }
        tickSilenceCoverage(nowNanoseconds: nowNanoseconds)
        for sourceID in active.keys.sorted() {
            guard let segment = active[sourceID],
                  nowNanoseconds >= segment.closeDeadlineNanoseconds else { continue }
            finalize(sourceID: sourceID)
        }
    }

    /// Finalizes all active MP4s. Temporary files are kept if AVAssetWriter or
    /// the final atomic rename fails; failures are reported with their path.
    public func stop() {
        stateQueue.sync {
            guard !stopped else { return }
            stopped = true
            rotationTimer.cancel()
            for sourceID in pendingDroppedCounts.keys.sorted() {
                emitPendingWriterDropGap(sourceID: sourceID)
            }
            // A zero origin is used by media-timeline fixtures whose PTS is
            // not in the host clock domain. Do not compare those timestamps
            // with wall-clock host time during stop.
            if originNanoseconds > 0 {
                let stopTime = hostTimeNanoseconds()
                for sourceID in silenceCoverage.keys.sorted() {
                    closeSilenceCoverage(sourceID: sourceID, through: stopTime, force: false,
                                         reason: "source produced no samples before capture stopped")
                }
            }
            for sourceID in active.keys.sorted() {
                finalize(sourceID: sourceID)
            }
        }
    }

    private func consume(_ sample: CaptureSample, fixtureVideoEncoderSpecification: [String: Bool]? = nil) {
        guard sample.timestampNanoseconds >= originNanoseconds else {
            eventHandler(.sourceFailure(
                sourceID: sample.sourceID,
                reason: "sample timestamp precedes the session clock origin",
                preservedTemporaryFile: active[sample.sourceID]?.temporaryURL
            ))
            return
        }

        let timestamp = sample.timestampNanoseconds
        let sampleEnd = sampleIntervalEnd(
            startNanoseconds: timestamp,
            durationNanoseconds: sampleDurationNanoseconds(sample.nativeSampleBuffer)
        )
        if originNanoseconds > 0 {
            closeSilenceCoverage(sourceID: sample.sourceID, through: timestamp, force: false,
                                 reason: "source produced no samples after start or recovery")
            silenceCoverage[sample.sourceID] = SourceSilenceCoverage(
                nextGapStartNanoseconds: sampleEnd,
                gapIsActive: false
            )
        }
        let dropped = pendingDroppedCounts[sample.sourceID] ?? 0
        if dropped > 0 {
            emitPendingWriterDropGap(sourceID: sample.sourceID, through: timestamp)
        }

        let elapsed = timestamp - originNanoseconds
        let windowIndex = elapsed / segmentDurationNanoseconds
        if let current = active[sample.sourceID], current.windowIndex != windowIndex {
            finalize(sourceID: sample.sourceID)
        }

        do {
            if active[sample.sourceID] == nil {
                active[sample.sourceID] = try makeSegment(
                    for: sample, windowIndex: windowIndex,
                    fixtureVideoEncoderSpecification: fixtureVideoEncoderSpecification
                )
            }
            guard let segment = active[sample.sourceID] else { return }
            if fixtureVideoEncoderSpecification != nil {
                let readinessDeadline = DispatchTime.now() + .seconds(15)
                while !segment.input.isReadyForMoreMediaData {
                    guard segment.writer.status == .writing else {
                        fail(sourceID: sample.sourceID,
                             reason: writerFailure(segment.writer.error, stage: "waiting for input", windowIndex: windowIndex))
                        return
                    }
                    guard DispatchTime.now() < readinessDeadline else {
                        fail(sourceID: sample.sourceID, reason: "timed out waiting for AVAssetWriter fixture input readiness")
                        return
                    }
                    Thread.sleep(forTimeInterval: 0.001)
                }
            }
            if !segment.input.isReadyForMoreMediaData {
                pendingDroppedCounts[sample.sourceID, default: 0] += 1
                firstPendingDroppedTimestampNanoseconds[sample.sourceID] = min(
                    firstPendingDroppedTimestampNanoseconds[sample.sourceID] ?? timestamp,
                    timestamp
                )
                lastPendingDroppedEndNanoseconds[sample.sourceID] = max(
                    lastPendingDroppedEndNanoseconds[sample.sourceID] ?? sampleEnd,
                    sampleEnd
                )
                return
            }
            let normalizedSample = try sampleBufferNormalizedToObjectOrigin(
                sample.nativeSampleBuffer,
                objectOriginNanoseconds: segment.firstTimestampNs,
                presentationTimeScale: fixtureVideoEncoderSpecification != nil && mediaType(for: sample.source) == .video
                    ? 30 : nil
            )
            guard segment.input.append(normalizedSample) else {
                let reason = writerFailure(segment.writer.error, stage: "appending a sample", windowIndex: windowIndex)
                fail(sourceID: sample.sourceID, reason: reason)
                return
            }
            segment.lastEndTimestampNs = max(segment.lastEndTimestampNs, sampleEnd)
            lastEndNanoseconds[sample.sourceID] = max(
                lastEndNanoseconds[sample.sourceID] ?? sampleEnd,
                sampleEnd
            )
            lastReportedGapEndNanoseconds.removeValue(forKey: sample.sourceID)
            if sample.timestampNanoseconds >= segment.lastRecoveryCheckpointAtNs,
               sample.timestampNanoseconds - segment.lastRecoveryCheckpointAtNs >= 1_000_000_000 {
                try segment.outputSink.persistAcceptedTimestamp(sampleEnd)
                segment.lastRecoveryCheckpointAtNs = sample.timestampNanoseconds
            }
        } catch {
            fail(sourceID: sample.sourceID, reason: error.localizedDescription)
        }
    }

    private func consume(_ coverage: CaptureCoverage) {
        switch coverage {
        case .samplesDropped(let sourceID, let atNanoseconds, let count):
            if let start = lastEndNanoseconds[sourceID]
                ?? firstPendingDroppedTimestampNanoseconds[sourceID], atNanoseconds > start {
                emitGap(sourceID: sourceID, startNs: start, endNs: atNanoseconds,
                        reason: "capture queue dropped \(count) samples")
            }
            emitPendingWriterDropGap(sourceID: sourceID, through: atNanoseconds)
            clearPendingWriterDrops(sourceID: sourceID)
            silenceCoverage[sourceID] = SourceSilenceCoverage(
                nextGapStartNanoseconds: max(atNanoseconds, originNanoseconds), gapIsActive: false
            )
        case .sourceInterrupted(let sourceID, let atNanoseconds, let reason):
            closeSilenceCoverage(sourceID: sourceID, through: atNanoseconds, force: true, reason: reason)
            if let lastEnd = lastEndNanoseconds[sourceID], atNanoseconds > lastEnd {
                emitGap(sourceID: sourceID, startNs: lastEnd, endNs: atNanoseconds, reason: reason)
            }
            emitPendingWriterDropGap(sourceID: sourceID, through: atNanoseconds)
            clearPendingWriterDrops(sourceID: sourceID)
            silenceCoverage.removeValue(forKey: sourceID)
        case .sourceUnavailable(let sourceID, let atNanoseconds, let reason):
            closeSilenceCoverage(sourceID: sourceID, through: atNanoseconds, force: true, reason: reason)
            if let lastEnd = lastEndNanoseconds[sourceID], atNanoseconds > lastEnd {
                emitGap(sourceID: sourceID, startNs: lastEnd, endNs: atNanoseconds, reason: reason)
            }
            emitPendingWriterDropGap(sourceID: sourceID, through: atNanoseconds)
            clearPendingWriterDrops(sourceID: sourceID)
            silenceCoverage.removeValue(forKey: sourceID)
            finalize(sourceID: sourceID)
        case .sourceStarted(let sourceID, let atNanoseconds),
             .sourceRecovered(let sourceID, let atNanoseconds):
            silenceCoverage[sourceID] = SourceSilenceCoverage(
                nextGapStartNanoseconds: max(atNanoseconds, originNanoseconds), gapIsActive: false
            )
        }
    }

    private func tickSilenceCoverage(nowNanoseconds: UInt64) {
        for sourceID in silenceCoverage.keys.sorted() {
            guard var coverage = silenceCoverage[sourceID],
                  nowNanoseconds >= coverage.nextGapStartNanoseconds,
                  nowNanoseconds - coverage.nextGapStartNanoseconds >= expectedSilenceNanoseconds else { continue }
            let (chunkEnd, overflow) = coverage.nextGapStartNanoseconds
                .addingReportingOverflow(maximumGapIntervalNanoseconds)
            let end = overflow ? nowNanoseconds : min(nowNanoseconds, chunkEnd)
            emitGap(sourceID: sourceID, startNs: coverage.nextGapStartNanoseconds, endNs: end,
                    reason: "source produced no samples after start or recovery")
            coverage.nextGapStartNanoseconds = end
            coverage.gapIsActive = true
            silenceCoverage[sourceID] = coverage
        }
    }

    private func closeSilenceCoverage(sourceID: String, through endNanoseconds: UInt64,
                                      force: Bool, reason: String) {
        guard var coverage = silenceCoverage[sourceID],
              endNanoseconds > coverage.nextGapStartNanoseconds else { return }
        let duration = endNanoseconds - coverage.nextGapStartNanoseconds
        guard force || coverage.gapIsActive || duration >= expectedSilenceNanoseconds else { return }
        while coverage.nextGapStartNanoseconds < endNanoseconds {
            let (chunkEnd, overflow) = coverage.nextGapStartNanoseconds
                .addingReportingOverflow(maximumGapIntervalNanoseconds)
            let intervalEnd = overflow ? endNanoseconds : min(endNanoseconds, chunkEnd)
            emitGap(sourceID: sourceID, startNs: coverage.nextGapStartNanoseconds,
                    endNs: intervalEnd, reason: reason)
            coverage.nextGapStartNanoseconds = intervalEnd
            coverage.gapIsActive = true
        }
        silenceCoverage[sourceID] = coverage
    }

    private func makeSegment(
        for sample: CaptureSample, windowIndex: UInt64, fixtureVideoEncoderSpecification: [String: Bool]?
    ) throws -> ActiveSegment {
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
        let recoveryURL = temporaryURL.deletingLastPathComponent()
            .appendingPathComponent(".\(objectID.uuidString).recovery.json")
        try FileManager.default.createDirectory(
            at: temporaryURL.deletingLastPathComponent(),
            withIntermediateDirectories: true
        )
        let contentType = sample.source == .display || sample.source == .camera ? "video/mp4" : "audio/mp4"
        let recovery = SegmentRecoverySidecar(
            schemaVersion: 1,
            state: "active",
            sessionId: sessionID.uuidString.lowercased(),
            objectId: objectID.uuidString.lowercased(),
            sourceId: sourceID,
            segmentIndex: index,
            timelineOriginNanoseconds: originNanoseconds,
            firstTimestampNanoseconds: sample.timestampNanoseconds,
            lastAcceptedTimestampNanoseconds: sample.timestampNanoseconds,
            startedAtMs: max(1, timelineMilliseconds(sample.timestampNanoseconds)),
            contentType: contentType,
            pendingMediaFileName: temporaryURL.lastPathComponent,
            finalMediaFileName: finalURL.lastPathComponent,
            interruptionEventAtMs: nil,
            partialMediaPresent: nil,
            safeByteLength: nil,
            safeEndTimestampNanoseconds: nil
        )
        guard let mp4Type = UTType(AVFileType.mp4.rawValue) else {
            throw SegmentRecorderError.writer("MP4 content type is unavailable")
        }
        let writer = AVAssetWriter(contentType: mp4Type)
        writer.shouldOptimizeForNetworkUse = true
        // Delegate output keeps the closed object as init + CMAF media segment;
        // normal file-output mode would defragment it at successful finish.
        writer.outputFileTypeProfile = .mpeg4CMAFCompliant
        writer.preferredOutputSegmentInterval = CMTime(value: 2, timescale: 1)
        writer.initialSegmentStartTime = .zero
        let formatHint = CMSampleBufferGetFormatDescription(sample.nativeSampleBuffer)
        let mediaType = mediaType(for: sample.source)
        var settings = try outputSettings(for: sample)
        if mediaType == .video, let fixtureVideoEncoderSpecification {
            settings[AVVideoEncoderSpecificationKey] = fixtureVideoEncoderSpecification
        }
        let input = AVAssetWriterInput(mediaType: mediaType,
                                       outputSettings: settings,
                                       sourceFormatHint: formatHint)
        if mediaType == .video, fixtureVideoEncoderSpecification != nil {
            input.mediaTimeScale = 30
        }
        input.expectsMediaDataInRealTime = fixtureVideoEncoderSpecification == nil
        guard writer.canAdd(input) else {
            throw SegmentRecorderError.writer("AVAssetWriter cannot add the \(sample.source.rawValue) input")
        }
        writer.add(input)
        let outputSink = CMAFSegmentOutputSink(destination: temporaryURL, recoveryURL: recoveryURL,
                                               recoverySidecar: recovery, firstTimestampNs: sample.timestampNanoseconds)
        writer.delegate = outputSink
        // The marker is fully durable before AVAssetWriter starts creating or
        // mutating the output file.
        try writeRecoverySidecar(recovery, to: recoveryURL)
        guard writer.startWriting() else {
            throw SegmentRecorderError.writer(writerFailure(writer.error, stage: "starting", windowIndex: windowIndex))
        }
        // Every object starts at presentation time zero. Its sidecar keeps the
        // session-relative interval for synchronized playback.
        writer.startSession(atSourceTime: .zero)
        nextSegmentIndex[sourceID] = index + 1
        let nextBoundaryIndex = windowIndex == UInt64.max ? UInt64.max : windowIndex + 1
        let boundaryOffset = nextBoundaryIndex.multipliedReportingOverflow(by: segmentDurationNanoseconds)
        let absoluteBoundary = originNanoseconds.addingReportingOverflow(boundaryOffset.partialValue)
        let closeDeadline = boundaryOffset.overflow || absoluteBoundary.overflow
            ? UInt64.max
            : absoluteBoundary.partialValue
        return ActiveSegment(
            objectID: objectID,
            windowIndex: windowIndex,
            temporaryURL: temporaryURL,
            finalURL: finalURL,
            recoveryURL: recoveryURL,
            contentType: contentType,
            writer: writer,
            input: input,
            outputSink: outputSink,
            firstTimestampNs: sample.timestampNanoseconds,
            closeDeadlineNanoseconds: closeDeadline,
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
                reason: writerFailure(segment.writer.error, stage: "finishing", windowIndex: segment.windowIndex),
                preservedTemporaryFile: segment.temporaryURL
            ))
            return
        }
        do {
            try segment.outputSink.persistAcceptedTimestamp(segment.lastEndTimestampNs)
            try segment.outputSink.finish()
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
            let endedAtMs = max(startedAtMs == Int64.max ? Int64.max : startedAtMs + 1,
                                timelineMilliseconds(segment.lastEndTimestampNs))
            let segmentIndex = nextSegmentIndex[sourceID, default: 1] - 1
            try writeMetadataSidecar(
                for: segment,
                sourceID: sourceID,
                segmentIndex: segmentIndex,
                startedAtMs: startedAtMs,
                endedAtMs: endedAtMs,
                sizeBytes: size
            )
            try FileManager.default.removeItem(at: segment.recoveryURL)
            try synchronizeDirectory(segment.recoveryURL.deletingLastPathComponent())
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
        emitPendingWriterDropGap(sourceID: sourceID)
        let failed = active.removeValue(forKey: sourceID)
        eventHandler(.sourceFailure(sourceID: sourceID, reason: reason,
                                    preservedTemporaryFile: failed?.temporaryURL))
    }

    private func emitPendingWriterDropGap(sourceID: String, through: UInt64? = nil) {
        let dropped = pendingDroppedCounts[sourceID] ?? 0
        guard dropped > 0 else { return }
        let end = max(lastPendingDroppedEndNanoseconds[sourceID] ?? 0, through ?? 0)
        guard let missing = droppedSampleCoverageRange(
            lastAcceptedEndNanoseconds: lastEndNanoseconds[sourceID],
            firstDroppedTimestampNanoseconds: firstPendingDroppedTimestampNanoseconds[sourceID],
            resumedAtNanoseconds: end
        ) else { return }
        pendingDroppedCounts.removeValue(forKey: sourceID)
        firstPendingDroppedTimestampNanoseconds.removeValue(forKey: sourceID)
        lastPendingDroppedEndNanoseconds.removeValue(forKey: sourceID)
        emitGap(sourceID: sourceID, startNs: missing.lowerBound, endNs: missing.upperBound,
                reason: "capture writer dropped \(dropped) samples")
    }

    private func clearPendingWriterDrops(sourceID: String) {
        pendingDroppedCounts.removeValue(forKey: sourceID)
        firstPendingDroppedTimestampNanoseconds.removeValue(forKey: sourceID)
        lastPendingDroppedEndNanoseconds.removeValue(forKey: sourceID)
    }

    private func emitGap(sourceID: String, startNs: UInt64, endNs: UInt64, reason: String) {
        guard let unreported = unreportedCoverageGapRange(
            startNanoseconds: startNs,
            endNanoseconds: endNs,
            lastReportedEndNanoseconds: lastReportedGapEndNanoseconds[sourceID]
        ),
              unreported.lowerBound >= originNanoseconds,
              endNs >= originNanoseconds else { return }
        lastReportedGapEndNanoseconds[sourceID] = unreported.upperBound
        let startedAtMs = Int64((unreported.lowerBound - originNanoseconds) / 1_000_000)
        eventHandler(.coverageGap(CaptureCoverageGap(
            sourceID: sourceID,
            startedAtMs: startedAtMs,
            endedAtMs: max(startedAtMs == Int64.max ? Int64.max : startedAtMs + 1,
                           Int64(min((unreported.upperBound - originNanoseconds) / 1_000_000,
                                     UInt64(Int64.max)))),
            reason: reason
        )))
    }

    private func timelineMilliseconds(_ timestamp: UInt64) -> Int64 {
        let milliseconds = (timestamp >= originNanoseconds ? timestamp - originNanoseconds : 0) / 1_000_000
        return Int64(min(milliseconds, UInt64(Int64.max)))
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

func sampleIntervalEnd(startNanoseconds: UInt64, durationNanoseconds: UInt64) -> UInt64 {
    let duration = max(durationNanoseconds, 1)
    let (end, overflow) = startNanoseconds.addingReportingOverflow(duration)
    return overflow ? UInt64.max : end
}

/// Returns the media interval whose samples were lost before capture resumed.
/// When no sample has been accepted yet, the first dropped timestamp is the
/// earliest safe point from which to mark missing coverage.
func droppedSampleCoverageRange(
    lastAcceptedEndNanoseconds: UInt64?,
    firstDroppedTimestampNanoseconds: UInt64?,
    resumedAtNanoseconds: UInt64
) -> Range<UInt64>? {
    guard let start = lastAcceptedEndNanoseconds ?? firstDroppedTimestampNanoseconds,
          resumedAtNanoseconds > start else { return nil }
    return start..<resumedAtNanoseconds
}

func unreportedCoverageGapRange(
    startNanoseconds: UInt64,
    endNanoseconds: UInt64,
    lastReportedEndNanoseconds: UInt64?
) -> Range<UInt64>? {
    let start = max(startNanoseconds, lastReportedEndNanoseconds ?? startNanoseconds)
    guard endNanoseconds > start else { return nil }
    return start..<endNanoseconds
}

/// AVAssetWriter receives object-local timestamps. Capture keeps original
/// monotonic timestamps for coverage and recovery metadata.
private func sampleBufferNormalizedToObjectOrigin(
    _ sampleBuffer: CMSampleBuffer, objectOriginNanoseconds: UInt64, presentationTimeScale: CMTimeScale?
) throws -> CMSampleBuffer {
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
    let origin = CMTime(value: Int64(objectOriginNanoseconds), timescale: 1_000_000_000)
    for index in timings.indices {
        if timings[index].presentationTimeStamp.isValid && timings[index].presentationTimeStamp.isNumeric {
            let relativeTime = CMTimeSubtract(timings[index].presentationTimeStamp, origin)
            // The synthetic 30 fps source is measured in integer nanoseconds.
            // Snap to exact frame ticks even when an interrupted window starts late.
            timings[index].presentationTimeStamp = presentationTimeScale.map {
                CMTimeConvertScale(relativeTime, timescale: $0, method: .roundHalfAwayFromZero)
            } ?? relativeTime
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

private func writerFailure(_ error: Error?, stage: String, windowIndex: UInt64) -> String {
    let context = "AVAssetWriter failed while \(stage) window \(windowIndex)"
    guard let error = error as NSError? else { return context }
    let cause = error.userInfo[NSUnderlyingErrorKey] as? NSError
    let underlying = cause.map { "; underlying \($0.domain) \($0.code)" } ?? ""
    return "\(context): \(error.localizedDescription) (\(error.domain) \(error.code)\(underlying))"
}

private func writeRecoverySidecar(_ sidecar: SegmentRecoverySidecar, to destination: URL) throws {
    let encoder = JSONEncoder()
    encoder.outputFormatting = [.sortedKeys]
    let contents = try encoder.encode(sidecar)
    let directory = destination.deletingLastPathComponent()
    let temporaryURL = directory.appendingPathComponent(".\(sidecar.objectId).recovery.pending")
    guard FileManager.default.createFile(atPath: temporaryURL.path, contents: contents,
                                         attributes: [.posixPermissions: 0o600]) else {
        throw SegmentRecorderError.fileSystem("could not create segment recovery sidecar")
    }
    let file = try FileHandle(forWritingTo: temporaryURL)
    try file.synchronize()
    try file.close()
    guard Darwin.rename(temporaryURL.path, destination.path) == 0 else {
        throw SegmentRecorderError.fileSystem("segment recovery sidecar atomic rename failed (errno \(errno))")
    }
    try synchronizeDirectory(directory)
}

private func hostTimeNanoseconds() -> UInt64 {
    let hostTime = CMClockGetTime(CMClockGetHostTimeClock())
    guard hostTime.isValid, hostTime.isNumeric else { return 0 }
    let nanoseconds = CMTimeConvertScale(hostTime, timescale: 1_000_000_000,
                                         method: .roundTowardPositiveInfinity)
    return nanoseconds.isNumeric && nanoseconds.value > 0 ? UInt64(nanoseconds.value) : 0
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
