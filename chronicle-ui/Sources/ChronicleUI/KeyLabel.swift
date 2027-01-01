import Carbon.HIToolbox
import Foundation

/// The name a key has on the current keyboard layout. Main actor, because the
/// TIS calls behind `currentLayout` are.
@MainActor
enum KeyLabel {
    typealias Translate = @MainActor (UInt32) -> String?

    /// Keys that print nothing, or print something that isn't a name.
    static let fixed: [Int: String] = [
        kVK_F1: "F1", kVK_F2: "F2", kVK_F3: "F3", kVK_F4: "F4", kVK_F5: "F5",
        kVK_F6: "F6", kVK_F7: "F7", kVK_F8: "F8", kVK_F9: "F9", kVK_F10: "F10",
        kVK_F11: "F11", kVK_F12: "F12", kVK_F13: "F13", kVK_F14: "F14", kVK_F15: "F15",
        kVK_F16: "F16", kVK_F17: "F17", kVK_F18: "F18", kVK_F19: "F19", kVK_F20: "F20",
        kVK_LeftArrow: "←", kVK_RightArrow: "→", kVK_UpArrow: "↑", kVK_DownArrow: "↓",
        kVK_Space: "Space", kVK_Return: "↩", kVK_Tab: "⇥", kVK_Delete: "⌫",
        kVK_ForwardDelete: "⌦", kVK_Home: "↖", kVK_End: "↘", kVK_PageUp: "⇞",
        kVK_PageDown: "⇟", kVK_Escape: "⎋", kVK_ANSI_KeypadEnter: "⌤", kVK_Help: "Help",
        kVK_ANSI_KeypadClear: "⌧",
    ]

    static func name(keyCode: UInt32, stored: String, translate: Translate = currentLayout) -> String {
        if let name = fixed[Int(keyCode)] { return name }
        if let text = translate(keyCode), let first = text.unicodeScalars.first,
           !CharacterSet.controlCharacters.contains(first) {
            return text.uppercased()
        }
        return stored
    }

    /// `UCKeyTranslate` on the current layout with no modifiers. Nil when the
    /// layout has no Unicode data or the key types nothing.
    static func currentLayout(_ keyCode: UInt32) -> String? {
        guard let source = TISCopyCurrentKeyboardLayoutInputSource()?.takeRetainedValue(),
              let raw = TISGetInputSourceProperty(source, kTISPropertyUnicodeKeyLayoutData) else { return nil }
        let data = Unmanaged<CFData>.fromOpaque(raw).takeUnretainedValue() as Data
        var deadKeys: UInt32 = 0
        var length = 0
        var chars = [UniChar](repeating: 0, count: 4)
        let status = data.withUnsafeBytes { buffer -> OSStatus in
            guard let layout = buffer.baseAddress?.assumingMemoryBound(to: UCKeyboardLayout.self) else {
                return OSStatus(paramErr)
            }
            return UCKeyTranslate(
                layout, UInt16(keyCode), UInt16(kUCKeyActionDisplay), 0, UInt32(LMGetKbdType()),
                OptionBits(kUCKeyTranslateNoDeadKeysMask), &deadKeys, chars.count, &length, &chars)
        }
        guard status == noErr, length > 0 else { return nil }
        return String(utf16CodeUnits: chars, count: length)
    }
}

extension PauseShortcutCombo {
    /// The modifier glyphs in the order ⌃⌥⇧⌘, then the key's name.
    @MainActor
    func displayString(translate: KeyLabel.Translate = KeyLabel.currentLayout) -> String {
        var text = ""
        if carbonModifiers & UInt32(controlKey) != 0 { text += "⌃" }
        if carbonModifiers & UInt32(optionKey) != 0 { text += "⌥" }
        if carbonModifiers & UInt32(shiftKey) != 0 { text += "⇧" }
        if carbonModifiers & UInt32(cmdKey) != 0 { text += "⌘" }
        return text + KeyLabel.name(keyCode: keyCode, stored: keyLabel, translate: translate)
    }
}
