import SwiftUI

struct TranscriptDetailView: View {
    let ref: TranscriptRef
    @Environment(DaemonConnection.self) private var connection
    @State private var state: TranscriptLoadState = .loading
    @State private var playback: PlaybackController?
    @State private var fetchedRef: TranscriptRef?

    private struct LoadKey: Hashable {
        let ref: TranscriptRef
        let connected: Bool
    }

    var body: some View {
        Group {
            switch state {
            case .loading:
                Group {
                    if connection.isConnected {
                        ProgressView("Loading…")
                    } else {
                        ProgressView("Waiting for Chronicle…")
                    }
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            case .loaded(let segment):
                VStack(spacing: 0) {
                    header(segment)
                    Divider()
                    if let playback {
                        playerArea(playback, segmentStartMs: segment.startTimestampMs)
                        Divider()
                    }
                    transcriptBody(segment)
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                }
            case .removed:
                ContentUnavailableView(
                    "Transcript removed",
                    systemImage: "trash",
                    description: Text("This transcript has been removed (retention cleanup).")
                )
            case .error(let msg):
                ContentUnavailableView(
                    "Failed to load",
                    systemImage: "exclamationmark.triangle",
                    description: Text(msg)
                )
            }
        }
        .task(id: LoadKey(ref: ref, connected: connection.isConnected)) {
            await load(connected: connection.isConnected)
        }
        .onChange(of: state) { old, new in
            TranscriptLoadState.pauseOnLeavingLoaded(from: old, to: new, playback)
        }
        .onDisappear { playback?.teardown() }
    }

    @ViewBuilder
    private func playerArea(_ playback: PlaybackController, segmentStartMs: Int64) -> some View {
        if !playback.foundNoAudio {
            PlayerBar(controller: playback, segmentStartMs: segmentStartMs)
        } else {
            notice("Audio removed", systemImage: "trash")
        }
    }

    private func notice(_ text: String, systemImage: String) -> some View {
        Label(text, systemImage: systemImage)
            .foregroundStyle(.secondary)
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(8)
    }

    private func header(_ segment: AudioSegmentDetail) -> some View {
        let label = SourceLabel.of(segment.source)
        let start = Self.date(segment.startTimestampMs).formatted(date: .abbreviated, time: .standard)
        let end = Self.date(segment.endTimestampMs).formatted(date: .omitted, time: .standard)
        let seconds = max(0, segment.endTimestampMs - segment.startTimestampMs) / 1000
        return HStack(alignment: .firstTextBaseline, spacing: 8) {
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                Text(label)
                    .font(.caption.weight(.semibold))
                    .padding(.horizontal, 6).padding(.vertical, 2)
                    .background(RoundedRectangle(cornerRadius: 4).fill(Color.secondary.opacity(0.12)))
                VStack(alignment: .leading, spacing: 2) {
                    Text("\(start) – \(end)")
                    Text("\(seconds) s").font(.caption).foregroundStyle(.secondary)
                }
            }
            .accessibilityElement(children: .ignore)
            .accessibilityLabel(
                "\(label) audio from \(start) to \(end), \(seconds) \(seconds == 1 ? "second" : "seconds")"
            )
            Spacer()
        }
        .padding(8)
        .background(.thinMaterial)
    }

    @ViewBuilder
    private func transcriptBody(_ segment: AudioSegmentDetail) -> some View {
        switch TranscriptBody.of(segment) {
        case .text(let text):
            ScrollView {
                Text(text)
                    .textSelection(.enabled)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding()
            }
        case .notTranscribed:
            ContentUnavailableView("Not transcribed yet", systemImage: "hourglass")
        case .noSpeech:
            ContentUnavailableView("No speech was found in this audio", systemImage: "waveform.slash")
        }
    }

    private func load(connected: Bool) async {
        state = .loading
        guard connected else { return }
        let isFirst = fetchedRef != ref
        guard TranscriptLoadState.shouldFetch(
            isFirst: isFirst, timeouts: connection.segmentFetchTimeouts
        ) else {
            state = .error(IPCError.replyTimedOut.localizedDescription)
            return
        }
        fetchedRef = ref
        let result: Result<AudioSegmentDetail?, any Error>
        do {
            result = .success(try await connection.getAudioSegment(id: ref.id, isResend: !isFirst))
        } catch {
            result = .failure(error)
        }
        // Cancelled means the window closed or a newer load owns `state`.
        if Task.isCancelled { return }
        if let next = TranscriptLoadState.after(result, for: ref) {
            state = next
            if case .loaded = next, playback == nil {
                playback = PlaybackController(
                    startMs: ref.startTimestampMs,
                    prepare: { [connection] fromMs in
                        try await connection.preparePlaybackRange(fromMs: fromMs)
                    },
                    makePlayer: { AVQueuePlayback() }
                )
            }
        }
    }

    private static func date(_ ms: Int64) -> Date {
        Date(timeIntervalSince1970: TimeInterval(ms) / 1000.0)
    }
}
