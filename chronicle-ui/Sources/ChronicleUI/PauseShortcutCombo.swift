import AppKit
import Carbon.HIToolbox
import Foundation

/// One recorded pause shortcut: the key, its Carbon modifier bits, and the
/// name the key had when it was recorded.
struct PauseShortcutCombo: Codable, Equatable, Sendable {
    static let defaultsKey = "pauseShortcut"

    let keyCode: UInt32
    let carbonModifiers: UInt32
    /// Shown only when the current layout can't name the key.
    let keyLabel: String

    init(keyCode: UInt32, carbonModifiers: UInt32, keyLabel: String) {
        self.keyCode = keyCode
        self.carbonModifiers = carbonModifiers
        self.keyLabel = keyLabel
    }

    init(keyCode: UInt16, flags: NSEvent.ModifierFlags, characters: String?) {
        self.init(
            keyCode: UInt32(keyCode),
            carbonModifiers: Self.carbonModifiers(flags),
            keyLabel: (characters ?? "").uppercased())
    }

    init(event: NSEvent) {
        self.init(keyCode: event.keyCode, flags: event.modifierFlags, characters: event.charactersIgnoringModifiers)
    }

    /// ⌃, ⌥, ⇧ and ⌘ as Carbon bits. Other flags are dropped.
    static func carbonModifiers(_ flags: NSEvent.ModifierFlags) -> UInt32 {
        var bits: UInt32 = 0
        if flags.contains(.control) { bits |= UInt32(controlKey) }
        if flags.contains(.option) { bits |= UInt32(optionKey) }
        if flags.contains(.shift) { bits |= UInt32(shiftKey) }
        if flags.contains(.command) { bits |= UInt32(cmdKey) }
        return bits
    }

    /// How many of ⌃, ⌥ and ⌘ the combo holds.
    var primaryModifierCount: Int {
        [controlKey, optionKey, cmdKey].filter { carbonModifiers & UInt32($0) != 0 }.count
    }

    static func load(from defaults: UserDefaults) -> PauseShortcutCombo? {
        guard let data = defaults.data(forKey: defaultsKey) else { return nil }
        return try? JSONDecoder().decode(PauseShortcutCombo.self, from: data)
    }

    func save(to defaults: UserDefaults) {
        defaults.set(try? JSONEncoder().encode(self), forKey: Self.defaultsKey)
    }

    static func remove(from defaults: UserDefaults) {
        defaults.removeObject(forKey: defaultsKey)
    }
}
