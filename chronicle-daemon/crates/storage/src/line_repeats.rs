//! Rules for which lines of a picture repeat what was already given. No I/O.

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

impl Key {
    fn new(text: &str) -> Self {
        let chars: Vec<(usize, char)> = text.char_indices().collect();
        let mut key = String::with_capacity(text.len());
        let digit = |c: Option<&(usize, char)>| c.is_some_and(|(_, c)| c.is_numeric());
        for (i, &(_, c)) in chars.iter().enumerate() {
            let before = chars[..i].iter().rev().find(|(_, c)| !c.is_whitespace());
            let after = chars[i + 1..].iter().find(|(_, c)| !c.is_whitespace());
            let kept = if c.is_whitespace() {
                // One space stands for a run of them.
                let last = !chars.get(i + 1).is_some_and(|(_, c)| c.is_whitespace());
                last && digit(before) && digit(after)
            } else if is_dropped_mark(c) {
                digit(before) || digit(after)
            } else {
                true
            };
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
            // Nothing was kept: the line is blank, or holds only dropped marks. `\n`
            // sets it apart from every other key.
            key = format!("\n{}", text.trim());
        }
        Self { key }
    }
}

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
        ] {
            assert!(same_line(a, b), "{a:?} and {b:?}");
        }
    }
}
