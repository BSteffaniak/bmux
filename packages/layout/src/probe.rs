//! Stage boundaries for benchmarks.
//!
//! A host-installed hook hears when each stage of laying out and painting a document starts
//! and ends, so a benchmark can attribute deterministic counts (instructions retired,
//! allocator calls) to stages instead of timing them. Nothing listens unless a benchmark
//! installs a hook ([`install`]); a stage boundary then costs one atomic load.

use std::sync::OnceLock;

/// A stage of laying out and painting a document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Stage {
    /// A whole request to a page (`bmux_html` runs each on the page's thread): what the
    /// stages below it are parts of.
    Job,
    /// Laying out the box tree ([`crate::LayoutTree::layout_with_scroll`] and
    /// [`crate::LayoutTree::layout_into`], before the fragment tree).
    Layout,
    /// Building or updating the fragment tree from a layout.
    FragmentTree,
    /// Building display list items from fragments (`bmux_paint`).
    Items,
    /// Projecting display items onto cells (`bmux_paint`'s cell painter, the paint pass).
    Projection,
    /// The cell painter's metadata pass (focus targets, anchors, links).
    Metadata,
    /// Fragmenting laid-out content (`crate::fragmentation`): break points, column
    /// balancing and cutting, in multi-column layout and pagination.
    Fragmentation,
}

impl Stage {
    /// Every stage, in the order a layout and paint run them.
    pub const ALL: [Self; 7] = [
        Self::Job,
        Self::Layout,
        Self::FragmentTree,
        Self::Items,
        Self::Projection,
        Self::Metadata,
        Self::Fragmentation,
    ];

    /// A short lowercase name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Job => "job",
            Self::Layout => "layout",
            Self::FragmentTree => "fragtree",
            Self::Items => "items",
            Self::Projection => "projection",
            Self::Metadata => "metadata",
            Self::Fragmentation => "fragment",
        }
    }
}

/// The hook: called with a stage and `true` when it starts, `false` when it ends.
pub type Hook = fn(Stage, bool);

static HOOK: OnceLock<Hook> = OnceLock::new();

/// Install the process's stage hook (benchmarks only); the first installed one stays.
pub fn install(hook: Hook) {
    let _ = HOOK.set(hook);
}

/// A stage under way: tells the hook it started, and that it ended when dropped.
#[must_use = "the stage ends when the guard drops"]
pub struct Guard(Option<(Hook, Stage)>);

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some((hook, stage)) = self.0 {
            hook(stage, false);
        }
    }
}

/// Start `stage` (it ends when the returned guard drops).
pub fn stage(stage: Stage) -> Guard {
    let hook = HOOK.get().copied();
    if let Some(hook) = hook {
        hook(stage, true);
    }
    Guard(hook.map(|hook| (hook, stage)))
}
