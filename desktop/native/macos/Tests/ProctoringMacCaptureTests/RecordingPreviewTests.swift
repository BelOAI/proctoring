import AudioToolbox
import CoreMedia
import CoreVideo
import XCTest
@testable import ProctoringMacCapture

final class RecordingPreviewTests: XCTestCase {
    func testPreviewUsesPixelsFromTheRequestedSource() throws {
        let preview = RecordingPreview()
        let display = try sample(source: .display, id: "display:chosen", bgra: [91, 34, 13, 255])
        let camera = try sample(source: .camera, id: "camera:device", bgra: [2, 6, 19, 255])

        XCTAssertNil(preview.request("display:chosen"))
        preview.offer(camera)
        XCTAssertNil(preview.request("display:chosen"))
        preview.offer(display)
        guard case .video(let thumbnail) = preview.request("display:chosen") else { return XCTFail("Missing display frame") }
        XCTAssertEqual(thumbnail.width, 2)
        XCTAssertEqual(thumbnail.height, 1)
        XCTAssertEqual(Array(thumbnail.rgb), [13, 34, 91, 13, 34, 91])

        XCTAssertNil(preview.request("camera:device"))
        preview.offer(camera)
        guard case .video(let cameraFrame) = preview.request("camera:device") else { return XCTFail("Missing camera frame") }
        XCTAssertEqual(Array(cameraFrame.rgb), [19, 6, 2, 19, 6, 2])
        guard case .video(let displayFrame) = preview.request("display:chosen") else { return XCTFail("Display lease was lost") }
        XCTAssertEqual(Array(displayFrame.rgb), [13, 34, 91, 13, 34, 91])
    }

    func testMicrophoneMetersReadIndependentPCM() throws {
        let preview = RecordingPreview()
        XCTAssertNil(preview.request("microphone:internal"))
        XCTAssertNil(preview.request("microphone:external"))
        preview.offer(try audioSample(id: "microphone:internal", pcm: [0, -8192, 2048]))
        preview.offer(try audioSample(id: "microphone:external", pcm: [0, 24576, -4096]))

        guard case .audio(let internalLevel) = preview.request("microphone:internal"),
              case .audio(let externalLevel) = preview.request("microphone:external") else {
            return XCTFail("Each microphone should have a level")
        }
        XCTAssertEqual(internalLevel, 0.25)
        XCTAssertEqual(externalLevel, 0.75)
    }

    private func audioSample(id: String, pcm: [Int16]) throws -> CaptureSample {
        var format = AudioStreamBasicDescription(
            mSampleRate: 48_000, mFormatID: kAudioFormatLinearPCM,
            mFormatFlags: kAudioFormatFlagIsSignedInteger | kAudioFormatFlagIsPacked,
            mBytesPerPacket: 2, mFramesPerPacket: 1, mBytesPerFrame: 2,
            mChannelsPerFrame: 1, mBitsPerChannel: 16, mReserved: 0
        )
        var description: CMAudioFormatDescription?
        XCTAssertEqual(CMAudioFormatDescriptionCreate(
            allocator: kCFAllocatorDefault, asbd: &format, layoutSize: 0, layout: nil,
            magicCookieSize: 0, magicCookie: nil, extensions: nil, formatDescriptionOut: &description
        ), noErr)
        let byteCount = pcm.count * MemoryLayout<Int16>.size
        var storage: CMBlockBuffer?
        XCTAssertEqual(CMBlockBufferCreateWithMemoryBlock(
            allocator: kCFAllocatorDefault, memoryBlock: nil, blockLength: byteCount,
            blockAllocator: kCFAllocatorDefault, customBlockSource: nil, offsetToData: 0,
            dataLength: byteCount, flags: kCMBlockBufferAssureMemoryNowFlag, blockBufferOut: &storage
        ), noErr)
        let block = try XCTUnwrap(storage)
        let bytes = pcm.map { Int16(littleEndian: $0) }
        bytes.withUnsafeBytes { content in
            XCTAssertEqual(CMBlockBufferReplaceDataBytes(
                with: content.baseAddress!, blockBuffer: block, offsetIntoDestination: 0, dataLength: byteCount
            ), noErr)
        }

        var buffer: CMSampleBuffer?
        XCTAssertEqual(CMAudioSampleBufferCreateReadyWithPacketDescriptions(
            allocator: kCFAllocatorDefault, dataBuffer: block, formatDescription: try XCTUnwrap(description),
            sampleCount: pcm.count, presentationTimeStamp: .zero, packetDescriptions: nil, sampleBufferOut: &buffer
        ), noErr)
        return CaptureSample(source: .microphone, sourceID: id, timestampNanoseconds: 1, width: 0,
            height: 0, bytesPerRow: 0, formatDescription: "PCM", nativeSampleBuffer: try XCTUnwrap(buffer),
            payloadByteCount: byteCount)
    }

    private func sample(source: CaptureSource, id: String, bgra: [UInt8]) throws -> CaptureSample {
        var buffer: CVPixelBuffer?
        XCTAssertEqual(CVPixelBufferCreate(kCFAllocatorDefault, 2, 1, kCVPixelFormatType_32BGRA, nil, &buffer), kCVReturnSuccess)
        let pixelBuffer = try XCTUnwrap(buffer)
        XCTAssertEqual(CVPixelBufferLockBaseAddress(pixelBuffer, []), kCVReturnSuccess)
        let pixels = try XCTUnwrap(CVPixelBufferGetBaseAddress(pixelBuffer)).assumingMemoryBound(to: UInt8.self)
        for index in 0..<8 { pixels[index] = bgra[index % 4] }
        CVPixelBufferUnlockBaseAddress(pixelBuffer, [])

        var format: CMVideoFormatDescription?
        XCTAssertEqual(CMVideoFormatDescriptionCreateForImageBuffer(
            allocator: kCFAllocatorDefault, imageBuffer: pixelBuffer, formatDescriptionOut: &format
        ), noErr)
        var timing = CMSampleTimingInfo(duration: .invalid, presentationTimeStamp: .zero, decodeTimeStamp: .invalid)
        var sampleBuffer: CMSampleBuffer?
        XCTAssertEqual(CMSampleBufferCreateReadyWithImageBuffer(allocator: kCFAllocatorDefault,
            imageBuffer: pixelBuffer, formatDescription: try XCTUnwrap(format), sampleTiming: &timing,
            sampleBufferOut: &sampleBuffer), noErr)
        return CaptureSample(source: source, sourceID: id, timestampNanoseconds: 1, width: 2, height: 1,
            bytesPerRow: 8, formatDescription: "BGRA", nativeSampleBuffer: try XCTUnwrap(sampleBuffer), payloadByteCount: 8)
    }
}
