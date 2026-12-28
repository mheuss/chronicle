//! Rules for which lines of a picture repeat what was already given. No I/O.
//!
//! Pictures are taken outward from a moment, so none lies between two pictures
//! of its display that were taken before it.

use std::collections::{HashMap, VecDeque};
use std::rc::Rc;

/// A line that was gone from its place for longer than this is given again.
const GONE_MS: i64 = 60_000;
/// The fewest letters and digits a half-typed line must have to be left out.
const MIN_TYPED: usize = 10;
/// Stands where lines of a picture are left out.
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

/// A line as it is compared. `ends` holds, for each character of `key`, the byte
/// where it ends in the line. For a line without a letter, digit or kept mark,
/// that is always the end of the line.
struct Key {
    key: String,
    ends: Vec<usize>,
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
        let mut ends = Vec::with_capacity(chars.len());
        let digit = |c: Option<char>| c.is_some_and(char::is_numeric);
        // The last character so far that is no space, and the last one that is
        // no currency sign either.
        let (mut before, mut before_mark) = (None, None);
        for (i, &(at, c)) in chars.iter().enumerate() {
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
                ends.push(at + c.len_utf8());
            }
        }
        if key.is_empty() {
            // The line is blank, or holds only dropped marks.
            key = text.trim().to_owned();
            ends = vec![text.len(); key.chars().count()];
        }
        Self { key, ends }
    }
}

/// Whether two lines are equal once common misreads by text recognition are set
/// aside.
pub fn same_line(a: &str, b: &str) -> bool {
    Key::new(a).key == Key::new(b).key
}

/// Whether a line is long enough to be left out as half-typed.
fn can_be_half_typed(text: &str) -> bool {
    text.chars().filter(|c| c.is_alphanumeric()).count() >= MIN_TYPED
}

/// Whether `short` is `long` before it was typed to its end.
fn is_half_typed((short, s): &(&str, Key), (long, l): &(&str, Key)) -> bool {
    if s.key.len() >= l.key.len() || !l.key.starts_with(&s.key) {
        return false;
    }
    let rest = &long[l.ends[s.ends.len() - 1]..];
    let in_number = |c: char| c.is_whitespace() || c == '\'' || c == '’';
    let group = rest.trim_start_matches(in_number);
    // A sentence can end with the number: "150." goes on as "150.5.".
    let short_end = short.trim_end_matches(|c: char| c.is_whitespace() || c == '.' || c == ',');
    let number_goes_on = short_end.ends_with(char::is_numeric)
        && (group.starts_with(char::is_numeric) || rest.starts_with([',', '.']));
    !number_goes_on
}

/// The lines of one picture. Two equal lines have the same id.
#[derive(Default, PartialEq)]
struct Lines {
    text: Vec<Rc<str>>,
    ids: Vec<u32>,
}

impl Lines {
    fn has(&self, id: u32) -> bool {
        self.ids.contains(&id)
    }
}

/// Lines two pictures up in order, `a` being the earlier one. As many lines as
/// possible match. Among equal choices, a line that changed in its place is
/// preferred to one removed and one added. Gives each match as its place in `a`
/// and in `b`.
fn line_up(a: &[u32], b: &[u32]) -> Vec<(usize, usize)> {
    /// More than all the lines that can be added or removed.
    const MATCH: i32 = 1 << 16;
    let same = |(x, y): &(&u32, &u32)| x == y;
    let head = a.iter().zip(b).take_while(same).count();
    let mut out: Vec<_> = (0..head).map(|i| (i, i)).collect();
    let (a, b) = (&a[head..], &b[head..]);
    let tail = a.iter().rev().zip(b.iter().rev()).take_while(same).count();
    let (rows, columns) = (a.len() - tail, b.len() - tail);

    // The best score of the lines from `a[i]` and `b[j]` on. A match counts
    // `MATCH`, and a line that is added or removed counts -1.
    let width = columns + 1;
    let at = |i: usize, j: usize| i * width + j;
    let mut best = vec![0; (rows + 1) * width];
    for (j, last) in best[at(rows, 0)..].iter_mut().enumerate() {
        *last = j as i32 - columns as i32;
    }
    let score = |i: usize, j: usize| if a[i] == b[j] { MATCH } else { 0 };
    for i in (0..rows).rev() {
        let (row, below) = best[at(i, 0)..].split_at_mut(width);
        let mut right = i as i32 - rows as i32;
        row[columns] = right;
        for j in (0..columns).rev() {
            right = (below[j + 1] + score(i, j))
                .max(below[j] - 1)
                .max(right - 1);
            row[j] = right;
        }
    }
    let (mut i, mut j) = (0, 0);
    while i < rows && j < columns {
        if best[at(i, j)] == best[at(i + 1, j + 1)] + score(i, j) {
            if a[i] == b[j] {
                out.push((head + i, head + j));
            }
            (i, j) = (i + 1, j + 1);
        } else if best[at(i, j)] == best[at(i + 1, j)] - 1 {
            i += 1;
        } else {
            j += 1;
        }
    }
    out.extend((0..tail).map(|k| (head + rows + k, head + columns + k)));
    out
}

/// For each line of `lines`, the place of its match in `other`, which was taken
/// before it. `side` is where `lines` goes.
fn matches(lines: &Lines, other: &Lines, side: Side) -> Vec<Option<usize>> {
    let mut places = vec![None; lines.ids.len()];
    match side {
        Side::After => {
            for (theirs, ours) in line_up(&other.ids, &lines.ids) {
                places[ours] = Some(theirs);
            }
        }
        Side::Before => {
            for (ours, theirs) in line_up(&lines.ids, &other.ids) {
                places[ours] = Some(theirs);
            }
        }
    }
    places
}

/// Where the run of matches from `start` on ends, when each line has to stand
/// right below the one before it in the other picture too.
fn run_end(places: &[Option<usize>], start: usize) -> usize {
    let mut end = start;
    while end < places.len()
        && places[end].is_some()
        && (end == start || places[end] == places[end - 1].map(|p| p + 1))
    {
        end += 1;
    }
    end
}

/// Pictures in time order. Places count up for later pictures and down for
/// earlier ones.
#[derive(Default)]
struct Pictures {
    times: VecDeque<i64>,
    first_place: i64,
    /// The last place that has a line, and the first one.
    last_seen: HashMap<u32, i64>,
    first_seen: HashMap<u32, i64>,
    /// The pictures that can still count for one taken `After`, and for one
    /// taken `Before`, nearest first.
    for_after: VecDeque<(i64, Rc<Lines>)>,
    for_before: VecDeque<(i64, Rc<Lines>)>,
}

impl Pictures {
    fn time(&self, place: i64) -> i64 {
        self.times[(place - self.first_place) as usize]
    }

    fn last_place(&self) -> i64 {
        self.first_place + self.times.len() as i64 - 1
    }

    fn near(&self, side: Side) -> &VecDeque<(i64, Rc<Lines>)> {
        match side {
            Side::After => &self.for_after,
            Side::Before => &self.for_before,
        }
    }

    fn nearest(&self, side: Side) -> Option<&Rc<Lines>> {
        self.near(side).front().map(|p| &p.1)
    }

    fn nearest_time(&self, side: Side) -> Option<i64> {
        match side {
            Side::After => self.times.back().copied(),
            Side::Before => self.times.front().copied(),
        }
    }

    /// Whether a line of the picture at `place` was gone for at most `GONE_MS`
    /// when a picture at `at` on `side` has it again.
    fn counts(&self, place: i64, at: i64, side: Side) -> bool {
        let gone = match side {
            Side::After if place < self.last_place() => at - self.time(place + 1),
            Side::Before if place > self.first_place => {
                self.time(place) - self.time(self.first_place)
            }
            _ => 0,
        };
        gone <= GONE_MS
    }

    /// Whether each line is new. `known` holds the matches with the nearest
    /// picture of the display, which may not be one of these.
    fn new_lines(
        &self,
        lines: &Lines,
        at: i64,
        side: Side,
        known: Option<(Rc<Lines>, Vec<Option<usize>>)>,
    ) -> Vec<bool> {
        let seen = match side {
            Side::After => &self.last_seen,
            Side::Before => &self.first_seen,
        };
        let mut pictures: Vec<_> = (self.near(side).iter())
            .take_while(|(place, _)| self.counts(*place, at, side))
            .map(|(_, other)| (other, None))
            .collect();
        pictures.dedup_by(|a, b| a.0.ids == b.0.ids);
        if let Some((nearest, places)) = known
            && let Some(p) = pictures.iter_mut().find(|p| Rc::ptr_eq(p.0, &nearest))
        {
            p.1 = Some(places);
        }

        let ids = &lines.ids;
        let mut new = vec![true; ids.len()];
        let mut start = 0;
        let mut after_run = false;
        while start < ids.len() {
            // The line after a run is new, because the two parts were not found
            // together in one picture.
            if std::mem::take(&mut after_run) {
                start += 1;
                continue;
            }
            let mut end = start;
            if seen
                .get(&ids[start])
                .is_some_and(|&p| self.counts(p, at, side))
            {
                for (other, places) in &mut pictures {
                    // A longer run has to go on past `end`.
                    let longer = match end - start {
                        0 => other.has(ids[start]),
                        _ if end == ids.len() => break,
                        _ => other.ids.windows(2).any(|w| w == &ids[end - 1..=end]),
                    };
                    if longer {
                        let places = places.get_or_insert_with(|| matches(lines, other, side));
                        end = end.max(run_end(places, start));
                    }
                }
            }
            if end == start {
                start += 1;
            } else {
                new[start..end].fill(false);
                after_run = true;
                start = end;
            }
        }
        new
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
        for &id in &lines.ids {
            let last = self.last_seen.entry(id).or_insert(place);
            *last = place.max(*last);
            let first = self.first_seen.entry(id).or_insert(place);
            *first = place.min(*first);
        }
        match side {
            Side::After => self.for_after.push_front((place, Rc::clone(lines))),
            Side::Before => self.for_before.push_front((place, Rc::clone(lines))),
        }
        // The new picture is the farthest one from the other side.
        let other = match side {
            Side::After => Side::Before,
            Side::Before => Side::After,
        };
        let edge = self.nearest_time(other).unwrap_or(at);
        if self.counts(place, edge, other) {
            match other {
                Side::After => self.for_after.push_back((place, Rc::clone(lines))),
                Side::Before => self.for_before.push_back((place, Rc::clone(lines))),
            }
        }
        // The next picture on `side` is at `at` or farther out.
        while let Some(&(far, _)) = self.near(side).back()
            && !self.counts(far, at, side)
        {
            match side {
                Side::After => self.for_after.pop_back(),
                Side::Before => self.for_before.pop_back(),
            };
        }
    }
}

#[derive(Default)]
struct Display {
    /// By app name and title.
    groups: HashMap<(String, String), Pictures>,
    all: Pictures,
    /// Where each line was given, in time order.
    given: HashMap<u32, VecDeque<(usize, usize)>>,
}

#[derive(Default)]
struct Taken {
    lines: Rc<Lines>,
    new: Vec<bool>,
}

/// What one [`LineRepeats::take`] did.
#[derive(Debug)]
pub struct Change {
    /// The number of the picture just taken, counted from 0.
    pub picture: usize,
    /// Half-typed lines that this picture replaced, as picture and line.
    removed: Vec<(usize, usize)>,
}

impl Change {
    /// The earlier pictures that had a line taken back, once for each line. Their
    /// text may have changed.
    pub fn changed(&self) -> impl Iterator<Item = usize> + '_ {
        self.removed.iter().map(|r| r.0)
    }
}

/// Finds the new lines of each picture, given the ones taken before it.
#[derive(Default)]
pub struct LineRepeats {
    /// By key.
    ids: HashMap<String, u32>,
    /// By the text itself, so that a line seen before needs no key.
    exact: HashMap<Rc<str>, u32>,
    displays: HashMap<String, Display>,
    taken: Vec<Taken>,
}

impl LineRepeats {
    pub fn new() -> Self {
        Self::default()
    }

    fn line(&mut self, line: &str) -> (Rc<str>, u32) {
        if let Some((text, &id)) = self.exact.get_key_value(line) {
            return (Rc::clone(text), id);
        }
        let next = self.ids.len() as u32;
        let id = *self.ids.entry(Key::new(line).key).or_insert(next);
        let text: Rc<str> = line.into();
        self.exact.insert(Rc::clone(&text), id);
        (text, id)
    }

    /// Take the next picture on `side`. With `Before`, it must not be later than
    /// the earliest one taken of its display. With `After`, it must not be
    /// earlier than the latest one.
    pub fn take(&mut self, picture: PictureText<'_>, side: Side) -> Change {
        let (text, ids) = picture
            .text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(|l| self.line(l))
            .unzip();
        let mut lines = Rc::new(Lines { text, ids });

        let display = self.displays.entry(picture.display.to_owned()).or_default();
        let name = (picture.app.to_owned(), picture.title.to_owned());
        let group = display.groups.entry(name).or_default();
        if let Some(nearest) = display.all.nearest(side).filter(|n| **n == lines) {
            lines = Rc::clone(nearest);
        }
        let known = display.all.nearest(side).map(|nearest| {
            let places = matches(&lines, nearest, side);
            (Rc::clone(nearest), places)
        });
        let same_screen = known.as_ref().is_none_or(|(nearest, places)| {
            places.iter().flatten().count() * 2 >= nearest.ids.len().max(lines.ids.len())
        });
        let in_group = group.nearest(side).cloned();
        let nearest_at = group.nearest_time(side);

        let number = self.taken.len();
        let pictures = if same_screen || group.times.is_empty() {
            &display.all
        } else {
            &*group
        };
        let mut new = pictures.new_lines(&lines, picture.at, side, known);
        if side == Side::After {
            // A line that no item gives, because it was half-typed, is on screen
            // again.
            for (new, id) in new.iter_mut().zip(&lines.ids) {
                *new |= display.given.get(id).is_none_or(VecDeque::is_empty);
            }
        }
        // Of two pictures of the same time, neither is the later one, so no line
        // was typed on.
        let next = in_group.filter(|_| nearest_at != Some(picture.at));
        let next = next.unwrap_or_default();
        let mut removed = Vec::new();
        match side {
            Side::Before => {
                let shorts: Vec<usize> = (0..new.len())
                    .filter(|&i| new[i] && !next.has(lines.ids[i]))
                    .filter(|&i| can_be_half_typed(&lines.text[i]))
                    .collect();
                if !shorts.is_empty() {
                    let longs: Vec<_> = next.text.iter().map(|t| (&**t, Key::new(t))).collect();
                    for i in shorts {
                        let short = (&*lines.text[i], Key::new(&lines.text[i]));
                        new[i] = !longs.iter().any(|long| is_half_typed(&short, long));
                    }
                }
            }
            Side::After => {
                let mut shorts: Vec<(u32, &Rc<str>)> = (next.ids.iter().copied())
                    .zip(&next.text)
                    .filter(|(id, text)| !lines.has(*id) && can_be_half_typed(text))
                    .collect();
                // Each is replaced once.
                shorts.sort_by_key(|s| s.0);
                shorts.dedup_by_key(|s| s.0);
                if !shorts.is_empty() {
                    let longs: Vec<_> = (lines.text.iter().zip(&new))
                        .filter(|(_, new)| **new)
                        .map(|(t, _)| (&**t, Key::new(t)))
                        .collect();
                    for (id, text) in shorts {
                        let short = (&**text, Key::new(text));
                        if !longs.iter().any(|long| is_half_typed(&short, long)) {
                            continue;
                        }
                        let Some(given) = display.given.get_mut(&id) else {
                            continue;
                        };
                        let latest = given.back().map(|place| place.0);
                        while let Some(place) = given.pop_back_if(|p| Some(p.0) == latest) {
                            removed.push(place);
                        }
                    }
                }
            }
        }

        for (i, _) in new.iter().enumerate().filter(|(_, new)| **new) {
            let given = display.given.entry(lines.ids[i]).or_default();
            match side {
                Side::Before => given.push_front((number, i)),
                Side::After => given.push_back((number, i)),
            }
        }
        group.add(picture.at, side, &lines);
        display.all.add(picture.at, side, &lines);
        for &(picture, line) in &removed {
            self.taken[picture].new[line] = false;
        }
        self.taken.push(if new.contains(&true) {
            Taken { lines, new }
        } else {
            // Nothing to give, so the text isn't kept for this picture.
            Taken::default()
        });
        Change {
            picture: number,
            removed,
        }
    }

    /// Take back what `changes` did to the given text, for the last pictures
    /// taken. No picture can be taken after this.
    pub fn undo(mut self, changes: Vec<Change>) -> Given {
        for change in changes.into_iter().rev() {
            for (picture, line) in change.removed {
                self.taken[picture].new[line] = true;
            }
            self.taken[change.picture].new.clear();
        }
        Given { taken: self.taken }
    }

    /// The new lines of a picture, each run with the line above it, and `JUMP`
    /// where lines are left out after a run. `None` when it has no new line.
    pub fn text(&self, picture: usize) -> Option<String> {
        given_text(&self.taken[picture])
    }
}

/// The text each picture gives, when no more pictures are taken.
pub struct Given {
    taken: Vec<Taken>,
}

impl Given {
    /// The new lines of a picture, each run with the line above it, and `JUMP`
    /// where lines are left out after a run. `None` when it has no new line.
    pub fn text(&self, picture: usize) -> Option<String> {
        given_text(&self.taken[picture])
    }
}

/// The new lines, each run with the line above it, and `JUMP` where lines are
/// left out after a run.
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
        out.extend(text[from..=i].iter().map(|l| &**l));
        next = i + 1;
    }
    if !out.is_empty() && next < text.len() {
        out.push(JUMP);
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
    fn a_line_is_gone_from_the_first_picture_without_it() {
        let list = shots(&[
            (0, "Job\nrunning"),
            (10, "Job\nfailed"),
            (40, "Job\nfailed"),
            (70, "Job\nfailed"),
            (100, "Job\nfailed"),
            (130, "Job\nrunning"),
        ]);
        let given = ["Job\nrunning", "Job\nfailed", "", "", "", "Job\nrunning"];
        assert_eq!(texts(&forward(&list)), given);
        let given = ["Job\nrunning", "", "", "", "Job\nfailed", "Job\nrunning"];
        assert_eq!(texts(&give(&list, Side::Before)), given);
    }

    #[test]
    fn a_still_screen_is_given_once() {
        let list = shots(&[
            (0, "a\nb"),
            (30, "a\nb"),
            (70, "a\nb"),
            (100, "a\nb"),
            (140, "a\nb"),
        ]);
        assert_eq!(texts(&forward(&list)), ["a\nb", "", "", "", ""]);
        assert_eq!(texts(&give(&list, Side::Before)), ["", "", "", "", "a\nb"]);
    }

    #[test]
    fn a_minute_is_the_longest_a_line_can_be_gone() {
        for (gone, given) in [(60_000, ""), (60_001, "Job\nrunning")] {
            let mut list = shots(&[
                (0, "Job\nrunning"),
                (100, "Job\nfailed"),
                (0, "Job\nrunning"),
            ]);
            list[2].at = list[1].at + gone;
            assert_eq!(texts(&forward(&list))[2], given, "{gone} ms");
            assert_eq!(texts(&give(&list, Side::Before))[0], given, "{gone} ms");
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
        let list = shots(&[(0, "Total\n6\nOpen\n6"), (2, "Total\n5\nOpen\n6")]);
        assert_eq!(texts(&give(&list, Side::Before))[0], "Total\n6\n…");
        let list = shots(&[(0, "Total\n5\nOpen\n6"), (2, "Total\n6\nOpen\n6")]);
        assert_eq!(texts(&forward(&list)), ["Total\n5\nOpen\n6", "Total\n6\n…"]);
    }

    #[test]
    fn values_that_swap_places_are_given() {
        let list = shots(&[(0, "Alice\n100\nBob\n200"), (2, "Alice\n200\nBob\n100")]);
        assert_eq!(texts(&forward(&list))[1], "Alice\n200\nBob\n100");
        let back = give(&list, Side::Before);
        assert_eq!(texts(&back)[0], "Alice\n100\nBob\n200");
    }

    #[test]
    fn values_that_swap_back_after_a_minute_are_given() {
        let list = shots(&[
            (0, "Alice\n100\nBob\n200"),
            (2, "Alice\n200\nBob\n100"),
            (100, "Alice\n100\nBob\n200"),
        ]);
        assert_eq!(texts(&forward(&list))[2], "Alice\n100\nBob\n200");
    }

    #[test]
    fn a_value_is_given_when_its_label_stands_twice() {
        let first = "Mic\nStatus\nOn\nChange\nCamera\nStatus\nOff\nChange";
        let second = "Mic\nStatus\nOff\nChange\nCamera\nStatus\nOff\nChange";
        let list = shots(&[(0, first), (2, second)]);
        assert_eq!(texts(&forward(&list)), [first, "Status\nOff\n…"]);
        let back = give(&list, Side::Before);
        assert_eq!(texts(&back), ["Status\nOn\n…", second]);
    }

    #[test]
    fn a_new_label_does_not_hide_a_value() {
        let list = shots(&[(0, "Alice\n100\nBob\n200"), (2, "Alicia\n200\nBob\n100")]);
        for side in [Side::After, Side::Before] {
            let given = give(&list, side);
            assert_eq!(
                texts(&given),
                list.iter().map(|p| p.text).collect::<Vec<_>>()
            );
        }
        let list = shots(&[(0, "Alice\n100"), (2, "Alicia\n100")]);
        assert_eq!(texts(&forward(&list))[1], "Alicia\n…");
    }

    #[test]
    fn a_state_that_comes_back_after_a_title_change_is_given() {
        let mut list = shots(&[
            (0, "Job\nrunning"),
            (2, "Job\nfailed"),
            (300, "Job\nfailed"),
            (602, "Job\nrunning"),
        ]);
        list[1].title = "Window *";
        list[2].title = "Window *";
        let given = ["Job\nrunning", "Job\nfailed", "", "Job\nrunning"];
        assert_eq!(texts(&forward(&list)), given);
        let given = ["Job\nrunning", "", "Job\nfailed", "Job\nrunning"];
        assert_eq!(texts(&give(&list, Side::Before)), given);
    }

    #[test]
    fn more_copies_of_a_line_are_given() {
        let list = shots(&[(0, "x\nretry\nretry"), (2, "x\nretry\nretry\nretry\nretry")]);
        let given = forward(&list);
        assert_eq!(texts(&given), ["x\nretry\nretry", "retry\nretry\nretry"]);
    }

    #[test]
    fn a_page_that_scrolls_back_within_a_minute_gives_nothing_again() {
        let page = |top: i64| (top..top + 6).map(|i| format!("row {i}x\n")).collect();
        let tops = [0, 2, 4, 6, 4, 2, 0];
        let pages: Vec<String> = tops.into_iter().map(page).collect();
        let list: Vec<_> = (0..)
            .step_by(2)
            .zip(pages.iter().map(String::as_str))
            .collect();
        let given = forward(&shots(&list));
        assert_eq!(texts(&given)[1], "row 5x\nrow 6x\nrow 7x");
        assert_eq!(texts(&given)[4..], ["", "", ""]);
    }

    #[test]
    fn halves_of_a_screen_that_swap_are_given_once() {
        let list = shots(&[(0, "a\nb\nc\nd"), (2, "c\nd\na\nb"), (4, "a\nb\nc\nd")]);
        let given = forward(&list);
        assert_eq!(texts(&given)[1].lines().filter(|l| *l != JUMP).count(), 3);
        assert_eq!(texts(&given)[2], "");
    }

    #[test]
    fn a_window_counts_by_its_title() {
        let mut list = shots(&[(0, "a\nb"), (2, "c\nd"), (300, "e\nf"), (302, "a\nb")]);
        list[1].title = "Other";
        list[2].title = "Third";
        assert_eq!(texts(&forward(&list))[3], "");
        // The same, but its own window had other text last.
        list[1].title = "Window";
        assert_eq!(texts(&forward(&list))[3], "a\nb");
    }

    #[test]
    fn a_screen_is_the_same_when_half_of_its_lines_match() {
        // Under half, only the first picture counts for the last one.
        for (first, second, given) in [
            ("a\nb\nc\nd", "a\nb\ny\nz", "b\nc\nd"),
            ("a\nb\nc\nd", "a\nx\ny\nz", ""),
            ("a\nb\nc", "a\nb\nx\ny\nz", ""),
            ("a\nb\nx\ny\nz", "a\nb\nc", ""),
        ] {
            let mut list = shots(&[(0, first), (2, second), (300, first)]);
            list[1].title = "Other";
            assert_eq!(texts(&forward(&list))[2], given, "{second:?}");
            assert_eq!(texts(&give(&list, Side::Before))[0], given, "{second:?}");
        }
    }

    #[test]
    fn lines_that_never_stood_together_are_given() {
        for (first, second, third, given) in [
            (
                "Build 1\nrunning",
                "Build 2\nfailed",
                "Build 1\nfailed",
                "Build 1\nfailed",
            ),
            (
                "Build 1\nStatus\nrunning",
                "Build 2\nStatus\nfailed",
                "Build 1\nStatus\nfailed",
                "Status\nfailed",
            ),
        ] {
            let list = shots(&[(0, first), (2, second), (4, third)]);
            assert_eq!(texts(&forward(&list))[2], given);
        }
    }

    #[test]
    fn a_shorter_run_does_not_replace_a_longer_one() {
        let list = shots(&[(0, "b\nc"), (2, "a\nb"), (4, "a\nb\nc")]);
        assert_eq!(texts(&forward(&list))[2], "b\nc");
    }

    #[test]
    fn a_value_is_given_when_the_lines_above_it_vanish() {
        let list = shots(&[(0, "A\n1\nB\n2"), (100, "A\n2"), (300, "A\n1")]);
        assert_eq!(texts(&forward(&list)), ["A\n1\nB\n2", "A\n2", "A\n1"]);
    }

    #[test]
    fn a_new_window_is_compared_with_the_one_before_it() {
        let mut list = shots(&[(0, "a\nb\nc\nd"), (2, "x\ny\nz\nd")]);
        list[1].title = "Other";
        assert_eq!(texts(&forward(&list))[1], "x\ny\nz\n…");
    }

    #[test]
    fn the_first_picture_is_next_to_both_sides() {
        let mut list = shots(&[(0, "a\nb"), (2, "a\nb"), (4, "a\nb")]);
        list[0].title = "Before";
        list[2].title = "After";
        for (first, second) in [(Side::After, Side::Before), (Side::Before, Side::After)] {
            let mut lines = LineRepeats::new();
            lines.take(list[1], first);
            let next = if second == Side::Before { 0 } else { 2 };
            lines.take(list[next], second);
            assert_eq!(lines.text(1), None, "{second:?}");
        }
    }

    #[test]
    fn an_added_line_does_not_give_the_one_below_it() {
        let list = shots(&[(0, "a\nb"), (2, "a\nnew\nb")]);
        assert_eq!(texts(&forward(&list)), ["a\nb", "a\nnew\n…"]);
    }

    #[test]
    fn lines_that_swap_are_given() {
        let list = shots(&[(0, "a\nb\nc"), (2, "a\nc\nb")]);
        assert_eq!(texts(&forward(&list)), ["a\nb\nc", "a\nc\nb"]);
        let back = give(&list, Side::Before);
        assert_eq!(texts(&back), ["a\nb\n…", "a\nc\nb"]);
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
            ["a\nb\nc\nd\ne", "a\nb2\n…\nd\ne2", "a\nb3\nc\nd3\n…"]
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

    /// 30 pictures of a sentence being typed, with `below` under it.
    fn typed(whole: &str, below: &str) -> Vec<String> {
        (0..30)
            .map(|i| {
                let typed: String = whole.chars().take(12 + i * 41 / 29).collect();
                format!("Notes\n{typed}{below}")
            })
            .collect()
    }

    const WHOLE: &str = "we should move the launch to the second week of March";

    #[test]
    fn a_typed_sentence_is_one_line() {
        let steps = typed(WHOLE, "");
        let list: Vec<_> = (0..)
            .step_by(2)
            .zip(steps.iter().map(String::as_str))
            .collect();
        let list = shots(&list);
        for side in [Side::After, Side::Before] {
            let given = give(&list, side);
            let lines = given.iter().flatten().flat_map(|t| t.lines());
            let typed: Vec<&str> = lines.filter(|l| l.starts_with("we")).collect();
            assert_eq!(typed, [WHOLE], "{side:?}");
        }
        forward(&list);
    }

    #[test]
    fn a_line_below_a_typed_sentence_is_given_once() {
        let steps = typed(WHOLE, "\nFooter");
        let list: Vec<_> = (0..)
            .step_by(2)
            .zip(steps.iter().map(String::as_str))
            .collect();
        let list = shots(&list);
        for side in [Side::After, Side::Before] {
            let given = give(&list, side);
            let footers = given.iter().flatten().filter(|t| t.contains("Footer"));
            assert_eq!(footers.count(), 1, "{side:?}");
        }
    }

    #[test]
    fn a_half_typed_line_that_stood_for_a_while_is_replaced_where_it_was_given() {
        let list = shots(&[
            (0, "x\nsend the rep"),
            (2, "y\nsend the rep"),
            (4, "y\nsend the report"),
        ]);
        assert_eq!(
            texts(&forward(&list)),
            ["x\n…", "y\n…", "y\nsend the report"]
        );
    }

    #[test]
    fn a_longer_line_replaces_the_latest_shorter_one() {
        let list = shots(&[
            (0, "send the rep"),
            (62, "other"),
            (123, "send the rep"),
            (125, "send the report"),
        ]);
        let mut lines = LineRepeats::new();
        lines.take(list[1], Side::After);
        lines.take(list[2], Side::After);
        lines.take(list[0], Side::Before);
        lines.take(list[3], Side::After);
        assert_eq!(lines.text(1), None);
        assert_eq!(lines.text(2).as_deref(), Some("send the rep"));
    }

    #[test]
    fn one_picture_replaces_a_shorter_line_in_one_item() {
        let list = shots(&[
            (0, "send the rep"),
            (10, "other"),
            (130, "send the rep"),
            (132, "send the report\nsend the reports"),
        ]);
        let given = give(&list, Side::After);
        assert_eq!(
            texts(&given),
            [
                "send the rep",
                "other",
                "",
                "send the report\nsend the reports"
            ]
        );
    }

    #[test]
    fn pictures_of_one_time_do_not_replace_lines() {
        let list = shots(&[(0, "send the rep"), (0, "send the report")]);
        for side in [Side::After, Side::Before] {
            let given = give(&list, side);
            assert_eq!(
                texts(&given),
                ["send the rep", "send the report"],
                "{side:?}"
            );
        }
    }

    #[test]
    fn a_short_line_or_a_changed_number_is_not_half_typed() {
        for (short, long) in [
            ("Invoice total: 150", "Invoice total: 1500"),
            ("Invoice total: 150", "Invoice total: 150.5"),
            ("Invoice total: 150", "Invoice total: 150,000"),
            ("Invoice total: １５０", "Invoice total: １５００"),
            ("Invoice total: 150", "Invoice total: 150 000"),
            ("Invoice total: 150", "Invoice total: 150\u{2009}000"),
            ("Invoice total: 150", "Invoice total: 150  000"),
            ("Invoice total: 150", "Invoice total: 150'000"),
            ("Invoice total: 150", "Invoice total: 150’000"),
            ("• Invoice  total: 150", "Invoice total: 1500"),
            ("status is", "status is ok"),
        ] {
            let list = [(0, short), (2, long)];
            assert_eq!(texts(&forward(&shots(&list))), [short, long]);
        }
        let list = [(0, "Invoice total: 150"), (2, "Invoice total: 150 paid")];
        let given = forward(&shots(&list));
        assert_eq!(texts(&given), ["", "Invoice total: 150 paid"]);
        let list = [(0, "send the report"), (2, "send the report, please")];
        assert_eq!(texts(&forward(&shots(&list)))[0], "");
    }

    #[test]
    fn a_number_before_a_period_that_goes_on_is_not_half_typed() {
        for (short, long) in [
            ("The balance is 150.", "The balance is 150.5."),
            ("The balance is 150.", "The balance is 150.5"),
            ("The balance is 150,", "The balance is 150,000."),
        ] {
            let list = [(0, short), (2, long)];
            assert_eq!(texts(&forward(&shots(&list))), [short, long]);
        }
    }

    #[test]
    fn a_number_before_a_period_and_more_words_is_half_typed() {
        let list = [(0, "The balance is 150."), (2, "The balance is 150. Next")];
        let given = forward(&shots(&list));
        assert_eq!(texts(&given), ["", "The balance is 150. Next"]);
    }

    #[test]
    fn a_half_typed_line_that_is_still_there_stays() {
        let list = shots(&[(0, "send the rep"), (2, "send the rep\nsend the report")]);
        assert_eq!(texts(&forward(&list))[0], "send the rep");
    }

    #[test]
    fn a_line_of_ten_letters_can_be_half_typed() {
        for (short, long, first) in [
            ("abcdefghi", "abcdefghi jk", "abcdefghi"),
            ("abcdefghij", "abcdefghij k", ""),
        ] {
            let list = [(0, short), (2, long)];
            assert_eq!(texts(&forward(&shots(&list))), [first, long]);
        }
    }

    #[test]
    fn a_short_line_that_comes_back_is_given() {
        let list = shots(&[
            (0, "Deploy finished"),
            (2, "Deploy finished with errors"),
            (4, "Deploy finished"),
            (600, "Deploy finished"),
        ]);
        let errors = "Deploy finished with errors";
        assert_eq!(texts(&forward(&list)), ["", errors, "Deploy finished", ""]);
        let mut lines = LineRepeats::new();
        lines.take(list[1], Side::After);
        lines.take(list[0], Side::Before);
        lines.take(list[2], Side::After);
        assert_eq!(lines.text(1), None);
        assert_eq!(lines.text(2).as_deref(), Some("Deploy finished"));
    }

    #[test]
    fn a_line_of_another_window_is_not_half_typed() {
        let mut list = shots(&[(0, "send the rep"), (2, "send the report")]);
        list[1].title = "Other";
        for side in [Side::After, Side::Before] {
            let given = give(&list, side);
            assert_eq!(
                texts(&given),
                ["send the rep", "send the report"],
                "{side:?}"
            );
        }
    }

    #[test]
    fn a_half_typed_line_that_stands_twice_is_replaced_twice() {
        let list = shots(&[
            (0, "send the rep\nx\nsend the rep"),
            (2, "x\nsend the report"),
        ]);
        let mut lines = LineRepeats::new();
        lines.take(list[0], Side::After);
        let change = lines.take(list[1], Side::After);
        assert_eq!(change.changed().collect::<Vec<_>>(), [0, 0]);
        assert_eq!(lines.text(0).as_deref(), Some("send the rep\nx\n…"));
    }

    #[test]
    fn a_line_that_is_still_there_is_not_half_typed() {
        let list = shots(&[
            (0, "Notes\nsend the rep"),
            (2, "Notes\nx\nsend the rep\nsend the report"),
        ]);
        let given = give(&list, Side::Before);
        assert_eq!(texts(&given)[0], "Notes\nsend the rep");
    }

    #[test]
    fn a_half_typed_line_is_only_taken_back_from_the_latest_item() {
        let list = shots(&[
            (0, "send the rep"),
            (2, "Mail"),
            (100, "send the rep\nanother long line\nsend the rep"),
            (102, "send the report"),
        ]);
        assert_eq!(texts(&forward(&list))[0], "send the rep");
    }

    #[test]
    fn undo_takes_back_the_last_pictures_first() {
        let mut list = shots(&[
            (0, "Notes\nzz\nsend the report"),
            (2, "Notes\nsend the report"),
            (2, "Notes\nzz\nsend the report now"),
        ]);
        list[1].title = "Other";
        let mut lines = LineRepeats::new();
        lines.take(list[0], Side::After);
        let before = lines.text(0);
        let changes = vec![
            lines.take(list[1], Side::After),
            lines.take(list[2], Side::After),
        ];
        let given = lines.undo(changes);
        assert_eq!(given.text(0), before);
        assert_eq!((given.text(1), given.text(2)), (None, None));
    }

    #[test]
    fn undo_brings_back_a_line_that_was_replaced() {
        let list = shots(&[(0, "send the rep"), (2, "other"), (4, "send the report")]);
        let mut lines = LineRepeats::new();
        lines.take(list[0], Side::After);
        let change = lines.take(list[2], Side::After);
        assert_eq!(change.changed().collect::<Vec<_>>(), [0]);
        assert_eq!(lines.text(0), None);
        let given = lines.undo(vec![change]);
        assert_eq!(given.text(0).as_deref(), Some("send the rep"));
        assert_eq!(given.text(1), None);
    }

    #[test]
    fn a_picture_taken_without_a_new_line_keeps_no_text() {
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
        assert_eq!(lines.text(1).as_deref(), Some("a\nb\n…"));
        assert_eq!(lines.text(2), None);
    }

    #[test]
    fn only_pictures_that_can_still_count_are_kept() {
        let texts: Vec<String> = (0..3_000).map(|i| format!("a\nb\nrow {i}x")).collect();
        let pages: Vec<_> = (0..)
            .step_by(2)
            .zip(texts.iter().map(String::as_str))
            .collect();
        let list = shots(&pages);
        let mut lines = LineRepeats::new();
        let mut most = 0;
        for i in 0..1_500 {
            lines.take(list[1_500 + i], Side::After);
            lines.take(list[1_499 - i], Side::Before);
            let display = &lines.displays["1"];
            for p in display.groups.values().chain([&display.all]) {
                most = most.max(p.for_after.len()).max(p.for_before.len());
            }
        }
        // 31 pictures are at most a minute old. The one before stood until then.
        assert_eq!(most, 32);
    }

    /// Random numbers, the same in every run.
    fn random() -> impl FnMut(u64) -> u64 {
        let mut state = 99_u64;
        move |n| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (state >> 33) % n
        }
    }

    #[test]
    fn a_picture_that_gives_nothing_already_stood_on_screen() {
        let mut below = random();
        let (mut nothing, mut something) = (0, 0);
        for _ in 0..2_000 {
            let mut words: Vec<u64> = (0..6).map(|_| below(5)).collect();
            let mut screens = Vec::new();
            let mut at = 0;
            for _ in 0..8 {
                let lines: Vec<String> = words.iter().map(|w| format!("w{w}z")).collect();
                screens.push((at, below(4) == 0, lines.join("\n")));
                at += 1 + below(40) as i64;
                for _ in 0..below(3) {
                    let i = below(words.len() as u64) as usize;
                    let j = below(words.len() as u64) as usize;
                    match below(4) {
                        0 => words[i] = below(5),
                        1 => words.swap(i, j),
                        2 => words.insert(i, below(5)),
                        _ if words.len() > 2 => drop(words.remove(i)),
                        _ => {}
                    }
                }
            }
            let pairs: Vec<_> = screens.iter().map(|s| (s.0, &*s.2)).collect();
            let mut list = shots(&pairs);
            for (picture, screen) in list.iter_mut().zip(&screens) {
                picture.title = if screen.1 { "Other" } else { "Window" };
            }
            // Outward from the middle, on a random side each time.
            let mut lines = LineRepeats::new();
            let (mut first, mut last) = (4, 4);
            while first > 0 || last < list.len() {
                let after = first == 0 || (last < list.len() && below(2) == 0);
                let (i, side) = if after {
                    (last, Side::After)
                } else {
                    (first - 1, Side::Before)
                };
                let number = lines.take(list[i], side).picture;
                let stood = |p: &PictureText<'_>| {
                    format!("{}\n", p.text).contains(&format!("{}\n", list[i].text))
                };
                if lines.text(number).is_some() {
                    something += 1;
                } else {
                    nothing += 1;
                    assert!(list[first..last].iter().any(stood), "{i} of {screens:?}");
                }
                if after {
                    last += 1;
                } else {
                    first -= 1;
                }
            }
        }
        assert!(
            nothing > 1_000 && something > 1_000,
            "{nothing}, {something}"
        );
    }

    #[test]
    fn a_typed_line_is_only_left_out_for_a_longer_one_after_it() {
        let whole = "send the report to everyone";
        let mut below = random();
        for _ in 0..2_000 {
            let screens: Vec<String> = (0..8)
                .map(|_| {
                    let typed = |n: u64| &whole[..12 + 5 * n as usize];
                    let above = ["Notes", "Mail"][below(2) as usize];
                    format!("{above}\n{}\n{}", typed(below(4)), typed(below(4)))
                })
                .collect();
            let pairs: Vec<_> = (0..).step_by(2).zip(screens.iter().map(|s| &**s)).collect();
            let list = shots(&pairs);
            let mut lines = LineRepeats::new();
            let (mut first, mut last) = (4, 4);
            let mut numbers = [0; 8];
            while first > 0 || last < 8 {
                if first == 0 || (last < 8 && below(2) == 0) {
                    numbers[last] = lines.take(list[last], Side::After).picture;
                    last += 1;
                } else {
                    first -= 1;
                    numbers[first] = lines.take(list[first], Side::Before).picture;
                }
            }
            let given = numbers.map(|n| lines.text(n).unwrap_or_default());
            for (i, screen) in screens.iter().enumerate() {
                for line in screen.lines() {
                    let same = given.iter().flat_map(|g| g.lines()).any(|g| g == line);
                    let mut later = given[i + 1..].iter().flat_map(|g| g.lines());
                    assert!(
                        same || later.any(|g| g.starts_with(line)),
                        "{line:?} of picture {i} in {screens:?} gave {given:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn as_many_lines_as_possible_line_up() {
        /// The best score there is: matches first, then few added or removed lines.
        fn best(a: &[u32], b: &[u32]) -> (i32, i32) {
            let ([x, a_rest @ ..], [y, b_rest @ ..]) = (a, b) else {
                return (0, -((a.len() + b.len()) as i32));
            };
            let (matched, cost) = best(a_rest, b_rest);
            let (removed, added) = (best(a_rest, b), best(a, b_rest));
            (matched + i32::from(x == y), cost)
                .max((removed.0, removed.1 - 1))
                .max((added.0, added.1 - 1))
        }
        let mut below = random();
        let some = |below: &mut dyn FnMut(u64) -> u64| -> Vec<u32> {
            (0..below(6)).map(|_| below(3) as u32).collect()
        };
        for _ in 0..3_000 {
            let (a, b) = (some(&mut below), some(&mut below));
            let found = line_up(&a, &b);
            assert!(found.iter().all(|&(i, j)| a[i] == b[j]));
            // The lines between two matches change in place as far as they can.
            let ends = found.iter().copied().chain([(a.len(), b.len())]);
            let mut from = (0, 0);
            let mut cost = 0;
            for (i, j) in ends {
                assert!(i >= from.0 && j >= from.1, "{a:?} {b:?} {found:?}");
                cost -= (i - from.0).abs_diff(j - from.1) as i32;
                from = (i + 1, j + 1);
            }
            assert_eq!((found.len() as i32, cost), best(&a, &b), "{a:?} {b:?}");
        }
    }
}
