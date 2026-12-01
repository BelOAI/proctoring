import Foundation
import XCTest
@testable import ProctoringMacCapture

final class LiveMicrophoneQueueTests: XCTestCase {
    func testQueueRequiresExplicitEnableAndClearsOnDisable() {
        let queue = LiveMicrophoneQueue()
        let chunk = makeChunk(timestamp: 10)
        queue.enqueue(chunk)
        XCTAssertNil(queue.next())

        queue.setEnabled(true)
        queue.enqueue(chunk)
        XCTAssertEqual(queue.next()?.timestampNanoseconds, 10)
        queue.enqueue(makeChunk(timestamp: 20))
        queue.setEnabled(false)
        XCTAssertNil(queue.next())
    }

    func testQueueIsBoundedAndReportsDroppedChunks() {
        let queue = LiveMicrophoneQueue()
        queue.setEnabled(true)
        for timestamp in 0..<30 {
            queue.enqueue(makeChunk(timestamp: UInt64(timestamp)))
        }

        var received: [LiveMicrophoneChunk] = []
        while let chunk = queue.next() { received.append(chunk) }
        XCTAssertEqual(received.count, 25)
        XCTAssertEqual(received.first?.timestampNanoseconds, 5)
        XCTAssertEqual(received.last?.timestampNanoseconds, 29)
        XCTAssertEqual(received.reduce(UInt64(0)) { $0 + $1.droppedBefore }, 5)
    }

    func testSystemAudioQueueIsIndependentAndOptIn() {
        let queue = LiveMicrophoneQueue(expectedSource: .systemAudio)
        XCTAssertNil(queue.next())
        queue.setEnabled(true)
        queue.enqueue(makeChunk(timestamp: 30))
        XCTAssertEqual(queue.next()?.timestampNanoseconds, 30)
        queue.setEnabled(false)
        XCTAssertNil(queue.next())
    }

    private func makeChunk(timestamp: UInt64) -> LiveMicrophoneChunk {
        LiveMicrophoneChunk(
            timestampNanoseconds: timestamp,
            sampleRate: 48_000,
            channels: 1,
            bitsPerSample: 16,
            isFloat: false,
            blockAlign: 2,
            droppedBefore: 0,
            samples: Data(repeating: 0, count: 960)
        )
    }
}
