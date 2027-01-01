import AppKit

/// Where a window goes when its content wants a new height (CHR-184 design §2).
enum WindowSizing {
    /// A fitted window is at least this much shorter than the visible frame.
    static let screenMargin: CGFloat = 80

    /// `wanted` is a frame size. The top-left corner stays unless the frame
    /// would leave `visible`, and then it moves only as far as needed.
    static func frame(current: NSRect, wanted: NSSize, visible: NSRect) -> NSRect {
        let height = min(wanted.height, visible.height - screenMargin)
        let width = min(wanted.width, visible.width)
        var top = min(current.maxY, visible.maxY)
        if top - height < visible.minY { top = visible.minY + height }
        let left = max(visible.minX, min(current.minX, visible.maxX - width))
        return NSRect(x: left, y: top - height, width: width, height: height)
    }

    /// Moves `window` to the frame its content height wants.
    @MainActor
    static func fit(_ window: NSWindow, contentHeight: CGFloat, visible: NSRect) {
        let content = NSRect(x: 0, y: 0, width: window.contentLayoutRect.width, height: contentHeight)
        let wanted = window.frameRect(forContentRect: content).size
        let frame = frame(current: window.frame, wanted: wanted, visible: visible)
        guard moves(window.frame, to: frame) else { return }
        window.setFrame(frame, display: true)
    }

    /// Sizes a new window to its content, no taller than the cap, then centers
    /// it. SwiftUI reports the content height during setContentSize, before the
    /// window has that size, and may not report again. So this fits once more
    /// to the last height reported.
    @MainActor
    static func sizeNewWindow(_ window: NSWindow, content: NSView, reportedHeight: () -> CGFloat?,
                              visible: NSRect) {
        window.setContentSize(content.fittingSize)
        content.layoutSubtreeIfNeeded()
        if let height = reportedHeight() {
            fit(window, contentHeight: height, visible: visible)
        }
        window.center()
    }

    /// The visible frame of the window's screen.
    @MainActor
    static func visibleFrame(of window: NSWindow) -> NSRect {
        (window.screen ?? NSScreen.main)?.visibleFrame ?? window.frame
    }

    /// False when every edge moves by less than 1 point.
    static func moves(_ current: NSRect, to new: NSRect) -> Bool {
        abs(new.minX - current.minX) >= 1 || abs(new.maxX - current.maxX) >= 1
            || abs(new.minY - current.minY) >= 1 || abs(new.maxY - current.maxY) >= 1
    }
}
