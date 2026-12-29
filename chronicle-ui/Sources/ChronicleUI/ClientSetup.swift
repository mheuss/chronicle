#if CHRONICLE_ASSISTANTS
import Foundation

/// An assistant app Chronicle can set up with one click.
enum AssistantClient: String, CaseIterable, Codable, Sendable {
    case claudeDesktop = "claude-desktop"
    case claudeCode = "claude-code"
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

/// The helper's path inside this app's bundle, or nil when the bundle has none.
func bundledHelperPath(bundle: URL = Bundle.main.bundleURL) -> String? {
    let path = bundle.appendingPathComponent("Contents/MacOS/chronicle-mcp").path
    return FileManager.default.isExecutableFile(atPath: path) ? path : nil
}
#endif
