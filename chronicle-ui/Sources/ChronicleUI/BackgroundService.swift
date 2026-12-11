import Foundation
import ServiceManagement
import os

/// The SMAppService calls `BackgroundService` needs, so tests can pass a fake.
@MainActor
protocol LoginService: AnyObject {
    var status: SMAppService.Status { get }
    func register() throws
    func unregister() async throws
}

extension SMAppService: LoginService {}

/// Registers the capture daemon's launch agent and the UI's login item, and
/// keeps both in line with the stored on/off choice.
@MainActor @Observable
final class BackgroundService {
    nonisolated static let agentPlist = "dev.heuss.chronicle.daemon.plist"
    nonisolated static let enabledKey = "backgroundCaptureEnabled"
    nonisolated static let fingerprintKey = "registeredFingerprint"
    private static let logger = Logger(subsystem: "dev.heuss.chronicle", category: "ui")

    @ObservationIgnored private let agent: LoginService
    @ObservationIgnored private let mainApp: LoginService
    @ObservationIgnored private let defaults: UserDefaults
    @ObservationIgnored private let fingerprint: String
    @ObservationIgnored private let isInApplicationsFolder: Bool
    @ObservationIgnored private var tail: Task<Void, Never>?
    @ObservationIgnored private var pending = 0

    private(set) var agentStatus: SMAppService.Status
    private(set) var lastError: String?
    private(set) var isBusy = false
    private(set) var isEnabled: Bool
    /// True for `startingWindow` after background capture turns on, or after
    /// launch if it was already on. While it holds, a daemon that isn't
    /// connected reads as starting, unless it stopped answering (design
    /// §6.1). The flip to false is what redraws a view once the window ends.
    private(set) var startingWindowOpen = false
    /// How long a missing daemon still reads as starting.
    static let defaultStartingWindow: Duration = .seconds(60)
    let startingWindow: Duration
    @ObservationIgnored private var startingWindowTask: Task<Void, Never>?
    /// Called right after the agent registers, from the toggle or a launch or
    /// activation reconcile. `ChronicleApp` points it at
    /// `DaemonConnection.reconnectNow`, so a new daemon is reached without
    /// waiting out the backoff (design §6.4).
    @ObservationIgnored var onAgentRegistered: (@MainActor () -> Void)?

    init(agent: LoginService? = nil,
         mainApp: LoginService? = nil,
         defaults: UserDefaults = .standard,
         fingerprint: String? = nil,
         isInApplicationsFolder: Bool? = nil,
         startingWindow: Duration = BackgroundService.defaultStartingWindow) {
        let agent = agent ?? SMAppService.agent(plistName: Self.agentPlist)
        self.agent = agent
        self.mainApp = mainApp ?? SMAppService.mainApp
        self.defaults = defaults
        self.fingerprint = fingerprint ?? Self.currentFingerprint()
        self.isInApplicationsFolder = isInApplicationsFolder ?? Self.bundleIsInApplicationsFolder()
        self.agentStatus = agent.status
        self.isEnabled = defaults.object(forKey: Self.enabledKey) as? Bool ?? true
        self.startingWindow = startingWindow
        if isEnabled { openStartingWindow() }
    }

    func reconcileOnLaunch() async {
        await enqueue(allowOutsideApplications: false)
    }

    func setEnabled(_ on: Bool) async {
        isEnabled = on
        if on { openStartingWindow() } else { closeStartingWindow() }
        defaults.set(on, forKey: Self.enabledKey)
        await enqueue(allowOutsideApplications: true)
    }

    /// Open the window now and close it after `startingWindow`, on the
    /// continuous clock, so time the Mac spends asleep counts.
    private func openStartingWindow() {
        startingWindowTask?.cancel()
        startingWindowOpen = true
        let wait = startingWindow
        startingWindowTask = Task { [weak self] in
            try? await Task.sleep(for: wait)
            guard !Task.isCancelled, let self else { return }
            self.startingWindowOpen = false
        }
    }

    private func closeStartingWindow() {
        startingWindowTask?.cancel()
        startingWindowTask = nil
        startingWindowOpen = false
    }

    func refreshStatus() {
        agentStatus = agent.status
    }

    /// Runs one reconcile at a time, in call order. The SDK makes re-registering
    /// safe only after the async unregister completes, and the old daemon holds
    /// the instance lock until it exits.
    private func enqueue(allowOutsideApplications: Bool) async {
        pending += 1
        isBusy = true
        let previous = tail
        let next = Task {
            await previous?.value
            await reconcile(allowOutsideApplications: allowOutsideApplications)
        }
        tail = next
        await next.value
        pending -= 1
        isBusy = pending > 0
    }

    private func reconcile(allowOutsideApplications: Bool) async {
        defer { agentStatus = agent.status }
        if isEnabled && !(isInApplicationsFolder || allowOutsideApplications) { return }
        lastError = nil

        guard isEnabled else {
            for service in [agent, mainApp]
            where service.status == .enabled || service.status == .requiresApproval {
                await attempt { try await service.unregister() }
            }
            if agent.status == .notRegistered {
                defaults.removeObject(forKey: Self.fingerprintKey)
            }
            return
        }

        switch agent.status {
        // A clean Mac has no Background Task Management record for an agent
        // that was never registered, and reports it as notFound.
        case .notRegistered, .notFound:
            if await attempt({ try self.agent.register() }) {
                recordFingerprint()
                onAgentRegistered?()
            }
        case .enabled where defaults.string(forKey: Self.fingerprintKey) != fingerprint:
            if await attempt({ try await self.agent.unregister() }),
               await attempt({ try self.agent.register() }) {
                recordFingerprint()
                onAgentRegistered?()
            }
        default:
            break
        }

        if mainApp.status == .notRegistered {
            await attempt { try self.mainApp.register() }
        }
    }

    @discardableResult
    private func attempt(_ operation: () async throws -> Void) async -> Bool {
        do {
            try await operation()
            return true
        } catch {
            report(error.localizedDescription)
            return false
        }
    }

    private func report(_ message: String) {
        lastError = message
        Self.logger.error("\(message, privacy: .public)")
    }

    private func recordFingerprint() {
        defaults.set(fingerprint, forKey: Self.fingerprintKey)
    }

    nonisolated static func statusLabel(_ status: SMAppService.Status)
        -> (text: String, offersLoginItems: Bool) {
        switch status {
        case .enabled: ("On", false)
        case .requiresApproval: ("Needs approval in System Settings", true)
        case .notRegistered: ("Off", false)
        case .notFound: ("Not registered", false)
        @unknown default: ("Unknown", false)
        }
    }

    /// `CFBundleVersion` changes only with a new commit, so the daemon binary's
    /// and plist's modification time and size are folded in to catch a rebuild.
    nonisolated static func currentFingerprint(bundle: Bundle = .main) -> String {
        let version = bundle.object(forInfoDictionaryKey: "CFBundleVersion") as? String ?? "0"
        let contents = bundle.bundleURL.appendingPathComponent("Contents")
        let files = ["MacOS/chronicle-daemon", "Library/LaunchAgents/\(agentPlist)"]
        let parts = files.map { path -> String in
            let attributes = try? FileManager.default.attributesOfItem(
                atPath: contents.appendingPathComponent(path).path)
            let mtime = (attributes?[.modificationDate] as? Date)?.timeIntervalSince1970 ?? 0
            let size = (attributes?[.size] as? NSNumber)?.int64Value ?? 0
            return "\(mtime)-\(size)"
        }
        return ([version] + parts).joined(separator: "|")
    }

    nonisolated static func bundleIsInApplicationsFolder(
        bundleURL: URL = Bundle.main.bundleURL) -> Bool {
        let parent = bundleURL.deletingLastPathComponent().standardizedFileURL.path
        let userApplications = FileManager.default.homeDirectoryForCurrentUser
            .appendingPathComponent("Applications").standardizedFileURL.path
        return parent == "/Applications" || parent == userApplications
    }
}
