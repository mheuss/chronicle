import Foundation
import Testing

@testable import ChronicleUI

@Suite("SearchHold", .watchdog)
struct SearchHoldTests {
    struct Case {
        let result: String
        let typed: String
        let held: String
    }

    /// Decodes the table's `\u{...}` escapes, as the Rust test does.
    static func unescape(_ text: String) -> String {
        var out = String.UnicodeScalarView()
        var rest = Substring(text)
        while let open = rest.range(of: "\\u{") {
            out.append(contentsOf: rest[..<open.lowerBound].unicodeScalars)
            let tail = rest[open.upperBound...]
            guard let close = tail.firstIndex(of: "}"),
                let code = UInt32(tail[..<close], radix: 16),
                let scalar = Unicode.Scalar(code)
            else { return "bad escape in \(text)" }
            out.append(scalar)
            rest = tail[tail.index(after: close)...]
        }
        out.append(contentsOf: rest.unicodeScalars)
        return String(out)
    }

    /// The table in the storage crate that the daemon's tests read too.
    static func cases() throws -> [Case] {
        let root = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent().deletingLastPathComponent()
            .deletingLastPathComponent().deletingLastPathComponent()
        let file = root.appendingPathComponent("chronicle-daemon/crates/storage/tests/held_terms.tsv")
        let text = try String(contentsOf: file, encoding: .utf8)
        return try text.split(separator: "\n").filter { !$0.hasPrefix("#") }.map { line in
            let fields = line.split(separator: "\t", omittingEmptySubsequences: false).map(String.init)
            try #require(fields.count == 3, "\(line)")
            return Case(result: fields[0], typed: unescape(fields[1]), held: unescape(fields[2]))
        }
    }

    @Test("the shared cases hold the same term as the daemon")
    func sharedCases() throws {
        let cases = try Self.cases()
        #expect(cases.count == 27)
        #expect(cases.contains { $0.typed.unicodeScalars.count == 2 && $0.typed.unicodeScalars.first == "e" },
                "the decomposed é must stay two scalars")
        #expect(cases.contains { $0.typed.unicodeScalars.last == " " }, "the trailing space must stay")
        for c in cases {
            #expect(["none", "lone", "after"].contains(c.result), "\(c.result)")
            let expected: SearchHold = switch c.result {
            case "lone": .lone
            case "after": .after(c.held)
            default: .notHeld
            }
            #expect(SearchHold.of(c.typed) == expected, "typed: \(c.typed.debugDescription)")
        }
    }

    @Test("a held query alone sends no request, and every other non-empty query does")
    func requestsFollowTheHold() throws {
        for c in try Self.cases() {
            let key = SearchPanel.SearchKey(typed: c.typed, filter: .all)
            if c.result == "lone" || key.query.isEmpty {
                #expect(!SearchPanel.sendsRequest(for: key), "typed: \(c.typed.debugDescription)")
            } else {
                #expect(SearchPanel.sendsRequest(for: key), "typed: \(c.typed.debugDescription)")
            }
        }
    }

    @Test("a held letter alone clears a pending search, and the late reply changes nothing")
    func heldLetterClearsAPendingSearch() throws {
        var paging = SearchPaging()
        let started = SearchPanel.startSearch(for: SearchPanel.SearchKey(typed: "code", filter: .all), paging: &paging)
        let old = try #require(started)
        let held = SearchPanel.startSearch(for: SearchPanel.SearchKey(typed: "c", filter: .all), paging: &paging)
        #expect(held == nil)
        #expect(!paging.isSearching)
        let hit = SearchHit(
            id: 1, source: .screen, timestampMs: 0, appName: nil, appBundleId: nil,
            windowTitle: nil, displayId: nil, endTimestampMs: nil,
            audioSource: nil, snippet: "", rank: 0, wordsTogether: nil
        )
        _ = paging.receive([hit], for: old)
        #expect(paging.hits.isEmpty)
    }
}
