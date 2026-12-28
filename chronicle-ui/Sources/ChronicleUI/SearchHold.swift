import Observation

/// Whether search waits for a second letter or digit. This copies two things
/// from the daemon's `search.rs`: the rule in `held()` and the term split in
/// `sanitize_fts5_query`. The UI and daemon tests both read
/// `chronicle-daemon/crates/storage/tests/held_terms.tsv`.
enum SearchHold: Equatable {
    case notHeld
    /// The held letter or digit is the only thing to search for.
    case lone
    /// The held letter or digit follows other words.
    case after(String)

    struct Term {
        let text: String
        let prefix: Bool
    }

    static func of(_ query: String) -> SearchHold {
        let terms = terms(in: query)
        guard let last = terms.last, last.prefix, let held = heldScalar(last.text) else {
            return .notHeld
        }
        return terms.dropLast().contains { counts($0.text) } ? .after(String(Character(held))) : .lone
    }

    /// Split as `sanitize_fts5_query` does. It works on scalars, as Rust does.
    static func terms(in query: String) -> [Term] {
        let scalars: [Unicode.Scalar] = query.unicodeScalars.map { s -> Unicode.Scalar in
            switch s {
            case "\u{201C}", "\u{201D}": "\""
            case "\0": " "
            default: s
            }
        }
        var terms: [Term] = []
        var start = 0
        while let quote = scalars[start...].firstIndex(of: "\"") {
            words(scalars[start..<quote], into: &terms)
            if let close = scalars[(quote + 1)...].firstIndex(of: "\"") {
                phrase(scalars[(quote + 1)..<close], prefix: false, into: &terms)
                start = close + 1
            } else {
                let tail = scalars[(quote + 1)...]
                if quote > 0, !scalars[quote - 1].properties.isWhitespace {
                    words(tail, into: &terms)
                } else {
                    phrase(tail, prefix: true, into: &terms)
                }
                start = scalars.count
            }
        }
        words(scalars[start...], into: &terms)
        return terms
    }

    private static func words(_ text: ArraySlice<Unicode.Scalar>, into terms: inout [Term]) {
        for word in text.split(whereSeparator: { $0.properties.isWhitespace }) {
            terms.append(Term(text: String(String.UnicodeScalarView(word)), prefix: true))
        }
    }

    private static func phrase(_ text: ArraySlice<Unicode.Scalar>, prefix: Bool, into terms: inout [Term]) {
        let phrase = String(String.UnicodeScalarView(text))
        if counts(phrase) { terms.append(Term(text: phrase, prefix: prefix)) }
    }

    /// Rust's `is_numeric`: the general categories Nd, Nl and No.
    private static func isNumber(_ s: Unicode.Scalar) -> Bool {
        switch s.properties.generalCategory {
        case .decimalNumber, .letterNumber, .otherNumber: true
        default: false
        }
    }

    /// Rust's `is_alphanumeric`. Swift calls some private-use scalars
    /// alphabetic, and Rust calls none of them so.
    private static func isLetterOrDigit(_ s: Unicode.Scalar) -> Bool {
        let p = s.properties
        return (p.isAlphabetic && p.generalCategory != .privateUse) || isNumber(s)
    }

    /// `Term::counts` in Rust.
    static func counts(_ text: String) -> Bool {
        text.unicodeScalars.contains(where: isLetterOrDigit)
    }

    /// The term's one letter or digit, when it is a cased letter or a digit.
    private static func heldScalar(_ text: String) -> Unicode.Scalar? {
        let found = text.unicodeScalars.filter(isLetterOrDigit)
        guard found.count == 1, let one = found.first else { return nil }
        let p = one.properties
        return p.isUppercase || p.isLowercase || isNumber(one) ? one : nil
    }
}

/// The letter the hint line names. It shows after a pause in typing, and goes
/// at once when the text changes.
@MainActor
@Observable
final class HeldHint {
    /// How long typing must pause before the hint shows.
    static let delay: Duration = .milliseconds(500)

    private(set) var letter: String?
    @ObservationIgnored private let sleep: @MainActor (Duration) async -> Void

    init(sleep: @escaping @MainActor (Duration) async -> Void = { try? await Task.sleep(for: $0) }) {
        self.sleep = sleep
    }

    /// Run from `.task(id:)`, which cancels the wait when the text changes.
    func wait(for query: String) async {
        letter = nil
        guard case .after(let held) = SearchHold.of(query) else { return }
        await sleep(Self.delay)
        guard !Task.isCancelled else { return }
        letter = held
    }
}
