//! Splits a wide picture into overlapping full-height strips (CHR-253).

/// How wide a strip may be, and how far neighbors overlap, in pixels. The
/// stitcher needs each strip to overlap only its neighbors, so no strip may
/// reach the one after next. `plan` doesn't check that, so each layout in use
/// is tested for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    pub limit: u32,
    pub overlap: u32,
}

/// One full-height strip, in picture pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Strip {
    pub x: u32,
    pub width: u32,
}

impl Strip {
    pub fn right(&self) -> u32 {
        self.x + self.width
    }
}

/// The fewest strips no wider than `layout.limit` that cover `width`. All have
/// one width. Each overlaps the next by at least `layout.overlap`. A picture
/// no wider than the limit is one strip. An overlap of the limit or more makes
/// one strip too.
pub fn plan(width: u32, layout: Layout) -> Vec<Strip> {
    if width <= layout.limit || layout.overlap >= layout.limit {
        return vec![Strip { x: 0, width }];
    }
    let step = layout.limit - layout.overlap;
    let count = (width - layout.overlap).div_ceil(step);
    let strip_width = (width + (count - 1) * layout.overlap).div_ceil(count);
    let stride = strip_width - layout.overlap;
    (0..count)
        .map(|i| Strip {
            x: (i * stride).min(width - strip_width),
            width: strip_width,
        })
        .collect()
}

/// Strip `index`'s left and right edges that face a neighbor.
pub fn inner_edges(strips: &[Strip], index: usize) -> (Option<u32>, Option<u32>) {
    let strip = strips[index];
    let left = (index > 0).then_some(strip.x);
    let right = (index + 1 < strips.len()).then_some(strip.right());
    (left, right)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TWO: Layout = Layout {
        limit: 1900,
        overlap: 360,
    };
    const THREE: Layout = Layout {
        limit: 1720,
        overlap: 360,
    };

    #[test]
    fn a_picture_no_wider_than_the_limit_is_one_strip() {
        assert_eq!(plan(1900, TWO), [Strip { x: 0, width: 1900 }]);
        assert_eq!(plan(1512, TWO), [Strip { x: 0, width: 1512 }]);
    }

    #[test]
    fn a_wide_picture_gets_the_fewest_strips_within_the_limit() {
        assert_eq!(
            plan(3440, TWO),
            [
                Strip { x: 0, width: 1900 },
                Strip {
                    x: 1540,
                    width: 1900
                }
            ]
        );
        assert_eq!(plan(3440, THREE).len(), 3);
    }

    #[test]
    fn strips_cover_the_picture_and_overlap_by_at_least_the_overlap() {
        for (width, layout) in [(3440, TWO), (3440, THREE), (2560, THREE), (5120, TWO)] {
            let strips = plan(width, layout);
            assert_eq!(strips[0].x, 0);
            assert_eq!(strips.last().unwrap().right(), width);
            for s in &strips {
                assert!(s.width <= layout.limit, "{s:?} wider than {layout:?}");
            }
            for pair in strips.windows(2) {
                assert!(pair[0].right() >= pair[1].x + layout.overlap, "{pair:?}");
            }
        }
    }

    #[test]
    fn inner_edges_are_the_edges_shared_with_a_neighbor() {
        let strips = plan(3440, THREE);
        assert_eq!(inner_edges(&strips, 0), (None, Some(strips[0].right())));
        assert_eq!(
            inner_edges(&strips, 1),
            (Some(strips[1].x), Some(strips[1].right()))
        );
        assert_eq!(inner_edges(&strips, 2), (Some(strips[2].x), None));
    }

    #[test]
    fn the_measured_layouts_overlap_only_neighbors() {
        let layouts = [(1900, 360), (1960, 480), (1720, 360), (1720, 240)];
        for (limit, overlap) in layouts {
            let layout = Layout { limit, overlap };
            for width in [2560, 3440, 5120] {
                let strips = plan(width, layout);
                for trio in strips.windows(3) {
                    assert!(
                        trio[0].right() <= trio[2].x,
                        "{layout:?} at {width}: {trio:?}"
                    );
                }
            }
        }
    }
}
