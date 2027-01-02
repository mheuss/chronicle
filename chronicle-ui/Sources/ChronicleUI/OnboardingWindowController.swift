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
    /// Sizes the window, open or closed, to content of this height. Does
    /// nothing with no window.
    func fit(contentHeight: CGFloat)
}

/// Owns the onboarding key, decides when the window opens (CHR-94 design
/// §1, §2.1) and sets which page it shows (CHR-184 design §1).
@MainActor @Observable
final class OnboardingWindowController {
    private static let logger = Logger(subsystem: "dev.heuss.chronicle", category: "ui")

    private(set) var state: OnboardingState?
    private(set) var isOpen = false
    /// Every route that opens the window sets it. A close leaves it as it is.
    private(set) var page: OnboardingPage = .steps
    let model: OnboardingModel

    @ObservationIgnored private let reader: ScreenRecordingPermission
    @ObservationIgnored private let defaults: UserDefaults
    @ObservationIgnored private let presenter: OnboardingPresenter
    @ObservationIgnored private var launchChecked = false
    /// The open that is waiting to present, if any. `isOpen` turns true before
    /// the window is visible, so it can't tell a waiting open from a shown one.
    @ObservationIgnored private var pendingOpen: Int?
    @ObservationIgnored private var openCount = 0
    @ObservationIgnored private var refocusOnKey = false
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
        case .open:
            page = saved == nil ? .welcome : .steps
            await open(.firstUnsettled(screenRecordingDone: read == .authorized), read: read)
        }
    }

    /// The popover's Finish row. The model's last read can be stale while the
    /// window is closed, so this takes a fresh one.
    func resume() async {
        let read = await reader.read()
        page = .steps
        await open(.firstUnsettled(screenRecordingDone: read == .authorized), read: read)
    }

    func show(_ step: OnboardingStep, read: HelperPermission? = nil) {
        page = .steps
        presentNow(step, read: read)
    }

    /// Replaces any pending wait. The window's first present after a close
    /// refocuses once the window is key, and that includes this one.
    private func presentNow(_ step: OnboardingStep, read: HelperPermission?) {
        let waiting = pendingOpen != nil
        pendingOpen = nil
        if prepare(step, read: read) || waiting { refocusOnKey = true }
        presenter.present(self)
    }

    /// Saves `started`, sets the focus and starts the model if the window was
    /// closed. Returns whether this open started it.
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
    /// A mic step open during that wait joins it.
    private func open(_ step: OnboardingStep, read: HelperPermission?) async {
        if pendingOpen != nil && step == .microphone { return }
        guard !isOpen && step == .microphone && model.waitsForDaemon else {
            presentNow(step, read: read)
            return
        }
        _ = prepare(step, read: read)
        openCount += 1
        let token = openCount
        pendingOpen = token
        await awaitMicStepReady(token: token)
        guard pendingOpen == token else { return }
        pendingOpen = nil
        refocusOnKey = true
        presenter.present(self)
    }

    private func isReady() -> Bool { readiness?() ?? model.readyToShowMicStep }

    /// Ends when the step is ready, when the Task is cancelled, once `token`
    /// is no longer the pending open, or at the first pass at or after the
    /// deadline. Each sleep is cut to the time left.
    private func awaitMicStepReady(token: Int) async {
        let end = now() + Self.waitDeadline
        var lastNudge: ContinuousClock.Instant?
        while !Task.isCancelled && pendingOpen == token && !isReady() {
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
    /// so the window comes forward again once the step finishes. A waiting
    /// open presents on its own, so this leaves it alone.
    func turnOnMic() async {
        await model.turnOnMic()
        if isOpen && pendingOpen == nil { presenter.present(self) }
    }

    /// The focus stays on the step the open picked.
    func continueToSteps() {
        page = .steps
    }

    /// The window stays open on the Closing page. A finish while an open still
    /// waits to present ends that open instead.
    func finish() {
        let waiting = pendingOpen != nil
        pendingOpen = nil
        save(.done)
        page = .closing
        if waiting { didClose() }
    }

    /// Close: leaves the key as it is.
    func close() {
        presenter.close()
    }

    /// The window keeps its first responder across a close, so its first
    /// present after a close sets the focus again once the window is key.
    func windowBecameKey() {
        guard refocusOnKey else { return }
        refocusOnKey = false
        model.requestFocus()
    }

    func contentHeightChanged(_ height: CGFloat) {
        presenter.fit(contentHeight: height)
    }

    func didClose() {
        pendingOpen = nil
        refocusOnKey = false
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
