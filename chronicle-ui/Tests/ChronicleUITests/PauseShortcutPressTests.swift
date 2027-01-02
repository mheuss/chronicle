import Foundation
import Testing
@testable import ChronicleUI

@Suite("Pause shortcut press", .timeLimit(.minutes(1)), .watchdog)
@MainActor
struct PauseShortcutPressTests {
    @Test func aRegistrarPressRunsThePressPath() async {
        let daemon = FakePauseDaemon()
        let registrar = FakeRegistrar()
        let shortcut = makeShortcut(daemon: daemon, registrar: registrar)
        registrar.onPress?()
        await shortcut.lastPress?.value
        #expect(daemon.calls == ["pause"])
    }

    @Test func aPendingResumeHoldsTheGuardUntilStatusCatchesUp() async throws {
        let daemon = FakePauseDaemon()
        daemon.currentCapturePaused = true
        daemon.reply = PauseResumeResponse(type: "resume_capture", ok: false, paused: true, pending: true)
        let beeps = BeepCount()
        let shortcut = makeShortcut(daemon: daemon, beeps: beeps, pendingPoll: .milliseconds(10))
        shortcut.pressed()
        try await Task.sleep(for: .milliseconds(50))
        #expect(beeps.count == 1)
        #expect(shortcut.inFlight)
        shortcut.pressed()
        #expect(daemon.calls == ["resume"])
        daemon.currentCapturePaused = false
        await shortcut.lastPress?.value
        #expect(!shortcut.inFlight)
        #expect(daemon.refreshCount == 0)
        daemon.reply = PauseResumeResponse(type: "pause_capture", ok: true, paused: true, pending: nil)
        shortcut.pressed()
        await shortcut.lastPress?.value
        #expect(daemon.calls == ["resume", "pause"])
        #expect(beeps.count == 2)
    }

    /// The pause lands after the wait, as with a stalled daemon loop, and the
    /// cached status hasn't caught up when the user presses again.
    @Test func aPressAfterALateLandingDecidesFromFreshStatus() async {
        let daemon = FakePauseDaemon()
        daemon.currentCapturePaused = false
        daemon.reply = PauseResumeResponse(type: "pause_capture", ok: false, paused: false, pending: true)
        let shortcut = makeShortcut(daemon: daemon, pendingWait: .milliseconds(60), pendingPoll: .milliseconds(10))
        shortcut.pressed()
        await shortcut.lastPress?.value
        #expect(!shortcut.inFlight)
        #expect(daemon.refreshCount == 0)
        daemon.refreshedPaused = true
        daemon.reply = PauseResumeResponse(type: "resume_capture", ok: true, paused: false, pending: nil)
        shortcut.pressed()
        await shortcut.lastPress?.value
        #expect(daemon.refreshCount == 1)
        #expect(daemon.calls == ["pause", "resume"])
        shortcut.pressed()
        await shortcut.lastPress?.value
        #expect(daemon.refreshCount == 1)
    }

    /// A failed refresh leaves the cached status unconfirmed. The press sends
    /// nothing and keeps the target, so the next press refreshes again.
    @Test func aFailedRefreshAfterALateLandingSendsNothing() async {
        let daemon = FakePauseDaemon()
        daemon.currentCapturePaused = false
        daemon.reply = PauseResumeResponse(type: "pause_capture", ok: false, paused: false, pending: true)
        let beeps = BeepCount()
        let shortcut = makeShortcut(daemon: daemon, beeps: beeps,
                                    pendingWait: .milliseconds(60), pendingPoll: .milliseconds(10))
        shortcut.pressed()
        await shortcut.lastPress?.value
        #expect(beeps.count == 1)
        daemon.refreshFails = true
        daemon.refreshedPaused = true
        shortcut.pressed()
        await shortcut.lastPress?.value
        #expect(daemon.refreshCount == 1)
        #expect(daemon.calls == ["pause"])
        #expect(beeps.count == 2)
        #expect(!shortcut.inFlight)
        daemon.refreshFails = false
        daemon.reply = PauseResumeResponse(type: "resume_capture", ok: true, paused: false, pending: nil)
        shortcut.pressed()
        await shortcut.lastPress?.value
        #expect(daemon.refreshCount == 2)
        #expect(daemon.calls == ["pause", "resume"])
    }

    @Test func aPendingTargetClearsOnceStatusShowsIt() async {
        let daemon = FakePauseDaemon()
        daemon.currentCapturePaused = false
        daemon.reply = PauseResumeResponse(type: "pause_capture", ok: false, paused: false, pending: true)
        let shortcut = makeShortcut(daemon: daemon, pendingWait: .milliseconds(60), pendingPoll: .milliseconds(10))
        shortcut.pressed()
        await shortcut.lastPress?.value
        daemon.currentCapturePaused = true
        daemon.reply = PauseResumeResponse(type: "resume_capture", ok: true, paused: false, pending: nil)
        shortcut.pressed()
        await shortcut.lastPress?.value
        #expect(daemon.refreshCount == 0)
        #expect(daemon.calls == ["pause", "resume"])
    }

    @Test func aNonPendingRefusalDoesNotOverWait() async {
        let daemon = FakePauseDaemon()
        daemon.reply = PauseResumeResponse(type: "pause_capture", ok: false, paused: false, pending: false)
        let shortcut = makeShortcut(daemon: daemon, pendingWait: .milliseconds(60), pendingPoll: .milliseconds(10))
        shortcut.pressed()
        await shortcut.lastPress?.value
        #expect(!shortcut.inFlight)
        // A wait that ran out would leave a pending target, and this press would refresh.
        shortcut.pressed()
        await shortcut.lastPress?.value
        #expect(daemon.refreshCount == 0)
    }

    @Test func pressWhileRunningSendsPause() async {
        let daemon = FakePauseDaemon()
        let beeps = BeepCount()
        let shortcut = makeShortcut(daemon: daemon, beeps: beeps)
        shortcut.pressed()
        await shortcut.lastPress?.value
        #expect(daemon.calls == ["pause"])
        #expect(!shortcut.inFlight)
        #expect(beeps.count == 0)
    }

    @Test func pressWhilePausedSendsResume() async {
        let daemon = FakePauseDaemon()
        daemon.currentCapturePaused = true
        daemon.reply = PauseResumeResponse(type: "resume_capture", ok: true, paused: false, pending: nil)
        let shortcut = makeShortcut(daemon: daemon)
        shortcut.pressed()
        await shortcut.lastPress?.value
        #expect(daemon.calls == ["resume"])
    }

    @Test func pressWithAbsentFlagSendsPause() async {
        let daemon = FakePauseDaemon()
        daemon.currentCapturePaused = nil
        let shortcut = makeShortcut(daemon: daemon)
        shortcut.pressed()
        await shortcut.lastPress?.value
        #expect(daemon.calls == ["pause"])
    }

    @Test func pressWhileDisconnectedBeeps() {
        let daemon = FakePauseDaemon()
        daemon.state = .disconnected
        let beeps = BeepCount()
        let shortcut = makeShortcut(daemon: daemon, beeps: beeps)
        shortcut.pressed()
        #expect(daemon.calls.isEmpty)
        #expect(beeps.count == 1)
    }

    @Test func pressWhileInFlightIsIgnoredWithABeep() async {
        let daemon = FakePauseDaemon()
        let hold = HeldRead()
        daemon.hold = hold
        let beeps = BeepCount()
        let shortcut = makeShortcut(daemon: daemon, beeps: beeps)
        shortcut.pressed()
        await waitUntil { daemon.calls.count == 1 }
        shortcut.pressed()
        #expect(shortcut.inFlight)
        #expect(beeps.count == 1)
        await hold.release()
        await shortcut.lastPress?.value
        #expect(daemon.calls == ["pause"])
        #expect(beeps.count == 1)
    }

    @Test func thrownErrorBeepsAndClearsTheGuard() async {
        let daemon = FakePauseDaemon()
        daemon.error = .notConnected
        let beeps = BeepCount()
        let shortcut = makeShortcut(daemon: daemon, beeps: beeps)
        shortcut.pressed()
        await shortcut.lastPress?.value
        #expect(!shortcut.inFlight)
        #expect(beeps.count == 1)
    }

    @Test func refusedReplyBeeps() async {
        let daemon = FakePauseDaemon()
        daemon.reply = PauseResumeResponse(type: "pause_capture", ok: false, paused: false, pending: nil)
        let beeps = BeepCount()
        let shortcut = makeShortcut(daemon: daemon, beeps: beeps)
        shortcut.pressed()
        await shortcut.lastPress?.value
        #expect(beeps.count == 1)
    }

    @Test func replyTimeoutClearsTheGuard() async throws {
        let pair = try SocketPairHelper.make()
        let server = scriptedServer(on: pair.serverFD) { _ in nil }
        let conn = DaemonConnection(testingSocketFD: pair.clientFD, replyTimeout: .milliseconds(300))
        let beeps = BeepCount()
        let shortcut = makeShortcut(daemon: conn, beeps: beeps)
        shortcut.pressed()
        #expect(shortcut.inFlight)
        await shortcut.lastPress?.value
        #expect(!shortcut.inFlight)
        #expect(beeps.count == 1)
        conn.disconnect()
        await server.value
    }

    @Test func pressBehindAStalledRequestBeeps() async throws {
        let pair = try SocketPairHelper.make()
        let statusSeen = ReadCount()
        let pauseSeen = ReadCount()
        let server = scriptedServer(on: pair.serverFD) { request in
            if request.contains("pause_capture") { pauseSeen.bump() } else { statusSeen.bump() }
            return nil
        }
        let conn = DaemonConnection(testingSocketFD: pair.clientFD, replyTimeout: .milliseconds(300))
        let ahead = Task { _ = try? await conn.requestStatus() }
        try #require(await waitUntil { statusSeen.count == 1 })
        let beeps = BeepCount()
        let shortcut = makeShortcut(daemon: conn, beeps: beeps)
        shortcut.pressed()
        #expect(shortcut.inFlight)
        await shortcut.lastPress?.value
        await ahead.value
        #expect(!shortcut.inFlight)
        #expect(beeps.count == 1)
        #expect(pauseSeen.count == 0)
        conn.disconnect()
        await server.value
    }

    @Test func pressDuringTheStatusRefreshIsIgnored() async throws {
        let pair = try SocketPairHelper.make()
        let pauses = ReadCount()
        let statuses = ReadCount()
        let server = scriptedServer(on: pair.serverFD) { request in
            guard request.contains("pause_capture") else {
                statuses.bump()
                return nil
            }
            pauses.bump()
            return #"{"type":"pause_capture","ok":true,"paused":true}"#
        }
        let conn = DaemonConnection(testingSocketFD: pair.clientFD, replyTimeout: .milliseconds(300))
        let beeps = BeepCount()
        let shortcut = makeShortcut(daemon: conn, beeps: beeps)
        shortcut.pressed()
        try #require(await waitUntil { statuses.count == 1 })
        shortcut.pressed()
        #expect(shortcut.inFlight)
        #expect(beeps.count == 1)
        await shortcut.lastPress?.value
        #expect(pauses.count == 1)
        #expect(!shortcut.inFlight)
        #expect(beeps.count == 1)
        shortcut.pressed()
        await shortcut.lastPress?.value
        #expect(beeps.count == 2)
        conn.disconnect()
        await server.value
    }
}
