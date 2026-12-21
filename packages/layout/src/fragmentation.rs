//! Fragmentation (CSS Fragmentation 3): splitting laid-out flow content over a sequence of
//! fragmentainers (columns, pages), shared by multi-column layout and pagination.
//!
//! Content is laid out once, unbroken, at the fragmentainers' inline size; this module then
//! cuts the resulting fragments along the block axis:
//!
//! 1. [`break_points`] collects the break opportunities (§4.1) with what the boxes' styles
//!    say about them ([`BreakInfo`]): class A breaks between in-flow siblings, taken row by
//!    row (siblings whose block ranges overlap, such as a flex line's items or a grid row's
//!    cells, form one row), at any depth inside boxes that may break; class B breaks between
//!    line boxes; class C breaks between a box's last child and its block-end edge. Scroll
//!    containers, line boxes and leaves are monolithic. A point is *forced* by `break-before`
//!    / `-after` values that force this kind of fragmentainer (and, between pages, by a
//!    change of named page; such breaks keep the next box's margin), and otherwise carries a
//!    penalty: none; class C; orphans / widows (a break leaving fewer lines than they ask);
//!    or `avoid` (`break-before` / `-after` between the siblings, `break-inside` of an
//!    ancestor).
//! 2. [`next_break`] (and [`plan`] for a uniform sequence) ends each fragmentainer at the
//!    first forced break inside it, else at the latest break that fits with the lowest
//!    penalty (relaxing `avoid` last, then orphans / widows, then class C; §4.4). Cloned
//!    decorations (`box-decoration-break: clone`) and repeated table headers and footers of
//!    boxes straddling the edges take their space. When nothing fits, the content at the
//!    fragmentainer's start is monolithic: it is placed whole and overflows.
//! 3. [`cut`] gives the content of one fragmentainer: fragments inside it are reused whole;
//!    boxes that straddle its edges are sliced, keeping their children inside the range, and
//!    lose the border and padding on the cut edges (`slice`) or keep them (`clone`); a sliced
//!    table repeats its header and footer row groups. Monolithic fragments go whole to the
//!    fragmentainer holding their start. Margins at unforced breaks are truncated: a break
//!    falls on the next box's border edge.
//!
//! Positions are block-axis offsets (`y`) in the coordinates the content was laid out in.
//! Flow groups are looked through. Content is not laid out again per fragmentainer, so a
//! box's inline size cannot change between fragmentainers.

use std::sync::Arc;

use bmux_css::properties::keywords::{BreakBetween, BreakInside};

use crate::boxtree::BoxId;
use crate::fragment::{Child, Fragment, FragmentKind};
use crate::geom::{Point, Sides};
use crate::style::StyleExt;

const EPSILON: f32 = 0.01;

/// The kind of fragmentainer content is split into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fragmentainer {
    /// Columns of a multi-column container.
    Column,
    /// Pages.
    Page,
}

/// A table part that repeats when its table breaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TablePart {
    /// Not a repeated part.
    #[default]
    None,
    /// A header row group (`thead`): repeated at the top of each continuation.
    Header,
    /// A footer row group (`tfoot`): repeated at the bottom of each piece but the last.
    Footer,
}

/// What fragmentation reads from the box behind a fragment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BoxBreaks {
    /// `break-before`.
    pub before: BreakBetween,
    /// `break-after`.
    pub after: BreakBetween,
    /// `break-inside`.
    pub inside: BreakInside,
    /// `box-decoration-break: clone`.
    pub clone: bool,
    /// `orphans` (at least 1).
    pub orphans: u32,
    /// `widows` (at least 1).
    pub widows: u32,
    /// `page` (`None` is `auto`).
    pub page: Option<Arc<str>>,
    /// Whether it is a repeated table part.
    pub table_part: TablePart,
    /// Whether it is monolithic (§4.4: replaced elements, scroll containers): it never
    /// breaks inside. Other boxes do, even without children (their block size is sliced).
    pub monolithic: bool,
}

/// Where fragmentation finds the styles of the boxes behind fragments.
pub trait BreakInfo {
    /// The break-related values of box `id`.
    fn breaks(&self, id: BoxId) -> BoxBreaks;
}

/// Content whose boxes say nothing about breaking (every value its initial one).
#[derive(Debug, Clone, Copy, Default)]
pub struct NoBreakInfo;

impl BreakInfo for NoBreakInfo {
    fn breaks(&self, _: BoxId) -> BoxBreaks {
        BoxBreaks {
            orphans: 1,
            widows: 1,
            ..BoxBreaks::default()
        }
    }
}

/// A forced break, by the value forcing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Forced {
    /// Into the next fragmentainer.
    Next,
    /// Onto a left page.
    Left,
    /// Onto a right page.
    Right,
    /// Onto a recto page (right in left-to-right progression).
    Recto,
    /// Onto a verso page.
    Verso,
}

/// Penalties of unforced breaks, lowest first (§4.4: the rules relaxed in reverse order).
pub mod penalty {
    /// A class A or B break that violates nothing.
    pub const NONE: u8 = 0;
    /// A class C break (rule 4).
    pub const CLASS_C: u8 = 1;
    /// A break leaving fewer lines than `orphans` / `widows` ask (rule 3).
    pub const LINES: u8 = 2;
    /// A break that `avoid` values discourage (rules 1 and 2).
    pub const AVOID: u8 = 3;
}

/// One break opportunity.
#[derive(Debug, Clone, PartialEq)]
pub struct BreakPoint {
    /// Its block offset.
    pub y: f32,
    /// Whether (and onto which page side) it is forced.
    pub forced: Option<Forced>,
    /// Its penalty when unforced (see [`penalty`]).
    pub penalty: u8,
    /// The named page of the content after it (`None` is unnamed).
    pub page: Option<Arc<str>>,
    /// Whether it only sits at a box's leading edge (no earlier sibling in its formatting
    /// context): a forced break there at the start of the content leaves nothing before it.
    pub leading: bool,
}

/// A block-axis range of the content that one fragmentainer holds.
#[derive(Debug, Clone, PartialEq)]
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
/// containers, replaced elements, line boxes and text are monolithic).
fn breakable(fragment: &Fragment, info: &dyn BreakInfo) -> bool {
    matches!(fragment.kind, FragmentKind::Box)
        && !fragment.flags.scroll_container
        && !box_breaks(info, fragment).monolithic
}

const fn in_flow(fragment: &Fragment) -> bool {
    !(fragment.flags.out_of_flow || fragment.flags.float || fragment.flags.marker)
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

fn box_breaks(info: &dyn BreakInfo, fragment: &Fragment) -> BoxBreaks {
    fragment
        .box_id
        .map_or_else(|| NoBreakInfo.breaks(BoxId(0)), |id| info.breaks(id))
}

/// What a `break-before` / `-after` value does between fragmentainers of `kind`.
const fn between(value: BreakBetween, kind: Fragmentainer) -> (Option<Forced>, bool) {
    let page = matches!(kind, Fragmentainer::Page);
    match value {
        BreakBetween::Always => (Some(Forced::Next), false),
        BreakBetween::Page if page => (Some(Forced::Next), false),
        BreakBetween::Left if page => (Some(Forced::Left), false),
        BreakBetween::Right if page => (Some(Forced::Right), false),
        BreakBetween::Recto if page => (Some(Forced::Recto), false),
        BreakBetween::Verso if page => (Some(Forced::Verso), false),
        BreakBetween::Column if !page => (Some(Forced::Next), false),
        BreakBetween::Avoid => (None, true),
        BreakBetween::AvoidPage => (None, page),
        BreakBetween::AvoidColumn => (None, !page),
        _ => (None, false),
    }
}

const fn avoids_inside(value: BreakInside, kind: Fragmentainer) -> bool {
    match value {
        BreakInside::Avoid => true,
        BreakInside::AvoidPage => matches!(kind, Fragmentainer::Page),
        BreakInside::AvoidColumn => matches!(kind, Fragmentainer::Column),
        BreakInside::Auto => false,
    }
}

/// A row of in-flow siblings whose block ranges overlap.
struct Row<'a> {
    top: f32,
    bottom: f32,
    items: Vec<(Point, &'a Arc<Fragment>, BoxBreaks)>,
}

/// The in-flow `items` (block offsets from `y`) grouped into rows of overlapping block
/// ranges, in block order, with their boxes' break values.
fn rows_of<'a>(
    items: Vec<(Point, &'a Arc<Fragment>)>,
    y: f32,
    info: &dyn BreakInfo,
) -> Vec<Row<'a>> {
    let mut sorted: Vec<_> = items
        .into_iter()
        .filter(|(_, f)| in_flow(f))
        .map(|(offset, f)| (offset, f, box_breaks(info, f)))
        .collect();
    sorted.sort_by(|a, b| a.0.y.total_cmp(&b.0.y));
    let mut rows: Vec<Row<'a>> = Vec::new();
    for (offset, fragment, breaks) in sorted {
        let top = y + offset.y;
        let bottom = top + fragment.size.height;
        match rows.last_mut() {
            Some(row) if top < row.bottom - EPSILON => {
                row.bottom = row.bottom.max(bottom);
                row.items.push((offset, fragment, breaks));
            }
            _ => rows.push(Row {
                top,
                bottom,
                items: vec![(offset, fragment, breaks)],
            }),
        }
    }
    rows
}

/// What the box holding a run of siblings brings to their break points.
#[derive(Clone, Copy)]
struct Holder<'a> {
    /// Whether an ancestor avoids breaks inside.
    avoid: bool,
    /// The enclosing named page.
    page: Option<&'a Arc<str>>,
    /// Its `orphans` / `widows`.
    lines: (u32, u32),
    /// Whether the siblings are the content's top level (no box holds them).
    top_level: bool,
    /// Whether a class C break sits before its block-end edge (a box, not an anonymous
    /// wrapper such as the initial containing block).
    class_c: bool,
}

struct Collector<'a> {
    info: &'a dyn BreakInfo,
    kind: Fragmentainer,
    out: Vec<BreakPoint>,
}

impl Collector<'_> {
    fn push(&mut self, y: f32, forced: Option<Forced>, penalty: u8, page: Option<Arc<str>>) {
        self.out.push(BreakPoint {
            y,
            forced,
            penalty,
            page,
            leading: false,
        });
    }

    /// The break points among `items` (block offsets from `y`) inside `holder`, and inside
    /// them.
    fn siblings(&mut self, items: Vec<(Point, &Arc<Fragment>)>, y: f32, holder: &Holder<'_>) {
        let Holder {
            avoid,
            page,
            lines,
            top_level,
            class_c,
        } = *holder;
        let rows = rows_of(items, y, self.info);
        let line_count = rows
            .iter()
            .filter(|row| matches!(row.items[0].1.kind, FragmentKind::Line { .. }))
            .count();
        let mut line_index = 0;
        let mut previous_page = page.cloned();
        for (index, row) in rows.iter().enumerate() {
            let mut forced = None;
            let mut avoided = avoid;
            let mut margin: f32 = 0.0;
            let row_page = row
                .items
                .iter()
                .find_map(|(_, _, b)| b.page.clone())
                .or_else(|| page.cloned());
            for (_, fragment, breaks) in &row.items {
                let (f, a) = between(breaks.before, self.kind);
                forced = forced.or(f);
                avoided |= a;
                margin = margin.max(fragment.margin.top);
            }
            if index > 0 {
                for (_, _, breaks) in &rows[index - 1].items {
                    let (f, a) = between(breaks.after, self.kind);
                    forced = forced.or(f);
                    avoided |= a;
                }
                if self.kind == Fragmentainer::Page && row_page != previous_page {
                    forced = forced.or(Some(Forced::Next));
                }
            }
            let is_line = matches!(row.items[0].1.kind, FragmentKind::Line { .. });
            let penalty = if avoided {
                penalty::AVOID
            } else if is_line
                && line_index > 0
                && (line_index < lines.0 as usize || line_count - line_index < lines.1 as usize)
            {
                penalty::LINES
            } else {
                penalty::NONE
            };
            // A forced break keeps the next box's margin (§5.2); others truncate it.
            let at = if forced.is_some() {
                row.top - margin.max(0.0)
            } else {
                row.top
            };
            // The break before a box's first row is the one at the box's own edge (a forced
            // one propagates to it).
            if index > 0 {
                self.push(at, forced, penalty, row_page.clone());
            } else if top_level || forced.is_some() {
                self.push(at, forced, penalty::NONE, row_page.clone());
                if let Some(last) = self.out.last_mut() {
                    last.leading = true;
                }
            }
            if is_line {
                line_index += 1;
            }
            for (offset, fragment, breaks) in &row.items {
                self.inside(fragment, y + offset.y, avoid, row_page.as_ref(), breaks);
            }
            previous_page = row_page;
        }
        // A class C break before the holder's block-end edge (not for anonymous wrappers such
        // as the initial containing block, whose size is not their content's).
        if class_c && let Some(last) = rows.last() {
            self.push(
                last.bottom,
                None,
                if avoid {
                    penalty::AVOID
                } else {
                    penalty::CLASS_C
                },
                previous_page,
            );
        }
    }

    /// The break points inside `fragment` at block offset `y`.
    fn inside(
        &mut self,
        fragment: &Fragment,
        y: f32,
        avoid: bool,
        page: Option<&Arc<str>>,
        breaks: &BoxBreaks,
    ) {
        if !breakable(fragment, self.info) || fragment.children.is_empty() {
            return;
        }
        let avoid = avoid || avoids_inside(breaks.inside, self.kind);
        let kids: Vec<_> = children(fragment).collect();
        self.siblings(
            kids,
            y,
            &Holder {
                avoid,
                page,
                lines: (breaks.orphans.max(1), breaks.widows.max(1)),
                top_level: false,
                class_c: fragment.box_id.is_some(),
            },
        );
    }
}

/// The break opportunities among `items` (fragments at block offsets) and inside them.
///
/// Sorted, for fragmentainers of `kind`. Points at one offset merge: forced wins, the
/// highest penalty stays, and the innermost named page.
#[must_use]
pub fn break_points(
    items: &[(Point, Arc<Fragment>)],
    info: &dyn BreakInfo,
    kind: Fragmentainer,
) -> Vec<BreakPoint> {
    let mut collector = Collector {
        info,
        kind,
        out: Vec::new(),
    };
    collector.siblings(
        items.iter().map(|(p, f)| (*p, f)).collect(),
        0.0,
        &Holder {
            avoid: false,
            page: None,
            lines: (1, 1),
            top_level: true,
            class_c: false,
        },
    );
    let mut points = collector.out;
    points.sort_by(|a, b| a.y.total_cmp(&b.y));
    let mut merged: Vec<BreakPoint> = Vec::with_capacity(points.len());
    for point in points {
        match merged.last_mut() {
            Some(last) if (last.y - point.y).abs() < EPSILON => {
                last.forced = last.forced.or(point.forced);
                last.leading &= point.leading;
                last.penalty = last.penalty.max(point.penalty);
                if point.page.is_some() {
                    last.page = point.page;
                }
            }
            _ => merged.push(point),
        }
    }
    merged
}

/// The block-end edge of `items`, overflow and bottom margins included. Anonymous wrappers
/// (the initial containing block, layers) count by their contents, not their size.
#[must_use]
pub fn content_end(items: &[(Point, Arc<Fragment>)]) -> f32 {
    fn extent(f: &Fragment, y: f32) -> f32 {
        if f.node.is_none() && f.box_id.is_none() && !f.children.is_empty() {
            return children(f)
                .map(|(offset, child)| extent(child, y + offset.y))
                .fold(y, f32::max);
        }
        (y + f.size.height + f.margin.bottom.max(0.0)).max(y + f.overflow.bottom())
    }
    items
        .iter()
        .map(|(origin, f)| extent(f, origin.y))
        .fold(0.0, f32::max)
}

/// The space that boxes straddling `y` take on either side of a break there: cloned
/// decorations and repeated table footers (before the break), and cloned decorations and
/// repeated table headers (after it).
#[must_use]
pub fn break_extra(items: &[(Point, Arc<Fragment>)], info: &dyn BreakInfo, y: f32) -> (f32, f32) {
    fn visit(f: &Fragment, top: f32, y: f32, info: &dyn BreakInfo, out: &mut (f32, f32)) {
        let bottom = top + f.size.height;
        if !breakable(f, info) || top >= y - EPSILON || bottom <= y + EPSILON {
            return;
        }
        if box_breaks(info, f).clone {
            out.0 += f.border.bottom + f.padding.bottom;
            out.1 += f.border.top + f.padding.top;
        }
        for (offset, child) in children(f) {
            let child_top = top + offset.y;
            match box_breaks(info, child).table_part {
                TablePart::Header if child_top + child.size.height <= y + EPSILON => {
                    out.1 += child.size.height;
                }
                TablePart::Footer if child_top >= y - EPSILON => out.0 += child.size.height,
                _ => visit(child, child_top, y, info, out),
            }
        }
    }
    let mut out = (0.0, 0.0);
    for (origin, fragment) in items {
        visit(fragment, origin.y, y, info, &mut out);
    }
    out
}

/// Whether a monolithic fragment among `items` straddles `y` (so content cannot be sliced
/// there).
fn monolithic_at(items: &[(Point, Arc<Fragment>)], info: &dyn BreakInfo, y: f32) -> bool {
    fn visit(f: &Fragment, top: f32, y: f32, info: &dyn BreakInfo) -> bool {
        let bottom = top + f.size.height;
        if top >= y - EPSILON || bottom <= y + EPSILON {
            return false;
        }
        if !breakable(f, info) {
            return true;
        }
        children(f).any(|(offset, child)| visit(child, top + offset.y, y, info))
    }
    items.iter().any(|(origin, f)| visit(f, origin.y, y, info))
}

/// Content to fragment: fragments at block offsets, where their styles come from, their
/// break points and where they end.
#[derive(Clone, Copy)]
pub struct Content<'a> {
    /// The fragments.
    pub items: &'a [(Point, Arc<Fragment>)],
    /// Their boxes' styles.
    pub info: &'a dyn BreakInfo,
    /// Their break points ([`break_points`]).
    pub points: &'a [BreakPoint],
    /// Where they end ([`content_end`]).
    pub end: f32,
}

/// One fragmentainer's place in the content.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Window {
    /// Where its content starts.
    pub from: f32,
    /// Space its start takes before content (cloned decorations, repeated table headers of
    /// boxes continuing into it: [`break_extra`]'s second value).
    pub lead: f32,
    /// Its block size.
    pub height: f32,
    /// Whether it is the first fragmentainer.
    pub first: bool,
}

/// Where the fragmentainer `window` ends in `content`.
///
/// Returns the break that ends it (`None` when the rest of the content fits). Breaks that
/// fit are preferred by penalty;
/// when none fits, the content is sliced at the fragmentainer's end if nothing monolithic
/// is there, and otherwise overflows to the next break point.
#[must_use]
pub fn next_break(content: &Content<'_>, window: Window) -> Option<BreakPoint> {
    let Content {
        items,
        info,
        points,
        end,
    } = *content;
    let Window {
        from,
        lead,
        height,
        first,
    } = window;
    // A forced break between siblings at the very start of the content still breaks (the
    // first fragmentainer stays empty, §4.1); one at a box's leading edge there does not.
    if first
        && let Some(forced) = points
            .iter()
            .find(|p| (p.y - from).abs() < EPSILON && p.forced.is_some() && !p.leading)
    {
        return Some(forced.clone());
    }
    let limit = height - lead;
    let extra = |y: f32| break_extra(items, info, y).0;
    let candidates = || {
        points
            .iter()
            .filter(move |p| p.y > from + EPSILON && p.y < end - EPSILON)
    };
    let fits = |p: &BreakPoint| p.y - from + extra(p.y) <= limit + EPSILON;
    if let Some(forced) = candidates().find(|p| p.forced.is_some())
        && fits(forced)
    {
        return Some(forced.clone());
    }
    if end - from <= limit + EPSILON {
        return None;
    }
    let mut best: Option<&BreakPoint> = None;
    for point in candidates() {
        if point.y - from > limit + EPSILON {
            break;
        }
        if point.forced.is_some() || !fits(point) {
            continue;
        }
        if best.is_none_or(|b| point.penalty <= b.penalty) {
            best = Some(point);
        }
    }
    if let Some(best) = best {
        return Some(best.clone());
    }
    // Nothing fits: slice the content at the fragmentainer's end when it may break there.
    let mut at = from + limit;
    for _ in 0..4 {
        at = from + limit - extra(at);
    }
    if at > from + EPSILON && at < end - EPSILON && !monolithic_at(items, info, at) {
        return Some(BreakPoint {
            y: at,
            forced: None,
            penalty: penalty::NONE,
            page: None,
            leading: false,
        });
    }
    // Otherwise the content at the start overflows whole.
    candidates().next().cloned()
}

/// Splits content from `start` to `end` into fragmentainers of one block size `height` at
/// `points` (see [`next_break`]). Returns one slice per fragmentainer used (at least one).
#[must_use]
pub fn plan(
    items: &[(Point, Arc<Fragment>)],
    info: &dyn BreakInfo,
    points: &[BreakPoint],
    end: f32,
    height: f32,
) -> Vec<Slice> {
    let mut slices = Vec::new();
    let mut from = 0.0;
    loop {
        let lead = if slices.is_empty() {
            0.0
        } else {
            break_extra(items, info, from).1
        };
        let content = Content {
            items,
            info,
            points,
            end,
        };
        let next = next_break(
            &content,
            Window {
                from,
                lead,
                height,
                first: slices.is_empty(),
            },
        );
        let to = next.as_ref().map_or(end, |p| p.y);
        slices.push(Slice {
            start: from,
            end: to.max(from),
        });
        if next.is_none() {
            return slices;
        }
        from = to;
    }
}

/// The content of `items` that one fragmentainer holds, positioned from its start.
#[must_use]
pub fn cut(
    items: &[(Point, Arc<Fragment>)],
    info: &dyn BreakInfo,
    slice: &Slice,
) -> Vec<(Point, Arc<Fragment>)> {
    let pieces: Vec<_> = items
        .iter()
        .filter_map(|(origin, fragment)| piece(fragment, *origin, slice, info))
        .collect();
    let (below, _) = shifts(&pieces);
    pieces
        .into_iter()
        .zip(below)
        .map(|((at, piece, _), below)| (Point::new(at.x, at.y - slice.start + below), piece))
        .collect()
}

/// How far each of `pieces` (at their positions in the content) moves down for the pieces
/// above it that grew (cloned decorations, repeated table parts): the growth of every piece
/// ending at or above its top, so siblings beside a grown piece (in a flex line or grid row)
/// stay where they are. Also the largest total, for the container's height.
fn shifts(pieces: &[(Point, Arc<Fragment>, f32)]) -> (Vec<f32>, f32) {
    let grown: Vec<(usize, f32, f32)> = pieces
        .iter()
        .enumerate()
        .filter(|(_, (_, _, grew))| *grew > 0.0)
        .map(|(index, (at, piece, grew))| (index, at.y + piece.size.height - grew, *grew))
        .collect();
    if grown.is_empty() {
        return (vec![0.0; pieces.len()], 0.0);
    }
    let below: Vec<f32> = pieces
        .iter()
        .enumerate()
        .map(|(index, (at, _, _))| {
            grown
                .iter()
                .filter(|(other, end, _)| *other != index && *end <= at.y + EPSILON)
                .map(|(_, _, grew)| grew)
                .sum()
        })
        .collect();
    let total = pieces
        .iter()
        .zip(&below)
        .map(|((_, _, grew), below)| below + grew)
        .fold(0.0, f32::max);
    (below, total)
}

/// The part of `fragment` at `origin` inside `slice`, at its position in the content, and how
/// much taller than its range it grew (cloned decorations, repeated table parts).
fn piece(
    fragment: &Arc<Fragment>,
    origin: Point,
    slice: &Slice,
    info: &dyn BreakInfo,
) -> Option<(Point, Arc<Fragment>, f32)> {
    let top = origin.y;
    let bottom = top + fragment.size.height;
    let reach_top = top + fragment.overflow.y.min(0.0);
    let reach_bottom = top + fragment.overflow.bottom().max(fragment.size.height);
    let starts_here = top >= slice.start - EPSILON && top < slice.end - EPSILON;
    if starts_here && reach_bottom <= slice.end + EPSILON && reach_top >= slice.start - EPSILON {
        return Some((origin, Arc::clone(fragment), 0.0));
    }
    if !breakable(fragment, info) {
        // Monolithic: whole, in the fragmentainer that holds its start.
        return starts_here.then(|| (origin, Arc::clone(fragment), 0.0));
    }
    if reach_bottom <= slice.start + EPSILON || reach_top >= slice.end - EPSILON {
        return None;
    }
    let breaks = box_breaks(info, fragment);
    let piece_top = top.clamp(slice.start, slice.end);
    let piece_bottom = bottom.clamp(piece_top, slice.end);
    let cut_top = top < slice.start - EPSILON;
    let cut_bottom = bottom > slice.end + EPSILON;
    let mut out = Fragment::clone(fragment);
    // Cloned decorations stay on cut edges (and take space); sliced ones go.
    let (lead, trail) = if breaks.clone {
        (
            if cut_top {
                fragment.border.top + fragment.padding.top
            } else {
                0.0
            },
            if cut_bottom {
                fragment.border.bottom + fragment.padding.bottom
            } else {
                0.0
            },
        )
    } else {
        out.border = trim(fragment.border, cut_top, cut_bottom);
        out.padding = trim(fragment.padding, cut_top, cut_bottom);
        (0.0, 0.0)
    };
    if cut_top {
        out.margin.top = 0.0;
    }
    if cut_bottom {
        out.margin.bottom = 0.0;
    }
    let part = |wanted: TablePart, here: &dyn Fn(f32, f32) -> bool| {
        children(fragment).find_map(|(offset, child)| {
            let child_top = top + offset.y;
            (box_breaks(info, child).table_part == wanted
                && here(child_top, child_top + child.size.height))
            .then(|| (offset.x, Arc::clone(child)))
        })
    };
    let mut placed = Vec::new();
    let mut shift = lead;
    // A table cut at its top repeats its header; one cut at its bottom, its footer.
    if cut_top
        && let Some((x, header)) = part(TablePart::Header, &|_, b| b <= slice.start + EPSILON)
    {
        shift += header.size.height;
        placed.push(Child {
            offset: Point::new(x, lead),
            fragment: header,
        });
    }
    let pieces: Vec<_> = children(fragment)
        .filter_map(|(offset, child)| {
            piece(child, Point::new(offset.x, top + offset.y), slice, info)
        })
        .collect();
    let grown = shifts(&pieces);
    for ((at, child, _), below) in pieces.into_iter().zip(&grown.0) {
        placed.push(Child {
            offset: Point::new(at.x, at.y - piece_top + shift + below),
            fragment: child,
        });
    }
    let mut height = piece_bottom - piece_top + shift + grown.1;
    if cut_bottom
        && let Some((x, footer)) = part(TablePart::Footer, &|t, _| t >= slice.end - EPSILON)
    {
        placed.push(Child {
            offset: Point::new(x, height),
            fragment: Arc::clone(&footer),
        });
        height += footer.size.height;
    }
    height += trail;
    out.children = placed;
    out.size.height = height;
    out.compute_overflow();
    let grew = height - (piece_bottom - piece_top);
    Some((Point::new(origin.x, piece_top), Arc::new(out), grew))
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

impl BreakInfo for crate::boxtree::BoxTree {
    fn breaks(&self, id: BoxId) -> BoxBreaks {
        let b = self.get(id);
        let style = &b.style;
        let reset = &style.reset;
        let lines = |v: i32| u32::try_from(v.max(1)).unwrap_or(1);
        BoxBreaks {
            before: reset.break_before,
            after: reset.break_after,
            inside: reset.break_inside,
            clone: reset.box_decoration_break
                == bmux_css::properties::keywords::BoxDecorationBreak::Clone,
            orphans: lines(style.inherited.orphans),
            widows: lines(style.inherited.widows),
            page: reset.page.0.clone(),
            table_part: match b.kind {
                crate::boxtree::BoxKind::RowGroup(crate::boxtree::RowGroupKind::Header) => {
                    TablePart::Header
                }
                crate::boxtree::BoxKind::RowGroup(crate::boxtree::RowGroupKind::Footer) => {
                    TablePart::Footer
                }
                _ => TablePart::None,
            },
            monolithic: matches!(b.kind, crate::boxtree::BoxKind::Replaced(_))
                || style.is_scroll_container(),
        }
    }
}

/// A place in content that survives laying it out again at another inline size: the text
/// that starts a line there (its text node and offset), else the innermost box covering it
/// and how far into it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Anchor {
    /// A line starting with the text of `node` at byte `offset`.
    Text {
        /// The text node.
        node: crate::input::NodeKey,
        /// The byte offset in it.
        offset: usize,
    },
    /// A box, `offset_bits` (CSS px, as bits) past its start.
    Box {
        /// The box (its node).
        node: crate::input::NodeKey,
        /// How far past its start.
        offset_bits: u32,
    },
}

/// The first text fragment in a line, with its node and source offset.
fn line_text(line: &Fragment) -> Option<Anchor> {
    for child in &line.children {
        let f = &child.fragment;
        if let (FragmentKind::Text(text), Some(node)) = (&f.kind, f.node) {
            return Some(Anchor::Text {
                node,
                offset: text.source_range.start,
            });
        }
        if let Some(found) = line_text(f) {
            return Some(found);
        }
    }
    None
}

/// The [`Anchor`] of block offset `y` in `items`.
#[must_use]
pub fn anchor_at(items: &[(Point, Arc<Fragment>)], y: f32) -> Option<Anchor> {
    fn visit(f: &Fragment, top: f32, y: f32) -> Option<Anchor> {
        // Overflowing content counts (the initial containing block is one page tall).
        let bottom = top + f.size.height.max(f.overflow.bottom());
        if y < top - EPSILON || y >= bottom - EPSILON {
            return None;
        }
        for (offset, child) in children(f) {
            let child_top = top + offset.y;
            if matches!(child.kind, FragmentKind::Line { .. }) {
                if (child_top - y).abs() < EPSILON
                    && let Some(found) = line_text(child)
                {
                    return Some(found);
                }
                continue;
            }
            if !in_flow(child) {
                continue;
            }
            if let Some(found) = visit(child, child_top, y) {
                return Some(found);
            }
        }
        f.node.map(|node| Anchor::Box {
            node,
            offset_bits: (y - top).max(0.0).to_bits(),
        })
    }
    items.iter().find_map(|(origin, f)| visit(f, origin.y, y))
}

/// Where `anchor` is in `items` (the same content laid out again), if it is there: the top
/// of the line holding its text, or its box's start plus the offset.
#[must_use]
pub fn locate(items: &[(Point, Arc<Fragment>)], anchor: &Anchor) -> Option<f32> {
    fn holds(f: &Fragment, node: crate::input::NodeKey, offset: usize) -> bool {
        match &f.kind {
            FragmentKind::Text(text) => {
                f.node == Some(node)
                    && text.source_range.start <= offset
                    && offset < text.source_range.end.max(text.source_range.start + 1)
            }
            _ => f.children.iter().any(|c| holds(&c.fragment, node, offset)),
        }
    }
    fn visit(f: &Fragment, top: f32, anchor: &Anchor) -> Option<f32> {
        match anchor {
            Anchor::Text { node, offset } if matches!(f.kind, FragmentKind::Line { .. }) => {
                return holds(f, *node, *offset).then_some(top);
            }
            Anchor::Box { node, offset_bits }
                if f.node == Some(*node) && matches!(f.kind, FragmentKind::Box) =>
            {
                return Some(top + f32::from_bits(*offset_bits).min(f.size.height));
            }
            _ => {}
        }
        children(f).find_map(|(offset, child)| visit(child, top + offset.y, anchor))
    }
    items
        .iter()
        .find_map(|(origin, f)| visit(f, origin.y, anchor))
}
