import Testing
@testable import ChronicleUI

@Suite("Pause shortcut decision", .watchdog)
struct PauseShortcutDecisionTests {
    @Test(arguments: [DaemonConnection.ConnectionState.disconnected, .connecting])
    func notConnectedBeeps(_ state: DaemonConnection.ConnectionState) {
        #expect(PauseShortcutDecision.decide(state: state, paused: false, inFlight: false) == .beep)
    }

    @Test func notConnectedBeepsEvenInFlight() {
        #expect(PauseShortcutDecision.decide(state: .disconnected, paused: true, inFlight: true) == .beep)
    }

    @Test func inFlightIsIgnored() {
        #expect(PauseShortcutDecision.decide(state: .connected, paused: false, inFlight: true) == .ignore)
    }

    @Test func pausedResumes() {
        #expect(PauseShortcutDecision.decide(state: .connected, paused: true, inFlight: false) == .resume)
    }

    @Test func runningPauses() {
        #expect(PauseShortcutDecision.decide(state: .connected, paused: false, inFlight: false) == .pause)
    }

    @Test func absentFlagPauses() {
        #expect(PauseShortcutDecision.decide(state: .connected, paused: nil, inFlight: false) == .pause)
    }
}
