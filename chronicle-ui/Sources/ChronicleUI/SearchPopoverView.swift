import AppKit
import SwiftUI

struct SearchPopoverView: View {
    @Environment(DaemonConnection.self) private var connection
    @Environment(StartupAlertState.self) private var startupAlert
    @Environment(TranscriptionAlertState.self) private var transcriptionAlert
    @Environment(SearchFilterState.self) private var searchFilter
    @Environment(AutoplayRequests.self) private var autoplay
    @Environment(BackgroundService.self) private var background
    @Environment(OnboardingWindowController.self) private var onboarding
    @Environment(\.openWindow) private var openWindow
    @Environment(\.openSettings) private var openSettings
    @Environment(\.dismiss) private var dismiss

    @State private var query: String = ""
    @State private var paging = SearchPaging()
    /// Goes up when something other than a reload or a header change must start
    /// the list over.
    @State private var restarts = 0
    /// Why the daemon turned down the last model request, if it did. Cleared
    /// on the next attempt; a rejection changes no daemon state, so nothing
    /// else would ever tell the user the click did nothing.
    @State private var provisionRejection: String?

    enum SearchFocus: Hashable { case field, results }
    @FocusState private var focus: SearchFocus?
    @State private var selection: RowKey?

    /// Which message the search area should render. A pure function of the
    /// inputs so it can be unit-tested without driving the SwiftUI view — the
    /// CHR-68 error-vs-no-match disambiguation lives here.
    enum SearchContent: Equatable {
        case disconnected
        case prompt
        case searchFailed
        case noMatches
        case results
    }

    struct SearchKey: Hashable {
        /// The typed text with no spaces around it, as the daemon gets it.
        let query: String
        let filter: SearchFilter

        nonisolated init(typed: String, filter: SearchFilter) {
            query = typed.trimmingCharacters(in: .whitespacesAndNewlines)
            self.filter = filter
        }
    }

    private var results: [SearchHit] { paging.hits }

    private var searchKey: SearchKey {
        SearchKey(typed: query, filter: searchFilter.filter)
    }

    // `nonisolated` for the same reason SettingsView's formatters are: `View`
    // conformance makes the type `@MainActor`, and this is a pure function of
    // its arguments called from a nonisolated test. It doesn't trap today
    // only because it contains no closure — which is exactly the "trap
    // waiting for the next edit" the note in SettingsView describes.
    nonisolated static func searchContent(
        connected: Bool,
        queryEmpty: Bool,
        isLoading: Bool,
        searchError: Bool,
        hasResults: Bool
    ) -> SearchContent {
        if !connected { return .disconnected }
        if queryEmpty { return .prompt }
        if !isLoading && searchError { return .searchFailed }
        if !isLoading && !hasResults { return .noMatches }
        return .results
    }

    /// Where a result row opens.
    enum OpenTarget: Equatable {
        case screenshot(Int64)
        case transcript(TranscriptRef)
    }

    nonisolated static func openTarget(for hit: SearchHit) -> OpenTarget? {
        switch hit.source {
        case .screen: .screenshot(hit.id)
        case .audio: .transcript(TranscriptRef(id: hit.id, startTimestampMs: hit.timestampMs))
        case .unknown: nil
        }
    }

    /// Consecutive hits that share a section.
    struct ResultSection: Identifiable {
        /// The section's position. An id taken from the hits can change with new
        /// results, and the list can then lose its selected row.
        let id: Int
        let wordsTogether: Bool?
        var hits: [SearchHit]

        var title: String? {
            wordsTogether.map { $0 ? "Words together" : "Words apart" }
        }
    }

    nonisolated static func sections(_ results: [SearchHit]) -> [ResultSection] {
        var sections: [ResultSection] = []
        for hit in results {
            if let last = sections.last, last.wordsTogether == hit.wordsTogether {
                sections[sections.count - 1].hits.append(hit)
            } else {
                sections.append(
                    ResultSection(id: sections.count, wordsTogether: hit.wordsTogether, hits: [hit]))
            }
        }
        return sections
    }

    /// The first row the list can select. Unknown rows can't be selected.
    nonisolated static func firstKey(_ results: [SearchHit]) -> RowKey? {
        results.first { $0.source != .unknown }?.rowKey
    }

    nonisolated static func isFirst(_ key: RowKey?, in results: [SearchHit]) -> Bool {
        guard let key else { return false }
        return key == firstKey(results)
    }

    nonisolated static func hit(for key: RowKey?, in results: [SearchHit]) -> SearchHit? {
        guard let key else { return nil }
        return results.first { $0.rowKey == key }
    }

    nonisolated static func retained(_ key: RowKey?, in results: [SearchHit]) -> RowKey? {
        hit(for: key, in: results)?.rowKey
    }

    /// The selection once new results land. Only a focused list keeps one.
    nonisolated static func selectionAfterResultsChange(
        _ key: RowKey?, in results: [SearchHit], listFocused: Bool, startsOver: Bool = false
    ) -> RowKey? {
        guard listFocused else { return nil }
        let kept = startsOver ? nil : retained(key, in: results)
        return kept ?? firstKey(results)
    }

    /// The list starts over from the top when this changes. A next page leaves
    /// it as it is.
    struct ListStart: Equatable {
        let reloads: Int
        let restarts: Int
        let hasHeaders: Bool
    }

    nonisolated static func listStart(
        _ results: [SearchHit], reloads: Int, restarts: Int
    ) -> ListStart {
        ListStart(
            reloads: reloads, restarts: restarts,
            hasHeaders: results.first?.wordsTogether != nil)
    }

    nonisolated static func isNextPage(_ new: [SearchHit], after old: [SearchHit]) -> Bool {
        !old.isEmpty && new.starts(with: old)
    }

    /// A new search alone does not move a focused list. The other start-over
    /// rules still apply.
    nonisolated static func newSearchStartsOver(listFocused: Bool) -> Bool { !listFocused }

    /// The row a list picks when it gets focus. The caller must also scroll to
    /// it, because the user can have scrolled away. A click gives the list focus
    /// before it selects its row, so only the keyboard picks one.
    nonisolated static func firstRowOnFocus(
        _ selection: RowKey?, in results: [SearchHit], byKeyboard: Bool
    ) -> RowKey? {
        byKeyboard && selection == nil ? firstKey(results) : nil
    }

    /// A reconnect builds a new list at the top. An old selection would be out
    /// of sight there, and Return would still open it.
    nonisolated static func selectionAfterConnectionChange(_ key: RowKey?, connected: Bool) -> RowKey? {
        connected ? key : nil
    }

    /// Pressing "Try again" removes the button. Without this, a keyboard user
    /// loses the focus and then the selected row.
    nonisolated static func retryReturnsToList(_ selection: RowKey?, fieldFocused: Bool) -> Bool {
        selection != nil && !fieldFocused
    }

    /// Whether new results make a focused list select its first row. The list
    /// can drop the highlight of a row that changes section.
    nonisolated static func selectionMovesToFirst(
        _ key: RowKey?, from old: [SearchHit], to new: [SearchHit], listFocused: Bool
    ) -> Bool {
        guard listFocused, firstKey(new) != nil else { return false }
        guard let kept = hit(for: key, in: new) else { return true }
        guard let before = hit(for: key, in: old) else { return false }
        return kept.wordsTogether != before.wordsTogether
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

            connectionRowOrSearchField

            Divider()

            content

            Divider()

            // Popover footer. `MenuBarExtra(.window)` does NOT auto-add
            // a Quit item, so we provide an explicit one. Settings is
            // also exposed here for discoverability; macOS users can
            // still use Cmd+, when the popover is focused.
            HStack(spacing: 8) {
                Button {
                    NSApp.activate(ignoringOtherApps: true)
                    openSettings()
                } label: {
                    Label("Settings…", systemImage: "gear")
                }
                .keyboardShortcut(",")
                .buttonStyle(.borderless)
                Spacer()
                Button {
                    connection.disconnect()
                    NSApp.terminate(nil)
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
        .onChange(of: focus) { _, new in
            let byKeyboard = NSApp.currentEvent?.type == .keyDown
            guard new == .results,
                let first = Self.firstRowOnFocus(selection, in: results, byKeyboard: byKeyboard)
            else { return }
            selection = first
            restarts += 1
        }
        .onChange(of: connection.isConnected) { _, connected in
            selection = Self.selectionAfterConnectionChange(selection, connected: connected)
        }
        .onChange(of: results) { old, new in
            // With no row selected, a next page must not select one or scroll.
            if selection == nil, Self.isNextPage(new, after: old) { return }
            if Self.selectionMovesToFirst(
                selection, from: old, to: new, listFocused: focus == .results
            ) {
                restarts += 1
            }
            selection = Self.selectionAfterResultsChange(selection, in: new, listFocused: focus == .results)
        }
        .onChange(of: paging.searchesLoaded) {
            if Self.newSearchStartsOver(listFocused: focus == .results) { restarts += 1 }
        }
        .task {
            connection.connect()
        }
        .task(id: searchKey) { [searchKey] in
            await runSearch(searchKey)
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

    @ViewBuilder
    private var connectionRowOrSearchField: some View {
        if connection.isConnected {
            VStack(spacing: 6) {
                HStack {
                    Image(systemName: "magnifyingglass").foregroundStyle(.secondary)
                    TextField("Search what you've seen", text: $query)
                        .textFieldStyle(.plain)
                        .focused($focus, equals: .field)
                        .onKeyPress(.downArrow, phases: .down) { press in
                            // Shift-Down and the like stay with the field for text selection.
                            guard press.modifiers.isDisjoint(with: [.shift, .command, .option, .control]) else {
                                return .ignored
                            }
                            guard let first = Self.firstKey(results) else { return .ignored }
                            selection = first
                            focus = .results
                            restarts += 1
                            return .handled
                        }
                    if paging.isSearching {
                        ProgressView().controlSize(.small)
                    }
                }
                Picker("Source", selection: Binding(
                    get: { searchFilter.filter },
                    set: { searchFilter.filter = $0 }
                )) {
                    Text("All").tag(SearchFilter.all)
                    Text("Screen").tag(SearchFilter.screen)
                    Text("Audio").tag(SearchFilter.audio)
                }
                .pickerStyle(.segmented)
                .labelsHidden()
            }
            .padding(.horizontal, 12).padding(.vertical, 8)
        } else {
            // From the same availability as the menu bar icon above it, so
            // the two can't disagree (design AD11).
            let a = connection.availability(background: background)
            Label(Self.notConnectedText(a), systemImage: a.badgeSymbol)
                .foregroundStyle(a.tint.color)
                .padding()
        }
    }

    nonisolated static func heldBannerShows(_ a: CaptureAvailability, dismissed: Bool) -> Bool {
        a == .held && !dismissed
    }

    /// What the popover says while the daemon isn't connected.
    nonisolated static func notConnectedText(_ a: CaptureAvailability) -> String {
        a == .backgroundOff
            ? CaptureAvailabilityCopy.popoverBackgroundOff
            : CaptureAvailabilityCopy.settingsText(a)
    }

    /// Keeps the panel out of the desktop reveal (CHR-223). `.moveToActiveSpace`
    /// stops `.stationary` from pinning it to one Space.
    nonisolated static func popoverCollectionBehavior(
        from current: NSWindow.CollectionBehavior
    ) -> NSWindow.CollectionBehavior {
        current
            .subtracting([.managed, .transient, .canJoinAllSpaces])
            .union([.stationary, .moveToActiveSpace])
    }

    @ViewBuilder
    private var content: some View {
        switch Self.searchContent(
            connected: connection.isConnected,
            queryEmpty: searchKey.query.isEmpty,
            isLoading: paging.isSearching,
            searchError: paging.searchFailed,
            hasResults: !results.isEmpty
        ) {
        case .disconnected:
            EmptyView()
        case .prompt:
            Text("Start typing to search your history")
                .foregroundStyle(.secondary)
                .frame(maxWidth: .infinity, maxHeight: .infinity)
        case .searchFailed:
            Text("Couldn't complete the search — try again.")
                .foregroundStyle(.secondary)
                .frame(maxWidth: .infinity, maxHeight: .infinity)
        case .noMatches:
            Text("No matches")
                .foregroundStyle(.secondary)
                .frame(maxWidth: .infinity, maxHeight: .infinity)
        case .results:
            VStack(spacing: 0) {
                ScrollViewReader { proxy in
                    List(selection: $selection) {
                        ForEach(Self.sections(results)) { section in
                            if let title = section.title {
                                Section {
                                    rows(section.hits)
                                } header: {
                                    Text(title).accessibilityAddTraits(.isHeader)
                                }
                            } else {
                                rows(section.hits)
                            }
                        }
                        if paging.footer == .loading { loadingRow }
                    }
                    .listStyle(.plain)
                    .focused($focus, equals: .results)
                    .onKeyPress(.return, phases: .down) { _ in
                        guard let hit = Self.hit(for: selection, in: results) else { return .ignored }
                        open(hit)
                        return .handled
                    }
                    .onKeyPress(.upArrow, phases: .down) { _ in
                        guard Self.isFirst(selection, in: results) else { return .ignored }
                        focus = .field
                        return .handled
                    }
                    .onChange(of: Self.listStart(results, reloads: paging.reloads, restarts: restarts)) {
                        // The list can drop its highlighted row here and keep the
                        // selection. A new selection only shows once the list has
                        // its new rows, so set it in a later turn.
                        Task { startOver(proxy) }
                    }
                }
                if paging.footer == .failed {
                    Divider()
                    failedPage
                }
            }
        }
    }

    private func startOver(_ proxy: ScrollViewProxy) {
        guard let first = results.first else { return }
        selection = Self.selectionAfterResultsChange(
            selection, in: results, listFocused: focus == .results, startsOver: true)
        // `.top` would leave the row under the pinned header. The list can't
        // scroll above its start, so `.bottom` lands at the top.
        proxy.scrollTo(first.rowKey, anchor: .bottom)
    }

    private func rows(_ hits: [SearchHit]) -> some View {
        ForEach(hits, id: \.rowKey) { hit in
            let isLast = hit.rowKey == results.last?.rowKey
            row(hit)
                // Runs when the last row appears. It runs again when a page
                // lands and the visible last row is still the same one.
                .task(id: isLast ? paging.pagesLoaded : nil) {
                    if isLast { loadNextPage() }
                }
        }
    }

    @ViewBuilder
    private func row(_ hit: SearchHit) -> some View {
        switch hit.source {
        case .screen, .audio:
            // Not a Button: in a selectable List a row Button's click only selects.
            ResultRow(hit: hit)
                .frame(maxWidth: .infinity, alignment: .leading)
                .contentShape(Rectangle())
                .simultaneousGesture(TapGesture().onEnded { open(hit) })
                .accessibilityElement(children: .combine)
                .accessibilityAddTraits(.isButton)
                .accessibilityAction { open(hit) }
        case .unknown:
            ResultRow(hit: hit)
                .accessibilityElement(children: .combine)
                .selectionDisabled()
        }
    }

    private var loadingRow: some View {
        ProgressView()
            .controlSize(.small)
            .frame(maxWidth: .infinity)
            .accessibilityLabel("Loading more results")
            .selectionDisabled()
    }

    /// Sits below the list. Tab skips a button inside the list.
    private var failedPage: some View {
        HStack {
            Text("Couldn't load more results.").foregroundStyle(.secondary)
            Button("Try again", action: retryPage).buttonStyle(.link)
        }
        .frame(maxWidth: .infinity)
        .padding(.vertical, 6)
    }

    private var showPausedBanner: Bool {
        startupAlert.pausedOnBoot && !startupAlert.dismissed && connection.currentStatus != nil
    }

    private func runSearch(_ key: SearchKey) async {
        guard !key.query.isEmpty else {
            paging.clear()
            return
        }
        // Start before the debounce. A failure message then goes away at the first
        // keystroke. `.noMatches` also stays hidden while a search is queued
        // (CHR-68).
        let request = paging.newSearch(for: key)
        try? await Task.sleep(for: .milliseconds(200))
        guard !Task.isCancelled, paging.isPending(request) else {
            paging.cancel(request)
            return
        }
        await load(request, for: key)
    }

    private func loadNextPage() {
        guard let request = paging.nextPage() else { return }
        let key = searchKey
        Task { await load(request, for: key) }
    }

    private func retryPage() {
        guard let request = paging.retry() else { return }
        if Self.retryReturnsToList(selection, fieldFocused: focus == .field) { focus = .results }
        let key = searchKey
        Task { await load(request, for: key) }
    }

    private func load(_ first: SearchPaging.Request, for key: SearchKey) async {
        var next: SearchPaging.Request? = first
        while let request = next {
            next = nil
            do {
                let page = try await connection.search(
                    key.query, limit: SearchPaging.pageSize, offset: request.offset,
                    filter: key.filter)
                next = paging.receive(page, for: request)
            } catch is CancellationError {
                paging.cancel(request)
            } catch {
                // The daemon or IPC failed. Say so instead of showing an empty
                // list as "No matches" (CHR-68).
                paging.fail(request)
            }
        }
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
        guard let target = Self.openTarget(for: hit) else { return }
        NSApp.activate(ignoringOtherApps: true)
        switch target {
        case .screenshot(let id):
            openWindow(id: "screenshot", value: id)
        case .transcript(let ref):
            autoplay.request(ref)
            openWindow(id: "transcript", value: ref)
        }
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
