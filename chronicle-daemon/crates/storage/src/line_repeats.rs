//! Rules for which lines of a picture repeat what was already given. No I/O.
//!
//! Pictures are taken outward from a moment, so none lies between two pictures
//! of its display that were taken before it.

use std::collections::{HashMap, VecDeque};
use std::rc::Rc;

/// A line that was gone for longer than this is given again, unless the
/// neighboring picture of its display has it.
const GONE_MS: i64 = 60_000;
/// Stands between two parts of one picture that are not next to each other.
const JUMP: &str = "…";

/// Which end of the taken pictures a picture goes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Before,
    After,
}

#[derive(Debug, Clone, Copy)]
pub struct PictureText<'a> {
    pub display: &'a str,
    pub app: &'a str,
    pub title: &'a str,
    /// Clock milliseconds.
    pub at: i64,
    pub text: &'a str,
}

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

/// The lines of one picture. Two equal lines have the same id.
#[derive(Default)]
struct Lines {
    text: Vec<String>,
    ids: Vec<u32>,
}

impl Lines {
    fn has(&self, id: u32) -> bool {
        self.ids.contains(&id)
    }

    fn has_pair(&self, pair: (u32, u32)) -> bool {
        self.ids.windows(2).any(|w| (w[0], w[1]) == pair)
    }
}

/// The first and last place in a group that has a line, in time order.
#[derive(Clone, Copy)]
struct Seen {
    first: i64,
    last: i64,
}

/// The pictures of one display, app and title. Places count up for later
/// pictures and down for earlier ones.
#[derive(Default)]
struct Group {
    times: VecDeque<i64>,
    first_place: i64,
    lines: HashMap<u32, Seen>,
    pairs: HashMap<(u32, u32), Seen>,
}

impl Group {
    fn time(&self, place: i64) -> i64 {
        self.times[(place - self.first_place) as usize]
    }

    fn last_place(&self) -> i64 {
        self.first_place + self.times.len() as i64 - 1
    }

    /// Whether what was seen at `seen` was gone for at most `GONE_MS` between
    /// there and a picture at `at` on `side`.
    fn still_there(&self, seen: Option<&Seen>, at: i64, side: Side) -> bool {
        let Some(seen) = seen else { return false };
        // The pictures past the nearest one with the line don't have it. The line
        // went at the earliest of those. It came back at the later of the two
        // pictures that have it.
        let gone = match side {
            Side::After if seen.last < self.last_place() => at - self.time(seen.last + 1),
            Side::Before if seen.first > self.first_place => {
                self.time(seen.first) - self.time(self.first_place)
            }
            _ => 0,
        };
        gone <= GONE_MS
    }

    fn add(&mut self, at: i64, side: Side, lines: &Rc<Lines>) {
        let place = match side {
            Side::After => {
                self.times.push_back(at);
                self.last_place()
            }
            Side::Before => {
                self.times.push_front(at);
                self.first_place -= 1;
                self.first_place
            }
        };
        let note = |seen: &mut Seen| match side {
            Side::After => seen.last = place,
            Side::Before => seen.first = place,
        };
        let new = Seen {
            first: place,
            last: place,
        };
        for &id in &lines.ids {
            self.lines.entry(id).and_modify(note).or_insert(new);
        }
        for w in lines.ids.windows(2) {
            let pair = (w[0], w[1]);
            self.pairs.entry(pair).and_modify(note).or_insert(new);
        }
    }
}

#[derive(Default)]
struct Display {
    groups: HashMap<(String, String), Group>,
    earliest: Option<Rc<Lines>>,
    latest: Option<Rc<Lines>>,
}

#[derive(Default)]
struct Taken {
    lines: Rc<Lines>,
    new: Vec<bool>,
}

/// Finds the new lines of each picture, given the ones taken before it.
#[derive(Default)]
pub struct LineRepeats {
    /// By key.
    ids: HashMap<String, u32>,
    /// By the text itself, so that a line seen before needs no key.
    exact: HashMap<String, u32>,
    displays: HashMap<String, Display>,
    taken: Vec<Taken>,
}

impl LineRepeats {
    pub fn new() -> Self {
        Self::default()
    }

    fn id(&mut self, line: &str) -> u32 {
        if let Some(&id) = self.exact.get(line) {
            return id;
        }
        let next = self.ids.len() as u32;
        let id = *self.ids.entry(Key::new(line).key).or_insert(next);
        self.exact.insert(line.to_owned(), id);
        id
    }

    /// Take the next picture on `side`. With `Before`, it must not be later than
    /// the earliest one taken of its display. With `After`, it must not be
    /// earlier than the latest one. Returns its number, counted from 0.
    pub fn take(&mut self, picture: PictureText<'_>, side: Side) -> usize {
        let text: Vec<String> = picture
            .text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_owned)
            .collect();
        let ids = text.iter().map(|l| self.id(l)).collect();
        let lines = Rc::new(Lines { text, ids });

        let display = self.displays.entry(picture.display.to_owned()).or_default();
        let name = (picture.app.to_owned(), picture.title.to_owned());
        let group = display.groups.entry(name).or_default();
        let beside = match side {
            Side::After => display.latest.clone(),
            Side::Before => display.earliest.clone(),
        };

        let number = self.taken.len();
        let mut new = vec![false; lines.ids.len()];
        // Whether the line above is new. The line below it then only looks moved.
        let mut changed_above = true;
        for (i, &id) in lines.ids.iter().enumerate() {
            let there = |seen| group.still_there(seen, picture.at, side);
            let repeated =
                beside.as_ref().is_some_and(|b| b.has(id)) || there(group.lines.get(&id));
            let moved = !changed_above && {
                let pair = (lines.ids[i - 1], id);
                !beside.as_ref().is_some_and(|b| b.has_pair(pair)) && !there(group.pairs.get(&pair))
            };
            changed_above = !repeated || moved;
            new[i] = changed_above;
        }

        group.add(picture.at, side, &lines);
        if side == Side::After || display.latest.is_none() {
            display.latest = Some(Rc::clone(&lines));
        }
        if side == Side::Before || display.earliest.is_none() {
            display.earliest = Some(Rc::clone(&lines));
        }
        self.taken.push(if new.contains(&true) {
            Taken { lines, new }
        } else {
            // Nothing to give, so the text isn't kept for this picture.
            Taken::default()
        });
        number
    }

    /// The new lines of a picture, each run with the line above it, and `JUMP`
    /// where lines are left out. `None` when it has no new line.
    pub fn text(&self, picture: usize) -> Option<String> {
        given_text(&self.taken[picture])
    }
}

/// The new lines, each run with the line above it, and `JUMP` where lines are
/// left out between two runs.
fn given_text(taken: &Taken) -> Option<String> {
    let text = &taken.lines.text;
    let mut out: Vec<&str> = Vec::new();
    // The line after the last one in `out`.
    let mut next = 0;
    for (i, _) in taken.new.iter().enumerate().filter(|(_, new)| **new) {
        let from = i.saturating_sub(1).max(next);
        if from > next && !out.is_empty() {
            out.push(JUMP);
        }
        out.extend(text[from..=i].iter().map(String::as_str));
        next = i + 1;
    }
    (!out.is_empty()).then(|| out.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    const SECOND: i64 = 1_000;

    /// Pictures of one window: seconds and text.
    fn shots<'a>(list: &[(i64, &'a str)]) -> Vec<PictureText<'a>> {
        list.iter()
            .map(|&(s, text)| PictureText {
                display: "1",
                app: "App",
                title: "Window",
                at: s * SECOND,
                text,
            })
            .collect()
    }

    fn give(pictures: &[PictureText<'_>], side: Side) -> Vec<Option<String>> {
        let mut lines = LineRepeats::new();
        let mut order: Vec<usize> = (0..pictures.len()).collect();
        if side == Side::Before {
            order.reverse();
        }
        for &i in &order {
            lines.take(pictures[i], side);
        }
        let mut out = vec![None; pictures.len()];
        for (number, &i) in order.iter().enumerate() {
            out[i] = lines.text(number);
        }
        out
    }

    fn distinct(given: &[Option<String>]) -> BTreeSet<String> {
        given
            .iter()
            .flatten()
            .flat_map(|t| t.lines())
            .filter(|l| *l != JUMP)
            .map(|l| Key::new(l).key)
            .collect()
    }

    /// What each picture gives when read forward. Also checks that reading
    /// backward gives the same distinct lines.
    fn forward(pictures: &[PictureText<'_>]) -> Vec<Option<String>> {
        let given = give(pictures, Side::After);
        assert_eq!(distinct(&given), distinct(&give(pictures, Side::Before)));
        given
    }

    fn texts(given: &[Option<String>]) -> Vec<&str> {
        given.iter().map(|t| t.as_deref().unwrap_or("")).collect()
    }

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

    #[test]
    fn a_line_that_was_gone_for_over_a_minute_is_given_again() {
        let long = shots(&[
            (0, "Job\nrunning"),
            (10, "Job\nfailed"),
            (130, "Job\nrunning"),
        ]);
        assert_eq!(
            texts(&forward(&long)),
            ["Job\nrunning", "Job\nfailed", "Job\nrunning"]
        );
        let back = give(&long, Side::Before);
        assert_eq!(texts(&back), texts(&forward(&long)));

        let short = shots(&[
            (0, "Job\nrunning"),
            (10, "Job\nfailed"),
            (30, "Job\nrunning"),
        ]);
        assert_eq!(texts(&forward(&short)), ["Job\nrunning", "Job\nfailed", ""]);
        assert_eq!(
            texts(&give(&short, Side::Before)),
            ["", "Job\nfailed", "Job\nrunning"]
        );
    }

    #[test]
    fn a_minute_is_the_longest_a_line_can_be_gone() {
        for (back, given) in [(70, ""), (71, "Job\nrunning")] {
            let list = shots(&[
                (0, "Job\nrunning"),
                (10, "Job\nfailed"),
                (back, "Job\nrunning"),
            ]);
            assert_eq!(texts(&forward(&list))[2], given, "{back} s");
        }
    }

    #[test]
    fn a_window_that_was_left_gives_nothing_again() {
        let mut list = shots(&[(0, "a\nb"), (10, "mail"), (610, "a\nb")]);
        list[1].app = "Mail";
        assert_eq!(texts(&forward(&list)), ["a\nb", "mail", ""]);
    }

    #[test]
    fn a_line_that_went_before_the_window_was_left_counts_the_time_away() {
        let mut list = shots(&[(0, "a\nb"), (5, "a\nc"), (10, "mail"), (610, "a\nb")]);
        list[2].app = "Mail";
        assert_eq!(texts(&forward(&list)), ["a\nb", "a\nc", "mail", "a\nb"]);
    }

    #[test]
    fn a_changed_value_keeps_the_line_above_it() {
        let list = shots(&[(0, "Total\n5"), (2, "Total\n7")]);
        assert_eq!(texts(&forward(&list)), ["Total\n5", "Total\n7"]);
    }

    #[test]
    fn a_value_that_stood_elsewhere_is_given_when_it_moves() {
        let list = shots(&[(0, "Total\n5\nOpen\n6"), (2, "Total\n6\nOpen\n6")]);
        assert_eq!(texts(&forward(&list)), ["Total\n5\nOpen\n6", "Total\n6"]);
    }

    #[test]
    fn values_that_swap_places_are_given() {
        let list = shots(&[(0, "Alice\n100\nBob\n200"), (2, "Alice\n200\nBob\n100")]);
        let given = forward(&list);
        assert_eq!(texts(&given)[1], "Alice\n200\nBob\n100");
    }

    #[test]
    fn an_added_line_does_not_give_the_one_below_it() {
        let list = shots(&[(0, "a\nb"), (2, "a\nnew\nb")]);
        assert_eq!(texts(&forward(&list)), ["a\nb", "a\nnew"]);
    }

    #[test]
    fn a_line_below_a_moved_line_stays_repeated() {
        let list = shots(&[(0, "a\nb\nc"), (2, "a\nc\nb")]);
        assert_eq!(texts(&forward(&list)), ["a\nb\nc", "a\nc"]);
    }

    #[test]
    fn a_jump_stands_only_where_lines_are_left_out() {
        let list = shots(&[
            (0, "a\nb\nc\nd\ne"),
            (2, "a\nb2\nc\nd\ne2"),
            (4, "a\nb3\nc\nd3\ne2"),
        ]);
        assert_eq!(
            texts(&forward(&list)),
            ["a\nb\nc\nd\ne", "a\nb2\n…\nd\ne2", "a\nb3\nc\nd3"]
        );
    }

    #[test]
    fn a_picture_gives_the_same_number_twice() {
        let list = shots(&[(0, "5\nx\n5")]);
        assert_eq!(texts(&forward(&list)), ["5\nx\n5"]);
    }

    #[test]
    fn a_title_or_app_that_changes_gives_nothing_again() {
        let mut list = shots(&[(0, "a\nb"), (2, "a\nb"), (4, "a\nb"), (6, "a\nb\nc")]);
        list[1].title = "Window *";
        list[2].app = "Other";
        list[3].title = "Window **";
        assert_eq!(texts(&forward(&list)), ["a\nb", "", "", "b\nc"]);
    }

    #[test]
    fn displays_are_compared_on_their_own() {
        let mut list = shots(&[(0, "a"), (0, "a"), (2, "a"), (2, "b")]);
        list[1].display = "2";
        list[3].display = "2";
        assert_eq!(texts(&give(&list, Side::After)), ["a", "a", "", "b"]);
    }

    #[test]
    fn another_app_in_front_gives_nothing_again_on_the_other_display() {
        let mut list = shots(&[(0, "a"), (0, "x"), (2, "b"), (2, "x")]);
        list[1].display = "2";
        list[3].display = "2";
        list[2].app = "Mail";
        list[3].app = "Mail";
        assert_eq!(texts(&forward(&list)), ["a", "x", "b", ""]);
    }

    #[test]
    fn a_picture_that_gives_nothing_keeps_no_text() {
        let list = shots(&[(0, "a"), (2, "a")]);
        let mut lines = LineRepeats::new();
        lines.take(list[0], Side::After);
        lines.take(list[1], Side::After);
        assert!(!lines.taken[0].lines.text.is_empty());
        assert!(lines.taken[1].lines.text.is_empty());
    }

    #[test]
    fn both_sides_share_what_was_taken() {
        let list = shots(&[(0, "a\nb"), (2, "a\nc"), (4, "a\nb\nc")]);
        let mut lines = LineRepeats::new();
        lines.take(list[1], Side::After);
        lines.take(list[2], Side::After);
        lines.take(list[0], Side::Before);
        assert_eq!(lines.text(0).as_deref(), Some("a\nc"));
        assert_eq!(lines.text(1).as_deref(), Some("a\nb"));
        assert_eq!(lines.text(2), None);
    }
}
