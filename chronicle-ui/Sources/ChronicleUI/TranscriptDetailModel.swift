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

/// What a loaded segment holds: its text, no transcript yet, or no speech.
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
    /// The time of day at a clock time in ms, such as "2:14:05 PM", with
    /// its date in front when `withDate` is set.
    static func clockTime(
        _ ms: Int64, withDate: Bool = false, timeZone: TimeZone = .current, locale: Locale = .current
    ) -> String {
        if withDate { return LookbackCopy.dateText(ms, timeZone: timeZone, locale: locale) }
        let style = Date.FormatStyle(date: .omitted, time: .standard, locale: locale, timeZone: timeZone)
        return Date(timeIntervalSince1970: TimeInterval(ms) / 1000).formatted(style)
    }

    /// Whether the scrubber's labels need a date: the span covers more than
    /// one day, or the play head is on another day than the matched segment.
    static func showsDate(
        span: ClosedRange<Int64>, positionMs: Int64, segmentStartMs: Int64, timeZone: TimeZone = .current
    ) -> Bool {
        var calendar = Calendar.current
        calendar.timeZone = timeZone
        func sameDay(_ a: Int64, _ b: Int64) -> Bool {
            calendar.isDate(
                Date(timeIntervalSince1970: Double(a) / 1000), inSameDayAs: Date(timeIntervalSince1970: Double(b) / 1000))
        }
        return !sameDay(span.lowerBound, span.upperBound) || !sameDay(positionMs, segmentStartMs)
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
    /// as at an end stop. Play then asks again. The title dates the resume
    /// time when it is on another day than the play head at `fromMs`.
    static func action(
        _ stop: PlaybackStop, fromMs: Int64, timeZone: TimeZone = .current, locale: Locale = .current
    ) -> String? {
        switch stop.kind {
        case .end:
            nil
        case .silence where !stop.resumeFound:
            stop.resumeAtMs.map { _ in "Skip ahead" }
        case .gap, .silence:
            stop.resumeAtMs.map {
                LookbackCopy.continueTitle(atMs: $0, fromMs: fromMs, timeZone: timeZone, locale: locale)
            }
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
