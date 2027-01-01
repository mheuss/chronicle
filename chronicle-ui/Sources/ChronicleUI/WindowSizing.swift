import AppKit

/// Where a window goes when its content wants a new height (CHR-184 design §2).
enum WindowSizing {
    /// Room kept free below the menu bar and above the Dock.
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

    /// False when every edge moves by less than 1 point. Content height doesn't
    /// depend on the window's height. A fit can't start another one.
    static func moves(_ current: NSRect, to new: NSRect) -> Bool {
        abs(new.minX - current.minX) >= 1 || abs(new.maxX - current.maxX) >= 1
            || abs(new.minY - current.minY) >= 1 || abs(new.maxY - current.maxY) >= 1
    }
}
