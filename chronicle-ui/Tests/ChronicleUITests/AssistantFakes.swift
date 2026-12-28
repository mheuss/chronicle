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
    private(set) var readsCalls: [(Int64?, ReadCursor?)] = []
    var readsPages: [[AssistantReadEntry]] = []
    var removeError: Error?
    /// When set, `assistantList` waits until `releaseList()` runs.
    var holdList = false
    private var listWaiters: [CheckedContinuation<Void, Never>] = []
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

    func releaseList() { if !listWaiters.isEmpty { listWaiters.removeFirst().resume() } }

    func assistantList() async throws -> AssistantListReply {
        if holdList { await withCheckedContinuation { (c: CheckedContinuation<Void, Never>) in listWaiters.append(c) } }
        if let listError { throw listError }
        return AssistantListReply(ok: true, assistants: list, socketOpen: true, socketPathTooLong: nil)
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
        readsCalls.append((id, before))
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

func info(id: Int64, name: String = "Claude", limits: AssistantLimits = .defaults,
          lastUsed: Int64? = nil, expired: Bool = false) -> AssistantInfo {
    AssistantInfo(id: id, name: name, limits: limits, addedAtMs: 0,
                  lastUsedAtMs: lastUsed, expiresAtMs: 1_000, expired: expired)
}
#endif
