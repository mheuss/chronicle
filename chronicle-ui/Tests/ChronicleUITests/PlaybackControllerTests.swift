import Foundation
import Testing
@testable import ChronicleUI

@MainActor
final class FakePlayer: AudioPlaying {
    struct Entry: Equatable {
        let id: Int
        let url: URL
    }

    /// The current item first.
    var queue: [Entry] = []
    var plays = 0
    var pauses = 0
    var seeks: [Double] = []
    var advances = 0
    var removed: [Int] = []
    var stopped = false
    private var handlers: [Int: @MainActor (Int, PlayerEvent) -> Void] = [:]
    private var lastEnqueued: Int?

    var loadedURL: URL? { queue.first?.url }
    var currentId: Int? { queue.first?.id }

    func load(url: URL, events: @escaping @MainActor (PlayerEvent) -> Void) {
        enqueue(id: 0, url: url) { _, event in events(event) }
    }

    func enqueue(id: Int, url: URL, events: @escaping @MainActor (Int, PlayerEvent) -> Void) {
        queue.append(Entry(id: id, url: url))
        handlers[id] = events
        lastEnqueued = id
    }

    func play() { plays += 1 }
    func pause() { pauses += 1 }
    func seek(to seconds: Double) { seeks.append(seconds) }

    func seek(id: Int, to seconds: Double) {
        guard currentId == id else { return }
        seeks.append(seconds)
    }

    func advance(past id: Int) {
        guard currentId == id else { return }
        advances += 1
        queue.removeFirst()
    }

    /// Moves past the current item without an event, as `AVQueuePlayer`
    /// does before its end notification reaches the controller.
    func finishSilently() {
        if !queue.isEmpty { queue.removeFirst() }
    }

    func remove(id: Int) {
        guard queue.contains(where: { $0.id == id }) else { return }
        removed.append(id)
        queue.removeAll { $0.id == id }
    }

    func stop() {
        stopped = true
        queue = []
    }

    /// Sends `event` from item `id`. `.ended` from the current item drops it,
    /// as `AVQueuePlayer` does.
    func send(_ event: PlayerEvent, from id: Int) {
        if event == .ended, queue.first?.id == id { queue.removeFirst() }
        handlers[id]?(id, event)
    }

    /// Sends `event` from the current item. After an end or a stop empties
    /// the queue, it sends from the last item enqueued, as a late event would.
    func send(_ event: PlayerEvent) {
        guard let id = currentId ?? lastEnqueued else {
            Issue.record("no item to send from")
            return
        }
        send(event, from: id)
    }
}

@MainActor
final class Harness {
    let ref: TranscriptRef
    let autoplay: AutoplayRequests?
    var replies: [Result<Playback?, any Error>] = []
    var prepareCalls = 0
    var players: [FakePlayer] = []
    /// When set, a prepare waits until it is released before it replies.
    var held: HeldRead?
    init(
        ref: TranscriptRef = TranscriptRef(id: 3, startTimestampMs: 1_700_000_000_000),
        autoplay: AutoplayRequests? = nil
    ) {
        self.ref = ref
        self.autoplay = autoplay
    }

    lazy var controller = PlaybackController(
        ref: ref,
        autoplay: autoplay,
        prepare: { [weak self] _ in
            guard let self else { throw CancellationError() }
            return try await reply()
        },
        makePlayer: { [weak self] in
            let player = FakePlayer()
            self?.players.append(player)
            return player
        }
    )
    static let file = Playback(path: "/c/3-1700000000000.wav", startOffsetMs: 0, durationMs: 30_000)

    /// Counts the call, waits for `held` if set, then takes the next reply.
    func reply() async throws -> Playback? {
        prepareCalls += 1
        if let held {
            await held.wait()
        }
        guard !replies.isEmpty else {
            Issue.record("no reply queued")
            throw CancellationError()
        }
        return try replies.removeFirst().get()
    }

    /// Yields until `condition` holds, or records a failure after `timeout`.
    func waitUntil(
        _ condition: @MainActor () -> Bool,
        timeout: Duration = .seconds(10),
        sourceLocation: SourceLocation = #_sourceLocation
    ) async {
        let deadline = ContinuousClock.now + timeout
        while !condition() {
            if ContinuousClock.now >= deadline {
                Issue.record("condition not met within \(timeout)", sourceLocation: sourceLocation)
                return
            }
            await Task.yield()
        }
    }

    /// Plays from idle with one successful reply and waits for `.ready`.
    func playToReady() async throws -> FakePlayer {
        replies = [.success(Self.file)]
        controller.play()
        await waitUntil { self.controller.state == .ready }
        return try #require(players.last)
    }
}

@Suite("Playback controller", .watchdog)
@MainActor
struct PlaybackControllerTests {
    @Test func aNewControllerIsIdleAndHasNotPlayed() {
        let h = Harness()
        #expect(h.controller.state == .idle)
        #expect(!h.controller.isPlaying)
        #expect(h.players.isEmpty)
        #expect(h.prepareCalls == 0)
    }

    @Test func playFromIdlePreparesAndPlays() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        #expect(h.controller.state == .ready)
        #expect(h.controller.duration == 30)
        #expect(h.players.count == 1)
        #expect(player.loadedURL == URL(fileURLWithPath: Harness.file.path))
        #expect(player.plays == 1)
        #expect(h.controller.isPlaying)
    }

    @Test func noPlaybackMovesToRemoved() async {
        let h = Harness()
        h.replies = [.success(nil)]
        h.controller.play()
        await h.waitUntil { h.controller.state == .removed }
        #expect(h.controller.state == .removed)
        #expect(h.players.isEmpty)
    }

    @Test func anErrorReplyMovesToFailed() async {
        let h = Harness()
        h.replies = [.failure(IPCError.daemonError("audio could not be prepared", code: .invalidRequest))]
        h.controller.play()
        await h.waitUntil { h.controller.state != .preparing }
        #expect(h.controller.state == .failed(PlaybackController.couldNotPlay))
    }

    @Test func aConnectionLossReturnsToIdle() async {
        let h = Harness()
        h.replies = [.failure(IPCError.connectionClosed)]
        h.controller.play()
        await h.waitUntil { h.prepareCalls == 1 && h.controller.state != .preparing }
        #expect(h.controller.state == .idle)
        #expect(!h.controller.isPlaying)
    }

    @Test func pauseAndSeekGoToThePlayer() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        h.controller.pause()
        #expect(player.pauses == 1)
        #expect(!h.controller.isPlaying)
        h.controller.seek(to: 12)
        #expect(player.seeks == [12])
        #expect(h.controller.elapsed == 12)
    }

    @Test func progressUpdatesElapsed() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        player.send(.progressed(4.5))
        #expect(h.controller.elapsed == 4.5)
    }

    @Test func theEndStopsAndPlayRestartsFromZero() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        player.send(.ended)
        #expect(!h.controller.isPlaying)
        #expect(h.controller.elapsed == h.controller.duration)
        h.controller.play()
        #expect(player.seeks.last == 0)
        #expect(player.plays == 2)
        #expect(h.prepareCalls == 1)
    }

    @Test func aProgressEventAfterTheEndStillRestartsFromZero() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        player.send(.ended)
        player.send(.progressed(29.9))
        #expect(h.controller.elapsed == h.controller.duration)
        h.controller.play()
        #expect(player.seeks.last == 0)
        #expect(h.controller.elapsed == 0)
    }

    @Test func pauseWhilePreparingLoadsWithoutPlaying() async throws {
        let h = Harness()
        h.replies = [.success(Harness.file)]
        h.controller.play()
        h.controller.pause()
        await h.waitUntil { h.controller.state == .ready }
        let player = try #require(h.players.last)
        #expect(player.plays == 0)
        #expect(!h.controller.isPlaying)
    }

    @Test func aNewItemAtZeroResetsElapsed() async throws {
        let h = Harness()
        let first = try await h.playToReady()
        first.send(.progressed(7))
        h.replies = [.failure(IPCError.connectionClosed)]
        first.send(.failed)
        await h.waitUntil { h.controller.state != .preparing }
        _ = try await h.playToReady()
        #expect(h.controller.elapsed == 0)
    }

    // MARK: Recovery (design 4.4)

    static let otherFile = Playback(path: "/c/3-other.wav", startOffsetMs: 0, durationMs: 30_000)

    /// Fails `player` with `reply` queued and waits for player number `count`
    /// to be ready.
    func failAndRecover(
        _ h: Harness, _ player: FakePlayer, reply: Playback = Harness.file, count: Int = 2
    ) async throws -> FakePlayer {
        h.replies = [.success(reply)]
        player.send(.failed)
        await h.waitUntil { h.players.count == count && h.controller.state == .ready }
        return try #require(h.players.last)
    }

    @Test func anEvictedFileIsPreparedAgainAndResumes() async throws {
        let h = Harness()
        let first = try await h.playToReady()
        first.send(.progressed(7))
        let second = try await failAndRecover(h, first)
        #expect(second.loadedURL == URL(fileURLWithPath: Harness.file.path))
        #expect(second.seeks == [7])
        #expect(second.plays == 1)
        #expect(h.controller.state == .ready)
    }

    @Test func aPurgedFileMovesToRemoved() async throws {
        let h = Harness()
        let first = try await h.playToReady()
        h.replies = [.success(nil)]
        first.send(.failed)
        await h.waitUntil { h.controller.state == .removed }
        #expect(h.controller.state == .removed)
    }

    @Test func aWipedCacheIsPreparedAgain() async throws {
        let h = Harness()
        let first = try await h.playToReady()
        first.send(.progressed(7))
        let second = try await failAndRecover(h, first, reply: Self.otherFile)
        #expect(second.loadedURL == URL(fileURLWithPath: Self.otherFile.path))
        #expect(second.seeks == [7])
        #expect(second.plays == 1)
    }

    @Test func anUnlinkedFileIsPreparedAgain() async throws {
        let h = Harness()
        let first = try await h.playToReady()
        first.send(.ready)
        let second = try await failAndRecover(h, first)
        #expect(second.loadedURL == URL(fileURLWithPath: Harness.file.path))
        #expect(second.seeks.isEmpty)
        #expect(second.plays == 1)
        #expect(h.controller.state == .ready)
    }

    @Test func aPausedWindowRecoversWithoutPlaying() async throws {
        let h = Harness()
        let first = try await h.playToReady()
        h.controller.pause()
        let second = try await failAndRecover(h, first)
        #expect(second.plays == 0)
        #expect(!h.controller.isPlaying)
    }

    @Test func readyThenFailAtTheSameSpotEndsFailed() async throws {
        let h = Harness()
        let first = try await h.playToReady()
        first.send(.progressed(5))
        let second = try await failAndRecover(h, first)
        second.send(.ready)
        second.send(.progressed(5.4))
        second.send(.failed)
        #expect(h.controller.state == .failed(PlaybackController.couldNotPlay))
    }

    @Test func oneSecondOfProgressRestoresTheRetry() async throws {
        let h = Harness()
        let first = try await h.playToReady()
        first.send(.progressed(5))
        let second = try await failAndRecover(h, first)
        second.send(.progressed(6.1))
        _ = try await failAndRecover(h, second, count: 3)
        #expect(h.players.count == 3)
        #expect(h.controller.state == .ready)
    }

    @Test func twoSignalsForOneFailureStartOneRecovery() async throws {
        let h = Harness()
        let first = try await h.playToReady()
        h.replies = [.success(Harness.file)]
        first.send(.failed)
        first.send(.failed)
        #expect(h.controller.state == .preparing)
        await h.waitUntil { h.players.count == 2 && h.controller.state == .ready }
        #expect(h.prepareCalls == 2)
    }

    @Test func eventsFromARetiredPlayerAreIgnored() async throws {
        let h = Harness()
        let first = try await h.playToReady()
        first.send(.progressed(7))
        _ = try await failAndRecover(h, first)
        first.send(.progressed(29))
        first.send(.ended)
        #expect(h.controller.elapsed == 7)
        #expect(h.controller.isPlaying)
    }

    @Test func aRecoveryAtTheEndRestartsFromZeroOnPlay() async throws {
        let h = Harness()
        let first = try await h.playToReady()
        first.send(.ended)
        let second = try await failAndRecover(h, first)
        #expect(second.loadedURL == URL(fileURLWithPath: Harness.file.path))
        h.controller.play()
        #expect(second.seeks.last == 0)
        #expect(second.plays == 1)
    }

    @Test func aRestartAfterARecoveryAtTheEndRecoversAgain() async throws {
        let h = Harness()
        let first = try await h.playToReady()
        first.send(.progressed(29.5))
        let second = try await failAndRecover(h, first)
        second.send(.ended)
        h.controller.play()
        second.send(.progressed(12))
        _ = try await failAndRecover(h, second, count: 3)
        #expect(h.controller.state == .ready)
        #expect(h.prepareCalls == 3)
    }

    @Test func aFreshPlayAfterAnExhaustedRetryGetsOneRetry() async throws {
        let h = Harness()
        let first = try await h.playToReady()
        h.replies = [.failure(IPCError.connectionClosed)]
        first.send(.failed)
        await h.waitUntil { h.prepareCalls == 2 && h.controller.state == .idle }
        #expect(h.controller.state == .idle)
        let second = try await h.playToReady()
        #expect(h.players.count == 2)
        _ = try await failAndRecover(h, second, count: 3)
        #expect(h.prepareCalls == 4)
    }

    // MARK: Teardown

    /// Releases `held`, waits until its prepare has taken the queued reply,
    /// and gives the reply's main-actor work one more turn.
    func releaseAndSettle(_ h: Harness, _ held: HeldRead) async {
        await held.release()
        await h.waitUntil { h.replies.isEmpty }
        await Task.yield()
    }

    @Test func closingDuringTheFirstPrepareBuildsNoPlayer() async {
        let h = Harness()
        let held = HeldRead()
        h.held = held
        h.replies = [.success(Harness.file)]
        h.controller.play()
        await h.waitUntil { h.prepareCalls == 1 }
        h.controller.teardown()
        await releaseAndSettle(h, held)
        #expect(h.players.isEmpty)
        #expect(h.controller.state == .idle)
        #expect(!h.controller.isPlaying)
    }

    @Test func closingDuringARecoveryBuildsNoPlayer() async throws {
        let h = Harness()
        let first = try await h.playToReady()
        let held = HeldRead()
        h.held = held
        h.replies = [.success(Harness.file)]
        first.send(.failed)
        await h.waitUntil { h.prepareCalls == 2 }
        h.controller.teardown()
        await releaseAndSettle(h, held)
        #expect(h.players.count == 1)
        #expect(first.stopped)
        #expect(h.controller.state == .idle)
    }

    @Test func aFailureAfterTeardownStartsNoRecovery() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        h.controller.teardown()
        h.replies = [.success(Harness.file)]
        player.send(.failed)
        #expect(h.controller.state != .preparing)
        await Task.yield()
        #expect(h.prepareCalls == 1)
        #expect(h.players.count == 1)
    }

    @Test func teardownStopsThePlayer() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        h.controller.teardown()
        #expect(player.stopped)
        #expect(!h.controller.isPlaying)
    }

    // MARK: Autoplay

    /// Records whether `requests.pending` changes after it is armed.
    @MainActor
    final class PendingChanges {
        var changed = false
        init(_ requests: AutoplayRequests) {
            withObservationTracking {
                _ = requests.pending
            } onChange: { [weak self] in
                Task { @MainActor in self?.changed = true }
            }
        }
    }

    @Test func aWindowOpenedByAClickAutoplays() async {
        let requests = AutoplayRequests()
        let h = Harness()
        requests.request(h.ref)
        h.replies = [.success(Harness.file)]
        h.controller.start(autoplay: requests.shouldAutoplay(h.ref, windowIsNew: true))
        await h.waitUntil { h.players.first?.plays == 1 }
        #expect(h.players.first?.plays == 1)
    }

    @Test func aRestoredWindowStaysIdle() {
        let requests = AutoplayRequests()
        let h = Harness()
        h.controller.start(autoplay: requests.shouldAutoplay(h.ref, windowIsNew: true))
        #expect(h.controller.state == .idle)
        #expect(h.prepareCalls == 0)
    }

    @Test func aClickOnAnOpenWindowDoesNotRestartIt() async throws {
        let requests = AutoplayRequests()
        let h = Harness(autoplay: requests)
        let player = try await h.playToReady()
        player.send(.progressed(12))
        requests.request(h.ref)
        await h.waitUntil { requests.pending.isEmpty }
        #expect(requests.pending.isEmpty)
        #expect(player.plays == 1)
        #expect(player.seeks.isEmpty)
        #expect(h.controller.elapsed == 12)
    }

    @Test func twoOpenWindowsConsumeOneRequestOnce() async throws {
        let requests = AutoplayRequests()
        let a = Harness(ref: TranscriptRef(id: 3, startTimestampMs: 1), autoplay: requests)
        let b = Harness(ref: TranscriptRef(id: 4, startTimestampMs: 2), autoplay: requests)
        _ = a.controller
        _ = b.controller
        requests.request(a.ref)
        await a.waitUntil { requests.pending.isEmpty }
        let changes = PendingChanges(requests)
        try await Task.sleep(for: .milliseconds(100))
        #expect(!changes.changed)
    }

    @Test func takingAnAbsentRequestChangesNothing() async {
        let requests = AutoplayRequests()
        let changes = PendingChanges(requests)
        #expect(!requests.take(TranscriptRef(id: 4, startTimestampMs: 2)))
        await Task.yield()
        #expect(!changes.changed)
    }

    @Test func aTornDownControllerLeavesANewWindowsRequestAlone() async {
        let requests = AutoplayRequests()
        let h = Harness(autoplay: requests)
        let held = HeldRead()
        h.held = held
        h.replies = [.success(Harness.file)]
        h.controller.play()
        await h.waitUntil { h.prepareCalls == 1 }
        h.controller.teardown()
        requests.request(h.ref)
        await Task.yield()
        await Task.yield()
        #expect(requests.pending.contains(h.ref))
        await releaseAndSettle(h, held)
    }

    @Test func anAutoplayInterruptedByAConnectionLossLeavesIdle() async {
        let h = Harness()
        h.replies = [.failure(IPCError.connectionClosed)]
        h.controller.start(autoplay: true)
        await h.waitUntil { h.prepareCalls == 1 && h.controller.state != .preparing }
        #expect(h.controller.state == .idle)
    }

    @Test func seekToTheEndThenPlayRestartsFromZero() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        h.controller.pause()
        h.controller.seek(to: 30)
        h.controller.play()
        #expect(player.seeks.last == 0)
        #expect(h.controller.elapsed == 0)
    }
}
