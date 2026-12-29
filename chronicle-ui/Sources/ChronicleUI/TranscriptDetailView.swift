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
    @State private var focus = FollowFocus()
    @FocusState private var textFocused: Bool
    @State private var metrics = ScrollMetrics()
    /// Where the last animated scroll key is sending the text, while it is on its way.
    @State private var keyTarget: TranscriptKey.KeyTarget?
    /// A switch found nothing to scroll to yet. While following, the first resume target that loads gets the scroll.
    @State private var switchScrollPending = false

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
        .onChange(of: playback?.state == .preparing) { _, preparing in
            if !preparing, focus.preparingEnded() { playFocused = true }
        }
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
            if let follow {
                sourcePicker(follow)
            }
        }
        .padding(8)
        .background(.thinMaterial)
    }

    private func followList(_ follow: TranscriptFollow) -> some View {
        let visible = follow.visibleBlocks
        let playing = Set(follow.playing)
        return ScrollView {
            LazyVStack(alignment: .leading, spacing: 0) {
                if let note = follow.emptyNote {
                    Text(note)
                        .foregroundStyle(.secondary)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(.horizontal, 12).padding(.vertical, 8)
                }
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
        .onScrollGeometryChange(for: ScrollMetrics.self) { geometry in
            ScrollMetrics(
                contentOffsetY: geometry.contentOffset.y, containerHeight: geometry.containerSize.height,
                contentHeight: geometry.contentSize.height)
        } action: { _, new in
            metrics = new
            keyTarget = TranscriptKey.pending(keyTarget: keyTarget, metrics: new)
        }
        .onScrollPhaseChange { old, phase in
            if TranscriptKey.clearsTarget(from: old, to: phase) { keyTarget = nil }
            if FollowScroll.isUserScroll(phase) {
                keyTarget = nil
                scroll.userScrolled()
                focus.userScrolled()
            }
        }
        .onChange(of: follow.playing.first) { _, first in
            guard scroll.following, let first else { return }
            show(first)
        }
        .onChange(of: follow.resumeTarget) { _, target in
            guard switchScrollPending, scroll.following, let target else { return }
            switchScrollPending = false
            show(target)
        }
        // Before the inset, so the key handler and tap leave "Back to playback" alone.
        .focusable()
        .focused($textFocused)
        // Moving focus on a second click would drop a double-click's selection.
        .simultaneousGesture(TapGesture().onEnded {
            if TranscriptKey.tapFocuses(clickCount: TranscriptKey.clickCount(of: NSApp.currentEvent)) {
                focus.textClicked()
                textFocused = true
            }
        })
        .onKeyPress(phases: [.down, .repeat]) { press in handleKey(press) }
        .onAppear {
            keyTarget = nil
            if TranscriptKey.takesFocusOnLoad(playFocused: playFocused, backFocused: backFocused) {
                textFocused = true
            }
        }
        // The strip keeps its space while hidden, so following never changes the layout.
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
        keyTarget = nil
        if reduceMotion {
            position.scrollTo(id: ref, anchor: .top)
        } else {
            withAnimation { position.scrollTo(id: ref, anchor: .top) }
        }
    }

    private func handleKey(_ press: KeyPress) -> KeyPress.Result {
        guard textFocused else { return .ignored }
        let response = TranscriptKey.response(
            to: press.key, modifiers: press.modifiers, isRepeat: press.phase == .repeat,
            metrics: metrics, from: TranscriptKey.origin(keyTarget: keyTarget, metrics: metrics),
            canPlay: playback.map { !$0.foundNoAudio } ?? false,
            preparing: playback?.state == .preparing, reduceMotion: reduceMotion)
        switch response {
        case .ignore:
            return .ignored
        case .swallow:
            return .handled
        case .playPause:
            playback?.togglePlaying()
            return .handled
        case .scroll(let y, let animated):
            startKeyScroll(response, animated: animated) {
                position.scrollTo(y: y)
            }
            return .handled
        case .edge(let edge, let animated):
            startKeyScroll(response, animated: animated) {
                position.scrollTo(edge: edge == .top ? .top : .bottom)
            }
            return .handled
        }
    }

    /// A key scroll stops following, as a mouse scroll does.
    private func startKeyScroll(_ response: TranscriptKey.Response, animated: Bool, _ move: () -> Void) {
        keyTarget = TranscriptKey.keyTarget(after: response)
        scroll.userScrolled()
        focus.userScrolled()
        if animated {
            withAnimation { move() }
        } else {
            move()
        }
    }

    /// The button, Play, a seek and a source switch all land here while the
    /// button can still hold focus.
    private func resumeFollowing() {
        switchScrollPending = false
        let preparing = playback?.state == .preparing
        if focus.resumed(backFocused: backFocused, preparing: preparing) { playFocused = true }
        scroll.resume()
        guard let playback,
              let target = follow?.resume(positionMs: playback.positionMs, isPlaying: playback.isPlaying)
        else { return }
        show(target)
    }

    private func sourcePicker(_ follow: TranscriptFollow) -> some View {
        Picker("Transcript source", selection: Binding(
            get: { follow.shown },
            set: { switchSource(to: $0) }
        )) {
            Text("Mic").tag(SourceChoice.mic)
            Text("System").tag(SourceChoice.system)
            Text("Both").tag(SourceChoice.both)
        }
        .pickerStyle(.segmented)
        .labelsHidden()
        .fixedSize()
        .accessibilityLabel("Transcript source")
    }

    /// Resets first. `resumeFollowing()` returns before `show(_:)` when there
    /// is no resume target.
    private func switchSource(to choice: SourceChoice) {
        guard let follow, choice != follow.shown else { return }
        SourceSwitch.reset(keyTarget: &keyTarget, focus: &focus)
        follow.choose(choice)
        resumeFollowing()
        switchScrollPending = follow.resumeTarget == nil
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
            if case .loaded(let segment) = next { follow?.refreshHit(segment) }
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
