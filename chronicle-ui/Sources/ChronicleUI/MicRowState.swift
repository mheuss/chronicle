import Foundation

/// The outcome of the last microphone operation, shown until the next toggle
/// or a re-check that finds the mic state or the permission read changed
/// (design §2.3). `MicController.statusReplied` can also clear an
/// unconfirmed off. `noDevice` clears by `MicController.clearNoDeviceMark`.
enum MicOperationMark: Equatable, Sendable {
    case none, rejected, unconfirmed
    /// A turn-on found no input device.
    case noDevice
}

/// The Settings Microphone row. `from` checks its cases top to bottom, and the
/// first match wins.
struct MicRowState: Equatable {
    let isOn: Bool
    let isEnabled: Bool
    let caption: String?
    let showsSettingsButton: Bool

    static let settingsURL = URL(
        string: "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone")!

    static let deniedCaption =
        "Chronicle doesn't have microphone access. Turn it on in System Settings → Privacy & Security → Microphone."
    static let restrictedCaption =
        "Microphone access is restricted on this Mac, for example by a device management profile."

    static let savedNoDeviceCaption =
        "Chronicle found no microphone. Connect one, then turn this off and on again."
    static let noDeviceCaption = "No microphone is connected. Connect one, then try again."

    /// Shared with the capture rows (design §6.2, BR14).
    static func notConnectedCaption() -> String {
        CaptureAvailabilityCopy.notRunning
    }

    static func from(permission: HelperPermission?, status: StatusResponse?,
                     connected: Bool, mark: MicOperationMark) -> MicRowState {
        func disabled(_ caption: String, button: Bool = false, isOn: Bool = false) -> MicRowState {
            MicRowState(isOn: isOn, isEnabled: false, caption: caption, showsSettingsButton: button)
        }
        func enabled(_ isOn: Bool, _ caption: String?) -> MicRowState {
            MicRowState(isOn: isOn, isEnabled: true, caption: caption, showsSettingsButton: false)
        }

        guard connected else { return disabled(notConnectedCaption()) }
        guard let permission, let micState = status?.data.audio?.micState else {
            return disabled("Checking the microphone…")
        }
        switch permission {
        case .unavailable:
            // A failed UI read must not hide a live or saved-on mic. A revoke
            // since the daemon's last check can still show as on here.
            return disabled(
                "Chronicle couldn't check microphone access. Close and reopen Settings to check again.",
                isOn: micState == .on || micState == .noDevice)
        case .denied:
            return disabled(deniedCaption, button: true)
        case .restricted:
            return disabled(restrictedCaption)
        case .authorized, .notDetermined:
            break
        }
        if status?.data.capture?.paused == true {
            return disabled("Capture is paused. Resume capture to change the microphone.")
        }
        let stateCaption: String?
        switch micState {
        case .unknown:
            return disabled("This version of Chronicle can't read the microphone state. Update Chronicle.")
        case .error:
            stateCaption = "The microphone couldn't start."
        case .noDevice:
            stateCaption = savedNoDeviceCaption
        case .on, .off, .permissionDenied:
            stateCaption = nil
        }
        let isOn = permission == .authorized && (micState == .on || micState == .noDevice)
        switch mark {
        case .rejected: return enabled(isOn, "Couldn't change the microphone. Try again.")
        case .unconfirmed: return enabled(isOn, "Chronicle hasn't confirmed the microphone change yet.")
        // With access granted, a live mic must show as on, even with a stale mark.
        case .noDevice where !isOn && micState != .noDevice: return enabled(false, noDeviceCaption)
        case .noDevice, .none: break
        }
        if permission == .notDetermined {
            return enabled(false, "Chronicle asks for microphone access when you turn this on.")
        }
        return enabled(isOn, stateCaption)
    }
}
