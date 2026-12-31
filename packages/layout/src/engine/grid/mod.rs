//! Grid layout (CSS Grid Layout Module Level 1): explicit and implicit grids, line names and
//! areas, `repeat()` with `auto-fill` / `auto-fit`, auto-placement (sparse and dense), the
//! track sizing algorithm (§12, in [`sizing`]), alignment and gaps, and
//! subgrids (CSS Grid 2 §9): a subgrid adopts its parent's tracks and its items take part in
//! the parent's track sizing.

mod sizing;

use std::sync::Arc;

use bmux_css::properties::ComputedValues;
use bmux_css::properties::values::{
    AlignKeyword, Gap, GridLine, GridTemplate, GridTemplateAreas, RepeatCount, Size as CssSize,
    TrackBreadth, TrackListItem, TrackSize,
};

use super::{
    Engine, Hoisted, Input, Mode, Needs, Output, Sizing, StaticAlign, apply_ratio,
    child_first_baseline, positioned,
};
use crate::boxtree::{BoxId, BoxKind, BoxTree};
use crate::fragment::{Child, Fragment, FragmentKind};
use crate::geom::{AvailableSpace, Axis, Point, Rect, Sides, Size, clamp_opt};
use crate::style::{StyleExt, resolve_lp};
use sizing::{
    AxisParams, Estimate, Func, Item, Lp, SelfAlign, Track, grid_area_size, size_tracks,
    track_funcs,
};

/// The largest number of tracks in one axis of the explicit grid.
const MAX_GRID_TRACKS: usize = 10_000;

/// Line names of one axis of the explicit grid.
#[derive(Debug, Clone, Default)]
struct AxisTemplate {
    tracks: Vec<TrackSize<Lp>>,
    /// Names per line (`tracks.len() + 1` entries).
    names: Vec<Vec<Arc<str>>>,
    /// Range of auto-fit repetition tracks.
    auto_fit: Option<std::ops::Range<usize>>,
    /// Area boundaries: (name, start line, end line), 1-based.
    areas: Vec<(Arc<str>, i32, i32)>,
}

impl AxisTemplate {
    const fn explicit_count(&self) -> usize {
        self.tracks.len()
    }

    /// 1-based explicit line numbers carrying `name`, ascending.
    fn lines_named(&self, name: &str) -> Vec<i32> {
        let mut lines: Vec<i32> = Vec::new();
        for (index, names) in self.names.iter().enumerate() {
            if names.iter().any(|n| &**n == name) {
                lines.push(index_to_line(index));
            }
        }
        for (area, start, end) in &self.areas {
            if let Some(base) = name.strip_suffix("-start")
                && &**area == base
            {
                lines.push(*start);
            }
            if let Some(base) = name.strip_suffix("-end")
                && &**area == base
            {
                lines.push(*end);
            }
        }
        lines.sort_unstable();
        lines.dedup();
        lines
    }
}

#[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
// Track counts are small.
const fn index_to_line(index: usize) -> i32 {
    index as i32 + 1
}

/// Expands a template track list, resolving `repeat()` (auto repetitions against
/// `available`, the container's inner size or its max / min size).
fn expand_template(
    template: &GridTemplate<Lp>,
    available: Option<f32>,
    gap: &Gap<Lp>,
    max_strategy: bool,
) -> AxisTemplate {
    let GridTemplate::Tracks { items, names } = template else {
        return AxisTemplate {
            names: vec![Vec::new()],
            ..AxisTemplate::default()
        };
    };
    let mut out = AxisTemplate {
        names: vec![names.first().cloned().unwrap_or_default()],
        ..AxisTemplate::default()
    };
    for (index, item) in items.iter().enumerate() {
        let after = names.get(index + 1).cloned().unwrap_or_default();
        match item {
            TrackListItem::Track(size) => {
                out.tracks.push(size.clone());
                out.names.push(after);
            }
            TrackListItem::Repeat {
                count,
                tracks,
                names: repeat_names,
            } => {
                let repetitions = match count {
                    RepeatCount::Count(n) => *n as usize,
                    RepeatCount::AutoFill | RepeatCount::AutoFit => {
                        auto_repetitions(items, tracks, available, gap, max_strategy)
                    }
                };
                let start = out.tracks.len();
                for _ in 0..repetitions {
                    // Names before the first repeated track merge with the preceding line.
                    if let Some(last) = out.names.last_mut() {
                        last.extend(repeat_names.first().cloned().unwrap_or_default());
                    }
                    for (t, track) in tracks.iter().enumerate() {
                        out.tracks.push(track.clone());
                        out.names
                            .push(repeat_names.get(t + 1).cloned().unwrap_or_default());
                    }
                }
                if *count == RepeatCount::AutoFit {
                    out.auto_fit = Some(start..out.tracks.len());
                }
                if let Some(last) = out.names.last_mut() {
                    last.extend(after);
                }
            }
        }
    }
    out
}

/// The number of `auto-fill` / `auto-fit` repetitions (§7.2.3.2).
/// The number of `auto-fill` / `auto-fit` repetitions (§7.2.3.2): the largest count that
/// does not overflow `available` (a definite or maximum size), or the smallest that fills it
/// (a minimum size only).
fn auto_repetitions(
    items: &[TrackListItem<Lp>],
    repeated: &[TrackSize<Lp>],
    available: Option<f32>,
    gap: &Gap<Lp>,
    max_strategy: bool,
) -> usize {
    let Some(available) = available else {
        return 1;
    };
    let basis = Some(available);
    // Every track needs a fixed component for auto repetitions to be valid.
    let fixed = |size: &TrackSize<Lp>| -> Option<f32> {
        let (min, max) = track_funcs(size);
        let min = min.definite(basis);
        max.definite(basis)
            .map(|m| min.map_or(m, |n| m.max(n)))
            .or(min)
    };
    let mut other = 0.0;
    let mut other_count = 0usize;
    for item in items {
        match item {
            TrackListItem::Track(size) => {
                other += fixed(size).unwrap_or(0.0);
                other_count += 1;
            }
            TrackListItem::Repeat {
                count: RepeatCount::Count(n),
                tracks,
                ..
            } => {
                let sum: f32 = tracks.iter().map(|t| fixed(t).unwrap_or(0.0)).sum();
                #[allow(clippy::cast_precision_loss)]
                // Repeat counts are small.
                let n_f = *n as f32;
                other = sum.mul_add(n_f, other);
                other_count += *n as usize * tracks.len();
            }
            TrackListItem::Repeat { .. } => {}
        }
    }
    if repeated.is_empty() {
        return 0;
    }
    let gap = match gap {
        Gap::Normal => 0.0,
        Gap::LengthPercentage(lp) => resolve_lp(lp, basis).unwrap_or(0.0),
    };
    let per_track: f32 = repeated.iter().map(|t| fixed(t).unwrap_or(0.0)).sum();
    #[allow(clippy::cast_precision_loss)]
    // Track counts are small.
    let first = gap.mul_add(
        (other_count + repeated.len()).saturating_sub(1) as f32,
        other + per_track,
    );
    let count = if first > available {
        1
    } else {
        #[allow(clippy::cast_precision_loss)]
        // Track counts are small.
        let per_repeat = gap.mul_add(repeated.len() as f32, per_track);
        if per_repeat <= 0.0 {
            1
        } else {
            let fit = (available - first) / per_repeat;
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            // The quotient is a small non-negative count.
            let n = if max_strategy {
                fit.floor()
            } else {
                fit.ceil()
            }
            .min(1e6) as usize;
            n + 1
        }
    };
    let max_repetitions = MAX_GRID_TRACKS
        .saturating_sub(other_count)
        .div_ceil(repeated.len())
        .max(1);
    count.clamp(1, max_repetitions)
}

fn template_areas(areas: &GridTemplateAreas, axis: Axis) -> Vec<(Arc<str>, i32, i32)> {
    #[allow(clippy::cast_possible_wrap)]
    // Area lines are small.
    areas
        .areas
        .iter()
        .map(|a| match axis {
            Axis::Horizontal => (a.name.clone(), a.column_start as i32, a.column_end as i32),
            Axis::Vertical => (a.name.clone(), a.row_start as i32, a.row_end as i32),
        })
        .collect()
}

/// A resolved line placement edge.
#[derive(Debug, Clone, PartialEq)]
enum Edge {
    Auto,
    Line(i32),
    Span(i32),
    NamedSpan(Arc<str>, i32),
}

#[allow(clippy::cast_sign_loss)]
// Named line indices are checked to be within the list before indexing.
fn resolve_edge(line: &GridLine, template: &AxisTemplate, is_start: bool) -> Edge {
    if line.auto {
        return Edge::Auto;
    }
    let explicit_end = index_to_line(template.explicit_count());
    if line.span {
        let n = line.integer.max(1);
        return line
            .name
            .as_ref()
            .map_or(Edge::Span(n), |name| Edge::NamedSpan(name.clone(), n));
    }
    match (&line.name, line.integer) {
        (None, 0) => Edge::Auto,
        (None, n) if n > 0 => Edge::Line(n),
        (None, n) => Edge::Line(explicit_end + 1 + n),
        (Some(name), 0) => {
            let suffixed = format!("{name}{}", if is_start { "-start" } else { "-end" });
            let lines = template.lines_named(&suffixed);
            if let Some(&first) = lines.first() {
                return Edge::Line(first);
            }
            let lines = template.lines_named(name);
            if let Some(&first) = lines.first() {
                return Edge::Line(first);
            }
            // All implicit lines are assumed to carry the name.
            Edge::Line(explicit_end + 1)
        }
        (Some(name), n) => {
            let lines = template.lines_named(name);
            #[allow(
                clippy::cast_possible_wrap,
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss
            )]
            // Line counts are small and the indices below are checked to be in range.
            let count = lines.len() as i32;
            if n > 0 {
                if n <= count {
                    Edge::Line(lines[(n - 1) as usize])
                } else {
                    Edge::Line(explicit_end + (n - count))
                }
            } else {
                let m = -n;
                if m <= count {
                    Edge::Line(lines[(count - m) as usize])
                } else {
                    Edge::Line(1 - (m - count))
                }
            }
        }
    }
}

/// A placement along one axis: `(start line, span)` with `None` start for auto.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Placement {
    start: Option<i32>,
    span: i32,
}

fn resolve_placement(start: &GridLine, end: &GridLine, template: &AxisTemplate) -> Placement {
    clamp_placement(resolve_placement_unclamped(start, end, template))
}

/// Clamps a placement into the limited grid (§7.4 overlarge grids), keeping a span of one.
fn clamp_placement(p: Placement) -> Placement {
    #[allow(clippy::cast_possible_wrap, clippy::cast_possible_truncation)]
    // The track limit fits in an i32.
    let limit = MAX_GRID_TRACKS as i32;
    p.start.map_or(p, |s| {
        let start = s.clamp(1 - limit, limit);
        let end = (s + p.span).clamp(start + 1, limit + 1);
        Placement {
            start: Some(start),
            span: end - start,
        }
    })
}

fn resolve_placement_unclamped(
    start: &GridLine,
    end: &GridLine,
    template: &AxisTemplate,
) -> Placement {
    let s = resolve_edge(start, template, true);
    let e = resolve_edge(end, template, false);
    let named_span = |name: &str, n: i32, from: i32, forward: bool| -> i32 {
        let lines = template.lines_named(name);
        let mut found = 0;
        if forward {
            for &line in &lines {
                if line > from {
                    found += 1;
                    if found == n {
                        return line - from;
                    }
                }
            }
            let explicit_end = index_to_line(template.explicit_count());
            from.max(explicit_end) + (n - found) - from
        } else {
            for &line in lines.iter().rev() {
                if line < from {
                    found += 1;
                    if found == n {
                        return from - line;
                    }
                }
            }
            from - (from.min(1) - (n - found))
        }
    };
    match (s, e) {
        (Edge::Line(a), Edge::Line(b)) => {
            let (a, b) = match a.cmp(&b) {
                std::cmp::Ordering::Equal => (a, a + 1),
                std::cmp::Ordering::Greater => (b, a),
                std::cmp::Ordering::Less => (a, b),
            };
            Placement {
                start: Some(a),
                span: b - a,
            }
        }
        (Edge::Line(a), Edge::Auto) => Placement {
            start: Some(a),
            span: 1,
        },
        (Edge::Auto, Edge::Line(b)) => Placement {
            start: Some(b - 1),
            span: 1,
        },
        (Edge::Line(a), Edge::Span(n)) => Placement {
            start: Some(a),
            span: n,
        },
        (Edge::Span(n), Edge::Line(b)) => Placement {
            start: Some(b - n),
            span: n,
        },
        (Edge::Line(a), Edge::NamedSpan(name, n)) => Placement {
            start: Some(a),
            span: named_span(&name, n, a, true),
        },
        (Edge::NamedSpan(name, n), Edge::Line(b)) => {
            let span = named_span(&name, n, b, false);
            Placement {
                start: Some(b - span),
                span,
            }
        }
        (Edge::Span(n), _) | (Edge::Auto | Edge::NamedSpan(..), Edge::Span(n)) => Placement {
            start: None,
            span: n,
        },
        _ => Placement {
            start: None,
            span: 1,
        },
    }
}

/// Occupancy of grid cells during auto-placement.
struct Occupancy {
    /// Rows of the major axis, each a list of occupied minor indices.
    cells: Vec<Vec<bool>>,
    minor_count: usize,
}

impl Occupancy {
    const fn new(minor_count: usize) -> Self {
        Self {
            cells: Vec::new(),
            minor_count,
        }
    }

    fn ensure(&mut self, major: usize, minor: usize) {
        if minor > self.minor_count {
            self.minor_count = minor;
            for row in &mut self.cells {
                row.resize(minor, false);
            }
        }
        while self.cells.len() < major {
            self.cells.push(vec![false; self.minor_count]);
        }
    }

    fn free(&self, major: (usize, usize), minor: (usize, usize)) -> bool {
        for m in major.0..major.1 {
            let Some(row) = self.cells.get(m) else {
                continue;
            };
            for n in minor.0..minor.1 {
                if row.get(n).copied().unwrap_or(false) {
                    return false;
                }
            }
        }
        true
    }

    fn mark(&mut self, major: (usize, usize), minor: (usize, usize)) {
        self.ensure(major.1, minor.1);
        for row in self.cells.iter_mut().take(major.1).skip(major.0) {
            for cell in row.iter_mut().take(minor.1).skip(minor.0) {
                *cell = true;
            }
        }
    }
}

/// A grid area: `(columns, rows)` as half-open track index ranges.
type Area = ((usize, usize), (usize, usize));

/// Auto-placement (§8.5). Placements are in 0-based track indices including implicit tracks
/// before the explicit grid. Returns `(columns, rows)` per item, the track counts and the
/// implicit track offsets.
#[allow(clippy::too_many_lines)]
// The placement steps share the occupancy state.
fn place_items(
    placements: &[(Placement, Placement)],
    explicit: Size<usize>,
    column_flow: bool,
    dense: bool,
) -> (Vec<Area>, Size<usize>, Size<usize>) {
    // Offsets for implicit tracks before line 1.
    let mut min_col = 1;
    let mut min_row = 1;
    for (col, row) in placements {
        if let Some(s) = col.start {
            min_col = min_col.min(s);
        }
        if let Some(s) = row.start {
            min_row = min_row.min(s);
        }
    }
    #[allow(clippy::cast_sign_loss)]
    // Offsets are non-negative by construction.
    let offset = Size::new((1 - min_col) as usize, (1 - min_row) as usize);
    #[allow(clippy::cast_sign_loss)]
    // Lines are offset to be >= 1.
    #[allow(clippy::cast_possible_wrap, clippy::cast_possible_truncation)]
    let to_index = |line: i32, off: usize| (line - 1 + off as i32).max(0) as usize;
    // Work in major / minor terms: rows are major for row flow.
    let (major_off, minor_off) = if column_flow {
        (offset.width, offset.height)
    } else {
        (offset.height, offset.width)
    };
    let explicit_minor = if column_flow {
        explicit.height
    } else {
        explicit.width
    };
    let explicit_major = if column_flow {
        explicit.width
    } else {
        explicit.height
    };
    let mut minor_count = explicit_minor + minor_off;
    #[allow(clippy::cast_sign_loss)]
    // Spans are positive.
    let span_of = |p: Placement| p.span.max(1) as usize;
    let split = |p: &(Placement, Placement)| -> (Placement, Placement) {
        if column_flow { (p.0, p.1) } else { (p.1, p.0) }
    };
    for p in placements {
        let (_, minor) = split(p);
        let end = minor.start.map_or(0, |s| to_index(s, minor_off)) + span_of(minor);
        minor_count = minor_count.max(end);
    }
    let mut occupancy = Occupancy::new(minor_count);
    occupancy.ensure(explicit_major + major_off, minor_count);
    let mut result: Vec<Option<Area>> = vec![None; placements.len()];
    // 1. Fully definite items.
    for (i, p) in placements.iter().enumerate() {
        let (major, minor) = split(p);
        if let (Some(ms), Some(ns)) = (major.start, minor.start) {
            let mj = (
                to_index(ms, major_off),
                to_index(ms, major_off) + span_of(major),
            );
            let mn = (
                to_index(ns, minor_off),
                to_index(ns, minor_off) + span_of(minor),
            );
            occupancy.mark(mj, mn);
            result[i] = Some((mj, mn));
        }
    }
    // 2. Items locked to a major track.
    let mut row_cursors: Vec<usize> = Vec::new();
    for (i, p) in placements.iter().enumerate() {
        let (major, minor) = split(p);
        if let (Some(ms), None) = (major.start, minor.start) {
            let mj = (
                to_index(ms, major_off),
                to_index(ms, major_off) + span_of(major),
            );
            let span = span_of(minor);
            if row_cursors.len() < mj.1 {
                row_cursors.resize(mj.1, 0);
            }
            let mut n = if dense { 0 } else { row_cursors[mj.0] };
            while !occupancy.free(mj, (n, n + span)) {
                n += 1;
            }
            occupancy.mark(mj, (n, n + span));
            row_cursors[mj.0] = row_cursors[mj.0].max(n + span);
            result[i] = Some((mj, (n, n + span)));
        }
    }
    // 3./4. Remaining items with the auto-placement cursor.
    let mut cursor = (0usize, 0usize);
    for (i, p) in placements.iter().enumerate() {
        if result[i].is_some() {
            continue;
        }
        let (major, minor) = split(p);
        let major_span = span_of(major);
        let minor_span = span_of(minor);
        if let Some(ns) = minor.start {
            let mn = (
                to_index(ns, minor_off),
                to_index(ns, minor_off) + minor_span,
            );
            let mut m = if dense {
                0
            } else {
                if mn.0 < cursor.1 {
                    cursor.0 += 1;
                }
                cursor.0
            };
            while !occupancy.free((m, m + major_span), mn) {
                m += 1;
            }
            occupancy.mark((m, m + major_span), mn);
            cursor = (m, mn.0);
            result[i] = Some(((m, m + major_span), mn));
        } else {
            let minor_limit = occupancy.minor_count.max(minor_span);
            let (mut m, mut n) = if dense { (0, 0) } else { cursor };
            loop {
                if n + minor_span > minor_limit {
                    m += 1;
                    n = 0;
                    continue;
                }
                if occupancy.free((m, m + major_span), (n, n + minor_span)) {
                    break;
                }
                n += 1;
            }
            occupancy.mark((m, m + major_span), (n, n + minor_span));
            cursor = (m, n + minor_span);
            result[i] = Some(((m, m + major_span), (n, n + minor_span)));
        }
    }
    let major_count = occupancy.cells.len().max(explicit_major + major_off);
    let minor_count = occupancy.minor_count;
    let placed: Vec<Area> = result
        .into_iter()
        .map(|r| {
            let (mj, mn) = r.unwrap_or(((0, 1), (0, 1)));
            if column_flow { (mj, mn) } else { (mn, mj) }
        })
        .collect();
    let counts = if column_flow {
        Size::new(major_count, minor_count)
    } else {
        Size::new(minor_count, major_count)
    };
    (placed, counts, offset)
}

/// Builds one axis' track vector with gutters: implicit tracks before the explicit grid,
/// explicit tracks, implicit tracks after; empty `auto-fit` tracks collapse with their
/// following gutter.
fn build_axis(
    template: &AxisTemplate,
    auto_tracks: &[TrackSize<Lp>],
    before: usize,
    total: usize,
    gap: &Func,
    occupied: impl Fn(usize) -> bool,
) -> Vec<Track> {
    let mut tracks = Vec::with_capacity(total * 2 + 1);
    tracks.push(Track::gutter(gap.clone()));
    let auto = |i: isize| -> (Func, Func) {
        if auto_tracks.is_empty() {
            return (Func::Auto, Func::Auto);
        }
        #[allow(clippy::cast_possible_wrap, clippy::cast_sign_loss)]
        // Track counts are small; rem_euclid is non-negative.
        let index = i.rem_euclid(auto_tracks.len() as isize) as usize;
        track_funcs(&auto_tracks[index])
    };
    let explicit_end = before + template.tracks.len();
    let total = total.max(explicit_end);
    for i in 0..total {
        #[allow(clippy::cast_possible_wrap)]
        // Track counts are small.
        let (min, max) = if i < before {
            auto(i as isize - before as isize)
        } else if i < explicit_end {
            track_funcs(&template.tracks[i - before])
        } else {
            auto((i - explicit_end) as isize)
        };
        let mut track = Track::new(min, max);
        let mut gutter = Track::gutter(gap.clone());
        let auto_fit = i >= before
            && template
                .auto_fit
                .as_ref()
                .is_some_and(|r| r.contains(&(i - before)));
        if auto_fit && !occupied(i) {
            track.collapse();
            gutter.collapse();
        }
        tracks.push(track);
        tracks.push(gutter);
        let last_auto_fit = template
            .auto_fit
            .as_ref()
            .is_some_and(|r| r.end + before == i + 1 && !r.is_empty());
        if last_auto_fit && i + 1 == total {
            for t in tracks.iter_mut().rev() {
                if !t.gutter && !t.collapsed {
                    break;
                }
                t.collapse();
            }
        }
    }
    if let Some(first) = tracks.first_mut() {
        first.collapse();
    }
    if let Some(last) = tracks.last_mut() {
        last.collapse();
    }
    tracks
}

fn gap_func(gap: &Gap<Lp>) -> Func {
    match gap {
        Gap::Normal => Func::ZERO,
        Gap::LengthPercentage(lp) => Func::Length(lp.clone()),
    }
}

/// Resolves `justify-self` / `align-self` against the container defaults, `self-*` against
/// the item's direction and `left` / `right` against the container's.
fn self_alignment(container: &ComputedValues, item: &ComputedValues, axis: Axis) -> SelfAlign {
    let (own, default) = match axis {
        Axis::Horizontal => (item.reset.justify_self, container.reset.justify_items),
        Axis::Vertical => (item.reset.align_self, container.reset.align_items),
    };
    let chosen = if own.keyword == AlignKeyword::Auto {
        default
    } else {
        own
    };
    let rtl = container.is_rtl();
    let flip = axis == Axis::Horizontal && item.is_rtl() != rtl;
    let keyword = match chosen.keyword {
        AlignKeyword::Legacy | AlignKeyword::Auto => AlignKeyword::Normal,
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
        AlignKeyword::Left if axis == Axis::Horizontal => {
            if rtl {
                AlignKeyword::End
            } else {
                AlignKeyword::Start
            }
        }
        AlignKeyword::Right if axis == Axis::Horizontal => {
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
            AlignKeyword::Start
        }
        other => other,
    };
    SelfAlign {
        keyword,
        safe: chosen.safe,
    }
}

/// Content distribution keywords after the fallback for too little space or too few
/// tracks (CSS Align 3 §5.3), in logical (start-relative) terms.
fn content_fallback(
    keyword: AlignKeyword,
    safe: bool,
    free: f32,
    count: usize,
    rtl: bool,
) -> AlignKeyword {
    let mut keyword = match keyword {
        AlignKeyword::Normal => AlignKeyword::Stretch,
        AlignKeyword::Left => {
            if rtl {
                AlignKeyword::End
            } else {
                AlignKeyword::Start
            }
        }
        AlignKeyword::Right => {
            if rtl {
                AlignKeyword::Start
            } else {
                AlignKeyword::End
            }
        }
        AlignKeyword::FlexStart | AlignKeyword::SelfStart => AlignKeyword::Start,
        AlignKeyword::FlexEnd | AlignKeyword::SelfEnd => AlignKeyword::End,
        other => other,
    };
    let mut safe = safe;
    if count <= 1 || free <= 0.0 {
        (keyword, safe) = match keyword {
            AlignKeyword::Stretch => (AlignKeyword::Start, safe),
            AlignKeyword::SpaceBetween => (AlignKeyword::Start, true),
            AlignKeyword::SpaceAround | AlignKeyword::SpaceEvenly => (AlignKeyword::Center, true),
            other => (other, safe),
        };
    }
    if free <= 0.0 && safe {
        keyword = AlignKeyword::Start;
    }
    keyword
}

/// The alignment offset before a track (CSS Align 3 content distribution).
fn content_offset(free: f32, count: usize, keyword: AlignKeyword, first: bool) -> f32 {
    #[allow(clippy::cast_precision_loss)]
    // Track counts are small.
    let n = count as f32;
    if first {
        match keyword {
            AlignKeyword::End => free,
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
        match keyword {
            AlignKeyword::SpaceBetween => free / (n - 1.0),
            AlignKeyword::SpaceAround => free / n,
            AlignKeyword::SpaceEvenly => free / (n + 1.0),
            _ => 0.0,
        }
    }
}

/// Sets each track's logical offset from the content box start (§11.8 / CSS Align).
fn align_tracks(tracks: &mut [Track], content: f32, keyword: AlignKeyword, safe: bool, rtl: bool) {
    let used: f32 = tracks.iter().map(|t| t.base).sum();
    let free = content - used;
    let count = tracks
        .iter()
        .skip(1)
        .step_by(2)
        .filter(|t| !t.collapsed)
        .count();
    let keyword = content_fallback(keyword, safe, free, count, rtl);
    let mut total = if count == 0 {
        content_offset(free, count, keyword, true)
    } else {
        0.0
    };
    let mut seen = false;
    for (i, track) in tracks.iter_mut().enumerate() {
        let real = i % 2 == 1 && !track.collapsed;
        let offset = if real {
            content_offset(free, count, keyword, !seen)
        } else {
            0.0
        };
        track.offset = total + offset;
        total += offset + track.base;
        if real {
            seen = true;
        }
    }
}

/// Track sizes of one subgridded axis handed down by the parent grid.
#[derive(Debug, Clone, PartialEq)]
pub struct AxisTracks {
    /// The parent's spanned track sizes.
    pub sizes: Vec<f32>,
    /// The parent's gap in this axis.
    pub gap: f32,
}

/// The parent tracks a subgrid adopts (CSS Grid 2 §9).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SubgridTracks {
    pub columns: Option<AxisTracks>,
    pub rows: Option<AxisTracks>,
}

/// The `subgrid` line names of a grid container in `axis`, if that axis is subgridded.
fn subgrid_names(tree: &BoxTree, id: BoxId, axis: Axis) -> Option<&[Vec<Arc<str>>]> {
    let b = tree.get(id);
    if !matches!(b.kind, BoxKind::Grid) {
        return None;
    }
    let template = match axis {
        Axis::Horizontal => &b.style.reset.grid_template_columns,
        Axis::Vertical => &b.style.reset.grid_template_rows,
    };
    match template {
        GridTemplate::Subgrid(names) => Some(names),
        _ => None,
    }
}

/// The template of a subgridded axis: one fixed track per spanned parent track.
fn subgrid_template(names: &[Vec<Arc<str>>], sizes: &[f32]) -> AxisTemplate {
    AxisTemplate {
        tracks: sizes
            .iter()
            .map(|&s| TrackSize::Breadth(TrackBreadth::Length(Lp::Length(s.max(0.0)))))
            .collect(),
        names: (0..=sizes.len())
            .map(|i| names.get(i).cloned().unwrap_or_default())
            .collect(),
        auto_fit: None,
        areas: Vec::new(),
    }
}

/// The in-flow children of a grid container placed on its grid.
/// A grid's explicit grid and its items' placement ([`layout_grid`]).
#[derive(Debug)]
pub struct GridPrep {
    columns: AxisTemplate,
    rows: AxisTemplate,
    placed: PlacedChildren,
    /// The tracks a subgrid adopts from its parent, with the parent's gap, per axis.
    sub_columns: Option<(AxisTemplate, f32)>,
    sub_rows: Option<(AxisTemplate, f32)>,
}

/// Whether a track list repeats to fill the space (`auto-fill` / `auto-fit`).
fn auto_repeats(template: &GridTemplate<Lp>) -> bool {
    matches!(template, GridTemplate::Tracks { items, .. } if items.iter().any(|item| matches!(
        item,
        TrackListItem::Repeat {
            count: RepeatCount::AutoFill | RepeatCount::AutoFit,
            ..
        }
    )))
}

#[derive(Debug)]
struct PlacedChildren {
    children: Vec<BoxId>,
    absolutes: Vec<BoxId>,
    areas: Vec<Area>,
    counts: Size<usize>,
    offset: Size<usize>,
}

/// Places a grid container's children (§8.5).
fn place_children(
    tree: &BoxTree,
    container: BoxId,
    columns_template: &AxisTemplate,
    rows_template: &AxisTemplate,
) -> PlacedChildren {
    let style = &tree.get(container).style;
    let mut children: Vec<(i32, usize, BoxId)> = Vec::new();
    let mut absolutes: Vec<BoxId> = Vec::new();
    for (index, &child) in tree.get(container).children.iter().enumerate() {
        let c = tree.get(child);
        if c.style.is_absolutely_positioned() {
            absolutes.push(child);
        } else {
            children.push((c.style.reset.order, index, child));
        }
    }
    children.sort_by_key(|&(order, index, _)| (order, index));
    let placements: Vec<(Placement, Placement)> = children
        .iter()
        .map(|&(_, _, child)| {
            let r = &tree.get(child).style.reset;
            (
                resolve_placement(&r.grid_column_start, &r.grid_column_end, columns_template),
                resolve_placement(&r.grid_row_start, &r.grid_row_end, rows_template),
            )
        })
        .collect();
    let flow = style.reset.grid_auto_flow;
    let explicit = Size::new(
        columns_template.explicit_count(),
        rows_template.explicit_count(),
    );
    let (areas, counts, offset) = place_items(&placements, explicit, flow.column, flow.dense);
    PlacedChildren {
        children: children.into_iter().map(|(_, _, c)| c).collect(),
        absolutes,
        areas,
        counts,
        offset,
    }
}

/// The items of a subgrid flattened into its parent's sizing (CSS Grid 2 §9.2): each one
/// spans the parent tracks under its subgrid area in the subgridded axes, with the
/// subgrid's margin, border and padding added at the subgrid's edges.
fn subgrid_virtual_items(
    tree: &BoxTree,
    subgrid: &Item,
    sub_axes: Size<bool>,
    parent_width: Option<f32>,
) -> Vec<Item> {
    let id = subgrid.id;
    let style = &tree.get(id).style;
    let span = Size::new(
        subgrid.column.1 - subgrid.column.0,
        subgrid.row.1 - subgrid.row.0,
    );
    let template = |axis: Axis| -> AxisTemplate {
        subgrid_names(tree, id, axis).map_or_else(
            || {
                let (t, gap) = match axis {
                    Axis::Horizontal => {
                        (&style.reset.grid_template_columns, &style.reset.column_gap)
                    }
                    Axis::Vertical => (&style.reset.grid_template_rows, &style.reset.row_gap),
                };
                let mut out = expand_template(t, None, gap, false);
                out.areas = template_areas(&style.reset.grid_template_areas, axis);
                out
            },
            |names| subgrid_template(names, &vec![0.0; span.get(axis)]),
        )
    };
    let placed = place_children(
        tree,
        id,
        &template(Axis::Horizontal),
        &template(Axis::Vertical),
    );
    let margin = style.margin_or_zero(parent_width);
    let edges = margin + style.padding_border(parent_width);
    let local = |(s, e): (usize, usize), off: usize, n: usize| {
        let s = s.saturating_sub(off).min(n.saturating_sub(1));
        let e = e.saturating_sub(off).clamp(s + 1, n.max(s + 1));
        (s, e)
    };
    placed
        .children
        .iter()
        .zip(&placed.areas)
        .filter(|&(&gc, _)| !tree.get(gc).style.is_absolutely_positioned())
        .map(|(&gc, &(cols, rows))| {
            let lc = local(cols, placed.offset.width, span.width);
            let lr = local(rows, placed.offset.height, span.height);
            let column = if sub_axes.width {
                (subgrid.column.0 + lc.0, subgrid.column.0 + lc.1)
            } else {
                subgrid.column
            };
            let row = if sub_axes.height {
                (subgrid.row.0 + lr.0, subgrid.row.0 + lr.1)
            } else {
                subgrid.row
            };
            let gcs = &tree.get(gc).style;
            let mut item = Item::new(
                tree,
                gc,
                column,
                row,
                self_alignment(style, gcs, Axis::Horizontal),
                self_alignment(style, gcs, Axis::Vertical),
            );
            item.flattened = true;
            item.contributes = sub_axes;
            if sub_axes.width {
                if lc.0 == 0 {
                    item.edge_extra.left = edges.left;
                }
                if lc.1 >= span.width {
                    item.edge_extra.right = edges.right;
                }
            }
            if sub_axes.height {
                if lr.0 == 0 {
                    item.edge_extra.top = edges.top;
                }
                if lr.1 >= span.height {
                    item.edge_extra.bottom = edges.bottom;
                }
            }
            item
        })
        .collect()
}

/// Hands the parent's track sizes to a subgrid item; drops its cached layouts when they
/// change.
fn hand_down_tracks(
    e: &mut Engine<'_>,
    item: &Item,
    sub_axes: Size<bool>,
    columns: &[Track],
    rows: &[Track],
) {
    let axis_tracks = |tracks: &[Track], span: (usize, usize)| AxisTracks {
        sizes: (span.0..span.1).map(|i| tracks[2 * i + 1].base).collect(),
        gap: tracks.get(2).map_or(0.0, |t| t.base),
    };
    let tracks = SubgridTracks {
        columns: sub_axes.width.then(|| axis_tracks(columns, item.column)),
        rows: sub_axes.height.then(|| axis_tracks(rows, item.row)),
    };
    if e.subgrids.get(&item.id) != Some(&tracks) {
        e.cache[item.id.index()].clear();
        e.subgrids.insert(item.id, tracks);
    }
}

/// Lays out a grid container.
#[allow(clippy::too_many_lines, clippy::many_single_char_names)]
// The grid algorithm's phases share many locals.
pub fn layout_grid(e: &mut Engine<'_>, id: BoxId, input: Input) -> Output {
    let tree = e.tree;
    let container = tree.get(id);
    let style = &container.style;
    let rtl = style.is_rtl();
    let own = e.own_sizes(id, &input);
    let padding = style.padding(input.parent.width);
    let border = style.border();
    let pb = padding + border;
    let pb_sum = pb.sums();
    let gutter = style.scrollbar_gutter(e.config.scrollbar_width);
    let mut inset = pb;
    inset.bottom += gutter.height;
    if rtl {
        inset.left += gutter.width;
    } else {
        inset.right += gutter.width;
    }
    let inset_sum = inset.sums();
    let margin = style.margin_or_zero(input.parent.width);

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
    let border_size_opt = Size::new(border_width, border_height);
    let inner = Size::new(
        border_width.map(|w| (w - inset_sum.width).max(0.0)),
        border_height.map(|h| (h - inset_sum.height).max(0.0)),
    );
    let min_inner = Size::new(
        own.min.width.map(|v| (v - inset_sum.width).max(0.0)),
        own.min.height.map(|v| (v - inset_sum.height).max(0.0)),
    );
    let max_inner = Size::new(
        own.max.width.map(|v| (v - inset_sum.width).max(0.0)),
        own.max.height.map(|v| (v - inset_sum.height).max(0.0)),
    );
    let available_grid = |size: Option<f32>,
                          available: AvailableSpace,
                          margins: f32,
                          min: Option<f32>,
                          max: Option<f32>,
                          floor: f32,
                          inset: f32| {
        size.map_or_else(
            || match available {
                AvailableSpace::Definite(a) => AvailableSpace::Definite(
                    (clamp_opt(a - margins, min, max).max(floor) - inset).max(0.0),
                ),
                other => other,
            },
            |v| AvailableSpace::Definite((v - inset).max(0.0)),
        )
    };
    let available = Size::new(
        available_grid(
            border_width,
            input.available.width,
            margin.horizontal(),
            own.min.width,
            own.max.width,
            pb_sum.width,
            inset_sum.width,
        ),
        available_grid(
            border_height,
            input.available.height,
            margin.vertical(),
            own.min.height,
            own.max.height,
            pb_sum.height,
            inset_sum.height,
        ),
    );

    let auto_columns: &[TrackSize<Lp>] = &style.reset.grid_auto_columns;
    let auto_rows: &[TrackSize<Lp>] = &style.reset.grid_auto_rows;
    // The explicit grid and the items' placement depend on the styles of the grid and its
    // children alone (their width only through `repeat(auto-fill | auto-fit)`, and a
    // subgrid's on its parent's tracks): kept in the box's cache until it is invalidated.
    let explicit = || -> GridPrep {
        // Explicit grid.
        let repeat_space =
            |size: Option<f32>, min: Option<f32>, max: Option<f32>, floor: f32, inset: f32| {
                size.or(max)
                    .or(min)
                    .map(|v| (clamp_opt(v, min, max).max(floor) - inset).max(0.0))
            };
        let mut columns_template = expand_template(
            &style.reset.grid_template_columns,
            repeat_space(
                border_width,
                own.min.width,
                own.max.width,
                pb_sum.width,
                inset_sum.width,
            ),
            &style.reset.column_gap,
            border_width.or(own.max.width).is_some(),
        );
        let mut rows_template = expand_template(
            &style.reset.grid_template_rows,
            repeat_space(
                border_height,
                own.min.height,
                own.max.height,
                pb_sum.height,
                inset_sum.height,
            ),
            &style.reset.row_gap,
            border_height.or(own.max.height).is_some(),
        );
        columns_template.tracks.truncate(MAX_GRID_TRACKS);
        columns_template.names.truncate(MAX_GRID_TRACKS + 1);
        rows_template.tracks.truncate(MAX_GRID_TRACKS);
        rows_template.names.truncate(MAX_GRID_TRACKS + 1);
        let areas = &style.reset.grid_template_areas;
        columns_template.areas = template_areas(areas, Axis::Horizontal);
        rows_template.areas = template_areas(areas, Axis::Vertical);
        let area_rows = areas.strings.len();
        #[allow(clippy::cast_possible_truncation)]
        // Area grids are small.
        let area_cols = areas.columns as usize;
        while columns_template.tracks.len() < area_cols {
            columns_template.tracks.push(TrackSize::default());
            columns_template.names.push(Vec::new());
        }
        while rows_template.tracks.len() < area_rows {
            rows_template.tracks.push(TrackSize::default());
            rows_template.names.push(Vec::new());
        }

        // A subgrid adopts its parent's tracks in subgridded axes, less its own margin, border
        // and padding at the edges (CSS Grid 2 §9).
        let handed = e.subgrids.get(&id).cloned().unwrap_or_default();
        let own_margin = style.margin_or_zero(input.parent.width);
        let adopt = |axis: Axis, tracks: Option<&AxisTracks>| -> Option<(AxisTemplate, f32)> {
            let names = subgrid_names(tree, id, axis)?;
            let tracks = tracks?;
            let (start, end) = match axis {
                Axis::Horizontal if rtl => (own_margin.right + pb.right, own_margin.left + pb.left),
                Axis::Horizontal => (own_margin.left + pb.left, own_margin.right + pb.right),
                Axis::Vertical => (own_margin.top + pb.top, own_margin.bottom + pb.bottom),
            };
            let mut sizes = tracks.sizes.clone();
            if let Some(first) = sizes.first_mut() {
                *first -= start;
            }
            if let Some(last) = sizes.last_mut() {
                *last -= end;
            }
            Some((subgrid_template(names, &sizes), tracks.gap))
        };
        let sub_columns = adopt(Axis::Horizontal, handed.columns.as_ref());
        let sub_rows = adopt(Axis::Vertical, handed.rows.as_ref());
        if let Some((t, _)) = &sub_columns {
            columns_template = t.clone();
        }
        if let Some((t, _)) = &sub_rows {
            rows_template = t.clone();
        }

        // Items and placement.
        let PlacedChildren {
            children,
            absolutes,
            areas: mut placed,
            mut counts,
            mut offset,
        } = place_children(tree, id, &columns_template, &rows_template);
        // Subgrids have no implicit tracks in subgridded axes: clamp into the adopted span.
        let clamp_span = |(s, e): (usize, usize), off: usize, n: usize| {
            let s = s.saturating_sub(off).min(n.saturating_sub(1));
            (s, e.saturating_sub(off).clamp(s + 1, n.max(s + 1)))
        };
        if sub_columns.is_some() {
            let n = columns_template.tracks.len();
            for area in &mut placed {
                area.0 = clamp_span(area.0, offset.width, n);
            }
            counts.width = n.max(1);
            offset.width = 0;
        }
        if sub_rows.is_some() {
            let n = rows_template.tracks.len();
            for area in &mut placed {
                area.1 = clamp_span(area.1, offset.height, n);
            }
            counts.height = n.max(1);
            offset.height = 0;
        }
        GridPrep {
            columns: columns_template,
            rows: rows_template,
            placed: PlacedChildren {
                children,
                absolutes,
                areas: placed,
                counts,
                offset,
            },
            sub_columns,
            sub_rows,
        }
    };
    let cacheable = !e.subgrids.contains_key(&id)
        && subgrid_names(tree, id, Axis::Horizontal).is_none()
        && subgrid_names(tree, id, Axis::Vertical).is_none()
        && !auto_repeats(&style.reset.grid_template_columns)
        && !auto_repeats(&style.reset.grid_template_rows);
    let cached = if cacheable {
        e.cache[id.index()].grid.clone()
    } else {
        None
    };
    let prep = cached.unwrap_or_else(|| Arc::new(explicit()));
    if cacheable {
        e.cache[id.index()].grid = Some(Arc::clone(&prep));
    }
    let columns_template = &prep.columns;
    let rows_template = &prep.rows;
    let (sub_columns, sub_rows) = (&prep.sub_columns, &prep.sub_rows);
    let PlacedChildren {
        children,
        absolutes,
        areas: placed,
        counts,
        offset,
    } = &prep.placed;
    let (counts, offset) = (*counts, *offset);

    let subgrid_gap = |own: &Gap<Lp>, parent: Option<f32>| match (own, parent) {
        (Gap::Normal, Some(g)) => Func::Length(Lp::Length(g)),
        _ => gap_func(own),
    };
    let column_gap = subgrid_gap(&style.reset.column_gap, sub_columns.as_ref().map(|s| s.1));
    let row_gap = subgrid_gap(&style.reset.row_gap, sub_rows.as_ref().map(|s| s.1));
    let mut columns = build_axis(
        columns_template,
        auto_columns,
        offset.width,
        counts.width,
        &column_gap,
        |i| placed.iter().any(|(c, _)| c.0 <= i && i < c.1),
    );
    let mut rows = build_axis(
        rows_template,
        auto_rows,
        offset.height,
        counts.height,
        &row_gap,
        |i| placed.iter().any(|(_, r)| r.0 <= i && i < r.1),
    );

    let mut items: Vec<Item> = children
        .iter()
        .zip(placed)
        .map(|(&child, &(column, row))| {
            let cs = &tree.get(child).style;
            let mut item = Item::new(
                tree,
                child,
                column,
                row,
                self_alignment(style, cs, Axis::Horizontal),
                self_alignment(style, cs, Axis::Vertical),
            );
            let cr = item.range(Axis::Horizontal);
            let rr = item.range(Axis::Vertical);
            item.crosses_flex = Size::new(
                columns[cr.clone()].iter().any(Track::is_flex),
                rows[rr.clone()].iter().any(Track::is_flex),
            );
            item.crosses_intrinsic = Size::new(
                columns[cr].iter().any(Track::has_intrinsic),
                rows[rr].iter().any(Track::has_intrinsic),
            );
            item
        })
        .collect();
    // Subgrid items: their own items size this grid's tracks in subgridded axes.
    let mut subgrid_items: Vec<(usize, Size<bool>)> = Vec::new();
    let mut virtual_items: Vec<Item> = Vec::new();
    for (index, item) in items.iter_mut().enumerate() {
        let sub_axes = Size::new(
            subgrid_names(tree, item.id, Axis::Horizontal).is_some(),
            subgrid_names(tree, item.id, Axis::Vertical).is_some(),
        );
        if sub_axes.width || sub_axes.height {
            item.contributes = Size::new(!sub_axes.width, !sub_axes.height);
            virtual_items.extend(subgrid_virtual_items(tree, item, sub_axes, inner.width));
            subgrid_items.push((index, sub_axes));
        }
    }
    for item in &mut virtual_items {
        let cr = item.range(Axis::Horizontal);
        let rr = item.range(Axis::Vertical);
        item.crosses_flex = Size::new(
            columns[cr.clone()].iter().any(Track::is_flex),
            rows[rr.clone()].iter().any(Track::is_flex),
        );
        item.crosses_intrinsic = Size::new(
            columns[cr].iter().any(Track::has_intrinsic),
            rows[rr].iter().any(Track::has_intrinsic),
        );
    }
    items.extend(virtual_items);
    let has_baseline = items.iter().any(|i| i.participates_in_baseline(tree));

    let justify_content = style.reset.justify_content;
    let align_content = style.reset.align_content;
    let stretch_kw = |k: AlignKeyword| matches!(k, AlignKeyword::Normal | AlignKeyword::Stretch);
    let column_params = |inner: Size<Option<f32>>, estimate: Estimate| AxisParams {
        axis: Axis::Horizontal,
        min_size: min_inner.width,
        max_size: max_inner.width,
        stretch: stretch_kw(justify_content.keyword),
        other_alignment: align_content.keyword,
        available,
        inner,
        estimate,
        baselines: has_baseline,
    };
    let row_params = |inner: Size<Option<f32>>| AxisParams {
        axis: Axis::Vertical,
        min_size: min_inner.height,
        max_size: max_inner.height,
        stretch: stretch_kw(align_content.keyword),
        other_alignment: justify_content.keyword,
        available,
        inner,
        estimate: Estimate::Base,
        baselines: false,
    };

    // Track sizing: columns, then rows.
    let mut inner_size = inner;
    size_tracks(
        e,
        &column_params(inner_size, Estimate::MaxDefinite),
        &mut columns,
        &mut rows,
        &mut items,
    );
    let column_sum: f32 = columns.iter().map(|t| t.base).sum();
    let container_width = |sum: f32| {
        border_width
            .unwrap_or_else(|| clamp_opt(sum + inset_sum.width, own.min.width, own.max.width))
            .max(pb_sum.width)
    };
    if input.only_needs(Needs::Width) {
        return Output::sized(Size::new(container_width(column_sum), 0.0));
    }
    for &(index, sub_axes) in &subgrid_items {
        hand_down_tracks(
            e,
            &items[index],
            Size::new(sub_axes.width, false),
            &columns,
            &rows,
        );
    }
    inner_size.width = inner_size.width.or(Some(column_sum));
    for item in &mut items {
        item.area_cache = None;
    }
    size_tracks(
        e,
        &row_params(inner_size),
        &mut rows,
        &mut columns,
        &mut items,
    );
    let row_sum: f32 = rows.iter().map(|t| t.base).sum();

    let container_height = |sum: f32| {
        border_height
            .unwrap_or_else(|| clamp_opt(sum + inset_sum.height, own.min.height, own.max.height))
            .max(pb_sum.height)
    };
    let mut border_size = Size::new(container_width(column_sum), container_height(row_sum));
    if input.only_needs(Needs::Size) {
        return Output::sized(border_size);
    }
    // Size-only requests skip the re-runs (the size is final after one pass of each axis)
    // but still position items for the container baseline.
    let size_only = input.mode == Mode::Size;
    let content = |size: Size| {
        Size::new(
            (size.width - inset_sum.width).max(0.0),
            (size.height - inset_sum.height).max(0.0),
        )
    };
    let content_box = content(border_size);
    inner_size = Size::new(Some(content_box.width), Some(content_box.height));

    // Re-run column / row sizing when percentages can now resolve or contributions changed.
    let has_percentage_column = columns.iter().any(Track::uses_percentage);
    let has_percentage_row = rows.iter().any(Track::uses_percentage);
    let mut rerun_columns = !size_only && border_size_opt.width.is_none() && has_percentage_column;
    let mut column_changed = false;
    if rerun_columns {
        for item in &mut items {
            item.clear_caches(Axis::Horizontal);
        }
    } else if !size_only {
        for item in items.iter_mut().filter(|i| i.crosses_intrinsic.width) {
            let area = grid_area_size(
                item,
                Axis::Horizontal,
                &columns,
                &rows,
                inner_size,
                Estimate::Base,
            );
            let mut available = area;
            available.width = None;
            let value = sizing::content_size(
                e,
                item,
                Axis::Horizontal,
                area,
                available,
                AvailableSpace::MinContent,
            );
            column_changed |= item.min_cache.width != Some(value);
            item.area_cache = Some(area);
            item.min_cache.width = Some(value);
            item.max_cache.width = None;
            item.minimum_cache.width = None;
        }
        rerun_columns = column_changed;
    }
    let mut rerun_rows = !size_only && border_size_opt.height.is_none() && has_percentage_row;
    let mut row_changed = false;
    if rerun_rows {
        for item in &mut items {
            item.clear_caches(Axis::Vertical);
        }
    }
    if rerun_columns {
        size_tracks(
            e,
            &column_params(inner_size, Estimate::Base),
            &mut columns,
            &mut rows,
            &mut items,
        );
        if !rerun_rows {
            for item in items.iter_mut().filter(|i| i.crosses_intrinsic.height) {
                let area = grid_area_size(
                    item,
                    Axis::Vertical,
                    &rows,
                    &columns,
                    inner_size,
                    Estimate::Base,
                );
                let mut available = area;
                available.height = None;
                let value = sizing::content_size(
                    e,
                    item,
                    Axis::Vertical,
                    area,
                    available,
                    AvailableSpace::MinContent,
                );
                row_changed |= item.min_cache.height != Some(value);
                item.area_cache = Some(area);
                item.min_cache.height = Some(value);
                item.max_cache.height = None;
                item.minimum_cache.height = None;
            }
            rerun_rows = row_changed;
        }
    }
    if rerun_rows {
        size_tracks(
            e,
            &row_params(inner_size),
            &mut rows,
            &mut columns,
            &mut items,
        );
    }
    if column_changed && !has_percentage_column {
        border_size.width = container_width(columns.iter().map(|t| t.base).sum());
    }
    if row_changed && !has_percentage_row {
        border_size.height = container_height(rows.iter().map(|t| t.base).sum());
    }
    let content_box = content(border_size);

    // Track alignment (logical offsets from the content box start).
    align_tracks(
        &mut columns,
        content_box.width,
        justify_content.keyword,
        justify_content.safe,
        rtl,
    );
    align_tracks(
        &mut rows,
        content_box.height,
        align_content.keyword,
        align_content.safe,
        false,
    );
    let content_origin = Point::new(inset.left, inset.top);
    let area_rect = |cols: (usize, usize), rws: (usize, usize)| -> Rect {
        let x0 = columns[2 * cols.0 + 1].offset;
        let x1 = columns[2 * cols.1].offset;
        let y0 = rows[2 * rws.0 + 1].offset;
        let y1 = rows[2 * rws.1].offset;
        let width = (x1 - x0).max(0.0);
        let x = if rtl { content_box.width - x1 } else { x0 };
        Rect::new(
            content_origin.x + x,
            content_origin.y + y0,
            width,
            (y1 - y0).max(0.0),
        )
    };

    // Size, align and position items.
    let mut fragment_children: Vec<Child> = Vec::new();
    let mut hoisted: Vec<Hoisted> = Vec::new();
    for &(index, sub_axes) in &subgrid_items {
        hand_down_tracks(e, &items[index], sub_axes, &columns, &rows);
    }
    for item in items.iter_mut().filter(|i| !i.flattened) {
        let area = area_rect(item.column, item.row);
        let (child, nested) = position_item(e, item, area, rtl, input.mode);
        hoisted.extend(nested);
        fragment_children.push(child);
    }
    let first_baseline = items
        .iter()
        .filter(|i| !i.flattened)
        .map(|i| i.row.0)
        .min()
        .map(|first_row| {
            let mut row_items = items
                .iter()
                .filter(|i| !i.flattened && i.row.0 == first_row);
            let first = row_items.next();
            let chosen = first
                .filter(|i| i.participates_in_baseline(tree))
                .or_else(|| row_items.find(|i| i.participates_in_baseline(tree)))
                .or(first);
            chosen.map_or(0.0, |i| i.y + i.baseline.unwrap_or(i.height))
        });
    if size_only {
        return Output {
            size: border_size,
            first_baseline,
            last_baseline: first_baseline,
            fragment: None,
            hoisted: Vec::new(),
        };
    }

    let mut fragment = Fragment::new(FragmentKind::Box, border_size);
    fragment.box_id = Some(id);
    fragment.node = container.node;
    fragment.padding = padding;
    fragment.border = border;
    fragment.margin = margin;
    fragment.children = fragment_children;
    fragment.baseline = first_baseline;
    fragment.flags.scroll_container = style.is_scroll_container();

    // Absolutely positioned children: the grid area (or padding box) is the containing block.
    let padding_box = positioned::scrollport_rect(e, id, &fragment);
    let col_count = columns.len() / 2;
    let row_count = rows.len() / 2;
    // Logical line edges: a line as a start edge is the start of the following track, as an
    // end edge the end of the preceding track.
    let line_start = |l: usize, tracks: &[Track], count: usize| -> f32 {
        if l < count {
            tracks[2 * l + 1].offset
        } else {
            tracks[2 * count].offset
        }
    };
    let line_end = |l: usize, tracks: &[Track]| -> f32 {
        if l == 0 {
            tracks[1.min(tracks.len() - 1)].offset
        } else {
            tracks[2 * l].offset
        }
    };
    for &abs in absolutes {
        let r = &tree.get(abs).style.reset;
        let col = resolve_abs_lines(
            &r.grid_column_start,
            &r.grid_column_end,
            columns_template,
            offset.width,
            col_count,
        );
        let row = resolve_abs_lines(
            &r.grid_row_start,
            &r.grid_row_end,
            rows_template,
            offset.height,
            row_count,
        );
        let phys_x = |log: f32| {
            if rtl {
                content_origin.x + content_box.width - log
            } else {
                content_origin.x + log
            }
        };
        let a = col
            .0
            .filter(|_| col_count > 0)
            .map(|l| phys_x(line_start(l, &columns, col_count)));
        let b = col
            .1
            .filter(|_| col_count > 0)
            .map(|l| phys_x(line_end(l, &columns)));
        let (x0, x1) = if rtl {
            (
                b.unwrap_or(padding_box.x),
                a.unwrap_or_else(|| padding_box.right()),
            )
        } else {
            (
                a.unwrap_or(padding_box.x),
                b.unwrap_or_else(|| padding_box.right()),
            )
        };
        let y0 = row.0.filter(|_| row_count > 0).map_or(padding_box.y, |l| {
            content_origin.y + line_start(l, &rows, row_count)
        });
        let y1 = row.1.filter(|_| row_count > 0).map_or_else(
            || padding_box.bottom(),
            |l| content_origin.y + line_end(l, &rows),
        );
        let cb = Rect::new(x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0));
        let is_cb = positioned::is_containing_block_for(e, id, abs);
        // The static position: the item aligned in its grid area (padding edges for auto
        // lines) when the grid is its containing block, else in the content box.
        let static_area = if is_cb {
            let (left, right) = if rtl {
                (
                    b.unwrap_or(border.left + gutter.width),
                    a.unwrap_or(border_size.width - border.right),
                )
            } else {
                (
                    a.unwrap_or(border.left),
                    b.unwrap_or(border_size.width - border.right - gutter.width),
                )
            };
            let top = row.0.filter(|_| row_count > 0).map_or(border.top, |l| {
                content_origin.y + line_start(l, &rows, row_count)
            });
            let bottom = row
                .1
                .filter(|_| row_count > 0)
                .map_or(border_size.height - border.bottom - gutter.height, |l| {
                    content_origin.y + line_end(l, &rows)
                });
            Rect::new(left, top, (right - left).max(0.0), (bottom - top).max(0.0))
        } else {
            Rect::new(
                inset.left,
                inset.top,
                (border_size.width - inset_sum.width).max(0.0),
                (border_size.height - inset_sum.height).max(0.0),
            )
        };
        let cs = &tree.get(abs).style;
        let fraction = |k: AlignKeyword, rtl: bool| match k {
            AlignKeyword::Center => 0.5,
            AlignKeyword::End | AlignKeyword::FlexEnd => {
                if rtl {
                    0.0
                } else {
                    1.0
                }
            }
            _ => {
                if rtl {
                    1.0
                } else {
                    0.0
                }
            }
        };
        let h = Hoisted {
            id: abs,
            static_pos: static_area.origin(),
            align: Some(StaticAlign {
                area: static_area.size(),
                x: fraction(self_alignment(style, cs, Axis::Horizontal).keyword, rtl),
                y: fraction(self_alignment(style, cs, Axis::Vertical).keyword, false),
                fallback: None,
            }),
        };
        if is_cb {
            let (offset, child, nested) = positioned::layout_absolute_in(e, &h, cb, Some(id));
            fragment.children.push(Child {
                offset,
                fragment: child,
            });
            hoisted.extend(nested.into_iter().map(|n| n.translated(offset)));
        } else {
            hoisted.push(h);
        }
    }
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

/// Aligns an item within its grid area along one axis: returns the offset of its border box
/// from the area start and the used (start, end) margins.
#[allow(clippy::too_many_arguments)]
fn align_in_area(
    area_start: f32,
    area_size: f32,
    keyword: AlignKeyword,
    safe: bool,
    size: f32,
    margin: (Option<f32>, Option<f32>),
    shim: f32,
    rtl: bool,
) -> (f32, f32, f32) {
    let start = margin.0.unwrap_or(0.0) + shim;
    let end = margin.1.unwrap_or(0.0);
    let area_size = area_size.max(0.0);
    let free = (area_size - size - start - end).max(0.0);
    let autos = u8::from(margin.0.is_none()) + u8::from(margin.1.is_none());
    let auto = if autos > 0 {
        free / f32::from(autos)
    } else {
        0.0
    };
    let used_start = margin.0.unwrap_or(auto) + shim;
    let used_end = margin.1.unwrap_or(auto);
    let overflows = size + start + end > area_size;
    let keyword = if safe && overflows {
        AlignKeyword::Start
    } else {
        keyword
    };
    let offset = match keyword {
        AlignKeyword::End | AlignKeyword::FlexEnd => {
            if rtl {
                used_start
            } else {
                area_size - size - used_end
            }
        }
        AlignKeyword::Center => (area_size - size + used_start - used_end) / 2.0,
        _ => {
            if rtl {
                area_size - size - used_end
            } else {
                used_start
            }
        }
    };
    (area_start + offset, used_start - shim, used_end)
}

/// Sizes, aligns and lays out one grid item in its (physical) grid area.
#[allow(clippy::too_many_lines)]
// Sizing follows the stretch / keyword / aspect-ratio rules in order.
fn position_item(
    e: &mut Engine<'_>,
    item: &mut Item,
    area: Rect,
    rtl: bool,
    mode: Mode,
) -> (Child, Vec<Hoisted>) {
    let tree = e.tree;
    let style = &tree.get(item.id).style;
    let cb = Size::new(Some(area.width), Some(area.height));
    let pb = style.padding_border(cb.width).sums();
    let ratio = style.ratio();
    let border_box = style.is_border_box();
    let inherent = apply_ratio(style.preferred_size(cb), ratio, pb, border_box);
    let min = style.min_size(cb);
    let min = Size::new(
        Some(min.width.unwrap_or(pb.width).max(pb.width)),
        Some(min.height.unwrap_or(pb.height).max(pb.height)),
    );
    let max = apply_ratio(style.max_size(cb), ratio, pb, border_box);
    let r = &style.reset;
    let keyword = |s: &CssSize<Lp>| {
        matches!(
            s,
            CssSize::MinContent | CssSize::MaxContent | CssSize::FitContent(_) | CssSize::Stretch
        )
    };
    let justify = match item.justify.keyword {
        AlignKeyword::Normal => {
            if inherent.width.is_some() || keyword(&r.width) || item.replaced {
                AlignKeyword::Start
            } else {
                AlignKeyword::Stretch
            }
        }
        k => k,
    };
    let align = match item.align.keyword {
        AlignKeyword::Normal => {
            if inherent.height.is_some() || keyword(&r.height) || ratio.is_some() || item.replaced {
                AlignKeyword::Start
            } else {
                AlignKeyword::Stretch
            }
        }
        k => k,
    };
    let margin = style.margin(cb.width);
    let shim = item.baseline_shim;
    let minus = Size::new(
        (area.width - margin.left.unwrap_or(0.0) - margin.right.unwrap_or(0.0)).max(0.0),
        (area.height - margin.top.unwrap_or(0.0) - margin.bottom.unwrap_or(0.0) - shim).max(0.0),
    );
    let width = inherent.width.or_else(|| {
        if keyword(&r.width) {
            return matches!(r.width, CssSize::Stretch).then_some(minus.width);
        }
        (margin.left.is_some() && margin.right.is_some() && justify == AlignKeyword::Stretch)
            .then_some(minus.width)
    });
    let size = apply_ratio(Size::new(width, inherent.height), ratio, pb, border_box);
    let height = size.height.or_else(|| {
        if keyword(&r.height) {
            return matches!(r.height, CssSize::Stretch).then_some(minus.height);
        }
        (margin.top.is_some() && margin.bottom.is_some() && align == AlignKeyword::Stretch)
            .then_some(minus.height)
    });
    let size = apply_ratio(Size::new(size.width, height), ratio, pb, border_box);
    let known = Size::new(
        size.width.map(|w| clamp_opt(w, min.width, max.width)),
        size.height.map(|h| clamp_opt(h, min.height, max.height)),
    );
    let output = e.layout_box(
        item.id,
        Input {
            known,
            parent: cb,
            available: Size::new(
                AvailableSpace::Definite(area.width),
                AvailableSpace::Definite((area.height - shim).max(0.0)),
            ),
            mode,
            needs: Needs::All,
            sizing: Sizing::Inherent,
            definite: crate::geom::Size::new(true, true),
        },
    );
    let out_size = output.size;
    let (x, ml, mr) = align_in_area(
        area.x,
        area.width,
        justify,
        item.justify.safe,
        out_size.width,
        (margin.left, margin.right),
        0.0,
        rtl,
    );
    let (y, mt, mb) = align_in_area(
        area.y,
        area.height,
        align,
        item.align.safe,
        out_size.height,
        (margin.top, margin.bottom),
        shim,
        false,
    );
    item.y = y;
    item.height = out_size.height;
    item.baseline =
        child_first_baseline(output.first_baseline, out_size.height, item.scroll.height);
    let relative = style.relative_offset(cb);
    let placed = Point::new(x, y) + relative;
    let hoisted = output
        .hoisted
        .iter()
        .map(|h| h.translated(placed))
        .collect();
    let margin = Sides::new(mt, mr, mb, ml);
    let fragment = match output.fragment {
        // Usually laid out with these margins already: no copy.
        Some(fragment) if fragment.margin == margin => fragment,
        found => {
            let mut fragment = found.map_or_else(
                || Fragment::new(FragmentKind::Box, out_size),
                |f| (*f).clone(),
            );
            fragment.margin = margin;
            Arc::new(fragment)
        }
    };
    (
        Child {
            offset: placed,
            fragment,
        },
        hoisted,
    )
}

/// Grid lines for an absolutely positioned child: 0-based line indices into the track list
/// (`None` for auto, meaning the padding edge).
fn resolve_abs_lines(
    start: &GridLine,
    end: &GridLine,
    template: &AxisTemplate,
    offset: usize,
    track_count: usize,
) -> (Option<usize>, Option<usize>) {
    let s = resolve_edge(start, template, true);
    let e = resolve_edge(end, template, false);
    #[allow(
        clippy::cast_possible_wrap,
        clippy::cast_sign_loss,
        clippy::cast_possible_truncation
    )]
    // Line indices are small.
    let to_index = |line: i32| -> Option<usize> {
        let index = line - 1 + offset as i32;
        if index < 0 || index as usize > track_count {
            None
        } else {
            Some(index as usize)
        }
    };
    match (s, e) {
        (Edge::Line(a), Edge::Line(b)) => {
            let (a, b) = if a > b { (b, a) } else { (a, b) };
            (to_index(a), to_index(b))
        }
        (Edge::Line(a), Edge::Span(n)) => (to_index(a), to_index(a + n)),
        (Edge::Span(n), Edge::Line(b)) => (to_index(b - n), to_index(b)),
        (Edge::Line(a), _) => (to_index(a), None),
        (_, Edge::Line(b)) => (None, to_index(b)),
        _ => (None, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_placement_sparse_and_dense() {
        let auto = Placement {
            start: None,
            span: 1,
        };
        let wide = Placement {
            start: None,
            span: 2,
        };
        let placements = [(wide, auto), (wide, auto), (auto, auto)];
        let (placed, counts, _) = place_items(&placements, Size::new(3, 0), false, false);
        assert_eq!(placed[0], ((0, 2), (0, 1)));
        assert_eq!(placed[1], ((0, 2), (1, 2)));
        assert_eq!(placed[2], ((2, 3), (1, 2)));
        assert_eq!(counts, Size::new(3, 2));
        let (placed, _, _) = place_items(&placements, Size::new(3, 0), false, true);
        assert_eq!(placed[2], ((2, 3), (0, 1)));
    }
}
