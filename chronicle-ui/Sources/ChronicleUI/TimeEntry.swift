import Foundation

/// Reads a typed date and time.
enum TimeEntry {
    /// What macOS's date reader found in a text.
    struct Reading: Equatable {
        let date: Date
        let duration: TimeInterval
        let isWholeText: Bool
    }

    /// The time `text` means, or nil when it can't be read as one time.
    static func time(
        _ text: String, now: Date, dayInView: Date, calendar: Calendar = .current,
        read: (String) -> Reading? = systemReading
    ) -> Date? {
        let text = text.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
            .replacing(/^(at|on)\s+/, with: "")
        if let ago = timeAgo(text, now: now, calendar: calendar) { return ago }
        if let bare = bareTime(text) {
            guard let bare else { return nil }
            func date(_ hour: Int) -> Date? {
                calendar.date(bySettingHour: hour, minute: bare.minute, second: bare.second, of: dayInView)
            }
            if bare.isGuess, let afternoon = date(bare.hour), afternoon > now, let morning = date(bare.hour - 12), morning <= now {
                return morning
            }
            return date(bare.hour)
        }
        guard let reading = read(text), reading.isWholeText, reading.duration == 0 else { return nil }
        let isGuess = hasGuessedHour(text)
        /// `date`, or that morning when the afternoon was a guess. Nil when there is no past one.
        func past(_ date: Date?) -> Date? {
            guard let date, date > now else { return date }
            let hour = calendar.component(.hour, from: date)
            guard isGuess, hour >= 12, let morning = calendar.date(
                bySettingHour: hour - 12, minute: calendar.component(.minute, from: date),
                second: calendar.component(.second, from: date), of: date), morning <= now else { return nil }
            return morning
        }
        if let date = past(reading.date) { return date }
        // A weekday beside a date says nothing more.
        if namesDate(text, calendar: calendar) {
            if namesYear(text, of: reading.date, calendar: calendar) { return reading.date }
            return calendar.date(byAdding: .year, value: -1, to: reading.date)
        }
        if namesWeekday(text, calendar: calendar) {
            // macOS's reader skips to next week for today's weekday.
            return past(calendar.date(byAdding: .day, value: -7, to: reading.date))
                ?? calendar.date(byAdding: .day, value: -14, to: reading.date)
        }
        return reading.date
    }

    static func systemReading(_ text: String) -> Reading? {
        guard let detector = try? NSDataDetector(types: NSTextCheckingResult.CheckingType.date.rawValue)
        else { return nil }
        let all = NSRange(text.startIndex..., in: text)
        guard let match = detector.firstMatch(in: text, range: all), let date = match.date else { return nil }
        return Reading(date: date, duration: match.duration, isWholeText: match.range == all)
    }

    nonisolated(unsafe) private static let ago = /(\d{1,4}|an?)\s+(second|minute|hour|day|week)s?\s+ago/

    private static func timeAgo(_ text: String, now: Date, calendar: Calendar) -> Date? {
        guard let match = text.wholeMatch(of: ago) else { return nil }
        let count = Int(match.1) ?? 1
        let unit: Calendar.Component =
            switch match.2 {
            case "second": .second
            case "minute": .minute
            case "hour": .hour
            case "day": .day
            default: .weekOfYear
            }
        return calendar.date(byAdding: unit, value: -count, to: now)
    }

    private static func words(_ text: String) -> Set<String> {
        Set(text.split { !$0.isLetter && !$0.isNumber }.map(String.init))
    }

    /// `isGuess` is true when the text had no am or pm, and the afternoon was taken.
    private typealias Clock = (hour: Int, minute: Int, second: Int, isGuess: Bool)

    nonisolated(unsafe) private static let withColon =
        /(\d{1,2})[:h](\d{2})(?::(\d{2}))?\s*(?:([ap])(?:\.?m\.?)?)?/
    nonisolated(unsafe) private static let withDot = /(\d{1,2})\.(\d{2})\s*([ap])(?:\.?m\.?)?/
    nonisolated(unsafe) private static let hourAlone =
        /(\d{1,2})\s*(?:o['\u{2019}]?clock(?:\s*([ap])(?:\.?m\.?)?)?|([ap])(?:\.?m\.?)?)/

    /// A time with no date. Nil when `text` is something else, and a nil inside
    /// when it is a time that no clock shows.
    private static func bareTime(_ text: String) -> Clock?? {
        if let m = text.wholeMatch(of: withColon) {
            return clock(m.1, m.2, m.3, half: m.4)
        }
        if let m = text.wholeMatch(of: withDot) { return clock(m.1, m.2, nil, half: m.3) }
        if let m = text.wholeMatch(of: hourAlone) { return clock(m.1, nil, nil, half: m.2 ?? m.3) }
        return .none
    }

    /// With no am or pm, 1 to 7 is in the afternoon unless it has a leading zero.
    /// macOS's reader does the same when a date stands beside the time. Without a
    /// date its answer depends on the time of day.
    private static func clock(
        _ hour: Substring, _ minute: Substring?, _ second: Substring?, half: Substring?
    ) -> Clock? {
        guard var h = Int(hour), let m = Int(minute ?? "0"), let s = Int(second ?? "0"), m < 60, s < 60 else { return nil }
        if let half {
            guard (1...12).contains(h) || (h == 0 && half == "a") else { return nil }
            h = h % 12 + (half == "p" ? 12 : 0)
        } else if (1...7).contains(h), !hour.hasPrefix("0") {
            return (h + 12, m, s, true)
        }
        return h < 24 ? (h, m, s, false) : nil
    }

    nonisolated(unsafe) private static let guessedHour =
        /(?:^|[\s,@])(?:[1-7][:.h]\d{2}(?::\d{2})?|at\s+[1-7]|[1-7](?=\s*o['\u{2019}]?clock))(?![\w:.\/\-])(?!\s*(?:o['\u{2019}]?clock\s*)?[ap](?:\.?m)?(?!\w))/

    /// True when a time beside a date doesn't say which half of the day it is in.
    private static func hasGuessedHour(_ text: String) -> Bool {
        text.contains(guessedHour) && words(text).isDisjoint(with: ["afternoon", "evening", "night", "tonight"])
    }

    private static func namesWeekday(_ text: String, calendar: Calendar) -> Bool {
        words(text).contains("weds") || names(\.weekdaySymbols, \.shortWeekdaySymbols, in: text, calendar: calendar)
    }

    private static func namesDate(_ text: String, calendar: Calendar) -> Bool {
        text.contains(/\d{1,2}[\/\-]\d{1,2}/) || text.contains(threeParts)
            || names(\.monthSymbols, \.shortMonthSymbols, in: text, calendar: calendar)
    }

    /// Four digits can be a time, such as "1430". They name a year only when it
    /// is the one that was read.
    private static func namesYear(_ text: String, of date: Date, calendar: Calendar) -> Bool {
        text.contains(String(calendar.component(.year, from: date))) || text.contains(threeParts)
    }

    nonisolated(unsafe) private static let threeParts = /\d{1,2}[\/\-.]\d{1,2}[\/\-.]\d{2}/

    private static let english: Calendar = {
        var calendar = Calendar(identifier: .gregorian)
        calendar.locale = Locale(identifier: "en_US")
        return calendar
    }()

    /// Whether a word is a name in the calendar's language or in English, or its
    /// first three letters or more, such as "thurs" and "sept".
    private static func names(
        _ full: KeyPath<Calendar, [String]>, _ short: KeyPath<Calendar, [String]>, in text: String, calendar: Calendar
    ) -> Bool {
        let names = [calendar, english].flatMap { $0[keyPath: full] + $0[keyPath: short] }.map { $0.lowercased() }
        return words(text).contains { word in
            names.contains { $0 == word || (word.count >= 3 && $0.hasPrefix(word)) }
        }
    }
}
