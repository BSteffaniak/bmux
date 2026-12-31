//! The grid track sizing algorithm (CSS Grid 1 §12.3–§12.8, with the CSS Grid 2 rules for
//! items spanning flexible tracks) and the item contributions it consumes (§6.6, §12.4).
//!
//! Tracks are stored with their gutters interleaved (`[gutter, track, gutter, ..., track,
//! gutter]`), so gaps take part in sizing as fixed-size tracks and an item spanning tracks
//! `s..e` covers vector indices `2s + 1 .. 2e`.

use std::ops::Range;

use bmux_css::properties::keywords::Overflow;
use bmux_css::properties::values::{AlignKeyword, Size as CssSize, TrackBreadth, TrackSize};
use bmux_css::values::length::ComputedLengthPercentage;

use super::super::{Engine, Input, Mode, Needs, Sizing, apply_ratio, child_first_baseline};
use crate::boxtree::{BoxId, BoxKind, BoxTree};
use crate::geom::{AvailableSpace, Axis, Sides, Size, clamp_opt};
use crate::style::{StyleExt, resolve_lp};

pub type Lp = ComputedLengthPercentage;

/// A track sizing function.
#[derive(Debug, Clone, PartialEq)]
pub enum Func {
    Length(Lp),
    MinContent,
    MaxContent,
    Auto,
    Flex(f32),
    FitContent(Lp),
}

impl Func {
    pub const ZERO: Self = Self::Length(Lp::Length(0.0));

    /// The fixed size, resolving percentages against `basis`.
    pub fn definite(&self, basis: Option<f32>) -> Option<f32> {
        match self {
            Self::Length(lp) => resolve_lp(lp, basis),
            _ => None,
        }
    }

    /// The fixed size or `fit-content()` argument.
    pub fn definite_limit(&self, basis: Option<f32>) -> Option<f32> {
        match self {
            Self::FitContent(lp) => resolve_lp(lp, basis),
            _ => self.definite(basis),
        }
    }

    pub const fn uses_percentage(&self) -> bool {
        match self {
            Self::Length(lp) | Self::FitContent(lp) => !matches!(lp, Lp::Length(_)),
            _ => false,
        }
    }

    /// `auto`, or a percentage that cannot resolve yet.
    pub const fn behaves_as_auto(&self, basis: Option<f32>) -> bool {
        matches!(self, Self::Auto) || (basis.is_none() && self.uses_percentage())
    }

    pub const fn is_intrinsic(&self) -> bool {
        matches!(
            self,
            Self::MinContent | Self::MaxContent | Self::Auto | Self::FitContent(_)
        )
    }

    pub const fn is_max_content_alike(&self) -> bool {
        matches!(self, Self::MaxContent | Self::Auto | Self::FitContent(_))
    }

    pub const fn is_max_or_fit_content(&self) -> bool {
        matches!(self, Self::MaxContent | Self::FitContent(_))
    }

    pub const fn is_min_or_max_content(&self) -> bool {
        matches!(self, Self::MinContent | Self::MaxContent)
    }

    pub const fn is_flex(&self) -> bool {
        matches!(self, Self::Flex(_))
    }
}

fn breadth(b: &TrackBreadth<Lp>) -> Func {
    match b {
        TrackBreadth::Length(lp) => Func::Length(lp.clone()),
        TrackBreadth::Flex(f) => Func::Flex(*f),
        TrackBreadth::Auto => Func::Auto,
        TrackBreadth::MinContent => Func::MinContent,
        TrackBreadth::MaxContent => Func::MaxContent,
    }
}

/// The (min, max) sizing functions of a track size.
pub fn track_funcs(size: &TrackSize<Lp>) -> (Func, Func) {
    let min_of = |f: Func| if f.is_flex() { Func::Auto } else { f };
    match size {
        TrackSize::Breadth(b) => {
            let f = breadth(b);
            (min_of(f.clone()), f)
        }
        TrackSize::MinMax(min, max) => (min_of(breadth(min)), breadth(max)),
        TrackSize::FitContent(lp) => (Func::Auto, Func::FitContent(lp.clone())),
    }
}

/// A track (or gutter) during sizing.
#[derive(Debug, Clone)]
pub struct Track {
    pub min: Func,
    pub max: Func,
    pub base: f32,
    pub limit: f32,
    pub incurred: f32,
    pub planned_base: f32,
    pub planned_limit: f32,
    pub infinitely_growable: bool,
    pub fit_limit: f32,
    pub collapsed: bool,
    pub gutter: bool,
    /// The physical offset of the track's start edge from the container's border box.
    pub offset: f32,
    /// Extra size an item spanning this gutter is estimated to gain from content alignment.
    pub alignment_adjustment: f32,
}

impl Track {
    pub const fn new(min: Func, max: Func) -> Self {
        Self {
            min,
            max,
            base: 0.0,
            limit: 0.0,
            incurred: 0.0,
            planned_base: 0.0,
            planned_limit: 0.0,
            infinitely_growable: false,
            fit_limit: f32::INFINITY,
            collapsed: false,
            gutter: false,
            offset: 0.0,
            alignment_adjustment: 0.0,
        }
    }

    pub fn gutter(size: Func) -> Self {
        let mut track = Self::new(size.clone(), size);
        track.gutter = true;
        track
    }

    pub fn collapse(&mut self) {
        self.collapsed = true;
        self.min = Func::ZERO;
        self.max = Func::ZERO;
        self.fit_limit = f32::INFINITY;
    }

    pub const fn is_flex(&self) -> bool {
        self.max.is_flex()
    }

    pub const fn flex(&self) -> f32 {
        match self.max {
            Func::Flex(f) => f,
            _ => 0.0,
        }
    }

    pub const fn uses_percentage(&self) -> bool {
        self.min.uses_percentage() || self.max.uses_percentage()
    }

    pub const fn has_intrinsic(&self) -> bool {
        self.min.is_intrinsic() || self.max.is_intrinsic()
    }

    const fn fit_limited_growth_limit(&self) -> f32 {
        self.limit.min(self.fit_limit)
    }
}

/// The vector index range of tracks (and inner gutters) spanned by `span`.
pub const fn vec_range(span: (usize, usize)) -> Range<usize> {
    2 * span.0 + 1..2 * span.1
}

/// Resolved self-alignment of an item along one axis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelfAlign {
    pub keyword: AlignKeyword,
    pub safe: bool,
}

/// A cached `known_dims` result: (grid area, known sizes).
type KnownCache = (Size<Option<f32>>, Size<Option<f32>>);

/// A grid item during sizing and positioning.
#[derive(Debug, Clone)]
pub struct Item {
    pub id: BoxId,
    /// Track index ranges (excluding gutters).
    pub column: (usize, usize),
    pub row: (usize, usize),
    pub justify: SelfAlign,
    pub align: SelfAlign,
    pub replaced: bool,
    /// Whether the item is a scroll container in (x, y).
    pub scroll: Size<bool>,
    pub crosses_flex: Size<bool>,
    pub crosses_intrinsic: Size<bool>,
    pub baseline_shim: f32,
    pub baseline: Option<f32>,
    pub area_cache: Option<Size<Option<f32>>>,
    known_cache: Option<KnownCache>,
    pub min_cache: Size<Option<f32>>,
    pub max_cache: Size<Option<f32>>,
    pub minimum_cache: Size<Option<f32>>,
    /// Final position results (relative to the container's border box).
    pub y: f32,
    pub height: f32,
    /// Whether the item contributes to track sizing in (columns, rows).
    pub contributes: Size<bool>,
    /// A subgrid's item flattened into this grid for sizing only (never positioned).
    pub flattened: bool,
    /// Extra margins at subgrid edges (the subgrid's margin, border and padding).
    pub edge_extra: Sides,
}

impl Item {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        tree: &BoxTree,
        id: BoxId,
        column: (usize, usize),
        row: (usize, usize),
        justify: SelfAlign,
        align: SelfAlign,
    ) -> Self {
        let b = tree.get(id);
        let r = &b.style.reset;
        let scroll =
            |o: Overflow| matches!(o, Overflow::Hidden | Overflow::Scroll | Overflow::Auto);
        Self {
            id,
            column,
            row,
            justify,
            align,
            replaced: matches!(b.kind, BoxKind::Replaced(_)),
            scroll: Size::new(scroll(r.overflow_x), scroll(r.overflow_y)),
            crosses_flex: Size::new(false, false),
            crosses_intrinsic: Size::new(false, false),
            baseline_shim: 0.0,
            baseline: None,
            area_cache: None,
            known_cache: None,
            min_cache: Size::new(None, None),
            max_cache: Size::new(None, None),
            minimum_cache: Size::new(None, None),
            y: 0.0,
            height: 0.0,
            contributes: Size::new(true, true),
            flattened: false,
            edge_extra: Sides::ZERO,
        }
    }

    pub const fn span_of(&self, axis: Axis) -> (usize, usize) {
        match axis {
            Axis::Horizontal => self.column,
            Axis::Vertical => self.row,
        }
    }

    pub const fn range(&self, axis: Axis) -> Range<usize> {
        vec_range(self.span_of(axis))
    }

    pub const fn span(&self, axis: Axis) -> usize {
        let s = self.span_of(axis);
        s.1 - s.0
    }

    fn spans_matching(&self, axis: Axis, tracks: &[Track], f: impl Fn(&Track) -> bool) -> bool {
        tracks[self.range(axis)].iter().any(f)
    }

    /// `align-self: baseline` with no auto block margins and no cyclic block size.
    pub fn participates_in_baseline(&self, tree: &BoxTree) -> bool {
        if self.flattened || self.align.keyword != AlignKeyword::Baseline {
            return false;
        }
        let style = &tree.get(self.id).style;
        let margin = style.margin(None);
        if margin.top.is_none() || margin.bottom.is_none() {
            return false;
        }
        let percent_height = matches!(&style.reset.height, CssSize::LengthPercentage(lp) if lp.as_length().is_none());
        !(percent_height && (self.crosses_intrinsic.height || self.crosses_flex.height))
    }

    pub const fn clear_caches(&mut self, axis: Axis) {
        self.area_cache = None;
        self.min_cache.set(axis, None);
        self.max_cache.set(axis, None);
        self.minimum_cache.set(axis, None);
    }

    pub const fn reset_known(&mut self) {
        self.known_cache = None;
    }
}

/// Margin sums used by contributions: horizontal percentages resolve against zero, vertical
/// ones against `width`; the baseline shim counts as top margin.
pub fn contribution_margins(tree: &BoxTree, item: &Item, width: Option<f32>) -> Size {
    let style = &tree.get(item.id).style;
    let h = style.margin(Some(0.0));
    let v = style.margin(width);
    Size::new(
        h.left.unwrap_or(0.0) + h.right.unwrap_or(0.0) + item.edge_extra.horizontal(),
        v.top.unwrap_or(0.0)
            + v.bottom.unwrap_or(0.0)
            + item.baseline_shim
            + item.edge_extra.vertical(),
    )
}

const fn is_keyword(size: &CssSize<Lp>) -> bool {
    matches!(
        size,
        CssSize::MinContent | CssSize::MaxContent | CssSize::FitContent(_) | CssSize::Stretch
    )
}

/// Whether `normal` / `stretch` alignment stretches the item.
pub const fn is_stretch_aligned(align: SelfAlign, replaced: bool) -> bool {
    match align.keyword {
        AlignKeyword::Stretch => true,
        AlignKeyword::Normal => !replaced,
        _ => false,
    }
}

/// The sizes the item is laid out with for contributions: its definite preferred size, or
/// the stretched grid area, clamped by min / max (border box).
pub fn known_dims(tree: &BoxTree, item: &mut Item, area: Size<Option<f32>>) -> Size<Option<f32>> {
    if let Some((key, value)) = item.known_cache
        && key == area
    {
        return value;
    }
    let style = &tree.get(item.id).style;
    let margins = contribution_margins(tree, item, area.width);
    let pb = style.padding_border(area.width).sums();
    let ratio = style.ratio();
    let border_box = style.is_border_box();
    let preferred = apply_ratio(style.preferred_size(area), ratio, pb, border_box);
    let min = style.min_size(area);
    let min = Size::new(
        Some(min.width.unwrap_or(pb.width).max(pb.width)),
        Some(min.height.unwrap_or(pb.height).max(pb.height)),
    );
    let max = style.max_size(area);
    let stretch = Size::new(
        area.width.map(|w| (w - margins.width).max(0.0)),
        area.height.map(|h| (h - margins.height).max(0.0)),
    );
    let margin = style.margin(None);
    let r = &style.reset;
    let width = preferred.width.or_else(|| {
        if is_keyword(&r.width) {
            return matches!(r.width, CssSize::Stretch)
                .then_some(stretch.width)
                .flatten();
        }
        (margin.left.is_some()
            && margin.right.is_some()
            && is_stretch_aligned(item.justify, item.replaced))
        .then_some(stretch.width)
        .flatten()
    });
    let size = apply_ratio(Size::new(width, preferred.height), ratio, pb, border_box);
    let height = size.height.or_else(|| {
        if is_keyword(&r.height) {
            return matches!(r.height, CssSize::Stretch)
                .then_some(stretch.height)
                .flatten();
        }
        (margin.top.is_some()
            && margin.bottom.is_some()
            && is_stretch_aligned(item.align, item.replaced))
        .then_some(stretch.height)
        .flatten()
    });
    let size = apply_ratio(Size::new(size.width, height), ratio, pb, border_box);
    let value = Size::new(
        size.width.map(|w| clamp_opt(w, min.width, max.width)),
        size.height.map(|h| clamp_opt(h, min.height, max.height)),
    );
    item.known_cache = Some((area, value));
    value
}

/// The content size of an item in `axis` (border box, without margins) under a min- or
/// max-content constraint, laid out in `area`.
pub fn content_size(
    e: &mut Engine<'_>,
    item: &mut Item,
    axis: Axis,
    area: Size<Option<f32>>,
    available: Size<Option<f32>>,
    constraint: AvailableSpace,
) -> f32 {
    let tree = e.tree;
    let known = known_dims(tree, item, area);
    if let Some(v) = known.get(axis) {
        return v;
    }
    // The available space is for the margin box; the baseline shim is not a real margin.
    let mut space = available.map(|v| v.map_or(constraint, AvailableSpace::Definite));
    if let Some(h) = available.height {
        space.height = AvailableSpace::Definite((h - item.baseline_shim).max(0.0));
    }
    let out = e.layout_box(
        item.id,
        Input {
            known,
            parent: area,
            available: space,
            mode: Mode::Size,
            needs: Needs::axis(axis),
            sizing: Sizing::Inherent,
            definite: crate::geom::Size::new(true, true),
        },
    );
    out.size.get(axis)
}

/// How the size of a track in the other axis is estimated during sizing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Estimate {
    /// The track's max sizing function if definite.
    MaxDefinite,
    /// The track's base size.
    Base,
}

impl Estimate {
    fn of(self, track: &Track, basis: Option<f32>) -> Option<f32> {
        match self {
            Self::MaxDefinite => track.max.definite(basis),
            Self::Base => Some(track.base),
        }
    }
}

/// Computes item contributions for one axis.
pub struct Sizer<'t> {
    pub axis: Axis,
    pub inner: Size<Option<f32>>,
    pub estimate: Estimate,
    pub other: &'t [Track],
}

impl Sizer<'_> {
    pub fn area(&self, item: &mut Item, tracks: &[Track]) -> Size<Option<f32>> {
        if let Some(cached) = item.area_cache {
            return cached;
        }
        let area = grid_area_size(
            item,
            self.axis,
            tracks,
            self.other,
            self.inner,
            self.estimate,
        );
        item.area_cache = Some(area);
        area
    }

    fn margins(&self, tree: &BoxTree, item: &Item, area: Size<Option<f32>>) -> f32 {
        let mut available = area;
        available.set(self.axis, None);
        contribution_margins(tree, item, available.width).get(self.axis)
    }

    pub fn min_content(&self, e: &mut Engine<'_>, item: &mut Item, tracks: &[Track]) -> f32 {
        let area = self.area(item, tracks);
        let margins = self.margins(e.tree, item, area);
        let value = if let Some(v) = item.min_cache.get(self.axis) {
            v
        } else {
            let mut available = area;
            available.set(self.axis, None);
            let v = content_size(
                e,
                item,
                self.axis,
                area,
                available,
                AvailableSpace::MinContent,
            );
            item.min_cache.set(self.axis, Some(v));
            v
        };
        value + margins
    }

    pub fn max_content(&self, e: &mut Engine<'_>, item: &mut Item, tracks: &[Track]) -> f32 {
        let area = self.area(item, tracks);
        let margins = self.margins(e.tree, item, area);
        let value = if let Some(v) = item.max_cache.get(self.axis) {
            v
        } else {
            let mut available = area;
            available.set(self.axis, None);
            let v = content_size(
                e,
                item,
                self.axis,
                area,
                available,
                AvailableSpace::MaxContent,
            );
            item.max_cache.set(self.axis, Some(v));
            v
        };
        value + margins
    }

    /// The minimum contribution (§6.6): the outer size from the item's used minimum size.
    pub fn minimum(&self, e: &mut Engine<'_>, item: &mut Item, tracks: &[Track]) -> f32 {
        let area = self.area(item, tracks);
        let margins = self.margins(e.tree, item, area);
        let value = if let Some(v) = item.minimum_cache.get(self.axis) {
            v
        } else {
            let v = self.minimum_inner(e, item, tracks, area);
            item.minimum_cache.set(self.axis, Some(v));
            v
        };
        value + margins
    }

    fn minimum_inner(
        &self,
        e: &mut Engine<'_>,
        item: &mut Item,
        tracks: &[Track],
        area: Size<Option<f32>>,
    ) -> f32 {
        let tree = e.tree;
        let axis = self.axis;
        let style = &tree.get(item.id).style;
        let pb = style.padding_border(area.width).sums();
        let ratio = style.ratio();
        let border_box = style.is_border_box();
        let preferred = apply_ratio(style.preferred_size(area), ratio, pb, border_box);
        let r = &style.reset;
        let (size_style, min_style, max_style) = match axis {
            Axis::Horizontal => (&r.width, &r.min_width, &r.max_width),
            Axis::Vertical => (&r.height, &r.min_height, &r.max_height),
        };
        if let Some(size) = preferred.get(axis) {
            if matches!(min_style, CssSize::Auto) && matches!(max_style, CssSize::Auto) {
                return size;
            }
            let basis = area.get(axis);
            let max_basis = if item.replaced {
                basis.or(Some(0.0))
            } else {
                basis
            };
            let mut min_cb = area;
            min_cb.set(axis, basis);
            let mut max_cb = area;
            max_cb.set(axis, max_basis);
            return clamp_opt(
                size,
                style.min_size(min_cb).get(axis),
                style.max_size(max_cb).get(axis),
            );
        }
        if is_keyword(size_style) && !matches!(size_style, CssSize::Stretch) {
            return self.min_content(e, item, tracks) - self.margins(tree, item, area);
        }
        let zero_area = area.map(|v| Some(v.unwrap_or(0.0)));
        let min = apply_ratio(style.min_size(zero_area), ratio, pb, border_box);
        if let Some(min) = min.get(axis) {
            return min;
        }
        if item.scroll.get(axis) {
            return 0.0;
        }
        let spanned = &tracks[item.range(axis)];
        let basis = self.inner.get(axis);
        let spans_auto = spanned.iter().any(|t| t.min.behaves_as_auto(basis));
        let use_content = spans_auto && (spanned.len() == 1 || !spanned.iter().any(Track::is_flex));
        if !use_content {
            return 0.0;
        }
        let content = self.min_content(e, item, tracks) - self.margins(tree, item, area);
        let limit: Option<f32> = spanned.iter().map(|t| t.max.definite(basis)).sum();
        let margins = contribution_margins(tree, item, area.width).get(axis);
        limit.map_or(content, |limit| {
            content.min((limit - margins).max(pb.get(axis)))
        })
    }
}

/// The grid area size of an item for contributions: definite in the sizing axis only when
/// every spanned track is fixed, estimated in the other axis.
pub fn grid_area_size(
    item: &Item,
    axis: Axis,
    tracks: &[Track],
    other: &[Track],
    inner: Size<Option<f32>>,
    estimate: Estimate,
) -> Size<Option<f32>> {
    let basis = inner.get(axis);
    let own: Option<f32> = tracks[item.range(axis)]
        .iter()
        .map(|t| {
            let min = t.min.definite(basis)?;
            let max = t.max.definite(basis)?;
            ((min - max).abs() < f32::EPSILON).then_some(t.base)
        })
        .sum();
    let other_axis = axis.other();
    let other_basis = inner.get(other_axis);
    let estimated: Option<f32> = other[item.range(other_axis)]
        .iter()
        .map(|t| {
            estimate
                .of(t, other_basis)
                .map(|s| s + t.alignment_adjustment)
        })
        .sum();
    let mut size = Size::new(None, None);
    size.set(axis, own);
    size.set(other_axis, estimated);
    size
}

/// Inputs to one run of the track sizing algorithm.
pub struct AxisParams {
    pub axis: Axis,
    pub min_size: Option<f32>,
    pub max_size: Option<f32>,
    /// Whether this axis' content distribution is `stretch` (or `normal`).
    pub stretch: bool,
    /// The other axis' content distribution, for the gutter estimate.
    pub other_alignment: AlignKeyword,
    pub available: Size<AvailableSpace>,
    pub inner: Size<Option<f32>>,
    pub estimate: Estimate,
    pub baselines: bool,
}

/// The track sizing algorithm (§12.3) for one axis.
pub fn size_tracks(
    e: &mut Engine<'_>,
    p: &AxisParams,
    tracks: &mut [Track],
    other: &mut [Track],
    items: &mut [Item],
) {
    let axis = p.axis;
    // §12.4 initialize.
    let basis = p.inner.get(axis).or(p.min_size);
    for track in tracks.iter_mut() {
        track.base = track.min.definite(basis).unwrap_or(0.0);
        track.limit = track.max.definite(basis).unwrap_or(f32::INFINITY);
        if track.limit < track.base {
            track.limit = track.base;
        }
    }
    let axis_inner = p.inner.get(axis);
    for track in tracks.iter_mut() {
        track.fit_limit = match &track.max {
            Func::FitContent(lp) => resolve_lp(lp, axis_inner).unwrap_or(f32::INFINITY),
            _ => f32::INFINITY,
        };
    }
    if p.baselines {
        resolve_baselines(e, axis, items, p.inner);
    }
    if tracks
        .iter()
        .all(|t| (t.base - t.limit).abs() < f32::EPSILON && t.min.definite(basis).is_some())
    {
        return;
    }
    // Gutter adjustment from the other axis' content alignment.
    let adjustment = gutter_adjustment(
        p.other_alignment,
        p.inner.get(axis.other()),
        p.estimate,
        other,
    );
    if other.len() > 3 {
        let len = other.len();
        for track in other[2..len].iter_mut().step_by(2) {
            track.alignment_adjustment = adjustment;
        }
    }
    resolve_intrinsic(e, p, tracks, other, items);
    maximize(tracks, p.available.get(axis));
    let expansion = p.inner.get(axis).map_or_else(
        || match p.available.get(axis) {
            AvailableSpace::MinContent if axis == Axis::Horizontal => AvailableSpace::MinContent,
            _ => AvailableSpace::MaxContent,
        },
        AvailableSpace::Definite,
    );
    expand_flexible(e, p, tracks, other, items, expansion);
    if p.stretch {
        stretch_auto(tracks, p.min_size, expansion);
    }
}

/// §11.5.1 baseline shims for items aligned by their first baseline in the same row.
fn resolve_baselines(e: &mut Engine<'_>, axis: Axis, items: &mut [Item], inner: Size<Option<f32>>) {
    let tree = e.tree;
    let other = axis.other();
    let mut order: Vec<usize> = (0..items.len()).collect();
    order.sort_by_key(|&i| items[i].span_of(other).0);
    let mut start = 0;
    while start < order.len() {
        let row = items[order[start]].span_of(other).0;
        let mut end = start;
        while end < order.len() && items[order[end]].span_of(other).0 == row {
            end += 1;
        }
        let group: Vec<usize> = order[start..end].to_vec();
        start = end;
        let participating: Vec<usize> = group
            .iter()
            .copied()
            .filter(|&i| items[i].participates_in_baseline(tree))
            .collect();
        if participating.len() <= 1 {
            continue;
        }
        for &i in &participating {
            let out = e.layout_box(
                items[i].id,
                Input {
                    known: Size::NONE,
                    parent: inner,
                    available: Size::new(AvailableSpace::MinContent, AvailableSpace::MinContent),
                    mode: Mode::Size,
                    needs: Needs::All,
                    sizing: Sizing::Inherent,
                    definite: crate::geom::Size::new(true, true),
                },
            );
            let height = out.size.height;
            let baseline = child_first_baseline(out.first_baseline, height, items[i].scroll.height)
                .unwrap_or(height);
            items[i].baseline = Some(baseline);
        }
        let margin_box_baseline = |item: &Item| {
            let top = tree
                .get(item.id)
                .style
                .margin(inner.width)
                .top
                .unwrap_or(0.0);
            item.baseline.unwrap_or(0.0) + top
        };
        let max = participating
            .iter()
            .map(|&i| margin_box_baseline(&items[i]))
            .fold(f32::NEG_INFINITY, f32::max);
        for &i in &participating {
            items[i].baseline_shim = max - margin_box_baseline(&items[i]);
            items[i].reset_known();
        }
    }
}

fn gutter_adjustment(
    alignment: AlignKeyword,
    inner: Option<f32>,
    estimate: Estimate,
    tracks: &[Track],
) -> f32 {
    if tracks.len() <= 1 {
        return 0.0;
    }
    let (outer, inner_weight) = match alignment {
        AlignKeyword::SpaceBetween => (0, 1),
        AlignKeyword::SpaceAround => (1, 2),
        AlignKeyword::SpaceEvenly => (1, 1),
        AlignKeyword::Normal | AlignKeyword::Stretch => (0, 0),
        _ => (1, 0),
    };
    if inner_weight == 0 {
        return 0.0;
    }
    let Some(size) = inner else {
        return 0.0;
    };
    let sum: Option<f32> = tracks.iter().map(|t| estimate.of(t, Some(size))).sum();
    let free = sum.map_or(0.0, |s| (size - s).max(0.0));
    let weighted = ((tracks.len() - 3) / 2) * inner_weight + 2 * outer;
    #[allow(clippy::cast_precision_loss)]
    // Track counts are small.
    let per = free / weighted as f32 * inner_weight as f32;
    per
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Contribution {
    Minimum,
    Maximum,
}

fn flush_base(tracks: &mut [Track]) {
    for track in tracks {
        track.base += track.planned_base;
        track.planned_base = 0.0;
    }
}

fn flush_limit(tracks: &mut [Track], set_infinitely_growable: bool) {
    for track in tracks {
        if track.planned_limit > 0.0 {
            track.limit = if track.limit.is_infinite() {
                track.base + track.planned_limit
            } else {
                track.limit + track.planned_limit
            };
            track.infinitely_growable = set_infinitely_growable;
        } else {
            track.infinitely_growable = false;
        }
        track.planned_limit = 0.0;
    }
}

fn crossed_flex_sum(tracks: &[Track]) -> f32 {
    tracks.iter().filter(|t| t.is_flex()).map(Track::flex).sum()
}

/// §12.5 resolve intrinsic track sizes.
#[allow(clippy::too_many_lines)]
// The steps share the item sizer and per-batch state.
fn resolve_intrinsic(
    e: &mut Engine<'_>,
    p: &AxisParams,
    tracks: &mut [Track],
    other: &[Track],
    items: &mut [Item],
) {
    let axis = p.axis;
    let available = p.available.get(axis);
    let inner = p.inner.get(axis);
    let sizer = Sizer {
        axis,
        inner: p.inner,
        estimate: p.estimate,
        other,
    };
    // Items not crossing flexible tracks by span, then all items crossing them.
    let mut order: Vec<usize> = (0..items.len())
        .filter(|&i| items[i].contributes.get(axis) && !items[i].crosses_flex.get(axis))
        .collect();
    order.sort_by_key(|&i| items[i].span(axis));
    let flex_start = order.len();
    order.extend(
        (0..items.len())
            .filter(|&i| items[i].contributes.get(axis) && items[i].crosses_flex.get(axis)),
    );
    // Batches: items of one span not crossing flexible tracks, by span, then every item
    // crossing them.
    let mut next = 0;
    while next < order.len() {
        let (range, is_flex) = if next < flex_start {
            let span = items[order[next]].span(axis);
            let mut end = next;
            while end < flex_start && items[order[end]].span(axis) == span {
                end += 1;
            }
            (next..end, false)
        } else {
            (flex_start..order.len(), true)
        };
        next = range.end;
        let batch = &order[range];
        if !is_flex && items[batch[0]].span(axis) == 1 {
            for &ix in batch {
                let item = &mut items[ix];
                let ti = item.range(axis).start;
                let min = tracks[ti].min.clone();
                let base = tracks[ti].base;
                let new_base = match min {
                    Func::MinContent => base.max(sizer.min_content(e, item, tracks)),
                    Func::MaxContent => base.max(sizer.max_content(e, item, tracks)),
                    ref f if f.behaves_as_auto(inner) => {
                        let space = match available {
                            AvailableSpace::MinContent | AvailableSpace::MaxContent
                                if !item.scroll.get(axis) =>
                            {
                                let minimum = sizer.minimum(e, item, tracks);
                                let min_content = sizer.min_content(e, item, tracks);
                                let limit = tracks[ti].max.definite_limit(inner);
                                limit
                                    .map_or(min_content, |l| min_content.min(l))
                                    .max(minimum)
                            }
                            _ => sizer.minimum(e, item, tracks),
                        };
                        base.max(space)
                    }
                    _ => base,
                };
                tracks[ti].base = new_base;
                let max = tracks[ti].max.clone();
                let fit = tracks[ti].fit_limit;
                let min_content = if tracks[ti].has_intrinsic() {
                    Some(sizer.min_content(e, item, tracks))
                } else {
                    None
                };
                let planned = if matches!(max, Func::FitContent(_)) {
                    let max_content = sizer.max_content(e, item, tracks).min(fit);
                    match min_content {
                        Some(mc) if !item.scroll.get(axis) => Some(mc.max(max_content)),
                        _ => Some(max_content),
                    }
                } else if max.is_max_content_alike() || (max.uses_percentage() && inner.is_none()) {
                    Some(sizer.max_content(e, item, tracks))
                } else if max.is_intrinsic() {
                    min_content
                } else {
                    None
                };
                if let Some(planned) = planned {
                    tracks[ti].planned_limit = tracks[ti].planned_limit.max(planned);
                }
            }
            for track in tracks.iter_mut() {
                if track.planned_limit > 0.0 {
                    track.limit = if track.limit.is_infinite() {
                        track.planned_limit
                    } else {
                        track.limit.max(track.planned_limit)
                    };
                }
                track.infinitely_growable = false;
                track.planned_limit = 0.0;
                if track.limit < track.base {
                    track.limit = track.base;
                }
            }
            continue;
        }

        // 1. Intrinsic minimums.
        for &ix in batch {
            let item = &mut items[ix];
            if !item.crosses_intrinsic.get(axis) {
                continue;
            }
            let space = match available {
                AvailableSpace::MinContent | AvailableSpace::MaxContent
                    if !item.scroll.get(axis) =>
                {
                    let minimum = sizer.minimum(e, item, tracks);
                    let min_content = sizer.min_content(e, item, tracks);
                    let limit = spanned_limit(&tracks[item.range(axis)], inner);
                    let limited = limit
                        .map_or(min_content, |l| min_content.min(l))
                        .max(minimum);
                    if is_flex {
                        let spanned = &tracks[item.range(axis)];
                        let inflexible: f32 = spanned
                            .iter()
                            .filter(|t| !t.is_flex())
                            .map(|t| t.base)
                            .sum();
                        let scale = crossed_flex_sum(spanned).min(1.0);
                        let excess = (limited - inflexible).max(0.0);
                        minimum.max(excess.mul_add(scale, inflexible))
                    } else {
                        limited
                    }
                }
                _ => sizer.minimum(e, item, tracks),
            };
            if space > 0.0 {
                let range = item.range(axis);
                let scroll = item.scroll.get(axis);
                let affected = |t: &Track| t.min.definite(inner).is_none();
                if scroll {
                    distribute_base(
                        is_flex,
                        space,
                        &mut tracks[range],
                        affected,
                        Track::fit_limited_growth_limit,
                        Contribution::Minimum,
                    );
                } else {
                    distribute_base(
                        is_flex,
                        space,
                        &mut tracks[range],
                        affected,
                        |t| t.limit,
                        Contribution::Minimum,
                    );
                }
            }
        }
        flush_base(tracks);

        // 2. Content-based minimums.
        let content_min = |t: &Track| t.min.is_min_or_max_content();
        for &ix in batch {
            let item = &mut items[ix];
            if !item.spans_matching(axis, tracks, content_min) {
                continue;
            }
            let space = sizer.min_content(e, item, tracks);
            if space > 0.0 {
                let range = item.range(axis);
                if item.scroll.get(axis) {
                    distribute_base(
                        is_flex,
                        space,
                        &mut tracks[range],
                        content_min,
                        Track::fit_limited_growth_limit,
                        Contribution::Minimum,
                    );
                } else {
                    distribute_base(
                        is_flex,
                        space,
                        &mut tracks[range],
                        content_min,
                        |t| t.limit,
                        Contribution::Minimum,
                    );
                }
            }
        }
        flush_base(tracks);

        // 3. Max-content minimums.
        let auto_min =
            |t: &Track| matches!(t.min, Func::Auto) && !matches!(t.max, Func::MinContent);
        let max_content_min = |t: &Track| matches!(t.min, Func::MaxContent);
        if available == AvailableSpace::MaxContent {
            for &ix in batch {
                let item = &mut items[ix];
                if !item.spans_matching(axis, tracks, |t| auto_min(t) || max_content_min(t)) {
                    continue;
                }
                let max_content = sizer.max_content(e, item, tracks);
                let limit = spanned_limit(&tracks[item.range(axis)], inner);
                let mut space = limit.map_or(max_content, |l| max_content.min(l));
                if is_flex {
                    let spanned = &tracks[item.range(axis)];
                    let inflexible: f32 = spanned
                        .iter()
                        .filter(|t| !t.is_flex())
                        .map(|t| t.base)
                        .sum();
                    let scale = crossed_flex_sum(spanned).min(1.0);
                    space = (space - inflexible).max(0.0).mul_add(scale, inflexible);
                }
                if space > 0.0 {
                    let range = item.range(axis);
                    let slice = &mut tracks[range];
                    if slice.iter().any(max_content_min) {
                        distribute_base(
                            is_flex,
                            space,
                            slice,
                            max_content_min,
                            |_| f32::INFINITY,
                            Contribution::Maximum,
                        );
                    } else {
                        distribute_base(
                            is_flex,
                            space,
                            slice,
                            auto_min,
                            Track::fit_limited_growth_limit,
                            Contribution::Maximum,
                        );
                    }
                }
            }
            flush_base(tracks);
        }
        for &ix in batch {
            let item = &mut items[ix];
            if !item.spans_matching(axis, tracks, max_content_min) {
                continue;
            }
            let space = sizer.max_content(e, item, tracks);
            if space > 0.0 {
                let range = item.range(axis);
                distribute_base(
                    is_flex,
                    space,
                    &mut tracks[range],
                    max_content_min,
                    |t| t.limit,
                    Contribution::Maximum,
                );
            }
        }
        flush_base(tracks);

        // 4. Growth limits below base sizes.
        for track in tracks.iter_mut() {
            if track.limit < track.base {
                track.limit = track.base;
            }
        }

        if !is_flex {
            // 5. Intrinsic maximums.
            let intrinsic_max = |t: &Track| t.max.definite(inner).is_none();
            for &ix in batch {
                let item = &mut items[ix];
                if !item.spans_matching(axis, tracks, intrinsic_max) {
                    continue;
                }
                let space = sizer.min_content(e, item, tracks);
                if space > 0.0 {
                    let range = item.range(axis);
                    distribute_limit(space, &mut tracks[range], intrinsic_max);
                }
            }
            flush_limit(tracks, true);
            // 6. Max-content maximums.
            let max_content_max = |t: &Track| {
                t.max.is_max_content_alike() || (t.max.uses_percentage() && inner.is_none())
            };
            for &ix in batch {
                let item = &mut items[ix];
                if !item.spans_matching(axis, tracks, max_content_max) {
                    continue;
                }
                let space = sizer.max_content(e, item, tracks);
                if space > 0.0 {
                    let range = item.range(axis);
                    distribute_limit(space, &mut tracks[range], max_content_max);
                }
            }
            flush_limit(tracks, false);
        }
    }
    // Step 5: infinite growth limits become base sizes.
    for track in tracks.iter_mut() {
        if track.limit.is_infinite() {
            track.limit = track.base;
        }
    }
}

/// The sum of fixed max sizing functions (or `fit-content()` arguments) when every spanned
/// track has one.
fn spanned_limit(spanned: &[Track], basis: Option<f32>) -> Option<f32> {
    spanned.iter().map(|t| t.max.definite_limit(basis)).sum()
}

const THRESHOLD: f32 = 0.000_001;

/// §12.5.1 distributing extra space to base sizes.
fn distribute_base(
    is_flex: bool,
    space: f32,
    tracks: &mut [Track],
    affected: impl Fn(&Track) -> bool,
    limit: impl Fn(&Track) -> f32,
    kind: Contribution,
) {
    if is_flex {
        let filter = |t: &Track| t.is_flex() && affected(t);
        let sum: f32 = tracks.iter().filter(|t| filter(t)).map(Track::flex).sum();
        if sum > 0.0 {
            distribute_base_inner(space, tracks, filter, Track::flex, limit, kind);
        } else {
            distribute_base_inner(space, tracks, filter, |_| 1.0, limit, kind);
        }
    } else {
        distribute_base_inner(space, tracks, affected, |_| 1.0, limit, kind);
    }
}

fn distribute_base_inner(
    space: f32,
    tracks: &mut [Track],
    affected: impl Fn(&Track) -> bool,
    proportion: impl Fn(&Track) -> f32,
    limit: impl Fn(&Track) -> f32,
    kind: Contribution,
) {
    if space == 0.0 || !tracks.iter().any(&affected) {
        return;
    }
    let sizes: f32 = tracks.iter().map(|t| t.base).sum();
    let extra = (space - sizes).max(0.0);
    let base = |t: &Track| t.base;
    let extra = distribute_up_to_limits(extra, tracks, &affected, &proportion, base, &limit);
    if extra > THRESHOLD {
        let beyond: fn(&Track) -> bool = match kind {
            Contribution::Minimum => |t| t.max.is_intrinsic(),
            Contribution::Maximum => |t| t.max.is_max_or_fit_content(),
        };
        let any = tracks.iter().any(|t| affected(t) && beyond(t));
        distribute_up_to_limits(
            extra,
            tracks,
            |t| affected(t) && (!any || beyond(t)),
            &proportion,
            base,
            |t| t.fit_limit,
        );
    }
    for track in tracks.iter_mut() {
        if track.incurred > track.planned_base {
            track.planned_base = track.incurred;
        }
        track.incurred = 0.0;
    }
}

/// §12.5.1 distributing extra space to growth limits.
fn distribute_limit(space: f32, tracks: &mut [Track], affected: impl Fn(&Track) -> bool) {
    if space == 0.0 || !tracks.iter().any(&affected) {
        return;
    }
    let value = |t: &Track| {
        if t.limit.is_infinite() {
            t.base
        } else {
            t.limit
        }
    };
    let sizes: f32 = tracks.iter().map(value).sum();
    let extra = (space - sizes).max(0.0);
    let extra = distribute_up_to_limits(
        extra,
        tracks,
        |t| affected(t) && (t.infinitely_growable || t.limit.is_infinite()),
        |_| 1.0,
        value,
        |t| t.fit_limit,
    );
    if extra > 0.0 {
        distribute_up_to_limits(extra, tracks, &affected, |_| 1.0, value, |t| t.fit_limit);
    }
    for track in tracks.iter_mut() {
        if track.incurred > track.planned_limit {
            track.planned_limit = track.incurred;
        }
        track.incurred = 0.0;
    }
}

fn distribute_up_to_limits(
    space: f32,
    tracks: &mut [Track],
    affected: impl Fn(&Track) -> bool,
    proportion: impl Fn(&Track) -> f32,
    value: impl Fn(&Track) -> f32,
    limit: impl Fn(&Track) -> f32,
) -> f32 {
    const STOP: f32 = 0.01;
    let mut space = space;
    for _ in 0..=tracks.len() {
        if space <= STOP {
            break;
        }
        let open = |t: &Track| value(t) + t.incurred < limit(t) && affected(t);
        let sum: f32 = tracks.iter().filter(|t| open(t)).map(&proportion).sum();
        if sum == 0.0 {
            break;
        }
        let min_increase = tracks
            .iter()
            .filter(|t| open(t))
            .map(|t| (limit(t) - value(t) - t.incurred) / proportion(t))
            .fold(f32::INFINITY, f32::min);
        let step = min_increase.min(space / sum);
        for track in tracks.iter_mut().filter(|t| affected(t)) {
            let increase = step * proportion(track);
            if increase > 0.0 && value(track) + track.incurred + increase <= limit(track) + STOP {
                track.incurred += increase;
                space -= increase;
            }
        }
    }
    space
}

/// §12.6 maximize tracks.
fn maximize(tracks: &mut [Track], available: AvailableSpace) {
    let used: f32 = tracks.iter().map(|t| t.base).sum();
    match available {
        AvailableSpace::MaxContent => {
            for track in tracks.iter_mut() {
                track.base = track.limit;
            }
        }
        AvailableSpace::Definite(space) if space - used > 0.0 => {
            distribute_up_to_limits(
                space - used,
                tracks,
                |_| true,
                |_| 1.0,
                |t| t.base,
                Track::fit_limited_growth_limit,
            );
            for track in tracks.iter_mut() {
                track.base += track.incurred;
                track.incurred = 0.0;
            }
        }
        _ => {}
    }
}

/// §12.7 expand flexible tracks.
fn expand_flexible(
    e: &mut Engine<'_>,
    p: &AxisParams,
    tracks: &mut [Track],
    other: &[Track],
    items: &mut [Item],
    expansion: AvailableSpace,
) {
    let axis = p.axis;
    let fraction = match expansion {
        AvailableSpace::Definite(space) => {
            let used: f32 = tracks.iter().map(|t| t.base).sum();
            if space - used <= 0.0 {
                0.0
            } else {
                find_fr_size(tracks, space)
            }
        }
        AvailableSpace::MinContent => 0.0,
        AvailableSpace::MaxContent => {
            let sizer = Sizer {
                axis,
                inner: p.inner,
                estimate: p.estimate,
                other,
            };
            let mut fraction = tracks
                .iter()
                .filter(|t| t.is_flex())
                .map(|t| {
                    if t.flex() > 1.0 {
                        t.base / t.flex()
                    } else {
                        t.base
                    }
                })
                .fold(0.0, f32::max);
            for item in items
                .iter_mut()
                .filter(|i| i.contributes.get(axis) && i.crosses_flex.get(axis))
            {
                let max_content = sizer.max_content(e, item, tracks);
                fraction = fraction.max(find_fr_size(&tracks[item.range(axis)], max_content));
            }
            let hypothetical: f32 = tracks
                .iter()
                .map(|t| {
                    if t.is_flex() {
                        t.base.max(t.flex() * fraction)
                    } else {
                        t.base
                    }
                })
                .sum();
            let min = p.min_size.unwrap_or(0.0);
            let max = p.max_size.unwrap_or(f32::INFINITY);
            if hypothetical < min {
                find_fr_size(tracks, min)
            } else if hypothetical > max {
                find_fr_size(tracks, max)
            } else {
                fraction
            }
        }
    };
    for track in tracks.iter_mut().filter(|t| t.is_flex()) {
        track.base = track.base.max(track.flex() * fraction);
    }
}

/// §12.7.1 find the size of an fr.
fn find_fr_size(tracks: &[Track], space: f32) -> f32 {
    if space == 0.0 {
        return 0.0;
    }
    let mut fr = f32::INFINITY;
    for _ in 0..=tracks.len() {
        let mut used = 0.0;
        let mut flex_sum = 0.0;
        for t in tracks {
            if t.is_flex() && t.flex() * fr >= t.base {
                flex_sum += t.flex();
            } else {
                used += t.base;
            }
        }
        let previous = fr;
        fr = (space - used) / f32::max(flex_sum, 1.0);
        let valid = tracks
            .iter()
            .all(|t| !t.is_flex() || t.flex() * fr >= t.base || t.flex() * previous < t.base);
        if valid {
            break;
        }
    }
    fr
}

/// §12.8 stretch auto tracks.
fn stretch_auto(tracks: &mut [Track], min_size: Option<f32>, expansion: AvailableSpace) {
    let count = tracks
        .iter()
        .filter(|t| matches!(t.max, Func::Auto))
        .count();
    if count == 0 {
        return;
    }
    let used: f32 = tracks.iter().map(|t| t.base).sum();
    let free = match expansion {
        AvailableSpace::Definite(space) => space - used,
        _ => min_size.map_or(0.0, |m| m - used),
    };
    if free > 0.0 {
        #[allow(clippy::cast_precision_loss)]
        // Track counts are small.
        let share = free / count as f32;
        for track in tracks.iter_mut().filter(|t| matches!(t.max, Func::Auto)) {
            track.base += share;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixed(v: f32) -> Track {
        Track::new(Func::Length(Lp::Length(v)), Func::Length(Lp::Length(v)))
    }

    #[test]
    fn fr_size_shares_leftover_space() {
        let mut tracks = vec![
            fixed(50.0),
            Track::new(Func::Auto, Func::Flex(1.0)),
            Track::new(Func::Auto, Func::Flex(2.0)),
        ];
        tracks[0].base = 50.0;
        assert!((find_fr_size(&tracks, 350.0) - 100.0).abs() < 0.01);
    }

    #[test]
    fn maximize_grows_to_limits() {
        let mut tracks = vec![fixed(10.0), Track::new(Func::Auto, Func::Auto)];
        tracks[1].limit = 40.0;
        tracks[0].limit = 10.0;
        tracks[0].base = 10.0;
        maximize(&mut tracks, AvailableSpace::Definite(100.0));
        assert!((tracks[1].base - 40.0).abs() < 0.01);
        stretch_auto(&mut tracks, None, AvailableSpace::Definite(100.0));
        assert!((tracks[1].base - 90.0).abs() < 0.01);
    }
}
