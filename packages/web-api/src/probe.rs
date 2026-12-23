//! Phase boundaries of a scripted document for benchmarks.
//!
//! A host-installed hook hears when each phase of a document's scripts starts and ends: the
//! platform's own (making the engine and its realm, the prelude), the hosting document's
//! (`bmux_html` marks creating the document, running its scripts, ticks and teardown), and,
//! in `bmux_js` builds, the engine's (`bmux_js::probe`: compiling, decoding cached code,
//! running). A benchmark attributes deterministic counts to them, as `bmux_layout::probe`
//! does for layout and paint. Nothing listens unless a benchmark installs a hook
//! ([`install`]); a boundary then costs one atomic load.

use std::sync::OnceLock;

/// A phase of a scripted document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Phase {
    /// Making the document: parsing it and setting up its platform (`bmux_html`).
    DocumentCreate,
    /// Making the script engine and its realm, and installing the host's natives.
    Platform,
    /// Evaluating the platform prelude.
    Prelude,
    /// Running the document's scripts after its first layout (`bmux_html`).
    Scripts,
    /// A tick: due timers and animation frames (`bmux_html`).
    Tick,
    /// Dropping the document, its platform and engine (`bmux_html`).
    Teardown,
}

impl Phase {
    /// A short lowercase name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::DocumentCreate => "doc-create",
            Self::Platform => "platform",
            Self::Prelude => "prelude",
            Self::Scripts => "scripts",
            Self::Tick => "tick",
            Self::Teardown => "teardown",
        }
    }
}

/// The hook: called with a phase's name and `true` when it starts, `false` when it ends.
pub type Hook = fn(&'static str, bool);

static HOOK: OnceLock<Hook> = OnceLock::new();

/// Install the process's phase hook (benchmarks only; the first installed one stays). It
/// hears the engine's phases too in `bmux_js` builds.
pub fn install(hook: Hook) {
    let _ = HOOK.set(hook);
    #[cfg(feature = "bmux_js")]
    ::bmux_js::probe::install(engine_phase);
}

#[cfg(feature = "bmux_js")]
fn engine_phase(phase: ::bmux_js::probe::Phase, start: bool) {
    if let Some(hook) = HOOK.get() {
        hook(phase.name(), start);
    }
}

/// A phase under way: tells the hook it started, and that it ended when dropped.
#[must_use = "the phase ends when the guard drops"]
pub struct Guard(Option<(Hook, Phase)>);

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some((hook, phase)) = self.0 {
            hook(phase.name(), false);
        }
    }
}

/// Starts `phase` (until the guard drops).
pub fn phase(phase: Phase) -> Guard {
    let hook = HOOK.get().copied();
    if let Some(hook) = hook {
        hook(phase.name(), true);
    }
    Guard(hook.map(|hook| (hook, phase)))
}

/// The stage of setting up a document's platform a native call belongs to (debug builds).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Stage {
    /// The prelude's definitions: everything every document of the process sets up alike,
    /// which a realm image may capture once. Natives called here must not read the document.
    Definitions,
    /// The prelude's per-document attach stage (`__bmux.attach`): the document's URL, base,
    /// origin, frames and `document` object.
    Attach,
}

#[cfg(debug_assertions)]
thread_local! {
    /// The stage under way on this thread (documents set up on the thread that runs them).
    static STAGE: std::cell::Cell<Option<Stage>> = const { std::cell::Cell::new(None) };
}

/// The natives called since the last document's definitions stage began, on any thread
/// (hosts may run a page's scripts on a thread of their own).
#[cfg(debug_assertions)]
static NATIVE_CALLS: std::sync::Mutex<Vec<(Stage, &'static str)>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(debug_assertions)]
fn calls() -> std::sync::MutexGuard<'static, Vec<(Stage, &'static str)>> {
    NATIVE_CALLS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Records a call of the native `name` when a stage is under way (debug builds; a no-op in
/// release builds).
#[inline]
pub(crate) fn native_called(name: &'static str) {
    #[cfg(debug_assertions)]
    if let Some(stage) = STAGE.with(std::cell::Cell::get) {
        calls().push((stage, name));
    }
    #[cfg(not(debug_assertions))]
    let _ = name;
}

/// Runs `body` as `stage` of setting up a document's platform: native calls are recorded for
/// [`native_calls`] (debug builds). A definitions stage that is not nested in another stage
/// (a frame's set up while its parent attaches) starts a new log.
pub(crate) fn in_stage<T>(stage: Stage, body: impl FnOnce() -> T) -> T {
    #[cfg(debug_assertions)]
    {
        let outer = STAGE.with(|s| s.replace(Some(stage)));
        if stage == Stage::Definitions && outer.is_none() {
            calls().clear();
        }
        let result = body();
        STAGE.with(|s| s.set(outer));
        result
    }
    #[cfg(not(debug_assertions))]
    {
        let _ = stage;
        body()
    }
}

/// The natives the last document set up called, in order, with the stage of each call.
///
/// The definitions stage's must not depend on the document. Debug builds only, for a test of
/// the prelude's definitions / attach split; documents set up concurrently share the log.
#[cfg(debug_assertions)]
#[must_use]
pub fn native_calls() -> Vec<(Stage, &'static str)> {
    calls().clone()
}
