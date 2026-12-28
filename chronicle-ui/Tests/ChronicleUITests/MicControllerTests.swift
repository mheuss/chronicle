import Foundation
import Testing
@testable import ChronicleUI

@MainActor
final class FakeMicDaemon: MicDaemonClient {
    var log: [String] = []
    var lastStatus: StatusResponse?
    var replies: [SetMicEnabledResponse] = []
    var statuses: [StatusResponse] = []
    var setError: Error?
    var statusDelay: Duration = .zero
    var failStatus = false
    /// Written to `lastStatus` just after each read returns, the way the
    /// connection's heartbeat can land between a read and the next step.
    var heartbeat: StatusResponse?
    var holdSet = false
    var holdStatus = false
    /// Tests call `statusReply` by hand to stand for a Status reply.
    var onStatusReply: (@MainActor (MicState?) -> Void)?
    func statusReply(_ micState: MicState = .on) { onStatusReply?(micState) }
    var sets: [String] { log.filter { $0.hasPrefix("set") } }
    private var gate: CheckedContinuation<Void, Never>?
    private var statusGate: CheckedContinuation<Void, Never>?

    func setMicEnabled(_ enabled: Bool) async throws -> SetMicEnabledResponse {
        log.append("set(\(enabled))")
        if holdSet && gate == nil { await withCheckedContinuation { gate = $0 } }
        if let setError { throw setError }
        return replies.isEmpty
            ? SetMicEnabledResponse(type: "set_mic_enabled", ok: true, state: enabled ? .on : .off, pending: false)
            : replies.removeFirst()
    }

    func requestStatus() async throws -> StatusResponse {
        log.append("status")
        if holdStatus && statusGate == nil { await withCheckedContinuation { statusGate = $0 } }
        if failStatus { throw IPCError.notConnected }
        if statusDelay > .zero { try? await Task.sleep(for: statusDelay) }
        if !statuses.isEmpty { lastStatus = statuses.count > 1 ? statuses.removeFirst() : statuses[0] }
        guard let read = lastStatus else { throw IPCError.notConnected }
        if let heartbeat { lastStatus = heartbeat }
        return read
    }

    func release() { gate?.resume(); gate = nil; holdSet = false }
    func releaseStatus() { statusGate?.resume(); statusGate = nil; holdStatus = false }
}

@MainActor
final class FakeInput {
    var answer: InputDeviceCheck
    private(set) var reads = 0
    init(_ answer: InputDeviceCheck = .present) { self.answer = answer }
    func read() -> InputDeviceCheck { reads += 1; return answer }
}

actor CallCounter {
    private(set) var count = 0
    func bump() { count += 1 }
}

@MainActor
private func controller(_ daemon: FakeMicDaemon, reads: [String?] = ["authorized"],
                        granted: Bool = true, requests: CallCounter = CallCounter(),
                        input: FakeInput = FakeInput(), pollLimit: Int = 5) -> MicController {
    let script = HelperReads(reads)
    let mic = MicrophonePermission(
        readHelper: { await script.next() },
        requestAccess: { await requests.bump(); return granted })
    return MicController(daemon: daemon, permission: mic, inputDevice: { input.read() },
                         pollInterval: .milliseconds(20), pollLimit: pollLimit)
}

private let noDeviceReply = SetMicEnabledResponse(
    type: "set_mic_enabled", ok: false, state: .noDevice, pending: false)

/// Yields until `condition` holds, a bounded number of times, so a regression
/// fails the test instead of spinning forever.
@MainActor
private func eventually(_ condition: () -> Bool) async -> Bool {
    for _ in 0..<10_000 {
        if condition() { return true }
        await Task.yield()
    }
    return condition()
}

/// Starts `body` in a main-actor task and returns once that task has begun.
/// When `body` does not leave the main actor before its first suspension, it
/// has by then run up to that suspension, such as the controller's enqueue.
@MainActor
private func started(sourceLocation: SourceLocation = #_sourceLocation,
                     _ body: @escaping @MainActor () async -> Void) async -> Task<Void, Never> {
    var running = false
    let task = Task { running = true; await body() }
    #expect(await waitUntil { running }, sourceLocation: sourceLocation)
    return task
}

@Suite(.watchdog)
@MainActor
struct MicControllerTests {
    @Test func turningOnWhenAuthorizedSendsAndRefreshes() async {
        let daemon = FakeMicDaemon()
        daemon.statuses = [statusWithMic(.on)]
        let mic = controller(daemon)
        await mic.setEnabled(true)
        #expect(daemon.log == ["set(true)", "status"])
        #expect(mic.mark == .none)
    }

    @Test func turningOnWhenUndeterminedAsksFirstThenSends() async {
        let daemon = FakeMicDaemon()
        daemon.statuses = [statusWithMic(.on)]
        let requests = CallCounter()
        let mic = controller(daemon, reads: ["not_determined", "authorized"], requests: requests)
        await mic.setEnabled(true)
        #expect(await requests.count == 1)
        #expect(daemon.log == ["set(true)", "status"])
    }

    @Test func turningOnWithNoDeviceNeverAsksOrSends() async {
        let daemon = FakeMicDaemon()
        let requests = CallCounter()
        let mic = controller(daemon, reads: ["not_determined"], requests: requests, input: FakeInput(.absent))
        let confirmed = await mic.setEnabled(true)
        #expect(!confirmed)
        #expect(await requests.count == 0)
        #expect(daemon.log.isEmpty)
        #expect(mic.mark == .noDevice)
    }

    @Test func turningOnWithAnUnreadableDeviceAsksAndSends() async {
        let daemon = FakeMicDaemon()
        daemon.statuses = [statusWithMic(.on)]
        let requests = CallCounter()
        let mic = controller(daemon, reads: ["not_determined", "authorized"], requests: requests,
                             input: FakeInput(.unreadable))
        let confirmed = await mic.setEnabled(true)
        #expect(confirmed)
        #expect(await requests.count == 1)
        #expect(daemon.sets == ["set(true)"])
    }

    @Test func turningOnWhenAuthorizedLetsTheDaemonAnswerNoDevice() async {
        let daemon = FakeMicDaemon()
        daemon.replies = [noDeviceReply]
        daemon.statuses = [statusWithMic(.off)]
        let input = FakeInput(.absent)
        let mic = controller(daemon, input: input)
        let confirmed = await mic.setEnabled(true)
        #expect(!confirmed)
        #expect(daemon.sets == ["set(true)"])
        #expect(input.reads == 0)
        #expect(mic.mark == .noDevice)
    }

    @Test(arguments: [MicState.on, .noDevice])
    func aNewerStatusReadDuringTheToggleLeavesNoMark(micState: MicState) async {
        let daemon = FakeMicDaemon()
        daemon.replies = [noDeviceReply]
        daemon.statuses = [statusWithMic(micState)]
        let mic = controller(daemon, input: FakeInput(.absent))
        let confirmed = await mic.setEnabled(true)
        #expect(!confirmed)
        #expect(mic.mark == .none)
    }

    @Test func turningOnWhileDeniedSkipsTheDeviceCheck() async {
        let input = FakeInput(.absent)
        let mic = controller(FakeMicDaemon(), reads: ["denied"], input: input)
        await mic.setEnabled(true)
        #expect(input.reads == 0)
        #expect(mic.mark == .none)
    }

    @Test func aStatusReplyClearsNoDeviceOnlyOnceADeviceIsPresent() async {
        let daemon = FakeMicDaemon()
        let input = FakeInput(.absent)
        let mic = controller(daemon, reads: ["not_determined"], input: input)
        await mic.setEnabled(true)
        for micState in [MicState.off, .error] {
            daemon.statusReply(micState)
            #expect(mic.mark == .noDevice)
        }
        input.answer = .unreadable
        daemon.statusReply(.off)
        #expect(mic.mark == .noDevice)
        input.answer = .present
        daemon.statusReply(.off)
        #expect(mic.mark == .none)
    }

    @Test(arguments: [MicState.on, .noDevice])
    func aStatusThatReplacesTheMessageClearsNoDevice(micState: MicState) async {
        let daemon = FakeMicDaemon()
        let mic = controller(daemon, reads: ["not_determined"], input: FakeInput(.absent))
        await mic.setEnabled(true)
        daemon.statusReply(micState)
        #expect(mic.mark == .none)
    }

    @Test(arguments: [MicState.off, .on, .noDevice])
    func aStatusReplyWhileTheToggleIsOutDoesNotDropItsMessage(micState: MicState) async {
        let daemon = FakeMicDaemon()
        daemon.replies = [noDeviceReply]
        daemon.statuses = [statusWithMic(.off)]
        daemon.holdSet = true
        // Long enough that load can't time out the held call.
        let mic = controller(daemon, input: FakeInput(.absent), pollLimit: 1_000)
        let toggle = Task { await mic.setEnabled(true) }
        #expect(await eventually { daemon.log == ["set(true)"] })
        daemon.statusReply(micState)
        #expect(mic.mark == .none)
        daemon.release()
        #expect(!(await toggle.value))
        #expect(mic.mark == .noDevice)
    }

    @Test func aStatusReplyJustAfterADaemonNoDeviceFollowsTheDevice() async {
        let daemon = FakeMicDaemon()
        daemon.replies = [noDeviceReply]
        daemon.statuses = [statusWithMic(.off)]
        let input = FakeInput(.absent)
        let mic = controller(daemon, input: input)
        await mic.setEnabled(true)
        daemon.statusReply(.off)
        #expect(mic.mark == .noDevice)
        input.answer = .present
        daemon.statusReply(.off)
        #expect(mic.mark == .none)
    }

    // Replies arrive in request order, so a toggle that got its reply can't
    // finish before a Status requested ahead of it. This toggle sends nothing,
    // so it can.
    @Test(arguments: [(MicState.off, MicOperationMark.noDevice), (.on, .none)])
    func aSlowStatusFromBeforeTheToggleFollowsTheSameRule(micState: MicState, mark: MicOperationMark) async {
        let daemon = FakeMicDaemon()
        daemon.statuses = [statusWithMic(micState)]
        daemon.holdStatus = true
        let mic = controller(daemon, reads: ["not_determined"], input: FakeInput(.absent))
        let slowStatus = Task {
            _ = try? await daemon.requestStatus()
            daemon.statusReply(micState)
        }
        #expect(await eventually { daemon.log == ["status"] })
        await mic.setEnabled(true)
        #expect(mic.mark == .noDevice)
        daemon.releaseStatus()
        await slowStatus.value
        #expect(daemon.sets.isEmpty)
        #expect(mic.mark == mark)
    }

    @Test func aRecheckWithAChangedPermissionKeepsNoDevice() async {
        let daemon = FakeMicDaemon()
        daemon.statuses = [statusWithMic(.off)]
        let input = FakeInput(.absent)
        let mic = controller(daemon, reads: ["not_determined", "authorized"], input: input)
        await mic.setEnabled(true)
        await mic.recheck()
        #expect(mic.permission.status == .authorized)
        #expect(mic.mark == .noDevice)
        input.answer = .present
        await mic.recheck()
        #expect(mic.mark == .none)
    }

    @Test func theNextToggleClearsNoDevice() async {
        let daemon = FakeMicDaemon()
        let mic = controller(daemon, reads: ["not_determined"], input: FakeInput(.absent))
        await mic.setEnabled(true)
        await mic.setEnabled(false)
        #expect(mic.mark == .none)
    }

    @Test func statusRepliesReadTheDeviceOnlyWhileTheMarkIsSet() async {
        let daemon = FakeMicDaemon()
        let input = FakeInput()
        let mic = controller(daemon, input: input)
        daemon.statusReply(.off)
        #expect(input.reads == 0)
        #expect(mic.mark == .none)
    }

    @Test func dontAllowSendsNothing() async {
        let daemon = FakeMicDaemon()
        let requests = CallCounter()
        let mic = controller(daemon, reads: ["not_determined", "denied"], granted: false, requests: requests)
        let confirmed = await mic.setEnabled(true)
        #expect(!confirmed)
        #expect(await requests.count == 1)
        #expect(daemon.log.isEmpty)
    }

    @Test func turningOnWhileDeniedSendsNothing() async {
        let daemon = FakeMicDaemon()
        let mic = controller(daemon, reads: ["denied"])
        let confirmed = await mic.setEnabled(true)
        #expect(!confirmed)
        #expect(daemon.log.isEmpty)
    }

    @Test func turningOnAfterAFailedReadSendsNothing() async {
        let daemon = FakeMicDaemon()
        let mic = controller(daemon, reads: ["authorized", nil])
        await mic.permission.refresh()
        #expect(mic.permission.status == .authorized)
        await mic.setEnabled(true)
        #expect(daemon.log.isEmpty)
    }

    @Test func turningOffSendsFalse() async {
        let daemon = FakeMicDaemon()
        daemon.statuses = [statusWithMic(.off)]
        let mic = controller(daemon, reads: ["denied"])
        let confirmed = await mic.setEnabled(false)
        #expect(confirmed)
        #expect(daemon.log == ["set(false)", "status"])
    }

    @Test func rejectedReplyMarksRejected() async {
        let daemon = FakeMicDaemon()
        daemon.statuses = [statusWithMic(.off)]
        daemon.replies = [SetMicEnabledResponse(type: "set_mic_enabled", ok: false, state: .error, pending: false)]
        let mic = controller(daemon)
        let confirmed = await mic.setEnabled(true)
        #expect(!confirmed)
        #expect(mic.mark == .rejected)
    }

    @Test func aNoDeviceReplyToAnOffMarksRejected() async {
        let daemon = FakeMicDaemon()
        daemon.statuses = [statusWithMic(.off)]
        daemon.replies = [noDeviceReply]
        let mic = controller(daemon)
        let confirmed = await mic.setEnabled(false)
        #expect(!confirmed)
        #expect(mic.mark == .rejected)
    }

    @Test func transportErrorMarksRejected() async {
        let daemon = FakeMicDaemon()
        daemon.statuses = [statusWithMic(.off)]
        daemon.setError = IPCError.connectionClosed
        let mic = controller(daemon)
        let confirmed = await mic.setEnabled(true)
        #expect(!confirmed)
        #expect(mic.mark == .rejected)
        #expect(daemon.log == ["set(true)", "status"])
    }

    @Test func pendingReplyPollsUntilTheStateMatches() async {
        let daemon = FakeMicDaemon()
        daemon.replies = [SetMicEnabledResponse(type: "set_mic_enabled", ok: false, state: .off, pending: true)]
        daemon.statuses = [statusWithMic(.off), statusWithMic(.on)]
        let mic = controller(daemon, pollLimit: 50)
        let confirmed = await mic.setEnabled(true)
        #expect(confirmed)
        #expect(mic.mark == .none)
        #expect(daemon.log == ["set(true)", "status", "status"])
    }

    @Test func pendingReplyThatNeverMatchesIsUnconfirmed() async {
        let daemon = FakeMicDaemon()
        daemon.replies = [SetMicEnabledResponse(type: "set_mic_enabled", ok: false, state: .off, pending: true)]
        daemon.statuses = [statusWithMic(.off)]
        let mic = controller(daemon, pollLimit: 10)
        let confirmed = await mic.setEnabled(true)
        #expect(!confirmed)
        #expect(mic.mark == .unconfirmed)
        #expect(daemon.log.first == "set(true)")
        #expect(daemon.log.filter { $0 == "status" }.count >= 2)
    }

    @Test func pendingPollStopsAtTheDeadlineEvenWhenStatusIsSlow() async {
        let daemon = FakeMicDaemon()
        daemon.replies = [SetMicEnabledResponse(type: "set_mic_enabled", ok: false, state: .off, pending: true)]
        daemon.statuses = [statusWithMic(.off)]
        // One reply takes longer than the whole 100 ms deadline.
        daemon.statusDelay = .milliseconds(150)
        let mic = controller(daemon)
        await mic.setEnabled(true)
        #expect(mic.mark == .unconfirmed)
        #expect(daemon.log == ["set(true)", "status"])
    }

    @Test(arguments: ["denied", "restricted", "not_determined"])
    func recheckTurnsOffARevokedMicExactlyOnce(read: String) async {
        let daemon = FakeMicDaemon()
        daemon.statuses = [statusWithMic(.on), statusWithMic(.off)]
        let mic = controller(daemon, reads: [read])
        await mic.recheck()
        #expect(daemon.log == ["status", "set(false)", "status"])
    }

    @Test func recheckClearsIntentWhilePaused() async {
        // Pause stops the mic but keeps the saved intent. A revoke seen during
        // the pause must clear it, or a re-grant before Resume restarts the mic.
        let daemon = FakeMicDaemon()
        daemon.statuses = [statusWithMic(.off, paused: true)]
        let mic = controller(daemon, reads: ["denied"])
        await mic.recheck()
        #expect(daemon.log == ["status", "set(false)", "status"])
    }

    @Test(arguments: ["authorized", nil] as [String?])
    func recheckLeavesTheMicAlone(read: String?) async {
        let daemon = FakeMicDaemon()
        daemon.statuses = [statusWithMic(.on)]
        let mic = controller(daemon, reads: [read])
        await mic.recheck()
        #expect(daemon.log == ["status"])
    }

    @Test func recheckNeverTurnsTheMicOn() async {
        let daemon = FakeMicDaemon()
        daemon.statuses = [statusWithMic(.permissionDenied)]
        let mic = controller(daemon)
        await mic.recheck()
        #expect(daemon.log == ["status"])
    }

    @Test func recheckClearsTheMarkWhenTheStateChanges() async {
        let daemon = FakeMicDaemon()
        daemon.statuses = [statusWithMic(.off)]
        daemon.replies = [SetMicEnabledResponse(type: "set_mic_enabled", ok: false, state: .error, pending: false)]
        let mic = controller(daemon)
        await mic.setEnabled(true)
        #expect(mic.mark == .rejected)
        daemon.statuses = [statusWithMic(.on)]
        await mic.recheck()
        #expect(mic.mark == .none)
    }

    @Test func recheckClearsTheMarkWhenPermissionChanges() async {
        // A rejected toggle, then a revoke, all with the mic off. The old
        // "Couldn't change" caption must not survive onto the next grant.
        let daemon = FakeMicDaemon()
        daemon.statuses = [statusWithMic(.off)]
        daemon.replies = [SetMicEnabledResponse(type: "set_mic_enabled", ok: false, state: .error, pending: false)]
        let mic = controller(daemon, reads: ["authorized", "denied"])
        await mic.setEnabled(true)
        #expect(mic.mark == .rejected)
        await mic.recheck()
        #expect(mic.mark == .none)
    }

    @Test func recheckYieldsToAUserToggleThatCameAfterIt() async {
        let daemon = FakeMicDaemon()
        daemon.statuses = [statusWithMic(.on)]
        daemon.holdSet = true
        let mic = controller(daemon, reads: ["denied"], pollLimit: 500)
        // A held off-toggle occupies the queue. A re-check is triggered, then
        // the user toggles again before the re-check runs.
        let first = Task { await mic.setEnabled(false) }
        #expect(await waitUntil { !daemon.log.isEmpty })
        let check = await started { await mic.recheck() }
        let second = await started { await mic.setEnabled(false) }
        daemon.release()
        await first.value; await check.value; await second.value
        // The re-check saw a newer user action, so it sent nothing of its own.
        #expect(daemon.log.filter { $0.hasPrefix("set") } == ["set(false)", "set(false)"])
    }

    @Test func overlappingRechecksCoalesce() async {
        let daemon = FakeMicDaemon()
        daemon.statuses = [statusWithMic(.off)]
        daemon.holdSet = true
        let mic = controller(daemon, pollLimit: 500)
        let toggle = Task { await mic.setEnabled(false) }
        #expect(await waitUntil { !daemon.log.isEmpty })
        let a = await started { await mic.recheck() }
        let b = await started { await mic.recheck() }
        daemon.release()
        await toggle.value; await a.value; await b.value
        // One status from the toggle, one from the single coalesced re-check.
        #expect(daemon.log.filter { $0 == "status" }.count == 2)
    }

    @Test func pendingReplyToTurningOffPollsForOff() async {
        let daemon = FakeMicDaemon()
        daemon.replies = [SetMicEnabledResponse(type: "set_mic_enabled", ok: false, state: .on, pending: true)]
        daemon.statuses = [statusWithMic(.on), statusWithMic(.off)]
        let mic = controller(daemon, pollLimit: 50)
        await mic.setEnabled(false)
        #expect(mic.mark == .none)
        #expect(daemon.log == ["set(false)", "status", "status"])
    }

    @Test func recheckSendFailureLeavesNoMark() async {
        // A fresh install re-checks with permission not determined. The daemon
        // refuses set_mic_enabled until its mic is ready. The user never
        // touched the toggle, so the row must not say a change failed.
        let daemon = FakeMicDaemon()
        daemon.statuses = [statusWithMic(.off)]
        daemon.replies = [SetMicEnabledResponse(type: "set_mic_enabled", ok: false, state: .error, pending: false)]
        let mic = controller(daemon, reads: ["not_determined"])
        await mic.recheck()
        #expect(daemon.log.contains("set(false)"))
        #expect(mic.mark == .none)
        daemon.setError = IPCError.notConnected
        await mic.recheck()
        #expect(mic.mark == .none)
    }

    @Test func unconfirmedMarkClearsOnceTheStateArrives() async {
        let daemon = FakeMicDaemon()
        daemon.replies = [SetMicEnabledResponse(type: "set_mic_enabled", ok: false, state: .off, pending: true)]
        daemon.statuses = [statusWithMic(.off)]
        let mic = controller(daemon)
        await mic.setEnabled(true)
        #expect(mic.mark == .unconfirmed)
        // The heartbeat sees the mic come on before the next re-check runs.
        daemon.statuses = [statusWithMic(.on)]
        _ = try? await daemon.requestStatus()
        await mic.recheck()
        #expect(mic.mark == .none)
    }

    @Test func unconfirmedMarkBaselineIsThePollsOwnRead() async {
        // The mic comes on just after the poll's last read, and the heartbeat
        // sees it. The mark must still clear on the next re-check.
        let daemon = FakeMicDaemon()
        daemon.replies = [SetMicEnabledResponse(type: "set_mic_enabled", ok: false, state: .off, pending: true)]
        daemon.statuses = [statusWithMic(.off)]
        daemon.heartbeat = statusWithMic(.on)
        let mic = controller(daemon, pollLimit: 2)
        await mic.setEnabled(true)
        #expect(mic.mark == .unconfirmed)
        daemon.heartbeat = nil
        daemon.statuses = [statusWithMic(.on)]
        await mic.recheck()
        #expect(mic.mark == .none)
    }

    @Test func unavailablePermissionReadDoesNotClearTheMark() async {
        let daemon = FakeMicDaemon()
        daemon.statuses = [statusWithMic(.off)]
        daemon.replies = [SetMicEnabledResponse(type: "set_mic_enabled", ok: false, state: .error, pending: false)]
        let mic = controller(daemon, reads: ["authorized", nil])
        await mic.setEnabled(true)
        #expect(mic.mark == .rejected)
        await mic.recheck()
        #expect(mic.mark == .rejected)
    }

    @Test func failedStatusReadDoesNotClearTheMark() async {
        let daemon = FakeMicDaemon()
        daemon.statuses = [statusWithMic(.off)]
        daemon.replies = [SetMicEnabledResponse(type: "set_mic_enabled", ok: false, state: .error, pending: false)]
        let mic = controller(daemon)
        await mic.setEnabled(true)
        #expect(mic.mark == .rejected)
        daemon.failStatus = true
        await mic.recheck()
        #expect(mic.mark == .rejected)
    }

    @Test func isBusyCoversARunningOperation() async {
        let daemon = FakeMicDaemon()
        daemon.statuses = [statusWithMic(.off)]
        daemon.holdSet = true
        let mic = controller(daemon, pollLimit: 500)
        #expect(!mic.isBusy)
        let toggle = Task { await mic.setEnabled(false) }
        #expect(await eventually { !daemon.log.isEmpty })
        #expect(mic.isBusy)
        daemon.release()
        await toggle.value
        #expect(!mic.isBusy)
    }

    @Test func recheckTriggeredWhileOneRunsQueuesAnother() async {
        let daemon = FakeMicDaemon()
        daemon.statuses = [statusWithMic(.on)]
        daemon.holdSet = true
        let mic = controller(daemon, reads: ["denied"], pollLimit: 500)
        let running = Task { await mic.recheck() }
        #expect(await waitUntil { daemon.log.contains("set(false)") })
        // The first re-check is past its start, so this one must not merge.
        let next = await started { await mic.recheck() }
        daemon.release()
        await running.value; await next.value
        #expect(daemon.log.filter { $0 == "set(false)" }.count == 2)
    }

    @Test func allowThenAFreshReadThatIsNotAuthorizedMarksRejected() async {
        let daemon = FakeMicDaemon()
        let mic = controller(daemon, reads: ["not_determined", "not_determined"], granted: true)
        let confirmed = await mic.setEnabled(true)
        #expect(!confirmed)
        #expect(daemon.log == ["status"])
        #expect(mic.mark == .rejected)
    }

    @Test func rejectedAfterAllowSurvivesARecheckThatFindsNoChange() async {
        let daemon = FakeMicDaemon()
        daemon.statuses = [statusWithMic(.off)]
        let mic = controller(daemon, reads: ["not_determined", "not_determined", "not_determined"], granted: true)
        await mic.setEnabled(true)
        await mic.recheck()
        #expect(mic.mark == .rejected)
    }

    @Test func rejectedAfterAllowWithAFailedBaselineReadSurvivesAnUnchangedRecheck() async {
        let daemon = FakeMicDaemon()
        daemon.failStatus = true
        let mic = controller(daemon, reads: ["not_determined"], granted: true)
        await mic.setEnabled(true)
        #expect(mic.mark == .rejected)
        daemon.failStatus = false
        daemon.statuses = [statusWithMic(.off)]
        await mic.recheck()
        #expect(mic.mark == .rejected)
        // The adopted baseline still lets a later move clear the mark.
        daemon.statuses = [statusWithMic(.on)]
        await mic.recheck()
        #expect(mic.mark == .none)
    }

    @Test func rejectedAfterAllowWithAStalledBaselineReadSurvivesAnUnchangedRecheck() async {
        let daemon = FakeMicDaemon()
        daemon.holdStatus = true
        let mic = controller(daemon, reads: ["not_determined"], granted: true)
        // A re-check's read stalls and stays outstanding past its budget.
        await mic.recheck()
        await mic.setEnabled(true)
        #expect(mic.mark == .rejected)
        daemon.statuses = [statusWithMic(.off)]
        daemon.releaseStatus()
        for _ in 0..<50 { await Task.yield() }
        await mic.recheck()
        // The first re-check's held revoke off goes out when the stall ends.
        // The second "status" after it is the re-check's answered read.
        #expect(daemon.log == ["status", "set(false)", "status", "set(false)", "status"])
        #expect(mic.mark == .rejected)
    }

    @Test func rejectedReplyWithAFailedFollowUpReadSurvivesAnUnchangedRecheck() async {
        let daemon = FakeMicDaemon()
        daemon.replies = [SetMicEnabledResponse(type: "set_mic_enabled", ok: false, state: .error, pending: false)]
        daemon.failStatus = true
        let mic = controller(daemon)
        await mic.setEnabled(true)
        #expect(mic.mark == .rejected)
        daemon.failStatus = false
        daemon.statuses = [statusWithMic(.off)]
        await mic.recheck()
        #expect(mic.mark == .rejected)
    }

    @Test func anOffRefusedBehindAStalledReadIsSentWhenItFinishes() async {
        let daemon = FakeMicDaemon()
        daemon.holdStatus = true
        let mic = controller(daemon)
        await mic.recheck()
        await mic.setEnabled(false)
        #expect(daemon.log == ["status"])
        #expect(mic.mark == .unconfirmed)
        daemon.statuses = [statusWithMic(.off)]
        daemon.releaseStatus()
        #expect(await eventually { daemon.log.contains("set(false)") })
        #expect(daemon.log == ["status", "set(false)"])
    }

    @Test func aRevokeOffRefusedBehindAStalledReadIsSentWhenItFinishes() async {
        let daemon = FakeMicDaemon()
        daemon.holdStatus = true
        let mic = controller(daemon, reads: ["denied"])
        await mic.recheck()
        #expect(daemon.log == ["status"])
        daemon.statuses = [statusWithMic(.off)]
        daemon.releaseStatus()
        #expect(await eventually { daemon.log.contains("set(false)") })
        #expect(daemon.log == ["status", "set(false)"])
    }

    @Test func aRefusedOnToggleKeepsAHeldOff() async {
        let daemon = FakeMicDaemon()
        daemon.holdStatus = true
        let mic = controller(daemon)
        await mic.recheck()
        await mic.setEnabled(false)
        await mic.setEnabled(true)
        #expect(mic.mark == .unconfirmed)
        daemon.statuses = [statusWithMic(.off)]
        daemon.releaseStatus()
        #expect(await eventually { daemon.log.contains("set(false)") })
        #expect(daemon.log == ["status", "set(false)"])
    }

    @Test func anOnToggleThatSendsNothingKeepsAHeldOff() async {
        let daemon = FakeMicDaemon()
        daemon.holdStatus = true
        let mic = controller(daemon, reads: ["not_determined"], granted: false)
        await mic.recheck()
        await mic.setEnabled(true)
        #expect(daemon.log == ["status"])
        daemon.statuses = [statusWithMic(.off)]
        daemon.releaseStatus()
        #expect(await eventually { daemon.log.contains("set(false)") })
        #expect(daemon.log == ["status", "set(false)"])
    }

    @Test func anOffRefusedBehindAStalledOnIsSentWhenTheOnFinishes() async {
        let daemon = FakeMicDaemon()
        daemon.holdSet = true
        let mic = controller(daemon)
        await mic.setEnabled(true)
        #expect(mic.mark == .unconfirmed)
        await mic.setEnabled(false)
        #expect(daemon.log == ["set(true)"])
        daemon.release()
        #expect(await eventually { daemon.log.contains("set(false)") })
        #expect(daemon.log == ["set(true)", "set(false)"])
    }

    @Test func aStatusReadThatNeverReturnsEndsThePollUnconfirmed() async {
        let daemon = FakeMicDaemon()
        daemon.replies = [SetMicEnabledResponse(type: "set_mic_enabled", ok: false, state: .off, pending: true)]
        daemon.holdStatus = true
        let mic = controller(daemon)
        await mic.setEnabled(true)
        #expect(mic.mark == .unconfirmed)
        #expect(!mic.isBusy)
        // Single-flight: the stalled read is the only one sent.
        #expect(daemon.log == ["set(true)", "status"])
        await mic.recheck()
        #expect(daemon.log == ["set(true)", "status"])
        daemon.statuses = [statusWithMic(.on)]
        daemon.releaseStatus()
        // Let the late reply land and free the single slot.
        for _ in 0..<50 { await Task.yield() }
        await mic.recheck()
        #expect(daemon.log == ["set(true)", "status", "status"])
        #expect(mic.mark == .none)
    }

    @Test func aSetThatNeverReturnsEndsUnconfirmedAndTheNextStatusSettlesIt() async {
        let daemon = FakeMicDaemon()
        daemon.holdSet = true
        let mic = controller(daemon)
        await mic.setEnabled(true)
        #expect(mic.mark == .unconfirmed)
        #expect(!mic.isBusy)
        #expect(daemon.log == ["set(true)"])
        // The late set lands after the deadline; its reply is dropped.
        daemon.statuses = [statusWithMic(.on)]
        daemon.release()
        await mic.recheck()
        #expect(daemon.log == ["set(true)", "status"])
        #expect(mic.mark == .none)
    }

    /// Lets tasks already started on the main actor finish.
    private func settle() async { for _ in 0..<50 { await Task.yield() } }

    @Test func anOffLostInFlightIsResentAfterAStatusReply() async {
        let daemon = FakeMicDaemon()
        daemon.setError = IPCError.connectionClosed
        let mic = controller(daemon)
        await mic.setEnabled(false)
        #expect(mic.mark == .unconfirmed)
        daemon.setError = nil
        await settle()
        #expect(daemon.sets == ["set(false)"])
        daemon.statusReply()
        #expect(await eventually { daemon.sets.count == 2 })
        #expect(daemon.sets == ["set(false)", "set(false)"])
        #expect(mic.mark == .unconfirmed)
    }

    @Test func aHeldOffWaitsOutALostConnection() async {
        let daemon = FakeMicDaemon()
        daemon.holdStatus = true
        daemon.failStatus = true
        let mic = controller(daemon)
        await mic.recheck()
        await mic.setEnabled(false)
        daemon.releaseStatus()
        await settle()
        #expect(daemon.sets == [])
        daemon.statusReply()
        #expect(await eventually { daemon.sets == ["set(false)"] })
        #expect(mic.mark == .unconfirmed)
    }

    @Test func aLaterOnDropsALostOff() async {
        let daemon = FakeMicDaemon()
        daemon.setError = IPCError.notConnected
        let mic = controller(daemon)
        await mic.setEnabled(false)
        daemon.setError = nil
        await mic.setEnabled(true)
        daemon.statusReply()
        await settle()
        #expect(daemon.sets == ["set(false)", "set(true)"])
        // Keeps the controller alive until here.
        #expect(!mic.isBusy)
    }

    @Test(arguments: [IPCError.notConnected, .writeFailed(errno: EPIPE)])
    func anOnThatNeverReachesTheDaemonKeepsALostOff(error: IPCError) async {
        let daemon = FakeMicDaemon()
        daemon.setError = IPCError.connectionClosed
        let mic = controller(daemon)
        await mic.setEnabled(false)
        daemon.setError = error
        await mic.setEnabled(true)
        #expect(mic.mark == .rejected)
        daemon.setError = nil
        daemon.statusReply()
        #expect(await eventually { daemon.sets.count == 3 })
        #expect(daemon.sets == ["set(false)", "set(true)", "set(false)"])
    }

    @Test func anOnLostInFlightDropsALostOff() async {
        let daemon = FakeMicDaemon()
        daemon.setError = IPCError.connectionClosed
        let mic = controller(daemon)
        await mic.setEnabled(false)
        await mic.setEnabled(true)
        daemon.setError = nil
        daemon.statusReply()
        await settle()
        #expect(daemon.sets == ["set(false)", "set(true)"])
        // Keeps the controller alive until here.
        #expect(!mic.isBusy)
    }

    @Test func aRefusedResendIsTriedAgainUntilAccepted() async {
        let daemon = FakeMicDaemon()
        daemon.setError = IPCError.replyTimedOut
        let mic = controller(daemon)
        await mic.setEnabled(false)
        daemon.setError = nil
        daemon.replies = [SetMicEnabledResponse(
            type: "set_mic_enabled", ok: false, state: .error, pending: false)]
        daemon.statusReply()
        #expect(await eventually { daemon.sets.count == 2 })
        await settle()
        #expect(daemon.sets.count == 2)
        daemon.statusReply()
        #expect(await eventually { daemon.sets.count == 3 })
        await settle()
        daemon.statusReply()
        await settle()
        #expect(daemon.sets.count == 3)
        #expect(mic.mark == .unconfirmed)
    }

    @Test(arguments: [IPCError.connectionClosed, .notConnected, .writeFailed(errno: EPIPE)])
    func aLostOnIsNotResent(error: IPCError) async {
        let daemon = FakeMicDaemon()
        daemon.setError = error
        let mic = controller(daemon)
        await mic.setEnabled(true)
        #expect(mic.mark == .rejected)
        daemon.setError = nil
        daemon.statusReply()
        await settle()
        #expect(daemon.sets == ["set(true)"])
        // Keeps the controller alive until here.
        #expect(!mic.isBusy)
    }

    @Test func aResendThatGetsNoReplyIsTriedAgain() async {
        let daemon = FakeMicDaemon()
        daemon.setError = IPCError.replyTimedOut
        let mic = controller(daemon)
        await mic.setEnabled(false)
        daemon.statusReply()
        #expect(await eventually { daemon.sets.count == 2 })
        await settle()
        daemon.setError = nil
        daemon.statusReply()
        #expect(await eventually { daemon.sets.count == 3 })
        await settle()
        daemon.statusReply()
        await settle()
        #expect(daemon.sets == ["set(false)", "set(false)", "set(false)"])
        // Keeps the controller alive until here.
        #expect(!mic.isBusy)
    }

    @Test func aPendingReplyToAResendEndsIt() async {
        let daemon = FakeMicDaemon()
        daemon.setError = IPCError.replyTimedOut
        let mic = controller(daemon)
        await mic.setEnabled(false)
        daemon.setError = nil
        daemon.replies = [SetMicEnabledResponse(
            type: "set_mic_enabled", ok: false, state: .on, pending: true)]
        daemon.statusReply()
        #expect(await eventually { daemon.sets.count == 2 })
        await settle()
        daemon.statusReply()
        await settle()
        #expect(daemon.sets == ["set(false)", "set(false)"])
        // Keeps the controller alive until here.
        #expect(!mic.isBusy)
    }

    @Test func aStatusReplyDoesNotSendAnOffHeldBehindAStalledCall() async {
        let daemon = FakeMicDaemon()
        daemon.holdSet = true
        let mic = controller(daemon)
        await mic.setEnabled(true)
        await mic.setEnabled(false)
        daemon.statusReply()
        await settle()
        #expect(daemon.sets == ["set(true)"])
        daemon.release()
        #expect(await eventually { daemon.sets == ["set(true)", "set(false)"] })
        // Keeps the controller alive until here.
        #expect(!mic.isBusy)
    }

    @Test func anOffTheDaemonAnswersWithAnErrorIsNotKept() async {
        let daemon = FakeMicDaemon()
        daemon.setError = IPCError.daemonError("no", code: .invalidRequest)
        let mic = controller(daemon)
        await mic.setEnabled(false)
        #expect(mic.mark == .rejected)
        daemon.setError = nil
        daemon.statusReply()
        await settle()
        #expect(daemon.sets == ["set(false)"])
        // Keeps the controller alive until here.
        #expect(!mic.isBusy)
    }

    @Test func aStatusShowingOffClearsTheMarkOfAResentOff() async {
        let daemon = FakeMicDaemon()
        daemon.setError = IPCError.connectionClosed
        let mic = controller(daemon)
        await mic.setEnabled(false)
        daemon.statusReply(.off)
        #expect(await eventually { daemon.sets.count == 2 })
        await settle()
        #expect(mic.mark == .unconfirmed, "the off is still kept")
        daemon.setError = nil
        daemon.statusReply(.on)
        #expect(await eventually { daemon.sets.count == 3 })
        await settle()
        daemon.statusReply(.on)
        #expect(mic.mark == .unconfirmed, "the mic is still on")
        daemon.statusReply(.off)
        #expect(mic.mark == .none)
    }

    @Test func aStatusShowingOffLeavesTheMarkOfANewerOn() async {
        let daemon = FakeMicDaemon()
        daemon.holdStatus = true
        let mic = controller(daemon)
        await mic.recheck()
        await mic.setEnabled(false)
        await mic.setEnabled(true)
        #expect(mic.mark == .unconfirmed)
        daemon.statuses = [statusWithMic(.off)]
        daemon.releaseStatus()
        #expect(await eventually { daemon.sets == ["set(false)"] })
        await settle()
        daemon.statusReply(.off)
        #expect(mic.mark == .unconfirmed)
    }

    @Test func aStatusShowingOffLeavesTheMarkWhileTheOffIsOut() async {
        let daemon = FakeMicDaemon()
        daemon.holdSet = true
        let mic = controller(daemon)
        await mic.setEnabled(false)
        #expect(mic.mark == .unconfirmed)
        daemon.statusReply(.off)
        #expect(mic.mark == .unconfirmed)
        daemon.release()
        await settle()
        daemon.statusReply(.off)
        #expect(mic.mark == .none)
    }

    @Test func aStatusShowingOffLeavesARejectedMark() async {
        let daemon = FakeMicDaemon()
        daemon.setError = IPCError.daemonError("no", code: .invalidRequest)
        let mic = controller(daemon)
        await mic.setEnabled(false)
        daemon.statusReply(.off)
        #expect(mic.mark == .rejected)
    }

    @Test func aRecheckLeavesTheMarkOfAKeptOff() async {
        let daemon = FakeMicDaemon()
        daemon.setError = IPCError.connectionClosed
        let mic = controller(daemon)
        await mic.setEnabled(false)
        daemon.statuses = [statusWithMic(.on)]
        await mic.recheck()
        #expect(mic.mark == .unconfirmed)
        daemon.setError = nil
        daemon.statusReply()
        #expect(await eventually { daemon.sets.count == 3 })
        await settle()
        await mic.recheck()
        #expect(mic.mark == .none)
    }

    @Test func aRecheckLeavesTheMarkOfAnOffBeingResent() async {
        let daemon = FakeMicDaemon()
        daemon.setError = IPCError.connectionClosed
        let mic = controller(daemon)
        await mic.setEnabled(false)
        daemon.setError = nil
        daemon.holdSet = true
        daemon.statuses = [statusWithMic(.on)]
        await mic.recheck()
        #expect(daemon.sets.count == 2)
        #expect(mic.mark == .unconfirmed)
        daemon.release()
        await settle()
        await mic.recheck()
        #expect(mic.mark == .none)
    }

    @Test func anOnDuringAResendIsRefused() async {
        let daemon = FakeMicDaemon()
        daemon.setError = IPCError.connectionClosed
        let mic = controller(daemon)
        await mic.setEnabled(false)
        daemon.setError = nil
        daemon.holdSet = true
        daemon.statusReply()
        #expect(await eventually { daemon.sets.count == 2 })
        await mic.setEnabled(true)
        #expect(mic.mark == .unconfirmed)
        daemon.release()
        await settle()
        #expect(daemon.sets == ["set(false)", "set(false)"])
    }

    @Test func aRecheckStillSettlesAnOnsMarkWhileAnOffIsKept() async {
        let daemon = FakeMicDaemon()
        daemon.holdStatus = true
        daemon.setError = IPCError.connectionClosed
        let mic = controller(daemon)
        await mic.recheck()
        await mic.setEnabled(false)
        await mic.setEnabled(true)
        #expect(mic.mark == .unconfirmed)
        daemon.statuses = [statusWithMic(.on)]
        daemon.releaseStatus()
        #expect(await eventually { daemon.sets.count == 1 })
        await settle()
        await mic.recheck()
        #expect(mic.mark == .none)
    }

    @Test func aRecheckStillSettlesARejectedOffWhileAnOffIsKept() async {
        let daemon = FakeMicDaemon()
        daemon.setError = IPCError.connectionClosed
        let mic = controller(daemon)
        await mic.setEnabled(false)
        daemon.setError = IPCError.daemonError("no", code: .invalidRequest)
        daemon.statuses = [statusWithMic(.on)]
        await mic.setEnabled(false)
        // The toggle's own read can be refused, so this one sets the baseline.
        await settle()
        await mic.recheck()
        #expect(mic.mark == .rejected)
        await settle()
        daemon.statuses = [statusWithMic(.off)]
        await mic.recheck()
        #expect(mic.mark == .none)
    }

    @Test func waitUntilIdleReturnsAtOnceWhenNothingRan() async {
        let mic = controller(FakeMicDaemon())
        await mic.waitUntilIdle()
        #expect(!mic.isBusy)
    }

    @Test func waitUntilIdleFollowsANewerQueuedOperation() async {
        let daemon = FakeMicDaemon()
        daemon.holdSet = true
        let reads = ReadCount()
        let gate = AsyncGate()
        let permission = MicrophonePermission(
            readHelper: {
                reads.bump()
                if reads.count == 2 { await gate.wait() }
                return "authorized"
            },
            requestAccess: { true })
        let mic = MicController(daemon: daemon, permission: permission, inputDevice: { .present },
                                pollInterval: .milliseconds(20), pollLimit: 500)
        Task { await mic.setEnabled(true) }
        #expect(await waitUntil { daemon.sets.count == 1 })
        var idle = false
        _ = await started { await mic.waitUntilIdle(); idle = true }
        _ = await started { await mic.recheck() }
        daemon.release()
        #expect(await waitUntil { reads.count == 2 })
        #expect(!idle, "returned when the toggle ended, before the recheck queued after it")
        await gate.open()
        #expect(await waitUntil { idle })
    }
}
