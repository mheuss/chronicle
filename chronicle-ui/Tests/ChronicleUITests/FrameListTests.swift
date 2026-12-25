import Foundation
import Testing
@testable import ChronicleUI

@Suite("Look-back frame list", .watchdog)
@MainActor
struct FrameListTests {
    let source = FakeLookbackSource()
    @MainActor final class Clock { var ms: Int64 = 10_000_000 }
    let clock = Clock()

    func list() -> FrameList {
        FrameList(source: source, displayId: "7", now: { [clock] in Date(timeIntervalSince1970: Double(clock.ms) / 1000) })
    }

    static func frame(_ id: Int64, _ from: Int64, _ to: Int64) -> ScreenFrame {
        ScreenFrame(path: "/s/\(id).heif", mediaOffsetMs: 0, shownFromMs: from, shownToMs: to, capturedAtMs: from,
                    screenshotId: id, appName: nil, windowTitle: nil)
    }

    /// One frame every `every` ms, whose id is its start.
    static func page(_ ask: FakeLookbackSource.FramesAsk, every: Int64) -> FramePage {
        let first = ask.from / every * every
        let frames = stride(from: first, to: ask.to, by: Int64.Stride(every)).map { frame($0, $0, $0 + every) }
        return FramePage(frames: frames, completeToMs: ask.to, more: false)
    }

    func ranges() -> [ClockRange] { source.frameAsks.map { ClockRange(fromMs: $0.from, toMs: $0.to) } }

    @Test func aFrameCoversItsStartAndNotItsEnd() async throws {
        source.frames = { _ in FramePage(frames: [Self.frame(1, 100, 200), Self.frame(2, 300, 400)], completeToMs: 1_000, more: false) }
        let list = list()
        try await list.load(fromMs: 0, toMs: 1_000, stepMs: 0)
        #expect(list.frame(at: 99) == nil)
        #expect(list.frame(at: 100)?.screenshotId == 1)
        #expect(list.frame(at: 199)?.screenshotId == 1)
        #expect(list.frame(at: 200) == nil)
        #expect(list.upcoming(after: 100, count: 2).map(\.screenshotId) == [2])
        #expect(list.upcoming(after: 0, count: 1).map(\.screenshotId) == [1])
    }

    @Test func theFrameNextToATimeIsKnownOnlyWhereNothingIsMissing() async throws {
        source.frames = { ask in
            FramePage(frames: Self.page(ask, every: 100).frames.filter { $0.shownFromMs != 300 }, completeToMs: ask.to, more: false)
        }
        let list = list()
        try await list.load(fromMs: 0, toMs: 1_000, stepMs: 0)
        try await list.load(fromMs: 2_000, toMs: 3_000, stepMs: 0)
        #expect(list.next(after: 200)?.shownFromMs == 400)
        #expect(list.previous(before: 400)?.shownFromMs == 200)
        #expect(list.next(after: 900) == nil)
        #expect(list.previous(before: 2_000) == nil)
        #expect(list.isLoaded(at: 350))
        #expect(!list.isLoaded(at: 1_500))
    }

    @Test func aCutPageIsAskedForAgain() async throws {
        source.frames = { ask in
            ask.from == 0
                ? FramePage(frames: [Self.frame(1, 0, 500)], completeToMs: 500, more: true)
                : FramePage(frames: [Self.frame(2, 500, 1_000)], completeToMs: 1_000, more: false)
        }
        let list = list()
        try await list.load(fromMs: 0, toMs: 1_000, stepMs: 0)
        #expect(ranges() == [ClockRange(fromMs: 0, toMs: 1_000), ClockRange(fromMs: 500, toMs: 1_000)])
        #expect(list.frame(at: 499)?.screenshotId == 1)
        #expect(list.frame(at: 500)?.screenshotId == 2)
    }

    @Test func aPageThatMakesNoProgressStops() async {
        source.frames = { FramePage(frames: [], completeToMs: $0.from, more: true) }
        let list = list()
        await #expect(throws: LookbackError.noProgress) { try await list.load(fromMs: 0, toMs: 1_000, stepMs: 0) }
        #expect(source.frameAsks.count == 1)
    }

    @Test func loadedTimeIsNotAskedForAgain() async throws {
        source.frames = { Self.page($0, every: 100) }
        let list = list()
        try await list.load(fromMs: 0, toMs: 1_000, stepMs: 0)
        try await list.load(fromMs: 200, toMs: 900, stepMs: 0)
        try await list.load(fromMs: 200, toMs: 900, stepMs: 50)
        try await list.load(fromMs: 500, toMs: 1_500, stepMs: 0)
        #expect(ranges() == [ClockRange(fromMs: 0, toMs: 1_000), ClockRange(fromMs: 1_000, toMs: 1_500)])
        try await list.load(fromMs: 2_000, toMs: 2_500, stepMs: 0)
        try await list.load(fromMs: 1_700, toMs: 2_300, stepMs: 0)
        #expect(ranges().last == ClockRange(fromMs: 1_700, toMs: 2_000))
    }

    @Test func atMost24HoursAreAskedFor() async throws {
        let day: Int64 = 86_400_000
        clock.ms = 3 * day
        let list = list()
        try await list.load(fromMs: 5, toMs: 2 * day, stepMs: 0)
        #expect(ranges() == [ClockRange(fromMs: 5, toMs: day + 5)])
    }

    /// Only a broken daemon sends this.
    @Test func aPageCompleteToBeforeItsStartKeepsFramesInOrder() async throws {
        source.frames = { ask in
            ask.from == 500
                ? FramePage(frames: [Self.frame(1, 500, 1_000)], completeToMs: 1_000, more: false)
                : FramePage(frames: [], completeToMs: 700, more: false)
        }
        let list = list()
        try await list.load(fromMs: 500, toMs: 1_000, stepMs: 0)
        try await list.load(fromMs: 1_000, toMs: 2_000, stepMs: 0)
        #expect(list.upcoming(after: 0, count: 9).map(\.shownFromMs) == [500])
    }

    @Test func exactFramesReplaceSteppedOnes() async throws {
        source.frames = { Self.page($0, every: $0.step == 0 ? 100 : 1_000) }
        let list = list()
        try await list.load(fromMs: 0, toMs: 4_000, stepMs: 1_000)
        try await list.load(fromMs: 1_000, toMs: 2_000, stepMs: 0)
        #expect(list.frame(at: 500)?.screenshotId == 0)
        #expect(list.frame(at: 1_500)?.screenshotId == 1_500)
        #expect(list.frame(at: 2_500)?.screenshotId == 2_000)
        try await list.load(fromMs: 0, toMs: 5_000, stepMs: 1_000)
        #expect(list.frame(at: 1_500)?.screenshotId == 1_500)
    }

    @Test func upcomingFramesAreExactWhereHeldAndSteppedElsewhere() async throws {
        source.frames = { Self.page($0, every: $0.step == 0 ? 500 : 1_000) }
        let list = list()
        try await list.load(fromMs: 1_000, toMs: 2_000, stepMs: 0)
        try await list.load(fromMs: 0, toMs: 5_000, stepMs: 1_000)
        #expect(list.upcoming(after: 500, count: 3).map(\.shownFromMs) == [1_000, 1_500, 2_000])
        try await list.load(fromMs: 3_250, toMs: 3_750, stepMs: 0)
        let frames = list.upcoming(after: 500, count: 6)
        #expect(frames.map(\.shownFromMs) == [1_000, 1_500, 2_000, 3_000, 3_500, 4_000])
        #expect(frames.map(\.shownToMs) == [1_500, 2_000, 3_000, 3_500, 4_000, 5_000])
    }

    @Test func anExactGapHidesASteppedFrame() async throws {
        source.frames = { ask in
            ask.step == 0 ? FramePage(frames: [], completeToMs: ask.to, more: false) : Self.page(ask, every: 1_000)
        }
        let list = list()
        try await list.load(fromMs: 0, toMs: 2_000, stepMs: 1_000)
        try await list.load(fromMs: 500, toMs: 600, stepMs: 0)
        #expect(list.frame(at: 499) != nil)
        #expect(list.frame(at: 550) == nil)
        #expect(list.frame(at: 600) != nil)
    }

    @Test func anotherStepIsAskedForAndTheOldFramesStayMeanwhile() async throws {
        source.frames = { Self.page($0, every: $0.step) }
        let list = list()
        try await list.load(fromMs: 0, toMs: 4_000, stepMs: 1_000)
        let held = HeldRead()
        source.heldFrames = [1: held]
        let finer = Task { try await list.load(fromMs: 1_000, toMs: 2_000, stepMs: 500) }
        #expect(await waitUntil { source.frameAsks.count == 2 })
        #expect(list.frame(at: 1_600)?.screenshotId == 1_000)
        await held.release()
        try await finer.value
        #expect(list.frame(at: 1_600)?.screenshotId == 1_500)
        #expect(list.frame(at: 2_600)?.screenshotId == 2_000)
        try await list.load(fromMs: 3_000, toMs: 4_000, stepMs: 500)
        #expect(list.frame(at: 3_600)?.screenshotId == 3_500)
    }

    // MARK: The live edge

    @Test func nothingAfterNowIsLoaded() async throws {
        source.frames = { Self.page($0, every: 1_000) }
        clock.ms = 60_000
        let list = list()
        try await list.load(fromMs: 0, toMs: 100_000, stepMs: 0)
        try await list.load(fromMs: 70_000, toMs: 100_000, stepMs: 0)
        #expect(ranges() == [ClockRange(fromMs: 0, toMs: 60_000)])
        clock.ms = 200_000
        try await list.load(fromMs: 0, toMs: 100_000, stepMs: 0)
        #expect(ranges().last == ClockRange(fromMs: 59_000, toMs: 100_000))
        #expect(list.frame(at: 99_500)?.screenshotId == 99_000)
    }

    @Test func aPageThatEndsAtThePresentIsNotAskedForAgainAtOnce() async throws {
        source.frames = { _ in FramePage(frames: [Self.frame(1, 0, 900)], completeToMs: 900, more: false) }
        let list = list()
        try await list.load(fromMs: 0, toMs: 1_000, stepMs: 0)
        #expect(source.frameAsks.count == 1)
    }

    /// The picture was taken before the first reply and stored after it.
    @Test func aPictureStoredLateIsFound() async throws {
        clock.ms = 60_000
        source.frames = { FramePage(frames: [Self.frame(1, 50_000, 60_000)], completeToMs: $0.to, more: false) }
        let list = list()
        try await list.load(fromMs: 40_000, toMs: 60_000, stepMs: 0)
        clock.ms = 200_000
        source.frames = { FramePage(frames: [Self.frame(1, 50_000, 58_000), Self.frame(2, 58_000, 70_000)], completeToMs: $0.to, more: false) }
        try await list.load(fromMs: 40_000, toMs: 70_000, stepMs: 0)
        #expect(ranges().last == ClockRange(fromMs: 50_000, toMs: 70_000))
        #expect(list.frame(at: 57_999)?.screenshotId == 1)
        #expect(list.frame(at: 58_000)?.screenshotId == 2)
    }

    @Test func theLastFrameGrowsWithTheRecording() async throws {
        clock.ms = 60_000
        source.frames = { FramePage(frames: [Self.frame(1, 50_000, 60_000)], completeToMs: $0.to, more: false) }
        let list = list()
        try await list.load(fromMs: 40_000, toMs: 60_000, stepMs: 0)
        clock.ms = 90_000
        source.frames = { FramePage(frames: [Self.frame(1, 50_000, 80_000), Self.frame(2, 80_000, 90_000)], completeToMs: $0.to, more: false) }
        try await list.refreshEdge()
        #expect(ranges().last == ClockRange(fromMs: 50_000, toMs: 90_000))
        #expect(list.frame(at: 79_999)?.screenshotId == 1)
        #expect(list.frame(at: 89_999)?.screenshotId == 2)
    }

    @Test func anEdgeRefreshThatFailsHalfwayGoesOnFromThere() async throws {
        clock.ms = 60_000
        source.frames = { Self.page($0, every: 1_000) }
        let list = list()
        try await list.load(fromMs: 50_000, toMs: 60_000, stepMs: 0)
        clock.ms = 200_000
        source.frames = { ask in
            if ask.from == 100_000 { throw IPCError.connectionClosed }
            let page = Self.page(ask, every: 1_000)
            return FramePage(frames: page.frames.filter { $0.shownToMs <= 100_000 }, completeToMs: 100_000, more: true)
        }
        await #expect(throws: IPCError.connectionClosed) { try await list.refreshEdge() }
        source.frames = { Self.page($0, every: 1_000) }
        try await list.refreshEdge()
        #expect(ranges().last == ClockRange(fromMs: 100_000, toMs: 200_000))
        #expect(list.frame(at: 199_500) != nil)
    }

    @Test func thereIsNoEdgeToRefreshInThePast() async throws {
        source.frames = { Self.page($0, every: 100) }
        let list = list()
        try await list.refreshEdge()
        try await list.load(fromMs: 0, toMs: 1_000, stepMs: 0)
        try await list.refreshEdge()
        #expect(source.frameAsks.count == 1)
    }

    // MARK: One request at a time

    @Test func aScrubSendsTwoRequestsAndNoMore() async throws {
        source.frames = { Self.page($0, every: 100) }
        let held = HeldRead()
        source.heldFrames = [0: held]
        let list = list()
        let first = Task { try await list.load(fromMs: 0, toMs: 100, stepMs: 0) }
        #expect(await waitUntil { source.frameAsks.count == 1 })
        var moves: [Task<Void, any Error>] = []
        for n in 1...30 {
            let started = StartSignal()
            moves.append(Task {
                started.started = true
                try await list.load(fromMs: Int64(n) * 1_000, toMs: Int64(n) * 1_000 + 100, stepMs: 0)
            })
            #expect(await waitUntil { started.started })
        }
        await held.release()
        try await first.value
        for move in moves { try await move.value }
        #expect(ranges() == [ClockRange(fromMs: 0, toMs: 100), ClockRange(fromMs: 30_000, toMs: 30_100)])
    }

    @Test func aRangeNoLongerWantedAsksForNoFurtherPage() async throws {
        source.frames = { ask in
            ask.from == 0 ? FramePage(frames: [Self.frame(1, 0, 500)], completeToMs: 500, more: true) : Self.page(ask, every: 100)
        }
        let held = HeldRead()
        source.heldFrames = [0: held]
        let list = list()
        let first = Task { try await list.load(fromMs: 0, toMs: 1_000, stepMs: 0) }
        #expect(await waitUntil { source.frameAsks.count == 1 })
        let started = StartSignal()
        let second = Task { started.started = true; try await list.load(fromMs: 5_000, toMs: 5_100, stepMs: 0) }
        #expect(await waitUntil { started.started })
        await held.release()
        try await first.value
        try await second.value
        #expect(ranges() == [ClockRange(fromMs: 0, toMs: 1_000), ClockRange(fromMs: 5_000, toMs: 5_100)])
        #expect(list.frame(at: 400)?.screenshotId == 1)
    }

    @Test func aFailedRequestLetsTheWaitingOneGo() async throws {
        source.frames = { ask in
            if ask.from == 0 { throw IPCError.connectionClosed }
            return Self.page(ask, every: 100)
        }
        let held = HeldRead()
        source.heldFrames = [0: held]
        let list = list()
        let first = Task { try await list.load(fromMs: 0, toMs: 100, stepMs: 0) }
        #expect(await waitUntil { source.frameAsks.count == 1 })
        let started = StartSignal()
        let second = Task { started.started = true; try await list.load(fromMs: 5_000, toMs: 5_100, stepMs: 0) }
        #expect(await waitUntil { started.started })
        await held.release()
        await #expect(throws: IPCError.connectionClosed) { try await first.value }
        try await second.value
        #expect(list.frame(at: 5_000) != nil)
    }

    @Test func anEdgeRefreshDoesNotReplaceAWaitingRange() async throws {
        clock.ms = 60_000
        source.frames = { Self.page($0, every: 1_000) }
        let list = list()
        try await list.load(fromMs: 50_000, toMs: 60_000, stepMs: 0)
        let held = HeldRead()
        source.heldFrames = [1: held]
        let first = Task { try await list.load(fromMs: 0, toMs: 1_000, stepMs: 0) }
        #expect(await waitUntil { source.frameAsks.count == 2 })
        let started = StartSignal()
        let wanted = Task { started.started = true; try await list.load(fromMs: 5_000, toMs: 6_000, stepMs: 0) }
        #expect(await waitUntil { started.started })
        try await list.refreshEdge()
        await held.release()
        try await first.value
        try await wanted.value
        #expect(list.frame(at: 5_500) != nil)
        #expect(source.frameAsks.count == 3)
    }

    @Test func aResetDropsALateReply() async throws {
        source.frames = { Self.page($0, every: 100) }
        let held = HeldRead()
        source.heldFrames = [0: held]
        let list = list()
        let late = Task { try await list.load(fromMs: 0, toMs: 1_000, stepMs: 0) }
        #expect(await waitUntil { source.frameAsks.count == 1 })
        let started = StartSignal()
        let waiting = Task { started.started = true; try await list.load(fromMs: 5_000, toMs: 6_000, stepMs: 0) }
        #expect(await waitUntil { started.started })
        list.reset()
        await held.release()
        try await late.value
        try await waiting.value
        #expect(source.frameAsks.count == 1)
        #expect(list.frame(at: 500) == nil)
        try await list.load(fromMs: 0, toMs: 1_000, stepMs: 0)
        #expect(list.frame(at: 500) != nil)
    }

    /// The reset comes after the waiting range got its turn and before it runs.
    @Test func aResetDropsARangeThatJustGotItsTurn() async throws {
        source.frames = { Self.page($0, every: 100) }
        let held = HeldRead()
        source.heldFrames = [0: held]
        let list = list()
        let first = Task {
            try await list.load(fromMs: 0, toMs: 1_000, stepMs: 0)
            list.reset()
        }
        #expect(await waitUntil { source.frameAsks.count == 1 })
        let started = StartSignal()
        let waiting = Task { started.started = true; try await list.load(fromMs: 5_000, toMs: 6_000, stepMs: 0) }
        #expect(await waitUntil { started.started })
        await held.release()
        try await first.value
        try await waiting.value
        #expect(source.frameAsks.count == 1)
        try await list.load(fromMs: 0, toMs: 1_000, stepMs: 0)
        #expect(list.frame(at: 500) != nil)
    }

    @Test func aCancelledRangeIsNotAskedForAndLetsTheNextOneGo() async throws {
        source.frames = { Self.page($0, every: 100) }
        let held = HeldRead()
        source.heldFrames = [0: held]
        let list = list()
        let first = Task { try await list.load(fromMs: 0, toMs: 1_000, stepMs: 0) }
        #expect(await waitUntil { source.frameAsks.count == 1 })
        let started = StartSignal()
        let waiting = Task { started.started = true; try await list.load(fromMs: 5_000, toMs: 6_000, stepMs: 0) }
        #expect(await waitUntil { started.started })
        waiting.cancel()
        await held.release()
        try await first.value
        try await waiting.value
        #expect(source.frameAsks.count == 1)
        try await list.load(fromMs: 7_000, toMs: 8_000, stepMs: 0)
        #expect(source.frameAsks.count == 2)
    }

    @Test func aWaitingEdgeRefreshDoesNotStopPaging() async throws {
        clock.ms = 60_000
        source.frames = { Self.page($0, every: 1_000) }
        let list = list()
        try await list.load(fromMs: 50_000, toMs: 60_000, stepMs: 0)
        source.frames = { ask in
            ask.from == 0 ? FramePage(frames: [Self.frame(1, 0, 500)], completeToMs: 500, more: true) : Self.page(ask, every: 500)
        }
        let held = HeldRead()
        source.heldFrames = [1: held]
        let first = Task { try await list.load(fromMs: 0, toMs: 1_000, stepMs: 0) }
        #expect(await waitUntil { source.frameAsks.count == 2 })
        let started = StartSignal()
        let edge = Task { started.started = true; try await list.refreshEdge() }
        #expect(await waitUntil { started.started })
        await held.release()
        try await first.value
        try await edge.value
        #expect(ranges().dropFirst(2).first == ClockRange(fromMs: 500, toMs: 1_000))
        #expect(source.frameAsks.count == 4)
    }

    @Test func aWaitingAskAheadDoesNotStopPaging() async throws {
        source.frames = { ask in
            ask.from == 0 ? FramePage(frames: [Self.frame(1, 0, 500)], completeToMs: 500, more: true) : Self.page(ask, every: 500)
        }
        let held = HeldRead()
        source.heldFrames = [0: held]
        let list = list()
        let first = Task { try await list.load(fromMs: 0, toMs: 1_000, stepMs: 0) }
        #expect(await waitUntil { source.frameAsks.count == 1 })
        let started = StartSignal()
        let ahead = Task { started.started = true; try await list.loadAhead(of: 2_000) }
        #expect(await waitUntil { started.started })
        await held.release()
        try await first.value
        try await ahead.value
        #expect(ranges().dropFirst() == [ClockRange(fromMs: 500, toMs: 1_000), ClockRange(fromMs: 2_000, toMs: 62_000)])
    }

    @Test func anAskAheadGoesBeforeTheRestOfALongEdgeRefresh() async throws {
        clock.ms = 60_000
        source.frames = { Self.page($0, every: 1_000) }
        let list = list()
        try await list.load(fromMs: 50_000, toMs: 60_000, stepMs: 0)
        clock.ms = 200_000
        source.frames = { ask in
            guard ask.from == 59_000 else { return Self.page(ask, every: 1_000) }
            let page = Self.page(ask, every: 1_000)
            return FramePage(frames: page.frames.filter { $0.shownToMs <= 100_000 }, completeToMs: 100_000, more: true)
        }
        let held = HeldRead()
        source.heldFrames = [1: held]
        let edge = Task { try await list.refreshEdge() }
        #expect(await waitUntil { source.frameAsks.count == 2 })
        let started = StartSignal()
        let ahead = Task { started.started = true; try await list.loadAhead(of: 45_000) }
        #expect(await waitUntil { started.started })
        await held.release()
        try await edge.value
        try await ahead.value
        #expect(ranges().dropFirst(2) == [ClockRange(fromMs: 45_000, toMs: 105_000)])
    }

    @Test func aWaitingEdgeRefreshGoesOnFromWhereTheFirstOneEnds() async throws {
        clock.ms = 60_000
        source.frames = { Self.page($0, every: 1_000) }
        let list = list()
        try await list.load(fromMs: 50_000, toMs: 60_000, stepMs: 0)
        clock.ms = 200_000
        source.frames = { ask in
            let frames = Array(Self.page(ask, every: 1_000).frames.prefix(40))
            let end = frames.last?.shownToMs ?? ask.to
            return FramePage(frames: frames, completeToMs: end, more: end < ask.to)
        }
        let held = HeldRead()
        source.heldFrames = [1: held]
        let first = Task { try await list.refreshEdge() }
        #expect(await waitUntil { source.frameAsks.count == 2 })
        let started = StartSignal()
        let second = Task { started.started = true; try await list.refreshEdge() }
        #expect(await waitUntil { started.started })
        await held.release()
        try await first.value
        try await second.value
        #expect(ranges().dropFirst().map(\.fromMs) == [59_000, 99_000, 139_000, 179_000, 199_000])
    }

    // MARK: Loading ahead

    @Test func playbackAsksForMoreAt20Seconds() async throws {
        source.frames = { Self.page($0, every: 2_000) }
        let list = list()
        try await list.load(fromMs: 0, toMs: 60_000, stepMs: 0)
        try await list.loadAhead(of: 39_999)
        #expect(source.frameAsks.count == 1)
        for ms in stride(from: Int64(40_000), to: 99_000, by: 1_000) { try await list.loadAhead(of: ms) }
        #expect(ranges().dropFirst() == [ClockRange(fromMs: 60_000, toMs: 120_000)])
        try await list.loadAhead(of: 100_000)
        #expect(ranges().last == ClockRange(fromMs: 120_000, toMs: 180_000))
    }

    @Test func atThePresentLoadingAheadAsksEvery5Seconds() async throws {
        clock.ms = 60_000
        source.frames = { FramePage(frames: [Self.frame(1, 30_000, 60_000)], completeToMs: $0.to, more: false) }
        let list = list()
        try await list.load(fromMs: 30_000, toMs: 60_000, stepMs: 0)
        for ms in stride(from: Int64(40_000), to: 60_000, by: 100) { try await list.loadAhead(of: ms) }
        #expect(source.frameAsks.count == 5)
    }

    @Test func playbackFindsNewPicturesAfterAFailedEdgeRefresh() async throws {
        clock.ms = 60_000
        source.frames = { Self.page($0, every: 1_000) }
        let list = list()
        try await list.load(fromMs: 0, toMs: 60_000, stepMs: 0)
        try await list.loadAhead(of: 45_000)
        clock.ms = 80_000
        source.frames = { _ in throw IPCError.connectionClosed }
        await #expect(throws: IPCError.connectionClosed) { try await list.refreshEdge() }
        source.frames = { Self.page($0, every: 1_000) }
        try await list.loadAhead(of: 50_000)
        #expect(list.frame(at: 79_500) != nil)
    }

    @Test func loadingAheadDoesNotReplaceAWaitingRange() async throws {
        source.frames = { Self.page($0, every: 1_000) }
        let held = HeldRead()
        source.heldFrames = [0: held]
        let list = list()
        let first = Task { try await list.load(fromMs: 0, toMs: 60_000, stepMs: 0) }
        #expect(await waitUntil { source.frameAsks.count == 1 })
        let started = StartSignal()
        let seek = Task { started.started = true; try await list.load(fromMs: 970_000, toMs: 1_030_000, stepMs: 0) }
        #expect(await waitUntil { started.started })
        let asked = StartSignal()
        let ahead = Task { asked.started = true; try await list.loadAhead(of: 1_000_000) }
        #expect(await waitUntil { asked.started })
        await held.release()
        try await first.value
        try await seek.value
        try await ahead.value
        #expect(list.frame(at: 980_000) != nil)
        try await list.loadAhead(of: 1_010_000)
        #expect(ranges().last == ClockRange(fromMs: 1_030_000, toMs: 1_090_000))
    }

    @Test func aReplacedAskAheadIsTriedAgain() async throws {
        source.frames = { Self.page($0, every: 1_000) }
        let list = list()
        try await list.load(fromMs: 0, toMs: 60_000, stepMs: 0)
        let held = HeldRead()
        source.heldFrames = [1: held]
        let first = Task { try await list.load(fromMs: 500_000, toMs: 501_000, stepMs: 0) }
        #expect(await waitUntil { source.frameAsks.count == 2 })
        let started = StartSignal()
        let ahead = Task { started.started = true; try await list.loadAhead(of: 40_000) }
        #expect(await waitUntil { started.started })
        let moved = StartSignal()
        let move = Task { moved.started = true; try await list.load(fromMs: 600_000, toMs: 601_000, stepMs: 0) }
        #expect(await waitUntil { moved.started })
        await held.release()
        try await first.value
        try await ahead.value
        try await move.value
        #expect(source.frameAsks.count == 3)
        try await list.loadAhead(of: 45_000)
        #expect(ranges().last == ClockRange(fromMs: 60_000, toMs: 120_000))
    }

    @Test func aResetLetsThePlayerAskAheadAtOnce() async throws {
        source.frames = { Self.page($0, every: 1_000) }
        let list = list()
        try await list.loadAhead(of: 40_000)
        list.reset()
        try await list.loadAhead(of: 40_000)
        #expect(list.frame(at: 41_000) != nil)
    }

    @Test func aFailedAskAheadWaitsBeforeTheNext() async throws {
        source.frames = { Self.page($0, every: 2_000) }
        let list = list()
        try await list.load(fromMs: 0, toMs: 60_000, stepMs: 0)
        source.frames = { _ in throw IPCError.connectionClosed }
        await #expect(throws: IPCError.connectionClosed) { try await list.loadAhead(of: 40_000) }
        try await list.loadAhead(of: 44_999)
        #expect(source.frameAsks.count == 2)
        source.frames = { Self.page($0, every: 2_000) }
        try await list.loadAhead(of: 45_000)
        #expect(list.frame(at: 70_000) != nil)
    }
}

/// Loads at random from a made-up recording whose pictures can be stored late.
@Suite("Look-back frame list at random", .watchdog)
@MainActor
struct FrameListRandomTests {
    struct Seeded: RandomNumberGenerator {
        var state: UInt64
        mutating func next() -> UInt64 {
            state &+= 0x9E37_79B9_7F4A_7C15
            var z = state
            z = (z ^ (z >> 30)) &* 0xBF58_476D_1CE4_E5B9
            z = (z ^ (z >> 27)) &* 0x94D0_49BB_1331_11EB
            return z ^ (z >> 31)
        }
    }

    @MainActor struct Recording {
        var stretches: [ClockRange] = []
        var pictures: [(at: Int64, storedAt: Int64)] = []
        var pageLimit: Int

        init(using random: inout Seeded) {
            pageLimit = .random(in: 3...40, using: &random)
            var at: Int64 = 100_000
            while at < 1_200_000 {
                let end = at + .random(in: 1_000...200_000, using: &random)
                stretches.append(ClockRange(fromMs: at, toMs: end))
                var picture = at + .random(in: 0...12_000, using: &random)
                var stored: Int64 = 0
                while picture < end {
                    stored = max(stored, picture + .random(in: 0...3_000, using: &random))
                    pictures.append((picture, stored))
                    picture += .random(in: 500...30_000, using: &random)
                }
                at = end + .random(in: 1_000...60_000, using: &random)
            }
        }

        /// What the daemon knows at `now`.
        func frames(now: Int64) -> [ScreenFrame] {
            stretches.filter { $0.fromMs < now }.flatMap { stretch in
                let end = min(stretch.toMs, now)
                let inside = pictures.filter { stretch.fromMs <= $0.at && $0.at < end && $0.storedAt <= now }
                return inside.indices.map { i in
                    let from = i == 0 ? max(stretch.fromMs, inside[i].at - 10_000) : inside[i].at
                    return FrameListTests.frame(inside[i].at, from, i + 1 < inside.count ? inside[i + 1].at : end)
                }
            }
        }

        func page(_ ask: FakeLookbackSource.FramesAsk, now: Int64) -> FramePage {
            let all = frames(now: now)
            var out: [ScreenFrame] = []
            if ask.step == 0 {
                out = all.filter { $0.shownFromMs < ask.to && ask.from < $0.shownToMs }
            } else {
                for stretch in stretches where stretch.fromMs < min(ask.to, now) && ask.from < stretch.toMs {
                    let end = min(stretch.toMs, now)
                    var cell = max(stretch.fromMs, ask.from) / ask.step * ask.step
                    while cell < min(end, ask.to) {
                        let from = max(cell, stretch.fromMs), to = min(cell + ask.step, end)
                        if let frame = all.first(where: { $0.shownFromMs < to && from < $0.shownToMs }) {
                            out.append(FrameListTests.frame(frame.screenshotId, from, to))
                        }
                        cell += ask.step
                    }
                }
            }
            guard out.count > pageLimit else { return FramePage(frames: out, completeToMs: min(ask.to, now), more: false) }
            out = Array(out.prefix(pageLimit))
            return FramePage(frames: out, completeToMs: out[pageLimit - 1].shownToMs, more: true)
        }
    }

    @Test(arguments: 0..<12) func framesNeverOverlapAndExactOnesAreRight(seed: UInt64) async {
        var random = Seeded(state: seed)
        let recording = Recording(using: &random)
        let source = FakeLookbackSource()
        let clock = FrameListTests.Clock()
        clock.ms = 300_000
        let list = FrameList(source: source, displayId: "7", now: { Date(timeIntervalSince1970: Double(clock.ms) / 1000) })
        for _ in 0..<100 {
            clock.ms += .random(in: 0...15_000, using: &random)
            let now = clock.ms
            let fails = Int.random(in: 0..<10, using: &random) == 0
            source.frames = { ask in
                if fails { throw IPCError.connectionClosed }
                return recording.page(ask, now: now)
            }
            let from = Int64.random(in: 0...now, using: &random)
            let to = from + .random(in: 1...200_000, using: &random)
            var isExact = false
            switch Int.random(in: 0..<20, using: &random) {
            case 0..<8: isExact = (try? await list.load(fromMs: from, toMs: to, stepMs: 0)) != nil
            case 8..<14: try? await list.load(fromMs: from, toMs: to, stepMs: [5_000, 7_000, 20_000].randomElement(using: &random)!)
            case 14..<16: try? await list.refreshEdge()
            case 16..<19: try? await list.loadAhead(of: from)
            default: list.reset()
            }
            let held = list.upcoming(after: -1, count: .max)
            for frame in held where frame.shownFromMs >= frame.shownToMs { Issue.record("an empty frame") }
            for (a, b) in zip(held, held.dropFirst()) where a.shownToMs > b.shownFromMs { Issue.record("frames overlap") }
            guard isExact else { continue }
            let truth = recording.frames(now: now)
            for _ in 0..<20 where from < min(to, now) {
                let ms = Int64.random(in: from..<min(to, now), using: &random)
                #expect(list.frame(at: ms)?.screenshotId == truth.first { $0.shownFromMs <= ms && ms < $0.shownToMs }?.screenshotId)
            }
        }
    }
}
