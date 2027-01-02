import Carbon.HIToolbox
import os

/// Registers the one global hot key the app has.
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

    /// The handler takes only this hot key's ID and leaves any other to the
    /// next handler. It passes this object's address into its Task as a
    /// Sendable integer.
    private func installHandlerOnce() -> OSStatus {
        guard handler == nil else { return noErr }
        var spec = EventTypeSpec(eventClass: OSType(kEventClassKeyboard), eventKind: UInt32(kEventHotKeyPressed))
        // Retained for the app's life, so the handler's address can't go stale.
        // Don't release it once the handler is in.
        let retained = Unmanaged.passRetained(self)
        let address = UInt(bitPattern: retained.toOpaque())
        let status = InstallEventHandler(
            GetApplicationEventTarget(),
            { _, event, userData in
                guard let event, let userData else { return OSStatus(eventNotHandledErr) }
                var id = EventHotKeyID()
                let read = GetEventParameter(
                    event, EventParamName(kEventParamDirectObject), EventParamType(typeEventHotKeyID),
                    nil, MemoryLayout<EventHotKeyID>.size, nil, &id)
                guard read == noErr, id.signature == 0x4348_5270, id.id == 1 else {
                    return OSStatus(eventNotHandledErr)
                }
                let address = UInt(bitPattern: userData)
                Task { @MainActor in
                    guard let pointer = UnsafeRawPointer(bitPattern: address) else { return }
                    Unmanaged<HotKeyRegistration>.fromOpaque(pointer).takeUnretainedValue().onPress?()
                }
                return noErr
            },
            1, &spec, UnsafeMutableRawPointer(bitPattern: address), &handler)
        if status != noErr {
            retained.release()
            Self.logger.error("pause shortcut handler install failed: \(status, privacy: .public)")
        }
        return status
    }
}
