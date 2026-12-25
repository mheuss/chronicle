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
        case audio(ms: Int64, segment: PlaybackSegment? = nil)
        /// The newest picture. `pointer` is the display the pointer is on.
        case latest(pointer: String?)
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
    /// How long playback goes on after a failed sound request before the next one.
    static let soundRetry: Duration = .seconds(30)
    /// How long before a resume time its sound is asked for.
    static let resumeLeadMs: Int64 = 5_000
    /// Reported sound runs about 90 ms behind the clock after a join, and a
    /// report can be 100 ms old at a tick. The clock goes back only for a lag
    /// past this.
    static let soundLagMs: Int64 = 250
    /// Playback at the present goes on only when at least this much was added.
    /// Less would stop and ask again at once.
    static let growthMs: Int64 = 1_000
    private static let loadBeforeMs: Int64 = 30_000
    private static let loadAfterMs: Int64 = 60_000
    /// How many stretches a step looks through for a picture. Each is twice as
    /// long as the one before, up to half an hour.
    private static let stepTries = 8
    private static let longestStepMs: Int64 = 1_800_000

    private(set) var phase: Phase = .opening
    private(set) var displayId: String?
    private(set) var picture: Picture = .loading
    /// Says why the player is not at the time the user typed. The next move takes
    /// it away.
    private(set) var timeNotice: String?
    /// Goes up with each notice, so the same text twice is announced twice.
    private(set) var timeNoticeCount = 0
    /// The last loaded image. It stays up while the next one loads.
    private(set) var image: CGImage?
    /// `image` has every pixel, not only those that Fit needs.
    private(set) var imageIsFull = false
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

    /// Where the sound comes back, or nil when that isn't known or has passed.
    var skipToMs: Int64? {
        let ms: Int64? = switch sound?.state {
        case .stopped(let stop): stop.resumeFound ? stop.resumeAtMs : nil
        case .preparing, .ready: pendingSkipMs
        case .idle, .failed, nil: nil
        }
        return ms.flatMap { $0 > positionMs ? $0 : nil }
    }

    var soundNotice: String? {
        if case .failed = sound?.state { return LookbackCopy.noSound }
        return isRetryingSound && sound?.state == .preparing ? LookbackCopy.noSound : nil
    }

    /// The segments that sound at the current time, for the Transcript button. The
    /// opened result's own is there even when its sound can't be loaded.
    var transcripts: [PlaybackSegment] {
        let loaded = sound?.segments(at: positionMs) ?? []
        guard isAtATime, let own = resultSegment, own.startMs <= positionMs, positionMs < own.endMs,
              !loaded.contains(where: { $0.id == own.id }) else { return loaded }
        return loaded + [own]
    }

    private var sound: PlaybackController?
    /// The resume time shown while its sound loads.
    private var pendingSkipMs: Int64?
    /// Sound is asked for again after a failure, and nothing has come yet.
    private var isRetryingSound = false
    /// The segment of the audio result opened last.
    private var resultSegment: PlaybackSegment?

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
    /// Counts the closes, so an open that has not begun by then is dropped.
    @ObservationIgnored private var closes = 0
    /// Raised by each open, move, step, play and pause as well. A check at a
    /// run's end, and a step, stop when it has changed.
    @ObservationIgnored private var intent = 0

    private enum Reopen {
        /// The target never finished opening.
        case target(Target)
        /// The connection went away while the player was at a time. `rowId` is set
        /// when the result there was no longer stored.
        case position(ms: Int64, displayId: String?, rowId: Int64?)
    }
    /// What to open when the connection is back. It stays until an open succeeds.
    @ObservationIgnored private var reopen: Reopen?
    /// The next open asks with `opening`. Set again by a close, a lost connection
    /// or a failed open.
    @ObservationIgnored private var needsOpening = true

    @ObservationIgnored private let soundRequests = NewestRequest()
    /// A typed time the player has not reached yet. It waits for the day to load,
    /// or for the player to open.
    @ObservationIgnored private var typedMs: Int64?
    @ObservationIgnored private(set) var isScrubbing = false
    /// A scrub moved the time, and the sound has not followed.
    @ObservationIgnored private var soundIsElsewhere = false
    /// Counts the loads around a new time, so an old one's failure is ignored.
    @ObservationIgnored private var pictureLoads = 0
    /// The uptime at which failed sound is asked for again.
    @ObservationIgnored private var soundRetryAt: Duration?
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
    /// Where the timeline is wanted next, while a request for it is out.
    @ObservationIgnored private var timelineWantedMs: Int64?
    @ObservationIgnored private var isLoadingTimeline = false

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

    /// Opens in a task of its own, unless the player closes before it begins.
    func openSoon(_ target: Target) {
        let closes = closes
        Task { if closes == self.closes { await open(target) } }
    }

    func open(_ target: Target) async {
        typedMs = nil
        await openAgain(target)
    }

    /// Keeps a typed time that waits for the player to open.
    private func openAgain(_ target: Target) async {
        reopen = .target(target)
        switch target {
        case .screen(let rowId, let displayId, let ms):
            resultSegment = nil
            await open(at: ms, displayId: displayId, rowId: rowId, plays: false)
        case .audio(let ms, let segment):
            resultSegment = segment
            await open(at: ms, displayId: nil, rowId: nil, plays: true)
        case .latest(let pointer):
            resultSegment = nil
            await openLatest(pointer: pointer)
        }
    }

    /// Opens on the newest picture, or on the newest sound when there is none.
    private func openLatest(pointer: String?) async {
        release()
        let mine = generation, now = nowMs
        phase = .opening
        displayId = nil
        clock = LookbackClock(positionMs: now)
        positionMs = now
        do {
            if needsOpening {
                try await timeline.load(around: now, opening: true)
            } else {
                // The held reply can be 30 s old.
                try await timeline.refresh(around: now)
            }
        } catch {
            guard mine == generation else { return }
            openingFailed(error)
            return
        }
        guard mine == generation else { return }
        needsOpening = false
        let newest = timeline.newestPictures(around: now)
        let display = DisplayChoice.forLatest(pointer: pointer, main: mainDisplay(), newestPicture: newest)
        // A run does not hold its own end.
        let ms = display.flatMap { newest[$0] } ?? timeline.newestMs(around: now).map { $0 - 1 } ?? now
        await open(at: ms, displayId: display, rowId: nil, plays: false)
    }

    /// A lost connection leaves the player opening. The next one opens it again.
    private func openingFailed(_ error: any Error) {
        // The next open asks the daemon again to leave the player out of captures.
        needsOpening = true
        if (error as? IPCError)?.isConnectionLoss != true { phase = .failed(LookbackCopy.couldNotOpen) }
    }

    private func open(at ms: Int64, displayId wantedDisplay: String?, rowId: Int64?, plays: Bool) async {
        release()
        let mine = generation
        phase = .opening
        displayId = nil
        clock = LookbackClock(positionMs: ms)
        positionMs = ms
        do {
            let isFresh = needsOpening
            try await timeline.load(around: ms, opening: needsOpening)
            // A held day can be from before the result was recorded.
            if !isFresh, !timeline.isKnown(at: ms) { try? await timeline.refresh(around: ms) }
            guard mine == generation else { return }
            needsOpening = false
            guard timeline.hasRecording else {
                phase = .nothingRecorded
                typedMs = nil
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
            openingFailed(error)
            return
        }
        reopen = nil
        if let rowId {
            let frame = frames?.frame(at: ms)
            if frame?.screenshotId != rowId, frame?.capturedAtMs != ms { removed = (rowId, ms) }
        }
        phase = .paused
        sound = PlaybackController(
            startMs: ms,
            prepare: { [source, soundRequests] ms in
                try await soundRequests.run { try await source.preparePlaybackRange(fromMs: ms) }
            },
            makePlayer: makePlayer,
            joinAt: { [weak self] in self?.clockMs ?? 0 })
        loadSound(at: ms)
        showPicture()
        // Playing drops a typed time.
        let typedMs = typedMs
        if plays { play() }
        if let typedMs { goTo(typedMs) }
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
        closes += 1
        reopen = nil
        typedMs = nil
        resultSegment = nil
        release()
        loader.empty()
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
        soundRequests.dropWaiting()
        soundIsElsewhere = false
        pendingSkipMs = nil
        frames?.reset()
        frames = nil
        runEndMs = nil
        removed = nil
        timeNotice = nil
        isLoadingAhead = false
        loadAheadAfter = .zero
        timelineWantedMs = nil
        isLoadingTimeline = false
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
            await tryAgain()
        } else {
            generation += 1
            needsOpening = true
            guard reopen == nil, isAtATime else { return }
            endIntent()
            stopClock()
            sound?.teardown()
            phase = .paused
            reopen = .position(ms: positionMs, displayId: displayId, rowId: removed?.rowId)
        }
    }

    /// Opens what failed to open, or the time the last connection left.
    func tryAgain() async {
        switch reopen {
        case .target(let target):
            await openAgain(target)
        case .position(let ms, let displayId, let rowId):
            // The user can have moved on while there was no connection.
            let at = isAtATime ? clockMs : ms
            let row = at == ms ? rowId : nil
            reopen = .position(ms: at, displayId: displayId, rowId: row)
            await open(at: at, displayId: displayId, rowId: row, plays: false)
        case nil:
            break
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
        timeNotice = nil
        typedMs = nil
        if soundIsElsewhere { move(to: positionMs, scrubbing: false) }
        endIntent()
        phase = .playing
        switch sound?.state {
        case .idle, .failed: loadSound(at: clockMs)
        // There may be more by now.
        case .stopped(let stop) where stop.kind == .end: loadSound(at: clockMs)
        default: break
        }
        startWithSound()
    }

    func pause() {
        guard phase == .playing else { return }
        typedMs = nil
        endIntent()
        sound?.pause()
        stopClock()
        phase = .paused
        if soundIsElsewhere {
            move(to: positionMs, scrubbing: false)
        } else {
            showPicture()
        }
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
        timeNotice = nil
        typedMs = nil
        if scrubbing {
            soundIsElsewhere = true
            sound?.pause()
        } else {
            moveSound()
            if phase == .playing { startWithSound() }
        }
        showPicture()
        loadAroundPosition()
    }

    /// Goes to a typed time, or to the nearest recorded moment with a notice.
    func goTo(_ ms: Int64) {
        guard phase != .nothingRecorded else { return }
        typedMs = ms
        guard isAtATime, reopen == nil else { return }
        endIntent()
        let mine = intent, target = min(max(0, ms), nowMs)
        Task {
            do {
                try await bringTimeline(to: target)
            } catch {
                // After a lost connection the player opens again, and then goes there.
                guard mine == intent, (error as? IPCError)?.isConnectionLoss != true else { return }
                typedMs = nil
                // This also ends a scrub that the typed time cut short.
                if soundIsElsewhere { move(to: positionMs, scrubbing: false) }
                say(LookbackCopy.couldNotOpen)
                return
            }
            guard mine == intent else { return }
            let nearest = timeline.nearestRecorded(to: target) ?? target
            move(to: nearest, scrubbing: false)
            // The notice shows whole seconds.
            if abs(nearest - ms) >= 1_000 { say(LookbackCopy.timeNotice(typedMs: ms, openedMs: nearest)) }
        }
    }

    private func say(_ notice: String) {
        timeNotice = notice
        timeNoticeCount += 1
    }

    private func loadAroundPosition() {
        guard let frames else { return }
        let ms = positionMs, mine = generation
        let span = Int64(max(600, stripSpanMs))
        let step = isScrubbing ? span / 600 : 0
        let from = isScrubbing ? (ms - span / 2) / step * step : ms - Self.loadBeforeMs
        let to = isScrubbing ? from + step * 600 : ms + Self.loadAfterMs
        pictureLoads += 1
        let load = pictureLoads
        loadTimeline(around: ms)
        Task {
            do {
                try await frames.load(fromMs: max(0, from), toMs: to, stepMs: step)
            } catch {
                guard mine == generation, load == pictureLoads else { return }
                hideOldPicture(after: error)
            }
            if mine == generation { showPicture() }
        }
    }

    /// Takes down a picture from another time when a request for the current one
    /// failed. A lost connection keeps it, since the player opens again there.
    private func hideOldPicture(after error: any Error) {
        guard (error as? IPCError)?.isConnectionLoss != true, case .shown = picture else { return }
        if frames?.frame(at: positionMs) == nil { dropPicture(for: .loading) }
    }

    /// Sends one timeline request at a time, and then only the newest wanted.
    private func loadTimeline(around ms: Int64) {
        timelineWantedMs = ms
        guard !isLoadingTimeline else { return }
        isLoadingTimeline = true
        let mine = generation
        Task {
            while mine == generation, let ms = timelineWantedMs {
                timelineWantedMs = nil
                do {
                    try await bringTimeline(to: ms)
                } catch {
                    if mine == generation, timelineWantedMs == nil { hideOldPicture(after: error) }
                }
            }
            guard mine == generation else { return }
            isLoadingTimeline = false
            showPicture()
        }
    }

    /// Loads the day that holds `ms`, again if the last reply ended before it.
    private func bringTimeline(to ms: Int64) async throws {
        if timeline.isLoaded(at: ms), !timeline.isKnown(at: ms) {
            try await timeline.refresh(around: ms)
        } else {
            try await timeline.load(around: ms, opening: false)
        }
    }

    /// Follows the sound and applies the rules at breaks. The window calls it 10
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

    private func loadSound(at ms: Int64, showing skip: Int64? = nil, isRetry: Bool = false) {
        isRetryingSound = isRetry
        soundRetryAt = nil
        soundIsElsewhere = false
        pendingSkipMs = skip
        soundAskedMs = ms
        soundSeenMs = ms
        soundEndedAtRunEndMs = nil
        sound?.load(at: ms)
    }

    private func moveSound() {
        guard let sound else { return }
        soundIsElsewhere = false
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
    /// lags by `soundLagMs` or less. With no next range queued, the position at a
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
            isRetryingSound = false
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
            isRetryingSound = false
            waitingForSoundUntil = nil
            askForNextSound(after: stop, at: ms)
        case .failed:
            waitingForSoundUntil = nil
            let retryAt = soundRetryAt ?? uptime() + Self.soundRetry
            soundRetryAt = retryAt
            if uptime() >= retryAt { loadSound(at: ms, isRetry: true) }
        case .idle, nil:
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
            // A late tick can land in the next run.
            if let end = runEndMs, end < run.fromMs { return end }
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

    /// The window calls this every 30 s while it is visible. The request goes out in
    /// every state, since the daemon uses it to leave the player out of captures.
    func refreshLive() async {
        let mine = generation
        let before = timeline.run(at: positionMs)?.toMs
        await timeline.refreshLive()
        guard mine == generation else { return }
        if phase == .nothingRecorded, timeline.hasRecording { return await tryAgain() }
        guard isAtATime, reopen == nil else { return }
        if timeline.run(at: positionMs)?.toMs != before { try? await frames?.refreshEdge() }
        guard mine == generation else { return }
        // A request that failed is sent again here.
        if frames?.frame(at: positionMs) == nil {
            if frames?.isLoaded(at: positionMs) == false {
                loadAroundPosition()
            } else if !timeline.isKnown(at: positionMs) {
                loadTimeline(around: positionMs)
            }
        }
        showPicture()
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
        let ms = positionMs, mine = generation, loads = pictureLoads
        Task {
            var failure: (any Error)?
            do {
                try await timeline.load(around: ms + Self.loadAfterMs, opening: false)
                try await frames?.loadAhead(of: ms)
            } catch {
                failure = error
            }
            guard mine == generation else { return }
            isLoadingAhead = false
            guard let failure else { return }
            loadAheadAfter = uptime() + .seconds(5)
            if phase == .playing, loads == pictureLoads { hideOldPicture(after: failure) }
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
        } else if !timeline.isKnown(at: ms) {
            waitForPicture()
        } else if let gap = timeline.gap(displayId: displayId, at: ms) {
            dropPicture(for: .notRecorded(gap))
        } else if !timeline.isRecorded(displayId: displayId, at: ms) {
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
        guard picture != .loading else { return }
        picture = .loading
        wanted = nil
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
                let isFull = request.maxPixels == nil
                // A smaller one that finishes late would shrink the picture.
                if !isFull, self.actualSize, self.imageIsFull { return }
                self.image = image
                self.imageIsFull = isFull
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
        if imageIsFull { imageIsFull = false }
        guard wanted != nil || !prepared.isEmpty else { return }
        wanted = nil
        prepared = []
        loader.cancel()
    }

    // MARK: Steps

    /// Goes to the next picture, or to the one before with a negative count.
    func step(by count: Int) {
        guard isAtATime, count != 0, let displayId, let frames else { return }
        typedMs = nil
        pause()
        endIntent()
        let mine = intent
        var start = positionMs, steps = abs(count)
        // The picture that stands where a removed one was has not been shown yet.
        if let removed, let frame = frames.frame(at: start),
           count < 0 ? frame.capturedAtMs < removed.ms : frame.capturedAtMs > removed.ms {
            if count < 0 { start = frame.shownFromMs }
            steps -= 1
            if steps == 0 { return move(to: start, scrubbing: false) }
        }
        if steps == 1, let frame = heldNeighbor(of: start, forward: count > 0, in: frames) {
            return move(to: frame.shownFromMs, scrubbing: false)
        }
        Task {
            var ms = start
            for _ in 0..<steps {
                let frame = await neighbor(of: ms, forward: count > 0, displayId: displayId, in: frames, intent: mine)
                guard mine == intent else { return }
                guard let frame else { break }
                ms = frame.shownFromMs
            }
            // A step also ends a scrub, which showed fewer pictures.
            if ms != positionMs || soundIsElsewhere { move(to: ms, scrubbing: false) }
        }
    }

    private func heldNeighbor(of ms: Int64, forward: Bool, in frames: FrameList) -> ScreenFrame? {
        forward ? frames.next(after: ms) : frames.previous(before: frames.frame(at: ms)?.shownFromMs ?? ms)
    }

    /// Looks on past breaks and time with no picture.
    private func neighbor(
        of start: Int64, forward: Bool, displayId: String, in frames: FrameList, intent mine: Int
    ) async -> ScreenFrame? {
        guard mine == intent else { return nil }
        if let frame = heldNeighbor(of: start, forward: forward, in: frames) { return frame }
        var ms = forward ? start : frames.frame(at: start)?.shownFromMs ?? start
        for attempt in 0..<Self.stepTries {
            let length = min(Self.loadAfterMs << attempt, Self.longestStepMs)
            let from = forward ? ms : max(0, ms - length)
            var to = forward ? ms + length : ms
            guard from < to, from < nowMs else { return nil }
            do {
                guard try await frames.load(fromMs: from, toMs: to, stepMs: 0) else {
                    // Another range took its place, so it asks again.
                    guard mine == intent else { return nil }
                    continue
                }
            } catch {
                return nil
            }
            if forward {
                if let frame = frames.frame(at: ms), frame.shownFromMs > start { return frame }
                if let frame = frames.next(after: ms) { return frame }
                // A picture can stand for hours while nothing on the screen changes.
                to = max(to, frames.frame(at: to - 1)?.shownToMs ?? to)
            } else if let frame = frames.previous(before: ms) {
                return frame
            }
            // On to the far side of a break, however long it is.
            ms = forward ? to : from
            let inside = forward ? ms : ms - 1
            try? await timeline.load(around: inside, opening: false)
            guard mine == intent else { return nil }
            if var gap = timeline.gap(displayId: displayId, at: inside) {
                if forward, gap.endMs == nil {
                    // It may have ended since the day was loaded.
                    try? await timeline.refresh(around: inside)
                    guard mine == intent else { return nil }
                    gap = timeline.gap(displayId: displayId, at: inside) ?? gap
                }
                guard let edge = forward ? gap.endMs : gap.startMs else { return nil }
                ms = edge
            }
        }
        return nil
    }
}

/// Lets one request run at a time and keeps only the newest one waiting.
@MainActor
private final class NewestRequest {
    private var isBusy = false
    private var waiting: CheckedContinuation<Bool, Never>?

    /// Throws `CancellationError` when a newer request takes its place.
    func run<Reply>(_ ask: @MainActor () async throws -> Reply) async throws -> Reply {
        if isBusy {
            dropWaiting()
            guard await withCheckedContinuation({ waiting = $0 }) else { throw CancellationError() }
        }
        isBusy = true
        defer {
            if let next = waiting {
                waiting = nil
                next.resume(returning: true)
            } else {
                isBusy = false
            }
        }
        return try await ask()
    }

    func dropWaiting() {
        waiting?.resume(returning: false)
        waiting = nil
    }
}

extension ScreenTimeline.Break {
    /// For a display that the timeline knows nothing about.
    static let unknown = Self(startMs: nil, endMs: nil, reasons: [])
}
