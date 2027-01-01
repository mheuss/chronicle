import AppKit
import Carbon.HIToolbox
import Foundation
import Testing
@testable import ChronicleUI

// One defaults domain, cleared before and after each test. The tests run one
// at a time so only one test uses it at any moment.
@Suite("Pause shortcut combo", .serialized, .watchdog)
final class PauseShortcutComboTests {
    private let suite = "dev.heuss.chronicle.tests.PauseShortcutCombo"

    init() {
        UserDefaults().removePersistentDomain(forName: suite)
    }

    deinit {
        UserDefaults().removePersistentDomain(forName: suite)
    }

    private func defaults() -> UserDefaults {
        UserDefaults(suiteName: suite)!
    }

    @Test func modifierFlagsMapToCarbonBits() {
        let bits = PauseShortcutCombo.carbonModifiers([.control, .option, .shift, .command])
        #expect(bits == UInt32(controlKey | optionKey | shiftKey | cmdKey))
    }

    @Test func capsLockAndFunctionAreIgnored() {
        #expect(PauseShortcutCombo.carbonModifiers([.capsLock, .function, .command]) == UInt32(cmdKey))
    }

    @Test func labelIsUppercasedCharacters() {
        let combo = PauseShortcutCombo(keyCode: UInt16(kVK_ANSI_P), flags: [.control, .option], characters: "p")
        #expect(combo.keyCode == UInt32(kVK_ANSI_P))
        #expect(combo.keyLabel == "P")
    }

    @Test func primaryModifierCountIgnoresShift() {
        let combo = PauseShortcutCombo(keyCode: UInt16(kVK_ANSI_P), flags: [.option, .shift], characters: "p")
        #expect(combo.primaryModifierCount == 1)
    }

    @Test func savedComboLoadsBack() {
        let store = defaults()
        let combo = PauseShortcutCombo(keyCode: UInt16(kVK_ANSI_P), flags: [.control, .option], characters: "p")
        combo.save(to: store)
        #expect(PauseShortcutCombo.load(from: store) == combo)
    }

    @Test func missingKeyLoadsNil() {
        #expect(PauseShortcutCombo.load(from: defaults()) == nil)
    }

    @Test func removeDeletesTheKey() {
        let store = defaults()
        PauseShortcutCombo(keyCode: 35, carbonModifiers: UInt32(controlKey | optionKey), keyLabel: "P").save(to: store)
        PauseShortcutCombo.remove(from: store)
        #expect(store.object(forKey: PauseShortcutCombo.defaultsKey) == nil)
    }
}
