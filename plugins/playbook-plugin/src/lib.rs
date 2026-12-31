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
#[cfg(feature = "simulator")]
pub use runner::simulation;

use std::time::Duration;

use bmux_playbook_plugin_api::playbook_types::{Attempt, PlaybookError, Preparation};
use bmux_plugin_sdk::author::{self, Activation, Call, Deactivation, Declarations, Plugin};
use bmux_plugin_sdk::prelude::{NativeCommandContext, PluginCommandError};
use bmux_plugin_sdk::rt::io::HostIo;
use switchy_thread::sync::atomic::{AtomicBool, Ordering};
use switchy_thread::sync::{Arc, Condvar, Mutex, PoisonError};
use switchy_thread::thread;
use switchy_time::Instant;

use crate::declaration::provides::{playbook_commands, playbook_state};

type ExecutionHost = Arc<dyn bmux_playbook::host::HostAdapter>;

#[derive(Default)]
pub struct PlaybookPlugin {
    /// The bmux running this plugin's commands; an instance a server keeps for
    /// managed runs has none, and runs none.
    host: Mutex<Option<ExecutionHost>>,
    runner: Arc<Mutex<runner::Owner>>,
    poller: Mutex<Option<Poller>>,
}

/// The thread that watches running playbooks. It sleeps while none runs;
/// whatever may have started one wakes it.
struct Poller {
    stop: Arc<AtomicBool>,
    waker: Arc<Waker>,
    thread: thread::JoinHandle<()>,
}

impl Poller {
    fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        self.waker.wake();
    }
}

/// Wakes the poller, also when it is about to sleep.
#[derive(Default)]
struct Waker {
    woken: Mutex<bool>,
    changed: Condvar,
}

impl Waker {
    fn wake(&self) {
        *self.woken.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.changed.notify_one();
    }

    /// Sleep until woken, or for as long as `limit`.
    fn sleep(&self, limit: Option<Duration>) {
        let woken = self.woken.lock().unwrap_or_else(PoisonError::into_inner);
        let mut woken = match limit {
            Some(limit) => {
                self.changed
                    .wait_timeout_while(woken, limit, |woken| !*woken)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0
            }
            None => self
                .changed
                .wait_while(woken, |woken| !*woken)
                .unwrap_or_else(PoisonError::into_inner),
        };
        *woken = false;
    }
}

impl Drop for PlaybookPlugin {
    fn drop(&mut self) {
        // The host drains before destruction. A defensive drop must at least
        // close the weak-owner poll loop, without claiming runner cleanup.
        if let Ok(Some(poller)) = self.poller.get_mut() {
            poller.stop();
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
        run_sync(cx, "cleanup", move || batch::cleanup(&context)).await
    }

    async fn run(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        batch::run(self.host()?, cx, context).await
    }

    async fn interactive(&self, _cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        interactive::run(self.host()?, context).await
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
        // `interactive` listens for the program that drives it.
        d.host_io(HostIo::UnixConnect)
            .host_io(HostIo::NamedPipeConnect)
            .host_io(HostIo::UnixListen)
            .host_io(HostIo::NamedPipeListen)
            .host_io(HostIo::Signal);
    }

    // Starting the poller only spawns its thread; nothing here suspends.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn activate(&self, cx: &mut Activation) -> author::Result<()> {
        *self.host.lock().unwrap_or_else(PoisonError::into_inner) =
            bmux_playbook::host::port::take(cx.capabilities());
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
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let settled = with_owner(runner, runner::Owner::shutdown_settled)
            .map_err(|error| PluginCommandError::failed(format!("{error:?}")))?;
        if settled {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(PluginCommandError::failed(
                "playbook cleanup required: runner exit and sandbox cleanup not acknowledged",
            ));
        }
        thread::sleep(Duration::from_millis(25));
    }
}

fn stop_poller(poller: Poller) -> Result<(), PluginCommandError> {
    poller.stop();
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
    fn host(&self) -> Result<ExecutionHost, PluginCommandError> {
        self.host
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| {
                PluginCommandError::unavailable("this program offers playbooks no terminal")
            })
    }

    /// Run one owner operation on the host's blocking pool: owner work reads
    /// files, spawns runners and contends with the poller for the owner lock.
    async fn owned<T: Send + 'static>(
        &self,
        name: &'static str,
        action: impl FnOnce(&mut runner::Owner) -> Result<T, String> + Send + 'static,
    ) -> author::Result<Result<T, PlaybookError>> {
        let runner = Arc::clone(&self.runner);
        let waker = self.poller.lock().ok().and_then(|poller| {
            let poller = poller.as_ref()?;
            Some(Arc::clone(&poller.waker))
        });
        author::blocking(name, move || {
            let result = with_owner(&runner, action);
            // It may have started a playbook.
            if let Some(waker) = waker {
                waker.wake();
            }
            result
        })
        .await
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
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let waker = Arc::new(Waker::default());
        let asleep = Arc::clone(&waker);
        let owner = Arc::downgrade(&self.runner);
        let thread = thread::Builder::new()
            .name("playbook-owner".into())
            .spawn(move || {
                while !stopped.load(Ordering::Acquire) {
                    let Some(owner) = owner.upgrade() else {
                        break;
                    };
                    let running = owner.lock().is_ok_and(|mut owner| owner.poll());
                    drop(owner);
                    asleep.sleep(running.then_some(Duration::from_millis(25)));
                }
            })
            .map_err(|error| PluginCommandError::failed(error.to_string()))?;
        *poller = Some(Poller {
            stop,
            waker,
            thread,
        });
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

    /// The poller sleeps until a playbook starts, sees it through without
    /// anybody asking for its status, and sleeps again. Not in simulator builds: it starts a
    /// real program, and looks at how much real time the poller lets pass.
    #[cfg(all(unix, not(feature = "simulator")))]
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_poller_is_parked_while_no_playbook_runs() {
        use bmux_test_support::wait;
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        std::fs::write(root.path().join("deck.playbook"), "new-session\n").unwrap();
        // Answers no protocol probe, so the attempt fails once it has exited.
        let executable = root.path().join("worker");
        std::fs::write(&executable, "#!/bin/sh\nsleep 0.3\n").unwrap();
        std::fs::set_permissions(&executable, {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::Permissions::from_mode(0o700)
        })
        .unwrap();
        let mut specification = runner::tests::specification(root.path());
        specification.executable = executable.display().to_string();

        let plugin = PlaybookPlugin::default();
        plugin.start_poller().unwrap();
        let polls = || plugin.runner.lock().unwrap().polls;
        let parked = || {
            wait::until("the first look", || polls() > 0);
            std::thread::sleep(std::time::Duration::from_millis(100));
            let before = polls();
            std::thread::sleep(std::time::Duration::from_millis(300));
            assert_eq!(polls(), before, "nothing runs");
        };
        parked();
        let attempt = plugin
            .owned("test-start", move |owner| {
                let attempt = owner.prepare(specification)?;
                owner.start(attempt.generation)
            })
            .await
            .unwrap()
            .unwrap();
        wait::until("the attempt to settle on its own", || {
            plugin
                .runner
                .lock()
                .unwrap()
                .phase(attempt.generation)
                .is_some_and(|phase| phase == "failed")
        });
        parked();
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
