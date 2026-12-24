import AppKit
import Testing
@testable import ChronicleUI

@Suite("Capture listing window", .watchdog)
@MainActor
struct CaptureListingWindowTests {
    @Test("the window exists for macOS but is not shown")
    func createdButNotShown() {
        _ = NSApplication.shared
        CaptureListingWindow.create()
        let window = CaptureListingWindow.window
        // A deferred window has no number until it is shown.
        #expect(window.windowNumber > 0)
        #expect(!window.isVisible)
        #expect(!window.canBecomeKey)
    }
}
