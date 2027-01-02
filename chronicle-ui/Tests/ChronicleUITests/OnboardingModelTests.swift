import Foundation
import Observation
import Testing
@testable import ChronicleUI

@MainActor
@Observable
final class FakeOnboardingDaemon: OnboardingDaemon {
    var currentRetention: Retention? = .days(30)
    var isConnected = true
    var requests = 0
    var hold = false
    var reply: StatusResponse? = statusWithCapture(state: "running", paused: false)
    @ObservationIgnored private var gate: CheckedContinuation<Void, Never>?

    func requestStatus() async throws -> StatusResponse {
        requests += 1
        if hold && gate == nil { await withCheckedContinuation { gate = $0 } }
        guard let reply else { throw IPCError.notConnected }
        return reply
    }

    func release() { hold = false; gate?.resume(); gate = nil }

    var nudges = 0
    var onNudge: (@MainActor () -> Void)?

    func nudgeReconnect() {
        nudges += 1
        onNudge?()
    }
}

@MainActor
func onboardingModel(
    daemon: FakeOnboardingDaemon = FakeOnboardingDaemon(),
    micDaemon: FakeMicDaemon = FakeMicDaemon(),
    srReads: [String?] = ["authorized"],
    micReads: [String?] = ["authorized"],
    spawns: ReadCount = ReadCount(),
    held: HeldRead? = nil,
    consents: CallCounter = CallCounter(),
    micSpawns: ReadCount = ReadCount(),
    input: FakeInput = FakeInput(),
    backgroundEnabled: Bool = true,
    interval: Duration = .milliseconds(10)
) -> OnboardingModel {
    let sr = HelperReads(srReads)
    let reader = ScreenRecordingPermission(readHelper: {
        spawns.bump()
        if let held { await held.wait() }
        return await sr.next()
    })
    let micScript = HelperReads(micReads)
    let permission = MicrophonePermission(readHelper: { micSpawns.bump(); return await micScript.next() },
                                          requestAccess: { await consents.bump(); return true })
    let mic = MicController(daemon: micDaemon, permission: permission, inputDevice: { input.read() },
                            pollInterval: .milliseconds(20), pollLimit: 50)
    return OnboardingModel(mic: mic, reader: reader, daemon: daemon,
                           backgroundEnabled: { backgroundEnabled }, interval: interval)
}

@Suite(.watchdog)
@MainActor
struct OnboardingModelTests {
    @Test func aStalledStatusBlocksNeitherTheHelperLoopNorAReopen() async {
        let daemon = FakeOnboardingDaemon()
        daemon.hold = true
        let spawns = ReadCount()
        let model = onboardingModel(daemon: daemon, spawns: spawns)
        model.start()
        #expect(await waitUntil { spawns.count >= 3 })
        #expect(daemon.requests == 1)
        model.stop()
        model.start()
        try? await Task.sleep(for: .milliseconds(100))
        #expect(daemon.requests == 1, "a reopen queues no second request behind the stalled one")
        model.stop()
        daemon.release()
        #expect(await waitUntil { model.droppedRepliesForTesting == 1 })
        #expect(model.status == nil, "a reply after stop() is dropped")
    }

    @Test func startRechecksTheMicrophoneOnce() async {
        let micSpawns = ReadCount()
        let model = onboardingModel(micSpawns: micSpawns)
        model.start()
        #expect(await waitUntil { micSpawns.count == 1 })
        try? await Task.sleep(for: .milliseconds(50))
        #expect(micSpawns.count == 1, "the microphone is read once per open, not polled")
        model.stop()
    }

    @Test func stopClearsTheGrantSoAReopenCannotFinishOnIt() async {
        let model = onboardingModel()
        await model.refreshScreenRecording()
        model.skipMic()
        #expect(model.canFinish)
        model.stop()
        #expect(model.screenRecordingRead == nil)
        #expect(!model.canFinish)
    }

    @Test func anOverdueConnectionHidesTheLastStatusWithoutANewRequest() async {
        let daemon = FakeOnboardingDaemon()
        let model = onboardingModel(daemon: daemon)
        await model.refreshScreenRecording()
        await model.refreshStatus()
        #expect(model.screenRecordingStep == .done(captureStarted: true))
        daemon.isConnected = false
        #expect(model.screenRecordingStep == .done(captureStarted: false))
        #expect(daemon.requests == 1)
    }

    @Test func aReopenDuringAReadDoesNotKeepThePreStopResult() async {
        let held = HeldRead()
        let spawns = ReadCount()
        let model = onboardingModel(srReads: ["authorized", "denied"], spawns: spawns, held: held)
        model.start()
        #expect(await waitUntil { spawns.count == 1 })
        model.stop()
        model.start()
        await held.release()
        #expect(await waitUntil { model.screenRecordingRead != nil })
        #expect(model.screenRecordingRead == .denied)
        #expect(spawns.count == 2)
        model.stop()
    }

    @Test func aBusyMicBlocksDoneEvenWhenSettled() async {
        let micDaemon = FakeMicDaemon()
        micDaemon.holdSet = true
        let model = onboardingModel(micDaemon: micDaemon)
        await model.refreshScreenRecording()
        model.skipMic()
        #expect(model.canFinish)
        let toggle = Task { await model.mic.setEnabled(true) }
        #expect(await waitUntil { model.mic.isBusy })
        #expect(!model.canFinish)
        micDaemon.release()
        await toggle.value
    }

    @Test func noStatusRequestWhileDisconnected() async {
        let daemon = FakeOnboardingDaemon()
        daemon.isConnected = false
        let model = onboardingModel(daemon: daemon)
        await model.refreshStatus()
        #expect(daemon.requests == 0)
    }

    @Test func aDisconnectOrAFailedRequestClearsCaptureStarted() async {
        let daemon = FakeOnboardingDaemon()
        let model = onboardingModel(daemon: daemon)
        await model.refreshScreenRecording()
        await model.refreshStatus()
        #expect(model.screenRecordingStep == .done(captureStarted: true))
        daemon.isConnected = false
        await model.refreshStatus()
        #expect(model.screenRecordingStep == .done(captureStarted: false))
        daemon.isConnected = true
        await model.refreshStatus()
        #expect(model.screenRecordingStep == .done(captureStarted: true))
        daemon.reply = nil
        await model.refreshStatus()
        #expect(model.screenRecordingStep == .done(captureStarted: false))
    }

    @Test func statusFeedsCaptureStarted() async {
        let model = onboardingModel()
        await model.refreshScreenRecording()
        await model.refreshStatus()
        #expect(model.screenRecordingStep == .done(captureStarted: true))
    }

    @Test func aReadAfterStopIsDropped() async {
        let held = HeldRead()
        let spawns = ReadCount()
        let model = onboardingModel(spawns: spawns, held: held)
        model.start()
        #expect(await waitUntil { spawns.count == 1 })
        model.stop()
        await held.release()
        #expect(await waitUntil { model.droppedReadsForTesting == 1 })
        #expect(model.screenRecordingRead == nil)
    }

    @Test func turnOnSettlesAsSavedOn() async {
        let micDaemon = FakeMicDaemon()
        let consents = CallCounter()
        let model = onboardingModel(micDaemon: micDaemon, consents: consents)
        await model.refreshScreenRecording()
        await model.refreshStatus()
        #expect(model.micStep == .ready)
        await model.turnOnMic()
        #expect(model.micStep == .savedOn)
        #expect(model.canFinish)
        // setEnabled(true)'s own path: one set, then its state read (BR5).
        #expect(micDaemon.log == ["set(true)", "status"])
        #expect(await consents.count == 0, "already authorized, so no consent prompt")
    }

    @Test func turnOnWithNoDeviceCanBeSkippedToFinish() async {
        let consents = CallCounter()
        let micDaemon = FakeMicDaemon()
        let model = onboardingModel(micDaemon: micDaemon, micReads: ["not_determined"], consents: consents,
                                    input: FakeInput(.absent))
        await model.refreshScreenRecording()
        await model.refreshStatus()
        await model.turnOnMic()
        #expect(model.micStep == .noDevice)
        #expect(!model.canFinish)
        #expect(await consents.count == 0)
        #expect(micDaemon.sets.isEmpty)
        model.skipMic()
        #expect(model.micStep == .skipped)
        #expect(model.canFinish)
    }

    @Test func turnOnWorksAgainOnceADeviceIsConnected() async {
        let micDaemon = FakeMicDaemon()
        let input = FakeInput(.absent)
        let model = onboardingModel(micDaemon: micDaemon, micReads: ["not_determined", "not_determined", "authorized"],
                                    input: input)
        await model.refreshScreenRecording()
        await model.refreshStatus()
        await model.turnOnMic()
        #expect(model.micStep == .noDevice)
        input.answer = .present
        await model.turnOnMic()
        #expect(micDaemon.sets == ["set(true)"])
        #expect(model.micStep == .savedOn)
    }

    // A toggle would read authorized and send, so only the guard stops this one.
    @Test func turnOnNeverClearsASavedMicWithNoDevice() async {
        let daemon = FakeOnboardingDaemon()
        daemon.reply = statusWithMic(.noDevice)
        let micDaemon = FakeMicDaemon()
        let model = onboardingModel(daemon: daemon, micDaemon: micDaemon, micReads: [nil, "authorized"])
        await model.refreshScreenRecording()
        await model.mic.permission.refresh()
        #expect(model.mic.permission.status == .unavailable)
        await model.refreshStatus()
        #expect(model.micStep == .savedNoDevice)
        #expect(model.canFinish)
        await model.turnOnMic()
        #expect(micDaemon.sets.isEmpty)
    }

    // The model last saw `off`. The daemon has since found no device.
    @Test func aTurnOnThatMeetsASavedNoDeviceShowsItWithNoMark() async {
        let daemon = FakeOnboardingDaemon()
        daemon.reply = statusWithMic(.off)
        let micDaemon = FakeMicDaemon()
        micDaemon.replies = [SetMicEnabledResponse(type: "set_mic_enabled", ok: false, state: .noDevice, pending: false)]
        micDaemon.statuses = [statusWithMic(.noDevice)]
        let model = onboardingModel(daemon: daemon, micDaemon: micDaemon, input: FakeInput(.absent))
        await model.refreshScreenRecording()
        await model.mic.permission.refresh()
        await model.refreshStatus()
        await model.turnOnMic()
        #expect(micDaemon.sets == ["set(true)"])
        #expect(model.mic.mark == .none)
        daemon.reply = statusWithMic(.noDevice)
        await model.refreshStatus()
        #expect(model.micStep == .savedNoDevice)
    }

    @Test func aReconnectAllowsTurnOnOnlyAfterItsFirstStatus() async {
        let daemon = FakeOnboardingDaemon()
        daemon.reply = statusWithMic(.noDevice)
        let micDaemon = FakeMicDaemon()
        let model = onboardingModel(daemon: daemon, micDaemon: micDaemon)
        await model.refreshScreenRecording()
        await model.refreshStatus()
        #expect(model.micStep == .savedNoDevice)
        daemon.isConnected = false
        await model.refreshStatus()
        daemon.isConnected = true
        #expect(!model.canTurnOnMic)
        #expect(model.micStep.allowsSkip)
        await model.turnOnMic()
        #expect(micDaemon.sets.isEmpty)
        daemon.reply = statusWithMic(.off)
        await model.refreshStatus()
        #expect(model.canTurnOnMic)
    }

    @Test func noDeviceReturnsToReadyOnceADeviceIsPresent() async {
        let micDaemon = FakeMicDaemon()
        let input = FakeInput(.absent)
        let model = onboardingModel(micDaemon: micDaemon, micReads: ["not_determined"], input: input)
        await model.refreshScreenRecording()
        await model.refreshStatus()
        await model.turnOnMic()
        micDaemon.statusReply(.off)
        #expect(model.micStep == .noDevice)
        input.answer = .present
        micDaemon.statusReply(.off)
        #expect(model.micStep == .ready)
    }

    // The mark is cleared as soon as it is set, before turnOnMic resumes.
    @Test func aMarkClearedRightAfterAFailedTurnOnIsNotASuccess() async {
        let micDaemon = FakeMicDaemon()
        micDaemon.replies = [SetMicEnabledResponse(
            type: "set_mic_enabled", ok: false, state: .noDevice, pending: false)]
        micDaemon.statuses = [statusWithMic(.off)]
        let model = onboardingModel(micDaemon: micDaemon)
        await model.refreshScreenRecording()
        await model.refreshStatus()
        let mic = model.mic
        withObservationTracking { _ = mic.isBusy } onChange: {
            // isBusy goes true first, so watch for its next change.
            MainActor.assumeIsolated {
                Task { @MainActor in
                    withObservationTracking { _ = mic.isBusy } onChange: {
                        MainActor.assumeIsolated { micDaemon.statusReply(.off) }
                    }
                }
            }
        }
        await model.turnOnMic()
        #expect(mic.mark == .none, "the Status reply must land before turnOnMic resumes")
        #expect(model.micStep == .ready)
        #expect(!model.canFinish)
    }

    @Test func turnOnTwiceSendsOnce() async {
        let micDaemon = FakeMicDaemon()
        micDaemon.holdSet = true
        let model = onboardingModel(micDaemon: micDaemon)
        await model.refreshScreenRecording()
        await model.refreshStatus()
        async let first: Void = model.turnOnMic()
        async let second: Void = model.turnOnMic()
        #expect(await waitUntil { micDaemon.log.contains("set(true)") })
        #expect(model.micStep == .working(turningOn: true))
        micDaemon.release()
        _ = await (first, second)
        #expect(micDaemon.log.filter { $0 == "set(true)" }.count == 1)
    }

    @Test func skipSettles() async {
        let model = onboardingModel()
        await model.refreshScreenRecording()
        model.skipMic()
        #expect(model.micStep == .skipped)
        #expect(model.canFinish)
    }

    @Test func skipIsIgnoredWhileLocked() async {
        let model = onboardingModel(srReads: ["denied"])
        await model.refreshScreenRecording()
        model.skipMic()
        #expect(model.micStep == .locked)
    }

    @Test func openingRecheckDoneFollowsTheOpeningTask() async {
        let micDaemon = FakeMicDaemon()
        micDaemon.holdStatus = true
        let model = onboardingModel(micDaemon: micDaemon)
        model.start(seed: .authorized)
        #expect(!model.openingRecheckDone)
        try? await Task.sleep(for: .milliseconds(50))
        #expect(!model.openingRecheckDone, "done before the recheck's read returned")
        micDaemon.releaseStatus()
        #expect(await waitUntil { model.openingRecheckDone })
        model.stop()
        #expect(!model.openingRecheckDone)
    }

    @Test func aLateRecheckAfterStopNeverSetsOpeningRecheckDone() async {
        let micDaemon = FakeMicDaemon()
        micDaemon.holdStatus = true
        let model = onboardingModel(micDaemon: micDaemon)
        model.start(seed: .authorized)
        try? await Task.sleep(for: .milliseconds(50))
        model.stop()
        micDaemon.releaseStatus()
        try? await Task.sleep(for: .milliseconds(200))
        #expect(!model.openingRecheckDone, "a Task from before stop() set it")
    }

    // Turn on is disabled until a Status arrives, so a window shown before
    // then would put first focus on Skip.
    @Test func connectedWithNoStatusYetIsNotReady() async {
        let daemon = FakeOnboardingDaemon()
        daemon.hold = true
        let model = onboardingModel(daemon: daemon)
        model.start(seed: .authorized)
        #expect(await waitUntil { model.openingRecheckDone && daemon.requests == 1 })
        #expect(model.status == nil)
        #expect(model.micStep == .ready)
        #expect(!model.readyToShowMicStep)
        daemon.release()
        #expect(await waitUntil { model.readyToShowMicStep })
        #expect(model.canTurnOnMic)
        model.stop()
    }

    @Test func aConnectionBetweenPollsIsReadyBeforeTheNextPoll() async {
        let daemon = FakeOnboardingDaemon()
        daemon.isConnected = false
        let model = onboardingModel(daemon: daemon, interval: .seconds(3600))
        model.start(seed: .authorized)
        #expect(await waitUntil { model.openingRecheckDone })
        #expect(daemon.requests == 0)
        daemon.isConnected = true
        #expect(await waitUntil { model.readyToShowMicStep })
        model.stop()
    }

    // An overdue connection reaches the model as isConnected false
    // (DaemonConnectionReconnectTests.onboardingIsConnectedIsFalseWhileOverdue).
    @Test func anOverdueConnectionIsNotReady() async {
        let daemon = FakeOnboardingDaemon()
        daemon.isConnected = false
        let model = onboardingModel(daemon: daemon)
        model.start(seed: .authorized)
        #expect(await waitUntil { model.openingRecheckDone })
        #expect(!model.readyToShowMicStep)
        #expect(model.micStep == .noDaemon(backgroundOff: false))
        model.stop()
    }

    @Test func theOpeningWaitsForARunningToggleAndAQueuedRecheck() async {
        let micDaemon = FakeMicDaemon()
        micDaemon.holdSet = true
        let model = onboardingModel(micDaemon: micDaemon)
        Task { await model.mic.setEnabled(true) }
        #expect(await waitUntil { micDaemon.sets.count == 1 })
        Task { await model.mic.recheck() }
        model.start(seed: .authorized)
        try? await Task.sleep(for: .milliseconds(100))
        #expect(!model.openingRecheckDone, "done while the toggle still ran")
        micDaemon.release()
        #expect(await waitUntil { model.openingRecheckDone })
        model.stop()
    }

    // A refused step needs no Status, so only the mic work holds it back.
    @Test func notReadyRightAfterStartBeforeAnyMicWork() async {
        let model = onboardingModel(micReads: ["denied"])
        await model.mic.permission.refresh()
        model.start(seed: .authorized)
        #expect(model.micStep == .noAccess(restricted: false))
        #expect(!model.readyToShowMicStep, "ready before the opening's mic work ran")
        model.stop()
    }

    @Test func micWorkAfterTheOpeningMakesTheStepNotReady() async {
        let micDaemon = FakeMicDaemon()
        let model = onboardingModel(micDaemon: micDaemon)
        model.start(seed: .authorized)
        #expect(await waitUntil { model.openingRecheckDone })
        micDaemon.holdSet = true
        let toggle = Task { await model.mic.setEnabled(true) }
        #expect(await waitUntil { micDaemon.sets.count == 1 })
        #expect(model.micStep == .working(turningOn: false))
        #expect(!model.readyToShowMicStep)
        micDaemon.release()
        await toggle.value
        model.stop()
    }

    @Test func aSettledStepIsReady() async {
        let model = onboardingModel(micReads: ["denied"])
        model.start(seed: .authorized)
        #expect(await waitUntil { model.openingRecheckDone })
        #expect(model.micStep == .noAccess(restricted: false))
        #expect(model.readyToShowMicStep)
        model.stop()
    }

    @Test func aHungRecheckKeepsTheStepNotReady() async {
        let micDaemon = FakeMicDaemon()
        micDaemon.holdStatus = true
        let model = onboardingModel(micDaemon: micDaemon)
        model.start(seed: .authorized)
        try? await Task.sleep(for: .milliseconds(200))
        #expect(!model.readyToShowMicStep)
        model.stop()
        micDaemon.releaseStatus()
    }

    @Test func waitsForDaemonFollowsTheBackgroundSetting() {
        #expect(onboardingModel(backgroundEnabled: true).waitsForDaemon)
        #expect(!onboardingModel(backgroundEnabled: false).waitsForDaemon)
    }

    @Test func nudgeReconnectForwardsToTheDaemon() {
        let daemon = FakeOnboardingDaemon()
        onboardingModel(daemon: daemon).nudgeReconnect()
        #expect(daemon.nudges == 1)
    }

    @Test func aRetentionChangeReachesTheModel() {
        let daemon = FakeOnboardingDaemon()
        let model = onboardingModel(daemon: daemon)
        #expect(model.retention == .days(30))
        final class Flag: @unchecked Sendable { var fired = false }
        let redraw = Flag()
        _ = withObservationTracking { model.retention } onChange: { redraw.fired = true }
        daemon.currentRetention = .disabled
        #expect(redraw.fired, "a view that reads retention redraws when it changes")
        #expect(model.retention == .disabled)
    }
}
