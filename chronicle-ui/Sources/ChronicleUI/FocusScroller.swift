import AppKit
import SwiftUI

/// Scrolls the window's focused control into view when keyboard focus moves
/// into a scroll view. SwiftUI's ScrollView doesn't do this on macOS (CHR-281).
struct FocusScroller: NSViewRepresentable {
    func makeNSView(context: Context) -> FocusScrollerView { FocusScrollerView(frame: .zero) }
    func updateNSView(_ view: FocusScrollerView, context: Context) {}
}

final class FocusScrollerView: NSView {
    /// Room around the control for its focus ring.
    static let margin: CGFloat = 6

    /// Runs each time the window's first responder changes while this view observes it.
    var onFocusChange: (() -> Void)?

    private var observation: NSKeyValueObservation?
    /// Changes on every attach and detach. A scroll queued before one does nothing.
    private var generation = 0

    override func viewWillMove(toWindow newWindow: NSWindow?) {
        super.viewWillMove(toWindow: newWindow)
        observation?.invalidate()
        observation = nil
        generation += 1
    }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        guard let window else { return }
        generation += 1
        let current = generation
        observation = window.observe(\.firstResponder) { [weak self] _, _ in
            MainActor.assumeIsolated { self?.onFocusChange?() }
            // KVO fires while focus is still moving. Scroll on the next turn.
            DispatchQueue.main.async {
                MainActor.assumeIsolated { self?.scrollToFocus(generation: current) }
            }
        }
    }

    private func scrollToFocus(generation queued: Int) {
        guard queued == generation,
              let view = window?.firstResponder as? NSView,
              view.enclosingScrollView != nil
        else { return }
        view.scrollToVisible(view.bounds.insetBy(dx: -Self.margin, dy: -Self.margin))
    }
}
