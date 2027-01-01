//! Absolutely positioned boxes (CSS 2.1 §10.3.7, §10.3.8, §10.6.4, §10.6.5; CSS Position 3).

use std::sync::Arc;

use bmux_css::properties::keywords::{Overflow, Position};

use super::{Engine, Hoisted, Input, Sizing, apply_ratio};
use crate::boxtree::{BoxId, BoxKind};
use crate::fragment::{Child, Fragment, FragmentKind};
use crate::geom::{AvailableSpace, Point, Rect, Sides, Size, clamp_opt};
use crate::style::StyleExt;

/// Whether `cb` is the containing block of the absolutely positioned box `abs` (never for
/// a hoisted column spanner, which goes to its multi-column container).
pub fn is_containing_block_for(e: &Engine<'_>, cb: BoxId, abs: BoxId) -> bool {
    let tree = e.tree;
    let cb_style = &tree.get(cb).style;
    let abs_style = &tree.get(abs).style;
    if !abs_style.is_absolutely_positioned() {
        return false;
    }
    // (The box tree maps positioned boxes into their containing block's frame by the same
    // rule.)
    let transforms = crate::boxtree::positions_fixed(cb_style);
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
    // Progressive layout stopped inside a containing block of content-based block size:
    // boxes placed against its block size are not where the whole layout puts them.
    let truncated = e.partial
        && e.tree
            .get(cb)
            .style
            .preferred_size(Size::new(None, None))
            .height
            .is_none();
    while let Some(h) = queue.pop() {
        if is_containing_block_for(e, cb, h.id) {
            let (offset, mut child, nested) = layout_absolute_in(e, &h, cb_rect, Some(cb));
            if truncated && depends_on_block_size(e, h.id) {
                Arc::make_mut(&mut child).flags.provisional = true;
            }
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
/// Whether an absolutely positioned box's place or size depends on its containing
/// block's block size: a `bottom` inset, or percentages of it in `top` or a block size.
fn depends_on_block_size(e: &Engine<'_>, abs: BoxId) -> bool {
    let style = &e.tree.get(abs).style;
    let (a, b) = (Size::new(None, Some(1000.0)), Size::new(None, Some(2000.0)));
    style.inset(a).bottom.is_some()
        || style.inset(a).top != style.inset(b).top
        || style.preferred_size(a).height != style.preferred_size(b).height
        || style.min_size(a).height != style.min_size(b).height
        || style.max_size(a).height != style.max_size(b).height
}

/// Lays out one absolutely positioned box against a containing block rectangle (the padding
/// box, in the coordinates of the fragment that will hold it). Returns the border-box
/// offset, the fragment and nested hoisted boxes (relative to the new fragment).
pub fn layout_absolute(
    e: &mut Engine<'_>,
    h: &Hoisted,
    cb: Rect,
) -> (Point, Arc<Fragment>, Vec<Hoisted>) {
    layout_absolute_in(e, h, cb, None)
}

/// An edge of a static-position area.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Edge {
    Start,
    Center,
    End,
}

/// Self-alignment of an absolutely positioned box in one axis (CSS Align 3 §6.2 / CSS
/// Position 3 §4.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OofAlign {
    Normal,
    Stretch,
    Start,
    Center,
    End,
}

impl OofAlign {
    const fn edge(self, reversed: bool) -> Edge {
        match (self, reversed) {
            (Self::Center, _) => Edge::Center,
            (Self::End, false) | (Self::Normal | Self::Stretch | Self::Start, true) => Edge::End,
            (Self::End, true) | (Self::Normal | Self::Stretch | Self::Start, false) => Edge::Start,
        }
    }
}

/// The static-position area and alignment along one axis (relative to the containing block).
#[derive(Debug, Clone, Copy)]
struct StaticAxis {
    start: f32,
    end: f32,
    edge: Edge,
    fallback: Option<Edge>,
}

fn align_in(start: f32, end: f32, size: f32, edge: Edge) -> f32 {
    match edge {
        Edge::Start => start,
        Edge::End => end - size,
        Edge::Center => (start + end - size) / 2.0,
    }
}

/// One axis of the absolute positioning model.
#[derive(Debug, Clone, Copy)]
struct OofAxis {
    cb: f32,
    inset: (Option<f32>, Option<f32>),
    margin: (Option<f32>, Option<f32>),
    sp: StaticAxis,
    align: OofAlign,
    /// `None` default, `Some(true)` safe, `Some(false)` unsafe.
    safe: Option<bool>,
    inline: bool,
    reversed: bool,
    scroll: bool,
}

impl OofAxis {
    const fn start_edge(&self) -> Edge {
        if self.reversed {
            Edge::End
        } else {
            Edge::Start
        }
    }

    const fn end_edge(&self) -> Edge {
        if self.reversed {
            Edge::Start
        } else {
            Edge::End
        }
    }

    /// The inset-modified containing block (CSS Position 3 §4.1).
    fn imcb(&self) -> (f32, f32) {
        let (mut range, weaker) = match self.inset {
            (Some(start), Some(end)) => ((start, self.cb - end), self.end_edge()),
            (Some(start), None) => ((start, self.cb), Edge::End),
            (None, Some(end)) => ((0.0, self.cb - end), Edge::Start),
            (None, None) => {
                let sp = self.sp;
                let range = match sp.edge {
                    Edge::Start => (sp.start, self.cb),
                    Edge::End => (0.0, sp.end),
                    Edge::Center => {
                        let center = f32::midpoint(sp.start, sp.end);
                        let end_distance = self.cb - center;
                        if center.abs() <= end_distance.abs() {
                            (0.0, 2.0 * center)
                        } else {
                            (2.0f32.mul_add(-end_distance, self.cb), self.cb)
                        }
                    }
                };
                (range, self.end_edge())
            }
        };
        if range.1 < range.0 {
            if weaker == Edge::Start {
                range.0 = range.1;
            } else {
                range.1 = range.0;
            }
        }
        range
    }

    fn stretch_fit(&self) -> f32 {
        let (start, end) = self.imcb();
        (end - start - self.margin.0.unwrap_or(0.0) - self.margin.1.unwrap_or(0.0)).max(0.0)
    }

    const fn is_stretch_sized(&self, replaced: bool, table: bool) -> bool {
        self.inset.0.is_some()
            && self.inset.1.is_some()
            && match self.align {
                OofAlign::Stretch => true,
                OofAlign::Normal => !replaced && !table,
                _ => false,
            }
    }

    fn margins(&self, size: f32) -> (f32, f32) {
        let both = self.inset.0.is_some() && self.inset.1.is_some();
        let (start, end) = self.imcb();
        let free = end - start - size;
        match self.margin {
            (Some(s), Some(e)) => (s, e),
            _ if !both => (self.margin.0.unwrap_or(0.0), self.margin.1.unwrap_or(0.0)),
            (Some(s), None) => (s, free - s),
            (None, Some(e)) => (free - e, e),
            (None, None) => {
                if free < 0.0 && self.inline {
                    if self.reversed {
                        (free, 0.0)
                    } else {
                        (0.0, free)
                    }
                } else {
                    (free / 2.0, free / 2.0)
                }
            }
        }
    }

    fn position(&self, size: f32, margin: (f32, f32)) -> f32 {
        let (start, end) = self.imcb();
        let outer = size + margin.0 + margin.1;
        match self.inset {
            (None, None) => {
                let sp = self.sp;
                let offset = if sp.fallback.is_some() && outer > end - start {
                    align_in(start, end, outer, self.start_edge())
                } else {
                    align_in(sp.start, sp.end, outer, sp.edge)
                };
                offset + margin.0
            }
            (Some(_), None) => start + margin.0,
            (None, Some(_)) => end - size - margin.1,
            (Some(_), Some(_)) => {
                if self.margin.0.is_none() || self.margin.1.is_none() {
                    return start + margin.0;
                }
                let edge = self.align.edge(self.reversed);
                let available = end - start;
                let box_start = match self.safe {
                    Some(false) => align_in(start, end, outer, edge),
                    Some(true) => {
                        let edge = if outer > available {
                            self.start_edge()
                        } else {
                            edge
                        };
                        align_in(start, end, outer, edge)
                    }
                    None => {
                        if outer <= available || self.align == OofAlign::Normal {
                            align_in(start, end, outer, edge)
                        } else {
                            let mut limit = (start.min(0.0), end.max(self.cb));
                            if self.scroll {
                                if self.reversed {
                                    limit.0 = f32::NEG_INFINITY;
                                } else {
                                    limit.1 = f32::INFINITY;
                                }
                            }
                            if outer <= limit.1 - limit.0 {
                                align_in(start, end, outer, edge)
                                    .min(limit.1 - outer)
                                    .max(limit.0)
                            } else {
                                align_in(limit.0, limit.1, outer, self.start_edge())
                            }
                        }
                    }
                };
                box_start + margin.0
            }
        }
    }
}

/// `justify-self` / `align-self` of an absolutely positioned box (`auto` is `normal`).
const fn oof_align(
    alignment: bmux_css::properties::values::Alignment,
    flip: bool,
    inline: bool,
    cb_rtl: bool,
) -> (OofAlign, Option<bool>) {
    use bmux_css::properties::values::AlignKeyword as K;
    let align = match alignment.keyword {
        K::Auto | K::Normal | K::Legacy => OofAlign::Normal,
        K::Stretch => OofAlign::Stretch,
        K::Center | K::AnchorCenter => OofAlign::Center,
        K::End | K::FlexEnd | K::LastBaseline => OofAlign::End,
        K::SelfStart => {
            if flip {
                OofAlign::End
            } else {
                OofAlign::Start
            }
        }
        K::SelfEnd => {
            if flip {
                OofAlign::Start
            } else {
                OofAlign::End
            }
        }
        K::Left if inline => {
            if cb_rtl {
                OofAlign::End
            } else {
                OofAlign::Start
            }
        }
        K::Right if inline => {
            if cb_rtl {
                OofAlign::Start
            } else {
                OofAlign::End
            }
        }
        _ => OofAlign::Start,
    };
    let safe = if alignment.safe { Some(true) } else { None };
    (align, safe)
}

/// Converts a hoisted static position into per-axis areas relative to the containing block.
fn static_axes(h: &Hoisted, cb: Rect, cb_rtl: bool) -> (StaticAxis, StaticAxis) {
    let edge_of = |fraction: f32| {
        if fraction <= 0.25 {
            Edge::Start
        } else if fraction >= 0.75 {
            Edge::End
        } else {
            Edge::Center
        }
    };
    let x0 = h.static_pos.x - cb.x;
    let y0 = h.static_pos.y - cb.y;
    h.align.map_or_else(
        || {
            let _ = cb_rtl;
            (
                StaticAxis {
                    start: x0,
                    end: x0,
                    edge: Edge::Start,
                    fallback: None,
                },
                StaticAxis {
                    start: y0,
                    end: y0,
                    edge: Edge::Start,
                    fallback: None,
                },
            )
        },
        |a| {
            let fallback = a.fallback;
            let x_fallback = fallback
                .map(|f| edge_of(f.0))
                .filter(|&f| f != edge_of(a.x));
            let y_fallback = fallback
                .map(|f| edge_of(f.1))
                .filter(|&f| f != edge_of(a.y));
            (
                StaticAxis {
                    start: x0,
                    end: x0 + a.area.width,
                    edge: edge_of(a.x),
                    fallback: x_fallback,
                },
                StaticAxis {
                    start: y0,
                    end: y0 + a.area.height,
                    edge: edge_of(a.y),
                    fallback: y_fallback,
                },
            )
        },
    )
}

/// Lays out an absolutely positioned box whose containing block is `cb_box` (or the initial
/// containing block).
#[allow(clippy::too_many_lines, clippy::many_single_char_names)]
// Sizing follows CSS Position 3 §4–5 in order.
pub fn layout_absolute_in(
    e: &mut Engine<'_>,
    h: &Hoisted,
    cb: Rect,
    cb_box: Option<BoxId>,
) -> (Point, Arc<Fragment>, Vec<Hoisted>) {
    let tree = e.tree;
    let id = h.id;
    let b = tree.get(id);
    let style = &b.style;
    let replaced = matches!(b.kind, BoxKind::Replaced(_));
    let table = matches!(b.kind, BoxKind::Table);
    let cb_style = cb_box.map(|c| &tree.get(c).style);
    let cb_rtl = cb_style.is_some_and(StyleExt::is_rtl);
    let scroll = |x: bool| {
        cb_style.is_some_and(|s| {
            let o = if x {
                s.reset.overflow_x
            } else {
                s.reset.overflow_y
            };
            matches!(o, Overflow::Hidden | Overflow::Scroll | Overflow::Auto)
        })
    };
    let area = Size::new(Some(cb.width), Some(cb.height));
    let ratio = style.ratio();
    let margin = style.margin(Some(cb.width));
    let pb = style.padding_border(Some(cb.width)).sums();
    let border_box = style.is_border_box();
    let inset = style.inset(area);
    let preferred = apply_ratio(style.preferred_size(area), ratio, pb, border_box);
    let min = apply_ratio(style.min_size(area), ratio, pb, border_box);
    let mut min = Size::new(
        Some(min.width.unwrap_or(pb.width).max(pb.width)),
        Some(min.height.unwrap_or(pb.height).max(pb.height)),
    );
    let max = apply_ratio(style.max_size(area), ratio, pb, border_box);
    let clamp = |s: Size<Option<f32>>, min: Size<Option<f32>>| {
        Size::new(
            s.width.map(|w| clamp_opt(w, min.width, max.width)),
            s.height.map(|h| clamp_opt(h, min.height, max.height)),
        )
    };
    let mut known = clamp(preferred, min);
    let flip = style.is_rtl() != cb_rtl;
    let (justify, justify_safe) = oof_align(style.reset.justify_self, flip, true, cb_rtl);
    let (align, align_safe) = oof_align(style.reset.align_self, false, false, cb_rtl);
    let (sp_x, sp_y) = static_axes(h, cb, cb_rtl);
    let horizontal = OofAxis {
        cb: cb.width,
        inset: (inset.left, inset.right),
        margin: (margin.left, margin.right),
        sp: sp_x,
        align: justify,
        safe: justify_safe,
        inline: true,
        reversed: cb_rtl,
        scroll: scroll(true),
    };
    let vertical = OofAxis {
        cb: cb.height,
        inset: (inset.top, inset.bottom),
        margin: (margin.top, margin.bottom),
        sp: sp_y,
        align,
        safe: align_safe,
        inline: false,
        reversed: false,
        scroll: scroll(false),
    };
    let stretch = Size::new(horizontal.stretch_fit(), vertical.stretch_fit());
    let mut available = stretch;
    if table {
        let m = margin.map(|m| m.unwrap_or(0.0));
        available = Size::new(
            available.width.min((cb.width - m.horizontal()).max(0.0)),
            available.height.min((cb.height - m.vertical()).max(0.0)),
        );
    }
    let available = Size::new(
        clamp_opt(available.width, min.width, max.width),
        clamp_opt(available.height, min.height, max.height),
    );
    // Sizing keywords.
    let r = &style.reset;
    if known.width.is_none()
        && let Some(k) =
            crate::engine::flex::sizing_keyword(&r.width, Some(stretch.width), Some(cb.width))
    {
        known.width = Some(match k {
            crate::engine::flex::KeywordSize::Exact(v) => v,
            crate::engine::flex::KeywordSize::Measure(_) => {
                let input = Input::size(
                    Size::NONE,
                    area,
                    Size::new(
                        AvailableSpace::Definite(
                            stretch.width + margin.map(|m| m.unwrap_or(0.0)).horizontal(),
                        ),
                        AvailableSpace::Definite(cb.height),
                    ),
                );
                let own = e.own_sizes(id, &input);
                own.preferred
                    .width
                    .unwrap_or_else(|| e.resolve_inline_size(id, &input, &own))
            }
        });
        known = clamp(apply_ratio(known, ratio, pb, border_box), min);
    }
    if known.height.is_none()
        && let Some(crate::engine::flex::KeywordSize::Exact(v)) =
            crate::engine::flex::sizing_keyword(&r.height, Some(stretch.height), Some(cb.height))
    {
        known.height = Some(v);
        known = clamp(apply_ratio(known, ratio, pb, border_box), min);
    }
    let stretch_width = known.width.is_none() && horizontal.is_stretch_sized(replaced, table);
    // (`fit-content` and the like are as tall as the contents.)
    let stretch_height = known.height.is_none()
        && !crate::engine::flex::is_keyword(&r.height)
        && vertical.is_stretch_sized(replaced, table);
    let both_explicit =
        horizontal.align == OofAlign::Stretch && vertical.align == OofAlign::Stretch;
    let stretch_ratio = if stretch_width && stretch_height && both_explicit {
        None
    } else {
        ratio
    };
    if stretch_width {
        if table {
            min.width = Some(min.width.unwrap_or(0.0).max(stretch.width));
        } else {
            known.width = Some(stretch.width);
            known = clamp(apply_ratio(known, stretch_ratio, pb, border_box), min);
        }
    }
    if known.height.is_none() && stretch_height {
        if table {
            min.height = Some(min.height.unwrap_or(0.0).max(stretch.height));
        } else {
            known.height = Some(stretch.height);
            known = clamp(apply_ratio(known, stretch_ratio, pb, border_box), min);
        }
    }
    let height_definite = known.height.is_some();
    let margins = margin.map(|m| m.unwrap_or(0.0)).sums();
    let space = Size::new(
        AvailableSpace::Definite(available.width + margins.width),
        AvailableSpace::Definite(available.height + margins.height),
    );
    let final_size = if let (Some(w), Some(h)) = (known.width, known.height) {
        Size::new(w, h)
    } else {
        {
            let measured = e
                .layout_box(
                    id,
                    Input {
                        known,
                        parent: area,
                        available: space,
                        mode: super::Mode::Size,
                        needs: super::Needs::Size,
                        sizing: Sizing::Content,
                        definite: Size::new(true, true),
                    },
                )
                .size;
            known.unwrap_or(measured)
        }
    };
    let final_size = Size::new(
        clamp_opt(final_size.width, min.width, max.width),
        clamp_opt(final_size.height, min.height, max.height),
    );
    let output = e.layout_box(
        id,
        Input {
            known: Size::new(Some(final_size.width), Some(final_size.height)),
            parent: area,
            available: space,
            mode: super::Mode::Layout,
            needs: super::Needs::All,
            sizing: Sizing::Content,
            definite: Size::new(true, height_definite),
        },
    );
    let size = output.size;
    let (ml, mr) = horizontal.margins(size.width);
    let (mt, mb) = vertical.margins(size.height);
    let x = horizontal.position(size.width, (ml, mr));
    let y = vertical.position(size.height, (mt, mb));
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

#[cfg(test)]
mod tests {
    use super::*;

    fn axis(inset: (Option<f32>, Option<f32>), margin: (Option<f32>, Option<f32>)) -> OofAxis {
        OofAxis {
            cb: 100.0,
            inset,
            margin,
            sp: StaticAxis {
                start: 7.0,
                end: 7.0,
                edge: Edge::Start,
                fallback: None,
            },
            align: OofAlign::Normal,
            safe: None,
            inline: true,
            reversed: false,
            scroll: false,
        }
    }

    #[test]
    fn static_position_when_both_insets_auto() {
        let a = axis((None, None), (Some(3.0), Some(0.0)));
        let m = a.margins(20.0);
        assert!((a.position(20.0, m) - 10.0).abs() < 0.01);
    }

    #[test]
    fn end_inset_aligns_to_end() {
        let a = axis((None, Some(10.0)), (Some(0.0), Some(5.0)));
        let m = a.margins(20.0);
        assert!((a.position(20.0, m) - 65.0).abs() < 0.01);
    }

    #[test]
    fn auto_margins_center_between_insets() {
        let a = axis((Some(0.0), Some(0.0)), (None, None));
        let m = a.margins(20.0);
        assert_eq!(m, (40.0, 40.0));
        assert!((a.position(20.0, m) - 40.0).abs() < 0.01);
    }
}
