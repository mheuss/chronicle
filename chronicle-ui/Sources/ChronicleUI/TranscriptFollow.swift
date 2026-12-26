import Foundation

/// Holds one text fetch slot for Transcript windows to share. Also counts
/// text fetch timeouts in a row.
@MainActor
@Observable
final class TextFetchGate {
    static let maxTimeouts = 2

    /// Text fetches in a row that timed out. A daemon reply to a text fetch or
    /// to a window's first fetch sets it back to 0.
    private(set) var timeouts = 0
    private(set) var busy = false
    @ObservationIgnored private var waiting: [Waiter] = []

    private struct Waiter {
        let owner: ObjectIdentifier
        let isPlaying: @MainActor () -> Bool
        let start: @MainActor () -> Void
    }

    var isClosed: Bool { timeouts >= Self.maxTimeouts }

    /// Queues `owner` for the slot, unless it is queued already. `start` runs
    /// when the owner gets the slot. That can happen before this returns. The
    /// owner then calls `record(_:)` with the fetch's result, and only after
    /// that calls `release()` once. In the other order, the next fetch starts
    /// before a second timeout closes the gate.
    func ask(
        _ owner: ObjectIdentifier,
        isPlaying: @escaping @MainActor () -> Bool,
        start: @escaping @MainActor () -> Void
    ) {
        guard !waiting.contains(where: { $0.owner == owner }) else { return }
        waiting.append(Waiter(owner: owner, isPlaying: isPlaying, start: start))
        serveNext()
    }

    func leave(_ owner: ObjectIdentifier) {
        waiting.removeAll { $0.owner == owner }
    }

    func release() {
        busy = false
        serveNext()
    }

    /// Counts the result of a text fetch.
    func record(_ result: Result<AudioSegmentDetail?, any Error>) {
        if case .failure(let error as IPCError) = result, error == .replyTimedOut {
            timeouts += 1
        } else if Self.isAnswer(result) {
            reopen()
        }
    }

    /// Counts the result of a window's own segment fetch. Of a window's own
    /// fetches, only the first one's reply opens the gate again. That is the
    /// fetch sent when the user opens a transcript. A reload's reply follows
    /// every timeout. Counting it would undo the count each time.
    func windowFetched(_ result: Result<AudioSegmentDetail?, any Error>, isFirst: Bool) {
        if isFirst, Self.isAnswer(result) { reopen() }
    }

    /// A lost connection or a timeout isn't a reply from the daemon.
    private static func isAnswer(_ result: Result<AudioSegmentDetail?, any Error>) -> Bool {
        switch result {
        case .success:
            true
        case .failure(let error as IPCError):
            switch error {
            case .daemonError, .malformedResponse, .responseTooLarge, .invalidUTF8: true
            default: false
            }
        case .failure:
            false
        }
    }

    private func reopen() {
        timeouts = 0
        serveNext()
    }

    /// The first waiting owner whose audio is playing gets the slot, else the
    /// one that has waited longest.
    private func serveNext() {
        guard !busy, !isClosed, !waiting.isEmpty else { return }
        let index = waiting.firstIndex { $0.isPlaying() } ?? 0
        let next = waiting.remove(at: index)
        busy = true
        next.start()
    }
}
