import Foundation
import XCTest
@testable import ProctoringMacCapture

final class InputActivityMonitorTests: XCTestCase {
    func testWindowContainsOnlyAggregateCountsAndAvailability() throws {
        let counts = InputActivityMonitor.Counts(
            keyPresses: 2,
            pointerMoves: 3,
            pointerClicks: 1,
            scrollEvents: 4
        )
        let json = try XCTUnwrap(InputActivityMonitor.windowJSON(
            startedAtNs: 5_000_000_000,
            endedAtNs: 10_000_000_000,
            state: "available",
            counts: counts,
            reason: nil
        ))
        let object = try XCTUnwrap(JSONSerialization.jsonObject(with: Data(json.utf8)) as? [String: Any])
        XCTAssertEqual(Set(object.keys), Set(["type", "startedAtNs", "endedAtNs", "state", "counts", "reason"]))
        XCTAssertEqual(object["type"] as? String, "inputActivityWindow")
        XCTAssertEqual(object["state"] as? String, "available")
        let serializedCounts = try XCTUnwrap(object["counts"] as? [String: Int])
        XCTAssertEqual(serializedCounts, [
            "keyPresses": 2,
            "pointerMoves": 3,
            "pointerClicks": 1,
            "scrollEvents": 4,
            "droppedEvents": 0,
        ])
        XCTAssertFalse(json.contains("keyCode"))
        XCTAssertFalse(json.contains("location"))
        XCTAssertFalse(json.contains("windowTitle"))
        XCTAssertFalse(json.contains("application"))
    }

    func testUnavailableWindowIsExplicitAndHasNoCounts() throws {
        let json = try XCTUnwrap(InputActivityMonitor.windowJSON(
            startedAtNs: 1,
            endedAtNs: 5_000_000_001,
            state: "unavailable",
            counts: .init(),
            reason: "input_monitoring_permission_unavailable"
        ))
        let object = try XCTUnwrap(JSONSerialization.jsonObject(with: Data(json.utf8)) as? [String: Any])
        XCTAssertEqual(object["state"] as? String, "unavailable")
        XCTAssertEqual(object["reason"] as? String, "input_monitoring_permission_unavailable")
        let counts = try XCTUnwrap(object["counts"] as? [String: Int])
        XCTAssertTrue(counts.values.allSatisfy { $0 == 0 })
    }
}
