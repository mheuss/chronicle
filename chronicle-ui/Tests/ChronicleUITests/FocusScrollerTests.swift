import AppKit
import Testing
@testable import ChronicleUI

/// The windows here are built and never shown: nothing orders them front or makes them key.
@Suite("Scroll to keyboard focus", .watchdog)
@MainActor
struct FocusScrollerTests {
    /// A view that takes focus whatever the host's keyboard navigation setting is.
    final class Target: NSView {
        override var acceptsFirstResponder: Bool { true }
    }

    final class Flipped: NSView {
        override var isFlipped: Bool { true }
        override var acceptsFirstResponder: Bool { true }
    }

    final class Counter {
        var value = 0
    }

    @MainActor
    struct Fixture {
        let window: NSWindow
        let content: NSView
        let scrollView: NSScrollView
        let document: Flipped
        let outside: Target
        let helper: FocusScrollerView
        let observed: Counter

        var visible: NSRect { scrollView.contentView.documentVisibleRect }
        var originY: CGFloat { scrollView.contentView.bounds.origin.y }

        func target(y: CGFloat) -> Target {
            let target = Target(frame: NSRect(x: 20, y: y, width: 100, height: 24))
            document.addSubview(target)
            return target
        }

        func withMargin(_ rect: NSRect) -> NSRect {
            rect.insetBy(dx: -FocusScrollerView.margin, dy: -FocusScrollerView.margin)
        }
    }

    func fixture() -> Fixture {
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 400, height: 300), styleMask: [.titled], backing: .buffered, defer: true)
        window.isReleasedWhenClosed = false
        let content = NSView(frame: NSRect(x: 0, y: 0, width: 400, height: 300))
        window.contentView = content
        let scrollView = NSScrollView(frame: NSRect(x: 0, y: 0, width: 400, height: 200))
        let document = Flipped(frame: NSRect(x: 0, y: 0, width: 400, height: 1_000))
        scrollView.documentView = document
        content.addSubview(scrollView)
        let outside = Target(frame: NSRect(x: 20, y: 250, width: 100, height: 24))
        content.addSubview(outside)
        let observed = Counter()
        let helper = FocusScrollerView(frame: .zero)
        helper.onFocusChange = { observed.value += 1 }
        content.addSubview(helper)
        return Fixture(
            window: window, content: content, scrollView: scrollView, document: document, outside: outside,
            helper: helper, observed: observed)
    }

    /// Runs everything already queued on the main queue, which is FIFO.
    func drain() async {
        await withCheckedContinuation { continuation in
            DispatchQueue.main.async { continuation.resume() }
        }
    }

    @Test func aTargetBelowTheFoldScrollsIntoView() async {
        let f = fixture()
        let target = f.target(y: 800)
        #expect(f.window.makeFirstResponder(target))
        await drain()
        #expect(f.observed.value == 1)
        #expect(f.visible.contains(f.withMargin(target.frame)))
        #expect(!f.window.isVisible)
    }

    @Test func aPartlyClippedTargetEndsFullyVisible() async {
        let f = fixture()
        let target = f.target(y: 190)
        #expect(!f.visible.contains(target.frame))
        #expect(f.window.makeFirstResponder(target))
        await drain()
        #expect(f.visible.contains(f.withMargin(target.frame)))
    }

    @Test func theLastTargetAtTheDocumentEdgeEndsFullyVisible() async {
        let f = fixture()
        let target = f.target(y: 976)
        #expect(f.window.makeFirstResponder(target))
        await drain()
        #expect(f.visible.contains(target.frame))
        #expect(f.originY == 800)
        // The margin can't pass the document's edge, so the content must pad its edges.
        #expect(!f.visible.contains(f.withMargin(target.frame)))
    }

    @Test func aTargetOutsideAScrollViewScrollsNothing() async {
        let f = fixture()
        f.scrollView.contentView.scroll(to: NSPoint(x: 0, y: 300))
        #expect(f.window.makeFirstResponder(f.outside))
        await drain()
        #expect(f.observed.value == 1)
        #expect(f.originY == 300)
    }

    @Test func theDocumentViewItselfScrollsNothing() async {
        let f = fixture()
        f.scrollView.contentView.scroll(to: NSPoint(x: 0, y: 300))
        #expect(f.window.makeFirstResponder(f.document))
        await drain()
        #expect(f.observed.value == 1)
        #expect(f.originY == 300)
    }

    @Test func theLatestFocusWinsOverAQueuedOne() async {
        let f = fixture()
        #expect(f.window.makeFirstResponder(f.target(y: 800)))
        #expect(f.window.makeFirstResponder(f.outside))
        await drain()
        #expect(f.observed.value == 2)
        #expect(f.originY == 0)
    }

    @Test func nothingIsObservedAfterTheHelperLeavesItsWindow() async {
        let f = fixture()
        f.helper.removeFromSuperview()
        let target = f.target(y: 800)
        #expect(f.window.makeFirstResponder(target))
        await drain()
        #expect(f.observed.value == 0)
        #expect(f.originY == 0)
    }

    @Test func aChangeQueuedBeforeTheHelperLeavesDoesNotScroll() async {
        let f = fixture()
        let target = f.target(y: 800)
        #expect(f.window.makeFirstResponder(target))
        f.helper.removeFromSuperview()
        f.content.addSubview(f.helper)
        await drain()
        #expect(f.observed.value == 1)
        #expect(f.originY == 0)
    }

    @Test func reattachingObservesEachChangeOnce() async {
        let f = fixture()
        f.helper.removeFromSuperview()
        f.content.addSubview(f.helper)
        f.helper.removeFromSuperview()
        f.content.addSubview(f.helper)
        let target = f.target(y: 800)
        #expect(f.window.makeFirstResponder(target))
        await drain()
        #expect(f.observed.value == 1)
    }

    @Test func aHelperMovedToASecondWindowObservesOnlyThatWindow() async {
        let first = fixture()
        let second = fixture()
        second.helper.removeFromSuperview()
        second.content.addSubview(first.helper)
        #expect(first.window.makeFirstResponder(first.target(y: 800)))
        await drain()
        #expect(first.observed.value == 0)
        #expect(first.originY == 0)
        let target = second.target(y: 800)
        #expect(second.window.makeFirstResponder(target))
        await drain()
        #expect(first.observed.value == 1)
        #expect(second.visible.contains(target.frame))
        #expect(!first.window.isVisible)
        #expect(!second.window.isVisible)
    }
}
