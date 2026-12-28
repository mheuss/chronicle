#if CHRONICLE_ASSISTANTS
import AppKit

/// The pasteboard calls the clearer makes. There is no read of the contents.
@MainActor
protocol Pasteboard: AnyObject {
    var changeCount: Int { get }
    func prepareForNewContents(currentHostOnly: Bool) -> Int
    func write(string: String, markerTypes: [String]) -> Bool
    func clearContents() -> Int
}

@MainActor
final class GeneralPasteboard: Pasteboard {
    private let board = NSPasteboard.general

    var changeCount: Int { board.changeCount }

    func prepareForNewContents(currentHostOnly: Bool) -> Int {
        board.prepareForNewContents(with: currentHostOnly ? .currentHostOnly : [])
    }

    func write(string: String, markerTypes: [String]) -> Bool {
        let item = NSPasteboardItem()
        guard item.setString(string, forType: .string) else { return false }
        for type in markerTypes {
            guard item.setData(Data(), forType: NSPasteboard.PasteboardType(type)) else { return false }
        }
        return board.writeObjects([item])
    }

    func clearContents() -> Int { board.clearContents() }
}

/// Puts a token on the clipboard and later clears it. It clears only Chronicle's own item.
@MainActor
final class ClipboardClearer {
    static let clearAfter: Duration = .seconds(60)
    static let markerTypes = ["org.nspasteboard.ConcealedType", "org.nspasteboard.TransientType"]

    private let pasteboard: any Pasteboard
    private let sleep: @MainActor (Duration) async -> Void
    private var owned: Int?
    private var timer: Task<Void, Never>?
    /// Keeps App Nap from delaying the clear while it is pending.
    private var awake: (any NSObjectProtocol)?

    init(pasteboard: any Pasteboard,
         sleep: @escaping @MainActor (Duration) async -> Void = { try? await Task.sleep(for: $0) }) {
        self.pasteboard = pasteboard
        self.sleep = sleep
    }

    #if DEBUG
    var ownedCountForTesting: Int? { owned }
    var hasTimerForTesting: Bool { timer != nil }
    var holdsAwakeForTesting: Bool { awake != nil }
    private(set) var awakeBeginsForTesting = 0
    /// Timer runs that have ended, cancelled ones included.
    private(set) var timerEndsForTesting = 0
    #endif

    func copy(_ token: AssistantToken) -> Bool {
        let count = pasteboard.prepareForNewContents(currentHostOnly: true)
        let written = token.withSecret { pasteboard.write(string: $0, markerTypes: Self.markerTypes) }
        guard written else { return false }
        owned = count
        timer?.cancel()
        if awake == nil {
            awake = ProcessInfo.processInfo.beginActivity(
                options: .userInitiatedAllowingIdleSystemSleep, reason: "Clearing a copied token")
            #if DEBUG
            awakeBeginsForTesting += 1
            #endif
        }
        timer = Task { [weak self, sleep] in
            await sleep(Self.clearAfter)
            #if DEBUG
            defer { self?.timerEndsForTesting += 1 }
            #endif
            guard !Task.isCancelled else { return }
            self?.clearIfStillOurs()
            self?.timer = nil
            self?.endAwake()
        }
        return true
    }

    private func endAwake() {
        if let awake { ProcessInfo.processInfo.endActivity(awake) }
        awake = nil
    }

    /// Clears the clipboard when the item on it is still the one Chronicle wrote.
    func clearIfStillOurs() {
        defer { owned = nil }
        guard let owned, pasteboard.changeCount == owned else { return }
        _ = pasteboard.clearContents()
    }
}
#endif
