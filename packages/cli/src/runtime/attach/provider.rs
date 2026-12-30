use bmux_client::{
    AttachProvider, AttachProviderBackend, AttachProviderError, AttachProviderFuture,
    AttachProviderRegistration, AttachProviderRegistrationError, AttachProviderRegistry,
    AttachProviderSession, AttachTarget, ResolvedAttachTarget,
};
use bmux_error::Result;
use bmux_plugin_runtime::run_shared::RunShared;
use std::any::Any;
use switchy_thread::sync::{Arc, Mutex, OnceLock};

/// This CLI process's attach-provider registry. Host-private: plugins hand
/// the host a provider constructor and never reach the registry.
pub(in crate::runtime) fn host_registry() -> Arc<AttachProviderRegistry> {
    static REGISTRY: RunShared<Arc<AttachProviderRegistry>> =
        RunShared::new(|| Arc::new(AttachProviderRegistry::new()));
    REGISTRY.with(Arc::clone)
}

/// Keep a plugin-supplied provider registered for this process's lifetime.
/// A provider whose identity is already registered keeps the first one.
#[cfg_attr(
    not(feature = "bundled-plugins"),
    allow(dead_code, reason = "only bundled plugins supply attach providers")
)]
pub(in crate::runtime) fn register_plugin_provider(provider: Arc<dyn AttachProvider>) {
    // simulation-safe: one per run
    static KEPT: RunShared<Mutex<Vec<AttachProviderRegistration>>> = RunShared::new(Mutex::default);
    match host_registry().register(provider) {
        Ok(registration) => {
            KEPT.with(|kept| {
                if let Ok(mut kept) = kept.lock() {
                    kept.push(registration);
                }
            });
        }
        Err(AttachProviderRegistrationError::DuplicateId { .. }) => {}
        Err(error) => switchy_log::warn!(%error, "plugin attach provider rejected"),
    }
}

const PROVIDER_ID: &str = "bmux.pane-runtime";

#[derive(Debug)]
struct PaneRuntimeAttachProvider;

#[derive(Debug)]
struct PaneRuntimeAttachTarget {
    target: Option<String>,
}

impl ResolvedAttachTarget for PaneRuntimeAttachTarget {
    fn provider_id(&self) -> &str {
        PROVIDER_ID
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl AttachProvider for PaneRuntimeAttachProvider {
    fn id(&self) -> &str {
        PROVIDER_ID
    }

    fn supports(&self, target: &AttachTarget) -> bool {
        target.scheme().is_none() || target.scheme() == Some("local")
    }

    fn requires_fallback_client(&self) -> bool {
        true
    }

    fn resolve(
        &self,
        target: &AttachTarget,
    ) -> Result<Arc<dyn ResolvedAttachTarget>, AttachProviderError> {
        let resolved = match target.scheme() {
            Some("local") => target.reference(),
            None => target.raw(),
            Some(_) => {
                return Err(AttachProviderError::InvalidTarget {
                    provider_id: PROVIDER_ID.to_string(),
                    target: target.raw().to_string(),
                    reason: "unsupported target scheme".to_string(),
                });
            }
        };
        Ok(Arc::new(PaneRuntimeAttachTarget {
            target: (!resolved.is_empty()).then(|| resolved.to_string()),
        }))
    }

    fn open(
        &self,
        resolved: Arc<dyn ResolvedAttachTarget>,
        _resume: Option<bmux_client::AttachResumeState>,
        context: bmux_client::AttachProviderOpenContext,
    ) -> AttachProviderFuture<'_, AttachProviderSession> {
        let fallback_client = context.fallback_client;
        Box::pin(async move {
            let target = resolved
                .as_any()
                .downcast_ref::<PaneRuntimeAttachTarget>()
                .ok_or_else(|| AttachProviderError::InvalidTarget {
                    provider_id: PROVIDER_ID.to_string(),
                    target: String::new(),
                    reason: format!(
                        "resolved plan belongs to provider '{}'",
                        resolved.provider_id()
                    ),
                })?;
            let client = fallback_client.ok_or_else(|| AttachProviderError::OpenFailed {
                provider_id: PROVIDER_ID.to_string(),
                reason: "pane-runtime provider requires the fallback client".to_string(),
            })?;
            Ok(AttachProviderSession {
                backend: AttachProviderBackend::Legacy(client),
                target: target.target.clone(),
            })
        })
    }
}

pub struct ResolvedProviderAttach {
    provider: Arc<dyn AttachProvider>,
    resolved: Arc<dyn ResolvedAttachTarget>,
}

impl ResolvedProviderAttach {
    #[must_use]
    pub fn requires_fallback_client(&self) -> bool {
        self.provider.requires_fallback_client()
    }

    pub fn render_provider(&self) -> Arc<dyn AttachProvider> {
        Arc::clone(&self.provider)
    }

    /// Reopens this target's provider after its connection is lost (native
    /// provider sessions only; a server attachment reconnects instead).
    ///
    /// A provider that goes through the selected server is reopened on a new
    /// connection made by `reconnect`, the way the attachment reached that
    /// server first. Without one that server cannot be reached again: `None`.
    #[must_use]
    pub fn reopener(
        &self,
        reconnect: Option<&super::reconnect::AttachReconnect>,
    ) -> Option<super::reconnect::ProviderReopen> {
        let provider = Arc::clone(&self.provider);
        let resolved = Arc::clone(&self.resolved);
        let server = if self.requires_fallback_client() {
            Some(reconnect?.clone())
        } else {
            None
        };
        Some(super::reconnect::ProviderReopen::new(
            move |attempt, resume| {
                let provider = Arc::clone(&provider);
                let resolved = Arc::clone(&resolved);
                let server = server.clone();
                async move {
                    let fallback_client = match server {
                        Some(server) => Some(server.connect(attempt).await?.client),
                        None => None,
                    };
                    let session = provider
                        .open(
                            resolved,
                            resume,
                            bmux_client::AttachProviderOpenContext {
                                fallback_client,
                                endpoint_connector: Some(Arc::new(
                                    crate::connection::CliAttachEndpointConnector,
                                )),
                                viewport: bmux_terminal::terminal::size().ok(),
                            },
                        )
                        .await?;
                    match session.backend {
                        bmux_client::AttachProviderBackend::Session(session) => Ok(session),
                        bmux_client::AttachProviderBackend::Legacy(_) => {
                            bmux_error::bail!("attach provider reopened as a server attachment")
                        }
                    }
                }
            },
        ))
    }

    pub async fn open(
        self,
        resume: Option<bmux_client::AttachResumeState>,
        context: bmux_client::AttachProviderOpenContext,
    ) -> Result<AttachProviderSession> {
        self.provider
            .open(self.resolved, resume, context)
            .await
            .map_err(bmux_error::Error::from)
    }
}

pub fn resolve(target: Option<&str>) -> Result<ResolvedProviderAttach> {
    install();
    let target = AttachTarget::parse(target.unwrap_or_default());
    let provider = host_registry()
        .resolve(&target)
        .map_err(bmux_error::Error::from)?;
    let resolved = provider.resolve(&target).map_err(bmux_error::Error::from)?;
    Ok(ResolvedProviderAttach { provider, resolved })
}

/// Install the existing pane-runtime attach path as the local/bare fallback.
pub fn install() {
    // simulation-safe: one per run
    static REGISTRATION: RunShared<OnceLock<AttachProviderRegistration>> =
        RunShared::new(OnceLock::new);
    REGISTRATION.with(|registration| {
        registration.get_or_init(|| {
            host_registry()
                .register(Arc::new(PaneRuntimeAttachProvider))
                .expect("pane-runtime attach provider ID must be unique")
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_attach_layout_protocol::{
        AttachFocusTarget, AttachLayer, AttachRect, AttachScene, AttachSurface, AttachSurfaceKind,
    };
    use bmux_client::{
        AttachDeltaSequence, AttachDetachOutcome, AttachInputPayload, AttachProviderAck,
        AttachProviderBackend, AttachProviderChange, AttachProviderDelta, AttachProviderEvent,
        AttachProviderInput, AttachProviderSnapshot, AttachProviderViewport, AttachResumeState,
        AttachSession, AttachSessionFuture, AttachStreamCursor, AttachStreamFrame, AttachStreamId,
        AttachStreamSnapshot, AttachViewRevision, BmuxClient,
    };
    use switchy_thread::sync::Mutex;
    use switchy_uuid::Uuid;

    #[derive(Debug)]
    struct SyntheticResolvedTarget;

    impl ResolvedAttachTarget for SyntheticResolvedTarget {
        fn provider_id(&self) -> &'static str {
            "test.synthetic"
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    #[derive(Debug, Default)]
    struct SyntheticState {
        viewports: Vec<AttachProviderViewport>,
        inputs: Vec<AttachProviderInput>,
        actions: Vec<bmux_client::AttachProviderAction>,
        detached: usize,
    }

    #[derive(Debug)]
    struct SyntheticSession {
        state: Arc<Mutex<SyntheticState>>,
        event_index: usize,
    }

    fn synthetic_scene() -> AttachScene {
        AttachScene {
            session_id: Uuid::nil(),
            focus: AttachFocusTarget::Surface {
                surface_id: Uuid::nil(),
            },
            surfaces: vec![AttachSurface {
                id: Uuid::nil(),
                kind: AttachSurfaceKind::Pane,
                layer: AttachLayer::Pane,
                z: 0,
                rect: AttachRect {
                    x: 0,
                    y: 0,
                    w: 80,
                    h: 24,
                },
                content_rect: AttachRect {
                    x: 0,
                    y: 0,
                    w: 80,
                    h: 24,
                },
                interactive_regions: Vec::new(),
                opaque: true,
                visible: true,
                accepts_input: true,
                cursor_owner: true,
                pane_id: Some(Uuid::nil()),
            }],
        }
    }

    fn synthetic_cursor(offset: u64) -> AttachStreamCursor {
        AttachStreamCursor {
            stream_id: AttachStreamId::new("synthetic-stream").unwrap(),
            surface_id: Uuid::nil(),
            generation: 1,
            offset,
        }
    }

    /// The synthetic stream's frames and the epochs they bring a replica to: "hello" whole, then
    /// "!" after it.
    fn synthetic_frames() -> ((Vec<u8>, u64), (Vec<u8>, u64)) {
        use bmux_terminal_grid::{GridLimits, ReplicaCursor, TerminalGridStream};
        let mut source = TerminalGridStream::new(80, 24, GridLimits::default()).unwrap();
        source.process(b"hello");
        let mut first = Vec::new();
        let one = source
            .grid_mut()
            .write_frame_since(ReplicaCursor::default(), 0, &mut first)
            .next;
        source.process(b"!");
        let mut second = Vec::new();
        let two = source
            .grid_mut()
            .write_frame_since(one, 0, &mut second)
            .next;
        ((first, one.epoch), (second, two.epoch))
    }

    fn synthetic_snapshot() -> AttachProviderSnapshot {
        AttachProviderSnapshot {
            view_revision: AttachViewRevision(1),
            event_sequence: AttachDeltaSequence(1),
            scene: synthetic_scene(),
            streams: vec![AttachStreamSnapshot {
                cursor: synthetic_cursor(synthetic_frames().0.1),
                sync_update_active: false,
                frame: synthetic_frames().0.0,
            }],
            resume: AttachResumeState {
                view_revision: AttachViewRevision(1),
                event_sequence: AttachDeltaSequence(1),
                streams: vec![synthetic_cursor(synthetic_frames().0.1)],
                provider_token: b"resume".to_vec(),
            },
        }
    }

    impl AttachSession for SyntheticSession {
        fn initial_snapshot(&mut self) -> AttachSessionFuture<'_, AttachProviderSnapshot> {
            Box::pin(async { Ok(synthetic_snapshot()) })
        }

        fn next_event(&mut self) -> AttachSessionFuture<'_, AttachProviderEvent> {
            // Detach only once the test's paste (its last input) arrived: the
            // runner asks for the next event again after each send.
            let pasted = self
                .state
                .lock()
                .unwrap()
                .inputs
                .last()
                .is_some_and(|input| input.payload == AttachInputPayload::Paste(b"input".to_vec()));
            Box::pin(async move {
                let event_index = self.event_index;
                self.event_index += 1;
                if event_index == 0 {
                    Ok(AttachProviderEvent::Delta(AttachProviderDelta {
                        sequence: AttachDeltaSequence(2),
                        base_view_revision: AttachViewRevision(1),
                        view_revision: AttachViewRevision(1),
                        changes: vec![AttachProviderChange::StreamFrame(AttachStreamFrame {
                            cursor: synthetic_cursor(synthetic_frames().0.1),
                            end_offset: synthetic_frames().1.1,
                            reset: false,
                            sync_update_active: false,
                            frame: synthetic_frames().1.0,
                        })],
                        resume: AttachResumeState {
                            view_revision: AttachViewRevision(1),
                            event_sequence: AttachDeltaSequence(2),
                            streams: vec![synthetic_cursor(synthetic_frames().1.1)],
                            provider_token: b"resume-2".to_vec(),
                        },
                    }))
                } else {
                    if !pasted {
                        std::future::pending::<()>().await;
                    }
                    Ok(AttachProviderEvent::Detached)
                }
            })
        }

        fn send_input(
            &mut self,
            input: AttachProviderInput,
        ) -> AttachSessionFuture<'_, AttachProviderAck> {
            self.state.lock().unwrap().inputs.push(input);
            Box::pin(async {
                Ok(AttachProviderAck {
                    command_id: None,
                    accepted: true,
                    message: None,
                })
            })
        }

        fn update_viewport(
            &mut self,
            viewport: AttachProviderViewport,
        ) -> AttachSessionFuture<'_, AttachProviderAck> {
            self.state.lock().unwrap().viewports.push(viewport);
            Box::pin(async {
                Ok(AttachProviderAck {
                    command_id: None,
                    accepted: true,
                    message: None,
                })
            })
        }

        fn execute_action(
            &mut self,
            action: bmux_client::AttachProviderAction,
        ) -> AttachSessionFuture<'_, AttachProviderAck> {
            self.state.lock().unwrap().actions.push(action.clone());
            Box::pin(async move {
                Ok(AttachProviderAck {
                    command_id: Some(action.command_id),
                    accepted: true,
                    message: None,
                })
            })
        }

        fn detach(&mut self) -> AttachSessionFuture<'_, AttachDetachOutcome> {
            self.state.lock().unwrap().detached += 1;
            Box::pin(async { Ok(AttachDetachOutcome::Detached) })
        }
    }

    #[derive(Debug)]
    struct DisconnectSession {
        mismatch: bool,
        detached: Arc<Mutex<usize>>,
    }

    impl AttachSession for DisconnectSession {
        fn initial_snapshot(&mut self) -> AttachSessionFuture<'_, AttachProviderSnapshot> {
            Box::pin(async { Ok(synthetic_snapshot()) })
        }

        fn next_event(&mut self) -> AttachSessionFuture<'_, AttachProviderEvent> {
            let mismatch = self.mismatch;
            Box::pin(async move {
                let mut resume = AttachResumeState {
                    view_revision: AttachViewRevision(1),
                    event_sequence: AttachDeltaSequence(1),
                    streams: vec![synthetic_cursor(synthetic_frames().0.1)],
                    provider_token: b"resume".to_vec(),
                };
                if mismatch {
                    resume.event_sequence = AttachDeltaSequence(99);
                }
                Ok(AttachProviderEvent::Disconnected(
                    bmux_client::AttachProviderDisconnect {
                        recoverable: true,
                        reason: "synthetic disconnect".to_string(),
                        resume: Some(resume),
                        retry_after_ms: Some(10),
                    },
                ))
            })
        }

        fn send_input(
            &mut self,
            _input: AttachProviderInput,
        ) -> AttachSessionFuture<'_, AttachProviderAck> {
            unreachable!("disconnect session receives no input")
        }

        fn update_viewport(
            &mut self,
            _viewport: AttachProviderViewport,
        ) -> AttachSessionFuture<'_, AttachProviderAck> {
            Box::pin(async {
                Ok(AttachProviderAck {
                    command_id: None,
                    accepted: true,
                    message: None,
                })
            })
        }

        fn execute_action(
            &mut self,
            _action: bmux_client::AttachProviderAction,
        ) -> AttachSessionFuture<'_, AttachProviderAck> {
            unreachable!("disconnect session receives no actions")
        }

        fn detach(&mut self) -> AttachSessionFuture<'_, AttachDetachOutcome> {
            *self.detached.lock().unwrap() += 1;
            Box::pin(async { Ok(AttachDetachOutcome::Detached) })
        }
    }

    #[switchy_async::test]
    async fn native_runner_preserves_validated_resume_on_recoverable_disconnect() {
        let detached = Arc::new(Mutex::new(0));
        let (mut terminal, _handle) = super::super::runtime::HeadlessAttachTerminal::new(80, 24);
        let outcome = super::super::runtime::run_native_attach_session_with_terminal(
            Box::new(DisconnectSession {
                mismatch: false,
                detached: Arc::clone(&detached),
            }),
            &mut terminal,
            None,
        )
        .await
        .expect("recoverable disconnect");
        assert_eq!(
            outcome.exit_reason,
            super::super::state::AttachExitReason::StreamClosed
        );
        assert_eq!(outcome.status_code, 0);
        let resume = outcome.resume.expect("resume state");
        assert_eq!(resume.provider_token, b"resume");
        assert_eq!(
            resume.streams,
            vec![synthetic_cursor(synthetic_frames().0.1)]
        );
        assert_eq!(*detached.lock().unwrap(), 1);
    }

    #[switchy_async::test]
    async fn native_runner_rejects_mismatched_disconnect_resume() {
        let (mut terminal, _handle) = super::super::runtime::HeadlessAttachTerminal::new(80, 24);
        let error = super::super::runtime::run_native_attach_session_with_terminal(
            Box::new(DisconnectSession {
                mismatch: true,
                detached: Arc::new(Mutex::new(0)),
            }),
            &mut terminal,
            None,
        )
        .await
        .expect_err("mismatched resume must fail");
        assert!(error.to_string().contains("resume state did not match"));
    }

    /// Records each provider send of input; detaches once the test's input has been read
    /// (the runner asks for the next event again after each send).
    #[derive(Debug)]
    struct BatchingSession {
        sends: Arc<Mutex<Vec<Vec<AttachProviderInput>>>>,
    }

    impl AttachSession for BatchingSession {
        fn initial_snapshot(&mut self) -> AttachSessionFuture<'_, AttachProviderSnapshot> {
            Box::pin(async { Ok(synthetic_snapshot()) })
        }

        fn next_event(&mut self) -> AttachSessionFuture<'_, AttachProviderEvent> {
            let read = self
                .sends
                .lock()
                .unwrap()
                .iter()
                .map(Vec::len)
                .sum::<usize>()
                >= 4;
            Box::pin(async move {
                if !read {
                    std::future::pending::<()>().await;
                }
                Ok(AttachProviderEvent::Detached)
            })
        }

        fn send_input(
            &mut self,
            input: AttachProviderInput,
        ) -> AttachSessionFuture<'_, AttachProviderAck> {
            self.send_inputs(vec![input])
        }

        fn send_inputs(
            &mut self,
            inputs: Vec<AttachProviderInput>,
        ) -> AttachSessionFuture<'_, AttachProviderAck> {
            self.sends.lock().unwrap().push(inputs);
            Box::pin(async {
                Ok(AttachProviderAck {
                    command_id: None,
                    accepted: true,
                    message: None,
                })
            })
        }

        fn update_viewport(
            &mut self,
            _viewport: AttachProviderViewport,
        ) -> AttachSessionFuture<'_, AttachProviderAck> {
            Box::pin(async {
                Ok(AttachProviderAck {
                    command_id: None,
                    accepted: true,
                    message: None,
                })
            })
        }

        fn execute_action(
            &mut self,
            _action: bmux_client::AttachProviderAction,
        ) -> AttachSessionFuture<'_, AttachProviderAck> {
            unreachable!("batching session receives no actions")
        }

        fn detach(&mut self) -> AttachSessionFuture<'_, AttachDetachOutcome> {
            Box::pin(async { Ok(AttachDetachOutcome::Detached) })
        }
    }

    /// Input that is ready together (a burst written at once, or keys typed while a send was
    /// in flight) reaches the provider as one ordered send, so a provider whose sends are slow
    /// keeps up with typing.
    #[switchy_async::test]
    async fn native_runner_sends_ready_input_to_the_provider_in_one_ordered_send() {
        use bmux_terminal::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        let sends = Arc::new(Mutex::new(Vec::new()));
        let (mut terminal, handle) = super::super::runtime::HeadlessAttachTerminal::new(80, 24);
        for key in ['a', 'b', 'c'] {
            handle
                .send_event(Event::Key(KeyEvent::new(
                    KeyCode::Char(key),
                    KeyModifiers::NONE,
                )))
                .unwrap();
        }
        handle.send_event(Event::Paste("xy".to_string())).unwrap();
        let outcome = super::super::runtime::run_native_attach_session_with_terminal(
            Box::new(BatchingSession {
                sends: Arc::clone(&sends),
            }),
            &mut terminal,
            None,
        )
        .await
        .expect("run batching session");
        assert_eq!(
            outcome.exit_reason,
            super::super::state::AttachExitReason::Detached
        );
        let sends = sends.lock().unwrap();
        assert_eq!(sends.len(), 1, "one send for the ready input: {sends:?}");
        let send = &sends[0];
        assert_eq!(send.len(), 4);
        assert!(
            send.windows(2)
                .all(|pair| pair[0].command_sequence < pair[1].command_sequence),
            "inputs keep their order: {send:?}"
        );
        let keys: Vec<char> = send[..3]
            .iter()
            .map(|input| match &input.payload {
                AttachInputPayload::Key { stroke, .. } => match stroke.key {
                    bmux_keyboard::KeyCode::Char(key) => key,
                    ref other => panic!("unexpected key {other:?}"),
                },
                other => panic!("unexpected payload {other:?}"),
            })
            .collect();
        assert_eq!(keys, ['a', 'b', 'c']);
        assert_eq!(send[3].payload, AttachInputPayload::Paste(b"xy".to_vec()));
        drop(sends);
        drop(handle);
    }

    #[derive(Debug)]
    struct UnreachableConnector;

    impl bmux_client::AttachEndpointConnector for UnreachableConnector {
        fn connect<'a>(
            &'a self,
            _target: &'a str,
            _client_name: &'static str,
        ) -> bmux_client::AttachEndpointConnectFuture<'a> {
            Box::pin(async { Err("synthetic connector is not dialed".to_string()) })
        }
    }

    #[derive(Debug)]
    struct SyntheticProvider {
        state: Arc<Mutex<SyntheticState>>,
    }

    impl AttachProvider for SyntheticProvider {
        fn id(&self) -> &'static str {
            "test.synthetic"
        }

        fn supports(&self, target: &AttachTarget) -> bool {
            target.scheme() == Some("synthetic")
        }

        fn resolve(
            &self,
            _target: &AttachTarget,
        ) -> Result<Arc<dyn ResolvedAttachTarget>, AttachProviderError> {
            Ok(Arc::new(SyntheticResolvedTarget))
        }

        fn open(
            &self,
            _resolved: Arc<dyn ResolvedAttachTarget>,
            _resume: Option<AttachResumeState>,
            context: bmux_client::AttachProviderOpenContext,
        ) -> AttachProviderFuture<'_, AttachProviderSession> {
            assert!(context.fallback_client.is_none());
            assert!(context.endpoint_connector.is_some());
            let state = Arc::clone(&self.state);
            Box::pin(async move {
                Ok(AttachProviderSession {
                    backend: AttachProviderBackend::Session(Box::new(SyntheticSession {
                        state,
                        event_index: 0,
                    })),
                    target: None,
                })
            })
        }
    }

    #[switchy_async::test]
    #[allow(clippy::too_many_lines)] // End-to-end provider fixture verifies action dedupe, modal input, rendering, paste, and detach lifecycle.
    async fn synthetic_provider_runs_through_domain_neutral_cli_path() {
        install();
        let state = Arc::new(Mutex::new(SyntheticState::default()));
        let registration = host_registry()
            .register(Arc::new(SyntheticProvider {
                state: Arc::clone(&state),
            }))
            .expect("register synthetic provider");
        let provider = resolve(Some("synthetic://workspace")).expect("resolve synthetic provider");
        assert!(!provider.requires_fallback_client());
        let opened = provider
            .open(
                None,
                bmux_client::AttachProviderOpenContext {
                    fallback_client: None,
                    endpoint_connector: Some(Arc::new(UnreachableConnector)),
                    viewport: None,
                },
            )
            .await
            .expect("open synthetic provider");
        let mut native_session = match opened.backend {
            AttachProviderBackend::Session(session) => session,
            AttachProviderBackend::Legacy(_) => panic!("expected native provider session"),
        };
        let mut action_controls = bmux_client::AttachControlValidator::default();
        let action = bmux_client::AttachProviderAction {
            command_id: "action-1".to_string(),
            action: "focus-next".to_string(),
            arguments: Vec::new(),
        };
        super::super::runtime::execute_native_provider_action(
            native_session.as_mut(),
            &mut action_controls,
            action.clone(),
        )
        .await
        .expect("execute generic action");
        let duplicate = super::super::runtime::execute_native_provider_action(
            native_session.as_mut(),
            &mut action_controls,
            action,
        )
        .await
        .expect_err("duplicate action must be rejected");
        assert!(duplicate.to_string().contains("duplicate attach action"));
        let (mut terminal, handle) = super::super::runtime::HeadlessAttachTerminal::new(80, 24);
        handle
            .send_event(bmux_terminal::event::Event::Key(
                bmux_terminal::event::KeyEvent::new(
                    bmux_terminal::event::KeyCode::Char('t'),
                    bmux_terminal::event::KeyModifiers::ALT,
                ),
            ))
            .unwrap();
        handle
            .send_event(bmux_terminal::event::Event::Paste("input".to_string()))
            .unwrap();
        let outcome = super::super::runtime::run_native_attach_session_with_terminal(
            native_session,
            &mut terminal,
            None,
        )
        .await
        .expect("run synthetic provider");
        assert_eq!(
            outcome.exit_reason,
            super::super::state::AttachExitReason::Detached
        );
        // On the screen, not in the bytes: a frame writes only what changed. The attachment left
        // the alternate screen when it ended, so what it showed there is read before that.
        let output = handle.output_bytes();
        let left = output
            .windows(b"\x1b[?1049l".len())
            .position(|window| window == b"\x1b[?1049l")
            .unwrap_or(output.len());
        let limits = bmux_terminal_grid::GridLimits::default();
        let mut screen = bmux_terminal_grid::TerminalGridStream::new(80, 24, limits).unwrap();
        screen.process(&output[..left]);
        let visible = bmux_terminal_grid::visible_text(screen.grid(), 0, 24);
        assert!(visible.contains("hello!"), "{visible:?}");
        let state = state.lock().unwrap();
        assert_ne!(
            state.viewports,
            [] as [bmux_client::AttachProviderViewport; 0]
        );
        assert!(
            state
                .viewports
                .iter()
                .all(|viewport| viewport.columns == 80)
        );
        assert_ne!(state.inputs, [] as [bmux_client::AttachProviderInput; 0]);
        assert!(state.inputs.iter().all(|input| input.generation == 1));
        assert_eq!(
            state.inputs.last().map(|input| &input.payload),
            Some(&AttachInputPayload::Paste(b"input".to_vec()))
        );
        assert_eq!(state.detached, 1);
        drop(state);
        drop(registration);
    }

    #[test]
    fn supports_bare_and_local_targets_only() {
        let provider = PaneRuntimeAttachProvider;
        assert!(provider.supports(&AttachTarget::parse("main")));
        assert!(provider.supports(&AttachTarget::parse("local://main")));
        assert!(!provider.supports(&AttachTarget::parse("synthetic://main")));
    }

    #[test]
    fn resolution_strips_local_scheme_preserves_bare_and_supports_follow() {
        let provider = PaneRuntimeAttachProvider;
        for (raw, expected) in [
            ("main", Some("main")),
            ("local://main", Some("main")),
            ("", None),
        ] {
            let resolved = provider.resolve(&AttachTarget::parse(raw)).unwrap();
            let resolved = resolved
                .as_any()
                .downcast_ref::<PaneRuntimeAttachTarget>()
                .unwrap();
            assert_eq!(resolved.target.as_deref(), expected);
        }
    }

    #[switchy_async::test(flavor = "multi_thread")]
    async fn open_preserves_existing_connected_client_and_target() {
        let root = switchy_fs::standard::temp_dir::tempdir().expect("tempdir");
        let paths = bmux_config::ConfigPaths::new(
            root.path().join("config"),
            root.path().join("runtime"),
            root.path().join("data"),
            root.path().join("state"),
        );
        let server = Arc::new(
            bmux_server::BmuxServer::from_config_paths(&paths).expect("valid configuration"),
        );
        let running = Arc::clone(&server);
        let task = switchy_async::task::spawn(async move { running.run().await });
        // A socket path can exist between bind and listen. Readiness is a
        // successful handshake, not filesystem visibility.
        let client = switchy_async::time::timeout(bmux_test_support::wait::HANG_GUARD, async {
            loop {
                match BmuxClient::connect_with_paths(&paths, "attach-provider-test").await {
                    Ok(client) => break client,
                    Err(error) => {
                        assert!(
                            !task.is_finished(),
                            "server stopped before readiness: {error}"
                        );
                        switchy_async::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                }
            }
        })
        .await
        .expect("server did not accept a client before the readiness deadline");
        let principal_id = client.principal_id();
        let provider = PaneRuntimeAttachProvider;
        let resolved = provider.resolve(&AttachTarget::parse("main")).unwrap();
        let session = provider
            .open(
                resolved,
                None,
                bmux_client::AttachProviderOpenContext {
                    fallback_client: Some(client),
                    endpoint_connector: None,
                    viewport: None,
                },
            )
            .await
            .expect("open default provider");
        assert_eq!(session.target.as_deref(), Some("main"));
        let AttachProviderBackend::Legacy(client) = session.backend else {
            panic!("pane-runtime provider must preserve the legacy backend");
        };
        assert_eq!(client.principal_id(), principal_id);

        server.request_shutdown();
        task.await.expect("server join").expect("server run");
    }

    /// A connector that reaches an isolated server over its local socket, the
    /// way a remote connector hands the attach path a ready client.
    #[derive(Debug)]
    struct LoopbackConnector {
        paths: bmux_config::ConfigPaths,
        connects: Arc<switchy_thread::sync::atomic::AtomicUsize>,
    }

    impl bmux_client::TransportConnector for LoopbackConnector {
        fn supports(&self, target: &str) -> bool {
            target == "loopback"
        }

        fn connect<'a>(
            &'a self,
            _target: &'a str,
            client_name: &'static str,
        ) -> bmux_client::TransportConnectFuture<'a> {
            self.connects
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(BmuxClient::connect_with_paths_and_timeout(
                &self.paths,
                client_name,
                std::time::Duration::from_secs(5),
            ))
        }
    }

    /// A provider that goes through the selected server: records which connector target its
    /// server was reached through, and opens nothing.
    #[derive(Debug, Default)]
    struct SelectedServerProvider {
        reached: Arc<Mutex<Vec<Option<String>>>>,
    }

    impl AttachProvider for SelectedServerProvider {
        fn id(&self) -> &'static str {
            "test.selected-server"
        }

        fn supports(&self, _target: &AttachTarget) -> bool {
            true
        }

        fn requires_fallback_client(&self) -> bool {
            true
        }

        fn resolve(
            &self,
            _target: &AttachTarget,
        ) -> std::result::Result<Arc<dyn ResolvedAttachTarget>, AttachProviderError> {
            Ok(Arc::new(PaneRuntimeAttachTarget { target: None }))
        }

        fn open(
            &self,
            _resolved: Arc<dyn ResolvedAttachTarget>,
            _resume: Option<AttachResumeState>,
            context: bmux_client::AttachProviderOpenContext,
        ) -> AttachProviderFuture<'_, AttachProviderSession> {
            let client = context.fallback_client.expect("the selected server");
            self.reached.lock().unwrap().push(
                client
                    .transport_origin()
                    .map(|origin| origin.target().to_owned()),
            );
            Box::pin(async {
                Err(AttachProviderError::OpenFailed {
                    provider_id: "test.selected-server".to_string(),
                    reason: "opens nothing".to_string(),
                })
            })
        }
    }

    #[switchy_async::test(flavor = "multi_thread")]
    async fn connector_clients_open_the_normal_attach_backend_and_reconnect_through_the_connector()
    {
        let root = switchy_fs::standard::temp_dir::tempdir().expect("tempdir");
        let paths = bmux_config::ConfigPaths::new(
            root.path().join("config"),
            root.path().join("runtime"),
            root.path().join("data"),
            root.path().join("state"),
        );
        let server = Arc::new(
            bmux_server::BmuxServer::from_config_paths(&paths).expect("valid configuration"),
        );
        let running = Arc::clone(&server);
        let task = switchy_async::task::spawn(async move { running.run().await });
        let connects = Arc::new(switchy_thread::sync::atomic::AtomicUsize::new(0));
        let registry = Arc::new(bmux_client::TransportConnectorRegistry::new());
        let _registration = registry.register(Arc::new(LoopbackConnector {
            paths: paths.clone(),
            connects: Arc::clone(&connects),
        }));
        let client = switchy_async::time::timeout(bmux_test_support::wait::HANG_GUARD, async {
            loop {
                match registry.connect("loopback", "connector-attach-test").await {
                    Ok(client) => break client,
                    Err(error) => {
                        assert!(
                            !task.is_finished(),
                            "server stopped before readiness: {error}"
                        );
                        switchy_async::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                }
            }
        })
        .await
        .expect("connector did not reach the server");
        assert!(!client.is_local_transport());
        assert_eq!(
            client
                .transport_origin()
                .map(bmux_client::TransportOrigin::target),
            Some("loopback")
        );

        // The connector's client takes the same provider path as a local one.
        let session = resolve(Some("main"))
            .unwrap()
            .open(
                None,
                bmux_client::AttachProviderOpenContext {
                    fallback_client: Some(client),
                    endpoint_connector: None,
                    viewport: None,
                },
            )
            .await
            .expect("open default provider");
        let AttachProviderBackend::Legacy(mut client) = session.backend else {
            panic!("connector clients use the normal attach backend");
        };
        client
            .ping()
            .await
            .expect("connector client serves requests");
        let origin = client.transport_origin().cloned().expect("origin kept");
        let streaming = bmux_client::StreamingBmuxClient::from_client(client).unwrap();
        assert!(!streaming.is_local_transport());

        // Plugin kernel calls and reconnects open fresh clients through the
        // connector, never through a local default.
        let before = connects.load(std::sync::atomic::Ordering::SeqCst);
        let factory = super::super::runtime::connector_kernel_client_factory(&origin);
        let mut kernel_client = factory().await.expect("kernel client");
        kernel_client
            .ping()
            .await
            .expect("kernel client serves requests");
        assert!(!kernel_client.is_local_transport());
        assert_eq!(
            connects.load(std::sync::atomic::Ordering::SeqCst),
            before + 1
        );

        // So does a provider that goes through the selected server, which cannot be reopened
        // without a way to reach that server again.
        let provider = SelectedServerProvider::default();
        let reached = Arc::clone(&provider.reached);
        let attach = ResolvedProviderAttach {
            resolved: provider.resolve(&AttachTarget::parse("any")).unwrap(),
            provider: Arc::new(provider),
        };
        assert!(attach.reopener(None).is_none());
        let reconnect = super::super::runtime::connector_attach_reconnect(&origin, None);
        let reopen = attach.reopener(Some(&reconnect)).expect("reopens");
        let attempt = super::super::reconnect::AttachReconnectAttempt {
            number: 1,
            outage: std::time::Duration::ZERO,
            backoff: std::time::Duration::ZERO,
            server_stopped: false,
        };
        assert!(reopen.open(attempt, None).await.is_err());
        assert_eq!(*reached.lock().unwrap(), [Some("loopback".to_string())]);

        drop((streaming, kernel_client));
        server.request_shutdown();
        task.await.expect("server join").expect("server run");
    }
}
