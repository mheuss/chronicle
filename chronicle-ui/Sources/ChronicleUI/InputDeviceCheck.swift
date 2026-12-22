import CoreAudio

/// Whether macOS has a default input device. The read needs no permission.
enum InputDeviceCheck: Equatable, Sendable {
    case present, absent
    /// The read failed, which says nothing about the hardware.
    case unreadable

    static func read() -> InputDeviceCheck {
        var address = AudioObjectPropertyAddress(
            mSelector: kAudioHardwarePropertyDefaultInputDevice,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain)
        var device = AudioObjectID(kAudioObjectUnknown)
        var size = UInt32(MemoryLayout<AudioObjectID>.size)
        let status = AudioObjectGetPropertyData(
            AudioObjectID(kAudioObjectSystemObject), &address, 0, nil, &size, &device)
        return from(status: status, size: size, device: device)
    }

    static func from(status: OSStatus, size: UInt32, device: AudioObjectID) -> InputDeviceCheck {
        guard status == noErr, size == UInt32(MemoryLayout<AudioObjectID>.size) else { return .unreadable }
        return device == AudioObjectID(kAudioObjectUnknown) ? .absent : .present
    }
}
