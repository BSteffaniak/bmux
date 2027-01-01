//! Exact, generation-guarded program execution on the existing PTY runtime.
use super::{PaneRuntimeCommand, PaneRuntimeHandle};
use bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::{
    TerminalExecutionError as ExecutionError, TerminalExecutionPhase as ExecutionPhase,
    TerminalExecutionRef as ExecutionRef, TerminalExecutionScreen as ExecutionScreen,
    TerminalExecutionStatus as ExecutionStatus, TerminalProgramOptions as ProgramOptions,
};
use bmux_session_models::SessionId;
use std::time::Duration;
use switchy_async::sync::Semaphore;
use switchy_thread::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

use crate::platform::{self, StopAction};

/// A creation check in flight: the caller's authority to create a session,
/// as the permissions plugin answers it.
pub(crate) type Authorization =
    std::pin::Pin<Box<dyn std::future::Future<Output = bmux_error::Result<()>> + Send>>;

type SpawnAuthorization = Arc<dyn Fn() -> Authorization + Send + Sync>;

/// How far a pane's output capture has come, from [`ExecutionCapture::capture_state`].
pub(super) struct CaptureState {
    pub(super) failure: Option<String>,
    /// The output ended and all that is held of it is stored.
    pub(super) ended: bool,
    /// Ended, with nothing dropped.
    pub(super) complete: bool,
    /// How much output is both stored and published.
    pub(super) watermark: u64,
}

pub(super) struct ExecutionCapture {
    /// The pane's terminal session, once its leader has been spawned. Its lock is
    /// the control fence: leader exit, stops and retirement serialize on it.
    pub(super) session: Mutex<Option<Arc<super::session_control::SessionControl>>>,
    pub(super) spawn_authorization: Mutex<Option<SpawnAuthorization>>,
    pub(super) exact_environment: Mutex<
        Option<Vec<bmux_pane_runtime_plugin_api::pane_runtime_environment_v1::EnvironmentEntry>>,
    >,
    pub(super) group_kill_issued: AtomicBool,
    pub(super) target_stop_issued: AtomicBool,
    pub(super) cleanup_failed: AtomicBool,
    // Cleanup has its own authority: an earlier reader/process error in outcome
    // must not hide the reason resource release failed.
    cleanup_error: Mutex<Option<String>>,
    pub(super) managed_program: AtomicBool,
    pub(super) terminal_session_ended: AtomicBool,
    pub(super) terminal_owner_retired: AtomicBool,
    #[cfg(test)]
    pub(super) inject_reader_failure: AtomicBool,
    pub(super) capture_order: Mutex<()>,
    projection_progress: Mutex<u64>,
    projection_changed: switchy_thread::sync::Condvar,
    pub(super) durable_capture: Mutex<Option<super::durable_capture::DurableCapture>>,
    pub(super) capture_writer: Mutex<Option<super::capture_writer::CaptureWriter>>,
    pub(super) master: Mutex<Option<bmux_pty::PtyMaster>>,
    /// The size the pane's layout last asked an ordered capture's terminal to take, until
    /// [`apply_layout_resize`] commits it through the capture (see `resize_pty_admitted`).
    pub(super) layout_size: Mutex<Option<(u16, u16)>>,
    /// Whether a worker tries again to commit [`Self::layout_size`], which had to wait for the
    /// pane's reader.
    pub(super) layout_size_retried: AtomicBool,
    /// Whose turn it is to take the pane's size, image and grid locks.
    pub(super) turns: super::turns::Turns,
    pub(super) output_drained: AtomicBool,
    pub(super) geometry_revision: AtomicU64,
    pub(super) output_watermark: AtomicU64,
    pub(super) outcome: Mutex<(Option<u32>, Option<String>, Option<String>)>,
    /// Everything there is to observe, output included (see [`Self::subscribe`]).
    changes: switchy_async::sync::watch::Sender<()>,
    /// Everything but output (see [`Self::subscribe_lifecycle`]).
    lifecycle: switchy_async::sync::watch::Sender<()>,
    admission: Arc<Semaphore>,
}

impl Default for ExecutionCapture {
    fn default() -> Self {
        Self {
            session: Mutex::new(None),
            spawn_authorization: Mutex::new(None),
            exact_environment: Mutex::new(None),
            group_kill_issued: AtomicBool::new(false),
            target_stop_issued: AtomicBool::new(false),
            cleanup_failed: AtomicBool::new(false),
            cleanup_error: Mutex::new(None),
            managed_program: AtomicBool::new(false),
            terminal_session_ended: AtomicBool::new(false),
            terminal_owner_retired: AtomicBool::new(false),
            #[cfg(test)]
            inject_reader_failure: AtomicBool::new(false),
            capture_order: Mutex::new(()),
            projection_progress: Mutex::new(0),
            projection_changed: switchy_thread::sync::Condvar::new(),
            durable_capture: Mutex::new(None),
            capture_writer: Mutex::new(None),
            master: Mutex::new(None),
            layout_size: Mutex::new(None),
            layout_size_retried: AtomicBool::new(false),
            turns: super::turns::Turns::default(),
            output_drained: AtomicBool::new(false),
            geometry_revision: AtomicU64::new(0),
            output_watermark: AtomicU64::new(0),
            outcome: Mutex::new((None, None, None)),
            changes: switchy_async::sync::watch::channel(()).0,
            lifecycle: switchy_async::sync::watch::channel(()).0,
            admission: Arc::new(Semaphore::new(64)),
        }
    }
}

impl ExecutionCapture {
    /// Apply only the currently published legacy request. Hold the geometry
    /// lock through the ioctl so synchronous view sizing cannot be overwritten
    /// by an older queued command after it has acknowledged success.
    pub(super) fn resize_if_current(
        &self,
        size: &Mutex<(u16, u16)>,
        rows: u16,
        cols: u16,
    ) -> std::io::Result<bool> {
        let current = size
            .lock()
            .map_err(|_| std::io::Error::other("geometry lock poisoned"))?;
        if *current != (rows, cols) {
            return Ok(false);
        }
        self.master
            .lock()
            .map_err(|_| std::io::Error::other("PTY master lock poisoned"))?
            .as_ref()
            .ok_or_else(|| std::io::Error::other("PTY master unavailable"))?
            .resize(bmux_pty::PtySize { rows, cols })
            .map_err(std::io::Error::other)?;
        Ok(true)
    }

    pub(super) fn writer(&self) -> std::io::Result<Option<super::capture_writer::CaptureWriter>> {
        self.capture_writer
            .lock()
            .map(|writer| writer.clone())
            .map_err(|_| std::io::Error::other("capture writer authority poisoned"))
    }

    pub(super) fn capture_failure(&self) -> Option<String> {
        self.capture_state().failure
    }

    /// The capture at one moment. What is said together of a capture must come from one of
    /// these: its writer commits the end of the output while others ask.
    pub(super) fn capture_state(&self) -> CaptureState {
        // Drained first: what was read before is then final.
        let drained = self.output_drained.load(Ordering::SeqCst);
        let watermark = self.output_watermark.load(Ordering::SeqCst);
        let failed = |error: std::io::Error| CaptureState {
            failure: Some(error.to_string()),
            ended: false,
            complete: false,
            watermark: 0,
        };
        match self.writer() {
            Ok(Some(writer)) => match writer.progress() {
                Ok(progress) => CaptureState {
                    ended: drained && progress.failure.is_none() && progress.boundary.ended(),
                    complete: drained
                        && progress.failure.is_none()
                        && progress.boundary.complete(),
                    watermark: progress.boundary.bytes.min(watermark),
                    failure: progress.failure.or(progress.boundary.error),
                },
                Err(error) => failed(error),
            },
            Ok(None) => CaptureState {
                failure: None,
                ended: drained,
                complete: drained,
                watermark,
            },
            Err(error) => failed(error),
        }
    }

    pub(super) fn fail_capture(&self, reason: &str) {
        if let Ok(Some(writer)) = self.writer() {
            writer.fail(reason);
        }
        self.record_error(reason.to_string());
    }

    // Resize freezes capture publication, then waits without holding parser locks.
    // The bounded capture queue can drain while no new bytes enter its boundary.
    pub(super) fn wait_for_projection(&self, boundary: u64) -> std::io::Result<()> {
        let progress = self
            .projection_progress
            .lock()
            .map_err(|_| std::io::Error::other("projection progress lock poisoned"))?;
        let (progress, _) = self
            .projection_changed
            .wait_timeout_while(progress, std::time::Duration::from_secs(2), |progress| {
                *progress < boundary
            })
            .map_err(|_| std::io::Error::other("projection progress lock poisoned"))?;
        if *progress < boundary {
            return Err(std::io::Error::other(
                "output projection did not reach resize boundary",
            ));
        }
        Ok(())
    }

    pub(super) fn commit_projection(&self) -> std::io::Result<()> {
        let mut progress = self
            .projection_progress
            .lock()
            .map_err(|_| std::io::Error::other("projection progress lock poisoned"))?;
        *progress = self.output_watermark.load(Ordering::SeqCst);
        self.projection_changed.notify_all();
        Ok(())
    }

    /// Woken by every change, and by output, which can be thousands of times a second.
    pub(super) fn subscribe(&self) -> switchy_async::sync::watch::Receiver<()> {
        self.changes.subscribe()
    }

    /// Woken by every change but output alone: exit, failure, capture, retirement and the end of
    /// output.
    pub(super) fn subscribe_lifecycle(&self) -> switchy_async::sync::watch::Receiver<()> {
        self.lifecycle.subscribe()
    }

    /// Something other than the output watermark changed. Call it after making the change.
    pub(super) fn notify(&self) {
        self.lifecycle.send_replace(());
        self.changes.send_replace(());
    }

    /// Only output was projected: nothing the pane's own task waits for.
    pub(super) fn notify_output(&self) {
        self.changes.send_replace(());
    }

    pub(super) async fn authorize_spawn(&self) -> bmux_error::Result<()> {
        let authorization = self
            .spawn_authorization
            .lock()
            .map_err(|error| bmux_error::Error::msg(error.to_string()))?
            .clone();
        if let Some(authorize) = authorization {
            authorize().await?;
        }
        Ok(())
    }

    pub(super) fn cleanup_complete(&self, resource_cleanup_acknowledged: bool) -> bool {
        // Resource release and owner retirement are independent acknowledgements.
        // Neither a kill request nor capture EOF substitutes for either receipt.
        resource_cleanup_acknowledged
            && self.terminal_owner_retired.load(Ordering::SeqCst)
            && !self.cleanup_failed.load(Ordering::SeqCst)
    }

    /// Release the session's native authority only after the session ended.
    /// Output capture remains pending until the reader observes EOF.
    pub(super) fn finish_owner_retirement(
        &self,
        end_lifetime: impl FnOnce() -> bmux_error::Result<()>,
    ) -> bmux_error::Result<()> {
        bmux_error::ensure!(
            self.terminal_session_ended.load(Ordering::SeqCst),
            "cannot retire an active terminal scope"
        );
        end_lifetime()?;
        self.terminal_owner_retired.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// Record that the session leader has exited. Must run before the leader is
    /// reaped: from then on its pid is never signalled.
    pub(super) fn mark_leader_exited(&self) {
        if let Ok(session) = self.session.lock()
            && let Some(control) = session.as_ref()
        {
            control.mark_leader_exited();
        }
    }

    /// Settle the session after its leader was reaped: sweep what is left when
    /// `sweep` is set, then end and retire it. Without `sweep`, a session that
    /// still has members is left running and retired later by
    /// [`Self::retire_released_session`] or swept by a forced stop. Until then
    /// its members stay the server's: a Windows job keeps killing them on close,
    /// so a crash ends them, as the recovery sweep does on Unix.
    pub(super) fn settle_after_leader_exit(&self, sweep: bool) {
        let Ok(session) = self.session.lock() else {
            self.record_cleanup_error("terminal session lock poisoned".into());
            return;
        };
        let Some(control) = session.as_ref() else {
            return;
        };
        if self.terminal_owner_retired.load(Ordering::SeqCst) {
            return;
        }
        if sweep {
            if let Err(error) = control.force_stop() {
                self.record_cleanup_error(format!("terminal session cleanup failed: {error}"));
            }
        } else {
            match control.occupied() {
                Ok(false) => {
                    switchy_log::debug!("terminal session empty after leader exit; retiring");
                }
                Ok(true) => {
                    switchy_log::debug!("terminal session members left running after leader exit");
                    return;
                }
                Err(error) => {
                    self.record_cleanup_error(format!(
                        "terminal session inspection failed: {error}"
                    ));
                }
            }
        }
        self.terminal_session_ended.store(true, Ordering::SeqCst);
        if let Err(error) = self.finish_owner_retirement(|| control.end_lifetime()) {
            self.record_cleanup_error(format!("terminal session release failed: {error}"));
        }
        self.notify();
    }

    /// Retire a session whose leader exited while members were deliberately
    /// left running (`sweep_on_exit = false`), once the pane no longer needs it.
    pub(super) fn retire_released_session(&self) {
        let Ok(session) = self.session.lock() else {
            self.record_cleanup_error("terminal session lock poisoned".into());
            return;
        };
        let Some(control) = session.as_ref() else {
            return;
        };
        if self.terminal_owner_retired.load(Ordering::SeqCst) || !control.leader_exited() {
            return;
        }
        switchy_log::debug!("terminal released by left-running members; retiring session");
        self.terminal_session_ended.store(true, Ordering::SeqCst);
        // They keep running once the pane lets them go: closing a Windows job
        // would otherwise end them.
        control.release_survivors();
        #[cfg(feature = "simulator")]
        if let Some(leader) = control.leader_serial() {
            super::simulation::record_release(leader);
        }
        if let Err(error) = self.finish_owner_retirement(|| control.end_lifetime()) {
            self.record_cleanup_error(format!("terminal session release failed: {error}"));
        }
        self.notify();
    }

    /// End the pane's lifetime: kill whatever still runs in its session unless
    /// the session already ended or was already swept, then release it.
    pub(super) fn release_session(&self) -> bmux_error::Result<()> {
        let session = self
            .session
            .lock()
            .map_err(|_| bmux_error::err!("terminal session lock poisoned"))?;
        let Some(control) = session.as_ref() else {
            return Ok(());
        };
        if !self.terminal_session_ended.load(Ordering::SeqCst)
            && !self.terminal_owner_retired.load(Ordering::SeqCst)
            && !self.group_kill_issued.load(Ordering::SeqCst)
        {
            control.force_stop()?;
            self.group_kill_issued.store(true, Ordering::SeqCst);
            self.target_stop_issued.store(true, Ordering::SeqCst);
            if control.leader_exited() {
                self.terminal_session_ended.store(true, Ordering::SeqCst);
                return self.finish_owner_retirement(|| control.end_lifetime());
            }
        }
        control.end_lifetime()
    }

    /// Stop the pane's program. A forced stop kills the whole session and
    /// verifies it is empty; a cooperative one asks the leader to exit.
    pub(super) fn signal_owned_group(
        &self,
        host: &crate::runtime::PaneRuntimeHost,
        action: StopAction,
    ) -> bmux_error::Result<bool> {
        // The session lock is the control fence shared with leader exit and
        // retirement: a retired session is never signalled again.
        let session = self
            .session
            .lock()
            .map_err(|_| bmux_error::err!("terminal session lock poisoned"))?;
        if self.terminal_session_ended.load(Ordering::SeqCst)
            || self.terminal_owner_retired.load(Ordering::SeqCst)
        {
            return Ok(false);
        }
        if let Some(control) = session.as_ref() {
            return match action {
                StopAction::Cooperative => {
                    if self.group_kill_issued.load(Ordering::SeqCst)
                        || !platform::supports_cooperative_stop()
                    {
                        // Unsupported soft termination is not a cleanup failure;
                        // the bounded caller escalates to a forced stop.
                        return Ok(false);
                    }
                    let signalled = control.terminate_leader()?;
                    if signalled {
                        self.target_stop_issued.store(true, Ordering::SeqCst);
                    }
                    Ok(signalled)
                }
                StopAction::Force => {
                    if self.group_kill_issued.load(Ordering::SeqCst) {
                        return Ok(false);
                    }
                    control.force_stop()?;
                    self.group_kill_issued.store(true, Ordering::SeqCst);
                    self.target_stop_issued.store(true, Ordering::SeqCst);
                    if let Err(error) = host.shutdown_progress().advance("terminal session swept") {
                        switchy_log::warn!(%error, "shutdown progress publication failed");
                    }
                    if control.leader_exited() {
                        // The leader was already reaped; the sweep just ended
                        // the members it had left running.
                        self.terminal_session_ended.store(true, Ordering::SeqCst);
                        self.finish_owner_retirement(|| control.end_lifetime())?;
                    }
                    self.notify();
                    Ok(true)
                }
            };
        }
        drop(session);
        if action == StopAction::Force && self.group_kill_issued.load(Ordering::SeqCst) {
            return Ok(false);
        }
        let master = self
            .master
            .lock()
            .map_err(|error| bmux_error::Error::msg(error.to_string()))?;
        let Some(master) = master.as_ref() else {
            if self.managed_program.load(Ordering::SeqCst) {
                bmux_error::bail!(
                    "managed execution PTY authority released; descendant cleanup requires recovery"
                );
            }
            return Ok(false);
        };
        // Before the session is adopted, only the live PTY supplies authority.
        // A saved PID or PGID is never authority to signal a recycled group.
        let Some(signaled) = platform::stop_foreground_group(master, action)? else {
            if self.output_drained.load(Ordering::SeqCst)
                && !self.managed_program.load(Ordering::SeqCst)
            {
                return Ok(false);
            }
            bmux_error::bail!(
                "PTY foreground process-group authority unavailable; descendant cleanup requires recovery"
            );
        };
        if signaled && action == StopAction::Force {
            self.group_kill_issued.store(true, Ordering::SeqCst);
        }
        Ok(signaled)
    }

    pub(super) fn record_exit(&self, result: &std::io::Result<bmux_pty::ChildExit>) {
        if let Ok(mut outcome) = self.outcome.lock() {
            match result {
                Ok(status) => {
                    outcome.0 = Some(status.exit_code());
                    // Report signals by number, as the execution API always has.
                    outcome.1 = status.signal_number().map_or_else(
                        || status.signal().map(ToString::to_string),
                        |number| Some(number.to_string()),
                    );
                }
                Err(error) => outcome.2 = Some(format!("process wait failed: {error}")),
            }
        }
        self.notify();
    }
    pub(super) fn record_cleanup_error(&self, error: String) {
        if let Ok(mut first) = self.cleanup_error.lock()
            && first.is_none()
        {
            switchy_log::warn!(%error, "execution cleanup failed");
            *first = Some(error.clone());
        }
        self.cleanup_failed.store(true, Ordering::SeqCst);
        self.record_error(error);
    }

    pub(super) fn cleanup_error(&self) -> Option<String> {
        if !self.cleanup_failed.load(Ordering::SeqCst) {
            return None;
        }
        Some(
            self.cleanup_error
                .lock()
                .ok()
                .and_then(|error| error.clone())
                .unwrap_or_else(|| "cleanup error detail unavailable".into()),
        )
    }

    pub(super) fn record_error(&self, error: String) {
        if let Ok(mut outcome) = self.outcome.lock() {
            outcome.2.get_or_insert(error);
        }
        self.notify();
    }
}

pub(super) fn failed(error: impl std::fmt::Display) -> ExecutionError {
    ExecutionError::OperationFailed {
        reason: error.to_string(),
    }
}

fn validate_token(
    actual: switchy_uuid::Uuid,
    reference: &ExecutionRef,
) -> Result<(), ExecutionError> {
    if actual != reference.execution_token {
        return Err(ExecutionError::StaleExecution);
    }
    Ok(())
}

pub(super) fn with_pane<T>(
    host: &crate::runtime::PaneRuntimeHost,
    reference: &ExecutionRef,
    action: impl FnOnce(&PaneRuntimeHandle) -> Result<T, ExecutionError>,
) -> Result<T, ExecutionError> {
    let handle = host
        .spawn_runtime_handle()
        .ok_or(ExecutionError::Unavailable)?;
    let manager = handle.0.lock().map_err(failed)?;
    let pane = manager
        .runtimes
        .get(&SessionId(reference.session_id))
        .and_then(|runtime| runtime.panes.get(&reference.pane_id))
        .ok_or(ExecutionError::NotFound)?;
    let token = pane
        .resurrection_state
        .lock()
        .map_err(failed)?
        .observation_execution;
    validate_token(token, reference)?;
    action(pane)
}

pub(crate) fn status(
    host: &crate::runtime::PaneRuntimeHost,
    reference: &ExecutionRef,
) -> Result<ExecutionStatus, ExecutionError> {
    with_pane(host, reference, |pane| {
        status_of(
            reference,
            &pane.execution,
            pane.exited.load(Ordering::SeqCst),
            matches!(&*pane.cleanup.borrow(), Some(Ok(()))),
        )
    })
}

/// The status of `reference`, whose pane's execution state is `execution`.
fn status_of(
    reference: &ExecutionRef,
    execution: &ExecutionCapture,
    exited: bool,
    cleanup_acknowledged: bool,
) -> Result<ExecutionStatus, ExecutionError> {
    let outcome = execution.outcome.lock().map_err(failed)?;
    let capture = execution.capture_state();
    let error = outcome.2.clone().or_else(|| capture.failure.clone());
    switchy_log::debug!(
        exit_code = ?outcome.0,
        signal = ?outcome.1,
        exited,
        output_drained = execution.output_drained.load(Ordering::SeqCst),
        output_watermark = execution.output_watermark.load(Ordering::SeqCst),
        "execution status snapshot"
    );
    Ok(ExecutionStatus {
        lifecycle: bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::TerminalLifecycle::ConventionalTerminalSession,
        session_end: if execution.terminal_session_ended.load(Ordering::SeqCst) {
            bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::TerminalSessionEnd::Ended
        } else if error.is_some() {
            bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::TerminalSessionEnd::RecoveryRequired
        } else if exited {
            bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::TerminalSessionEnd::Draining
        } else { bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::TerminalSessionEnd::Active },
        terminal_session_ended: execution.terminal_session_ended.load(Ordering::SeqCst),
        capture_integrity: if capture.complete {
            bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::TerminalCaptureIntegrity::Complete
        } else if error.is_some()
            // The capture dropped its oldest output.
            || capture.ended
        { bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::TerminalCaptureIntegrity::Incomplete
        } else { bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::TerminalCaptureIntegrity::Capturing },
        cleanup_complete: execution.cleanup_complete(cleanup_acknowledged),
        execution: reference.clone(),
        phase: if error.is_some() {
            ExecutionPhase::Failed
        } else if exited {
            ExecutionPhase::Exited
        } else {
            ExecutionPhase::Running
        },
        exit_code: if outcome.1.is_none() { outcome.0 } else { None },
        signal: outcome.1.clone(),
        error,
        output_drained: capture.ended,
        output_watermark: capture.watermark,
    })
}

/// A pane's execution, kept to read its final status once the pane has been shut
/// down and is no longer in the manager.
pub(crate) struct Ending {
    reference: ExecutionRef,
    execution: Arc<ExecutionCapture>,
    exited: Arc<AtomicBool>,
    cleanup: switchy_async::sync::watch::Receiver<Option<Result<(), String>>>,
}

impl Ending {
    pub(crate) const fn reference(&self) -> &ExecutionRef {
        &self.reference
    }

    /// The execution's status now.
    pub(crate) fn status(&self) -> Result<ExecutionStatus, ExecutionError> {
        status_of(
            &self.reference,
            &self.execution,
            self.exited.load(Ordering::SeqCst),
            matches!(&*self.cleanup.borrow(), Some(Ok(()))),
        )
    }
}

/// The executions of session `session_id`'s panes, to settle their durable launch
/// records after the session is shut down.
pub(crate) fn endings(
    host: &crate::runtime::PaneRuntimeHost,
    session_id: SessionId,
) -> Vec<Ending> {
    let Some(handle) = host.spawn_runtime_handle() else {
        return Vec::new();
    };
    let Ok(manager) = handle.0.lock() else {
        return Vec::new();
    };
    let Some(runtime) = manager.runtimes.get(&session_id) else {
        return Vec::new();
    };
    runtime
        .panes
        .iter()
        .filter_map(|(pane_id, pane)| {
            let token = pane.resurrection_state.lock().ok()?.observation_execution;
            Some(Ending {
                reference: ExecutionRef {
                    session_id: session_id.0,
                    pane_id: *pane_id,
                    execution_token: token,
                },
                execution: Arc::clone(&pane.execution),
                exited: Arc::clone(&pane.exited),
                cleanup: pane.cleanup.clone(),
            })
        })
        .collect()
}

pub(crate) fn screen(
    host: &crate::runtime::PaneRuntimeHost,
    reference: &ExecutionRef,
) -> Result<ExecutionScreen, ExecutionError> {
    screen_mode(host, reference, true)
}

/// Only the explicitly negotiated live presentation interface may call this.
pub(crate) fn live_screen(
    host: &crate::runtime::PaneRuntimeHost,
    reference: &ExecutionRef,
) -> Result<(ExecutionScreen, LiveRevision), ExecutionError> {
    capture_screen(host, reference, false)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LiveRevision {
    pub(crate) grid_revision: u64,
    pub(crate) reset_revision: u64,
    pub(crate) geometry_revision: u64,
    pub(crate) projected_watermark: u64,
    pub(crate) durable_watermark: u64,
    pub(crate) capture_failure: Option<String>,
}

pub(crate) fn live_revision(
    host: &crate::runtime::PaneRuntimeHost,
    reference: &ExecutionRef,
) -> Result<LiveRevision, ExecutionError> {
    let pane = ScreenSource::of(host, reference)?;
    let turn = pane.execution.turns.take();
    let _size = pane.size.lock().map_err(failed)?;
    let grid = pane.grid.lock().map_err(failed)?;
    drop(turn);
    let durable_watermark = match pane.execution.writer().map_err(failed)? {
        Some(writer) => writer.progress().map_err(failed)?.boundary.bytes,
        None => pane.execution.output_watermark.load(Ordering::SeqCst),
    };
    Ok(LiveRevision {
        grid_revision: grid.grid().revision(),
        reset_revision: grid.grid().reset_revision(),
        geometry_revision: pane.execution.geometry_revision.load(Ordering::SeqCst),
        projected_watermark: pane.execution.output_watermark.load(Ordering::SeqCst),
        durable_watermark,
        capture_failure: pane.execution.capture_failure(),
    })
}

/// What a pane's screen is read from, kept to read it without the runtime manager: while a
/// request waits for one pane, the others go on.
struct ScreenSource {
    size: Arc<Mutex<(u16, u16)>>,
    grid: Arc<Mutex<bmux_terminal_grid::TerminalGridStream>>,
    execution: Arc<ExecutionCapture>,
}

impl ScreenSource {
    fn of(
        host: &crate::runtime::PaneRuntimeHost,
        reference: &ExecutionRef,
    ) -> Result<Self, ExecutionError> {
        with_pane(host, reference, |pane| {
            Ok(Self {
                size: Arc::clone(&pane.last_requested_size),
                grid: Arc::clone(&pane.terminal_grid),
                execution: Arc::clone(&pane.execution),
            })
        })
    }
}

pub(crate) fn subscribe(
    host: &crate::runtime::PaneRuntimeHost,
    reference: &ExecutionRef,
) -> Result<switchy_async::sync::watch::Receiver<()>, ExecutionError> {
    with_pane(host, reference, |pane| Ok(pane.execution.subscribe()))
}

fn screen_mode(
    host: &crate::runtime::PaneRuntimeHost,
    reference: &ExecutionRef,
    durable: bool,
) -> Result<ExecutionScreen, ExecutionError> {
    capture_screen(host, reference, durable).map(|(screen, _)| screen)
}

fn capture_screen(
    host: &crate::runtime::PaneRuntimeHost,
    reference: &ExecutionRef,
    durable: bool,
) -> Result<(ExecutionScreen, LiveRevision), ExecutionError> {
    let pane = ScreenSource::of(host, reference)?;
    let (snapshot, text, revision, barrier) = {
        // Capture immutable grid and its cursor in ONE geometry/grid transaction.
        // Encoding after unlocking cannot invalidate this captured publication.
        let turn = pane.execution.turns.take();
        let _size = pane.size.lock().map_err(failed)?;
        let stream = pane.grid.lock().map_err(failed)?;
        drop(turn);
        let writer = pane.execution.writer().map_err(failed)?;
        let progress = writer
            .as_ref()
            .map(super::capture_writer::CaptureWriter::progress)
            .transpose()
            .map_err(failed)?;
        let projected_watermark = pane.execution.output_watermark.load(Ordering::SeqCst);
        let grid = stream.grid();
        let revision = LiveRevision {
            grid_revision: grid.revision(),
            reset_revision: grid.reset_revision(),
            geometry_revision: pane.execution.geometry_revision.load(Ordering::SeqCst),
            projected_watermark,
            durable_watermark: progress
                .as_ref()
                .map_or(projected_watermark, |p| p.boundary.bytes),
            capture_failure: pane.execution.capture_failure(),
        };
        let barrier = if durable {
            writer
                .zip(progress)
                .map(|(writer, progress)| (writer, progress.projected))
        } else {
            None
        };
        let snapshot = stream
            .try_snapshot(0, grid.height(), super::RESPONSE_OUTPUT_BUDGET)
            .ok_or_else(|| failed("screen exceeds response budget"))?;
        let text = bmux_terminal_grid::visible_text(grid, 0, grid.height());
        (snapshot, text, revision, barrier)
    };
    let encoded_grid = serde_json::to_vec(&snapshot).map_err(failed)?;
    if encoded_grid.len().saturating_add(text.len()) > super::RESPONSE_OUTPUT_BUDGET {
        return Err(failed("screen exceeds response budget"));
    }
    if let Some((writer, ticket)) = barrier {
        writer.wait_committed(ticket).map_err(failed)?;
    }
    Ok((
        ExecutionScreen {
            execution: reference.clone(),
            output_watermark: revision.projected_watermark,
            cols: snapshot.width,
            rows: snapshot.height,
            cursor_col: snapshot.cursor.col,
            cursor_row: snapshot.cursor.row,
            cursor_visible: snapshot.cursor.visible,
            text,
            encoded_grid,
        },
        revision,
    ))
}

/// The last `max_lines` logical lines of the main screen, its scrollback included, as far as
/// one response holds them.
pub(crate) fn history(
    host: &crate::runtime::PaneRuntimeHost,
    reference: &ExecutionRef,
    max_lines: u32,
) -> Result<bmux_pane_runtime_plugin_api::pane_runtime_capture_v1::CaptureHistory, ExecutionError> {
    // A long scrollback takes a while to read: not under the runtime manager.
    let pane = ScreenSource::of(host, reference)?;
    let (text, truncated, alternate_screen) = {
        let turn = pane.execution.turns.take();
        let stream = pane.grid.lock().map_err(failed)?;
        drop(turn);
        let grid = stream.grid();
        (
            bmux_terminal_grid::main_content_text(grid),
            grid.history_truncated(),
            grid.mode() == bmux_terminal_grid::GridMode::Alternate,
        )
    };
    let total = text.lines().count();
    let mut budget = super::RESPONSE_OUTPUT_BUDGET;
    let mut lines: Vec<String> = text
        .lines()
        .rev()
        .take(usize::try_from(max_lines).unwrap_or(usize::MAX))
        .take_while(|line| {
            // Each line's length is encoded beside it.
            let left = budget.checked_sub(line.len() + 16);
            budget = left.unwrap_or(0);
            left.is_some()
        })
        .map(str::to_owned)
        .collect();
    lines.reverse();
    Ok(bmux_pane_runtime_plugin_api::pane_runtime_capture_v1::CaptureHistory {
        lines,
        total: u64::try_from(total).map_err(failed)?,
        truncated,
        alternate_screen,
    })
}

pub(crate) fn validate_options(options: &ProgramOptions) -> Result<(), ExecutionError> {
    let invalid = |reason: &str| ExecutionError::InvalidOptions {
        reason: reason.into(),
    };
    if options.program.is_empty()
        || options.program.contains('\0')
        || options.args.iter().any(|arg| arg.contains('\0'))
    {
        return Err(invalid(
            "program and arguments must be non-NUL; program must not be empty",
        ));
    }
    validate_size(options.cols, options.rows)?;
    if options
        .env
        .iter()
        .any(|(key, value)| key.is_empty() || key.contains(['=', '\0']) || value.contains('\0'))
    {
        return Err(invalid("invalid environment entry"));
    }
    if let Some(cwd) = &options.cwd {
        let path = std::path::Path::new(cwd);
        if cwd.contains('\0') || !switchy_fs::is_absolute(path) || !crate::files::is_dir(path) {
            return Err(invalid(
                "cwd must be an existing absolute execution-host directory",
            ));
        }
    }
    if options.env.iter().any(|(key, _)| {
        matches!(
            key.as_str(),
            "TERM"
                | "COLORTERM"
                | "TERM_PROGRAM"
                | "TERM_PROGRAM_VERSION"
                | "BMUX_PANE_ID"
                | "APPLICATION_RESURRECTION_HOST"
        )
    }) {
        return Err(invalid(
            "environment cannot override runtime-owned terminal or execution identity",
        ));
    }
    Ok(())
}

fn validate_size(cols: u16, rows: u16) -> Result<(), ExecutionError> {
    let sides = 1..=bmux_terminal_grid::MAX_SCREEN_SIDE;
    if !sides.contains(&cols) || !sides.contains(&rows) {
        return Err(ExecutionError::InvalidOptions {
            reason: format!("PTY dimensions must be 1..={}", sides.end()),
        });
    }
    Ok(())
}

/// The verdict of `authorization`, a refusal as a denial.
async fn authorized(authorization: Authorization) -> Result<(), ExecutionError> {
    authorization.await.map_err(|error| ExecutionError::Denied {
        reason: error.to_string(),
    })
}

pub(crate) async fn create(
    host: &crate::runtime::PaneRuntimeHost,
    name: Option<String>,
    options: ProgramOptions,
    authorize: impl Fn(switchy_uuid::Uuid) -> Authorization + Send + Sync + 'static,
) -> Result<ExecutionRef, ExecutionError> {
    let authorize = Arc::new(authorize);
    // Authorization precedes observing the durable store/runtime installation.
    authorized(authorize(crate::ids::new_uuid())).await?;
    let reserve_authorize = Arc::clone(&authorize);
    let reservation = super::reservations::reserve(host, crate::ids::new_uuid(), options, move |id| {
        reserve_authorize(id)
    })
    .await
    .map_err(|error| match error {
        bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::TerminalRecoveryError::Denied { reason } => ExecutionError::Denied { reason },
        error => failed(format!("{error:?}")),
    })?;
    let launch_authorize = Arc::clone(&authorize);
    // Name is presentation only; durable admission owns the identity.
    let receipt =
        super::reservations::launch_named(host, &reservation, name, move |id| launch_authorize(id))
            .await
            .map_err(|error| failed(format!("{error:?}")))?;
    if receipt.error.is_some() {
        return Err(failed(format!(
            "launch requires reconciliation: {:?}",
            receipt.error
        )));
    }
    Ok(receipt.reservation.execution)
}

pub(super) async fn create_reserved(
    host: &crate::runtime::PaneRuntimeHost,
    name: Option<String>,
    options: ProgramOptions,
    reserved: Option<&ExecutionRef>,
    authorize: impl Fn(switchy_uuid::Uuid) -> Authorization + Send + Sync + 'static,
) -> Result<ExecutionRef, ExecutionError> {
    create_reserved_environment(host, name, options, reserved, None, authorize).await
}

fn install_environment(
    prepared: &super::PreparedFreshRuntime,
    environment: Option<
        Vec<bmux_pane_runtime_plugin_api::pane_runtime_environment_v1::EnvironmentEntry>,
    >,
) -> Result<(), ExecutionError> {
    if let Some(environment) = environment {
        for pane in prepared
            .runtime
            .as_ref()
            .expect("prepared runtime")
            .panes
            .values()
        {
            *pane.execution.exact_environment.lock().map_err(failed)? = Some(environment.clone());
        }
    }
    Ok(())
}

/// Start a program's session and publish it. Its startup runs as a plug-rt
/// task of its own; the session is recorded before its runtime is published,
/// and a commit that fails forgets it.
pub(super) async fn create_reserved_environment(
    host: &crate::runtime::PaneRuntimeHost,
    name: Option<String>,
    options: ProgramOptions,
    reserved: Option<&ExecutionRef>,
    environment: Option<
        Vec<bmux_pane_runtime_plugin_api::pane_runtime_environment_v1::EnvironmentEntry>,
    >,
    authorize: impl Fn(switchy_uuid::Uuid) -> Authorization + Send + Sync + 'static,
) -> Result<ExecutionRef, ExecutionError> {
    let authorize = Arc::new(authorize);
    let id = reserved.map_or_else(
        || SessionId(crate::ids::new_uuid()),
        |reference| SessionId(reference.session_id),
    );
    authorized(authorize(id.0)).await?;
    validate_options(&options)?;
    let handle = host
        .spawn_runtime_handle()
        .ok_or_else(|| failed("pane execution runtime is not registered"))?;
    let records = host.session_records();
    let host = host.clone();
    let reserved = reserved.cloned();
    // Owned by its own task: a caller that stops waiting leaves the startup
    // to settle (or roll back) rather than abandoning a half-started session.
    let started = bmux_plugin_sdk::rt::spawn(async move {
        let reserved = reserved.as_ref();
        let mut prepared = handle
            .0
            .lock()
            .map_err(failed)?
            .prepare_reserved_program_runtime(
                id,
                None,
                Some(super::PaneLaunchSpec {
                    program: options.program,
                    args: options.args,
                    cwd: options.cwd,
                    env: options.env,
                }),
                (options.rows, options.cols),
                reserved,
            )
            .map_err(failed)?;
        install_reserved_capture(&host, &prepared, reserved)?;
        install_environment(&prepared, environment)?;
        for pane in prepared
            .runtime
            .as_ref()
            .expect("prepared runtime")
            .panes
            .values()
        {
            let spawn_authorize = Arc::clone(&authorize);
            *pane.execution.spawn_authorization.lock().map_err(failed)? =
                Some(Arc::new(move || spawn_authorize(id.0)));
        }
        if let Err(error) = await_startup(&mut prepared).await {
            return Err(rollback_prepared(&mut prepared, error).await);
        }
        let reference = {
            let pane = prepared
                .runtime
                .as_ref()
                .expect("prepared runtime")
                .panes
                .values()
                .next()
                .expect("initial pane");
            ExecutionRef {
                session_id: id.0,
                pane_id: pane.meta.id,
                execution_token: pane
                    .resurrection_state
                    .lock()
                    .map_err(failed)?
                    .observation_execution,
            }
        };
        // Recorded before the runtime is published; a failed commit forgets it.
        if let Err(error) = authorized(authorize(id.0)).await {
            return Err(rollback_prepared(&mut prepared, error).await);
        }
        let starting = match host.record_session(id, name).await {
            Ok(starting) => starting,
            Err(error) => return Err(rollback_prepared(&mut prepared, failed(error)).await),
        };
        let commit = handle.0.lock().map_err(failed).and_then(|mut manager| {
            manager
                .commit_fresh_runtime(id, &mut prepared)
                .map_err(failed)
        });
        if let Err(error) = commit {
            let error = rollback_prepared(&mut prepared, error).await;
            if let Err(cleanup) = records.forget(id).await {
                switchy_log::warn!(session_id = %id.0, %cleanup, "unpublished session's record not forgotten");
            }
            return Err(error);
        }
        drop(starting);
        Ok(reference)
    });
    started
        .await
        .map_err(|_| failed("program startup ended before it settled"))?
}

async fn await_startup(prepared: &mut super::PreparedFreshRuntime) -> Result<(), ExecutionError> {
    match bmux_plugin_sdk::rt::time::timeout(Duration::from_secs(10), prepared.wait_until_ready())
        .await
    {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(ExecutionError::LaunchFailed {
            reason: error.to_string(),
        }),
        Err(_) => Err(ExecutionError::LaunchFailed {
            reason: "program startup timed out".into(),
        }),
    }
}

async fn rollback_prepared(
    prepared: &mut super::PreparedFreshRuntime,
    error: ExecutionError,
) -> ExecutionError {
    let mut cleanup = Vec::new();
    for pane in prepared
        .runtime
        .as_mut()
        .expect("uncommitted runtime")
        .panes
        .values_mut()
    {
        if let Err(error) = super::stop_unpublished_pane(pane).await {
            cleanup.push(error.to_string());
        }
    }
    if cleanup.is_empty() {
        error
    } else {
        ExecutionError::LaunchFailed {
            reason: format!("{error:?}; cleanup failed: {cleanup:?}"),
        }
    }
}

fn queued_input_authority(
    pane: &super::PaneRuntimeHandle,
    authority: super::input_authority::InputAuthority,
    deadline: Option<switchy_time::Instant>,
) -> super::input_authority::InputAuthority {
    let execution = Arc::clone(&pane.execution);
    let exited = Arc::clone(&pane.exited);
    let generation = Arc::clone(&pane.resurrection_state);
    let token = generation
        .lock()
        .ok()
        .map(|state| state.observation_execution);
    super::input_authority::InputAuthority::new(move || {
        let authority = authority.clone();
        let execution = Arc::clone(&execution);
        let exited = Arc::clone(&exited);
        let generation = Arc::clone(&generation);
        async move {
            authority.check().await.map_err(|error| error.to_string())?;
            let current = generation
                .lock()
                .map_err(|_| "execution identity poisoned".to_string())?
                .observation_execution;
            if token != Some(current) {
                return Err("queued input execution replaced".into());
            }
            if exited.load(Ordering::SeqCst)
                || execution.terminal_session_ended.load(Ordering::SeqCst)
                || execution.terminal_owner_retired.load(Ordering::SeqCst)
                || execution.capture_failure().is_some()
                || deadline.is_some_and(|deadline| switchy_time::Instant::now() >= deadline)
            {
                return Err("queued input authority ended".into());
            }
            Ok(())
        }
    })
}

/// Share (or withdraw) the execution's input with attached clients allowed to
/// write: its owner, holding the execution token, decides.
pub(crate) fn share_input(
    host: &crate::runtime::PaneRuntimeHost,
    reference: &ExecutionRef,
    shared: bool,
) -> Result<(), ExecutionError> {
    with_pane(host, reference, |_| Ok(()))?;
    host.share_input(reference.pane_id, shared);
    Ok(())
}

pub(crate) fn send(
    host: &crate::runtime::PaneRuntimeHost,
    reference: &ExecutionRef,
    data: Vec<u8>,
    authority: super::input_authority::InputAuthority,
) -> Result<(), ExecutionError> {
    if data.len() > 65_536 {
        return Err(ExecutionError::InvalidOptions {
            reason: "send exceeds 65536 bytes".into(),
        });
    }
    with_pane(host, reference, |pane| {
        if pane.exited.load(Ordering::SeqCst) {
            return Err(failed("execution has exited"));
        }
        let permit = Arc::clone(&pane.execution.admission)
            .try_acquire_owned()
            .map_err(failed)?;
        let authority = queued_input_authority(pane, authority, None);
        // The write's authority recheck runs on the PTY writer, but the host
        // answers it only while this invocation is retained: settle the write
        // before the invocation closes instead of re-authorizing afterwards.
        let receipt = super::input_authority::settlement_receipt(host).map_err(failed)?;
        let recording = host.pane_input_recording_data(&data);
        pane.input_tx
            .send(PaneRuntimeCommand::AdmittedInput(
                data, receipt, permit, authority,
            ))
            .map_err(failed)?;
        if let Some((sink, bytes)) = recording {
            sink.0.record(
                super::RecordingEventKind::PaneInputRaw,
                super::RecordingPayload::Bytes { data: bytes },
                super::RecordMeta {
                    session_id: Some(reference.session_id),
                    pane_id: Some(reference.pane_id),
                    client_id: None,
                },
            );
        }
        Ok(())
    })
}

pub(super) fn validate_alternate_source(
    grid: &bmux_terminal_grid::TerminalGrid,
    expected_grid_revision: u64,
) -> Result<(), ExecutionError> {
    if grid.mode() != bmux_terminal_grid::GridMode::Alternate {
        return Err(ExecutionError::InvalidOptions {
            reason: "execution sizing requires the alternate screen; normal-screen zoom is local"
                .into(),
        });
    }
    if grid.revision() != expected_grid_revision {
        return Err(failed(
            "stale source grid revision; refresh the structured source",
        ));
    }
    Ok(())
}

fn validate_view_size(cols: u16, rows: u16) -> Result<(), ExecutionError> {
    validate_size(cols, rows)?;
    let most = bmux_terminal_grid::MAX_SCREEN_CELLS;
    if usize::from(cols) * usize::from(rows) > most {
        return Err(ExecutionError::InvalidOptions {
            reason: format!("PTY dimensions exceed {most} cells"),
        });
    }
    Ok(())
}

/// An alternate-screen resize whose admitted capture prefix has drained,
/// waiting for its caller's authorization re-check before it commits
/// ([`commit_alternate_resize`]).
pub(crate) struct AlternateResize {
    execution: Arc<ExecutionCapture>,
    writer: Option<super::capture_writer::CaptureWriter>,
    reservation: Option<super::capture_writer::Reservation>,
}

/// Wait until everything admitted to `execution`'s capture before now has
/// been projected. The caller holds `execution.capture_order`.
fn drain_admitted_prefix(
    execution: &ExecutionCapture,
    writer: Option<&super::capture_writer::CaptureWriter>,
) -> Result<(), ExecutionError> {
    if let Some(writer) = writer {
        writer.check_open().map_err(failed)?;
        let boundary = writer.progress().map_err(failed)?.admitted.raw_end;
        writer
            .wait_projected_raw(boundary, Duration::from_secs(2))
            .map_err(failed)?;
    }
    let boundary = execution
        .durable_capture
        .lock()
        .map_err(failed)?
        .as_ref()
        .map(super::durable_capture::DurableCapture::raw_bytes);
    if let Some(boundary) = boundary {
        execution.wait_for_projection(boundary).map_err(failed)?;
    }
    Ok(())
}

/// Conditional last-writer execution sizing, never view state or layout
/// mutation, first step: reserve capacity and drain the admitted capture
/// prefix outside the manager. The caller re-checks its authorization after
/// this (the drain may wait) and before [`commit_alternate_resize`].
pub(crate) fn drain_for_alternate_resize(
    host: &crate::runtime::PaneRuntimeHost,
    reference: &ExecutionRef,
    cols: u16,
    rows: u16,
) -> Result<AlternateResize, ExecutionError> {
    validate_view_size(cols, rows)?;
    let execution = with_pane(host, reference, |pane| Ok(Arc::clone(&pane.execution)))?;
    let writer = execution.writer().map_err(failed)?;
    let reservation = writer
        .as_ref()
        .map(super::capture_writer::CaptureWriter::reserve_resize)
        .transpose()
        .map_err(failed)?;
    let order = execution.capture_order.lock().map_err(failed)?;
    let drained = drain_admitted_prefix(&execution, writer.as_ref());
    drop(order);
    drained?;
    Ok(AlternateResize {
        execution,
        writer,
        reservation,
    })
}

/// Second step of [`drain_for_alternate_resize`], after the caller's
/// re-check: under the capture order, drain what was admitted since (usually
/// nothing), then revalidate identity and mode in the same geometry
/// transaction that commits the resize.
pub(crate) fn commit_alternate_resize(
    host: &crate::runtime::PaneRuntimeHost,
    reference: &ExecutionRef,
    drained: AlternateResize,
    expected_grid_revision: u64,
    cols: u16,
    rows: u16,
) -> Result<(), ExecutionError> {
    let AlternateResize {
        execution,
        writer,
        reservation,
    } = drained;
    let order = execution.capture_order.lock().map_err(failed)?;
    drain_admitted_prefix(&execution, writer.as_ref())?;
    let mut ticket = None;
    let result = with_pane(host, reference, |pane| {
        if !Arc::ptr_eq(&execution, &pane.execution) {
            return Err(ExecutionError::StaleExecution);
        }
        if pane.exited.load(Ordering::SeqCst)
            || execution.terminal_session_ended.load(Ordering::SeqCst)
            || execution.terminal_owner_retired.load(Ordering::SeqCst)
            || execution.capture_failure().is_some()
        {
            return Err(failed("execution is not available for sizing"));
        }
        let permit = Arc::clone(&execution.admission)
            .try_acquire_owned()
            .map_err(failed)?;
        pane.resize_pty_under_order(
            rows,
            cols,
            Some(permit),
            reservation,
            &mut ticket,
            Some(expected_grid_revision),
        )?;
        // This request is the latest: a layout size asked for before it must not replace it.
        pane.execution.layout_size.lock().map_err(failed)?.take();
        if ticket.is_none()
            && let Some(writer) = &writer
        {
            ticket = Some(writer.progress().map_err(failed)?.projected);
        }
        Ok(())
    });
    drop(order);
    result?;
    if let (Some(writer), Some(ticket)) = (writer, ticket) {
        writer.wait_committed(ticket).map_err(failed)?;
    }
    Ok(())
}

pub(crate) fn resize_ordered(
    host: &crate::runtime::PaneRuntimeHost,
    reference: &ExecutionRef,
    cols: u16,
    rows: u16,
) -> Result<(), ExecutionError> {
    with_pane(host, reference, |pane| {
        if pane.execution.writer().map_err(failed)?.is_none()
            && pane
                .execution
                .durable_capture
                .lock()
                .map_err(failed)?
                .is_none()
        {
            return Err(failed(
                "ordered-events-v1 capture is not available for this execution",
            ));
        }
        Ok(())
    })?;
    resize(host, reference, cols, rows)
}

pub(crate) fn resize(
    host: &crate::runtime::PaneRuntimeHost,
    reference: &ExecutionRef,
    cols: u16,
    rows: u16,
) -> Result<(), ExecutionError> {
    validate_size(cols, rows)?;
    let execution = with_pane(host, reference, |pane| Ok(Arc::clone(&pane.execution)))?;
    let writer = execution.writer().map_err(failed)?;
    if writer.is_none() {
        return with_pane(host, reference, |pane| {
            if pane.exited.load(Ordering::SeqCst) {
                return Err(failed("execution has exited"));
            }
            let permit = Arc::clone(&pane.execution.admission)
                .try_acquire_owned()
                .map_err(failed)?;
            if *pane.last_requested_size.lock().map_err(failed)? == (rows, cols) {
                return Ok(());
            }
            let revision = pane.execution.geometry_revision.load(Ordering::SeqCst);
            pane.resize_pty_admitted(rows, cols, Some(permit));
            if pane.execution.geometry_revision.load(Ordering::SeqCst) == revision {
                return Err(failed("terminal geometry could not be committed"));
            }
            Ok(())
        });
    }
    // Capacity and the ordering fence are acquired without the runtime manager.
    let reservation = writer
        .as_ref()
        .map(super::capture_writer::CaptureWriter::reserve_resize)
        .transpose()
        .map_err(failed)?;
    let order = execution.capture_order.lock().map_err(failed)?;
    if let Some(writer) = &writer {
        writer.check_open().map_err(failed)?;
        let boundary = writer.progress().map_err(failed)?.admitted.raw_end;
        writer
            .wait_projected_raw(boundary, Duration::from_secs(2))
            .map_err(failed)?;
    }
    let mut ticket = None;
    let result = with_pane(host, reference, |pane| {
        if pane.exited.load(Ordering::SeqCst) {
            return Err(failed("execution has exited"));
        }
        let permit = Arc::clone(&pane.execution.admission)
            .try_acquire_owned()
            .map_err(failed)?;
        // This request is the latest: a layout size asked for before it must not replace it.
        pane.execution.layout_size.lock().map_err(failed)?.take();
        if *pane.last_requested_size.lock().map_err(failed)? == (rows, cols) {
            if let Some(writer) = &writer {
                ticket = Some(writer.progress().map_err(failed)?.projected);
            }
            return Ok(());
        }
        let geometry_revision = pane.execution.geometry_revision.load(Ordering::SeqCst);
        pane.resize_pty_under_order(rows, cols, Some(permit), reservation, &mut ticket, None)?;
        if pane.execution.geometry_revision.load(Ordering::SeqCst) == geometry_revision
            || *pane.last_requested_size.lock().map_err(failed)? != (rows, cols)
        {
            return Err(failed("terminal geometry could not be committed"));
        }
        pane.execution.notify();
        Ok(())
    });
    drop(order);
    result?;
    if let (Some(writer), Some(ticket)) = (writer, ticket) {
        writer.wait_committed(ticket).map_err(failed)?;
    }
    Ok(())
}

/// Commit the size the pane's layout last asked for (`ExecutionCapture::layout_size`) to an
/// ordered capture's terminal, as [`resize`] commits an execution client's: the PTY, the grid
/// and the capture's resize event in one ordered transaction.
///
/// The layout asks while holding the runtime manager, where the capture's ordering fence
/// cannot be waited for; this runs after, on a blocking worker. Requests coalesce: each run
/// takes the latest size under the capture order, so a run that finds none left has nothing to
/// do. Until the terminal's master is installed the size stays pending, and the pane's startup
/// runs this again once it is.
///
/// Returns whether that is done. It is not while the pane's reader is behind with output it
/// admitted before: the size then stays pending, and the caller has to try again, as a pane
/// must always take its size.
pub(super) fn apply_layout_resize(
    host: &crate::runtime::PaneRuntimeHost,
    reference: &ExecutionRef,
) -> Result<bool, ExecutionError> {
    let execution = with_pane(host, reference, |pane| Ok(Arc::clone(&pane.execution)))?;
    let Some(writer) = execution.writer().map_err(failed)? else {
        return Ok(true);
    };
    let reservation = writer.reserve_resize().map_err(failed)?;
    let order = execution.capture_order.lock().map_err(failed)?;
    if execution.master.lock().map_err(failed)?.is_none() || execution.layout_size.lock().map_err(failed)?.is_none()
    {
        return Ok(true);
    }
    writer.check_open().map_err(failed)?;
    let boundary = writer.progress().map_err(failed)?.admitted.raw_end;
    if let Err(error) = writer.wait_projected_raw(boundary, Duration::from_secs(2)) {
        // The wait ends early when the capture fails, which ends the pane's program too.
        writer.check_open().map_err(failed)?;
        switchy_log::debug!(pane_id = %reference.pane_id, %error, "a pane's size waits for its reader");
        return Ok(false);
    }
    let mut ticket = None;
    let result = with_pane(host, reference, |pane| {
        if !Arc::ptr_eq(&execution, &pane.execution) {
            return Err(ExecutionError::StaleExecution);
        }
        if pane.exited.load(Ordering::SeqCst) {
            return Ok(());
        }
        let Some((rows, cols)) = execution.layout_size.lock().map_err(failed)?.take() else {
            return Ok(());
        };
        // The grid may already have this size while the terminal does not (the grid took it
        // before the capture was ordered): only both having it makes this a no-op.
        let opened = execution
            .master
            .lock()
            .map_err(failed)?
            .as_ref()
            .and_then(|master| master.size().ok())
            .map(|size| (size.rows, size.cols));
        if opened == Some((rows, cols))
            && *pane.last_requested_size.lock().map_err(failed)? == (rows, cols)
        {
            return Ok(());
        }
        pane.resize_pty_under_order(rows, cols, None, Some(reservation), &mut ticket, None)
    });
    drop(order);
    result?;
    if let Some(ticket) = ticket {
        writer.wait_committed(ticket).map_err(failed)?;
    }
    Ok(true)
}

pub(crate) fn presentation_wait_capabilities()
-> bmux_pane_runtime_plugin_api::pane_runtime_presentation_wait_v1::WaitCapabilities {
    bmux_pane_runtime_plugin_api::pane_runtime_presentation_wait_v1::WaitCapabilities {
        schema_version: 1,
        max_timeout_ms: 1000,
        max_response_bytes: 4 * 1024 * 1024,
        token_bytes: 32,
    }
}

fn validate_presentation_wait(
    after: Option<&[u8]>,
    timeout_ms: u32,
    max_bytes: u32,
) -> Result<(), bmux_pane_runtime_plugin_api::pane_runtime_presentation_wait_v1::WaitError> {
    use bmux_pane_runtime_plugin_api::pane_runtime_presentation_wait_v1::WaitError;
    let caps = presentation_wait_capabilities();
    if after.is_some_and(|token| token.len() != 32)
        || timeout_ms > caps.max_timeout_ms
        || max_bytes == 0
        || max_bytes > caps.max_response_bytes
    {
        return Err(WaitError::InvalidRequest {
            reason: "requires 32-byte token, timeout <=1000ms and response budget 1..=4194304"
                .into(),
        });
    }
    Ok(())
}

fn presentation_revision(
    screen: &ExecutionScreen,
    state: &ExecutionStatus,
) -> Result<Vec<u8>, ExecutionError> {
    // Include protocol/parser state and geometry even when no output byte was
    // appended. Lifecycle changes wake completion without inventing output.
    Ok(switchy_digest::sha256(serde_json::to_vec(&(screen, state)).map_err(failed)?).to_vec())
}

pub(crate) async fn wait_present<A: std::future::Future<Output = Result<(), ExecutionError>>>(
    host: &crate::runtime::PaneRuntimeHost,
    reference: &ExecutionRef,
    after: Option<&[u8]>,
    timeout_ms: u32,
    max_bytes: u32,
    authorize: impl Fn() -> A,
) -> Result<
    Option<bmux_pane_runtime_plugin_api::pane_runtime_presentation_wait_v1::PresentationFrame>,
    bmux_pane_runtime_plugin_api::pane_runtime_presentation_wait_v1::WaitError,
> {
    use bmux_pane_runtime_plugin_api::pane_runtime_presentation_wait_v1::{
        PresentationFrame, WaitError,
    };
    validate_presentation_wait(after, timeout_ms, max_bytes)?;
    let authority = |error| WaitError::Authority { error };
    // This bounded wait owns no cursor or journal. Dropping the client request
    // cannot consume a frame; a retry supplies the same immutable token.
    {
        let mut changes =
            with_pane(host, reference, |pane| Ok(pane.execution.subscribe())).map_err(authority)?;
        let deadline = bmux_plugin_sdk::rt::time::Instant::now()
            + Duration::from_millis(u64::from(timeout_ms));
        loop {
            authorize().await.map_err(authority)?;
            let screen = screen(host, reference).map_err(|error| match error {
                ExecutionError::OperationFailed { ref reason }
                    if reason == "screen exceeds response budget" =>
                {
                    WaitError::Oversized { max_bytes }
                }
                error => authority(error),
            })?;
            let state = status(host, reference).map_err(authority)?;
            let revision = presentation_revision(&screen, &state).map_err(authority)?;
            if after != Some(revision.as_slice()) {
                let frame = PresentationFrame { revision, screen };
                let size = serde_json::to_vec(&frame)
                    .map_err(|error| authority(failed(error)))?
                    .len();
                if size > max_bytes as usize {
                    return Err(WaitError::Oversized { max_bytes });
                }
                return Ok(Some(frame));
            }
            if bmux_plugin_sdk::rt::time::Instant::now() >= deadline {
                return Ok(None);
            }
            bmux_plugin_sdk::rt::time::timeout_at(deadline, changes.changed())
                .await
                .map_or(Ok(()), |result| {
                    result.map_err(|error| authority(failed(error)))
                })?;
        }
    }
}

pub(crate) async fn wait<A: std::future::Future<Output = Result<(), ExecutionError>>>(
    host: &crate::runtime::PaneRuntimeHost,
    reference: &ExecutionRef,
    timeout_ms: u32,
    authorize: impl Fn() -> A,
) -> Result<ExecutionStatus, ExecutionError> {
    if timeout_ms > 30_000 {
        return Err(ExecutionError::InvalidOptions {
            reason: "wait timeout exceeds 30000ms; poll again".into(),
        });
    }
    {
        // Subscribe before inspecting authority: a change racing the initial
        // snapshot remains pending, even before changed() is first awaited.
        let mut changes = with_pane(host, reference, |pane| Ok(pane.execution.subscribe()))?;
        let deadline = bmux_plugin_sdk::rt::time::Instant::now()
            + Duration::from_millis(u64::from(timeout_ms));
        loop {
            authorize().await?;
            let current = status(host, reference)?;
            if current.error.is_some()
                || (!matches!(current.phase, ExecutionPhase::Running)
                    && current.output_drained
                    && current.terminal_session_ended)
                || bmux_plugin_sdk::rt::time::Instant::now() >= deadline
            {
                return Ok(current);
            }
            bmux_plugin_sdk::rt::time::timeout_at(deadline, changes.changed())
                .await
                .map_or(Ok(()), |result| result.map_err(failed))?;
        }
    }
}

pub(crate) async fn terminate<A: std::future::Future<Output = Result<(), ExecutionError>>>(
    host: &crate::runtime::PaneRuntimeHost,
    reference: &ExecutionRef,
    grace_ms: u32,
    authorize: impl Fn() -> A,
) -> Result<ExecutionStatus, ExecutionError> {
    {
        if grace_ms > 30_000 {
            return Err(ExecutionError::InvalidOptions {
                reason: "termination grace exceeds 30000ms".into(),
            });
        }
        let mut changes = with_pane(host, reference, |pane| Ok(pane.execution.subscribe()))?;
        let signal = async |signal| {
            authorize().await?;
            with_pane(host, reference, |pane| {
                pane.execution
                    .signal_owned_group(host, signal)
                    .map_err(failed)
            })
        };
        signal(StopAction::Cooperative).await?;
        let deadline =
            bmux_plugin_sdk::rt::time::Instant::now() + Duration::from_millis(u64::from(grace_ms));
        loop {
            authorize().await?;
            let settled = with_pane(host, reference, |pane| {
                Ok(pane.exited.load(Ordering::SeqCst)
                    && pane.execution.output_drained.load(Ordering::SeqCst))
            })?;
            if settled || bmux_plugin_sdk::rt::time::Instant::now() >= deadline {
                break;
            }
            bmux_plugin_sdk::rt::time::timeout_at(deadline, changes.changed())
                .await
                .map_or(Ok(()), |result| result.map_err(failed))?;
        }
        // Failed phase is not evidence of process death.
        signal(StopAction::Force).await?;
        await_cleanup_acknowledgement(host, reference, &authorize).await?;
        authorize().await?;
        status(host, reference)
    }
}

async fn await_cleanup_acknowledgement<
    A: std::future::Future<Output = Result<(), ExecutionError>>,
>(
    host: &crate::runtime::PaneRuntimeHost,
    reference: &ExecutionRef,
    authorize: impl Fn() -> A,
) -> Result<(), ExecutionError> {
    let mut cleanup = with_pane(host, reference, |pane| Ok(pane.cleanup.clone()))?;
    let deadline = bmux_plugin_sdk::rt::time::Instant::now() + Duration::from_secs(30);
    loop {
        authorize().await?;
        // Revalidate the generation and session after every wake.
        with_pane(host, reference, |_| Ok(()))?;
        match cleanup.borrow_and_update().clone() {
            Some(Ok(())) => return Ok(()),
            Some(Err(error)) => return Err(failed(error)),
            None => {}
        }
        if bmux_plugin_sdk::rt::time::timeout_at(deadline, cleanup.changed())
            .await
            .is_err()
        {
            authorize().await?;
            return Err(failed(
                "execution group/thread cleanup not acknowledged; recovery required",
            ));
        }
        // Channel loss is not an acknowledgement; the next authority check
        // reports session loss, or retained failure is returned explicitly.
        if cleanup.has_changed().is_err() && cleanup.borrow().is_none() {
            return Err(failed(
                "execution cleanup owner disconnected without acknowledgement",
            ));
        }
    }
}

/// Live human-input acknowledgment: PTY write/flush only, never durability or
/// application consumption. Admission is bounded and the manager lock is released
/// before waiting. A timeout is uncertain and must not trigger an automatic retry.
pub(super) fn send_human_recorded_acknowledged(
    host: &crate::runtime::PaneRuntimeHost,
    reference: &ExecutionRef,
    data: Vec<u8>,
    authority: super::input_authority::InputAuthority,
) -> Result<(), ExecutionError> {
    let sink = host
        .recording_sink()
        .ok_or_else(|| failed("recording sink unavailable"))?;
    send_human_acknowledged(host, reference, data.clone(), authority)?;
    // Fresh-effect caller owns deduplication. This enqueue is volatile; failure
    // after PTY write is uncertain and must close the epoch, never replay input.
    let result = sink.0.record_checked(
        super::RecordingEventKind::PaneInputRaw,
        super::RecordingPayload::Bytes { data },
        super::RecordMeta {
            session_id: Some(reference.session_id),
            pane_id: Some(reference.pane_id),
            client_id: None,
        },
    );
    if let Err(error) = result {
        with_pane(host, reference, |pane| {
            pane.execution
                .fail_capture(&format!("human input recording failed: {error}"));
            Ok(())
        })?;
        return Err(failed(error));
    }
    Ok(())
}

pub(super) fn send_human_acknowledged(
    host: &crate::runtime::PaneRuntimeHost,
    reference: &ExecutionRef,
    data: Vec<u8>,
    authority: super::input_authority::InputAuthority,
) -> Result<(), ExecutionError> {
    if data.is_empty() || data.len() > 16_384 {
        return Err(ExecutionError::InvalidOptions {
            reason: "human input must contain 1..=16384 bytes".into(),
        });
    }
    send_acknowledged(host, reference, data, authority)
}

pub(super) fn send_acknowledged(
    host: &crate::runtime::PaneRuntimeHost,
    reference: &ExecutionRef,
    data: Vec<u8>,
    authority: super::input_authority::InputAuthority,
) -> Result<(), ExecutionError> {
    let (sender, receiver) = switchy_thread::sync::mpsc::sync_channel(1);
    with_pane(host, reference, |pane| {
        if pane.exited.load(Ordering::SeqCst)
            || pane.execution.terminal_session_ended.load(Ordering::SeqCst)
            || pane.execution.capture_failure().is_some()
        {
            return Err(failed("execution is not accepting input"));
        }
        let permit = Arc::clone(&pane.execution.admission)
            .try_acquire_owned()
            .map_err(failed)?;
        let authority = queued_input_authority(
            pane,
            authority,
            Some(switchy_time::Instant::now() + Duration::from_secs(5)),
        );
        pane.input_tx
            .send(PaneRuntimeCommand::AdmittedInput(
                data,
                super::input_authority::WriteReceiptSender::Sync(sender),
                permit,
                authority,
            ))
            .map_err(failed)
    })?;
    receiver
        .recv_timeout(Duration::from_secs(5))
        .map_err(failed)?
        .map_err(failed)
}

fn install_reserved_capture(
    host: &crate::runtime::PaneRuntimeHost,
    prepared: &super::PreparedFreshRuntime,
    reserved: Option<&ExecutionRef>,
) -> Result<(), ExecutionError> {
    if let Some(reference) = reserved {
        let capture = super::reservations::create_capture(host, reference)
            .map_err(|error| failed(format!("{error:?}")))?;
        let pane = prepared
            .runtime
            .as_ref()
            .expect("prepared runtime")
            .panes
            .values()
            .next()
            .expect("prepared pane");
        *pane.execution.durable_capture.lock().map_err(failed)? = Some(capture);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::StopAction;

    #[test]
    fn alternate_view_size_is_bounded_before_runtime_lookup() {
        for (cols, rows) in [(0, 1), (1, 0), (4097, 1), (1, 4097), (4096, 193)] {
            assert!(matches!(
                super::validate_view_size(cols, rows),
                Err(super::ExecutionError::InvalidOptions { .. })
            ));
        }
        for (cols, rows) in [(1, 1), (4096, 1), (1, 4096), (4096, 192)] {
            assert!(super::validate_view_size(cols, rows).is_ok());
        }
    }

    #[test]
    fn alternate_source_rejects_normal_stale_and_reentered_screen() {
        let mut source = bmux_terminal_grid::TerminalGridStream::new(
            10,
            2,
            bmux_terminal_grid::GridLimits::default(),
        )
        .unwrap();
        let normal = source.grid().revision();
        assert!(super::validate_alternate_source(source.grid(), normal).is_err());
        source.process(b"\x1b[?1049h");
        let alternate = source.grid().revision();
        assert!(super::validate_alternate_source(source.grid(), alternate).is_ok());
        assert!(super::validate_alternate_source(source.grid(), normal).is_err());
        source.process(b"\x1b[?1049l\x1b[?1049h");
        assert!(super::validate_alternate_source(source.grid(), alternate).is_err());
    }

    #[test]
    fn alternate_resize_size_is_validated_before_runtime_access() {
        let host = crate::runtime::PaneRuntimeHost::detached();
        let execution = super::ExecutionRef {
            session_id: crate::ids::new_uuid(),
            pane_id: crate::ids::new_uuid(),
            execution_token: crate::ids::new_uuid(),
        };
        assert!(matches!(
            super::drain_for_alternate_resize(&host, &execution, 0, 24),
            Err(super::ExecutionError::InvalidOptions { .. })
        ));
    }

    #[switchy_async::test]
    async fn execution_keeps_live_drain_and_committed_capture_distinct() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let capture = super::super::durable_capture::DurableCapture::create(root.path()).unwrap();
        let (writer, mut owner) =
            super::super::capture_writer::CaptureWriter::start(capture).unwrap();
        let execution = super::ExecutionCapture::default();
        *execution.capture_writer.lock().unwrap() = Some(writer.clone());
        let ticket = writer
            .reserve_output()
            .unwrap()
            .output(b"tail".to_vec())
            .unwrap();
        writer.wait_committed(ticket).unwrap();
        // Disk may run ahead of projection, but v4 status cannot claim unseen
        // projected bytes. Nor does observed live EOF imply durable clean EOF.
        assert_eq!(execution.capture_state().watermark, 0);
        execution.output_watermark.store(4, super::Ordering::SeqCst);
        assert_eq!(execution.capture_state().watermark, 4);
        execution
            .output_drained
            .store(true, super::Ordering::SeqCst);
        assert!(!execution.capture_state().complete);
        let end = writer.reserve_end().unwrap().end(None).unwrap();
        writer.wait_committed(end).unwrap();
        assert!(execution.capture_state().complete);
        owner.take().join().unwrap();
    }

    #[switchy_async::test]
    async fn a_status_read_while_the_capture_ends_never_calls_it_cut() {
        use bmux_pane_runtime_plugin_api::pane_runtime_execution_v4::TerminalCaptureIntegrity;
        let reference = super::ExecutionRef {
            session_id: crate::ids::new_uuid(),
            pane_id: crate::ids::new_uuid(),
            execution_token: crate::ids::new_uuid(),
        };
        for _ in 0..50 {
            let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
            let capture =
                super::super::durable_capture::DurableCapture::create(root.path()).unwrap();
            let (writer, mut owner) =
                super::super::capture_writer::CaptureWriter::start(capture).unwrap();
            let execution = super::ExecutionCapture::default();
            *execution.capture_writer.lock().unwrap() = Some(writer.clone());
            // As the PTY reader leaves it: drained, with the end admitted and not yet stored.
            execution
                .output_drained
                .store(true, super::Ordering::SeqCst);
            let before = super::status_of(&reference, &execution, true, true).unwrap();
            assert_eq!(before.capture_integrity, TerminalCaptureIntegrity::Capturing);
            assert!(!before.output_drained);
            writer.reserve_end().unwrap().end(None).unwrap();
            loop {
                let status = super::status_of(&reference, &execution, true, true).unwrap();
                assert_eq!(status.error, None);
                if status.output_drained {
                    assert_eq!(status.capture_integrity, TerminalCaptureIntegrity::Complete);
                    break;
                }
                assert_eq!(status.capture_integrity, TerminalCaptureIntegrity::Capturing);
            }
            owner.take().join().unwrap();
        }
    }

    #[switchy_async::test]
    async fn execution_capture_failure_never_acknowledges_clean_completion() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let capture = super::super::durable_capture::DurableCapture::create(root.path()).unwrap();
        let (writer, mut owner) =
            super::super::capture_writer::CaptureWriter::start(capture).unwrap();
        let execution = super::ExecutionCapture::default();
        *execution.capture_writer.lock().unwrap() = Some(writer.clone());
        execution
            .output_drained
            .store(true, super::Ordering::SeqCst);
        writer.fail("injected persistence failure");
        assert!(!execution.capture_state().complete);
        assert_eq!(
            execution.capture_failure().as_deref(),
            Some("injected persistence failure")
        );
        assert!(writer.reserve_resize().is_err());
        owner.take().join().unwrap();
    }

    #[test]
    fn resize_barrier_waits_for_committed_projection_not_capture_or_early_watermark() {
        let execution = switchy_thread::sync::Arc::new(super::ExecutionCapture::default());
        let (started_tx, started_rx) = switchy_thread::sync::mpsc::channel();
        let (done_tx, done_rx) = switchy_thread::sync::mpsc::channel();
        let worker = switchy_thread::sync::Arc::clone(&execution);
        let thread = switchy_thread::thread::spawn(move || {
            let _order = worker.capture_order.lock().unwrap();
            started_tx.send(()).unwrap();
            worker.wait_for_projection(1024).unwrap();
            done_tx.send(()).unwrap();
        });
        started_rx.recv().unwrap();
        execution
            .output_watermark
            .store(1024, super::Ordering::SeqCst);
        assert!(done_rx.try_recv().is_err());
        // Parser publication does not need the capture gate or a new raw read.
        execution.commit_projection().unwrap();
        done_rx
            .recv_timeout(bmux_test_support::wait::HANG_GUARD)
            .unwrap();
        thread.join().unwrap();
    }

    #[test]
    fn resize_barrier_accepts_an_already_projected_boundary() {
        let execution = super::ExecutionCapture::default();
        execution
            .output_watermark
            .store(2048, super::Ordering::SeqCst);
        execution.commit_projection().unwrap();
        execution.wait_for_projection(1024).unwrap();
    }

    fn presentation_state() -> (super::ExecutionScreen, super::ExecutionStatus) {
        let reference = super::ExecutionRef {
            session_id: crate::ids::new_uuid(),
            pane_id: crate::ids::new_uuid(),
            execution_token: crate::ids::new_uuid(),
        };
        let screen = super::ExecutionScreen {
            execution: reference.clone(),
            output_watermark: 0,
            cols: 8,
            rows: 2,
            cursor_col: 0,
            cursor_row: 0,
            cursor_visible: true,
            text: String::new(),
            encoded_grid: b"protocol-a".to_vec(),
        };
        let state = serde_json::from_value(serde_json::json!({"execution":reference,"phase":"running","lifecycle":"conventional_terminal_session","session_end":"active","terminal_session_ended":false,"capture_integrity":"capturing","exit_code":null,"signal":null,"output_drained":false,"output_watermark":0,"cleanup_complete":false,"error":null})).unwrap();
        (screen, state)
    }

    #[test]
    fn presentation_revision_covers_resize_protocol_and_end_without_output() {
        let (mut screen, mut state) = presentation_state();
        let original = super::presentation_revision(&screen, &state).unwrap();
        assert_eq!(original.len(), 32);
        assert_eq!(
            original,
            super::presentation_revision(&screen, &state).unwrap()
        );
        screen.cols += 1;
        assert_ne!(
            original,
            super::presentation_revision(&screen, &state).unwrap()
        );
        screen.cols -= 1;
        screen.encoded_grid = b"protocol-b".to_vec();
        assert_ne!(
            original,
            super::presentation_revision(&screen, &state).unwrap()
        );
        screen.encoded_grid = b"protocol-a".to_vec();
        state.terminal_session_ended = true;
        assert_ne!(
            original,
            super::presentation_revision(&screen, &state).unwrap()
        );
    }

    #[test]
    fn presentation_wait_bounds_are_explicit() {
        assert!(super::validate_presentation_wait(Some(&[0; 32]), 1000, 4 * 1024 * 1024).is_ok());
        assert!(super::validate_presentation_wait(Some(&[0; 31]), 1000, 100).is_err());
        assert!(super::validate_presentation_wait(None, 1001, 100).is_err());
        assert!(super::validate_presentation_wait(None, 1000, 0).is_err());
        assert!(super::validate_presentation_wait(None, 1000, 4 * 1024 * 1024 + 1).is_err());
    }

    #[switchy_async::test]
    async fn canceled_wait_does_not_consume_token_or_notification() {
        let capture = super::ExecutionCapture::default();
        let mut changes = capture.subscribe();
        let (screen, state) = presentation_state();
        let token = super::presentation_revision(&screen, &state).unwrap();
        let canceled = changes.changed();
        drop(canceled);
        capture.notify();
        changes.changed().await.unwrap();
        assert_eq!(
            token,
            super::presentation_revision(&screen, &state).unwrap()
        );
    }

    #[test]
    fn retirement_releases_lease_before_publishing_without_fabricating_eof() {
        let capture = super::ExecutionCapture::default();
        assert!(
            capture
                .finish_owner_retirement(|| panic!("active scope must retain lease"))
                .is_err()
        );
        capture
            .terminal_session_ended
            .store(true, super::Ordering::SeqCst);
        assert!(
            capture
                .finish_owner_retirement(|| bmux_error::bail!("lease failure"))
                .is_err()
        );
        assert!(!capture.terminal_owner_retired.load(super::Ordering::SeqCst));
        capture
            .finish_owner_retirement(|| {
                assert!(!capture.terminal_owner_retired.load(super::Ordering::SeqCst));
                assert!(!capture.output_drained.load(super::Ordering::SeqCst));
                Ok(())
            })
            .unwrap();
        assert!(capture.terminal_owner_retired.load(super::Ordering::SeqCst));
        assert!(!capture.output_drained.load(super::Ordering::SeqCst));
    }

    #[test]
    fn natural_cleanup_completes_without_kill_or_capture_eof() {
        let capture = super::ExecutionCapture::default();
        capture
            .terminal_session_ended
            .store(true, super::Ordering::SeqCst);
        capture
            .terminal_owner_retired
            .store(true, super::Ordering::SeqCst);

        assert!(capture.cleanup_complete(true));
        assert!(!capture.group_kill_issued.load(super::Ordering::SeqCst));
        assert!(!capture.target_stop_issued.load(super::Ordering::SeqCst));
        assert!(!capture.output_drained.load(super::Ordering::SeqCst));
        assert_eq!(*capture.outcome.lock().unwrap(), (None, None, None));
    }

    #[test]
    fn cleanup_requires_resource_acknowledgement_and_retired_authority() {
        let capture = super::ExecutionCapture::default();
        capture
            .group_kill_issued
            .store(true, super::Ordering::SeqCst);
        capture.output_drained.store(true, super::Ordering::SeqCst);
        capture
            .terminal_session_ended
            .store(true, super::Ordering::SeqCst);

        // Killing, actual EOF, and session end cannot replace owner retirement.
        assert!(!capture.cleanup_complete(true));
        capture
            .terminal_owner_retired
            .store(true, super::Ordering::SeqCst);
        assert!(!capture.cleanup_complete(false));
        assert!(capture.cleanup_complete(true));
    }

    #[test]
    fn acknowledged_cleanup_does_not_hide_cleanup_failure_or_change_capture_truth() {
        let capture = super::ExecutionCapture::default();
        capture
            .terminal_owner_retired
            .store(true, super::Ordering::SeqCst);
        capture.output_drained.store(true, super::Ordering::SeqCst);
        capture.record_cleanup_error("resource cleanup failed".into());

        assert!(!capture.cleanup_complete(true));
        assert!(capture.output_drained.load(super::Ordering::SeqCst));
        assert_eq!(
            capture.outcome.lock().unwrap().2.as_deref(),
            Some("resource cleanup failed")
        );
    }

    #[test]
    fn concurrent_termination_after_natural_session_end_does_not_dispatch() {
        let host = crate::runtime::PaneRuntimeHost::detached();
        let host = &host;
        let capture = switchy_thread::sync::Arc::new(super::ExecutionCapture::default());
        // A missing PTY would be a recovery error if signaling fell through.
        capture.managed_program.store(true, super::Ordering::SeqCst);
        let fence = capture.session.lock().unwrap();
        let first = switchy_thread::sync::Arc::clone(&capture);
        let second = switchy_thread::sync::Arc::clone(&capture);
        let (first_host, second_host) = (host.clone(), host.clone());
        let a = switchy_thread::thread::spawn(move || {
            first.signal_owned_group(&first_host, StopAction::Force)
        });
        let b = switchy_thread::thread::spawn(move || {
            second.signal_owned_group(&second_host, StopAction::Cooperative)
        });
        capture
            .terminal_session_ended
            .store(true, super::Ordering::SeqCst);
        drop(fence);

        assert!(!a.join().unwrap().unwrap());
        assert!(!b.join().unwrap().unwrap());
        assert!(!capture.terminal_owner_retired.load(super::Ordering::SeqCst));
        assert!(!capture.group_kill_issued.load(super::Ordering::SeqCst));
        assert!(!capture.target_stop_issued.load(super::Ordering::SeqCst));
        assert!(!capture.output_drained.load(super::Ordering::SeqCst));
        assert!(!capture.cleanup_complete(true));
    }

    #[test]
    fn concurrent_termination_after_natural_retirement_does_not_dispatch() {
        let host = crate::runtime::PaneRuntimeHost::detached();
        let host = &host;
        let capture = switchy_thread::sync::Arc::new(super::ExecutionCapture::default());
        let fence = capture.session.lock().unwrap();
        let first = switchy_thread::sync::Arc::clone(&capture);
        let second = switchy_thread::sync::Arc::clone(&capture);
        let (first_host, second_host) = (host.clone(), host.clone());
        let a = switchy_thread::thread::spawn(move || {
            first.signal_owned_group(&first_host, StopAction::Force)
        });
        let b = switchy_thread::thread::spawn(move || {
            second.signal_owned_group(&second_host, StopAction::Cooperative)
        });
        // Same fence used by natural retirement and side-effect authorization.
        capture
            .terminal_owner_retired
            .store(true, super::Ordering::SeqCst);
        drop(fence);
        assert!(!a.join().unwrap().unwrap());
        assert!(!b.join().unwrap().unwrap());
    }

    #[switchy_async::test]
    async fn retained_event_before_subscription_is_visible_without_pending_wake() {
        let capture = super::ExecutionCapture::default();
        capture.record_error("retained failure".into());
        let changes = capture.subscribe();
        assert!(!changes.has_changed().unwrap());
        assert_eq!(
            capture.outcome.lock().unwrap().2.as_deref(),
            Some("retained failure")
        );
        // Initial inspection, not a synthetic event, establishes readiness.
    }

    #[switchy_async::test]
    async fn simultaneous_waiters_observe_event_before_first_wait() {
        let capture = super::ExecutionCapture::default();
        let mut first = capture.subscribe();
        let mut second = capture.subscribe();
        capture.notify();
        let (a, b) = switchy_async::join!(first.changed(), second.changed());
        a.unwrap();
        b.unwrap();
        assert!(!first.has_changed().unwrap());
        assert!(!second.has_changed().unwrap());
    }

    #[switchy_async::test]
    async fn output_wakes_its_observers_but_not_the_panes_task() {
        let capture = super::ExecutionCapture::default();
        let mut observer = capture.subscribe();
        let mut task = capture.subscribe_lifecycle();
        for _ in 0..3 {
            capture.notify_output();
            observer.changed().await.unwrap();
            assert!(!task.has_changed().unwrap());
        }

        // Everything the pane's task checks wakes it, also when it happens between its check and
        // its wait, and among output.
        let output_ended = |capture: &super::ExecutionCapture| {
            capture.output_drained.store(true, super::Ordering::SeqCst);
            capture.notify();
        };
        let exits = |capture: &super::ExecutionCapture| {
            capture.record_exit(&Err(std::io::Error::other("wait failed")));
        };
        let changes: [&dyn Fn(&super::ExecutionCapture); 5] = [
            &output_ended,
            &exits,
            &|capture| capture.record_error("reader failed".into()),
            &|capture| capture.record_cleanup_error("cleanup failed".into()),
            &|capture| capture.fail_capture("capture failed"),
        ];
        for change in changes {
            capture.notify_output();
            change(&capture);
            capture.notify_output();
            task.changed().await.unwrap();
            assert!(!task.has_changed().unwrap());
            observer.changed().await.unwrap();
        }
    }

    #[switchy_async::test]
    async fn idle_capture_has_only_one_deadline_and_no_lifecycle_wake() {
        let capture = super::ExecutionCapture::default();
        let mut changes = capture.subscribe();
        let deadline = bmux_plugin_sdk::rt::time::Instant::now() + super::Duration::from_millis(20);
        assert!(
            bmux_plugin_sdk::rt::time::timeout_at(deadline, changes.changed())
                .await
                .is_err()
        );
        assert!(!changes.has_changed().unwrap());
        assert!(!capture.output_drained.load(super::Ordering::SeqCst));
        assert!(capture.outcome.lock().unwrap().0.is_none());
    }

    #[switchy_async::test]
    async fn errors_eof_and_cleanup_are_independent_acknowledgements() {
        let capture = super::ExecutionCapture::default();
        let mut changes = capture.subscribe();
        capture.record_error("reader failed".into());
        changes.changed().await.unwrap();
        assert!(!capture.output_drained.load(super::Ordering::SeqCst));
        assert!(!capture.cleanup_failed.load(super::Ordering::SeqCst));
        capture.output_drained.store(true, super::Ordering::SeqCst);
        capture.notify();
        changes.changed().await.unwrap();
        assert!(capture.outcome.lock().unwrap().0.is_none());
        assert!(capture.cleanup_error().is_none());
        capture.record_cleanup_error("cleanup failed".into());
        capture.record_cleanup_error("later cleanup failure".into());
        changes.changed().await.unwrap();
        assert!(capture.cleanup_failed.load(super::Ordering::SeqCst));
        assert_eq!(capture.cleanup_error().as_deref(), Some("cleanup failed"));
        assert_eq!(
            capture.outcome.lock().unwrap().2.as_deref(),
            Some("reader failed")
        );
    }

    use super::*;
    #[test]
    fn literal_arguments_and_environment_are_validated_not_interpreted() {
        let mut options = ProgramOptions {
            program: "printf".into(),
            args: vec!["a;$(touch nope)".into(), String::new()],
            cwd: None,
            env: std::collections::BTreeMap::new(),
            cols: 80,
            rows: 24,
        };
        assert!(validate_options(&options).is_ok());
        options.env.insert("BAD=KEY".into(), "value".into());
        assert!(validate_options(&options).is_err());
        options.env.clear();
        options.cols = 0;
        assert!(validate_options(&options).is_err());
    }
    #[test]
    fn replaced_execution_never_accepts_old_reference() {
        let reference = ExecutionRef {
            session_id: crate::ids::new_uuid(),
            pane_id: crate::ids::new_uuid(),
            execution_token: crate::ids::new_uuid(),
        };
        assert!(validate_token(reference.execution_token, &reference).is_ok());
        assert_eq!(
            validate_token(crate::ids::new_uuid(), &reference),
            Err(ExecutionError::StaleExecution)
        );
    }

    #[switchy_async::test]
    async fn program_denial_precedes_filesystem_and_runtime_observation() {
        let host = crate::runtime::PaneRuntimeHost::detached();
        let host = &host;
        let options = ProgramOptions {
            program: String::new(),
            args: Vec::new(),
            cwd: Some("/not-present".into()),
            env: std::collections::BTreeMap::new(),
            cols: 0,
            rows: 0,
        };
        assert!(matches!(
            create(host, None, options, |_| {
                Box::pin(std::future::ready(Err(bmux_error::err!("denied"))))
            })
            .await,
            Err(ExecutionError::Denied { .. })
        ));
    }

    #[switchy_async::test]
    async fn spawn_boundary_rechecks_current_authorization() {
        let capture = ExecutionCapture::default();
        let allowed = Arc::new(AtomicBool::new(true));
        let current = Arc::clone(&allowed);
        *capture.spawn_authorization.lock().unwrap() = Some(Arc::new(move || {
            let allowed = current.load(Ordering::SeqCst);
            Box::pin(async move {
                bmux_error::ensure!(allowed, "creation revoked");
                Ok(())
            })
        }));
        capture.authorize_spawn().await.unwrap();
        allowed.store(false, Ordering::SeqCst);
        assert!(
            capture
                .authorize_spawn()
                .await
                .unwrap_err()
                .to_string()
                .contains("revoked")
        );
    }

    #[test]
    fn eof_and_exit_are_independent() {
        let capture = ExecutionCapture::default();
        capture.record_exit(&Ok(bmux_pty::ChildExit::with_exit_code(0)));
        assert!(!capture.output_drained.load(Ordering::SeqCst));
        assert_eq!(capture.outcome.lock().unwrap().0, Some(0));
        capture.output_drained.store(true, Ordering::SeqCst);
        assert!(capture.output_drained.load(Ordering::SeqCst));
    }
}
