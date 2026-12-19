import Foundation
import Testing

@testable import ChronicleUI

@Suite("Transcript detail model", .watchdog)
struct TranscriptDetailModelTests {
    @Test("a clock label reads the time of day")
    func clockTimeReadsTheTimeOfDay() throws {
        let utc = try #require(TimeZone(identifier: "UTC"))
        let text = PlaybackTime.clockTime(1_700_000_000_000, timeZone: utc, locale: Locale(identifier: "en_US"))
        #expect(text.contains("10:13:20"))
        let gb = PlaybackTime.clockTime(1_700_000_000_000 + 12 * 3_600_000, timeZone: utc, locale: Locale(identifier: "en_GB"))
        #expect(gb.contains("22:13:20"))
    }

    @Test("each stop kind has its own notice")
    func stopNoticeText() {
        #expect(StopNotice.text(.gap) == "Recording paused here")
        #expect(StopNotice.text(.silence) == "Nothing to hear for a while")
        #expect(StopNotice.text(.end) == "End of recording")
    }

    @Test("gap and silence stops offer Continue, an unfound resume offers Skip ahead, an end offers neither")
    func stopNoticeAction() {
        let clock: (Int64) -> String = { "t\($0)" }
        let gap = PlaybackStop(kind: .gap, resumeAtMs: 5, resumeFound: true)
        let silence = PlaybackStop(kind: .silence, resumeAtMs: 5, resumeFound: true)
        let skip = PlaybackStop(kind: .silence, resumeAtMs: 5, resumeFound: false)
        let end = PlaybackStop(kind: .end, resumeAtMs: nil, resumeFound: false)
        let noScanEnd = PlaybackStop(kind: .silence, resumeAtMs: nil, resumeFound: false)
        #expect(StopNotice.action(gap, clockTime: clock) == "Continue at t5")
        #expect(StopNotice.action(silence, clockTime: clock) == "Continue at t5")
        #expect(StopNotice.action(skip, clockTime: clock) == "Skip ahead")
        #expect(StopNotice.action(noScanEnd, clockTime: clock) == nil)
        #expect(StopNotice.action(end, clockTime: clock) == nil)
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
