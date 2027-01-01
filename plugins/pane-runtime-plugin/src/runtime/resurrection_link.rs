//! A pane's link to its application-resurrection launch.
//!
//! The pane's reader and waiter threads, and whoever stops the pane, reach the
//! launch only through this link: one task per pane awaits each call to the
//! application-resurrection plugin, in the order the requests were made. A
//! batch of shell metadata (its boundary commits, nested replay and state
//! changes) and a freeze are therefore applied one after the other, as when
//! both held the pane's resurrection lock for their whole duration, while no
//! thread blocks on a host call and no lock is held across one.
use std::future::Future;
use std::io::Write as _;

use switchy_async::sync::{mpsc, oneshot};
use switchy_log::warn;
use switchy_thread::sync::{Arc, Mutex, Weak};
use switchy_uuid::Uuid;

use super::{PaneResurrectionRuntime, PaneRuntimeHost, PaneShellMetadataEvent};

/// The application-resurrection calls a launch answers.
pub(super) trait Endpoint: Send + Sync + 'static {
    /// Commit a shell boundary (a prompt, else a command start); returns the
    /// invocation now in effect.
    fn boundary(&self, prompt: bool) -> impl Future<Output = Result<String, String>> + Send;
    /// The command a nested replay runs, once.
    fn take_replay(&self) -> impl Future<Output = Result<Option<String>, String>> + Send;
    /// Close the launch durably, reporting failure.
    fn close_checked(&self) -> impl Future<Output = Result<(), String>> + Send;
    /// Close the launch, logging failure.
    fn close(&self) -> impl Future<Output = ()> + Send;
}

impl Endpoint for crate::application_resurrection::Launch {
    fn boundary(&self, prompt: bool) -> impl Future<Output = Result<String, String>> + Send {
        Self::boundary(self, prompt)
    }
    fn take_replay(&self) -> impl Future<Output = Result<Option<String>, String>> + Send {
        Self::take_replay(self)
    }
    fn close_checked(&self) -> impl Future<Output = Result<(), String>> + Send {
        Self::close_checked(self)
    }
    fn close(&self) -> impl Future<Output = ()> + Send {
        Self::close(self)
    }
}

/// What a freeze's durable close concluded.
pub(super) type FreezeResult = Result<(), String>;

enum Request {
    /// Shell metadata the reader parsed, with the writer a replay goes to.
    Metadata {
        events: Vec<PaneShellMetadataEvent>,
        writer: Arc<super::pty_writer::PtyWriter>,
    },
    /// The pane's leader exited: close the launch, then forget its command.
    LeaderExited,
    /// Fence the pane's metadata and close the launch durably, once.
    Freeze(oneshot::Sender<FreezeResult>),
}

/// The handle the pane's state keeps; every clone reaches the same task.
#[derive(Clone)]
pub(super) struct Link {
    requests: mpsc::UnboundedSender<Request>,
}

impl std::fmt::Debug for Link {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Link").finish_non_exhaustive()
    }
}

impl Link {
    /// Queue a batch of shell metadata; `false` when the link's task ended.
    pub(super) fn metadata(
        &self,
        events: Vec<PaneShellMetadataEvent>,
        writer: Arc<super::pty_writer::PtyWriter>,
    ) -> bool {
        self.requests
            .send(Request::Metadata { events, writer })
            .is_ok()
    }

    /// Queue the leader's exit; `false` when the link's task ended.
    pub(super) fn leader_exited(&self) -> bool {
        self.requests.send(Request::LeaderExited).is_ok()
    }

    /// Queue a freeze; `None` when the link's task ended.
    pub(super) fn freeze(&self) -> Option<oneshot::Receiver<FreezeResult>> {
        let (reply, result) = oneshot::channel();
        self.requests.send(Request::Freeze(reply)).ok()?;
        Some(result)
    }
}

/// The pane state the link's task applies requests to. The state holds the
/// link, so the task holds the state weakly: the task ends once the pane's
/// state (and every other holder of its link) is gone.
pub(super) struct LinkedPane {
    pub(super) host: PaneRuntimeHost,
    pub(super) home: super::PaneHome,
    pub(super) pane_id: Uuid,
    pub(super) state: Weak<Mutex<PaneResurrectionRuntime>>,
    pub(super) pending_replay: Arc<Mutex<Option<String>>>,
}

/// Start `endpoint`'s link task for `pane`.
pub(super) fn spawn(endpoint: impl Endpoint, pane: LinkedPane) -> Link {
    let (requests, received) = mpsc::unbounded_channel();
    drop(bmux_plugin_sdk::rt::spawn_named(
        "bmux-pane-resurrection-link",
        serve(endpoint, pane, received),
    ));
    Link { requests }
}

async fn serve<E: Endpoint>(
    endpoint: E,
    pane: LinkedPane,
    mut requests: mpsc::UnboundedReceiver<Request>,
) {
    let mut launch = Some(endpoint);
    let mut frozen: Option<FreezeResult> = None;
    while let Some(request) = requests.recv().await {
        match request {
            Request::Metadata { events, writer } => {
                pane.metadata(&mut launch, events, writer).await;
            }
            Request::LeaderExited => {
                if let Some(launch) = launch.take() {
                    launch.close().await;
                }
                pane.with_state(PaneResurrectionRuntime::forget_exited_command);
                pane.mark_command_changed();
            }
            Request::Freeze(reply) => {
                let result = if let Some(result) = &frozen {
                    result.clone()
                } else {
                    let result = pane.freeze(&mut launch).await;
                    frozen = Some(result.clone());
                    result
                };
                let _ = reply.send(result);
            }
        }
    }
}

impl LinkedPane {
    /// Run `apply` on the pane's state, unless the pane is gone.
    fn with_state<T>(&self, apply: impl FnOnce(&mut PaneResurrectionRuntime) -> T) -> Option<T> {
        let state = self.state.upgrade()?;
        let mut state = state.lock().ok()?;
        Some(apply(&mut state))
    }

    fn mark_command_changed(&self) {
        if let Some(state) = self.state.upgrade() {
            self.host.mark_command_changed(&state);
        }
    }

    /// In-memory fencing is unconditional: a failed durable close must not
    /// allow final prompt events to erase the invocation being preserved.
    /// One close is attempted; its result answers every later freeze.
    async fn freeze<E: Endpoint>(&self, launch: &mut Option<E>) -> FreezeResult {
        self.with_state(|state| state.frozen = true);
        let Some(current) = launch.as_ref() else {
            return Ok(());
        };
        let result = current.close_checked().await;
        match &result {
            Ok(()) => *launch = None,
            Err(error) => {
                warn!(%error, pane_id = %self.pane_id, "resurrection durable close failed");
            }
        }
        result
    }

    /// Commit the batch's boundaries, then apply it in order (a nested
    /// replay asks the launch), write a replay it produced, and report the
    /// change.
    async fn metadata<E: Endpoint>(
        &self,
        launch: &mut Option<E>,
        events: Vec<PaneShellMetadataEvent>,
        writer: Arc<super::pty_writer::PtyWriter>,
    ) {
        // Metadata callbacks can acquire the runtime manager; this task holds
        // none of the reader's capture locks.
        let padding_before = super::pane_padding_state(&self.host, self.home.session(), self.pane_id);
        // Only this task freezes a linked pane, so the batch sees one value.
        let Some(frozen) = self.with_state(|state| state.frozen) else {
            return;
        };
        if !frozen && let Some(current) = launch.as_ref() {
            for event in &events {
                if matches!(event, PaneShellMetadataEvent::NestedReplay) {
                    continue;
                }
                let prompt = matches!(event, PaneShellMetadataEvent::Prompt { .. });
                match current.boundary(prompt).await {
                    Ok(identity) => {
                        self.with_state(|state| state.execution_token = Some(identity));
                    }
                    Err(error) => {
                        warn!(%error, "resurrection lifecycle update failed");
                        current.close().await;
                        *launch = None;
                        break;
                    }
                }
            }
        }
        let mut replay = None;
        for event in events {
            if matches!(event, PaneShellMetadataEvent::NestedReplay) {
                if !frozen
                    && replay.is_none()
                    && let Some(current) = launch.as_ref()
                {
                    match current.take_replay().await {
                        Ok(command) => replay = command,
                        Err(error) => warn!(%error, "nested replay unavailable"),
                    }
                }
                continue;
            }
            let applied = self.with_state(|state| {
                if let Ok(mut pending) = self.pending_replay.lock() {
                    super::apply_shell_metadata_event(state, &mut pending, &mut replay, event);
                } else {
                    state.apply_event(event);
                }
            });
            if applied.is_none() {
                return;
            }
        }
        if let Some(command) = replay {
            let written = bmux_plugin_sdk::rt::spawn_blocking(move || {
                let mut bytes = command.into_bytes();
                bytes.push(b'\n');
                if let Ok(mut writer) = writer.lock()
                    && writer.write_all(&bytes).is_ok()
                {
                    let _ = writer.flush();
                }
            })
            .await;
            if let Err(error) = written {
                warn!(%error, "resurrection replay write failed");
            }
        }
        self.mark_command_changed();
        if let Some(before) = padding_before {
            super::notify_pane_metadata_changed(&self.host, self.home.session(), self.pane_id, before);
        }
    }
}

/// Await `state`'s freeze: in memory at once when no launch is linked, else
/// by the link's task in order with the metadata queued before it, then the
/// launch's durable close.
pub(super) async fn freeze(state: &Mutex<PaneResurrectionRuntime>) -> bmux_error::Result<()> {
    let freezing = state
        .lock()
        .map_err(|_| bmux_error::err!("resurrection lock poisoned"))?
        .begin_freeze();
    let result = match freezing {
        Freezing::Done(result) => result,
        Freezing::Pending(result) => result.await.unwrap_or_else(|_| Err(LINK_ENDED.to_owned())),
    };
    result.map_err(bmux_error::Error::msg)
}

pub(super) const LINK_ENDED: &str = "application resurrection link ended before its freeze";

/// A freeze started under the pane's resurrection lock.
pub(super) enum Freezing {
    Done(FreezeResult),
    Pending(oneshot::Receiver<FreezeResult>),
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_session_models::SessionId;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Clone, Default)]
    struct Fake {
        closes: Arc<AtomicUsize>,
        fail_close: bool,
    }

    // The fake answers at once; the trait's methods are async by signature.
    #[allow(clippy::unused_async_trait_impl)]
    impl Endpoint for Fake {
        async fn boundary(&self, prompt: bool) -> Result<String, String> {
            Ok(if prompt { "prompt" } else { "command" }.to_owned())
        }
        async fn take_replay(&self) -> Result<Option<String>, String> {
            Ok(None)
        }
        async fn close_checked(&self) -> Result<(), String> {
            self.closes.fetch_add(1, Ordering::SeqCst);
            if self.fail_close {
                Err("injected durable close failure".into())
            } else {
                Ok(())
            }
        }
        async fn close(&self) {
            self.closes.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn linked(
        endpoint: Fake,
        state: PaneResurrectionRuntime,
    ) -> Arc<Mutex<PaneResurrectionRuntime>> {
        let state = Arc::new(Mutex::new(state));
        let link = spawn(
            endpoint,
            LinkedPane {
                host: PaneRuntimeHost::detached(),
                home: super::super::PaneHome::new(SessionId(Uuid::nil())),
                pane_id: Uuid::nil(),
                state: Arc::downgrade(&state),
                pending_replay: Arc::default(),
            },
        );
        state.lock().unwrap().link = Some(link);
        state
    }

    #[switchy_async::test]
    async fn failed_checkpoint_close_still_fences_prompt_and_invocation() {
        let endpoint = Fake {
            fail_close: true,
            ..Fake::default()
        };
        let closes = Arc::clone(&endpoint.closes);
        let state = linked(
            endpoint,
            PaneResurrectionRuntime {
                execution_token: Some("saved-invocation".into()),
                active_command: Some("bcode tui".into()),
                active_command_source: Some(super::super::PaneCommandSource::Verbatim),
                ..PaneResurrectionRuntime::default()
            },
        );
        assert_eq!(
            freeze(&state).await.unwrap_err().to_string(),
            "injected durable close failure"
        );
        state
            .lock()
            .unwrap()
            .apply_event(PaneShellMetadataEvent::Prompt {
                cwd: "/late".into(),
            });
        {
            let state = state.lock().unwrap();
            assert!(state.frozen);
            assert_eq!(state.execution_token.as_deref(), Some("saved-invocation"));
            assert_eq!(state.active_command.as_deref(), Some("bcode tui"));
        }
        // The close is not retried; its failure answers again.
        assert_eq!(
            freeze(&state).await.unwrap_err().to_string(),
            "injected durable close failure"
        );
        assert_eq!(closes.load(Ordering::SeqCst), 1);
    }

    #[switchy_async::test]
    async fn successful_checkpoint_freeze_is_idempotent() {
        let endpoint = Fake::default();
        let closes = Arc::clone(&endpoint.closes);
        let state = linked(endpoint, PaneResurrectionRuntime::default());
        freeze(&state).await.unwrap();
        freeze(&state).await.unwrap();
        assert_eq!(closes.load(Ordering::SeqCst), 1);
    }

    #[switchy_async::test]
    async fn unlinked_freeze_fences_at_once() {
        let state = Mutex::new(PaneResurrectionRuntime::default());
        freeze(&state).await.unwrap();
        assert!(state.lock().unwrap().frozen);
    }

    #[switchy_async::test]
    async fn metadata_queued_before_a_freeze_commits_before_it() {
        let state = linked(Fake::default(), PaneResurrectionRuntime::default());
        let link = state.lock().unwrap().link.clone().unwrap();
        let writer = super::super::pty_writer::PtyWriter::new(Box::new(std::io::sink()));
        assert!(link.metadata(
            vec![PaneShellMetadataEvent::CommandStart {
                command: "vim".into(),
                cwd: "/work".into(),
            }],
            Arc::clone(&writer),
        ));
        freeze(&state).await.unwrap();
        assert!(link.metadata(
            vec![PaneShellMetadataEvent::Prompt {
                cwd: "/late".into()
            }],
            writer,
        ));
        freeze(&state).await.unwrap();
        let state = state.lock().unwrap();
        assert_eq!(state.execution_token.as_deref(), Some("command"));
        assert_eq!(state.active_command.as_deref(), Some("vim"));
        assert_eq!(state.last_known_cwd.as_deref(), Some("/work"));
    }
}
