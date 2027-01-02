import AppKit
import os

/// The daemon calls the pause shortcut makes, so tests can use a fake.
@MainActor
protocol PauseShortcutDaemon: AnyObject {
    var state: DaemonConnection.ConnectionState { get }
    var currentCapturePaused: Bool? { get }
    func pauseCaptureReply() async throws -> PauseResumeResponse
    func resumeCaptureReply() async throws -> PauseResumeResponse
    /// False when the refresh failed, so the cached status wasn't confirmed.
    func refreshCaptureStatus() async -> Bool
}

extension DaemonConnection: PauseShortcutDaemon {
    var currentCapturePaused: Bool? { currentStatus?.data.capture?.paused }
    func refreshCaptureStatus() async -> Bool { (try? await requestStatus()) != nil }
}

enum PauseShortcutError: Equatable {
    case needsTwoModifiers, reservedBySystem
    case registrationFailed(OSStatus)

    init?(_ rule: RuleResult) {
        switch rule {
        case .ok: return nil
        case .needsTwoModifiers: self = .needsTwoModifiers
        case .reservedBySystem: self = .reservedBySystem
        }
    }
}

/// The pause shortcut: the saved combo, its registration, and what a press
/// does (design §2.2).
@MainActor @Observable
final class PauseShortcut {
    private static let logger = Logger(subsystem: "dev.heuss.chronicle", category: "ui")

    private(set) var inFlight = false
    private(set) var combo: PauseShortcutCombo?
    private(set) var error: PauseShortcutError?
    private(set) var isRecording = false

    @ObservationIgnored private let daemon: PauseShortcutDaemon
    @ObservationIgnored private let registrar: HotKeyRegistering
    @ObservationIgnored private let defaults: UserDefaults
    @ObservationIgnored private let symbolic: @MainActor () -> [SymbolicHotKey]
    @ObservationIgnored private let beep: @MainActor () -> Void
    @ObservationIgnored private let pendingWait: Duration
    @ObservationIgnored private let pendingPoll: Duration
    /// The paused state a pending request asked for, once the wait gave up on it.
    @ObservationIgnored private var pendingTarget: Bool?
    /// The task of the last press that reached the daemon. Tests await it.
    @ObservationIgnored private(set) var lastPress: Task<Void, Never>?

    init(daemon: PauseShortcutDaemon, registrar: HotKeyRegistering, defaults: UserDefaults,
         symbolic: @escaping @MainActor () -> [SymbolicHotKey], beep: @escaping @MainActor () -> Void,
         pendingWait: Duration = .seconds(6), pendingPoll: Duration = .milliseconds(250)) {
        self.daemon = daemon
        self.registrar = registrar
        self.defaults = defaults
        self.symbolic = symbolic
        self.beep = beep
        self.pendingWait = pendingWait
        self.pendingPoll = pendingPoll
        registrar.onPress = { [weak self] in self?.pressed() }
    }

    func pressed() {
        if let target = pendingTarget, daemon.currentCapturePaused == target { pendingTarget = nil }
        if let target = pendingTarget, !inFlight, daemon.state == .connected {
            // The pending request may have landed since, so cached status can't decide.
            pendingTarget = nil
            inFlight = true
            lastPress = Task {
                defer { inFlight = false }
                guard await daemon.refreshCaptureStatus() else {
                    pendingTarget = target
                    beep()
                    return
                }
                await act(on: PauseShortcutDecision.decide(
                    state: daemon.state, paused: daemon.currentCapturePaused, inFlight: false))
            }
            return
        }
        switch PauseShortcutDecision.decide(
            state: daemon.state, paused: daemon.currentCapturePaused, inFlight: inFlight) {
        case .beep, .ignore: beep()
        case .pause: send(pause: true)
        case .resume: send(pause: false)
        }
    }

    /// Loads the saved combo and registers it if it still passes the rules.
    /// Does nothing while recording, so the old hot key stays off.
    func launch() {
        guard !isRecording else { return }
        combo = PauseShortcutCombo.load(from: defaults)
        registerSaved()
    }

    func beginRecording() {
        guard !isRecording else { return }
        isRecording = true
        error = nil
        registrar.unregister()
    }

    func finishRecording(_ candidate: PauseShortcutCombo) {
        guard isRecording else { return }
        isRecording = false
        if let refusal = PauseShortcutError(ShortcutRules.check(candidate, symbolic: symbolic())) {
            registerSaved()
            // An error about the saved shortcut matters more: it means the shortcut is off.
            if error == nil { error = refusal }
            return
        }
        candidate.save(to: defaults)
        combo = candidate
        register(candidate)
    }

    /// A key with no ⌃, ⌥ or ⌘. Recording goes on.
    func showBareKeyError() {
        error = .needsTwoModifiers
    }

    func cancelRecording() {
        guard isRecording else { return }
        isRecording = false
        registerSaved()
    }

    func windowResignedKey() {
        cancelRecording()
    }

    func clear() {
        isRecording = false
        registrar.unregister()
        PauseShortcutCombo.remove(from: defaults)
        combo = nil
        error = nil
    }

    private func registerSaved() {
        guard let combo else {
            error = nil
            return
        }
        if let refusal = PauseShortcutError(ShortcutRules.check(combo, symbolic: symbolic())) {
            error = refusal
        } else {
            register(combo)
        }
    }

    private func register(_ combo: PauseShortcutCombo) {
        let status = registrar.register(combo)
        if status != noErr {
            Self.logger.error("pause shortcut registration failed: \(status, privacy: .public)")
        }
        error = status == noErr ? nil : .registrationFailed(status)
    }

    /// The request refreshes status itself on `ok`. The guard covers that
    /// refresh too (design §2.2).
    private func send(pause: Bool) {
        inFlight = true
        lastPress = Task {
            defer { inFlight = false }
            await request(pause: pause)
        }
    }

    private func act(on decision: PauseShortcutAction) async {
        switch decision {
        case .beep, .ignore: beep()
        case .pause: await request(pause: true)
        case .resume: await request(pause: false)
        }
    }

    private func request(pause: Bool) async {
        do {
            let reply = pause
                ? try await daemon.pauseCaptureReply()
                : try await daemon.resumeCaptureReply()
            if !reply.ok {
                Self.logger.error("pause shortcut refused: pause=\(pause, privacy: .public)")
                beep()
                if reply.pending == true { await waitForPending(paused: pause) }
            }
        } catch {
            Self.logger.error("pause shortcut failed: \(error.localizedDescription, privacy: .public)")
            beep()
        }
    }

    /// The daemon may still apply a timed-out request, with no bound on when.
    /// The guard stays up while status catches up, for at most `pendingWait`.
    /// After that the next press checks fresh status first.
    private func waitForPending(paused target: Bool) async {
        let deadline = ContinuousClock.now + pendingWait
        while ContinuousClock.now < deadline {
            if daemon.currentCapturePaused == target { return }
            do { try await Task.sleep(for: pendingPoll) } catch { break }
        }
        pendingTarget = target
    }
}
