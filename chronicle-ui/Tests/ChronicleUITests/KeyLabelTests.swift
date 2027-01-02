import Carbon.HIToolbox
import Testing
@testable import ChronicleUI

@Suite("Key label", .watchdog)
@MainActor
struct KeyLabelTests {
    private let p = UInt32(kVK_ANSI_P)

    @Test func fixedTableNamesF5WithoutTranslating() {
        let name = KeyLabel.name(keyCode: UInt32(kVK_F5), stored: "x") { _ in
            Issue.record("translate was called")
            return nil
        }
        #expect(name == "F5")
    }

    @Test(arguments: [(kVK_ANSI_KeypadEnter, "⌤"), (kVK_Help, "Help"), (kVK_ANSI_KeypadClear, "⌧")])
    func keypadAndHelpKeysHaveFixedNames(_ key: Int, _ expected: String) {
        #expect(KeyLabel.name(keyCode: UInt32(key), stored: "\u{3}") { _ in "\u{3}" } == expected)
    }

    @Test func translatedLetterIsUppercased() {
        #expect(KeyLabel.name(keyCode: p, stored: "X") { _ in "p" } == "P")
    }

    @Test func controlCharacterFallsBackToStored() {
        #expect(KeyLabel.name(keyCode: p, stored: "P") { _ in "\u{10}" } == "P")
    }

    @Test func nilTranslationFallsBackToStored() {
        #expect(KeyLabel.name(keyCode: p, stored: "P") { _ in nil } == "P")
    }

    @Test func layoutSwitchChangesTheName() {
        let code = UInt32(kVK_ANSI_Q)
        let qwerty = KeyLabel.name(keyCode: code, stored: "Q") { _ in "q" }
        let azerty = KeyLabel.name(keyCode: code, stored: "Q") { _ in "a" }
        #expect(qwerty == "Q")
        #expect(azerty == "A")
    }

    @Test func displayOrderIsControlOptionShiftCommand() {
        let combo = PauseShortcutCombo(keyCode: p, carbonModifiers: UInt32(cmdKey | shiftKey | optionKey | controlKey), keyLabel: "P")
        #expect(combo.displayString { _ in "p" } == "⌃⌥⇧⌘P")
    }
}
