import Foundation
import Testing
@testable import ChronicleUI

@Suite("Look-back strip input", .watchdog)
struct StripInputTests {
    @Test func aTwoFingerSwipePans() {
        #expect(StripGesture.scroll(dx: 12, dy: -3, isPrecise: true, command: false) == .pan(points: 12))
        #expect(StripGesture.scroll(dx: 2, dy: -30, isPrecise: true, command: false) == .pan(points: -30))
        #expect(StripGesture.scroll(dx: 0, dy: 0, isPrecise: true, command: false) == nil)
    }

    @Test func aWheelNotchPans() {
        #expect(StripGesture.scroll(dx: 0, dy: 1, isPrecise: false, command: false) == .pan(points: 40))
        #expect(StripGesture.scroll(dx: 0, dy: -2, isPrecise: false, command: false) == .pan(points: -80))
    }

    @Test func commandWithTheWheelZooms() throws {
        let up = StripGesture.scroll(dx: 0, dy: 1, isPrecise: false, command: true)
        let down = StripGesture.scroll(dx: 0, dy: -1, isPrecise: false, command: true)
        guard case .zoom(let into) = up, case .zoom(let out) = down else {
            Issue.record("no zoom")
            return
        }
        #expect(into > 1)
        #expect(abs(into * out - 1) < 0.000_1)
    }

    @Test func aPinchZooms() {
        #expect(StripGesture.pinch(0.1) == .zoom(factor: 1.1))
        #expect(StripGesture.pinch(-1) == nil)
    }

    @Test func aClickGoesToItsPoint() {
        var gesture = StripGesture()
        gesture.mouseDown(x: 100)
        #expect(gesture.mouseDragged(x: 102) == nil)
        #expect(gesture.mouseUp(x: 103) == .go(x: 103))
    }

    @Test func aDragPansAndDoesNotGo() {
        var gesture = StripGesture()
        gesture.mouseDown(x: 100)
        #expect(gesture.mouseDragged(x: 104) == .pan(points: 4))
        #expect(gesture.mouseDragged(x: 101) == .pan(points: -3))
        #expect(gesture.mouseUp(x: 100) == nil)
        #expect(gesture.mouseUp(x: 100) == nil)
    }
}

@Suite("Look-back strip drawing", .watchdog)
struct StripSegmentTests {
    /// 1,000 points wide, so one point is a thousandth of the span.
    func scale(_ span: Double) -> StripScale { StripScale(centerMs: 100_000_000, spanMs: span, width: 1_000) }

    func striped(_ scale: StripScale, breakMs: Int64) -> [ClosedRange<Double>] {
        let at = scale.centerMs
        let runs = [ClockRange(fromMs: scale.fromMs, toMs: at), ClockRange(fromMs: at + breakMs, toMs: scale.toMs)]
        let known = [ClockRange(fromMs: scale.fromMs, toMs: scale.toMs)]
        return LookbackStrip.segments(scale: scale, runs: runs, known: known).filter { !$0.isRecorded }.map(\.points)
    }

    @Test(arguments: [StripScale.shortest, StripScale.longest]) func aBreakOnePointWideIsDrawn(span: Double) {
        #expect(striped(scale(span), breakMs: Int64(span / 1_000)) == [500...501])
    }

    @Test(arguments: [StripScale.shortest, StripScale.longest]) func aBreakUnderOnePointIsNotDrawn(span: Double) {
        #expect(striped(scale(span), breakMs: Int64(span / 1_000) - 1).isEmpty)
    }

    @Test func theFutureIsNeitherRecordedNorABreak() {
        let scale = scale(1_000_000)
        let now = scale.centerMs
        let segments = LookbackStrip.segments(
            scale: scale, runs: [ClockRange(fromMs: scale.fromMs, toMs: now - 100_000)],
            known: [ClockRange(fromMs: scale.fromMs, toMs: now)])
        #expect(segments == [.init(points: 0...400, isRecorded: true), .init(points: 400...500, isRecorded: false)])
    }

    @Test func aShortRunIsStillSeen() {
        let scale = scale(StripScale.longest)
        let segments = LookbackStrip.segments(
            scale: scale, runs: [ClockRange(fromMs: scale.centerMs, toMs: scale.centerMs + 1_000)],
            known: [ClockRange(fromMs: scale.fromMs, toMs: scale.toMs)])
        #expect(segments.filter(\.isRecorded).map(\.points) == [500...501])
    }

    @Test func runsOutsideTheStripAreLeftOut() {
        let scale = scale(1_000_000)
        let runs = [ClockRange(fromMs: 0, toMs: 5), ClockRange(fromMs: 0, toMs: .max / 2)]
        #expect(LookbackStrip.segments(scale: scale, runs: runs, known: []) == [.init(points: 0...1_000, isRecorded: true)])
    }
}
