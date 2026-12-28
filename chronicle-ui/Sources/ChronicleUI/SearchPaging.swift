/// A search result list and the request that extends it.
///
/// Replies to an older search can still arrive, because cancelling a search does
/// not stop a request that was sent. Each request has its own id. Only the
/// pending one can change the list.
struct SearchPaging {
    static let pageSize = 50

    struct Request: Equatable {
        enum Kind { case first, next, reload }

        let id: Int
        let kind: Kind
        let offset: Int
        /// What a first page was asked for.
        let search: AnyHashable?
    }

    enum Footer: Equatable { case none, loading, failed }

    private(set) var hits: [SearchHit] = []
    /// The first page of the current search failed.
    private(set) var searchFailed = false
    /// Goes up each time the first page of a new search lands. The same search
    /// run again, as when its window opens again, does not count.
    private(set) var searchesLoaded = 0
    /// Goes up each time a reload replaces the list.
    private(set) var reloads = 0
    /// Goes up each time a page is added or replaces the list.
    private(set) var pagesLoaded = 0

    private var pending: Request?
    private var failed: Request.Kind?
    /// What the failed first page was asked for.
    private var failedSearch: AnyHashable?
    /// The search that `hits` belongs to.
    private var listed: AnyHashable?
    private var lastID = 0
    /// Hits received for this list, duplicates included.
    private var received = 0
    private var reachedEnd = false

    var isSearching: Bool { pending?.kind == .first }

    var footer: Footer {
        if failed != nil { return .failed }
        switch pending?.kind {
        case .next, .reload: return .loading
        case .first, nil: return .none
        }
    }

    /// Start a new search. The old hits stay until its first page arrives.
    mutating func newSearch(for search: AnyHashable? = nil) -> Request {
        searchFailed = false
        failedSearch = nil
        failed = nil
        // The old list belongs to another search, so it can't get more pages.
        reachedEnd = true
        return request(.first, for: search)
    }

    mutating func clear() {
        hits = []
        listed = nil
        searchFailed = false
        failedSearch = nil
        pending = nil
        failed = nil
    }

    /// The next page, or nil when one can't be asked for now.
    mutating func nextPage() -> Request? {
        guard pending == nil, failed == nil, !reachedEnd, !hits.isEmpty else { return nil }
        return request(.next)
    }

    /// The request that failed, asked again.
    mutating func retry() -> Request? {
        if searchFailed { return newSearch(for: failedSearch) }
        guard let kind = failed else { return nil }
        failed = nil
        return request(kind)
    }

    func isPending(_ request: Request) -> Bool { pending == request }

    /// Forget a request that will get no reply.
    mutating func cancel(_ request: Request) {
        if pending == request { pending = nil }
    }

    /// Take a reply. Returns the request to send next, if one is needed at once.
    mutating func receive(_ page: [SearchHit], for request: Request) -> Request? {
        guard pending == request else { return nil }
        pending = nil

        let kept = request.kind == .next ? hits : []
        var seen = Set(kept.map(\.rowKey))
        let fresh = page.filter { seen.insert($0.rowKey).inserted }
        if request.kind == .next, !Self.keepsShape(kept + fresh) {
            return self.request(.reload)
        }

        hits = kept + fresh
        received = request.offset + page.count
        reachedEnd = page.count < Self.pageSize
        pagesLoaded += 1
        if request.kind == .first {
            if request.search == nil || request.search != listed { searchesLoaded += 1 }
            listed = request.search
        }
        if request.kind == .reload { reloads += 1 }
        // No new last row will appear, so ask for the next page now.
        return fresh.isEmpty ? nextPage() : nil
    }

    mutating func fail(_ request: Request) {
        guard pending == request else { return }
        pending = nil
        if request.kind == .first {
            hits = []
            listed = nil
            searchFailed = true
            failedSearch = request.search
        } else {
            failed = request.kind
        }
    }

    /// Either no hit has a section, or every hit has one and all "words
    /// together" hits come first.
    static func keepsShape(_ hits: [SearchHit]) -> Bool {
        let sections = hits.map(\.wordsTogether)
        if sections.allSatisfy({ $0 == nil }) { return true }
        let apart = sections.drop { $0 == true }
        return apart.allSatisfy { $0 == false }
    }

    private mutating func request(_ kind: Request.Kind, for search: AnyHashable? = nil) -> Request {
        lastID += 1
        let request = Request(
            id: lastID, kind: kind, offset: kind == .next ? received : 0, search: search)
        pending = request
        return request
    }
}
