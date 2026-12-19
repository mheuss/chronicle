import AVFoundation
import Foundation

/// What a player reports about the item it was given.
enum PlayerEvent: Equatable {
    case ready
    case progressed(Double)
    case ended
    case failed
}

/// The slice of a media player the controller drives.
@MainActor
protocol AudioPlaying: AnyObject {
    func load(url: URL, events: @escaping @MainActor (PlayerEvent) -> Void)
    /// Appends an item. Each of its events carries `id`.
    func enqueue(id: Int, url: URL, events: @escaping @MainActor (Int, PlayerEvent) -> Void)
    func play()
    func pause()
    func seek(to seconds: Double)
    /// Seeks inside item `id` if it is still current.
    func seek(id: Int, to seconds: Double)
    /// Makes the next item current if item `id` is still current.
    func advance(past id: Int)
    /// Drops item `id`. If it has become current, the player moves on.
    func remove(id: Int)
    func stop()
}

/// Plays one Transcript window's segment.
@MainActor
@Observable
final class PlaybackController {
    enum State: Equatable {
        case idle
        case preparing
        case ready
        case removed
        case failed(String)
    }

    static let couldNotPlay = "Couldn't play this audio"

    private(set) var state: State = .idle
    private(set) var isPlaying = false
    private(set) var elapsed: Double = 0
    private(set) var duration: Double = 0

    private let ref: TranscriptRef
    private let prepare: @MainActor (TranscriptRef) async throws -> Playback?
    private let makePlayer: @MainActor () -> any AudioPlaying
    private var player: (any AudioPlaying)?
    /// Bumped for each new item, by recovery, and by teardown. Work tagged with
    /// an older value is dropped.
    private var generation = 0
    private var wantsPlaying = false
    /// Set by `.ended` until the next seek, restart, or load. A late progress
    /// event does not move `elapsed` back from the end.
    private var atEnd = false
    /// False once a failure uses the retry. Progress 1 s past that failure, a
    /// fresh Play, or a restart from the end restores it.
    private var retryAvailable = true
    /// Where the last retried failure happened. Cleared once progress gets
    /// 1 s past it, by a fresh Play, or by a restart from the end.
    private var lastFailureAt: Double?

    private let autoplay: AutoplayRequests?
    /// Cleared by teardown, so a closed window's controller that a prepare
    /// still holds stops consuming requests meant for a new window.
    private var watching = true

    init(
        ref: TranscriptRef,
        autoplay: AutoplayRequests? = nil,
        prepare: @escaping @MainActor (TranscriptRef) async throws -> Playback?,
        makePlayer: @escaping @MainActor () -> any AudioPlaying
    ) {
        self.ref = ref
        self.autoplay = autoplay
        self.prepare = prepare
        self.makePlayer = makePlayer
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
        guard state == .ready, let player else {
            if state != .preparing {
                retryAvailable = true
                lastFailureAt = nil
                startPrepare(resumeAt: 0)
            }
            return
        }
        if atEnd || (duration > 0 && elapsed >= duration) {
            player.seek(to: 0)
            elapsed = 0
            atEnd = false
            retryAvailable = true
            lastFailureAt = nil
        }
        player.play()
        isPlaying = true
    }

    func pause() {
        wantsPlaying = false
        player?.pause()
        isPlaying = false
    }

    /// Stops playback for a closing window. Any reply or player event still in
    /// flight is dropped. A ready controller stays `.ready` with no player, and a
    /// later `play()` prepares again from 0. It stops consuming autoplay requests
    /// for good.
    func teardown() {
        watching = false
        generation += 1
        wantsPlaying = false
        releasePlayer()
        if state == .preparing { state = .idle }
    }

    func seek(to seconds: Double) {
        player?.seek(to: seconds)
        elapsed = seconds
        atEnd = false
    }

    private func startPrepare(resumeAt position: Double) {
        state = .preparing
        let gen = generation
        Task {
            let result: Result<Playback?, any Error>
            do {
                result = .success(try await prepare(ref))
            } catch {
                result = .failure(error)
            }
            guard gen == generation else { return }
            apply(result, resumeAt: position)
        }
    }

    private func apply(_ result: Result<Playback?, any Error>, resumeAt position: Double) {
        switch result {
        case .success(let playback?):
            load(playback, resumeAt: position)
        case .success(nil):
            releasePlayer()
            state = .removed
        case .failure(let error as IPCError) where error.isConnectionLoss:
            releasePlayer()
            wantsPlaying = false
            state = .idle
        case .failure:
            releasePlayer()
            state = .failed(Self.couldNotPlay)
        }
    }

    private func load(_ playback: Playback, resumeAt position: Double) {
        releasePlayer()
        generation += 1
        let gen = generation
        let next = makePlayer()
        player = next
        duration = Double(playback.durationMs) / 1000
        next.load(url: URL(fileURLWithPath: playback.path)) { [weak self] event in
            self?.handle(event, from: gen)
        }
        state = .ready
        atEnd = false
        elapsed = position
        if position > 0 {
            next.seek(to: position)
        }
        if wantsPlaying {
            next.play()
            isPlaying = true
        }
    }

    private func handle(_ event: PlayerEvent, from gen: Int) {
        guard gen == generation else { return }
        switch event {
        case .ready:
            break
        case .progressed(let seconds):
            if !atEnd { elapsed = seconds }
            if let failedAt = lastFailureAt, seconds >= failedAt + 1 {
                retryAvailable = true
                lastFailureAt = nil
            }
        case .ended:
            isPlaying = false
            wantsPlaying = false
            atEnd = true
            elapsed = duration
        case .failed:
            recover()
        }
    }

    private func recover() {
        let position = elapsed
        // Retires the failed item, so its second failure signal is dropped.
        generation += 1
        releasePlayer()
        guard retryAvailable else {
            state = .failed(Self.couldNotPlay)
            return
        }
        retryAvailable = false
        lastFailureAt = position
        startPrepare(resumeAt: position)
    }

    private func releasePlayer() {
        player?.stop()
        player = nil
        isPlaying = false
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

    init() {
        timeObserver = player.addPeriodicTimeObserver(
            forInterval: CMTime(value: 1, timescale: 4), queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated { self?.reportProgress() }
        }
    }

    /// Reads the current item and its own time in one main-thread turn, so a
    /// tick right after an advance is not credited to the wrong item.
    private func reportProgress() {
        guard let item = player.currentItem, let entry = entries[ObjectIdentifier(item)] else { return }
        entry.events(entry.id, .progressed(item.currentTime().seconds))
    }

    func load(url: URL, events: @escaping @MainActor (PlayerEvent) -> Void) {
        enqueue(id: 0, url: url) { _, event in events(event) }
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

    func seek(to seconds: Double) {
        player.seek(to: CMTime(seconds: seconds, preferredTimescale: 1000))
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
