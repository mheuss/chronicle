import Foundation
import Testing
@testable import ChronicleUI

private func hold(_ kind: String, app: String? = nil, since: Int64 = 0) -> ExclusionHold {
    ExclusionHold(kind: kind, bundleId: app, sinceMs: since)
}

private func banner(_ hold: ExclusionHold?, at nowMs: Int64 = 10_000) -> String? {
    CaptureAvailabilityCopy.exclusionBanner(hold, nowMs: nowMs, appName: { _ in "Zephyrly" })
}

private let checking = "Recording paused on all displays while Chronicle checks for excluded apps."

private func status(_ hold: ExclusionHold?) -> StatusResponse {
    StatusResponse(
        type: "status", ok: true,
        data: StatusData(
            uptimeSecs: 1, version: "v", capture: nil, ocr: nil, audio: nil,
            storage: StorageStats(
                dbSizeBytes: 0, totalDiskUsageBytes: 0, screenshotCount: 0,
                audioSegmentCount: 0, oldestEntryMs: nil, retention: nil,
                mediaServed: 0, mediaAbsent: 0),
            transcription: nil, exclusionHold: hold))
}

@Suite("Capture availability copy for exclusion holds", .watchdog)
struct CaptureAvailabilityCopyTests {
    @Test func exclusionBannerHiddenUnderTenSeconds() {
        #expect(banner(hold("launching", app: "com.example.z", since: 1), at: 10_000) == nil)
        #expect(banner(hold("launching", app: "com.example.z", since: 0), at: 10_000) != nil)
        #expect(banner(nil) == nil)
    }

    @Test func exclusionBannerNamesTheAppForLaunchingNotListedFilterFailed() {
        for kind in ["launching", "not_listed", "filter_failed"] {
            #expect(
                banner(hold(kind, app: "com.example.z"))
                    == "Recording paused on all displays: Zephyrly is on screen and Chronicle can't hide it yet. Close it, or remove it in Settings › Privacy.",
                "\(kind)")
        }
    }

    @Test func exclusionBannerForCheckSlowAndLookupFailed() {
        #expect(banner(hold("check_slow")) == checking)
        #expect(banner(hold("lookup_failed")) == checking)
    }

    @Test func exclusionBannerForSettingsUnreadable() {
        #expect(
            banner(hold("settings_unreadable"))
                == "Recording paused on all displays: Chronicle can't read its settings file at ~/Library/Group Containers/7TJEE2YF4G.chronicle/settings. Fix the file's permissions, or move the file away to start over. Recording resumes once Chronicle can read it.")
    }

    @Test func exclusionBannerUnknownKindShowsCheckSlowText() {
        #expect(banner(hold("something_new")) == checking)
        #expect(banner(hold("launching")) == checking, "an app kind with no app")
    }

    @Test func replacingTranscriptionKeepsTheExclusionHold() {
        let held = hold("not_listed", app: "com.example.z", since: 5)
        let entering = TranscriptionStats(
            state: .downloading, variant: "small", loadedVariant: nil, error: nil,
            downloadBytes: 0, downloadTotalBytes: nil, models: [])
        #expect(status(held).replacingTranscription(entering).data.exclusionHold == held)
    }

    @Test func replacingRetentionKeepsTheExclusionHold() {
        let held = hold("check_slow", since: 5)
        #expect(status(held).replacingRetention(.days(30)).data.exclusionHold == held)
    }

    @Test func statusWithoutExclusionHoldDecodes() throws {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let bare = #"{"uptime_secs":1,"version":"v"}"#
        let without = try decoder.decode(StatusData.self, from: Data(bare.utf8))
        #expect(without.exclusionHold == nil)
        let held = #"{"uptime_secs":1,"version":"v","exclusion_hold":{"kind":"new_kind","since_ms":3}}"#
        let with = try decoder.decode(StatusData.self, from: Data(held.utf8))
        #expect(with.exclusionHold == ExclusionHold(kind: "new_kind", bundleId: nil, sinceMs: 3))
    }

    @Test func poison_exits_shows_reason_line() {
        let line = "Capture stopped: it failed to start or stop cleanly several times in a few minutes. Pause and resume to try again."
        #expect(CaptureAvailabilityCopy.heldDetail(reason: "poison_exits") == line)
        #expect(CaptureAvailabilityCopy.heldDetail(reason: "stream_deaths") == nil)
        #expect(CaptureAvailabilityCopy.heldDetail(reason: nil) == nil)
        #expect(SettingsView.statusCaptions(.held, heldReason: "poison_exits", losing: [:]) == [line])
        #expect(SettingsView.statusCaptions(.recovering, heldReason: "poison_exits", losing: [:]).isEmpty)
    }
}
