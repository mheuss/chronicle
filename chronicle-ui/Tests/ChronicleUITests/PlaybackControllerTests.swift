import Foundation
import Testing
@testable import ChronicleUI

@MainActor
final class FakePlayer: AudioPlaying {
    var loadedURL: URL?
    var plays = 0
    var pauses = 0
    var seeks: [Double] = []
    var stopped = false
    private var events: (@MainActor (PlayerEvent) -> Void)?

    func load(url: URL, events: @escaping @MainActor (PlayerEvent) -> Void) {
        loadedURL = url
        self.events = events
    }
    func play() { plays += 1 }
    func pause() { pauses += 1 }
    func seek(to seconds: Double) { seeks.append(seconds) }
    func stop() { stopped = true }
    func send(_ event: PlayerEvent) { events?(event) }
}

@MainActor
final class Harness {
    let ref = TranscriptRef(id: 3, startTimestampMs: 1_700_000_000_000)
    var replies: [Result<Playback?, any Error>] = []
    var prepareCalls = 0
    var players: [FakePlayer] = []
    lazy var controller = PlaybackController(
        ref: ref,
        prepare: { [weak self] _ in
            guard let self else { throw CancellationError() }
            prepareCalls += 1
            guard !replies.isEmpty else {
                Issue.record("no reply queued")
                throw CancellationError()
            }
            return try replies.removeFirst().get()
        },
        makePlayer: { [weak self] in
            let player = FakePlayer()
            self?.players.append(player)
            return player
        }
    )
    static let file = Playback(path: "/c/3-1700000000000.wav", startOffsetMs: 0, durationMs: 30_000)

    /// Yields until `condition` holds, or records a failure after `timeout`.
    func waitUntil(
        _ condition: @MainActor () -> Bool,
        timeout: Duration = .seconds(2),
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
