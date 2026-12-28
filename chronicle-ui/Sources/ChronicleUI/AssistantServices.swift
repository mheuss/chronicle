#if CHRONICLE_ASSISTANTS
import AppKit

/// The app-owned assistant objects every window shares.
@MainActor @Observable
final class AssistantServices {
    enum QuitReply: Equatable { case now, later }

    static let quitLimit: Duration = .seconds(2)

    let gate: ApprovalGate
    let clearer: ClipboardClearer
    private(set) var setup: AssistantSetup?
    /// Earlier setups abandoned while their add was in flight.
    @ObservationIgnored private var pending: [AssistantSetup] = []
    @ObservationIgnored private let quitLimit: Duration

    init(daemon: any AssistantDaemonClient, approver: any Approver, pasteboard: any Pasteboard,
         quitLimit: Duration = AssistantServices.quitLimit) {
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

    /// Clears a token that is still on the clipboard, and says whether a setup needs time to end.
    func prepareToQuit() -> QuitReply {
        clearer.clearIfStillOurs()
        return unfinished.isEmpty ? .now : .later
    }

    /// The current setup when it is open or pending, plus earlier pending ones.
    private var unfinished: [AssistantSetup] {
        ((setup.map { [$0] } ?? []) + pending).filter { $0.isOpen || $0.cleanupPending }
    }

    /// The whole quit: end an open setup, then disconnect.
    func quit(disconnect: @MainActor () -> Void) async {
        if prepareToQuit() == .later { await finishQuit() }
        disconnect()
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
            try? await Task.sleep(for: min(.milliseconds(10), left))
        }
    }
}

/// Gives an open assistant setup time to end before the app quits.
@MainActor
final class ChronicleAppDelegate: NSObject, NSApplicationDelegate {
    var assistants: AssistantServices?
    /// Closes the daemon connection. It runs after an open setup has ended.
    var disconnect: (@MainActor () -> Void)?

    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        guard let assistants, assistants.prepareToQuit() == .later else {
            disconnect?()
            return .terminateNow
        }
        Task { @MainActor in
            await assistants.quit(disconnect: { self.disconnect?() })
            sender.reply(toApplicationShouldTerminate: true)
        }
        return .terminateLater
    }
}
#endif
