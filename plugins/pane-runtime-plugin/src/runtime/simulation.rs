//! Driving the pane runtime from a deterministic simulation (the `simulator` feature).
//!
//! [`Panes`] is a pane runtime with no server around it: it opens panes running the configured
//! shell on the simulated kernel, types into them, resizes and closes them, and reports what a
//! simulation checks (each pane's process, whether it exited, whether closing drained its
//! output and cleaned up). Everything underneath is the real pane runtime: its tasks, threads,
//! terminals and process control, all on the simulation's executor, threads, clock and kernel.
//!
//! Like the server, it keeps the runtime behind a lock taken only for synchronous steps, so
//! several drivers can share one [`Panes`] and their operations overlap as a server's
//! requests do: a pane may be closed while another opens, restarted while it is typed into,
//! or crashed while it starts.

use bmux_attach_layout_protocol::{PaneSelector, PaneSplitDirection};
use bmux_pane_runtime_state::OutputReader;
use bmux_session_models::{ClientId, SessionId};
use switchy_async::sync::mpsc;
use switchy_thread::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use switchy_uuid::Uuid;

use bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::{
    TerminalExecutionRef as ExecutionRef, TerminalProgramOptions,
};

use super::{
    PaneExitEvent, PanePaddingConfig, PaneRuntimeCommand, PaneRuntimeHandle, PaneRuntimeHost,
    SessionRuntimeManager, protocol_profile_for_term, shutdown_runtime_handle,
};

/// Run the platform layer's conformance scenarios against the simulated target, in the current
/// simulation run (whose kernel's personality decides what each expects): each scenario's
/// name, and what went wrong.
#[must_use]
pub fn platform_conformance() -> Vec<(&'static str, Result<(), String>)> {
    crate::platform::conformance::SCENARIOS
        .iter()
        .map(|(name, scenario)| (*name, scenario()))
        .collect()
}

/// Save output in groups on a disk that fails, cut the power, and check what is left of the
/// capture: all that was reported as saved, and nothing but the first of what was written.
/// `draw` answers with a number below the one given. Returns the error that ended the capture.
///
/// # Errors
///
/// What the capture lost or made up.
pub fn capture_after_power_loss(
    draw: &mut dyn FnMut(u64) -> u64,
) -> Result<Option<String>, String> {
    use super::durable_capture::{Admitted, DurableCapture, Limits, MIN_LIMIT_BYTES};
    use bmux_pane_runtime_plugin_api::pane_runtime_presentation_v1::TerminalCaptureEventKind;
    use switchy_fs::simulator::{
        CrashPolicy, Fault, FaultPlan, Filesystem, OpClass, Probability, with_filesystem,
    };

    let disk = Arc::new(Filesystem::new());
    let root = std::path::Path::new("/capture");
    let mut capture = with_filesystem(&disk, || {
        let capture = DurableCapture::create_limited(root, Limits::of(MIN_LIMIT_BYTES));
        switchy_fs::sync::sync_directory("/").and(capture)
    })
    .map_err(|error| error.to_string())?;
    let seldom = Probability::one_in(20 + draw(60));
    let mut plan = FaultPlan::new();
    for class in [
        OpClass::Open,
        OpClass::Write,
        OpClass::Sync,
        OpClass::Rename,
    ] {
        plan = plan.with(class, Fault::Io, seldom);
    }
    disk.set_fault_plan(plan.with(OpClass::Write, Fault::ShortWrite, seldom));

    let (mut written, mut saved, mut failure) = (Vec::new(), 0, None);
    for _ in 0..=draw(12) {
        let mut ends = Vec::new();
        let events = (0..=draw(32))
            .map(|_| {
                let start = written.len();
                // Every byte says where it belongs.
                let length = 1 + usize::try_from(draw(4000)).unwrap_or_default();
                written.extend((start..start + length).map(|at| (at % 251) as u8));
                ends.push(written.len());
                Admitted {
                    event: TerminalCaptureEventKind::Output {
                        data: written[start..].to_vec(),
                    },
                    raw_bytes: length as u64,
                    mono_ns: start as u64,
                }
            })
            .collect();
        let result = with_filesystem(&disk, || capture.append_admitted(events));
        let count = result
            .as_ref()
            .map_or_else(|unsaved| unsaved.saved, |()| ends.len());
        if let Some(last) = count.checked_sub(1) {
            saved = ends[last];
        }
        if capture.raw_bytes() != saved as u64 {
            return Err(format!("{saved} saved, but {} said", capture.raw_bytes()));
        }
        if let Err(unsaved) = result {
            failure = Some(unsaved.error.to_string());
            break;
        }
    }

    disk.set_fault_plan(FaultPlan::new());
    disk.crash(&match draw(3) {
        0 => CrashPolicy::drop_all_pending(),
        1 => CrashPolicy::process_crash(),
        _ => CrashPolicy::power_loss(),
    });
    with_filesystem(&disk, || {
        let boundary = DurableCapture::validate_recovery(root)?;
        let (mut at, mut left) = (boundary.oldest().raw, Vec::new());
        while at < boundary.bytes {
            let part = DurableCapture::read(root, at, 100_000)?.1;
            at += part.len() as u64;
            left.extend(part);
        }
        Ok((boundary, left))
    })
    .map_err(|error: std::io::Error| format!("unreadable: {error}"))
    .and_then(|(boundary, left)| {
        let start = usize::try_from(boundary.oldest().raw).unwrap_or(usize::MAX);
        let end = start.saturating_add(left.len());
        if end < saved || written.get(start..end) != Some(left.as_slice()) {
            return Err(format!(
                "{saved} saved, but {start}..{end} left, or changed"
            ));
        }
        if boundary.eof {
            return Err("a capture cut off says that it ended".into());
        }
        Ok(failure)
    })
}

/// A pane runtime under simulation: a server of its own, whose work runs on its own executor,
/// as a server process's does. The run's executor drives it (a pump task runs one of its tasks
/// per turn), so it shares the run's clock.
pub struct Panes {
    server: Arc<Server>,
    /// The server's executor. Every operation runs there, so everything the pane runtime starts
    /// (tasks, and the threads they start) belongs to the server and dies with it.
    runtime: switchy_async::runtime::Runtime,
    /// Ends the task that drives the executor.
    stop: Arc<AtomicBool>,
    /// Each observing client's replica of a pane, built from the frames it was sent (see
    /// [`Panes::observe`]).
    observers: Mutex<std::collections::BTreeMap<(Pane, u64), Replica>>,
}

/// A client's replica of a pane's grid, and where its frames left off.
struct Replica {
    grid: bmux_terminal_grid::TerminalGrid,
    cursor: bmux_terminal_grid::ReplicaCursor,
    /// The pane's images as the client was sent them, and the last change it has; none before
    /// it asked for any.
    #[cfg(feature = "image-registry")]
    images: Option<ReplicaImages>,
}

/// The images a client was sent of a pane.
#[cfg(feature = "image-registry")]
struct ReplicaImages {
    /// Whose they are: a restarted pane starts over, which clients are told.
    registry: Arc<Mutex<bmux_image::ImageRegistry>>,
    /// Lowest first.
    shown: Vec<bmux_image::PaneImage>,
    /// The last change taken.
    sequence: u64,
}

/// What a server holds.
struct Server {
    manager: Arc<Mutex<SessionRuntimeManager>>,
    host: PaneRuntimeHost,
    exits: Mutex<mpsc::UnboundedReceiver<PaneExitEvent>>,
    /// The sessions its panes belong to (the sessions plugin's part).
    sessions: Arc<Sessions>,
}

/// One pane: a session's (each session starts with one; splits add more).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Pane {
    session: SessionId,
    pane: Uuid,
}

impl Pane {
    /// Whether `id` is this pane's id (as the runtime's messages write it).
    #[must_use]
    pub fn has_id(&self, id: &str) -> bool {
        self.pane.to_string() == id
    }
}

/// How closing a pane went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Closed {
    /// Its output was drained before the pane ended.
    pub drained: bool,
    /// Cleaning up its process or terminal failed: the first error, if so.
    pub cleanup_error: Option<String>,
}

/// A program execution the execution service launched (see [`Panes::execute`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Execution(ExecutionRef);

impl Execution {
    /// Its pane.
    #[must_use]
    pub const fn pane(&self) -> Pane {
        Pane {
            session: SessionId(self.0.session_id),
            pane: self.0.pane_id,
        }
    }
}

/// What a launch receipt says (see [`Panes::execute`] and [`Panes::reconcile`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    /// The execution its reservation names.
    pub execution: Execution,
    /// Its launch's phase (`Reserved`, `Running`, `Exited`, `Retired`, ...).
    pub phase: String,
    /// The program's exit code, once recorded.
    pub exit_code: Option<u32>,
    /// The signal that ended it, once recorded.
    pub exit_signal: Option<String>,
    /// What went wrong, if anything.
    pub error: Option<String>,
}

impl Receipt {
    fn of(
        receipt: &bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::TerminalLaunchReceipt,
    ) -> Self {
        Self {
            execution: Execution(receipt.reservation.execution.clone()),
            phase: format!("{:?}", receipt.phase),
            exit_code: receipt.exit_code,
            exit_signal: receipt.exit_signal.clone(),
            error: receipt.error.clone(),
        }
    }
}

/// How a running execution stands (see [`Panes::execution_status`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionStatus {
    /// Its terminal session ended, with its output drained.
    pub ended: bool,
    /// The program's exit code, when it exited (not killed by a signal).
    pub exit_code: Option<u32>,
    /// The signal that ended it.
    pub signal: Option<String>,
    /// What went wrong, if anything.
    pub error: Option<String>,
}

/// How restarting a pane went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Restarted {
    /// Its new program runs, with this id.
    Running(u32),
    /// The pane was closed (or the runtime crashed) before its new program started.
    Gone,
    /// The new program failed to start (the pane says so, and stays).
    Failed,
}

impl std::fmt::Debug for Panes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Panes").finish_non_exhaustive()
    }
}

impl Drop for Panes {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Drop for Server {
    /// Uninstall the runtime from the host: its handles hold the manager, which holds the
    /// host, so the server (one per run, in a process that runs many) is freed only once
    /// that cycle is broken.
    fn drop(&mut self) {
        self.host
            .install_runtime(|handles| *handles = super::RuntimeHandles::default());
    }
}

fn lock<T>(mutex: &Mutex<T>) -> switchy_thread::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner)
}

impl Server {
    fn with_pane<R>(&self, pane: Pane, f: impl FnOnce(&PaneRuntimeHandle) -> R) -> Option<R> {
        let manager = lock(&self.manager);
        manager
            .runtimes
            .get(&pane.session)
            .and_then(|runtime| runtime.panes.get(&pane.pane))
            .map(f)
    }

    fn panes(&self) -> Vec<Pane> {
        lock(&self.manager)
            .runtimes
            .iter()
            .flat_map(|(session, runtime)| {
                runtime.panes.keys().map(|pane| Pane {
                    session: *session,
                    pane: *pane,
                })
            })
            .collect()
    }

    /// Wait until `pane`'s program (`program`, its pane's id) runs, failed to start, or the pane
    /// went (or now runs another program).
    async fn started(&self, pane: Pane, program: Uuid) -> Restarted {
        loop {
            let state = self.with_pane(pane, |handle| {
                (handle.meta.id == program).then(|| {
                    (
                        handle.process_id.lock().ok().and_then(|pid| *pid),
                        handle.exited.load(Ordering::SeqCst),
                    )
                })
            });
            match state {
                None | Some(None) => return Restarted::Gone,
                Some(Some((Some(pid), _))) => return Restarted::Running(pid),
                Some(Some((None, true))) => return Restarted::Failed,
                Some(Some((None, false))) => {}
            }
            bmux_plugin_sdk::rt::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    async fn open(&self, rows: u16, cols: u16) -> bmux_error::Result<Pane> {
        let session_id = SessionId(crate::ids::new_uuid());
        let prepared =
            lock(&self.manager).prepare_fresh_program_runtime(session_id, None, None, (rows, cols));
        let mut prepared = prepared?;
        prepared.wait_until_ready().await?;
        // Recorded before the runtime is published, as the pane runtime records a session.
        self.sessions.insert(session_id);
        let mut manager = lock(&self.manager);
        if let Err(error) = manager.commit_fresh_runtime(session_id, &mut prepared) {
            self.sessions.remove(session_id);
            return Err(error);
        }
        let pane = manager
            .runtimes
            .get(&session_id)
            .and_then(|runtime| runtime.panes.keys().next().copied())
            .ok_or_else(|| bmux_error::err!("the opened session has no pane"))?;
        Ok(Pane {
            session: session_id,
            pane,
        })
    }

    async fn split(&self, pane: Pane, vertical: bool) -> bmux_error::Result<(Pane, Restarted)> {
        let direction = if vertical {
            PaneSplitDirection::Vertical
        } else {
            PaneSplitDirection::Horizontal
        };
        let created = lock(&self.manager).create_split_pane(
            pane.session,
            Some(PaneSelector::ById(pane.pane)),
            direction,
            None,
            None,
            None,
        )?;
        let new = Pane {
            session: pane.session,
            pane: created,
        };
        Ok((new, self.started(new, created).await))
    }

    async fn close(&self, pane: Pane) -> bmux_error::Result<Closed> {
        let (execution, removed) = {
            let mut manager = lock(&self.manager);
            let runtime = manager
                .runtimes
                .get(&pane.session)
                .ok_or_else(|| bmux_error::err!("no session {:?}", pane.session))?;
            let execution = Arc::clone(
                &runtime
                    .panes
                    .get(&pane.pane)
                    .ok_or_else(|| bmux_error::err!("no pane {:?}", pane.pane))?
                    .execution,
            );
            // Its session's last pane closes with the session; another closes alone, its
            // shutdown in the background (as a client's close-pane request does).
            if runtime.panes.len() > 1 {
                manager.close_pane(pane.session, Some(PaneSelector::ById(pane.pane)))?;
                (execution, None)
            } else {
                let removed = manager.remove_runtime(pane.session)?;
                self.sessions.remove(pane.session);
                (execution, Some(removed))
            }
        };
        let Some(removed) = removed else {
            return Ok(Closed {
                drained: false,
                cleanup_error: None,
            });
        };
        shutdown_runtime_handle(&self.host, removed).await;
        Ok(Closed {
            drained: execution.output_drained.load(Ordering::SeqCst),
            cleanup_error: execution.cleanup_error(),
        })
    }

    async fn restart(&self, pane: Pane) -> bmux_error::Result<Restarted> {
        let restarted =
            lock(&self.manager).restart_pane(pane.session, Some(PaneSelector::ById(pane.pane)))?;
        Ok(self.started(pane, restarted).await)
    }
}

impl Panes {
    /// A pane runtime whose panes run `shell` (a program registered with the simulated
    /// kernel, by its base name).
    #[must_use]
    pub fn new(shell: &str) -> Self {
        Self::build(shell, None, false)
    }

    /// As [`Self::new`], recording each pane's session under `records` (as an activation
    /// with a runtime directory does), after sweeping the sessions a crashed predecessor
    /// recorded there.
    #[must_use]
    pub fn recovering(shell: &str, records: &std::path::Path) -> Self {
        Self::build(shell, Some(records), false)
    }

    /// As [`Self::recovering`], activated as a managed companion of one execution target (as a
    /// launch with `BMUX_MANAGED_TARGET_ID` and `BMUX_MANAGED_TARGET_IDENTITY` is): its
    /// executions' store is that target's, which one writer holds at a time.
    #[must_use]
    pub fn recovering_managed(shell: &str, records: &std::path::Path) -> Self {
        Self::build(shell, Some(records), true)
    }

    fn build(shell: &str, records: Option<&std::path::Path>, managed: bool) -> Self {
        let (exit_tx, exits) = mpsc::unbounded_channel();
        let sessions = Arc::new(Sessions::default());
        let host = PaneRuntimeHost::detached().with_session_records(Arc::clone(&sessions) as _);
        if managed {
            super::managed_scope::select(&host, MANAGED_IDENTITY, MANAGED_TARGET)
                .expect("the simulation's managed target is valid");
        }
        let manager = SessionRuntimeManager::new(
            host.clone(),
            shell.into(),
            "xterm-256color".into(),
            protocol_profile_for_term("xterm-256color"),
            true,
            None,
            PanePaddingConfig::default(),
            exit_tx,
        );
        if let Some(records) = records {
            host.sessions().install_records(records.to_path_buf());
        }
        let runtime = switchy_async::runtime::Runtime::new();
        let manager = Arc::new(Mutex::new(manager));
        register_execution_service(&host, &manager, &runtime, records);
        let stop = Arc::new(AtomicBool::new(false));
        let (pumped, stopped) = (runtime.clone(), Arc::clone(&stop));
        // On the current (the run's) executor, not the server's: it is the server's processor.
        drop(bmux_plugin_sdk::rt::spawn(async move {
            while !stopped.load(Ordering::SeqCst) && !pumped.is_shut_down() {
                pumped.tick();
                switchy_async::task::yield_now().await;
            }
        }));
        Self {
            server: Arc::new(Server {
                manager,
                host,
                exits: Mutex::new(exits),
                sessions,
            }),
            runtime,
            stop,
            observers: Mutex::new(std::collections::BTreeMap::new()),
        }
    }

    /// Whether panes' programs' leftover jobs are swept when the program exits (the
    /// `execution.sweep_on_exit` setting; on by default).
    pub fn set_sweep_on_exit(&self, sweep: bool) {
        self.server.host.sessions().set_sweep_on_exit(sweep);
    }

    /// Split `pane` (side by side, or one above the other): a new pane in its session runs a
    /// new program. Waits until that program runs, fails to start, or the pane goes.
    ///
    /// # Errors
    ///
    /// * If the split is refused, or the server died first
    pub async fn split(&self, pane: Pane, vertical: bool) -> bmux_error::Result<(Pane, Restarted)> {
        self.on_server(move |server| Box::pin(async move { server.split(pane, vertical).await }))
            .await
            .ok_or_else(|| bmux_error::err!("the server died"))?
    }

    /// The serials of the session leaders whose left-running jobs the runtime released (with
    /// `sweep_on_exit` off, once the pane's terminal reached end of file): they keep running,
    /// whatever happens to the pane, as `docs/pane-execution.md` says.
    #[must_use]
    pub fn released_sessions(&self) -> Vec<u64> {
        released()
            .lock()
            .map(|released| released.clone())
            .unwrap_or_default()
    }

    /// The panes `pane`'s session has (with it).
    #[must_use]
    pub fn siblings(&self, pane: Pane) -> Vec<Pane> {
        self.panes()
            .into_iter()
            .filter(|other| other.session == pane.session)
            .collect()
    }

    /// Stop the server's executor, once its panes are closed: as a server exits, it stops
    /// running anything.
    pub fn shut_down(&self) {
        self.stop();
    }

    /// End the task that drives the server's executor.
    fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }

    /// Run `work` on the server's executor; `None` if the server died first.
    async fn on_server<T: Send + Unpin + 'static>(
        &self,
        work: impl FnOnce(Arc<Server>) -> std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send>>,
    ) -> Option<T> {
        self.runtime
            .handle()
            .spawn(work(Arc::clone(&self.server)))
            .await
            .ok()
    }

    /// Open a pane of `rows` by `cols`, once its program is ready.
    ///
    /// # Errors
    ///
    /// * If the pane cannot be prepared, started or committed, or the server died first
    pub async fn open(&self, rows: u16, cols: u16) -> bmux_error::Result<Pane> {
        self.on_server(move |server| Box::pin(async move { server.open(rows, cols).await }))
            .await
            .ok_or_else(|| bmux_error::err!("the server died"))?
    }

    /// The panes open.
    #[must_use]
    pub fn panes(&self) -> Vec<Pane> {
        self.server.panes()
    }

    /// Type `bytes` into `pane`. Returns whether the pane took them.
    #[must_use]
    pub fn input(&self, pane: Pane, bytes: &[u8]) -> bool {
        self.server
            .with_pane(pane, |handle| {
                handle
                    .input_tx
                    .send(PaneRuntimeCommand::Input(bytes.to_vec()))
                    .is_ok()
            })
            .unwrap_or(false)
    }

    /// Resize `pane`'s terminal. Returns whether the pane exists.
    #[must_use]
    pub fn resize(&self, pane: Pane, rows: u16, cols: u16) -> bool {
        self.server
            .with_pane(pane, |handle| handle.resize_pty(rows, cols))
            .is_some()
    }

    /// The size last requested for `pane`.
    #[must_use]
    pub fn requested_size(&self, pane: Pane) -> Option<(u16, u16)> {
        self.server
            .with_pane(pane, |handle| {
                handle.last_requested_size.lock().ok().map(|size| *size)
            })
            .flatten()
    }

    /// The size (rows, cols) of `pane`'s screen: the grid its program's output is drawn on.
    #[must_use]
    pub fn screen_size(&self, pane: Pane) -> Option<(u16, u16)> {
        self.server
            .with_pane(pane, |handle| {
                handle.terminal_grid.lock().ok().and_then(|grid| {
                    Some((
                        u16::try_from(grid.grid().height()).ok()?,
                        u16::try_from(grid.grid().width()).ok()?,
                    ))
                })
            })
            .flatten()
    }

    /// The id of `pane`'s program, while known.
    #[must_use]
    pub fn pid(&self, pane: Pane) -> Option<u32> {
        self.server
            .with_pane(pane, |handle| {
                handle.process_id.lock().ok().and_then(|pid| *pid)
            })
            .flatten()
    }

    /// The serial (in the simulated kernel) of `pane`'s program, once its session is adopted:
    /// unlike its id, never another process's.
    #[must_use]
    pub fn program_serial(&self, pane: Pane) -> Option<u64> {
        self.server
            .with_pane(pane, |handle| {
                handle.execution.session.lock().ok().and_then(|session| {
                    session.as_ref().and_then(|control| control.leader_serial())
                })
            })
            .flatten()
    }

    /// Whether `pane`'s program exited.
    #[must_use]
    pub fn exited(&self, pane: Pane) -> bool {
        self.server
            .with_pane(pane, |handle| handle.exited.load(Ordering::SeqCst))
            .unwrap_or(false)
    }

    /// Whether `pane`'s grid shows what a replay of everything it took in shows (the grid's
    /// record of its output and resizes): `None` when there is no such pane.
    #[must_use]
    pub fn screen_check(&self, pane: Pane) -> Option<Result<(), String>> {
        self.server.with_pane(pane, |handle| {
            handle
                .terminal_grid
                .lock()
                .map_err(|_| "the grid lock was poisoned".to_owned())
                .and_then(|grid| grid.check_record())
        })
    }

    /// The chunks of output `pane`'s grid took in, in order: its programs' output as read, and
    /// the runtime's own notices (which start `\r\n[bmux] `). `None` when there is no such pane.
    #[must_use]
    pub fn taken_in(&self, pane: Pane) -> Option<Vec<Vec<u8>>> {
        self.server
            .with_pane(pane, |handle| {
                handle.terminal_grid.lock().ok().map(|grid| {
                    grid.recorded_output()
                        .into_iter()
                        .map(<[u8]>::to_vec)
                        .collect()
                })
            })
            .flatten()
    }

    /// As client `client` observing `pane` without attaching does: take the frames the pane has
    /// for it and apply them to its replica of the pane's grid (a new replica's first frame
    /// is a reset). Returns whether the pane exists.
    ///
    /// # Errors
    ///
    /// * A frame that does not apply to the replica
    pub fn observe(&self, pane: Pane, client: u64) -> Result<bool, String> {
        let refs =
            lock(&self.server.manager).pane_data_refs_for_targets(&[(pane.session, pane.pane)]);
        if refs.is_empty() {
            return Ok(false);
        }
        let client_id = ClientId(Uuid::from_u128(u128::from(client)));
        let mut observers = lock(&self.observers);
        let replica = observers.entry((pane, client)).or_insert_with(|| Replica {
            grid: bmux_terminal_grid::TerminalGrid::new(
                1,
                1,
                bmux_terminal_grid::GridLimits::default(),
            )
            .expect("a 1x1 grid"),
            cursor: bmux_terminal_grid::ReplicaCursor::default(),
            #[cfg(feature = "image-registry")]
            images: None,
        });
        #[cfg(feature = "image-registry")]
        take_images(&refs[0], &mut replica.images)?;
        loop {
            let (frames, pending) =
                super::frames_for_panes(&refs, client_id, usize::MAX, OutputReader::Push, false)
                    .map_err(|error| format!("taking frames failed: {error:?}"))?;
            for frame in frames {
                replica
                    .grid
                    .apply_frame(&frame.encoded, &mut replica.cursor)
                    .map_err(|error| format!("a frame did not apply: {error:?}"))?;
            }
            if !pending {
                return Ok(true);
            }
        }
    }

    /// Whether client `client` shows the images `pane` shows, once it took what it was told of:
    /// the pane's images made again from what its programs sent. `None` when it does not observe
    /// the pane.
    #[cfg(feature = "image-registry")]
    #[must_use]
    pub fn images_level(&self, pane: Pane, client: u64) -> Option<Result<(), String>> {
        let refs =
            lock(&self.server.manager).pane_data_refs_for_targets(&[(pane.session, pane.pane)]);
        let pane_ref = refs.first()?;
        let mut observers = lock(&self.observers);
        let replica = observers.get_mut(&(pane, client))?;
        if let Err(problem) = take_images(pane_ref, &mut replica.images) {
            return Some(Err(problem));
        }
        let ReplicaImages {
            shown,
            sequence: had,
            ..
        } = replica.images.as_ref()?;
        let expected = lock(&pane_ref.image_registry).projected();
        Some(match expected {
            Err(error) => Err(format!("the pane's images cannot be made: {error}")),
            Ok(expected) => {
                let describe = |image: &bmux_image::PaneImage| {
                    let raw = image.payload.raw.as_ref();
                    (
                        image.id,
                        image.position,
                        image.cell_size,
                        raw.map(bmux_image::ImageBytes::checksum),
                    )
                };
                // Both are lowest first. Images that do not overlap may lie either way round.
                let pairs = |images: &[bmux_image::PaneImage]| {
                    let mut pairs = std::collections::BTreeSet::new();
                    for (index, upper) in images.iter().enumerate() {
                        let over = images[..index].iter().filter(|lower| overlap(lower, upper));
                        pairs.extend(over.map(|lower| (lower.id, upper.id)));
                    }
                    pairs
                };
                let stacked = pairs(shown) == pairs(&expected);
                let by_id = |images: &[bmux_image::PaneImage]| {
                    let mut images = images.iter().map(describe).collect::<Vec<_>>();
                    images.sort_by_key(|image| image.0);
                    images
                };
                let same = by_id(shown) == by_id(&expected);
                if same && stacked {
                    Ok(())
                } else {
                    let shown = shown.iter().map(describe).collect::<Vec<_>>();
                    let expected = expected.iter().map(describe).collect::<Vec<_>>();
                    let registry = lock(&pane_ref.image_registry);
                    let live = registry.images().iter().map(describe).collect::<Vec<_>>();
                    Err(format!(
                        "the client shows {shown:?} as of change {had}, the pane {expected:?} \
                         ({live:?} as of change {})",
                        registry.sequence()
                    ))
                }
            }
        })
    }

    /// Client `client` stops observing `pane` (as a detaching client): the server forgets its
    /// replica, so observing again starts over.
    pub fn unobserve(&self, pane: Pane, client: u64) {
        lock(&self.observers).remove(&(pane, client));
        let refs =
            lock(&self.server.manager).pane_data_refs_for_targets(&[(pane.session, pane.pane)]);
        let client_id = ClientId(Uuid::from_u128(u128::from(client)));
        for pane in refs {
            if let Ok(mut replicas) = pane.frame_replicas.lock() {
                replicas.remove(&client_id);
            }
        }
    }

    /// Whether client `client`'s replica of `pane`, brought up to date, shows what the pane's
    /// grid shows; `None` when it does not observe the pane. It stops observing.
    ///
    /// The pane may still take in output, so the grid is read (its revision and screen), then
    /// the replica brought up to date: when the revision held still meanwhile, the replica
    /// must show that screen.
    #[must_use]
    pub fn observed_level(&self, pane: Pane, client: u64) -> Option<Result<(), String>> {
        if !lock(&self.observers).contains_key(&(pane, client)) {
            return None;
        }
        let checked = self.level_once(pane, client);
        self.unobserve(pane, client);
        Some(checked)
    }

    fn level_once(&self, pane: Pane, client: u64) -> Result<(), String> {
        let text = |rows: &[bmux_terminal_grid::RowSnapshot]| -> Vec<String> {
            rows.iter()
                .map(|row| {
                    row.runs
                        .iter()
                        .map(|run| run.text.as_str())
                        .collect::<String>()
                        .trim_end()
                        .to_owned()
                })
                .collect()
        };
        let grid_now = || {
            self.server
                .with_pane(pane, |handle| {
                    handle
                        .terminal_grid
                        .lock()
                        .map(|grid| {
                            let grid = grid.grid();
                            (
                                grid.revision(),
                                grid.height(),
                                grid.snapshot(0, grid.height()).rows,
                            )
                        })
                        .map_err(|_| "the grid lock was poisoned".to_owned())
                })
                .ok_or_else(|| "the pane is gone".to_owned())?
        };
        let mut last = None;
        for _ in 0..16 {
            let (revision, height, rows) = grid_now()?;
            self.observe(pane, client)?;
            if grid_now()?.0 != revision {
                continue;
            }
            let observers = lock(&self.observers);
            let replica = &observers
                .get(&(pane, client))
                .ok_or("the replica is gone")?
                .grid;
            let shown = replica.snapshot(0, replica.height()).rows;
            if (replica.height(), &shown) == (height, &rows) {
                return Ok(());
            }
            last = Some(format!(
                "the replica shows {:?} ({} rows), the grid {:?} ({height} rows)",
                text(&shown),
                replica.height(),
                text(&rows),
            ));
            break;
        }
        Err(last.unwrap_or_else(|| "the grid never held still".to_owned()))
    }

    /// Client `client` attaches to `pane`'s session (once) and takes an attach snapshot of
    /// `pane`'s grid, as an attaching client does (and again on a layout change), hydrating a
    /// grid from it as `bmux attach` does. Returns whether the pane was there.
    ///
    /// # Errors
    ///
    /// * The snapshot shows a state the pane's grid never passed through, by the output offset
    ///   it names, or attaching failed otherwise
    pub fn attach(&self, pane: Pane, client: u64) -> Result<bool, String> {
        let client_id = attaching_client(client);
        let refs = {
            let mut manager = lock(&self.server.manager);
            let Some(runtime) = manager.runtimes.get(&pane.session) else {
                return Ok(false);
            };
            if !runtime.panes.contains_key(&pane.pane) {
                return Ok(false);
            }
            if !runtime.attached_clients.contains(&client_id) {
                manager
                    .begin_attach(pane.session, client_id)
                    .map_err(|error| format!("attaching failed: {error:?}"))?;
            }
            manager
                .attach_pane_data_refs_for_session_panes(pane.session, client_id, &[pane.pane])
                .map_err(|error| format!("resolving the attached pane failed: {error:?}"))?
        };
        let rows = usize::from(u16::MAX);
        let state = match super::grid_snapshots_for_panes(refs, client_id, rows) {
            Ok(state) => state,
            // Over the reply budget, a client gets no snapshot: it shows live state instead.
            Err(super::SessionRuntimeError::ResponseBudgetExceeded) => return Ok(true),
            Err(error) => return Err(format!("taking an attach snapshot failed: {error:?}")),
        };
        for captured in state.snapshots {
            let snapshot: bmux_terminal_grid::GridSnapshot =
                serde_json::from_slice(&captured.encoded)
                    .map_err(|error| format!("an attach snapshot did not decode: {error}"))?;
            bmux_terminal_grid::TerminalGridStream::from_snapshot(
                &snapshot,
                bmux_terminal_grid::GridLimits::default(),
            )
            .map_err(|error| format!("an attach snapshot did not hydrate: {error}"))?;
            let checked = self.server.with_pane(pane, |handle| {
                handle
                    .terminal_grid
                    .lock()
                    .map_err(|_| "the grid lock was poisoned".to_owned())?
                    .check_passed_through(&snapshot, rows, captured.stream_end)
            });
            checked.unwrap_or(Ok(()))?;
        }
        Ok(true)
    }

    /// Client `client` detaches from `pane`'s session (as [`Self::attach`] attached it).
    pub fn detach(&self, pane: Pane, client: u64) {
        lock(&self.server.manager).end_attach(pane.session, attaching_client(client));
    }

    /// Run `work` on a thread of the server's that no executor runs on, as a service request
    /// is (the execution service drives the server's executor from it).
    ///
    /// # Errors
    ///
    /// * The server crashed meanwhile (its threads die with it)
    async fn on_request_thread<R: Send + Unpin + 'static>(
        &self,
        work: impl FnOnce() -> Result<R, String> + Send + 'static,
    ) -> Result<R, String> {
        // A thread started from one of the server's belongs to the server.
        self.runtime
            .spawn_blocking(move || {
                // Starting a thread may fail (the thread-spawn fault), as a service's can.
                switchy_thread::thread::Builder::new()
                    .name("request".into())
                    .spawn(work)
                    .map_err(|error| format!("starting a request thread failed: {error}"))?
                    .join()
                    .map_err(|_| "the server went".to_owned())?
            })
            .await
            .map_err(|error| format!("the server went: {error}"))?
    }

    /// Reserve running `program` with `args` under the mutation id `mutation`, then launch
    /// that reservation, as a client of the execution service does (a client retrying with the
    /// same id gets the same reservation, and launching it again starts nothing new). The work
    /// runs on one of the server's threads, as a service request's does.
    ///
    /// # Errors
    ///
    /// * What the execution service refused, or the server crashed meanwhile
    pub async fn execute(
        &self,
        mutation: u128,
        program: &str,
        args: Vec<String>,
        (rows, cols): (u16, u16),
    ) -> Result<Receipt, String> {
        let host = self.server.host.clone();
        let options = TerminalProgramOptions {
            program: program.to_owned(),
            args,
            cwd: None,
            env: Default::default(),
            cols,
            rows,
        };
        // Reserving and launching await authorization, and launching its
        // program's startup and its session's record, as the execution
        // service's provider does.
        self.on_server(move |_| {
            Box::pin(async move {
                let reservation =
                    super::reservations::reserve(&host, Uuid::from_u128(mutation), options, |_| {
                        Box::pin(std::future::ready(Ok(())))
                    })
                    .await
                    .map_err(|error| format!("reserving failed: {error:?}"))?;
                super::reservations::launch(&host, &reservation, |_| {
                    Box::pin(std::future::ready(Ok(())))
                })
                .await
                .map(|receipt| Receipt::of(&receipt))
                .map_err(|error| format!("launching failed: {error:?}"))
            })
        })
        .await
        .ok_or_else(|| "the server died".to_owned())?
    }

    /// How `execution` stands now; `None` once the runtime no longer knows it.
    #[must_use]
    pub fn execution_status(&self, execution: &Execution) -> Option<ExecutionStatus> {
        super::execution::status(&self.server.host, &execution.0)
            .ok()
            .map(|status| ExecutionStatus {
                ended: status.terminal_session_ended && status.output_drained,
                exit_code: status.exit_code,
                signal: status.signal,
                error: status.error,
            })
    }

    /// Reconcile `execution`'s launch receipt with the runtime, as a client does after an
    /// outage (it records the exit of one that ended), returning what it says.
    ///
    /// # Errors
    ///
    /// * What the execution service refused, or the server crashed meanwhile
    pub async fn reconcile(&self, execution: &Execution) -> Result<Receipt, String> {
        let host = self.server.host.clone();
        let reference = execution.0.clone();
        self.on_request_thread(move || {
            super::reservations::reconcile(&host, &reference)
                .map(|reconciled| Receipt::of(&reconciled.launch))
                .map_err(|error| format!("reconciling failed: {error:?}"))
        })
        .await
    }

    /// Retire `execution`, which ended (reconciled to its last revision), as a client done
    /// with it does.
    ///
    /// # Errors
    ///
    /// * What the execution service refused, or the server crashed meanwhile
    pub async fn retire(&self, execution: &Execution) -> Result<(), String> {
        let host = self.server.host.clone();
        let reference = execution.0.clone();
        self.on_request_thread(move || {
            let reconciled = super::reservations::reconcile(&host, &reference)
                .map_err(|error| format!("reconciling failed: {error:?}"))?;
            super::reservations::retire(
                &host,
                &reference,
                crate::ids::new_uuid(),
                reconciled.launch.revision,
            )
            .map(|_| ())
            .map_err(|error| format!("retiring failed: {error:?}"))
        })
        .await
    }

    /// Persist the runtime's panes to `path` (durably), as the snapshot orchestration does with
    /// the pane runtime's part of its snapshot. Returns the panes it recorded.
    ///
    /// # Errors
    ///
    /// * If the snapshot cannot be built or written; a failed write may still have replaced
    ///   the previous snapshot with this one ([`PersistFailed::attempted`])
    pub fn persist(&self, path: &std::path::Path) -> Result<Vec<Pane>, PersistFailed> {
        let (sessions, written) =
            crate::snapshot::persist_to(&self.server.host, path, || self.server.sessions.ids())
                .map_err(|error| PersistFailed {
                    attempted: None,
                    error: format!("{error:#}"),
                })?;
        let panes = flatten_panes(&sessions);
        match written {
            Ok(()) => Ok(panes),
            Err(error) => Err(PersistFailed {
                attempted: Some(panes),
                error: error.to_string(),
            }),
        }
    }

    /// Restore the panes [`Self::persist`] recorded at `path` (if any), as a server starting
    /// from a snapshot does, and wait until each one's program runs or fails to start. Returns
    /// them, and the ids of the panes it did not restore (program executions', which cannot be
    /// resumed).
    ///
    /// # Errors
    ///
    /// * If the snapshot cannot be read or restored, or the server died meanwhile
    pub async fn resurrect(
        &self,
        path: &std::path::Path,
    ) -> Result<(Vec<(Pane, Restarted)>, Vec<String>), String> {
        let path = path.to_path_buf();
        let (restored, skipped) = self
            .on_server(move |server| {
                Box::pin(async move {
                    let sessions = Arc::clone(&server.sessions);
                    crate::snapshot::restore_from(
                        &server.host,
                        &path,
                        |session| {
                            sessions.insert(SessionId(session));
                        },
                        |session| {
                            sessions.remove(session);
                        },
                    )
                    .map_err(|error| format!("{error:#}"))
                })
            })
            .await
            .ok_or_else(|| "the server died".to_owned())??;
        let mut started = Vec::new();
        for pane in flatten_panes(&restored) {
            let program = pane.pane;
            let server = Arc::clone(&self.server);
            let state = self
                .on_server(move |_| Box::pin(async move { server.started(pane, program).await }))
                .await
                .unwrap_or(Restarted::Gone);
            started.push((pane, state));
        }
        Ok((started, skipped.iter().map(ToString::to_string).collect()))
    }

    /// The first error `pane`'s runtime recorded about its program (a failed read of its
    /// terminal, say), which ends the pane on its own.
    #[must_use]
    pub fn failure(&self, pane: Pane) -> Option<String> {
        self.server
            .with_pane(pane, |handle| {
                handle
                    .execution
                    .outcome
                    .lock()
                    .ok()
                    .and_then(|outcome| outcome.2.clone())
            })
            .flatten()
    }

    /// Bytes of output `pane` has taken in.
    #[must_use]
    pub fn output_bytes(&self, pane: Pane) -> u64 {
        self.server
            .with_pane(pane, |handle| {
                handle.execution.output_watermark.load(Ordering::SeqCst)
            })
            .unwrap_or(0)
    }

    /// Close `pane` and wait for its runtime to shut down.
    ///
    /// # Errors
    ///
    /// * If there is no such pane, or the server died first
    pub async fn close(&self, pane: Pane) -> bmux_error::Result<Closed> {
        self.on_server(move |server| Box::pin(async move { server.close(pane).await }))
            .await
            .ok_or_else(|| bmux_error::err!("the server died"))?
    }

    /// Restart `pane`: its program is shut down in the background and a fresh shell starts in
    /// its place. Waits until the new program starts, fails to, or the pane goes.
    ///
    /// # Errors
    ///
    /// * If there is no such pane
    pub async fn restart(&self, pane: Pane) -> bmux_error::Result<Restarted> {
        self.on_server(move |server| Box::pin(async move { server.restart(pane).await }))
            .await
            .unwrap_or(Ok(Restarted::Gone))
    }

    /// Die, as a killed server process does: from now on its sessions are neither stopped,
    /// inspected nor cleaned up, and then every task and thread it has stops where it is. What
    /// they held is dropped as the operating system closes a dead process's handles (a
    /// terminal's master side hangs up; a Windows job ends its processes), and everything else
    /// (processes, session records) is left as a crash leaves it.
    pub fn crash(&self) {
        self.server.host.sessions().abandon();
        self.runtime.shutdown_now();
        self.stop();
        // What the dead server's manager still holds closes too.
        let runtimes = lock(&self.server.manager).remove_all_runtimes();
        drop(runtimes);
    }

    /// The panes whose exits the runtime acted on since last asked, one per notice (as its
    /// exit processing does, it drops notices about a program a restart replaced).
    pub fn take_exits(&self) -> Vec<Pane> {
        let mut exits = lock(&self.server.exits);
        let mut panes = Vec::new();
        while let Ok(event) = exits.try_recv() {
            if event.is_current(&lock(&self.server.manager)) {
                panes.push(Pane {
                    session: event.home.session(),
                    pane: event.pane_id,
                });
            }
        }
        panes
    }
}

/// Register what the execution service finds through the host, as an activation does: the
/// runtime its work runs on, and (with a runtime
/// directory) its reservation store, in `executions` beside `records`, retiring what a
/// crashed predecessor left launched.
fn register_execution_service(
    host: &PaneRuntimeHost,
    manager: &Arc<Mutex<SessionRuntimeManager>>,
    runtime: &switchy_async::runtime::Runtime,
    records: Option<&std::path::Path>,
) {
    let pane_inputs = Arc::clone(&lock(manager).pane_input_index);
    host.install_runtime(|handles| {
        handles.spawn = Some(super::SpawnRuntimeHandle(Arc::clone(manager), pane_inputs));
        handles.session = Some(bmux_pane_runtime_state::SessionRuntimeManagerHandle::new(
            super::ServerSessionRuntimeAdapter::new(Arc::clone(manager)),
        ));
    });
    if let Some(domain) = records.and_then(std::path::Path::parent) {
        let domain = domain.join("executions");
        // A server's state directory, made before its first activation, survives a power cut.
        if bmux_plugin::filesystem::create_dir_all_durable(&domain).is_ok() {
            let mut durable = Some(domain.as_path());
            while let Some(directory) = durable {
                let _ = switchy_fs::sync::sync_directory(directory);
                durable = directory.parent();
            }
            super::reservations::activate_at(host, &domain);
        }
    }
}

/// The records of the sessions the runtime runs (the sessions plugin's part): a deterministic
/// fake of its records, kept in session order.
#[derive(Default)]
struct Sessions(Mutex<std::collections::BTreeSet<SessionId>>);

impl Sessions {
    fn insert(&self, session: SessionId) -> bool {
        lock(&self.0).insert(session)
    }

    fn remove(&self, session: SessionId) -> bool {
        lock(&self.0).remove(&session)
    }

    fn ids(&self) -> Vec<SessionId> {
        lock(&self.0).iter().copied().collect()
    }
}

impl crate::owner_state::SessionRecords for Sessions {
    fn record(
        &self,
        session: SessionId,
        _name: Option<String>,
    ) -> crate::owner_state::Pending<'_, ()> {
        Box::pin(std::future::ready(if self.insert(session) {
            Ok(())
        } else {
            Err(bmux_error::err!(
                "session {} is recorded already",
                session.0
            ))
        }))
    }

    fn forget(&self, session: SessionId) -> crate::owner_state::Pending<'_, bool> {
        Box::pin(std::future::ready(Ok(self.remove(session))))
    }

    fn list(&self) -> crate::owner_state::Pending<'_, Vec<SessionId>> {
        Box::pin(std::future::ready(Ok(self.ids())))
    }
}

/// The managed execution target [`Panes::recovering_managed`] serves, and its identity.
const MANAGED_TARGET: &str = "5d1e6a7e5d1e6a7e5d1e6a7e5d1e6a7e5d1e6a7e5d1e6a7e5d1e6a7e5d1e6a7e";
const MANAGED_IDENTITY: &str = r#"{"simulation":"pane-runtime"}"#;

/// The panes of each session in `sessions` (session id, pane ids).
/// Why [`Panes::persist`] failed.
#[derive(Debug)]
pub struct PersistFailed {
    /// The panes of the snapshot it was writing when the write failed, which may have replaced
    /// the previous one all the same (and a power loss may still undo that); `None` when it
    /// failed before writing anything.
    pub attempted: Option<Vec<Pane>>,
    /// What failed.
    pub error: String,
}

fn flatten_panes(sessions: &[(Uuid, Vec<Uuid>)]) -> Vec<Pane> {
    sessions
        .iter()
        .flat_map(|(session, panes)| {
            panes.iter().map(|pane| Pane {
                session: SessionId(*session),
                pane: *pane,
            })
        })
        .collect()
}

/// The client id [`Panes::attach`] attaches client `client` as (apart from observers').
fn attaching_client(client: u64) -> ClientId {
    ClientId(Uuid::from_u128((1 << 64) | u128::from(client)))
}

/// The run's record of released sessions (see [`Panes::released_sessions`]).
struct ReleasedSessions;

fn released() -> Arc<Mutex<Vec<u64>>> {
    crate::run_shared::system_shared::<ReleasedSessions, _>(|| Mutex::new(Vec::new()))
}

/// Record that the runtime released the jobs of the session `leader` (a serial) led.
pub(crate) fn record_release(leader: u64) {
    if let Ok(mut released) = released().lock() {
        released.push(leader);
    }
}

/// Whether two images cover a cell in common.
#[cfg(feature = "image-registry")]
fn overlap(one: &bmux_image::PaneImage, other: &bmux_image::PaneImage) -> bool {
    let apart = |at: u16, length: u16, other_at: u16, other_length: u16| {
        length == 0
            || other_length == 0
            || at.saturating_add(length) <= other_at
            || other_at.saturating_add(other_length) <= at
    };
    !apart(
        one.position.row,
        one.cell_size.rows,
        other.position.row,
        other.cell_size.rows,
    ) && !apart(
        one.position.col,
        one.cell_size.cols,
        other.position.col,
        other.cell_size.cols,
    )
}

/// Take what changed in `pane`'s images, as a client does when it is told of them (and once at
/// first).
#[cfg(feature = "image-registry")]
fn take_images(
    pane: &super::PaneAttachDataRef,
    images: &mut Option<ReplicaImages>,
) -> Result<(), String> {
    images.take_if(|images| !Arc::ptr_eq(&images.registry, &pane.image_registry));
    if !pane.image_dirty.swap(false, Ordering::SeqCst) && images.is_some() {
        return Ok(());
    }
    let images = images.get_or_insert_with(|| ReplicaImages {
        registry: Arc::clone(&pane.image_registry),
        shown: Vec::new(),
        sequence: 0,
    });
    let delta = lock(&pane.image_registry).delta_since(images.sequence);
    // Without a list of what was removed, it names again what the client has.
    images.shown.retain(|image| {
        !delta.removed.contains(&image.id) && !delta.added.iter().any(|new| new.id == image.id)
    });
    for image in delta.added {
        if image.payload.raw.is_none() {
            return Err(format!("image {} was sent without its bytes", image.id));
        }
        images.shown.push(image);
    }
    images.sequence = delta.sequence;
    Ok(())
}
