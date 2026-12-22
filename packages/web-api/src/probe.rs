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
