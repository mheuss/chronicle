import Testing

@testable import ChronicleUI

/// The pure formatting helpers behind the Settings transcription group. Same
/// shape as `SearchContentStateTests`: static functions on the view, so the
/// wording can be pinned without driving SwiftUI.
///
/// Sizes are asserted by their digits, not by the whole formatted string.
/// `ByteCountFormatter` output is locale- and OS-dependent ("148 MB" today),
/// and pinning it exactly would fail somewhere that has nothing to do with
/// this code. The separators and the "not downloaded" wording ARE ours, so
/// those are pinned exactly.
@Suite("Settings formatting", .watchdog)
struct SettingsFormattingTests {
    private func model(_ variant: String, downloaded: Bool, _ size: UInt64) -> ModelEntry {
        ModelEntry(variant: variant, downloaded: downloaded, sizeBytes: size)
    }

    @Test("a downloaded model reads as variant and size, with no caveat")
    func downloadedPickerLabel() {
        let label = SettingsView.pickerLabel(model("base", downloaded: true, 148_000_000))
        #expect(label.hasPrefix("base — "))
        #expect(label.contains("148"))
        #expect(!label.contains("not downloaded"))
    }

    // The size the user is about to spend disk and bandwidth on, and the fact
    // that picking it starts a download, are the two things this label exists
    // to say. 488, not the design's 466 — see the design addendum; the number
    // comes from the daemon's manifest, so the test carries a real one.
    @Test("a model not on disk says so in words")
    func undownloadedPickerLabel() {
        let label = SettingsView.pickerLabel(model("small", downloaded: false, 488_000_000))
        #expect(label.hasPrefix("small — "))
        #expect(label.contains("488"))
        #expect(label.hasSuffix(", not downloaded"))
    }

    @Test("the summary ticks what is on disk and dashes what is not")
    func summaryMarksDownloads() {
        let summary = SettingsView.downloadedSummary([
            model("base", downloaded: true, 148_000_000),
            model("small", downloaded: false, 488_000_000),
            model("medium", downloaded: false, 1_534_000_000),
        ])
        #expect(summary.hasPrefix("base ✓ "))
        #expect(summary.contains("148"))
        #expect(summary.contains(" · small —"))
        #expect(summary.hasSuffix(" · medium —"))
        // An absent model has no size worth quoting here — the picker is where
        // the user goes to find out what a download would cost.
        #expect(!summary.contains("488"))
    }

    @Test("a model list the daemon did not send degrades to a dash")
    func summaryWithNoModels() {
        #expect(SettingsView.downloadedSummary([]) == "—")
    }

    // The picker must not accept a change the daemon is in no position to act
    // on. Delegating to `TranscriptionBannerCopy` rather than re-listing the
    // in-flight states keeps that exhaustive switch the single place a new
    // state has to be classified.
    @Test("the picker is disabled while an operation is in flight")
    func pickerDisabledWhileProvisioning() {
        for state in [TranscriptionState.downloading, .verifying, .loading] {
            #expect(!SettingsView.pickerEnabled(connected: true, transcription: stats(state)),
                    "\(state) is in flight")
        }
    }

    // `.error` is the case that matters here: a failed switch is exactly when
    // the user wants to pick something else, so the picker stays live even
    // though an action button is also on screen. Same for `.missing`, which
    // carries a Download button beside an enabled picker.
    @Test("the picker is enabled once the state settles")
    func pickerEnabledWhenSettled() {
        for state in [TranscriptionState.ready, .missing, .error, .unknown] {
            #expect(SettingsView.pickerEnabled(connected: true, transcription: stats(state)),
                    "\(state) can accept a change")
        }
    }

    @Test("a disconnected daemon or a missing block disables the picker")
    func pickerDisabledWithoutADaemon() {
        #expect(!SettingsView.pickerEnabled(connected: false, transcription: stats(.ready)))
        #expect(!SettingsView.pickerEnabled(connected: true, transcription: nil))
    }

    private func stats(_ state: TranscriptionState) -> TranscriptionStats {
        TranscriptionStats(
            state: state, variant: "base", loadedVariant: nil, error: nil,
            downloadBytes: nil, downloadTotalBytes: nil, models: [])
    }

    // MARK: - Disk usage / missing media (CHR-34)

    @Test("Disk usage omits the missing clause when none are missing")
    func diskUsageOmitsClauseWhenZero() {
        let text = SettingsView.diskUsageDescription(
            totalBytes: 1_000_000, screenshots: 10, audioSegments: 2,
            mediaServed: 900, mediaAbsent: 0)
        #expect(!text.contains("missing"))
        // Pin the exact tail, so a future edit to the separator or the order of
        // the parenthetical cannot slip past. Not the byte prefix —
        // ByteCountFormatter is locale-sensitive.
        #expect(text.hasSuffix(" (10 screenshots, 2 audio segments)"))
    }

    @Test("Disk usage reports missing media against its denominator")
    func diskUsageReportsRatio() {
        let text = SettingsView.diskUsageDescription(
            totalBytes: 1_000_000, screenshots: 10, audioSegments: 2,
            mediaServed: 900, mediaAbsent: 3)
        #expect(text.contains("3 of 900"))
        #expect(text.contains("missing"))
    }

    @Test("An old daemon omitting the counters reads as no missing media")
    func diskUsageTreatsNilAsZero() {
        let text = SettingsView.diskUsageDescription(
            totalBytes: 1_000_000, screenshots: 10, audioSegments: 2,
            mediaServed: nil, mediaAbsent: nil)
        #expect(!text.contains("missing"))
    }

    @Test("A count with no denominator renders without inventing one")
    func diskUsageHandlesAbsentWithoutServed() {
        let text = SettingsView.diskUsageDescription(
            totalBytes: 1_000_000, screenshots: 10, audioSegments: 2,
            mediaServed: nil, mediaAbsent: 3)
        #expect(text.contains("3"))
        #expect(!text.contains(" of "))
    }

    @Test("A single missing file reads in the singular")
    func diskUsageUsesSingularForOne() {
        let text = SettingsView.diskUsageDescription(
            totalBytes: 1_000_000, screenshots: 10, audioSegments: 2,
            mediaServed: 900, mediaAbsent: 1)
        #expect(text.contains("1 of 900 served had a missing file"))
        #expect(!text.contains("files"))
    }

    @Test("Sampling skew never renders a ratio above one")
    func diskUsageToleratesAbsentExceedingServed() {
        // The two counters are incremented separately under Ordering::Relaxed,
        // so a snapshot can observe an absent increment without the served
        // increment that logically preceded it. Must not render "5 of 3".
        let text = SettingsView.diskUsageDescription(
            totalBytes: 1_000_000, screenshots: 10, audioSegments: 2,
            mediaServed: 3, mediaAbsent: 5)
        #expect(text.contains("missing"))
        #expect(!text.contains("5 of 3"))
    }
}

/// The fallback that keeps a provision visible when `setWhisperModel`'s
/// follow-up status refresh fails. Both views start their 1 Hz poll by
/// reading `currentStatus`, so a stale block there means no progress and a
/// swallowed fast failure until the next 5-second monitor tick.
@Suite("Status transcription splice", .watchdog)
struct StatusTranscriptionSpliceTests {
    private func status(_ state: TranscriptionState) -> StatusResponse {
        StatusResponse(
            type: "status", ok: true,
            data: StatusData(
                uptimeSecs: 42, version: "v",
                capture: CaptureStats(
                    state: "running", activeDisplays: 1, framesCaptured: 7,
                    framesDropped: 0, framesProcessed: 7, framesFailed: 0, paused: false),
                ocr: nil, audio: nil, storage: nil,
                transcription: TranscriptionStats(
                    state: state, variant: "base", loadedVariant: "base", error: nil,
                    downloadBytes: nil, downloadTotalBytes: nil, models: []),
                permissions: Permissions(
                    screenRecording: .denied, screenRecordingCheckedAtMs: 7,
                    microphone: .authorized, microphoneCheckedAtMs: 8)))
    }

    @Test("the fresher block lands and the rest of the snapshot is untouched")
    func spliceReplacesOnlyTranscription() {
        let before = status(.ready)
        let entering = TranscriptionStats(
            state: .downloading, variant: "small", loadedVariant: "base", error: nil,
            downloadBytes: 0, downloadTotalBytes: nil, models: [])

        let after = before.replacingTranscription(entering)

        #expect(after.data.transcription?.state == .downloading)
        #expect(after.data.transcription?.variant == "small")
        // Everything else must survive — this is one field arriving by a
        // different route, not a status refresh.
        #expect(after.type == before.type)
        #expect(before.ok, "fixture premise")
        #expect(after.ok)
        #expect(after.data.uptimeSecs == before.data.uptimeSecs)
        #expect(after.data.version == before.data.version)
        #expect(after.data.capture?.framesCaptured == 7)
        let paused = after.data.capture?.paused ?? true
        #expect(!paused)
        #expect(after.data.permissions?.screenRecording == .denied)
    }

    // The point of the splice: the state the views poll on actually moves.
    @Test("the spliced state is one the poll acts on")
    func splicedStateDrivesThePoll() {
        let before = status(.ready)
        #expect(!TranscriptionBannerCopy(before.data.transcription).showsProgress)

        let entering = TranscriptionStats(
            state: .downloading, variant: "small", loadedVariant: "base", error: nil,
            downloadBytes: 0, downloadTotalBytes: nil, models: [])
        let after = before.replacingTranscription(entering)

        #expect(TranscriptionBannerCopy(after.data.transcription).showsProgress,
                "without this the 1 Hz poll never starts and progress never shows")
    }
}

@Suite("Settings retention picker", .watchdog)
struct SettingsRetentionPickerTests {
    private func enabled(
        connected: Bool = true, current: Bool = true, busy: Bool = false,
        _ retention: Retention? = .days(30)
    ) -> Bool {
        SettingsView.retentionPickerEnabled(
            connected: connected, hasCurrentStatus: current, busy: busy, retention: retention)
    }

    @Test("a known setting can be changed, and so can an invalid one")
    func usableSettings() {
        for retention: Retention in [.days(30), .days(45), .disabled, .invalid] {
            #expect(enabled(retention))
        }
    }

    @Test("picking the period shown is sent only after a failed change")
    func picksThatAreSent() {
        #expect(SettingsView.sendsRetentionPick(90, stored: 30, afterFailure: false))
        #expect(SettingsView.sendsRetentionPick(90, stored: nil, afterFailure: false))
        #expect(!SettingsView.sendsRetentionPick(30, stored: 30, afterFailure: false))
        #expect(SettingsView.sendsRetentionPick(30, stored: 30, afterFailure: true))
    }

    @Test("an unread or unknown setting can't be changed")
    func unavailableSettings() {
        #expect(!enabled(.unknown))
        #expect(!enabled(nil))
    }

    @Test("no change while disconnected, before a Status, or while one is out")
    func blockedStates() {
        #expect(!enabled(connected: false))
        #expect(!enabled(current: false))
        #expect(!enabled(busy: true))
    }
}

/// The General tab's More button shows only while rows sit below the
/// visible edge.
@Suite("Settings scroll cue", .watchdog)
struct SettingsScrollCueTests {
    @Test("content that fits hides the More button")
    func fits() {
        #expect(!SettingsView.hasMoreBelow(contentHeight: 300, visibleBottom: 400))
    }

    @Test("content past the bottom edge shows the More button")
    func overflows() {
        #expect(SettingsView.hasMoreBelow(contentHeight: 440, visibleBottom: 400))
    }

    @Test("scrolled to the end hides the More button")
    func scrolledToEnd() {
        #expect(!SettingsView.hasMoreBelow(contentHeight: 440, visibleBottom: 440))
    }

    @Test("only the bottom padding and a sub-point remainder left hides the More button")
    func roundingSlack() {
        let padding = Double(FocusScrollerView.margin)
        #expect(!SettingsView.hasMoreBelow(contentHeight: 440 + padding + 0.5, visibleBottom: 440))
    }

    @Test("the padding plus exactly one point left hides the button; just over shows it")
    func slackEdge() {
        let padding = Double(FocusScrollerView.margin)
        #expect(!SettingsView.hasMoreBelow(contentHeight: 440 + padding + 1, visibleBottom: 440))
        #expect(SettingsView.hasMoreBelow(contentHeight: 440 + padding + 1.01, visibleBottom: 440))
    }
}
