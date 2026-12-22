import CoreAudio
import os

/// Whether macOS has a default input device. The read needs no permission.
enum InputDeviceCheck: Equatable, Sendable {
    case present, absent
    /// The read failed, which says nothing about the hardware.
    case unreadable

    private static let logger = Logger(subsystem: "dev.heuss.chronicle", category: "ui")

    static func read() -> InputDeviceCheck {
        var address = AudioObjectPropertyAddress(
            mSelector: kAudioHardwarePropertyDefaultInputDevice,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain)
        var device = AudioObjectID(kAudioObjectUnknown)
        var size = UInt32(MemoryLayout<AudioObjectID>.size)
        let status = AudioObjectGetPropertyData(
            AudioObjectID(kAudioObjectSystemObject), &address, 0, nil, &size, &device)
        let answer = from(status: status, size: size, device: device)
        if answer == .unreadable {
            logger.warning("default input device read failed: status \(status, privacy: .public), size \(size, privacy: .public)")
        }
        return answer
    }

    static func from(status: OSStatus, size: UInt32, device: AudioObjectID) -> InputDeviceCheck {
        guard status == noErr, size == UInt32(MemoryLayout<AudioObjectID>.size) else { return .unreadable }
        return device == AudioObjectID(kAudioObjectUnknown) ? .absent : .present
    }
}
