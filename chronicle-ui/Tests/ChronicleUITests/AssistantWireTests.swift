#if CHRONICLE_ASSISTANTS
import Foundation
import Testing
@testable import ChronicleUI

@Suite("Assistant wire types", .timeLimit(.minutes(1)), .watchdog)
struct AssistantWireTests {
    private func decoder() -> JSONDecoder {
        let d = JSONDecoder()
        d.keyDecodingStrategy = .convertFromSnakeCase
        return d
    }

    @Test("limits encode with the daemon's snake_case keys")
    func limitsEncodeSnakeCase() throws {
        let data = try JSONEncoder().encode(AssistantLimits(maxAgeDays: 45, screen: true, audio: false, allowLocked: true))
        let text = try #require(String(data: data, encoding: .utf8))
        #expect(text.contains("\"max_age_days\":45"))
        #expect(text.contains("\"allow_locked\":true"))
    }

    @Test("a list reply decodes, nested limits included")
    func listReplyDecodes() throws {
        let json = """
        {"type":"assistant_list","ok":true,"socket_open":false,"assistants":[{"id":3,"name":"Claude","limits":{"max_age_days":null,"screen":true,"audio":true,"allow_locked":false},"added_at_ms":10,"last_used_at_ms":null,"expires_at_ms":20,"expired":true}]}
        """
        let reply = try decoder().decode(AssistantListReply.self, from: Data(json.utf8))
        #expect(reply.assistants.first?.name == "Claude")
        #expect(reply.assistants.first?.limits == .defaults)
        #expect(reply.assistants.first?.lastUsedAtMs == nil)
        let open = try #require(reply.socketOpen)
        #expect(!open)
        #expect(reply.socketPathTooLong == nil)
    }

    @Test("Status without assistant_reading decodes it as nil")
    func statusWithoutReadingIsNil() throws {
        let json = #"""
        {"type":"status","ok":true,"data":{"uptime_secs":1,"version":"t","storage":{"db_size_bytes":0,"total_disk_usage_bytes":0,"screenshot_count":0,"audio_segment_count":0,"oldest_entry_ms":null,"retention":{"kind":"days","value":0}}}}
        """#
        let status = try decoder().decode(StatusResponse.self, from: Data(json.utf8))
        #expect(status.data.assistantReading == nil)
    }

    @Test("Status carries assistant_reading inside data, and the replacing helpers keep it")
    func statusKeepsAssistantReading() throws {
        let json = """
        {"type":"status","ok":true,"data":{"uptime_secs":1,"version":"t","storage":{"db_size_bytes":0,"total_disk_usage_bytes":0,"screenshot_count":0,"audio_segment_count":0,"oldest_entry_ms":null,"retention":{"kind":"days","value":0}},"assistant_reading":{"id":4,"name":"Claude","last_read_at_ms":99,"reading":false}}}
        """
        let status = try decoder().decode(StatusResponse.self, from: Data(json.utf8))
        let reading = AssistantReading(id: 4, name: "Claude", lastReadAtMs: 99, reading: false)
        #expect(status.data.assistantReading == reading)
        expectNeverPrinted("Claude", in: status)
        let stats = try decoder().decode(TranscriptionStats.self, from: Data("""
        {"state":"ready","variant":"small","loaded_variant":"small","error":null,"download_bytes":null,"download_total_bytes":null,"models":[]}
        """.utf8))
        #expect(status.replacingTranscription(stats).data.assistantReading == reading)
        #expect(status.replacingRetention(.days(7)).data.assistantReading == reading)
    }

    @Test("the token never shows in description, debugDescription, Mirror or dump")
    func tokenIsRedacted() throws {
        let json = #"{"type":"assistant_add","ok":true,"id":5,"token":"chra_SECRETVALUE"}"#
        let reply = try decoder().decode(AssistantAddReply.self, from: Data(json.utf8))
        var dumped = ""
        dump(reply, to: &dumped)
        for text in [String(describing: reply.token), String(reflecting: reply.token),
                     String(describing: reply), dumped] {
            #expect(!text.contains("SECRETVALUE"), "\(text)")
        }
        #expect(Mirror(reflecting: reply.token).children.isEmpty)
    }

    @Test("a reads reply in the daemon's shape decodes, query included")
    func readsReplyDecodes() throws {
        let json = """
        {"type":"assistant_reads","ok":true,"entries":[{"id":5,"assistant_id":1,"at_ms":40,"tool":"search","query":"budget","result_count":2,"from_ms":1,"to_ms":2,"tokens":12},{"id":6,"assistant_id":1,"at_ms":41,"tool":"timeline","query":null,"result_count":0,"from_ms":null,"to_ms":null,"tokens":3}]}
        """
        let reply = try decoder().decode(AssistantReadsReply.self, from: Data(json.utf8))
        #expect(reply.entries == [
            AssistantReadEntry(id: 5, assistantId: 1, atMs: 40, tool: "search", query: "budget",
                               resultCount: 2, fromMs: 1, toMs: 2, tokens: 12),
            AssistantReadEntry(id: 6, assistantId: 1, atMs: 41, tool: "timeline", query: nil,
                               resultCount: 0, fromMs: nil, toMs: nil, tokens: 3),
        ])
        #expect(reply.entries.first?.query == "budget")
        #expect(reply.entries.last?.query == nil)
    }

    @Test("an assistant's name and a read's query never show in description, debugDescription, Mirror or dump")
    func nameAndQueryAreRedacted() throws {
        let list = try decoder().decode(AssistantListReply.self, from: Data("""
        {"type":"assistant_list","ok":true,"assistants":[{"id":3,"name":"SECRETNAME","limits":{"max_age_days":null,"screen":true,"audio":true,"allow_locked":false},"added_at_ms":10,"last_used_at_ms":null,"expires_at_ms":20,"expired":false}]}
        """.utf8))
        let reads = try decoder().decode(AssistantReadsReply.self, from: Data("""
        {"type":"assistant_reads","ok":true,"entries":[{"id":5,"assistant_id":3,"at_ms":40,"tool":"search","query":"SECRETQUERY","result_count":2,"from_ms":null,"to_ms":null,"tokens":12}]}
        """.utf8))
        let reading = try decoder().decode(AssistantReading.self, from: Data("""
        {"id":3,"name":"SECRETREADER","last_read_at_ms":99,"reading":true}
        """.utf8))
        let info = try #require(list.assistants.first)
        let entry = try #require(reads.entries.first)
        #expect(info.name == "SECRETNAME")
        #expect(entry.query == "SECRETQUERY")
        #expect(reading.name == "SECRETREADER")
        let cases: [(Any, String)] = [(info, "SECRETNAME"), (entry, "SECRETQUERY"),
                                      (list, "SECRETNAME"), (reads, "SECRETQUERY"), (reading, "SECRETREADER")]
        for (value, secret) in cases {
            expectNeverPrinted(secret, in: value)
        }
    }

    @Test("the eight assistant error codes decode")
    func assistantErrorCodesDecode() throws {
        let codes: [(String, DaemonErrorCode)] = [
            ("no_source", .noSource), ("bad_limits", .badLimits), ("bad_name", .badName),
            ("name_taken", .nameTaken), ("too_many_assistants", .tooManyAssistants),
            ("unknown_assistant", .unknownAssistant), ("assist_socket_failed", .assistSocketFailed),
            ("assistants_unavailable", .assistantsUnavailable),
        ]
        for (raw, code) in codes {
            #expect(try JSONDecoder().decode(DaemonErrorCode.self, from: Data("\"\(raw)\"".utf8)) == code)
        }
    }
}

/// Fails when `secret` shows in `value`'s description, debugDescription, dump or
/// the debugDescription of any of its Mirror's children.
func expectNeverPrinted(_ secret: String, in value: Any, sourceLocation: SourceLocation = #_sourceLocation) {
    var dumped = ""
    dump(value, to: &dumped)
    var texts = [String(describing: value), String(reflecting: value), dumped]
    texts += Mirror(reflecting: value).children.map { String(reflecting: $0.value) }
    for text in texts {
        #expect(!text.contains(secret), "\(text)", sourceLocation: sourceLocation)
    }
}
#endif
