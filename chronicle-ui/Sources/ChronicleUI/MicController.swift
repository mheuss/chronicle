import Foundation
import os

/// The daemon calls the microphone controller makes, so tests can use a fake.
@MainActor
protocol MicDaemonClient: AnyObject {
    var onStatusReply: (@MainActor (MicState?) -> Void)? { get set }
    func setMicEnabled(_ enabled: Bool) async throws -> SetMicEnabledResponse
    func requestStatus() async throws -> StatusResponse
}

extension DaemonConnection: MicDaemonClient {}

/// Runs every microphone operation one at a time: user toggles, consent
/// requests and re-checks (design §2.3, §2.4).
@MainActor @Observable
final class MicController {
    private static let logger = Logger(subsystem: "dev.heuss.chronicle", category: "ui")

    let permission: MicrophonePermission
    private(set) var mark: MicOperationMark = .none
    private(set) var isBusy = false
    /// Counts every on or off that goes through `send`, from any caller. An
    /// off that `flushPendingOff` sends was counted already.
    private(set) var sendCount = 0

    @ObservationIgnored private let daemon: MicDaemonClient
    @ObservationIgnored private let inputDevice: @MainActor () -> InputDeviceCheck
    @ObservationIgnored private let pollInterval: Duration
    @ObservationIgnored private let pollLimit: Int
    @ObservationIgnored private var generation = 0
    @ObservationIgnored private var tail: Task<Void, Never>?
    @ObservationIgnored private var recheckQueued = false
    @ObservationIgnored private var markedMicState: MicState?
    @ObservationIgnored private var markedPermission: HelperPermission?
    @ObservationIgnored private var callOutstanding = false
    @ObservationIgnored private var pendingOff = false
    @ObservationIgnored private var lastToggleWasOff = false

    init(daemon: MicDaemonClient,
         permission: MicrophonePermission = MicrophonePermission(),
         inputDevice: @escaping @MainActor () -> InputDeviceCheck = { InputDeviceCheck.read() },
         pollInterval: Duration = .seconds(1),
         pollLimit: Int = 5) {
        self.daemon = daemon
        self.permission = permission
        self.inputDevice = inputDevice
        self.pollInterval = pollInterval
        self.pollLimit = pollLimit
        daemon.onStatusReply = { [weak self] micState in self?.statusReplied(micState) }
    }

    /// The user flipped the toggle. Returns whether the daemon confirmed it.
    /// Read this rather than `mark`, which a Status reply can clear.
    /// `keepingSavedMic` stops an on when the daemon has the mic saved on and
    /// found no device. Sending it would clear the saved setting.
    @discardableResult
    func setEnabled(_ on: Bool, keepingSavedMic: Bool = false) async -> Bool {
        generation += 1
        let confirmed = Slot<Bool>()
        await enqueue { confirmed.result = .value(await self.runToggle(on, keepingSavedMic: keepingSavedMic)) }
        guard case .value(true) = confirmed.result else { return false }
        return true
    }

    /// Settings opened or the app became active. Triggers that arrive while
    /// one re-check is still waiting merge into it.
    func recheck() async {
        guard !recheckQueued else { return }
        recheckQueued = true
        let triggeredAt = generation
        await enqueue {
            self.recheckQueued = false
            await self.runRecheck(triggeredAt: triggeredAt)
        }
    }

    /// Returns once no operation is running or queued. Operations must not
    /// call this, or they wait on themselves.
    func waitUntilIdle() async {
        while let current = tail {
            await current.value
            if tail == current { return }
        }
    }

    /// Operations must not call this, or they wait on themselves.
    private func enqueue(_ operation: @escaping @MainActor () async -> Void) async {
        let previous = tail
        let task = Task { @MainActor in
            await previous?.value
            self.isBusy = true
            await operation()
            self.isBusy = false
        }
        tail = task
        await task.value
    }

    private func runToggle(_ on: Bool, keepingSavedMic: Bool) async -> Bool {
        mark = .none
        lastToggleWasOff = !on
        if on {
            await permission.refresh()
            if permission.status == .notDetermined {
                if inputDevice() == .absent {
                    setMark(.noDevice, micState: nil)
                    return false
                }
                let granted = await permission.request()
                await permission.refresh()
                // After Don't Allow the intent stays off (design §2.3 step 1).
                guard granted else { return false }
                guard permission.status == .authorized else {
                    setMark(.rejected, micState: await readMicState())
                    return false
                }
            }
            guard permission.status == .authorized else { return false }
            if keepingSavedMic, await readMicState() == .noDevice { return false }
        }
        let (outcome, seen) = await send(on)
        // The Status read after the reply can already say what replaces the message.
        if let outcome, outcome != .noDevice || !Self.replacesNoDevice(seen) {
            setMark(outcome, micState: seen)
        }
        return outcome == nil
    }

    private func runRecheck(triggeredAt: Int) async {
        await permission.refresh()
        let micState = await readMicState()
        clearStaleMark(micState: micState)
        // A user toggle after the trigger wins over this re-check.
        guard generation == triggeredAt else { return }
        // Only a permission event turns the mic off. An unavailable read is
        // not one (design Architectural Decision 11). A re-check never turns
        // the mic on (Architectural Decision 10).
        // The saved intent can be on while the mic is off, during a pause,
        // so a revoke clears it whatever the mic state is.
        // Its send sets no mark: the user did not ask for this change.
        if permission.status?.clearsSavedMic == true {
            _ = await send(false)
        }
    }

    /// `micState` is the state this operation itself last read, not the
    /// connection's cached status, which the heartbeat can update after it.
    private func setMark(_ outcome: MicOperationMark, micState: MicState?) {
        mark = outcome
        markedMicState = micState
        markedPermission = permission.status
    }

    /// The mark describes the last toggle. It goes stale once the mic state
    /// or the permission read differs from when it was set. A failed read of
    /// either kind is no news, so it keeps the mark (design §2.3 step 7).
    /// A rejected mark set without a state read takes the first answered read
    /// as its baseline. An unconfirmed mark is cleared by that read instead.
    /// An unconfirmed off keeps its mark while it is kept or any daemon call
    /// is out.
    /// None of this applies to `noDevice`, which has its own rule.
    private func clearStaleMark(micState: MicState?) {
        guard mark != .none else { return }
        if mark == .noDevice { return clearNoDeviceMark(micState: micState) }
        if mark == .unconfirmed, lastToggleWasOff, pendingOff || callOutstanding { return }
        if mark == .rejected, markedMicState == nil, micState != nil {
            markedMicState = micState
        }
        let stateMoved = micState != nil && micState != markedMicState
        let permissionMoved = markedPermission != nil && permission.status != .unavailable
            && permission.status != markedPermission
        if stateMoved || permissionMoved { mark = .none }
    }

    /// `noDevice` describes the hardware. Until the next toggle, only a present
    /// device or a mic state that replaces the message clears it.
    private func clearNoDeviceMark(micState: MicState?) {
        if Self.replacesNoDevice(micState) || inputDevice() == .present { mark = .none }
    }

    private static func replacesNoDevice(_ micState: MicState?) -> Bool {
        micState == .on || micState == .noDevice
    }

    /// Returns the mark the outcome earns, or `nil` when it earns none, and
    /// the mic state this send last read.
    private func send(_ on: Bool) async -> (MicOperationMark?, MicState?) {
        sendCount += 1
        var outcome: MicOperationMark?
        switch await bounded(pollInterval * pollLimit, { try await self.setMic(on) }) {
        case .value(let reply):
            if reply.pending == true {
                let (matched, seen) = await poll(until: on ? .on : .off)
                return (matched ? nil : .unconfirmed, seen)
            }
            if !reply.ok { outcome = on && reply.state == .noDevice ? .noDevice : .rejected }
        case .failed(let error):
            Self.logger.error("set_mic_enabled failed: \(error.localizedDescription, privacy: .public)")
            outcome = !on && Self.isConnectionLoss(error) ? .unconfirmed : .rejected
        case .timedOut:
            outcome = .unconfirmed
        case .refused:
            // An off must not be lost to a stalled call. It goes out when that
            // call finishes, or after a reconnect if the connection is lost.
            // An on is never replayed.
            if !on { pendingOff = true }
            outcome = .unconfirmed
        }
        return (outcome, await readMicState())
    }

    /// An on that reaches the daemon replaces a kept off. An off that the
    /// connection loses is kept, even after the caller stopped waiting.
    private func setMic(_ on: Bool) async throws -> SetMicEnabledResponse {
        let keptOff = pendingOff
        if on { pendingOff = false }
        do {
            return try await daemon.setMicEnabled(on)
        } catch {
            if on {
                if keptOff, Self.neverReachedDaemon(error) { pendingOff = true }
            } else if Self.isConnectionLoss(error) {
                pendingOff = true
            }
            throw error
        }
    }

    private static func neverReachedDaemon(_ error: any Error) -> Bool {
        switch error as? IPCError {
        case .notConnected, .writeFailed: true
        default: false
        }
    }

    private static func isConnectionLoss(_ error: any Error) -> Bool {
        (error as? IPCError)?.isConnectionLoss ?? false
    }

    private func statusReplied(_ micState: MicState?) {
        // The off that was unconfirmed has now happened.
        if micState == .off, mark == .unconfirmed, lastToggleWasOff, !pendingOff, !callOutstanding {
            mark = .none
        }
        if mark == .noDevice { clearNoDeviceMark(micState: micState) }
        flushPendingOff()
    }

    /// Sends a kept off once no call is outstanding, outside the operation
    /// queue, so it never holds `isBusy`. A starting daemon refuses it, so a
    /// refused off stays kept for the next Status reply.
    private func flushPendingOff() {
        guard pendingOff, !callOutstanding else { return }
        pendingOff = false
        callOutstanding = true
        Task { @MainActor in
            var accepted = false
            do {
                let reply = try await self.daemon.setMicEnabled(false)
                accepted = reply.ok || reply.pending == true
                if !accepted { Self.logger.error("the daemon refused a mic off resend") }
            } catch {
                Self.logger.error("mic off resend failed: \(error.localizedDescription, privacy: .public)")
            }
            self.callOutstanding = false
            if accepted { self.flushPendingOff() } else { self.pendingOff = true }
        }
    }

    private func readMicState(within limit: Duration? = nil) async -> MicState? {
        let read = await bounded(limit ?? pollInterval * pollLimit, { try await self.daemon.requestStatus() })
        guard case .value(let status) = read else {
            return nil
        }
        return status.data.audio?.micState
    }

    /// Poll until the mic state matches, for at most `pollLimit + 1` intervals
    /// of wall time, counting the time spent waiting for each status reply.
    /// Returns whether it matched, and the last state read.
    private func poll(until want: MicState) async -> (Bool, MicState?) {
        let clock = ContinuousClock()
        let deadline = clock.now.advanced(by: pollInterval * pollLimit)
        var seen: MicState?
        while true {
            let left = clock.now.duration(to: deadline)
            if let state = await readMicState(within: max(left, pollInterval)) {
                seen = state
                if state == want { return (true, seen) }
            }
            guard clock.now < deadline else { return (false, seen) }
            try? await Task.sleep(for: min(pollInterval, clock.now.duration(to: deadline)))
        }
    }

    private enum Bounded<T> {
        case value(T), failed(any Error), timedOut, refused
    }

    @MainActor private final class Slot<T> {
        var result: Bounded<T>?
    }

    /// Waits at most `limit` for a daemon call, without racing a continuation.
    /// The call runs in its own task and writes its own slot, which only this
    /// wait reads, so a reply after the limit is dropped. While an earlier call
    /// is still out, this one is refused without sending, so a stalled daemon
    /// holds at most one task.
    private func bounded<T>(_ limit: Duration,
                            _ call: @escaping @MainActor () async throws -> T) async -> Bounded<T> {
        guard !callOutstanding else { return .refused }
        callOutstanding = true
        let slot = Slot<T>()
        Task { @MainActor in
            var lost = false
            do {
                slot.result = .value(try await call())
            } catch {
                lost = Self.isConnectionLoss(error)
                slot.result = .failed(error)
            }
            self.callOutstanding = false
            // With the connection gone, a kept off waits for a Status reply.
            if !lost { self.flushPendingOff() }
        }
        let clock = ContinuousClock()
        let deadline = clock.now.advanced(by: limit)
        let tick = Duration.milliseconds(10)
        while true {
            if let result = slot.result { return result }
            let left = clock.now.duration(to: deadline)
            guard left > .zero else { return .timedOut }
            try? await Task.sleep(for: min(tick, left))
        }
    }
}
