import SwiftUI

struct PlayerBar: View {
    let controller: PlaybackController
    @State private var scrub = ScrubState()

    var body: some View {
        HStack(spacing: 8) {
            Button {
                controller.isPlaying ? controller.pause() : controller.play()
            } label: {
                Image(systemName: controller.isPlaying ? "pause.fill" : "play.fill")
            }
            .buttonStyle(.borderless)
            .disabled(controller.state == .preparing)
            .accessibilityLabel(controller.isPlaying ? "Pause" : "Play")

            Text(PlaybackTime.clock(sinceStart(shown))).monospacedDigit()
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
            .accessibilityValue(
                PlaybackTime.spoken(elapsed: sinceStart(shown), total: sinceStart(Double(span.upperBound)))
            )
            Text(PlaybackTime.clock(sinceStart(Double(span.upperBound)))).monospacedDigit()
        }
        .padding(8)
        // A drag cut off when the slider is disabled may never report its end.
        .onChange(of: controller.state) { scrub = ScrubState() }
    }

    private var span: ClosedRange<Int64> {
        PlaybackTime.bounds(run: controller.run, positionMs: controller.positionMs)
    }

    private var shown: Double { scrub.shown(elapsed: Double(controller.positionMs)) }

    private func sinceStart(_ ms: Double) -> Double { (ms - Double(span.lowerBound)) / 1000 }
}

/// The scrubber's position while the person drags it. Progress ticks would
/// otherwise pull the thumb back mid-drag, so a drag holds its own value and
/// seeks once, on release. A move outside a drag seeks at once.
struct ScrubState {
    private var editing = false
    private var dragValue: Double?

    /// The drag position while a drag has moved the thumb, else `elapsed`.
    func shown(elapsed: Double) -> Double { dragValue ?? elapsed }

    /// Returns where to seek now, or `nil` while a drag holds the value.
    mutating func moved(to value: Double) -> Double? {
        guard editing else { return value }
        dragValue = value
        return nil
    }

    /// Returns where to seek when a drag that moved the thumb ends.
    mutating func editingChanged(_ isEditing: Bool) -> Double? {
        editing = isEditing
        guard !isEditing else { return nil }
        defer { dragValue = nil }
        return dragValue
    }
}
