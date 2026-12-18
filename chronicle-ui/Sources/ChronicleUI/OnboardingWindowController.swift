import Foundation
import Observation
import os

/// Shows the onboarding window, or brings it forward when it is open.
@MainActor
protocol OnboardingPresenter: AnyObject {
    func present(_ controller: OnboardingWindowController)
    /// Closes the window if it is open. That close calls `didClose()`
    /// before returning.
    func close()
}

/// Owns the onboarding key and decides when the window opens (CHR-94
/// design §1, §2.1).
@MainActor @Observable
final class OnboardingWindowController {
    private static let logger = Logger(subsystem: "dev.heuss.chronicle", category: "ui")

    private(set) var state: OnboardingState?
    private(set) var isOpen = false
    let model: OnboardingModel

    @ObservationIgnored private let reader: ScreenRecordingPermission
    @ObservationIgnored private let defaults: UserDefaults
    @ObservationIgnored private let presenter: OnboardingPresenter
    @ObservationIgnored private var launchChecked = false
    @ObservationIgnored private let now: @MainActor () -> ContinuousClock.Instant
    @ObservationIgnored private let sleep: @MainActor (Duration) async -> Void
    @ObservationIgnored private let readiness: (@MainActor () -> Bool)?

    static let waitDeadline: Duration = .seconds(2)
    static let waitTick: Duration = .milliseconds(50)
    static let nudgeSpacing: Duration = .milliseconds(250)

    init(model: OnboardingModel, reader: ScreenRecordingPermission,
         defaults: UserDefaults = .standard, presenter: OnboardingPresenter,
         now: @escaping @MainActor () -> ContinuousClock.Instant = { ContinuousClock.now },
         sleep: @escaping @MainActor (Duration) async -> Void = { try? await Task.sleep(for: $0) },
         readiness: (@MainActor () -> Bool)? = nil) {
        self.model = model
        self.reader = reader
        self.defaults = defaults
        self.presenter = presenter
        self.now = now
        self.sleep = sleep
        self.readiness = readiness
        state = Self.savedState(in: defaults)
    }

    /// Runs once per process. The key is read after the helper read returns,
    /// so a Fix… press during the read counts as `started` (design §1.2).
    func launchCheck() async {
        guard !launchChecked else { return }
        launchChecked = true
        let clock = ContinuousClock()
        let began = clock.now
        let read = await reader.read()
        let elapsed = began.duration(to: clock.now)
        Self.logger.debug("onboarding launch read: \(String(describing: read), privacy: .public) in \(String(describing: elapsed), privacy: .public)")
        let saved = Self.savedState(in: defaults)
        state = saved
        switch OnboardingLaunch.decide(state: saved, read: read) {
        case .stay: break
        case .markDone: save(.done)
        case .open: await open(.firstUnsettled(screenRecordingDone: read == .authorized), read: read)
        }
    }

    /// The popover's Finish row. The model's last read can be stale while the
    /// window is closed, so this takes a fresh one.
    func resume() async {
        let read = await reader.read()
        await open(.firstUnsettled(screenRecordingDone: read == .authorized), read: read)
    }

    func show(_ step: OnboardingStep, read: HelperPermission? = nil) {
        prepare(step, read: read)
        presenter.present(self)
    }

    /// Saves `started`, sets the focus and starts the model if the window was
    /// closed. Returns whether this open started it.
    @discardableResult
    private func prepare(_ step: OnboardingStep, read: HelperPermission?) -> Bool {
        if Self.savedState(in: defaults) == nil { save(.started) }
        model.focus = step
        guard !isOpen else { return false }
        isOpen = true
        model.start(seed: read)
        return true
    }

    /// The launch and resume opens. One that starts the window at the mic step
    /// waits for that step to be ready, so its first render matches a warm open.
    private func open(_ step: OnboardingStep, read: HelperPermission?) async {
        let fresh = prepare(step, read: read)
        if fresh && step == .microphone && model.waitsForDaemon {
            await awaitMicStepReady()
        }
        presenter.present(self)
    }

    private func isReady() -> Bool { readiness?() ?? model.readyToShowMicStep }

    /// Ends when the step is ready, when the Task is cancelled, or at the
    /// first pass at or after the deadline. Each sleep is cut to the time left.
    private func awaitMicStepReady() async {
        let end = now() + Self.waitDeadline
        var lastNudge: ContinuousClock.Instant?
        while !Task.isCancelled && !isReady() {
            let t = now()
            if t >= end { return }
            if lastNudge.map({ t - $0 >= Self.nudgeSpacing }) ?? true {
                model.nudgeReconnect()
                lastNudge = t
            }
            await sleep(min(Self.waitTick, t.duration(to: end)))
        }
    }

    /// The mic consent prompt hands focus back to the app that was in front,
    /// so the window comes forward again once the step finishes.
    func turnOnMic() async {
        await model.turnOnMic()
        if isOpen { presenter.present(self) }
    }

    func finish() {
        save(.done)
        presenter.close()
    }

    /// Close: leaves the key as it is.
    func close() {
        presenter.close()
    }

    func didClose() {
        isOpen = false
        model.stop()
    }

    private func save(_ new: OnboardingState) {
        defaults.set(new.rawValue, forKey: OnboardingState.key)
        state = new
    }

    private static func savedState(in defaults: UserDefaults) -> OnboardingState? {
        defaults.string(forKey: OnboardingState.key).flatMap(OnboardingState.init(rawValue:))
    }
}
