import Foundation

/// An audio row id plus the recording's start time.
struct TranscriptRef: Codable, Hashable, Sendable {
    let id: Int64
    let startTimestampMs: Int64

    /// `false` when the row id now belongs to another recording.
    func matches(_ segment: AudioSegmentDetail) -> Bool {
        segment.id == id && segment.startTimestampMs == startTimestampMs
    }
}

enum TranscriptLoadState: Equatable {
    case loading
    case loaded(AudioSegmentDetail)
    case removed
    case error(String)

    /// The state after a fetch for `ref`, or `nil` to stay loading: a lost
    /// connection reloads once the reconnect flips the window's task key.
    static func after(
        _ result: Result<AudioSegmentDetail?, any Error>,
        for ref: TranscriptRef
    ) -> TranscriptLoadState? {
        switch result {
        case .success(let segment?) where ref.matches(segment):
            .loaded(segment)
        case .success:
            .removed
        case .failure(let error as IPCError) where error.isConnectionLoss:
            nil
        case .failure(let error):
            .error(error.localizedDescription)
        }
    }
}

/// The body to show for a loaded segment.
enum TranscriptBody: Equatable {
    case text(String)
    case notTranscribed
    case noSpeech

    static func of(_ segment: AudioSegmentDetail) -> TranscriptBody {
        if let text = segment.transcript { return .text(text) }
        return segment.transcribed ? .noSpeech : .notTranscribed
    }
}

/// Text for the player bar's time labels.
enum PlaybackTime {
    static func clock(_ seconds: Double) -> String {
        let whole = max(0, Int(seconds))
        return "\(whole / 60):" + String(format: "%02d", whole % 60)
    }

    static func spoken(elapsed: Double, total: Double) -> String {
        "\(unit(Int(elapsed))) of \(unit(Int(total)))"
    }

    private static func unit(_ n: Int) -> String { n == 1 ? "1 second" : "\(n) seconds" }
}

/// The display name for a stored `source` value.
enum SourceLabel {
    static func of(_ source: String) -> String {
        switch source {
        case "mic": "Mic"
        case "system": "System"
        default: source
        }
    }
}
