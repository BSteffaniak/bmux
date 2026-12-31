//! bmux decoration plugin.
//!
//! Owns pane visual chrome: borders, focus highlighting, status
//! badges. Publishes a [`bmux_scene_protocol::scene_protocol::DecorationScene`]
//! through the typed plugin event bus whenever its internal state
//! changes. The scene is the authoritative source for each surface's
//! `content_rect` and any paint commands layered around the PTY
//! content; core consumes it during frame assembly.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic)]
#![allow(clippy::module_name_repetitions)]

/// Plugin declaration generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::plugin_manifest! {
        package: {
            schema: ::bmux_decoration_plugin_api::export_schema,
            crate_path: ::bmux_decoration_plugin_api,
        },
        imports: {
            scene: {
                schema: ::bmux_scene_protocol::export_schema,
                crate_path: ::bmux_scene_protocol,
            },
        },
    }
}

mod engine;
mod input;
mod views;

pub mod glyphs;
pub mod scripting;

use std::collections::{BTreeMap, BTreeSet, VecDeque, hash_map::DefaultHasher};
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use switchy_thread::sync::Mutex;
use switchy_time::Instant;

use arc_swap::ArcSwap;
use bmux_clients_plugin_api::clients_visible_v1::Views;
use bmux_decoration_plugin_api::decoration_commands::NotifyError;
use bmux_decoration_plugin_api::decoration_events::{DecorationEvent, PaneEvent};
use bmux_decoration_plugin_api::decoration_state::{
    BorderSpec, BorderStyle, DecorationComponentSpec, DecorationComponentTargetSpec,
    DecorationInputSpec, DecorationThemeExtension, DecorationVisualAdapterSpec, PaneActivity,
    PaneDecoration, PaneGeometry, PaneLifecycle, SetStyleError, ValidationError, ValidationResult,
};
use bmux_plugin::{AttachInputEvent, AttachInputResult, ServiceCaller};
use bmux_plugin_sdk::HostAsyncHandle;
use bmux_plugin_sdk::author::{self, Activation, Call, Declarations, Plugin};
use bmux_plugin_sdk::prelude::*;
use bmux_scene_protocol::scene_animations_v1::PaintPulse;
use bmux_scene_protocol::scene_protocol::{
    BorderGlyphs, Color, DecorationScene, GradientAxis, InputHook, InputHookEndpoint,
    InputHookFilter, InteractiveRegion, NamedColor, PaintCommand, Rect, Style, SurfaceDecoration,
    VisualAdapterRequest,
};
use declaration::provides::decoration_checkpoint_recovery::v1::DecorationCheckpointRecovery;
use declaration::provides::decoration_commands::v1::DecorationCommands;
use declaration::provides::decoration_coordination_v1::v1::DecorationCoordinationV1;
use declaration::provides::decoration_input_hooks::v3::DecorationInputHooks;
use declaration::provides::decoration_state::v1::DecorationState;
use declaration::provides::decoration_view_v1::v1::DecorationViewV1;
use switchy_uuid::Uuid;

#[cfg(test)]
use crate::engine::{AnimationDriverPolicy, run_animation_tick_if_current, with_engine_state};
use crate::engine::{
    DecorationEngineCommand, INPUT_HOOK_SOFT_WAIT, SoftInputReply, ensure_decoration_engine,
    send_attach_input_soft, send_engine_command, send_engine_command_blocking,
    send_engine_fire_and_forget,
};
use crate::scripting::{
    PerfTracker, ScriptBackend, ScriptComponentMessage, ScriptEventDelivery, ScriptEventMessage,
    ScriptHostAccess, ScriptMessage, ScriptRenderMessage, ScriptServiceCall, ScriptServiceGrant,
    bundled_decoration_scripts,
};

/// Reserved decoration component id that represents pane terminal content.
/// Components ordered below this anchor render before the PTY content;
/// components ordered above it render after the PTY content.
const PANE_CONTENT_COMPONENT_ID: &str = "pane.content";
const MAX_ANIMATION_HZ: u16 = 60;
const SCRIPT_INVOKE_TRACE_THRESHOLD: Duration = Duration::from_millis(100);
const SCRIPT_INVOKE_WARN_THRESHOLD: Duration = Duration::from_millis(500);
const SCRIPT_INVOKE_VISIBLE_THRESHOLD: Duration = Duration::from_secs(1);
const SCRIPT_INVOKE_PROMINENT_THRESHOLD: Duration = Duration::from_secs(5);

/// Runtime state for one user-composable decoration component.
struct ScriptComponentRuntime {
    id: String,
    spec: DecorationComponentSpec,
    instance_id: String,
    backend: Option<Arc<dyn ScriptBackend>>,
    script_path: Option<PathBuf>,
    script_source_hash: Option<u64>,
    script_started_at: Option<Instant>,
    script_frame: u64,
    script_perf: Option<PerfTracker>,
    script_events: VecDeque<ScriptEventMessage>,
}

struct CompiledScriptInstance {
    backend: Option<Arc<dyn ScriptBackend>>,
    script_path: Option<PathBuf>,
    script_source_hash: Option<u64>,
    script_started_at: Option<Instant>,
}

impl std::fmt::Debug for ScriptComponentRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScriptComponentRuntime")
            .field("id", &self.id)
            .field("spec", &self.spec)
            .field("instance_id", &self.instance_id)
            .field("script_path", &self.script_path)
            .field("script_source_hash", &self.script_source_hash)
            .field("script_frame", &self.script_frame)
            .finish_non_exhaustive()
    }
}

/// In-memory state store.
#[derive(Default)]
struct State {
    /// Private scenes never enter the activation's plugin bus.
    recipient: Option<Uuid>,
    /// The colour pulses of the scene built last (`build_scene`), and those
    /// last pushed to the view's client: renderers run them by themselves.
    built_pulses: BTreeMap<Uuid, Vec<PaintPulse>>,
    published_pulses: Option<BTreeMap<Uuid, Vec<PaintPulse>>>,
    /// Nobody can see what this runtime decorates (the clients plugin's
    /// `clients-visible-v1`): animation ticks pause until someone can.
    unseen: bool,
    /// The bus this activation was handed; `None` publishes nothing.
    events: Option<Arc<bmux_plugin::EventBus>>,
    /// The activation's scene host (the host wire sink that delivers
    /// private scenes); `None` before activation or without one.
    scene_host: Option<Arc<views::SceneHost>>,
    /// Revision source shared by every view runtime of one plugin instance,
    /// so a connection's replacement lifetime never reuses a revision.
    scene_revisions: Arc<switchy_thread::sync::atomic::AtomicU64>,
    hook_scope: u64,
    /// Per-pane overrides. Panes without an override fall through to
    /// [`State::default_border`].
    panes: BTreeMap<Uuid, PaneDecoration>,
    /// Per-surface live geometry observed from the attach runtime.
    ///
    /// Keys are attach surface ids, not pane ids. Tiled pane surfaces usually use
    /// the pane id as their surface id, but floating panes have distinct surface
    /// ids while still pointing at a pane-backed PTY.
    geometry: BTreeMap<Uuid, PaneGeometry>,
    /// Visible pane-backed surface ids in attach layout order. Target selectors
    /// use this for stable visible-index matching and script payload ordering.
    visible_surface_order: Vec<Uuid>,
    /// Per-pane focus/zoom/lifecycle. Kept separate from
    /// `panes` (style) so mutators don't have to allocate a
    /// `PaneDecoration` row just to flip a focus bit.
    activity: BTreeMap<Uuid, PaneActivity>,
    /// Global default, used for any pane without a specific override.
    /// `BorderStyle` has `@default ascii` in the BPDL schema, so
    /// `BorderStyle::default()` yields `BorderStyle::Ascii`.
    default_border: BorderStyle,
    /// Monotonic revision counter for published decoration scenes.
    /// Incremented only when generated scene output changes so consumers
    /// can discard stale snapshots cheaply without repainting no-op ticks.
    scene_revision: u64,
    /// Last generated scene output that was published on the retained bus.
    /// The revision field is ignored when comparing future scene output.
    last_published_scene: Option<DecorationScene>,
    /// Currently-loaded extension supplied through `theme-extension:apply`;
    /// `None` means "no extension observed; paint with built-in ASCII defaults".
    current_theme: Option<DecorationThemeExtension>,
    /// Detached script state retained for one preview transaction.
    script_checkpoint: Option<Box<State>>,
    script_checkpoint_started: Option<Instant>,
    /// Compiled legacy decoration script, if any. `None` means the theme
    /// did not request a top-level script, or scripting was disabled at build
    /// time, or compilation failed (the loader logs the failure).
    script_backend: Option<Box<dyn ScriptBackend>>,
    /// Display path of the active script (used for perf + error
    /// messages). `None` when no script is loaded.
    script_path: Option<PathBuf>,
    /// Fingerprint of the active script source. Used to preserve the
    /// live Lua VM when a theme preview and final selection apply the
    /// same script back-to-back.
    script_source_hash: Option<u64>,
    /// Monotonic start instant used to populate render-message `time_ms`.
    /// Set when the first script is installed so relative timings are
    /// stable across reloads.
    script_started_at: Option<Instant>,
    /// Monotonic frame counter passed to the script each invocation.
    script_frame: u64,
    /// Optional perf tracker that emits a `WARN` log when the script's
    /// P95 invoke time drifts above the threshold.
    script_perf: Option<PerfTracker>,
    /// Pending event messages to deliver into the Lua VM before the next render.
    script_events: VecDeque<ScriptEventMessage>,
    /// External plugin event kinds the active script asked to receive.
    script_event_subscriptions: Vec<String>,
    /// Named user-composable decoration components exported by the active
    /// theme stack. These run after the static border and legacy script path,
    /// ordered by their relative `above` / `below` constraints.
    script_components: BTreeMap<String, ScriptComponentRuntime>,
    /// Monotonic generation used to stop stale subscription threads
    /// after a theme/script reload.
    script_subscription_generation: u64,
    /// Latest attach-local visual adapter metadata, keyed by request id.
    visual_projections: BTreeMap<String, serde_json::Value>,
    /// Latest attach-local visual adapter byte payloads, keyed by request id.
    visual_projection_bytes: BTreeMap<String, Arc<[u8]>>,
    /// Authoritative attach-local visual adapter metadata keyed by request id,
    /// then surface id. `visual_projections` keeps the latest entry per request
    /// as a compatibility/convenience view for focused-pane consumers.
    visual_projection_surfaces: BTreeMap<String, BTreeMap<String, serde_json::Value>>,
    /// Authoritative attach-local visual adapter byte payloads keyed by request
    /// id, then surface id.
    visual_projection_surface_bytes: BTreeMap<String, BTreeMap<String, Arc<[u8]>>>,
    /// Active animation tick rate. Threads exit when this value changes.
    animation_hz: Option<u16>,
    /// Monotonic token invalidating stale animation tick threads across
    /// theme reapplies, including reapplies that keep the same tick rate.
    animation_generation: u64,
    /// Diagnostic flag flipped on the first frame where the script was
    /// actually invoked against at least one pane's geometry. Paired
    /// with a one-shot info log so we can confirm the full
    /// load-compile-geometry-invoke chain during debugging. Reset on
    /// plugin activation (implicit via `State::default`).
    script_first_invoke_logged: bool,
}

impl std::fmt::Debug for State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // `Box<dyn ScriptBackend>` is not `Debug`, so derive(Debug) is
        // off. We still want inspector-friendly output for the rest.
        f.debug_struct("State")
            .field("panes", &self.panes)
            .field("geometry", &self.geometry)
            .field("visible_surface_order", &self.visible_surface_order)
            .field("activity", &self.activity)
            .field("default_border", &self.default_border)
            .field("scene_revision", &self.scene_revision)
            .field("current_theme", &self.current_theme)
            .field("script_path", &self.script_path)
            .field("script_source_hash", &self.script_source_hash)
            .field("script_frame", &self.script_frame)
            .field(
                "script_components",
                &self.script_components.keys().collect::<Vec<_>>(),
            )
            .field("animation_hz", &self.animation_hz)
            .field("animation_generation", &self.animation_generation)
            .finish_non_exhaustive()
    }
}

impl State {
    /// Borrow-or-create activity for `pane_id`. Caller must publish the scene
    /// when they observe a change.
    fn activity_mut(&mut self, pane_id: Uuid) -> &mut PaneActivity {
        self.activity
            .entry(pane_id)
            .or_insert_with(|| PaneActivity {
                pane_id,
                focused: false,
                zoomed: false,
                status: PaneLifecycle::Running,
            })
    }

    /// Mirror `activity.focused` into the per-pane `PaneDecoration`
    /// override row so consumers reading the decoration struct see a
    /// consistent value. Does NOT create an override row if none
    /// exists (keeps the "default decoration" answer stable).
    fn sync_focused_mirror(&mut self, pane_id: Uuid, focused: bool) {
        if let Some(entry) = self.panes.get_mut(&pane_id) {
            entry.focused = focused;
        }
    }
}

#[derive(Clone, Debug)]
struct DecorationReadModel {
    panes: BTreeMap<Uuid, PaneDecoration>,
    geometry: BTreeMap<Uuid, PaneGeometry>,
    activity: BTreeMap<Uuid, PaneActivity>,
    default_border: BorderStyle,
    current_theme: Option<DecorationThemeExtension>,
    scene: DecorationScene,
}

impl Default for DecorationReadModel {
    fn default() -> Self {
        Self {
            panes: BTreeMap::new(),
            geometry: BTreeMap::new(),
            activity: BTreeMap::new(),
            default_border: BorderStyle::default(),
            current_theme: None,
            scene: empty_scene(),
        }
    }
}

struct DecorationRuntime {
    command_tx: Mutex<Option<switchy_thread::sync::mpsc::SyncSender<DecorationEngineCommand>>>,
    read_model: ArcSwap<DecorationReadModel>,
    host_async_handle: Mutex<Option<HostAsyncHandle>>,
    /// The host runtime captured at activation. The engine runs on its own
    /// thread, outside any runtime context, and enters it so tasks it spawns
    /// (script event subscriptions) actually start.
    async_runtime: Mutex<Option<bmux_plugin_sdk::rt::RuntimeContext>>,
    /// This activation's event bus, set at activation.
    events: Mutex<Option<Arc<bmux_plugin::EventBus>>>,
    /// This activation's scene host, set at activation.
    scene_host: Mutex<Option<Arc<views::SceneHost>>>,
    /// Private-scene revision source shared with this instance's views.
    scene_revisions: Arc<switchy_thread::sync::atomic::AtomicU64>,
    recipient: Option<Uuid>,
    /// Whose window can be seen, as the clients plugin last published it;
    /// shared by an instance's runtimes. `None` (no clients plugin) counts
    /// everyone as seen.
    views: Arc<switchy_thread::sync::RwLock<Option<Arc<Views>>>>,
    hook_scope: u64,
    stopped: switchy_async::sync::watch::Sender<bool>,
    subscription_generation: switchy_async::sync::watch::Sender<u64>,
    #[cfg(test)]
    active_subscriptions: switchy_thread::sync::atomic::AtomicUsize,
}

/// A fresh namespace for one runtime's input hook ids. Only uniqueness
/// matters, so it is drawn at random rather than from a process counter.
fn next_hook_scope() -> u64 {
    switchy_random::Rng::new().next_u64()
}

impl Default for DecorationRuntime {
    fn default() -> Self {
        Self {
            command_tx: Mutex::new(None),
            read_model: ArcSwap::from_pointee(DecorationReadModel::default()),
            host_async_handle: Mutex::new(None),
            async_runtime: Mutex::new(None),
            events: Mutex::new(None),
            scene_host: Mutex::new(None),
            scene_revisions: Arc::default(),
            recipient: None,
            views: Arc::default(),
            hook_scope: next_hook_scope(),
            stopped: switchy_async::sync::watch::channel(false).0,
            subscription_generation: switchy_async::sync::watch::channel(0).0,
            #[cfg(test)]
            active_subscriptions: switchy_thread::sync::atomic::AtomicUsize::new(0),
        }
    }
}

/// Shared decoration runtime handle.
///
/// Production callers never own or lock [`State`] directly. They either send
/// commands to the decoration engine or read the latest projected
/// [`DecorationReadModel`].
#[derive(Clone, Default)]
struct SharedState {
    runtime: Arc<DecorationRuntime>,
}

impl SharedState {
    fn new() -> Self {
        Self::default()
    }

    fn command_tx(
        &self,
    ) -> Option<switchy_thread::sync::mpsc::SyncSender<DecorationEngineCommand>> {
        self.runtime
            .command_tx
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
    }

    fn set_command_tx(
        &self,
        tx: switchy_thread::sync::mpsc::SyncSender<DecorationEngineCommand>,
    ) -> bool {
        let Ok(mut guard) = self.runtime.command_tx.lock() else {
            return false;
        };
        if guard.is_some() {
            return false;
        }
        *guard = Some(tx);
        true
    }

    fn set_host_async_handle(&self, handle: HostAsyncHandle) {
        if let Ok(mut guard) = self.runtime.host_async_handle.lock() {
            *guard = Some(handle);
        }
    }

    fn set_async_runtime(&self, handle: Option<bmux_plugin_sdk::rt::RuntimeContext>) {
        if let Ok(mut guard) = self.runtime.async_runtime.lock() {
            *guard = handle;
        }
    }

    fn async_runtime(&self) -> Option<bmux_plugin_sdk::rt::RuntimeContext> {
        self.runtime
            .async_runtime
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
    }

    /// Copy the task scope and runtime of `parent` (a view inherits its
    /// instance's).
    fn inherit_async_context(&self, parent: &Self) {
        if let Some(handle) = parent.host_async_handle() {
            self.set_host_async_handle(handle);
        }
        self.set_async_runtime(parent.async_runtime());
    }

    fn set_events(&self, events: Option<Arc<bmux_plugin::EventBus>>) {
        if let Ok(mut guard) = self.runtime.events.lock() {
            *guard = events;
        }
    }

    fn set_scene_host(&self, host: Option<Arc<views::SceneHost>>) {
        if let Ok(mut guard) = self.runtime.scene_host.lock() {
            *guard = host;
        }
    }

    fn scene_host(&self) -> Option<Arc<views::SceneHost>> {
        self.runtime
            .scene_host
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
    }

    fn events(&self) -> Option<Arc<bmux_plugin::EventBus>> {
        self.runtime
            .events
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
    }

    fn host_async_handle(&self) -> Option<HostAsyncHandle> {
        self.runtime
            .host_async_handle
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
    }

    fn read_model<R>(&self, f: impl FnOnce(&DecorationReadModel) -> R) -> R {
        let model = self.runtime.read_model.load();
        f(&model)
    }

    fn sync_read_model_from_state(&self, state: &mut State) {
        self.runtime
            .read_model
            .store(Arc::new(read_model_from_state(state)));
    }

    #[cfg(test)]
    fn with_state<R: Send + 'static>(&self, f: impl FnOnce(&mut State) -> R + Send + 'static) -> R {
        with_engine_state(self, f)
    }
}

fn read_model_from_state(state: &mut State) -> DecorationReadModel {
    DecorationReadModel {
        panes: state.panes.clone(),
        geometry: state.geometry.clone(),
        activity: state.activity.clone(),
        default_border: state.default_border,
        current_theme: state.current_theme.clone(),
        scene: scene_snapshot_from_state(state),
    }
}

fn pane_decoration_from_read_model(model: &DecorationReadModel, pane_id: Uuid) -> PaneDecoration {
    model.panes.get(&pane_id).cloned().unwrap_or_else(|| {
        let focused = model.activity.get(&pane_id).is_some_and(|a| a.focused);
        default_pane_decoration(pane_id, model.default_border, focused)
    })
}

fn geometry_for_pane_read_model(
    model: &DecorationReadModel,
    pane_id: Uuid,
) -> Option<PaneGeometry> {
    model
        .geometry
        .values()
        .find(|geometry| geometry.pane_id == pane_id)
        .cloned()
}

// Direct mutation helper for engine dispatch, pre-engine fallback paths, and
// tests. Normal post-activation runtime mutations should enter through
// `DecorationEngineCommand`.
fn set_pane_border_direct(state: &mut State, pane_id: Uuid, border: BorderStyle) -> bool {
    let focused = state.activity.get(&pane_id).is_some_and(|a| a.focused);
    let had_entry = state.panes.contains_key(&pane_id);
    let entry = state
        .panes
        .entry(pane_id)
        .or_insert_with(|| default_pane_decoration(pane_id, border, focused));
    if had_entry && entry.border == border && entry.focused == focused {
        return false;
    }
    entry.border = border;
    entry.focused = focused;
    publish_scene_if_changed(state);
    true
}

// Direct mutation helper for engine dispatch, pre-engine fallback paths, and
// tests. Normal post-activation runtime mutations should enter through
// `DecorationEngineCommand`.
fn set_default_border_direct(state: &mut State, border: BorderStyle) -> bool {
    if state.default_border == border {
        return false;
    }
    state.default_border = border;
    publish_scene_if_changed(state);
    true
}

// Direct mutation helper for engine dispatch, pre-engine fallback paths, and
// tests. Normal post-activation runtime mutations should enter through
// `DecorationEngineCommand`.
fn notify_pane_event_direct(state: &mut State, event: &PaneEvent) -> bool {
    apply_pane_event(state, event)
}

fn handle_attach_input_event(state: &mut State, event: AttachInputEvent) -> AttachInputResult {
    let mut result = AttachInputResult::default();
    let message = ScriptMessage::Input(event);
    let mut invoked_instances = BTreeSet::<String>::new();
    let frame_budget = animation_frame_budget(state.animation_hz);
    if state
        .current_theme
        .as_ref()
        .and_then(|theme| theme.input.as_ref())
        .is_some()
        && let Some(backend) = state.script_backend.as_ref()
    {
        match backend.invoke(&message) {
            Ok(outcome) => {
                merge_attach_input_result(&mut result, outcome.input_result);
                record_script_perf(state, "input", outcome.duration);
            }
            Err(error) => {
                switchy_log::warn!(target: "decoration.script", error = %error, "decoration script input invocation failed");
            }
        }
    }

    for component in state.script_components.values_mut() {
        if component.spec.input.is_none() {
            continue;
        }
        let Some(backend) = component.backend.as_ref() else {
            continue;
        };
        if !invoked_instances.insert(component.instance_id.clone()) {
            continue;
        }
        match backend.invoke(&message) {
            Ok(outcome) => {
                merge_attach_input_result(&mut result, outcome.input_result);
                record_component_script_perf(component, "input", outcome.duration, frame_budget);
            }
            Err(error) => {
                switchy_log::warn!(
                    target: "decoration.script",
                    component_id = %component.id,
                    error = %error,
                    "decoration component input invocation failed",
                );
            }
        }
    }

    result
}

fn merge_attach_input_result(result: &mut AttachInputResult, next: Option<AttachInputResult>) {
    let Some(next) = next else {
        return;
    };
    result.consumed |= next.consumed;
    result.capture_pointer |= next.capture_pointer;
    result.release_capture |= next.release_capture;
    result.dirty |= next.dirty;
    if result.status_message.is_none() {
        result.status_message = next.status_message;
    }
    for key in next.capture_keyboard {
        if !result
            .capture_keyboard
            .iter()
            .any(|existing| existing == &key)
        {
            result.capture_keyboard.push(key);
        }
    }
}

/// Apply a [`PaneEvent`] to the shared state. Pulled out so both the
/// typed `notify_pane_event` command and the event-bus subscriber
/// can share the same mutation path.
fn apply_pane_event(state: &mut State, event: &PaneEvent) -> bool {
    let mut changed = false;
    match event {
        PaneEvent::Focused { pane_id } => {
            // Unfocus every other pane so the activity map has a
            // single focused entry at most.
            for (id, act) in &mut state.activity {
                if *id != *pane_id && act.focused {
                    act.focused = false;
                    changed = true;
                }
            }
            let act = state.activity_mut(*pane_id);
            if !act.focused {
                act.focused = true;
                changed = true;
            }
            state.sync_focused_mirror(*pane_id, true);
        }
        PaneEvent::Unfocused { pane_id } => {
            if let Some(act) = state.activity.get_mut(pane_id)
                && act.focused
            {
                act.focused = false;
                changed = true;
            }
            state.sync_focused_mirror(*pane_id, false);
        }
        PaneEvent::Zoomed { pane_id } => {
            let act = state.activity_mut(*pane_id);
            if !act.zoomed {
                act.zoomed = true;
                changed = true;
            }
        }
        PaneEvent::Unzoomed { pane_id } => {
            if let Some(act) = state.activity.get_mut(pane_id)
                && act.zoomed
            {
                act.zoomed = false;
                changed = true;
            }
        }
        PaneEvent::Opened { pane_id, .. } => {
            changed = !state.activity.contains_key(pane_id);
            state.activity_mut(*pane_id);
        }
        PaneEvent::Closed { pane_id } => {
            let panes_removed = state.panes.remove(pane_id).is_some();
            let geometry_len = state.geometry.len();
            state.geometry.retain(|_, geom| geom.pane_id != *pane_id);
            state
                .visible_surface_order
                .retain(|surface_id| state.geometry.contains_key(surface_id));
            let geometry_removed = state.geometry.len() != geometry_len;
            let activity_removed = state.activity.remove(pane_id).is_some();
            changed = panes_removed || geometry_removed || activity_removed;
        }
        PaneEvent::StatusChanged { pane_id, exited } => {
            let status = if *exited {
                PaneLifecycle::Exited
            } else {
                PaneLifecycle::Running
            };
            let act = state.activity_mut(*pane_id);
            if act.status != status {
                act.status = status;
                changed = true;
            }
        }
    }
    if changed {
        publish_scene_if_changed(state);
    }
    changed
}

/// Produce a scene describing the current state of `state`. Pulled
/// out of the plugin's inherent method so the typed
/// [`DecorationStateService::scene_snapshot`] can share the same
/// build logic without re-locking the mutex.
/// Build a [`DecorationScene`] from the plugin's current state.
///
/// The authoritative set of panes is `state.geometry`: every pane the
/// attach runtime has reported gets an explicit `SurfaceDecoration`
/// entry, even when no script is loaded and no per-pane override
/// exists. The paint-command vector for each surface is resolved in
/// priority order:
///
/// 1. If the pane has an explicit override in `state.panes` (set via
///    `set-pane-border` IPC), honour that override's glyph choice.
/// 2. Else if a theme is loaded, pick `focused` / `zoomed` /
///    `unfocused` based on `state.activity` and emit paint commands
///    driven by the theme's [`BorderSpec`].
/// 3. Else emit a built-in default (rounded glyphs, bright-white for
///    the focused pane, white for unfocused).
///
/// After surfaces are pre-populated, `merge_script_paint_commands`
/// runs and layers the active decoration script's paint commands on
/// top at higher `z` values.
fn build_scene(state: &mut State) -> DecorationScene {
    let mut surfaces = BTreeMap::new();
    let surface_ids: Vec<Uuid> = state.geometry.keys().copied().collect();
    for surface_id in surface_ids {
        let Some(geom) = state.geometry.get(&surface_id).cloned() else {
            continue;
        };
        let pane_id = geom.pane_id;
        let (focused, zoomed) = state
            .activity
            .get(&pane_id)
            .map_or((false, false), |a| (a.focused, a.zoomed));
        let rect = geom.rect.clone();
        let content_rect = geom.content_rect.clone();

        let paint_commands = if let Some(override_entry) = state.panes.get(&pane_id) {
            paint_commands_from_override(override_entry.border, focused, &rect)
        } else if let Some(theme) = state.current_theme.as_ref() {
            let spec = theme_border_spec_for(theme, focused, zoomed);
            paint_commands_from_border_spec(spec, &rect)
        } else {
            paint_commands_default(focused, &rect)
        };

        // Every pane with a visible border contributes four
        // interactive regions (one per edge). The attach runtime
        // merges these into the AttachScene's per-surface regions so
        // core mouse dispatch can route border clicks back to the
        // decoration plugin without needing to know anything about
        // decoration internals.
        let interactive_regions = border_interactive_regions(&rect);

        surfaces.insert(
            surface_id,
            SurfaceDecoration {
                surface_id,
                rect,
                content_rect,
                paint_commands,
                before_content_paint_commands: Vec::new(),
                interactive_regions,
            },
        );
    }
    state.built_pulses.clear();
    merge_script_paint_commands(state, &mut surfaces);
    merge_component_paint_commands(state, &mut surfaces);
    DecorationScene {
        revision: state.scene_revision,
        surfaces,
        animation: None,
        input_hooks: input_hooks_for_state(state),
        visual_adapters: visual_adapter_requests_for_state(state),
    }
}

fn geometry_for_pane(state: &State, pane_id: Uuid) -> Option<&PaneGeometry> {
    state
        .geometry
        .values()
        .find(|geometry| geometry.pane_id == pane_id)
}

fn script_pane_payload_for_surface(
    state: &State,
    surface_id: Uuid,
    visible_index: usize,
    component_active: bool,
) -> Option<serde_json::Value> {
    let geom = state.geometry.get(&surface_id)?;
    let pane_id = geom.pane_id;
    let activity = state.activity.get(&pane_id);
    let (focused, zoomed) = activity.map_or((false, false), |a| (a.focused, a.zoomed));
    let status = activity.map_or(PaneLifecycle::Running, |a| a.status);
    let mut payload = serde_json::json!({
        "id": surface_id.to_string(),
        "pane_id": pane_id.to_string(),
        "surface_id": surface_id.to_string(),
        "visible_index": visible_index,
        "rect": rect_json(&geom.rect),
        "content_rect": rect_json(&geom.content_rect),
        "focused": focused,
        "zoomed": zoomed,
        "status": match status {
            PaneLifecycle::Running => "running",
            PaneLifecycle::Exited => "exited",
        },
    });
    if component_active && let serde_json::Value::Object(object) = &mut payload {
        object.insert(
            "component_active".to_string(),
            serde_json::Value::Bool(true),
        );
    }
    Some(payload)
}

fn component_target_matches(
    state: &State,
    target: Option<&DecorationComponentTargetSpec>,
    surface_id: Uuid,
    visible_index: usize,
) -> bool {
    let Some(target) = target else {
        return true;
    };
    let kind = target.kind.trim();
    if kind.eq_ignore_ascii_case("all-panes") || kind.eq_ignore_ascii_case("all") {
        return true;
    }
    let focused = state
        .geometry
        .get(&surface_id)
        .and_then(|geometry| state.activity.get(&geometry.pane_id))
        .is_some_and(|activity| activity.focused);
    if kind.eq_ignore_ascii_case("focused-pane") || kind.eq_ignore_ascii_case("focused") {
        return focused;
    }
    if kind.eq_ignore_ascii_case("unfocused-panes") || kind.eq_ignore_ascii_case("unfocused") {
        return !focused;
    }
    if kind.eq_ignore_ascii_case("visible-index") {
        return target
            .index
            .is_some_and(|index| usize::from(index) == visible_index);
    }
    if kind.eq_ignore_ascii_case("visible-index-mod") {
        let modulo = target.modulo.filter(|value| *value > 0).unwrap_or(1);
        let remainder = target.remainder.unwrap_or(0) % modulo;
        let Ok(index) = u16::try_from(visible_index) else {
            return false;
        };
        return index % modulo == remainder;
    }
    false
}

fn script_visual_payload(state: &State) -> serde_json::Value {
    serde_json::Value::Object(
        state
            .visual_projections
            .iter()
            .map(|(key, value)| {
                let mut value = value.clone();
                if let Some(surfaces) = state.visual_projection_surfaces.get(key)
                    && let serde_json::Value::Object(object) = &mut value
                {
                    object.insert(
                        "surfaces".to_string(),
                        serde_json::Value::Object(
                            surfaces
                                .iter()
                                .map(|(surface_id, metadata)| {
                                    (surface_id.clone(), metadata.clone())
                                })
                                .collect(),
                        ),
                    );
                }
                (key.clone(), value)
            })
            .collect(),
    )
}

fn script_visual_bytes_payload(state: &State) -> BTreeMap<String, Arc<[u8]>> {
    state.visual_projection_bytes.clone()
}

fn script_visual_surface_bytes_payload(
    state: &State,
) -> BTreeMap<String, BTreeMap<String, Arc<[u8]>>> {
    state.visual_projection_surface_bytes.clone()
}

fn rect_json(rect: &Rect) -> serde_json::Value {
    serde_json::json!({
        "x": rect.x,
        "y": rect.y,
        "w": rect.w,
        "h": rect.h,
    })
}

/// Deliver pending script events, invoke one render message, and merge returned
/// surface paint commands. Render messages carry the current panes because pane
/// geometry/activity are render inputs; event messages remain for plugin-defined
/// signals that scripts want to cache independently.
fn merge_script_paint_commands(
    state: &mut State,
    surfaces: &mut BTreeMap<Uuid, SurfaceDecoration>,
) {
    let Some(backend) = state.script_backend.as_ref() else {
        return;
    };
    state.script_frame = state.script_frame.saturating_add(1);
    let is_first_frame = state.script_frame == 1;
    let geometry_count = state.geometry.len();
    let mut invoked = 0_usize;
    let mut commands_merged = 0_usize;

    while let Some(event) = state.script_events.pop_front() {
        invoked += 1;
        let message = ScriptMessage::Event(event);
        let outcome = match backend.invoke(&message) {
            Ok(o) => o,
            Err(e) => {
                switchy_log::warn!(
                    target: "decoration.script",
                    error = %e,
                    "decoration script event invocation failed",
                );
                continue;
            }
        };
        record_script_perf(state, "event", outcome.duration);
    }

    let started_at = state.script_started_at;
    let time_ms = started_at.map_or(0, |started_at| {
        u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX)
    });
    invoked += 1;
    let render = ScriptMessage::Render(ScriptRenderMessage {
        time_ms,
        frame: state.script_frame,
        panes: script_panes_payload(state),
        visual: script_visual_payload(state),
        visual_bytes: script_visual_bytes_payload(state),
        visual_surface_bytes: script_visual_surface_bytes_payload(state),
        component: None,
    });
    let outcome = match backend.invoke(&render) {
        Ok(outcome) => outcome,
        Err(error) => {
            switchy_log::warn!(
                target: "decoration.script",
                error = %error,
                "decoration script render invocation failed",
            );
            return;
        }
    };
    record_script_perf(state, "render", outcome.duration);
    let mut pulses = outcome.pulses;
    for (pane_key, commands) in outcome.surfaces {
        let Ok(pane_id) = pane_key.parse::<Uuid>() else {
            switchy_log::warn!(target: "decoration.script", pane_id = pane_key, "script returned unknown pane id");
            continue;
        };
        commands_merged += commands.len();
        let surface = surfaces
            .entry(pane_id)
            .or_insert_with(|| empty_surface_for(state, pane_id));
        let offset = surface.paint_commands.len();
        surface.paint_commands.extend(commands);
        record_merged_pulses(
            &mut state.built_pulses,
            pane_id,
            pulses.remove(&pane_key),
            offset,
            false,
        );
    }

    if is_first_frame {
        switchy_log::debug!(
            geometry_count = geometry_count,
            invoked = invoked,
            commands_merged = commands_merged,
            "first decoration script merge complete",
        );
    }
    if !state.script_first_invoke_logged && invoked > 0 {
        state.script_first_invoke_logged = true;
        switchy_log::debug!(
            geometry_count = geometry_count,
            invoked = invoked,
            commands_merged = commands_merged,
            "first decoration script invocation with geometry",
        );
    }
}

struct ComponentRenderPassState {
    visual: serde_json::Value,
    visual_bytes: BTreeMap<String, Arc<[u8]>>,
    visual_surface_bytes: BTreeMap<String, BTreeMap<String, Arc<[u8]>>>,
    instance_frames: BTreeMap<String, (u64, u64)>,
    event_instances: BTreeSet<String>,
}

fn merge_component_paint_commands(
    state: &mut State,
    surfaces: &mut BTreeMap<Uuid, SurfaceDecoration>,
) {
    let order = ordered_enabled_component_ids(state);
    let visual = script_visual_payload(state);
    let visual_bytes = script_visual_bytes_payload(state);
    let visual_surface_bytes = script_visual_surface_bytes_payload(state);
    let mut pass = ComponentRenderPassState {
        visual,
        visual_bytes,
        visual_surface_bytes,
        instance_frames: BTreeMap::new(),
        event_instances: BTreeSet::new(),
    };
    for (index, component_id) in order.iter().enumerate() {
        if component_id == PANE_CONTENT_COMPONENT_ID {
            continue;
        }
        let below_pane_content = order
            .iter()
            .position(|id| id == component_id)
            .zip(order.iter().position(|id| id == PANE_CONTENT_COMPONENT_ID))
            .is_some_and(|(component_index, content_index)| component_index < content_index);
        merge_component_paint_commands_for_id(
            state,
            surfaces,
            component_id,
            index,
            below_pane_content,
            &mut pass,
        );
    }
}

fn merge_component_paint_commands_for_id(
    state: &mut State,
    surfaces: &mut BTreeMap<Uuid, SurfaceDecoration>,
    component_id: &str,
    order_index: usize,
    below_pane_content: bool,
    pass: &mut ComponentRenderPassState,
) {
    let target = state
        .script_components
        .get(component_id)
        .and_then(|component| component.spec.target.clone());
    let panes = script_panes_payload_for_component(state, target.as_ref());
    let frame_budget = animation_frame_budget(state.animation_hz);
    let Some(component) = state.script_components.get_mut(component_id) else {
        return;
    };
    if target.is_some() && json_array_is_empty(&panes) && component.script_events.is_empty() {
        return;
    }
    let Some(backend) = component.backend.as_ref() else {
        return;
    };
    if pass.event_instances.insert(component.instance_id.clone()) {
        while let Some(event) = component.script_events.pop_front() {
            let message = ScriptMessage::Event(event);
            let outcome = match backend.invoke(&message) {
                Ok(outcome) => outcome,
                Err(error) => {
                    switchy_log::warn!(
                        target: "decoration.script",
                        component_id,
                        error = %error,
                        "decoration component event invocation failed",
                    );
                    continue;
                }
            };
            record_component_script_perf(component, "event", outcome.duration, frame_budget);
        }
    } else {
        component.script_events.clear();
    }

    let (frame, time_ms) =
        if let Some((frame, time_ms)) = pass.instance_frames.get(&component.instance_id).copied() {
            (frame, time_ms)
        } else {
            component.script_frame = component.script_frame.saturating_add(1);
            let time_ms = component.script_started_at.map_or(0, |started_at| {
                u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX)
            });
            let frame = component.script_frame;
            pass.instance_frames
                .insert(component.instance_id.clone(), (frame, time_ms));
            (frame, time_ms)
        };
    let render = ScriptMessage::Render(ScriptRenderMessage {
        time_ms,
        frame,
        panes,
        visual: pass.visual.clone(),
        visual_bytes: pass.visual_bytes.clone(),
        visual_surface_bytes: pass.visual_surface_bytes.clone(),
        component: Some(ScriptComponentMessage {
            id: component.id.clone(),
            entrypoint: component.spec.entrypoint.clone(),
            settings: component_settings_json(&component.spec),
        }),
    });
    let outcome = match backend.invoke(&render) {
        Ok(outcome) => outcome,
        Err(error) => {
            switchy_log::warn!(
                target: "decoration.script",
                component_id,
                error = %error,
                "decoration component render invocation failed",
            );
            return;
        }
    };
    record_component_script_perf(component, "render", outcome.duration, frame_budget);
    let mut pulses = outcome.pulses;
    for (pane_key, mut commands) in outcome.surfaces {
        let Ok(pane_id) = pane_key.parse::<Uuid>() else {
            switchy_log::warn!(target: "decoration.script", pane_id = pane_key, component_id, "component returned unknown pane id");
            continue;
        };
        normalize_component_command_z(&mut commands, order_index);
        let surface = surfaces
            .entry(pane_id)
            .or_insert_with(|| empty_surface_for(state, pane_id));
        let list = if below_pane_content {
            &mut surface.before_content_paint_commands
        } else {
            &mut surface.paint_commands
        };
        let offset = list.len();
        list.extend(commands);
        record_merged_pulses(
            &mut state.built_pulses,
            pane_id,
            pulses.remove(&pane_key),
            offset,
            below_pane_content,
        );
    }
}

/// Record a script's pulses for the commands it added to a surface's list at
/// `offset` (its before-content list when `before_content`).
fn record_merged_pulses(
    built: &mut BTreeMap<Uuid, Vec<PaintPulse>>,
    surface_id: Uuid,
    pulses: Option<Vec<PaintPulse>>,
    offset: usize,
    before_content: bool,
) {
    let Some(pulses) = pulses.filter(|pulses| !pulses.is_empty()) else {
        return;
    };
    let offset = u32::try_from(offset).unwrap_or(u32::MAX);
    built
        .entry(surface_id)
        .or_default()
        .extend(pulses.into_iter().map(|pulse| PaintPulse {
            before_content,
            index: pulse.index.saturating_add(offset),
            pulse: pulse.pulse,
        }));
}

fn json_array_is_empty(value: &serde_json::Value) -> bool {
    value.as_array().is_some_and(Vec::is_empty)
}

fn component_settings_json(spec: &DecorationComponentSpec) -> serde_json::Value {
    serde_json::Value::Object(spec.settings.as_ref().map_or_default(|settings| {
        settings
            .iter()
            .map(|(key, value)| (key.clone(), serde_json::Value::String(value.clone())))
            .collect()
    }))
}

fn record_component_script_perf(
    component: &ScriptComponentRuntime,
    invoke_kind: &str,
    duration: Duration,
    frame_budget: Option<Duration>,
) {
    record_script_invoke_health(
        invoke_kind,
        Some(component.id.as_str()),
        component.script_path.as_ref(),
        duration,
        frame_budget,
    );
    if let Some(tracker) = component.script_perf.as_ref()
        && let Some(msg) = tracker.record(duration)
    {
        switchy_log::warn!(target: "decoration.script", component_id = %component.id, "{msg}");
    }
}

fn ordered_enabled_component_ids(state: &State) -> Vec<String> {
    let mut enabled = state
        .script_components
        .iter()
        .filter(|(_, component)| component_enabled(&component.spec))
        .map(|(id, _)| id.clone())
        .collect::<BTreeSet<_>>();
    enabled.insert(PANE_CONTENT_COMPONENT_ID.to_string());
    let mut incoming = enabled
        .iter()
        .map(|id| (id.clone(), BTreeSet::<String>::new()))
        .collect::<BTreeMap<_, _>>();
    let mut outgoing = enabled
        .iter()
        .map(|id| (id.clone(), BTreeSet::<String>::new()))
        .collect::<BTreeMap<_, _>>();

    for id in &enabled {
        let Some(component) = state.script_components.get(id) else {
            continue;
        };
        for target in component.spec.above.as_deref().unwrap_or_default() {
            if enabled.contains(target) {
                add_component_order_edge(target, id, &mut incoming, &mut outgoing);
            }
        }
        for target in component.spec.below.as_deref().unwrap_or_default() {
            if enabled.contains(target) {
                add_component_order_edge(id, target, &mut incoming, &mut outgoing);
            }
        }
    }

    let mut ready = incoming
        .iter()
        .filter(|(_, deps)| deps.is_empty())
        .map(|(id, _)| id.clone())
        .collect::<BTreeSet<_>>();
    let mut ordered = Vec::with_capacity(enabled.len());
    while let Some(id) = pop_next_component_id(&mut ready) {
        ordered.push(id.clone());
        let dependents = outgoing.remove(&id).unwrap_or_default();
        for dependent in dependents {
            let Some(deps) = incoming.get_mut(&dependent) else {
                continue;
            };
            deps.remove(&id);
            if deps.is_empty() {
                ready.insert(dependent);
            }
        }
    }
    if ordered.len() != enabled.len() {
        let unresolved = enabled
            .into_iter()
            .filter(|id| !ordered.iter().any(|ordered_id| ordered_id == id))
            .collect::<Vec<_>>();
        switchy_log::warn!(
            target: "decoration.script",
            unresolved = ?unresolved,
            "component layering cycle detected; appending unresolved components in id order",
        );
        ordered.extend(unresolved);
    }
    ordered
}

fn pop_next_component_id(ready: &mut BTreeSet<String>) -> Option<String> {
    if ready.remove(PANE_CONTENT_COMPONENT_ID) {
        return Some(PANE_CONTENT_COMPONENT_ID.to_string());
    }
    ready.pop_first()
}

fn add_component_order_edge(
    before: &str,
    after: &str,
    incoming: &mut BTreeMap<String, BTreeSet<String>>,
    outgoing: &mut BTreeMap<String, BTreeSet<String>>,
) {
    if before == after {
        return;
    }
    if let Some(deps) = incoming.get_mut(after) {
        deps.insert(before.to_string());
    }
    if let Some(dependents) = outgoing.get_mut(before) {
        dependents.insert(after.to_string());
    }
}

fn component_enabled(spec: &DecorationComponentSpec) -> bool {
    spec.enabled.unwrap_or(true)
}

fn normalize_component_command_z(commands: &mut [PaintCommand], order_index: usize) {
    if commands.is_empty() {
        return;
    }
    let min_z = commands.iter().map(paint_command_z).min().unwrap_or(0);
    let base = component_base_z(order_index);
    for command in commands {
        let relative = paint_command_z(command).saturating_sub(min_z).clamp(0, 99);
        set_paint_command_z(command, base.saturating_add(relative));
    }
}

fn component_base_z(order_index: usize) -> i16 {
    let index = i16::try_from(order_index).unwrap_or(i16::MAX / 100);
    100_i16.saturating_add(index.saturating_mul(100))
}

const fn paint_command_z(command: &PaintCommand) -> i16 {
    match command {
        PaintCommand::Text { z, .. }
        | PaintCommand::FilledRect { z, .. }
        | PaintCommand::GradientRun { z, .. }
        | PaintCommand::CellGrid { z, .. }
        | PaintCommand::BoxBorder { z, .. }
        | PaintCommand::SemanticBorder { z, .. } => *z,
    }
}

fn set_paint_command_z(command: &mut PaintCommand, next_z: i16) {
    match command {
        PaintCommand::Text { z, .. }
        | PaintCommand::FilledRect { z, .. }
        | PaintCommand::GradientRun { z, .. }
        | PaintCommand::CellGrid { z, .. }
        | PaintCommand::BoxBorder { z, .. }
        | PaintCommand::SemanticBorder { z, .. } => *z = next_z,
    }
}

fn script_panes_payload(state: &State) -> serde_json::Value {
    script_panes_payload_for_component(state, None)
}

fn script_panes_payload_for_component(
    state: &State,
    target: Option<&DecorationComponentTargetSpec>,
) -> serde_json::Value {
    serde_json::Value::Array(
        ordered_surface_ids(state)
            .into_iter()
            .enumerate()
            .filter_map(|(visible_index, surface_id)| {
                let matches = component_target_matches(state, target, surface_id, visible_index);
                if target.is_some() && !matches {
                    return None;
                }
                script_pane_payload_for_surface(state, surface_id, visible_index, target.is_some())
            })
            .collect(),
    )
}

fn ordered_surface_ids(state: &State) -> Vec<Uuid> {
    let mut ids = Vec::with_capacity(state.geometry.len());
    let mut seen = BTreeSet::new();
    for surface_id in &state.visible_surface_order {
        if state.geometry.contains_key(surface_id) && seen.insert(*surface_id) {
            ids.push(*surface_id);
        }
    }
    let mut remaining = state
        .geometry
        .keys()
        .filter(|surface_id| !seen.contains(surface_id))
        .copied()
        .collect::<Vec<_>>();
    remaining.sort_unstable();
    ids.extend(remaining);
    ids
}

fn record_script_perf(state: &State, invoke_kind: &str, duration: Duration) {
    record_script_invoke_health(
        invoke_kind,
        None,
        state.script_path.as_ref(),
        duration,
        animation_frame_budget(state.animation_hz),
    );
    if let Some(tracker) = state.script_perf.as_ref()
        && let Some(msg) = tracker.record(duration)
    {
        switchy_log::warn!(target: "decoration.script", "{msg}");
    }
}

fn animation_frame_budget(animation_hz: Option<u16>) -> Option<Duration> {
    let hz = animation_hz.filter(|hz| *hz > 0)?;
    Some(Duration::from_micros(1_000_000_u64 / u64::from(hz)))
}

fn record_script_invoke_health(
    invoke_kind: &str,
    component_id: Option<&str>,
    script_path: Option<&PathBuf>,
    duration: Duration,
    frame_budget: Option<Duration>,
) {
    let duration_ms = duration.as_millis();
    if let Some(frame_budget) = frame_budget
        && duration > frame_budget
    {
        switchy_log::warn!(
            target: "decoration.script",
            invoke_kind,
            component_id = component_id.unwrap_or("<top-level>"),
            script_path = %script_path.map_or_else(|| "<unknown>".to_string(), |path| path.display().to_string()),
            duration_ms,
            frame_budget_ms = frame_budget.as_millis(),
            overrun_ms = duration.saturating_sub(frame_budget).as_millis(),
            "decoration script frame overran animation budget"
        );
    }

    let level = if duration >= SCRIPT_INVOKE_PROMINENT_THRESHOLD {
        Some("prominent")
    } else if duration >= SCRIPT_INVOKE_VISIBLE_THRESHOLD {
        Some("visible")
    } else if duration >= SCRIPT_INVOKE_WARN_THRESHOLD {
        Some("warn")
    } else if duration >= SCRIPT_INVOKE_TRACE_THRESHOLD {
        Some("trace")
    } else {
        None
    };
    if let Some(level) = level {
        switchy_log::warn!(
            target: "decoration.script",
            invoke_kind,
            component_id = component_id.unwrap_or("<top-level>"),
            script_path = %script_path.map_or_else(|| "<unknown>".to_string(), |path| path.display().to_string()),
            duration_ms,
            level,
            "decoration script invocation exceeded soft latency threshold"
        );
    }
}

fn input_hooks_for_state(state: &State) -> Vec<InputHook> {
    let Some(theme) = state.current_theme.as_ref() else {
        return Vec::new();
    };
    let mut specs = Vec::new();
    if let Some(input) = theme.input.as_ref() {
        specs.push(input);
    }
    if let Some(components) = theme.components.as_ref() {
        specs.extend(
            components
                .values()
                .filter_map(|component| component.input.as_ref()),
        );
    }
    let Some(filter) = combine_input_specs(&specs) else {
        return Vec::new();
    };
    vec![InputHook {
        id: "bmux.decoration.input".to_string(),
        owner_plugin_id: DECORATION_PLUGIN_ID.to_string(),
        priority: specs
            .iter()
            .filter_map(|spec| spec.priority)
            .max()
            .unwrap_or(0),
        endpoint: InputHookEndpoint {
            capability: "bmux.decoration.write".to_string(),
            interface_id: DECORATION_INPUT_INTERFACE_ID.to_string(),
            operation: DECORATION_INPUT_OPERATION.to_string(),
        },
        filter,
    }]
}

fn visual_adapter_requests_for_state(state: &State) -> Vec<VisualAdapterRequest> {
    let Some(theme) = state.current_theme.as_ref() else {
        return Vec::new();
    };
    let mut requests = Vec::new();
    if let Some(components) = theme.components.as_ref() {
        for component in components.values() {
            let Some(specs) = component.visual_adapters.as_ref() else {
                continue;
            };
            for spec in specs {
                requests.push(visual_adapter_request_from_spec(spec));
            }
        }
    }
    requests
}

fn visual_adapter_request_from_spec(spec: &DecorationVisualAdapterSpec) -> VisualAdapterRequest {
    VisualAdapterRequest {
        id: spec.id.clone(),
        adapter: spec.adapter.clone(),
        owner_plugin_id: DECORATION_PLUGIN_ID.to_string(),
        event_kind: "bmux.decoration/visual-projection".to_string(),
        scope: spec
            .scope
            .clone()
            .unwrap_or_else(|| "focused-pane".to_string()),
        area: spec.area.clone().unwrap_or_else(|| "content".to_string()),
        max_hz: spec.max_hz.unwrap_or(30),
        dirty_only: spec.dirty_only.unwrap_or(true),
        max_bytes: spec.max_bytes.unwrap_or(16 * 1024),
        settings: spec.settings.clone().unwrap_or_default(),
    }
}

fn combine_input_specs(specs: &[&DecorationInputSpec]) -> Option<InputHookFilter> {
    let mut mouse = BTreeSet::new();
    let mut keys = BTreeSet::new();
    let mut scope = "focused-pane".to_string();
    let mut min_interval_ms = u16::MAX;
    for spec in specs {
        mouse.extend(spec.mouse.as_deref().unwrap_or_default().iter().cloned());
        keys.extend(spec.keys.as_deref().unwrap_or_default().iter().cloned());
        if let Some(spec_scope) = spec.scope.as_deref()
            && (spec_scope == "global" || (spec_scope == "hovered-pane" && scope != "global"))
        {
            scope = spec_scope.to_string();
        }
        if let Some(interval) = spec.min_interval_ms
            && interval > 0
        {
            min_interval_ms = min_interval_ms.min(interval);
        }
    }
    if mouse.is_empty() && keys.is_empty() {
        return None;
    }
    if min_interval_ms == u16::MAX {
        min_interval_ms = 0;
    }
    Some(InputHookFilter {
        mouse_phases: mouse.into_iter().collect(),
        keys: keys.into_iter().collect(),
        scope,
        min_interval_ms,
    })
}

fn empty_surface_for(state: &State, pane_id: Uuid) -> SurfaceDecoration {
    let (rect, content_rect) = geometry_for_pane(state, pane_id).map_or(
        (
            Rect {
                x: 0,
                y: 0,
                w: 0,
                h: 0,
            },
            Rect {
                x: 0,
                y: 0,
                w: 0,
                h: 0,
            },
        ),
        |g| (g.rect.clone(), g.content_rect.clone()),
    );
    SurfaceDecoration {
        surface_id: pane_id,
        rect,
        content_rect,
        paint_commands: Vec::new(),
        before_content_paint_commands: Vec::new(),
        interactive_regions: Vec::new(),
    }
}

/// Identifier the decoration plugin attributes to its own generic hooks.
const DECORATION_PLUGIN_ID: &str = "bmux.decoration";
const DECORATION_INPUT_INTERFACE_ID: &str = "decoration-input-hooks/v3";
const DECORATION_INPUT_OPERATION: &str = "handle-input";
const DECORATION_VISUAL_PROJECTION_KIND: &str = "bmux.decoration/visual-projection";

/// Build the four edge regions (top / bottom / left / right) of a
/// pane border as [`InteractiveRegion`]s owned by the decoration
/// plugin. Returns an empty vec for rects too small to carry a
/// border (fewer than 2 cells on either axis).
fn border_interactive_regions(rect: &Rect) -> Vec<InteractiveRegion> {
    if rect.w < 2 || rect.h < 2 {
        return Vec::new();
    }
    let last_y = rect.y.saturating_add(rect.h.saturating_sub(1));
    let last_x = rect.x.saturating_add(rect.w.saturating_sub(1));
    vec![
        InteractiveRegion {
            rect: Rect {
                x: rect.x,
                y: rect.y,
                w: rect.w,
                h: 1,
            },
            region_id: "border-top".to_string(),
            owning_plugin_id: DECORATION_PLUGIN_ID.to_string(),
        },
        InteractiveRegion {
            rect: Rect {
                x: rect.x,
                y: last_y,
                w: rect.w,
                h: 1,
            },
            region_id: "border-bottom".to_string(),
            owning_plugin_id: DECORATION_PLUGIN_ID.to_string(),
        },
        InteractiveRegion {
            rect: Rect {
                x: rect.x,
                y: rect.y,
                w: 1,
                h: rect.h,
            },
            region_id: "border-left".to_string(),
            owning_plugin_id: DECORATION_PLUGIN_ID.to_string(),
        },
        InteractiveRegion {
            rect: Rect {
                x: last_x,
                y: rect.y,
                w: 1,
                h: rect.h,
            },
            region_id: "border-right".to_string(),
            owning_plugin_id: DECORATION_PLUGIN_ID.to_string(),
        },
    ]
}

/// Fallback scene returned when the state lock is poisoned.
fn empty_scene() -> DecorationScene {
    DecorationScene {
        revision: 0,
        surfaces: BTreeMap::new(),
        animation: None,
        input_hooks: Vec::new(),
        visual_adapters: Vec::new(),
    }
}

/// Publish the updated [`DecorationScene`] as retained state on the typed plugin
/// event bus when generated output changed. Called from every mutator so
/// consumers (e.g. the attach runtime) can refresh their scene cache
/// incrementally while late subscribers can still hydrate from the current
/// value. Publication silently no-ops if the event-bus channel has not been
/// registered yet (the decoration plugin registers it in
/// [`DecorationPlugin::activate`]).
fn publish_scene_if_changed(state: &mut State) -> bool {
    // Build while we still hold the lock so script render output and revision
    // updates stay ordered from subscribers' perspective. The candidate scene
    // is compared without its revision so animation ticks that do not change
    // visible output do not force attach clients to repaint.
    let mut scene = build_scene(state);
    if state.recipient.is_some() {
        for hook in &mut scene.input_hooks {
            hook.id = format!("view:{}:{}", state.hook_scope, hook.id);
        }
    }
    // A view's client runs the pulses itself; they are pushed when they change.
    if let Some(recipient) = state.recipient
        && state.published_pulses.as_ref() != Some(&state.built_pulses)
    {
        state.published_pulses = Some(state.built_pulses.clone());
        views::publish_animations(
            state.scene_host.as_deref(),
            recipient,
            &bmux_scene_protocol::scene_animations_v1::SceneAnimations {
                surfaces: state.built_pulses.clone(),
            },
        );
    }
    if state
        .last_published_scene
        .as_ref()
        .is_some_and(|previous| scene_output_matches(previous, &scene))
    {
        return false;
    }

    state.scene_revision = state.scene_revision.saturating_add(1);
    scene.revision = state.scene_revision;
    state.last_published_scene = Some(scene.clone());
    if let Some(recipient) = state.recipient {
        // Instance-wide monotonicity also fences retired lifetimes on one connection.
        state.scene_revision = state
            .scene_revisions
            .fetch_add(1, switchy_thread::sync::atomic::Ordering::Relaxed)
            + 1;
        scene.revision = state.scene_revision;
        state.last_published_scene = Some(scene.clone());
        views::publish_scene(state.scene_host.as_deref(), recipient, &scene);
    } else if let Some(bus) = &state.events {
        let _ = bus.publish_state(&bmux_scene_protocol::scene_protocol::STATE_KIND, scene);
    }
    true
}

fn scene_output_matches(left: &DecorationScene, right: &DecorationScene) -> bool {
    left.surfaces == right.surfaces
        && left.animation == right.animation
        && left.input_hooks == right.input_hooks
        && left.visual_adapters == right.visual_adapters
}

fn scene_snapshot_from_state(state: &mut State) -> DecorationScene {
    state
        .last_published_scene
        .clone()
        .unwrap_or_else(|| build_scene(state))
}

/// Parse a TOML string against the [`DecorationThemeExtension`]
/// schema and return a structured [`ValidationResult`].
///
/// Used by the `validate-theme-extension` query so external callers
/// (tests, a future `bmux config validate` CLI) can round-trip a
/// theme file without reaching into plugin internals.
// Theme layers may supply only components or individual border fields. Fill
// omitted TOML fields from the owner's defaults, without relaxing wire decoding
// or replacing explicitly supplied (including invalid) values.
fn fill_decoration_defaults(value: &mut bmux_toml::Value, defaults: bmux_toml::Value) {
    if let (bmux_toml::Value::Table(value), bmux_toml::Value::Table(defaults)) = (value, defaults) {
        for (key, default) in defaults {
            if let Some(existing) = value.get_mut(&key) {
                fill_decoration_defaults(existing, default);
            } else {
                value.insert(key, default);
            }
        }
    }
}

fn parse_decoration_extension(text: &str) -> Result<DecorationThemeExtension, ValidationResult> {
    let mut parsed = bmux_toml::from_str::<bmux_toml::Value>(text).map_err(|error| {
        ValidationResult::Errors {
            errors: vec![ValidationError {
                path: "<root>".into(),
                message: error.to_string(),
            }],
        }
    })?;
    let border = || BorderSpec {
        style: "single-line".into(),
        fg: "#ffffff".into(),
        bg: String::new(),
        gradient_from: String::new(),
        gradient_to: String::new(),
        gradient_axis: String::new(),
        glyphs_custom: Vec::new(),
    };
    let defaults = bmux_toml::to_value(&DecorationThemeExtension {
        unfocused: border(),
        focused: border(),
        zoomed: border(),
        badges: bmux_decoration_plugin_api::decoration_state::BadgeSpec {
            running: String::new(),
            exited: String::new(),
        },
        animation: None,
        script: None,
        script_access: None,
        input: None,
        components: None,
    })
    .map_err(|error| ValidationResult::Errors {
        errors: vec![ValidationError {
            path: "<defaults>".into(),
            message: error.to_string(),
        }],
    })?;
    fill_decoration_defaults(&mut parsed, defaults);
    bmux_toml::from_value(parsed).map_err(|error: bmux_toml::Error| ValidationResult::Errors {
        errors: vec![ValidationError {
            path: "<schema>".into(),
            message: error.to_string(),
        }],
    })
}

fn validate_theme_extension_toml(text: &str) -> ValidationResult {
    match parse_decoration_extension(text) {
        Ok(_) => ValidationResult::Ok,
        Err(error) => error,
    }
}

fn apply_theme_extension_toml(
    state: &SharedState,
    text: &str,
    config_dir_candidates: &[PathBuf],
    script_host_access: &ScriptHostAccess,
) -> Result<(), ValidationResult> {
    send_engine_command_blocking(state, |reply| {
        DecorationEngineCommand::ApplyThemeExtension {
            toml_text: text.to_string(),
            config_dir_candidates: config_dir_candidates.to_vec(),
            script_host_access: script_host_access.clone(),
            reply,
        }
    })
    .unwrap_or_else(|| {
        Err(ValidationResult::Errors {
            errors: vec![ValidationError {
                path: "<engine>".to_string(),
                message: "decoration engine unavailable".to_string(),
            }],
        })
    })
}

fn swap_script_state(state: &mut State, other: &mut State) {
    std::mem::swap(&mut state.current_theme, &mut other.current_theme);
    std::mem::swap(&mut state.script_backend, &mut other.script_backend);
    std::mem::swap(&mut state.script_path, &mut other.script_path);
    std::mem::swap(&mut state.script_source_hash, &mut other.script_source_hash);
    std::mem::swap(&mut state.script_started_at, &mut other.script_started_at);
    std::mem::swap(&mut state.script_frame, &mut other.script_frame);
    std::mem::swap(&mut state.script_perf, &mut other.script_perf);
    std::mem::swap(&mut state.script_events, &mut other.script_events);
    std::mem::swap(
        &mut state.script_event_subscriptions,
        &mut other.script_event_subscriptions,
    );
    std::mem::swap(&mut state.script_components, &mut other.script_components);
    std::mem::swap(&mut state.animation_hz, &mut other.animation_hz);
    std::mem::swap(
        &mut state.script_first_invoke_logged,
        &mut other.script_first_invoke_logged,
    );
}

fn checkpoint_script_state(state: &mut State) -> Result<(), String> {
    if state.script_checkpoint.is_some() {
        return Err("decoration checkpoint already exists".into());
    }
    let mut checkpoint = Box::new(State::default());
    swap_script_state(state, &mut checkpoint);
    state.script_checkpoint = Some(checkpoint);
    state.script_checkpoint_started = Some(Instant::now());
    state.script_subscription_generation = state.script_subscription_generation.saturating_add(1);
    state.animation_generation = state.animation_generation.saturating_add(1);
    Ok(())
}

fn restore_script_state(state: &mut State) -> Result<(), String> {
    let mut checkpoint = state
        .script_checkpoint
        .take()
        .ok_or("no decoration checkpoint")?;
    let suspended = state
        .script_checkpoint_started
        .take()
        .map_or(Duration::ZERO, switchy_time::Instant::elapsed);
    if let Some(start) = checkpoint.script_started_at {
        checkpoint.script_started_at = start.checked_add(suspended);
    }
    for component in checkpoint.script_components.values_mut() {
        if let Some(start) = component.script_started_at {
            component.script_started_at = start.checked_add(suspended);
        }
    }
    swap_script_state(state, &mut checkpoint);
    state.script_subscription_generation = state.script_subscription_generation.saturating_add(1);
    state.animation_generation = state.animation_generation.saturating_add(1);
    clear_visual_projection_state(state);
    publish_scene_if_changed(state);
    Ok(())
}

fn script_replacement_error(path: &str, message: &str) -> ValidationResult {
    ValidationResult::Errors {
        errors: vec![ValidationError {
            path: path.to_string(),
            message: message.to_string(),
        }],
    }
}

fn apply_theme_extension_toml_direct(
    shared: &SharedState,
    state: &mut State,
    text: &str,
    config_dir_candidates: &[PathBuf],
    script_host_access: &ScriptHostAccess,
) -> Result<(), ValidationResult> {
    if text.trim().is_empty() {
        state.current_theme = None;
        state.animation_hz = None;
        state.animation_generation = state.animation_generation.saturating_add(1);
        state.script_components.clear();
        clear_visual_projection_state(state);
        install_script_backend(state, None, ScriptHostAccess::default());
        shared
            .runtime
            .subscription_generation
            .send_replace(state.script_subscription_generation);
        publish_scene_if_changed(state);
        return Ok(());
    }

    let extension = parse_decoration_extension(text)?;
    let script = extension
        .script
        .as_deref()
        .and_then(|spec| resolve_decoration_script(config_dir_candidates, spec));
    let animation_hz = effective_animation_hz(&extension);
    let script_access = extension.script_access.clone();
    let mut script_host_access = script_host_access.clone();
    script_host_access.service_grants = script_service_grants(script_access.as_ref());
    // Prepare every replacement away from the active state. A missing or invalid
    // script must not discard working components or advance scene authority.
    let mut prepared = State::default();
    if extension.script.is_some() && script.is_none() {
        return Err(script_replacement_error(
            "script",
            "script could not be loaded",
        ));
    }
    install_script_components(
        &mut prepared,
        &extension,
        config_dir_candidates,
        &script_host_access,
    );
    if let Some(components) = extension.components.as_ref() {
        for (id, spec) in components {
            if component_enabled(spec)
                && spec.script.is_some()
                && prepared
                    .script_components
                    .get(id)
                    .is_none_or(|runtime| runtime.backend.is_none())
            {
                return Err(script_replacement_error(
                    &format!("components.{id}.script"),
                    "script could not be loaded or compiled",
                ));
            }
        }
    }
    let has_script = script.is_some();
    install_script_backend(&mut prepared, script, script_host_access.clone());
    if has_script && prepared.script_backend.is_none() {
        return Err(script_replacement_error(
            "script",
            "script could not be compiled",
        ));
    }
    let same_access = state
        .current_theme
        .as_ref()
        .and_then(|theme| theme.script_access.as_ref())
        == extension.script_access.as_ref();
    reuse_script_components(state, &mut prepared, &extension, &script_host_access);
    state.script_components = prepared.script_components;
    state.current_theme = Some(extension);
    clear_visual_projection_state(state);
    state.animation_hz = animation_hz;
    state.animation_generation = state.animation_generation.saturating_add(1);
    let preserve_script = same_access
        && state.script_backend.is_some()
        && state.script_path == prepared.script_path
        && state.script_source_hash == prepared.script_source_hash
        && script_host_access.service_grants.is_empty();
    if !preserve_script {
        state.script_backend = prepared.script_backend;
        state.script_path = prepared.script_path;
        state.script_source_hash = prepared.script_source_hash;
        state.script_started_at = prepared.script_started_at;
        state.script_frame = 0;
        state.script_perf = prepared.script_perf;
        state.script_events.clear();
        state.script_event_subscriptions.clear();
        state.script_first_invoke_logged = false;
    }
    state.script_subscription_generation = state.script_subscription_generation.saturating_add(1);
    let subscription_generation = state.script_subscription_generation;
    publish_scene_if_changed(state);
    install_script_event_subscriptions(shared, state, script_access, subscription_generation);
    Ok(())
}

fn has_active_animation_demand(state: &State) -> bool {
    if state.unseen || state.geometry.is_empty() || state.animation_hz.is_none_or(|hz| hz == 0) {
        return false;
    }
    if state.script_backend.is_some()
        && state
            .current_theme
            .as_ref()
            .and_then(|theme| theme.animation.as_ref())
            .is_some_and(|animation| animation.hz > 0)
    {
        return true;
    }
    state
        .script_components
        .values()
        .any(|component| component_has_active_animation_demand(state, component))
}

fn component_has_active_animation_demand(
    state: &State,
    component: &ScriptComponentRuntime,
) -> bool {
    if component.backend.is_none()
        || !component_enabled(&component.spec)
        || component
            .spec
            .animation
            .as_ref()
            .is_none_or(|animation| animation.hz == 0)
    {
        return false;
    }
    component.spec.target.is_none()
        || !component.script_events.is_empty()
        || ordered_surface_ids(state)
            .into_iter()
            .enumerate()
            .any(|(visible_index, surface_id)| {
                component_target_matches(
                    state,
                    component.spec.target.as_ref(),
                    surface_id,
                    visible_index,
                )
            })
}

fn effective_animation_hz(extension: &DecorationThemeExtension) -> Option<u16> {
    let top_level = extension.animation.as_ref().map(|animation| animation.hz);
    let component_level = extension.components.as_ref().and_then(|components| {
        components
            .values()
            .filter(|component| component_enabled(component))
            .filter_map(|component| component.animation.as_ref().map(|animation| animation.hz))
            .max()
    });
    top_level
        .into_iter()
        .chain(component_level)
        .filter(|hz| *hz > 0)
        .max()
        .map(|hz| hz.min(MAX_ANIMATION_HZ))
}

fn clear_visual_projection_state(state: &mut State) {
    state.visual_projections.clear();
    state.visual_projection_bytes.clear();
    state.visual_projection_surfaces.clear();
    state.visual_projection_surface_bytes.clear();
}

fn script_service_grants(
    access: Option<&bmux_decoration_plugin_api::decoration_state::ScriptAccessSpec>,
) -> Vec<ScriptServiceGrant> {
    access.map_or_else(Vec::new, |access| {
        access
            .services
            .iter()
            .map(|grant| ScriptServiceGrant {
                capability: grant.capability.clone(),
                kind: grant.kind.clone(),
                interface: grant.interface_id.clone(),
                operation: grant.operation.clone(),
            })
            .collect()
    })
}

/// Script service calls made under the authority of the invocation that
/// installed the script (its host services); none without a host.
fn script_host_access_from_host(host: Option<PluginHostServices>) -> ScriptHostAccess {
    let Some(host) = host else {
        return ScriptHostAccess::default();
    };
    ScriptHostAccess {
        service_grants: Vec::new(),
        service_caller: Some(std::sync::Arc::new(move |call: ScriptServiceCall| {
            let kind = parse_script_service_kind(&call.kind)?;
            let payload = bmux_plugin_sdk::encode_service_message(&call.payload)
                .map_err(|error| error.to_string())?;
            let response = host
                .call_service_raw(
                    &call.capability,
                    kind,
                    &call.interface,
                    &call.operation,
                    payload,
                )
                .map_err(|error| error.to_string())?;
            bmux_plugin_sdk::decode_service_message::<serde_json::Value>(&response)
                .map_err(|error| error.to_string())
        })),
    }
}

fn parse_script_service_kind(kind: &str) -> Result<ServiceKind, String> {
    match kind {
        "query" => Ok(ServiceKind::Query),
        "command" => Ok(ServiceKind::Command),
        "event" => Ok(ServiceKind::Event),
        other => Err(format!("unsupported service kind {other:?}")),
    }
}

const MAX_SCRIPT_EVENT_QUEUE: usize = 256;
const DEFAULT_STARTUP_READY_GATE_TIMEOUT: Duration = Duration::from_secs(2);

fn install_script_event_subscriptions(
    shared: &SharedState,
    state: &mut State,
    access: Option<bmux_decoration_plugin_api::decoration_state::ScriptAccessSpec>,
    generation: u64,
) {
    shared
        .runtime
        .subscription_generation
        .send_replace(generation);
    let Some(access) = access else {
        return;
    };
    state.script_event_subscriptions = access
        .state_channels
        .iter()
        .chain(access.event_channels.iter())
        .cloned()
        .collect();
    for kind in &access.state_channels {
        spawn_script_state_subscription(shared.clone(), state, kind, generation);
    }
    for kind in &access.event_channels {
        spawn_script_broadcast_subscription(shared.clone(), kind, generation);
    }
}

fn plugin_event_kind_from_string(kind: String) -> bmux_plugin_sdk::PluginEventKind {
    bmux_plugin_sdk::PluginEventKind::from_owned(kind)
}

fn spawn_host_subscriber(label: &'static str, task: impl Future<Output = ()> + Send + 'static) {
    // Without an activation task handle the subscriber still runs on the
    // host's runtime through plug-rt; plugins never build a runtime.
    if !bmux_plugin_sdk::rt::runtime_available() {
        switchy_log::warn!(
            label,
            "decoration event subscriber needs the host runtime; not started"
        );
        return;
    }
    drop(bmux_plugin_sdk::rt::spawn_named(label, task));
    switchy_log::trace!(label, "decoration event subscriber scheduled");
}

/// Start a script subscription task on the host runtime.
///
/// Theme application runs on the decoration engine's own thread, which has no
/// runtime context: spawning there without entering the captured runtime
/// silently drops the task, and scripts then only ever see the snapshot
/// delivered when the theme was applied.
fn spawn_script_subscription_task(
    runtime: Option<&bmux_plugin_sdk::rt::RuntimeContext>,
    host_async_handle: Option<HostAsyncHandle>,
    label: &'static str,
    task: impl Future<Output = ()> + Send + 'static,
) {
    let _entered = (!bmux_plugin_sdk::rt::runtime_available())
        .then_some(runtime)
        .flatten()
        .map(bmux_plugin_sdk::rt::RuntimeContext::enter);
    if let Some(async_handle) = host_async_handle {
        if !bmux_plugin_sdk::rt::runtime_available() {
            switchy_log::warn!(
                label,
                "decoration subscription needs the host runtime; not started"
            );
            return;
        }
        drop(async_handle.spawn_with_name(label, task));
    } else {
        spawn_host_subscriber(label, task);
    }
}

#[cfg(test)]
struct SubscriptionCount(Arc<DecorationRuntime>);
#[cfg(test)]
impl SubscriptionCount {
    fn new(runtime: Arc<DecorationRuntime>) -> Self {
        runtime
            .active_subscriptions
            .fetch_add(1, switchy_thread::sync::atomic::Ordering::SeqCst);
        Self(runtime)
    }
}
#[cfg(test)]
impl Drop for SubscriptionCount {
    fn drop(&mut self) {
        self.0
            .active_subscriptions
            .fetch_sub(1, switchy_thread::sync::atomic::Ordering::SeqCst);
    }
}

fn spawn_script_state_subscription(
    shared: SharedState,
    state: &mut State,
    kind: &str,
    generation: u64,
) {
    let event_kind = plugin_event_kind_from_string(kind.to_string());
    let Some(Ok((initial, mut rx))) = state
        .events
        .as_ref()
        .map(|bus| bus.subscribe_state_json(&event_kind))
    else {
        switchy_log::debug!(
            kind,
            "script state subscription skipped; channel unavailable"
        );
        return;
    };
    enqueue_script_json_event_direct(state, initial.as_ref(), true, generation);
    let host_async_handle = shared.host_async_handle();
    let runtime = shared.async_runtime();
    let mut stopped = shared.runtime.stopped.subscribe();
    let mut subscription_generation = shared.runtime.subscription_generation.subscribe();
    #[cfg(test)]
    let count = SubscriptionCount::new(shared.runtime.clone());
    let task = async move {
        #[cfg(test)]
        let _count = count;
        loop {
            if *subscription_generation.borrow() != generation {
                break;
            }
            switchy_async::select! {
                _ = subscription_generation.changed() => break,
                result = stopped.changed() => { if result.is_err() || *stopped.borrow() { break; } }
                result = rx.changed() => { if result.is_err() { break; } }
            }
            let event = rx.borrow().clone();
            if !send_engine_fire_and_forget(
                &shared,
                DecorationEngineCommand::ScriptJsonEvent {
                    event: event.as_ref().clone(),
                    snapshot: false,
                    generation,
                    reply: None,
                },
            ) {
                break;
            }
        }
    };
    spawn_script_subscription_task(
        runtime.as_ref(),
        host_async_handle,
        "decoration.script_state_subscriber",
        task,
    );
}

fn spawn_script_broadcast_subscription(shared: SharedState, kind: &str, generation: u64) {
    let event_kind = plugin_event_kind_from_string(kind.to_string());
    let Some(Ok(mut rx)) = shared.events().map(|bus| bus.subscribe_json(&event_kind)) else {
        switchy_log::debug!(
            kind,
            "script event subscription skipped; channel unavailable"
        );
        return;
    };
    let host_async_handle = shared.host_async_handle();
    let runtime = shared.async_runtime();
    let mut stopped = shared.runtime.stopped.subscribe();
    let mut subscription_generation = shared.runtime.subscription_generation.subscribe();
    #[cfg(test)]
    let count = SubscriptionCount::new(shared.runtime.clone());
    let task = async move {
        #[cfg(test)]
        let _count = count;
        loop {
            if *subscription_generation.borrow() != generation {
                break;
            }
            let event = switchy_async::select! {
                _ = subscription_generation.changed() => break,
                result = stopped.changed() => { if result.is_err() || *stopped.borrow() { break; } continue; }
                result = rx.recv() => { let Ok(event) = result else { break; }; event }
            };
            if !send_engine_fire_and_forget(
                &shared,
                DecorationEngineCommand::ScriptJsonEvent {
                    event: event.as_ref().clone(),
                    snapshot: false,
                    generation,
                    reply: None,
                },
            ) {
                break;
            }
        }
    };
    spawn_script_subscription_task(
        runtime.as_ref(),
        host_async_handle,
        "decoration.script_event_subscriber",
        task,
    );
}

#[cfg(test)]
fn enqueue_script_json_event(
    state: &SharedState,
    event: &bmux_plugin::JsonPluginEvent,
    snapshot: bool,
    generation: u64,
) -> bool {
    send_engine_command_blocking(state, |reply| DecorationEngineCommand::ScriptJsonEvent {
        event: event.clone(),
        snapshot,
        generation,
        reply: Some(reply),
    })
    .unwrap_or(false)
}

fn enqueue_script_json_event_direct(
    state: &mut State,
    event: &bmux_plugin::JsonPluginEvent,
    snapshot: bool,
    generation: u64,
) -> bool {
    let has_component_backend = state
        .script_components
        .values()
        .any(|component| component.backend.is_some());
    if state.script_subscription_generation != generation
        || (state.script_backend.is_none() && !has_component_backend)
    {
        return false;
    }
    if state.script_events.len() >= MAX_SCRIPT_EVENT_QUEUE {
        state.script_events.pop_front();
    }
    let source = event.interface.as_str().to_string();
    let delivery = match event.delivery {
        bmux_plugin::DeliveryMode::Broadcast => ScriptEventDelivery::Broadcast,
        bmux_plugin::DeliveryMode::State => ScriptEventDelivery::State,
    };
    let event_message = ScriptEventMessage {
        source: source.clone(),
        kind: source,
        delivery,
        payload: event.payload.clone(),
        snapshot,
    };
    state.script_events.push_back(event_message.clone());
    for component in state.script_components.values_mut() {
        if component.script_events.len() >= MAX_SCRIPT_EVENT_QUEUE {
            component.script_events.pop_front();
        }
        component.script_events.push_back(event_message.clone());
    }
    publish_scene_if_changed(state);
    true
}

/// The decoration plugin's concrete implementation.
#[derive(Default)]
pub struct DecorationPlugin {
    state: SharedState,
    views: Arc<views::ViewRegistry>,
}

impl DecorationPlugin {
    /// Construct a fresh decoration plugin with the built-in ASCII default.
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: SharedState::new(),
            views: Arc::new(views::ViewRegistry::default()),
        }
    }

    /// Build a decoration scene from the plugin's current state.
    ///
    /// The scene covers every pane that has been touched by an
    /// explicit `set_pane_border` call; untouched panes fall through
    /// to the default style and core paints nothing around them.
    #[must_use]
    pub fn build_scene(&self) -> DecorationScene {
        self.state.read_model(|model| model.scene.clone())
    }
}

/// Default badge text rendered when a pane is running. Plugins that
/// want different text call `set_pane_border` (or a future dedicated
/// `set_pane_badges` command) to override per-pane.
pub const DEFAULT_RUNNING_BADGE: &str = "[RUNNING]";

/// Default badge text rendered when a pane has exited.
pub const DEFAULT_EXITED_BADGE: &str = "[EXITED]";

/// Build a [`PaneDecoration`] with the plugin's default style values
/// for a pane that hasn't been touched by an explicit override.
fn default_pane_decoration(pane_id: Uuid, border: BorderStyle, focused: bool) -> PaneDecoration {
    PaneDecoration {
        pane_id,
        border,
        focused,
        running_badge: Some(DEFAULT_RUNNING_BADGE.to_string()),
        exited_badge: Some(DEFAULT_EXITED_BADGE.to_string()),
    }
}

/// Parse a `#rrggbb` hex colour string into [`Color::Rgb`]. Returns
/// `None` for empty strings, missing `#` prefix, non-hex digits, or
/// wrong-length inputs. Callers use this to resolve theme spec
/// colours.
fn parse_hex_color(s: &str) -> Option<Color> {
    let trimmed = s.trim();
    let hex = trimmed.strip_prefix('#')?;
    if hex.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(hex.get(0..2)?, 16).ok()?;
    let g = u8::from_str_radix(hex.get(2..4)?, 16).ok()?;
    let b = u8::from_str_radix(hex.get(4..6)?, 16).ok()?;
    Some(Color::Rgb { r, g, b })
}

/// Parse a theme's `gradient-axis` string into the scene-protocol
/// enum. Accepts `kebab-case`, `snake_case`, and mixed case; empty
/// string and unknown values default to [`GradientAxis::Horizontal`]
/// to match historical behaviour.
fn parse_gradient_axis(s: &str) -> GradientAxis {
    let normalized = s.trim().to_ascii_lowercase().replace('-', "_");
    match normalized.as_str() {
        "vertical" => GradientAxis::Vertical,
        "diagonal" => GradientAxis::Diagonal,
        _ => GradientAxis::Horizontal,
    }
}

/// Pick the per-focus/per-zoom [`BorderSpec`] from a theme. Zoom wins
/// over focus (a zoomed pane is always focused by construction, but
/// the zoom style takes precedence).
fn theme_border_spec_for(
    theme: &DecorationThemeExtension,
    focused: bool,
    zoomed: bool,
) -> &BorderSpec {
    if zoomed {
        &theme.zoomed
    } else if focused {
        &theme.focused
    } else {
        &theme.unfocused
    }
}

/// Map the `decoration-state::border-style` enum (used by
/// `set-pane-border` IPC) onto a [`BorderGlyphs`] preset. Explicit
/// overrides honour the user's glyph choice but otherwise derive
/// their style from the focused/unfocused named-colour pair used by
/// the no-theme default.
fn border_style_to_glyphs(border: BorderStyle) -> BorderGlyphs {
    match border {
        BorderStyle::None => BorderGlyphs::None,
        BorderStyle::Ascii => BorderGlyphs::Ascii,
        BorderStyle::Single => BorderGlyphs::SingleLine,
        BorderStyle::Double => BorderGlyphs::DoubleLine,
    }
}

/// Build a [`Style`] whose only populated field is `fg`. Used by the
/// gradient-border constructor so each `GradientRun`/`CellGrid` cell
/// carries the per-position colour without inheriting bold/underline.
fn solid_fg_style(fg: Color) -> Style {
    Style {
        fg: Some(fg),
        bg: None,
        bold: false,
        underline: false,
        italic: false,
        reverse: false,
        dim: false,
        blink: false,
        strikethrough: false,
    }
}

/// Linear-interpolate two [`Color::Rgb`] endpoints. Returns the `from`
/// colour when either input isn't RGB (theme gradient endpoints are
/// always hex strings in practice; other colour modes can't
/// interpolate meaningfully).
fn lerp_rgb(from: &Color, to: &Color, t: f32) -> Color {
    let (
        &Color::Rgb {
            r: fr,
            g: fg,
            b: fb,
        },
        &Color::Rgb {
            r: tr,
            g: tg,
            b: tb,
        },
    ) = (from, to)
    else {
        return from.clone();
    };
    let blend = |a: u8, b: u8| -> u8 {
        let v = f32::from(a) + (f32::from(b) - f32::from(a)) * t.clamp(0.0, 1.0);
        // Clamp to u8 range before cast; cast is safe because
        // `clamp(0.0, 255.0)` guarantees the value is in [0, 255].
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss
        )]
        let out = v.round().clamp(0.0, 255.0) as u8;
        out
    };
    Color::Rgb {
        r: blend(fr, tr),
        g: blend(fg, tg),
        b: blend(fb, tb),
    }
}

/// No-theme default paint commands: rounded glyphs, bright-white for
/// the focused pane, white for the unfocused pane, bold on focused.
fn paint_commands_default(focused: bool, rect: &Rect) -> Vec<PaintCommand> {
    if rect.w < 2 || rect.h < 2 {
        return Vec::new();
    }
    let fg = Color::Named {
        name: if focused {
            NamedColor::BrightWhite
        } else {
            NamedColor::White
        },
    };
    let style = Style {
        fg: Some(fg),
        bg: None,
        bold: focused,
        underline: false,
        italic: false,
        reverse: false,
        dim: false,
        blink: false,
        strikethrough: false,
    };
    vec![PaintCommand::BoxBorder {
        rect: rect.clone(),
        z: 0,
        glyphs: BorderGlyphs::Rounded,
        style,
    }]
}

/// Paint commands for an explicit `set-pane-border` override. The
/// user picked this glyph set directly, so we emit a single
/// [`PaintCommand::BoxBorder`] with the matching preset and the
/// focused/unfocused colour pair used by the no-theme default.
fn paint_commands_from_override(
    border: BorderStyle,
    focused: bool,
    rect: &Rect,
) -> Vec<PaintCommand> {
    if matches!(border, BorderStyle::None) || rect.w < 2 || rect.h < 2 {
        return Vec::new();
    }
    let glyphs = border_style_to_glyphs(border);
    let fg = Color::Named {
        name: if focused {
            NamedColor::BrightWhite
        } else {
            NamedColor::White
        },
    };
    let style = Style {
        fg: Some(fg),
        bg: None,
        bold: focused,
        underline: false,
        italic: false,
        reverse: false,
        dim: false,
        blink: false,
        strikethrough: false,
    };
    vec![PaintCommand::BoxBorder {
        rect: rect.clone(),
        z: 0,
        glyphs,
        style,
    }]
}

/// Resolve a theme's [`BorderSpec`] into concrete paint commands for a
/// pane of `rect` size. Picks between flat colour (single
/// `BoxBorder`) and gradient (multiple `GradientRun` / `CellGrid`
/// commands depending on `gradient-axis`) based on whether both
/// `gradient-from` and `gradient-to` parse as hex colours.
fn paint_commands_from_border_spec(spec: &BorderSpec, rect: &Rect) -> Vec<PaintCommand> {
    if rect.w < 2 || rect.h < 2 {
        return Vec::new();
    }
    let glyphs = if spec.style.eq_ignore_ascii_case("custom") {
        crate::glyphs::parse_custom_glyphs(&spec.glyphs_custom)
    } else {
        crate::glyphs::parse_border_glyphs(&spec.style)
    };
    if matches!(glyphs, BorderGlyphs::None) {
        return Vec::new();
    }
    let grad_from = parse_hex_color(&spec.gradient_from);
    let grad_to = parse_hex_color(&spec.gradient_to);
    if let (Some(from), Some(to)) = (grad_from, grad_to) {
        let axis = parse_gradient_axis(&spec.gradient_axis);
        return paint_commands_gradient_border(rect, &glyphs, &from, &to, axis);
    }
    let style = Style {
        fg: parse_hex_color(&spec.fg),
        bg: parse_hex_color(&spec.bg),
        bold: false,
        underline: false,
        italic: false,
        reverse: false,
        dim: false,
        blink: false,
        strikethrough: false,
    };
    vec![PaintCommand::BoxBorder {
        rect: rect.clone(),
        z: 0,
        glyphs,
        style,
    }]
}

/// Paint a gradient box border by emitting four [`PaintCommand`]s
/// (top, bottom, left, right edges) whose styles interpolate from
/// `from` to `to` along `axis`.
///
/// Behaviour per axis:
/// - `Horizontal` — top and bottom edges carry a `GradientRun` that
///   interpolates along the edge from `from` (left) to `to` (right);
///   left edge is a flat `GradientRun` at `from`; right edge is a
///   flat `GradientRun` at `to`. This gives a CSS
///   `linear-gradient(to right, from, to)` look.
/// - `Vertical` — symmetric: top flat at `from`, bottom flat at
///   `to`, left and right gradient top-to-bottom.
/// - `Diagonal` — every border cell is painted explicitly with its
///   own interpolated colour via per-edge [`PaintCommand::CellGrid`]
///   commands. Corners meet at their natural diagonal positions.
#[allow(clippy::too_many_lines)] // Explicit per-axis match: splitting further obscures the variant-dispatch shape.
fn paint_commands_gradient_border(
    rect: &Rect,
    glyphs: &BorderGlyphs,
    from: &Color,
    to: &Color,
    axis: GradientAxis,
) -> Vec<PaintCommand> {
    let Some(corners) = bmux_scene_protocol::glyphs::border_glyphs_corners_or_custom(glyphs) else {
        return Vec::new();
    };
    let w = rect.w;
    let h = rect.h;
    if w < 2 || h < 2 {
        return Vec::new();
    }
    let from_style = solid_fg_style(from.clone());
    let to_style = solid_fg_style(to.clone());
    let last_x = rect.x.saturating_add(w.saturating_sub(1));
    let last_y = rect.y.saturating_add(h.saturating_sub(1));

    let horizontal = String::from(corners.horizontal);
    let vertical = String::from(corners.vertical);

    match axis {
        GradientAxis::Horizontal => {
            let top_text = build_edge_text(corners.top_left, &horizontal, corners.top_right, w);
            let bottom_text =
                build_edge_text(corners.bottom_left, &horizontal, corners.bottom_right, w);
            let mut commands = Vec::with_capacity(4);
            commands.push(PaintCommand::GradientRun {
                col: rect.x,
                row: rect.y,
                z: 0,
                text: top_text,
                axis: GradientAxis::Horizontal,
                from_style: from_style.clone(),
                to_style: to_style.clone(),
            });
            commands.push(PaintCommand::GradientRun {
                col: rect.x,
                row: last_y,
                z: 0,
                text: bottom_text,
                axis: GradientAxis::Horizontal,
                from_style: from_style.clone(),
                to_style: to_style.clone(),
            });
            if h > 2 {
                let side_len = usize::from(h.saturating_sub(2));
                let side_text = vertical.repeat(side_len);
                commands.push(PaintCommand::GradientRun {
                    col: rect.x,
                    row: rect.y.saturating_add(1),
                    z: 0,
                    text: side_text.clone(),
                    axis: GradientAxis::Vertical,
                    from_style: from_style.clone(),
                    to_style: from_style.clone(),
                });
                commands.push(PaintCommand::GradientRun {
                    col: last_x,
                    row: rect.y.saturating_add(1),
                    z: 0,
                    text: side_text,
                    axis: GradientAxis::Vertical,
                    from_style: to_style.clone(),
                    to_style,
                });
            }
            commands
        }
        GradientAxis::Vertical => {
            let top_text = build_edge_text(corners.top_left, &horizontal, corners.top_right, w);
            let bottom_text =
                build_edge_text(corners.bottom_left, &horizontal, corners.bottom_right, w);
            let mut commands = Vec::with_capacity(4);
            commands.push(PaintCommand::GradientRun {
                col: rect.x,
                row: rect.y,
                z: 0,
                text: top_text,
                axis: GradientAxis::Horizontal,
                from_style: from_style.clone(),
                to_style: from_style.clone(),
            });
            commands.push(PaintCommand::GradientRun {
                col: rect.x,
                row: last_y,
                z: 0,
                text: bottom_text,
                axis: GradientAxis::Horizontal,
                from_style: to_style.clone(),
                to_style: to_style.clone(),
            });
            if h > 2 {
                let side_len = usize::from(h.saturating_sub(2));
                let side_text = vertical.repeat(side_len);
                commands.push(PaintCommand::GradientRun {
                    col: rect.x,
                    row: rect.y.saturating_add(1),
                    z: 0,
                    text: side_text.clone(),
                    axis: GradientAxis::Vertical,
                    from_style: from_style.clone(),
                    to_style: to_style.clone(),
                });
                commands.push(PaintCommand::GradientRun {
                    col: last_x,
                    row: rect.y.saturating_add(1),
                    z: 0,
                    text: side_text,
                    axis: GradientAxis::Vertical,
                    from_style,
                    to_style,
                });
            }
            commands
        }
        GradientAxis::Diagonal => paint_commands_diagonal_gradient_border(rect, &corners, from, to),
    }
}

/// Build the full horizontal edge string (top or bottom) given its
/// corner glyphs and the horizontal run glyph. Widths < 2 are caller-
/// filtered; width == 2 yields just the two corners.
fn build_edge_text(left: &str, mid: &str, right: &str, width: u16) -> String {
    let w = usize::from(width);
    if w == 0 {
        return String::new();
    }
    if w == 1 {
        return left.to_string();
    }
    let body_len = mid.len() * w.saturating_sub(2);
    let mut out = String::with_capacity(left.len() + body_len + right.len());
    out.push_str(left);
    if w > 2 {
        for _ in 0..(w - 2) {
            out.push_str(mid);
        }
    }
    out.push_str(right);
    out
}

/// Per-cell diagonal gradient: each border cell is painted via a
/// [`PaintCommand::CellGrid`] entry whose style carries its own
/// lerped colour. Produces one `CellGrid` per edge so the renderer
/// can diff them independently.
fn paint_commands_diagonal_gradient_border(
    rect: &Rect,
    corners: &bmux_scene_protocol::glyphs::BorderGlyphSet<'_>,
    from: &Color,
    to: &Color,
) -> Vec<PaintCommand> {
    use bmux_scene_protocol::scene_protocol::Cell;
    let w = rect.w;
    let h = rect.h;
    if w < 2 || h < 2 {
        return Vec::new();
    }
    // `t` at (dx, dy) = (dx + dy) / (w + h - 2). Corners land at
    // (0, 0) -> t=0 and (w-1, h-1) -> t=1.
    let denom = f32::from(w.saturating_sub(1).saturating_add(h.saturating_sub(1))).max(1.0);
    let cell_at = |dx: u16, dy: u16, glyph: &str| -> Cell {
        #[allow(clippy::cast_precision_loss)]
        let t = (f32::from(dx) + f32::from(dy)) / denom;
        let color = lerp_rgb(from, to, t);
        Cell {
            glyph: glyph.to_string(),
            style: solid_fg_style(color),
        }
    };
    let mut commands = Vec::new();

    // Top edge: top_left + horizontal*(w-2) + top_right, all at dy=0.
    let mut top_cells = Vec::with_capacity(usize::from(w));
    for dx in 0..w {
        let glyph = if dx == 0 {
            corners.top_left
        } else if dx == w - 1 {
            corners.top_right
        } else {
            corners.horizontal
        };
        top_cells.push(cell_at(dx, 0, glyph));
    }
    commands.push(PaintCommand::CellGrid {
        origin_col: rect.x,
        origin_row: rect.y,
        z: 0,
        cols: w,
        cells: top_cells,
    });

    // Bottom edge at dy=h-1.
    let mut bottom_cells = Vec::with_capacity(usize::from(w));
    for dx in 0..w {
        let glyph = if dx == 0 {
            corners.bottom_left
        } else if dx == w - 1 {
            corners.bottom_right
        } else {
            corners.horizontal
        };
        bottom_cells.push(cell_at(dx, h - 1, glyph));
    }
    commands.push(PaintCommand::CellGrid {
        origin_col: rect.x,
        origin_row: rect.y.saturating_add(h - 1),
        z: 0,
        cols: w,
        cells: bottom_cells,
    });

    // Left and right edges skip corners (already painted above).
    if h > 2 {
        let side_len = usize::from(h - 2);
        let mut left_cells = Vec::with_capacity(side_len);
        let mut right_cells = Vec::with_capacity(side_len);
        for dy in 1..(h - 1) {
            left_cells.push(cell_at(0, dy, corners.vertical));
            right_cells.push(cell_at(w - 1, dy, corners.vertical));
        }
        commands.push(PaintCommand::CellGrid {
            origin_col: rect.x,
            origin_row: rect.y.saturating_add(1),
            z: 0,
            cols: 1,
            cells: left_cells,
        });
        commands.push(PaintCommand::CellGrid {
            origin_col: rect.x.saturating_add(w - 1),
            origin_row: rect.y.saturating_add(1),
            z: 0,
            cols: 1,
            cells: right_cells,
        });
    }
    commands
}

/// Style helper used by the renderer when expanding descriptors into
/// concrete paint commands.
#[must_use]
pub fn style_for_focus(focused: bool) -> Style {
    Style {
        fg: Some(Color::Named {
            name: if focused {
                NamedColor::BrightWhite
            } else {
                NamedColor::White
            },
        }),
        bg: None,
        bold: focused,
        underline: false,
        italic: false,
        reverse: false,
        dim: false,
        blink: false,
        strikethrough: false,
    }
}

/// Resolved decoration script: the canonical path used for error
/// reporting plus the source string handed to the Lua backend. The
/// path is synthetic (`bundled:<name>`) for bundled scripts and
/// filesystem-absolute for user-authored scripts.
#[derive(Debug, Clone)]
struct ResolvedScript {
    path: PathBuf,
    source: String,
}

/// Largest decoration script read from disk. The bundled scripts are under
/// 40 KiB.
const MAX_DECORATION_SCRIPT_BYTES: usize = 256 * 1024;

/// Read a decoration script: a regular file only (a FIFO or device is refused
/// without blocking), at most [`MAX_DECORATION_SCRIPT_BYTES`], UTF-8.
fn read_decoration_script(path: &Path) -> std::io::Result<String> {
    use bmux_config_composition::ErrorKind;
    let bytes = bmux_config_composition::read_regular_file(path, MAX_DECORATION_SCRIPT_BYTES)
        .map_err(|error| match error.kind {
            ErrorKind::Missing => std::io::Error::from(std::io::ErrorKind::NotFound),
            ErrorKind::NotRegular => std::io::Error::other("not a regular file"),
            ErrorKind::Limit => std::io::Error::other(format!(
                "larger than {} KiB",
                MAX_DECORATION_SCRIPT_BYTES / 1024
            )),
            _ => std::io::Error::other("unreadable"),
        })?;
    String::from_utf8(bytes)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "not UTF-8"))
}

/// Whether a relative script path stays inside the directory it is joined
/// to: plain names only, no `..`, root or drive components.
fn relative_script_path_is_confined(path: &Path) -> bool {
    path.components().all(|component| {
        matches!(
            component,
            std::path::Component::Normal(_) | std::path::Component::CurDir
        )
    })
}

/// Resolve a `script = "..."` theme value into a concrete source
/// string. Resolution rules (first match wins):
///
/// 1. An absolute path is read directly from the filesystem.
/// 2. A relative path containing `/` or `.` is probed against each
///    candidate config dir in order, returning the first readable
///    match. It may not leave the config dir through `..`.
/// 3. A bare stem (no slashes, no dots) matches a bundled script by
///    name (`"pulse"` -> `pulse.lua`).
///
/// Files are read with [`read_decoration_script`]. Returns `None` (and logs a
/// warning) when no match produces a readable script.
fn resolve_decoration_script(
    config_dir_candidates: &[PathBuf],
    spec: &str,
) -> Option<ResolvedScript> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return None;
    }
    let looks_like_path = trimmed.contains('/') || trimmed.contains('.');
    if looks_like_path {
        if switchy_fs::is_absolute(trimmed) {
            let candidate = PathBuf::from(trimmed);
            return match read_decoration_script(&candidate) {
                Ok(source) => Some(ResolvedScript {
                    path: candidate,
                    source,
                }),
                Err(err) => {
                    switchy_log::warn!(
                        target: "decoration.script",
                        path = ?candidate,
                        error = %err,
                        "failed to read decoration script from theme; decorations fall back to defaults",
                    );
                    None
                }
            };
        }
        if !relative_script_path_is_confined(Path::new(trimmed)) {
            switchy_log::warn!(
                target: "decoration.script",
                script = %trimmed,
                "relative decoration script path leaves the config directory; decorations fall back to defaults",
            );
            return None;
        }
        // Relative path — probe each candidate config dir.
        let mut last_error: Option<(PathBuf, std::io::Error)> = None;
        for dir in config_dir_candidates {
            let candidate = dir.join(trimmed);
            match read_decoration_script(&candidate) {
                Ok(source) => {
                    return Some(ResolvedScript {
                        path: candidate,
                        source,
                    });
                }
                Err(err) => last_error = Some((candidate, err)),
            }
        }
        if let Some((path, err)) = last_error {
            switchy_log::warn!(
                target: "decoration.script",
                path = ?path,
                error = %err,
                "failed to read decoration script from any config dir candidate; decorations fall back to defaults",
            );
        }
        return None;
    }
    // Bare stem — try bundled scripts.
    for (name, source) in bundled_decoration_scripts() {
        if *name == trimmed {
            return Some(ResolvedScript {
                path: PathBuf::from(format!("bundled:{name}")),
                source: (*source).to_string(),
            });
        }
    }
    switchy_log::warn!(
        target: "decoration.script",
        script = %trimmed,
        "decoration script not found (neither filesystem path nor bundled name)",
    );
    None
}

/// The host ports one activation took (on its own thread, where a dynamic
/// library's instance scope is entered).
struct ActivationHostPorts {
    scene_host: Option<Arc<views::SceneHost>>,
    gates: Option<bmux_plugin::StartupGatePort>,
}

/// Bind one activation's host mechanisms, publish the initial scene and start
/// the event subscribers. Synchronous (engine round trips), so activation runs
/// it on the blocking pool.
fn activate_instance(
    state: &SharedState,
    views: &views::ViewRegistry,
    context: &NativeLifecycleContext,
    ports: ActivationHostPorts,
) {
    // Only a host that waits on startup gates (an attachment) offers them.
    if let (Some(gates), Some(timeout)) = (
        ports.gates,
        startup_ready_gate_timeout(context.settings.as_ref()),
    ) && let Err(error) = gates.register(bmux_plugin::StartupReadyGate {
        plugin_id: context.plugin_id.clone(),
        signal: SCENE_PUBLISHED_SIGNAL.to_string(),
        timeout,
    }) {
        switchy_log::warn!(%error, "decoration startup gate not registered");
    }
    views.bind_host(ports.scene_host.clone());
    state.set_scene_host(ports.scene_host);
    // Every channel below lives on the bus this activation was handed (the
    // host's, over plug-rt, in a dynamic library); without one the plugin
    // decorates but publishes nothing.
    state.set_events(bmux_plugin::activation_event_bus(context));
    let events = state.events();
    // Register the retained scene channel before any mutator (including
    // the initial publication below) tries to publish. Scene publication
    // tolerates a missing channel.
    if let Some(bus) = &events {
        bus.register_state_channel::<bmux_scene_protocol::scene_protocol::DecorationScene>(
            bmux_scene_protocol::scene_protocol::STATE_KIND,
            empty_scene(),
        );
    }
    ensure_decoration_engine(state);
    let summary_theme_loaded = state.read_model(|model| model.current_theme.is_some());
    let summary_script_loaded = false;
    let _ = send_engine_command_blocking(state, |reply| {
        DecorationEngineCommand::PublishInitialScene { reply }
    });
    switchy_log::debug!(
        theme_loaded = summary_theme_loaded,
        script_loaded = summary_script_loaded,
        "decoration plugin activate complete",
    );
    // Spawn the tabs-plugin pane-event broadcast subscriber.
    // This captures transient focus-change / zoom / lifecycle
    // events emitted by the windows plugin's focus-pane shim.
    // Activation-order races can make this subscriber miss the
    // initial focus event; the state-channel subscriber below
    // covers that gap with `subscribe_state` semantics (new
    // subscribers receive the current value immediately).
    spawn_windows_pane_event_subscriber(state.clone());
    // Spawn the pane-runtime focus-state subscriber. Unlike the
    // broadcast subscriber above, this one is race-free: the
    // event bus replays the most recently published
    // `SessionFocusStateMap` to late subscribers before any live
    // updates arrive.
    spawn_pane_runtime_focus_state_subscriber(state.clone());
    // Register the attach-layout state channel with a JSON
    // decoder so the attach runtime can relay layout snapshots
    // across the client/server boundary via
    // `Request::EmitOnPluginBus`. The decorator plugin lives in
    // the server process and relies on this to observe pane
    // geometry without any client-side hardcoded push helper.
    if let Some(bus) = &events {
        bus.register_state_channel::<
            bmux_attach_layout_protocol::attach_layout_protocol::AttachLayoutSnapshot,
        >(
            bmux_attach_layout_protocol::attach_layout_protocol::STATE_KIND,
            bmux_attach_layout_protocol::attach_layout_protocol::AttachLayoutSnapshot {
                surfaces: Vec::new(),
                revision: 0,
            },
        );
    }
    spawn_attach_layout_subscriber(state.clone());
    spawn_visual_projection_subscriber(state.clone());
    // Animation ticks pause while nobody looks at what they animate.
    let shared = state.clone();
    let views = views.viewers_changed_notifier();
    spawn_views_subscriber(
        state,
        Arc::new(move || {
            let _ = send_engine_fire_and_forget(&shared, DecorationEngineCommand::ViewersChanged);
            views();
        }),
    );
}

impl Plugin for DecorationPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn DecorationViewV1>()
            .provide::<dyn DecorationState>()
            .provide::<dyn DecorationCommands>()
            .provide::<dyn DecorationCheckpointRecovery>()
            .provide::<dyn DecorationCoordinationV1>()
            .provide::<dyn DecorationInputHooks>();
    }

    async fn activate(&self, cx: &mut Activation) -> author::Result<()> {
        if let Some(tasks) = cx.tasks() {
            self.state.set_host_async_handle(tasks.clone());
        }
        // Bundled builds run activation on the host runtime; a dynamic build
        // reaches it through the installed host table instead.
        self.state
            .set_async_runtime(bmux_plugin_sdk::rt::RuntimeContext::capture());
        let context = cx.native_with_capabilities();
        let ports = ActivationHostPorts {
            scene_host: views::SceneHost::for_activation(&context.capabilities),
            gates: bmux_plugin::StartupGatePort::for_activation(&context.capabilities),
        };
        let state = self.state.clone();
        let views = Arc::clone(&self.views);
        author::blocking("decoration-activate", move || {
            activate_instance(&state, &views, &context, ports);
        })
        .await
    }
}

impl DecorationPlugin {
    /// Run a personal-view operation on the blocking pool: views take engine
    /// round trips and their own locks synchronously.
    async fn on_views<T: Send + 'static>(
        &self,
        name: &'static str,
        work: impl FnOnce(&views::ViewRegistry, &SharedState) -> Result<T, String> + Send + 'static,
    ) -> author::Result<T> {
        let views = Arc::clone(&self.views);
        let state = self.state.clone();
        author::blocking(name, move || work(&views, &state))
            .await?
            .map_err(author::Error::failed)
    }

    async fn view_checkpoint(
        &self,
        cx: &Call,
        name: &'static str,
        operation: views::ViewCheckpoint,
    ) -> author::Result<Result<(), String>> {
        let caller = cx.caller_client_id();
        let caller_plugin = cx.caller_plugin_id().map(str::to_string);
        self.on_views(name, move |views, state| {
            views.checkpoint_for(caller, caller_plugin.as_deref(), state, operation)
        })
        .await
    }

    /// The shared script checkpoints belong to the theme coordinator, not to
    /// arbitrary script callers which may also hold `decoration.write`; the
    /// check runs before any mutation of the engine's VM state is queued.
    async fn script_checkpoint(
        &self,
        cx: &Call,
        build: impl FnOnce(
            switchy_async::sync::oneshot::Sender<Result<(), String>>,
        ) -> DecorationEngineCommand,
    ) -> author::Result<Result<(), String>> {
        if cx.caller_plugin_id() != Some("bmux.theme") {
            return Err(author::Error::failed(
                "only the theme coordinator may manage script checkpoints",
            ));
        }
        Ok(send_engine_command(&self.state, build)
            .await
            .unwrap_or_else(|| Err("decoration engine unavailable".into())))
    }
}

// Provider bodies run on the invocation that admitted them, inside its
// callback entry, with the caller the host attributed (`cx`). Personal views
// belong to the authenticated calling connection.

impl DecorationViewV1 for DecorationPlugin {
    async fn update_layout(
        &self,
        cx: &Call,
        lifetime: Uuid,
        revision: u64,
        surfaces: Vec<bmux_attach_layout_protocol::attach_layout_protocol::AttachSurfaceSummary>,
        focused_pane_id: Option<Uuid>,
    ) -> author::Result<Result<(), String>> {
        let caller = cx.caller_client_id();
        let request = bmux_decoration_plugin_api::decoration_view_v1::client::UpdateLayoutRequest {
            lifetime,
            revision,
            surfaces,
            focused_pane_id,
        };
        self.on_views("decoration-view-update-layout", move |views, state| {
            views.update_layout_for(caller, state, request)
        })
        .await
    }

    async fn scene(&self, cx: &Call) -> author::Result<DecorationScene> {
        let caller = cx.caller_client_id();
        self.on_views("decoration-view-scene", move |views, state| {
            views.scene_for(caller, state)
        })
        .await
    }

    async fn close(&self, cx: &Call, lifetime: Uuid) -> author::Result<Result<(), String>> {
        let caller = cx.caller_client_id();
        self.on_views("decoration-view-close", move |views, state| {
            views.close_for(caller, state, lifetime)
        })
        .await
    }
}

// Generated provider methods are `async fn` by signature; these queries read
// the latest projected read model and await nothing.
#[allow(clippy::unused_async_trait_impl)]
impl DecorationState for DecorationPlugin {
    async fn pane_decoration(
        &self,
        _cx: &Call,
        pane_id: Uuid,
    ) -> author::Result<Option<PaneDecoration>> {
        Ok(Some(self.state.read_model(|model| {
            pane_decoration_from_read_model(model, pane_id)
        })))
    }

    async fn default_border_style(&self, _cx: &Call) -> author::Result<BorderStyle> {
        Ok(self.state.read_model(|model| model.default_border))
    }

    async fn scene_snapshot(&self, _cx: &Call) -> author::Result<DecorationScene> {
        Ok(self.state.read_model(|model| model.scene.clone()))
    }

    async fn pane_geometry(
        &self,
        _cx: &Call,
        pane_id: Uuid,
    ) -> author::Result<Option<PaneGeometry>> {
        Ok(self
            .state
            .read_model(|model| geometry_for_pane_read_model(model, pane_id)))
    }

    async fn pane_activity(
        &self,
        _cx: &Call,
        pane_id: Uuid,
    ) -> author::Result<Option<PaneActivity>> {
        Ok(self
            .state
            .read_model(|model| model.activity.get(&pane_id).cloned()))
    }

    async fn current_theme_extension(
        &self,
        _cx: &Call,
    ) -> author::Result<Option<DecorationThemeExtension>> {
        Ok(self.state.read_model(|model| model.current_theme.clone()))
    }

    async fn validate_theme_extension(
        &self,
        _cx: &Call,
        toml: String,
    ) -> author::Result<ValidationResult> {
        Ok(validate_theme_extension_toml(&toml))
    }
}

impl DecorationCheckpointRecovery for DecorationPlugin {
    async fn restore_view_script_state_for(
        &self,
        cx: &Call,
        client_id: Uuid,
    ) -> author::Result<Result<(), String>> {
        let caller_plugin = cx.caller_plugin_id().map(str::to_string);
        self.on_views("decoration-view-restore-for", move |views, state| {
            views.restore_for_client(caller_plugin.as_deref(), client_id, state)
        })
        .await
    }
}

impl DecorationCoordinationV1 for DecorationPlugin {
    async fn apply_view_theme_extension_for(
        &self,
        cx: &Call,
        client_id: Uuid,
        toml: String,
        config_dir_candidates: Vec<String>,
    ) -> author::Result<Result<(), ValidationResult>> {
        let caller_plugin = cx.caller_plugin_id().map(str::to_string);
        let access = script_host_access_from_host(cx.host().cloned());
        let request = bmux_decoration_plugin_api::decoration_commands::client::ApplyViewThemeExtensionRequest {
            toml,
            config_dir_candidates,
        };
        self.on_views("decoration-apply-view-theme-for", move |views, state| {
            views.apply_theme_for_client(
                caller_plugin.as_deref(),
                client_id,
                state,
                request,
                &access,
            )
        })
        .await
    }
}

impl DecorationCommands for DecorationPlugin {
    async fn apply_view_theme_extension(
        &self,
        cx: &Call,
        toml: String,
        config_dir_candidates: Vec<String>,
    ) -> author::Result<Result<(), ValidationResult>> {
        let caller = cx.caller_client_id();
        let access = script_host_access_from_host(cx.host().cloned());
        let request = bmux_decoration_plugin_api::decoration_commands::client::ApplyViewThemeExtensionRequest {
            toml,
            config_dir_candidates,
        };
        self.on_views("decoration-apply-view-theme", move |views, state| {
            views.apply_theme_for(caller, state, request, &access)
        })
        .await
    }

    async fn checkpoint_view_script_state(&self, cx: &Call) -> author::Result<Result<(), String>> {
        self.view_checkpoint(
            cx,
            "decoration-view-checkpoint",
            views::ViewCheckpoint::Checkpoint,
        )
        .await
    }

    async fn restore_view_script_state(&self, cx: &Call) -> author::Result<Result<(), String>> {
        self.view_checkpoint(
            cx,
            "decoration-view-restore",
            views::ViewCheckpoint::Restore,
        )
        .await
    }

    async fn discard_view_script_checkpoint(
        &self,
        cx: &Call,
    ) -> author::Result<Result<(), String>> {
        self.view_checkpoint(
            cx,
            "decoration-view-discard",
            views::ViewCheckpoint::Discard,
        )
        .await
    }

    async fn checkpoint_script_state(&self, cx: &Call) -> author::Result<Result<(), String>> {
        self.script_checkpoint(cx, |reply| DecorationEngineCommand::ScriptCheckpoint {
            restore: false,
            reply,
        })
        .await
    }

    async fn restore_script_state(&self, cx: &Call) -> author::Result<Result<(), String>> {
        self.script_checkpoint(cx, |reply| DecorationEngineCommand::ScriptCheckpoint {
            restore: true,
            reply,
        })
        .await
    }

    async fn discard_script_checkpoint(&self, cx: &Call) -> author::Result<Result<(), String>> {
        self.script_checkpoint(cx, |reply| {
            DecorationEngineCommand::DiscardScriptCheckpoint { reply }
        })
        .await
    }

    async fn set_pane_border(
        &self,
        _cx: &Call,
        pane_id: Uuid,
        border: BorderStyle,
    ) -> author::Result<Result<(), SetStyleError>> {
        // Personal views follow the shared override.
        self.views.set_shared_pane_border(pane_id, border).await;
        Ok(send_engine_command(&self.state, |reply| {
            DecorationEngineCommand::SetPaneBorder {
                pane_id,
                border,
                reply,
            }
        })
        .await
        .unwrap_or_else(|| {
            Err(SetStyleError::StyleUnsupported {
                style: "decoration engine unavailable".to_string(),
            })
        }))
    }

    async fn set_default_border(
        &self,
        _cx: &Call,
        border: BorderStyle,
    ) -> author::Result<Result<(), SetStyleError>> {
        Ok(send_engine_command(&self.state, |reply| {
            DecorationEngineCommand::SetDefaultBorder { border, reply }
        })
        .await
        .unwrap_or_else(|| {
            Err(SetStyleError::StyleUnsupported {
                style: "decoration engine unavailable".to_string(),
            })
        }))
    }

    async fn apply_theme_extension(
        &self,
        cx: &Call,
        toml: String,
        config_dir_candidates: Vec<String>,
    ) -> author::Result<Result<(), ValidationResult>> {
        let config_dir_candidates = config_dir_candidates
            .into_iter()
            .map(PathBuf::from)
            .collect::<Vec<_>>();
        let script_host_access = script_host_access_from_host(cx.host().cloned());
        Ok(send_engine_command(&self.state, |reply| {
            DecorationEngineCommand::ApplyThemeExtension {
                toml_text: toml,
                config_dir_candidates,
                script_host_access,
                reply,
            }
        })
        .await
        .unwrap_or_else(|| {
            Err(ValidationResult::Errors {
                errors: vec![ValidationError {
                    path: "<engine>".to_string(),
                    message: "decoration engine unavailable".to_string(),
                }],
            })
        }))
    }

    async fn notify_pane_event(
        &self,
        _cx: &Call,
        event: PaneEvent,
    ) -> author::Result<Result<(), NotifyError>> {
        Ok(send_engine_command(&self.state, |reply| {
            DecorationEngineCommand::NotifyPaneEvent { event, reply }
        })
        .await
        .unwrap_or_else(|| {
            Err(NotifyError::InvalidArgument {
                reason: "decoration engine unavailable".to_string(),
            })
        }))
    }
}

impl DecorationInputHooks for DecorationPlugin {
    async fn handle_input(
        &self,
        cx: &Call,
        event: bmux_decoration_plugin_api::decoration_input_hooks::InputEvent,
    ) -> author::Result<bmux_decoration_plugin_api::decoration_input_hooks::InputResult> {
        let caller = cx.caller_client_id();
        self.on_views("decoration-view-input", move |views, state| {
            views.handle_input_for(caller, state, event)
        })
        .await
    }
}

// Reuse whole instance groups only// Reuse whole instance groups only: retaining half a shared instance would split
// its Lua authority between an old backend and a freshly compiled backend.
fn reuse_script_components(
    state: &mut State,
    prepared: &mut State,
    extension: &DecorationThemeExtension,
    host_access: &ScriptHostAccess,
) {
    if !host_access.service_grants.is_empty()
        || state
            .current_theme
            .as_ref()
            .and_then(|theme| theme.script_access.as_ref())
            != extension.script_access.as_ref()
    {
        return;
    }
    let mut reusable: BTreeSet<String> = prepared
        .script_components
        .values()
        .map(|runtime| runtime.instance_id.clone())
        .collect();
    for runtime in prepared.script_components.values() {
        let unchanged = state
            .script_components
            .get(&runtime.id)
            .is_some_and(|previous| {
                previous.instance_id == runtime.instance_id
                    && previous.spec == runtime.spec
                    && previous.script_path == runtime.script_path
                    && previous.script_source_hash == runtime.script_source_hash
                    && previous.backend.is_some()
            });
        if !unchanged {
            reusable.remove(&runtime.instance_id);
        }
    }
    for previous in state.script_components.values() {
        if prepared
            .script_components
            .get(&previous.id)
            .is_none_or(|next| next.instance_id != previous.instance_id)
        {
            reusable.remove(&previous.instance_id);
        }
    }
    for (id, candidate) in &mut prepared.script_components {
        if reusable.contains(&candidate.instance_id)
            && let Some(previous) = state.script_components.remove(id)
        {
            *candidate = previous;
        }
    }
}

fn install_script_components(
    state: &mut State,
    extension: &DecorationThemeExtension,
    config_dir_candidates: &[PathBuf],
    host_access: &ScriptHostAccess,
) {
    state.script_components.clear();
    let Some(components) = extension.components.as_ref() else {
        return;
    };
    let mut instances = BTreeMap::<String, CompiledScriptInstance>::new();
    for (id, spec) in components {
        let instance_id = component_script_instance_id(id, spec);
        if !component_enabled(spec) {
            state.script_components.insert(
                id.clone(),
                empty_script_component_runtime(id, spec, instance_id),
            );
            continue;
        }
        let script = spec
            .script
            .as_deref()
            .and_then(|script| resolve_decoration_script(config_dir_candidates, script));
        let instance_key = component_script_instance_key(&instance_id, script.as_ref());
        let instance = instances
            .entry(instance_key)
            .or_insert_with(|| compile_script_component_instance(id, script, host_access.clone()));
        let runtime = ScriptComponentRuntime {
            id: id.clone(),
            spec: spec.clone(),
            instance_id,
            backend: instance.backend.clone(),
            script_path: instance.script_path.clone(),
            script_source_hash: instance.script_source_hash,
            script_started_at: instance.script_started_at,
            script_frame: 0,
            script_perf: instance
                .script_path
                .clone()
                .map(|path| PerfTracker::new(path, crate::scripting::DEFAULT_WARN_MS)),
            script_events: VecDeque::new(),
        };
        state.script_components.insert(id.clone(), runtime);
    }
}

fn component_script_instance_id(id: &str, spec: &DecorationComponentSpec) -> String {
    spec.script_instance
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(id)
        .to_string()
}

fn component_script_instance_key(instance_id: &str, script: Option<&ResolvedScript>) -> String {
    let Some(script) = script else {
        return format!("{instance_id}:<no-script>");
    };
    format!(
        "{}:{}:{}",
        instance_id,
        script.path.display(),
        script_source_hash(&script.path, &script.source)
    )
}

fn empty_script_component_runtime(
    id: &str,
    spec: &DecorationComponentSpec,
    instance_id: String,
) -> ScriptComponentRuntime {
    ScriptComponentRuntime {
        id: id.to_string(),
        spec: spec.clone(),
        instance_id,
        backend: None,
        script_path: None,
        script_source_hash: None,
        script_started_at: None,
        script_frame: 0,
        script_perf: None,
        script_events: VecDeque::new(),
    }
}

fn compile_script_component_instance(
    component_id: &str,
    script: Option<ResolvedScript>,
    host_access: ScriptHostAccess,
) -> CompiledScriptInstance {
    let Some(script) = script else {
        return CompiledScriptInstance {
            backend: None,
            script_path: None,
            script_source_hash: None,
            script_started_at: None,
        };
    };
    let source_hash = script_source_hash(&script.path, &script.source);
    let script_path = script.path.clone();
    let backend = crate::scripting::make_backend(host_access);
    if !backend.is_functional() {
        switchy_log::warn!(
            target: "decoration.script",
            component_id,
            script = ?script.path,
            "decoration scripting is not compiled into this build — component script will be ignored",
        );
        return CompiledScriptInstance {
            backend: None,
            script_path: Some(script_path),
            script_source_hash: None,
            script_started_at: None,
        };
    }
    if let Err(error) = backend.compile(&script.path, &script.source) {
        switchy_log::warn!(
            target: "decoration.script",
            component_id,
            script = ?script.path,
            error = %error,
            "decoration component script failed to compile — component will be ignored",
        );
        return CompiledScriptInstance {
            backend: None,
            script_path: Some(script_path),
            script_source_hash: None,
            script_started_at: None,
        };
    }
    CompiledScriptInstance {
        backend: Some(Arc::from(backend)),
        script_path: Some(script_path),
        script_source_hash: Some(source_hash),
        script_started_at: Some(Instant::now()),
    }
}

/// Compile `script` into a fresh backend and install it on `state`.
/// Invoked during `activate` before the first scene publication so the
/// initial published scene already reflects any script output.
///
/// Failure modes (compile error, stub backend when no `scripting-*`
/// feature is compiled in) are logged at `warn` and leave the plugin
/// in its non-scripted state — the rest of the decoration pipeline
/// keeps working.
fn install_script_backend(
    state: &mut State,
    script: Option<ResolvedScript>,
    host_access: ScriptHostAccess,
) {
    state.script_subscription_generation = state.script_subscription_generation.saturating_add(1);
    let Some(script) = script else {
        state.script_backend = None;
        state.script_path = None;
        state.script_source_hash = None;
        state.script_started_at = None;
        state.script_frame = 0;
        state.script_perf = None;
        state.script_events.clear();
        state.script_event_subscriptions.clear();
        state.script_first_invoke_logged = false;
        return;
    };
    let source_hash = script_source_hash(&script.path, &script.source);
    if state.script_backend.is_some()
        && state.script_path.as_ref() == Some(&script.path)
        && state.script_source_hash == Some(source_hash)
        && host_access.service_grants.is_empty()
    {
        switchy_log::debug!(
            script = ?script.path,
            "decoration script unchanged; preserving existing backend",
        );
        return;
    }
    let backend = crate::scripting::make_backend(host_access);
    if !backend.is_functional() {
        switchy_log::warn!(
            target: "decoration.script",
            script = ?script.path,
            "decoration scripting is not compiled into this build — script will be ignored",
        );
        return;
    }
    if let Err(err) = backend.compile(&script.path, &script.source) {
        switchy_log::warn!(
            target: "decoration.script",
            script = ?script.path,
            error = %err,
            "decoration script failed to compile — falling back to static decorations",
        );
        return;
    }
    state.script_backend = Some(backend);
    state.script_path = Some(script.path.clone());
    state.script_source_hash = Some(source_hash);
    state.script_started_at = Some(Instant::now());
    state.script_frame = 0;
    state.script_perf = Some(PerfTracker::new(
        script.path.clone(),
        crate::scripting::DEFAULT_WARN_MS,
    ));
    state.script_events.clear();
    state.script_event_subscriptions.clear();
    switchy_log::debug!(
        script = ?script.path,
        backend = state
            .script_backend
            .as_ref()
            .map_or("none", |b| b.name()),
        "decoration script compiled and installed",
    );
}

fn script_source_hash(path: &std::path::Path, source: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    path.hash(&mut hasher);
    source.hash(&mut hasher);
    hasher.finish()
}

/// Subscribe to the windows plugin's `pane-event` topic on the typed
/// event bus and reflect updates into the decoration state store.
/// Silently no-ops when the bus channel hasn't been registered yet
/// (e.g. the windows plugin is not loaded, or activates later than
/// the decoration plugin — the bus does not buffer missed events).
fn spawn_windows_pane_event_subscriber(state: SharedState) {
    // The bus channel is registered by the windows plugin's
    // `activate()` on the shared host bus.
    // We tolerate "channel not registered yet" by just bailing out;
    // plugin load order will determine whether the subscriber sees
    // any events at all. Once the channel is registered, the
    // subscriber sees every subsequent event.
    let Some(Ok(mut rx)) = state.events().map(|bus| {
        bus.subscribe::<bmux_tabs_plugin_api::tabs_events::PaneEvent>(
            &bmux_tabs_plugin_api::tabs_events::EVENT_KIND,
        )
    }) else {
        return;
    };
    let host_async_handle = state.host_async_handle();
    let task = async move {
        while let Ok(event) = rx.recv().await {
            let event = translate_windows_event(&event);
            if !send_engine_fire_and_forget(
                &state,
                DecorationEngineCommand::PaneEvent(event.clone()),
            ) {
                break;
            }
        }
    };
    if let Some(async_handle) = host_async_handle {
        async_handle.spawn_with_name("decoration.windows_pane_event_subscriber", task);
    } else {
        spawn_host_subscriber("windows pane event subscriber", task);
    }
}

/// Subscribe to the pane-runtime focus-state channel and keep
/// `state.activity` in sync with the authoritative per-session focus
/// snapshot.
///
/// The state channel (registered by the pane-runtime plugin via
/// [`EventBus::register_state_channel`]) retains the last-published
/// `SessionFocusStateMap` and replays it synchronously to any new
/// subscriber. This closes the late-subscriber gap that plain
/// broadcast channels can't — regardless of whether the decoration
/// plugin activates before or after pane-runtime, it observes the
/// current focus state.
///
/// The subscriber thread reconciles the full map against
/// `state.activity` on every update: every pane listed as
/// `focused_pane_id` gets `activity.focused = true`, every other
/// known pane gets `focused = false`. Scene publication runs when the
/// snapshot changes so downstream consumers (attach renderer) pick up
/// the change.
fn spawn_pane_runtime_focus_state_subscriber(state: SharedState) {
    let Some(bus) = state.events() else {
        return;
    };
    let subscribe_result = bus
        .subscribe_state::<bmux_pane_runtime_plugin_api::pane_runtime_focus::SessionFocusStateMap>(
        &bmux_pane_runtime_plugin_api::pane_runtime_focus::STATE_KIND,
    );
    let (initial, mut rx) = match subscribe_result {
        Ok(pair) => {
            switchy_log::debug!("focus-state subscribe OK");
            pair
        }
        Err(err) => {
            switchy_log::warn!(%err, "focus-state subscribe FAILED");
            return;
        }
    };
    // Apply the initial snapshot immediately so scripts see the correct focus
    // before their first render message.
    switchy_log::debug!(
        entries = initial.entries.len(),
        revision = initial.revision,
        "focus-state initial applied"
    );
    let _ = send_engine_fire_and_forget(
        &state,
        DecorationEngineCommand::FocusSnapshot(initial.as_ref().clone()),
    );
    let host_async_handle = state.host_async_handle();
    let task = async move {
        while rx.changed().await.is_ok() {
            let snapshot = rx.borrow().clone();
            switchy_log::trace!(
                entries = snapshot.entries.len(),
                revision = snapshot.revision,
                "focus-state update"
            );
            if !send_engine_fire_and_forget(
                &state,
                DecorationEngineCommand::FocusSnapshot(snapshot.as_ref().clone()),
            ) {
                break;
            }
        }
        switchy_log::debug!("focus-state subscriber loop exited");
    };
    if let Some(async_handle) = host_async_handle {
        async_handle.spawn_with_name("decoration.focus_state_subscriber", task);
    } else {
        spawn_host_subscriber("focus-state subscriber", task);
    }
}

/// Whether anyone can see what a runtime for `recipient` decorates: a view
/// is seen unless its client's window is hidden, with or without focus; the
/// shared runtime while any attached client's is visible. Without word from
/// the clients plugin everything is seen.
fn seen_by(views: Option<&Views>, recipient: Option<Uuid>) -> bool {
    views.is_none_or(|views| match recipient {
        Some(client) => !views.hidden.contains(&client),
        None => !views.visible.is_empty(),
    })
}

impl SharedState {
    /// Whether anyone can see what this runtime decorates now.
    fn seen(&self) -> bool {
        let views = self
            .runtime
            .views
            .read()
            .ok()
            .and_then(|views| views.clone());
        seen_by(views.as_deref(), self.runtime.recipient)
    }
}

/// Follow which clients' windows can be seen (`clients-visible-v1`) for this
/// activation's runtimes: record each publication where they read it and
/// tell each engine (`notify`) to look again. Follows the channel each time
/// the clients plugin registers it (a late or restarted plugin); while it is
/// not running everything is seen.
fn spawn_views_subscriber(state: &SharedState, notify: Arc<dyn Fn() + Send + Sync>) {
    let Some(bus) = state.events() else {
        return;
    };
    let cell = Arc::clone(&state.runtime.views);
    let mut stopped = state.runtime.stopped.subscribe();
    let record = move |views: Option<Arc<Views>>| {
        if let Ok(mut slot) = cell.write() {
            *slot = views;
        }
        notify();
    };
    let host_async_handle = state.host_async_handle();
    let task = async move {
        let kind = bmux_clients_plugin_api::clients_visible_v1::STATE_KIND;
        loop {
            let (initial, mut rx) = switchy_async::select! {
                _ = stopped.wait_for(|stopped| *stopped) => return,
                ready = bus.subscribe_state_when_registered::<Views>(&kind) => match ready {
                    Ok(ready) => ready,
                    Err(error) => {
                        switchy_log::debug!(%error, "views subscription ended");
                        return;
                    }
                },
            };
            record(Some(initial));
            loop {
                let changed = switchy_async::select! {
                    _ = stopped.wait_for(|stopped| *stopped) => return,
                    changed = rx.changed() => changed,
                };
                if changed.is_err() {
                    break;
                }
                let views = rx.borrow_and_update().clone();
                record(Some(views));
            }
            // The clients plugin went away: nobody says who is hidden.
            record(None);
        }
    };
    if let Some(async_handle) = host_async_handle {
        async_handle.spawn_with_name("decoration.views_subscriber", task);
    } else {
        spawn_host_subscriber("views subscriber", task);
    }
}

/// Reconcile the decoration plugin's `state.activity` map against a
/// pane-runtime focus snapshot. Any pane listed as a focused pane in
/// the snapshot is marked `focused = true`; all other known panes are
/// unfocused. The scene publishes when anything changes.
fn apply_focus_state_map(
    state: &mut State,
    snapshot: &bmux_pane_runtime_plugin_api::pane_runtime_focus::SessionFocusStateMap,
) -> bool {
    use std::collections::BTreeSet;
    let focused: BTreeSet<Uuid> = snapshot
        .entries
        .values()
        .map(|entry| entry.focused_pane_id)
        .collect();
    let mut changed = false;
    // Unfocus everything not in the focused set.
    for (pane_id, act) in &mut state.activity {
        let should_focus = focused.contains(pane_id);
        if act.focused != should_focus {
            act.focused = should_focus;
            changed = true;
        }
    }
    // Ensure focused panes we haven't seen before exist in the
    // activity map with `focused = true`.
    let snapshot_focused_count = focused.len();
    for pane_id in focused {
        let needs_insert = !state.activity.contains_key(&pane_id);
        if needs_insert {
            let entry = state.activity_mut(pane_id);
            entry.focused = true;
            state.sync_focused_mirror(pane_id, true);
            changed = true;
        } else {
            // If the pane already existed but was just flipped above,
            // mirror the focused bit onto the pane's decoration row.
            state.sync_focused_mirror(pane_id, true);
        }
    }
    // Every pane that ever had focus gets here, and closing one is not always told: keep only what
    // says more than a missing entry, or is about a pane that is shown or styled.
    let shown: BTreeSet<Uuid> = state.geometry.values().map(|it| it.pane_id).collect();
    state.activity.retain(|pane_id, act| {
        act.focused
            || act.zoomed
            || act.status != PaneLifecycle::Running
            || shown.contains(pane_id)
            || state.panes.contains_key(pane_id)
    });
    let activity_focused_after = state.activity.values().filter(|a| a.focused).count();
    let activity_total = state.activity.len();
    switchy_log::trace!(
        snapshot_focused = snapshot_focused_count,
        changed,
        activity_total,
        activity_focused_after,
        "apply_focus_state_map"
    );
    if changed {
        publish_scene_if_changed(state);
    }
    changed
}

/// Subscribe to the attach-layout state channel and reconcile
/// incoming snapshots into `state.geometry`. Each snapshot carries
/// the set of visible attach surfaces; we insert/update the
/// `PaneGeometry` for every pane-backed surface and drop any panes
/// that disappeared from the new snapshot. Publishing after a change lets
/// subscribers pick up the updated paint commands on the next frame.
fn spawn_attach_layout_subscriber(state: SharedState) {
    let Some(bus) = state.events() else {
        return;
    };
    let subscribe_result = bus
        .subscribe_state::<
            bmux_attach_layout_protocol::attach_layout_protocol::AttachLayoutSnapshot,
        >(
        &bmux_attach_layout_protocol::attach_layout_protocol::STATE_KIND,
    );
    let (initial, mut rx) = match subscribe_result {
        Ok(pair) => {
            switchy_log::debug!("attach-layout subscribe OK");
            pair
        }
        Err(err) => {
            switchy_log::warn!(%err, "attach-layout subscribe FAILED");
            return;
        }
    };
    let _ = send_engine_fire_and_forget(
        &state,
        DecorationEngineCommand::AttachLayoutSnapshot(initial.as_ref().clone()),
    );
    let host_async_handle = state.host_async_handle();
    let task = async move {
        while rx.changed().await.is_ok() {
            let snapshot = rx.borrow().clone();
            switchy_log::trace!(
                surfaces = snapshot.surfaces.len(),
                revision = snapshot.revision,
                "attach-layout update"
            );
            if !send_engine_fire_and_forget(
                &state,
                DecorationEngineCommand::AttachLayoutSnapshot(snapshot.as_ref().clone()),
            ) {
                break;
            }
        }
        switchy_log::debug!("attach-layout subscriber loop exited");
    };
    if let Some(async_handle) = host_async_handle {
        async_handle.spawn_with_name("decoration.attach_layout_subscriber", task);
    } else {
        spawn_host_subscriber("attach-layout subscriber", task);
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct VisualProjectionBatch {
    entries: Vec<VisualProjectionEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct VisualProjectionEntry {
    request_id: String,
    surface_id: Uuid,
    pane_id: Uuid,
    encoding: String,
    payload: Arc<[u8]>,
}

/// The batch a published envelope holds; nothing yet (or an envelope that
/// does not decode, which is logged) is an empty batch.
fn visual_projection_batch(bytes: &bmux_plugin_sdk::EventBytes) -> VisualProjectionBatch {
    if bytes.0.is_empty() {
        return VisualProjectionBatch::default();
    }
    decode_visual_projection_batch(&bytes.0).unwrap_or_else(|error| {
        switchy_log::warn!(%error, "invalid visual projection batch");
        VisualProjectionBatch::default()
    })
}

fn decode_visual_projection_batch(
    bytes: &[u8],
) -> Result<VisualProjectionBatch, bmux_plugin::EventBusBytesError> {
    const MAGIC: &[u8; 4] = b"BVPB";
    const VERSION: u16 = 1;
    if bytes.len() < 8 || &bytes[0..4] != MAGIC {
        return Err(bmux_plugin::EventBusBytesError::Decode(
            "invalid visual projection batch envelope".to_string(),
        ));
    }
    let version = read_visual_u16(bytes, 4)?;
    if version != VERSION {
        return Err(bmux_plugin::EventBusBytesError::Decode(format!(
            "unsupported visual projection batch version: {version}"
        )));
    }
    let entry_count = usize::from(read_visual_u16(bytes, 6)?);
    let mut offset = 8;
    let mut entries = Vec::with_capacity(entry_count);
    for _ in 0..entry_count {
        let request_len = usize::from(read_visual_u16(bytes, offset)?);
        offset += 2;
        let encoding_len = usize::from(read_visual_u16(bytes, offset)?);
        offset += 2;
        let payload_len = usize::try_from(read_visual_u32(bytes, offset)?).map_err(|_| {
            bmux_plugin::EventBusBytesError::Decode("payload length overflow".to_string())
        })?;
        offset += 4;
        let surface_id = read_visual_uuid(bytes, offset)?;
        offset += 16;
        let pane_id = read_visual_uuid(bytes, offset)?;
        offset += 16;
        let request_end = offset.checked_add(request_len).ok_or_else(|| {
            bmux_plugin::EventBusBytesError::Decode("visual request id length overflow".to_string())
        })?;
        let encoding_end = request_end.checked_add(encoding_len).ok_or_else(|| {
            bmux_plugin::EventBusBytesError::Decode("visual encoding length overflow".to_string())
        })?;
        let payload_end = encoding_end.checked_add(payload_len).ok_or_else(|| {
            bmux_plugin::EventBusBytesError::Decode("visual payload length overflow".to_string())
        })?;
        if payload_end > bytes.len() {
            return Err(bmux_plugin::EventBusBytesError::Decode(
                "truncated visual projection batch envelope".to_string(),
            ));
        }
        let request_id = std::str::from_utf8(&bytes[offset..request_end])
            .map_err(|err| bmux_plugin::EventBusBytesError::Decode(err.to_string()))?
            .to_string();
        let encoding = std::str::from_utf8(&bytes[request_end..encoding_end])
            .map_err(|err| bmux_plugin::EventBusBytesError::Decode(err.to_string()))?
            .to_string();
        entries.push(VisualProjectionEntry {
            request_id,
            surface_id,
            pane_id,
            encoding,
            payload: Arc::from(&bytes[encoding_end..payload_end]),
        });
        offset = payload_end;
    }
    if offset != bytes.len() {
        return Err(bmux_plugin::EventBusBytesError::Decode(
            "trailing bytes in visual projection batch envelope".to_string(),
        ));
    }
    Ok(VisualProjectionBatch { entries })
}

fn read_visual_u16(bytes: &[u8], offset: usize) -> Result<u16, bmux_plugin::EventBusBytesError> {
    let end = offset.saturating_add(2);
    let Some(slice) = bytes.get(offset..end) else {
        return Err(bmux_plugin::EventBusBytesError::Decode(
            "truncated visual u16".to_string(),
        ));
    };
    Ok(u16::from_le_bytes(slice.try_into().map_err(|_| {
        bmux_plugin::EventBusBytesError::Decode("invalid visual u16".to_string())
    })?))
}

fn read_visual_u32(bytes: &[u8], offset: usize) -> Result<u32, bmux_plugin::EventBusBytesError> {
    let end = offset.saturating_add(4);
    let Some(slice) = bytes.get(offset..end) else {
        return Err(bmux_plugin::EventBusBytesError::Decode(
            "truncated visual u32".to_string(),
        ));
    };
    Ok(u32::from_le_bytes(slice.try_into().map_err(|_| {
        bmux_plugin::EventBusBytesError::Decode("invalid visual u32".to_string())
    })?))
}

fn read_visual_uuid(bytes: &[u8], offset: usize) -> Result<Uuid, bmux_plugin::EventBusBytesError> {
    let end = offset.saturating_add(16);
    let Some(slice) = bytes.get(offset..end) else {
        return Err(bmux_plugin::EventBusBytesError::Decode(
            "truncated visual uuid".to_string(),
        ));
    };
    Ok(Uuid::from_bytes(slice.try_into().map_err(|_| {
        bmux_plugin::EventBusBytesError::Decode("invalid visual uuid".to_string())
    })?))
}

fn spawn_visual_projection_subscriber(state: SharedState) {
    let Some(bus) = state.events() else {
        return;
    };
    let event_kind = plugin_event_kind_from_string(DECORATION_VISUAL_PROJECTION_KIND.to_string());
    // The relay publishes the binary batch envelope as is; the channel
    // keeps those bytes and this subscriber decodes them.
    let _ = bus.register_state_channel(event_kind.clone(), bmux_plugin_sdk::EventBytes::default());
    let Ok((initial, mut rx)) = bus.subscribe_state::<bmux_plugin_sdk::EventBytes>(&event_kind)
    else {
        switchy_log::warn!(
            kind = DECORATION_VISUAL_PROJECTION_KIND,
            "visual projection subscribe failed"
        );
        return;
    };
    let _ = send_engine_fire_and_forget(
        &state,
        DecorationEngineCommand::VisualProjection(visual_projection_batch(&initial)),
    );
    let host_async_handle = state.host_async_handle();
    let task = async move {
        while rx.changed().await.is_ok() {
            let snapshot = rx.borrow().clone();
            if !send_engine_fire_and_forget(
                &state,
                DecorationEngineCommand::VisualProjection(visual_projection_batch(&snapshot)),
            ) {
                break;
            }
        }
    };
    if let Some(async_handle) = host_async_handle {
        async_handle.spawn_with_name("decoration.visual_projection_subscriber", task);
    } else {
        spawn_host_subscriber("visual projection subscriber", task);
    }
}

fn apply_visual_projection_batch(state: &mut State, batch: &VisualProjectionBatch) -> bool {
    let mut changed = false;
    for projection in &batch.entries {
        if projection.request_id.is_empty() {
            continue;
        }
        let surface_key = projection.surface_id.to_string();
        let metadata = serde_json::json!({
            "request_id": projection.request_id,
            "surface_id": projection.surface_id,
            "pane_id": projection.pane_id,
            "encoding": projection.encoding,
            "byte_length": projection.payload.len(),
        });
        let request_surfaces = state
            .visual_projection_surfaces
            .entry(projection.request_id.clone())
            .or_default();
        let previous_surface_metadata =
            request_surfaces.insert(surface_key.clone(), metadata.clone());
        let request_surface_bytes = state
            .visual_projection_surface_bytes
            .entry(projection.request_id.clone())
            .or_default();
        let previous_surface_payload =
            request_surface_bytes.insert(surface_key, Arc::clone(&projection.payload));
        let previous_metadata = state
            .visual_projections
            .insert(projection.request_id.clone(), metadata.clone());
        let previous_payload = state.visual_projection_bytes.insert(
            projection.request_id.clone(),
            Arc::clone(&projection.payload),
        );
        changed |= previous_surface_metadata.as_ref() != Some(&metadata);
        changed |= previous_surface_payload.as_deref() != Some(projection.payload.as_ref());
        changed |= previous_metadata.as_ref() != Some(&metadata);
        changed |= previous_payload.as_deref() != Some(projection.payload.as_ref());
    }
    if changed {
        publish_scene_if_changed(state);
    }
    changed
}

fn retain_visual_projection_surfaces(state: &mut State, seen_surfaces: &BTreeSet<Uuid>) -> bool {
    let seen_surface_keys = seen_surfaces
        .iter()
        .map(Uuid::to_string)
        .collect::<BTreeSet<_>>();
    let before_metadata = state.visual_projection_surfaces.clone();
    let before_bytes = state.visual_projection_surface_bytes.clone();
    state.visual_projection_surfaces.retain(|_, surfaces| {
        surfaces.retain(|surface_id, _| seen_surface_keys.contains(surface_id));
        !surfaces.is_empty()
    });
    state.visual_projection_surface_bytes.retain(|_, surfaces| {
        surfaces.retain(|surface_id, _| seen_surface_keys.contains(surface_id));
        !surfaces.is_empty()
    });

    state.visual_projections.clear();
    state.visual_projection_bytes.clear();
    for (request_id, surfaces) in &state.visual_projection_surfaces {
        let Some((surface_id, metadata)) = surfaces.iter().next_back() else {
            continue;
        };
        state
            .visual_projections
            .insert(request_id.clone(), metadata.clone());
        if let Some(bytes) = state
            .visual_projection_surface_bytes
            .get(request_id)
            .and_then(|surface_bytes| surface_bytes.get(surface_id))
        {
            state
                .visual_projection_bytes
                .insert(request_id.clone(), Arc::clone(bytes));
        }
    }

    before_metadata != state.visual_projection_surfaces
        || before_bytes != state.visual_projection_surface_bytes
}

/// Reconcile `state.geometry` against an [`AttachLayoutSnapshot`].
/// Surfaces backed by a pane (non-`None` `pane_id`) update the plugin's
/// geometry record keyed by attach surface id; panes with no remaining visible
/// surfaces are removed. `state.activity` entries for removed panes are cleaned
/// up too so stale focus / zoom flags don't linger.
fn apply_attach_layout_snapshot(
    state: &mut State,
    snapshot: &bmux_attach_layout_protocol::attach_layout_protocol::AttachLayoutSnapshot,
) -> bool {
    use std::collections::BTreeSet;
    let mut changed = false;
    let mut seen_surfaces: BTreeSet<Uuid> = BTreeSet::new();
    let mut visible_surface_order = Vec::new();
    for surface in &snapshot.surfaces {
        let Some(pane_id) = surface.pane_id else {
            continue;
        };
        if !surface.visible {
            continue;
        }
        seen_surfaces.insert(surface.surface_id);
        visible_surface_order.push(surface.surface_id);
        let new_geometry = PaneGeometry {
            pane_id,
            rect: surface.rect.clone(),
            content_rect: surface.content_rect.clone(),
        };
        let prev = state.geometry.insert(surface.surface_id, new_geometry);
        if prev.as_ref() != state.geometry.get(&surface.surface_id) {
            changed = true;
        }
    }
    if state.visible_surface_order != visible_surface_order {
        state.visible_surface_order = visible_surface_order;
        changed = true;
    }
    // Drop panes that are no longer in the visible set.
    let drop_ids: Vec<Uuid> = state
        .geometry
        .keys()
        .filter(|id| !seen_surfaces.contains(id))
        .copied()
        .collect();
    for surface_id in drop_ids {
        let Some(removed) = state.geometry.remove(&surface_id) else {
            continue;
        };
        if geometry_for_pane(state, removed.pane_id).is_none() {
            state.activity.remove(&removed.pane_id);
            // Hiding a surface is not deletion of an explicit pane override.
            if let Some(override_style) = state.panes.get_mut(&removed.pane_id) {
                override_style.focused = false;
            }
        }
        changed = true;
    }
    changed |= retain_visual_projection_surfaces(state, &seen_surfaces);
    if changed {
        publish_scene_if_changed(state);
    }
    changed
}

/// Translate a `windows.pane-event` enum value to the decoration
/// plugin's local `pane-event` mirror. Both enums are structurally
/// identical by design; the local mirror exists so the decoration
/// BPDL doesn't import the windows BPDL.
fn translate_windows_event(event: &bmux_tabs_plugin_api::tabs_events::PaneEvent) -> PaneEvent {
    use bmux_tabs_plugin_api::tabs_events::PaneEvent as WinEvent;
    match event {
        WinEvent::Focused { pane_id } => PaneEvent::Focused { pane_id: *pane_id },
        WinEvent::Unfocused { pane_id } => PaneEvent::Unfocused { pane_id: *pane_id },
        WinEvent::Zoomed { pane_id } => PaneEvent::Zoomed { pane_id: *pane_id },
        WinEvent::Unzoomed { pane_id } => PaneEvent::Unzoomed { pane_id: *pane_id },
        WinEvent::Opened {
            pane_id,
            session_id,
        } => PaneEvent::Opened {
            pane_id: *pane_id,
            session_id: *session_id,
        },
        WinEvent::Closed { pane_id } => PaneEvent::Closed { pane_id: *pane_id },
        // The tabs-plugin-api does not carry the exit bit on
        // `status-changed` (the receiver is expected to re-query
        // `pane-state`). The decoration plugin defers to whatever
        // value it currently holds; mark as non-exited so we don't
        // mistakenly flip to "Exited" without evidence.
        WinEvent::StatusChanged { pane_id } => PaneEvent::StatusChanged {
            pane_id: *pane_id,
            exited: false,
        },
    }
}

fn startup_ready_gate_timeout(settings: Option<&bmux_toml::Value>) -> Option<Duration> {
    let Some(table) = settings.and_then(bmux_toml::Value::as_table) else {
        return Some(DEFAULT_STARTUP_READY_GATE_TIMEOUT);
    };
    if table
        .get("startup_ready_gate")
        .and_then(bmux_toml::Value::as_bool)
        == Some(false)
    {
        return None;
    }
    let timeout = table
        .get("startup_ready_timeout_ms")
        .and_then(bmux_toml::Value::as_integer)
        .and_then(|value| u64::try_from(value).ok())
        .map_or(DEFAULT_STARTUP_READY_GATE_TIMEOUT, Duration::from_millis);
    Some(timeout)
}

/// Re-export the public API types so downstream consumers can import
/// everything from this crate without pulling `bmux_decoration_plugin_api`
/// separately.
pub use bmux_decoration_plugin_api::decoration_state;

/// Canonical interface ids published by this plugin.
pub mod interface_ids {
    pub use bmux_decoration_plugin_api::decoration_commands::INTERFACE_ID as DECORATION_COMMANDS;
    pub use bmux_decoration_plugin_api::decoration_state::INTERFACE_ID as DECORATION_STATE;
    pub use bmux_scene_protocol::scene_protocol::INTERFACE_ID as SCENE_PROTOCOL;
}

/// Marker function used by tests to verify event-stream types round-trip.
#[must_use]
pub fn sample_event_for_pane(pane_id: Uuid) -> DecorationEvent {
    DecorationEvent::PaneRestyled { pane_id }
}

/// Name of the readiness signal the decoration plugin fires after
/// publishing its first [`DecorationScene`].
pub const SCENE_PUBLISHED_SIGNAL: &str = "scene-published";

// Runtime assertion (executed once at the top of the test suite) that
// the interface ids in the generated manifest and the typed-service
// registration match the BPDL-generated constants. A regression in
// either the BPDL schema or the manifest will surface immediately.
#[cfg(test)]
#[test]
fn interface_ids_match_bpdl_constants() {
    assert_eq!(
        bmux_decoration_plugin_api::decoration_state::INTERFACE_ID.as_str(),
        "decoration-state"
    );
    assert_eq!(
        bmux_decoration_plugin_api::decoration_commands::INTERFACE_ID.as_str(),
        "decoration-commands"
    );
    assert_eq!(
        bmux_scene_protocol::scene_protocol::INTERFACE_ID.as_str(),
        "scene-protocol"
    );
}

bmux_plugin_sdk::plugin!(DecorationPlugin, create = |_| Ok(DecorationPlugin::new()));

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_scene_protocol::scene_protocol::Rect as SceneRect;
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::path::Path;

    /// A directory of the test's own, also among a simulator build's files, which the
    /// plugin sees there.
    fn scratch_dir(prefix: &str) -> std::path::PathBuf {
        let dir = bmux_test_support::scratch_dir(prefix);
        switchy_fs::sync::create_dir_all(&dir).expect("scratch directory");
        dir
    }

    struct TestScriptBackend;

    impl ScriptBackend for TestScriptBackend {
        fn compile(
            &self,
            _path: &Path,
            _source: &str,
        ) -> Result<(), crate::scripting::ScriptError> {
            Ok(())
        }

        fn invoke(
            &self,
            _message: &ScriptMessage,
        ) -> Result<crate::scripting::DecorateOutcome, crate::scripting::ScriptError> {
            Ok(crate::scripting::DecorateOutcome {
                surfaces: BTreeMap::new(),
                pulses: BTreeMap::new(),
                input_result: None,
                duration: Duration::from_millis(0),
            })
        }

        fn name(&self) -> &'static str {
            "test"
        }

        fn is_functional(&self) -> bool {
            true
        }
    }

    struct RecordingScriptBackend {
        seen: Arc<Mutex<Vec<ScriptMessage>>>,
    }

    impl ScriptBackend for RecordingScriptBackend {
        fn compile(
            &self,
            _path: &Path,
            _source: &str,
        ) -> Result<(), crate::scripting::ScriptError> {
            Ok(())
        }

        fn invoke(
            &self,
            message: &ScriptMessage,
        ) -> Result<crate::scripting::DecorateOutcome, crate::scripting::ScriptError> {
            self.seen.lock().expect("seen lock").push(message.clone());
            Ok(crate::scripting::DecorateOutcome {
                surfaces: BTreeMap::new(),
                pulses: BTreeMap::new(),
                input_result: None,
                duration: Duration::from_millis(0),
            })
        }

        fn name(&self) -> &'static str {
            "recording-test"
        }

        fn is_functional(&self) -> bool {
            true
        }
    }

    fn visual_projection_envelope(
        request_id: &str,
        surface_id: Uuid,
        pane_id: Uuid,
        encoding: &str,
        payload: &[u8],
    ) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"BVPB");
        bytes.extend_from_slice(&1_u16.to_le_bytes());
        bytes.extend_from_slice(&1_u16.to_le_bytes());
        bytes.extend_from_slice(
            &u16::try_from(request_id.len())
                .expect("request len")
                .to_le_bytes(),
        );
        bytes.extend_from_slice(
            &u16::try_from(encoding.len())
                .expect("encoding len")
                .to_le_bytes(),
        );
        bytes.extend_from_slice(
            &u32::try_from(payload.len())
                .expect("payload len")
                .to_le_bytes(),
        );
        bytes.extend_from_slice(surface_id.as_bytes());
        bytes.extend_from_slice(pane_id.as_bytes());
        bytes.extend_from_slice(request_id.as_bytes());
        bytes.extend_from_slice(encoding.as_bytes());
        bytes.extend_from_slice(payload);
        bytes
    }

    fn block_on<F: Future>(fut: F) -> F::Output {
        use std::task::{Context, Poll};
        let waker = std::task::Waker::noop();
        let mut cx = Context::from_waker(waker);
        let mut pinned = std::pin::pin!(fut);
        loop {
            match pinned.as_mut().poll(&mut cx) {
                Poll::Ready(v) => return v,
                // The engine, on a thread of its own, has to answer.
                Poll::Pending => switchy_thread::thread::yield_now(),
            }
        }
    }

    #[test]
    fn new_plugin_has_ascii_default_border() {
        let plugin = DecorationPlugin::new();
        let handle = &plugin;
        let style = block_on(handle.default_border_style(&Call::detached())).unwrap();
        assert_eq!(style, BorderStyle::Ascii);
    }

    #[test]
    fn border_style_default_is_ascii() {
        assert_eq!(BorderStyle::default(), BorderStyle::Ascii);
    }

    #[test]
    fn query_unknown_pane_returns_default_style() {
        let plugin = DecorationPlugin::new();
        let handle = &plugin;
        let decoration = block_on(handle.pane_decoration(&Call::detached(), Uuid::nil()))
            .unwrap()
            .expect("default decoration always present");
        assert_eq!(decoration.border, BorderStyle::Ascii);
        assert_eq!(decoration.pane_id, Uuid::nil());
        assert!(!decoration.focused);
    }

    #[test]
    fn set_pane_border_persists_override() {
        let plugin = DecorationPlugin::new();
        let handle = &plugin;
        let pane = Uuid::from_u128(7);
        let res =
            block_on(handle.set_pane_border(&Call::detached(), pane, BorderStyle::Double)).unwrap();
        assert!(res.is_ok());
        let decoration = block_on(handle.pane_decoration(&Call::detached(), pane))
            .unwrap()
            .unwrap();
        assert_eq!(decoration.border, BorderStyle::Double);
    }

    #[test]
    fn set_default_border_changes_global_default() {
        let plugin = DecorationPlugin::new();
        let handle = &plugin;
        let res =
            block_on(handle.set_default_border(&Call::detached(), BorderStyle::None)).unwrap();
        assert!(res.is_ok());
        let default = block_on(handle.default_border_style(&Call::detached())).unwrap();
        assert_eq!(default, BorderStyle::None);
    }

    #[test]
    fn sample_event_constructs_tagged_variant() {
        let ev = sample_event_for_pane(Uuid::from_u128(1));
        if let DecorationEvent::PaneRestyled { pane_id } = ev {
            assert_eq!(pane_id, Uuid::from_u128(1));
        } else {
            panic!("expected pane_restyled variant");
        }
    }

    #[test]
    fn build_scene_is_empty_on_fresh_plugin() {
        let plugin = DecorationPlugin::new();
        let scene = plugin.build_scene();
        assert_eq!(scene.revision, 0);
        assert!(scene.surfaces.is_empty());
    }

    #[test]
    fn asymmetric_content_geometry_survives_surface_and_scene_publication() {
        let plugin = DecorationPlugin::new();
        let pane = Uuid::from_u128(0xa13);
        let rect = Rect {
            x: 2,
            y: 1,
            w: 30,
            h: 12,
        };
        let content_rect = Rect {
            x: 8,
            y: 3,
            w: 17,
            h: 7,
        };
        let expected_rect = rect.clone();
        let expected_content_rect = content_rect.clone();
        plugin.state.with_state(move |state| {
            state.geometry.insert(
                pane,
                PaneGeometry {
                    pane_id: pane,
                    rect: rect.clone(),
                    content_rect: content_rect.clone(),
                },
            );
            let surface = empty_surface_for(state, pane);
            assert_eq!(surface.rect, rect);
            assert_eq!(surface.content_rect, content_rect);
            publish_scene_if_changed(state);
        });

        let scene = plugin.build_scene();
        let surface = scene
            .surfaces
            .get(&pane)
            .expect("published pane decoration");
        assert_eq!(surface.rect, expected_rect);
        assert_eq!(surface.content_rect, expected_content_rect);
    }

    #[test]
    fn publish_scene_if_changed_skips_when_scene_output_is_unchanged() {
        let mut state = State::default();
        let pane = Uuid::from_u128(0xa11);
        state.geometry.insert(
            pane,
            PaneGeometry {
                pane_id: pane,
                rect: Rect {
                    x: 0,
                    y: 0,
                    w: 12,
                    h: 5,
                },
                content_rect: Rect {
                    x: 1,
                    y: 1,
                    w: 10,
                    h: 3,
                },
            },
        );
        state.activity.insert(
            pane,
            PaneActivity {
                pane_id: pane,
                focused: false,
                zoomed: false,
                status: PaneLifecycle::Running,
            },
        );

        publish_scene_if_changed(&mut state);
        assert_eq!(state.scene_revision, 1);
        publish_scene_if_changed(&mut state);
        assert_eq!(state.scene_revision, 1);

        state.activity_mut(pane).focused = true;
        publish_scene_if_changed(&mut state);
        assert_eq!(state.scene_revision, 2);
    }

    #[test]
    fn cached_scene_snapshot_does_not_advance_script_frame() {
        let plugin = DecorationPlugin::new();
        let pane = Uuid::from_u128(0xa12);
        seed_geometry(&plugin, pane, 12, 5);
        plugin.state.with_state(|state| {
            state.script_backend = Some(Box::new(TestScriptBackend));
            publish_scene_if_changed(state);
            assert_eq!(state.script_frame, 1);
        });

        let first = plugin.build_scene();
        let second = plugin.build_scene();

        assert_eq!(first, second);
        let script_frame = plugin.state.with_state(|state| state.script_frame);
        assert_eq!(script_frame, 1, "cached reads must be side-effect free");
    }

    #[test]
    fn direct_noop_style_mutations_do_not_publish_new_revision() {
        let mut state = State::default();
        set_default_border_direct(&mut state, BorderStyle::Single);
        let first_revision = state.scene_revision;

        set_default_border_direct(&mut state, BorderStyle::Single);
        assert_eq!(state.scene_revision, first_revision);

        let pane = Uuid::from_u128(0xa13);
        state.geometry.insert(
            pane,
            PaneGeometry {
                pane_id: pane,
                rect: rect(0, 0, 12, 5),
                content_rect: rect(1, 1, 10, 3),
            },
        );
        set_pane_border_direct(&mut state, pane, BorderStyle::Double);
        let second_revision = state.scene_revision;
        set_pane_border_direct(&mut state, pane, BorderStyle::Double);
        assert_eq!(state.scene_revision, second_revision);
    }

    // Helpers shared by the new theme-aware build-scene tests below.
    #[cfg(all(
        feature = "bundled-decoration-scripts",
        any(
            feature = "scripting-luajit",
            feature = "scripting-luau",
            feature = "scripting-lua54"
        )
    ))]
    fn header_texts(plugin: &DecorationPlugin, pane: Uuid) -> Vec<String> {
        plugin
            .build_scene()
            .surfaces
            .get(&pane)
            .map_or_default(|surface| {
                surface
                    .paint_commands
                    .iter()
                    .filter_map(|command| match command {
                        PaintCommand::Text { text, .. } => Some(text.clone()),
                        _ => None,
                    })
                    .collect()
            })
    }

    /// A theme applied on the engine thread must keep receiving metrics
    /// publications, not only the snapshot current at application time.
    #[cfg(all(
        feature = "bundled-decoration-scripts",
        any(
            feature = "scripting-luajit",
            feature = "scripting-luau",
            feature = "scripting-lua54"
        )
    ))]
    #[test]
    fn performance_header_follows_live_metrics_publications() {
        let mut builder = switchy_async::runtime::Builder::new();
        builder
            .flavor(switchy_async::RuntimeFlavor::MultiThread)
            .worker_threads(2);
        let runtime = builder.build().expect("test runtime");
        let plugin = DecorationPlugin::new();
        plugin
            .state
            .set_async_runtime(Some(bmux_plugin_sdk::rt::RuntimeContext::from_handle(
                runtime.handle(),
            )));
        let bus = Arc::new(bmux_plugin::EventBus::new());
        plugin.state.set_events(Some(Arc::clone(&bus)));
        let pane = Uuid::from_u128(0xfb4);
        seed_geometry(&plugin, pane, 60, 6);
        let kind = plugin_event_kind_from_string("bmux.performance/metrics-state".to_string());
        let snapshot = |cpu: f64, memory_mib: u64, count: u32| {
            json!({
                "system": { "memory_total_bytes": 64_u64 << 30 },
                "panes": { pane.to_string(): {
                    "available": true,
                    "cpu_percent": cpu,
                    "cpu_normalized_percent": cpu,
                    "memory_bytes": memory_mib << 20,
                    "process_count": count
                } }
            })
        };
        bus.register_state_channel::<serde_json::Value>(kind.clone(), snapshot(1.0, 1, 1));
        let header_kind =
            plugin_event_kind_from_string("bmux.performance/theme-header-state".to_string());
        bus.register_state_channel::<serde_json::Value>(header_kind.clone(), json!({}));
        let theme = r#"
            [script_access]
            state_channels = [
                "bmux.performance/metrics-state",
                "bmux.performance/theme-header-state",
            ]

            [components."performance.header"]
            entrypoint = "header"
            script = "performance_header"
        "#;
        apply_theme_extension_toml(&plugin.state, theme, &[], &ScriptHostAccess::default())
            .expect("theme applies");
        assert_eq!(header_texts(&plugin, pane), vec![" CPU 1% MEM 1M P 1 "]);

        // Awaited, so that the subscriber runs, and in a simulator build the engine's thread.
        let shows = |what, texts: &[&str]| {
            let pause = || switchy_async::time::sleep(bmux_test_support::wait::POLL_INTERVAL);
            let ready = || header_texts(&plugin, pane) == texts;
            runtime.block_on(bmux_test_support::wait::until_async(what, ready, pause));
        };
        bus.publish_state(&kind, snapshot(42.0, 300, 7))
            .expect("publish metrics");
        shows(
            "the header to show the published metrics",
            &[" CPU 42% MEM 300M P 7 "],
        );

        // The published header settings choose the figures, their order and
        // the CPU mode, and can hide the header.
        let mut raw = snapshot(42.0, 300, 7);
        raw["panes"][pane.to_string()]["cpu_percent"] = json!(336.0);
        bus.publish_state(&kind, raw).expect("publish metrics");
        bus.publish_state(
            &header_kind,
            json!({ "enabled": true, "metrics": ["process_count", "memory"] }),
        )
        .expect("publish header settings");
        shows(
            "the header to show the selected metrics",
            &[" P 7 MEM 300M "],
        );
        bus.publish_state(
            &header_kind,
            json!({
                "enabled": true,
                "metrics": ["cpu"],
                "cpu_percent_mode": "raw_core_sum"
            }),
        )
        .expect("publish header settings");
        shows("the header to show raw core-sum CPU", &[" CPU 336% "]);
        bus.publish_state(
            &header_kind,
            json!({ "enabled": false, "metrics": ["cpu"] }),
        )
        .expect("publish header settings");
        shows("a disabled header to be hidden", &[]);
    }

    // Seeding geometry and activity directly on the shared state lets
    // each test exercise `build_scene` without routing through the
    // full IPC path.
    fn seed_geometry(plugin: &DecorationPlugin, pane: Uuid, w: u16, h: u16) {
        plugin.state.with_state(move |state| {
            state.geometry.insert(
                pane,
                PaneGeometry {
                    pane_id: pane,
                    rect: Rect { x: 0, y: 0, w, h },
                    content_rect: Rect {
                        x: 1,
                        y: 1,
                        w: w.saturating_sub(2),
                        h: h.saturating_sub(2),
                    },
                },
            );
        });
    }

    fn set_activity(plugin: &DecorationPlugin, pane: Uuid, focused: bool, zoomed: bool) {
        plugin.state.with_state(move |state| {
            let entry = state.activity.entry(pane).or_insert(PaneActivity {
                pane_id: pane,
                focused: false,
                zoomed: false,
                status: PaneLifecycle::Running,
            });
            entry.focused = focused;
            entry.zoomed = zoomed;
        });
    }

    fn sample_theme() -> DecorationThemeExtension {
        DecorationThemeExtension {
            unfocused: BorderSpec {
                style: "single-line".to_string(),
                fg: "#1a4d1a".to_string(),
                bg: String::new(),
                gradient_from: String::new(),
                gradient_to: String::new(),
                gradient_axis: String::new(),
                glyphs_custom: Vec::new(),
            },
            focused: BorderSpec {
                style: "thick".to_string(),
                fg: "#39ff14".to_string(),
                bg: String::new(),
                gradient_from: String::new(),
                gradient_to: String::new(),
                gradient_axis: String::new(),
                glyphs_custom: Vec::new(),
            },
            zoomed: BorderSpec {
                style: "double".to_string(),
                fg: "#ffd700".to_string(),
                bg: String::new(),
                gradient_from: String::new(),
                gradient_to: String::new(),
                gradient_axis: String::new(),
                glyphs_custom: Vec::new(),
            },
            badges: bmux_decoration_plugin_api::decoration_state::BadgeSpec {
                running: String::new(),
                exited: String::new(),
            },
            animation: None,
            script: None,
            script_access: None,
            input: None,
            components: None,
        }
    }

    fn install_theme(plugin: &DecorationPlugin, theme: DecorationThemeExtension) {
        plugin.state.with_state(move |state| {
            state.current_theme = Some(theme);
        });
    }

    fn decoration_extension_from_theme(theme: &str) -> DecorationThemeExtension {
        let parsed = bmux_toml::from_str::<bmux_toml::Value>(theme).expect("theme TOML parses");
        let slice = parsed
            .get("plugins")
            .and_then(|plugins| plugins.get("bmux.decoration"))
            .expect("theme contains bmux.decoration plugin slice")
            .clone();
        bmux_toml::from_value(slice).expect("bmux.decoration plugin slice matches schema")
    }

    #[test]
    fn theme_extension_parses_script_access() {
        let theme = r##"
            [plugins."bmux.decoration"]
            script = "pulse"

            [plugins."bmux.decoration".unfocused]
            bg = ""
            fg = "#111111"
            glyphs_custom = []
            gradient_from = ""
            gradient_to = ""
            style = "single-line"

            [plugins."bmux.decoration".focused]
            bg = ""
            fg = "#ffffff"
            glyphs_custom = []
            gradient_from = ""
            gradient_to = ""
            style = "thick"

            [plugins."bmux.decoration".zoomed]
            bg = ""
            fg = "#ffff00"
            glyphs_custom = []
            gradient_from = ""
            gradient_to = ""
            style = "double"

            [plugins."bmux.decoration".badges]
            exited = "x"
            running = ">"

            [plugins."bmux.decoration".script_access]
            state_channels = ["third.party/state"]
            event_channels = ["third.party/events"]

            [[plugins."bmux.decoration".script_access.services]]
            capability = "third.party.read"
            kind = "query"
            interface_id = "metrics"
            operation = "pane"
        "##;
        let extension = decoration_extension_from_theme(theme);
        let access = extension.script_access.expect("script access parsed");
        assert_eq!(access.state_channels, vec!["third.party/state"]);
        assert_eq!(access.event_channels, vec!["third.party/events"]);
        assert_eq!(access.services[0].interface_id, "metrics");
    }

    #[test]
    fn script_state_subscription_enqueues_json_snapshot() {
        let plugin = DecorationPlugin::new();
        let bus = Arc::new(bmux_plugin::EventBus::new());
        plugin.state.set_events(Some(Arc::clone(&bus)));
        let kind = format!("test.decoration/state-{}", Uuid::new_v4());
        let event_kind = plugin_event_kind_from_string(kind.clone());
        bus.register_state_channel::<serde_json::Value>(event_kind, json!({ "value": 42 }));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let shared = plugin.state.clone();
        let kind_for_subscription = kind.clone();
        plugin.state.with_state({
            let seen = Arc::clone(&seen);
            move |state| {
                state.script_backend = Some(Box::new(RecordingScriptBackend { seen }));
                state.script_subscription_generation = 7;
                let generation = state.script_subscription_generation;
                install_script_event_subscriptions(
                    &shared,
                    state,
                    Some(
                        bmux_decoration_plugin_api::decoration_state::ScriptAccessSpec {
                            state_channels: vec![kind_for_subscription.clone()],
                            event_channels: Vec::new(),
                            services: Vec::new(),
                        },
                    ),
                    generation,
                );
            }
        });
        let seen = seen.lock().expect("seen lock");
        let event = seen
            .iter()
            .find_map(|message| match message {
                ScriptMessage::Event(event) => Some(event),
                ScriptMessage::Input(_) | ScriptMessage::Render(_) => None,
            })
            .expect("snapshot event delivered to script backend");
        assert_eq!(event.source, kind);
        assert_eq!(event.delivery, ScriptEventDelivery::State);
        assert!(event.snapshot);
        assert_eq!(event.payload["value"], 42);
    }

    #[test]
    fn stale_script_subscription_generation_is_ignored() {
        let plugin = DecorationPlugin::new();
        let kind =
            plugin_event_kind_from_string(format!("test.decoration/stale-{}", Uuid::new_v4()));
        plugin.state.with_state(|state| {
            state.script_backend = Some(Box::new(TestScriptBackend));
            state.script_subscription_generation = 2;
        });
        let event = bmux_plugin::JsonPluginEvent {
            interface: kind,
            delivery: bmux_plugin::DeliveryMode::State,
            payload: json!({ "value": "stale" }),
        };
        let accepted = enqueue_script_json_event(&plugin.state, &event, false, 1);
        assert!(!accepted, "stale subscription generation must stop");
        let script_events_empty = plugin
            .state
            .with_state(|state| state.script_events.is_empty());
        assert!(script_events_empty);
    }

    #[cfg(all(
        feature = "bundled-decoration-scripts",
        any(
            feature = "scripting-luajit",
            feature = "scripting-luau",
            feature = "scripting-lua54"
        )
    ))]
    fn install_extension_with_script(
        plugin: &DecorationPlugin,
        extension: DecorationThemeExtension,
    ) {
        let script = extension
            .script
            .as_deref()
            .and_then(|spec| resolve_decoration_script(&[], spec));
        plugin.state.with_state(move |state| {
            state.animation_hz = extension.animation.as_ref().map(|animation| animation.hz);
            install_script_components(state, &extension, &[], &ScriptHostAccess::default());
            state.current_theme = Some(extension);
            install_script_backend(state, script, ScriptHostAccess::default());
        });
    }

    fn box_border_of(scene: &DecorationScene, pane: &Uuid) -> PaintCommand {
        let surface = scene
            .surfaces
            .get(pane)
            .expect("surface should exist for seeded pane");
        surface
            .paint_commands
            .iter()
            .find(|c| matches!(c, PaintCommand::BoxBorder { .. }))
            .cloned()
            .expect("surface must carry a BoxBorder paint command")
    }

    #[test]
    fn build_scene_emits_themed_unfocused_border() {
        let plugin = DecorationPlugin::new();
        let pane = Uuid::from_u128(0xa1);
        seed_geometry(&plugin, pane, 20, 5);
        set_activity(&plugin, pane, false, false);
        install_theme(&plugin, sample_theme());
        let scene = plugin.build_scene();
        let PaintCommand::BoxBorder { glyphs, style, .. } = box_border_of(&scene, &pane) else {
            panic!("expected BoxBorder");
        };
        assert_eq!(glyphs, BorderGlyphs::SingleLine);
        assert_eq!(
            style.fg,
            Some(Color::Rgb {
                r: 0x1a,
                g: 0x4d,
                b: 0x1a,
            })
        );
    }

    #[test]
    fn build_scene_emits_themed_focused_border() {
        let plugin = DecorationPlugin::new();
        let pane = Uuid::from_u128(0xa2);
        seed_geometry(&plugin, pane, 20, 5);
        set_activity(&plugin, pane, true, false);
        install_theme(&plugin, sample_theme());
        let scene = plugin.build_scene();
        let PaintCommand::BoxBorder { glyphs, style, .. } = box_border_of(&scene, &pane) else {
            panic!("expected BoxBorder");
        };
        assert_eq!(glyphs, BorderGlyphs::Thick);
        assert_eq!(
            style.fg,
            Some(Color::Rgb {
                r: 0x39,
                g: 0xff,
                b: 0x14,
            })
        );
    }

    #[test]
    fn build_scene_emits_themed_zoomed_border() {
        let plugin = DecorationPlugin::new();
        let pane = Uuid::from_u128(0xa3);
        seed_geometry(&plugin, pane, 20, 5);
        set_activity(&plugin, pane, true, true);
        install_theme(&plugin, sample_theme());
        let scene = plugin.build_scene();
        let PaintCommand::BoxBorder { glyphs, style, .. } = box_border_of(&scene, &pane) else {
            panic!("expected BoxBorder");
        };
        assert_eq!(glyphs, BorderGlyphs::DoubleLine);
        assert_eq!(
            style.fg,
            Some(Color::Rgb {
                r: 0xff,
                g: 0xd7,
                b: 0x00,
            })
        );
    }

    #[test]
    fn build_scene_falls_back_to_rounded_when_theme_absent() {
        let plugin = DecorationPlugin::new();
        let pane = Uuid::from_u128(0xa4);
        seed_geometry(&plugin, pane, 20, 5);
        set_activity(&plugin, pane, false, false);
        let scene = plugin.build_scene();
        let PaintCommand::BoxBorder { glyphs, style, .. } = box_border_of(&scene, &pane) else {
            panic!("expected BoxBorder");
        };
        assert_eq!(glyphs, BorderGlyphs::Rounded);
        assert_eq!(
            style.fg,
            Some(Color::Named {
                name: NamedColor::White,
            })
        );
        assert!(!style.bold);
    }

    #[test]
    fn build_scene_default_focused_is_bold_bright_white() {
        let plugin = DecorationPlugin::new();
        let pane = Uuid::from_u128(0xa5);
        seed_geometry(&plugin, pane, 20, 5);
        set_activity(&plugin, pane, true, false);
        let scene = plugin.build_scene();
        let PaintCommand::BoxBorder { glyphs, style, .. } = box_border_of(&scene, &pane) else {
            panic!("expected BoxBorder");
        };
        assert_eq!(glyphs, BorderGlyphs::Rounded);
        assert_eq!(
            style.fg,
            Some(Color::Named {
                name: NamedColor::BrightWhite,
            })
        );
        assert!(style.bold);
    }

    #[test]
    fn build_scene_override_wins_over_theme() {
        let plugin = DecorationPlugin::new();
        let handle = &plugin;
        let pane = Uuid::from_u128(0xa6);
        seed_geometry(&plugin, pane, 20, 5);
        set_activity(&plugin, pane, false, false);
        install_theme(&plugin, sample_theme());
        // Explicit override: user chose Double. This must win even
        // though the theme's unfocused spec is SingleLine.
        block_on(handle.set_pane_border(&Call::detached(), pane, BorderStyle::Double))
            .unwrap()
            .expect("set");
        let scene = plugin.build_scene();
        let PaintCommand::BoxBorder { glyphs, .. } = box_border_of(&scene, &pane) else {
            panic!("expected BoxBorder");
        };
        assert_eq!(glyphs, BorderGlyphs::DoubleLine);
    }

    #[test]
    fn build_scene_horizontal_gradient_emits_four_gradient_runs() {
        let plugin = DecorationPlugin::new();
        let pane = Uuid::from_u128(0xa7);
        seed_geometry(&plugin, pane, 20, 5);
        set_activity(&plugin, pane, true, false);
        let mut theme = sample_theme();
        theme.focused.gradient_from = "#ff0000".to_string();
        theme.focused.gradient_to = "#0000ff".to_string();
        theme.focused.gradient_axis = "horizontal".to_string();
        install_theme(&plugin, theme);
        let scene = plugin.build_scene();
        let surface = scene.surfaces.get(&pane).expect("surface present");
        let gradients: Vec<_> = surface
            .paint_commands
            .iter()
            .filter(|c| matches!(c, PaintCommand::GradientRun { .. }))
            .collect();
        assert_eq!(
            gradients.len(),
            4,
            "horizontal gradient emits top/bottom/left/right runs"
        );
    }

    #[test]
    fn build_scene_vertical_gradient_emits_four_gradient_runs() {
        let plugin = DecorationPlugin::new();
        let pane = Uuid::from_u128(0xa8);
        seed_geometry(&plugin, pane, 20, 5);
        set_activity(&plugin, pane, true, false);
        let mut theme = sample_theme();
        theme.focused.gradient_from = "#00ff00".to_string();
        theme.focused.gradient_to = "#ff00ff".to_string();
        theme.focused.gradient_axis = "vertical".to_string();
        install_theme(&plugin, theme);
        let scene = plugin.build_scene();
        let surface = scene.surfaces.get(&pane).expect("surface present");
        let gradients: Vec<_> = surface
            .paint_commands
            .iter()
            .filter(|c| matches!(c, PaintCommand::GradientRun { .. }))
            .collect();
        assert_eq!(gradients.len(), 4);
    }

    #[test]
    fn build_scene_diagonal_gradient_emits_cell_grids() {
        let plugin = DecorationPlugin::new();
        let pane = Uuid::from_u128(0xa9);
        seed_geometry(&plugin, pane, 20, 5);
        set_activity(&plugin, pane, true, false);
        let mut theme = sample_theme();
        theme.focused.gradient_from = "#ff0000".to_string();
        theme.focused.gradient_to = "#0000ff".to_string();
        theme.focused.gradient_axis = "diagonal".to_string();
        install_theme(&plugin, theme);
        let scene = plugin.build_scene();
        let surface = scene.surfaces.get(&pane).expect("surface present");
        let cell_grids: Vec<_> = surface
            .paint_commands
            .iter()
            .filter(|c| matches!(c, PaintCommand::CellGrid { .. }))
            .collect();
        // Top + bottom + left + right = 4 CellGrids (left+right only
        // emitted when height > 2).
        assert_eq!(cell_grids.len(), 4);
    }

    #[test]
    fn parse_hex_color_handles_valid_and_invalid_inputs() {
        assert_eq!(
            parse_hex_color("#39ff14"),
            Some(Color::Rgb {
                r: 0x39,
                g: 0xff,
                b: 0x14,
            })
        );
        assert_eq!(parse_hex_color("39ff14"), None);
        assert_eq!(parse_hex_color("#xyz000"), None);
        assert_eq!(parse_hex_color(""), None);
        assert_eq!(parse_hex_color("#fff"), None);
    }

    #[test]
    fn parse_gradient_axis_accepts_kebab_and_snake() {
        assert_eq!(parse_gradient_axis("horizontal"), GradientAxis::Horizontal);
        assert_eq!(parse_gradient_axis("Vertical"), GradientAxis::Vertical);
        assert_eq!(parse_gradient_axis("diagonal"), GradientAxis::Diagonal);
        assert_eq!(parse_gradient_axis(""), GradientAxis::Horizontal);
        assert_eq!(parse_gradient_axis("unknown"), GradientAxis::Horizontal);
    }

    #[test]
    fn setting_pane_border_publishes_scene() {
        let plugin = DecorationPlugin::new();
        let handle = &plugin;
        let pane = Uuid::from_u128(42);
        // Seed geometry first — `build_scene` now uses `state.geometry`
        // as the authoritative set of visible panes. Setting an
        // override via `set-pane-border` only affects paint-command
        // selection for panes that also have geometry reported to the
        // plugin.
        plugin.state.with_state(move |state| {
            state.geometry.insert(
                pane,
                PaneGeometry {
                    pane_id: pane,
                    rect: Rect {
                        x: 0,
                        y: 0,
                        w: 20,
                        h: 5,
                    },
                    content_rect: Rect {
                        x: 1,
                        y: 1,
                        w: 18,
                        h: 3,
                    },
                },
            );
        });
        block_on(handle.set_pane_border(&Call::detached(), pane, BorderStyle::Single))
            .unwrap()
            .expect("set");
        let scene = plugin.build_scene();
        assert!(scene.revision >= 1);
        assert!(scene.surfaces.contains_key(&pane));
    }

    #[test]
    fn initial_scene_publication_is_visible() {
        let plugin = DecorationPlugin::new();
        let before = plugin.build_scene().revision;
        assert_eq!(before, 0);
        let _ = send_engine_command_blocking(&plugin.state, |reply| {
            DecorationEngineCommand::PublishInitialScene { reply }
        });
        let after = plugin.build_scene().revision;
        assert!(after > before);
    }

    #[test]
    fn generated_provider_registers_the_direct_decoration_state_client() {
        let mut registry = bmux_plugin_sdk::TypedServiceRegistry::new();
        crate::declaration::provides::decoration_state::v1::register(
            Arc::new(DecorationPlugin::new()),
            Call::detached(),
            &mut registry,
        )
        .expect("register");
        let cap = bmux_plugin_sdk::HostScope::new("bmux.decoration.read").expect("cap");
        let handle = registry
            .get(
                &cap,
                ServiceKind::Query,
                bmux_decoration_plugin_api::decoration_state::INTERFACE_ID.as_str(),
            )
            .expect("handle present");
        let client = bmux_decoration_plugin_api::decoration_state::v1::Client::<
            bmux_plugin_sdk::PluginHostServices,
        >::from_handle(handle)
        .expect("direct client");
        let style = block_on(client.default_border_style()).expect("default border");
        assert_eq!(style, BorderStyle::default());
    }

    #[test]
    fn startup_ready_gate_settings_default_enabled() {
        assert_eq!(
            startup_ready_gate_timeout(None),
            Some(DEFAULT_STARTUP_READY_GATE_TIMEOUT)
        );
    }

    #[test]
    fn startup_ready_gate_settings_can_disable_gate() {
        let settings = bmux_toml::Value::Table(bmux_toml::Table::from_iter([(
            "startup_ready_gate".to_string(),
            bmux_toml::Value::Boolean(false),
        )]));
        assert_eq!(startup_ready_gate_timeout(Some(&settings)), None);
    }

    #[test]
    fn startup_ready_gate_settings_can_override_timeout() {
        let settings = bmux_toml::Value::Table(bmux_toml::Table::from_iter([(
            "startup_ready_timeout_ms".to_string(),
            bmux_toml::Value::Integer(75),
        )]));
        assert_eq!(
            startup_ready_gate_timeout(Some(&settings)),
            Some(Duration::from_millis(75))
        );
    }

    #[test]
    fn style_for_focus_flags_bold_when_focused() {
        assert!(style_for_focus(true).bold);
        assert!(!style_for_focus(false).bold);
    }

    /// Nobody tells of every pane that closes: hundreds of panes that had the focus and are gone
    /// must not stay here.
    #[test]
    fn panes_that_are_gone_leave_no_activity_behind() {
        use bmux_pane_runtime_plugin_api::pane_runtime_focus::{
            FocusSnapshot, SessionFocusStateMap,
        };

        let mut state = State::default();
        let kept = Uuid::from_u128(u128::MAX);
        let mut focus = |panes: &[Uuid]| {
            let entries = panes.iter().map(|pane| {
                let focused = FocusSnapshot {
                    focused_pane_id: *pane,
                    zoomed_pane_id: None,
                };
                (*pane, focused)
            });
            let snapshot = SessionFocusStateMap {
                entries: entries.collect(),
                revision: 1,
            };
            apply_focus_state_map(&mut state, &snapshot);
            state.activity.keys().copied().collect::<Vec<_>>()
        };
        for session in 0..300 {
            let panes = focus(&[kept, Uuid::from_u128(session)]);
            assert_eq!(panes.len(), 2);
        }
        assert_eq!(focus(&[kept]), [kept]);
    }

    // ─── PR 2: geometry + activity wiring ─────────────────────────

    fn rect(x: u16, y: u16, w: u16, h: u16) -> SceneRect {
        SceneRect { x, y, w, h }
    }

    #[test]
    fn apply_attach_layout_snapshot_caches_rects_and_publishes_scene() {
        use bmux_attach_layout_protocol::attach_layout_protocol::{
            AttachLayoutSnapshot, AttachSurfaceSummary,
        };
        let plugin = DecorationPlugin::new();
        let pane = Uuid::from_u128(100);
        let before = plugin.build_scene().revision;
        let snapshot = AttachLayoutSnapshot {
            surfaces: vec![AttachSurfaceSummary {
                surface_id: pane,
                pane_id: Some(pane),
                rect: rect(0, 0, 20, 5),
                content_rect: rect(1, 1, 18, 3),
                visible: true,
            }],
            revision: 1,
        };
        plugin.state.with_state(move |state| {
            apply_attach_layout_snapshot(state, &snapshot);
        });
        let after = plugin.build_scene().revision;
        assert!(after > before);
        let handle = &plugin;
        let geom = block_on(handle.pane_geometry(&Call::detached(), pane))
            .unwrap()
            .expect("geometry cached");
        assert_eq!(geom.rect, rect(0, 0, 20, 5));
        assert_eq!(geom.content_rect, rect(1, 1, 18, 3));
    }

    #[test]
    fn apply_attach_layout_snapshot_skips_publication_for_unchanged_rects() {
        use bmux_attach_layout_protocol::attach_layout_protocol::{
            AttachLayoutSnapshot, AttachSurfaceSummary,
        };
        let plugin = DecorationPlugin::new();
        let pane = Uuid::from_u128(101);
        let snapshot = AttachLayoutSnapshot {
            surfaces: vec![AttachSurfaceSummary {
                surface_id: pane,
                pane_id: Some(pane),
                rect: rect(0, 0, 10, 5),
                content_rect: rect(1, 1, 8, 3),
                visible: true,
            }],
            revision: 1,
        };
        let snapshot_for_first = snapshot.clone();
        plugin.state.with_state(move |state| {
            apply_attach_layout_snapshot(state, &snapshot_for_first);
        });
        let r1 = plugin.build_scene().revision;
        plugin.state.with_state(move |state| {
            apply_attach_layout_snapshot(state, &snapshot);
        });
        let r2 = plugin.build_scene().revision;
        assert_eq!(r1, r2, "unchanged geometry must not publish a new revision");
    }

    #[test]
    fn pane_event_focused_updates_activity_and_override() {
        let plugin = DecorationPlugin::new();
        let handle = &plugin;
        let pane = Uuid::from_u128(200);
        // Pre-populate an override so we can verify the focus mirror.
        block_on(handle.set_pane_border(&Call::detached(), pane, BorderStyle::Single))
            .unwrap()
            .expect("set");
        block_on(handle.notify_pane_event(&Call::detached(), PaneEvent::Focused { pane_id: pane }))
            .unwrap()
            .expect("focus");
        let activity = block_on(handle.pane_activity(&Call::detached(), pane))
            .unwrap()
            .expect("activity cached");
        assert!(activity.focused);
        let deco = block_on(handle.pane_decoration(&Call::detached(), pane))
            .unwrap()
            .expect("deco");
        assert!(deco.focused);
    }

    #[test]
    fn pane_event_focused_unfocuses_other_panes() {
        let plugin = DecorationPlugin::new();
        let handle = &plugin;
        let a = Uuid::from_u128(301);
        let b = Uuid::from_u128(302);
        block_on(handle.notify_pane_event(&Call::detached(), PaneEvent::Focused { pane_id: a }))
            .unwrap()
            .expect("a");
        block_on(handle.notify_pane_event(&Call::detached(), PaneEvent::Focused { pane_id: b }))
            .unwrap()
            .expect("b");
        let activity_a = block_on(handle.pane_activity(&Call::detached(), a))
            .unwrap()
            .expect("a cached");
        let activity_b = block_on(handle.pane_activity(&Call::detached(), b))
            .unwrap()
            .expect("b cached");
        assert!(
            !activity_a.focused,
            "a must have lost focus when b was focused"
        );
        assert!(activity_b.focused);
    }

    #[test]
    fn pane_event_zoomed_sets_zoom_flag() {
        let plugin = DecorationPlugin::new();
        let handle = &plugin;
        let pane = Uuid::from_u128(400);
        block_on(handle.notify_pane_event(&Call::detached(), PaneEvent::Zoomed { pane_id: pane }))
            .unwrap()
            .expect("zoom");
        let a = block_on(handle.pane_activity(&Call::detached(), pane))
            .unwrap()
            .expect("cached");
        assert!(a.zoomed);
        block_on(
            handle.notify_pane_event(&Call::detached(), PaneEvent::Unzoomed { pane_id: pane }),
        )
        .unwrap()
        .expect("unzoom");
        let a = block_on(handle.pane_activity(&Call::detached(), pane))
            .unwrap()
            .expect("cached");
        assert!(!a.zoomed);
    }

    #[test]
    fn pane_event_status_changed_sets_lifecycle() {
        let plugin = DecorationPlugin::new();
        let handle = &plugin;
        let pane = Uuid::from_u128(500);
        block_on(handle.notify_pane_event(
            &Call::detached(),
            PaneEvent::StatusChanged {
                pane_id: pane,
                exited: true,
            },
        ))
        .unwrap()
        .expect("exited");
        let a = block_on(handle.pane_activity(&Call::detached(), pane))
            .unwrap()
            .expect("cached");
        assert_eq!(a.status, PaneLifecycle::Exited);
    }

    #[test]
    fn dropping_pane_from_attach_layout_clears_all_state() {
        use bmux_attach_layout_protocol::attach_layout_protocol::{
            AttachLayoutSnapshot, AttachSurfaceSummary,
        };
        let plugin = DecorationPlugin::new();
        let handle = &plugin;
        let pane = Uuid::from_u128(600);
        block_on(handle.set_pane_border(&Call::detached(), pane, BorderStyle::Double))
            .unwrap()
            .expect("set");
        let snapshot = AttachLayoutSnapshot {
            surfaces: vec![AttachSurfaceSummary {
                surface_id: pane,
                pane_id: Some(pane),
                rect: rect(0, 0, 10, 5),
                content_rect: rect(1, 1, 8, 3),
                visible: true,
            }],
            revision: 1,
        };
        let snapshot_for_apply = snapshot.clone();
        plugin.state.with_state(move |state| {
            apply_attach_layout_snapshot(state, &snapshot_for_apply);
        });
        block_on(handle.notify_pane_event(&Call::detached(), PaneEvent::Focused { pane_id: pane }))
            .unwrap()
            .expect("focus");
        // Empty snapshot — pane disappears from the attach layout and
        // the decoration plugin drops all state for it.
        let empty = AttachLayoutSnapshot {
            surfaces: Vec::new(),
            revision: 2,
        };
        plugin.state.with_state(move |state| {
            apply_attach_layout_snapshot(state, &empty);
        });
        assert!(
            block_on(handle.pane_geometry(&Call::detached(), pane))
                .unwrap()
                .is_none()
        );
        assert!(
            block_on(handle.pane_activity(&Call::detached(), pane))
                .unwrap()
                .is_none()
        );
        let deco = block_on(handle.pane_decoration(&Call::detached(), pane))
            .unwrap()
            .expect("default");
        assert!(!deco.focused);
    }

    #[test]
    fn build_scene_keys_floating_decoration_by_surface_id() {
        use bmux_attach_layout_protocol::attach_layout_protocol::{
            AttachLayoutSnapshot, AttachSurfaceSummary,
        };
        let plugin = DecorationPlugin::new();
        let pane = Uuid::from_u128(699);
        let surface_id = Uuid::from_u128(700);
        let snapshot = AttachLayoutSnapshot {
            surfaces: vec![AttachSurfaceSummary {
                surface_id,
                pane_id: Some(pane),
                rect: rect(2, 3, 20, 5),
                content_rect: rect(3, 4, 18, 3),
                visible: true,
            }],
            revision: 1,
        };
        plugin.state.with_state(move |state| {
            apply_attach_layout_snapshot(state, &snapshot);
        });
        let scene = plugin.build_scene();
        assert!(!scene.surfaces.contains_key(&pane));
        let surface = scene
            .surfaces
            .get(&surface_id)
            .expect("floating surface decoration is keyed by surface id");
        assert_eq!(surface.surface_id, surface_id);
        assert_eq!(surface.rect, rect(2, 3, 20, 5));
        assert_eq!(surface.content_rect, rect(3, 4, 18, 3));
        assert!(
            surface
                .paint_commands
                .iter()
                .any(|cmd| matches!(cmd, PaintCommand::BoxBorder { .. }))
        );
    }

    #[test]
    fn build_scene_includes_geometry_when_pane_has_override_and_layout() {
        use bmux_attach_layout_protocol::attach_layout_protocol::{
            AttachLayoutSnapshot, AttachSurfaceSummary,
        };
        let plugin = DecorationPlugin::new();
        let handle = &plugin;
        let pane = Uuid::from_u128(700);
        block_on(handle.set_pane_border(&Call::detached(), pane, BorderStyle::Single))
            .unwrap()
            .expect("set");
        let snapshot = AttachLayoutSnapshot {
            surfaces: vec![AttachSurfaceSummary {
                surface_id: pane,
                pane_id: Some(pane),
                rect: rect(2, 3, 20, 5),
                content_rect: rect(3, 4, 18, 3),
                visible: true,
            }],
            revision: 1,
        };
        plugin.state.with_state(move |state| {
            apply_attach_layout_snapshot(state, &snapshot);
        });
        let scene = plugin.build_scene();
        let surface = scene.surfaces.get(&pane).expect("surface present");
        assert_eq!(surface.rect, rect(2, 3, 20, 5));
        assert_eq!(surface.content_rect, rect(3, 4, 18, 3));
        assert!(surface.paint_commands.iter().any(|cmd| {
            matches!(
                cmd,
                PaintCommand::BoxBorder {
                    glyphs: BorderGlyphs::SingleLine,
                    ..
                }
            )
        }));
    }

    // The subscriber runs on the host runtime through plug-rt; this test is
    // that host.
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn event_bus_focus_change_updates_scene_paint_commands() {
        use bmux_attach_layout_protocol::attach_layout_protocol::{
            AttachLayoutSnapshot, AttachSurfaceSummary,
        };
        use bmux_tabs_plugin_api::tabs_events::PaneEvent as WindowsPaneEvent;

        let bus = Arc::new(bmux_plugin::EventBus::new());
        bus.register_channel::<WindowsPaneEvent>(bmux_tabs_plugin_api::tabs_events::EVENT_KIND);

        let plugin = DecorationPlugin::new();
        plugin.state.set_events(Some(Arc::clone(&bus)));
        spawn_windows_pane_event_subscriber(plugin.state.clone());
        let pane = Uuid::from_u128(701);
        plugin.state.with_state(move |state| {
            apply_attach_layout_snapshot(
                state,
                &AttachLayoutSnapshot {
                    surfaces: vec![AttachSurfaceSummary {
                        surface_id: pane,
                        pane_id: Some(pane),
                        rect: rect(2, 3, 20, 5),
                        content_rect: rect(3, 4, 18, 3),
                        visible: true,
                    }],
                    revision: 1,
                },
            );
        });

        bus.emit(
            &bmux_tabs_plugin_api::tabs_events::EVENT_KIND,
            WindowsPaneEvent::Focused { pane_id: pane },
        )
        .expect("emit focus event");

        let focused_scene = wait_for_scene(&plugin, |scene| {
            scene.surfaces.get(&pane).is_some_and(|surface| {
                surface
                    .paint_commands
                    .iter()
                    .any(|cmd| matches!(cmd, PaintCommand::BoxBorder { style, .. } if style.bold))
            })
        })
        .await;
        let surface = focused_scene.surfaces.get(&pane).expect("surface present");
        assert_eq!(surface.content_rect, rect(3, 4, 18, 3));
    }

    async fn wait_for_scene<F>(
        plugin: &DecorationPlugin,
        predicate: F,
    ) -> bmux_scene_protocol::scene_protocol::DecorationScene
    where
        F: Fn(&bmux_scene_protocol::scene_protocol::DecorationScene) -> bool,
    {
        let mut scene = plugin.build_scene();
        let ready = || {
            scene = plugin.build_scene();
            predicate(&scene)
        };
        let pause = || switchy_async::time::sleep(bmux_test_support::wait::POLL_INTERVAL);
        bmux_test_support::wait::until_async("the retained decoration scene update", ready, pause)
            .await;
        scene
    }

    // PR 3: scene-state publication. The decoration plugin publishes a
    // retained `DecorationScene` on the typed event bus every time state
    // mutates; late attach clients hydrate from the current value.
    #[test]
    fn publish_scene_if_changed_publishes_retained_scene_when_channel_registered() {
        // Register the state channel first (as `activate()` would).
        let bus = Arc::new(bmux_plugin::EventBus::new());
        let _sender = bus
            .register_state_channel::<bmux_scene_protocol::scene_protocol::DecorationScene>(
                bmux_scene_protocol::scene_protocol::STATE_KIND,
                empty_scene(),
            );

        let (_initial, mut rx) = bus
            .subscribe_state::<bmux_scene_protocol::scene_protocol::DecorationScene>(
                &bmux_scene_protocol::scene_protocol::STATE_KIND,
            )
            .expect("subscribe");

        let plugin = DecorationPlugin::new();
        plugin.state.set_events(Some(bus));
        let handle = &plugin;
        let pane = Uuid::from_u128(900);
        block_on(handle.set_pane_border(&Call::detached(), pane, BorderStyle::Single))
            .unwrap()
            .expect("set");

        assert!(rx.has_changed().expect("state channel open"));
        let scene = rx.borrow_and_update().clone();
        assert!(scene.revision >= 1);
    }

    // ── PR 4: theme-extension + bundled presets ─────────────────

    #[test]
    fn validate_theme_extension_accepts_valid_toml() {
        let text = r##"
        [unfocused]
        style = "rounded"
        fg = "#1a4d1a"
        bg = ""
        gradient_from = ""
        gradient_to = ""
        glyphs_custom = []

        [focused]
        style = "thick"
        fg = "#39ff14"
        bg = ""
        gradient_from = ""
        gradient_to = ""
        glyphs_custom = []

        [zoomed]
        style = "double"
        fg = "#ffd700"
        bg = ""
        gradient_from = ""
        gradient_to = ""
        glyphs_custom = []

        [badges]
        running = ">"
        exited  = "x"
        "##;
        assert_eq!(validate_theme_extension_toml(text), ValidationResult::Ok);
    }

    #[test]
    fn validate_theme_extension_defaults_omitted_toml_fields() {
        let text = "[unfocused]\nstyle = 'rounded'\nfg = '#1a4d1a'\n";
        assert_eq!(validate_theme_extension_toml(text), ValidationResult::Ok);
        let parsed = parse_decoration_extension(text).expect("partial theme");
        assert_eq!(parsed.unfocused.fg, "#1a4d1a");
        assert_eq!(parsed.unfocused.bg, "");
    }

    #[test]
    fn validate_theme_extension_rejects_syntactically_broken_toml() {
        let text = "this is not toml {{{{";
        let result = validate_theme_extension_toml(text);
        assert!(matches!(result, ValidationResult::Errors { .. }));
    }

    #[test]
    fn current_theme_extension_returns_none_on_fresh_plugin() {
        let plugin = DecorationPlugin::new();
        let handle = &plugin;
        assert!(
            block_on(handle.current_theme_extension(&Call::detached()))
                .unwrap()
                .is_none()
        );
    }

    // ─── PR 5: Luau scripting ─────────────────────────────────────

    #[test]
    fn theme_without_script_field_still_parses() {
        let extension: DecorationThemeExtension = bmux_toml::from_value(
            bmux_toml::from_str::<bmux_toml::Value>(
                r##"
[unfocused]
style = "rounded"
fg = "#606060"
bg = ""
gradient_from = ""
gradient_to = ""
glyphs_custom = []

[focused]
style = "thick"
fg = "#e0e0e0"
bg = ""
gradient_from = ""
gradient_to = ""
glyphs_custom = []

[zoomed]
style = "double"
fg = "#ffffff"
bg = ""
gradient_from = ""
gradient_to = ""
glyphs_custom = []

[badges]
running = ""
exited = ""
"##,
            )
            .expect("parse extension"),
        )
        .expect("extension parses");
        assert!(
            extension.script.is_none(),
            "extension does not declare a script"
        );
    }

    #[cfg(feature = "bundled-decoration-scripts")]
    #[test]
    fn resolve_decoration_script_matches_bundled_name() {
        let tmp = scratch_dir("bmux-script-test");
        let resolved = resolve_decoration_script(std::slice::from_ref(&tmp), "pulse")
            .expect("bundled `pulse` script must resolve by bare name");
        assert!(
            resolved.source.contains("function decorate"),
            "resolved pulse source must contain a decorate function"
        );
        assert_eq!(resolved.path.to_str(), Some("bundled:pulse"));
    }

    #[test]
    fn resolve_decoration_script_reads_filesystem_path() {
        let tmp = scratch_dir("bmux-script-test");
        switchy_fs::sync::create_dir_all(tmp.join("decorations")).expect("mkdir");
        let rel = "decorations/test.lua";
        let body = "function decorate(message) return {} end\n";
        switchy_fs::sync::write(tmp.join(rel), body).expect("write script");
        let resolved = resolve_decoration_script(std::slice::from_ref(&tmp), rel)
            .expect("filesystem script must resolve against config_dir");
        assert_eq!(resolved.source, body);
        assert!(resolved.path.ends_with(rel));
    }

    #[test]
    fn resolve_decoration_script_refuses_escapes_oversized_and_special_files() {
        let root = scratch_dir("bmux-script-test");
        let config = root.join("config");
        switchy_fs::sync::create_dir_all(&config).expect("mkdir");
        let body = "function decorate(message) return {} end\n";
        switchy_fs::sync::write(root.join("outside.lua"), body).expect("write outside");
        assert!(
            resolve_decoration_script(std::slice::from_ref(&config), "../outside.lua").is_none()
        );
        switchy_fs::sync::write(
            config.join("huge.lua"),
            vec![b'-'; MAX_DECORATION_SCRIPT_BYTES + 1],
        )
        .expect("write huge");
        assert!(resolve_decoration_script(std::slice::from_ref(&config), "huge.lua").is_none());
        let absolute = config.join("huge.lua");
        assert!(resolve_decoration_script(&[], absolute.to_str().expect("utf-8")).is_none());
        assert!(resolve_decoration_script(&[], &root.display().to_string()).is_none());
        // No FIFO can be made among simulated files.
        #[cfg(all(unix, not(feature = "simulator")))]
        {
            use std::os::unix::ffi::OsStrExt as _;
            let fifo = config.join("fifo.lua");
            let name = std::ffi::CString::new(fifo.as_os_str().as_bytes()).expect("path");
            // SAFETY: name is NUL terminated and mkfifo retains no pointers.
            assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
            // A FIFO with no writer would block a plain read forever.
            assert!(resolve_decoration_script(std::slice::from_ref(&config), "fifo.lua").is_none());
        }
        let _ = switchy_fs::sync::remove_dir_all(root);
    }

    #[test]
    fn resolve_decoration_script_returns_none_for_unknown_name() {
        let tmp = scratch_dir("bmux-script-test");
        assert!(resolve_decoration_script(std::slice::from_ref(&tmp), "no-such-script").is_none());
    }

    #[cfg(any(
        feature = "scripting-luajit",
        feature = "scripting-luau",
        feature = "scripting-lua54"
    ))]
    #[test]
    fn install_script_backend_compiles_and_stores_backend() {
        let mut state = State::default();
        install_script_backend(
            &mut state,
            Some(ResolvedScript {
                path: PathBuf::from("bundled:test"),
                source: "function decorate(message) return {} end".into(),
            }),
            ScriptHostAccess::default(),
        );
        assert!(
            state.script_backend.is_some(),
            "backend must be installed after a successful compile"
        );
        assert_eq!(
            state.script_path.as_deref(),
            Some(Path::new("bundled:test"))
        );
        assert!(state.script_started_at.is_some());
        assert!(state.script_source_hash.is_some());
    }

    #[cfg(any(
        feature = "scripting-luajit",
        feature = "scripting-luau",
        feature = "scripting-lua54"
    ))]
    #[test]
    fn install_script_backend_preserves_identical_script_backend() {
        let mut state = State::default();
        let script = ResolvedScript {
            path: PathBuf::from("bundled:test"),
            source: "function decorate(message) return {} end".into(),
        };
        install_script_backend(
            &mut state,
            Some(script.clone()),
            ScriptHostAccess::default(),
        );
        let started_at = state
            .script_started_at
            .expect("initial install records start instant");
        let source_hash = state
            .script_source_hash
            .expect("initial install records source hash");
        state.script_frame = 42;

        install_script_backend(&mut state, Some(script), ScriptHostAccess::default());

        assert_eq!(state.script_started_at, Some(started_at));
        assert_eq!(state.script_source_hash, Some(source_hash));
        assert_eq!(state.script_frame, 42, "frame is preserved");
    }

    #[test]
    fn install_script_backend_discards_on_compile_failure() {
        let mut state = State::default();
        install_script_backend(
            &mut state,
            Some(ResolvedScript {
                path: PathBuf::from("bundled:broken"),
                source: "function decorate(ctx return {}".into(),
            }),
            ScriptHostAccess::default(),
        );
        assert!(
            state.script_backend.is_none(),
            "compile failure must leave backend unset"
        );
    }

    #[cfg(any(
        feature = "scripting-luajit",
        feature = "scripting-luau",
        feature = "scripting-lua54"
    ))]
    #[test]
    fn build_scene_merges_script_paint_commands_for_known_geometry() {
        let plugin = DecorationPlugin::new();
        let pane = Uuid::from_u128(777);
        plugin.state.with_state(move |state| {
            install_script_backend(
                state,
                Some(ResolvedScript {
                    path: PathBuf::from("bundled:test"),
                    source: r#"
                        function decorate(message)
                            if message.kind ~= "render" then
                                return nil
                            end
                            local surfaces = {}
                            for _, pane in ipairs(message.panes or {}) do
                                surfaces[pane.id] = {
                                    {
                                        kind = "text",
                                        col = pane.rect.x,
                                        row = pane.rect.y,
                                        z = 5,
                                        text = "hi",
                                        style = {},
                                    },
                                }
                            end
                            return { surfaces = surfaces }
                        end
                    "#
                    .into(),
                }),
                ScriptHostAccess::default(),
            );
            state.geometry.insert(
                pane,
                PaneGeometry {
                    pane_id: pane,
                    rect: SceneRect {
                        x: 3,
                        y: 4,
                        w: 10,
                        h: 2,
                    },
                    content_rect: SceneRect {
                        x: 4,
                        y: 5,
                        w: 8,
                        h: 0,
                    },
                },
            );
            publish_scene_if_changed(state);
        });
        let scene = plugin.build_scene();
        let surface = scene.surfaces.get(&pane).expect("surface emitted");
        let text_cmd = surface
            .paint_commands
            .iter()
            .find_map(|cmd| match cmd {
                PaintCommand::Text { col, row, text, .. } => Some((*col, *row, text.clone())),
                _ => None,
            })
            .expect("script's text paint command must appear in the scene");
        assert_eq!(text_cmd, (3, 4, "hi".to_string()));
    }

    #[test]
    fn visual_projection_envelope_decodes_binary_sidecar() {
        let surface_id = Uuid::from_u128(7);
        let pane_id = Uuid::from_u128(8);
        let bytes = visual_projection_envelope(
            "pong.content-presence",
            surface_id,
            pane_id,
            "presence-bitset-bin-v1",
            &[1, 2, 3, 4],
        );
        let decoded = decode_visual_projection_batch(&bytes).expect("decode projection");
        assert_eq!(decoded.entries.len(), 1);
        let entry = &decoded.entries[0];
        assert_eq!(entry.request_id, "pong.content-presence");
        assert_eq!(entry.surface_id, surface_id);
        assert_eq!(entry.pane_id, pane_id);
        assert_eq!(entry.encoding, "presence-bitset-bin-v1");
        assert_eq!(entry.payload.as_ref(), &[1, 2, 3, 4]);
    }

    #[test]
    fn visual_projection_updates_script_metadata_and_byte_sidecar() {
        let mut state = State::default();
        let surface_id = Uuid::from_u128(7);
        let pane_id = Uuid::from_u128(8);
        let projection = VisualProjectionBatch {
            entries: vec![VisualProjectionEntry {
                request_id: "pong.content-presence".to_string(),
                surface_id,
                pane_id,
                encoding: "presence-bitset-bin-v1".to_string(),
                payload: Arc::<[u8]>::from([0, 1, 2, 3]),
            }],
        };
        apply_visual_projection_batch(&mut state, &projection);
        let visual = script_visual_payload(&state);
        let metadata = &visual["pong.content-presence"];
        assert_eq!(metadata["request_id"], json!("pong.content-presence"));
        assert_eq!(metadata["surface_id"], json!(surface_id));
        assert_eq!(metadata["pane_id"], json!(pane_id));
        assert_eq!(metadata["encoding"], json!("presence-bitset-bin-v1"));
        assert_eq!(metadata["byte_length"], json!(4));
        assert_eq!(
            metadata["surfaces"][surface_id.to_string()]["encoding"],
            json!("presence-bitset-bin-v1")
        );
        assert_eq!(
            script_visual_bytes_payload(&state)["pong.content-presence"].as_ref(),
            &[0, 1, 2, 3]
        );
    }

    #[test]
    fn failed_script_replacement_preserves_active_state() {
        let plugin = DecorationPlugin::new();
        let shared = plugin.state.clone();
        plugin.state.with_state(move |state| {
            state.animation_generation = 17;
            state.script_subscription_generation = 23;
            state.script_frame = 41;
            let revision = state.scene_revision;
            for text in [
                "script = '/nonexistent-bmux-script.lua'",
                "[components.broken]\nscript = '/nonexistent-bmux-script.lua'",
            ] {
                let base = decoration_extension_from_theme(include_str!(
                    "../../theme-plugin/assets/themes/pulse-border.toml"
                ));
                let mut value = bmux_toml::to_value(&base).expect("serialize extension");
                let patch: bmux_toml::Value = bmux_toml::from_str(text).expect("parse patch");
                value
                    .as_table_mut()
                    .expect("table")
                    .extend(patch.as_table().expect("patch table").clone());
                let text = bmux_toml::to_string(&value).expect("serialize patched extension");
                let result = apply_theme_extension_toml_direct(
                    &shared,
                    state,
                    &text,
                    &[],
                    &ScriptHostAccess::default(),
                );
                assert!(result.is_err());
                assert_eq!(state.animation_generation, 17);
                assert_eq!(state.script_subscription_generation, 23);
                assert_eq!(state.script_frame, 41);
                assert_eq!(state.scene_revision, revision);
                assert!(state.current_theme.is_none());
            }
        });
    }

    #[test]
    fn partial_decoration_toml_defaults_borders_but_rejects_invalid_fields() {
        let extension = parse_decoration_extension("[components.test]\nscript = 'pulse'\n")
            .expect("partial extension");
        assert!(
            extension
                .components
                .expect("components")
                .contains_key("test")
        );
        assert!(matches!(
            validate_theme_extension_toml("[focused]\nfg = '#abcdef'\n"),
            ValidationResult::Ok
        ));
        assert!(parse_decoration_extension("unfocused = 42").is_err());
        assert!(parse_decoration_extension("[focused]\nstyle = 42\n").is_err());
    }

    #[cfg(all(
        feature = "bundled-decoration-scripts",
        any(
            feature = "scripting-luajit",
            feature = "scripting-luau",
            feature = "scripting-lua54"
        )
    ))]
    #[test]
    fn identical_component_reapply_preserves_backend_and_interaction_state() {
        let plugin = DecorationPlugin::new();
        let shared = plugin.state.clone();
        plugin.state.with_state(move |state| {
            let extension = decoration_extension_from_theme(include_str!(
                "../../theme-plugin/assets/themes/rainbow-snake.toml"
            ));
            let text = bmux_toml::to_string(&extension).expect("serialize extension");
            apply_theme_extension_toml_direct(
                &shared,
                state,
                &text,
                &[],
                &ScriptHostAccess::default(),
            )
            .expect("initial apply");
            let (id, runtime) = state
                .script_components
                .iter_mut()
                .next()
                .expect("component");
            let id = id.clone();
            runtime.script_frame = 41;
            let backend = runtime.backend.clone().expect("backend");
            apply_theme_extension_toml_direct(
                &shared,
                state,
                &text,
                &[],
                &ScriptHostAccess::default(),
            )
            .expect("reapply");
            let runtime = state
                .script_components
                .get(&id)
                .expect("retained component");
            // Applying publishes a scene and renders one frame on the retained backend.
            assert_eq!(runtime.script_frame, 42);
            assert!(Arc::ptr_eq(
                &backend,
                runtime.backend.as_ref().expect("backend")
            ));
            checkpoint_script_state(state).expect("preview checkpoint");
            apply_theme_extension_toml_direct(
                &shared,
                state,
                &text,
                &[],
                &ScriptHostAccess::default(),
            )
            .expect("preview replacement");
            assert!(!Arc::ptr_eq(
                &backend,
                state.script_components[&id]
                    .backend
                    .as_ref()
                    .expect("preview backend")
            ));
            restore_script_state(state).expect("cancel preview");
            assert!(Arc::ptr_eq(
                &backend,
                state.script_components[&id]
                    .backend
                    .as_ref()
                    .expect("restored backend")
            ));
            let restored_frame = state.script_components[&id].script_frame;
            assert!(restored_frame >= 42);
            apply_theme_extension_toml_direct(
                &shared,
                state,
                &text,
                &[],
                &ScriptHostAccess::default(),
            )
            .expect("refresh restored composition");
            assert!(Arc::ptr_eq(
                &backend,
                state.script_components[&id]
                    .backend
                    .as_ref()
                    .expect("refreshed backend")
            ));
            assert_eq!(
                state.script_components[&id].script_frame,
                restored_frame + 1
            );
        });
    }

    #[cfg(all(
        feature = "bundled-decoration-scripts",
        any(
            feature = "scripting-luajit",
            feature = "scripting-luau",
            feature = "scripting-lua54"
        )
    ))]
    #[test]
    fn changed_shared_component_replaces_entire_instance_group() {
        let plugin = DecorationPlugin::new();
        let shared = plugin.state.clone();
        plugin.state.with_state(move |state| {
            let mut extension = decoration_extension_from_theme(include_str!(
                "../../theme-plugin/assets/themes/rainbow-snake.toml"
            ));
            let components = extension.components.as_mut().expect("components");
            let mut spec = components.values().next().expect("component").clone();
            spec.script_instance = Some("shared".to_string());
            components.clear();
            components.insert("first".to_string(), spec.clone());
            components.insert("second".to_string(), spec);
            let text = bmux_toml::to_string(&extension).expect("serialize");
            apply_theme_extension_toml_direct(
                &shared,
                state,
                &text,
                &[],
                &ScriptHostAccess::default(),
            )
            .expect("initial apply");
            let original = state.script_components["first"]
                .backend
                .clone()
                .expect("backend");
            let components = extension.components.as_mut().expect("components");
            components.get_mut("second").expect("second").script = Some("pulse".to_string());
            let text = bmux_toml::to_string(&extension).expect("serialize");
            apply_theme_extension_toml_direct(
                &shared,
                state,
                &text,
                &[],
                &ScriptHostAccess::default(),
            )
            .expect("changed apply");
            assert!(!Arc::ptr_eq(
                &original,
                state.script_components["first"]
                    .backend
                    .as_ref()
                    .expect("backend")
            ));
        });
    }

    #[cfg(all(
        feature = "bundled-decoration-scripts",
        any(
            feature = "scripting-luajit",
            feature = "scripting-luau",
            feature = "scripting-lua54"
        )
    ))]
    #[test]
    fn removing_script_access_replaces_top_level_backend() {
        let plugin = DecorationPlugin::new();
        let shared = plugin.state.clone();
        plugin.state.with_state(move |state| {
            let mut extension = decoration_extension_from_theme(include_str!(
                "../../theme-plugin/assets/themes/pulse-border.toml"
            ));
            extension.script_access = Some(
                bmux_decoration_plugin_api::decoration_state::ScriptAccessSpec {
                    state_channels: Vec::new(),
                    event_channels: Vec::new(),
                    services: vec![
                        bmux_decoration_plugin_api::decoration_state::ScriptServiceGrant {
                            capability: "example.read".into(),
                            kind: "query".into(),
                            interface_id: "example".into(),
                            operation: "get".into(),
                        },
                    ],
                },
            );
            let text = bmux_toml::to_string(&extension).expect("serialize");
            apply_theme_extension_toml_direct(
                &shared,
                state,
                &text,
                &[],
                &ScriptHostAccess::default(),
            )
            .expect("install");
            state.script_started_at = Instant::now().checked_sub(Duration::from_mins(1));
            let previous_start = state.script_started_at;
            extension.script_access = None;
            let text = bmux_toml::to_string(&extension).expect("serialize");
            apply_theme_extension_toml_direct(
                &shared,
                state,
                &text,
                &[],
                &ScriptHostAccess::default(),
            )
            .expect("revoke");
            assert_ne!(state.script_started_at, previous_start);
        });
    }

    #[cfg(all(
        feature = "bundled-decoration-scripts",
        any(
            feature = "scripting-luajit",
            feature = "scripting-luau",
            feature = "scripting-lua54"
        )
    ))]
    #[test]
    fn script_checkpoint_restores_original_runtime_without_recompile() {
        let plugin = DecorationPlugin::new();
        let shared = plugin.state.clone();
        plugin.state.with_state(move |state| {
            let extension = decoration_extension_from_theme(include_str!(
                "../../theme-plugin/assets/themes/pulse-border.toml"
            ));
            let text = bmux_toml::to_string(&extension).expect("serialize");
            apply_theme_extension_toml_direct(
                &shared,
                state,
                &text,
                &[],
                &ScriptHostAccess::default(),
            )
            .expect("apply");
            state.script_frame = 41;
            let started = state.script_started_at;
            checkpoint_script_state(state).expect("checkpoint");
            assert!(state.script_backend.is_none());
            assert!(checkpoint_script_state(state).is_err());
            apply_theme_extension_toml_direct(
                &shared,
                state,
                &text,
                &[],
                &ScriptHostAccess::default(),
            )
            .expect("replacement");
            restore_script_state(state).expect("restore");
            assert!(state.script_started_at >= started);
            assert!(state.script_frame >= 41);
            assert!(state.script_checkpoint.is_none());
        });
    }

    #[test]
    fn checkpoint_restoration_excludes_suspended_animation_time() {
        let start = Instant::now();
        let mut state = State {
            script_started_at: Some(start),
            ..State::default()
        };
        checkpoint_script_state(&mut state).expect("checkpoint");
        state.script_checkpoint_started = start.checked_sub(Duration::from_secs(2));
        restore_script_state(&mut state).expect("restore");
        let restored = state.script_started_at.expect("clock");
        assert!(restored.duration_since(start) >= Duration::from_secs(2));
        assert!(state.script_checkpoint_started.is_none());
    }

    #[test]
    fn identity_less_typed_checkpoint_calls_are_rejected() {
        let plugin = DecorationPlugin::new();
        let handle = &plugin;
        assert!(block_on(handle.checkpoint_script_state(&Call::detached())).is_err());
        assert!(block_on(handle.restore_script_state(&Call::detached())).is_err());
        assert!(block_on(handle.discard_script_checkpoint(&Call::detached())).is_err());
        plugin
            .state
            .with_state(|state| assert!(state.script_checkpoint.is_none()));
    }

    #[cfg(all(
        feature = "bundled-decoration-scripts",
        any(
            feature = "scripting-luajit",
            feature = "scripting-luau",
            feature = "scripting-lua54"
        )
    ))]
    #[test]
    fn engine_checkpoint_restore_updates_read_model() {
        let plugin = DecorationPlugin::new();
        let shared = plugin.state.clone();
        plugin.state.with_state(move |state| {
            let extension = decoration_extension_from_theme(include_str!(
                "../../theme-plugin/assets/themes/pulse-border.toml"
            ));
            let text = bmux_toml::to_string(&extension).expect("serialize");
            apply_theme_extension_toml_direct(
                &shared,
                state,
                &text,
                &[],
                &ScriptHostAccess::default(),
            )
            .expect("apply");
        });
        send_engine_command_blocking(&plugin.state, |reply| {
            DecorationEngineCommand::ScriptCheckpoint {
                restore: false,
                reply,
            }
        })
        .expect("reply")
        .expect("checkpoint");
        let shared = plugin.state.clone();
        plugin.state.with_state(move |state| {
            apply_theme_extension_toml_direct(
                &shared,
                state,
                "",
                &[],
                &ScriptHostAccess::default(),
            )
            .expect("clear preview");
        });
        send_engine_command_blocking(&plugin.state, |reply| {
            DecorationEngineCommand::ScriptCheckpoint {
                restore: true,
                reply,
            }
        })
        .expect("reply")
        .expect("restore");
        plugin
            .state
            .read_model(|model| assert!(model.current_theme.is_some()));
        plugin.state.with_state(|state| {
            assert!(state.script_backend.is_some());
            assert!(state.script_checkpoint.is_none());
        });
    }

    #[cfg(all(
        feature = "bundled-decoration-scripts",
        any(
            feature = "scripting-luajit",
            feature = "scripting-luau",
            feature = "scripting-lua54"
        )
    ))]
    #[test]
    fn invalid_lua_replacement_keeps_working_backend() {
        let plugin = DecorationPlugin::new();
        let shared = plugin.state.clone();
        let dir = scratch_dir("bmux-script-replace");
        let path = dir.join("test.lua");
        switchy_fs::sync::write(&path, "function decorate(message) return {} end")
            .expect("write script");
        plugin.state.with_state(move |state| {
            let mut value = bmux_toml::to_value(&decoration_extension_from_theme(include_str!(
                "../../theme-plugin/assets/themes/pulse-border.toml"
            )))
            .expect("serialize extension");
            value
                .as_table_mut()
                .expect("table")
                .insert("script".into(), "test.lua".into());
            let extension = bmux_toml::to_string(&value).expect("serialize extension");
            apply_theme_extension_toml_direct(
                &shared,
                state,
                &extension,
                std::slice::from_ref(&dir),
                &ScriptHostAccess::default(),
            )
            .expect("install working script");
            state.script_frame = 41;
            let source_hash = state.script_source_hash;
            let generation = state.script_subscription_generation;
            switchy_fs::sync::write(&path, "function !!! invalid lua")
                .expect("write invalid script");
            assert!(
                apply_theme_extension_toml_direct(
                    &shared,
                    state,
                    &extension,
                    std::slice::from_ref(&dir),
                    &ScriptHostAccess::default(),
                )
                .is_err()
            );
            assert!(state.script_backend.is_some());
            assert_eq!(state.script_source_hash, source_hash);
            assert_eq!(state.script_frame, 41);
            assert_eq!(state.script_subscription_generation, generation);
        });
    }

    #[cfg(all(
        feature = "bundled-decoration-scripts",
        any(
            feature = "scripting-luajit",
            feature = "scripting-luau",
            feature = "scripting-lua54"
        )
    ))]
    #[test]
    fn pulse_border_theme_slice_installs_and_runs_bundled_script() {
        let plugin = DecorationPlugin::new();
        let pane = Uuid::from_u128(0xf001);
        seed_geometry(&plugin, pane, 20, 5);
        set_activity(&plugin, pane, true, false);

        let theme = include_str!("../../theme-plugin/assets/themes/pulse-border.toml");
        let extension = decoration_extension_from_theme(theme);
        install_extension_with_script(&plugin, extension);

        plugin.state.with_state(|state| {
            assert!(state.script_backend.is_some(), "script backend installed");
            assert_eq!(
                state.script_path.as_deref(),
                Some(Path::new("bundled:pulse"))
            );
        });

        let scene = plugin.build_scene();
        let surface = scene.surfaces.get(&pane).expect("surface emitted");
        let has_script_border = surface.paint_commands.iter().any(|cmd| {
            matches!(cmd, PaintCommand::BoxBorder { z: 10, glyphs, .. } if *glyphs == BorderGlyphs::Thick)
        });
        assert!(has_script_border, "pulse script border command emitted");
    }

    #[cfg(all(
        feature = "bundled-decoration-scripts",
        any(
            feature = "scripting-luajit",
            feature = "scripting-luau",
            feature = "scripting-lua54"
        )
    ))]
    #[test]
    fn rainbow_snake_theme_slice_installs_and_runs_bundled_script() {
        let plugin = DecorationPlugin::new();
        let pane = Uuid::from_u128(0xf002);
        seed_geometry(&plugin, pane, 20, 5);
        set_activity(&plugin, pane, true, false);

        let theme = include_str!("../../theme-plugin/assets/themes/rainbow-snake.toml");
        let extension = decoration_extension_from_theme(theme);
        install_extension_with_script(&plugin, extension);

        plugin.state.with_state(|state| {
            let component = state
                .script_components
                .get("snake")
                .expect("snake component installed");
            assert!(component.backend.is_some(), "component backend installed");
            assert_eq!(
                component.script_path.as_deref(),
                Some(Path::new("bundled:rainbow_snake")),
            );
        });

        let scene = plugin.build_scene();
        let surface = scene.surfaces.get(&pane).expect("surface emitted");
        let has_snake_text = surface
            .paint_commands
            .iter()
            .any(|cmd| matches!(cmd, PaintCommand::Text { text, .. } if text == "◆"));
        assert!(has_snake_text, "rainbow snake text command emitted");
    }

    #[cfg(all(
        feature = "bundled-decoration-scripts",
        any(
            feature = "scripting-luajit",
            feature = "scripting-luau",
            feature = "scripting-lua54"
        )
    ))]
    #[test]
    fn component_target_filters_render_payload_to_unfocused_panes() {
        let plugin = DecorationPlugin::new();
        let focused = Uuid::from_u128(0xf100);
        let unfocused = Uuid::from_u128(0xf101);
        seed_geometry(&plugin, focused, 20, 5);
        seed_geometry(&plugin, unfocused, 20, 5);
        set_activity(&plugin, focused, true, false);
        set_activity(&plugin, unfocused, false, false);

        let mut theme = sample_theme();
        theme.animation = Some(
            bmux_decoration_plugin_api::decoration_state::AnimationSpec {
                kind: "rainbow_snake".to_string(),
                hz: 12,
            },
        );
        theme.components = Some(BTreeMap::from([(
            "snake".to_string(),
            DecorationComponentSpec {
                enabled: None,
                script: Some("rainbow_snake".to_string()),
                script_instance: None,
                entrypoint: None,
                above: None,
                below: None,
                target: Some(DecorationComponentTargetSpec {
                    kind: "unfocused-panes".to_string(),
                    index: None,
                    modulo: None,
                    remainder: None,
                }),
                animation: None,
                settings: None,
                input: None,
                visual_adapters: None,
            },
        )]));
        install_extension_with_script(&plugin, theme);

        let scene = plugin.build_scene();
        let focused_surface = scene
            .surfaces
            .get(&focused)
            .expect("focused surface emitted");
        let unfocused_surface = scene
            .surfaces
            .get(&unfocused)
            .expect("unfocused surface emitted");
        let focused_has_snake = focused_surface
            .paint_commands
            .iter()
            .any(|cmd| matches!(cmd, PaintCommand::Text { text, .. } if text == "◆"));
        let unfocused_has_snake = unfocused_surface
            .paint_commands
            .iter()
            .any(|cmd| matches!(cmd, PaintCommand::Text { text, .. } if text == "◆"));
        assert!(!focused_has_snake, "target excludes focused pane");
        assert!(unfocused_has_snake, "target includes unfocused pane");
    }

    #[test]
    fn decoration_input_spec_publishes_coarse_input_hook() {
        let plugin = DecorationPlugin::new();
        let mut theme = sample_theme();
        theme.components = Some(BTreeMap::from([(
            "demo.input".to_string(),
            DecorationComponentSpec {
                enabled: None,
                script: Some("pong".to_string()),
                script_instance: None,
                entrypoint: None,
                above: None,
                below: None,
                target: None,
                animation: None,
                settings: None,
                input: Some(DecorationInputSpec {
                    mouse: Some(vec!["down".to_string(), "drag".to_string()]),
                    keys: Some(vec!["up".to_string(), "esc".to_string()]),
                    scope: Some("focused-pane".to_string()),
                    priority: Some(42),
                    min_interval_ms: Some(16),
                }),
                visual_adapters: None,
            },
        )]));
        install_theme(&plugin, theme);
        let scene = plugin.build_scene();
        assert_eq!(scene.input_hooks.len(), 1);
        let hook = &scene.input_hooks[0];
        assert_eq!(hook.id, "bmux.decoration.input");
        assert_eq!(hook.priority, 42);
        assert_eq!(hook.filter.mouse_phases, vec!["down", "drag"]);
        assert_eq!(hook.filter.keys, vec!["esc", "up"]);
        assert_eq!(hook.filter.min_interval_ms, 16);
    }

    #[cfg(all(
        feature = "bundled-decoration-scripts",
        any(
            feature = "scripting-luajit",
            feature = "scripting-luau",
            feature = "scripting-lua54"
        )
    ))]
    #[test]
    fn pong_theme_slice_installs_split_components_and_runs_bundled_script() {
        let plugin = DecorationPlugin::new();
        let pane = Uuid::from_u128(0xf005);
        seed_geometry(&plugin, pane, 30, 8);
        set_activity(&plugin, pane, true, false);

        let theme = include_str!("../../theme-plugin/assets/themes/pong.toml");
        let extension = decoration_extension_from_theme(theme);
        install_extension_with_script(&plugin, extension);

        plugin.state.with_state(|state| {
            for id in ["pong.ball", "pong.paddles", "pong.score"] {
                let component = state
                    .script_components
                    .get(id)
                    .unwrap_or_else(|| panic!("{id} component installed"));
                assert!(component.backend.is_some(), "{id} backend installed");
                assert_eq!(
                    component.script_path.as_deref(),
                    Some(Path::new("bundled:pong"))
                );
                assert_eq!(component.instance_id, "pong");
            }
            let ball = state
                .script_components
                .get("pong.ball")
                .and_then(|component| component.backend.as_ref())
                .expect("ball backend");
            let paddles = state
                .script_components
                .get("pong.paddles")
                .and_then(|component| component.backend.as_ref())
                .expect("paddles backend");
            let score = state
                .script_components
                .get("pong.score")
                .and_then(|component| component.backend.as_ref())
                .expect("score backend");
            assert!(Arc::ptr_eq(ball, paddles));
            assert!(Arc::ptr_eq(ball, score));
        });

        let scene = plugin.build_scene();
        let surface = scene.surfaces.get(&pane).expect("surface emitted");
        assert!(
            surface
                .before_content_paint_commands
                .iter()
                .any(|cmd| matches!(cmd, PaintCommand::Text { text, .. } if text == "●"))
        );
        assert!(surface.paint_commands.iter().any(
            |cmd| matches!(cmd, PaintCommand::Text { text, .. } if text == "▌" || text == "▐")
        ));
        assert!(
            surface
                .paint_commands
                .iter()
                .any(|cmd| matches!(cmd, PaintCommand::Text { text, .. } if text.contains(" : ")))
        );
    }

    #[cfg(all(
        feature = "bundled-decoration-scripts",
        any(
            feature = "scripting-luajit",
            feature = "scripting-luau",
            feature = "scripting-lua54"
        )
    ))]
    #[test]
    fn tetris_theme_slice_installs_component_and_runs_bundled_script() {
        let plugin = DecorationPlugin::new();
        let pane = Uuid::from_u128(0xf006);
        seed_geometry(&plugin, pane, 32, 12);
        set_activity(&plugin, pane, true, false);

        let theme = include_str!("../../theme-plugin/assets/themes/tetris.toml");
        let extension = decoration_extension_from_theme(theme);
        install_extension_with_script(&plugin, extension);

        plugin.state.with_state(|state| {
            let component = state
                .script_components
                .get("tetris.board")
                .expect("tetris board component installed");
            assert!(component.backend.is_some(), "tetris backend installed");
            assert_eq!(
                component.script_path.as_deref(),
                Some(Path::new("bundled:tetris")),
            );
            assert_eq!(component.instance_id, "tetris");
        });

        let scene = plugin.build_scene();
        let surface = scene.surfaces.get(&pane).expect("surface emitted");
        assert!(
            surface.before_content_paint_commands.iter().any(
                |cmd| matches!(cmd, PaintCommand::Text { text, .. } if text == "█" || text == "·")
            ),
            "tetris board emitted behind content"
        );
    }

    #[cfg(any(
        feature = "scripting-luajit",
        feature = "scripting-luau",
        feature = "scripting-lua54"
    ))]
    #[test]
    fn component_layering_uses_relative_above_below_order() {
        let plugin = DecorationPlugin::new();
        let pane = Uuid::from_u128(0xf003);
        seed_geometry(&plugin, pane, 20, 5);
        let extension = decoration_extension_from_theme(
            r##"
            [plugins."bmux.decoration".unfocused]
            bg = ""
            fg = "#606060"
            glyphs_custom = []
            gradient_from = ""
            gradient_to = ""
            style = "single-line"

            [plugins."bmux.decoration".focused]
            bg = ""
            fg = "#e0e0e0"
            glyphs_custom = []
            gradient_from = ""
            gradient_to = ""
            style = "thick"

            [plugins."bmux.decoration".zoomed]
            bg = ""
            fg = "#ffffff"
            glyphs_custom = []
            gradient_from = ""
            gradient_to = ""
            style = "double"

            [plugins."bmux.decoration".badges]
            running = ""
            exited = ""

            [plugins."bmux.decoration".components."performance.border"]
            script = "decorations/border.lua"

            [plugins."bmux.decoration".components."performance.header"]
            above = ["snake.body"]
            script = "decorations/header.lua"

            [plugins."bmux.decoration".components."snake.body"]
            above = ["performance.border"]
            below = ["performance.header"]
            script = "decorations/snake.lua"
            "##,
        );
        let config_dir = scratch_dir("bmux-components-test");
        switchy_fs::sync::create_dir_all(config_dir.join("decorations"))
            .expect("mkdir decorations");
        write_component_test_script(&config_dir, "border", "B");
        write_component_test_script(&config_dir, "snake", "S");
        write_component_test_script(&config_dir, "header", "H");
        plugin.state.with_state(move |state| {
            install_script_components(
                state,
                &extension,
                std::slice::from_ref(&config_dir),
                &ScriptHostAccess::default(),
            );
            state.current_theme = Some(extension);
            publish_scene_if_changed(state);
        });

        let scene = plugin.build_scene();
        let surface = scene.surfaces.get(&pane).expect("surface emitted");
        let ordered_text = surface
            .paint_commands
            .iter()
            .filter_map(|cmd| match cmd {
                PaintCommand::Text { text, .. } if text == "B" || text == "S" || text == "H" => {
                    Some(text.as_str())
                }
                _ => None,
            })
            .collect::<Vec<_>>();

        assert_eq!(ordered_text, vec!["B", "S", "H"]);
    }

    #[cfg(any(
        feature = "scripting-luajit",
        feature = "scripting-luau",
        feature = "scripting-lua54"
    ))]
    #[test]
    fn pane_content_anchor_splits_component_paint_commands() {
        let plugin = DecorationPlugin::new();
        let pane = Uuid::from_u128(0xf004);
        seed_geometry(&plugin, pane, 20, 5);
        let extension = decoration_extension_from_theme(
            r##"
            [plugins."bmux.decoration".unfocused]
            bg = ""
            fg = "#606060"
            glyphs_custom = []
            gradient_from = ""
            gradient_to = ""
            style = "single-line"

            [plugins."bmux.decoration".focused]
            bg = ""
            fg = "#e0e0e0"
            glyphs_custom = []
            gradient_from = ""
            gradient_to = ""
            style = "thick"

            [plugins."bmux.decoration".zoomed]
            bg = ""
            fg = "#ffffff"
            glyphs_custom = []
            gradient_from = ""
            gradient_to = ""
            style = "double"

            [plugins."bmux.decoration".badges]
            running = ""
            exited = ""

            [plugins."bmux.decoration".components."pong.ball"]
            below = ["pane.content"]
            script = "decorations/ball.lua"

            [plugins."bmux.decoration".components."pong.score"]
            above = ["pane.content"]
            script = "decorations/score.lua"
            "##,
        );
        let config_dir = scratch_dir("bmux-components-test");
        switchy_fs::sync::create_dir_all(config_dir.join("decorations"))
            .expect("mkdir decorations");
        write_component_test_script(&config_dir, "ball", "B");
        write_component_test_script(&config_dir, "score", "S");
        plugin.state.with_state(move |state| {
            install_script_components(
                state,
                &extension,
                std::slice::from_ref(&config_dir),
                &ScriptHostAccess::default(),
            );
            state.current_theme = Some(extension);
            publish_scene_if_changed(state);
        });

        let scene = plugin.build_scene();
        let surface = scene.surfaces.get(&pane).expect("surface emitted");
        assert!(
            surface
                .before_content_paint_commands
                .iter()
                .any(|cmd| matches!(cmd, PaintCommand::Text { text, .. } if text == "B"))
        );
        assert!(
            surface
                .paint_commands
                .iter()
                .any(|cmd| matches!(cmd, PaintCommand::Text { text, .. } if text == "S"))
        );
    }

    #[cfg(any(
        feature = "scripting-luajit",
        feature = "scripting-luau",
        feature = "scripting-lua54"
    ))]
    fn write_component_test_script(config_dir: &Path, name: &str, label: &str) {
        switchy_fs::sync::write(
            config_dir.join("decorations").join(format!("{name}.lua")),
            format!(
                r#"
                function decorate(message)
                    if message.kind ~= "render" then
                        return nil
                    end
                    local surfaces = {{}}
                    for _, pane in ipairs(message.panes or {{}}) do
                        surfaces[pane.id] = {{{{
                            kind = "text",
                            col = pane.rect.x,
                            row = pane.rect.y,
                            z = 0,
                            text = "{label}",
                            style = {{}},
                        }}}}
                    end
                    return {{ surfaces = surfaces }}
                end
                "#,
            ),
        )
        .expect("write script");
    }

    fn animated_component_runtime(target_kind: &str) -> ScriptComponentRuntime {
        ScriptComponentRuntime {
            id: "component".to_string(),
            spec: DecorationComponentSpec {
                enabled: None,
                script: Some("test".to_string()),
                script_instance: None,
                entrypoint: None,
                above: None,
                below: None,
                target: Some(DecorationComponentTargetSpec {
                    kind: target_kind.to_string(),
                    index: None,
                    modulo: None,
                    remainder: None,
                }),
                animation: Some(
                    bmux_decoration_plugin_api::decoration_state::AnimationSpec {
                        kind: "test".to_string(),
                        hz: 12,
                    },
                ),
                settings: None,
                input: None,
                visual_adapters: None,
            },
            instance_id: "component".to_string(),
            backend: Some(Arc::new(TestScriptBackend)),
            script_path: None,
            script_source_hash: None,
            script_started_at: None,
            script_frame: 0,
            script_perf: None,
            script_events: VecDeque::new(),
        }
    }

    #[test]
    fn active_animation_demand_requires_matching_target() {
        let pane = Uuid::from_u128(0xabc1);
        let mut state = State {
            animation_hz: Some(12),
            ..State::default()
        };
        state.geometry.insert(
            pane,
            PaneGeometry {
                pane_id: pane,
                rect: rect(0, 0, 20, 5),
                content_rect: rect(1, 1, 18, 3),
            },
        );
        state.visible_surface_order.push(pane);
        state.script_components.insert(
            "component".to_string(),
            animated_component_runtime("focused-pane"),
        );

        assert!(!has_active_animation_demand(&state));

        state.activity_mut(pane).focused = true;

        assert!(has_active_animation_demand(&state));

        state.unseen = true;
        assert!(
            !has_active_animation_demand(&state),
            "nobody looking: no ticks"
        );
    }

    /// A script's pulses follow its commands to where they land in the surface's lists.
    #[test]
    fn merged_pulses_index_the_commands_where_they_land() {
        use bmux_scene_protocol::scene_animations_v1::ColorPulse;
        let surface = Uuid::from_u128(4);
        let pulse = |index| PaintPulse {
            before_content: false,
            index,
            pulse: ColorPulse {
                period_ms: 2000,
                min_permille: 600,
                max_permille: 1000,
                crest: None,
            },
        };
        let mut built = BTreeMap::new();
        record_merged_pulses(
            &mut built,
            surface,
            Some(vec![pulse(0), pulse(2)]),
            3,
            false,
        );
        record_merged_pulses(&mut built, surface, Some(vec![pulse(1)]), 1, true);
        record_merged_pulses(&mut built, surface, Some(Vec::new()), 9, false);
        record_merged_pulses(&mut built, Uuid::from_u128(5), None, 0, false);
        let landed = built[&surface]
            .iter()
            .map(|pulse| (pulse.before_content, pulse.index))
            .collect::<Vec<_>>();
        assert_eq!(landed, [(false, 3), (false, 5), (true, 2)]);
        assert_eq!(built.len(), 1);
    }

    /// A view is seen unless its client is hidden; the shared runtime while
    /// some attached client is visible; without the clients plugin,
    /// everything is.
    #[test]
    fn who_is_seen_follows_the_clients_publication() {
        let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let views = Views {
            visible: vec![a],
            hidden: vec![b],
        };
        assert!(seen_by(Some(&views), Some(a)));
        assert!(!seen_by(Some(&views), Some(b)));
        assert!(
            seen_by(Some(&views), Some(Uuid::from_u128(3))),
            "a client the clients plugin has not seen attach yet"
        );
        assert!(seen_by(Some(&views), None));
        let nobody = Views {
            visible: vec![],
            hidden: vec![b],
        };
        assert!(!seen_by(Some(&nobody), None));
        assert!(seen_by(None, None));
        assert!(seen_by(None, Some(b)));
    }

    /// The engine parks its animation timer while nobody can see and takes
    /// it up again when someone can, following the clients plugin's channel
    /// even when it registers after the decoration plugin started.
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn animation_pauses_while_nobody_can_see() {
        use bmux_clients_plugin_api::clients_visible_v1::STATE_KIND;
        let bus = Arc::new(bmux_plugin::EventBus::new());
        let plugin = DecorationPlugin::new();
        plugin.state.set_events(Some(Arc::clone(&bus)));
        let pane = Uuid::from_u128(0xabc9);
        plugin.state.with_state(move |state| {
            state.animation_hz = Some(12);
            state.geometry.insert(
                pane,
                PaneGeometry {
                    pane_id: pane,
                    rect: rect(0, 0, 20, 5),
                    content_rect: rect(1, 1, 18, 3),
                },
            );
            state.visible_surface_order.push(pane);
            state.activity_mut(pane).focused = true;
            state.script_components.insert(
                "component".to_string(),
                animated_component_runtime("focused-pane"),
            );
        });
        let demand = |plugin: &DecorationPlugin| {
            plugin
                .state
                .with_state(|state| (state.unseen, has_active_animation_demand(state)))
        };
        assert_eq!(demand(&plugin), (false, true), "no clients plugin yet");

        let shared = plugin.state.clone();
        spawn_views_subscriber(
            &plugin.state,
            Arc::new(move || {
                let _ =
                    send_engine_fire_and_forget(&shared, DecorationEngineCommand::ViewersChanged);
            }),
        );
        // Registered late, with no client attached: nobody can see.
        let _sender = bus.register_state_channel::<Views>(
            STATE_KIND,
            Views {
                visible: vec![],
                hidden: vec![],
            },
        );
        // Awaited, so that the subscriber runs, and in a simulator build the engine's thread.
        let pause = || switchy_async::time::sleep(bmux_test_support::wait::POLL_INTERVAL);
        let parked = || demand(&plugin) == (true, false);
        bmux_test_support::wait::until_async("the engine to park its animation", parked, pause)
            .await;
        bus.publish_state(
            &STATE_KIND,
            Views {
                visible: vec![Uuid::from_u128(5)],
                hidden: vec![],
            },
        )
        .expect("publish views");
        let animates = || demand(&plugin) == (false, true);
        bmux_test_support::wait::until_async("the engine to animate again", animates, pause).await;
    }

    #[test]
    fn target_empty_component_render_is_skipped_without_events() {
        let plugin = DecorationPlugin::new();
        let focused = Uuid::from_u128(0xabc2);
        seed_geometry(&plugin, focused, 20, 5);
        set_activity(&plugin, focused, true, false);
        plugin.state.with_state(|state| {
            state.script_components.insert(
                "component".to_string(),
                animated_component_runtime("unfocused-panes"),
            );
        });

        let scene = plugin.build_scene();
        assert_eq!(
            plugin.state.with_state(|state| state
                .script_components
                .get("component")
                .map_or(0, |component| component.script_frame)),
            0,
            "target-empty component should not invoke its render script",
        );
        assert!(scene.surfaces.contains_key(&focused));
    }

    #[test]
    fn stale_same_hz_animation_policy_does_not_publish_scene_if_changed() {
        let mut state = State {
            animation_hz: Some(100),
            animation_generation: 2,
            script_backend: Some(Box::new(TestScriptBackend)),
            ..State::default()
        };

        assert!(!run_animation_tick_if_current(
            &mut state,
            AnimationDriverPolicy {
                hz: Some(100),
                generation: 1,
            },
        ));
        assert_eq!(
            state.scene_revision, 0,
            "stale same-hz animation policy must not publish a scene",
        );
    }

    #[test]
    fn script_backend_not_installed_when_theme_has_no_script() {
        let mut state = State::default();
        install_script_backend(&mut state, None, ScriptHostAccess::default());
        assert!(
            state.script_backend.is_none(),
            "install_script_backend must leave no backend when script is None",
        );
    }

    #[cfg(any(
        feature = "scripting-luajit",
        feature = "scripting-luau",
        feature = "scripting-lua54"
    ))]
    #[test]
    fn install_script_backend_none_clears_existing_backend() {
        let mut state = State::default();
        install_script_backend(
            &mut state,
            Some(ResolvedScript {
                path: PathBuf::from("bundled:test"),
                source: "function decorate(message) return {} end".into(),
            }),
            ScriptHostAccess::default(),
        );
        assert!(state.script_backend.is_some(), "backend installed first");

        install_script_backend(&mut state, None, ScriptHostAccess::default());

        assert!(state.script_backend.is_none(), "backend cleared");
        assert!(state.script_path.is_none(), "script path cleared");
        assert!(state.script_source_hash.is_none(), "source hash cleared");
        assert!(state.script_started_at.is_none(), "start instant cleared");
        assert!(state.script_perf.is_none(), "perf tracker cleared");
        assert_eq!(state.script_frame, 0, "frame reset");
    }

    #[test]
    fn resolve_decoration_script_probes_all_candidates_for_filesystem_paths() {
        let base = scratch_dir("bmux-chain-test");
        let primary = base.join("primary");
        let secondary = base.join("secondary");
        switchy_fs::sync::create_dir_all(&primary).expect("mkdir primary");
        switchy_fs::sync::create_dir_all(secondary.join("decorations"))
            .expect("mkdir secondary decorations");
        let body = "function decorate(message) return {} end\n";
        switchy_fs::sync::write(secondary.join("decorations/custom.lua"), body)
            .expect("write script");

        // Primary dir lacks the script; secondary has it.
        let resolved = resolve_decoration_script(
            &[primary.clone(), secondary.clone()],
            "decorations/custom.lua",
        )
        .expect("loader must succeed using the secondary candidate");
        assert_eq!(resolved.source, body);
        assert!(resolved.path.starts_with(&secondary));
    }

    #[test]
    fn probe_config_file_falls_back_to_config_dir_when_chain_is_empty() {
        use bmux_plugin_sdk::HostConnectionInfo;
        let tmp = scratch_dir("bmux-probe-test");
        switchy_fs::sync::write(tmp.join("bmux.toml"), "").expect("write");

        let info = HostConnectionInfo {
            config_dir: tmp.to_string_lossy().into_owned(),
            config_dir_candidates: Vec::new(),
            runtime_dir: "/tmp".to_string(),
            data_dir: "/tmp".to_string(),
            state_dir: "/tmp".to_string(),
        };
        let probed = info
            .probe_config_file("bmux.toml")
            .expect("probe must fall back to config_dir when chain is empty");
        assert!(probed.ends_with("bmux.toml"));
    }

    #[test]
    fn probe_config_file_uses_chain_when_populated() {
        use bmux_plugin_sdk::HostConnectionInfo;
        let base = scratch_dir("bmux-probe-test");
        let primary = base.join("primary");
        let secondary = base.join("secondary");
        switchy_fs::sync::create_dir_all(&primary).expect("mkdir primary");
        switchy_fs::sync::create_dir_all(&secondary).expect("mkdir secondary");
        switchy_fs::sync::write(secondary.join("bmux.toml"), "").expect("write secondary");

        let info = HostConnectionInfo {
            config_dir: primary.to_string_lossy().into_owned(),
            config_dir_candidates: vec![
                primary.to_string_lossy().into_owned(),
                secondary.to_string_lossy().into_owned(),
            ],
            runtime_dir: "/tmp".to_string(),
            data_dir: "/tmp".to_string(),
            state_dir: "/tmp".to_string(),
        };
        let probed = info
            .probe_config_file("bmux.toml")
            .expect("probe must find the secondary candidate");
        assert!(probed.starts_with(&secondary));
    }
}

#[cfg(test)]
mod embedded_declaration_identity_tests {
    #[test]
    fn definition_and_selected_manifest_have_one_identity() {
        let definition = super::plugin_definition();
        definition.validate().expect("definition validates");
        let embedded = definition
            .metadata
            .manifest_toml
            .as_deref()
            .expect("embedded declaration");
        let manifest =
            bmux_plugin::PluginManifest::from_toml_str(embedded).expect("valid manifest");
        assert_eq!(definition.metadata.plugin_id, manifest.id);
        assert_eq!(definition.metadata.version, manifest.version);
        assert_eq!(definition.metadata.roles, manifest.component_roles);
        assert_eq!(definition.metadata.contracts, manifest.contracts);
        assert_eq!(
            definition.metadata.required_capabilities,
            manifest
                .required_capabilities
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        );

        // Deterministic verifier fixtures, not claims about built executable bytes.
        // Real selected artifact hashing remains the loader's responsibility.
        let expected_digest = "a".repeat(64);
        let wrong_digest = "b".repeat(64);
        let pinned = format!("artifact_sha256 = \"{expected_digest}\"\n{embedded}");
        let mut inventory = bmux_plugin::PluginCandidateInventory::new();
        inventory
            .add_bundled_manifest(&pinned)
            .expect("inventory declaration");
        for role in &manifest.component_roles {
            let selected = inventory
                .select(&bmux_plugin::PluginSelectionRequest {
                    plugin_id: manifest.id.clone(),
                    role: *role,
                    preference: bmux_plugin::PluginCandidatePreference::Bundled,
                    plugin_api: bmux_plugin_sdk::ApiVersion::new(1, 1),
                    native_abi: bmux_plugin_sdk::ApiVersion::new(1, 1),
                    contracts: manifest.contracts.clone(),
                })
                .expect("select declared role and contracts");
            selected
                .validate_embedded_metadata(&definition.metadata, &expected_digest)
                .expect("selected declaration and embedded identity match");
            assert!(
                selected
                    .validate_embedded_metadata(&definition.metadata, &wrong_digest)
                    .is_err()
            );
            let mut conflicting = definition.metadata.clone();
            conflicting.version.push_str("-conflict");
            assert!(
                selected
                    .validate_embedded_metadata(&conflicting, &expected_digest)
                    .is_err()
            );
        }
    }
}
