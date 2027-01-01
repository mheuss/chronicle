import AppKit
import SwiftUI

/// Hosts `HowItWorksView`, brought forward in the CHR-94 AD2 order. A press
/// while the window is open brings that window forward. After a close, the
/// next press builds a new window, so the old scroll position is gone. With
/// Keyboard navigation on, Close takes focus and the window scrolls to it.
@MainActor
final class HowItWorksWindowPresenter: NSObject, HowItWorksPresenter, NSWindowDelegate {
    private var window: NSWindow?
    private var reportedHeight: CGFloat?
    private weak var controller: HowItWorksWindowController?
    private let connection: DaemonConnection

    init(connection: DaemonConnection) {
        self.connection = connection
    }

    func present(_ controller: HowItWorksWindowController) {
        self.controller = controller
        let window = self.window.flatMap { $0.isVisible ? $0 : nil } ?? makeWindow(controller)
        window.orderFrontRegardless()
        NSApp.activate(ignoringOtherApps: true)
        window.makeKeyAndOrderFront(nil)
    }

    func close() {
        window?.close()
    }

    func windowWillClose(_ notification: Notification) {
        guard (notification.object as? NSWindow) === window else { return }
        controller?.didClose()
    }

    private func fit(contentHeight: CGFloat) {
        reportedHeight = contentHeight
        guard let window else { return }
        WindowSizing.fit(window, contentHeight: contentHeight, visible: WindowSizing.visibleFrame(of: window))
    }

    private func makeWindow(_ controller: HowItWorksWindowController) -> NSWindow {
        let window = HowItWorksWindow(contentRect: .zero, styleMask: [.titled, .closable],
                                      backing: .buffered, defer: false)
        self.window = window
        reportedHeight = nil
        let root = HowItWorksView(
            close: { [weak controller] in controller?.close() },
            heightChanged: { [weak self] in self?.fit(contentHeight: $0) })
            .environment(connection)
        let hosting = NSHostingView(rootView: root)
        window.contentView = hosting
        window.title = OnboardingCopy.howItWorksTitle
        window.isReleasedWhenClosed = false
        window.delegate = self
        WindowSizing.sizeNewWindow(window, content: hosting, reportedHeight: { [weak self] in self?.reportedHeight },
                                   visible: WindowSizing.visibleFrame(of: window))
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
