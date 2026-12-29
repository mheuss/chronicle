#if CHRONICLE_ASSISTANTS
import Foundation

/// Adds or removes Chronicle's server in Claude Desktop's config. Every other key passes through.
enum DesktopConfigMerge {
    static let serverName = "chronicle"

    static func merge(existing: Data?, entry: ClientServerEntry) -> Result<Data, ClientWriteFailure> {
        switch parse(existing) {
        case .failure(let failure): return .failure(failure)
        case .success(var top):
            var servers = top["mcpServers"] as? [String: Any] ?? [:]
            servers[serverName] = entry.secretJSONObject()
            top["mcpServers"] = servers
            return encode(top)
        }
    }

    /// The file without Chronicle's server, or nil when it has none. A blank file counts as none.
    static func removing(existing: Data) -> Result<Data?, ClientWriteFailure> {
        switch parse(existing) {
        case .failure(let failure): return .failure(failure)
        case .success(var top):
            guard var servers = top["mcpServers"] as? [String: Any], servers[serverName] != nil else { return .success(nil) }
            servers[serverName] = nil
            top["mcpServers"] = servers
            return encode(top).map { Optional($0) }
        }
    }

    private static func parse(_ data: Data?) -> Result<[String: Any], ClientWriteFailure> {
        guard let data, !data.allSatisfy({ [0x20, 0x09, 0x0A, 0x0D].contains($0) }) else { return .success([:]) }
        guard let object = try? JSONSerialization.jsonObject(with: data), let top = object as? [String: Any] else {
            return .failure(.fileUnreadable)
        }
        if let servers = top["mcpServers"], !(servers is [String: Any]) { return .failure(.serversNotObject) }
        return .success(top)
    }

    private static func encode(_ top: [String: Any]) -> Result<Data, ClientWriteFailure> {
        guard JSONSerialization.isValidJSONObject(top), let data = try? JSONSerialization.data(withJSONObject: top,
                                                     options: [.prettyPrinted, .sortedKeys, .withoutEscapingSlashes]) else {
            return .failure(.saveFailed)
        }
        return .success(data)
    }
}
#endif
