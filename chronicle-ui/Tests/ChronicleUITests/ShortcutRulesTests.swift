import AppKit
import Carbon.HIToolbox
import Testing
@testable import ChronicleUI

@Suite("Shortcut rules", .watchdog)
struct ShortcutRulesTests {
    private static let p = UInt32(kVK_ANSI_P)
    private static let commandShift = UInt32(cmdKey | shiftKey)

    private static func combo(_ modifiers: Int) -> PauseShortcutCombo {
        PauseShortcutCombo(keyCode: p, carbonModifiers: UInt32(modifiers), keyLabel: "P")
    }

    @Test(arguments: [optionKey, optionKey | shiftKey, controlKey, cmdKey, cmdKey | shiftKey])
    func oneModifierIsRefused(_ modifiers: Int) {
        #expect(ShortcutRules.check(Self.combo(modifiers), symbolic: []) == .needsTwoModifiers)
    }

    @Test(arguments: [controlKey | optionKey, optionKey | cmdKey, controlKey | cmdKey, controlKey | optionKey | shiftKey])
    func twoModifiersAreAccepted(_ modifiers: Int) {
        #expect(ShortcutRules.check(Self.combo(modifiers), symbolic: []) == .ok)
    }

    @Test func enabledSystemMatchIsRefused() {
        let system = [SymbolicHotKey(keyCode: Self.p, carbonModifiers: UInt32(controlKey | optionKey), enabled: true)]
        #expect(ShortcutRules.check(Self.combo(controlKey | optionKey), symbolic: system) == .reservedBySystem)
    }

    @Test func disabledSystemMatchIsAccepted() {
        let system = [SymbolicHotKey(keyCode: Self.p, carbonModifiers: UInt32(controlKey | optionKey), enabled: false)]
        #expect(ShortcutRules.check(Self.combo(controlKey | optionKey), symbolic: system) == .ok)
    }

    @Test func carbonEncodedSampleParses() {
        let entry: [String: Any] = [
            "kHISymbolicHotKeyCode": NSNumber(value: 20),
            "kHISymbolicHotKeyModifiers": NSNumber(value: Self.commandShift),
            "kHISymbolicHotKeyEnabled": NSNumber(value: true),
        ]
        #expect(ShortcutRules.parse(entry) == SymbolicHotKey(keyCode: 20, carbonModifiers: Self.commandShift, enabled: true))
    }

    @Test func nsEventEncodedSampleParses() {
        let flags = NSEvent.ModifierFlags([.command, .shift]).rawValue
        let entry: [String: Any] = [
            "kHISymbolicHotKeyCode": NSNumber(value: 20),
            "kHISymbolicHotKeyModifiers": NSNumber(value: flags),
            "kHISymbolicHotKeyEnabled": NSNumber(value: true),
        ]
        #expect(ShortcutRules.parse(entry) == SymbolicHotKey(keyCode: 20, carbonModifiers: Self.commandShift, enabled: true))
    }

    @Test func carbonValueWithTheFnBitStaysCarbon() {
        #expect(ShortcutRules.carbonBits(0x21800) == UInt32(controlKey | optionKey))
    }

    @Test func entryWithoutKeyCodeIsSkipped() {
        #expect(ShortcutRules.parse(["kHISymbolicHotKeyModifiers": NSNumber(value: 0)]) == nil)
    }

    /// Report only. A user can remap ⌘⇧3, so the two pure sample tests above
    /// pin the encoding. The raw values show which encoding this Mac uses.
    @Test @MainActor func liveListIsReported() {
        let raw = ShortcutRules.systemSymbolicHotKeyEntries()
            .filter { ($0["kHISymbolicHotKeyCode"] as? NSNumber)?.intValue == 20 }
            .map { String((($0["kHISymbolicHotKeyModifiers"] as? NSNumber)?.uint32Value ?? 0), radix: 16) }
        print("ShortcutRulesTests: raw key code 20 modifier values on this Mac, hex: \(raw)")
        let threes = ShortcutRules.systemSymbolicHotKeys().filter { $0.keyCode == 20 }
        print("ShortcutRulesTests: key code 20 entries on this Mac: \(threes)")
        if !threes.contains(where: { $0.carbonModifiers == Self.commandShift }) {
            print("ShortcutRulesTests: no ⌘⇧3 entry here. Encoding not checked live.")
        }
    }
}
