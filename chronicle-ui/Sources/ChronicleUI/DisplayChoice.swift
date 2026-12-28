/// Which display the look-back player opens on, and what each is called.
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

    /// Connected displays keep `connected`'s order. The rest follow by id. A display in
    /// `standIns` values takes the place of the id it stands in for, so a pane keeps its side.
    static func ordered(_ ids: some Collection<String>, connected: [String], standIns: [String: String] = [:]) -> [String] {
        var placed: [String] = []
        for id in connected {
            guard let shown = ids.contains(id) ? id : standIns[id].flatMap({ ids.contains($0) ? $0 : nil }),
                !placed.contains(shown)
            else { continue }
            placed.append(shown)
        }
        func key(_ id: String) -> String {
            sorted([id] + standIns.filter { $0.value == id }.map(\.key)).first ?? id
        }
        let rest = ids.filter { !placed.contains($0) }.map { (key: key($0), id: $0) }
        return placed + rest.sorted { ($0.key.count, $0.key, $0.id) < ($1.key.count, $1.key, $1.id) }.map(\.id)
    }

    /// The macOS name of a connected display, and "Display 1", "Display 2" for
    /// the others.
    static func names(_ ids: some Collection<String>, connected: [String: String]) -> [String: String] {
        var names = connected.filter { ids.contains($0.key) }
        for (index, id) in sorted(ids.filter { connected[$0] == nil }).enumerated() {
            names[id] = "Display \(index + 1)"
        }
        return names
    }

    /// Ids are numbers stored as text, so 9 comes before 10.
    private static func sorted(_ ids: some Collection<String>) -> [String] {
        ids.sorted { ($0.count, $0) < ($1.count, $1) }
    }
}
