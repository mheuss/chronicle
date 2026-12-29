#if CHRONICLE_ASSISTANTS
import Foundation
import Testing
@testable import ChronicleUI

@MainActor
final class FakePasteboard: Pasteboard {
    var changeCount = 0
    var writeSucceeds = true
    /// Another app copies during the write.
    var anotherAppCopiesDuringWrite = false
    private(set) var written: [(String, [String])] = []
    private(set) var prepares: [Bool] = []
    private(set) var clears = 0

    func prepareForNewContents(currentHostOnly: Bool) -> Int {
        prepares.append(currentHostOnly); changeCount += 1; return changeCount
    }
    func write(string: String, markerTypes: [String]) -> Bool {
        guard writeSucceeds else { return false }
        if anotherAppCopiesDuringWrite { changeCount += 1 }
        written.append((string, markerTypes)); return true
    }
    func clearContents() -> Int { clears += 1; changeCount += 1; return changeCount }
}

@MainActor
final class ManualSleep {
    private var waiters: [CheckedContinuation<Void, Never>] = []
    private(set) var started = 0
    private(set) var durations: [Duration] = []
    func fireFirst() { if !waiters.isEmpty { waiters.removeFirst().resume() } }
    func sleep(_ d: Duration) async {
        started += 1
        durations.append(d)
        await withCheckedContinuation { (c: CheckedContinuation<Void, Never>) in waiters.append(c) }
    }
    func fire() { let w = waiters; waiters = []; w.forEach { $0.resume() } }
}

func testToken(_ value: String = "chra_test") throws -> AssistantToken {
    try JSONDecoder().decode(AssistantToken.self, from: Data("\"\(value)\"".utf8))
}

@Suite("Token hand-over and the clipboard", .timeLimit(.minutes(1)), .watchdog)
@MainActor
struct TokenHandoverTests {
    let daemon = FakeAssistantDaemon()
    let pasteboard = FakePasteboard()
    let sleep = ManualSleep()
    let clearer: ClipboardClearer
    let handover: TokenHandover

    init() throws {
        let sleep = self.sleep
        clearer = ClipboardClearer(pasteboard: pasteboard, sleep: { await sleep.sleep($0) })
        handover = TokenHandover(id: 7, token: try testToken(), daemon: daemon)
    }

    @Test("take gives the token once")
    func takeGivesTheTokenOnce() throws {
        let token = try #require(handover.take())
        #expect(token.withSecret { $0 } == "chra_test")
        #expect(handover.take() == nil)
        #expect(handover.handedOver)
    }

    @Test("copy writes the token with both markers, on this Mac only")
    func copyWritesWithBothMarkersOnThisMacOnly() {
        #expect(handover.copy(using: clearer))
        #expect(pasteboard.prepares == [true])
        #expect(pasteboard.written.first?.0 == "chra_test")
        #expect(pasteboard.written.first?.1 == ["org.nspasteboard.ConcealedType", "org.nspasteboard.TransientType"])
        #expect(handover.handedOver)
        #expect(handover.take() == nil)
    }

    @Test("a failed write keeps the token")
    func failedWriteKeepsTheToken() {
        pasteboard.writeSucceeds = false
        #expect(!handover.copy(using: clearer))
        #expect(!handover.handedOver)
        #expect(!clearer.hasTimerForTesting)
        #expect(handover.take() != nil)
    }

    @Test("a copy starts one 60-second clear timer")
    func successfulCopyStartsOneTimer() async {
        #expect(handover.copy(using: clearer))
        #expect(clearer.hasTimerForTesting)
        #expect(await waitUntil { sleep.started == 1 })
        #expect(sleep.durations == [.seconds(60)])
    }

    @Test("a second copy replaces the first timer")
    func secondCopyReplacesTheFirstTimer() async throws {
        #expect(clearer.copy(try testToken("chra_first")))
        #expect(await waitUntil { sleep.started == 1 })
        #expect(clearer.copy(try testToken("chra_second")))
        #expect(await waitUntil { sleep.started == 2 })
        // The first timer ends here. It was cancelled, so it must not clear.
        sleep.fireFirst()
        #expect(await waitUntil { clearer.timerEndsForTesting == 1 })
        #expect(pasteboard.clears == 0)
        sleep.fire()
        #expect(await waitUntil { pasteboard.clears == 1 })
    }

    @Test("the timer is gone once it has run")
    func timerIsGoneOnceItRan() async {
        #expect(handover.copy(using: clearer))
        #expect(await waitUntil { sleep.started == 1 })
        sleep.fire()
        #expect(await waitUntil { !clearer.hasTimerForTesting })
    }

    @Test("the ownership count comes from prepare, not from after the write")
    func ownershipCountComesFromPrepare() async {
        pasteboard.anotherAppCopiesDuringWrite = true
        #expect(handover.copy(using: clearer))
        #expect(await waitUntil { sleep.started == 1 })
        sleep.fire()
        #expect(await waitUntil { clearer.ownedCountForTesting == nil })
        #expect(pasteboard.clears == 0)
    }

    @Test("the timer clears the clipboard while the item is still ours")
    func clearsAfterTheTimerWhenStillOurs() async {
        #expect(handover.copy(using: clearer))
        #expect(await waitUntil { sleep.started == 1 })
        sleep.fire()
        #expect(await waitUntil { pasteboard.clears == 1 })
    }

    @Test("the app stays awake while a clear is pending")
    func staysAwakeWhileAClearIsPending() async {
        #expect(!clearer.holdsAwakeForTesting)
        #expect(handover.copy(using: clearer))
        #expect(clearer.holdsAwakeForTesting)
        #expect(await waitUntil { sleep.started == 1 })
        sleep.fire()
        #expect(await waitUntil { !clearer.holdsAwakeForTesting })
    }

    @Test("a second copy keeps the one awake hold")
    func secondCopyKeepsOneAwakeHold() async throws {
        #expect(handover.copy(using: clearer))
        let second = TokenHandover(id: 8, token: try testToken(), daemon: daemon)
        #expect(second.copy(using: clearer))
        #expect(clearer.awakeBeginsForTesting == 1)
        #expect(await waitUntil { sleep.started == 2 })
        sleep.fire()
        #expect(await waitUntil { !clearer.holdsAwakeForTesting })
    }

    @Test("the timer leaves a newer item alone")
    func leavesANewerItemAlone() async {
        #expect(handover.copy(using: clearer))
        #expect(await waitUntil { sleep.started == 1 })
        pasteboard.changeCount += 1
        sleep.fire()
        #expect(await waitUntil { clearer.ownedCountForTesting == nil })
        #expect(pasteboard.clears == 0)
    }

    @Test("the quit check clears at once while the item is still ours")
    func quitCheckClearsAtOnceWhenStillOurs() {
        #expect(handover.copy(using: clearer))
        clearer.clearIfStillOurs()
        #expect(pasteboard.clears == 1)
    }

    @Test("the quit check leaves a newer item alone")
    func quitCheckLeavesANewerItem() {
        #expect(handover.copy(using: clearer))
        pasteboard.changeCount += 1
        clearer.clearIfStillOurs()
        #expect(pasteboard.clears == 0)
    }

    @Test("abandon removes the assistant once")
    func abandonRemovesOnce() async {
        #expect(await handover.abandon())
        #expect(await handover.abandon())
        #expect(daemon.removes == [7])
        #expect(handover.take() == nil)
    }

    @Test("abandon after a hand-over sends nothing")
    func abandonAfterAHandOverSendsNothing() async {
        #expect(handover.copy(using: clearer))
        #expect(await handover.abandon())
        #expect(daemon.removes.isEmpty)
    }

    @Test("a failed remove is reported")
    func failedAbandonReturnsFalse() async {
        daemon.removeError = IPCError.connectionClosed
        #expect(!(await handover.abandon()))
        #expect(!(await handover.abandon()))
        #expect(daemon.removes.count == 1)
    }

    @Test("use hands over only on written")
    func useHandsOverOnlyOnWritten() async {
        let writer = FakeWriter()
        #expect(await handover.use(command: "/A/chronicle-mcp") { await writer.write($0) } == .written)
        #expect(handover.handedOver)
        #expect(await handover.use(command: "/A/chronicle-mcp") { await writer.write($0) } == .failed(.interrupted))
        #expect(writer.entries.count == 1)
    }

    @Test("a failed use keeps the token")
    func failedUseKeepsTheToken() async {
        let writer = FakeWriter()
        writer.results = [.failed(.saveFailed), .written]
        #expect(await handover.use(command: "/A/chronicle-mcp") { await writer.write($0) } == .failed(.saveFailed))
        #expect(!handover.handedOver)
        #expect(await handover.use(command: "/A/chronicle-mcp") { await writer.write($0) } == .written)
        #expect(handover.handedOver)
    }

    @Test("a second use while writing is busy")
    func secondUseWhileWritingIsBusy() async {
        let writer = FakeWriter()
        writer.hold = true
        let handover = self.handover
        let first = Task { await handover.use(command: "/A/chronicle-mcp") { await writer.write($0) } }
        #expect(await waitUntil { writer.isHolding })
        #expect(await handover.use(command: "/A/chronicle-mcp") { await writer.write($0) } == .busy)
        #expect(writer.entries.count == 1)
        writer.release()
        #expect(await first.value == .written)
    }

    @Test("copy while writing is refused")
    func copyWhileWritingIsRefused() async {
        let writer = FakeWriter()
        writer.hold = true
        let handover = self.handover
        let first = Task { await handover.use(command: "/A/chronicle-mcp") { await writer.write($0) } }
        #expect(await waitUntil { writer.isHolding })
        #expect(!handover.copy(using: clearer))
        #expect(pasteboard.written.isEmpty)
        writer.release()
        _ = await first.value
        #expect(handover.handedOver)
    }

    @Test("a late completion hands over once")
    func lateCompletionHandsOverOnce() async {
        let writer = FakeWriter()
        writer.hold = true
        let handover = self.handover
        let first = Task { await handover.use(command: "/A/chronicle-mcp") { await writer.write($0) } }
        #expect(await waitUntil { writer.isHolding })
        #expect(await handover.abandon())
        writer.release()
        _ = await first.value
        #expect(handover.handedOver)
        #expect(daemon.removes.isEmpty)
        #expect(!handover.copy(using: clearer))
    }

    @Test("an abandon during a write does nothing, and a later one still removes")
    func abandonDuringAWriteThenALaterAbandonRemoves() async {
        let writer = FakeWriter()
        writer.hold = true
        writer.results = [.failed(.saveFailed)]
        let handover = self.handover
        let first = Task { await handover.use(command: "/A/chronicle-mcp") { await writer.write($0) } }
        #expect(await waitUntil { writer.isHolding })
        #expect(await handover.abandon())
        #expect(daemon.removes.isEmpty)
        writer.release()
        _ = await first.value
        #expect(await handover.abandon())
        #expect(daemon.removes == [7])
    }

    @Test("take is refused while a write runs")
    func takeWhileWritingIsRefused() async {
        let writer = FakeWriter()
        writer.hold = true
        let handover = self.handover
        let first = Task { await handover.use(command: "/A/chronicle-mcp") { await writer.write($0) } }
        #expect(await waitUntil { writer.isHolding })
        #expect(handover.take() == nil)
        writer.release()
        _ = await first.value
    }

    @Test("an entry never prints its token")
    func entryHidesTheToken() throws {
        let entry = ClientServerEntry(command: "/A/chronicle-mcp", token: try testToken())
        #expect(!String(describing: entry).contains("chra_test"))
        #expect(!String(reflecting: entry).contains("chra_test"))
        #expect(Mirror(reflecting: entry).children.count == 0)
    }

    @Test("an entry's stdin JSON carries the token")
    func entryStdinCarriesTheToken() throws {
        let entry = ClientServerEntry(command: "/A/chronicle-mcp", token: try testToken())
        let object = try #require(try JSONSerialization.jsonObject(with: entry.secretStdinJSON()) as? [String: Any])
        #expect(object["type"] as? String == "stdio")
        #expect(object["command"] as? String == "/A/chronicle-mcp")
        #expect((object["args"] as? [String]) == [])
        #expect((object["env"] as? [String: String])?["CHRONICLE_ASSIST_TOKEN"] == "chra_test")
    }
}

/// The clearer may read only `changeCount`, never the contents. Reading the
/// contents is what would trigger the pasteboard access alert.
@Suite("Clipboard clearer never reads the contents", .timeLimit(.minutes(1)), .watchdog)
struct ClipboardClearerReadScanTests {
    static let readAPIs = [
        "string(forType", "data(forType", "propertyList(forType", "readObjects",
        "pasteboardItems", ".types", "availableType", "canReadItem", "canReadObject",
        "readFileContentsType", "readFileWrapper", "detect",
    ]

    static func reads(in text: String) -> [String] {
        readAPIs.filter { text.contains($0) }
    }

    /// A real AppKit spelling of each read, with the pattern meant to catch it.
    static let realReads: [(call: String, pattern: String)] = [
        ("board.string(forType: .string)", "string(forType"),
        ("board.data(forType: .string)", "data(forType"),
        ("board.propertyList(forType: .fileURL)", "propertyList(forType"),
        ("board.readObjects(forClasses: [NSString.self])", "readObjects"),
        ("board.pasteboardItems", "pasteboardItems"),
        ("board.types", ".types"),
        ("board.availableType(from: [.string])", "availableType"),
        ("board.canReadItem(withDataConformingToTypes: [])", "canReadItem"),
        ("board.canReadObject(forClasses: [], options: nil)", "canReadObject"),
        ("board.readFileContentsType(nil, toFile: \"\")", "readFileContentsType"),
        ("board.readFileWrapper()", "readFileWrapper"),
        ("board.detectPatterns(for: []) { _ in }", "detect"),
        ("try await board.detectedPatterns(for: [])", "detect"),
        ("try await board.detectedValues(for: [])", "detect"),
    ]

    @Test("every pattern catches a real read, and every pattern is tried")
    func everyReadAPIIsCaught() {
        for (call, pattern) in Self.realReads {
            #expect(Self.reads(in: call).contains(pattern), "\(call)")
        }
        #expect(Set(Self.realReads.map(\.pattern)) == Set(Self.readAPIs))
    }

    @Test("the scan catches a planted read")
    func scanCatchesAPlantedRead() {
        #expect(!Self.reads(in: "let s = board.string(forType: .string)").isEmpty)
        #expect(!Self.reads(in: "_ = board.pasteboardItems").isEmpty)
        #expect(!Self.reads(in: "board.detectPatterns(for: [.probableWebURL]) { _ in }").isEmpty)
        #expect(!Self.reads(in: "_ = board.readFileWrapper()").isEmpty)
        #expect(Self.reads(in: "_ = board.changeCount").isEmpty)
    }

    @Test("ClipboardClearer.swift reads no pasteboard contents")
    func clearerReadsNoContents() throws {
        let file = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
            .appendingPathComponent("Sources/ChronicleUI/ClipboardClearer.swift")
        let text = try String(contentsOf: file, encoding: .utf8)
        #expect(Self.reads(in: text) == [])
    }
}
#endif
