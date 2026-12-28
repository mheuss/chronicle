import AppKit
import SwiftUI
import Testing
@testable import ChronicleUI

@Suite("Look-back picture at actual size", .watchdog)
@MainActor
struct LookbackPictureTests {
    let view = PictureScrollView(frame: NSRect(x: 0, y: 0, width: 800, height: 600))

    init() { show() }

    func show(width: Int = 3_440, height: Int = 1_440) {
        view.show(FrameLoaderTests.image(width: width, height: height), label: "Screenshot from Notes")
        view.layoutSubtreeIfNeeded()
    }

    var origin: NSPoint { view.contentView.bounds.origin }

    @Test func actualSizeIsOnePointForEachPixel() {
        #expect(view.documentView?.frame.size == NSSize(width: 3_440, height: 1_440))
    }

    @Test func theScrollPlaceStaysWhenThePictureChanges() {
        view.scroll(dx: 500, dy: 300)
        #expect(origin == NSPoint(x: 500, y: 300))
        show()
        #expect(origin == NSPoint(x: 500, y: 300))
    }

    /// A break's text takes the view away, and the next picture makes a new one.
    @Test func theScrollPlaceStaysAcrossABreak() {
        let scroller = PictureScroller()
        view.scroll(dx: 500, dy: 300)
        scroller.disappeared(view)
        func next(width: Int = 3_440) -> NSPoint {
            let next = PictureScrollView(frame: .zero)
            next.show(FrameLoaderTests.image(width: width, height: 1_440), label: "")
            scroller.appeared(next)
            next.setFrameSize(NSSize(width: 800, height: 600))
            next.layoutSubtreeIfNeeded()
            return next.contentView.bounds.origin
        }
        #expect(next() == NSPoint(x: 500, y: 300))
        #expect(next(width: 3_000) == .zero)
        scroller.forget()
        #expect(next() == .zero)
    }

    /// The same through SwiftUI, which makes and drops the views. No window is used.
    @Test func swiftUIKeepsTheScrollPlaceAcrossABreak() async throws {
        let shown = Shown()
        let host = NSHostingView(rootView: PictureHost(shown: shown, scroller: PictureScroller()))
        host.frame = NSRect(x: 0, y: 0, width: 800, height: 600)
        func find(_ view: NSView) -> PictureScrollView? {
            host.layoutSubtreeIfNeeded()
            return (view as? PictureScrollView) ?? view.subviews.lazy.compactMap(find).first
        }
        #expect(await waitUntil { find(host) != nil })
        try #require(find(host)).scroll(dx: 500, dy: 300)
        shown.isAtBreak = true
        #expect(await waitUntil { find(host) == nil })
        shown.isAtBreak = false
        #expect(await waitUntil { find(host)?.contentView.bounds.origin == NSPoint(x: 500, y: 300) })
    }

    @Observable final class Shown { var isAtBreak = false }

    struct PictureHost: View {
        let shown: Shown
        let scroller: PictureScroller

        var body: some View {
            if shown.isAtBreak {
                Text("Nothing was recorded")
            } else {
                ActualSizePicture(
                    image: FrameLoaderTests.image(width: 3_440, height: 1_440), label: "", scroller: scroller)
            }
        }
    }

    @Test func everyEdgeCanBeReached() {
        let visible = view.contentView.bounds.size
        view.scroll(dx: 10_000, dy: 10_000)
        #expect(origin == NSPoint(x: 3_440 - visible.width, y: 1_440 - visible.height))
        view.scroll(dx: -10_000, dy: -10_000)
        #expect(origin == .zero)
    }

    @Test func aStepScrollsATenthOfWhatIsVisible() {
        let visible = view.contentView.bounds.size
        view.scrollStep(.right)
        view.scrollStep(.down)
        #expect(abs(origin.x - visible.width / 10) <= 0.5)
        #expect(abs(origin.y - visible.height / 10) <= 0.5)
        view.scrollStep(.left)
        view.scrollStep(.up)
        #expect(origin == .zero)
    }

    @Test func aSmallPictureSitsInTheMiddle() {
        show(width: 200, height: 100)
        let visible = view.contentView.bounds.size
        #expect(origin == NSPoint(x: (200 - visible.width) / 2, y: (100 - visible.height) / 2))
    }

    @Test func voiceOverHearsTheLabelAndTheScrollActions() {
        let picture = view.documentView
        #expect(picture?.accessibilityLabel() == "Screenshot from Notes")
        #expect(picture?.accessibilityCustomActions()?.map(\.name) == ["Scroll up", "Scroll down", "Scroll left", "Scroll right"])
    }

    @Test func eachVoiceOverActionScrollsItsWay() throws {
        view.scroll(dx: 500, dy: 300)
        let actions = try #require(view.documentView?.accessibilityCustomActions())
        for (action, way) in zip(actions, [(0, -1), (0, 1), (-1, 0), (1, 0)]) {
            let before = origin
            #expect(action.handler?() == true)
            #expect((origin.x - before.x).sign(orZero: 1) == way.0)
            #expect((origin.y - before.y).sign(orZero: 1) == way.1)
        }
    }
}

@Suite("Look-back keys", .watchdog)
struct LookbackKeyTests {
    @Test func theFocusLeavesThePanesWhenItsPaneGoesOrOnlyOneIsLeft() {
        #expect(LookbackView.focusLeavesPanes(focused: "1", shown: ["1"]))
        #expect(LookbackView.focusLeavesPanes(focused: "2", shown: ["1", "3"]))
        #expect(!LookbackView.focusLeavesPanes(focused: "2", shown: ["1", "2"]))
        #expect(!LookbackView.focusLeavesPanes(focused: nil, shown: ["1"]))
    }

    @Test func eachKeyDoesWhatTheTableSays() {
        #expect(LookbackKey.action(for: .space, modifiers: []) == .playOrPause)
        #expect(LookbackKey.action(for: .leftArrow, modifiers: []) == .step(-1))
        #expect(LookbackKey.action(for: .rightArrow, modifiers: []) == .step(1))
        #expect(LookbackKey.action(for: .leftArrow, modifiers: .shift) == .move(tenths: -1))
        #expect(LookbackKey.action(for: .rightArrow, modifiers: .shift) == .move(tenths: 1))
        #expect(LookbackKey.action(for: "+", modifiers: .shift) == .zoomIn)
        #expect(LookbackKey.action(for: "=", modifiers: []) == .zoomIn)
        #expect(LookbackKey.action(for: "-", modifiers: []) == .zoomOut)
        #expect(LookbackKey.action(for: .upArrow, modifiers: .option) == .scroll(.up))
        #expect(LookbackKey.action(for: .rightArrow, modifiers: .option) == .scroll(.right))
    }

    @Test func anArrowWithAnotherFlagStillCounts() {
        #expect(LookbackKey.action(for: .leftArrow, modifiers: [.numericPad]) == .step(-1))
    }

    @Test func otherCombinationsAreLeftAlone() {
        #expect(LookbackKey.action(for: .space, modifiers: .command) == nil)
        #expect(LookbackKey.action(for: .leftArrow, modifiers: .command) == nil)
        #expect(LookbackKey.action(for: .leftArrow, modifiers: [.shift, .option]) == nil)
        #expect(LookbackKey.action(for: .upArrow, modifiers: []) == nil)
        #expect(LookbackKey.action(for: "a", modifiers: []) == nil)
    }
}

extension LookbackKeyTests {
    func response(
        _ key: KeyEquivalent, isRepeat: Bool = false, stripHasFocus: Bool = true
    ) -> LookbackKey.Response {
        LookbackKey.response(
            to: key, modifiers: [], isRepeat: isRepeat, stripHasFocus: stripHasFocus)
    }

    @Test func aHeldSpacePlaysOrPausesOnce() {
        #expect(response(.space) == .perform(.playOrPause))
        #expect(response(.space, isRepeat: true) == .swallow)
        #expect(response(.rightArrow, isRepeat: true) == .perform(.step(1)))
    }

    @Test func spaceIsLeftToAFocusedButton() {
        #expect(response(.space, stripHasFocus: false) == .ignore)
        #expect(response(.rightArrow, stripHasFocus: false) == .perform(.step(1)))
    }
}

private extension CGFloat {
    func sign(orZero slop: CGFloat) -> Int { abs(self) < slop ? 0 : self < 0 ? -1 : 1 }
}

/// Holds a pan's end until the test releases it.
@MainActor final class HeldPanEnd {
    private let gate = HeldRead()
    /// Unless the pan end was cancelled, the control calls `endPan` in the
    /// same main-actor job that sets this.
    private(set) var hasEnded = false

    func wait() async {
        await gate.wait()
        hasEnded = true
    }

    func release() async { await gate.release() }
}

@Suite("Look-back strip control", .watchdog)
@MainActor
struct StripControlTests {
    let w = LookbackWorld()

    func control(_ end: HeldPanEnd? = nil) -> StripControl {
        let control = end.map { end in StripControl(model: w.model) { await end.wait() } }
            ?? StripControl(model: w.model)
        control.width = 1_000
        return control
    }

    @Test func aZoomChangesTheScrubStep() async {
        await w.openScreen()
        let control = control(HeldPanEnd())
        #expect(control.spanMs == w.model.stripSpanMs)
        control.zoom(by: 12)
        #expect(w.model.stripSpanMs == 300_000)
        control.handle(.pan(points: -10))
        await w.settle()
        #expect(w.source.frameAsks.last?.step == 500)
    }

    @Test func aPanMovesTimeAndEndsWithExactPictures() async {
        await w.openScreen()
        let end = HeldPanEnd()
        let control = control(end)
        control.handle(.pan(points: 100))
        #expect(w.at == -360_000)
        await w.settle()
        #expect(w.source.frameAsks.last?.step == 6_000)
        await end.release()
        #expect(await waitUntil { w.source.frameAsks.last?.step == 0 })
        #expect(w.at == -360_000)
    }

    @Test func aClickGoesToItsTimeAtOnce() async {
        await w.openScreen()
        let control = control()
        control.handle(.pan(points: 1))
        control.handle(.go(x: 600))
        await w.settle()
        #expect(w.at == 356_400)
        #expect(w.source.frameAsks.last?.step == 0)
        // The pan's own end must not send another move.
        let asks = w.source.playbackAsks.count
        control.endPan()
        await w.settle()
        #expect(w.source.playbackAsks.count == asks)
    }

    @Test func aStepAfterAPanIsNotUndone() async {
        w.unsaved = [ClockRange(fromMs: LookbackWorld.base - 100_000, toMs: LookbackWorld.base + 200_000)]
        await w.openScreen()
        let end = HeldPanEnd()
        let control = control(end)
        control.handle(.pan(points: -10))
        let held = HeldRead()
        w.source.heldFrames = [w.source.frameAsks.count + 1: held]
        w.model.step(by: 1)
        await w.settle()
        await end.release()
        #expect(await waitUntil { end.hasEnded })
        await held.release()
        #expect(await waitUntil { w.at == 200_000 })
    }

    @Test func playRightAfterAPanSeeksOnce() async {
        await w.openScreen()
        let end = HeldPanEnd()
        let control = control(end)
        control.handle(.pan(points: -10))
        w.model.play()
        let moves = w.source.playbackAsks.count
        await end.release()
        #expect(await waitUntil { end.hasEnded })
        await w.settle()
        #expect(w.source.playbackAsks.count <= moves + 1)
        #expect(!w.model.isScrubbing)
        #expect(w.model.phase == .playing)
    }

    @Test func aDragEndsOnlyWhenTheMouseIsUp() async {
        await w.openScreen()
        let control = control()
        control.handle(.drag(points: 100))
        try? await Task.sleep(for: .milliseconds(400))
        #expect(w.model.isScrubbing)
        control.endPan()
        #expect(!w.model.isScrubbing)
        #expect(w.at == -360_000)
        await w.settle()
        #expect(w.source.frameAsks.last?.step == 0)
    }

    @Test func aPauseDuringAPanLoadsExactPictures() async {
        await w.openScreen()
        w.model.play()
        await w.settle()
        control().handle(.drag(points: 100))
        w.model.pause()
        await w.settle()
        #expect(w.source.frameAsks.last?.step == 0)
    }

    @Test func aFailedEndOfTheStripIsAskedForAgain() async {
        w.nowMs = LookbackWorld.base + LookbackWorld.day
        await w.openScreen()
        let control = control()
        control.zoom(by: 0.000_1)
        let timeline = w.source.timeline
        w.source.timeline = { _ in throw IPCError.daemonError("made up", code: .invalidRequest) }
        #expect(await !control.loadTimeline())
        w.source.timeline = timeline
        #expect(await control.loadTimeline())
        #expect(w.model.timeline.isLoaded(at: LookbackWorld.base - 12 * 3_600_000))
    }

    @Test func aStripThatMovedOnAsksForNoMoreDays() async {
        w.nowMs = LookbackWorld.base + LookbackWorld.day
        await w.openScreen()
        let control = control()
        control.zoom(by: 0.000_1)
        w.model.move(to: LookbackWorld.base - 10 * LookbackWorld.day, scrubbing: true)
        await w.settle()
        let asked = w.source.timelineAsks.count
        let held = HeldRead()
        w.source.heldTimelines = [asked: held]
        // 14:00, so the strip's right end is in the next day.
        w.model.move(to: LookbackWorld.base - 20 * LookbackWorld.day + 4 * 3_600_000, scrubbing: true)
        await w.settle()
        let load = Task { await control.loadTimeline() }
        await w.settle()
        let before = w.source.timelineAsks.count
        load.cancel()
        await held.release()
        #expect(await !load.value)
        #expect(w.source.timelineAsks.count == before)
    }

    @Test func aStepOfTheStripIsATenth() async {
        await w.openScreen()
        let control = control()
        control.move(tenths: 1)
        #expect(w.at == 360_000)
        control.move(tenths: -2)
        #expect(w.at == -360_000)
    }

    @Test func theTimelineIsLoadedAtBothEndsOnlyOnceOpen() async {
        let control = control()
        await control.loadTimeline()
        #expect(w.source.timelineAsks.isEmpty)
        w.nowMs = LookbackWorld.base + LookbackWorld.day
        await w.openScreen()
        control.zoom(by: 0.000_1)
        await control.loadTimeline()
        // 24 h around 10:00 reach into the day before.
        #expect(w.source.timelineAsks.map(\.from) == [
            LookbackWorld.base - 10 * 3_600_000, LookbackWorld.base - 34 * 3_600_000,
        ])
    }
}

@Suite("Strip events", .watchdog)
@MainActor
struct StripEventTests {
    func event(_ type: NSEvent.EventType, x: Double) throws -> NSEvent {
        try #require(NSEvent.mouseEvent(
            with: type, location: NSPoint(x: x, y: 5), modifierFlags: [], timestamp: 0, windowNumber: 0,
            context: nil, eventNumber: 0, clickCount: 1, pressure: 1))
    }

    @Test func aClickOverThePictureDoesNotMoveTime() throws {
        let view = StripEventView()
        var inputs: [StripInput] = []
        view.handle = { inputs.append($0) }
        var presses = 0
        view.pressed = { presses += 1 }
        func click() throws {
            view.mouseDown(with: try event(.leftMouseDown, x: 40))
            view.mouseUp(with: try event(.leftMouseUp, x: 40))
        }
        view.takesClicks = false
        try click()
        #expect(inputs == [])
        view.takesClicks = true
        try click()
        #expect(inputs == [.go(x: 40)])
        // Each press gives the strip the keys.
        #expect(presses == 2)
    }

    /// The windows in these tests are never put on screen.
    func window(_ view: NSView) -> NSWindow {
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 800, height: 600), styleMask: [.titled], backing: .buffered, defer: true)
        window.isReleasedWhenClosed = false
        window.contentView = view
        return window
    }

    @Test func aDragEndsWhenItsViewGoesAway() async throws {
        let view = StripEventView()
        var ends = 0
        view.dragEnded = { ends += 1 }
        let window = window(NSView())
        window.contentView?.addSubview(view)
        view.removeFromSuperview()
        window.contentView?.addSubview(view)
        view.mouseDown(with: try event(.leftMouseDown, x: 40))
        view.mouseDragged(with: try event(.leftMouseDragged, x: 80))
        view.removeFromSuperview()
        #expect(await waitUntil { ends == 1 })
    }

    @Test func oneViewTakesTheEventsAcrossABreak() async throws {
        let w = LookbackWorld()
        await w.openScreen()
        #expect(await w.shows(0))
        let host = NSHostingView(
            rootView: LookbackView(
                model: w.model, isConnected: true, wantedFocus: .constant(nil), retry: {}, openTranscript: { _ in })
                .withSearchEnvironment())
        let window = window(host)
        func pictureEvents(in view: NSView) -> StripEventView? {
            if let view = view as? StripEventView, !view.takesClicks { return view }
            return view.subviews.lazy.compactMap { pictureEvents(in: $0) }.first
        }
        func settledEvents() async -> StripEventView? {
            for _ in 0..<5 {
                host.layoutSubtreeIfNeeded()
                try? await Task.sleep(for: .milliseconds(20))
            }
            return pictureEvents(in: host)
        }
        let first = try #require(await settledEvents())
        w.model.move(to: LookbackWorld.base + 700_000, scrubbing: true)
        #expect(await waitUntil { w.isNotRecorded })
        #expect(await settledEvents() === first)
        w.model.move(to: LookbackWorld.base + 100_000, scrubbing: true)
        #expect(await w.shows(100_000))
        #expect(await settledEvents() === first)
        #expect(!window.isVisible)
        window.contentView = nil
    }
}
