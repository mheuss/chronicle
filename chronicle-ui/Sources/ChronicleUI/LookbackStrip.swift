import Foundation

/// What one input event over the strip, or over the picture at Fit, asks for.
enum StripInput: Equatable {
    /// Moves what is drawn to the right, so the time in the middle gets earlier.
    case pan(points: Double)
    /// A pan by the mouse, which ends when its button comes up.
    case drag(points: Double)
    /// A factor over 1 shows less time.
    case zoom(factor: Double)
    /// Goes to the time at `x`.
    case go(x: Double)
}

/// Turns mouse and trackpad events into strip input.
struct StripGesture {
    /// A mouse that moves no farther than this still clicks.
    static let clickSlop: Double = 3
    static let pointsPerWheelLine: Double = 40
    private static let zoomPerWheelLine = 1.1

    private var downX: Double?
    private var lastX: Double = 0
    private var isDragging = false
    var mouseIsDown: Bool { downX != nil }
    /// Whether the gesture that is going on zooms. Nil before the first.
    private var scrollZooms: Bool?

    enum Stage {
        /// A mouse wheel, where each notch stands alone.
        case wheel
        case began, moving
        /// The fingers are off, and macOS sends events that slow down.
        case coasting
    }

    /// Command counts when a gesture begins, so it can go up or down later. A
    /// zoom does not coast.
    mutating func scroll(dx: Double, dy: Double, isPrecise: Bool, command: Bool, stage: Stage) -> StripInput? {
        switch stage {
        case .wheel: return Self.scroll(dx: dx, dy: dy, isPrecise: isPrecise, command: command)
        case .began: scrollZooms = command
        case .moving: scrollZooms = scrollZooms ?? command
        case .coasting: if scrollZooms != false { return nil }
        }
        return Self.scroll(dx: dx, dy: dy, isPrecise: isPrecise, command: scrollZooms == true)
    }

    static func scroll(dx: Double, dy: Double, isPrecise: Bool, command: Bool) -> StripInput? {
        let delta = abs(dx) > abs(dy) ? dx : dy
        guard delta != 0 else { return nil }
        let points = isPrecise ? delta : delta * pointsPerWheelLine
        return command ? .zoom(factor: pow(zoomPerWheelLine, points / pointsPerWheelLine)) : .pan(points: points)
    }

    static func pinch(_ magnification: Double) -> StripInput? {
        magnification > -1 && magnification != 0 ? .zoom(factor: 1 + magnification) : nil
    }

    mutating func mouseDown(x: Double) {
        downX = x
        lastX = x
        isDragging = false
    }

    mutating func mouseDragged(x: Double) -> StripInput? {
        guard let downX else { return nil }
        if !isDragging, abs(x - downX) <= Self.clickSlop { return nil }
        isDragging = true
        defer { lastX = x }
        return .drag(points: x - lastX)
    }

    mutating func mouseUp(x: Double) -> StripInput? {
        defer { downX = nil }
        return downX != nil && !isDragging ? .go(x: x) : nil
    }
}

enum LookbackStrip {
    struct Segment: Equatable {
        let points: ClosedRange<Double>
        let isRecorded: Bool
    }

    /// What the strip draws, from left to right. `known` is the time the daemon
    /// has answered for. Time outside it, such as the future, gets nothing. A
    /// break under one point wide is left out.
    static func segments(scale: StripScale, runs: [ClockRange], known: [ClockRange]) -> [Segment] {
        func clipped(_ range: ClockRange) -> ClockRange? {
            let from = max(range.fromMs, scale.fromMs), to = min(range.toMs, scale.toMs)
            return from < to ? ClockRange(fromMs: from, toMs: to) : nil
        }
        let runs = runs.compactMap(clipped)
        var segments = runs.map { run in
            let from = scale.x(of: run.fromMs)
            return Segment(points: from...max(from + 1, scale.x(of: run.toMs)), isRecorded: true)
        }
        for range in known.compactMap(clipped) {
            var at = range.fromMs
            for run in runs + [ClockRange(fromMs: range.toMs, toMs: range.toMs)] where run.toMs >= at && at < range.toMs {
                let end = min(run.fromMs, range.toMs)
                if at < end, scale.x(of: end) - scale.x(of: at) >= 1 {
                    segments.append(Segment(points: scale.x(of: at)...scale.x(of: end), isRecorded: false))
                }
                at = max(at, run.toMs)
            }
        }
        return segments.sorted { $0.points.lowerBound < $1.points.lowerBound }
    }
}
