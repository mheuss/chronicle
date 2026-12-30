#if CHRONICLE_ASSISTANTS
import Darwin
import Foundation
import Testing
@testable import ChronicleUI

@Suite("Assistant services and the quit clean-up", .timeLimit(.minutes(1)), .watchdog)
@MainActor
struct AssistantServicesTests {
    let daemon = FakeAssistantDaemon()
    let approver = FakeApprover()
    let pasteboard = FakePasteboard()

    @MainActor
    final class Flag { var value = false }

    /// Set by the daemon side's thread, read on the main actor.
    final class SeenFlag: @unchecked Sendable {
        private let lock = NSLock()
        private var seen = false
        func set() { lock.withLock { seen = true } }
        var value: Bool { lock.withLock { seen } }
    }

    private func services(quitLimit: Duration = AssistantServices.defaultQuitLimit) -> AssistantServices {
        AssistantServices(daemon: daemon, approver: approver, pasteboard: pasteboard, quitLimit: quitLimit)
    }

    /// A quit clock that moves only when a test advances it. Its sleep is a short real sleep, so a wait polls
    /// and never parks. Each test moves it far past the deadline on the way out, so no wait outlives the test.
    final class ManualQuitClock: QuitClock, @unchecked Sendable {
        private let lock = NSLock()
        private var current = Duration.zero
        var now: Duration { lock.withLock { current } }
        func advance(to time: Duration) { lock.withLock { current = time } }
        func sleep(for duration: Duration) async throws { try await Task.sleep(for: .milliseconds(1)) }
    }

    private func handingOver(_ services: AssistantServices) async -> AssistantSetup {
        let setup = services.startSetup()
        await setup.add(name: "Claude", limits: .defaults)
        #expect(setup.stage == .handingOver)
        return setup
    }

    /// Runs `finishQuit()` in a task and returns a flag set when it returns.
    private func startFinishQuit(_ services: AssistantServices) -> (Flag, Task<Void, Never>) {
        let done = Flag()
        let task = Task {
            await services.finishQuit()
            done.value = true
        }
        return (done, task)
    }

    @Test("Quit asks the tab to close the add sheet, then terminates once it's gone")
    func quitClosesTheSheetFirst() async {
        let services = services()
        let sheetOpen = Flag()
        sheetOpen.value = true
        let terminated = Flag()
        let quit = Task {
            await services.quitClosingSheet(sheetOpen: { sheetOpen.value }, terminate: { terminated.value = true })
        }
        #expect(await waitUntil { services.closeSheetRequests == 1 })
        #expect(!terminated.value)
        sheetOpen.value = false
        await quit.value
        #expect(terminated.value)
    }

    @Test("Quit with no sheet terminates at once")
    func quitWithNoSheetTerminatesAtOnce() async {
        let services = services()
        let terminated = Flag()
        await services.quitClosingSheet(sheetOpen: { false }, terminate: { terminated.value = true })
        #expect(terminated.value)
        #expect(services.closeSheetRequests == 0)
    }

    @Test("Quit is called off after the limit if the sheet stays, so the app keeps working")
    func quitIsCalledOffAfterTheLimit() async {
        let services = services(quitLimit: .milliseconds(200))
        let terminated = Flag()
        let clock = ContinuousClock()
        let start = clock.now
        await services.quitClosingSheet(sheetOpen: { true }, terminate: { terminated.value = true })
        #expect(!terminated.value)
        #expect(!services.quitting)
        #expect(services.closeSheetRequests == 1)
        #expect(start.duration(to: clock.now) < .seconds(2))
    }

    @Test("startSetup holds one open setup")
    func startSetupHoldsOneOpenSetup() {
        let services = services()
        let first = services.startSetup()
        #expect(services.startSetup() === first)
    }

    @Test("a quit with no setup only checks the clipboard")
    func quitWithNoSetupOnlyChecksTheClipboard() throws {
        let services = services()
        #expect(services.clearer.copy(try testToken()))
        #expect(services.prepareToQuit() == .now)
        #expect(pasteboard.clears == 1)
    }

    @Test("a quit after Done checks the clipboard")
    func quitAfterDoneChecksTheClipboard() async {
        let services = services()
        let setup = await handingOver(services)
        setup.copy()
        setup.finish()
        #expect(services.prepareToQuit() == .now)
        #expect(pasteboard.clears == 1)
        #expect(daemon.removes.isEmpty)
    }

    @Test("a quit during a hand-over removes the new assistant")
    func quitDuringAHandOverRemovesIt() async {
        let services = services()
        _ = await handingOver(services)
        #expect(services.prepareToQuit() == .later)
        await services.finishQuit()
        #expect(daemon.removes == [1])
    }

    @Test("a quit after Copy but before Done keeps the assistant")
    func quitAfterCopyBeforeDoneKeepsTheAssistant() async {
        let services = services()
        let setup = await handingOver(services)
        setup.copy()
        #expect(services.prepareToQuit() == .later)
        await services.finishQuit()
        #expect(daemon.removes.isEmpty)
        #expect(pasteboard.clears == 1)
    }

    @Test("a quit while adding removes the late reply's assistant")
    func quitWhileAddingRemovesTheLateReply() async throws {
        let services = services()
        daemon.holdAdd = true
        let setup = services.startSetup()
        let add = Task { await setup.add(name: "Claude", limits: .defaults) }
        #expect(await waitUntil { daemon.addStarted })
        await setup.abandon()
        #expect(services.prepareToQuit() == .later)
        let (done, quit) = startFinishQuit(services)
        try await Task.sleep(for: .milliseconds(50))
        #expect(!done.value)
        daemon.releaseAdd()
        #expect(await waitUntil { done.value })
        await add.value
        await quit.value
        #expect(daemon.removes == [1])
    }

    @Test("a quit waits for an earlier setup's clean-up")
    func quitWaitsForAnEarlierPendingSetup() async throws {
        let services = services()
        daemon.holdAdd = true
        let first = services.startSetup()
        let add = Task { await first.add(name: "Claude", limits: .defaults) }
        #expect(await waitUntil { daemon.addStarted })
        await first.abandon()
        #expect(services.startSetup() !== first)
        #expect(services.prepareToQuit() == .later)
        let (done, quit) = startFinishQuit(services)
        try await Task.sleep(for: .milliseconds(50))
        #expect(!done.value)
        daemon.releaseAdd()
        #expect(await waitUntil { done.value })
        await add.value
        await quit.value
        #expect(daemon.removes == [1])
    }

    @Test("a quit after closing waits for the remove", arguments: [false, true])
    func quitAfterCloseWaitsForTheRemove(startsAnother: Bool) async throws {
        let services = services()
        let setup = await handingOver(services)
        daemon.holdRemove = true
        let close = Task { await setup.abandon() }
        #expect(await waitUntil { daemon.removeStarted })
        if startsAnother { #expect(services.startSetup() !== setup) }
        #expect(services.prepareToQuit() == .later)
        let (done, quit) = startFinishQuit(services)
        try await Task.sleep(for: .milliseconds(50))
        #expect(!done.value)
        daemon.releaseRemove()
        #expect(await waitUntil { done.value })
        await close.value
        await quit.value
        #expect(daemon.removes == [1])
    }

    @Test("a quit waits at most the limit for a stalled remove")
    func quitWaitsAtMostTheLimitForAStalledRemove() async {
        let services = services(quitLimit: .milliseconds(200))
        _ = await handingOver(services)
        daemon.holdRemove = true
        let clock = ContinuousClock()
        let start = clock.now
        await services.finishQuit()
        #expect(start.duration(to: clock.now) < .seconds(2))
        #expect(daemon.removeStarted)
        // The remove is still held. Let it go so its continuation isn't leaked.
        daemon.releaseRemove()
    }

    @Test("a quit through a real connection sends the remove before disconnecting")
    func quitThroughARealConnectionSendsTheRemove() async throws {
        let pair = try SocketPairHelper.make()
        let conn = DaemonConnection(testingSocketFD: pair.clientFD)
        let serverFD = pair.serverFD
        let removeSeen = SeenFlag()
        let server = blockingServer { () -> String in
            _ = readLineSync(from: serverFD)
            writeAll(#"{"type":"assistant_add","ok":true,"id":7,"token":"chra_x"}"# + "\n", to: serverFD)
            let bytes = readLineSync(from: serverFD)
            let line = bytes.flatMap { String(bytes: $0, encoding: .utf8) } ?? ""
            removeSeen.set()
            writeAll(#"{"type":"assistant_remove","ok":true}"# + "\n", to: serverFD)
            return line
        }
        let services = AssistantServices(daemon: conn, approver: approver, pasteboard: pasteboard)
        let setup = services.startSetup()
        await setup.add(name: "Claude", limits: .defaults)
        #expect(setup.stage == .handingOver)
        let delegate = ChronicleAppDelegate()
        delegate.assistants = services
        let removeSeenAtDisconnect = Flag()
        delegate.disconnect = {
            removeSeenAtDisconnect.value = removeSeen.value
            conn.disconnect()
        }
        let replied = Flag()
        #expect(delegate.terminateReply { replied.value = $0 } == .terminateLater)
        #expect(await waitUntil { replied.value })
        let line = await server.value
        Darwin.close(serverFD)
        #expect(line.contains(#""type":"assistant_remove""#))
        #expect(line.contains(#""id":7"#))
        #expect(removeSeenAtDisconnect.value)
    }

    @Test("with nothing open, the delegate disconnects and quits now")
    func delegateQuitsNowWithNothingOpen() {
        let delegate = ChronicleAppDelegate()
        delegate.assistants = services()
        let disconnected = Flag()
        delegate.disconnect = { disconnected.value = true }
        #expect(delegate.terminateReply { _ in Issue.record("no reply expected") } == .terminateNow)
        #expect(disconnected.value)
    }

    @Test("a second quit request while one runs starts no second clean-up")
    func secondQuitRequestIsIgnored() async {
        let services = services()
        _ = await handingOver(services)
        daemon.holdRemove = true
        let delegate = ChronicleAppDelegate()
        delegate.assistants = services
        var disconnects = 0
        var replies: [Bool] = []
        delegate.disconnect = { disconnects += 1 }
        #expect(delegate.terminateReply { replies.append($0) } == .terminateLater)
        #expect(await waitUntil { daemon.removeStarted })
        #expect(delegate.terminateReply { replies.append($0) } == .terminateLater)
        daemon.releaseRemove()
        #expect(await waitUntil { replies.count == 1 })
        // A second clean-up would reply and disconnect again within a few ticks.
        #expect(!(await waitUntil(ticks: 30) { replies.count > 1 || disconnects > 1 }))
        #expect(replies == [true])
        #expect(disconnects == 1)
        #expect(daemon.removes == [1])
    }

    @Test("a quit while approving cancels the prompt and sends nothing")
    func quitWhileApprovingCancelsThePrompt() async {
        let services = services()
        approver.hold = true
        let setup = services.startSetup()
        let add = Task { await setup.add(name: "Claude", limits: .defaults) }
        #expect(await waitUntil { approver.reasons.count == 1 })
        #expect(services.prepareToQuit() == .later)
        await services.finishQuit()
        await add.value
        #expect(approver.cancels == 1)
        #expect(daemon.adds.isEmpty)
        #expect(daemon.removes.isEmpty)
    }

    @Test("a cancelled quit wait returns at once")
    func cancelledFinishQuitReturns() async {
        // A deadline far past the bound below, so only the cancel can end the wait in time, however busy the
        // main actor is. A run that waited out the deadline would take 30 s.
        let services = services(quitLimit: .seconds(30))
        _ = await handingOver(services)
        daemon.holdRemove = true
        let clock = ContinuousClock()
        let start = clock.now
        let quit = Task { await services.finishQuit() }
        quit.cancel()
        await quit.value
        #expect(start.duration(to: clock.now) < .seconds(10))
        daemon.releaseRemove()
        #expect(await waitUntil { daemon.removes == [1] })
    }
    // MARK: - The quitting state (CHR-265)

    static let helper = "/A/chronicle-mcp"

    /// Counts terminateAll calls and runs nothing.
    final class FakeRunner: ProcessRunning, @unchecked Sendable {
        private let lock = NSLock()
        private var ends = 0
        var terminations: Int { lock.withLock { ends } }
        func run(_ executable: URL, arguments: [String], stdin: Data, deadline: Duration) async -> ProcessOutcome {
            ProcessOutcome(end: .couldNotStart, stdout: Data(), stderr: Data())
        }
        func terminateAll() { lock.withLock { ends += 1 } }
        private var reopens = 0
        var reopenCount: Int { lock.withLock { reopens } }
        func reopen() { lock.withLock { reopens += 1 } }
    }

    /// A Desktop config whose save blocks until the test lets it go.
    final class StallingFileOps: ConfigFileOps, @unchecked Sendable {
        private let lock = NSLock()
        private var entered = false
        private let gate = DispatchSemaphore(value: 0)
        var inReplace: Bool { lock.withLock { entered } }
        func read(_ path: String, limit: Int) -> ConfigRead { .missing }
        func folderExists(_ path: String) -> Bool { true }
        func replace(_ path: String, with data: Data, mode: mode_t) -> Bool {
            lock.withLock { entered = true }
            gate.wait()
            return true
        }
        func letGo() { gate.signal() }
    }

    @MainActor
    final class NotRunning: RunningAppCheck {
        func isRunning(bundleId: String) -> Bool { false }
    }

    /// A temp folder with a stub `claude` whose add never ends and ignores SIGTERM.
    final class StubCLI {
        let folder = FileManager.default.temporaryDirectory.appendingPathComponent("chr265-\(UUID().uuidString)")
        var path: String { folder.appendingPathComponent("claude").path }
        var pidFile: String { folder.appendingPathComponent("pid").path }
        init() throws {
            try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
            let script = """
            #!/bin/sh
            case "$1" in
              --version) echo "2.1.358 (Claude Code)"; exit 0 ;;
            esac
            if [ "$2" = "add-json" ]; then
              trap "" TERM
              echo $$ > "\(folder.path)/pid"
              exec sleep 30
            fi
            exit 0
            """
            try Data(script.utf8).write(to: URL(fileURLWithPath: path))
            chmod(path, 0o755)
        }
        var pid: pid_t? {
            (try? String(contentsOfFile: pidFile, encoding: .utf8))
                .flatMap { pid_t($0.trimmingCharacters(in: .whitespacesAndNewlines)) }
        }
        deinit { try? FileManager.default.removeItem(at: folder) }
    }

    private func quitServices(owners: any ClientOwnerStore = FakeOwnerStore(), runner: any ProcessRunning = ProcessRunner(),
                              desktopFiles: any ConfigFileOps = PosixConfigFileOps(), claudeCandidates: [String] = [],
                              home: String = NSTemporaryDirectory(),
                              quitLimit: Duration = AssistantServices.defaultQuitLimit,
                              quitClock: any QuitClock = ContinuousQuitClock()) -> AssistantServices {
        AssistantServices(daemon: daemon, approver: approver, pasteboard: pasteboard, owners: owners,
                          runner: runner, desktopFolder: "/nonexistent-chr265", desktopFiles: desktopFiles,
                          desktopRunning: NotRunning(), home: home, environment: [:],
                          claudeCandidates: claudeCandidates, quitLimit: quitLimit, quitClock: quitClock)
    }

    /// Runs Quit as the app does: the sheet closes after the tab abandons the setup, then the delegate asks.
    /// Moves `clock` to `advanceTo`, if given, once the delegate has asked. Returns whether the delegate replied.
    private func quitAsTheAppDoes(_ services: AssistantServices, setup: AssistantSetup, clock: ManualQuitClock,
                                  advanceTo: Duration? = nil) async -> Bool {
        let sheetOpen = Flag()
        sheetOpen.value = true
        let closing = Task {
            await services.quitClosingSheet(sheetOpen: { sheetOpen.value }, terminate: {})
        }
        #expect(await waitUntil { services.closeSheetRequests == 1 })
        let dismissal = Task { await setup.abandon() }
        sheetOpen.value = false
        await closing.value
        let delegate = ChronicleAppDelegate()
        delegate.assistants = services
        let replied = Flag()
        if delegate.terminateReply(reply: { _ in replied.value = true }) == .terminateNow { replied.value = true }
        if let advanceTo { clock.advance(to: advanceTo) }
        let didReply = await waitUntil(ticks: 300) { replied.value }
        await dismissal.value
        return didReply
    }

    @Test("a quit during a replacement write clears the old owner", arguments: AssistantClient.allCases)
    func quitDuringAReplacementWriteClearsTheOldOwner(client: AssistantClient) async {
        let owners = FakeOwnerStore()
        owners.owners[client] = 1
        let services = quitServices(owners: owners)
        daemon.nextId = 2
        let setup = await handingOver(services)
        let writer = FakeWriter(client)
        writer.hold = true
        let up = Task { await setup.setUp(client, using: writer, helperPath: Self.helper) }
        #expect(await waitUntil { writer.isHolding })
        services.beginQuit()
        #expect(owners.owner(of: client) == nil)
        writer.release()
        _ = await up.value
        #expect(owners.owner(of: client) == nil)
    }

    @Test("a quit while a cleanup holds the lock still finishes in time")
    func quitWhileACleanupHoldsTheLockStillFinishes() async {
        let clock = ManualQuitClock()
        defer { clock.advance(to: .seconds(3_600)) }
        let services = quitServices(quitLimit: .seconds(1), quitClock: clock)
        let release = Flag()
        let holder = Task { await services.locks.with(.claudeDesktop) { () async -> Int in
            while !release.value { try? await Task.sleep(for: .milliseconds(5)) }
            return 0
        } }
        #expect(await waitUntil { services.locks.isHeldForTesting.contains(.claudeDesktop) })
        let setup = await handingOver(services)
        let up = Task { await setup.setUp(.claudeDesktop, using: FakeWriter(), helperPath: Self.helper) }
        #expect(await waitUntil { setup.writePending })
        #expect(await quitAsTheAppDoes(services, setup: setup, clock: clock, advanceTo: .seconds(1)))
        release.value = true
        _ = await holder.value
        _ = await up.value
    }

    @Test("the sheet wait and the clean-up wait share one deadline")
    func bothWaitsShareOneDeadline() async {
        let clock = ManualQuitClock()
        defer { clock.advance(to: .seconds(3_600)) }
        let services = quitServices(quitLimit: .seconds(1), quitClock: clock)
        _ = await handingOver(services)
        daemon.holdRemove = true
        let terminated = Flag()
        let closing = Task {
            await services.quitClosingSheet(sheetOpen: { clock.now < .milliseconds(800) },
                                            terminate: { terminated.value = true })
        }
        #expect(await waitUntil { services.closeSheetRequests == 1 })
        clock.advance(to: .milliseconds(800))
        #expect(await waitUntil { terminated.value })
        closing.cancel()
        await closing.value
        let delegate = ChronicleAppDelegate()
        delegate.assistants = services
        let replied = Flag()
        #expect(delegate.terminateReply(reply: { _ in replied.value = true }) == .terminateLater)
        // The clean-up wait ends at the deadline the sheet wait began, 1 s. It first runs at 999 ms, so a fresh
        // deadline would end near 2 s.
        clock.advance(to: .milliseconds(999))
        #expect(!(await waitUntil(ticks: 20) { replied.value }))
        clock.advance(to: .seconds(1))
        #expect(await waitUntil(ticks: 300) { replied.value })
        daemon.releaseRemove()
    }

    @Test("quitClosingSheet sets quitting before it asks the sheet to close")
    func quitClosingSheetSetsQuittingFirst() async {
        let services = quitServices()
        let quittingAtFirstAsk = Flag()
        let asked = Flag()
        await services.quitClosingSheet(sheetOpen: {
            if !asked.value { asked.value = true; quittingAtFirstAsk.value = services.quitting }
            return false
        }, terminate: {})
        #expect(quittingAtFirstAsk.value)
    }

    @Test("prepareToQuit sets quitting and ends children once")
    func prepareToQuitSetsQuittingAndEndsChildren() {
        let runner = FakeRunner()
        let services = quitServices(runner: runner)
        _ = services.prepareToQuit()
        _ = services.prepareToQuit()
        #expect(services.quitting)
        #expect(runner.terminations == 1)
    }

    @Test("a quit mid Claude Code write keeps the assistant, within the bound")
    func quitMidCodeWriteKeepsTheAssistantWithinTheBound() async throws {
        let cli = try StubCLI()
        let owners = FakeOwnerStore()
        let clock = ManualQuitClock()
        defer { clock.advance(to: .seconds(3_600)) }
        let services = quitServices(owners: owners, claudeCandidates: [cli.path], home: cli.folder.path,
                                    quitClock: clock)
        let setup = await handingOver(services)
        let up = Task { await setup.setUp(.claudeCode, using: services.writer(for: .claudeCode), helperPath: Self.helper) }
        #expect(await waitUntil { cli.pid != nil })
        let child = try #require(cli.pid)
        defer { kill(child, SIGKILL) }
        #expect(await quitAsTheAppDoes(services, setup: setup, clock: clock))
        #expect(await waitUntil(ticks: 50) { kill(child, 0) != 0 })
        _ = await up.value
        #expect(daemon.removes.isEmpty)
        #expect(owners.owner(of: .claudeCode) == nil)
    }

    @Test("a write that reaches its lock after quit began never runs, and the assistant is removed")
    func aWriteQueuedPastQuitIsRemoved() async throws {
        let cli = try StubCLI()
        let services = quitServices(claudeCandidates: [cli.path], home: cli.folder.path)
        let release = Flag()
        let holder = Task { await services.locks.with(.claudeCode) { () async -> Int in
            while !release.value { try? await Task.sleep(for: .milliseconds(5)) }
            return 0
        } }
        #expect(await waitUntil { services.locks.isHeldForTesting.contains(.claudeCode) })
        let setup = await handingOver(services)
        let up = Task { await setup.setUp(.claudeCode, using: services.writer(for: .claudeCode), helperPath: Self.helper) }
        #expect(await waitUntil { services.locks.waitingForTesting(.claudeCode) == 1 })
        services.beginQuit()
        release.value = true
        _ = await holder.value
        #expect(await up.value == .failed(.interrupted))
        await setup.abandon()
        #expect(daemon.removes == [1])
    }

    @Test("after a called-off quit, a fresh Set Up works and Claude Code can run again")
    func cancelledQuitLetsAFreshSetUpWork() async throws {
        let cli = try StubCLI()
        let services = quitServices(claudeCandidates: [cli.path], home: cli.folder.path,
                                    quitLimit: .milliseconds(200))
        await services.quitClosingSheet(sheetOpen: { true }, terminate: {})
        #expect(!services.quitting)
        let setup = await handingOver(services)
        let writer = FakeWriter()
        #expect(await setup.setUp(.claudeDesktop, using: writer, helperPath: Self.helper) == .written)
        #expect(writer.entries.count == 1)
        setup.finish()
        // The runner takes children again: the stub's version check runs, then its add blocks.
        let other = await handingOver(services)
        let up = Task { await other.setUp(.claudeCode, using: services.writer(for: .claudeCode), helperPath: Self.helper) }
        #expect(await waitUntil { cli.pid != nil })
        if let child = cli.pid { kill(child, SIGKILL) }
        _ = await up.value
    }

    @Test("a called-off quit lets a still-open setup's Cancel remove its assistant again")
    func cancelledQuitClearsAStaleWriteUnknown() async {
        let services = quitServices(quitLimit: .milliseconds(200))
        let setup = await handingOver(services)
        let writer = FakeWriter()
        writer.hold = true
        writer.results = [.failed(.claudeTimedOut)]
        let up = Task { await setup.setUp(.claudeDesktop, using: writer, helperPath: Self.helper) }
        #expect(await waitUntil { writer.isHolding })
        let quit = Task { await services.quitClosingSheet(sheetOpen: { true }, terminate: {}) }
        #expect(await waitUntil { services.quitting })
        writer.release()
        _ = await up.value
        await quit.value
        #expect(!services.quitting)
        await setup.abandon()
        #expect(daemon.removes == [1])
    }

    @Test("a called-off quit records the owner for a setup cancelled mid-write")
    func calledOffQuitRecordsAPendingSetupsOwner() async {
        let owners = FakeOwnerStore()
        let services = quitServices(owners: owners, quitLimit: .seconds(1))
        let setup = await handingOver(services)
        let writer = FakeWriter()
        writer.hold = true
        let up = Task { await setup.setUp(.claudeDesktop, using: writer, helperPath: Self.helper) }
        #expect(await waitUntil { writer.isHolding })
        let cancel = Task { await setup.abandon() }
        #expect(await waitUntil { setup.cleanupPending })
        let quit = Task { await services.quitClosingSheet(sheetOpen: { true }, terminate: {}) }
        #expect(await waitUntil { services.quitting })
        writer.release()
        #expect(await up.value == .written)
        #expect(services.quitting)
        #expect(owners.owner(of: .claudeDesktop) == nil)
        await cancel.value
        await quit.value
        #expect(!services.quitting)
        #expect(setup.stage == .done)
        #expect(owners.owner(of: .claudeDesktop) == 1)
    }

    @Test("a called-off quit records the owner for a setup the quit abandoned mid-write")
    func calledOffQuitRecordsAQuitAbandonedSetupsOwner() async {
        let owners = FakeOwnerStore()
        let services = quitServices(owners: owners, quitLimit: .seconds(1))
        let setup = await handingOver(services)
        let writer = FakeWriter()
        writer.hold = true
        let up = Task { await setup.setUp(.claudeDesktop, using: writer, helperPath: Self.helper) }
        #expect(await waitUntil { writer.isHolding })
        let quit = Task { await services.quitClosingSheet(sheetOpen: { true }, terminate: {}) }
        #expect(await waitUntil { services.quitting })
        await setup.abandon()
        #expect(setup.stage == .abandoned)
        writer.release()
        #expect(await up.value == .written)
        #expect(services.quitting)
        #expect(owners.owner(of: .claudeDesktop) == nil)
        await quit.value
        #expect(!services.quitting)
        #expect(owners.owner(of: .claudeDesktop) == 1)
        #expect(daemon.removes.isEmpty)
    }

    @Test("a second Quit gets the full sheet wait again")
    func secondQuitGetsTheFullSheetWait() async {
        let runner = FakeRunner()
        let services = quitServices(runner: runner, quitLimit: .milliseconds(300))
        await services.quitClosingSheet(sheetOpen: { true }, terminate: {})
        #expect(runner.reopenCount == 1)
        let clock = ContinuousClock()
        let start = clock.now
        await services.quitClosingSheet(sheetOpen: { true }, terminate: {})
        #expect(start.duration(to: clock.now) >= .milliseconds(300))
        #expect(services.closeSheetRequests == 2)
        #expect(runner.terminations == 2)
    }

    @Test("a quit mid Claude Desktop write keeps the assistant, within the bound")
    func quitMidDesktopWriteKeepsTheAssistantWithinTheBound() async {
        let files = StallingFileOps()
        let owners = FakeOwnerStore()
        let clock = ManualQuitClock()
        defer { clock.advance(to: .seconds(3_600)) }
        let services = quitServices(owners: owners, desktopFiles: files, quitClock: clock)
        let setup = await handingOver(services)
        let up = Task { await setup.setUp(.claudeDesktop, using: services.writer(for: .claudeDesktop), helperPath: Self.helper) }
        #expect(await waitUntil { files.inReplace })
        #expect(await quitAsTheAppDoes(services, setup: setup, clock: clock))
        files.letGo()
        _ = await up.value
        #expect(daemon.removes.isEmpty)
        #expect(owners.owner(of: .claudeDesktop) == nil)
    }
}
#endif
