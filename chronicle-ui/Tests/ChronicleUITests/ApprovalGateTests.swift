#if CHRONICLE_ASSISTANTS
import Testing
@testable import ChronicleUI

@Suite("Assistant approval gate", .timeLimit(.minutes(1)), .watchdog)
@MainActor
struct ApprovalGateTests {
    let daemon = FakeAssistantDaemon()
    let approver = FakeApprover()
    var gate: ApprovalGate { ApprovalGate(daemon: daemon, approver: approver) }

    private static let thirtyDays = AssistantLimits(maxAgeDays: 30, screen: true, audio: true, allowLocked: false)

    private func isAdded(_ outcome: ApprovalGate.AddOutcome) -> Bool {
        if case .added = outcome { return true }
        return false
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
        let gate = self.gate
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

    @Test("a cancel during the fresh read sends nothing", arguments: ["tighten", "loosen", "renew"])
    func cancelDuringTheFreshReadSendsNothing(kind: String) async {
        daemon.holdList = true
        daemon.list = [info(id: 3, limits: Self.thirtyDays, expired: true)]
        let gate = self.gate
        let call = Task { () -> String in
            switch kind {
            case "tighten":
                let tighter = AssistantLimits(maxAgeDays: 7, screen: true, audio: true, allowLocked: false)
                return "\(await gate.change(id: 3, to: tighter))"
            case "loosen":
                return "\(await gate.change(id: 3, to: .defaults))"
            default:
                return "\(await gate.renew(id: 3))"
            }
        }
        #expect(await waitUntil { daemon.listParked == 1 })
        gate.cancel()
        daemon.releaseList()
        #expect(await call.value == "cancelled")
        #expect(approver.reasons.isEmpty)
        #expect(daemon.changes.isEmpty)
        #expect(daemon.renews.isEmpty)
    }

    @Test("a cancel before the send sends nothing")
    func cancelBeforeTheSendSendsNothing() async {
        approver.hold = true
        let gate = self.gate
        let call = Task { await gate.add(name: "Claude", limits: .defaults) }
        #expect(await waitUntil { approver.reasons.count == 1 })
        gate.cancel()
        guard case .cancelled = await call.value else {
            Issue.record("a cancelled add was not .cancelled")
            return
        }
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
