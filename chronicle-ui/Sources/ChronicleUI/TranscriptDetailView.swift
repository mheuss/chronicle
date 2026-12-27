import SwiftUI

struct TranscriptDetailView: View {
    let ref: TranscriptRef
    @Environment(DaemonConnection.self) private var connection
    @State private var state: TranscriptLoadState = .loading
    @State private var playback: PlaybackController?
    @State private var fetchedRef: TranscriptRef?
    @Environment(TextFetchGate.self) private var textFetches
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var follow: TranscriptFollow?
    @State private var scroll = FollowScroll()
    @State private var position = ScrollPosition(idType: TranscriptRef.self)
    @FocusState private var backFocused: Bool
    @FocusState private var playFocused: Bool
    @State private var focusPlayWhenReady = false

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
                    if let follow {
                        followList(follow)
                            .frame(maxWidth: .infinity, maxHeight: .infinity)
                    } else {
                        transcriptBody(segment)
                            .frame(maxWidth: .infinity, maxHeight: .infinity)
                    }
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
        .onChange(of: playback?.currentRange) { _, range in follow?.merge(range?.segments) }
        .onChange(of: playback?.positionMs) { _, _ in syncPlayHead() }
        .onChange(of: playback?.isPlaying) { _, _ in syncPlayHead() }
        .onChange(of: playback?.userActions) { _, _ in resumeFollowing() }
        .onChange(of: playback?.state == .preparing) { _, _ in movePlayFocus() }
        .onChange(of: connection.isConnected) { _, connected in follow?.connectionChanged(connected) }
        .onDisappear {
            follow?.close()
            playback?.teardown()
        }
    }

    @ViewBuilder
    private func playerArea(_ playback: PlaybackController, segmentStartMs: Int64) -> some View {
        if !playback.foundNoAudio {
            PlayerBar(controller: playback, segmentStartMs: segmentStartMs, playFocused: $playFocused)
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

    private func followList(_ follow: TranscriptFollow) -> some View {
        let visible = follow.visibleBlocks
        let playing = Set(follow.playing)
        return ScrollView {
            LazyVStack(alignment: .leading, spacing: 0) {
                ForEach(Array(visible.enumerated()), id: \.element.ref) { index, block in
                    FollowBlockRow(
                        block: block,
                        startLabel: follow.startLabel(at: index, in: visible),
                        line: follow.line(for: block),
                        isPlaying: playing.contains(block.ref))
                }
            }
            .scrollTargetLayout()
        }
        .scrollPosition($position, anchor: .top)
        .onScrollPhaseChange { _, phase in
            if FollowScroll.isUserScroll(phase) { scroll.userScrolled() }
        }
        .onChange(of: follow.playing.first) { _, first in
            guard scroll.following, let first else { return }
            show(first)
        }
        // The strip keeps its space while hidden. A strip that came and went
        // changed the list's inset mid-scroll and undid the first scroll.
        .safeAreaInset(edge: .bottom) {
            let hidden = scroll.following
            Button("Back to playback") { resumeFollowing() }
                .focused($backFocused)
                .disabled(hidden)
                .padding(8)
                .frame(maxWidth: .infinity)
                .background(.bar)
                .opacity(hidden ? 0 : 1)
                .allowsHitTesting(!hidden)
                .accessibilityHidden(hidden)
        }
    }

    private func show(_ ref: TranscriptRef) {
        if reduceMotion {
            position.scrollTo(id: ref, anchor: .top)
        } else {
            withAnimation { position.scrollTo(id: ref, anchor: .top) }
        }
    }

    /// The button, Play and a seek all land here while the button can still
    /// hold focus. Focus on a button about to hide moves to play/pause, once
    /// play/pause is enabled again.
    private func resumeFollowing() {
        if backFocused { focusPlayWhenReady = true }
        scroll.resume()
        if let target = follow?.resumeTarget { show(target) }
        movePlayFocus()
    }

    private func movePlayFocus() {
        guard focusPlayWhenReady, let playback, playback.state != .preparing else { return }
        focusPlayWhenReady = false
        playFocused = true
    }

    private func syncPlayHead() {
        guard let playback else { return }
        follow?.update(positionMs: playback.positionMs, isPlaying: playback.isPlaying)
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
        textFetches.windowFetched(result, isFirst: isFirst)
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
                if follow == nil, case .loaded(let segment) = next {
                    follow = TranscriptFollow(
                        hit: segment, gate: textFetches,
                        fetch: { [connection] id in try await connection.getAudioSegment(id: id, textFetch: true) },
                        isConnected: { [connection] in connection.isConnected })
                }
            }
        }
    }

    private static func date(_ ms: Int64) -> Date {
        Date(timeIntervalSince1970: TimeInterval(ms) / 1000.0)
    }
}

/// One block in a Transcript window's list.
struct FollowBlockRow: View {
    let block: FollowBlock
    let startLabel: String
    let line: BlockLine
    let isPlaying: Bool

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 6) {
                Text(SourceLabel.of(block.source))
                    .font(.caption.weight(.semibold))
                    .padding(.horizontal, 6).padding(.vertical, 2)
                    .background(RoundedRectangle(cornerRadius: 4).fill(Color.secondary.opacity(0.12)))
                Text(startLabel).font(.caption).foregroundStyle(.secondary).monospacedDigit()
                if isPlaying {
                    Image(systemName: "speaker.wave.2.fill")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .accessibilityHidden(true)
                }
            }
            switch line {
            case .text(let text):
                Text(text).textSelection(.enabled)
            case .note(let note):
                Text(note).foregroundStyle(.secondary)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(.horizontal, 12).padding(.vertical, 8)
        .background(isPlaying ? Color.accentColor.opacity(0.12) : Color.clear)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel("\(SourceLabel.of(block.source)), \(startLabel). \(spoken)")
        .accessibilityAddTraits(isPlaying ? .isSelected : [])
    }

    private var spoken: String {
        switch line {
        case .text(let text), .note(let text): text
        }
    }
}
