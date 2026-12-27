#![expect(dead_code, reason = "no seam rule calls these yet")]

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

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const RULES: Rules = Rules {
        cut_margin: 4.0,
        shortest_run: 6,
        position_tolerance: 3.0,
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
}
