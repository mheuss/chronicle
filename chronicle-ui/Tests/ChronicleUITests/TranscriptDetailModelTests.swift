import Testing

@testable import ChronicleUI

@Suite("Transcript window model", .watchdog)
struct TranscriptDetailModelTests {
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

    @Test("source labels name mic and system and pass anything else through")
    func sourceLabels() {
        #expect(SourceLabel.of("mic") == "Mic")
        #expect(SourceLabel.of("system") == "System")
        #expect(SourceLabel.of("bluetooth") == "bluetooth")
    }
}
