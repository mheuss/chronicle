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
}
