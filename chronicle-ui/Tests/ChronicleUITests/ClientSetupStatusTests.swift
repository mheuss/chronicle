#if CHRONICLE_ASSISTANTS
import Foundation
import Testing
@testable import ChronicleUI

/// Counts reads by path, then hands them to the real calls.
final class CountingFileOps: ConfigFileOps, @unchecked Sendable {
    private let lock = NSLock()
    private var counts: [String: Int] = [:]
    private let real = PosixConfigFileOps()
    func reads(_ path: String) -> Int { lock.withLock { counts[path] ?? 0 } }
    var total: Int { lock.withLock { counts.values.reduce(0, +) } }
    func read(_ path: String, limit: Int) -> ConfigRead {
        lock.withLock { counts[path, default: 0] += 1 }
        return real.read(path, limit: limit)
    }
    func replace(_ path: String, with data: Data, mode: mode_t) -> Bool { real.replace(path, with: data, mode: mode) }
    func folderExists(_ path: String) -> Bool { real.folderExists(path) }
}

@MainActor
@Suite("Client setup status", .serialized, .timeLimit(.minutes(1)), .watchdog)
final class ClientSetupStatusTests {
    static let helper = "/A/chronicle-mcp"
    let folder: URL
    let claude: URL
    let home: URL

    init() throws {
        folder = FileManager.default.temporaryDirectory.appendingPathComponent("chr265-\(UUID().uuidString)")
        claude = folder.appendingPathComponent("Claude")
        home = folder.appendingPathComponent("home")
        try FileManager.default.createDirectory(at: claude, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: home, withIntermediateDirectories: true)
    }

    deinit { try? FileManager.default.removeItem(at: folder) }

    var desktopPath: String { claude.appendingPathComponent(DesktopConfigWriter.fileName).path }
    var codePath: String { home.appendingPathComponent(".claude.json").path }

    func put(_ text: String, at path: String) throws { try Data(text.utf8).write(to: URL(fileURLWithPath: path)) }

    func entry(_ command: String = ClientSetupStatusTests.helper) -> String {
        #"{"mcpServers":{"chronicle":{"command":"\#(command)","args":[]}}}"#
    }

    func status(helperPath: String? = ClientSetupStatusTests.helper, files: any ConfigFileOps = PosixConfigFileOps(),
                environment: [String: String] = [:], claudeFound: Bool = true) -> ClientSetupStatus {
        ClientSetupStatus(desktopFolder: claude.path, home: home.path, environment: environment,
                          helperPath: helperPath, files: files, claudeFound: { claudeFound })
    }

    func state(_ client: AssistantClient, _ s: ClientSetupStatus) async -> ClientEntryState? {
        await s.states(for: [client])[client]
    }

    @Test("Desktop is set up when the command matches")
    func desktopSetUpWhenCommandMatches() async throws {
        try put(entry(), at: desktopPath)
        #expect(await state(.claudeDesktop, status()) == .setUp)
    }

    @Test("Desktop is missing when the entry is gone")
    func desktopMissingWhenEntryGone() async throws {
        try put(#"{"mcpServers":{"other":{"command":"/x"}}}"#, at: desktopPath)
        #expect(await state(.claudeDesktop, status()) == .missing)
    }

    @Test("Desktop is missing when the command differs")
    func desktopMissingWhenCommandDiffers() async throws {
        try put(entry("/Old/chronicle-mcp"), at: desktopPath)
        #expect(await state(.claudeDesktop, status()) == .missing)
    }

    @Test("Desktop is missing when the file is missing")
    func desktopMissingWhenFileMissing() async {
        #expect(await state(.claudeDesktop, status()) == .missing)
    }

    @Test("a blank file is missing, as the merge treats it", arguments: ["", "  \n", "\t\r\n"])
    func blankFileIsMissing(text: String) async throws {
        try put(text, at: desktopPath)
        try put(text, at: codePath)
        let s = await status().states(for: [.claudeDesktop, .claudeCode])
        #expect(s == [.claudeDesktop: .missing, .claudeCode: .missing])
    }

    @Test("Desktop is unknown when its file can't be read", arguments: ["malformed", "symlink", "large"])
    func desktopUnknownWhenUnreadable(kind: String) async throws {
        switch kind {
        case "malformed": try put("{", at: desktopPath)
        case "symlink":
            let target = folder.appendingPathComponent("target.json").path
            try put(entry(), at: target)
            try FileManager.default.createSymbolicLink(atPath: desktopPath, withDestinationPath: target)
        default: try Data(repeating: 0x20, count: ClientConfigFiles.readLimit + 1).write(to: URL(fileURLWithPath: desktopPath))
        }
        #expect(await state(.claudeDesktop, status()) == .unknown)
    }

    @Test("Claude Code is set up at user scope")
    func codeSetUpAtUserScope() async throws {
        try put(entry(), at: codePath)
        #expect(await state(.claudeCode, status()) == .setUp)
    }

    @Test("Claude Code is missing when only a project entry exists")
    func codeMissingWhenOnlyAProjectEntryExists() async throws {
        try put(#"{"projects":{"/p":{"mcpServers":{"chronicle":{"command":"\#(Self.helper)"}}}}}"#, at: codePath)
        #expect(await state(.claudeCode, status()) == .missing)
    }

    @Test("Claude Code is unknown when its config can't be read")
    func codeUnknownWhenUnreadable() async throws {
        try put("{ not json", at: codePath)
        #expect(await state(.claudeCode, status()) == .unknown)
    }

    @Test("Claude Code is unknown, never missing, when its config is over the read limit")
    func codeUnknownWhenOverTheLimit() async throws {
        var big = Data(entry().dropLast().utf8)
        big.append(Data(#","pad":""#.utf8))
        big.append(Data(repeating: 0x61, count: ClientConfigFiles.readLimit))
        big.append(Data(#""}"#.utf8))
        try big.write(to: URL(fileURLWithPath: codePath))
        #expect(await state(.claudeCode, status()) == .unknown)
    }

    @Test("an mcpServers that isn't an object is unknown")
    func serversNotObjectIsUnknown() async throws {
        try put(#"{"mcpServers":[]}"#, at: desktopPath)
        try put(#"{"mcpServers":[]}"#, at: codePath)
        let s = await status().states(for: [.claudeDesktop, .claudeCode])
        #expect(s == [.claudeDesktop: .unknown, .claudeCode: .unknown])
    }

    @Test("Claude Code is unknown when claude isn't found")
    func codeUnknownWhenClaudeIsNotFound() async {
        #expect(await state(.claudeCode, status(claudeFound: false)) == .unknown)
    }

    @Test("both clients are unknown with no helper")
    func unknownWithNoHelper() async throws {
        try put(entry(), at: desktopPath)
        try put(entry(), at: codePath)
        let s = await status(helperPath: nil).states(for: [.claudeDesktop, .claudeCode])
        #expect(s == [.claudeDesktop: .unknown, .claudeCode: .unknown])
    }

    @Test("Claude Code reads under CLAUDE_CONFIG_DIR")
    func codeReadsUnderClaudeConfigDir() async throws {
        let dir = folder.appendingPathComponent("config")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        try put(entry(), at: dir.appendingPathComponent(".claude.json").path)
        #expect(await state(.claudeCode, status(environment: ["CLAUDE_CONFIG_DIR": dir.path])) == .setUp)
    }

    @Test("no owners reads nothing")
    func noOwnersReadsNothing() async {
        let files = CountingFileOps()
        #expect(await status(files: files).states(for: []) == [:])
        #expect(files.total == 0)
    }

    @Test("each file is read once per call")
    func readsEachFileOncePerCall() async throws {
        try put(entry(), at: desktopPath)
        try put(entry(), at: codePath)
        let files = CountingFileOps()
        _ = await status(files: files).states(for: [.claudeDesktop, .claudeCode])
        #expect(files.reads(desktopPath) == 1)
        #expect(files.reads(codePath) == 1)
    }
}
#endif
