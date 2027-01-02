import Foundation
import Testing
@testable import ChronicleUI

@MainActor
final class FakePresenter: OnboardingPresenter {
    var presents = 0
    var closes = 0
    weak var controller: OnboardingWindowController?

    var onPresent: (() -> Void)?

    func present(_ controller: OnboardingWindowController) {
        presents += 1
        self.controller = controller
        onPresent?()
    }

    func close() {
        closes += 1
        controller?.didClose()
    }

    var fits: [CGFloat] = []

    func fit(contentHeight: CGFloat) {
        fits.append(contentHeight)
    }
}

/// A clock that moves only when a test moves it.
@MainActor
final class FakeClock {
    let base = ContinuousClock.now
    var offset: Duration = .zero
    var now: ContinuousClock.Instant { base + offset }
}

/// What the wait did, in order: "nudge", "sleep" or "present".
@MainActor
final class WaitLog {
    var events: [String] = []
    var nudgeTimes: [Duration] = []
    var sleeps: [Duration] = []
    var presentCount: Int { events.filter { $0 == "present" }.count }
}

/// A sleep that parks until the test steps it, so a test can act during the
/// wait. Each step releases the oldest parked sleep and moves the clock. A
/// cancelled sleep releases itself.
@MainActor
final class SteppedSleep {
    let clock: FakeClock
    private(set) var entered = 0
    private var conts: [(id: Int, cont: CheckedContinuation<Void, Never>)] = []
    private var waiters: [(count: Int, cont: CheckedContinuation<Void, Never>)] = []

    init(clock: FakeClock) { self.clock = clock }

    func sleep(_ duration: Duration) async {
        entered += 1
        let id = entered
        let due = waiters.filter { $0.count <= entered }
        waiters.removeAll { $0.count <= entered }
        for waiter in due { waiter.cont.resume() }
        await withTaskCancellationHandler {
            await withCheckedContinuation { (cont: CheckedContinuation<Void, Never>) in
                conts.append((id: id, cont: cont))
            }
        } onCancel: {
            Task { @MainActor in self.release(id) }
        }
        clock.offset += duration
    }

    /// Returns once `sleep` has been entered `count` times.
    func untilParked(_ count: Int) async {
        if entered >= count { return }
        await withCheckedContinuation { (cont: CheckedContinuation<Void, Never>) in
            waiters.append((count: count, cont: cont))
        }
    }

    func step() {
        guard !conts.isEmpty else { return }
        conts.removeFirst().cont.resume()
    }

    private func release(_ id: Int) {
        guard let index = conts.firstIndex(where: { $0.id == id }) else { return }
        conts.remove(at: index).cont.resume()
    }
}

@MainActor final class Ready { var value = false }

// One defaults domain, cleared before and after each test. The tests run one
// at a time so they don't share it.
@Suite(.serialized, .watchdog)
@MainActor
final class OnboardingWindowControllerTests {
    let suite = "dev.heuss.chronicle.tests.Onboarding"

    init() {
        UserDefaults().removePersistentDomain(forName: suite)
    }

    deinit {
        UserDefaults().removePersistentDomain(forName: suite)
    }

    private func make(state: OnboardingState? = nil, read: String? = "denied",
                      reads: [String?]? = nil,
                      spawns: ReadCount = ReadCount(), held: HeldRead? = nil,
                      daemon: FakeOnboardingDaemon = FakeOnboardingDaemon(),
                      micDaemon: FakeMicDaemon = FakeMicDaemon(),
                      backgroundEnabled: Bool = true,
                      now: (@MainActor () -> ContinuousClock.Instant)? = nil,
                      sleep: (@MainActor (Duration) async -> Void)? = nil,
                      readiness: (@MainActor () -> Bool)? = nil)
        -> (OnboardingWindowController, FakePresenter, UserDefaults) {
        precondition(reads.map { !$0.isEmpty } ?? true, "reads needs at least one value")
        let defaults = UserDefaults(suiteName: suite)!
        if let state { defaults.set(state.rawValue, forKey: OnboardingState.key) }
        let reader = ScreenRecordingPermission(readHelper: {
            spawns.bump()
            if let held { await held.wait() }
            if let reads { return reads[min(spawns.count, reads.count) - 1] }
            return read
        })
        let model = OnboardingModel(
            mic: MicController(daemon: micDaemon,
                               permission: MicrophonePermission(readHelper: { "authorized" }, requestAccess: { true }),
                               inputDevice: { .present }),
            reader: reader, daemon: daemon, backgroundEnabled: { backgroundEnabled },
            interval: .milliseconds(10))
        let presenter = FakePresenter()
        let controller = OnboardingWindowController(
            model: model, reader: reader, defaults: defaults, presenter: presenter,
            now: now ?? { ContinuousClock.now },
            sleep: sleep ?? { try? await Task.sleep(for: $0) },
            readiness: readiness)
        return (controller, presenter, defaults)
    }

    private func makeTimed(read: String = "authorized", state: OnboardingState? = .started,
                           backgroundEnabled: Bool = true, connected: Bool = true,
                           advance: @escaping @MainActor (Duration, Duration) -> Duration = { asked, _ in asked },
                           ready: @escaping @MainActor (Duration) -> Bool)
        -> (OnboardingWindowController, FakePresenter, FakeClock, WaitLog) {
        let clock = FakeClock()
        let log = WaitLog()
        let daemon = FakeOnboardingDaemon()
        daemon.isConnected = connected
        daemon.onNudge = { log.events.append("nudge"); log.nudgeTimes.append(clock.offset) }
        let (controller, presenter, _) = make(
            state: state, read: read, daemon: daemon, backgroundEnabled: backgroundEnabled,
            now: { clock.now },
            // Never yields, so the model's own Tasks don't run during the wait.
            sleep: { asked in
                log.events.append("sleep")
                log.sleeps.append(asked)
                clock.offset += advance(asked, clock.offset)
            },
            readiness: { ready(clock.offset) })
        presenter.onPresent = { log.events.append("present") }
        return (controller, presenter, clock, log)
    }

    @Test func readyOnTheFirstPassPresentsWithNoSleepOrNudge() async {
        let (controller, _, _, log) = makeTimed(ready: { _ in true })
        await controller.resume()
        #expect(log.events == ["present"])
        controller.model.stop()
    }

    @Test func readyAt300MillisecondsPresentsAfterTwoNudges() async {
        let (controller, _, clock, log) = makeTimed(ready: { $0 >= .milliseconds(300) })
        await controller.resume()
        #expect(log.nudgeTimes == [.zero, .milliseconds(250)])
        #expect(log.events.last == "present")
        #expect(log.presentCount == 1)
        #expect(clock.offset == .milliseconds(300))
        controller.model.stop()
    }

    // The first sleep is cut to 30 ms, so the last one has to be clamped to 20 ms.
    @Test func neverReadyPresentsAtTwoSecondsWithTheLastSleepClamped() async {
        let (controller, _, clock, log) = makeTimed(
            connected: false,
            advance: { asked, at in at == .zero ? .milliseconds(30) : asked },
            ready: { _ in false })
        await controller.resume()
        #expect(log.nudgeTimes.count == 8)
        #expect(log.sleeps.last == .milliseconds(20))
        #expect(clock.offset == .seconds(2))
        #expect(log.presentCount == 1)
        #expect(controller.model.micStep == .noDaemon(backgroundOff: false))
        controller.model.stop()
    }

    @Test func oneSlowFirstTickPresentsWithNoSecondSleep() async {
        let (controller, _, _, log) = makeTimed(advance: { _, _ in .seconds(3) }, ready: { _ in false })
        await controller.resume()
        #expect(log.events == ["nudge", "sleep", "present"])
        controller.model.stop()
    }

    @Test func anOvershootNearTheEndPresentsOnTheNextPass() async {
        let (controller, _, clock, log) = makeTimed(
            advance: { asked, at in at == .milliseconds(1800) ? .milliseconds(700) : asked },
            ready: { _ in false })
        await controller.resume()
        #expect(clock.offset == .milliseconds(2500))
        #expect(log.events.last == "present")
        #expect(log.events.dropLast().last == "sleep")
        controller.model.stop()
    }

    // Readiness held false while connected, as a hung recheck holds it.
    @Test func readinessHeldFalseWhileConnectedPresentsAtTheDeadline() async {
        let (controller, _, clock, log) = makeTimed(ready: { _ in false })
        await controller.resume()
        #expect(clock.offset == .seconds(2))
        #expect(log.presentCount == 1)
        controller.model.stop()
    }

    @Test func nudgesAreAtLeast250MillisecondsApart() async {
        let (controller, _, _, log) = makeTimed(
            advance: { _, _ in .milliseconds(100) }, ready: { $0 >= .milliseconds(700) })
        await controller.resume()
        #expect(log.nudgeTimes == [.zero, .milliseconds(300), .milliseconds(600)])
        controller.model.stop()
    }

    @Test func aScreenRecordingOpenDoesNotWait() async {
        let (controller, _, _, log) = makeTimed(read: "denied", state: nil, ready: { _ in false })
        await controller.launchCheck()
        #expect(log.events == ["present"])
        controller.model.stop()
    }

    @Test func backgroundOffDoesNotWait() async {
        let (controller, _, _, log) = makeTimed(backgroundEnabled: false, ready: { _ in false })
        await controller.resume()
        #expect(log.events == ["present"])
        controller.model.stop()
    }

    @Test func aResumeWhileVisiblePresentsAtOnce() async {
        let (controller, presenter, _, log) = makeTimed(ready: { _ in false })
        await controller.resume()
        #expect(presenter.presents == 1)
        let before = log.events.count
        await controller.resume()
        #expect(presenter.presents == 2)
        #expect(Array(log.events.dropFirst(before)) == ["present"], "a visible open waited again")
        controller.model.stop()
    }

    @Test func aLaunchAtTheMicStepWaits() async {
        let (controller, _, clock, log) = makeTimed(ready: { $0 >= .milliseconds(100) })
        await controller.launchCheck()
        #expect(log.nudgeTimes == [.zero])
        #expect(clock.offset == .milliseconds(100))
        #expect(log.events.last == "present")
        controller.model.stop()
    }

    @Test func withNoInjectedReadinessTheModelDecides() async {
        let clock = FakeClock()
        var sleeps = 0
        let (controller, presenter, _) = make(
            state: .started, read: "authorized",
            now: { clock.now },
            sleep: { asked in
                sleeps += 1
                clock.offset += asked
                try? await Task.sleep(for: .milliseconds(5))
            })
        await controller.resume()
        #expect(sleeps > 0, "presented before the model's opening mic work finished")
        #expect(clock.offset < OnboardingWindowController.waitDeadline, "waited out the deadline")
        #expect(presenter.presents == 1)
        #expect(controller.model.readyToShowMicStep)
        controller.model.stop()
    }

    private func makeHeld(ready: Ready)
        -> (OnboardingWindowController, FakePresenter, SteppedSleep, FakeOnboardingDaemon) {
        let clock = FakeClock()
        let sleeper = SteppedSleep(clock: clock)
        let daemon = FakeOnboardingDaemon()
        let (controller, presenter, _) = make(
            state: .started, read: "authorized", daemon: daemon,
            now: { clock.now }, sleep: { await sleeper.sleep($0) }, readiness: { ready.value })
        return (controller, presenter, sleeper, daemon)
    }

    @Test func aFixDuringTheWaitPresentsOnceAndVoidsTheWait() async {
        let ready = Ready()
        let (controller, presenter, sleeper, _) = makeHeld(ready: ready)
        let opening = Task { await controller.resume() }
        await sleeper.untilParked(1)
        controller.show(.screenRecording)
        #expect(presenter.presents == 1)
        ready.value = true
        sleeper.step()
        await opening.value
        #expect(presenter.presents == 1, "the voided wait presented a second time")
        controller.model.stop()
    }

    @Test func closeThenReopenDead() async {
        let ready = Ready()
        let (controller, presenter, sleeper, _) = makeHeld(ready: ready)
        let opening = Task { await controller.resume() }
        await sleeper.untilParked(1)
        controller.show(.screenRecording)
        presenter.close()
        #expect(!controller.isOpen)
        ready.value = true
        sleeper.step()
        await opening.value
        #expect(presenter.presents == 1, "the wait reopened a window whose model had stopped")
        #expect(!controller.isOpen)
    }

    @Test func finishAfterAFixDuringTheWaitShowsClosingWithoutASecondPresent() async {
        let ready = Ready()
        let (controller, presenter, sleeper, _) = makeHeld(ready: ready)
        let opening = Task { await controller.resume() }
        await sleeper.untilParked(1)
        controller.show(.screenRecording)
        controller.finish()
        #expect(controller.page == .closing)
        ready.value = true
        sleeper.step()
        await opening.value
        #expect(presenter.presents == 1, "the wait presented after finish()")
        #expect(controller.page == .closing)
        #expect(controller.state == .done)
        controller.close()
    }

    @Test func aCloseDuringTheWaitKeepsTheWindowShut() async {
        let ready = Ready()
        let (controller, presenter, sleeper, _) = makeHeld(ready: ready)
        let opening = Task { await controller.resume() }
        await sleeper.untilParked(1)
        controller.didClose()
        ready.value = true
        sleeper.step()
        await opening.value
        #expect(presenter.presents == 0, "the wait presented after didClose()")
        #expect(!controller.isOpen)
    }

    @Test func aFinishDuringTheWaitKeepsTheWindowShut() async {
        let ready = Ready()
        let (controller, presenter, sleeper, _) = makeHeld(ready: ready)
        let opening = Task { await controller.resume() }
        await sleeper.untilParked(1)
        controller.finish()
        ready.value = true
        sleeper.step()
        await opening.value
        #expect(presenter.presents == 0, "the wait presented after finish()")
        #expect(controller.state == .done)
        controller.model.stop()
    }

    /// A finish before the window shows ends the open, so nothing polls for a
    /// window that isn't there and the next show starts fresh.
    @Test func aFinishDuringTheWaitEndsTheOpen() async {
        let ready = Ready()
        let (controller, presenter, sleeper, daemon) = makeHeld(ready: ready)
        let opening = Task { await controller.resume() }
        await sleeper.untilParked(1)
        #expect(controller.isOpen)
        controller.finish()
        #expect(!controller.isOpen, "a finish before the first present left the open running")
        ready.value = true
        sleeper.step()
        await opening.value
        let requests = daemon.requests
        try? await Task.sleep(for: .milliseconds(60))
        #expect(daemon.requests == requests, "the model kept polling with no window")
        controller.show(.screenRecording)
        #expect(controller.isOpen)
        #expect(presenter.presents == 1)
        controller.close()
    }

    @Test func aSecondResumeJoinsThePendingWait() async {
        let ready = Ready()
        let (controller, presenter, sleeper, _) = makeHeld(ready: ready)
        let first = Task { await controller.resume() }
        await sleeper.untilParked(1)
        await controller.resume()
        #expect(presenter.presents == 0, "the second resume skipped the wait")
        ready.value = true
        sleeper.step()
        await first.value
        #expect(presenter.presents == 1)
        controller.model.stop()
    }

    @Test func aCancelledOpenStillPresentsOnce() async {
        let ready = Ready()
        let (controller, presenter, sleeper, _) = makeHeld(ready: ready)
        let opening = Task { await controller.resume() }
        await sleeper.untilParked(1)
        opening.cancel()
        await opening.value
        #expect(presenter.presents == 1)
        #expect(sleeper.entered == 1, "the loop slept again after the cancel")
        controller.model.stop()
    }

    @Test func aVoidedWaitStops() async {
        let ready = Ready()
        let (controller, presenter, sleeper, daemon) = makeHeld(ready: ready)
        let first = Task { await controller.resume() }
        await sleeper.untilParked(1)
        controller.show(.screenRecording)
        presenter.close()
        let second = Task { await controller.resume() }
        await sleeper.untilParked(2)
        #expect(daemon.nudges == 2)
        sleeper.step()
        await first.value
        #expect(daemon.nudges == 2, "the voided wait nudged again")
        #expect(sleeper.entered == 2, "the voided wait slept again")
        ready.value = true
        sleeper.step()
        await second.value
        #expect(presenter.presents == 2)
        controller.model.stop()
    }

    @Test func aFreshOpenRefocusesOnceWhenTheWindowBecomesKey() {
        let (controller, _, _) = make(read: "authorized")
        controller.show(.microphone)
        #expect(controller.model.focusRequest == 0, "refocused before the window was key")
        controller.windowBecameKey()
        #expect(controller.model.focusRequest == 1)
        controller.windowBecameKey()
        #expect(controller.model.focusRequest == 1, "refocused on a later key change")
        controller.close()
    }

    @Test func aWaitedOpenRefocusesWhenTheWindowBecomesKey() async {
        let (controller, _, _, _) = makeTimed(ready: { _ in true })
        await controller.resume()
        controller.windowBecameKey()
        #expect(controller.model.focusRequest == 1)
        controller.model.stop()
    }

    @Test func anOpenThatDoesNotWaitRefocusesWhenTheWindowBecomesKey() async {
        let (controller, _, _, _) = makeTimed(backgroundEnabled: false, ready: { _ in false })
        await controller.resume()
        controller.windowBecameKey()
        #expect(controller.model.focusRequest == 1)
        controller.model.stop()
    }

    @Test func anOpenOnAShownWindowDoesNotRefocus() async {
        let (controller, _, _) = make(state: .started, read: "authorized")
        controller.show(.microphone)
        controller.windowBecameKey()
        controller.show(.screenRecording)
        controller.windowBecameKey()
        await controller.resume()
        controller.windowBecameKey()
        #expect(controller.model.focusRequest == 1)
        controller.close()
    }

    // The window is reused, so each fresh open has to refocus.
    @Test func aReopenAfterACloseRefocusesAgain() async {
        let (controller, _, _) = make(state: .started, read: "authorized", backgroundEnabled: false)
        controller.show(.microphone)
        controller.windowBecameKey()
        controller.close()
        await controller.resume()
        controller.windowBecameKey()
        #expect(controller.model.focusRequest == 2)
        controller.close()
    }

    @Test func aTurnOnThatBringsTheWindowBackDoesNotRefocus() async {
        let (controller, presenter, _) = make(read: "authorized")
        controller.show(.microphone)
        controller.windowBecameKey()
        #expect(await waitUntil { controller.model.canTurnOnMic })
        await controller.turnOnMic()
        #expect(presenter.presents == 2)
        controller.windowBecameKey()
        #expect(controller.model.focusRequest == 1)
        controller.close()
    }

    // An open that replaces a pending wait is the window's first
    // present, so it refocuses once the window is key.
    @Test func aFixDuringTheWaitRefocusesWhenTheWindowBecomesKey() async {
        let ready = Ready()
        let (controller, presenter, sleeper, _) = makeHeld(ready: ready)
        let opening = Task { await controller.resume() }
        await sleeper.untilParked(1)
        controller.show(.screenRecording)
        #expect(presenter.presents == 1)
        controller.windowBecameKey()
        #expect(controller.model.focusRequest == 1)
        sleeper.step()
        await opening.value
        controller.model.stop()
    }

    @Test func aScreenRecordingResumeDuringTheWaitRefocusesWhenTheWindowBecomesKey() async {
        let clock = FakeClock()
        let sleeper = SteppedSleep(clock: clock)
        let (controller, presenter, _) = make(
            state: .started, reads: ["authorized", "denied"],
            now: { clock.now }, sleep: { await sleeper.sleep($0) }, readiness: { false })
        let opening = Task { await controller.resume() }
        await sleeper.untilParked(1)
        await controller.resume()
        #expect(presenter.presents == 1)
        #expect(controller.model.focus == .screenRecording)
        controller.windowBecameKey()
        #expect(controller.model.focusRequest == 1)
        sleeper.step()
        await opening.value
        controller.model.stop()
    }

    @Test func aCloseClearsThePendingRefocus() {
        let (controller, _, _) = make(read: "authorized")
        controller.show(.microphone)
        controller.close()
        controller.windowBecameKey()
        #expect(controller.model.focusRequest == 0)
    }

    // The synchronous Fix… path never waits.
    @Test func showNeverWaits() {
        let (controller, presenter, _, log) = makeTimed(ready: { _ in false })
        controller.show(.screenRecording)
        #expect(presenter.presents == 1)
        #expect(log.sleeps.isEmpty)
        controller.model.stop()
    }

    @Test func existingInstallIsMarkedDoneQuietly() async {
        let (controller, presenter, defaults) = make(read: "authorized")
        await controller.launchCheck()
        #expect(presenter.presents == 0)
        #expect(defaults.string(forKey: OnboardingState.key) == "done")
        #expect(controller.state == .done)
    }

    @Test func firstLaunchOpensAtScreenRecording() async {
        let (controller, presenter, defaults) = make(read: "denied")
        await controller.launchCheck()
        #expect(presenter.presents == 1)
        #expect(defaults.string(forKey: OnboardingState.key) == "started")
        #expect(controller.model.focus == .screenRecording)
        controller.close()
    }

    @Test func startedWithAGrantResumesAtTheMicrophone() async {
        let (controller, presenter, _) = make(state: .started, read: "authorized")
        await controller.launchCheck()
        #expect(presenter.presents == 1)
        #expect(controller.model.focus == .microphone)
        #expect(controller.state == .started)
        controller.close()
    }

    @Test func doneOpensNothing() async {
        let (controller, presenter, _) = make(state: .done, read: "denied")
        await controller.launchCheck()
        #expect(presenter.presents == 0)
    }

    @Test func launchCheckRunsOnce() async {
        let spawns = ReadCount()
        let (controller, _, _) = make(state: .done, spawns: spawns)
        await controller.launchCheck()
        await controller.launchCheck()
        #expect(spawns.count == 1)
    }

    /// Design §1.2: a Fix… show during the read saves `started` first.
    @Test func fixDuringTheReadIsTreatedAsStarted() async {
        let held = HeldRead()
        let spawns = ReadCount()
        let (controller, presenter, defaults) = make(read: "authorized", spawns: spawns, held: held)
        let check = Task { await controller.launchCheck() }
        #expect(await waitUntil { spawns.count == 1 })
        controller.show(.screenRecording)
        #expect(defaults.string(forKey: OnboardingState.key) == "started")
        await held.release()
        await check.value
        #expect(controller.state == .started, "the late authorized read does not mark done")
        #expect(presenter.presents == 2)
        #expect(controller.model.focus == .microphone)
        controller.close()
    }

    @Test func pollsStopOnClose() async {
        let spawns = ReadCount()
        let daemon = FakeOnboardingDaemon()
        let (controller, _, _) = make(spawns: spawns, daemon: daemon)
        controller.show(.screenRecording)
        #expect(await waitUntil { spawns.count >= 2 && daemon.requests >= 2 })
        controller.close()
        try? await Task.sleep(for: .milliseconds(30))
        let reads = spawns.count
        let requests = daemon.requests
        try? await Task.sleep(for: .milliseconds(100))
        #expect(spawns.count == reads, "no helper read after close")
        #expect(daemon.requests == requests, "no Status request after close")
    }

    @Test func closingEarlyKeepsStarted() async {
        let (controller, _, defaults) = make()
        controller.show(.screenRecording)
        controller.close()
        #expect(defaults.string(forKey: OnboardingState.key) == "started")
        #expect(!controller.isOpen)
    }

    @Test func closeWithTheKeyDoneKeepsDone() async {
        let (controller, presenter, defaults) = make(state: .done)
        controller.show(.screenRecording)
        controller.close()
        #expect(defaults.string(forKey: OnboardingState.key) == "done")
        #expect(presenter.closes == 1)
        #expect(!controller.isOpen)
    }

    @Test func showSavesStartedOnlyWhenTheKeyIsAbsent() async {
        let (controller, _, defaults) = make(state: .done)
        controller.show(.screenRecording)
        #expect(defaults.string(forKey: OnboardingState.key) == "done")
        controller.close()
    }

    @Test func aSecondShowPresentsAgainAndKeepsOneOpenWindow() async {
        let (controller, presenter, _) = make()
        controller.show(.screenRecording)
        #expect(await waitUntil { controller.model.screenRecordingRead != nil })
        controller.show(.microphone)
        #expect(presenter.presents == 2)
        #expect(controller.isOpen)
        #expect(controller.model.focus == .microphone)
        #expect(controller.model.screenRecordingRead != nil, "a show while open does not restart the model")
        controller.close()
    }

    @Test func aShowAfterCloseRestartsThePolls() async {
        let spawns = ReadCount()
        let (controller, _, _) = make(spawns: spawns)
        controller.show(.screenRecording)
        #expect(await waitUntil { spawns.count >= 1 })
        controller.close()
        let before = spawns.count
        controller.show(.screenRecording)
        #expect(await waitUntil { spawns.count > before })
        #expect(controller.isOpen)
        controller.close()
    }

    @Test func anUnknownSavedValueIsTreatedAsAbsent() async {
        let (controller, presenter, defaults) = make(read: "denied")
        defaults.set("bogus", forKey: OnboardingState.key)
        await controller.launchCheck()
        #expect(presenter.presents == 1)
        #expect(defaults.string(forKey: OnboardingState.key) == "started")
        controller.close()
    }

    // The mic consent prompt hands focus back to the app that was in front
    // (V4), so a finished Turn on microphone brings the window forward again.
    @Test func turnOnMicBringsTheOpenWindowForwardWhenItFinishes() async {
        let micDaemon = FakeMicDaemon()
        micDaemon.holdSet = true
        let (controller, presenter, _) = make(read: "authorized", micDaemon: micDaemon)
        controller.show(.microphone)
        #expect(await waitUntil { controller.model.canTurnOnMic })
        let turnOn = Task { await controller.turnOnMic() }
        #expect(await waitUntil { micDaemon.log.contains("set(true)") })
        #expect(presenter.presents == 1, "not while the mic operation is still running")
        micDaemon.release()
        await turnOn.value
        #expect(presenter.presents == 2)
        controller.close()
    }

    // A turn-on that outlives a close must not show the window while a new
    // open waits for the mic step.
    @Test func aTurnOnFinishingDuringAWaitDoesNotPresent() async {
        let micDaemon = FakeMicDaemon()
        micDaemon.holdSet = true
        let clock = FakeClock()
        let sleeper = SteppedSleep(clock: clock)
        let ready = Ready()
        let (controller, presenter, _) = make(
            state: .started, read: "authorized", micDaemon: micDaemon,
            now: { clock.now }, sleep: { await sleeper.sleep($0) }, readiness: { ready.value })
        controller.show(.microphone)
        #expect(await waitUntil { controller.model.canTurnOnMic })
        let turnOn = Task { await controller.turnOnMic() }
        #expect(await waitUntil { micDaemon.log.contains("set(true)") })
        controller.close()
        let opening = Task { await controller.resume() }
        await sleeper.untilParked(1)
        micDaemon.release()
        await turnOn.value
        #expect(presenter.presents == 1, "the turn-on presented during the wait")
        ready.value = true
        sleeper.step()
        await opening.value
        #expect(presenter.presents == 2)
        controller.model.stop()
    }

    @Test func turnOnMicAfterCloseLeavesTheWindowClosed() async {
        let micDaemon = FakeMicDaemon()
        micDaemon.holdSet = true
        let (controller, presenter, _) = make(read: "authorized", micDaemon: micDaemon)
        controller.show(.microphone)
        #expect(await waitUntil { controller.model.canTurnOnMic })
        let turnOn = Task { await controller.turnOnMic() }
        #expect(await waitUntil { micDaemon.log.contains("set(true)") })
        controller.close()
        micDaemon.release()
        await turnOn.value
        #expect(presenter.presents == 1)
        #expect(!controller.isOpen)
    }

    // Codex P2: a later off from Settings outdates the saved success.
    @Test func turningTheMicOffInSettingsUndoesSavedOnForTheResume() async {
        let (controller, _, _) = make(state: .started, read: "authorized")
        controller.show(.microphone)
        #expect(await waitUntil { controller.model.canTurnOnMic })
        await controller.turnOnMic()
        #expect(controller.model.micStep == .savedOn)
        controller.close()
        await controller.model.mic.setEnabled(false)
        await controller.resume()
        #expect(controller.model.micStep == .ready)
        controller.close()
    }

    // Any send after the success outdates it, even an on that was rejected.
    @Test func aRejectedOnAfterASettingsOffDoesNotRestoreSavedOn() async {
        let micDaemon = FakeMicDaemon()
        let (controller, _, _) = make(state: .started, read: "authorized", micDaemon: micDaemon)
        controller.show(.microphone)
        #expect(await waitUntil { controller.model.canTurnOnMic })
        await controller.turnOnMic()
        #expect(controller.model.micStep == .savedOn)
        await controller.model.mic.setEnabled(false)
        micDaemon.setError = IPCError.notConnected
        await controller.model.mic.setEnabled(true)
        #expect(controller.model.micStep != .savedOn)
        controller.close()
    }

    // The window opens on the read the controller already has, so it never
    // shows "can't check" first.
    @Test(arguments: [(OnboardingState?.none, "denied"), (.started, "authorized")])
    func theWindowOpensWithTheControllersRead(state: OnboardingState?, read: String) async {
        let (controller, presenter, _) = make(state: state, read: read)
        await controller.launchCheck()
        let expected = HelperPermission(helperOutput: read)
        #expect(presenter.presents == 1)
        #expect(controller.model.screenRecordingRead == expected)
        controller.close()
    }

    @Test func resumeOpensWithItsOwnRead() async {
        let (controller, _, _) = make(state: .started, read: "authorized")
        await controller.resume()
        #expect(controller.model.screenRecordingRead == .authorized)
        controller.close()
    }

    @Test(arguments: [("denied", OnboardingStep.screenRecording), ("authorized", .microphone)])
    func resumeOpensAtTheStepAFreshReadPicks(read: String, expected: OnboardingStep) async {
        let spawns = ReadCount()
        let (controller, presenter, _) = make(state: .started, read: read, spawns: spawns)
        await controller.resume()
        // The authorized row proves resume reads for itself: focus comes from
        // that read, and without it focus stays at Screen Recording.
        #expect(spawns.count >= 1)
        #expect(presenter.presents == 1)
        #expect(controller.model.focus == expected)
        controller.close()
    }

    // MARK: - CHR-184 pages

    @Test func aFirstOpenWithNoKeyStartsAtWelcome() async {
        let (controller, _, _) = make(read: "denied")
        await controller.launchCheck()
        #expect(controller.page == .welcome)
        controller.close()
    }

    @Test func anUnknownSavedValueStartsAtWelcome() async {
        let (controller, _, defaults) = make(read: "denied")
        defaults.set("bogus", forKey: OnboardingState.key)
        await controller.launchCheck()
        #expect(controller.page == .welcome)
        controller.close()
    }

    @Test func continueShowsTheStepsAtScreenRecording() async {
        let (controller, _, _) = make(read: "denied")
        await controller.launchCheck()
        controller.continueToSteps()
        #expect(controller.page == .steps)
        #expect(controller.model.focus == .screenRecording)
        controller.close()
    }

    @Test func aStartedLaunchOpensAtTheSteps() async {
        let (controller, _, _) = make(state: .started, read: "denied")
        await controller.launchCheck()
        #expect(controller.page == .steps)
        controller.close()
    }

    @Test func fixOpensAtTheStepsWithAnyKey() async {
        for state in [nil, OnboardingState.started, .done] {
            let (controller, _, _) = make(state: state)
            controller.show(.screenRecording)
            #expect(controller.page == .steps)
            controller.close()
        }
    }

    @Test func theFinishRowOpensAtTheSteps() async {
        let (controller, _, _) = make(read: "denied")
        await controller.launchCheck()
        #expect(controller.page == .welcome)
        await controller.resume()
        #expect(controller.page == .steps)
        controller.close()
    }

    @Test func aFixDuringWelcomeShowsTheSteps() async {
        let (controller, presenter, _) = make(read: "denied")
        await controller.launchCheck()
        #expect(controller.page == .welcome)
        controller.show(.screenRecording)
        #expect(controller.page == .steps)
        #expect(presenter.presents == 2)
        controller.close()
    }

    @Test func finishSavesDoneAndShowsClosing() async {
        let (controller, presenter, defaults) = make()
        controller.show(.screenRecording)
        controller.finish()
        #expect(defaults.string(forKey: OnboardingState.key) == "done")
        #expect(controller.page == .closing)
        #expect(presenter.closes == 0)
        #expect(controller.isOpen)
        controller.close()
    }

    @Test func closingAtWelcomeKeepsStarted() async {
        let (controller, _, defaults) = make(read: "denied")
        await controller.launchCheck()
        controller.close()
        #expect(defaults.string(forKey: OnboardingState.key) == "started")
    }

    @Test func closingAtClosingKeepsDone() async {
        let (controller, _, defaults) = make()
        controller.show(.screenRecording)
        controller.finish()
        controller.close()
        #expect(defaults.string(forKey: OnboardingState.key) == "done")
        #expect(!controller.isOpen)
    }

    @Test func aReopenAfterClosingAtClosingShowsTheSteps() async {
        let (controller, _, _) = make()
        controller.show(.screenRecording)
        controller.finish()
        controller.close()
        controller.show(.screenRecording)
        #expect(controller.page == .steps)
        controller.close()
    }

    @Test func contentHeightGoesToThePresenter() {
        let (controller, presenter, _) = make()
        controller.contentHeightChanged(412)
        #expect(presenter.fits == [412])
    }
}
