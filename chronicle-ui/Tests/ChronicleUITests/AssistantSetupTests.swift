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
        IPCError.responseTooLarge, IPCError.invalidUTF8,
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

    @Test("the added assistant's name never shows in the setup's own Mirror")
    func addedNameNeverInMirror() async {
        await setup.add(name: "SECRETNAME", limits: .defaults)
        #expect(setup.addedName == "SECRETNAME")
        // Only the setup's own fields: a dump would reach the fake daemon, which records the add.
        for child in Mirror(reflecting: setup).children {
            #expect(!String(reflecting: child.value).contains("SECRETNAME"), "\(child.label ?? "")")
        }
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

    @Test("a failed copy keeps Cancel setup")
    func failedCopyKeepsCancelSetup() async {
        await completeAdd()
        pasteboard.writeSucceeds = false
        setup.copy()
        #expect(setup.copyFailed)
        #expect(HandoverStep.showsCancel(handedOver: setup.handedOver))
        #expect(setup.stage == .handingOver)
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
        #expect(HandoverStep.showsCopy(handedOver: false))
        #expect(HandoverStep.showsClientButtons(handedOver: false))
        #expect(!HandoverStep.showsClientButtons(handedOver: true))
        #expect(HandoverStep.actionsEnabled(writing: false))
        #expect(!HandoverStep.actionsEnabled(writing: true))
    }

    // MARK: - Client setup

    static let helper = "/A/chronicle-mcp"

    private func handingOver(owners: FakeOwnerStore, locks: ClientLocks = ClientLocks(),
                             quitting: Flag = Flag()) async -> AssistantSetup {
        let sleep = self.sleep
        let clearer = ClipboardClearer(pasteboard: pasteboard, sleep: { await sleep.sleep($0) })
        let s = AssistantSetup(gate: ApprovalGate(daemon: daemon, approver: approver), clearer: clearer,
                               owners: owners, locks: locks, isQuitting: { quitting.value })
        await s.add(name: "Claude", limits: .defaults)
        #expect(s.stage == .handingOver)
        return s
    }

    @Test("setUp writes, hands over and records the owner")
    func setUpWritesAndFinishesOnWritten() async {
        let owners = FakeOwnerStore()
        let s = await handingOver(owners: owners)
        let writer = FakeWriter()
        #expect(await s.setUp(.claudeDesktop, using: writer, helperPath: Self.helper) == .written)
        #expect(s.handedOver)
        #expect(s.wroteTo == .claudeDesktop)
        #expect(owners.owner(of: .claudeDesktop) == 1)
        #expect(writer.entries.first?.command == Self.helper)
    }

    @Test("a write that landed during a quit that was called off records its owner")
    func aWriteDuringACalledOffQuitRecordsItsOwner() async {
        let owners = FakeOwnerStore()
        let quitting = Flag()
        let s = await handingOver(owners: owners, quitting: quitting)
        let writer = FakeWriter()
        writer.hold = true
        let up = Task { await s.setUp(.claudeDesktop, using: writer, helperPath: Self.helper) }
        #expect(await waitUntil { writer.isHolding })
        quitting.value = true
        writer.release()
        #expect(await up.value == .written)
        #expect(owners.owner(of: .claudeDesktop) == nil)
        s.quitCalledOff()
        #expect(owners.owner(of: .claudeDesktop) == 1)
    }

    @Test("a called-off quit leaves a newer owner of that client alone")
    func aCalledOffQuitLeavesANewerOwner() async {
        let owners = FakeOwnerStore()
        let quitting = Flag()
        let s = await handingOver(owners: owners, quitting: quitting)
        let writer = FakeWriter()
        writer.hold = true
        let up = Task { await s.setUp(.claudeDesktop, using: writer, helperPath: Self.helper) }
        #expect(await waitUntil { writer.isHolding })
        quitting.value = true
        writer.release()
        #expect(await up.value == .written)
        owners.owners[.claudeDesktop] = 7
        s.quitCalledOff()
        #expect(owners.owner(of: .claudeDesktop) == 7)
    }

    @Test("a failed setUp keeps the token and Cancel Setup")
    func setUpFailureKeepsCancelSetup() async {
        let s = await handingOver(owners: FakeOwnerStore())
        let writer = FakeWriter()
        writer.results = [.failed(.desktopRunning)]
        #expect(await s.setUp(.claudeDesktop, using: writer, helperPath: Self.helper) == .failed(.desktopRunning))
        #expect(!s.handedOver)
        #expect(s.lastWriteFailure == .desktopRunning)
        #expect(s.wroteTo == nil)
        #expect(HandoverStep.showsCancel(handedOver: s.handedOver))
    }

    @Test("a lost Claude Code entry clears its owner")
    func entryRemovedClearsTheOwner() async {
        let owners = FakeOwnerStore()
        owners.owners[.claudeCode] = 9
        let s = await handingOver(owners: owners)
        let writer = FakeWriter(.claudeCode)
        writer.results = [.failed(.claudeEntryRemoved)]
        _ = await s.setUp(.claudeCode, using: writer, helperPath: Self.helper)
        #expect(owners.owner(of: .claudeCode) == nil)
    }

    @Test("setUp outside the hand-over does nothing")
    func setUpOutsideHandingOverDoesNothing() async {
        let writer = FakeWriter()
        #expect(await setup.setUp(.claudeDesktop, using: writer, helperPath: Self.helper) == .failed(.interrupted))
        #expect(writer.entries.isEmpty)
    }

    @Test("abandon during a write waits, then removes when the write fails")
    func abandonDuringWriteWaitsThenRemovesOnFailure() async {
        let s = await handingOver(owners: FakeOwnerStore())
        let writer = FakeWriter()
        writer.hold = true
        writer.results = [.failed(.saveFailed)]
        let up = Task { await s.setUp(.claudeDesktop, using: writer, helperPath: Self.helper) }
        #expect(await waitUntil { writer.isHolding })
        let ab = Task { await s.abandon() }
        #expect(await waitUntil { s.stage == .abandoned })
        #expect(daemon.removes.isEmpty)
        writer.release()
        _ = await up.value
        await ab.value
        #expect(daemon.removes == [1])
        #expect(s.stage == .abandoned)
    }

    @Test("abandon during a write that lands ends the setup as done")
    func abandonDuringWriteWaitsThenEndsDoneOnSuccess() async {
        let s = await handingOver(owners: FakeOwnerStore())
        let writer = FakeWriter()
        writer.hold = true
        let up = Task { await s.setUp(.claudeDesktop, using: writer, helperPath: Self.helper) }
        #expect(await waitUntil { writer.isHolding })
        let ab = Task { await s.abandon() }
        #expect(await waitUntil { s.stage == .abandoned })
        writer.release()
        _ = await up.value
        await ab.value
        #expect(daemon.removes.isEmpty)
        #expect(s.stage == .done)
    }

    @Test("abandon during a write ends the setup at once, so Add starts a fresh one")
    func abandonDuringWriteEndsTheSetupAtOnce() async {
        let owners = FakeOwnerStore()
        let services = AssistantServices(daemon: daemon, approver: approver, pasteboard: pasteboard, owners: owners)
        let s = services.startSetup()
        await s.add(name: "Claude", limits: .defaults)
        let writer = FakeWriter()
        writer.hold = true
        let up = Task { await s.setUp(.claudeDesktop, using: writer, helperPath: Self.helper) }
        #expect(await waitUntil { writer.isHolding })
        let ab = Task { await s.abandon() }
        #expect(await waitUntil { s.stage == .abandoned })
        #expect(!s.isOpen)
        #expect(services.startSetup() !== s)
        writer.release()
        _ = await up.value
        await ab.value
    }

    @Test("quit during a write skips the remove and records no owner")
    func quitDuringWriteSkipsTheRemove() async {
        let owners = FakeOwnerStore()
        let quitting = Flag()
        let s = await handingOver(owners: owners, quitting: quitting)
        let writer = FakeWriter()
        writer.hold = true
        let up = Task { await s.setUp(.claudeDesktop, using: writer, helperPath: Self.helper) }
        #expect(await waitUntil { writer.isHolding })
        quitting.value = true
        await s.abandon()
        #expect(s.stage == .abandoned)
        writer.release()
        _ = await up.value
        #expect(daemon.removes.isEmpty)
        #expect(owners.owner(of: .claudeDesktop) == nil)
    }

    @Test("quit after a cut-off write skips the remove")
    func quitAfterACutOffWriteSkipsTheRemove() async {
        let quitting = Flag()
        let s = await handingOver(owners: FakeOwnerStore(), quitting: quitting)
        let writer = FakeWriter()
        writer.results = [.failed(.interrupted)]
        writer.hold = true
        let up = Task { await s.setUp(.claudeDesktop, using: writer, helperPath: Self.helper) }
        #expect(await waitUntil { writer.isHolding })
        quitting.value = true
        writer.release()
        _ = await up.value
        await s.abandon()
        #expect(daemon.removes.isEmpty)
    }

    @Test("quit after a failure that wrote nothing still removes", arguments: [
        ClientWriteFailure.desktopRunning, .fileIsLink, .serversNotObject, .claudeNotFound, .claudeTooOld, .saveFailed,
        .claudeCouldNotAdd, .claudeEntryRemoved,
    ])
    func quitAfterANothingWrittenFailureRemoves(failure: ClientWriteFailure) async {
        let quitting = Flag()
        let s = await handingOver(owners: FakeOwnerStore(), quitting: quitting)
        let writer = FakeWriter()
        writer.results = [.failed(failure)]
        writer.hold = true
        let up = Task { await s.setUp(.claudeDesktop, using: writer, helperPath: Self.helper) }
        #expect(await waitUntil { writer.isHolding })
        quitting.value = true
        writer.release()
        _ = await up.value
        await s.abandon()
        #expect(daemon.removes == [1])
    }

    @Test("quit after a write that may have landed skips the remove", arguments: [
        ClientWriteFailure.interrupted, .claudeTimedOut,
    ])
    func quitAfterAMaybeWrittenFailureSkips(failure: ClientWriteFailure) async {
        let quitting = Flag()
        let s = await handingOver(owners: FakeOwnerStore(), quitting: quitting)
        let writer = FakeWriter()
        writer.results = [.failed(failure)]
        writer.hold = true
        let up = Task { await s.setUp(.claudeDesktop, using: writer, helperPath: Self.helper) }
        #expect(await waitUntil { writer.isHolding })
        quitting.value = true
        writer.release()
        _ = await up.value
        await s.abandon()
        #expect(daemon.removes.isEmpty)
    }

    @Test("a write that reaches its lock after quit began never writes", arguments: AssistantClient.allCases)
    func aWriteQueuedPastQuitNeverWrites(client: AssistantClient) async {
        let locks = ClientLocks()
        let quitting = Flag()
        let s = await handingOver(owners: FakeOwnerStore(), locks: locks, quitting: quitting)
        let release = Flag()
        let holder = holdLock(locks, client, until: release)
        #expect(await waitUntil { locks.isHeldForTesting.contains(client) })
        let writer = FakeWriter(client)
        let up = Task { await s.setUp(client, using: writer, helperPath: Self.helper) }
        #expect(await waitUntil { s.writePending })
        quitting.value = true
        release.value = true
        _ = await holder.value
        #expect(await up.value == .failed(.interrupted))
        #expect(writer.entries.isEmpty)
        #expect(s.lastWriteFailure == .interrupted)
        await s.abandon()
        #expect(daemon.removes == [1])
    }

    @Test("a client write after a failed Copy clears the copy failure")
    func setUpClearsACopyFailure() async {
        let s = await handingOver(owners: FakeOwnerStore())
        pasteboard.writeSucceeds = false
        s.copy()
        #expect(s.copyFailed)
        #expect(await s.setUp(.claudeDesktop, using: FakeWriter(), helperPath: Self.helper) == .written)
        #expect(!s.copyFailed)
    }

    @Test("Copy and a second setUp are refused while a setUp waits for the lock")
    func copyWhileASetupWaitsForTheLockIsRefused() async {
        let locks = ClientLocks()
        let s = await handingOver(owners: FakeOwnerStore(), locks: locks)
        let release = Flag()
        let holder = Task { await locks.with(.claudeDesktop) { () async -> Int in
            while !release.value { try? await Task.sleep(for: .milliseconds(5)) }
            return 1
        } }
        #expect(await waitUntil { locks.isHeldForTesting.contains(.claudeDesktop) })
        let writer = FakeWriter()
        let up = Task { await s.setUp(.claudeDesktop, using: writer, helperPath: Self.helper) }
        #expect(await waitUntil { s.writePending })
        s.copy()
        #expect(!s.handedOver)
        #expect(pasteboard.written.isEmpty)
        #expect(await s.setUp(.claudeDesktop, using: writer, helperPath: Self.helper) == .busy)
        release.value = true
        _ = await holder.value
        #expect(await up.value == .written)
    }

    @Test("abandon during the lock wait removes at once, and the queued write never runs")
    func abandonDuringTheLockWaitRemoves() async {
        let locks = ClientLocks()
        let s = await handingOver(owners: FakeOwnerStore(), locks: locks)
        let release = Flag()
        let holder = holdLock(locks, .claudeDesktop, until: release)
        #expect(await waitUntil { locks.isHeldForTesting.contains(.claudeDesktop) })
        let writer = FakeWriter()
        let up = Task { await s.setUp(.claudeDesktop, using: writer, helperPath: Self.helper) }
        #expect(await waitUntil { s.writePending })
        await s.abandon()
        #expect(daemon.removes == [1])
        release.value = true
        _ = await holder.value
        #expect(await up.value == .failed(.interrupted))
        #expect(writer.entries.isEmpty)
    }

    @Test("a cancelled abandon during a write warns that the assistant may be left")
    func cancelledAbandonDuringWriteSetsAbandonFailed() async {
        let s = await handingOver(owners: FakeOwnerStore())
        let writer = FakeWriter()
        writer.hold = true
        let up = Task { await s.setUp(.claudeDesktop, using: writer, helperPath: Self.helper) }
        #expect(await waitUntil { writer.isHolding })
        let ab = Task { await s.abandon() }
        #expect(await waitUntil { s.cleanupPending })
        ab.cancel()
        await ab.value
        #expect(s.abandonFailed)
        #expect(!s.cleanupPending)
        writer.release()
        _ = await up.value
    }

    @Test("a second setUp with no helper while one waits is busy and leaves no failure")
    func busyBeforeNoHelper() async {
        let locks = ClientLocks()
        let s = await handingOver(owners: FakeOwnerStore(), locks: locks)
        let release = Flag()
        let holder = holdLock(locks, .claudeDesktop, until: release)
        #expect(await waitUntil { locks.isHeldForTesting.contains(.claudeDesktop) })
        let writer = FakeWriter()
        let up = Task { await s.setUp(.claudeDesktop, using: writer, helperPath: Self.helper) }
        #expect(await waitUntil { s.writePending })
        #expect(await s.setUp(.claudeDesktop, using: writer, helperPath: nil) == .busy)
        #expect(s.lastWriteFailure == nil)
        release.value = true
        _ = await holder.value
        #expect(await up.value == .written)
    }

    // MARK: - Client locks

    @MainActor
    final class Log { var lines: [String] = [] }

    private func holdLock(_ locks: ClientLocks, _ client: AssistantClient, until release: Flag) -> Task<Int?, Never> {
        Task { await locks.with(client) { () async -> Int in
            while !release.value { try? await Task.sleep(for: .milliseconds(5)) }
            return 0
        } }
    }

    @Test("locks run in arrival order, one at a time")
    func locksRunInArrivalOrder() async {
        let locks = ClientLocks()
        let log = Log()
        let release = Flag()
        let first = holdLock(locks, .claudeDesktop, until: release)
        #expect(await waitUntil { locks.isHeldForTesting.contains(.claudeDesktop) })
        var tasks: [Task<Int?, Never>] = []
        for i in 2...3 {
            tasks.append(Task { await locks.with(.claudeDesktop) { () async -> Int in
                log.lines.append("start \(i)")
                try? await Task.sleep(for: .milliseconds(20))
                log.lines.append("end \(i)")
                return i
            } })
            #expect(await waitUntil { locks.waitingForTesting(.claudeDesktop) == i - 1 })
        }
        release.value = true
        _ = await first.value
        for t in tasks { _ = await t.value }
        #expect(log.lines == ["start 2", "end 2", "start 3", "end 3"])
    }

    @Test("a cancelled waiter doesn't stick the queue")
    func aCancelledWaiterDoesNotStickTheQueue() async {
        let locks = ClientLocks()
        let release = Flag()
        let ran = Log()
        let first = holdLock(locks, .claudeDesktop, until: release)
        #expect(await waitUntil { locks.isHeldForTesting.contains(.claudeDesktop) })
        let second = Task { await locks.with(.claudeDesktop) { () async -> Int in ran.lines.append("second"); return 2 } }
        #expect(await waitUntil { locks.waitingForTesting(.claudeDesktop) == 1 })
        let third = Task { await locks.with(.claudeDesktop) { () async -> Int in ran.lines.append("third"); return 3 } }
        #expect(await waitUntil { locks.waitingForTesting(.claudeDesktop) == 2 })
        second.cancel()
        #expect(await waitUntil { locks.waitingForTesting(.claudeDesktop) == 1 })
        release.value = true
        _ = await first.value
        #expect(await second.value == nil)
        #expect(await third.value == 3)
        #expect(ran.lines == ["third"])
        #expect(locks.isHeldForTesting.isEmpty)
        #expect(locks.resumesForTesting == 2)
    }

    @MainActor
    final class TaskBox { var task: Task<Int?, Never>? }

    @Test("a waiter cancelled just before the release never runs")
    func aWaiterCancelledAtReleaseNeverRuns() async {
        let locks = ClientLocks()
        let release = Flag()
        let ran = Flag()
        let box = TaskBox()
        let first = Task { await locks.with(.claudeDesktop) { () async -> Int in
            while !release.value { try? await Task.sleep(for: .milliseconds(5)) }
            box.task?.cancel()
            return 0
        } }
        #expect(await waitUntil { locks.isHeldForTesting.contains(.claudeDesktop) })
        box.task = Task { await locks.with(.claudeDesktop) { () async -> Int in ran.value = true; return 2 } }
        #expect(await waitUntil { locks.waitingForTesting(.claudeDesktop) == 1 })
        release.value = true
        _ = await first.value
        #expect(await box.task?.value == nil)
        #expect(!ran.value)
        #expect(await waitUntil { locks.isHeldForTesting.isEmpty })
    }

    @Test("each waiter resumes once")
    func eachWaiterResumesOnce() async {
        let locks = ClientLocks()
        let release = Flag()
        let first = holdLock(locks, .claudeCode, until: release)
        #expect(await waitUntil { locks.isHeldForTesting.contains(.claudeCode) })
        let a = Task { await locks.with(.claudeCode) { () async -> Int in 1 } }
        #expect(await waitUntil { locks.waitingForTesting(.claudeCode) == 1 })
        let b = Task { await locks.with(.claudeCode) { () async -> Int in 2 } }
        #expect(await waitUntil { locks.waitingForTesting(.claudeCode) == 2 })
        a.cancel()
        release.value = true
        _ = await first.value
        _ = await a.value
        _ = await b.value
        #expect(locks.resumesForTesting == 2)
        #expect(locks.isHeldForTesting.isEmpty)
    }

    @Test("locks are per client")
    func locksArePerClient() async {
        let locks = ClientLocks()
        let release = Flag()
        let first = holdLock(locks, .claudeDesktop, until: release)
        #expect(await waitUntil { locks.isHeldForTesting.contains(.claudeDesktop) })
        #expect(await locks.with(.claudeCode) { () async -> Int in 7 } == 7)
        release.value = true
        _ = await first.value
    }
}
#endif
