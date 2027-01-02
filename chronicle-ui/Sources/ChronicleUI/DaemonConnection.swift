import Foundation
import Observation
import os

/// Communicates with chronicle-daemon over a Unix domain socket.
///
/// Protocol: newline-delimited JSON request/response.
/// Socket path: `DataRoot.socketName` in the directory `DataRoot.resolve` returns.
@MainActor
@Observable
final class DaemonConnection {

    // MARK: - State

    enum ConnectionState {
        case disconnected
        case connecting
        case connected
    }

    private(set) var state: ConnectionState = .disconnected
    private(set) var lastStatus: StatusResponse?

    /// True once the current connection has received a Status. A new or
    /// closed connection resets it, so `currentStatus` never returns an old
    /// connection's snapshot (design §6.1).
    private(set) var statusIsCurrent = false

    /// `lastStatus`, but only when it came from the current connection.
    var currentStatus: StatusResponse? { statusIsCurrent ? lastStatus : nil }

    /// Screenshot loss seen in this connection's Status replies. Reset with
    /// every new or closed connection.
    private(set) var pipelineLoss = PipelineLossTracker()

    /// Lives on the connection so it follows Status while the popover is closed.
    private(set) var heldBannerDismissed = false

    func dismissHeldBanner() {
        heldBannerDismissed = true
    }

    nonisolated static func heldDismissalAfter(_ dismissed: Bool, captureState: String?) -> Bool {
        dismissed && captureState == "held"
    }

    /// Called after each Status reply on the current connection, with the mic
    /// state it reported.
    @ObservationIgnored var onStatusReply: (@MainActor (MicState?) -> Void)?

    /// How long a request waits for its reply before the client drops the
    /// connection. The daemon caps a command's wait at 20 s.
    static let defaultReplyTimeout: Duration = .seconds(30)
    let replyTimeout: Duration

    /// True from a reply timeout until a reply arrives, a connection attempt
    /// fails, or `disconnect()` runs. It outlives the connection, so a retry
    /// doesn't read as starting. It also makes `currentStatus` nil.
    private(set) var replyOverdue = false

    // MARK: - Socket Path

    nonisolated private static let logger = Logger(subsystem: "dev.heuss.chronicle", category: "ui")

    /// A failure is logged once here. Every connect attempt then throws it, so
    /// the UI stays in its can't-connect state.
    static let socketPath: Result<String, DataRootError> = {
        let resolved = DataRoot.resolve(
            environment: ProcessInfo.processInfo.environment,
            containerURL: { FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: $0) }
        ).map { $0.appendingPathComponent(DataRoot.socketName).path }
        if case .failure(let error) = resolved {
            logger.error("\(error.localizedDescription, privacy: .public)")
        }
        return resolved
    }()

    /// Path to the handshake secret file, resolved the same way as
    /// `socketPath`. A failure is logged once, and every connect attempt throws
    /// it, so the UI stays in its can't-connect state.
    static let secretPath: Result<String, DataRootError> = {
        let resolved = DataRoot.resolve(
            environment: ProcessInfo.processInfo.environment,
            containerURL: { FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: $0) }
        ).map { $0.appendingPathComponent(DataRoot.secretName).path }
        if case .failure(let error) = resolved {
            logger.error("\(error.localizedDescription, privacy: .public)")
        }
        return resolved
    }()

    // MARK: - Constants

    /// The daemon keeps a timeline or a frame list to 512 KB.
    private static let maxResponseSize = 1024 * 1024
    static let defaultHeartbeatInterval: Duration = .seconds(5)
    static let backoffFloor: Duration = .seconds(1)
    static let backoffCeiling: Duration = .seconds(30)
    static let defaultBackoffSleep: @MainActor @Sendable (Duration) async throws -> Void = {
        try await Task.sleep(for: $0)
    }

    // MARK: - Private

    private var session: ConnectionSession?
    private var reconnectTask: Task<Void, Never>?
    private var requestQueue: Task<Void, Never>?

    @ObservationIgnored private var sessionAnswered = false

    /// Establishes a connection and returns a connected descriptor.
    ///
    /// Injected because the production path resolves `Self.socketPath`, a
    /// static that resolves the real socket — without this seam the reconnect
    /// and teardown requirements cannot be tested.
    private let connectionFactory: @MainActor @Sendable () async throws -> Int32

    private let backoffSleep: @MainActor @Sendable (Duration) async throws -> Void

    let heartbeatInterval: Duration

    #if DEBUG
    var sessionForTesting: ConnectionSession? { session }
    #endif

    private let encoder = JSONEncoder()
    private let decoder: JSONDecoder = {
        let d = JSONDecoder()
        d.keyDecodingStrategy = .convertFromSnakeCase
        return d
    }()

    // MARK: - Init

    init() {
        self.connectionFactory = { try await Self.connectToDaemonSocket() }
        self.heartbeatInterval = Self.defaultHeartbeatInterval
        self.replyTimeout = Self.defaultReplyTimeout
        self.backoffSleep = Self.defaultBackoffSleep
    }

    /// Builds a connection whose descriptors come from `connectionFactory`
    /// instead of the real socket path.
    internal init(
        connectionFactory: @escaping @MainActor @Sendable () async throws -> Int32,
        heartbeatInterval: Duration = DaemonConnection.defaultHeartbeatInterval,
        replyTimeout: Duration = DaemonConnection.defaultReplyTimeout,
        backoffSleep: @escaping @MainActor @Sendable (Duration) async throws -> Void =
            DaemonConnection.defaultBackoffSleep
    ) {
        self.connectionFactory = connectionFactory
        self.heartbeatInterval = heartbeatInterval
        self.replyTimeout = replyTimeout
        self.backoffSleep = backoffSleep
    }

    /// **Test-only.** Not for production use. Wires `DaemonConnection` to a
    /// pre-connected fd (e.g., one side of a `socketpair()`). The fd is taken
    /// over by the session built around it, which closes it once neither the
    /// reader nor a write still holds it.
    ///
    /// `setsockopt(SO_NOSIGPIPE)` failure here aborts via `precondition` so a
    /// genuine macOS quirk surfaces as a loud test-time crash rather than a
    /// confusing SIGPIPE later inside `brokenPipeDoesNotCrash`. Production
    /// callers go through `connectToDaemonSocket`, which checks the result and
    /// throws `IPCError.socketCreationFailed` on failure.
    ///
    /// This connection never reconnects, so its factory is never called.
    internal init(testingSocketFD fd: Int32, replyTimeout: Duration = DaemonConnection.defaultReplyTimeout) {
        var noSigPipe: Int32 = 1
        let result = setsockopt(
            fd,
            SOL_SOCKET,
            SO_NOSIGPIPE,
            &noSigPipe,
            socklen_t(MemoryLayout<Int32>.size)
        )
        precondition(result == 0, "SO_NOSIGPIPE failed in testing init: errno=\(errno)")
        self.connectionFactory = { preconditionFailure("testing connections do not reconnect") }
        self.heartbeatInterval = Self.defaultHeartbeatInterval
        self.replyTimeout = replyTimeout
        self.backoffSleep = Self.defaultBackoffSleep
        let session = ConnectionSession(fd: fd, maxResponseSize: Self.maxResponseSize)
        session.start()
        self.session = session
        self.state = .connected
    }

    // MARK: - Lifecycle

    /// Begin connecting to the daemon. Auto-reconnects on failure.
    func connect() {
        guard reconnectTask == nil else { return }
        reconnectTask = Task {
            var delay = Self.backoffFloor
            while !Task.isCancelled {
                state = .connecting
                do {
                    let fd = try await connectionFactory()
                    let newSession = ConnectionSession(fd: fd, maxResponseSize: Self.maxResponseSize)
                    guard !Task.isCancelled else {
                        // Closes the descriptor. The old code broke here
                        // without closing what it had just built, leaking one
                        // descriptor for the life of the process.
                        newSession.close()
                        break
                    }
                    newSession.start()
                    statusIsCurrent = false
                    sessionAnswered = false
                    resetLoss()
                    session = newSession
                    state = .connected
                    await raceHeartbeatAgainstSession(newSession)
                } catch is CancellationError {
                    break
                } catch {
                    // Establishment failed. The backoff below is shared with
                    // the race returning, which does not throw. A cancelled
                    // attempt says nothing about the daemon.
                    if !Task.isCancelled { replyOverdue = false }
                }
                // Only this task's own session is ours to close. A cancelled
                // task is one `disconnect()` already cleaned up after, and by
                // the time it reaches here a newer `connect()` may have
                // published a session of its own.
                guard !Task.isCancelled else { break }
                if sessionAnswered { delay = Self.backoffFloor }
                closeSocket()
                state = .disconnected
                try? await backoffSleep(delay)
                delay = min(delay * 2, Self.backoffCeiling)
            }
        }
    }

    /// Disconnect and stop auto-reconnect.
    func disconnect() {
        reconnectTask?.cancel()
        reconnectTask = nil
        closeSocket()
        replyOverdue = false
        state = .disconnected
    }

    /// Skip the backoff wait and try now (CHR-177). Does nothing while
    /// connected. After `disconnect()` it starts connecting again.
    func reconnectNow() {
        guard state != .connected else { return }
        reconnectTask?.cancel()
        reconnectTask = nil
        connect()
    }

    // MARK: - Requests

    /// Send a status request and return the response.
    func requestStatus() async throws -> StatusResponse {
        let requestSession = session
        let response = try await sendRequest(
            IPCRequest(type: "status"),
            expecting: StatusResponse.self
        )
        guard let requestSession, requestSession === session else {
            throw IPCError.notConnected
        }
        lastStatus = response
        statusIsCurrent = true
        sessionAnswered = true
        recordLoss(response.data)
        heldBannerDismissed = Self.heldDismissalAfter(
            heldBannerDismissed, captureState: response.data.capture?.state)
        onStatusReply?(response.data.audio?.micState)
        return response
    }

    private func recordLoss(_ data: StatusData) {
        var counters: [LossPipeline: UInt64] = [:]
        if let capture = data.capture { counters[.screenshotSave] = capture.framesFailed }
        if let ocr = data.ocr { counters[.screenshotText] = ocr.dropped }
        logLoss(pipelineLoss.record(uptimeSecs: data.uptimeSecs, counters: counters))
    }

    private func resetLoss() {
        logLoss(pipelineLoss.reset())
    }

    private func logLoss(_ transitions: [PipelineLossTracker.Transition]) {
        for transition in transitions {
            switch transition {
            case .raised(let pipeline, let count):
                Self.logger.notice(
                    "screenshot loss raised: \(pipeline.rawValue, privacy: .public), \(count, privacy: .public) in the window")
            case .cleared(let pipeline, let reason):
                let why = reason == .reset ? "reset" : "recovered"
                Self.logger.notice(
                    "screenshot loss cleared: \(pipeline.rawValue, privacy: .public) (\(why, privacy: .public))")
            }
        }
    }

    /// Toggle microphone capture on the daemon. Returns the daemon's reply.
    /// `pending == true` means the outcome is not confirmed yet; `Status`
    /// shows the observed mic state but not whether this command finished.
    func setMicEnabled(_ enabled: Bool) async throws -> SetMicEnabledResponse {
        try await sendRequest(
            SetMicEnabledRequest(type: "set_mic_enabled", enabled: enabled),
            expecting: SetMicEnabledResponse.self
        )
    }

    /// Select (and download if needed) a whisper model variant.
    ///
    /// The daemon replies as soon as it accepts or rejects — it never waits
    /// for the download or the load (AD-9), so `ok` means "the provisioner
    /// took the job", not "the model is ready". Progress arrives via `Status`.
    ///
    /// `ok: false` collapses three cases the wire cannot tell apart: an
    /// unknown variant, a provision already in flight, and a daemon not yet
    /// ready. The returned `status` is what callers should render from.
    ///
    /// On success this issues one status refresh so the banner and Settings
    /// update immediately instead of waiting for the next poll tick.
    func setWhisperModel(_ variant: String) async throws -> SetWhisperModelResponse {
        struct Req: Codable, Sendable {
            let type: String
            let variant: String
        }
        let requestSession = session
        let response = try await sendRequest(
            Req(type: "set_whisper_model", variant: variant),
            expecting: SetWhisperModelResponse.self
        )
        if response.ok {
            // The refresh is still best-effort, but its failure is NOT
            // harmless. Both views decide whether to run their 1 Hz
            // provisioning poll by reading `currentStatus`, so leaving it on the
            // pre-request state means neither loop starts: no progress bar,
            // and a fast failure invisible until the connection monitor's
            // next 5-second tick. "One second of staleness" was only ever true
            // when the poll was already running.
            //
            // The reply we are holding carries the state the daemon just
            // entered, so on a failed refresh we publish that instead.
            //
            // Not a total fallback: with `lastStatus` still nil there is no
            // snapshot to splice into and this does nothing. Practically
            // unreachable — the model UI only renders once a transcription
            // block has arrived — but it is not a guarantee.
            //
            // `lastStatus` is read here, after the await, rather than
            // captured before it: a poll tick can land a fresher snapshot in
            // between, and overwriting that with this older reply block would
            // be a step backwards. Bounded to one tick and self-correcting
            // either way, since at the moment this matters the poll is not
            // yet running.
            //
            // A reply from a replaced session must not splice into the new
            // session's snapshot.
            if (try? await requestStatus()) == nil, let requestSession,
               requestSession === session, let last = lastStatus {
                lastStatus = last.replacingTranscription(response.status)
            }
        }
        return response
    }

    /// Change how long data is kept, where 0 days keeps it forever. The daemon
    /// stores a shorter period only when `confirmed`, and otherwise replies with
    /// what it would delete. An `invalid_request` error means the daemon is too
    /// old to know the request.
    ///
    /// The reply's stored period goes into `lastStatus`, so views show it
    /// before the next Status.
    func setRetention(days: Int64, confirmed: Bool) async throws -> SetRetentionResponse {
        struct Req: Codable, Sendable {
            let type: String
            let days: Int64
            let confirmed: Bool
        }
        let requestSession = session
        let response = try await sendRequest(
            Req(type: "set_retention", days: days, confirmed: confirmed),
            expecting: SetRetentionResponse.self
        )
        // A reply from a replaced session must not reach the new session's
        // snapshot.
        if let stored = response.retention, let requestSession,
           requestSession === session, let last = lastStatus {
            lastStatus = last.replacingRetention(stored)
        }
        return response
    }

    func getExcludedApps() async throws -> ExcludedAppsResponse {
        struct Req: Codable, Sendable { let type: String }
        return try await sendRequest(
            Req(type: "get_excluded_apps"), expecting: ExcludedAppsResponse.self)
    }

    func setExcludedApps(_ ids: [String]) async throws -> ExcludedAppsResponse {
        struct Req: Codable, Sendable {
            let type: String
            let bundleIds: [String]
            enum CodingKeys: String, CodingKey {
                case type
                case bundleIds = "bundle_ids"
            }
        }
        return try await sendRequest(
            Req(type: "set_excluded_apps", bundleIds: ids), expecting: ExcludedAppsResponse.self)
    }

    #if CHRONICLE_ASSISTANTS
    /// The fixed text of a malformed `assistant_add` reply's error. A decode
    /// error could quote the reply, and that reply holds the token.
    static let unreadableAddReply = "assistant_add reply unreadable"

    func assistantAdd(name: String, limits: AssistantLimits) async throws -> AssistantAddReply {
        struct Req: Encodable, Sendable { let type = "assistant_add"; let name: String; let limits: AssistantLimits }
        do {
            return try await sendRequest(Req(name: name, limits: limits), expecting: AssistantAddReply.self)
        } catch IPCError.malformedResponse {
            throw IPCError.malformedResponse(Self.unreadableAddReply)
        }
    }

    func assistantList() async throws -> AssistantListReply {
        try await sendRequest(IPCRequest(type: "assistant_list"), expecting: AssistantListReply.self)
    }

    func assistantChange(id: Int64, limits: AssistantLimits) async throws -> AssistantChangeReply {
        struct Req: Encodable, Sendable { let type = "assistant_change"; let id: Int64; let limits: AssistantLimits }
        return try await sendRequest(Req(id: id, limits: limits), expecting: AssistantChangeReply.self)
    }

    func assistantRenew(id: Int64) async throws -> AssistantRenewReply {
        struct Req: Encodable, Sendable { let type = "assistant_renew"; let id: Int64 }
        return try await sendRequest(Req(id: id), expecting: AssistantRenewReply.self)
    }

    func assistantRemove(id: Int64) async throws -> AssistantRemoveReply {
        struct Req: Encodable, Sendable { let type = "assistant_remove"; let id: Int64 }
        return try await sendRequest(Req(id: id), expecting: AssistantRemoveReply.self)
    }

    func assistantReads(id: Int64?, before: ReadCursor?, limit: UInt32) async throws -> AssistantReadsReply {
        struct Req: Encodable, Sendable {
            let type = "assistant_reads"
            let id: Int64?
            let before: ReadCursor?
            let limit: UInt32

            func encode(to encoder: Encoder) throws {
                enum K: String, CodingKey { case type, id, before, limit }
                var c = encoder.container(keyedBy: K.self)
                try c.encode(type, forKey: .type)
                try c.encodeIfPresent(id, forKey: .id)
                try c.encodeIfPresent(before, forKey: .before)
                try c.encode(limit, forKey: .limit)
            }
        }
        return try await sendRequest(Req(id: id, before: before, limit: limit), expecting: AssistantReadsReply.self)
    }
    #endif

    /// Search screenshots, audio transcripts, or both, as `filter` says.
    /// Returns up to `limit` hits, newest first within each section. A list
    /// with no sections is newest first too.
    ///
    /// `limit`/`offset` are clamped into `UInt32` — the wire protocol uses
    /// `u32`, and the unchecked `UInt32(_:)` initializer would trap on a
    /// negative or oversized `Int`. Negative inputs clamp to 0, which the
    /// daemon then bounds-checks against its own ceiling.
    func search(
        _ query: String, limit: Int = 50, offset: Int = 0, filter: SearchFilter
    ) async throws -> [SearchHit] {
        struct Req: Codable, Sendable {
            let type: String
            let query: String
            let limit: UInt32
            let offset: UInt32
            let filter: SearchFilter
        }
        let response = try await sendRequest(
            Req(
                type: "search",
                query: query,
                limit: UInt32(clamping: limit),
                offset: UInt32(clamping: offset),
                filter: filter
            ),
            expecting: SearchResponse.self
        )
        return response.hits
    }

    /// Transcript fetches that timed out, across every window, since a first
    /// fetch last got a reply. Text fetches (`textFetch`) aren't counted and
    /// don't reset it.
    private(set) var segmentFetchTimeouts = 0

    /// Fetch one audio segment by id. Returns `nil` when the id is unknown,
    /// such as after retention cleanup. Throws `daemonError` when the daemon
    /// reports a failure or doesn't know the request. `isResend` marks a
    /// window's automatic reload, whose reply leaves `segmentFetchTimeouts`
    /// alone. `textFetch` marks a fetch for one block's text, which never
    /// changes `segmentFetchTimeouts`.
    func getAudioSegment(
        id: Int64, isResend: Bool = false, textFetch: Bool = false
    ) async throws -> AudioSegmentDetail? {
        struct Req: Codable, Sendable {
            let type: String
            let id: Int64
        }
        let resetsCount = !isResend && !textFetch
        do {
            let response = try await sendRequest(
                Req(type: "get_audio_segment", id: id),
                expecting: GetAudioSegmentResponse.self
            )
            if resetsCount { segmentFetchTimeouts = 0 }
            return response.segment
        } catch let error as IPCError {
            switch error {
            case .replyTimedOut:
                if !textFetch { segmentFetchTimeouts += 1 }
            case .daemonError, .malformedResponse, .responseTooLarge, .invalidUTF8:
                if resetsCount { segmentFetchTimeouts = 0 }
            case .socketCreationFailed, .pathTooLong, .connectionFailed, .notConnected,
                 .writeFailed, .readFailed, .connectionClosed, .encodingFailed:
                break
            }
            throw error
        }
    }

    /// Ask the daemon for the mixed range at a clock time. Throws
    /// `daemonError` when the daemon could not prepare the audio.
    func preparePlaybackRange(fromMs: Int64) async throws -> PlaybackRangeReply {
        struct Req: Codable, Sendable {
            let type: String
            let fromMs: Int64

            enum CodingKeys: String, CodingKey {
                case type
                case fromMs = "from_ms"
            }
        }
        let started = ContinuousClock.now
        let response = try await sendRequest(
            Req(type: "prepare_playback_range", fromMs: fromMs),
            expecting: PreparePlaybackRangeResponse.self
        )
        let tookMs = Self.milliseconds(since: started)
        Self.logger.debug(
            "prepare_playback_range from_ms=\(fromMs, privacy: .public) to_ms=\(response.range?.toMs ?? -1, privacy: .public) run_start_ms=\(response.run?.startMs ?? -1, privacy: .public) stop=\(response.stop?.kind.rawValue ?? "none", privacy: .public) resume_found=\(response.stop?.resumeFound ?? false, privacy: .public) took_ms=\(tookMs, privacy: .public)"
        )
        return PlaybackRangeReply(range: response.range, run: response.run, stop: response.stop)
    }

    /// What was recorded on each display, for at most 24 h. With `opening`, the
    /// daemon waits up to 500 ms to leave this app out of its captures. Pass it
    /// when a player opens, and after a lost connection or a failed open.
    func getScreenTimeline(fromMs: Int64, toMs: Int64, opening: Bool) async throws -> ScreenTimeline {
        struct Req: Codable, Sendable {
            let type: String
            let fromMs: Int64
            let toMs: Int64
            let opening: Bool?

            enum CodingKeys: String, CodingKey {
                case type, opening
                case fromMs = "from_ms"
                case toMs = "to_ms"
            }
        }
        let started = ContinuousClock.now
        let timeline = try await sendRequest(
            Req(type: "get_screen_timeline", fromMs: fromMs, toMs: toMs, opening: opening ? true : nil),
            expecting: GetScreenTimelineResponse.self
        ).timeline
        let tookMs = Self.milliseconds(since: started)
        Self.logger.debug(
            "get_screen_timeline from_ms=\(fromMs, privacy: .public) complete_to_ms=\(timeline.completeToMs, privacy: .public) more=\(timeline.more, privacy: .public) displays=\(timeline.displays.count, privacy: .public) runs=\(timeline.runs.count, privacy: .public) took_ms=\(tookMs, privacy: .public)"
        )
        return timeline
    }

    /// One display's pictures in a range of at most 24 h. A step of 0 asks for
    /// every picture. A larger one asks for one picture for each recorded stretch
    /// in each step.
    func getFrames(displayId: String, fromMs: Int64, toMs: Int64, stepMs: Int64) async throws -> FramePage {
        struct Req: Codable, Sendable {
            let type: String
            let displayId: String
            let fromMs: Int64
            let toMs: Int64
            let stepMs: Int64

            enum CodingKeys: String, CodingKey {
                case type
                case displayId = "display_id"
                case fromMs = "from_ms"
                case toMs = "to_ms"
                case stepMs = "step_ms"
            }
        }
        let started = ContinuousClock.now
        let page = try await sendRequest(
            Req(type: "get_frames", displayId: displayId, fromMs: fromMs, toMs: toMs, stepMs: stepMs),
            expecting: FramePage.self
        )
        let tookMs = Self.milliseconds(since: started)
        Self.logger.debug(
            "get_frames from_ms=\(fromMs, privacy: .public) step_ms=\(stepMs, privacy: .public) complete_to_ms=\(page.completeToMs, privacy: .public) more=\(page.more, privacy: .public) frames=\(page.frames.count, privacy: .public) took_ms=\(tookMs, privacy: .public)"
        )
        return page
    }

    private static func milliseconds(since start: ContinuousClock.Instant) -> Int64 {
        Int64((ContinuousClock.now - start) / .milliseconds(1))
    }

    /// Pause screen + audio capture. Returns the `paused` value from the
    /// daemon's reply, which is a snapshot when the reply is `pending`.
    /// Refreshes status on `ok`, through `pauseCaptureReply`.
    func pauseCapture() async throws -> Bool {
        try await pauseCaptureReply().paused
    }

    /// Pause capture and return the whole reply, `ok` and `pending` included.
    /// Issues a status refresh when `ok` is true, so the menu bar icon,
    /// Settings and any banner observers see the new state at once.
    func pauseCaptureReply() async throws -> PauseResumeResponse {
        let response = try await sendRequest(
            IPCRequest(type: "pause_capture"),
            expecting: PauseResumeResponse.self
        )
        if response.ok {
            _ = try? await requestStatus()
        }
        return response
    }

    /// Resume capture. Returns the `paused` value from the daemon's reply.
    /// Refreshes status on `ok`, through `resumeCaptureReply`.
    func resumeCapture() async throws -> Bool {
        try await resumeCaptureReply().paused
    }

    /// Resume capture and return the whole reply. Refreshes status on `ok`,
    /// as `pauseCaptureReply` does.
    func resumeCaptureReply() async throws -> PauseResumeResponse {
        let response = try await sendRequest(
            IPCRequest(type: "resume_capture"),
            expecting: PauseResumeResponse.self
        )
        if response.ok {
            _ = try? await requestStatus()
        }
        return response
    }

    /// Generic request helper. Its `requestQueue` chain keeps one request
    /// outstanding at a time, which is what holds AD-8 — at most one waiter on
    /// a live session. That rests on this being the sole production caller of
    /// `ConnectionSession.send`, not on the type system: `send` is internal, so
    /// a method reaching for it directly would compile and break the invariant.
    ///
    /// The unstructured `Task` here is intentional: caller cancellation must
    /// not abort socket I/O mid-write/read, or we'd leave the newline-delimited
    /// protocol in a corrupt state.
    ///
    /// The Task strongly captures `self` and is then stored in
    /// `self.requestQueue`, creating a temporary retain cycle. This is safe:
    /// `closeSocket()` closes the session, which resumes every waiting caller
    /// and wakes the reader, which lets the task complete and the cycle break.
    /// Hosts should still call `disconnect()` on teardown rather than relying
    /// on ARC alone — that's the only path that drops the cycle deterministically.
    private func sendRequest<Req: Encodable & Sendable, Res: Decodable & Sendable>(
        _ request: Req,
        expecting: Res.Type
    ) async throws -> Res {
        let prev = requestQueue
        guard let mySession = session else {
            throw IPCError.notConnected
        }
        // The Task closure inherits @MainActor from this enclosing context, so
        // accesses to `self.session`/`encoder`/`decoder` below are
        // actor-isolated and require no `await`.
        let task = Task<Res, Error> {
            _ = await prev?.value  // wait for predecessor
            // Session identity replaces the generation counter: a request that
            // waited through a reconnect is holding the previous session.
            // This is the live throw site on that path, not a backstop:
            // measured with a sentinel error, `queuedRequestAfterDisconnect`
            // throws from here, and only falls through to `send`'s own
            // `state == .live` guard if this one is removed. Both raise
            // `notConnected`, so no test can tell which fired — unpinnable, but
            // not unused.
            guard self.session === mySession else {
                throw IPCError.notConnected
            }
            let data = try self.encoder.encode(request)
            guard var line = String(data: data, encoding: .utf8) else {
                throw IPCError.encodingFailed
            }
            line.append("\n")
            let deadline = self.replyDeadline(for: mySession)
            defer { deadline.cancel() }
            let responseLine = try await mySession.send(line)
            if self.session === mySession { self.replyOverdue = false }
            let responseData = Data(responseLine.utf8)
            // Before `Res`: a `Res` whose payload is optional decodes an error
            // reply as a success with no payload.
            if (try? self.decoder.decode(ReplyEnvelope.self, from: responseData))?.type == "error" {
                let err: ErrorResponse
                do {
                    err = try self.decoder.decode(ErrorResponse.self, from: responseData)
                } catch {
                    throw IPCError.malformedResponse(String(describing: error))
                }
                throw IPCError.daemonError(err.message, code: err.code)
            }
            do {
                return try self.decoder.decode(Res.self, from: responseData)
            } catch {
                throw IPCError.malformedResponse(String(describing: error))
            }
        }
        requestQueue = Task { _ = try? await task.value }
        return try await task.value
    }

    // MARK: - Socket Operations

    /// Connects to the daemon's socket, performs the hello handshake, and
    /// returns the connected descriptor. Resolves the socket and secret paths,
    /// then runs the blocking connect-and-handshake off the main actor.
    private static func connectToDaemonSocket() async throws -> Int32 {
        let socketPath = try Self.socketPath.get()
        let secretPath = try Self.secretPath.get()
        return try await withCheckedThrowingContinuation { cont in
            DispatchQueue.global().async {
                do {
                    cont.resume(
                        returning: try connectAndHandshake(
                            socketPath: socketPath, secretPath: secretPath))
                } catch {
                    cont.resume(throwing: error)
                }
            }
        }
    }

    /// Opens a Unix socket to `socketPath`, presents the hello read from
    /// `secretPath` as the first line, and returns the connected fd. The hello
    /// runs before the fd reaches any session, so the ack never reaches the
    /// session layer (design §6, AD-6). Any failure after the socket opens
    /// closes the fd before throwing. Synchronous and `nonisolated`: it runs on
    /// a background queue, and a test drives it against a real listener.
    nonisolated static func connectAndHandshake(
        socketPath: String, secretPath: String
    ) throws -> Int32 {
        let fd = socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else {
            throw IPCError.socketCreationFailed(errno: errno)
        }

        var noSigPipe: Int32 = 1
        let setoptResult = setsockopt(
            fd,
            SOL_SOCKET,
            SO_NOSIGPIPE,
            &noSigPipe,
            socklen_t(MemoryLayout<Int32>.size)
        )
        guard setoptResult == 0 else {
            let setoptErrno = errno
            Darwin.close(fd)
            throw IPCError.socketCreationFailed(errno: setoptErrno)
        }

        var addr = sockaddr_un()
        addr.sun_family = sa_family_t(AF_UNIX)
        let pathBytes = socketPath.utf8CString
        guard pathBytes.count <= MemoryLayout.size(ofValue: addr.sun_path) else {
            Darwin.close(fd)
            throw IPCError.pathTooLong
        }
        withUnsafeMutablePointer(to: &addr.sun_path) { ptr in
            ptr.withMemoryRebound(to: CChar.self, capacity: pathBytes.count) { dest in
                pathBytes.withUnsafeBufferPointer { src in
                    _ = memcpy(dest, src.baseAddress!, src.count)
                }
            }
        }

        let result = withUnsafePointer(to: &addr) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sockPtr in
                Darwin.connect(fd, sockPtr, socklen_t(MemoryLayout<sockaddr_un>.size))
            }
        }
        guard result == 0 else {
            let connectErrno = errno
            Darwin.close(fd)
            throw IPCError.connectionFailed(errno: connectErrno)
        }

        // Present the secret before the fd is handed to a session, so the ack
        // never reaches the session layer (design §6, AD-6).
        do {
            let secret = try readSecret(at: secretPath)
            try performHandshake(fd: fd, secret: secret, deadline: .seconds(5))
        } catch {
            Darwin.close(fd)
            throw error
        }

        return fd
    }

    /// The hello request. `description` and `debugDescription` both redact the
    /// secret, so no print, log, or interpolation can leak it.
    struct HelloRequest: Encodable, CustomStringConvertible, CustomDebugStringConvertible {
        let type = "hello"
        let secret: String
        var description: String { "HelloRequest(secret: <redacted>)" }
        var debugDescription: String { description }
    }

    private struct HelloAckWire: Decodable {
        let type: String
        let ok: Bool
    }

    /// Reads the handshake secret from `path`. A thrown error never carries the
    /// secret. `nonisolated`: it runs on the background queue.
    nonisolated private static func readSecret(at path: String) throws -> String {
        try String(contentsOfFile: path, encoding: .utf8)
            .trimmingCharacters(in: .whitespacesAndNewlines)
    }

    /// Sends the hello and reads the ack on a raw fd, under one deadline. Byte
    /// by byte up to the newline, so no byte after the ack is swallowed. The
    /// caller closes the fd on a throw. `nonisolated`: it runs on the
    /// background queue.
    nonisolated static func performHandshake(fd: Int32, secret: String, deadline: Duration) throws {
        let end = ContinuousClock.now.advanced(by: deadline)
        var line = try JSONEncoder().encode(HelloRequest(secret: secret))
        line.append(0x0a)
        try line.withUnsafeBytes { try writeAll(fd, $0, until: end) }

        var ackBytes: [UInt8] = []
        var byte: UInt8 = 0
        var sawNewline = false
        while ackBytes.count < 256 {
            try waitReadable(fd, until: end)
            let n = Darwin.read(fd, &byte, 1)
            if n < 0 && errno == EINTR { continue }
            guard n > 0 else { throw IPCError.connectionClosed }
            if byte == 0x0a {
                sawNewline = true
                break
            }
            ackBytes.append(byte)
        }
        guard sawNewline else { throw IPCError.responseTooLarge }
        let ack = try JSONDecoder().decode(HelloAckWire.self, from: Data(ackBytes))
        guard ack.type == "hello", ack.ok else { throw IPCError.notConnected }
    }

    /// Milliseconds left until `end`, or 0 when it has passed.
    nonisolated private static func remainingMillis(until end: ContinuousClock.Instant) -> Int32 {
        let left = ContinuousClock.now.duration(to: end)
        if left <= .zero { return 0 }
        let (s, attos) = left.components
        return Int32(clamping: s * 1000 + attos / 1_000_000_000_000_000)
    }

    /// Polls `fd` for one event, retrying on EINTR, until `end`.
    nonisolated private static func pollOne(
        _ fd: Int32, _ events: Int16, until end: ContinuousClock.Instant
    ) throws {
        while true {
            var pfd = pollfd(fd: fd, events: events, revents: 0)
            let r = poll(&pfd, 1, remainingMillis(until: end))
            if r < 0 && errno == EINTR { continue }
            guard r > 0 else {
                throw IPCError.connectionFailed(errno: r == 0 ? ETIMEDOUT : errno)
            }
            return
        }
    }

    nonisolated private static func waitReadable(_ fd: Int32, until end: ContinuousClock.Instant) throws {
        try pollOne(fd, Int16(POLLIN), until: end)
    }

    nonisolated private static func writeAll(
        _ fd: Int32, _ bytes: UnsafeRawBufferPointer, until end: ContinuousClock.Instant
    ) throws {
        var off = 0
        while off < bytes.count {
            try pollOne(fd, Int16(POLLOUT), until: end)
            let n = Darwin.write(fd, bytes.baseAddress!.advanced(by: off), bytes.count - off)
            if n < 0 && errno == EINTR { continue }
            guard n > 0 else { throw IPCError.writeFailed(errno: errno) }
            off += n
        }
    }

    /// Run the heartbeat and the session's completion against each other, and
    /// end the connection when either finishes.
    ///
    /// This does not close the session it is handed — `connect()`'s backoff
    /// tail does, on every path out of the loop body.
    ///
    /// The monitor's error is swallowed here and must stay swallowed:
    /// `cancelAll` makes `CancellationError` the ordinary way it ends, and
    /// `connect()` reads that error as "stop reconnecting", so propagating it
    /// leaves the reconnect loop for good rather than reaching the backoff.
    private func raceHeartbeatAgainstSession(_ racedSession: ConnectionSession) async {
        await withTaskGroup(of: Void.self) { group in
            group.addTask {
                _ = try? await self.monitorConnection()
            }
            group.addTask {
                await racedSession.waitUntilFinished()
            }

            _ = await group.next()
            // Without this, a session that finishes just after a heartbeat
            // waits out the rest of monitorConnection's 5 second sleep — the
            // delay this feature removes. `idleEOFReconnectsPromptly` fails
            // when it is removed. It is also the only thing that frees the
            // other child when the monitor exits first.
            group.cancelAll()
            await group.waitForAll()
        }
    }

    private func monitorConnection() async throws {
        while !Task.isCancelled && session != nil {
            _ = try await requestStatus()
            try await Task.sleep(for: heartbeatInterval)
        }
    }

    private func closeSocket() {
        session?.close()
        session = nil
        statusIsCurrent = false
        sessionAnswered = false
        resetLoss()
        heldBannerDismissed = false
        requestQueue = nil
    }

    /// Fails `target` if its request still has no reply after `replyTimeout`.
    /// The whole session fails, because replies carry no id to match one
    /// abandoned request. The clock doesn't count time the Mac spends asleep.
    private func replyDeadline(for target: ConnectionSession) -> Task<Void, Never> {
        let wait = replyTimeout
        let clock = SuspendingClock()
        let deadline = clock.now.advanced(by: wait)
        return Task { [weak self] in
            try? await Task.sleep(until: deadline, tolerance: nil, clock: clock)
            guard !Task.isCancelled, let self,
                  self.session === target, target.isAwaitingReply else { return }
            self.replyOverdue = true
            self.statusIsCurrent = false
            Self.logger.error(
                "no reply from the daemon for \(wait, privacy: .public); reconnecting")
            target.fail(IPCError.replyTimedOut)
        }
    }
}

// MARK: - Protocol Types

struct IPCRequest: Codable, Sendable {
    let type: String
}

enum MicState: String, Codable, Sendable {
    case off, on
    case permissionDenied = "permission_denied"
    case error
    /// The daemon found no input device. In Status, the mic is still saved on.
    /// In a toggle's final reply, the daemon has cleared the saved setting,
    /// unless Status already said `no_device`.
    /// A `pending` reply carries the Status value.
    case noDevice = "no_device"
    /// A mic state this UI doesn't know yet (newer daemon). `AudioStats` is
    /// reached through an optional, but that is no protection — a present key
    /// whose value fails to decode throws instead of degrading to nil, and the
    /// throw kills the whole StatusResponse. Same reasoning as
    /// `TranscriptionState.unknown`; formal policy is CHR-77.
    case unknown

    init(from decoder: Decoder) throws {
        let raw = try decoder.singleValueContainer().decode(String.self)
        self = MicState(rawValue: raw) ?? .unknown
    }
}

struct SetMicEnabledRequest: Codable, Sendable {
    let type: String
    let enabled: Bool
}

struct SetMicEnabledResponse: Codable, Sendable {
    let type: String
    let ok: Bool
    let state: MicState
    /// `true` when the daemon's reply wait timed out, so `state` is only a
    /// snapshot. `nil` only from a daemon built before the field existed.
    let pending: Bool?
}

struct StatusResponse: Decodable, Sendable {
    let type: String
    let ok: Bool
    let data: StatusData

    /// A copy carrying a fresher transcription block, leaving every other
    /// field alone.
    ///
    /// Not a status refresh — one field arriving by a different route. The
    /// `set_whisper_model` reply already contains the state the daemon just
    /// entered, so when the follow-up refresh fails there is no reason to
    /// throw that away and show the user nothing. The rest of the snapshot
    /// stays as it was and the next poll replaces all of it.
    func replacingTranscription(_ stats: TranscriptionStats) -> StatusResponse {
        var copy = StatusData(
            uptimeSecs: data.uptimeSecs,
            version: data.version,
            capture: data.capture,
            ocr: data.ocr,
            audio: data.audio,
            storage: data.storage,
            transcription: stats,
            permissions: data.permissions)
        #if CHRONICLE_ASSISTANTS
        copy.assistantReading = data.assistantReading
        #endif
        copy.exclusionHold = data.exclusionHold
        return StatusResponse(type: type, ok: ok, data: copy)
    }

    /// A copy with a new retention setting, leaving every other field alone.
    /// Without a storage block there is nothing to change.
    func replacingRetention(_ retention: Retention) -> StatusResponse {
        guard let storage = data.storage else { return self }
        var copy = StatusData(
            uptimeSecs: data.uptimeSecs,
            version: data.version,
            capture: data.capture,
            ocr: data.ocr,
            audio: data.audio,
            storage: StorageStats(
                dbSizeBytes: storage.dbSizeBytes,
                totalDiskUsageBytes: storage.totalDiskUsageBytes,
                screenshotCount: storage.screenshotCount,
                audioSegmentCount: storage.audioSegmentCount,
                oldestEntryMs: storage.oldestEntryMs,
                retention: retention,
                mediaServed: storage.mediaServed,
                mediaAbsent: storage.mediaAbsent),
            transcription: data.transcription,
            permissions: data.permissions)
        #if CHRONICLE_ASSISTANTS
        copy.assistantReading = data.assistantReading
        #endif
        copy.exclusionHold = data.exclusionHold
        return StatusResponse(type: type, ok: ok, data: copy)
    }
}

struct StatusData: Decodable, Sendable {
    let uptimeSecs: UInt64
    let version: String
    let capture: CaptureStats?
    let ocr: OcrStats?
    let audio: AudioStats?
    let storage: StorageStats?
    /// Optional so an old daemon (no transcription block) decodes to nil
    /// instead of failing the whole status response (NFR-7).
    let transcription: TranscriptionStats?
    /// Optional, so a daemon built before CHR-97 decodes to nil. A `var` with
    /// a default keeps existing memberwise call sites compiling.
    var permissions: Permissions? = nil
    #if CHRONICLE_ASSISTANTS
    /// Optional, so a reply from a daemon without assistants still decodes.
    var assistantReading: AssistantReading? = nil
    #endif
    /// Optional, so a daemon without app exclusion, or with no hold, decodes
    /// to nil.
    var exclusionHold: ExclusionHold? = nil
}

/// Capture is held for app exclusion. `kind` stays a string, so a kind this UI
/// doesn't know still decodes.
struct ExclusionHold: Decodable, Sendable, Equatable {
    let kind: String
    let bundleId: String?
    let sinceMs: Int64
}

struct CaptureStats: Codable, Sendable {
    let state: String
    let activeDisplays: Int
    let framesCaptured: UInt64
    let framesDropped: UInt64
    let framesProcessed: UInt64
    let framesFailed: UInt64
    let paused: Bool
    /// Why capture is held, while `state` is "held". Nil from a daemon that
    /// doesn't send it.
    var heldReason: String? = nil
}

struct OcrStats: Codable, Sendable {
    let enqueued: UInt64
    let dropped: UInt64
}

struct AudioStats: Codable, Sendable {
    let segmentsPersisted: UInt64
    let micState: MicState
}

/// One TCC permission as the daemon last read it (CHR-97, ADR-022).
enum PermissionState: String, Codable, Sendable {
    case authorized, denied
    case notDetermined = "not_determined"
    case restricted, unavailable
    /// A state this UI doesn't know yet (newer daemon). Same reasoning as
    /// `MicState.unknown`.
    case unknown

    init(from decoder: Decoder) throws {
        let raw = try decoder.singleValueContainer().decode(String.self)
        self = PermissionState(rawValue: raw) ?? .unknown
    }
}

struct Permissions: Codable, Sendable {
    let screenRecording: PermissionState
    let screenRecordingCheckedAtMs: Int64?
    let microphone: PermissionState
    let microphoneCheckedAtMs: Int64?
}

struct StorageStats: Decodable, Sendable {
    let dbSizeBytes: UInt64
    let totalDiskUsageBytes: UInt64
    let screenshotCount: UInt64
    let audioSegmentCount: UInt64
    let oldestEntryMs: Int64?
    /// What the configured retention means. `nil` two ways: the daemon sent
    /// `null` because it could not read `retention_days`, or a daemon too old
    /// to send the field omitted it. Either way this one row degrades rather
    /// than the whole status block.
    let retention: Retention?
    /// Optional on the decoder, NOT on the wire — Rust sends these
    /// non-optionally. An older daemon omits them, and a non-optional field
    /// here would fail the decode of this entire block, taking disk usage and
    /// retention down with it. See docs/use-cases/ipc-compat.md.
    ///
    /// The pair is sampled rather than read atomically, so a ratio above 1.0
    /// is sampling skew, not data. That is a property of the current Rust
    /// implementation as of CHR-34, not of the wire format — the source of
    /// truth is `PipelineCounters::snapshot` in chronicle-daemon.
    let mediaServed: UInt64?
    /// Of `mediaServed`, how many had no file on disk.
    ///
    /// A non-zero value is NOT by itself an alarm: retention deletes files
    /// before rows within a batch, so a search served during a cleanup sees
    /// rows whose files are already gone.
    ///
    /// The counter only increments and resets at process start, so it cannot
    /// distinguish that from a real fault within one daemon lifetime — and it
    /// counts serve events, not distinct rows. Copy shown to a user should not
    /// present a non-zero reading as a failure.
    let mediaAbsent: UInt64?
}

/// What the daemon's `retention_days` setting means, as sent by
/// `chronicle-ipc`'s `Retention`.
///
/// `Decodable` only — nothing in the UI encodes a status response, and Swift's
/// synthesized encoding would emit `{"days":{"_0":30}}`, nothing like the wire.
///
/// The decoder is hand-written: a synthesized one reads every declared field
/// regardless of `kind`, so a future variant with a wrongly typed payload would
/// throw and take the whole `StatusData` decode with it.
///
/// A `retention` that is not an object, or a `kind` absent or not a string,
/// still throws, deliberately: either means the peer is not the daemon we
/// think it is. `MicState`, `TranscriptionState`, `DaemonErrorCode` and
/// `SearchHitSource` all draw the same line.
enum Retention: Sendable, Equatable, Decodable {
    case days(UInt32)
    case disabled
    case invalid
    /// A kind this UI doesn't know yet (newer daemon). Same rule as
    /// `TranscriptionState`, `MicState` and `SearchHitSource` — see
    /// docs/use-cases/ipc-compat.md.
    case unknown

    private enum CodingKeys: String, CodingKey {
        case kind, value
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        switch try c.decode(String.self, forKey: .kind) {
        case "days":
            // `try?`, not `try`: a malformed value is not a day count, and
            // throwing would take StatusData into the CHR-6 reconnect loop.
            // The flattening means this one guard also covers an absent key.
            guard let value = try? c.decodeIfPresent(UInt32.self, forKey: .value) else {
                self = .unknown
                return
            }
            self = .days(value)
        case "disabled":
            self = .disabled
        case "invalid":
            self = .invalid
        default:
            self = .unknown
        }
    }
}

enum TranscriptionState: String, Codable, Sendable {
    case missing, downloading, verifying, loading, ready, error
    /// A state this UI doesn't know yet (newer daemon). Decoding to a
    /// fallback keeps the whole StatusResponse alive — a closed enum would
    /// throw and take status polling dark. Formal cross-version policy is
    /// CHR-77; views treat .unknown like .ready (no banner, no row alarm).
    case unknown

    init(from decoder: Decoder) throws {
        let raw = try decoder.singleValueContainer().decode(String.self)
        self = TranscriptionState(rawValue: raw) ?? .unknown
    }
}

struct ModelEntry: Codable, Sendable, Hashable {
    let variant: String
    let downloaded: Bool
    let sizeBytes: UInt64
}

struct TranscriptionStats: Codable, Sendable {
    let state: TranscriptionState
    /// The variant the daemon is acting on (settings value at boot, or the
    /// requested variant during/after a switch attempt).
    let variant: String
    /// The engine actually serving, if any. In `.error` state: nil means
    /// initial provisioning failed (transcription off); non-nil means a
    /// switch failed and this engine still serves.
    let loadedVariant: String?
    let error: String?
    /// Set only while downloading; total is nil until Content-Length is
    /// known — render an indeterminate bar, never divide by a 0 total.
    let downloadBytes: UInt64?
    let downloadTotalBytes: UInt64?
    let models: [ModelEntry]
}

/// Reply to `set_whisper_model`. `ok` is the accept/reject decision only;
/// `status` is the transcription block read after that decision, so an
/// accepted switch normally shows `.downloading` or `.loading` — but a fast
/// failure (a disk precheck, say) can already have moved it on.
struct SetWhisperModelResponse: Codable, Sendable {
    let type: String
    let ok: Bool
    let status: TranscriptionStats
}

/// The pictures and sound a shorter retention period would delete if cleanup
/// ran now.
struct RetentionLoss: Decodable, Sendable, Equatable {
    let screenshots: UInt64
    let audioSegments: UInt64
    let cutoffMs: Int64
}

/// The reply to `set_retention`. `ok: false` with no `needsConfirmation` means
/// the daemon refused the period or could not store it.
struct SetRetentionResponse: Decodable, Sendable {
    let type: String
    let ok: Bool
    /// The setting in place after the decision, or `nil` when the daemon could
    /// not read it.
    let retention: Retention?
    let needsConfirmation: RetentionLoss?
}

/// A stable, machine-readable failure reason from the daemon.
///
/// Tolerant decode for the same reason `TranscriptionState` has one: a closed
/// enum on a wire field throws on an unrecognized value, and that failure
/// takes the whole response down rather than just this field.
enum DaemonErrorCode: String, Codable, Sendable {
    case requestTooLarge = "request_too_large"
    case invalidUtf8 = "invalid_utf8"
    case invalidRequest = "invalid_request"
    #if CHRONICLE_ASSISTANTS
    case noSource = "no_source"
    case badLimits = "bad_limits"
    case badName = "bad_name"
    case nameTaken = "name_taken"
    case tooManyAssistants = "too_many_assistants"
    case unknownAssistant = "unknown_assistant"
    case assistSocketFailed = "assist_socket_failed"
    case assistantsUnavailable = "assistants_unavailable"
    #endif
    case unknown

    init(from decoder: Decoder) throws {
        let raw = try decoder.singleValueContainer().decode(String.self)
        self = DaemonErrorCode(rawValue: raw) ?? .unknown
    }
}

struct ErrorResponse: Codable, Sendable {
    let type: String
    let ok: Bool
    /// The protocol reference tells clients to branch on this rather than on
    /// the human-readable message — and until now the one client could not,
    /// because it wasn't decoded. Optional so a daemon that predates the
    /// field still decodes.
    let code: DaemonErrorCode?
    let message: String
}

/// The field every daemon reply carries.
private struct ReplyEnvelope: Decodable {
    let type: String
}

// MARK: - Search

struct SearchHit: Codable, Sendable, Hashable {
    let id: Int64
    let source: SearchHitSource
    let timestampMs: Int64
    let appName: String?
    let appBundleId: String?
    let windowTitle: String?
    /// The display a screen hit came from. Nil for an audio hit or an older daemon.
    let displayId: String?
    let endTimestampMs: Int64?
    let audioSource: String?
    let snippet: String
    let rank: Double
    /// True for "Words together" and false for "Words apart". Nil when the list
    /// has no sections or the daemon is too old to send it.
    let wordsTogether: Bool?

    /// List identity. `id` is unique only within one source.
    var rowKey: RowKey { RowKey(source: source, id: id) }
}

struct RowKey: Hashable, Sendable {
    let source: SearchHitSource
    let id: Int64
}

enum SearchHitSource: String, Codable, Sendable {
    case screen
    case audio
    /// A hit source this UI doesn't know yet. `SearchHit.source` is not
    /// optional, so a closed enum here would throw and take the entire
    /// SearchResponse down: one unrecognized hit would blank out every hit
    /// beside it. Degrade instead. Formal policy is CHR-77.
    case unknown

    init(from decoder: Decoder) throws {
        let raw = try decoder.singleValueContainer().decode(String.self)
        self = SearchHitSource(rawValue: raw) ?? .unknown
    }
}

/// Which sources a search covers. Raw values are the daemon's wire names.
enum SearchFilter: String, Codable, Sendable {
    case all
    case screen
    case audio
}

struct SearchResponse: Codable, Sendable {
    let type: String
    let ok: Bool
    let hits: [SearchHit]
}

struct AudioSegmentDetail: Codable, Sendable, Hashable {
    let id: Int64
    let startTimestampMs: Int64
    let endTimestampMs: Int64
    /// Kept as a String. A strict enum would throw on a new value and fail
    /// the whole reply.
    let source: String
    let transcript: String?
    let transcribed: Bool
}

struct GetAudioSegmentResponse: Codable, Sendable {
    let type: String
    let ok: Bool
    let segment: AudioSegmentDetail?
}

/// A mixed WAV covering `[fromMs, toMs)` on the clock.
struct PlaybackRange: Codable, Sendable, Hashable {
    let path: String
    let fromMs: Int64
    let toMs: Int64
    /// The stored segments that overlap the range, oldest first. Nil from an
    /// older daemon.
    let segments: [PlaybackSegment]?
}

/// One stored audio segment inside a range.
struct PlaybackSegment: Codable, Sendable, Hashable {
    let id: Int64
    let startMs: Int64
    let endMs: Int64
    /// `"mic"` or `"system"`. Kept as a String, as in `AudioSegmentDetail`.
    let source: String
}

/// The stretch of stored audio around a range.
struct PlaybackRun: Codable, Sendable, Hashable {
    let startMs: Int64
    let endMs: Int64
}

enum PlaybackStopKind: String, Codable, Sendable {
    case gap, silence, end
}

/// Where playback stops. `resumeFound` is false on an `end` stop, and on a
/// `silence` stop whose scan found nothing to hear.
struct PlaybackStop: Codable, Sendable, Hashable {
    let kind: PlaybackStopKind
    let resumeAtMs: Int64?
    let resumeFound: Bool
}

/// One `prepare_playback_range` reply. Each part is independent.
struct PlaybackRangeReply: Sendable, Hashable {
    let range: PlaybackRange?
    let run: PlaybackRun?
    let stop: PlaybackStop?
}

struct PreparePlaybackRangeResponse: Codable, Sendable {
    let type: String
    let ok: Bool
    let range: PlaybackRange?
    let run: PlaybackRun?
    let stop: PlaybackStop?
}

struct PauseResumeResponse: Codable, Sendable {
    let type: String
    let ok: Bool
    let paused: Bool
    /// Same meaning as `SetMicEnabledResponse.pending`, with `paused` as the
    /// snapshot.
    let pending: Bool?
}

// MARK: - Errors

enum IPCError: Error, LocalizedError, Equatable {
    case socketCreationFailed(errno: Int32)
    case pathTooLong
    case connectionFailed(errno: Int32)
    case notConnected
    case writeFailed(errno: Int32)
    case readFailed(errno: Int32)
    case connectionClosed
    case replyTimedOut
    case encodingFailed
    case responseTooLarge
    /// The daemon refused the request. `code` is the stable, machine-readable
    /// reason the protocol tells clients to branch on; `nil` from a daemon
    /// that predates the field. Carried here rather than decoded and dropped,
    /// so a caller that wants to branch actually can.
    case daemonError(String, code: DaemonErrorCode?)
    case invalidUTF8
    case malformedResponse(String)

    var errorDescription: String? {
        switch self {
        case .socketCreationFailed(let e): "Socket setup failed: \(String(cString: strerror(e)))"
        case .pathTooLong: "Socket path too long"
        case .connectionFailed(let e): "Connection failed: \(String(cString: strerror(e)))"
        case .notConnected: "Not connected to daemon"
        case .writeFailed(let e): "Write failed: \(String(cString: strerror(e)))"
        case .readFailed(let e): "Read failed: \(String(cString: strerror(e)))"
        case .connectionClosed: "Connection closed by daemon"
        case .replyTimedOut: "Chronicle stopped answering."
        case .encodingFailed: "Failed to encode request"
        case .responseTooLarge: "Response exceeded maximum size"
        case .daemonError(let msg, _): "Daemon error: \(msg)"
        case .invalidUTF8: "Response contained invalid UTF-8"
        case .malformedResponse(let detail): "Malformed daemon response: \(detail)"
        }
    }

    /// `true` for a transport failure: the session ended or was already gone
    /// before a reply arrived. A bad reply, such as `responseTooLarge`, also
    /// ends the session but is not one of these.
    var isConnectionLoss: Bool {
        switch self {
        case .notConnected, .writeFailed, .readFailed, .connectionClosed, .replyTimedOut:
            true
        case .socketCreationFailed, .pathTooLong, .connectionFailed, .encodingFailed,
             .responseTooLarge, .daemonError, .invalidUTF8, .malformedResponse:
            false
        }
    }
}
