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

            Text(PlaybackTime.clock(shown)).monospacedDigit()
            Slider(
                value: Binding(
                    get: { shown },
                    set: { if let target = scrub.moved(to: $0) { controller.seek(to: target) } }
                ),
                in: 0...max(controller.duration, 0.1),
                onEditingChanged: { editing in
                    if let target = scrub.editingChanged(editing) { controller.seek(to: target) }
                }
            )
            .disabled(controller.state != .ready)
            .accessibilityLabel("Position")
            .accessibilityValue(PlaybackTime.spoken(elapsed: shown, total: controller.duration))
            Text(PlaybackTime.clock(controller.duration)).monospacedDigit()
        }
        .padding(8)
        // A drag cut off when the slider is disabled may never report its end.
        .onChange(of: controller.state) { scrub = ScrubState() }
    }

    private var shown: Double { scrub.shown(elapsed: controller.elapsed) }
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
