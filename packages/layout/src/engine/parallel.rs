//! Parallel layout: the lines of a wide container's descendants, broken on a host's thread
//! pool ahead of its (sequential) flow, and the text of a container measured there ahead of
//! its intrinsic size ([`measure_texts`]).
//!
//! Line breaking an inline formatting context without floats or atomic inlines depends on
//! its content and the containing block's width alone, and its result is cached by width
//! ([`super::inline`]). When a block container starts its flow at a width it has not flowed at, the block containers reached from it
//! through ordinary block boxes get their content width resolved the way the flow will
//! resolve it; their lines are laid out in parallel, each thread with its own forked
//! text measurer and no access to the layout cache, and stored in each container's cache. The
//! flow finds them there.
//!
//! The result is the same as without it: the flow reads cached lines only where it would
//! have laid out the same lines itself (the width it reaches matches and no float is
//! around), so a wrong guess costs only the work done ahead. A host without a pool (the
//! simulator, or one thread), a flow that stops early (progressive layout) and a container
//! with few contexts lay out on one thread.

use std::sync::atomic::{AtomicUsize, Ordering};

use super::Engine;
use super::block::resolve_flow_width;
use super::inline;
use crate::boxtree::{BoxId, BoxKind, BoxTree};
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
        // (Its flow may stop past what it shows.)
        && !(e.panes.is_some() && style.is_scroll_container())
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

/// What threads read of a page that is laid out.
#[derive(Clone, Copy)]
struct Page<'a> {
    tree: &'a BoxTree,
    config: &'a crate::LayoutConfig,
    skips: &'a crate::ContentSkips,
    viewport: crate::Viewport,
}

impl<'a> Page<'a> {
    const fn of(e: &Engine<'a>) -> Self {
        Self {
            tree: e.tree,
            config: e.config,
            skips: e.skips,
            viewport: e.viewport,
        }
    }

    /// An engine without access to the layout cache.
    fn engine<'e>(
        self,
        measurer: &'e dyn crate::text::TextMeasurer,
        stats: &'e mut LayoutStats,
    ) -> Engine<'e>
    where
        'a: 'e,
    {
        Engine {
            tree: self.tree,
            cache: &mut [],
            measurer,
            config: self.config,
            stats,
            subgrids: std::collections::BTreeMap::new(),
            viewport: self.viewport,
            resume: None,
            stop: None,
            progressive: false,
            partial: false,
            stopped: 0,
            panes: None,
            skips: self.skips,
            parallel: None,
            ahead: true,
            sizing: true,
            trash: super::Trash::default(),
            line_scratch: inline::LineScratch::default(),
            fragmenting: false,
            plan_share: None,
        }
    }
}

/// How many jobs a thread takes at a time: some are a word, others a long paragraph.
const AT_A_TIME: usize = 2;

/// The bytes of text in the inline formatting context of `id`.
fn text_len(tree: &BoxTree, id: BoxId) -> usize {
    let mut len = 0;
    let mut stack = vec![id];
    while let Some(id) = stack.pop() {
        let b = tree.get(id);
        if let BoxKind::Text(text) = &b.kind {
            len += text.len();
        }
        stack.extend(&b.children);
    }
    len
}

/// Does `job` for each of `jobs` on the pool: each thread takes the next ones when it is done
/// with some. `None` when that is not worth it, or not possible.
fn on_pool<J: Sync, R: Send>(
    e: &Engine<'_>,
    parallel: &Parallel,
    jobs: &[J],
    text_of: impl Fn(&J) -> BoxId,
    job: impl Fn(&mut Engine<'_>, &J) -> R + Sync,
) -> Option<Vec<R>> {
    let threads = parallel.pool.threads().max(1);
    if threads < 2 || jobs.len() < parallel.min_jobs.max(threads) {
        return None;
    }
    let mut text = 0;
    let _ = jobs.iter().find(|job| {
        text += text_len(e.tree, text_of(job));
        text >= parallel.min_text
    });
    if text < parallel.min_text {
        return None;
    }
    let measurers: Vec<_> = (0..threads)
        .map(|_| e.measurer.fork())
        .collect::<Option<_>>()?;
    let next = AtomicUsize::new(0);
    // Each thread hands its measurer back: what it shaped stays for later layouts.
    let mut results: Vec<_> = (0..threads).map(|_| (Vec::new(), None)).collect();
    let page = Page::of(e);
    let (next, job) = (&next, &job);
    let work = results.iter_mut().zip(measurers).map(|(result, measurer)| {
        let (out, back) = result;
        Box::new(move || {
            let mut stats = LayoutStats::default();
            let mut worker = page.engine(&*measurer, &mut stats);
            while let Some(some) = jobs.get(next.fetch_add(AT_A_TIME, Ordering::Relaxed)..)
                && !some.is_empty()
            {
                out.extend(some.iter().take(AT_A_TIME).map(|its| job(&mut worker, its)));
            }
            drop(worker);
            *back = Some(measurer);
        }) as Box<dyn FnOnce() + Send + '_>
    });
    parallel.pool.run(work.collect());
    let (results, forks): (Vec<_>, Vec<_>) = results.into_iter().unzip();
    // Every fork goes (and its share of the origin's words) before the origin takes in
    // what they learned, so the origin's words are not copied.
    let learned: Vec<_> = forks
        .into_iter()
        .flatten()
        .filter_map(crate::text::TextMeasurer::learned)
        .collect();
    for learned in learned {
        e.measurer.adopt(learned);
    }
    Some(results.into_iter().flatten().collect())
}

/// Measures the text in `container` on the pool, when there is much that was not measured: its
/// intrinsic size is about to be asked for, which depends on all of it. (A column that is as wide
/// as the article in it asks for that, say.)
pub fn measure_texts(e: &mut Engine<'_>, parallel: &Parallel, container: BoxId) {
    let tree = e.tree;
    let mut texts = Vec::new();
    let mut stack = vec![container];
    while let Some(id) = stack.pop() {
        let b = tree.get(id);
        if b.style.is_absolutely_positioned() && id != container || e.skipped(id).is_some() {
            continue;
        }
        if b.inline_content && !inline::is_prepared(&e.cache[id.index()]) {
            texts.push(id);
        }
        stack.extend(b.children.iter().rev());
    }
    let prepare = |worker: &mut Engine<'_>, &id: &BoxId| (id, inline::prepare_ahead(worker, id));
    for (id, prepared) in on_pool(e, parallel, &texts, |&id| id, prepare)
        .into_iter()
        .flatten()
    {
        inline::store_prepared(&mut e.cache[id.index()], prepared);
    }
}

/// Breaks the lines of the block containers below `container` (of content width `width`)
/// on the pool, into their caches.
pub fn warm_lines(e: &mut Engine<'_>, parallel: &Parallel, container: BoxId, width: f32) {
    let jobs: Vec<_> = plan(e, container, width)
        .into_iter()
        .map(|(id, width)| {
            let prepared = inline::cached_prepared(&e.cache[id.index()], width);
            (id, width, prepared)
        })
        .collect();
    let warm = |worker: &mut Engine<'_>, (id, width, prepared): &(BoxId, f32, _)| {
        inline::warm(worker, *id, *width, Option::clone(prepared))
    };
    for warmed in on_pool(e, parallel, &jobs, |job| job.0, warm)
        .into_iter()
        .flatten()
    {
        let id = warmed.container();
        inline::store_warmed(&mut e.cache[id.index()], warmed, &mut e.trash);
    }
}
