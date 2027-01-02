import Testing
import Foundation
import Darwin
@testable import ChronicleUI

@Suite("Reply deadline", .timeLimit(.minutes(1)), .watchdog)
@MainActor
struct ReplyDeadlineTests {
    nonisolated static let statusReply =
        #"{"type":"status","ok":true,"data":{"uptime_secs":1,"version":"v"}}"#
    nonisolated static func segmentReply(id: Int) -> String {
        #"{"type":"get_audio_segment","ok":true,"segment":{"id":\#(id),"start_timestamp_ms":1700000000000,"end_timestamp_ms":1700000030000,"source":"mic","transcript":null,"transcribed":true}}"#
    }
    nonisolated static let errorReply =
        #"{"type":"error","ok":false,"code":"invalid_request","message":"no"}"#
    nonisolated static let malformedReply = #"{"unexpected":"shape"}"#

    /// Makes a socket pair with a scripted server on it. Returns the client end.
    private func serve(
        _ log: FactoryLog, reply: @escaping @Sendable (String) -> String?
    ) throws -> Int32 {
        let fd = try log.make()
        #expect(setNoSigPipe(fd))
        log.track(scriptedServer(on: log.pairs.last!.serverFD, reply: reply))
        return fd
    }

    private func connection(
        log: FactoryLog, replyTimeout: Duration, heartbeat: Duration = .seconds(30),
        reply: @escaping @Sendable (String) -> String?
    ) -> DaemonConnection {
        DaemonConnection(
            connectionFactory: { try serve(log, reply: reply) },
            heartbeatInterval: heartbeat, replyTimeout: replyTimeout)
    }

    /// The `IPCError` that `body` throws, or nil if it throws none.
    private func ipcError(_ body: @MainActor () async throws -> Void) async -> IPCError? {
        do {
            try await body()
            return nil
        } catch {
            return error as? IPCError
        }
    }

    @Test("a request with no reply fails the session")
    func noReplyFailsTheSession() async throws {
        let pair = try SocketPairHelper.make()
        let server = scriptedServer(on: pair.serverFD) { _ in nil }
        let conn = DaemonConnection(
            testingSocketFD: pair.clientFD, replyTimeout: .milliseconds(300))
        let session = try #require(conn.sessionForTesting)
        #expect(await ipcError { _ = try await conn.requestStatus() } == .replyTimedOut)
        #expect(conn.replyOverdue)
        await waitUntil { session.state == .finished }
        #expect(session.state == .finished)
        conn.disconnect()
        #expect(!conn.replyOverdue)
        await server.value
    }

    @Test("a timeout makes the last status stale")
    func aTimeoutMakesTheStatusStale() async throws {
        let pair = try SocketPairHelper.make()
        let requests = ReadCount()
        let server = scriptedServer(on: pair.serverFD) { _ in
            requests.bump()
            return requests.count == 1 ? Self.statusReply : nil
        }
        let conn = DaemonConnection(testingSocketFD: pair.clientFD, replyTimeout: .seconds(3))
        _ = try await conn.requestStatus()
        #expect(conn.currentStatus != nil)
        #expect(await ipcError { _ = try await conn.requestStatus() } == .replyTimedOut)
        #expect(conn.currentStatus == nil)
        conn.disconnect()
        await server.value
    }

    @Test("the pause shortcut's refresh reports a timed-out status request")
    func aTimedOutRefreshReportsFailure() async throws {
        let pair = try SocketPairHelper.make()
        let requests = ReadCount()
        let server = scriptedServer(on: pair.serverFD) { _ in
            requests.bump()
            return requests.count == 1 ? Self.statusReply : nil
        }
        let conn = DaemonConnection(testingSocketFD: pair.clientFD, replyTimeout: .seconds(3))
        #expect(await conn.refreshCaptureStatus())
        #expect(!(await conn.refreshCaptureStatus()))
        conn.disconnect()
        await server.value
    }

    @Test("a timeout reconnects, and the next answer makes the status current")
    func aTimeoutReconnects() async throws {
        let log = FactoryLog()
        let answering = TestSwitch()
        let conn = connection(log: log, replyTimeout: .seconds(1)) { _ in
            answering.isOn ? Self.statusReply : nil
        }
        defer { conn.disconnect() }
        conn.connect()
        await waitUntil { conn.sessionForTesting != nil }
        let first = try #require(conn.sessionForTesting)
        await waitUntil(ticks: 1_000) { log.count >= 2 }
        #expect(log.count >= 2, "no second connection: \(log.count)")
        await waitUntil { first.state == .finished }
        #expect(first.state == .finished)
        answering.turnOn()
        await waitUntil(ticks: 2_000) { conn.currentStatus != nil }
        #expect(conn.currentStatus != nil)
        #expect(!conn.replyOverdue)
        conn.disconnect()
        await log.awaitServers()
    }

    @Test("a reply that comes after the timeout never reaches a later request")
    func aLateReplyIsNotDelivered() async throws {
        let log = FactoryLog()
        let release = DispatchSemaphore(value: 0)
        defer { release.signal() }
        let conn = connection(log: log, replyTimeout: .seconds(3)) { request in
            guard request.contains("get_audio_segment") else { return Self.statusReply }
            if request.contains(#""id":2"#) { return Self.segmentReply(id: 2) }
            release.wait()
            return Self.segmentReply(id: 1)
        }
        defer { conn.disconnect() }
        conn.connect()
        try #require(await waitUntil(ticks: 2_000) { conn.currentStatus != nil })
        #expect(await ipcError { _ = try await conn.getAudioSegment(id: 1) } == .replyTimedOut)
        try #require(await waitUntil(ticks: 2_000) { conn.currentStatus != nil })
        release.signal()
        let segment = try await conn.getAudioSegment(id: 2)
        #expect(segment?.id == 2)
        conn.disconnect()
        await log.awaitServers()
    }

    nonisolated static let micOffStatusReply =
        #"{"type":"status","ok":true,"data":{"uptime_secs":1,"version":"v","audio":{"segments_persisted":0,"mic_state":"off"}}}"#

    enum LostOff: String, Codable, CaseIterable, Sendable { case held, queued, inFlight }

    @Test("a mic off lost to a timeout reaches the next connection", arguments: LostOff.allCases)
    func aLostMicOffIsResent(how: LostOff) async throws {
        let log = FactoryLog()
        let first = RequestLog()
        let later = RequestLog()
        let stalled = TestSwitch()
        // The heartbeat polls once per connection, so no other poll can take
        // the wire ahead of the request a case needs.
        let conn = DaemonConnection(connectionFactory: {
            let onFirst = log.count == 0
            return try serve(log) { request in
                (onFirst ? first : later).add(request)
                if onFirst && stalled.isOn { return nil }
                return request.contains("set_mic_enabled")
                    ? #"{"type":"set_mic_enabled","ok":true,"state":"off","pending":false}"#
                    : onFirst ? Self.statusReply : Self.micOffStatusReply
            }
        }, heartbeatInterval: .seconds(300), replyTimeout: .seconds(3))
        defer { conn.disconnect() }
        let mic = MicController(
            daemon: conn,
            permission: MicrophonePermission(readHelper: { "authorized" }, requestAccess: { true }),
            inputDevice: { .present }, pollInterval: .milliseconds(20), pollLimit: 5)
        conn.connect()
        try #require(await waitUntil(ticks: 2_000) { conn.currentStatus != nil })
        #expect(first.types == ["status"])
        stalled.turnOn()

        let stalledRequest: String
        switch how {
        case .held:
            stalledRequest = "status"
            await mic.recheck()
        case .queued:
            stalledRequest = "get_audio_segment"
            Task { _ = try? await conn.getAudioSegment(id: 1) }
            try #require(await waitUntil { first.types.last == "get_audio_segment" })
        case .inFlight:
            stalledRequest = "set_mic_enabled"
        }
        await mic.setEnabled(false)
        #expect(mic.mark == .unconfirmed)

        #expect(await waitUntil(ticks: 2_000) { later.types.contains("set_mic_enabled") })
        #expect(first.types == ["status", stalledRequest])
        #expect(later.types == ["status", "set_mic_enabled"])
        // The first Status here can still beat the end of the resend.
        for _ in 0..<20 where mic.mark != .none { _ = try await conn.requestStatus() }
        #expect(mic.mark == .none)
        // Also keeps the controller alive until here.
        #expect(!mic.isBusy)
        conn.disconnect()
        await log.awaitServers()
    }

    @Test("overlapping requests fail together, and only one reaches the daemon")
    func overlappingRequestsFailOnce() async throws {
        let pair = try SocketPairHelper.make()
        let requests = ReadCount()
        let server = scriptedServer(on: pair.serverFD) { _ in
            requests.bump()
            return nil
        }
        let conn = DaemonConnection(
            testingSocketFD: pair.clientFD, replyTimeout: .seconds(10))
        let session = try #require(conn.sessionForTesting)
        let first = Task { await ipcError { _ = try await conn.requestStatus() } }
        try #require(await waitUntil { requests.count == 1 })
        let second = Task { await ipcError { _ = try await conn.requestStatus() } }
        try await Task.sleep(for: .milliseconds(100))
        #expect(session.state == .live, "the two requests did not overlap")
        #expect(await first.value == .replyTimedOut)
        #expect(await second.value == .notConnected)
        #expect(session.shutdownCountForTesting == 1)
        conn.disconnect()
        await server.value
        #expect(requests.count == 1)
    }

    @Test("a healthy connection stays up when heartbeats are further apart than the timeout")
    func aHealthyIdleConnectionStaysUp() async throws {
        let log = FactoryLog()
        let heartbeats = ReadCount()
        let conn = connection(
            log: log, replyTimeout: .seconds(3), heartbeat: .seconds(4)
        ) { _ in
            heartbeats.bump()
            return Self.statusReply
        }
        defer { conn.disconnect() }
        conn.connect()
        await waitUntil { conn.sessionForTesting != nil }
        let session = try #require(conn.sessionForTesting)
        await waitUntil(ticks: 3_000) { heartbeats.count >= 3 }
        #expect(heartbeats.count >= 3)
        #expect(log.count == 1)
        #expect(conn.sessionForTesting === session)
        #expect(!conn.replyOverdue)
        conn.disconnect()
        await log.awaitServers()
    }

    @Test("a slow reply is delivered, and an earlier request's deadline does not cut it off")
    func aSlowReplyIsDelivered() async throws {
        let pair = try SocketPairHelper.make()
        let server = scriptedServer(on: pair.serverFD) { request in
            guard request.contains("set_mic_enabled") else { return Self.statusReply }
            Thread.sleep(forTimeInterval: 2)
            return #"{"type":"set_mic_enabled","ok":false,"state":"off","pending":true}"#
        }
        let conn = DaemonConnection(testingSocketFD: pair.clientFD, replyTimeout: .seconds(8))
        let session = try #require(conn.sessionForTesting)
        _ = try await conn.requestStatus()
        // The slow request runs from about 7 s to 9 s, across the first
        // request's 8 s deadline. Its own deadline is at about 15 s.
        try await Task.sleep(for: .seconds(7))
        let sent = ContinuousClock.now
        let reply = try await conn.setMicEnabled(true)
        print("slow reply took \(ContinuousClock.now - sent)")
        let pending = try #require(reply.pending)
        #expect(pending)
        #expect(!conn.replyOverdue)
        #expect(session.state == .live)
        conn.disconnect()
        await server.value
    }

    @Test("time spent queued behind another request doesn't count toward the timeout")
    func queuedTimeDoesNotCount() async throws {
        let pair = try SocketPairHelper.make()
        let server = scriptedServer(on: pair.serverFD) { _ in
            Thread.sleep(forTimeInterval: 5)
            return Self.statusReply
        }
        let conn = DaemonConnection(testingSocketFD: pair.clientFD, replyTimeout: .seconds(8))
        let first = Task { try await conn.requestStatus() }
        let second = Task { try await conn.requestStatus() }
        _ = try await first.value
        _ = try await second.value
        #expect(!conn.replyOverdue)
        conn.disconnect()
        await server.value
    }

    @Test("each unanswered transcript fetch counts, and heartbeats don't reset the count")
    func unansweredFetchesCount() async throws {
        let log = FactoryLog()
        let conn = connection(log: log, replyTimeout: .seconds(3)) {
            $0.contains("get_audio_segment") ? nil : Self.statusReply
        }
        defer { conn.disconnect() }
        conn.connect()
        try #require(await waitUntil(ticks: 2_000) { conn.currentStatus != nil })
        #expect(await ipcError { _ = try await conn.getAudioSegment(id: 3) } == .replyTimedOut)
        #expect(conn.segmentFetchTimeouts == 1)
        try #require(await waitUntil(ticks: 2_000) { conn.currentStatus != nil },
                     "no heartbeat answered after the reconnect")
        #expect(conn.segmentFetchTimeouts == 1)
        #expect(await ipcError {
            _ = try await conn.getAudioSegment(id: 3, isResend: true)
        } == .replyTimedOut)
        #expect(conn.segmentFetchTimeouts == 2)
        try #require(await waitUntil(ticks: 2_000) { conn.currentStatus != nil })
        #expect(conn.segmentFetchTimeouts == 2)
        conn.disconnect()
        await log.awaitServers()
    }

    @Test("only a first fetch's reply resets the count",
          arguments: [ReplyDeadlineTests.segmentReply(id: 3), ReplyDeadlineTests.errorReply,
                      ReplyDeadlineTests.malformedReply])
    func onlyAFirstFetchResetsTheCount(reply: String) async throws {
        let log = FactoryLog()
        let answering = TestSwitch()
        let conn = connection(log: log, replyTimeout: .seconds(3)) { request in
            guard request.contains("get_audio_segment") else { return Self.statusReply }
            return answering.isOn ? reply : nil
        }
        defer { conn.disconnect() }
        conn.connect()
        try #require(await waitUntil(ticks: 2_000) { conn.currentStatus != nil })
        _ = try? await conn.getAudioSegment(id: 3)
        #expect(conn.segmentFetchTimeouts == 1)
        answering.turnOn()
        try #require(await waitUntil(ticks: 2_000) { conn.currentStatus != nil })
        let error = await ipcError { _ = try await conn.getAudioSegment(id: 3, isResend: true) }
        let lost = error?.isConnectionLoss ?? false
        #expect(!lost, "the resend got no reply")
        #expect(conn.segmentFetchTimeouts == 1, "a resend's reply must not reset the count")
        _ = try? await conn.getAudioSegment(id: 3)
        #expect(conn.segmentFetchTimeouts == 0)
        conn.disconnect()
        await log.awaitServers()
    }

    @Test("a connection lost for another reason leaves the count alone")
    func aLostConnectionLeavesTheCountAlone() async throws {
        let log = FactoryLog()
        let fetches = ReadCount()
        let conn = connection(log: log, replyTimeout: .seconds(3)) { request in
            guard request.contains("get_audio_segment") else { return Self.statusReply }
            fetches.bump()
            return nil
        }
        defer { conn.disconnect() }
        conn.connect()
        try #require(await waitUntil(ticks: 2_000) { conn.currentStatus != nil })
        _ = try? await conn.getAudioSegment(id: 3)
        #expect(conn.segmentFetchTimeouts == 1)
        try #require(await waitUntil(ticks: 2_000) { conn.currentStatus != nil })
        let fetch = Task { await ipcError { _ = try await conn.getAudioSegment(id: 3) } }
        try #require(await waitUntil { fetches.count == 2 })
        conn.sessionForTesting?.fail(IPCError.connectionClosed)
        #expect(await fetch.value == .connectionClosed)
        #expect(conn.segmentFetchTimeouts == 1)
        conn.disconnect()
        await log.awaitServers()
    }

    @Test("a text fetch that times out leaves the count alone")
    func aTextFetchTimeoutLeavesTheCountAlone() async throws {
        let log = FactoryLog()
        let conn = connection(log: log, replyTimeout: .seconds(3)) { request in
            guard request.contains("get_audio_segment") else { return Self.statusReply }
            return nil
        }
        defer { conn.disconnect() }
        conn.connect()
        try #require(await waitUntil(ticks: 2_000) { conn.currentStatus != nil })
        #expect(await ipcError { _ = try await conn.getAudioSegment(id: 3, textFetch: true) } == .replyTimedOut)
        #expect(conn.segmentFetchTimeouts == 0)
        conn.disconnect()
        await log.awaitServers()
    }

    @Test("a text fetch's reply leaves the count alone",
          arguments: [ReplyDeadlineTests.segmentReply(id: 3), ReplyDeadlineTests.errorReply])
    func aTextFetchReplyLeavesTheCountAlone(reply: String) async throws {
        let log = FactoryLog()
        let answering = TestSwitch()
        let conn = connection(log: log, replyTimeout: .seconds(3)) { request in
            guard request.contains("get_audio_segment") else { return Self.statusReply }
            return answering.isOn ? reply : nil
        }
        defer { conn.disconnect() }
        conn.connect()
        try #require(await waitUntil(ticks: 2_000) { conn.currentStatus != nil })
        _ = try? await conn.getAudioSegment(id: 3)
        #expect(conn.segmentFetchTimeouts == 1)
        answering.turnOn()
        try #require(await waitUntil(ticks: 2_000) { conn.currentStatus != nil })
        do {
            let segment = try await conn.getAudioSegment(id: 3, textFetch: true)
            #expect(reply != Self.errorReply, "an error reply came back as a segment")
            #expect(segment?.id == 3)
        } catch IPCError.daemonError {
            #expect(reply == Self.errorReply, "a segment reply came back as a daemon error")
        } catch {
            Issue.record("the text fetch got no reply: \(error)")
        }
        #expect(conn.segmentFetchTimeouts == 1)
        conn.disconnect()
        await log.awaitServers()
    }

    @MainActor private final class Seen {
        weak var conn: DaemonConnection?
        var overdueAtRetry = false
        var attempts = 0
    }

    /// Background capture on, inside its starting window.
    private func backgroundOn() -> BackgroundService {
        let name = "dev.heuss.chronicle.tests.ReplyDeadline"
        let defaults = UserDefaults(suiteName: name)!
        defaults.removePersistentDomain(forName: name)
        return BackgroundService(
            agent: FakeLoginService("agent", log: CallLog()),
            mainApp: FakeLoginService("app", log: CallLog()),
            defaults: defaults, fingerprint: "fp", isInApplicationsFolder: true)
    }

    @Test("the UI says not running across reconnects until the daemon answers")
    func overdueHoldsUntilAReply() async throws {
        let log = FactoryLog()
        let answering = TestSwitch()
        let background = backgroundOn()
        let conn = connection(log: log, replyTimeout: .seconds(1)) { _ in
            answering.isOn ? Self.statusReply : nil
        }
        #expect(conn.availability(background: background) == .starting)
        defer { conn.disconnect() }
        conn.connect()
        try #require(await waitUntil(ticks: 1_000) { log.count >= 2 && conn.state == .connected },
                     "no second connection")
        #expect(conn.replyOverdue)
        #expect(conn.availability(background: background) == .notRunning)
        answering.turnOn()
        await waitUntil(ticks: 2_000) { !conn.replyOverdue && conn.currentStatus != nil }
        #expect(!conn.replyOverdue)
        #expect(conn.currentStatus != nil)
        conn.disconnect()
        await log.awaitServers()
    }

    @Test("an error reply clears overdue too")
    func anErrorReplyClearsOverdue() async throws {
        let log = FactoryLog()
        let answering = TestSwitch()
        let conn = connection(log: log, replyTimeout: .seconds(1)) { _ in
            answering.isOn ? Self.errorReply : nil
        }
        defer { conn.disconnect() }
        conn.connect()
        try #require(await waitUntil(ticks: 1_000) { conn.replyOverdue })
        answering.turnOn()
        #expect(await waitUntil(ticks: 2_000) { !conn.replyOverdue })
        conn.disconnect()
        await log.awaitServers()
    }

    @Test("a connection attempt that fails clears overdue")
    func aFailedAttemptClearsOverdue() async throws {
        let log = FactoryLog()
        let seen = Seen()
        let conn = DaemonConnection(connectionFactory: {
            guard log.count == 0 else {
                if let conn = seen.conn, conn.replyOverdue { seen.overdueAtRetry = true }
                throw IPCError.connectionFailed(errno: ECONNREFUSED)
            }
            return try serve(log) { _ in nil }
        }, replyTimeout: .milliseconds(300))
        seen.conn = conn
        defer { conn.disconnect() }
        conn.connect()
        await waitUntil(ticks: 1_000) { seen.overdueAtRetry && !conn.replyOverdue }
        #expect(seen.overdueAtRetry, "overdue did not reach the retry")
        #expect(!conn.replyOverdue)
        conn.disconnect()
        await log.awaitServers()
    }

    @Test("a cancelled attempt that fails leaves overdue alone")
    func aCancelledAttemptLeavesOverdue() async throws {
        let log = FactoryLog()
        let gate = AsyncGate()
        defer { Task { await gate.open() } }
        let seen = Seen()
        let conn = DaemonConnection(connectionFactory: {
            seen.attempts += 1
            if seen.attempts == 2 {
                await gate.wait()
                throw IPCError.connectionFailed(errno: ECONNREFUSED)
            }
            return try serve(log) { _ in nil }
        }, replyTimeout: .seconds(3))
        defer { conn.disconnect() }
        conn.connect()
        await waitUntil(ticks: 1_500) { seen.attempts == 2 }
        #expect(conn.replyOverdue)
        conn.reconnectNow()
        await waitUntil { log.count == 2 }
        #expect(log.count == 2)
        await gate.open()
        // Well inside the new connection's 3 s timeout, which would set
        // overdue again.
        try await Task.sleep(for: .milliseconds(300))
        #expect(conn.replyOverdue)
        conn.disconnect()
        await log.awaitServers()
    }

    @Test("disconnect clears overdue")
    func disconnectClearsOverdue() async throws {
        let pair = try SocketPairHelper.make()
        let server = scriptedServer(on: pair.serverFD) { _ in nil }
        let conn = DaemonConnection(
            testingSocketFD: pair.clientFD, replyTimeout: .milliseconds(300))
        _ = try? await conn.requestStatus()
        #expect(conn.replyOverdue)
        conn.disconnect()
        #expect(!conn.replyOverdue)
        await server.value
    }
}
