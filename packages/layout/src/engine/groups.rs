//! Wide block containers: their in-flow children laid out, cached and placed in groups.
//!
//! A block container with many children (see [`crate::FlowGroups`]) splits them into runs
//! whose boundaries depend only on the children's box ids (a child ends a run when its id
//! hashes to a boundary, or when the run grows too long), so inserting or removing a child
//! changes only the run it falls in. Each run is flowed like the children it holds, in the
//! container's formatting context, and its fragments become the children of one
//! [`FragmentKind::Group`](crate::fragment::FragmentKind::Group) fragment.
//!
//! Each run's [`Flow`] is recorded with the children it covers. On the next layout a run
//! whose children are the same boxes, none of which changed since (the container's
//! [`ChildLog`] says which did), replays its record: the group fragment is reused whole,
//! moved to where the run starts now, without looking at its children. Runs that changed
//! are flowed again child by child, replaying the per-child records that still apply.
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

/// The children of a box whose cached layout was dropped, most recent last: a group
/// record made before one of them changed no longer applies.
#[derive(Debug, Clone, Default)]
pub struct ChildLog {
    /// The number of changes noted so far.
    seq: u64,
    /// The latest changes (sequence number, child).
    entries: Vec<(u64, BoxId)>,
    /// Changes up to this sequence number may have been dropped from `entries`.
    floor: u64,
}

/// Changes a [`ChildLog`] keeps.
const CHILD_LOG: usize = 64;

impl ChildLog {
    /// Note that `child`'s cached layout was dropped.
    pub fn note(&mut self, child: BoxId) {
        self.seq += 1;
        if let Some(last) = self.entries.last_mut()
            && last.1 == child
        {
            last.0 = self.seq;
            return;
        }
        if self.entries.len() >= CHILD_LOG {
            self.floor = self.entries.remove(0).0;
        }
        self.entries.push((self.seq, child));
    }

    /// The sequence number of the latest change.
    const fn seq(&self) -> u64 {
        self.seq
    }

    /// The children changed after `seq`, or `None` when the log no longer reaches back
    /// that far.
    /// Whether none of `children` changed after `seq` (`false` when the log no longer
    /// reaches back that far), with the changes after the last `seq` asked about memoized
    /// in `memo`.
    fn unchanged_since(
        &self,
        seq: u64,
        (children, (low, high)): (&[BoxId], (u32, u32)),
        memo: &mut Option<(u64, Option<Vec<BoxId>>)>,
    ) -> bool {
        if memo.as_ref().is_none_or(|(at, _)| *at != seq) {
            *memo = Some((seq, self.changed_since(seq)));
        }
        memo.as_ref()
            .and_then(|(_, changed)| changed.as_ref())
            .is_some_and(|changed| {
                changed
                    .iter()
                    .all(|child| child.0 < low || child.0 > high || !children.contains(child))
            })
    }

    fn changed_since(&self, seq: u64) -> Option<Vec<BoxId>> {
        (seq >= self.floor).then(|| {
            self.entries
                .iter()
                .filter(|&&(at, _)| at > seq)
                .map(|&(_, child)| child)
                .collect()
        })
    }
}

/// What one run of children did to its container's flow.
#[derive(Debug)]
pub struct GroupFlow {
    /// The children of the run.
    children: Box<[BoxId]>,
    /// The smallest and largest of their ids.
    bounds: (u32, u32),
    /// Whether no child's size depends on the containing block's height (the run lays
    /// out the same in a containing block of another height).
    height_free: bool,
    /// The run's record, when it can be replayed.
    flow: Option<Flow>,
    /// The children's own records.
    flows: Vec<Arc<ChildFlow>>,
}

/// The group records of a container for the last few containing blocks, each with the
/// [`ChildLog`] sequence number its children were last known unchanged at.
#[derive(Debug, Clone, Default)]
pub struct GroupRecords {
    /// Per containing block: the container's child list stamp and the runs.
    records: Vec<(FlowKey, u64, Runs)>,
}

/// One run's record, with the [`ChildLog`] sequence number its children were last known
/// unchanged at.
type Run = (u64, Arc<GroupFlow>);

/// The run records of one flow.
type Runs = Vec<Run>;

impl GroupRecords {
    fn get(&self, key: FlowKey) -> Option<(&[Run], u64)> {
        self.records
            .iter()
            .find(|(k, _, _)| *k == key)
            .map(|(_, stamp, records)| (records.as_slice(), *stamp))
    }

    /// The records of the latest containing block differing from `key` in height alone.
    fn compatible(&self, key: FlowKey) -> Option<(&[Run], u64)> {
        self.records
            .iter()
            .rev()
            .find(|(k, _, _)| k.same_but_height(&key))
            .map(|(_, stamp, records)| (records.as_slice(), *stamp))
    }

    fn put(&mut self, key: FlowKey, stamp: u64, records: Runs) {
        self.records.retain(|(k, _, _)| *k != key);
        if self.records.len() >= FLOW_RECORDS {
            self.records.remove(0);
        }
        self.records.push((key, stamp, records));
    }
}

/// Where the run starting at `start` ends: after a child whose id hashes to a boundary,
/// or after `4 * size` children.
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

/// Whether a run ends after `child`.
fn boundary(child: BoxId, size: usize) -> bool {
    mix(child.0).is_multiple_of(u64::try_from(size).unwrap_or(u64::MAX))
}

/// The run starting at `start`: an old run in `window` (the old runs after the last one
/// matched) whose children start there and that ended at a boundary is the same run, found
/// without hashing its children; else the run is found from the ids. Returns its end and
/// the position in `window` of the old run with the same children, if any.
fn next_run(
    children: &[BoxId],
    start: usize,
    size: usize,
    window: &[&[BoxId]],
) -> (usize, Option<usize>) {
    let rest = &children[start..];
    if let Some(skip) = window
        .iter()
        .position(|old| rest.starts_with(old) && ends_run(old, size))
    {
        return (start + window[skip].len(), Some(skip));
    }
    let end = run_end(children, start, size);
    let ids = &children[start..end];
    (end, window.iter().position(|old| *old == ids))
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
    let now = log.seq();
    // Records of another height apply to the runs whose children do not depend on it.
    let ((old, old_stamp), exact) = previous.get(key).map_or_else(
        || (previous.compatible(key).unwrap_or((&[], 0)), false),
        |old| (old, true),
    );
    let container_box = tree.get(container);
    let children = &container_box.children;
    // The same child list: the same runs, in order, found without looking at the ids.
    let same = old_stamp == container_box.stamp();
    let mut records = Vec::new();
    let mut cursor = 0;
    let mut memo = None;
    let mut start = 0;
    while start < children.len() {
        let window = old
            .get(cursor..)
            .map_or(&[][..], |rest| &rest[..rest.len().min(4)]);
        let (end, matched) = match window.first() {
            Some((_, group)) if same && start + group.children.len() <= children.len() => {
                (start + group.children.len(), Some(0))
            }
            _ => {
                let mut candidates: [&[BoxId]; 4] = [&[]; 4];
                for (slot, (_, group)) in candidates.iter_mut().zip(window) {
                    *slot = &group.children;
                }
                next_run(children, start, size, &candidates[..window.len()])
            }
        };
        let ids = &children[start..end];
        start = end;
        if let Some(skip) = matched {
            let (seq, group) = &window[skip];
            cursor += skip + 1;
            if (exact || group.height_free)
                && log.unchanged_since(*seq, (ids, group.bounds), &mut memo)
                && let Some(flow) = &group.flow
                && super::block::replay_flow(e, flow, bfc, out)
            {
                records.push((now, Arc::clone(group)));
                continue;
            }
        }
        // Flow the run child by child, with the child records of the old runs nearby.
        let nearby: Vec<Arc<ChildFlow>> = match matched {
            _ if !exact => Vec::new(),
            Some(skip) => window[skip].1.flows.clone(),
            None => window
                .iter()
                .take(2)
                .flat_map(|(_, group)| group.flows.iter().cloned())
                .collect(),
        };
        if matched.is_none()
            && let Some(skip) = window
                .iter()
                .position(|(_, group)| group.children.last() == ids.last())
        {
            cursor += skip + 1;
        }
        let start = FlowStart::new(bfc);
        let origin = Point::new(0.0, start.pos());
        let mut part = FlowOut::default();
        let flows = super::block::flow_children(e, ids, (&nearby, true), bfc, cb, &mut part);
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
        let flow = start.finish(bfc, &part);
        out.append(&mut part);
        let height_free = ids
            .iter()
            .all(|&child| !super::block::depends_on_height(tree.get(child)));
        records.push((
            now,
            Arc::new(GroupFlow {
                children: ids.into(),
                bounds: id_bounds(ids),
                height_free,
                flow,
                flows,
            }),
        ));
    }
    let mut kept = previous;
    kept.put(key, container_box.stamp(), records);
    e.cache[container.index()].groups = kept;
}

/// What one run of children contributes to its container's intrinsic inline size, when it
/// holds no floats: the largest contribution, and the first child's when it establishes an
/// independent formatting context (which adds the float run before it at max-content).
#[derive(Debug)]
pub struct IntrinsicGroup {
    children: Box<[BoxId]>,
    bounds: (u32, u32),
    best: f32,
    first: Option<f32>,
    /// Whether the run holds an in-flow child (which ends the float run before it).
    resets: bool,
}

/// The intrinsic group summaries of a container, per constraint, each with the
/// [`ChildLog`] sequence number its children were last known unchanged at.
#[derive(Debug, Clone, Default)]
pub struct IntrinsicGroups {
    groups: [Vec<(u64, Arc<IntrinsicGroup>)>; 2],
    /// The container's child list stamp the summaries were made at.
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
    let same_list = cache.intrinsic_groups.stamps[slot] == tree.get(id).stamp();
    let mut gaps = false;
    let log = cache.child_log.clone();
    let now = log.seq();
    let children = &tree.get(id).children;
    let mut kept = Vec::new();
    let mut cursor = 0;
    let mut memo = None;
    let mut best: f32 = 0.0;
    let mut float_run: f32 = 0.0;
    let mut start = 0;
    while start < children.len() {
        let window = old
            .get(cursor..)
            .map_or(&[][..], |rest| &rest[..rest.len().min(4)]);
        let (end, same) = match window.first() {
            Some((_, group)) if same_list && start + group.children.len() <= children.len() => {
                (start + group.children.len(), Some(0))
            }
            _ => {
                let mut candidates: [&[BoxId]; 4] = [&[]; 4];
                for (slot, (_, group)) in candidates.iter_mut().zip(window) {
                    *slot = &group.children;
                }
                next_run(children, start, size, &candidates[..window.len()])
            }
        };
        let ids = &children[start..end];
        start = end;
        if let Some(skip) = same {
            cursor += skip + 1;
        }
        let reused = same.filter(|&skip| {
            log.unchanged_since(window[skip].0, (ids, window[skip].1.bounds), &mut memo)
        });
        let summary = reused.map_or_else(
            || summarize(e, ids, constraint).map(Arc::new),
            |skip| Some(Arc::clone(&window[skip].1)),
        );
        if let Some(group) = summary {
            // No floats: the float run before applies to the first child only.
            if let Some(first) = group.first {
                best = best.max(float_run + first);
            }
            if group.resets {
                float_run = 0.0;
            }
            best = best.max(group.best);
            kept.push((now, group));
        } else {
            // No summary: the runs kept do not cover the children.
            gaps = true;
            for &child in ids {
                contribute(e, child, constraint, &mut best, &mut float_run);
            }
        }
    }
    let stamp = tree.get(id).stamp();
    let summaries = &mut e.cache[id.index()].intrinsic_groups;
    summaries.groups[slot] = kept;
    summaries.stamps[slot] = if gaps { 0 } else { stamp };
    best
}

/// The summary of a run without floats, or `None` when it holds one.
fn summarize(e: &mut Engine<'_>, ids: &[BoxId], constraint: Constraint) -> Option<IntrinsicGroup> {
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
    Some(IntrinsicGroup {
        children: ids.into(),
        bounds: id_bounds(ids),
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
