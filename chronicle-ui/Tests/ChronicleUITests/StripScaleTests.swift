import Foundation
import Testing
@testable import ChronicleUI

@Suite("Look-back strip scale", .watchdog)
struct StripScaleTests {
    let hour = StripScale(centerMs: 10_000_000, spanMs: 3_600_000, width: 1_000)

    @Test func theCurrentTimeIsInTheMiddle() {
        #expect(hour.x(of: 10_000_000) == 500)
        #expect(hour.ms(at: 500) == 10_000_000)
        #expect(hour.ms(at: 0) == hour.fromMs)
        #expect(hour.ms(at: 1_000) == hour.toMs)
    }

    @Test func zoomStopsAtFiveMinutesAndADay() {
        var scale = hour
        scale.zoom(by: 1_000)
        #expect(scale.spanMs == StripScale.shortest)
        scale.zoom(by: 0.000_1)
        #expect(scale.spanMs == StripScale.longest)
        scale.zoom(by: 0)
        #expect(scale.spanMs == StripScale.longest)
    }

    @Test func zoomKeepsTheCurrentTime() {
        var scale = hour
        scale.zoom(by: 2)
        #expect(scale.spanMs == 1_800_000)
        #expect(scale.x(of: 10_000_000) == 500)
    }

    @Test(arguments: [300_000, 3_600_000, 21_600_000, 86_400_000] as [Double])
    func labelsAreInViewAndNotCrowded(span: Double) throws {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = try #require(TimeZone(identifier: "America/New_York"))
        let scale = StripScale(centerMs: 1_766_600_000_000, spanMs: span, width: 800)
        let labels = scale.labels(calendar: calendar)
        #expect(labels.count >= 2)
        #expect(labels.allSatisfy { scale.fromMs <= $0 && $0 <= scale.toMs })
        for (a, b) in zip(labels, labels.dropFirst()) { #expect(scale.x(of: b) - scale.x(of: a) >= 90) }
    }

    /// In Cairo this day begins at 1:00. The strip ends at 0:30 on the next.
    @Test func theMidnightAfterADayWithoutOneIsLabeled() throws {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = try #require(TimeZone(identifier: "Africa/Cairo"))
        func ms(_ text: String) throws -> Int64 {
            Int64(try Date(text, strategy: .iso8601).timeIntervalSince1970 * 1000)
        }
        let scale = StripScale(centerMs: try ms("2026-04-24T09:30:00Z"), spanMs: StripScale.longest, width: 800)
        let midnight = try ms("2026-04-24T21:00:00Z")
        #expect(scale.labels(calendar: calendar).last == midnight)
    }

    /// Noon on the days the clocks go forward and back in New York.
    @Test(arguments: ["2026-03-08T16:00:00Z", "2026-11-01T17:00:00Z"])
    func labelsStayOnRoundHoursWhenTheClocksChange(noon: String) throws {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = try #require(TimeZone(identifier: "America/New_York"))
        let center = Int64(try Date(noon, strategy: .iso8601).timeIntervalSince1970 * 1000)
        let labels = StripScale(centerMs: center, spanMs: StripScale.longest, width: 800).labels(calendar: calendar)
        let hours = labels.map { calendar.component(.hour, from: Date(timeIntervalSince1970: Double($0) / 1000)) }
        #expect(hours.allSatisfy { $0 % 3 == 0 })
        #expect(hours.contains(0))
        #expect(hours.contains(12))
        #expect(labels == Array(Set(labels)).sorted())
    }
}
