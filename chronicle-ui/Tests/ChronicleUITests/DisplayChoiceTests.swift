import Testing
@testable import ChronicleUI

@Suite("Look-back display choice", .watchdog)
struct DisplayChoiceTests {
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
}
