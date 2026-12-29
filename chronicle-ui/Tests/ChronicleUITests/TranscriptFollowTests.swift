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

    @Test func aStartThatReleasesAtOnceHandsTheSlotOn() {
        let gate = TextFetchGate()
        let a = GateCaller(gate), quick = GateCaller(gate), c = GateCaller(gate)
        a.ask()
        gate.ask(quick.id, isPlaying: { false }, start: {
            quick.starts += 1
            gate.release()
        })
        c.ask()
        gate.release()
        #expect(quick.starts == 1)
        #expect(c.starts == 1)
        #expect(gate.busy)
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

@Suite("Transcript source choice", .watchdog)
struct SourceChoiceTests {
    @Test("a window opens on its source, or on both", arguments: [
        ("mic", SourceChoice.mic), ("system", .system), ("radio", .both),
    ])
    func aWindowOpensOnItsSourceOrBoth(source: String, choice: SourceChoice) {
        #expect(SourceChoice.opening(source) == choice)
    }

    @Test func eachChoiceIncludesOnlyItsSources() {
        #expect(SourceChoice.mic.includes("mic"))
        #expect(!SourceChoice.mic.includes("system"))
        #expect(!SourceChoice.mic.includes("radio"))
        #expect(SourceChoice.system.includes("system"))
        #expect(!SourceChoice.system.includes("mic"))
        #expect(!SourceChoice.system.includes("radio"))
        #expect(SourceChoice.both.includes("mic"))
        #expect(SourceChoice.both.includes("system"))
        #expect(SourceChoice.both.includes("radio"))
    }
}

@Suite("Transcript follow blocks", .watchdog)
@MainActor
struct TranscriptFollowBlockTests {
    func follow(
        hit: PlaybackSegment = Made.hit, hitText: String? = "made-up words", transcribed: Bool = true,
        gate: TextFetchGate = TextFetchGate(), sleep: @escaping @MainActor (Duration) async -> Void = { _ in }
    ) -> TranscriptFollow {
        TranscriptFollow(hit: Made.detail(hit, text: hitText, transcribed: transcribed),
                         gate: gate, fetch: { _ in nil }, isConnected: { false }, sleep: sleep)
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

    @Test func aMicWindowListsNoSystemBlock() {
        let f = follow()
        let system = Made.segment(2, Made.start, "system")
        let mic = Made.segment(3, Made.start + 30_000, "mic")
        f.merge([system, mic])
        f.setAnswer(.text("a"), for: Made.ref(system))
        f.setAnswer(.text("b"), for: Made.ref(mic))
        #expect(f.shown == .mic)
        #expect(f.visibleBlocks.map(\.ref.id) == [1, 3])
    }

    @Test func aSystemWindowListsNoMicBlock() {
        let f = follow(hit: Made.segment(1, Made.start, "system"))
        let mic = Made.segment(2, Made.start, "mic")
        let system = Made.segment(3, Made.start + 30_000, "system")
        f.merge([mic, system])
        f.setAnswer(.text("a"), for: Made.ref(mic))
        f.setAnswer(.text("b"), for: Made.ref(system))
        #expect(f.shown == .system)
        #expect(f.visibleBlocks.map(\.ref.id) == [1, 3])
    }

    @Test func anUnknownSourceOpensOnBoth() {
        let f = follow(hit: Made.segment(1, Made.start, "radio"))
        #expect(f.shown == .both)
        #expect(f.visibleBlocks.map(\.ref.id) == [1])
    }

    @Test("the playing set and resume target count only shown blocks", arguments: [
        (SourceChoice.mic, [Int64(1)], Int64(1)), (.system, [2], 2), (.both, [1, 2], 1),
    ])
    func thePlayingSetCountsOnlyShownBlocks(choice: SourceChoice, playing: [Int64], target: Int64) {
        let f = follow()
        let system = Made.segment(2, Made.start + 10_000, "system")
        f.merge([system])
        f.setAnswer(.text("a"), for: Made.ref(system))
        f.choose(choice)
        f.update(positionMs: Made.start + 20_000, isPlaying: true)
        #expect(f.playing.map(\.id) == playing)
        #expect(f.resumeTarget?.id == target)
    }

    @Test func theHitHidesWhenItsSourceIsOff() {
        let f = follow()
        f.choose(.system)
        #expect(f.visibleBlocks.isEmpty)
        #expect(f.playing.isEmpty)
        #expect(f.resumeTarget == nil)
        f.choose(.mic)
        #expect(f.visibleBlocks.map(\.ref.id) == [1])
    }

    @Test func aSwitchMovesTheResumeTargetToTheNewSource() {
        let f = follow()
        let system = Made.segment(2, Made.start + 40_000, "system")
        f.merge([system])
        f.setAnswer(.text("a"), for: Made.ref(system))
        #expect(f.resume(positionMs: Made.start + 50_000, isPlaying: true) == Made.ref(Made.hit))
        f.choose(.system)
        #expect(f.resume(positionMs: Made.start + 50_000, isPlaying: true) == Made.ref(system))
    }

    @Test("an empty list names the chosen source", arguments: [
        ("mic", SourceChoice.system, "No System text has played yet."),
        ("system", SourceChoice.mic, "No Mic text has played yet."),
    ])
    func anEmptyListNamesTheChosenSource(hitSource: String, choice: SourceChoice, note: String) {
        let f = follow(hit: Made.segment(1, Made.start, hitSource))
        #expect(f.emptyNote == nil)
        f.choose(choice)
        #expect(f.emptyNote == note)
        f.choose(.both)
        #expect(f.emptyNote == nil)
    }

    @Test func aShownBlockClearsTheEmptyNote() {
        let f = follow()
        let system = Made.segment(2, Made.start + 60_000, "system")
        f.merge([system])
        f.choose(.system)
        #expect(f.emptyNote == "No System text has played yet.")
        f.setAnswer(.text("a"), for: Made.ref(system))
        #expect(f.emptyNote == nil)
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
        let other = Made.segment(2, Made.start)
        f.merge([other])
        #expect(!f.visibleBlocks.contains { $0.ref == Made.ref(other) })
        #expect(await waitUntil { asked.durations == [.seconds(1)] })
        await hold.release()
        #expect(await waitUntil { f.visibleBlocks.contains { $0.ref == Made.ref(other) } })
        let block = try #require(f.blocks.first { $0.ref == Made.ref(other) })
        #expect(f.line(for: block) == .note("Loading…"))
    }

    @Test func aClosedGateShowsThePlayHeadBlockAsNotLoadedYet() async {
        let gate = TextFetchGate()
        gate.record(.failure(IPCError.replyTimedOut))
        gate.record(.failure(IPCError.replyTimedOut))
        let hold = HeldRead()
        let f = follow(gate: gate, sleep: { _ in await hold.wait() })
        let other = Made.segment(2, Made.start)
        f.merge([other])
        let block = f.visibleBlocks.first { $0.ref == Made.ref(other) }
        #expect(block.map(f.line(for:)) == .note("Couldn't load this text. Close this transcript and open it again to retry."))
        await hold.release()
    }

    @Test func aReloadRefreshesOnlyTheHitBlock() {
        let f = follow(hitText: nil, transcribed: false)
        let next = Made.segment(2, Made.start + 30_000)
        f.merge([next])
        f.setAnswer(.notTranscribed, for: Made.ref(next))
        #expect(f.line(for: f.blocks[0]) == .note("Not transcribed yet"))
        f.refreshHit(Made.detail(Made.hit, text: "made-up words"))
        #expect(f.line(for: f.blocks[0]) == .text("made-up words"))
        #expect(f.blocks[1].answer == .notTranscribed)
        #expect(f.blocks.map(\.ref.id) == [1, 2])
    }

    @Test func aReloadWithNoSpeechShowsTheHitAsAFreshOpenDoes() {
        let f = follow(hitText: nil, transcribed: false)
        f.refreshHit(Made.detail(Made.hit, text: nil, transcribed: true))
        let fresh = follow(hitText: nil, transcribed: true)
        #expect(f.visibleBlocks.map(\.ref.id) == [1])
        #expect(f.blocks.map(f.line(for:)) == fresh.blocks.map(fresh.line(for:)))
        #expect(f.line(for: f.blocks[0]) == .note("No speech was found in this audio"))
    }

    @Test func theHitBlockShowsWhileItsSourceIsShown() {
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
        f.choose(.both)
        let system = Made.segment(2, Made.start + 10_000, "system")
        let next = Made.segment(3, Made.start + 45_000)
        f.merge([system, next])
        f.setAnswer(.text("a"), for: Made.ref(system))
        f.setAnswer(.text("b"), for: Made.ref(next))
        f.update(positionMs: Made.start, isPlaying: true)
        #expect(f.playing == [Made.ref(Made.hit)])
        f.update(positionMs: Made.start + 20_000, isPlaying: true)
        #expect(f.playing == [Made.ref(Made.hit), Made.ref(system)])
        #expect(f.resumeTarget == Made.ref(Made.hit))
        f.update(positionMs: Made.start + 40_000, isPlaying: true)
        #expect(f.playing == [])
        #expect(f.resumeTarget == Made.ref(system))
        f.update(positionMs: Made.start + 45_000, isPlaying: false)
        #expect(f.playing == [Made.ref(next)])
    }

    @Test func aResumeIntoAGapTakesTheNewPlayHead() {
        let f = follow()
        let later = Made.segment(2, Made.start + 10_000)
        f.merge([later])
        f.setAnswer(.text("a"), for: Made.ref(later))
        f.update(positionMs: Made.start, isPlaying: false)
        let target = f.resume(positionMs: Made.start + 40_000, isPlaying: false)
        #expect(target == Made.ref(later))
        #expect(f.playing.isEmpty)
    }

    @Test func aNoSpeechBlockIsNeverShownOrHighlighted() {
        let f = follow()
        let quiet = Made.segment(2, Made.start)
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

    @Test func aFirstResumeWithoutButtonFocusMovesNoFocus() {
        var focus = FollowFocus()
        let now = focus.resumed(backFocused: false, preparing: false)
        let later = focus.preparingEnded()
        #expect(!now)
        #expect(!later)
    }

    @Test func aResumeWithButtonFocusMovesFocusAtOnce() {
        var focus = FollowFocus()
        let now = focus.resumed(backFocused: true, preparing: false)
        let later = focus.preparingEnded()
        #expect(now)
        #expect(!later)
    }

    @Test func aResumeWhilePreparingMovesFocusWhenPreparingEnds() {
        var focus = FollowFocus()
        let now = focus.resumed(backFocused: true, preparing: true)
        let whenReady = focus.preparingEnded()
        let again = focus.preparingEnded()
        #expect(!now)
        #expect(whenReady)
        #expect(!again)
    }

    @Test func aLaterResumeWithoutButtonFocusKeepsAWaitingMove() {
        var focus = FollowFocus()
        let first = focus.resumed(backFocused: true, preparing: true)
        let second = focus.resumed(backFocused: false, preparing: true)
        let whenReady = focus.preparingEnded()
        #expect(!first)
        #expect(!second)
        #expect(whenReady)
    }

    @Test func aUserScrollCancelsAWaitingFocusMove() {
        var focus = FollowFocus()
        let now = focus.resumed(backFocused: true, preparing: true)
        focus.userScrolled()
        let whenReady = focus.preparingEnded()
        #expect(!now)
        #expect(!whenReady)
    }

    @Test func aClickInTheTextCancelsAWaitingFocusMove() {
        var focus = FollowFocus()
        let now = focus.resumed(backFocused: true, preparing: true)
        focus.textClicked()
        let whenReady = focus.preparingEnded()
        #expect(!now)
        #expect(!whenReady)
    }

    @Test func aSourceSwitchCancelsAWaitingFocusMove() {
        var focus = FollowFocus()
        let now = focus.resumed(backFocused: true, preparing: true)
        focus.sourceSwitched()
        let switched = focus.resumed(backFocused: false, preparing: true)
        let whenReady = focus.preparingEnded()
        #expect(!now)
        #expect(!switched)
        #expect(!whenReady)
    }

    @Test func aSourceSwitchClearsTheKeyTargetAndAWaitingFocusMove() {
        var keyTarget: TranscriptKey.KeyTarget? = .offset(400)
        var focus = FollowFocus()
        _ = focus.resumed(backFocused: true, preparing: true)
        SourceSwitch.reset(keyTarget: &keyTarget, focus: &focus)
        let whenReady = focus.preparingEnded()
        #expect(keyTarget == nil)
        #expect(!whenReady)
    }
}

@Suite("Transcript scroll metrics", .watchdog)
struct ScrollMetricsTests {
    /// Numbers a Transcript window logged at the end of its text. Its bottom
    /// inset was 48 pt, and the container height already left it out.
    @Test func theLoggedEndIsTheMaximumOffset() {
        let m = ScrollMetrics(contentOffsetY: 212, containerHeight: 287, contentHeight: 499)
        #expect(m == ScrollMetrics(offset: 212, viewport: 287, content: 499))
        #expect(m.maxOffset == m.offset)
    }

    @Test func theLoggedTopIsZero() {
        let m = ScrollMetrics(contentOffsetY: 0, containerHeight: 287, contentHeight: 499)
        #expect(m.offset == 0)
    }

    @Test func maxOffsetNeverGoesBelowZero() {
        #expect(ScrollMetrics(offset: 0, viewport: 300, content: 100).maxOffset == 0)
        #expect(ScrollMetrics(offset: 0, viewport: 200, content: 1200).maxOffset == 1000)
    }
}

@Suite("Transcript keys", .watchdog)
struct TranscriptKeyTests {
    /// The text is 1,200 pt tall in a 200 pt viewport, so the largest offset is 1,000.
    static let metrics = ScrollMetrics(offset: 500, viewport: 200, content: 1200)

    static func respond(
        _ key: KeyEquivalent, from: CGFloat = 500, modifiers: EventModifiers = [],
        isRepeat: Bool = false, metrics: ScrollMetrics = metrics,
        canPlay: Bool = true, preparing: Bool = false, reduceMotion: Bool = false
    ) -> TranscriptKey.Response {
        TranscriptKey.response(
            to: key, modifiers: modifiers, isRepeat: isRepeat, metrics: metrics,
            from: from, canPlay: canPlay, preparing: preparing, reduceMotion: reduceMotion)
    }

    @Test func pageDownMovesAViewportLessOneStep() {
        #expect(Self.respond(.pageDown) == .scroll(to: 660, animated: true))
    }

    @Test func pageUpMovesBackTheSameAmount() {
        #expect(Self.respond(.pageUp) == .scroll(to: 340, animated: true))
    }

    @Test func theArrowsMoveOneStepWithoutAnimation() {
        #expect(Self.respond(.downArrow) == .scroll(to: 540, animated: false))
        #expect(Self.respond(.upArrow) == .scroll(to: 460, animated: false))
    }

    @Test func targetsStayInsideTheText() {
        #expect(Self.respond(.pageDown, from: 950) == .scroll(to: 1000, animated: true))
        #expect(Self.respond(.pageUp, from: 50) == .scroll(to: 0, animated: true))
    }

    @Test func aViewportShorterThanTwoStepsStillPagesOneStep() {
        let short = ScrollMetrics(offset: 500, viewport: 30, content: 1200)
        #expect(Self.respond(.pageDown, metrics: short) == .scroll(to: 540, animated: true))
        #expect(Self.respond(.pageUp, metrics: short) == .scroll(to: 460, animated: true))
    }

    @Test("a key that cannot move the text is ignored", arguments: [
        (KeyEquivalent.downArrow, CGFloat(1000)), (.pageDown, 1000), (.upArrow, 0), (.pageUp, 0),
        (.downArrow, 999.5), (.upArrow, 0.5),
    ])
    func aKeyThatCannotMoveTheTextIsIgnored(key: KeyEquivalent, from: CGFloat) {
        #expect(Self.respond(key, from: from) == .ignore)
    }

    @Test func homeAndEndGoToTheEdges() {
        #expect(Self.respond(.home) == .edge(.top, animated: true))
        #expect(Self.respond(.end) == .edge(.bottom, animated: true))
        #expect(Self.respond(.home, from: 1000) == .edge(.top, animated: true))
        #expect(Self.respond(.end, from: 0) == .edge(.bottom, animated: true))
    }

    @Test func aMoveJustPastTheToleranceStillScrolls() {
        #expect(Self.respond(.downArrow, from: 998) == .scroll(to: 1000, animated: false))
        #expect(Self.respond(.upArrow, from: 2) == .scroll(to: 0, animated: false))
        #expect(Self.respond(.home, from: 2) == .edge(.top, animated: true))
        #expect(Self.respond(.end, from: 998) == .edge(.bottom, animated: true))
    }

    @Test func homeAtTheTopAndEndAtTheBottomAreIgnored() {
        #expect(Self.respond(.home, from: 0.5) == .ignore)
        #expect(Self.respond(.end, from: 999.5) == .ignore)
    }

    @Test func theFunctionAndNumericPadFlagsStillScroll() {
        #expect(Self.respond(.pageDown, modifiers: .function) == .scroll(to: 660, animated: true))
        #expect(Self.respond(.downArrow, modifiers: [.function, .numericPad]) == .scroll(to: 540, animated: false))
        #expect(Self.respond(.end, modifiers: .function) == .edge(.bottom, animated: true))
    }

    @Test("a held modifier passes the key on", arguments: [
        EventModifiers.shift, .command, .option, .control,
    ])
    func aHeldModifierPassesTheKeyOn(modifier: EventModifiers) {
        #expect(Self.respond(.downArrow, modifiers: modifier) == .ignore)
        #expect(Self.respond(.pageDown, modifiers: [modifier, .function]) == .ignore)
        #expect(Self.respond(.space, modifiers: modifier) == .ignore)
    }

    @Test func spacePlaysOrPausesWhenAudioCanPlay() {
        #expect(Self.respond(.space) == .playPause)
    }

    @Test func aHeldSpaceIsSwallowed() {
        #expect(Self.respond(.space, isRepeat: true) == .swallow)
    }

    @Test func spaceWhilePreparingIsSwallowed() {
        #expect(Self.respond(.space, preparing: true) == .swallow)
    }

    @Test func spaceWithNoAudioPassesOnHeldOrNot() {
        #expect(Self.respond(.space, canPlay: false) == .ignore)
        #expect(Self.respond(.space, isRepeat: true, canPlay: false) == .ignore)
        #expect(Self.respond(.space, canPlay: false, preparing: true) == .ignore)
    }

    @Test func originUsesThePendingTarget() {
        #expect(TranscriptKey.origin(keyTarget: .offset(700), metrics: Self.metrics) == 700)
    }

    @Test func originFallsBackToTheOffset() {
        #expect(TranscriptKey.origin(keyTarget: nil, metrics: Self.metrics) == 500)
    }

    @Test func originClampsATargetPastASmallerEnd() {
        #expect(TranscriptKey.origin(keyTarget: .offset(1100), metrics: Self.metrics) == 1000)
    }

    @Test func originResolvesEdgesAgainstTheCurrentEnd() {
        let grown = ScrollMetrics(offset: 1000, viewport: 200, content: 1400)
        #expect(TranscriptKey.origin(keyTarget: .top, metrics: Self.metrics) == 0)
        #expect(TranscriptKey.origin(keyTarget: .bottom, metrics: Self.metrics) == 1000)
        #expect(TranscriptKey.origin(keyTarget: .bottom, metrics: grown) == 1200)
    }

    @Test func pendingClearsOnceTheOffsetArrives() {
        let atBottom = ScrollMetrics(offset: 999.5, viewport: 200, content: 1200)
        #expect(TranscriptKey.pending(keyTarget: .offset(500.5), metrics: Self.metrics) == nil)
        #expect(TranscriptKey.pending(keyTarget: .bottom, metrics: atBottom) == nil)
        #expect(TranscriptKey.pending(keyTarget: .offset(1100), metrics: atBottom) == nil)
    }

    @Test func pendingKeepsATargetNotYetReached() {
        #expect(TranscriptKey.pending(keyTarget: .offset(700), metrics: Self.metrics) == .offset(700))
        #expect(TranscriptKey.pending(keyTarget: .bottom, metrics: Self.metrics) == .bottom)
        #expect(TranscriptKey.pending(keyTarget: .top, metrics: Self.metrics) == .top)
        #expect(TranscriptKey.pending(keyTarget: nil, metrics: Self.metrics) == nil)
    }

    @Test func eachAnswerSetsTheNextKeyTarget() {
        #expect(TranscriptKey.keyTarget(after: .scroll(to: 660, animated: true)) == .offset(660))
        #expect(TranscriptKey.keyTarget(after: .edge(.top, animated: true)) == .top)
        #expect(TranscriptKey.keyTarget(after: .edge(.bottom, animated: true)) == .bottom)
        #expect(TranscriptKey.keyTarget(after: .playPause) == nil)
        #expect(TranscriptKey.keyTarget(after: .swallow) == nil)
        #expect(TranscriptKey.keyTarget(after: .ignore) == nil)
    }

    @Test func reduceMotionTurnsOffEveryAnimationAndSetsNoTarget() {
        let answers = [
            Self.respond(.pageDown, reduceMotion: true), Self.respond(.pageUp, reduceMotion: true),
            Self.respond(.home, reduceMotion: true), Self.respond(.end, reduceMotion: true),
        ]
        #expect(answers == [
            .scroll(to: 660, animated: false), .scroll(to: 340, animated: false),
            .edge(.top, animated: false), .edge(.bottom, animated: false),
        ])
        #expect(answers.map { TranscriptKey.keyTarget(after: $0) } == [nil, nil, nil, nil])
    }

    @Test func anAnswerWithoutAnimationSetsNoTarget() {
        #expect(TranscriptKey.keyTarget(after: .scroll(to: 540, animated: false)) == nil)
        #expect(TranscriptKey.keyTarget(after: .edge(.top, animated: false)) == nil)
        #expect(TranscriptKey.keyTarget(after: .edge(.bottom, animated: false)) == nil)
    }

    @Test("only the end of an animation clears the key target", arguments: [
        (ScrollPhase.animating, ScrollPhase.idle, true), (.idle, .animating, false),
        (.animating, .animating, false), (.decelerating, .idle, false), (.idle, .idle, false),
        (.animating, .interacting, false), (.animating, .decelerating, false),
    ])
    func onlyTheEndOfAnAnimationClearsTheKeyTarget(old: ScrollPhase, new: ScrollPhase, clears: Bool) {
        let result = TranscriptKey.clearsTarget(from: old, to: new)
        if clears { #expect(result) } else { #expect(!result) }
    }

    @Test func endThenUpStartsFromTheBottom() {
        let target = TranscriptKey.keyTarget(after: Self.respond(.end))
        let midway = ScrollMetrics(offset: 600, viewport: 200, content: 1200)
        let kept = TranscriptKey.pending(keyTarget: target, metrics: midway)
        let from = TranscriptKey.origin(keyTarget: kept, metrics: midway)
        #expect(Self.respond(.upArrow, from: from, metrics: midway) == .scroll(to: 960, animated: false))
    }

    @Test func atTheLoggedEndPageDownIsIgnoredAndUpMovesAtOnce() {
        let end = ScrollMetrics(contentOffsetY: 212, containerHeight: 287, contentHeight: 499)
        let fromEnd = TranscriptKey.origin(keyTarget: .bottom, metrics: end)
        #expect(Self.respond(.pageDown, from: end.offset, metrics: end) == .ignore)
        #expect(Self.respond(.upArrow, from: fromEnd, metrics: end) == .scroll(to: 172, animated: false))
    }

    @Test func endWhileTheContentGrowsKeepsGoingToTheNewEnd() {
        let target = TranscriptKey.keyTarget(after: Self.respond(.end))
        let grown = ScrollMetrics(offset: 1000, viewport: 200, content: 1400)
        let kept = TranscriptKey.pending(keyTarget: target, metrics: grown)
        let from = TranscriptKey.origin(keyTarget: kept, metrics: grown)
        #expect(kept == .bottom)
        #expect(Self.respond(.downArrow, from: from, metrics: grown) == .ignore)
        #expect(Self.respond(.upArrow, from: from, metrics: grown) == .scroll(to: 1160, animated: false))
    }

    @Test func pageDownThenHomeGoesToTheTop() {
        let target = TranscriptKey.keyTarget(after: Self.respond(.pageDown, from: 0))
        let barelyMoved = ScrollMetrics(offset: 0.5, viewport: 200, content: 1200)
        let kept = TranscriptKey.pending(keyTarget: target, metrics: barelyMoved)
        let from = TranscriptKey.origin(keyTarget: kept, metrics: barelyMoved)
        #expect(Self.respond(.home, from: from, metrics: barelyMoved) == .edge(.top, animated: true))
    }

    @Test func twoQuickPageDownsMoveTwoPages() {
        let target = TranscriptKey.keyTarget(after: Self.respond(.pageDown, from: 0))
        let barelyMoved = ScrollMetrics(offset: 20, viewport: 200, content: 1200)
        let kept = TranscriptKey.pending(keyTarget: target, metrics: barelyMoved)
        let from = TranscriptKey.origin(keyTarget: kept, metrics: barelyMoved)
        #expect(Self.respond(.pageDown, from: from, metrics: barelyMoved) == .scroll(to: 320, animated: true))
    }

    @Test("only the first click of a run focuses the text", arguments: [
        (Int?.none, true), (1, true), (2, false), (3, false),
    ])
    func onlyTheFirstClickFocusesTheText(clickCount: Int?, focuses: Bool) {
        let result = TranscriptKey.tapFocuses(clickCount: clickCount)
        if focuses { #expect(result) } else { #expect(!result) }
    }

    @Test func onlyAMouseClickHasAClickCount() throws {
        let click = try #require(NSEvent.mouseEvent(
            with: .leftMouseUp, location: .zero, modifierFlags: [], timestamp: 0,
            windowNumber: 0, context: nil, eventNumber: 0, clickCount: 2, pressure: 0))
        let key = try #require(NSEvent.keyEvent(
            with: .keyDown, location: .zero, modifierFlags: [], timestamp: 0, windowNumber: 0,
            context: nil, characters: " ", charactersIgnoringModifiers: " ", isARepeat: false, keyCode: 49))
        #expect(TranscriptKey.clickCount(of: click) == 2)
        #expect(TranscriptKey.clickCount(of: key) == nil)
        #expect(TranscriptKey.clickCount(of: nil) == nil)
    }

    @Test("the text takes focus on load only when no button has it", arguments: [
        (false, false, true), (true, false, false), (false, true, false), (true, true, false),
    ])
    func theTextTakesFocusOnLoadOnlyWhenNoButtonHasIt(play: Bool, back: Bool, takes: Bool) {
        let result = TranscriptKey.takesFocusOnLoad(playFocused: play, backFocused: back)
        if takes { #expect(result) } else { #expect(!result) }
    }

    @Test("other keys pass on", arguments: [
        KeyEquivalent.leftArrow, .rightArrow, .tab, .return, "a",
    ])
    func otherKeysPassOn(key: KeyEquivalent) {
        #expect(Self.respond(key) == .ignore)
    }
}

@MainActor
final class FakeTexts {
    var calls: [Int64] = []
    /// Replies for each id, used in order.
    var replies: [Int64: [Result<AudioSegmentDetail?, any Error>]] = [:]
    var holds: [Int64: HeldRead] = [:]
    var connected = true

    func fetch(_ id: Int64) async throws -> AudioSegmentDetail? {
        calls.append(id)
        if let hold = holds[id] { await hold.wait() }
        guard let reply = replies[id]?.first else {
            Issue.record("no reply queued for \(id)")
            throw CancellationError()
        }
        replies[id]?.removeFirst()
        return try reply.get()
    }
}

enum ReplyKind: CaseIterable, Sendable {
    case text, noSpeech, notTranscribed, missing, otherRecording, refused
}

@Suite("Transcript follow fetches", .watchdog)
@MainActor
struct TranscriptFollowFetchTests {
    func follow(
        _ texts: FakeTexts, gate: TextFetchGate = TextFetchGate(),
        sleep: @escaping @MainActor (Duration) async -> Void = { _ in }
    ) -> TranscriptFollow {
        TranscriptFollow(hit: Made.detail(Made.hit), gate: gate,
                         fetch: { try await texts.fetch($0) },
                         isConnected: { texts.connected }, sleep: sleep)
    }

    @Test func fetchesStartNearestThePlayHead() async {
        let texts = FakeTexts()
        let before = Made.segment(2, Made.start - 60_000)
        let atHead = Made.segment(3, Made.start + 30_000)
        let after = Made.segment(4, Made.start + 60_000)
        for s in [before, atHead, after] { texts.replies[s.id] = [.success(Made.detail(s))] }
        let hold = HeldRead()
        texts.holds[atHead.id] = hold
        let f = follow(texts)
        f.update(positionMs: Made.start + 35_000, isPlaying: true)
        f.merge([before, atHead, after])
        #expect(await waitUntil { texts.calls == [3] })
        await hold.release()
        #expect(await waitUntil { texts.calls == [3, 4, 2] })
    }

    @Test func aHiddenSourceStartsNoFetch() async {
        let texts = FakeTexts()
        let system = Made.segment(2, Made.start + 30_000, "system")
        let mic = Made.segment(3, Made.start + 60_000, "mic")
        texts.replies[mic.id] = [.success(Made.detail(mic))]
        let gate = TextFetchGate()
        let f = follow(texts, gate: gate)
        f.merge([system, mic])
        #expect(await waitUntil { f.blocks.first { $0.ref == Made.ref(mic) }?.answer != nil && !gate.busy })
        #expect(texts.calls == [3])
    }

    @Test func aSwitchFetchesTheNewSourceInPlayHeadOrder() async {
        let texts = FakeTexts()
        let before = Made.segment(2, Made.start - 60_000, "system")
        let atHead = Made.segment(3, Made.start + 30_000, "system")
        let after = Made.segment(4, Made.start + 60_000, "system")
        for s in [before, atHead, after] { texts.replies[s.id] = [.success(Made.detail(s))] }
        let gate = TextFetchGate()
        let f = follow(texts, gate: gate)
        f.update(positionMs: Made.start + 35_000, isPlaying: true)
        f.merge([before, atHead, after])
        #expect(!gate.busy)
        f.choose(.system)
        #expect(await waitUntil { texts.calls == [3, 4, 2] && !gate.busy })
    }

    @Test func aSwitchWhileQueuedHandsTheSlotOnWhenNothingShownWaits() {
        let texts = FakeTexts()
        let gate = TextFetchGate()
        let first = GateCaller(gate)
        first.ask()
        let f = follow(texts, gate: gate)
        f.merge([Made.segment(2, Made.start + 30_000, "mic")])
        let next = GateCaller(gate)
        next.ask()
        f.choose(.system)
        withExtendedLifetime(f) { gate.release() }
        #expect(next.starts == 1)
        #expect(texts.calls.isEmpty)
    }

    @Test func aSwitchWhileQueuedFetchesTheNewSourceOnItsTurn() async {
        let texts = FakeTexts()
        let system = Made.segment(3, Made.start + 60_000, "system")
        texts.replies[system.id] = [.success(Made.detail(system))]
        let gate = TextFetchGate()
        let first = GateCaller(gate)
        first.ask()
        let f = follow(texts, gate: gate)
        f.merge([Made.segment(2, Made.start + 30_000, "mic"), system])
        let next = GateCaller(gate)
        next.ask()
        f.choose(.system)
        gate.release()
        #expect(await waitUntil {
            f.blocks.first { $0.ref == Made.ref(system) }?.answer != nil && next.starts == 1
        })
        #expect(texts.calls == [3])
    }

    @Test func aSourceHiddenMidFetchKeepsItsTextForASwitchBack() async {
        let texts = FakeTexts()
        let s = Made.segment(2, Made.start + 30_000, "mic")
        let hold = HeldRead()
        texts.holds[s.id] = hold
        texts.replies[s.id] = [.success(Made.detail(s))]
        let gate = TextFetchGate()
        let f = follow(texts, gate: gate)
        f.merge([s])
        #expect(await waitUntil { texts.calls == [2] })
        f.choose(.system)
        await hold.release()
        #expect(await waitUntil {
            f.blocks.first { $0.ref == Made.ref(s) }?.answer == .text("made-up words") && !gate.busy
        })
        #expect(!f.visibleBlocks.contains { $0.ref == Made.ref(s) })
        f.choose(.mic)
        #expect(f.visibleBlocks.map(\.ref.id) == [1, 2])
        #expect(texts.calls == [2])
    }

    @Test("each reply kind sets its answer", arguments: ReplyKind.allCases)
    func eachReplyKindSetsItsAnswer(kind: ReplyKind) async {
        let texts = FakeTexts()
        let s = Made.segment(2, Made.start + 30_000)
        let expected: FollowBlock.Answer
        switch kind {
        case .text:
            texts.replies[s.id] = [.success(Made.detail(s, text: "made-up words"))]
            expected = .text("made-up words")
        case .noSpeech:
            texts.replies[s.id] = [.success(Made.detail(s, text: nil, transcribed: true))]
            expected = .noSpeech
        case .notTranscribed:
            texts.replies[s.id] = [.success(Made.detail(s, text: nil, transcribed: false))]
            expected = .notTranscribed
        case .missing:
            texts.replies[s.id] = [.success(nil)]
            expected = .removed
        case .otherRecording:
            texts.replies[s.id] = [.success(Made.detail(Made.segment(2, Made.start + 999_000)))]
            expected = .removed
        case .refused:
            texts.replies[s.id] = [.failure(IPCError.daemonError("no", code: nil))]
            expected = .failed
        }
        let f = follow(texts)
        f.merge([s])
        #expect(await waitUntil { f.blocks.first { $0.ref == Made.ref(s) }?.answer == expected })
    }

    @Test func aTimeoutLeavesTheBlockWaitingAndRetries() async {
        let texts = FakeTexts()
        let s = Made.segment(2, Made.start + 30_000)
        texts.replies[s.id] = [.failure(IPCError.replyTimedOut), .success(Made.detail(s))]
        let gate = TextFetchGate()
        let f = follow(texts, gate: gate)
        f.merge([s])
        #expect(await waitUntil { f.blocks.first { $0.ref == Made.ref(s) }?.answer == .text("made-up words") })
        #expect(texts.calls == [2, 2])
        #expect(gate.timeouts == 0)
    }

    @Test func twoTimeoutsStopFetchesUntilAFirstFetchReply() async {
        let texts = FakeTexts(), otherTexts = FakeTexts()
        let s = Made.segment(2, Made.start + 30_000)
        let o = Made.segment(5, Made.start + 30_000)
        let gate = TextFetchGate()
        texts.replies[s.id] = [.failure(IPCError.replyTimedOut), .failure(IPCError.replyTimedOut)]
        let f = follow(texts, gate: gate)
        let other = follow(otherTexts, gate: gate)
        f.merge([s])
        #expect(await waitUntil { gate.isClosed && !gate.busy })
        other.merge([o])
        f.connectionChanged(true)
        f.update(positionMs: Made.start + 31_000, isPlaying: true)
        f.update(positionMs: Made.start + 90_000, isPlaying: true)
        gate.windowFetched(.success(nil), isFirst: false)
        #expect(gate.isClosed)
        #expect(!gate.busy)
        #expect(texts.calls.count == 2)
        #expect(otherTexts.calls.isEmpty)
        texts.replies[s.id] = [.success(Made.detail(s))]
        otherTexts.replies[o.id] = [.success(Made.detail(o))]
        gate.windowFetched(.success(nil), isFirst: true)
        #expect(await waitUntil { f.blocks.first { $0.ref == Made.ref(s) }?.answer == .text("made-up words") })
        #expect(await waitUntil { other.blocks.first { $0.ref == Made.ref(o) }?.answer == .text("made-up words") })
        #expect(texts.calls.count == 3)
    }

    @Test func aConnectionLossWaitsForTheConnectionWithoutUsingATry() async {
        let texts = FakeTexts()
        let s = Made.segment(2, Made.start + 30_000)
        let gate = TextFetchGate()
        texts.replies[s.id] = [.failure(IPCError.connectionClosed)]
        let retry = HeldRead()
        let woke = DurationLog()
        let f = follow(texts, gate: gate, sleep: { duration in
            await retry.wait()
            woke.durations.append(duration)
        })
        f.merge([s])
        #expect(await waitUntil { texts.calls.count == 1 && !gate.busy })
        #expect(texts.calls.count == 1)
        #expect(gate.timeouts == 0)
        texts.replies[s.id] = [.success(Made.detail(s))]
        f.connectionChanged(true)
        #expect(await waitUntil { f.blocks.first { $0.ref == Made.ref(s) }?.answer == .text("made-up words") })
        await retry.release()
        #expect(await waitUntil { woke.durations.count == 2 })
        #expect(texts.calls.count == 2)
    }

    @Test func aReplyAfterASeekIsKept() async {
        let texts = FakeTexts()
        let s = Made.segment(2, Made.start + 30_000)
        let hold = HeldRead()
        texts.holds[s.id] = hold
        texts.replies[s.id] = [.success(Made.detail(s))]
        let f = follow(texts)
        f.merge([s])
        #expect(await waitUntil { texts.calls == [2] })
        f.update(positionMs: Made.start + 3_600_000, isPlaying: true)
        await hold.release()
        #expect(await waitUntil { f.blocks.first { $0.ref == Made.ref(s) }?.answer == .text("made-up words") })
    }

    @Test func aClosedWindowAsksNoMore() async {
        let texts = FakeTexts()
        let gate = TextFetchGate()
        let other = GateCaller(gate)
        other.ask()
        let f = follow(texts, gate: gate)
        f.merge([Made.segment(2, Made.start + 30_000)])
        f.close()
        gate.release()
        #expect(texts.calls.isEmpty)
        #expect(!gate.busy)
    }

    @Test func aStartWithNoConnectionHandsTheSlotOn() {
        let texts = FakeTexts()
        let gate = TextFetchGate()
        let first = GateCaller(gate)
        first.ask()
        let f = follow(texts, gate: gate)
        f.merge([Made.segment(2, Made.start + 30_000)])
        let next = GateCaller(gate)
        next.ask()
        texts.connected = false
        withExtendedLifetime(f) { gate.release() }
        #expect(next.starts == 1)
        #expect(texts.calls.isEmpty)
    }

    @Test func aDroppedWindowHandsTheSlotOn() {
        let texts = FakeTexts()
        let gate = TextFetchGate()
        let first = GateCaller(gate)
        first.ask()
        var f: TranscriptFollow? = follow(texts, gate: gate)
        f?.merge([Made.segment(2, Made.start + 30_000)])
        let next = GateCaller(gate)
        next.ask()
        f = nil
        gate.release()
        #expect(next.starts == 1)
        #expect(texts.calls.isEmpty)
    }

    @Test func aClosedWindowIgnoresLaterMerges() {
        let texts = FakeTexts()
        let gate = TextFetchGate()
        let f = follow(texts, gate: gate)
        f.close()
        f.merge([Made.segment(2, Made.start + 30_000)])
        #expect(!gate.busy)
        #expect(texts.calls.isEmpty)
    }

    @Test func theLossRetryAsksWhenTheReconnectCameMidFetch() async {
        let texts = FakeTexts()
        let s = Made.segment(2, Made.start + 30_000)
        let gate = TextFetchGate()
        let inFlight = HeldRead()
        texts.holds[s.id] = inFlight
        texts.replies[s.id] = [.failure(IPCError.connectionClosed), .success(Made.detail(s))]
        let timers = HeldRead()
        let asked = DurationLog()
        let f = follow(texts, gate: gate, sleep: { duration in
            asked.durations.append(duration)
            await timers.wait()
        })
        f.merge([s])
        #expect(await waitUntil { texts.calls == [2] })
        f.connectionChanged(true)
        await inFlight.release()
        #expect(await waitUntil { asked.durations.count == 2 && !gate.busy })
        #expect(asked.durations == [TranscriptFollow.loadingDelay, TranscriptFollow.lossRetryDelay])
        #expect(texts.calls == [2])
        await timers.release()
        #expect(await waitUntil { f.blocks.first { $0.ref == Made.ref(s) }?.answer == .text("made-up words") })
        #expect(texts.calls == [2, 2])
    }

    @Test func aWindowClosedMidFetchReleasesTheSlotOnce() async {
        let texts = FakeTexts()
        let s = Made.segment(2, Made.start + 30_000)
        let hold = HeldRead()
        texts.holds[s.id] = hold
        texts.replies[s.id] = [.success(Made.detail(s))]
        let gate = TextFetchGate()
        let f = follow(texts, gate: gate)
        f.merge([s])
        #expect(await waitUntil { texts.calls == [2] })
        let other = GateCaller(gate)
        other.ask()
        #expect(other.starts == 0)
        f.close()
        await hold.release()
        #expect(await waitUntil { other.starts == 1 })
        #expect(gate.busy)
        gate.release()
        #expect(!gate.busy)
        #expect(other.starts == 1)
        #expect(texts.calls == [2])
    }
}
