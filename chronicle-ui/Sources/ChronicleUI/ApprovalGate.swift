#if CHRONICLE_ASSISTANTS
import Foundation
import LocalAuthentication

/// The assistant requests, behind a protocol so tests can use a fake.
@MainActor
protocol AssistantDaemonClient: AnyObject {
    func assistantAdd(name: String, limits: AssistantLimits) async throws -> AssistantAddReply
    func assistantList() async throws -> AssistantListReply
    func assistantChange(id: Int64, limits: AssistantLimits) async throws -> AssistantChangeReply
    func assistantRenew(id: Int64) async throws -> AssistantRenewReply
    func assistantRemove(id: Int64) async throws -> AssistantRemoveReply
    func assistantReads(id: Int64?, before: ReadCursor?, limit: UInt32) async throws -> AssistantReadsReply
}

extension DaemonConnection: AssistantDaemonClient {}

enum ApprovalAnswer: Equatable, Sendable { case approved, refused }

/// Asks a person to approve one change.
@MainActor
protocol Approver: AnyObject {
    func approve(reason: String) async -> ApprovalAnswer
    /// Ends a prompt that is still open. Its `approve` then returns `.refused`.
    func cancel()
}

/// Touch ID or the Mac password, through a fresh `LAContext` for each change.
@MainActor
final class DeviceOwnerApprover: Approver {
    private var context: LAContext?

    func approve(reason: String) async -> ApprovalAnswer {
        let context = LAContext()
        context.touchIDAuthenticationAllowableReuseDuration = 0
        self.context = context
        defer {
            context.invalidate()
            if self.context === context { self.context = nil }
        }
        var error: NSError?
        guard context.canEvaluatePolicy(.deviceOwnerAuthentication, error: &error) else { return .refused }
        let ok: Bool = await withCheckedContinuation { (cont: CheckedContinuation<Bool, Never>) in
            context.evaluatePolicy(.deviceOwnerAuthentication, localizedReason: reason) { success, _ in
                cont.resume(returning: success)
            }
        }
        return ok ? .approved : .refused
    }

    func cancel() { context?.invalidate() }
}

/// The only path that adds, renews or changes an assistant. One approval at a time.
@MainActor @Observable
final class ApprovalGate {
    enum AddOutcome {
        case added(TokenHandover, socketPathTooLong: Bool)
        case busy, refused, cancelled
        case failed(AssistantFailure)
    }

    enum ChangeOutcome: Equatable {
        case stored(AssistantLimits)
        case unchanged, busy, refused, cancelled, unknownAssistant
        case failed(AssistantFailure)
    }

    enum RenewOutcome: Equatable {
        case renewed(expiresAtMs: Int64)
        case busy, refused, cancelled, unknownAssistant, notExpired
        case failed(AssistantFailure)
    }

    private(set) var isBusy = false
    @ObservationIgnored private var cancelled = false
    private let daemon: any AssistantDaemonClient
    private let approver: any Approver

    init(daemon: any AssistantDaemonClient, approver: any Approver) {
        self.daemon = daemon
        self.approver = approver
    }

    /// Stops the running approval. A request already sent still completes.
    func cancel() {
        guard isBusy else { return }
        cancelled = true
        approver.cancel()
    }

    func add(name: String, limits: AssistantLimits,
             onSend: @MainActor () -> Void = {}) async -> AddOutcome {
        guard begin() else { return .busy }
        defer { isBusy = false }
        let answer = await approver.approve(reason: AssistantsCopy.addReason(name: name, limits: limits))
        if cancelled { return .cancelled }
        guard answer == .approved else { return .refused }
        onSend()
        do {
            let reply = try await daemon.assistantAdd(name: name, limits: limits)
            return .added(TokenHandover(id: reply.id, token: reply.token, daemon: daemon),
                          socketPathTooLong: reply.socketPathTooLong ?? false)
        } catch {
            return .failed(AssistantFailure(error, sent: true))
        }
    }

    func change(id: Int64, to new: AssistantLimits) async -> ChangeOutcome {
        guard begin() else { return .busy }
        defer { isBusy = false }
        let current: AssistantInfo
        switch await fresh(id) {
        case .success(let found?): current = found
        case .success(nil): return .unknownAssistant
        case .failure(let failure): return .failed(failure)
        }
        if cancelled { return .cancelled }
        switch Loosening.judge(current: current.limits, new: new) {
        case .unchanged: return .unchanged
        case .tightens: break
        case .loosens:
            let answer = await approver.approve(reason: AssistantsCopy.loosenReason(name: current.name, limits: new))
            if cancelled { return .cancelled }
            guard answer == .approved else { return .refused }
        }
        do {
            return .stored(try await daemon.assistantChange(id: id, limits: new).limits)
        } catch {
            return .failed(AssistantFailure(error, sent: false))
        }
    }

    func renew(id: Int64) async -> RenewOutcome {
        guard begin() else { return .busy }
        defer { isBusy = false }
        let current: AssistantInfo
        switch await fresh(id) {
        case .success(let found?): current = found
        case .success(nil): return .unknownAssistant
        case .failure(let failure): return .failed(failure)
        }
        if cancelled { return .cancelled }
        guard current.expired else { return .notExpired }
        let answer = await approver.approve(reason: AssistantsCopy.renewReason(name: current.name, limits: current.limits))
        if cancelled { return .cancelled }
        guard answer == .approved else { return .refused }
        do {
            return .renewed(expiresAtMs: try await daemon.assistantRenew(id: id).expiresAtMs)
        } catch {
            return .failed(AssistantFailure(error, sent: false))
        }
    }

    private func begin() -> Bool {
        guard !isBusy else { return false }
        isBusy = true
        cancelled = false
        return true
    }

    private func fresh(_ id: Int64) async -> Result<AssistantInfo?, AssistantFailure> {
        do {
            return .success(try await daemon.assistantList().assistants.first { $0.id == id })
        } catch {
            return .failure(AssistantFailure(error, sent: false))
        }
    }
}
#endif

#if CHRONICLE_ASSISTANTS
@MainActor
final class TokenHandover {
    let id: Int64
    private var token: AssistantToken?
    private let daemon: any AssistantDaemonClient

    init(id: Int64, token: AssistantToken, daemon: any AssistantDaemonClient) {
        self.id = id
        self.token = token
        self.daemon = daemon
    }
}
#endif
