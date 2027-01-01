import Testing
import Foundation
import Darwin
@testable import ChronicleUI

@Suite("IPC Protocol Codable Tests", .watchdog)
struct CodableTests {

    private func decodeStatus(_ json: String) throws -> StatusResponse {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try decoder.decode(StatusResponse.self, from: Data(json.utf8))
    }

    private func decodeRange(_ json: String) throws -> PreparePlaybackRangeResponse {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try decoder.decode(PreparePlaybackRangeResponse.self, from: Data(json.utf8))
    }

    @Test func aRangeReplyWithAudioDecodes() throws {
        let response = try decodeRange(#"{"type":"prepare_playback_range","ok":true,"range":{"path":"/c/r-1.wav","from_ms":1700000000000,"to_ms":1700000060000},"run":{"start_ms":1699999000000,"end_ms":1700003600000},"stop":null}"#)
        let range = try #require(response.range)
        #expect(range.path == "/c/r-1.wav")
        #expect(range.fromMs == 1_700_000_000_000)
        #expect(range.toMs == 1_700_000_060_000)
        #expect(response.run == PlaybackRun(startMs: 1_699_999_000_000, endMs: 1_700_003_600_000))
        #expect(response.stop == nil)
    }

    @Test func aRangeReplyWithOnlyAGapStopDecodes() throws {
        let response = try decodeRange(#"{"type":"prepare_playback_range","ok":true,"range":null,"run":null,"stop":{"kind":"gap","resume_at_ms":1700007200000,"resume_found":true}}"#)
        #expect(response.range == nil)
        #expect(response.run == nil)
        #expect(response.stop == PlaybackStop(kind: .gap, resumeAtMs: 1_700_007_200_000, resumeFound: true))
    }

    @Test func silenceAndEndStopsDecode() throws {
        let silence = try decodeRange(#"{"type":"prepare_playback_range","ok":true,"range":null,"run":{"start_ms":1,"end_ms":2},"stop":{"kind":"silence","resume_at_ms":600000,"resume_found":false}}"#)
        #expect(silence.stop == PlaybackStop(kind: .silence, resumeAtMs: 600_000, resumeFound: false))
        let end = try decodeRange(#"{"type":"prepare_playback_range","ok":true,"range":null,"run":null,"stop":{"kind":"end","resume_at_ms":null,"resume_found":false}}"#)
        #expect(end.stop == PlaybackStop(kind: .end, resumeAtMs: nil, resumeFound: false))
    }

    private func decode<T: Decodable>(_ type: T.Type, _ json: String) throws -> T {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try decoder.decode(type, from: Data(json.utf8))
    }

    @Test func aRangesSegmentsAreOptional() throws {
        let with = try decode(PlaybackRange.self, #"{"path":"/c/r.wav","from_ms":1,"to_ms":2,"segments":[{"id":4,"start_ms":0,"end_ms":3,"source":"mic"}]}"#)
        #expect(with.segments == [PlaybackSegment(id: 4, startMs: 0, endMs: 3, source: "mic")])
        let without = try decode(PlaybackRange.self, #"{"path":"/c/r.wav","from_ms":1,"to_ms":2}"#)
        #expect(without.segments == nil)
    }

    @Test func aSearchHitsDisplayIsOptional() throws {
        let start = #"{"id":1,"source":"screen","timestamp_ms":5,"snippet":"","rank":0"#
        #expect(try decode(SearchHit.self, start + #","display_id":"7"}"#).displayId == "7")
        #expect(try decode(SearchHit.self, start + "}").displayId == nil)
    }

    @Test func aScreenTimelineReplyDecodes() throws {
        let reply = try decode(GetScreenTimelineResponse.self, #"{"type":"get_screen_timeline","ok":true,"timeline":{"complete_to_ms":50,"more":true,"displays":[{"display_id":"7","recorded":[{"from_ms":1,"to_ms":20}],"breaks":[{"start_ms":20,"end_ms":null,"reasons":[{"from_ms":20,"to_ms":30,"reason":"paused"},{"from_ms":30,"to_ms":40,"reason":"a_new_one"},{"from_ms":40,"to_ms":50,"reason":null}]}],"newest_picture_ms":18}],"runs":[{"from_ms":1,"to_ms":20}],"previous_run_end_ms":null,"next_run_start_ms":60,"oldest_ms":0,"newest_ms":90}}"#)
        let gap = ScreenTimeline.Break(startMs: 20, endMs: nil, reasons: [
            .init(fromMs: 20, toMs: 30, reason: "paused"),
            .init(fromMs: 30, toMs: 40, reason: "a_new_one"),
            .init(fromMs: 40, toMs: 50, reason: nil),
        ])
        #expect(reply.timeline == ScreenTimeline(
            completeToMs: 50, more: true,
            displays: [.init(displayId: "7", recorded: [ClockRange(fromMs: 1, toMs: 20)], breaks: [gap], newestPictureMs: 18)],
            runs: [ClockRange(fromMs: 1, toMs: 20)], previousRunEndMs: nil, nextRunStartMs: 60, oldestMs: 0, newestMs: 90))
    }

    @Test func anEmptyStoresTimelineDecodes() throws {
        let reply = try decode(GetScreenTimelineResponse.self, #"{"type":"get_screen_timeline","ok":true,"timeline":{"complete_to_ms":50,"more":false,"displays":[],"runs":[],"previous_run_end_ms":null,"next_run_start_ms":null,"oldest_ms":null,"newest_ms":null}}"#)
        #expect(reply.timeline.displays.isEmpty)
        #expect(reply.timeline.oldestMs == nil)
        #expect(!reply.timeline.more)
    }

    @Test func aFramesReplyDecodes() throws {
        let page = try decode(FramePage.self, #"{"type":"get_frames","ok":true,"frames":[{"path":"/s/1.heif","media_offset_ms":0,"shown_from_ms":1,"shown_to_ms":3,"captured_at_ms":2,"screenshot_id":4,"app_name":"App","window_title":null}],"complete_to_ms":5,"more":true}"#)
        #expect(page == FramePage(
            frames: [ScreenFrame(path: "/s/1.heif", mediaOffsetMs: 0, shownFromMs: 1, shownToMs: 3, capturedAtMs: 2, screenshotId: 4, appName: "App", windowTitle: nil)],
            completeToMs: 5, more: true))
    }

    @Test func statusDecodesThePermissionsBlock() throws {
        let json = #"{"type":"status","ok":true,"data":{"uptime_secs":1,"version":"v","permissions":{"screen_recording":"denied","screen_recording_checked_at_ms":42,"microphone":"not_determined","microphone_checked_at_ms":43}}}"#
        let status = try decodeStatus(json)
        #expect(status.data.permissions?.screenRecording == .denied)
        #expect(status.data.permissions?.microphone == .notDetermined)
        #expect(status.data.permissions?.screenRecordingCheckedAtMs == 42)
        #expect(status.data.permissions?.microphoneCheckedAtMs == 43)
    }

    @Test func statusFromAnOlderDaemonHasNoPermissions() throws {
        let json = #"{"type":"status","ok":true,"data":{"uptime_secs":1,"version":"v"}}"#
        let status = try decodeStatus(json)
        #expect(status.data.permissions == nil)
    }

    @Test func unknownPermissionStateDegrades() throws {
        let json = #"{"type":"status","ok":true,"data":{"uptime_secs":1,"version":"v","permissions":{"screen_recording":"limited","screen_recording_checked_at_ms":null,"microphone":"authorized","microphone_checked_at_ms":null}}}"#
        let status = try decodeStatus(json)
        #expect(status.data.permissions?.screenRecording == .unknown)
        #expect(status.data.permissions?.microphone == .authorized)
        let permissions = try #require(status.data.permissions)
        #expect(permissions.screenRecordingCheckedAtMs == nil)
        #expect(permissions.microphoneCheckedAtMs == nil)
    }

    @Test("StatusResponse decodes from Rust wire format")
    func statusResponseDecodesFromRustJSON() throws {
        let json = """
        {"type":"status","ok":true,"data":{"uptime_secs":3412,"version":"0.1.0"}}
        """
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let response = try decoder.decode(StatusResponse.self, from: Data(json.utf8))
        #expect(response.type == "status")
        #expect(response.ok)
        #expect(response.data.uptimeSecs == 3412)
        #expect(response.data.version == "0.1.0")
    }

    @Test("StatusData decodes zero uptime")
    func statusDataDecodesZeroUptime() throws {
        let json = """
        {"type":"status","ok":true,"data":{"uptime_secs":0,"version":"0.0.1"}}
        """
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let response = try decoder.decode(StatusResponse.self, from: Data(json.utf8))
        #expect(response.data.uptimeSecs == 0)
    }

    @Test("IPCRequest encodes to expected JSON wire format")
    func ipcRequestEncodesToExpectedJSON() throws {
        let request = IPCRequest(type: "status")
        let data = try JSONEncoder().encode(request)
        let dict = try JSONSerialization.jsonObject(with: data) as! [String: String]
        #expect(dict == ["type": "status"])
    }

    @Test("StatusResponse rejects malformed JSON")
    func statusResponseRejectsMalformedJSON() {
        let json = """
        {"type":"status","ok":true}
        """
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        #expect(throws: DecodingError.self) {
            _ = try decoder.decode(StatusResponse.self, from: Data(json.utf8))
        }
    }

    @Test("IPCError provides human-readable descriptions")
    func ipcErrorDescriptions() {
        let errors: [(IPCError, String)] = [
            (.pathTooLong, "Socket path too long"),
            (.notConnected, "Not connected to daemon"),
            (.connectionClosed, "Connection closed by daemon"),
            (.encodingFailed, "Failed to encode request"),
            (.invalidUTF8, "Response contained invalid UTF-8"),
        ]
        for (error, expected) in errors {
            #expect(error.errorDescription == expected)
        }
    }

    @Test("malformedResponse description includes detail")
    func malformedResponseDescription() {
        let detail = "keyNotFound(\"data\")"
        let err = IPCError.malformedResponse(detail)
        #expect(err.errorDescription == "Malformed daemon response: keyNotFound(\"data\")")
    }

    @Test("readFailed description includes errno text")
    func readFailedDescription() {
        let err = IPCError.readFailed(errno: EBADF)
        let hasPrefix = err.errorDescription?.hasPrefix("Read failed: ") ?? false
        #expect(hasPrefix)
    }

    @Test("StatusData decodes nested capture/ocr/audio/storage stats")
    func statusDataDecodesNestedStats() throws {
        let json = """
        {
          "type": "status",
          "ok": true,
          "data": {
            "uptime_secs": 120,
            "version": "0.1.0",
            "capture": {
              "state": "running",
              "active_displays": 2,
              "frames_captured": 3456,
              "frames_dropped": 12,
              "frames_processed": 3440,
              "frames_failed": 4,
              "paused": false
            },
            "ocr": {
              "enqueued": 1200,
              "dropped": 3
            },
            "audio": {
              "segments_persisted": 55,
              "mic_state": "on"
            },
            "storage": {
              "db_size_bytes": 52428800,
              "total_disk_usage_bytes": 104857600,
              "screenshot_count": 1024,
              "audio_segment_count": 32,
              "oldest_entry_ms": null,
              "retention": {"kind": "days", "value": 30}
            }
          }
        }
        """
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let response = try decoder.decode(StatusResponse.self, from: Data(json.utf8))

        #expect(response.data.uptimeSecs == 120)
        #expect(response.data.version == "0.1.0")

        let capture = try #require(response.data.capture)
        #expect(capture.state == "running")
        #expect(capture.activeDisplays == 2)
        #expect(capture.framesCaptured == 3456)
        #expect(capture.framesDropped == 12)
        #expect(capture.framesProcessed == 3440)
        #expect(capture.framesFailed == 4)

        let ocr = try #require(response.data.ocr)
        #expect(ocr.enqueued == 1200)
        #expect(ocr.dropped == 3)

        let audio = try #require(response.data.audio)
        #expect(audio.segmentsPersisted == 55)
        #expect(audio.micState == .on)

        let storage = try #require(response.data.storage)
        #expect(storage.dbSizeBytes == 52428800)
    }

    @Test("StatusData decodes when nested stats are absent")
    func statusDataDecodesWithoutNestedStats() throws {
        let json = """
        {"type":"status","ok":true,"data":{"uptime_secs":42,"version":"0.1.0"}}
        """
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let response = try decoder.decode(StatusResponse.self, from: Data(json.utf8))
        #expect(response.data.capture == nil)
        #expect(response.data.ocr == nil)
        #expect(response.data.audio == nil)
        #expect(response.data.storage == nil)
    }

    @Test("StorageStats decodes when the new media counters are absent")
    func storageStatsDecodesWithoutMediaCounters() throws {
        // An older daemon that predates CHR-34. The WHOLE storage block must
        // still decode — a non-optional field here would take disk usage and
        // retention down with it.
        let json = """
        {"type":"status","ok":true,"data":{"uptime_secs":42,"version":"0.1.0",
        "storage":{"db_size_bytes":1,"total_disk_usage_bytes":2,
        "screenshot_count":3,"audio_segment_count":4,"oldest_entry_ms":null,
        "retention":{"kind":"days","value":30}}}}
        """
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let response = try decoder.decode(StatusResponse.self, from: Data(json.utf8))
        // #require, not optional chaining: `storage?.mediaServed == nil` also
        // passes when `storage` itself is nil, which would let this succeed
        // for exactly the wrong reason.
        let storage = try #require(response.data.storage)
        #expect(storage.screenshotCount == 3)
        #expect(storage.mediaServed == nil)
        #expect(storage.mediaAbsent == nil)
    }

    @Test("StorageStats decodes the media counters when present")
    func storageStatsDecodesMediaCounters() throws {
        let json = """
        {"type":"status","ok":true,"data":{"uptime_secs":42,"version":"0.1.0",
        "storage":{"db_size_bytes":1,"total_disk_usage_bytes":2,
        "screenshot_count":3,"audio_segment_count":4,"oldest_entry_ms":null,
        "retention":{"kind":"days","value":30},"media_served":900,
        "media_absent":3}}}
        """
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let response = try decoder.decode(StatusResponse.self, from: Data(json.utf8))
        let storage = try #require(response.data.storage)
        #expect(storage.mediaServed == 900)
        #expect(storage.mediaAbsent == 3)
    }

    @Test("An old UI decoder ignores the new media counters")
    func oldUIDecoderIgnoresMediaCounters() throws {
        // Reverse direction, narrowly: an old UI ignores keys a new daemon
        // ADDED. It does not cover a key the daemon REMOVED — CHR-33 dropped
        // retention_days, and an old UI fed a real post-CHR-33 status would
        // keyNotFound on the non-optional retentionDays below and lose the
        // whole block. That is accepted (design Risk 1) and unpinned; this
        // fixture is a shape no daemon sends any more.
        struct OldStorageStats: Decodable {
            let dbSizeBytes: UInt64
            let totalDiskUsageBytes: UInt64
            let screenshotCount: UInt64
            let audioSegmentCount: UInt64
            let oldestEntryMs: Int64?
            let retentionDays: UInt32
        }
        let json = """
        {"db_size_bytes":1,"total_disk_usage_bytes":2,"screenshot_count":3,
         "audio_segment_count":4,"oldest_entry_ms":null,"retention_days":30,
         "media_served":900,"media_absent":3}
        """
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let old = try decoder.decode(OldStorageStats.self, from: Data(json.utf8))
        #expect(old.screenshotCount == 3, "old decoder ignores unknown keys, no throw")
    }

    @Test("MicState decodes from wire values")
    func micStateDecodesFromWireValues() throws {
        let decoder = JSONDecoder()
        #expect(try decoder.decode(MicState.self, from: Data("\"off\"".utf8)) == .off)
        #expect(try decoder.decode(MicState.self, from: Data("\"on\"".utf8)) == .on)
        #expect(try decoder.decode(MicState.self, from: Data("\"permission_denied\"".utf8)) == .permissionDenied)
        #expect(try decoder.decode(MicState.self, from: Data("\"error\"".utf8)) == .error)
    }

    @Test("SetMicEnabledRequest encodes to wire format")
    func setMicEnabledRequestEncodes() throws {
        let request = SetMicEnabledRequest(type: "set_mic_enabled", enabled: true)
        let data = try JSONEncoder().encode(request)
        let dict = try JSONSerialization.jsonObject(with: data) as! [String: Any]
        #expect(dict["type"] as? String == "set_mic_enabled")
        let enabled = dict["enabled"] as? Bool ?? false
        #expect(enabled)
    }

    @Test("SetMicEnabledResponse decodes from wire format")
    func setMicEnabledResponseDecodes() throws {
        let json = """
        {"type":"set_mic_enabled","ok":true,"state":"on"}
        """
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let response = try decoder.decode(SetMicEnabledResponse.self, from: Data(json.utf8))
        #expect(response.type == "set_mic_enabled")
        #expect(response.ok)
        #expect(response.state == .on)
        let responsePendingAbsent = response.pending == nil
        #expect(responsePendingAbsent)
    }

    @Test("SearchResponse decodes from Rust wire format")
    func searchResponseDecodes() throws {
        let json = """
        {"type":"search","ok":true,"hits":[
          {"id":1,"source":"screen","timestamp_ms":1700000000000,
           "app_name":"Terminal","app_bundle_id":"com.apple.Terminal",
           "window_title":"zsh","image_path":"/x.heif",
           "snippet":"hello <b>world</b>","rank":-1.5}
        ]}
        """
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let resp = try decoder.decode(SearchResponse.self, from: Data(json.utf8))
        #expect(resp.type == "search")
        #expect(resp.ok)
        #expect(resp.hits.count == 1)
        let hit = resp.hits[0]
        #expect(hit.id == 1)
        #expect(hit.source == .screen)
        #expect(hit.timestampMs == 1_700_000_000_000)
        #expect(hit.appName == "Terminal")
        #expect(hit.snippet == "hello <b>world</b>")
        #expect(hit.endTimestampMs == nil, "a payload without the new keys still decodes")
        #expect(hit.audioSource == nil)
    }

    @Test("Audio search hit decodes with no image path")
    func audioSearchHitDecodes() throws {
        let json = """
        {"type":"search","ok":true,"hits":[
          {"id":5,"source":"audio","timestamp_ms":1700000000000,
           "app_name":null,"app_bundle_id":null,"window_title":null,
           "image_path":null,"end_timestamp_ms":1700000030000,
           "audio_source":"mic","snippet":"the <b>budget</b> call","rank":-2.0}
        ]}
        """
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let resp = try decoder.decode(SearchResponse.self, from: Data(json.utf8))
        let hit = try #require(resp.hits.first)
        #expect(hit.source == .audio)
        #expect(hit.endTimestampMs == 1_700_000_030_000)
        #expect(hit.audioSource == "mic")
    }

    @Test("A search hit decodes with and without words_together")
    func searchHitDecodesWordsTogether() throws {
        func decode(_ field: String) throws -> SearchHit {
            let json = """
            {"id":1,"source":"screen","timestamp_ms":0,"app_name":null,
             "app_bundle_id":null,"window_title":null,"image_path":"/x.heif",
             "snippet":"","rank":0\(field)}
            """
            let decoder = JSONDecoder()
            decoder.keyDecodingStrategy = .convertFromSnakeCase
            return try decoder.decode(SearchHit.self, from: Data(json.utf8))
        }
        let together = try decode(#","words_together":true"#).wordsTogether ?? false
        #expect(together)
        let apart = try decode(#","words_together":false"#).wordsTogether ?? true
        #expect(!apart)
        let missing = try decode("").wordsTogether == nil
        #expect(missing)
    }

    @Test("A screen hit and an audio hit with the same id get different row keys")
    func rowKeyDistinguishesSources() throws {
        let json = """
        {"type":"search","ok":true,"hits":[
          {"id":1,"source":"screen","timestamp_ms":0,"app_name":null,
           "app_bundle_id":null,"window_title":null,"image_path":"/x.heif",
           "snippet":"","rank":0},
          {"id":1,"source":"audio","timestamp_ms":0,"app_name":null,
           "app_bundle_id":null,"window_title":null,"image_path":null,
           "end_timestamp_ms":1,"audio_source":"mic","snippet":"","rank":0}
        ]}
        """
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let resp = try decoder.decode(SearchResponse.self, from: Data(json.utf8))
        #expect(resp.hits[0].id == resp.hits[1].id, "fixture premise: ids collide")
        #expect(resp.hits[0].rowKey != resp.hits[1].rowKey)
    }

    @Test("GetAudioSegmentResponse decodes a segment, a null segment, and any source")
    func getAudioSegmentResponseDecodes() throws {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let present = """
        {"type":"get_audio_segment","ok":true,"segment":{"id":3,"start_timestamp_ms":1700000000000,"end_timestamp_ms":1700000030000,"source":"mic","transcript":"hello there","transcribed":true}}
        """
        let seg = try #require(
            try decoder.decode(GetAudioSegmentResponse.self, from: Data(present.utf8)).segment
        )
        #expect(seg.id == 3)
        #expect(seg.startTimestampMs == 1_700_000_000_000)
        #expect(seg.endTimestampMs == 1_700_000_030_000)
        #expect(seg.source == "mic")
        #expect(seg.transcript == "hello there")
        #expect(seg.transcribed)

        let null = #"{"type":"get_audio_segment","ok":true,"segment":null}"#
        #expect(try decoder.decode(GetAudioSegmentResponse.self, from: Data(null.utf8)).segment == nil)

        let newSource = """
        {"type":"get_audio_segment","ok":true,"segment":{"id":4,"start_timestamp_ms":1,"end_timestamp_ms":2,"source":"bluetooth","transcript":null,"transcribed":false}}
        """
        let other = try #require(
            try decoder.decode(GetAudioSegmentResponse.self, from: Data(newSource.utf8)).segment
        )
        #expect(other.source == "bluetooth")
        #expect(other.transcript == nil)
        #expect(!other.transcribed)
    }

    @Test("PauseResumeResponse decodes both variants")
    func pauseResumeResponseDecodes() throws {
        let pauseJson = """
        {"type":"pause_capture","ok":true,"paused":true}
        """
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let p = try decoder.decode(PauseResumeResponse.self, from: Data(pauseJson.utf8))
        #expect(p.type == "pause_capture")
        #expect(p.paused)
        let pPendingAbsent = p.pending == nil
        #expect(pPendingAbsent)

        let resumeJson = """
        {"type":"resume_capture","ok":true,"paused":false}
        """
        let r = try decoder.decode(PauseResumeResponse.self, from: Data(resumeJson.utf8))
        #expect(r.type == "resume_capture")
        #expect(!r.paused)
        let rPendingAbsent = r.pending == nil
        #expect(rPendingAbsent)
    }

    @Test("An old UI decoder ignores the pending field")
    func oldUIDecoderIgnoresPending() throws {
        struct OldSetMicEnabledResponse: Decodable {
            let type: String
            let ok: Bool
            let state: MicState
        }
        let json = """
        {"type":"set_mic_enabled","ok":false,"state":"off","pending":true}
        """
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let old = try decoder.decode(OldSetMicEnabledResponse.self, from: Data(json.utf8))
        #expect(!old.ok)
        #expect(old.state == .off)
    }

    @Test("SetMicEnabledResponse decodes a pending timeout reply")
    func setMicEnabledResponseDecodesPending() throws {
        let json = """
        {"type":"set_mic_enabled","ok":false,"state":"off","pending":true}
        """
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let response = try decoder.decode(SetMicEnabledResponse.self, from: Data(json.utf8))
        #expect(!response.ok)
        #expect(response.state == .off)
        let pending = response.pending ?? false
        #expect(pending)
    }

    @Test("PauseResumeResponse decodes a pending timeout reply")
    func pauseResumeResponseDecodesPending() throws {
        let json = """
        {"type":"pause_capture","ok":false,"paused":false,"pending":true}
        """
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let response = try decoder.decode(PauseResumeResponse.self, from: Data(json.utf8))
        #expect(!response.ok)
        #expect(!response.paused)
        let pending = response.pending ?? false
        #expect(pending)
    }

    @Test("Expanded StatusData decodes new fields")
    func expandedStatusDataDecodes() throws {
        let json = """
        {"type":"status","ok":true,"data":{
          "uptime_secs":42,"version":"0.1.0",
          "capture":{"state":"paused","active_displays":1,
            "frames_captured":0,"frames_dropped":0,
            "frames_processed":0,"frames_failed":0,"paused":true},
          "ocr":{"enqueued":0,"dropped":0},
          "audio":{"segments_persisted":0,"mic_state":"off"},
          "storage":{"db_size_bytes":1024,"total_disk_usage_bytes":2048,
            "screenshot_count":50,"audio_segment_count":5,
            "oldest_entry_ms":1700000000000,
            "retention":{"kind":"days","value":14}}
        }}
        """
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let resp = try decoder.decode(StatusResponse.self, from: Data(json.utf8))
        let capture = try #require(resp.data.capture)
        let storage = try #require(resp.data.storage)
        #expect(capture.paused)
        #expect(capture.state == "paused")
        #expect(storage.totalDiskUsageBytes == 2048)
        #expect(storage.screenshotCount == 50)
        #expect(storage.retention == .days(14))
        #expect(storage.oldestEntryMs == 1_700_000_000_000)
    }

    @Test("StatusData decodes the transcription block")
    func statusDataDecodesTranscriptionBlock() throws {
        // The sizes below are deliberately arbitrary wire values, NOT manifest
        // constants — small is really 488M. Leave them at 466; they exist to
        // exercise the decoder, and "correcting" them buys nothing.
        let json = """
        {"type":"status","ok":true,"data":{"uptime_secs":5,"version":"0.1.0",
         "transcription":{"state":"downloading","variant":"small",
         "loaded_variant":"base","error":null,
         "download_bytes":1024,"download_total_bytes":466000000,
         "models":[{"variant":"base","downloaded":true,"size_bytes":148000000},
                   {"variant":"small","downloaded":false,"size_bytes":466000000},
                   {"variant":"medium","downloaded":false,"size_bytes":1530000000}]}}}
        """
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let resp = try decoder.decode(StatusResponse.self, from: Data(json.utf8))
        let t = try #require(resp.data.transcription)
        #expect(t.state == .downloading)
        #expect(t.variant == "small")
        #expect(t.loadedVariant == "base")
        #expect(t.downloadBytes == 1024)
        // Asserted explicitly: the property is UInt64?, so a snake_case
        // mapping drift would degrade to nil and this test would still pass
        // without it. Mirrors the fixture above — see the note there before
        // changing either number.
        #expect(t.downloadTotalBytes == 466_000_000)
        #expect(t.models.count == 3)
        #expect(t.models[0].downloaded)
    }

    @Test("StatusData tolerates a daemon without the block")
    func statusDataToleratesMissingTranscription() throws {
        let json = """
        {"type":"status","ok":true,"data":{"uptime_secs":5,"version":"0.1.0"}}
        """
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let resp = try decoder.decode(StatusResponse.self, from: Data(json.utf8))
        #expect(resp.data.transcription == nil, "old daemon → nil, no crash")
    }

    @Test("StatusData decodes a transcription block with backlog and speed")
    func statusDataIgnoresBacklogAndSpeed() throws {
        // A newer daemon adds these keys (CHR-73). This UI declares neither.
        // Synthesized Codable has to skip them and keep the block.
        let json = """
        {"type":"status","ok":true,"data":{"uptime_secs":5,"version":"0.1.0",
         "transcription":{"state":"ready","variant":"base",
         "loaded_variant":"base","error":null,
         "download_bytes":null,"download_total_bytes":null,
         "models":[{"variant":"base","downloaded":true,"size_bytes":148000000}],
         "backlog":{"segments":12,"audio_ms":360000,"backfill":"waiting_for_power"},
         "speed":{"segments_timed":4,"decode_whisper_ms_total":6000,
                  "decode_whisper_ms_max":2000,"audio_ms_total":120000,
                  "percent_of_audio":5}}}}
        """
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let resp = try decoder.decode(StatusResponse.self, from: Data(json.utf8))
        let t = try #require(resp.data.transcription)
        #expect(t.state == .ready)
        #expect(t.loadedVariant == "base")
        #expect(t.models.count == 1)
    }

    @Test("Old UI schema ignores the transcription block")
    func oldUISchemaIgnoresTranscriptionBlock() throws {
        // NFR-7, reverse direction: an old UI must ignore a new daemon's extra
        // fields. Stub mirrors StatusData exactly as it exists BEFORE this task
        // (no `transcription` property).
        struct OldStatusData: Decodable {
            let uptimeSecs: UInt64
            let version: String
            let capture: CaptureStats?
            let ocr: OcrStats?
            let audio: AudioStats?
            let storage: StorageStats?
        }
        struct OldStatusResponse: Decodable {
            let type: String
            let ok: Bool
            let data: OldStatusData
        }
        let json = """
        {"type":"status","ok":true,"data":{"uptime_secs":5,"version":"0.1.0",
         "transcription":{"state":"downloading","variant":"small",
         "loaded_variant":"base","error":null,
         "download_bytes":1024,"download_total_bytes":466000000,
         "models":[{"variant":"base","downloaded":true,"size_bytes":148000000},
                   {"variant":"small","downloaded":false,"size_bytes":466000000},
                   {"variant":"medium","downloaded":false,"size_bytes":1530000000}]}}}
        """
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let resp = try decoder.decode(OldStatusResponse.self, from: Data(json.utf8))
        #expect(resp.data.version == "0.1.0",
                "new transcription block ignored, not a decode failure")
    }

    @Test("Today's StatusData ignores the assistant_reading block")
    func statusIgnoresTheAssistantReadingBlock() throws {
        let json = """
        {"type":"status","ok":true,"data":{"uptime_secs":5,"version":"0.1.0",
         "assistant_reading":{"id":2,"name":"Helper","last_read_at_ms":1700000000000,
         "reading":true}}}
        """
        let resp = try decodeStatus(json)
        #expect(resp.data.version == "0.1.0", "the new block is skipped, not a decode failure")
    }

    @Test("SetWhisperModelResponse decodes the accept reply")
    func setWhisperModelResponseDecodes() throws {
        // The reply carries the whole transcription block, not just a flag —
        // that is what lets the banner re-render from the response instead of
        // waiting for the next poll.
        let json = """
        {"type":"set_whisper_model","ok":true,"status":{"state":"downloading","variant":"small","loaded_variant":null,"error":null,"download_bytes":1024,"download_total_bytes":488000000,"models":[{"variant":"small","downloaded":false,"size_bytes":488000000}]}}
        """
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let resp = try decoder.decode(SetWhisperModelResponse.self, from: Data(json.utf8))
        #expect(resp.ok)
        #expect(resp.status.state == .downloading)
        #expect(resp.status.variant == "small")
        #expect(resp.status.downloadBytes == 1024)
        #expect(resp.status.downloadTotalBytes == 488_000_000)
        #expect(resp.status.models.first?.sizeBytes == 488_000_000)
    }

    @Test("SetWhisperModelResponse decodes a rejection with live status")
    func setWhisperModelRejectionDecodes() throws {
        // A rejection is not an error response: the block still has to arrive
        // so the UI can re-render from what IS true.
        let json = """
        {"type":"set_whisper_model","ok":false,"status":{"state":"ready","variant":"base","loaded_variant":"base","error":null,"download_bytes":null,"download_total_bytes":null,"models":[]}}
        """
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let resp = try decoder.decode(SetWhisperModelResponse.self, from: Data(json.utf8))
        #expect(!resp.ok)
        #expect(resp.status.state == .ready)
        #expect(resp.status.loadedVariant == "base")
    }

    @Test("Unknown transcription state degrades, not throws")
    func unknownTranscriptionStateDegrades() throws {
        // A future daemon may add a 7th state. A closed enum would throw and
        // kill the WHOLE StatusResponse decode (status polling goes dark) —
        // decode to .unknown instead. Recorded decision from the Task 2
        // wire-type review; formal cross-version policy is CHR-77.
        let json = """
        {"type":"status","ok":true,"data":{"uptime_secs":5,"version":"0.1.0",
         "transcription":{"state":"defragmenting","variant":"base",
         "loaded_variant":null,"error":null,
         "download_bytes":null,"download_total_bytes":null,"models":[]}}}
        """
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let resp = try decoder.decode(StatusResponse.self, from: Data(json.utf8))
        let t = try #require(resp.data.transcription)
        #expect(t.state == .unknown)
        #expect(resp.data.version == "0.1.0", "rest of the payload intact")
    }

    @Test("Failed switch keeps the previously loaded variant")
    func failedSwitchRetainsLoadedVariant() throws {
        // Design §4.2 keys the error banner copy on this branch:
        // "Switch to {variant} failed — still using {loaded_variant}".
        // `variant` is the attempted one; `loaded_variant` is what still runs.
        let json = """
        {"type":"status","ok":true,"data":{"uptime_secs":5,"version":"0.1.0",
         "transcription":{"state":"error","variant":"small",
         "loaded_variant":"base","error":"download failed: connection reset",
         "download_bytes":null,"download_total_bytes":null,
         "models":[{"variant":"base","downloaded":true,"size_bytes":148000000}]}}}
        """
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let resp = try decoder.decode(StatusResponse.self, from: Data(json.utf8))
        let t = try #require(resp.data.transcription)
        #expect(t.state == .error)
        #expect(t.variant == "small", "attempted variant")
        #expect(t.loadedVariant == "base", "still-running variant")
        #expect(t.error == "download failed: connection reset")
        #expect(t.downloadBytes == nil)
        #expect(t.downloadTotalBytes == nil)
    }

    @Test("Search filter raw values match the daemon's wire names")
    func searchFilterWireNames() {
        #expect([SearchFilter.all, .screen, .audio].map(\.rawValue) == ["all", "screen", "audio"])
    }

    // MARK: - Forward compatibility on closed wire enums
    //
    // A closed String enum on a wire field throws on an unknown value, and the
    // throw takes the WHOLE response decode with it — not just that field.
    // TranscriptionState already degrades to .unknown for this reason. These
    // two cover the enums that still had the bug.
    //
    // The fix must ship BEFORE the daemon emits the new value: it only
    // protects UIs built after it. Fixing it alongside the daemon change
    // protects nothing, because the UI that breaks is the one already
    // installed. Formal negotiation is CHR-77; this is just the decoder
    // being careful.

    @Test("Unknown search hit source degrades, not throws")
    func unknownSearchHitSourceDegrades() throws {
        // `source` is non-optional, so a closed enum here takes the entire
        // SearchResponse down and search goes dark — every hit lost, not
        // just the unrecognized one.
        let json = """
        {"type":"search","ok":true,"hits":[
          {"id":1,"source":"screen","timestamp_ms":1700000000000,
           "app_name":"Terminal","app_bundle_id":"com.apple.Terminal",
           "window_title":"zsh","image_path":"/x.heif",
           "snippet":"hello <b>world</b>","rank":-1.5},
          {"id":2,"source":"video","timestamp_ms":1700000000001,
           "app_name":null,"app_bundle_id":null,
           "window_title":null,"image_path":"","snippet":"spoken <b>words</b>",
           "rank":-1.2}
        ]}
        """
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let resp = try decoder.decode(SearchResponse.self, from: Data(json.utf8))
        #expect(resp.hits.count == 2, "the known hit survives the unknown one")
        #expect(resp.hits[0].source == .screen)
        #expect(resp.hits[1].source == .unknown)
        #expect(resp.hits[1].snippet == "spoken <b>words</b>",
                "rest of the unknown-source hit still decodes")
    }

    @Test("The no-device mic state decodes")
    func noDeviceMicStateDecodes() throws {
        let decoded = try JSONDecoder().decode([MicState].self, from: Data(#"["no_device"]"#.utf8))
        #expect(decoded == [.noDevice])
    }

    @Test("Unknown mic state degrades, not throws")
    func unknownMicStateDegrades() throws {
        // StatusData.audio is optional, but that does NOT save you: a present
        // key whose value fails to decode throws rather than degrading to nil.
        // Verified — an unknown mic_state killed the whole StatusData decode
        // with DecodingError.dataCorrupted at path audio.micState.
        let json = """
        {"type":"status","ok":true,"data":{"uptime_secs":5,"version":"0.1.0",
         "audio":{"segments_persisted":5,"mic_state":"muted"}}}
        """
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let resp = try decoder.decode(StatusResponse.self, from: Data(json.utf8))
        let audio = try #require(resp.data.audio, "status survives, audio intact")
        #expect(audio.micState == .unknown)
        #expect(audio.segmentsPersisted == 5, "sibling field still decodes")
        #expect(resp.data.version == "0.1.0", "rest of the payload intact")
    }

    @Test func decode_status_without_held_reason() throws {
        let response = try decodeStatus(#"{"type":"status","ok":true,"data":{"uptime_secs":0,"version":"t","capture":{"state":"held","active_displays":0,"frames_captured":0,"frames_dropped":0,"frames_processed":0,"frames_failed":0,"paused":false}}}"#)
        let capture = try #require(response.data.capture)
        #expect(capture.heldReason == nil)
        #expect(SettingsView.statusCaptions(.held, heldReason: capture.heldReason, losing: [:])
                == [CaptureAvailabilityCopy.heldHint])
    }

    @Test func decode_status_with_unknown_held_reason() throws {
        let response = try decodeStatus(#"{"type":"status","ok":true,"data":{"uptime_secs":0,"version":"t","capture":{"state":"held","active_displays":0,"frames_captured":0,"frames_dropped":0,"frames_processed":0,"frames_failed":0,"paused":false,"held_reason":"something_new"}}}"#)
        let capture = try #require(response.data.capture)
        #expect(capture.heldReason == "something_new")
        #expect(SettingsView.statusCaptions(.held, heldReason: capture.heldReason, losing: [:])
                == [CaptureAvailabilityCopy.heldHint])
    }

    @Test func decode_status_with_poison_exits_shows_its_line() throws {
        let response = try decodeStatus(#"{"type":"status","ok":true,"data":{"uptime_secs":0,"version":"t","capture":{"state":"held","active_displays":0,"frames_captured":0,"frames_dropped":0,"frames_processed":0,"frames_failed":0,"paused":false,"held_reason":"poison_exits"}}}"#)
        let capture = try #require(response.data.capture)
        #expect(capture.heldReason == "poison_exits")
        let line = try #require(CaptureAvailabilityCopy.heldDetail(reason: "poison_exits"))
        #expect(SettingsView.statusCaptions(.held, heldReason: capture.heldReason, losing: [:]) == [line])
    }
}
