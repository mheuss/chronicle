import Testing

@testable import ChronicleUI

@Suite("SearchPanel content state", .watchdog)
struct SearchContentStateTests {
    // The core of CHR-68: a daemon/IPC error must read as a failure, never as
    // a clean "No matches".
    @Test("daemon error surfaces the failure message, not no-matches")
    func errorBeatsNoMatches() {
        let state = SearchPanel.searchContent(
            connected: true, queryEmpty: false, isLoading: false,
            searchError: true, hasResults: false
        )
        #expect(state == .searchFailed)
    }

    @Test("empty results without an error reads as no-matches")
    func emptyResultsAreNoMatches() {
        let state = SearchPanel.searchContent(
            connected: true, queryEmpty: false, isLoading: false,
            searchError: false, hasResults: false
        )
        #expect(state == .noMatches)
    }

    @Test("while loading, neither error nor no-match is shown")
    func loadingSuppressesMessages() {
        let state = SearchPanel.searchContent(
            connected: true, queryEmpty: false, isLoading: true,
            searchError: true, hasResults: false
        )
        #expect(state == .results)
    }

    @Test("an empty query shows the prompt even with a stale error")
    func emptyQueryShowsPrompt() {
        let state = SearchPanel.searchContent(
            connected: true, queryEmpty: true, isLoading: false,
            searchError: true, hasResults: false
        )
        #expect(state == .prompt)
    }

    @Test("a held letter alone asks to keep typing, even with a stale error or a spinner")
    func heldLetterAloneKeepsTyping() throws {
        for c in try SearchHoldTests.cases() where c.result == "lone" {
            for (isLoading, searchError) in [(false, false), (true, false), (false, true)] {
                let state = SearchPanel.searchContent(
                    connected: true, queryEmpty: false, isLoading: isLoading,
                    searchError: searchError, hasResults: false,
                    heldLone: SearchHold.of(c.typed) == .lone
                )
                #expect(state == .keepTyping, "typed: \(c.typed.debugDescription)")
            }
        }
        let disconnected = SearchPanel.searchContent(
            connected: false, queryEmpty: false, isLoading: false,
            searchError: false, hasResults: false, heldLone: true
        )
        #expect(disconnected == .disconnected)
    }

    @Test("a disconnected daemon shows nothing")
    func disconnectedShowsNothing() {
        let state = SearchPanel.searchContent(
            connected: false, queryEmpty: false, isLoading: false,
            searchError: true, hasResults: true
        )
        #expect(state == .disconnected)
    }

    @Test("results present render the list")
    func resultsRenderList() {
        let state = SearchPanel.searchContent(
            connected: true, queryEmpty: false, isLoading: false,
            searchError: false, hasResults: true
        )
        #expect(state == .results)
    }

    @Test("an error takes precedence even when stale results are present")
    func errorBeatsStaleResults() {
        let state = SearchPanel.searchContent(
            connected: true, queryEmpty: false, isLoading: false,
            searchError: true, hasResults: true
        )
        #expect(state == .searchFailed)
    }
}
