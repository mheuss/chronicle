import Carbon.HIToolbox
import Foundation
@testable import ChronicleUI

@MainActor
final class FakePauseDaemon: PauseShortcutDaemon {
    var state: DaemonConnection.ConnectionState = .connected
    var currentCapturePaused: Bool? = false
    var calls: [String] = []
    var reply = PauseResumeResponse(type: "pause_capture", ok: true, paused: true, pending: nil)
    var error: IPCError?
    var hold: HeldRead?
    var refreshCount = 0
    /// What a status refresh reads back, standing in for the daemon's real state.
    var refreshedPaused: Bool?

    func pauseCaptureReply() async throws -> PauseResumeResponse { try await answer("pause") }
    func resumeCaptureReply() async throws -> PauseResumeResponse { try await answer("resume") }
    var refreshFails = false

    func refreshCaptureStatus() async -> Bool {
        refreshCount += 1
        if refreshFails { return false }
        if let refreshedPaused { currentCapturePaused = refreshedPaused }
        return true
    }

    private func answer(_ call: String) async throws -> PauseResumeResponse {
        calls.append(call)
        if let hold { await hold.wait() }
        if let error { throw error }
        return reply
    }
}

@MainActor
final class FakeRegistrar: HotKeyRegistering {
    var onPress: (@MainActor () -> Void)?
    var registered: [PauseShortcutCombo] = []
    var unregisterCount = 0
    var isRegistered = false
    var nextStatus: OSStatus = noErr

    func register(_ combo: PauseShortcutCombo) -> OSStatus {
        registered.append(combo)
        isRegistered = nextStatus == noErr
        return nextStatus
    }

    func unregister() {
        unregisterCount += 1
        isRegistered = false
    }
}

@MainActor
final class BeepCount {
    var count = 0
    func beep() { count += 1 }
}

@MainActor
func makeShortcut(
    daemon: PauseShortcutDaemon, registrar: FakeRegistrar = FakeRegistrar(), beeps: BeepCount = BeepCount(),
    defaults: UserDefaults = UserDefaults(suiteName: "dev.heuss.chronicle.tests.PauseShortcutPress")!,
    symbolic: [SymbolicHotKey] = [],
    pendingWait: Duration = .seconds(6), pendingPoll: Duration = .milliseconds(250)
) -> PauseShortcut {
    PauseShortcut(daemon: daemon, registrar: registrar, defaults: defaults,
                  symbolic: { symbolic }, beep: { beeps.beep() },
                  pendingWait: pendingWait, pendingPoll: pendingPoll)
}
