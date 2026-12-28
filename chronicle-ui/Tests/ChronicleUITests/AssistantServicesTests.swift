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

    @Test("Quit still terminates after the limit if the sheet stays")
    func quitTerminatesAfterTheLimit() async {
        let services = services(quitLimit: .milliseconds(200))
        let terminated = Flag()
        let clock = ContinuousClock()
        let start = clock.now
        await services.quitClosingSheet(sheetOpen: { true }, terminate: { terminated.value = true })
        #expect(terminated.value)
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
        let services = services()
        _ = await handingOver(services)
        daemon.holdRemove = true
        let clock = ContinuousClock()
        let start = clock.now
        let quit = Task { await services.finishQuit() }
        quit.cancel()
        await quit.value
        #expect(start.duration(to: clock.now) < .seconds(1))
        daemon.releaseRemove()
        #expect(await waitUntil { daemon.removes == [1] })
    }
}
#endif
