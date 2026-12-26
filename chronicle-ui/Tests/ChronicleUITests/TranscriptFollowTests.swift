import Foundation
import SwiftUI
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

@MainActor
final class DurationLog {
    var durations: [Duration] = []
}

enum Made {
    static let start: Int64 = 1_700_000_000_000

    static func segment(_ id: Int64, _ startMs: Int64, _ source: String = "mic") -> PlaybackSegment {
        PlaybackSegment(id: id, startMs: startMs, endMs: startMs + 30_000, source: source)
    }

    static func detail(
        _ s: PlaybackSegment, text: String? = "made-up words", transcribed: Bool = true
    ) -> AudioSegmentDetail {
        AudioSegmentDetail(id: s.id, startTimestampMs: s.startMs, endTimestampMs: s.endMs,
                           source: s.source, transcript: text, transcribed: transcribed)
    }

    static func ref(_ s: PlaybackSegment) -> TranscriptRef {
        TranscriptRef(id: s.id, startTimestampMs: s.startMs)
    }

    static let hit = segment(1, start)
}

@Suite("Transcript follow blocks", .watchdog)
@MainActor
struct TranscriptFollowBlockTests {
    func follow(
        hit: PlaybackSegment = Made.hit, hitText: String? = "made-up words", transcribed: Bool = true,
        gate: TextFetchGate = TextFetchGate(), sleep: @escaping @MainActor (Duration) async -> Void = { _ in }
    ) -> TranscriptFollow {
        TranscriptFollow(hit: Made.detail(hit, text: hitText, transcribed: transcribed),
                         gate: gate, sleep: sleep)
    }

    @Test func mergeSortsAcrossSourcesAndDropsDuplicates() {
        let f = follow()
        let system = Made.segment(2, Made.start - 10_000, "system")
        let systemSame = Made.segment(3, Made.start + 30_000, "system")
        let mic = Made.segment(4, Made.start + 30_000, "mic")
        let micLater = Made.segment(6, Made.start + 60_000, "mic")
        let micEarlier = Made.segment(5, Made.start + 60_000, "mic")
        f.merge([system, Made.hit, systemSame])
        f.merge([mic, systemSame, micLater, micEarlier])
        #expect(f.blocks.map(\.ref.id) == [2, 1, 4, 3, 5, 6])
    }

    @Test func aMissingSegmentListAddsNothing() {
        let f = follow()
        f.merge(nil)
        #expect(f.blocks.map(\.ref.id) == [1])
    }

    @Test func aNilCurrentRangeKeepsBlocksAndTheHighlight() {
        let f = follow()
        let next = Made.segment(2, Made.start + 30_000)
        f.merge([next])
        f.setAnswer(.text("a"), for: Made.ref(next))
        f.update(positionMs: Made.start + 31_000, isPlaying: true)
        f.merge(nil)
        f.merge([])
        #expect(f.blocks.map(\.ref.id) == [1, 2])
        #expect(f.playing == [Made.ref(next)])
    }

    @Test func aWaitingBlockAwayFromThePlayHeadIsHidden() async {
        let f = follow()
        let later = Made.segment(2, Made.start + 30_000)
        f.merge([later])
        #expect(await waitUntil { f.overdue.contains(Made.ref(later)) })
        #expect(f.visibleBlocks.map(\.ref.id) == [1])
    }

    @Test func thePlayHeadBlockShowsLoadingAfterOneSecond() async throws {
        let hold = HeldRead()
        let asked = DurationLog()
        let f = follow(sleep: { duration in
            asked.durations.append(duration)
            await hold.wait()
        })
        let other = Made.segment(2, Made.start, "system")
        f.merge([other])
        #expect(!f.visibleBlocks.contains { $0.ref == Made.ref(other) })
        #expect(await waitUntil { asked.durations == [.seconds(1)] })
        await hold.release()
        #expect(await waitUntil { f.visibleBlocks.contains { $0.ref == Made.ref(other) } })
        let block = try #require(f.blocks.first { $0.ref == Made.ref(other) })
        #expect(f.line(for: block) == .note("Loading…"))
    }

    @Test func aClosedGateShowsThePlayHeadBlockAsNotLoadedYet() {
        let gate = TextFetchGate()
        gate.record(.failure(IPCError.replyTimedOut))
        gate.record(.failure(IPCError.replyTimedOut))
        let hold = HeldRead()
        let f = follow(gate: gate, sleep: { _ in await hold.wait() })
        let other = Made.segment(2, Made.start, "system")
        f.merge([other])
        let block = f.visibleBlocks.first { $0.ref == Made.ref(other) }
        #expect(block.map(f.line(for:)) == .note("Couldn't load this text. Open the transcript again to retry."))
    }

    @Test func theHitBlockAlwaysShows() {
        let f = follow(hitText: nil, transcribed: true)
        f.update(positionMs: Made.start + 600_000, isPlaying: true)
        #expect(f.visibleBlocks.map(\.ref.id) == [1])
        #expect(f.line(for: f.blocks[0]) == .note("No speech was found in this audio"))
    }

    @Test("each answer has its line", arguments: [
        (FollowBlock.Answer.text("made-up words"), BlockLine.text("made-up words")),
        (.notTranscribed, .note("Not transcribed yet")),
        (.removed, .note("Transcript removed")),
        (.failed, .note("Couldn't load this text")),
    ])
    func eachAnswerHasItsLine(answer: FollowBlock.Answer, line: BlockLine) {
        let f = follow()
        let block = FollowBlock(ref: Made.ref(Made.hit), endMs: Made.hit.endMs, source: "mic", answer: answer)
        #expect(f.line(for: block) == line)
    }

    @Test func thePlayingSetAtEdgesOverlapsAndGaps() {
        let f = follow()
        let system = Made.segment(2, Made.start + 10_000, "system")
        let next = Made.segment(3, Made.start + 45_000)
        f.merge([system, next])
        f.setAnswer(.text("a"), for: Made.ref(system))
        f.setAnswer(.text("b"), for: Made.ref(next))
        f.update(positionMs: Made.start, isPlaying: true)
        #expect(f.playing == [Made.ref(Made.hit)])
        f.update(positionMs: Made.start + 20_000, isPlaying: true)
        #expect(f.playing == [Made.ref(Made.hit), Made.ref(system)])
        f.update(positionMs: Made.start + 40_000, isPlaying: true)
        #expect(f.playing == [])
        #expect(f.resumeTarget == Made.ref(system))
        f.update(positionMs: Made.start + 45_000, isPlaying: false)
        #expect(f.playing == [Made.ref(next)])
    }

    @Test func aNoSpeechBlockIsNeverShownOrHighlighted() {
        let f = follow()
        let quiet = Made.segment(2, Made.start, "system")
        f.merge([quiet])
        f.setAnswer(.noSpeech, for: Made.ref(quiet))
        #expect(f.visibleBlocks.map(\.ref.id) == [1])
        #expect(f.playing == [Made.ref(Made.hit)])
    }

    @Test("a block on a new day shows its date", arguments: [
        (Int64(3_600_000), false),
        (Int64(86_400_000), true),
    ])
    func aBlockOnANewDayShowsItsDate(offset: Int64, dated: Bool) throws {
        let utc = try #require(TimeZone(identifier: "UTC"))
        let en = Locale(identifier: "en_US")
        let f = follow()
        let later = Made.segment(2, Made.start + offset)
        let sameDay = Made.segment(3, Made.start + offset + 30_000)
        f.merge([later, sameDay])
        f.setAnswer(.text("a"), for: Made.ref(later))
        f.setAnswer(.text("b"), for: Made.ref(sameDay))
        let visible = f.visibleBlocks
        let label = f.startLabel(at: 1, in: visible, timeZone: utc, locale: en)
        #expect(label == PlaybackTime.clockTime(later.startMs, withDate: dated, timeZone: utc, locale: en))
        #expect(f.startLabel(at: 2, in: visible, timeZone: utc, locale: en)
                == PlaybackTime.clockTime(sameDay.startMs, timeZone: utc, locale: en))
        #expect(f.startLabel(at: 0, in: visible, timeZone: utc, locale: en)
                == PlaybackTime.clockTime(Made.start, timeZone: utc, locale: en))
    }

    @Test func aPairAcrossMidnightShowsTheDate() throws {
        let utc = try #require(TimeZone(identifier: "UTC"))
        let en = Locale(identifier: "en_US")
        let midnight: Int64 = 1_700_006_400_000
        #expect(TranscriptFollow.sameDay(midnight - 1, midnight - 2, timeZone: utc))
        #expect(!TranscriptFollow.sameDay(midnight - 1, midnight, timeZone: utc))
        let f = follow(hit: Made.segment(1, midnight - 20_000))
        let after = Made.segment(2, midnight + 5_000)
        f.merge([after])
        f.setAnswer(.text("a"), for: Made.ref(after))
        let label = f.startLabel(at: 1, in: f.visibleBlocks, timeZone: utc, locale: en)
        #expect(label == PlaybackTime.clockTime(after.startMs, withDate: true, timeZone: utc, locale: en))
    }

    @Test func aUserScrollStopsFollowingAndResumeRestartsIt() {
        var scroll = FollowScroll()
        #expect(scroll.following)
        scroll.userScrolled()
        #expect(!scroll.following)
        scroll.resume()
        #expect(scroll.following)
    }

    @Test("only user phases count as user scrolls", arguments: [
        (ScrollPhase.idle, false), (.tracking, true), (.interacting, true),
        (.decelerating, true), (.animating, false),
    ])
    func onlyUserPhasesCountAsUserScrolls(phase: ScrollPhase, user: Bool) {
        let counted = FollowScroll.isUserScroll(phase)
        if user { #expect(counted) } else { #expect(!counted) }
    }
}
