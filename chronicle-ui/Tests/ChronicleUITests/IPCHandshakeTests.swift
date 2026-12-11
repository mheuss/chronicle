import Darwin
import Foundation
import Testing

@testable import ChronicleUI

@Suite("IPC handshake", .timeLimit(.minutes(1)), .watchdog)
struct IPCHandshakeTests {

    @Test("a hello value's debug text excludes the secret")
    func helloRequestRedactsTheSecret() {
        let shown = String(reflecting: DaemonConnection.HelloRequest(secret: "topsecret"))
        #expect(!shown.contains("topsecret"))
    }

    @Test("a hello value excludes the secret under describing and interpolation")
    func helloRequestRedactsUnderDescribingAndInterpolation() {
        let hello = DaemonConnection.HelloRequest(secret: "topsecret")
        #expect(!String(describing: hello).contains("topsecret"))
        #expect(!"\(hello)".contains("topsecret"))
    }

    @Test("the secret path honors CHRONICLE_DATA_DIR")
    func secretPathHonorsDataDirOverride() throws {
        let root = try #require(
            try DataRoot.resolve(
                environment: ["CHRONICLE_DATA_DIR": "/tmp/chr-test"],
                containerURL: { _ in nil }
            ).get())
        #expect(root.appendingPathComponent(DataRoot.secretName).path == "/tmp/chr-test/ipc.secret")
    }

    @Test("a matching ack completes the handshake")
    func handshakeAcceptsValidAck() async throws {
        let (client, server) = try SocketPairHelper.make()
        _ = setNoSigPipe(client)  // production sets this in connectToDaemonSocket before the hello
        defer {
            Darwin.close(client)
            Darwin.close(server)
        }
        let serverTask = blockingServer {
            _ = readLineSync(from: server)  // the hello
            writeAll("{\"type\":\"hello\",\"ok\":true}\n", to: server)
        }
        try DaemonConnection.performHandshake(fd: client, secret: "s", deadline: .seconds(2))
        await serverTask.value
    }

    @Test("an invalid_request reply fails the handshake (new UI, old daemon)")
    func handshakeFailsOnInvalidRequestReply() async throws {
        let (client, server) = try SocketPairHelper.make()
        _ = setNoSigPipe(client)
        defer {
            Darwin.close(client)
            Darwin.close(server)
        }
        let serverTask = blockingServer {
            _ = readLineSync(from: server)
            writeAll("{\"type\":\"error\",\"code\":\"invalid_request\",\"message\":\"x\"}\n", to: server)
        }
        #expect(throws: (any Error).self) {
            try DaemonConnection.performHandshake(fd: client, secret: "s", deadline: .seconds(2))
        }
        await serverTask.value
    }

    @Test("a peer that closes fails the handshake")
    func handshakeFailsOnClosedConnection() throws {
        let (client, server) = try SocketPairHelper.make()
        _ = setNoSigPipe(client)  // a write to the closed peer returns EPIPE, not a signal
        defer { Darwin.close(client) }
        Darwin.close(server)  // peer gone before any ack
        #expect(throws: (any Error).self) {
            try DaemonConnection.performHandshake(fd: client, secret: "s", deadline: .seconds(2))
        }
    }

    @Test("a peer that never answers fails on the deadline")
    func handshakeTimesOutWhenPeerNeverAnswers() async throws {
        let (client, server) = try SocketPairHelper.make()
        _ = setNoSigPipe(client)
        // The server reads the hello and never replies, so its task ends on its own.
        let serverTask = blockingServer { _ = readLineSync(from: server) }
        let start = ContinuousClock.now
        do {
            try DaemonConnection.performHandshake(fd: client, secret: "s", deadline: .milliseconds(200))
            Issue.record("expected a timeout, got no throw")
        } catch IPCError.connectionFailed(let e) where e == ETIMEDOUT {
            #expect(ContinuousClock.now - start < .seconds(1), "fails on the deadline, not a long block")
        } catch {
            Issue.record("expected a timeout, got \(error)")
        }
        await serverTask.value  // await before closing, so no thread reads a closed fd
        Darwin.close(client)
        Darwin.close(server)
    }

    @Test("connectAndHandshake sends the hello first and returns an fd that serves a request")
    func connectAndHandshakeConnectsAndServesARequest() async throws {
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let socketPath = dir.appendingPathComponent("ipc.sock").path
        let secretPath = dir.appendingPathComponent("ipc.secret").path
        try "s\n".write(toFile: secretPath, atomically: true, encoding: .utf8)

        let listener = try #require(makeUnixListener(at: socketPath))
        defer { Darwin.close(listener) }

        let serverTask = blockingServer { () -> (hello: [UInt8]?, request: [UInt8]?) in
            let accepted = acceptOne(listener)
            guard accepted >= 0 else { return (nil, nil) }
            defer { Darwin.close(accepted) }
            let hello = readLineSync(from: accepted)
            _ = writeAll("{\"type\":\"hello\",\"ok\":true}\n", to: accepted)
            let request = readLineSync(from: accepted)
            _ = writeAll("{\"type\":\"status\",\"ok\":true}\n", to: accepted)
            return (hello, request)
        }

        let fd = try DaemonConnection.connectAndHandshake(
            socketPath: socketPath, secretPath: secretPath)
        defer { Darwin.close(fd) }
        #expect(writeAll("{\"type\":\"status\"}\n", to: fd))
        let reply = readLineSync(from: fd)

        let (hello, request) = await serverTask.value
        let helloStr = String(decoding: hello ?? [], as: UTF8.self)
        #expect(helloStr.contains("\"type\":\"hello\""), "the hello is the first line the server receives")
        #expect(helloStr.contains("\"secret\":\"s\""))
        #expect(
            String(decoding: request ?? [], as: UTF8.self).contains("\"type\":\"status\""),
            "the returned fd carries a later request")
        #expect(
            String(decoding: reply ?? [], as: UTF8.self).contains("\"type\":\"status\""),
            "and the reply comes back")
    }

    @Test("a missing secret file fails the connect and the peer sees the close")
    func connectAndHandshakeFailsOnMissingSecret() async throws {
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let socketPath = dir.appendingPathComponent("ipc.sock").path
        let secretPath = dir.appendingPathComponent("ipc.secret").path  // never created

        let listener = try #require(makeUnixListener(at: socketPath))
        defer { Darwin.close(listener) }

        let serverTask = blockingServer { () -> Bool in
            let accepted = acceptOne(listener)
            guard accepted >= 0 else { return false }
            defer { Darwin.close(accepted) }
            // The client reads no secret, so it closes without a hello: EOF.
            return readLineSync(from: accepted) == nil
        }

        #expect(throws: (any Error).self) {
            _ = try DaemonConnection.connectAndHandshake(
                socketPath: socketPath, secretPath: secretPath)
        }
        #expect(await serverTask.value, "the peer sees the connection close with no hello")
    }
}
