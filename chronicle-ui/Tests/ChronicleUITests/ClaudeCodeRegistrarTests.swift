#if CHRONICLE_ASSISTANTS
import Foundation
import Testing
@testable import ChronicleUI

@MainActor
@Suite("Claude Code registrar", .serialized, .timeLimit(.minutes(1)), .watchdog)
final class ClaudeCodeRegistrarTests {
    /// Task 5's measured `claude --version` output.
    static let measuredVersion = "2.1.358 (Claude Code)\n"

    static let stubScript = """
    #!/bin/sh
    D="$STUB_DIR"
    printf '%s\\n' "$*" >> "$D/calls"
    env >> "$D/envs"
    case "$1 $2" in
      "--version ")
        if [ -f "$D/version_exit" ]; then exit "$(cat "$D/version_exit")"; fi
        cat "$D/version"; exit 0 ;;
      "mcp add-json")
        cat > "$D/stdin"
        if [ -f "$D/add_sleep" ]; then sleep 30; fi
        exit "$(cat "$D/add_exit" 2>/dev/null || echo 0)" ;;
      "mcp remove")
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

    var calls: [String] { read("calls").split(separator: "\n").map(String.init) }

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

    func registrar(candidates: [String], deadline: Duration = .seconds(10)) -> ClaudeCodeRegistrar {
        let env = ["STUB_DIR": folder.path, "HOME": home.path, "PATH": "/usr/bin:/bin",
                   ClientServerEntry.tokenVariable: "chra_test"]
        return ClaudeCodeRegistrar(runner: ProcessRunner(environment: env), home: home.path,
                                   environment: ["CLAUDE_CONFIG_DIR": home.path], candidates: candidates,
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

    @Test("an old or unreadable version is too old", arguments: ["2.1.326 (Claude Code)\n", "garbage\n", "", "exit1"])
    func oldOrUnreadableVersionIsTooOld(output: String) async throws {
        if output == "exit1" { try set("version_exit", "1") } else { try set("version", output) }
        #expect(await registrar(candidates: [try stub()]).write(try entry()) == .failed(.claudeTooOld))
        #expect(!calls.contains { $0.hasPrefix("mcp") })
    }

    @Test("the floor version itself is accepted")
    func floorVersionIsAccepted() throws {
        #expect(ClaudeCodeRegistrar.atLeast([2, 1, 327], ClaudeCodeRegistrar.minimumVersion))
        #expect(!ClaudeCodeRegistrar.atLeast([2, 1, 326], ClaudeCodeRegistrar.minimumVersion))
        #expect(ClaudeCodeRegistrar.atLeast([3, 0, 0], ClaudeCodeRegistrar.minimumVersion))
    }

    @Test("adds with the entry on stdin only")
    func addsWithTheEntryOnStdinOnly() async throws {
        #expect(await registrar(candidates: [try stub()]).write(try entry()) == .written)
        #expect(calls == ["--version", "mcp add-json chronicle - --scope user"])
        let stdin = try #require(try JSONSerialization.jsonObject(with: Data(read("stdin").utf8)) as? [String: Any])
        #expect((stdin["env"] as? [String: String])?["CHRONICLE_ASSIST_TOKEN"] == "chra_test")
        #expect(!read("calls").contains("chra_test"))
        #expect(!read("envs").contains("chra_test"))
    }

    @Test("removes first only when a user-scope entry exists")
    func removesFirstOnlyWhenTheEntryExists() async throws {
        try userEntry(#"{"mcpServers":{"chronicle":{"command":"/x"}}}"#)
        #expect(await registrar(candidates: [try stub()]).write(try entry()) == .written)
        #expect(calls == ["--version", "mcp remove chronicle --scope user", "mcp add-json chronicle - --scope user"])

        try FileManager.default.removeItem(at: folder.appendingPathComponent("calls"))
        try userEntry(#"{"projects":{"/p":{"mcpServers":{"chronicle":{"command":"/x"}}}}}"#)
        #expect(await registrar(candidates: [try stub()]).write(try entry()) == .written)
        #expect(calls == ["--version", "mcp add-json chronicle - --scope user"])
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
        #expect(calls.filter { $0.hasPrefix("mcp add-json") }.count == 1)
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
        #expect(calls == ["mcp remove chronicle --scope user"])
    }

    @Test("removeEntry with no user-scope entry is true and runs nothing")
    func removeEntryWithNoEntryIsTrue() async throws {
        #expect(await registrar(candidates: [try stub()]).removeEntry())
        #expect(calls.isEmpty)
    }
}
#endif
