/// Which display the look-back player opens on.
enum DisplayChoice {
    /// For a result with no display of its own, such as an audio result.
    /// `recordedThen` holds the displays recorded at that time.
    static func forTime(
        recordedThen: Set<String>, lastViewed: String?, main: String?, nearestPicture: String?
    ) -> String? {
        let order = [lastViewed, main, nearestPicture].compactMap { $0 }
        return order.first(where: recordedThen.contains) ?? order.first
    }

    /// For "Look Back". `newestPicture` holds the newest picture's time for each
    /// display that has one.
    static func forLatest(pointer: String?, main: String?, newestPicture: [String: Int64]) -> String? {
        [pointer, main].compactMap { $0 }.first { newestPicture[$0] != nil }
            ?? sorted(newestPicture.keys).max { newestPicture[$0]! < newestPicture[$1]! }
    }

    /// Ids are numbers stored as text, so 9 comes before 10.
    private static func sorted(_ ids: some Collection<String>) -> [String] {
        ids.sorted { ($0.count, $0) < ($1.count, $1) }
    }
}
