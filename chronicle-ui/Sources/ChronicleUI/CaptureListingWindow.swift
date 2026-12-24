import AppKit

/// A window that is never shown. It gets ChronicleUI into ScreenCaptureKit's
/// app list, so the daemon can leave the app out before the popover opens.
@MainActor
enum CaptureListingWindow {
    // Seen on macOS 27.2: an app with no window isn't listed. If that changes,
    // the daemon's refresh on search is the backup.
    static let window: NSWindow = {
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 1, height: 1),
                              styleMask: .borderless, backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        return window
    }()

    /// Call before connecting: the daemon looks the app up on each connect.
    static func create() {
        _ = window
    }
}
