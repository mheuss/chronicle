//! Lines that overlapping strips read near a seam (CHR-253).

use crate::strips::{Strip, inner_edges};

/// A box in picture pixels, with the origin at the top left.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    pub fn right(&self) -> f64 {
        self.x + self.width
    }

    pub fn bottom(&self) -> f64 {
        self.y + self.height
    }

    fn shared_width(&self, other: &Rect) -> f64 {
        (self.right().min(other.right()) - self.x.max(other.x)).max(0.0)
    }

    fn shared_height(&self, other: &Rect) -> f64 {
        (self.bottom().min(other.bottom()) - self.y.max(other.y)).max(0.0)
    }

    fn union(&self, other: &Rect) -> Rect {
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        Rect {
            x,
            y,
            width: self.right().max(other.right()) - x,
            height: self.bottom().max(other.bottom()) - y,
        }
    }

    fn center_x(&self) -> f64 {
        self.x + self.width / 2.0
    }
}

/// One line of text and its box.
#[derive(Debug, Clone, PartialEq)]
pub struct Line {
    pub text: String,
    pub rect: Rect,
}

/// The limits for finding cut lines and anchors.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rules {
    /// Pixels from an inner strip edge within which a line counts as cut.
    pub cut_margin: f64,
    /// The fewest matching characters that can be an anchor.
    pub shortest_run: usize,
    /// How far apart an anchor's two places may be, in characters.
    pub position_tolerance: f64,
    /// When one box is more than this many times as tall as the other, both
    /// sides are kept and no rule is tried.
    pub height_ratio: f64,
}

/// A line on its way through the seams. Each end remembers whether a strip
/// edge cut it and which strip read it.
#[derive(Debug, Clone, PartialEq)]
struct Part {
    line: Line,
    cut_left: bool,
    cut_right: bool,
    left_home: Strip,
    right_home: Strip,
}

impl Part {
    fn new(line: Line, home: Strip, cut_left: bool, cut_right: bool) -> Self {
        Self {
            line,
            cut_left,
            cut_right,
            left_home: home,
            right_home: home,
        }
    }
}

/// Each strip's lines as parts, with their cut ends marked.
fn parts(strips: &[Strip], reads: Vec<Vec<Line>>, rules: &Rules) -> Vec<Vec<Part>> {
    reads
        .into_iter()
        .enumerate()
        .map(|(index, lines)| {
            let (left, right) = inner_edges(strips, index);
            lines
                .into_iter()
                .map(|line| {
                    let cut_left =
                        left.is_some_and(|edge| line.rect.x <= f64::from(edge) + rules.cut_margin);
                    let cut_right = right.is_some_and(|edge| {
                        line.rect.right() >= f64::from(edge) - rules.cut_margin
                    });
                    Part::new(line, strips[index], cut_left, cut_right)
                })
                .collect()
        })
        .collect()
}

/// Two boxes are on one row when they share more than half the shorter height.
fn same_row(a: &Rect, b: &Rect) -> bool {
    a.shared_height(b) > a.height.min(b.height) / 2.0
}

/// Groups the lines of two strips that share a row and some width. Each
/// group holds sorted indexes into `left` and `right`. A line with no link
/// is in no group. Groups are sorted by their first left index.
fn groups(left: &[Rect], right: &[Rect]) -> Vec<(Vec<usize>, Vec<usize>)> {
    let mut root: Vec<usize> = (0..left.len() + right.len()).collect();
    fn find(root: &mut [usize], mut i: usize) -> usize {
        while root[i] != i {
            root[i] = root[root[i]];
            i = root[i];
        }
        i
    }
    let mut linked = vec![false; root.len()];
    for (i, a) in left.iter().enumerate() {
        for (j, b) in right.iter().enumerate() {
            if same_row(a, b) && a.shared_width(b) > 0.0 {
                let (x, y) = (find(&mut root, i), find(&mut root, left.len() + j));
                root[x] = y;
                linked[i] = true;
                linked[left.len() + j] = true;
            }
        }
    }
    let mut out: Vec<(usize, Vec<usize>, Vec<usize>)> = Vec::new();
    for (node, &is_linked) in linked.iter().enumerate() {
        if !is_linked {
            continue;
        }
        let r = find(&mut root, node);
        let at = match out.iter().position(|(key, _, _)| *key == r) {
            Some(at) => at,
            None => {
                out.push((r, Vec::new(), Vec::new()));
                out.len() - 1
            }
        };
        if node < left.len() {
            out[at].1.push(node);
        } else {
            out[at].2.push(node - left.len());
        }
    }
    out.sort_by_key(|(_, l, _)| l[0]);
    out.into_iter().map(|(_, l, r)| (l, r)).collect()
}

/// One strip's lines in a group, read as one string.
#[derive(Debug, Clone)]
struct Side {
    text: String,
    rect: Rect,
    /// Whether the end that faces the seam is cut.
    cut: bool,
    /// The strip that read the end that faces the seam.
    home: Strip,
    parts: Vec<Part>,
}

impl Side {
    fn joined(mut parts: Vec<Part>) -> (String, Rect, Vec<Part>) {
        parts.sort_by(|a, b| a.line.rect.x.total_cmp(&b.line.rect.x));
        let text = parts
            .iter()
            .map(|p| p.line.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        let rect = parts
            .iter()
            .skip(1)
            .fold(parts[0].line.rect, |r, p| r.union(&p.line.rect));
        (text, rect, parts)
    }

    /// The side left of the seam faces it with its rightmost line.
    fn left(parts: Vec<Part>) -> Self {
        let (text, rect, parts) = Self::joined(parts);
        let last = parts.last().expect("a side has a line");
        Self {
            text,
            rect,
            cut: last.cut_right,
            home: last.right_home,
            parts,
        }
    }

    /// The side right of the seam faces it with its leftmost line.
    fn right(parts: Vec<Part>) -> Self {
        let (text, rect, parts) = Self::joined(parts);
        let first = &parts[0];
        Self {
            text,
            rect,
            cut: first.cut_left,
            home: first.left_home,
            parts,
        }
    }

    /// The side's box width divided by its string length.
    fn char_width(&self) -> f64 {
        self.rect.width / self.text.chars().count().max(1) as f64
    }

    /// The side as one part. Its outer ends keep the flags of its outer lines.
    fn into_part(self) -> Part {
        let first = &self.parts[0];
        let last = self.parts.last().expect("a side has a line");
        Part {
            line: Line {
                text: self.text,
                rect: self.rect,
            },
            cut_left: first.cut_left,
            cut_right: last.cut_right,
            left_home: first.left_home,
            right_home: last.right_home,
        }
    }

    /// Distance from the side's center to the middle of the strip that read
    /// its seam end.
    fn off_middle(&self) -> f64 {
        (self.rect.center_x() - (f64::from(self.home.x) + f64::from(self.home.width) / 2.0)).abs()
    }
}

/// Where two sides are joined: each side's character index just past the
/// anchor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Anchor {
    left_end: usize,
    right_end: usize,
}

/// The longest run of characters that both sides hold in the same place.
/// Whitespace is ignored. A run shorter than `rules.shortest_run` does not
/// count. A run's place is estimated from where it starts in its side's
/// string. Of two runs of one length, the one whose places are closer wins.
/// On an exact tie, the first one found wins.
fn anchor(left: &Side, right: &Side, rules: &Rules) -> Option<Anchor> {
    let visible = |text: &str| -> Vec<(usize, char)> {
        text.chars()
            .enumerate()
            .filter(|(_, c)| !c.is_whitespace())
            .collect()
    };
    let (l, r) = (visible(&left.text), visible(&right.text));
    let l_len = left.text.chars().count() as f64;
    let r_len = right.text.chars().count() as f64;
    let tolerance = rules.position_tolerance * left.char_width().max(right.char_width());
    let place =
        |side: &Side, len: f64, index: usize| side.rect.x + side.rect.width * index as f64 / len;
    let mut best: Option<(usize, f64, Anchor)> = None;
    let mut previous = vec![0usize; r.len() + 1];
    for i in 0..l.len() {
        let mut current = vec![0usize; r.len() + 1];
        for j in 0..r.len() {
            if l[i].1 != r[j].1 {
                continue;
            }
            let run = previous[j] + 1;
            current[j + 1] = run;
            // A shorter run that ends here can start in the right place when
            // the longest one doesn't.
            for len in (rules.shortest_run.max(1)..=run).rev() {
                if best.is_some_and(|(longest, _, _)| len < longest) {
                    break;
                }
                let (l_start, r_start) = (l[i + 1 - len].0, r[j + 1 - len].0);
                let apart = (place(left, l_len, l_start) - place(right, r_len, r_start)).abs();
                if apart <= tolerance {
                    if best.is_none_or(|(longest, closest, _)| len > longest || apart < closest) {
                        let at = Anchor {
                            left_end: l[i].0 + 1,
                            right_end: r[j].0 + 1,
                        };
                        best = Some((len, apart, at));
                    }
                    break;
                }
            }
        }
        previous = current;
    }
    best.map(|(_, _, anchor)| anchor)
}

/// Joins the lines that overlapping strips read near each seam. `reads[i]` are
/// the lines of `strips[i]`. Each strip may overlap only its neighbors. Lines
/// that reach into no overlap pass through unchanged. The result always runs
/// top to bottom, then left to right. Don't call this for a one-strip
/// picture, which should keep Vision's order.
pub fn stitch(strips: &[Strip], reads: Vec<Vec<Line>>, rules: &Rules) -> Vec<Line> {
    assert_eq!(strips.len(), reads.len(), "one read per strip");
    let mut per_strip = parts(strips, reads, rules).into_iter();
    let Some(mut done) = per_strip.next() else {
        return Vec::new();
    };
    for (index, right) in per_strip.enumerate() {
        let overlap = (
            f64::from(strips[index + 1].x),
            f64::from(strips[index].right()),
        );
        done = seam(done, right, overlap, rules);
    }
    let mut lines: Vec<Line> = done.into_iter().map(|part| part.line).collect();
    lines.sort_by(|a, b| {
        a.rect
            .y
            .total_cmp(&b.rect.y)
            .then(a.rect.x.total_cmp(&b.rect.x))
    });
    lines
}

/// One seam. `overlap` is the x range that both strips cover.
fn seam(left: Vec<Part>, right: Vec<Part>, overlap: (f64, f64), rules: &Rules) -> Vec<Part> {
    let touches = |p: &Part| p.line.rect.right() > overlap.0 && p.line.rect.x < overlap.1;
    let (left_in, mut out): (Vec<Part>, Vec<Part>) = left.into_iter().partition(|p| touches(p));
    let (right_in, right_out): (Vec<Part>, Vec<Part>) = right.into_iter().partition(|p| touches(p));
    out.extend(right_out);
    let left_rects: Vec<Rect> = left_in.iter().map(|p| p.line.rect).collect();
    let right_rects: Vec<Rect> = right_in.iter().map(|p| p.line.rect).collect();
    let groups = groups(&left_rects, &right_rects);
    let mut left_slots: Vec<Option<Part>> = left_in.into_iter().map(Some).collect();
    let mut right_slots: Vec<Option<Part>> = right_in.into_iter().map(Some).collect();
    for (l, r) in groups {
        if mixes_rows(&l, &left_rects) || mixes_rows(&r, &right_rects) {
            out.extend(
                l.iter()
                    .map(|&i| left_slots[i].take().expect("one group per line")),
            );
            out.extend(
                r.iter()
                    .map(|&j| right_slots[j].take().expect("one group per line")),
            );
            continue;
        }
        let l_side = Side::left(
            l.iter()
                .map(|&i| left_slots[i].take().expect("one group per line"))
                .collect(),
        );
        let r_side = Side::right(
            r.iter()
                .map(|&j| right_slots[j].take().expect("one group per line"))
                .collect(),
        );
        out.extend(resolve(l_side, r_side, rules));
    }
    out.extend(left_slots.into_iter().flatten());
    out.extend(right_slots.into_iter().flatten());
    out
}

/// True when two lines of one side are not on one row. That means links
/// joined stacked rows. Such a group is not stitched.
fn mixes_rows(side: &[usize], rects: &[Rect]) -> bool {
    side.iter().enumerate().any(|(n, &a)| {
        side[n + 1..]
            .iter()
            .any(|&b| !same_row(&rects[a], &rects[b]))
    })
}

/// Joins, keeps or drops the two sides of a group. Two sides whose heights
/// differ too much are both kept. Otherwise the first rule that applies wins.
fn resolve(left: Side, right: Side, rules: &Rules) -> Vec<Part> {
    let (tall, short) = if left.rect.height >= right.rect.height {
        (left.rect.height, right.rect.height)
    } else {
        (right.rect.height, left.rect.height)
    };
    let similar_height = tall <= short * rules.height_ratio;
    if !similar_height {
        return left.parts.into_iter().chain(right.parts).collect();
    }
    match anchor(&left, &right, rules) {
        Some(found) => {
            let slack = left.char_width().max(right.char_width());
            let spans = |a: &Side, b: &Side| {
                a.rect.x <= b.rect.x + slack && a.rect.right() >= b.rect.right() - slack
            };
            match (spans(&left, &right), spans(&right, &left)) {
                (true, true) => vec![
                    if keeps_left(&left, &right) {
                        left
                    } else {
                        right
                    }
                    .into_part(),
                ],
                (true, false) => vec![left.into_part()],
                (false, true) => vec![right.into_part()],
                (false, false) => vec![join(left, right, found)],
            }
        }
        None => drop_or_keep(left, right),
    }
}

/// The uncut side wins. When neither or both are cut, the side nearer the
/// middle of its own strip wins. A tie goes left.
fn keeps_left(left: &Side, right: &Side) -> bool {
    match (left.cut, right.cut) {
        (false, true) => true,
        (true, false) => false,
        _ => left.off_middle() <= right.off_middle(),
    }
}

/// The left side up to the anchor's end, then the right side after it.
fn join(left: Side, right: Side, at: Anchor) -> Part {
    let text: String = left
        .text
        .chars()
        .take(at.left_end)
        .chain(right.text.chars().skip(at.right_end))
        .collect();
    let rect = left.rect.union(&right.rect);
    let (outer_left, outer_right) = (left.into_part(), right.into_part());
    Part {
        line: Line { text, rect },
        cut_left: outer_left.cut_left,
        cut_right: outer_right.cut_right,
        left_home: outer_left.left_home,
        right_home: outer_right.right_home,
    }
}

/// No anchor. A side is dropped only when more than half of its box lies
/// inside the kept side's box. When both are cut, nothing is dropped.
fn drop_or_keep(left: Side, right: Side) -> Vec<Part> {
    let mostly_inside =
        |a: &Rect, b: &Rect| a.shared_width(b) * a.shared_height(b) > a.width * a.height / 2.0;
    if left.cut && right.cut {
        return left.parts.into_iter().chain(right.parts).collect();
    }
    if keeps_left(&left, &right) {
        if mostly_inside(&right.rect, &left.rect) {
            return vec![left.into_part()];
        }
    } else if mostly_inside(&left.rect, &right.rect) {
        return vec![right.into_part()];
    }
    left.parts.into_iter().chain(right.parts).collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const RULES: Rules = Rules {
        cut_margin: 4.0,
        shortest_run: 6,
        position_tolerance: 3.0,
        height_ratio: 2.0,
    };
    pub(crate) const LEFT: Strip = Strip { x: 0, width: 1900 };
    pub(crate) const RIGHT: Strip = Strip {
        x: 1540,
        width: 1900,
    };

    pub(crate) fn line(text: &str, x: f64, y: f64, width: f64) -> Line {
        Line {
            text: text.into(),
            rect: Rect {
                x,
                y,
                width,
                height: 14.0,
            },
        }
    }

    #[test]
    fn a_line_at_an_inner_edge_is_cut_and_one_at_the_picture_edge_is_not() {
        let strips = [LEFT, RIGHT];
        let reads = vec![
            vec![line("a", 0.0, 0.0, 100.0), line("b", 1800.0, 0.0, 98.0)],
            vec![line("c", 1542.0, 0.0, 100.0), line("d", 3300.0, 0.0, 140.0)],
        ];
        let parts = parts(&strips, reads, &RULES);
        let flags = |p: &Part| (p.cut_left, p.cut_right);
        assert_eq!(
            parts[0].iter().map(flags).collect::<Vec<_>>(),
            [(false, false), (false, true)]
        );
        assert_eq!(
            parts[1].iter().map(flags).collect::<Vec<_>>(),
            [(true, false), (false, false)]
        );
    }

    #[test]
    fn rows_need_more_than_half_the_shorter_height_in_common() {
        let a = Rect {
            x: 0.0,
            y: 0.0,
            width: 10.0,
            height: 14.0,
        };
        assert!(same_row(&a, &Rect { y: 6.0, ..a }));
        assert!(!same_row(&a, &Rect { y: 7.0, ..a }));
        let tall = Rect {
            y: -20.0,
            height: 40.0,
            ..a
        };
        assert!(same_row(&a, &tall));
    }

    #[test]
    fn rows_do_not_chain_through_a_middle_line() {
        let a = Rect {
            x: 0.0,
            y: 0.0,
            width: 10.0,
            height: 14.0,
        };
        let b = Rect { y: 6.0, ..a };
        let c = Rect { y: 12.0, ..a };
        assert!(same_row(&a, &b) && same_row(&b, &c));
        assert!(!same_row(&a, &c));
    }

    #[test]
    fn groups_link_lines_of_different_strips_on_one_row_that_share_width() {
        let left = [
            line("one", 1500.0, 0.0, 300.0),
            line("two", 1600.0, 40.0, 300.0),
        ];
        let right = [
            line("one", 1600.0, 0.0, 200.0),
            line("x", 2000.0, 0.0, 50.0),
            line("two", 1620.0, 40.0, 100.0),
            line("two b", 1750.0, 40.0, 100.0),
        ];
        let groups = groups(
            &left.iter().map(|l| l.rect).collect::<Vec<_>>(),
            &right.iter().map(|l| l.rect).collect::<Vec<_>>(),
        );
        assert_eq!(groups, [(vec![0], vec![0]), (vec![1], vec![2, 3])]);
    }

    #[test]
    fn a_side_joins_its_lines_left_to_right_with_one_space() {
        let pieces = vec![
            Part::new(line("market", 1750.0, 0.0, 100.0), RIGHT, false, false),
            Part::new(line("den simple", 1600.0, 0.0, 140.0), RIGHT, true, false),
        ];
        let side = Side::right(pieces);
        assert_eq!(side.text, "den simple market");
        assert_eq!(
            side.rect,
            Rect {
                x: 1600.0,
                y: 0.0,
                width: 250.0,
                height: 14.0
            }
        );
        assert!(side.cut);
        assert_eq!(side.home, RIGHT);
    }

    /// A side from one line whose characters are 40 px wide.
    fn side_at(text: &str, x: f64, home: Strip, cut_facing: bool, left_of_seam: bool) -> Side {
        let width = 40.0 * text.chars().count() as f64;
        let part = if left_of_seam {
            Part::new(line(text, x, 0.0, width), home, false, cut_facing)
        } else {
            Part::new(line(text, x, 0.0, width), home, cut_facing, false)
        };
        if left_of_seam {
            Side::left(vec![part])
        } else {
            Side::right(vec![part])
        }
    }

    fn joined(l: &Side, r: &Side, a: Anchor) -> String {
        let left: String = l.text.chars().take(a.left_end).collect();
        let right: String = r.text.chars().skip(a.right_end).collect();
        left + &right
    }

    #[test]
    fn a_garbled_cut_end_falls_outside_the_anchor() {
        let l = side_at("garden simr", 1500.0, LEFT, true, true);
        let r = side_at("den simple market", 1620.0, RIGHT, false, false);
        let a = anchor(&l, &r, &RULES).unwrap();
        assert_eq!(joined(&l, &r, a), "garden simple market");
    }

    #[test]
    fn one_differing_character_in_the_overlap_leaves_a_shorter_anchor() {
        let l = side_at("total 1ength of the list", 1000.0, LEFT, true, true);
        let r = side_at("al length of the list ends", 1160.0, RIGHT, false, false);
        let a = anchor(&l, &r, &RULES).unwrap();
        assert_eq!(joined(&l, &r, a), "total 1ength of the list ends");
    }

    #[test]
    fn two_differing_characters_still_leave_an_anchor() {
        let l = side_at("read 0nly the f1rst column", 1000.0, LEFT, true, true);
        let r = side_at("ad only the first column now", 1080.0, RIGHT, false, false);
        let a = anchor(&l, &r, &RULES).unwrap();
        assert_eq!(joined(&l, &r, a), "read 0nly the f1rst column now");
    }

    #[test]
    fn a_repeated_word_in_the_wrong_place_is_not_an_anchor() {
        // The left side has "status" twice. The first copy matches 7
        // characters, "statusf", but sits in the wrong place. The second copy
        // matches 6 in the right place.
        let l = side_at("status fine status", 1000.0, LEFT, true, true);
        let r = side_at("status failed", 1480.0, RIGHT, false, false);
        let a = anchor(&l, &r, &RULES).unwrap();
        assert_eq!(a.left_end, 18);
        assert_eq!(joined(&l, &r, a), "status fine status failed");
    }

    #[test]
    fn a_shorter_run_in_the_right_place_is_an_anchor_when_the_whole_run_is_not() {
        // The full match starts 70 px apart, beyond the 60 px tolerance. Its
        // suffix from the third character starts 59 px apart.
        let text = "abcdefghijklmnopqrst";
        let l = Side::left(vec![Part::new(
            line(text, 1610.0, 0.0, 290.0),
            LEFT,
            false,
            true,
        )]);
        let r = Side::right(vec![Part::new(
            line(text, 1540.0, 0.0, 400.0),
            RIGHT,
            true,
            false,
        )]);
        let a = anchor(&l, &r, &RULES).unwrap();
        assert_eq!((a.left_end, a.right_end), (20, 20));
    }

    #[test]
    fn no_anchor_shorter_than_the_shortest_run() {
        let l = side_at("abc defg", 1000.0, LEFT, true, true);
        let r = side_at("defgh xyz", 1160.0, RIGHT, false, false);
        assert!(anchor(&l, &r, &RULES).is_none());
    }

    #[test]
    fn whitespace_is_ignored_when_matching() {
        // With the spaces kept, the longest shared run is 3 characters.
        let l = side_at("ab cdef", 1000.0, LEFT, false, true);
        let r = side_at("abc def", 1000.0, RIGHT, false, false);
        let a = anchor(&l, &r, &RULES).unwrap();
        assert_eq!((a.left_end, a.right_end), (7, 7));
    }

    #[test]
    fn a_shortest_run_of_zero_does_not_index_past_the_end() {
        let l = side_at("ab", 1000.0, LEFT, false, true);
        let r = side_at("xb", 3000.0, RIGHT, false, false);
        let rules = Rules {
            shortest_run: 0,
            ..RULES
        };
        assert!(anchor(&l, &r, &rules).is_none());
    }

    #[test]
    fn of_two_equal_runs_the_one_in_the_closer_place_wins() {
        // The right side's eight zeros are the left side's last eight. A run
        // one zero earlier is just as long and is found first. It is 40 px
        // off, which is still within the tolerance.
        let l = side_at("total 1000000000", 1000.0, LEFT, true, true);
        let r = side_at("00000000 due", 1320.0, RIGHT, false, false);
        let a = anchor(&l, &r, &RULES).unwrap();
        assert_eq!(joined(&l, &r, a), "total 1000000000 due");
    }

    #[test]
    fn a_shift_under_half_a_character_keeps_the_closer_run() {
        let l = side_at("total 1000000000", 1000.0, LEFT, true, true);
        let r = side_at("00000000 due", 1335.0, RIGHT, false, false);
        let a = anchor(&l, &r, &RULES).unwrap();
        assert_eq!(joined(&l, &r, a), "total 1000000000 due");
    }

    #[test]
    fn a_box_with_no_place_gives_no_anchor() {
        let l = side_at("abcdefgh", f64::NAN, LEFT, true, true);
        let r = side_at("abcdefgh", 1000.0, RIGHT, false, false);
        assert!(anchor(&l, &r, &RULES).is_none());
    }

    fn texts(lines: &[Line]) -> Vec<&str> {
        lines.iter().map(|l| l.text.as_str()).collect()
    }

    fn two(left: Vec<Line>, right: Vec<Line>) -> Vec<Line> {
        stitch(&[LEFT, RIGHT], vec![left, right], &RULES)
    }

    #[test]
    fn a_line_read_whole_by_one_strip_and_cut_by_the_other_is_stored_once() {
        // 40 px a character from x 1560. The left strip ends at 1900.
        let whole = line("the quick brown fox jumps", 1560.0, 0.0, 1000.0);
        let cut = line("the quic", 1560.0, 0.0, 340.0);
        assert_eq!(
            texts(&two(vec![cut], vec![whole])),
            ["the quick brown fox jumps"]
        );
    }

    #[test]
    fn slightly_different_boxes_from_two_reads_give_one_line() {
        // The strips' middles are at x 950 and 2490. Below about x 1659 the
        // left read is nearer its middle, and above it the right read is.
        for (x, kept_x) in [(1650.0, 1650.0), (1700.0, 1702.0)] {
            let a = line("both strips read this", x, 0.0, 120.0);
            let b = line("both strips read this", x + 2.0, 1.0, 119.0);
            let stitched = two(vec![a], vec![b]);
            assert_eq!(stitched.len(), 1, "at {x}");
            assert_eq!(stitched[0].rect.x, kept_x, "at {x}");
        }
    }

    #[test]
    fn the_same_text_split_into_words_differently_is_stored_once() {
        let a = line("run build123 now", 1600.0, 0.0, 160.0);
        let b = line("run build 123 now", 1600.0, 0.0, 160.0);
        assert_eq!(two(vec![a], vec![b]).len(), 1);
    }

    #[test]
    fn a_row_with_the_same_word_twice_keeps_both() {
        let l = line("status fine status", 1180.0, 0.0, 720.0);
        let r = line("status failed", 1660.0, 0.0, 520.0);
        assert_eq!(texts(&two(vec![l], vec![r])), ["status fine status failed"]);
    }

    #[test]
    fn a_line_that_only_one_strip_read_is_kept() {
        let only = line("only the left strip saw this", 1600.0, 0.0, 200.0);
        assert_eq!(
            texts(&two(vec![only], vec![])),
            ["only the left strip saw this"]
        );
    }

    #[test]
    fn a_string_without_spaces_cut_by_both_strips_joins_on_matching_ends() {
        // The whole path starts at x 1400, at 10 px a character. The left strip
        // ends at 1900 and the right one starts at 1540.
        let l = line(
            "/Users/me/Projects/chronicle/src/pipeline/ocr_back",
            1400.0,
            0.0,
            500.0,
        );
        let r = line(
            "ects/chronicle/src/pipeline/ocr_backfill.rs",
            1540.0,
            0.0,
            430.0,
        );
        let stitched = two(vec![l], vec![r]);
        assert_eq!(
            texts(&stitched),
            ["/Users/me/Projects/chronicle/src/pipeline/ocr_backfill.rs"]
        );
    }

    #[test]
    fn a_string_without_spaces_cut_by_both_strips_with_no_match_keeps_both() {
        let l = line("a1b2c3d4e5f6a7b8c9d0e1f2", 1500.0, 0.0, 400.0);
        let r = line("zz99yy88xx77ww66", 1544.0, 0.0, 380.0);
        assert_eq!(two(vec![l], vec![r]).len(), 2);
    }

    #[test]
    fn a_garbled_cut_end_on_one_side_joins() {
        let l = line("garden simr", 1460.0, 0.0, 440.0);
        let r = line("den simple market", 1580.0, 0.0, 680.0);
        assert_eq!(texts(&two(vec![l], vec![r])), ["garden simple market"]);
    }

    #[test]
    fn garbled_cut_ends_on_both_sides_join() {
        // 20 px a character from x 1440. Each strip garbles its cut end.
        let l = line("the river bank was wid3", 1440.0, 0.0, 460.0);
        let r = line("xver bank was wide and slow", 1540.0, 0.0, 540.0);
        assert_eq!(
            texts(&two(vec![l], vec![r])),
            ["the river bank was wide and slow"]
        );
    }

    #[test]
    fn two_different_texts_that_barely_share_width_are_both_kept() {
        let a = line("left column ends here", 1600.0, 0.0, 280.0);
        let b = line("right column starts", 1875.0, 0.0, 300.0);
        assert_eq!(two(vec![a], vec![b]).len(), 2);
    }

    #[test]
    fn a_side_that_runs_on_past_the_kept_side_is_not_dropped() {
        // The right side is nearer its strip's middle. It would be kept. The left
        // side starts well left of the right side's box. It is not dropped.
        let would_drop = line("abc def ghi", 1560.0, 0.0, 200.0);
        let kept = line("xyz uvw rst opq lmn", 1700.0, 0.0, 800.0);
        assert_eq!(two(vec![would_drop], vec![kept]).len(), 2);
    }

    #[test]
    fn one_line_against_two_pieces_of_it_is_stored_once() {
        let whole = line("one line read whole here", 1500.0, 0.0, 400.0);
        let a = line("one line", 1542.0, 0.0, 130.0);
        let b = line("read whole here", 1690.0, 0.0, 210.0);
        let stitched = two(vec![whole], vec![a, b]);
        assert_eq!(texts(&stitched), ["one line read whole here"]);
    }

    #[test]
    fn two_columns_on_one_row_stay_apart() {
        // The gap between the columns lies inside the overlap.
        let a = line("first column", 1500.0, 0.0, 200.0);
        let b = line("second column", 1760.0, 0.0, 200.0);
        assert_eq!(
            texts(&two(vec![a], vec![b])),
            ["first column", "second column"]
        );
    }

    #[test]
    fn with_no_anchor_a_cut_side_inside_an_uncut_one_is_dropped() {
        // The cut side is nearer its strip's middle. Only the cut rule
        // keeps the uncut side.
        let uncut = line("qqqqqqqq", 1540.0, 0.0, 354.0);
        let cut = line("zzzz", 1542.0, 0.0, 400.0);
        assert_eq!(texts(&two(vec![uncut], vec![cut])), ["qqqqqqqq"]);
    }

    #[test]
    fn when_both_sides_span_each_other_the_uncut_one_is_kept() {
        // The cut side is nearer its strip's middle. Only the cut rule
        // keeps the uncut side.
        let uncut = line("same text here", 1542.0, 0.0, 350.0);
        let cut = line("same text herx", 1542.0, 0.0, 370.0);
        assert_eq!(texts(&two(vec![uncut], vec![cut])), ["same text here"]);
    }

    #[test]
    fn rows_with_mixed_text_sizes_are_not_merged() {
        let big = Line {
            text: "Heading".into(),
            rect: Rect {
                x: 1600.0,
                y: 0.0,
                width: 200.0,
                height: 40.0,
            },
        };
        let small = Line {
            text: "small text below".into(),
            rect: Rect {
                x: 1600.0,
                y: 36.0,
                width: 200.0,
                height: 12.0,
            },
        };
        assert_eq!(two(vec![big], vec![small]).len(), 2);
    }

    #[test]
    fn a_tall_box_over_two_stacked_rows_is_left_unstitched() {
        let tall = Line {
            text: "row one row two".into(),
            rect: Rect {
                x: 1600.0,
                y: 0.0,
                width: 250.0,
                height: 30.0,
            },
        };
        let one = line("row one", 1600.0, 0.0, 120.0);
        let two_ = line("row two", 1600.0, 16.0, 120.0);
        let stitched = two(vec![tall.clone()], vec![one.clone(), two_.clone()]);
        assert_eq!(stitched.len(), 3);
        for l in [&tall, &one, &two_] {
            assert!(stitched.contains(l), "{l:?} kept unchanged");
        }
    }

    #[test]
    fn lines_away_from_the_overlap_pass_through_unchanged() {
        let a = line("left only", 100.0, 0.0, 200.0);
        let b = line("right only", 3000.0, 20.0, 200.0);
        assert_eq!(two(vec![a.clone()], vec![b.clone()]), [a, b]);
    }

    #[test]
    fn lines_come_out_top_to_bottom_then_left_to_right() {
        let a = line("second row", 100.0, 40.0, 200.0);
        let b = line("first row right", 3000.0, 0.0, 200.0);
        let c = line("first row left", 100.0, 0.0, 200.0);
        assert_eq!(
            texts(&two(vec![a, c], vec![b])),
            ["first row left", "first row right", "second row"]
        );
    }

    #[test]
    fn three_strips_stitch_a_line_across_both_seams() {
        let strips = crate::strips::plan(
            3440,
            crate::strips::Layout {
                limit: 1720,
                overlap: 360,
            },
        );
        let text = "this long line runs across all three strips of the wide screenshot and keeps going until it reaches the right edge";
        let count = text.chars().count();
        let per_char = 3400.0 / count as f64;
        // Each strip reads the characters that lie wholly inside it. A box cut at an inner
        // edge ends at the strip edge, like Vision's.
        let slice = |from: f64, to: f64| {
            let a = ((from - 20.0) / per_char).ceil().max(0.0) as usize;
            let b = (((to - 20.0) / per_char).floor() as usize).min(count);
            let t: String = text.chars().skip(a).take(b - a).collect();
            let x = if from > 0.0 { from } else { 20.0 };
            let right = if to < 3440.0 {
                to
            } else {
                20.0 + count as f64 * per_char
            };
            line(&t, x, 0.0, right - x)
        };
        let edges: Vec<(f64, f64)> = strips
            .iter()
            .map(|s| (f64::from(s.x), f64::from(s.right())))
            .collect();
        let reads = edges
            .iter()
            .map(|&(from, to)| vec![slice(from, to)])
            .collect();
        let stitched = stitch(&strips, reads, &RULES);
        assert_eq!(texts(&stitched), [text]);
    }

    #[test]
    fn a_joined_line_keeps_its_right_end_flags_at_the_next_seam() {
        // 30 px a character from x 20, so the line ends at x 2360. That is
        // inside the second overlap, and the middle strip reads its end
        // whole. The third strip reads only a garbled piece, cut at its left
        // edge. With no anchor, the uncut joined line is kept and the piece
        // inside it is dropped.
        let strips = crate::strips::plan(
            3440,
            crate::strips::Layout {
                limit: 1720,
                overlap: 360,
            },
        );
        let text = "this line runs across the first strip and the middle one and stops in the next";
        let per_char = 30.0;
        let end = 20.0 + text.chars().count() as f64 * per_char;
        let slice = |from: f64, to: f64| {
            let a = ((from - 20.0) / per_char).ceil().max(0.0) as usize;
            let b = ((to - 20.0) / per_char).floor() as usize;
            let t: String = text.chars().skip(a).take(b - a).collect();
            let x = from.max(20.0);
            line(&t, x, 0.0, to.min(end) - x)
        };
        let (first, middle, last) = (strips[0], strips[1], strips[2]);
        let first_read = slice(0.0, f64::from(first.right()));
        let middle_read = slice(f64::from(middle.x), f64::from(middle.right()));
        let piece = line("zzzz", f64::from(last.x), 0.0, 100.0);
        let reads = vec![vec![first_read], vec![middle_read], vec![piece]];
        let stitched = stitch(&strips, reads, &RULES);
        assert_eq!(texts(&stitched), [text]);
    }

    #[test]
    fn a_short_line_under_a_much_taller_one_is_not_dropped() {
        // The two boxes share 7 px of height. That is more than half of 12,
        // so they are on one row. The heading is more than twice as tall, so
        // it is not a second reading of the small line.
        let heading = Line {
            text: "Heading".into(),
            rect: Rect {
                x: 1600.0,
                y: 0.0,
                width: 200.0,
                height: 40.0,
            },
        };
        let small = Line {
            text: "small text below".into(),
            rect: Rect {
                x: 1600.0,
                y: 33.0,
                width: 200.0,
                height: 12.0,
            },
        };
        assert_eq!(
            texts(&two(vec![heading], vec![small])),
            ["Heading", "small text below"]
        );
    }

    #[test]
    fn a_heading_over_a_smaller_line_that_starts_the_same_is_not_merged() {
        // Both start with the same word at x 1600, so the two sides have an
        // anchor. The heading is more than twice as tall, so it is not a
        // second reading of the smaller line.
        let heading = Line {
            text: "Settings".into(),
            rect: Rect {
                x: 1600.0,
                y: 0.0,
                width: 160.0,
                height: 40.0,
            },
        };
        let small = Line {
            text: "Settings for this display".into(),
            rect: Rect {
                x: 1600.0,
                y: 30.0,
                width: 200.0,
                height: 12.0,
            },
        };
        assert_eq!(
            texts(&two(vec![heading], vec![small])),
            ["Settings", "Settings for this display"]
        );
    }

    #[test]
    fn two_reads_of_one_line_with_slightly_different_heights_join() {
        let l = line("the river bank was wid3", 1440.0, 0.0, 460.0);
        let mut r = line("xver bank was wide and slow", 1540.0, 0.0, 540.0);
        r.rect.height = 17.0;
        assert_eq!(
            texts(&two(vec![l], vec![r])),
            ["the river bank was wide and slow"]
        );
    }

    #[test]
    fn a_heading_read_by_the_right_strip_is_not_merged_either() {
        let small = Line {
            text: "Settings for this display".into(),
            rect: Rect {
                x: 1600.0,
                y: 30.0,
                width: 200.0,
                height: 12.0,
            },
        };
        let heading = Line {
            text: "Settings".into(),
            rect: Rect {
                x: 1600.0,
                y: 0.0,
                width: 160.0,
                height: 40.0,
            },
        };
        assert_eq!(
            texts(&two(vec![small], vec![heading])),
            ["Settings", "Settings for this display"]
        );
    }
}
