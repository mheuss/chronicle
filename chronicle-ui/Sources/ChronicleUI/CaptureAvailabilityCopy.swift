/// Every capture-state string (CHR-96/97 design §6.2), so views need not write
/// their own. Switches over enums are exhaustive with no `default:`.
/// `exclusionBanner` and `heldDetail` switch over a string, so they have one.
enum CaptureAvailabilityCopy {
    /// Shared with the mic row's caption while not connected (BR14).
    static let notRunning = "Chronicle isn't running."

    static func settingsText(_ a: CaptureAvailability) -> String {
        switch a {
        case .backgroundOff: "Off"
        case .starting: "Starting Chronicle… this can take a few seconds."
        case .notRunning: notRunning
        case .needsScreenRecording: "Needs Screen Recording"
        case .permissionUnverified: "Chronicle can't check Screen Recording right now."
        case .paused: "Paused"
        case .capturing: "Active"
        case .losingData: "Active, but losing data"
        case .recovering: "Recovering… capture will resume on its own."
        case .held: "Stopped after repeated failures"
        case .notCapturing: "Not capturing"
        }
    }

    static func menuBarLabel(_ a: CaptureAvailability) -> String {
        switch a {
        case .backgroundOff: "Chronicle background capture off"
        case .starting: "Chronicle starting"
        case .notRunning: "Chronicle isn't running"
        case .needsScreenRecording: "Chronicle needs Screen Recording"
        case .permissionUnverified: "Chronicle can't check Screen Recording"
        case .paused: "Chronicle capture paused"
        case .capturing: "Chronicle capture active"
        case .losingData: "Chronicle capture active, but losing data"
        case .recovering: "Chronicle capture recovering"
        case .held: "Chronicle capture stopped after repeated failures"
        case .notCapturing: "Chronicle capture stopped"
        }
    }

    /// The search panel's text with background capture off. Settings shows "Off"
    /// in a labeled row. The panel has no row label, and with background off
    /// there is no daemon to search.
    static let popoverBackgroundOff = "Background capture is off. Turn it on in Settings to search."

    /// Resume alone doesn't clear a hold. Only a pause, sleep, lock or denial does.
    static let heldHint = "Pause, then resume to try again."
    static let heldBanner = "Capture stopped after repeated failures. In Settings, pause, then resume to try again."

    /// The Held row's caption for a hold reason this UI knows. Nil keeps `heldHint`.
    static func heldDetail(reason: String?) -> String? {
        switch reason {
        case "poison_exits":
            "Capture stopped: it failed to start or stop cleanly several times in a few minutes. Pause and resume to try again."
        default:
            nil
        }
    }

    /// Shown for `check_slow`, `lookup_failed`, an app kind with no app, and
    /// any kind this UI doesn't know.
    static let exclusionChecking =
        "Recording paused on all displays while Chronicle checks for excluded apps."

    /// The popover's text for an exclusion hold, once it is 10 s old (design
    /// section 3.3). `appName` turns a bundle id into the name to show.
    nonisolated static func exclusionBanner(
        _ hold: ExclusionHold?, nowMs: Int64, appName: (String) -> String
    ) -> String? {
        guard let hold, nowMs - hold.sinceMs >= 10_000 else { return nil }
        switch hold.kind {
        case "launching", "not_listed", "filter_failed":
            guard let id = hold.bundleId else { return exclusionChecking }
            return "Recording paused on all displays: \(appName(id)) is on screen and Chronicle can't hide it yet. Close it, or remove it in Settings › Privacy."
        case "settings_unreadable":
            return "Recording paused on all displays: Chronicle can't read its settings file at ~/Library/Group Containers/7TJEE2YF4G.chronicle/settings. Fix the file's permissions, or move the file away to start over. Recording resumes once Chronicle can read it."
        default:
            return exclusionChecking
        }
    }

    static let fixButton = "Fix…"
    /// What VoiceOver says for the Fix… button, which reads alone out of context.
    static let fixButtonAccessibilityLabel = "Fix Screen Recording"
    static let popoverRow = "Screen Recording is off. Fix…"
}

/// The transcription row's text when it has no transcription block to render
/// (design §6.3).
enum TranscriptionRowFallback {
    /// Version skew either way: a daemon too old to send the block, or one too
    /// new for this UI to understand its state.
    static let requiresDaemonUpdate = "Requires daemon update"

    static func text(hasCurrentStatus: Bool, availability: CaptureAvailability) -> String {
        hasCurrentStatus ? requiresDaemonUpdate : CaptureAvailabilityCopy.settingsText(availability)
    }
}

/// The Settings lines under Status for each pipeline that is losing data
/// (CHR-213).
enum PipelineLossCopy {
    static var windowMinutes: UInt64 {
        PipelineLossTracker.windowBuckets * PipelineLossTracker.bucketSecs / 60
    }

    static func lines(_ losing: [LossPipeline: UInt64]) -> [String] {
        LossPipeline.allCases.compactMap { pipeline in
            losing[pipeline].map { line(pipeline, count: $0) }
        }
    }

    private static func line(_ pipeline: LossPipeline, count n: UInt64) -> String {
        let window = "the last \(windowMinutes) minutes"
        switch pipeline {
        case .screenshotSave:
            return n == 1
                ? "1 screenshot couldn't be saved in \(window)."
                : "\(n) screenshots couldn't be saved in \(window)."
        case .screenshotText:
            return n == 1
                ? "1 screenshot from \(window) doesn't have searchable text yet."
                : "\(n) screenshots from \(window) don't have searchable text yet."
        }
    }
}
