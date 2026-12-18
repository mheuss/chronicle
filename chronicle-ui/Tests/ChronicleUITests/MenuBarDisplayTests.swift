import Testing
@testable import ChronicleUI

@Suite("Menu bar display", .watchdog)
struct MenuBarDisplayTests {
    @Test(arguments: CaptureAvailability.allCases)
    func displayComesFromAvailability(a: CaptureAvailability) {
        let d = MenuBarDisplay.from(a)
        #expect(d.symbol == a.menuBarSymbol)
        #expect(d.tint == a.tint)
        #expect(d.label == CaptureAvailabilityCopy.menuBarLabel(a))
    }

    @Test func everyStateHasItsOwnShapeAndSpokenLabel() {
        let all = CaptureAvailability.allCases
        #expect(Set(all.map(\.menuBarSymbol)).count == all.count)
        #expect(Set(all.map(\.badgeSymbol)).count == all.count)
        #expect(Set(all.map(CaptureAvailabilityCopy.menuBarLabel)).count == all.count)
    }

    @Test func losingDataHasTriangleSymbolAndLabel() {
        let d = MenuBarDisplay.from(.losingData)
        #expect(d.symbol == "exclamationmark.triangle.fill")
        #expect(d.tint == .yellow)
        #expect(d.label == "Chronicle capture active, but losing data")
    }

    @Test func recoveringAndHeldHaveTheirOwnSymbolsAndLabels() {
        let r = MenuBarDisplay.from(.recovering)
        #expect(r.symbol == "arrow.clockwise.circle")
        #expect(r.tint == .yellow)
        #expect(r.label == "Chronicle capture recovering")
        let h = MenuBarDisplay.from(.held)
        #expect(h.symbol == "stop.circle")
        #expect(h.tint == .red)
        #expect(h.label == "Chronicle capture stopped after repeated failures")
        #expect(CaptureAvailability.recovering.badgeSymbol == "arrow.clockwise.circle.fill")
        #expect(CaptureAvailability.held.badgeSymbol == "stop.circle.fill")
    }

    @Test func tintsMatchTheReadmeTable() {
        let expected: [CaptureAvailability: MenuBarDisplay.Tint] = [
            .backgroundOff: .orange, .paused: .orange,
            .starting: .yellow, .permissionUnverified: .yellow,
            .notRunning: .red, .needsScreenRecording: .red, .notCapturing: .red,
            .capturing: .green, .losingData: .yellow,
            .recovering: .yellow, .held: .red,
        ]
        for a in CaptureAvailability.allCases {
            #expect(a.tint == expected[a], "\(a)")
        }
    }
}
