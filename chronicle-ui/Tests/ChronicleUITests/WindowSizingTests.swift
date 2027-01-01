import AppKit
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
