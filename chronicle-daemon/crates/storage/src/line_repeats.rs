//! Rules for when two lines of screen text are equal. No I/O.

/// A line as it is compared.
struct Key {
    key: String,
}

fn is_dropped_mark(c: char) -> bool {
    matches!(
        c,
        '.' | ',' | ';' | ':' | '\'' | '"' | '`' | '•' | '·' | '|' | '_' | '-' | '–' | '—'
    )
}

fn is_currency_sign(c: char) -> bool {
    matches!(c, '$' | '¢'..='¥' | '\u{20a0}'..='\u{20cf}')
}

impl Key {
    fn new(text: &str) -> Self {
        let chars: Vec<(usize, char)> = text.char_indices().collect();
        let mut key = String::with_capacity(text.len());
        let digit = |c: Option<char>| c.is_some_and(char::is_numeric);
        // The last character so far that is no space, and the last one that is
        // no currency sign either.
        let (mut before, mut before_mark) = (None, None);
        for (i, &(_, c)) in chars.iter().enumerate() {
            let mut rest = chars[i + 1..].iter().map(|c| c.1);
            let kept = if c.is_whitespace() {
                // The last space of a run stands for the run.
                digit(before) && digit(rest.next())
            } else if is_dropped_mark(c) {
                let after = rest.find(|&c| !c.is_whitespace() && !is_currency_sign(c));
                digit(before_mark) || digit(after)
            } else {
                true
            };
            if !c.is_whitespace() {
                before = Some(c);
                if !is_currency_sign(c) {
                    before_mark = Some(c);
                }
            }
            if !kept {
                continue;
            }
            let folded = match c {
                'I' | '1' => 'l',
                '0' => 'o',
                c if c.is_whitespace() => ' ',
                c => c,
            };
            for low in folded.to_lowercase() {
                key.push(low);
            }
        }
        if key.is_empty() {
            // The line is blank, or holds only dropped marks.
            key = text.trim().to_owned();
        }
        Self { key }
    }
}

/// Whether two lines are equal once common misreads by text recognition are set
/// aside.
pub fn same_line(a: &str, b: &str) -> bool {
    Key::new(a).key == Key::new(b).key
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_that_mean_something_else_are_different() {
        for (a, b) in [
            ("$1.50", "$150"),
            ("-5", "5"),
            ("- 5", "5"),
            ("1.1", "11"),
            ("1 50", "150"),
            ("5.", "5"),
            ("-$500", "$500"),
            ("- $ 500", "$500"),
            ("-₹500", "₹500"),
            ("-¢5", "¢5"),
            ("-¥5", "¥5"),
            ("500 €-", "500 €"),
            ("a < b", "a > b"),
            ("fail", "fall"),
            ("１.５", "１５"),
            ("١.٥", "١٥"),
            ("not approved", "now approved"),
            ("✓", "✗"),
            ("...", "---"),
            ("...", ""),
        ] {
            assert!(!same_line(a, b), "{a:?} and {b:?}");
        }
    }

    #[test]
    fn misread_lines_are_the_same() {
        for (a, b) in [
            ("Dep1oy failed.", "deploy failed"),
            ("ALL", "all"),
            ("Item", "ltem"),
            ("R0OM", "room"),
            ("• next step", "next  step"),
            ("a - b", "a — b"),
            ("5  5", "5 5"),
            ("5 € 5", "5 €5"),
            ("1\u{a0}5", "1 5"),
            ("Item 5", "Item5"),
            ("5 items", "5items"),
            ("a,;:'\"`·|_–b", "ab"),
            ("  ...  ", "..."),
        ] {
            assert!(same_line(a, b), "{a:?} and {b:?}");
        }
    }
}
