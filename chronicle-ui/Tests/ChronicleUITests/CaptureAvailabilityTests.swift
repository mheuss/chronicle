import Testing
import Foundation
import Observation
@testable import ChronicleUI

@Suite("Capture availability", .watchdog)
struct CaptureAvailabilityTests {
    func classify(_ c: DaemonConnection.ConnectionState, _ s: StatusResponse?,
                  background: Bool = true, windowOpen: Bool = true,
                  overdue: Bool = false, losing: Set<LossPipeline> = []) -> CaptureAvailability {
        CaptureAvailability.classify(
            connection: c, status: s, backgroundEnabled: background,
            startingWindowOpen: windowOpen, replyOverdue: overdue, losing: losing)
    }

    @Test func notConnectedStates() {
        #expect(classify(.disconnected, nil, background: false) == .backgroundOff)
        #expect(classify(.connecting, nil, windowOpen: true) == .starting)
        #expect(classify(.disconnected, nil, windowOpen: false) == .notRunning)
        #expect(classify(.disconnected, nil, windowOpen: true, overdue: true) == .notRunning)
        #expect(classify(.connecting, nil, windowOpen: true, overdue: true) == .notRunning)
        #expect(classify(.disconnected, nil, background: false, overdue: true) == .backgroundOff)
    }

    @Test func connectedWithNoCurrentStatusIsStartingUntilRepliesGoOverdue() {
        #expect(classify(.connected, nil, windowOpen: false) == .starting)
        #expect(classify(.connected, nil, windowOpen: false, overdue: true) == .notRunning)
        #expect(classify(.connected, nil, windowOpen: true, overdue: true) == .notRunning,
                "a stalled daemon reads as not running inside the starting window too")
    }

    @Test func connectedStates() {
        #expect(classify(.connected, statusWithCapture(state: "running", paused: true)) == .paused)
        #expect(classify(.connected, statusWithCapture(state: "running", paused: false)) == .capturing)
        #expect(classify(.connected, statusDenied(screenRecording: .denied)) == .needsScreenRecording)
        #expect(classify(.connected, statusDenied(screenRecording: .unavailable)) == .permissionUnverified)
        // Only `unavailable` is unverified. Every other read, including one
        // this UI doesn't know, still needs Screen Recording.
        for state in [PermissionState.unknown, .notDetermined, .restricted, .authorized] {
            #expect(classify(.connected, statusDenied(screenRecording: state)) == .needsScreenRecording,
                    "\(state)")
        }
        #expect(classify(.connected, statusWithCapture(state: "permission_denied", paused: false))
                == .needsScreenRecording, "no permissions block")
        #expect(classify(.connected, statusWithoutCapture()) == .notCapturing)
        #expect(classify(.connected, statusWithCapture(state: "permission_denied", paused: true)) == .paused)
    }

    @Test(arguments: ["unknown", "idle", "stopping", "poisoned", "failed", "frobnicating"])
    func anyOtherStateIsNotCapturing(state: String) {
        #expect(classify(.connected, statusWithCapture(state: state, paused: false)) == .notCapturing)
    }

    @Test func recoveringHeldAndSuspended() {
        #expect(classify(.connected, statusWithCapture(state: "recovering", paused: false)) == .recovering)
        #expect(classify(.connected, statusWithCapture(state: "suspended", paused: false)) == .recovering)
        #expect(classify(.connected, statusWithCapture(state: "held", paused: false)) == .held)
        #expect(classify(.connected, statusWithCapture(state: "held", paused: true)) == .paused)
        #expect(classify(.connected, statusWithCapture(state: "held", paused: false),
                         losing: [.screenshotSave]) == .held, "loss refines only capturing")
    }

    @Test func heldAddsTheRecoveryHintAboveTheLossLines() {
        let loss: [LossPipeline: UInt64] = [.screenshotSave: 2]
        #expect(SettingsView.statusCaptions(.held, losing: [:]) == ["Pause, then resume to try again."])
        #expect(SettingsView.statusCaptions(.held, losing: loss)
                == ["Pause, then resume to try again."] + PipelineLossCopy.lines(loss))
        #expect(SettingsView.statusCaptions(.losingData, losing: loss) == PipelineLossCopy.lines(loss))
        #expect(SettingsView.statusCaptions(.recovering, losing: [:]).isEmpty)
    }

    @Test func heldDismissalLastsOnlyWhileHeld() {
        #expect(DaemonConnection.heldDismissalAfter(true, captureState: "held"))
        #expect(!DaemonConnection.heldDismissalAfter(true, captureState: "running"))
        #expect(!DaemonConnection.heldDismissalAfter(true, captureState: "recovering"))
        #expect(!DaemonConnection.heldDismissalAfter(true, captureState: nil))
        #expect(!DaemonConnection.heldDismissalAfter(false, captureState: "held"))
    }

    @Test func heldBannerShowsOnlyWhileHeldAndNotDismissed() {
        #expect(SearchPopoverView.heldBannerShows(.held, dismissed: false))
        #expect(!SearchPopoverView.heldBannerShows(.held, dismissed: true))
        for a in CaptureAvailability.allCases where a != .held {
            #expect(!SearchPopoverView.heldBannerShows(a, dismissed: false), "\(a)")
        }
        #expect(CaptureAvailabilityCopy.heldBanner
            == "Capture stopped after repeated failures. In Settings, pause, then resume to try again.")
    }

    @Test func losingDataOnlyReplacesCapturing() {
        let loss: Set<LossPipeline> = [.screenshotSave]
        #expect(classify(.connected, statusWithCapture(state: "running", paused: false), losing: loss)
                == .losingData)
        #expect(classify(.connected, statusWithCapture(state: "running", paused: false),
                         losing: [.screenshotText]) == .losingData)
        #expect(classify(.disconnected, nil, background: false, losing: loss) == .backgroundOff)
        #expect(classify(.disconnected, nil, windowOpen: true, losing: loss) == .starting)
        #expect(classify(.disconnected, nil, windowOpen: false, losing: loss) == .notRunning)
        #expect(classify(.connected, nil, windowOpen: false, losing: loss) == .starting)
        #expect(classify(.connected, nil, windowOpen: true, overdue: true, losing: loss) == .notRunning)
        #expect(classify(.connected, statusWithoutCapture(), losing: loss) == .notCapturing)
        #expect(classify(.connected, statusWithCapture(state: "running", paused: true), losing: loss)
                == .paused)
        #expect(classify(.connected, statusDenied(screenRecording: .denied), losing: loss)
                == .needsScreenRecording)
        #expect(classify(.connected, statusDenied(screenRecording: .unavailable), losing: loss)
                == .permissionUnverified)
        #expect(classify(.connected, statusWithCapture(state: "failed", paused: false), losing: loss)
                == .notCapturing)
    }

    @Test("a disconnected daemon reads as not running once the window ends, with no other change")
    @MainActor
    func theWindowEndingRedrawsAsNotRunning() async {
        let defaults = UserDefaults(suiteName: "dev.heuss.chronicle.tests.CaptureAvailability")!
        defaults.removePersistentDomain(forName: "dev.heuss.chronicle.tests.CaptureAvailability")
        let background = BackgroundService(
            agent: FakeLoginService("agent", log: CallLog()),
            mainApp: FakeLoginService("app", log: CallLog()),
            defaults: defaults, fingerprint: "fp", isInApplicationsFolder: true,
            startingWindow: .milliseconds(200))
        let conn = DaemonConnection(connectionFactory: {
            throw IPCError.connectionFailed(errno: ECONNREFUSED)
        })
        #expect(conn.state == .disconnected)
        final class Flag: @unchecked Sendable { var fired = false }
        let redraw = Flag()
        let before = withObservationTracking {
            conn.availability(background: background)
        } onChange: {
            redraw.fired = true
        }
        #expect(before == .starting)
        await waitUntil(ticks: 100) { !background.startingWindowOpen }
        #expect(redraw.fired, "closing the window notifies a view that reads availability")
        #expect(conn.availability(background: background) == .notRunning)
    }

    @Test(arguments: CaptureAvailability.allCases.filter { $0 != .backgroundOff })
    func popoverNotConnectedTextIsTheSettingsText(a: CaptureAvailability) {
        #expect(SearchPopoverView.notConnectedText(a) == CaptureAvailabilityCopy.settingsText(a))
    }

    @Test func popoverSaysWhatBackgroundOffBlocks() {
        // Settings' bare "Off" sits in a labeled row. The popover has no label,
        // and with no daemon it has no search either.
        #expect(SearchPopoverView.notConnectedText(.backgroundOff)
            == "Background capture is off. Turn it on in Settings to search.")
    }

    @Test func pauseButtonNeedsACurrentStatus() {
        #expect(SettingsView.pauseButtonDisabled(inFlight: false, connected: true, hasCurrentStatus: false),
                "with no current Status the button can't know whether capture is paused")
        #expect(!SettingsView.pauseButtonDisabled(inFlight: false, connected: true, hasCurrentStatus: true))
        #expect(SettingsView.pauseButtonDisabled(inFlight: true, connected: true, hasCurrentStatus: true))
        #expect(SettingsView.pauseButtonDisabled(inFlight: false, connected: false, hasCurrentStatus: true))
    }

    @Test func notConnectedCaptionIsTheSharedCopy() {
        #expect(MicRowState.notConnectedCaption() == CaptureAvailabilityCopy.notRunning)
    }

    @Test func transcriptionFallbackText() {
        #expect(TranscriptionRowFallback.text(hasCurrentStatus: true, availability: .capturing)
            == "Requires daemon update")
        #expect(TranscriptionRowFallback.text(hasCurrentStatus: false, availability: .starting)
            == "Starting Chronicle… this can take a few seconds.")
        #expect(TranscriptionRowFallback.text(hasCurrentStatus: false, availability: .notRunning)
            == "Chronicle isn't running.")
    }

    @Test func settingsTextTable() {
        for a in CaptureAvailability.allCases {
            let expected: String
            switch a {
            case .backgroundOff: expected = "Off"
            case .starting: expected = "Starting Chronicle… this can take a few seconds."
            case .notRunning: expected = "Chronicle isn't running."
            case .needsScreenRecording: expected = "Needs Screen Recording"
            case .permissionUnverified: expected = "Chronicle can't check Screen Recording right now."
            case .paused: expected = "Paused"
            case .capturing: expected = "Active"
            case .losingData: expected = "Active, but losing data"
            case .recovering: expected = "Recovering… capture will resume on its own."
            case .held: expected = "Stopped after repeated failures"
            case .notCapturing: expected = "Not capturing"
            }
            #expect(CaptureAvailabilityCopy.settingsText(a) == expected)
        }
    }

    @Test func everyStateHasItsOwnSymbolShape() {
        let menu = Set(CaptureAvailability.allCases.map(\.menuBarSymbol))
        let badge = Set(CaptureAvailability.allCases.map(\.badgeSymbol))
        #expect(menu.count == CaptureAvailability.allCases.count)
        #expect(badge.count == CaptureAvailability.allCases.count)
    }
}
