import AppKit
import SwiftUI

/// Carries a picked result to the player window. In memory only, so a window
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

/// The "Look Back" window: one player, and the timers that drive it.
struct LookbackWindow: View {
    static let id = "lookback"
    private static let tickEvery: Duration = .milliseconds(100)
    private static let refreshEvery: Duration = .seconds(30)

    let connection: DaemonConnection
    @Environment(LookbackRequests.self) private var requests
    @Environment(\.openWindow) private var openWindow
    @Environment(\.dismissWindow) private var dismissWindow
    @State private var model: LookbackModel

    init(connection: DaemonConnection, memory: LookbackMemory) {
        self.connection = connection
        _model = State(initialValue: LookbackModel(
            source: connection, loader: FrameLoader(), makePlayer: { AVQueuePlayback() }, memory: memory,
            mainDisplay: Self.mainDisplay,
            // It stands still while the Mac sleeps, so the player does not jump ahead.
            uptime: { .seconds(ProcessInfo.processInfo.systemUptime) },
            now: { Date() }))
    }

    var body: some View {
        LookbackView(
            model: model,
            retry: { Task { await model.tryAgain() } },
            openTranscript: { segment in
                model.pause()
                openWindow(id: "transcript", value: TranscriptRef(id: segment.id, startTimestampMs: segment.startMs))
            })
            .onAppear {
                if requests.pending == nil { dismissWindow(id: Self.id) } else { openPending() }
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
            .onDisappear { model.close() }
    }

    private func openPending() {
        guard let target = requests.take() else { return }
        Task { await model.open(target) }
    }

    /// False while the window is covered or in the Dock.
    private static var isVisible: Bool {
        let window = NSApp.windows.first { $0.identifier?.rawValue.hasPrefix(id) == true }
        return window?.occlusionState.contains(.visible) ?? true
    }

    /// The screen with the menu bar, in the form the daemon stores.
    private static func mainDisplay() -> String? {
        let number = NSScreen.screens.first?.deviceDescription[NSDeviceDescriptionKey("NSScreenNumber")] as? NSNumber
        return number?.stringValue
    }
}
