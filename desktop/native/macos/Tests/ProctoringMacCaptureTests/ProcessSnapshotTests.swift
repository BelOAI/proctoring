import Foundation
import XCTest
@testable import ProctoringMacCapture

final class ProcessSnapshotTests: XCTestCase {
    func testSnapshotUsesBasenamesAndAlwaysReportsPartialCoverage() throws {
        var result: UnsafeMutablePointer<CChar>?
        var error: UnsafeMutablePointer<CChar>?
        XCTAssertEqual(proctoring_macos_process_snapshot(&result, &error), 0)
        defer {
            proctoring_macos_capture_free_string(result)
            proctoring_macos_capture_free_string(error)
        }
        XCTAssertNil(error)
        let data = try XCTUnwrap(result).withMemoryRebound(to: UInt8.self, capacity: 1) {
            Data(bytes: $0, count: strlen(result!))
        }
        let payload = try XCTUnwrap(
            JSONSerialization.jsonObject(with: data) as? [String: Any]
        )
        XCTAssertEqual(payload["partial"] as? Bool, true)
        let names = try XCTUnwrap(payload["names"] as? [String])
        XCTAssertLessThanOrEqual(names.count, 512)
        XCTAssertTrue(names.allSatisfy { !$0.isEmpty && !$0.contains("/") })
    }
}
