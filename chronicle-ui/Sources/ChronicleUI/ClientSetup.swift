#if CHRONICLE_ASSISTANTS
import Foundation

/// An assistant app Chronicle can set up with one click.
enum AssistantClient: String, CaseIterable, Codable, Sendable {
    case claudeDesktop = "claude-desktop"
    case claudeCode = "claude-code"
}

/// Shared by the writers and the status reader, so the two can't drift apart.
enum ClientConfig {
    nonisolated static let serverName = "chronicle"

    nonisolated static func claudeCodePath(environment: [String: String], home: String) -> String {
        let dir = environment["CLAUDE_CONFIG_DIR"].flatMap { $0.isEmpty ? nil : $0 } ?? home
        return (dir as NSString).appendingPathComponent(".claude.json")
    }
}

/// Why a client write didn't happen.
enum ClientWriteFailure: Error, Equatable, Sendable {
    case desktopRunning, desktopNotFound, fileIsLink, fileNotRegular, fileUnreadable, fileTooLarge
    case serversNotObject, saveFailed, noHelper
    case claudeNotFound, claudeTooOld, claudeTimedOut, claudeCouldNotAdd, claudeEntryRemoved
    case interrupted
}

enum ClientWriteResult: Equatable, Sendable {
    case written
    case failed(ClientWriteFailure)
    case busy
}

/// Whether a client still has Chronicle's entry.
enum ClientEntryState: Equatable, Sendable { case setUp, missing, unknown }

/// Writes Chronicle's entry into one client, or removes it.
@MainActor
protocol ClientWriter: AnyObject {
    var client: AssistantClient { get }
    func write(_ entry: ClientServerEntry) async -> ClientWriteResult
    /// Removes Chronicle's entry. True when the client no longer has it.
    func removeEntry() async -> Bool
}

/// Which assistant owns Chronicle's entry in each client.
@MainActor
protocol ClientOwnerStore: AnyObject {
    func owner(of client: AssistantClient) -> Int64?
    func setOwner(_ id: Int64, for client: AssistantClient)
    func clearOwner(of client: AssistantClient)
}

/// Owners kept in memory only.
@MainActor
final class InMemoryOwnerStore: ClientOwnerStore {
    private var owners: [AssistantClient: Int64] = [:]
    func owner(of client: AssistantClient) -> Int64? { owners[client] }
    func setOwner(_ id: Int64, for client: AssistantClient) { owners[client] = id }
    func clearOwner(of client: AssistantClient) { owners[client] = nil }
}

/// One holder at a time for each client, in arrival order. A cancelled waiter leaves the queue.
@MainActor
final class ClientLocks {
    private var held: Set<AssistantClient> = []
    private var waiters: [AssistantClient: [(id: UUID, resume: CheckedContinuation<Bool, Never>)]] = [:]
    #if DEBUG
    private(set) var resumesForTesting = 0
    func waitingForTesting(_ client: AssistantClient) -> Int { waiters[client]?.count ?? 0 }
    var isHeldForTesting: Set<AssistantClient> { held }
    #endif

    /// Runs `body` while holding `client`'s lock. Nil means the task was cancelled before `body` started.
    func with<T>(_ client: AssistantClient, _ body: () async -> T) async -> T? {
        guard await acquire(client) else { return nil }
        defer { release(client) }
        // A waiter cancelled after the lock was handed to it gives the lock straight back.
        if Task.isCancelled { return nil }
        return await body()
    }

    private func acquire(_ client: AssistantClient) async -> Bool {
        if !held.contains(client) {
            held.insert(client)
            return true
        }
        let id = UUID()
        return await withTaskCancellationHandler {
            await withCheckedContinuation { (c: CheckedContinuation<Bool, Never>) in
                if Task.isCancelled { resumeOnce(c, false); return }
                waiters[client, default: []].append((id, c))
            }
        } onCancel: {
            Task { @MainActor in self.dropWaiter(client, id) }
        }
    }

    private func dropWaiter(_ client: AssistantClient, _ id: UUID) {
        guard let i = waiters[client]?.firstIndex(where: { $0.id == id }) else { return }
        let waiter = waiters[client]!.remove(at: i)
        resumeOnce(waiter.resume, false)
    }

    /// Hands the lock to the next waiter, or frees it. A waiter leaves the queue before it resumes. So it resumes once.
    private func release(_ client: AssistantClient) {
        if let next = waiters[client]?.first {
            waiters[client]!.removeFirst()
            resumeOnce(next.resume, true)
        } else {
            held.remove(client)
        }
    }

    private func resumeOnce(_ c: CheckedContinuation<Bool, Never>, _ value: Bool) {
        #if DEBUG
        resumesForTesting += 1
        #endif
        c.resume(returning: value)
    }
}

/// The helper's path inside this app's bundle, or nil when the bundle has none.
func bundledHelperPath(bundle: URL = Bundle.main.bundleURL) -> String? {
    let path = bundle.appendingPathComponent("Contents/MacOS/chronicle-mcp").path
    return FileManager.default.isExecutableFile(atPath: path) ? path : nil
}
#endif
