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
}
