#if CHRONICLE_ASSISTANTS
import Foundation

/// A new assistant's token, held in memory until it is handed over once.
@MainActor @Observable
final class TokenHandover {
    let id: Int64
    private(set) var handedOver = false
    @ObservationIgnored private var token: AssistantToken?
    @ObservationIgnored private var abandoned = false
    @ObservationIgnored private var removeFailed = false
    @ObservationIgnored private let daemon: any AssistantDaemonClient

    init(id: Int64, token: AssistantToken, daemon: any AssistantDaemonClient) {
        self.id = id
        self.token = token
        self.daemon = daemon
    }

    /// The token, once. `AssistantSetup` is the only caller.
    func take() -> AssistantToken? {
        guard !abandoned, let token else { return nil }
        self.token = nil
        handedOver = true
        return token
    }

    /// Copies the token. The token is dropped only when the write succeeds.
    func copy(using clearer: ClipboardClearer) -> Bool {
        guard !abandoned, let token, clearer.copy(token) else { return false }
        self.token = nil
        handedOver = true
        return true
    }

    /// Removes the assistant when its token was never handed over. Runs at most once.
    /// Returns false when the remove request failed, so the assistant may still be on
    /// the list. Calls after it returns send nothing and give the same answer.
    @discardableResult
    func abandon() async -> Bool {
        guard !handedOver, !abandoned else { return !removeFailed }
        abandoned = true
        token = nil
        do {
            _ = try await daemon.assistantRemove(id: id)
            return true
        } catch {
            removeFailed = true
            return false
        }
    }
}
#endif
