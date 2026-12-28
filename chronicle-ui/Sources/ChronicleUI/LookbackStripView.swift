import AppKit
import SwiftUI

/// The strip's zoom, and what its input does to the player.
@MainActor
@Observable
final class StripControl {
    static let zoomStep = 1.5
    private let model: LookbackModel
    /// Returns once a swipe or wheel pan with no other since has ended.
    private let panEnds: @MainActor () async -> Void
    private(set) var spanMs: Double
    var width: Double = 1
    @ObservationIgnored private var ending: Task<Void, Never>?

    init(model: LookbackModel, panEnds: @escaping @MainActor () async -> Void = {
        try? await Task.sleep(for: .milliseconds(250))
    }) {
        self.model = model
        self.panEnds = panEnds
        spanMs = model.stripSpanMs
    }

    var scale: StripScale { StripScale(centerMs: model.positionMs, spanMs: spanMs, width: width) }

    func handle(_ input: StripInput) {
        switch input {
        case .pan(let points):
            pan(by: points)
            ending = Task {
                await panEnds()
                if !Task.isCancelled { endPan() }
            }
        case .drag(let points):
            pan(by: points)
        case .zoom(let factor):
            zoom(by: factor)
        case .go(let x):
            ending?.cancel()
            ending = nil
            model.move(to: scale.ms(at: x), scrubbing: false)
        }
    }

    private func pan(by points: Double) {
        ending?.cancel()
        ending = nil
        model.move(to: scale.ms(at: width / 2 - points), scrubbing: true)
    }

    /// Loads the exact pictures and the sound where a pan ended, unless the user
    /// has done something else since.
    func endPan() {
        ending?.cancel()
        ending = nil
        if model.isScrubbing { model.move(to: model.positionMs, scrubbing: false) }
    }

    func zoom(by factor: Double) {
        var scale = scale
        scale.zoom(by: factor)
        spanMs = scale.spanMs
        model.stripSpanMs = spanMs
    }

    /// Moves by tenths of the strip.
    func move(tenths: Int) {
        ending?.cancel()
        ending = nil
        model.move(to: model.positionMs + Int64(spanMs / 10) * Int64(tenths), scrubbing: false)
    }

    /// The days the strip shows a part of, so the view knows when to load.
    var days: [Int64] { [scale.fromMs / TimelineStore.blockMs, scale.toMs / TimelineStore.blockMs] }

    /// Loads the timeline at both ends of the strip. False when a part failed, or
    /// when a cancel left one out.
    @discardableResult
    func loadTimeline() async -> Bool {
        guard model.isAtATime else { return true }
        var isComplete = true
        // The middle goes last, since the store keeps the days nearest to it.
        for ms in [scale.fromMs, scale.toMs, model.positionMs] {
            guard !Task.isCancelled else { return false }
            do {
                try await model.timeline.load(around: ms, opening: false)
            } catch {
                isComplete = false
            }
        }
        return isComplete
    }
}

/// Draws recorded time as a solid bar and breaks as stripes, with clock labels.
struct LookbackStripView: View {
    let model: LookbackModel
    let control: StripControl
    let pressed: @MainActor () -> Void

    private static let barHeight: Double = 22
    private static let retryEvery: Duration = .seconds(30)
    /// A fast scrub passes days that never need loading.
    private static let settles: Duration = .milliseconds(100)

    var body: some View {
        let scale = control.scale
        Canvas { context, size in
            draw(scale, in: &context, size: size)
        }
        .frame(height: 48)
        .overlay { StripEvents(takesClicks: true, pressed: pressed, handle: control.handle, dragEnded: control.endPan) }
        .onGeometryChange(for: Double.self) { $0.size.width } action: { control.width = max(1, $0) }
        .onAppear { model.stripSpanMs = control.spanMs }
        .task(id: model.isAtATime ? control.days : []) {
            try? await Task.sleep(for: Self.settles)
            while !Task.isCancelled, await !control.loadTimeline() {
                try? await Task.sleep(for: Self.retryEvery)
            }
        }
        .accessibilityElement()
        .accessibilityLabel("Timeline")
        .accessibilityValue(LookbackCopy.stripValue(
            atMs: model.positionMs,
            isRecorded: model.timeline.isKnown(at: model.positionMs)
                ? model.timeline.run(at: model.positionMs) != nil : nil))
        .accessibilityAdjustableAction { direction in
            switch direction {
            case .increment: control.move(tenths: 1)
            case .decrement: control.move(tenths: -1)
            @unknown default: break
            }
        }
        .accessibilityAction(named: "Zoom in") { control.zoom(by: StripControl.zoomStep) }
        .accessibilityAction(named: "Zoom out") { control.zoom(by: 1 / StripControl.zoomStep) }
        .accessibilityAction(named: "Next picture") { model.step(by: 1) }
        .accessibilityAction(named: "Previous picture") { model.step(by: -1) }
    }

    private func draw(_ scale: StripScale, in context: inout GraphicsContext, size: CGSize) {
        let timeline = model.timeline
        let segments = LookbackStrip.segments(
            scale: scale, runs: timeline.runs(fromMs: scale.fromMs, toMs: scale.toMs),
            known: timeline.known(fromMs: scale.fromMs, toMs: scale.toMs))
        for segment in segments {
            let bar = CGRect(
                x: segment.points.lowerBound, y: 0,
                width: segment.points.upperBound - segment.points.lowerBound, height: Self.barHeight)
            if segment.isRecorded {
                context.fill(Path(bar), with: .color(.accentColor))
                // A pale accent color is hard to see on a light window.
                if bar.width > 2 {
                    context.stroke(Path(bar.insetBy(dx: 0.5, dy: 0.5)), with: .color(.primary), lineWidth: 1)
                }
            } else {
                drawStripes(in: bar, &context)
            }
        }
        for ms in scale.labels(calendar: .current) {
            let x = scale.x(of: ms)
            context.fill(Path(CGRect(x: x, y: Self.barHeight, width: 1, height: 4)), with: .color(.primary))
            let time = Date(timeIntervalSince1970: Double(ms) / 1000).formatted(date: .omitted, time: .shortened)
            let text = context.resolve(Text(time).font(.caption))
            if Self.labelFits(at: x, labelWidth: text.measure(in: size).width, stripWidth: size.width) {
                context.draw(text, at: CGPoint(x: x, y: Self.barHeight + 14))
            }
        }
        let middle = CGRect(x: size.width / 2 - 1, y: 0, width: 2, height: Self.barHeight + 4)
        context.fill(Path(middle.insetBy(dx: -1, dy: 0)), with: .color(Color(nsColor: .windowBackgroundColor)))
        context.fill(Path(middle), with: .color(.primary))
    }

    /// False for a label that would be cut at an end of the strip.
    static func labelFits(at x: Double, labelWidth: Double, stripWidth: Double) -> Bool {
        x - labelWidth / 2 >= 0 && x + labelWidth / 2 <= stripWidth
    }

    private func drawStripes(in bar: CGRect, _ context: inout GraphicsContext) {
        context.drawLayer { layer in
            layer.clip(to: Path(bar))
            var lines = Path()
            for x in stride(from: bar.minX - bar.height, to: bar.maxX, by: 7) {
                lines.move(to: CGPoint(x: x, y: bar.maxY))
                lines.addLine(to: CGPoint(x: x + bar.height, y: bar.minY))
            }
            layer.stroke(lines, with: .color(.secondary), lineWidth: 1.5)
            layer.stroke(Path(bar), with: .color(.secondary), lineWidth: 1)
        }
    }
}

/// Passes mouse and trackpad events on as strip input.
struct StripEvents: NSViewRepresentable {
    let takesClicks: Bool
    let pressed: @MainActor () -> Void
    let handle: @MainActor (StripInput) -> Void
    let dragEnded: @MainActor () -> Void

    func makeNSView(context: Context) -> StripEventView { StripEventView() }

    func updateNSView(_ view: StripEventView, context: Context) {
        view.takesClicks = takesClicks
        view.pressed = pressed
        view.handle = handle
        view.dragEnded = dragEnded
    }
}

final class StripEventView: NSView {
    var takesClicks = true
    /// SwiftUI doesn't see the click, so it can't move the focus itself.
    var pressed: @MainActor () -> Void = {}
    var handle: @MainActor (StripInput) -> Void = { _ in }
    var dragEnded: @MainActor () -> Void = {}
    private var gesture = StripGesture()

    private func send(_ input: StripInput?) {
        guard let input else { return }
        if case .go = input, !takesClicks { return }
        handle(input)
    }

    private func x(_ event: NSEvent) -> Double { convert(event.locationInWindow, from: nil).x }

    override func scrollWheel(with event: NSEvent) {
        let stage: StripGesture.Stage =
            if !event.momentumPhase.isEmpty { .coasting }
            else if event.phase.isEmpty { .wheel }
            else if !event.phase.isDisjoint(with: [.mayBegin, .began]) { .began }
            else { .moving }
        send(gesture.scroll(
            dx: event.scrollingDeltaX, dy: event.scrollingDeltaY, isPrecise: event.hasPreciseScrollingDeltas,
            command: event.modifierFlags.contains(.command), stage: stage))
    }

    override func magnify(with event: NSEvent) { send(StripGesture.pinch(event.magnification)) }

    override func mouseDown(with event: NSEvent) {
        pressed()
        gesture.mouseDown(x: x(event))
    }

    override func mouseDragged(with event: NSEvent) { send(gesture.mouseDragged(x: x(event))) }

    override func mouseUp(with event: NSEvent) {
        send(gesture.mouseUp(x: x(event)))
        dragEnded()
    }

    /// The picture at actual size takes this view away, and then no mouse up may come.
    override func viewWillMove(toWindow window: NSWindow?) {
        super.viewWillMove(toWindow: window)
        guard window == nil, gesture.mouseIsDown else { return }
        gesture = StripGesture()
        let dragEnded = dragEnded
        // SwiftUI is in the middle of an update here.
        Task { dragEnded() }
    }
}
