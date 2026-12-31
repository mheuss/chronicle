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
    /// Removes wait in the tab until the list fits, since the daemon refuses
    /// any list over 64. They aren't saved until then.
    static func tooMany(over: Int) -> String {
        over == 1
            ? "The list holds more than 64 apps. Remove 1 more to save it. Removes aren't saved until the list fits."
            : "The list holds more than 64 apps. Remove \(over) more to save it. Removes aren't saved until the list fits."
    }
    static let full = "The list holds 64 apps, the most it can. Remove one to add another."
    static let alreadyListed = "This app is already on the list."
    static let locked = "Chronicle couldn't read the saved list. Retry to edit it."
    static let noRunningApps = "No other running apps"
    static let busy = "Chronicle is still saving the list. Try again in a moment."
    static let refused = "Chronicle refused this list. The saved list is shown."
}

/// The excluded app list, one change at a time. Every change sends the whole
/// list, and the list shown is the one the daemon replied with. The exception
/// is a list over 64: removes then only shrink the list shown until it fits.
@MainActor @Observable
final class ExcludedAppsModel {
    nonisolated static let chronicleId = "dev.heuss.chronicle.ui"
    nonisolated static let maxApps = 64
    /// Names for the default ids, shown when the app isn't installed.
    nonisolated static let knownNames: [String: String] = [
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
    /// The hold left `settings_unreadable` while a request was out. The list
    /// is read again once it ends.
    private var needsRead = false

    init(daemon: any ExcludedAppsDaemonClient) {
        self.daemon = daemon
    }

    func load() async {
        guard !isBusy else { return }
        isBusy = true
        defer { isBusy = false }
        needsRead = false
        await read()
        await readIfNeeded()
    }

    /// Status's hold changed. Leaving `settings_unreadable` reads the list
    /// again, and editing waits for that read. With a request out, the read
    /// runs once it ends.
    func holdChanged(to kind: String?) async {
        let was = lastHoldKind
        lastHoldKind = kind
        guard was == "settings_unreadable", kind != "settings_unreadable" else { return }
        canEdit = false
        guard !isBusy else {
            needsRead = true
            return
        }
        await load()
    }

    func add(_ id: String) async {
        // A choice can land after the tab locked, such as from an open panel.
        guard canEdit, !isBusy else {
            if canEdit { error = ExcludedAppsCopy.busy }
            return
        }
        guard Self.isUsable(id) else {
            error = ExcludedAppsCopy.unusableId
            return
        }
        guard !ids.contains(id) else {
            error = ExcludedAppsCopy.alreadyListed
            return
        }
        guard ids.count < Self.maxApps else {
            error =
                ids.count == Self.maxApps
                ? ExcludedAppsCopy.full : ExcludedAppsCopy.tooMany(over: ids.count - Self.maxApps)
            return
        }
        await send(ids + [id])
    }

    /// Over 64, a remove only shrinks the list shown, and the list is sent
    /// once it fits.
    func remove(_ id: String) async {
        guard canEdit, !isBusy else { return }
        let rest = ids.filter { $0 != id }
        if rest.count > Self.maxApps {
            ids = rest
            error = ExcludedAppsCopy.tooMany(over: rest.count - Self.maxApps)
            return
        }
        await send(rest)
    }

    /// The hold kind in a Status reply, such as "settings_unreadable".
    nonisolated static func holdKind(_ status: StatusResponse?) -> String? {
        status?.data.exclusionHold?.kind
    }

    /// The name to show for `id`, looked up from the installed app.
    static func displayName(for id: String) -> String {
        displayName(for: id, at: NSWorkspace.shared.urlForApplication(withBundleIdentifier: id))
    }

    /// The name to show for `id`, installed at `url` if anywhere.
    static func displayName(for id: String, at url: URL?) -> String {
        let installed = url
            .map { FileManager.default.displayName(atPath: $0.path) }
            .map { $0.hasSuffix(".app") ? String($0.dropLast(4)) : $0 }
        return name(for: id, installed: installed)
    }

    func addChosenApp(at url: URL) async {
        guard canEdit, !isBusy else {
            if canEdit { error = ExcludedAppsCopy.busy }
            return
        }
        guard let id = Bundle(url: url)?.bundleIdentifier else {
            error = ExcludedAppsCopy.unusableId
            return
        }
        await add(id)
    }

    /// The name to show for `id`: the installed app's, the default's, or the id.
    nonisolated static func name(for id: String, installed: String?) -> String {
        installed ?? knownNames[id] ?? id
    }

    /// Running apps that aren't listed, leaving out Chronicle.
    /// Leaves out every Chronicle bundle, such as the UI and the daemon, and
    /// the apps already listed.
    nonisolated static func addable(_ running: [RunningApp], listed: [String]) -> [RunningApp] {
        running.filter { !isChronicle($0.bundleId) && !listed.contains($0.bundleId) }
    }

    nonisolated static func isChronicle(_ id: String) -> Bool {
        let id = id.lowercased()
        return id == "dev.heuss.chronicle" || id.hasPrefix("dev.heuss.chronicle.")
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
    nonisolated static func isUsable(_ id: String) -> Bool {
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
            error = reply.ok ? nil : ExcludedAppsCopy.settingsUnreadable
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
        let message: String
        do {
            let reply = try await daemon.setExcludedApps(list)
            if reply.ok {
                ids = reply.bundleIds
                await readIfNeeded()
                return
            }
            message =
                currentHoldKind() == "settings_unreadable"
                ? ExcludedAppsCopy.settingsUnreadable : ExcludedAppsCopy.notSaved
        } catch IPCError.daemonError(_, code: .invalidRequest) {
            message = ExcludedAppsCopy.refused
        } catch {
            message = ExcludedAppsCopy.notSaved
        }
        // Any failure may hide a list the daemon did store, such as a reply
        // that came too late, so show what it holds now.
        needsRead = false
        await read()
        await readIfNeeded()
        // A read that found the file unreadable shows an empty, locked list,
        // so its own text stays.
        if canEdit || isUnavailable { error = message }
    }

    private func readIfNeeded() async {
        while needsRead {
            needsRead = false
            await read()
        }
    }
}
