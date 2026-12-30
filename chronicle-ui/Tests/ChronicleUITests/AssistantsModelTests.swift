#if CHRONICLE_ASSISTANTS
import Foundation
import Testing
@testable import ChronicleUI

@Suite("Assistant list and read log", .timeLimit(.minutes(1)), .watchdog)
@MainActor
struct AssistantsModelTests {
    let daemon: FakeAssistantDaemon
    let model: AssistantsModel

    init() {
        daemon = FakeAssistantDaemon()
        model = AssistantsModel(daemon: daemon, dateText: { "d\($0)" })
    }

    private static func page(_ ids: ClosedRange<Int64>, assistantId: Int64 = 1) -> [AssistantReadEntry] {
        ids.map { readEntry(id: $0, assistantId: assistantId) }
    }

    @Test("rows show last use and approval")
    func rowsShowUseAndApproval() async {
        let tight = AssistantLimits(maxAgeDays: 7, screen: true, audio: false, allowLocked: false)
        daemon.list = [
            info(id: 1, lastUsed: 500),
            info(id: 2, limits: tight),
            info(id: 3, expired: true),
        ]
        await model.refresh()
        let rows = model.rows
        #expect(rows.map(\.lastUse) == ["Last used d500", AssistantsCopy.notUsedYet, AssistantsCopy.notUsedYet])
        #expect(rows.map(\.approval) == ["Approval ends d1000", "Approval ends d1000", AssistantsCopy.expired])
        #expect(rows.map(\.showsRenew) == [false, false, true])
        #expect(rows.map(\.limits) == [.defaults, tight, .defaults])
    }

    @Test("stored limits show at once, before any reload")
    func storedLimitsShowAtOnce() async {
        daemon.list = [info(id: 1), info(id: 2)]
        await model.refresh()
        let tight = AssistantLimits(maxAgeDays: 7, screen: true, audio: false, allowLocked: false)
        model.storeLimits(tight, for: 2)
        #expect(model.rows.map(\.limits) == [.defaults, tight])
        #expect(model.rows.map(\.id) == [1, 2])
    }

    @Test("a list reply already in flight can't undo stored limits")
    func inFlightListCantUndoStoredLimits() async {
        daemon.list = [info(id: 1)]
        await model.refresh()
        daemon.holdList = true
        let load = Task { await model.loadList() }
        #expect(await waitUntil { daemon.listParked == 1 })
        let tight = AssistantLimits(maxAgeDays: 7, screen: true, audio: false, allowLocked: false)
        model.storeLimits(tight, for: 1)
        daemon.releaseList(with: [info(id: 1)])
        await load.value
        #expect(model.rows.map(\.limits) == [tight])
    }

    @Test("remove sends one remove and reloads the list")
    func removeSendsOneRemoveAndRefreshes() async {
        daemon.list = [info(id: 3)]
        await model.refresh()
        daemon.list = []
        #expect(await model.remove(3) == nil)
        #expect(daemon.removes == [3])
        #expect(model.assistants.isEmpty)
    }

    @Test("a failed remove says why")
    func failedRemoveSaysWhy() async {
        daemon.removeError = IPCError.daemonError("x", code: .unknownAssistant)
        #expect(await model.remove(3) == .daemon(.unknownAssistant))
    }

    @Test("socket states, case by case")
    func socketStates() {
        typealias M = AssistantsModel
        #expect(M.socketState(listState: .unavailable, isEmpty: true, socketOpen: true, pathTooLong: false) == .listUnavailable)
        #expect(M.socketState(listState: .loaded, isEmpty: true, socketOpen: true, pathTooLong: false) == .noAssistants)
        #expect(M.socketState(listState: .loaded, isEmpty: false, socketOpen: false, pathTooLong: false) == .closed)
        #expect(M.socketState(listState: .loaded, isEmpty: false, socketOpen: true, pathTooLong: true) == .pathTooLong)
        #expect(M.socketState(listState: .loaded, isEmpty: true, socketOpen: false, pathTooLong: true) == .pathTooLong)
        #expect(M.socketState(listState: .loaded, isEmpty: false, socketOpen: true, pathTooLong: false) == .ok)
        #expect(M.socketState(listState: .loaded, isEmpty: false, socketOpen: nil, pathTooLong: false) == .ok)
        #expect(M.socketState(listState: .loading, isEmpty: true, socketOpen: nil, pathTooLong: false) == .loading)
        #expect(M.socketState(listState: .failed, isEmpty: true, socketOpen: nil, pathTooLong: false) == .failed)
    }

    @Test("an unavailable list reports listUnavailable")
    func unavailableListShowsRetry() async {
        daemon.listError = IPCError.daemonError("x", code: .assistantsUnavailable)
        await model.refresh()
        #expect(model.socketState == .listUnavailable)
    }

    @Test("the read log pages 50 at a time")
    func readsPageFiftyThenShowMore() async {
        daemon.readsPages = [Self.page(1...50), Self.page(51...53)]
        await model.refresh()
        #expect(model.reads.count == 50)
        #expect(!model.readsEnd)
        await model.showMoreReads()
        #expect(model.reads.count == 53)
        #expect(model.readsEnd)
        let fiftieth = Self.page(50...50)[0]
        #expect(daemon.readsCalls.map(\.before) == [nil, ReadCursor(atMs: fiftieth.atMs, id: 50)])
        #expect(daemon.readsCalls.map(\.limit) == [50, 50])
    }

    @Test("a filter change starts again from the newest read")
    func filterResetsTheCursor() async {
        daemon.readsPages = [Self.page(1...50), Self.page(51...53), []]
        await model.refresh()
        await model.showMoreReads()
        await model.setReadsFilter(3)
        let last = daemon.readsCalls.last
        #expect(last?.id == 3)
        #expect(last?.before == nil)
    }

    @Test("an older list reply is dropped")
    func staleListReplyIsDropped() async {
        daemon.holdList = true
        let model = self.model
        let first = Task { await model.loadList() }
        #expect(await waitUntil { daemon.listParked == 1 })
        let second = Task { await model.loadList() }
        #expect(await waitUntil { daemon.listParked == 2 })
        daemon.releaseList(at: 1, with: [info(id: 2, name: "Second")])
        await second.value
        daemon.releaseList(at: 0, with: [info(id: 1, name: "First")])
        await first.value
        #expect(model.assistants.map(\.name) == ["Second"])
    }

    @Test("an older read-log reply is dropped")
    func staleReadsReplyIsDropped() async {
        daemon.holdReads = true
        let model = self.model
        let first = Task { await model.loadFirstReads() }
        #expect(await waitUntil { daemon.readsParked == 1 })
        let second = Task { await model.loadFirstReads() }
        #expect(await waitUntil { daemon.readsParked == 2 })
        daemon.releaseReads(at: 1, with: Self.page(20...21))
        await second.value
        daemon.releaseReads(at: 0, with: Self.page(10...11))
        await first.value
        #expect(model.reads.map(\.id) == [20, 21])
    }

    @Test("an older first page ending mid-load doesn't free Show more")
    func olderFirstPageKeepsTheNewerLoadBusy() async {
        daemon.readsPages = [Self.page(1...50)]
        await model.loadFirstReads()
        #expect(model.reads.count == 50)
        daemon.holdReads = true
        let model = self.model
        let first = Task { await model.loadFirstReads() }
        #expect(await waitUntil { daemon.readsParked == 1 })
        let second = Task { await model.loadFirstReads() }
        #expect(await waitUntil { daemon.readsParked == 2 })
        daemon.releaseReads(at: 0, with: Self.page(1...50))
        await first.value
        daemon.holdReads = false
        await model.showMoreReads()
        #expect(daemon.readsCalls.filter { $0.before != nil }.isEmpty)
        daemon.releaseReads(at: 0, with: Self.page(1...50))
        await second.value
    }

    @Test("an older Show more reply after a filter change is dropped")
    func staleShowMoreReplyIsDropped() async {
        daemon.readsPages = [Self.page(1...50)]
        await model.refresh()
        daemon.holdReads = true
        let model = self.model
        let more = Task { await model.showMoreReads() }
        #expect(await waitUntil { daemon.readsParked == 1 })
        let filter = Task { await model.setReadsFilter(3) }
        #expect(await waitUntil { daemon.readsParked == 2 })
        daemon.releaseReads(at: 1, with: Self.page(60...61, assistantId: 3))
        await filter.value
        daemon.releaseReads(at: 0, with: Self.page(51...52))
        await more.value
        #expect(model.reads.map(\.id) == [60, 61])
        #expect(daemon.readsCalls[1].before != nil)
    }

    @Test("a newer failed load wins over an older reply")
    func newerFailureWinsOverOlderReply() async {
        daemon.holdReads = true
        let model = self.model
        let first = Task { await model.loadFirstReads() }
        #expect(await waitUntil { daemon.readsParked == 1 })
        let second = Task { await model.setReadsFilter(3) }
        #expect(await waitUntil { daemon.readsParked == 2 })
        daemon.failReads(at: 1, with: IPCError.connectionClosed)
        await second.value
        daemon.releaseReads(at: 0, with: Self.page(1...2))
        await first.value
        #expect(model.reads.isEmpty)
        #expect(model.readsFailed)
    }

    @Test("an older failed first page doesn't mark a newer one failed")
    func olderFailedLoadIsDropped() async {
        daemon.holdReads = true
        let model = self.model
        let first = Task { await model.loadFirstReads() }
        #expect(await waitUntil { daemon.readsParked == 1 })
        let second = Task { await model.loadFirstReads() }
        #expect(await waitUntil { daemon.readsParked == 2 })
        daemon.releaseReads(at: 1, with: Self.page(1...50))
        await second.value
        daemon.failReads(at: 0, with: IPCError.connectionClosed)
        await first.value
        #expect(model.reads.count == 50)
        #expect(!model.readsFailed)
        #expect(!model.readsEnd)
    }

    @Test("an older failed Show more doesn't mark a newer page failed")
    func olderFailedShowMoreIsDropped() async {
        daemon.readsPages = [Self.page(1...50)]
        await model.refresh()
        daemon.holdReads = true
        let model = self.model
        let more = Task { await model.showMoreReads() }
        #expect(await waitUntil { daemon.readsParked == 1 })
        let filter = Task { await model.setReadsFilter(3) }
        #expect(await waitUntil { daemon.readsParked == 2 })
        daemon.releaseReads(at: 1, with: Self.page(101...150, assistantId: 3))
        await filter.value
        daemon.failReads(at: 0, with: IPCError.connectionClosed)
        await more.value
        #expect(model.reads.count == 50)
        #expect(!model.readsFailed)
    }

    @Test("an older reply landing first doesn't free Show more during a newer load")
    func olderReplyKeepsTheLoadingGate() async {
        daemon.readsPages = [Self.page(1...50)]
        await model.refresh()
        daemon.holdReads = true
        let model = self.model
        let more = Task { await model.showMoreReads() }
        #expect(await waitUntil { daemon.readsParked == 1 })
        let reload = Task { await model.loadFirstReads() }
        #expect(await waitUntil { daemon.readsParked == 2 })
        daemon.releaseReads(at: 0, with: Self.page(51...52))
        await more.value
        let calls = daemon.readsCalls.count
        let again = Task { await model.showMoreReads() }
        #expect(!(await waitUntil(ticks: 20) { daemon.readsCalls.count > calls }))
        daemon.releaseReads(with: Self.page(1...50))
        daemon.releaseReads(with: [])
        await reload.value
        await again.value
    }

    @Test("Show more sends nothing while a page is loading")
    func showMoreWaitsForALoad() async {
        daemon.readsPages = [Self.page(1...50)]
        await model.refresh()
        daemon.holdReads = true
        let model = self.model
        let more = Task { await model.showMoreReads() }
        #expect(await waitUntil { daemon.readsParked == 1 })
        let again = Task { await model.showMoreReads() }
        #expect(!(await waitUntil(ticks: 20) { daemon.readsParked > 1 }))
        #expect(daemon.readsCalls.count == 2)
        daemon.releaseReads(with: [])
        daemon.releaseReads(with: [])
        await more.value
        await again.value
    }

    @Test("the reply's socket fields reach the socket state")
    func socketFieldsFromTheReply() async {
        daemon.list = [info(id: 1)]
        daemon.socketOpen = false
        await model.refresh()
        #expect(model.socketState == .closed)
        daemon.socketOpen = true
        daemon.socketPathTooLong = true
        await model.refresh()
        #expect(model.socketState == .pathTooLong)
        daemon.socketPathTooLong = nil
        await model.refresh()
        #expect(model.socketState == .ok)
    }

    @Test("a failed filter change shows no old rows")
    func failedFilterChangeShowsNoOldRows() async {
        daemon.readsPages = [Self.page(1...50)]
        await model.refresh()
        #expect(model.reads.count == 50)
        daemon.readsError = IPCError.connectionClosed
        await model.setReadsFilter(3)
        #expect(model.reads.isEmpty)
        #expect(model.readsFailed)
        let calls = daemon.readsCalls.count
        await model.showMoreReads()
        #expect(daemon.readsCalls.count == calls)
    }

    @Test("a read by a removed assistant names it as removed")
    func removedAssistantName() async {
        daemon.list = [info(id: 1, name: "Claude")]
        await model.refresh()
        #expect(model.name(for: 1) == "Claude")
        #expect(model.name(for: 99) == AssistantsCopy.removedAssistant)
    }

    @Test("the model never changes limits")
    func modelNeverChangesLimits() throws {
        let file = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
            .appendingPathComponent("Sources/ChronicleUI/AssistantsModel.swift")
        let text = try String(contentsOf: file, encoding: .utf8)
        #expect(!text.isEmpty)
        #expect(!text.contains("assistantChange("))
    }
    // MARK: - Client ownership (CHR-265)

    static let helper = "/A/chronicle-mcp"

    private func ownedModel(owners: FakeOwnerStore, status: FakeStatus = FakeStatus(),
                            cleanups: [AssistantClient: any ClientWriter] = [:],
                            locks: ClientLocks = ClientLocks()) -> AssistantsModel {
        AssistantsModel(daemon: daemon, dateText: { "d\($0)" }, owners: owners, status: status,
                        cleanups: cleanups, locks: locks)
    }

    private func setup(owners: FakeOwnerStore, locks: ClientLocks = ClientLocks()) -> AssistantSetup {
        let clearer = ClipboardClearer(pasteboard: FakePasteboard(), sleep: { _ in })
        return AssistantSetup(gate: ApprovalGate(daemon: daemon, approver: FakeApprover()), clearer: clearer,
                              owners: owners, locks: locks)
    }

    private func row(_ id: Int64, clients: [AssistantClient: ClientEntryState] = [:]) -> AssistantsModel.Row {
        AssistantsModel.Row(id: id, name: "A\(id)", limits: .defaults, lastUse: "", approval: "",
                            showsRenew: false, clients: clients)
    }

    @Test("an owner moving to another row redraws the rows, even when the states stay the same")
    func anOwnerMoveRedrawsTheRows() async {
        let owners = FakeOwnerStore()
        owners.owners[.claudeCode] = 1
        let status = FakeStatus()
        status.states = [.claudeCode: .setUp]
        daemon.list = [info(id: 1), info(id: 2)]
        let m = ownedModel(owners: owners, status: status)
        await m.refresh()
        owners.owners[.claudeCode] = 2
        let redrawn = Flag()
        withObservationTracking { _ = m.rows } onChange: { redrawn.set() }
        await m.loadClientStates()
        #expect(redrawn.value)
        #expect(m.rows[0].clients.isEmpty)
        #expect(m.rows[1].clients == [.claudeCode: .setUp])
    }

    @Test("rows show their client's state")
    func rowsShowTheirClientState() async {
        let owners = FakeOwnerStore()
        owners.owners[.claudeDesktop] = 1
        let status = FakeStatus()
        status.states = [.claudeDesktop: .missing]
        daemon.list = [info(id: 1), info(id: 2)]
        let m = ownedModel(owners: owners, status: status)
        await m.refresh()
        #expect(m.rows[0].clients == [.claudeDesktop: .missing])
        #expect(m.rows[1].clients.isEmpty)
    }

    @Test("Set Up Again shows only for a missing entry")
    func setUpAgainOnlyWhenMissing() {
        #expect(row(1, clients: [.claudeDesktop: .missing]).showsSetUpAgain)
        #expect(!row(1, clients: [.claudeDesktop: .setUp]).showsSetUpAgain)
        #expect(!row(1, clients: [.claudeDesktop: .unknown]).showsSetUpAgain)
    }

    @Test("refresh reads status once")
    func refreshReadsStatusOnce() async {
        let owners = FakeOwnerStore()
        owners.owners = [.claudeDesktop: 1, .claudeCode: 2]
        let status = FakeStatus()
        daemon.list = [info(id: 1), info(id: 2)]
        let m = ownedModel(owners: owners, status: status)
        await m.refresh()
        #expect(status.calls == [[.claudeDesktop, .claudeCode]])
    }

    @Test("Remove cleans up the client the assistant owns")
    func removeCleansTheOwnedClient() async {
        let owners = FakeOwnerStore()
        owners.owners[.claudeDesktop] = 1
        let writer = FakeWriter()
        writer.holdRemove = true
        daemon.list = [info(id: 1)]
        let status = FakeStatus()
        let m = ownedModel(owners: owners, status: status, cleanups: [.claudeDesktop: writer])
        await m.remove(1)
        #expect(await waitUntil { writer.isHoldingRemove })
        // The refresh reads once. The cleanup's reload waits for the cleanup.
        #expect(status.calls.count == 1)
        writer.releaseRemove()
        await m.waitForCleanupsForTesting()
        #expect(writer.removes == 1)
        #expect(owners.owner(of: .claudeDesktop) == nil)
        #expect(status.calls.count == 2)
        #expect(status.calls.last == [])
        #expect(m.cleanupTaskCountForTesting == 0)
    }

    @Test("a cleanup waiting behind a newer setup leaves the newer entry alone")
    func aCleanupWaitingBehindANewSetupLeavesItAlone() async {
        let owners = FakeOwnerStore()
        owners.owners[.claudeDesktop] = 1
        let locks = ClientLocks()
        let writer = FakeWriter()
        writer.hold = true
        daemon.nextId = 5
        let s = setup(owners: owners, locks: locks)
        await s.add(name: "Claude", limits: .defaults)
        let up = Task { await s.setUp(.claudeDesktop, using: writer, helperPath: Self.helper) }
        #expect(await waitUntil { writer.isHolding })
        let m = ownedModel(owners: owners, cleanups: [.claudeDesktop: writer], locks: locks)
        await m.remove(1)
        #expect(await waitUntil { locks.waitingForTesting(.claudeDesktop) == 1 })
        writer.release()
        #expect(await up.value == .written)
        await m.waitForCleanupsForTesting()
        #expect(writer.removes == 0)
        #expect(owners.owner(of: .claudeDesktop) == 5)
        #expect(writer.events == ["write"])
    }

    @Test("Remove during that assistant's running write cleans up after the write records it")
    func removeDuringItsOwnWriteCleansUpAfterIt() async {
        let owners = FakeOwnerStore()
        let locks = ClientLocks()
        let writer = FakeWriter()
        writer.hold = true
        daemon.nextId = 5
        let s = setup(owners: owners, locks: locks)
        await s.add(name: "Claude", limits: .defaults)
        let up = Task { await s.setUp(.claudeDesktop, using: writer, helperPath: Self.helper) }
        #expect(await waitUntil { writer.isHolding })
        let m = ownedModel(owners: owners, cleanups: [.claudeDesktop: writer], locks: locks)
        await m.remove(5)
        #expect(await waitUntil { locks.waitingForTesting(.claudeDesktop) == 1 })
        writer.release()
        #expect(await up.value == .written)
        await m.waitForCleanupsForTesting()
        #expect(writer.events == ["write", "remove"])
        #expect(owners.owner(of: .claudeDesktop) == nil)
    }

    @Test("Remove doesn't wait for the client cleanup")
    func removeDoesNotWaitForCleanup() async {
        let owners = FakeOwnerStore()
        owners.owners[.claudeDesktop] = 1
        let writer = FakeWriter()
        writer.holdRemove = true
        let m = ownedModel(owners: owners, cleanups: [.claudeDesktop: writer])
        await m.remove(1)
        #expect(await waitUntil { writer.isHoldingRemove })
        writer.releaseRemove()
        await m.waitForCleanupsForTesting()
        #expect(writer.removes == 1)
    }

    @Test("a new setup waits for an old cleanup of the same client")
    func aNewSetupWaitsForAnOldCleanup() async {
        let owners = FakeOwnerStore()
        owners.owners[.claudeDesktop] = 1
        let locks = ClientLocks()
        let writer = FakeWriter()
        writer.holdRemove = true
        let m = ownedModel(owners: owners, cleanups: [.claudeDesktop: writer], locks: locks)
        await m.remove(1)
        #expect(await waitUntil { writer.isHoldingRemove })
        daemon.nextId = 5
        let s = setup(owners: owners, locks: locks)
        await s.add(name: "Claude", limits: .defaults)
        let up = Task { await s.setUp(.claudeDesktop, using: writer, helperPath: Self.helper) }
        #expect(await waitUntil { s.writePending })
        #expect(writer.entries.isEmpty)
        writer.releaseRemove()
        #expect(await up.value == .written)
        await m.waitForCleanupsForTesting()
        #expect(writer.events == ["remove", "write"])
        #expect(owners.owner(of: .claudeDesktop) == 5)
        #expect(writer.entries.count == 1)
    }

    @Test("Remove leaves another assistant's client alone")
    func removeLeavesAnotherOwnersClientAlone() async {
        let owners = FakeOwnerStore()
        owners.owners[.claudeDesktop] = 2
        let writer = FakeWriter()
        let m = ownedModel(owners: owners, cleanups: [.claudeDesktop: writer])
        await m.remove(1)
        await m.waitForCleanupsForTesting()
        #expect(writer.removes == 0)
        #expect(owners.owner(of: .claudeDesktop) == 2)
    }

    @Test("a failed cleanup shows a message and still removes the assistant")
    func cleanupFailureShowsAMessageAndStillRemoves() async {
        let owners = FakeOwnerStore()
        owners.owners[.claudeDesktop] = 1
        let writer = FakeWriter()
        writer.removeSucceeds = false
        let m = ownedModel(owners: owners, cleanups: [.claudeDesktop: writer])
        await m.remove(1)
        await m.waitForCleanupsForTesting()
        #expect(m.cleanupFailure == .claudeDesktop)
        #expect(daemon.removes == [1])
        daemon.holdRemove = true
        let next = Task { await m.remove(2) }
        #expect(await waitUntil { daemon.removes == [1, 2] })
        #expect(m.cleanupFailure == nil)
        daemon.releaseRemove()
        await next.value
    }

    @Test("a second setup takes the owner")
    func secondSetupTakesTheOwner() async {
        let owners = FakeOwnerStore()
        let status = FakeStatus()
        status.states = [.claudeDesktop: .setUp]
        let writer = FakeWriter()
        for _ in 0..<2 {
            let s = setup(owners: owners)
            await s.add(name: "Claude", limits: .defaults)
            #expect(await s.setUp(.claudeDesktop, using: writer, helperPath: Self.helper) == .written)
        }
        daemon.list = [info(id: 1), info(id: 2)]
        let m = ownedModel(owners: owners, status: status)
        await m.refresh()
        #expect(m.rows[0].clients.isEmpty)
        #expect(m.rows[1].clients == [.claudeDesktop: .setUp])
    }

    @MainActor
    final class OpenLog { var calls: [(String, AssistantLimits)] = [] }

    @Test("a confirmed Set Up Again removes, then opens Add with the old values")
    func setUpAgainConfirmedRemovesThenOpensTheOldValues() async {
        let m = ownedModel(owners: FakeOwnerStore())
        let log = OpenLog()
        #expect(await m.runSetUpAgain(row(3), confirmed: true) { log.calls.append(($0, $1)) } == nil)
        #expect(daemon.removes == [3])
        #expect(daemon.adds.isEmpty)
        #expect(log.calls.count == 1)
        #expect(log.calls.first?.0 == "A3")
        #expect(log.calls.first?.1 == .defaults)
    }

    @Test("Set Up Again opens nothing when the remove fails")
    func setUpAgainOpensNothingWhenTheRemoveFails() async {
        daemon.removeError = IPCError.connectionClosed
        let m = ownedModel(owners: FakeOwnerStore())
        let log = OpenLog()
        #expect(await m.runSetUpAgain(row(3), confirmed: true) { log.calls.append(($0, $1)) } == .notConnected)
        #expect(log.calls.isEmpty)
    }

    @Test("a declined Set Up Again sends nothing")
    func setUpAgainDeclinedSendsNothing() async {
        let m = ownedModel(owners: FakeOwnerStore())
        let log = OpenLog()
        await m.runSetUpAgain(row(3), confirmed: false) { log.calls.append(($0, $1)) }
        #expect(daemon.removes.isEmpty)
        #expect(daemon.adds.isEmpty)
        #expect(log.calls.isEmpty)
    }

    @Test("Set Up Again's steps need a confirm")
    func setUpAgainStepsNeedAConfirm() {
        #expect(AssistantsModel.setUpAgainSteps(for: row(3), confirmed: false).isEmpty)
        #expect(AssistantsModel.setUpAgainSteps(for: row(3), confirmed: true)
                == [.remove(3), .openAdd(name: "A3", limits: .defaults)])
    }

    @Test("a row and a Set Up Again step never print the assistant's name")
    func rowAndStepNeverPrintTheName() {
        let row = AssistantsModel.Row(id: 3, name: "SECRETNAME", limits: .defaults, lastUse: "", approval: "",
                                      showsRenew: false)
        let step = AssistantsModel.SetUpAgainStep.openAdd(name: "SECRETNAME", limits: .defaults)
        #expect(row.name == "SECRETNAME")
        expectNeverPrinted("SECRETNAME", in: row)
        expectNeverPrinted("SECRETNAME", in: step)
        expectNeverPrinted("SECRETNAME", in: [step, .remove(3)])
        #expect(String(describing: step).contains("limits:"))
    }

    @Test("Set Up Again cleans up as Remove does")
    func setUpAgainCleansUpLikeRemove() async {
        let owners = FakeOwnerStore()
        owners.owners[.claudeDesktop] = 1
        let writer = FakeWriter()
        let m = ownedModel(owners: owners, cleanups: [.claudeDesktop: writer])
        #expect(await m.removeForSetUpAgain(1) == nil)
        #expect(daemon.removes == [1])
        await m.waitForCleanupsForTesting()
        #expect(writer.removes == 1)
        #expect(owners.owner(of: .claudeDesktop) == nil)
    }

    @Test("a failed remove leaves the client alone")
    func failedRemoveLeavesTheClientAlone() async {
        daemon.removeError = IPCError.connectionClosed
        let owners = FakeOwnerStore()
        owners.owners[.claudeDesktop] = 1
        let writer = FakeWriter()
        let m = ownedModel(owners: owners, cleanups: [.claudeDesktop: writer])
        await m.remove(1)
        await m.waitForCleanupsForTesting()
        #expect(writer.removes == 0)
        #expect(owners.owner(of: .claudeDesktop) == 1)
    }

    @Test("Set Up Again stops when the remove fails")
    func setUpAgainStopsWhenTheRemoveFails() async {
        daemon.removeError = IPCError.connectionClosed
        let m = ownedModel(owners: FakeOwnerStore())
        #expect(await m.removeForSetUpAgain(1) == .notConnected)
    }
}
#endif
