//! Playbook commands and the managed execution owner. For managed runs the
//! selected native BMUX executable is the actual executor, with a private
//! generation-fenced control/snapshot channel; that child's stdout is
//! diagnostics only, never a display transport or lifecycle acknowledgement.
/// Plugin declaration generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::plugin_manifest! {
        package: {
            schema: ::bmux_playbook_plugin_api::export_schema,
            crate_path: ::bmux_playbook_plugin_api,
        },
    }
}

mod batch;
mod drive;
mod interactive;
mod offline;
mod runner;

use std::sync::{Arc, Mutex};

use bmux_playbook_plugin_api::playbook_types::{Attempt, PlaybookError, Preparation};
use bmux_plugin_sdk::author::{self, Activation, Call, Deactivation, Declarations, Plugin};
use bmux_plugin_sdk::prelude::{NativeCommandContext, PluginCommandError};
use bmux_plugin_sdk::rt::io::HostIo;

use crate::declaration::provides::{playbook_commands, playbook_state};

pub type SandboxCleanup = fn(bool, bool, Option<u64>, Option<&str>, bool) -> bmux_error::Result<u8>;
pub type ExecutionHost = Arc<dyn bmux_playbook::host::HostAdapter>;

#[derive(Default)]
pub struct PlaybookPlugin {
    cleanup: Option<SandboxCleanup>,
    batch_host: Option<ExecutionHost>,
    interactive_host: Option<ExecutionHost>,
    runner: Arc<Mutex<runner::Owner>>,
    poller: Mutex<Option<Poller>>,
}

struct Poller {
    stop: Arc<std::sync::atomic::AtomicBool>,
    thread: std::thread::JoinHandle<()>,
}

impl Drop for PlaybookPlugin {
    fn drop(&mut self) {
        // The host drains before destruction. A defensive drop must at least
        // close the weak-owner poll loop, without claiming runner cleanup.
        if let Ok(Some(poller)) = self.poller.get_mut() {
            poller
                .stop
                .store(true, std::sync::atomic::Ordering::Release);
        }
    }
}

/// Run one synchronous command body on the host's blocking pool, inside the
/// command's callback entry. Bodies parse arguments, read playbooks, drive
/// sandboxes and make blocking host calls through their raw context; a nested
/// plugin command (the GIF export after `run`) needs the live entry.
async fn run_sync(
    cx: &Call,
    name: &'static str,
    body: impl FnOnce() -> Result<i32, PluginCommandError> + Send + 'static,
) -> author::Result<i32> {
    cx.blocking_entered(name, body).await?
}

// One handler per manifest command (BPDL `cli-command`s, raw argv); a missing
// one does not compile.
impl declaration::Commands for PlaybookPlugin {
    async fn validate(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        run_sync(cx, "validate", move || offline::run(&context)).await
    }

    async fn dry_run(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        run_sync(cx, "dry-run", move || offline::run(&context)).await
    }

    async fn diff(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        run_sync(cx, "diff", move || offline::run(&context)).await
    }

    async fn cleanup(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        let cleanup = self.cleanup;
        run_sync(cx, "cleanup", move || batch::cleanup(cleanup, &context)).await
    }

    async fn run(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        let host = self.batch_host.clone();
        run_sync(cx, "run", move || batch::run(host, &context)).await
    }

    async fn interactive(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        let host = self.interactive_host.clone();
        run_sync(cx, "interactive", move || interactive::run(host, &context)).await
    }

    async fn drive(&self, _cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        drive::run(context).await
    }
}

impl playbook_commands::v1::PlaybookCommands for PlaybookPlugin {
    async fn prepare(
        &self,
        _cx: &Call,
        input: Preparation,
    ) -> author::Result<Result<Attempt, PlaybookError>> {
        self.owned("prepare", move |owner| owner.prepare(input))
            .await
    }

    async fn start(
        &self,
        _cx: &Call,
        generation: u64,
    ) -> author::Result<Result<Attempt, PlaybookError>> {
        self.owned("start", move |owner| owner.start(generation))
            .await
    }

    async fn set_playback_speed(
        &self,
        _cx: &Call,
        generation: u64,
        speed: String,
    ) -> author::Result<Result<Attempt, PlaybookError>> {
        self.owned("set-playback-speed", move |owner| {
            owner.set_playback_speed(generation, &speed)
        })
        .await
    }

    async fn pause_script(
        &self,
        _cx: &Call,
        generation: u64,
    ) -> author::Result<Result<Attempt, PlaybookError>> {
        self.control("pause-script", generation, runner::Command::Pause)
            .await
    }

    async fn next_step(
        &self,
        _cx: &Call,
        generation: u64,
    ) -> author::Result<Result<Attempt, PlaybookError>> {
        self.control("next-step", generation, runner::Command::Step)
            .await
    }

    async fn resume_script(
        &self,
        _cx: &Call,
        generation: u64,
    ) -> author::Result<Result<Attempt, PlaybookError>> {
        self.control("resume-script", generation, runner::Command::Resume)
            .await
    }

    async fn stop(
        &self,
        _cx: &Call,
        generation: u64,
    ) -> author::Result<Result<Attempt, PlaybookError>> {
        self.control("stop", generation, runner::Command::Stop)
            .await
    }

    async fn restart(
        &self,
        _cx: &Call,
        generation: u64,
    ) -> author::Result<Result<Attempt, PlaybookError>> {
        self.owned("restart", move |owner| owner.restart(generation))
            .await
    }
}

impl playbook_state::v1::PlaybookState for PlaybookPlugin {
    async fn lookup_preparation(
        &self,
        _cx: &Call,
        request_id: String,
    ) -> author::Result<Result<Attempt, PlaybookError>> {
        self.owned("lookup-preparation", move |owner| {
            owner.lookup_preparation(&request_id)
        })
        .await
    }

    async fn status(
        &self,
        _cx: &Call,
        generation: u64,
    ) -> author::Result<Result<Attempt, PlaybookError>> {
        self.owned("status", move |owner| owner.status(generation))
            .await
    }

    async fn watch(
        &self,
        _cx: &Call,
        generation: u64,
        after_revision: u64,
    ) -> author::Result<Result<Attempt, PlaybookError>> {
        self.owned("watch", move |owner| {
            owner.watch(generation, after_revision)
        })
        .await
    }

    async fn settled(
        &self,
        _cx: &Call,
        generation: u64,
    ) -> author::Result<Result<Attempt, PlaybookError>> {
        self.owned("settled", move |owner| owner.status(generation))
            .await
    }
}

impl Plugin for PlaybookPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn playbook_commands::v1::PlaybookCommands>()
            .provide::<dyn playbook_state::v1::PlaybookState>()
            .commands::<dyn declaration::Commands>();
        // `drive` and `playbook` connect to the servers they start, and end
        // cleanly on Ctrl-C.
        d.host_io(HostIo::UnixConnect)
            .host_io(HostIo::NamedPipeConnect)
            .host_io(HostIo::Signal);
    }

    // Starting the poller only spawns its thread; nothing here suspends.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn activate(&self, _cx: &mut Activation) -> author::Result<()> {
        self.start_poller()
    }

    async fn deactivate(&self, _cx: &mut Deactivation) -> author::Result<()> {
        let runner = Arc::clone(&self.runner);
        author::blocking("playbook-drain", move || settle_shutdown(&runner)).await??;
        let poller = self
            .poller
            .lock()
            .map_err(|_| PluginCommandError::failed("playbook poller lock poisoned"))?
            .take();
        if let Some(poller) = poller {
            author::blocking("playbook-poller-join", move || stop_poller(poller)).await??;
        }
        Ok(())
    }
}

/// Ask the runner owner to shut down and wait until its runner exit and
/// sandbox cleanup are acknowledged.
fn settle_shutdown(runner: &Mutex<runner::Owner>) -> Result<(), PluginCommandError> {
    with_owner(runner, runner::Owner::request_shutdown)
        .map_err(|error| PluginCommandError::failed(format!("{error:?}")))?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let settled = with_owner(runner, runner::Owner::shutdown_settled)
            .map_err(|error| PluginCommandError::failed(format!("{error:?}")))?;
        if settled {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            return Err(PluginCommandError::failed(
                "playbook cleanup required: runner exit and sandbox cleanup not acknowledged",
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

fn stop_poller(poller: Poller) -> Result<(), PluginCommandError> {
    poller
        .stop
        .store(true, std::sync::atomic::Ordering::Release);
    poller
        .thread
        .join()
        .map_err(|_| PluginCommandError::failed("playbook poller panicked"))
}

fn with_owner<T>(
    runner: &Mutex<runner::Owner>,
    action: impl FnOnce(&mut runner::Owner) -> Result<T, String>,
) -> Result<T, PlaybookError> {
    runner
        .lock()
        .map_err(|_| "playbook owner lock poisoned".to_string())
        .and_then(|mut owner| action(&mut owner))
        .map_err(|message| PlaybookError::Rejected { message })
}

impl PlaybookPlugin {
    /// Run one owner operation on the host's blocking pool: owner work reads
    /// files, spawns runners and contends with the poller for the owner lock.
    async fn owned<T: Send + 'static>(
        &self,
        name: &'static str,
        action: impl FnOnce(&mut runner::Owner) -> Result<T, String> + Send + 'static,
    ) -> author::Result<Result<T, PlaybookError>> {
        let runner = Arc::clone(&self.runner);
        author::blocking(name, move || with_owner(&runner, action)).await
    }

    async fn control(
        &self,
        name: &'static str,
        generation: u64,
        command: runner::Command,
    ) -> author::Result<Result<Attempt, PlaybookError>> {
        self.owned(name, move |owner| owner.control(generation, command))
            .await
    }

    fn start_poller(&self) -> Result<(), PluginCommandError> {
        let mut poller = self
            .poller
            .lock()
            .map_err(|_| PluginCommandError::failed("playbook poller lock poisoned"))?;
        if poller.is_some() {
            return Err(PluginCommandError::failed("playbook already active"));
        }
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let owner = Arc::downgrade(&self.runner);
        let thread = std::thread::Builder::new()
            .name("playbook-owner".into())
            .spawn(move || {
                while !stopped.load(std::sync::atomic::Ordering::Acquire) {
                    let Some(owner) = owner.upgrade() else {
                        break;
                    };
                    if let Ok(mut owner) = owner.lock() {
                        owner.poll();
                    }
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
            })
            .map_err(|error| PluginCommandError::failed(error.to_string()))?;
        *poller = Some(Poller { stop, thread });
        Ok(())
    }

    /// The deactivation drain, synchronously: settle the owner, then stop
    /// the poller.
    #[cfg(test)]
    fn drain(&self) -> Result<(), PluginCommandError> {
        settle_shutdown(&self.runner)?;
        let poller = self
            .poller
            .lock()
            .map_err(|_| PluginCommandError::failed("playbook poller lock poisoned"))?
            .take();
        poller.map_or(Ok(()), stop_poller)
    }
}

/// Bind the caller's execution adapters: `interactive_host` for `playbook
/// interactive`, `batch_host` (with the selected runtime) for `playbook run`,
/// and `cleanup` for `playbook cleanup`.
///
/// # Panics
/// Panics if the embedded playbook declaration is invalid.
#[must_use]
pub fn with_execution_host(
    interactive_host: ExecutionHost,
    batch_host: ExecutionHost,
    cleanup: SandboxCleanup,
) -> bmux_plugin_sdk::definition::PluginDefinition {
    bmux_plugin_sdk::author::definition::<PlaybookPlugin>(
        declaration::PLUGIN_MANIFEST,
        declaration::SERVICE_CONTRACTS,
        move |_| {
            let mut plugin = PlaybookPlugin::default();
            plugin.cleanup = Some(cleanup);
            plugin.batch_host = Some(batch_host.clone());
            plugin.interactive_host = Some(interactive_host.clone());
            Ok(plugin)
        },
    )
    .expect("embedded playbook declaration must be valid")
}

bmux_plugin_sdk::plugin!(PlaybookPlugin);

#[cfg(test)]
mod lifecycle_tests {
    use super::*;

    #[test]
    fn poller_is_activation_owned_and_reactivation_is_explicit() {
        let plugin = PlaybookPlugin::default();
        plugin.start_poller().unwrap();
        assert!(plugin.start_poller().is_err());
        plugin.drain().unwrap();
        assert!(plugin.poller.lock().unwrap().is_none());
        plugin.start_poller().unwrap();
        plugin.drain().unwrap();
    }

    #[test]
    fn independent_instances_do_not_share_owner_or_tasks() {
        let first = PlaybookPlugin::default();
        let second = PlaybookPlugin::default();
        assert!(!Arc::ptr_eq(&first.runner, &second.runner));
        first.start_poller().unwrap();
        assert!(second.poller.lock().unwrap().is_none());
        first.drain().unwrap();
    }
}

#[cfg(test)]
mod canonical_metadata_tests {
    #[test]
    fn embedded_manifest_matches_definition_metadata() {
        let definition = super::plugin_definition();
        definition
            .validate()
            .expect("canonical embedded identity must validate");
    }
}
