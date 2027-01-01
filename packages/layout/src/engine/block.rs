//! Block formatting contexts (CSS 2.1 §9.4.1, §10.3.3, §10.6.3, §8.3.1).
//!
//! In-flow block boxes that do not establish a new formatting context are laid out inside
//! their parent's [`Bfc`]: one state that tracks the committed block position, the margins
//! still collapsing, and the floats. Positions are recorded in the formatting context's
//! coordinates and converted to fragment-relative offsets when each box finishes.

use std::sync::Arc;

use bmux_css::properties::keywords::{Clear, ColumnSpan, TextAlign};
use bmux_css::properties::values::{AlignKeyword, Size as CssSize};

use super::float::{BfcSlot, FloatContext, Side, SlotQuery};
use super::inline;
use super::positioned;
use super::{Constraint, Engine, Hoisted, Input, Mode, Needs, Output};
use crate::boxtree::{BoxId, BoxKind, LayoutBox};
use crate::fragment::{Child, Fragment, FragmentFlags, FragmentKind};
use crate::geom::{AvailableSpace, Point, Sides, Size, clamp_opt};
use crate::style::StyleExt;

const EPSILON: f32 = 0.001;

/// A set of adjoining margins (CSS 2.1 §8.3.1): the largest positive and the most negative.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct CollapsedMargin {
    positive: f32,
    negative: f32,
}

impl CollapsedMargin {
    pub const ZERO: Self = Self {
        positive: 0.0,
        negative: 0.0,
    };

    pub fn adjoin(&mut self, margin: f32) {
        if margin > 0.0 {
            self.positive = self.positive.max(margin);
        } else {
            self.negative = self.negative.min(margin);
        }
    }

    pub fn adjoined(mut self, margin: f32) -> Self {
        self.adjoin(margin);
        self
    }

    pub fn solve(self) -> f32 {
        self.positive + self.negative
    }
}

/// The state of one block formatting context.
#[derive(Debug, Clone, Default)]
pub struct Bfc {
    /// Floats placed so far.
    pub floats: FloatContext,
    /// The committed block position (the end of the last content).
    pub pos: f32,
    /// Margins collapsing at `pos`, not yet applied.
    pub margin: CollapsedMargin,
    /// Border-top positions of open blocks whose top margin is still collapsing.
    slots: Vec<Option<f32>>,
    /// Floats were placed while the position was still provisional (inside blocks whose top
    /// margins are collapsing): a following formatting context root or cleared box fixes
    /// that position instead of collapsing its own margin through.
    adjoining_floats: bool,
}

impl Bfc {
    /// Applies the pending margins: content starts here.
    pub fn commit(&mut self) -> f32 {
        self.pos += self.margin.solve();
        self.margin = CollapsedMargin::ZERO;
        self.adjoining_floats = false;
        for slot in self.slots.iter_mut().rev() {
            if slot.is_some() {
                break;
            }
            *slot = Some(self.pos);
        }
        self.pos
    }

    /// The position content would start at if committed now.
    pub fn current(&self) -> f32 {
        self.pos + self.margin.solve()
    }

    /// Whether the current position is provisional.
    fn provisional(&self) -> bool {
        self.slots.iter().any(Option::is_none)
    }

    fn push_slot(&mut self) {
        self.slots.push(None);
    }

    fn pop_slot(&mut self) -> Option<f32> {
        self.slots.pop().flatten()
    }
}

/// The containing block of flow children, in formatting-context coordinates.
#[derive(Debug, Clone, Copy)]
pub struct FlowCb {
    /// Left edge of the content box.
    pub x: f32,
    /// Content box width.
    pub width: f32,
    /// Content box height when definite (the percentage basis for heights).
    pub height: Option<f32>,
    /// Layout or size only.
    pub mode: Mode,
}

/// Fragments and metadata collected while laying out flow children, in formatting-context
/// coordinates.
#[derive(Debug, Default)]
pub struct FlowOut {
    /// Child fragments with their border-box origins.
    pub children: Vec<(Point, Arc<Fragment>)>,
    /// Absolutely positioned descendants (static positions in context coordinates).
    pub hoisted: Vec<Hoisted>,
    /// The first baseline position.
    pub first_baseline: Option<f32>,
    /// The last baseline position.
    pub last_baseline: Option<f32>,
}

impl FlowOut {
    /// Moves all content down by `dy`.
    fn shift_y(&mut self, dy: f32) {
        for (point, _) in &mut self.children {
            point.y += dy;
        }
        for h in &mut self.hoisted {
            h.static_pos.y += dy;
        }
        self.first_baseline = self.first_baseline.map(|b| b + dy);
        self.last_baseline = self.last_baseline.map(|b| b + dy);
    }

    fn add_baselines(&mut self, origin_y: f32, first: Option<f32>, last: Option<f32>) {
        if self.first_baseline.is_none() {
            self.first_baseline = first.map(|b| origin_y + b);
        }
        if let Some(last) = last.or(first) {
            self.last_baseline = Some(origin_y + last);
        }
    }

    /// Converts the collected children to fragment children relative to `origin`.
    pub fn into_children(
        self,
        origin: Point,
    ) -> (Vec<Child>, Vec<Hoisted>, Option<f32>, Option<f32>) {
        let children = self
            .children
            .into_iter()
            .map(|(point, fragment)| Child {
                offset: point - origin,
                fragment,
            })
            .collect();
        let hoisted = self
            .hoisted
            .into_iter()
            .map(|h| h.translated(Point::new(-origin.x, -origin.y)))
            .collect();
        (
            children,
            hoisted,
            self.first_baseline.map(|b| b - origin.y),
            self.last_baseline.map(|b| b - origin.y),
        )
    }
}

/// `justify-self` of a block-level box in a block container (CSS Box Alignment 3 §6.1),
/// resolved against the parent's `justify-items`; `None` for `normal` / `stretch`.
fn block_justify(tree: &crate::boxtree::BoxTree, id: BoxId) -> Option<(AlignKeyword, bool)> {
    let b = tree.get(id);
    let parent = b.parent.map(|p| &tree.get(p).style);
    let own = b.style.reset.justify_self;
    let chosen = if own.keyword == AlignKeyword::Auto {
        parent.map_or(own, |p| p.reset.justify_items)
    } else {
        own
    };
    let parent_rtl = parent.map_or_else(|| b.style.is_rtl(), StyleExt::is_rtl);
    let flip = b.style.is_rtl() != parent_rtl;
    // Fractions are resolved later; map to start / end / center here.
    let keyword = match chosen.keyword {
        AlignKeyword::Auto
        | AlignKeyword::Normal
        | AlignKeyword::Stretch
        | AlignKeyword::Legacy
        | AlignKeyword::Baseline
        | AlignKeyword::LastBaseline
        | AlignKeyword::SpaceBetween
        | AlignKeyword::SpaceAround
        | AlignKeyword::SpaceEvenly => return None,
        AlignKeyword::Center | AlignKeyword::AnchorCenter => AlignKeyword::Center,
        AlignKeyword::End | AlignKeyword::FlexEnd => AlignKeyword::End,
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
        AlignKeyword::Left => {
            if parent_rtl {
                AlignKeyword::End
            } else {
                AlignKeyword::Start
            }
        }
        AlignKeyword::Right => {
            if parent_rtl {
                AlignKeyword::Start
            } else {
                AlignKeyword::End
            }
        }
        AlignKeyword::Start | AlignKeyword::FlexStart => AlignKeyword::Start,
    };
    Some((keyword, chosen.safe))
}

/// Used width and horizontal margins of an in-flow block-level box (CSS 2.1 §10.3.3, with
/// `justify-self` from CSS Box Alignment 3 and the legacy `-webkit-` `text-align` values).
/// Alignment offsets are folded into the returned margins.
#[allow(clippy::too_many_lines)]
// The CSS 2.1 width cases and the alignment cases share the margin state.
pub fn resolve_flow_width(
    e: &mut Engine<'_>,
    id: BoxId,
    cb_width: f32,
    cb_height: Option<f32>,
    available: f32,
    stretch: bool,
) -> (f32, f32, f32) {
    let tree = e.tree;
    let style = &tree.get(id).style;
    let margin = style.margin(Some(cb_width));
    let pb = style.padding_border(Some(cb_width)).horizontal();
    let input = Input::layout(
        Size::NONE,
        Size::new(Some(cb_width), cb_height),
        Size::new(
            AvailableSpace::Definite(available),
            AvailableSpace::MaxContent,
        ),
    );
    let own = e.own_sizes(id, &input);
    let ml0 = margin.left.unwrap_or(0.0);
    let mr0 = margin.right.unwrap_or(0.0);
    let justify = block_justify(tree, id);
    let (width, auto_width) = match own.preferred.width {
        Some(width) => (width, false),
        None if stretch
            && justify.is_none()
            && !matches!(style.reset.width, CssSize::FitContent(_)) =>
        {
            (available - ml0 - mr0, true)
        }
        None => (e.resolve_inline_size(id, &input, &own), false),
    };
    let clamped = clamp_opt(width, own.min.width, own.max.width).max(pb);
    let auto_width = auto_width && (clamped - width).abs() < EPSILON;
    let width = clamped;
    let rtl = tree
        .get(id)
        .parent
        .map_or_else(|| style.is_rtl(), |p| tree.get(p).style.is_rtl());
    if auto_width {
        return (width, ml0, mr0);
    }
    let free = available - width;
    if let Some((keyword, safe)) = justify
        && margin.left.is_some()
        && margin.right.is_some()
    {
        let space = free - ml0 - mr0;
        let keyword = if safe && space < 0.0 {
            AlignKeyword::Start
        } else {
            keyword
        };
        let offset = match keyword {
            AlignKeyword::Center => space / 2.0,
            AlignKeyword::End if !rtl => space,
            AlignKeyword::Start if rtl => space,
            _ => 0.0,
        };
        return (width, ml0 + offset, free - ml0 - offset);
    }
    let (ml, mr) = match (margin.left, margin.right) {
        (None, None) => {
            if free >= 0.0 {
                (free / 2.0, free / 2.0)
            } else if rtl {
                (free, 0.0)
            } else {
                (0.0, free)
            }
        }
        (None, Some(r)) => {
            let ml = free - r;
            if ml >= 0.0 || rtl {
                (ml, r)
            } else {
                (0.0, free)
            }
        }
        (Some(l), None) => {
            let mr = free - l;
            if mr >= 0.0 || !rtl {
                (l, mr)
            } else {
                (free, 0.0)
            }
        }
        (Some(l), Some(r)) => {
            // Legacy `-webkit-` alignment from the parent's `text-align`.
            let legacy = tree
                .get(id)
                .parent
                .map(|p| tree.get(p).style.inherited.text_align);
            let space = (free - l - r).max(0.0);
            let fraction = match legacy {
                Some(TextAlign::WebkitCenter) => 0.5,
                Some(TextAlign::WebkitRight) => 1.0,
                Some(TextAlign::WebkitLeft) => 0.0,
                _ => {
                    if rtl {
                        1.0
                    } else {
                        0.0
                    }
                }
            };
            let ml = if rtl && space <= 0.0 {
                free - r
            } else {
                space.mul_add(fraction, l)
            };
            (ml, free - ml)
        }
    };
    (width, ml, mr)
}

/// Resolved vertical sizes of a box: preferred, min and max border-box heights.
fn vertical_sizes(
    style: &impl StyleExt,
    cb: Size<Option<f32>>,
) -> (Option<f32>, Option<f32>, Option<f32>) {
    (
        style.preferred_size(cb).height,
        style.min_size(cb).height,
        style.max_size(cb).height,
    )
}

/// What one in-flow child (or one group of children) did to its parent's flow: the
/// fragments and hoisted boxes it added, its baselines and how it moved the formatting
/// context's position and pending margins, recorded at the position `pos` it started from.
///
/// Content that neither saw nor placed floats and started and ended outside any
/// provisional position (blocks whose top margins are still collapsing) lays out the same
/// wherever it starts, given the same pending margins: its record is replayed, moved by the
/// difference in starting position, instead of laying it out again.
#[derive(Debug)]
pub struct Flow {
    /// The formatting context position it started at.
    pub(super) pos: f32,
    /// The margins pending when it started.
    pub(super) margin_in: CollapsedMargin,
    /// What it added to the flow output, at `pos`.
    pub(super) entries: Entries,
    pub(super) hoisted: Vec<Hoisted>,
    pub(super) first_baseline: Option<f32>,
    pub(super) last_baseline: Option<f32>,
    /// The position and pending margins it left.
    pub(super) pos_out: f32,
    pub(super) margin_out: CollapsedMargin,
    /// The highest float ceiling it asked for, if it did.
    pub(super) ceiling: Option<f32>,
    /// The lowest position its float queries asked about.
    pub(super) probe: f32,
}

/// The fragments a [`Flow`] added: most often one (a child's own), kept without a vector.
#[derive(Debug)]
pub(super) enum Entries {
    One((Point, Arc<Fragment>)),
    Many(Vec<(Point, Arc<Fragment>)>),
}

impl Entries {
    fn new(entries: &[(Point, Arc<Fragment>)]) -> Self {
        match entries {
            [one] => Self::One(one.clone()),
            many => Self::Many(many.to_vec()),
        }
    }

    pub(super) fn as_slice(&self) -> &[(Point, Arc<Fragment>)] {
        match self {
            Self::One(one) => std::slice::from_ref(one),
            Self::Many(many) => many,
        }
    }
}

/// The [`Flow`] of one child, valid while the child's cache epoch stays the same.
#[derive(Debug)]
pub struct ChildFlow {
    pub(super) child: BoxId,
    /// The child's cache epoch when it was recorded.
    epoch: u32,
    /// Whether the child's size does not depend on the containing block's height (the
    /// record applies in a containing block of another height).
    height_free: bool,
    flow: Flow,
}

/// Whether a child's size depends on its containing block's height (percentage or
/// `stretch` heights).
pub(super) fn depends_on_height(b: &LayoutBox) -> bool {
    use bmux_css::properties::values::Size as CssSize;
    use bmux_css::values::length::ComputedLengthPercentage as Lp;
    let style = &b.style;
    // Lengths and keywords other than `stretch` take no percentage of the height: the
    // usual case, answered without resolving anything.
    let plain = |size: &CssSize<Lp>| match size {
        CssSize::Auto | CssSize::MinContent | CssSize::MaxContent | CssSize::FitContent(None) => {
            true
        }
        CssSize::LengthPercentage(lp) | CssSize::FitContent(Some(lp)) => lp.as_length().is_some(),
        CssSize::Stretch => false,
    };
    let r = &style.reset;
    if plain(&r.height) && plain(&r.min_height) && plain(&r.max_height) {
        return false;
    }
    let heights = |height: f32| {
        let cb = crate::geom::Size::new(Some(100.0), Some(height));
        (
            style.preferred_size(cb).height,
            style.min_size(cb).height,
            style.max_size(cb).height,
        )
    };
    matches!(
        style.reset.height,
        bmux_css::properties::values::Size::Stretch
    ) || heights(1000.0) != heights(2000.0)
}

/// The flow records of a block container's children, for the last few containing blocks
/// they were flowed in.
#[derive(Debug, Clone, Default)]
pub struct FlowRecords {
    records: Vec<(FlowKey, Vec<Arc<ChildFlow>>)>,
}

/// The containing block a container's children were flowed in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FlowKey {
    x: u32,
    width: u32,
    height: Option<u32>,
    mode: Mode,
}

impl FlowKey {
    /// Whether `other` differs from this key in the containing block's height alone.
    pub(super) fn same_but_height(&self, other: &Self) -> bool {
        self.x == other.x && self.width == other.width && self.mode == other.mode
    }

    pub(super) fn new(cb: FlowCb) -> Self {
        Self {
            x: cb.x.to_bits(),
            width: cb.width.to_bits(),
            height: cb.height.map(f32::to_bits),
            mode: cb.mode,
        }
    }
}

/// Containing blocks whose flow records a container keeps.
pub(super) const FLOW_RECORDS: usize = 8;

impl FlowRecords {
    fn get(&self, key: FlowKey) -> Option<&[Arc<ChildFlow>]> {
        self.records
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, records)| records.as_slice())
    }

    /// The records of the latest containing block differing from `key` in height alone.
    fn compatible(&self, key: FlowKey) -> Option<&[Arc<ChildFlow>]> {
        self.records
            .iter()
            .rev()
            .find(|(k, _)| k.same_but_height(&key))
            .map(|(_, records)| records.as_slice())
    }

    fn put(&mut self, key: FlowKey, records: Vec<Arc<ChildFlow>>, trash: &mut super::Trash) {
        if let Some(at) = self.records.iter().position(|(k, _)| *k == key) {
            trash.flows(self.records.remove(at).1);
        }
        if self.records.len() >= FLOW_RECORDS {
            trash.flows(self.records.remove(0).1);
        }
        self.records.push((key, records));
    }
}

/// Whether the formatting context is in a state flow records start and end in: no
/// provisional position and no floats adjoining the pending margins.
pub(super) fn settled(bfc: &Bfc) -> bool {
    !bfc.adjoining_floats && !bfc.provisional()
}

/// Replays a child's record at the current position, if it applies.
fn replay(e: &mut Engine<'_>, record: &ChildFlow, bfc: &mut Bfc, out: &mut FlowOut) -> bool {
    e.cache[record.child.index()].epoch == record.epoch && replay_flow(e, &record.flow, bfc, out)
}

/// Replays a record at the current position, if the formatting context's state lets it.
pub(super) fn replay_flow(
    e: &mut Engine<'_>,
    record: &Flow,
    bfc: &mut Bfc,
    out: &mut FlowOut,
) -> bool {
    let start = bfc.pos;
    let dy = start - record.pos;
    let applies =
        settled(bfc) && bfc.margin == record.margin_in && bfc.floats.clear_below(record.probe + dy);
    if !applies {
        return false;
    }
    e.stats.cache_hits += 1;
    let moved = |y: f32| if dy == 0.0 { y } else { y + dy };
    out.children.extend(
        record
            .entries
            .as_slice()
            .iter()
            .map(|(point, fragment)| (Point::new(point.x, moved(point.y)), Arc::clone(fragment))),
    );
    out.hoisted.extend(
        record
            .hoisted
            .iter()
            .map(|h| h.translated(Point::new(0.0, dy))),
    );
    if let Some(first) = record.first_baseline {
        if out.first_baseline.is_none() {
            out.first_baseline = Some(moved(first));
        }
        out.last_baseline = record.last_baseline.map(moved);
    }
    bfc.pos = moved(record.pos_out);
    bfc.margin = record.margin_out;
    if let Some(ceiling) = record.ceiling {
        bfc.floats.raise_ceiling(moved(ceiling));
    }
    if record.probe.is_finite() {
        bfc.floats.note(moved(record.probe));
    } else if record.probe < 0.0 {
        // It asked about every float (the lowest bottom).
        bfc.floats.note_every();
    }
    true
}

/// The state of a formatting context where a record starts, to make a [`Flow`] of what
/// happens next ([`Self::finish`]).
pub(super) struct FlowStart {
    pos: f32,
    margin: CollapsedMargin,
    settled: bool,
    floats: usize,
    outer_raised: f32,
    outer_probe: f32,
}

impl FlowStart {
    pub(super) fn new(bfc: &Bfc) -> Self {
        Self {
            pos: bfc.pos,
            margin: bfc.margin,
            settled: settled(bfc),
            floats: bfc.floats.len(),
            outer_raised: bfc.floats.start_raised(),
            outer_probe: bfc.floats.start_probe(),
        }
    }

    /// The position the record starts at.
    pub(super) const fn pos(&self) -> f32 {
        self.pos
    }

    /// The record of what `part` added since the start, when it can be replayed.
    pub(super) fn finish(self, bfc: &Bfc, part: &FlowOut) -> Option<Flow> {
        self.finish_from(bfc, part, (0, 0))
    }

    /// [`Self::finish`] for what `out` added past `from` (lengths of its children and
    /// hoisted boxes), its baselines being the part's own.
    fn finish_from(
        self,
        bfc: &Bfc,
        out: &FlowOut,
        (children, hoisted): (usize, usize),
    ) -> Option<Flow> {
        let probe = bfc.floats.end_probe(self.outer_probe);
        // The highest ceiling its lines asked for, even below the one it started under (a
        // replay elsewhere may start under a lower one).
        let raised = bfc.floats.end_raised(self.outer_raised);
        let recordable = self.settled
            && settled(bfc)
            && bfc.floats.len() == self.floats
            && bfc.floats.clear_below(probe);
        recordable.then(|| Flow {
            pos: self.pos,
            margin_in: self.margin,
            entries: Entries::new(&out.children[children..]),
            hoisted: out.hoisted[hoisted..].to_vec(),
            first_baseline: out.first_baseline,
            last_baseline: out.last_baseline,
            pos_out: bfc.pos,
            margin_out: bfc.margin,
            ceiling: raised.is_finite().then_some(raised),
            probe,
        })
    }
}

impl FlowOut {
    /// Appends what another output collected.
    pub(super) fn append(&mut self, part: &mut Self) {
        self.children.append(&mut part.children);
        self.hoisted.append(&mut part.hoisted);
        if let Some(first) = part.first_baseline {
            if self.first_baseline.is_none() {
                self.first_baseline = Some(first);
            }
            self.last_baseline = part.last_baseline;
        }
    }
}

/// Lays out one child and records what it did, when the record can be replayed.
fn flow_and_record(
    e: &mut Engine<'_>,
    child: BoxId,
    bfc: &mut Bfc,
    cb: FlowCb,
    out: &mut FlowOut,
) -> Option<Arc<ChildFlow>> {
    let start = FlowStart::new(bfc);
    // The child adds to `out` directly (no output of its own to allocate and append),
    // with `out`'s baselines set aside so the record takes the child's own.
    let from = (out.children.len(), out.hoisted.len());
    let baselines = (out.first_baseline.take(), out.last_baseline.take());
    let stopped = e.stopped;
    layout_flow_child(e, child, bfc, cb, out);
    // A child holding a flow that stopped early (progressive layout) is not recorded.
    let record = (e.stopped == stopped)
        .then(|| start.finish_from(bfc, out, from))
        .flatten()
        .map(|flow| {
            Arc::new(ChildFlow {
                child,
                epoch: e.cache[child.index()].epoch,
                height_free: !depends_on_height(e.tree.get(child)),
                flow,
            })
        });
    // As appending the child's own output would leave them.
    if out.first_baseline.is_some() {
        out.first_baseline = baselines.0.or(out.first_baseline);
    } else {
        (out.first_baseline, out.last_baseline) = baselines;
    }
    record
}

/// Lays out the children of a block container whose children are block-level.
///
/// Children are matched against the records of the last flow in the same containing
/// block: an unchanged child whose record applies is replayed (moved to where it starts
/// now) instead of laid out, so inserting or changing one child of a long container lays
/// out that child and copies the rest. Containers with many children lay them out in
/// groups (see [`super::groups`]).
pub fn layout_flow_children(
    e: &mut Engine<'_>,
    container: BoxId,
    bfc: &mut Bfc,
    cb: FlowCb,
    out: &mut FlowOut,
) {
    let tree = e.tree;
    let groups = e.config.flow_groups;
    if tree.get(container).children.len() >= groups.min_children {
        // A wide container flowed at a new width: its descendants' lines are broken on the
        // pool first, where there is one.
        let ahead = e.ahead;
        if let Some(parallel) = e.parallel
            && !ahead
            && !e.progressive
            && !e.cache[container.index()].groups.flowed(FlowKey::new(cb))
        {
            super::parallel::warm_lines(e, parallel, container, cb.width);
            e.ahead = true;
        }
        super::groups::layout_flow_groups(e, container, bfc, cb, out, groups.size.max(1));
        e.ahead = ahead;
        return;
    }
    let key = FlowKey::new(cb);
    let previous = std::mem::take(&mut e.cache[container.index()].flows);
    // Records of another height apply to the children that do not depend on it.
    let (old, exact) = previous.get(key).map_or_else(
        || (previous.compatible(key).unwrap_or(&[]), false),
        |old| (old, true),
    );
    let children = &tree.get(container).children;
    let ahead = e.ahead;
    if let Some(parallel) = e.parallel
        && !ahead
        && !e.progressive
        && old.is_empty()
    {
        super::parallel::warm_lines(e, parallel, container, cb.width);
        e.ahead = true;
    }
    let records = flow_children(e, children, (old, exact), bfc, cb, out);
    e.ahead = ahead;
    let mut kept = previous;
    kept.put(key, records, &mut e.trash);
    e.cache[container.index()].flows = kept;
}

/// Lays out `children` in order, replaying the records in `old` (in child order) that
/// still apply (with `exact` false, records made in a containing block of another height:
/// only those of children whose size does not depend on it). Returns the records of this
/// flow.
pub(super) fn flow_children(
    e: &mut Engine<'_>,
    children: &[BoxId],
    (old, exact): (&[Arc<ChildFlow>], bool),
    bfc: &mut Bfc,
    cb: FlowCb,
    out: &mut FlowOut,
) -> Vec<Arc<ChildFlow>> {
    let mut records = Vec::with_capacity(children.len());
    let mut cursor = 0;
    for &child in children {
        // Progressive layout: the root's flow stops past the stop position.
        if e.stops_at(bfc.pos) {
            break;
        }
        let candidate = old
            .get(cursor..)
            .and_then(|rest| rest.iter().take(4).position(|r| r.child == child))
            .map(|skip| {
                cursor += skip + 1;
                &old[cursor - 1]
            });
        if let Some(record) = candidate
            && (exact || record.height_free)
            && replay(e, record, bfc, out)
        {
            records.push(Arc::clone(record));
            continue;
        }
        if let Some(record) = flow_and_record(e, child, bfc, cb, out) {
            records.push(record);
        }
    }
    records
}

/// Lays out one block-level child (in flow, float or absolutely positioned).
pub fn layout_flow_child(
    e: &mut Engine<'_>,
    child: BoxId,
    bfc: &mut Bfc,
    cb: FlowCb,
    out: &mut FlowOut,
) {
    let tree = e.tree;
    let b = tree.get(child);
    if b.style.is_absolutely_positioned() {
        let margin_top = b.style.margin_or_zero(Some(cb.width)).top;
        let y = bfc.pos + bfc.margin.adjoined(margin_top).solve() - margin_top;
        // The static position is the content box edge given by `justify-self` (the inline
        // end in rtl containers).
        let rtl = b.parent.is_some_and(|p| tree.get(p).style.is_rtl());
        let x = match block_justify(tree, child).map(|j| j.0) {
            Some(AlignKeyword::Center) => 0.5,
            Some(AlignKeyword::End) => f32::from(u8::from(!rtl)),
            _ => f32::from(u8::from(rtl)),
        };
        out.hoisted.push(Hoisted {
            id: child,
            static_pos: Point::new(cb.x, y),
            align: Some(super::StaticAlign {
                area: Size::new(cb.width, 0.0),
                x,
                y: 0.0,
                fallback: None,
            }),
        });
        return;
    }
    if b.style.is_floated() {
        let min_y = bfc.current();
        let (origin, fragment, hoisted) = layout_float(e, child, bfc, cb, min_y);
        push_child(out, origin, fragment, hoisted);
        return;
    }
    if matches!(
        b.kind,
        BoxKind::Text(_) | BoxKind::Inline | BoxKind::LineBreak
    ) {
        // Inline-level content never reaches here after box tree fixup.
        return;
    }
    if b.style.reset.column_span == ColumnSpan::All && super::multicol::spans_columns(tree, child) {
        // A spanner deeper in a multi-column container's content: the container lays it out
        // across its columns, and its column content ends a column set here (CSS
        // Multi-column 1 §6). Margins and floats before it stay in the set before.
        let y = bfc.commit().max(bfc.floats.bottom().unwrap_or(0.0));
        bfc.pos = y;
        out.hoisted.push(Hoisted {
            id: child,
            static_pos: Point::new(cb.x, y),
            align: None,
        });
        return;
    }
    layout_spanner(e, child, bfc, cb, out);
}

/// Lays out in-flow block-level `child` in `bfc` (a spanner too, as its multi-column
/// container lays it out).
pub fn layout_spanner(
    e: &mut Engine<'_>,
    child: BoxId,
    bfc: &mut Bfc,
    cb: FlowCb,
    out: &mut FlowOut,
) {
    if e.tree.get(child).establishes_independent_context() {
        layout_flow_root(e, child, bfc, cb, out);
    } else {
        layout_flow_block(e, child, bfc, cb, out);
    }
}

fn push_child(out: &mut FlowOut, origin: Point, fragment: Arc<Fragment>, hoisted: Vec<Hoisted>) {
    out.hoisted
        .extend(hoisted.into_iter().map(|h| h.translated(origin)));
    out.children.push((origin, fragment));
}

/// Applies `clear` before a block whose top margin has just been adjoined. Returns whether
/// clearance was introduced.
/// Before a formatting context root or a cleared box, floats placed while the position was
/// provisional fix it, unless the box's own margin pulls the position up (then the
/// margins still collapse).
fn resolve_adjoining(bfc: &mut Bfc, margin_top: f32) {
    if !bfc.adjoining_floats {
        return;
    }
    let without = bfc.current();
    let with = bfc.pos + bfc.margin.adjoined(margin_top).solve();
    if with + EPSILON >= without {
        bfc.commit();
    }
}

/// Clearance past floats adjoining the pending margins is forced (`force`).
fn apply_clearance(bfc: &mut Bfc, clear: Clear, rtl: bool, force: bool) -> bool {
    let Some(clear_y) = bfc.floats.clear_position(clear, rtl) else {
        return false;
    };
    let hypothetical = bfc.current();
    if !force && hypothetical + EPSILON >= clear_y {
        return false;
    }
    // Clearance places the border edge at the float bottom; margins above no longer
    // collapse with the box's own top margin.
    bfc.pos = clear_y;
    bfc.margin = CollapsedMargin::ZERO;
    bfc.commit();
    true
}

/// Lays out an in-flow block container that participates in the parent's formatting context.
#[allow(clippy::too_many_lines)]
// The block algorithm keeps margin collapsing state in one place.
fn layout_flow_block(e: &mut Engine<'_>, id: BoxId, bfc: &mut Bfc, cb: FlowCb, out: &mut FlowOut) {
    let tree = e.tree;
    let b = tree.get(id);
    let style = &b.style;
    let cb_size = Size::new(Some(cb.width), cb.height);
    let padding = style.padding(Some(cb.width));
    let border = style.border();
    let pb = padding + border;
    let (width, ml, mr) = resolve_flow_width(e, id, cb.width, cb.height, cb.width, true);
    let margin_sides = style.margin_or_zero(Some(cb.width));
    let (mt, mb) = (margin_sides.top, margin_sides.bottom);
    let (mut preferred_h, mut min_h, max_h) = vertical_sizes(style, cb_size);
    if preferred_h.is_none() {
        if matches!(style.reset.height, CssSize::Stretch) {
            preferred_h = cb
                .height
                .map(|h| (h - style.margin_or_zero(Some(cb.width)).vertical()).max(pb.vertical()));
        } else if let Some(ratio) = style.ratio() {
            let content_w = if style.is_border_box() {
                width
            } else {
                width - pb.horizontal()
            };
            let h = content_w / ratio;
            // The ratio gives a minimum: content may still make the box taller.
            let h = if style.is_border_box() {
                h
            } else {
                h + pb.vertical()
            };
            let h = clamp_opt(h, None, max_h);
            min_h = Some(min_h.map_or(h, |m| m.max(h)));
        }
    }
    let x = cb.x + ml;

    let rtl = style.is_rtl();
    // Clearance past floats adjoining the pending margins is forced and fixes their position.
    let force = bfc.adjoining_floats && bfc.floats.clear_position(style.reset.clear, rtl).is_some();
    if force {
        resolve_adjoining(bfc, mt);
    }
    bfc.margin.adjoin(mt);
    let cleared = apply_clearance(bfc, style.reset.clear, rtl, force);
    let separated_top = pb.top > 0.0 || cleared;
    let mut border_top = None;
    if separated_top {
        let top = bfc.commit();
        border_top = Some(top);
        bfc.pos = top + pb.top;
    } else {
        bfc.push_slot();
    }

    let content_x = x + pb.left;
    let content_w = (width - pb.horizontal()).max(0.0);
    let content_cb_h = preferred_h.map(|h| (clamp_opt(h, min_h, max_h) - pb.vertical()).max(0.0));
    let child_cb = FlowCb {
        x: content_x,
        width: content_w,
        height: content_cb_h,
        mode: cb.mode,
    };
    let mut inner = FlowOut::default();
    if b.inline_content {
        inline::layout_inline_content(e, id, bfc, child_cb, &mut inner);
    } else {
        layout_flow_children(e, id, bfc, child_cb, &mut inner);
    }

    if !separated_top {
        border_top = bfc.pop_slot();
    }
    let auto_height = preferred_h.is_none();
    let zero_height = preferred_h.is_some_and(|h| h - pb.vertical() <= EPSILON);
    let bottom_separated = pb.bottom > 0.0 || !auto_height;
    let can_collapse_through =
        pb.bottom <= 0.0 && (auto_height || zero_height) && min_h.is_none_or(|m| m <= EPSILON);
    let (border_top, border_h, collapsed_through) = if let Some(top) = border_top {
        let content_top = top + pb.top;
        let content_end = if auto_height {
            if bottom_separated {
                bfc.commit()
            } else {
                bfc.pos
            }
        } else {
            content_top
        };
        let content_h = match preferred_h {
            Some(h) if !auto_height => (h - pb.vertical()).max(0.0),
            _ => (content_end - content_top).max(0.0),
        };
        let border_h = clamp_opt(content_h + pb.vertical(), min_h, max_h).max(pb.vertical());
        (top, border_h, false)
    } else if can_collapse_through {
        // The box collapses through: its margins and its children's adjoin.
        (bfc.current(), clamp_opt(0.0, min_h, max_h), true)
    } else {
        let top = bfc.commit();
        let content_h = match preferred_h {
            Some(h) if !auto_height => (h - pb.vertical()).max(0.0),
            _ => 0.0,
        };
        let border_h = clamp_opt(content_h + pb.vertical(), min_h, max_h).max(pb.vertical());
        (top, border_h, false)
    };
    let border_bottom = border_top + border_h;
    if !collapsed_through {
        let keeps_margin = !bottom_separated && border_bottom <= bfc.pos + EPSILON;
        bfc.pos = border_bottom;
        if !keeps_margin {
            bfc.margin = CollapsedMargin::ZERO;
        }
    }
    bfc.margin.adjoin(mb);

    let origin = Point::new(x, border_top);
    let size = Size::new(width, border_h);
    finish_flow_fragment(
        e,
        FinishFlow {
            id,
            b,
            origin,
            size,
            padding,
            border,
            margin: Sides::new(mt, mr, mb, ml),
            inner,
            cb_size,
        },
        out,
    );
}

struct FinishFlow<'a> {
    id: BoxId,
    b: &'a LayoutBox,
    origin: Point,
    size: Size,
    padding: Sides,
    border: Sides,
    margin: Sides,
    inner: FlowOut,
    cb_size: Size<Option<f32>>,
}

/// Builds the fragment of an in-flow block, lays out the absolutely positioned boxes it
/// contains, and records it in the parent's output.
fn finish_flow_fragment(e: &mut Engine<'_>, finish: FinishFlow<'_>, out: &mut FlowOut) {
    let FinishFlow {
        id,
        b,
        origin,
        size,
        padding,
        border,
        margin,
        inner,
        cb_size,
    } = finish;
    let (children, hoisted, first, last) = inner.into_children(origin);
    let mut fragment = Fragment::new(FragmentKind::Box, size);
    fragment.box_id = Some(id);
    fragment.node = b.node;
    fragment.padding = padding;
    fragment.border = border;
    fragment.margin = margin;
    fragment.children = children;
    fragment.baseline = first;
    fragment.flags = FragmentFlags {
        scroll_container: b.style.is_scroll_container(),
        ..FragmentFlags::default()
    };
    add_outside_marker(e, id, &mut fragment, first);
    let remaining = positioned::layout_hoisted(e, id, &mut fragment, hoisted);
    fragment.compute_overflow();
    let relative = b.style.relative_offset(cb_size);
    let placed = origin + relative;
    out.add_baselines(placed.y, first, last);
    push_child(out, placed, Arc::new(fragment), remaining);
}

/// Places an outside list marker next to the first line of a list item.
pub fn add_outside_marker(
    e: &mut Engine<'_>,
    id: BoxId,
    fragment: &mut Fragment,
    baseline: Option<f32>,
) {
    let tree = e.tree;
    let Some(marker) = tree.get(id).outside_marker else {
        return;
    };
    let input = Input::layout(
        Size::NONE,
        Size::new(Some(fragment.size.width), None),
        Size::new(AvailableSpace::MaxContent, AvailableSpace::MaxContent),
    );
    let output = e.layout_box(marker, input);
    let Some(marker_fragment) = output.fragment else {
        return;
    };
    let content = fragment.content_rect();
    let rtl = tree.get(id).style.is_rtl();
    let x = if rtl {
        content.right()
    } else {
        content.x - output.size.width
    };
    let y = match (baseline, output.first_baseline) {
        (Some(line), Some(own)) => line - own,
        _ => content.y,
    };
    let mut marker_fragment = (*marker_fragment).clone();
    marker_fragment.flags.marker = true;
    fragment.children.insert(
        0,
        Child {
            offset: Point::new(x, y),
            fragment: Arc::new(marker_fragment),
        },
    );
}

/// Lays out an in-flow block-level box that establishes an independent formatting context
/// (it avoids floats and does not collapse margins with its children).
#[allow(clippy::many_single_char_names)]
// Band edges (l, r, y) and margins follow the float placement notation.
#[allow(clippy::too_many_lines)]
// Float avoidance searches slots and re-measures the box in narrower ones.
fn layout_flow_root(e: &mut Engine<'_>, id: BoxId, bfc: &mut Bfc, cb: FlowCb, out: &mut FlowOut) {
    let tree = e.tree;
    let b = tree.get(id);
    let style = &b.style;
    let cb_size = Size::new(Some(cb.width), cb.height);
    let m0 = style.margin_or_zero(Some(cb.width));
    let force = bfc.adjoining_floats
        && bfc
            .floats
            .clear_position(style.reset.clear, style.is_rtl())
            .is_some();
    resolve_adjoining(bfc, m0.top);
    bfc.margin.adjoin(m0.top);
    let _ = apply_clearance(bfc, style.reset.clear, style.is_rtl(), force);
    let top = bfc.commit();
    let stretch = !matches!(b.kind, BoxKind::Table | BoxKind::Replaced(_));
    let rtl = b
        .parent
        .map_or_else(|| style.is_rtl(), |p| tree.get(p).style.is_rtl());
    let probe = Input::layout(
        Size::NONE,
        cb_size,
        Size::new(
            AvailableSpace::Definite(cb.width),
            AvailableSpace::MaxContent,
        ),
    );
    let own = e.own_sizes(id, &probe);
    let pb = style.padding_border(Some(cb.width)).sums();
    let fixed_width = own
        .preferred
        .width
        .map(|w| clamp_opt(w, own.min.width, own.max.width).max(pb.width));
    let min_height = own
        .preferred
        .height
        .map(|h| clamp_opt(h, own.min.height, own.max.height))
        .or(own.min.height)
        .unwrap_or(0.0)
        .max(pb.height);
    let min_auto_width = -(m0.left + m0.right);
    let query = |y: f32, height: f32| SlotQuery {
        min_y: y,
        min_height: height,
        cb: (cb.x, cb.x + cb.width),
        margins: (m0.left, m0.right),
        rtl,
    };
    let auto_width = |slot: &BfcSlot| slot.stretch_width.max(min_auto_width).max(0.0);
    let fits_in_slot = |slot: &BfcSlot| {
        let width = fixed_width.unwrap_or_else(|| {
            clamp_opt(auto_width(slot), own.min.width, own.max.width).max(pb.width)
        });
        width <= slot.border_width + 0.001
    };
    // Lays the box out in `stretch_width` and returns its height.
    let measure = |e: &mut Engine<'_>, stretch_width: f32| {
        let (width, _, _) = resolve_flow_width(
            e,
            id,
            cb.width,
            cb.height,
            stretch_width + m0.left + m0.right,
            stretch,
        );
        let known = if stretch || fixed_width.is_some() {
            Some(width)
        } else {
            None
        };
        e.layout_box(
            id,
            Input::size(
                Size::new(known, None),
                cb_size,
                Size::new(
                    AvailableSpace::Definite(stretch_width + m0.left + m0.right),
                    AvailableSpace::MaxContent,
                ),
            ),
        )
        .size
        .height
    };
    let slot = if bfc.floats.has_active(top) {
        // Find the first slot beside the floats where the box fits (CSS 2.1 §9.5).
        let mut y = top;
        loop {
            let slot = bfc.floats.bfc_slot(&query(y, min_height));
            if !slot.floats {
                break slot;
            }
            if fits_in_slot(&slot) {
                let mut slot = slot;
                let mut stretch_width = auto_width(&slot);
                let fitted = loop {
                    if slot.height == f32::INFINITY {
                        break Some(slot);
                    }
                    let height = measure(e, stretch_width);
                    if height <= slot.height + 0.001 {
                        break Some(slot);
                    }
                    let next = bfc.floats.bfc_slot(&query(slot.y, height.max(min_height)));
                    if !fits_in_slot(&next) {
                        break None;
                    }
                    let narrower = auto_width(&next);
                    if narrower >= stretch_width {
                        break Some(next);
                    }
                    slot = next;
                    stretch_width = narrower;
                };
                if let Some(slot) = fitted {
                    break slot;
                }
            }
            match bfc.floats.next_bottom_after(y) {
                Some(next) => y = next,
                None => break bfc.floats.bfc_slot(&query(f32::MAX / 4.0, min_height)),
            }
        }
    } else {
        bfc.floats.bfc_slot(&query(top, min_height))
    };
    let slot = if slot.floats || slot.y >= f32::MAX / 8.0 {
        BfcSlot {
            y: if slot.y >= f32::MAX / 8.0 {
                bfc.floats.bottom().unwrap_or(top).max(top)
            } else {
                slot.y
            },
            ..slot
        }
    } else {
        slot
    };
    let stretch_width = auto_width(&slot);
    let available = stretch_width + m0.left + m0.right;
    let (width, ml, mr) = resolve_flow_width(e, id, cb.width, cb.height, available, stretch);
    let known_width = if stretch || fixed_width.is_some() {
        Some(width)
    } else {
        None
    };
    let input = Input {
        known: Size::new(known_width, None),
        parent: cb_size,
        available: Size::new(
            AvailableSpace::Definite(available.max(0.0)),
            AvailableSpace::MaxContent,
        ),
        mode: cb.mode,
        needs: Needs::All,
        sizing: super::Sizing::Inherent,
        definite: Size::new(true, true),
    };
    let output = e.layout_box(id, input);
    let width = output.size.width;
    let (ml, mr) = if known_width.is_some() {
        (ml, mr)
    } else {
        let margin = style.margin(Some(cb.width));
        let free = available - width;
        match (margin.left, margin.right) {
            (None, None) => ((free / 2.0).max(0.0), (free / 2.0).max(0.0)),
            (None, Some(r)) => ((free - r).max(0.0), r),
            (Some(l), _) => (l, free - l),
        }
    };
    // The slot already accounts for the non-auto margins; only auto margins and alignment
    // offsets move the box within it.
    let x = if rtl {
        slot.x + slot.border_width - width - (mr - m0.right)
    } else {
        slot.x + (ml - m0.left)
    };
    let origin = Point::new(x, slot.y);
    let margins = (ml, mr);
    bfc.pos = origin.y + output.size.height;
    bfc.margin = CollapsedMargin::ZERO;
    bfc.margin.adjoin(m0.bottom);

    let relative = style.relative_offset(cb_size);
    let placed = origin + relative;
    out.add_baselines(placed.y, output.first_baseline, output.last_baseline);
    if let Some(fragment) = output.fragment {
        let margin = Sides::new(m0.top, margins.1, m0.bottom, margins.0);
        // The fragment usually has these margins already (a copy only when it does not).
        let fragment = if fragment.margin == margin {
            fragment
        } else {
            let mut fragment = (*fragment).clone();
            fragment.margin = margin;
            Arc::new(fragment)
        };
        push_child(out, placed, fragment, output.hoisted);
    }
}

/// Lays out and places a float. Returns its border-box origin (context coordinates), its
/// fragment and its hoisted descendants (relative to the border box).
pub fn layout_float(
    e: &mut Engine<'_>,
    id: BoxId,
    bfc: &mut Bfc,
    cb: FlowCb,
    min_y: f32,
) -> (Point, Arc<Fragment>, Vec<Hoisted>) {
    let tree = e.tree;
    let b = tree.get(id);
    let style = &b.style;
    let cb_size = Size::new(Some(cb.width), cb.height);
    let margin = style.margin_or_zero(Some(cb.width));
    let input = Input {
        known: Size::NONE,
        parent: cb_size,
        available: Size::new(
            AvailableSpace::Definite(cb.width),
            AvailableSpace::MaxContent,
        ),
        mode: cb.mode,
        needs: Needs::All,
        sizing: super::Sizing::Inherent,
        definite: crate::geom::Size::new(true, true),
    };
    let output = e.layout_box(id, input);
    let rtl = tree
        .get(id)
        .parent
        .is_some_and(|p| tree.get(p).style.is_rtl());
    let side = match style.reset.float {
        bmux_css::properties::keywords::Float::Right => Side::Right,
        bmux_css::properties::keywords::Float::InlineEnd if !rtl => Side::Right,
        bmux_css::properties::keywords::Float::InlineStart if rtl => Side::Right,
        _ => Side::Left,
    };
    let mut min_y = min_y;
    if let Some(clear_y) = bfc.floats.clear_position(style.reset.clear, style.is_rtl()) {
        min_y = min_y.max(clear_y);
    }
    let outer = Size::new(
        output.size.width + margin.horizontal(),
        output.size.height + margin.vertical(),
    );
    let origin = bfc.floats.place(outer, side, min_y, cb.x, cb.x + cb.width);
    if bfc.provisional() {
        bfc.adjoining_floats = true;
    }
    let border_origin = Point::new(origin.x + margin.left, origin.y + margin.top);
    let relative = style.relative_offset(cb_size);
    let mut fragment = output.fragment.map_or_else(
        || Fragment::new(FragmentKind::Box, output.size),
        |f| (*f).clone(),
    );
    fragment.margin = margin;
    fragment.flags.float = true;
    (border_origin + relative, Arc::new(fragment), output.hoisted)
}

/// What `input` needs of a block of that size, when it does not depend on the contents.
fn without_contents(input: &Input, width: f32, height: Option<f32>) -> Option<Output> {
    let height = if input.only_needs(Needs::Width) {
        height.unwrap_or(0.0)
    } else {
        height.filter(|_| input.only_needs(Needs::Size))?
    };
    Some(Output::sized(Size::new(width, height)))
}

/// Lays out a block container that establishes a new block formatting context.
pub fn layout_independent_block(e: &mut Engine<'_>, id: BoxId, input: Input) -> Output {
    let tree = e.tree;
    let b = tree.get(id);
    let style = &b.style;
    let own = e.own_sizes(id, &input);
    let padding = style.padding(input.parent.width);
    let border = style.border();
    let pb = padding + border;
    let gutter = style.scrollbar_gutter(e.config.scrollbar_width);
    let width = e.resolve_inline_size(id, &input, &own).max(pb.horizontal());
    let content_w = (width - pb.horizontal() - gutter.width).max(0.0);
    let fixed_h = own
        .preferred
        .height
        .map(|h| clamp_opt(h, own.min.height, own.max.height).max(pb.vertical()));
    // A known but indefinite height (a flex item sized from an indefinite basis) is not a
    // percentage basis for the children.
    let content_cb_h = fixed_h
        .filter(|_| input.definite.height || input.known.height.is_none())
        .map(|h| (h - pb.vertical() - gutter.height).max(0.0));
    if let Some(output) = without_contents(&input, width, fixed_h) {
        return output;
    }
    let mut bfc = Bfc::default();
    let cb = FlowCb {
        x: 0.0,
        width: content_w,
        height: content_cb_h,
        mode: input.mode,
    };
    let multicol = style.reset.column_count.is_some() || style.reset.column_width.is_some();
    let skipped = e.skipped(id);
    let (mut inner, end, column_rules) = if let Some((_, height)) = skipped {
        // Skipped contents: nothing inside, the contain-intrinsic height.
        (FlowOut::default(), height.unwrap_or(0.0), Vec::new())
    } else if multicol {
        let max_h = own
            .max
            .height
            .map(|h| (h - pb.vertical() - gutter.height).max(0.0));
        let out = super::multicol::layout_multicol(e, id, cb, content_cb_h, max_h);
        (out.inner, out.end, out.rules)
    } else {
        let mut inner = FlowOut::default();
        if b.inline_content {
            inline::layout_inline_content(e, id, &mut bfc, cb, &mut inner);
        } else {
            layout_flow_children(e, id, &mut bfc, cb, &mut inner);
        }
        let end = bfc.commit().max(bfc.floats.bottom().unwrap_or(0.0));
        (inner, end, Vec::new())
    };
    let height = fixed_h.unwrap_or_else(|| {
        clamp_opt(
            end + pb.vertical() + gutter.height,
            own.min.height,
            own.max.height,
        )
        .max(pb.vertical())
    });
    // `align-content` on a block container shifts its content as one group (CSS Box
    // Alignment 3 §5.1).
    let content_align = style.reset.align_content;
    if content_align.keyword != AlignKeyword::Normal {
        let free = height - pb.vertical() - gutter.height - end;
        let offset = block_content_offset(content_align.keyword, content_align.safe, free);
        if offset != 0.0 {
            inner.shift_y(offset);
        }
    }
    let size = Size::new(width, height);
    // In rtl the vertical scrollbar sits on the left.
    let scrollbar_left = if style.is_rtl() { gutter.width } else { 0.0 };
    let origin = Point::new(-pb.left - scrollbar_left, -pb.top);
    let (children, hoisted, first, last) = inner.into_children(origin);
    // Inline-blocks that clip use their bottom margin edge as the baseline; that is applied
    // by the inline layout, which knows the margin.
    if input.mode == Mode::Size {
        return Output {
            size,
            first_baseline: first,
            last_baseline: last,
            fragment: None,
            hoisted: Vec::new(),
        };
    }
    let mut fragment = Fragment::new(FragmentKind::Box, size);
    fragment.box_id = Some(id);
    fragment.node = b.node;
    fragment.padding = padding;
    fragment.border = border;
    fragment.margin = style.margin_or_zero(input.parent.width);
    fragment.children = children;
    fragment.baseline = first;
    fragment.flags.scroll_container = style.is_scroll_container();
    add_outside_marker(e, id, &mut fragment, first);
    fragment.column_rules = column_rules
        .into_iter()
        .map(|r| r.translate(Point::new(-origin.x, -origin.y)))
        .collect();
    let remaining = positioned::layout_hoisted(e, id, &mut fragment, hoisted);
    fragment.compute_overflow();
    Output {
        size,
        first_baseline: first,
        last_baseline: last,
        fragment: Some(Arc::new(fragment)),
        hoisted: remaining,
    }
}

/// The offset of a block container.s content for `align-content` with `free` space.
fn block_content_offset(keyword: AlignKeyword, safe: bool, free: f32) -> f32 {
    let (keyword, safe) = match keyword {
        AlignKeyword::Stretch => (AlignKeyword::Start, safe),
        AlignKeyword::SpaceBetween => (AlignKeyword::Start, true),
        AlignKeyword::SpaceAround | AlignKeyword::SpaceEvenly => (AlignKeyword::Center, true),
        other => (other, safe),
    };
    if free <= 0.0 && safe {
        return 0.0;
    }
    match keyword {
        AlignKeyword::End | AlignKeyword::FlexEnd => free,
        AlignKeyword::Center | AlignKeyword::AnchorCenter => free / 2.0,
        _ => 0.0,
    }
}

/// The content-based intrinsic inline size of a block container's border box.
pub fn intrinsic_block(e: &mut Engine<'_>, id: BoxId, constraint: Constraint) -> f32 {
    let tree = e.tree;
    let b = tree.get(id);
    let pb = b.style.padding_border(None).horizontal()
        + b.style.scrollbar_gutter(e.config.scrollbar_width).width;
    let groups = e.config.flow_groups;
    let content = if b.inline_content {
        inline::intrinsic_inline(e, id, constraint)
    } else if b.children.len() >= groups.min_children {
        super::groups::intrinsic_groups(e, id, constraint, groups.size.max(1))
    } else {
        let mut best: f32 = 0.0;
        let mut float_run: f32 = 0.0;
        for &child in &b.children {
            super::groups::contribute(e, child, constraint, &mut best, &mut float_run);
        }
        best
    };
    content + pb
}
