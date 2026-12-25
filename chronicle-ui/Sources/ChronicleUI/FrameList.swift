import Foundation

/// The pictures of one display, loaded a range at a time.
///
/// Exact frames, asked for with step 0, win over stepped ones for the same time.
@MainActor
final class FrameList {
    static let aheadMs: Int64 = 60_000
    static let aheadLeadMs: Int64 = 20_000
    /// The longest range the daemon takes.
    static let maxRangeMs: Int64 = 86_400_000
    /// A picture can be stored a moment after it was taken, so time this close to
    /// the present is not counted as whole.
    static let storeLagMs: Int64 = 10_000
    private static let retryAheadMs: Int64 = 5_000

    private struct Wanted {
        let fromMs: Int64
        let toMs: Int64
        let stepMs: Int64
        /// Asks for the last frame again, though it is held.
        var isEdge = false
    }

    private let source: any LookbackSource
    private let displayId: String
    private let now: @MainActor () -> Date
    private var exact = FrameLayer()
    /// Never overlaps `exact`.
    private var stepped = FrameLayer()
    /// The step of the time `stepped` counts as loaded.
    private var steppedBy: Int64 = 0
    /// Where to ask again when the exact frames end at the present: the start of
    /// the last one, since it grows and a later picture can still land in it.
    private var edgeMs: Int64?
    /// Positions that do not ask ahead again.
    private var quiet: ClockRange?
    /// Raised by a reset, so a reply to an older request is dropped.
    private var generation = 0
    private var isBusy = false
    /// The newest wanted range. True lets it go. False drops it, after a newer
    /// range or a reset.
    private var waiting: (wanted: Wanted, turn: CheckedContinuation<Bool, Never>)?

    init(source: any LookbackSource, displayId: String, now: @escaping @MainActor () -> Date) {
        self.source = source
        self.displayId = displayId
        self.now = now
    }

    // MARK: Asking

    func frame(at ms: Int64) -> ScreenFrame? {
        exact.frame(at: ms) ?? stepped.frame(at: ms)
    }

    /// The next frames that start after `ms`.
    func upcoming(after ms: Int64, count: Int) -> [ScreenFrame] {
        let both = exact.frames(after: ms, count: count) + stepped.frames(after: ms, count: count)
        return Array(both.sorted { $0.shownFromMs < $1.shownFromMs }.prefix(count))
    }

    // MARK: Loading

    /// Loads the part of the range that is not held and not after the present.
    /// Returns without loading when a newer range replaced this one.
    func load(fromMs: Int64, toMs: Int64, stepMs: Int64) async throws {
        try await send(Wanted(fromMs: fromMs, toMs: toMs, stepMs: stepMs))
    }

    /// Asks for the next 60 s once, when 20 s or less remain after `ms`.
    func loadAhead(of ms: Int64) async throws {
        let end = exact.end(from: ms)
        guard end - ms <= Self.aheadLeadMs, quiet?.holds(ms) != true else { return }
        let generation = generation
        quiet = ClockRange(fromMs: ms, toMs: end + Self.aheadMs - Self.aheadLeadMs)
        let retrySoon = ClockRange(fromMs: ms, toMs: ms + Self.retryAheadMs)
        do {
            try await load(fromMs: endsAtPresent(end) ? edgeMs ?? end : end, toMs: end + Self.aheadMs, stepMs: 0)
        } catch {
            if generation == self.generation { quiet = retrySoon }
            throw error
        }
        // Nothing was loaded, such as when a newer range took its place.
        let reached = exact.end(from: ms)
        if generation == self.generation, reached == end, !endsAtPresent(end) { quiet = retrySoon }
    }

    /// Asks again from the start of the last frame, after recording has grown.
    /// Does nothing when the frames do not reach the present, or when a range is
    /// waiting.
    func refreshEdge() async throws {
        guard let edgeMs, waiting == nil else { return }
        try await send(Wanted(fromMs: edgeMs, toMs: edgeMs + Self.maxRangeMs, stepMs: 0, isEdge: true))
    }

    /// Drops the frames, the waiting range and any late reply.
    func reset() {
        generation += 1
        exact = FrameLayer()
        stepped = FrameLayer()
        edgeMs = nil
        quiet = nil
        waiting?.turn.resume(returning: false)
        waiting = nil
    }

    private func endsAtPresent(_ end: Int64) -> Bool {
        edgeMs.map { exact.end(from: $0) == end } ?? false
    }

    // MARK: One request at a time

    private func send(_ wanted: Wanted) async throws {
        if isBusy {
            waiting?.turn.resume(returning: false)
            guard await withCheckedContinuation({ waiting = (wanted, $0) }) else { return }
        }
        isBusy = true
        defer {
            // The next one starts busy, so nothing gets in between.
            if let next = waiting {
                waiting = nil
                next.turn.resume(returning: true)
            } else {
                isBusy = false
            }
        }
        try await fetch(wanted)
    }

    private func fetch(_ wanted: Wanted) async throws {
        let toMs = min(wanted.toMs, nowMs)
        guard let range = wanted.isEdge
            ? ClockRange(fromMs: wanted.fromMs, toMs: toMs)
            : missing(from: wanted.fromMs, to: toMs, stepMs: wanted.stepMs),
            range.fromMs < range.toMs
        else { return }
        let generation = generation
        var from = range.fromMs
        while true {
            let page = try await source.getFrames(displayId: displayId, fromMs: from, toMs: range.toMs, stepMs: wanted.stepMs)
            guard generation == self.generation else { return }
            keep(page, from: from, to: range.toMs, stepMs: wanted.stepMs)
            guard page.more else { return }
            guard page.completeToMs > from else { throw LookbackError.noProgress }
            if let waiting, !waiting.wanted.isEdge { return }
            from = page.completeToMs
        }
    }

    private func missing(from: Int64, to: Int64, stepMs: Int64) -> ClockRange? {
        var held = exact.loaded
        if stepMs > 0, stepMs == steppedBy {
            for range in stepped.loaded { held.add(range) }
        }
        let start = held.first { $0.holds(from) }?.toMs ?? from
        let end = held.first { $0.fromMs < to && to <= $0.toMs }?.fromMs ?? to
        return start < end ? ClockRange(fromMs: start, toMs: end) : nil
    }

    private func keep(_ page: FramePage, from: Int64, to: Int64, stepMs: Int64) {
        let isAtPresent = !page.more && (page.completeToMs < to || to > nowMs - Self.storeLagMs)
        let edge = max(from, page.frames.last?.shownFromMs ?? from)
        let wholeTo = isAtPresent ? edge : page.completeToMs
        if stepMs == 0 {
            exact.insert(page.frames, fromMs: from, toMs: page.completeToMs, wholeTo: wholeTo)
            for range in exact.held { stepped.cut(range) }
            if isAtPresent {
                edgeMs = edge
            } else if let old = edgeMs, from <= old, old < wholeTo {
                edgeMs = nil
            }
        } else {
            if stepMs != steppedBy {
                steppedBy = stepMs
                stepped.loaded = []
            }
            stepped.insert(page.frames, fromMs: from, toMs: page.completeToMs, wholeTo: wholeTo)
            for range in exact.held { stepped.cut(range) }
        }
    }

    private var nowMs: Int64 { Int64(now().timeIntervalSince1970 * 1000) }
}

/// Frames in time order that do not overlap.
private struct FrameLayer {
    private var frames: [ScreenFrame] = []
    /// Time that needs no other request.
    var loaded: [ClockRange] = []
    /// Time that is loaded or has a frame.
    private(set) var held: [ClockRange] = []

    func frame(at ms: Int64) -> ScreenFrame? {
        let i = firstIndex(after: ms) - 1
        return i >= 0 && ms < frames[i].shownToMs ? frames[i] : nil
    }

    func frames(after ms: Int64, count: Int) -> [ScreenFrame] {
        Array(frames[firstIndex(after: ms)...].prefix(count))
    }

    /// The end of the time without a hole that starts at `ms`.
    func end(from ms: Int64) -> Int64 {
        held.first { $0.holds(ms) }?.toMs ?? ms
    }

    /// Puts `new` in place of what was held between `fromMs` and `toMs`. Only the
    /// time up to `wholeTo` counts as loaded. A frame that reaches outside the
    /// range replaces what was there too.
    mutating func insert(_ new: [ScreenFrame], fromMs: Int64, toMs: Int64, wholeTo: Int64) {
        cut(ClockRange(
            fromMs: min(fromMs, new.first?.shownFromMs ?? fromMs), toMs: max(toMs, new.last?.shownToMs ?? toMs)))
        frames.insert(contentsOf: new, at: firstIndex(after: fromMs))
        if fromMs < wholeTo { loaded.add(ClockRange(fromMs: fromMs, toMs: wholeTo)) }
        for range in loaded { held.add(range) }
        for frame in new { held.add(ClockRange(fromMs: frame.shownFromMs, toMs: frame.shownToMs)) }
    }

    /// Drops the frames in `range`, and shortens those that reach into it.
    mutating func cut(_ range: ClockRange) {
        frames = frames.flatMap { frame in
            ClockRange(fromMs: frame.shownFromMs, toMs: frame.shownToMs).without(range).map {
                frame.shown(from: $0.fromMs, to: $0.toMs)
            }
        }
        held = held.flatMap { $0.without(range) }
    }

    /// The index of the first frame that starts after `ms`.
    private func firstIndex(after ms: Int64) -> Int {
        var low = 0
        var high = frames.count
        while low < high {
            let middle = (low + high) / 2
            if frames[middle].shownFromMs > ms { high = middle } else { low = middle + 1 }
        }
        return low
    }
}

extension ClockRange {
    /// What is left of this range, in up to two parts.
    fileprivate func without(_ other: ClockRange) -> [ClockRange] {
        [ClockRange(fromMs: fromMs, toMs: min(toMs, other.fromMs)), ClockRange(fromMs: max(fromMs, other.toMs), toMs: toMs)]
            .filter { $0.fromMs < $0.toMs }
    }
}

extension [ClockRange] {
    /// Adds a range and joins it with those it touches. Keeps time order.
    fileprivate mutating func add(_ range: ClockRange) {
        let touching = filter { $0.fromMs <= range.toMs && range.fromMs <= $0.toMs }
        let whole = ClockRange(
            fromMs: Swift.min(range.fromMs, touching.first?.fromMs ?? range.fromMs),
            toMs: Swift.max(range.toMs, touching.last?.toMs ?? range.toMs))
        self = filter { $0.toMs < range.fromMs } + [whole] + filter { $0.fromMs > range.toMs }
    }
}

extension ScreenFrame {
    fileprivate func shown(from: Int64, to: Int64) -> ScreenFrame {
        ScreenFrame(
            path: path, mediaOffsetMs: mediaOffsetMs, shownFromMs: from, shownToMs: to, capturedAtMs: capturedAtMs,
            screenshotId: screenshotId, appName: appName, windowTitle: windowTitle)
    }
}
