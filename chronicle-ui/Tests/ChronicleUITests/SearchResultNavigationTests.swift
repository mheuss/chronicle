import Testing

@testable import ChronicleUI

@Suite("SearchPopoverView result navigation", .watchdog)
struct SearchResultNavigationTests {
    private func hit(
        _ source: SearchHitSource, id: Int64, timestampMs: Int64 = 0, together: Bool? = nil
    ) -> SearchHit {
        SearchHit(
            id: id, source: source, timestampMs: timestampMs, appName: nil, appBundleId: nil,
            windowTitle: nil, imagePath: nil, endTimestampMs: nil,
            audioSource: nil, snippet: "", rank: 0, wordsTogether: together
        )
    }

    @Test("hits with a section are split under their headers, in list order")
    func sectionsSplit() {
        let results = [
            hit(.screen, id: 1, together: true), hit(.audio, id: 2, together: true),
            hit(.screen, id: 3, together: false),
        ]
        let sections = SearchPopoverView.sections(results)
        #expect(sections.map(\.title) == ["Words together", "Words apart"])
        #expect(sections.map { $0.hits.map(\.id) } == [[1, 2], [3]])
    }

    @Test("a single section still gets its header")
    func oneSection() {
        let sections = SearchPopoverView.sections([hit(.screen, id: 1, together: true)])
        #expect(sections.map(\.title) == ["Words together"])
    }

    @Test("a section keeps its id when its first hit changes")
    func sectionIdsAreStable() {
        let old = SearchPopoverView.sections([
            hit(.audio, id: 9, together: true), hit(.screen, id: 1, together: true),
            hit(.screen, id: 3, together: false),
        ])
        let new = SearchPopoverView.sections([
            hit(.screen, id: 1, together: true), hit(.screen, id: 4, together: false),
        ])
        #expect(old.map(\.id) == new.map(\.id))
        #expect(Set(old.map(\.id)).count == 2)
    }

    @Test("hits with no section form one list with no header")
    func noSections() {
        let sections = SearchPopoverView.sections([hit(.screen, id: 1), hit(.audio, id: 2)])
        #expect(sections.map(\.title) == [nil])
        #expect(sections.map(\.hits.count) == [2])
        let none = SearchPopoverView.sections([])
        #expect(none.isEmpty)
    }

    @Test("a screen hit opens its screenshot")
    func screenOpensScreenshot() {
        #expect(SearchPopoverView.openTarget(for: hit(.screen, id: 7)) == .screenshot(7))
    }

    @Test("an audio hit opens its transcript at the hit's timestamp")
    func audioOpensTranscript() {
        let target = SearchPopoverView.openTarget(for: hit(.audio, id: 9, timestampMs: 1_234))
        #expect(target == .transcript(TranscriptRef(id: 9, startTimestampMs: 1_234)))
    }

    @Test("an unknown hit opens nothing")
    func unknownOpensNothing() {
        #expect(SearchPopoverView.openTarget(for: hit(.unknown, id: 3)) == nil)
    }

    @Test("the first key is nil for no results")
    func firstKeyEmpty() {
        #expect(SearchPopoverView.firstKey([]) == nil)
    }

    @Test("the first key skips unknown hits")
    func firstKeySkipsUnknown() {
        let results = [hit(.unknown, id: 1), hit(.audio, id: 2), hit(.screen, id: 3)]
        #expect(SearchPopoverView.firstKey(results) == RowKey(source: .audio, id: 2))
    }

    @Test("the first key is nil when every hit is unknown")
    func firstKeyAllUnknown() {
        #expect(SearchPopoverView.firstKey([hit(.unknown, id: 1)]) == nil)
    }

    @Test("isFirst is true only for the first selectable key")
    func isFirstMatchesFirstKey() {
        let results = [hit(.screen, id: 1), hit(.audio, id: 2)]
        #expect(SearchPopoverView.isFirst(RowKey(source: .screen, id: 1), in: results))
        #expect(!SearchPopoverView.isFirst(RowKey(source: .audio, id: 2), in: results))
    }

    @Test("isFirst skips a leading unknown row")
    func isFirstSkipsLeadingUnknown() {
        let results = [hit(.unknown, id: 1), hit(.audio, id: 2)]
        #expect(SearchPopoverView.isFirst(RowKey(source: .audio, id: 2), in: results))
        #expect(!SearchPopoverView.isFirst(RowKey(source: .unknown, id: 1), in: results))
    }

    @Test("isFirst is false for no selection and for no results")
    func isFirstFalseWithoutSelectionOrResults() {
        #expect(!SearchPopoverView.isFirst(nil, in: [hit(.screen, id: 1)]))
        #expect(!SearchPopoverView.isFirst(RowKey(source: .screen, id: 1), in: []))
    }

    @Test("a key resolves to its hit, and the source tells equal ids apart")
    func hitForKeyUsesSourceAndId() throws {
        let results = [hit(.screen, id: 1), hit(.audio, id: 1)]
        let found = try #require(SearchPopoverView.hit(for: RowKey(source: .audio, id: 1), in: results))
        #expect(found.source == .audio)
        #expect(found.id == 1)
    }

    @Test("no selection or a missing key resolves to no hit")
    func hitForMissingKey() {
        let results = [hit(.screen, id: 1)]
        #expect(SearchPopoverView.hit(for: nil, in: results) == nil)
        #expect(SearchPopoverView.hit(for: RowKey(source: .screen, id: 2), in: results) == nil)
    }

    @Test("a key resolves to no hit in an empty result list")
    func hitForEmptyResults() {
        #expect(SearchPopoverView.hit(for: RowKey(source: .screen, id: 1), in: []) == nil)
    }

    @Test("a selection still in the results is kept")
    func retainedKeepsPresentKey() {
        let key = RowKey(source: .audio, id: 4)
        #expect(SearchPopoverView.retained(key, in: [hit(.audio, id: 4)]) == key)
    }

    @Test("a selection that left the results is dropped")
    func retainedDropsMissingKey() {
        let key = RowKey(source: .audio, id: 4)
        #expect(SearchPopoverView.retained(key, in: [hit(.screen, id: 4)]) == nil)
        #expect(SearchPopoverView.retained(nil, in: [hit(.screen, id: 4)]) == nil)
    }

    @Test("no selection is kept in an empty result list")
    func retainedEmptyResults() {
        #expect(SearchPopoverView.retained(RowKey(source: .audio, id: 4), in: []) == nil)
    }

    @Test("new results clear the selection when the list doesn't have focus")
    func newResultsClearSelectionWithoutListFocus() {
        let key = RowKey(source: .audio, id: 4)
        let results = [hit(.screen, id: 1), hit(.audio, id: 4)]
        #expect(SearchPopoverView.selectionAfterResultsChange(key, in: results, listFocused: false) == nil)
    }

    @Test("new results keep a focused list's selection when it is still there")
    func newResultsKeepPresentSelectionWithListFocus() {
        let key = RowKey(source: .audio, id: 4)
        let results = [hit(.screen, id: 1), hit(.audio, id: 4)]
        #expect(SearchPopoverView.selectionAfterResultsChange(key, in: results, listFocused: true) == key)
    }

    @Test("new results move a focused list's lost or missing selection to the first row")
    func newResultsSelectFirstRowWithListFocus() {
        let results = [hit(.unknown, id: 9), hit(.screen, id: 1), hit(.audio, id: 4)]
        let first = RowKey(source: .screen, id: 1)
        #expect(SearchPopoverView.selectionAfterResultsChange(RowKey(source: .audio, id: 7), in: results, listFocused: true) == first)
        #expect(SearchPopoverView.selectionAfterResultsChange(nil, in: results, listFocused: true) == first)
    }

    @Test("empty results leave a focused list with no selection")
    func emptyResultsLeaveNoSelection() {
        #expect(SearchPopoverView.selectionAfterResultsChange(RowKey(source: .audio, id: 4), in: [], listFocused: true) == nil)
    }

    @Test("all-unknown results leave a focused list with no selection")
    func allUnknownResultsLeaveNoSelection() {
        let results = [hit(.unknown, id: 4), hit(.unknown, id: 5)]
        #expect(SearchPopoverView.selectionAfterResultsChange(RowKey(source: .audio, id: 4), in: results, listFocused: true) == nil)
        #expect(SearchPopoverView.selectionAfterResultsChange(nil, in: results, listFocused: true) == nil)
    }

    @Test("a list that starts over selects its first selectable row, but only with focus")
    func startOverSelectsTheFirstRow() {
        let results = [hit(.unknown, id: 1), hit(.screen, id: 2), hit(.screen, id: 3)]
        let key = RowKey(source: .screen, id: 3)
        #expect(SearchPopoverView.selectionAfterResultsChange(
            key, in: results, listFocused: true, startsOver: true) == RowKey(source: .screen, id: 2))
        #expect(SearchPopoverView.selectionAfterResultsChange(
            key, in: results, listFocused: false, startsOver: true) == nil)
    }

    @Test(
        "a list starts over when its headers come or go",
        arguments: [(nil, true), (nil, false), (true, nil), (false, nil)] as [(Bool?, Bool?)]
    )
    func headerChangeStartsOver(old: Bool?, new: Bool?) {
        let before = SearchPopoverView.listStart([hit(.screen, id: 1, together: old)], reloads: 0, restarts: 0)
        let after = SearchPopoverView.listStart([hit(.screen, id: 1, together: new)], reloads: 0, restarts: 0)
        #expect(before != after)
    }

    @Test("a focused list's selection moves to the first row only when its own row is gone")
    func selectionMovesWhenItsRowIsGone() {
        let results = [hit(.screen, id: 1), hit(.screen, id: 2)]
        let gone = RowKey(source: .audio, id: 2)
        let first = RowKey(source: .screen, id: 1)
        let moves = SearchPopoverView.selectionMovesToFirst(gone, from: [], to: results, listFocused: true)
        #expect(moves)
        // A selected first row must not scroll the list when a page lands.
        let firstMoves = SearchPopoverView.selectionMovesToFirst(
            first, from: results, to: results, listFocused: true)
        #expect(!firstMoves)
        let unfocused = SearchPopoverView.selectionMovesToFirst(gone, from: [], to: results, listFocused: false)
        #expect(!unfocused)
        let nothingToSelect = SearchPopoverView.selectionMovesToFirst(
            gone, from: [], to: [hit(.unknown, id: 3)], listFocused: true)
        #expect(!nothingToSelect)
        let before = SearchPopoverView.listStart(results, reloads: 0, restarts: 0)
        let after = SearchPopoverView.listStart(results, reloads: 0, restarts: 1)
        #expect(before != after)
    }

    @Test("a focused list starts over when its selected row changes section")
    func selectionMovesWhenItsRowChangesSection() {
        let together = [hit(.screen, id: 1, together: true), hit(.screen, id: 2, together: true)]
        let apart = [hit(.screen, id: 1, together: true), hit(.screen, id: 2, together: false)]
        let row = RowKey(source: .screen, id: 2)
        let down = SearchPopoverView.selectionMovesToFirst(row, from: together, to: apart, listFocused: true)
        #expect(down)
        let up = SearchPopoverView.selectionMovesToFirst(row, from: apart, to: together, listFocused: true)
        #expect(up)
        let same = SearchPopoverView.selectionMovesToFirst(row, from: apart, to: apart, listFocused: true)
        #expect(!same)
        let unfocused = SearchPopoverView.selectionMovesToFirst(row, from: together, to: apart, listFocused: false)
        #expect(!unfocused)
    }

    @Test("spaces around a query do not make a new search")
    func searchKeyIgnoresOuterSpaces() {
        #expect(
            SearchPopoverView.SearchKey(typed: " deploy failed ", filter: .all)
                == SearchPopoverView.SearchKey(typed: "deploy failed", filter: .all))
        #expect(
            SearchPopoverView.SearchKey(typed: "deploy failed", filter: .all)
                != SearchPopoverView.SearchKey(typed: "deployfailed", filter: .all))
        #expect(
            SearchPopoverView.SearchKey(typed: "deploy", filter: .all)
                != SearchPopoverView.SearchKey(typed: "deploy", filter: .audio))
    }

    @Test("a list that gets focus from the keyboard picks its first row when none is selected")
    func focusPicksTheFirstRow() {
        let results = [hit(.unknown, id: 9), hit(.screen, id: 1), hit(.screen, id: 2)]
        #expect(
            SearchPopoverView.firstRowOnFocus(nil, in: results, byKeyboard: true)
                == RowKey(source: .screen, id: 1))
        // The list must not jump away from a row the user clicks.
        #expect(SearchPopoverView.firstRowOnFocus(nil, in: results, byKeyboard: false) == nil)
        let selected = RowKey(source: .screen, id: 2)
        #expect(SearchPopoverView.firstRowOnFocus(selected, in: results, byKeyboard: true) == nil)
        #expect(SearchPopoverView.firstRowOnFocus(nil, in: [], byKeyboard: true) == nil)
    }

    @Test("losing the connection clears the selection")
    func disconnectClearsTheSelection() {
        let row = RowKey(source: .screen, id: 1)
        #expect(SearchPopoverView.selectionAfterConnectionChange(row, connected: false) == nil)
        #expect(SearchPopoverView.selectionAfterConnectionChange(row, connected: true) == row)
    }

    @Test("only results that continue the old list count as a next page")
    func nextPageContinuesTheList() {
        let old = [hit(.screen, id: 1), hit(.screen, id: 2)]
        let longer = SearchPopoverView.isNextPage(old + [hit(.screen, id: 3)], after: old)
        #expect(longer)
        let replaced = SearchPopoverView.isNextPage([hit(.screen, id: 3)] + old, after: old)
        #expect(!replaced)
        let firstPage = SearchPopoverView.isNextPage(old, after: [])
        #expect(!firstPage)
    }

    @Test("a new search starts the list over unless the list has focus")
    func newSearchStartsOver() {
        let unfocused = SearchPopoverView.newSearchStartsOver(listFocused: false)
        #expect(unfocused)
        let focused = SearchPopoverView.newSearchStartsOver(listFocused: true)
        #expect(!focused)
    }

    @Test("a retry returns to the list only when a row is selected and the field has no focus")
    func retryReturnsToList() {
        let fromButton = SearchPopoverView.retryReturnsToList(hit(.screen, id: 1).rowKey, fieldFocused: false)
        #expect(fromButton)
        let fromField = SearchPopoverView.retryReturnsToList(hit(.screen, id: 1).rowKey, fieldFocused: true)
        #expect(!fromField)
        let nothingSelected = SearchPopoverView.retryReturnsToList(nil, fieldFocused: false)
        #expect(!nothingSelected)
    }

    @Test("a list starts over when a reload lands")
    func reloadStartsOver() {
        let results = [hit(.screen, id: 1)]
        #expect(
            SearchPopoverView.listStart(results, reloads: 0, restarts: 0)
                != SearchPopoverView.listStart(results, reloads: 1, restarts: 0))
    }

    @Test(
        "the next page does not start the list over or move the selection",
        arguments: [(nil, nil), (true, true), (true, false), (false, false)] as [(Bool?, Bool?)]
    )
    func nextPageKeepsTheList(listed: Bool?, page: Bool?) throws {
        var paging = SearchPaging()
        let first = paging.newSearch()
        _ = paging.receive((0..<50).map { hit(.screen, id: $0, together: listed) }, for: first)
        let before = SearchPopoverView.listStart(paging.hits, reloads: paging.reloads, restarts: 0)
        let request = paging.nextPage()
        let next = try #require(request)
        _ = paging.receive((50..<100).map { hit(.screen, id: $0, together: page) }, for: next)
        #expect(paging.hits.count == 100)
        #expect(SearchPopoverView.listStart(paging.hits, reloads: paging.reloads, restarts: 0) == before)
        let key = RowKey(source: .screen, id: 45)
        #expect(SearchPopoverView.selectionAfterResultsChange(
            key, in: paging.hits, listFocused: true) == key)
    }
}
