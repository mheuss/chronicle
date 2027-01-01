import AppKit
import SwiftUI
import Testing
@testable import ChronicleUI

@Suite(.watchdog)
struct WindowSizingTests {
    private let visible = NSRect(x: 0, y: 0, width: 1440, height: 900)

    @Test func keepsTheTopLeftCorner() {
        let current = NSRect(x: 100, y: 300, width: 480, height: 400)
        let frame = WindowSizing.frame(current: current, wanted: NSSize(width: 480, height: 500), visible: visible)
        #expect(frame.minX == 100)
        #expect(frame.maxY == 700)
        #expect(frame.height == 500)
    }

    @Test func capsTheHeightAtTheVisibleFrameLessTheMargin() {
        let current = NSRect(x: 100, y: 100, width: 480, height: 400)
        let frame = WindowSizing.frame(current: current, wanted: NSSize(width: 480, height: 2000), visible: visible)
        #expect(frame.height == 900 - WindowSizing.screenMargin)
    }

    @Test func movesUpWhenTheBottomWouldLeaveTheScreen() {
        let current = NSRect(x: 100, y: 50, width: 480, height: 300)
        let frame = WindowSizing.frame(current: current, wanted: NSSize(width: 480, height: 600), visible: visible)
        #expect(frame.minY == 0)
        #expect(frame.height == 600)
    }

    @Test func movesDownWhenTheTopIsAboveTheScreen() {
        let current = NSRect(x: 100, y: 700, width: 480, height: 400)
        let frame = WindowSizing.frame(current: current, wanted: NSSize(width: 480, height: 400), visible: visible)
        #expect(frame.maxY == 900)
    }

    @Test func aChangeUnderOnePointIsIgnored() {
        let current = NSRect(x: 100, y: 300, width: 480, height: 400)
        #expect(!WindowSizing.moves(current, to: NSRect(x: 100, y: 300.5, width: 480, height: 399.5)))
        #expect(WindowSizing.moves(current, to: NSRect(x: 100, y: 299, width: 480, height: 401)))
        // Each number moves under 1 point, but the right edge moves 1.2.
        #expect(WindowSizing.moves(current, to: NSRect(x: 100.6, y: 300, width: 480.6, height: 400)))
    }

    @Test func staysInsideAScreenThatIsNotAtTheOrigin() {
        let side = NSRect(x: 1440, y: 200, width: 1024, height: 700)
        let current = NSRect(x: 2300, y: 300, width: 480, height: 300)
        let frame = WindowSizing.frame(current: current, wanted: NSSize(width: 480, height: 300), visible: side)
        #expect(frame.maxX <= side.maxX)
        #expect(frame.minY >= side.minY)
    }
}

/// A tall view that reports its content height the way the onboarding pages do.
private struct TallContent: View {
    let report: (CGFloat) -> Void
    var body: some View {
        ScrollView(.vertical) {
            VStack(alignment: .leading, spacing: 8) {
                ForEach(0..<60, id: \.self) { Text("Line \($0)") }
            }
            .padding(24)
            .frame(width: 480, alignment: .leading)
            .onGeometryChange(for: CGFloat.self) { $0.size.height } action: { report($0) }
        }
        .frame(width: 480)
    }
}

@Suite(.watchdog) @MainActor
struct NewWindowSizingTests {
    private let visible = NSRect(x: 0, y: 0, width: 1440, height: 800)

    /// The height report comes during setContentSize, before the window has its
    /// size, and no other report follows. The new window must still stop at the cap.
    @Test func aNewTallWindowStopsAtTheCap() {
        let window = NSWindow(contentRect: .zero, styleMask: [.titled, .closable],
                              backing: .buffered, defer: false)
        let visible = visible
        let hosting = NSHostingView(rootView: TallContent { [weak window] height in
            guard let window else { return }
            WindowSizing.fit(window, contentHeight: height, visible: visible)
        })
        window.contentView = hosting
        WindowSizing.sizeNewWindow(window, content: hosting, visible: visible)
        #expect(window.frame.height == visible.height - WindowSizing.screenMargin)
        #expect(window.frame.minY >= visible.minY)
    }
}
