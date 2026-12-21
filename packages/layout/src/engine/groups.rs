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
        children: &[BoxId],
        memo: &mut Option<(u64, Option<Vec<BoxId>>)>,
    ) -> bool {
        if memo.as_ref().is_none_or(|(at, _)| *at != seq) {
            *memo = Some((seq, self.changed_since(seq)));
        }
        memo.as_ref()
            .and_then(|(_, changed)| changed.as_ref())
            .is_some_and(|changed| changed.iter().all(|child| !children.contains(child)))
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
    records: Vec<(FlowKey, Runs)>,
}

/// The run records of one flow, each with its [`ChildLog`] sequence number.
type Runs = Vec<(u64, Arc<GroupFlow>)>;

impl GroupRecords {
    fn get(&self, key: FlowKey) -> Option<&[(u64, Arc<GroupFlow>)]> {
        self.records
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, records)| records.as_slice())
    }

    /// The records of the latest containing block differing from `key` in height alone.
    fn compatible(&self, key: FlowKey) -> Option<&[(u64, Arc<GroupFlow>)]> {
        self.records
            .iter()
            .rev()
            .find(|(k, _)| k.same_but_height(&key))
            .map(|(_, records)| records.as_slice())
    }

    fn put(&mut self, key: FlowKey, records: Vec<(u64, Arc<GroupFlow>)>) {
        self.records.retain(|(k, _)| *k != key);
        if self.records.len() >= FLOW_RECORDS {
            self.records.remove(0);
        }
        self.records.push((key, records));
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
    let (old, exact) = previous.get(key).map_or_else(
        || (previous.compatible(key).unwrap_or(&[]), false),
        |old| (old, true),
    );
    let children = &tree.get(container).children;
    let mut records = Vec::new();
    let mut cursor = 0;
    let mut memo = None;
    let mut start = 0;
    while start < children.len() {
        let window = old
            .get(cursor..)
            .map_or(&[][..], |rest| &rest[..rest.len().min(4)]);
        let mut candidates: [&[BoxId]; 4] = [&[]; 4];
        for (slot, (_, group)) in candidates.iter_mut().zip(window) {
            *slot = &group.children;
        }
        let (end, matched) = next_run(children, start, size, &candidates[..window.len()]);
        let ids = &children[start..end];
        start = end;
        if let Some(skip) = matched {
            let (seq, group) = &window[skip];
            cursor += skip + 1;
            if (exact || group.height_free)
                && log.unchanged_since(*seq, ids, &mut memo)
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
                height_free,
                flow,
                flows,
            }),
        ));
    }
    let mut kept = previous;
    kept.put(key, records);
    e.cache[container.index()].groups = kept;
}

/// What one run of children contributes to its container's intrinsic inline size, when it
/// holds no floats: the largest contribution, and the first child's when it establishes an
/// independent formatting context (which adds the float run before it at max-content).
#[derive(Debug)]
pub struct IntrinsicGroup {
    children: Box<[BoxId]>,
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
        let mut candidates: [&[BoxId]; 4] = [&[]; 4];
        for (slot, (_, group)) in candidates.iter_mut().zip(window) {
            *slot = &group.children;
        }
        let (end, same) = next_run(children, start, size, &candidates[..window.len()]);
        let ids = &children[start..end];
        start = end;
        let reused = same.filter(|&skip| log.unchanged_since(window[skip].0, ids, &mut memo));
        let summary = reused.map_or_else(
            || summarize(e, ids, constraint).map(Arc::new),
            |skip| {
                cursor += skip + 1;
                Some(Arc::clone(&window[skip].1))
            },
        );
        match summary {
            Some(group) => {
                // No floats: the float run before applies to the first child only.
                if let Some(first) = group.first {
                    best = best.max(float_run + first);
                }
                if group.resets {
                    float_run = 0.0;
                }
                best = best.max(group.best);
                kept.push((now, group));
            }
            None => {
                for &child in ids {
                    contribute(e, child, constraint, &mut best, &mut float_run);
                }
            }
        }
    }
    e.cache[id.index()].intrinsic_groups.groups[slot] = kept;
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
