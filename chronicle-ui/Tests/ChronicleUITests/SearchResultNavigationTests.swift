import AppKit
import Testing

@testable import ChronicleUI

@Suite("Search result navigation", .watchdog)
struct SearchResultNavigationTests {
    private func hit(
        _ source: SearchHitSource, id: Int64, timestampMs: Int64 = 0, displayId: String? = nil, together: Bool? = nil
    ) -> SearchHit {
        SearchHit(
            id: id, source: source, timestampMs: timestampMs, appName: nil, appBundleId: nil,
            windowTitle: nil, displayId: displayId, endTimestampMs: nil,
            audioSource: nil, snippet: "", rank: 0, wordsTogether: together
        )
    }

    @Test("hits with a section are split under their headers, in list order")
    func sectionsSplit() {
        let results = [
            hit(.screen, id: 1, together: true), hit(.audio, id: 2, together: true),
            hit(.screen, id: 3, together: false),
        ]
        let sections = SearchPanel.sections(results)
        #expect(sections.map(\.title) == ["Words together", "Words apart"])
        #expect(sections.map { $0.hits.map(\.id) } == [[1, 2], [3]])
    }

    @Test("a single section still gets its header")
    func oneSection() {
        let sections = SearchPanel.sections([hit(.screen, id: 1, together: true)])
        #expect(sections.map(\.title) == ["Words together"])
    }

    @Test("a section keeps its id when its first hit changes")
    func sectionIdsAreStable() {
        let old = SearchPanel.sections([
            hit(.audio, id: 9, together: true), hit(.screen, id: 1, together: true),
            hit(.screen, id: 3, together: false),
        ])
        let new = SearchPanel.sections([
            hit(.screen, id: 1, together: true), hit(.screen, id: 4, together: false),
        ])
        #expect(old.map(\.id) == new.map(\.id))
        #expect(Set(old.map(\.id)).count == 2)
    }

    @Test("hits with no section form one list with no header")
    func noSections() {
        let sections = SearchPanel.sections([hit(.screen, id: 1), hit(.audio, id: 2)])
        #expect(sections.map(\.title) == [nil])
        #expect(sections.map(\.hits.count) == [2])
        let none = SearchPanel.sections([])
        #expect(none.isEmpty)
    }

    @Test func aScreenHitTargetsItsDisplay() {
        let target = SearchPopoverView.target(for: hit(.screen, id: 7, timestampMs: 1_234, displayId: "9"))
        #expect(target == .screen(rowId: 7, displayId: "9", ms: 1_234))
    }

    @Test func anAudioHitTargetsItsTime() {
        #expect(SearchPopoverView.target(for: hit(.audio, id: 9, timestampMs: 1_234)) == .audio(ms: 1_234))
        let whole = SearchHit(
            id: 9, source: .audio, timestampMs: 1_234, appName: nil, appBundleId: nil, windowTitle: nil,
            displayId: nil, endTimestampMs: 5_000, audioSource: "mic", snippet: "", rank: 0, wordsTogether: nil)
        #expect(SearchPopoverView.target(for: whole) == .audio(
            ms: 1_234, segment: PlaybackSegment(id: 9, startMs: 1_234, endMs: 5_000, source: "mic")))
    }

    @Test func anUnknownHitOpensNothing() {
        #expect(SearchPopoverView.target(for: hit(.unknown, id: 3)) == nil)
    }

    @MainActor @Test func openingThePlayerClosesThePopover() {
        let requests = LookbackRequests()
        var steps: [String] = []
        SearchPopoverView.show(.audio(ms: 5), in: requests, closePopover: { steps.append("close") }) {
            steps.append(requests.pending == .audio(ms: 5) ? "open" : "open with no request")
        }
        #expect(steps == ["close", "open"])
    }

    @Test("the first key is nil for no results")
    func firstKeyEmpty() {
        #expect(SearchPanel.firstKey([]) == nil)
    }

    @Test("the first key skips unknown hits")
    func firstKeySkipsUnknown() {
        let results = [hit(.unknown, id: 1), hit(.audio, id: 2), hit(.screen, id: 3)]
        #expect(SearchPanel.firstKey(results) == RowKey(source: .audio, id: 2))
    }

    @Test("the first key is nil when every hit is unknown")
    func firstKeyAllUnknown() {
        #expect(SearchPanel.firstKey([hit(.unknown, id: 1)]) == nil)
    }

    @Test("isFirst is true only for the first selectable key")
    func isFirstMatchesFirstKey() {
        let results = [hit(.screen, id: 1), hit(.audio, id: 2)]
        #expect(SearchPanel.isFirst(RowKey(source: .screen, id: 1), in: results))
        #expect(!SearchPanel.isFirst(RowKey(source: .audio, id: 2), in: results))
    }

    @Test("isFirst skips a leading unknown row")
    func isFirstSkipsLeadingUnknown() {
        let results = [hit(.unknown, id: 1), hit(.audio, id: 2)]
        #expect(SearchPanel.isFirst(RowKey(source: .audio, id: 2), in: results))
        #expect(!SearchPanel.isFirst(RowKey(source: .unknown, id: 1), in: results))
    }

    @Test("isFirst is false for no selection and for no results")
    func isFirstFalseWithoutSelectionOrResults() {
        #expect(!SearchPanel.isFirst(nil, in: [hit(.screen, id: 1)]))
        #expect(!SearchPanel.isFirst(RowKey(source: .screen, id: 1), in: []))
    }

    @Test("a key resolves to its hit, and the source tells equal ids apart")
    func hitForKeyUsesSourceAndId() throws {
        let results = [hit(.screen, id: 1), hit(.audio, id: 1)]
        let found = try #require(SearchPanel.hit(for: RowKey(source: .audio, id: 1), in: results))
        #expect(found.source == .audio)
        #expect(found.id == 1)
    }

    @Test("no selection or a missing key resolves to no hit")
    func hitForMissingKey() {
        let results = [hit(.screen, id: 1)]
        #expect(SearchPanel.hit(for: nil, in: results) == nil)
        #expect(SearchPanel.hit(for: RowKey(source: .screen, id: 2), in: results) == nil)
    }

    @Test("a key resolves to no hit in an empty result list")
    func hitForEmptyResults() {
        #expect(SearchPanel.hit(for: RowKey(source: .screen, id: 1), in: []) == nil)
    }

    @Test("a selection still in the results is kept")
    func retainedKeepsPresentKey() {
        let key = RowKey(source: .audio, id: 4)
        #expect(SearchPanel.retained(key, in: [hit(.audio, id: 4)]) == key)
    }

    @Test("a selection that left the results is dropped")
    func retainedDropsMissingKey() {
        let key = RowKey(source: .audio, id: 4)
        #expect(SearchPanel.retained(key, in: [hit(.screen, id: 4)]) == nil)
        #expect(SearchPanel.retained(nil, in: [hit(.screen, id: 4)]) == nil)
    }

    @Test("no selection is kept in an empty result list")
    func retainedEmptyResults() {
        #expect(SearchPanel.retained(RowKey(source: .audio, id: 4), in: []) == nil)
    }

    @Test("new results clear the selection when the list doesn't have focus")
    func newResultsClearSelectionWithoutListFocus() {
        let key = RowKey(source: .audio, id: 4)
        let results = [hit(.screen, id: 1), hit(.audio, id: 4)]
        #expect(SearchPanel.selectionAfterResultsChange(key, in: results, listFocused: false) == nil)
    }

    @Test("new results keep a focused list's selection when it is still there")
    func newResultsKeepPresentSelectionWithListFocus() {
        let key = RowKey(source: .audio, id: 4)
        let results = [hit(.screen, id: 1), hit(.audio, id: 4)]
        #expect(SearchPanel.selectionAfterResultsChange(key, in: results, listFocused: true) == key)
    }

    @Test("new results move a focused list's lost or missing selection to the first row")
    func newResultsSelectFirstRowWithListFocus() {
        let results = [hit(.unknown, id: 9), hit(.screen, id: 1), hit(.audio, id: 4)]
        let first = RowKey(source: .screen, id: 1)
        #expect(SearchPanel.selectionAfterResultsChange(RowKey(source: .audio, id: 7), in: results, listFocused: true) == first)
        #expect(SearchPanel.selectionAfterResultsChange(nil, in: results, listFocused: true) == first)
    }

    @Test("empty results leave a focused list with no selection")
    func emptyResultsLeaveNoSelection() {
        #expect(SearchPanel.selectionAfterResultsChange(RowKey(source: .audio, id: 4), in: [], listFocused: true) == nil)
    }

    @Test("all-unknown results leave a focused list with no selection")
    func allUnknownResultsLeaveNoSelection() {
        let results = [hit(.unknown, id: 4), hit(.unknown, id: 5)]
        #expect(SearchPanel.selectionAfterResultsChange(RowKey(source: .audio, id: 4), in: results, listFocused: true) == nil)
        #expect(SearchPanel.selectionAfterResultsChange(nil, in: results, listFocused: true) == nil)
    }

    @Test("a list that starts over selects its first selectable row, but only with focus")
    func startOverSelectsTheFirstRow() {
        let results = [hit(.unknown, id: 1), hit(.screen, id: 2), hit(.screen, id: 3)]
        let key = RowKey(source: .screen, id: 3)
        #expect(SearchPanel.selectionAfterResultsChange(
            key, in: results, listFocused: true, startsOver: true) == RowKey(source: .screen, id: 2))
        #expect(SearchPanel.selectionAfterResultsChange(
            key, in: results, listFocused: false, startsOver: true) == nil)
    }

    @Test(
        "a list starts over when its headers come or go",
        arguments: [(nil, true), (nil, false), (true, nil), (false, nil)] as [(Bool?, Bool?)]
    )
    func headerChangeStartsOver(old: Bool?, new: Bool?) {
        let before = SearchPanel.listStart([hit(.screen, id: 1, together: old)], reloads: 0, restarts: 0)
        let after = SearchPanel.listStart([hit(.screen, id: 1, together: new)], reloads: 0, restarts: 0)
        #expect(before != after)
    }

    @Test("a focused list's selection moves to the first row when its own row is gone")
    func selectionMovesWhenItsRowIsGone() {
        let results = [hit(.screen, id: 1), hit(.screen, id: 2)]
        let gone = RowKey(source: .audio, id: 2)
        let first = RowKey(source: .screen, id: 1)
        let moves = SearchPanel.selectionMovesToFirst(gone, from: [], to: results, listFocused: true)
        #expect(moves)
        // A selected first row must not scroll the list when a page lands.
        let firstMoves = SearchPanel.selectionMovesToFirst(
            first, from: results, to: results, listFocused: true)
        #expect(!firstMoves)
        let unfocused = SearchPanel.selectionMovesToFirst(gone, from: [], to: results, listFocused: false)
        #expect(!unfocused)
        let nothingToSelect = SearchPanel.selectionMovesToFirst(
            gone, from: [], to: [hit(.unknown, id: 3)], listFocused: true)
        #expect(!nothingToSelect)
        let before = SearchPanel.listStart(results, reloads: 0, restarts: 0)
        let after = SearchPanel.listStart(results, reloads: 0, restarts: 1)
        #expect(before != after)
    }

    @Test("a focused list starts over when its selected row changes section")
    func selectionMovesWhenItsRowChangesSection() {
        let together = [hit(.screen, id: 1, together: true), hit(.screen, id: 2, together: true)]
        let apart = [hit(.screen, id: 1, together: true), hit(.screen, id: 2, together: false)]
        let row = RowKey(source: .screen, id: 2)
        let down = SearchPanel.selectionMovesToFirst(row, from: together, to: apart, listFocused: true)
        #expect(down)
        let up = SearchPanel.selectionMovesToFirst(row, from: apart, to: together, listFocused: true)
        #expect(up)
        let same = SearchPanel.selectionMovesToFirst(row, from: apart, to: apart, listFocused: true)
        #expect(!same)
        let unfocused = SearchPanel.selectionMovesToFirst(row, from: together, to: apart, listFocused: false)
        #expect(!unfocused)
    }

    @Test("spaces around a query do not make a new search")
    func searchKeyIgnoresOuterSpaces() {
        #expect(
            SearchPanel.SearchKey(typed: " deploy failed ", filter: .all)
                == SearchPanel.SearchKey(typed: "deploy failed", filter: .all))
        #expect(
            SearchPanel.SearchKey(typed: "deploy failed", filter: .all)
                != SearchPanel.SearchKey(typed: "deployfailed", filter: .all))
        #expect(
            SearchPanel.SearchKey(typed: "deploy", filter: .all)
                != SearchPanel.SearchKey(typed: "deploy", filter: .audio))
    }

    @Test("a list that gets focus from the keyboard picks its first row when none is selected")
    func focusPicksTheFirstRow() {
        let results = [hit(.unknown, id: 9), hit(.screen, id: 1), hit(.screen, id: 2)]
        #expect(
            SearchPanel.focusAction(nil, in: results, event: .keyDown)
                == .select(RowKey(source: .screen, id: 1)))
        #expect(SearchPanel.focusAction(nil, in: [], event: .keyDown) == .none)
        let gone = RowKey(source: .screen, id: 7)
        #expect(
            SearchPanel.focusAction(gone, in: results, event: .keyDown)
                == .select(RowKey(source: .screen, id: 1)))
    }

    @Test(
        "only a mouse-down counts as a click, so Tab picks a row while the list or pointer moves",
        arguments: [nil, .keyDown, .scrollWheel, .mouseMoved, .leftMouseDragged] as [NSEvent.EventType?]
    )
    func focusDuringOtherEvents(event: NSEvent.EventType?) {
        let results = [hit(.screen, id: 1)]
        #expect(SearchPanel.focusAction(nil, in: results, event: event) == .select(results[0].rowKey))
    }

    @Test(
        "a click never moves the list, so the clicked row is the one that opens",
        arguments: [.leftMouseDown, .rightMouseDown, .otherMouseDown] as [NSEvent.EventType]
    )
    func clickLeavesTheList(event: NSEvent.EventType) {
        let results = [hit(.screen, id: 1), hit(.screen, id: 2)]
        #expect(SearchPanel.focusAction(nil, in: results, event: event) == .none)
        #expect(SearchPanel.focusAction(results[1].rowKey, in: results, event: event) == .none)
    }

    @Test("a list that gets focus from the keyboard shows its selected row and keeps it")
    func focusRevealsTheSelection() {
        let results = [hit(.screen, id: 1), hit(.screen, id: 2)]
        #expect(
            SearchPanel.focusAction(results[1].rowKey, in: results, event: .keyDown)
                == .reveal(results[1].rowKey))
    }

    @Test("losing the connection clears the selection")
    func disconnectClearsTheSelection() {
        let row = RowKey(source: .screen, id: 1)
        #expect(SearchPanel.selectionAfterConnectionChange(row, connected: false) == nil)
        #expect(SearchPanel.selectionAfterConnectionChange(row, connected: true) == row)
    }

    @Test("only results that continue the old list count as a next page")
    func nextPageContinuesTheList() {
        let old = [hit(.screen, id: 1), hit(.screen, id: 2)]
        let longer = SearchPanel.isNextPage(old + [hit(.screen, id: 3)], after: old)
        #expect(longer)
        let replaced = SearchPanel.isNextPage([hit(.screen, id: 3)] + old, after: old)
        #expect(!replaced)
        let firstPage = SearchPanel.isNextPage(old, after: [])
        #expect(!firstPage)
    }

    @Test("a new search starts the list over unless the list has focus")
    func newSearchStartsOver() {
        let unfocused = SearchPanel.newSearchStartsOver(listFocused: false)
        #expect(unfocused)
        let focused = SearchPanel.newSearchStartsOver(listFocused: true)
        #expect(!focused)
    }

    @Test("a retry returns to the list only when a row is selected and the field has no focus")
    func retryReturnsToList() {
        let fromButton = SearchPanel.retryReturnsToList(hit(.screen, id: 1).rowKey, fieldFocused: false)
        #expect(fromButton)
        let fromField = SearchPanel.retryReturnsToList(hit(.screen, id: 1).rowKey, fieldFocused: true)
        #expect(!fromField)
        let nothingSelected = SearchPanel.retryReturnsToList(nil, fieldFocused: false)
        #expect(!nothingSelected)
    }

    @Test("a list starts over when a reload lands")
    func reloadStartsOver() {
        let results = [hit(.screen, id: 1)]
        #expect(
            SearchPanel.listStart(results, reloads: 0, restarts: 0)
                != SearchPanel.listStart(results, reloads: 1, restarts: 0))
    }

    @Test(
        "the next page does not start the list over or move the selection",
        arguments: [(nil, nil), (true, true), (true, false), (false, false)] as [(Bool?, Bool?)]
    )
    func nextPageKeepsTheList(listed: Bool?, page: Bool?) throws {
        var paging = SearchPaging()
        let first = paging.newSearch()
        _ = paging.receive((0..<50).map { hit(.screen, id: $0, together: listed) }, for: first)
        let before = SearchPanel.listStart(paging.hits, reloads: paging.reloads, restarts: 0)
        let request = paging.nextPage()
        let next = try #require(request)
        _ = paging.receive((50..<100).map { hit(.screen, id: $0, together: page) }, for: next)
        #expect(paging.hits.count == 100)
        #expect(SearchPanel.listStart(paging.hits, reloads: paging.reloads, restarts: 0) == before)
        let key = RowKey(source: .screen, id: 45)
        #expect(SearchPanel.selectionAfterResultsChange(
            key, in: paging.hits, listFocused: true) == key)
    }
}
