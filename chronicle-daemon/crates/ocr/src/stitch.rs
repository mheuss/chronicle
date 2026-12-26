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
}
