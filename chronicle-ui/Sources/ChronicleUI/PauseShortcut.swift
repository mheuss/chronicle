import AppKit
import os

/// The daemon calls the pause shortcut makes, so tests can use a fake.
@MainActor
protocol PauseShortcutDaemon: AnyObject {
    var state: DaemonConnection.ConnectionState { get }
    var currentCapturePaused: Bool? { get }
    func pauseCaptureReply() async throws -> PauseResumeResponse
    func resumeCaptureReply() async throws -> PauseResumeResponse
}

extension DaemonConnection: PauseShortcutDaemon {
    /// Nil with no current Status or no capture block.
    var currentCapturePaused: Bool? { currentStatus?.data.capture?.paused }
}

enum PauseShortcutError: Equatable {
    case needsTwoModifiers, reservedBySystem
    case registrationFailed(OSStatus)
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
    /// The task of the last press that started a pause or resume. Tests await it.
    @ObservationIgnored private(set) var lastPress: Task<Void, Never>?

    init(daemon: PauseShortcutDaemon, registrar: HotKeyRegistering, defaults: UserDefaults,
         symbolic: @escaping @MainActor () -> [SymbolicHotKey], beep: @escaping @MainActor () -> Void) {
        self.daemon = daemon
        self.registrar = registrar
        self.defaults = defaults
        self.symbolic = symbolic
        self.beep = beep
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
        let result = ShortcutRules.check(candidate, symbolic: symbolic())
        guard result == .ok else {
            registerSaved()
            error = result == .needsTwoModifiers ? .needsTwoModifiers : .reservedBySystem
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
        switch ShortcutRules.check(combo, symbolic: symbolic()) {
        case .ok: register(combo)
        case .needsTwoModifiers: error = .needsTwoModifiers
        case .reservedBySystem: error = .reservedBySystem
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
    /// refresh too, and clears on every path.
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
                }
            } catch {
                Self.logger.error("pause shortcut failed: \(error.localizedDescription, privacy: .public)")
                beep()
            }
        }
    }
}
