//! Absolutely positioned boxes (CSS 2.1 §10.3.7, §10.3.8, §10.6.4, §10.6.5; CSS Position 3).

use std::sync::Arc;

use bmux_css::properties::keywords::Position;
use bmux_css::properties::values::Contain;

use super::{Engine, Hoisted, Input, Sizing};
use crate::boxtree::{BoxId, BoxKind};
use crate::fragment::{Child, Fragment, FragmentKind};
use crate::geom::{AvailableSpace, Point, Rect, Sides, Size, clamp_opt};
use crate::style::StyleExt;

/// Whether `cb` is the containing block of the absolutely positioned box `abs`.
pub fn is_containing_block_for(e: &Engine<'_>, cb: BoxId, abs: BoxId) -> bool {
    let tree = e.tree;
    let cb_style = &tree.get(cb).style;
    let abs_style = &tree.get(abs).style;
    let reset = &cb_style.reset;
    let transforms =
        !reset.transform.is_empty() || reset.contain.0 & (Contain::LAYOUT | Contain::PAINT) != 0;
    if abs_style.reset.position == Position::Fixed {
        transforms
    } else {
        cb_style.is_positioned() || transforms
    }
}

/// The padding box of `cb` less its scrollbar gutters (the containing block of its
/// absolutely positioned descendants).
pub fn scrollport_rect(e: &Engine<'_>, cb: BoxId, fragment: &Fragment) -> Rect {
    let style = &e.tree.get(cb).style;
    let gutter = style.scrollbar_gutter(e.config.scrollbar_width);
    let padding = fragment.padding_rect();
    let width = (padding.width - gutter.width).max(0.0);
    let height = (padding.height - gutter.height).max(0.0);
    let x = if style.is_rtl() {
        padding.x + (padding.width - width)
    } else {
        padding.x
    };
    Rect::new(x, padding.y, width, height)
}

/// Lays out hoisted boxes whose containing block is `cb` (adding them to `fragment`), and
/// returns the rest.
pub fn layout_hoisted(
    e: &mut Engine<'_>,
    cb: BoxId,
    fragment: &mut Fragment,
    hoisted: Vec<Hoisted>,
) -> Vec<Hoisted> {
    let mut remaining = Vec::new();
    let mut queue = hoisted;
    queue.reverse();
    let cb_rect = scrollport_rect(e, cb, fragment);
    while let Some(h) = queue.pop() {
        if is_containing_block_for(e, cb, h.id) {
            let (offset, child, nested) = layout_absolute(e, &h, cb_rect);
            fragment.children.push(Child {
                offset,
                fragment: child,
            });
            for n in nested.into_iter().rev() {
                queue.push(n.translated(offset));
            }
        } else {
            remaining.push(h);
        }
    }
    remaining
}

/// Lays out one absolutely positioned box against a containing block rectangle (the padding
/// box, in the coordinates of the fragment that will hold it). Returns the border-box
/// offset, the fragment and nested hoisted boxes (relative to the new fragment).
#[allow(clippy::too_many_lines, clippy::many_single_char_names)]
// The horizontal and vertical constraint equations read best side by side.
pub fn layout_absolute(
    e: &mut Engine<'_>,
    h: &Hoisted,
    cb: Rect,
) -> (Point, Arc<Fragment>, Vec<Hoisted>) {
    let tree = e.tree;
    let id = h.id;
    let b = tree.get(id);
    let style = &b.style;
    let replaced = matches!(b.kind, BoxKind::Replaced(_));
    let cb_size = Size::new(Some(cb.width), Some(cb.height));
    let margin = style.margin(Some(cb.width));
    let m0 = margin.map(|m| m.unwrap_or(0.0));
    let inset = style.inset(cb_size);
    let static_pos = h.static_pos - cb.origin();
    let probe = Input::layout(
        Size::NONE,
        cb_size,
        Size::new(
            AvailableSpace::Definite(cb.width),
            AvailableSpace::Definite(cb.height),
        ),
    );
    let own = e.own_sizes(id, &probe);
    let has_ratio = style.ratio().is_some();

    // Width.
    let stretch_width = match (inset.left, inset.right) {
        (Some(l), Some(r)) if !replaced => Some(cb.width - l - r - m0.horizontal()),
        _ => None,
    };
    let mut width = own.preferred.width;
    if width.is_none() && !(has_ratio && own.preferred.height.is_some()) {
        width = stretch_width.map(|w| clamp_opt(w, own.min.width, own.max.width));
    }
    if width.is_none() && !replaced {
        let available = match (inset.left, inset.right) {
            (Some(l), Some(r)) => cb.width - l - r,
            (Some(l), None) => cb.width - l,
            (None, Some(r)) => cb.width - r,
            (None, None) => cb.width - static_pos.x.max(0.0),
        } - m0.horizontal();
        let input = Input::layout(
            Size::NONE,
            cb_size,
            Size::new(
                AvailableSpace::Definite(available.max(0.0) + m0.horizontal()),
                AvailableSpace::Definite(cb.height),
            ),
        );
        let own_probe = e.own_sizes(id, &input);
        if own_probe.preferred.width.is_none() {
            let w = e.resolve_inline_size(id, &input, &own_probe);
            width = Some(w);
        } else {
            width = own_probe.preferred.width;
        }
    }

    // Height.
    let stretch_height = match (inset.top, inset.bottom) {
        (Some(t), Some(bt)) if !replaced => Some(cb.height - t - bt - m0.vertical()),
        _ => None,
    };
    let mut height = own.preferred.height;
    if height.is_none() && !(has_ratio && width.is_some() && own.preferred.width.is_some()) {
        height = stretch_height.map(|v| clamp_opt(v, own.min.height, own.max.height));
    }
    if let (Some(ratio), None, Some(w)) = (style.ratio(), height, width)
        && own.preferred.width.is_some()
    {
        let pb = style.padding_border(Some(cb.width)).sums();
        let content_w = if style.is_border_box() {
            w
        } else {
            w - pb.width
        };
        let h = content_w / ratio
            + if style.is_border_box() {
                0.0
            } else {
                pb.height
            };
        height = Some(clamp_opt(h, own.min.height, own.max.height));
    }
    if let (Some(ratio), Some(hh), None) = (style.ratio(), height, own.preferred.width)
        && stretch_width.is_none()
    {
        let pb = style.padding_border(Some(cb.width)).sums();
        let content_h = if style.is_border_box() {
            hh
        } else {
            hh - pb.height
        };
        let w = f32::mul_add(
            content_h,
            ratio,
            if style.is_border_box() { 0.0 } else { pb.width },
        );
        width = Some(clamp_opt(w, own.min.width, own.max.width));
    }
    let width = width.map(|w| clamp_opt(w, own.min.width, own.max.width));

    let input = Input {
        known: Size::new(
            width,
            height.map(|v| clamp_opt(v, own.min.height, own.max.height)),
        ),
        parent: cb_size,
        available: Size::new(
            width.map_or(AvailableSpace::Definite(cb.width), AvailableSpace::Definite),
            AvailableSpace::Definite(cb.height),
        ),
        mode: super::Mode::Layout,
        sizing: Sizing::Inherent,
        definite: crate::geom::Size::new(true, true),
    };
    let output = e.layout_box(id, input);
    let size = output.size;

    // Horizontal position.
    let rtl = style.is_rtl();
    let (x, ml, mr) = solve_axis(&AxisSolve {
        start: inset.left,
        end: inset.right,
        margin_start: margin.left,
        margin_end: margin.right,
        size: size.width,
        cb: cb.width,
        static_pos: static_pos.x,
        static_align: h
            .align
            .map(|a| (a.area.width, a.x, a.fallback.map_or(a.x, |f| f.0))),
        reverse: rtl,
    });
    let (y, mt, mb) = solve_axis(&AxisSolve {
        start: inset.top,
        end: inset.bottom,
        margin_start: margin.top,
        margin_end: margin.bottom,
        size: size.height,
        cb: cb.height,
        static_pos: static_pos.y,
        static_align: h
            .align
            .map(|a| (a.area.height, a.y, a.fallback.map_or(a.y, |f| f.1))),
        reverse: false,
    });
    let mut fragment = output
        .fragment
        .map_or_else(|| Fragment::new(FragmentKind::Box, size), |f| (*f).clone());
    fragment.margin = Sides::new(mt, mr, mb, ml);
    fragment.flags.out_of_flow = true;
    (
        Point::new(cb.x + x, cb.y + y),
        Arc::new(fragment),
        output.hoisted,
    )
}

struct AxisSolve {
    start: Option<f32>,
    end: Option<f32>,
    margin_start: Option<f32>,
    margin_end: Option<f32>,
    size: f32,
    cb: f32,
    static_pos: f32,
    /// (area size, alignment fraction, fraction when overflowing).
    static_align: Option<(f32, f32, f32)>,
    reverse: bool,
}

/// Solves one axis of the absolute positioning constraint equation. Returns the border-box
/// offset and the used margins.
fn solve_axis(a: &AxisSolve) -> (f32, f32, f32) {
    let ms = a.margin_start.unwrap_or(0.0);
    let me = a.margin_end.unwrap_or(0.0);
    match (a.start, a.end) {
        (None, None) => {
            let pos = match a.static_align {
                Some((area, fraction, fallback)) => {
                    let free = area - (a.size + ms + me);
                    let fraction = if free < 0.0 { fallback } else { fraction };
                    free.mul_add(fraction, a.static_pos)
                }
                None => a.static_pos,
            };
            (pos + ms, ms, me)
        }
        (Some(start), None) => (start + ms, ms, me),
        (None, Some(end)) => (a.cb - end - me - a.size, ms, me),
        (Some(start), Some(end)) => {
            let free = a.cb - start - end - a.size;
            match (a.margin_start, a.margin_end) {
                (None, None) => {
                    if free >= 0.0 {
                        (start + free / 2.0, free / 2.0, free / 2.0)
                    } else if a.reverse {
                        (start + free, free, 0.0)
                    } else {
                        (start, 0.0, free)
                    }
                }
                (None, Some(me)) => (start + free - me, free - me, me),
                (Some(ms), None) => (start + ms, ms, free - ms),
                (Some(ms), Some(me)) => {
                    if a.reverse {
                        (a.cb - end - me - a.size, free - me, me)
                    } else {
                        (start + ms, ms, free - ms)
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn axis(
        start: Option<f32>,
        end: Option<f32>,
        ms: Option<f32>,
        me: Option<f32>,
    ) -> (f32, f32, f32) {
        solve_axis(&AxisSolve {
            start,
            end,
            margin_start: ms,
            margin_end: me,
            size: 20.0,
            cb: 100.0,
            static_pos: 7.0,
            static_align: None,
            reverse: false,
        })
    }

    #[test]
    fn static_position_when_both_insets_auto() {
        assert_eq!(axis(None, None, Some(3.0), Some(0.0)), (10.0, 3.0, 0.0));
    }

    #[test]
    fn end_inset_aligns_to_end() {
        assert_eq!(
            axis(None, Some(10.0), Some(0.0), Some(5.0)),
            (65.0, 0.0, 5.0)
        );
    }

    #[test]
    fn auto_margins_center_between_insets() {
        assert_eq!(axis(Some(0.0), Some(0.0), None, None), (40.0, 40.0, 40.0));
    }
}
