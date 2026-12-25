import CoreGraphics
import Foundation
import Observation

/// The display last viewed in the player. It outlives the window.
@MainActor
final class LookbackMemory {
    var lastDisplayId: String?
}

/// The look-back player: one clock, the sound that drives it, and the picture
/// that stands at its time.
@MainActor
@Observable
final class LookbackModel {
    /// Where to open.
    enum Target: Equatable, Sendable {
        case screen(rowId: Int64, displayId: String?, ms: Int64)
        case audio(ms: Int64)
    }

    enum Phase: Equatable {
        case opening
        case failed(String)
        case nothingRecorded
        case paused
        case playing
        /// Playback reached unrecorded time.
        case atBreak(continueAtMs: Int64)
        case atEnd
    }

    enum Picture: Equatable {
        case loading
        case shown(ScreenFrame)
        case fileMissing(ScreenFrame)
        case removed
        case notSaved
        case notRecorded(ScreenTimeline.Break)
    }

    /// How long the clock waits for sound after Play or a move.
    static let soundWait: Duration = .seconds(2)
    /// How long before a resume time its sound is asked for.
    static let resumeLeadMs: Int64 = 5_000
    /// Reported sound runs a little behind the clock after a join. The clock
    /// goes back only for a lag past this.
    static let soundLagMs: Int64 = 200
    /// Playback at the present goes on only when at least this much was added.
    /// Less would stop and ask again at once.
    static let growthMs: Int64 = 1_000
    private static let loadBeforeMs: Int64 = 30_000
    private static let loadAfterMs: Int64 = 60_000
    /// How many stretches a step looks through for a picture.
    private static let stepTries = 8

    private(set) var phase: Phase = .opening
    private(set) var displayId: String?
    private(set) var picture: Picture = .loading
    /// The last loaded image. It stays up while the next one loads.
    private(set) var image: CGImage?
    /// Set on each tick and each move, so the view redraws while only time changes.
    private(set) var positionMs: Int64 = 0
    /// `close()` sets this back to false, so each opening starts at Fit.
    var actualSize = false {
        didSet { if actualSize != oldValue { showWantedFrame() } }
    }
    /// The longer side of the picture area, in pixels. The view sets it.
    var fitPixels = 1200 {
        didSet { if fitPixels != oldValue, !actualSize { showWantedFrame() } }
    }
    /// The time the strip shows, in ms. The strip sets it.
    var stripSpanMs: Double = 3_600_000
    /// The strip draws from this.
    let timeline: TimelineStore

    /// Where the sound comes back, or nil when that isn't known.
    var skipToMs: Int64? {
        if case .stopped(let stop) = sound?.state { return stop.resumeFound ? stop.resumeAtMs : nil }
        return pendingSkipMs
    }

    /// Set when a sound request failed.
    var soundNotice: String? {
        if case .failed = sound?.state { LookbackCopy.noSound } else { nil }
    }

    /// The segments that sound at the current time, for the Transcript button.
    var transcripts: [PlaybackSegment] { sound?.segments(at: positionMs) ?? [] }

    private var sound: PlaybackController?
    /// The resume time shown while its sound loads.
    private var pendingSkipMs: Int64?

    @ObservationIgnored private let source: any LookbackSource
    @ObservationIgnored private let loader: FrameLoader
    @ObservationIgnored private let makePlayer: @MainActor () -> any AudioPlaying
    @ObservationIgnored private let memory: LookbackMemory
    @ObservationIgnored private let mainDisplay: @MainActor () -> String?
    @ObservationIgnored private let uptime: @MainActor () -> Duration
    @ObservationIgnored private let now: @MainActor () -> Date

    @ObservationIgnored private var clock = LookbackClock(positionMs: 0)
    @ObservationIgnored private var frames: FrameList?
    /// Raised by each open, lost connection and close. A reply for an older
    /// one is dropped.
    @ObservationIgnored private var generation = 0
    /// Raised by each open, move, step, play and pause as well. A check at a
    /// run's end, and a step, stop when it has changed.
    @ObservationIgnored private var intent = 0

    private enum Reopen {
        /// The target never finished opening.
        case target(Target)
        /// The connection went away while the player was at a time.
        case position
    }
    /// What to open when the connection is back.
    @ObservationIgnored private var reopen: Reopen?
    /// No request with `opening` was answered since the last close or lost
    /// connection.
    @ObservationIgnored private var needsOpening = true

    @ObservationIgnored private var isScrubbing = false
    /// The uptime at which the clock stops waiting for sound.
    @ObservationIgnored private var waitingForSoundUntil: Duration?
    /// The sound's position when it was last loaded, sought or read, so only
    /// real progress moves the clock.
    @ObservationIgnored private var soundSeenMs: Int64?
    /// The time the model last asked for sound. The controller asks for the
    /// ranges after it.
    @ObservationIgnored private var soundAskedMs: Int64 = 0
    /// The run's end when the sound had no more. Sound is asked for again once
    /// the run has grown past it.
    @ObservationIgnored private var soundEndedAtRunEndMs: Int64?

    /// The end of the run that playback is in.
    @ObservationIgnored private var runEndMs: Int64?
    @ObservationIgnored private var isCheckingEnd = false
    @ObservationIgnored private var isLoadingAhead = false
    @ObservationIgnored private var loadAheadAfter: Duration = .zero

    /// The result that is no longer stored, and its time.
    @ObservationIgnored private var removed: (rowId: Int64, ms: Int64)?
    /// The picture asked for last, and its request.
    @ObservationIgnored private var wanted: (frame: ScreenFrame, request: FrameLoader.Request)?
    @ObservationIgnored private var prepared: [FrameLoader.Request] = []

    init(
        source: any LookbackSource, loader: FrameLoader,
        makePlayer: @escaping @MainActor () -> any AudioPlaying,
        memory: LookbackMemory, mainDisplay: @escaping @MainActor () -> String?,
        uptime: @escaping @MainActor () -> Duration, now: @escaping @MainActor () -> Date
    ) {
        self.source = source
        self.loader = loader
        self.makePlayer = makePlayer
        self.memory = memory
        self.mainDisplay = mainDisplay
        self.uptime = uptime
        self.now = now
        timeline = TimelineStore(source: source, now: now)
    }

    // MARK: Opening and closing

    func open(_ target: Target) async {
        reopen = .target(target)
        switch target {
        case .screen(let rowId, let displayId, let ms):
            await open(at: ms, displayId: displayId, rowId: rowId, plays: false)
        case .audio(let ms):
            await open(at: ms, displayId: nil, rowId: nil, plays: true)
        }
    }

    private func open(at ms: Int64, displayId wantedDisplay: String?, rowId: Int64?, plays: Bool) async {
        release()
        let mine = generation
        phase = .opening
        displayId = nil
        clock = LookbackClock(positionMs: ms)
        positionMs = ms
        do {
            try await timeline.load(around: ms, opening: needsOpening)
            guard mine == generation else { return }
            needsOpening = false
            guard timeline.hasRecording else {
                phase = .nothingRecorded
                return
            }
            var display = wantedDisplay
            if display == nil { display = try await chooseDisplay(at: ms) }
            guard mine == generation else { return }
            displayId = display
            if let display {
                let list = FrameList(source: source, displayId: display, now: now)
                frames = list
                try await list.load(fromMs: ms - Self.loadBeforeMs, toMs: ms + Self.loadAfterMs, stepMs: 0)
                guard mine == generation else { return }
            }
        } catch {
            guard mine == generation else { return }
            // A lost connection leaves it opening. The next one opens it again.
            if (error as? IPCError)?.isConnectionLoss != true { phase = .failed(LookbackCopy.couldNotOpen) }
            return
        }
        reopen = nil
        if let rowId {
            let frame = frames?.frame(at: ms)
            if frame?.screenshotId != rowId, frame?.capturedAtMs != ms { removed = (rowId, ms) }
        }
        phase = .paused
        sound = PlaybackController(
            ref: TranscriptRef(id: 0, startTimestampMs: ms),
            prepare: { [source] in try await source.preparePlaybackRange(fromMs: $0) },
            makePlayer: makePlayer,
            joinAt: { [weak self] in self?.clockMs ?? 0 })
        loadSound(at: ms)
        showPicture()
        if plays { play() }
    }

    /// For a result with no display of its own.
    private func chooseDisplay(at ms: Int64) async throws -> String? {
        let known = timeline.displayIds(around: ms).sorted { ($0.count, $0) < ($1.count, $1) }
        let recorded = known.filter { timeline.isRecorded(displayId: $0, at: ms) }
        let last = memory.lastDisplayId, main = mainDisplay()
        var nearest: String?
        if !recorded.isEmpty, ![last, main].contains(where: { $0.map(recorded.contains) ?? false }) {
            nearest = recorded.first
            var best = Int64.max
            for id in recorded {
                let page = try await source.getFrames(displayId: id, fromMs: ms, toMs: ms + 1, stepMs: 0)
                guard let frame = page.frames.first, abs(frame.capturedAtMs - ms) < best else { continue }
                best = abs(frame.capturedAtMs - ms)
                nearest = id
            }
        }
        return DisplayChoice.forTime(
            recordedThen: Set(recorded), lastViewed: last, main: main, nearestPicture: nearest) ?? known.first
    }

    func close() {
        reopen = nil
        release()
        needsOpening = true
        actualSize = false
        phase = .opening
    }

    /// Stops the sound and drops every picture and late reply.
    private func release() {
        generation += 1
        endIntent()
        clock.stop(at: uptime())
        sound?.teardown()
        sound = nil
        pendingSkipMs = nil
        frames = nil
        runEndMs = nil
        removed = nil
        isLoadingAhead = false
        loadAheadAfter = .zero
        dropPicture(for: .loading)
    }

    private func endIntent() {
        intent += 1
        isCheckingEnd = false
        isScrubbing = false
        waitingForSoundUntil = nil
    }

    /// The window calls this on each change of the connection.
    func connectionChanged(_ connected: Bool) async {
        if connected {
            switch reopen {
            case .target(let target): await open(target)
            case .position: await open(at: clockMs, displayId: displayId, rowId: removed?.rowId, plays: false)
            case nil: break
            }
        } else {
            generation += 1
            needsOpening = true
            guard reopen == nil, isAtATime else { return }
            endIntent()
            stopClock()
            sound?.teardown()
            phase = .paused
            reopen = .position
        }
    }

    // MARK: Playing

    /// False while nothing is open, so there is no time to move from.
    var isAtATime: Bool {
        switch phase {
        case .paused, .playing, .atBreak, .atEnd: true
        case .opening, .failed, .nothingRecorded: false
        }
    }

    private var clockMs: Int64 { clock.position(at: uptime()) }
    private var nowMs: Int64 { Int64(now().timeIntervalSince1970 * 1000) }

    private func stopClock() {
        clock.stop(at: uptime())
        positionMs = clockMs
    }

    func play() {
        guard isAtATime, phase != .playing, reopen == nil else { return }
        if case .atBreak = phase { return continueAtNextRun() }
        endIntent()
        phase = .playing
        switch sound?.state {
        case .idle, .failed: loadSound(at: clockMs)
        default: break
        }
        startWithSound()
    }

    func pause() {
        guard phase == .playing else { return }
        endIntent()
        sound?.pause()
        stopClock()
        phase = .paused
    }

    func continueAtNextRun() {
        guard case .atBreak(let ms) = phase else { return }
        phase = .playing
        move(to: ms, scrubbing: false)
    }

    func skipToNextSound() {
        if let skipToMs { move(to: skipToMs, scrubbing: false) }
    }

    /// Goes to `ms`. A playing player plays on from there once the scrub ends.
    func move(to ms: Int64, scrubbing: Bool) {
        guard isAtATime else { return }
        endIntent()
        isScrubbing = scrubbing
        if phase != .playing { phase = .paused }
        clock.stop(at: uptime())
        clock.move(to: min(max(0, ms), nowMs), at: uptime())
        positionMs = clockMs
        runEndMs = nil
        removed = nil
        if scrubbing {
            sound?.pause()
        } else {
            moveSound()
            if phase == .playing { startWithSound() }
        }
        showPicture()
        loadAroundPosition()
    }

    private func loadAroundPosition() {
        guard let frames else { return }
        let ms = positionMs, mine = generation
        let span = Int64(max(600, stripSpanMs))
        let step = isScrubbing ? span / 600 : 0
        let from = isScrubbing ? (ms - span / 2) / step * step : ms - Self.loadBeforeMs
        let to = isScrubbing ? from + step * 600 : ms + Self.loadAfterMs
        Task {
            try? await timeline.load(around: ms, opening: false)
            if mine == generation { showPicture() }
        }
        Task {
            try? await frames.load(fromMs: max(0, from), toMs: to, stepMs: step)
            if mine == generation { showPicture() }
        }
    }

    /// Follows the sound and applies the rules at breaks. The view calls it 10
    /// times a second while the player plays.
    func tick() {
        guard phase == .playing, !isScrubbing, !isCheckingEnd else { return }
        followSound()
        driveClock()
        positionMs = clockMs
        if let end = endedRun() {
            checkEnd(at: end)
            return
        }
        showPicture()
        loadAhead()
    }

    // MARK: Sound

    private func loadSound(at ms: Int64, showing skip: Int64? = nil) {
        pendingSkipMs = skip
        soundAskedMs = ms
        soundSeenMs = ms
        soundEndedAtRunEndMs = nil
        sound?.load(at: ms)
    }

    private func moveSound() {
        guard let sound else { return }
        pendingSkipMs = nil
        if sound.holds(positionMs) {
            sound.seek(toMs: positionMs)
            soundSeenMs = sound.positionMs
        } else {
            loadSound(at: positionMs)
        }
    }

    /// Lets the clock wait for sound that belongs to its time.
    private func startWithSound() {
        waitingForSoundUntil = uptime() + Self.soundWait
        driveClock()
    }

    /// Moves the clock onto the sound when the sound reports progress, unless it
    /// lags by 200 ms or less. With no next range queued, the position at a
    /// range's end is in no range, and that is not progress.
    private func followSound() {
        guard let sound, sound.isPlaying, sound.holds(sound.positionMs), sound.positionMs != soundSeenMs else { return }
        soundSeenMs = sound.positionMs
        waitingForSoundUntil = nil
        let lag = clockMs - sound.positionMs
        if lag < 0 || lag > Self.soundLagMs { clock.move(to: sound.positionMs, at: uptime()) }
    }

    /// Starts sound that is due, asks for the next, and runs the clock unless it
    /// waits for sound.
    private func driveClock() {
        let ms = clockMs
        switch sound?.state {
        case .preparing:
            if soundAskedMs > ms { waitingForSoundUntil = nil }
        case .ready:
            guard let sound else { break }
            if sound.isPlaying {
                pendingSkipMs = nil
            } else if sound.positionMs <= ms {
                pendingSkipMs = nil
                sound.play()
                soundSeenMs = sound.positionMs
            } else {
                waitingForSoundUntil = nil
            }
        case .stopped(let stop):
            waitingForSoundUntil = nil
            askForNextSound(after: stop, at: ms)
        case .idle, .failed, nil:
            waitingForSoundUntil = nil
        }
        if let until = waitingForSoundUntil, uptime() < until { return }
        waitingForSoundUntil = nil
        clock.start(at: uptime())
    }

    private func askForNextSound(after stop: PlaybackStop, at ms: Int64) {
        if stop.kind == .end {
            let runEnd = timeline.run(at: ms)?.toMs ?? ms
            guard let endedAt = soundEndedAtRunEndMs else {
                soundEndedAtRunEndMs = runEnd
                return
            }
            if runEnd > endedAt { loadSound(at: ms) }
        } else if let resumeAt = stop.resumeAtMs, resumeAt > soundAskedMs, ms >= resumeAt - Self.resumeLeadMs {
            loadSound(at: max(resumeAt, ms), showing: skipToMs)
        }
    }

    // MARK: The end of a run

    /// The end of the run that playback has just left, or nil inside a run and
    /// where the timeline is not loaded.
    private func endedRun() -> Int64? {
        if let run = timeline.run(at: positionMs) {
            runEndMs = run.toMs
            return nil
        }
        guard timeline.isLoaded(at: positionMs) else { return nil }
        return min(runEndMs ?? positionMs, positionMs)
    }

    /// Asks once more before playback stops, since recording may have gone on.
    private func checkEnd(at end: Int64) {
        isCheckingEnd = true
        clock.stop(at: uptime())
        clock.move(to: end, at: uptime())
        positionMs = end
        sound?.pause()
        let mine = intent
        Task {
            // The minute after the end can be in the next day.
            try? await timeline.refresh(around: end - 1)
            if !TimelineStore.isSameBlock(end - 1, end + Self.loadAfterMs) {
                try? await timeline.refresh(around: end + Self.loadAfterMs)
            }
            try? await frames?.refreshEdge()
            guard mine == intent else { return }
            isCheckingEnd = false
            if let run = timeline.run(at: end), run.toMs >= end + Self.growthMs {
                driveClock()
            } else {
                phase = timeline.nextRunStart(after: end).map { .atBreak(continueAtMs: $0) } ?? .atEnd
            }
            showPicture()
        }
    }

    /// The window calls this every 30 s while it is visible.
    func refreshLive() async {
        guard isAtATime, reopen == nil else { return }
        let mine = generation
        let before = timeline.run(at: positionMs)?.toMs
        await timeline.refreshLive()
        guard mine == generation else { return }
        if timeline.run(at: positionMs)?.toMs != before { try? await frames?.refreshEdge() }
        if mine == generation { showPicture() }
    }

    // MARK: Pictures

    private func loadAhead() {
        if let frames {
            let next = frames.upcoming(after: positionMs, count: 2).map(request)
            if next != prepared {
                prepared = next
                loader.prepare(next)
            }
        }
        guard !isLoadingAhead, uptime() >= loadAheadAfter else { return }
        isLoadingAhead = true
        let ms = positionMs, mine = generation
        Task {
            var failed = false
            do {
                try await timeline.load(around: ms + Self.loadAfterMs, opening: false)
                try await frames?.loadAhead(of: ms)
            } catch {
                failed = true
            }
            guard mine == generation else { return }
            isLoadingAhead = false
            if failed { loadAheadAfter = uptime() + .seconds(5) }
        }
    }

    private func request(_ frame: ScreenFrame) -> FrameLoader.Request {
        FrameLoader.Request(path: frame.path, maxPixels: actualSize ? nil : fitPixels)
    }

    /// Shows what stands at the current time.
    private func showPicture() {
        guard isAtATime else { return }
        let ms = positionMs
        if ms == removed?.ms { return dropPicture(for: .removed) }
        removed = nil
        guard let displayId else { return dropPicture(for: .notRecorded(.unknown)) }
        if let frame = frames?.frame(at: ms) {
            show(frame)
        } else if let gap = timeline.gap(displayId: displayId, at: ms) {
            dropPicture(for: .notRecorded(gap))
        } else if timeline.isLoaded(at: ms), !timeline.isRecorded(displayId: displayId, at: ms) {
            dropPicture(for: .notRecorded(.unknown))
        } else if frames?.isLoaded(at: ms) == true {
            dropPicture(for: .notSaved)
        } else {
            waitForPicture()
        }
    }

    /// Keeps the last picture up, and takes a message about another time away.
    private func waitForPicture() {
        if case .shown = picture { return }
        if picture != .loading { picture = .loading }
    }

    private func show(_ frame: ScreenFrame) {
        let request = request(frame)
        guard request != wanted?.request else { return }
        waitForPicture()
        wanted = (frame, request)
        let mine = generation
        loader.show(request) { [weak self] request, image in
            guard let self, mine == self.generation else { return }
            // One that finishes late is drawn too, so a long scrub keeps moving.
            if let image {
                self.image = image
                self.picture = .shown(frame)
                self.memory.lastDisplayId = self.displayId
            } else if request == self.wanted?.request {
                self.image = nil
                self.picture = .fileMissing(frame)
            }
        }
    }

    /// Loads the picture on screen again at the current size.
    private func showWantedFrame() {
        if let wanted { show(wanted.frame) }
    }

    /// Takes the picture away, and with it any that is still loading.
    private func dropPicture(for reason: Picture) {
        if picture != reason { picture = reason }
        if image != nil { image = nil }
        guard wanted != nil || !prepared.isEmpty else { return }
        wanted = nil
        prepared = []
        loader.cancel()
    }

    // MARK: Steps

    /// Goes to the next picture, or to the one before with a negative count.
    func step(by count: Int) {
        guard isAtATime, count != 0, let displayId, let frames else { return }
        pause()
        endIntent()
        let mine = intent
        if abs(count) == 1, let frame = heldNeighbor(of: positionMs, forward: count > 0, in: frames) {
            return move(to: frame.shownFromMs, scrubbing: false)
        }
        Task {
            var ms = positionMs
            for _ in 0..<abs(count) {
                guard let frame = await neighbor(of: ms, forward: count > 0, displayId: displayId, in: frames),
                      mine == intent else { return }
                ms = frame.shownFromMs
            }
            move(to: ms, scrubbing: false)
        }
    }

    private func heldNeighbor(of ms: Int64, forward: Bool, in frames: FrameList) -> ScreenFrame? {
        forward ? frames.next(after: ms) : frames.previous(before: frames.frame(at: ms)?.shownFromMs ?? ms)
    }

    /// Looks on past breaks and time with no picture.
    private func neighbor(of start: Int64, forward: Bool, displayId: String, in frames: FrameList) async -> ScreenFrame? {
        if let frame = heldNeighbor(of: start, forward: forward, in: frames) { return frame }
        var ms = forward ? start : frames.frame(at: start)?.shownFromMs ?? start
        let mine = intent
        for _ in 0..<Self.stepTries {
            let from = forward ? ms : max(0, ms - Self.loadAfterMs)
            let to = forward ? ms + Self.loadAfterMs : ms
            guard from < to, from < nowMs else { return nil }
            try? await frames.load(fromMs: from, toMs: to, stepMs: 0)
            if forward {
                if let frame = frames.frame(at: ms), frame.shownFromMs > start { return frame }
                if let frame = frames.next(after: ms) { return frame }
            } else if let frame = frames.previous(before: ms) {
                return frame
            }
            // On to the far side of a break, however long it is.
            ms = forward ? to : from
            try? await timeline.load(around: forward ? ms : ms - 1, opening: false)
            if let gap = timeline.gap(displayId: displayId, at: forward ? ms : ms - 1) {
                guard let edge = forward ? gap.endMs : gap.startMs else { return nil }
                ms = edge
            }
            guard mine == intent else { return nil }
        }
        return nil
    }
}

extension ScreenTimeline.Break {
    /// For a display that the timeline knows nothing about.
    static let unknown = Self(startMs: nil, endMs: nil, reasons: [])
}
