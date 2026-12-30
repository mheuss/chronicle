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

/// A string that description, debugDescription, dump and Mirror never print.
struct RedactedText: Decodable, Equatable, Sendable, CustomStringConvertible,
    CustomDebugStringConvertible, CustomReflectable {
    let value: String

    init(_ value: String) { self.value = value }

    init(from decoder: Decoder) throws {
        value = try decoder.singleValueContainer().decode(String.self)
    }

    var description: String { "…" }
    var debugDescription: String { "…" }
    var customMirror: Mirror { Mirror(self, children: [], displayStyle: .struct) }
}

/// One assistant on the list. It never carries the token, and nothing prints
/// its name.
struct AssistantInfo: Decodable, Equatable, Identifiable, Sendable {
    let id: Int64
    private let redactedName: RedactedText
    let limits: AssistantLimits
    let addedAtMs: Int64
    let lastUsedAtMs: Int64?
    let expiresAtMs: Int64
    let expired: Bool

    var name: String { redactedName.value }

    init(id: Int64, name: String, limits: AssistantLimits, addedAtMs: Int64, lastUsedAtMs: Int64?,
         expiresAtMs: Int64, expired: Bool) {
        self.id = id
        self.redactedName = RedactedText(name)
        self.limits = limits
        self.addedAtMs = addedAtMs
        self.lastUsedAtMs = lastUsedAtMs
        self.expiresAtMs = expiresAtMs
        self.expired = expired
    }

    private enum CodingKeys: String, CodingKey {
        case id, redactedName = "name", limits, addedAtMs, lastUsedAtMs, expiresAtMs, expired
    }
}

/// One read-log entry. It holds no captured text, and nothing prints its query.
struct AssistantReadEntry: Decodable, Equatable, Identifiable, Sendable {
    let id: Int64
    let assistantId: Int64
    let atMs: Int64
    let tool: String
    private let redactedQuery: RedactedText?
    let resultCount: UInt32
    let fromMs: Int64?
    let toMs: Int64?
    let tokens: UInt32

    var query: String? { redactedQuery?.value }

    init(id: Int64, assistantId: Int64, atMs: Int64, tool: String, query: String?, resultCount: UInt32,
         fromMs: Int64?, toMs: Int64?, tokens: UInt32) {
        self.id = id
        self.assistantId = assistantId
        self.atMs = atMs
        self.tool = tool
        self.redactedQuery = query.map(RedactedText.init)
        self.resultCount = resultCount
        self.fromMs = fromMs
        self.toMs = toMs
        self.tokens = tokens
    }

    private enum CodingKeys: String, CodingKey {
        case id, assistantId, atMs, tool, redactedQuery = "query", resultCount, fromMs, toMs, tokens
    }
}

/// The assistant reading now, or else the last to read or to take the read
/// slot. `lastReadAtMs` is when the last read by any assistant ended. Nothing
/// prints its name.
struct AssistantReading: Decodable, Equatable, Sendable {
    let id: Int64
    private let redactedName: RedactedText
    let lastReadAtMs: Int64?
    let reading: Bool

    var name: String { redactedName.value }

    init(id: Int64, name: String, lastReadAtMs: Int64?, reading: Bool) {
        self.id = id
        self.redactedName = RedactedText(name)
        self.lastReadAtMs = lastReadAtMs
        self.reading = reading
    }

    private enum CodingKeys: String, CodingKey {
        case id, redactedName = "name", lastReadAtMs, reading
    }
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
