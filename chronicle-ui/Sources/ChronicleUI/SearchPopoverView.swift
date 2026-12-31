import AppKit
import SwiftUI

struct SearchPopoverView: View {
    @Environment(DaemonConnection.self) private var connection
    @Environment(StartupAlertState.self) private var startupAlert
    @Environment(TranscriptionAlertState.self) private var transcriptionAlert
    @Environment(LookbackRequests.self) private var lookback
    @Environment(BackgroundService.self) private var background
    @Environment(OnboardingWindowController.self) private var onboarding
    #if CHRONICLE_ASSISTANTS
    @Environment(AssistantServices.self) private var assistants
    #endif
    @Environment(\.openWindow) private var openWindow
    @Environment(\.openSettings) private var openSettings
    @Environment(\.dismiss) private var dismiss

    /// Why the daemon turned down the last model request, if it did. Cleared
    /// on the next attempt; a rejection changes no daemon state, so nothing
    /// else would ever tell the user the click did nothing.
    @State private var provisionRejection: String?

    @FocusState private var focus: SearchPanel.SearchFocus?
    @State private var selection: RowKey?

    /// Where a result opens in the player.
    nonisolated static func target(for hit: SearchHit) -> LookbackModel.Target? {
        switch hit.source {
        case .screen: .screen(rowId: hit.id, displayId: hit.displayId, ms: hit.timestampMs)
        case .audio:
            .audio(ms: hit.timestampMs, segment: hit.endTimestampMs.map {
                PlaybackSegment(id: hit.id, startMs: hit.timestampMs, endMs: $0, source: hit.audioSource ?? "")
            })
        case .unknown: nil
        }
    }

    var body: some View {
        VStack(spacing: 0) {
            if ScreenRecordingPrompt.showsPopoverRow(connection.availability(background: background)) {
                Button(CaptureAvailabilityCopy.popoverRow) {
                    dismiss()
                    onboarding.show(.screenRecording)
                }
                .buttonStyle(.link)
                .padding(.horizontal, 12)
                .padding(.top, 6)
            }
            if ScreenRecordingPrompt.showsFinishSetupRow(
                state: onboarding.state, availability: connection.availability(background: background)) {
                Button(OnboardingCopy.finishSetupRow) {
                    dismiss()
                    Task { await onboarding.resume() }
                }
                .buttonStyle(.link)
                .padding(.horizontal, 12)
                .padding(.top, 6)
            }
            if showPausedBanner {
                PausedBanner(
                    onResume: resumeCapture,
                    onDismiss: { startupAlert.dismissed = true }
                )
                Divider()
            }
            if Self.heldBannerShows(
                connection.availability(background: background),
                dismissed: connection.heldBannerDismissed) {
                HeldBanner(onDismiss: { connection.dismissHeldBanner() })
                Divider()
            }
            // Rechecked each second, since a hold's text shows only once it is
            // 10 s old.
            TimelineView(.periodic(from: .now, by: 1)) { context in
                if let text = CaptureAvailabilityCopy.exclusionBanner(
                    connection.currentStatus?.data.exclusionHold,
                    nowMs: Int64(context.date.timeIntervalSince1970 * 1000),
                    appName: ExcludedAppsModel.displayName(for:)
                ) {
                    VStack(spacing: 0) {
                        ExclusionBanner(text: text)
                        Divider()
                    }
                }
            }

            if transcriptionAlert.shouldShow,
               let transcription = connection.currentStatus?.data.transcription {
                TranscriptionBanner(
                    transcription: transcription,
                    rejection: provisionRejection,
                    onDismiss: { transcriptionAlert.dismissed = true },
                    onProvision: provisionModel
                )
                Divider()
            }

            SearchPanel(focus: $focus, selection: $selection, open: open)

            Divider()

            // Popover footer. `MenuBarExtra(.window)` does NOT auto-add
            // a Quit item, so we provide an explicit one. Settings is
            // also exposed here for discoverability; macOS users can
            // still use Cmd+, when the popover is focused.
            HStack(spacing: 8) {
                Button {
                    dismiss()
                    comeForward()
                    openSettings()
                } label: {
                    Label("Settings…", systemImage: "gear")
                }
                .keyboardShortcut(",")
                .buttonStyle(.borderless)
                Spacer()
                Button {
                    show(.latest(pointer: NSScreen.underPointer?.displayId))
                } label: {
                    Label("Look Back", systemImage: "clock.arrow.circlepath")
                }
                .buttonStyle(.borderless)
                Spacer()
                Button {
                    #if CHRONICLE_ASSISTANTS
                    Task {
                        await assistants.quitClosingSheet(
                            sheetOpen: {
                                NSApp.windows.contains { $0.attachedSheet?.preventsApplicationTerminationWhenModal == true }
                            },
                            // Terminate from a run loop timer, not this task. When the delegate answers "later",
                            // terminate waits in a nested run loop, and the reply's task can't run until this one ends.
                            terminate: {
                                NSApp.perform(#selector(NSApplication.terminate(_:)), with: nil, afterDelay: 0)
                            })
                    }
                    #else
                    connection.disconnect()
                    NSApp.terminate(nil)
                    #endif
                } label: {
                    Label("Quit", systemImage: "power")
                }
                .keyboardShortcut("q")
                .buttonStyle(.borderless)
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 6)
            .font(.callout)
        }
        .frame(width: 420, height: 520)
        .background(WindowObserver(onOpen: popoverOpened))
        .task {
            connection.connect()
        }
        .task(id: connection.currentStatus?.data.capture?.paused) {
            if let status = connection.currentStatus {
                startupAlert.evaluate(status: status)
            }
        }
        // Separate from the paused task rather than sharing one id: `task(id:)`
        // takes a single Equatable, and Swift tuples aren't Equatable. Keying
        // each alert on its own signal is also the correct behaviour — a
        // transcription change must be observed even when `paused` never moves.
        .task(id: connection.currentStatus?.data.transcription?.state) {
            if let status = connection.currentStatus {
                transcriptionAlert.evaluate(status: status)
            }
            // A rejection describes one attempt, not a state, so it goes stale
            // the moment the state moves. Safe to clear here: a rejection
            // changes no daemon state, so it cannot clear itself.
            provisionRejection = nil
        }
        // 1 Hz status poll while a provision runs and the popover is visible.
        // View-owned by design (§4.1): closing the popover cancels this task
        // and the daemon's download carries on regardless — the poll drives
        // the progress bar, not the work. Keyed on the state so the loop
        // restarts across transitions and exits once the state settles.
        //
        // Deliberately a SECOND `.task` on the same id as the one above, not
        // a consolidation of it. Merging them would tie `evaluate` — which
        // must run once per transition — to the lifetime of a loop that sits
        // sleeping for a second at a time, so a cancellation mid-sleep would
        // take the alert evaluation with it.
        .task(id: connection.currentStatus?.data.transcription?.state) {
            while !Task.isCancelled, isProvisioningActive {
                try? await Task.sleep(for: .seconds(1))
                if Task.isCancelled { return }
                _ = try? await connection.requestStatus()
            }
        }
    }

    /// Start (or retry) a model download. Deliberately does not pre-dismiss
    /// the banner: `setWhisperModel` refreshes status on success, which moves
    /// the banner into its progress branch — dismissing here would hide the
    /// progress the user just asked for.
    ///
    /// A rejection changes no daemon state, so discarding the reply would
    /// make the click a silent no-op — the banner would keep saying
    /// "Download the base model…" with nothing at all having happened. The
    /// commonest cause is a double-click landing while the first request is
    /// still in flight.
    private func provisionModel(_ variant: String) {
        Task {
            provisionRejection = nil
            // Redundant from this button — it lives on a banner that is by
            // definition visible — but the clear belongs to the ACT of
            // requesting a provision, not to whichever view requested it.
            // Settings makes the same call for the case that is not redundant.
            transcriptionAlert.provisionRequested()
            do {
                let response = try await connection.setWhisperModel(variant)
                if !response.ok {
                    provisionRejection = TranscriptionBannerCopy.rejection(response.status)
                }
            } catch {
                provisionRejection = TranscriptionBannerCopy.unreachable
            }
        }
    }

    /// True while the daemon reports an operation in flight worth polling for.
    ///
    /// Delegates rather than re-deriving: this is the same question the banner
    /// asks to decide whether to draw a bar, and a `default:` arm here would
    /// silently classify a future state as "not in flight" — the exact hazard
    /// the exhaustive switches in `TranscriptionBannerCopy` guard against.
    private var isProvisioningActive: Bool {
        TranscriptionBannerCopy(connection.currentStatus?.data.transcription).showsProgress
    }

    nonisolated static func heldBannerShows(_ a: CaptureAvailability, dismissed: Bool) -> Bool {
        a == .held && !dismissed
    }

    /// Keeps the popover's window out of the desktop reveal (CHR-223). `.moveToActiveSpace`
    /// stops `.stationary` from pinning it to one Space.
    nonisolated static func popoverCollectionBehavior(
        from current: NSWindow.CollectionBehavior
    ) -> NSWindow.CollectionBehavior {
        current
            .subtracting([.managed, .transient, .canJoinAllSpaces])
            .union([.stationary, .moveToActiveSpace])
    }

    private var showPausedBanner: Bool {
        startupAlert.pausedOnBoot && !startupAlert.dismissed && connection.currentStatus != nil
    }

    /// Each open starts in the field with the query selected, so typing replaces it.
    private func popoverOpened(_ window: NSWindow) {
        selection = nil
        focus = .field
        // A field that already had focus doesn't re-select its text, so select it after focus lands.
        DispatchQueue.main.async {
            (window.firstResponder as? NSTextView)?.selectAll(nil)
        }
    }

    private func resumeCapture() {
        // Do NOT pre-dismiss the banner. `connection.resumeCapture` refreshes
        // status on success, which calls `StartupAlertState.evaluate(status:)`
        // and auto-dismisses via the resume edge. Pre-dismissing here would
        // hide the warning even when the daemon failed to resume.
        Task { _ = try? await connection.resumeCapture() }
    }

    private func open(_ hit: SearchHit) {
        if let target = Self.target(for: hit) { show(target) }
    }

    private func show(_ target: LookbackModel.Target) {
        Self.show(target, in: lookback, closePopover: { dismiss() }) {
            comeForward()
            openWindow(id: LookbackWindow.id)
        }
    }

    /// After a click on a minimized window in the Dock and then a screen lock,
    /// macOS dates every `NSApp.activate` from that click and refuses it as
    /// expired. The first call clears the old date. Alone it is not always enough.
    private func comeForward() {
        NSRunningApplication.current.activate(options: .activateAllWindows)
        NSApp.activate(ignoringOtherApps: true)
    }

    /// The popover stays on top of a window it opens, so it has to be closed.
    static func show(
        _ target: LookbackModel.Target, in requests: LookbackRequests,
        closePopover: () -> Void, openPlayer: () -> Void
    ) {
        closePopover()
        requests.request(target)
        openPlayer()
    }
}

/// Calls `onOpen` each time the window holding this view turns visible,
/// including when it is already visible as the view arrives. It also gives
/// that window the popover collection behavior.
private struct WindowObserver: NSViewRepresentable {
    let onOpen: (NSWindow) -> Void

    final class ObservingView: NSView {
        var onOpen: (NSWindow) -> Void = { _ in }

        // A selector observer is dropped by NotificationCenter when the view is freed.
        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            let center = NotificationCenter.default
            center.removeObserver(self, name: NSWindow.didChangeOcclusionStateNotification, object: nil)
            guard let window else { return }
            window.collectionBehavior = SearchPopoverView.popoverCollectionBehavior(
                from: window.collectionBehavior)
            center.addObserver(
                self, selector: #selector(occlusionChanged(_:)),
                name: NSWindow.didChangeOcclusionStateNotification, object: window
            )
            // Deferred: this can run inside a SwiftUI update, which must not write state.
            DispatchQueue.main.async { [weak self] in self?.reportIfVisible() }
        }

        @objc private func occlusionChanged(_ note: Notification) {
            reportIfVisible()
        }

        private func reportIfVisible() {
            guard let window, window.occlusionState.contains(.visible) else { return }
            onOpen(window)
        }

        override func hitTest(_ point: NSPoint) -> NSView? { nil }
    }

    func makeNSView(context: Context) -> ObservingView {
        let view = ObservingView()
        view.onOpen = onOpen
        return view
    }

    func updateNSView(_ nsView: ObservingView, context: Context) {
        nsView.onOpen = onOpen
    }
}

/// Capture is held so an excluded app stays out. The icon is hidden from
/// VoiceOver, so the text carries the whole notice.
private struct ExclusionBanner: View {
    let text: String

    var body: some View {
        HStack(spacing: 8) {
            Image(systemName: "hand.raised.fill").foregroundStyle(.orange)
                .accessibilityHidden(true)
            Text(text)
                .font(.callout)
                .fixedSize(horizontal: false, vertical: true)
            Spacer()
        }
        .padding(.horizontal, 12).padding(.vertical, 8)
        .background(Color.orange.opacity(0.12))
        .accessibilityElement(children: .combine)
    }
}

private struct HeldBanner: View {
    let onDismiss: () -> Void

    var body: some View {
        HStack(spacing: 8) {
            Image(systemName: "stop.circle.fill").foregroundStyle(.red)
                .accessibilityHidden(true)
            Text(CaptureAvailabilityCopy.heldBanner)
                .font(.callout)
            Spacer()
            Button(action: onDismiss) {
                Image(systemName: "xmark").foregroundStyle(.secondary)
            }
            .buttonStyle(.plain)
            .accessibilityLabel("Dismiss held notice")
        }
        .padding(.horizontal, 12).padding(.vertical, 8)
        .background(Color.red.opacity(0.12))
    }
}

private struct PausedBanner: View {
    let onResume: () -> Void
    let onDismiss: () -> Void

    var body: some View {
        HStack(spacing: 8) {
            Image(systemName: "pause.circle.fill").foregroundStyle(.orange)
            Text("Chronicle is paused. You're not being captured right now.")
                .font(.callout)
            Spacer()
            Button("Resume", action: onResume).buttonStyle(.borderedProminent)
            Button(action: onDismiss) {
                Image(systemName: "xmark").foregroundStyle(.secondary)
            }
            .buttonStyle(.plain)
        }
        .padding(.horizontal, 12).padding(.vertical, 8)
        .background(Color.orange.opacity(0.12))
    }
}

/// State-driven: it offers a Download when no model is present, a live bar
/// while one is being fetched or prepared, and a Retry with the daemon's own
/// reason when something failed. What it SAYS lives in
/// `TranscriptionBannerCopy`, which is testable; this type only renders.
private struct TranscriptionBanner: View {
    let transcription: TranscriptionStats
    /// Set when the daemon REJECTED the last request. `ok: false` changes no
    /// state, so without this the click is a silent no-op.
    let rejection: String?
    let onDismiss: () -> Void
    let onProvision: (String) -> Void

    var body: some View {
        let copy = TranscriptionBannerCopy(transcription)
        HStack(alignment: .firstTextBaseline, spacing: 8) {
            VStack(alignment: .leading, spacing: 4) {
                // [A11y] Every branch states the condition in words. The icon,
                // the tint and the bar only reinforce what the sentence says.
                Label(copy.headline, systemImage: copy.icon)
                    .font(.callout)
                    .foregroundStyle(copy.isFailure ? Color.red : Color.primary)
                // The daemon's own error wins when there is one: a rejection
                // is vaguer and would bury the diagnosis. The rejection only
                // gets the line when there is nothing better to say.
                if let line = copy.detail ?? rejection {
                    // Capped: this is the daemon's own error text, which can
                    // carry two 64-char digests, and the popover is a fixed
                    // 520pt that cannot grow. Full text on hover.
                    Text(line)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(3)
                        // Complementary, not redundant: lineLimit caps growth,
                        // fixedSize stops the wrapped lines being compressed
                        // away inside this fixed-height popover.
                        .fixedSize(horizontal: false, vertical: true)
                        .help(line)
                }
                if copy.showsProgress {
                    progressRow
                }
            }
            Spacer(minLength: 8)
            if let action = copy.action {
                // [A11y] A labeled button, never a bare icon.
                Button(action.title) { onProvision(action.variant) }
                    .buttonStyle(.borderedProminent)
                    .controlSize(.small)
            }
            Button(action: onDismiss) {
                Image(systemName: "xmark").foregroundStyle(.secondary)
            }
            .buttonStyle(.plain)
            .accessibilityLabel("Dismiss transcription notice")
        }
        .padding(.horizontal, 12).padding(.vertical, 8)
        .background(Color.secondary.opacity(0.12))
    }

    // MARK: - Progress

    @ViewBuilder
    private var progressRow: some View {
        // `downloadTotalBytes` is nil until Content-Length lands, and is
        // never `Some(0)` — so an unknown TOTAL means indeterminate, never a
        // divide by zero. That guarantee is about the total only:
        // `downloadBytes` is published from zero and the branch below has to
        // handle it, which is not a contradiction of this line.
        let state = transcription.state
        if state == .downloading, let total = transcription.downloadTotalBytes, total > 0 {
            let done = transcription.downloadBytes ?? 0
            ProgressView(value: Double(done), total: Double(total))
                .progressViewStyle(.linear)
            // [A11y] Numeric text beside the bar — progress is never conveyed
            // by the bar's length alone.
            Text("\(byteLabel(done)) of \(byteLabel(total))")
                .font(.caption.monospacedDigit())
                .foregroundStyle(.secondary)
        } else if state == .downloading, let done = transcription.downloadBytes, done > 0 {
            // Indeterminate bar, but the byte count is still live — the daemon
            // publishes `download_bytes` throughout and only withholds the
            // TOTAL until Content-Length arrives. Hiding a moving number
            // behind a barber pole is exactly what the [A11y] obligation is
            // aimed at.
            ProgressView().progressViewStyle(.linear)
            Text("\(byteLabel(done)) downloaded")
                .font(.caption.monospacedDigit())
                .foregroundStyle(.secondary)
        } else {
            // `.verifying` / `.loading` genuinely have no number to show; the
            // "Preparing…" headline carries them. Also the first instant of a
            // download, where the daemon publishes `Some(0)` — "Zero KB
            // downloaded" is worse than no label.
            ProgressView().progressViewStyle(.linear)
        }
    }

    private func byteLabel(_ bytes: UInt64) -> String {
        // clamping, not the trapping initializer: a wrong label beats a crash
        // if a future field ever carries a sentinel above Int64.max.
        ByteCountFormatter.string(fromByteCount: Int64(clamping: bytes), countStyle: .file)
    }
}
