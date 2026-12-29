#if CHRONICLE_ASSISTANTS
import Foundation
import Testing
@testable import ChronicleUI

@MainActor
final class FakeRunningCheck: RunningAppCheck {
    var running = false
    var onCheck: () -> Void = {}
    func isRunning(bundleId: String) -> Bool {
        onCheck()
        return running
    }
}

/// Records whether each file call ran on the main thread, then hands it to the real calls.
final class ThreadRecordingFileOps: ConfigFileOps, @unchecked Sendable {
    private let lock = NSLock()
    private var records: [Bool] = []
    private let real = PosixConfigFileOps()
    var onMain: [Bool] { lock.withLock { records } }
    private func note() { lock.withLock { records.append(Thread.isMainThread) } }
    func read(_ path: String, limit: Int) -> ConfigRead { note(); return real.read(path, limit: limit) }
    func replace(_ path: String, with data: Data, mode: mode_t) -> Bool { note(); return real.replace(path, with: data, mode: mode) }
    func folderExists(_ path: String) -> Bool { note(); return real.folderExists(path) }
}

@MainActor
@Suite("Claude Desktop config writer", .serialized, .timeLimit(.minutes(1)), .watchdog)
final class DesktopConfigWriterTests {
    let folder: URL
    let running = FakeRunningCheck()

    init() throws {
        folder = FileManager.default.temporaryDirectory.appendingPathComponent("chr265-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
    }

    deinit { try? FileManager.default.removeItem(at: folder) }

    var path: String { folder.appendingPathComponent(DesktopConfigWriter.fileName).path }

    func writer(files: any ConfigFileOps = PosixConfigFileOps()) -> DesktopConfigWriter {
        DesktopConfigWriter(folder: folder.path, files: files, running: running)
    }

    func entry() throws -> ClientServerEntry {
        ClientServerEntry(command: "/A/chronicle-mcp", token: try testToken())
    }

    func put(_ text: String, mode: mode_t = 0o600) throws {
        try Data(text.utf8).write(to: URL(fileURLWithPath: path))
        #expect(chmod(path, mode) == 0)
    }

    func mode() -> mode_t {
        var info = stat()
        #expect(lstat(path, &info) == 0)
        return info.st_mode & 0o7777
    }

    func servers() throws -> [String: Any] {
        let data = try Data(contentsOf: URL(fileURLWithPath: path))
        let top = try #require(try JSONSerialization.jsonObject(with: data) as? [String: Any])
        return try #require(top["mcpServers"] as? [String: Any])
    }

    func contents() -> [String] { (try? FileManager.default.contentsOfDirectory(atPath: folder.path)) ?? [] }

    func link(to target: String) throws {
        try FileManager.default.createSymbolicLink(atPath: path, withDestinationPath: target)
    }

    @Test("a merge that would grow the file past the read limit is refused and changes nothing")
    func refusesAMergePastTheReadLimit() async throws {
        let filler = String(repeating: "x", count: ClientConfigFiles.readLimit - 64)
        let before = "{\"other\":\"\(filler)\"}"
        try put(before)
        #expect(before.utf8.count < ClientConfigFiles.readLimit)
        #expect(await writer().write(try entry()) == .failed(.fileTooLarge))
        #expect(try String(contentsOf: URL(fileURLWithPath: path), encoding: .utf8) == before)
        #expect(contents() == [DesktopConfigWriter.fileName])
    }

    @Test("refuses while Claude Desktop runs")
    func refusesWhileDesktopRuns() async throws {
        running.running = true
        #expect(await writer().write(try entry()) == .failed(.desktopRunning))
        #expect(contents().isEmpty)
    }

    @Test("refuses when there is no Claude folder")
    func refusesWithNoClaudeFolder() async throws {
        let w = DesktopConfigWriter(folder: folder.appendingPathComponent("missing").path, running: running)
        #expect(await w.write(try entry()) == .failed(.desktopNotFound))
    }

    @Test("creates a new file with mode 0600")
    func createsAFileWithMode0600() async throws {
        #expect(await writer().write(try entry()) == .written)
        #expect(mode() == 0o600)
        #expect(try servers()["chronicle"] != nil)
    }

    @Test("keeps an existing file's mode, even one the umask would strip")
    func keepsTheExistingMode() async throws {
        try put("{}", mode: 0o664)
        #expect(await writer().write(try entry()) == .written)
        #expect(mode() == 0o664)
    }

    @Test("a save that can't land gives saveFailed and changes nothing")
    func aFailedSaveGivesSaveFailed() async throws {
        try put("{}")
        #expect(chmod(folder.path, 0o555) == 0)
        defer { _ = chmod(folder.path, 0o755) }
        #expect(await writer().write(try entry()) == .failed(.saveFailed))
        #expect(try Data(contentsOf: URL(fileURLWithPath: path)) == Data("{}".utf8))
    }

    @Test("removeEntry fails when the second read can't parse")
    func removeEntryFailsWhenTheRereadIsMalformed() async throws {
        try put(#"{"mcpServers":{"chronicle":{"command":"/A"}}}"#)
        let path = self.path
        running.onCheck = { try? Data("{".utf8).write(to: URL(fileURLWithPath: path)) }
        #expect(!(await writer().removeEntry()))
        #expect(try Data(contentsOf: URL(fileURLWithPath: path)) == Data("{".utf8))
    }

    @Test("refuses a symlink and leaves its target alone")
    func refusesASymlink() async throws {
        let target = folder.appendingPathComponent("target.json")
        try Data("{}".utf8).write(to: target)
        try link(to: target.path)
        #expect(await writer().write(try entry()) == .failed(.fileIsLink))
        #expect(try Data(contentsOf: target) == Data("{}".utf8))
    }

    @Test("refuses a folder at the path")
    func refusesAFolderAtThePath() async throws {
        try FileManager.default.createDirectory(atPath: path, withIntermediateDirectories: false)
        #expect(await writer().write(try entry()) == .failed(.fileNotRegular))
    }

    @Test("refuses a file over 1 MiB")
    func refusesAFileOver1MiB() async throws {
        try Data(repeating: 0x20, count: 1_048_577).write(to: URL(fileURLWithPath: path))
        #expect(await writer().write(try entry()) == .failed(.fileTooLarge))
    }

    @Test("refuses malformed JSON and leaves the file alone")
    func refusesMalformedJSON() async throws {
        try put("{")
        #expect(await writer().write(try entry()) == .failed(.fileUnreadable))
        #expect(try Data(contentsOf: URL(fileURLWithPath: path)) == Data("{".utf8))
    }

    @Test("leaves no temp file behind")
    func leavesNoTempFileBehind() async throws {
        #expect(await writer().write(try entry()) == .written)
        #expect(contents() == [DesktopConfigWriter.fileName])
    }

    @Test("removeEntry drops only Chronicle")
    func removeEntryDropsChronicle() async throws {
        try put(#"{"mcpServers":{"chronicle":{"command":"/A"},"other":{"command":"/x"}}}"#)
        #expect(await writer().removeEntry())
        #expect(try servers().keys.sorted() == ["other"])
    }

    @Test("removeEntry refuses a symlink and leaves its target alone")
    func removeEntryRefusesASymlink() async throws {
        let target = folder.appendingPathComponent("target.json")
        let text = #"{"mcpServers":{"chronicle":{"command":"/A"}}}"#
        try Data(text.utf8).write(to: target)
        try link(to: target.path)
        #expect(!(await writer().removeEntry()))
        #expect(try Data(contentsOf: target) == Data(text.utf8))
    }

    @Test("removeEntry is true when the file goes before the rewrite")
    func removeEntryWhenTheFileGoesBeforeTheRewriteIsTrue() async throws {
        try put(#"{"mcpServers":{"chronicle":{"command":"/A"}}}"#)
        let path = self.path
        running.onCheck = { unlink(path) }
        #expect(await writer().removeEntry())
        #expect(!FileManager.default.fileExists(atPath: path))
    }

    @Test("removeEntry reads again after the running check")
    func removeEntryRereadsAfterTheRunningCheck() async throws {
        try put(#"{"mcpServers":{"chronicle":{"command":"/A"}}}"#)
        let path = self.path
        running.onCheck = {
            try? Data(#"{"mcpServers":{"chronicle":{"command":"/A"},"other":{"command":"/new"}}}"#.utf8)
                .write(to: URL(fileURLWithPath: path))
        }
        #expect(await writer().removeEntry())
        let s = try servers()
        #expect(s.keys.sorted() == ["other"])
        #expect((s["other"] as? [String: String])?["command"] == "/new")
    }

    @Test("removeEntry with no entry is true while Claude Desktop runs")
    func removeEntryWithNoEntryWhileRunningIsTrue() async throws {
        try put(#"{"mcpServers":{"other":{"command":"/x"}}}"#)
        running.running = true
        #expect(await writer().removeEntry())
    }

    @Test("removeEntry fails while Claude Desktop runs and leaves the file alone")
    func removeEntryWhileRunningFails() async throws {
        let text = #"{"mcpServers":{"chronicle":{"command":"/A"}}}"#
        try put(text)
        running.running = true
        #expect(!(await writer().removeEntry()))
        #expect(try Data(contentsOf: URL(fileURLWithPath: path)) == Data(text.utf8))
    }

    @Test("removeEntry with no entry is true and changes nothing")
    func removeEntryWithNoEntryIsTrue() async throws {
        let text = #"{ "mcpServers" : { "other" : {"command":"/x"} } }"#
        try put(text)
        #expect(await writer().removeEntry())
        #expect(try Data(contentsOf: URL(fileURLWithPath: path)) == Data(text.utf8))
    }

    @Test("file calls run off the main actor")
    func writeRunsOffTheMainActor() async throws {
        let files = ThreadRecordingFileOps()
        let w = writer(files: files)
        #expect(await w.write(try entry()) == .written)
        #expect(await w.removeEntry())
        #expect(!files.onMain.isEmpty)
        #expect(!files.onMain.contains(true))
    }
}
#endif
