import Foundation
import Testing
@testable import ChronicleUI

@Suite(.watchdog)
struct OnboardingCopyTests {
    @Test func howNamesThePaneAndThePlusHint() {
        #expect(OnboardingCopy.screenRecordingHow.contains("Screen & System Audio Recording"))
        #expect(OnboardingCopy.screenRecordingHow.contains(
            "If Chronicle isn't in the list, click +, then choose Chronicle."))
    }

    @Test func sheetsLineNamesTheDaemonAllowAndLater() {
        #expect(OnboardingCopy.screenRecordingSheets == """
            macOS may ask whether dev.heuss.chronicle.daemon may bypass the private window picker \
            to access your screen and audio: click Allow. If it offers Quit & Reopen, click Later.
            """)
    }

    @Test func requestPromptLineNamesTheMacOSPromptAndItsButton() {
        #expect(OnboardingCopy.screenRecordingRequestPrompt == """
            If macOS says Chronicle would like to record this computer's screen and audio, \
            click Open System Settings.
            """)
    }

    @Test func sheetsLineStandsWithoutTheHowLine() {
        #expect(!OnboardingCopy.screenRecordingSheets.contains("then"))
    }

    @Test func stepLabelCarriesTheState() {
        #expect(OnboardingCopy.stepLabel("Screen Recording", done: false) == "Screen Recording, Not yet")
        #expect(OnboardingCopy.stepLabel("Microphone (optional)", done: true) == "Microphone (optional), Done")
    }

    @Test func screenRecordingStatus() {
        #expect(OnboardingCopy.screenRecordingStatus(.needed) == nil)
        #expect(OnboardingCopy.screenRecordingStatus(.checking) == nil)
        #expect(OnboardingCopy.screenRecordingStatus(.unverified)
                == CaptureAvailabilityCopy.settingsText(.permissionUnverified))
        #expect(OnboardingCopy.screenRecordingStatus(.done(captureStarted: false)) == "Screen Recording is on.")
        #expect(OnboardingCopy.screenRecordingStatus(.done(captureStarted: true))
                == "Screen Recording is on. Capture started.")
    }

    @Test func micStatusReusesTheMicRowCaptions() {
        #expect(OnboardingCopy.micStatus(.noAccess(restricted: false)) == MicRowState.deniedCaption)
        #expect(OnboardingCopy.micStatus(.noAccess(restricted: true)) == MicRowState.restrictedCaption)
        #expect(OnboardingCopy.micStatus(.noDaemon(backgroundOff: false)) == CaptureAvailabilityCopy.notRunning)
        #expect(OnboardingCopy.micStatus(.noDaemon(backgroundOff: true)) == OnboardingCopy.micBackgroundOff)
        #expect(OnboardingCopy.micStatus(.working(turningOn: true)) == "Turning on the microphone…")
        #expect(OnboardingCopy.micStatus(.working(turningOn: false)) == "Checking the microphone…")
        #expect(OnboardingCopy.micStatus(.ready) == nil)
        #expect(OnboardingCopy.micStatus(.savedOn) == "Microphone on. It records once capture is running.")
        #expect(OnboardingCopy.micStatus(.alreadyOn) == "The microphone is on.")
        #expect(OnboardingCopy.micStatus(.savedNoDevice)
                == "The microphone is turned on, but Chronicle found none. Connect one, then turn it off and on again in Settings.")
        #expect(OnboardingCopy.micStatus(.noDevice)
                == "No microphone is connected. Connect one and try again, or skip this step.")
    }

    @Test func micRowCaptionsKeepTheirOpening() {
        #expect(MicRowState.deniedCaption.hasPrefix("Chronicle doesn't have microphone access."))
        #expect(MicRowState.restrictedCaption.hasPrefix("Microphone access is restricted on this Mac"))
    }

    // MARK: - CHR-184 retention line

    @Test func retentionLinePeriodForm() {
        #expect(OnboardingCopy.retentionLine(.days(30)) ==
            "Chronicle deletes anything older than 30 days. Change this in Settings › General › Retention.")
        #expect(OnboardingCopy.retentionLine(.days(365)) ==
            "Chronicle deletes anything older than 1 year. Change this in Settings › General › Retention.")
    }

    @Test func retentionLineForeverForm() {
        #expect(OnboardingCopy.retentionLine(.disabled) == OnboardingCopy.retentionForever)
        #expect(OnboardingCopy.retentionLine(.days(0)) == OnboardingCopy.retentionForever)
        #expect(OnboardingCopy.retentionForever ==
            "Chronicle keeps everything until you pick a period in Settings › General › Retention.")
    }

    @Test func retentionLineInvalidForm() {
        #expect(OnboardingCopy.retentionLine(.invalid) ==
            "Chronicle can't read its retention setting, so it isn't deleting anything. "
                + "Pick a period in Settings › General › Retention.")
    }

    @Test func retentionLineNeutralForm() {
        let neutral = "Choose how long Chronicle keeps data in Settings › General › Retention."
        #expect(OnboardingCopy.retentionLine(nil) == neutral)
        #expect(OnboardingCopy.retentionLine(.unknown) == neutral)
    }

    // MARK: - CHR-184 data folder

    private static let container = URL(
        fileURLWithPath: "/Users/someone/Library/Group Containers/7TJEE2YF4G.chronicle")

    @Test func dataFolderIsTheResolvedContainerWithATilde() {
        let folder = OnboardingCopy.dataFolder(
            environment: [:], containerURL: { $0 == DataRoot.appGroupID ? Self.container : nil },
            home: "/Users/someone")
        #expect(folder == "~/Library/Group Containers/\(DataRoot.appGroupID)")
    }

    @Test func dataFolderFollowsTheOverride() {
        let folder = OnboardingCopy.dataFolder(
            environment: ["CHRONICLE_DATA_DIR": "/Users/someone/chronicle-dev"],
            containerURL: { _ in Self.container }, home: "/Users/someone")
        #expect(folder == "~/chronicle-dev")
    }

    @Test func dataFolderOutsideHomeKeepsTheFullPath() {
        let folder = OnboardingCopy.dataFolder(
            environment: ["CHRONICLE_DATA_DIR": "/tmp/chronicle-dev"],
            containerURL: { _ in Self.container }, home: "/Users/someone")
        #expect(folder == "/tmp/chronicle-dev")
    }

    @Test func dataFolderFallsBackToTheGroupPath() {
        let folder = OnboardingCopy.dataFolder(
            environment: [:], containerURL: { _ in nil }, home: "/Users/someone")
        #expect(folder == "~/Library/Group Containers/\(DataRoot.appGroupID)")
    }

    @Test func aRelativeOverrideShowsNoFolder() {
        let folder = OnboardingCopy.dataFolder(
            environment: ["CHRONICLE_DATA_DIR": "chronicle-dev"],
            containerURL: { _ in nil }, home: "/Users/someone")
        #expect(folder == nil)
    }

    @Test func aRelativeOverrideShowsNoFolderEvenWithAContainer() {
        let folder = OnboardingCopy.dataFolder(
            environment: ["CHRONICLE_DATA_DIR": "chronicle-dev"],
            containerURL: { _ in Self.container }, home: "/Users/someone")
        #expect(folder == nil)
    }

    // MARK: - CHR-184 legend

    @Test func legendListsTheFourEverydayStatesInOrder() {
        #expect(OnboardingCopy.legend == [.capturing, .paused, .backgroundOff, .needsScreenRecording])
    }

    @Test(arguments: CaptureAvailability.allCases)
    func legendTextExistsOnlyForLegendStates(a: CaptureAvailability) {
        #expect((OnboardingCopy.legendText(a) != nil) == OnboardingCopy.legend.contains(a))
    }

    @Test func legendRowsDrawTheMenuBarsOwnSymbolAndTint() {
        #expect(OnboardingCopy.legendRows.map(\.availability) == OnboardingCopy.legend)
        for row in OnboardingCopy.legendRows {
            #expect(row.symbol == row.availability.menuBarSymbol)
            #expect(row.tint == row.availability.tint)
            #expect(row.text == OnboardingCopy.legendText(row.availability))
        }
    }

    @Test func legendWords() {
        #expect(OnboardingCopy.legendText(.capturing) == "Recording")
        #expect(OnboardingCopy.legendText(.paused) == "Paused")
        #expect(OnboardingCopy.legendText(.backgroundOff) == "Background capture is off")
        #expect(OnboardingCopy.legendText(.needsScreenRecording) == "Needs Screen Recording")
    }

    // MARK: - CHR-184 Welcome

    @Test func welcomeSavesList() {
        #expect(OnboardingCopy.welcomeTitle == "Welcome to Chronicle")
        #expect(OnboardingCopy.welcomeIntro ==
            "Chronicle keeps a searchable record of what you see and hear on this Mac.")
        #expect(OnboardingCopy.welcomeStartsRecording ==
            "Chronicle starts recording as soon as you allow Screen Recording.")
        #expect(OnboardingCopy.savesHeading == "What Chronicle saves")
        #expect(OnboardingCopy.savesItems == [
            "Regular pictures of each screen, and the text Chronicle reads from them on this Mac",
            "The name and window title of the app in front",
            "Sound your Mac plays",
            "Your microphone, only if you turn it on",
        ])
    }

    @Test func welcomeExclusionReusesThePrivacyTabsWords() {
        #expect(OnboardingCopy.exclusionLine ==
            "In Settings › Privacy, you can exclude apps. " + ExcludedAppsCopy.explanation)
        #expect(OnboardingCopy.exclusionLine.contains(ExcludedAppsCopy.explanation))
    }

    @Test func welcomeFolderLine() {
        #expect(OnboardingCopy.folderLine("~/X") == "It's all saved on this Mac, in ~/X.")
    }

    @Test func welcomeContinueButton() {
        #expect(OnboardingCopy.continueButton == "Continue")
    }

    #if CHRONICLE_ASSISTANTS
    // `swift test` builds debug, which defines CHRONICLE_ASSISTANTS. The other
    // form is checked by reading the #else branch.
    @Test func internetLineNamesAssistantsInAssistantsBuilds() {
        #expect(OnboardingCopy.internetLine ==
            "Chronicle itself goes online only to download a speech model when you ask. "
                + "Assistant apps you connect in Settings › Assistants can read your record, "
                + "and may send what they read to their own service.")
    }

    @Test func sparklesLineMatchesTheSignsWindow() {
        #expect(AssistantSign.recentReadWindowMs == 60_000, "the copy says the last minute")
        #expect(OnboardingCopy.sparklesLine ==
            "Sparkles on the icon mean an assistant app is reading your record, or read it in the last minute.")
    }
    #endif

    // MARK: - CHR-184 Closing

    @Test func closingStrings() {
        #expect(OnboardingCopy.closingTitle == "You're Set Up")
        #expect(OnboardingCopy.iconHeading == "The menu bar icon")
        #expect(OnboardingCopy.otherShapesLine ==
            "Other shapes show Chronicle starting, recovering, stopped or having trouble. "
                + "The Status row in Settings › General says which.")
        #expect(OnboardingCopy.iconClickLine ==
            "Click the icon to search what you've seen, or to open Look Back and Settings.")
        #expect(OnboardingCopy.backgroundHeading == "Capture runs in the background")
        #expect(OnboardingCopy.backgroundBody ==
            "Capture runs as its own process, apart from the menu bar app. "
                + "While Capture in the background is on, both start when you log in. "
                + "macOS may ask you to allow them in Login Items. "
                + "To stop, turn off Capture in the background in Settings › General. "
                + "To stop for a while, click Pause Capture there instead.")
        #expect(OnboardingCopy.transcriptionHeading == "Transcription")
        #expect(OnboardingCopy.transcriptionBody ==
            "To make speech searchable, Chronicle needs a speech model downloaded from Hugging Face. "
                + "Click Download in the search panel's banner, or next to Transcription in Settings › General. "
                + "Audio is recorded with or without it.")
        #expect(OnboardingCopy.closeButton == "Close")
    }

    @Test func howItWorksTitle() {
        #expect(OnboardingCopy.howItWorksTitle == "How Chronicle Works")
        #expect(OnboardingCopy.howItWorksButton == "How Chronicle Works…")
    }
}
