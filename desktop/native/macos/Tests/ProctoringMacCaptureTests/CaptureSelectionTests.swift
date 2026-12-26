import XCTest
@testable import ProctoringMacCapture

final class CaptureSelectionTests: XCTestCase {
    func testDisplayRequiredAcrossApprovedInventories() throws {
        for inputs in [[], ["camera:a"], ["microphone:b"], ["camera:a", "microphone:b"]] {
            XCTAssertThrowsError(try CaptureSelection(sourceIDs: inputs))
            let selection = try CaptureSelection(sourceIDs: ["display:1"] + inputs)
            XCTAssertEqual(selection.cameraUniqueIDs, inputs.contains("camera:a") ? ["a"] : [])
            XCTAssertEqual(selection.microphoneUniqueIDs, inputs.contains("microphone:b") ? ["b"] : [])
        }
        XCTAssertThrowsError(try CaptureSelection(sourceIDs: ["display:1", "camera:"]))
    }
}
