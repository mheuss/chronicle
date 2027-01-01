import AppKit
import SwiftUI

/// Hosts `HowItWorksView` in one reused window, brought forward in the
/// CHR-94 AD2 order.
@MainActor
final class HowItWorksWindowPresenter: NSObject, HowItWorksPresenter, NSWindowDelegate {
    private var window: NSWindow?
    private weak var controller: HowItWorksWindowController?
    private let connection: DaemonConnection

    init(connection: DaemonConnection) {
        self.connection = connection
    }

    func present(_ controller: HowItWorksWindowController) {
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

    private func fit(contentHeight: CGFloat) {
        guard let window else { return }
        let visible = (window.screen ?? NSScreen.main)?.visibleFrame ?? window.frame
        let content = NSRect(x: 0, y: 0, width: window.contentLayoutRect.width, height: contentHeight)
        let wanted = window.frameRect(forContentRect: content).size
        let frame = WindowSizing.frame(current: window.frame, wanted: wanted, visible: visible)
        guard WindowSizing.moves(window.frame, to: frame) else { return }
        window.setFrame(frame, display: true)
    }

    private func makeWindow(_ controller: HowItWorksWindowController) -> NSWindow {
        let window = HowItWorksWindow(contentRect: .zero, styleMask: [.titled, .closable],
                                      backing: .buffered, defer: false)
        self.window = window
        let root = HowItWorksView(
            close: { [weak controller] in controller?.close() },
            heightChanged: { [weak self] in self?.fit(contentHeight: $0) })
            .environment(connection)
        let hosting = NSHostingView(rootView: root)
        window.contentView = hosting
        window.setContentSize(hosting.fittingSize)
        window.title = OnboardingCopy.howItWorksTitle
        window.isReleasedWhenClosed = false
        window.delegate = self
        hosting.layoutSubtreeIfNeeded()
        window.center()
        return window
    }
}

/// Esc and ⌘W close it. The app is a menu bar agent, so it can't count on a
/// main menu's Close item.
final class HowItWorksWindow: NSWindow {
    override func cancelOperation(_ sender: Any?) {
        performClose(sender)
    }

    override func performKeyEquivalent(with event: NSEvent) -> Bool {
        if event.modifierFlags.intersection(.deviceIndependentFlagsMask).subtracting(.capsLock) == .command,
           event.charactersIgnoringModifiers == "w" {
            performClose(nil)
            return true
        }
        return super.performKeyEquivalent(with: event)
    }
}

/// Welcome's content, then Closing's, with no steps.
struct HowItWorksView: View {
    @Environment(DaemonConnection.self) private var connection
    let close: () -> Void
    let heightChanged: (CGFloat) -> Void

    var body: some View {
        ScrollView(.vertical) {
            VStack(alignment: .leading, spacing: 20) {
                Text(OnboardingCopy.howItWorksTitle).font(.title2).accessibilityAddTraits(.isHeader)
                WelcomeContent(retention: connection.currentRetention)
                Divider()
                ClosingContent()
                HStack {
                    Spacer()
                    Button(OnboardingCopy.closeButton, action: close)
                        .keyboardShortcut(.defaultAction)
                }
            }
            .padding(24)
            .frame(width: 480, alignment: .leading)
            .onGeometryChange(for: CGFloat.self) { $0.size.height } action: { heightChanged($0) }
        }
        .frame(width: 480)
        .background(FocusScroller())
    }
}
