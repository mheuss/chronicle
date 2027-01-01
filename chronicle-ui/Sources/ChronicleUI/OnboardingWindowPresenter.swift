import AppKit
import SwiftUI

/// Hosts `OnboardingView` in one reused window. The order of the three calls
/// in `present` comes from the CHR-94 activation probe (design §9.2, AD2).
@MainActor
final class OnboardingWindowPresenter: NSObject, OnboardingPresenter, NSWindowDelegate {
    private var window: NSWindow?
    private weak var controller: OnboardingWindowController?

    func present(_ controller: OnboardingWindowController) {
        self.controller = controller
        let window = self.window ?? makeWindow(controller)
        window.orderFrontRegardless()
        NSApp.activate(ignoringOtherApps: true)
        window.makeKeyAndOrderFront(nil)
    }

    func close() {
        window?.close()
    }

    func windowWillClose(_ notification: Notification) {
        controller?.didClose()
    }

    func windowDidBecomeKey(_ notification: Notification) {
        controller?.windowBecameKey()
    }

    private func makeWindow(_ controller: OnboardingWindowController) -> NSWindow {
        let window = NSWindow(contentRect: .zero, styleMask: [.titled, .closable],
                              backing: .buffered, defer: false)
        self.window = window
        let hosting = NSHostingView(rootView: OnboardingView(controller: controller))
        window.contentView = hosting
        window.setContentSize(hosting.fittingSize)
        window.title = OnboardingCopy.windowTitle
        window.isReleasedWhenClosed = false
        window.delegate = self
        hosting.layoutSubtreeIfNeeded()
        window.center()
        return window
    }

    func fit(contentHeight: CGFloat) {
        guard let window else { return }
        let visible = (window.screen ?? NSScreen.main)?.visibleFrame ?? window.frame
        let content = NSRect(x: 0, y: 0, width: window.contentLayoutRect.width, height: contentHeight)
        let wanted = window.frameRect(forContentRect: content).size
        let frame = WindowSizing.frame(current: window.frame, wanted: wanted, visible: visible)
        guard WindowSizing.moves(window.frame, to: frame) else { return }
        window.setFrame(frame, display: true)
    }
}
