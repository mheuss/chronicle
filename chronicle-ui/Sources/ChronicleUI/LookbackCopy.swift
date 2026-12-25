import Foundation

/// What the look-back player says where it has no picture.
enum LookbackCopy {
    static let noPictureSaved = "No picture was saved for this time"

    static func breakText(_ reason: String?) -> String {
        switch reason {
        case "paused": "Recording was paused"
        case "asleep": "The Mac was asleep"
        case "locked": "The screen was locked"
        case "permission": "Screen Recording permission was off"
        case "quit": "Chronicle wasn't running"
        case "display_not_recorded": "This display wasn't being recorded"
        default: "Nothing was recorded"
        }
    }

    /// "2:10 PM to 2:41 PM", or one side when the other is open.
    static func breakTimes(
        fromMs: Int64?, toMs: Int64?, timeZone: TimeZone = .current, locale: Locale = .current
    ) -> String? {
        func date(_ ms: Int64) -> Date { Date(timeIntervalSince1970: Double(ms) / 1000) }
        var calendar = Calendar.current
        calendar.timeZone = timeZone
        let time = Date.FormatStyle(date: .omitted, time: .shortened, locale: locale, timeZone: timeZone)
        let day = Date.FormatStyle(date: .abbreviated, time: .shortened, locale: locale, timeZone: timeZone)
        switch (fromMs, toMs) {
        case (let from?, let to?):
            let style = calendar.isDate(date(from), inSameDayAs: date(to)) ? time : day
            return "\(date(from).formatted(style)) to \(date(to).formatted(style))"
        case (let from?, nil): return "From \(date(from).formatted(day))"
        case (nil, let to?): return "Until \(date(to).formatted(day))"
        case (nil, nil): return nil
        }
    }
}
