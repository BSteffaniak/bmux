//! Application adapters for the single reusable playbook executor.
use crate::runtime::attach::runtime::{
    AttachTerminal, AttachTerminalEventFuture, HeadlessAttachTerminal,
    HeadlessAttachTerminalHandle, filtered_attach_keybindings_from_registry,
    try_attach_keymap_from_bindings,
};
use bmux_client::BmuxClient;
use bmux_config::{BmuxConfig, ConfigPaths};
use bmux_context_state::ContextSelector;
use bmux_error::{Context, Result, ensure};
use bmux_keybind::RuntimeAction;
use bmux_keyboard::KeyStroke;
use bmux_pane_runtime_plugin_client::BmuxPaneRuntimeClientExt as _;
use bmux_playbook::host::{
    AttachInput, AttachSimulation, HostAdapter, HostFuture, KeyProcessor, LocatedText,
    ManagedExport, RealAttach, RealAttachRequest, SimulationState, SimulationStep,
};
use bmux_playbook::terminal_input::{terminal_event_from_mouse, terminal_event_from_stroke};
use bmux_terminal::event::Event as TermEvent;
use std::io::Write;
use std::sync::Arc;
// simulation-safe: only names the type; every reading is `switchy_time`'s
use std::time::{Duration, Instant};
use switchy_log::{debug, warn};
use switchy_uuid::Uuid;

#[cfg(feature = "bundled-plugin-playbook")]
pub use bmux_playbook::engine::{
    AttachInputRuntime, PlaybookAttachRenderFrameFacts, VisualInteractiveState,
    drain_output_until_idle, drain_output_with_threshold, execute_step, recording_plugin_error,
    start_recording, summarize_attach_render_trace,
};
#[cfg(all(test, feature = "bundled-plugin-playbook"))]
use bmux_playbook::engine::{reconcile_real_attach_target, typed_new_session_playbook};

#[derive(Debug)]
pub struct CliHost {
    selected: Option<(BmuxConfig, ConfigPaths)>,
    /// Command runtime of the invoking CLI (registry, roots, runtime owner).
    /// Real attachments run caller-process plugin commands with it; it is
    /// handed over explicitly because they run on spawned tasks.
    command_state: Option<crate::runtime::RuntimeCommandState>,
}
/// Host without a selected command runtime: caller-process plugin commands in
/// real attachments fail explicitly rather than discovering one.
#[must_use]
pub fn host() -> Arc<dyn HostAdapter> {
    command_host(None, None)
}
pub(crate) fn command_host(
    selected: Option<(BmuxConfig, ConfigPaths)>,
    command_state: Option<crate::runtime::RuntimeCommandState>,
) -> Arc<dyn HostAdapter> {
    Arc::new(CliHost {
        selected,
        command_state,
    })
}

/// Execute with CLI terminal, signal and process-selection adapters.
/// # Errors
/// Returns execution, transport, cleanup or signal interruption errors.
#[cfg(feature = "bundled-plugin-playbook")]
pub async fn run_playbook(
    playbook: bmux_playbook::types::Playbook,
    target_server: bool,
    options: super::RunOptions,
) -> Result<bmux_playbook::types::PlaybookResult> {
    bmux_playbook::run_command(playbook, target_server, options, host()).await
}

struct CliKeyProcessor(crate::input::InputProcessor);
impl KeyProcessor for CliKeyProcessor {
    fn set_scroll_mode(&mut self, active: bool) -> Result<()> {
        self.0.set_scroll_mode(active);
        Ok(())
    }
    fn process_stroke(&mut self, stroke: KeyStroke) -> Result<Vec<RuntimeAction>> {
        Ok(self
            .0
            .process_terminal_event(terminal_event_from_stroke(stroke)))
    }
    fn flush(&mut self) -> Result<Vec<RuntimeAction>> {
        Ok(self.0.process_stream_bytes(&[]))
    }
}

impl CliHost {
    /// Connect to the server of `request`, with its context selected; returns
    /// also the configuration and directories the attach uses.
    async fn connect(
        &self,
        request: &RealAttachRequest,
    ) -> Result<(BmuxClient, Option<BmuxConfig>, Option<ConfigPaths>)> {
        const LABEL: &str = "bmux-playbook-real-attach";
        let (mut client, config, paths) = if let Some(roots) = request.sandbox.clone() {
            let paths = ConfigPaths::from(roots);
            let config = BmuxConfig::load_from_path(&paths.config_file())
                .context("failed loading sandbox config for real-attach driver")?;
            let client = BmuxClient::connect_with_paths(&paths, LABEL).await?;
            (client, Some(config), Some(paths))
        } else if let Some((config, paths)) = self.selected.clone() {
            let timeout = Duration::from_millis(config.general.server_timeout.max(1));
            let client = BmuxClient::connect_with_paths_and_timeout(&paths, LABEL, timeout).await?;
            (client, Some(config), Some(paths))
        } else {
            (BmuxClient::connect_default(LABEL).await?, None, None)
        };
        if let Some(context_id) = request.context_id {
            let grant = client
                .attach_context_grant(ContextSelector::ById(context_id))
                .await
                .context("failed selecting real-attach context")?;
            client
                .open_attach_stream_info(&grant)
                .await
                .context("failed opening real-attach context")?;
        }
        Ok((client, config, paths))
    }
}

impl HostAdapter for CliHost {
    fn selected_runtime(&self) -> Result<Option<(BmuxConfig, ConfigPaths)>> {
        Ok(self.selected.clone())
    }
    fn parse_key_chord(&self, chord: &str) -> Result<Vec<KeyStroke>> {
        crate::input::parse_key_chord(chord)
    }
    fn key_processor(&self, config: &BmuxConfig) -> Result<Box<dyn KeyProcessor>> {
        // Without the plugins' proposals: the simulation runs none.
        let keymap = try_attach_keymap_from_bindings(
            config,
            &filtered_attach_keybindings_from_registry(config, None),
        )
        .unwrap_or_else(|_| crate::input::Keymap::default_runtime());
        Ok(Box::new(CliKeyProcessor(
            crate::input::InputProcessor::new(keymap, false),
        )))
    }
    fn start_real_attach(&self, request: RealAttachRequest) -> HostFuture<'_, Box<dyn RealAttach>> {
        Box::pin(async move {
            let (client, config, paths) = self.connect(&request).await?;
            let command_state = self.command_state.clone();
            let runtime = start_cli_attach_runtime(
                client,
                request.session_id,
                config,
                paths,
                command_state,
                request.viewport,
                request.export,
            );
            Ok(Box::new(runtime.await?) as Box<dyn RealAttach>)
        })
    }
    fn simulation(&self, cols: u16, rows: u16) -> Result<Box<dyn AttachSimulation>> {
        Ok(Box::new(CliSimulation(
            crate::runtime::attach::sim::AttachSimHarness::new(cols, rows),
        )))
    }
}
// The attach loop publishes its committed target at the start of each turn,
// after handling the preceding event, and again before presenting each frame
// so rendered output never precedes its target. An event it has taken but set aside for its next
// turn is not handled yet: then it only shows its target. A playbook-owned terminal pairs that
// boundary with the exact event it delivered, including actions that keep the
// same target. Session changes alone cannot acknowledge an input action.
struct AcknowledgedAttachEvent {
    event: TermEvent,
    action: Option<String>,
    completed: switchy_async::sync::oneshot::Sender<Uuid>,
}

struct PlaybookAttachTerminal {
    inner: HeadlessAttachTerminal,
    events: switchy_async::sync::mpsc::BoundedReceiver<AcknowledgedAttachEvent>,
    action: Option<String>,
    retained: bool,
    pending: switchy_thread::sync::Mutex<Option<switchy_async::sync::oneshot::Sender<Uuid>>>,
}

impl Write for PlaybookAttachTerminal {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.inner.write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

impl AttachTerminal for PlaybookAttachTerminal {
    fn presentation_only(&self) -> bool {
        self.retained
    }
    fn take_owned_action(&mut self) -> Option<String> {
        self.action.take()
    }
    fn geometry(&self) -> crate::runtime::attach::input::TerminalGeometry {
        self.inner.geometry()
    }

    fn enter_attach_mode(&mut self, kitty: bool, mouse: bool, paste: bool) -> Result<bool> {
        self.inner.enter_attach_mode(kitty, mouse, paste)
    }

    fn next_event(&mut self) -> AttachTerminalEventFuture<'_> {
        // All input, resizes included, arrives acknowledged.
        Box::pin(async move {
            let Some(event) = self.events.recv().await else {
                return Ok(None);
            };
            self.action = event.action;
            *self
                .pending
                .lock()
                .map_err(|_| bmux_error::err!("attach acknowledgment lock poisoned"))? =
                Some(event.completed);
            Ok(Some(event.event))
        })
    }

    fn restore_after_attach_ui(&mut self) -> Result<()> {
        self.inner.restore_after_attach_ui()
    }

    fn set_attached_session_id(&self, session_id: Uuid) {
        self.inner.set_attached_session_id(session_id);
        if let Ok(mut pending) = self.pending.lock()
            && let Some(completed) = pending.take()
        {
            let _ = completed.send(session_id);
        }
    }

    fn show_attached_session_id(&self, session_id: Uuid) {
        self.inner.show_attached_session_id(session_id);
    }

    #[cfg(test)]
    fn observe_scrollback(&self, active: bool) {
        self.inner.observe_scrollback(active);
    }

    #[cfg(any(
        feature = "image-sixel",
        feature = "image-kitty",
        feature = "image-iterm2"
    ))]
    fn detect_image_capabilities(&mut self) -> bmux_image::host_caps::HostImageCapabilities {
        self.inner.detect_image_capabilities()
    }

    fn detect_left_right_margins(&mut self) -> Option<bool> {
        self.inner.detect_left_right_margins()
    }
}

pub(super) struct RealAttachPlaybookRuntime {
    terminal: HeadlessAttachTerminalHandle,
    events: switchy_async::sync::mpsc::BoundedSender<AcknowledgedAttachEvent>,
    input_resolved: switchy_thread::sync::atomic::AtomicBool,
    prefix: String,
    required_frame_after: switchy_thread::sync::atomic::AtomicU64,
    observer: Option<crate::runtime::attach::observer::AttachObserver>,
    task_exit: std::sync::Arc<switchy_thread::sync::Mutex<Option<String>>>,
    task:
        switchy_async::task::JoinHandle<Result<crate::runtime::attach::runtime::AttachRunOutcome>>,
}

impl RealAttachPlaybookRuntime {
    fn ensure_input_resolved(&self) -> Result<()> {
        if self.task.is_finished() {
            let diagnostic = self
                .task_exit
                .lock()
                .map_err(|_| bmux_error::err!("attachment exit diagnostics unavailable"))?
                .clone()
                .unwrap_or_else(|| {
                    "attachment task ended before publishing its exit result".into()
                });
            bmux_error::bail!("real attachment is no longer running: {diagnostic}");
        }
        ensure!(
            self.input_resolved
                .load(switchy_thread::sync::atomic::Ordering::Acquire),
            "real attachment has an uncommitted action; further input is suspended"
        );
        Ok(())
    }

    async fn send_event(&self, event: TermEvent, deadline: Instant) -> Result<Uuid> {
        self.deliver(event, None, deadline).await
    }

    async fn deliver(
        &self,
        event: TermEvent,
        action: Option<String>,
        deadline: Instant,
    ) -> Result<Uuid> {
        self.ensure_input_resolved()?;
        if let Some(snapshot) = self
            .observer
            .as_ref()
            .and_then(crate::runtime::attach::observer::AttachObserver::latest)
        {
            self.required_frame_after.store(
                snapshot.revision,
                switchy_thread::sync::atomic::Ordering::Release,
            );
        }
        self.input_resolved
            .store(false, switchy_thread::sync::atomic::Ordering::Release);
        let (completed, completion) = switchy_async::sync::oneshot::channel();
        self.events
            .try_send(AcknowledgedAttachEvent {
                event,
                action,
                completed,
            })
            .map_err(|_| bmux_error::err!("real attachment exited before accepting input"))?;
        let committed = switchy_async::time::timeout_at(deadline.into(), completion)
            .await
            .context("real attachment action completion timed out; input target is unresolved")?
            .context("real attachment exited before committing the submitted action")?;
        self.input_resolved
            .store(true, switchy_thread::sync::atomic::Ordering::Release);
        Ok(committed)
    }

    #[cfg(all(test, feature = "bundled-plugin-playbook"))]
    async fn send_chord(&self, chord: &str, deadline: Instant) -> Result<Uuid> {
        self.wait_until_ready().await?;
        let strokes = crate::input::parse_key_chord(chord)
            .map_err(|error| bmux_error::err!("invalid attach key chord '{chord}': {error}"))?;
        let mut committed_target = self
            .terminal
            .attached_session_id()
            .context("real attachment target missing")?;
        for stroke in strokes {
            committed_target = self
                .send_event(terminal_event_from_stroke(stroke), deadline)
                .await?;
        }
        Ok(committed_target)
    }

    /// Waits until the attachment has its first target, or fails once its task
    /// has ended. Not a budget: the playbook's deadline bounds a hang, and a
    /// loaded host may take seconds to attach.
    async fn wait_until_ready(&self) -> Result<()> {
        while self.terminal.attached_session_id().is_none() {
            self.ensure_input_resolved()?;
            switchy_async::time::sleep(Duration::from_millis(10)).await;
        }
        Ok(())
    }

    /// Resize the terminal, then deliver the resize as acknowledged input.
    /// A frame the attachment rendered for the old size may still land on
    /// the resized screen; once the attachment has taken the resize, only
    /// frames for the new size follow, so later reads never see an old-size
    /// frame replace a new one.
    async fn resize(&self, cols: u16, rows: u16, deadline: Instant) -> Result<Uuid> {
        self.ensure_input_resolved()?;
        self.terminal.resize_screen(cols, rows)?;
        self.send_event(TermEvent::Resize(cols, rows), deadline)
            .await
    }

    async fn detach(self) {
        let Self {
            terminal,
            events,
            mut task,
            ..
        } = self;
        // Close admission even with a modal prompt open: a synthesized detach
        // chord could otherwise become prompt text. This ends only our view.
        drop(events);
        let captured_bytes = terminal.output_bytes().len();
        if switchy_async::time::timeout(Duration::from_secs(2), &mut task)
            .await
            .is_err()
        {
            task.abort();
            let _ = task.await;
            warn!("owned attach detach deadline exceeded; task cancelled");
        } else {
            debug!(captured_bytes, "real-attach playbook runtime detached");
        }
    }
}

fn spawn_diagnosed_attach(
    attach: impl std::future::Future<Output = Result<crate::runtime::attach::runtime::AttachRunOutcome>>
    + Send
    + 'static,
    exit: std::sync::Arc<switchy_thread::sync::Mutex<Option<String>>>,
) -> switchy_async::task::JoinHandle<Result<crate::runtime::attach::runtime::AttachRunOutcome>> {
    switchy_async::task::spawn(async move {
        let result = attach.await;
        let diagnostic = match &result {
            Ok(outcome) => format!("attachment exited: {outcome:?}"),
            Err(error) => format!("attachment failed: {error:#}"),
        };
        if let Ok(mut status) = exit.lock() {
            *status = Some(diagnostic);
        }
        match &result {
            Ok(outcome) => switchy_log::info!(?outcome, "playbook real attachment exited"),
            Err(error) => {
                switchy_log::error!(error = %format!("{error:#}"), "playbook real attachment failed");
            }
        }
        result
    })
}

async fn start_cli_attach_runtime(
    attach_client: BmuxClient,
    session_id: Uuid,
    attach_config: Option<BmuxConfig>,
    paths: Option<ConfigPaths>,
    command_state: Option<crate::runtime::RuntimeCommandState>,
    viewport: (u16, u16),
    managed_export: Option<ManagedExport>,
) -> Result<RealAttachPlaybookRuntime> {
    let prefix = attach_config.as_ref().map_or_else(
        || BmuxConfig::load().unwrap_or_default().keybindings.prefix,
        |config| config.keybindings.prefix.clone(),
    );
    let kernel_client_factory = paths.map(|paths| {
        let factory: crate::runtime::KernelClientFactory = std::sync::Arc::new(move || {
            let paths = paths.clone();
            Box::pin(async move {
                BmuxClient::connect_with_paths(&paths, "bmux-playbook-plugin")
                    .await
                    .map_err(Into::into)
            })
        });
        factory
    });
    let (inner, handle) = HeadlessAttachTerminal::new(viewport.0, viewport.1);
    let (events, event_rx) = switchy_async::sync::mpsc::channel(1);
    let managed = managed_export.is_some();
    let (publisher, observer) = crate::runtime::attach::observer::attach_observer_channel();
    let retained_observer = managed.then_some(observer);
    let mut export = retained_observer.clone();
    let mut terminal = PlaybookAttachTerminal {
        inner,
        events: event_rx,
        action: None,
        retained: managed,
        pending: switchy_thread::sync::Mutex::new(None),
    };
    let target = session_id.to_string();
    let task_exit = std::sync::Arc::new(switchy_thread::sync::Mutex::new(None));
    let task = spawn_diagnosed_attach(
        async move {
            let attach =
                crate::runtime::attach::runtime::run_session_attach_with_terminal_config_observer(
                    attach_client,
                    Some(target.as_str()),
                    None,
                    false,
                    kernel_client_factory,
                    &mut terminal,
                    attach_config,
                    command_state,
                    managed.then_some(publisher),
                );
            let output = async move {
                if let (Some(observer), Some(ManagedExport { root, generation })) =
                    (export.as_mut(), managed_export)
                {
                    loop {
                        let snapshot = observer
                            .changed()
                            .await
                            .context("managed attach output ended")?;
                        let frame =
                            crate::runtime::attach::observer::transport::project_frame(&snapshot)?;
                        let packet = bmux_playbook::managed_display::DisplayPacket {
                            generation,
                            epoch: snapshot.epoch,
                            session: snapshot.attached_id,
                            frame: bmux_web_renderer::encode_binary(&frame)?,
                        };
                        let root = root.clone();
                        switchy_async::task::spawn_blocking(move || packet.publish(&root))
                            .await??;
                    }
                }
                std::future::pending::<Result<()>>().await
            };
            switchy_async::select! {
                result = Box::pin(attach) => result,
                result = output => {
                    result?;
                    bmux_error::bail!("managed attach export ended")
                }
            }
        },
        std::sync::Arc::clone(&task_exit),
    );
    switchy_async::time::sleep(Duration::from_millis(50)).await;
    Ok(RealAttachPlaybookRuntime {
        terminal: handle,
        events,
        input_resolved: switchy_thread::sync::atomic::AtomicBool::new(true),
        prefix,
        required_frame_after: switchy_thread::sync::atomic::AtomicU64::new(0),
        observer: retained_observer,
        task_exit,
        task,
    })
}

impl RealAttach for RealAttachPlaybookRuntime {
    fn prefix_chord(&self) -> &str {
        &self.prefix
    }
    fn send_input(&self, input: AttachInput, deadline: Instant) -> HostFuture<'_, Uuid> {
        Box::pin(async move {
            let event = match input {
                AttachInput::Key(stroke) => terminal_event_from_stroke(stroke),
                AttachInput::Mouse(event) => terminal_event_from_mouse(event)?,
                AttachInput::Paste(text) => TermEvent::Paste(text),
            };
            Self::send_event(self, event, deadline).await
        })
    }
    fn send_action(&self, action: String, deadline: Instant) -> HostFuture<'_, Uuid> {
        Box::pin(async move {
            // Validate before admission; arbitrary malformed commands must not
            // be acknowledged as successful no-ops by the UI dispatcher.
            crate::input::parse_runtime_action_name(&action)?;
            self.deliver(TermEvent::FocusGained, Some(action), deadline)
                .await
        })
    }
    fn ensure_input_resolved(&self) -> Result<()> {
        Self::ensure_input_resolved(self)
    }
    fn wait_until_ready(&self) -> HostFuture<'_, ()> {
        Box::pin(Self::wait_until_ready(self))
    }
    fn resize(&self, cols: u16, rows: u16, deadline: Instant) -> HostFuture<'_, Uuid> {
        Box::pin(Self::resize(self, cols, rows, deadline))
    }
    fn attached_session_id(&self) -> Result<Option<Uuid>> {
        Ok(self.terminal.attached_session_id())
    }
    fn rendered_text(&self) -> Result<String> {
        if let Some(observer) = &self.observer {
            let snapshot = observer
                .latest()
                .context("owned attach has no committed frame")?;
            ensure!(
                snapshot.revision
                    > self
                        .required_frame_after
                        .load(switchy_thread::sync::atomic::Ordering::Acquire),
                "owned attach has no post-input committed frame"
            );
            let buffer = snapshot.prepared.buffer();
            return Ok((buffer.area().y..buffer.area().bottom())
                .filter_map(|row| buffer.row_symbols(row))
                .collect::<Vec<_>>()
                .join("\n"));
        }
        let grid = self.terminal.output_grid()?;
        // The screen only: rows scrolled off it are not rendered output.
        let grid = grid.grid();
        Ok(bmux_playbook::terminal_input::terminal_grid_to_text(
            grid,
            grid.height(),
        ))
    }
    fn drain_output(&self) -> Result<Vec<Vec<u8>>> {
        Ok(self.terminal.drain_output_chunks())
    }
    fn output_byte_count(&self) -> Result<usize> {
        Ok(self.terminal.output_bytes().len())
    }
    fn detach(self: Box<Self>) -> HostFuture<'static, ()> {
        Box::pin(async move {
            (*self).detach().await;
            Ok(())
        })
    }
}

struct CliSimulation(crate::runtime::attach::sim::AttachSimHarness);

impl CliSimulation {
    fn send_mouse(&mut self, event: bmux_playbook::host::MouseEvent) {
        use crate::runtime::attach::input::{
            TerminalModifiers, TerminalMouseButton, TerminalMouseEvent, TerminalMousePhase,
        };
        use bmux_playbook::host::{MouseButton, MousePhase};
        let phase = match event.phase {
            MousePhase::Down => TerminalMousePhase::Down,
            MousePhase::Up => TerminalMousePhase::Up,
            MousePhase::Drag => TerminalMousePhase::Drag,
            MousePhase::Move => TerminalMousePhase::Move,
            MousePhase::ScrollUp => TerminalMousePhase::ScrollUp,
            MousePhase::ScrollDown => TerminalMousePhase::ScrollDown,
            MousePhase::ScrollLeft => TerminalMousePhase::ScrollLeft,
            MousePhase::ScrollRight => TerminalMousePhase::ScrollRight,
        };
        let button = event.button.map(|button| match button {
            MouseButton::Left => TerminalMouseButton::Left,
            MouseButton::Right => TerminalMouseButton::Right,
            MouseButton::Middle => TerminalMouseButton::Middle,
        });
        self.0.send_mouse(TerminalMouseEvent {
            phase,
            button,
            col: event.col,
            row: event.row,
            modifiers: TerminalModifiers::default(),
        });
    }
}

impl AttachSimulation for CliSimulation {
    fn apply(&mut self, step: SimulationStep) -> Result<()> {
        match step {
            SimulationStep::SeedPaneLines { lines, row, col } => {
                let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
                self.0.seed_pane_lines(&lines, row, col);
            }
            SimulationStep::SeedVerticalSplitPanes => self.0.seed_vertical_split_panes(),
            SimulationStep::SeedFloatingPaneLayout => self.0.seed_floating_pane_layout(),
            SimulationStep::Render => {
                self.0.render();
            }
            SimulationStep::ResizeViewport { cols, rows } => self.0.resize_viewport(cols, rows),
            SimulationStep::Mouse(event) => self.send_mouse(event),
        }
        Ok(())
    }
    fn send_attach_chord(&mut self, chord: &str) -> Result<Vec<String>> {
        self.0.send_attach_chord(chord)
    }
    fn state(&self) -> Result<SimulationState> {
        use crate::runtime::attach::state::AttachUiEffect;
        let effect_operations = self.0.effects().iter().map(|effect| match effect {
            AttachUiEffect::Resize { .. } => "resize-pane",
            AttachUiEffect::Focus { .. } => "focus-pane",
            AttachUiEffect::MoveFloating { .. } => "move-floating-pane",
            AttachUiEffect::ResizeFloating { .. } => "resize-floating-pane",
        });
        Ok(SimulationState {
            rendered: self.0.rendered().to_owned(),
            effect_operations: effect_operations.map(str::to_owned).collect(),
            help_overlay_open: self.0.help_overlay_open(),
            help_overlay_scroll: self.0.help_overlay_scroll(),
            prompt_active: self.0.prompt_active(),
            scrollback_active: self.0.scrollback_active(),
            selection_active: self.0.selection_active(),
            scrollback_cursor: self.0.scrollback_cursor(),
        })
    }
    fn locate_text(&self, text: &str) -> Result<Option<LocatedText>> {
        Ok(self.0.locate_text(text).map(|location| LocatedText {
            start_col: usize::from(location.start_col),
            end_col: usize::from(location.end_col),
            center_col: usize::from(location.center_col),
            row: usize::from(location.row),
        }))
    }
    fn selected_text(&mut self) -> Result<Option<String>> {
        Ok(self.0.selected_text())
    }
}

#[cfg(all(test, feature = "bundled-plugin-playbook"))]
mod tests {
    use super::super::sandbox::SandboxServer;
    use super::super::screen::ScreenInspector;
    use super::*;
    use bmux_playbook::subst::RuntimeVars;
    use bmux_session_models::SessionSelector;

    /// Bounds a wait for something that must eventually happen (a server start,
    /// an acknowledgement, captured output). Never a budget: reaching it means a
    /// hang, however loaded the machine.
    const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(120);

    /// A client of `sandbox`'s server that waits for each answer until it must be a hang: a
    /// request to a server on a busy machine can take longer than a user's client allows.
    async fn control_client(
        sandbox: &SandboxServer,
        name: &str,
    ) -> Result<bmux_playbook::transport::ExecutionClient> {
        let mut client = sandbox.connect(name).await?;
        client.set_request_timeout(HANG_GUARD);
        Ok(bmux_playbook::transport::ExecutionClient::new(
            client,
            host(),
        ))
    }

    #[test]
    fn selected_host_retains_configuration_and_all_roots() {
        let paths = ConfigPaths::new(
            "/test-selected/config".into(),
            "/test-selected/runtime".into(),
            "/test-selected/data".into(),
            "/test-selected/state".into(),
        );
        let mut config = BmuxConfig::default();
        config.general.server_timeout = 4321;
        let host = command_host(Some((config, paths.clone())), None);
        let (config, actual) = host.selected_runtime().unwrap().unwrap();
        assert_eq!(config.general.server_timeout, 4321);
        assert_eq!(actual.config_dir, paths.config_dir);
        assert_eq!(actual.runtime_dir, paths.runtime_dir);
        assert_eq!(actual.data_dir, paths.data_dir);
        assert_eq!(actual.state_dir, paths.state_dir);
        assert!(super::host().selected_runtime().unwrap().is_none());
    }
    use std::collections::BTreeMap;
    async fn start_real_attach_playbook_runtime(
        sandbox: Option<&SandboxServer>,
        session: Uuid,
        _context: Option<Uuid>,
        viewport: (u16, u16),
    ) -> Result<RealAttachPlaybookRuntime> {
        let client = if let Some(sandbox) = sandbox {
            sandbox.connect("bmux-playbook-real-attach").await?
        } else {
            BmuxClient::connect_default("bmux-playbook-real-attach").await?
        };
        let config = sandbox
            .map(|sandbox| BmuxConfig::load_from_path(&sandbox.paths().config_file()))
            .transpose()?;
        start_cli_attach_runtime(
            client,
            session,
            config,
            sandbox.map(|sandbox| sandbox.paths().clone()),
            None,
            viewport,
            None,
        )
        .await
    }
    #[switchy_async::test]
    async fn owned_action_uses_the_same_acknowledgment_fence() {
        let (mut terminal, runtime) = acknowledged_test_runtime();
        let target = Uuid::new_v4();
        let action = "plugin:bmux.finder:show";
        assert_eq!(runtime.prefix_chord(), "ctrl+b");
        let send = runtime.send_action(action.into(), switchy_time::instant_now() + HANG_GUARD);
        switchy_async::pin!(send);
        assert!(matches!(
            switchy_async::poll!(&mut send),
            std::task::Poll::Pending
        ));
        terminal.next_event().await.unwrap().unwrap();
        assert_eq!(terminal.take_owned_action().as_deref(), Some(action));
        assert!(terminal.take_owned_action().is_none());
        assert!(runtime.ensure_input_resolved().is_err());
        terminal.set_attached_session_id(target);
        assert_eq!(send.await.unwrap(), target);
        assert!(runtime.ensure_input_resolved().is_ok());
        runtime.task.abort();
    }

    #[switchy_async::test]
    async fn closing_owned_admission_ends_view_even_with_other_terminal_senders() {
        let (mut terminal, runtime) = acknowledged_test_runtime();
        drop(runtime.events);
        assert!(terminal.next_event().await.unwrap().is_none());
        runtime.task.abort();
    }

    fn acknowledged_test_runtime() -> (PlaybookAttachTerminal, RealAttachPlaybookRuntime) {
        let (inner, handle) = HeadlessAttachTerminal::new(10, 3);
        let (events, event_rx) = switchy_async::sync::mpsc::channel(1);
        (
            PlaybookAttachTerminal {
                inner,
                events: event_rx,
                action: None,
                retained: false,
                pending: switchy_thread::sync::Mutex::new(None),
            },
            RealAttachPlaybookRuntime {
                terminal: handle,
                events,
                input_resolved: switchy_thread::sync::atomic::AtomicBool::new(true),
                prefix: "ctrl+b".into(),
                required_frame_after: switchy_thread::sync::atomic::AtomicU64::new(0),
                observer: None,
                task_exit: std::sync::Arc::new(switchy_thread::sync::Mutex::new(None)),
                task: switchy_async::task::spawn(std::future::pending()),
            },
        )
    }

    #[switchy_async::test]
    async fn chord_submission_waits_for_initial_attachment() {
        let (mut terminal, runtime) = acknowledged_test_runtime();
        let target = Uuid::new_v4();
        let send = runtime.send_chord("a", switchy_time::instant_now() + HANG_GUARD);
        switchy_async::pin!(send);
        assert!(matches!(
            switchy_async::poll!(&mut send),
            std::task::Poll::Pending
        ));
        assert!(terminal.events.is_empty());
        terminal.set_attached_session_id(target);
        let driver = async {
            assert!(matches!(
                terminal.next_event().await.unwrap(),
                Some(TermEvent::Key(_))
            ));
            terminal.set_attached_session_id(target);
        };
        let (result, ()) = switchy_async::join!(send, driver);
        result.unwrap();
        runtime.task.abort();
    }

    #[switchy_async::test]
    async fn resize_returns_once_the_attachment_took_the_new_size() {
        let (mut terminal, runtime) = acknowledged_test_runtime();
        let target = Uuid::new_v4();
        terminal.set_attached_session_id(target);
        let resize = runtime.resize(20, 5, switchy_time::instant_now() + HANG_GUARD);
        switchy_async::pin!(resize);
        assert!(matches!(
            switchy_async::poll!(&mut resize),
            std::task::Poll::Pending
        ));
        // The screen is resized at once, as a host terminal's is ...
        assert_eq!(
            terminal.geometry(),
            crate::runtime::attach::input::TerminalGeometry { cols: 20, rows: 5 }
        );
        // ... but the step lasts until the attachment has taken the resize:
        // a frame it rendered for the old size may still land before that,
        // never after.
        assert!(matches!(
            terminal.next_event().await.unwrap(),
            Some(TermEvent::Resize(20, 5))
        ));
        assert!(matches!(
            switchy_async::poll!(&mut resize),
            std::task::Poll::Pending
        ));
        terminal.set_attached_session_id(target);
        assert_eq!(resize.await.unwrap(), target);
        // Delivered once, through the acknowledged path only.
        assert!(switchy_async::future::FutureExt::now_or_never(terminal.next_event()).is_none());
        runtime.task.abort();
    }

    #[switchy_async::test]
    async fn action_completion_requires_its_own_delivery_boundary() {
        let (mut terminal, runtime) = acknowledged_test_runtime();
        let first = Uuid::new_v4();
        terminal.set_attached_session_id(first);
        let send = runtime.send_event(
            TermEvent::Paste("first".into()),
            switchy_time::instant_now() + HANG_GUARD,
        );
        switchy_async::pin!(send);
        assert!(matches!(
            switchy_async::poll!(&mut send),
            std::task::Poll::Pending
        ));
        // An unrelated/previous retarget before delivery cannot complete this action.
        terminal.set_attached_session_id(Uuid::new_v4());
        assert!(matches!(
            switchy_async::poll!(&mut send),
            std::task::Poll::Pending
        ));
        terminal.next_event().await.unwrap().unwrap();
        assert!(matches!(
            switchy_async::poll!(&mut send),
            std::task::Poll::Pending
        ));
        terminal.set_attached_session_id(first);
        assert_eq!(send.await.unwrap(), first);

        let second = runtime.send_event(
            TermEvent::Paste("second".into()),
            switchy_time::instant_now() + HANG_GUARD,
        );
        switchy_async::pin!(second);
        assert!(matches!(
            switchy_async::poll!(&mut second),
            std::task::Poll::Pending
        ));
        terminal.set_attached_session_id(first);
        assert!(matches!(
            switchy_async::poll!(&mut second),
            std::task::Poll::Pending
        ));
        terminal.next_event().await.unwrap().unwrap();
        // Same-target UI actions complete too, without requiring a retarget.
        terminal.set_attached_session_id(first);
        assert_eq!(second.await.unwrap(), first);
        runtime.task.abort();
    }

    #[switchy_async::test]
    async fn an_action_set_aside_is_not_complete() {
        let (mut terminal, runtime) = acknowledged_test_runtime();
        let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
        let send = runtime.send_action(
            "plugin:bmux.tabs:prev-tab".into(),
            switchy_time::instant_now() + HANG_GUARD,
        );
        switchy_async::pin!(send);
        assert!(switchy_async::poll!(&mut send).is_pending());
        terminal.next_event().await.unwrap().unwrap();
        terminal.show_attached_session_id(first);
        assert!(switchy_async::poll!(&mut send).is_pending());
        assert_eq!(runtime.terminal.attached_session_id(), Some(first));
        terminal.set_attached_session_id(second);
        assert_eq!(send.await.unwrap(), second);
        runtime.task.abort();
    }

    #[switchy_async::test]
    async fn uncommitted_action_times_out_and_disconnect_is_not_completion() {
        let (mut terminal, runtime) = acknowledged_test_runtime();
        let send = runtime.send_event(TermEvent::Paste("late".into()), switchy_time::instant_now());
        assert!(send.await.unwrap_err().to_string().contains("timed out"));
        terminal.next_event().await.unwrap().unwrap();
        // Late completion has only the expired action's receiver.
        terminal.set_attached_session_id(Uuid::new_v4());
        assert!(runtime.ensure_input_resolved().is_err());
        assert!(
            runtime
                .send_event(
                    TermEvent::Paste("blocked".into()),
                    switchy_time::instant_now()
                )
                .await
                .unwrap_err()
                .to_string()
                .contains("suspended")
        );
        runtime.task.abort();

        let (mut terminal, runtime) = acknowledged_test_runtime();
        let send = runtime.send_event(
            TermEvent::Paste("lost".into()),
            switchy_time::instant_now() + HANG_GUARD,
        );
        switchy_async::pin!(send);
        assert!(matches!(
            switchy_async::poll!(&mut send),
            std::task::Poll::Pending
        ));
        terminal.next_event().await.unwrap().unwrap();
        drop(terminal);
        assert!(
            send.await
                .unwrap_err()
                .to_string()
                .contains("exited before committing")
        );
        runtime.task.abort();
    }

    #[test]
    fn headless_screen_preserves_output_resize_order() {
        let (mut first, first_handle) = HeadlessAttachTerminal::new(10, 3);
        let (mut second, second_handle) = HeadlessAttachTerminal::new(20, 4);
        first.write_all(b"ABCDEFGHIJK").unwrap();
        second.write_all(b"independent").unwrap();
        first_handle.resize(20, 3).unwrap();
        first.write_all(b"\x1b[?1049hALT\x1b[?1049l!").unwrap();
        let mut expected = bmux_terminal_grid::TerminalGridStream::new(
            10,
            3,
            bmux_terminal_grid::GridLimits::default(),
        )
        .unwrap();
        expected.process(b"ABCDEFGHIJK");
        expected.resize(20, 3).unwrap();
        expected.process(b"\x1b[?1049hALT\x1b[?1049l!");
        assert_eq!(
            first_handle.output_screen_text(20, 3),
            bmux_terminal_grid::visible_text(expected.grid(), 0, 3)
        );
        assert!(
            second_handle
                .output_screen_text(20, 4)
                .contains("independent")
        );
        assert!(
            first_handle
                .output_screen_text(20, 3)
                .contains("ABCDEFGHIJK!")
        );
    }

    #[switchy_async::test]
    async fn control_retarget_commits_only_after_successful_open() {
        let binary = bmux_test_tmp::cargo_layout::program("bmux");
        let sandbox = SandboxServer::start(super::super::sandbox::SandboxStartOptions {
            shell: Some("sh"),
            input_profile: None,
            plugin_config: &super::super::types::PluginConfig::default(),
            startup_timeout: HANG_GUARD,
            env: &BTreeMap::new(),
            env_mode: super::super::types::SandboxEnvMode::Clean,
            binary: Some(&binary),
            sandbox_config_file: None,
            bundled_plugin_ids: &[],
            installed_plugins: None,
            recording_requested: false,
        })
        .await
        .unwrap();
        let result = async {
            let mut client = control_client(&sandbox, "retarget-control").await?;
            let first = typed_new_session_playbook(&mut client, None).await?;
            let second = typed_new_session_playbook(&mut client, None).await?;
            let mut current = None;
            let mut vars = RuntimeVars::new(BTreeMap::new());
            reconcile_real_attach_target(first, &mut client, &mut current, &mut vars).await?;
            assert_eq!(current, Some(first));
            // Model an observed target arriving after the preceding chord wait.
            reconcile_real_attach_target(second, &mut client, &mut current, &mut vars).await?;
            assert_eq!(current, Some(second));
            assert_eq!(vars.session_id, Some(second));
            let missing = Uuid::new_v4();
            assert!(
                reconcile_real_attach_target(missing, &mut client, &mut current, &mut vars)
                    .await
                    .is_err()
            );
            assert_eq!(current, Some(second));
            assert_eq!(vars.session_id, Some(second));
            client
                .attach_input(second, b"printf RETARGET_OK\\r".to_vec())
                .await?;
            Ok::<(), bmux_error::Error>(())
        }
        .await;
        sandbox.shutdown(false).await.unwrap();
        result.unwrap();
    }

    #[switchy_async::test]
    async fn simultaneous_attach_preserves_independent_screens() {
        let binary = bmux_test_tmp::cargo_layout::program("bmux");
        let sandbox = SandboxServer::start(super::super::sandbox::SandboxStartOptions {
            shell: Some("sh"),
            input_profile: None,
            plugin_config: &super::super::types::PluginConfig::default(),
            startup_timeout: HANG_GUARD,
            env: &BTreeMap::new(),
            env_mode: super::super::types::SandboxEnvMode::Clean,
            binary: Some(&binary),
            sandbox_config_file: None,
            bundled_plugin_ids: &[],
            installed_plugins: None,
            recording_requested: false,
        })
        .await
        .unwrap();
        // Exercise normal-mode UI commands explicitly; the product default is
        // passthrough insert mode, where prefixed bytes correctly reach the PTY.
        let config_path = sandbox.paths().config_file();
        let mut config = std::fs::read_to_string(&config_path).unwrap();
        config.push_str("\n[keybindings]\ninitial_mode = 'normal'\n");
        std::fs::write(&config_path, config).unwrap();
        let mut control = control_client(&sandbox, "replication-control")
            .await
            .unwrap();
        let session = typed_new_session_playbook(&mut control, None)
            .await
            .unwrap();
        let first = start_real_attach_playbook_runtime(Some(&sandbox), session, None, (80, 24))
            .await
            .unwrap();
        let second = start_real_attach_playbook_runtime(Some(&sandbox), session, None, (120, 30))
            .await
            .unwrap();
        let result = async {
            let grant = control.attach_grant(SessionSelector::ById(session)).await?;
            control.open_attach_stream_info(&grant).await?;
            control.attach_input(session, b"printf '\\033[2J\\033[HMAIN_RETAINED\\n\\033[?1049h\\033[2J\\033[HALT_ACTIVE'; read answer; printf '\\033[?1049l'; read answer\r".to_vec()).await?;
            wait_for_replication_screens(&first, &second, "ALT_ACTIVE", (80, 24)).await?;
            first.resize(90, 26, switchy_time::instant_now() + HANG_GUARD).await?;
            wait_for_replication_screens(&first, &second, "ALT_ACTIVE", (90, 26)).await?;
            control.attach_input(session, b"\r".to_vec()).await?;
            wait_for_replication_screens(&first, &second, "MAIN_RETAINED", (90, 26)).await?;
            for runtime in [&first, &second] {
                runtime.send_chord("ctrl+a [", switchy_time::instant_now() + HANG_GUARD).await?;
            }
            wait_for_scrollback_mode(&first, &second, true).await?;
            wait_for_replication_screens(&first, &second, "MAIN_RETAINED", (90, 26)).await?;
            for runtime in [&first, &second] {
                runtime.send_chord("Escape", switchy_time::instant_now() + HANG_GUARD).await?;
            }
            wait_for_scrollback_mode(&first, &second, false).await?;
            wait_for_replication_screens(&first, &second, "MAIN_RETAINED", (90, 26)).await?;
            let mut inspector = ScreenInspector::new(90, 26);
            inspector.refresh(&mut control, session).await?;
            ensure!(inspector.pane_scrollback_text(1).is_some_and(|text| text.contains("MAIN_RETAINED")), "authoritative scrollback lost restored content");
            ensure!(!first.task.is_finished() && !second.task.is_finished(), "attach loop exited");
            Ok::<_, bmux_error::Error>(())
        }.await;
        first.task.abort();
        second.task.abort();
        let _ = switchy_async::join!(first.task, second.task);
        sandbox.shutdown(false).await.unwrap();
        result.unwrap();
    }

    #[switchy_async::test]
    async fn captured_history_window_reads_real_server_pin() {
        use bmux_pane_runtime_plugin_api::attach_runtime_state as api;
        let binary = bmux_test_tmp::cargo_layout::program("bmux");
        let sandbox = SandboxServer::start(super::super::sandbox::SandboxStartOptions {
            shell: Some("sh"),
            input_profile: None,
            plugin_config: &super::super::types::PluginConfig::default(),
            startup_timeout: HANG_GUARD,
            env: &BTreeMap::new(),
            env_mode: super::super::types::SandboxEnvMode::Clean,
            binary: Some(&binary),
            sandbox_config_file: None,
            bundled_plugin_ids: &[],
            installed_plugins: None,
            recording_requested: false,
        })
        .await
        .unwrap();
        let result = async {
            let mut client = control_client(&sandbox, "history-window-test").await?;
            let session = typed_new_session_playbook(&mut client, None).await?;
            let grant = client.attach_grant(SessionSelector::ById(session)).await?;
            client.open_attach_stream_info(&grant).await?;
            let pane = client.attach_layout(session).await?.panes[0].id;
            client
                .attach_input(
                    session,
                    b"i=0; while [ $i -lt 100 ]; do printf 'HISTORY_MARKER\\n'; i=$((i+1)); done\r"
                        .to_vec(),
                )
                .await?;
            let capture = switchy_async::time::timeout(HANG_GUARD, async {
                loop {
                    let capture =
                        api::client::attach_history_capture_v1(&mut client, session, pane)
                            .await?
                            .map_err(|err| bmux_error::err!("{err:?}"))?;
                    if capture.history_line_count > 40 {
                        break Ok::<_, bmux_error::Error>(capture);
                    }
                    switchy_async::time::sleep(Duration::from_millis(30)).await;
                }
            })
            .await??;
            let pin = bmux_attach_pipeline::ScrollbackPin {
                capture: Some(bmux_attach_pipeline::ScrollbackCapture {
                    identity: capture.capture_id,
                    lines: capture.history_line_count,
                    truncated: capture.history_truncated,
                    width: capture.width,
                    height: capture.height,
                }),
                pin_id: capture.pin.pin_id,
                total_scrolled_rows: capture.pin.total_scrolled_rows,
                max_scrollback_offset: capture.pin.max_scrollback_offset as usize,
                stream_end: capture.pin.stream_end,
                created_epoch_secs: 0,
            };
            let window = crate::pane_runtime_client::captured_history_window(
                &mut client,
                session,
                pane,
                pin,
                usize::from(capture.height),
                2,
                (usize::from(capture.width), None, 0),
            )
            .await?
            .ok_or_else(|| bmux_error::err!("history window fell back"))?;
            ensure!(
                window.rows.iter().all(|row| bmux_terminal_grid::row_text(
                    row,
                    usize::from(capture.width)
                )
                .contains("HISTORY_MARKER")),
                "unexpected frozen rows"
            );
            api::client::attach_pane_scrollback_unpin(&mut client, session, pane, pin.pin_id)
                .await?
                .map_err(|err| bmux_error::err!("{err:?}"))?;
            Ok::<_, bmux_error::Error>(())
        }
        .await;
        sandbox.shutdown(false).await.unwrap();
        result.unwrap();
    }

    #[switchy_async::test]
    #[cfg_attr(
        windows,
        ignore = "the Windows console drops the images a program prints, so no pane holds one"
    )]
    async fn real_capture_fetch_recovers_scrolled_image_across_widths() {
        use crate::playbook::sandbox::{SandboxServer, SandboxStartOptions};
        use crate::runtime::attach::scrollback_fetch::{Request, fetch_with_client};
        use bmux_attach_pipeline::{CapturedHistoryAnchor, ScrollbackPin};
        use bmux_pane_runtime_plugin_api::attach_runtime_state as api;
        let binary = bmux_test_tmp::cargo_layout::program("bmux");
        let sandbox = SandboxServer::start(SandboxStartOptions {
            shell: Some("sh"),
            input_profile: None,
            plugin_config: &crate::playbook::types::PluginConfig::default(),
            startup_timeout: HANG_GUARD,
            env: &std::collections::BTreeMap::new(),
            env_mode: crate::playbook::types::SandboxEnvMode::Clean,
            binary: Some(&binary),
            sandbox_config_file: None,
            bundled_plugin_ids: &[],
            installed_plugins: None,
            recording_requested: false,
        })
        .await
        .unwrap();
        let result = async {
            let mut client = control_client(&sandbox, "history-image-fetch-test").await?;
            // Use the baseline session created by the sandbox through its public CLI.
            let session = bmux_playbook::engine::typed_new_session_playbook(&mut client, None).await?;
            let grant = client.attach_grant(SessionSelector::ById(session)).await?;
            client.open_attach_stream_info(&grant).await?;
            let pane = client.attach_layout(session).await?.panes[0].id;
            client.attach_input(session, b"printf '\\033[2J\\033[H'; printf '%050d' 0; printf '\\033Pq\"1;1;1;6#1;2;100;0;0~\\033\\\\MARK'; i=0; while [ $i -lt 60 ]; do printf '\\r\\nROW'; i=$((i+1)); done\r".to_vec()).await?;
            let capture = switchy_async::time::timeout(HANG_GUARD, async {
                loop {
                    let capture = api::client::attach_history_capture_v1(&mut client, session, pane).await?
                        .map_err(|error| bmux_error::err!("{error:?}"))?;
                    if capture.history_line_count > 30 { break Ok::<_, bmux_error::Error>(capture); }
                    switchy_async::time::sleep(std::time::Duration::from_millis(30)).await;
                }
            }).await??;
            let pin = ScrollbackPin {
                capture: Some(bmux_attach_pipeline::ScrollbackCapture {
                    identity: capture.capture_id, lines: capture.history_line_count,
                    truncated: capture.history_truncated, width: capture.width, height: capture.height,
                }),
                pin_id: capture.pin.pin_id, total_scrolled_rows: capture.pin.total_scrolled_rows,
                max_scrollback_offset: capture.pin.max_scrollback_offset as usize,
                stream_end: capture.pin.stream_end, created_epoch_secs: 0,
            };
            let cache = std::sync::Arc::default();
            let mut recovered = false;
            for width in [80, 40, 120, 80] {
                // Locate the image in retained history without depending on shell startup rows.
                for line in 0..capture.history_line_count {
                    let request = Request {
                        boundary: None,
                        session, pane, pin: Some(pin), offset: 1, width, rows: 1,
                        total: None, anchor: Some(CapturedHistoryAnchor {
                            capture_id: capture.capture_id, line_index: u32::try_from(line)?, column: if width == 40 { 40 } else { 0 },
                        }), delta: 0,
                    };
                    let window = fetch_with_client(&mut client, request, std::sync::Arc::clone(&cache))
                        .await.map_err(bmux_error::Error::msg)?;
                    if !window.images.is_empty() {
                        assert_eq!(window.images[0].position_row, 0);
                        let expected_column = 50 % width;
                        assert_eq!(usize::from(window.images[0].position_col), expected_column);
                        assert_eq!(window.rows[0].cells()[expected_column].text(), "M");
                        assert!(!window.images[0].raw_data.is_empty());
                        #[cfg(feature = "image-sixel")]
                        assert_recovered_image_emits_at_viewport_origin(&window);
                        #[cfg(feature = "image-sixel")]
                        assert_recovered_image_in_frame(session, pane, pin, window);
                        recovered = true;
                        break;
                    }
                }
                bmux_error::ensure!(recovered, "historical image not recovered at width {width}");
                recovered = false;
            }
            Ok::<_, bmux_error::Error>(())
        }.await;
        sandbox.shutdown(false).await.unwrap();
        result.unwrap();
    }

    #[cfg(feature = "image-sixel")]
    fn assert_recovered_image_in_frame(
        session: Uuid,
        pane: Uuid,
        pin: bmux_attach_pipeline::ScrollbackPin,
        window: bmux_attach_pipeline::PaneScrollbackWindow,
    ) {
        use crate::runtime::attach::{
            input::TerminalGeometry,
            runtime::{DisplayCaptureFanout, render_attach_frame_to_writer},
            state::{AttachDirtySource, AttachViewState},
        };
        use bmux_attach_layout_protocol::{
            AttachFocusTarget, AttachRect, AttachScene, AttachSurface, AttachSurfaceKind,
            PaneLayoutNode,
        };
        let width = u16::try_from(window.projection_width).unwrap();
        let image_column = window.images[0].position_col;
        let rect = AttachRect {
            x: 0,
            y: 0,
            w: width,
            h: 3,
        };
        let layout = bmux_client::AttachLayoutState {
            context_id: None,
            session_id: session,
            focused_pane_id: pane,
            panes: Vec::new(),
            layout_root: PaneLayoutNode::Leaf { pane_id: pane },
            zoomed: false,
            scene: AttachScene {
                session_id: session,
                focus: AttachFocusTarget::Pane { pane_id: pane },
                surfaces: vec![AttachSurface {
                    id: pane,
                    kind: AttachSurfaceKind::Pane,
                    layer: bmux_attach_layout_protocol::AttachLayer::Pane,
                    z: 0,
                    rect,
                    content_rect: AttachRect { h: 1, ..rect },
                    interactive_regions: Vec::new(),
                    opaque: true,
                    visible: true,
                    accepts_input: true,
                    cursor_owner: false,
                    pane_id: Some(pane),
                }],
            },
        };
        let mut state = AttachViewState::new(bmux_client::AttachOpenInfo {
            session_id: session,
            context_id: None,
            can_write: true,
        });
        state.host_image_caps = bmux_image::host_caps::HostImageCapabilities {
            sixel: true,
            ..Default::default()
        };
        state.pane_scrollback.insert(
            pane,
            bmux_attach_pipeline::PaneScrollbackView {
                offset: window.scrollback_offset,
                cursor: bmux_attach_pipeline::AttachScrollbackCursor { row: 0, col: 0 },
                selection_anchor: None,
                selection_shape: bmux_attach_pipeline::SelectionShape::Characters,
                captured_selection: None,
                pin: Some(pin),
                opened_by_mouse: false,
            },
        );
        state
            .pane_buffers
            .entry(pane)
            .or_default()
            .scrollback_window = Some(window);
        state.dirty.mark_full_frame(AttachDirtySource::Scrollback);
        let mut output = Vec::new();
        render_attach_frame_to_writer(
            &mut output,
            &mut state,
            &layout,
            &bmux_appearance::RuntimeAppearance::default(),
            &[],
            &bmux_config::DamageBehaviorConfig::default(),
            u64::MAX,
            &mut DisplayCaptureFanout::default(),
            TerminalGeometry {
                cols: width,
                rows: 3,
            },
            None,
        )
        .unwrap();
        assert!(output.windows(2).any(|bytes| bytes == b"\x1bP"));
        assert!(
            output.windows(4).any(|bytes| bytes == b"MARK"),
            "attachment frame omitted captured text"
        );
        let cursor = format!("\x1b[1;{}H", image_column + 1);
        assert!(
            output
                .windows(cursor.len())
                .any(|bytes| bytes == cursor.as_bytes())
        );
        assert!(state.shows_images());
    }

    /// The recovered window's image, placed at its cells in a pane whose content starts at
    /// column 5 of row 7 (as the attach client places it), is written there as Sixel.
    #[cfg(feature = "image-sixel")]
    fn assert_recovered_image_emits_at_viewport_origin(
        window: &bmux_attach_pipeline::PaneScrollbackWindow,
    ) {
        use bmux_tui::geometry::Rect;
        let image = &window.images[0];
        let payload =
            bmux_image::tui::pane_image_payload(&bmux_image::PaneImage::from(image)).unwrap();
        let destination = Rect::new(
            5 + image.position_col,
            7 + image.position_row,
            image.cell_cols,
            image.cell_rows,
        );
        let mut scene = bmux_tui::image_scene::ImageScene::default();
        scene.reconcile(&[bmux_tui::image::ImageContribution::Present(
            bmux_tui::image::ImagePlacement {
                key: bmux_tui::image::ImageKey::new("recovered"),
                payload,
                destination,
                fit: bmux_tui::image::ImageFit::Stretch,
                allocation: None,
                clip: Rect::new(5, 7, u16::try_from(window.projection_width).unwrap(), 1),
                lifecycle: bmux_tui::image::ImageLifecycle::Frame,
                z: 0,
            },
        )]);
        let mut output = Vec::new();
        bmux_image::tui::TuiImageCompositor::new()
            .render(
                &mut output,
                &scene,
                bmux_image::compositor::PaneRect {
                    x: 0,
                    y: 0,
                    w: 200,
                    h: 50,
                },
                &bmux_image::host_caps::HostImageCapabilities {
                    sixel: true,
                    ..Default::default()
                },
                &bmux_image::ImageConfig::default(),
            )
            .unwrap();
        let cursor = format!("\x1b[8;{}H", 6 + image.position_col);
        assert!(
            output
                .windows(cursor.len())
                .any(|bytes| bytes == cursor.as_bytes())
        );
        assert!(
            output.windows(2).any(|bytes| bytes == b"\x1bP"),
            "missing recovered Sixel output"
        );
    }

    async fn wait_for_scrollback_mode(
        first: &RealAttachPlaybookRuntime,
        second: &RealAttachPlaybookRuntime,
        active: bool,
    ) -> Result<()> {
        switchy_async::time::timeout(HANG_GUARD, async {
            while first.terminal.scrollback_active() != active
                || second.terminal.scrollback_active() != active
            {
                switchy_async::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .context("scrollback mode transition timed out")
    }

    async fn wait_for_replication_screens(
        first: &RealAttachPlaybookRuntime,
        second: &RealAttachPlaybookRuntime,
        marker: &str,
        size: (u16, u16),
    ) -> Result<()> {
        let deadline = switchy_time::instant_now() + HANG_GUARD;
        loop {
            ensure!(
                !first.task.is_finished() && !second.task.is_finished(),
                "attachment exited before rendering {marker}: first={:?}, second={:?}",
                first
                    .task_exit
                    .lock()
                    .ok()
                    .and_then(|status| status.clone()),
                second
                    .task_exit
                    .lock()
                    .ok()
                    .and_then(|status| status.clone()),
            );
            let a = first.terminal.output_screen_text(size.0, size.1);
            let b = second.terminal.output_screen_text(120, 30);
            if a.contains(marker) && b.contains(marker) {
                return Ok(());
            }
            ensure!(
                switchy_time::instant_now() < deadline,
                "missing {marker}: first={a:?}, second={b:?}"
            );
            switchy_async::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[test]
    fn attach_input_uses_default_modal_window_bindings() {
        let mut config = BmuxConfig::default();
        "normal".clone_into(&mut config.keybindings.initial_mode);
        let mut processor = host().key_processor(&config).unwrap();
        let stroke = crate::input::parse_key_chord("c").unwrap()[0];
        assert_eq!(
            processor.process_stroke(stroke).unwrap(),
            vec![RuntimeAction::PluginCommand {
                plugin_id: "bmux.tabs".to_owned(),
                command_name: "new-tab".to_owned(),
                args: Vec::new(),
            }]
        );
    }

    #[test]
    fn attach_input_maps_ctrl_s_to_next_window_plugin_command() {
        let mut config = BmuxConfig::default();
        "normal".clone_into(&mut config.keybindings.initial_mode);
        let mut processor = host().key_processor(&config).unwrap();
        let stroke = crate::input::parse_key_chord("ctrl+s").unwrap()[0];
        assert_eq!(
            processor.process_stroke(stroke).unwrap(),
            vec![RuntimeAction::PluginCommand {
                plugin_id: "bmux.tabs".to_owned(),
                command_name: "next-tab".to_owned(),
                args: Vec::new(),
            }]
        );
    }
}
