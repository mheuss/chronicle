#if CHRONICLE_ASSISTANTS
import Foundation

/// The hand-over step's buttons and keys, as pure functions of whether the token was handed over.
enum HandoverStep {
    enum Action: Equatable { case copy, done, cancelSetup }

    static func showsCancel(handedOver: Bool) -> Bool { !handedOver }
    static func showsCopy(handedOver: Bool) -> Bool { !handedOver }
    static func doneEnabled(handedOver: Bool) -> Bool { handedOver }
    static func escape(handedOver: Bool) -> Action { handedOver ? .done : .cancelSetup }
    static func defaultAction(handedOver: Bool) -> Action { handedOver ? .done : .copy }
}

/// The add sheet's Escape key, before any hand-over.
enum AddSheet {
    enum Action: Equatable { case cancel }

    static func escape(stage: AssistantSetup.Stage) -> Action { .cancel }
}

/// One add, from the Add click to its end. Identifiable by object, so a sheet can show it.
@MainActor @Observable
final class AssistantSetup: Identifiable {
    enum Stage: Equatable { case editing, approving, adding, handingOver, done, abandoned }

    private(set) var stage: Stage = .editing
    private(set) var failure: AssistantFailure?
    private(set) var copyFailed = false
    private(set) var socketPathTooLong = false
    private(set) var addedName = ""
    private(set) var handover: TokenHandover?
    /// True after an abandon during `.adding`, or during `.handingOver` before the hand-over,
    /// until the late add reply or the remove has been handled.
    private(set) var cleanupPending = false
    /// True when an abandon may have left the assistant behind: its remove failed, or the
    /// add's reply was lost or unreadable. The assistant may still be on the list.
    private(set) var abandonFailed = false

    var isOpen: Bool { stage != .done && stage != .abandoned }
    var handedOver: Bool { handover?.handedOver ?? false }

    @ObservationIgnored private let gate: ApprovalGate
    @ObservationIgnored private let clearer: ClipboardClearer

    init(gate: ApprovalGate, clearer: ClipboardClearer) {
        self.gate = gate
        self.clearer = clearer
    }

    func add(name: String, limits: AssistantLimits) async {
        guard stage == .editing else { return }
        failure = nil
        stage = .approving
        let outcome = await gate.add(name: name, limits: limits) { [weak self] in
            if self?.stage == .approving { self?.stage = .adding }
        }
        if stage == .abandoned {
            switch outcome {
            case .added(let late, _):
                if !(await late.abandon()) { abandonFailed = true }
            case .failed(.mayHaveBeenAdded), .failed(.unreadable):
                // The add may have landed, and its reply can't say which assistant to remove.
                abandonFailed = true
            default:
                break
            }
            cleanupPending = false
            return
        }
        switch outcome {
        case .added(let handover, let tooLong):
            self.handover = handover
            socketPathTooLong = tooLong
            addedName = name
            stage = .handingOver
        case .failed(let f):
            // An unreadable reply may hide an add that landed.
            failure = f == .unreadable ? .mayHaveBeenAdded : f
            stage = .editing
        case .busy, .refused, .cancelled:
            stage = .editing
        }
    }

    func copy() {
        guard stage == .handingOver, !handedOver, let handover else { return }
        copyFailed = !handover.copy(using: clearer)
    }

    /// For a hand-over that doesn't use the clipboard.
    func takeToken() -> AssistantToken? {
        guard stage == .handingOver else { return nil }
        return handover?.take()
    }

    func finish() {
        guard stage == .handingOver, handedOver else { return }
        stage = .done
    }

    /// Returns once an abandon's clean-up is done: the late add reply handled, or the remove returned.
    /// Returns early if its task is cancelled.
    func waitUntilSettled() async {
        while cleanupPending {
            do { try await Task.sleep(for: .milliseconds(10)) } catch { return }
        }
    }

    /// Ends the setup at whatever stage it is in. Safe to call more than once.
    func abandon() async {
        switch stage {
        case .editing:
            stage = .abandoned
        case .approving:
            stage = .abandoned
            gate.cancel()
        case .adding:
            stage = .abandoned
            cleanupPending = true
        case .handingOver:
            if handedOver { stage = .done; return }
            stage = .abandoned
            cleanupPending = true
            if let handover, !(await handover.abandon()) { abandonFailed = true }
            cleanupPending = false
        case .done, .abandoned:
            return
        }
    }
}
#endif
