import AVFoundation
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

    func enqueue(id: Int, url: URL, events: @escaping @MainActor (Int, PlayerEvent) -> Void) {
        queue.append(Entry(id: id, url: url))
        handlers[id] = events
        lastEnqueued = id
    }

    func play() {
        if queue.isEmpty { Issue.record("play() on an empty queue plays nothing") }
        plays += 1
    }

    func pause() { pauses += 1 }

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
    var replies: [Result<PlaybackRangeReply, any Error>] = []
    /// Replies for one `fromMs`, taken before `replies`. For tests where two
    /// held prepares resume in an order the test cannot fix.
    var repliesByFrom: [Int64: Result<PlaybackRangeReply, any Error>] = [:]
    /// The `fromMs` of each prepare, in order.
    var requests: [Int64] = []
    var prepareCalls: Int { requests.count }
    var players: [FakePlayer] = []
    /// When set, a prepare waits until it is released before it replies.
    var held: HeldRead?
    /// Holds for one `fromMs`, so a test can pick which reply lands first.
    var heldByFrom: [Int64: HeldRead] = [:]

    static let start: Int64 = 1_700_000_000_000
    static let run = PlaybackRun(startMs: start - 300_000, endMs: start + 600_000)
    static let first = range(start, start + 60_000)
    static let second = range(start + 60_000, start + 120_000)

    static func range(_ from: Int64, _ to: Int64) -> PlaybackRange {
        PlaybackRange(path: "/c/r-\(from)-\(to).wav", fromMs: from, toMs: to, segments: nil)
    }

    static func reply(
        _ range: PlaybackRange?, stop: PlaybackStop? = nil, run: PlaybackRun? = Harness.run
    ) -> Result<PlaybackRangeReply, any Error> {
        .success(PlaybackRangeReply(range: range, run: run, stop: stop))
    }

    /// The look-back clock's time, when a test sets one.
    var clockMs: Int64?

    lazy var controller = PlaybackController(
        startMs: Harness.start,
        prepare: { [weak self] fromMs in
            guard let self else { throw CancellationError() }
            return try await reply(from: fromMs)
        },
        makePlayer: { [weak self] in
            let player = FakePlayer()
            self?.players.append(player)
            return player
        },
        joinAt: joinAt
    )

    private var joinAt: (@MainActor () -> Int64)? {
        if clockMs == nil { return nil }
        return { [weak self] in self?.clockMs ?? 0 }
    }

    func reply(from fromMs: Int64) async throws -> PlaybackRangeReply {
        requests.append(fromMs)
        if let held {
            await held.wait()
        }
        if let one = heldByFrom[fromMs] {
            await one.wait()
        }
        if let keyed = repliesByFrom.removeValue(forKey: fromMs) {
            return try keyed.get()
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

    func playToReady(_ range: PlaybackRange = Harness.first) async throws -> FakePlayer {
        replies = [Self.reply(range)]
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

    @Test func playFromIdlePreparesFromTheMatchedStartAndPlays() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        #expect(h.requests == [Harness.start])
        #expect(h.controller.positionMs == Harness.start)
        #expect(h.controller.run == Harness.run)
        #expect(h.players.count == 1)
        #expect(player.loadedURL == URL(fileURLWithPath: Harness.first.path))
        #expect(player.plays == 1)
        #expect(h.controller.isPlaying)
    }

    @Test func togglePlayingFromIdleStartsPlaying() async {
        let h = Harness()
        h.replies = [Harness.reply(Harness.first)]
        h.controller.togglePlaying()
        await h.waitUntil { h.controller.state == .ready }
        #expect(h.requests == [Harness.start])
        #expect(h.controller.isPlaying)
    }

    @Test func togglePlayingWhilePlayingPauses() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        let pausesBefore = player.pauses
        h.controller.togglePlaying()
        #expect(!h.controller.isPlaying)
        #expect(player.pauses == pausesBefore + 1)
    }

    @Test func togglePlayingAtAStopResumesFromTheResumeTime() async throws {
        let h = Harness()
        h.replies = [Harness.reply(nil, stop: Self.gapStop)]
        h.controller.play()
        await h.waitUntil { h.controller.state == .stopped(Self.gapStop) }
        let resumeAt = try #require(Self.gapStop.resumeAtMs)
        h.replies = [Harness.reply(Harness.range(resumeAt, resumeAt + 60_000))]
        h.controller.togglePlaying()
        await h.waitUntil { h.controller.state == .ready }
        #expect(h.requests == [Harness.start, resumeAt])
        #expect(h.controller.isPlaying)
    }

    @Test func noRunAtTheMatchedStartKeepsItsStop() async {
        let h = Harness()
        let stop = PlaybackStop(kind: .gap, resumeAtMs: 5, resumeFound: true)
        h.replies = [Harness.reply(nil, stop: stop, run: nil)]
        h.controller.play()
        await h.waitUntil { h.controller.state != .preparing }
        #expect(h.controller.state == .stopped(stop))
        #expect(h.controller.foundNoAudio)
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
        h.controller.seek(toMs: Harness.start + 12_000)
        #expect(player.seeks == [12])
        #expect(h.controller.positionMs == Harness.start + 12_000)
    }

    @Test func progressMovesTheClockPosition() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        player.send(.progressed(4.5))
        #expect(h.controller.positionMs == Harness.start + 4_500)
    }

    @Test func pauseWhilePreparingLoadsWithoutPlaying() async throws {
        let h = Harness()
        h.replies = [Harness.reply(Harness.first)]
        h.controller.play()
        h.controller.pause()
        await h.waitUntil { h.controller.state == .ready }
        let player = try #require(h.players.last)
        #expect(player.plays == 0)
        #expect(!h.controller.isPlaying)
    }

    // MARK: First reply (design 5.2)

    static let gapStop = PlaybackStop(kind: .gap, resumeAtMs: Harness.start + 900_000, resumeFound: true)

    @Test func aFirstReplyWithARunButNoRangeAppliesItsStop() async {
        let h = Harness()
        h.replies = [Harness.reply(nil, stop: Self.gapStop)]
        h.controller.play()
        await h.waitUntil { h.controller.state != .preparing }
        #expect(h.controller.state == .stopped(Self.gapStop))
        #expect(h.controller.positionMs == Harness.start)
        #expect(!h.controller.isPlaying)
    }

    @Test func aFirstEndStopWithNoRunFoundNoAudio() async {
        let h = Harness()
        h.replies = [Harness.reply(nil, stop: Self.endStop, run: nil)]
        h.controller.play()
        await h.waitUntil { h.controller.state != .preparing }
        #expect(h.controller.foundNoAudio)
    }

    @Test func aStopAfterARunDoesNotMeanNoAudio() async {
        let h = Harness()
        h.replies = [Harness.reply(nil, stop: Self.gapStop)]
        h.controller.play()
        await h.waitUntil { h.controller.state != .preparing }
        #expect(!h.controller.foundNoAudio)
        h.replies = [Harness.reply(nil, stop: Self.gapStop, run: nil)]
        h.controller.play()
        await h.waitUntil { h.prepareCalls == 2 && h.controller.state != .preparing }
        #expect(!h.controller.foundNoAudio)
    }

    @Test func playAtAGapStopStaysAtThePlayHead() async {
        let h = Harness()
        h.replies = [Harness.reply(nil, stop: Self.gapStop)]
        h.controller.play()
        await h.waitUntil { h.controller.state != .preparing }
        h.replies = [Harness.reply(nil, stop: Self.gapStop)]
        h.controller.play()
        await h.waitUntil { h.prepareCalls == 2 && h.controller.state != .preparing }
        #expect(h.requests == [Harness.start, Harness.start])
    }

    @Test func continueAtAFirstGapStopPreparesFromResumeAt() async throws {
        let h = Harness()
        h.replies = [Harness.reply(nil, stop: Self.gapStop)]
        h.controller.play()
        await h.waitUntil { h.controller.state != .preparing }
        let later = Harness.range(Harness.start + 900_000, Harness.start + 960_000)
        h.replies = [Harness.reply(later)]
        h.controller.continuePlaying()
        await h.waitUntil { h.controller.state == .ready }
        #expect(h.requests == [Harness.start, Harness.start + 900_000])
        #expect(h.players.last?.plays == 1)
    }

    // MARK: Queue (design 5.2)

    @Test func twentySecondsLeftPreparesTheNextRange() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        h.replies = [Harness.reply(Harness.second)]
        player.send(.progressed(39))
        #expect(h.prepareCalls == 1)
        player.send(.progressed(40))
        await h.waitUntil { player.queue.count == 2 }
        #expect(h.requests == [Harness.start, Harness.first.toMs])
        #expect(player.queue.last?.url == URL(fileURLWithPath: Harness.second.path))
    }

    @Test func theNextRangeIsAskedForOnce() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        h.replies = [Harness.reply(Harness.second)]
        player.send(.progressed(41))
        player.send(.progressed(42))
        await h.waitUntil { player.queue.count == 2 }
        player.send(.progressed(45))
        #expect(h.prepareCalls == 2)
    }

    @Test func anEndedItemWithAQueuedItemAdvances() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        h.replies = [Harness.reply(Harness.second)]
        player.send(.progressed(41))
        await h.waitUntil { player.queue.count == 2 }
        player.send(.ended)
        #expect(h.controller.positionMs == Harness.second.fromMs)
        #expect(h.controller.isPlaying)
        #expect(h.controller.state == .ready)
        player.send(.progressed(2))
        #expect(h.controller.positionMs == Harness.second.fromMs + 2_000)
    }

    @Test func aLateEventFromItemOneAfterItAdvancesIsIgnored() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        h.replies = [Harness.reply(Harness.second)]
        player.send(.progressed(41))
        await h.waitUntil { player.queue.count == 2 }
        let firstId = try #require(player.currentId)
        player.send(.ended)
        player.send(.progressed(59.9), from: firstId)
        player.send(.failed, from: firstId)
        #expect(h.controller.positionMs == Harness.second.fromMs)
        #expect(h.controller.state == .ready)
        #expect(h.players.count == 1)
    }

    @Test func theLastItemEndingWaitsForThePendingPrefetch() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        let held = HeldRead()
        h.held = held
        h.replies = [Harness.reply(Harness.second)]
        player.send(.progressed(41))
        await h.waitUntil { h.prepareCalls == 2 }
        player.send(.ended)
        #expect(h.controller.state == .ready)
        await held.release()
        await h.waitUntil { player.queue.count == 1 }
        #expect(player.currentId != nil)
        #expect(h.controller.positionMs == Harness.second.fromMs)
        #expect(player.plays == 2)
        #expect(h.controller.isPlaying)
    }

    @Test func theLastItemEndingWithNothingAskedPreparesTheNext() async throws {
        let h = Harness()
        let player = try await h.playToReady(Harness.range(Harness.start, Harness.start + 10_000))
        h.replies = [Harness.reply(Harness.range(Harness.start + 10_000, Harness.start + 70_000))]
        player.send(.ended)
        await h.waitUntil { player.queue.count == 1 }
        #expect(h.requests == [Harness.start, Harness.start + 10_000])
    }

    @Test func aPrefetchReplyAfterAPauseQueuesWithoutPlaying() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        let held = HeldRead()
        h.held = held
        h.replies = [Harness.reply(Harness.second)]
        player.send(.progressed(41))
        await h.waitUntil { h.prepareCalls == 2 }
        h.controller.pause()
        await held.release()
        await h.waitUntil { player.queue.count == 2 }
        #expect(player.plays == 1)
        #expect(!h.controller.isPlaying)
    }

    @Test func aFailedPrefetchLeavesTheItemPlayingAndItsEndAsksAgain() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        h.replies = [.failure(IPCError.daemonError("audio could not be prepared", code: .invalidRequest))]
        player.send(.progressed(41))
        await h.waitUntil { h.prepareCalls == 2 && h.replies.isEmpty }
        await Task.yield()
        #expect(h.controller.state == .ready)
        #expect(h.controller.isPlaying)
        player.send(.progressed(45))
        try await Task.sleep(for: .milliseconds(100))
        #expect(h.prepareCalls == 2)
        h.replies = [Harness.reply(Harness.second)]
        player.send(.ended)
        await h.waitUntil { player.queue.count == 1 }
        #expect(h.requests == [Harness.start, Harness.first.toMs, Harness.first.toMs])
    }

    @Test func aPrefetchThatFailsAfterTheItemEndedAsksOnceMore() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        let held = HeldRead()
        h.held = held
        h.replies = [.failure(IPCError.daemonError("audio could not be prepared", code: .invalidRequest)), Harness.reply(Harness.second)]
        player.send(.progressed(41))
        await h.waitUntil { h.prepareCalls == 2 }
        player.send(.ended)
        await held.release()
        await h.waitUntil { player.queue.count == 1 }
        #expect(h.requests == [Harness.start, Harness.first.toMs, Harness.first.toMs])
        #expect(h.controller.state == .ready)
    }

    @Test func aSecondFailedAskFromTheSamePointEndsPlayback() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        let failure: Result<PlaybackRangeReply, any Error> = .failure(IPCError.daemonError("audio could not be prepared", code: .invalidRequest))
        h.replies = [failure, failure]
        player.send(.progressed(41))
        await h.waitUntil { h.prepareCalls == 2 && h.replies.count == 1 }
        await Task.yield()
        player.send(.ended)
        await h.waitUntil { h.controller.state != .ready }
        #expect(h.controller.state == .failed(PlaybackController.couldNotPlay))
        #expect(h.prepareCalls == 3)
    }

    @Test func aSuccessfulAskForgetsAnEarlierFailureFromTheSamePoint() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        let failure: Result<PlaybackRangeReply, any Error> = .failure(IPCError.daemonError("audio could not be prepared", code: .invalidRequest))
        h.replies = [failure]
        player.send(.progressed(41))
        await h.waitUntil { h.prepareCalls == 2 && h.replies.isEmpty }
        await Task.yield()
        h.replies = [Harness.reply(nil, stop: Self.endStop), failure, Harness.reply(Harness.second)]
        player.send(.ended)
        await h.waitUntil { player.queue.count == 1 || h.controller.state != .ready }
        #expect(h.controller.state == .ready)
        #expect(player.queue.count == 1)
        #expect(h.prepareCalls == 5)
    }

    @Test func aPrefetchReplyRefreshesTheRun() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        let grown = PlaybackRun(startMs: Harness.run.startMs, endMs: Harness.run.endMs + 60_000)
        h.replies = [Harness.reply(Harness.second, run: grown)]
        player.send(.progressed(41))
        await h.waitUntil { player.queue.count == 2 }
        #expect(h.controller.run == grown)
    }

    @Test func anEmptyReplyAfterTheLastItemEndedEndsPlayback() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        h.replies = [Harness.reply(nil)]
        player.send(.ended)
        await h.waitUntil { h.controller.state != .ready }
        #expect(h.controller.state == .failed(PlaybackController.couldNotPlay))
        #expect(!h.controller.isPlaying)
        #expect(player.stopped)
    }

    @Test func anEmptyReplyWhileAnItemPlaysLeavesItPlaying() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        h.replies = [Harness.reply(nil)]
        player.send(.progressed(41))
        await h.waitUntil { h.prepareCalls == 2 && h.replies.isEmpty }
        try await Task.sleep(for: .milliseconds(100))
        #expect(h.controller.state == .ready)
        #expect(h.controller.isPlaying)
        #expect(!player.stopped)
    }

    @Test func playAndPauseWhileWaitingForTheNextRangeShowTheIntent() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        let held = HeldRead()
        h.held = held
        h.replies = [Harness.reply(Harness.second)]
        player.send(.progressed(41))
        await h.waitUntil { h.prepareCalls == 2 }
        player.send(.ended)
        h.controller.pause()
        h.controller.play()
        #expect(h.controller.isPlaying)
        h.controller.pause()
        #expect(!h.controller.isPlaying)
        await held.release()
        await h.waitUntil { player.queue.count == 1 }
        #expect(player.plays == 1)
        #expect(h.prepareCalls == 2)
    }

    @Test func anEvictedQueuedItemIsAskedForAgain() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        h.replies = [Harness.reply(Harness.second)]
        player.send(.progressed(41))
        await h.waitUntil { player.queue.count == 2 }
        let queuedId = try #require(player.queue.last?.id)
        h.replies = [Harness.reply(Harness.second)]
        player.send(.failed, from: queuedId)
        #expect(player.removed == [queuedId])
        await h.waitUntil { player.queue.count == 2 }
        #expect(h.requests == [Harness.start, Harness.first.toMs, Harness.first.toMs])
        #expect(h.controller.state == .ready)
        #expect(h.controller.isPlaying)
    }

    @Test func aQueuedFailureWithNoRetryLeftWaitsForTheItemEnd() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        h.replies = [Harness.reply(Harness.second)]
        player.send(.progressed(41))
        await h.waitUntil { player.queue.count == 2 }
        h.replies = [Harness.reply(Harness.second)]
        player.send(.failed, from: try #require(player.queue.last?.id))
        await h.waitUntil { h.prepareCalls == 3 && player.queue.count == 2 }
        let again = try #require(player.queue.last?.id)
        player.send(.failed, from: again)
        try await Task.sleep(for: .milliseconds(100))
        #expect(h.prepareCalls == 3)
        #expect(player.removed.last == again)
        h.replies = [Harness.reply(Harness.second)]
        player.send(.ended)
        await h.waitUntil { player.queue.count == 1 }
        #expect(h.requests == [Harness.start, Harness.first.toMs, Harness.first.toMs, Harness.first.toMs])
    }

    @Test func progressOfTheCurrentItemDoesNotRestoreAQueuedRetry() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        h.replies = [Harness.reply(Harness.second)]
        player.send(.progressed(41))
        await h.waitUntil { player.queue.count == 2 }
        h.replies = [Harness.reply(Harness.second)]
        player.send(.failed, from: try #require(player.queue.last?.id))
        await h.waitUntil { h.prepareCalls == 3 && player.queue.count == 2 }
        player.send(.progressed(43))
        player.send(.failed, from: try #require(player.queue.last?.id))
        try await Task.sleep(for: .milliseconds(100))
        #expect(h.prepareCalls == 3)
    }

    // MARK: Stops (design 5.2, 5.3)

    static let silenceStop = PlaybackStop(kind: .silence, resumeAtMs: Harness.start + 400_000, resumeFound: true)
    static let skipStop = PlaybackStop(kind: .silence, resumeAtMs: Harness.start + 720_000, resumeFound: false)

    @Test func aStopWithARangeIsHeldUntilThatItemEnds() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        h.replies = [Harness.reply(Harness.second, stop: Self.gapStop)]
        player.send(.progressed(41))
        await h.waitUntil { player.queue.count == 2 }
        player.send(.ended)
        #expect(h.controller.state == .ready)
        #expect(h.controller.isPlaying)
        player.send(.progressed(45))
        try await Task.sleep(for: .milliseconds(100))
        #expect(h.prepareCalls == 2)
        player.send(.ended)
        #expect(h.controller.state == .stopped(Self.gapStop))
        #expect(h.controller.positionMs == Harness.second.toMs)
        #expect(!h.controller.isPlaying)
        #expect(player.stopped)
    }

    @Test func aStopWithNoRangeIsHeldUntilTheLastItemEnds() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        h.replies = [Harness.reply(nil, stop: Self.silenceStop)]
        player.send(.progressed(41))
        await h.waitUntil { h.prepareCalls == 2 && h.replies.isEmpty }
        #expect(h.controller.state == .ready)
        player.send(.ended)
        #expect(h.controller.state == .stopped(Self.silenceStop))
        #expect(h.prepareCalls == 2)
    }

    @Test func aFailedQueuedItemDropsItsHeldStop() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        h.replies = [Harness.reply(Harness.second, stop: Self.gapStop)]
        player.send(.progressed(41))
        await h.waitUntil { player.queue.count == 2 }
        h.replies = [Harness.reply(Harness.second)]
        player.send(.failed, from: try #require(player.queue.last?.id))
        await h.waitUntil { h.prepareCalls == 3 && player.queue.count == 2 }
        player.send(.ended)
        h.replies = [Harness.reply(Harness.range(Harness.second.toMs, Harness.second.toMs + 60_000))]
        player.send(.progressed(41))
        await h.waitUntil { player.queue.count == 2 }
        #expect(h.requests.last == Harness.second.toMs)
    }

    @Test func aSeekOutsideTheQueueDropsAHeldStop() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        h.replies = [Harness.reply(Harness.second, stop: Self.gapStop)]
        player.send(.progressed(41))
        await h.waitUntil { player.queue.count == 2 }
        let target = Harness.start + 300_000
        h.replies = [Harness.reply(Harness.range(target, target + 60_000))]
        h.controller.seek(toMs: target)
        await h.waitUntil { h.players.count == 2 && h.controller.state == .ready }
        let next = try #require(h.players.last)
        h.replies = [Harness.reply(Harness.range(target + 60_000, target + 120_000))]
        next.send(.progressed(41))
        await h.waitUntil { next.queue.count == 2 }
        #expect(h.requests.last == target + 60_000)
    }

    @Test func aStopReplyAfterTheLastItemEndedAppliesAtOnce() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        let held = HeldRead()
        h.held = held
        h.replies = [Harness.reply(nil, stop: Self.gapStop)]
        player.send(.progressed(41))
        await h.waitUntil { h.prepareCalls == 2 }
        player.send(.ended)
        await held.release()
        await h.waitUntil { h.controller.state != .ready }
        #expect(h.controller.state == .stopped(Self.gapStop))
    }

    @Test func aFirstReplyWithARangeAndAStopHoldsIt() async throws {
        let h = Harness()
        h.replies = [Harness.reply(Harness.first, stop: Self.gapStop)]
        h.controller.play()
        await h.waitUntil { h.controller.state == .ready }
        let player = try #require(h.players.last)
        player.send(.progressed(45))
        try await Task.sleep(for: .milliseconds(100))
        #expect(h.prepareCalls == 1)
        player.send(.ended)
        #expect(h.controller.state == .stopped(Self.gapStop))
    }

    @Test func continueAtAGapStopPreparesFromResumeAtAndPlays() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        h.replies = [Harness.reply(nil, stop: Self.gapStop)]
        player.send(.progressed(41))
        await h.waitUntil { h.prepareCalls == 2 && h.replies.isEmpty }
        player.send(.ended)
        let later = Harness.range(Harness.start + 900_000, Harness.start + 960_000)
        h.replies = [Harness.reply(later)]
        h.controller.continuePlaying()
        await h.waitUntil { h.controller.state == .ready }
        #expect(h.requests.last == Harness.start + 900_000)
        #expect(h.players.last?.plays == 1)
        #expect(h.controller.isPlaying)
    }

    @Test func skipAheadAtASilenceStopPreparesFromTheScanEnd() async throws {
        let h = Harness()
        h.replies = [Harness.reply(nil, stop: Self.skipStop)]
        h.controller.play()
        await h.waitUntil { h.controller.state != .preparing }
        h.replies = [Harness.reply(nil, stop: Self.skipStop)]
        h.controller.continuePlaying()
        await h.waitUntil { h.prepareCalls == 2 && h.controller.state != .preparing }
        #expect(h.requests == [Harness.start, Harness.start + 720_000])
        #expect(h.controller.state == .stopped(Self.skipStop))
    }

    // MARK: End stop (design 5.3, BR 4)

    static let endStop = PlaybackStop(kind: .end, resumeAtMs: nil, resumeFound: false)

    /// Plays the first range with an `end` stop held behind it, and ends it.
    func endFirstRange(_ h: Harness, secondAsk: Result<PlaybackRangeReply, any Error>) async throws -> FakePlayer {
        h.replies = [Harness.reply(Harness.first, stop: Self.endStop)]
        h.controller.play()
        await h.waitUntil { h.controller.state == .ready }
        let player = try #require(h.players.last)
        h.replies = [secondAsk]
        player.send(.ended)
        return player
    }

    @Test func aHeldEndStopAsksOnceMoreAndPlaysOnWhenTheRunGrew() async throws {
        let h = Harness()
        let player = try await endFirstRange(h, secondAsk: Harness.reply(Harness.second))
        #expect(h.controller.state == .ready)
        await h.waitUntil { player.queue.count == 1 }
        #expect(h.requests == [Harness.start, Harness.first.toMs])
        #expect(h.controller.positionMs == Harness.second.fromMs)
        #expect(player.plays == 2)
    }

    @Test func anEndStopThatArrivesAfterTheLastItemEndedGetsItsReAsk() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        let held = HeldRead()
        h.held = held
        h.replies = [Harness.reply(nil, stop: Self.endStop), Harness.reply(Harness.second)]
        player.send(.progressed(41))
        await h.waitUntil { h.prepareCalls == 2 }
        player.send(.ended)
        await held.release()
        await h.waitUntil { player.queue.count == 1 }
        #expect(h.requests == [Harness.start, Harness.first.toMs, Harness.first.toMs])
        #expect(player.plays == 2)
    }

    @Test func aSeekPastTheAudioThenPlayAsksFromTheSeekTarget() async throws {
        let h = Harness()
        _ = try await h.playToReady()
        let target = Harness.run.endMs + 60_000
        h.replies = [Harness.reply(nil, stop: Self.endStop)]
        h.controller.seek(toMs: target)
        await h.waitUntil { h.controller.state == .stopped(Self.endStop) }
        h.replies = [Harness.reply(nil, stop: Self.endStop)]
        h.controller.play()
        await h.waitUntil { h.prepareCalls == 3 && h.controller.state != .preparing }
        #expect(h.requests == [Harness.start, target, target])
    }

    @Test func aHeldEndStopShowsWhenTheSecondAskAlsoEnds() async throws {
        let h = Harness()
        _ = try await endFirstRange(h, secondAsk: Harness.reply(nil, stop: Self.endStop))
        await h.waitUntil { h.controller.state != .ready }
        #expect(h.controller.state == .stopped(Self.endStop))
        #expect(h.prepareCalls == 2)
        #expect(h.controller.positionMs == Harness.first.toMs)
    }

    @Test func aFailedReAskIsRetriedOnceAndItsEndStopShows() async throws {
        let h = Harness()
        _ = try await endFirstRange(
            h, secondAsk: .failure(IPCError.daemonError("audio could not be prepared", code: .invalidRequest))
        )
        h.replies.append(Harness.reply(nil, stop: Self.endStop))
        await h.waitUntil { h.controller.state != .ready }
        try await Task.sleep(for: .milliseconds(100))
        #expect(h.controller.state == .stopped(Self.endStop))
        #expect(h.requests == [Harness.start, Harness.first.toMs, Harness.first.toMs])
    }

    @Test func continueAtAnEndStopAsksAgainAndPlaysAudioStoredSince() async throws {
        let h = Harness()
        _ = try await endFirstRange(h, secondAsk: Harness.reply(nil, stop: Self.endStop))
        await h.waitUntil { h.controller.state != .ready }
        h.replies = [Harness.reply(Harness.second)]
        h.controller.continuePlaying()
        await h.waitUntil { h.controller.state == .ready }
        #expect(h.requests == [Harness.start, Harness.first.toMs, Harness.first.toMs])
        #expect(h.players.last?.loadedURL == URL(fileURLWithPath: Harness.second.path))
        #expect(h.controller.isPlaying)
    }

    @Test func continueAtAnEndStopWithNothingNewStaysStopped() async throws {
        let h = Harness()
        _ = try await endFirstRange(h, secondAsk: Harness.reply(nil, stop: Self.endStop))
        await h.waitUntil { h.controller.state != .ready }
        h.replies = [Harness.reply(nil, stop: Self.endStop)]
        h.controller.continuePlaying()
        await h.waitUntil { h.prepareCalls == 3 && h.controller.state != .preparing }
        #expect(h.controller.state == .stopped(Self.endStop))
        #expect(!h.controller.isPlaying)
    }

    // MARK: Seek (design 5.2, BR 5)

    func playWithSecondQueued(_ h: Harness) async throws -> FakePlayer {
        let player = try await h.playToReady()
        h.replies = [Harness.reply(Harness.second)]
        player.send(.progressed(41))
        await h.waitUntil { player.queue.count == 2 }
        return player
    }

    @Test func aSeekInsideTheCurrentItemSeeksThePlayer() async throws {
        let h = Harness()
        let player = try await playWithSecondQueued(h)
        h.controller.seek(toMs: Harness.start + 10_000)
        #expect(player.seeks == [10])
        #expect(player.queue.count == 2)
        #expect(h.prepareCalls == 2)
    }

    @Test func aSeekInsideTheCurrentItemKeepsAPendingPrefetch() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        let held = HeldRead()
        h.held = held
        h.replies = [Harness.reply(Harness.second)]
        player.send(.progressed(41))
        await h.waitUntil { h.prepareCalls == 2 }
        h.controller.seek(toMs: Harness.start + 45_000)
        await held.release()
        await h.waitUntil { player.queue.count == 2 }
        #expect(player.seeks == [45])
        #expect(h.players.count == 1)
    }

    @Test func aPrefetchAfterASeekIntoItemTwoLandsAndItemOneStaysSilent() async throws {
        let h = Harness()
        let player = try await playWithSecondQueued(h)
        let firstId = try #require(player.currentId)
        h.controller.seek(toMs: Harness.second.fromMs + 30_000)
        let held = HeldRead()
        h.held = held
        let third = Harness.range(Harness.second.toMs, Harness.second.toMs + 60_000)
        h.replies = [Harness.reply(third)]
        player.send(.progressed(41))
        await h.waitUntil { h.prepareCalls == 3 }
        #expect(h.requests.last == Harness.second.toMs)
        player.send(.progressed(5), from: firstId)
        player.send(.ended, from: firstId)
        #expect(h.controller.positionMs == Harness.second.fromMs + 41_000)
        await held.release()
        await h.waitUntil { player.queue.count == 2 }
        #expect(player.queue.last?.url == URL(fileURLWithPath: third.path))
        player.send(.progressed(3), from: firstId)
        #expect(h.controller.positionMs == Harness.second.fromMs + 41_000)
    }

    @Test func aSeekIntoItemTwoAfterThePlayerMovedOnSeeksItemTwo() async throws {
        let h = Harness()
        let player = try await playWithSecondQueued(h)
        let firstId = try #require(player.currentId)
        player.finishSilently()
        h.controller.seek(toMs: Harness.second.fromMs + 15_000)
        #expect(player.advances == 0)
        #expect(player.seeks == [15])
        #expect(player.queue.count == 1)
        player.send(.ended, from: firstId)
        #expect(h.controller.positionMs == Harness.second.fromMs + 15_000)
        #expect(h.controller.state == .ready)
    }

    @Test func aSeekInsideTheQueueRestoresTheRetry() async throws {
        let h = Harness()
        let first = try await h.playToReady()
        first.send(.progressed(7))
        let second = try await failAndRecover(h, first)
        h.controller.seek(toMs: Harness.start + 20_000)
        _ = try await failAndRecover(h, second, count: 3)
        #expect(h.controller.state == .ready)
        #expect(h.prepareCalls == 3)
    }

    @Test func aSeekIntoItemTwoAdvancesThenSeeks() async throws {
        let h = Harness()
        let player = try await playWithSecondQueued(h)
        h.controller.seek(toMs: Harness.second.fromMs + 15_000)
        #expect(player.advances == 1)
        #expect(player.seeks == [15])
        #expect(h.controller.positionMs == Harness.second.fromMs + 15_000)
        #expect(h.prepareCalls == 2)
        player.send(.progressed(16))
        #expect(h.controller.positionMs == Harness.second.fromMs + 16_000)
    }

    @Test func aSeekPastTheQueuePreparesTheTarget() async throws {
        let h = Harness()
        let player = try await playWithSecondQueued(h)
        let target = Harness.start + 300_000
        h.replies = [Harness.reply(Harness.range(target, target + 60_000))]
        h.controller.seek(toMs: target)
        await h.waitUntil { h.players.count == 2 && h.controller.state == .ready }
        #expect(player.stopped)
        #expect(h.requests.last == target)
        #expect(h.controller.positionMs == target)
        #expect(h.controller.isPlaying)
    }

    @Test func aSeekBeforeTheMatchedSegmentPreparesTheTarget() async throws {
        let h = Harness()
        _ = try await h.playToReady()
        let target = Harness.run.startMs + 5_000
        h.replies = [Harness.reply(Harness.range(target, target + 60_000))]
        h.controller.seek(toMs: target)
        await h.waitUntil { h.players.count == 2 && h.controller.state == .ready }
        #expect(h.requests == [Harness.start, target])
        #expect(h.controller.positionMs == target)
    }

    @Test func aPrefetchReplyThatLandsAfterASeekIsDropped() async throws {
        let h = Harness()
        let first = try await h.playToReady()
        let target = Harness.start + 300_000
        let targetRange = Harness.range(target, target + 60_000)
        let prefetchHold = HeldRead()
        let seekHold = HeldRead()
        h.heldByFrom = [Harness.second.fromMs: prefetchHold, target: seekHold]
        h.repliesByFrom = [
            Harness.second.fromMs: Harness.reply(Harness.second),
            target: Harness.reply(targetRange),
        ]
        first.send(.progressed(41))
        await h.waitUntil { h.prepareCalls == 2 }
        h.controller.seek(toMs: target)
        await h.waitUntil { h.prepareCalls == 3 }
        await seekHold.release()
        await h.waitUntil { h.players.count == 2 && h.controller.state == .ready }
        await prefetchHold.release()
        await h.waitUntil { h.repliesByFrom.isEmpty }
        try await Task.sleep(for: .milliseconds(100))
        let second = try #require(h.players.last)
        #expect(second.queue.map(\.url) == [URL(fileURLWithPath: targetRange.path)])
        #expect(h.controller.positionMs == target)
    }

    @Test func aSeekAtAStopPreparesTheTargetWithoutPlaying() async throws {
        let h = Harness()
        h.replies = [Harness.reply(nil, stop: Self.gapStop)]
        h.controller.play()
        await h.waitUntil { h.controller.state != .preparing }
        let target = Harness.start - 30_000
        h.replies = [Harness.reply(Harness.range(target, target + 60_000))]
        h.controller.seek(toMs: target)
        await h.waitUntil { h.controller.state == .ready }
        #expect(h.requests.last == target)
        #expect(h.players.last?.plays == 0)
        #expect(!h.controller.isPlaying)
    }

    // MARK: Recovery

    static let otherFile = PlaybackRange(path: "/c/r-other.wav", fromMs: Harness.start + 7_000, toMs: Harness.start + 67_000, segments: nil)

    /// Fails `player` with a range reply queued and waits for player number
    /// `count` to be ready. With no `range`, the reply starts at the play head.
    func failAndRecover(
        _ h: Harness, _ player: FakePlayer, range: PlaybackRange? = nil, count: Int = 2
    ) async throws -> FakePlayer {
        let at = h.controller.positionMs
        h.replies = [Harness.reply(range ?? Harness.range(at, at + 60_000))]
        player.send(.failed)
        await h.waitUntil { h.players.count == count && h.controller.state == .ready }
        return try #require(h.players.last)
    }

    @Test func anEvictedFileIsPreparedAgainAtTheClockPosition() async throws {
        let h = Harness()
        let first = try await h.playToReady()
        first.send(.progressed(7))
        let second = try await failAndRecover(h, first)
        #expect(h.requests.last == Harness.start + 7_000)
        #expect(second.seeks.isEmpty)
        #expect(second.plays == 1)
        #expect(h.controller.state == .ready)
    }

    @Test func aRecoveryWithNoAudioLeftAppliesItsStop() async throws {
        let h = Harness()
        let first = try await h.playToReady()
        let end = PlaybackStop(kind: .end, resumeAtMs: nil, resumeFound: false)
        h.replies = [Harness.reply(nil, stop: end, run: nil)]
        first.send(.failed)
        await h.waitUntil { h.controller.state != .preparing && h.controller.state != .ready }
        #expect(h.controller.state == .stopped(end))
    }

    @Test func aWipedCacheIsPreparedAgain() async throws {
        let h = Harness()
        let first = try await h.playToReady()
        first.send(.progressed(7))
        let second = try await failAndRecover(h, first, range: Self.otherFile)
        #expect(second.loadedURL == URL(fileURLWithPath: Self.otherFile.path))
        #expect(second.seeks.isEmpty)
        #expect(second.plays == 1)
    }

    @Test func anUnlinkedFileIsPreparedAgain() async throws {
        let h = Harness()
        let first = try await h.playToReady()
        first.send(.ready)
        let second = try await failAndRecover(h, first)
        #expect(h.requests.last == Harness.start)
        #expect(second.loadedURL == URL(fileURLWithPath: Harness.first.path))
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
        #expect(second.loadedURL == URL(fileURLWithPath: Harness.range(Harness.start + 5_000, Harness.start + 65_000).path))
        second.send(.ready)
        second.send(.progressed(0.4))
        second.send(.failed)
        #expect(h.controller.state == .failed(PlaybackController.couldNotPlay))
    }

    @Test func oneSecondOfProgressRestoresTheRetry() async throws {
        let h = Harness()
        let first = try await h.playToReady()
        first.send(.progressed(5))
        let second = try await failAndRecover(h, first)
        second.send(.progressed(1.1))
        _ = try await failAndRecover(h, second, count: 3)
        #expect(h.players.count == 3)
        #expect(h.controller.state == .ready)
    }

    @Test func twoSignalsForOneFailureStartOneRecovery() async throws {
        let h = Harness()
        let first = try await h.playToReady()
        h.replies = [Harness.reply(Harness.first)]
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
        first.send(.progressed(29), from: 1)
        first.send(.ended, from: 1)
        #expect(h.controller.positionMs == Harness.start + 7_000)
        #expect(h.controller.isPlaying)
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

    // MARK: Failed state

    static let failure: Result<PlaybackRangeReply, any Error> = .failure(
        IPCError.daemonError("audio could not be prepared", code: .invalidRequest)
    )

    /// Plays the first range, then seeks to a target whose prepare fails.
    func failASeek(_ h: Harness, to target: Int64) async throws {
        _ = try await h.playToReady()
        h.replies = [Self.failure]
        h.controller.seek(toMs: target)
        await h.waitUntil { h.controller.state != .preparing }
    }

    @Test func aFailedSeekKeepsTheBarAndPlayRetriesFromThePlayHead() async throws {
        let h = Harness()
        let target = Harness.start + 200_000
        try await failASeek(h, to: target)
        #expect(!h.controller.foundNoAudio)
        #expect(h.controller.state.errorText == PlaybackController.couldNotPlay)
        #expect(!h.controller.isPlaying)
        #expect(h.controller.positionMs == target)
        h.replies = [Harness.reply(Harness.range(target, target + 60_000))]
        h.controller.play()
        await h.waitUntil { h.controller.state == .ready }
        #expect(h.requests == [Harness.start, target, target])
        #expect(h.controller.state.errorText == nil)
        #expect(h.controller.isPlaying)
        #expect(h.players.last?.plays == 1)
    }

    @Test func aFailedContinueRetriesFromTheResumeTime() async throws {
        let h = Harness()
        h.replies = [Harness.reply(nil, stop: Self.gapStop)]
        h.controller.play()
        await h.waitUntil { h.controller.state == .stopped(Self.gapStop) }
        let resumeAt = try #require(Self.gapStop.resumeAtMs)
        h.replies = [Self.failure]
        h.controller.continuePlaying()
        await h.waitUntil { h.controller.state.errorText != nil }
        #expect(!h.controller.foundNoAudio)
        h.replies = [Harness.reply(Harness.range(resumeAt, resumeAt + 60_000))]
        h.controller.continuePlaying()
        await h.waitUntil { h.controller.state == .ready }
        #expect(h.requests == [Harness.start, resumeAt, resumeAt])
        #expect(h.controller.isPlaying)
    }

    @Test func aSeekAfterAFailurePreparesTheNewTargetWithoutPlaying() async throws {
        let h = Harness()
        try await failASeek(h, to: Harness.start + 200_000)
        #expect(h.controller.canSeek)
        h.replies = [Harness.reply(Harness.first)]
        h.controller.seek(toMs: Harness.start)
        await h.waitUntil { h.controller.state == .ready }
        #expect(h.requests.last == Harness.start)
        #expect(!h.controller.isPlaying)
        #expect(h.players.last?.plays == 0)
    }

    @Test func aFailureBeforeAnyReplyShowsTheBarWithNothingToSeek() async {
        let h = Harness()
        h.replies = [Self.failure]
        h.controller.play()
        await h.waitUntil { h.controller.state.errorText != nil }
        #expect(!h.controller.foundNoAudio)
        #expect(!h.controller.canSeek)
    }

    /// The re-fetched range is under 20 s long, so the next ask starts before
    /// the retry comes back at 1 s.
    @Test func aReplyFromBeforeAFailureLeavesItFailed() async throws {
        let h = Harness()
        let first = try await h.playToReady()
        h.replies = [Harness.reply(Harness.second)]
        first.send(.progressed(41))
        await h.waitUntil { first.queue.count == 2 }
        h.replies = [Harness.reply(Harness.range(Harness.start + 41_000, Harness.start + 60_000))]
        first.send(.failed)
        await h.waitUntil { h.players.count == 2 && h.controller.state == .ready }
        let second = try #require(h.players.last)
        let hold = HeldRead()
        h.heldByFrom = [Harness.second.fromMs: hold]
        h.repliesByFrom = [Harness.second.fromMs: Harness.reply(nil, stop: Self.gapStop)]
        second.send(.progressed(0.2))
        await h.waitUntil { h.prepareCalls == 4 }
        second.send(.failed)
        #expect(h.controller.state.errorText != nil)
        await hold.release()
        await h.waitUntil { h.repliesByFrom.isEmpty }
        try await Task.sleep(for: .milliseconds(100))
        #expect(h.controller.state == .failed(PlaybackController.couldNotPlay))
    }

    // MARK: Following a clock

    @Test func aLoadStaysPausedUntilPlay() async throws {
        let h = Harness()
        let target = Harness.start + 900_000
        h.replies = [Harness.reply(Harness.range(target, target + 60_000))]
        h.controller.load(at: target)
        await h.waitUntil { h.controller.state == .ready }
        let player = try #require(h.players.last)
        #expect(h.requests == [target])
        #expect(player.plays == 0)
        h.controller.play()
        #expect(player.plays == 1)
        #expect(h.prepareCalls == 1)
    }

    @Test func aLoadReplacesOneStillPreparing() async throws {
        let h = Harness()
        let hold = HeldRead()
        h.heldByFrom = [Harness.start: hold]
        h.repliesByFrom = [
            Harness.start: Harness.reply(Harness.first), Harness.second.fromMs: Harness.reply(Harness.second),
        ]
        h.controller.play()
        await h.waitUntil { h.prepareCalls == 1 }
        h.controller.load(at: Harness.second.fromMs)
        await h.waitUntil { h.controller.state == .ready }
        await releaseAndSettle(h, hold)
        #expect(h.players.count == 1)
        #expect(h.players.last?.loadedURL == URL(fileURLWithPath: Harness.second.path))
        #expect(!h.controller.isPlaying)
    }

    @Test func soundThatLoadsLateJoinsTheClock() async throws {
        let h = Harness()
        h.clockMs = Harness.start + 8_000
        let player = try await h.playToReady()
        #expect(player.seeks == [8])
        #expect(player.plays == 1)
        #expect(h.controller.positionMs == Harness.start + 8_000)
    }

    @Test func aRangeThatLandsAfterTheQueueEmptiedJoinsTheClock() async throws {
        let h = Harness()
        h.clockMs = Harness.start
        let player = try await h.playToReady()
        let held = HeldRead()
        h.held = held
        h.replies = [Harness.reply(Harness.second)]
        player.send(.progressed(41))
        await h.waitUntil { h.prepareCalls == 2 }
        player.send(.ended)
        h.clockMs = Harness.second.fromMs + 5_000
        await held.release()
        await h.waitUntil { player.plays == 2 }
        #expect(player.seeks == [5])
        #expect(h.controller.positionMs == Harness.second.fromMs + 5_000)
    }

    @Test func playAfterALoadJoinsTheClock() async throws {
        let h = Harness()
        h.clockMs = Harness.start
        h.replies = [Harness.reply(Harness.first)]
        h.controller.load(at: Harness.start)
        await h.waitUntil { h.controller.state == .ready }
        let player = try #require(h.players.last)
        h.clockMs = Harness.start + 5_000
        h.controller.play()
        #expect(player.seeks == [5])
        #expect(player.plays == 1)
        #expect(h.controller.positionMs == Harness.start + 5_000)
    }

    @Test(arguments: [(30_000, 30.0), (10_000, 10), (0, 0), (-1_000, 0)] as [(Int64, Double)])
    func playAfterAPauseJoinsTheClock(clock: Int64, seek: Double) async throws {
        let h = Harness()
        h.clockMs = Harness.start
        let player = try await h.playToReady()
        player.send(.progressed(20))
        h.controller.pause()
        h.clockMs = Harness.start + clock
        h.controller.play()
        #expect(player.seeks == [seek])
        #expect(player.plays == 2)
        #expect(h.controller.positionMs == Harness.start + Int64(seek * 1000))
        #expect(h.prepareCalls == 1)
    }

    @Test func aJoinDoesNotRestoreTheRetry() async throws {
        let h = Harness()
        h.clockMs = Harness.start
        let first = try await h.playToReady()
        h.clockMs = Harness.start + 2_000
        let second = try await failAndRecover(h, first)
        #expect(second.seeks == [2])
        second.send(.progressed(2))
        second.send(.failed)
        #expect(h.controller.state == .failed(PlaybackController.couldNotPlay))
        #expect(h.prepareCalls == 2)
    }

    @Test func aJoinAtTheRangesStartDoesNotRestoreTheRetry() async throws {
        let h = Harness()
        h.clockMs = Harness.start
        let first = try await h.playToReady()
        h.clockMs = Harness.start + 70_000
        let later = Harness.range(Harness.start + 70_000, Harness.start + 130_000)
        h.replies = [Harness.reply(Harness.first), Harness.reply(later)]
        first.send(.failed)
        await h.waitUntil { h.prepareCalls == 3 && h.controller.state == .ready }
        let third = try #require(h.players.last)
        third.send(.progressed(0))
        third.send(.failed)
        #expect(h.controller.state == .failed(PlaybackController.couldNotPlay))
        #expect(h.prepareCalls == 3)
    }

    @Test func oneSecondPlayedAfterAJoinRestoresTheRetry() async throws {
        let h = Harness()
        h.clockMs = Harness.start
        let first = try await h.playToReady()
        h.clockMs = Harness.start + 2_000
        let second = try await failAndRecover(h, first)
        second.send(.progressed(3))
        _ = try await failAndRecover(h, second, count: 3)
        #expect(h.prepareCalls == 3)
    }

    @Test func aJoinDoesNotRestoreAQueuedRetry() async throws {
        let h = Harness()
        h.clockMs = Harness.start
        let player = try await h.playToReady()
        h.replies = [Harness.reply(Harness.second)]
        player.send(.progressed(41))
        await h.waitUntil { player.queue.count == 2 }
        h.replies = [Harness.reply(Harness.second)]
        player.send(.failed, from: try #require(player.queue.last?.id))
        await h.waitUntil { h.prepareCalls == 3 && player.queue.count == 2 }
        h.controller.pause()
        h.clockMs = Harness.start + 43_000
        h.controller.play()
        player.send(.progressed(45))
        player.send(.failed, from: try #require(player.queue.last?.id))
        try await Task.sleep(for: .milliseconds(100))
        #expect(h.prepareCalls == 3)
    }

    @Test(arguments: [60_000, 70_000] as [Int64])
    func aRangeTheClockHasPassedIsAskedForAgainAtTheClock(clock: Int64) async throws {
        let h = Harness()
        let target = Harness.start + clock
        h.clockMs = target
        h.replies = [
            Harness.reply(Harness.first, stop: Self.gapStop),
            Harness.reply(Harness.range(target, target + 60_000)),
        ]
        h.controller.play()
        await h.waitUntil { h.controller.isPlaying }
        #expect(h.requests == [Harness.start, target])
        #expect(h.players.first?.plays == 0)
        #expect(h.controller.positionMs == target)
    }

    @Test func aTranscriptWindowStartsARangeAtItsBeginning() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        #expect(player.seeks.isEmpty)
    }

    // MARK: Teardown

    /// Releases `held`, waits until its prepare has taken the queued reply,
    /// and gives the reply's main-actor work one more turn.
    func releaseAndSettle(_ h: Harness, _ held: HeldRead) async {
        await held.release()
        await h.waitUntil { h.replies.isEmpty && h.repliesByFrom.isEmpty }
        await Task.yield()
    }

    @Test func closingDuringTheFirstPrepareBuildsNoPlayer() async {
        let h = Harness()
        let held = HeldRead()
        h.held = held
        h.replies = [Harness.reply(Harness.first)]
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
        h.replies = [Harness.reply(Harness.first)]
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
        h.replies = [Harness.reply(Harness.first)]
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

    @Test func aPlayInterruptedByAConnectionLossLeavesIdle() async {
        let h = Harness()
        h.replies = [.failure(IPCError.connectionClosed)]
        h.controller.play()
        await h.waitUntil { h.prepareCalls == 1 && h.controller.state != .preparing }
        #expect(h.controller.state == .idle)
    }

    @Test func aPausedLoadMakesItsRangeCurrent() async {
        let h = Harness()
        h.replies = [Harness.reply(Harness.first)]
        h.controller.load(at: Harness.start)
        await h.waitUntil { h.controller.state == .ready }
        #expect(h.controller.currentRange == Harness.first)
        #expect(!h.controller.isPlaying)
    }

    @Test func aPausedSeekOutsideTheQueueMakesItsRangeCurrent() async throws {
        let h = Harness()
        _ = try await h.playToReady()
        h.controller.pause()
        let far = Harness.range(Harness.start + 300_000, Harness.start + 360_000)
        h.replies = [Harness.reply(far)]
        h.controller.seek(toMs: far.fromMs)
        await h.waitUntil { h.controller.currentRange == far }
        #expect(!h.controller.isPlaying)
    }

    @Test func aPrefetchedRangeIsNotCurrentUntilItPlays() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        h.replies = [Harness.reply(Harness.second)]
        player.send(.progressed(41))
        await h.waitUntil { player.queue.count == 2 }
        #expect(h.controller.currentRange == Harness.first)
        player.send(.ended)
        #expect(h.controller.currentRange == Harness.second)
    }

    @Test func aSeekIntoTheSecondItemMakesItCurrent() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        h.replies = [Harness.reply(Harness.second)]
        player.send(.progressed(41))
        await h.waitUntil { player.queue.count == 2 }
        h.controller.seek(toMs: Harness.second.fromMs + 5_000)
        #expect(h.controller.currentRange == Harness.second)
    }

    @Test func aStopClearsTheCurrentRange() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        h.replies = [Harness.reply(nil, stop: PlaybackStop(kind: .gap, resumeAtMs: nil, resumeFound: false))]
        player.send(.progressed(41))
        await h.waitUntil { h.prepareCalls == 2 }
        player.send(.ended)
        await h.waitUntil { if case .stopped = h.controller.state { true } else { false } }
        #expect(h.controller.currentRange == nil)
    }

    @Test func anItemEndingBeforeTheNextRangeClearsTheCurrentRange() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        let hold = HeldRead()
        h.held = hold
        h.replies = [Harness.reply(Harness.second)]
        player.send(.progressed(41))
        await h.waitUntil { h.prepareCalls == 2 }
        player.send(.ended)
        #expect(h.controller.currentRange == nil)
        await hold.release()
        await h.waitUntil { h.controller.currentRange == Harness.second }
    }

    @Test func playAndAnAllowedSeekCountAsUserActions() async throws {
        let h = Harness()
        #expect(h.controller.userActions == 0)
        h.controller.seek(toMs: Harness.start + 1_000)
        #expect(h.controller.userActions == 0)
        _ = try await h.playToReady()
        #expect(h.controller.userActions == 1)
        h.controller.seek(toMs: Harness.start + 2_000)
        #expect(h.controller.userActions == 2)
        h.controller.pause()
        h.controller.continuePlaying()
        #expect(h.controller.userActions == 3)
    }
}

@Suite("Queue player seeks", .watchdog)
@MainActor
struct AVQueuePlaybackTests {
    @MainActor
    final class Reports { var times: [Double] = []; var ready = false }

    /// The player stays paused, so the test makes no sound.
    @Test func aSeekReportsOnlyTheExactTimeItLandsOn() async throws {
        let url = FileManager.default.temporaryDirectory.appendingPathComponent("seek-\(UUID()).wav")
        defer { try? FileManager.default.removeItem(at: url) }
        let format = try #require(AVAudioFormat(standardFormatWithSampleRate: 48_000, channels: 1))
        let buffer = try #require(AVAudioPCMBuffer(pcmFormat: format, frameCapacity: 480_000))
        buffer.frameLength = 480_000
        try AVAudioFile(forWriting: url, settings: format.settings).write(from: buffer)

        let player = AVQueuePlayback()
        let reports = Reports()
        player.enqueue(id: 1, url: url) { _, event in
            if case .progressed(let time) = event { reports.times.append(time) }
            if event == .ready { reports.ready = true }
        }
        #expect(await waitUntil { reports.ready })
        reports.times = []
        player.seek(id: 1, to: 7.5)
        player.seek(id: 1, to: 3.217)
        player.reportProgress()
        #expect(reports.times.isEmpty)
        _ = await waitUntil { !reports.times.isEmpty }
        #expect(reports.times.allSatisfy { abs($0 - 3.217) < 0.001 })
        #expect(!reports.times.isEmpty)
        player.stop()
    }
}
