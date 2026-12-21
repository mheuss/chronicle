import Testing
@testable import ChronicleUI

@Suite("Player bar scrubber", .watchdog)
struct PlayerBarTests {
    @Test func withNoDragTheScrubberShowsThePlayHead() {
        let scrub = ScrubState()
        #expect(scrub.shown(playHead: 5) == 5)
    }

    @Test func aMoveWithNoDragSeeksAtOnce() {
        var scrub = ScrubState()
        #expect(scrub.moved(to: 12) == 12)
        #expect(scrub.shown(playHead: 3) == 3)
    }

    @Test func aDragHoldsItsValueAndIgnoresProgress() {
        var scrub = ScrubState()
        #expect(scrub.editingChanged(true) == nil)
        #expect(scrub.moved(to: 20) == nil)
        #expect(scrub.shown(playHead: 7) == 20)
        #expect(scrub.shown(playHead: 7.25) == 20)
    }

    @Test func releasingADragSeeksToWhereItEnded() {
        var scrub = ScrubState()
        _ = scrub.editingChanged(true)
        _ = scrub.moved(to: 20)
        _ = scrub.moved(to: 22)
        #expect(scrub.editingChanged(false) == 22)
        #expect(scrub.shown(playHead: 7) == 7)
        #expect(scrub.moved(to: 30) == 30)
    }

    @Test func releasingWithNoMoveSeeksNowhere() {
        var scrub = ScrubState()
        _ = scrub.editingChanged(true)
        #expect(scrub.editingChanged(false) == nil)
    }

    @Test func aDragOutlivesAChangeThatLeavesSeekingOn() {
        var scrub = ScrubState()
        _ = scrub.editingChanged(true)
        _ = scrub.moved(to: 20)
        scrub.seekingChanged(true)
        #expect(scrub.moved(to: 22) == nil)
        #expect(scrub.editingChanged(false) == 22)
    }

    @Test func theRestOfACutOffDragSeeksNowhere() {
        var scrub = ScrubState()
        _ = scrub.editingChanged(true)
        _ = scrub.moved(to: 20)
        scrub.seekingChanged(false)
        #expect(scrub.shown(playHead: 7) == 7)
        scrub.seekingChanged(true)
        #expect(scrub.moved(to: 30) == nil)
        #expect(scrub.shown(playHead: 7) == 7)
        #expect(scrub.editingChanged(false) == nil)
        #expect(scrub.moved(to: 31) == 31)
    }

    @Test func theDragAfterACutOffOneSeeksOnRelease() {
        var scrub = ScrubState()
        _ = scrub.editingChanged(true)
        scrub.seekingChanged(false)
        _ = scrub.editingChanged(true)
        #expect(scrub.moved(to: 20) == nil)
        #expect(scrub.editingChanged(false) == 20)
    }

    @Test func aMoveSeeksAfterSeekingTurnsOffWithNoDrag() {
        var scrub = ScrubState()
        scrub.seekingChanged(false)
        scrub.seekingChanged(true)
        #expect(scrub.moved(to: 12) == 12)
    }
}
