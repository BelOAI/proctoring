import Darwin
import Foundation
import CoreMedia
import CoreVideo
import CoreGraphics
import AppKit
import AudioToolbox

/// C ABI bridge used by the Rust Tauri adapter. Strings returned through the
/// ABI are strdup-owned and must be released with
/// `proctoring_macos_capture_free_string`.
final class CaptureEventQueue: @unchecked Sendable {
    private enum Entry {
        case json(String)
        case overflow(UInt64)
    }

    private let condition = NSCondition()
    private let capacity: Int
    private var entries: [Entry] = []
    private var closed = false

    init(capacity: Int = 256) {
        self.capacity = max(4, capacity)
    }

    func push(_ json: String) {
        condition.lock()
        defer { condition.unlock() }
        guard !closed else { return }
        if entries.count < capacity {
            entries.append(.json(json))
        } else if let overflowIndex = entries.firstIndex(where: {
            if case .overflow = $0 { return true }
            return false
        }), case .overflow(let count) = entries[overflowIndex] {
            entries[overflowIndex] = .overflow(count + 1)
        } else {
            // Keep the queue bounded and make loss explicit. The file itself
            // remains on disk; a later recovery scan can reconcile it.
            entries.removeLast()
            entries.append(.overflow(1))
        }
        condition.signal()
    }

    func next(timeoutMilliseconds: UInt32) -> String? {
        condition.lock()
        defer { condition.unlock() }
        let deadline = Date(timeIntervalSinceNow: Double(timeoutMilliseconds) / 1_000)
        while entries.isEmpty && !closed {
            if !condition.wait(until: deadline) { break }
        }
        guard !entries.isEmpty else { return nil }
        switch entries.removeFirst() {
        case .json(let json):
            return json
        case .overflow(let count):
            return Self.overflowEventJSON(count: count)
        }
    }

    func close() {
        condition.lock()
        closed = true
        condition.broadcast()
        condition.unlock()
    }

    private static func overflowEventJSON(count: UInt64) -> String {
        let event: [String: Any] = [
            "type": "sourceFailure",
            "sourceId": "native:event-queue",
            "reason": "native event queue overflow dropped \(count) event(s); finalized files remain on disk and require reconciliation",
            "preservedTemporaryFile": NSNull(),
        ]
        return jsonString(event) ?? "{\"type\":\"sourceFailure\",\"sourceId\":\"native:event-queue\",\"reason\":\"native event queue overflow\",\"preservedTemporaryFile\":null}"
    }
}

struct LiveVideoFrame {
    let sourceID: String
    let timestampNanoseconds: UInt64
    let width: UInt32
    let height: UInt32
    let bytesPerRow: UInt32
    let droppedBefore: UInt64
    let pixels: Data
}

struct LiveMicrophoneChunk {
    let timestampNanoseconds: UInt64
    let sampleRate: UInt32
    let channels: UInt16
    let bitsPerSample: UInt16
    let isFloat: Bool
    let blockAlign: UInt32
    let droppedBefore: UInt64
    let samples: Data
}

/// A bounded opt-in copy of microphone PCM for live viewing. It is independent
/// of the recorder's retained CMSampleBuffer and is cleared when publishing is
/// disabled. The AVAssetWriter path remains authoritative for recording.
final class LiveMicrophoneQueue: @unchecked Sendable {
    private let expectedSource: CaptureSource
    private let lock = NSLock()
    private let capacity = 25
    private let maximumBytes = 1 * 1024 * 1024
    private var enabled = false
    private var chunks: [LiveMicrophoneChunk] = []
    private var queuedBytes = 0
    private var dropped: UInt64 = 0

    init(expectedSource: CaptureSource = .microphone) {
        self.expectedSource = expectedSource
    }

    func setEnabled(_ value: Bool) {
        lock.lock(); defer { lock.unlock() }
        enabled = value
        if !value { chunks.removeAll(keepingCapacity: false); queuedBytes = 0; dropped = 0 }
    }

    func push(_ sample: CaptureSample) {
        guard sample.source == expectedSource, sample.payloadByteCount > 0,
              sample.payloadByteCount <= 256 * 1024 else { return }
        lock.lock()
        let shouldCopy = enabled
        lock.unlock()
        guard shouldCopy, let description = CMSampleBufferGetFormatDescription(sample.nativeSampleBuffer),
              let asbd = CMAudioFormatDescriptionGetStreamBasicDescription(description)?.pointee,
              asbd.mFormatID == kAudioFormatLinearPCM,
              asbd.mSampleRate >= 8_000, asbd.mSampleRate <= 192_000,
              asbd.mChannelsPerFrame > 0, asbd.mChannelsPerFrame <= 8,
              asbd.mBitsPerChannel > 0, asbd.mBitsPerChannel <= 64,
              asbd.mBytesPerFrame > 0,
              (asbd.mFormatFlags & kAudioFormatFlagIsNonInterleaved) == 0 else { return }
        let bytes = sample.payload
        guard bytes.count == sample.payloadByteCount else { return }
        let isFloat = (asbd.mFormatFlags & kAudioFormatFlagIsFloat) != 0
        let chunk = LiveMicrophoneChunk(
            timestampNanoseconds: sample.timestampNanoseconds,
            sampleRate: UInt32(asbd.mSampleRate),
            channels: UInt16(asbd.mChannelsPerFrame),
            bitsPerSample: UInt16(asbd.mBitsPerChannel),
            isFloat: isFloat,
            blockAlign: UInt32(asbd.mBytesPerFrame),
            droppedBefore: 0,
            samples: bytes
        )
        enqueue(chunk)
    }

    func enqueue(_ chunk: LiveMicrophoneChunk) {
        lock.lock(); defer { lock.unlock() }
        guard enabled else { return }
        while !chunks.isEmpty && (chunks.count >= capacity || queuedBytes + chunk.samples.count > maximumBytes) {
            queuedBytes -= chunks.removeFirst().samples.count
            if dropped < UInt64.max { dropped += 1 }
        }
        guard chunk.samples.count <= maximumBytes else { if dropped < UInt64.max { dropped += 1 }; return }
        chunks.append(LiveMicrophoneChunk(
            timestampNanoseconds: chunk.timestampNanoseconds, sampleRate: chunk.sampleRate,
            channels: chunk.channels, bitsPerSample: chunk.bitsPerSample, isFloat: chunk.isFloat,
            blockAlign: chunk.blockAlign, droppedBefore: dropped, samples: chunk.samples
        ))
        dropped = 0
        queuedBytes += chunk.samples.count
    }

    func next() -> LiveMicrophoneChunk? {
        lock.lock(); defer { lock.unlock() }
        guard enabled, !chunks.isEmpty else { return nil }
        let chunk = chunks.removeFirst(); queuedBytes -= chunk.samples.count
        return chunk
    }
}

/// Latest-frame-wins queue used only while an authorized live publisher is
/// attached. It is separate from the recorder queue and bounded by both frame
/// count and bytes; the capture callback never waits for a network consumer.
private final class LiveVideoFrameQueue: @unchecked Sendable {
    private let condition = NSCondition()
    private let capacity = 2
    private let maximumQueuedBytes = 64 * 1024 * 1024
    private var enabled = false
    private var displaySourceID: String?
    private var frames: [LiveVideoFrame] = []
    private var queuedBytes = 0
    private var droppedSinceLastFrame: UInt64 = 0

    func setEnabled(_ value: Bool) {
        condition.lock()
        enabled = value
        if !value {
            frames.removeAll(keepingCapacity: false)
            queuedBytes = 0
            droppedSinceLastFrame = 0
        }
        condition.broadcast()
        condition.unlock()
    }

    func selectDisplay(sourceID: String) {
        condition.lock()
        displaySourceID = sourceID
        frames.removeAll(keepingCapacity: false)
        queuedBytes = 0
        droppedSinceLastFrame = 0
        condition.unlock()
    }

    func push(_ sample: CaptureSample) {
        guard sample.source == .display,
              sample.width > 0, sample.height > 0,
              sample.width <= 16_384, sample.height <= 16_384,
              sample.bytesPerRow > 0,
              sample.payloadByteCount > 0,
              sample.payloadByteCount <= maximumQueuedBytes else { return }
        condition.lock()
        guard enabled, displaySourceID == sample.sourceID else {
            condition.unlock()
            return
        }
        condition.unlock()

        let pixels = sample.payload
        guard pixels.count == sample.payloadByteCount else { return }
        condition.lock()
        defer { condition.unlock() }
        guard enabled, displaySourceID == sample.sourceID else { return }
        while !frames.isEmpty && (frames.count >= capacity || queuedBytes + pixels.count > maximumQueuedBytes) {
            queuedBytes -= frames.removeFirst().pixels.count
            if droppedSinceLastFrame < UInt64.max { droppedSinceLastFrame += 1 }
        }
        guard pixels.count <= maximumQueuedBytes else { return }
        let frame = LiveVideoFrame(
            sourceID: sample.sourceID,
            timestampNanoseconds: sample.timestampNanoseconds,
            width: UInt32(sample.width),
            height: UInt32(sample.height),
            bytesPerRow: UInt32(sample.bytesPerRow),
            droppedBefore: droppedSinceLastFrame,
            pixels: pixels
        )
        droppedSinceLastFrame = 0
        frames.append(frame)
        queuedBytes += pixels.count
        condition.signal()
    }

    func next(timeoutMilliseconds: UInt32) -> LiveVideoFrame? {
        condition.lock()
        defer { condition.unlock() }
        let deadline = Date(timeIntervalSinceNow: Double(timeoutMilliseconds) / 1_000)
        while frames.isEmpty && enabled && timeoutMilliseconds > 0 {
            if !condition.wait(until: deadline) { break }
        }
        guard !frames.isEmpty else { return nil }
        let frame = frames.removeFirst()
        queuedBytes -= frame.pixels.count
        return frame
    }
}

/// Opt-in bounded camera tap for live viewing. This queue is independent of
/// the gaze sampler and copies camera pixels only after a camera publisher is
/// authorized and attached.
final class LiveCameraFrameQueue: @unchecked Sendable {
    private let lock = NSLock()
    private let capacity = 2
    private let maximumQueuedBytes = 32 * 1024 * 1024
    private var enabled = false
    private var sourceID: String?
    private var frames: [LiveVideoFrame] = []
    private var queuedBytes = 0
    private var dropped: UInt64 = 0

    func selectCamera(sourceID: String) {
        lock.lock(); defer { lock.unlock() }
        self.sourceID = sourceID
        frames.removeAll(keepingCapacity: false)
        queuedBytes = 0
        dropped = 0
    }

    func setEnabled(_ value: Bool) {
        lock.lock(); defer { lock.unlock() }
        enabled = value
        if !value { frames.removeAll(keepingCapacity: false); queuedBytes = 0; dropped = 0 }
    }

    func push(_ sample: CaptureSample) {
        guard sample.source == .camera, sample.width > 0, sample.height > 0,
              sample.width <= 8_192, sample.height <= 8_192,
              sample.bytesPerRow > 0, sample.payloadByteCount > 0,
              sample.payloadByteCount <= maximumQueuedBytes else { return }
        lock.lock()
        let shouldCopy = enabled && sourceID == sample.sourceID
        lock.unlock()
        guard shouldCopy else { return }
        let pixels = sample.payload
        guard pixels.count == sample.payloadByteCount else { return }
        enqueue(LiveVideoFrame(
            sourceID: sample.sourceID, timestampNanoseconds: sample.timestampNanoseconds,
            width: UInt32(sample.width), height: UInt32(sample.height),
            bytesPerRow: UInt32(sample.bytesPerRow), droppedBefore: 0, pixels: pixels
        ))
    }

    func enqueue(_ frame: LiveVideoFrame) {
        lock.lock(); defer { lock.unlock() }
        guard enabled, sourceID == frame.sourceID else { return }
        while !frames.isEmpty && (frames.count >= capacity || queuedBytes + frame.pixels.count > maximumQueuedBytes) {
            let removed = frames.removeFirst()
            queuedBytes -= removed.pixels.count
            if dropped < UInt64.max { dropped += 1 }
        }
        guard frame.pixels.count <= maximumQueuedBytes else { return }
        frames.append(LiveVideoFrame(
            sourceID: frame.sourceID, timestampNanoseconds: frame.timestampNanoseconds,
            width: frame.width, height: frame.height,
            bytesPerRow: frame.bytesPerRow, droppedBefore: 0, pixels: frame.pixels
        ))
        queuedBytes += frame.pixels.count
    }

    func next() -> LiveVideoFrame? {
        lock.lock(); defer { lock.unlock() }
        guard enabled, !frames.isEmpty else { return nil }
        let frame = frames.removeFirst(); queuedBytes -= frame.pixels.count
        let reportedDrops = dropped
        dropped = 0
        return LiveVideoFrame(sourceID: frame.sourceID, timestampNanoseconds: frame.timestampNanoseconds,
            width: frame.width, height: frame.height, bytesPerRow: frame.bytesPerRow,
            droppedBefore: reportedDrops, pixels: frame.pixels)
    }
}

/// Latest-camera-frame queue used only by the native gaze worker. It samples
/// at a bounded cadence before copying pixel bytes, so capture callbacks do not
/// copy every camera frame while analysis is enabled.
private final class GazeVideoFrameQueue: @unchecked Sendable {
    private let condition = NSCondition()
    private let maximumQueuedBytes = 64 * 1024 * 1024
    private var enabled = false
    private var intervalNanoseconds: UInt64 = 5_000_000_000
    private var nextSampleNanoseconds: UInt64 = 0
    private var frame: LiveVideoFrame?
    private var droppedSinceLastFrame: UInt64 = 0

    func configure(enabled: Bool, intervalNanoseconds: UInt64) {
        condition.lock()
        self.enabled = enabled
        self.intervalNanoseconds = min(max(intervalNanoseconds, 1_000_000_000), 5_000_000_000)
        nextSampleNanoseconds = 0
        frame = nil
        droppedSinceLastFrame = 0
        if !enabled {
            condition.broadcast()
        }
        condition.broadcast()
        condition.unlock()
    }

    func push(_ sample: CaptureSample) {
        guard sample.source == .camera,
              sample.width > 0, sample.height > 0,
              sample.width <= 8_192, sample.height <= 8_192,
              sample.bytesPerRow > 0,
              sample.payloadByteCount > 0,
              sample.payloadByteCount <= maximumQueuedBytes else { return }
        condition.lock()
        guard enabled, sample.timestampNanoseconds >= nextSampleNanoseconds else {
            condition.unlock()
            return
        }
        nextSampleNanoseconds = sample.timestampNanoseconds &+ intervalNanoseconds
        condition.unlock()

        let pixels = sample.payload
        guard pixels.count == sample.payloadByteCount else { return }
        condition.lock()
        defer { condition.unlock() }
        guard enabled else { return }
        if frame != nil && droppedSinceLastFrame < UInt64.max { droppedSinceLastFrame += 1 }
        frame = LiveVideoFrame(
            sourceID: sample.sourceID,
            timestampNanoseconds: sample.timestampNanoseconds,
            width: UInt32(sample.width),
            height: UInt32(sample.height),
            bytesPerRow: UInt32(sample.bytesPerRow),
            droppedBefore: droppedSinceLastFrame,
            pixels: pixels
        )
        droppedSinceLastFrame = 0
        condition.signal()
    }

    func next(timeoutMilliseconds: UInt32) -> LiveVideoFrame? {
        condition.lock()
        defer { condition.unlock() }
        let deadline = Date(timeIntervalSinceNow: Double(timeoutMilliseconds) / 1_000)
        while frame == nil && enabled && timeoutMilliseconds > 0 {
            if !condition.wait(until: deadline) { break }
        }
        guard enabled, let current = frame else { return nil }
        frame = nil
        return current
    }
}

/// Bounded display-only OCR sampling. Samples are downscaled while the native
/// pixel buffer is locked, before any full-resolution pixels are copied.
private final class OCRVideoFrameQueue: @unchecked Sendable {
    private let condition = NSCondition()
    private let maximumSources = 4
    private let maximumPixels: UInt64 = 2_100_000
    private var enabled = false
    private var nextSampleBySource: [String: UInt64] = [:]
    private var frames: [String: LiveVideoFrame] = [:]
    private var droppedBySource: [String: UInt64] = [:]
    private var order: [String] = []

    func configure(enabled: Bool) {
        condition.lock()
        self.enabled = enabled
        if !enabled { condition.broadcast() }
        condition.unlock()
    }

    func push(_ sample: CaptureSample) {
        guard sample.source == .display,
              sample.width > 0, sample.height > 0,
              sample.width <= 16_384, sample.height <= 16_384,
              sample.bytesPerRow > 0 else { return }
        condition.lock()
        let allowed = enabled && sample.timestampNanoseconds >= nextSampleBySource[sample.sourceID, default: 0]
        if allowed {
            nextSampleBySource[sample.sourceID] = sample.timestampNanoseconds &+ 10_000_000_000
        }
        condition.unlock()
        guard allowed else { return }
        let bounded = boundedOCRPixels(sample, maximumPixels: maximumPixels)

        condition.lock()
        defer { condition.unlock() }
        guard enabled else { return }
        if frames[sample.sourceID] != nil {
            droppedBySource[sample.sourceID, default: 0] &+= 1
        } else {
            guard frames.count < maximumSources else { return }
            order.append(sample.sourceID)
        }
        frames[sample.sourceID] = LiveVideoFrame(
            sourceID: sample.sourceID,
            timestampNanoseconds: sample.timestampNanoseconds,
            width: bounded?.width ?? UInt32(sample.width),
            height: bounded?.height ?? UInt32(sample.height),
            bytesPerRow: bounded?.bytesPerRow ?? 0,
            droppedBefore: droppedBySource.removeValue(forKey: sample.sourceID) ?? 0,
            pixels: bounded?.pixels ?? Data()
        )
        condition.signal()
    }

    func next(timeoutMilliseconds: UInt32) -> LiveVideoFrame? {
        condition.lock()
        defer { condition.unlock() }
        let deadline = Date(timeIntervalSinceNow: Double(timeoutMilliseconds) / 1_000)
        while frames.isEmpty && enabled && timeoutMilliseconds > 0 {
            if !condition.wait(until: deadline) { break }
        }
        guard let sourceID = order.first, let frame = frames.removeValue(forKey: sourceID) else { return nil }
        order.removeFirst()
        return frame
    }
}

private func boundedOCRPixels(
    _ sample: CaptureSample,
    maximumPixels: UInt64
) -> (width: UInt32, height: UInt32, bytesPerRow: UInt32, pixels: Data)? {
    guard let pixelBuffer = CMSampleBufferGetImageBuffer(sample.nativeSampleBuffer),
          CVPixelBufferGetPixelFormatType(pixelBuffer) == kCVPixelFormatType_32BGRA else { return nil }
    let width = sample.width
    let height = sample.height
    let sourceStride = CVPixelBufferGetBytesPerRow(pixelBuffer)
    guard width > 0, height > 0, sourceStride >= width * 4,
          UInt64(width) * UInt64(height) <= 268_435_456 else { return nil }
    let pixels = UInt64(width) * UInt64(height)
    let scale = min(1.0, sqrt(Double(maximumPixels) / Double(pixels)))
    let outputWidth = max(1, Int(Double(width) * scale))
    let outputHeight = max(1, Int(Double(height) * scale))
    let outputStride = outputWidth * 4
    guard outputWidth * outputHeight <= Int(maximumPixels),
          outputStride * outputHeight <= 16 * 1024 * 1024 else { return nil }
    CVPixelBufferLockBaseAddress(pixelBuffer, .readOnly)
    defer { CVPixelBufferUnlockBaseAddress(pixelBuffer, .readOnly) }
    guard let base = CVPixelBufferGetBaseAddress(pixelBuffer)?.assumingMemoryBound(to: UInt8.self) else { return nil }
    var output = Data(count: outputStride * outputHeight)
    output.withUnsafeMutableBytes { destination in
        guard let destination = destination.baseAddress?.assumingMemoryBound(to: UInt8.self) else { return }
        for y in 0..<outputHeight {
            let sourceY = min(height - 1, y * height / outputHeight)
            let sourceRow = base.advanced(by: sourceY * sourceStride)
            let outputRow = destination.advanced(by: y * outputStride)
            for x in 0..<outputWidth {
                let sourceX = min(width - 1, x * width / outputWidth)
                let sourcePixel = sourceRow.advanced(by: sourceX * 4)
                let outputPixel = outputRow.advanced(by: x * 4)
                outputPixel[0] = sourcePixel[0]
                outputPixel[1] = sourcePixel[1]
                outputPixel[2] = sourcePixel[2]
                outputPixel[3] = sourcePixel[3]
            }
        }
    }
    return (UInt32(outputWidth), UInt32(outputHeight), UInt32(outputStride), output)
}

private final class OperationCompletion: @unchecked Sendable {
    let semaphore = DispatchSemaphore(value: 0)
    private let lock = NSLock()
    private var storedError: String?

    func finish(error: String? = nil) {
        lock.lock()
        storedError = error
        lock.unlock()
        semaphore.signal()
    }

    func error() -> String? {
        lock.lock()
        defer { lock.unlock() }
        return storedError
    }
}

// The Rust context belongs to the capture handle's owner and stays alive
// until stop joins the consumer queue. The receiver borrows each sample
// only for the duration of these synchronous calls.
public typealias ReviewerSubscriptionCallback = @convention(c) (UnsafeRawPointer, UnsafePointer<CChar>) -> Bool
public typealias ReviewerVideoCallback = @convention(c) (UnsafeRawPointer, UnsafePointer<CChar>, UInt32, UInt32, UInt32, UnsafeRawPointer, Int) -> Void
public typealias ReviewerAudioCallback = @convention(c) (UnsafeRawPointer, UnsafePointer<CChar>, UInt64, UInt32, UInt16, UInt16, UInt32, Bool, UnsafeRawPointer, Int) -> Void

private struct ReviewerMediaFeed {
    let context: UnsafeRawPointer
    let subscribed: ReviewerSubscriptionCallback
    let video: ReviewerVideoCallback
    let audio: ReviewerAudioCallback

    func offer(_ sample: CaptureSample) {
        guard sample.sourceID.withCString({ subscribed(context, $0) }) else { return }
        switch sample.source {
        case .display, .camera:
            guard let buffer = CMSampleBufferGetImageBuffer(sample.nativeSampleBuffer),
                  CVPixelBufferGetPixelFormatType(buffer) == kCVPixelFormatType_32BGRA,
                  CVPixelBufferLockBaseAddress(buffer, .readOnly) == kCVReturnSuccess else { return }
            defer { CVPixelBufferUnlockBaseAddress(buffer, .readOnly) }
            guard let bytes = CVPixelBufferGetBaseAddress(buffer) else { return }
            sample.sourceID.withCString { source in
                video(context, source, UInt32(CVPixelBufferGetWidth(buffer)), UInt32(CVPixelBufferGetHeight(buffer)),
                      UInt32(CVPixelBufferGetBytesPerRow(buffer)), bytes, CVPixelBufferGetDataSize(buffer))
            }
        case .microphone, .systemAudio:
            offerAudio(sample)
        }
    }

    private func offerAudio(_ sample: CaptureSample) {
        guard let description = CMSampleBufferGetFormatDescription(sample.nativeSampleBuffer),
              let format = CMAudioFormatDescriptionGetStreamBasicDescription(description)?.pointee,
              format.mFormatID == kAudioFormatLinearPCM,
              format.mFormatFlags & kAudioFormatFlagIsBigEndian == 0,
              (1...8).contains(format.mChannelsPerFrame), [16, 24, 32, 64].contains(format.mBitsPerChannel),
              (8_000...192_000).contains(format.mSampleRate) else { return }
        let floating = format.mFormatFlags & kAudioFormatFlagIsFloat != 0
        let sampleBytes = Int(format.mBitsPerChannel / 8)
        let channels = Int(format.mChannelsPerFrame)
        let alignment = channels * sampleBytes
        let frames = CMSampleBufferGetNumSamples(sample.nativeSampleBuffer)
        guard frames > 0, frames <= Int(format.mSampleRate) / 4 else { return }

        func send(_ bytes: UnsafeRawPointer, _ count: Int) {
            sample.sourceID.withCString { source in
                audio(context, source, sample.timestampNanoseconds, UInt32(format.mSampleRate),
                      UInt16(channels), UInt16(format.mBitsPerChannel), UInt32(alignment), floating, bytes, count)
            }
        }

        if format.mFormatFlags & kAudioFormatFlagIsNonInterleaved == 0 {
            guard format.mBytesPerFrame == UInt32(alignment) else { return }
            if let block = CMSampleBufferGetDataBuffer(sample.nativeSampleBuffer) {
                var available = 0
                var total = 0
                var pointer: UnsafeMutablePointer<Int8>?
                if CMBlockBufferGetDataPointer(block, atOffset: 0, lengthAtOffsetOut: &available,
                                               totalLengthOut: &total, dataPointerOut: &pointer) == noErr,
                   let pointer, available >= frames * alignment {
                    send(pointer, frames * alignment)
                    return
                }
            }
            sample.payload.withUnsafeBytes { bytes in
                if let address = bytes.baseAddress, bytes.count >= frames * alignment {
                    send(address, frames * alignment)
                }
            }
            return
        }

        guard format.mBytesPerFrame == UInt32(sampleBytes) else { return }
        let sampleBuffer = sample.nativeSampleBuffer
        var listSize = 0
        _ = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
            sampleBuffer, bufferListSizeNeededOut: &listSize, bufferListOut: nil, bufferListSize: 0,
            blockBufferAllocator: nil, blockBufferMemoryAllocator: nil, flags: 0, blockBufferOut: nil
        )
        guard listSize > 0, listSize <= 4096 else { return }
        let listStorage = UnsafeMutableRawPointer.allocate(byteCount: listSize, alignment: MemoryLayout<AudioBufferList>.alignment)
        defer { listStorage.deallocate() }
        let list = listStorage.bindMemory(to: AudioBufferList.self, capacity: 1)
        var backing: CMBlockBuffer?
        guard CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
            sampleBuffer, bufferListSizeNeededOut: nil, bufferListOut: list, bufferListSize: listSize,
            blockBufferAllocator: nil, blockBufferMemoryAllocator: nil, flags: 0, blockBufferOut: &backing
        ) == noErr else { return }
        withExtendedLifetime(backing) {
            let planes = UnsafeMutableAudioBufferListPointer(list)
            guard planes.count == channels,
                  planes.allSatisfy({ $0.mNumberChannels == 1 && $0.mData != nil && Int($0.mDataByteSize) >= frames * sampleBytes })
            else { return }
            var packed = Data(count: frames * alignment)
            packed.withUnsafeMutableBytes { (output: UnsafeMutableRawBufferPointer) in
                guard let output = output.baseAddress else { return }
                for (channel, plane) in planes.enumerated() {
                    guard let input = plane.mData else { return }
                    for frame in 0..<frames {
                        output.advanced(by: frame * alignment + channel * sampleBytes)
                            .copyMemory(from: input.advanced(by: frame * sampleBytes), byteCount: sampleBytes)
                    }
                }
                send(output, frames * alignment)
            }
        }
    }
}

@_cdecl("proctoring_macos_capture_set_reviewer_feed")
public func proctoring_macos_capture_set_reviewer_feed(
    _ handle: UnsafeMutableRawPointer, _ context: UnsafeRawPointer,
    _ subscribed: ReviewerSubscriptionCallback, _ video: ReviewerVideoCallback, _ audio: ReviewerAudioCallback
) {
    Unmanaged<MacCaptureHandle>.fromOpaque(handle).takeUnretainedValue()
        .reviewerFeed = ReviewerMediaFeed(context: context, subscribed: subscribed, video: video, audio: audio)
}

private final class MacCaptureHandle: @unchecked Sendable {
    let coordinator: CaptureCoordinator
    let recorder: SegmentRecorder
    let eventQueue: CaptureEventQueue
    let liveFrameQueue: LiveVideoFrameQueue
    let liveCameraFrameQueue: LiveCameraFrameQueue
    let liveMicrophoneQueue: LiveMicrophoneQueue
    let liveSystemAudioQueue: LiveMicrophoneQueue
    let gazeFrameQueue: GazeVideoFrameQueue
    let ocrFrameQueue: OCRVideoFrameQueue
    let recordingPreview = RecordingPreview()
    fileprivate var reviewerFeed: ReviewerMediaFeed?
    private let originNanoseconds: UInt64
    private var inputActivityMonitor: InputActivityMonitor?
    private var primaryCameraID = ""
    private var primaryMicrophoneID = ""

    private let lifecycleLock = NSLock()
    private let stateLock = NSLock()
    private let workerFinished = DispatchSemaphore(value: 0)
    private var started = false
    private var captureStopped = false
    private var stopped = false

    init(
        sessionID: UUID,
        outputDirectory: URL,
        originNanoseconds: UInt64,
        nextSegmentIndices: [String: UInt64]
    ) throws {
        eventQueue = CaptureEventQueue()
        liveFrameQueue = LiveVideoFrameQueue()
        liveCameraFrameQueue = LiveCameraFrameQueue()
        liveMicrophoneQueue = LiveMicrophoneQueue()
        liveSystemAudioQueue = LiveMicrophoneQueue(expectedSource: .systemAudio)
        gazeFrameQueue = GazeVideoFrameQueue()
        ocrFrameQueue = OCRVideoFrameQueue()
        self.originNanoseconds = originNanoseconds
        coordinator = CaptureCoordinator()
        let outputEvents = eventQueue
        recorder = try SegmentRecorder(
            sessionID: sessionID,
            originNanoseconds: originNanoseconds,
            outputDirectory: outputDirectory,
            nextSegmentIndices: nextSegmentIndices,
            onEvent: { event in
                if let json = captureEventJSON(event) { outputEvents.push(json) }
            }
        )
    }

    func start(sourceIDs: [String]) throws {
        lifecycleLock.lock()
        defer { lifecycleLock.unlock() }
        guard !started, !stopped else { throw CaptureFFIError.lifecycle("capture can only be started once") }
        let selection = try CaptureSelection(sourceIDs: sourceIDs)
        let completion = OperationCompletion()
        let coordinator = self.coordinator
        liveFrameQueue.selectDisplay(sourceID: "display:\(selection.displayIDs[0])")
        primaryCameraID = selection.cameraUniqueIDs.first.map { "camera:\($0)" } ?? ""
        primaryMicrophoneID = selection.microphoneUniqueIDs.first.map { "microphone:\($0)" } ?? ""
        liveCameraFrameQueue.selectCamera(sourceID: primaryCameraID)
        liveSystemAudioQueue.setEnabled(false)
        Task.detached {
            do {
                try await coordinator.start(
                    displayIDs: selection.displayIDs,
                    cameraUniqueIDs: selection.cameraUniqueIDs,
                    microphoneUniqueIDs: selection.microphoneUniqueIDs,
                    recordSystemAudio: selection.recordSystemAudio
                )
                completion.finish()
            } catch {
                await coordinator.stop()
                completion.finish(error: error.localizedDescription)
            }
        }
        completion.semaphore.wait()
        if let error = completion.error() { throw CaptureFFIError.native(error) }
        ocrFrameQueue.configure(enabled: true)
        stateLock.lock()
        started = true
        stateLock.unlock()
        let outputEvents = eventQueue
        let monitor = InputActivityMonitor(originNanoseconds: originNanoseconds) { json in
            outputEvents.push(json)
        }
        inputActivityMonitor = monitor
        monitor.start()
        DispatchQueue(label: "by.beloai.proctoring.capture-segment-consumer", qos: .userInitiated)
            .async { [self] in consumeCaptureEvents() }
    }

    func nextEvent(timeoutMilliseconds: UInt32) -> String? {
        eventQueue.next(timeoutMilliseconds: timeoutMilliseconds)
    }

    func stop() throws {
        lifecycleLock.lock()
        defer { lifecycleLock.unlock() }
        stateLock.lock()
        if stopped {
            stateLock.unlock()
            return
        }
        let wasStarted = started
        stateLock.unlock()
        guard wasStarted else {
            stateLock.lock()
            stopped = true
            stateLock.unlock()
            eventQueue.close()
            return
        }

        let completion = OperationCompletion()
        let coordinator = self.coordinator
        inputActivityMonitor?.stop()
        inputActivityMonitor = nil
        Task.detached {
            await coordinator.stop()
            completion.finish()
        }
        completion.semaphore.wait()
        stateLock.lock()
        captureStopped = true
        stateLock.unlock()
        workerFinished.wait()
        ocrFrameQueue.configure(enabled: false)
        stateLock.lock()
        stopped = true
        stateLock.unlock()
    }

    private func consumeCaptureEvents() {
        while true {
            if let event = coordinator.nextEvent(timeout: 0.25) {
                if case .sample(let sample) = event {
                    liveFrameQueue.push(sample)
                    liveCameraFrameQueue.push(sample)
                    if sample.sourceID == primaryMicrophoneID { liveMicrophoneQueue.push(sample) }
                    liveSystemAudioQueue.push(sample)
                    if sample.sourceID == primaryCameraID { gazeFrameQueue.push(sample) }
                    ocrFrameQueue.push(sample)
                    reviewerFeed?.offer(sample)
                }
                recorder.consume(event)
                if case .sample(let sample) = event { recordingPreview.offer(sample) }
                continue
            }
            let hostTime = CMTimeConvertScale(
                CMClockGetTime(CMClockGetHostTimeClock()),
                timescale: 1_000_000_000,
                method: .default
            ).value
            if hostTime > 0 { recorder.flushDueSegments(nowNanoseconds: UInt64(hostTime)) }
            stateLock.lock()
            let shouldFinish = captureStopped
            stateLock.unlock()
            if shouldFinish { break }
        }
        recorder.stop()
        eventQueue.close()
        workerFinished.signal()
    }
}

struct CaptureSelection {
    let displayIDs: [UInt32]
    let cameraUniqueIDs: [String]
    let microphoneUniqueIDs: [String]
    let recordSystemAudio: Bool

    init(sourceIDs: [String]) throws {
        var displays: [UInt32] = []
        var cameras: [String] = []
        var microphones: [String] = []
        var seen = Set<String>()
        for sourceID in sourceIDs where seen.insert(sourceID).inserted {
            if sourceID.hasPrefix("display:"),
               let displayID = UInt32(sourceID.dropFirst("display:".count)) {
                displays.append(displayID)
            } else if sourceID.hasPrefix("camera:") {
                cameras.append(String(sourceID.dropFirst("camera:".count)))
            } else if sourceID.hasPrefix("microphone:") {
                microphones.append(String(sourceID.dropFirst("microphone:".count)))
            } else if sourceID == "systemAudio:auto" {
                // ScreenCaptureKit captures system audio from the lowest
                // selected display; it does not accept a separate device ID.
            } else {
                throw CaptureFFIError.selection("unsupported source identifier: \(sourceID)")
            }
        }
        guard !displays.isEmpty else { throw CaptureFFIError.selection("at least one display source is required") }
        guard !cameras.contains(""), !microphones.contains("") else {
            throw CaptureFFIError.selection("empty device identifier")
        }
        displayIDs = displays.sorted()
        cameraUniqueIDs = cameras
        microphoneUniqueIDs = microphones
        recordSystemAudio = seen.contains("systemAudio:auto")
    }
}

private enum CaptureFFIError: Error, LocalizedError {
    case invalidArgument(String)
    case selection(String)
    case lifecycle(String)
    case native(String)

    var errorDescription: String? {
        switch self {
        case .invalidArgument(let message), .selection(let message), .lifecycle(let message), .native(let message):
            return message
        }
    }
}

func captureEventJSON(_ event: SegmentRecorderEvent) -> String? {
    switch event {
    case .finalized(let segment):
        return jsonString([
            "type": "segmentFinalized",
            "objectId": segment.objectID.uuidString.lowercased(),
            "sourceId": segment.sourceID,
            "segmentIndex": segment.segmentIndex,
            "startedAtMs": segment.startedAtMs,
            "endedAtMs": segment.endedAtMs,
            "contentType": segment.contentType,
            "path": segment.url.path,
            "sizeBytes": segment.sizeBytes,
        ])
    case .coverageGap(let gap):
        return jsonString([
            "type": "coverageGap",
            "sourceId": gap.sourceID,
            "startedAtMs": gap.startedAtMs,
            "endedAtMs": gap.endedAtMs,
            "reason": gap.reason,
        ])
    case .sourceFailure(let sourceID, let reason, let temporaryFile):
        return jsonString([
            "type": "sourceFailure",
            "sourceId": sourceID,
            "reason": reason,
            "preservedTemporaryFile": temporaryFile?.path as Any? ?? NSNull(),
        ])
    }
}

private func jsonString(_ object: Any) -> String? {
    guard let data = try? JSONSerialization.data(withJSONObject: object, options: [.sortedKeys]),
          let string = String(data: data, encoding: .utf8) else { return nil }
    return string
}

private func strdupUTF8(_ string: String) -> UnsafeMutablePointer<CChar>? {
    string.withCString { strdup($0) }
}

private func setError(_ message: String, output: UnsafeMutablePointer<UnsafeMutablePointer<CChar>?>?) {
    output?.pointee = strdupUTF8(message)
}

private func withCStringArgument<T>(
    _ pointer: UnsafePointer<CChar>?,
    name: String,
    body: (String) throws -> T
) throws -> T {
    guard let pointer else { throw CaptureFFIError.invalidArgument("\(name) is null") }
    return try body(String(cString: pointer))
}

@_cdecl("proctoring_macos_capture_enumerate")
public func proctoring_macos_capture_enumerate(
    _ resultJSON: UnsafeMutablePointer<UnsafeMutablePointer<CChar>?>?,
    _ errorMessage: UnsafeMutablePointer<UnsafeMutablePointer<CChar>?>?
) -> Int32 {
    guard let resultJSON else {
        setError("result output pointer is null", output: errorMessage)
        return -1
    }
    resultJSON.pointee = nil
    errorMessage?.pointee = nil
    let completion = OperationCompletion()
    let result = NativeResultBox()
    Task.detached {
        do {
            let devices = try await CaptureCoordinator.enumerateDevices()
            let sources = devices.map { device -> [String: Any] in
                ["id": device.id, "label": device.label, "kind": device.kind.rawValue, "unavailable": device.unavailable]
            }
            let includesDisplay = devices.contains { $0.kind == .display }
            var completeSources = sources
            if includesDisplay {
                completeSources.append([
                    "id": "systemAudio:auto",
                    "label": "System audio (captured from the lowest selected display)",
                    "kind": "systemAudio",
                ])
            }
            result.set(jsonString(completeSources), error: nil)
        } catch {
            result.set(nil, error: error.localizedDescription)
        }
        completion.finish()
    }
    completion.semaphore.wait()
    if let error = result.error {
        setError(error, output: errorMessage)
        return -1
    }
    guard let json = result.value, let duplicated = strdupUTF8(json) else {
        setError("could not encode native source inventory", output: errorMessage)
        return -1
    }
    resultJSON.pointee = duplicated
    return 0
}

@_cdecl("proctoring_macos_capture_create")
public func proctoring_macos_capture_create(
    _ sessionID: UnsafePointer<CChar>?,
    _ outputDirectory: UnsafePointer<CChar>?,
    _ originNanoseconds: UInt64,
    _ nextSegmentIndicesJSON: UnsafePointer<CChar>?,
    _ handleOutput: UnsafeMutablePointer<UnsafeMutableRawPointer?>?,
    _ errorMessage: UnsafeMutablePointer<UnsafeMutablePointer<CChar>?>?
) -> Int32 {
    guard let handleOutput else {
        setError("handle output pointer is null", output: errorMessage)
        return -1
    }
    handleOutput.pointee = nil
    errorMessage?.pointee = nil
    do {
        let sessionText = try withCStringArgument(sessionID, name: "session ID") { $0 }
        let directoryText = try withCStringArgument(outputDirectory, name: "output directory") { $0 }
        let indexText = try withCStringArgument(nextSegmentIndicesJSON, name: "segment indexes") { $0 }
        guard let uuid = UUID(uuidString: sessionText) else {
            throw CaptureFFIError.invalidArgument("session ID is not a UUID")
        }
        let nextSegmentIndices = try JSONDecoder().decode(
            [String: UInt64].self,
            from: Data(indexText.utf8)
        )
        let handle = try MacCaptureHandle(
            sessionID: uuid,
            outputDirectory: URL(fileURLWithPath: directoryText, isDirectory: true),
            originNanoseconds: originNanoseconds,
            nextSegmentIndices: nextSegmentIndices
        )
        handleOutput.pointee = Unmanaged.passRetained(handle).toOpaque()
        return 0
    } catch {
        setError(error.localizedDescription, output: errorMessage)
        return -1
    }
}

@_cdecl("proctoring_macos_capture_start")
public func proctoring_macos_capture_start(
    _ handlePointer: UnsafeMutableRawPointer?,
    _ sourceIDsJSON: UnsafePointer<CChar>?,
    _ errorMessage: UnsafeMutablePointer<UnsafeMutablePointer<CChar>?>?
) -> Int32 {
    errorMessage?.pointee = nil
    do {
        guard let handlePointer else { throw CaptureFFIError.invalidArgument("capture handle is null") }
        let json = try withCStringArgument(sourceIDsJSON, name: "source selection") { $0 }
        let sourceIDs = try JSONDecoder().decode([String].self, from: Data(json.utf8))
        try Unmanaged<MacCaptureHandle>.fromOpaque(handlePointer).takeUnretainedValue().start(sourceIDs: sourceIDs)
        return 0
    } catch {
        setError(error.localizedDescription, output: errorMessage)
        return -1
    }
}

@_cdecl("proctoring_macos_capture_next_event")
public func proctoring_macos_capture_next_event(
    _ handlePointer: UnsafeMutableRawPointer?,
    _ timeoutMilliseconds: UInt32,
    _ eventJSON: UnsafeMutablePointer<UnsafeMutablePointer<CChar>?>?,
    _ errorMessage: UnsafeMutablePointer<UnsafeMutablePointer<CChar>?>?
) -> Int32 {
    guard let eventJSON else {
        setError("event output pointer is null", output: errorMessage)
        return -1
    }
    eventJSON.pointee = nil
    errorMessage?.pointee = nil
    guard let handlePointer else {
        setError("capture handle is null", output: errorMessage)
        return -1
    }
    let handle = Unmanaged<MacCaptureHandle>.fromOpaque(handlePointer).takeUnretainedValue()
    guard let event = handle.nextEvent(timeoutMilliseconds: timeoutMilliseconds) else { return 0 }
    guard let duplicated = strdupUTF8(event) else {
        setError("could not allocate event JSON", output: errorMessage)
        return -1
    }
    eventJSON.pointee = duplicated
    return 1
}

@_cdecl("proctoring_macos_capture_preview")
public func proctoring_macos_capture_preview(
    _ handle: UnsafeMutableRawPointer?,
    _ sourceID: UnsafePointer<CChar>?,
    _ width: UnsafeMutablePointer<UInt32>,
    _ height: UnsafeMutablePointer<UInt32>,
    _ pixels: UnsafeMutablePointer<UnsafeMutablePointer<UInt8>?>,
    _ pixelCount: UnsafeMutablePointer<Int>
) -> Int32 {
    pixels.pointee = nil
    pixelCount.pointee = 0
    guard let handle, let sourceID else { return -1 }
    let capture = Unmanaged<MacCaptureHandle>.fromOpaque(handle).takeUnretainedValue()
    guard let value = capture.recordingPreview.request(String(cString: sourceID)) else { return 0 }
    switch value {
    case .audio(let level):
        width.pointee = UInt32(level * 10_000)
        return 2
    case .video(let frame):
        guard let storage = malloc(frame.rgb.count)?.assumingMemoryBound(to: UInt8.self) else { return -1 }
        frame.rgb.copyBytes(to: storage, count: frame.rgb.count)
        width.pointee = UInt32(frame.width)
        height.pointee = UInt32(frame.height)
        pixels.pointee = storage
        pixelCount.pointee = frame.rgb.count
        return 1
    }
}

@_cdecl("proctoring_macos_capture_select_live_display")
public func proctoring_macos_capture_select_live_display(
    _ handle: UnsafeMutableRawPointer?,
    _ sourceID: UnsafePointer<CChar>?
) -> Int32 {
    guard let handle, let sourceID else { return -1 }
    Unmanaged<MacCaptureHandle>.fromOpaque(handle).takeUnretainedValue()
        .liveFrameQueue.selectDisplay(sourceID: String(cString: sourceID))
    return 0
}

@_cdecl("proctoring_macos_capture_set_live_frames")
public func proctoring_macos_capture_set_live_frames(
    _ handle: UnsafeMutableRawPointer?,
    _ enabled: Int32
) -> Int32 {
    guard let handle else { return -1 }
    Unmanaged<MacCaptureHandle>.fromOpaque(handle).takeUnretainedValue()
        .liveFrameQueue.setEnabled(enabled != 0)
    return 0
}

@_cdecl("proctoring_macos_capture_next_live_frame")
public func proctoring_macos_capture_next_live_frame(
    _ handle: UnsafeMutableRawPointer?,
    _ timeoutMilliseconds: UInt32,
    _ sourceID: UnsafeMutablePointer<UnsafeMutablePointer<CChar>?>?,
    _ timestampNanoseconds: UnsafeMutablePointer<UInt64>?,
    _ width: UnsafeMutablePointer<UInt32>?,
    _ height: UnsafeMutablePointer<UInt32>?,
    _ bytesPerRow: UnsafeMutablePointer<UInt32>?,
    _ droppedBefore: UnsafeMutablePointer<UInt64>?,
    _ pixels: UnsafeMutablePointer<UnsafeMutablePointer<UInt8>?>?,
    _ pixelCount: UnsafeMutablePointer<Int>?
) -> Int32 {
    guard let handle, let sourceID, let timestampNanoseconds, let width, let height,
          let bytesPerRow, let droppedBefore, let pixels, let pixelCount else { return -1 }
    sourceID.pointee = nil
    pixels.pointee = nil
    pixelCount.pointee = 0
    let capture = Unmanaged<MacCaptureHandle>.fromOpaque(handle).takeUnretainedValue()
    guard let frame = capture.liveFrameQueue.next(timeoutMilliseconds: timeoutMilliseconds) else {
        return 0
    }
    guard frame.pixels.count <= 64 * 1024 * 1024,
          let source = strdupUTF8(frame.sourceID) else { return -1 }
    guard let storage = malloc(frame.pixels.count)?.assumingMemoryBound(to: UInt8.self) else {
        free(source)
        return -1
    }
    frame.pixels.copyBytes(to: storage, count: frame.pixels.count)
    sourceID.pointee = source
    timestampNanoseconds.pointee = frame.timestampNanoseconds
    width.pointee = frame.width
    height.pointee = frame.height
    bytesPerRow.pointee = frame.bytesPerRow
    droppedBefore.pointee = frame.droppedBefore
    pixels.pointee = storage
    pixelCount.pointee = frame.pixels.count
    return 1
}

@_cdecl("proctoring_macos_capture_free_live_pixels")
public func proctoring_macos_capture_free_live_pixels(_ pixels: UnsafeMutablePointer<UInt8>?) {
    if let pixels { free(pixels) }
}

@_cdecl("proctoring_macos_capture_set_live_audio")
public func proctoring_macos_capture_set_live_audio(
    _ handle: UnsafeMutableRawPointer?, _ enabled: Int32
) -> Int32 {
    guard let handle else { return -1 }
    Unmanaged<MacCaptureHandle>.fromOpaque(handle).takeUnretainedValue()
        .liveMicrophoneQueue.setEnabled(enabled != 0)
    return 0
}

@_cdecl("proctoring_macos_capture_next_live_audio")
public func proctoring_macos_capture_next_live_audio(
    _ handle: UnsafeMutableRawPointer?,
    _ timestampNanoseconds: UnsafeMutablePointer<UInt64>?,
    _ sampleRate: UnsafeMutablePointer<UInt32>?,
    _ channels: UnsafeMutablePointer<UInt16>?,
    _ bitsPerSample: UnsafeMutablePointer<UInt16>?,
    _ isFloat: UnsafeMutablePointer<Int32>?,
    _ blockAlign: UnsafeMutablePointer<UInt32>?,
    _ droppedBefore: UnsafeMutablePointer<UInt64>?,
    _ samples: UnsafeMutablePointer<UnsafeMutablePointer<UInt8>?>?,
    _ sampleCount: UnsafeMutablePointer<Int>?
) -> Int32 {
    guard let handle, let timestampNanoseconds, let sampleRate, let channels,
          let bitsPerSample, let isFloat, let blockAlign, let droppedBefore,
          let samples, let sampleCount else { return -1 }
    samples.pointee = nil; sampleCount.pointee = 0
    let capture = Unmanaged<MacCaptureHandle>.fromOpaque(handle).takeUnretainedValue()
    guard let chunk = capture.liveMicrophoneQueue.next() else { return 0 }
    guard !chunk.samples.isEmpty, chunk.samples.count <= 256 * 1024,
          let storage = malloc(chunk.samples.count)?.assumingMemoryBound(to: UInt8.self) else { return -1 }
    chunk.samples.copyBytes(to: storage, count: chunk.samples.count)
    timestampNanoseconds.pointee = chunk.timestampNanoseconds
    sampleRate.pointee = chunk.sampleRate; channels.pointee = chunk.channels
    bitsPerSample.pointee = chunk.bitsPerSample; isFloat.pointee = chunk.isFloat ? 1 : 0
    blockAlign.pointee = chunk.blockAlign; droppedBefore.pointee = chunk.droppedBefore
    samples.pointee = storage; sampleCount.pointee = chunk.samples.count
    return 1
}

@_cdecl("proctoring_macos_capture_free_live_audio")
public func proctoring_macos_capture_free_live_audio(_ samples: UnsafeMutablePointer<UInt8>?) {
    if let samples { free(samples) }
}

@_cdecl("proctoring_macos_capture_set_live_system_audio")
public func proctoring_macos_capture_set_live_system_audio(
    _ handle: UnsafeMutableRawPointer?, _ enabled: Int32
) -> Int32 {
    guard let handle else { return -1 }
    Unmanaged<MacCaptureHandle>.fromOpaque(handle).takeUnretainedValue()
        .liveSystemAudioQueue.setEnabled(enabled != 0)
    return 0
}

@_cdecl("proctoring_macos_capture_next_live_system_audio")
public func proctoring_macos_capture_next_live_system_audio(
    _ handle: UnsafeMutableRawPointer?,
    _ timestampNanoseconds: UnsafeMutablePointer<UInt64>?,
    _ sampleRate: UnsafeMutablePointer<UInt32>?,
    _ channels: UnsafeMutablePointer<UInt16>?,
    _ bitsPerSample: UnsafeMutablePointer<UInt16>?,
    _ isFloat: UnsafeMutablePointer<Int32>?,
    _ blockAlign: UnsafeMutablePointer<UInt32>?,
    _ droppedBefore: UnsafeMutablePointer<UInt64>?,
    _ samples: UnsafeMutablePointer<UnsafeMutablePointer<UInt8>?>?,
    _ sampleCount: UnsafeMutablePointer<Int>?
) -> Int32 {
    guard let handle, let timestampNanoseconds, let sampleRate, let channels,
          let bitsPerSample, let isFloat, let blockAlign, let droppedBefore,
          let samples, let sampleCount else { return -1 }
    samples.pointee = nil; sampleCount.pointee = 0
    let capture = Unmanaged<MacCaptureHandle>.fromOpaque(handle).takeUnretainedValue()
    guard let chunk = capture.liveSystemAudioQueue.next() else { return 0 }
    guard !chunk.samples.isEmpty, chunk.samples.count <= 256 * 1024,
          let storage = malloc(chunk.samples.count)?.assumingMemoryBound(to: UInt8.self) else { return -1 }
    chunk.samples.copyBytes(to: storage, count: chunk.samples.count)
    timestampNanoseconds.pointee = chunk.timestampNanoseconds
    sampleRate.pointee = chunk.sampleRate; channels.pointee = chunk.channels
    bitsPerSample.pointee = chunk.bitsPerSample; isFloat.pointee = chunk.isFloat ? 1 : 0
    blockAlign.pointee = chunk.blockAlign; droppedBefore.pointee = chunk.droppedBefore
    samples.pointee = storage; sampleCount.pointee = chunk.samples.count
    return 1
}

@_cdecl("proctoring_macos_capture_set_live_camera")
public func proctoring_macos_capture_set_live_camera(
    _ handle: UnsafeMutableRawPointer?, _ enabled: Int32
) -> Int32 {
    guard let handle else { return -1 }
    Unmanaged<MacCaptureHandle>.fromOpaque(handle).takeUnretainedValue()
        .liveCameraFrameQueue.setEnabled(enabled != 0)
    return 0
}

@_cdecl("proctoring_macos_capture_next_live_camera_frame")
public func proctoring_macos_capture_next_live_camera_frame(
    _ handle: UnsafeMutableRawPointer?,
    _ sourceID: UnsafeMutablePointer<UnsafeMutablePointer<CChar>?>?,
    _ timestampNanoseconds: UnsafeMutablePointer<UInt64>?,
    _ width: UnsafeMutablePointer<UInt32>?,
    _ height: UnsafeMutablePointer<UInt32>?,
    _ bytesPerRow: UnsafeMutablePointer<UInt32>?,
    _ droppedBefore: UnsafeMutablePointer<UInt64>?,
    _ pixels: UnsafeMutablePointer<UnsafeMutablePointer<UInt8>?>?,
    _ pixelCount: UnsafeMutablePointer<Int>?
) -> Int32 {
    guard let handle, let sourceID, let timestampNanoseconds, let width, let height,
          let bytesPerRow, let droppedBefore, let pixels, let pixelCount else { return -1 }
    sourceID.pointee = nil; pixels.pointee = nil; pixelCount.pointee = 0
    let capture = Unmanaged<MacCaptureHandle>.fromOpaque(handle).takeUnretainedValue()
    guard let frame = capture.liveCameraFrameQueue.next() else { return 0 }
    guard frame.pixels.count <= 32 * 1024 * 1024,
          let source = strdupUTF8(frame.sourceID) else { return -1 }
    guard let storage = malloc(frame.pixels.count)?.assumingMemoryBound(to: UInt8.self) else {
        free(source)
        return -1
    }
    frame.pixels.copyBytes(to: storage, count: frame.pixels.count)
    sourceID.pointee = source; timestampNanoseconds.pointee = frame.timestampNanoseconds
    width.pointee = frame.width; height.pointee = frame.height
    bytesPerRow.pointee = frame.bytesPerRow; droppedBefore.pointee = frame.droppedBefore
    pixels.pointee = storage; pixelCount.pointee = frame.pixels.count
    return 1
}

@_cdecl("proctoring_macos_capture_free_live_camera_pixels")
public func proctoring_macos_capture_free_live_camera_pixels(_ pixels: UnsafeMutablePointer<UInt8>?) {
    if let pixels { free(pixels) }
}

@_cdecl("proctoring_macos_capture_set_gaze_analysis")
public func proctoring_macos_capture_set_gaze_analysis(
    _ handle: UnsafeMutableRawPointer?,
    _ enabled: Int32,
    _ sampleIntervalMilliseconds: UInt32
) -> Int32 {
    guard let handle else { return -1 }
    Unmanaged<MacCaptureHandle>.fromOpaque(handle).takeUnretainedValue()
        .gazeFrameQueue.configure(
            enabled: enabled != 0,
            intervalNanoseconds: UInt64(sampleIntervalMilliseconds) * 1_000_000
        )
    return 0
}

@_cdecl("proctoring_macos_capture_next_gaze_frame")
public func proctoring_macos_capture_next_gaze_frame(
    _ handle: UnsafeMutableRawPointer?,
    _ timeoutMilliseconds: UInt32,
    _ sourceID: UnsafeMutablePointer<UnsafeMutablePointer<CChar>?>?,
    _ timestampNanoseconds: UnsafeMutablePointer<UInt64>?,
    _ width: UnsafeMutablePointer<UInt32>?,
    _ height: UnsafeMutablePointer<UInt32>?,
    _ bytesPerRow: UnsafeMutablePointer<UInt32>?,
    _ droppedBefore: UnsafeMutablePointer<UInt64>?,
    _ pixels: UnsafeMutablePointer<UnsafeMutablePointer<UInt8>?>?,
    _ pixelCount: UnsafeMutablePointer<Int>?
) -> Int32 {
    guard let handle, let sourceID, let timestampNanoseconds, let width, let height,
          let bytesPerRow, let droppedBefore, let pixels, let pixelCount else { return -1 }
    sourceID.pointee = nil
    pixels.pointee = nil
    pixelCount.pointee = 0
    let capture = Unmanaged<MacCaptureHandle>.fromOpaque(handle).takeUnretainedValue()
    guard let frame = capture.gazeFrameQueue.next(timeoutMilliseconds: timeoutMilliseconds) else {
        return 0
    }
    guard frame.pixels.count <= 64 * 1024 * 1024,
          let source = strdupUTF8(frame.sourceID) else { return -1 }
    guard let storage = malloc(frame.pixels.count)?.assumingMemoryBound(to: UInt8.self) else {
        free(source)
        return -1
    }
    frame.pixels.copyBytes(to: storage, count: frame.pixels.count)
    sourceID.pointee = source
    timestampNanoseconds.pointee = frame.timestampNanoseconds
    width.pointee = frame.width
    height.pointee = frame.height
    bytesPerRow.pointee = frame.bytesPerRow
    droppedBefore.pointee = frame.droppedBefore
    pixels.pointee = storage
    pixelCount.pointee = frame.pixels.count
    return 1
}

@_cdecl("proctoring_macos_capture_free_gaze_pixels")
public func proctoring_macos_capture_free_gaze_pixels(_ pixels: UnsafeMutablePointer<UInt8>?) {
    if let pixels { free(pixels) }
}

@_cdecl("proctoring_macos_capture_next_ocr_frame")
public func proctoring_macos_capture_next_ocr_frame(
    _ handle: UnsafeMutableRawPointer?,
    _ timeoutMilliseconds: UInt32,
    _ sourceID: UnsafeMutablePointer<UnsafeMutablePointer<CChar>?>?,
    _ timestampNanoseconds: UnsafeMutablePointer<UInt64>?,
    _ width: UnsafeMutablePointer<UInt32>?,
    _ height: UnsafeMutablePointer<UInt32>?,
    _ bytesPerRow: UnsafeMutablePointer<UInt32>?,
    _ droppedBefore: UnsafeMutablePointer<UInt64>?,
    _ pixels: UnsafeMutablePointer<UnsafeMutablePointer<UInt8>?>?,
    _ pixelCount: UnsafeMutablePointer<Int>?
) -> Int32 {
    guard let handle, let sourceID, let timestampNanoseconds, let width, let height,
          let bytesPerRow, let droppedBefore, let pixels, let pixelCount else { return -1 }
    sourceID.pointee = nil
    pixels.pointee = nil
    pixelCount.pointee = 0
    let capture = Unmanaged<MacCaptureHandle>.fromOpaque(handle).takeUnretainedValue()
    guard let frame = capture.ocrFrameQueue.next(timeoutMilliseconds: timeoutMilliseconds) else { return 0 }
    guard frame.pixels.count <= 16 * 1024 * 1024,
          let source = strdupUTF8(frame.sourceID) else { return -1 }
    let storage: UnsafeMutablePointer<UInt8>?
    if frame.pixels.isEmpty {
        storage = nil
    } else {
        guard let allocated = malloc(frame.pixels.count)?.assumingMemoryBound(to: UInt8.self) else {
            free(source)
            return -1
        }
        frame.pixels.copyBytes(to: allocated, count: frame.pixels.count)
        storage = allocated
    }
    sourceID.pointee = source
    timestampNanoseconds.pointee = frame.timestampNanoseconds
    width.pointee = frame.width
    height.pointee = frame.height
    bytesPerRow.pointee = frame.bytesPerRow
    droppedBefore.pointee = frame.droppedBefore
    pixels.pointee = storage
    pixelCount.pointee = frame.pixels.count
    return 1
}

@_cdecl("proctoring_macos_capture_free_ocr_pixels")
public func proctoring_macos_capture_free_ocr_pixels(_ pixels: UnsafeMutablePointer<UInt8>?) {
    if let pixels { free(pixels) }
}

@_cdecl("proctoring_macos_capture_display_bounds")
public func proctoring_macos_capture_display_bounds(
    _ displayID: UInt32,
    _ x: UnsafeMutablePointer<Int32>?,
    _ y: UnsafeMutablePointer<Int32>?,
    _ width: UnsafeMutablePointer<UInt32>?,
    _ height: UnsafeMutablePointer<UInt32>?
) -> Int32 {
    guard let x, let y, let width, let height,
          CGDisplayIsOnline(displayID) != 0 else { return -1 }
    let bounds = CGDisplayBounds(displayID)
    guard bounds.width > 0, bounds.height > 0,
          bounds.origin.x.isFinite, bounds.origin.y.isFinite,
          bounds.width.isFinite, bounds.height.isFinite else { return -1 }
    x.pointee = Int32(bounds.origin.x.rounded(.down))
    y.pointee = Int32(bounds.origin.y.rounded(.down))
    width.pointee = UInt32(bounds.width.rounded(.up))
    height.pointee = UInt32(bounds.height.rounded(.up))
    return 0
}

@_cdecl("proctoring_macos_capture_stop")
public func proctoring_macos_capture_stop(
    _ handlePointer: UnsafeMutableRawPointer?,
    _ errorMessage: UnsafeMutablePointer<UnsafeMutablePointer<CChar>?>?
) -> Int32 {
    errorMessage?.pointee = nil
    guard let handlePointer else {
        setError("capture handle is null", output: errorMessage)
        return -1
    }
    do {
        try Unmanaged<MacCaptureHandle>.fromOpaque(handlePointer).takeUnretainedValue().stop()
        return 0
    } catch {
        setError(error.localizedDescription, output: errorMessage)
        return -1
    }
}

@_cdecl("proctoring_macos_capture_destroy")
public func proctoring_macos_capture_destroy(_ handlePointer: UnsafeMutableRawPointer?) {
    guard let handlePointer else { return }
    let handle = Unmanaged<MacCaptureHandle>.fromOpaque(handlePointer).takeRetainedValue()
    try? handle.stop()
}

@_cdecl("proctoring_macos_capture_free_string")
public func proctoring_macos_capture_free_string(_ value: UnsafeMutablePointer<CChar>?) {
    guard let value else { return }
    free(value)
}

/// Returns the CoreMedia host clock used by ScreenCaptureKit and
/// AVFoundation sample timestamps. Rust must take this once per session and
/// pass the same origin to create().
@_cdecl("proctoring_macos_capture_host_time_nanoseconds")
public func proctoring_macos_capture_host_time_nanoseconds() -> UInt64 {
    let time = CMClockGetTime(CMClockGetHostTimeClock())
    guard time.isValid, time.isNumeric else { return 0 }
    let nanoseconds = CMTimeConvertScale(time, timescale: 1_000_000_000, method: .default).value
    return nanoseconds > 0 ? UInt64(nanoseconds) : 0
}

private final class NativeResultBox: @unchecked Sendable {
    private let lock = NSLock()
    private var storedValue: String?
    private var storedError: String?

    var value: String? {
        lock.lock()
        defer { lock.unlock() }
        return storedValue
    }

    var error: String? {
        lock.lock()
        defer { lock.unlock() }
        return storedError
    }

    func set(_ value: String?, error: String?) {
        lock.lock()
        storedValue = value
        storedError = error
        lock.unlock()
    }
}


/// Best-effort public-API snapshot of Launch Services applications. This omits
/// background and non-GUI processes by design, so `partial` is always true.
@_cdecl("proctoring_macos_process_snapshot")
public func proctoring_macos_process_snapshot(
    _ resultJSON: UnsafeMutablePointer<UnsafeMutablePointer<CChar>?>?,
    _ errorMessage: UnsafeMutablePointer<UnsafeMutablePointer<CChar>?>?
) -> Int32 {
    resultJSON?.pointee = nil
    errorMessage?.pointee = nil
    guard let resultJSON else {
        setError("process snapshot output pointer is null", output: errorMessage)
        return -1
    }
    let applications = NSWorkspace.shared.runningApplications
    var names: [String] = []
    var incomplete = applications.count > 512
    for application in applications.prefix(512) {
        guard let name = application.executableURL?.lastPathComponent,
              !name.isEmpty,
              !name.contains("/") else {
            incomplete = true
            continue
        }
        names.append(name)
    }
    let payload: [String: Any] = [
        "names": Array(Set(names)).sorted(),
        "partial": true, // Launch Services omits background/non-GUI processes.
        "incomplete": incomplete,
    ]
    do {
        let data = try JSONSerialization.data(withJSONObject: payload, options: [.sortedKeys])
        guard let json = String(data: data, encoding: .utf8),
              let allocated = strdup(json) else {
            setError("could not allocate process snapshot JSON", output: errorMessage)
            return -1
        }
        resultJSON.pointee = allocated
        return 0
    } catch {
        setError("could not encode process snapshot JSON", output: errorMessage)
        return -1
    }
}
