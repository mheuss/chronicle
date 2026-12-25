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
        if let ago = timeAgo(text, now: now, calendar: calendar) { return ago }
        guard let reading = read(text), reading.isWholeText, reading.duration == 0 else { return nil }
        if text.wholeMatch(of: bareTime) != nil {
            let parts = calendar.dateComponents([.hour, .minute, .second], from: reading.date)
            return calendar.date(
                bySettingHour: parts.hour ?? 0, minute: parts.minute ?? 0, second: parts.second ?? 0,
                of: dayInView)
        }
        guard reading.date > now else { return reading.date }
        if namesWeekday(text, calendar: calendar) {
            return calendar.date(byAdding: .day, value: -7, to: reading.date)
        }
        if namesDayWithoutYear(text, read: reading.date, calendar: calendar) {
            return calendar.date(byAdding: .year, value: -1, to: reading.date)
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

    nonisolated(unsafe) private static let bareTime =
        /\d{1,2}([:.]\d{2}){1,2}(\s*[ap]\.?m\.?)?|\d{1,2}h\d{2}|\d{1,2}\s*([ap]\.?m\.?|o['\u{2019}]?clock)/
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

    private static func namesWeekday(_ text: String, calendar: Calendar) -> Bool {
        words(text).contains("weds") || names(calendar.weekdaySymbols + calendar.shortWeekdaySymbols, in: text)
    }

    /// Four digits can be a time, such as "1430". They name a year only when it
    /// is the one that was read.
    private static func namesDayWithoutYear(_ text: String, read date: Date, calendar: Calendar) -> Bool {
        if text.contains(String(calendar.component(.year, from: date))) { return false }
        if text.contains(/\d{1,2}[\/\-]\d{1,2}[\/\-]\d{2}/) { return false }
        return text.contains(/\d{1,2}[\/\-]\d{1,2}/)
            || names(calendar.monthSymbols + calendar.shortMonthSymbols, in: text)
    }

    /// Whether a word is one of `symbols`, or its first three letters or more,
    /// such as "thurs" and "sept".
    private static func names(_ symbols: [String], in text: String) -> Bool {
        let symbols = symbols.map { $0.lowercased() }
        return words(text).contains { word in
            symbols.contains { $0 == word || (word.count >= 3 && $0.hasPrefix(word)) }
        }
    }
}
