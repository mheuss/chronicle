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
        #expect(frame.minX == side.maxX - 480)
        #expect(frame.minY >= side.minY)
    }

    @Test func movesRightOnlyAsFarAsTheLeftEdge() {
        let current = NSRect(x: -200, y: 300, width: 480, height: 400)
        let frame = WindowSizing.frame(current: current, wanted: current.size, visible: visible)
        #expect(frame.minX == visible.minX)
    }

    @Test func aWideWindowTakesTheVisibleWidth() {
        let current = NSRect(x: 100, y: 300, width: 480, height: 400)
        let frame = WindowSizing.frame(current: current, wanted: NSSize(width: 2000, height: 400), visible: visible)
        #expect(frame.width == visible.width)
        #expect(frame.minX == visible.minX)
    }
}

/// Reports its content height the way the onboarding pages do.
private struct ReportingContent: View {
    let lines: Int
    let report: (CGFloat) -> Void
    var body: some View {
        ScrollView(.vertical) {
            VStack(alignment: .leading, spacing: 8) {
                ForEach(0..<lines, id: \.self) { Text("Line \($0)") }
            }
            .padding(24)
            .frame(width: 480, alignment: .leading)
            .onGeometryChange(for: CGFloat.self) { $0.size.height } action: { report($0) }
        }
        .frame(width: 480)
    }
}

@MainActor
private final class Reported { var height: CGFloat? }

/// The height `sizeNewWindow` is given for its last fit.
private enum LastReport {
    case real
    case fixed(CGFloat)
    case none
}

@Suite(.watchdog) @MainActor
struct NewWindowSizingTests {
    private let visible = NSRect(x: 0, y: 0, width: 1440, height: 800)

    /// Builds a window the way both presenters do, with a fit on every report.
    private func makeWindow(lines: Int, lastReport: LastReport = .real) -> (NSWindow, Reported) {
        let window = NSWindow(contentRect: .zero, styleMask: [.titled, .closable],
                              backing: .buffered, defer: false)
        let reported = Reported()
        let visible = visible
        let hosting = NSHostingView(rootView: ReportingContent(lines: lines) { [weak window] height in
            reported.height = height
            guard let window else { return }
            WindowSizing.fit(window, contentHeight: height, visible: visible)
        })
        window.contentView = hosting
        WindowSizing.sizeNewWindow(window, content: hosting, reportedHeight: {
            switch lastReport {
            case .real: reported.height
            case .fixed(let height): height
            case .none: nil
            }
        }, visible: visible)
        return (window, reported)
    }

    /// The height report comes during setContentSize, before the window has its
    /// size, and no other report follows. The new window must still stop at the cap.
    @Test func aNewTallWindowStopsAtTheCap() throws {
        let (window, reported) = makeWindow(lines: 60)
        #expect(try #require(reported.height) > visible.height)
        #expect(window.frame.height == visible.height - WindowSizing.screenMargin)
    }

    @Test func aNewShortWindowTakesTheReportedHeight() throws {
        let (window, reported) = makeWindow(lines: 5)
        let height = try #require(reported.height)
        #expect(abs(window.contentLayoutRect.height - height) < 1)
        let before = window.frame
        WindowSizing.fit(window, contentHeight: height, visible: visible)
        #expect(window.frame.size == before.size)
    }

    /// The last fit uses the reported height, not the hosting view's own size.
    @Test func theLastFitUsesTheReportedHeight() {
        let (window, _) = makeWindow(lines: 5, lastReport: .fixed(300))
        #expect(abs(window.contentLayoutRect.height - 300) < 1)
    }

    /// With no report, no last fit runs, so the window stays uncapped.
    @Test func noReportLeavesTheFirstSize() {
        let (window, _) = makeWindow(lines: 60, lastReport: .none)
        #expect(window.frame.height > visible.height - WindowSizing.screenMargin)
    }
}
