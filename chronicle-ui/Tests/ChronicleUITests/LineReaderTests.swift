import Darwin
import Testing
@testable import ChronicleUI

@Suite("Reply line reader", .watchdog)
struct LineReaderTests {
    /// Reads until `count` lines have come, from a peer that writes `parts` in
    /// order and then closes.
    private func lines(_ parts: [String], count: Int, max: Int = 64 * 1024) async throws -> [String] {
        let pair = try SocketPairHelper.make()
        defer { Darwin.close(pair.clientFD) }
        let writer = blockingServer {
            for part in parts { writeAll(part, to: pair.serverFD) }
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

    @Test func linesThatArriveTogetherAreAllKept() async throws {
        #expect(try await lines(["one\ntwo\n\nfour\n"], count: 4) == ["one", "two", "", "four"])
    }

    @Test func aLineSplitAcrossWritesIsJoined() async throws {
        #expect(try await lines(["ab", "c\nde", "f\n"], count: 2) == ["abc", "def"])
    }

    @Test func aLineLongerThanOneReadArrivesWhole() async throws {
        let long = String(repeating: "x", count: 300_000)
        #expect(try await lines([long + "\nend\n"], count: 2, max: 1024 * 1024) == [long, "end"])
    }

    @Test func aLineAtTheLimitIsReadAndOnePastItIsNot() async throws {
        let full = String(repeating: "x", count: 10)
        #expect(try await lines([full + "\n"], count: 1, max: 10) == [full])
        await #expect(throws: IPCError.responseTooLarge) { try await lines([full + "x\n"], count: 1, max: 10) }
        await #expect(throws: IPCError.responseTooLarge) { try await lines([full + "x"], count: 1, max: 10) }
    }

    @Test func aPartialLineAtTheEndIsAClosedConnection() async throws {
        await #expect(throws: IPCError.connectionClosed) { try await lines(["one\ntw"], count: 2) }
    }
}
