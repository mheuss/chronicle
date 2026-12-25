import AVFoundation
import Foundation

/// What a player reports about one of its items.
enum PlayerEvent: Equatable {
    case ready
    case progressed(Double)
    case ended
    case failed
}

/// The slice of a queue player the controller drives. The controller names
/// each item, and every event carries the name of the item it came from.
@MainActor
protocol AudioPlaying: AnyObject {
    func enqueue(id: Int, url: URL, events: @escaping @MainActor (Int, PlayerEvent) -> Void)
    func play()
    func pause()
    /// Seeks inside item `id` if it is still current.
    func seek(id: Int, to seconds: Double)
    /// Makes the next item current if item `id` is still current.
    func advance(past id: Int)
    /// Drops item `id`. If it has become current, the player moves on.
    func remove(id: Int)
    func stop()
}

extension PlaybackRange {
    func covers(_ ms: Int64) -> Bool { fromMs <= ms && ms < toMs }
}

/// Plays a Transcript window's audio as mixed clock-time ranges, from the
/// matched segment's start.
@MainActor
@Observable
final class PlaybackController {
    enum State: Equatable {
        case idle
        case preparing
        case ready
        case stopped(PlaybackStop)
        case failed(String)

        var errorText: String? {
            if case .failed(let text) = self { text } else { nil }
        }
    }

    static let couldNotPlay = "Couldn't play this audio"

    private(set) var state: State = .idle
    private(set) var isPlaying = false
    /// The play head's clock time, in ms.
    private(set) var positionMs: Int64
    /// The run around the play head, from the latest reply that carried one.
    private(set) var run: PlaybackRun?

    var canSeek: Bool {
        switch state {
        case .ready, .stopped: true
        // Play retries the same spot, so a seek is the way past a bad one.
        case .failed: run != nil
        case .idle, .preparing: false
        }
    }

    /// True when a seek to `ms` stays inside the loaded sound.
    func holds(_ ms: Int64) -> Bool { state == .ready && items.contains { $0.range.covers(ms) } }

    /// The stored segments that sound at `ms`, from the loaded ranges.
    func segments(at ms: Int64) -> [PlaybackSegment] {
        let range = items.first { $0.range.covers(ms) }?.range
        return (range?.segments ?? []).filter { $0.startMs <= ms && ms < $0.endMs }
    }

    private struct Item {
        let id: Int
        let range: PlaybackRange
    }

    private let ref: TranscriptRef
    private let prepare: @MainActor (Int64) async throws -> PlaybackRangeReply
    private let makePlayer: @MainActor () -> any AudioPlaying
    /// The clock that sound joins when it starts. Nil starts each range at its
    /// beginning, as a Transcript window does.
    private let joinAt: (@MainActor () -> Int64)?
    private var player: (any AudioPlaying)?
    /// The current item first.
    private var items: [Item] = []
    private var nextItemId = 0
    /// Bumped by each fresh prepare, by a stop, by a failure that ends
    /// playback, and by teardown. Work tagged with an older value is dropped.
    private var generation = 0
    private var wantsPlaying = false
    /// False once a failure uses the retry. Progress 1 s past that failure, or
    /// past a later join, restores it. So does a fresh Play or seek.
    private var retryAvailable = true
    /// The clock time of the last retried failure, or of a later join.
    private var lastFailureAtMs: Int64?

    static let prefetchLeadMs: Int64 = 20_000

    /// The item whose 20 s mark already asked for the next range.
    private var prefetchedFor: Int?
    private var prefetchPending = false
    /// The `fromMs` of a failed prefetch, cleared by a success. With nothing
    /// left to play, a second failure from there ends playback.
    private var failedAskFrom: Int64?
    /// A stop held until the item with this id ends. An end stop then asks
    /// once more before it applies.
    private var heldStop: (itemId: Int, stop: PlaybackStop)?

    private let autoplay: AutoplayRequests?
    /// Cleared by teardown, so a closed window's controller that a prepare
    /// still holds stops consuming requests meant for a new window.
    private var watching = true

    init(
        ref: TranscriptRef,
        autoplay: AutoplayRequests? = nil,
        prepare: @escaping @MainActor (Int64) async throws -> PlaybackRangeReply,
        makePlayer: @escaping @MainActor () -> any AudioPlaying,
        joinAt: (@MainActor () -> Int64)? = nil
    ) {
        self.ref = ref
        self.autoplay = autoplay
        self.prepare = prepare
        self.makePlayer = makePlayer
        self.joinAt = joinAt
        positionMs = ref.startTimestampMs
        watchRequests()
    }

    /// Plays at once when a search-result click opened this window.
    func start(autoplay wanted: Bool) {
        if wanted { play() }
    }

    /// Consumes a request a click makes while this window is open, and leaves
    /// playback alone. Re-arms after each change.
    private func watchRequests() {
        guard let autoplay else { return }
        withObservationTracking {
            _ = autoplay.pending
        } onChange: { [weak self] in
            Task { @MainActor in
                guard let self, self.watching else { return }
                _ = self.autoplay?.shouldAutoplay(self.ref, windowIsNew: false)
                self.watchRequests()
            }
        }
    }

    func play() {
        wantsPlaying = true
        switch state {
        case .preparing:
            return
        case .ready where player != nil && !items.isEmpty:
            startCurrentItem()
        case .ready where player != nil && items.isEmpty && prefetchPending:
            isPlaying = true
        case .idle, .ready, .stopped, .failed:
            freshStart(from: positionMs)
        }
    }

    /// Plays from the resume time at a stop, and is `play()` anywhere else.
    func continuePlaying() {
        if case .stopped(let stop) = state, let resumeAt = stop.resumeAtMs { positionMs = resumeAt }
        play()
    }

    /// Loads the sound at `ms` and leaves it paused. Any sound that plays stops.
    func load(at ms: Int64) {
        wantsPlaying = false
        freshStart(from: ms)
    }

    func pause() {
        wantsPlaying = false
        player?.pause()
        isPlaying = false
    }

    /// For a closing window. In-flight replies and events are dropped. A later
    /// `play()` prepares from the play head, but autoplay requests are ignored.
    func teardown() {
        watching = false
        generation += 1
        wantsPlaying = false
        releasePlayer()
        if state == .preparing { state = .idle }
    }

    /// A target outside the loaded items prepares the range there. Each seek
    /// restores the retry.
    func seek(toMs target: Int64) {
        guard canSeek else { return }
        if case .ready = state, let current = items.first {
            if current.range.covers(target) {
                player?.seek(id: current.id, to: Self.seconds(target - current.range.fromMs))
                seekedInQueue(to: target)
                return
            }
            if items.count == 2, items[1].range.covers(target) {
                player?.advance(past: current.id)
                items.removeFirst()
                player?.seek(id: items[0].id, to: Self.seconds(target - items[0].range.fromMs))
                seekedInQueue(to: target)
                return
            }
        }
        freshStart(from: target)
    }

    private func seekedInQueue(to target: Int64) {
        positionMs = target
        retryAvailable = true
        lastFailureAtMs = nil
    }

    private static func seconds(_ ms: Int64) -> Double { Double(ms) / 1000 }

    private func freshStart(from ms: Int64) {
        retryAvailable = true
        lastFailureAtMs = nil
        startPrepare(from: ms)
    }

    private func startPrepare(from ms: Int64) {
        generation += 1
        releasePlayer()
        positionMs = ms
        state = .preparing
        let gen = generation
        Task {
            let result = await ask(from: ms)
            guard gen == generation else { return }
            applyLoad(result)
        }
    }

    private func ask(from ms: Int64) async -> Result<PlaybackRangeReply, any Error> {
        do {
            return .success(try await prepare(ms))
        } catch {
            return .failure(error)
        }
    }

    private func applyLoad(_ result: Result<PlaybackRangeReply, any Error>) {
        switch result {
        case .success(let reply):
            if let run = reply.run { self.run = run }
            if let range = reply.range {
                load(range, stop: reply.stop)
            } else if let stop = reply.stop {
                applyStop(stop)
            } else {
                fail()
            }
        case .failure(let error as IPCError) where error.isConnectionLoss:
            wantsPlaying = false
            state = .idle
        case .failure:
            fail()
        }
    }

    private func load(_ range: PlaybackRange, stop: PlaybackStop?) {
        player = makePlayer()
        state = .ready
        positionMs = range.fromMs
        enqueue(range)
        if let stop { heldStop = (items[items.count - 1].id, stop) }
        if wantsPlaying { startCurrentItem() }
    }

    /// Plays the current item from `joinAt`, or from its beginning when that
    /// time is earlier. One that ended before that time is asked for again there.
    private func startCurrentItem() {
        guard let current = items.first else { return }
        if let clockMs = joinAt?() {
            let target = max(clockMs, current.range.fromMs)
            guard current.range.covers(target) else {
                startPrepare(from: target)
                return
            }
            if target > current.range.fromMs || positionMs > target {
                player?.seek(id: current.id, to: Self.seconds(target - current.range.fromMs))
                positionMs = target
            }
            // A join is not progress, so it must not restore the retry.
            lastFailureAtMs = lastFailureAtMs.map { max($0, target) }
        }
        player?.play()
        isPlaying = true
    }

    private func enqueue(_ range: PlaybackRange) {
        guard let player else { return }
        nextItemId += 1
        let id = nextItemId
        items.append(Item(id: id, range: range))
        player.enqueue(id: id, url: URL(fileURLWithPath: range.path)) { [weak self] item, event in
            self?.handle(event, from: item)
        }
    }

    /// Item ids never repeat, and a release empties `items`, so an event from
    /// an item that is no longer queued finds nothing and is dropped.
    private func handle(_ event: PlayerEvent, from id: Int) {
        guard let index = items.firstIndex(where: { $0.id == id }) else { return }
        switch event {
        case .ready:
            break
        case .progressed(let seconds):
            guard index == 0 else { return }
            progressed(seconds)
        case .ended:
            guard index == 0 else { return }
            itemEnded()
        case .failed:
            if index == 0 { recover() } else { queuedItemFailed(at: index) }
        }
    }

    private func progressed(_ seconds: Double) {
        guard seconds.isFinite else { return }
        let range = items[0].range
        positionMs = min(range.fromMs + Int64((seconds * 1000).rounded()), range.toMs)
        if let failedAt = lastFailureAtMs, positionMs >= failedAt + 1000 {
            retryAvailable = true
            lastFailureAtMs = nil
        }
        prefetchIfDue()
    }

    private func prefetchIfDue() {
        guard items.count == 1, heldStop == nil, !prefetchPending, prefetchedFor != items[0].id else { return }
        guard items[0].range.toMs - positionMs <= Self.prefetchLeadMs else { return }
        prefetchedFor = items[0].id
        startPrefetch(from: items[0].range.toMs)
    }

    /// Asks for the range after the queue. The player and its queue stay.
    /// `reask` marks the one silent ask before an end stop applies.
    private func startPrefetch(from ms: Int64, reask: Bool = false) {
        prefetchPending = true
        let gen = generation
        Task {
            let result = await ask(from: ms)
            guard gen == generation else { return }
            prefetchPending = false
            applyPrefetch(result, from: ms, reask: reask)
        }
    }

    /// A failed prefetch gets one more ask from the same point, whether it
    /// fails before or after the item ends.
    private func applyPrefetch(_ result: Result<PlaybackRangeReply, any Error>, from ms: Int64, reask: Bool) {
        let reply: PlaybackRangeReply
        switch result {
        case .success(let success):
            reply = success
            failedAskFrom = nil
        case .failure(let error):
            let firstFailure = failedAskFrom != ms
            failedAskFrom = ms
            guard items.isEmpty else { return }
            if firstFailure {
                startPrefetch(from: ms, reask: reask)
            } else {
                generation += 1
                releasePlayer()
                applyLoad(.failure(error))
            }
            return
        }
        if let run = reply.run { self.run = run }
        let waiting = items.isEmpty
        if let range = reply.range {
            enqueue(range)
            if let stop = reply.stop { heldStop = (items[items.count - 1].id, stop) }
            if waiting {
                positionMs = range.fromMs
                if wantsPlaying { startCurrentItem() }
            }
        } else if let stop = reply.stop {
            if waiting && stop.kind == .end && !reask {
                startPrefetch(from: positionMs, reask: true)
            } else if waiting {
                applyStop(stop)
            } else {
                heldStop = (items[items.count - 1].id, stop)
            }
        } else if waiting {
            fail()
        }
    }

    private func itemEnded() {
        let ended = items.removeFirst()
        positionMs = items.first?.range.fromMs ?? ended.range.toMs
        guard items.isEmpty else { return }
        let held = heldStop
        heldStop = nil
        if let held, held.itemId == ended.id {
            if held.stop.kind == .end {
                startPrefetch(from: positionMs, reask: true)
            } else {
                applyStop(held.stop)
            }
        } else if !prefetchPending {
            startPrefetch(from: ended.range.toMs)
        }
    }

    /// With no retry left, the current item's end asks for a failed range again.
    /// The retry returns after 1 s of the re-fetched range, not the current one.
    private func queuedItemFailed(at index: Int) {
        let queued = items.remove(at: index)
        player?.remove(id: queued.id)
        if heldStop?.itemId == queued.id { heldStop = nil }
        guard retryAvailable, !prefetchPending else { return }
        retryAvailable = false
        lastFailureAtMs = queued.range.fromMs
        startPrefetch(from: items[0].range.toMs)
    }

    private func recover() {
        let position = positionMs
        guard retryAvailable else {
            fail()
            return
        }
        retryAvailable = false
        lastFailureAtMs = position
        startPrepare(from: position)
    }

    private func fail() {
        generation += 1
        releasePlayer()
        wantsPlaying = false
        state = .failed(Self.couldNotPlay)
    }

    private func applyStop(_ stop: PlaybackStop) {
        generation += 1
        releasePlayer()
        wantsPlaying = false
        state = .stopped(stop)
    }

    private func releasePlayer() {
        player?.stop()
        player = nil
        items = []
        isPlaying = false
        prefetchPending = false
        prefetchedFor = nil
        failedAskFrom = nil
        heldStop = nil
    }
}

/// `AudioPlaying` backed by `AVQueuePlayer`. `PlaybackController` makes a new
/// instance for each fresh prepare and stops the old one first.
@MainActor
final class AVQueuePlayback: AudioPlaying {
    private struct Entry {
        let id: Int
        let item: AVPlayerItem
        let events: @MainActor (Int, PlayerEvent) -> Void
        let status: NSKeyValueObservation
        let tokens: [any NSObjectProtocol]
    }

    private let player = AVQueuePlayer()
    private var entries: [ObjectIdentifier: Entry] = [:]
    private var timeObserver: Any?
    /// Seeks that have not landed. Until they do, the player's time is old.
    private var seeksInFlight = 0

    init() {
        timeObserver = player.addPeriodicTimeObserver(
            forInterval: CMTime(value: 1, timescale: 4), queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated { self?.reportProgress() }
        }
    }

    /// Reads the current item and its own time in one main-thread turn, so a
    /// tick right after an advance is not credited to the wrong item.
    func reportProgress() {
        guard seeksInFlight == 0, let item = player.currentItem, let entry = entries[ObjectIdentifier(item)] else { return }
        entry.events(entry.id, .progressed(item.currentTime().seconds))
    }

    func enqueue(id: Int, url: URL, events: @escaping @MainActor (Int, PlayerEvent) -> Void) {
        let item = AVPlayerItem(url: url)
        let status = item.observe(\.status) { item, _ in
            let status = item.status
            Task { @MainActor in
                switch status {
                case .readyToPlay: events(id, .ready)
                case .failed: events(id, .failed)
                default: break
                }
            }
        }
        let center = NotificationCenter.default
        let tokens = [
            center.addObserver(forName: AVPlayerItem.failedToPlayToEndTimeNotification, object: item, queue: .main) { _ in
                MainActor.assumeIsolated { events(id, .failed) }
            },
            center.addObserver(forName: AVPlayerItem.didPlayToEndTimeNotification, object: item, queue: .main) { [weak self] _ in
                MainActor.assumeIsolated {
                    self?.forget(item)
                    events(id, .ended)
                }
            },
        ]
        entries[ObjectIdentifier(item)] = Entry(id: id, item: item, events: events, status: status, tokens: tokens)
        player.insert(item, after: nil)
    }

    func play() { player.play() }
    func pause() { player.pause() }

    private func seek(to seconds: Double) {
        seeksInFlight += 1
        player.seek(
            to: CMTime(seconds: seconds, preferredTimescale: 1000),
            toleranceBefore: .zero, toleranceAfter: .zero
        ) { [weak self] _ in
            Task { @MainActor in
                guard let self else { return }
                self.seeksInFlight -= 1
                self.reportProgress()
            }
        }
    }

    func seek(id: Int, to seconds: Double) {
        guard currentId == id else { return }
        seek(to: seconds)
    }

    func advance(past id: Int) {
        guard let item = player.currentItem, currentId == id else { return }
        forget(item)
        player.advanceToNextItem()
    }

    private var currentId: Int? {
        player.currentItem.flatMap { entries[ObjectIdentifier($0)]?.id }
    }

    func remove(id: Int) {
        guard let entry = entries.values.first(where: { $0.id == id }) else { return }
        forget(entry.item)
        player.remove(entry.item)
    }

    func stop() {
        player.pause()
        if let timeObserver { player.removeTimeObserver(timeObserver) }
        timeObserver = nil
        for entry in entries.values { forget(entry.item) }
        player.removeAllItems()
    }

    private func forget(_ item: AVPlayerItem) {
        guard let entry = entries.removeValue(forKey: ObjectIdentifier(item)) else { return }
        entry.status.invalidate()
        entry.tokens.forEach(NotificationCenter.default.removeObserver)
    }
}
