enum OnboardingStep: Equatable, Sendable {
    case screenRecording, microphone

    static func firstUnsettled(screenRecordingDone: Bool) -> OnboardingStep {
        screenRecordingDone ? .microphone : .screenRecording
    }
}

/// What the Screen Recording step shows (CHR-94 design §3.2). The helper
/// prints only authorized or denied, so the other words read as needed.
enum ScreenRecordingStepState: Equatable, Sendable {
    case needed, unverified
    /// No read yet. Shows no status line, unlike a read that failed.
    case checking
    case done(captureStarted: Bool)

    static func from(read: HelperPermission?, captureRunning: Bool) -> ScreenRecordingStepState {
        switch read {
        case .authorized: .done(captureStarted: captureRunning)
        case .denied, .notDetermined, .restricted: .needed
        case .unavailable: .unverified
        case nil: .checking
        }
    }

    var isDone: Bool {
        if case .done = self { true } else { false }
    }
}

/// What the microphone step shows. `from` checks its cases top to bottom, and
/// the first match wins.
enum MicStepState: Equatable, Sendable {
    case locked
    case alreadyOn, skipped, savedOn
    /// The mic is saved on, but the daemon found no input device.
    case savedNoDevice
    case noAccess(restricted: Bool)
    case working(turningOn: Bool)
    case noDaemon(backgroundOff: Bool)
    /// The last turn-on, here or in Settings, found no input device.
    case noDevice
    case ready

    struct Inputs: Equatable, Sendable {
        var screenRecordingDone: Bool
        var permission: HelperPermission?
        var micState: MicState?
        var skipped: Bool
        var turnOnSucceeded: Bool
        var foundNoDevice: Bool
        var busy: Bool
        var turningOn: Bool
        var connected: Bool
        var backgroundEnabled: Bool
    }

    static func from(_ i: Inputs) -> MicStepState {
        guard i.screenRecordingDone else { return .locked }
        if i.permission == .authorized && i.micState == .on { return .alreadyOn }
        if i.micState == .noDevice && !refusals.contains(i.permission) { return .savedNoDevice }
        if i.skipped { return .skipped }
        if i.permission == .denied { return .noAccess(restricted: false) }
        if i.permission == .restricted { return .noAccess(restricted: true) }
        if i.turnOnSucceeded && i.permission == .authorized { return .savedOn }
        if i.busy || i.turningOn { return .working(turningOn: i.turningOn) }
        if !i.connected { return .noDaemon(backgroundOff: !i.backgroundEnabled) }
        return i.foundNoDevice ? .noDevice : .ready
    }

    /// Reads that make the daemon clear the saved setting.
    private static let refusals: Set<HelperPermission?> = [.denied, .restricted, .notDetermined]

    var allowsTurnOn: Bool { self == .ready || self == .noDevice }

    var allowsSkip: Bool {
        switch self {
        case .locked, .working: false
        default: true
        }
    }

    var isSettled: Bool {
        switch self {
        case .alreadyOn, .skipped, .savedOn, .savedNoDevice, .noAccess: true
        case .locked, .working, .noDaemon, .noDevice, .ready: false
        }
    }
}

enum OnboardingProgress {
    /// Done needs Screen Recording and a settled microphone step (BR11).
    static func canFinish(screenRecording: HelperPermission?, mic: MicStepState) -> Bool {
        screenRecording == .authorized && mic.isSettled
    }
}
