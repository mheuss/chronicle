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
    }
}
