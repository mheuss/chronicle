import Foundation

/// What the look-back player says where it has no picture.
enum LookbackCopy {
    static let noPictureSaved = "No picture was saved for this time"
    static let noSound = "Couldn't play the sound here"
    static let couldNotOpen = "Couldn't load this recording"

    static func breakText(_ reason: String?) -> String {
        switch reason {
        case "paused": "Recording was paused"
        case "asleep": "The Mac was asleep"
        case "locked": "The screen was locked"
        case "permission": "Screen Recording permission was off"
        case "quit": "Chronicle wasn't running"
        case "display_not_recorded": "This display wasn't being recorded"
        case "excluded_app": "Recording paused to keep excluded apps out"
        default: "Nothing was recorded"
        }
    }

    /// "2:10 PM to 2:41 PM", or one side when the other is open. A break inside
    /// one minute has one time.
    static func breakTimes(
        fromMs: Int64?, toMs: Int64?, calendar: Calendar = .current, timeZone: TimeZone = .current,
        locale: Locale = .current
    ) -> String? {
        func date(_ ms: Int64) -> Date { Date(timeIntervalSince1970: Double(ms) / 1000) }
        var calendar = calendar
        calendar.timeZone = timeZone
        let time = Date.FormatStyle(date: .omitted, time: .shortened, locale: locale, calendar: calendar, timeZone: timeZone)
        let day = Date.FormatStyle(date: .abbreviated, time: .shortened, locale: locale, calendar: calendar, timeZone: timeZone)
        switch (fromMs, toMs) {
        case (let from?, let to?):
            let isSameDay = calendar.isDate(date(from), inSameDayAs: date(to))
            var style = isSameDay ? time : day
            if isSameDay, clocksChange(from: date(from), to: date(to), in: timeZone) { style = style.timeZone(.specificName(.short)) }
            let start = date(from).formatted(style), end = date(to).formatted(style)
            return start == end ? "At \(start)" : "\(start) to \(end)"
        case (let from?, nil): return "From \(date(from).formatted(day))"
        case (nil, let to?): return "Until \(date(to).formatted(day))"
        case (nil, nil): return nil
        }
    }

    /// An hour comes twice when the clocks go back, so both times need their zone.
    private static func clocksChange(from: Date, to: Date, in zone: TimeZone) -> Bool {
        zone.secondsFromGMT(for: from) != zone.secondsFromGMT(for: to)
    }

    // MARK: The player's texts

    struct Message: Equatable {
        let title: String
        let detail: String?
    }

    /// What stands in place of the picture. Nil when one is shown or still loading.
    static func message(
        for picture: LookbackModel.Picture, atMs: Int64, timeZone: TimeZone = .current, locale: Locale = .current
    ) -> Message? {
        switch picture {
        case .loading, .shown: nil
        case .fileMissing:
            Message(title: "Image file missing", detail: "The screenshot is listed, but its file could not be opened.")
        case .removed:
            Message(title: "Screenshot removed", detail: "It is no longer stored.")
        case .notSaved:
            Message(title: noPictureSaved, detail: nil)
        case .notRecorded(let gap):
            Message(
                title: breakText(gap.reasons.first { $0.fromMs <= atMs && atMs < $0.toMs }?.reason),
                detail: breakTimes(fromMs: gap.startMs, toMs: gap.endMs, timeZone: timeZone, locale: locale))
        }
    }

    /// What stands in place of the whole player.
    static func message(for phase: LookbackModel.Phase) -> Message? {
        switch phase {
        case .failed(let text): Message(title: "Failed to load", detail: text)
        case .nothingRecorded: Message(title: "Nothing has been recorded yet", detail: nil)
        case .opening, .paused, .playing, .atBreak, .atEnd: nil
        }
    }

    /// The short text beside the controls.
    static func notice(for phase: LookbackModel.Phase, sound: String?, isConnected: Bool) -> String? {
        // While the player opens, the text stands in the picture's place.
        if !isConnected { return phase == .opening ? nil : waiting }
        return phase == .atEnd ? "End of recording" : sound
    }

    static func loading(isConnected: Bool) -> String { isConnected ? "Loading…" : waiting }

    private static let waiting = "Waiting for Chronicle…"

    static func skipTitle(
        toMs: Int64, fromMs: Int64, timeZone: TimeZone = .current, locale: Locale = .current
    ) -> String {
        "Skip to next sound at \(clockText(toMs, near: fromMs, timeZone: timeZone, locale: locale))"
    }

    static func continueTitle(
        atMs: Int64, fromMs: Int64, timeZone: TimeZone = .current, locale: Locale = .current
    ) -> String {
        "Continue at \(clockText(atMs, near: fromMs, timeZone: timeZone, locale: locale))"
    }

    /// Both times get their date when their days differ.
    static func timeNotice(
        typedMs: Int64, openedMs: Int64, timeZone: TimeZone = .current, locale: Locale = .current
    ) -> String {
        var calendar = Calendar.current
        calendar.timeZone = timeZone
        func date(_ ms: Int64) -> Date { Date(timeIntervalSince1970: Double(ms) / 1000) }
        let isSameDay = calendar.isDate(date(typedMs), inSameDayAs: date(openedMs))
        var style = Date.FormatStyle(
            date: isSameDay ? .omitted : .abbreviated, time: .standard, locale: locale, timeZone: timeZone)
        if isSameDay, clocksChange(from: date(typedMs), to: date(openedMs), in: timeZone) {
            style = style.timeZone(.specificName(.short))
        }
        return "Nothing was recorded at \(date(typedMs).formatted(style)). Showing \(date(openedMs).formatted(style))."
    }

    /// The line under the "Go to" box. Nil for an empty box.
    static func understood(
        _ text: String, as time: Date?, timeZone: TimeZone = .current, locale: Locale = .current
    ) -> String? {
        if text.allSatisfy(\.isWhitespace) { return nil }
        guard let time else { return "Can't read that as a time" }
        return time.formatted(
            Date.FormatStyle(date: .abbreviated, time: .standard, locale: locale, timeZone: timeZone).weekday(.wide))
    }

    static func sideBySideTitle(isOn: Bool, displays: Int) -> String {
        if isOn { return "Show one display" }
        return displays > 2 ? "Show all displays" : "Show both displays"
    }

    /// `display` is the display's name, when the player shows several.
    static func pictureLabel(
        _ frame: ScreenFrame, display: String? = nil, timeZone: TimeZone = .current, locale: Locale = .current
    ) -> String {
        let time = dateText(frame.capturedAtMs, timeZone: timeZone, locale: locale)
        return "Screenshot \(display.map { "of \($0) " } ?? "")from \([frame.appName, frame.windowTitle, time].compactMap { $0 }.joined(separator: " — "))"
    }

    /// `isRecorded` is nil while that isn't known yet.
    static func stripValue(
        atMs: Int64, isRecorded: Bool?, timeZone: TimeZone = .current, locale: Locale = .current
    ) -> String {
        let date = dateText(atMs, timeZone: timeZone, locale: locale)
        return isRecorded.map { "\(date), \($0 ? "recorded" : "not recorded")" } ?? date
    }

    /// "Dec 24, 2026 at 2:10:05 PM"
    static func dateText(_ ms: Int64, timeZone: TimeZone = .current, locale: Locale = .current) -> String {
        Date(timeIntervalSince1970: Double(ms) / 1000)
            .formatted(Date.FormatStyle(date: .abbreviated, time: .standard, locale: locale, timeZone: timeZone))
    }

    /// The time alone, or with its date when `other` is on another day.
    private static func clockText(_ ms: Int64, near other: Int64, timeZone: TimeZone, locale: Locale) -> String {
        var calendar = Calendar.current
        calendar.timeZone = timeZone
        let date = Date(timeIntervalSince1970: Double(ms) / 1000)
        guard calendar.isDate(date, inSameDayAs: Date(timeIntervalSince1970: Double(other) / 1000)) else {
            return dateText(ms, timeZone: timeZone, locale: locale)
        }
        return date.formatted(Date.FormatStyle(date: .omitted, time: .standard, locale: locale, timeZone: timeZone))
    }
}
