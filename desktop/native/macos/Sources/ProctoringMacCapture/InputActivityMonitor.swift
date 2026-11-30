import CoreGraphics
import CoreMedia
import Foundation

/// Counts coarse input event types without retaining event objects or reading
/// key codes, pointer locations, applications, or window metadata.
final class InputActivityMonitor: @unchecked Sendable {
    private static let windowNanoseconds: UInt64 = 5_000_000_000
    private let originNanoseconds: UInt64
    private let output: (String) -> Void
    private let lock = NSLock()
    private let ready = DispatchSemaphore(value: 0)
    private let finished = DispatchSemaphore(value: 0)
    private var thread: Thread?
    private var runLoop: CFRunLoop?
    private var tap: CFMachPort?
    private var counts = Counts()
    private var stopped = false
    private var state: String = "starting"
    private var reason: String?
    private var windowStartedAt: UInt64

    struct Counts {
        var keyPresses: UInt32 = 0
        var pointerMoves: UInt32 = 0
        var pointerClicks: UInt32 = 0
        var scrollEvents: UInt32 = 0
    }

    init(originNanoseconds: UInt64, output: @escaping (String) -> Void) {
        self.originNanoseconds = originNanoseconds
        self.windowStartedAt = Self.hostTimeNanoseconds()
        self.output = output
    }

    func start() {
        let worker = Thread { [self] in run() }
        worker.name = "by.beloai.proctoring.input-activity"
        worker.qualityOfService = .utility
        thread = worker
        worker.start()
        // Readiness only waits for permission preflight and tap installation;
        // no user-facing permission prompt is ever issued.
        ready.wait()
    }

    func stop() {
        lock.lock()
        stopped = true
        let loop = runLoop
        lock.unlock()
        if let loop { CFRunLoopStop(loop) }
        thread?.cancel()
        finished.wait()
        thread = nil
    }

    private func run() {
        defer { finished.signal() }
        let loop = CFRunLoopGetCurrent()
        lock.lock()
        runLoop = loop
        lock.unlock()

        guard CGPreflightListenEventAccess() else {
            setUnavailable("input_monitoring_permission_unavailable")
            ready.signal()
            runUnavailableLoop()
            return
        }

        let mask = Self.eventMask
        guard let eventTap = CGEvent.tapCreate(
            tap: .cgSessionEventTap,
            place: .headInsertEventTap,
            options: .listenOnly,
            eventsOfInterest: mask,
            callback: Self.eventCallback,
            userInfo: Unmanaged.passUnretained(self).toOpaque()
        ) else {
            setUnavailable("input_monitoring_hook_unavailable")
            ready.signal()
            runUnavailableLoop()
            return
        }

        tap = eventTap
        let source = CFMachPortCreateRunLoopSource(kCFAllocatorDefault, eventTap, 0)
        CFRunLoopAddSource(loop, source, .commonModes)
        CGEvent.tapEnable(tap: eventTap, enable: true)
        lock.lock()
        state = "available"
        reason = nil
        lock.unlock()
        ready.signal()
        runLoopUntilStopped()
        emitWindow(endedAt: Self.hostTimeNanoseconds())
        CFMachPortInvalidate(eventTap)
    }

    private func runUnavailableLoop() {
        while true {
            lock.lock()
            let shouldStop = stopped
            lock.unlock()
            if shouldStop { break }
            Thread.sleep(forTimeInterval: 0.25)
            let now = Self.hostTimeNanoseconds()
            lock.lock()
            let due = now.saturatingSubtract(windowStartedAt) >= Self.windowNanoseconds
            lock.unlock()
            if due { emitWindow(endedAt: now) }
        }
        emitWindow(endedAt: Self.hostTimeNanoseconds())
    }

    private func runLoopUntilStopped() {
        while true {
            lock.lock()
            let shouldStop = stopped
            lock.unlock()
            if shouldStop { return }

            _ = CFRunLoopRunInMode(.defaultMode, 0.25, true)
            let now = Self.hostTimeNanoseconds()
            lock.lock()
            let due = now.saturatingSubtract(windowStartedAt) >= Self.windowNanoseconds
            lock.unlock()
            if due { emitWindow(endedAt: now) }
        }
    }

    private func setUnavailable(_ code: String) {
        lock.lock()
        state = "unavailable"
        reason = code
        lock.unlock()
    }

    private func increment(_ type: CGEventType) {
        lock.lock()
        defer { lock.unlock() }
        switch type {
        case .keyDown: counts.keyPresses = counts.keyPresses.saturatingIncrement
        case .mouseMoved, .leftMouseDragged, .rightMouseDragged, .otherMouseDragged:
            counts.pointerMoves = counts.pointerMoves.saturatingIncrement
        case .leftMouseDown, .rightMouseDown, .otherMouseDown:
            counts.pointerClicks = counts.pointerClicks.saturatingIncrement
        case .scrollWheel: counts.scrollEvents = counts.scrollEvents.saturatingIncrement
        default: break
        }
    }

    private func emitWindow(endedAt: UInt64) {
        lock.lock()
        let start = windowStartedAt
        let snapshot = counts
        let currentState = state
        let currentReason = reason
        counts = Counts()
        windowStartedAt = max(endedAt, start.saturatingAdd(1))
        lock.unlock()

        let startedAtNs = max(1, start.saturatingSubtract(originNanoseconds))
        let endedAtNs = max(
            startedAtNs.saturatingAdd(1),
            max(endedAt, start).saturatingSubtract(originNanoseconds)
        )
        guard let json = Self.windowJSON(
            startedAtNs: startedAtNs,
            endedAtNs: endedAtNs,
            state: currentState,
            counts: snapshot,
            reason: currentReason
        ) else { return }
        output(json)
    }

    static func windowJSON(
        startedAtNs: UInt64,
        endedAtNs: UInt64,
        state: String,
        counts: Counts,
        reason: String?
    ) -> String? {
        let event: [String: Any] = [
            "type": "inputActivityWindow",
            "startedAtNs": startedAtNs,
            "endedAtNs": endedAtNs,
            "state": state,
            "counts": [
                "keyPresses": counts.keyPresses,
                "pointerMoves": counts.pointerMoves,
                "pointerClicks": counts.pointerClicks,
                "scrollEvents": counts.scrollEvents,
                "droppedEvents": 0,
            ],
            "reason": reason as Any? ?? NSNull(),
        ]
        return jsonString(event)
    }

    private static let eventMask: CGEventMask = [
        CGEventType.keyDown, .mouseMoved, .leftMouseDragged, .rightMouseDragged,
        .otherMouseDragged, .leftMouseDown, .rightMouseDown, .otherMouseDown,
        .scrollWheel,
    ].reduce(CGEventMask(0)) { $0 | (CGEventMask(1) << $1.rawValue) }

    private static let eventCallback: CGEventTapCallBack = { _, type, event, context in
        guard let context else { return Unmanaged.passUnretained(event) }
        let monitor = Unmanaged<InputActivityMonitor>.fromOpaque(context).takeUnretainedValue()
        switch type {
        case .tapDisabledByTimeout, .tapDisabledByUserInput:
            monitor.disableTap()
        default:
            monitor.increment(type)
        }
        // Pass through the original event unchanged; it is never retained.
        return Unmanaged.passUnretained(event)
    }

    private func disableTap() {
        if let tap { CGEvent.tapEnable(tap: tap, enable: true) }
    }

    private static func hostTimeNanoseconds() -> UInt64 {
        let time = CMClockGetTime(CMClockGetHostTimeClock())
        guard time.isValid, time.isNumeric else { return 0 }
        let value = CMTimeConvertScale(time, timescale: 1_000_000_000, method: .default).value
        return value > 0 ? UInt64(value) : 0
    }

    private static func jsonString(_ object: Any) -> String? {
        guard let data = try? JSONSerialization.data(withJSONObject: object, options: [.sortedKeys]) else { return nil }
        return String(data: data, encoding: .utf8)
    }
}

private extension UInt64 {
    func saturatingSubtract(_ value: UInt64) -> UInt64 { self >= value ? self - value : 0 }
    func saturatingAdd(_ value: UInt64) -> UInt64 { addingReportingOverflow(value).overflow ? .max : self + value }
}

private extension UInt32 {
    var saturatingIncrement: UInt32 { self == .max ? .max : self + 1 }
}
