import Carbon.HIToolbox
import os

/// Registers the one global hot key the app has. A fake stands in for tests.
@MainActor
protocol HotKeyRegistering: AnyObject {
    var onPress: (@MainActor () -> Void)? { get set }
    /// Replaces any earlier registration. Returns the Carbon status.
    func register(_ combo: PauseShortcutCombo) -> OSStatus
    func unregister()
}

/// `RegisterEventHotKey` with no options, which is non-exclusive. Design
/// Architectural Decision 1.
@MainActor
final class HotKeyRegistration: HotKeyRegistering {
    private static let logger = Logger(subsystem: "dev.heuss.chronicle", category: "ui")
    /// 'CHRp'
    private static let signature: OSType = 0x4348_5270

    var onPress: (@MainActor () -> Void)?
    private var hotKey: EventHotKeyRef?
    private var handler: EventHandlerRef?

    func register(_ combo: PauseShortcutCombo) -> OSStatus {
        let installed = installHandlerOnce()
        guard installed == noErr else { return installed }
        unregister()
        var ref: EventHotKeyRef?
        let status = RegisterEventHotKey(
            combo.keyCode, combo.carbonModifiers,
            EventHotKeyID(signature: Self.signature, id: 1),
            GetApplicationEventTarget(), 0, &ref)
        if status == noErr { hotKey = ref }
        return status
    }

    func unregister() {
        if let hotKey { UnregisterEventHotKey(hotKey) }
        hotKey = nil
    }

    /// The app has one hot key, so the handler doesn't read the event's ID.
    /// The handler passes this object's address into its Task as an integer,
    /// which is Sendable. The model owns this object for the app's life, so
    /// that address stays valid.
    /// Returns the install status, or `noErr` when the handler is already installed.
    private func installHandlerOnce() -> OSStatus {
        guard handler == nil else { return noErr }
        var spec = EventTypeSpec(eventClass: OSType(kEventClassKeyboard), eventKind: UInt32(kEventHotKeyPressed))
        let address = UInt(bitPattern: Unmanaged.passUnretained(self).toOpaque())
        let status = InstallEventHandler(
            GetApplicationEventTarget(),
            { _, _, userData in
                guard let userData else { return OSStatus(eventNotHandledErr) }
                let address = UInt(bitPattern: userData)
                Task { @MainActor in
                    guard let pointer = UnsafeRawPointer(bitPattern: address) else { return }
                    Unmanaged<HotKeyRegistration>.fromOpaque(pointer).takeUnretainedValue().onPress?()
                }
                return noErr
            },
            1, &spec, UnsafeMutableRawPointer(bitPattern: address), &handler)
        if status != noErr {
            Self.logger.error("pause shortcut handler install failed: \(status, privacy: .public)")
        }
        return status
    }
}
