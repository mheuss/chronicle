import AppKit
import Carbon.HIToolbox

/// One system-wide shortcut from the Keyboard settings pane.
struct SymbolicHotKey: Equatable, Sendable {
    let keyCode: UInt32
    let carbonModifiers: UInt32
    let enabled: Bool
}

enum RuleResult: Equatable {
    case ok, needsTwoModifiers, reservedBySystem
}

/// Which combos may become the pause shortcut. Design Architectural Decision 5.
enum ShortcutRules {
    static func check(_ combo: PauseShortcutCombo, symbolic: [SymbolicHotKey]) -> RuleResult {
        guard combo.primaryModifierCount >= 2 else { return .needsTwoModifiers }
        let reserved = symbolic.contains {
            $0.enabled && $0.keyCode == combo.keyCode && $0.carbonModifiers == combo.carbonModifiers
        }
        return reserved ? .reservedBySystem : .ok
    }

    /// One `CopySymbolicHotKeys` entry. The header doesn't name the modifier
    /// encoding, so `carbonBits` reads either one.
    static func parse(_ entry: [String: Any]) -> SymbolicHotKey? {
        guard let code = (entry["kHISymbolicHotKeyCode"] as? NSNumber)?.uint32Value,
              let raw = (entry["kHISymbolicHotKeyModifiers"] as? NSNumber)?.uint32Value else { return nil }
        let enabled = (entry["kHISymbolicHotKeyEnabled"] as? NSNumber)?.boolValue ?? false
        return SymbolicHotKey(keyCode: code, carbonModifiers: carbonBits(raw), enabled: enabled)
    }

    /// A value with any of the ⌃⌥⇧⌘ Carbon bits is Carbon, even above 0xFFFF,
    /// where Carbon keeps its num lock and fn bits.
    static func carbonBits(_ raw: UInt32) -> UInt32 {
        let carbon = UInt32(controlKey | optionKey | shiftKey | cmdKey)
        guard raw > 0xFFFF, raw & carbon == 0 else { return raw & carbon }
        return PauseShortcutCombo.carbonModifiers(NSEvent.ModifierFlags(rawValue: UInt(raw)))
    }

    /// The raw `CopySymbolicHotKeys` entries, or none when the call fails. Main
    /// actor, because the header marks the call not thread safe.
    @MainActor
    static func systemSymbolicHotKeyEntries() -> [[String: Any]] {
        var array: Unmanaged<CFArray>?
        guard CopySymbolicHotKeys(&array) == noErr,
              let list = array?.takeRetainedValue() as? [Any] else { return [] }
        return list.compactMap { $0 as? [String: Any] }
    }

    /// The system shortcuts, or an empty list when the call fails.
    @MainActor
    static func systemSymbolicHotKeys() -> [SymbolicHotKey] {
        systemSymbolicHotKeyEntries().compactMap(parse)
    }
}
