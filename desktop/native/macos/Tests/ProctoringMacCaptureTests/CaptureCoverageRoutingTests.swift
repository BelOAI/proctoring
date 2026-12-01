import XCTest
@testable import ProctoringMacCapture

final class CaptureCoverageRoutingTests: XCTestCase {
    func testAVCaptureInterruptionTargetsConfiguredRecorderSources() {
        XCTAssertEqual(
            captureSourceIDsForAVDevices(cameraID: "camera-123", microphoneID: "mic-456"),
            ["camera:camera-123", "microphone:mic-456"]
        )
        XCTAssertEqual(captureSourceIDsForAVDevices(cameraID: nil, microphoneID: nil), [])
    }

    func testDisplayStreamInterruptionIncludesAttachedSystemAudioSource() {
        XCTAssertEqual(
            captureSourceIDsForDisplayStream(displayID: 7, capturesSystemAudio: true),
            ["display:7", "systemAudio:7"]
        )
        XCTAssertEqual(captureSourceIDsForDisplayStream(displayID: 8, capturesSystemAudio: false), ["display:8"])
    }
}
