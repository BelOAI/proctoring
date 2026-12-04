import AudioToolbox
import CoreVideo
import CoreMedia
import Foundation

struct RecordingThumbnail {
    let width: Int
    let height: Int
    let rgb: Data

    init?(buffer: CVPixelBuffer) {
        guard CVPixelBufferGetPixelFormatType(buffer) == kCVPixelFormatType_32BGRA,
              CVPixelBufferLockBaseAddress(buffer, .readOnly) == kCVReturnSuccess else { return nil }
        defer { CVPixelBufferUnlockBaseAddress(buffer, .readOnly) }
        guard let address = CVPixelBufferGetBaseAddress(buffer) else { return nil }

        let inputWidth = CVPixelBufferGetWidth(buffer)
        let inputHeight = CVPixelBufferGetHeight(buffer)
        let stride = CVPixelBufferGetBytesPerRow(buffer)
        guard inputWidth > 0, inputHeight > 0, stride / 4 >= inputWidth else { return nil }
        let maxEdge = 384
        let scale = max(inputWidth, inputHeight, maxEdge)
        let width = max(1, inputWidth * maxEdge / scale)
        let height = max(1, inputHeight * maxEdge / scale)
        let pixels = address.assumingMemoryBound(to: UInt8.self)
        var rgb = Data(count: width * height * 3)
        rgb.withUnsafeMutableBytes { (bytes: UnsafeMutableRawBufferPointer) in
            let output = bytes.bindMemory(to: UInt8.self)
            for y in 0..<height {
                let row = (y * inputHeight / height) * stride
                for x in 0..<width {
                    let source = row + (x * inputWidth / width) * 4
                    let destination = (y * width + x) * 3
                    output[destination] = pixels[source + 2]
                    output[destination + 1] = pixels[source + 1]
                    output[destination + 2] = pixels[source]
                }
            }
        }
        self.width = width
        self.height = height
        self.rgb = rgb
    }
}

enum RecordingPreviewValue {
    case video(RecordingThumbnail)
    case audio(Float)
}

final class RecordingPreview: @unchecked Sendable {
    private struct Request {
        let generation: UInt64
        var lastRequest: TimeInterval
        var latest: (stamp: TimeInterval, value: RecordingPreviewValue)?
    }

    private let lock = NSLock()
    private var requests: [String: Request] = [:]
    private var generation: UInt64 = 0
    private let expiry = 1.8
    private let sampleInterval = 0.32

    func request(_ sourceID: String) -> RecordingPreviewValue? {
        lock.lock()
        defer { lock.unlock() }
        let now = ProcessInfo.processInfo.systemUptime
        requests = requests.filter { now - $0.value.lastRequest < expiry }
        if requests[sourceID] == nil {
            guard requests.count < 32 else { return nil }
            generation &+= 1
            requests[sourceID] = Request(generation: generation, lastRequest: now)
        }
        requests[sourceID]?.lastRequest = now
        guard let latest = requests[sourceID]?.latest, now - latest.stamp < expiry else { return nil }
        return latest.value
    }

    // Preview work is optional and never waits on the UI.
    func offer(_ sample: CaptureSample) {
        guard lock.try() else { return }
        let now = ProcessInfo.processInfo.systemUptime
        let sourceID = sample.sourceID
        let isVideo = sample.source == .display || sample.source == .camera
        guard let request = requests[sourceID], now - request.lastRequest < expiry,
              !isVideo || (request.latest.map { now - $0.stamp >= sampleInterval } ?? true) else {
            lock.unlock()
            return
        }
        lock.unlock()

        var value: RecordingPreviewValue
        switch sample.source {
        case .display, .camera:
            guard let buffer = CMSampleBufferGetImageBuffer(sample.nativeSampleBuffer),
                  let frame = RecordingThumbnail(buffer: buffer) else { return }
            value = .video(frame)
        case .microphone, .systemAudio:
            guard let level = audioPeak(sample) else { return }
            value = .audio(level)
        }
        guard lock.try() else { return }
        if request.generation == requests[sourceID]?.generation {
            if case .audio(let level) = value, let previous = request.latest, case .audio(let earlier) = previous.value {
                value = .audio(max(level, earlier * Float(exp(-6 * (now - previous.stamp)))))
            }
            requests[sourceID]?.latest = (now, value)
        }
        lock.unlock()
    }

    private func audioPeak(_ sample: CaptureSample) -> Float? {
        guard let description = CMSampleBufferGetFormatDescription(sample.nativeSampleBuffer),
              let format = CMAudioFormatDescriptionGetStreamBasicDescription(description)?.pointee,
              format.mFormatID == kAudioFormatLinearPCM else { return nil }
        let bytes = sample.payload
        guard !bytes.isEmpty else { return nil }
        let floating = format.mFormatFlags & kAudioFormatFlagIsFloat != 0
        let bigEndian = format.mFormatFlags & kAudioFormatFlagIsBigEndian != 0
        return bytes.withUnsafeBytes { samples in
            switch (floating, format.mBitsPerChannel) {
            case (true, 32):
                return peak(samples, as: UInt32.self) {
                    abs(Float(bitPattern: bigEndian ? UInt32(bigEndian: $0) : UInt32(littleEndian: $0)))
                }
            case (false, 16):
                return peak(samples, as: Int16.self) {
                    abs(Float(bigEndian ? Int16(bigEndian: $0) : Int16(littleEndian: $0))) / 32_768
                }
            case (false, 32):
                return peak(samples, as: Int32.self) {
                    abs(Float(bigEndian ? Int32(bigEndian: $0) : Int32(littleEndian: $0))) / 2_147_483_648
                }
            default: return nil
            }
        }
    }

    private func peak<T>(_ bytes: UnsafeRawBufferPointer, as: T.Type, magnitude: (T) -> Float) -> Float {
        let size = MemoryLayout<T>.size
        var maximum: Float = 0
        for offset in stride(from: 0, to: bytes.count - size + 1, by: size) {
            let value = magnitude(bytes.loadUnaligned(fromByteOffset: offset, as: T.self))
            if value.isFinite { maximum = max(maximum, value) }
        }
        return min(maximum, 1)
    }
}
