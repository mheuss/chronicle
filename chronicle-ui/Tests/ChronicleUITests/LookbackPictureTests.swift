import AppKit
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
        view.scroll(dx: 0, dy: 0)
        let visible = view.contentView.bounds.size
        #expect(origin == NSPoint(x: (200 - visible.width) / 2, y: (100 - visible.height) / 2))
    }

    @Test func voiceOverHearsTheLabelAndTheScrollActions() {
        let picture = view.documentView
        #expect(picture?.accessibilityLabel() == "Screenshot from Notes")
        #expect(picture?.accessibilityCustomActions()?.map(\.name) == ["Scroll up", "Scroll down", "Scroll left", "Scroll right"])
    }
}

@Suite("Look-back keys", .watchdog)
struct LookbackKeyTests {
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

@Suite("Look-back strip control", .watchdog)
@MainActor
struct StripControlTests {
    let w = LookbackWorld()

    func control() -> StripControl {
        let control = StripControl(model: w.model)
        control.width = 1_000
        return control
    }

    @Test func aZoomChangesTheScrubStep() async {
        await w.openScreen()
        let control = control()
        #expect(w.model.stripSpanMs == 3_600_000)
        control.zoom(by: 12)
        #expect(w.model.stripSpanMs == 300_000)
        control.handle(.pan(points: -10))
        await w.settle()
        #expect(w.source.frameAsks.last?.step == 500)
    }

    @Test func aPanMovesTimeAndEndsWithExactPictures() async {
        await w.openScreen()
        let control = control()
        control.handle(.pan(points: 100))
        #expect(w.at == -360_000)
        await w.settle()
        #expect(w.source.frameAsks.last?.step == 6_000)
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
    @Test func aClickOverThePictureDoesNotMoveTime() throws {
        let view = StripEventView()
        var inputs: [StripInput] = []
        view.handle = { inputs.append($0) }
        func click() throws {
            for type in [NSEvent.EventType.leftMouseDown, .leftMouseUp] {
                let event = try #require(NSEvent.mouseEvent(
                    with: type, location: NSPoint(x: 40, y: 5), modifierFlags: [], timestamp: 0, windowNumber: 0,
                    context: nil, eventNumber: 0, clickCount: 1, pressure: 1))
                if type == .leftMouseDown { view.mouseDown(with: event) } else { view.mouseUp(with: event) }
            }
        }
        view.takesClicks = false
        try click()
        #expect(inputs == [])
        view.takesClicks = true
        try click()
        #expect(inputs == [.go(x: 40)])
    }
}
