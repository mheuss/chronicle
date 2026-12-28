import AppKit

/// The connected displays, from left to right.
struct ConnectedDisplays: Equatable {
    struct Screen: Equatable {
        let id: String
        let name: String
        let minX: Double
    }

    let order: [String]
    let names: [String: String]

    init(_ screens: [Screen]) {
        let sorted = screens.sorted { ($0.minX, $0.id) < ($1.minX, $1.id) }
        order = sorted.map(\.id)
        names = Dictionary(sorted.map { ($0.id, $0.name) }, uniquingKeysWith: { first, _ in first })
    }

    @MainActor
    static func now() -> ConnectedDisplays {
        ConnectedDisplays(NSScreen.screens.compactMap { screen in
            screen.displayId.map { Screen(id: $0, name: screen.localizedName, minX: screen.frame.minX) }
        })
    }
}
