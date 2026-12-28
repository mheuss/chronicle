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
        await model.remove(3)
        #expect(daemon.removes == [3])
        #expect(model.assistants.isEmpty)
        #expect(model.removeFailure == nil)
    }

    @Test("a failed remove says why")
    func failedRemoveSaysWhy() async {
        daemon.removeError = IPCError.daemonError("x", code: .unknownAssistant)
        await model.remove(3)
        #expect(model.removeFailure == .daemon(.unknownAssistant))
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
}
#endif
