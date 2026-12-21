//! Fragmentation (CSS Fragmentation 3): splitting laid-out flow content over a sequence of
//! fragmentainers (columns, pages), shared by multi-column layout and pagination.
//!
//! Content is laid out once, unbroken, at the fragmentainers' inline size; this module then
//! cuts the resulting fragments along the block axis:
//!
//! 1. [`break_points`] collects the class A break opportunities (§4.1): the block-start edge
//!    of every in-flow sibling, descending into boxes that may break inside (not scroll
//!    containers, line boxes or other monolithic content, §4.4). Line boxes are siblings of
//!    blocks here, so breaks between lines are among them.
//! 2. [`plan`] picks, for each fragmentainer in turn, the last break point that fits in its
//!    block size (§4.4 "the break that fits"). When none fits, the content at the
//!    fragmentainer's start is monolithic or unbreakable: it is placed whole and overflows,
//!    and the fragmentainer ends at the next break point.
//! 3. [`cut`] gives the content of one fragmentainer: fragments inside it are reused whole;
//!    boxes that straddle its edges are sliced (`box-decoration-break: slice`): the piece
//!    keeps its children inside the range, is clipped to it, and loses the border and padding
//!    on the cut edges. Monolithic fragments go whole to the fragmentainer holding their start.
//!
//! Positions are block-axis offsets (`y`) in the coordinates the content was laid out in.
//! Flow groups are looked through. Not modelled: `break-before` / `-after` / `-inside`,
//! orphans and widows, margin truncation at breaks, and relayout of content whose size
//! depends on the fragmentainer (percentages of its block size).

use std::sync::Arc;

use crate::fragment::{Child, Fragment, FragmentKind};
use crate::geom::{Point, Sides};

const EPSILON: f32 = 0.01;

/// A block-axis range of the content that one fragmentainer holds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Slice {
    /// Where the fragmentainer's content starts.
    pub start: f32,
    /// Where it ends (the next fragmentainer's start).
    pub end: f32,
}

impl Slice {
    /// The block size of the content it holds.
    #[must_use]
    pub fn height(&self) -> f32 {
        self.end - self.start
    }
}

/// Whether content may break inside the fragment (CSS Fragmentation 3 §4.4: scroll
/// containers, line boxes and leaves are monolithic).
const fn breakable(fragment: &Fragment) -> bool {
    matches!(fragment.kind, FragmentKind::Box)
        && !fragment.flags.scroll_container
        && !fragment.children.is_empty()
}

/// The children of a fragment with groups looked through, as offsets from the fragment.
fn children(fragment: &Fragment) -> impl Iterator<Item = (Point, &Arc<Fragment>)> {
    fragment.children.iter().flat_map(|child| {
        let grouped = child.fragment.is_group();
        let inner: Box<dyn Iterator<Item = (Point, &Arc<Fragment>)>> = if grouped {
            Box::new(
                child
                    .fragment
                    .children
                    .iter()
                    .map(move |c| (child.offset + c.offset, &c.fragment)),
            )
        } else {
            Box::new(std::iter::once((child.offset, &child.fragment)))
        };
        inner
    })
}

/// The class A break points among `items` (fragments at block offsets) and, inside each
/// breakable one, among its in-flow children, sorted.
#[must_use]
pub fn break_points(items: &[(Point, Arc<Fragment>)]) -> Vec<f32> {
    fn visit(fragment: &Fragment, y: f32, out: &mut Vec<f32>) {
        if !breakable(fragment) {
            return;
        }
        for (offset, child) in children(fragment) {
            if child.flags.out_of_flow || child.flags.float || child.flags.marker {
                continue;
            }
            let top = y + offset.y;
            out.push(top);
            visit(child, top, out);
        }
    }
    let mut out = Vec::new();
    for (origin, fragment) in items {
        out.push(origin.y);
        visit(fragment, origin.y, &mut out);
    }
    out.sort_by(f32::total_cmp);
    out.dedup_by(|a, b| (*a - *b).abs() < EPSILON);
    out
}

/// The block-end edge of `items`, overflow and bottom margins included.
#[must_use]
pub fn content_end(items: &[(Point, Arc<Fragment>)]) -> f32 {
    items
        .iter()
        .map(|(origin, f)| {
            (origin.y + f.size.height + f.margin.bottom.max(0.0))
                .max(origin.y + f.overflow.bottom())
        })
        .fold(0.0, f32::max)
}

/// Splits content from `start` to `end` at `points` into fragmentainers.
///
/// `height` gives each fragmentainer's block size (by index); each ends at the last break
/// point that fits. Returns one slice per fragmentainer used (at least one).
pub fn plan(
    points: &[f32],
    start: f32,
    end: f32,
    mut height: impl FnMut(usize) -> f32,
) -> Vec<Slice> {
    let mut slices = Vec::new();
    let mut from = start;
    loop {
        let limit = from + height(slices.len()).max(0.0);
        if end <= limit + EPSILON {
            slices.push(Slice {
                start: from,
                end: end.max(from),
            });
            return slices;
        }
        let fits = points
            .iter()
            .rev()
            .find(|&&p| p > from + EPSILON && p <= limit + EPSILON);
        // Nothing breaks before the limit: the content at the start overflows whole.
        let to = fits
            .or_else(|| points.iter().find(|&&p| p > from + EPSILON))
            .copied()
            .unwrap_or(end);
        slices.push(Slice {
            start: from,
            end: to,
        });
        if to >= end - EPSILON {
            return slices;
        }
        from = to;
    }
}

/// The content of `items` that one fragmentainer holds, positioned from its start.
#[must_use]
pub fn cut(items: &[(Point, Arc<Fragment>)], slice: Slice) -> Vec<(Point, Arc<Fragment>)> {
    items
        .iter()
        .filter_map(|(origin, fragment)| piece(fragment, *origin, slice))
        .map(|(origin, fragment)| (Point::new(origin.x, origin.y - slice.start), fragment))
        .collect()
}

/// The part of `fragment` at `origin` inside `slice`, at its position in the content.
fn piece(fragment: &Arc<Fragment>, origin: Point, slice: Slice) -> Option<(Point, Arc<Fragment>)> {
    let top = origin.y;
    let bottom = top + fragment.size.height;
    let reach_top = top + fragment.overflow.y.min(0.0);
    let reach_bottom = top + fragment.overflow.bottom().max(fragment.size.height);
    let starts_here = top >= slice.start - EPSILON && top < slice.end - EPSILON;
    if starts_here && reach_bottom <= slice.end + EPSILON && reach_top >= slice.start - EPSILON {
        return Some((origin, Arc::clone(fragment)));
    }
    if !breakable(fragment) {
        // Monolithic: whole, in the fragmentainer that holds its start.
        return starts_here.then(|| (origin, Arc::clone(fragment)));
    }
    if reach_bottom <= slice.start + EPSILON || reach_top >= slice.end - EPSILON {
        return None;
    }
    let piece_top = top.clamp(slice.start, slice.end);
    let piece_bottom = bottom.clamp(piece_top, slice.end);
    let mut out = Fragment::clone(fragment);
    out.size.height = piece_bottom - piece_top;
    let cut_top = top < slice.start - EPSILON;
    let cut_bottom = bottom > slice.end + EPSILON;
    out.border = trim(fragment.border, cut_top, cut_bottom);
    out.padding = trim(fragment.padding, cut_top, cut_bottom);
    if cut_top {
        out.margin.top = 0.0;
    }
    if cut_bottom {
        out.margin.bottom = 0.0;
    }
    out.children = children(fragment)
        .filter_map(|(offset, child)| {
            let at = Point::new(offset.x, top + offset.y);
            piece(child, at, slice).map(|(at, fragment)| Child {
                offset: Point::new(at.x, at.y - piece_top),
                fragment,
            })
        })
        .collect();
    out.compute_overflow();
    Some((Point::new(origin.x, piece_top), Arc::new(out)))
}

/// `sides` without the block-start / -end edges that a break cut off.
const fn trim(mut sides: Sides, top: bool, bottom: bool) -> Sides {
    if top {
        sides.top = 0.0;
    }
    if bottom {
        sides.bottom = 0.0;
    }
    sides
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geom::Size;

    fn boxed(height: f32, kids: Vec<(f32, Arc<Fragment>)>) -> Arc<Fragment> {
        let mut f = Fragment::new(FragmentKind::Box, Size::new(100.0, height));
        f.children = kids
            .into_iter()
            .map(|(y, fragment)| Child {
                offset: Point::new(0.0, y),
                fragment,
            })
            .collect();
        f.compute_overflow();
        Arc::new(f)
    }

    fn line(height: f32) -> Arc<Fragment> {
        Arc::new(Fragment::new(
            FragmentKind::Line { baseline: 8.0 },
            Size::new(100.0, height),
        ))
    }

    #[test]
    fn a_tall_block_breaks_between_its_lines() {
        // A block of five 10px lines with 5px top padding, in 22px fragmentainers.
        let mut block = Fragment::clone(&boxed(
            55.0,
            [5.0, 15.0, 25.0, 35.0, 45.0]
                .into_iter()
                .map(|y| (y, line(10.0)))
                .collect(),
        ));
        block.padding.top = 5.0;
        let items = vec![(Point::ZERO, Arc::new(block))];
        let points = break_points(&items);
        assert_eq!(points, vec![0.0, 5.0, 15.0, 25.0, 35.0, 45.0]);
        let slices = plan(&points, 0.0, content_end(&items), |_| 22.0);
        assert_eq!(
            slices,
            vec![
                Slice {
                    start: 0.0,
                    end: 15.0
                },
                Slice {
                    start: 15.0,
                    end: 35.0
                },
                Slice {
                    start: 35.0,
                    end: 55.0
                },
            ]
        );
        let first = cut(&items, slices[0]);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].1.size.height, 15.0);
        assert_eq!(first[0].1.children.len(), 1);
        let second = cut(&items, slices[1]);
        let piece = &second[0].1;
        assert_eq!(second[0].0, Point::ZERO);
        assert_eq!(piece.size.height, 20.0);
        assert_eq!(piece.padding.top, 0.0, "the break cut the top padding off");
        assert_eq!(
            piece
                .children
                .iter()
                .map(|c| c.offset.y)
                .collect::<Vec<_>>(),
            vec![0.0, 10.0]
        );
    }

    #[test]
    fn monolithic_content_overflows_whole() {
        // A 30px line in 20px fragmentainers: placed whole, overflowing the first one.
        let items = vec![
            (Point::ZERO, line(30.0)),
            (Point::new(0.0, 30.0), line(10.0)),
        ];
        let points = break_points(&items);
        let slices = plan(&points, 0.0, content_end(&items), |_| 20.0);
        assert_eq!(
            slices,
            vec![
                Slice {
                    start: 0.0,
                    end: 30.0
                },
                Slice {
                    start: 30.0,
                    end: 40.0
                },
            ]
        );
        assert_eq!(cut(&items, slices[0]).len(), 1);
        assert_eq!(cut(&items, slices[1]).len(), 1);
    }
}
