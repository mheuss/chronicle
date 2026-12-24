import Foundation

/// The daemon call the retention model makes, so tests can use a fake.
@MainActor
protocol RetentionDaemonClient: AnyObject {
    func setRetention(days: Int64, confirmed: Bool) async throws -> SetRetentionResponse
}

extension DaemonConnection: RetentionDaemonClient {}

/// One change of the retention period at a time: the request, the question a
/// shorter period needs, and why the last change failed. It never says what the
/// stored period is. The view reads that from Status.
@MainActor @Observable
final class RetentionModel {
    /// A shorter period the daemon wants confirmed.
    struct Pending: Equatable {
        let days: Int64
        let loss: RetentionLoss
    }

    private(set) var isBusy = false
    private(set) var isAsking = false
    /// Kept after the alert closes, so its text doesn't change as it goes.
    private(set) var pending: Pending?
    private(set) var error: String?
    private var isWindowOpen = true

    /// The user picked a period. Ignored while a question is open, so its title
    /// can't change to another period.
    func choose(_ days: Int64, using daemon: any RetentionDaemonClient) async {
        guard !isAsking else { return }
        isWindowOpen = true
        await send(days, confirmed: false, using: daemon)
    }

    /// The user agreed to the deletion.
    func confirm(_ asked: Pending, using daemon: any RetentionDaemonClient) async {
        await send(asked.days, confirmed: true, using: daemon)
    }

    func cancel() {
        isAsking = false
    }

    /// An error describes one attempt, and a question's counts go stale, so
    /// neither outlives the window.
    func settingsOpened() {
        isWindowOpen = true
        isAsking = false
        error = nil
    }

    /// With no window to ask in, a question that arrives late is dropped.
    func settingsClosed() {
        isWindowOpen = false
        isAsking = false
    }

    private func send(
        _ days: Int64, confirmed: Bool, using daemon: any RetentionDaemonClient
    ) async {
        guard !isBusy else { return }
        isBusy = true
        isAsking = false
        error = nil
        defer { isBusy = false }
        do {
            let reply = try await daemon.setRetention(days: days, confirmed: confirmed)
            if reply.ok { return }
            if let loss = reply.needsConfirmation, !confirmed {
                pending = Pending(days: days, loss: loss)
                isAsking = isWindowOpen
            } else {
                error = RetentionCopy.notChanged
            }
        } catch IPCError.daemonError(_, code: .invalidRequest) {
            error = RetentionCopy.needsDaemonUpdate
        } catch {
            self.error = RetentionCopy.unconfirmed
        }
    }
}
