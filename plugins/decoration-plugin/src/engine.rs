//! Private decoration runtime engine.
//!
//! This module owns the decoration plugin's command/scheduling boundary: theme
//! applies, animation ticks, service mutations, input events, and event-bus
//! subscribers all converge here before touching decoration state. The engine
//! runs on a dedicated worker thread and owns `State` directly; callers interact
//! through command handles and the read model snapshot maintained by the engine.

use std::path::PathBuf;
use std::time::Duration;
use switchy_thread::sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError};
use switchy_time::Instant;

use bmux_decoration_plugin_api::decoration_commands::NotifyError;
use bmux_decoration_plugin_api::decoration_events::PaneEvent;
use bmux_decoration_plugin_api::decoration_state::{BorderStyle, SetStyleError, ValidationResult};
use bmux_plugin::{AttachInputEvent, AttachInputResult};
use switchy_uuid::Uuid;

use crate::scripting::ScriptHostAccess;
use crate::{
    SharedState, State, VisualProjectionBatch, apply_attach_layout_snapshot, apply_focus_state_map,
    apply_theme_extension_toml_direct, apply_visual_projection_batch,
    enqueue_script_json_event_direct, handle_attach_input_event, has_active_animation_demand,
    notify_pane_event_direct, publish_scene_if_changed, set_default_border_direct,
    set_pane_border_direct,
};

const ANIMATION_TIMER_FLOOR: Duration = Duration::from_millis(1);
const ENGINE_COMMAND_BUFFER: usize = 1024;
const INPUT_QUEUE_WAIT_WARN: Duration = Duration::from_millis(100);
const INPUT_EXECUTION_WARN: Duration = Duration::from_millis(500);

pub(crate) const INPUT_HOOK_SOFT_WAIT: Duration = Duration::from_millis(8);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AnimationDriverPolicy {
    pub(crate) hz: Option<u16>,
    pub(crate) generation: u64,
}

pub(crate) enum DecorationEngineCommand {
    SetPaneBorder {
        pane_id: Uuid,
        border: BorderStyle,
        reply: switchy_async::sync::oneshot::Sender<Result<(), SetStyleError>>,
    },
    SetDefaultBorder {
        border: BorderStyle,
        reply: switchy_async::sync::oneshot::Sender<Result<(), SetStyleError>>,
    },
    DiscardScriptCheckpoint {
        reply: switchy_async::sync::oneshot::Sender<Result<(), String>>,
    },
    ScriptCheckpoint {
        restore: bool,
        reply: switchy_async::sync::oneshot::Sender<Result<(), String>>,
    },
    ApplyThemeExtension {
        toml_text: String,
        config_dir_candidates: Vec<PathBuf>,
        script_host_access: ScriptHostAccess,
        reply: switchy_async::sync::oneshot::Sender<Result<(), ValidationResult>>,
    },
    NotifyPaneEvent {
        event: PaneEvent,
        reply: switchy_async::sync::oneshot::Sender<Result<(), NotifyError>>,
    },
    AttachInput {
        // Boxed: input events are much larger than the other commands.
        event: Box<AttachInputEvent>,
        enqueued_at: Instant,
        reply: switchy_thread::sync::mpsc::Sender<AttachInputResult>,
    },
    PaneEvent(PaneEvent),
    FocusSnapshot(bmux_pane_runtime_plugin_api::pane_runtime_focus::SessionFocusStateMap),
    AttachLayoutSnapshot(bmux_attach_layout_protocol::attach_layout_protocol::AttachLayoutSnapshot),
    VisualProjection(VisualProjectionBatch),
    ScriptJsonEvent {
        event: bmux_plugin::JsonPluginEvent,
        snapshot: bool,
        generation: u64,
        reply: Option<switchy_async::sync::oneshot::Sender<bool>>,
    },
    CopyOverrides {
        panes: std::collections::BTreeMap<Uuid, crate::PaneDecoration>,
        reply: switchy_async::sync::oneshot::Sender<()>,
    },
    LayoutAndFocus {
        snapshot: bmux_attach_layout_protocol::attach_layout_protocol::AttachLayoutSnapshot,
        focused: Option<Uuid>,
        reply: switchy_async::sync::oneshot::Sender<()>,
    },
    Retire {
        reply: switchy_async::sync::oneshot::Sender<()>,
    },
    PublishInitialScene {
        reply: switchy_async::sync::oneshot::Sender<()>,
    },
    /// Who is watching the clients changed: look again whether anyone looks
    /// at what this engine decorates.
    ViewersChanged,
    #[cfg(test)]
    WithState {
        f: Box<dyn FnOnce(&mut State) + Send>,
        reply: switchy_async::sync::oneshot::Sender<()>,
    },
}

#[derive(Default)]
struct PendingCoalescedCommands {
    focus: Option<bmux_pane_runtime_plugin_api::pane_runtime_focus::SessionFocusStateMap>,
    layout: Option<bmux_attach_layout_protocol::attach_layout_protocol::AttachLayoutSnapshot>,
    visual_projection: Option<VisualProjectionBatch>,
}

impl PendingCoalescedCommands {
    fn push(&mut self, command: DecorationEngineCommand) -> Option<DecorationEngineCommand> {
        match command {
            DecorationEngineCommand::FocusSnapshot(snapshot) => {
                self.focus = Some(snapshot);
                None
            }
            DecorationEngineCommand::AttachLayoutSnapshot(snapshot) => {
                self.layout = Some(snapshot);
                None
            }
            DecorationEngineCommand::VisualProjection(projection) => {
                self.visual_projection = Some(projection);
                None
            }
            command => Some(command),
        }
    }

    fn flush(&mut self, engine: &mut DecorationEngine) {
        let mut changed = false;
        if let Some(snapshot) = self.focus.take() {
            changed |= apply_focus_state_map(&mut engine.state, &snapshot);
        }
        if let Some(snapshot) = self.layout.take() {
            changed |= apply_attach_layout_snapshot(&mut engine.state, &snapshot);
        }
        if let Some(projection) = self.visual_projection.take() {
            changed |= apply_visual_projection_batch(&mut engine.state, &projection);
        }
        engine.publish_read_model_if(changed);
    }
}

struct DecorationEngine {
    shared: SharedState,
    state: State,
    rx: Receiver<DecorationEngineCommand>,
    next_animation_tick: Option<Instant>,
    tick_rate: TickRate,
}

/// Animation ticks per second, for idle diagnostics: `bmux.decoration.tick_rate` on the
/// plugin phase channel (`BMUX_PLUGIN_PHASE_TIMING`), emitted by the first tick after each
/// second, covering the time since the last. Ticks that published a changed read model are
/// counted apart: an animation nobody sees still ticks.
struct TickRate {
    enabled: bool,
    started: Instant,
    ticks: u64,
    published: u64,
}

impl TickRate {
    fn new() -> Self {
        Self {
            enabled: bmux_plugin_sdk::perf_telemetry::PhaseChannel::Plugin.enabled(),
            started: Instant::now(),
            ticks: 0,
            published: 0,
        }
    }

    fn tick(&mut self, published: bool) {
        if !self.enabled {
            return;
        }
        self.ticks += 1;
        self.published += u64::from(published);
        let elapsed = self.started.elapsed();
        if elapsed >= Duration::from_secs(1) {
            #[allow(clippy::cast_precision_loss)] // Rates for people to read.
            let rate = |count: u64| count as f64 / elapsed.as_secs_f64();
            bmux_plugin_sdk::perf_telemetry::emit(
                bmux_plugin_sdk::perf_telemetry::PhaseChannel::Plugin,
                &bmux_plugin_sdk::perf_telemetry::PhasePayload::new("bmux.decoration.tick_rate")
                    .field("plugin_id", "bmux.decoration")
                    .field("ticks", self.ticks)
                    .field("published", self.published)
                    .field(
                        "window_ms",
                        u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
                    )
                    .field("ticks_per_second", rate(self.ticks))
                    .field("published_per_second", rate(self.published))
                    .finish(),
            );
            self.started = Instant::now();
            self.ticks = 0;
            self.published = 0;
        }
    }
}

impl DecorationEngine {
    fn new(shared: SharedState, rx: Receiver<DecorationEngineCommand>) -> Self {
        Self {
            state: State {
                recipient: shared.runtime.recipient,
                events: shared.events(),
                scene_host: shared.scene_host(),
                scene_revisions: std::sync::Arc::clone(&shared.runtime.scene_revisions),
                hook_scope: shared.runtime.hook_scope,
                unwatched: !shared.watched(),
                ..State::default()
            },
            shared,
            rx,
            next_animation_tick: None,
            tick_rate: TickRate::new(),
        }
    }

    fn run(mut self) {
        self.publish_read_model();
        loop {
            if *self.shared.runtime.stopped.borrow() {
                break;
            }
            self.update_animation_deadline();
            let received = match self.next_recv_timeout() {
                Some(timeout) => self.rx.recv_timeout(timeout),
                None => self.rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            match received {
                Ok(command) => {
                    self.handle_command(command);
                    if !*self.shared.runtime.stopped.borrow() {
                        self.drain_pending_commands();
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    if self.next_animation_tick.is_some() {
                        self.run_animation_tick();
                    }
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        switchy_log::debug!("decoration engine loop exited");
    }

    fn next_recv_timeout(&self) -> Option<Duration> {
        self.next_animation_tick
            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
    }

    fn update_animation_deadline(&mut self) {
        if !animation_enabled(&self.state) {
            self.next_animation_tick = None;
            return;
        }
        if self.next_animation_tick.is_none() {
            self.next_animation_tick = Some(Instant::now() + animation_period(&self.state));
        }
    }

    fn run_animation_tick(&mut self) {
        if *self.shared.runtime.stopped.borrow() {
            return;
        }
        let policy = animation_driver_policy(&self.state);
        let published = run_animation_tick_if_current(&mut self.state, policy);
        if published {
            self.publish_read_model();
        }
        self.tick_rate.tick(published);
        self.next_animation_tick =
            animation_enabled(&self.state).then(|| Instant::now() + animation_period(&self.state));
    }

    fn drain_pending_commands(&mut self) {
        if *self.shared.runtime.stopped.borrow() {
            return;
        }
        let mut pending = PendingCoalescedCommands::default();
        loop {
            match self.rx.try_recv() {
                Ok(command) => {
                    if let Some(command) = pending.push(command) {
                        pending.flush(self);
                        self.handle_command(command);
                        if *self.shared.runtime.stopped.borrow() {
                            return;
                        }
                    }
                }
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => {
                    pending.flush(self);
                    break;
                }
            }
        }
    }

    fn handle_script_checkpoint(&mut self, restore: bool) -> Result<(), String> {
        if !restore {
            let result = crate::checkpoint_script_state(&mut self.state);
            self.shared
                .runtime
                .subscription_generation
                .send_replace(self.state.script_subscription_generation);
            return result;
        }
        crate::restore_script_state(&mut self.state)?;
        let access = self
            .state
            .current_theme
            .as_ref()
            .and_then(|theme| theme.script_access.clone());
        let generation = self.state.script_subscription_generation;
        crate::install_script_event_subscriptions(
            &self.shared,
            &mut self.state,
            access,
            generation,
        );
        self.publish_read_model_if(true);
        Ok(())
    }

    fn handle_layout_and_focus(
        &mut self,
        snapshot: &bmux_attach_layout_protocol::attach_layout_protocol::AttachLayoutSnapshot,
        focused: Option<Uuid>,
    ) {
        let mut changed = apply_attach_layout_snapshot(&mut self.state, snapshot);
        for activity in self.state.activity.values_mut() {
            let next = Some(activity.pane_id) == focused;
            changed |= activity.focused != next;
            activity.focused = next;
        }
        for geometry in self.state.geometry.values().cloned().collect::<Vec<_>>() {
            let activity = self.state.activity_mut(geometry.pane_id);
            let next = Some(geometry.pane_id) == focused;
            changed |= activity.focused != next;
            activity.focused = next;
        }
        if changed {
            publish_scene_if_changed(&mut self.state);
        }
        self.publish_read_model();
    }

    fn retire(&mut self) {
        let recipient = self.state.recipient;
        let events = self.state.events.take();
        let scene_host = self.state.scene_host.take();
        let scene_revisions = std::sync::Arc::clone(&self.state.scene_revisions);
        self.state = State {
            recipient,
            events,
            scene_host,
            scene_revisions,
            hook_scope: self.shared.runtime.hook_scope,
            ..State::default()
        };
        publish_scene_if_changed(&mut self.state);
        self.publish_read_model();
        self.shared.runtime.stopped.send_replace(true);
    }

    fn apply_theme(
        &mut self,
        toml_text: &str,
        config_dir_candidates: &[PathBuf],
        script_host_access: &ScriptHostAccess,
    ) -> Result<(), ValidationResult> {
        let outcome = apply_theme_extension_toml_direct(
            &self.shared,
            &mut self.state,
            toml_text,
            config_dir_candidates,
            script_host_access,
        );
        self.next_animation_tick = None;
        self.publish_read_model();
        outcome
    }

    fn copy_overrides(&mut self, panes: std::collections::BTreeMap<Uuid, crate::PaneDecoration>) {
        self.state.panes = panes;
        publish_scene_if_changed(&mut self.state);
        self.publish_read_model();
    }

    fn notify_pane(&mut self, event: &PaneEvent) {
        let changed = notify_pane_event_direct(&mut self.state, event);
        self.publish_read_model_if(changed);
    }

    /// The loop re-arms (or parks) the animation timer from this.
    fn viewers_changed(&mut self) {
        self.state.unwatched = !self.shared.watched();
    }

    fn handle_command(&mut self, command: DecorationEngineCommand) {
        match command {
            DecorationEngineCommand::Retire { reply } => {
                self.retire();
                let _ = reply.send(());
            }
            DecorationEngineCommand::LayoutAndFocus {
                snapshot,
                focused,
                reply,
            } => {
                self.handle_layout_and_focus(&snapshot, focused);
                let _ = reply.send(());
            }
            DecorationEngineCommand::CopyOverrides { panes, reply } => {
                self.copy_overrides(panes);
                let _ = reply.send(());
            }
            DecorationEngineCommand::SetPaneBorder {
                pane_id,
                border,
                reply,
            } => {
                let changed = set_pane_border_direct(&mut self.state, pane_id, border);
                self.publish_read_model_if(changed);
                let _ = reply.send(Ok(()));
            }
            DecorationEngineCommand::SetDefaultBorder { border, reply } => {
                let changed = set_default_border_direct(&mut self.state, border);
                self.publish_read_model_if(changed);
                let _ = reply.send(Ok(()));
            }
            DecorationEngineCommand::DiscardScriptCheckpoint { reply } => {
                self.state.script_checkpoint = None;
                self.state.script_checkpoint_started = None;
                let _ = reply.send(Ok(()));
            }
            DecorationEngineCommand::ScriptCheckpoint { restore, reply } => {
                let result = self.handle_script_checkpoint(restore);
                let _ = reply.send(result);
            }
            DecorationEngineCommand::ApplyThemeExtension {
                toml_text,
                config_dir_candidates,
                script_host_access,
                reply,
            } => {
                let outcome =
                    self.apply_theme(&toml_text, &config_dir_candidates, &script_host_access);
                let _ = reply.send(outcome);
            }
            DecorationEngineCommand::NotifyPaneEvent { event, reply } => {
                self.notify_pane(&event);
                let _ = reply.send(Ok(()));
            }
            DecorationEngineCommand::AttachInput {
                event,
                enqueued_at,
                reply,
            } => self.handle_attach_input_command(*event, enqueued_at, &reply),
            DecorationEngineCommand::PaneEvent(event) => self.notify_pane(&event),
            DecorationEngineCommand::FocusSnapshot(snapshot) => {
                let changed = apply_focus_state_map(&mut self.state, &snapshot);
                self.publish_read_model_if(changed);
            }
            DecorationEngineCommand::AttachLayoutSnapshot(snapshot) => {
                let changed = apply_attach_layout_snapshot(&mut self.state, &snapshot);
                self.publish_read_model_if(changed);
            }
            DecorationEngineCommand::VisualProjection(projection) => {
                let changed = apply_visual_projection_batch(&mut self.state, &projection);
                self.publish_read_model_if(changed);
            }
            DecorationEngineCommand::ScriptJsonEvent {
                event,
                snapshot,
                generation,
                reply,
            } => {
                let accepted =
                    enqueue_script_json_event_direct(&mut self.state, &event, snapshot, generation);
                self.publish_read_model_if(accepted);
                if let Some(reply) = reply {
                    let _ = reply.send(accepted);
                }
            }
            DecorationEngineCommand::PublishInitialScene { reply } => {
                publish_scene_if_changed(&mut self.state);
                self.publish_read_model();
                let _ = reply.send(());
            }
            DecorationEngineCommand::ViewersChanged => self.viewers_changed(),
            #[cfg(test)]
            DecorationEngineCommand::WithState { f, reply } => {
                f(&mut self.state);
                self.next_animation_tick = None;
                self.publish_read_model();
                let _ = reply.send(());
            }
        }
    }

    fn handle_attach_input_command(
        &mut self,
        event: AttachInputEvent,
        enqueued_at: Instant,
        reply: &switchy_thread::sync::mpsc::Sender<AttachInputResult>,
    ) {
        let queue_wait = enqueued_at.elapsed();
        if queue_wait >= INPUT_QUEUE_WAIT_WARN {
            switchy_log::warn!(
                hook_id = %event.hook_id,
                event_kind = %event.event_kind,
                phase = %event.phase,
                queue_wait_ms = queue_wait.as_millis(),
                "decoration input waited behind decoration engine work"
            );
        }
        let started_at = Instant::now();
        let result = handle_attach_input_event(&mut self.state, event);
        let execution = started_at.elapsed();
        if execution >= INPUT_EXECUTION_WARN {
            switchy_log::warn!(
                execution_ms = execution.as_millis(),
                "decoration input script handling exceeded latency budget"
            );
        }
        let dirty = result.dirty;
        let _ = reply.send(result);
        self.publish_read_model_if(dirty);
    }

    fn publish_read_model_if(&mut self, changed: bool) {
        if changed {
            self.publish_read_model();
        }
    }

    fn publish_read_model(&mut self) {
        self.shared.sync_read_model_from_state(&mut self.state);
    }
}

pub(crate) async fn send_engine_command<T: Send + 'static>(
    state: &SharedState,
    build: impl FnOnce(switchy_async::sync::oneshot::Sender<T>) -> DecorationEngineCommand,
) -> Option<T> {
    ensure_decoration_engine(state);
    let tx = state.command_tx()?;
    let (reply, rx) = switchy_async::sync::oneshot::channel();
    let command = build(reply);
    if bmux_plugin_sdk::rt::runtime_available() {
        // A full command queue blocks the send: wait for room off the
        // runtime's workers.
        bmux_plugin_sdk::rt::spawn_blocking_named("decoration.engine-send", move || {
            tx.send(command).ok()
        })
        .await
        .ok()
        .flatten()?;
    } else {
        tx.send(command).ok()?;
    }
    rx.await.ok()
}

pub(crate) fn send_engine_command_blocking<T: Send + 'static>(
    state: &SharedState,
    build: impl FnOnce(switchy_async::sync::oneshot::Sender<T>) -> DecorationEngineCommand,
) -> Option<T> {
    ensure_decoration_engine(state);
    let tx = state.command_tx()?;
    let (reply, rx) = switchy_async::sync::oneshot::channel();
    tx.send(build(reply)).ok()?;
    recv_engine_reply_blocking(rx)
}

pub(crate) enum SoftInputReply {
    Replied(AttachInputResult),
    Deferred,
    QueueFull,
    Unavailable,
}

pub(crate) fn send_attach_input_soft(
    state: &SharedState,
    event: AttachInputEvent,
    timeout: Duration,
) -> SoftInputReply {
    ensure_decoration_engine(state);
    let Some(tx) = state.command_tx() else {
        return SoftInputReply::Unavailable;
    };
    let (reply, rx) = switchy_thread::sync::mpsc::channel();
    let command = DecorationEngineCommand::AttachInput {
        event: Box::new(event),
        enqueued_at: Instant::now(),
        reply,
    };
    match tx.try_send(command) {
        Ok(()) => {}
        Err(switchy_thread::sync::mpsc::TrySendError::Full(_)) => return SoftInputReply::QueueFull,
        Err(switchy_thread::sync::mpsc::TrySendError::Disconnected(_)) => {
            return SoftInputReply::Unavailable;
        }
    }
    match rx.recv_timeout(timeout) {
        Ok(result) => SoftInputReply::Replied(result),
        Err(switchy_thread::sync::mpsc::RecvTimeoutError::Timeout) => SoftInputReply::Deferred,
        Err(switchy_thread::sync::mpsc::RecvTimeoutError::Disconnected) => {
            SoftInputReply::Unavailable
        }
    }
}

fn recv_engine_reply_blocking<T: Send + 'static>(
    rx: switchy_async::sync::oneshot::Receiver<T>,
) -> Option<T> {
    // A blocking receive is refused inside the runtime's context; wait on a
    // thread of its own there.
    if bmux_plugin_sdk::rt::runtime_available() {
        return switchy_thread::thread::spawn(move || rx.blocking_recv().ok())
            .join()
            .ok()
            .flatten();
    }
    rx.blocking_recv().ok()
}

pub(crate) fn send_engine_fire_and_forget(
    state: &SharedState,
    command: DecorationEngineCommand,
) -> bool {
    ensure_decoration_engine(state);
    state
        .command_tx()
        .and_then(|tx| tx.try_send(command).ok())
        .is_some()
}

pub(crate) fn ensure_decoration_engine(shared: &SharedState) {
    if shared.command_tx().is_some() {
        return;
    }
    let (tx, rx) = switchy_thread::sync::mpsc::sync_channel(ENGINE_COMMAND_BUFFER);
    let engine = DecorationEngine::new(shared.clone(), rx);
    let spawn_result = switchy_thread::thread::Builder::new()
        .name("decoration.engine".to_string())
        .spawn(move || engine.run());
    if spawn_result.is_err() {
        switchy_log::error!("decoration engine worker failed to spawn");
        return;
    }
    let _ = shared.set_command_tx(tx);
}

pub(crate) fn animation_driver_policy(state: &State) -> AnimationDriverPolicy {
    AnimationDriverPolicy {
        hz: state.animation_hz,
        generation: state.animation_generation,
    }
}

fn animation_enabled(state: &State) -> bool {
    has_active_animation_demand(state)
}

fn animation_period(state: &State) -> Duration {
    let hz = state.animation_hz.filter(|hz| *hz > 0).unwrap_or(1);
    Duration::from_micros((1_000_000u64 / u64::from(hz)).max(1)).max(ANIMATION_TIMER_FLOOR)
}

pub(crate) fn run_animation_tick_if_current(
    state: &mut State,
    policy: AnimationDriverPolicy,
) -> bool {
    if animation_driver_policy(state) != policy || !has_active_animation_demand(state) {
        return false;
    }
    publish_scene_if_changed(state);
    true
}

#[cfg(test)]
pub(crate) fn with_engine_state<R: Send + 'static>(
    shared: &SharedState,
    f: impl FnOnce(&mut State) -> R + Send + 'static,
) -> R {
    use std::sync::Arc;
    use switchy_thread::sync::Mutex;

    let result = Arc::new(Mutex::new(None));
    let result_for_command = Arc::clone(&result);
    let (done_tx, done_rx) = switchy_async::sync::oneshot::channel();
    let command = DecorationEngineCommand::WithState {
        f: Box::new(move |state| {
            if let Ok(mut guard) = result_for_command.lock() {
                *guard = Some(f(state));
            }
        }),
        reply: done_tx,
    };
    assert!(
        send_engine_fire_and_forget(shared, command),
        "decoration engine is unavailable"
    );
    recv_engine_reply_blocking(done_rx).expect("engine state command replied");
    let mut guard = result.lock().expect("result lock");
    guard.take().expect("engine state command produced result")
}
