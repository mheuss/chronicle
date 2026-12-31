import AppKit
import Foundation

/// The daemon calls the excluded apps model makes, so tests can use a fake.
@MainActor
protocol ExcludedAppsDaemonClient: AnyObject {
    func getExcludedApps() async throws -> ExcludedAppsResponse
    func setExcludedApps(_ ids: [String]) async throws -> ExcludedAppsResponse
}

extension DaemonConnection: ExcludedAppsDaemonClient {}

/// The reply to `get_excluded_apps` and `set_excluded_apps`.
struct ExcludedAppsResponse: Decodable, Sendable {
    let ok: Bool
    let bundleIds: [String]
}

/// A running app the user can add.
struct RunningApp: Equatable, Sendable {
    let bundleId: String
    let name: String
}

enum ExcludedAppsCopy {
    static let heading = "Excluded apps"
    static let explanation =
        "Chronicle doesn't record these apps' windows, or their sound once they're hidden. Sound from your speakers can still reach the microphone."
    static let footer =
        "Apps you add are hidden from the next picture on. What Chronicle saved before stays in your history."
    static let unavailable = "Can't load the list right now."
    static let settingsUnreadable =
        "Chronicle can't read its settings file right now. It keeps trying, and you can change this list once it can read the file."
    static let notSaved = "Chronicle couldn't save the list. The saved list is shown."
    static let unusableId = "This app has no bundle ID Chronicle can use, so it can't be added."
    static let tooMany = "The list holds more than 64 apps. Remove some, then try again."
    static let refused = "Chronicle refused this list. The saved list is shown."
}

/// The excluded app list, one change at a time. Every change sends the whole
/// list, and the list shown is the one the daemon replied with.
@MainActor @Observable
final class ExcludedAppsModel {
    static let chronicleId = "dev.heuss.chronicle.ui"
    static let maxApps = 64
    /// Names for the default ids, shown when the app isn't installed.
    static let knownNames: [String: String] = [
        "com.apple.Passwords": "Passwords",
        "com.apple.keychainaccess": "Keychain Access",
        "com.1password.1password": "1Password",
        "com.bitwarden.desktop": "Bitwarden",
        "me.proton.pass.electron": "Proton Pass",
    ]

    private(set) var ids: [String] = []
    private(set) var isBusy = false
    private(set) var error: String?
    private(set) var isUnavailable = false
    /// False until a read of the stored list succeeds. An edit made from a list
    /// read while the settings file was unreadable would replace the stored one.
    private(set) var canEdit = false
    /// The current hold kind from Status, such as "settings_unreadable".
    var currentHoldKind: @MainActor () -> String? = { nil }

    private let daemon: any ExcludedAppsDaemonClient
    private var lastHoldKind: String?

    init(daemon: any ExcludedAppsDaemonClient) {
        self.daemon = daemon
    }

    func load() async {
        guard !isBusy else { return }
        isBusy = true
        defer { isBusy = false }
        await read()
    }

    /// Status's hold changed. Leaving `settings_unreadable` reads the list
    /// again, and editing waits for that read.
    func holdChanged(to kind: String?) async {
        let was = lastHoldKind
        lastHoldKind = kind
        guard was == "settings_unreadable", kind != "settings_unreadable" else { return }
        canEdit = false
        await load()
    }

    func add(_ id: String) async {
        guard Self.isUsable(id) else {
            error = ExcludedAppsCopy.unusableId
            return
        }
        guard !ids.contains(id) else { return }
        await send(ids + [id])
    }

    func remove(_ id: String) async {
        await send(ids.filter { $0 != id })
    }

    func addChosenApp(at url: URL) async {
        guard let id = Bundle(url: url)?.bundleIdentifier else {
            error = ExcludedAppsCopy.unusableId
            return
        }
        await add(id)
    }

    /// The name to show for `id`: the installed app's, the default's, or the id.
    static func name(for id: String, installed: String?) -> String {
        installed ?? knownNames[id] ?? id
    }

    /// Running apps that aren't listed, leaving out Chronicle.
    static func addable(_ running: [RunningApp], listed: [String]) -> [RunningApp] {
        running.filter { $0.bundleId != chronicleId && !listed.contains($0.bundleId) }
    }

    /// Running apps with the regular activation policy and a bundle id.
    static func runningApps() -> [RunningApp] {
        NSWorkspace.shared.runningApplications.compactMap { app in
            guard app.activationPolicy == .regular, let id = app.bundleIdentifier else {
                return nil
            }
            return RunningApp(bundleId: id, name: app.localizedName ?? id)
        }
    }

    /// The same rule the daemon applies: 1 to 255 ASCII letters, digits, `.`,
    /// `-` or `_`, and never Chronicle's own id.
    static func isUsable(_ id: String) -> Bool {
        (1...255).contains(id.utf8.count)
            && id.utf8.allSatisfy { b in
                (b >= 0x30 && b <= 0x39) || (b >= 0x41 && b <= 0x5A) || (b >= 0x61 && b <= 0x7A)
                    || b == 0x2E || b == 0x2D || b == 0x5F
            }
            && id != chronicleId
    }

    private func read() async {
        do {
            let reply = try await daemon.getExcludedApps()
            ids = reply.bundleIds
            canEdit = reply.ok
            isUnavailable = false
            if !reply.ok { error = ExcludedAppsCopy.settingsUnreadable }
        } catch {
            ids = []
            canEdit = false
            isUnavailable = true
        }
    }

    private func send(_ list: [String]) async {
        guard canEdit, !isBusy else { return }
        isBusy = true
        error = nil
        defer { isBusy = false }
        do {
            let reply = try await daemon.setExcludedApps(list)
            if reply.ok {
                ids = reply.bundleIds
                return
            }
            let message =
                currentHoldKind() == "settings_unreadable"
                ? ExcludedAppsCopy.settingsUnreadable : ExcludedAppsCopy.notSaved
            // A reply that came too late can be a refusal for a list the
            // daemon did store, so show what it holds now.
            await read()
            error = message
        } catch IPCError.daemonError(_, code: .invalidRequest) {
            error = list.count > Self.maxApps ? ExcludedAppsCopy.tooMany : ExcludedAppsCopy.refused
        } catch {
            self.error = ExcludedAppsCopy.notSaved
        }
    }
}
