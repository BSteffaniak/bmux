//! Flex layout (CSS Flexible Box Layout Module Level 1, §9).

use std::sync::Arc;

use bmux_css::properties::ComputedValues;
use bmux_css::properties::keywords::{FlexDirection, FlexWrap};
use bmux_css::properties::values::{AlignKeyword, FlexBasis, Gap, Size as CssSize};

use super::{Constraint, Engine, Hoisted, Input, Mode, Output, Sizing, StaticAlign, positioned};
use crate::boxtree::{BoxId, BoxKind};
use crate::fragment::{Child, Fragment, FragmentKind};
use crate::geom::{AvailableSpace, Axis, Point, Sides, Size, clamp_opt};
use crate::style::{StyleExt, resolve_lp};

const EPSILON: f32 = 0.001;

/// Axis set-up of a flex container.
#[derive(Debug, Clone, Copy)]
pub struct FlexAxes {
    pub main: Axis,
    pub cross: Axis,
    /// Items flow from the main end (physical coordinates decrease).
    pub main_reversed: bool,
    /// Lines stack from the cross end.
    pub cross_reversed: bool,
    pub wrap: bool,
}

pub fn axes(style: &ComputedValues) -> FlexAxes {
    let rtl = style.is_rtl();
    let wrap_reverse = style.reset.flex_wrap == FlexWrap::WrapReverse;
    let (main, reversed) = match style.reset.flex_direction {
        FlexDirection::Row => (Axis::Horizontal, rtl),
        FlexDirection::RowReverse => (Axis::Horizontal, !rtl),
        FlexDirection::Column => (Axis::Vertical, false),
        FlexDirection::ColumnReverse => (Axis::Vertical, true),
    };
    let cross_rtl = main == Axis::Vertical && rtl;
    FlexAxes {
        main,
        cross: main.other(),
        main_reversed: reversed,
        cross_reversed: wrap_reverse != cross_rtl,
        wrap: style.reset.flex_wrap != FlexWrap::Nowrap,
    }
}

/// Resolved alignment of an item in the cross axis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CrossAlign {
    Start,
    End,
    Center,
    Baseline,
    Stretch,
}

#[derive(Debug, Clone)]
struct Item {
    id: BoxId,
    /// Margins (`None` for auto).
    margin: Sides<Option<f32>>,
    /// Margins with auto as zero (updated by auto margin resolution).
    used_margin: Sides,
    pb: Sides,
    min: Size<Option<f32>>,
    max: Size<Option<f32>>,
    preferred: Size<Option<f32>>,
    grow: f32,
    shrink: f32,
    base: f32,
    hypothetical: f32,
    target: f32,
    frozen: bool,
    violation: f32,
    hypothetical_cross: f32,
    cross: f32,
    align: CrossAlign,
    baseline: f32,
    /// Position of the margin box start along main / cross (from the start edges).
    main_pos: f32,
    cross_pos: f32,
    scroll_container: bool,
    ratio: Option<f32>,
}

impl Item {
    fn margin_main(&self, axes: FlexAxes) -> f32 {
        self.used_margin.sum(axes.main)
    }

    fn margin_cross(&self, axes: FlexAxes) -> f32 {
        self.used_margin.sum(axes.cross)
    }

    fn outer_hypothetical(&self, axes: FlexAxes) -> f32 {
        self.hypothetical + self.margin_main(axes)
    }
}

struct Line {
    items: std::ops::Range<usize>,
    cross: f32,
    cross_pos: f32,
    baseline: f32,
}

pub fn resolve_gap(
    gap: &Gap<bmux_css::values::length::ComputedLengthPercentage>,
    basis: Option<f32>,
) -> f32 {
    match gap {
        Gap::Normal => 0.0,
        Gap::LengthPercentage(lp) => resolve_lp(lp, basis).unwrap_or(0.0),
    }
}

fn cross_align(container: &ComputedValues, item: &ComputedValues, axes: FlexAxes) -> CrossAlign {
    let mut keyword = item.reset.align_self.keyword;
    if keyword == AlignKeyword::Auto {
        keyword = container.reset.align_items.keyword;
    }
    let wrap_reverse = container.reset.flex_wrap == FlexWrap::WrapReverse;
    match keyword {
        AlignKeyword::Normal
        | AlignKeyword::Stretch
        | AlignKeyword::Auto
        | AlignKeyword::Legacy => CrossAlign::Stretch,
        AlignKeyword::Center | AlignKeyword::AnchorCenter => CrossAlign::Center,
        AlignKeyword::Baseline | AlignKeyword::LastBaseline => {
            if axes.main == Axis::Horizontal {
                CrossAlign::Baseline
            } else {
                CrossAlign::Start
            }
        }
        AlignKeyword::FlexEnd => CrossAlign::End,
        // `start` / `end` follow the writing mode, not `wrap-reverse`.
        AlignKeyword::Start | AlignKeyword::SelfStart | AlignKeyword::Left => {
            if wrap_reverse {
                CrossAlign::End
            } else {
                CrossAlign::Start
            }
        }
        AlignKeyword::End | AlignKeyword::SelfEnd | AlignKeyword::Right => {
            if wrap_reverse {
                CrossAlign::Start
            } else {
                CrossAlign::End
            }
        }
        AlignKeyword::FlexStart
        | AlignKeyword::SpaceBetween
        | AlignKeyword::SpaceAround
        | AlignKeyword::SpaceEvenly => CrossAlign::Start,
    }
}

/// Content distribution: `(leading space, extra space between items)` for `count` items and
/// `free` space, in flow order from the start edge. `flex-start` / `start` style keywords
/// must already be mapped to `FlexStart` / `FlexEnd`.
pub fn distribute(keyword: AlignKeyword, free: f32, count: usize, safe: bool) -> (f32, f32) {
    #[allow(clippy::cast_precision_loss)]
    // Item counts are small.
    let n = count as f32;
    let spacing = matches!(
        keyword,
        AlignKeyword::SpaceBetween | AlignKeyword::SpaceAround | AlignKeyword::SpaceEvenly
    );
    if free < 0.0 && (safe || spacing) {
        return (0.0, 0.0);
    }
    match keyword {
        AlignKeyword::FlexEnd | AlignKeyword::End | AlignKeyword::SelfEnd | AlignKeyword::Right => {
            (free, 0.0)
        }
        AlignKeyword::Center | AlignKeyword::AnchorCenter => (free / 2.0, 0.0),
        AlignKeyword::SpaceBetween => {
            if free > 0.0 && count > 1 {
                (0.0, free / (n - 1.0))
            } else {
                (0.0, 0.0)
            }
        }
        AlignKeyword::SpaceAround => {
            if free > 0.0 && count > 0 {
                (free / n / 2.0, free / n)
            } else {
                (free / 2.0, 0.0)
            }
        }
        AlignKeyword::SpaceEvenly => {
            if free > 0.0 && count > 0 {
                (free / (n + 1.0), free / (n + 1.0))
            } else {
                (free / 2.0, 0.0)
            }
        }
        _ => (0.0, 0.0),
    }
}

/// Maps `justify-content` to a flow-relative keyword.
fn justify_keyword(style: &ComputedValues, axes: FlexAxes) -> AlignKeyword {
    let flipped = matches!(
        style.reset.flex_direction,
        FlexDirection::RowReverse | FlexDirection::ColumnReverse
    );
    match style.reset.justify_content.keyword {
        AlignKeyword::Left if axes.main == Axis::Horizontal => {
            if axes.main_reversed {
                AlignKeyword::FlexEnd
            } else {
                AlignKeyword::FlexStart
            }
        }
        AlignKeyword::Right if axes.main == Axis::Horizontal => {
            if axes.main_reversed {
                AlignKeyword::FlexStart
            } else {
                AlignKeyword::FlexEnd
            }
        }
        AlignKeyword::Left | AlignKeyword::Right | AlignKeyword::Normal | AlignKeyword::Stretch => {
            AlignKeyword::FlexStart
        }
        AlignKeyword::Start | AlignKeyword::SelfStart => {
            if flipped {
                AlignKeyword::FlexEnd
            } else {
                AlignKeyword::FlexStart
            }
        }
        AlignKeyword::End | AlignKeyword::SelfEnd => {
            if flipped {
                AlignKeyword::FlexStart
            } else {
                AlignKeyword::FlexEnd
            }
        }
        other => other,
    }
}

const fn gaps_between(count: usize) -> f32 {
    #[allow(clippy::cast_precision_loss)]
    // Counts are small.
    let gaps = count.saturating_sub(1) as f32;
    gaps
}

/// Lays out a flex container.
#[allow(clippy::too_many_lines)]
// The flex algorithm is one long sequence of spec steps sharing state.
pub fn layout_flex(e: &mut Engine<'_>, id: BoxId, input: Input) -> Output {
    let tree = e.tree;
    let container = tree.get(id);
    let style = &container.style;
    let axes = axes(style);
    let own = e.own_sizes(id, &input);
    let padding = style.padding(input.parent.width);
    let border = style.border();
    let pb = padding + border;
    let gutter = style.scrollbar_gutter(e.config.scrollbar_width);
    let pb_sum = Size::new(
        pb.horizontal() + gutter.width,
        pb.vertical() + gutter.height,
    );
    let container_margin = style.margin_or_zero(input.parent.width);

    // Container border-box sizes known up front.
    let mut border_width = own
        .preferred
        .width
        .map(|w| clamp_opt(w, own.min.width, own.max.width).max(pb_sum.width));
    if border_width.is_none()
        && input.available.width.is_definite()
        && input.sizing == Sizing::Inherent
    {
        border_width = Some(e.resolve_inline_size(id, &input, &own).max(pb_sum.width));
    }
    let border_height = own
        .preferred
        .height
        .map(|h| clamp_opt(h, own.min.height, own.max.height).max(pb_sum.height));
    let inner = Size::new(
        border_width.map(|w| (w - pb_sum.width).max(0.0)),
        border_height.map(|h| (h - pb_sum.height).max(0.0)),
    );
    let min_inner = Size::new(
        own.min.width.map(|v| (v - pb_sum.width).max(0.0)),
        own.min.height.map(|v| (v - pb_sum.height).max(0.0)),
    );
    let max_inner = Size::new(
        own.max.width.map(|v| (v - pb_sum.width).max(0.0)),
        own.max.height.map(|v| (v - pb_sum.height).max(0.0)),
    );
    let available_inner = Size::new(
        inner.width.map_or_else(
            || {
                input
                    .available
                    .width
                    .shrink(pb_sum.width + container_margin.horizontal())
            },
            AvailableSpace::Definite,
        ),
        inner.height.map_or_else(
            || {
                input
                    .available
                    .height
                    .shrink(pb_sum.height + container_margin.vertical())
            },
            AvailableSpace::Definite,
        ),
    );
    let main_gap = resolve_gap(
        if axes.main == Axis::Horizontal {
            &style.reset.column_gap
        } else {
            &style.reset.row_gap
        },
        inner.get(axes.main),
    );
    let cross_gap = resolve_gap(
        if axes.main == Axis::Horizontal {
            &style.reset.row_gap
        } else {
            &style.reset.column_gap
        },
        inner.get(axes.cross),
    );

    // Items in order-modified document order; absolutely positioned children aside.
    let mut children: Vec<(i32, usize, BoxId)> = Vec::new();
    let mut absolutes: Vec<BoxId> = Vec::new();
    for (index, &child) in container.children.iter().enumerate() {
        let c = tree.get(child);
        if c.style.is_absolutely_positioned() {
            absolutes.push(child);
        } else {
            children.push((c.style.reset.order, index, child));
        }
    }
    children.sort_by_key(|&(order, index, _)| (order, index));

    let cb = inner;
    let mut items: Vec<Item> = Vec::with_capacity(children.len());
    for &(_, _, child) in &children {
        let cs = &tree.get(child).style;
        let margin = cs.margin(inner.width);
        let probe = Input::layout(Size::NONE, cb, available_inner);
        let item_own = e.own_sizes(child, &probe);
        items.push(Item {
            id: child,
            margin,
            used_margin: margin.map(|m| m.unwrap_or(0.0)),
            pb: cs.padding_border(inner.width),
            min: item_own.min,
            max: item_own.max,
            preferred: item_own.preferred,
            grow: cs.reset.flex_grow,
            shrink: cs.reset.flex_shrink,
            base: 0.0,
            hypothetical: 0.0,
            target: 0.0,
            frozen: false,
            violation: 0.0,
            hypothetical_cross: 0.0,
            cross: 0.0,
            align: cross_align(style, cs, axes),
            baseline: 0.0,
            main_pos: 0.0,
            cross_pos: 0.0,
            scroll_container: cs.is_scroll_container(),
            ratio: cs.ratio(),
        });
    }

    // The definite cross size an item gets when stretched in a single-line container.
    let stretch_cross = |item: &Item| -> Option<f32> {
        if item.align == CrossAlign::Stretch
            && item.preferred.get(axes.cross).is_none()
            && item.margin.start(axes.cross).is_some()
            && item.margin.end(axes.cross).is_some()
            && !axes.wrap
        {
            inner.get(axes.cross).map(|c| {
                clamp_opt(
                    c - item.used_margin.sum(axes.cross),
                    item.min.get(axes.cross),
                    item.max.get(axes.cross),
                )
                .max(item.pb.sum(axes.cross))
            })
        } else {
            None
        }
    };

    // §9.2.3 flex base size and hypothetical main size.
    let main_space = available_inner.get(axes.main);
    for item in &mut items {
        let c = tree.get(item.id);
        let cs = &c.style;
        let main_pb = item.pb.sum(axes.main);
        let basis = match &cs.reset.flex_basis {
            FlexBasis::Size(CssSize::LengthPercentage(lp)) => resolve_lp(lp, inner.get(axes.main))
                .map(|v| {
                    if cs.is_border_box() {
                        v.max(main_pb)
                    } else {
                        v + main_pb
                    }
                }),
            FlexBasis::Size(CssSize::Auto) => item.preferred.get(axes.main),
            _ => None,
        };
        let cross_known = item
            .preferred
            .get(axes.cross)
            .or_else(|| stretch_cross(item));
        let base = if let Some(basis) = basis {
            basis
        } else if let (Some(ratio), Some(cross)) = (item.ratio, cross_known) {
            let cross_pb = item.pb.sum(axes.cross);
            let content_cross = if cs.is_border_box() {
                cross
            } else {
                cross - cross_pb
            };
            let content_main = if axes.main == Axis::Horizontal {
                content_cross * ratio
            } else {
                content_cross / ratio
            };
            if cs.is_border_box() {
                content_main
            } else {
                content_main + main_pb
            }
        } else if axes.main == Axis::Horizontal {
            let space = match main_space {
                AvailableSpace::MinContent => AvailableSpace::MinContent,
                _ => AvailableSpace::MaxContent,
            };
            if matches!(c.kind, BoxKind::Replaced(_)) || cross_known.is_some() {
                let measure = Input {
                    known: Size::new(None, cross_known),
                    parent: cb,
                    available: Size::new(space, available_inner.height),
                    mode: Mode::Size,
                    sizing: Sizing::Content,
                };
                e.layout_box(item.id, measure).size.width
            } else {
                e.intrinsic(
                    item.id,
                    if space == AvailableSpace::MinContent {
                        Constraint::Min
                    } else {
                        Constraint::Max
                    },
                )
            }
        } else {
            let width = cross_known.unwrap_or_else(|| {
                let measure = Input::size(
                    Size::NONE,
                    cb,
                    Size::new(available_inner.width, AvailableSpace::MaxContent),
                );
                e.layout_box(item.id, measure).size.width
            });
            let measure = Input {
                known: Size::new(Some(width), None),
                parent: cb,
                available: Size::new(AvailableSpace::Definite(width), main_space),
                mode: Mode::Size,
                sizing: Sizing::Content,
            };
            e.layout_box(item.id, measure).size.height
        };
        item.base = base.max(main_pb);
        // Automatic minimum size (§4.5).
        let min_main =
            match item.min.get(axes.main) {
                Some(min) => Some(min),
                None if is_auto_min(cs, axes.main) && !item.scroll_container => Some(
                    automatic_min(e, item, axes, cb, available_inner, cross_known),
                ),
                None => None,
            };
        item.min.set(axes.main, min_main);
        item.hypothetical = clamp_opt(item.base, min_main, item.max.get(axes.main)).max(main_pb);
    }

    // The container's inner main size.
    let inner_main = match inner.get(axes.main) {
        Some(main) => main,
        None if axes.main == Axis::Horizontal => {
            intrinsic_main(e, &items, axes, main_gap, input.available.width)
        }
        None => {
            let total: f32 = main_gap.mul_add(
                gaps_between(items.len()),
                items
                    .iter()
                    .map(|i| i.outer_hypothetical(axes))
                    .sum::<f32>(),
            );
            total
        }
    };
    let inner_main = clamp_opt(
        inner_main,
        min_inner.get(axes.main),
        max_inner.get(axes.main),
    );
    let line_space = match inner.get(axes.main) {
        Some(main) => AvailableSpace::Definite(main),
        None if axes.main == Axis::Vertical => match main_space {
            AvailableSpace::Definite(_) if max_inner.height.is_some() => {
                AvailableSpace::Definite(inner_main)
            }
            AvailableSpace::Definite(space) => AvailableSpace::Definite(space),
            other => other,
        },
        None => match input.available.width {
            AvailableSpace::MinContent => AvailableSpace::MinContent,
            AvailableSpace::MaxContent => AvailableSpace::MaxContent,
            AvailableSpace::Definite(_) => AvailableSpace::Definite(inner_main),
        },
    };

    // §9.3 collect lines.
    let mut lines: Vec<Line> = Vec::new();
    let mut start = 0;
    while start < items.len() {
        let mut end = start;
        let mut used = 0.0;
        while end < items.len() {
            let size = items[end].outer_hypothetical(axes);
            let gap = if end > start { main_gap } else { 0.0 };
            if axes.wrap && end > start {
                let breaks = match line_space {
                    AvailableSpace::Definite(space) => used + gap + size > space + EPSILON,
                    AvailableSpace::MinContent => true,
                    AvailableSpace::MaxContent => false,
                };
                if breaks {
                    break;
                }
            }
            used += gap + size;
            end += 1;
        }
        lines.push(Line {
            items: start..end,
            cross: 0.0,
            cross_pos: 0.0,
            baseline: 0.0,
        });
        start = end;
    }

    // For a column container with an indefinite height, the main size is the longest line.
    let inner_main = if inner.get(axes.main).is_none() && axes.main == Axis::Vertical {
        let longest = lines
            .iter()
            .map(|l| {
                main_gap.mul_add(
                    gaps_between(l.items.len()),
                    items[l.items.clone()]
                        .iter()
                        .map(|i| i.outer_hypothetical(axes))
                        .sum::<f32>(),
                )
            })
            .fold(0.0f32, f32::max);
        clamp_opt(longest, min_inner.height, max_inner.height)
    } else {
        inner_main
    };

    // §9.7 resolve flexible lengths.
    for line in &lines {
        resolve_flexible_lengths(&mut items[line.items.clone()], axes, inner_main, main_gap);
    }

    // §9.4 hypothetical cross sizes.
    for item in &mut items {
        let known_main = Some(item.target);
        let cross = match item.preferred.get(axes.cross) {
            Some(cross) if item.ratio.is_none() || item.preferred.get(axes.main).is_some() => cross,
            Some(cross) => cross,
            None => measure_cross(e, item, axes, cb, available_inner, known_main),
        };
        item.hypothetical_cross =
            clamp_opt(cross, item.min.get(axes.cross), item.max.get(axes.cross))
                .max(item.pb.sum(axes.cross));
        if item.align == CrossAlign::Baseline {
            let out = e.layout_box(
                item.id,
                Input::size(
                    Size::from_main_cross(axes.main, known_main, Some(item.hypothetical_cross)),
                    cb,
                    available_inner,
                ),
            );
            item.baseline = out
                .first_baseline
                .unwrap_or_else(|| out.size.get(axes.cross));
        }
    }

    // Line cross sizes.
    let single_line = !axes.wrap;
    for line in &mut lines {
        let mut max_above: f32 = 0.0;
        let mut max_below: f32 = 0.0;
        let mut largest: f32 = 0.0;
        for item in &items[line.items.clone()] {
            let outer = item.hypothetical_cross + item.margin_cross(axes);
            let auto_margin =
                item.margin.start(axes.cross).is_none() || item.margin.end(axes.cross).is_none();
            if item.align == CrossAlign::Baseline && !auto_margin {
                let above = item.baseline + item.used_margin.start(axes.cross);
                max_above = max_above.max(above);
                max_below = max_below.max(outer - above);
            } else {
                largest = largest.max(outer);
            }
        }
        line.baseline = max_above;
        line.cross = largest.max(max_above + max_below);
        if single_line && let Some(cross) = inner.get(axes.cross) {
            line.cross = cross;
        }
    }
    let lines_cross: f32 = cross_gap.mul_add(
        gaps_between(lines.len()),
        lines.iter().map(|l| l.cross).sum::<f32>(),
    );
    let inner_cross = clamp_opt(
        inner.get(axes.cross).unwrap_or(lines_cross),
        min_inner.get(axes.cross),
        max_inner.get(axes.cross),
    );
    if single_line && let Some(line) = lines.first_mut() {
        line.cross = inner_cross;
    }

    // §9.6 align-content.
    let content_align = style.reset.align_content;
    let wrap_reverse = style.reset.flex_wrap == FlexWrap::WrapReverse;
    let mut align_keyword = content_align.keyword;
    if align_keyword == AlignKeyword::Normal {
        align_keyword = AlignKeyword::Stretch;
    }
    let free_cross = inner_cross - lines_cross;
    if !single_line
        && align_keyword == AlignKeyword::Stretch
        && free_cross > 0.0
        && !lines.is_empty()
    {
        #[allow(clippy::cast_precision_loss)]
        // Line counts are small.
        let extra = free_cross / lines.len() as f32;
        for line in &mut lines {
            line.cross += extra;
        }
    }
    let (lead, between) = if single_line {
        (0.0, 0.0)
    } else {
        let keyword = match align_keyword {
            AlignKeyword::Start if wrap_reverse => AlignKeyword::FlexEnd,
            AlignKeyword::End if wrap_reverse => AlignKeyword::FlexStart,
            AlignKeyword::Stretch | AlignKeyword::Left | AlignKeyword::Start => {
                AlignKeyword::FlexStart
            }
            AlignKeyword::End | AlignKeyword::Right => AlignKeyword::FlexEnd,
            other => other,
        };
        let free = cross_gap.mul_add(
            -gaps_between(lines.len()),
            inner_cross - lines.iter().map(|l| l.cross).sum::<f32>(),
        );
        distribute(keyword, free, lines.len(), content_align.safe)
    };
    let mut cursor = lead;
    for line in &mut lines {
        line.cross_pos = cursor;
        cursor += line.cross + between + cross_gap;
    }

    // Stretch and cross alignment.
    for line in &lines {
        for item in &mut items[line.items.clone()] {
            let auto_start = item.margin.start(axes.cross).is_none();
            let auto_end = item.margin.end(axes.cross).is_none();
            item.cross = item.hypothetical_cross;
            if item.align == CrossAlign::Stretch
                && item.preferred.get(axes.cross).is_none()
                && !auto_start
                && !auto_end
            {
                item.cross = clamp_opt(
                    line.cross - item.margin_cross(axes),
                    item.min.get(axes.cross),
                    item.max.get(axes.cross),
                )
                .max(item.pb.sum(axes.cross));
            }
            let outer = item.cross + item.margin_cross(axes);
            let free = line.cross - outer;
            let offset = if auto_start || auto_end {
                if free > 0.0 {
                    match (auto_start, auto_end) {
                        (true, true) => {
                            item.used_margin.set_start(axes.cross, free / 2.0);
                            item.used_margin.set_end(axes.cross, free / 2.0);
                        }
                        (true, false) => item.used_margin.set_start(axes.cross, free),
                        _ => item.used_margin.set_end(axes.cross, free),
                    }
                }
                0.0
            } else {
                match item.align {
                    CrossAlign::Start | CrossAlign::Stretch => 0.0,
                    CrossAlign::End => free,
                    CrossAlign::Center => free / 2.0,
                    CrossAlign::Baseline => {
                        line.baseline - item.baseline - item.used_margin.start(axes.cross)
                    }
                }
            };
            item.cross_pos = line.cross_pos + offset;
        }
    }

    // §9.5 main-axis alignment.
    let justify = justify_keyword(style, axes);
    let justify_safe = style.reset.justify_content.safe;
    for line in &lines {
        let line_items = &mut items[line.items.clone()];
        let used: f32 = main_gap.mul_add(
            gaps_between(line_items.len()),
            line_items
                .iter()
                .map(|i| i.target + i.margin_main(axes))
                .sum::<f32>(),
        );
        let free = inner_main - used;
        let auto_count: usize = line_items
            .iter()
            .map(|i| {
                usize::from(i.margin.start(axes.main).is_none())
                    + usize::from(i.margin.end(axes.main).is_none())
            })
            .sum();
        let (lead, between) = if auto_count > 0 {
            if free > 0.0 {
                #[allow(clippy::cast_precision_loss)]
                // Counts are small.
                let each = free / auto_count as f32;
                for item in line_items.iter_mut() {
                    if item.margin.start(axes.main).is_none() {
                        item.used_margin.set_start(axes.main, each);
                    }
                    if item.margin.end(axes.main).is_none() {
                        item.used_margin.set_end(axes.main, each);
                    }
                }
            }
            (0.0, 0.0)
        } else {
            distribute(justify, free, line_items.len(), justify_safe)
        };
        let mut cursor = lead;
        for item in line_items.iter_mut() {
            item.main_pos = cursor;
            cursor += item.target + item.margin_main(axes) + between + main_gap;
        }
    }

    // Container size.
    let content = Size::from_main_cross(axes.main, inner_main, inner_cross);
    let border_size = Size::new(
        border_width.unwrap_or_else(|| {
            clamp_opt(content.width + pb_sum.width, own.min.width, own.max.width)
        }),
        border_height.unwrap_or_else(|| {
            clamp_opt(
                content.height + pb_sum.height,
                own.min.height,
                own.max.height,
            )
        }),
    );
    let inner_size = Size::new(
        (border_size.width - pb_sum.width).max(0.0),
        (border_size.height - pb_sum.height).max(0.0),
    );
    let inner_main_final = inner_size.get(axes.main);
    let inner_cross_final = inner_size.get(axes.cross);
    let cb_final = Size::new(Some(inner_size.width), Some(inner_size.height));
    let items_cb = Size::new(inner.width.or(Some(inner_size.width)), inner.height);
    let _ = cb_final;

    // Final layout of items.
    let mut first_baseline: Option<f32> = None;
    let mut fallback_baseline: Option<f32> = None;
    let mut fragment_children: Vec<Child> = Vec::new();
    let mut hoisted: Vec<Hoisted> = Vec::new();
    let content_origin = Point::new(pb.left, pb.top);
    for (line_index, line) in lines.iter().enumerate() {
        for item in &items[line.items.clone()] {
            let size = Size::from_main_cross(axes.main, item.target, item.cross);
            let main_start = item.main_pos + item.used_margin.start(axes.main);
            let cross_start = item.cross_pos + item.used_margin.start(axes.cross);
            let main_phys = if axes.main_reversed {
                inner_main_final - main_start - item.target
            } else {
                main_start
            };
            let cross_phys = if axes.cross_reversed {
                inner_cross_final - cross_start - item.cross
            } else {
                cross_start
            };
            let local = match axes.main {
                Axis::Horizontal => Point::new(main_phys, cross_phys),
                Axis::Vertical => Point::new(cross_phys, main_phys),
            };
            let offset = content_origin + local;
            let item_input = Input {
                known: Size::new(Some(size.width), Some(size.height)),
                parent: items_cb,
                available: Size::new(
                    AvailableSpace::Definite(size.width),
                    AvailableSpace::Definite(size.height),
                ),
                mode: input.mode,
                sizing: Sizing::Inherent,
            };
            let output = e.layout_box(item.id, item_input);
            let baseline = output.first_baseline.map(|b| offset.y + b);
            if line_index == 0 {
                if item.align == CrossAlign::Baseline && first_baseline.is_none() {
                    first_baseline = baseline;
                }
                if fallback_baseline.is_none() {
                    fallback_baseline = baseline.or(Some(offset.y + output.size.height));
                }
            }
            if let Some(fragment) = output.fragment {
                let relative = tree.get(item.id).style.relative_offset(items_cb);
                let placed = offset + relative;
                let mut fragment = (*fragment).clone();
                fragment.margin = item.used_margin;
                hoisted.extend(output.hoisted.iter().map(|h| h.translated(placed)));
                fragment_children.push(Child {
                    offset: placed,
                    fragment: Arc::new(fragment),
                });
            }
        }
    }
    let first_baseline = first_baseline.or(fallback_baseline);
    if input.mode == Mode::Size {
        return Output {
            size: border_size,
            first_baseline,
            last_baseline: first_baseline,
            fragment: None,
            hoisted: Vec::new(),
        };
    }

    // Absolutely positioned children: static position as if the sole item (§4.1).
    for abs in absolutes {
        let abs_style = &tree.get(abs).style;
        let main_fraction = match justify {
            AlignKeyword::FlexEnd => 1.0,
            AlignKeyword::Center | AlignKeyword::SpaceAround | AlignKeyword::SpaceEvenly => 0.5,
            _ => 0.0,
        };
        let main_fraction = if axes.main_reversed {
            1.0 - main_fraction
        } else {
            main_fraction
        };
        let cross_fraction = match cross_align(style, abs_style, axes) {
            CrossAlign::End => 1.0,
            CrossAlign::Center => 0.5,
            _ => 0.0,
        };
        let cross_fraction = if axes.cross_reversed {
            1.0 - cross_fraction
        } else {
            cross_fraction
        };
        let (x, y) = match axes.main {
            Axis::Horizontal => (main_fraction, cross_fraction),
            Axis::Vertical => (cross_fraction, main_fraction),
        };
        hoisted.push(Hoisted {
            id: abs,
            static_pos: content_origin,
            align: Some(StaticAlign {
                area: inner_size,
                x,
                y,
            }),
        });
    }

    let mut fragment = Fragment::new(FragmentKind::Box, border_size);
    fragment.box_id = Some(id);
    fragment.node = container.node;
    fragment.padding = padding;
    fragment.border = border;
    fragment.margin = container_margin;
    fragment.children = fragment_children;
    fragment.baseline = first_baseline;
    fragment.flags.scroll_container = style.is_scroll_container();
    let remaining = positioned::layout_hoisted(e, id, &mut fragment, hoisted);
    fragment.compute_overflow();
    Output {
        size: border_size,
        first_baseline,
        last_baseline: first_baseline,
        fragment: Some(Arc::new(fragment)),
        hoisted: remaining,
    }
}

fn is_auto_min(style: &ComputedValues, axis: Axis) -> bool {
    let value = match axis {
        Axis::Horizontal => &style.reset.min_width,
        Axis::Vertical => &style.reset.min_height,
    };
    matches!(value, CssSize::Auto)
}

/// The content-based minimum size of a flex item (§4.5).
fn automatic_min(
    e: &mut Engine<'_>,
    item: &Item,
    axes: FlexAxes,
    cb: Size<Option<f32>>,
    available: Size<AvailableSpace>,
    cross_known: Option<f32>,
) -> f32 {
    let main_pb = item.pb.sum(axes.main);
    let mut content = if axes.main == Axis::Horizontal {
        match cross_known {
            Some(cross) if item.ratio.is_some() => {
                let input = Input {
                    known: Size::new(None, Some(cross)),
                    parent: cb,
                    available: Size::new(AvailableSpace::MinContent, available.height),
                    mode: Mode::Size,
                    sizing: Sizing::Content,
                };
                e.layout_box(item.id, input).size.width
            }
            _ => e.intrinsic(item.id, Constraint::Min),
        }
    } else {
        let width = cross_known.unwrap_or_else(|| {
            let measure = Input::size(
                Size::NONE,
                cb,
                Size::new(available.width, AvailableSpace::MaxContent),
            );
            e.layout_box(item.id, measure).size.width
        });
        let input = Input {
            known: Size::new(Some(width), None),
            parent: cb,
            available: Size::new(AvailableSpace::Definite(width), AvailableSpace::MinContent),
            mode: Mode::Size,
            sizing: Sizing::Content,
        };
        e.layout_box(item.id, input).size.height
    };
    if let (Some(ratio), Some(_)) = (item.ratio, cross_known) {
        // Limits transferred from the cross min / max.
        let to_main = |v: f32| {
            if axes.main == Axis::Horizontal {
                v * ratio
            } else {
                v / ratio
            }
        };
        if let Some(max) = item.max.get(axes.cross) {
            content = content.min(to_main(max));
        }
        if let Some(min) = item.min.get(axes.cross) {
            content = content.max(to_main(min));
        }
    }
    if let Some(max) = item.max.get(axes.main) {
        content = content.min(max);
    }
    let specified = item.preferred.get(axes.main);
    let transferred = match (item.ratio, cross_known) {
        (Some(ratio), Some(cross)) if specified.is_none() => {
            Some(if axes.main == Axis::Horizontal {
                cross * ratio
            } else {
                cross / ratio
            })
        }
        _ => None,
    };
    let value = match (specified, transferred) {
        (Some(s), _) => s.min(content),
        (None, Some(t)) => t.min(content),
        (None, None) => content,
    };
    let value = item.max.get(axes.main).map_or(value, |m| value.min(m));
    value.max(main_pb)
}

/// The max- / min-content main size of a row container: the sum of item contributions on
/// one line, or the largest contribution when wrapping under a min-content constraint.
fn intrinsic_main(
    e: &mut Engine<'_>,
    items: &[Item],
    axes: FlexAxes,
    gap: f32,
    space: AvailableSpace,
) -> f32 {
    let constraint = match space {
        AvailableSpace::MinContent => Constraint::Min,
        _ => Constraint::Max,
    };
    let mut sum = 0.0;
    let mut largest: f32 = 0.0;
    for item in items {
        let contribution = item_contribution(e, item, axes, constraint);
        sum += contribution;
        largest = largest.max(contribution);
    }
    if axes.wrap && constraint == Constraint::Min {
        largest
    } else {
        gap.mul_add(gaps_between(items.len()), sum)
    }
}

/// The outer main-size contribution of an item (§9.9.1), limited by its flex base size when
/// it cannot grow or shrink.
fn item_contribution(
    e: &mut Engine<'_>,
    item: &Item,
    axes: FlexAxes,
    constraint: Constraint,
) -> f32 {
    let margin = item.used_margin.sum(axes.main);
    let content = item
        .preferred
        .get(axes.main)
        .unwrap_or_else(|| e.intrinsic(item.id, constraint));
    let mut size = clamp_opt(content, item.min.get(axes.main), item.max.get(axes.main));
    if item.grow <= 0.0 {
        size = size.min(item.hypothetical);
    }
    if item.shrink <= 0.0 {
        size = size.max(item.hypothetical);
    }
    size.max(item.pb.sum(axes.main)) + margin
}

fn measure_cross(
    e: &mut Engine<'_>,
    item: &Item,
    axes: FlexAxes,
    cb: Size<Option<f32>>,
    available: Size<AvailableSpace>,
    known_main: Option<f32>,
) -> f32 {
    let available_cross = available.get(axes.cross);
    let input = Input {
        known: Size::from_main_cross(axes.main, known_main, None),
        parent: cb,
        available: Size::from_main_cross(
            axes.main,
            known_main.map_or_else(|| available.get(axes.main), AvailableSpace::Definite),
            available_cross,
        ),
        mode: Mode::Size,
        sizing: Sizing::Inherent,
    };
    e.layout_box(item.id, input).size.get(axes.cross)
}

/// §9.7 Resolving flexible lengths for one line.
fn resolve_flexible_lengths(items: &mut [Item], axes: FlexAxes, inner_main: f32, gap: f32) {
    let gaps = gap * gaps_between(items.len());
    let hypothetical_sum: f32 = items
        .iter()
        .map(|i| i.outer_hypothetical(axes))
        .sum::<f32>()
        + gaps;
    let growing = hypothetical_sum < inner_main;
    for item in items.iter_mut() {
        item.target = item.hypothetical;
        item.frozen = false;
        let factor = if growing { item.grow } else { item.shrink };
        if factor <= 0.0
            || (growing && item.base > item.hypothetical + EPSILON)
            || (!growing && item.base < item.hypothetical - EPSILON)
        {
            item.frozen = true;
        }
    }
    let outer_used = |items: &[Item]| -> f32 {
        items
            .iter()
            .map(|i| (if i.frozen { i.target } else { i.base }) + i.margin_main(axes))
            .sum::<f32>()
            + gaps
    };
    let initial_free = inner_main - outer_used(items);
    for _ in 0..=items.len() {
        if items.iter().all(|i| i.frozen) {
            break;
        }
        let mut free = inner_main - outer_used(items);
        let factor_sum: f32 = items
            .iter()
            .filter(|i| !i.frozen)
            .map(|i| if growing { i.grow } else { i.shrink })
            .sum();
        if factor_sum < 1.0 {
            let scaled = initial_free * factor_sum;
            if scaled.abs() < free.abs() {
                free = scaled;
            }
        }
        if free.is_finite() && free.abs() > EPSILON {
            if growing {
                for item in items.iter_mut().filter(|i| !i.frozen) {
                    item.target = item.base + free * item.grow / factor_sum;
                }
            } else {
                let scaled_sum: f32 = items
                    .iter()
                    .filter(|i| !i.frozen)
                    .map(|i| i.shrink * (i.base - i.pb.sum(axes.main)).max(0.0))
                    .sum();
                for item in items.iter_mut().filter(|i| !i.frozen) {
                    let scaled = item.shrink * (item.base - item.pb.sum(axes.main)).max(0.0);
                    item.target = if scaled_sum > 0.0 {
                        item.base + free * scaled / scaled_sum
                    } else {
                        item.base
                    };
                }
            }
        } else {
            for item in items.iter_mut().filter(|i| !i.frozen) {
                item.target = item.base;
            }
        }
        // Fix min / max violations.
        let mut total = 0.0;
        for item in items.iter_mut().filter(|i| !i.frozen) {
            let clamped = clamp_opt(
                item.target,
                item.min.get(axes.main),
                item.max.get(axes.main),
            )
            .max(item.pb.sum(axes.main));
            item.violation = clamped - item.target;
            item.target = clamped;
            total += item.violation;
        }
        for item in items.iter_mut().filter(|i| !i.frozen) {
            let freeze = if total.abs() < EPSILON {
                true
            } else if total > 0.0 {
                item.violation > 0.0
            } else {
                item.violation < 0.0
            };
            if freeze {
                item.frozen = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distribute_space_between_and_evenly() {
        assert_eq!(
            distribute(AlignKeyword::SpaceBetween, 30.0, 4, false),
            (0.0, 10.0)
        );
        assert_eq!(
            distribute(AlignKeyword::SpaceEvenly, 30.0, 2, false),
            (10.0, 10.0)
        );
        assert_eq!(
            distribute(AlignKeyword::SpaceAround, 40.0, 2, false),
            (10.0, 20.0)
        );
        assert_eq!(distribute(AlignKeyword::Center, -10.0, 1, true), (0.0, 0.0));
    }
}
