import SwiftUI

struct TranscriptDetailView: View {
    let ref: TranscriptRef
    @Environment(DaemonConnection.self) private var connection
    @Environment(AutoplayRequests.self) private var autoplay
    @State private var state: TranscriptLoadState = .loading
    @State private var playback: PlaybackController?
    @State private var autoplayWanted = false
    /// The ref this window last sent a fetch for.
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
                    if connection.state == .connected {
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
                        playerArea(playback)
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
        .task(id: LoadKey(ref: ref, connected: connection.state == .connected)) {
            await load(connected: connection.state == .connected)
        }
        .onChange(of: state) { old, new in
            TranscriptLoadState.pauseOnLeavingLoaded(from: old, to: new, playback)
        }
        .onAppear { autoplayWanted = autoplay.shouldAutoplay(ref, windowIsNew: true) }
        .onChange(of: autoplay.pending) {
            // A click while this window has no controller; once it has one, the controller consumes them.
            if playback == nil { _ = autoplay.shouldAutoplay(ref, windowIsNew: false) }
        }
        .onDisappear { playback?.teardown() }
    }

    @ViewBuilder
    private func playerArea(_ playback: PlaybackController) -> some View {
        switch playback.state {
        case .idle, .preparing, .ready:
            PlayerBar(controller: playback)
        case .removed:
            notice("Audio removed", systemImage: "trash")
        case .failed:
            notice(PlaybackController.couldNotPlay, systemImage: "exclamationmark.triangle")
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
            autoplayWanted = false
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
            switch next {
            case .removed, .error: autoplayWanted = false
            case .loading, .loaded: break
            }
            if case .loaded = next, playback == nil {
                let controller = PlaybackController(
                    ref: ref,
                    autoplay: autoplay,
                    prepare: { [connection] ref in
                        try await connection.preparePlayback(
                            id: ref.id, startTimestampMs: ref.startTimestampMs
                        )
                    },
                    makePlayer: { AVAudioPlayback() }
                )
                playback = controller
                controller.start(autoplay: autoplayWanted)
                autoplayWanted = false
            }
        }
    }

    private static func date(_ ms: Int64) -> Date {
        Date(timeIntervalSince1970: TimeInterval(ms) / 1000.0)
    }
}
