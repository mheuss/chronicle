import Foundation
import Testing
@testable import ChronicleUI

@Suite("Typed times", .watchdog)
struct TimeEntryTests {
    let calendar: Calendar = {
        var c = Calendar(identifier: .gregorian)
        c.locale = Locale(identifier: "en_US")
        c.timeZone = .current
        return c
    }()

    func at(_ y: Int, _ mo: Int, _ d: Int, _ h: Int = 0, _ mi: Int = 0, _ s: Int = 0) -> Date {
        calendar.date(from: DateComponents(year: y, month: mo, day: d, hour: h, minute: mi, second: s))!
    }

    /// Thursday, December 24, 2026, 17:00.
    var now: Date { at(2026, 12, 24, 17) }
    var dayInView: Date { at(2026, 12, 20, 9) }

    func read(_ text: String) -> Date? {
        TimeEntry.time(text, now: now, dayInView: dayInView, calendar: calendar)
    }

    func read(_ text: String, as date: Date, duration: TimeInterval = 0, whole: Bool = true) -> Date? {
        TimeEntry.time(text, now: now, dayInView: dayInView, calendar: calendar) { _ in
            TimeEntry.Reading(date: date, duration: duration, isWholeText: whole)
        }
    }

    @Test func timesAgoAreWorkedOutFromNow() {
        #expect(read("20 minutes ago") == at(2026, 12, 24, 16, 40))
        #expect(read("An hour ago") == at(2026, 12, 24, 16))
        #expect(read("a week ago") == at(2026, 12, 17, 17))
        #expect(read("45 seconds ago") == at(2026, 12, 24, 16, 59, 15))
        #expect(read(" 2 days ago ") == at(2026, 12, 22, 17))
    }

    @Test func aBareTimeMeansTheDayInView() {
        #expect(read("2:30 pm") == at(2026, 12, 20, 14, 30))
        #expect(read("14:30") == at(2026, 12, 20, 14, 30))
        #expect(read("9am") == at(2026, 12, 20, 9))
        #expect(read("14:30:15") == at(2026, 12, 20, 14, 30, 15))
    }

    @Test(arguments: ["2.30 pm", "14h30", "2:30p", "2:30 p.m.", "at 2:30 pm", "2:30"]) func otherBareTimesMeanTheDayInViewToo(text: String) {
        #expect(read(text) == at(2026, 12, 20, 14, 30))
    }

    @Test(arguments: ["9 o'clock", "9 o\u{2019}clock"]) func oClockMeansTheDayInView(text: String) {
        #expect(read(text) == at(2026, 12, 20, 9))
    }

    /// As in macOS's reader when a date stands beside the time. For a day already
    /// past, the time of day it is typed must not matter.
    @Test(arguments: [3, 12, 17, 22]) func aTimeWithNoAmOrPmIsTheSameAllDay(hour: Int) {
        func read(_ text: String) -> Date? {
            TimeEntry.time(text, now: at(2026, 12, 24, hour), dayInView: dayInView, calendar: calendar)
        }
        #expect(read("10:15") == at(2026, 12, 20, 10, 15))
        #expect(read("8:15") == at(2026, 12, 20, 8, 15))
        #expect(read("7:15") == at(2026, 12, 20, 19, 15))
        #expect(read("1 o'clock") == at(2026, 12, 20, 13))
        #expect(read("07:15") == at(2026, 12, 20, 7, 15))
        #expect(read("0:15") == at(2026, 12, 20, 0, 15))
        #expect(read("12:15") == at(2026, 12, 20, 12, 15))
        #expect(read("12:15 am") == at(2026, 12, 20, 0, 15))
        #expect(read("12 pm") == at(2026, 12, 20, 12))
        #expect(read("0:15 am") == at(2026, 12, 20, 0, 15))
    }

    @Test func aGuessedAfternoonStillToComeMeansAMorningThatHasPassed() {
        func read(_ text: String, hour: Int) -> Date? {
            TimeEntry.time(text, now: at(2026, 12, 24, hour), dayInView: at(2026, 12, 24, 1), calendar: calendar)
        }
        #expect(read("7:30", hour: 10) == at(2026, 12, 24, 7, 30))
        #expect(read("7:30", hour: 21) == at(2026, 12, 24, 19, 30))
        #expect(read("7:30", hour: 5) == at(2026, 12, 24, 19, 30))
        #expect(read("7:30 pm", hour: 10) == at(2026, 12, 24, 19, 30))
        #expect(read("9:30", hour: 5) == at(2026, 12, 24, 9, 30))
    }

    @Test(arguments: ["25:00", "10:75", "14:30 pm", "0 pm", "14", "13 o'clock pm"]) func aTimeThatIsNoneIsNotRead(text: String) {
        #expect(read(text) == nil)
    }

    @Test func aDottedDateIsNotATime() {
        #expect(read("03.12.26", as: at(2026, 3, 12, 12)) == at(2026, 3, 12, 12))
        #expect(read("12.30.26", as: at(2026, 12, 30, 12)) == at(2026, 12, 30, 12))
    }

    @Test func aFullDateIsReadAsWritten() {
        #expect(read("2025-12-30 10:00") == at(2025, 12, 30, 10))
        #expect(read("december 3 2026 at 9") == at(2026, 12, 3, 9))
    }

    @Test func aFullDateWithNoTimeMeansNoon() {
        #expect(read("dec 3 2026") == at(2026, 12, 3, 12))
    }

    @Test func aFutureWeekdayMovesBackSevenDays() {
        #expect(read("friday", as: at(2026, 12, 25, 12)) == at(2026, 12, 18, 12))
        #expect(read("mon 10am", as: at(2026, 12, 28, 10)) == at(2026, 12, 21, 10))
        #expect(read("last friday 3pm", as: at(2026, 12, 18, 15)) == at(2026, 12, 18, 15))
        #expect(read("on monday", as: at(2026, 12, 28, 12)) == at(2026, 12, 21, 12))
        #expect(read("fri 2.30 pm", as: at(2026, 12, 25, 14, 30)) == at(2026, 12, 18, 14, 30))
    }

    @Test func aGuessedAfternoonBesideADateMeansTheMorningToo() {
        func read(_ text: String, hour: Int, as date: Date) -> Date? {
            TimeEntry.time(text, now: at(2026, 12, 25, hour), dayInView: dayInView, calendar: calendar) { _ in
                TimeEntry.Reading(date: date, duration: 0, isWholeText: true)
            }
        }
        let morning = at(2026, 12, 25, 7, 30), evening = at(2026, 12, 25, 19, 30)
        #expect(read("dec 25 7:30", hour: 12, as: evening) == morning)
        #expect(read("today 7:30", hour: 12, as: evening) == morning)
        #expect(read("friday 7:30", hour: 12, as: at(2027, 1, 1, 19, 30)) == morning)
        #expect(read("dec 25 7:30", hour: 21, as: evening) == evening)
        #expect(read("today 7:30", hour: 21, as: evening) == evening)
        #expect(read("friday 7:30", hour: 21, as: at(2027, 1, 1, 19, 30)) == evening)
        // Neither has come, so the date moves as it did.
        #expect(read("dec 25 7:30", hour: 5, as: evening) == at(2025, 12, 25, 19, 30))
        #expect(read("friday 7:30", hour: 5, as: at(2027, 1, 1, 19, 30)) == at(2026, 12, 18, 19, 30))
    }

    @Test(arguments: ["today at 7", "today 7 o'clock", "dec 25 at 7", "7, dec 25 at 7", "7:30, dec 25", "dec 25,7:30", "today 7.30", "today @7:30", "today 7h30"])
    func otherSpellingsOfAGuessedHourMeanTheMorning(text: String) {
        #expect(read(text, as: at(2026, 12, 24, 19)) == at(2026, 12, 24, 7))
    }

    @Test(arguments: ["today 7:30 pm", "today 7:30pm", "today 7:30 p.m.", "7:30 pm today", "tonight 7:30", "today 7:30 in the evening", "today 19:30", "7:30 pm, today", "7:30 p.m., today", "Today 7:30 PM", "today at 7 pm", "today 7 o'clock pm"])
    func aNamedHalfOfTheDayIsKept(text: String) {
        let evening = at(2026, 12, 24, 19, 30)
        #expect(read(text, as: evening) == evening)
    }

    /// It is Thursday, 17:00. macOS's reader gives next Thursday.
    @Test func todaysWeekdayWithALaterTimeMeansLastWeek() {
        #expect(read("thursday 6pm", as: at(2026, 12, 31, 18)) == at(2026, 12, 17, 18))
        #expect(read("thursday 4pm", as: at(2026, 12, 31, 16)) == at(2026, 12, 24, 16))
    }

    @Test func aWeekdayBesideADateDoesNotCount() {
        #expect(read("fri mar 6", as: at(2027, 3, 6, 12)) == at(2026, 3, 6, 12))
        #expect(read("wed 12/30", as: at(2026, 12, 30, 12)) == at(2025, 12, 30, 12))
        #expect(read("wed 12.30.26", as: at(2026, 12, 30, 12)) == at(2026, 12, 30, 12))
        #expect(read("tue dec 29 2026", as: at(2026, 12, 29, 12)) == at(2026, 12, 29, 12))
    }

    /// macOS's reader knows English whatever the Mac's language is.
    @Test func englishNamesCountInEveryLanguage() {
        var german = calendar
        german.locale = Locale(identifier: "de_DE")
        func read(_ text: String, as date: Date) -> Date? {
            TimeEntry.time(text, now: now, dayInView: dayInView, calendar: german) { _ in
                TimeEntry.Reading(date: date, duration: 0, isWholeText: true)
            }
        }
        #expect(read("friday", as: at(2026, 12, 25, 12)) == at(2026, 12, 18, 12))
        #expect(read("freitag", as: at(2026, 12, 25, 12)) == at(2026, 12, 18, 12))
        #expect(read("mar 6", as: at(2027, 3, 6, 12)) == at(2026, 3, 6, 12))
    }

    @Test(arguments: ["thurs 3pm", "thur 3pm", "thu 3pm"]) func shortWeekdaysMoveBackToo(text: String) {
        #expect(read(text, as: at(2026, 12, 31, 15)) == at(2026, 12, 24, 15))
    }

    @Test(arguments: ["tues 3pm", "weds 3pm"]) func otherShortWeekdaysMoveBackToo(text: String) {
        #expect(read(text, as: at(2026, 12, 29, 15)) == at(2026, 12, 22, 15))
    }

    /// "1430" and "2030" are times here, not years.
    @Test func aDateWithNoYearMovesBackHoweverItIsWritten() {
        #expect(read("sept 30", as: at(2027, 9, 30, 12)) == at(2026, 9, 30, 12))
        #expect(read("12-30 3pm", as: at(2026, 12, 30, 15)) == at(2025, 12, 30, 15))
        #expect(read("12/30 at 1430", as: at(2026, 12, 30, 14, 30)) == at(2025, 12, 30, 14, 30))
        #expect(read("dec 30 at 2030", as: at(2026, 12, 30, 20, 30)) == at(2025, 12, 30, 20, 30))
        #expect(read("dec 30 2027", as: at(2027, 12, 30, 12)) == at(2027, 12, 30, 12))
        #expect(read("12/30/27", as: at(2027, 12, 30, 12)) == at(2027, 12, 30, 12))
        #expect(read("12-30-27", as: at(2027, 12, 30, 12)) == at(2027, 12, 30, 12))
    }

    @Test func aFutureDateWithNoYearMovesBackAYear() {
        #expect(read("dec 30", as: at(2026, 12, 30, 12)) == at(2025, 12, 30, 12))
        #expect(read("12/30 4pm", as: at(2026, 12, 30, 16)) == at(2025, 12, 30, 16))
        #expect(read("dec 3", as: at(2026, 12, 3, 12)) == at(2026, 12, 3, 12))
        #expect(read("dec 30 2026", as: at(2026, 12, 30, 12)) == at(2026, 12, 30, 12))
        #expect(read("tomorrow", as: at(2026, 12, 25, 12)) == at(2026, 12, 25, 12))
    }

    @Test func textThatIsNotOneTimeIsNotRead() {
        #expect(read("hello") == nil)
        #expect(read("") == nil)
        #expect(read("meeting dec 3 2026") == nil)
        #expect(read("2pm to 3pm", as: at(2026, 12, 24, 14), duration: 3600) == nil)
    }
}
