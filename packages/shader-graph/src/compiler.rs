//! Builds programs away from the thread that draws.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use bmux_gpu::{GpuContext, PipelineCacheFile};
use bmux_render_shaders::ShaderPackage;

use crate::Program;

/// How far a package's program is.
#[derive(Debug, Clone)]
pub enum Build {
    /// Waiting or being built.
    Pending,
    Ready(Arc<Program>),
    /// What the device refused.
    Failed(String),
}

#[derive(Default)]
struct State {
    /// By the package's hash.
    builds: BTreeMap<[u8; 32], Build>,
    queue: VecDeque<Arc<ShaderPackage>>,
    ended: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    more: Condvar,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A thread that builds programs for one device and picture format, and what it has built.
pub struct Compiler {
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl std::fmt::Debug for Compiler {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Compiler")
            .field("builds", &self.shared.state().builds)
            .finish_non_exhaustive()
    }
}

impl Compiler {
    /// Starts the thread. It calls `built` after each program, there. Compiled pipelines are
    /// taken from `cache` and saved to it.
    ///
    /// # Errors
    ///
    /// * The system gives no thread.
    pub fn new(
        context: GpuContext,
        format: wgpu::TextureFormat,
        cache: Option<Arc<PipelineCacheFile>>,
        built: impl Fn() + Send + 'static,
    ) -> std::io::Result<Self> {
        let shared = Arc::new(Shared::default());
        let work = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("shader-build".into())
            .spawn(move || {
                while let Some(package) = next(&work, cache.as_deref()) {
                    let program = Program::build(
                        &context,
                        &package,
                        format,
                        cache.as_deref().map(PipelineCacheFile::cache),
                    );
                    let outcome = match program {
                        Ok(program) => Build::Ready(Arc::new(program)),
                        Err(error) => Build::Failed(error),
                    };
                    // Unless nobody wants it any more.
                    if let Some(pending) = work.state().builds.get_mut(&package.hash) {
                        *pending = outcome;
                    }
                    built();
                }
            })?;
        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }

    /// The program of `package`, which is put in the queue when it is asked for first.
    #[must_use]
    pub fn program(&self, package: &Arc<ShaderPackage>) -> Build {
        let mut state = self.shared.state();
        if let Some(build) = state.builds.get(&package.hash) {
            return build.clone();
        }
        state.builds.insert(package.hash, Build::Pending);
        state.queue.push_back(Arc::clone(package));
        drop(state);
        self.shared.more.notify_one();
        Build::Pending
    }

    /// Forgets every program but those whose package `wanted` accepts by its hash.
    pub fn retain(&self, wanted: impl Fn(&[u8; 32]) -> bool) {
        let mut state = self.shared.state();
        state.builds.retain(|hash, _| wanted(hash));
        state.queue.retain(|package| wanted(&package.hash));
    }
}

impl Drop for Compiler {
    /// Waits for the program being built: the driver must not be unloaded under the thread.
    fn drop(&mut self) {
        self.shared.state().ended = true;
        self.shared.more.notify_one();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The next package to build, or `None` at the end. Saves `cache` before waiting.
fn next(shared: &Shared, cache: Option<&PipelineCacheFile>) -> Option<Arc<ShaderPackage>> {
    let mut state = shared.state();
    let mut unsaved = !state.builds.is_empty();
    loop {
        if state.ended {
            return None;
        }
        if let Some(package) = state.queue.pop_front() {
            return Some(package);
        }
        if std::mem::take(&mut unsaved)
            && let Some(cache) = cache
        {
            drop(state);
            // Only a slower next start.
            let _ = cache.save();
            state = shared.state();
            continue;
        }
        state = shared
            .more
            .wait(state)
            .unwrap_or_else(PoisonError::into_inner);
    }
}
