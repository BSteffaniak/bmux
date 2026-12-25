//! Parallel layout: the lines of a wide container's descendants, broken on a host's thread
//! pool ahead of its (sequential) flow.
//!
//! Line breaking an inline formatting context without floats or atomic inlines depends on
//! its content and the containing block's width alone, and its result is cached by width
//! ([`super::inline`]). When a block container with many children (one flowed in groups)
//! starts its flow at a width it has not flowed at, the block containers reached from it
//! through ordinary block boxes get their content width resolved the way the flow will
//! resolve it; their lines are laid out in parallel, in chunks of consecutive containers,
//! each chunk with its own forked text measurer and no access to the layout cache, and
//! stored in each container's cache in document order. The flow finds them there.
//!
//! The result is the same as without it: the flow reads cached lines only where it would
//! have laid out the same lines itself (the width it reaches matches and no float is
//! around), so a wrong guess costs only the work done ahead. A host without a pool (the
//! simulator, or one thread), a progressive layout and a container with few contexts lay
//! out on one thread.

use super::Engine;
use super::block::resolve_flow_width;
use super::inline::{self, Warmed};
use crate::boxtree::{BoxId, BoxKind};
use crate::style::StyleExt;
use crate::{LayoutStats, Parallel};

/// Whether `id` is a block container the planned flow passes through (or breaks lines in).
fn plain_block(e: &Engine<'_>, id: BoxId) -> bool {
    let b = e.tree.get(id);
    let style = &b.style;
    b.kind == BoxKind::Block
        && !b.inline_level
        && b.orthogonal.is_none()
        && !style.is_absolutely_positioned()
        && !style.is_floated()
        && style.reset.column_count.is_none()
        && style.reset.column_width.is_none()
        && e.skipped(id).is_none()
}

/// The block containers below `container` (of content width `width`) to break lines for
/// ahead, with their content widths, in document order.
fn plan(e: &mut Engine<'_>, container: BoxId, width: f32) -> Vec<(BoxId, f32)> {
    let tree = e.tree;
    let mut jobs = Vec::new();
    let mut stack: Vec<(BoxId, f32)> = tree
        .get(container)
        .children
        .iter()
        .rev()
        .map(|&child| (child, width))
        .collect();
    while let Some((id, cb_width)) = stack.pop() {
        if !plain_block(e, id) {
            continue;
        }
        let b = tree.get(id);
        let style = &b.style;
        let (border_width, _, _) = resolve_flow_width(e, id, cb_width, None, cb_width, true);
        let pb = style.padding_border(Some(cb_width)).horizontal();
        let gutter = style.scrollbar_gutter(e.config.scrollbar_width).width;
        let content = (border_width - pb - gutter).max(0.0);
        if b.inline_content {
            if !inline::lines_cached(&e.cache[id.index()], content) {
                jobs.push((id, content));
            }
            continue;
        }
        stack.extend(b.children.iter().rev().map(|&child| (child, content)));
    }
    jobs
}

/// Breaks the lines of the block containers below `container` (of content width `width`)
/// on the pool, into their caches.
pub fn warm_lines(e: &mut Engine<'_>, parallel: &Parallel, container: BoxId, width: f32) {
    let threads = parallel.pool.threads().max(1);
    if threads < 2 {
        return;
    }
    let jobs = plan(e, container, width);
    if jobs.len() < parallel.min_jobs.max(threads) {
        return;
    }
    let mut measurers = Vec::with_capacity(threads);
    for _ in 0..threads {
        let Some(measurer) = e.measurer.fork() else {
            return;
        };
        measurers.push(measurer);
    }
    let jobs: Vec<_> = jobs
        .into_iter()
        .map(|(id, width)| {
            (
                id,
                width,
                inline::cached_prepared(&e.cache[id.index()], width),
            )
        })
        .collect();
    let chunk = jobs.len().div_ceil(threads);
    let mut results: Vec<Vec<Warmed>> = (0..threads).map(|_| Vec::new()).collect();
    // Each worker hands its measurer back: what it shaped stays for later layouts.
    let mut returned: Vec<Option<Box<dyn crate::text::TextMeasurer + Send + '_>>> =
        (0..threads).map(|_| None).collect();
    {
        let (tree, config, skips, viewport) = (e.tree, e.config, e.skips, e.viewport);
        let work: Vec<Box<dyn FnOnce() + Send + '_>> = jobs
            .chunks(chunk)
            .zip(results.iter_mut().zip(returned.iter_mut()))
            .zip(measurers)
            .map(
                |((jobs, (out, back)), measurer)| -> Box<dyn FnOnce() + Send + '_> {
                    Box::new(move || {
                        let mut stats = LayoutStats::default();
                        let mut worker = Engine {
                            tree,
                            cache: &mut [],
                            measurer: &*measurer,
                            config,
                            stats: &mut stats,
                            subgrids: std::collections::BTreeMap::new(),
                            viewport,
                            resume: None,
                            stop: None,
                            progressive: false,
                            partial: false,
                            stopped: 0,
                            panes: None,
                            skips,
                            parallel: None,
                            ahead: true,
                            trash: super::Trash::default(),
                            line_scratch: inline::LineScratch::default(),
                            fragmenting: false,
                            plan_share: None,
                        };
                        for (id, width, prepared) in jobs {
                            out.push(inline::warm(&mut worker, *id, *width, prepared.clone()));
                        }
                        drop(worker);
                        *back = Some(measurer);
                    })
                },
            )
            .collect();
        parallel.pool.run(work);
    }
    // Every fork goes (and its share of the origin's words) before the origin takes in
    // what they learned, so the origin's words are not copied.
    let learned: Vec<_> = returned
        .into_iter()
        .flatten()
        .filter_map(crate::text::TextMeasurer::learned)
        .collect();
    for learned in learned {
        e.measurer.adopt(learned);
    }
    for warmed in results.into_iter().flatten() {
        let id = warmed.container();
        inline::store_warmed(&mut e.cache[id.index()], warmed, &mut e.trash);
    }
}
