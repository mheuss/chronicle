import AppKit
import SwiftUI

/// Carries what to open to the player window. In memory only, so a window
/// macOS restores finds nothing here.
@MainActor
@Observable
final class LookbackRequests {
    private(set) var pending: LookbackModel.Target?

    func request(_ target: LookbackModel.Target) { pending = target }

    func take() -> LookbackModel.Target? {
        defer { if pending != nil { pending = nil } }
        return pending
    }
}

/// Keeps the size the user gave the window, also after a quit. SwiftUI does so only
/// for windows it may restore at launch, and still picks this one's place.
struct RememberedSize: NSViewRepresentable {
    let name: String

    final class FrameView: NSView {
        var name = ""

        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            window?.setFrameUsingName(name)
            window?.setFrameAutosaveName(name)
        }
    }

    func makeNSView(context: Context) -> FrameView {
        let view = FrameView()
        view.name = name
        return view
    }

    func updateNSView(_ view: FrameView, context: Context) {}
}

/// The "Look Back" window: one player, and the timers that drive it.
struct LookbackWindow: View {
    static let id = "lookback"
    private nonisolated static let defaultSize = CGSize(width: 1_200, height: 900)
    private static let tickEvery: Duration = .milliseconds(100)
    private static let refreshEvery: Duration = .seconds(30)

    let connection: DaemonConnection
    @Environment(LookbackRequests.self) private var requests
    @Environment(\.openWindow) private var openWindow
    @State private var model: LookbackModel
    /// A request was taken since the window last closed.
    @State private var tookRequest = false
    @State private var wantedFocus: LookbackView.FocusPlace?

    init(connection: DaemonConnection, memory: LookbackMemory) {
        self.connection = connection
        _model = State(initialValue: LookbackModel(
            source: connection, loader: FrameLoader(), makePlayer: { AVQueuePlayback() }, memory: memory,
            mainDisplay: { NSScreen.screens.first?.displayId }, connected: { .now() },
            // It stands still while the Mac sleeps, so the player does not jump ahead.
            uptime: { .seconds(ProcessInfo.processInfo.systemUptime) },
            now: { Date() }))
    }

    var body: some View {
        LookbackView(
            model: model, isConnected: connection.isConnected, wantedFocus: $wantedFocus,
            retry: { Task { await model.tryAgain() } },
            openTranscript: { segment in
                model.pause()
                openWindow(id: "transcript", value: TranscriptRef(id: segment.id, startTimestampMs: segment.startMs))
            })
            .onAppear {
                // `onChange` can have taken the request first.
                if requests.pending == nil, !tookRequest { requests.request(.latest(pointer: NSScreen.underPointer?.displayId)) }
                openPending()
            }
            .onChange(of: requests.pending) { openPending() }
            .onChange(of: connection.isConnected) { _, connected in
                Task { await model.connectionChanged(connected) }
            }
            .task(id: model.phase == .playing) {
                while model.phase == .playing, !Task.isCancelled {
                    model.tick()
                    try? await Task.sleep(for: Self.tickEvery)
                }
            }
            .task {
                while !Task.isCancelled {
                    try? await Task.sleep(for: Self.refreshEvery)
                    if !Task.isCancelled, Self.isVisible { await model.refreshLive() }
                }
            }
            .onDisappear {
                tookRequest = false
                model.close()
            }
    }

    /// The size a window gets when macOS remembers none.
    nonisolated static func defaultSize(within visible: CGSize) -> CGSize {
        CGSize(width: min(defaultSize.width, visible.width), height: min(defaultSize.height, visible.height))
    }

    private func openPending() {
        guard let target = requests.take() else { return }
        tookRequest = true
        wantedFocus = if case .latest = target { .timeBox } else { .strip }
        model.openSoon(target)
    }

    /// False while the window is covered or in the Dock.
    private static var isVisible: Bool {
        let window = NSApp.windows.first { $0.identifier?.rawValue.hasPrefix(id) == true }
        return window?.occlusionState.contains(.visible) ?? true
    }
}

extension NSScreen {
    /// In the form the daemon stores.
    var displayId: String? {
        (deviceDescription[NSDeviceDescriptionKey("NSScreenNumber")] as? NSNumber)?.stringValue
    }

    static var underPointer: NSScreen? {
        screens.first { NSMouseInRect(NSEvent.mouseLocation, $0.frame, false) }
    }
}
