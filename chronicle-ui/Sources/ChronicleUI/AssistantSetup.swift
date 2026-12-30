#if CHRONICLE_ASSISTANTS
import Foundation

/// The hand-over step's buttons and keys, as pure functions of whether the token was handed over
/// and whether a write is running.
enum HandoverStep {
    enum Action: Equatable { case copy, done, cancelSetup, setUp(AssistantClient) }

    static func showsCancel(handedOver: Bool) -> Bool { !handedOver }
    static func showsClientButtons(handedOver: Bool) -> Bool { !handedOver }
    /// Copy Token and both client buttons wait while a client write runs.
    static func actionsEnabled(writing: Bool) -> Bool { !writing }
    static func showsCopy(handedOver: Bool) -> Bool { !handedOver }
    static func doneEnabled(handedOver: Bool) -> Bool { handedOver }
    static func escape(handedOver: Bool) -> Action { handedOver ? .done : .cancelSetup }
    static func defaultAction(handedOver: Bool) -> Action { handedOver ? .done : .copy }
}

/// One add, from the Add click to its end. Identifiable by object, so a sheet can show it.
@MainActor @Observable
final class AssistantSetup: Identifiable {
    enum Stage: Equatable { case editing, approving, adding, handingOver, done, abandoned }

    private(set) var stage: Stage = .editing
    private(set) var failure: AssistantFailure?
    private(set) var copyFailed = false
    private(set) var socketPathTooLong = false
    private var redactedAddedName = RedactedText("")
    private(set) var handover: TokenHandover?
    /// True while an abandon is cleaning up: waiting for the late add reply, a running write,
    /// or the remove. A quit that cuts off a write skips the clean-up.
    private(set) var cleanupPending = false
    /// True when an abandon may have left the assistant behind: a failed remove, a lost or unreadable
    /// add reply, or a cancelled wait for a write. It stays false when quit skips the remove for a cut-off write.
    private(set) var abandonFailed = false

    private(set) var lastWriteFailure: ClientWriteFailure?
    private(set) var wroteTo: AssistantClient?
    /// True from a `setUp` call until it ends, lock wait included. Copy and a second `setUp` refuse while it is set.
    private(set) var writePending = false
    private(set) var writingTo: AssistantClient?
    /// True when a write was running or was cut off while the app quit, so the client may hold the entry.
    @ObservationIgnored private var writeUnknown = false

    /// Kept out of dump and Mirror.
    var addedName: String { redactedAddedName.value }
    var isOpen: Bool { stage != .done && stage != .abandoned }
    var handedOver: Bool { handover?.handedOver ?? false }

    @ObservationIgnored private let gate: ApprovalGate
    @ObservationIgnored private let clearer: ClipboardClearer
    @ObservationIgnored private let owners: (any ClientOwnerStore)?
    @ObservationIgnored private let locks: ClientLocks
    @ObservationIgnored private let isQuitting: @MainActor () -> Bool

    init(gate: ApprovalGate, clearer: ClipboardClearer, owners: (any ClientOwnerStore)? = nil,
         locks: ClientLocks = ClientLocks(), isQuitting: @escaping @MainActor () -> Bool = { false }) {
        self.gate = gate
        self.clearer = clearer
        self.owners = owners
        self.locks = locks
        self.isQuitting = isQuitting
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
            redactedAddedName = RedactedText(name)
            stage = .handingOver
        case .failed(let f):
            // An unreadable reply may hide an add that landed.
            failure = f == .unreadable ? .mayHaveBeenAdded : f
            stage = .editing
        case .busy, .refused, .cancelled:
            stage = .editing
        }
    }

    /// Failures after which the client may still hold Chronicle's entry, so quit keeps the assistant.
    /// Not `claudeEntryRemoved`: a leftover entry fails harmlessly, since the daemon refuses its token.
    private static func mayHaveWritten(_ failure: ClientWriteFailure) -> Bool {
        [.interrupted, .claudeTimedOut].contains(failure)
    }

    /// The app didn't quit after all. A write that the quit made unknown on a setup still open has
    /// ended by now, so a later Cancel Setup removes the assistant as usual.
    func quitCalledOff() {
        guard !(handover?.isOperating ?? false) else { return }
        if isOpen { writeUnknown = false }
        // Quit recorded no owner for a write that landed during it. A newer owner since then keeps the client.
        if handedOver, let wroteTo, let handover, owners?.owner(of: wroteTo) == nil {
            owners?.setOwner(handover.id, for: wroteTo)
        }
    }

    func copy() {
        guard stage == .handingOver, !handedOver, !writePending, let handover else { return }
        copyFailed = !handover.copy(using: clearer)
    }

    func setUp(_ client: AssistantClient, using writer: any ClientWriter,
               helperPath: String? = bundledHelperPath()) async -> ClientWriteResult {
        guard stage == .handingOver, !handedOver, let handover, !handover.isOperating else { return .failed(.interrupted) }
        guard !writePending else { return .busy }
        guard let helperPath else {
            lastWriteFailure = .noHelper
            return .failed(.noHelper)
        }
        writePending = true
        defer { writePending = false }
        lastWriteFailure = nil
        copyFailed = false
        let locked = await locks.with(client) { () async -> ClientWriteResult in
            // A write that reaches the lock while the app is quitting never starts, so this setup wrote nothing.
            if isQuitting() {
                lastWriteFailure = .interrupted
                return .failed(.interrupted)
            }
            writingTo = client
            defer { writingTo = nil }
            let result = await handover.use(command: helperPath) { await writer.write($0) }
            switch result {
            case .written:
                wroteTo = client
                if isQuitting() { writeUnknown = true } else { owners?.setOwner(handover.id, for: client) }
            case .failed(let failure):
                if isQuitting(), Self.mayHaveWritten(failure) { writeUnknown = true }
                if failure == .claudeEntryRemoved { owners?.clearOwner(of: client) }
                lastWriteFailure = failure
            case .busy:
                break
            }
            return result
        }
        return locked ?? .failed(.interrupted)
    }

    func finish() {
        guard stage == .handingOver, handedOver else { return }
        stage = .done
    }

    /// Returns once an abandon's clean-up is done, or at once when there is none to do.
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
            if let handover, handover.isOperating {
                if isQuitting() { writeUnknown = true; return }
                cleanupPending = true
                while handover.isOperating {
                    do { try await Task.sleep(for: .milliseconds(10)) } catch {
                        abandonFailed = true
                        cleanupPending = false
                        return
                    }
                }
                // A write that landed while the setup was closing still counts as the hand-over.
                if handedOver { stage = .done; cleanupPending = false; return }
            }
            if writeUnknown { cleanupPending = false; return }
            cleanupPending = true
            if let handover, !(await handover.abandon()) { abandonFailed = true }
            cleanupPending = false
        case .done, .abandoned:
            return
        }
    }
}
#endif
