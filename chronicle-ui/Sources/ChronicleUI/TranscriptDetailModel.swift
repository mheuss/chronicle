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
    /// connection reloads once the window's task key flips back to connected,
    /// if `shouldFetch` allows it.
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

    static let maxTimeouts = 2

    /// Whether a window may send its fetch. Each one that times out can hold
    /// a daemon database connection, so automatic resends stop.
    static func shouldFetch(isFirst: Bool, timeouts: Int) -> Bool {
        isFirst || timeouts < maxTimeouts
    }
}

extension TranscriptLoadState {
    /// Pauses `playback` when the window moves out of `.loaded`, which takes
    /// its player bar away. Coming back to `.loaded` never resumes it: the
    /// person presses Play.
    @MainActor
    static func pauseOnLeavingLoaded(
        from old: TranscriptLoadState, to new: TranscriptLoadState, _ playback: PlaybackController?
    ) {
        guard case .loaded = old else { return }
        if case .loaded = new { return }
        playback?.pause()
    }
}

/// Transcript windows a search-result click asked to play. In memory only, so
/// a window macOS restores at launch finds nothing here.
@MainActor
@Observable
final class AutoplayRequests {
    private(set) var pending: Set<TranscriptRef> = []

    func request(_ ref: TranscriptRef) { pending.insert(ref) }

    /// `true` once per request.
    func take(_ ref: TranscriptRef) -> Bool {
        guard pending.contains(ref) else { return false }
        pending.remove(ref)
        return true
    }

    /// Consumes any request for `ref`. Only a window that just opened plays.
    func shouldAutoplay(_ ref: TranscriptRef, windowIsNew: Bool) -> Bool {
        take(ref) && windowIsNew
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
        let whole = wholeSeconds(seconds)
        return "\(whole / 60):" + String(format: "%02d", whole % 60)
    }

    static func spoken(elapsed: Double, total: Double) -> String {
        "\(unit(wholeSeconds(elapsed))) of \(unit(wholeSeconds(total)))"
    }

    /// Whole seconds, or 0 for a negative time or one that is not a finite
    /// number, such as a player's time before it has one.
    private static func wholeSeconds(_ seconds: Double) -> Int {
        guard seconds.isFinite, seconds > 0 else { return 0 }
        return Int(seconds)
    }

    private static func unit(_ n: Int) -> String { n == 1 ? "1 second" : "\(n) seconds" }

    /// The scrubber's span: the run, widened to hold the play head when it
    /// has moved past a capped run edge.
    static func bounds(run: PlaybackRun?, positionMs: Int64) -> ClosedRange<Int64> {
        let lower = min(run?.startMs ?? positionMs, positionMs)
        let upper = max(run?.endMs ?? positionMs, positionMs, lower + 1)
        return lower...upper
    }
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
