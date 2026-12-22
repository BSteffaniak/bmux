//! Wide block containers: their in-flow children laid out, cached and placed in groups.
//!
//! A block container with many children (see [`crate::FlowGroups`]) splits them into runs
//! whose boundaries depend only on the children's box ids (a child ends a run when its id
//! hashes to a boundary, or when the run grows too long), so inserting or removing a child
//! changes only the run it falls in. The runs are themselves split into runs the same way
//! (a run of runs ends after a run whose last child hashes to a rarer boundary), over
//! a few levels. Each run is flowed like the children it holds, in the container's
//! formatting context, and its fragments (its children's, or its runs' groups) become the
//! children of one [`FragmentKind::Group`](crate::fragment::FragmentKind::Group) fragment.
//!
//! Each run's [`Flow`] is recorded. On the next layout a run that holds the same children,
//! none of which changed since (the container's [`ChildLog`] says which did), replays its
//! record: its group fragment is reused whole, moved to where the run starts now, without
//! looking at what it holds. A run that changed is flowed again run by run (or child by
//! child), replaying what still applies, so a change among `n` children costs about
//! `levels * size` replays however large `n` is.
//!
//! Intrinsic sizes are summarized per run the same way ([`intrinsic_groups`]).

use std::sync::Arc;

use bmux_css::properties::keywords::Clear;

use super::block::{Bfc, ChildFlow, FLOW_RECORDS, Flow, FlowCb, FlowKey, FlowOut, FlowStart};
use super::{Constraint, Engine};
use crate::boxtree::BoxId;
use crate::fragment::{Child, Fragment};
use crate::geom::Point;
use crate::style::StyleExt;

/// The levels of runs for runs of about `size`: enough that runs of the top level hold
/// about 65 536 children (runs of children, runs of those, and so on), at most 4.
fn levels(size: usize) -> u32 {
    let size = u64::try_from(size.max(2)).unwrap_or(u64::MAX);
    let mut levels = 1;
    let mut span = size;
    while span < 1 << 16 && levels < 4 {
        span = span.saturating_mul(size);
        levels += 1;
    }
    levels
}

/// The changes to the children of a box, most recent last: children whose cached layout
/// was dropped, and children removed. A run recorded before one of them no longer applies.
#[derive(Debug, Clone, Default)]
pub struct ChildLog {
    /// The number of changes noted so far.
    seq: u64,
    /// The latest changes (sequence number, child, whether it was removed).
    entries: Vec<(u64, BoxId, bool)>,
    /// Changes up to this sequence number may have been dropped from `entries`.
    floor: u64,
}

/// Changes a [`ChildLog`] keeps.
const CHILD_LOG: usize = 64;

impl ChildLog {
    /// Note that `child`'s cached layout was dropped.
    pub fn note(&mut self, child: BoxId) {
        self.push(child, false);
    }

    /// Note that `child` was removed from the children.
    pub fn note_removed(&mut self, child: BoxId) {
        self.push(child, true);
    }

    /// Note that the children changed in ways not noted: no record made before applies.
    pub fn forget(&mut self) {
        self.seq += 1;
        self.entries.clear();
        self.floor = self.seq;
    }

    fn push(&mut self, child: BoxId, removed: bool) {
        self.seq += 1;
        if let Some(last) = self.entries.last_mut()
            && last.1 == child
            && last.2 == removed
        {
            last.0 = self.seq;
            return;
        }
        if self.entries.len() >= CHILD_LOG {
            self.floor = self.entries.remove(0).0;
        }
        self.entries.push((self.seq, child, removed));
    }

    /// The sequence number of the latest change.
    const fn seq(&self) -> u64 {
        self.seq
    }

    /// Whether a change after `seq` (a removal, with `removals`) is of a child `holds`
    /// accepts, or `None` when the log no longer reaches back that far.
    fn touches(&self, seq: u64, removals: bool, holds: impl Fn(BoxId) -> bool) -> Option<bool> {
        (seq >= self.floor).then(|| {
            self.entries
                .iter()
                .rev()
                .take_while(|&&(at, _, _)| at > seq)
                .any(|&(_, child, removed)| (removed || !removals) && holds(child))
        })
    }
}

/// What identifies a run among the children without looking at all of them.
#[derive(Debug, Clone, Copy)]
struct Shape {
    /// The number of children.
    len: usize,
    first: BoxId,
    last: BoxId,
    /// The smallest and largest of their ids.
    bounds: (u32, u32),
    /// Whether it ended at a boundary of its own (not at the end of the children): the
    /// same children starting a run again make the same run.
    ended: bool,
}

/// A run of children (the lowest level) or of runs, with what was recorded for it.
#[derive(Debug)]
pub struct Node<P> {
    shape: Shape,
    kids: Kids<P>,
    payload: P,
}

#[derive(Debug)]
enum Kids<P> {
    Children(Box<[BoxId]>),
    Runs(Vec<Run<P>>),
}

/// One run's record, with the [`ChildLog`] sequence number its children were last known
/// unchanged at.
type Run<P> = (u64, Arc<Node<P>>);

impl<P> Node<P> {
    /// Whether `id` is one of the run's children.
    fn holds(&self, id: BoxId) -> bool {
        let (low, high) = self.shape.bounds;
        id.0 >= low
            && id.0 <= high
            && match &self.kids {
                Kids::Children(ids) => ids.contains(&id),
                Kids::Runs(runs) => runs.iter().any(|(_, run)| run.holds(id)),
            }
    }

    /// Whether the run's children are `children`.
    fn same_children(&self, children: &[BoxId]) -> bool {
        match &self.kids {
            Kids::Children(ids) => **ids == *children,
            Kids::Runs(runs) => {
                let mut at = 0;
                runs.iter().all(|(_, run)| {
                    let len = run.shape.len;
                    let same = children
                        .get(at..at + len)
                        .is_some_and(|ids| run.same_children(ids));
                    at += len;
                    same
                }) && at == children.len()
            }
        }
    }

    /// The runs it holds, known unchanged since `seq` at least.
    fn runs(&self, seq: u64) -> Vec<Run<P>> {
        match &self.kids {
            Kids::Children(_) => Vec::new(),
            Kids::Runs(runs) => runs
                .iter()
                .map(|(at, run)| ((*at).max(seq), Arc::clone(run)))
                .collect(),
        }
    }
}

/// The shape of the run made of `runs`.
fn shape_of<P>(runs: &[Run<P>], ended: bool) -> Shape {
    let first = &runs[0].1.shape;
    let last = &runs[runs.len() - 1].1.shape;
    Shape {
        len: runs.iter().map(|(_, run)| run.shape.len).sum(),
        first: first.first,
        last: last.last,
        bounds: runs.iter().fold((u32::MAX, 0), |(low, high), (_, run)| {
            (low.min(run.shape.bounds.0), high.max(run.shape.bounds.1))
        }),
        ended,
    }
}

/// The shape of the run of `ids`.
fn shape_of_children(ids: &[BoxId], size: usize) -> Shape {
    Shape {
        len: ids.len(),
        first: ids[0],
        last: ids[ids.len() - 1],
        bounds: id_bounds(ids),
        ended: ends_run(ids, size),
    }
}

/// The children being laid out and what tells their runs apart.
struct Walk<'c> {
    children: &'c [BoxId],
    log: &'c ChildLog,
    /// The log's sequence number now.
    now: u64,
    size: usize,
    /// Whether the child list is the one the records were made for.
    same: bool,
}

impl Walk<'_> {
    /// Whether a run of `level` ends after `child`.
    fn boundary(&self, child: BoxId, level: u32) -> bool {
        let size = u64::try_from(self.size).unwrap_or(u64::MAX);
        mix(child.0).is_multiple_of(size.saturating_pow(level))
    }

    /// Whether `run` (known unchanged since `seq`) holds the children from `pos` on, as
    /// the run starting there would.
    fn aligned<P>(&self, pos: usize, run: &Node<P>, seq: u64) -> bool {
        let shape = &run.shape;
        let end = pos + shape.len;
        if end > self.children.len()
            || !(shape.ended || end == self.children.len())
            || self.children[pos] != shape.first
            || self.children[end - 1] != shape.last
        {
            return false;
        }
        if self.same {
            return true;
        }
        match &run.kids {
            Kids::Children(ids) => **ids == self.children[pos..end],
            // A child inserted inside would push the last one out of place, so the same
            // ends and no removal are the same children.
            Kids::Runs(_) => self
                .log
                .touches(seq, true, |child| run.holds(child))
                .map_or_else(|| run.same_children(&self.children[pos..end]), |t| !t),
        }
    }

    /// Whether none of `run`'s children changed since `seq`.
    fn untouched<P>(&self, run: &Node<P>, seq: u64) -> bool {
        self.log.touches(seq, false, |child| run.holds(child)) == Some(false)
    }

    /// The candidate in the first few of `candidates` that is the run at `pos`.
    fn find<P>(&self, pos: usize, candidates: &[Run<P>]) -> Option<usize> {
        candidates
            .iter()
            .take(4)
            .position(|(seq, run)| self.aligned(pos, run, *seq))
    }

    /// How many of `candidates` a new run ending with `last` replaced.
    fn replaced<P>(candidates: &[Run<P>], last: BoxId) -> usize {
        candidates
            .iter()
            .take(4)
            .position(|(_, run)| run.shape.last == last)
            .map_or(0, |skip| skip + 1)
    }
}

/// What a run did to its container's flow.
#[derive(Debug)]
pub struct FlowPayload {
    /// Whether no child's size depends on the containing block's height (the run lays
    /// out the same in a containing block of another height).
    height_free: bool,
    /// The run's record, when it can be replayed.
    flow: Option<Flow>,
    /// The children's own records (runs of children only).
    flows: Vec<Arc<ChildFlow>>,
}

/// The records of one flow's runs.
pub(super) type Runs = Vec<Run<FlowPayload>>;

/// The group records of a container for the last few containing blocks, each with the
/// container's child list stamp.
#[derive(Debug, Clone, Default)]
pub struct GroupRecords {
    records: Vec<(FlowKey, u64, Runs)>,
}

impl GroupRecords {
    /// Whether the children were flowed in a containing block of `key`'s width (their
    /// records mostly replay).
    pub(super) fn flowed(&self, key: FlowKey) -> bool {
        self.get(key).is_some() || self.compatible(key).is_some()
    }

    fn get(&self, key: FlowKey) -> Option<(&[Run<FlowPayload>], u64)> {
        self.records
            .iter()
            .find(|(k, _, _)| *k == key)
            .map(|(_, stamp, records)| (records.as_slice(), *stamp))
    }

    /// The records of the latest containing block differing from `key` in height alone.
    fn compatible(&self, key: FlowKey) -> Option<(&[Run<FlowPayload>], u64)> {
        self.records
            .iter()
            .rev()
            .find(|(k, _, _)| k.same_but_height(&key))
            .map(|(_, stamp, records)| (records.as_slice(), *stamp))
    }

    fn put(&mut self, key: FlowKey, stamp: u64, records: Runs, trash: &mut super::Trash) {
        if let Some(at) = self.records.iter().position(|(k, _, _)| *k == key) {
            trash.runs(self.records.remove(at).2);
        }
        if self.records.len() >= FLOW_RECORDS {
            trash.runs(self.records.remove(0).2);
        }
        self.records.push((key, stamp, records));
    }
}

/// Where the run of children starting at `start` ends: after a child whose id hashes to a
/// boundary, or after `4 * size` children.
fn run_end(children: &[BoxId], start: usize, size: usize) -> usize {
    let longest = start + 4 * size;
    for (at, child) in children.iter().enumerate().skip(start) {
        if boundary(*child, size) || at + 1 >= longest {
            return at + 1;
        }
    }
    children.len()
}

/// A 64-bit mix of a box id (`SplitMix64`'s finalizer), spreading run boundaries evenly
/// over consecutive ids.
const fn mix(id: u32) -> u64 {
    let mut z = (id as u64).wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Whether a run of these children ended at a boundary of its own (not at the end of the
/// children), so the same children starting a run again make the same run.
fn ends_run(ids: &[BoxId], size: usize) -> bool {
    ids.len() >= 4 * size || ids.last().is_some_and(|&last| boundary(last, size))
}

/// The smallest and largest of `ids`.
fn id_bounds(ids: &[BoxId]) -> (u32, u32) {
    ids.iter().fold((u32::MAX, 0), |(low, high), id| {
        (low.min(id.0), high.max(id.0))
    })
}

/// Whether a run of children ends after `child`.
fn boundary(child: BoxId, size: usize) -> bool {
    mix(child.0).is_multiple_of(u64::try_from(size).unwrap_or(u64::MAX))
}

/// A flow of a wide container's children.
struct FlowWalk<'c> {
    walk: Walk<'c>,
    /// Whether the records are of this containing block (else of one of another height).
    exact: bool,
    cb: FlowCb,
}

/// Lays out the children of a wide block container in runs of about `size`, each as one
/// group fragment (see the module documentation).
pub fn layout_flow_groups(
    e: &mut Engine<'_>,
    container: BoxId,
    bfc: &mut Bfc,
    cb: FlowCb,
    out: &mut FlowOut,
    size: usize,
) {
    let tree = e.tree;
    let key = FlowKey::new(cb);
    let cache = &mut e.cache[container.index()];
    let previous = std::mem::take(&mut cache.groups);
    let log = cache.child_log.clone();
    // Records of another height apply to the runs whose children do not depend on it.
    let ((old, old_stamp), exact) = previous.get(key).map_or_else(
        || (previous.compatible(key).unwrap_or((&[], 0)), false),
        |old| (old, true),
    );
    let container_box = tree.get(container);
    let walk = FlowWalk {
        walk: Walk {
            children: &container_box.children,
            log: &log,
            now: log.seq(),
            size,
            same: old_stamp == container_box.stamp(),
        },
        exact,
        cb,
    };
    let mut records = Vec::new();
    let mut cursor = 0;
    let mut pos = 0;
    while pos < walk.walk.children.len() {
        // Progressive layout: the root's flow stops past the stop position.
        if e.stops_at(bfc.pos) {
            break;
        }
        let candidates = old.get(cursor..).unwrap_or(&[]);
        let (run, consumed) = flow_run(e, &walk, (levels(size), pos), candidates, bfc, out);
        cursor += consumed;
        pos += run.1.shape.len;
        records.push(run);
    }
    let mut kept = previous;
    kept.put(key, container_box.stamp(), records, &mut e.trash);
    e.cache[container.index()].groups = kept;
}

/// Lays out the run of `level` starting at `pos`, replaying the candidate (old runs of
/// that level from about there on) that is the same run, when it applies. Returns the
/// run's record and how many candidates it replaced.
fn flow_run(
    e: &mut Engine<'_>,
    w: &FlowWalk<'_>,
    (level, pos): (u32, usize),
    candidates: &[Run<FlowPayload>],
    bfc: &mut Bfc,
    out: &mut FlowOut,
) -> (Run<FlowPayload>, usize) {
    let now = w.walk.now;
    if let Some(skip) = w.walk.find(pos, candidates) {
        let (seq, run) = &candidates[skip];
        if (w.exact || run.payload.height_free)
            && w.walk.untouched(run, *seq)
            && let Some(flow) = &run.payload.flow
            && super::block::replay_flow(e, flow, bfc, out)
        {
            return ((now, Arc::clone(run)), skip + 1);
        }
        let node = flow_new_run(e, w, (level, pos), Some((*seq, run)), candidates, bfc, out);
        return ((now, Arc::new(node)), skip + 1);
    }
    let node = flow_new_run(e, w, (level, pos), None, candidates, bfc, out);
    let replaced = Walk::replaced(candidates, node.shape.last);
    ((now, Arc::new(node)), replaced)
}

/// Lays out the run of `level` at `pos` part by part: `same` is the old run with the same
/// children, if any, else `candidates` are the old runs about there.
fn flow_new_run(
    e: &mut Engine<'_>,
    w: &FlowWalk<'_>,
    (level, pos): (u32, usize),
    same: Option<(u64, &Arc<Node<FlowPayload>>)>,
    candidates: &[Run<FlowPayload>],
    bfc: &mut Bfc,
    out: &mut FlowOut,
) -> Node<FlowPayload> {
    let tree = e.tree;
    let children = w.walk.children;
    let size = w.walk.size;
    let start = FlowStart::new(bfc);
    let origin = Point::new(0.0, start.pos());
    let mut part = FlowOut::default();
    let stopped = e.stopped;
    let (shape, kids, height_free, flows) = if level <= 1 {
        let end = same.map_or_else(
            || run_end(children, pos, size),
            |(_, run)| pos + run.shape.len,
        );
        let ids = &children[pos..end];
        // Flow the run child by child, with the child records of the old runs nearby.
        let nearby: Vec<Arc<ChildFlow>> = match same {
            _ if !w.exact => Vec::new(),
            Some((_, run)) => run.payload.flows.clone(),
            None => candidates
                .iter()
                .take(2)
                .flat_map(|(_, run)| run.payload.flows.iter().cloned())
                .collect(),
        };
        // A run of children is laid out whole (progressive layout stops between runs).
        let progressive = std::mem::replace(&mut e.progressive, false);
        let flows = super::block::flow_children(e, ids, (&nearby, true), bfc, w.cb, &mut part);
        e.progressive = progressive;
        let height_free = ids
            .iter()
            .all(|&child| !super::block::depends_on_height(tree.get(child)));
        (
            shape_of_children(ids, size),
            Kids::Children(ids.into()),
            height_free,
            flows,
        )
    } else {
        let parts: Runs = same.map_or_else(
            || {
                candidates
                    .iter()
                    .take(2)
                    .flat_map(|(seq, run)| run.runs(*seq))
                    .collect()
            },
            |(seq, run)| run.runs(seq),
        );
        let mut runs = Vec::new();
        let mut cursor = 0;
        let mut at = pos;
        let mut ended = false;
        while at < children.len() {
            // A run holds at least one part, even when the flow stops at once.
            if !runs.is_empty() && e.stops_at(bfc.pos) {
                break;
            }
            let candidates = parts.get(cursor..).unwrap_or(&[]);
            let (run, consumed) = flow_run(e, w, (level - 1, at), candidates, bfc, &mut part);
            cursor += consumed;
            at += run.1.shape.len;
            let last = run.1.shape.last;
            runs.push(run);
            if w.walk.boundary(last, level) || runs.len() >= 4 * size {
                ended = true;
                break;
            }
        }
        let height_free = runs.iter().all(|(_, run)| run.payload.height_free);
        (
            shape_of(&runs, ended),
            Kids::Runs(runs),
            height_free,
            Vec::new(),
        )
    };
    if !part.children.is_empty() {
        let group = Fragment::group(
            part.children
                .drain(..)
                .map(|(point, fragment)| Child {
                    offset: point - origin,
                    fragment,
                })
                .collect(),
        );
        part.children.push((origin, Arc::new(group)));
    }
    // A run holding a flow that stopped early (progressive layout) is not replayed.
    let flow = (e.stopped == stopped)
        .then(|| start.finish(bfc, &part))
        .flatten();
    out.append(&mut part);
    Node {
        shape,
        kids,
        payload: FlowPayload {
            height_free,
            flow,
            flows,
        },
    }
}

/// What a run contributes to its container's intrinsic inline size, when it holds no
/// floats: the largest contribution, and the first in-flow child's when it establishes an
/// independent formatting context (which adds the float run before it at max-content).
#[derive(Debug, Clone, Copy)]
pub struct Summary {
    best: f32,
    first: Option<f32>,
    /// Whether the run holds an in-flow child (which ends the float run before it).
    resets: bool,
}

impl Summary {
    /// The summary of consecutive runs, or `None` when one holds a float.
    fn of<P>(runs: &[Run<P>], summary: impl Fn(&P) -> Option<Self>) -> Option<Self> {
        let mut out = Self {
            best: 0.0,
            first: None,
            resets: false,
        };
        for (_, run) in runs {
            let part = summary(&run.payload)?;
            if !out.resets {
                out.first = part.first;
            }
            out.resets |= part.resets;
            out.best = out.best.max(part.best);
        }
        Some(out)
    }
}

/// The intrinsic summaries of a container's runs (`None` for a run holding a float).
type Summaries = Vec<Run<Option<Summary>>>;

/// The intrinsic run summaries of a container, per constraint, with the container's child
/// list stamp they were made at.
#[derive(Debug, Clone, Default)]
pub struct IntrinsicGroups {
    groups: [Summaries; 2],
    stamps: [u64; 2],
}

/// The largest intrinsic contribution among the children of a wide block container (see
/// `block::intrinsic_block`), summarized per run of children so that runs whose children
/// did not change are not looked at again.
pub fn intrinsic_groups(e: &mut Engine<'_>, id: BoxId, constraint: Constraint, size: usize) -> f32 {
    let tree = e.tree;
    let slot = match constraint {
        Constraint::Min => 0,
        Constraint::Max => 1,
    };
    let cache = &mut e.cache[id.index()];
    let old = std::mem::take(&mut cache.intrinsic_groups.groups[slot]);
    let log = cache.child_log.clone();
    let container = tree.get(id);
    let walk = Walk {
        children: &container.children,
        log: &log,
        now: log.seq(),
        size,
        same: cache.intrinsic_groups.stamps[slot] == container.stamp(),
    };
    let mut kept = Vec::new();
    let mut cursor = 0;
    let mut pos = 0;
    let mut best: f32 = 0.0;
    let mut float_run: f32 = 0.0;
    while pos < walk.children.len() {
        let candidates = old.get(cursor..).unwrap_or(&[]);
        let (run, consumed) = summary_run(e, &walk, (levels(size), pos), candidates, constraint);
        cursor += consumed;
        pos += run.1.shape.len;
        apply(e, &run.1, constraint, (&mut best, &mut float_run));
        kept.push(run);
    }
    let summaries = &mut e.cache[id.index()].intrinsic_groups;
    summaries.groups[slot] = kept;
    summaries.stamps[slot] = container.stamp();
    best
}

/// Adds a run's contribution to a block container's intrinsic inline size.
fn apply(
    e: &mut Engine<'_>,
    run: &Node<Option<Summary>>,
    constraint: Constraint,
    (best, float_run): (&mut f32, &mut f32),
) {
    match (&run.payload, &run.kids) {
        (Some(summary), _) => {
            // No floats: the float run before applies to the first child only.
            if let Some(first) = summary.first {
                *best = best.max(*float_run + first);
            }
            if summary.resets {
                *float_run = 0.0;
            }
            *best = best.max(summary.best);
        }
        (None, Kids::Children(ids)) => {
            for &child in ids {
                contribute(e, child, constraint, best, float_run);
            }
        }
        (None, Kids::Runs(runs)) => {
            for (_, part) in runs {
                apply(e, part, constraint, (&mut *best, &mut *float_run));
            }
        }
    }
}

/// The summary of the run of `level` starting at `pos`, reusing the candidate that is the
/// same run when none of its children changed. Returns it and how many candidates it
/// replaced.
fn summary_run(
    e: &mut Engine<'_>,
    w: &Walk<'_>,
    (level, pos): (u32, usize),
    candidates: &[Run<Option<Summary>>],
    constraint: Constraint,
) -> (Run<Option<Summary>>, usize) {
    let now = w.now;
    if let Some(skip) = w.find(pos, candidates) {
        let (seq, run) = &candidates[skip];
        if w.untouched(run, *seq) {
            return ((now, Arc::clone(run)), skip + 1);
        }
        let node = summarize_run(
            e,
            w,
            (level, pos),
            Some((*seq, run)),
            candidates,
            constraint,
        );
        return ((now, Arc::new(node)), skip + 1);
    }
    let node = summarize_run(e, w, (level, pos), None, candidates, constraint);
    let replaced = Walk::replaced(candidates, node.shape.last);
    ((now, Arc::new(node)), replaced)
}

/// Summarizes the run of `level` at `pos` part by part (see [`flow_new_run`]).
fn summarize_run(
    e: &mut Engine<'_>,
    w: &Walk<'_>,
    (level, pos): (u32, usize),
    same: Option<(u64, &Arc<Node<Option<Summary>>>)>,
    candidates: &[Run<Option<Summary>>],
    constraint: Constraint,
) -> Node<Option<Summary>> {
    let children = w.children;
    if level <= 1 {
        let end = same.map_or_else(
            || run_end(children, pos, w.size),
            |(_, run)| pos + run.shape.len,
        );
        let ids = &children[pos..end];
        return Node {
            shape: shape_of_children(ids, w.size),
            kids: Kids::Children(ids.into()),
            payload: summarize(e, ids, constraint),
        };
    }
    let parts: Summaries = same.map_or_else(
        || {
            candidates
                .iter()
                .take(2)
                .flat_map(|(seq, run)| run.runs(*seq))
                .collect()
        },
        |(seq, run)| run.runs(seq),
    );
    let mut runs = Vec::new();
    let mut cursor = 0;
    let mut at = pos;
    let mut ended = false;
    while at < children.len() {
        let candidates = parts.get(cursor..).unwrap_or(&[]);
        let (run, consumed) = summary_run(e, w, (level - 1, at), candidates, constraint);
        cursor += consumed;
        at += run.1.shape.len;
        let last = run.1.shape.last;
        runs.push(run);
        if w.boundary(last, level) || runs.len() >= 4 * w.size {
            ended = true;
            break;
        }
    }
    Node {
        shape: shape_of(&runs, ended),
        payload: Summary::of(&runs, |summary| *summary),
        kids: Kids::Runs(runs),
    }
}

/// The summary of a run of children, or `None` when it holds a float.
fn summarize(e: &mut Engine<'_>, ids: &[BoxId], constraint: Constraint) -> Option<Summary> {
    let tree = e.tree;
    if ids.iter().any(|&child| tree.get(child).style.is_floated()) {
        return None;
    }
    let mut best: f32 = 0.0;
    let mut first = None;
    let mut seen = false;
    for &child in ids {
        let c = tree.get(child);
        if c.style.is_absolutely_positioned() {
            continue;
        }
        let contribution = e.contribution(child, constraint);
        if !seen && c.establishes_independent_context() && constraint == Constraint::Max {
            first = Some(contribution);
        }
        seen = true;
        best = best.max(contribution);
    }
    Some(Summary {
        best,
        first,
        resets: seen,
    })
}

/// Adds one child's contribution to a block container's intrinsic inline size.
pub fn contribute(
    e: &mut Engine<'_>,
    child: BoxId,
    constraint: Constraint,
    best: &mut f32,
    float_run: &mut f32,
) {
    let c = e.tree.get(child);
    if c.style.is_absolutely_positioned() {
        return;
    }
    let contribution = e.contribution(child, constraint);
    if c.style.is_floated() {
        if c.style.reset.clear != Clear::None {
            *float_run = 0.0;
        }
        match constraint {
            Constraint::Max => {
                *float_run += contribution;
                *best = best.max(*float_run);
            }
            Constraint::Min => *best = best.max(contribution),
        }
    } else {
        if c.establishes_independent_context() && constraint == Constraint::Max {
            *best = best.max(*float_run + contribution);
        } else {
            *best = best.max(contribution);
        }
        *float_run = 0.0;
    }
}
