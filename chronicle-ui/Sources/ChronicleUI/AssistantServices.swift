#if CHRONICLE_ASSISTANTS
import AppKit

/// The time source for the quit deadline. `now` is the time since the clock's own start.
protocol QuitClock: Sendable {
    var now: Duration { get }
    func sleep(for duration: Duration) async throws
}

struct ContinuousQuitClock: QuitClock {
    private let start = ContinuousClock.now
    var now: Duration { start.duration(to: ContinuousClock.now) }
    func sleep(for duration: Duration) async throws { try await Task.sleep(for: duration) }
}

/// The app-owned assistant objects.
@MainActor @Observable
final class AssistantServices {
    enum QuitReply: Equatable { case now, later }

    static let defaultQuitLimit: Duration = .seconds(2)

    let gate: ApprovalGate
    let clearer: ClipboardClearer
    let owners: any ClientOwnerStore
    let locks = ClientLocks()
    let status: ClientSetupStatus
    private(set) var quitting = false
    private(set) var setup: AssistantSetup?
    /// Goes up by one each time Quit asks the Assistants tab to close its add sheet.
    private(set) var closeSheetRequests = 0
    /// Earlier setups that were still cleaning up when a new one started.
    @ObservationIgnored private var pending: [AssistantSetup] = []
    /// Unfinished setups with a write running when the quit began. A called-off quit records each landed
    /// write's owner, at any stage, unless the client already has one.
    @ObservationIgnored private var quitWrites: [AssistantSetup] = []
    @ObservationIgnored private let quitLimit: Duration
    /// Set by `beginQuit()`, once per quit. The sheet wait and the clean-up wait both end here.
    @ObservationIgnored private var quitDeadline: Duration?
    @ObservationIgnored private let quitClock: any QuitClock
    @ObservationIgnored private let runner: any ProcessRunning
    @ObservationIgnored private let desktopWriter: DesktopConfigWriter
    @ObservationIgnored private let registrar: ClaudeCodeRegistrar

    init(daemon: any AssistantDaemonClient, approver: any Approver, pasteboard: any Pasteboard,
         owners: any ClientOwnerStore = InMemoryOwnerStore(),
         runner: any ProcessRunning = ProcessRunner(),
         desktopFolder: String = DesktopConfigWriter.defaultFolder(),
         desktopFiles: any ConfigFileOps = PosixConfigFileOps(),
         desktopRunning: any RunningAppCheck = WorkspaceRunningAppCheck(),
         home: String = NSHomeDirectory(),
         environment: [String: String] = ProcessInfo.processInfo.environment,
         claudeCandidates: [String]? = nil,
         quitLimit: Duration = AssistantServices.defaultQuitLimit,
         quitClock: any QuitClock = ContinuousQuitClock()) {
        gate = ApprovalGate(daemon: daemon, approver: approver)
        clearer = ClipboardClearer(pasteboard: pasteboard)
        self.owners = owners
        self.runner = runner
        self.quitLimit = quitLimit
        self.quitClock = quitClock
        desktopWriter = DesktopConfigWriter(folder: desktopFolder, files: desktopFiles, running: desktopRunning)
        let registrar = ClaudeCodeRegistrar(runner: runner, home: home, environment: environment,
                                            candidates: claudeCandidates)
        self.registrar = registrar
        status = ClientSetupStatus(desktopFolder: desktopFolder, home: home, environment: environment,
                                   claudeFound: { [registrar] in registrar.findCLI() != nil })
    }

    func writer(for client: AssistantClient) -> any ClientWriter {
        switch client {
        case .claudeDesktop: return desktopWriter
        case .claudeCode: return registrar
        }
    }

    /// Enters the quitting state, once per quit: sets the one quit deadline, clears the owner of any client a write
    /// is running for, and ends every claude child. It never takes a client lock.
    func beginQuit() {
        guard !quitting else { return }
        quitting = true
        quitDeadline = quitClock.now + quitLimit
        quitWrites = unfinished.filter { $0.writingTo != nil }
        for setup in quitWrites {
            if let client = setup.writingTo { owners.clearOwner(of: client) }
        }
        runner.terminateAll()
    }

    /// Sleeps in short steps until `done`, the quit deadline, or a cancel.
    private func waitUntilQuitDeadline(_ done: @MainActor () -> Bool) async {
        let deadline = quitDeadline ?? quitClock.now + quitLimit
        while !done() {
            let left = deadline - quitClock.now
            guard left > .zero else { return }
            do { try await quitClock.sleep(for: min(.milliseconds(10), left)) } catch { return }
        }
    }

    /// The open setup, or a new one. Only the Assistants tab calls this.
    func startSetup() -> AssistantSetup {
        if let setup, setup.isOpen { return setup }
        if let setup, setup.cleanupPending { pending.append(setup) }
        pending.removeAll { !$0.cleanupPending }
        let fresh = AssistantSetup(gate: gate, clearer: clearer, owners: owners, locks: locks,
                                   isQuitting: { [weak self] in self?.quitting ?? false })
        setup = fresh
        return fresh
    }

    /// AppKit won't quit over a sheet that blocks termination, so this has the tab close the add
    /// sheet first. It waits at most until the quit deadline. A sheet still open then would make AppKit
    /// refuse the terminate, so the quit is called off and the app keeps working.
    func quitClosingSheet(sheetOpen: @MainActor () -> Bool, terminate: @MainActor () -> Void) async {
        beginQuit()
        if sheetOpen() {
            closeSheetRequests += 1
            await waitUntilQuitDeadline { !sheetOpen() }
            if sheetOpen() {
                cancelQuit()
                NSSound.beep()
                return
            }
        }
        terminate()
    }

    /// Leaves the quitting state, for a quit that won't happen. A setup cancelled or ended during the quit stays
    /// as it ended. A write that landed during the quit still gets its owner, unless the client already has one.
    func cancelQuit() {
        guard quitting else { return }
        quitting = false
        runner.reopen()
        let open = unfinished.filter(\.isOpen)
        for setup in open + quitWrites.filter({ s in !open.contains { $0 === s } }) { setup.quitCalledOff() }
        quitWrites = []
    }

    /// Clears a token that is still on the clipboard, and says whether a setup needs time to end.
    func prepareToQuit() -> QuitReply {
        beginQuit()
        clearer.clearIfStillOurs()
        return unfinished.isEmpty ? .now : .later
    }

    private var unfinished: [AssistantSetup] {
        ((setup.map { [$0] } ?? []) + pending).filter { $0.isOpen || $0.cleanupPending }
    }

    /// Abandons every unfinished setup, waiting at most until the quit deadline. It never awaits the requests themselves.
    func finishQuit() async {
        beginQuit()
        let setups = unfinished
        guard !setups.isEmpty else { return }
        final class Slot { var done = false }
        let slot = Slot()
        Task { @MainActor in
            for setup in setups {
                await setup.abandon()
                await setup.waitUntilSettled()
            }
            slot.done = true
        }
        await waitUntilQuitDeadline { slot.done }
    }
}

/// Gives an open assistant setup time to end before the app quits.
@MainActor
final class ChronicleAppDelegate: NSObject, NSApplicationDelegate {
    var assistants: AssistantServices?
    /// Closes the daemon connection. It runs after an open setup has ended, or by the quit deadline.
    var disconnect: (@MainActor () -> Void)?

    private var quitInFlight = false

    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        terminateReply { sender.reply(toApplicationShouldTerminate: $0) }
    }

    /// The quit decision. For `.terminateLater`, `reply(true)` runs once, after clean-up or by the quit deadline, then
    /// the disconnect. A call made while a quit is running returns `.terminateLater` and drops its `reply`.
    func terminateReply(reply: @escaping @MainActor (Bool) -> Void) -> NSApplication.TerminateReply {
        guard !quitInFlight else { return .terminateLater }
        guard let assistants, assistants.prepareToQuit() == .later else {
            disconnect?()
            return .terminateNow
        }
        quitInFlight = true
        Task { @MainActor in
            await assistants.finishQuit()
            self.disconnect?()
            reply(true)
        }
        return .terminateLater
    }
}
#endif
