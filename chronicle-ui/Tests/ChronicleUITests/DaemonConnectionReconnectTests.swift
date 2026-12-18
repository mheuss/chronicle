import Testing
import Foundation
import Darwin
@testable import ChronicleUI

/// Lets a test hold a connection attempt open.
actor AsyncGate {
    private var opened = false
    private var waiters: [CheckedContinuation<Void, Never>] = []

    func wait() async {
        if opened { return }
        await withCheckedContinuation { waiters.append($0) }
    }

    func open() {
        opened = true
        let pending = waiters
        waiters.removeAll()
        for cont in pending { cont.resume() }
    }
}

/// Records the socketpairs a test's factory hands out, on the MainActor.
@MainActor
final class FactoryLog {
    private(set) var pairs: [(clientFD: Int32, serverFD: Int32)] = []
    var count: Int { pairs.count }

    func make() throws -> Int32 {
        let pair = try SocketPairHelper.make()
        pairs.append(pair)
        return pair.clientFD
    }

    /// The client side belongs to the session that was handed it. `index`
    /// skips the pairs whose server a test already closed itself.
    func closeServers(from index: Int = 0) {
        for pair in pairs.dropFirst(index) { Darwin.close(pair.serverFD) }
    }

    /// For servers that close their own descriptor. Each one sees EOF once
    /// its client side closes.
    private var servers: [Task<Void, Never>] = []
    func track(_ server: Task<Void, Never>) { servers.append(server) }
    func awaitServers() async { for server in servers { await server.value } }
}

/// Holds the semaphores gating each spawned test server, so a test can release
/// every one it created — including servers spawned by later reconnects.
@MainActor
final class GateBox {
    private var gates: [DispatchSemaphore] = []
    func append(_ g: DispatchSemaphore) { gates.append(g) }
    func releaseAll() { for g in gates { g.signal() } }
}

/// Records each backoff wait the reconnect loop asks for, and holds the loop
/// in that wait until the test releases it or the task is cancelled.
@MainActor
final class BackoffRecorder {
    private(set) var waits: [Duration] = []
    private var parked: [(id: Int, cont: CheckedContinuation<Void, any Error>)] = []
    private var nextID = 0

    func sleep(_ duration: Duration) async throws {
        waits.append(duration)
        let id = nextID
        nextID += 1
        try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { (cont: CheckedContinuation<Void, any Error>) in
                if Task.isCancelled {
                    cont.resume(throwing: CancellationError())
                } else {
                    parked.append((id: id, cont: cont))
                }
            }
        } onCancel: {
            Task { @MainActor in self.cancel(id) }
        }
    }

    func release() {
        guard !parked.isEmpty else { return }
        parked.removeFirst().cont.resume()
    }

    private func cancel(_ id: Int) {
        guard let index = parked.firstIndex(where: { $0.id == id }) else { return }
        parked.remove(at: index).cont.resume(throwing: CancellationError())
    }
}

/// Lets the loop through its first `count - 1` backoff waits, holds it in
/// wait `count`, and returns the waits it asked for.
@MainActor
func steppedWaits(_ recorder: BackoffRecorder, count: Int) async -> [Duration] {
    for n in 1...count {
        guard await waitUntil({ recorder.waits.count >= n }) else { break }
        if n < count { recorder.release() }
    }
    return recorder.waits
}

@Suite("DaemonConnection reconnect", .timeLimit(.minutes(1)), .watchdog)
@MainActor
struct DaemonConnectionReconnectTests {

    @MainActor final class Attempts { var count = 0 }

    enum Peer: Equatable { case drop, answerThenClose, answerThenStall, malformed, refuse }

    static let statusLine =
        #"{"type":"status","ok":true,"data":{"uptime_secs":1,"version":"0.0.1"}}"# + "\n"

    static let malformedLine = #"{"type":"status","ok":true,"data":{"version":"0.0.1"}}"# + "\n"

    /// A factory whose attempts, counted from 0, behave as `peer` says.
    func scriptedFactory(
        _ log: FactoryLog, _ peer: @escaping @MainActor @Sendable (Int) -> Peer
    ) -> @MainActor @Sendable () async throws -> Int32 {
        let attempts = Attempts()
        return {
            let behavior = peer(attempts.count)
            attempts.count += 1
            if behavior == .refuse { throw IPCError.connectionFailed(errno: ECONNREFUSED) }
            let fd = try log.make()
            #expect(setNoSigPipe(fd))
            let serverFD = log.pairs.last!.serverFD
            #expect(setReceiveTimeout(serverFD, seconds: 60))
            let line = behavior == .malformed ? Self.malformedLine : Self.statusLine
            log.track(blockingServer {
                defer { Darwin.close(serverFD) }
                guard behavior != .drop, readLineSync(from: serverFD) != nil else { return }
                guard writeAll(line, to: serverFD) else { return }
                guard behavior == .answerThenStall || behavior == .malformed else { return }
                while readLineSync(from: serverFD) != nil {}
            })
            return fd
        }
    }

    @Test("reconnectNow skips the backoff wait")
    func reconnectNowSkipsTheBackoff() async throws {
        let attempts = Attempts()
        let recorder = BackoffRecorder()
        let conn = DaemonConnection(connectionFactory: {
            attempts.count += 1
            throw IPCError.connectionFailed(errno: ECONNREFUSED)
        }, backoffSleep: { try await recorder.sleep($0) })
        defer { conn.disconnect() }
        conn.connect()
        try #require(await waitUntil { recorder.waits.count == 1 })
        let before = attempts.count
        conn.reconnectNow()
        // The old loop is parked in a backoff wait the test never releases, so
        // only a skipped backoff can add an attempt.
        #expect(await waitUntil { attempts.count > before })
    }

    @Test("a cancelled backoff wait throws")
    func cancelledBackoffWaitThrows() async throws {
        let recorder = BackoffRecorder()
        let wait = Task { try await recorder.sleep(.seconds(1)) }
        #expect(await waitUntil { recorder.waits.count == 1 })
        wait.cancel()
        await #expect(throws: CancellationError.self) { try await wait.value }
    }

    @Test("a refused daemon backs off to the ceiling")
    func refusedAttemptsBackOffToTheCeiling() async throws {
        let recorder = BackoffRecorder()
        let conn = DaemonConnection(
            connectionFactory: { throw IPCError.connectionFailed(errno: ECONNREFUSED) },
            backoffSleep: { try await recorder.sleep($0) })
        conn.connect()
        let waits = await steppedWaits(recorder, count: 7)
        #expect(waits == [.seconds(1), .seconds(2), .seconds(4), .seconds(8),
                          .seconds(16), .seconds(30), .seconds(30)])
        conn.disconnect()
    }

    @Test("sessions that never answer back off to the ceiling")
    func unansweredSessionsBackOffToTheCeiling() async throws {
        let log = FactoryLog()
        let recorder = BackoffRecorder()
        let conn = DaemonConnection(
            connectionFactory: scriptedFactory(log) { _ in .drop },
            backoffSleep: { try await recorder.sleep($0) })
        conn.connect()
        let waits = await steppedWaits(recorder, count: 7)
        #expect(waits == [.seconds(1), .seconds(2), .seconds(4), .seconds(8),
                          .seconds(16), .seconds(30), .seconds(30)])
        conn.disconnect()
        await log.awaitServers()
    }

    @Test("an answered session resets the backoff to the floor")
    func answeredSessionResetsTheBackoff() async throws {
        let log = FactoryLog()
        let recorder = BackoffRecorder()
        let conn = DaemonConnection(
            connectionFactory: scriptedFactory(log) { $0 == 3 ? .answerThenClose : .drop },
            backoffSleep: { try await recorder.sleep($0) })
        conn.connect()
        let waits = await steppedWaits(recorder, count: 4)
        #expect(waits == [.seconds(1), .seconds(2), .seconds(4), .seconds(1)])
        conn.disconnect()
        await log.awaitServers()
    }

    @Test("a Status reply the UI can't decode backs off like no answer (CHR-6 shape)")
    func undecodableStatusBacksOffLikeNoAnswer() async throws {
        let log = FactoryLog()
        let recorder = BackoffRecorder()
        let conn = DaemonConnection(
            connectionFactory: scriptedFactory(log) { _ in .malformed },
            heartbeatInterval: .seconds(30),
            backoffSleep: { try await recorder.sleep($0) })
        conn.connect()
        let waits = await steppedWaits(recorder, count: 3)
        #expect(waits == [.seconds(1), .seconds(2), .seconds(4)])
        conn.disconnect()
        await log.awaitServers()
    }

    @Test("a refused attempt after an answered session still backs off")
    func refusedAttemptAfterAnAnswerStillBacksOff() async throws {
        let log = FactoryLog()
        let recorder = BackoffRecorder()
        let conn = DaemonConnection(
            connectionFactory: scriptedFactory(log) { $0 == 0 ? .answerThenClose : .refuse },
            backoffSleep: { try await recorder.sleep($0) })
        conn.connect()
        let waits = await steppedWaits(recorder, count: 3)
        #expect(waits == [.seconds(1), .seconds(2), .seconds(4)])
        conn.disconnect()
        await log.awaitServers()
    }

    @Test("a reply timeout after an answer still resets the backoff")
    func replyTimeoutAfterAnAnswerResetsTheBackoff() async throws {
        let log = FactoryLog()
        let recorder = BackoffRecorder()
        let conn = DaemonConnection(
            connectionFactory: scriptedFactory(log) { $0 == 3 ? .answerThenStall : .drop },
            heartbeatInterval: .milliseconds(50),
            replyTimeout: .seconds(2),
            backoffSleep: { try await recorder.sleep($0) })
        conn.connect()
        let waits = await steppedWaits(recorder, count: 4)
        #expect(waits == [.seconds(1), .seconds(2), .seconds(4), .seconds(1)])
        #expect(conn.lastStatus != nil)
        #expect(conn.replyOverdue)
        conn.disconnect()
        await log.awaitServers()
    }

    @Test("reconnectNow is a no-op while connected")
    func reconnectNowIsANoOpWhileConnected() async throws {
        let log = FactoryLog()
        let conn = DaemonConnection(connectionFactory: {
            let fd = try log.make()
            #expect(setNoSigPipe(fd))
            let serverFD = log.pairs.last!.serverFD
            #expect(setReceiveTimeout(serverFD, seconds: 60))
            log.track(blockingServer {
                defer { Darwin.close(serverFD) }
                guard readLineSync(from: serverFD) != nil else { return }
                writeAll(#"{"type":"status","ok":true,"data":{"uptime_secs":1,"version":"0.0.1"}}"# + "\n", to: serverFD)
                _ = readLineSync(from: serverFD)
            })
            return fd
        }, heartbeatInterval: .seconds(30))
        defer { conn.disconnect() }
        conn.connect()
        try #require(await waitUntil { conn.currentStatus != nil })
        let before = conn.sessionForTesting
        conn.reconnectNow()
        try await Task.sleep(for: .milliseconds(300))
        #expect(log.count == 1, "reconnectNow while connected opened a second connection")
        #expect(conn.sessionForTesting === before, "reconnectNow while connected replaced the session")
        conn.disconnect()
        await log.awaitServers()
    }

    @Test("reconnectNow during an attempt leaves the new attempt's session alone")
    func reconnectNowDuringAnAttemptKeepsTheNewSession() async throws {
        let log = FactoryLog()
        let gate = AsyncGate()
        defer { Task { await gate.open() } }
        let calls = Attempts()
        let conn = DaemonConnection(connectionFactory: {
            calls.count += 1
            if calls.count == 1 { await gate.wait() }
            let fd = try log.make()
            #expect(setNoSigPipe(fd))
            let serverFD = log.pairs.last!.serverFD
            #expect(setReceiveTimeout(serverFD, seconds: 60))
            log.track(blockingServer {
                defer { Darwin.close(serverFD) }
                guard readLineSync(from: serverFD) != nil else { return }
                writeAll(#"{"type":"status","ok":true,"data":{"uptime_secs":1,"version":"0.0.1"}}"# + "\n", to: serverFD)
                _ = readLineSync(from: serverFD)
            })
            return fd
        }, heartbeatInterval: .seconds(30))
        conn.connect()
        await waitUntil { calls.count == 1 }
        #expect(conn.state == .connecting)
        conn.reconnectNow()
        await waitUntil { conn.currentStatus != nil }
        let winner = conn.sessionForTesting
        #expect(winner != nil)
        await gate.open()  // Release the cancelled first attempt.
        await waitUntil { log.count == 2 }
        #expect(log.count == 2, "the cancelled attempt ran")
        try await Task.sleep(for: .milliseconds(200))
        #expect(conn.state == .connected)
        #expect(conn.sessionForTesting === winner, "the cancelled attempt touched the new session")
        #expect(conn.currentStatus != nil)
        conn.disconnect()
        await log.awaitServers()
    }

    @Test("a nudge during an attempt starts nothing")
    func nudgeDuringAnAttemptStartsNothing() async throws {
        let gate = AsyncGate()
        defer { Task { await gate.open() } }
        let calls = Attempts()
        let recorder = BackoffRecorder()
        let conn = DaemonConnection(connectionFactory: {
            calls.count += 1
            await gate.wait()
            throw IPCError.connectionFailed(errno: ECONNREFUSED)
        }, backoffSleep: { try await recorder.sleep($0) })
        conn.connect()
        #expect(await waitUntil { calls.count == 1 })
        #expect(conn.state == .connecting)
        conn.nudgeReconnect()
        try await Task.sleep(for: .milliseconds(100))
        #expect(calls.count == 1, "the nudge cancelled the attempt in flight")
        conn.disconnect()
    }

    @Test("a nudge while connected does nothing")
    func nudgeWhileConnectedDoesNothing() async throws {
        let pair = try SocketPairHelper.make()
        let server = scriptedServer(on: pair.serverFD) { _ in nil }
        let conn = DaemonConnection(testingSocketFD: pair.clientFD)
        let before = conn.sessionForTesting
        conn.nudgeReconnect()
        try await Task.sleep(for: .milliseconds(100))
        #expect(conn.state == .connected)
        #expect(conn.sessionForTesting === before, "the nudge replaced the session")
        conn.disconnect()
        await server.value
    }

    @Test("a nudge in backoff starts one attempt, and a second nudge waits for it")
    func nudgeInBackoffStartsOneAttempt() async throws {
        let gate = AsyncGate()
        defer { Task { await gate.open() } }
        let calls = Attempts()
        let recorder = BackoffRecorder()
        let conn = DaemonConnection(connectionFactory: {
            calls.count += 1
            if calls.count == 2 { await gate.wait() }
            throw IPCError.connectionFailed(errno: ECONNREFUSED)
        }, backoffSleep: { try await recorder.sleep($0) })
        conn.connect()
        #expect(await waitUntil { recorder.waits.count == 1 })
        #expect(conn.state == .disconnected)
        conn.nudgeReconnect()
        #expect(await waitUntil { calls.count == 2 })
        #expect(conn.state == .connecting)
        conn.nudgeReconnect()
        try await Task.sleep(for: .milliseconds(100))
        #expect(calls.count == 2, "a second nudge stacked an attempt")
        conn.disconnect()
    }

    @Test("onboarding treats an overdue connection as down")
    func onboardingIsConnectedIsFalseWhileOverdue() async throws {
        let pair = try SocketPairHelper.make()
        let server = scriptedServer(on: pair.serverFD) { _ in nil }
        let conn = DaemonConnection(
            testingSocketFD: pair.clientFD, replyTimeout: .milliseconds(300))
        #expect(conn.isConnected)
        _ = try? await conn.requestStatus()
        #expect(conn.state == .connected)
        #expect(!conn.isConnected)
        conn.disconnect()
        await server.value
    }

    @Test("status is not current until this connection's first reply")
    func statusIsCurrentOnlyAfterThisConnectionsReply() async throws {
        let pair = try SocketPairHelper.make()
        let conn = DaemonConnection(testingSocketFD: pair.clientFD)
        #expect(conn.currentStatus == nil)
        let serverFD = pair.serverFD
        let daemon = blockingServer {
            respondToOneRequest(on: serverFD, with: #"{"type":"status","ok":true,"data":{"uptime_secs":1,"version":"v"}}"#)
        }
        _ = try await conn.requestStatus()
        _ = await daemon.value
        #expect(conn.currentStatus != nil)
        conn.disconnect()
        #expect(conn.currentStatus == nil)
        #expect(conn.lastStatus != nil, "lastStatus keeps the old snapshot")
        Darwin.close(serverFD)
    }

    @Test("connect uses the injected factory")
    func connectUsesInjectedFactory() async throws {
        let log = FactoryLog()
        let conn = DaemonConnection(connectionFactory: {
            let fd = try log.make()
            #expect(setNoSigPipe(fd))
            return fd
        })
        conn.connect()
        await waitUntil { log.count >= 1 }
        #expect(log.count >= 1)
        conn.disconnect()
        log.closeServers()
    }

    @Test("the live session never holds more than one waiter")
    func liveSessionHoldsAtMostOneWaiter() async throws {
        // AD-8's invariant is a property of the PRODUCTION path, not of
        // ConnectionSession alone: `send` admits concurrent callers, and only
        // `sendRequest`'s requestQueue chaining keeps one outstanding at a
        // time. So it is asserted here rather than in the session's own suite.
        let pair = try SocketPairHelper.make()
        let conn = DaemonConnection(testingSocketFD: pair.clientFD)
        let serverFD = pair.serverFD

        // Holds the first response so the checkpoint below lands while a
        // request is definitely outstanding; without it both can finish first
        // and the assertion never observes the window. A semaphore because
        // `blockingServer`'s body runs off any task and cannot await.
        let gate = DispatchSemaphore(value: 0)
        // A throw below must not leave the server parked on an untimed wait.
        defer { gate.signal() }
        let reply = #"{"type":"status","ok":true,"data":{"uptime_secs":1,"version":"0.0.1"}}"# + "\n"
        let server = blockingServer {
            // The server owns serverFD. Closing it from the test instead would
            // free the number back to the next socketpair in this parallel
            // suite while this thread was still inside a read.
            defer { Darwin.close(serverFD) }
            guard readLineSync(from: serverFD) != nil else { return }
            gate.wait()
            writeAll(reply, to: serverFD)
            guard readLineSync(from: serverFD) != nil else { return }
            writeAll(reply, to: serverFD)
        }

        async let first = conn.requestStatus()
        async let second = conn.requestStatus()

        // `waitUntil` for the positive half — a count of 1 means nothing until
        // the first waiter exists. The settle for the negative half: only
        // elapsed time gives a broken requestQueue the chance to register.
        await waitUntil { conn.sessionForTesting?.waiterCountForTesting == 1 }
        try await Task.sleep(for: .milliseconds(200))
        #expect(conn.sessionForTesting?.waiterCountForTesting == 1,
                "requestQueue must keep exactly one request outstanding")

        gate.signal()
        _ = try await (first, second)
        _ = await server.value

        conn.disconnect()
    }

    @Test("disconnect during establishment leaves nothing open")
    func disconnectDuringEstablishmentClosesTheDescriptor() async throws {
        let pair = try SocketPairHelper.make()
        let serverFD = pair.serverFD
        // Nothing on this path sets SO_NOSIGPIPE. Without it, a cancelled run
        // releases the factory into a connection whose peer the next defer has
        // closed, and the heartbeat write kills the test process.
        #expect(setNoSigPipe(pair.clientFD))
        defer { Darwin.close(serverFD) }
        let gate = AsyncGate()
        // Releases the connect task, which a throw before `open()` below would
        // otherwise leave parked on the gate holding the client descriptor.
        defer { Task { await gate.open() } }
        let entered = Attempts()
        let conn = DaemonConnection(connectionFactory: {
            entered.count = 1
            await gate.wait()                 // hold establishment open
            return pair.clientFD
        })
        conn.connect()
        #expect(await waitUntil { entered.count == 1 })

        conn.disconnect()                     // lands mid-establishment
        await gate.open()

        #expect(conn.sessionForTesting == nil)

        // Read the peer, never the client fd: a closed fd number goes straight
        // back to the next socketpair in this parallel suite, so a probe on it
        // can succeed against another test's socket. EOF here is exact —
        // dropping the session instead leaves this read to expire on
        // SO_RCVTIMEO and return -1.
        let peer = blockingServer { () -> Int in
            var byte: UInt8 = 0
            return Darwin.read(serverFD, &byte, 1)
        }
        #expect(await peer.value == 0, "the descriptor was left open after disconnect")

        // BR-14's other half — that no reader ran — is not asserted: a started
        // reader reaches the same EOF, so the two are indistinguishable here.
    }

    @Test("an idle end of file reconnects without waiting for the heartbeat")
    func idleEOFReconnectsPromptly() async throws {
        let log = FactoryLog()
        let recorder = BackoffRecorder()
        let conn = DaemonConnection(connectionFactory: {
            let fd = try log.make()
            // Nothing on this path sets SO_NOSIGPIPE; a write to a closed peer
            // would kill the test process rather than fail a test.
            #expect(setNoSigPipe(fd))
            // Answer the first heartbeat so monitorConnection enters its 30s
            // sleep. Closing the peer before this would test a blocked
            // request instead, which is a different path.
            let serverFD = log.pairs.last!.serverFD
            #expect(setReceiveTimeout(serverFD, seconds: 60))
            // Each server closes its own descriptor, so the test never frees a
            // number another thread may still read.
            log.track(blockingServer {
                defer { Darwin.close(serverFD) }
                guard readLineSync(from: serverFD) != nil else { return }
                writeAll(#"{"type":"status","ok":true,"data":{"uptime_secs":1,"version":"0.0.1"}}"# + "\n", to: serverFD)
                _ = readLineSync(from: serverFD)
            })
            return fd
        }, heartbeatInterval: .seconds(30), backoffSleep: { try await recorder.sleep($0) })
        defer { conn.disconnect() }
        conn.connect()
        // `lastStatus`, not `log.count`: it proves the round trip completed, so
        // monitorConnection is in its 30s sleep.
        try #require(await waitUntil { conn.lastStatus != nil },
                     "the heartbeat never completed; the wait below proves nothing")

        // Headroom, not a derived bound. A session that ends in this window
        // parks in the recorder, so the recorder check catches it. The attempt
        // count catches a reconnect that skips the backoff. The 30 second stall
        // is a different failure, caught by the recorder check below.
        try await Task.sleep(for: .milliseconds(2500))
        #expect(log.count == 1, "a healthy connection must not reconnect")
        #expect(recorder.waits.isEmpty, "a healthy connection must not reach the backoff")

        // The monitor is now asleep. Shut the peer down and require a prompt
        // reconnect rather than a 30 second one. Pair 0's server still owns
        // the descriptor, so it closes it after its read sees the shutdown.
        shutdown(log.pairs[0].serverFD, SHUT_RDWR)
        // The loop reaches its backoff only once the session ends. The monitor
        // sleeps 30 s, so a wait recorded inside this 10 s bound means the end
        // of file was seen without waiting for the heartbeat.
        try #require(await waitUntil { recorder.waits == [.seconds(1)] },
                     "idle EOF did not reach the backoff: \(recorder.waits)")
        recorder.release()
        #expect(await waitUntil { log.count >= 2 }, "no attempt followed the backoff")

        conn.disconnect()
        await log.awaitServers()
    }

    @Test("a heartbeat failure on a live socket reconnects")
    func heartbeatFailureReconnects() async throws {
        let log = FactoryLog()
        // Every server this factory spawns parks until released, so a throw
        // cannot strand one on an untimed wait.
        let gates = GateBox()
        defer { gates.releaseAll() }
        let conn = DaemonConnection(connectionFactory: {
            let fd = try log.make()
            #expect(setNoSigPipe(fd))
            let serverFD = log.pairs.last!.serverFD
            #expect(setReceiveTimeout(serverFD, seconds: 60))
            // Held until the test has captured the session below. Without it
            // the reply lands, the monitor throws and the backoff tail closes
            // the session inside a few milliseconds — faster than waitUntil's
            // 10 ms poll, so `sessionForTesting` reads nil about half the time.
            let captured = DispatchSemaphore(value: 0)
            gates.append(captured)
            // Valid JSON of the wrong shape: no `type`, so it reaches the
            // waiter, the decode fails and monitorConnection throws. The
            // second read holds the peer OPEN afterwards, which is what makes
            // this pin BR-13: closing here instead would EOF the reader, and
            // the reconnect would happen whether or not the decode failure was
            // handled at all. Holding it open also means the monitor exits
            // first on a live session, so `cancelAll` is what frees the other
            // child and the backoff tail is what closes the session.
            _ = blockingServer {
                // The server owns serverFD, so the test cannot free the number
                // back to the next socketpair while this thread is in a read.
                defer { Darwin.close(serverFD) }
                guard readLineSync(from: serverFD) != nil else { return }
                captured.wait()
                writeAll(#"{"unexpected":"shape"}"# + "\n", to: serverFD)
                _ = readLineSync(from: serverFD)   // park, keeping the peer open
            }
            return fd
        }, heartbeatInterval: .seconds(30))
        conn.connect()
        await waitUntil { conn.sessionForTesting != nil }
        let first = conn.sessionForTesting
        #expect(first != nil, "never observed a live session to watch")
        gates.releaseAll()   // now let the malformed reply through

        // Neither a second heartbeat nor the server's receive timeout can
        // land inside this wait, so only a handled decode failure reconnects.
        await waitUntil { log.count >= 2 }
        #expect(log.count >= 2, "heartbeat failure did not reconnect: \(log.count) attempts")

        // This session never EOFs on its own — its peer stays open — so
        // connect()'s backoff tail is the only thing that can close it.
        // `.finished` is reached only after Darwin.close(fd) runs, and unlike a
        // probe on the descriptor number it cannot be fooled by the kernel
        // handing that number to the next socketpair in this parallel suite.
        await waitUntil { first?.state == .finished }
        #expect(first?.state == .finished, "the previous session was never closed")

        conn.disconnect()
    }

    @Test("a cancelled reconnect does not tear down the next connection")
    func cancelledReconnectLeavesTheNextSessionAlone() async throws {
        let log = FactoryLog()
        let conn = DaemonConnection(connectionFactory: {
            let fd = try log.make()
            #expect(setNoSigPipe(fd))
            let serverFD = log.pairs.last!.serverFD
            #expect(setReceiveTimeout(serverFD, seconds: 60))
            _ = blockingServer {
                defer { Darwin.close(serverFD) }
                guard readLineSync(from: serverFD) != nil else { return }
                writeAll(#"{"type":"status","ok":true,"data":{"uptime_secs":1,"version":"0.0.1"}}"# + "\n", to: serverFD)
                _ = readLineSync(from: serverFD)   // park, keeping the peer open
            }
            return fd
        }, heartbeatInterval: .seconds(30))

        conn.connect()
        await waitUntil { conn.lastStatus != nil }

        // The cancelled task's error unwinds while the second connect() is
        // establishing. Without the guard in connect()'s backoff tail it runs
        // closeSocket() on the session the SECOND attempt just published,
        // tearing down a live connection and driving a third attempt.
        conn.disconnect()
        conn.connect()
        await waitUntil { conn.sessionForTesting != nil }
        try await Task.sleep(for: .milliseconds(500))

        #expect(log.count == 2, "a cancelled task drove an extra attempt: \(log.count)")
        #expect(conn.state == .connected)

        conn.disconnect()
    }

    @Test("a reconnect leaves the previous session finished")
    func reconnectFinishesPreviousSession() async throws {
        let log = FactoryLog()
        let conn = DaemonConnection(connectionFactory: {
            let fd = try log.make()
            #expect(setNoSigPipe(fd))
            return fd
        })
        conn.connect()
        await waitUntil { conn.sessionForTesting != nil }
        let first = conn.sessionForTesting
        #expect(first != nil)

        Darwin.close(log.pairs[0].serverFD)
        await waitUntil { first?.state == .finished && conn.sessionForTesting !== first }
        #expect(first?.state == .finished)
        #expect(conn.sessionForTesting !== first)

        conn.disconnect()
        log.closeServers(from: 1)
    }
}
