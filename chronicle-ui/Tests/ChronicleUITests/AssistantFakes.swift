#if CHRONICLE_ASSISTANTS
import Foundation
@testable import ChronicleUI

@MainActor
final class FakeAssistantDaemon: AssistantDaemonClient {
    var list: [AssistantInfo] = []
    var listError: Error?
    var addError: Error?
    var nextId: Int64 = 1
    private(set) var adds: [(String, AssistantLimits)] = []
    private(set) var changes: [(Int64, AssistantLimits)] = []
    private(set) var renews: [Int64] = []
    private(set) var removes: [Int64] = []
    private(set) var readsCalls: [(id: Int64?, before: ReadCursor?, limit: UInt32)] = []
    var readsError: Error?
    /// When set, each `assistantReads` call waits until `releaseReads` or `failReads` answers it.
    var holdReads = false
    private var readsWaiters: [CheckedContinuation<Result<[AssistantReadEntry], Error>, Never>] = []
    var socketOpen: Bool? = true
    var socketPathTooLong: Bool?
    var readsParked: Int { readsWaiters.count }
    var readsPages: [[AssistantReadEntry]] = []
    var removeError: Error?
    /// When set, `assistantList` waits until `releaseList()` runs.
    var holdList = false
    private var listWaiters: [CheckedContinuation<[AssistantInfo]?, Never>] = []
    var listParked: Int { listWaiters.count }
    /// When set, `assistantAdd` waits until `releaseAdd()` runs.
    var holdAdd = false
    private var addWaiter: CheckedContinuation<Void, Never>?
    private(set) var addStarted = false

    func assistantAdd(name: String, limits: AssistantLimits) async throws -> AssistantAddReply {
        adds.append((name, limits))
        addStarted = true
        if holdAdd { await withCheckedContinuation { (c: CheckedContinuation<Void, Never>) in addWaiter = c } }
        if let addError { throw addError }
        defer { nextId += 1 }
        let json = #"{"ok":true,"id":\#(nextId),"token":"chra_test"}"#
        let d = JSONDecoder(); d.keyDecodingStrategy = .convertFromSnakeCase
        return try d.decode(AssistantAddReply.self, from: Data(json.utf8))
    }
    func releaseAdd() { addWaiter?.resume(); addWaiter = nil }
    /// When set, `assistantRemove` waits until `releaseRemove()` runs.
    var holdRemove = false
    private var removeWaiter: CheckedContinuation<Void, Never>?
    private(set) var removeStarted = false
    func releaseRemove() { removeWaiter?.resume(); removeWaiter = nil }

    /// Answers the parked list call at `index`, with `assistants` or else `list` as it is now.
    func releaseList(at index: Int = 0, with assistants: [AssistantInfo]? = nil) {
        guard listWaiters.indices.contains(index) else { return }
        listWaiters.remove(at: index).resume(returning: assistants)
    }

    /// Answers the parked reads call at `index` with `entries`.
    func releaseReads(at index: Int = 0, with entries: [AssistantReadEntry]) {
        guard readsWaiters.indices.contains(index) else { return }
        readsWaiters.remove(at: index).resume(returning: .success(entries))
    }

    /// Fails the parked reads call at `index` with `error`.
    func failReads(at index: Int = 0, with error: Error) {
        guard readsWaiters.indices.contains(index) else { return }
        readsWaiters.remove(at: index).resume(returning: .failure(error))
    }

    func assistantList() async throws -> AssistantListReply {
        var chosen: [AssistantInfo]?
        if holdList {
            chosen = await withCheckedContinuation { (c: CheckedContinuation<[AssistantInfo]?, Never>) in
                listWaiters.append(c)
            }
        }
        if let listError { throw listError }
        return AssistantListReply(ok: true, assistants: chosen ?? list, socketOpen: socketOpen,
                                  socketPathTooLong: socketPathTooLong)
    }
    func assistantChange(id: Int64, limits: AssistantLimits) async throws -> AssistantChangeReply {
        changes.append((id, limits)); return AssistantChangeReply(ok: true, limits: limits)
    }
    func assistantRenew(id: Int64) async throws -> AssistantRenewReply {
        renews.append(id); return AssistantRenewReply(ok: true, expiresAtMs: 1)
    }
    func assistantRemove(id: Int64) async throws -> AssistantRemoveReply {
        removes.append(id)
        removeStarted = true
        if holdRemove { await withCheckedContinuation { (c: CheckedContinuation<Void, Never>) in removeWaiter = c } }
        if let removeError { throw removeError }
        return AssistantRemoveReply(ok: true)
    }
    func assistantReads(id: Int64?, before: ReadCursor?, limit: UInt32) async throws -> AssistantReadsReply {
        readsCalls.append((id, before, limit))
        if holdReads {
            let result = await withCheckedContinuation {
                (c: CheckedContinuation<Result<[AssistantReadEntry], Error>, Never>) in
                readsWaiters.append(c)
            }
            return AssistantReadsReply(ok: true, entries: try result.get())
        }
        if let readsError { throw readsError }
        return AssistantReadsReply(ok: true, entries: readsPages.isEmpty ? [] : readsPages.removeFirst())
    }
}

@MainActor
final class FakeApprover: Approver {
    var answer: ApprovalAnswer = .approved
    var hold = false
    /// When false, `cancel()` only counts, so a test can answer after a cancel.
    var cancelReleases = true
    private(set) var reasons: [String] = []
    private(set) var cancels = 0
    private var waiter: CheckedContinuation<ApprovalAnswer, Never>?

    func approve(reason: String) async -> ApprovalAnswer {
        reasons.append(reason)
        guard hold else { return answer }
        return await withCheckedContinuation { (c: CheckedContinuation<ApprovalAnswer, Never>) in waiter = c }
    }
    func release(_ answer: ApprovalAnswer) { waiter?.resume(returning: answer); waiter = nil }
    func cancel() {
        cancels += 1
        if cancelReleases { release(.refused) }
    }
}

func readEntry(id: Int64, assistantId: Int64 = 1, atMs: Int64? = nil) -> AssistantReadEntry {
    AssistantReadEntry(id: id, assistantId: assistantId, atMs: atMs ?? 10_000 - id, tool: "search",
                       query: "q", resultCount: 1, fromMs: nil, toMs: nil, tokens: 10)
}

func info(id: Int64, name: String = "Claude", limits: AssistantLimits = .defaults,
          lastUsed: Int64? = nil, expired: Bool = false) -> AssistantInfo {
    AssistantInfo(id: id, name: name, limits: limits, addedAtMs: 0,
                  lastUsedAtMs: lastUsed, expiresAtMs: 1_000, expired: expired)
}

/// A flag an observation callback can set from any thread.
nonisolated final class Flag: @unchecked Sendable {
    private let lock = NSLock()
    private var set_ = false
    var value: Bool { lock.withLock { set_ } }
    func set() { lock.withLock { set_ = true } }
}

@MainActor
final class FakeOwnerStore: ClientOwnerStore {
    var owners: [AssistantClient: Int64] = [:]
    func owner(of client: AssistantClient) -> Int64? { owners[client] }
    func setOwner(_ id: Int64, for client: AssistantClient) { owners[client] = id }
    func clearOwner(of client: AssistantClient) { owners[client] = nil }
}

@MainActor
final class FakeWriter: ClientWriter {
    let client: AssistantClient
    var results: [ClientWriteResult] = [.written]
    var hold = false
    private(set) var entries: [ClientServerEntry] = []
    private(set) var removes = 0
    /// "write" and "remove", in the order they started.
    private(set) var events: [String] = []
    var removeSucceeds = true
    var holdRemove = false
    private var waiter: CheckedContinuation<Void, Never>?
    private var removeWaiter: CheckedContinuation<Void, Never>?
    var isHolding: Bool { waiter != nil }
    var isHoldingRemove: Bool { removeWaiter != nil }
    init(_ client: AssistantClient = .claudeDesktop) { self.client = client }
    func write(_ entry: ClientServerEntry) async -> ClientWriteResult {
        entries.append(entry)
        events.append("write")
        if hold { await withCheckedContinuation { (c: CheckedContinuation<Void, Never>) in waiter = c } }
        return results.isEmpty ? .written : results.removeFirst()
    }
    func release() { waiter?.resume(); waiter = nil }
    func releaseRemove() { removeWaiter?.resume(); removeWaiter = nil }
    func removeEntry() async -> Bool {
        removes += 1
        events.append("remove")
        if holdRemove { await withCheckedContinuation { (c: CheckedContinuation<Void, Never>) in removeWaiter = c } }
        return removeSucceeds
    }
}

@MainActor
final class FakeStatus: ClientStatusReading {
    var states: [AssistantClient: ClientEntryState] = [:]
    private(set) var calls: [Set<AssistantClient>] = []
    func states(for clients: Set<AssistantClient>) async -> [AssistantClient: ClientEntryState] {
        calls.append(clients)
        return states.filter { clients.contains($0.key) }
    }
}
#endif
