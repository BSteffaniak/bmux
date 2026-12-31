//! Orthogonal flows (CSS Writing Modes 4 §7.3): a box whose writing mode is perpendicular to
//! its parent's.
//!
//! The box tree splits such a box in two (`boxtree::Orthogonal`): the box itself takes part
//! in its parent's formatting context with its style in the parent's frame, and its single
//! child, an anonymous box with the box's formatting kind, holds the contents in a frame of
//! their own. The box is an independent formatting context: its contents lay out in their
//! frame, where the box's height (in the parent's frame) is the inline size and its width
//! the block size, and the result is mapped into the parent's frame.
//!
//! Sizes follow §7.3 "auto-sizing orthogonal flows": a definite height bounds the inline
//! size; otherwise the contents are sized fit-content against the containing block's height,
//! or the initial containing block's along that axis when that is indefinite. A definite
//! width (as a block-level box in a block container has) is the contents' block size;
//! otherwise it is their laid-out block size. As an intrinsic contribution (shrink-to-fit,
//! flex and grid sizing) the box's min- and max-content widths are both the block size of
//! its contents laid out at that fallback inline size.
//!
//! Absolutely positioned descendants whose containing block lies outside the box get their
//! static positions mapped into the parent's frame: the static-position area is mapped, and
//! its alignment read along the parent frame's axes (the block start of `vertical-rl`
//! contents is the right edge, so the box's right edge goes there). They lay out in that
//! frame: the box tree maps their styles to it and splits them as orthogonal roots of their
//! own when their writing mode differs (`boxtree::Frames`). A positioned box places them
//! itself, in its parent's frame.
//!
//! A table cell can be such a box: it stays a cell in its row, its contents a block
//! container in their own frame.

use std::sync::Arc;

use super::{Constraint, Engine, Hoisted, Input, Mode, Needs, Output, Sizing, StaticAlign};
use bmux_css::properties::keywords::WritingMode;

use crate::boxtree::{BoxId, Orthogonal};
use crate::fragment::{Child, Fragment, FragmentKind};
use crate::geom::{AvailableSpace, Point, Rect, Size, clamp_opt};
use crate::style::StyleExt;
use crate::writing::{logical_fragment, map_fractions, map_rect, physical_fragment};

/// The box's split frames and its contents box.
fn parts(e: &Engine<'_>, id: BoxId) -> (Orthogonal, BoxId) {
    let b = e.tree.get(id);
    let frames = b.orthogonal.unwrap_or(Orthogonal {
        outer: WritingMode::HorizontalTb,
        inner: WritingMode::HorizontalTb,
    });
    (frames, b.children[0])
}

/// The space the contents may take along their inline axis when nothing bounds it: the
/// initial containing block's extent along the parent frame's block axis.
const fn fallback_inline(e: &Engine<'_>, frames: Orthogonal) -> Option<f32> {
    if frames.outer.is_vertical() {
        e.viewport.width.definite()
    } else {
        e.viewport.height.definite()
    }
}

/// The space the contents may take along their inline axis when the containing block's
/// block size is indefinite (CSS Writing Modes 4 §7.3.1): the smaller of the initial
/// containing block's extent and the nearest ancestor scrollport of a fixed size, no larger
/// than the containing block's maximum size (floored by its minimum).
fn fallback_space(e: &Engine<'_>, id: BoxId, frames: Orthogonal) -> Option<f32> {
    let tree = e.tree;
    let none = Size::new(None, None);
    let mut space = fallback_inline(e, frames);
    // Ancestors in the parent's frame (an orthogonal box above turns the axes).
    let mut at = tree.get(id).parent;
    while let Some(ancestor) = at {
        let b = tree.get(ancestor);
        if b.orthogonal.is_some() {
            break;
        }
        if b.style.is_scroll_container()
            && let Some(height) = b.style.preferred_size(none).height
        {
            // The scrollport: the padding box less the scrollbar.
            let scrollport = (height
                - b.style.border().vertical()
                - b.style.scrollbar_gutter(e.config.scrollbar_width).height)
                .max(0.0);
            space = Some(space.map_or(scrollport, |v| v.min(scrollport)));
            break;
        }
        at = b.parent;
    }
    if let Some(parent) = tree.get(id).parent {
        let style = &tree.get(parent).style;
        let pb = style.padding_border(None).vertical();
        let content = |v: Option<f32>| v.map(|v| (v - pb).max(0.0));
        if let Some(max) = content(style.max_size(none).height) {
            let max = content(style.min_size(none).height).map_or(max, |min| max.max(min));
            space = Some(space.map_or(max, |v| v.min(max)));
        }
    }
    space
}

/// The contents' inline size when the box's height leaves it open: fit-content against
/// `space`.
fn fit_inline(e: &mut Engine<'_>, contents: BoxId, space: Option<f32>) -> f32 {
    let min = e.intrinsic(contents, Constraint::Min);
    let max = e.intrinsic(contents, Constraint::Max);
    space.map_or(max, |space| max.min(min.max(space)))
}

/// Lays the contents out at inline size `inline` and block size `block` (when definite),
/// in their own frame.
fn layout_contents(
    e: &mut Engine<'_>,
    contents: BoxId,
    inline: f32,
    block: Option<f32>,
    mode: Mode,
) -> Output {
    e.layout_box(
        contents,
        Input {
            known: Size::new(Some(inline), block),
            parent: Size::new(Some(inline), block),
            available: Size::new(
                AvailableSpace::Definite(inline),
                block.map_or(AvailableSpace::MaxContent, AvailableSpace::Definite),
            ),
            mode,
            needs: Needs::All,
            sizing: Sizing::Inherent,
            definite: Size::new(true, block.is_some()),
        },
    )
}

/// Whether the box's frames share their axes (parallel writing modes flowing the other way):
/// it then sizes as any block container does, only its contents' frame differs.
const fn parallel(frames: Orthogonal) -> bool {
    frames.outer.is_vertical() == frames.inner.is_vertical()
}

/// The width (in the parent's frame) of the box's border box as an intrinsic contribution.
pub fn intrinsic_orthogonal(e: &mut Engine<'_>, id: BoxId, constraint: Constraint) -> f32 {
    let (frames, contents) = parts(e, id);
    let style = &e.tree.get(id).style;
    let pb = style.padding_border(None);
    if parallel(frames) {
        return e.intrinsic(contents, constraint) + pb.horizontal();
    }
    let space = fallback_space(e, id, frames).map(|v| (v - pb.vertical()).max(0.0));
    let inline = fit_inline(e, contents, space);
    let output = layout_contents(e, contents, inline, None, Mode::Size);
    output.size.height + pb.horizontal()
}

/// Lays out an orthogonal box.
pub fn layout_orthogonal(e: &mut Engine<'_>, id: BoxId, input: Input) -> Output {
    let (frames, contents) = parts(e, id);
    let tree = e.tree;
    let b = tree.get(id);
    let style = &b.style;
    let cb = input.parent;
    let pb = style.padding_border(cb.width);
    let own = e.own_sizes(id, &input);
    let border = |known: Option<f32>, preferred: Option<f32>, min, max| {
        known.or_else(|| preferred.map(|v| clamp_opt(v, min, max)))
    };
    let width = border(
        input.known.width,
        own.preferred.width,
        own.min.width,
        own.max.width,
    );
    let height = border(
        input.known.height,
        own.preferred.height,
        own.min.height,
        own.max.height,
    );
    let content_width = width.map(|w| (w - pb.horizontal()).max(0.0));
    let content_height = height.map(|h| (h - pb.vertical()).max(0.0));
    if parallel(frames) {
        return layout_parallel(
            e,
            id,
            &input,
            (width, height),
            (content_width, content_height),
        );
    }
    let inline = content_height.unwrap_or_else(|| {
        let space = input
            .available
            .height
            .definite()
            .or(cb.height)
            .or_else(|| fallback_space(e, id, frames))
            .map(|v| (v - pb.vertical()).max(0.0));
        let fit = fit_inline(e, contents, space);
        let min = own.min.height.map(|v| (v - pb.vertical()).max(0.0));
        let max = own.max.height.map(|v| (v - pb.vertical()).max(0.0));
        clamp_opt(fit, min, max)
    });
    let output = layout_contents(e, contents, inline, content_width, input.mode);
    // The contents' size in the parent's frame.
    let mapped = Size::new(output.size.height, output.size.width);
    let size = Size::new(
        width.unwrap_or_else(|| {
            clamp_opt(mapped.width + pb.horizontal(), own.min.width, own.max.width)
        }),
        height.unwrap_or_else(|| mapped.height + pb.vertical()),
    );
    finish(e, id, frames, &input, size, output)
}

/// A static position of the contents (in their frame, inside the contents box of logical
/// size `size`) in the box's parent's frame: its area mapped, and its alignment fractions
/// read along the parent frame's axes (a block-start edge in `vertical-rl` is the right).
fn rotated(h: &Hoisted, size: Size, frames: Orthogonal) -> Hoisted {
    let (area, x, y, fallback) = h.align.map_or((Size::ZERO, 0.0, 0.0, None), |a| {
        (a.area, a.x, a.y, a.fallback)
    });
    let rect = map_rect(
        Rect::from_origin_size(h.static_pos, area),
        size,
        frames.inner,
        frames.outer,
    );
    let (x, y) = map_fractions((x, y), frames.inner, frames.outer);
    Hoisted {
        id: h.id,
        static_pos: rect.origin(),
        align: Some(StaticAlign {
            area: rect.size(),
            x,
            y,
            fallback: fallback.map(|f| map_fractions(f, frames.inner, frames.outer)),
        }),
    }
}

/// Lays out a box whose writing mode is parallel to its parent's but flows the other way:
/// sized as a block container is (its width its contents' inline size, fit-content against
/// the available width when not known), only its contents lay out in their own frame.
fn layout_parallel(
    e: &mut Engine<'_>,
    id: BoxId,
    input: &Input,
    (width, height): (Option<f32>, Option<f32>),
    (content_width, content_height): (Option<f32>, Option<f32>),
) -> Output {
    let (frames, contents) = parts(e, id);
    let style = &e.tree.get(id).style;
    let pb = style.padding_border(input.parent.width);
    let own = e.own_sizes(id, input);
    let inline = content_width.unwrap_or_else(|| {
        let space = input
            .available
            .width
            .definite()
            .map(|v| (v - pb.horizontal()).max(0.0));
        let fit = fit_inline(e, contents, space);
        let min = own.min.width.map(|v| (v - pb.horizontal()).max(0.0));
        let max = own.max.width.map(|v| (v - pb.horizontal()).max(0.0));
        clamp_opt(fit, min, max)
    });
    let output = layout_contents(e, contents, inline, content_height, input.mode);
    let size = Size::new(
        width.unwrap_or_else(|| inline + pb.horizontal()),
        height.unwrap_or_else(|| {
            clamp_opt(
                output.size.height + pb.vertical(),
                own.min.height,
                own.max.height,
            )
        }),
    );
    finish(e, id, frames, input, size, output)
}

/// The box's output of `size` holding its contents' `output`, mapped from their frame into
/// the parent's.
fn finish(
    e: &mut Engine<'_>,
    id: BoxId,
    frames: Orthogonal,
    input: &Input,
    size: Size,
    output: Output,
) -> Output {
    let tree = e.tree;
    let b = tree.get(id);
    let style = &b.style;
    let cb = input.parent;
    let pb = style.padding_border(cb.width);
    let content_origin = Point::new(pb.left, pb.top);
    let mut hoisted: Vec<Hoisted> = output
        .hoisted
        .iter()
        .map(|h| rotated(h, output.size, frames).translated(content_origin))
        .collect();
    let fragment = output.fragment.map(|inner| {
        let physical = physical_fragment(&inner, frames.inner);
        let in_frame = logical_fragment(&physical, frames.outer);
        let mut fragment = Fragment::new(FragmentKind::Box, size);
        fragment.box_id = Some(id);
        fragment.node = b.node;
        fragment.padding = style.padding(cb.width);
        fragment.border = style.border();
        fragment.margin = style.margin_or_zero(cb.width);
        fragment.children.push(Child {
            offset: content_origin,
            fragment: Arc::new(in_frame),
        });
        if !hoisted.is_empty() {
            // A positioned box places what it holds, in its parent's frame (the box tree
            // maps their styles to it).
            hoisted = super::positioned::layout_hoisted(
                e,
                id,
                &mut fragment,
                std::mem::take(&mut hoisted),
            );
        }
        fragment.compute_overflow();
        Arc::new(fragment)
    });
    Output {
        size,
        first_baseline: None,
        last_baseline: None,
        fragment,
        hoisted,
    }
}
