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

extension PlaybackController {
    /// `true` when the daemon found no stored audio at the segment's time. A
    /// reply with a run rules it out for good.
    var foundNoAudio: Bool {
        if case .stopped = state { run == nil } else { false }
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
    /// The time of day at a clock time in ms, such as "2:14:05 PM".
    static func clockTime(
        _ ms: Int64, timeZone: TimeZone = .current, locale: Locale = .current
    ) -> String {
        let style = Date.FormatStyle(date: .omitted, time: .standard, locale: locale, timeZone: timeZone)
        return Date(timeIntervalSince1970: TimeInterval(ms) / 1000).formatted(style)
    }

    /// The scrubber's span: the run, widened to hold the play head when it
    /// has moved past a capped run edge.
    static func bounds(run: PlaybackRun?, positionMs: Int64) -> ClosedRange<Int64> {
        let lower = min(run?.startMs ?? positionMs, positionMs)
        let upper = max(run?.endMs ?? positionMs, positionMs, lower + 1)
        return lower...upper
    }
}

/// What the player bar says at a stop.
enum StopNotice {
    static func text(_ kind: PlaybackStopKind) -> String {
        switch kind {
        case .gap: "Recording paused here"
        case .silence: "Nothing to hear for a while"
        case .end: "End of recording"
        }
    }

    static func symbol(_ kind: PlaybackStopKind) -> String {
        switch kind {
        case .gap: "pause.circle"
        case .silence: "speaker.slash"
        case .end: "stop.circle"
        }
    }

    /// The resume button's title, or nil when the stop has no resume time,
    /// as at an end stop. Play then asks again.
    static func action(
        _ stop: PlaybackStop, clockTime: (Int64) -> String = { PlaybackTime.clockTime($0) }
    ) -> String? {
        switch stop.kind {
        case .end:
            nil
        case .silence where !stop.resumeFound:
            stop.resumeAtMs.map { _ in "Skip ahead" }
        case .gap, .silence:
            stop.resumeAtMs.map { "Continue at \(clockTime($0))" }
        }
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
