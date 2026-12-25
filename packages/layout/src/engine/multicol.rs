//! Multi-column layout (CSS Multi-column Layout 1): column count and width resolution (§3),
//! balanced and sequential column filling (§7), `column-span: all` spanners (§6) and column
//! rule geometry (§4).
//!
//! Content is laid out once in a column-wide formatting context, then fragmented over the
//! columns (`crate::fragmentation`): columns break between line boxes and block-level boxes
//! at any depth, slicing the boxes that straddle a break; monolithic content taller than a
//! column overflows it.
//!
//! Spanners split the content into column sets. A spanner, a child of the container or
//! deeper in its formatting context ([`spans_columns`]), ends the column content where it
//! sits (its flow hoists it to the container), and the content is cut there into the sets
//! before and after it. The content is one flow either way, with its children's records.

use std::cell::Cell;
use std::sync::Arc;

use bmux_css::properties::keywords::ColumnFill;
use bmux_css::properties::values::Gap;

use super::block::{Bfc, FlowCb, FlowOut, layout_flow_children, layout_spanner};
use super::{Engine, Hoisted, inline};
use crate::boxtree::{BoxId, BoxKind, BoxTree};
use crate::fragment::Fragment;
use crate::fragmentation::{self, PlanBudget};
use crate::geom::{Point, Rect};
use crate::style::{StyleExt, resolve_lp};

const EPSILON: f32 = 0.01;

/// The content of a multi-column container, positioned in its content box.
pub struct MulticolOut {
    pub inner: FlowOut,
    /// The content height.
    pub end: f32,
    /// Column rule rectangles in content-box coordinates.
    pub rules: Vec<Rect>,
}

/// The used column count and width (§3.4) for an available width `u` and gap `gap`.
#[must_use]
pub fn column_geometry(count: Option<u32>, width: Option<f32>, u: f32, gap: f32) -> (usize, f32) {
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    // Column counts are small.
    let fit = |w: f32| ((u + gap) / (w + gap)).floor().max(1.0) as usize;
    let n = match (count, width) {
        (Some(n), None) => n.max(1) as usize,
        (None, Some(w)) => fit(w.max(0.0)),
        (Some(n), Some(w)) => (n.max(1) as usize).min(fit(w.max(0.0))),
        (None, None) => 1,
    };
    #[allow(clippy::cast_precision_loss)]
    // Column counts are small.
    let w = ((u + gap) / n as f32 - gap).max(0.0);
    (n, w)
}

/// Whether in-flow block-level box `id` (with `column-span: all`) spans the columns of a
/// multi-column container (§6.1): the nearest formatting context root above it is a
/// multi-column container, reached through block containers of that container's
/// formatting context (or it is the container's child).
#[must_use]
pub fn spans_columns(tree: &BoxTree, id: BoxId) -> bool {
    let mut at = tree.get(id).parent;
    while let Some(parent) = at {
        let b = tree.get(parent);
        if !matches!(b.kind, BoxKind::Block) || b.orthogonal.is_some() {
            return false;
        }
        if b.establishes_independent_context() {
            return super::is_multicol(tree, parent);
        }
        at = b.parent;
    }
    false
}

/// The geometry and filling of a container's columns.
struct Columns {
    count: usize,
    width: f32,
    gap: f32,
    /// The container's content-box width.
    content_width: f32,
    rtl: bool,
    rule: f32,
    fill: ColumnFill,
    /// The content height when definite.
    fill_height: Option<f32>,
    /// The `max-height` (content box), when it has one.
    max_height: Option<f32>,
}

impl Columns {
    /// The x offset of column `c` in the content box.
    #[allow(clippy::cast_precision_loss)]
    // Column counts are small.
    fn x(&self, c: usize) -> f32 {
        let stride = self.width + self.gap;
        if self.rtl {
            (c as f32).mul_add(-stride, self.content_width - self.width)
        } else {
            c as f32 * stride
        }
    }
}

/// One column set filled with its content, positioned from the set's top.
struct ColumnSet {
    children: Vec<(Point, Arc<Fragment>)>,
    hoisted: Vec<Hoisted>,
    rules: Vec<Rect>,
    height: f32,
}

/// The column content of a set, unbroken, ready to keep (see `fragmentation::ColumnFlow`).
struct SetFlow {
    items: Vec<(Point, Arc<Fragment>)>,
    points: Vec<fragmentation::BreakPoint>,
    end: f32,
    index: fragmentation::FlowIndex,
}

/// The steps ([`fragmentation::PlanMemo`]) a container may take to plan the containers nested
/// in it, whatever else the page holds.
const FREE_STEPS: usize = 16 * 1024;
/// The steps the containers of a page that take more may take together: each one's share is
/// the same, so what one gets does not depend on what was laid out before it.
pub const PAGE_STEPS: usize = 8 * 1024 * 1024;
/// The steps a container may take for every fragment of its content, however many containers
/// the page has.
pub const FRAGMENT_STEPS: usize = 400;

/// What a container may take of the page's steps ([`PAGE_STEPS`]), found when it needs more
/// than [`FREE_STEPS`]. The work of a whole layout is then at most a few times
/// `PAGE_STEPS`, or `FREE_STEPS` for each container holding others, or `FRAGMENT_STEPS` for
/// each fragment and level it is nested, whichever is most.
struct PlanShare {
    /// The share, when it was needed: `Some(0)` leaves nested containers as laid out.
    known: Cell<Option<usize>>,
}

impl PlanShare {
    /// What a container starts with.
    fn budget(&self) -> PlanBudget {
        if self.known.get() == Some(0) {
            return PlanBudget::SPENT;
        }
        PlanBudget {
            most: FREE_STEPS,
            ..PlanBudget::NONE
        }
    }

    /// The most steps for a container that made `before` ahead of fragmenting `items`.
    fn most(&self, tree: &BoxTree, before: usize, items: &[(Point, Arc<Fragment>)]) -> usize {
        let share = self
            .known
            .get()
            .unwrap_or_else(|| plan_share(&holding_columns(tree)));
        self.known.set(Some(share));
        share.max(before + FRAGMENT_STEPS * fragmentation::fragment_count(items))
    }
}

/// The multi-column containers with others anywhere in them.
pub fn holding_columns(tree: &BoxTree) -> std::collections::BTreeSet<BoxId> {
    let mut holding = std::collections::BTreeSet::new();
    for index in 0..tree.len() {
        let id = BoxId(index.try_into().unwrap_or(u32::MAX));
        if !super::is_multicol(tree, id) {
            continue;
        }
        let mut at = tree.get(id).parent;
        while let Some(parent) = at {
            if super::is_multicol(tree, parent) {
                holding.insert(parent);
                break;
            }
            at = tree.get(parent).parent;
        }
    }
    holding
}

/// The share of [`PAGE_STEPS`] of each of the containers `holding` others.
pub fn plan_share(holding: &std::collections::BTreeSet<BoxId>) -> usize {
    (PAGE_STEPS / holding.len().max(1)).max(FREE_STEPS)
}

/// Fragments a column set's content `items` (laid out to `total`) over the columns, with the
/// static positions of the absolutely positioned boxes in it (`hoisted`) moved into the
/// columns holding them. `only`: it is the container's only column set (`column-fill: auto`
/// applies). The break points of boxes the last layout had too come from `memo`.
fn fill(
    cols: &Columns,
    (items, total): (Vec<(Point, Arc<Fragment>)>, f32),
    (info, share): (&super::Kept<'_>, &PlanShare),
    only: bool,
    hoisted: Vec<Hoisted>,
    memo: &mut fragmentation::Reuse<'_>,
) -> (ColumnSet, SetFlow) {
    let end = total.max(fragmentation::content_end(&items));
    let (points, index) = info
        .plans
        .apart(|| fragmentation::analyze(&items, info, fragmentation::Fragmentainer::Column, memo));
    let content = fragmentation::Content {
        items: &items,
        info,
        points: &points,
        end,
        index: &index,
    };
    // Columns are no taller than the container's height, or its `max-height` (the rest
    // overflows into more columns).
    let cap = cols.max_height.unwrap_or(f32::INFINITY);
    let limit = || match (cols.fill, cols.fill_height) {
        (ColumnFill::Auto, Some(h)) if only => h,
        (ColumnFill::Auto, None) if only && cols.max_height.is_some() => cap,
        _ if cols.count <= 1 => cap,
        _ => fragmentation::balanced(&content, &fragmentation::Resume::default(), cols.count, cap),
    };
    let (slices, pieces) = info.plans.settled(
        |before| share.most(info.tree, before, &items),
        || {
            let slices = fragmentation::plan(&content, limit());
            let pieces: Vec<_> = slices
                .iter()
                .map(|slice| fragmentation::cut(&items, info, slice))
                .collect();
            (slices, pieces)
        },
    );
    let height = if items.is_empty() {
        total
    } else {
        slices
            .iter()
            .map(fragmentation::Slice::height)
            .fold(0.0, f32::max)
    };
    let mut children = Vec::new();
    for (column, pieces) in pieces.into_iter().enumerate() {
        let offset = Point::new(cols.x(column), 0.0);
        children.extend(
            pieces
                .into_iter()
                .map(|(origin, fragment)| (origin + offset, fragment)),
        );
    }
    // A static position goes to the column whose slice holds it.
    let hoisted = hoisted
        .into_iter()
        .map(|mut h| {
            let y = h.static_pos.y;
            let column = slices
                .partition_point(|slice| slice.start <= y + EPSILON)
                .saturating_sub(1);
            if let Some(slice) = slices.get(column) {
                h.static_pos = Point::new(
                    h.static_pos.x + cols.x(column),
                    y.max(slice.origin) - slice.origin,
                );
            }
            h
        })
        .collect();
    let mut rules = Vec::new();
    let used = slices.len().max(1);
    if cols.rule > 0.0 && used > 1 {
        for c in 0..used - 1 {
            let left_edge = if cols.rtl {
                cols.x(c + 1) + cols.width
            } else {
                cols.x(c) + cols.width
            };
            rules.push(Rect::new(
                left_edge + (cols.gap - cols.rule) / 2.0,
                0.0,
                cols.rule,
                height,
            ));
        }
    }
    (
        ColumnSet {
            children,
            hoisted,
            rules,
            height,
        },
        SetFlow {
            items,
            points,
            end,
            index,
        },
    )
}

/// Lays out the content of the multi-column container `id` in its content box `cb`.
/// `fill_height` is the content height when it is definite, `max_height` its `max-height`
/// (content box) when it has one.
#[allow(clippy::too_many_lines)]
// Segments, sets and spanners share the column geometry.
pub fn layout_multicol(
    e: &mut Engine<'_>,
    id: BoxId,
    cb: FlowCb,
    fill_height: Option<f32>,
    max_height: Option<f32>,
) -> MulticolOut {
    let tree = e.tree;
    let b = tree.get(id);
    let style = &b.style;
    let gap = match &style.reset.column_gap {
        Gap::Normal => style.inherited.font_size,
        Gap::LengthPercentage(lp) => resolve_lp(lp, Some(cb.width)).unwrap_or(0.0),
    };
    let (n, w) = column_geometry(
        style.reset.column_count,
        style.reset.column_width,
        cb.width,
        gap,
    );
    let cols = Columns {
        count: n,
        width: w,
        gap,
        content_width: cb.width,
        rtl: style.is_rtl(),
        rule: if style.reset.column_rule_style.is_none_or_hidden() {
            0.0
        } else {
            style.reset.column_rule_width
        },
        fill: style.reset.column_fill,
        fill_height,
        max_height,
    };
    let column_cb = FlowCb {
        x: 0.0,
        width: w,
        // Percentages of the block size resolve against the columns' (the container's height).
        height: fill_height,
        mode: cb.mode,
    };
    let span_cb = FlowCb {
        x: 0.0,
        width: cb.width,
        height: None,
        mode: cb.mode,
    };
    // Inside an outer fragmentation, keep the column sets' content and the spanners for it
    // (CSS Multi-column 1 §8): each set fills rows of columns per outer fragmentainer.
    let keep = e.fragmenting && cb.mode == super::Mode::Layout;
    let mut parts: Vec<fragmentation::ColumnPart> = Vec::new();
    let mut out = FlowOut::default();
    let mut rules = Vec::new();
    let mut top = 0.0;
    // The break points of the column content's boxes the last layout had too are reused.
    let old_breaks = std::mem::take(&mut e.cache[id.index()].breaks);
    let mut memo = fragmentation::Reuse::new(&old_breaks);
    let mut bfc = Bfc::default();
    let mut part = FlowOut::default();
    // Column content is fragmented: multi-column containers inside it keep their own
    // column content for this one's fragmentation.
    let outer = std::mem::replace(&mut e.fragmenting, true);
    // Columns are filled from the whole content: it never stops early.
    let progressive = std::mem::replace(&mut e.progressive, false);
    if b.inline_content {
        inline::layout_inline_content(e, id, &mut bfc, column_cb, &mut part);
    } else {
        // Flowed as a block container's children are, with their records (and groups)
        // kept in the container's cache, so a change lays out what changed and replays
        // the rest. Spanners, its children or deeper, are hoisted where they sit.
        layout_flow_children(e, id, &mut bfc, column_cb, &mut part);
    }
    e.progressive = progressive;
    e.fragmenting = outer;
    let total = bfc.commit().max(bfc.floats.bottom().unwrap_or(0.0));
    // Fragmentation cuts the content's top-level boxes: groups (of a wide container's
    // children) are looked through.
    let items = fragmentation::ungrouped(std::mem::take(&mut part.children));
    // Spanners end column sets where they sit; absolutely positioned boxes go to the set
    // they come in (the content's order, so one right before a spanner stays before it).
    let mut spanners = Vec::new();
    let mut abs: Vec<Vec<Hoisted>> = vec![Vec::new()];
    for h in std::mem::take(&mut part.hoisted) {
        if tree.get(h.id).style.is_absolutely_positioned() {
            abs[spanners.len()].push(h);
        } else {
            spanners.push(h);
            abs.push(Vec::new());
        }
    }
    let fragmenting = crate::probe::stage(crate::probe::Stage::Fragmentation);
    let share = PlanShare {
        known: Cell::new(e.plan_share),
    };
    let info = super::Kept {
        tree,
        cache: &*e.cache,
        plans: fragmentation::PlanMemo::new(share.budget()),
        lists: None,
    };
    let mut sets = Vec::with_capacity(spanners.len() + 1);
    // Where each set starts in the content.
    let mut froms = Vec::with_capacity(spanners.len() + 1);
    if spanners.is_empty() {
        froms.push(0.0);
        sets.push(fill(
            &cols,
            (items, total),
            (&info, &share),
            true,
            abs.pop().unwrap_or_default(),
            &mut memo,
        ));
    } else {
        let end = total.max(fragmentation::content_end(&items));
        let mut ranges = Vec::with_capacity(spanners.len() + 1);
        let mut from: f32 = 0.0;
        for to in spanners.iter().map(|s| s.static_pos.y).chain([end]) {
            let to = to.max(from);
            ranges.push((from, to));
            from = to;
        }
        let reaching = reaching_sets(&items, &ranges);
        for ((&(from, to), here), set_items) in ranges.iter().zip(abs).zip(reaching) {
            let set_items = if to > from + EPSILON {
                info.plans.settled(
                    |before| share.most(tree, before, &set_items),
                    || fragmentation::cut(&set_items, &info, &fragmentation::Slice::new(from, to)),
                )
            } else {
                Vec::new()
            };
            let here = here
                .into_iter()
                .map(|h| h.translated(Point::new(0.0, -from)))
                .collect();
            froms.push(from);
            sets.push(fill(
                &cols,
                (set_items, to - from),
                (&info, &share),
                false,
                here,
                &mut memo,
            ));
        }
    }
    e.stats.columns.add(info.plans.work());
    e.plan_share = share.known.get();
    drop(fragmenting);
    // Baselines stay in the first column of the set holding them; sets and spanners give
    // theirs in the content's order.
    let in_set = |y: f32| {
        let set = froms.partition_point(|&f| f <= y).saturating_sub(1);
        (set, y - froms[set])
    };
    let first_baseline = part.first_baseline.map(in_set);
    let last_baseline = part.last_baseline.map(in_set);
    for (index, (set, flow)) in sets.into_iter().enumerate() {
        if index > 0 {
            let child = spanners[index - 1].id;
            top += spanner(e, child, span_cb, top, &mut out, keep.then_some(&mut parts));
        }
        if let Some((_, y)) = first_baseline.filter(|&(s, _)| s == index)
            && out.first_baseline.is_none()
        {
            out.first_baseline = Some(top + y);
        }
        if let Some((_, y)) = last_baseline.filter(|&(s, _)| s == index) {
            out.last_baseline = Some(top + y);
        }
        let offset = Point::new(0.0, top);
        out.children
            .extend(set.children.into_iter().map(|(p, f)| (p + offset, f)));
        out.hoisted
            .extend(set.hoisted.into_iter().map(|h| h.translated(offset)));
        rules.extend(set.rules.into_iter().map(|r| r.translate(offset)));
        if keep && (set.height > EPSILON || !flow.items.is_empty()) {
            parts.push(fragmentation::ColumnPart::Set(Box::new(
                fragmentation::ColumnSet {
                    top,
                    height: set.height,
                    items: flow.items,
                    points: flow.points,
                    end: flow.end,
                    index: flow.index,
                    // A set before a spanner balances.
                    balance: true,
                },
            )));
        }
        top += set.height;
    }
    e.cache[id.index()].breaks = memo.finish();
    e.trash.breaks(old_breaks);
    if keep {
        // The last set balances as `column-fill` says when nothing follows it.
        if let Some(fragmentation::ColumnPart::Set(set)) = parts.last_mut() {
            set.balance = cols.fill != ColumnFill::Auto;
        }
        e.cache[id.index()].columns = Some(Arc::new(fragmentation::ColumnFlow {
            parts,
            count: n,
            width: w,
            gap,
            content_width: cb.width,
            rtl: cols.rtl,
            rule: cols.rule,
        }));
    }
    MulticolOut {
        inner: out,
        end: top,
        rules,
    }
}

/// The content items each column set (`ranges` of the content, in order) may take a piece
/// of: those whose box or overflow reaches into its range (an item reaching over a spanner
/// goes to every set it reaches), in content order. Cutting a set from these alone gives
/// what cutting it from all the items gives, at the cost of the items around it.
fn reaching_sets(
    items: &[(Point, Arc<Fragment>)],
    ranges: &[(f32, f32)],
) -> Vec<Vec<(Point, Arc<Fragment>)>> {
    let mut sets = vec![Vec::new(); ranges.len()];
    for (origin, fragment) in items {
        let top = origin.y + fragment.overflow.y.min(0.0) - EPSILON;
        let bottom = origin.y + fragment.overflow.bottom().max(fragment.size.height) + EPSILON;
        let first = ranges.partition_point(|&(_, to)| to < top);
        let last = ranges.partition_point(|&(from, _)| from <= bottom);
        for set in &mut sets[first..last.max(first)] {
            set.push((*origin, Arc::clone(fragment)));
        }
    }
    sets
}

/// Lays out spanner `child` across the columns at `top` into `out` (and, when kept, its
/// fragments into `parts`); its height.
fn spanner(
    e: &mut Engine<'_>,
    child: BoxId,
    span_cb: FlowCb,
    top: f32,
    out: &mut FlowOut,
    parts: Option<&mut Vec<fragmentation::ColumnPart>>,
) -> f32 {
    let mut bfc = Bfc::default();
    let mut part = FlowOut::default();
    layout_spanner(e, child, &mut bfc, span_cb, &mut part);
    let end = bfc.commit().max(bfc.floats.bottom().unwrap_or(0.0));
    if let Some(parts) = parts {
        parts.extend(part.children.iter().map(|(at, fragment)| {
            fragmentation::ColumnPart::Spanner(Point::new(at.x, at.y + top), Arc::clone(fragment))
        }));
    }
    merge(out, part, Point::new(0.0, top));
    end
}

fn merge(out: &mut FlowOut, part: FlowOut, offset: Point) {
    out.children
        .extend(part.children.into_iter().map(|(p, f)| (p + offset, f)));
    out.hoisted
        .extend(part.hoisted.into_iter().map(|h| h.translated(offset)));
    if out.first_baseline.is_none() {
        out.first_baseline = part.first_baseline.map(|v| v + offset.y);
    }
    if let Some(last) = part.last_baseline {
        out.last_baseline = Some(last + offset.y);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn column_geometry_follows_the_pseudo_algorithm() {
        assert_eq!(column_geometry(Some(3), None, 320.0, 10.0), (3, 100.0));
        assert_eq!(column_geometry(None, Some(150.0), 320.0, 10.0), (2, 155.0));
        assert_eq!(
            column_geometry(Some(5), Some(150.0), 320.0, 10.0),
            (2, 155.0)
        );
        assert_eq!(column_geometry(None, Some(100.0), 320.0, 10.0), (3, 100.0));
    }
}
