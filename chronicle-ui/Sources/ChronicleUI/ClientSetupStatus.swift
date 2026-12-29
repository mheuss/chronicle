#if CHRONICLE_ASSISTANTS
import Foundation

@MainActor
protocol ClientStatusReading: AnyObject {
    func states(for clients: Set<AssistantClient>) async -> [AssistantClient: ClientEntryState]
}

/// Reads whether each client still has Chronicle's entry. It keeps no parsed value.
@MainActor
final class ClientSetupStatus: ClientStatusReading {
    private let desktopPath: String
    private let codePath: String
    private let helperPath: String?
    private let files: any ConfigFileOps
    private let claudeFound: @MainActor () -> Bool

    init(desktopFolder: String = DesktopConfigWriter.defaultFolder(), home: String = NSHomeDirectory(),
         environment: [String: String] = ProcessInfo.processInfo.environment,
         helperPath: String? = bundledHelperPath(), files: any ConfigFileOps = PosixConfigFileOps(),
         claudeFound: @escaping @MainActor () -> Bool) {
        desktopPath = (desktopFolder as NSString).appendingPathComponent(DesktopConfigWriter.fileName)
        let dir = environment["CLAUDE_CONFIG_DIR"].flatMap { $0.isEmpty ? nil : $0 } ?? home
        codePath = (dir as NSString).appendingPathComponent(".claude.json")
        self.helperPath = helperPath
        self.files = files
        self.claudeFound = claudeFound
    }

    func states(for clients: Set<AssistantClient>) async -> [AssistantClient: ClientEntryState] {
        guard !clients.isEmpty else { return [:] }
        let codeUnknown = clients.contains(.claudeCode) && !claudeFound()
        let files = self.files, desktopPath = self.desktopPath, codePath = self.codePath, helperPath = self.helperPath
        return await ClientConfigFiles.offMain {
            var states: [AssistantClient: ClientEntryState] = [:]
            for client in clients {
                if client == .claudeCode && codeUnknown { states[client] = .unknown; continue }
                let path = client == .claudeDesktop ? desktopPath : codePath
                states[client] = Self.state(files.read(path, limit: ClientConfigFiles.readLimit), helperPath: helperPath)
            }
            return states
        }
    }

    nonisolated static func state(_ read: ConfigRead, helperPath: String?) -> ClientEntryState {
        guard helperPath != nil else { return .unknown }
        switch read {
        case .missing: return .missing
        case .refused: return .unknown
        case .data(let data, _):
            // A blank file counts as none, as the merge treats it.
            if data.allSatisfy({ [0x20, 0x09, 0x0A, 0x0D].contains($0) }) { return .missing }
            guard let top = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any] else { return .unknown }
            if let raw = top["mcpServers"], !(raw is [String: Any]) { return .unknown }
            guard let servers = top["mcpServers"] as? [String: Any],
                  let entry = servers[DesktopConfigMerge.serverName] as? [String: Any],
                  let helperPath, entry["command"] as? String == helperPath else { return .missing }
            return .setUp
        }
    }
}
#endif
