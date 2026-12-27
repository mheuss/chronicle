import SwiftUI

struct PlayerBar: View {
    let controller: PlaybackController
    let segmentStartMs: Int64
    var playFocused: FocusState<Bool>.Binding
    @State private var scrub = ScrubState()

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 8) {
                Button {
                    controller.isPlaying ? controller.pause() : controller.continuePlaying()
                } label: {
                    Image(systemName: controller.isPlaying ? "pause.fill" : "play.fill")
                }
                .buttonStyle(.borderless)
                .focused(playFocused)
                .disabled(controller.state == .preparing)
                .accessibilityLabel(controller.isPlaying ? "Pause" : "Play")

                Text(label(Int64(shown))).monospacedDigit()
                Slider(
                    value: Binding(
                        get: { shown },
                        set: { if let target = scrub.moved(to: $0) { controller.seek(toMs: Int64(target)) } }
                    ),
                    in: Double(span.lowerBound)...Double(span.upperBound),
                    onEditingChanged: { editing in
                        if let target = scrub.editingChanged(editing) { controller.seek(toMs: Int64(target)) }
                    }
                )
                .disabled(!controller.canSeek)
                .accessibilityLabel("Position")
                .accessibilityValue(label(Int64(shown)))
                Text(label(span.upperBound)).monospacedDigit()
            }
            if case .stopped(let stop) = controller.state {
                StopNoticeRow(stop: stop, fromMs: controller.positionMs) { controller.continuePlaying() }
            }
            if let text = controller.state.errorText {
                Label(text, systemImage: "exclamationmark.triangle").foregroundStyle(.secondary)
            }
        }
        .padding(8)
        .onChange(of: controller.canSeek) { _, canSeek in scrub.seekingChanged(canSeek) }
    }

    private var span: ClosedRange<Int64> {
        PlaybackTime.bounds(run: controller.run, positionMs: controller.positionMs)
    }

    private var shown: Double { scrub.shown(playHead: Double(controller.positionMs)) }

    private func label(_ ms: Int64) -> String {
        let withDate = PlaybackTime.showsDate(
            span: span, positionMs: controller.positionMs, segmentStartMs: segmentStartMs)
        return PlaybackTime.clockTime(ms, withDate: withDate)
    }
}

struct StopNoticeRow: View {
    let stop: PlaybackStop
    let fromMs: Int64
    let resume: () -> Void

    var body: some View {
        HStack(spacing: 8) {
            Label(StopNotice.text(stop.kind), systemImage: StopNotice.symbol(stop.kind))
                .foregroundStyle(.secondary)
            Spacer()
            if let title = StopNotice.action(stop, fromMs: fromMs) {
                Button(title, action: resume)
            }
        }
    }
}

/// The scrubber's position while the person drags it. Progress ticks would
/// otherwise pull the thumb back mid-drag, so a drag holds its own value and
/// seeks once, on release. A move outside a drag seeks at once.
struct ScrubState {
    private var editing = false
    private var cutOff = false
    private var dragValue: Double?

    /// The drag position while a drag has moved the thumb, else `playHead`.
    func shown(playHead: Double) -> Double { dragValue ?? playHead }

    /// Returns where to seek now, or `nil` while a drag holds the value.
    mutating func moved(to value: Double) -> Double? {
        guard editing else { return value }
        guard !cutOff else { return nil }
        dragValue = value
        return nil
    }

    /// Returns where to seek when a drag that moved the thumb ends.
    mutating func editingChanged(_ isEditing: Bool) -> Double? {
        editing = isEditing
        cutOff = false
        guard !isEditing else { return nil }
        defer { dragValue = nil }
        return dragValue
    }

    /// Cuts off a drag once the slider is disabled. The slider can be enabled
    /// again before the mouse is up, so the rest of that drag seeks nowhere.
    mutating func seekingChanged(_ canSeek: Bool) {
        guard !canSeek else { return }
        cutOff = true
        dragValue = nil
    }
}
