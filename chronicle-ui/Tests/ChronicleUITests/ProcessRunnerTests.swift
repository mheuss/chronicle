#if CHRONICLE_ASSISTANTS
import Foundation
import Testing
@testable import ChronicleUI

@MainActor
@Suite("Process runner", .serialized, .timeLimit(.minutes(1)), .watchdog)
final class ProcessRunnerTests {
    let folder: URL

    init() throws {
        folder = FileManager.default.temporaryDirectory.appendingPathComponent("chr265-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
    }

    deinit { try? FileManager.default.removeItem(at: folder) }

    func stub(_ body: String) throws -> URL {
        let url = folder.appendingPathComponent("stub.sh")
        try Data("#!/bin/sh\n\(body)\n".utf8).write(to: url)
        #expect(chmod(url.path, 0o755) == 0)
        return url
    }

    func file(_ name: String) -> String {
        (try? String(contentsOf: folder.appendingPathComponent(name), encoding: .utf8)) ?? ""
    }

    func pid() -> pid_t? { pid_t(file("pid").trimmingCharacters(in: .whitespacesAndNewlines)) }

    func isAlive(_ pid: pid_t) -> Bool { kill(pid, 0) == 0 }

    @Test("captures the exit code, stdin and output")
    func capturesExitStdinAndOutput() async throws {
        let runner = ProcessRunner()
        let input = Data(#"{"type":"stdio"}"#.utf8)
        let outcome = await runner.run(try stub(#"cat > "$1/stdin"; echo out; echo err >&2; exit 3"#),
                                       arguments: [folder.path], stdin: input, deadline: .seconds(10))
        #expect(outcome.end == .exited(3))
        #expect(outcome.stdout == Data("out\n".utf8))
        #expect(outcome.stderr == Data("err\n".utf8))
        #expect(Data(file("stdin").utf8) == input)
    }

    @Test("passes argv as given and strips the token variable")
    func recordsArgvAndEnvironment() async throws {
        let runner = ProcessRunner(environment: ["HOME": "/Users/test", "PATH": "/usr/bin:/bin",
                                                 ClientServerEntry.tokenVariable: "chra_test"])
        let outcome = await runner.run(
            try stub(#"d="$1"; shift; for a in "$@"; do printf '%s\n' "$a"; done > "$d/argv"; env > "$d/env""#),
            arguments: [folder.path, "mcp", "add-json", "a b", "-"], stdin: Data(), deadline: .seconds(10))
        #expect(outcome.end == .exited(0))
        #expect(file("argv") == "mcp\nadd-json\na b\n-\n")
        #expect(file("env").contains("HOME=/Users/test"))
        #expect(!file("env").contains(ClientServerEntry.tokenVariable))
        #expect(!file("env").contains("chra_test"))
    }

    @Test("a child past its deadline is killed")
    func timesOutAndKills() async throws {
        let runner = ProcessRunner()
        let start = ContinuousClock.now
        let outcome = await runner.run(try stub(#"echo $$ > "$1/pid"; trap "" TERM; sleep 30"#),
                                       arguments: [folder.path], stdin: Data(), deadline: .seconds(1))
        #expect(outcome.end == .timedOut)
        #expect(ContinuousClock.now - start < .seconds(4))
        let child = try #require(pid())
        #expect(!isAlive(child))
    }

    @Test("output is capped")
    func capsOutput() async throws {
        let runner = ProcessRunner()
        let outcome = await runner.run(try stub("head -c 204800 /dev/zero"),
                                       arguments: [], stdin: Data(), deadline: .seconds(10))
        #expect(outcome.end == .exited(0))
        #expect(outcome.stdout.count == ProcessRunner.outputCap)
    }

    @Test("a child that ignores stdin doesn't crash us")
    func aChildThatIgnoresStdinDoesNotCrashUs() async throws {
        let runner = ProcessRunner()
        let outcome = await runner.run(try stub("exit 0"), arguments: [],
                                       stdin: Data(repeating: 0x61, count: 1_048_576), deadline: .seconds(10))
        #expect(outcome.end == .exited(0))
    }

    @Test("terminateAll ends running children")
    func terminateAllEndsRunningChildren() async throws {
        let runner = ProcessRunner()
        let script = try stub(#"echo $$ > "$1/pid"; trap "" TERM; exec sleep 30"#)
        let folder = self.folder
        let start = ContinuousClock.now
        let run = Task { await runner.run(script, arguments: [folder.path], stdin: Data(), deadline: .seconds(30)) }
        #expect(await waitUntil { self.pid() != nil })
        runner.terminateAll()
        #expect(await run.value.end == .timedOut)
        #expect(ContinuousClock.now - start < .seconds(3))
        let child = try #require(pid())
        #expect(!isAlive(child))
    }

    @Test("a grandchild holding the pipe doesn't hang us")
    func aGrandchildHoldingThePipeDoesNotHang() async throws {
        let runner = ProcessRunner()
        let start = ContinuousClock.now
        let outcome = await runner.run(try stub("sleep 30 & echo out; exit 0"),
                                       arguments: [], stdin: Data(), deadline: .seconds(10))
        #expect(outcome.end == .exited(0))
        #expect(outcome.stdout == Data("out\n".utf8))
        #expect(ContinuousClock.now - start < .seconds(3))
    }

    @Test("a grandchild that keeps writing doesn't hang us")
    func aWritingGrandchildDoesNotHang() async throws {
        let runner = ProcessRunner()
        let start = ContinuousClock.now
        let outcome = await runner.run(try stub(#"yes & echo $! > "$1/pid"; sleep 0.2; exit 0"#),
                                       arguments: [folder.path], stdin: Data(), deadline: .seconds(10))
        if let grandchild = pid() { kill(grandchild, SIGKILL) }
        #expect(outcome.end == .exited(0))
        #expect(outcome.stdout.count == ProcessRunner.outputCap)
        #expect(ContinuousClock.now - start < .seconds(3))
    }

    @Test("run after terminateAll is refused")
    func runAfterTerminateAllIsRefused() async throws {
        let runner = ProcessRunner()
        runner.terminateAll()
        let outcome = await runner.run(try stub(#"echo $$ > "$1/pid""#),
                                       arguments: [folder.path], stdin: Data(), deadline: .seconds(10))
        #expect(outcome.end == .timedOut)
        #expect(pid() == nil)
    }

    @Test("reopen takes children again after terminateAll")
    func reopenTakesChildrenAgain() async throws {
        let runner = ProcessRunner()
        runner.terminateAll()
        runner.reopen()
        let outcome = await runner.run(try stub("exit 4"), arguments: [], stdin: Data(), deadline: .seconds(10))
        #expect(outcome.end == .exited(4))
    }

    @Test("a child that never reads stdin times out")
    func aChildThatNeverReadsStdinTimesOut() async throws {
        let runner = ProcessRunner()
        let start = ContinuousClock.now
        let outcome = await runner.run(try stub("exec sleep 30"), arguments: [],
                                       stdin: Data(repeating: 0x61, count: 1_048_576), deadline: .seconds(1))
        #expect(outcome.end == .timedOut)
        #expect(ContinuousClock.now - start < .seconds(3))
    }

    @Test("a child that closes stdout early doesn't spin a core")
    func aClosedStdoutDoesNotSpin() async throws {
        let runner = ProcessRunner()
        let before = PipeCollector.pumpsForTesting.withLock { $0 }
        let outcome = await runner.run(try stub("exec 1>&-; sleep 1"), arguments: [], stdin: Data(), deadline: .seconds(10))
        let pumps = PipeCollector.pumpsForTesting.withLock { $0 } - before
        #expect(outcome.end == .exited(0))
        // A spinning handler fires about a million times a second. A quiet one fires a few times.
        #expect(pumps < 100)
    }

    @Test("a missing executable could not start")
    func missingExecutableCouldNotStart() async throws {
        let runner = ProcessRunner()
        let outcome = await runner.run(folder.appendingPathComponent("nope"), arguments: [],
                                       stdin: Data(), deadline: .seconds(10))
        #expect(outcome.end == .couldNotStart)
    }
}
#endif
