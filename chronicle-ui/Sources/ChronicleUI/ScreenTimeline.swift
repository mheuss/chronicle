/// A stretch of clock time, without its end.
struct ClockRange: Codable, Sendable, Hashable {
    let fromMs: Int64
    let toMs: Int64
}

/// What was recorded, from the asked start up to `completeToMs`.
struct ScreenTimeline: Codable, Sendable, Equatable {
    struct BreakPart: Codable, Sendable, Hashable {
        let fromMs: Int64
        let toMs: Int64
        /// Kept as a String, so a reason this UI doesn't know still decodes.
        let reason: String?
    }

    /// Unrecorded time on one display. A nil start or end is open.
    struct Break: Codable, Sendable, Hashable {
        let startMs: Int64?
        let endMs: Int64?
        /// Covers only the part of the break inside this reply.
        let reasons: [BreakPart]
    }

    struct Display: Codable, Sendable, Equatable {
        let displayId: String
        let recorded: [ClockRange]
        let breaks: [Break]
        /// The newest stored picture. It can be older than the range.
        let newestPictureMs: Int64?
    }

    let completeToMs: Int64
    /// True when the reply was cut. Ask again from `completeToMs`.
    let more: Bool
    let displays: [Display]
    /// Time when any display or sound source was recorded. Breaks of 10 s or
    /// less are joined.
    let runs: [ClockRange]
    let previousRunEndMs: Int64?
    let nextRunStartMs: Int64?
    let oldestMs: Int64?
    let newestMs: Int64?
}

/// A picture and the clock time it stands for.
struct ScreenFrame: Codable, Sendable, Hashable {
    let path: String
    /// Always 0 for a picture file.
    let mediaOffsetMs: Int64
    /// The span can reach outside the asked range.
    let shownFromMs: Int64
    let shownToMs: Int64
    let capturedAtMs: Int64
    let screenshotId: Int64
    let appName: String?
    let windowTitle: String?
}

struct FramePage: Codable, Sendable, Equatable {
    let frames: [ScreenFrame]
    /// The reply holds every frame up to here.
    let completeToMs: Int64
    /// True when the list was cut. Ask again from `completeToMs`.
    let more: Bool
}

struct GetScreenTimelineResponse: Codable, Sendable {
    let type: String
    let ok: Bool
    let timeline: ScreenTimeline
}
