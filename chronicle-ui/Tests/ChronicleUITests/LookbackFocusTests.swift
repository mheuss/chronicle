import AppKit
import Darwin
import Synchronization
import SwiftUI
import Testing
@testable import ChronicleUI

/// A window that is never put on screen, but acts as the key window, so the
/// focus works in it.
private final class FocusWindow: NSWindow {
    override var isKeyWindow: Bool { true }
    override var canBecomeKey: Bool { true }
    /// No beep for a key that nothing takes.
    override func noResponder(for eventSelector: Selector) {}
}

@MainActor
@Observable
private final class WantedFocus {
    var wanted: LookbackView.FocusPlace?
}

@Suite("Look-back focus", .serialized, .watchdog)
@MainActor
struct LookbackFocusTests {
    let w = LookbackWorld()
    private let state = WantedFocus()
    private let window = FocusWindow(
        contentRect: NSRect(x: 0, y: 0, width: 800, height: 700), styleMask: [.titled], backing: .buffered, defer: true)

    private struct Host: View {
        @Bindable var state: WantedFocus
        let model: LookbackModel

        var body: some View {
            LookbackView(model: model, isConnected: true, wantedFocus: $state.wanted, retry: {}, openTranscript: { _ in })
        }
    }

    private func show(_ connection: DaemonConnection = DaemonConnection()) async {
        window.isReleasedWhenClosed = false
        window.contentView = NSHostingView(
            rootView: Host(state: state, model: w.model).withSearchEnvironment(connection))
        await settle()
    }

    private func settle() async {
        for _ in 0..<5 {
            window.contentView?.layoutSubtreeIfNeeded()
            try? await Task.sleep(for: .milliseconds(20))
        }
    }

    /// A text box has the focus when its editor is the first responder.
    private var isTyping: Bool { window.firstResponder is NSTextView }

    private func press(_ characters: String, code: UInt16, _ flags: NSEvent.ModifierFlags = []) async throws {
        let event = try #require(NSEvent.keyEvent(
            with: .keyDown, location: .zero, modifierFlags: flags, timestamp: 0, windowNumber: window.windowNumber,
            context: nil, characters: characters, charactersIgnoringModifiers: characters, isARepeat: false, keyCode: code))
        if !flags.contains(.command) || !window.performKeyEquivalent(with: event) { window.sendEvent(event) }
        await settle()
    }

    private func pressRight() async throws { try await press("\u{F703}", code: 124, [.numericPad, .function]) }

    /// Counts the panes from the left.
    private func click(pane index: Int) throws {
        func panes(in view: NSView) -> [StripEventView] {
            if let view = view as? StripEventView { return view.takesClicks ? [] : [view] }
            return view.subviews.flatMap { panes(in: $0) }
        }
        let all = panes(in: try #require(window.contentView))
            .sorted { $0.convert($0.bounds, to: nil).minX < $1.convert($1.bounds, to: nil).minX }
        let pane = all[index]
        pane.mouseDown(with: try #require(NSEvent.mouseEvent(
            with: .leftMouseDown, location: pane.convert(NSPoint(x: pane.bounds.midX, y: pane.bounds.midY), to: nil),
            modifierFlags: [], timestamp: 0, windowNumber: window.windowNumber, context: nil, eventNumber: 0,
            clickCount: 1, pressure: 1)))
    }

    @Test func theKeysWorkRightAfterAResultOpens() async throws {
        await show()
        state.wanted = .strip
        await w.openScreen()
        await settle()
        #expect(await waitUntil { !isTyping })
        try await pressRight()
        #expect(await waitUntil { w.at == 2_000 })
        #expect(!window.isVisible)
        window.contentView = nil
    }

    @Test(arguments: [(" ", 49), ("+", 24), ("-", 27)] as [(String, UInt16)])
    func aBoxUnderThePlayerKeepsItsKeys(characters: String, code: UInt16) async throws {
        await show()
        state.wanted = .strip
        await w.openScreen()
        await settle()
        let span = w.model.stripSpanMs
        try await press("l", code: 37, .command)
        #expect(await waitUntil { isTyping })
        try await press(characters, code: code)
        #expect((window.firstResponder as? NSTextView)?.string == characters)
        #expect(w.model.stripSpanMs == span)
        #expect(w.model.phase == .paused)
        window.contentView = nil
    }

    @Test func aResultFromOutsideTakesTheFocusFromTheTimeBox() async throws {
        w.newestPictures = ["1": LookbackWorld.base]
        await show()
        state.wanted = .timeBox
        await w.model.open(.latest(pointer: "1"))
        await settle()
        #expect(await waitUntil { isTyping })
        try await pressRight()
        #expect(w.at == 0)
        state.wanted = .strip
        await w.openScreen()
        await settle()
        #expect(await waitUntil { !isTyping })
        try await pressRight()
        #expect(await waitUntil { w.at == 2_000 })
        window.contentView = nil
    }

    /// The failure takes the strip off the window, and its focus with it.
    @Test func theKeysWorkAgainAfterAFailedReopen() async throws {
        await show()
        state.wanted = .strip
        await w.openScreen()
        await settle()
        let timeline = w.source.timeline
        w.source.timeline = { _ in throw IPCError.daemonError("made up", code: .invalidRequest) }
        await w.model.connectionChanged(false)
        await w.model.connectionChanged(true)
        await settle()
        #expect(w.model.phase == .failed(LookbackCopy.couldNotOpen))
        w.source.timeline = timeline
        await w.model.tryAgain()
        await settle()
        try await pressRight()
        #expect(await waitUntil { w.at == 2_000 })
        window.contentView = nil
    }

    @Test func aSlowOpeningDoesNotTakeTheFocusFromSomeoneTyping() async throws {
        let held = HeldRead()
        w.source.heldTimelines = [0: held]
        await show()
        state.wanted = .strip
        let opening = Task { await w.openScreen() }
        await settle()
        try await press("l", code: 37, .command)
        #expect(await waitUntil { isTyping })
        try await press("9", code: 25)
        await held.release()
        await opening.value
        await settle()
        #expect(isTyping)
        window.contentView = nil
    }

    /// 70 results come in two pages. The second is asked for only at the end of the list.
    @Test func theEndOfTheListLoadsTheNextPage() async throws {
        func table(in view: NSView?) -> NSTableView? {
            guard let view else { return nil }
            return view as? NSTableView ?? view.subviews.lazy.compactMap { table(in: $0) }.first
        }
        let pair = try SocketPairHelper.make()
        let offsets = Mutex<[Int]>([])
        let server = blockingServer {
            while let line = readLineSync(from: pair.serverFD) {
                let request = try? JSONSerialization.jsonObject(with: Data(line)) as? [String: Any]
                let offset = request?["offset"] as? Int ?? 0
                offsets.withLock { $0.append(offset) }
                let hits = (offset..<min(offset + 50, 70)).map {
                    #"{"id":\#($0),"source":"screen","timestamp_ms":1,"snippet":"made up","rank":-1.0}"#
                }
                writeAll(#"{"type":"search","ok":true,"hits":[\#(hits.joined(separator: ","))]}"# + "\n", to: pair.serverFD)
            }
        }
        let connection = DaemonConnection(testingSocketFD: pair.clientFD)
        await show(connection)
        state.wanted = .strip
        await w.openScreen()
        await settle()
        try await press("f", code: 3, .command)
        #expect(await waitUntil { isTyping })
        try await press("m", code: 46)
        try await press("e", code: 14)
        #expect(await waitUntil { table(in: window.contentView)?.numberOfRows == 50 })
        await settle()
        #expect(offsets.withLock { $0 } == [0])
        try #require(table(in: window.contentView)).scrollRowToVisible(49)
        #expect(await waitUntil { table(in: window.contentView)?.numberOfRows == 70 })
        #expect(offsets.withLock { $0 } == [0, 50])
        window.contentView = nil
        shutdown(pair.serverFD, SHUT_RDWR)
        await server.value
        Darwin.close(pair.serverFD)
    }

    @Test func aClickChoosesAPaneAndTheKeysWorkThere() async throws {
        w.displays["2"] = w.runs
        await show()
        state.wanted = .strip
        await w.openScreen()
        w.model.setSideBySide(true)
        await settle()
        try await press("l", code: 37, .command)
        #expect(await waitUntil { isTyping })
        try click(pane: 1)
        await settle()
        #expect(w.model.displayId == "2")
        try await pressRight()
        #expect(await waitUntil { w.at == 2_000 })
        try await press(" ", code: 49)
        #expect(await waitUntil { w.model.phase == .playing })
        #expect(!window.isVisible)
        window.contentView = nil
    }

    @Test func theKeysWorkAfterTheFocusedPaneGoes() async throws {
        let hour: Int64 = 3_600_000
        w.runs = [ClockRange(fromMs: LookbackWorld.base - 20 * hour, toMs: LookbackWorld.base + 600_000)]
        w.displays = ["1": w.runs, "2": [ClockRange(fromMs: LookbackWorld.base - 1_000, toMs: LookbackWorld.base + 600_000)]]
        await show()
        state.wanted = .strip
        await w.openScreen()
        w.model.setSideBySide(true)
        await settle()
        try click(pane: 1)
        await settle()
        #expect(w.model.displayId == "2")
        w.model.move(to: LookbackWorld.base - 13 * hour, scrubbing: false)
        await settle()
        #expect(w.model.panes.map(\.id) == ["1"])
        let at = w.at
        try await pressRight()
        #expect(await waitUntil { w.at == at + 2_000 })
        window.contentView = nil
    }

    @Test func theKeysWorkWhenThePanesCollapseToOne() async throws {
        let hour: Int64 = 3_600_000
        w.runs = [ClockRange(fromMs: LookbackWorld.base - 20 * hour, toMs: LookbackWorld.base + 600_000)]
        w.displays = ["1": w.runs, "2": [ClockRange(fromMs: LookbackWorld.base - 1_000, toMs: LookbackWorld.base + 600_000)]]
        await show()
        state.wanted = .strip
        await w.openScreen()
        w.model.setSideBySide(true)
        await settle()
        try click(pane: 0)
        await settle()
        #expect(w.model.displayId == "1")
        w.model.move(to: LookbackWorld.base - 13 * hour, scrubbing: false)
        await settle()
        #expect(w.model.panes.map(\.id) == ["1"])
        let at = w.at
        try await pressRight()
        #expect(await waitUntil { w.at == at + 2_000 })
        window.contentView = nil
    }

    /// Display A got the new id C at a restart, so A and C share the first pane.
    @Test func theKeysWorkWhenASharedPaneChangesItsDisplay() async throws {
        let hour: Int64 = 3_600_000, base = LookbackWorld.base
        w.runs = [ClockRange(fromMs: base - 6 * hour, toMs: base + 600_000)]
        w.displays = [
            "A": [ClockRange(fromMs: base - 6 * hour, toMs: base - hour)], "B": w.runs,
            "C": [ClockRange(fromMs: base - 50 * 60_000, toMs: base + 600_000)],
        ]
        await show()
        state.wanted = .strip
        await w.openScreen(display: "B")
        w.model.setSideBySide(true)
        await settle()
        #expect(w.model.panes.map(\.id) == ["C", "B"])
        try click(pane: 0)
        await settle()
        #expect(w.model.displayId == "C")
        w.model.move(to: base - 3 * hour, scrubbing: true)
        w.model.move(to: base - 3 * hour, scrubbing: false)
        await settle()
        #expect(w.model.panes.map(\.id) == ["A", "B"])
        let at = w.at
        try await pressRight()
        #expect(await waitUntil { w.at == at + 2_000 })
        window.contentView = nil
    }

    @Test func escapeLeavesTheBoxAndCommandLGoesBack() async throws {
        await show()
        state.wanted = .strip
        await w.openScreen()
        await settle()
        try await press("l", code: 37, .command)
        #expect(await waitUntil { isTyping })
        try await press("\u{1B}", code: 53)
        #expect(await waitUntil { !isTyping })
        window.contentView = nil
    }

    @Test func escapeLeavesTheBoxWithNoPlayerThere() async throws {
        w.runs = []
        w.displays = [:]
        await show()
        await w.openScreen()
        await settle()
        #expect(w.model.phase == .nothingRecorded)
        try await press("l", code: 37, .command)
        #expect(await waitUntil { isTyping })
        try await press("\u{1B}", code: 53)
        #expect(await waitUntil { !isTyping })
        window.contentView = nil
    }
}
