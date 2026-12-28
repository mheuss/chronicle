#if CHRONICLE_ASSISTANTS
import AppKit

/// The app-owned assistant objects.
@MainActor @Observable
final class AssistantServices {
    enum QuitReply: Equatable { case now, later }

    static let defaultQuitLimit: Duration = .seconds(2)

    let gate: ApprovalGate
    let clearer: ClipboardClearer
    private(set) var setup: AssistantSetup?
    /// Goes up by one each time Quit asks the Assistants tab to close its add sheet.
    private(set) var closeSheetRequests = 0
    /// Earlier setups that were still cleaning up when a new one started.
    @ObservationIgnored private var pending: [AssistantSetup] = []
    @ObservationIgnored private let quitLimit: Duration

    init(daemon: any AssistantDaemonClient, approver: any Approver, pasteboard: any Pasteboard,
         quitLimit: Duration = AssistantServices.defaultQuitLimit) {
        gate = ApprovalGate(daemon: daemon, approver: approver)
        clearer = ClipboardClearer(pasteboard: pasteboard)
        self.quitLimit = quitLimit
    }

    /// The open setup, or a new one. Only the Assistants tab calls this.
    func startSetup() -> AssistantSetup {
        if let setup, setup.isOpen { return setup }
        if let setup, setup.cleanupPending { pending.append(setup) }
        pending.removeAll { !$0.cleanupPending }
        let fresh = AssistantSetup(gate: gate, clearer: clearer)
        setup = fresh
        return fresh
    }

    /// Chronicle's Quit. AppKit won't quit while a window shows a sheet that blocks termination, as
    /// the add sheet does. So this first asks the tab to close the add sheet, which ends its setup
    /// the way Cancel Setup does. It waits at most `quitLimit` for the sheet to go, then terminates.
    func quitClosingSheet(sheetOpen: @MainActor () -> Bool, terminate: @MainActor () -> Void) async {
        if sheetOpen() {
            closeSheetRequests += 1
            let clock = ContinuousClock()
            let deadline = clock.now.advanced(by: quitLimit)
            while sheetOpen() {
                let left = clock.now.duration(to: deadline)
                guard left > .zero else { break }
                do { try await Task.sleep(for: min(.milliseconds(10), left)) } catch { break }
            }
        }
        terminate()
    }

    /// Clears a token that is still on the clipboard, and says whether a setup needs time to end.
    func prepareToQuit() -> QuitReply {
        clearer.clearIfStillOurs()
        return unfinished.isEmpty ? .now : .later
    }

    /// The current setup when it is open or pending, plus earlier pending ones.
    private var unfinished: [AssistantSetup] {
        ((setup.map { [$0] } ?? []) + pending).filter { $0.isOpen || $0.cleanupPending }
    }

    /// Abandons every unfinished setup, waiting at most `quitLimit`. It never awaits the requests themselves.
    func finishQuit() async {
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
        let clock = ContinuousClock()
        let deadline = clock.now.advanced(by: quitLimit)
        while !slot.done {
            let left = clock.now.duration(to: deadline)
            guard left > .zero else { return }
            do { try await Task.sleep(for: min(.milliseconds(10), left)) } catch { return }
        }
    }
}

/// Gives an open assistant setup time to end before the app quits.
@MainActor
final class ChronicleAppDelegate: NSObject, NSApplicationDelegate {
    var assistants: AssistantServices?
    /// Closes the daemon connection. It runs after an open setup has ended, or after `quitLimit`.
    var disconnect: (@MainActor () -> Void)?

    private var quitInFlight = false

    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        terminateReply { sender.reply(toApplicationShouldTerminate: $0) }
    }

    /// The quit decision. For `.terminateLater`, `reply(true)` runs once, after the clean-up and the
    /// disconnect. A call made while a quit is running returns `.terminateLater` and drops its `reply`.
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
