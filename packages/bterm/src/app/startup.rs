//! Preparing the companion while the window is already open.
//!
//! Checking a bundle's files, starting its companion and connecting to it can take seconds on
//! a first start. The attachment's thread does all of it, beginning before the window opens,
//! and the window shows how far it is until the attachment's first frame. A failure ends the
//! window with the error, as a failing attachment does later.
use std::sync::{Arc, Mutex, PoisonError, mpsc};

use bmux_cli::attach::NativeAttachHost;
use bmux_error::{Context as _, Result, bail};
use switchy_async::runtime::Runtime;

use crate::{
    runtime_launch::NativePreparation, runtime_selection::RuntimeSelection, startup_timing,
    window::NativeOutput,
};

/// What a starting window is waiting for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StartupPhase {
    /// Verifying the files of the companion's bundle.
    #[default]
    Checking,
    /// Finding the companion, starting it if it does not run.
    Connecting,
    /// Connected: the session's first frame is on its way.
    Attaching,
}

/// The phase, set by the attachment's thread and shown by the window.
#[derive(Clone, Default)]
pub(super) struct StartupStatus(Arc<Mutex<(StartupPhase, Option<NativeOutput>)>>);

impl StartupStatus {
    /// Enter `phase` and wake the window, if it is open yet, to show it.
    pub(super) fn enter(&self, phase: StartupPhase) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).0 = phase;
        self.wake();
    }

    fn wake(&self) {
        let window = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .1
            .clone();
        if let Some(window) = window {
            // A window that cannot be woken is closing.
            let _ = window.wake();
        }
    }

    pub(super) fn phase(&self) -> StartupPhase {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).0
    }

    /// Wake `window` on every change from now on.
    fn show_in(&self, window: NativeOutput) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).1 = Some(window);
    }
}

/// The connection and its executor are one ownership unit. Dropping an
/// intermediate executor and reconnecting would lose transport tasks and reopen
/// admission against a potentially different runtime incarnation.
pub(super) struct PreparedConnection<C> {
    pub(super) client: C,
    pub(super) runtime: Runtime,
}

/// A companion ready to be attached to.
pub(super) struct Connected {
    pub(super) connection: PreparedConnection<bmux_client::BmuxClient>,
    pub(super) preparation: Option<NativePreparation>,
    pub(super) selection: RuntimeSelection,
    /// The session that was chosen, in place of the one the window was asked for.
    pub(super) target: Option<String>,
}

/// What the open window contributes to its attachment.
pub(super) struct Attachment {
    pub(super) host: NativeAttachHost,
    pub(super) output: NativeOutput,
    pub(super) config: bmux_config::BmuxConfig,
    pub(super) target: String,
}

/// The attachment's thread, from connecting to the attachment's end. Dropping this never waits
/// for the thread: neither may a provider block the window's thread, nor a closing window stop
/// a persistent runtime.
pub(super) struct AttachThread<A = Attachment> {
    status: StartupStatus,
    attachment: mpsc::SyncSender<A>,
    result: mpsc::Receiver<Result<()>>,
}

impl AttachThread {
    /// Begin connecting with `connect`; the attachment follows once the window opened.
    ///
    /// # Errors
    /// The thread cannot be started.
    pub(super) fn start(
        connect: impl FnOnce(&StartupStatus) -> Result<Connected> + Send + 'static,
    ) -> Result<Self> {
        Self::run(connect, attach)
    }
}

impl<A: Send + 'static> AttachThread<A> {
    // `C` stays on the thread: the frontend's runtime state is thread-local.
    fn run<C>(
        connect: impl FnOnce(&StartupStatus) -> Result<C> + Send + 'static,
        attach: impl FnOnce(C, A) -> Result<()> + Send + 'static,
    ) -> Result<Self> {
        let status = StartupStatus::default();
        let (attachment, opened) = mpsc::sync_channel(1);
        let (ended, result) = mpsc::sync_channel(1);
        let thread_status = status.clone();
        std::thread::Builder::new()
            .name("bterm-attach".into())
            .spawn(move || {
                let result = connect(&thread_status).and_then(|connected| {
                    // Without a window there is nothing to attach.
                    let Ok(attachment) = opened.recv() else {
                        return Ok(());
                    };
                    thread_status.enter(StartupPhase::Attaching);
                    attach(connected, attachment)
                });
                let _ = ended.send(result);
                thread_status.wake();
            })
            .context("start BMUX attachment worker")?;
        Ok(Self {
            status,
            attachment,
            result,
        })
    }

    pub(super) fn phase(&self) -> StartupPhase {
        self.status.phase()
    }

    /// The window is open: attach to it once connected, and wake it through `window` whenever
    /// there is something to look at.
    pub(super) fn open(&self, attachment: A, window: NativeOutput) {
        self.status.show_in(window);
        // Refused only by a thread that already failed, which `ended` reports.
        let _ = self.attachment.try_send(attachment);
        // Whatever changed before the window could be told.
        self.status.wake();
    }

    /// How connecting or the attachment ended, once.
    ///
    /// # Errors
    /// The thread ended without saying (it panicked).
    pub(super) fn ended(&self) -> Result<Option<Result<()>>> {
        match self.result.try_recv() {
            Ok(result) => Ok(Some(result)),
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(mpsc::TryRecvError::Disconnected) => {
                bail!("BMUX attachment worker exited without a result")
            }
        }
    }
}

/// Run one attachment to its end on this thread.
fn attach(connected: Connected, attachment: Attachment) -> Result<()> {
    let Connected {
        connection: PreparedConnection { client, runtime },
        mut preparation,
        selection,
        target: chosen,
    } = connected;
    let Attachment {
        mut host,
        output,
        config,
        target,
    } = attachment;
    let target = chosen.unwrap_or(target);
    let paths = selection.roots().config_paths();
    host.set_config_paths(paths.clone());
    if let Some(preparation) = &mut preparation {
        host.set_attach_committed(preparation.commit_callback());
    }
    // The plugin instances the attachment keeps (its presentations among them) run on this
    // runtime: own it for them, so it outlives them.
    let driver = match bmux_cli::runtime_owner::RuntimeDriver::new(runtime) {
        Ok(driver) => driver,
        Err(error) => {
            drop(client);
            return Err(error).context("own the attachment runtime");
        }
    };
    let owner = driver.owner();
    let result = (|| -> Result<()> {
        // This state is thread-local: initialize it on the thread that polls the attachment.
        bmux_cli::attach::initialize_native_runtime_state(&config, &paths, &owner)
            .context("initialize the native attachment")?;
        startup_timing::mark("attachment_initialized");
        // A window closed meanwhile must not have a session created or changed for it.
        if output.closed()? {
            return Ok(());
        }
        // Never retry this operation: default-target resolution and attach may already have
        // admitted execution effects.
        owner.handle().block_on(async {
            let attach = async {
                bmux_cli::attach::run_native_with_client(client, &target, config, host).await?;
                Ok(())
            };
            match preparation {
                Some(preparation) => preparation.run(attach).await,
                None => attach.await,
            }
        })
    })();
    drop(owner);
    result.and_then(|()| {
        driver
            .shutdown()
            .map_err(|error| bmux_error::err!("attachment runtime shutdown: {error}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_test_support::wait::{HANG_GUARD, until};
    use std::sync::atomic::{AtomicU64, Ordering};

    /// An open window that only counts how often it was woken.
    fn window() -> (
        NativeOutput,
        crate::window::NativeOutputReceiver,
        Arc<AtomicU64>,
    ) {
        let wakes = Arc::new(AtomicU64::new(0));
        let counted = Arc::clone(&wakes);
        let (output, receiver) = crate::window::output_channel_with_wake(Arc::new(move || {
            counted.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }));
        (output, receiver, wakes)
    }

    /// Nothing else is going on in the window, so each phase and the end must wake it.
    #[test]
    fn every_phase_and_the_end_wake_the_open_window() {
        let (step, steps) = mpsc::channel::<()>();
        let (finish, finished) = mpsc::channel::<()>();
        let thread = AttachThread::run(
            move |status| {
                steps.recv().unwrap();
                status.enter(StartupPhase::Connecting);
                steps.recv().unwrap();
                Ok("connected")
            },
            move |connected, attachment: &'static str| {
                assert_eq!((connected, attachment), ("connected", "window"));
                finished.recv().unwrap();
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(thread.phase(), StartupPhase::Checking);
        let (output, _receiver, wakes) = window();
        thread.open("window", output);
        let woken = |before: u64| {
            until("the window to be woken", || {
                wakes.load(Ordering::Acquire) > before
            });
        };
        for phase in [StartupPhase::Connecting, StartupPhase::Attaching] {
            let before = wakes.load(Ordering::Acquire);
            step.send(()).unwrap();
            woken(before);
            assert_eq!(thread.phase(), phase);
            assert!(thread.ended().unwrap().is_none());
        }
        let before = wakes.load(Ordering::Acquire);
        finish.send(()).unwrap();
        woken(before);
        assert!(thread.ended().unwrap().unwrap().is_ok());
    }

    /// Connecting may fail before the window opened: opening it still reports the error.
    #[test]
    fn a_failure_before_the_window_opened_reaches_it() {
        let thread = AttachThread::<()>::run(
            |_| -> Result<()> { bail!("no companion") },
            |(), ()| panic!("attached without a connection"),
        )
        .unwrap();
        let result = thread.result.recv_timeout(HANG_GUARD).unwrap();
        assert_eq!(result.unwrap_err().to_string(), "no companion");
        let (output, _receiver, wakes) = window();
        thread.open((), output);
        assert!(wakes.load(Ordering::Acquire) > 0);
    }

    #[test]
    fn a_window_that_never_opens_ends_the_thread_without_attaching() {
        let AttachThread {
            attachment, result, ..
        } = AttachThread::<()>::run(|_| Ok(()), |(), ()| panic!("attached")).unwrap();
        drop(attachment);
        assert!(result.recv_timeout(HANG_GUARD).unwrap().is_ok());
    }

    #[test]
    fn prepared_connection_transfers_its_original_executor_and_client() {
        let runtime = switchy_async::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let client = std::sync::Arc::new(());
        let expected = client.clone();
        let (release, released) = switchy_async::sync::oneshot::channel();
        // Model a transport task created during connection preparation. It must
        // still be driven after the client moves to the attachment thread.
        let transport = runtime.spawn(async move {
            released.await.unwrap();
            switchy_async::time::sleep(std::time::Duration::from_millis(1)).await;
            42
        });
        let prepared = PreparedConnection { client, runtime };
        std::thread::spawn(move || {
            let PreparedConnection { client, runtime } = prepared;
            assert!(std::sync::Arc::ptr_eq(&client, &expected));
            release.send(()).unwrap();
            assert_eq!(
                runtime.block_on(async {
                    switchy_async::time::timeout(bmux_test_support::wait::HANG_GUARD, transport)
                        .await
                        .unwrap()
                        .unwrap()
                }),
                42
            );
        })
        .join()
        .unwrap();
    }

    #[test]
    fn abandoned_prepared_connection_drops_client_before_executor() {
        struct ClientDropProbe {
            runtime: switchy_async::runtime::Handle,
        }
        impl Drop for ClientDropProbe {
            fn drop(&mut self) {
                // The connection may release runtime-owned transport resources
                // during drop; its executor must still be available then.
                self.runtime.block_on(async {
                    switchy_async::time::sleep(std::time::Duration::from_millis(1)).await;
                });
            }
        }
        let runtime = switchy_async::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let client = ClientDropProbe {
            runtime: runtime.handle().clone(),
        };
        drop(PreparedConnection { client, runtime });
    }
}
