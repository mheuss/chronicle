import Testing
import Foundation
import Darwin
@testable import ChronicleUI

@Suite("DaemonConnection new methods", .timeLimit(.minutes(1)), .watchdog)
@MainActor
struct DaemonConnectionMethodsTests {

    @Test("search request encodes correctly and decodes hits")
    func searchRoundTrip() async throws {
        let pair = try SocketPairHelper.make()
        let conn = DaemonConnection(testingSocketFD: pair.clientFD)
        let serverFD = pair.serverFD

        let reply = """
        {"type":"search","ok":true,"hits":[{"id":7,"source":"screen","timestamp_ms":1700000000000,"app_name":"X","app_bundle_id":null,"window_title":null,"image_path":"/x.heif","snippet":"hello","rank":-1.0}]}
        """
        let daemonTask = blockingServer {
            let reqBytes = readLineSync(from: serverFD)
            let req = reqBytes.flatMap { String(bytes: $0, encoding: .utf8) } ?? ""
            #expect(req.contains("\"type\":\"search\""))
            #expect(req.contains("\"query\":\"hello\""))
            #expect(req.contains("\"filter\":\"audio\""))
            writeAll(reply + "\n", to: serverFD)
            Darwin.close(serverFD)
        }

        let hits = try await conn.search("hello", limit: 50, offset: 0, filter: .audio)
        _ = await daemonTask.value

        #expect(hits.count == 1)
        #expect(hits[0].id == 7)
        #expect(hits[0].snippet == "hello")
    }

    @Test("setWhisperModel sends the variant and decodes the reply")
    func setWhisperModelRoundTrip() async throws {
        let pair = try SocketPairHelper.make()
        let conn = DaemonConnection(testingSocketFD: pair.clientFD)
        let serverFD = pair.serverFD

        let reply = """
        {"type":"set_whisper_model","ok":true,"status":{"state":"downloading","variant":"small","loaded_variant":null,"error":null,"download_bytes":0,"download_total_bytes":488000000,"models":[]}}
        """
        // Two requests, not one: an accepted switch triggers a status refresh
        // so the banner and Settings update without waiting for the next poll
        // tick. Answering both keeps the refresh on the tested path instead of
        // letting `try?` quietly swallow a closed socket.
        let statusReply = """
        {"type":"status","ok":true,"data":{"uptime_secs":1,"version":"t"}}
        """
        let daemonTask = blockingServer {
            let reqBytes = readLineSync(from: serverFD)
            let req = reqBytes.flatMap { String(bytes: $0, encoding: .utf8) } ?? ""
            #expect(req.contains("\"type\":\"set_whisper_model\""))
            #expect(req.contains("\"variant\":\"small\""))
            writeAll(reply + "\n", to: serverFD)
            // Assert what the SECOND request was, not just that one arrived —
            // otherwise an implementation that re-sent set_whisper_model
            // instead of refreshing status would pass.
            let refreshBytes = readLineSync(from: serverFD)
            let refresh = refreshBytes.flatMap { String(bytes: $0, encoding: .utf8) } ?? ""
            #expect(refresh.contains("\"type\":\"status\""), "an accepted switch refreshes status")
            writeAll(statusReply + "\n", to: serverFD)
            Darwin.close(serverFD)
        }

        let response = try await conn.setWhisperModel("small")
        _ = await daemonTask.value

        // The refresh has to actually land, or the banner waits a poll tick.
        #expect(conn.lastStatus?.data.uptimeSecs == 1, "the refreshed status was stored")
        #expect(response.ok)
        #expect(response.status.state == .downloading)
        #expect(response.status.variant == "small")
        #expect(response.status.downloadTotalBytes == 488_000_000)
    }

    @Test("setRetention sends days and confirmed, and the stored period reaches Status")
    func setRetentionRoundTrip() async throws {
        let pair = try SocketPairHelper.make()
        let conn = DaemonConnection(testingSocketFD: pair.clientFD)
        let serverFD = pair.serverFD

        let status = """
        {"type":"status","ok":true,"data":{"uptime_secs":1,"version":"t",\
        "storage":{"db_size_bytes":1,"total_disk_usage_bytes":2,"screenshot_count":3,\
        "audio_segment_count":4,"oldest_entry_ms":null,"retention":{"kind":"days","value":30}}}}
        """
        let reply = """
        {"type":"set_retention","ok":true,"retention":{"kind":"days","value":90},"needs_confirmation":null}
        """
        let daemonTask = blockingServer {
            respondToOneRequest(on: serverFD, with: status)
            let reqBytes = readLineSync(from: serverFD)
            let req = reqBytes.flatMap { String(bytes: $0, encoding: .utf8) } ?? ""
            #expect(req.contains("\"type\":\"set_retention\""))
            #expect(req.contains("\"days\":90"))
            #expect(req.contains("\"confirmed\":false"))
            writeAll(reply + "\n", to: serverFD)
            Darwin.close(serverFD)
        }

        _ = try await conn.requestStatus()
        #expect(conn.lastStatus?.data.storage?.retention == .days(30))
        let response = try await conn.setRetention(days: 90, confirmed: false)
        _ = await daemonTask.value

        #expect(response.ok)
        #expect(response.needsConfirmation == nil)
        #expect(conn.lastStatus?.data.storage?.retention == .days(90))
        #expect(conn.lastStatus?.data.storage?.screenshotCount == 3, "the rest of Status is kept")
        #expect(conn.lastStatus?.data.uptimeSecs == 1)
    }

    @Test("setRetention returns the counts when the daemon asks first")
    func setRetentionNeedsConfirmation() async throws {
        let pair = try SocketPairHelper.make()
        let conn = DaemonConnection(testingSocketFD: pair.clientFD)
        let serverFD = pair.serverFD

        let reply = """
        {"type":"set_retention","ok":false,"retention":{"kind":"days","value":30},\
        "needs_confirmation":{"screenshots":3,"audio_segments":1,"cutoff_ms":1700000000000}}
        """
        let status = """
        {"type":"status","ok":true,"data":{"uptime_secs":1,"version":"t",\
        "storage":{"db_size_bytes":1,"total_disk_usage_bytes":2,"screenshot_count":3,\
        "audio_segment_count":4,"oldest_entry_ms":null,"retention":{"kind":"days","value":30}}}}
        """
        let daemonTask = blockingServer {
            respondToOneRequest(on: serverFD, with: status)
            respondToOneRequest(on: serverFD, with: reply)
            Darwin.close(serverFD)
        }

        _ = try await conn.requestStatus()
        let response = try await conn.setRetention(days: 7, confirmed: false)
        _ = await daemonTask.value

        #expect(!response.ok)
        #expect(response.retention == .days(30))
        #expect(response.needsConfirmation
            == RetentionLoss(screenshots: 3, audioSegments: 1, cutoffMs: 1_700_000_000_000))
        #expect(conn.lastStatus?.data.storage?.retention == .days(30))
    }

    /// The session ends after the reply lands but before the caller resumes.
    @Test("a setRetention reply from an ended session leaves Status alone")
    func setRetentionReplyFromAnEndedSession() async throws {
        let pair = try SocketPairHelper.make()
        let conn = DaemonConnection(testingSocketFD: pair.clientFD)
        let serverFD = pair.serverFD

        let status = """
        {"type":"status","ok":true,"data":{"uptime_secs":1,"version":"t",\
        "storage":{"db_size_bytes":1,"total_disk_usage_bytes":2,"screenshot_count":3,\
        "audio_segment_count":4,"oldest_entry_ms":null,"retention":{"kind":"days","value":30}}}}
        """
        let reply = """
        {"type":"set_retention","ok":true,"retention":{"kind":"days","value":90},"needs_confirmation":null}
        """
        let sendReply = DispatchSemaphore(value: 0)
        let daemonTask = blockingServer {
            respondToOneRequest(on: serverFD, with: status)
            _ = readLineSync(from: serverFD)
            _ = sendReply.wait(timeout: .now() + 10)
            writeAll(reply + "\n", to: serverFD)
            Darwin.close(serverFD)
        }

        _ = try await conn.requestStatus()
        let session = try #require(conn.sessionForTesting)
        let change = Task { try await conn.setRetention(days: 90, confirmed: false) }
        try #require(await waitUntil { session.isAwaitingReply })
        // Stays on the main queue, so it runs before the caller resumes.
        // `Task.yield()` leaves the main actor and can lose that race.
        @MainActor func disconnectOnceDelivered() {
            guard session.isAwaitingReply else { return conn.disconnect() }
            DispatchQueue.main.async { disconnectOnceDelivered() }
        }
        disconnectOnceDelivered()
        sendReply.signal()

        let response = try await change.value
        _ = await daemonTask.value
        #expect(response.retention == .days(90), "the reply did arrive")
        #expect(conn.lastStatus?.data.storage?.retention == .days(30))
    }

    @Test("currentRetention reads only the current Status")
    func currentRetentionFollowsTheCurrentStatus() async throws {
        let pair = try SocketPairHelper.make()
        let conn = DaemonConnection(testingSocketFD: pair.clientFD)
        let serverFD = pair.serverFD
        let noStorage = #"{"type":"status","ok":true,"data":{"uptime_secs":1,"version":"t"}}"#
        let withStorage = #"{"type":"status","ok":true,"data":{"uptime_secs":1,"version":"t","storage":{"db_size_bytes":0,"total_disk_usage_bytes":0,"screenshot_count":0,"audio_segment_count":0,"oldest_entry_ms":null,"retention":{"kind":"days","value":30}}}}"#
        let daemonTask = blockingServer {
            respondToOneRequest(on: serverFD, with: noStorage)
            respondToOneRequest(on: serverFD, with: withStorage)
        }
        #expect(conn.currentRetention == nil, "no Status yet")
        _ = try await conn.requestStatus()
        #expect(conn.currentRetention == nil, "a Status with no storage block")
        _ = try await conn.requestStatus()
        #expect(conn.currentRetention == .days(30))
        _ = await daemonTask.value
        conn.disconnect()
        Darwin.close(serverFD)
        #expect(conn.lastStatus?.data.storage?.retention == .days(30), "the old Status is kept")
        #expect(conn.currentRetention == nil, "but it isn't current")
    }

    @Test("replacingRetention changes the period and nothing else")
    func replacingRetentionKeepsEveryOtherField() {
        func status(_ retention: Retention) -> StatusResponse {
            StatusResponse(
                type: "status", ok: true,
                data: StatusData(
                    uptimeSecs: 1, version: "v",
                    capture: CaptureStats(
                        state: "running", activeDisplays: 2, framesCaptured: 3,
                        framesDropped: 4, framesProcessed: 5, framesFailed: 6, paused: true),
                    ocr: OcrStats(enqueued: 7, dropped: 8),
                    audio: AudioStats(segmentsPersisted: 9, micState: .on),
                    storage: StorageStats(
                        dbSizeBytes: 10, totalDiskUsageBytes: 11, screenshotCount: 12,
                        audioSegmentCount: 13, oldestEntryMs: 14, retention: retention,
                        mediaServed: 15, mediaAbsent: 16),
                    transcription: TranscriptionStats(
                        state: .ready, variant: "small", loadedVariant: "base", error: "e",
                        downloadBytes: 17, downloadTotalBytes: 18, models: []),
                    permissions: Permissions(
                        screenRecording: .denied, screenRecordingCheckedAtMs: 19,
                        microphone: .authorized, microphoneCheckedAtMs: 20)))
        }
        // The types aren't Equatable. Their descriptions name every field.
        let changed = String(describing: status(.days(30)).replacingRetention(.days(90)))
        #expect(changed == String(describing: status(.days(90))))
        #expect(changed != String(describing: status(.days(30))), "the text shows the period")
    }

    @Test("getAudioSegment throws daemonError on an error reply")
    func getAudioSegmentErrorReplyThrows() async throws {
        let pair = try SocketPairHelper.make()
        let conn = DaemonConnection(testingSocketFD: pair.clientFD)
        let serverFD = pair.serverFD

        let reply = #"{"type":"error","ok":false,"code":"invalid_request","message":"get_audio_segment failed: disk I/O error"}"#
        let daemonTask = blockingServer {
            respondToOneRequest(on: serverFD, with: reply)
            Darwin.close(serverFD)
        }

        do {
            let segment = try await conn.getAudioSegment(id: 5)
            Issue.record("Expected daemonError, got \(String(describing: segment))")
        } catch IPCError.daemonError(let message, let code) {
            #expect(message == "get_audio_segment failed: disk I/O error")
            #expect(code == .invalidRequest)
        } catch {
            Issue.record("Expected IPCError.daemonError, got \(error)")
        }
        _ = await daemonTask.value
    }

    @Test("getAudioSegment throws malformedResponse on an error reply with no message")
    func getAudioSegmentMalformedErrorReplyThrows() async throws {
        let pair = try SocketPairHelper.make()
        let conn = DaemonConnection(testingSocketFD: pair.clientFD)
        let serverFD = pair.serverFD

        let reply = #"{"type":"error","ok":false}"#
        let daemonTask = blockingServer {
            respondToOneRequest(on: serverFD, with: reply)
            Darwin.close(serverFD)
        }

        do {
            let segment = try await conn.getAudioSegment(id: 5)
            Issue.record("Expected malformedResponse, got \(String(describing: segment))")
        } catch IPCError.malformedResponse {
        } catch {
            Issue.record("Expected IPCError.malformedResponse, got \(error)")
        }
        _ = await daemonTask.value
    }

    @Test("getAudioSegment sends the id and decodes the segment")
    func getAudioSegmentFound() async throws {
        let pair = try SocketPairHelper.make()
        let conn = DaemonConnection(testingSocketFD: pair.clientFD)
        let serverFD = pair.serverFD

        let reply = """
        {"type":"get_audio_segment","ok":true,"segment":{"id":3,"start_timestamp_ms":1700000000000,"end_timestamp_ms":1700000030000,"source":"system","transcript":"hello there","transcribed":true}}
        """
        let daemonTask = blockingServer {
            let reqBytes = readLineSync(from: serverFD)
            let req = reqBytes.flatMap { String(bytes: $0, encoding: .utf8) } ?? ""
            #expect(req.contains("\"type\":\"get_audio_segment\""))
            #expect(req.contains("\"id\":3"))
            writeAll(reply + "\n", to: serverFD)
            Darwin.close(serverFD)
        }

        let segment = try await conn.getAudioSegment(id: 3)
        _ = await daemonTask.value

        let seg = try #require(segment)
        #expect(seg.id == 3)
        #expect(seg.source == "system")
        #expect(seg.transcript == "hello there")
    }

    @Test("getAudioSegment returns nil when the daemon reports no segment")
    func getAudioSegmentNotFound() async throws {
        let pair = try SocketPairHelper.make()
        let conn = DaemonConnection(testingSocketFD: pair.clientFD)
        let serverFD = pair.serverFD

        let reply = #"{"type":"get_audio_segment","ok":true,"segment":null}"#
        let daemonTask = blockingServer {
            respondToOneRequest(on: serverFD, with: reply)
            Darwin.close(serverFD)
        }

        let segment = try await conn.getAudioSegment(id: 999)
        _ = await daemonTask.value

        #expect(segment == nil)
    }

    @Test("getAudioSegment against an old daemon throws a readable daemonError")
    func getAudioSegmentOldDaemonThrows() async throws {
        let pair = try SocketPairHelper.make()
        let conn = DaemonConnection(testingSocketFD: pair.clientFD)
        let serverFD = pair.serverFD

        let reply = #"{"type":"error","ok":false,"code":"invalid_request","message":"invalid request"}"#
        let daemonTask = blockingServer {
            respondToOneRequest(on: serverFD, with: reply)
            Darwin.close(serverFD)
        }

        do {
            let segment = try await conn.getAudioSegment(id: 3)
            Issue.record("Expected daemonError, got \(String(describing: segment))")
        } catch let error as IPCError {
            #expect(error == .daemonError("invalid request", code: .invalidRequest))
            #expect(error.errorDescription == "Daemon error: invalid request")
        }
        _ = await daemonTask.value
    }

    @Test("preparePlaybackRange sends from_ms and returns the whole reply")
    func preparePlaybackRangeSendsFromMs() async throws {
        let pair = try SocketPairHelper.make()
        let conn = DaemonConnection(testingSocketFD: pair.clientFD)
        let serverFD = pair.serverFD

        let reply = #"{"type":"prepare_playback_range","ok":true,"range":{"path":"/c/r-1.wav","from_ms":1700000000000,"to_ms":1700000060000},"run":{"start_ms":1699999000000,"end_ms":1700003600000},"stop":{"kind":"gap","resume_at_ms":1700007200000,"resume_found":true}}"#
        let daemonTask = blockingServer {
            let reqBytes = readLineSync(from: serverFD)
            let req = reqBytes.flatMap { String(bytes: $0, encoding: .utf8) } ?? ""
            #expect(req.contains("\"type\":\"prepare_playback_range\""))
            #expect(req.contains("\"from_ms\":1700000000000"))
            writeAll(reply + "\n", to: serverFD)
            Darwin.close(serverFD)
        }

        let result = try await conn.preparePlaybackRange(fromMs: 1_700_000_000_000)
        _ = await daemonTask.value

        #expect(result.range?.toMs == 1_700_000_060_000)
        #expect(result.run?.startMs == 1_699_999_000_000)
        #expect(result.stop?.kind == .gap)
    }

    @Test("preparePlaybackRange throws daemonError on an error reply")
    func preparePlaybackRangeErrorReplyThrows() async throws {
        let pair = try SocketPairHelper.make()
        let conn = DaemonConnection(testingSocketFD: pair.clientFD)
        let serverFD = pair.serverFD

        let reply = #"{"type":"error","ok":false,"code":"invalid_request","message":"audio could not be prepared"}"#
        let daemonTask = blockingServer {
            respondToOneRequest(on: serverFD, with: reply)
            Darwin.close(serverFD)
        }

        do {
            let result = try await conn.preparePlaybackRange(fromMs: 1)
            Issue.record("Expected daemonError, got \(String(describing: result))")
        } catch let error as IPCError {
            #expect(error == .daemonError("audio could not be prepared", code: .invalidRequest))
        }
        _ = await daemonTask.value
    }

    /// Runs `call` against a daemon that answers one request with `reply`, and
    /// returns the request it read.
    private func request<T: Sendable>(
        reply: String, _ call: @MainActor (DaemonConnection) async throws -> T
    ) async throws -> (sent: String, result: Result<T, any Error>) {
        let pair = try SocketPairHelper.make()
        let conn = DaemonConnection(testingSocketFD: pair.clientFD)
        let daemonTask = blockingServer {
            let sent = readLineSync(from: pair.serverFD).flatMap { String(bytes: $0, encoding: .utf8) } ?? ""
            writeAll(reply + "\n", to: pair.serverFD)
            Darwin.close(pair.serverFD)
            return sent
        }
        let result: Result<T, any Error>
        do { result = .success(try await call(conn)) } catch { result = .failure(error) }
        return (await daemonTask.value, result)
    }

    private static let emptyTimeline = #"{"type":"get_screen_timeline","ok":true,"timeline":{"complete_to_ms":2,"more":false,"displays":[],"runs":[],"previous_run_end_ms":null,"next_run_start_ms":9,"oldest_ms":null,"newest_ms":null}}"#

    private static func framesReply(count: Int, title: String) -> String {
        let frame = #"{"path":"/s/1.heif","media_offset_ms":0,"shown_from_ms":1,"shown_to_ms":2,"captured_at_ms":1,"screenshot_id":4,"app_name":"App","window_title":"\#(title)"}"#
        let frames = Array(repeating: frame, count: count).joined(separator: ",")
        return #"{"type":"get_frames","ok":true,"frames":[\#(frames)],"complete_to_ms":2,"more":false}"#
    }

    @Test func getScreenTimelineSendsItsRange() async throws {
        let plain = try await request(reply: Self.emptyTimeline) {
            try await $0.getScreenTimeline(fromMs: 1, toMs: 2, opening: false)
        }
        #expect(plain.sent.contains(#""type":"get_screen_timeline""#))
        #expect(plain.sent.contains(#""from_ms":1"#))
        #expect(plain.sent.contains(#""to_ms":2"#))
        #expect(!plain.sent.contains("opening"))
        #expect(try plain.result.get().nextRunStartMs == 9)
        let opening = try await request(reply: Self.emptyTimeline) {
            try await $0.getScreenTimeline(fromMs: 1, toMs: 2, opening: true)
        }
        #expect(opening.sent.contains(#""opening":true"#))
    }

    @Test func getFramesSendsDisplayRangeAndStep() async throws {
        let frames = try await request(reply: Self.framesReply(count: 1, title: "Title")) {
            try await $0.getFrames(displayId: "7", fromMs: 1, toMs: 2, stepMs: 500)
        }
        #expect(frames.sent.contains(#""type":"get_frames""#))
        #expect(frames.sent.contains(#""display_id":"7""#))
        #expect(frames.sent.contains(#""from_ms":1"#))
        #expect(frames.sent.contains(#""to_ms":2"#))
        #expect(frames.sent.contains(#""step_ms":500"#))
        #expect(try frames.result.get().frames.map(\.windowTitle) == ["Title"])
    }

    @Test func aFramesReplyOver64KBIsRead() async throws {
        let title = String(repeating: "t", count: 300)
        let reply = Self.framesReply(count: 600, title: title)
        #expect(reply.utf8.count > 200 * 1024)
        let page = try await request(reply: reply) {
            try await $0.getFrames(displayId: "7", fromMs: 1, toMs: 2, stepMs: 0)
        }
        #expect(try page.result.get().frames.count == 600)
    }

    @Test func aReplyOver1MBEndsTheSession() async throws {
        let reply = Self.framesReply(count: 1, title: String(repeating: "t", count: 1024 * 1024))
        var session: ConnectionSession?
        let page = try await request(reply: reply) {
            session = $0.sessionForTesting
            return try await $0.getFrames(displayId: "7", fromMs: 1, toMs: 2, stepMs: 0)
        }
        #expect(throws: IPCError.responseTooLarge) { try page.result.get() }
        let ended = try #require(session)
        #expect(await waitUntil { ended.state == .finished })
    }

    @Test func anOldDaemonsRefusalThrows() async throws {
        let refusal = #"{"type":"error","ok":false,"code":"invalid_request","message":"unknown request"}"#
        let timeline = try await request(reply: refusal) {
            try await $0.getScreenTimeline(fromMs: 1, toMs: 2, opening: false)
        }
        #expect(throws: IPCError.daemonError("unknown request", code: .invalidRequest)) { try timeline.result.get() }
        let frames = try await request(reply: refusal) {
            try await $0.getFrames(displayId: "7", fromMs: 1, toMs: 2, stepMs: 0)
        }
        #expect(throws: IPCError.daemonError("unknown request", code: .invalidRequest)) { try frames.result.get() }
    }

    @Test("pauseCapture returns true and triggers a status refresh")
    func pauseCaptureRoundTrip() async throws {
        let pair = try SocketPairHelper.make()
        let conn = DaemonConnection(testingSocketFD: pair.clientFD)
        let serverFD = pair.serverFD

        let pauseReply = #"{"type":"pause_capture","ok":true,"paused":true}"#
        let statusReply = #"{"type":"status","ok":true,"data":{"uptime_secs":1,"version":"0.1.0"}}"#

        let daemonTask = blockingServer {
            // First request: pause_capture
            let reqBytes = readLineSync(from: serverFD)
            let req = reqBytes.flatMap { String(bytes: $0, encoding: .utf8) } ?? ""
            #expect(req.contains("\"type\":\"pause_capture\""))
            writeAll(pauseReply + "\n", to: serverFD)

            // Second request: automatic status refresh
            respondToOneRequest(on: serverFD, with: statusReply)
            Darwin.close(serverFD)
        }

        let paused = try await conn.pauseCapture()
        _ = await daemonTask.value

        #expect(paused)
    }

    @Test("resumeCapture returns false when daemon confirms capture is running")
    func resumeCaptureRoundTrip() async throws {
        let pair = try SocketPairHelper.make()
        let conn = DaemonConnection(testingSocketFD: pair.clientFD)
        let serverFD = pair.serverFD

        let resumeReply = #"{"type":"resume_capture","ok":true,"paused":false}"#
        let statusReply = #"{"type":"status","ok":true,"data":{"uptime_secs":2,"version":"0.1.0"}}"#

        let daemonTask = blockingServer {
            // First request: resume_capture
            let reqBytes = readLineSync(from: serverFD)
            let req = reqBytes.flatMap { String(bytes: $0, encoding: .utf8) } ?? ""
            #expect(req.contains("\"type\":\"resume_capture\""))
            writeAll(resumeReply + "\n", to: serverFD)

            // Second request: automatic status refresh
            respondToOneRequest(on: serverFD, with: statusReply)
            Darwin.close(serverFD)
        }

        let paused = try await conn.resumeCapture()
        _ = await daemonTask.value

        #expect(!paused)
    }

    @Test("pauseCaptureReply returns a refusal and sends no status refresh")
    func pauseCaptureReplyCarriesARefusal() async throws {
        let pair = try SocketPairHelper.make()
        let requests = ReadCount()
        let server = scriptedServer(on: pair.serverFD) { _ in
            requests.bump()
            return #"{"type":"pause_capture","ok":false,"paused":false,"pending":true}"#
        }
        let conn = DaemonConnection(testingSocketFD: pair.clientFD)
        let reply = try await conn.pauseCaptureReply()
        #expect(!reply.ok)
        #expect(try #require(reply.pending))
        #expect(requests.count == 1)
        conn.disconnect()
        await server.value
    }

    @Test("resumeCaptureReply refreshes status when the daemon says ok")
    func resumeCaptureReplyRefreshesOnOk() async throws {
        let pair = try SocketPairHelper.make()
        let requests = ReadCount()
        let server = scriptedServer(on: pair.serverFD) { request in
            requests.bump()
            return request.contains("resume_capture")
                ? #"{"type":"resume_capture","ok":true,"paused":false}"#
                : #"{"type":"status","ok":true,"data":{"uptime_secs":1,"version":"v"}}"#
        }
        let conn = DaemonConnection(testingSocketFD: pair.clientFD)
        let reply = try await conn.resumeCaptureReply()
        #expect(reply.ok)
        #expect(!reply.paused)
        #expect(requests.count == 2)
        conn.disconnect()
        await server.value
    }

    @Test("setMicEnabled returns the full response, including pending")
    func setMicEnabledReturnsPendingResponse() async throws {
        let pair = try SocketPairHelper.make()
        let conn = DaemonConnection(testingSocketFD: pair.clientFD)
        let serverFD = pair.serverFD

        let reply = #"{"type":"set_mic_enabled","ok":false,"state":"off","pending":true}"#
        let daemonTask = blockingServer {
            let reqBytes = readLineSync(from: serverFD)
            let req = reqBytes.flatMap { String(bytes: $0, encoding: .utf8) } ?? ""
            #expect(req.contains("\"type\":\"set_mic_enabled\""))
            #expect(req.contains("\"enabled\":true"))
            writeAll(reply + "\n", to: serverFD)
            Darwin.close(serverFD)
        }

        let response = try await conn.setMicEnabled(true)
        _ = await daemonTask.value

        #expect(!response.ok)
        #expect(response.state == .off)
        let pending = response.pending ?? false
        #expect(pending)
    }
}
