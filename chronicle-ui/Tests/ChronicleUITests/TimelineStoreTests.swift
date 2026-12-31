import Foundation
import Testing
@testable import ChronicleUI

/// Answers look-back requests from closures that see what was asked. A test can
/// hold any of them by its number.
@MainActor
final class FakeLookbackSource: LookbackSource {
    struct TimelineAsk: Equatable { let from: Int64; let to: Int64; var opening = false }
    struct FramesAsk: Equatable { let display: String; let from: Int64; let to: Int64; let step: Int64 }

    var timelineAsks: [TimelineAsk] = []
    var frameAsks: [FramesAsk] = []
    var timeline: (TimelineAsk) throws -> ScreenTimeline = { .recorded(to: $0.to) }
    var frames: (FramesAsk) throws -> FramePage = { FramePage(frames: [], completeToMs: $0.to, more: false) }
    /// Holds the nth request of its kind, counted from 0.
    var heldTimelines: [Int: HeldRead] = [:]
    var heldFrames: [Int: HeldRead] = [:]
    var heldPlaybacks: [Int: HeldRead] = [:]
    /// The start of each sound request, in order.
    var playbackAsks: [Int64] = []
    var playback: (Int64) throws -> PlaybackRangeReply = { _ in PlaybackRangeReply(range: nil, run: nil, stop: nil) }

    func getScreenTimeline(fromMs: Int64, toMs: Int64, opening: Bool) async throws -> ScreenTimeline {
        let ask = TimelineAsk(from: fromMs, to: toMs, opening: opening)
        timelineAsks.append(ask)
        let reply = Result { try timeline(ask) }
        await heldTimelines[timelineAsks.count - 1]?.wait()
        return try reply.get()
    }

    func getFrames(displayId: String, fromMs: Int64, toMs: Int64, stepMs: Int64) async throws -> FramePage {
        let ask = FramesAsk(display: displayId, from: fromMs, to: toMs, step: stepMs)
        frameAsks.append(ask)
        let reply = Result { try frames(ask) }
        await heldFrames[frameAsks.count - 1]?.wait()
        return try reply.get()
    }

    func preparePlaybackRange(fromMs: Int64) async throws -> PlaybackRangeReply {
        playbackAsks.append(fromMs)
        let reply = Result { try playback(fromMs) }
        await heldPlaybacks[playbackAsks.count - 1]?.wait()
        return try reply.get()
    }
}

extension ScreenTimeline {
    static func recorded(
        to completeToMs: Int64, more: Bool = false, _ runs: [Range<Int64>] = [], breaks: [Break] = [],
        previous: Int64? = nil, next: Int64? = nil
    ) -> ScreenTimeline {
        let ranges = runs.map { ClockRange(fromMs: $0.lowerBound, toMs: $0.upperBound) }
        return ScreenTimeline(
            completeToMs: completeToMs, more: more,
            displays: [.init(displayId: "7", recorded: ranges, breaks: breaks, newestPictureMs: nil)],
            runs: ranges, previousRunEndMs: previous, nextRunStartMs: next, oldestMs: nil, newestMs: nil)
    }
}

@Suite("Look-back timeline store", .watchdog)
@MainActor
struct TimelineStoreTests {
    static let day: Int64 = 86_400_000
    /// The start of block 20,000.
    static let base = 20_000 * day
    let source = FakeLookbackSource()

    func store(nowMs: Int64 = TimelineStoreTests.base + 100 * TimelineStoreTests.day) -> TimelineStore {
        TimelineStore(source: source, now: { Date(timeIntervalSince1970: Double(nowMs) / 1000) })
    }

    @Test func aBlockIsAskedForOnce() async throws {
        let store = store()
        async let first: Void = store.load(around: Self.base + 5, opening: false)
        async let second: Void = store.load(around: Self.base + 6, opening: false)
        _ = try await (first, second)
        try await store.load(around: Self.base + Self.day - 1, opening: false)
        #expect(source.timelineAsks == [.init(from: Self.base, to: Self.base + Self.day)])
    }

    @Test func anOpeningIsAskedForThoughTheBlockIsHeld() async throws {
        let store = store()
        try await store.load(around: Self.base, opening: false)
        try await store.load(around: Self.base, opening: true)
        #expect(source.timelineAsks.map(\.opening) == [false, true])
    }

    @Test func theFiveNearestBlocksAreKept() async throws {
        let store = store()
        for n in 0..<6 { try await store.load(around: Self.base + Int64(n) * Self.day, opening: false) }
        #expect(source.timelineAsks.count == 6)
        for n in 1..<6 { try await store.load(around: Self.base + Int64(n) * Self.day, opening: false) }
        #expect(source.timelineAsks.count == 6)
        try await store.load(around: Self.base, opening: false)
        #expect(source.timelineAsks.count == 7)
    }

    @Test func theEarlierOfTwoEquallyFarBlocksIsDropped() async throws {
        let store = store()
        func load(_ n: Int64) async throws { try await store.load(around: Self.base + n * Self.day, opening: false) }
        for n: Int64 in [-3, -1, 1, 2, 3, 0] { try await load(n) }
        try await load(3)
        #expect(source.timelineAsks.count == 6)
        try await load(-3)
        #expect(source.timelineAsks.count == 7)
    }

    /// The live block is too far to ask for, but the daemon still needs a request.
    @Test func farFromThePresentARefreshAsksForTheBlockInView() async throws {
        let store = store(nowMs: Self.base + 50 * Self.day + 5)
        for n in 0..<5 { try await store.load(around: Self.base + Int64(n) * Self.day, opening: false) }
        await store.refreshLive()
        #expect(source.timelineAsks.count == 6)
        #expect(source.timelineAsks.last?.from == Self.base + 4 * Self.day)
    }

    @Test func aCutReplyIsAskedForAgain() async throws {
        let cut = Self.base + 1_000
        source.timeline = { ask in
            ask.from == Self.base
                ? .recorded(to: cut, more: true, [Self.base + 100..<cut], previous: 5)
                : .recorded(to: ask.to, [cut..<cut + 500], next: ask.to + 9)
        }
        let store = store()
        try await store.load(around: Self.base, opening: true)
        #expect(source.timelineAsks == [
            .init(from: Self.base, to: Self.base + Self.day, opening: true),
            .init(from: cut, to: Self.base + Self.day),
        ])
        #expect(store.run(at: cut) == ClockRange(fromMs: Self.base + 100, toMs: cut + 500))
        #expect(store.isRecorded(displayId: "7", at: cut))
        #expect(store.nextRunStart(after: cut) == Self.base + Self.day + 9)
        #expect(store.nearestRecorded(to: Self.base) == Self.base + 100)
    }

    @Test func aCutReplyJoinsEachDisplaysBreaks() async throws {
        let cut = Self.base + 1_000
        func part(_ from: Int64, _ to: Int64) -> ScreenTimeline.BreakPart { .init(fromMs: from, toMs: to, reason: "paused") }
        source.timeline = { ask in
            if ask.from == Self.base {
                return .recorded(to: cut, more: true, breaks: [.init(startMs: cut - 10, endMs: cut + 10, reasons: [part(cut - 10, cut)])])
            }
            let later = ScreenTimeline.recorded(
                to: ask.to, breaks: [.init(startMs: cut - 10, endMs: cut + 10, reasons: [part(cut, cut + 10)])])
            let other = ScreenTimeline.Display(
                displayId: "8", recorded: [ClockRange(fromMs: cut, toMs: cut + 5)], breaks: [], newestPictureMs: nil)
            return ScreenTimeline(
                completeToMs: later.completeToMs, more: false, displays: later.displays + [other], runs: later.runs,
                previousRunEndMs: nil, nextRunStartMs: nil, oldestMs: nil, newestMs: nil)
        }
        let store = store()
        try await store.load(around: Self.base, opening: false)
        #expect(store.gap(displayId: "7", at: cut)?.reasons == [part(cut - 10, cut), part(cut, cut + 10)])
        #expect(store.isRecorded(displayId: "8", at: cut))
    }

    @Test func aCutReplyThatMakesNoProgressThrows() async {
        source.timeline = { .recorded(to: $0.from, more: true) }
        let store = store()
        await #expect(throws: LookbackError.noProgress) { try await store.load(around: Self.base, opening: false) }
        #expect(source.timelineAsks.count == 1)
    }

    @Test func runsThatTouchAtABlockEdgeAreOne() async throws {
        let edge = Self.base + Self.day
        source.timeline = { $0.from == Self.base ? .recorded(to: edge, [edge - 50..<edge]) : .recorded(to: $0.to, [edge..<edge + 70, edge + 90..<edge + 95]) }
        let store = store()
        try await store.load(around: Self.base, opening: false)
        try await store.load(around: edge, opening: false)
        let run = ClockRange(fromMs: edge - 50, toMs: edge + 70)
        #expect(store.run(at: edge - 1) == run)
        #expect(store.run(at: edge) == run)
        #expect(store.run(at: edge + 70) == nil)
        #expect(store.nextRunStart(after: edge - 1) == edge + 90)
    }

    @Test func aBreakAcrossABlockEdgeKeepsItsTrueEnds() async throws {
        let edge = Self.base + Self.day
        func part(_ from: Int64, _ to: Int64, _ reason: String) -> ScreenTimeline.BreakPart { .init(fromMs: from, toMs: to, reason: reason) }
        source.timeline = { ask in
            ask.from == Self.base
                ? .recorded(to: edge, breaks: [.init(startMs: edge - 40, endMs: nil, reasons: [part(edge - 40, edge, "paused")])])
                : .recorded(to: ask.to, breaks: [.init(startMs: edge - 40, endMs: edge + 30, reasons: [part(edge, edge + 30, "quit")])])
        }
        let store = store()
        try await store.load(around: Self.base, opening: false)
        try await store.load(around: edge, opening: false)
        let whole = ScreenTimeline.Break(
            startMs: edge - 40, endMs: edge + 30, reasons: [part(edge - 40, edge, "paused"), part(edge, edge + 30, "quit")])
        #expect(store.gap(displayId: "7", at: edge - 1) == whole)
        #expect(store.gap(displayId: "7", at: edge) == whole)
        #expect(store.gap(displayId: "7", at: edge + 30) == nil)
        #expect(store.gap(displayId: "8", at: edge) == nil)
    }

    @Test func theStripGetsRunsAndKnownTimeAcrossBlocks() async throws {
        let edge = Self.base + Self.day
        let store = store(nowMs: edge + 500)
        source.timeline = {
            $0.from == Self.base ? .recorded(to: edge, [edge - 50..<edge]) : .recorded(to: edge + 500, [edge..<edge + 70])
        }
        try await store.load(around: Self.base, opening: false)
        try await store.load(around: edge, opening: false)
        #expect(store.runs(fromMs: edge - 20, toMs: edge + 900) == [ClockRange(fromMs: edge - 50, toMs: edge + 70)])
        #expect(store.known(fromMs: edge - 20, toMs: edge + 900) == [ClockRange(fromMs: Self.base, toMs: edge + 500)])
        #expect(store.known(fromMs: edge + 5 * Self.day, toMs: edge + 6 * Self.day).isEmpty)
    }

    @Test func theLiveBlockIsAskedForAgain() async throws {
        let live = Self.base + Self.day
        let store = store(nowMs: live + 500)
        try await store.load(around: Self.base, opening: false)
        source.timeline = { _ in .recorded(to: live + 500, [live..<live + 500]) }
        try await store.load(around: live, opening: false)
        source.timeline = { _ in .recorded(to: live + 900, [live..<live + 900]) }
        await store.refreshLive()
        #expect(source.timelineAsks.map(\.from) == [Self.base, live, live])
        #expect(store.run(at: live) == ClockRange(fromMs: live, toMs: live + 900))
    }

    /// The day changed since the last reply, so its block is not whole yet.
    @Test func aRefreshAfterMidnightFinishesTheOldBlock() async throws {
        let edge = Self.base + Self.day
        source.timeline = { _ in .recorded(to: edge - 100, [edge - 200..<edge - 100]) }
        let store = store(nowMs: edge + 50)
        try await store.load(around: Self.base, opening: false)
        source.timeline = { $0.from == Self.base ? .recorded(to: edge, [edge - 200..<edge]) : .recorded(to: edge + 50, [edge..<edge + 50]) }
        await store.refreshLive()
        #expect(store.run(at: edge - 1) == ClockRange(fromMs: edge - 200, toMs: edge + 50))
    }

    @Test func aRefreshAsksForAHeldBlockAgain() async throws {
        let store = store()
        try await store.load(around: Self.base, opening: false)
        try await store.refresh(around: Self.base + 9)
        #expect(source.timelineAsks.map(\.from) == [Self.base, Self.base])
    }

    @Test func anOlderReplyDoesNotReplaceANewerOne() async throws {
        let store = store()
        let older = HeldRead()
        source.heldTimelines = [0: older]
        source.timeline = { .recorded(to: $0.to, [Self.base..<Self.base + 10]) }
        let first = Task { try await store.refresh(around: Self.base) }
        #expect(await waitUntil { source.timelineAsks.count == 1 })
        source.timeline = { .recorded(to: $0.to, [Self.base..<Self.base + 20]) }
        try await store.refresh(around: Self.base)
        await older.release()
        try await first.value
        #expect(store.run(at: Self.base) == ClockRange(fromMs: Self.base, toMs: Self.base + 20))
    }

    @Test func nearestRecordedPrefersTheEarlierEdgeOnATie() async throws {
        let at = Self.base + 100
        source.timeline = { .recorded(to: $0.to, [at..<at + 100, at + 200..<at + 300]) }
        let store = store()
        try await store.load(around: Self.base, opening: false)
        #expect(store.nearestRecorded(to: at + 50) == at + 50)
        // A run's end is not recorded itself, so its last moment is 1 ms before.
        #expect(store.nearestRecorded(to: at + 150) == at + 99)
        #expect(store.nearestRecorded(to: at + 151) == at + 200)
        #expect(store.nearestRecorded(to: at + 5_000) == at + 299)
        #expect(store.nearestRecorded(to: Self.base) == at)
    }

    @Test func theRunsOutsideTheBlockAreNear() async throws {
        source.timeline = { .recorded(to: $0.to, previous: Self.base - 10, next: Self.base + Self.day + 10) }
        let store = store()
        try await store.load(around: Self.base, opening: false)
        #expect(store.nearestRecorded(to: Self.base + 5) == Self.base - 11)
        #expect(store.nearestRecorded(to: Self.base + Self.day - 5) == Self.base + Self.day + 10)
        #expect(store.nextRunStart(after: Self.base) == Self.base + Self.day + 10)
    }

    @Test func aFailedLoadCanBeTriedAgain() async throws {
        let store = store()
        source.timeline = { _ in throw IPCError.connectionClosed }
        await #expect(throws: IPCError.connectionClosed) { try await store.load(around: Self.base, opening: false) }
        source.timeline = { .recorded(to: $0.to, [Self.base..<Self.base + 10]) }
        try await store.load(around: Self.base, opening: false)
        #expect(store.isRecorded(displayId: "7", at: Self.base))
    }

    @Test func aNearbyDayThatHasNotStartedIsNotAskedFor() async throws {
        let store = store(nowMs: Self.base + 5)
        try await store.loadNearby(around: Self.base + Self.day - 1)
        #expect(source.timelineAsks == [.init(from: Self.base, to: Self.base + Self.day)])
        #expect(store.latestMs == Self.base + 5)
    }

    /// The clock was set back after recording there.
    @Test func aNearbyDayIsAskedForWhenRecordingReachesIt() async throws {
        let store = store(nowMs: Self.base + 5)
        source.timeline = { ask in
            ScreenTimeline(
                completeToMs: ask.to, more: false, displays: [], runs: [], previousRunEndMs: nil,
                nextRunStartMs: nil, oldestMs: Self.base, newestMs: Self.base + Self.day + 100)
        }
        try await store.loadNearby(around: Self.base + Self.day - 1)
        #expect(source.timelineAsks.map(\.from) == [Self.base, Self.base + Self.day])
        #expect(store.latestMs == Self.base + Self.day + 100)
    }

    @Test func aDayThatHasNotStartedIsNotAskedFor() async throws {
        let store = store(nowMs: Self.base + 5)
        try await store.load(around: Self.base + Self.day, opening: false)
        #expect(source.timelineAsks.isEmpty)
    }

    @Test func aResultOnADayThatHasNotStartedIsAskedFor() async throws {
        let store = store(nowMs: Self.base + 5)
        try await store.load(around: Self.base + Self.day, opening: false, anyDay: true)
        #expect(source.timelineAsks == [.init(from: Self.base + Self.day, to: Self.base + 2 * Self.day)])
    }

    /// Five held days after `latestMs` leave out the present's day, and none of them can be asked for.
    @Test(arguments: [true, false]) func aLiveRefreshAsksEvenWhenEveryHeldDayIsAfterTheLatest(asTheDaemon: Bool) async throws {
        let store = store(nowMs: Self.base + 5)
        // The daemon ends a reply for a day that has not started where it starts, so the day stays unfinished.
        if asTheDaemon { source.timeline = { .recorded(to: min($0.to, max($0.from, Self.base + 5))) } }
        for day in 1...5 { try await store.load(around: Self.base + Int64(day) * Self.day, opening: false, anyDay: true) }
        source.timelineAsks = []
        await store.refreshLive()
        #expect(source.timelineAsks.map(\.from) == [Self.base])
    }

    /// A nearby load beside a result's load neither drops nor adds an ask.
    @Test func aResultLoadedWithANearbyLoadStillAsksForItsDay() async throws {
        let store = store(nowMs: Self.base + 5)
        try await store.load(around: Self.base, opening: false)
        async let nearby: Void = store.loadNearby(around: Self.base + Self.day - 1)
        await Task.yield()
        try await store.load(around: Self.base + Self.day, opening: false, anyDay: true)
        try await nearby
        #expect(source.timelineAsks.map(\.from) == [Self.base, Self.base + Self.day])
    }
}
