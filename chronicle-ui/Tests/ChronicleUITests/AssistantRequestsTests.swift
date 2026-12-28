#if CHRONICLE_ASSISTANTS
import Testing
import Foundation
import Darwin
@testable import ChronicleUI

@Suite("Assistant requests", .timeLimit(.minutes(1)), .watchdog)
@MainActor
struct AssistantRequestsTests {

    /// Sends one request through `call`, answers it with `reply`, and returns
    /// the request line the daemon side read.
    private func roundTrip<T: Sendable>(
        reply: String,
        _ call: (DaemonConnection) async throws -> T
    ) async throws -> (line: String, result: Result<T, Error>) {
        let pair = try SocketPairHelper.make()
        let conn = DaemonConnection(testingSocketFD: pair.clientFD)
        let serverFD = pair.serverFD
        let daemonTask = blockingServer { () -> String in
            let bytes = readLineSync(from: serverFD)
            let line = bytes.flatMap { String(bytes: $0, encoding: .utf8) } ?? ""
            writeAll(reply + "\n", to: serverFD)
            Darwin.close(serverFD)
            return line
        }
        let result: Result<T, Error>
        do {
            result = .success(try await call(conn))
        } catch {
            result = .failure(error)
        }
        let line = await daemonTask.value
        return (line, result)
    }

    private func object(_ line: String) throws -> [String: Any] {
        let data = Data(line.utf8)
        return try #require(try JSONSerialization.jsonObject(with: data) as? [String: Any])
    }

    @Test("add sends the name and limits and decodes the token's reply")
    func addSendsNameAndLimitsAndDecodesTheToken() async throws {
        let (line, result) = try await roundTrip(
            reply: #"{"type":"assistant_add","ok":true,"id":5,"token":"chra_x","socket_path_too_long":true}"#
        ) { try await $0.assistantAdd(name: "Claude", limits: .defaults) }
        #expect(line.contains(#""type":"assistant_add""#))
        #expect(line.contains(#""name":"Claude""#))
        #expect(line.contains(#""max_age_days":null"#))
        let reply = try result.get()
        #expect(reply.id == 5)
        #expect(reply.socketPathTooLong ?? false)
    }

    @Test("a malformed add reply's error holds no token text")
    func malformedAddReplyErrorHoldsNoToken() async throws {
        let (_, result) = try await roundTrip(
            reply: #"{"type":"assistant_add","ok":true,"id":"five","token":"chra_SECRETVALUE"}"#
        ) { try await $0.assistantAdd(name: "Claude", limits: .defaults) }
        guard case .failure(let error) = result else {
            Issue.record("a malformed reply decoded")
            return
        }
        expectNoSecret(in: error)
        #expect(error as? IPCError == .malformedResponse(DaemonConnection.unreadableAddReply))
    }

    @Test("the secret check catches a planted leak")
    func secretCheckCatchesAPlantedLeak() {
        struct Leaky: Error, CustomStringConvertible {
            var description: String { "token chra_SECRETVALUE" }
        }
        struct LeakyLocalized: LocalizedError {
            var errorDescription: String? { "token chra_SECRETVALUE" }
        }
        withKnownIssue { expectNoSecret(in: Leaky()) }
        withKnownIssue { expectNoSecret(in: LeakyLocalized()) }
    }

    private func expectNoSecret(in error: any Error) {
        #expect(!String(describing: error).contains("SECRETVALUE"))
        #expect(!error.localizedDescription.contains("SECRETVALUE"))
    }

    @Test("list decodes the socket state")
    func listDecodesSocketState() async throws {
        let (line, result) = try await roundTrip(
            reply: #"{"type":"assistant_list","ok":true,"assistants":[],"socket_open":false}"#
        ) { try await $0.assistantList() }
        #expect(line.contains(#""type":"assistant_list""#))
        let open = try #require(try result.get().socketOpen)
        #expect(!open)
    }

    @Test("change sends the id and the limits")
    func changeSendsIdAndLimits() async throws {
        let limits = AssistantLimits(maxAgeDays: 30, screen: true, audio: false, allowLocked: false)
        let (line, result) = try await roundTrip(
            reply: #"{"type":"assistant_change","ok":true,"limits":{"max_age_days":30,"screen":true,"audio":false,"allow_locked":false}}"#
        ) { try await $0.assistantChange(id: 3, limits: limits) }
        let sent = try object(line)
        #expect(sent["type"] as? String == "assistant_change")
        #expect(sent["id"] as? Int == 3)
        let sentLimits = try #require(sent["limits"] as? [String: Any])
        #expect(sentLimits["max_age_days"] as? Int == 30)
        #expect(try result.get().limits == limits)
    }

    @Test("renew sends the id")
    func renewSendsId() async throws {
        let (line, result) = try await roundTrip(
            reply: #"{"type":"assistant_renew","ok":true,"expires_at_ms":42}"#
        ) { try await $0.assistantRenew(id: 4) }
        let sent = try object(line)
        #expect(sent["type"] as? String == "assistant_renew")
        #expect(sent["id"] as? Int == 4)
        #expect(try result.get().expiresAtMs == 42)
    }

    @Test("remove sends the id")
    func removeSendsId() async throws {
        let (line, result) = try await roundTrip(
            reply: #"{"type":"assistant_remove","ok":true}"#
        ) { try await $0.assistantRemove(id: 6) }
        let sent = try object(line)
        #expect(sent["type"] as? String == "assistant_remove")
        #expect(sent["id"] as? Int == 6)
        #expect(try result.get().ok)
    }

    @Test("reads sends the filter, the cursor and the limit")
    func readsSendsFilterCursorAndLimit() async throws {
        let (line, result) = try await roundTrip(
            reply: #"{"type":"assistant_reads","ok":true,"entries":[{"id":9,"assistant_id":3,"at_ms":8,"tool":"search","query":"plan","result_count":2,"from_ms":1,"to_ms":7,"tokens":100}]}"#
        ) { try await $0.assistantReads(id: 3, before: ReadCursor(atMs: 10, id: 2), limit: 50) }
        let sent = try object(line)
        #expect(sent["type"] as? String == "assistant_reads")
        #expect(sent["id"] as? Int == 3)
        #expect(sent["limit"] as? Int == 50)
        let before = try #require(sent["before"] as? [String: Any])
        #expect(before["at_ms"] as? Int == 10)
        #expect(before["id"] as? Int == 2)
        let entry = try #require(try result.get().entries.first)
        #expect(entry.assistantId == 3)
        #expect(entry.query == "plan")
    }

    @Test("reads leaves out a missing filter and cursor")
    func readsLeavesOutAMissingFilterAndCursor() async throws {
        let (line, _) = try await roundTrip(
            reply: #"{"type":"assistant_reads","ok":true,"entries":[]}"#
        ) { try await $0.assistantReads(id: nil, before: nil, limit: 50) }
        #expect(!line.contains(#""id""#))
        #expect(!line.contains(#""before""#))
    }

    @Test("a daemon error carries the assistant code")
    func daemonErrorCarriesTheAssistantCode() async throws {
        let (_, result) = try await roundTrip(
            reply: #"{"type":"error","ok":false,"code":"name_taken","message":"taken"}"#
        ) { try await $0.assistantAdd(name: "Claude", limits: .defaults) }
        guard case .failure(let error) = result else {
            Issue.record("an error reply decoded as a success")
            return
        }
        #expect(error as? IPCError == .daemonError("taken", code: .nameTaken))
    }
}
#endif
