import Darwin
import Testing
@testable import ChronicleUI

@Suite("Reply line reader", .watchdog)
struct LineReaderTests {
    /// Reads until `count` lines have come, from a peer that writes `parts` in
    /// order and then closes. Each part waits until the last one has been read,
    /// so no two parts arrive in one read.
    private func lines(_ parts: [String], count: Int, max: Int = 64 * 1024) async throws -> [String] {
        let pair = try SocketPairHelper.make()
        defer { Darwin.close(pair.clientFD) }
        let writer = blockingServer {
            for (i, part) in parts.enumerated() {
                if i > 0 { Self.waitUntilRead(pair.clientFD) }
                writeAll(part, to: pair.serverFD)
            }
            Darwin.close(pair.serverFD)
        }
        let result = await Task { [fd = pair.clientFD] in
            try await blockingCall {
                let reader = LineReader(fd: fd, maxLength: max)
                return try (0..<count).map { _ in try reader.next() }
            }
        }.result
        _ = await writer.value
        return try result.get()
    }

    private static func waitUntilRead(_ fd: Int32) {
        var unread: Int32 = 1
        var size = socklen_t(MemoryLayout<Int32>.size)
        for _ in 0..<5_000 where unread > 0 {
            usleep(1_000)
            guard getsockopt(fd, SOL_SOCKET, SO_NREAD, &unread, &size) == 0 else { return }
        }
    }

    @Test func linesThatArriveTogetherAreAllKept() async throws {
        #expect(try await lines(["one\ntwo\n\nfour\n"], count: 4) == ["one", "two", "", "four"])
    }

    @Test func aLineSplitAcrossReadsIsJoined() async throws {
        #expect(try await lines(["ab", "c\nde", "f\n"], count: 2) == ["abc", "def"])
    }

    /// Far longer than one read, so characters of 3 bytes split too.
    @Test func aLineLongerThanOneReadArrivesWhole() async throws {
        let long = String(repeating: "€", count: 100_000)
        #expect(try await lines([long + "\nend\n"], count: 2, max: 1024 * 1024) == [long, "end"])
    }

    @Test func aLineAtTheLimitIsReadAndOnePastItIsNot() async throws {
        let full = String(repeating: "x", count: 10)
        #expect(try await lines([full + "\n"], count: 1, max: 10) == [full])
        #expect(try await lines([full, "\n"], count: 1, max: 10) == [full])
        await #expect(throws: IPCError.responseTooLarge) { try await lines([full + "x\n"], count: 1, max: 10) }
        await #expect(throws: IPCError.responseTooLarge) { try await lines([full + "x"], count: 1, max: 10) }
    }

    @Test func aPartialLineAtTheEndIsAClosedConnection() async throws {
        await #expect(throws: IPCError.connectionClosed) { try await lines(["one\ntw"], count: 2) }
    }
}
