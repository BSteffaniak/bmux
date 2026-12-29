//! The process's one context: made on demand, given up when lost or wrong, tried again.

use crate::{
    ContextId, ContextOptions, CreateError, Created, GpuContext, WindowSurface, WindowTarget,
};
use bmux_render_policy::{AdapterRequest, Power, choose};
use std::collections::BTreeMap;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// When to try the GPU again after it failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// The wait after the first failure; it doubles with every further one.
    pub first: Duration,
    /// The longest wait.
    pub longest: Duration,
    /// Failures in a row after which the GPU is left alone for the session.
    pub attempts: u32,
    /// A context that lived this long clears the failures before it.
    pub stable: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            first: Duration::from_secs(2),
            longest: Duration::from_secs(120),
            attempts: 6,
            stable: Duration::from_secs(300),
        }
    }
}

impl RetryPolicy {
    /// The wait after `failures` failures in a row; `None` gives up.
    #[must_use]
    pub fn wait_after(&self, failures: u32) -> Option<Duration> {
        if failures >= self.attempts {
            return None;
        }
        let doublings = failures.saturating_sub(1).min(31);
        Some(self.first.saturating_mul(1 << doublings).min(self.longest))
    }
}

/// How the shared GPU is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Health {
    /// Nobody has asked for it.
    Unused,
    /// A context is live.
    Ready,
    /// It failed for this reason and will be tried again after this long, when asked for.
    Waiting(String, Duration),
    /// It is left alone for the session, for this reason.
    GivenUp(String),
}

/// Why a renderer gets no context now. It draws on the CPU, and may ask again any time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unavailable {
    /// The GPU failed; asking again before this long has passed changes nothing.
    RetryIn(String, Duration),
    /// The GPU is left alone for the session.
    GivenUp(String),
    /// This renderer's self-check failed on the GPU, so it stays on the CPU this session.
    CheckFailed(String),
}

impl fmt::Display for Unavailable {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RetryIn(why, wait) => {
                write!(
                    formatter,
                    "{why}; trying again in {}s",
                    wait.as_secs().max(1)
                )
            }
            Self::GivenUp(why) => write!(formatter, "{why}; not trying again this session"),
            Self::CheckFailed(why) => {
                write!(formatter, "self-check failed: {why}; not used this session")
            }
        }
    }
}

impl std::error::Error for Unavailable {}

/// The outcome of one renderer's self-check on one adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelfCheck {
    /// The renderer.
    pub renderer: String,
    /// The adapter it ran on.
    pub adapter: String,
    /// What differed; `None` when the check passed.
    pub failure: Option<String>,
}

impl SelfCheck {
    fn outcome(&self) -> Result<(), Unavailable> {
        self.failure.as_ref().map_or(Ok(()), |failure| {
            Err(Unavailable::CheckFailed(failure.clone()))
        })
    }
}

/// A texture one renderer made for another to draw. It works only on the context that made
/// it; the holder keeps it until the GPU is done with it.
#[derive(Debug, Clone)]
pub struct SharedTexture {
    /// The texture.
    pub texture: wgpu::Texture,
    /// A view of all of it.
    pub view: wgpu::TextureView,
    /// Changes whenever the contents do.
    pub generation: u64,
    /// The context it belongs to.
    pub context: ContextId,
}

#[derive(Default)]
struct State {
    contexts: Vec<(GpuContext, Instant)>,
    /// Requests no adapter fits. Adapters do not appear while a process runs, so these are
    /// not tried again.
    refused: Vec<(AdapterRequest, String)>,
    failures: u32,
    failed: Option<(String, Instant)>,
    /// Keyed by adapter identity and renderer.
    checks: BTreeMap<(String, String), SelfCheck>,
    high_power: bool,
}

/// The GPU context every renderer of a process shares.
///
/// The first renderer to ask decides the adapter, except that a wish for high power
/// ([`Self::prefer`]) made before then counts too. A later renderer gets the same context
/// unless its settings rule that adapter out (it names another, or excludes this one): then
/// it gets a context of its own, and cannot share textures. A lost context is dropped and
/// made again no sooner than the [`RetryPolicy`] allows, when a renderer asks.
#[derive(Default)]
pub struct SharedGpu {
    retry: RetryPolicy,
    state: Mutex<State>,
    /// Held while a context is made, which loads drivers and takes a while; `state` is not.
    creating: Mutex<()>,
}

impl fmt::Debug for SharedGpu {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SharedGpu")
            .field("retry", &self.retry)
            .field("health", &self.health())
            .finish_non_exhaustive()
    }
}

impl SharedGpu {
    /// A shared GPU of its own, for tests and for processes with unusual needs.
    #[must_use]
    pub fn new(retry: RetryPolicy) -> Self {
        Self {
            retry,
            state: Mutex::default(),
            creating: Mutex::new(()),
        }
    }

    /// The process's. Touches no driver until [`Self::acquire`].
    #[must_use]
    pub fn process() -> &'static Self {
        static PROCESS: std::sync::LazyLock<SharedGpu> =
            std::sync::LazyLock::new(SharedGpu::default);
        &PROCESS
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Wishes for `power` before the context exists. High wins over low, whoever asks; once
    /// there is a context this counts only for the next one.
    pub fn prefer(&self, power: Power) {
        if power == Power::High {
            self.state().high_power = true;
        }
    }

    /// The live context, if there is one: the first made, when there are several. Never makes
    /// one.
    #[must_use]
    pub fn current(&self) -> Option<GpuContext> {
        let mut state = self.state();
        self.notice_loss(&mut state);
        state.contexts.first().map(|(context, _)| context.clone())
    }

    /// Every live context, the first made first. Never makes one.
    #[must_use]
    pub fn contexts(&self) -> Vec<GpuContext> {
        let mut state = self.state();
        self.notice_loss(&mut state);
        let contexts = state.contexts.iter();
        let contexts = contexts.map(|(context, _)| context.clone()).collect();
        drop(state);
        contexts
    }

    /// The live context `request` allows, or a new one on the adapter it picks. Blocks while drivers
    /// load.
    ///
    /// # Errors
    ///
    /// * The GPU failed and it is too soon to try again, it is given up on, or `renderer`'s
    ///   self-check failed on it.
    pub fn acquire(
        &self,
        renderer: &str,
        request: &AdapterRequest,
        options: &ContextOptions,
    ) -> Result<GpuContext, Unavailable> {
        self.acquire_for_window(renderer, request, options, None)
            .map(|created| created.context)
    }

    /// As [`Self::acquire`], for a renderer that draws to a window: the surface comes with
    /// the context. A live context whose adapter cannot draw to the window is an error, as
    /// other renderers hold it.
    ///
    /// # Errors
    ///
    /// * As [`Self::acquire`], or the live context cannot draw to the window.
    pub fn acquire_for_window(
        &self,
        renderer: &str,
        request: &AdapterRequest,
        options: &ContextOptions,
        window: Option<&WindowTarget<'_>>,
    ) -> Result<Created, Unavailable> {
        let _creating = self.creating.lock().unwrap_or_else(PoisonError::into_inner);
        let power = {
            let mut state = self.state();
            self.notice_loss(&mut state);
            let live = state
                .contexts
                .iter()
                .find(|(context, _)| allows(request, context))
                .map(|(context, _)| context.clone());
            if let Some(context) = live {
                Self::refuse_failed_check(&state, &context, renderer)?;
                drop(state);
                return on_window(context, window);
            }
            if let Some((_, why)) = state.refused.iter().find(|(refused, _)| refused == request) {
                return Err(Unavailable::GivenUp(why.clone()));
            }
            if let Some((why, at)) = &state.failed {
                let Some(wait) = self.retry.wait_after(state.failures) else {
                    return Err(Unavailable::GivenUp(why.clone()));
                };
                let waited = at.elapsed();
                if waited < wait {
                    return Err(Unavailable::RetryIn(
                        why.clone(),
                        wait.saturating_sub(waited),
                    ));
                }
            }
            if state.high_power {
                Power::High
            } else {
                request.power
            }
        };
        let wanted = AdapterRequest {
            power,
            ..request.clone()
        };
        let created = GpuContext::create(&wanted, options, window);
        match created {
            Ok(created) => {
                let context = &created.context;
                let mut state = self.state();
                state.contexts.push((context.clone(), Instant::now()));
                state.failed = None;
                Self::refuse_failed_check(&state, context, renderer)?;
                drop(state);
                Ok(created)
            }
            Err(CreateError::NoAdapter(none)) => {
                switchy_log::warn!("no GPU for {renderer}: {none}");
                let refused = (request.clone(), none.reason.clone());
                self.state().refused.push(refused);
                Err(Unavailable::GivenUp(none.reason))
            }
            Err(error) => Err(self.note_failure(&error)),
        }
    }

    fn note_failure(&self, error: &CreateError) -> Unavailable {
        let why = error.to_string();
        let mut state = self.state();
        state.failures += 1;
        let failures = state.failures;
        state.failed = Some((why.clone(), Instant::now()));
        drop(state);
        switchy_log::warn!("GPU unavailable: {why}");
        self.retry.wait_after(failures).map_or_else(
            || Unavailable::GivenUp(why.clone()),
            |wait| Unavailable::RetryIn(why.clone(), wait),
        )
    }

    /// Drops a context whose device is gone and starts the wait before the next.
    fn notice_loss(&self, state: &mut State) {
        for (context, born) in state
            .contexts
            .extract_if(.., |(context, _)| context.is_lost())
            .collect::<Vec<_>>()
        {
            if born.elapsed() >= self.retry.stable {
                state.failures = 0;
            }
            state.failures += 1;
            let why = format!(
                "the GPU device was lost ({})",
                context.lost_reason().unwrap_or_default()
            );
            switchy_log::warn!("{}: {why}", context.info());
            state.failed = Some((why, Instant::now()));
        }
    }

    fn refuse_failed_check(
        state: &State,
        context: &GpuContext,
        renderer: &str,
    ) -> Result<(), Unavailable> {
        let key = (context.info().identity(), renderer.to_owned());
        state.checks.get(&key).map_or(Ok(()), SelfCheck::outcome)
    }

    /// Runs `check` once per session for `renderer` on the context's adapter: it draws
    /// something on the GPU and on the CPU and says how they differ, if they do. After a
    /// failure (or a panic) [`Self::acquire`] refuses `renderer` this adapter; other
    /// renderers keep it. A device lost during the check counts as lost, not as wrong, and
    /// the check runs again on the next one.
    ///
    /// # Errors
    ///
    /// * The check failed, now or earlier in the session, or the device was lost.
    pub fn self_check(
        &self,
        renderer: &str,
        context: &GpuContext,
        check: impl FnOnce(&GpuContext) -> Result<(), String>,
    ) -> Result<(), Unavailable> {
        let key = (context.info().identity(), renderer.to_owned());
        let done = self.state().checks.get(&key).map(SelfCheck::outcome);
        if let Some(outcome) = done {
            return outcome;
        }
        let result = catch_unwind(AssertUnwindSafe(|| check(context)))
            .unwrap_or_else(|_| Err("the check panicked".into()));
        if context.is_lost() {
            let why = context.lost_reason().unwrap_or_default();
            let mut state = self.state();
            self.notice_loss(&mut state);
            let failures = state.failures.max(1);
            drop(state);
            let wait = self
                .retry
                .wait_after(failures)
                .unwrap_or(self.retry.longest);
            return Err(Unavailable::RetryIn(why, wait));
        }
        let failure = result.err();
        if let Some(failure) = &failure {
            switchy_log::warn!(
                "{renderer} does not use {} this session: its self-check failed: {failure}",
                context.info()
            );
        }
        self.state().checks.insert(
            key,
            SelfCheck {
                renderer: renderer.to_owned(),
                adapter: context.info().to_string(),
                failure: failure.clone(),
            },
        );
        failure.map_or(Ok(()), |failure| Err(Unavailable::CheckFailed(failure)))
    }

    /// Every self-check run this session, for diagnostics.
    #[must_use]
    pub fn checks(&self) -> Vec<SelfCheck> {
        self.state().checks.values().cloned().collect()
    }

    /// How the GPU is, for diagnostics.
    #[must_use]
    pub fn health(&self) -> Health {
        let mut state = self.state();
        self.notice_loss(&mut state);
        if !state.contexts.is_empty() {
            return Health::Ready;
        }
        match &state.failed {
            None => Health::Unused,
            Some((why, at)) => self.retry.wait_after(state.failures).map_or_else(
                || Health::GivenUp(why.clone()),
                |wait| Health::Waiting(why.clone(), wait.saturating_sub(at.elapsed())),
            ),
        }
    }

    /// How often in a row the GPU failed (was lost, or gave no device). A renderer that has no
    /// CPU path may fall back to a software adapter after a few.
    #[must_use]
    pub fn failures(&self) -> u32 {
        let mut state = self.state();
        self.notice_loss(&mut state);
        state.failures
    }

    /// Forgets failures and failed checks, so the GPU is tried afresh: for a changed
    /// configuration or a user's request.
    pub fn reset(&self) {
        let mut state = self.state();
        state.failures = 0;
        state.failed = None;
        state.refused.clear();
        state.checks.clear();
    }
}

/// Whether `request` can use the adapter of a context that already exists. Preferences such
/// as power do not rule one out.
fn allows(request: &AdapterRequest, context: &GpuContext) -> bool {
    choose(std::slice::from_ref(context.info()), request, |_| true).is_ok()
}

/// Puts a window on a context that already exists.
fn on_window(
    context: GpuContext,
    window: Option<&WindowTarget<'_>>,
) -> Result<Created, Unavailable> {
    let surface = window
        .map(|window| (window.surface)(context.instance()))
        .transpose()
        .map_err(|error| Unavailable::GivenUp(error.to_string()))?
        .map(WindowSurface::new);
    if let Some(surface) = &surface
        && !context.adapter().is_surface_supported(surface)
    {
        return Err(Unavailable::GivenUp(format!(
            "{} cannot draw to this window",
            context.info()
        )));
    }
    Ok(Created { context, surface })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_double_up_to_the_longest_and_end() {
        let policy = RetryPolicy {
            first: Duration::from_secs(2),
            longest: Duration::from_secs(10),
            attempts: 5,
            stable: Duration::from_secs(60),
        };
        let waits: Vec<Option<u64>> = (1..=5)
            .map(|failures| policy.wait_after(failures).map(|wait| wait.as_secs()))
            .collect();
        assert_eq!(waits, [Some(2), Some(4), Some(8), Some(10), None]);
    }
}
