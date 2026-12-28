#if CHRONICLE_ASSISTANTS
import Testing
@testable import ChronicleUI

@Suite("Assistant approval gate", .timeLimit(.minutes(1)), .watchdog)
@MainActor
struct ApprovalGateTests {
    let daemon: FakeAssistantDaemon
    let approver: FakeApprover
    let gate: ApprovalGate

    init() {
        daemon = FakeAssistantDaemon()
        approver = FakeApprover()
        gate = ApprovalGate(daemon: daemon, approver: approver)
    }

    private static let thirtyDays = AssistantLimits(maxAgeDays: 30, screen: true, audio: true, allowLocked: false)

    private func isAdded(_ outcome: ApprovalGate.AddOutcome) -> Bool {
        if case .added = outcome { return true }
        return false
    }

    private func isCancelled(_ outcome: ApprovalGate.AddOutcome) -> Bool {
        if case .cancelled = outcome { return true }
        return false
    }

    enum Call: Sendable { case tighten, loosen, renew }

    /// Runs one change or renewal and reports whether it ended `.cancelled`.
    private func cancelledCall(_ call: Call) -> Task<Bool, Never> {
        let gate = gate
        return Task {
            switch call {
            case .tighten:
                let tighter = AssistantLimits(maxAgeDays: 7, screen: true, audio: true, allowLocked: false)
                return await gate.change(id: 3, to: tighter) == .cancelled
            case .loosen:
                return await gate.change(id: 3, to: .defaults) == .cancelled
            case .renew:
                return await gate.renew(id: 3) == .cancelled
            }
        }
    }

    @Test("an add is sent only after approval")
    func addSendsOnlyAfterApproval() async {
        let outcome = await gate.add(name: "Claude", limits: .defaults)
        #expect(isAdded(outcome))
        #expect(daemon.adds.count == 1)
        #expect(approver.reasons == [AssistantsCopy.addReason(name: "Claude", limits: .defaults)])
    }

    @Test("a refused add sends nothing")
    func addRefusedSendsNothing() async {
        approver.answer = .refused
        let outcome = await gate.add(name: "Claude", limits: .defaults)
        guard case .refused = outcome else {
            Issue.record("expected .refused, got \(outcome)")
            return
        }
        #expect(daemon.adds.isEmpty)
    }

    @Test("a second approval while one runs is busy")
    func secondApprovalIsBusy() async {
        approver.hold = true
        daemon.list = [info(id: 3, expired: true)]
        let first = Task { await gate.add(name: "Claude", limits: .defaults) }
        #expect(await waitUntil { approver.reasons.count == 1 })
        guard case .busy = await gate.add(name: "Other", limits: .defaults) else {
            Issue.record("a second add was not refused")
            return
        }
        #expect(await gate.change(id: 3, to: Self.thirtyDays) == .busy)
        #expect(await gate.renew(id: 3) == .busy)
        approver.release(.approved)
        #expect(isAdded(await first.value))
        #expect(daemon.adds.count == 1)
        #expect(daemon.changes.isEmpty)
        #expect(daemon.renews.isEmpty)
    }

    @Test("a tightening is sent with no prompt")
    func tighteningSendsWithoutAPrompt() async {
        daemon.list = [info(id: 3)]
        #expect(await gate.change(id: 3, to: Self.thirtyDays) == .stored(Self.thirtyDays))
        #expect(approver.reasons.isEmpty)
        #expect(daemon.changes.count == 1)
    }

    @Test("a loosening prompts with the full new limits")
    func looseningPromptsWithTheFullNewLimits() async {
        daemon.list = [info(id: 3, limits: Self.thirtyDays)]
        #expect(await gate.change(id: 3, to: .defaults) == .stored(.defaults))
        #expect(approver.reasons == [AssistantsCopy.loosenReason(name: "Claude", limits: .defaults)])
    }

    @Test("stale view limits don't skip the prompt")
    func staleViewLimitsDontSkipThePrompt() async {
        // The view last showed 90 days. The daemon holds 7, so 30 loosens.
        let stored = AssistantLimits(maxAgeDays: 7, screen: true, audio: true, allowLocked: false)
        daemon.list = [info(id: 3, limits: stored)]
        _ = await gate.change(id: 3, to: Self.thirtyDays)
        #expect(approver.reasons.count == 1)
    }

    @Test("a refused loosening sends nothing")
    func refusedLooseningSendsNothing() async {
        approver.answer = .refused
        daemon.list = [info(id: 3, limits: Self.thirtyDays)]
        #expect(await gate.change(id: 3, to: .defaults) == .refused)
        #expect(daemon.changes.isEmpty)
    }

    @Test("an unchanged limit sends nothing")
    func unchangedSendsNothing() async {
        daemon.list = [info(id: 3)]
        #expect(await gate.change(id: 3, to: .defaults) == .unchanged)
        #expect(approver.reasons.isEmpty)
        #expect(daemon.changes.isEmpty)
    }

    @Test("a change for an id not on the list sends nothing")
    func unknownIdSendsNothing() async {
        daemon.list = [info(id: 3)]
        #expect(await gate.change(id: 9, to: Self.thirtyDays) == .unknownAssistant)
        #expect(approver.reasons.isEmpty)
        #expect(daemon.changes.isEmpty)
    }

    @Test("a renewal prompts with the fresh name and limits")
    func renewPromptsWithFreshNameAndLimits() async {
        daemon.list = [info(id: 4, name: "Fresh", expired: true)]
        #expect(await gate.renew(id: 4) == .renewed(expiresAtMs: 1))
        #expect(approver.reasons == [AssistantsCopy.renewReason(name: "Fresh", limits: .defaults)])
        #expect(daemon.renews == [4])
    }

    @Test("renewing a live assistant does nothing")
    func renewOfALiveAssistantIsNotExpired() async {
        daemon.list = [info(id: 4, expired: false)]
        #expect(await gate.renew(id: 4) == .notExpired)
        #expect(approver.reasons.isEmpty)
        #expect(daemon.renews.isEmpty)
    }

    @Test("renewing an assistant that is gone does nothing")
    func renewOfAGoneAssistantIsUnknown() async {
        daemon.list = []
        #expect(await gate.renew(id: 4) == .unknownAssistant)
        #expect(approver.reasons.isEmpty)
        #expect(daemon.renews.isEmpty)
    }

    @Test("a refused renewal leaves the assistant expired")
    func renewRefusedLeavesItExpired() async {
        approver.answer = .refused
        daemon.list = [info(id: 4, expired: true)]
        #expect(await gate.renew(id: 4) == .refused)
        #expect(daemon.renews.isEmpty)
    }

    @Test("a cancel during the fresh read sends nothing", arguments: [Call.tighten, .loosen, .renew])
    func cancelDuringTheFreshReadSendsNothing(call: Call) async {
        daemon.holdList = true
        daemon.list = [info(id: 3, limits: Self.thirtyDays, expired: true)]
        let task = cancelledCall(call)
        #expect(await waitUntil { daemon.listParked == 1 })
        gate.cancel()
        daemon.releaseList()
        #expect(await task.value)
        #expect(approver.reasons.isEmpty)
        #expect(daemon.changes.isEmpty)
        #expect(daemon.renews.isEmpty)
    }

    @Test("an approval that lands after a cancel sends nothing", arguments: [Call.loosen, .renew])
    func approvalAfterCancelSendsNothing(call: Call) async {
        approver.hold = true
        approver.cancelReleases = false
        daemon.list = [info(id: 3, limits: Self.thirtyDays, expired: true)]
        let task = cancelledCall(call)
        #expect(await waitUntil { approver.reasons.count == 1 })
        gate.cancel()
        approver.release(.approved)
        #expect(await task.value)
        #expect(approver.cancels == 1)
        #expect(daemon.changes.isEmpty)
        #expect(daemon.renews.isEmpty)
    }

    @Test("an add approved after a cancel sends nothing")
    func addApprovedAfterCancelSendsNothing() async {
        approver.hold = true
        approver.cancelReleases = false
        let call = Task { await gate.add(name: "Claude", limits: .defaults) }
        #expect(await waitUntil { approver.reasons.count == 1 })
        gate.cancel()
        approver.release(.approved)
        #expect(isCancelled(await call.value))
        #expect(daemon.adds.isEmpty)
    }

    @Test("a failed fresh read sends nothing")
    func failedFreshReadSendsNothing() async {
        daemon.listError = IPCError.notConnected
        #expect(await gate.change(id: 3, to: Self.thirtyDays) == .failed(.notConnected))
        #expect(await gate.renew(id: 3) == .failed(.notConnected))
        #expect(approver.reasons.isEmpty)
        #expect(daemon.changes.isEmpty)
        #expect(daemon.renews.isEmpty)
    }

    @Test("a cancel before the send sends nothing")
    func cancelBeforeTheSendSendsNothing() async {
        approver.hold = true
        let call = Task { await gate.add(name: "Claude", limits: .defaults) }
        #expect(await waitUntil { approver.reasons.count == 1 })
        gate.cancel()
        #expect(isCancelled(await call.value))
        #expect(approver.cancels == 1)
        #expect(daemon.adds.isEmpty)
    }

    @Test("a lost connection after the send may have added the assistant")
    func lostConnectionAfterSendMayHaveAdded() async {
        daemon.addError = IPCError.notConnected
        guard case .failed(let failure) = await gate.add(name: "Claude", limits: .defaults) else {
            Issue.record("expected a failure")
            return
        }
        #expect(failure == .mayHaveBeenAdded)
    }

    @Test("onSend runs just before the add is sent")
    func addCallsOnSendJustBeforeSending() async {
        var seen: Int?
        let daemon = self.daemon
        _ = await gate.add(name: "Claude", limits: .defaults) { seen = daemon.adds.count }
        #expect(seen == 0)
        #expect(daemon.adds.count == 1)
    }
}
#endif
