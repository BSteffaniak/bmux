//! Vertical writing modes (CSS Writing Modes 4): vertical documents and orthogonal flows.
//!
//! Layout runs in a logical frame, where the inline axis is horizontal: each box's physical
//! properties (sizes, margins, padding, borders, insets, overflow, aspect ratio) are mapped
//! to logical ones before layout, and the finished fragments are mapped back to physical
//! coordinates. Logical properties such as alignment, flex direction and grid tracks already
//! follow the writing mode, so they need no mapping. A document lays out in its root's frame;
//! a box whose writing mode is orthogonal to its parent's lays its contents out in a frame
//! of their own (`engine::orthogonal`), mapped into the parent's with [`physical_fragment`]
//! and [`logical_fragment`].

use std::sync::Arc;

use bmux_css::properties::ComputedValues;
use bmux_css::properties::keywords::WritingMode;

use crate::fragment::{Child, Fragment, FragmentKind};
use crate::geom::{Point, Rect, Sides, Size};

/// Which physical side each logical side (top = block start, right = inline end,
/// bottom = block end, left = inline start) maps to, as indices 0 top, 1 right, 2 bottom,
/// 3 left.
const fn logical_to_physical(mode: WritingMode) -> [usize; 4] {
    match mode {
        WritingMode::HorizontalTb => [0, 1, 2, 3],
        WritingMode::VerticalLr => [3, 2, 1, 0],
        WritingMode::VerticalRl | WritingMode::SidewaysRl => [1, 2, 3, 0],
        WritingMode::SidewaysLr => [3, 0, 1, 2],
    }
}

/// Whether boxes of writing modes `a` and `b` lay out in the same logical frame (the same
/// mapping of logical sides to physical ones; `sideways-rl` differs from `vertical-rl` only in
/// how glyphs turn).
#[must_use]
pub const fn same_frame(a: WritingMode, b: WritingMode) -> bool {
    let (a, b) = (logical_to_physical(a), logical_to_physical(b));
    a[0] == b[0] && a[1] == b[1] && a[2] == b[2] && a[3] == b[3]
}

fn pick<T: Clone>(physical: [&T; 4], mode: WritingMode) -> [T; 4] {
    let map = logical_to_physical(mode);
    [
        physical[map[0]].clone(),
        physical[map[1]].clone(),
        physical[map[2]].clone(),
        physical[map[3]].clone(),
    ]
}

/// A style with its physical box properties mapped into the logical frame of `mode`.
#[must_use]
pub fn logical_style(style: &ComputedValues, mode: WritingMode) -> ComputedValues {
    if !mode.is_vertical() {
        return style.clone();
    }
    let mut out = style.clone();
    let r = Arc::make_mut(&mut out.reset);
    let p = &style.reset;
    r.width = p.height.clone();
    r.height = p.width.clone();
    r.min_width = p.min_height.clone();
    r.min_height = p.min_width.clone();
    r.max_width = p.max_height.clone();
    r.max_height = p.max_width.clone();
    r.overflow_x = p.overflow_y;
    r.overflow_y = p.overflow_x;
    r.aspect_ratio.ratio = p.aspect_ratio.ratio.map(|(w, h)| (h, w));
    [r.margin_top, r.margin_right, r.margin_bottom, r.margin_left] = pick(
        [
            &p.margin_top,
            &p.margin_right,
            &p.margin_bottom,
            &p.margin_left,
        ],
        mode,
    );
    [
        r.padding_top,
        r.padding_right,
        r.padding_bottom,
        r.padding_left,
    ] = pick(
        [
            &p.padding_top,
            &p.padding_right,
            &p.padding_bottom,
            &p.padding_left,
        ],
        mode,
    );
    [
        r.border_top_width,
        r.border_right_width,
        r.border_bottom_width,
        r.border_left_width,
    ] = pick(
        [
            &p.border_top_width,
            &p.border_right_width,
            &p.border_bottom_width,
            &p.border_left_width,
        ],
        mode,
    );
    [
        r.border_top_style,
        r.border_right_style,
        r.border_bottom_style,
        r.border_left_style,
    ] = pick(
        [
            &p.border_top_style,
            &p.border_right_style,
            &p.border_bottom_style,
            &p.border_left_style,
        ],
        mode,
    );
    [r.top, r.right, r.bottom, r.left] = pick([&p.top, &p.right, &p.bottom, &p.left], mode);
    out
}

/// Maps logical sides (top = block start ...) back to physical ones.
fn physical_sides(logical: Sides, mode: WritingMode) -> Sides {
    let map = logical_to_physical(mode);
    let values = [logical.top, logical.right, logical.bottom, logical.left];
    let mut physical = [0.0f32; 4];
    for (l, &p) in map.iter().enumerate() {
        physical[p] = values[l];
    }
    Sides::new(physical[0], physical[1], physical[2], physical[3])
}

/// Maps physical sides to logical ones (the inverse of [`physical_sides`]).
const fn logical_sides(physical: Sides, mode: WritingMode) -> Sides {
    let map = logical_to_physical(mode);
    let values = [physical.top, physical.right, physical.bottom, physical.left];
    Sides::new(
        values[map[0]],
        values[map[1]],
        values[map[2]],
        values[map[3]],
    )
}

/// Maps a physical rectangle inside a parent of physical size `parent` to the logical frame
/// of `mode` (the inverse of [`physical_rect`]).
fn logical_rect(rect: Rect, parent: Size, mode: WritingMode) -> Rect {
    let size = Size::new(rect.height, rect.width);
    let origin = match mode {
        WritingMode::HorizontalTb => return rect,
        WritingMode::VerticalLr => Point::new(rect.y, rect.x),
        WritingMode::VerticalRl | WritingMode::SidewaysRl => {
            Point::new(rect.y, parent.width - rect.x - rect.width)
        }
        WritingMode::SidewaysLr => Point::new(parent.height - rect.y - rect.height, rect.x),
    };
    Rect::from_origin_size(origin, size)
}

/// Maps a logical rectangle inside a parent of logical size `parent` to physical
/// coordinates.
fn physical_rect(rect: Rect, parent: Size, mode: WritingMode) -> Rect {
    let size = Size::new(rect.height, rect.width);
    let origin = match mode {
        WritingMode::HorizontalTb => return rect,
        WritingMode::VerticalLr => Point::new(rect.y, rect.x),
        WritingMode::VerticalRl | WritingMode::SidewaysRl => {
            Point::new(parent.height - rect.y - rect.height, rect.x)
        }
        WritingMode::SidewaysLr => Point::new(rect.y, parent.width - rect.x - rect.width),
    };
    Rect::from_origin_size(origin, size)
}

/// Maps `rect` in the logical frame of `inner`, inside a parent of logical size `parent`, to
/// the logical frame of `outer`.
#[must_use]
pub fn map_rect(rect: Rect, parent: Size, inner: WritingMode, outer: WritingMode) -> Rect {
    let (physical, physical_parent) = if inner.is_vertical() {
        (
            physical_rect(rect, parent, inner),
            Size::new(parent.height, parent.width),
        )
    } else {
        (rect, parent)
    };
    if outer.is_vertical() {
        logical_rect(physical, physical_parent, outer)
    } else {
        physical
    }
}

/// How alignment fractions along the axes of `inner`'s logical frame (`x` the inline axis,
/// 0 its start and 1 its end; `y` the block axis) read in `outer`'s.
#[must_use]
pub fn map_fractions((x, y): (f32, f32), inner: WritingMode, outer: WritingMode) -> (f32, f32) {
    let (to_inner, to_outer) = (logical_to_physical(inner), logical_to_physical(outer));
    // The outer logical side a side of the inner frame lands on.
    let outer_side = |side: usize| {
        to_outer
            .iter()
            .position(|&physical| physical == to_inner[side])
            .unwrap_or(side)
    };
    let fraction = |value: f32, reversed: bool| if reversed { 1.0 - value } else { value };
    // Sides 0 top (block start), 1 right (inline end), 2 bottom, 3 left (inline start).
    let (inline_start, block_start) = (outer_side(3), outer_side(0));
    if matches!(inline_start, 1 | 3) {
        (
            fraction(x, inline_start == 1),
            fraction(y, block_start == 2),
        )
    } else {
        (
            fraction(y, block_start == 1),
            fraction(x, inline_start == 2),
        )
    }
}

/// Maps a fragment laid out in the logical frame of `mode` (and its subtree) to physical
/// coordinates. Text fragments flip between horizontal and vertical.
#[must_use]
pub fn physical_fragment(fragment: &Fragment, mode: WritingMode) -> Fragment {
    if !mode.is_vertical() {
        return fragment.clone();
    }
    transpose(fragment, mode, physical_rect, physical_sides)
}

/// Maps a physical fragment (and its subtree) into the logical frame of `mode` (the inverse
/// of [`physical_fragment`]). Text fragments flip between horizontal and vertical.
#[must_use]
pub fn logical_fragment(fragment: &Fragment, mode: WritingMode) -> Fragment {
    if !mode.is_vertical() {
        return fragment.clone();
    }
    transpose(fragment, mode, logical_rect, logical_sides)
}

/// Swaps a fragment's axes with `rect` / `sides` (one direction of the mapping). Groups are
/// looked through: their children are mapped inside the container and become its children
/// (a group has no size to map them in).
fn transpose(
    fragment: &Fragment,
    mode: WritingMode,
    rect: fn(Rect, Size, WritingMode) -> Rect,
    sides: fn(Sides, WritingMode) -> Sides,
) -> Fragment {
    let from = fragment.size;
    let mut out = fragment.clone();
    out.size = Size::new(from.height, from.width);
    out.border = sides(fragment.border, mode);
    out.padding = sides(fragment.padding, mode);
    out.margin = sides(fragment.margin, mode);
    out.overflow = rect(fragment.overflow, from, mode);
    out.baseline = None;
    out.column_rules = fragment
        .column_rules
        .iter()
        .map(|&r| rect(r, from, mode))
        .collect();
    if let FragmentKind::Text(text) = &mut out.kind {
        text.vertical = !text.vertical;
    }
    let mut children = Vec::with_capacity(fragment.children.len());
    let mut push = |offset: Point, child: &Fragment| {
        let mapped = rect(Rect::from_origin_size(offset, child.size), from, mode);
        children.push(Child {
            offset: mapped.origin(),
            fragment: Arc::new(transpose(child, mode, rect, sides)),
        });
    };
    for (offset, child) in fragment.ungrouped_children() {
        push(offset, child);
    }
    out.children = children;
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sides_round_trip_through_the_logical_frame() {
        let physical = Sides::new(1.0, 2.0, 3.0, 4.0);
        for mode in [
            WritingMode::VerticalLr,
            WritingMode::VerticalRl,
            WritingMode::SidewaysLr,
            WritingMode::SidewaysRl,
        ] {
            let map = logical_to_physical(mode);
            let values = [physical.top, physical.right, physical.bottom, physical.left];
            let logical = Sides::new(
                values[map[0]],
                values[map[1]],
                values[map[2]],
                values[map[3]],
            );
            assert_eq!(physical_sides(logical, mode), physical, "{mode:?}");
        }
    }

    #[test]
    fn rects_and_fragments_round_trip_through_the_logical_frame() {
        let logical_parent = Size::new(100.0, 50.0);
        let physical_parent = Size::new(50.0, 100.0);
        let rect = Rect::new(10.0, 5.0, 30.0, 20.0);
        for mode in [
            WritingMode::VerticalLr,
            WritingMode::VerticalRl,
            WritingMode::SidewaysLr,
            WritingMode::SidewaysRl,
        ] {
            let physical = physical_rect(rect, logical_parent, mode);
            assert_eq!(
                logical_rect(physical, physical_parent, mode),
                rect,
                "{mode:?}"
            );
            let mut parent = Fragment::new(FragmentKind::Box, logical_parent);
            parent.padding = Sides::new(1.0, 2.0, 3.0, 4.0);
            parent.children.push(Child {
                offset: rect.origin(),
                fragment: Arc::new(Fragment::new(FragmentKind::Box, rect.size())),
            });
            let back = logical_fragment(&physical_fragment(&parent, mode), mode);
            assert_eq!(back, parent, "{mode:?}");
        }
    }

    #[test]
    fn groups_are_looked_through() {
        let mut parent = Fragment::new(FragmentKind::Box, Size::new(100.0, 50.0));
        let leaf = Arc::new(Fragment::new(FragmentKind::Box, Size::new(100.0, 10.0)));
        parent.children.push(Child {
            offset: Point::new(0.0, 20.0),
            fragment: Arc::new(Fragment::group(vec![Child {
                offset: Point::new(0.0, 10.0),
                fragment: leaf,
            }])),
        });
        let physical = physical_fragment(&parent, WritingMode::VerticalRl);
        assert_eq!(physical.children.len(), 1);
        // Block offset 30 of 50 from the right edge: x = 50 - 30 - 10.
        assert_eq!(physical.children[0].offset, Point::new(10.0, 0.0));
    }

    #[test]
    fn fractions_follow_the_frames_axes() {
        use WritingMode::{HorizontalTb, SidewaysLr, VerticalLr, VerticalRl};
        // Inline start, block start: the top right in vertical-rl, the top left in -lr.
        assert_eq!(
            map_fractions((0.0, 0.0), VerticalRl, HorizontalTb),
            (1.0, 0.0)
        );
        assert_eq!(
            map_fractions((0.0, 0.0), VerticalLr, HorizontalTb),
            (0.0, 0.0)
        );
        // sideways-lr runs its inline axis bottom to top.
        assert_eq!(
            map_fractions((0.0, 0.0), SidewaysLr, HorizontalTb),
            (0.0, 1.0)
        );
        // Parallel frames flip the block axis only.
        assert_eq!(
            map_fractions((0.25, 0.0), VerticalLr, VerticalRl),
            (0.25, 1.0)
        );
        // A mapping and its inverse cancel out.
        for (inner, outer) in [(VerticalRl, HorizontalTb), (SidewaysLr, VerticalRl)] {
            let there = map_fractions((0.2, 0.7), inner, outer);
            let back = map_fractions(there, outer, inner);
            assert!((back.0 - 0.2).abs() < 1e-6 && (back.1 - 0.7).abs() < 1e-6);
        }
    }

    #[test]
    fn vertical_rl_places_the_first_block_on_the_right() {
        let parent = Size::new(100.0, 50.0);
        let first = physical_rect(
            Rect::new(0.0, 0.0, 100.0, 20.0),
            parent,
            WritingMode::VerticalRl,
        );
        assert_eq!(first, Rect::new(30.0, 0.0, 20.0, 100.0));
        let lr = physical_rect(
            Rect::new(0.0, 0.0, 100.0, 20.0),
            parent,
            WritingMode::VerticalLr,
        );
        assert_eq!(lr, Rect::new(0.0, 0.0, 20.0, 100.0));
    }
}
