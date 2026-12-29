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

    /// True while a client write runs. Copy and a second write wait for it.
    private(set) var isOperating = false

    /// Copies the token. The token is dropped only when the write succeeds.
    func copy(using clearer: ClipboardClearer) -> Bool {
        guard !isOperating, !abandoned, let token, clearer.copy(token) else { return false }
        self.token = nil
        handedOver = true
        return true
    }

    /// Hands a client writer this assistant's entry. The token is dropped only on `.written`.
    func use(command: String, _ write: (ClientServerEntry) async -> ClientWriteResult) async -> ClientWriteResult {
        guard !isOperating else { return .busy }
        guard !abandoned, let token else { return .failed(.interrupted) }
        isOperating = true
        defer { isOperating = false }
        let result = await write(ClientServerEntry(command: command, token: token))
        if result == .written {
            self.token = nil
            handedOver = true
        }
        return result
    }

    /// Removes the assistant if its token was never handed over. Runs at most once.
    /// False means the remove failed. Calls after it returns give the same answer.
    @discardableResult
    func abandon() async -> Bool {
        guard !handedOver, !abandoned else { return !removeFailed }
        if isOperating { return true }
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
