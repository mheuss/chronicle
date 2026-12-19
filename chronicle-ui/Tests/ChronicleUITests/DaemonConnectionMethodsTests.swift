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

    @Test("getScreenshot returns a hit when daemon finds the id")
    func getScreenshotFound() async throws {
        let pair = try SocketPairHelper.make()
        let conn = DaemonConnection(testingSocketFD: pair.clientFD)
        let serverFD = pair.serverFD

        let reply = """
        {"type":"get_screenshot","ok":true,"hit":{"id":42,"source":"screen","timestamp_ms":1700000001000,"app_name":"Safari","app_bundle_id":"com.apple.Safari","window_title":"Home","image_path":"/42.heif","snippet":"the quick brown fox","rank":0.0}}
        """
        let daemonTask = blockingServer {
            let reqBytes = readLineSync(from: serverFD)
            let req = reqBytes.flatMap { String(bytes: $0, encoding: .utf8) } ?? ""
            #expect(req.contains("\"type\":\"get_screenshot\""))
            #expect(req.contains("\"id\":42"))
            writeAll(reply + "\n", to: serverFD)
            Darwin.close(serverFD)
        }

        let hit = try await conn.getScreenshot(id: 42)
        _ = await daemonTask.value

        let unwrapped = try #require(hit)
        #expect(unwrapped.id == 42)
        #expect(unwrapped.appName == "Safari")
    }

    @Test("getScreenshot returns nil when daemon reports no hit")
    func getScreenshotNotFound() async throws {
        let pair = try SocketPairHelper.make()
        let conn = DaemonConnection(testingSocketFD: pair.clientFD)
        let serverFD = pair.serverFD

        let reply = #"{"type":"get_screenshot","ok":true,"hit":null}"#
        let daemonTask = blockingServer {
            respondToOneRequest(on: serverFD, with: reply)
            Darwin.close(serverFD)
        }

        let hit = try await conn.getScreenshot(id: 999)
        _ = await daemonTask.value

        #expect(hit == nil)
    }

    @Test("getScreenshot throws daemonError on an error reply")
    func getScreenshotErrorReplyThrows() async throws {
        let pair = try SocketPairHelper.make()
        let conn = DaemonConnection(testingSocketFD: pair.clientFD)
        let serverFD = pair.serverFD

        let reply = #"{"type":"error","ok":false,"code":"invalid_request","message":"get_screenshot failed: disk I/O error"}"#
        let daemonTask = blockingServer {
            respondToOneRequest(on: serverFD, with: reply)
            Darwin.close(serverFD)
        }

        do {
            let hit = try await conn.getScreenshot(id: 5)
            Issue.record("Expected daemonError, got \(String(describing: hit))")
        } catch IPCError.daemonError(let message, let code) {
            #expect(message == "get_screenshot failed: disk I/O error")
            #expect(code == .invalidRequest)
        } catch {
            Issue.record("Expected IPCError.daemonError, got \(error)")
        }
        _ = await daemonTask.value
    }

    @Test("getScreenshot throws malformedResponse on an error reply with no message")
    func getScreenshotMalformedErrorReplyThrows() async throws {
        let pair = try SocketPairHelper.make()
        let conn = DaemonConnection(testingSocketFD: pair.clientFD)
        let serverFD = pair.serverFD

        let reply = #"{"type":"error","ok":false}"#
        let daemonTask = blockingServer {
            respondToOneRequest(on: serverFD, with: reply)
            Darwin.close(serverFD)
        }

        do {
            let hit = try await conn.getScreenshot(id: 5)
            Issue.record("Expected malformedResponse, got \(String(describing: hit))")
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

    @Test("preparePlayback sends the id and start and decodes the playback")
    func preparePlaybackSendsIdAndStart() async throws {
        let pair = try SocketPairHelper.make()
        let conn = DaemonConnection(testingSocketFD: pair.clientFD)
        let serverFD = pair.serverFD

        let reply = """
        {"type":"prepare_playback","ok":true,"playback":{"path":"/c/3-1700000000000.wav","start_offset_ms":0,"duration_ms":30000}}
        """
        let daemonTask = blockingServer {
            let reqBytes = readLineSync(from: serverFD)
            let req = reqBytes.flatMap { String(bytes: $0, encoding: .utf8) } ?? ""
            #expect(req.contains("\"type\":\"prepare_playback\""))
            #expect(req.contains("\"id\":3"))
            #expect(req.contains("\"start_timestamp_ms\":1700000000000"))
            writeAll(reply + "\n", to: serverFD)
            Darwin.close(serverFD)
        }

        let playback = try await conn.preparePlayback(id: 3, startTimestampMs: 1_700_000_000_000)
        _ = await daemonTask.value

        let p = try #require(playback)
        #expect(p.path == "/c/3-1700000000000.wav")
        #expect(p.startOffsetMs == 0)
        #expect(p.durationMs == 30_000)
    }

    @Test("preparePlayback returns nil when the daemon reports no playback")
    func preparePlaybackReturnsNilWhenNoPlayback() async throws {
        let pair = try SocketPairHelper.make()
        let conn = DaemonConnection(testingSocketFD: pair.clientFD)
        let serverFD = pair.serverFD

        let reply = #"{"type":"prepare_playback","ok":true,"playback":null}"#
        let daemonTask = blockingServer {
            respondToOneRequest(on: serverFD, with: reply)
            Darwin.close(serverFD)
        }

        let playback = try await conn.preparePlayback(id: 3, startTimestampMs: 1)
        _ = await daemonTask.value

        #expect(playback == nil)
    }

    @Test("preparePlayback throws daemonError on an error reply")
    func preparePlaybackErrorReplyThrows() async throws {
        let pair = try SocketPairHelper.make()
        let conn = DaemonConnection(testingSocketFD: pair.clientFD)
        let serverFD = pair.serverFD

        let reply = #"{"type":"error","ok":false,"code":"invalid_request","message":"audio could not be prepared"}"#
        let daemonTask = blockingServer {
            respondToOneRequest(on: serverFD, with: reply)
            Darwin.close(serverFD)
        }

        do {
            let playback = try await conn.preparePlayback(id: 3, startTimestampMs: 1)
            Issue.record("Expected daemonError, got \(String(describing: playback))")
        } catch let error as IPCError {
            #expect(error == .daemonError("audio could not be prepared", code: .invalidRequest))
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
