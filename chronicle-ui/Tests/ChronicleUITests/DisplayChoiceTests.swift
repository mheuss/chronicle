import Testing
@testable import ChronicleUI

@Suite("Look-back display choice", .watchdog)
struct DisplayChoiceTests {
    @Test func aDisplayStandingInForAnotherTakesItsPlace() {
        #expect(DisplayChoice.ordered(["Q", "P"], connected: ["R", "P"], standIns: ["R": "Q"]) == ["Q", "P"])
        #expect(DisplayChoice.ordered(["C", "B"], connected: [], standIns: ["A": "C"]) == ["C", "B"])
        #expect(DisplayChoice.ordered(["B", "C"], connected: []) == ["B", "C"])
    }

    @Test func anAudioResultPrefersTheLastViewedDisplayRecordedThen() {
        func pick(_ then: Set<String>, last: String? = "3") -> String? {
            DisplayChoice.forTime(recordedThen: then, lastViewed: last, main: "1", nearestPicture: "2")
        }
        #expect(pick(["1", "2", "3"]) == "3")
        #expect(pick(["1", "2"]) == "1")
        #expect(pick(["2"]) == "2")
        #expect(pick([]) == "3")
        #expect(pick([], last: nil) == "1")
    }

    @Test func lookBackUsesTheDisplayThePointerIsOn() {
        let newest: [String: Int64] = ["1": 10, "2": 30]
        #expect(DisplayChoice.forLatest(pointer: "1", main: "2", newestPicture: newest) == "1")
        #expect(DisplayChoice.forLatest(pointer: "9", main: "1", newestPicture: newest) == "1")
        #expect(DisplayChoice.forLatest(pointer: "9", main: "8", newestPicture: newest) == "2")
        #expect(DisplayChoice.forLatest(pointer: "9", main: "8", newestPicture: [:]) == nil)
    }

    @Test func connectedDisplaysKeepTheirOrder() {
        #expect(DisplayChoice.ordered(["10", "9", "4", "5"], connected: ["5", "4", "7"]) == ["5", "4", "9", "10"])
    }

    @Test func aDisconnectedDisplayGetsANumber() {
        let names = DisplayChoice.names(["10", "9", "4"], connected: ["4": "Studio Display", "7": "Other"])
        #expect(names == ["4": "Studio Display", "9": "Display 1", "10": "Display 2"])
    }

    @Test func connectedDisplaysAreSortedLeftToRight() {
        let displays = ConnectedDisplays([
            .init(id: "3", name: "Right", minX: 1_920), .init(id: "1", name: "Main", minX: 0),
            .init(id: "2", name: "Left", minX: -2_560),
        ])
        #expect(displays.order == ["2", "1", "3"])
        #expect(displays.names == ["1": "Main", "2": "Left", "3": "Right"])
    }
}
