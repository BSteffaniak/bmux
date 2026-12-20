//! Grid layout (CSS Grid Layout Module Level 1): explicit and implicit grids, line names and
//! areas, `repeat()` with `auto-fill` / `auto-fit`, auto-placement (sparse and dense), the
//! track sizing algorithm (§12), alignment and gaps. Subgrids are laid out as `none`.

use std::sync::Arc;

use bmux_css::properties::ComputedValues;
use bmux_css::properties::values::{
    AlignKeyword, GridLine, GridTemplate, GridTemplateAreas, RepeatCount, Size as CssSize,
    TrackBreadth, TrackListItem, TrackSize,
};
use bmux_css::values::length::ComputedLengthPercentage;

use super::flex::resolve_gap;
use super::{Constraint, Engine, Hoisted, Input, Mode, Output, Sizing, positioned};
use crate::boxtree::{BoxId, BoxKind};
use crate::fragment::{Child, Fragment, FragmentKind};
use crate::geom::{AvailableSpace, Axis, Point, Rect, Sides, Size, clamp_opt};
use crate::style::{StyleExt, resolve_lp};

type Lp = ComputedLengthPercentage;

const EPSILON: f32 = 0.001;

/// A resolved track sizing function.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Func {
    Fixed(f32),
    MinContent,
    MaxContent,
    Auto,
    Flex(f32),
    FitContent(f32),
}

impl Func {
    const fn is_intrinsic(self) -> bool {
        matches!(
            self,
            Self::MinContent | Self::MaxContent | Self::Auto | Self::FitContent(_)
        )
    }
}

#[derive(Debug, Clone, Copy)]
struct Track {
    min: Func,
    max: Func,
    base: f32,
    limit: f32,
    planned: f32,
    infinitely_growable: bool,
    /// Whether this is an `auto-fit` repetition track that may collapse.
    auto_fit: bool,
    collapsed: bool,
}

impl Track {
    const fn new(min: Func, max: Func) -> Self {
        Self {
            min,
            max,
            base: 0.0,
            limit: 0.0,
            planned: 0.0,
            infinitely_growable: false,
            auto_fit: false,
            collapsed: false,
        }
    }

    const fn flex(&self) -> f32 {
        match self.max {
            Func::Flex(f) => f,
            _ => 0.0,
        }
    }
}

fn breadth(b: &TrackBreadth<Lp>, basis: Option<f32>) -> Func {
    match b {
        TrackBreadth::Length(lp) => resolve_lp(lp, basis).map_or(Func::Auto, Func::Fixed),
        TrackBreadth::Flex(f) => Func::Flex(*f),
        TrackBreadth::Auto => Func::Auto,
        TrackBreadth::MinContent => Func::MinContent,
        TrackBreadth::MaxContent => Func::MaxContent,
    }
}

fn track_funcs(size: &TrackSize<Lp>, basis: Option<f32>) -> (Func, Func) {
    match size {
        TrackSize::Breadth(b) => {
            let f = breadth(b, basis);
            match f {
                Func::Flex(_) => (Func::Auto, f),
                other => (other, other),
            }
        }
        TrackSize::MinMax(min, max) => {
            let min = match breadth(min, basis) {
                Func::Flex(_) => Func::Auto,
                other => other,
            };
            let max = breadth(max, basis);
            // A percentage max that cannot resolve behaves as auto; a fixed max below a
            // fixed min is raised later.
            (min, max)
        }
        TrackSize::FitContent(lp) => (
            Func::Auto,
            resolve_lp(lp, basis).map_or(Func::MaxContent, Func::FitContent),
        ),
    }
}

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
    gap: f32,
    basis: Option<f32>,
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
                        auto_repetitions(items, tracks, available, gap, basis)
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
fn auto_repetitions(
    items: &[TrackListItem<Lp>],
    repeated: &[TrackSize<Lp>],
    available: Option<f32>,
    gap: f32,
    basis: Option<f32>,
) -> usize {
    let Some(available) = available else {
        return 1;
    };
    let fixed = |size: &TrackSize<Lp>| -> f32 {
        let (min, max) = track_funcs(size, basis);
        match (min, max) {
            (_, Func::Fixed(m)) => match min {
                Func::Fixed(n) => n.max(m),
                _ => m,
            },
            (Func::Fixed(n), _) => n,
            (_, Func::FitContent(m)) => m,
            _ => 0.0,
        }
    };
    let mut other = 0.0;
    let mut other_count = 0usize;
    for item in items {
        if let TrackListItem::Track(size) = item {
            other += fixed(size);
            other_count += 1;
        }
    }
    let repeat_size: f32 = repeated.iter().map(fixed).sum();
    #[allow(clippy::cast_precision_loss)]
    // Track counts are small.
    let per_repeat = gap.mul_add(repeated.len() as f32, repeat_size);
    if per_repeat <= 0.0 {
        return 1;
    }
    #[allow(clippy::cast_precision_loss)]
    // Track counts are small.
    let free = gap.mul_add(-(other_count.saturating_sub(0) as f32), available - other) + gap;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    // The quotient is a small non-negative count.
    let count = (free / per_repeat).floor().max(1.0) as usize;
    count.min(10_000)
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
            (explicit_end + 1 + (n - found - 1)).max(from + 1) - from
        } else {
            for &line in lines.iter().rev() {
                if line < from {
                    found += 1;
                    if found == n {
                        return from - line;
                    }
                }
            }
            (from - (1 - (n - found))).max(1)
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

#[derive(Debug, Clone)]
struct GridItem {
    id: BoxId,
    /// 0-based track index ranges after placement.
    column: (usize, usize),
    row: (usize, usize),
    margin: Sides<Option<f32>>,
    used_margin: Sides,
    pb: Sides,
    preferred: Size<Option<f32>>,
    min: Size<Option<f32>>,
    max: Size<Option<f32>>,
    min_auto: Size<bool>,
    scroll_container: bool,
    /// Column-axis contributions: (min-content, max-content, minimum).
    col_contrib: (f32, f32, f32),
    row_contrib: (f32, f32, f32),
    width: f32,
    baseline: Option<f32>,
    justify: AlignKeyword,
    align: AlignKeyword,
    replaced_like: bool,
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
        for m in major.0..major.1 {
            for n in minor.0..minor.1 {
                self.cells[m][n] = true;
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
            loop {
                if occupancy.free(mj, (n, n + span)) && n + span <= occupancy.minor_count.max(span)
                {
                    break;
                }
                n += 1;
                if n + span > occupancy.minor_count {
                    occupancy.ensure(occupancy.cells.len(), n + span);
                }
            }
            occupancy.mark(mj, (n, n + span));
            for cursor in &mut row_cursors[mj.0..mj.1] {
                *cursor = n + span;
            }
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

/// Builds the track list of one axis: implicit tracks before, explicit, implicit after.
fn build_tracks(
    template: &AxisTemplate,
    auto_tracks: &[TrackSize<Lp>],
    before: usize,
    total: usize,
    basis: Option<f32>,
) -> Vec<Track> {
    let mut tracks = Vec::with_capacity(total);
    let auto = |i: isize| -> (Func, Func) {
        if auto_tracks.is_empty() {
            return (Func::Auto, Func::Auto);
        }
        #[allow(clippy::cast_possible_wrap, clippy::cast_sign_loss)]
        // Track counts are small.
        let len = auto_tracks.len() as isize;
        #[allow(clippy::cast_sign_loss)]
        // rem_euclid is non-negative.
        let index = i.rem_euclid(len) as usize;
        track_funcs(&auto_tracks[index], basis)
    };
    for i in 0..before {
        #[allow(clippy::cast_possible_wrap)]
        // Track counts are small.
        let (min, max) = auto(i as isize - before as isize);
        tracks.push(Track::new(min, max));
    }
    for (i, size) in template.tracks.iter().enumerate() {
        let (min, max) = track_funcs(size, basis);
        let mut track = Track::new(min, max);
        track.auto_fit = template.auto_fit.as_ref().is_some_and(|r| r.contains(&i));
        tracks.push(track);
    }
    let explicit_end = before + template.tracks.len();
    for i in explicit_end..total.max(explicit_end) {
        #[allow(clippy::cast_possible_wrap)]
        // Track counts are small.
        let (min, max) = auto((i - explicit_end) as isize);
        tracks.push(Track::new(min, max));
    }
    tracks
}

/// Per-item data for one run of the track sizing algorithm.
struct SizingItem {
    span: (usize, usize),
    min_content: f32,
    max_content: f32,
    minimum: f32,
}

/// The track sizing algorithm (§12.3–§12.8) for one axis.
#[allow(clippy::too_many_lines)]
// The algorithm's steps share the track state.
fn size_tracks(
    tracks: &mut [Track],
    items: &[SizingItem],
    available: AvailableSpace,
    gap: f32,
    stretch: bool,
    min_size: Option<f32>,
) {
    let gaps_for = |span: (usize, usize)| gap * gaps_between(span.1 - span.0);
    // §12.4 initialize.
    for track in tracks.iter_mut() {
        track.base = match track.min {
            Func::Fixed(v) => v,
            _ => 0.0,
        };
        track.limit = match track.max {
            Func::Fixed(v) => v,
            _ => f32::INFINITY,
        };
        if track.limit < track.base {
            track.limit = track.base;
        }
        track.infinitely_growable = false;
    }
    // Collapsed auto-fit tracks have no items; they are fixed at zero.
    for track in tracks.iter_mut().filter(|t| t.collapsed) {
        track.min = Func::Fixed(0.0);
        track.max = Func::Fixed(0.0);
        track.base = 0.0;
        track.limit = 0.0;
    }
    let crosses_flex = |span: (usize, usize), tracks: &[Track]| {
        tracks[span.0..span.1]
            .iter()
            .any(|t| matches!(t.max, Func::Flex(_)))
    };
    // §12.5 step 2: single-span items.
    for item in items.iter().filter(|i| i.span.1 - i.span.0 == 1) {
        let track = &mut tracks[item.span.0];
        if matches!(track.max, Func::Flex(_)) {
            // Flexible tracks: handled in step 4.
            if track.min == Func::Auto {
                let contribution = match available {
                    AvailableSpace::MinContent => item.min_content,
                    AvailableSpace::MaxContent => item.max_content,
                    AvailableSpace::Definite(_) => item.minimum,
                };
                track.base = track.base.max(contribution);
            } else if track.min == Func::MinContent {
                track.base = track.base.max(item.min_content);
            } else if track.min == Func::MaxContent {
                track.base = track.base.max(item.max_content);
            }
            continue;
        }
        match track.min {
            Func::MinContent => track.base = track.base.max(item.min_content),
            Func::MaxContent => track.base = track.base.max(item.max_content),
            Func::Auto | Func::FitContent(_) => {
                let contribution = match available {
                    AvailableSpace::MinContent => item.min_content,
                    AvailableSpace::MaxContent => item.max_content,
                    AvailableSpace::Definite(_) => item.minimum,
                };
                track.base = track.base.max(contribution);
            }
            _ => {}
        }
        let raise = |limit: f32, value: f32| {
            if limit.is_infinite() {
                value
            } else {
                limit.max(value)
            }
        };
        match track.max {
            Func::MinContent => track.limit = raise(track.limit, item.min_content),
            Func::MaxContent | Func::Auto => track.limit = raise(track.limit, item.max_content),
            Func::FitContent(cap) => {
                track.limit = raise(track.limit, item.max_content.min(cap.max(item.min_content)));
            }
            _ => {}
        }
        if track.limit < track.base {
            track.limit = track.base;
        }
    }
    for track in tracks.iter_mut() {
        if !track.limit.is_infinite() && track.limit < track.base {
            track.limit = track.base;
        }
    }
    // §12.5 step 3: multi-span items not crossing flexible tracks, by increasing span.
    let max_span = items.iter().map(|i| i.span.1 - i.span.0).max().unwrap_or(1);
    for span_len in 2..=max_span {
        let group: Vec<&SizingItem> = items
            .iter()
            .filter(|i| i.span.1 - i.span.0 == span_len && !crosses_flex(i.span, tracks))
            .collect();
        if group.is_empty() {
            continue;
        }
        // 3.1 intrinsic minimums.
        distribute_group(
            tracks,
            &group,
            gaps_for,
            |t| t.min.is_intrinsic(),
            |i| match available {
                AvailableSpace::MinContent => i.min_content,
                AvailableSpace::MaxContent => i.max_content,
                AvailableSpace::Definite(_) => i.minimum,
            },
            Target::Base,
            available,
        );
        // 3.2 content-based minimums.
        distribute_group(
            tracks,
            &group,
            gaps_for,
            |t| matches!(t.min, Func::MinContent | Func::MaxContent),
            |i| i.min_content,
            Target::Base,
            available,
        );
        // 3.3 max-content minimums.
        distribute_group(
            tracks,
            &group,
            gaps_for,
            |t| {
                t.min == Func::MaxContent
                    || (t.min == Func::Auto && available == AvailableSpace::MaxContent)
            },
            |i| i.max_content,
            Target::Base,
            available,
        );
        for track in tracks.iter_mut() {
            if track.limit < track.base {
                track.limit = track.base;
            }
        }
        // 3.4 intrinsic maximums.
        distribute_group(
            tracks,
            &group,
            gaps_for,
            |t| t.max.is_intrinsic(),
            |i| i.min_content,
            Target::Limit,
            available,
        );
        // 3.5 max-content maximums.
        distribute_group(
            tracks,
            &group,
            gaps_for,
            |t| matches!(t.max, Func::MaxContent | Func::Auto | Func::FitContent(_)),
            |i| i.max_content,
            Target::Limit,
            available,
        );
    }
    // §12.5 step 4: items crossing flexible tracks distribute to flexible tracks.
    let flex_items: Vec<&SizingItem> = items
        .iter()
        .filter(|i| i.span.1 - i.span.0 > 1 && crosses_flex(i.span, tracks))
        .collect();
    for item in flex_items {
        let spanned = item.span.0..item.span.1;
        let contribution = match available {
            AvailableSpace::MinContent => item.min_content,
            AvailableSpace::MaxContent => item.max_content,
            AvailableSpace::Definite(_) => item.minimum,
        };
        let current: f32 =
            tracks[spanned.clone()].iter().map(|t| t.base).sum::<f32>() + gaps_for(item.span);
        let extra = contribution - current;
        if extra <= 0.0 {
            continue;
        }
        let flex_sum: f32 = tracks[spanned.clone()].iter().map(Track::flex).sum();
        if flex_sum <= 0.0 {
            continue;
        }
        for track in &mut tracks[spanned] {
            let f = track.flex();
            if f > 0.0 {
                track.base += extra * f / flex_sum;
            }
        }
    }
    // §12.5 step 5.
    for track in tracks.iter_mut() {
        if track.limit.is_infinite() {
            track.limit = track.base;
        }
        if track.limit < track.base {
            track.limit = track.base;
        }
    }
    let used = |tracks: &[Track]| {
        gap.mul_add(
            gaps_between(tracks.len()),
            tracks.iter().map(|t| t.base).sum::<f32>(),
        )
    };
    // §12.6 maximize tracks.
    let free_space = match available {
        AvailableSpace::Definite(space) => Some(space - used(tracks)),
        _ => None,
    };
    match (available, free_space) {
        (AvailableSpace::MaxContent, _) => {
            for track in tracks
                .iter_mut()
                .filter(|t| !matches!(t.max, Func::Flex(_)))
            {
                track.base = track.limit;
            }
        }
        (_, Some(free)) if free > 0.0 => {
            let mut free = free;
            for _ in 0..8 {
                let growable: Vec<usize> = (0..tracks.len())
                    .filter(|&i| {
                        tracks[i].limit > tracks[i].base + EPSILON
                            && !matches!(tracks[i].max, Func::Flex(_))
                    })
                    .collect();
                if growable.is_empty() || free <= EPSILON {
                    break;
                }
                #[allow(clippy::cast_precision_loss)]
                // Track counts are small.
                let share = free / growable.len() as f32;
                for i in growable {
                    let grow = share.min(tracks[i].limit - tracks[i].base);
                    tracks[i].base += grow;
                    free -= grow;
                }
            }
        }
        _ => {}
    }
    // §12.7 expand flexible tracks.
    let flex_sum: f32 = tracks.iter().map(Track::flex).sum();
    if flex_sum > 0.0 {
        let fr = match available {
            AvailableSpace::Definite(space) => find_fr_size(
                tracks,
                gap.mul_add(-gaps_between(tracks.len()), space),
                &(0..tracks.len()).collect::<Vec<_>>(),
            ),
            AvailableSpace::MinContent => 0.0,
            AvailableSpace::MaxContent => {
                let mut fr: f32 = 0.0;
                for track in tracks.iter().filter(|t| t.flex() > 0.0) {
                    let f = track.flex();
                    fr = fr.max(if f > 1.0 { track.base / f } else { track.base });
                }
                for item in items.iter().filter(|i| crosses_flex(i.span, tracks)) {
                    let space = item.max_content - gaps_for(item.span);
                    let indices: Vec<usize> = (item.span.0..item.span.1).collect();
                    fr = fr.max(find_fr_size(tracks, space, &indices));
                }
                fr
            }
        };
        let mut fr = fr;
        if let (Some(min), false) = (min_size, available.is_definite()) {
            let total: f32 = gap.mul_add(
                gaps_between(tracks.len()),
                tracks
                    .iter()
                    .map(|t| {
                        if t.flex() > 0.0 {
                            t.base.max(fr * t.flex())
                        } else {
                            t.base
                        }
                    })
                    .sum::<f32>(),
            );
            if total < min {
                fr = find_fr_size(
                    tracks,
                    gap.mul_add(-gaps_between(tracks.len()), min),
                    &(0..tracks.len()).collect::<Vec<_>>(),
                );
            }
        }
        for track in tracks.iter_mut() {
            let f = track.flex();
            if f > 0.0 {
                track.base = track.base.max(fr * f);
            }
        }
    }
    // §12.8 stretch auto tracks.
    if stretch && let AvailableSpace::Definite(space) = available {
        let free = space - used(tracks);
        let autos: Vec<usize> = (0..tracks.len())
            .filter(|&i| tracks[i].max == Func::Auto && !tracks[i].collapsed)
            .collect();
        if free > 0.0 && !autos.is_empty() {
            #[allow(clippy::cast_precision_loss)]
            // Track counts are small.
            let share = free / autos.len() as f32;
            for i in autos {
                tracks[i].base += share;
            }
        }
    }
}

/// §12.7.1 find the size of an fr.
fn find_fr_size(tracks: &[Track], space: f32, indices: &[usize]) -> f32 {
    let mut inflexible: Vec<bool> = vec![false; tracks.len()];
    loop {
        let mut leftover = space;
        let mut flex_sum = 0.0;
        for &i in indices {
            let t = &tracks[i];
            if t.flex() > 0.0 && !inflexible[i] {
                flex_sum += t.flex();
            } else {
                leftover -= t.base;
            }
        }
        let flex_sum = flex_sum
            .max(1.0)
            .max(if flex_sum < 1.0 { flex_sum } else { 0.0 });
        let flex_sum = if flex_sum <= 0.0 { 1.0 } else { flex_sum };
        let fr = (leftover / flex_sum).max(0.0);
        let mut changed = false;
        for &i in indices {
            let t = &tracks[i];
            if t.flex() > 0.0 && !inflexible[i] && fr * t.flex() < t.base {
                inflexible[i] = true;
                changed = true;
            }
        }
        if !changed {
            return fr;
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Target {
    Base,
    Limit,
}

/// §12.5.1 distribute extra space for a group of items with the same span count.
#[allow(clippy::too_many_lines)]
// The distribution steps (equal shares, caps, beyond caps) share per-item state.
fn distribute_group(
    tracks: &mut [Track],
    group: &[&SizingItem],
    gaps_for: impl Fn((usize, usize)) -> f32,
    affected: impl Fn(&Track) -> bool,
    contribution: impl Fn(&SizingItem) -> f32,
    target: Target,
    _available: AvailableSpace,
) {
    for track in tracks.iter_mut() {
        track.planned = 0.0;
    }
    for item in group {
        let range = item.span.0..item.span.1;
        let indices: Vec<usize> = range.clone().filter(|&i| affected(&tracks[i])).collect();
        if indices.is_empty() {
            continue;
        }
        let current: f32 = range
            .clone()
            .map(|i| match target {
                Target::Base => tracks[i].base,
                Target::Limit => {
                    if tracks[i].limit.is_infinite() {
                        tracks[i].base
                    } else {
                        tracks[i].limit
                    }
                }
            })
            .sum::<f32>()
            + gaps_for(item.span);
        let mut extra = contribution(item) - current;
        if extra <= EPSILON {
            continue;
        }
        let value = |t: &Track| match target {
            Target::Base => t.base,
            Target::Limit => {
                if t.limit.is_infinite() {
                    t.base
                } else {
                    t.limit
                }
            }
        };
        let cap = |t: &Track| match target {
            Target::Base => {
                if t.limit.is_infinite() {
                    f32::INFINITY
                } else {
                    t.limit
                }
            }
            Target::Limit => match t.max {
                Func::FitContent(c) => c.max(t.base),
                _ => {
                    if t.infinitely_growable || t.limit.is_infinite() {
                        f32::INFINITY
                    } else {
                        t.limit
                    }
                }
            },
        };
        let mut increase: Vec<f32> = vec![0.0; tracks.len()];
        // Distribute equally among affected tracks up to their caps.
        let mut open: Vec<usize> = indices.clone();
        while extra > EPSILON && !open.is_empty() {
            #[allow(clippy::cast_precision_loss)]
            // Track counts are small.
            let share = extra / open.len() as f32;
            let mut next = Vec::new();
            for &i in &open {
                let room = cap(&tracks[i]) - value(&tracks[i]) - increase[i];
                let grow = share.min(room.max(0.0));
                increase[i] += grow;
                extra -= grow;
                if room - grow > EPSILON {
                    next.push(i);
                }
            }
            if next.len() == open.len() && share <= EPSILON {
                break;
            }
            open = next;
        }
        // Beyond the caps: distribute to tracks that may grow further.
        if extra > EPSILON {
            let beyond: Vec<usize> = match target {
                Target::Base => {
                    let intrinsic_max: Vec<usize> = indices
                        .iter()
                        .copied()
                        .filter(|&i| tracks[i].max.is_intrinsic())
                        .collect();
                    if intrinsic_max.is_empty() {
                        indices.clone()
                    } else {
                        intrinsic_max
                    }
                }
                Target::Limit => indices.clone(),
            };
            #[allow(clippy::cast_precision_loss)]
            // Track counts are small.
            let share = extra / beyond.len() as f32;
            for i in beyond {
                if target == Target::Limit && matches!(tracks[i].max, Func::FitContent(_)) {
                    continue;
                }
                increase[i] += share;
            }
        }
        for &i in &indices {
            tracks[i].planned = tracks[i].planned.max(increase[i]);
        }
    }
    for track in tracks.iter_mut() {
        if track.planned <= 0.0 {
            continue;
        }
        match target {
            Target::Base => track.base += track.planned,
            Target::Limit => {
                if track.limit.is_infinite() {
                    track.limit = track.base + track.planned;
                    track.infinitely_growable = true;
                } else {
                    track.limit += track.planned;
                }
            }
        }
        track.planned = 0.0;
    }
}

const fn gaps_between(count: usize) -> f32 {
    #[allow(clippy::cast_precision_loss)]
    // Counts are small.
    let gaps = count.saturating_sub(1) as f32;
    gaps
}

/// Resolves `justify-self` / `align-self` against the container defaults.
fn self_alignment(container: &ComputedValues, item: &ComputedValues, axis: Axis) -> AlignKeyword {
    let (own, default) = match axis {
        Axis::Horizontal => (
            item.reset.justify_self.keyword,
            container.reset.justify_items.keyword,
        ),
        Axis::Vertical => (
            item.reset.align_self.keyword,
            container.reset.align_items.keyword,
        ),
    };
    let keyword = if own == AlignKeyword::Auto {
        default
    } else {
        own
    };
    match keyword {
        AlignKeyword::Legacy | AlignKeyword::Auto => AlignKeyword::Normal,
        other => other,
    }
}

/// Offset fraction for a self-alignment keyword (`None` for stretch / normal).
fn align_fraction(keyword: AlignKeyword, rtl: bool, axis: Axis) -> Option<f32> {
    Some(match keyword {
        AlignKeyword::Normal | AlignKeyword::Stretch => return None,
        AlignKeyword::Center | AlignKeyword::AnchorCenter => 0.5,
        AlignKeyword::End
        | AlignKeyword::FlexEnd
        | AlignKeyword::SelfEnd
        | AlignKeyword::LastBaseline => {
            if rtl && axis == Axis::Horizontal {
                0.0
            } else {
                1.0
            }
        }
        AlignKeyword::Right => {
            if axis == Axis::Horizontal {
                1.0
            } else {
                0.0
            }
        }
        AlignKeyword::Left => 0.0,
        _ => {
            if rtl && axis == Axis::Horizontal {
                1.0
            } else {
                0.0
            }
        }
    })
}

const fn content_keyword(keyword: AlignKeyword) -> AlignKeyword {
    match keyword {
        AlignKeyword::Normal | AlignKeyword::Stretch => AlignKeyword::Start,
        other => other,
    }
}

/// Track offsets for content alignment: returns per-track start positions.
fn track_positions(
    tracks: &[Track],
    gap: f32,
    inner: f32,
    keyword: AlignKeyword,
    safe: bool,
    rtl: bool,
) -> Vec<f32> {
    let used: f32 = gap.mul_add(
        gaps_between(tracks.len()),
        tracks.iter().map(|t| t.base).sum::<f32>(),
    );
    let free = inner - used;
    let keyword = match keyword {
        AlignKeyword::Start | AlignKeyword::FlexStart | AlignKeyword::SelfStart => {
            if rtl {
                AlignKeyword::FlexEnd
            } else {
                AlignKeyword::FlexStart
            }
        }
        AlignKeyword::End | AlignKeyword::FlexEnd | AlignKeyword::SelfEnd => {
            if rtl {
                AlignKeyword::FlexStart
            } else {
                AlignKeyword::FlexEnd
            }
        }
        AlignKeyword::Left => AlignKeyword::FlexStart,
        AlignKeyword::Right => AlignKeyword::FlexEnd,
        other => other,
    };
    let count = tracks.iter().filter(|t| !t.collapsed).count();
    let space = matches!(
        keyword,
        AlignKeyword::SpaceAround | AlignKeyword::SpaceEvenly | AlignKeyword::SpaceBetween
    );
    let (lead, between) =
        super::flex::distribute(keyword, free, count, safe || (space && free < 0.0));
    let mut positions = Vec::with_capacity(tracks.len());
    let mut cursor = lead;
    for track in tracks {
        positions.push(cursor);
        cursor += track.base + gap + if track.collapsed { 0.0 } else { between };
    }
    positions
}

/// Lays out a grid container.
#[allow(clippy::too_many_lines)]
#[allow(clippy::many_single_char_names)]
// The grid algorithm's phases share many locals; short names follow the spec's notation.
pub fn layout_grid(e: &mut Engine<'_>, id: BoxId, input: Input) -> Output {
    let tree = e.tree;
    let container = tree.get(id);
    let style = &container.style;
    let rtl = style.is_rtl();
    let own = e.own_sizes(id, &input);
    let padding = style.padding(input.parent.width);
    let border = style.border();
    let pb = padding + border;
    let gutter = style.scrollbar_gutter(e.config.scrollbar_width);
    let pb_sum = Size::new(
        pb.horizontal() + gutter.width,
        pb.vertical() + gutter.height,
    );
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
    let column_gap = resolve_gap(&style.reset.column_gap, inner.width);
    let row_gap = resolve_gap(&style.reset.row_gap, inner.height);

    // Explicit grid.
    let repeat_space =
        |definite: Option<f32>, max: Option<f32>, min: Option<f32>| definite.or(max).or(min);
    let mut columns_template = expand_template(
        &style.reset.grid_template_columns,
        repeat_space(inner.width, max_inner.width, min_inner.width),
        column_gap,
        inner.width,
    );
    let mut rows_template = expand_template(
        &style.reset.grid_template_rows,
        repeat_space(inner.height, max_inner.height, min_inner.height),
        row_gap,
        inner.height,
    );
    let areas = &style.reset.grid_template_areas;
    columns_template.areas = template_areas(areas, Axis::Horizontal);
    rows_template.areas = template_areas(areas, Axis::Vertical);
    #[allow(clippy::cast_possible_truncation)]
    // Area grids are small.
    let area_rows = areas.strings.len();
    let area_cols = areas.columns as usize;
    while columns_template.tracks.len() < area_cols {
        columns_template.tracks.push(TrackSize::default());
        columns_template.names.push(Vec::new());
    }
    while rows_template.tracks.len() < area_rows {
        rows_template.tracks.push(TrackSize::default());
        rows_template.names.push(Vec::new());
    }
    let auto_columns: Vec<TrackSize<Lp>> = style.reset.grid_auto_columns.to_vec();
    let auto_rows: Vec<TrackSize<Lp>> = style.reset.grid_auto_rows.to_vec();

    // Items and placement.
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
    let placements: Vec<(Placement, Placement)> = children
        .iter()
        .map(|&(_, _, child)| {
            let r = &tree.get(child).style.reset;
            (
                resolve_placement(&r.grid_column_start, &r.grid_column_end, &columns_template),
                resolve_placement(&r.grid_row_start, &r.grid_row_end, &rows_template),
            )
        })
        .collect();
    let flow = style.reset.grid_auto_flow;
    let explicit = Size::new(
        columns_template.explicit_count(),
        rows_template.explicit_count(),
    );
    let (placed, counts, offset) = place_items(&placements, explicit, flow.column, flow.dense);

    let mut columns = build_tracks(
        &columns_template,
        &auto_columns,
        offset.width,
        counts.width,
        inner.width,
    );
    let mut rows = build_tracks(
        &rows_template,
        &auto_rows,
        offset.height,
        counts.height,
        inner.height,
    );
    // Collapse empty auto-fit tracks.
    for (tracks, axis_is_col) in [(&mut columns, true), (&mut rows, false)] {
        for (i, track) in tracks.iter_mut().enumerate() {
            if track.auto_fit {
                let used = placed.iter().any(|(c, r)| {
                    let span = if axis_is_col { *c } else { *r };
                    span.0 <= i && i < span.1
                });
                track.collapsed = !used;
            }
        }
    }

    let percent_basis = inner.width;
    let mut items: Vec<GridItem> = children
        .iter()
        .zip(&placed)
        .map(|(&(_, _, child), &(column, row))| {
            let c = tree.get(child);
            let cs = &c.style;
            let margin = cs.margin(percent_basis);
            let probe = Input::layout(
                Size::NONE,
                Size::NONE,
                Size::new(AvailableSpace::MaxContent, AvailableSpace::MaxContent),
            );
            let item_own = e.own_sizes(child, &probe);
            GridItem {
                id: child,
                column,
                row,
                margin,
                used_margin: margin.map(|m| m.unwrap_or(0.0)),
                pb: cs.padding_border(percent_basis),
                preferred: item_own.preferred,
                min: item_own.min,
                max: item_own.max,
                min_auto: Size::new(
                    matches!(cs.reset.min_width, CssSize::Auto),
                    matches!(cs.reset.min_height, CssSize::Auto),
                ),
                scroll_container: cs.is_scroll_container(),
                col_contrib: (0.0, 0.0, 0.0),
                row_contrib: (0.0, 0.0, 0.0),
                width: 0.0,
                baseline: None,
                justify: self_alignment(style, cs, Axis::Horizontal),
                align: self_alignment(style, cs, Axis::Vertical),
                replaced_like: matches!(c.kind, BoxKind::Replaced(_)) || cs.ratio().is_some(),
            }
        })
        .collect();

    // Column contributions.
    for item in &mut items {
        let margins = item.used_margin.horizontal();
        let (min_c, max_c) = match item.preferred.width {
            Some(w) => (w + margins, w + margins),
            None => (
                e.contribution(item.id, Constraint::Min),
                e.contribution(item.id, Constraint::Max),
            ),
        };
        let spans_auto = columns[item.column.0..item.column.1]
            .iter()
            .any(|t| t.min == Func::Auto);
        let minimum = match item.min.width {
            Some(min) => min + margins,
            None if item.min_auto.width && !item.scroll_container && spans_auto => {
                let content =
                    clamp_opt(e.intrinsic(item.id, Constraint::Min), None, item.max.width);
                let limit = columns[item.column.0..item.column.1]
                    .iter()
                    .all(|t| matches!(t.max, Func::Fixed(_)));
                let content = if limit {
                    let fixed: f32 = columns[item.column.0..item.column.1]
                        .iter()
                        .map(|t| if let Func::Fixed(v) = t.max { v } else { 0.0 })
                        .sum();
                    content.min(fixed.max(item.pb.horizontal()))
                } else {
                    content
                };
                item.preferred.width.map_or(content, |w| w.min(content)) + margins
            }
            None => item.pb.horizontal() + margins,
        };
        item.col_contrib = (min_c, max_c, minimum.min(max_c.max(minimum)));
    }
    let col_space = inner.width.map_or_else(
        || match input.available.width {
            AvailableSpace::Definite(w) => {
                AvailableSpace::Definite((w - pb_sum.width - margin.horizontal()).max(0.0))
            }
            other => other,
        },
        AvailableSpace::Definite,
    );
    let col_space = if inner.width.is_none() && input.sizing == Sizing::Content {
        input.available.width
    } else {
        col_space
    };
    let sizing_items: Vec<SizingItem> = items
        .iter()
        .map(|i| SizingItem {
            span: i.column,
            min_content: i.col_contrib.0,
            max_content: i.col_contrib.1,
            minimum: i.col_contrib.2,
        })
        .collect();
    let justify_content = style.reset.justify_content;
    size_tracks(
        &mut columns,
        &sizing_items,
        col_space,
        column_gap,
        matches!(
            justify_content.keyword,
            AlignKeyword::Normal | AlignKeyword::Stretch
        ),
        min_inner.width,
    );
    let columns_total: f32 = column_gap.mul_add(
        gaps_between(columns.len()),
        columns.iter().map(|t| t.base).sum::<f32>(),
    );
    let inner_width = inner
        .width
        .unwrap_or_else(|| clamp_opt(columns_total, min_inner.width, max_inner.width));

    // Row contributions at the resolved column widths.
    let area_width = |item: &GridItem, columns: &[Track]| -> f32 {
        column_gap.mul_add(
            gaps_between(item.column.1 - item.column.0),
            columns[item.column.0..item.column.1]
                .iter()
                .map(|t| t.base)
                .sum::<f32>(),
        )
    };
    for item in &mut items {
        let area = area_width(item, &columns);
        let width = item_inline_size(e, item, area, inner);
        item.width = width;
        let margins = item.used_margin.vertical();
        let height = match item.preferred.height {
            Some(h) if !matches!(item.align, AlignKeyword::Baseline) => h,
            _ => {
                let out = e.layout_box(
                    item.id,
                    Input {
                        known: Size::new(Some(width), None),
                        parent: Size::new(Some(inner_width), inner.height),
                        available: Size::new(
                            AvailableSpace::Definite(width),
                            AvailableSpace::MaxContent,
                        ),
                        mode: Mode::Size,
                        sizing: Sizing::Inherent,
                    },
                );
                item.baseline = out.first_baseline;
                out.size.height
            }
        };
        let spans_auto = rows[item.row.0..item.row.1]
            .iter()
            .any(|t| t.min == Func::Auto);
        let minimum = match item.min.height {
            Some(min) => min + margins,
            None if item.min_auto.height && !item.scroll_container && spans_auto => {
                let content = if item.preferred.height.is_some() {
                    item.preferred.height.unwrap_or(height).min(height)
                } else {
                    height
                };
                content + margins
            }
            None => item.pb.vertical() + margins,
        };
        item.row_contrib = (
            height + margins,
            height + margins,
            minimum.min(height + margins),
        );
    }
    // Baseline alignment shims: items aligned by baseline in a row contribute the row's
    // largest ascent plus their own descent.
    let mut row_ascent: Vec<f32> = vec![0.0; rows.len()];
    for item in &items {
        if matches!(item.align, AlignKeyword::Baseline) && item.row.1 - item.row.0 == 1 {
            let above = item
                .baseline
                .unwrap_or_else(|| item.row_contrib.1 - item.used_margin.vertical())
                + item.used_margin.top;
            row_ascent[item.row.0] = row_ascent[item.row.0].max(above);
        }
    }
    for item in &mut items {
        if matches!(item.align, AlignKeyword::Baseline) && item.row.1 - item.row.0 == 1 {
            let above = item
                .baseline
                .unwrap_or_else(|| item.row_contrib.1 - item.used_margin.vertical())
                + item.used_margin.top;
            let shim = row_ascent[item.row.0] - above;
            item.row_contrib.0 += shim;
            item.row_contrib.1 += shim;
        }
    }
    let row_space = inner.height.map_or_else(
        || match input.available.height {
            AvailableSpace::Definite(_)
                if max_inner.height.is_some() || min_inner.height.is_some() =>
            {
                AvailableSpace::MaxContent
            }
            AvailableSpace::Definite(_) => AvailableSpace::MaxContent,
            other => other,
        },
        AvailableSpace::Definite,
    );
    let sizing_items: Vec<SizingItem> = items
        .iter()
        .map(|i| SizingItem {
            span: i.row,
            min_content: i.row_contrib.0,
            max_content: i.row_contrib.1,
            minimum: i.row_contrib.2,
        })
        .collect();
    let align_content = style.reset.align_content;
    size_tracks(
        &mut rows,
        &sizing_items,
        row_space,
        row_gap,
        matches!(
            align_content.keyword,
            AlignKeyword::Normal | AlignKeyword::Stretch
        ),
        min_inner.height,
    );
    let rows_total: f32 = row_gap.mul_add(
        gaps_between(rows.len()),
        rows.iter().map(|t| t.base).sum::<f32>(),
    );
    let inner_height = inner
        .height
        .unwrap_or_else(|| clamp_opt(rows_total, min_inner.height, max_inner.height));
    // With a definite height reached only through min / max clamping, flexible and auto
    // rows may expand into it.
    if inner.height.is_none() && (inner_height - rows_total).abs() > EPSILON {
        size_tracks(
            &mut rows,
            &sizing_items,
            AvailableSpace::Definite(inner_height),
            row_gap,
            matches!(
                align_content.keyword,
                AlignKeyword::Normal | AlignKeyword::Stretch
            ),
            None,
        );
    }
    if inner.width.is_none() && (inner_width - columns_total).abs() > EPSILON {
        let sizing_items: Vec<SizingItem> = items
            .iter()
            .map(|i| SizingItem {
                span: i.column,
                min_content: i.col_contrib.0,
                max_content: i.col_contrib.1,
                minimum: i.col_contrib.2,
            })
            .collect();
        size_tracks(
            &mut columns,
            &sizing_items,
            AvailableSpace::Definite(inner_width),
            column_gap,
            matches!(
                justify_content.keyword,
                AlignKeyword::Normal | AlignKeyword::Stretch
            ),
            None,
        );
    }

    let border_size = Size::new(inner_width + pb_sum.width, inner_height + pb_sum.height);
    let col_pos = track_positions(
        &columns,
        column_gap,
        inner_width,
        content_keyword(justify_content.keyword),
        justify_content.safe,
        false,
    );
    let row_pos = track_positions(
        &rows,
        row_gap,
        inner_height,
        content_keyword(align_content.keyword),
        align_content.safe,
        false,
    );
    let area_rect = |cols: (usize, usize), rws: (usize, usize)| -> Rect {
        let x0 = col_pos.get(cols.0).copied().unwrap_or(0.0);
        let x1 = cols
            .1
            .checked_sub(1)
            .and_then(|i| col_pos.get(i).map(|p| p + columns[i].base))
            .unwrap_or(x0);
        let y0 = row_pos.get(rws.0).copied().unwrap_or(0.0);
        let y1 = rws
            .1
            .checked_sub(1)
            .and_then(|i| row_pos.get(i).map(|p| p + rows[i].base))
            .unwrap_or(y0);
        let width = (x1 - x0).max(0.0);
        let x0 = if rtl { inner_width - x0 - width } else { x0 };
        Rect::new(x0, y0, width, (y1 - y0).max(0.0))
    };

    // Final item sizes and positions.
    let content_origin = Point::new(pb.left, pb.top);
    let _items_cb = Size::new(Some(inner_width), inner.height.or(Some(inner_height)));
    let mut fragment_children: Vec<Child> = Vec::new();
    let mut hoisted: Vec<Hoisted> = Vec::new();
    let mut first_baseline: Option<f32> = None;
    let mut fallback_baseline: Option<f32> = None;
    // Row baselines for `align-self: baseline`.
    let mut row_baselines: Vec<f32> = vec![0.0; rows.len()];
    for item in &items {
        if matches!(item.align, AlignKeyword::Baseline) {
            let b = item
                .baseline
                .unwrap_or_else(|| item.row_contrib.1 - item.used_margin.vertical())
                + item.used_margin.top;
            row_baselines[item.row.0] = row_baselines[item.row.0].max(b);
        }
    }
    for item in &mut items {
        let area = area_rect(item.column, item.row);
        let area_cb = Size::new(Some(area.width), Some(area.height));
        {
            let cs = &tree.get(item.id).style;
            let probe = Input::layout(
                Size::NONE,
                area_cb,
                Size::new(
                    AvailableSpace::Definite(area.width),
                    AvailableSpace::Definite(area.height),
                ),
            );
            let item_own = e.own_sizes(item.id, &probe);
            item.preferred = item_own.preferred;
            item.min = item_own.min;
            item.max = item_own.max;
            item.margin = cs.margin(Some(inner_width));
            item.used_margin = item.margin.map(|m| m.unwrap_or(0.0));
            item.pb = cs.padding_border(Some(inner_width));
            if item.preferred.width.is_none() && !matches!(cs.reset.width, CssSize::Auto) {
                item.replaced_like = true;
            }
            if !matches!(cs.reset.height, CssSize::Auto) && item.preferred.height.is_none() {
                item.align =
                    if item.align == AlignKeyword::Normal || item.align == AlignKeyword::Stretch {
                        AlignKeyword::Start
                    } else {
                        item.align
                    };
            }
        }
        // Stretch in the inline axis.
        let stretch_width = item.preferred.width.is_none()
            && align_fraction(item.justify, rtl, Axis::Horizontal).is_none()
            && !item.replaced_like
            && item.margin.left.is_some()
            && item.margin.right.is_some();
        let width = if stretch_width {
            clamp_opt(
                area.width - item.used_margin.horizontal(),
                item.min.width,
                item.max.width,
            )
            .max(item.pb.horizontal())
        } else {
            item_inline_size(e, item, area.width, area_cb)
        };
        let stretch_height = item.preferred.height.is_none()
            && align_fraction(item.align, false, Axis::Vertical).is_none()
            && !matches!(item.align, AlignKeyword::Baseline)
            && !(item.replaced_like && item.align == AlignKeyword::Normal)
            && item.margin.top.is_some()
            && item.margin.bottom.is_some();
        let height = if stretch_height {
            Some(
                clamp_opt(
                    area.height - item.used_margin.vertical(),
                    item.min.height,
                    item.max.height,
                )
                .max(item.pb.vertical()),
            )
        } else {
            item.preferred.height
        };
        let output = e.layout_box(
            item.id,
            Input {
                known: Size::new(Some(width), height),
                parent: area_cb,
                available: Size::new(
                    AvailableSpace::Definite(width),
                    height.map_or(
                        AvailableSpace::Definite(area.height),
                        AvailableSpace::Definite,
                    ),
                ),
                mode: input.mode,
                sizing: Sizing::Inherent,
            },
        );
        let size = output.size;
        // Inline-axis position.
        let free_x = area.width - size.width - item.used_margin.horizontal();
        let x = match (item.margin.left, item.margin.right) {
            (None, None) if free_x > 0.0 => area.x + free_x / 2.0,
            (None, Some(r)) if free_x > 0.0 => area.x + area.width - r - size.width,
            (Some(l), None) => area.x + l,
            _ => {
                let fraction = align_fraction(item.justify, rtl, Axis::Horizontal)
                    .unwrap_or(if rtl { 1.0 } else { 0.0 });
                let safe_fraction =
                    if free_x < 0.0 && item_safe(tree.get(item.id).style.css(), Axis::Horizontal) {
                        0.0
                    } else {
                        fraction
                    };
                free_x.mul_add(safe_fraction, area.x + item.used_margin.left)
            }
        };
        let free_y = area.height - size.height - item.used_margin.vertical();
        let y = match (item.margin.top, item.margin.bottom) {
            (None, None) if free_y > 0.0 => area.y + free_y / 2.0,
            (None, Some(b)) if free_y > 0.0 => area.y + area.height - b - size.height,
            (Some(t), None) => area.y + t,
            _ => {
                if matches!(item.align, AlignKeyword::Baseline) {
                    let b = output.first_baseline.unwrap_or(size.height);
                    area.y + row_baselines[item.row.0] - b
                } else {
                    let fraction = align_fraction(item.align, false, Axis::Vertical).unwrap_or(0.0);
                    let safe_fraction = if free_y < 0.0
                        && item_safe(tree.get(item.id).style.css(), Axis::Vertical)
                    {
                        0.0
                    } else {
                        fraction
                    };
                    free_y.mul_add(safe_fraction, area.y + item.used_margin.top)
                }
            }
        };
        let offset = content_origin + Point::new(x, y);
        if item.row.0 == 0 {
            let baseline = output.first_baseline.map(|b| offset.y + b);
            if matches!(item.align, AlignKeyword::Baseline) && first_baseline.is_none() {
                first_baseline = baseline;
            }
            if fallback_baseline.is_none() {
                fallback_baseline = baseline.or(Some(offset.y + size.height));
            }
        }
        if let Some(fragment) = output.fragment {
            let relative = tree.get(item.id).style.relative_offset(area_cb);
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
    let padding_box = fragment.padding_rect();
    for abs in absolutes {
        let r = &tree.get(abs).style.reset;
        let col = resolve_abs_lines(
            &r.grid_column_start,
            &r.grid_column_end,
            &columns_template,
            offset.width,
            columns.len(),
        );
        let row = resolve_abs_lines(
            &r.grid_row_start,
            &r.grid_row_end,
            &rows_template,
            offset.height,
            rows.len(),
        );
        let line_start = |l: usize, positions: &[f32], tracks: &[Track]| -> f32 {
            if l < tracks.len() {
                positions[l]
            } else {
                positions
                    .last()
                    .map_or(0.0, |p| p + tracks.last().map_or(0.0, |t| t.base))
            }
        };
        let line_end = |l: usize, positions: &[f32], tracks: &[Track]| -> f32 {
            if l == 0 {
                positions.first().copied().unwrap_or(0.0)
            } else {
                positions[(l - 1).min(positions.len() - 1)]
                    + tracks[(l - 1).min(tracks.len() - 1)].base
            }
        };
        let phys_x = |log: f32| {
            if rtl {
                content_origin.x + inner_width - log
            } else {
                content_origin.x + log
            }
        };
        let a = col
            .0
            .filter(|_| !columns.is_empty())
            .map(|l| phys_x(line_start(l, &col_pos, &columns)));
        let b = col
            .1
            .filter(|_| !columns.is_empty())
            .map(|l| phys_x(line_end(l, &col_pos, &columns)));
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
        let y0 = row
            .0
            .filter(|_| !rows.is_empty())
            .map_or(padding_box.y, |l| {
                content_origin.y + line_start(l, &row_pos, &rows)
            });
        let y1 = row.1.filter(|_| !rows.is_empty()).map_or_else(
            || padding_box.bottom(),
            |l| content_origin.y + line_end(l, &row_pos, &rows),
        );
        let cb = Rect::new(x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0));
        let h = Hoisted {
            id: abs,
            static_pos: content_origin,
            align: None,
        };
        if positioned::is_containing_block_for(e, id, abs) {
            let (offset, child, nested) = positioned::layout_absolute(e, &h, cb);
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

fn item_safe(style: &ComputedValues, axis: Axis) -> bool {
    match axis {
        Axis::Horizontal => style.reset.justify_self.safe,
        Axis::Vertical => style.reset.align_self.safe,
    }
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

/// The inline size of a grid item in its area before stretching: its specified width, or
/// fit-content in the area.
fn item_inline_size(
    e: &mut Engine<'_>,
    item: &GridItem,
    area: f32,
    inner: Size<Option<f32>>,
) -> f32 {
    if let Some(w) = item.preferred.width {
        return w;
    }
    let stretches = matches!(item.justify, AlignKeyword::Normal | AlignKeyword::Stretch)
        && !item.replaced_like
        && item.margin.left.is_some()
        && item.margin.right.is_some();
    if stretches {
        return clamp_opt(
            area - item.used_margin.horizontal(),
            item.min.width,
            item.max.width,
        )
        .max(item.pb.horizontal());
    }
    let input = Input {
        known: Size::NONE,
        parent: inner,
        available: Size::new(AvailableSpace::Definite(area), AvailableSpace::MaxContent),
        mode: Mode::Size,
        sizing: Sizing::Inherent,
    };
    let width = e.layout_box(item.id, input).size.width;
    clamp_opt(width, item.min.width, item.max.width)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixed(v: f32) -> Track {
        Track::new(Func::Fixed(v), Func::Fixed(v))
    }

    #[test]
    fn fr_tracks_share_free_space() {
        let mut tracks = vec![
            fixed(50.0),
            Track::new(Func::Auto, Func::Flex(1.0)),
            Track::new(Func::Auto, Func::Flex(2.0)),
        ];
        size_tracks(
            &mut tracks,
            &[],
            AvailableSpace::Definite(350.0),
            0.0,
            true,
            None,
        );
        assert!((tracks[1].base - 100.0).abs() < 0.01);
        assert!((tracks[2].base - 200.0).abs() < 0.01);
    }

    #[test]
    fn auto_tracks_size_to_content_and_stretch() {
        let mut tracks = vec![
            Track::new(Func::Auto, Func::Auto),
            Track::new(Func::Auto, Func::Auto),
        ];
        let items = [SizingItem {
            span: (0, 1),
            min_content: 10.0,
            max_content: 40.0,
            minimum: 10.0,
        }];
        size_tracks(
            &mut tracks,
            &items,
            AvailableSpace::Definite(100.0),
            0.0,
            true,
            None,
        );
        // Maximize to 40 / 0, then stretch the remaining 60 equally.
        assert!((tracks[0].base - 70.0).abs() < 0.01, "{:?}", tracks[0]);
        assert!((tracks[1].base - 30.0).abs() < 0.01);
    }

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
