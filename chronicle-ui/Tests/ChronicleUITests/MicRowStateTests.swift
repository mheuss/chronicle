import Testing
@testable import ChronicleUI

@Suite(.watchdog)
struct MicRowStateTests {
    private func row(_ permission: HelperPermission?, _ status: StatusResponse?,
                     connected: Bool = true, mark: MicOperationMark = .none) -> MicRowState {
        MicRowState.from(permission: permission, status: status, connected: connected, mark: mark)
    }

    private func disabled(_ caption: String, button: Bool = false) -> MicRowState {
        MicRowState(isOn: false, isEnabled: false, caption: caption, showsSettingsButton: button)
    }

    @Test func notConnected() {
        #expect(row(.authorized, statusWithMic(.on), connected: false)
            == disabled(MicRowState.notConnectedCaption()))
    }

    @Test func loadingWhenPermissionStatusOrAudioIsMissing() {
        let checking = disabled("Checking the microphone…")
        #expect(row(nil, statusWithMic(.off)) == checking)
        #expect(row(.authorized, nil) == checking)
        #expect(row(.authorized, statusWithCapture(state: "running", paused: false)) == checking)
    }

    @Test func unavailableShowsTheDaemonsMicStateDisabled() {
        let caption = "Chronicle couldn't check microphone access. Close and reopen Settings to check again."
        #expect(row(.unavailable, statusWithMic(.on))
            == MicRowState(isOn: true, isEnabled: false, caption: caption, showsSettingsButton: false))
        #expect(row(.unavailable, statusWithMic(.noDevice))
            == MicRowState(isOn: true, isEnabled: false, caption: caption, showsSettingsButton: false))
        #expect(row(.unavailable, statusWithMic(.off)) == disabled(caption))
        #expect(row(.unavailable, statusWithMic(.error)) == disabled(caption))
    }

    @Test func denied() {
        #expect(row(.denied, statusWithMic(.on)) == disabled(
            "Chronicle doesn't have microphone access. Turn it on in System Settings → Privacy & Security → Microphone.",
            button: true))
    }

    @Test func restricted() {
        #expect(row(.restricted, statusWithMic(.off)) == disabled(
            "Microphone access is restricted on this Mac, for example by a device management profile."))
    }

    @Test func paused() {
        #expect(row(.authorized, statusWithMic(.off, paused: true))
            == disabled("Capture is paused. Resume capture to change the microphone."))
    }

    @Test func unknownMicState() {
        #expect(row(.authorized, statusWithMic(.unknown))
            == disabled("This version of Chronicle can't read the microphone state. Update Chronicle."))
    }

    @Test func rejectedOperation() {
        #expect(row(.authorized, statusWithMic(.off), mark: .rejected) == MicRowState(
            isOn: false, isEnabled: true, caption: "Couldn't change the microphone. Try again.",
            showsSettingsButton: false))
    }

    @Test func unconfirmedOperation() {
        #expect(row(.authorized, statusWithMic(.on), mark: .unconfirmed) == MicRowState(
            isOn: true, isEnabled: true,
            caption: "Chronicle hasn't confirmed the microphone change yet.",
            showsSettingsButton: false))
    }

    @Test func savedOnWithNoDeviceShowsOnAndCanBeTurnedOff() {
        let saved = MicRowState(
            isOn: true, isEnabled: true,
            caption: "Chronicle found no microphone. Connect one, then turn this off and on again.",
            showsSettingsButton: false)
        #expect(row(.authorized, statusWithMic(.noDevice)) == saved)
        #expect(row(.authorized, statusWithMic(.noDevice), mark: .noDevice) == saved)
    }

    @Test(arguments: [
        (MicOperationMark.rejected, "Couldn't change the microphone. Try again."),
        (.unconfirmed, "Chronicle hasn't confirmed the microphone change yet."),
    ])
    func aFailedOffWithNoDeviceKeepsItsOwnMessage(mark: MicOperationMark, caption: String) {
        #expect(row(.authorized, statusWithMic(.noDevice), mark: mark) == MicRowState(
            isOn: true, isEnabled: true, caption: caption, showsSettingsButton: false))
    }

    @Test(arguments: [HelperPermission.authorized, .notDetermined])
    func aTurnOnThatFoundNoDeviceShowsOff(permission: HelperPermission) {
        for micState in [MicState.off, .error, .permissionDenied] {
            #expect(row(permission, statusWithMic(micState), mark: .noDevice) == MicRowState(
                isOn: false, isEnabled: true,
                caption: "No microphone is connected. Connect one, then try again.",
                showsSettingsButton: false))
        }
    }

    @Test func aLiveMicShowsOnWhateverTheNoDeviceMarkSays() {
        #expect(row(.authorized, statusWithMic(.on), mark: .noDevice) == MicRowState(
            isOn: true, isEnabled: true, caption: nil, showsSettingsButton: false))
    }

    @Test func aMissingGrantStillShowsTheNoDeviceMessageOverStatusOn() {
        #expect(row(.notDetermined, statusWithMic(.on), mark: .noDevice) == MicRowState(
            isOn: false, isEnabled: true,
            caption: "No microphone is connected. Connect one, then try again.",
            showsSettingsButton: false))
    }

    @Test func notDetermined() {
        #expect(row(.notDetermined, statusWithMic(.off)) == MicRowState(
            isOn: false, isEnabled: true,
            caption: "Chronicle asks for microphone access when you turn this on.",
            showsSettingsButton: false))
    }

    @Test(arguments: [
        (MicState.on, true, nil as String?),
        (.off, false, nil),
        (.error, false, "The microphone couldn't start."),
        (.permissionDenied, false, nil),
    ])
    func authorized(micState: MicState, isOn: Bool, caption: String?) {
        #expect(row(.authorized, statusWithMic(micState)) == MicRowState(
            isOn: isOn, isEnabled: true, caption: caption, showsSettingsButton: false))
    }

    // Each input matches two rows, so the earlier row must win.
    @Test func firstMatchingRowWins() {
        let rejected = MicRowState(
            isOn: false, isEnabled: true, caption: "Couldn't change the microphone. Try again.",
            showsSettingsButton: false)
        #expect(row(nil, nil, connected: false) == disabled(MicRowState.notConnectedCaption()))
        #expect(row(.denied, statusWithMic(.on, paused: true)) == disabled(
            "Chronicle doesn't have microphone access. Turn it on in System Settings → Privacy & Security → Microphone.",
            button: true))
        #expect(row(.authorized, statusWithMic(.unknown, paused: true))
            == disabled("Capture is paused. Resume capture to change the microphone."))
        #expect(row(.authorized, statusWithMic(.unknown), mark: .rejected)
            == disabled("This version of Chronicle can't read the microphone state. Update Chronicle."))
        #expect(row(.authorized, statusWithMic(.unknown), mark: .noDevice)
            == disabled("This version of Chronicle can't read the microphone state. Update Chronicle."))
        #expect(row(.denied, statusWithMic(.noDevice), mark: .noDevice)
            == disabled(MicRowState.deniedCaption, button: true))
        for (micState, mark) in [(MicState.off, MicOperationMark.noDevice), (.noDevice, .none), (.noDevice, .noDevice)] {
            #expect(row(.authorized, statusWithMic(micState, paused: true), mark: mark)
                == disabled("Capture is paused. Resume capture to change the microphone."))
        }
        #expect(row(.unavailable, statusWithMic(.off), mark: .noDevice)
            == disabled("Chronicle couldn't check microphone access. Close and reopen Settings to check again."))
        #expect(row(.notDetermined, statusWithMic(.noDevice), mark: .noDevice) == MicRowState(
            isOn: false, isEnabled: true,
            caption: "Chronicle asks for microphone access when you turn this on.", showsSettingsButton: false))
        #expect(row(.notDetermined, statusWithMic(.off), mark: .rejected) == rejected)
        #expect(row(.authorized, statusWithMic(.error), mark: .rejected) == rejected)
    }

    @Test func aMissingGrantNeverRendersOn() {
        for permission in [HelperPermission.denied, .restricted, .notDetermined] {
            #expect(!row(permission, statusWithMic(.on)).isOn)
            #expect(!row(permission, statusWithMic(.noDevice)).isOn)
        }
    }
}
