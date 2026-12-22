//! Phase boundaries for benchmarks.
//!
//! A host-installed hook hears when each phase of running scripts starts and ends, so a
//! benchmark can attribute deterministic counts (instructions, cycles) to compiling, decoding
//! cached code and running it, as `bmux_layout::probe` does for layout and paint. Nothing
//! listens unless a benchmark installs a hook ([`install`]); a boundary then costs one
//! atomic load.

use std::sync::OnceLock;

/// A phase of running scripts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Phase {
    /// Getting a script's code: a code-cache lookup and load, or parsing and compiling it.
    Compile,
    /// Compiling a lazily compiled function on its first call.
    LazyCompile,
    /// Decoding a function body left in code-cache bytes on its first call.
    LazyDecode,
    /// Running script code (a script's body, or a call into script code from the host).
    Run,
}

impl Phase {
    /// A short lowercase name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Compile => "js-compile",
            Self::LazyCompile => "js-lazy-compile",
            Self::LazyDecode => "js-lazy-decode",
            Self::Run => "js-run",
        }
    }
}

/// The hook: called with a phase and `true` when it starts, `false` when it ends.
pub type Hook = fn(Phase, bool);

static HOOK: OnceLock<Hook> = OnceLock::new();

/// Install the process's phase hook (benchmarks only); the first installed one stays.
pub fn install(hook: Hook) {
    let _ = HOOK.set(hook);
}

/// A phase under way: tells the hook it started, and that it ended when dropped.
#[must_use = "the phase ends when the guard drops"]
pub struct Guard(Option<(Hook, Phase)>);

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some((hook, phase)) = self.0 {
            hook(phase, false);
        }
    }
}

/// Starts `phase` (until the guard drops).
pub fn phase(phase: Phase) -> Guard {
    let hook = HOOK.get().copied();
    if let Some(hook) = hook {
        hook(phase, true);
    }
    Guard(hook.map(|hook| (hook, phase)))
}
