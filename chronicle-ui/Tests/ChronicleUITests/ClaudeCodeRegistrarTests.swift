#if CHRONICLE_ASSISTANTS
import Foundation
import Testing
@testable import ChronicleUI

@MainActor
@Suite("Claude Code registrar", .serialized, .timeLimit(.minutes(1)), .watchdog)
final class ClaudeCodeRegistrarTests {
    /// The measured `claude --version` output.
    static let measuredVersion = "2.1.358 (Claude Code)\n"

    static let stubScript = """
    #!/bin/sh
    D="$STUB_DIR"
    { for a in "$@"; do printf '%s\\037' "$a"; done; echo; } >> "$D/calls"
    env >> "$D/envs"
    case "$1 $2" in
      "--version ")
        if [ -f "$D/version_sleep" ]; then sleep 30; fi
        if [ -f "$D/version_exit" ]; then exit "$(cat "$D/version_exit")"; fi
        cat "$D/version"; exit 0 ;;
      "mcp add-json")
        cat > "$D/stdin"
        if [ -f "$D/add_sleep" ]; then sleep 30; fi
        exit "$(cat "$D/add_exit" 2>/dev/null || echo 0)" ;;
      "mcp remove")
        if [ -f "$D/remove_sleep" ]; then sleep 30; fi
        exit "$(cat "$D/remove_exit" 2>/dev/null || echo 0)" ;;
    esac
    exit 9
    """

    let folder: URL
    let home: URL

    init() throws {
        folder = FileManager.default.temporaryDirectory.appendingPathComponent("chr265-\(UUID().uuidString)")
        home = folder.appendingPathComponent("home")
        try FileManager.default.createDirectory(at: home, withIntermediateDirectories: true)
        try set("version", Self.measuredVersion)
    }

    deinit { try? FileManager.default.removeItem(at: folder) }

    func set(_ name: String, _ text: String) throws {
        try Data(text.utf8).write(to: folder.appendingPathComponent(name))
    }

    func read(_ name: String) -> String {
        (try? String(contentsOf: folder.appendingPathComponent(name), encoding: .utf8)) ?? ""
    }

    /// Each call's argv, one array per call, so argument boundaries count.
    var calls: [[String]] {
        read("calls").split(separator: "\n").map {
            $0.split(separator: "\u{1F}", omittingEmptySubsequences: false).dropLast().map(String.init)
        }
    }

    @discardableResult
    func stub(named name: String = "claude", executable: Bool = true) throws -> String {
        let dir = folder.appendingPathComponent("bin-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        let path = dir.appendingPathComponent(name).path
        try Data(Self.stubScript.utf8).write(to: URL(fileURLWithPath: path))
        #expect(chmod(path, executable ? 0o755 : 0o644) == 0)
        return path
    }

    func userEntry(_ json: String) throws {
        try Data(json.utf8).write(to: home.appendingPathComponent(".claude.json"))
    }

    func registrar(candidates: [String], deadline: Duration = .seconds(10),
                   configDir: String? = nil) -> ClaudeCodeRegistrar {
        let env = ["STUB_DIR": folder.path, "HOME": home.path, "PATH": "/usr/bin:/bin",
                   ClientServerEntry.tokenVariable: "chra_test"]
        return ClaudeCodeRegistrar(runner: ProcessRunner(environment: env), home: home.path,
                                   environment: configDir.map { ["CLAUDE_CONFIG_DIR": $0] } ?? [:], candidates: candidates,
                                   deadline: deadline)
    }

    func entry() throws -> ClientServerEntry {
        ClientServerEntry(command: "/A/chronicle-mcp", token: try testToken())
    }

    @Test("finds the first executable candidate")
    func findsTheFirstExecutableCandidate() throws {
        let skipped = try stub(executable: false)
        let second = try stub()
        let third = try stub()
        #expect(registrar(candidates: [skipped, second, third]).findCLI()?.path == second)
    }

    @Test("the default candidates are the fixed order")
    func defaultCandidatesAreTheFixedOrder() {
        #expect(ClaudeCodeRegistrar.defaultCandidates(home: "/H")
                == ["/H/.local/bin/claude", "/opt/homebrew/bin/claude", "/usr/local/bin/claude"])
    }

    @Test("no CLI is not found, and no child runs")
    func noCLIIsNotFound() async throws {
        let missing = folder.appendingPathComponent("nope/claude").path
        #expect(await registrar(candidates: [missing]).write(try entry()) == .failed(.claudeNotFound))
        #expect(calls.isEmpty)
    }

    @Test("parses the measured version")
    func parsesTheMeasuredVersion() {
        #expect(ClaudeCodeRegistrar.parseVersion(Data(Self.measuredVersion.utf8)) == [2, 1, 358])
    }

    @Test("an old or unreadable version is too old", arguments: ["2.1.357 (Claude Code)\n", "garbage\n", "", "exit1"])
    func oldOrUnreadableVersionIsTooOld(output: String) async throws {
        if output == "exit1" { try set("version_exit", "1") } else { try set("version", output) }
        #expect(await registrar(candidates: [try stub()]).write(try entry()) == .failed(.claudeTooOld))
        #expect(!calls.contains { $0.first == "mcp" })
    }

    @Test("the floor version itself is accepted")
    func floorVersionIsAccepted() {
        #expect(ClaudeCodeRegistrar.minimumVersion == [2, 1, 358])
        #expect(ClaudeCodeRegistrar.atLeast([2, 1, 358], ClaudeCodeRegistrar.minimumVersion))
        #expect(!ClaudeCodeRegistrar.atLeast([2, 1, 357], ClaudeCodeRegistrar.minimumVersion))
        #expect(ClaudeCodeRegistrar.atLeast([3, 0, 0], ClaudeCodeRegistrar.minimumVersion))
    }

    @Test("adds with the entry on stdin only")
    func addsWithTheEntryOnStdinOnly() async throws {
        #expect(await registrar(candidates: [try stub()]).write(try entry()) == .written)
        #expect(calls == [["--version"], ["mcp", "add-json", "chronicle", "-", "--scope", "user"]])
        let stdin = try #require(try JSONSerialization.jsonObject(with: Data(read("stdin").utf8)) as? [String: Any])
        #expect((stdin["env"] as? [String: String])?["CHRONICLE_ASSIST_TOKEN"] == "chra_test")
        #expect(!read("calls").contains("chra_test"))
        #expect(!read("envs").contains("chra_test"))
    }

    @Test("removes first only when a user-scope entry exists")
    func removesFirstOnlyWhenTheEntryExists() async throws {
        try userEntry(#"{"mcpServers":{"chronicle":{"command":"/x"}}}"#)
        #expect(await registrar(candidates: [try stub()]).write(try entry()) == .written)
        #expect(calls == [["--version"], ["mcp", "remove", "chronicle", "--scope", "user"], ["mcp", "add-json", "chronicle", "-", "--scope", "user"]])

        try FileManager.default.removeItem(at: folder.appendingPathComponent("calls"))
        try userEntry(#"{"projects":{"/p":{"mcpServers":{"chronicle":{"command":"/x"}}}}}"#)
        #expect(await registrar(candidates: [try stub()]).write(try entry()) == .written)
        #expect(calls == [["--version"], ["mcp", "add-json", "chronicle", "-", "--scope", "user"]])
    }

    @Test("a failed add after the remove is entryRemoved")
    func failedAddAfterRemoveIsEntryRemoved() async throws {
        try userEntry(#"{"mcpServers":{"chronicle":{"command":"/x"}}}"#)
        try set("add_exit", "1")
        #expect(await registrar(candidates: [try stub()]).write(try entry()) == .failed(.claudeEntryRemoved))
    }

    @Test("a timed-out add after the remove is entryRemoved")
    func timedOutAddAfterRemoveIsEntryRemoved() async throws {
        try userEntry(#"{"mcpServers":{"chronicle":{"command":"/x"}}}"#)
        try set("add_sleep", "1")
        let r = registrar(candidates: [try stub()], deadline: .seconds(1))
        #expect(await r.write(try entry()) == .failed(.claudeEntryRemoved))
    }

    @Test("a failed add is couldNotAdd, with no second add")
    func failedAddIsCouldNotAdd() async throws {
        try set("add_exit", "1")
        #expect(await registrar(candidates: [try stub()]).write(try entry()) == .failed(.claudeCouldNotAdd))
        #expect(calls.filter { $0.starts(with: ["mcp", "add-json"]) }.count == 1)
    }

    @Test("a hung add times out")
    func hungAddTimesOut() async throws {
        try set("add_sleep", "1")
        let r = registrar(candidates: [try stub()], deadline: .seconds(1))
        #expect(await r.write(try entry()) == .failed(.claudeTimedOut))
    }

    @Test("removeEntry runs remove", arguments: ["0", "1"])
    func removeEntryRunsRemove(exit: String) async throws {
        try userEntry(#"{"mcpServers":{"chronicle":{"command":"/x"}}}"#)
        try set("remove_exit", exit)
        let removed = await registrar(candidates: [try stub()]).removeEntry()
        #expect(exit == "0" ? removed : !removed)
        #expect(calls == [["mcp", "remove", "chronicle", "--scope", "user"]])
    }

    @Test("CLAUDE_CONFIG_DIR's config is read, not home's")
    func configDirIsRead() async throws {
        let dir = folder.appendingPathComponent("config")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        try Data(#"{"mcpServers":{"chronicle":{"command":"/x"}}}"#.utf8).write(to: dir.appendingPathComponent(".claude.json"))
        #expect(await registrar(candidates: [try stub()], configDir: dir.path).write(try entry()) == .written)
        #expect(calls == [["--version"], ["mcp", "remove", "chronicle", "--scope", "user"], ["mcp", "add-json", "chronicle", "-", "--scope", "user"]])
    }

    @Test("an empty CLAUDE_CONFIG_DIR falls back to home")
    func emptyConfigDirFallsBackToHome() async throws {
        try userEntry(#"{"mcpServers":{"chronicle":{"command":"/x"}}}"#)
        #expect(await registrar(candidates: [try stub()], configDir: "").write(try entry()) == .written)
        #expect(calls == [["--version"], ["mcp", "remove", "chronicle", "--scope", "user"], ["mcp", "add-json", "chronicle", "-", "--scope", "user"]])
    }

    @Test("a failed remove is couldNotAdd, and no add runs")
    func failedRemoveIsCouldNotAdd() async throws {
        try userEntry(#"{"mcpServers":{"chronicle":{"command":"/x"}}}"#)
        try set("remove_exit", "1")
        #expect(await registrar(candidates: [try stub()]).write(try entry()) == .failed(.claudeCouldNotAdd))
        #expect(calls == [["--version"], ["mcp", "remove", "chronicle", "--scope", "user"]])
    }

    @Test("a hung remove times out, and no add runs")
    func hungRemoveTimesOut() async throws {
        try userEntry(#"{"mcpServers":{"chronicle":{"command":"/x"}}}"#)
        try set("remove_sleep", "1")
        let r = registrar(candidates: [try stub()], deadline: .seconds(1))
        #expect(await r.write(try entry()) == .failed(.claudeTimedOut))
        #expect(calls == [["--version"], ["mcp", "remove", "chronicle", "--scope", "user"]])
    }

    @Test("a hung version check times out")
    func hungVersionTimesOut() async throws {
        try set("version_sleep", "1")
        let r = registrar(candidates: [try stub()], deadline: .seconds(1))
        #expect(await r.write(try entry()) == .failed(.claudeTimedOut))
        #expect(calls == [["--version"]])
    }

    @Test("a CLI that can't start is not found")
    func couldNotStartIsNotFound() async throws {
        let path = try stub()
        try Data("#!/nonexistent/interpreter\n".utf8).write(to: URL(fileURLWithPath: path))
        #expect(await registrar(candidates: [path]).write(try entry()) == .failed(.claudeNotFound))
    }

    @Test("an unreadable config is a deliberate replace, and removeEntry still removes")
    func unreadableConfig() async throws {
        try userEntry("{ not json")
        #expect(await registrar(candidates: [try stub()]).write(try entry()) == .written)
        #expect(calls == [["--version"], ["mcp", "remove", "chronicle", "--scope", "user"], ["mcp", "add-json", "chronicle", "-", "--scope", "user"]])
        try FileManager.default.removeItem(at: folder.appendingPathComponent("calls"))
        #expect(await registrar(candidates: [try stub()]).removeEntry())
        #expect(calls == [["mcp", "remove", "chronicle", "--scope", "user"]])
    }

    @Test("a config over the read limit is a deliberate replace")
    func largeConfigRemovesFirst() async throws {
        var big = Data(#"{"mcpServers":{"chronicle":{"command":"/x"}},"pad":""#.utf8)
        big.append(Data(repeating: 0x61, count: ClientConfigFiles.readLimit))
        big.append(Data(#""}"#.utf8))
        try big.write(to: home.appendingPathComponent(".claude.json"))
        #expect(await registrar(candidates: [try stub()]).write(try entry()) == .written)
        #expect(calls == [["--version"], ["mcp", "remove", "chronicle", "--scope", "user"], ["mcp", "add-json", "chronicle", "-", "--scope", "user"]])
    }

    @Test("after an unknown config, a remove then a failed add is entryRemoved")
    func unknownConfigRemovedThenFailedAdd() async throws {
        try userEntry("{ not json")
        try set("add_exit", "1")
        #expect(await registrar(candidates: [try stub()]).write(try entry()) == .failed(.claudeEntryRemoved))
    }

    @Test("after an unknown config, a failed remove goes on to the add")
    func unknownConfigFailedRemoveStillAdds() async throws {
        try userEntry("{ not json")
        try set("remove_exit", "1")
        #expect(await registrar(candidates: [try stub()]).write(try entry()) == .written)
        #expect(calls == [["--version"], ["mcp", "remove", "chronicle", "--scope", "user"], ["mcp", "add-json", "chronicle", "-", "--scope", "user"]])
    }

    @Test("after an unknown config, a failed remove and a failed add is couldNotAdd")
    func unknownConfigFailedRemoveFailedAdd() async throws {
        try userEntry("{ not json")
        try set("remove_exit", "1")
        try set("add_exit", "1")
        #expect(await registrar(candidates: [try stub()]).write(try entry()) == .failed(.claudeCouldNotAdd))
    }

    @Test("a CLI that can't run its interpreter is not found", arguments: ["126", "127"])
    func cantRunIsNotFound(exit: String) async throws {
        try set("version_exit", exit)
        #expect(await registrar(candidates: [try stub()]).write(try entry()) == .failed(.claudeNotFound))
        #expect(calls == [["--version"]])
    }

    @Test("a blank config has no entry, so the add runs alone")
    func blankConfigHasNoEntry() async throws {
        try userEntry(" \n")
        #expect(await registrar(candidates: [try stub()]).write(try entry()) == .written)
        #expect(calls == [["--version"], ["mcp", "add-json", "chronicle", "-", "--scope", "user"]])
    }

    @Test("removeEntry with no user-scope entry is true and runs nothing")
    func removeEntryWithNoEntryIsTrue() async throws {
        #expect(await registrar(candidates: [try stub()]).removeEntry())
        #expect(calls.isEmpty)
    }
}
#endif
