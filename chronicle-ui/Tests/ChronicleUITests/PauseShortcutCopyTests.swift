import AppKit
import Testing
@testable import ChronicleUI

@Suite("Pause shortcut copy", .watchdog)
struct PauseShortcutCopyTests {
    @Test func needsTwoModifiersText() {
        #expect(PauseShortcutCopy.message(.needsTwoModifiers) == "Use two of ⌃, ⌥ and ⌘")
    }

    @Test func reservedText() {
        #expect(PauseShortcutCopy.message(.reservedBySystem) == "macOS already uses this shortcut")
    }

    @Test func registrationFailedNamesTheStatus() {
        #expect(PauseShortcutCopy.message(.registrationFailed(-9878)) == "Couldn't set this shortcut (error -9878)")
    }

    @Test func helpNamesTheButtonAndTheMenuBarApp() {
        #expect(PauseShortcutCopy.help == "Pauses and resumes capture, like the Pause Capture button. Works while Chronicle's menu bar app is running.")
    }

    @Test func recorderValueCarriesTheErrorWhileItShows() {
        #expect(PauseShortcutCopy.recorderValue("Not set", error: .needsTwoModifiers) == "Not set, Use two of ⌃, ⌥ and ⌘")
    }

    @Test func recorderValueDropsTheErrorOnceCleared() {
        #expect(PauseShortcutCopy.recorderValue("⌃⌥P", error: nil) == "⌃⌥P")
    }

    @Test func announcementIsHighPriorityAndNamesTheRow() {
        let info = PauseShortcutCopy.announcement(.reservedBySystem)
        #expect(info[.announcement] as? String == "Pause shortcut: macOS already uses this shortcut")
        #expect(info[.priority] as? Int == NSAccessibilityPriorityLevel.high.rawValue)
    }

    @Test func helpWarnsAboutPasswordFields() {
        #expect(PauseShortcutCopy.secureInput == "It may not work while a password field has focus.")
    }
}
