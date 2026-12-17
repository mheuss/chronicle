import Testing

@testable import ChronicleUI

@Suite("SearchPopoverView result navigation", .watchdog)
struct SearchResultNavigationTests {
    private func hit(_ source: SearchHitSource, id: Int64, timestampMs: Int64 = 0) -> SearchHit {
        SearchHit(
            id: id, source: source, timestampMs: timestampMs, appName: nil, appBundleId: nil,
            windowTitle: nil, imagePath: nil, endTimestampMs: nil,
            audioSource: nil, snippet: "", rank: 0
        )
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
}
