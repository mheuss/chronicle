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
    /// With no container, the group container's usual path. Nil for a relative
    /// `CHRONICLE_DATA_DIR`. The UI can't resolve a folder from one, and a
    /// daemon given the same value stops.
    static func dataFolder(environment: [String: String],
                           containerURL: (String) -> URL?,
                           home: String) -> String? {
        let path: String
        switch DataRoot.resolve(environment: environment, containerURL: containerURL) {
        case .success(let url): path = url.path
        case .failure(.containerUnavailable): path = home + "/Library/Group Containers/" + DataRoot.appGroupID
        case .failure(.relativeOverride): return nil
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

    // MARK: - Welcome (CHR-184 design §7.1)

    static let welcomeTitle = "Welcome to Chronicle"
    static let welcomeIntro = "Chronicle keeps a searchable record of what you see and hear on this Mac."
    /// True while Capture in the background is on (the default), the login
    /// items are enabled and capture isn't paused. Design §7.4 covers the off case.
    static let welcomeStartsRecording = "Chronicle starts recording as soon as you allow Screen Recording."
    static let savesHeading = "What Chronicle saves"
    static let savesItems = [
        "Regular pictures of each screen, and the text Chronicle reads from them on this Mac",
        "The name and window title of the app in front",
        "Sound your Mac plays",
        "Your microphone, only if you turn it on",
    ]
    /// The Privacy tab owns what exclusion covers.
    static let exclusionLine = "In Settings › Privacy, you can exclude apps. " + ExcludedAppsCopy.explanation

    static func folderLine(_ folder: String) -> String { "It's all saved on this Mac, in \(folder)." }

    #if CHRONICLE_ASSISTANTS
    /// The client in chronicle-daemon/src/provisioning.rs is Chronicle's only
    /// network client. A second one makes this line false.
    static let internetLine =
        "Chronicle itself goes online only to download a speech model when you ask. "
            + "Assistant apps you connect in Settings › Assistants can read your record, "
            + "and may send what they read to their own service."
    #else
    /// The client in chronicle-daemon/src/provisioning.rs is Chronicle's only
    /// network client. A second one makes this line false.
    static let internetLine = "Chronicle itself goes online only to download a speech model when you ask."
    #endif

    static let continueButton = "Continue"

    // MARK: - Closing (CHR-184 design §7.2)

    static let closingTitle = "You're Set Up"
    static let iconHeading = "The menu bar icon"
    static let otherShapesLine =
        "Other shapes show Chronicle starting, recovering, stopped or having trouble. "
            + "The Status row in Settings › General says which."
    #if CHRONICLE_ASSISTANTS
    /// `AssistantSign.recentReadWindowMs` is the minute this names.
    static let sparklesLine =
        "Sparkles on the icon mean an assistant app is reading your record, or read it in the last minute."
    #endif
    static let iconClickLine = "Click the icon to search what you've seen, or to open Look Back and Settings."
    static let backgroundHeading = "Capture runs in the background"
    static let backgroundBody =
        "Capture runs as its own process, apart from the menu bar app. "
            + "While Capture in the background is on, both start when you log in. "
            + "macOS may ask you to allow them in Login Items. "
            + "To stop, turn off Capture in the background in Settings › General. "
            + "To stop for a while, click Pause Capture there instead."
    static let transcriptionHeading = "Transcription"
    static let transcriptionBody =
        "To make speech searchable, Chronicle needs a speech model downloaded from Hugging Face. "
            + "Click Download in the search panel's banner, or next to Transcription in Settings › General. "
            + "Audio is recorded with or without it."

    // MARK: - How Chronicle Works window

    static let howItWorksTitle = "How Chronicle Works"
    static let howItWorksButton = "How Chronicle Works…"
}
