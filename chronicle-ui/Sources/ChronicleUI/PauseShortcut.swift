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

/// The pause shortcut: the saved combo, its registration, and what a press
/// does (design §2.2).
@MainActor @Observable
final class PauseShortcut {
    private static let logger = Logger(subsystem: "dev.heuss.chronicle", category: "ui")

    private(set) var inFlight = false

    @ObservationIgnored private let daemon: PauseShortcutDaemon
    @ObservationIgnored private let registrar: HotKeyRegistering
    @ObservationIgnored private let defaults: UserDefaults
    @ObservationIgnored private let symbolic: @MainActor () -> [SymbolicHotKey]
    @ObservationIgnored private let beep: @MainActor () -> Void
    /// The task of the last press that sent a request. Tests await it.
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
