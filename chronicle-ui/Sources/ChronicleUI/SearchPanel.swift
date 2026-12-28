import AppKit
import SwiftUI

/// The search field, its source filter and the result list. The view that
/// holds it decides what a picked result does.
struct SearchPanel: View {
    @Environment(DaemonConnection.self) private var connection
    @Environment(SearchFilterState.self) private var searchFilter
    @Environment(BackgroundService.self) private var background

    @FocusState.Binding var focus: SearchFocus?
    @Binding var selection: RowKey?
    let open: (SearchHit) -> Void
    /// The player shows results above the field, and only while there is a query.
    var resultsAbove = false
    /// What Escape does. Nil leaves the key to others.
    var leave: (() -> Void)?

    @State private var query: String = ""
    @State private var paging = SearchPaging()
    /// Goes up when something other than a reload or a header change must start
    /// the list over.
    @State private var restarts = 0
    /// Goes up when the list must scroll to its selected row.
    @State private var reveals = 0
    @State private var hint = HeldHint()

    enum SearchFocus: Hashable { case field, results }

    /// Which message the search area should render. A pure function of the
    /// inputs so it can be unit-tested without driving the SwiftUI view — the
    /// CHR-68 error-vs-no-match disambiguation lives here.
    enum SearchContent: Equatable {
        case disconnected
        case prompt
        case keepTyping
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
        hasResults: Bool,
        heldLone: Bool = false
    ) -> SearchContent {
        if !connected { return .disconnected }
        if queryEmpty { return .prompt }
        if heldLone { return .keepTyping }
        if !isLoading && searchError { return .searchFailed }
        if !isLoading && !hasResults { return .noMatches }
        return .results
    }

    nonisolated static func sendsRequest(for key: SearchKey) -> Bool {
        !key.query.isEmpty && SearchHold.of(key.query) != .lone
    }

    /// Starts a search for `key`, or clears the list when `key` sends nothing.
    nonisolated static func startSearch(
        for key: SearchKey, paging: inout SearchPaging
    ) -> SearchPaging.Request? {
        guard sendsRequest(for: key) else {
            paging.clear()
            return nil
        }
        return paging.newSearch(for: key)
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

    enum FocusAction: Equatable {
        case none
        /// Select the row and scroll to it.
        case select(RowKey)
        /// Scroll to the selected row.
        case reveal(RowKey)
    }

    /// What the list does when it gets focus. The user can have scrolled the
    /// selected row away. A click focuses the list before it selects a row, so
    /// a click moves nothing. Any other event can be current when Tab moves
    /// focus, such as a scroll that is still running. A button's mouse-up also
    /// counts as the keyboard. So when "Try again" returns focus to the list,
    /// the list shows the selected row.
    nonisolated static func focusAction(
        _ selection: RowKey?, in results: [SearchHit], event: NSEvent.EventType?
    ) -> FocusAction {
        if let event, [.leftMouseDown, .rightMouseDown, .otherMouseDown].contains(event) {
            return .none
        }
        if let kept = retained(selection, in: results) { return .reveal(kept) }
        return firstKey(results).map(FocusAction.select) ?? .none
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
            if resultsAbove {
                if !searchKey.query.isEmpty, connection.isConnected {
                    content.frame(height: 200)
                    Divider()
                }
                connectionRowOrSearchField
            } else {
                connectionRowOrSearchField

                Divider()

                content
            }
        }
        .onKeyPress(.escape, phases: .down) { _ in
            guard let leave else { return .ignored }
            leave()
            return .handled
        }
        .onChange(of: focus) { _, new in
            guard new == .results else { return }
            switch Self.focusAction(selection, in: results, event: NSApp.currentEvent?.type) {
            case .none:
                break
            case .select(let first):
                selection = first
                restarts += 1
            case .reveal:
                reveals += 1
            }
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
        .task(id: searchKey) { [searchKey] in
            await runSearch(searchKey)
        }
        .task(id: query) { [query] in
            await hint.wait(for: query)
        }
    }

    @ViewBuilder
    private var connectionRowOrSearchField: some View {
        if connection.isConnected {
            VStack(spacing: 6) {
                if resultsAbove { hintLine }
                HStack {
                    if resultsAbove {
                        Button("Search") { focus = .field }
                            .buttonStyle(.plain)
                            .keyboardShortcut("f", modifiers: .command)
                            .focusable(false)
                            .accessibilityHidden(true)
                    }
                    Image(systemName: "magnifyingglass").foregroundStyle(.secondary)
                    TextField("Search what you've seen", text: $query)
                        .textFieldStyle(.plain)
                        .focused($focus, equals: .field)
                        .onSubmit(retry)
                        .accessibilityLabel(resultsAbove ? "Search" : "Search what you've seen")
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
                if !resultsAbove { hintLine }
            }
            .padding(.horizontal, 12).padding(.vertical, 8)
        } else {
            // From the same availability as the menu bar icon, so the two can't
            // disagree (design AD11).
            let a = connection.availability(background: background)
            Label(Self.notConnectedText(a), systemImage: a.badgeSymbol)
                .foregroundStyle(a.tint.color)
                .padding()
        }
    }

    /// Keeps its height while there is a query, so the list doesn't move when
    /// the hint comes and goes.
    @ViewBuilder
    private var hintLine: some View {
        if !searchKey.query.isEmpty {
            Text(hint.letter.map(Self.hintText) ?? " ")
                .foregroundStyle(.secondary)
                .lineLimit(1)
                .truncationMode(.tail)
                .frame(maxWidth: .infinity, alignment: .leading)
                .accessibilityHidden(hint.letter == nil)
        }
    }

    nonisolated static func hintText(_ held: String) -> String {
        "Keep typing, or put \"\(held)\" in quotes to search for it."
    }

    /// What stands in the field's place while the daemon isn't connected.
    nonisolated static func notConnectedText(_ a: CaptureAvailability) -> String {
        a == .backgroundOff
            ? CaptureAvailabilityCopy.popoverBackgroundOff
            : CaptureAvailabilityCopy.settingsText(a)
    }

    @ViewBuilder
    private var content: some View {
        switch Self.searchContent(
            connected: connection.isConnected,
            queryEmpty: searchKey.query.isEmpty,
            isLoading: paging.isSearching,
            searchError: paging.searchFailed,
            hasResults: !results.isEmpty,
            heldLone: SearchHold.of(searchKey.query) == .lone
        ) {
        case .disconnected:
            EmptyView()
        case .prompt:
            Text("Start typing to search your history")
                .foregroundStyle(.secondary)
                .frame(maxWidth: .infinity, maxHeight: .infinity)
        case .keepTyping:
            Text("Keep typing to search")
                .foregroundStyle(.secondary)
                .frame(maxWidth: .infinity, maxHeight: .infinity)
        case .searchFailed:
            VStack(spacing: 6) {
                Text("Couldn't complete the search.").foregroundStyle(.secondary)
                Button("Try again", action: retry).buttonStyle(.link)
            }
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
                    .onChange(of: reveals) {
                        // `.center` keeps the row clear of a pinned header.
                        if let selection { proxy.scrollTo(selection, anchor: .center) }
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
            Button("Try again", action: retry).buttonStyle(.link)
        }
        .frame(maxWidth: .infinity)
        .padding(.vertical, 6)
    }

    private func runSearch(_ key: SearchKey) async {
        // Start before the debounce. A failure message then goes away at the first
        // keystroke. `.noMatches` also stays hidden while a search is queued
        // (CHR-68).
        guard let request = Self.startSearch(for: key, paging: &paging) else { return }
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

    private func retry() {
        // The search's button goes away with the failure, so keep the keyboard in the panel.
        if paging.searchFailed { focus = .field }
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
}
