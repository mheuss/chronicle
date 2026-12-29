#if CHRONICLE_ASSISTANTS
import Foundation

/// What an assistant may read. Mirrors the daemon's `AssistantLimitsWire`.
struct AssistantLimits: Decodable, Equatable, Hashable, Sendable {
    /// `nil` reads everything Chronicle keeps.
    var maxAgeDays: UInt32?
    var screen: Bool
    var audio: Bool
    var allowLocked: Bool

    /// The defaults decided on CHR-259.
    static let defaults = AssistantLimits(maxAgeDays: nil, screen: true, audio: true, allowLocked: false)
}

extension AssistantLimits: Encodable {
    private enum WireKeys: String, CodingKey {
        case maxAgeDays = "max_age_days", screen, audio, allowLocked = "allow_locked"
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: WireKeys.self)
        try c.encode(maxAgeDays, forKey: .maxAgeDays)
        try c.encode(screen, forKey: .screen)
        try c.encode(audio, forKey: .audio)
        try c.encode(allowLocked, forKey: .allowLocked)
    }
}

/// The `(at, id)` of the last read-log entry on a page.
struct ReadCursor: Encodable, Equatable, Sendable {
    let atMs: Int64
    let id: Int64

    private enum WireKeys: String, CodingKey { case atMs = "at_ms", id }

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: WireKeys.self)
        try c.encode(atMs, forKey: .atMs)
        try c.encode(id, forKey: .id)
    }
}

/// A new assistant's token. Only `withSecret` reads it, and nothing prints it.
struct AssistantToken: Decodable, Sendable, CustomStringConvertible,
    CustomDebugStringConvertible, CustomReflectable {
    private let secret: String

    init(from decoder: Decoder) throws {
        secret = try decoder.singleValueContainer().decode(String.self)
    }

    func withSecret<R>(_ body: (String) throws -> R) rethrows -> R { try body(secret) }

    var description: String { "chra_…" }
    var debugDescription: String { "chra_…" }
    var customMirror: Mirror { Mirror(self, children: [], displayStyle: .struct) }
}

/// Chronicle's stdio server entry for one client, with the token inside. Only
/// `DesktopConfigMerge` and `ClaudeCodeRegistrar` call its two secret accessors.
struct ClientServerEntry: Sendable, CustomStringConvertible, CustomDebugStringConvertible, CustomReflectable {
    static let tokenVariable = "CHRONICLE_ASSIST_TOKEN"

    let command: String
    private let token: AssistantToken

    init(command: String, token: AssistantToken) {
        self.command = command
        self.token = token
    }

    /// The entry as a config file's `mcpServers` value.
    func secretJSONObject() -> [String: Any] {
        token.withSecret { ["command": command, "args": [String](), "env": [Self.tokenVariable: $0]] }
    }

    /// The entry as `claude mcp add-json` reads it on stdin.
    func secretStdinJSON() -> Data {
        token.withSecret { secret in
            let object: [String: Any] = ["type": "stdio", "command": command, "args": [String](),
                                         "env": [Self.tokenVariable: secret]]
            return (try? JSONSerialization.data(withJSONObject: object, options: [.sortedKeys])) ?? Data()
        }
    }

    var description: String { "ClientServerEntry(chra_…)" }
    var debugDescription: String { "ClientServerEntry(chra_…)" }
    var customMirror: Mirror { Mirror(self, children: [], displayStyle: .struct) }
}

/// One assistant on the list. It never carries the token.
struct AssistantInfo: Decodable, Equatable, Identifiable, Sendable {
    let id: Int64
    let name: String
    let limits: AssistantLimits
    let addedAtMs: Int64
    let lastUsedAtMs: Int64?
    let expiresAtMs: Int64
    let expired: Bool
}

/// One read-log entry. It holds no captured text.
struct AssistantReadEntry: Decodable, Equatable, Identifiable, Sendable {
    let id: Int64
    let assistantId: Int64
    let atMs: Int64
    let tool: String
    let query: String?
    let resultCount: UInt32
    let fromMs: Int64?
    let toMs: Int64?
    let tokens: UInt32
}

/// The assistant reading now, or else the last to read or to take the read
/// slot. `lastReadAtMs` is when the last read by any assistant ended.
struct AssistantReading: Decodable, Equatable, Sendable {
    let id: Int64
    let name: String
    let lastReadAtMs: Int64?
    let reading: Bool
}

struct AssistantAddReply: Decodable, Sendable {
    let ok: Bool
    let id: Int64
    let token: AssistantToken
    let socketPathTooLong: Bool?
}

struct AssistantListReply: Decodable, Sendable {
    let ok: Bool
    let assistants: [AssistantInfo]
    let socketOpen: Bool?
    let socketPathTooLong: Bool?
}

struct AssistantChangeReply: Decodable, Sendable {
    let ok: Bool
    let limits: AssistantLimits
}

struct AssistantRenewReply: Decodable, Sendable {
    let ok: Bool
    let expiresAtMs: Int64
}

struct AssistantRemoveReply: Decodable, Sendable {
    let ok: Bool
}

struct AssistantReadsReply: Decodable, Sendable {
    let ok: Bool
    let entries: [AssistantReadEntry]
}
#endif
