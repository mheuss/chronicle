import Foundation

/// How the look-back strip maps clock times to points. The current time sits
/// in the middle.
struct StripScale: Equatable {
    static let shortest: Double = 5 * 60_000
    static let longest: Double = 24 * 3_600_000

    var centerMs: Int64
    private(set) var spanMs: Double
    var width: Double

    init(centerMs: Int64, spanMs: Double, width: Double) {
        self.centerMs = centerMs
        self.spanMs = min(max(spanMs, Self.shortest), Self.longest)
        self.width = max(width, 1)
    }

    var fromMs: Int64 { centerMs - Int64(spanMs / 2) }
    var toMs: Int64 { centerMs + Int64(spanMs / 2) }

    func x(of ms: Int64) -> Double { width / 2 + Double(ms - centerMs) / spanMs * width }
    func ms(at x: Double) -> Int64 { centerMs + ms(across: x - width / 2) }
    func ms(across points: Double) -> Int64 { Int64((points / width * spanMs).rounded()) }

    /// `factor` over 1 shows less time.
    mutating func zoom(by factor: Double) {
        guard factor.isFinite, factor > 0 else { return }
        spanMs = min(max(spanMs / factor, Self.shortest), Self.longest)
    }

    /// The labeled times in view, on round clock times in `calendar`.
    func labels(calendar: Calendar) -> [Int64] {
        let steps: [Double] = [1, 2, 5, 10, 15, 30, 60, 120, 180, 360].map { $0 * 60_000 }
        let step = steps.first { $0 / spanMs * width >= 90 } ?? steps[steps.count - 1]
        let start = Date(timeIntervalSince1970: Double(fromMs) / 1000)
        if step >= 3_600_000 { return hourLabels(every: Int(step / 3_600_000), from: start, calendar: calendar) }
        let midnight = Int64(calendar.startOfDay(for: start).timeIntervalSince1970 * 1000)
        let first = Int64((Double(fromMs - midnight) / step).rounded(.up))
        return (first...).lazy.map { midnight + $0 * Int64(step) }.prefix { $0 <= toMs }.map { $0 }
    }

    /// Counts the hours of the clock, so they stay round on a day that is an hour
    /// longer or shorter.
    private func hourLabels(every step: Int, from start: Date, calendar: Calendar) -> [Int64] {
        var labels: [Int64] = []
        var day = calendar.startOfDay(for: start)
        while Int64(day.timeIntervalSince1970 * 1000) <= toMs {
            for hour in stride(from: 0, to: 24, by: step) {
                guard let time = calendar.date(bySettingHour: hour, minute: 0, second: 0, of: day),
                      calendar.component(.hour, from: time) == hour else { continue }
                let ms = Int64(time.timeIntervalSince1970 * 1000)
                if fromMs <= ms, ms <= toMs { labels.append(ms) }
            }
            guard let next = calendar.date(byAdding: .day, value: 1, to: day) else { break }
            // A day can begin at 1:00.
            day = calendar.startOfDay(for: next)
        }
        return labels
    }
}
