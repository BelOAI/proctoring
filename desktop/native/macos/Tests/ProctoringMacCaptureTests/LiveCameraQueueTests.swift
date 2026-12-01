import Foundation
import XCTest
@testable import ProctoringMacCapture

final class LiveCameraQueueTests: XCTestCase {
    func testCameraQueueRequiresOptInAndSelectedSource() {
        let queue = LiveCameraFrameQueue()
        queue.selectCamera(sourceID: "camera:chosen")
        queue.enqueue(makeFrame(sourceID: "camera:chosen", timestamp: 1))
        XCTAssertNil(queue.next())

        queue.setEnabled(true)
        queue.enqueue(makeFrame(sourceID: "camera:other", timestamp: 2))
        XCTAssertNil(queue.next())
        queue.enqueue(makeFrame(sourceID: "camera:chosen", timestamp: 3))
        XCTAssertEqual(queue.next()?.timestampNanoseconds, 3)

        queue.enqueue(makeFrame(sourceID: "camera:chosen", timestamp: 4))
        queue.setEnabled(false)
        XCTAssertNil(queue.next())
    }

    func testCameraQueueIsBoundedAndCarriesDroppedFramesForward() {
        let queue = LiveCameraFrameQueue()
        queue.selectCamera(sourceID: "camera:chosen")
        queue.setEnabled(true)
        for timestamp in 0..<6 {
            queue.enqueue(makeFrame(sourceID: "camera:chosen", timestamp: UInt64(timestamp)))
        }
        let first = queue.next()
        let second = queue.next()
        XCTAssertEqual(first?.timestampNanoseconds, 4)
        XCTAssertEqual(second?.timestampNanoseconds, 5)
        XCTAssertEqual(first?.droppedBefore, 4)
        XCTAssertEqual(second?.droppedBefore, 0)
    }

    private func makeFrame(sourceID: String, timestamp: UInt64) -> LiveVideoFrame {
        LiveVideoFrame(sourceID: sourceID, timestampNanoseconds: timestamp,
            width: 2, height: 2, bytesPerRow: 8, droppedBefore: 0,
            pixels: Data(repeating: 0, count: 16))
    }
}
