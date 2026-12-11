import Testing
import Foundation
import Darwin
@testable import ChronicleUI

@Suite("DaemonConnection IPC gate", .timeLimit(.minutes(1)), .watchdog)
@MainActor
struct DaemonConnectionGateTests {

    @Test("testing init produces a connected DaemonConnection")
    func testingInitProducesConnected() async throws {
        let pair = try SocketPairHelper.make()
        defer {
            // serverFD owned by the test, clientFD owned by the session inside conn
            Darwin.close(pair.serverFD)
        }
        let conn = DaemonConnection(testingSocketFD: pair.clientFD)
        #expect(conn.state == .connected)
    }

    @Test("connection-loss errors are told apart from daemon replies")
    func isConnectionLossSplitsTheErrors() {
        #expect(IPCError.connectionClosed.isConnectionLoss)
        #expect(IPCError.notConnected.isConnectionLoss)
        #expect(IPCError.readFailed(errno: EIO).isConnectionLoss)
        #expect(IPCError.writeFailed(errno: EPIPE).isConnectionLoss)
        #expect(IPCError.replyTimedOut.isConnectionLoss)
        #expect(!IPCError.daemonError("invalid request", code: .invalidRequest).isConnectionLoss)
        #expect(!IPCError.malformedResponse("x").isConnectionLoss)
        #expect(!IPCError.invalidUTF8.isConnectionLoss)
        #expect(!IPCError.responseTooLarge.isConnectionLoss)
    }

    @Test("DaemonConnection sets SO_NOSIGPIPE on its socket")
    func socketHasNoSigPipeOption() throws {
        let pair = try SocketPairHelper.make()
        defer { Darwin.close(pair.serverFD) }
        let conn = DaemonConnection(testingSocketFD: pair.clientFD)

        var noSigPipeValue: Int32 = 0
        var optLen = socklen_t(MemoryLayout<Int32>.size)
        let result = getsockopt(
            pair.clientFD,
            SOL_SOCKET,
            SO_NOSIGPIPE,
            &noSigPipeValue,
            &optLen
        )
        #expect(result == 0, "getsockopt failed with errno \(errno)")
        #expect(noSigPipeValue != 0, "SO_NOSIGPIPE should be enabled on the IPC socket")
        // `conn` retained until end of scope so the fd stays open for getsockopt.
        _ = conn
    }

    @Test("a write that gets EPIPE fails as writeFailed, without a SIGPIPE crash")
    func brokenPipeDoesNotCrash() async throws {
        let pair = try SocketPairHelper.make()
        defer { Darwin.close(pair.serverFD) }
        // Every write gets EPIPE, and the reader sees no end of file.
        try #require(shutdown(pair.clientFD, SHUT_WR) == 0, "shutdown failed: errno \(errno)")
        let conn = DaemonConnection(testingSocketFD: pair.clientFD)

        do {
            _ = try await conn.requestStatus()
            Issue.record("Expected writeFailed(EPIPE)")
        } catch let error as IPCError {
            #expect(error == .writeFailed(errno: EPIPE), "got \(error)")
        }
    }

    @Test("readLine throws invalidUTF8 on bad bytes")
    func readLineThrowsOnInvalidUTF8() async throws {
        let pair = try SocketPairHelper.make()
        let conn = DaemonConnection(testingSocketFD: pair.clientFD)
        let serverFD = pair.serverFD

        // Fake daemon: read the request line, then write invalid UTF-8 + LF.
        // 0xFF and 0xFE are invalid as standalone UTF-8 leading bytes.
        let serverTask = blockingServer {
            // Before the guard: an early return would otherwise leave the
            // client with no response and no EOF, which stalls the run until the
            // watchdog ends it.
            defer { Darwin.close(serverFD) }
            guard readLineSync(from: serverFD) != nil else { return }
            writeAll([0xFF, 0xFE, 0x0A], to: serverFD)
        }

        do {
            _ = try await conn.requestStatus()
            Issue.record("Expected throw")
        } catch IPCError.invalidUTF8 {
            // expected
        } catch {
            Issue.record("Expected IPCError.invalidUTF8, got \(error)")
        }

        _ = await serverTask.value
    }

    @Test("sendRequest round-trip happy path")
    func sendRequestHappyPath() async throws {
        let pair = try SocketPairHelper.make()
        let conn = DaemonConnection(testingSocketFD: pair.clientFD)
        let serverFD = pair.serverFD

        let validResponse = #"{"type":"status","ok":true,"data":{"uptime_secs":42,"version":"0.1.0"}}"#
        let serverTask = blockingServer {
            respondToOneRequest(on: serverFD, with: validResponse)
            Darwin.close(serverFD)
        }

        let response = try await conn.requestStatus()
        #expect(response.type == "status")
        #expect(response.ok)
        #expect(response.data.uptimeSecs == 42)
        #expect(response.data.version == "0.1.0")

        _ = await serverTask.value
    }

    @Test("sendRequest wraps decode failures in IPCError.malformedResponse")
    func sendRequestWrapsMalformedResponse() async throws {
        let pair = try SocketPairHelper.make()
        let conn = DaemonConnection(testingSocketFD: pair.clientFD)
        let serverFD = pair.serverFD

        // Valid JSON with no `type` key, so the envelope check passes it
        // through and the StatusResponse decode fails.
        let badResponse = #"{"unexpected":"shape"}"#
        let serverTask = blockingServer {
            respondToOneRequest(on: serverFD, with: badResponse)
            Darwin.close(serverFD)
        }

        do {
            _ = try await conn.requestStatus()
            Issue.record("Expected throw")
        } catch IPCError.malformedResponse(let detail) {
            #expect(!detail.isEmpty)
        } catch {
            Issue.record("Expected IPCError.malformedResponse, got \(error)")
        }

        _ = await serverTask.value
    }

    @Test("sendRequest surfaces daemon-side errors as IPCError.daemonError")
    func sendRequestPropagatesDaemonError() async throws {
        let pair = try SocketPairHelper.make()
        let conn = DaemonConnection(testingSocketFD: pair.clientFD)
        let serverFD = pair.serverFD

        // Valid ErrorResponse JSON. sendRequest must route this through
        // IPCError.daemonError, not wrap it in malformedResponse.
        // No `code` key: a daemon predating the field must still decode, which
        // is why `ErrorResponse.code` is Optional.
        let errorResponse = #"{"type":"error","ok":false,"message":"internal failure"}"#
        let serverTask = blockingServer {
            respondToOneRequest(on: serverFD, with: errorResponse)
            Darwin.close(serverFD)
        }

        do {
            _ = try await conn.requestStatus()
            Issue.record("Expected throw")
        } catch IPCError.daemonError(let message, let code) {
            #expect(message == "internal failure")
            #expect(code == nil, "no code key means no code, not a decode failure")
        } catch {
            Issue.record("Expected IPCError.daemonError, got \(error)")
        }

        _ = await serverTask.value
    }

    @Test("two concurrent requestStatus calls are serialized FIFO")
    func concurrentRequestsAreSerialized() async throws {
        let pair = try SocketPairHelper.make()
        let conn = DaemonConnection(testingSocketFD: pair.clientFD)
        let serverFD = pair.serverFD

        // Server fd is non-blocking so the probe step can detect "no data"
        // immediately rather than blocking forever.
        #expect(setNonBlocking(serverFD))

        let r1 = #"{"type":"status","ok":true,"data":{"uptime_secs":1,"version":"0.0.1"}}"#
        let r2 = #"{"type":"status","ok":true,"data":{"uptime_secs":2,"version":"0.0.2"}}"#

        // Server task returns true if it observed early request-2 bytes
        // (i.e., FIFO is broken). Returns false under correct FIFO behavior.
        // Stays detached: this probe sets the fd non-blocking and waits with
        // Task.sleep, so it never parks a cooperative thread the way the
        // blocking servers do.
        let serverTask: Task<Bool, Never> = Task.detached {
            // 1. Read first request line, busy-looping on EAGAIN.
            var byte: UInt8 = 0
            while true {
                let n = Darwin.read(serverFD, &byte, 1)
                if n == 1 {
                    if byte == 0x0A { break }
                } else if n < 0 && errno == EAGAIN {
                    try? await Task.sleep(for: .milliseconds(1))
                } else {
                    Issue.record("unexpected read error in step 1: n=\(n) errno=\(errno)")
                    Darwin.close(serverFD)
                    return true  // force the FIFO assertion to fail loudly
                }
            }

            // 2. Sleep 50ms. Under broken FIFO, this is enough time for
            //    caller B's task to write its request to the socket.
            //    Under correct FIFO, caller B is suspended awaiting caller A.
            try? await Task.sleep(for: .milliseconds(50))

            // 3. Probe: are there any bytes queued from request 2?
            var probe = [UInt8](repeating: 0, count: 256)
            let bytesProbed = probe.withUnsafeMutableBufferPointer { buf in
                Darwin.read(serverFD, buf.baseAddress, buf.count)
            }
            let sawEarlySecondRequest = bytesProbed > 0

            // 4. Send response 1 (lets caller A's task return; caller B's
            //    task is now allowed to start its own write).
            writeAll(r1 + "\n", to: serverFD)

            // 5. Read second request line. (If FIFO is broken, the probe in
            //    step 3 may have already consumed all of request 2; in that
            //    case the test will fail at the assertion below regardless,
            //    so we don't need to recover those bytes.)
            if !sawEarlySecondRequest {
                while true {
                    let n = Darwin.read(serverFD, &byte, 1)
                    if n == 1 {
                        if byte == 0x0A { break }
                    } else if n < 0 && errno == EAGAIN {
                        try? await Task.sleep(for: .milliseconds(1))
                    } else {
                        break
                    }
                }
            }

            // 6. Send response 2.
            writeAll(r2 + "\n", to: serverFD)
            Darwin.close(serverFD)
            return sawEarlySecondRequest
        }

        async let resp1 = conn.requestStatus()
        async let resp2 = conn.requestStatus()
        let (got1, got2) = try await (resp1, resp2)
        let sawEarly = await serverTask.value

        #expect(!sawEarly,
                "FIFO broken: request 2 bytes arrived at server before response 1 was sent")

        // Deliberately order-agnostic. `async let` starts child tasks but does
        // NOT order them, so which caller reaches the send path first is a
        // scheduling detail — asserting got1 is response 1 was a race that
        // failed under host load (green in isolation, red in the full suite).
        // The property that actually matters is that both replies arrive,
        // exactly once each, each internally consistent. Pairing uptime with
        // version also makes this stricter than the old assertion, which never
        // checked version and so could not have caught field-level cross-talk.
        let delivered = Set([
            "\(got1.data.uptimeSecs):\(got1.data.version)",
            "\(got2.data.uptimeSecs):\(got2.data.version)",
        ])
        #expect(delivered == ["1:0.0.1", "2:0.0.2"],
                "both responses delivered intact, no duplication or cross-talk")
    }

    @Test("queued request after disconnect throws notConnected")
    func queuedRequestAfterDisconnectThrowsNotConnected() async throws {
        let pair = try SocketPairHelper.make()
        let conn = DaemonConnection(testingSocketFD: pair.clientFD)
        let serverFD = pair.serverFD

        // Fake daemon never replies — first request will hang in readLine.
        // We enqueue a second request behind it, close the server peer to
        // unblock the first task's read with EOF, then disconnect, and
        // assert the second one throws notConnected, because the session it
        // captured is no longer the connection's.

        let firstTask = Task { try await conn.requestStatus() }
        // Give the first request enough time to take the queue head and start
        // its write+read. 50ms is plenty for a local socketpair.
        try await Task.sleep(for: .milliseconds(50))

        let secondTask = Task { try await conn.requestStatus() }
        try await Task.sleep(for: .milliseconds(50))

        // Close the server peer FIRST. This sends EOF to the client, so the
        // first task's blocking Darwin.read returns 0 → IPCError.connectionClosed
        // is raised. This guarantees firstTask completes and unblocks the
        // chain wrapper that secondTask awaits on.
        Darwin.close(serverFD)

        // Now disconnect. closeSocket() drops the session. By the time
        // secondTask resumes from `await prev?.value`, the session it captured
        // is no longer the connection's → throws notConnected.
        conn.disconnect()

        do {
            _ = try await secondTask.value
            Issue.record("Expected throw — the session should have been replaced")
        } catch IPCError.notConnected {
            // expected
        } catch {
            Issue.record("Expected IPCError.notConnected, got \(error)")
        }

        // First task surfaces as connectionClosed (EOF from server close) or
        // notConnected (if disconnect won the race). We don't assert which —
        // only that it doesn't hang forever, which is now guaranteed because
        // the server peer is closed before we await.
        _ = try? await firstTask.value
    }
}
