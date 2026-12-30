import Foundation
import Testing
@testable import ChronicleUI

@Suite("Look-back copy", .watchdog)
struct LookbackCopyTests {
    @Test func everyReasonHasItsText() {
        #expect(LookbackCopy.breakText("paused") == "Recording was paused")
        #expect(LookbackCopy.breakText("asleep") == "The Mac was asleep")
        #expect(LookbackCopy.breakText("locked") == "The screen was locked")
        #expect(LookbackCopy.breakText("permission") == "Screen Recording permission was off")
        #expect(LookbackCopy.breakText("quit") == "Chronicle wasn't running")
        #expect(LookbackCopy.breakText("display_not_recorded") == "This display wasn't being recorded")
        for reason in ["fault", "clock_changed", "something_new", nil] {
            #expect(LookbackCopy.breakText(reason) == "Nothing was recorded")
        }
    }

    @Test func breakTextForExcludedApp() {
        #expect(LookbackCopy.breakText("excluded_app") == "Recording paused to keep excluded apps out")
    }

    @Test func theTimesFollowTheBreak() throws {
        let zone = try #require(TimeZone(identifier: "UTC"))
        let us = Locale(identifier: "en_US")
        func times(_ from: Int64?, _ to: Int64?, in zone: TimeZone = zone) -> String? {
            LookbackCopy.breakTimes(
                fromMs: from, toMs: to, calendar: Calendar(identifier: .gregorian), timeZone: zone, locale: us)?
                .replacingOccurrences(of: "\u{202F}", with: " ")
        }
        let start: Int64 = 1_798_121_400_000  // 2026-12-24 14:10 UTC
        #expect(times(start, start + 31 * 60_000) == "2:10 PM to 2:41 PM")
        #expect(times(start, start + 86_400_000) == "Dec 24, 2026 at 2:10 PM to Dec 25, 2026 at 2:10 PM")
        #expect(times(start, nil) == "From Dec 24, 2026 at 2:10 PM")
        #expect(times(nil, start) == "Until Dec 24, 2026 at 2:10 PM")
        #expect(times(nil, nil) == nil)
        #expect(times(start, start + 20_000) == "At 2:10 PM")
        // 20 minutes across midnight in Tokyo, and in the middle of the day in Los Angeles.
        let midnight: Int64 = start + 50 * 60_000
        let tokyo = try #require(TimeZone(identifier: "Asia/Tokyo"))
        let losAngeles = try #require(TimeZone(identifier: "America/Los_Angeles"))
        #expect(times(midnight - 600_000, midnight + 600_000, in: tokyo) == "Dec 24, 2026 at 11:50 PM to Dec 25, 2026 at 12:10 AM")
        #expect(times(midnight - 600_000, midnight + 600_000, in: losAngeles) == "6:50 AM to 7:10 AM")
        // 1:10 AM comes twice when the clocks go back.
        let newYork = try #require(TimeZone(identifier: "America/New_York"))
        let first: Int64 = 1_793_509_800_000  // 2026-11-01 05:10 UTC
        #expect(times(first, first + 3_600_000, in: newYork) == "1:10 AM EDT to 1:10 AM EST")
        #expect(times(first, first + 70 * 60_000, in: newYork) == "1:10 AM EDT to 1:20 AM EST")
        #expect(times(first, first + 20_000, in: newYork) == "At 1:10 AM")
    }

    // MARK: The player's texts

    private static let start: Int64 = 1_798_121_400_000  // 2026-12-24 14:10 UTC

    private func utc(_ text: (TimeZone, Locale) -> String) throws -> String {
        text(try #require(TimeZone(identifier: "UTC")), Locale(identifier: "en_US")).replacingOccurrences(of: "\u{202F}", with: " ")
    }

    private func frame(app: String?, title: String?) -> ScreenFrame {
        ScreenFrame(path: "/s/1.heif", mediaOffsetMs: 0, shownFromMs: 0, shownToMs: 1, capturedAtMs: Self.start,
                    screenshotId: 1, appName: app, windowTitle: title)
    }

    @Test func thePictureLabelNamesAppTitleAndTime() throws {
        let label = try utc { LookbackCopy.pictureLabel(frame(app: "Notes", title: "Shopping"), timeZone: $0, locale: $1) }
        #expect(label == "Screenshot from Notes — Shopping — Dec 24, 2026 at 2:10:00 PM")
    }

    @Test func aPictureLabelLeavesOutWhatIsMissing() throws {
        let label = try utc { LookbackCopy.pictureLabel(frame(app: nil, title: nil), timeZone: $0, locale: $1) }
        #expect(label == "Screenshot from Dec 24, 2026 at 2:10:00 PM")
    }

    @Test func theStripSaysItsTimeAndWhetherItWasRecorded() throws {
        #expect(try utc { LookbackCopy.stripValue(atMs: Self.start, isRecorded: true, timeZone: $0, locale: $1) }
            == "Dec 24, 2026 at 2:10:00 PM, recorded")
        #expect(try utc { LookbackCopy.stripValue(atMs: Self.start, isRecorded: false, timeZone: $0, locale: $1) }
            == "Dec 24, 2026 at 2:10:00 PM, not recorded")
        #expect(try utc { LookbackCopy.stripValue(atMs: Self.start, isRecorded: nil, timeZone: $0, locale: $1) }
            == "Dec 24, 2026 at 2:10:00 PM")
    }

    @Test func aTypedTimeWithNothingRecordedNamesBothTimes() throws {
        #expect(try utc {
            LookbackCopy.timeNotice(typedMs: Self.start, openedMs: Self.start + 90_000, timeZone: $0, locale: $1)
        } == "Nothing was recorded at 2:10:00 PM. Showing 2:11:30 PM.")
        #expect(try utc {
            LookbackCopy.timeNotice(typedMs: Self.start, openedMs: Self.start - 86_400_000, timeZone: $0, locale: $1)
        } == "Nothing was recorded at Dec 24, 2026 at 2:10:00 PM. Showing Dec 23, 2026 at 2:10:00 PM.")
    }

    @Test func theNoticeNamesTheZonesWhenTheClocksChange() throws {
        let newYork = try #require(TimeZone(identifier: "America/New_York"))
        let first: Int64 = 1_793_509_800_000  // 2026-11-01 05:10 UTC
        let notice = LookbackCopy.timeNotice(
            typedMs: first, openedMs: first + 3_600_000, timeZone: newYork, locale: Locale(identifier: "en_US"))
        #expect(notice.replacingOccurrences(of: "\u{202F}", with: " ")
            == "Nothing was recorded at 1:10:00 AM EDT. Showing 1:10:00 AM EST.")
    }

    @Test func theButtonCountsTheDisplays() {
        #expect(LookbackCopy.sideBySideTitle(isOn: false, displays: 2) == "Show both displays")
        #expect(LookbackCopy.sideBySideTitle(isOn: false, displays: 3) == "Show all displays")
        #expect(LookbackCopy.sideBySideTitle(isOn: true, displays: 2) == "Show one display")
    }

    @Test func aPictureNamesItsDisplayWhenThereAreSeveral() {
        let frame = ScreenFrame(
            path: "/p", mediaOffsetMs: 0, shownFromMs: 0, shownToMs: 1, capturedAtMs: Self.start, screenshotId: 1,
            appName: "Safari", windowTitle: nil)
        #expect(LookbackCopy.pictureLabel(frame).hasPrefix("Screenshot from Safari — "))
        #expect(LookbackCopy.pictureLabel(frame, display: "Studio Display")
            .hasPrefix("Screenshot of Studio Display from Safari — "))
    }

    @Test func theTimeBoxSaysWhatItUnderstood() throws {
        let date = Date(timeIntervalSince1970: Double(Self.start) / 1000)
        #expect(try utc { LookbackCopy.understood("2:10 pm", as: date, timeZone: $0, locale: $1) ?? "" }
            == "Thursday, Dec 24, 2026 at 2:10:00 PM")
        #expect(LookbackCopy.understood("soonish", as: nil) == "Can't read that as a time")
        #expect(LookbackCopy.understood("  ", as: nil) == nil)
    }

    @MainActor @Test func theNoticeStandsUnderTheTimeBoxUntilTheTextChanges() {
        func line(_ notice: String?, typed: Bool) -> String? {
            TimeEntryBox.line(understood: "a time", notice: notice, hasTypedSinceNotice: typed)
        }
        #expect(line("a notice", typed: false) == "a notice")
        #expect(line("a notice", typed: true) == "a time")
        #expect(line(nil, typed: false) == "a time")
    }

    @Test func eachPictureStateHasItsMessage() throws {
        let gap = ScreenTimeline.Break(startMs: Self.start - 60_000, endMs: Self.start + 1_860_000, reasons: [
            .init(fromMs: Self.start - 60_000, toMs: Self.start, reason: "paused"),
            .init(fromMs: Self.start, toMs: Self.start + 1_860_000, reason: "asleep"),
        ])
        #expect(LookbackCopy.message(for: .loading, atMs: Self.start) == nil)
        #expect(LookbackCopy.message(for: .shown(frame(app: nil, title: nil)), atMs: Self.start) == nil)
        #expect(LookbackCopy.message(for: .fileMissing(frame(app: nil, title: nil)), atMs: Self.start)?.title == "Image file missing")
        #expect(LookbackCopy.message(for: .removed, atMs: Self.start)?.title == "Screenshot removed")
        #expect(LookbackCopy.message(for: .notSaved, atMs: Self.start)?.title == "No picture was saved for this time")
        #expect(LookbackCopy.message(for: .notRecorded(gap), atMs: Self.start)?.title == "The Mac was asleep")
        #expect(LookbackCopy.message(for: .notRecorded(gap), atMs: Self.start - 1)?.title == "Recording was paused")
        let times = try utc { zone, locale in
            LookbackCopy.message(for: .notRecorded(gap), atMs: Self.start, timeZone: zone, locale: locale)?.detail ?? ""
        }
        #expect(times == "2:09 PM to 2:41 PM")
        #expect(LookbackCopy.message(for: .notRecorded(.unknown), atMs: Self.start) == .init(title: "Nothing was recorded", detail: nil))
    }

    @Test func eachPhaseHasItsText() {
        #expect(LookbackCopy.message(for: .failed("why")) == .init(title: "Failed to load", detail: "why"))
        #expect(LookbackCopy.message(for: .nothingRecorded) == .init(title: "Nothing has been recorded yet", detail: nil))
        for phase: LookbackModel.Phase in [.opening, .paused, .playing, .atEnd, .atBreak(continueAtMs: 1)] {
            #expect(LookbackCopy.message(for: phase) == nil)
        }
        #expect(LookbackCopy.notice(for: .atEnd, sound: nil, isConnected: true) == "End of recording")
        #expect(LookbackCopy.notice(for: .playing, sound: "No sound", isConnected: true) == "No sound")
        #expect(LookbackCopy.notice(for: .playing, sound: nil, isConnected: true) == nil)
        #expect(LookbackCopy.notice(for: .paused, sound: "No sound", isConnected: false) == "Waiting for Chronicle…")
        #expect(LookbackCopy.notice(for: .opening, sound: nil, isConnected: false) == nil)
        #expect(LookbackCopy.loading(isConnected: true) == "Loading…")
        #expect(LookbackCopy.loading(isConnected: false) == "Waiting for Chronicle…")
    }

    @Test func theSkipAndContinueButtonsNameTheirTime() throws {
        #expect(try utc { LookbackCopy.skipTitle(toMs: Self.start, fromMs: Self.start - 60_000, timeZone: $0, locale: $1) }
            == "Skip to next sound at 2:10:00 PM")
        #expect(try utc { LookbackCopy.continueTitle(atMs: Self.start, fromMs: Self.start - 60_000, timeZone: $0, locale: $1) }
            == "Continue at 2:10:00 PM")
        #expect(try utc { LookbackCopy.continueTitle(atMs: Self.start, fromMs: Self.start - 86_400_000, timeZone: $0, locale: $1) }
            == "Continue at Dec 24, 2026 at 2:10:00 PM")
    }
}
