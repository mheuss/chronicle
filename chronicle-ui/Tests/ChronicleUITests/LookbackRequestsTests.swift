import AppKit
import SwiftUI
import Testing
@testable import ChronicleUI

@Suite("Look-back requests", .watchdog)
@MainActor
struct LookbackRequestsTests {
    @Test func aNewerRequestReplacesOneNotTakenYet() {
        let requests = LookbackRequests()
        requests.request(.audio(ms: 1))
        requests.request(.audio(ms: 2))
        #expect(requests.take() == .audio(ms: 2))
    }

    @Test func aRequestIsTakenOnce() {
        let requests = LookbackRequests()
        #expect(requests.take() == nil)
        requests.request(.audio(ms: 1))
        #expect(requests.take() == .audio(ms: 1))
        #expect(requests.take() == nil)
    }
}

/// The window is never put on screen, and nothing connects to a daemon.
@Suite("Look Back window", .watchdog)
@MainActor
struct LookbackWindowTests {
    @Test func theWindowTakesTheFirstRequestAndTheNext() async {
        let requests = LookbackRequests()
        requests.request(.audio(ms: 1))
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 640, height: 480), styleMask: [.titled], backing: .buffered, defer: true)
        window.isReleasedWhenClosed = false
        window.contentView = NSHostingView(
            rootView: LookbackWindow(connection: DaemonConnection(), memory: LookbackMemory())
                .environment(requests)
                .withSearchEnvironment())
        window.contentView?.layoutSubtreeIfNeeded()
        #expect(await waitUntil { requests.pending == nil })
        requests.request(.audio(ms: 2))
        #expect(await waitUntil { requests.pending == nil })
        #expect(!window.isVisible)
        window.contentView = nil
    }
}

extension View {
    /// What the search panel reads. Nothing here connects or registers.
    @MainActor
    func withSearchEnvironment() -> some View {
        let log = CallLog()
        return environment(DaemonConnection())
            .environment(SearchFilterState())
            .environment(BackgroundService(
                agent: FakeLoginService("agent", log: log), mainApp: FakeLoginService("app", log: log),
                fingerprint: "test", isInApplicationsFolder: true))
    }
}
