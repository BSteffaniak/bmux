//! Styles of a whole tree, worked out by several threads.
//!
//! The style of an element depends on those above it, on the rules, and on nothing that another
//! element has. So the calling thread styles the top of the tree and leaves what is below,
//! in parts of some hundred elements, to the threads of a pool: each takes the next part when it
//! is done with one. A part starts from copies of what is above it (styles are shared, so that is
//! a few pointers), and its styles are put with the others at the end. They are the same as those
//! of one thread, other than that elements in different parts may have equal styles where one
//! thread has them share one.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use super::{
    ContainerSizes, ElementStyles, Forced, Frame, Kept, NoContainers, RestyleStats, StyleMap,
    StyledElement, Stylist, Walk, top_of,
};
use crate::selectors::bloom::BloomFilter;

/// Trees with fewer elements are styled by the calling thread: it takes less time than to start
/// others.
const MIN_ELEMENTS: usize = 400;
/// Parts for each thread, so that one with a part that takes long is not waited for.
const PARTS_PER_THREAD: usize = 4;
/// Fewer elements next to each other are left to the calling thread.
const MIN_PART: usize = 24;
/// Below this many elements above each other none are left to others, which would need the
/// styles of all of them.
const MAX_DEPTH: usize = 512;

/// Runs independent work on other threads ([`Stylist::restyle_on`]).
pub trait StylePool {
    /// How many jobs run at the same time.
    fn threads(&self) -> usize;

    /// Runs every job, and returns when all have ended.
    fn run<'a>(&self, jobs: Vec<Box<dyn FnOnce() + Send + 'a>>);
}

/// Elements next to each other that are left to another thread, with all below them.
struct Part<E> {
    elements: Vec<Frame<E>>,
    above: Arc<Above>,
}

/// What is above a part.
struct Above {
    bloom: BloomFilter,
    styles: Vec<(u64, ElementStyles)>,
}

/// How a tree is split.
pub(super) struct Split<E> {
    /// How many elements are in the subtree of each element, itself included, in the order of the
    /// tree.
    sizes: Vec<usize>,
    /// The most elements of a part.
    most: usize,
    parts: Vec<Part<E>>,
}

impl<E: StyledElement> Split<E> {
    /// How to split the tree of `root` for so many threads, if that is worth it.
    fn of(root: &E, threads: usize) -> Option<Self> {
        let mut sizes = Vec::new();
        let mut open = Vec::new();
        // (`None`: the end of the last that is open.)
        let mut stack = vec![Some(root.clone())];
        while let Some(step) = stack.pop() {
            let Some(element) = step else {
                if let Some(at) = open.pop() {
                    sizes[at] = sizes.len() - at;
                }
                continue;
            };
            open.push(sizes.len());
            sizes.push(1);
            stack.push(None);
            let mut children = Vec::new();
            element.style_children(&mut children);
            stack.extend(children.into_iter().rev().map(Some));
        }
        (threads > 1 && sizes.len() >= MIN_ELEMENTS).then(|| Self {
            most: sizes.len() / (threads * PARTS_PER_THREAD),
            sizes,
            parts: Vec::new(),
        })
    }
}

/// The children of an element that was styled.
pub(super) struct Below<E> {
    pub children: Vec<E>,
    pub forced: Forced,
    pub parent: u64,
    /// Which one of the tree the element is.
    pub at: usize,
}

impl<E: StyledElement> Below<E> {
    /// Puts the children on the `stack` of the walk, other than those that are left to others.
    pub fn enter(
        self,
        stack: &mut Vec<Frame<E>>,
        split: Option<&mut Split<E>>,
        bloom: &BloomFilter,
        map: &StyleMap,
    ) {
        let (forced, parent) = (self.forced, Some(self.parent));
        let Some(split) = split.filter(|_| stack.len() < MAX_DEPTH) else {
            // (Where nothing is split below, their places do not matter.)
            let enter = |child| Frame::Enter(child, forced, parent, usize::MAX);
            stack.extend(self.children.into_iter().rev().map(enter));
            return;
        };
        let mut above = None;
        let (mut stay, mut part, mut size) = (Vec::new(), Vec::new(), 0_usize);
        let mut at = self.at.saturating_add(1);
        let mut end = |part: &mut Vec<Frame<E>>, stay: &mut Vec<Frame<E>>, size: usize| {
            if size < MIN_PART {
                stay.append(part);
                return;
            }
            let above = above.get_or_insert_with(|| {
                // (What is open is what is above, this element included.)
                let open = stack.iter().filter_map(|frame| match frame {
                    Frame::Exit(element) => Some(element.opaque_id()),
                    Frame::Enter(..) => None,
                });
                let styles = open.filter_map(|id| Some((id, map.styles.get(&id)?.clone())));
                Arc::new(Above {
                    bloom: bloom.clone(),
                    styles: styles.collect(),
                })
            });
            split.parts.push(Part {
                elements: std::mem::take(part),
                above: Arc::clone(above),
            });
        };
        for child in self.children {
            let its = split.sizes.get(at).copied().unwrap_or(usize::MAX);
            let frame = Frame::Enter(child, forced, parent, at);
            at = at.saturating_add(its);
            if size > 0 && size.saturating_add(its) > split.most {
                end(&mut part, &mut stay, std::mem::take(&mut size));
            }
            if its > split.most {
                stay.push(frame);
            } else {
                part.push(frame);
                size += its;
            }
        }
        end(&mut part, &mut stay, size);
        stack.extend(stay.into_iter().rev());
    }
}

impl Stylist {
    /// Styles as [`Self::restyle`] does, on the threads of `pool` when there is enough to do.
    pub fn restyle_on<E: StyledElement + Send + Sync>(
        &self,
        pool: &dyn StylePool,
        root: &E,
        map: &mut StyleMap,
        containers: &dyn ContainerSizes<E>,
    ) -> RestyleStats {
        self.restyle_split(pool, root, map, containers, None)
    }

    /// Styles as [`Self::restyle_without_host`] does, on the threads of `pool` when there is
    /// enough to do.
    pub fn restyle_without_host_on<E: StyledElement + Send + Sync>(
        &self,
        pool: &dyn StylePool,
        root: &E,
        map: &mut StyleMap,
        styled: &StyleMap,
        containers: &dyn ContainerSizes<E>,
    ) -> RestyleStats {
        self.restyle_split(pool, root, map, containers, Some(styled))
    }

    fn restyle_split<E: StyledElement + Send + Sync>(
        &self,
        pool: &dyn StylePool,
        root: &E,
        map: &mut StyleMap,
        containers: &dyn ContainerSizes<E>,
        with_host: Option<&StyleMap>,
    ) -> RestyleStats {
        // (Else most elements keep what they have, and which ones is not known before.)
        let is_whole = (map.full || map.styles.is_empty()) && !containers.any();
        let threads = pool.threads();
        let split = is_whole.then(|| Split::of(root, threads)).flatten();
        if split.is_some() {
            in_order(root);
        }
        let full = map.full;
        let (mut stats, split) = self.restyle_tree(root, map, containers, with_host, split);
        let parts = split.map(|split| split.parts).unwrap_or_default();
        if parts.is_empty() {
            return stats;
        }
        let root_id = top_of(root);
        let root_style = map.styles.get(&root_id).cloned();
        let styled: Vec<_> = parts.iter().map(|_| Mutex::new(None)).collect();
        let next = AtomicUsize::new(0);
        let work = || {
            let mut kept = Kept::default();
            while let Some((part, styled)) = {
                let at = next.fetch_add(1, Ordering::Relaxed);
                parts.get(at).zip(styled.get(at))
            } {
                let mut map = StyleMap::default();
                let above = part.above.styles.iter().cloned();
                map.styles.extend(above);
                map.styles
                    .extend(root_style.clone().map(|style| (root_id, style)));
                let walk = Walk {
                    containers: &NoContainers,
                    with_host,
                    full,
                    root_id,
                };
                let stack = part.elements.iter().rev().cloned().collect();
                let mut bloom = part.above.bloom.clone();
                let stats = self.walk(&walk, stack, &mut bloom, &mut map, &mut kept, None);
                map.styles.remove(&root_id);
                for (id, _) in &part.above.styles {
                    map.styles.remove(id);
                }
                *styled.lock().unwrap_or_else(PoisonError::into_inner) = Some((map, stats));
            }
        };
        let jobs =
            (0..threads.min(parts.len())).map(|_| Box::new(work) as Box<dyn FnOnce() + Send>);
        pool.run(jobs.collect());
        let styled = styled
            .into_iter()
            .filter_map(|styled| styled.into_inner().unwrap_or_else(PoisonError::into_inner));
        // (Put together at once: one after the other goes through all there are for each.)
        let mut all: Vec<(u64, ElementStyles)> =
            std::mem::take(&mut map.styles).into_iter().collect();
        for (part, its) in styled {
            if !map.pending.is_empty() {
                for id in &part.restyled {
                    map.pending.remove(id);
                }
            }
            all.extend(part.styles);
            map.restyled.extend(part.restyled);
            map.asked.extend(part.asked);
            stats.cascaded += its.cascaded;
            stats.shared += its.shared;
            stats.carried += its.carried;
            stats.skipped += its.skipped;
        }
        // (Of two of an element the last one counts, which is the new one.)
        map.styles = BTreeMap::from_iter(all);
        stats
    }
}

fn in_order<E: StyledElement>(root: &E) {
    let mut stack = vec![root.clone()];
    while let Some(element) = stack.pop() {
        element.before_parallel_restyle();
        let mut children = Vec::new();
        element.style_children(&mut children);
        stack.extend(children.into_iter().rev());
    }
}
