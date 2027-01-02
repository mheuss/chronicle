import SwiftUI
import ServiceManagement

struct SettingsView: View {
    @Environment(DaemonConnection.self) private var connection
    @Environment(TranscriptionAlertState.self) private var transcriptionAlert
    @Environment(BackgroundService.self) private var background
    @Environment(OnboardingWindowController.self) private var onboarding
    @Environment(HowItWorksWindowController.self) private var howItWorks
    @Environment(MicController.self) private var mic
    @State private var isPauseInFlight: Bool = false
    /// The variant the picker is showing. Tracks the daemon's `variant` unless
    /// the user is mid-change; a change the daemon refuses is rolled back to
    /// it, so this never claims a selection the daemon did not take.
    @State private var selectedVariant: String = ""
    /// Why the daemon turned down the last model change, if it did. A rejection
    /// alters no daemon state, so without this the picker would silently snap
    /// back with nothing said.
    @State private var provisionRejection: String?
    @State private var showsMoreButton: Bool = false
    @State private var retention = RetentionModel()

    var body: some View {
        TabView {
            generalTab.tabItem { Label("General", systemImage: "gear") }
            #if CHRONICLE_ASSISTANTS
            AssistantsTab().tabItem { Label("Assistants", systemImage: "sparkles") }
            #endif
            PrivacyTab().tabItem { Label("Privacy", systemImage: "hand.raised") }
        }
        .background(FocusScroller())
        .padding(20)
        .task {
            // A rejection describes one attempt. `.onChange` below catches the
            // stale case where the state moves, but not the one where the user
            // closes Settings and comes back to a message about a click they
            // made a while ago.
            provisionRejection = nil
            retention.settingsOpened()
            background.refreshStatus()
            connection.connect()
            if connection.currentStatus == nil {
                _ = try? await connection.requestStatus()
            }
            // `.onChange` does not fire for the value that is already there,
            // and by the time Settings opens the popover has usually populated
            // `currentStatus` — so the seed has to happen here too.
            syncSelection()
            await mic.recheck()
        }
        .onDisappear { retention.settingsClosed() }
        // Settings runs its own 1 Hz poll (design §4.1). View-owned, like the
        // popover's: a user who opens Settings without ever opening the popover
        // still sees live progress, and closing the window stops the polling
        // while the daemon's download carries on regardless.
        .task(id: pollKey) {
            while !Task.isCancelled, isProvisioningActive {
                try? await Task.sleep(for: .seconds(1))
                if Task.isCancelled { return }
                _ = try? await connection.requestStatus()
            }
        }
        .onChange(of: daemonVariant) { _, _ in syncSelection() }
        .onChange(of: selectedVariant) { _, new in
            // The daemon's own variant is the echo guard: this fires both when
            // the user picks something and when `syncSelection` follows the
            // daemon, and only the first of those is a request.
            guard !new.isEmpty, let daemonVariant, new != daemonVariant else { return }
            provision(new)
        }
        // A rejection describes one attempt, not a state, so it goes stale the
        // moment the state moves. Same reasoning as the popover's.
        .onChange(of: pollKey) { _, _ in provisionRejection = nil }
        .alert(
            retentionQuestion?.title ?? "",
            isPresented: Binding(
                get: { retention.isAsking },
                set: { if !$0 { retention.cancel() } }),
            presenting: retention.pending
        ) { asked in
            // Return cancels. A click reaches the other button. So do Tab and
            // Space when macOS's Keyboard navigation setting is on. Setting
            // Return takes Escape away from Cancel, so `EscapeInSheet`
            // puts it back.
            Button("Cancel", role: .cancel) { retention.cancel() }
                .keyboardShortcut(.defaultAction)
            let question = RetentionCopy.question(days: asked.days, loss: asked.loss)
            Button(question.button, role: question.deletes ? .destructive : nil) {
                Task { await retention.confirm(asked, using: connection) }
            }
        } message: { asked in
            Text(RetentionCopy.question(days: asked.days, loss: asked.loss).message)
        }
        .modifier(EscapeInSheet(isOpen: retention.isAsking) { retention.cancel() })
    }

    private var retentionQuestion: RetentionCopy.Question? {
        retention.pending.map { RetentionCopy.question(days: $0.days, loss: $0.loss) }
    }

    /// Pause/Resume sits in a footer outside the scroll view, so it stays in
    /// view however tall the rows grow (CHR-199). The More button shares the
    /// footer rather than floating over the rows, where it would swallow
    /// scroll-wheel input.
    private var generalTab: some View {
        ScrollViewReader { proxy in
            VStack(spacing: 0) {
                ScrollView(.vertical) {
                    VStack(spacing: 0) {
                        // A scroll stops at the content's edge, so the edge rows need room for the focus ring.
                        generalRows.padding(.vertical, FocusScrollerView.margin)
                        Color.clear.frame(height: 0).id(Self.scrollEndID)
                    }
                }
                // Tab finishes the rows before it reaches the footer buttons.
                .focusSection()
                .scrollIndicatorsFlash(onAppear: true)
                .onScrollGeometryChange(for: Bool.self) { geometry in
                    Self.hasMoreBelow(
                        contentHeight: geometry.contentSize.height,
                        visibleBottom: geometry.visibleRect.maxY)
                } action: { _, more in
                    showsMoreButton = more
                }

                Divider()

                HStack {
                    if showsMoreButton {
                        moreButton { proxy.scrollTo(Self.scrollEndID, anchor: .bottom) }
                    }
                    Spacer()
                    Button(isPaused ? "Resume Capture" : "Pause Capture") {
                        togglePause()
                    }
                    .controlSize(.large)
                    .disabled(Self.pauseButtonDisabled(
                        inFlight: isPauseInFlight,
                        connected: connection.state == .connected,
                        hasCurrentStatus: connection.currentStatus != nil))
                }
                .animation(.easeOut(duration: 0.15), value: showsMoreButton)
                .padding(.top, 12)
            }
        }
    }

    private static let scrollEndID = "settings-general-end"

    /// Shown while rows sit below the visible edge. A fade can't do this job:
    /// when the edge falls between rows, nothing is cut off to fade.
    private func moreButton(scrollToEnd: @escaping () -> Void) -> some View {
        Button {
            withAnimation { scrollToEnd() }
        } label: {
            Label("More", systemImage: "chevron.down")
        }
        .buttonStyle(.bordered)
        .buttonBorderShape(.capsule)
        .controlSize(.small)
        .accessibilityLabel("Scroll to more settings")
        .accessibilityInputLabels(["More", "Scroll to more settings"])
        .transition(.opacity)
    }

    private var generalRows: some View {
        VStack(alignment: .leading, spacing: 16) {
            row("Status") { statusBadge }
            row("Transcription") { transcriptionBadge }
            // Only with a current Status's block to drive them, the same gate as
            // the row above. A current Status with no block, from a daemon too
            // old to send one, gets the "Requires daemon update" wording there,
            // and an empty picker beneath it would just be noise (design §4.3).
            if let transcription = connection.currentStatus?.data.transcription {
                row("Model") { modelPicker(transcription) }
                row("Downloaded") { Text(Self.downloadedSummary(transcription.models)) }
            }
            row("Disk usage") { Text(diskUsageText) }
            row("Retention") { retentionPicker }
            row("Oldest record") { Text(oldestText) }
            row("Run at login") {
                VStack(alignment: .leading, spacing: 4) {
                    Toggle("Capture in the background", isOn: Binding(
                        get: { background.isEnabled },
                        set: { on in Task { await background.setEnabled(on) } }))
                        .disabled(background.isBusy)
                    let label = BackgroundService.statusLabel(background.agentStatus)
                    HStack {
                        Text(label.text).foregroundStyle(.secondary)
                        if label.offersLoginItems {
                            Button("Open Login Items") {
                                SMAppService.openSystemSettingsLoginItems()
                            }
                        }
                    }
                    if let error = background.lastError {
                        Text(error).font(.caption).foregroundStyle(.red)
                    }
                }
            }
            row("Microphone") { microphoneRow }
            row(PauseShortcutCopy.label) { PauseShortcutRow() }
            row("Help") {
                Button(OnboardingCopy.howItWorksButton) { howItWorks.show() }
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    private var micRow: MicRowState {
        MicRowState.from(
            permission: mic.permission.status,
            status: connection.currentStatus,
            connected: connection.state == .connected && !connection.replyOverdue,
            mark: mic.mark)
    }

    @ViewBuilder private var microphoneRow: some View {
        let state = micRow
        VStack(alignment: .leading, spacing: 4) {
            Toggle("Record the microphone", isOn: Binding(
                get: { state.isOn },
                set: { on in Task { await mic.setEnabled(on) } }))
                .disabled(!state.isEnabled || mic.isBusy)
            if let caption = state.caption {
                Text(caption).font(.caption).foregroundStyle(.secondary)
            }
            if state.showsSettingsButton {
                Button("Open Microphone Settings") {
                    NSWorkspace.shared.open(MicRowState.settingsURL)
                }
            }
        }
    }

    private func row<Content: View>(_ label: String, @ViewBuilder content: () -> Content) -> some View {
        HStack(alignment: .firstTextBaseline) {
            Text(label).foregroundStyle(.secondary).frame(width: 120, alignment: .trailing)
            content()
            Spacer()
        }
    }

    private var availability: CaptureAvailability {
        connection.availability(background: background)
    }

    private var statusBadge: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 6) {
                Image(systemName: availability.badgeSymbol).foregroundStyle(availability.tint.color)
                    .accessibilityHidden(true)
                Text(CaptureAvailabilityCopy.settingsText(availability))
                if availability == .needsScreenRecording {
                    Button(CaptureAvailabilityCopy.fixButton) { onboarding.show(.screenRecording) }
                        .accessibilityLabel(CaptureAvailabilityCopy.fixButtonAccessibilityLabel)
                }
            }
            ForEach(Self.statusCaptions(
                availability,
                heldReason: connection.currentStatus?.data.capture?.heldReason,
                losing: connection.pipelineLoss.losing
            ), id: \.self) { line in
                Text(line).font(.caption).foregroundStyle(.secondary)
            }
        }
    }

    /// Transcription state, straight from the daemon's status block.
    private var transcriptionBadge: some View {
        // .firstTextBaseline, unlike the other badges: the error branch is the
        // only badge whose text can wrap, and under default centre alignment
        // the icon floats to the middle of the paragraph while the row's
        // "Transcription" label stays on line 1.
        HStack(alignment: .firstTextBaseline, spacing: 6) {
            if let transcription = connection.currentStatus?.data.transcription {
                transcriptionBadgeBody(transcription)
            } else {
                // A current Status with no block is a daemon older than this UI.
                // With no current Status, say what the connection is doing.
                Text(TranscriptionRowFallback.text(
                    hasCurrentStatus: connection.currentStatus != nil,
                    availability: availability))
                    .foregroundStyle(.secondary)
            }
        }
    }

    /// [A11y] Every branch pairs its icon and colour with words that carry the
    /// state on their own (docs/standards/accessibility.md "Text and Color").
    ///
    /// Exhaustive, with no `default:` arm — a state added to
    /// `TranscriptionState` later must fail to compile here and get classified
    /// deliberately instead of inheriting whichever branch happened to catch it.
    @ViewBuilder
    private func transcriptionBadgeBody(_ transcription: TranscriptionStats) -> some View {
        switch transcription.state {
        case .ready:
            Image(systemName: "waveform").foregroundStyle(.green).accessibilityHidden(true)
            Text(transcription.loadedVariant.map { "Active (\($0))" } ?? "Active")
        case .unknown:
            // A state this UI can't classify, i.e. a daemon NEWER than the UI.
            // The banner still stays quiet for it (plan Decisions, 2026-08-02
            // — don't nag during version skew), but the row must not answer
            // "is transcription serving?" with a green "Active" it cannot
            // back: `.unknown` can arrive with `loadedVariant` nil, and the
            // row would then claim Active while nothing is running.
            //
            // Same words as the no-block branch above, deliberately. Both are
            // version skew — that one is a daemon too old to send the block,
            // this one a daemon too new to be understood — so they read alike.
            Text(TranscriptionRowFallback.requiresDaemonUpdate).foregroundStyle(.secondary)
        case .missing:
            Image(systemName: "waveform.slash").foregroundStyle(.secondary).accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 6) {
                Text("Off — model not downloaded")
                // Settings needs its own way to start the first download. The
                // picker cannot be it: the model the user wants is already the
                // selection, so choosing it is not a change and `onChange`
                // never fires. Without this button, a user who dismissed the
                // popover banner could only enable transcription by switching
                // to a bigger variant and back, or by relaunching.
                provisionButton(transcription)
            }
        case .error:
            Image(systemName: "exclamationmark.triangle.fill").foregroundStyle(.red)
                .accessibilityHidden(true)
            errorBody(transcription)
        case .downloading, .verifying, .loading:
            ProgressView().controlSize(.small)
            Text(transcription.state.rawValue.capitalized)
        }
    }

    /// The failed-transcription row: what went wrong, the daemon's own reason,
    /// and a way back.
    ///
    /// The words come from `TranscriptionBannerCopy`, not from a second copy of
    /// the branch logic. Both surfaces describe the same daemon state, and the
    /// plan's own text for this row ("Download failed — transcription is off")
    /// is false on the path that most often produces it: a corrupt-but-present
    /// model at boot reaches `.error` having downloaded nothing (plan
    /// Decisions, 2026-08-08).
    @ViewBuilder
    private func errorBody(_ transcription: TranscriptionStats) -> some View {
        let copy = TranscriptionBannerCopy(transcription)
        VStack(alignment: .leading, spacing: 6) {
            Text(copy.headline)
            if let detail = copy.detail {
                // This is the only free-form daemon string in Settings: every
                // other daemon-sourced text in this file is bounded, so this
                // is the only one whose length the daemon can make arbitrary.
                // (Stated as the property, not as a list of the others — an
                // enumeration here goes stale the moment a row is added.)
                //
                // Uncapped, this row's ideal width tracks the error's length
                // with no ceiling: measured 579pt at 70 characters and 1439pt
                // at 210. The 300pt cap pins the row at 458pt however long the
                // error is. The fixedSize keeps the wrapped lines from being
                // compressed away if this row ever lands in a
                // height-constrained container. Text already wraps by default,
                // so neither modifier undoes a truncation. Don't "restore" a
                // lineLimit here.
                Text(detail)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .frame(maxWidth: 300, alignment: .leading)
                    .fixedSize(horizontal: false, vertical: true)
            }
            provisionButton(transcription)
        }
    }

    /// The button that starts — or retries — a provision, for the states that
    /// have one to offer.
    ///
    /// Title and target variant come from `TranscriptionBannerCopy.action`, the
    /// same source the popover's button uses, so the two surfaces cannot offer
    /// different things for one daemon state.
    @ViewBuilder
    private func provisionButton(_ transcription: TranscriptionStats) -> some View {
        if let action = TranscriptionBannerCopy(transcription).action {
            // [A11y] A labeled button, never a bare icon. Acts on the variant
            // the daemon is already working toward; picking a DIFFERENT one is
            // the picker's job, and it stays enabled for exactly that.
            Button(action.title) { provision(action.variant) }
                .controlSize(.small)
        }
    }

    /// The variant picker, plus the rejection line when the daemon says no.
    @ViewBuilder
    private func modelPicker(_ transcription: TranscriptionStats) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            // [A11y] A real labeled Picker, so it is keyboard-reachable and
            // VoiceOver announces what it selects. `labelsHidden` hides the
            // visual label — the row already carries "Model" — while keeping
            // the accessibility label that `Picker("")` would have thrown away.
            Picker("Model", selection: $selectedVariant) {
                // Keyed on the variant, NOT on the element: `ModelEntry` is
                // Hashable over all its fields, so a completed download flips
                // `downloaded` and churns row identity mid-list.
                ForEach(transcription.models, id: \.variant) { model in
                    Text(Self.pickerLabel(model)).tag(model.variant)
                }
            }
            .labelsHidden()
            .frame(maxWidth: 220)
            .disabled(!Self.pickerEnabled(
                connected: connection.state == .connected, transcription: transcription))
            if let provisionRejection {
                Text(provisionRejection)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .frame(maxWidth: 300, alignment: .leading)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
    }

    /// How long data is kept. The selection comes from Status, so a change the
    /// daemon refuses or never confirms goes back to the stored period.
    @ViewBuilder private var retentionPicker: some View {
        if let storage = connection.lastStatus?.data.storage {
            let stored = RetentionCopy.days(for: storage.retention)
            VStack(alignment: .leading, spacing: 4) {
                Picker("Retention", selection: Binding<Int64?>(
                    get: { stored },
                    set: { days in
                        guard let days, Self.sendsRetentionPick(
                            days, stored: stored, afterFailure: retention.error != nil)
                        else { return }
                        Task { await retention.choose(days, using: connection) }
                    })) {
                    if stored == nil {
                        Text(storage.retention == .invalid ? "Choose a period" : "Unavailable")
                            .tag(Int64?.none)
                    }
                    ForEach(RetentionCopy.entries(for: storage.retention), id: \.self) { days in
                        Text(RetentionCopy.periodLabel(days)).tag(Int64?.some(days))
                    }
                }
                .labelsHidden()
                .frame(maxWidth: 220, alignment: .leading)
                .disabled(!Self.retentionPickerEnabled(
                    connected: connection.state == .connected,
                    hasCurrentStatus: connection.currentStatus != nil,
                    busy: retention.isBusy,
                    retention: storage.retention))
                if storage.retention == .invalid {
                    retentionNote(RetentionCopy.invalidSetting)
                }
                if let error = retention.error {
                    retentionNote(error)
                }
            }
        } else {
            Text("—")
        }
    }

    private func retentionNote(_ text: String) -> some View {
        Text(text)
            .font(.caption)
            .foregroundStyle(.secondary)
            .frame(maxWidth: 300, alignment: .leading)
            .fixedSize(horizontal: false, vertical: true)
    }

    /// After a failed change, picking the period shown is a real choice: the
    /// failed one may still be stored.
    nonisolated static func sendsRetentionPick(
        _ days: Int64, stored: Int64?, afterFailure: Bool
    ) -> Bool {
        days != stored || afterFailure
    }

    /// An invalid setting leaves the picker on, because choosing a period is
    /// how the user fixes it.
    nonisolated static func retentionPickerEnabled(
        connected: Bool, hasCurrentStatus: Bool, busy: Bool, retention: Retention?
    ) -> Bool {
        guard connected, hasCurrentStatus, !busy else { return false }
        switch retention {
        case .days, .disabled, .invalid: return true
        case .unknown, nil: return false
        }
    }

    // MARK: - Transcription formatting

    // All `nonisolated`. Conforming to `View` makes the whole type
    // `@MainActor`, which these pure functions of their arguments have no need
    // of — and inheriting it is not merely untidy. Observed, not theorised:
    // with `downloadedSummary` isolated, calling it from a test off the main
    // actor died with SIGTRAP inside the `map` closure, under
    // `swift_task_isCurrentExecutor` reached from a compiler-inserted
    // isolation check. `pickerLabel` and `pickerEnabled` were isolated exactly
    // the same way and did NOT trap. Whatever separates the two cases, it is
    // not something to rely on: leaving any of these isolated is a trap
    // waiting for the next edit, and none of them touches actor state anyway.

    /// One picker row: what the variant costs, and whether picking it starts a
    /// download. [A11y] Both facts are words, never colour or an icon.
    nonisolated static func pickerLabel(_ model: ModelEntry) -> String {
        let size = byteLabel(model.sizeBytes)
        return model.downloaded
            ? "\(model.variant) — \(size)"
            : "\(model.variant) — \(size), not downloaded"
    }

    /// What is on disk right now, at a glance. An absent variant shows a dash
    /// rather than a size — the picker is where the user goes to find out what
    /// a download would cost.
    nonisolated static func downloadedSummary(_ models: [ModelEntry]) -> String {
        guard !models.isEmpty else { return "—" }
        return models
            .map { $0.downloaded ? "\($0.variant) ✓ \(byteLabel($0.sizeBytes))" : "\($0.variant) —" }
            .joined(separator: " · ")
    }

    /// Whether the picker can accept a change. Delegates the "is something in
    /// flight?" question to `TranscriptionBannerCopy` rather than re-listing
    /// the states, so a state added later has exactly one exhaustive switch to
    /// be classified in.
    ///
    /// `.error` is deliberately enabled: a failed switch is precisely when the
    /// user wants to choose something else.
    nonisolated static func pickerEnabled(connected: Bool, transcription: TranscriptionStats?) -> Bool {
        guard connected, let transcription else { return false }
        return !TranscriptionBannerCopy(transcription).showsProgress
    }

    /// The disk-usage row, including the missing-media fact when there is one.
    ///
    /// `nonisolated` and closure-free by design — see
    /// docs/development/swiftui-concurrency.md. Conforming to `View` makes the
    /// whole type `@MainActor`, and a helper that inherits that isolation dies
    /// with SIGTRAP and no error message when a test calls it off the main
    /// actor. Measured: removing `nonisolated` here does NOT currently trap,
    /// because this body contains no closure — which is exactly the difference
    /// the note says not to rely on. It stays as prophylaxis for the next edit
    /// that adds one, not because a test enforces it.
    ///
    /// [A11y] The missing-media fact is words, never colour or an icon.
    /// Shown only when non-zero, so a healthy install reads exactly as before.
    ///
    /// The two counters are sampled independently under `Ordering::Relaxed`,
    /// so `absent` can briefly exceed `served`. That renders as a bare count
    /// rather than a ratio above 1.0.
    nonisolated static func diskUsageDescription(
        totalBytes: UInt64,
        screenshots: UInt64,
        audioSegments: UInt64,
        mediaServed: UInt64?,
        mediaAbsent: UInt64?
    ) -> String {
        var text = "\(byteLabel(totalBytes)) (\(screenshots) screenshots, "
            + "\(audioSegments) audio segments)"
        if let absent = mediaAbsent, absent > 0 {
            let noun = absent == 1 ? "a missing file" : "missing files"
            if let served = mediaServed, served >= absent {
                text += " — \(absent) of \(served) served had \(noun)"
            } else {
                text += " — \(absent) with \(noun)"
            }
        }
        return text
    }

    nonisolated private static func byteLabel(_ bytes: UInt64) -> String {
        // clamping, not the trapping initializer: a wrong label beats a crash
        // if a future field ever carries a sentinel above Int64.max.
        ByteCountFormatter.string(fromByteCount: Int64(clamping: bytes), countStyle: .file)
    }

    // MARK: - Transcription actions

    private var daemonVariant: String? {
        connection.currentStatus?.data.transcription?.variant
    }

    /// The signal both the poll and the rejection clear key off: the state is
    /// what changes when the daemon moves, and an unchanged state means neither
    /// has anything to do.
    private var pollKey: TranscriptionState? {
        connection.currentStatus?.data.transcription?.state
    }

    private var isProvisioningActive: Bool {
        TranscriptionBannerCopy(connection.currentStatus?.data.transcription).showsProgress
    }

    private func syncSelection() {
        if let daemonVariant { selectedVariant = daemonVariant }
    }

    /// Ask the daemon to switch to `variant`.
    ///
    /// Rolls the picker back on refusal. `ok: false` changes nothing on the
    /// daemon side, so leaving the picker on the refused variant would have it
    /// asserting a selection that never happened.
    private func provision(_ variant: String) {
        provisionRejection = nil
        // The banner is where this operation's progress and its failure live,
        // so a dismissal from an earlier one must not hide it.
        transcriptionAlert.provisionRequested()
        Task {
            do {
                let response = try await connection.setWhisperModel(variant)
                guard !response.ok else { return }
                provisionRejection = TranscriptionBannerCopy.rejection(response.status)
                syncSelection()
            } catch {
                provisionRejection = TranscriptionBannerCopy.unreachable
                syncSelection()
            }
        }
    }

    // MARK: - Capture

    /// With no current Status the button can't know whether capture is paused,
    /// so it can't say which action it takes.
    nonisolated static func pauseButtonDisabled(
        inFlight: Bool, connected: Bool, hasCurrentStatus: Bool
    ) -> Bool {
        inFlight || !connected || !hasCurrentStatus
    }

    nonisolated static func statusCaptions(
        _ a: CaptureAvailability, heldReason: String? = nil, losing: [LossPipeline: UInt64]
    ) -> [String] {
        let held = CaptureAvailabilityCopy.heldDetail(reason: heldReason) ?? CaptureAvailabilityCopy.heldHint
        return (a == .held ? [held] : []) + PipelineLossCopy.lines(losing)
    }

    /// Whether rows sit below the scroll view's visible edge. The rows' bottom
    /// padding is not a row. The 1-point slack absorbs layout rounding, which
    /// would otherwise leave the More button showing when the user has
    /// scrolled to the end.
    nonisolated static func hasMoreBelow(contentHeight: Double, visibleBottom: Double) -> Bool {
        let bottomPadding = Double(FocusScrollerView.margin)
        return contentHeight - visibleBottom > bottomPadding + 1
    }

    private var isPaused: Bool {
        availability == .paused
    }

    private var diskUsageText: String {
        guard let storage = connection.lastStatus?.data.storage else { return "—" }
        return SettingsView.diskUsageDescription(
            totalBytes: storage.totalDiskUsageBytes,
            screenshots: storage.screenshotCount,
            audioSegments: storage.audioSegmentCount,
            mediaServed: storage.mediaServed,
            mediaAbsent: storage.mediaAbsent)
    }

    private var oldestText: String {
        guard let storage = connection.lastStatus?.data.storage,
              let oldest = storage.oldestEntryMs else { return "—" }
        return Date(timeIntervalSince1970: TimeInterval(oldest) / 1000).formatted(date: .abbreviated, time: .omitted)
    }

    private func togglePause() {
        let wantPause = !isPaused
        isPauseInFlight = true
        Task {
            defer { isPauseInFlight = false }
            do {
                _ = wantPause
                    ? try await connection.pauseCapture()
                    : try await connection.resumeCapture()
                _ = try? await connection.requestStatus()
            } catch {
                // Errors surface in logs; UI shows last-known state.
            }
        }
    }
}

/// Runs `onEscape` on Escape in a sheet while `isOpen`, whatever has keyboard focus. For sheets
/// where no button carries Escape.
struct EscapeInSheet: ViewModifier {
    let isOpen: Bool
    let onEscape: @MainActor () -> Void
    @State private var monitor: Any?

    func body(content: Content) -> some View {
        content
            .onChange(of: isOpen, initial: true) { _, open in
                if open { install() } else { remove() }
            }
            .onDisappear { remove() }
    }

    private func install() {
        remove()
        monitor = NSEvent.addLocalMonitorForEvents(matching: .keyDown) { event in
            // Acts on Escape in any sheet while `isOpen`. If the retention alert opens
            // under the add sheet, either sheet may take the first Escape.
            guard Self.isCancelKey(event), event.window?.sheetParent != nil else {
                return event
            }
            MainActor.assumeIsolated { onEscape() }
            return nil
        }
    }

    /// Escape, or Command-Period, which macOS treats the same.
    private static func isCancelKey(_ event: NSEvent) -> Bool {
        let escapeKeyCode: UInt16 = 53
        return event.keyCode == escapeKeyCode
            || (event.modifierFlags.contains(.command) && event.charactersIgnoringModifiers == ".")
    }

    private func remove() {
        if let monitor { NSEvent.removeMonitor(monitor) }
        monitor = nil
    }
}
