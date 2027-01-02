import Foundation
import Observation

/// The daemon calls onboarding makes, so tests can use a fake.
@MainActor
protocol OnboardingDaemon: AnyObject {
    var isConnected: Bool { get }
    func requestStatus() async throws -> StatusResponse
    /// Try to connect now, unless connected or an attempt is running.
    func nudgeReconnect()
    /// The retention setting from the current Status. Nil with no current
    /// Status, or when it carries no storage block or no retention.
    var currentRetention: Retention? { get }
}

extension DaemonConnection: OnboardingDaemon {
    /// A connection whose replies are overdue counts as down, as it does for
    /// `currentStatus`.
    var isConnected: Bool { state == .connected && !replyOverdue }

    /// Acts only in `.disconnected`: in backoff, before the first `connect()`,
    /// or after `disconnect()`. A nudge during an attempt would cancel its
    /// handshake, which can't be interrupted, and throw that attempt away.
    func nudgeReconnect() {
        if state == .disconnected { reconnectNow() }
    }

    var currentRetention: Retention? { currentStatus?.data.storage?.retention }
}

/// The onboarding window's state (CHR-94 design §3). stop() keeps Skip, a
/// Turn on outcome and the focused step, so they survive a close and reopen.
@MainActor @Observable
final class OnboardingModel {
    private(set) var screenRecordingRead: HelperPermission?
    private var lastStatus: StatusResponse?
    /// Hidden while the connection is down or overdue, even when a request
    /// is still stalled.
    var status: StatusResponse? { daemon.isConnected ? lastStatus : nil }
    /// Read live, so a page that shows it follows a new Status.
    var retention: Retention? { daemon.currentRetention }
    private(set) var micSkipped = false
    /// The mic controller's send count when Turn on microphone succeeded.
    /// A later send from anywhere makes the success out of date.
    private var micTurnOnSendCount: Int?
    private(set) var turningOn = false
    /// True once the mic work queued by this open has finished.
    @ObservationIgnored private(set) var openingRecheckDone = false
    var focus: OnboardingStep = .screenRecording
    /// Goes up once for each first present after a close, once the window is
    /// key. The view moves keyboard focus to `focus` on each change.
    private(set) var focusRequest = 0

    func requestFocus() { focusRequest += 1 }

    let mic: MicController
    @ObservationIgnored private let reader: ScreenRecordingPermission
    @ObservationIgnored private let daemon: OnboardingDaemon
    @ObservationIgnored private let backgroundEnabled: @MainActor () -> Bool
    @ObservationIgnored private let interval: Duration
    private static let disconnectedInterval: Duration = .milliseconds(50)
    @ObservationIgnored private var helperLoop: Task<Void, Never>?
    @ObservationIgnored private var statusLoop: Task<Void, Never>?
    /// The last helper loop stop() cancelled. Its read may still be running.
    @ObservationIgnored private var retiredHelperLoop: Task<Void, Never>?
    /// Kept across opens, so a reopen never queues behind a stalled request.
    @ObservationIgnored private var statusInFlight = false
    /// Bumped by stop(). A result from an older generation is dropped.
    @ObservationIgnored private var generation = 0
    @ObservationIgnored private(set) var droppedReadsForTesting = 0
    @ObservationIgnored private(set) var droppedRepliesForTesting = 0

    init(mic: MicController, reader: ScreenRecordingPermission, daemon: OnboardingDaemon,
         backgroundEnabled: @escaping @MainActor () -> Bool, interval: Duration = .seconds(1)) {
        self.mic = mic
        self.reader = reader
        self.daemon = daemon
        self.backgroundEnabled = backgroundEnabled
        self.interval = interval
    }

    var screenRecordingStep: ScreenRecordingStepState {
        .from(read: screenRecordingRead, captureRunning: status?.data.capture?.state == "running")
    }

    var micStep: MicStepState {
        .from(.init(
            screenRecordingDone: screenRecordingStep.isDone,
            permission: mic.permission.status,
            micState: status?.data.audio?.micState,
            skipped: micSkipped,
            turnOnSucceeded: micTurnOnSendCount == mic.sendCount,
            foundNoDevice: mic.mark == .noDevice,
            busy: mic.isBusy,
            turningOn: turningOn,
            connected: daemon.isConnected,
            backgroundEnabled: backgroundEnabled()))
    }

    /// Waits for a Status. Until one arrives, a saved mic with no device looks
    /// ready.
    var canTurnOnMic: Bool { status != nil && micStep.allowsTurnOn }

    /// A running microphone operation blocks Done in every row (design §3.3).
    var canFinish: Bool {
        !(mic.isBusy || turningOn)
            && OnboardingProgress.canFinish(screenRecording: screenRecordingRead, mic: micStep)
    }

    /// True once the opening's mic work is done, while `micStep` is neither
    /// `.noDaemon` nor `.working`. A step that offers Turn on also needs it
    /// enabled, or first focus lands on Skip.
    var readyToShowMicStep: Bool {
        guard openingRecheckDone else { return false }
        switch micStep {
        case .noDaemon, .working: return false
        case .ready, .noDevice: return canTurnOnMic
        case .locked, .alreadyOn, .savedNoDevice, .skipped, .noAccess, .savedOn: return true
        }
    }

    var waitsForDaemon: Bool { backgroundEnabled() }

    func nudgeReconnect() { daemon.nudgeReconnect() }

    /// `seed` is a read the caller just took, so the window opens on it.
    func start(seed: HelperPermission? = nil) {
        stop()
        screenRecordingRead = seed
        let previous = retiredHelperLoop
        helperLoop = Task { [weak self] in
            // The old loop drops the read it started before stop(). Waiting
            // for it keeps this loop from joining that read and storing it.
            await previous?.value
            while !Task.isCancelled {
                guard let self else { return }
                await self.refreshScreenRecording()
                try? await Task.sleep(for: self.interval)
            }
        }
        statusLoop = Task { [weak self] in
            while !Task.isCancelled {
                guard let self else { return }
                await self.refreshStatus()
                // The opening waits for a Status, so a new connection must
                // not wait out a full interval. Nothing is sent while down.
                let wait = self.daemon.isConnected
                    ? self.interval : min(self.interval, Self.disconnectedInterval)
                try? await Task.sleep(for: wait)
            }
        }
        openingRecheckDone = false
        let opened = generation
        Task { [weak self] in
            guard let self else { return }
            await self.mic.recheck()
            await self.mic.waitUntilIdle()
            if opened == self.generation { self.openingRecheckDone = true }
        }
    }

    /// Clears both reads, so a reopen shows nothing old. A helper read still
    /// running finishes within its 1 s timeout, and its result is dropped.
    func stop() {
        generation += 1
        openingRecheckDone = false
        screenRecordingRead = nil
        lastStatus = nil
        helperLoop?.cancel()
        statusLoop?.cancel()
        retiredHelperLoop = helperLoop ?? retiredHelperLoop
        helperLoop = nil
        statusLoop = nil
    }

    func refreshScreenRecording() async {
        let started = generation
        let read = await reader.read()
        if started == generation { screenRecordingRead = read } else { droppedReadsForTesting += 1 }
    }

    /// A disconnect or a failed request clears the last Status, so "Capture
    /// started" goes away during a daemon restart (NFR5).
    func refreshStatus() async {
        guard daemon.isConnected else {
            if lastStatus != nil { lastStatus = nil }
            return
        }
        guard !statusInFlight else { return }
        statusInFlight = true
        let started = generation
        let reply = try? await daemon.requestStatus()
        statusInFlight = false
        if started == generation { lastStatus = reply } else { droppedRepliesForTesting += 1 }
    }

    func turnOnMic() async {
        guard canTurnOnMic else { return }
        turningOn = true
        let confirmed = await mic.setEnabled(true)
        micTurnOnSendCount = confirmed ? mic.sendCount : nil
        turningOn = false
    }

    func skipMic() {
        switch micStep {
        case .ready, .noDevice, .noDaemon: micSkipped = true
        default: break
        }
    }
}
