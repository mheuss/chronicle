#if CHRONICLE_ASSISTANTS
import Foundation

/// The assistant list and the read log. Limit changes go through `ApprovalGate`, never here.
@MainActor @Observable
final class AssistantsModel {
    enum ListState: Equatable { case loading, loaded, unavailable, failed }
    enum SocketState: Equatable { case ok, noAssistants, closed, pathTooLong, listUnavailable, failed, loading }

    /// Nothing prints its name.
    struct Row: Equatable, Identifiable {
        let id: Int64
        private let redactedName: RedactedText
        let limits: AssistantLimits
        let lastUse: String
        let approval: String
        let showsRenew: Bool
        /// Each client this assistant owns, with whether it still has Chronicle's entry.
        var clients: [AssistantClient: ClientEntryState]

        var name: String { redactedName.value }
        var showsSetUpAgain: Bool { clients.values.contains(.missing) }

        init(id: Int64, name: String, limits: AssistantLimits, lastUse: String, approval: String,
             showsRenew: Bool, clients: [AssistantClient: ClientEntryState] = [:]) {
            self.id = id
            self.redactedName = RedactedText(name)
            self.limits = limits
            self.lastUse = lastUse
            self.approval = approval
            self.showsRenew = showsRenew
            self.clients = clients
        }
    }

    /// Prints `openAdd` without its name. Its Mirror is empty.
    enum SetUpAgainStep: Equatable, CustomStringConvertible, CustomDebugStringConvertible, CustomReflectable {
        case remove(Int64)
        case openAdd(name: String, limits: AssistantLimits)

        var description: String {
            switch self {
            case .remove(let id): "remove(\(id))"
            case .openAdd(_, let limits): "openAdd(…, limits: \(limits))"
            }
        }

        var debugDescription: String { description }
        var customMirror: Mirror { Mirror(self, children: [], displayStyle: .enum) }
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
    private(set) var clientStates: [AssistantClient: ClientEntryState] = [:]
    /// Which assistant owns each client, as of the last status read. The owner store isn't
    /// observed, so rows read this copy to redraw when an owner moves.
    private(set) var clientOwners: [AssistantClient: Int64] = [:]
    /// The client whose entry a Remove couldn't take out. The assistant itself is gone.
    private(set) var cleanupFailure: AssistantClient?

    @ObservationIgnored private let daemon: any AssistantDaemonClient
    @ObservationIgnored private let owners: (any ClientOwnerStore)?
    @ObservationIgnored private let status: (any ClientStatusReading)?
    @ObservationIgnored private let cleanups: [AssistantClient: any ClientWriter]
    @ObservationIgnored private let locks: ClientLocks
    @ObservationIgnored private var cleanupTasks: [UUID: Task<Void, Never>] = [:]
    @ObservationIgnored private var statusGeneration = 0
    @ObservationIgnored private let dateText: (Int64) -> String
    @ObservationIgnored private var listGeneration = 0
    @ObservationIgnored private var readsGeneration = 0
    @ObservationIgnored private var readsLoading = false

    init(daemon: any AssistantDaemonClient,
         dateText: @escaping (Int64) -> String = AssistantsModel.defaultDateText,
         owners: (any ClientOwnerStore)? = nil, status: (any ClientStatusReading)? = nil,
         cleanups: [AssistantClient: any ClientWriter] = [:], locks: ClientLocks = ClientLocks()) {
        self.daemon = daemon
        self.dateText = dateText
        self.owners = owners
        self.status = status
        self.cleanups = cleanups
        self.locks = locks
    }

    nonisolated static func defaultDateText(_ ms: Int64) -> String {
        Date(timeIntervalSince1970: Double(ms) / 1000).formatted(date: .abbreviated, time: .shortened)
    }

    var rows: [Row] {
        assistants.map { a in
            Row(id: a.id, name: a.name, limits: a.limits,
                lastUse: a.lastUsedAtMs.map { "Last used \(dateText($0))" } ?? AssistantsCopy.notUsedYet,
                approval: a.expired ? AssistantsCopy.expired : "Approval ends \(dateText(a.expiresAtMs))",
                showsRenew: a.expired, clients: clients(ownedBy: a.id))
        }
    }

    private func clients(ownedBy id: Int64) -> [AssistantClient: ClientEntryState] {
        var owned: [AssistantClient: ClientEntryState] = [:]
        for client in AssistantClient.allCases where clientOwners[client] == id {
            owned[client] = clientStates[client] ?? .unknown
        }
        return owned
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
        await loadClientStates()
        await loadFirstReads()
    }

    /// Asks the status reader once for every client that has an owner.
    func loadClientStates() async {
        guard let owners, let status else { return }
        statusGeneration += 1
        let generation = statusGeneration
        let ownerIds = Dictionary(uniqueKeysWithValues: AssistantClient.allCases.compactMap { client in
            owners.owner(of: client).map { (client, $0) }
        })
        let states = await status.states(for: Set(ownerIds.keys))
        // An older read that ends last could show a state from before a cleanup or a setup.
        guard generation == statusGeneration else { return }
        clientOwners = ownerIds
        clientStates = states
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

    /// Removes the assistant. Returns this call's failure, so rows removed at once each get their own.
    @discardableResult
    func remove(_ id: Int64) async -> AssistantFailure? {
        cleanupFailure = nil
        var failure: AssistantFailure?
        do {
            _ = try await daemon.assistantRemove(id: id)
        } catch {
            failure = AssistantFailure(error, sent: false)
        }
        if failure == nil { startCleanups(for: id) }
        await refresh()
        return failure
    }

    /// Takes Chronicle's entry out of each client `id` owned, each under that client's lock. Remove doesn't wait.
    /// The owner is read under the lock, since a write still running for `id` records it there.
    private func startCleanups(for id: Int64) {
        guard let owners else { return }
        for client in AssistantClient.allCases {
            let writer = cleanups[client]
            let locks = self.locks
            let key = UUID()
            cleanupTasks[key] = Task { [weak self] in
                let cleaned = await locks.with(client) { () async -> Bool in
                    // A newer assistant may own the client by now. Then its entry stays.
                    guard owners.owner(of: client) == id else { return false }
                    owners.clearOwner(of: client)
                    if let writer, !(await writer.removeEntry()) { self?.cleanupFailure = client }
                    return true
                }
                if cleaned == true { await self?.loadClientStates() }
                self?.cleanupTasks[key] = nil
            }
        }
    }

    #if DEBUG
    func waitForCleanupsForTesting() async {
        // Await a snapshot, so a task that failed to remove itself can't spin this loop.
        for task in Array(cleanupTasks.values) { await task.value }
    }

    var cleanupTaskCountForTesting: Int { cleanupTasks.count }
    #endif

    /// Set Up Again's remove. Returns its failure, or nil when the assistant is gone, so the new Add can open.
    func removeForSetUpAgain(_ id: Int64) async -> AssistantFailure? {
        await remove(id)
    }

    nonisolated static func setUpAgainSteps(for row: Row, confirmed: Bool) -> [SetUpAgainStep] {
        guard confirmed else { return [] }
        return [.remove(row.id), .openAdd(name: row.name, limits: row.limits)]
    }

    /// Runs Set Up Again's steps. Returns the remove's failure, and then opens nothing.
    @discardableResult
    func runSetUpAgain(_ row: Row, confirmed: Bool, openAdd: (String, AssistantLimits) -> Void) async -> AssistantFailure? {
        for step in Self.setUpAgainSteps(for: row, confirmed: confirmed) {
            switch step {
            case .remove(let id): if let failure = await removeForSetUpAgain(id) { return failure }
            case .openAdd(let name, let limits): openAdd(name, limits)
            }
        }
        return nil
    }
}
#endif
