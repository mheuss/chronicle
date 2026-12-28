#if CHRONICLE_ASSISTANTS
import Testing
@testable import ChronicleUI

@Suite("One assistant add, from click to end", .timeLimit(.minutes(1)), .watchdog)
@MainActor
struct AssistantSetupTests {
    let daemon: FakeAssistantDaemon
    let approver: FakeApprover
    let pasteboard: FakePasteboard
    let sleep: ManualSleep
    let setup: AssistantSetup

    @MainActor
    final class Flag { var value = false }

    init() {
        daemon = FakeAssistantDaemon()
        approver = FakeApprover()
        pasteboard = FakePasteboard()
        sleep = ManualSleep()
        let sleep = self.sleep
        let clearer = ClipboardClearer(pasteboard: pasteboard, sleep: { await sleep.sleep($0) })
        setup = AssistantSetup(gate: ApprovalGate(daemon: daemon, approver: approver), clearer: clearer)
    }

    private func completeAdd() async {
        await setup.add(name: "Claude", limits: .defaults)
        #expect(setup.stage == .handingOver)
    }

    @Test("abandon while editing sends nothing")
    func abandonWhileEditingSendsNothing() async {
        await setup.abandon()
        #expect(setup.stage == .abandoned)
        #expect(approver.reasons.isEmpty)
        #expect(daemon.adds.isEmpty)
        #expect(daemon.removes.isEmpty)
    }

    @Test("abandon while approving cancels the prompt")
    func abandonWhileApprovingCancelsThePrompt() async {
        approver.hold = true
        let setup = self.setup
        let add = Task { await setup.add(name: "Claude", limits: .defaults) }
        #expect(await waitUntil { setup.stage == .approving && approver.reasons.count == 1 })
        await setup.abandon()
        await add.value
        #expect(approver.cancels == 1)
        #expect(daemon.adds.isEmpty)
        #expect(setup.stage == .abandoned)
    }

    @Test("abandon while adding removes the late reply's assistant")
    func abandonWhileAddingRemovesTheLateReply() async {
        daemon.holdAdd = true
        let setup = self.setup
        let add = Task { await setup.add(name: "Claude", limits: .defaults) }
        #expect(await waitUntil { daemon.addStarted })
        #expect(setup.stage == .adding)
        await setup.abandon()
        daemon.releaseAdd()
        await add.value
        #expect(daemon.removes == [1])
        #expect(setup.stage == .abandoned)
    }

    @Test("abandon while handing over removes once")
    func abandonWhileHandingOverRemovesOnce() async {
        await completeAdd()
        await setup.abandon()
        await setup.abandon()
        #expect(daemon.removes == [1])
        #expect(!setup.cleanupPending)
        #expect(setup.stage == .abandoned)
    }

    @Test("a failed abandon is recorded")
    func failedAbandonIsRecorded() async {
        await completeAdd()
        daemon.removeError = IPCError.connectionClosed
        await setup.abandon()
        #expect(setup.abandonFailed)
        #expect(!setup.cleanupPending)
    }

    @Test("an abandoned add whose reply is lost is recorded", arguments: [
        IPCError.replyTimedOut, IPCError.connectionClosed, IPCError.malformedResponse("x"),
    ])
    func abandonedAddWithALostReplyIsRecorded(error: IPCError) async {
        daemon.holdAdd = true
        daemon.addError = error
        let setup = self.setup
        let add = Task { await setup.add(name: "Claude", limits: .defaults) }
        #expect(await waitUntil { daemon.addStarted })
        await setup.abandon()
        daemon.releaseAdd()
        await add.value
        #expect(setup.abandonFailed)
        #expect(daemon.removes.isEmpty)
        #expect(!setup.cleanupPending)
    }

    @Test("an abandoned add the daemon refused needs no clean-up")
    func abandonedAddTheDaemonRefusedIsClean() async {
        daemon.holdAdd = true
        daemon.addError = IPCError.daemonError("x", code: .nameTaken)
        let setup = self.setup
        let add = Task { await setup.add(name: "Claude", limits: .defaults) }
        #expect(await waitUntil { daemon.addStarted })
        await setup.abandon()
        daemon.releaseAdd()
        await add.value
        #expect(!setup.abandonFailed)
    }

    @Test("a failed remove of a late reply's assistant is recorded")
    func failedLateRemoveIsRecorded() async {
        daemon.holdAdd = true
        daemon.removeError = IPCError.connectionClosed
        let setup = self.setup
        let add = Task { await setup.add(name: "Claude", limits: .defaults) }
        #expect(await waitUntil { daemon.addStarted })
        await setup.abandon()
        daemon.releaseAdd()
        await add.value
        #expect(daemon.removes == [1])
        #expect(setup.abandonFailed)
    }

    @Test("finish needs a hand-over first")
    func finishNeedsAHandOver() async {
        await completeAdd()
        setup.finish()
        #expect(setup.stage == .handingOver)
        setup.copy()
        setup.finish()
        #expect(setup.stage == .done)
    }

    @Test("a cancelled wait for settling returns")
    func cancelledSettleReturns() async {
        daemon.holdAdd = true
        let setup = self.setup
        let add = Task { await setup.add(name: "Claude", limits: .defaults) }
        #expect(await waitUntil { daemon.addStarted })
        await setup.abandon()
        let settle = Task { await setup.waitUntilSettled() }
        settle.cancel()
        await settle.value
        #expect(setup.cleanupPending)
        daemon.releaseAdd()
        await add.value
    }

    @Test("a second copy is ignored")
    func secondCopyIsIgnored() async {
        await completeAdd()
        setup.copy()
        setup.copy()
        #expect(!setup.copyFailed)
        #expect(pasteboard.written.count == 1)
    }

    @Test("abandon after a copy keeps the assistant")
    func abandonAfterCopyKeepsTheAssistant() async {
        await completeAdd()
        setup.copy()
        await setup.abandon()
        #expect(daemon.removes.isEmpty)
        #expect(setup.stage == .done)
    }

    @Test("an unreadable add reply says it may have been added")
    func unreadableAddReplySaysItMayHaveBeenAdded() async {
        daemon.addError = IPCError.malformedResponse("x")
        await setup.add(name: "Claude", limits: .defaults)
        #expect(setup.failure == .mayHaveBeenAdded)
        #expect(setup.stage == .editing)
    }

    @Test("a refused add keeps its own message")
    func refusedAddKeepsItsMessage() async {
        daemon.addError = IPCError.daemonError("x", code: .nameTaken)
        await setup.add(name: "Claude", limits: .defaults)
        #expect(setup.failure == .daemon(.nameTaken))
    }

    @Test("a lost add reply says it may have been added")
    func lostAddReplySaysItMayHaveBeenAdded() async {
        daemon.addError = IPCError.replyTimedOut
        await setup.add(name: "Claude", limits: .defaults)
        #expect(setup.failure == .mayHaveBeenAdded)
        #expect(setup.stage == .editing)
    }

    @Test("a refused approval returns to editing")
    func refusedApprovalReturnsToEditing() async {
        approver.answer = .refused
        await setup.add(name: "Claude", limits: .defaults)
        #expect(setup.stage == .editing)
        #expect(setup.failure == nil)
        #expect(daemon.adds.isEmpty)
    }

    @Test("settling waits for a late remove")
    func settledWaitsForALateRemove() async throws {
        daemon.holdAdd = true
        let setup = self.setup
        let add = Task { await setup.add(name: "Claude", limits: .defaults) }
        #expect(await waitUntil { daemon.addStarted })
        await setup.abandon()
        #expect(setup.cleanupPending)
        let done = Flag()
        let settle = Task {
            await setup.waitUntilSettled()
            done.value = true
        }
        try await Task.sleep(for: .milliseconds(50))
        #expect(!done.value)
        daemon.releaseAdd()
        #expect(await waitUntil { done.value })
        await add.value
        await settle.value
        #expect(daemon.removes == [1])
        #expect(!setup.cleanupPending)
    }

    @Test("Escape on the add sheet cancels")
    func addSheetEscapeCancels() {
        #expect(AddSheet.escape(stage: .editing) == .cancel)
        #expect(AddSheet.escape(stage: .approving) == .cancel)
    }

    @Test("a failed copy keeps Cancel setup")
    func failedCopyKeepsCancelSetup() async {
        await completeAdd()
        pasteboard.writeSucceeds = false
        setup.copy()
        #expect(setup.copyFailed)
        #expect(HandoverStep.showsCancel(handedOver: setup.handedOver))
        #expect(setup.stage == .handingOver)
    }

    @Test("the token can be taken only while handing over")
    func takeTokenOnlyWhileHandingOver() async {
        #expect(setup.takeToken() == nil)
        await completeAdd()
        #expect(setup.takeToken() != nil)
        #expect(setup.takeToken() == nil)
    }

    @Test("the hand-over step's buttons and keys")
    func handoverStepRules() {
        #expect(HandoverStep.showsCancel(handedOver: false))
        #expect(!HandoverStep.showsCancel(handedOver: true))
        #expect(!HandoverStep.showsCopy(handedOver: true))
        #expect(HandoverStep.doneEnabled(handedOver: true))
        #expect(!HandoverStep.doneEnabled(handedOver: false))
        #expect(HandoverStep.escape(handedOver: false) == .cancelSetup)
        #expect(HandoverStep.escape(handedOver: true) == .done)
        #expect(HandoverStep.defaultAction(handedOver: false) == .copy)
        #expect(HandoverStep.defaultAction(handedOver: true) == .done)
    }
}
#endif
