@preconcurrency import AVFoundation
import CoreGraphics
import CoreMedia
import CoreVideo
import ScreenCaptureKit
import Foundation

public enum CaptureSource: String, Sendable {
    case display
    case camera
    case microphone
    case systemAudio
}

public enum CaptureCoverage: Sendable {
    case sourceStarted(sourceID: String, atNanoseconds: UInt64)
    case sourceInterrupted(sourceID: String, atNanoseconds: UInt64, reason: String)
    case sourceRecovered(sourceID: String, atNanoseconds: UInt64)
    case sourceUnavailable(sourceID: String, atNanoseconds: UInt64, reason: String)
    case samplesDropped(sourceID: String, atNanoseconds: UInt64, count: UInt64)
}

/// A native capture sample. Video is packed BGRA; audio retains its CoreMedia
/// sample buffer and ASBD in `formatDescription`.
public struct CaptureSample: @unchecked Sendable {
    public let source: CaptureSource
    public let sourceID: String
    /// Nanoseconds in CoreMedia's host clock domain, shared by all sources.
    public let timestampNanoseconds: UInt64
    public let width: Int
    public let height: Int
    public let bytesPerRow: Int
    public let formatDescription: String
    /// The native sample buffer is retained until a consumer handles it. This
    /// avoids a second full frame allocation on the capture callback path.
    public let nativeSampleBuffer: CMSampleBuffer
    public let payloadByteCount: Int

    /// Raw bytes are copied lazily for analysis consumers. The recording path
    /// passes `nativeSampleBuffer` straight to AVAssetWriter for hardware encode.
    public var payload: Data {
        if source == .display || source == .camera {
            guard let pixelBuffer = CMSampleBufferGetImageBuffer(nativeSampleBuffer) else { return Data() }
            CVPixelBufferLockBaseAddress(pixelBuffer, .readOnly)
            defer { CVPixelBufferUnlockBaseAddress(pixelBuffer, .readOnly) }
            guard let base = CVPixelBufferGetBaseAddress(pixelBuffer) else { return Data() }
            return Data(bytes: base, count: payloadByteCount)
        }
        guard let block = CMSampleBufferGetDataBuffer(nativeSampleBuffer) else { return Data() }
        var data = Data(count: payloadByteCount)
        let status = data.withUnsafeMutableBytes { bytes in
            guard let destination = bytes.baseAddress else { return noErr }
            return CMBlockBufferCopyDataBytes(block, atOffset: 0, dataLength: payloadByteCount, destination: destination)
        }
        return status == kCMBlockBufferNoErr ? data : Data()
    }
}

public enum CaptureEvent: Sendable {
    case sample(CaptureSample)
    case coverage(CaptureCoverage)
}

func captureSourceIDsForAVDevices(cameraID: String?, microphoneID: String?) -> [String] {
    [cameraID.map { "camera:\($0)" }, microphoneID.map { "microphone:\($0)" }].compactMap { $0 }
}

func captureSourceIDsForDisplayStream(displayID: UInt32, capturesSystemAudio: Bool) -> [String] {
    var sourceIDs = ["display:\(displayID)"]
    if capturesSystemAudio { sourceIDs.append("systemAudio:\(displayID)") }
    return sourceIDs
}

public enum CaptureFailure: Error, LocalizedError {
    case permissionDenied(String)
    case displayUnavailable(UInt32)
    case cameraUnavailable
    case microphoneUnavailable
    case stream(String)
    case invalidSample(String)

    public var errorDescription: String? {
        switch self {
        case .permissionDenied(let source): return "Permission denied for \(source) capture"
        case .displayUnavailable(let id): return "Display \(id) is not available"
        case .cameraUnavailable: return "No camera is available"
        case .microphoneUnavailable: return "No microphone is available"
        case .stream(let message): return message
        case .invalidSample(let message): return message
        }
    }
}

/// Owns ScreenCaptureKit and AVFoundation sessions and hands samples to a
/// bounded consumer queue. Capture callbacks never encode, infer, or wait for
/// storage; when overloaded, the newest sample is dropped and an explicit
/// coverage event is queued.
public final class CaptureCoordinator: NSObject, @unchecked Sendable {
    private let stateLock = NSLock()
    private let queueCondition = NSCondition()
    private let callbackQueue = DispatchQueue(label: "by.beloai.proctoring.capture", qos: .userInitiated)
    private let sessionQueue = DispatchQueue(label: "by.beloai.proctoring.avsession", qos: .userInitiated)
    private let capacity: Int
    private let maximumQueuedBytes = 128 * 1024 * 1024
    private var events: [CaptureEvent] = []
    private var queuedBytes = 0
    private var pendingDropped: [String: UInt64] = [:]
    private var streams: [SCStream] = []
    private var streamDisplayIDs: [ObjectIdentifier: UInt32] = [:]
    private var interruptionObservers: [NSObjectProtocol] = []
    private var avSession: AVCaptureSession?
    private var videoOutput: AVCaptureVideoDataOutput?
    private var started = false
    private var stopped = false
    private var selectedDisplayIDs = Set<UInt32>()
    private var cameraID: String?
    private var microphoneID: String?
    private var recoveryAttempts: [UInt32: Int] = [:]

    public init(queueCapacity: Int = 64) {
        self.capacity = max(8, min(queueCapacity, 1024))
        super.init()
    }

    /// Lists active displays and available camera/microphone devices.
    /// Screen-recording permission is checked separately by `start`.
    public static func enumerateSources() async throws -> [String] {
        var result: [String] = []
        let shareable = try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: false)
        result += shareable.displays.map { "display:\($0.displayID)" }
        let discovery = AVCaptureDevice.DiscoverySession(
            deviceTypes: [.builtInWideAngleCamera, .externalUnknown],
            mediaType: .video,
            position: .unspecified
        )
        let audioDiscovery = AVCaptureDevice.DiscoverySession(
            deviceTypes: [.builtInMicrophone, .externalUnknown],
            mediaType: .audio,
            position: .unspecified
        )
        result += discovery.devices.map { "camera:\($0.uniqueID)" }
        result += audioDiscovery.devices.map { "microphone:\($0.uniqueID)" }
        return result
    }

    /// Starts the selected displays plus camera and microphone. ScreenCaptureKit
    /// system audio is captured with each display stream. A nil camera ID uses
    /// the system's default camera. Any unavailable requested source fails
    /// admission instead of silently producing an incomplete recording.
    public func start(displayIDs: [UInt32], cameraUniqueID: String? = nil, microphoneUniqueID: String? = nil) async throws {
        let mayStart = withStateLock {
            guard !started, !stopped else { return false }
            started = true
            selectedDisplayIDs = Set(displayIDs)
            cameraID = cameraUniqueID
            microphoneID = microphoneUniqueID
            return true
        }
        guard mayStart else {
            throw CaptureFailure.stream("capture coordinator can only be started once")
        }

        guard !displayIDs.isEmpty else { throw CaptureFailure.stream("at least one display is required") }
        guard CGPreflightScreenCaptureAccess() || CGRequestScreenCaptureAccess() else {
            throw CaptureFailure.permissionDenied("screen recording")
        }
        try await authorize(.video, name: "camera")
        try await authorize(.audio, name: "microphone")

        let shareable = try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: false)
        let found = Set(shareable.displays.map(\.displayID))
        for displayID in displayIDs where !found.contains(displayID) {
            throw CaptureFailure.displayUnavailable(displayID)
        }

        try await startAVCapture(cameraUniqueID: cameraUniqueID, microphoneUniqueID: microphoneUniqueID)
        do {
            for display in shareable.displays where selectedDisplayIDs.contains(display.displayID) {
                try await startDisplay(display)
            }
        } catch {
            await stop()
            throw error
        }
    }

    /// Retrieves one item without blocking the caller indefinitely.
    /// Capture consumers should call this from a dedicated worker thread.
    public func nextEvent(timeout: TimeInterval = 0.25) -> CaptureEvent? {
        queueCondition.lock()
        defer { queueCondition.unlock() }
        if events.isEmpty && !stopped {
            _ = queueCondition.wait(until: Date(timeIntervalSinceNow: max(0, timeout)))
        }
        if !events.isEmpty {
            let event = events.removeFirst()
            if case .sample(let sample) = event { queuedBytes = max(0, queuedBytes - sample.payloadByteCount) }
            return event
        }
        if let (sourceID, count) = pendingDropped.first {
            pendingDropped.removeValue(forKey: sourceID)
            return .coverage(.samplesDropped(sourceID: sourceID, atNanoseconds: hostTimeNow(), count: count))
        }
        return nil
    }

    public func stop() async {
        let (wasRunning, currentStreams, currentSession) = withStateLock {
            guard !stopped else { return (false, [SCStream](), Optional<AVCaptureSession>.none) }
            stopped = true
            let currentStreams = streams
            streams.removeAll()
            streamDisplayIDs.removeAll()
            let currentSession = avSession
            avSession = nil
            return (true, currentStreams, currentSession)
        }
        guard wasRunning else { return }

        for stream in currentStreams {
            do { try await stream.stopCapture() }
            catch { enqueueCoverage(.sourceInterrupted(sourceID: "display", atNanoseconds: hostTimeNow(), reason: error.localizedDescription)) }
        }
        if currentSession != nil {
            let sessionBox = UncheckedSessionBox(currentSession)
            await withCheckedContinuation { continuation in
                sessionQueue.async {
                    sessionBox.value?.stopRunning()
                    continuation.resume()
                }
            }
        }
        interruptionObservers.forEach(NotificationCenter.default.removeObserver)
        interruptionObservers.removeAll()
        wakeConsumers()
    }

    private func authorize(_ mediaType: AVMediaType, name: String) async throws {
        switch AVCaptureDevice.authorizationStatus(for: mediaType) {
        case .authorized: return
        case .notDetermined:
            let granted = await AVCaptureDevice.requestAccess(for: mediaType)
            if !granted { throw CaptureFailure.permissionDenied(name) }
        case .denied, .restricted: throw CaptureFailure.permissionDenied(name)
        @unknown default: throw CaptureFailure.permissionDenied(name)
        }
    }

    private func startAVCapture(cameraUniqueID: String?, microphoneUniqueID: String?) async throws {
        let camera: AVCaptureDevice
        if let cameraUniqueID {
            guard let requestedCamera = AVCaptureDevice(uniqueID: cameraUniqueID) else { throw CaptureFailure.cameraUnavailable }
            camera = requestedCamera
        } else if let defaultCamera = AVCaptureDevice.default(for: .video) {
            camera = defaultCamera
        } else {
            throw CaptureFailure.cameraUnavailable
        }
        let microphone: AVCaptureDevice
        if let microphoneUniqueID {
            guard let requestedMicrophone = AVCaptureDevice(uniqueID: microphoneUniqueID) else { throw CaptureFailure.microphoneUnavailable }
            microphone = requestedMicrophone
        } else if let defaultMicrophone = AVCaptureDevice.default(for: .audio) {
            microphone = defaultMicrophone
        } else {
            throw CaptureFailure.microphoneUnavailable
        }

        let session = AVCaptureSession()
        session.beginConfiguration()
        session.sessionPreset = .hd1920x1080
        do {
            let cameraInput = try AVCaptureDeviceInput(device: camera)
            let microphoneInput = try AVCaptureDeviceInput(device: microphone)
            guard session.canAddInput(cameraInput), session.canAddInput(microphoneInput) else {
                throw CaptureFailure.stream("camera or microphone input cannot be added")
            }
            session.addInput(cameraInput)
            session.addInput(microphoneInput)

            let video = AVCaptureVideoDataOutput()
            video.videoSettings = [kCVPixelBufferPixelFormatTypeKey as String: kCVPixelFormatType_32BGRA]
            video.alwaysDiscardsLateVideoFrames = true
            guard session.canAddOutput(video) else { throw CaptureFailure.stream("camera output cannot be added") }
            session.addOutput(video)
            video.setSampleBufferDelegate(self, queue: callbackQueue)

            let audio = AVCaptureAudioDataOutput()
            guard session.canAddOutput(audio) else { throw CaptureFailure.stream("microphone output cannot be added") }
            session.addOutput(audio)
            audio.setSampleBufferDelegate(self, queue: callbackQueue)

            session.commitConfiguration()
            withStateLock {
                // Keep emitted sample IDs identical to the source IDs reported
                // in the coverage timeline, including the resolved defaults.
                cameraID = camera.uniqueID
                microphoneID = microphone.uniqueID
                avSession = session
                videoOutput = video
            }
        } catch {
            session.commitConfiguration()
            throw error
        }

        await withCheckedContinuation { continuation in
            let sessionBox = UncheckedSessionBox(session)
            sessionQueue.async {
                sessionBox.value?.startRunning()
                continuation.resume()
            }
        }
        if !session.isRunning { throw CaptureFailure.stream("AVCaptureSession failed to start") }
        enqueueCoverage(.sourceStarted(sourceID: "camera:\(camera.uniqueID)", atNanoseconds: hostTimeNow()))
        enqueueCoverage(.sourceStarted(sourceID: "microphone:\(microphone.uniqueID)", atNanoseconds: hostTimeNow()))
        installSessionObservers()
    }

    private func startDisplay(_ display: SCDisplay, recovered: Bool = false) async throws {
        let filter = SCContentFilter(display: display, excludingApplications: [], exceptingWindows: [])
        let config = SCStreamConfiguration()
        let scale = min(1.0, 1920.0 / Double(display.width), 1080.0 / Double(display.height))
        config.width = max(2, Int(Double(display.width) * scale) & ~1)
        config.height = max(2, Int(Double(display.height) * scale) & ~1)
        config.minimumFrameInterval = CMTime(value: 1, timescale: 30)
        config.queueDepth = 5
        config.pixelFormat = kCVPixelFormatType_32BGRA
        let capturesSystemAudio = display.displayID == selectedDisplayIDs.min()
        config.capturesAudio = capturesSystemAudio
        config.excludesCurrentProcessAudio = false
        config.sampleRate = 48_000
        config.channelCount = 2
        let stream = SCStream(filter: filter, configuration: config, delegate: self)
        try stream.addStreamOutput(self, type: .screen, sampleHandlerQueue: callbackQueue)
        if capturesSystemAudio {
            try stream.addStreamOutput(self, type: .audio, sampleHandlerQueue: callbackQueue)
        }
        do { try await stream.startCapture() }
        catch { throw CaptureFailure.stream("failed to start display \(display.displayID): \(error.localizedDescription)") }

        withStateLock {
            streams.append(stream)
            streamDisplayIDs[ObjectIdentifier(stream)] = display.displayID
        }
        enqueueCoverage(recovered
            ? .sourceRecovered(sourceID: "display:\(display.displayID)", atNanoseconds: hostTimeNow())
            : .sourceStarted(sourceID: "display:\(display.displayID)", atNanoseconds: hostTimeNow()))
        if capturesSystemAudio {
            enqueueCoverage(recovered
                ? .sourceRecovered(sourceID: "systemAudio:\(display.displayID)", atNanoseconds: hostTimeNow())
                : .sourceStarted(sourceID: "systemAudio:\(display.displayID)", atNanoseconds: hostTimeNow()))
        }
    }

    private func hostNanoseconds(_ time: CMTime) -> UInt64 {
        let host = CMSyncConvertTime(time, from: CMClockGetHostTimeClock(), to: CMClockGetHostTimeClock())
        guard host.isValid, host.isNumeric else { return hostTimeNow() }
        let nanos = CMTimeConvertScale(host, timescale: 1_000_000_000, method: .default).value
        return nanos > 0 ? UInt64(nanos) : hostTimeNow()
    }

    private func hostTimeNow() -> UInt64 {
        let time = CMClockGetTime(CMClockGetHostTimeClock())
        let nanos = CMTimeConvertScale(time, timescale: 1_000_000_000, method: .default).value
        return nanos > 0 ? UInt64(nanos) : 0
    }

    private func enqueue(_ event: CaptureEvent, sourceID: String) {
        queueCondition.lock()
        let payloadBytes: Int
        if case .sample(let sample) = event { payloadBytes = sample.payloadByteCount }
        else { payloadBytes = 0 }
        if events.count >= capacity || queuedBytes + payloadBytes > maximumQueuedBytes {
            pendingDropped[sourceID, default: 0] += 1
            queueCondition.signal()
            queueCondition.unlock()
            return
        }
        events.append(event)
        queuedBytes += payloadBytes
        queueCondition.signal()
        queueCondition.unlock()
    }

    private func enqueueCoverage(_ event: CaptureCoverage) {
        queueCondition.lock()
        if events.count >= capacity {
            // Preserve the fact that coverage was lost as a dropped-event count.
            pendingDropped["coverage", default: 0] += 1
        } else {
            events.append(.coverage(event))
            queueCondition.signal()
        }
        queueCondition.unlock()
    }

    private func videoSample(_ sampleBuffer: CMSampleBuffer, source: CaptureSource, sourceID: String) throws -> CaptureSample {
        guard let pixelBuffer = CMSampleBufferGetImageBuffer(sampleBuffer) else {
            throw CaptureFailure.invalidSample("video sample has no image buffer")
        }
        let bytesPerRow = CVPixelBufferGetBytesPerRow(pixelBuffer)
        let height = CVPixelBufferGetHeight(pixelBuffer)
        let width = CVPixelBufferGetWidth(pixelBuffer)
        return CaptureSample(
            source: source,
            sourceID: sourceID,
            timestampNanoseconds: hostNanoseconds(CMSampleBufferGetPresentationTimeStamp(sampleBuffer)),
            width: width,
            height: height,
            bytesPerRow: bytesPerRow,
            formatDescription: "BGRA",
            nativeSampleBuffer: sampleBuffer,
            payloadByteCount: bytesPerRow * height
        )
    }

    private func audioSample(_ sampleBuffer: CMSampleBuffer, sourceID: String) throws -> CaptureSample {
        guard let block = CMSampleBufferGetDataBuffer(sampleBuffer) else {
            throw CaptureFailure.invalidSample("audio sample has no data block")
        }
        let totalLength = CMBlockBufferGetDataLength(block)
        let description: String
        if let format = CMSampleBufferGetFormatDescription(sampleBuffer),
           let asbd = CMAudioFormatDescriptionGetStreamBasicDescription(format)?.pointee {
            description = "formatID=\(asbd.mFormatID),sampleRate=\(asbd.mSampleRate),channels=\(asbd.mChannelsPerFrame),bits=\(asbd.mBitsPerChannel)"
        } else {
            description = "LPCM"
        }
        return CaptureSample(source: sourceID.hasPrefix("microphone:") ? .microphone : .systemAudio,
                             sourceID: sourceID,
                             timestampNanoseconds: hostNanoseconds(CMSampleBufferGetPresentationTimeStamp(sampleBuffer)),
                             width: 0, height: 0, bytesPerRow: 0,
                             formatDescription: description,
                             nativeSampleBuffer: sampleBuffer,
                             payloadByteCount: totalLength)
    }
}

extension CaptureCoordinator: AVCaptureVideoDataOutputSampleBufferDelegate, AVCaptureAudioDataOutputSampleBufferDelegate {
    public func captureOutput(_ output: AVCaptureOutput, didOutput sampleBuffer: CMSampleBuffer, from connection: AVCaptureConnection) {
        let cameraSourceID = "camera:\(withStateLock { cameraID } ?? "default")"
        let microphoneSourceID = "microphone:\(withStateLock { microphoneID } ?? "default")"
        do {
            if output is AVCaptureVideoDataOutput {
                enqueue(.sample(try videoSample(sampleBuffer, source: .camera, sourceID: cameraSourceID)), sourceID: cameraSourceID)
            } else {
                enqueue(.sample(try audioSample(sampleBuffer, sourceID: microphoneSourceID)), sourceID: microphoneSourceID)
            }
        } catch {
            let sourceID = output is AVCaptureVideoDataOutput ? cameraSourceID : microphoneSourceID
            enqueueCoverage(.sourceInterrupted(sourceID: sourceID, atNanoseconds: hostTimeNow(), reason: error.localizedDescription))
        }
    }
}

extension CaptureCoordinator: SCStreamOutput, SCStreamDelegate {
    public func stream(_ stream: SCStream, didOutputSampleBuffer sampleBuffer: CMSampleBuffer, of outputType: SCStreamOutputType) {
        guard CMSampleBufferIsValid(sampleBuffer), CMSampleBufferDataIsReady(sampleBuffer) else { return }
        let displayID = withStateLock { streamDisplayIDs[ObjectIdentifier(stream)] } ?? 0
        if outputType == .screen {
            let id = "display:\(displayID)"
            do { enqueue(.sample(try videoSample(sampleBuffer, source: .display, sourceID: id)), sourceID: id) }
            catch { enqueueCoverage(.sourceInterrupted(sourceID: id, atNanoseconds: hostTimeNow(), reason: error.localizedDescription)) }
        } else if outputType == .audio {
            let id = "systemAudio:\(displayID)"
            do { enqueue(.sample(try audioSample(sampleBuffer, sourceID: id)), sourceID: id) }
            catch { enqueueCoverage(.sourceInterrupted(sourceID: id, atNanoseconds: hostTimeNow(), reason: error.localizedDescription)) }
        }
    }

    public func stream(_ stream: SCStream, didStopWithError error: Error) {
        let displayID = withStateLock {
            let key = ObjectIdentifier(stream)
            let displayID = streamDisplayIDs.removeValue(forKey: key)
            streams.removeAll { ObjectIdentifier($0) == key }
            return displayID
        }
        guard !withStateLock({ stopped }) else { return }
        let timestamp = hostTimeNow()
        let reason = error.localizedDescription
        let sourceIDs = displayID.map(displaySourceIDs) ?? ["display:unknown"]
        for sourceID in sourceIDs {
            enqueueCoverage(.sourceInterrupted(sourceID: sourceID, atNanoseconds: timestamp, reason: reason))
        }
        guard let displayID else { return }
        Task { await recoverDisplay(displayID) }
    }

    private func installSessionObservers() {
        let center = NotificationCenter.default
        let interrupted = center.addObserver(forName: .AVCaptureSessionWasInterrupted, object: avSession, queue: nil) { [weak self] note in
            guard let self else { return }
            let reason = note.userInfo.map { "capture session interrupted (\($0.count) context fields)" } ?? "capture session interrupted"
            let timestamp = self.hostTimeNow()
            for sourceID in self.currentAVCaptureSourceIDs() {
                self.enqueueCoverage(.sourceInterrupted(sourceID: sourceID, atNanoseconds: timestamp, reason: reason))
            }
        }
        let recovered = center.addObserver(forName: .AVCaptureSessionInterruptionEnded, object: avSession, queue: nil) { [weak self] _ in
            guard let self else { return }
            let timestamp = self.hostTimeNow()
            for sourceID in self.currentAVCaptureSourceIDs() {
                self.enqueueCoverage(.sourceRecovered(sourceID: sourceID, atNanoseconds: timestamp))
            }
        }
        interruptionObservers = [interrupted, recovered]
    }

    private func currentAVCaptureSourceIDs() -> [String] {
        withStateLock {
            captureSourceIDsForAVDevices(cameraID: cameraID, microphoneID: microphoneID)
        }
    }

    private func systemAudioIsAttached(to displayID: UInt32) -> Bool {
        withStateLock { selectedDisplayIDs.min() == displayID }
    }

    private func displaySourceIDs(_ displayID: UInt32) -> [String] {
        captureSourceIDsForDisplayStream(displayID: displayID, capturesSystemAudio: systemAudioIsAttached(to: displayID))
    }

    private func withStateLock<T>(_ body: () throws -> T) rethrows -> T {
        stateLock.lock()
        defer { stateLock.unlock() }
        return try body()
    }

    private func recoverDisplay(_ displayID: UInt32) async {
        for attempt in 1...5 {
            guard !withStateLock({ stopped }) else { return }
            let count = withStateLock {
                recoveryAttempts[displayID, default: 0] += 1
                return recoveryAttempts[displayID, default: 0]
            }
            guard count <= 5 else { break }
            do {
                try await Task.sleep(for: .milliseconds(250 * attempt))
                let shareable = try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: false)
                guard let display = shareable.displays.first(where: { $0.displayID == displayID }) else {
                    let timestamp = hostTimeNow()
                    let reason = "display disconnected during recovery"
                    for sourceID in displaySourceIDs(displayID) {
                        enqueueCoverage(.sourceUnavailable(sourceID: sourceID, atNanoseconds: timestamp, reason: reason))
                    }
                    return
                }
                try await startDisplay(display, recovered: true)
                _ = withStateLock { recoveryAttempts.removeValue(forKey: displayID) }
                return
            } catch {
                if attempt == 5 {
                    let timestamp = hostTimeNow()
                    for sourceID in displaySourceIDs(displayID) {
                        enqueueCoverage(.sourceUnavailable(sourceID: sourceID, atNanoseconds: timestamp, reason: error.localizedDescription))
                    }
                }
            }
        }
    }

    private func wakeConsumers() {
        queueCondition.lock()
        queueCondition.broadcast()
        queueCondition.unlock()
    }
}

private struct UncheckedSessionBox: @unchecked Sendable {
    let value: AVCaptureSession?
    init(_ value: AVCaptureSession?) { self.value = value }
}
