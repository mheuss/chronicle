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

    @Test("source labels name mic and system and pass anything else through")
    func sourceLabels() {
        #expect(SourceLabel.of("mic") == "Mic")
        #expect(SourceLabel.of("system") == "System")
        #expect(SourceLabel.of("bluetooth") == "bluetooth")
    }
}
