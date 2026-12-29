#if CHRONICLE_ASSISTANTS
import Foundation
import Testing
@testable import ChronicleUI

@Suite("Claude Desktop config merge", .timeLimit(.minutes(1)), .watchdog)
struct DesktopConfigMergeTests {
    private func entry() throws -> ClientServerEntry {
        ClientServerEntry(command: "/A/chronicle-mcp", token: try testToken())
    }

    private func object(_ data: Data) throws -> [String: Any] {
        try #require(try JSONSerialization.jsonObject(with: data) as? [String: Any])
    }

    private func merged(_ text: String?) throws -> Result<Data, ClientWriteFailure> {
        DesktopConfigMerge.merge(existing: text.map { Data($0.utf8) }, entry: try entry())
    }

    private func chronicle(_ top: [String: Any]) -> [String: Any]? {
        (top["mcpServers"] as? [String: Any])?["chronicle"] as? [String: Any]
    }

    private func expectOnlyChronicle(_ data: Data) throws {
        let top = try object(data)
        #expect(top.keys.sorted() == ["mcpServers"])
        let servers = try #require(top["mcpServers"] as? [String: Any])
        #expect(servers.keys.sorted() == ["chronicle"])
        let c = try #require(chronicle(top))
        #expect(c["command"] as? String == "/A/chronicle-mcp")
        #expect((c["args"] as? [String]) == [])
        #expect((c["env"] as? [String: String]) == ["CHRONICLE_ASSIST_TOKEN": "chra_test"])
        #expect(c.keys.sorted() == ["args", "command", "env"])
    }

    @Test("no file gives only Chronicle")
    func noFileGivesOnlyChronicle() throws {
        try expectOnlyChronicle(try merged(nil).get())
    }

    @Test("a blank file counts as no file", arguments: ["", "   \n\t"])
    func blankFileGivesOnlyChronicle(text: String) throws {
        try expectOnlyChronicle(try merged(text).get())
        #expect(try DesktopConfigMerge.removing(existing: Data(text.utf8)).get() == nil)
    }

    @Test("an empty object gains the servers")
    func emptyObjectGainsServers() throws {
        try expectOnlyChronicle(try merged("{}").get())
    }

    @Test("other servers stay")
    func otherServersStay() throws {
        let top = try object(try merged(#"{"mcpServers":{"other":{"command":"/x"}}}"#).get())
        let servers = try #require(top["mcpServers"] as? [String: Any])
        #expect((servers["other"] as? [String: String]) == ["command": "/x"])
        #expect(chronicle(top) != nil)
    }

    @Test("an old Chronicle entry is replaced")
    func chronicleIsReplaced() throws {
        let top = try object(try merged(#"{"mcpServers":{"chronicle":{"command":"/old"}}}"#).get())
        #expect(chronicle(top)?["command"] as? String == "/A/chronicle-mcp")
    }

    @Test("unknown top-level keys stay")
    func unknownTopLevelKeysStay() throws {
        let top = try object(try merged(#"{"preferences":{"a":1},"coworkUserFilesPath":"/p"}"#).get())
        #expect((top["preferences"] as? [String: Int]) == ["a": 1])
        #expect(top["coworkUserFilesPath"] as? String == "/p")
    }

    @Test("malformed JSON is refused")
    func malformedJSONRefuses() throws {
        #expect(throws: ClientWriteFailure.fileUnreadable) { try merged("{").get() }
    }

    @Test("a non-object top level is refused")
    func nonObjectTopRefuses() throws {
        #expect(throws: ClientWriteFailure.fileUnreadable) { try merged("[]").get() }
    }

    @Test("an mcpServers array is refused")
    func serversArrayRefuses() throws {
        #expect(throws: ClientWriteFailure.serversNotObject) { try merged(#"{"mcpServers":[]}"#).get() }
    }

    @Test("non-ASCII values round-trip")
    func nonASCIIRoundTrips() throws {
        let top = try object(try merged(#"{"preferences":{"name":"Zoë 東京"}}"#).get())
        #expect((top["preferences"] as? [String: String])?["name"] == "Zoë 東京")
    }

    @Test("the output is pretty and sorted")
    func outputIsSortedAndPretty() throws {
        let text = String(decoding: try merged(#"{"zeta":1,"alpha":2}"#).get(), as: UTF8.self)
        #expect(text.contains("\n"))
        #expect(text.contains(#""/A/chronicle-mcp""#))
        let alpha = try #require(text.range(of: "\"alpha\""))
        let servers = try #require(text.range(of: "\"mcpServers\""))
        let zeta = try #require(text.range(of: "\"zeta\""))
        #expect(alpha.lowerBound < servers.lowerBound)
        #expect(servers.lowerBound < zeta.lowerBound)
    }

    @Test("removing drops only Chronicle")
    func removingDropsOnlyChronicle() throws {
        let both = Data(#"{"mcpServers":{"chronicle":{"command":"/A"},"other":{"command":"/x"}}}"#.utf8)
        let out = try #require(try DesktopConfigMerge.removing(existing: both).get())
        let servers = try #require(try object(out)["mcpServers"] as? [String: Any])
        #expect(servers.keys.sorted() == ["other"])
        let none = Data(#"{"mcpServers":{"other":{"command":"/x"}}}"#.utf8)
        #expect(try DesktopConfigMerge.removing(existing: none).get() == nil)
    }

    @Test("removing refuses what merge refuses")
    func removingRefusesLikeMerge() throws {
        #expect(throws: ClientWriteFailure.fileUnreadable) { try DesktopConfigMerge.removing(existing: Data("{".utf8)).get() }
        #expect(throws: ClientWriteFailure.fileUnreadable) { try DesktopConfigMerge.removing(existing: Data("[]".utf8)).get() }
        #expect(throws: ClientWriteFailure.serversNotObject) {
            try DesktopConfigMerge.removing(existing: Data(#"{"mcpServers":[]}"#.utf8)).get()
        }
    }
}
#endif
