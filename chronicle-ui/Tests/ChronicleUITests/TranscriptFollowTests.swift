import Foundation
import Testing

@testable import ChronicleUI

@MainActor
final class GateCaller {
    let gate: TextFetchGate
    var playing = false
    var starts = 0
    var id: ObjectIdentifier { ObjectIdentifier(self) }

    init(_ gate: TextFetchGate) { self.gate = gate }

    func ask() {
        gate.ask(id, isPlaying: { [unowned self] in playing }, start: { [unowned self] in starts += 1 })
    }
}

@Suite("Text fetch gate", .watchdog)
@MainActor
struct TextFetchGateTests {
    static let timeout: Result<AudioSegmentDetail?, any Error> = .failure(IPCError.replyTimedOut)
    static let lost: Result<AudioSegmentDetail?, any Error> = .failure(IPCError.connectionClosed)
    static let refused: Result<AudioSegmentDetail?, any Error> =
        .failure(IPCError.daemonError("no", code: nil))
    static let answered: Result<AudioSegmentDetail?, any Error> = .success(nil)

    @Test func aFreeSlotIsGivenAtOnce() {
        let gate = TextFetchGate()
        let a = GateCaller(gate)
        a.ask()
        #expect(a.starts == 1)
        #expect(gate.busy)
    }

    @Test func aSecondWindowWaitsWhileOneFetchIsInFlight() {
        let gate = TextFetchGate()
        let a = GateCaller(gate), b = GateCaller(gate)
        a.ask()
        b.ask()
        #expect(b.starts == 0)
        gate.release()
        #expect(b.starts == 1)
    }

    @Test func aPlayingWindowIsServedBeforeAnOlderPausedOne() {
        let gate = TextFetchGate()
        let a = GateCaller(gate), paused = GateCaller(gate), playing = GateCaller(gate)
        playing.playing = true
        a.ask()
        paused.ask()
        playing.ask()
        gate.release()
        #expect(playing.starts == 1)
        #expect(paused.starts == 0)
        gate.release()
        #expect(paused.starts == 1)
    }

    @Test func aClosedWindowLeavesTheList() {
        let gate = TextFetchGate()
        let a = GateCaller(gate), b = GateCaller(gate)
        a.ask()
        b.ask()
        gate.leave(b.id)
        gate.release()
        #expect(b.starts == 0)
        #expect(!gate.busy)
    }

    @Test func aSecondAskWhileQueuedIsIgnored() {
        let gate = TextFetchGate()
        let a = GateCaller(gate), b = GateCaller(gate)
        a.ask()
        b.ask()
        b.ask()
        gate.release()
        gate.release()
        #expect(b.starts == 1)
    }

    @Test func twoTimeoutsInARowCloseTheGate() {
        let gate = TextFetchGate()
        let a = GateCaller(gate)
        gate.record(Self.timeout)
        #expect(!gate.isClosed)
        gate.record(Self.timeout)
        #expect(gate.isClosed)
        a.ask()
        #expect(a.starts == 0)
    }

    @Test("a daemon answer resets the count, a lost connection does not",
          arguments: [true, false])
    func anAnswerResetsTheTimeoutCount(refused: Bool) {
        let gate = TextFetchGate()
        gate.record(Self.timeout)
        gate.record(Self.lost)
        #expect(gate.timeouts == 1)
        gate.record(refused ? Self.refused : Self.answered)
        #expect(gate.timeouts == 0)
    }

    @Test func twoTimeoutsWithAReloadBetweenThemCloseTheGate() {
        let gate = TextFetchGate()
        gate.record(Self.timeout)
        gate.record(Self.lost)
        gate.windowFetched(Self.answered, isFirst: false)
        gate.record(Self.timeout)
        #expect(gate.isClosed)
    }

    @Test func aReloadsReplyLeavesTheCountAlone() {
        let gate = TextFetchGate()
        gate.record(Self.timeout)
        gate.windowFetched(Self.answered, isFirst: false)
        gate.windowFetched(Self.refused, isFirst: false)
        #expect(gate.timeouts == 1)
    }

    @Test func aFirstFetchReplyReopensTheGateAndServesTheWaitingWindow() {
        let gate = TextFetchGate()
        let a = GateCaller(gate)
        gate.record(Self.timeout)
        gate.record(Self.timeout)
        a.ask()
        gate.windowFetched(Self.timeout, isFirst: true)
        #expect(gate.isClosed)
        gate.windowFetched(Self.lost, isFirst: true)
        #expect(gate.isClosed)
        gate.windowFetched(Self.answered, isFirst: true)
        #expect(!gate.isClosed)
        #expect(a.starts == 1)
    }
}
