import Foundation

/// The transcript window's value: a row id plus the recording's start time.
struct TranscriptRef: Codable, Hashable, Sendable {
    let id: Int64
    let startTimestampMs: Int64

    /// `false` when the row id now belongs to another recording.
    func matches(_ segment: AudioSegmentDetail) -> Bool {
        segment.id == id && segment.startTimestampMs == startTimestampMs
    }
}

/// What the transcript window's body shows for a loaded segment.
enum TranscriptBody: Equatable {
    case text(String)
    case notTranscribed
    case noSpeech

    static func of(_ segment: AudioSegmentDetail) -> TranscriptBody {
        if let text = segment.transcript { return .text(text) }
        return segment.transcribed ? .noSpeech : .notTranscribed
    }
}

/// The transcript window's name for a stored `source` value.
enum SourceLabel {
    static func of(_ source: String) -> String {
        switch source {
        case "mic": "Mic"
        case "system": "System"
        default: source
        }
    }
}
