import Testing

@testable import ChronicleUI

@Suite("Transcript detail model", .watchdog)
struct TranscriptDetailModelTests {
    @Test("playback time reads as minutes and seconds, and as elapsed of total")
    func playbackTimeText() {
        #expect(PlaybackTime.clock(0) == "0:00")
        #expect(PlaybackTime.clock(65.9) == "1:05")
        #expect(PlaybackTime.spoken(elapsed: 5, total: 30) == "5 seconds of 30 seconds")
        #expect(PlaybackTime.spoken(elapsed: 1, total: 1) == "1 second of 1 second")
    }

    @Test("an autoplay request is taken once")
    @MainActor
    func autoplayRequestIsSingleUse() {
        let requests = AutoplayRequests()
        let ref = TranscriptRef(id: 3, startTimestampMs: 1)
        #expect(!requests.take(ref))
        requests.request(ref)
        #expect(requests.take(ref))
        #expect(!requests.take(ref))
    }

    @Test("leaving the loaded transcript pauses playback")
    @MainActor
    func leavingLoadedPauses() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        TranscriptLoadState.pauseOnLeavingLoaded(from: .loaded(segment()), to: .loading, h.controller)
        #expect(player.pauses == 1)
        #expect(!h.controller.isPlaying)
        #expect(h.controller.state == .ready)
    }

    @Test("coming back to the loaded transcript does not resume playback")
    @MainActor
    func returningToLoadedDoesNotResume() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        TranscriptLoadState.pauseOnLeavingLoaded(from: .loaded(segment()), to: .loading, h.controller)
        TranscriptLoadState.pauseOnLeavingLoaded(from: .loading, to: .loaded(segment()), h.controller)
        #expect(player.plays == 1)
        #expect(!h.controller.isPlaying)
    }

    @Test("a change between other states leaves playback alone")
    @MainActor
    func otherChangesLeavePlaybackAlone() async throws {
        let h = Harness()
        let player = try await h.playToReady()
        TranscriptLoadState.pauseOnLeavingLoaded(from: .loading, to: .removed, h.controller)
        TranscriptLoadState.pauseOnLeavingLoaded(
            from: .loaded(segment()), to: .loaded(segment(id: 4)), h.controller
        )
        #expect(player.pauses == 0)
        #expect(h.controller.isPlaying)
    }

    @Test("the scrubber spans the run, and widens to hold a play head past a capped edge")
    func scrubberBounds() {
        let run = PlaybackRun(startMs: 1_000, endMs: 9_000)
        #expect(PlaybackTime.bounds(run: run, positionMs: 5_000) == 1_000...9_000)
        #expect(PlaybackTime.bounds(run: run, positionMs: 9_500) == 1_000...9_500)
        #expect(PlaybackTime.bounds(run: nil, positionMs: 5_000) == 5_000...5_001)
    }

    @Test("a time that is not a finite number reads as zero")
    func playbackTimeNotFinite() {
        #expect(PlaybackTime.clock(.nan) == "0:00")
        #expect(PlaybackTime.clock(.infinity) == "0:00")
        #expect(PlaybackTime.spoken(elapsed: .nan, total: 30) == "0 seconds of 30 seconds")
    }

    private func segment(
        id: Int64 = 3,
        start: Int64 = 1_700_000_000_000,
        transcript: String? = "hello",
        transcribed: Bool = true
    ) -> AudioSegmentDetail {
        AudioSegmentDetail(
            id: id, startTimestampMs: start, endTimestampMs: start + 30_000,
            source: "mic", transcript: transcript, transcribed: transcribed
        )
    }

    @Test("a ref matches only the same id and start time")
    func refMatches() {
        let ref = TranscriptRef(id: 3, startTimestampMs: 1_700_000_000_000)
        #expect(ref.matches(segment()))
        #expect(!ref.matches(segment(start: 1_800_000_000_000)))
        #expect(!ref.matches(segment(id: 4)))
    }

    @Test("the body follows the transcript and the transcribed flag")
    func bodies() {
        #expect(TranscriptBody.of(segment(transcript: "hello", transcribed: true)) == .text("hello"))
        #expect(TranscriptBody.of(segment(transcript: "hello", transcribed: false)) == .text("hello"))
        #expect(TranscriptBody.of(segment(transcript: nil, transcribed: false)) == .notTranscribed)
        #expect(TranscriptBody.of(segment(transcript: nil, transcribed: true)) == .noSpeech)
    }

    @Test("a fetch result picks the next load state")
    func loadStateAfterFetch() {
        let ref = TranscriptRef(id: 3, startTimestampMs: 1_700_000_000_000)
        #expect(TranscriptLoadState.after(.success(segment()), for: ref) == .loaded(segment()))
        #expect(TranscriptLoadState.after(.success(nil), for: ref) == .removed)
        #expect(TranscriptLoadState.after(.success(segment(start: 1_800_000_000_000)), for: ref) == .removed)
        #expect(TranscriptLoadState.after(.failure(IPCError.connectionClosed), for: ref) == nil)
        #expect(
            TranscriptLoadState.after(
                .failure(IPCError.daemonError("invalid request", code: .invalidRequest)), for: ref
            ) == .error("Daemon error: invalid request")
        )
    }

    @Test("a resend stops after two timeouts, and a first fetch never does")
    func resendsStopAfterTwoTimeouts() {
        #expect(TranscriptLoadState.shouldFetch(isFirst: false, timeouts: 1))
        #expect(!TranscriptLoadState.shouldFetch(isFirst: false, timeouts: 2))
        #expect(TranscriptLoadState.shouldFetch(isFirst: true, timeouts: 2))
    }

    @Test("source labels name mic and system and pass anything else through")
    func sourceLabels() {
        #expect(SourceLabel.of("mic") == "Mic")
        #expect(SourceLabel.of("system") == "System")
        #expect(SourceLabel.of("bluetooth") == "bluetooth")
    }
}
