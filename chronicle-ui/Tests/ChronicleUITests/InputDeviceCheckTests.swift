import CoreAudio
import Testing
@testable import ChronicleUI

@Suite(.watchdog)
struct InputDeviceCheckTests {
    @Test func aRealIdIsPresent() {
        #expect(InputDeviceCheck.from(status: noErr, size: 4, device: 67) == .present)
    }

    @Test func onlyAGoodReadOfNoDeviceIsAbsent() {
        #expect(InputDeviceCheck.from(status: noErr, size: 4, device: 0) == .absent)
    }

    @Test func anErrorOrAWrongSizeIsUnreadable() {
        #expect(InputDeviceCheck.from(status: -1, size: 4, device: 0) == .unreadable)
        #expect(InputDeviceCheck.from(status: noErr, size: 2, device: 67) == .unreadable)
        #expect(InputDeviceCheck.from(status: noErr, size: 0, device: 0) == .unreadable)
    }
}
