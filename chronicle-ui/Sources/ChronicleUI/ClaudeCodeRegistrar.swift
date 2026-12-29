#if CHRONICLE_ASSISTANTS
import Foundation

/// Adds Chronicle to Claude Code at user scope through its CLI, with the entry on stdin.
/// The CLI's output is never logged or shown: it could echo the entry back.
@MainActor
final class ClaudeCodeRegistrar: ClientWriter {
    nonisolated static let serverName = "chronicle"
    /// The oldest version measured to read `add-json -` from stdin. Older ones may work, but the changelog
    /// doesn't say when that arrived.
    static let minimumVersion = [2, 1, 358]
    static let defaultDeadline: Duration = .seconds(15)

    let client = AssistantClient.claudeCode
    private let runner: any ProcessRunning
    private let candidates: [String]
    private let configPath: String
    private let files: any ConfigFileOps
    private let deadline: Duration

    nonisolated static func defaultCandidates(home: String) -> [String] {
        ["\(home)/.local/bin/claude", "/opt/homebrew/bin/claude", "/usr/local/bin/claude"]
    }

    init(runner: any ProcessRunning, home: String = NSHomeDirectory(),
         environment: [String: String] = ProcessInfo.processInfo.environment,
         candidates: [String]? = nil, files: any ConfigFileOps = PosixConfigFileOps(),
         deadline: Duration = ClaudeCodeRegistrar.defaultDeadline) {
        self.runner = runner
        self.deadline = deadline
        self.candidates = candidates ?? Self.defaultCandidates(home: home)
        let dir = environment["CLAUDE_CONFIG_DIR"].flatMap { $0.isEmpty ? nil : $0 } ?? home
        configPath = (dir as NSString).appendingPathComponent(".claude.json")
        self.files = files
    }

    func findCLI() -> URL? {
        for path in candidates {
            let resolved = (path as NSString).resolvingSymlinksInPath
            var isDir: ObjCBool = false
            if FileManager.default.fileExists(atPath: resolved, isDirectory: &isDir), !isDir.boolValue,
               FileManager.default.isExecutableFile(atPath: resolved) {
                return URL(fileURLWithPath: path)
            }
        }
        return nil
    }

    nonisolated static func parseVersion(_ output: Data) -> [Int]? {
        let text = String(decoding: output, as: UTF8.self)
        guard let range = text.range(of: #"\d+\.\d+\.\d+"#, options: .regularExpression) else { return nil }
        let parts = text[range].split(separator: ".").compactMap { Int($0) }
        return parts.count == 3 ? parts : nil
    }

    nonisolated static func atLeast(_ version: [Int], _ minimum: [Int]) -> Bool {
        !version.lexicographicallyPrecedes(minimum)
    }

    func write(_ entry: ClientServerEntry) async -> ClientWriteResult {
        guard let cli = findCLI() else { return .failed(.claudeNotFound) }
        let version = await runner.run(cli, arguments: ["--version"], stdin: Data(), deadline: deadline)
        switch version.end {
        case .timedOut: return .failed(.claudeTimedOut)
        case .couldNotStart: return .failed(.claudeNotFound)
        // 126 and 127: the CLI is there but can't run, such as an npm install whose `node` isn't on a Finder PATH.
        case .exited(126), .exited(127): return .failed(.claudeNotFound)
        case .exited(let code):
            guard code == 0, let v = Self.parseVersion(version.stdout), Self.atLeast(v, Self.minimumVersion) else {
                return .failed(.claudeTooOld)
            }
        }
        var removed = false
        // An unreadable config is treated as if the entry exists: a deliberate replace of the reserved name.
        // Only a known entry makes a failed remove final. After an unknown one, the add goes on and
        // fails with "already exists" if the old entry is still there.
        let known = await hasUserScopeEntry()
        if known != false {
            let remove = await runner.run(cli, arguments: ["mcp", "remove", Self.serverName, "--scope", "user"],
                                          stdin: Data(), deadline: deadline)
            switch remove.end {
            case .timedOut: return .failed(.claudeTimedOut)
            case .couldNotStart: return .failed(.claudeNotFound)
            case .exited(0): removed = true
            case .exited where known == true: return .failed(.claudeCouldNotAdd)
            case .exited: break
            }
        }
        let add = await runner.run(cli, arguments: ["mcp", "add-json", Self.serverName, "-", "--scope", "user"],
                                   stdin: entry.secretStdinJSON(), deadline: deadline)
        switch add.end {
        case .exited(0): return .written
        case _ where removed: return .failed(.claudeEntryRemoved)
        case .timedOut: return .failed(.claudeTimedOut)
        case .couldNotStart: return .failed(.claudeNotFound)
        case .exited: return .failed(.claudeCouldNotAdd)
        }
    }

    func removeEntry() async -> Bool {
        if await hasUserScopeEntry() == false { return true }
        guard let cli = findCLI() else { return false }
        let remove = await runner.run(cli, arguments: ["mcp", "remove", Self.serverName, "--scope", "user"],
                                      stdin: Data(), deadline: deadline)
        return remove.end == .exited(0)
    }

    /// Whether Claude Code's `.claude.json` (in `CLAUDE_CONFIG_DIR`, else the home folder) holds a
    /// user-scope `chronicle`. Nil when the file can't be read.
    func hasUserScopeEntry() async -> Bool? {
        let files = self.files, path = configPath
        return await ClientConfigFiles.offMain {
            switch files.read(path, limit: ClientConfigFiles.readLimit) {
            case .missing: return false
            case .refused: return nil
            case .data(let data, _):
                if ClientConfigFiles.isBlank(data) { return false }
                guard let top = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any] else { return nil }
                return (top["mcpServers"] as? [String: Any])?[Self.serverName] != nil
            }
        }
    }
}
#endif
