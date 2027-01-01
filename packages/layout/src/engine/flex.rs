//! Flex layout (CSS Flexible Box Layout Module Level 1, §9, with the `flex-wrap: balance`
//! line breaking of Level 2).
//!
//! The algorithm follows the spec's steps closely: flex base sizes and hypothetical main
//! sizes (§9.2), line collection (§9.3), the container's intrinsic main size (§9.9.1),
//! flexible lengths (§9.7), hypothetical cross sizes and baselines (§9.4), line cross sizes
//! and `align-content: stretch`, main-axis distribution with auto margins (§9.5), cross-axis
//! alignment (§9.6) and the final layout of every item.

mod balance;

use std::sync::Arc;

use bmux_css::properties::ComputedValues;
use bmux_css::properties::keywords::{FlexDirection, Overflow};
use bmux_css::properties::values::{AlignKeyword, FlexBasis, Gap, Size as CssSize};
use bmux_css::values::length::ComputedLengthPercentage;

use super::{
    Engine, Hoisted, Input, Mode, Needs, Output, Sizing, StaticAlign, apply_ratio,
    child_first_baseline, positioned,
};
use crate::boxtree::BoxId;
use crate::fragment::{Child, Fragment, FragmentKind};
use crate::geom::{AvailableSpace, Axis, Point, Sides, Size, clamp_opt};
use crate::style::{StyleExt, resolve_lp};

type Lp = ComputedLengthPercentage;

/// Resolves a `gap` against a basis (`normal` is zero).
pub fn resolve_gap(gap: &Gap<Lp>, basis: Option<f32>) -> f32 {
    match gap {
        Gap::Normal => 0.0,
        Gap::LengthPercentage(lp) => resolve_lp(lp, basis).unwrap_or(0.0),
    }
}

/// How an intrinsic sizing keyword (`min-content`, `max-content`, `fit-content`, `stretch`)
/// resolves.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum KeywordSize {
    /// Measure the box under this available space (for the border box).
    Measure(AvailableSpace),
    /// An exact border-box size.
    Exact(f32),
}

/// Resolves a sizing keyword given the stretch-fit size and the percentage basis.
pub fn sizing_keyword(
    size: &CssSize<Lp>,
    stretch: Option<f32>,
    basis: Option<f32>,
) -> Option<KeywordSize> {
    match size {
        CssSize::MinContent => Some(KeywordSize::Measure(AvailableSpace::MinContent)),
        CssSize::MaxContent => Some(KeywordSize::Measure(AvailableSpace::MaxContent)),
        CssSize::FitContent(Some(lp)) => {
            resolve_lp(lp, basis).map(|v| KeywordSize::Measure(AvailableSpace::Definite(v)))
        }
        CssSize::FitContent(None) => {
            stretch.map(|v| KeywordSize::Measure(AvailableSpace::Definite(v)))
        }
        CssSize::Stretch => stretch.map(KeywordSize::Exact),
        _ => None,
    }
}

/// Whether a size is a sizing keyword.
pub const fn is_keyword(size: &CssSize<Lp>) -> bool {
    matches!(
        size,
        CssSize::MinContent | CssSize::MaxContent | CssSize::FitContent(_) | CssSize::Stretch
    )
}

/// Main / cross axis set-up.
#[derive(Debug, Clone, Copy)]
struct Dir {
    row: bool,
    reverse: bool,
    main: Axis,
    cross: Axis,
}

impl Dir {
    fn of(style: &ComputedValues) -> Self {
        let (row, reverse) = match style.reset.flex_direction {
            FlexDirection::Row => (true, false),
            FlexDirection::RowReverse => (true, true),
            FlexDirection::Column => (false, false),
            FlexDirection::ColumnReverse => (false, true),
        };
        let main = if row {
            Axis::Horizontal
        } else {
            Axis::Vertical
        };
        Self {
            row,
            reverse,
            main,
            cross: main.other(),
        }
    }

    const fn size<T: Copy>(self, main: T, cross: T) -> Size<T> {
        Size::from_main_cross(self.main, main, cross)
    }
}

/// Resolved self-alignment of an item in the cross axis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Align {
    keyword: AlignKeyword,
    safe: bool,
}

/// Resolves `align-self` / `align-items` for an item (`normal` as `stretch`, `self-*`
/// against the item's direction in a column container).
fn item_align(container: &ComputedValues, item: &ComputedValues, dir: Dir) -> Align {
    let own = item.reset.align_self;
    let chosen = if own.keyword == AlignKeyword::Auto {
        container.reset.align_items
    } else {
        own
    };
    let flip = !dir.row && item.is_rtl() != container.is_rtl();
    let rtl = container.is_rtl();
    let keyword = match chosen.keyword {
        AlignKeyword::Normal | AlignKeyword::Auto | AlignKeyword::Legacy => AlignKeyword::Stretch,
        AlignKeyword::SelfStart => {
            if flip {
                AlignKeyword::End
            } else {
                AlignKeyword::Start
            }
        }
        AlignKeyword::SelfEnd => {
            if flip {
                AlignKeyword::Start
            } else {
                AlignKeyword::End
            }
        }
        AlignKeyword::Left if !dir.row => {
            if rtl {
                AlignKeyword::End
            } else {
                AlignKeyword::Start
            }
        }
        AlignKeyword::Right if !dir.row => {
            if rtl {
                AlignKeyword::Start
            } else {
                AlignKeyword::End
            }
        }
        AlignKeyword::Left | AlignKeyword::Right => AlignKeyword::Start,
        AlignKeyword::LastBaseline => AlignKeyword::End,
        AlignKeyword::AnchorCenter => AlignKeyword::Center,
        AlignKeyword::SpaceBetween | AlignKeyword::SpaceAround | AlignKeyword::SpaceEvenly => {
            AlignKeyword::FlexStart
        }
        other => other,
    };
    Align {
        keyword,
        safe: chosen.safe,
    }
}

#[derive(Debug, Clone)]
struct Item {
    id: BoxId,
    /// Border-box preferred size (percentages against the definite inner size).
    size: Size<Option<f32>>,
    size_style: Size<CssSize<Lp>>,
    min_size: Size<Option<f32>>,
    max_size: Size<Option<f32>>,
    ratio: Option<f32>,
    border_box: bool,
    align: Align,
    scroll: Size<bool>,
    shrink: f32,
    grow: f32,
    basis_definite: bool,
    min_main: f32,
    relative: Size,
    margin: Sides,
    margin_auto: Sides<bool>,
    pb: Sides,
    basis: f32,
    inner_basis: f32,
    violation: f32,
    frozen: bool,
    content_fraction: f32,
    hyp_inner: Size,
    hyp_outer: Size,
    target: Size,
    outer_target: Size,
    baseline: f32,
    offset_main: f32,
    offset_cross: f32,
    // Final placement (border-box offset within the container).
    location: Point,
    fragment: Option<Arc<Fragment>>,
    hoisted: Vec<Hoisted>,
}

impl Item {
    const fn is_scroll_container(&self) -> bool {
        self.scroll.width || self.scroll.height
    }

    fn is_stretched(&self, dir: Dir) -> bool {
        let cross = self.size_style.get_ref(dir.cross);
        !self.margin_auto.start(dir.cross)
            && !self.margin_auto.end(dir.cross)
            && (matches!(cross, CssSize::Stretch)
                || (self.align.keyword == AlignKeyword::Stretch && matches!(cross, CssSize::Auto)))
    }

    fn participates_in_baseline(&self, dir: Dir) -> bool {
        self.align.keyword == AlignKeyword::Baseline
            && !self.margin_auto.start(dir.cross)
            && !self.margin_auto.end(dir.cross)
    }

    fn pb_sums(&self) -> Size {
        self.pb.sums()
    }
}

/// Values shared by the algorithm's steps.
#[allow(clippy::struct_excessive_bools)]
// The flags mirror independent style and sizing facts.
#[derive(Debug, Clone)]
struct Constants {
    dir: Dir,
    rtl: bool,
    wrap: bool,
    wrap_reverse: bool,
    balance: bool,
    line_count: Option<u16>,
    min_size: Size<Option<f32>>,
    max_size: Size<Option<f32>>,
    inset: Sides,
    gutter: Size,
    gap: Size,
    align_content: (AlignKeyword, bool),
    justify_content: (AlignKeyword, bool),
    outer: Size<Option<f32>>,
    inner: Size<Option<f32>>,
    main_known_definite: bool,
    cross_known_definite: bool,
    has_definite_main: bool,
    has_definite_cross: bool,
    container: Size,
    inner_container: Size,
}

impl Constants {
    /// The cross space of one line when `flex-line-count` splits the container.
    fn divided_cross_space(&self, space: f32) -> f32 {
        if let Some(count) = self.line_count
            && count > 1
        {
            let n = f32::from(count);
            return self.gap.get(self.dir.cross).mul_add(-(n - 1.0), space) / n;
        }
        space
    }
}

fn sum_gaps(gap: f32, count: usize) -> f32 {
    if count <= 1 {
        0.0
    } else {
        #[allow(clippy::cast_precision_loss)]
        // Item counts are small.
        let n = (count - 1) as f32;
        gap * n
    }
}

/// Measures an item under content-based sizing; returns its border-box size in `axis`.
fn measure(
    e: &mut Engine<'_>,
    id: BoxId,
    known: Size<Option<f32>>,
    parent: Size<Option<f32>>,
    available: Size<AvailableSpace>,
    margins: Size,
    axis: Axis,
) -> f32 {
    // `available` is for the border box: margins are added back, since the engine's available
    // space is for the margin box.
    let add = |space: AvailableSpace, m: f32| match space {
        AvailableSpace::Definite(v) => AvailableSpace::Definite(v + m),
        other => other,
    };
    e.layout_box(
        id,
        Input {
            known,
            parent,
            available: Size::new(
                add(available.width, margins.width),
                add(available.height, margins.height),
            ),
            mode: Mode::Size,
            needs: Needs::axis(axis),
            sizing: Sizing::Content,
            definite: Size::new(true, true),
        },
    )
    .size
    .get(axis)
}

const fn clamp_avail(space: AvailableSpace, min: Option<f32>, max: Option<f32>) -> AvailableSpace {
    match space {
        AvailableSpace::Definite(v) => AvailableSpace::Definite(clamp_opt(v, min, max)),
        other => other,
    }
}

/// Lays out a flex container.
#[allow(clippy::too_many_lines)]
// The flex algorithm is one long sequence of spec steps sharing state.
pub fn layout_flex(e: &mut Engine<'_>, id: BoxId, input: Input) -> Output {
    let tree = e.tree;
    let container = tree.get(id);
    let style = &container.style;
    let padding = style.padding(input.parent.width);
    let border = style.border();
    let pb_sum = (padding + border).sums();
    let ratio = style.ratio();
    let own = e.own_sizes(
        id,
        &Input {
            known: Size::NONE,
            ..input
        },
    );
    let border_box = style.is_border_box();
    let min_size = apply_ratio(own.min, ratio, pb_sum, border_box);
    let max_size = apply_ratio(own.max, ratio, pb_sum, border_box);
    let clamped_style = Size::new(
        own.preferred
            .width
            .map(|w| clamp_opt(w, min_size.width, max_size.width)),
        own.preferred
            .height
            .map(|h| clamp_opt(h, min_size.height, max_size.height)),
    );
    let min_max_definite = Size::new(
        match (min_size.width, max_size.width) {
            (Some(min), Some(max)) if max <= min => Some(min),
            _ => None,
        },
        match (min_size.height, max_size.height) {
            (Some(min), Some(max)) if max <= min => Some(min),
            _ => None,
        },
    );
    let style_known = min_max_definite.or(clamped_style);
    let mut known = input.known.or(Size::new(
        style_known.width.map(|w| w.max(pb_sum.width)),
        style_known.height.map(|h| h.max(pb_sum.height)),
    ));
    if input.sizing == Sizing::Inherent
        && let Some(r) = ratio
    {
        let pb = pb_sum;
        let (pw, ph) = if border_box {
            (0.0, 0.0)
        } else {
            (pb.width, pb.height)
        };
        match (known.width, known.height) {
            (Some(w), None) => {
                known.height = Some(clamp_opt(
                    (w - pw) / r + ph,
                    min_size.height,
                    max_size.height,
                ));
            }
            (None, Some(h)) => {
                known.width = Some(clamp_opt(
                    (h - ph).mul_add(r, pw),
                    min_size.width,
                    max_size.width,
                ));
            }
            _ => {}
        }
    }
    // A box sizing itself in a definite inline space shrinks to fit (CSS 2.1 §10.3.5,
    // CSS Sizing 3 fit-content).
    if known.width.is_none() && input.available.width.is_definite() {
        let own_input = e.own_sizes(id, &input);
        known.width = Some(
            e.resolve_inline_size(id, &input, &own_input)
                .max(pb_sum.width),
        );
    }
    let known_definite = Size::new(
        input.definite.width || input.known.width.is_none(),
        input.definite.height || input.known.height.is_none(),
    );

    let dir = Dir::of(style);
    let rtl = style.is_rtl();
    let wrap_value = style.reset.flex_wrap;
    let balance = wrap_value.is_balance();
    let wrap = wrap_value.is_multi_line();
    let gutter = style.scrollbar_gutter(e.config.scrollbar_width);
    let mut inset = padding + border;
    inset.bottom += gutter.height;
    if rtl {
        inset.left += gutter.width;
    } else {
        inset.right += gutter.width;
    }
    let inner = Size::new(
        known.width.map(|w| w - inset.horizontal()),
        known.height.map(|h| h - inset.vertical()),
    );
    let gap = Size::new(
        resolve_gap(&style.reset.column_gap, Some(inner.width.unwrap_or(0.0))),
        resolve_gap(&style.reset.row_gap, Some(inner.height.unwrap_or(0.0))),
    );
    let content_keyword = |k: AlignKeyword, normal: AlignKeyword| {
        if k == AlignKeyword::Normal { normal } else { k }
    };
    let mut c = Constants {
        dir,
        rtl,
        wrap,
        wrap_reverse: wrap_value.is_reverse(),
        balance,
        line_count: wrap
            .then(|| u16::try_from(style.reset.flex_line_count.max(1)).unwrap_or(u16::MAX)),
        min_size,
        max_size,
        inset,
        gutter,
        gap,
        align_content: (
            content_keyword(style.reset.align_content.keyword, AlignKeyword::Stretch),
            style.reset.align_content.safe,
        ),
        justify_content: (
            content_keyword(style.reset.justify_content.keyword, AlignKeyword::FlexStart),
            style.reset.justify_content.safe,
        ),
        outer: known,
        inner,
        main_known_definite: known_definite.get(dir.main),
        cross_known_definite: known_definite.get(dir.cross),
        has_definite_main: known_definite.get(dir.main) && known.get(dir.main).is_some(),
        has_definite_cross: known_definite.get(dir.cross) && known.get(dir.cross).is_some(),
        container: dir.size(known.get(dir.main).unwrap_or(0.0), 0.0),
        inner_container: dir.size(inner.get(dir.main).unwrap_or(0.0), 0.0),
    };

    // Items in order-modified document order; absolutely positioned children aside.
    let mut children: Vec<(i32, usize, BoxId)> = Vec::new();
    let mut absolutes: Vec<(usize, BoxId)> = Vec::new();
    for (index, &child) in container.children.iter().enumerate() {
        let cs = &tree.get(child).style;
        if cs.is_absolutely_positioned() {
            absolutes.push((index, child));
        } else {
            children.push((cs.reset.order, index, child));
        }
    }
    children.sort_by_key(|&(order, index, _)| (order, index));
    let mut items = generate_items(e, style, &children, &c);

    // The available space inside the content box.
    let outer_available = Size::new(
        input
            .available
            .width
            .shrink(style.margin_or_zero(input.parent.width).horizontal()),
        input
            .available
            .height
            .shrink(style.margin_or_zero(input.parent.width).vertical()),
    );
    let available = Size::new(
        known.width.map_or_else(
            || outer_available.width.shrink(inset.horizontal()),
            |w| AvailableSpace::Definite((w - inset.horizontal()).max(0.0)),
        ),
        known.height.map_or_else(
            || outer_available.height.shrink(inset.vertical()),
            |h| AvailableSpace::Definite((h - inset.vertical()).max(0.0)),
        ),
    );

    if input.only_needs(Needs::Width)
        && let Some(width) = width_alone(e, &mut items, &mut c, known, available)
    {
        return Output::sized(Size::new(width, 0.0));
    }
    determine_flex_base_size(e, &c, available, &mut items);
    let mut lines = if c.balance {
        collect_balanced_lines(&c, available, &items)
    } else {
        collect_lines(&c, available, &items)
    };
    if c.outer.get(dir.main).is_none() {
        determine_container_main_size(e, available, &lines, &mut items, &mut c);
        let main = c.inner_container.get(dir.main);
        c.inner.set(dir.main, Some(main));
        c.outer.set(dir.main, Some(c.container.get(dir.main)));
        let main_gap = match dir.main {
            Axis::Horizontal => &style.reset.column_gap,
            Axis::Vertical => &style.reset.row_gap,
        };
        c.gap.set(dir.main, resolve_gap(main_gap, Some(main)));
    }
    if input.only_needs(Needs::Width) && dir.row {
        return Output::sized(Size::new(c.container.width, 0.0));
    }
    for line in &lines {
        resolve_flexible_lengths(&mut items[line.items.clone()], &c);
    }
    for line in &lines {
        let items = &mut items[line.items.clone()];
        determine_hypothetical_cross_size(e, items, &c, known, available, true);
    }
    calculate_baselines(e, known, available, &lines, &mut items, &c);
    calculate_cross_size(&mut lines, &items, known, &c);
    align_content_stretch(&mut lines, known, &c);
    determine_used_cross_size(e, &lines, &mut items, &c);
    distribute_main_free_space(&lines, &mut items, &c);
    resolve_cross_auto_margins(&lines, &mut items, &c);
    let total_cross = determine_container_cross_size(&lines, known, &mut c);
    align_lines(&mut lines, &c, total_cross);
    if input.only_needs(Needs::Size) {
        return Output::sized(c.container);
    }
    final_layout_pass(e, &lines, &mut items, &c, input.mode);

    let first_line = if c.wrap_reverse {
        lines.last()
    } else {
        lines.first()
    };
    let first_baseline = first_line.and_then(|line| {
        let line_items = &items[line.items.clone()];
        if dir.row {
            line_items
                .iter()
                .find(|i| i.participates_in_baseline(dir))
                .or_else(|| line_items.first())
                .map(|i| i.baseline)
        } else {
            let item = if dir.reverse {
                line_items.last()
            } else {
                line_items.first()
            };
            item.map(|i| i.baseline)
        }
    });
    let border_size = c.container;
    if input.mode == Mode::Size {
        return Output {
            size: border_size,
            first_baseline,
            last_baseline: first_baseline,
            fragment: None,
            hoisted: Vec::new(),
        };
    }

    let mut fragment_children: Vec<Child> = Vec::new();
    let mut hoisted: Vec<Hoisted> = Vec::new();
    for item in &mut items {
        hoisted.extend(item.hoisted.drain(..).map(|h| h.translated(item.location)));
        if let Some(fragment) = item.fragment.take() {
            fragment_children.push(Child {
                offset: item.location,
                fragment,
            });
        }
    }
    // Absolutely positioned children: static position as if the sole item (§4.1).
    for &(_, abs) in &absolutes {
        hoisted.push(static_position(&tree.get(abs).style, style, &c, abs));
    }
    let mut fragment = Fragment::new(FragmentKind::Box, border_size);
    fragment.box_id = Some(id);
    fragment.node = container.node;
    fragment.padding = padding;
    fragment.border = border;
    fragment.margin = style.margin_or_zero(input.parent.width);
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

/// The static position of an absolutely positioned child: aligned in the content box by
/// `justify-content` and its own `align-self` as if it were the sole flex item.
fn static_position(
    abs_style: &ComputedValues,
    style: &ComputedValues,
    c: &Constants,
    abs: BoxId,
) -> Hoisted {
    let dir = c.dir;
    let main_rtl = dir.row && c.rtl;
    let cross_rtl = !dir.row && c.rtl;
    let main_reversed = dir.reverse ^ main_rtl;
    let cross_reversed = c.wrap_reverse ^ cross_rtl;
    // Fractions along the physical axis (0 = left / top).
    let main_fraction = match c.justify_content.0 {
        AlignKeyword::Center | AlignKeyword::SpaceAround | AlignKeyword::SpaceEvenly => 0.5,
        AlignKeyword::Start | AlignKeyword::Left if dir.row => f32::from(u8::from(main_rtl)),
        AlignKeyword::Start => 0.0,
        AlignKeyword::End | AlignKeyword::Right if dir.row => f32::from(u8::from(!main_rtl)),
        AlignKeyword::End => 1.0,
        AlignKeyword::FlexEnd => f32::from(u8::from(!main_reversed)),
        _ => f32::from(u8::from(main_reversed)),
    };
    let cross_fraction_of = |keyword: AlignKeyword| match keyword {
        AlignKeyword::Center => 0.5,
        AlignKeyword::Start | AlignKeyword::Baseline => f32::from(u8::from(cross_rtl)),
        AlignKeyword::End => f32::from(u8::from(!cross_rtl)),
        AlignKeyword::FlexEnd => f32::from(u8::from(!cross_reversed)),
        _ => f32::from(u8::from(cross_reversed)),
    };
    let align = item_align(style, abs_style, dir);
    let cross_fraction = cross_fraction_of(align.keyword);
    let cross_fallback = if align.safe {
        cross_fraction_of(AlignKeyword::Start)
    } else {
        cross_fraction
    };
    let area = Size::new(
        (c.container.width - c.inset.horizontal()).max(0.0),
        (c.container.height - c.inset.vertical()).max(0.0),
    );
    let (x, y, fx, fy) = if dir.row {
        (main_fraction, cross_fraction, main_fraction, cross_fallback)
    } else {
        (cross_fraction, main_fraction, cross_fallback, main_fraction)
    };
    Hoisted {
        id: abs,
        static_pos: Point::new(c.inset.left, c.inset.top),
        align: Some(StaticAlign {
            area,
            x,
            y,
            fallback: Some((fx, fy)),
        }),
    }
}

/// Creates the flex items with their resolved styles.
fn generate_items(
    e: &Engine<'_>,
    style: &ComputedValues,
    children: &[(i32, usize, BoxId)],
    c: &Constants,
) -> Vec<Item> {
    let tree = e.tree;
    let dir = c.dir;
    let mut percent_basis = c.inner;
    if !c.main_known_definite {
        percent_basis.set(dir.main, None);
    }
    if !c.cross_known_definite {
        percent_basis.set(dir.cross, None);
    }
    children
        .iter()
        .map(|&(_, _, child)| {
            let cs = &tree.get(child).style;
            let r = &cs.reset;
            let pb = cs.padding_border(c.inner.width);
            let ratio = cs.ratio();
            let border_box = cs.is_border_box();
            let margin = cs.margin(c.inner.width);
            let relative =
                if cs.position_value() == bmux_css::properties::keywords::Position::Relative {
                    let inset = cs.inset(c.inner);
                    relative_inset(inset, c)
                } else {
                    Size::ZERO
                };
            let scroll =
                |o: Overflow| matches!(o, Overflow::Hidden | Overflow::Scroll | Overflow::Auto);
            Item {
                id: child,
                size: apply_ratio(
                    cs.preferred_size(percent_basis),
                    ratio,
                    pb.sums(),
                    border_box,
                ),
                size_style: Size::new(r.width.clone(), r.height.clone()),
                min_size: cs.min_size(percent_basis),
                max_size: cs.max_size(percent_basis),
                ratio,
                border_box,
                align: item_align(style, cs, dir),
                scroll: Size::new(scroll(r.overflow_x), scroll(r.overflow_y)),
                shrink: r.flex_shrink,
                grow: r.flex_grow,
                basis_definite: false,
                min_main: 0.0,
                relative,
                margin: margin.map(|m| m.unwrap_or(0.0)),
                margin_auto: margin.map(|m| m.is_none()),
                pb,
                basis: 0.0,
                inner_basis: 0.0,
                violation: 0.0,
                frozen: false,
                content_fraction: 0.0,
                hyp_inner: Size::ZERO,
                hyp_outer: Size::ZERO,
                target: Size::ZERO,
                outer_target: Size::ZERO,
                baseline: 0.0,
                offset_main: 0.0,
                offset_cross: 0.0,
                location: Point::ZERO,
                fragment: None,
                hoisted: Vec::new(),
            }
        })
        .collect()
}

/// The relative-positioning offset along the main and cross axes (physical sign).
fn relative_inset(inset: Sides<Option<f32>>, c: &Constants) -> Size {
    let dir = c.dir;
    let rtl_row = dir.row && c.rtl;
    let rtl_column = !dir.row && c.rtl;
    let main = if rtl_row {
        inset
            .end(dir.main)
            .or_else(|| inset.start(dir.main).map(|v| -v))
            .unwrap_or(0.0)
    } else {
        inset
            .start(dir.main)
            .or_else(|| inset.end(dir.main).map(|v| -v))
            .unwrap_or(0.0)
    };
    let cross = if rtl_column {
        inset
            .end(dir.cross)
            .map(|v| -v)
            .or_else(|| inset.start(dir.cross))
            .unwrap_or(0.0)
    } else {
        inset
            .start(dir.cross)
            .or_else(|| inset.end(dir.cross).map(|v| -v))
            .unwrap_or(0.0)
    };
    dir.size(main, cross)
}

/// §9.2.3 flex base size and hypothetical main size.
#[allow(clippy::too_many_lines)]
// The flex base size cases follow the spec's lettered steps.
fn determine_flex_base_size(
    e: &mut Engine<'_>,
    c: &Constants,
    available: Size<AvailableSpace>,
    items: &mut [Item],
) {
    let tree = e.tree;
    let dir = c.dir;
    let flexible = sole_flexible(c, items);
    let mut deferred = None;
    for (index, item) in items.iter_mut().enumerate() {
        let cs = &tree.get(item.id).style;
        let cross_parent = c.inner.get(dir.cross);
        let parent = Size::from_main_cross(dir.main, None, cross_parent);
        let pb = item.pb_sums();
        let t_min = apply_ratio(item.min_size, item.ratio, pb, item.border_box);
        let t_max = apply_ratio(item.max_size, item.ratio, pb, item.border_box);
        let min_cross = t_min.get(dir.cross);
        let max_cross = t_max.get(dir.cross);
        let cross_available = match available.get(dir.cross) {
            AvailableSpace::Definite(v) => AvailableSpace::Definite(clamp_opt(
                (c.divided_cross_space(cross_parent.unwrap_or(v)) - item.margin.sum(dir.cross))
                    .max(0.0),
                min_cross,
                max_cross,
            )),
            AvailableSpace::MinContent => {
                min_cross.map_or(AvailableSpace::MinContent, AvailableSpace::Definite)
            }
            AvailableSpace::MaxContent => {
                max_cross.map_or(AvailableSpace::MaxContent, AvailableSpace::Definite)
            }
        };
        let mut cross_definite = item.size.get(dir.cross).is_some();
        let mut known = item.size;
        known.set(dir.main, None);
        known.set(
            dir.cross,
            known
                .get(dir.cross)
                .map(|v| clamp_opt(v, min_cross, max_cross)),
        );
        if item.align.keyword == AlignKeyword::Stretch
            && !item.margin_auto.start(dir.cross)
            && !item.margin_auto.end(dir.cross)
            && known.get(dir.cross).is_none()
        {
            known.set(dir.cross, cross_available.definite());
            cross_definite = !c.wrap && c.has_definite_cross && cross_parent.is_some();
        }
        let main_pb = item.pb.sum(dir.main);
        let percent_main = if c.main_known_definite {
            c.inner.get(dir.main)
        } else {
            None
        };
        let basis_style = cs.reset.flex_basis.clone();
        let margins = item.margin.sums();
        item.basis = 'basis: {
            let main_size = item.size.get(dir.main);
            let stretch = percent_main.map(|v| (v - item.margin.sum(dir.main)).max(0.0));
            let keyword_available = match &basis_style {
                FlexBasis::Content => None,
                FlexBasis::Size(size) if is_keyword(size) => {
                    match sizing_keyword(size, stretch, percent_main) {
                        Some(KeywordSize::Exact(v)) => {
                            item.basis_definite = true;
                            break 'basis v;
                        }
                        Some(KeywordSize::Measure(space)) => Some(space),
                        None => None,
                    }
                }
                FlexBasis::Size(size) => {
                    let resolved = match size {
                        CssSize::LengthPercentage(lp) => resolve_lp(lp, percent_main)
                            .map(|v| if item.border_box { v } else { v + main_pb }),
                        _ => None,
                    };
                    let auto = matches!(size, CssSize::Auto);
                    if let Some(v) = resolved.or_else(|| main_size.filter(|_| auto)) {
                        item.basis_definite = true;
                        break 'basis v;
                    }
                    if auto {
                        match sizing_keyword(
                            item.size_style.get_ref(dir.main),
                            stretch,
                            percent_main,
                        ) {
                            Some(KeywordSize::Exact(v)) => {
                                item.basis_definite = true;
                                break 'basis v;
                            }
                            Some(KeywordSize::Measure(space)) => Some(space),
                            None => None,
                        }
                    } else {
                        None
                    }
                }
            };
            if cross_definite && let (Some(ratio), Some(cross)) = (item.ratio, known.get(dir.cross))
            {
                item.basis_definite = true;
                break 'basis if dir.row {
                    cross * ratio
                } else {
                    cross / ratio
                };
            }
            let main_space = keyword_available.unwrap_or_else(|| {
                if available.get(dir.main) == AvailableSpace::MinContent {
                    AvailableSpace::MinContent
                } else {
                    AvailableSpace::MaxContent
                }
            });
            let space = dir.size(main_space, cross_available);
            if flexible == Some(index) {
                // Measured below only if the other items leave its size depending on it.
                deferred = Some((known, parent, space, margins));
                break 'basis main_pb;
            }
            measure(e, item.id, known, parent, space, margins, dir.main)
        };
        item.basis = item.basis.max(main_pb);
        item.inner_basis = item.basis - main_pb;
        let style_min_main = item.min_size.get(dir.main).or_else(|| {
            let scroll = match dir.main {
                Axis::Horizontal => item.scroll.width,
                Axis::Vertical => item.scroll.height,
            };
            scroll.then_some(0.0)
        });
        item.min_main = style_min_main.unwrap_or_else(|| {
            let space = dir.size(AvailableSpace::MinContent, cross_available);
            let min_content = measure(e, item.id, known, parent, space, margins, dir.main);
            let clamped = item
                .size
                .get(dir.main)
                .map_or(min_content, |s| min_content.min(s));
            let clamped = t_max.get(dir.main).map_or(clamped, |m| clamped.min(m));
            clamped.max(main_pb)
        });
        let hyp_min = item
            .min_main
            .max(t_min.get(dir.main).unwrap_or(0.0))
            .max(main_pb);
        let hyp = clamp_opt(item.basis, Some(hyp_min), t_max.get(dir.main));
        item.hyp_inner.set(dir.main, hyp);
        item.hyp_outer
            .set(dir.main, hyp + item.margin.sum(dir.main));
    }
    if let (Some(index), Some((known, parent, space, margins))) = (flexible, deferred) {
        // Rigid: no growing, and no shrinking below the hypothetical size (frozen there at
        // once, or shrunk into a minimum that is that size: only minimum violations).
        let rigid = items.iter().enumerate().all(|(other, item)| {
            let hyp = item.hyp_inner.get(dir.main);
            other == index
                || (item.grow == 0.0
                    && (item.shrink == 0.0 || (item.basis <= hyp && hyp <= hyp_min(item, dir))))
        });
        let basis = if rigid {
            // The other items keep their hypothetical sizes whether the line grows or
            // shrinks, and this one alone flexes (factors of at least 1): it takes the rest
            // of the line, clamped, whatever its base size (§9.7). Taking that rest as its
            // base size gives the same sizes without measuring its content.
            let others: f32 = items
                .iter()
                .enumerate()
                .filter(|&(other, _)| other != index)
                .map(|(_, item)| item.hyp_outer.get(dir.main))
                .sum();
            let inner_main = c.inner.get(dir.main).unwrap_or(0.0);
            inner_main
                - sum_gaps(c.gap.get(dir.main), items.len())
                - others
                - items[index].margin.sum(dir.main)
        } else {
            measure(e, items[index].id, known, parent, space, margins, dir.main)
        };
        let item = &mut items[index];
        let main_pb = item.pb.sum(dir.main);
        item.basis = basis.max(main_pb);
        item.inner_basis = item.basis - main_pb;
        let hyp = item.basis.max(hyp_min(item, dir));
        item.hyp_inner.set(dir.main, hyp);
        item.hyp_outer
            .set(dir.main, hyp + item.margin.sum(dir.main));
    }
}

/// The smallest hypothetical main size of an item (its border box).
fn hyp_min(item: &Item, dir: Dir) -> f32 {
    let t_min = apply_ratio(item.min_size, item.ratio, item.pb_sums(), item.border_box);
    item.min_main
        .max(t_min.get(dir.main).unwrap_or(0.0))
        .max(item.pb.sum(dir.main))
}

/// The item of a single-line container with a definite main size whose content-based
/// flex base size may not matter (§9.7): the only item that grows, with flex factors of
/// at least 1, no maximum main size and a minimum main size not taken from its content (a
/// length, or a scroll container's automatic 0). [`determine_flex_base_size`] measures its content only if the
/// other items do not keep their sizes.
fn sole_flexible(c: &Constants, items: &[Item]) -> Option<usize> {
    let dir = c.dir;
    if c.wrap || !c.has_definite_main || c.inner.get(dir.main).is_none() {
        return None;
    }
    let mut growing = items
        .iter()
        .enumerate()
        .filter(|(_, item)| item.grow != 0.0);
    let (index, item) = growing.next()?;
    let scroll = match dir.main {
        Axis::Horizontal => item.scroll.width,
        Axis::Vertical => item.scroll.height,
    };
    (growing.next().is_none()
        && item.grow >= 1.0
        && item.shrink >= 1.0
        && item.ratio.is_none()
        && item.max_size.get(dir.main).is_none()
        && (item.min_size.get(dir.main).is_some() || scroll))
        .then_some(index)
}

/// A flex line: a range of items.
#[derive(Debug, Clone)]
struct Line {
    items: std::ops::Range<usize>,
    cross: f32,
    offset_cross: f32,
}

const fn line(items: std::ops::Range<usize>) -> Line {
    Line {
        items,
        cross: 0.0,
        offset_cross: 0.0,
    }
}

/// The main-axis space lines break against.
fn line_break_space(c: &Constants, available: Size<AvailableSpace>) -> AvailableSpace {
    let dir = c.dir;
    match c.max_size.get(dir.main) {
        Some(max) => {
            let space = available.get(dir.main).definite().unwrap_or(max);
            let space = if c.has_definite_main {
                space
            } else {
                space.min(max)
            };
            AvailableSpace::Definite(c.min_size.get(dir.main).map_or(space, |m| space.max(m)))
        }
        None if !dir.row && !c.has_definite_main && available.get(dir.main).is_definite() => {
            AvailableSpace::MaxContent
        }
        None => available.get(dir.main),
    }
}

/// §9.3 collect items into lines.
fn collect_lines(c: &Constants, available: Size<AvailableSpace>, items: &[Item]) -> Vec<Line> {
    if !c.wrap || !c.main_known_definite {
        return vec![line(0..items.len())];
    }
    let dir = c.dir;
    match line_break_space(c, available) {
        AvailableSpace::MaxContent => vec![line(0..items.len())],
        AvailableSpace::MinContent => (0..items.len()).map(|i| line(i..i + 1)).collect(),
        AvailableSpace::Definite(space) => {
            let gap = c.gap.get(dir.main);
            let mut lines = Vec::new();
            let mut start = 0;
            while start < items.len() {
                let mut length = 0.0;
                let mut end = items.len();
                for (i, item) in items.iter().enumerate().skip(start) {
                    let g = if i == start { 0.0 } else { gap };
                    length += item.hyp_outer.get(dir.main) + g;
                    if length > space && i != start {
                        end = i;
                        break;
                    }
                }
                lines.push(line(start..end));
                start = end;
            }
            if lines.is_empty() {
                lines.push(line(0..0));
            }
            lines
        }
    }
}

/// `flex-wrap: balance`: lines with the most even main-axis fill.
fn collect_balanced_lines(
    c: &Constants,
    available: Size<AvailableSpace>,
    items: &[Item],
) -> Vec<Line> {
    if items.is_empty() {
        return vec![line(0..0)];
    }
    let dir = c.dir;
    let space = if c.main_known_definite {
        line_break_space(c, available)
    } else {
        AvailableSpace::MaxContent
    };
    if space == AvailableSpace::MinContent {
        return (0..items.len()).map(|i| line(i..i + 1)).collect();
    }
    let limit = space.definite().unwrap_or(f32::INFINITY);
    let counts = balance::balanced_line_item_counts(
        &items
            .iter()
            .map(|i| i.hyp_outer.get(dir.main))
            .collect::<Vec<_>>(),
        limit,
        c.gap.get(dir.main),
        usize::from(c.line_count.unwrap_or(1)),
    );
    let mut lines = Vec::with_capacity(counts.len());
    let mut start = 0;
    for count in counts {
        lines.push(line(start..start + count));
        start += count;
    }
    lines
}

/// Whether an item's known sizes are definite (for its descendants' percentages).
fn item_definiteness(c: &Constants, item: &Item) -> Size<bool> {
    let dir = c.dir;
    let height = if dir.row {
        item.is_stretched(dir) || item.size.get(dir.cross).is_some()
    } else {
        c.has_definite_main || item.basis_definite
    };
    Size::new(true, height)
}

/// The container's border-box width, when it can be told without the heights of the items: a
/// single column is as wide as its widest item, whatever the heights are, unless one of them
/// has a width that follows from its height.
fn width_alone(
    e: &mut Engine<'_>,
    items: &mut [Item],
    c: &mut Constants,
    known: Size<Option<f32>>,
    available: Size<AvailableSpace>,
) -> Option<f32> {
    if c.dir.row {
        return known.width;
    }
    if known.width.is_none() {
        let mut follows = |item: &Item| {
            item.ratio.is_some() || (item.size.width.is_none() && e.width_follows_height(item.id))
        };
        if c.wrap || items.iter().any(&mut follows) {
            return None;
        }
        determine_hypothetical_cross_size(e, items, c, known, available, false);
    }
    let mut lines = [line(0..items.len())];
    calculate_cross_size(&mut lines, items, known, c);
    determine_container_cross_size(&lines, known, c);
    Some(c.container.width)
}

/// §9.9.1 the container's main size when it is not definite.
#[allow(clippy::too_many_lines)]
// The intrinsic main size follows the spec's per-item contribution steps.
fn determine_container_main_size(
    e: &mut Engine<'_>,
    available: Size<AvailableSpace>,
    lines: &[Line],
    items: &mut [Item],
    c: &mut Constants,
) {
    let dir = c.dir;
    let main_inset = c.inset.sum(dir.main);
    let gap = c.gap.get(dir.main);
    let item_length = |item: &Item| {
        let pb = item.pb.sum(dir.main);
        (item
            .min_size
            .get(dir.main)
            .map_or(item.basis, |m| item.basis.max(m))
            + item.margin.sum(dir.main))
        .max(pb)
    };
    let outer = match available.get(dir.main) {
        AvailableSpace::Definite(space) => {
            let longest = lines
                .iter()
                .map(|l| {
                    items[l.items.clone()].iter().map(item_length).sum::<f32>()
                        + sum_gaps(gap, l.items.len())
                })
                .fold(0.0, f32::max);
            let size = longest + main_inset;
            if c.balance {
                let lengths: Vec<f32> = items.iter().map(item_length).collect();
                if lengths.is_empty() {
                    size
                } else {
                    let counts = balance::balanced_line_item_counts(
                        &lengths,
                        f32::INFINITY,
                        gap,
                        usize::from(c.line_count.unwrap_or(1).max(1)),
                    );
                    let mut widest: f32 = 0.0;
                    let mut index = 0;
                    for count in counts {
                        let length: f32 = lengths[index..index + count].iter().sum::<f32>()
                            + sum_gaps(gap, count);
                        widest = widest.max(length);
                        index += count;
                    }
                    size.max((widest + main_inset).min(space))
                }
            } else if lines.len() > 1 {
                size.max(space)
            } else {
                size
            }
        }
        AvailableSpace::MinContent if c.wrap => {
            let longest = lines
                .iter()
                .map(|l| {
                    items[l.items.clone()].iter().map(item_length).sum::<f32>()
                        + sum_gaps(gap, l.items.len())
                })
                .fold(0.0, f32::max);
            longest + main_inset
        }
        AvailableSpace::MinContent | AvailableSpace::MaxContent => {
            let mut main_size: f32 = 0.0;
            for l in lines {
                for item in &mut items[l.items.clone()] {
                    let contribution = content_contribution(e, item, c, available);
                    let margin = item.margin.sum(dir.main);
                    let diff = contribution - margin - item.basis;
                    item.content_fraction = if diff > 0.0 {
                        diff / item.grow.max(1.0)
                    } else if diff < 0.0 {
                        let scaled = item.shrink.max(1.0) * item.inner_basis;
                        diff / scaled
                    } else {
                        0.0
                    };
                }
                let floor_by_largest = c.wrap && dir.row;
                let mut largest: f32 = 0.0;
                let sum: f32 = items[l.items.clone()]
                    .iter()
                    .map(|item| {
                        let fraction = item.content_fraction;
                        let flex = if fraction > 0.0 {
                            if item.grow == 0.0 {
                                0.0
                            } else {
                                item.grow.max(1.0) * fraction
                            }
                        } else if fraction < 0.0 {
                            let scaled = item.shrink.max(1.0) * item.inner_basis;
                            if scaled == 0.0 {
                                0.0
                            } else {
                                scaled * fraction
                            }
                        } else {
                            0.0
                        };
                        let size = clamp_opt(
                            item.basis + flex,
                            Some(item.min_main),
                            item.max_size.get(dir.main),
                        ) + item.margin.sum(dir.main);
                        if floor_by_largest {
                            let unclamped = if fraction > 0.0 {
                                item.grow.max(1.0) * fraction
                            } else {
                                flex
                            };
                            largest =
                                largest.max(item.basis + unclamped + item.margin.sum(dir.main));
                        }
                        size
                    })
                    .sum();
                main_size = main_size.max(largest.max(sum + sum_gaps(gap, l.items.len())));
            }
            main_size + main_inset
        }
    };
    let outer = clamp_opt(outer, c.min_size.get(dir.main), c.max_size.get(dir.main))
        .max(main_inset - c.gutter.get(dir.main));
    let inner = (outer - main_inset).max(0.0);
    c.container.set(dir.main, outer);
    c.inner_container.set(dir.main, inner);
    c.inner.set(dir.main, Some(inner));
}

/// An item's outer content contribution to the container's intrinsic main size.
fn content_contribution(
    e: &mut Engine<'_>,
    item: &Item,
    c: &Constants,
    available: Size<AvailableSpace>,
) -> f32 {
    let dir = c.dir;
    let style_min = item.min_size.get(dir.main);
    let margin = item.margin.sum(dir.main);
    let preferred = item.size.get(dir.main);
    let style_max = item.max_size.get(dir.main);
    let clamp_basis = if dir.row {
        Some(preferred.map_or(item.basis, |p| item.basis.max(p)))
    } else {
        Some(item.basis)
    };
    let basis_min = clamp_basis.filter(|_| item.shrink == 0.0);
    let basis_max = clamp_basis.filter(|_| item.grow == 0.0);
    let min = match (style_min, basis_min) {
        (Some(a), Some(b)) => a.max(b),
        (a, b) => a.or(b).unwrap_or(item.min_main),
    }
    .max(item.min_main);
    let max = match (style_max, basis_max) {
        (Some(a), Some(b)) => a.min(b),
        (a, b) => a.or(b).unwrap_or(f32::INFINITY),
    };
    let pb_main = item.pb.sum(dir.main);
    match (preferred, max) {
        (Some(pref), max) if max <= min || max <= pref => pref.min(max).max(min) + margin,
        (_, max) if max <= min => min + margin,
        _ if item.is_scroll_container() => item.basis + margin,
        (Some(pref), _) => {
            let inner = pref.max(pb_main);
            if dir.row {
                clamp_opt(inner + margin, style_min, style_max)
            } else {
                clamp_opt(inner.max(item.basis) + margin, style_min, style_max)
            }
        }
        _ => {
            let cross_parent = c.inner.get(dir.cross);
            let cross_available = clamp_avail(
                match available.get(dir.cross) {
                    AvailableSpace::Definite(v) => AvailableSpace::Definite(
                        (c.divided_cross_space(cross_parent.unwrap_or(v))
                            - item.margin.sum(dir.cross))
                        .max(0.0),
                    ),
                    other => other,
                },
                item.min_size.get(dir.cross),
                item.max_size.get(dir.cross),
            );
            let mut space = available;
            space.set(dir.cross, cross_available);
            let pb = item.pb_sums();
            let t_min = apply_ratio(item.min_size, item.ratio, pb, item.border_box);
            let t_max = apply_ratio(item.max_size, item.ratio, pb, item.border_box);
            let mut known = item.size;
            known.set(dir.main, None);
            known.set(
                dir.cross,
                known
                    .get(dir.cross)
                    .map(|v| clamp_opt(v, t_min.get(dir.cross), t_max.get(dir.cross))),
            );
            if item.align.keyword == AlignKeyword::Stretch && known.get(dir.cross).is_none() {
                known.set(dir.cross, cross_available.definite());
            }
            let measured = measure(
                e,
                item.id,
                known,
                c.inner,
                space,
                item.margin.sums(),
                dir.main,
            );
            let transferred = item
                .ratio
                .zip(known.get(dir.cross))
                .map(|(r, cross)| if dir.row { cross * r } else { cross / r });
            let inner = transferred.map_or(measured, |t| measured.max(t));
            if dir.row {
                clamp_opt(inner + margin, style_min, style_max)
            } else {
                clamp_opt(inner.max(item.basis) + margin, style_min, style_max)
            }
        }
    }
}

/// §9.7 resolving flexible lengths for one line.
#[allow(clippy::too_many_lines)]
// The freeze loop follows the spec steps.
fn resolve_flexible_lengths(items: &mut [Item], c: &Constants) {
    let dir = c.dir;
    let inner_main = c.inner.get(dir.main);
    let total_gap = sum_gaps(c.gap.get(dir.main), items.len());
    let hypothetical: f32 = items.iter().map(|i| i.hyp_outer.get(dir.main)).sum();
    let used_flex = total_gap + hypothetical;
    let growing = used_flex < inner_main.unwrap_or(0.0);
    let shrinking = used_flex > inner_main.unwrap_or(0.0);
    let exact = !growing && !shrinking;
    for item in items.iter_mut() {
        let target = item.hyp_inner.get(dir.main);
        item.target.set(dir.main, target);
        item.frozen = false;
        if exact
            || (item.grow == 0.0 && item.shrink == 0.0)
            || (growing && item.basis > target)
            || (shrinking && item.basis < target)
        {
            item.frozen = true;
            item.outer_target
                .set(dir.main, target + item.margin.sum(dir.main));
        }
    }
    if exact {
        return;
    }
    let used: f32 = total_gap
        + items
            .iter()
            .map(|i| {
                if i.frozen {
                    i.outer_target.get(dir.main)
                } else {
                    i.basis + i.margin.sum(dir.main)
                }
            })
            .sum::<f32>();
    let initial_free = inner_main.map_or(0.0, |m| m - used);
    for _ in 0..=items.len() {
        let mut all_frozen = true;
        let mut items_space = 0.0;
        let mut sum_grow = 0.0;
        let mut sum_shrink = 0.0;
        for item in items.iter() {
            if item.frozen {
                items_space += item.outer_target.get(dir.main);
            } else {
                all_frozen = false;
                items_space += item.basis + item.margin.sum(dir.main);
                sum_grow += item.grow;
                sum_shrink += item.shrink;
            }
        }
        if all_frozen {
            break;
        }
        let used = total_gap + items_space;
        let remaining = inner_main.map(|m| m - used);
        let free = if growing && sum_grow < 1.0 {
            let v = initial_free * sum_grow;
            remaining.map_or(v, |r| v.min(r))
        } else if shrinking && sum_shrink < 1.0 {
            let v = initial_free * sum_shrink;
            remaining.map_or(v, |r| v.max(r))
        } else {
            remaining.unwrap_or(used_flex - used)
        };
        if free.is_normal() {
            if growing && sum_grow > 0.0 {
                for item in items.iter_mut().filter(|i| !i.frozen) {
                    item.target
                        .set(dir.main, free.mul_add(item.grow / sum_grow, item.basis));
                }
            } else if shrinking && sum_shrink > 0.0 {
                let scaled_sum: f32 = items
                    .iter()
                    .filter(|i| !i.frozen)
                    .map(|i| i.inner_basis * i.shrink)
                    .sum();
                if scaled_sum > 0.0 {
                    for item in items.iter_mut().filter(|i| !i.frozen) {
                        let scaled = item.inner_basis * item.shrink;
                        item.target
                            .set(dir.main, free.mul_add(scaled / scaled_sum, item.basis));
                    }
                }
            }
        }
        let mut total_violation = 0.0;
        for item in items.iter_mut().filter(|i| !i.frozen) {
            let target = item.target.get(dir.main);
            let clamped =
                clamp_opt(target, Some(item.min_main), item.max_size.get(dir.main)).max(0.0);
            item.violation = clamped - target;
            item.target.set(dir.main, clamped);
            item.outer_target
                .set(dir.main, clamped + item.margin.sum(dir.main));
            total_violation += item.violation;
        }
        for item in items.iter_mut().filter(|i| !i.frozen) {
            item.frozen = if total_violation > 0.0 {
                item.violation > 0.0
            } else if total_violation < 0.0 {
                item.violation < 0.0
            } else {
                true
            };
        }
    }
}

/// §9.4 step 7: hypothetical cross sizes.
fn determine_hypothetical_cross_size(
    e: &mut Engine<'_>,
    items: &mut [Item],
    c: &Constants,
    known: Size<Option<f32>>,
    available: Size<AvailableSpace>,
    has_main: bool,
) {
    let dir = c.dir;
    let cross_known = !c.wrap && known.get(dir.cross).is_some();
    for item in items.iter_mut() {
        let pb_cross = item.pb.sum(dir.cross);
        if cross_known && item.is_stretched(dir) && !item.participates_in_baseline(dir) {
            continue;
        }
        let available_main = (c.container.get(dir.main) - item.margin.sum(dir.main)).max(0.0);
        let pb = item.pb_sums();
        let t_min = apply_ratio(item.min_size, item.ratio, pb, item.border_box).get(dir.cross);
        let t_max = apply_ratio(item.max_size, item.ratio, pb, item.border_box).get(dir.cross);
        let mut cross = item
            .size
            .get(dir.cross)
            .map(|v| clamp_opt(v, t_min, t_max).max(pb_cross));
        let mut cross_available = match available.get(dir.cross) {
            AvailableSpace::Definite(v) => AvailableSpace::Definite(
                clamp_opt(
                    (c.divided_cross_space(v) - item.margin.sum(dir.cross)).max(0.0),
                    t_min,
                    t_max,
                )
                .max(pb_cross),
            ),
            other => other,
        };
        let stretch = c
            .inner
            .get(dir.cross)
            .map(|v| (c.divided_cross_space(v) - item.margin.sum(dir.cross)).max(0.0));
        match sizing_keyword(
            item.size_style.get_ref(dir.cross),
            stretch,
            c.inner.get(dir.cross),
        ) {
            Some(KeywordSize::Measure(space)) => cross_available = space,
            Some(KeywordSize::Exact(size)) => {
                cross = Some(
                    clamp_opt(
                        size,
                        item.min_size.get(dir.cross),
                        item.max_size.get(dir.cross),
                    )
                    .max(pb_cross),
                );
            }
            None => {}
        }
        let inner_cross = cross.unwrap_or_else(|| {
            let main = has_main.then(|| item.target.get(dir.main));
            let out = e.layout_box(
                item.id,
                Input {
                    known: dir.size(main, None),
                    parent: c.inner,
                    available: {
                        let add = |s: AvailableSpace, m: f32| match s {
                            AvailableSpace::Definite(v) => AvailableSpace::Definite(v + m),
                            other => other,
                        };
                        dir.size(
                            AvailableSpace::Definite(available_main + item.margin.sum(dir.main)),
                            add(cross_available, item.margin.sum(dir.cross)),
                        )
                    },
                    mode: Mode::Size,
                    needs: Needs::axis(dir.cross),
                    sizing: Sizing::Content,
                    definite: item_definiteness(c, item),
                },
            );
            clamp_opt(out.size.get(dir.cross), t_min, t_max).max(pb_cross)
        });
        item.hyp_inner.set(dir.cross, inner_cross);
        item.hyp_outer
            .set(dir.cross, inner_cross + item.margin.sum(dir.cross));
    }
}

/// Baselines of items participating in baseline alignment (row containers).
fn calculate_baselines(
    e: &mut Engine<'_>,
    known: Size<Option<f32>>,
    available: Size<AvailableSpace>,
    lines: &[Line],
    items: &mut [Item],
    c: &Constants,
) {
    let dir = c.dir;
    if !dir.row {
        return;
    }
    for l in lines {
        let count = items[l.items.clone()]
            .iter()
            .filter(|i| i.participates_in_baseline(dir))
            .count();
        if count <= 1 {
            continue;
        }
        for item in &mut items[l.items.clone()] {
            if !item.participates_in_baseline(dir) {
                continue;
            }
            let height_space = known
                .height
                .map_or(available.height, AvailableSpace::Definite);
            let out = e.layout_box(
                item.id,
                Input {
                    known: Size::new(Some(item.target.width), Some(item.hyp_inner.height)),
                    parent: c.inner,
                    available: Size::new(AvailableSpace::Definite(c.container.width), height_space),
                    mode: Mode::Size,
                    needs: Needs::All,
                    sizing: Sizing::Content,
                    definite: item_definiteness(c, item),
                },
            );
            let height = out.size.height;
            let baseline = child_first_baseline(out.first_baseline, height, item.scroll.height)
                .unwrap_or(height);
            item.baseline = baseline + item.margin.top;
        }
    }
}

/// §9.4 step 8: line cross sizes.
fn calculate_cross_size(
    lines: &mut [Line],
    items: &[Item],
    known: Size<Option<f32>>,
    c: &Constants,
) {
    let dir = c.dir;
    let cross_inset = c.inset.sum(dir.cross);
    let min = c.min_size.get(dir.cross);
    let max = c.max_size.get(dir.cross);
    if !c.wrap
        && let Some(cross) = known.get(dir.cross)
    {
        lines[0].cross = (clamp_opt(cross, min, max) - cross_inset).max(0.0);
        return;
    }
    for l in lines.iter_mut() {
        let line_items = &items[l.items.clone()];
        let max_baseline = line_items.iter().map(|i| i.baseline).fold(0.0, f32::max);
        l.cross = line_items
            .iter()
            .map(|i| {
                if i.participates_in_baseline(dir) {
                    max_baseline - i.baseline + i.hyp_outer.get(dir.cross)
                } else {
                    i.hyp_outer.get(dir.cross)
                }
            })
            .fold(0.0, f32::max);
    }
    if !c.wrap {
        lines[0].cross = clamp_opt(
            lines[0].cross,
            min.map(|v| v - cross_inset),
            max.map(|v| v - cross_inset),
        );
    }
}

/// §9.4 step 9: `align-content: stretch` grows lines to the container's minimum cross size.
fn align_content_stretch(lines: &mut [Line], known: Size<Option<f32>>, c: &Constants) {
    if c.align_content.0 != AlignKeyword::Stretch {
        return;
    }
    let dir = c.dir;
    let cross_inset = c.inset.sum(dir.cross);
    let min = c.min_size.get(dir.cross);
    let max = c.max_size.get(dir.cross);
    let container_min = known
        .get(dir.cross)
        .or(min)
        .map_or(0.0, |v| (clamp_opt(v, min, max) - cross_inset).max(0.0));
    let total =
        lines.iter().map(|l| l.cross).sum::<f32>() + sum_gaps(c.gap.get(dir.cross), lines.len());
    if total < container_min && !lines.is_empty() {
        #[allow(clippy::cast_precision_loss)]
        // Line counts are small.
        let add = (container_min - total) / lines.len() as f32;
        for l in lines.iter_mut() {
            l.cross += add;
        }
    }
}

/// §9.4 step 11: used cross sizes (stretching).
fn determine_used_cross_size(e: &Engine<'_>, lines: &[Line], items: &mut [Item], c: &Constants) {
    let tree = e.tree;
    let dir = c.dir;
    for l in lines {
        for item in &mut items[l.items.clone()] {
            let cross = if item.is_stretched(dir) {
                let cs = &tree.get(item.id).style;
                let max = cs.max_size(c.inner).get(dir.cross);
                clamp_opt(
                    (l.cross - item.margin.sum(dir.cross)).max(0.0),
                    item.min_size.get(dir.cross),
                    max,
                )
            } else {
                item.hyp_inner.get(dir.cross)
            };
            item.target.set(dir.cross, cross);
            item.outer_target
                .set(dir.cross, cross + item.margin.sum(dir.cross));
        }
    }
}

/// Content distribution fallback (CSS Align 3 §4.3) for `count` subjects.
fn content_fallback(keyword: AlignKeyword, safe: bool, free: f32, count: usize) -> AlignKeyword {
    let mut keyword = match keyword {
        AlignKeyword::Normal => AlignKeyword::Stretch,
        k => k,
    };
    let mut safe = safe;
    if count <= 1 || free <= 0.0 {
        (keyword, safe) = match keyword {
            AlignKeyword::Stretch => (AlignKeyword::FlexStart, safe),
            AlignKeyword::SpaceBetween => (AlignKeyword::FlexStart, true),
            AlignKeyword::SpaceAround | AlignKeyword::SpaceEvenly => (AlignKeyword::Center, true),
            other => (other, safe),
        };
    }
    if free <= 0.0 && safe {
        keyword = AlignKeyword::Start;
    }
    keyword
}

/// The alignment offset before a subject (the first gets the leading space).
fn content_offset(
    free: f32,
    count: usize,
    gap: f32,
    keyword: AlignKeyword,
    reversed: bool,
    first: bool,
) -> f32 {
    #[allow(clippy::cast_precision_loss)]
    // Counts are small.
    let n = count as f32;
    if first {
        match keyword {
            AlignKeyword::FlexStart => {
                if reversed {
                    free
                } else {
                    0.0
                }
            }
            AlignKeyword::End | AlignKeyword::Right => free,
            AlignKeyword::FlexEnd => {
                if reversed {
                    0.0
                } else {
                    free
                }
            }
            AlignKeyword::Center => free / 2.0,
            AlignKeyword::SpaceAround => {
                if free >= 0.0 {
                    free / n / 2.0
                } else {
                    free / 2.0
                }
            }
            AlignKeyword::SpaceEvenly => {
                if free >= 0.0 {
                    free / (n + 1.0)
                } else {
                    free / 2.0
                }
            }
            _ => 0.0,
        }
    } else {
        let free = free.max(0.0);
        gap + match keyword {
            AlignKeyword::SpaceBetween => free / (n - 1.0),
            AlignKeyword::SpaceAround => free / n,
            AlignKeyword::SpaceEvenly => free / (n + 1.0),
            _ => 0.0,
        }
    }
}

/// Maps `justify-content` `left` / `right` / `start` / `end` to start-relative keywords.
const fn justify_keyword(keyword: AlignKeyword, c: &Constants) -> AlignKeyword {
    let dir = c.dir;
    match keyword {
        // In a row container `left` / `right` are physical; elsewhere they behave as `start`.
        AlignKeyword::Left if dir.row => {
            if c.rtl {
                AlignKeyword::End
            } else {
                AlignKeyword::Start
            }
        }
        AlignKeyword::Right if dir.row => {
            if c.rtl {
                AlignKeyword::Start
            } else {
                AlignKeyword::End
            }
        }
        AlignKeyword::Left | AlignKeyword::Right | AlignKeyword::SelfStart => AlignKeyword::Start,
        AlignKeyword::SelfEnd => AlignKeyword::End,
        k => k,
    }
}

/// §9.5 main-axis auto margins and `justify-content`.
fn distribute_main_free_space(lines: &[Line], items: &mut [Item], c: &Constants) {
    let dir = c.dir;
    for l in lines {
        let line_items = &mut items[l.items.clone()];
        let total_gap = sum_gaps(c.gap.get(dir.main), line_items.len());
        let used: f32 = total_gap
            + line_items
                .iter()
                .map(|i| i.outer_target.get(dir.main))
                .sum::<f32>();
        let mut free = c.inner_container.get(dir.main) - used;
        let autos: usize = line_items
            .iter()
            .map(|i| {
                usize::from(i.margin_auto.start(dir.main))
                    + usize::from(i.margin_auto.end(dir.main))
            })
            .sum();
        if free > 0.0 && autos > 0 {
            #[allow(clippy::cast_precision_loss)]
            // Counts are small.
            let each = free / autos as f32;
            for item in line_items.iter_mut() {
                if item.margin_auto.start(dir.main) {
                    item.margin.set_start(dir.main, each);
                }
                if item.margin_auto.end(dir.main) {
                    item.margin.set_end(dir.main, each);
                }
            }
            free = 0.0;
        }
        let count = line_items.len();
        let gap = c.gap.get(dir.main);
        let justify = justify_keyword(c.justify_content.0, c);
        let mode = content_fallback(justify, c.justify_content.1, free, count);
        let reversed = dir.reverse;
        let mut assign = |(i, item): (usize, &mut Item)| {
            item.offset_main = content_offset(free, count, gap, mode, reversed, i == 0);
        };
        if reversed {
            line_items
                .iter_mut()
                .rev()
                .enumerate()
                .for_each(&mut assign);
        } else {
            line_items.iter_mut().enumerate().for_each(&mut assign);
        }
    }
}

/// §9.6 cross-axis auto margins and `align-self`.
fn resolve_cross_auto_margins(lines: &[Line], items: &mut [Item], c: &Constants) {
    let dir = c.dir;
    for l in lines {
        let line_items = &mut items[l.items.clone()];
        let max_baseline = line_items.iter().map(|i| i.baseline).fold(0.0, f32::max);
        let max_below = line_items
            .iter()
            .filter(|i| i.participates_in_baseline(dir))
            .map(|i| i.outer_target.get(dir.cross) - i.baseline)
            .fold(0.0, f32::max);
        for item in line_items.iter_mut() {
            let free = l.cross - item.outer_target.get(dir.cross);
            let start_auto = item.margin_auto.start(dir.cross);
            let end_auto = item.margin_auto.end(dir.cross);
            if start_auto && end_auto {
                item.margin.set_start(dir.cross, free / 2.0);
                item.margin.set_end(dir.cross, free / 2.0);
            } else if start_auto {
                item.margin.set_start(dir.cross, free);
            } else if end_auto {
                item.margin.set_end(dir.cross, free);
            } else {
                item.offset_cross = align_cross(item, free, max_baseline, max_below, c);
            }
        }
    }
}

fn align_cross(item: &Item, free: f32, max_baseline: f32, max_below: f32, c: &Constants) -> f32 {
    let reverse = !c.dir.row && c.rtl;
    let keyword = if item.align.safe && free < 0.0 {
        AlignKeyword::Start
    } else {
        item.align.keyword
    };
    let flip = c.wrap_reverse ^ reverse;
    match keyword {
        AlignKeyword::Start => {
            if reverse {
                free
            } else {
                0.0
            }
        }
        AlignKeyword::End => {
            if reverse {
                0.0
            } else {
                free
            }
        }
        AlignKeyword::FlexEnd => {
            if flip {
                0.0
            } else {
                free
            }
        }
        AlignKeyword::Center => free / 2.0,
        AlignKeyword::Baseline => {
            if c.dir.row {
                if c.wrap_reverse {
                    let line_cross = free + item.outer_target.get(c.dir.cross);
                    line_cross - max_below - item.baseline
                } else {
                    max_baseline - item.baseline
                }
            } else {
                let column_reverse = reverse && !c.wrap;
                if c.wrap_reverse ^ column_reverse {
                    free
                } else {
                    0.0
                }
            }
        }
        _ => {
            if flip {
                free
            } else {
                0.0
            }
        }
    }
}

/// §9.4 step 15: the container's cross size.
fn determine_container_cross_size(
    lines: &[Line],
    known: Size<Option<f32>>,
    c: &mut Constants,
) -> f32 {
    let dir = c.dir;
    let total_gap = sum_gaps(c.gap.get(dir.cross), lines.len());
    let total: f32 = lines.iter().map(|l| l.cross).sum();
    let inset = c.inset.sum(dir.cross);
    let outer = clamp_opt(
        known.get(dir.cross).unwrap_or(total + total_gap + inset),
        c.min_size.get(dir.cross),
        c.max_size.get(dir.cross),
    )
    .max(inset - c.gutter.get(dir.cross));
    c.container.set(dir.cross, outer);
    c.inner_container.set(dir.cross, (outer - inset).max(0.0));
    total
}

/// §9.6 `align-content`.
fn align_lines(lines: &mut [Line], c: &Constants, total_cross: f32) {
    let dir = c.dir;
    let count = lines.len();
    let gap = c.gap.get(dir.cross);
    let free = c.inner_container.get(dir.cross) - total_cross - sum_gaps(gap, count);
    let keyword = match c.align_content.0 {
        AlignKeyword::Left | AlignKeyword::Right | AlignKeyword::SelfStart => AlignKeyword::Start,
        AlignKeyword::SelfEnd => AlignKeyword::End,
        k => k,
    };
    let mode = content_fallback(keyword, c.align_content.1, free, count);
    let reversed = c.wrap_reverse;
    let mut assign = |(i, l): (usize, &mut Line)| {
        l.offset_cross = content_offset(free, count, gap, mode, reversed, i == 0);
    };
    if reversed {
        lines.iter_mut().rev().enumerate().for_each(&mut assign);
    } else {
        lines.iter_mut().enumerate().for_each(&mut assign);
    }
}

/// Lays out every item at its final size and position.
fn final_layout_pass(
    e: &mut Engine<'_>,
    lines: &[Line],
    items: &mut [Item],
    c: &Constants,
    mode: Mode,
) {
    let dir = c.dir;
    let rtl_column = !dir.row && c.rtl;
    let mut total_cross = if rtl_column {
        c.container.width - c.inset.end(dir.cross)
    } else {
        c.inset.start(dir.cross)
    };
    let order: Vec<usize> = if c.wrap_reverse {
        (0..lines.len()).rev().collect()
    } else {
        (0..lines.len()).collect()
    };
    for li in order {
        let l = &lines[li];
        let mut total_main = if c.rtl && dir.row {
            c.container.width - c.inset.end(dir.main)
        } else {
            c.inset.start(dir.main)
        };
        if rtl_column {
            total_cross -= l.offset_cross + l.cross;
        }
        let indices: Vec<usize> = if dir.reverse {
            l.items.clone().rev().collect()
        } else {
            l.items.clone().collect()
        };
        for ix in indices {
            layout_item(
                e,
                &mut items[ix],
                &mut total_main,
                total_cross,
                l.offset_cross,
                c,
                mode,
            );
        }
        if !rtl_column {
            total_cross += l.offset_cross + l.cross;
        }
    }
}

fn layout_item(
    e: &mut Engine<'_>,
    item: &mut Item,
    total_main: &mut f32,
    total_cross: f32,
    line_offset_cross: f32,
    c: &Constants,
    mode: Mode,
) {
    let dir = c.dir;
    let definite = item_definiteness(c, item);
    let available = Size::new(
        AvailableSpace::Definite(c.container.width.max(0.0)),
        AvailableSpace::Definite(c.container.height.max(0.0)),
    );
    let output = e.layout_box(
        item.id,
        Input {
            known: Size::new(Some(item.target.width), Some(item.target.height)),
            parent: c.inner,
            available,
            mode,
            needs: Needs::All,
            sizing: Sizing::Content,
            definite,
        },
    );
    let size = output.size;
    let rtl_row = dir.row && c.rtl;
    let rtl_column = !dir.row && c.rtl;
    let main_rel = item.relative.get(dir.main);
    let cross_rel = item.relative.get(dir.cross);
    let line_cross = if rtl_column { 0.0 } else { line_offset_cross };
    let offset_main = if rtl_row {
        *total_main - item.offset_main - item.margin.end(dir.main) - main_rel - size.width
    } else {
        *total_main + item.offset_main + item.margin.start(dir.main) + main_rel
    };
    let offset_cross =
        total_cross + item.offset_cross + line_cross + item.margin.start(dir.cross) + cross_rel;
    let inner_baseline =
        child_first_baseline(output.first_baseline, size.height, item.scroll.height)
            .unwrap_or(size.height);
    if dir.row {
        item.baseline = total_cross
            + item.offset_cross
            + line_cross
            + item.margin.start(dir.cross)
            + inner_baseline;
    } else {
        item.baseline =
            *total_main + item.offset_main + item.margin.start(dir.main) + inner_baseline;
    }
    item.location = if dir.row {
        Point::new(offset_main, offset_cross)
    } else {
        Point::new(offset_cross, offset_main)
    };
    if rtl_row {
        *total_main -= item.offset_main + item.margin.sum(dir.main) + size.get(dir.main);
    } else {
        *total_main += item.offset_main + item.margin.sum(dir.main) + size.get(dir.main);
    }
    if let Some(fragment) = output.fragment {
        item.fragment = Some(if fragment.margin == item.margin {
            fragment
        } else {
            let mut fragment = (*fragment).clone();
            fragment.margin = item.margin;
            Arc::new(fragment)
        });
        item.hoisted = output.hoisted;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_fallbacks() {
        assert_eq!(
            content_fallback(AlignKeyword::SpaceBetween, false, 10.0, 1),
            AlignKeyword::FlexStart
        );
        assert_eq!(
            content_fallback(AlignKeyword::Center, true, -10.0, 2),
            AlignKeyword::Start
        );
        assert!(
            (content_offset(30.0, 4, 0.0, AlignKeyword::SpaceBetween, false, false) - 10.0).abs()
                < 0.01
        );
    }
}
