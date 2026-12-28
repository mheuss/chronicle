#if CHRONICLE_ASSISTANTS
import Foundation

/// The assistant list and the read log. Limit changes go through `ApprovalGate`, never here.
@MainActor @Observable
final class AssistantsModel {
    enum ListState: Equatable { case loading, loaded, unavailable, failed }
    enum SocketState: Equatable { case ok, noAssistants, closed, pathTooLong, listUnavailable, failed, loading }

    struct Row: Equatable, Identifiable {
        let id: Int64
        let name: String
        let limits: AssistantLimits
        let lastUse: String
        let approval: String
        let showsRenew: Bool
    }

    static let readsPageSize: UInt32 = 50

    private(set) var assistants: [AssistantInfo] = []
    private(set) var listState: ListState = .loading
    private(set) var socketOpen: Bool?
    private(set) var pathTooLong = false
    private(set) var reads: [AssistantReadEntry] = []
    private(set) var readsFilter: Int64?
    private(set) var readsEnd = false
    private(set) var readsFailed = false
    private(set) var removeFailure: AssistantFailure?

    @ObservationIgnored private let daemon: any AssistantDaemonClient
    @ObservationIgnored private let dateText: (Int64) -> String
    @ObservationIgnored private var listGeneration = 0
    @ObservationIgnored private var readsGeneration = 0
    @ObservationIgnored private var readsLoading = false

    init(daemon: any AssistantDaemonClient,
         dateText: @escaping (Int64) -> String = AssistantsModel.defaultDateText) {
        self.daemon = daemon
        self.dateText = dateText
    }

    nonisolated static func defaultDateText(_ ms: Int64) -> String {
        Date(timeIntervalSince1970: Double(ms) / 1000).formatted(date: .abbreviated, time: .shortened)
    }

    var rows: [Row] {
        assistants.map { a in
            Row(id: a.id, name: a.name, limits: a.limits,
                lastUse: a.lastUsedAtMs.map { "Last used \(dateText($0))" } ?? AssistantsCopy.notUsedYet,
                approval: a.expired ? AssistantsCopy.expired : "Approval ends \(dateText(a.expiresAtMs))",
                showsRenew: a.expired)
        }
    }

    var socketState: SocketState {
        Self.socketState(listState: listState, isEmpty: assistants.isEmpty,
                         socketOpen: socketOpen, pathTooLong: pathTooLong)
    }

    nonisolated static func socketState(listState: ListState, isEmpty: Bool,
                                        socketOpen: Bool?, pathTooLong: Bool) -> SocketState {
        switch listState {
        case .loading: return .loading
        case .unavailable: return .listUnavailable
        case .failed: return .failed
        case .loaded:
            if pathTooLong { return .pathTooLong }
            if isEmpty { return .noAssistants }
            return socketOpen == false ? .closed : .ok
        }
    }

    /// Shows a stored change at once, so the next edit starts from it. A list request already
    /// in flight is dropped, since it may hold the old limits.
    func storeLimits(_ limits: AssistantLimits, for id: Int64) {
        guard let i = assistants.firstIndex(where: { $0.id == id }) else { return }
        let a = assistants[i]
        assistants[i] = AssistantInfo(id: a.id, name: a.name, limits: limits, addedAtMs: a.addedAtMs,
                                      lastUsedAtMs: a.lastUsedAtMs, expiresAtMs: a.expiresAtMs, expired: a.expired)
        listGeneration += 1
    }

    func name(for assistantId: Int64) -> String {
        assistants.first { $0.id == assistantId }?.name ?? AssistantsCopy.removedAssistant
    }

    func refresh() async {
        await loadList()
        await loadFirstReads()
    }

    func loadList() async {
        listGeneration += 1
        let generation = listGeneration
        do {
            let reply = try await daemon.assistantList()
            guard generation == listGeneration else { return }
            assistants = reply.assistants
            socketOpen = reply.socketOpen
            pathTooLong = reply.socketPathTooLong ?? false
            listState = .loaded
        } catch IPCError.daemonError(_, code: .assistantsUnavailable?) {
            guard generation == listGeneration else { return }
            listState = .unavailable
        } catch {
            guard generation == listGeneration else { return }
            listState = .failed
        }
    }

    func setReadsFilter(_ id: Int64?) async {
        readsFilter = id
        reads = []
        readsEnd = true
        readsFailed = false
        await loadFirstReads()
    }

    func loadFirstReads() async {
        readsGeneration += 1
        let generation = readsGeneration
        readsLoading = true
        defer { if generation == readsGeneration { readsLoading = false } }
        do {
            let reply = try await daemon.assistantReads(id: readsFilter, before: nil, limit: Self.readsPageSize)
            guard generation == readsGeneration else { return }
            reads = reply.entries
            readsEnd = reply.entries.count < Int(Self.readsPageSize)
            readsFailed = false
        } catch {
            guard generation == readsGeneration else { return }
            readsEnd = true
            readsFailed = true
        }
    }

    func showMoreReads() async {
        guard !readsLoading, !readsEnd, let last = reads.last else { return }
        let generation = readsGeneration
        readsLoading = true
        defer { if generation == readsGeneration { readsLoading = false } }
        do {
            let reply = try await daemon.assistantReads(
                id: readsFilter, before: ReadCursor(atMs: last.atMs, id: last.id), limit: Self.readsPageSize)
            guard generation == readsGeneration else { return }
            reads += reply.entries
            readsEnd = reply.entries.count < Int(Self.readsPageSize)
            readsFailed = false
        } catch {
            guard generation == readsGeneration else { return }
            readsFailed = true
        }
    }

    func remove(_ id: Int64) async {
        removeFailure = nil
        do {
            _ = try await daemon.assistantRemove(id: id)
        } catch {
            removeFailure = AssistantFailure(error, sent: false)
        }
        await refresh()
    }
}
#endif
