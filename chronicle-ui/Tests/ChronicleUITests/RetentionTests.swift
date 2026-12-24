import Foundation
import Testing

@testable import ChronicleUI

/// Decoding `StorageStats.retention`, the tagged value CHR-33 put on the wire
/// in place of `retention_days`.
///
/// The decoder is hand-written rather than synthesized. A synthesized one reads
/// every declared field regardless of `kind`, so an unknown variant carrying a
/// wrongly typed payload would throw and take `StatusData` with it — the
/// failure NFR-3 exists to prevent. The unknown-payload case below is the one
/// that catches a regression back to synthesis.
@Suite("Retention decoding", .watchdog)
struct RetentionDecodingTests {
    /// Configured like production (`DaemonConnection`), so a future variant
    /// with a two-word payload key cannot pass here and fail in the app.
    private func decode(_ json: String) throws -> Retention {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try decoder.decode(Retention.self, from: Data(json.utf8))
    }

    /// A full status payload with `retention` spliced in, for the cases whose
    /// point is that the ENCLOSING block survives.
    private func statusJSON(retention: String) -> String {
        """
        {"type":"status","ok":true,"data":{"uptime_secs":5,"version":"0.1.0",
         "storage":{"db_size_bytes":1,"total_disk_usage_bytes":2,
          "screenshot_count":3,"audio_segment_count":4,"oldest_entry_ms":null,
          "retention":\(retention)}}}
        """
    }

    @Test("days carries its value")
    func daysDecodes() throws {
        let r = try decode(#"{"kind":"days","value":30}"#)
        #expect(r == .days(30))
    }

    @Test("disabled decodes with no payload key present")
    func disabledDecodes() throws {
        // Serde emits the unit variant as a map with only the tag: `value` is
        // absent, not null. Reading it with `decode(_:forKey:)` outside the
        // days branch would throw; `decodeIfPresent` is what absorbs it.
        let r = try decode(#"{"kind":"disabled"}"#)
        #expect(r == .disabled)
    }

    @Test("invalid decodes with no payload key present")
    func invalidDecodes() throws {
        let r = try decode(#"{"kind":"invalid"}"#)
        #expect(r == .invalid)
    }

    @Test("an unrecognized kind decodes to unknown rather than throwing")
    func unknownKindDecodes() throws {
        let r = try decode(#"{"kind":"future"}"#)
        #expect(r == .unknown)
    }

    @Test("an unrecognized kind carrying a wrongly typed payload does not throw")
    func unknownKindWithWrongTypedPayload() throws {
        // A synthesized decoder reads `value` here and throws on the string.
        let r = try decode(#"{"kind":"future","value":"forever"}"#)
        #expect(r == .unknown)
    }

    @Test("a wrongly typed payload does not take the enclosing status down")
    func unknownKindDoesNotBreakTheEnclosingBlock() throws {
        // The point of NFR-3 is not that the enum survives — it is that
        // StatusData does. A synthesized decoder fails exactly here.
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let json = statusJSON(retention: #"{"kind":"future","value":"forever"}"#)
        let resp = try decoder.decode(StatusResponse.self, from: Data(json.utf8))
        #expect(resp.data.storage?.retention == .unknown)
        #expect(resp.data.storage?.screenshotCount == 3)
        #expect(resp.data.uptimeSecs == 5)
    }

    @Test("a days object with no value is malformed, not a day count")
    func daysWithNoValue() throws {
        let r = try decode(#"{"kind":"days"}"#)
        #expect(r == .unknown)
    }

    @Test("a days object with a wrongly typed value degrades instead of throwing")
    func daysWithWrongTypedValue() throws {
        // NFR-3's wording covers unrecognized kinds. This is the seam at the one
        // recognized kind that carries a payload — unreachable from today's Rust,
        // which always serialises a u32, but live the moment Days's field widens.
        for bad in [#"{"kind":"days","value":"forever"}"#,
                    #"{"kind":"days","value":-1}"#,
                    #"{"kind":"days","value":30.5}"#] {
            let r = try decode(bad)
            #expect(r == .unknown, "\(bad)")
        }
    }

    @Test("a malformed days payload does not take the enclosing status down")
    func malformedDaysDoesNotBreakTheEnclosingBlock() throws {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let json = statusJSON(retention: #"{"kind":"days","value":"forever"}"#)
        let resp = try decoder.decode(StatusResponse.self, from: Data(json.utf8))
        #expect(resp.data.storage?.retention == .unknown)
        #expect(resp.data.storage?.screenshotCount == 3)
    }

    @Test("an absent retention block leaves the rest of the status decodable")
    func absentRetentionDecodes() throws {
        // A daemon too old to send the field omits it. A current daemon that
        // cannot read `retention_days` sends null instead — see the test below.
        let json = """
            {"db_size_bytes":1,"total_disk_usage_bytes":2,"screenshot_count":3,
             "audio_segment_count":4,"oldest_entry_ms":null}
            """
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let stats = try decoder.decode(StorageStats.self, from: Data(json.utf8))
        #expect(stats.retention == nil)
        #expect(stats.screenshotCount == 3)
    }

    @Test("an explicit null retention decodes to nil, not a throw")
    func nullRetentionDecodes() throws {
        // The one case 513d10a added to the wire. Rust pins the emit side; this
        // pins the read. Without it nothing fails if the field gains
        // `skip_serializing_if` in Rust, or if this block's synthesized decoder
        // is replaced by a hand-written one calling `decode(Retention.self)`.
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let json = statusJSON(retention: "null")
        let resp = try decoder.decode(StatusResponse.self, from: Data(json.utf8))
        #expect(resp.data.storage?.retention == nil)
        #expect(resp.data.storage?.screenshotCount == 3)
    }
}

/// What Settings says about each retention state.
///
/// The copy lives in a value type because a `private struct: View` is
/// unreachable from tests, and these branches are the user-visible half of
/// CHR-33 — zero used to render as "0 days" when it means keep forever.
@Suite("Retention copy", .watchdog)
struct RetentionCopyTests {
    @Test("a day count reads as days")
    func daysReadsAsADayCount() {
        #expect(RetentionCopy.text(for: .days(30)) == "30 days")
    }

    @Test("one day is singular")
    func oneDayIsSingular() {
        // retention_days = 1 is a valid setting, and "1 days" in the row this
        // ticket exists to make truthful would be its own small lie.
        #expect(RetentionCopy.text(for: .days(1)) == "1 day")
    }

    @Test("zero days would be a lie, and cannot arrive from classify")
    func zeroDaysIsPinned() {
        // Unreachable from today's Rust — every production path goes through
        // classify, which maps 0 to Disabled. Days's field is public though, so
        // this pins what would render if one ever arrived.
        #expect(RetentionCopy.text(for: .days(0)) == "0 days")
    }

    @Test("disabled says data is kept, never a number")
    func disabledSaysKeepForever() {
        // The exact string is the pin; a digit check below it would be dead
        // weight, and BR-2 is about invalid settings, not this one.
        #expect(RetentionCopy.text(for: .disabled) == "Keep forever")
    }

    @Test("invalid names the problem and its consequence, with no number")
    func invalidSaysNothingIsBeingDeleted() {
        let text = RetentionCopy.text(for: .invalid)
        // BR-2: an invalid setting is never reported as a number. A digit-free
        // assertion is what pins that.
        let hasDigit = text.contains(where: \.isNumber)
        #expect(!hasDigit, "BR-2: an invalid setting must not read as a number — \(text)")
        // Identifies the field, per docs/standards/accessibility.md: the row
        // label is a sibling Text, so VoiceOver reads this string alone.
        #expect(text.contains("Retention"))
        #expect(text.contains("invalid"))
        #expect(text.contains("deleted"))
    }

    @Test("an unknown state is unavailable, not a guess")
    func unknownIsUnavailable() {
        #expect(RetentionCopy.text(for: .unknown) == "Unavailable")
    }

    @Test("a missing block is unavailable")
    func nilIsUnavailable() {
        #expect(RetentionCopy.text(for: nil) == "Unavailable")
    }

    // MARK: - The picker

    @Test("the picker offers the approved periods, forever last")
    func periodsAreTheApprovedList() {
        let labels = RetentionCopy.entries(for: .days(30)).map(RetentionCopy.periodLabel)
        #expect(labels == [
            "7 days", "14 days", "30 days", "90 days", "180 days", "1 year", "Keep forever",
        ])
    }

    @Test("a stored period that is not on the list gets its own entry, in order")
    func offListPeriodIsShown() {
        #expect(RetentionCopy.entries(for: .days(45)) == [7, 14, 30, 45, 90, 180, 365, 0])
        #expect(RetentionCopy.entries(for: .days(1)) == [1, 7, 14, 30, 90, 180, 365, 0])
        #expect(RetentionCopy.periodLabel(45) == "45 days")
        #expect(RetentionCopy.periodLabel(1) == "1 day")
    }

    @Test("a setting with no period selects nothing and offers the whole list")
    func noPeriodSelectsNothing() {
        for retention: Retention? in [.invalid, .unknown, nil] {
            #expect(RetentionCopy.days(for: retention) == nil)
            #expect(RetentionCopy.entries(for: retention) == RetentionCopy.periods)
        }
        #expect(RetentionCopy.days(for: .disabled) == 0)
        #expect(RetentionCopy.days(for: .days(30)) == 30)
    }

    // MARK: - The confirmation

    private let us = Locale(identifier: "en_US")

    @Test("the question counts what is past the new period and promises no date")
    func questionWithLoss() {
        let q = RetentionCopy.question(
            days: 7,
            loss: RetentionLoss(screenshots: 345_012, audioSegments: 69_003, cutoffMs: 1),
            locale: us)
        #expect(q.title == "Keep only the last 7 days?")
        #expect(q.message == """
            Chronicle will delete everything older than 7 days. Right now that is 345,012 \
            screenshots and 69,003 audio segments. More will pass that age before the next \
            cleanup, which usually runs within 6 hours. You can't get deleted data back.
            """)
        #expect(q.button == "Delete Older Data")
        #expect(q.deletes)
    }

    @Test("one of each is singular, and one kind alone still counts as a loss")
    func questionWithSmallLoss() {
        let one = RetentionCopy.question(
            days: 30, loss: RetentionLoss(screenshots: 1, audioSegments: 1, cutoffMs: 1), locale: us)
        #expect(one.message.contains("Right now that is 1 screenshot and 1 audio segment."))
        let audioOnly = RetentionCopy.question(
            days: 30, loss: RetentionLoss(screenshots: 0, audioSegments: 2, cutoffMs: 1), locale: us)
        #expect(audioOnly.message.contains("Right now that is 0 screenshots and 2 audio segments."))
        #expect(audioOnly.deletes)
        let screenshotsOnly = RetentionCopy.question(
            days: 30, loss: RetentionLoss(screenshots: 2, audioSegments: 0, cutoffMs: 1), locale: us)
        #expect(screenshotsOnly.message.contains(
            "Right now that is 2 screenshots and 0 audio segments."))
        #expect(screenshotsOnly.button == "Delete Older Data")
        #expect(screenshotsOnly.deletes)
    }

    @Test("each failure says what happened to the change")
    func failureMessages() {
        #expect(RetentionCopy.notChanged == "The retention period wasn't changed. Try again.")
        #expect(RetentionCopy.needsDaemonUpdate == "Changing retention requires a daemon update.")
        #expect(RetentionCopy.unconfirmed == """
            Chronicle lost contact before it could confirm the retention change. Check the period shown here.
            """)
    }

    @Test("with nothing old enough, the question says so and the button does not say delete")
    func questionWithNoLoss() {
        let q = RetentionCopy.question(
            days: 365, loss: RetentionLoss(screenshots: 0, audioSegments: 0, cutoffMs: 1), locale: us)
        #expect(q.title == "Keep only the last year?")
        #expect(q.message == """
            Nothing is that old right now. From now on, Chronicle will delete data once it is \
            more than 1 year old. You can't get deleted data back.
            """)
        #expect(q.button == "Change")
        #expect(!q.deletes)
    }
}
