import AppKit
import os

/// The daemon calls the pause shortcut makes, so tests can use a fake.
@MainActor
protocol PauseShortcutDaemon: AnyObject {
    var state: DaemonConnection.ConnectionState { get }
    var currentCapturePaused: Bool? { get }
    func pauseCaptureReply() async throws -> PauseResumeResponse
    func resumeCaptureReply() async throws -> PauseResumeResponse
    func refreshCaptureStatus() async
}

extension DaemonConnection: PauseShortcutDaemon {
    var currentCapturePaused: Bool? { currentStatus?.data.capture?.paused }
    func refreshCaptureStatus() async { _ = try? await requestStatus() }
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
    /// The task of the last press that started a pause or resume. Tests await it.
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
        switch PauseShortcutDecision.decide(
            state: daemon.state, paused: daemon.currentCapturePaused, inFlight: inFlight) {
        case .beep: beep()
        case .ignore: beep()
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
            // A failed re-registration matters more: without it the shortcut is off.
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
    /// refresh, and a pending change until status shows it (design §2.2).
    private func send(pause: Bool) {
        inFlight = true
        lastPress = Task {
            defer { inFlight = false }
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
    }

    /// The daemon may still apply a timed-out request. Until status shows it,
    /// a press would send the same request again, so the guard stays up.
    private func waitForPending(paused target: Bool) async {
        let deadline = ContinuousClock.now + pendingWait
        while ContinuousClock.now < deadline {
            if daemon.currentCapturePaused == target { return }
            try? await Task.sleep(for: pendingPoll)
        }
        await daemon.refreshCaptureStatus()
    }
}
