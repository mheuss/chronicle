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
    /// A picture can be stored a moment after it was taken. So a range that ends
    /// this close to the present counts as loaded only up to its last frame's start.
    static let storeLagMs: Int64 = 10_000
    private static let askAheadAgainMs: Int64 = 5_000

    /// The least urgent first.
    private enum Kind: Int {
        /// Asks from `edgeMs`, though that time can be held.
        case edge
        case ahead
        /// A range the player has to show now.
        case asked
    }

    private struct Wanted {
        let fromMs: Int64
        let toMs: Int64
        let stepMs: Int64
        let kind: Kind
    }

    private let source: any LookbackSource
    private let displayId: String
    /// Nothing is asked for past it. It can be later than now, after the clock was set back.
    private let presentMs: @MainActor () -> Int64
    private var exact = FrameLayer()
    /// Never overlaps `exact`.
    private var stepped = FrameLayer()
    /// The step of the time `stepped` counts as loaded.
    private var steppedBy: Int64 = 0
    /// Where an edge refresh asks from: the last frame's start, since a later picture
    /// can still land in it, or the place that a refresh which stopped early reached.
    private var edgeMs: Int64?
    /// How far the reply that set `edgeMs` reached. It had no picture after its last.
    private var edgeReplyEndMs: Int64?
    /// The positions after an ask ahead that send no other.
    private var askedAhead: ClockRange?
    /// Raised by a reset, so a reply to an older request is dropped.
    private var generation = 0
    private var isBusy = false
    /// The newest wanted range. True lets it go. False drops it, after a newer
    /// range or a reset.
    private var waiting: (wanted: Wanted, turn: CheckedContinuation<Bool, Never>)?

    init(source: any LookbackSource, displayId: String, presentMs: @escaping @MainActor () -> Int64) {
        self.source = source
        self.displayId = displayId
        self.presentMs = presentMs
    }

    // MARK: Asking

    func frame(at ms: Int64) -> ScreenFrame? {
        exact.frame(at: ms) ?? stepped.frame(at: ms)
    }

    func upcoming(after ms: Int64, count: Int) -> [ScreenFrame] {
        let both = exact.frames(after: ms, count: count) + stepped.frames(after: ms, count: count)
        return Array(both.sorted { $0.shownFromMs < $1.shownFromMs }.prefix(count))
    }

    /// True when a nil `frame(at:)` means that no picture was stored.
    func isLoaded(at ms: Int64) -> Bool { exact.loaded.contains { $0.holds(ms) } }

    /// The next exact frame that starts after `ms`, or nil when time in between
    /// is not held.
    func next(after ms: Int64) -> ScreenFrame? {
        exact.frames(after: ms, count: 1).first { $0.shownFromMs <= exact.end(from: ms) }
    }

    /// The last exact frame that starts before `ms`, or nil when time in between
    /// is not held.
    func previous(before ms: Int64) -> ScreenFrame? {
        guard let frame = exact.lastFrame(before: ms) else { return nil }
        let end = exact.end(from: frame.shownFromMs)
        if end >= ms { return frame }
        // Time after the edge is not held, though the last reply knew it.
        guard let edgeMs, let edgeReplyEndMs, end >= edgeMs, edgeReplyEndMs >= ms else { return nil }
        return frame
    }

    // MARK: Loading

    /// Loads the range up to the present, at most 24 h of it. Leaves out what is
    /// already loaded at either end. Returns false, with less loaded, when a newer
    /// range or a reset replaced this one, or after a cancel while it waited.
    @discardableResult
    func load(fromMs: Int64, toMs: Int64, stepMs: Int64) async throws -> Bool {
        try await send(Wanted(fromMs: fromMs, toMs: toMs, stepMs: stepMs, kind: .asked))
    }

    /// Asks for the next 60 s when 20 s or less remain after `ms`. Asks at most
    /// once in 5 s of play, and never takes the place of a waiting range.
    func loadAhead(of ms: Int64) async throws {
        let end = exact.end(from: ms)
        guard waiting == nil, end - ms <= Self.aheadLeadMs, askedAhead?.holds(ms) != true else { return }
        askedAhead = ClockRange(fromMs: ms, toMs: ms + Self.askAheadAgainMs)
        let from = endsAtPresent(end) ? edgeMs ?? end : end
        try await send(Wanted(fromMs: from, toMs: end + Self.aheadMs, stepMs: 0, kind: .ahead))
    }

    /// Asks again from `edgeMs`, after recording has grown.
    /// Does nothing when there is no edge, or when a range is waiting.
    func refreshEdge() async throws {
        guard let edgeMs, waiting == nil else { return }
        try await send(Wanted(fromMs: edgeMs, toMs: .max, stepMs: 0, kind: .edge))
    }

    /// Drops the frames, the waiting range and any late reply.
    func reset() {
        generation += 1
        exact = FrameLayer()
        stepped = FrameLayer()
        edgeMs = nil
        edgeReplyEndMs = nil
        askedAhead = nil
        waiting?.turn.resume(returning: false)
        waiting = nil
    }

    private func endsAtPresent(_ end: Int64) -> Bool {
        edgeMs.map { exact.end(from: $0) == end } ?? false
    }

    // MARK: One request at a time

    @discardableResult
    private func send(_ wanted: Wanted) async throws -> Bool {
        let generation = generation
        if isBusy {
            waiting?.turn.resume(returning: false)
            guard await withCheckedContinuation({ waiting = (wanted, $0) }) else { return false }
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
        guard generation == self.generation, !Task.isCancelled else { return false }
        return try await fetch(wanted)
    }

    private func fetch(_ wanted: Wanted) async throws -> Bool {
        let end = min(wanted.toMs, presentMs())
        // The edge can have moved while this waited.
        guard let range = wanted.kind == .edge
            ? edgeMs.map({ ClockRange(fromMs: $0, toMs: end) })
            : missing(from: wanted.fromMs, to: end, stepMs: wanted.stepMs),
            range.fromMs < range.toMs
        else { return true }
        let toMs = min(range.toMs, range.fromMs + Self.maxRangeMs)
        let generation = generation
        var from = range.fromMs
        while true {
            let page = try await source.getFrames(displayId: displayId, fromMs: from, toMs: toMs, stepMs: wanted.stepMs)
            guard generation == self.generation else { return false }
            keep(page, from: from, to: toMs, for: wanted)
            guard page.more else { return true }
            guard page.completeToMs > from else { throw LookbackError.noProgress }
            if let next = waiting?.wanted.kind, next == .asked || next.rawValue > wanted.kind.rawValue { return false }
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

    private func keep(_ page: FramePage, from: Int64, to: Int64, for wanted: Wanted) {
        let isAtPresent = !page.more && (page.completeToMs < to || to > presentMs() - Self.storeLagMs)
        let completeTo = max(from, page.completeToMs)
        let edge = max(from, page.frames.last?.shownFromMs ?? from)
        let wholeTo = isAtPresent ? edge : completeTo
        let changed: ClockRange
        if wanted.stepMs == 0 {
            changed = exact.insert(page.frames, fromMs: from, toMs: completeTo, wholeTo: wholeTo)
            if isAtPresent {
                edgeMs = edge
                edgeReplyEndMs = completeTo
            } else if wanted.kind == .edge {
                // The next refresh goes on from here if this one stops.
                edgeMs = wholeTo
                edgeReplyEndMs = nil
            } else if let old = edgeMs, from <= old, old < wholeTo {
                edgeMs = nil
                edgeReplyEndMs = nil
            }
        } else {
            if wanted.stepMs != steppedBy {
                steppedBy = wanted.stepMs
                stepped.loaded = []
            }
            changed = stepped.insert(page.frames, fromMs: from, toMs: completeTo, wholeTo: wholeTo)
        }
        for range in exact.held where range.fromMs < changed.toMs && changed.fromMs < range.toMs {
            stepped.cut(range)
        }
    }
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

    func lastFrame(before ms: Int64) -> ScreenFrame? {
        let i = firstIndex(after: ms - 1) - 1
        return i >= 0 ? frames[i] : nil
    }

    /// The end of the time without a hole that starts at `ms`.
    func end(from ms: Int64) -> Int64 {
        held.first { $0.holds(ms) }?.toMs ?? ms
    }

    /// Puts `new` in place of what was held between `fromMs` and `toMs`. Only the
    /// time up to `wholeTo` counts as loaded. A frame that reaches outside the
    /// range replaces what was there too. Returns the time that changed.
    mutating func insert(_ new: [ScreenFrame], fromMs: Int64, toMs: Int64, wholeTo: Int64) -> ClockRange {
        let changed = ClockRange(
            fromMs: min(fromMs, new.first?.shownFromMs ?? fromMs), toMs: max(toMs, new.last?.shownToMs ?? toMs))
        cut(changed)
        frames.insert(contentsOf: new, at: firstIndex(after: fromMs))
        if fromMs < wholeTo { loaded.add(ClockRange(fromMs: fromMs, toMs: wholeTo)) }
        for range in loaded { held.add(range) }
        for frame in new { held.add(ClockRange(fromMs: frame.shownFromMs, toMs: frame.shownToMs)) }
        return changed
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
