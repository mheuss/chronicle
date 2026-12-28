import Testing

@testable import ChronicleUI

@Suite("SearchPaging", .watchdog)
struct SearchPagingTests {
    private func hits(
        _ ids: Range<Int64>, source: SearchHitSource = .screen, together: Bool? = nil
    ) -> [SearchHit] {
        ids.map {
            SearchHit(
                id: $0, source: source, timestampMs: 0, appName: nil, appBundleId: nil,
                windowTitle: nil, displayId: nil, endTimestampMs: nil,
                audioSource: nil, snippet: "", rank: 0, wordsTogether: together
            )
        }
    }

    private func ids(_ paging: SearchPaging) -> [Int64] { paging.hits.map(\.id) }

    /// A list whose first page has arrived.
    private func loaded(_ page: [SearchHit]) -> SearchPaging {
        var paging = SearchPaging()
        let first = paging.newSearch()
        let followUp = paging.receive(page, for: first)
        #expect(followUp == nil)
        return paging
    }

    // `#require` can't wrap a mutating call, so these helpers call first and then unwrap.
    private func takeNext(_ paging: inout SearchPaging) throws -> SearchPaging.Request {
        let request = paging.nextPage()
        return try #require(request)
    }

    private func takeRetry(_ paging: inout SearchPaging) throws -> SearchPaging.Request {
        let request = paging.retry()
        return try #require(request)
    }

    private func takeFollowUp(
        _ paging: inout SearchPaging, _ page: [SearchHit], for request: SearchPaging.Request
    ) throws -> SearchPaging.Request {
        let request = paging.receive(page, for: request)
        return try #require(request)
    }

    @Test("a full page is followed by the next one, at the offset received so far")
    func nextPageAppends() throws {
        var paging = loaded(hits(0..<50))
        let next = try takeNext(&paging)
        #expect(next.offset == 50)
        #expect(paging.footer == .loading)
        let followUp = paging.receive(hits(50..<60), for: next)
        #expect(followUp == nil)
        #expect(ids(paging) == Array(0..<60))
        #expect(paging.footer == .none)
    }

    @Test("a short page is the last one")
    func shortPageEndsTheList() {
        var paging = loaded(hits(0..<49))
        let next = paging.nextPage()
        #expect(next == nil)
    }

    @Test("no page is asked for before the first one arrives")
    func noPageOnAnEmptyList() {
        var paging = SearchPaging()
        let next = paging.nextPage()
        #expect(next == nil)
    }

    @Test("every page that lands is counted, a reload included")
    func pagesAreCounted() throws {
        var paging = loaded(hits(0..<50))
        #expect(paging.pagesLoaded == 1)
        let next = try takeNext(&paging)
        _ = paging.receive(hits(50..<100), for: next)
        #expect(paging.pagesLoaded == 2)
        let third = try takeNext(&paging)
        let reload = try takeFollowUp(&paging, hits(100..<150, together: true), for: third)
        #expect(paging.pagesLoaded == 2, "a page that was thrown away does not count")
        _ = paging.receive(hits(0..<50), for: reload)
        #expect(paging.pagesLoaded == 3)
    }

    @Test("only the first page of a new search counts as a search")
    func searchesAreCounted() throws {
        var paging = loaded(hits(0..<50))
        #expect(paging.searchesLoaded == 1)
        let next = try takeNext(&paging)
        _ = paging.receive(hits(50..<100), for: next)
        let third = try takeNext(&paging)
        let reload = try takeFollowUp(&paging, hits(100..<150, together: true), for: third)
        _ = paging.receive(hits(0..<50), for: reload)
        #expect(paging.searchesLoaded == 1, "a next page and a reload are not new searches")
        let old = paging.newSearch()
        let new = paging.newSearch()
        _ = paging.receive(hits(0..<50), for: old)
        #expect(paging.searchesLoaded == 1, "a late reply is not a new search")
        _ = paging.receive(hits(0..<50), for: new)
        #expect(paging.searchesLoaded == 2, "the same hits still count")
    }

    @Test("the same search run again does not count as a new one")
    func aRepeatedSearchIsNotCounted() {
        var paging = SearchPaging()
        _ = paging.receive(hits(0..<50), for: paging.newSearch(for: "a"))
        #expect(paging.searchesLoaded == 1)
        _ = paging.receive(hits(10..<60), for: paging.newSearch(for: "a"))
        #expect(paging.searchesLoaded == 1, "reopening the popover runs the same search")
        #expect(ids(paging) == Array(10..<60))
        _ = paging.receive(hits(10..<60), for: paging.newSearch(for: "b"))
        #expect(paging.searchesLoaded == 2)
        paging.cancel(paging.newSearch(for: "c"))
        _ = paging.receive(hits(10..<60), for: paging.newSearch(for: "b"))
        #expect(paging.searchesLoaded == 2, "a search that never landed changes nothing")
        paging.clear()
        _ = paging.receive(hits(10..<60), for: paging.newSearch(for: "b"))
        #expect(paging.searchesLoaded == 3, "the list was empty")
        paging.fail(paging.newSearch(for: "b"))
        _ = paging.receive(hits(10..<60), for: paging.newSearch(for: "b"))
        #expect(paging.searchesLoaded == 4, "a failed search empties the list")
    }

    @Test("a new search clears a failed page")
    func newSearchClearsAFailedPage() throws {
        var paging = loaded(hits(0..<50))
        paging.fail(try takeNext(&paging))
        _ = paging.receive(hits(100..<150), for: paging.newSearch())
        #expect(paging.footer == .none)
        let next = try takeNext(&paging)
        #expect(next.offset == 50)
    }

    @Test("only one page request runs at a time")
    func oneRequestAtATime() throws {
        var paging = loaded(hits(0..<50))
        _ = try takeNext(&paging)
        let second = paging.nextPage()
        #expect(second == nil)
    }

    @Test("no page is asked for while a new search is loading")
    func noPageDuringANewSearch() {
        var paging = loaded(hits(0..<50))
        _ = paging.newSearch()
        #expect(paging.isSearching)
        #expect(ids(paging).count == 50, "the old hits stay until the new ones arrive")
        let next = paging.nextPage()
        #expect(next == nil)
    }

    @Test("a duplicate is dropped but still counts toward the offset")
    func duplicatesAreDropped() throws {
        var paging = loaded(hits(0..<50))
        let next = try takeNext(&paging)
        _ = paging.receive(hits(48..<98), for: next)
        #expect(ids(paging) == Array(0..<98))
        let third = try takeNext(&paging)
        #expect(third.offset == 100)
    }

    @Test("an audio hit is not a duplicate of a screen hit with the same id")
    func sameIdFromAnotherSourceIsKept() throws {
        var paging = loaded(hits(0..<50))
        let next = try takeNext(&paging)
        _ = paging.receive(hits(0..<10, source: .audio), for: next)
        #expect(ids(paging) == Array(0..<50) + Array(0..<10))
    }

    @Test("a full page of duplicates asks for the next page at once")
    func allDuplicatesFollowUp() throws {
        var paging = loaded(hits(0..<50))
        let next = try takeNext(&paging)
        let followUp = try takeFollowUp(&paging, hits(0..<50), for: next)
        #expect(followUp.kind == .next)
        #expect(followUp.offset == 100)
        #expect(ids(paging) == Array(0..<50))
    }

    @Test("a short page of duplicates ends the list")
    func shortDuplicatePageEndsTheList() throws {
        var paging = loaded(hits(0..<50))
        let next = try takeNext(&paging)
        let followUp = paging.receive(hits(0..<10), for: next)
        #expect(followUp == nil)
        #expect(paging.footer == .none)
    }

    @Test(
        "a page that changes the list's shape reloads from the top",
        arguments: [
            (nil, true), (nil, false), (true, nil), (false, nil), (false, true),
        ] as [(Bool?, Bool?)]
    )
    func shapeChangeReloads(listed: Bool?, page: Bool?) throws {
        var paging = loaded(hits(0..<50, together: listed))
        let next = try takeNext(&paging)
        let reload = try takeFollowUp(&paging, hits(50..<100, together: page), for: next)
        #expect(reload.kind == .reload)
        #expect(reload.offset == 0)
        #expect(ids(paging) == Array(0..<50), "the old rows stay until the reload lands")

        let followUp = paging.receive(hits(200..<250), for: reload)
        #expect(followUp == nil)
        #expect(ids(paging) == Array(200..<250))
        #expect(paging.reloads == 1)
        let third = try takeNext(&paging)
        #expect(third.offset == 50)
    }

    @Test("a short reload ends the list", arguments: [Int64(0), 3])
    func shortReloadEndsTheList(count: Int64) throws {
        var paging = loaded(hits(0..<50))
        let next = try takeNext(&paging)
        let reload = try takeFollowUp(&paging, hits(50..<100, together: true), for: next)
        let followUp = paging.receive(hits(200..<200 + count), for: reload)
        #expect(followUp == nil)
        #expect(ids(paging) == Array(200..<200 + count))
        let third = paging.nextPage()
        #expect(third == nil)
    }

    @Test("a page that moves on to words apart keeps the list")
    func togetherThenApartIsFine() throws {
        var paging = loaded(hits(0..<50, together: true))
        let next = try takeNext(&paging)
        let mixed = hits(50..<60, together: true) + hits(60..<100, together: false)
        let followUp = paging.receive(mixed, for: next)
        #expect(followUp == nil)
        #expect(ids(paging) == Array(0..<100))
        #expect(paging.reloads == 0)
    }

    @Test("a page mixing hits with and without a section reloads")
    func mixedSectionsReload() throws {
        var paging = loaded(hits(0..<50, together: true))
        let next = try takeNext(&paging)
        let mixed = hits(50..<60, together: false) + hits(60..<100)
        let reload = try takeFollowUp(&paging, mixed, for: next)
        #expect(reload.kind == .reload)
    }

    @Test("a late reply from an older search changes nothing")
    func lateReplyIsDropped() throws {
        var paging = loaded(hits(0..<50))
        let old = try takeNext(&paging)
        let new = paging.newSearch()
        let followUp = paging.receive(hits(50..<100), for: old)
        #expect(followUp == nil)
        #expect(ids(paging) == Array(0..<50))
        #expect(paging.isPending(new))
        _ = paging.receive(hits(300..<310), for: new)
        #expect(ids(paging) == Array(300..<310))
    }

    @Test("a late failure from an older search changes nothing")
    func lateFailureIsDropped() throws {
        var paging = loaded(hits(0..<50))
        let old = try takeNext(&paging)
        let new = paging.newSearch()
        paging.fail(old)
        #expect(paging.footer == .none)
        #expect(!paging.searchFailed)
        #expect(paging.isPending(new))
    }

    @Test("a late retry or reload from an older search changes nothing")
    func lateRetryAndReloadAreDropped() throws {
        var paging = loaded(hits(0..<50))
        paging.fail(try takeNext(&paging))
        let retry = try takeRetry(&paging)
        _ = paging.newSearch()
        _ = paging.receive(hits(50..<100), for: retry)
        #expect(ids(paging) == Array(0..<50))

        paging = loaded(hits(0..<50))
        let next = try takeNext(&paging)
        let reload = try takeFollowUp(&paging, hits(50..<100, together: true), for: next)
        _ = paging.newSearch()
        _ = paging.receive(hits(200..<250), for: reload)
        #expect(ids(paging) == Array(0..<50))
        #expect(paging.reloads == 0)
    }

    @Test("a failed page keeps the rows, and a retry asks for the same page")
    func failedPageRetries() throws {
        var paging = loaded(hits(0..<50))
        paging.fail(try takeNext(&paging))
        #expect(ids(paging).count == 50)
        #expect(paging.footer == .failed)
        let next = paging.nextPage()
        #expect(next == nil, "scrolling must not retry by itself")
        let retry = try takeRetry(&paging)
        #expect(retry.kind == .next)
        #expect(retry.offset == 50)
        #expect(paging.footer == .loading)
    }

    @Test("a failed reload keeps the rows, and a retry reloads")
    func failedReloadRetries() throws {
        var paging = loaded(hits(0..<50))
        let next = try takeNext(&paging)
        let reload = try takeFollowUp(&paging, hits(50..<100, together: true), for: next)
        paging.fail(reload)
        #expect(ids(paging).count == 50)
        #expect(paging.footer == .failed)
        let retry = try takeRetry(&paging)
        #expect(retry.kind == .reload)
        #expect(retry.offset == 0)
    }

    @Test("a failed first page empties the list, and a new search clears the failure")
    func failedFirstPage() {
        var paging = loaded(hits(0..<50))
        paging.fail(paging.newSearch())
        #expect(paging.searchFailed)
        #expect(paging.hits.isEmpty)
        #expect(paging.footer == .none)
        _ = paging.newSearch()
        #expect(!paging.searchFailed)
    }

    @Test("a retry runs a failed search again, without changing the words")
    func failedFirstPageRetries() throws {
        var paging = loaded(hits(0..<50))
        paging.fail(paging.newSearch(for: "deploy"))
        let retry = try takeRetry(&paging)
        #expect(retry.kind == .first)
        #expect(retry.offset == 0)
        let search = try #require(retry.search as? String)
        #expect(search == "deploy")
        #expect(!paging.searchFailed)
        #expect(paging.isSearching)
        _ = paging.receive(hits(0..<10), for: retry)
        #expect(ids(paging) == Array(0..<10))
        let again = paging.retry()
        #expect(again == nil, "nothing failed")
    }

    @Test("a cleared or replaced failed search has nothing to retry")
    func noRetryAfterTheFailureIsGone() {
        var paging = SearchPaging()
        paging.fail(paging.newSearch(for: "a"))
        paging.clear()
        let afterClear = paging.retry()
        #expect(afterClear == nil)
        paging.fail(paging.newSearch(for: "a"))
        paging.cancel(paging.newSearch(for: "b"))
        let afterNew = paging.retry()
        #expect(afterNew == nil)
    }

    @Test("clearing drops the hits and the pending request")
    func clearDropsEverything() {
        var paging = loaded(hits(0..<50))
        let old = paging.newSearch()
        paging.clear()
        #expect(paging.hits.isEmpty)
        #expect(!paging.isSearching)
        _ = paging.receive(hits(0..<50), for: old)
        #expect(paging.hits.isEmpty)
        let new = paging.newSearch()
        #expect(new != old)
    }

    @Test("clearing also clears a failure")
    func clearDropsAFailure() throws {
        var paging = loaded(hits(0..<50))
        paging.fail(try takeNext(&paging))
        paging.clear()
        #expect(paging.footer == .none)
        paging.fail(paging.newSearch())
        paging.clear()
        #expect(!paging.searchFailed)
    }

    @Test("a cancelled request stops the search spinner, unless a newer one is running")
    func cancelledRequest() {
        var paging = SearchPaging()
        let old = paging.newSearch()
        let new = paging.newSearch()
        paging.cancel(old)
        #expect(paging.isSearching)
        paging.cancel(new)
        #expect(!paging.isSearching)
    }

    @Test("a cancelled new search does not let the old list grow")
    func cancelledSearchLeavesTheOldListAlone() {
        var paging = loaded(hits(0..<50))
        paging.cancel(paging.newSearch())
        #expect(ids(paging) == Array(0..<50))
        let next = paging.nextPage()
        #expect(next == nil)
    }
}
