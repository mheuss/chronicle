import Foundation

/// Every string in the onboarding window.
enum OnboardingCopy {
    static let windowTitle = "Set Up Chronicle"

    static let screenRecordingTitle = "Screen Recording"
    static let screenRecordingWhat = "Chronicle saves what's on your screen so you can search it later."
    static let screenRecordingHow = """
        Turn on Chronicle in System Settings › Privacy & Security › Screen & System Audio Recording. \
        If Chronicle isn't in the list, click +, then choose Chronicle.
        """
    /// Shown with or without the How line, so it names no earlier step.
    static let screenRecordingSheets = """
        macOS may ask whether dev.heuss.chronicle.daemon may bypass the private window picker \
        to access your screen and audio: click Allow. If it offers Quit & Reopen, click Later.
        """
    /// The prompt a repeat Open System Settings press can bring up before the
    /// grant (V11), so it shows only while the step isn't done.
    static let screenRecordingRequestPrompt = """
        If macOS says Chronicle would like to record this computer's screen and audio, \
        click Open System Settings.
        """
    static let openSettingsButton = "Open System Settings"

    static let micTitle = "Microphone (optional)"
    static let micBody =
        "Chronicle can also record and transcribe your microphone. You can change this later in Settings."
    static let turnOnButton = "Turn on microphone"
    static let skipButton = "Skip"
    static let micBackgroundOff = "Background capture is off. Turn it on in Settings to use the microphone."

    static let doneButton = "Done"
    static let closeButton = "Close"
    static let finishSetupRow = "Finish setting up Chronicle…"

    /// What VoiceOver reads for each step's heading: its title and state
    /// (NFR1). VoiceOver on macOS 27 didn't read this heading's value (V12),
    /// so the state is in the label.
    static func stepLabel(_ title: String, done: Bool) -> String {
        "\(title), \(done ? "Done" : "Not yet")"
    }

    static func screenRecordingStatus(_ step: ScreenRecordingStepState) -> String? {
        switch step {
        case .needed, .checking: nil
        case .unverified: CaptureAvailabilityCopy.settingsText(.permissionUnverified)
        case .done(let started): started ? "Screen Recording is on. Capture started." : "Screen Recording is on."
        }
    }

    static func micStatus(_ step: MicStepState) -> String? {
        switch step {
        case .locked: "Turn on Screen Recording first."
        case .alreadyOn: "The microphone is on."
        case .skipped: "Skipped. You can turn the microphone on later in Settings."
        case .savedOn: "Microphone on. It records once capture is running."
        case .noAccess(let restricted): restricted ? MicRowState.restrictedCaption : MicRowState.deniedCaption
        case .working(let turningOn): turningOn ? "Turning on the microphone…" : "Checking the microphone…"
        case .noDaemon(let backgroundOff): backgroundOff ? micBackgroundOff : CaptureAvailabilityCopy.notRunning
        case .savedNoDevice:
            "The microphone is turned on, but Chronicle found none. Connect one, then turn it off and on again in Settings."
        case .noDevice: "No microphone is connected. Connect one and try again, or skip this step."
        case .ready: nil
        }
    }

    // MARK: - Retention (CHR-184 design §7.1)

    static let retentionForever =
        "Chronicle keeps everything until you pick a period in Settings › General › Retention."
    static let retentionInvalid =
        "Chronicle can't read its retention setting, so it isn't deleting anything. "
            + "Pick a period in Settings › General › Retention."
    static let retentionNeutral =
        "Choose how long Chronicle keeps data in Settings › General › Retention."

    /// The live setting from Status. Retention cleanup deletes only for a day
    /// count, so an invalid setting deletes nothing.
    static func retentionLine(_ retention: Retention?) -> String {
        switch retention {
        case .days(let n) where n > 0:
            "Chronicle deletes anything older than \(RetentionCopy.periodLabel(Int64(n))). "
                + "Change this in Settings › General › Retention."
        case .days, .disabled: retentionForever
        case .invalid: retentionInvalid
        case .unknown, nil: retentionNeutral
        }
    }

    // MARK: - Data folder

    /// The folder `DataRoot.resolve` picks, with the home folder shown as `~`.
    /// With no container, the group container's usual path.
    static func dataFolder(environment: [String: String],
                           containerURL: (String) -> URL?,
                           home: String) -> String {
        let path: String
        switch DataRoot.resolve(environment: environment, containerURL: containerURL) {
        case .success(let url): path = url.path
        case .failure: path = home + "/Library/Group Containers/" + DataRoot.appGroupID
        }
        if path == home { return "~" }
        return path.hasPrefix(home + "/") ? "~" + path.dropFirst(home.count) : path
    }

    // MARK: - Menu bar legend

    /// The states a user sees in normal use. Each row draws its symbol and tint
    /// from `CaptureAvailability`.
    static let legend: [CaptureAvailability] = [.capturing, .paused, .backgroundOff, .needsScreenRecording]

    static func legendText(_ a: CaptureAvailability) -> String? {
        switch a {
        case .capturing: "Recording"
        case .paused: "Paused"
        case .backgroundOff: "Background capture is off"
        case .needsScreenRecording: "Needs Screen Recording"
        case .starting, .notRunning, .permissionUnverified, .losingData, .recovering, .held, .notCapturing: nil
        }
    }

    /// One row of the Closing legend.
    struct LegendRow: Equatable, Sendable {
        let availability: CaptureAvailability
        let symbol: String
        let tint: MenuBarDisplay.Tint
        let text: String
    }

    static var legendRows: [LegendRow] {
        legend.compactMap { a in
            legendText(a).map { LegendRow(availability: a, symbol: a.menuBarSymbol, tint: a.tint, text: $0) }
        }
    }
}
