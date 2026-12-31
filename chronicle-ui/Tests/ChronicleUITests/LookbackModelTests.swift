import CoreGraphics
import Foundation
import Testing
@testable import ChronicleUI

/// A made-up recording, answered as the daemon answers.
@MainActor
final class LookbackWorld {
    nonisolated static let day: Int64 = 86_400_000
    /// 10:00 UTC on a day.
    nonisolated static let base = B

    var nowMs = base + 3_600_000
    var uptime: Duration = .seconds(1_000)
    var runs = [ClockRange(fromMs: base - 600_000, toMs: base + 600_000)]
    /// Recorded time by display. One picture every 2 s, whose id is its time.
    var displays = ["1": [ClockRange(fromMs: base - 600_000, toMs: base + 600_000)]]
    /// Recorded time without pictures, on every display.
    var unsaved: [ClockRange] = []
    var sounds: [ClockRange] = []
    /// The newest picture's time by display.
    var newestPictures: [String: Int64] = [:]
    /// The clock was set back after recording. Then the recording past `nowMs` is
    /// stored, and the daemon answers up to its end.
    var clockSetBack = false

    let source = FakeLookbackSource()
    let memory = LookbackMemory()
    var mainDisplay: String? = "1"
    var connected = ConnectedDisplays([])
    var players: [FakePlayer] = []
    var decoded: [FrameLoader.Request] = []
    var heldPaths: Set<String> = []
    var missingPaths: Set<String> = []
    private var parked: [String: [CheckedContinuation<Void, Never>]] = [:]

    private(set) lazy var model = LookbackModel(
        source: source,
        loader: FrameLoader { [self] in await decode($0) },
        makePlayer: { [self] in
            let player = FakePlayer()
            players.append(player)
            return player
        },
        memory: memory, mainDisplay: { [self] in mainDisplay },
        connected: { [self] in connected },
        uptime: { [self] in uptime },
        now: { [self] in Date(timeIntervalSince1970: Double(nowMs) / 1000) })

    init() {
        source.timeline = { [self] in timeline($0) }
        source.frames = { [self] in page($0) }
        source.playback = { [self] in playback($0) }
    }

    static func path(_ ms: Int64, display: String = "1") -> String { "/s/\(display)/\(ms - base).heif" }

    private func decode(_ request: FrameLoader.Request) async -> CGImage? {
        decoded.append(request)
        if heldPaths.contains(request.path) {
            await withCheckedContinuation { parked[request.path, default: []].append($0) }
        }
        return missingPaths.contains(request.path) ? nil : FrameLoaderTests.image(width: request.maxPixels ?? 4_000)
    }

    func finishDecode(_ path: String) {
        heldPaths.remove(path)
        parked.removeValue(forKey: path)?.forEach { $0.resume() }
    }

    /// Where the daemon's answers stop: the present, or the end of what is stored if that is later.
    private var presentMs: Int64 { clockSetBack ? max(nowMs, runs.last?.toMs ?? nowMs) : nowMs }

    func timeline(_ ask: FakeLookbackSource.TimelineAsk) -> ScreenTimeline {
        let end = min(ask.to, presentMs)
        func inside(_ ranges: [ClockRange]) -> [ClockRange] {
            ranges.filter { $0.fromMs < end && ask.from < $0.toMs }
                .map { ClockRange(fromMs: max($0.fromMs, ask.from), toMs: min($0.toMs, end)) }
        }
        func breaks(_ ranges: [ClockRange]) -> [ScreenTimeline.Break] {
            let edges: [Int64?] = [nil] + ranges.map { $0.toMs }
            let nexts: [Int64?] = ranges.map { $0.fromMs } + [nil]
            return zip(edges, nexts).filter { ($0 ?? ask.from) < end && ask.from < ($1 ?? end) }.map { start, stop in
                let from = max(start ?? ask.from, ask.from), to = min(stop ?? end, end)
                return .init(startMs: start, endMs: stop, reasons: [.init(fromMs: from, toMs: to, reason: "paused")])
            }
        }
        return ScreenTimeline(
            completeToMs: end, more: false,
            displays: displays.keys.sorted().map {
                .init(displayId: $0, recorded: inside(displays[$0]!), breaks: breaks(displays[$0]!),
                      newestPictureMs: newestPictures[$0])
            },
            runs: inside(runs), previousRunEndMs: runs.last { $0.toMs <= ask.from }?.toMs,
            nextRunStartMs: runs.first { $0.fromMs >= ask.to }?.fromMs,
            oldestMs: runs.first?.fromMs, newestMs: runs.last?.toMs)
    }

    func page(_ ask: FakeLookbackSource.FramesAsk) -> FramePage {
        var frames = (displays[ask.display] ?? []).flatMap { range in
            stride(from: range.fromMs, to: range.toMs, by: 2_000).map { at in
                ScreenFrame(
                    path: Self.path(at, display: ask.display), mediaOffsetMs: 0, shownFromMs: at,
                    shownToMs: min(at + 2_000, range.toMs), capturedAtMs: at, screenshotId: at - Self.base,
                    appName: "App \(at - Self.base)", windowTitle: "Window")
            }
        }
        frames.removeAll { frame in
            frame.shownToMs <= ask.from || ask.to <= frame.shownFromMs || unsaved.contains { $0.holds(frame.shownFromMs) }
        }
        return FramePage(frames: frames, completeToMs: min(ask.to, presentMs), more: false)
    }

    func playback(_ from: Int64) -> PlaybackRangeReply {
        let next = sounds.first { $0.fromMs > from }?.fromMs
        let stop = PlaybackStop(kind: next == nil ? .end : .gap, resumeAtMs: next, resumeFound: next != nil)
        guard let sound = sounds.first(where: { $0.holds(from) }) else {
            return PlaybackRangeReply(range: nil, run: nil, stop: stop)
        }
        let to = min(from + 60_000, sound.toMs)
        return PlaybackRangeReply(
            range: PlaybackRange(path: "/c/\(from).wav", fromMs: from, toMs: to, segments: [
                .init(id: 1, startMs: sound.fromMs, endMs: sound.toMs, source: "mic"),
                .init(id: 2, startMs: sound.fromMs, endMs: sound.fromMs + 5_000, source: "system"),
            ]),
            run: nil, stop: to == sound.toMs ? stop : nil)
    }

    // MARK: Driving

    /// Lets every reply that is not held land.
    func settle() async { for _ in 0..<60 { await Task.yield() } }

    /// Time passes, and then the window ticks once.
    func advance(_ ms: Int) async {
        uptime += .milliseconds(ms)
        model.tick()
        await settle()
    }

    /// The current sound reports `ms`, given as clock time.
    func hear(_ ms: Int64) {
        guard let player = players.last, let url = player.loadedURL,
              let from = Int64(url.deletingPathExtension().lastPathComponent) else { return }
        player.send(.progressed(Double(ms - from) / 1000))
    }

    var at: Int64 { model.positionMs - Self.base }

    var shownId: Int64? { if case .shown(let frame) = model.pane.picture { frame.screenshotId } else { nil } }
    var isNotRecorded: Bool { if case .notRecorded = model.pane.picture { true } else { false } }

    func shows(_ id: Int64) async -> Bool { await waitUntil { self.shownId == id } }

    func openAudio(_ ms: Int64 = 0) async {
        await model.open(.audio(ms: Self.base + ms))
        await settle()
        await advance(0)
    }

    func openScreen(_ ms: Int64 = 0, display: String? = "1") async {
        await model.open(.screen(rowId: ms, displayId: display, ms: Self.base + ms))
        await settle()
    }
}

private let B: Int64 = 20_000 * 86_400_000 + 10 * 3_600_000
private func range(_ from: Int64, _ to: Int64) -> ClockRange { ClockRange(fromMs: B + from, toMs: B + to) }

@Suite("Look-back model: sound and clock", .watchdog)
@MainActor
struct LookbackModelSoundTests {
    let w = LookbackWorld()

    init() { w.sounds = [range(-600_000, 600_000)] }

    var asks: [Int64] { w.source.playbackAsks.map { $0 - B } }

    @Test func aLoadedRangeAloneDoesNotDriveTheClock() async {
        await w.openAudio()
        #expect(w.players.last?.plays == 1)
        await w.advance(1_000)
        #expect(w.at == 0)
    }

    @Test func theFirstProgressHandsTheClockOver() async {
        await w.openAudio()
        w.hear(B + 300)
        await w.advance(0)
        #expect(w.at == 300)
        await w.advance(100)
        #expect(w.at == 400)
        w.hear(B + 900)
        await w.advance(0)
        #expect(w.at == 900)
    }

    @Test func aSmallLagDoesNotMoveTheClockBackAndALongOneDoes() async {
        await w.openAudio()
        w.hear(B + 100)
        await w.advance(0)
        w.uptime += .milliseconds(1_000)
        w.hear(B + 1_010)
        await w.advance(0)
        #expect(w.at == 1_100)
        w.uptime += .milliseconds(2_000)
        w.hear(B + 1_500)
        await w.advance(0)
        #expect(w.at == 1_500)
    }

    @Test func aRangeWithAStopPlaysToItsEnd() async {
        w.sounds = [range(-1_000, 10_000), range(30_000, 60_000)]
        await w.openAudio()
        w.hear(B + 9_000)
        await w.advance(0)
        #expect(w.model.skipToMs == nil)
        #expect(w.at == 9_000)
        w.players.last?.send(.ended)
        #expect(w.model.skipToMs == B + 30_000)
    }

    @Test func afterASilenceStopTheClockKeepsRunning() async {
        w.sounds = [range(-1_000, 10_000), range(30_000, 60_000)]
        await w.openAudio()
        w.hear(B + 9_900)
        await w.advance(0)
        w.players.last?.send(.ended)
        await w.advance(3_000)
        #expect(w.at == 12_900)
        #expect(w.model.phase == .playing)
        #expect(w.model.skipToMs == B + 30_000)
        #expect(await w.shows(12_000))
    }

    @Test func theResumeRangeLoadsFiveSecondsAhead() async {
        w.sounds = [range(30_000, 60_000)]
        await w.openAudio()
        await w.advance(0)
        await w.advance(24_900)
        #expect(asks == [0])
        await w.advance(100)
        #expect(asks == [0, 30_000])
        #expect(w.model.skipToMs == B + 30_000)
        await w.advance(4_900)
        #expect(w.players.last?.plays == 0)
        await w.advance(100)
        #expect(w.players.last?.plays == 1)
        #expect(asks == [0, 30_000])
        #expect(w.model.skipToMs == nil)
    }

    @Test func aStopWithNoResumeFoundHidesSkipAndAsksAgain() async {
        w.source.playback = { _ in .init(range: nil, run: nil, stop: .init(kind: .silence, resumeAtMs: B + 20_000, resumeFound: false)) }
        await w.openAudio()
        #expect(w.model.skipToMs == nil)
        await w.advance(0)
        await w.advance(14_900)
        #expect(asks == [0])
        await w.advance(100)
        #expect(asks == [0, 20_000])
        // The same answer again must not send a request on every tick.
        for _ in 0..<5 { await w.advance(100) }
        #expect(asks == [0, 20_000])
    }

    @Test func anEndStopLeavesTheTimerDriving() async {
        w.sounds = []
        await w.openAudio()
        for _ in 0..<5 { await w.advance(10_000) }
        #expect(w.at == 50_000)
        #expect(asks == [0])
        w.runs = [range(-600_000, 700_000)]
        await w.model.refreshLive()
        await w.advance(0)
        #expect(asks == [0, 50_000])
    }

    /// The run grew while the player was paused, and recording has stopped since.
    @Test func playAsksAgainAfterAnOldEndStop() async {
        w.sounds = [range(-600_000, 0)]
        await w.openScreen()
        #expect(asks == [0])
        w.sounds = [range(-600_000, 600_000)]
        await w.model.refreshLive()
        w.model.play()
        await w.settle()
        await w.advance(0)
        #expect(asks == [0, 0])
        #expect(w.players.last?.plays == 1)
    }

    @Test func playDuringAScrubTakesTheSoundOfThePlace() async {
        await w.openScreen(100_000)
        w.model.move(to: B + 20_000, scrubbing: true)
        w.model.play()
        await w.settle()
        await w.advance(0)
        #expect(asks == [100_000, 20_000])
        #expect(w.players.last?.plays == 1)
        #expect(w.at == 20_000)
    }

    @Test func playAfterAPauseDuringAScrubTakesTheSoundOfThePlace() async {
        await w.openScreen(100_000)
        w.model.play()
        await w.settle()
        w.model.move(to: B + 20_000, scrubbing: true)
        w.model.pause()
        w.model.play()
        await w.settle()
        #expect(asks == [100_000, 20_000])
    }

    @Test func playAfterAStepThatFoundNothingTakesTheSoundOfThePlace() async {
        w.unsaved = [range(-600_000, 99_000)]
        await w.openScreen(100_000)
        w.model.move(to: B + 20_000, scrubbing: true)
        w.model.step(by: -1)
        #expect(await waitUntil { asks == [100_000, 20_000] })
        #expect(w.at == 20_000)
        w.model.play()
        await w.settle()
        #expect(asks == [100_000, 20_000])
    }

    /// A key held down steps many times while one prepare is slow.
    @Test func quickMovesKeepOneSoundRequestOut() async {
        await w.openScreen()
        w.sounds = []
        let held = HeldRead()
        w.source.heldPlaybacks = [1: held]
        for n in 1...25 {
            w.model.move(to: B + 100_000 + Int64(n) * 1_000, scrubbing: false)
            await w.settle()
        }
        #expect(asks == [0, 101_000])
        await held.release()
        await w.settle()
        #expect(asks == [0, 101_000, 125_000])
    }

    @Test func playWaitsTwoSecondsForSound() async {
        let held = HeldRead()
        w.source.heldPlaybacks = [0: held]
        await w.openAudio()
        await w.advance(1_900)
        #expect(w.at == 0)
        await w.advance(100)
        await w.advance(500)
        #expect(w.at == 500)
        await held.release()
    }

    @Test func lateSoundJoinsByASeek() async {
        let held = HeldRead()
        w.source.heldPlaybacks = [0: held]
        await w.openAudio()
        await w.advance(2_000)
        await w.advance(8_000)
        await held.release()
        await w.settle()
        await w.advance(0)
        #expect(w.players.last?.plays == 1)
        #expect(w.players.last?.seeks == [8])
        w.hear(B + 7_920)
        await w.advance(0)
        #expect(w.at == 8_000)
    }

    @Test func aLateNextRangeJoinsByASeek() async {
        let held = HeldRead()
        w.source.heldPlaybacks = [1: held]
        await w.openAudio()
        w.hear(B + 59_900)
        await w.advance(0)
        w.players.last?.send(.ended)
        await w.advance(3_100)
        #expect(w.at == 63_000)
        await held.release()
        #expect(await waitUntil { w.players.last?.seeks == [3] })
        await w.advance(100)
        #expect(w.at == 63_100)
    }

    @Test func playBeforeAPreloadIsDueKeepsItPaused() async {
        w.sounds = [range(100_000, 200_000)]
        await w.openAudio(90_000)
        await w.advance(0)
        await w.advance(6_000)
        #expect(asks == [90_000, 100_000])
        w.model.pause()
        w.model.play()
        await w.advance(3_900)
        #expect(w.at == 99_900)
        #expect(w.players.last?.plays == 0)
        await w.advance(100)
        #expect(w.players.last?.plays == 1)
    }

    @Test func aMoveWhilePreparingDropsThatSound() async {
        let held = HeldRead()
        w.source.heldPlaybacks = [0: held]
        await w.openAudio()
        w.model.move(to: B + 100_000, scrubbing: false)
        await w.settle()
        await held.release()
        await w.settle()
        #expect(asks == [0, 100_000])
        #expect(w.players.map { $0.loadedURL?.lastPathComponent } == ["\(B + 100_000).wav"])
    }

    @Test func aResumeTimeThatIsSilentTooNamesTheNextOne() async {
        w.source.playback = { from in
            .init(range: nil, run: nil, stop: .init(kind: .silence, resumeAtMs: from == B ? B + 10_000 : B + 40_000, resumeFound: true))
        }
        await w.openAudio()
        #expect(w.model.skipToMs == B + 10_000)
        await w.advance(0)
        await w.advance(5_000)
        #expect(w.model.skipToMs == B + 40_000)
    }

    @Test func soundThatLandsPastItsRangeIsAskedForAgain() async {
        let held = HeldRead()
        w.source.heldPlaybacks = [0: held]
        await w.openAudio()
        await w.advance(2_000)
        await w.advance(70_000)
        await held.release()
        await w.settle()
        await w.advance(0)
        #expect(asks == [0, 70_000])
    }

    @Test func aFailedSoundRequestShowsANoticeAndPicturesGoOn() async {
        w.source.playback = { _ in throw IPCError.daemonError("made up", code: .invalidRequest) }
        await w.openAudio()
        await w.advance(0)
        #expect(w.model.soundNotice == "Couldn't play the sound here")
        await w.advance(4_000)
        #expect(w.at == 4_000)
        #expect(await w.shows(4_000))
        w.model.pause()
        w.model.play()
        await w.settle()
        #expect(asks == [0, 4_000])
    }

    @Test func failedSoundComesBackAtTheTimeOfThePictures() async {
        let real = w.source.playback
        w.source.playback = { _ in throw IPCError.daemonError("made up", code: .invalidRequest) }
        await w.openAudio()
        await w.advance(29_000)
        #expect(asks == [0])
        w.source.playback = real
        let held = HeldRead()
        w.source.heldPlaybacks = [1: held]
        await w.advance(1_000)
        #expect(asks == [0, 30_000])
        // The pictures go on and the notice stays until there is sound.
        await w.advance(1_500)
        #expect(w.at == 31_500)
        #expect(await w.shows(30_000))
        #expect(w.model.soundNotice == "Couldn't play the sound here")
        await held.release()
        await w.settle()
        await w.advance(500)
        #expect(w.at == 32_000)
        #expect(w.model.soundNotice == nil)
        #expect(w.players.last?.plays == 1)
        #expect(w.players.last?.seeks.last == 2)
    }

    @Test func aPauseDuringTheRetryDoesNotKeepTheNotice() async {
        let real = w.source.playback
        w.source.playback = { _ in throw IPCError.daemonError("made up", code: .invalidRequest) }
        await w.openAudio()
        w.source.playback = real
        let held = HeldRead()
        w.source.heldPlaybacks = [1: held]
        await w.advance(30_000)
        #expect(w.model.soundNotice != nil)
        w.model.pause()
        await held.release()
        await w.settle()
        #expect(w.model.soundNotice == nil)
    }

    @Test func failedSoundIsAskedForEvery30Seconds() async {
        w.source.playback = { _ in throw IPCError.daemonError("made up", code: .invalidRequest) }
        await w.openAudio()
        for _ in 0..<95 { await w.advance(1_000) }
        // Each wait starts at the tick that sees the failure.
        #expect(asks == [0, 30_000, 61_000, 92_000])
        w.model.pause()
        for _ in 0..<60 { await w.advance(1_000) }
        #expect(asks.count == 4)
    }

    @Test func aLostConnectionAsksForNoSound() async {
        w.source.playback = { _ in throw IPCError.daemonError("made up", code: .invalidRequest) }
        await w.openAudio()
        await w.model.connectionChanged(false)
        for _ in 0..<60 { await w.advance(1_000) }
        #expect(asks == [0])
    }

    @Test func aResultsTranscriptIsThereWithoutItsSound() async {
        w.source.playback = { _ in throw IPCError.daemonError("made up", code: .invalidRequest) }
        let own = PlaybackSegment(id: 9, startMs: B, endMs: B + 20_000, source: "mic")
        await w.model.open(.audio(ms: B, segment: own))
        await w.settle()
        #expect(w.model.transcripts == [own])
        await w.model.connectionChanged(false)
        await w.model.connectionChanged(true)
        await w.settle()
        #expect(w.model.transcripts == [own])
        w.model.move(to: B + 20_000, scrubbing: false)
        #expect(w.model.transcripts.isEmpty)
        w.model.move(to: B + 19_999, scrubbing: false)
        #expect(w.model.transcripts == [own])
        await w.openScreen(0)
        #expect(w.model.transcripts.isEmpty)
    }

    @Test func aResultsTranscriptIsOfferedOnce() async {
        // The fake daemon's mic segment has the id 1.
        await w.model.open(.audio(ms: B, segment: PlaybackSegment(id: 1, startMs: B, endMs: B + 20_000, source: "mic")))
        await w.settle()
        #expect(w.model.transcripts.map(\.id) == [1])
    }

    @Test(arguments: [true, false]) func skipNeverGoesBack(fails: Bool) async {
        w.sounds = [range(30_000, 60_000)]
        await w.openAudio()
        let held = HeldRead()
        if fails {
            w.source.playback = { _ in throw IPCError.daemonError("made up", code: .invalidRequest) }
        } else {
            w.source.heldPlaybacks = [1: held]
        }
        await w.advance(26_000)
        #expect(asks == [0, 30_000])
        #expect(w.model.skipToMs == (fails ? nil : B + 30_000))
        await w.advance(8_000)
        #expect(w.model.skipToMs == nil)
        w.model.skipToNextSound()
        #expect(w.at == 34_000)
        await held.release()
    }

    @Test func skipGoesToTheTimeItShowed() async {
        w.sounds = [range(30_000, 60_000)]
        await w.openAudio()
        w.model.skipToNextSound()
        #expect(w.at == 30_000)
        #expect(w.model.phase == .playing)
        await w.settle()
        await w.advance(0)
        #expect(w.players.last?.plays == 1)
    }

    @Test func pauseKeepsTheTimeAndPlayGoesOnFromThere() async {
        await w.openAudio()
        w.hear(B + 500)
        await w.advance(0)
        w.uptime += .milliseconds(100)
        w.model.pause()
        #expect(w.players.last?.pauses == 1)
        w.uptime += .seconds(60)
        w.model.play()
        #expect(w.at == 600)
        #expect(w.players.last?.plays == 2)
    }

    @Test func aScrubSendsNoSoundRequestUntilItEnds() async {
        await w.openAudio()
        for n in 1...10 { w.model.move(to: B + Int64(n) * 100_000, scrubbing: n < 10); await w.settle() }
        #expect(asks == [0, 600_000 + 400_000])
    }

    @Test func transcriptsAreTheSegmentsAtTheClock() async {
        w.sounds = [range(0, 20_000), range(40_000, 60_000)]
        await w.openAudio()
        #expect(w.model.transcripts.map(\.source) == ["mic", "system"])
        w.hear(B + 6_000)
        await w.advance(0)
        #expect(w.model.transcripts.map(\.source) == ["mic"])
        w.model.move(to: B + 30_000, scrubbing: false)
        await w.settle()
        #expect(w.model.transcripts.isEmpty)
    }
}

@Suite("Look-back model: runs", .watchdog)
@MainActor
struct LookbackModelRunTests {
    let w = LookbackWorld()

    @Test func playbackStopsAtTheRunsEnd() async {
        w.runs = [range(-60_000, 10_000), range(100_000, 200_000)]
        w.displays = ["1": w.runs]
        w.sounds = w.runs
        await w.openAudio()
        w.hear(B + 9_900)
        await w.advance(0)
        await w.advance(200)
        #expect(w.model.phase == .atBreak(continueAtMs: B + 100_000))
        #expect(w.at == 10_000)
        #expect(w.players.last?.pauses == 1)
        #expect(w.isNotRecorded)
        w.model.continueAtNextRun()
        await w.settle()
        #expect(w.at == 100_000)
        #expect(w.model.phase == .playing)
    }

    @Test func aLateTickDoesNotRunThroughABreak() async {
        w.runs = [range(-60_000, 10_000), range(21_000, 200_000)]
        w.displays = ["1": w.runs]
        await w.openAudio()
        await w.advance(9_900)
        #expect(w.at == 9_900)
        await w.advance(12_000)
        #expect(w.model.phase == .atBreak(continueAtMs: B + 21_000))
        #expect(w.at == 10_000)
        w.model.continueAtNextRun()
        await w.settle()
        await w.advance(0)
        await w.advance(100)
        #expect(w.model.phase == .playing)
        #expect(w.at == 21_100)
    }

    @Test func soundWithNoPictureKeepsPlaying() async {
        w.displays = ["1": [range(-60_000, 5_000)]]
        w.sounds = w.runs
        await w.openAudio()
        w.hear(B + 6_000)
        await w.advance(0)
        #expect(w.at == 6_000)
        #expect(w.model.phase == .playing)
        #expect(w.isNotRecorded)
    }

    @Test func aSoundGapInsideARunDoesNotStopPlayback() async {
        w.sounds = [range(-1_000, 0), range(300_000, 400_000)]
        await w.openAudio()
        await w.advance(0)
        await w.advance(200_000)
        #expect(w.at == 200_000)
        #expect(w.model.phase == .playing)
    }

    @Test func theEndOfAllDataIsAskedForOnceMore() async {
        w.runs = [range(-60_000, 10_000)]
        w.displays = ["1": w.runs]
        w.nowMs = B + 10_000
        await w.openAudio()
        await w.advance(0)
        w.runs = [range(-60_000, 40_000)]
        w.displays = ["1": w.runs]
        w.sounds = [range(9_000, 40_000)]
        w.nowMs = B + 40_000
        await w.advance(10_100)
        #expect(w.model.phase == .playing)
        #expect(w.at == 10_000)
        await w.advance(4_000)
        #expect(await w.shows(14_000))
        #expect(w.players.last?.plays == 1)
        await w.advance(30_000)
        #expect(w.model.phase == .atEnd)
        #expect(w.at == 40_000)
        #expect(w.source.timelineAsks.count == 3)
    }

    /// Playing at the present must not stop and ask again on every tick.
    @Test func aLittleGrowthAtThePresentIsTheEnd() async {
        w.runs = [range(-60_000, 10_000)]
        w.displays = ["1": w.runs]
        w.nowMs = B + 10_000
        await w.openAudio()
        await w.advance(0)
        w.runs = [range(-60_000, 10_400)]
        w.nowMs = B + 10_400
        await w.advance(10_100)
        #expect(w.model.phase == .atEnd)
    }

    @Test(arguments: [Int64(5_000), 500]) func recordingThatGrowsAcrossABlockEdgePlaysOn(before: Int64) async {
        let midnight = 14 * Int64(3_600_000)
        w.runs = [range(midnight - 60_000, midnight - before)]
        w.displays = ["1": w.runs]
        w.nowMs = B + midnight - before
        await w.openAudio(midnight - before - 5_000)
        await w.advance(0)
        w.runs = [range(midnight - 60_000, midnight + 30_000)]
        w.displays = ["1": w.runs]
        w.nowMs = B + midnight + 30_000
        await w.advance(5_100)
        #expect(w.model.phase == .playing)
        await w.advance(Int(before) + 4_000)
        #expect(w.at == midnight + 4_000)
        #expect(w.model.phase == .playing)
        #expect(await w.shows(midnight + 4_000))
    }

    @Test func aPauseDuringTheLastCheckShowsTheBreak() async {
        w.runs = [range(-60_000, 10_000)]
        w.displays = ["1": w.runs]
        await w.openAudio()
        await w.advance(0)
        let held = HeldRead()
        w.source.heldTimelines = [1: held]
        await w.advance(10_100)
        w.model.pause()
        #expect(w.model.phase == .paused)
        #expect(w.isNotRecorded)
        await held.release()
    }

    @Test func aMoveDuringTheLastCheckWins() async {
        w.runs = [range(-60_000, 10_000)]
        w.displays = ["1": w.runs]
        await w.openAudio()
        await w.advance(0)
        let held = HeldRead()
        w.source.heldTimelines = [1: held]
        await w.advance(10_100)
        w.model.move(to: B + 2_000, scrubbing: false)
        await held.release()
        await w.settle()
        #expect(w.model.phase == .playing)
        #expect(w.at == 2_000)
    }
}

@Suite("Look-back model: pictures", .watchdog)
@MainActor
struct LookbackModelPictureTests {
    let w = LookbackWorld()

    @Test func thePictureIsTheOneWhoseSpanHoldsTheClock() async {
        await w.openAudio()
        await w.advance(0)
        await w.advance(1_999)
        #expect(await w.shows(0))
        await w.advance(1)
        #expect(await w.shows(2_000))
    }

    @Test func aScreenResultOpensPausedOnItsDisplay() async {
        w.displays["9"] = w.displays["1"]
        w.sounds = [range(-600_000, 600_000)]
        await w.openScreen(4_000, display: "9")
        #expect(w.model.phase == .paused)
        #expect(w.model.displayId == "9")
        #expect(await w.shows(4_000))
        #expect(w.players.last?.plays == 0)
        #expect(w.memory.lastDisplayId == "9")
    }

    @Test func anAudioResultPlaysAtOnce() async {
        await w.openAudio()
        #expect(w.model.phase == .playing)
    }

    @Test func anAudioResultOpensOnTheLastViewedDisplay() async {
        let all = w.displays["1"]!
        w.displays = ["1": all, "2": all, "3": all]
        w.memory.lastDisplayId = "3"
        w.mainDisplay = "2"
        await w.openAudio()
        #expect(w.model.displayId == "3")
        w.memory.lastDisplayId = "8"
        await w.openAudio()
        #expect(w.model.displayId == "2")
        w.mainDisplay = "7"
        w.source.frames = { [w] ask in
            let page = w.page(ask)
            // Display 2 has the picture taken nearest to the time.
            let late: Int64 = ask.display == "2" ? 100 : 900
            return FramePage(
                frames: page.frames.map {
                    .init(path: $0.path, mediaOffsetMs: 0, shownFromMs: $0.shownFromMs, shownToMs: $0.shownToMs,
                          capturedAtMs: $0.capturedAtMs + late, screenshotId: $0.screenshotId, appName: nil, windowTitle: nil)
                }, completeToMs: page.completeToMs, more: false)
        }
        await w.openAudio()
        #expect(w.model.displayId == "2")
    }

    /// The day is held from before display 1 went away and 2 took over.
    @Test(arguments: [true, false]) func anAudioResultInAnOpenPlayerFindsANewDisplay(works: Bool) async {
        w.displays = ["1": [range(-600_000, 100_000)], "2": [range(100_000, 600_000)]]
        w.nowMs = B + 50_000
        await w.openScreen()
        #expect(await w.shows(0))
        w.nowMs = B + 400_000
        w.mainDisplay = "2"
        if !works { w.source.timeline = { _ in throw IPCError.daemonError("made up", code: .invalidRequest) } }
        await w.openAudio(300_000)
        #expect(w.model.displayId == (works ? "2" : "1"))
        #expect(w.model.isAtATime)
        if works { #expect(await w.shows(300_000)) }
    }

    @Test func anAudioResultWithNoDisplayRecordedShowsABreak() async {
        w.displays = ["1": [range(-600_000, -10_000)], "2": [range(-600_000, -10_000)]]
        w.memory.lastDisplayId = "2"
        await w.openAudio()
        #expect(w.model.displayId == "2")
        #expect(w.isNotRecorded)
        #expect(w.model.phase == .playing)
    }

    @Test func playbackLoadsAhead() async {
        await w.openAudio()
        await w.advance(0)
        #expect(await waitUntil { w.decoded.map(\.path).contains(LookbackWorld.path(B + 4_000)) })
        #expect(!w.decoded.map(\.path).contains(LookbackWorld.path(B + 6_000)))
        await w.advance(39_900)
        #expect(w.source.frameAsks.count == 1)
        for _ in 0..<5 { await w.advance(100) }
        #expect(w.source.frameAsks.map(\.from) == [B - 30_000, B + 60_000])
        #expect(w.source.frameAsks.last?.to == B + 120_000)
    }

    @Test func actualSizeWhilePausedLoadsTheFullPicture() async {
        await w.openScreen()
        #expect(await w.shows(0))
        w.model.actualSize = true
        #expect(await waitUntil { w.model.pane.image?.width == 4_000 })
        #expect(w.decoded.last == .init(path: LookbackWorld.path(B), maxPixels: nil))
        w.model.actualSize = false
        #expect(await waitUntil { w.model.pane.image?.width == 1_200 })
    }

    @Test func aResizeWhilePausedLoadsTheNewSize() async {
        await w.openScreen()
        #expect(await w.shows(0))
        w.model.fitPixels = 800
        #expect(await waitUntil { w.model.pane.image?.width == 800 })
    }

    @Test func closingGoesBackToFit() async {
        await w.openScreen()
        w.model.actualSize = true
        #expect(await waitUntil { w.model.pane.image?.width == 4_000 })
        // A size that is not loaded yet, so asking for it would show.
        w.model.fitPixels = 900
        let count = w.decoded.count
        w.model.close()
        await w.settle()
        #expect(!w.model.actualSize)
        #expect(w.model.pane.image == nil)
        #expect(w.decoded.count == count)
    }

    @Test func closingDropsThePicturesHeld() async {
        await w.openScreen()
        #expect(await w.shows(0))
        await w.settle()
        let count = w.decoded.count
        w.model.close()
        await w.openScreen()
        #expect(await w.shows(0))
        #expect(w.decoded.count > count)
    }

    @Test func aMissingRowIsRemoved() async {
        await w.model.open(.screen(rowId: 5, displayId: "1", ms: B + 1_000))
        await w.settle()
        #expect(w.model.pane.picture == .removed)
        #expect(w.model.pane.image == nil)
        #expect(w.decoded.isEmpty)
    }

    @Test(arguments: [(-1, 0), (-2, -2_000), (1, 2_000)]) func aStepFromARemovedRowMissesNoPicture(
        count: Int, shown: Int64
    ) async {
        await w.model.open(.screen(rowId: 5, displayId: "1", ms: B + 1_000))
        await w.settle()
        #expect(w.model.pane.picture == .removed)
        w.model.step(by: count)
        #expect(await w.shows(shown))
    }

    /// The first picture after a removed one can stand for its time too.
    @Test(arguments: [(1, 2_000), (2, 4_000), (-1, -2_000)]) func aStepFromARemovedRowSeesALaterPictureInItsPlace(
        count: Int, shown: Int64
    ) async {
        let page = w.source.frames
        w.source.frames = { ask in
            let reply = try page(ask)
            return FramePage(frames: reply.frames.compactMap { frame in
                if frame.shownFromMs == B { return nil }
                guard frame.shownFromMs == B + 2_000 else { return frame }
                return ScreenFrame(
                    path: frame.path, mediaOffsetMs: 0, shownFromMs: B, shownToMs: frame.shownToMs,
                    capturedAtMs: frame.capturedAtMs, screenshotId: frame.screenshotId, appName: nil, windowTitle: nil)
            }, completeToMs: reply.completeToMs, more: false)
        }
        await w.model.open(.screen(rowId: 5, displayId: "1", ms: B + 1_000))
        await w.settle()
        #expect(w.model.pane.picture == .removed)
        w.model.step(by: count)
        #expect(await w.shows(shown))
    }

    @Test func aRowSharingItsTimeIsNotRemoved() async {
        await w.model.open(.screen(rowId: 5, displayId: "1", ms: B + 2_000))
        #expect(await w.shows(2_000))
    }

    @Test func aLateDecodeDoesNotCoverABreak() async {
        w.displays = ["1": [range(-600_000, 10_000)]]
        w.heldPaths = [LookbackWorld.path(B)]
        await w.openScreen()
        w.model.move(to: B + 20_000, scrubbing: false)
        #expect(w.isNotRecorded)
        w.finishDecode(LookbackWorld.path(B))
        await w.settle()
        try? await Task.sleep(for: .milliseconds(20))
        #expect(w.isNotRecorded)
        #expect(w.model.pane.image == nil)
    }

    @Test func aLateDecodeDoesNotCoverRemoved() async {
        w.heldPaths = [LookbackWorld.path(B)]
        await w.openScreen()
        await w.model.open(.screen(rowId: 5, displayId: "1", ms: B + 1_000))
        w.finishDecode(LookbackWorld.path(B))
        await w.settle()
        try? await Task.sleep(for: .milliseconds(20))
        #expect(w.model.pane.picture == .removed)
    }

    @Test func movingAwayFromARemovedRowShowsPicturesAgain() async {
        await w.model.open(.screen(rowId: 5, displayId: "1", ms: B + 1_000))
        w.model.move(to: B + 1_500, scrubbing: false)
        #expect(await w.shows(0))
    }

    @Test func aMissingFileIsNamed() async {
        w.missingPaths = [LookbackWorld.path(B)]
        await w.openScreen()
        #expect(await waitUntil { if case .fileMissing(let frame) = w.model.pane.picture { frame.screenshotId == 0 } else { false } })
    }

    /// The missing one lands while a newer picture is still loading.
    @Test func aMissingFileFromAnOlderPlaceIsNotNamed() async {
        w.missingPaths = [LookbackWorld.path(B)]
        w.heldPaths = [LookbackWorld.path(B), LookbackWorld.path(B + 2_000)]
        await w.openScreen()
        #expect(await waitUntil { w.decoded.count == 1 })
        w.model.move(to: B + 2_000, scrubbing: false)
        #expect(await waitUntil { w.decoded.count == 2 })
        w.finishDecode(LookbackWorld.path(B))
        await w.settle()
        try? await Task.sleep(for: .milliseconds(20))
        #expect(w.model.pane.picture == .loading)
        w.finishDecode(LookbackWorld.path(B + 2_000))
        #expect(await w.shows(2_000))
    }

    @Test func recordedTimeWithNoFrameIsNotSaved() async {
        w.unsaved = [range(4_000, 8_000)]
        await w.openScreen()
        w.model.move(to: B + 5_000, scrubbing: false)
        #expect(w.model.pane.picture == .notSaved)
        w.model.move(to: B + 200_000, scrubbing: false)
        #expect(w.model.pane.picture == .loading)
        #expect(await w.shows(200_000))
    }

    @Test(arguments: [true, false]) func aSecondTargetReplacesTheFirst(holdsTimeline: Bool) async {
        let held = HeldRead()
        if holdsTimeline { w.source.heldTimelines = [0: held] } else { w.heldPaths = [LookbackWorld.path(B)] }
        let first = Task { await w.model.open(.audio(ms: B)) }
        #expect(await waitUntil { holdsTimeline ? w.source.timelineAsks.count == 1 : w.decoded.count == 1 })
        await w.openScreen(100_000)
        #expect(await w.shows(100_000))
        await held.release()
        w.finishDecode(LookbackWorld.path(B))
        await first.value
        await w.settle()
        try? await Task.sleep(for: .milliseconds(20))
        #expect(w.at == 100_000)
        #expect(w.shownId == 100_000)
        #expect(w.model.phase == .paused)
        #expect(w.source.playbackAsks.last == B + 100_000)
    }

    @Test func theOpeningRequestSetsItsFlagOnce() async {
        let held = HeldRead()
        w.source.heldTimelines = [0: held]
        let first = Task { await w.openScreen() }
        #expect(await waitUntil { w.source.timelineAsks.count == 1 })
        await w.settle()
        #expect(w.source.frameAsks.isEmpty)
        #expect(w.decoded.isEmpty)
        await held.release()
        await first.value
        await w.openScreen(2_000)
        w.model.move(to: B - LookbackWorld.day, scrubbing: false)
        await w.settle()
        #expect(w.source.timelineAsks.map(\.opening) == [true, false])
        w.model.close()
        await w.openScreen()
        #expect(w.source.timelineAsks.map(\.opening) == [true, false, true])
    }

    @Test func aFailedFrameRequestTakesTheOldPictureDown() async {
        await w.openScreen()
        #expect(await w.shows(0))
        let frames = w.source.frames
        w.source.frames = { _ in throw IPCError.daemonError("made up", code: .invalidRequest) }
        w.model.move(to: B + 300_000, scrubbing: false)
        await w.settle()
        #expect(w.model.pane.picture == .loading)
        #expect(w.model.pane.image == nil)
        w.source.frames = frames
        await w.model.refreshLive()
        #expect(await w.shows(300_000))
    }

    @Test func aFrameRequestThatFailsLateTakesTheOldPictureDown() async {
        w.sounds = []
        await w.openScreen()
        #expect(await w.shows(0))
        w.model.play()
        let held = HeldRead()
        w.source.heldFrames = [w.source.frameAsks.count: held]
        w.source.frames = { _ in throw IPCError.daemonError("made up", code: .invalidRequest) }
        w.model.move(to: B + 300_000, scrubbing: false)
        await w.settle()
        await w.advance(0)
        await w.advance(1_000)
        w.model.pause()
        #expect(w.at == 301_000)
        await held.release()
        await w.settle()
        #expect(w.model.pane.picture == .loading)
        #expect(w.model.pane.image == nil)
    }

    @Test func playPastTheLoadedPicturesTakesTheLastOneDown() async {
        w.sounds = []
        await w.openScreen()
        #expect(await w.shows(0))
        w.source.frames = { _ in throw IPCError.daemonError("made up", code: .invalidRequest) }
        w.model.play()
        await w.settle()
        await w.advance(0)
        for _ in 0..<15 { await w.advance(5_000) }
        #expect(w.at == 75_000)
        #expect(w.model.pane.picture == .loading)
    }

    @Test func aLoadAheadFromBeforeAMoveDoesNotBlankThePicture() async {
        w.sounds = []
        await w.openScreen()
        #expect(await w.shows(0))
        w.model.play()
        await w.settle()
        let asks = w.source.frameAsks.count
        let ahead = HeldRead(), moved = HeldRead()
        w.source.heldFrames = [asks: ahead, asks + 1: moved]
        let page = w.source.frames
        w.source.frames = { ask in
            if ask.from < B + 200_000 { throw IPCError.daemonError("made up", code: .invalidRequest) }
            return try page(ask)
        }
        for _ in 0..<12 where w.source.frameAsks.count == asks { await w.advance(5_000) }
        #expect(w.source.frameAsks.count == asks + 1)
        w.model.move(to: B + 400_000, scrubbing: false)
        await w.settle()
        await ahead.release()
        await w.settle()
        #expect(w.shownId != nil)
        await moved.release()
        #expect(await w.shows(400_000))
    }

    @Test func aFailedTimelineRequestTakesTheOldPictureDown() async {
        await w.openScreen()
        #expect(await w.shows(0))
        let timeline = w.source.timeline
        w.source.timeline = { _ in throw IPCError.daemonError("made up", code: .invalidRequest) }
        w.model.move(to: B - 2 * LookbackWorld.day, scrubbing: false)
        await w.settle()
        #expect(w.model.pane.picture == .loading)
        w.source.timeline = timeline
        await w.model.refreshLive()
        #expect(await waitUntil { w.isNotRecorded })
    }

    @Test func aMoveToTheNewestTimeWaitsForItsPicture() async {
        w.nowMs = B + 10_000
        w.runs = [range(-60_000, 40_000)]
        w.displays = ["1": w.runs]
        await w.openScreen(8_000)
        #expect(await w.shows(8_000))
        w.nowMs = B + 40_000
        w.model.move(to: B + 30_000, scrubbing: false)
        #expect(w.shownId == 8_000)
        #expect(await w.shows(30_000))
        // Nothing was recorded for the last part, and the daemon has to say so.
        w.nowMs = B + 90_000
        w.model.move(to: B + 80_000, scrubbing: false)
        #expect(await waitUntil { w.isNotRecorded })
    }

    @Test func aMissingFileIsNamedAgainAfterAScrubAway() async {
        w.missingPaths = [LookbackWorld.path(B)]
        await w.openScreen()
        func isMissing() -> Bool { if case .fileMissing = w.model.pane.picture { true } else { false } }
        #expect(await waitUntil { isMissing() })
        w.model.move(to: B + 300_000, scrubbing: true)
        #expect(w.model.pane.picture == .loading)
        w.model.move(to: B, scrubbing: true)
        #expect(await waitUntil { isMissing() })
    }

    /// The view keeps the Fit layout until the full picture is there.
    @Test func actualSizeWaitsForTheFullPicture() async {
        await w.openScreen()
        #expect(await w.shows(0))
        #expect(!w.model.pane.imageIsFull)
        w.model.actualSize = true
        #expect(!w.model.pane.imageIsFull)
        #expect(await waitUntil { w.model.pane.imageIsFull })
    }

    @Test func aLongDragKeepsOneTimelineRequestOut() async {
        await w.openScreen()
        let held = HeldRead()
        w.source.heldTimelines = [1: held]
        for n in 1...25 {
            w.model.move(to: B - Int64(n) * LookbackWorld.day, scrubbing: true)
            await w.settle()
        }
        #expect(w.source.timelineAsks.count == 2)
        await held.release()
        await w.settle()
        #expect(w.source.timelineAsks.count == 3)
        #expect(w.source.timelineAsks.last?.from == B - 25 * LookbackWorld.day - 10 * 3_600_000)
    }

    /// Recording stopped `ago` seconds before the present.
    @Test(arguments: [1, 5, 15, 30, 45, 59, 90]) func aStepBackFromThePresentGoesToTheNewestPicture(ago: Int64) async {
        w.runs = [range(-600_000, 0)]
        w.displays = ["1": w.runs]
        w.nowMs = B + ago * 1_000
        await w.openScreen(-300_000)
        w.model.move(to: w.nowMs, scrubbing: false)
        await w.settle()
        w.nowMs += 1_000
        w.model.step(by: -1)
        #expect(await w.shows(-2_000))
        w.model.step(by: -1)
        #expect(await w.shows(-4_000))
    }

    @Test(arguments: [1, -1]) func aStepWhoseRequestFailsStays(count: Int) async {
        await w.openScreen(-300_000)
        let frames = w.source.frames
        w.source.frames = { _ in throw IPCError.daemonError("made up", code: .invalidRequest) }
        w.model.move(to: B + 300_000, scrubbing: false)
        await w.settle()
        // The step's first request fails, and any after it would work.
        var failed = false
        w.source.frames = { ask in
            defer { failed = true }
            if !failed { throw IPCError.daemonError("made up", code: .invalidRequest) }
            return try frames(ask)
        }
        w.model.step(by: count)
        await w.settle()
        #expect(failed)
        #expect(w.at == 300_000)
    }

    @Test(arguments: [1, -1]) func aRefreshInTheMiddleOfAStepSkipsNothing(count: Int) async {
        await w.openScreen(-300_000)
        let held = HeldRead()
        w.source.heldFrames = [w.source.frameAsks.count: held]
        w.model.move(to: B + 300_000, scrubbing: false)
        await w.settle()
        w.model.step(by: count)
        await w.settle()
        // It finds no picture, and its range takes the place of the step's.
        let refresh = Task { await w.model.refreshLive() }
        await w.settle()
        await held.release()
        await refresh.value
        #expect(await waitUntil { w.at == 300_000 + Int64(count) * 2_000 })
    }

    @Test func aStepPassesAPictureThatStoodForLong() async {
        w.source.frames = { ask in
            let frames = [(Int64(0), Int64(1_800_000)), (1_800_000, 1_802_000)].map { from, to in
                ScreenFrame(path: "/s/\(from)", mediaOffsetMs: 0, shownFromMs: B + from, shownToMs: B + to,
                            capturedAtMs: B + from, screenshotId: from, appName: nil, windowTitle: nil)
            }
            return FramePage(
                frames: frames.filter { $0.shownFromMs < ask.to && ask.from < $0.shownToMs }, completeToMs: ask.to, more: false)
        }
        w.runs = [range(0, 1_802_000)]
        w.displays = ["1": w.runs]
        await w.openScreen()
        w.model.step(by: 1)
        #expect(await waitUntil { w.at == 1_800_000 })
        w.model.step(by: -1)
        #expect(await waitUntil { w.at == 0 })
    }

    @Test func aStepPassesALongTimeWithNoPicture() async {
        w.runs = [range(-600_000, 2_000_000)]
        w.displays = ["1": w.runs]
        w.unsaved = [range(6_000, 1_500_000)]
        await w.openScreen(4_000)
        w.model.step(by: 1)
        #expect(await waitUntil { w.at == 1_500_000 })
        w.model.step(by: -1)
        #expect(await waitUntil { w.at == 4_000 })
    }

    /// The day was over when it was loaded, and recording went on days later.
    @Test func aStepPassesABreakThatWasOpenWhenItWasLoaded() async {
        let later = 3 * LookbackWorld.day
        w.nowMs = B + LookbackWorld.day
        w.runs = [range(-600_000, 5_000)]
        w.displays = ["1": w.runs]
        await w.openScreen(4_000)
        w.nowMs = B + later + 60_000
        w.runs = [range(-600_000, 5_000), range(later, later + 60_000)]
        w.displays = ["1": w.runs]
        w.model.step(by: 1)
        #expect(await waitUntil { w.at == later })
    }

    @Test func aStepOfManyGoesAsFarAsItCan() async {
        await w.openScreen(594_000)
        w.model.step(by: 5)
        #expect(await waitUntil { w.at == 598_000 })
    }

    @Test func aMoveRightAfterAStepWins() async {
        w.unsaved = [range(6_000, 600_000)]
        await w.openScreen(4_000)
        w.model.step(by: 1)
        w.model.move(to: B + 5_000, scrubbing: false)
        await w.settle()
        #expect(w.at == 5_000)
        // The move itself asks up to 65 s.
        #expect(!w.source.frameAsks.contains { $0.to > B + 65_000 })
    }

    @Test func scrubbingAsksWithAStep() async {
        await w.openScreen()
        w.model.stripSpanMs = 600_000
        w.model.move(to: B + 200_000, scrubbing: true)
        await w.settle()
        #expect(w.source.frameAsks.last == .init(display: "1", from: B - 100_000, to: B + 500_000, step: 1_000))
        #expect(await w.shows(200_000))
        w.model.move(to: B + 200_000, scrubbing: false)
        await w.settle()
        #expect(w.source.frameAsks.last == .init(display: "1", from: B + 170_000, to: B + 260_000, step: 0))
    }

    @Test func stepGoesToTheNextAndPreviousPicture() async {
        // The far side of the break is hours away, in another block.
        let far: Int64 = 20 * 3_600_000
        w.nowMs = B + 2 * LookbackWorld.day
        w.runs = [range(-600_000, 5_000), range(far, far + 60_000)]
        w.displays = ["1": w.runs]
        await w.openScreen(1_000 + 1_000)
        w.model.step(by: -1)
        #expect(w.at == 0)
        w.model.step(by: 1)
        w.model.step(by: 1)
        #expect(w.at == 4_000)
        w.model.step(by: 1)
        #expect(await waitUntil { w.at == far })
        #expect(await w.shows(far))
        w.model.step(by: -1)
        #expect(await waitUntil { w.at == 4_000 })
        #expect(w.model.phase == .paused)
    }

    @Test func aMoveEndsAStepThatIsStillLooking() async {
        w.unsaved = [range(6_000, 600_000)]
        await w.openScreen(4_000)
        let frames = w.source.frameAsks.count
        let held = HeldRead()
        w.source.heldFrames = [frames: held]
        w.model.step(by: 1)
        #expect(await waitUntil { w.source.frameAsks.count == frames + 1 })
        w.model.move(to: B, scrubbing: false)
        await held.release()
        await w.settle()
        #expect(w.at == 0)
        // The step had asked for the minute from 64 s. The next one is not asked for.
        #expect(w.source.frameAsks[frames].from == B + 64_000)
        #expect(!w.source.frameAsks.contains { $0.from == B + 124_000 })
    }

    @Test func aStepPastTheLastPictureStays() async {
        await w.openScreen(598_000)
        w.model.step(by: 1)
        await w.settle()
        #expect(w.at == 598_000)
    }
}

@Suite("Look-back model: errors and the end", .watchdog)
@MainActor
struct LookbackModelErrorTests {
    let w = LookbackWorld()

    @Test func aDaemonErrorOnOpenIsFailed() async {
        w.source.timeline = { _ in throw IPCError.daemonError("made up /private/path", code: .invalidRequest) }
        await w.openScreen()
        #expect(w.model.phase == .failed("Couldn't load this recording"))
    }

    @Test func aConnectionLossOpensAgainAfterTheReconnect() async {
        w.sounds = [range(-600_000, 600_000)]
        await w.openAudio()
        w.hear(B + 5_000)
        await w.advance(0)
        await w.model.connectionChanged(false)
        #expect(w.players.last?.stopped == true)
        w.uptime += .seconds(30)
        await w.model.connectionChanged(true)
        await w.settle()
        #expect(w.source.timelineAsks.map(\.opening) == [true, true])
        #expect(w.at == 5_000)
        #expect(w.model.phase == .paused)
        #expect(w.model.displayId == "1")
        #expect(await w.shows(4_000))
        w.model.play()
        #expect(w.model.phase == .playing)
    }

    @Test func aRemovedResultStaysRemovedAfterAReconnect() async {
        await w.model.open(.screen(rowId: 5, displayId: "1", ms: B + 1_000))
        #expect(w.model.pane.picture == .removed)
        await w.model.connectionChanged(false)
        await w.model.connectionChanged(true)
        await w.settle()
        #expect(w.model.pane.picture == .removed)
        #expect(w.decoded.isEmpty)
    }

    @Test(arguments: [true, false]) func aSecondLossKeepsTheDisplayAndTheRemovedResult(isLoss: Bool) async {
        w.displays["9"] = w.displays["1"]
        await w.model.open(.screen(rowId: 5, displayId: "9", ms: B + 1_000))
        await w.model.connectionChanged(false)
        let timeline = w.source.timeline
        w.source.timeline = { _ in throw isLoss ? IPCError.connectionClosed : IPCError.daemonError("made up", code: .invalidRequest) }
        await w.model.connectionChanged(true)
        await w.model.connectionChanged(false)
        w.source.timeline = timeline
        await w.model.connectionChanged(true)
        await w.settle()
        #expect(w.model.displayId == "9")
        #expect(w.model.pane.picture == .removed)
        #expect(w.at == 1_000)
    }

    @Test(arguments: [true, false]) func aMoveWithNoConnectionOutlivesAFailedReopen(isLoss: Bool) async {
        await w.openScreen(10_000)
        await w.model.connectionChanged(false)
        w.model.move(to: B + 50_000, scrubbing: false)
        let timeline = w.source.timeline
        w.source.timeline = { _ in throw isLoss ? IPCError.connectionClosed : IPCError.daemonError("made up", code: .invalidRequest) }
        await w.model.connectionChanged(true)
        if isLoss { await w.model.connectionChanged(false) }
        w.source.timeline = timeline
        await w.model.tryAgain()
        #expect(w.at == 50_000)
    }

    @Test func tryAgainOpensWhatFailed() async {
        let timeline = w.source.timeline
        w.source.timeline = { _ in throw IPCError.daemonError("made up", code: .invalidRequest) }
        await w.openScreen(4_000)
        w.source.timeline = timeline
        await w.model.tryAgain()
        #expect(await w.shows(4_000))
    }

    @Test func recordingThatStartsLaterIsNoticed() async {
        let runs = w.runs, displays = w.displays
        w.runs = []
        w.displays = [:]
        await w.openScreen()
        #expect(w.model.phase == .nothingRecorded)
        w.runs = runs
        w.displays = displays
        await w.model.refreshLive()
        #expect(await w.shows(0))
    }

    @Test func aWaitingFrameRequestIsNotSentAfterClose() async {
        await w.openScreen()
        let asks = w.source.frameAsks.count
        let held = HeldRead()
        w.source.heldFrames = [asks: held]
        w.model.move(to: B + 200_000, scrubbing: true)
        await w.settle()
        w.model.move(to: B + 400_000, scrubbing: true)
        await w.settle()
        w.model.close()
        await held.release()
        await w.settle()
        #expect(w.source.frameAsks.count == asks + 1)
    }

    @Test func aLossDuringTheOpeningOpensTheTargetAgain() async {
        let timeline = w.source.timeline
        w.source.timeline = { _ in throw IPCError.connectionClosed }
        await w.openAudio()
        #expect(w.model.phase == .opening)
        await w.model.connectionChanged(false)
        w.source.timeline = timeline
        await w.model.connectionChanged(true)
        await w.settle()
        #expect(w.model.phase == .playing)
    }

    @Test func aNewTargetWinsOverAReconnect() async {
        await w.openScreen()
        await w.model.connectionChanged(false)
        let held = HeldRead()
        w.source.heldTimelines = [1: held]
        let back = Task { await w.model.connectionChanged(true) }
        #expect(await waitUntil { w.source.timelineAsks.count == 2 })
        await w.openScreen(100_000)
        await held.release()
        await back.value
        await w.settle()
        #expect(w.at == 100_000)
        await w.model.connectionChanged(true)
        #expect(w.at == 100_000)
    }

    @Test func aReconnectAfterCloseDoesNothing() async {
        await w.openScreen()
        await w.model.connectionChanged(false)
        w.model.close()
        let asks = w.source.timelineAsks.count
        await w.model.connectionChanged(true)
        await w.settle()
        #expect(w.source.timelineAsks.count == asks)
        #expect(w.model.phase == .opening)
    }

    @Test func aHeldPrepareDelaysOnlyOneFrameRequest() async {
        await w.openScreen()
        let before = w.source.frameAsks.count
        // The daemon answers in turn, so the frames wait for the prepare.
        let held = HeldRead()
        w.source.heldPlaybacks = [w.source.playbackAsks.count: held]
        w.source.heldFrames = [before: held]
        w.model.stripSpanMs = 60_000
        w.model.move(to: B + 200_000, scrubbing: false)
        await w.settle()
        #expect(w.source.playbackAsks.last == B + 200_000)
        for n in 1...30 {
            w.model.move(to: B + Int64(n) * 10_000, scrubbing: true)
            await w.settle()
        }
        await held.release()
        await w.settle()
        let asks = w.source.frameAsks.dropFirst(before)
        #expect(asks.count <= 2)
        #expect(asks.last?.from == B + 270_000)
        #expect(await w.shows(300_000))
    }

    /// The daemon leaves the player out of captures on each of these.
    @Test func aRefreshAsksInEveryState() async {
        func asks(_ state: Comment) async {
            let before = w.source.timelineAsks.count
            let refresh = Task { await w.model.refreshLive() }
            await w.settle()
            #expect(w.source.timelineAsks.count > before, state)
            _ = refresh
        }
        await asks("before anything is open")
        let held = HeldRead()
        w.source.heldFrames = [0: held]
        let open = Task { await w.model.open(.screen(rowId: 0, displayId: "1", ms: B)) }
        await w.settle()
        #expect(w.model.phase == .opening)
        await asks("while opening")
        await held.release()
        await open.value
        #expect(w.model.phase == .paused)
        await asks("while paused")
        w.model.play()
        await asks("while playing")
        await w.model.connectionChanged(false)
        await asks("while waiting for the daemon")
        w.source.frames = { _ in throw IPCError.daemonError("made up", code: .invalidRequest) }
        await w.model.open(.screen(rowId: 0, displayId: "1", ms: B))
        #expect(w.model.phase == .failed("Couldn't load this recording"))
        await asks("after a failed open")
    }

    @Test func tryAgainAfterAFailedOpenAsksToBeLeftOut() async {
        let frames = w.source.frames
        w.source.frames = { _ in throw IPCError.daemonError("made up", code: .invalidRequest) }
        await w.openScreen()
        w.source.frames = frames
        await w.model.tryAgain()
        #expect(await w.shows(0))
        #expect(w.source.timelineAsks.map(\.opening) == [true, true])
    }

    @Test func anEmptyStoreSaysNothingRecorded() async {
        w.runs = []
        w.displays = [:]
        await w.openAudio()
        #expect(w.model.phase == .nothingRecorded)
    }

    @Test func anOpenThatHasNotBegunIsDroppedByAClose() async {
        w.sounds = w.runs
        w.model.openSoon(.audio(ms: B))
        w.model.close()
        await w.settle()
        #expect(w.source.timelineAsks.isEmpty)
        #expect(w.model.phase == .opening)
        #expect(w.players.isEmpty)
        w.model.openSoon(.audio(ms: B))
        await w.settle()
        #expect(w.model.phase == .playing)
    }

    @Test func closeStopsSoundAndDropsLateReplies() async {
        w.sounds = [range(-600_000, 600_000)]
        await w.openAudio()
        let held = HeldRead()
        w.source.heldFrames = [w.source.frameAsks.count: held]
        w.model.move(to: B + 300_000, scrubbing: true)
        await w.settle()
        w.model.close()
        #expect(w.players.last?.stopped == true)
        await held.release()
        await w.settle()
        #expect(w.model.phase == .opening)
        #expect(w.model.pane.picture == .loading)
        #expect(w.model.pane.image == nil)
    }

    @Test func aGrownRunGetsItsNewPicturesWhilePaused() async {
        w.runs = [range(-60_000, 10_000)]
        w.displays = ["1": w.runs]
        w.nowMs = B + 10_000
        await w.openScreen(8_000)
        w.runs = [range(-60_000, 40_000)]
        w.displays = ["1": w.runs]
        w.nowMs = B + 40_000
        await w.model.refreshLive()
        w.model.move(to: B + 30_000, scrubbing: false)
        #expect(await w.shows(30_000))
    }
}

@Suite("Look-back model: typed times", .watchdog)
@MainActor
struct LookbackTypedTimeTests {
    let w = LookbackWorld()

    /// Recorded time with a break from 100 s to 400 s.
    func openWithABreak() async {
        w.runs = [ClockRange(fromMs: B - 600_000, toMs: B + 100_000), ClockRange(fromMs: B + 400_000, toMs: B + 600_000)]
        w.displays = ["1": w.runs]
        await w.openScreen()
    }

    func go(_ ms: Int64) async {
        w.model.goTo(B + ms)
        await w.settle()
    }

    func notice(_ typed: Int64, _ opened: Int64) -> String {
        LookbackCopy.timeNotice(typedMs: B + typed, openedMs: B + opened)
    }

    @Test func aTimeInsideARunIsKept() async {
        await w.openScreen()
        await go(123_000)
        #expect(w.at == 123_000)
        #expect(w.model.timeNotice == nil)
    }

    @Test func aTimeInsideARunKeepsTheDisplay() async {
        w.displays = ["1": [ClockRange(fromMs: B - 600_000, toMs: B + 100_000)], "2": w.runs]
        await w.openScreen()
        #expect(w.model.displayId == "1")
        await go(300_000)
        #expect(w.at == 300_000)
        #expect(w.model.displayId == "1")
        #expect(w.model.timeNotice == nil)
    }

    @Test func aTimeInABreakGoesToTheNearerEdge() async {
        await openWithABreak()
        await go(380_000)
        #expect(w.at == 400_000)
        #expect(w.model.timeNotice == notice(380_000, 400_000))
        await go(150_000)
        #expect(w.at == 99_999)
        #expect(w.model.timeNotice == notice(150_000, 99_999))
    }

    /// The player's own requests go on around the old time while the typed day loads.
    @Test func aFarDayTypedWhilePlayingKeepsItsNotice() async {
        let day = LookbackWorld.day
        w.runs = [range(-9 * day, -9 * day + 100_000), range(-9 * day + 400_000, -9 * day + 500_000), range(-600_000, 600_000)]
        await w.openAudio()
        for n in Int64(1)...4 { w.model.move(to: B - n * day, scrubbing: false); await w.settle() }
        w.model.move(to: B, scrubbing: false)
        w.model.play()
        await w.settle()
        #expect(w.model.phase == .playing)
        let held = HeldRead()
        w.source.heldTimelines = [w.source.timelineAsks.count: held]
        w.model.goTo(B - 9 * day + 380_000)
        await w.settle()
        await w.advance(0)
        await w.advance(100)
        await held.release()
        #expect(await waitUntil { w.model.timeNotice != nil })
        #expect(w.at == -9 * day + 400_000)
    }

    @Test func aTieGoesToTheEarlierEdge() async {
        await openWithABreak()
        await go(250_000)
        #expect(w.at == 99_999)
    }

    @Test func aFutureTimeGoesToTheNewestMoment() async {
        await w.openScreen()
        let future = 2 * LookbackWorld.day
        await go(future)
        #expect(w.at == 599_999)
        #expect(w.model.timeNotice == notice(future, 599_999))
    }

    /// The day's timeline can be 30 s old.
    @Test func aTimeAfterTheLastReplyIsAskedForFirst() async {
        w.nowMs = B + 10_000
        w.runs = [ClockRange(fromMs: B - 600_000, toMs: B + 10_000)]
        w.displays = ["1": w.runs]
        await w.openScreen()
        w.nowMs = B + 40_000
        w.runs = [ClockRange(fromMs: B - 600_000, toMs: B + 40_000)]
        w.displays = ["1": w.runs]
        await go(30_000)
        #expect(w.at == 30_000)
        #expect(w.model.timeNotice == nil)
    }

    @Test func aTimeOnAnotherDayIsLoadedFirst() async {
        await w.openScreen()
        let typed = -3 * LookbackWorld.day
        await go(typed)
        #expect(w.at == -600_000)
        #expect(w.model.timeNotice == notice(typed, -600_000))
    }

    @Test func theNoticeGoesAwayOnTheNextMove() async {
        await openWithABreak()
        await go(380_000)
        w.model.move(to: B + 10_000, scrubbing: false)
        #expect(w.model.timeNotice == nil)
        await go(380_000)
        #expect(w.model.timeNotice != nil)
        w.model.play()
        #expect(w.model.timeNotice == nil)
        await go(380_000)
        #expect(w.model.timeNotice != nil)
        await w.openScreen()
        #expect(w.model.timeNotice == nil)
    }

    @Test func aMoveWhileATypedTimeLoadsWins() async {
        await w.openScreen()
        let held = HeldRead()
        w.source.heldTimelines = [w.source.timelineAsks.count: held]
        await go(-3 * LookbackWorld.day)
        w.model.move(to: B + 5_000, scrubbing: false)
        await held.release()
        await w.settle()
        #expect(w.at == 5_000)
        #expect(w.model.timeNotice == nil)
    }

    @Test func aTimeTypedWhileThePlayerOpensIsKept() async {
        let held = HeldRead()
        w.source.heldTimelines = [0: held]
        let opening = Task { await w.openScreen() }
        await w.settle()
        #expect(w.model.phase == .opening)
        w.model.goTo(B + 123_000)
        await held.release()
        await opening.value
        #expect(await waitUntil { w.at == 123_000 })
    }

    @Test func aTimeTypedWithNoConnectionIsKept() async {
        await w.openScreen()
        await w.model.connectionChanged(false)
        w.model.goTo(B + 123_000)
        await w.settle()
        #expect(w.at == 0)
        await w.model.connectionChanged(true)
        #expect(await waitUntil { w.at == 123_000 })
    }

    @Test(arguments: [true, false]) func aTypedTimeIsKeptWhenTheConnectionDrops(errorComesFirst: Bool) async {
        await w.openScreen()
        let timeline = w.source.timeline
        let held = HeldRead()
        w.source.heldTimelines = [w.source.timelineAsks.count: held]
        w.source.timeline = { _ in throw IPCError.connectionClosed }
        await go(-3 * LookbackWorld.day)
        if errorComesFirst {
            await held.release()
            await w.settle()
            #expect(w.model.timeNotice == nil)
            await w.model.connectionChanged(false)
        } else {
            await w.model.connectionChanged(false)
            await held.release()
            await w.settle()
        }
        w.source.timeline = timeline
        await w.model.connectionChanged(true)
        #expect(await waitUntil { w.at == -600_000 })
    }

    @Test(arguments: [true, false]) func playOrAStepDropsATypedTimeThatLoads(plays: Bool) async {
        await w.openScreen()
        let held = HeldRead()
        w.source.heldTimelines = [w.source.timelineAsks.count: held]
        await go(-3 * LookbackWorld.day)
        if plays { w.model.play() } else { w.model.step(by: 1) }
        await held.release()
        await w.settle()
        let at = w.at
        await w.model.connectionChanged(false)
        await w.model.connectionChanged(true)
        await w.settle()
        #expect(w.at == at)
        #expect(at >= 0)
    }

    @Test(arguments: [true, false]) func aTimeTypedInAnEmptyStoreIsDropped(whileOpening: Bool) async {
        let runs = w.runs, displays = w.displays
        w.runs = []
        w.displays = [:]
        let held = HeldRead()
        if whileOpening { w.source.heldTimelines = [0: held] }
        let opening = Task { await w.openScreen() }
        await w.settle()
        w.model.goTo(B + 123_000)
        await held.release()
        await opening.value
        #expect(w.model.phase == .nothingRecorded)
        w.runs = runs
        w.displays = displays
        await w.model.refreshLive()
        await w.settle()
        #expect(w.at == 0)
    }

    @Test func aNewerTargetOrMoveDropsAKeptTime() async {
        await w.openScreen()
        await w.model.connectionChanged(false)
        w.model.goTo(B + 123_000)
        w.model.move(to: B + 5_000, scrubbing: false)
        await w.model.connectionChanged(true)
        await w.settle()
        #expect(w.at == 5_000)
        await w.model.connectionChanged(false)
        w.model.goTo(B + 123_000)
        await w.openScreen(7_000)
        await w.settle()
        #expect(w.at == 7_000)
    }

    /// VoiceOver must hear the second one too.
    @Test func theSameNoticeTwiceCountsTwice() async {
        await openWithABreak()
        await go(380_000)
        let notice = w.model.timeNotice, count = w.model.timeNoticeCount
        await go(380_000)
        #expect(w.model.timeNotice == notice)
        #expect(w.model.timeNoticeCount == count + 1)
    }

    @Test func aTypedTimeThatFailsToLoadSaysSo() async {
        await w.openScreen()
        w.source.timeline = { _ in throw IPCError.daemonError("made up", code: .invalidRequest) }
        await go(-3 * LookbackWorld.day)
        #expect(w.at == 0)
        #expect(w.model.timeNotice == LookbackCopy.couldNotOpen)
    }
}

@Suite("Look-back model: Look Back", .watchdog)
@MainActor
struct LookBackTests {
    let w = LookbackWorld()

    init() { w.nowMs = B + 601_000 }

    func lookBack(pointer: String?) async {
        await w.model.open(.latest(pointer: pointer))
        await w.settle()
    }

    @Test func lookBackOpensPausedOnTheNewestPicture() async {
        w.newestPictures = ["1": B + 598_000]
        await lookBack(pointer: "1")
        #expect(w.model.phase == .paused)
        #expect(w.at == 598_000)
        #expect(w.model.displayId == "1")
        #expect(await w.shows(598_000))
        #expect(w.players.allSatisfy { $0.plays == 0 })
    }

    @Test func lookBackSkipsADisplayWithNoPictures() async {
        w.displays["2"] = w.runs
        w.displays["9"] = w.runs
        w.newestPictures = ["1": B + 100_000, "2": B + 200_000]
        await lookBack(pointer: "9")
        #expect(w.model.displayId == "1")
        #expect(w.at == 100_000)
        w.mainDisplay = "9"
        await lookBack(pointer: "9")
        #expect(w.model.displayId == "2")
        #expect(w.at == 200_000)
    }

    @Test func lookBackWithNoDataSaysSo() async {
        w.runs = []
        w.displays = [:]
        await lookBack(pointer: "1")
        #expect(w.model.phase == .nothingRecorded)
    }

    @Test func lookBackWithSoundAloneOpensAtItsEnd() async {
        w.displays = [:]
        await lookBack(pointer: "1")
        #expect(w.model.phase == .paused)
        #expect(w.at == 599_999)
        #expect(w.isNotRecorded)
    }

    @Test func lookBackAfterFiveOldDaysFindsTheNewestPicture() async {
        w.displays["2"] = w.runs
        w.newestPictures = ["1": B + 100_000, "2": B + 200_000]
        await lookBack(pointer: "2")
        for n in Int64(1)...5 { w.model.move(to: B - n * LookbackWorld.day, scrubbing: false); await w.settle() }
        await lookBack(pointer: "2")
        #expect(w.model.displayId == "2")
        #expect(w.at == 200_000)
    }

    @Test func aFailedLookBackAsksToBeLeftOutAgain() async {
        w.newestPictures = ["1": B + 100_000]
        await lookBack(pointer: "1")
        let timeline = w.source.timeline
        w.source.timeline = { _ in throw IPCError.daemonError("made up", code: .invalidRequest) }
        await lookBack(pointer: "1")
        #expect(w.model.phase == .failed(LookbackCopy.couldNotOpen))
        w.source.timeline = timeline
        let before = w.source.timelineAsks.count
        await w.model.tryAgain()
        #expect(await w.shows(100_000))
        #expect(w.source.timelineAsks[before].opening)
    }

    @Test func lookBackDropsTheOldResultsTranscript() async {
        let own = PlaybackSegment(id: 9, startMs: B, endMs: B + 200_000, source: "mic")
        await w.model.open(.audio(ms: B, segment: own))
        await w.settle()
        #expect(w.model.transcripts.contains(own))
        w.newestPictures = ["1": B + 100_000]
        await lookBack(pointer: "1")
        #expect(w.at == 100_000)
        #expect(!w.model.transcripts.contains(own))
    }

    /// The window is open, and the held timeline is 30 s old.
    @Test func lookBackAgainFindsTheNewestPicture() async {
        w.newestPictures = ["1": B + 100_000]
        await lookBack(pointer: "1")
        #expect(w.at == 100_000)
        w.newestPictures = ["1": B + 130_000]
        await lookBack(pointer: "1")
        #expect(w.at == 130_000)
        #expect(w.source.timelineAsks.filter(\.opening).count == 1)
    }

    @Test func aFailedLookBackCanBeTriedAgain() async {
        w.newestPictures = ["1": B + 100_000]
        let timeline = w.source.timeline
        w.source.timeline = { _ in throw IPCError.daemonError("made up", code: .invalidRequest) }
        await lookBack(pointer: "1")
        #expect(w.model.phase == .failed(LookbackCopy.couldNotOpen))
        w.source.timeline = timeline
        await w.model.tryAgain()
        #expect(w.at == 100_000)
    }

    @Test func aNewerTargetReplacesALookBackThatIsStillLoading() async {
        w.newestPictures = ["1": B + 100_000]
        let held = HeldRead()
        w.source.heldTimelines = [0: held]
        let opening = Task { await lookBack(pointer: "1") }
        await w.settle()
        let newer = Task { await w.openScreen(4_000) }
        await w.settle()
        await held.release()
        await opening.value
        await newer.value
        #expect(w.at == 4_000)
    }
}

@Suite("Look-back model: displays side by side", .watchdog)
@MainActor
struct LookbackPanesTests {
    let w = LookbackWorld()

    init() { w.displays["2"] = w.runs }

    var ids: [String?] { w.model.panes.map(\.displayId) }

    func frame(_ display: String) -> ScreenFrame? {
        guard let pane = w.model.panes.first(where: { $0.displayId == display }), case .shown(let frame) = pane.picture
        else { return nil }
        return frame
    }

    func openBoth(_ ms: Int64 = 0) async {
        await w.openScreen(ms)
        w.model.setSideBySide(true)
        await w.settle()
    }

    @Test func sideBySideShowsEveryDisplayRecordedNearby() async {
        let hour: Int64 = 3_600_000
        w.runs = [range(-20 * hour, 600_000)]
        w.displays = [
            "1": [range(-11 * hour, -10 * hour), range(-600_000, 600_000)], "2": [range(-11 * hour, -10 * hour)],
            "3": [range(-20 * hour, -13 * hour)], "10": [range(-11 * hour, -10 * hour), range(-600_000, 600_000)],
        ]
        w.connected = ConnectedDisplays([.init(id: "10", name: "Left", minX: 0), .init(id: "1", name: "Right", minX: 9)])
        await w.openScreen()
        #expect(ids == ["1"])
        #expect(w.model.nearbyDisplays == ["10", "1", "2"])
        w.model.setSideBySide(true)
        await w.settle()
        #expect(ids == ["10", "1", "2"])
        #expect(w.model.displayId == "1")
        #expect(w.model.displayNames == ["10": "Left", "1": "Right", "2": "Display 1", "3": "Display 2"])
    }

    @Test func atMostFourDisplaysShowTheOneInViewAmongThem() async {
        for id in 1...6 { w.displays["\(id)"] = w.runs }
        await w.openScreen(display: "6")
        w.model.setSideBySide(true)
        #expect(ids == ["1", "2", "3", "6"])
        #expect(w.model.displayId == "6")
    }

    @Test func oneStoredDisplayAsksForNoOtherDay() async {
        w.displays["2"] = nil
        await w.openScreen()
        #expect(w.source.timelineAsks.count == 1)
        #expect(w.model.nearbyDisplays == ["1"])
    }

    @Test func bothPicturesBelongToOneClockTime() async {
        await openBoth()
        w.model.play()
        await w.settle()
        await w.advance(0)
        for _ in 0..<5 {
            await w.advance(2_100)
            #expect(await waitUntil { ["1", "2"].allSatisfy { frame($0).map { $0.shownFromMs <= w.model.positionMs && w.model.positionMs < $0.shownToMs } == true } })
            #expect(frame("1")?.path != frame("2")?.path)
        }
    }

    @Test func aBreakOnOneDisplayLeavesTheOtherPlaying() async {
        w.displays["1"] = [range(-600_000, 5_000)]
        await openBoth()
        w.model.play()
        await w.settle()
        await w.advance(0)
        await w.advance(6_000)
        #expect(w.model.phase == .playing)
        #expect(w.isNotRecorded)
        #expect(await waitUntil { frame("2")?.shownFromMs == B + 6_000 })
    }

    /// Display 1 has nothing to show there, while the picture of display 2 loads.
    @Test func aPaneWithoutAPictureLeavesTheOtherLoading() async {
        w.displays["1"] = [range(-600_000, 5_000)]
        await openBoth()
        let path = LookbackWorld.path(B + 10_000, display: "2")
        w.heldPaths = [path]
        w.model.move(to: B + 10_000, scrubbing: false)
        await w.settle()
        #expect(w.isNotRecorded)
        w.finishDecode(path)
        #expect(await waitUntil { frame("2")?.path == path })
    }

    @Test func turningItOffKeepsTheDisplayInView() async {
        await openBoth()
        w.model.choose("2")
        w.model.setSideBySide(false)
        #expect(ids == ["2"])
        #expect(w.model.displayId == "2")
        #expect(w.memory.lastDisplayId == "2")
        w.model.move(to: B + 100_000, scrubbing: false)
        #expect(await waitUntil { frame("2")?.shownFromMs == B + 100_000 })
    }

    @Test func drawingBothDisplaysDoesNotChangeTheLastViewed() async {
        await w.openScreen()
        #expect(await w.shows(0))
        w.model.setSideBySide(true)
        #expect(await waitUntil { frame("2") != nil })
        #expect(w.memory.lastDisplayId == "1")
        w.model.choose("2")
        #expect(w.memory.lastDisplayId == "2")
    }

    @Test func aStepFollowsTheChosenDisplay() async {
        w.displays["2"] = [range(-600_000, 1_000), range(50_000, 600_000)]
        await openBoth()
        w.model.choose("2")
        w.model.step(by: 1)
        #expect(await waitUntil { w.at == 50_000 })
        #expect(await waitUntil { frame("1")?.shownFromMs == B + 50_000 })
    }

    /// The days around the new time are not loaded yet when it opens.
    @Test func aResultOnAnotherDayKeepsItsDisplay() async {
        let day = LookbackWorld.day
        w.runs = [range(-9 * day, -9 * day + 600_000), range(-600_000, 600_000)]
        w.displays = ["1": [w.runs[1]], "2": [w.runs[1]], "3": [w.runs[0]], "4": [w.runs[0]]]
        await openBoth()
        #expect(ids == ["1", "2"])
        await w.openScreen(-9 * day, display: "4")
        #expect(w.model.displayId == "4")
        #expect(await waitUntil { ids == ["3", "4"] })
        #expect(await waitUntil { frame("3") != nil && frame("4") != nil })
    }

    @Test func aRemovedResultIsMissingOnlyOnItsDisplay() async {
        await w.openScreen()
        w.model.setSideBySide(true)
        await w.settle()
        await w.model.open(.screen(rowId: 77, displayId: "2", ms: B + 1_000))
        await w.settle()
        #expect(w.model.pane.displayId == "2")
        #expect(w.model.pane.picture == .removed)
        #expect(await waitUntil { frame("1") != nil })
    }

    /// Display 3 has nothing nearby, so only the opened result gives it a pane.
    @Test func aRemovedResultKeepsItsPaneAfterAReconnect() async {
        w.displays["3"] = [range(-9 * LookbackWorld.day, -9 * LookbackWorld.day + 600_000)]
        await w.openScreen()
        w.model.setSideBySide(true)
        await w.settle()
        await w.model.open(.screen(rowId: 77, displayId: "3", ms: B + 1_000))
        await w.settle()
        #expect(ids == ["1", "2", "3"])
        w.model.choose("1")
        await w.model.connectionChanged(false)
        await w.model.connectionChanged(true)
        await w.settle()
        #expect(ids == ["1", "2", "3"])
        #expect(w.model.panes.first { $0.displayId == "3" }?.picture == .removed)
    }

    /// Display 3 starts after the last timeline reply. The player stands paused.
    @Test func aPaneAddedLaterLoadsItsPictureAtOnce() async {
        await openBoth()
        w.model.move(to: B + 599_000, scrubbing: false)
        await w.settle()
        w.nowMs = B + 3_700_000
        w.runs = [range(-600_000, 3_700_000)]
        w.displays = ["1": w.runs, "2": w.runs, "3": [range(3_600_000, 3_700_000)]]
        w.model.move(to: B + 3_650_000, scrubbing: false)
        await w.settle()
        #expect(ids == ["1", "2", "3"])
        #expect(await waitUntil { frame("3") != nil })
    }

    let hour: Int64 = 3_600_000

    /// Display 2 has nothing within 12 h of the place in between.
    func recordTwoOnlyLate() {
        w.runs = [range(-20 * hour, 600_000)]
        w.displays = ["1": w.runs, "2": [range(-1_000, 600_000)]]
    }

    /// A gets a new id, C, at a restart 50 minutes ago. B keeps its id.
    func recordANewIdAfterARestart() {
        w.runs = [range(-6 * hour, 600_000)]
        w.displays = ["A": [range(-6 * hour, -hour)], "B": w.runs, "C": [range(-50 * 60_000, 600_000)]]
    }

    @Test func aDisplayWithANewIdShowsOnce() async {
        recordANewIdAfterARestart()
        await w.openScreen(display: "B")
        w.model.setSideBySide(true)
        w.model.move(to: B + 1_000, scrubbing: false)
        await w.settle()
        // C takes A's place, ahead of B.
        #expect(ids == ["C", "B"])
        w.model.move(to: B - 3 * hour, scrubbing: false)
        await w.settle()
        #expect(ids == ["A", "B"])
    }

    /// The left monitor gets the new id R at the restart. P, on the right, keeps its id.
    @Test func eachMonitorKeepsItsSideAcrossARestart() async {
        w.runs = [range(-6 * hour, 600_000)]
        w.displays = ["Q": [range(-6 * hour, -hour)], "P": w.runs, "R": [range(-50 * 60_000, 600_000)]]
        w.connected = ConnectedDisplays([.init(id: "R", name: "Left", minX: 0), .init(id: "P", name: "Right", minX: 9)])
        await w.openScreen(display: "P")
        w.model.setSideBySide(true)
        w.model.move(to: B + 1_000, scrubbing: false)
        await w.settle()
        #expect(ids == ["R", "P"])
        w.model.move(to: B - 3 * hour, scrubbing: true)
        w.model.move(to: B - 3 * hour, scrubbing: false)
        await w.settle()
        #expect(ids == ["Q", "P"])
        w.model.move(to: B + 1_000, scrubbing: true)
        w.model.move(to: B + 1_000, scrubbing: false)
        await w.settle()
        #expect(ids == ["R", "P"])
    }

    @Test func oneDisplayFollowsItsNewIdAcrossARestart() async {
        w.runs = [range(-6 * hour, 600_000)]
        w.displays = ["A": [range(-6 * hour, -hour)], "C": [range(-50 * 60_000, 600_000)]]
        await w.openScreen(-3 * hour, display: "A")
        w.model.move(to: B + 1_000, scrubbing: false)
        await w.settle()
        #expect(w.model.displayId == "C")
        #expect(ids == ["C"])
        w.model.move(to: B - 3 * hour, scrubbing: false)
        await w.settle()
        #expect(w.model.displayId == "A")
        #expect(ids == ["A"])
    }

    /// A new pane would end a drag that began on the old one.
    @Test func oneDisplayFollowsItsNewIdOnlyWhenTheScrubEnds() async {
        w.runs = [range(-6 * hour, 600_000)]
        w.displays = ["A": [range(-6 * hour, -hour)], "C": [range(-50 * 60_000, 600_000)]]
        await w.openScreen(-3 * hour, display: "A")
        w.model.move(to: B + 1_000, scrubbing: true)
        await w.settle()
        #expect(ids == ["A"])
        w.model.move(to: B + 1_000, scrubbing: false)
        await w.settle()
        #expect(ids == ["C"])
    }

    /// The new id starts 5 s after the old one ends, inside one run.
    @Test func oneDisplayFollowsItsNewIdDuringPlay() async {
        w.runs = [range(-6 * hour, 600_000)]
        w.displays = ["A": [range(-6 * hour, -hour)], "C": [range(-hour + 5_000, 600_000)]]
        await w.openScreen(-hour - 2_000, display: "A")
        #expect(w.model.displayId == "A")
        w.model.play()
        for _ in 0..<6 { await w.advance(2_500) }
        #expect(await waitUntil { w.model.displayId == "C" })
    }

    /// A ends exactly where C starts, and A's id sorts first.
    @Test func theDisplayRecordedAtTheTimeWinsOverOneThatJustEnded() async {
        w.runs = [range(-6 * hour, 600_000)]
        w.displays = ["A": [range(-6 * hour, 0)], "C": [range(0, 600_000)]]
        await w.openScreen(1_000, display: "C")
        w.model.setSideBySide(true)
        w.model.move(to: B, scrubbing: false)
        await w.settle()
        #expect(ids == ["C"])
    }

    @Test func twoDisplaysWithNewIdsShowTwice() async {
        w.runs = [range(-6 * hour, 600_000)]
        let before = [range(-6 * hour, -hour)], after = [range(-50 * 60_000, 600_000)]
        w.displays = ["A1": before, "A2": before, "C1": after, "C2": after]
        await w.openScreen(display: "C1")
        w.model.setSideBySide(true)
        w.model.move(to: B + 1_000, scrubbing: false)
        await w.settle()
        #expect(ids == ["C1", "C2"])
        w.model.move(to: B - 3 * hour, scrubbing: false)
        await w.settle()
        #expect(ids == ["A1", "A2"])
    }

    @Test func bothDisplaysKeepTheirPanesThroughASleep() async {
        w.runs = [range(-6 * hour, -2 * hour), range(-hour, 600_000)]
        w.displays = ["1": w.runs, "2": w.runs]
        await openBoth()
        w.model.move(to: B - 90 * 60_000, scrubbing: false)
        await w.settle()
        #expect(ids == ["1", "2"])
        w.model.move(to: B - 3 * hour, scrubbing: false)
        await w.settle()
        #expect(ids == ["1", "2"])
    }

    @Test func anOpenedResultKeepsItsPaneOnADisplayThatSharesOne() async {
        recordANewIdAfterARestart()
        await w.openScreen(display: "A")
        w.model.setSideBySide(true)
        await w.settle()
        #expect(ids.contains("A"))
        #expect(w.model.displayId == "A")
    }

    @Test func aChosenDisplayThatSharesAPaneComesBackWhereItWasRecorded() async {
        recordANewIdAfterARestart()
        await w.openScreen(-3 * hour, display: "A")
        w.model.setSideBySide(true)
        w.model.choose("A")
        w.model.move(to: B + 1_000, scrubbing: false)
        await w.settle()
        #expect(ids == ["C", "B"])
        #expect(w.model.displayId == "C")
        w.model.move(to: B - 3 * hour, scrubbing: false)
        await w.settle()
        #expect(ids == ["A", "B"])
        #expect(w.model.displayId == "A")
    }

    @Test func theChosenDisplayComesBackIntoView() async {
        recordTwoOnlyLate()
        await openBoth()
        w.model.choose("2")
        w.model.move(to: B - 13 * hour, scrubbing: false)
        await w.settle()
        #expect(ids == ["1"])
        #expect(w.model.displayId == "1")
        w.model.move(to: B, scrubbing: false)
        await w.settle()
        #expect(ids == ["1", "2"])
        #expect(w.model.displayId == "2")
    }

    /// The steps cross the start of display 2's recording.
    @Test func stepsStayOnTheirDisplayWhenTheChosenOneComesBack() async {
        recordTwoOnlyLate()
        await openBoth()
        w.model.choose("2")
        w.model.move(to: B - 13 * hour, scrubbing: false)
        await w.settle()
        #expect(ids == ["1"])
        w.model.move(to: B - 6_000, scrubbing: false)
        await w.settle()
        let start = w.at
        for step in 1...5 {
            w.model.step(by: 1)
            #expect(await waitUntil { w.at == start + Int64(step) * 2_000 })
            await w.settle()
        }
        #expect(ids == ["1", "2"])
        #expect(w.model.displayId == "1")
    }

    /// Display 2 is within 12 h again, but has no picture there.
    @Test func theChosenDisplayStaysOutOfViewUntilItIsRecorded() async {
        recordTwoOnlyLate()
        await openBoth()
        w.model.choose("2")
        w.model.move(to: B - 13 * hour, scrubbing: false)
        await w.settle()
        #expect(ids == ["1"])
        w.model.move(to: B - 6 * hour, scrubbing: false)
        await w.settle()
        #expect(ids == ["1", "2"])
        #expect(w.model.displayId == "1")
        w.model.move(to: B, scrubbing: false)
        await w.settle()
        #expect(w.model.displayId == "2")
        w.model.move(to: B - 13 * hour, scrubbing: false)
        await w.settle()
        w.model.move(to: B - 6 * hour, scrubbing: false)
        await w.settle()
        let at = w.at
        w.model.step(by: 1)
        #expect(await waitUntil { w.at == at + 2_000 })
    }

    @Test func aBreakOnTheDisplayInViewKeepsItInView() async {
        w.displays["2"] = [range(-600_000, 1_000), range(9_000, 600_000)]
        await openBoth()
        w.model.choose("2")
        w.model.move(to: B + 5_000, scrubbing: false)
        await w.settle()
        #expect(w.isNotRecorded)
        #expect(w.model.displayId == "2")
        w.model.move(to: B + 10_000, scrubbing: false)
        await w.settle()
        #expect(w.model.displayId == "2")
    }

    @Test func aClickChoosesADisplayThatWasNotRecordedThere() async {
        w.displays["2"] = [range(-600_000, 1_000), range(9_000, 600_000)]
        await openBoth(4_000)
        #expect(w.model.displayId == "1")
        w.model.choose("2")
        #expect(w.model.displayId == "2")
        w.model.move(to: B + 6_000, scrubbing: false)
        await w.settle()
        #expect(w.model.displayId == "2")
        #expect(w.isNotRecorded)
    }

    @Test func aScrubKeepsThePanesUntilItEnds() async {
        recordTwoOnlyLate()
        await openBoth()
        w.model.move(to: B - 13 * hour, scrubbing: true)
        await w.settle()
        #expect(ids == ["1", "2"])
        w.model.move(to: B - 13 * hour, scrubbing: false)
        await w.settle()
        #expect(ids == ["1"])
    }

    @Test func choosingAPaneLeavesTheOthersInPlace() async {
        for id in 1...6 { w.displays["\(id)"] = w.runs }
        await w.openScreen(display: "6")
        w.model.setSideBySide(true)
        w.model.choose("1")
        w.model.move(to: B + 10_000, scrubbing: false)
        await w.settle()
        #expect(ids == ["1", "2", "3", "6"])
    }

    @Test func aReconnectKeepsTheDisplayChosenMeanwhile() async {
        await openBoth()
        await w.model.connectionChanged(false)
        w.model.choose("2")
        w.model.setSideBySide(false)
        await w.model.connectionChanged(true)
        await w.settle()
        #expect(ids == ["2"])
        #expect(await waitUntil { frame("2") != nil })
    }

    @Test func aReconnectKeepsARemovedResultOnItsDisplay() async {
        await openBoth()
        await w.model.open(.screen(rowId: 77, displayId: "1", ms: B + 1_000))
        await w.settle()
        w.model.choose("2")
        await w.model.connectionChanged(false)
        await w.model.connectionChanged(true)
        await w.settle()
        #expect(w.model.panes.first?.picture == .removed)
        #expect(await waitUntil { frame("2") != nil })
    }

    /// Display 3 has nothing else to show, so only the result brings its pane.
    @Test func aRemovedResultKeepsItsPaneUntilTheNextMove() async {
        await openBoth()
        w.displays["3"] = [range(-40 * hour, -39 * hour)]
        await w.model.refreshLive()
        await w.model.open(.screen(rowId: 77, displayId: "3", ms: B + 1_000))
        await w.settle()
        #expect(ids == ["1", "2", "3"])
        #expect(w.model.displayId == "3")
        #expect(w.model.pane.picture == .removed)
        w.model.move(to: B + 10_000, scrubbing: false)
        await w.settle()
        #expect(ids == ["1", "2"])
    }

    @Test func oneRecordedDisplayIsTheLastViewedThoughSideBySideIsOn() async {
        recordTwoOnlyLate()
        await openBoth()
        w.model.choose("2")
        #expect(w.memory.lastDisplayId == "2")
        w.model.move(to: B - 13 * hour, scrubbing: false)
        #expect(await waitUntil { w.memory.lastDisplayId == "1" })
    }

    /// Yesterday's reply is older than display 3.
    @Test func aNewDisplayHasItsNameOnTheDayBefore() async {
        w.runs = [range(-20 * hour, 600_000)]
        w.displays = ["1": w.runs, "2": w.runs]
        await w.openScreen(-11 * hour)
        w.model.setSideBySide(true)
        await w.settle()
        w.displays["3"] = [range(0, 600_000)]
        w.connected = ConnectedDisplays([.init(id: "3", name: "Dell", minX: 0)])
        await w.model.refreshLive()
        await w.settle()
        #expect(ids == ["3", "1", "2"])
        #expect(w.model.displayNames["3"] == "Dell")
    }

    @Test func togglingWhileDecodesAreHeldShowsEachItsOwn() async {
        let paths = ["1", "2"].map { LookbackWorld.path(B, display: $0) }
        w.heldPaths = Set(paths)
        await w.openScreen()
        for _ in 0..<3 {
            w.model.setSideBySide(true)
            await w.settle()
            w.model.setSideBySide(false)
        }
        w.model.setSideBySide(true)
        await w.settle()
        for path in paths { w.finishDecode(path) }
        #expect(await waitUntil { frame("1")?.path == paths[0] && frame("2")?.path == paths[1] })
    }

    @Test func closingStartsAtOneDisplayAgain() async {
        await openBoth()
        w.model.close()
        #expect(ids == [nil])
        await w.openScreen()
        #expect(ids == ["1"])
    }
}

/// The Mac's clock ran ahead while it recorded, and was then set back.
@Suite("Look-back model: a clock set back", .watchdog)
@MainActor
struct LookbackModelClockSetBackTests {
    let w = LookbackWorld()

    init() {
        w.clockSetBack = true
        w.nowMs = B - 300_000
    }

    @Test func aScreenResultAheadOfTheClockShowsItsPicture() async {
        await w.openScreen(4_000)
        #expect(w.model.pane.picture != .removed)
        #expect(await w.shows(4_000))
    }

    @Test func anAudioResultAheadOfTheClockShowsItsPicture() async {
        w.sounds = [range(-600_000, 600_000)]
        await w.openAudio(4_000)
        #expect(await w.shows(4_000))
    }

    @Test func aStepForwardStopsAtTheNewestPicture() async {
        await w.openScreen(596_000)
        w.model.step(by: 1)
        #expect(await w.shows(598_000))
        w.model.step(by: 1)
        await w.settle()
        #expect(w.shownId == 598_000)
        w.model.move(to: B + 3_600_000, scrubbing: false)
        #expect(w.at == 600_000)
    }

    @Test func aStepLoadsPastTheClockToTheNextPicture() async {
        w.unsaved = [range(6_000, 200_000)]
        await w.openScreen(4_000)
        w.model.step(by: 1)
        #expect(await w.shows(200_000))
    }

    @Test func aTypedTimeAheadOfTheClockOpensThere() async {
        await w.openScreen(4_000)
        w.model.goTo(B + 500_000)
        #expect(await waitUntil { w.at == 500_000 })
        #expect(await w.shows(500_000))
    }

    @Test func aResultOnADayAheadOfTheClockShowsItsPicture() async {
        w.runs = [range(LookbackWorld.day, LookbackWorld.day + 600_000)]
        w.displays = ["1": w.runs]
        await w.openScreen(LookbackWorld.day + 4_000)
        #expect(w.model.pane.picture != .removed)
        #expect(await w.shows(LookbackWorld.day + 4_000))
    }

    @Test func withNothingAheadPlayNearMidnightAsksForNoLaterDay() async {
        recordUntilJustBeforeMidnight()
        await w.openAudio(midnight - 60_000)
        for _ in 0..<5 { await w.advance(5_000) }
        #expect(!w.source.timelineAsks.contains { $0.from >= B + midnight })
    }

    /// The last picture has no held neighbor, so the step searches on past midnight.
    @Test func withNothingAheadAStepNearMidnightAsksForNoLaterDay() async {
        recordUntilJustBeforeMidnight()
        await w.openScreen(midnight - 12_000)
        #expect(await w.shows(midnight - 12_000))
        w.model.step(by: 1)
        await w.settle()
        #expect(!w.source.timelineAsks.contains { $0.from >= B + midnight })
    }

    private let midnight = 14 * Int64(3_600_000)

    private func recordUntilJustBeforeMidnight() {
        w.clockSetBack = false
        w.runs = [range(midnight - 120_000, midnight - 10_000)]
        w.displays = ["1": w.runs]
        w.sounds = w.runs
        w.nowMs = B + midnight - 10_000
    }

    @Test func withNothingAheadAMoveStopsAtThePresent() async {
        w.clockSetBack = false
        w.nowMs = B + 3_600_000
        await w.openScreen(4_000)
        w.model.move(to: B + 7_200_000, scrubbing: false)
        #expect(w.at == 3_600_000)
    }
}
