import SwiftUI

/// Holds one text fetch slot for Transcript windows to share. Also counts
/// text fetch timeouts in a row.
@MainActor
@Observable
final class TextFetchGate {
    static let maxTimeouts = 2

    /// Text fetches in a row that timed out. A daemon reply to a text fetch or
    /// to a window's first fetch sets it back to 0.
    private(set) var timeouts = 0
    private(set) var busy = false
    @ObservationIgnored private var waiting: [Waiter] = []

    private struct Waiter {
        let owner: ObjectIdentifier
        let isPlaying: @MainActor () -> Bool
        let start: @MainActor () -> Void
    }

    var isClosed: Bool { timeouts >= Self.maxTimeouts }

    /// Queues `owner` for the slot once. `start` may run before this returns.
    /// The owner calls `record(_:)` before `release()`, or the next fetch can
    /// start before a second timeout closes the gate.
    func ask(
        _ owner: ObjectIdentifier,
        isPlaying: @escaping @MainActor () -> Bool,
        start: @escaping @MainActor () -> Void
    ) {
        guard !waiting.contains(where: { $0.owner == owner }) else { return }
        waiting.append(Waiter(owner: owner, isPlaying: isPlaying, start: start))
        serveNext()
    }

    func leave(_ owner: ObjectIdentifier) {
        waiting.removeAll { $0.owner == owner }
    }

    func release() {
        busy = false
        serveNext()
    }

    /// Counts the result of a text fetch.
    func record(_ result: Result<AudioSegmentDetail?, any Error>) {
        if case .failure(let error as IPCError) = result, error == .replyTimedOut {
            timeouts += 1
        } else if Self.isAnswer(result) {
            reopen()
        }
    }

    /// Of a window's own fetches, only the first one's reply opens the gate
    /// again. A reload's reply follows every timeout, so counting it would undo
    /// the count.
    func windowFetched(_ result: Result<AudioSegmentDetail?, any Error>, isFirst: Bool) {
        if isFirst, Self.isAnswer(result) { reopen() }
    }

    /// A lost connection or a timeout isn't a reply from the daemon.
    private static func isAnswer(_ result: Result<AudioSegmentDetail?, any Error>) -> Bool {
        switch result {
        case .success:
            true
        case .failure(let error as IPCError):
            switch error {
            case .daemonError, .malformedResponse, .responseTooLarge, .invalidUTF8: true
            default: false
            }
        case .failure:
            false
        }
    }

    private func reopen() {
        timeouts = 0
        serveNext()
    }

    /// The first waiting owner whose audio is playing gets the slot, else the
    /// one that has waited longest.
    private func serveNext() {
        guard !busy, !isClosed, !waiting.isEmpty else { return }
        let index = waiting.firstIndex { $0.isPlaying() } ?? 0
        let next = waiting.remove(at: index)
        busy = true
        next.start()
    }
}

/// One stored segment in a Transcript window's list.
struct FollowBlock: Equatable {
    enum Answer: Equatable, Sendable {
        case text(String)
        case notTranscribed
        case noSpeech
        case removed
        case failed
    }

    let ref: TranscriptRef
    let endMs: Int64
    let source: String
    /// Nil while its text is still to come.
    var answer: Answer?

    var startMs: Int64 { ref.startTimestampMs }

    func covers(_ ms: Int64) -> Bool { startMs <= ms && ms < endMs }

    /// Start, then mic before system, then row id.
    static func listOrder(_ a: FollowBlock, _ b: FollowBlock) -> Bool {
        if a.startMs != b.startMs { return a.startMs < b.startMs }
        if a.sourceRank != b.sourceRank { return a.sourceRank < b.sourceRank }
        return a.ref.id < b.ref.id
    }

    private var sourceRank: Int {
        switch source {
        case "mic": 0
        case "system": 1
        default: 2
        }
    }

    /// Returns `removed` for a row that is gone or whose id now belongs to
    /// another recording.
    static func answer(for segment: AudioSegmentDetail?, ref: TranscriptRef) -> Answer {
        guard let segment, ref.matches(segment) else { return .removed }
        switch TranscriptBody.of(segment) {
        case .text(let text): return .text(text)
        case .noSpeech: return .noSpeech
        case .notTranscribed: return .notTranscribed
        }
    }
}

/// What a block shows under its tag and time.
enum BlockLine: Equatable, Sendable {
    case text(String)
    case note(String)
}

/// Which sources' blocks a Transcript window shows.
enum SourceChoice: Hashable, CaseIterable, Sendable {
    case mic, system, both

    /// A source other than mic or system opens on both.
    static func opening(_ source: String) -> SourceChoice {
        switch source {
        case "mic": .mic
        case "system": .system
        default: .both
        }
    }

    func includes(_ source: String) -> Bool {
        switch self {
        case .both: true
        case .mic: source == "mic"
        case .system: source == "system"
        }
    }
}

/// The text blocks of one Transcript window: the stored segments playback has
/// reached, their text, and which ones sit at the play head.
@MainActor
@Observable
final class TranscriptFollow {
    static let loadingDelay: Duration = .seconds(1)

    /// In list order.
    private(set) var blocks: [FollowBlock]
    private(set) var positionMs: Int64
    private(set) var isPlaying = false
    /// Blocks added at least `loadingDelay` ago. It only matters for those still waiting.
    private(set) var overdue: Set<TranscriptRef> = []
    let hitRef: TranscriptRef
    private(set) var shown: SourceChoice

    @ObservationIgnored private let gate: TextFetchGate
    @ObservationIgnored private let sleep: @MainActor (Duration) async -> Void
    @ObservationIgnored private var known: Set<TranscriptRef>
    @ObservationIgnored private let fetch: @MainActor (Int64) async throws -> AudioSegmentDetail?
    @ObservationIgnored private let isConnected: @MainActor () -> Bool
    @ObservationIgnored private var asking = false
    @ObservationIgnored private var inFlight: TranscriptRef?
    @ObservationIgnored private var closed = false
    @ObservationIgnored private var lossRetryPending = false

    init(
        hit: AudioSegmentDetail, gate: TextFetchGate,
        fetch: @escaping @MainActor (Int64) async throws -> AudioSegmentDetail?,
        isConnected: @escaping @MainActor () -> Bool,
        sleep: @escaping @MainActor (Duration) async -> Void = { try? await Task.sleep(for: $0) }
    ) {
        let ref = TranscriptRef(id: hit.id, startTimestampMs: hit.startTimestampMs)
        hitRef = ref
        shown = .opening(hit.source)
        blocks = [FollowBlock(ref: ref, endMs: hit.endTimestampMs, source: hit.source,
                              answer: FollowBlock.answer(for: hit, ref: ref))]
        known = [ref]
        positionMs = hit.startTimestampMs
        self.gate = gate
        self.sleep = sleep
        self.fetch = fetch
        self.isConnected = isConnected
    }

    /// Adds the segments not listed yet. An older daemon sends nil.
    func merge(_ segments: [PlaybackSegment]?) {
        var added: [TranscriptRef] = []
        for segment in segments ?? [] {
            let ref = TranscriptRef(id: segment.id, startTimestampMs: segment.startMs)
            guard known.insert(ref).inserted else { continue }
            blocks.append(FollowBlock(ref: ref, endMs: segment.endMs, source: segment.source, answer: nil))
            added.append(ref)
        }
        guard !added.isEmpty else { return }
        blocks.sort(by: FollowBlock.listOrder)
        Task { [weak self, sleep] in
            await sleep(Self.loadingDelay)
            self?.overdue.formUnion(added)
        }
        askForSlot()
    }

    /// A reload brings the hit's segment again, maybe with its text now.
    func refreshHit(_ segment: AudioSegmentDetail) {
        setAnswer(FollowBlock.answer(for: segment, ref: hitRef), for: hitRef)
    }

    func update(positionMs: Int64, isPlaying: Bool) {
        if self.positionMs != positionMs { self.positionMs = positionMs }
        if self.isPlaying != isPlaying { self.isPlaying = isPlaying }
    }

    /// Also asks for the fetch slot.
    func choose(_ choice: SourceChoice) {
        shown = choice
        askForSlot()
    }

    func isVisible(_ block: FollowBlock) -> Bool {
        guard shown.includes(block.source) else { return false }
        if block.ref == hitRef { return true }
        switch block.answer {
        case .noSpeech: return false
        case .some: return true
        case nil: return block.covers(positionMs) && (overdue.contains(block.ref) || gate.isClosed)
        }
    }

    var visibleBlocks: [FollowBlock] { blocks.filter(isVisible) }

    /// Both always shows the hit. Only Mic or System can leave the list empty.
    var emptyNote: String? {
        guard visibleBlocks.isEmpty else { return nil }
        switch shown {
        case .mic: return "No Mic text has played yet."
        case .system: return "No System text has played yet."
        case .both: return nil
        }
    }

    /// The visible blocks at the play head, in list order.
    var playing: [TranscriptRef] { visibleBlocks.filter { $0.covers(positionMs) }.map(\.ref) }

    /// Where following goes back to: the first playing block, else the last
    /// visible block that starts before the play head.
    var resumeTarget: TranscriptRef? {
        let visible = visibleBlocks
        return (visible.first { $0.covers(positionMs) } ?? visible.last { $0.startMs <= positionMs })?.ref
    }

    /// Takes the play head first, since the view's own update for it may not
    /// have run yet.
    func resume(positionMs: Int64, isPlaying: Bool) -> TranscriptRef? {
        update(positionMs: positionMs, isPlaying: isPlaying)
        return resumeTarget
    }

    func line(for block: FollowBlock) -> BlockLine {
        switch block.answer {
        case .text(let text): .text(text)
        case .notTranscribed: .note("Not transcribed yet")
        case .noSpeech: .note("No speech was found in this audio")
        case .removed: .note("Transcript removed")
        case .failed: .note("Couldn't load this text")
        case nil: .note(gate.isClosed ? "Couldn't load this text. Close this transcript and open it again to retry." : "Loading…")
        }
    }

    /// The start time of `visible[index]`. It has its date when its day differs
    /// from the day of the block above. The first block is compared with the
    /// hit's day.
    func startLabel(
        at index: Int, in visible: [FollowBlock], timeZone: TimeZone = .current, locale: Locale = .current
    ) -> String {
        let ms = visible[index].startMs
        let above = index > 0 ? visible[index - 1].startMs : hitRef.startTimestampMs
        let dated = !Self.sameDay(ms, above, timeZone: timeZone)
        return PlaybackTime.clockTime(ms, withDate: dated, timeZone: timeZone, locale: locale)
    }

    static func sameDay(_ a: Int64, _ b: Int64, timeZone: TimeZone) -> Bool {
        var calendar = Calendar.current
        calendar.timeZone = timeZone
        return calendar.isDate(
            Date(timeIntervalSince1970: Double(a) / 1000), inSameDayAs: Date(timeIntervalSince1970: Double(b) / 1000))
    }

    static let lossRetryDelay: Duration = .seconds(1)

    func connectionChanged(_ connected: Bool) {
        if connected { askForSlot() }
    }

    /// Takes this window out of the gate's list. A fetch in flight still
    /// releases the slot when it ends.
    func close() {
        closed = true
        gate.leave(ObjectIdentifier(self))
    }

    /// The first waiting shown block at or after the play head, else the
    /// nearest one before it.
    private func nextWaiting() -> FollowBlock? {
        let waiting = blocks.filter { $0.answer == nil && shown.includes($0.source) }
        return waiting.first { $0.endMs > positionMs } ?? waiting.last
    }

    private func askForSlot() {
        guard !closed, !asking, inFlight == nil, isConnected(), nextWaiting() != nil else { return }
        asking = true
        let gate = gate
        gate.ask(
            ObjectIdentifier(self),
            isPlaying: { [weak self] in self?.isPlaying ?? false },
            start: { [weak self] in
                guard let self else {
                    gate.release()
                    return
                }
                self.asking = false
                self.startFetch()
            })
    }

    private func startFetch() {
        guard isConnected(), let block = nextWaiting() else {
            gate.release()
            return
        }
        let ref = block.ref
        inFlight = ref
        let fetch = fetch, gate = gate
        Task { [weak self] in
            let result: Result<AudioSegmentDetail?, any Error>
            do {
                result = .success(try await fetch(ref.id))
            } catch {
                result = .failure(error)
            }
            gate.record(result)
            self?.finish(ref, result)
            gate.release()
        }
    }

    /// A timeout leaves the block waiting. The model asks again at once. The gate's
    /// count stops that after `TextFetchGate.maxTimeouts`.
    private func finish(_ ref: TranscriptRef, _ result: Result<AudioSegmentDetail?, any Error>) {
        inFlight = nil
        switch result {
        case .success(let segment):
            setAnswer(FollowBlock.answer(for: segment, ref: ref), for: ref)
        case .failure(let error as IPCError) where error == .replyTimedOut:
            break
        case .failure(let error as IPCError) where error.isConnectionLoss:
            retryAfterLoss()
            return
        case .failure:
            setAnswer(.failed, for: ref)
        }
        askForSlot()
    }

    /// Covers a reconnect that lands mid-fetch, since that one asks nothing. The
    /// delay also spaces out asks while the session goes down.
    private func retryAfterLoss() {
        guard !lossRetryPending else { return }
        lossRetryPending = true
        Task { [weak self, sleep] in
            await sleep(Self.lossRetryDelay)
            guard let self else { return }
            self.lossRetryPending = false
            self.askForSlot()
        }
    }

    func setAnswer(_ answer: FollowBlock.Answer, for ref: TranscriptRef) {
        guard let index = blocks.firstIndex(where: { $0.ref == ref }) else { return }
        blocks[index].answer = answer
    }
}

/// Whether a Transcript window's list follows the play head.
struct FollowScroll: Equatable {
    private(set) var following = true

    mutating func userScrolled() { following = false }
    mutating func resume() { following = true }

    /// The phases a person's scroll goes through. A scroll made in code shows as
    /// `animating` or no phase at all.
    static func isUserScroll(_ phase: ScrollPhase) -> Bool {
        switch phase {
        case .tracking, .interacting, .decelerating: true
        case .idle, .animating: false
        }
    }
}

/// Whether keyboard focus should move to play/pause when following comes back.
/// It moves only if "Back to playback" had focus, since that button is about to
/// hide. Play/pause can't take focus while it is preparing, so the move waits.
struct FollowFocus: Equatable {
    private var waiting = false

    /// Following came back. True means move focus now.
    mutating func resumed(backFocused: Bool, preparing: Bool) -> Bool {
        if backFocused { waiting = true }
        return preparing ? false : take()
    }

    /// Play/pause stopped preparing. True means move focus now.
    mutating func preparingEnded() -> Bool { take() }

    /// The button shows again, so focus may stay on it.
    mutating func userScrolled() { waiting = false }

    /// The text took focus by click, so a waiting focus move must not take it away.
    mutating func textClicked() { waiting = false }

    /// The source picker keeps focus through a switch. A waiting move must not take it away.
    mutating func sourceSwitched() { waiting = false }

    private mutating func take() -> Bool {
        defer { waiting = false }
        return waiting
    }
}

/// What a source switch resets in a Transcript window before following resumes.
enum SourceSwitch {
    /// Clears the key target even when no block is left to scroll to.
    static func reset(keyTarget: inout TranscriptKey.KeyTarget?, focus: inout FollowFocus) {
        keyTarget = nil
        focus.sourceSwitched()
    }
}

/// The transcript text's scroll position and sizes, in points. The offset counts
/// from the top of the text.
struct ScrollMetrics: Equatable {
    var offset: CGFloat = 0
    /// The scroll view's height without its insets.
    var viewport: CGFloat = 0
    /// A lazy list's content height is an estimate until every row is laid out.
    var content: CGFloat = 0

    var maxOffset: CGFloat { max(0, content - viewport) }
}

extension ScrollMetrics {
    /// `ScrollGeometry`'s container height already leaves out the insets. With
    /// no top inset, as in the Transcript window, its content offset starts at 0.
    init(contentOffsetY: CGFloat, containerHeight: CGFloat, contentHeight: CGFloat) {
        self.init(offset: contentOffsetY, viewport: containerHeight, content: contentHeight)
    }
}

/// What a key does to the Transcript window's text while the text has focus.
enum TranscriptKey {
    static let step: CGFloat = 40
    static let tolerance: CGFloat = 1

    enum Response: Equatable {
        case scroll(to: CGFloat, animated: Bool)
        case edge(VerticalEdge, animated: Bool)
        case playPause
        /// The text takes the key, but nothing happens.
        case swallow
        /// The key goes on to others.
        case ignore
    }

    static func response(
        to key: KeyEquivalent, modifiers: EventModifiers, isRepeat: Bool,
        metrics: ScrollMetrics, from: CGFloat, canPlay: Bool, preparing: Bool, reduceMotion: Bool
    ) -> Response {
        // Page keys, Home and End carry .function, and arrows carry .numericPad too.
        guard modifiers.intersection([.shift, .command, .option, .control]).isEmpty else { return .ignore }
        let page = max(step, metrics.viewport - step)
        let animates = !reduceMotion
        switch key {
        case .pageDown: return move(from: from, to: from + page, animated: animates, metrics)
        case .pageUp: return move(from: from, to: from - page, animated: animates, metrics)
        case .downArrow: return move(from: from, to: from + step, animated: false, metrics)
        case .upArrow: return move(from: from, to: from - step, animated: false, metrics)
        case .home: return from <= tolerance ? .ignore : .edge(.top, animated: animates)
        case .end: return from >= metrics.maxOffset - tolerance ? .ignore : .edge(.bottom, animated: animates)
        case .space:
            guard canPlay else { return .ignore }
            return isRepeat || preparing ? .swallow : .playPause
        default: return .ignore
        }
    }

    /// `.bottom` follows the content's current end, which a lazy list can move.
    enum KeyTarget: Equatable {
        case offset(CGFloat)
        case top
        case bottom
    }

    /// Where the next key starts: the last key's target while the text is
    /// still on its way there, else where the text is.
    static func origin(keyTarget: KeyTarget?, metrics: ScrollMetrics) -> CGFloat {
        let y: CGFloat = switch keyTarget {
        case .offset(let y): y
        case .top: 0
        case .bottom: metrics.maxOffset
        case nil: metrics.offset
        }
        return min(max(0, y), metrics.maxOffset)
    }

    /// The key target to keep after a geometry change. Nil once the text is there.
    static func pending(keyTarget: KeyTarget?, metrics: ScrollMetrics) -> KeyTarget? {
        guard let keyTarget else { return nil }
        let arrived = abs(metrics.offset - origin(keyTarget: keyTarget, metrics: metrics)) <= tolerance
        return arrived ? nil : keyTarget
    }

    /// The key target an animated scroll sets. Nil for every other answer: a
    /// scroll without animation lands at once, so nothing is on its way.
    static func keyTarget(after response: Response) -> KeyTarget? {
        switch response {
        case .scroll(let y, true): .offset(y)
        case .edge(.top, true): .top
        case .edge(.bottom, true): .bottom
        case .scroll(_, false), .edge(_, false), .playPause, .swallow, .ignore: nil
        }
    }

    static func clearsTarget(from old: ScrollPhase, to new: ScrollPhase) -> Bool {
        old == .animating && new == .idle
    }

    static func takesFocusOnLoad(playFocused: Bool, backFocused: Bool) -> Bool {
        !playFocused && !backFocused
    }

    /// A later click in a double or triple click leaves focus where it is. A
    /// missing click count counts as a first click.
    static func tapFocuses(clickCount: Int?) -> Bool {
        (clickCount ?? 1) <= 1
    }

    /// The click count of a left mouse click, or nil for any other event.
    /// NSEvent defines a click count only for mouse down, up and drag events.
    static func clickCount(of event: NSEvent?) -> Int? {
        guard let event, [.leftMouseDown, .leftMouseUp].contains(event.type) else { return nil }
        return event.clickCount
    }

    private static func move(from: CGFloat, to target: CGFloat, animated: Bool, _ metrics: ScrollMetrics) -> Response {
        let clamped = min(max(0, target), metrics.maxOffset)
        return abs(clamped - from) <= tolerance ? .ignore : .scroll(to: clamped, animated: animated)
    }
}
