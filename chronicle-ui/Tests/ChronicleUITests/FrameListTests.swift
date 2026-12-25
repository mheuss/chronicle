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
        list.reset()
        await held.release()
        try await late.value
        #expect(list.frame(at: 500) == nil)
        try await list.load(fromMs: 0, toMs: 1_000, stepMs: 0)
        #expect(list.frame(at: 500) != nil)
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

    @Test func atThePresentLoadingAheadAsksOnlyOnce() async throws {
        clock.ms = 60_000
        source.frames = { FramePage(frames: [Self.frame(1, 30_000, 60_000)], completeToMs: $0.to, more: false) }
        let list = list()
        try await list.load(fromMs: 30_000, toMs: 60_000, stepMs: 0)
        for ms in stride(from: Int64(40_000), to: 60_000, by: 100) { try await list.loadAhead(of: ms) }
        #expect(source.frameAsks.count == 2)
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
