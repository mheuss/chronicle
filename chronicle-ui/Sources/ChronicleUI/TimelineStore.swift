import Foundation
import Observation

/// What the look-back player asks the daemon for. `DaemonConnection` conforms.
@MainActor
protocol LookbackSource: AnyObject {
    func getScreenTimeline(fromMs: Int64, toMs: Int64, opening: Bool) async throws -> ScreenTimeline
    func getFrames(displayId: String, fromMs: Int64, toMs: Int64, stepMs: Int64) async throws -> FramePage
    func preparePlaybackRange(fromMs: Int64) async throws -> PlaybackRangeReply
}

extension DaemonConnection: LookbackSource {}

enum LookbackError: Error {
    /// A cut reply was complete only to where it started, so asking again would
    /// never end.
    case noProgress
}

/// What was recorded, held in blocks of 24 h of clock time.
@MainActor
@Observable
final class TimelineStore {
    static let blockMs: Int64 = 86_400_000
    static let maxBlocks = 5
    /// Time this close, before or after, is nearby.
    static let nearbyMs = blockMs / 2

    private struct Block {
        let timeline: ScreenTimeline
        let request: Int
    }

    private let source: any LookbackSource
    private let now: @MainActor () -> Date
    private var blocks: [Int64: Block] = [:]
    @ObservationIgnored private var loading: [Int64: Task<Void, any Error>] = [:]
    /// Requests are numbered in the order they were sent, so a late reply can't
    /// replace a newer one.
    @ObservationIgnored private var lastRequest = 0
    /// The block last loaded around. The blocks farthest from it go first, but never the one that just came.
    @ObservationIgnored private var center: Int64 = 0

    init(source: any LookbackSource, now: @escaping @MainActor () -> Date) {
        self.source = source
        self.now = now
    }

    // MARK: Loading

    /// Loads the block that holds `ms`, unless it is held already. With `opening`
    /// it asks even for a held block, so the daemon gets to leave the player out of
    /// captures. Nothing is asked for a day after `latestMs`, unless `anyDay` is set.
    /// The player sets it when it opens at a time, since a result can come from there.
    func load(around ms: Int64, opening: Bool, anyDay: Bool = false) async throws {
        let n = Self.block(ms)
        center = n
        if opening { return try await fetch(n, opening: true, anyDay: anyDay) }
        try await hold(n, anyDay: anyDay)
    }

    /// Loads what `isNearbyLoaded` needs. The blocks to keep stay the same.
    func loadNearby(around ms: Int64) async throws {
        for n in Self.nearbyBlocks(ms) { try await hold(n, anyDay: false) }
    }

    /// A task in `loading` always asks, so a load that joins it gets its day.
    private func hold(_ n: Int64, anyDay: Bool) async throws {
        if blocks[n] != nil || !isAskable(n, anyDay: anyDay) { return }
        if let task = loading[n] { return try await task.value }
        let task = Task { try await fetch(n, opening: false, anyDay: true) }
        loading[n] = task
        defer { loading[n] = nil }
        try await task.value
    }

    /// Asks again for the block that holds `ms`, though it is held.
    func refresh(around ms: Int64) async throws {
        try await fetch(Self.block(ms), opening: false, anyDay: false)
    }

    /// Asks again for the present's block and each held one that was not over when its
    /// reply came, if near enough to keep and not a day after `latestMs`. With none, it
    /// asks for the last block loaded around, or for the present's block when that one is
    /// a day after `latestMs`, so a request always goes out. A failure keeps the old blocks.
    func refreshLive() async {
        let live = Self.block(nowMs)
        let unfinished = blocks.filter { $0.value.timeline.completeToMs < Self.start($0.key + 1) }.keys
        let nearest = Set(blocks.keys).union([live]).sorted(by: isNearer).prefix(Self.maxBlocks)
        let wanted = Set(unfinished).union([live]).intersection(nearest).filter { isAskable($0, anyDay: false) }
        let fallback = isAskable(center, anyDay: false) ? center : live
        for n in wanted.isEmpty ? [fallback] : wanted.sorted() {
            try? await fetch(n, opening: false, anyDay: n == live)
        }
    }

    private func fetch(_ n: Int64, opening: Bool, anyDay: Bool) async throws {
        let end = Self.start(n + 1)
        var from = Self.start(n)
        guard isAskable(n, anyDay: anyDay) else { return }
        lastRequest += 1
        let request = lastRequest
        var whole: ScreenTimeline?
        while true {
            let part = try await source.getScreenTimeline(fromMs: from, toMs: end, opening: opening && whole == nil)
            whole = whole.map { $0.joined(with: part) } ?? part
            guard part.more else { break }
            guard part.completeToMs > from else { throw LookbackError.noProgress }
            from = part.completeToMs
        }
        guard let whole, request > blocks[n]?.request ?? 0 else { return }
        blocks[n] = Block(timeline: whole, request: request)
        // The one that just came stays, since its caller reads it next.
        while blocks.count > Self.maxBlocks,
              let farthest = blocks.keys.filter({ $0 != n }).max(by: { isNearer($0, than: $1) }) {
            blocks[farthest] = nil
        }
    }

    /// Nothing is recorded in a day that has not started, unless the clock was set back.
    private func isAskable(_ n: Int64, anyDay: Bool) -> Bool { anyDay || Self.start(n) < latestMs }

    /// The earlier block goes first when two are as far away.
    private func isNearer(_ a: Int64, than b: Int64) -> Bool {
        (abs(a - center), -a) < (abs(b - center), -b)
    }

    // MARK: Asking

    func isLoaded(at ms: Int64) -> Bool { timeline(Self.block(ms)) != nil }

    /// False past the end of the last reply too, where recording may have gone on.
    func isKnown(at ms: Int64) -> Bool { timeline(Self.block(ms)).map { ms < $0.completeToMs } ?? false }

    /// False when no held reply knows of any recording.
    var hasRecording: Bool {
        blocks.values.contains {
            let timeline = $0.timeline
            return !timeline.runs.isEmpty || timeline.oldestMs != nil
                || timeline.previousRunEndMs != nil || timeline.nextRunStartMs != nil
        }
    }

    /// The runs that reach into the range, joined across the held blocks.
    func runs(fromMs: Int64, toMs: Int64) -> [ClockRange] {
        heldBlocks(fromMs: fromMs, toMs: toMs).reduce([]) { ClockRange.joined($0, $1.timeline.runs) }
            .filter { $0.overlaps(ClockRange(fromMs: fromMs, toMs: toMs)) }
    }

    /// The time around the range that held replies cover.
    func known(fromMs: Int64, toMs: Int64) -> [ClockRange] {
        heldBlocks(fromMs: fromMs, toMs: toMs).reduce([]) {
            ClockRange.joined($0, [ClockRange(fromMs: Self.start($1.n), toMs: $1.timeline.completeToMs)])
        }
    }

    private func heldBlocks(fromMs: Int64, toMs: Int64) -> [(n: Int64, timeline: ScreenTimeline)] {
        guard fromMs < toMs else { return [] }
        return (Self.block(fromMs)...Self.block(toMs - 1)).compactMap { n in timeline(n).map { (n, $0) } }
    }

    /// The displays the block around `ms` knows of.
    func displayIds(around ms: Int64) -> [String] {
        timeline(Self.block(ms))?.displays.map(\.displayId) ?? []
    }

    /// The displays recorded in the 24 h around `ms`, and which kept display stands in for each
    /// one left out.
    struct Nearby: Equatable {
        var ids: Set<String> = []
        var standIns: [String: String] = [:]
    }

    /// The displays recorded in the 24 h around `ms`, as far as they are loaded. Of two that are
    /// never recorded at the same time, only the one recorded nearer `ms` is kept.
    func displaysRecorded(near ms: Int64) -> Nearby {
        let near = ClockRange(fromMs: ms - Self.nearbyMs, toMs: ms + Self.nearbyMs)
        var ranges: [String: [ClockRange]] = [:]
        for display in Self.nearbyBlocks(ms).flatMap({ timeline($0)?.displays ?? [] }) {
            ranges[display.displayId, default: []] += display.recorded.filter { $0.overlaps(near) }
        }
        ranges = ranges.filter { !$0.value.isEmpty }
        func distance(_ id: String) -> Int64 {
            ranges[id, default: []].map { range in
                range.holds(ms) ? 0 : range.toMs <= ms ? ms - (range.toMs - 1) : range.fromMs - ms
            }.min() ?? .max
        }
        func together(_ a: String, _ b: String) -> Bool {
            ranges[a, default: []].contains { one in ranges[b, default: []].contains { one.overlaps($0) } }
        }
        // macOS can give a monitor a new id when it restarts, and the old id is never recorded again.
        var kept: [String] = [], left: [String] = []
        for id in ranges.keys.sorted(by: { (distance($0), $0) < (distance($1), $1) }) {
            if kept.allSatisfy({ together(id, $0) }) { kept.append(id) } else { left.append(id) }
        }
        var standIns: [String: String] = [:]
        for id in left.sorted() {
            let apart = kept.filter { !together(id, $0) }
            standIns[id] = apart.first { !standIns.values.contains($0) } ?? apart.first
        }
        return Nearby(ids: Set(kept), standIns: standIns)
    }

    func isNearbyLoaded(around ms: Int64) -> Bool {
        Self.nearbyBlocks(ms).allSatisfy { timeline($0) != nil || Self.start($0) >= latestMs }
    }

    /// The present, or the end of everything recorded if a held reply puts it later.
    /// A clock set back after recording leaves recorded time ahead of the present.
    var latestMs: Int64 { blocks.values.compactMap(\.timeline.newestMs).reduce(nowMs, max) }

    /// The newest picture of each display that has one, from the reply around `ms`.
    func newestPictures(around ms: Int64) -> [String: Int64] {
        let displays = timeline(Self.block(ms))?.displays ?? []
        return Dictionary(uniqueKeysWithValues: displays.compactMap { display in
            display.newestPictureMs.map { (display.displayId, $0) }
        })
    }

    /// The end of everything recorded, from the reply around `ms`.
    func newestMs(around ms: Int64) -> Int64? { timeline(Self.block(ms))?.newestMs }

    func isRecorded(displayId: String, at ms: Int64) -> Bool {
        display(displayId, in: Self.block(ms))?.recorded.contains { $0.holds(ms) } ?? false
    }

    /// The unrecorded time around `ms`, joined across the held blocks.
    func gap(displayId: String, at ms: Int64) -> ScreenTimeline.Break? {
        let n = Self.block(ms)
        guard var gap = display(displayId, in: n)?.breaks.first(where: { $0.holds(ms) }) else { return nil }
        var first = n
        while gap.startMs ?? .min < Self.start(first),
              let earlier = display(displayId, in: first - 1)?.breaks.last, earlier.endMs ?? .max > Self.start(first) {
            gap = earlier.joined(with: gap)
            first -= 1
        }
        var last = n
        while gap.endMs ?? .max > Self.start(last + 1),
              let later = display(displayId, in: last + 1)?.breaks.first, later.startMs ?? .min < Self.start(last + 1) {
            gap = gap.joined(with: later)
            last += 1
        }
        return gap
    }

    /// The recorded run that holds `ms`, joined across the held blocks.
    func run(at ms: Int64) -> ClockRange? {
        var n = Self.block(ms)
        guard let run = timeline(n)?.runs.first(where: { $0.holds(ms) }) else { return nil }
        var from = run.fromMs
        while from == Self.start(n), let earlier = timeline(n - 1)?.runs.last, earlier.toMs == from {
            from = earlier.fromMs
            n -= 1
        }
        var to = run.toMs
        n = Self.block(ms)
        while to == Self.start(n + 1), let later = timeline(n + 1)?.runs.first, later.fromMs == to {
            to = later.toMs
            n += 1
        }
        return ClockRange(fromMs: from, toMs: to)
    }

    /// The start of the first run after `ms`. A run that holds `ms` is not one.
    func nextRunStart(after ms: Int64) -> Int64? {
        let after = run(at: ms)?.toMs ?? ms
        var n = Self.block(ms)
        while let timeline = timeline(n) {
            if let next = timeline.runs.first(where: { $0.fromMs > after }) { return next.fromMs }
            if let next = timeline.nextRunStartMs { return next }
            n += 1
        }
        return nil
    }

    /// `ms` when it was recorded, or else the moment at the nearest edge of a
    /// run. The earlier edge wins a tie. A run does not hold its own end, so the
    /// moment there is 1 ms before it.
    func nearestRecorded(to ms: Int64) -> Int64? {
        if run(at: ms) != nil { return ms }
        guard let timeline = timeline(Self.block(ms)) else { return nil }
        let previousEnd = timeline.runs.last { $0.toMs <= ms }?.toMs ?? timeline.previousRunEndMs
        guard let next = nextRunStart(after: ms) else { return previousEnd.map { $0 - 1 } }
        guard let previousEnd, ms - previousEnd <= next - ms else { return next }
        return previousEnd - 1
    }

    // MARK: Blocks

    private var nowMs: Int64 { Int64(now().timeIntervalSince1970 * 1000) }
    static func isSameBlock(_ a: Int64, _ b: Int64) -> Bool { block(a) == block(b) }
    private static func block(_ ms: Int64) -> Int64 { ms / blockMs }
    private static func nearbyBlocks(_ ms: Int64) -> ClosedRange<Int64> {
        block(max(0, ms - nearbyMs))...block(ms + nearbyMs - 1)
    }
    private static func start(_ n: Int64) -> Int64 { n * blockMs }
    private func timeline(_ n: Int64) -> ScreenTimeline? { blocks[n]?.timeline }
    private func display(_ id: String, in n: Int64) -> ScreenTimeline.Display? {
        timeline(n)?.displays.first { $0.displayId == id }
    }
}

extension ClockRange {
    func holds(_ ms: Int64) -> Bool { fromMs <= ms && ms < toMs }

    func overlaps(_ other: ClockRange) -> Bool { fromMs < other.toMs && other.fromMs < toMs }

    /// Joins two sorted lists, where the second starts at the first one's end.
    fileprivate static func joined(_ a: [ClockRange], _ b: [ClockRange]) -> [ClockRange] {
        guard let last = a.last, let first = b.first, last.toMs == first.fromMs else { return a + b }
        return a.dropLast() + [ClockRange(fromMs: last.fromMs, toMs: first.toMs)] + b.dropFirst()
    }
}

extension ScreenTimeline.Break {
    func holds(_ ms: Int64) -> Bool { startMs ?? .min <= ms && ms < endMs ?? .max }

    /// This break, going on in a later reply. The later reply knows its end.
    fileprivate func joined(with later: Self) -> Self {
        Self(startMs: startMs, endMs: later.endMs, reasons: reasons + later.reasons)
    }
}

extension ScreenTimeline {
    /// This reply and the one that goes on from `completeToMs`.
    fileprivate func joined(with next: ScreenTimeline) -> ScreenTimeline {
        let edge = completeToMs
        var displays = displays
        for later in next.displays {
            guard let i = displays.firstIndex(where: { $0.displayId == later.displayId }) else {
                displays.append(later)
                continue
            }
            let mine = displays[i]
            var breaks = mine.breaks
            if let last = breaks.last, last.endMs ?? .max > edge, let first = later.breaks.first, first.startMs ?? .min < edge {
                breaks = breaks.dropLast() + [last.joined(with: first)] + later.breaks.dropFirst()
            } else {
                breaks += later.breaks
            }
            displays[i] = Display(
                displayId: mine.displayId, recorded: ClockRange.joined(mine.recorded, later.recorded),
                breaks: breaks, newestPictureMs: later.newestPictureMs)
        }
        return ScreenTimeline(
            completeToMs: next.completeToMs, more: next.more, displays: displays,
            runs: ClockRange.joined(runs, next.runs),
            previousRunEndMs: previousRunEndMs, nextRunStartMs: next.nextRunStartMs,
            oldestMs: next.oldestMs, newestMs: next.newestMs)
    }
}
