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
    /// encoding, so a value above 0xFFFF is read as NSEvent flags.
    static func parse(_ entry: [String: Any]) -> SymbolicHotKey? {
        guard let code = (entry["kHISymbolicHotKeyCode"] as? NSNumber)?.uint32Value,
              let raw = (entry["kHISymbolicHotKeyModifiers"] as? NSNumber)?.uint32Value else { return nil }
        let enabled = (entry["kHISymbolicHotKeyEnabled"] as? NSNumber)?.boolValue ?? false
        return SymbolicHotKey(keyCode: code, carbonModifiers: carbonBits(raw), enabled: enabled)
    }

    static func carbonBits(_ raw: UInt32) -> UInt32 {
        guard raw > 0xFFFF else { return raw & UInt32(controlKey | optionKey | shiftKey | cmdKey) }
        return PauseShortcutCombo.carbonModifiers(NSEvent.ModifierFlags(rawValue: UInt(raw)))
    }

    /// The system shortcuts, or an empty list when the call fails.
    static func systemSymbolicHotKeys() -> [SymbolicHotKey] {
        var array: Unmanaged<CFArray>?
        guard CopySymbolicHotKeys(&array) == noErr,
              let list = array?.takeRetainedValue() as? [[String: Any]] else { return [] }
        return list.compactMap(parse)
    }
}
