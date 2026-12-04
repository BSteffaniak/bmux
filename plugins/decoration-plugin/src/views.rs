//! Caller-owned decoration runtimes. No personal scene is published globally.
#[cfg(test)]
#[path = "views_tests.rs"]
mod tests;
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bmux_decoration_plugin_api::{
    decoration_commands::client as commands, decoration_view_v1::client as view,
};
use bmux_plugin_sdk::WireEventSinkHandle;
use bmux_scene_protocol::scene_protocol::DecorationScene;
use switchy_uuid::Uuid;

use crate::{
    DecorationEngineCommand, DecorationRuntime, SharedState, send_engine_command_blocking,
};

const MAX_VIEWS: usize = 32;
const MAX_SURFACES: usize = 1024;
const MAX_RETIRED: usize = 16;

struct Entry {
    state: SharedState,
    lifetime: Option<Uuid>,
    retired: VecDeque<Uuid>,
    revision: u64,
    closed: bool,
    /// The theme coordinator holds a checkpoint of this view (made through
    /// `checkpoint-view-script-state`, not yet restored or discarded).
    theme_checkpoint: bool,
}

impl Entry {
    fn stop(&self) {
        if *self.state.runtime.stopped.borrow() {
            return;
        }
        // Serialize retirement with the last queued mutation before clearing retained delivery.
        let _ = send_engine_command_blocking(&self.state, |reply| {
            DecorationEngineCommand::Retire { reply }
        });
        self.state.runtime.stopped.send_replace(true);
        clear_scene(
            self.state.states().as_deref(),
            self.state.runtime.recipient.expect("view recipient"),
        );
    }
}

pub(super) struct ViewRegistry {
    entries: Arc<Mutex<BTreeMap<Uuid, Arc<Mutex<Entry>>>>>,
    /// The activation's view of the host state registry, through which the
    /// reaper finds the host wire sink; unset before activation.
    states: Arc<Mutex<Option<Arc<bmux_plugin::PluginStateRegistry>>>>,
}

impl Default for ViewRegistry {
    fn default() -> Self {
        let entries = Arc::new(Mutex::new(BTreeMap::<Uuid, Arc<Mutex<Entry>>>::new()));
        let weak = Arc::downgrade(&entries);
        let states = Arc::new(Mutex::new(None::<Arc<bmux_plugin::PluginStateRegistry>>));
        let reaper_states = Arc::clone(&states);
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(5));
                let Some(entries) = weak.upgrade() else {
                    break;
                };
                let Some(handle) = reaper_states
                    .lock()
                    .ok()
                    .and_then(|states| states.clone())
                    .and_then(|states| states.get::<WireEventSinkHandle>())
                else {
                    continue;
                };
                let sink = match handle.read() {
                    Ok(handle) => handle.0.clone(),
                    Err(_) => continue,
                };
                reap_disconnected(&entries, |recipient| sink.is_connected(recipient));
            }
        });
        Self { entries, states }
    }
}

impl ViewRegistry {
    /// Bind the activation's registry view, used to reach the host wire sink.
    pub(super) fn bind_states(&self, states: Arc<bmux_plugin::PluginStateRegistry>) {
        if let Ok(mut slot) = self.states.lock() {
            *slot = Some(states);
        }
    }
}

// Transport registration is authoritative even when domain facades are absent.
// Unknown liveness must never be interpreted as disconnect or inactivity.
fn reap_disconnected(
    entries: &Mutex<BTreeMap<Uuid, Arc<Mutex<Entry>>>>,
    is_connected: impl Fn(Uuid) -> Option<bool>,
) {
    let candidates = match entries.lock() {
        Ok(entries) => entries
            .iter()
            .map(|(caller, entry)| (*caller, entry.clone()))
            .collect::<Vec<_>>(),
        Err(_) => return,
    };
    for (caller, entry) in candidates {
        if is_connected(caller) != Some(false) {
            continue;
        }
        // No global registry lock is held across an engine retirement barrier.
        let Ok(mut owner) = entry.lock() else {
            continue;
        };
        owner.closed = true;
        owner.stop();
        drop(owner);
        if let Ok(mut entries) = entries.lock()
            && entries
                .get(&caller)
                .is_some_and(|current| Arc::ptr_eq(current, &entry))
        {
            entries.remove(&caller);
        }
    }
}

impl Drop for ViewRegistry {
    fn drop(&mut self) {
        let entries = self
            .entries
            .lock()
            .map(|entries| entries.values().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        for entry in entries {
            if let Ok(mut entry) = entry.lock() {
                entry.closed = true;
                entry.stop();
            }
        }
    }
}

/// The scene each connection was last sent and the latest one it is to be sent. A decoration view
/// pushes its connection the delta between the two when the host can send to it (pull
/// delivery), so a connection slow to read is sent the changes up to the latest scene once, not
/// every scene in between. Nothing sent yet (a new connection, or a new view lifetime) means the
/// next push is the whole scene.
#[derive(Default)]
pub(super) struct SceneOutbox {
    slots: Mutex<BTreeMap<Uuid, SceneSlot>>,
    /// Whether the pull source is registered with the host (false when it cannot pull).
    registered: std::sync::OnceLock<bool>,
}

#[derive(Default)]
struct SceneSlot {
    latest: Option<Arc<DecorationScene>>,
    sent: Option<Arc<DecorationScene>>,
}

impl SceneOutbox {
    fn slots(&self) -> std::sync::MutexGuard<'_, BTreeMap<Uuid, SceneSlot>> {
        self.slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// What the host can send `recipient` now: the delta from what it was sent to the latest
    /// scene, if there is one.
    fn pull(&self, recipient: Uuid) -> Option<Vec<u8>> {
        let mut slots = self.slots();
        let slot = slots.get_mut(&recipient)?;
        let latest = slot.latest.clone()?;
        let delta = bmux_scene_protocol::delta::scene_delta(slot.sent.as_deref(), &latest)?;
        let payload = serde_json::to_vec(&delta).ok()?;
        slot.sent = Some(latest);
        Some(payload)
    }
}

/// The instance's scene outbox, its pull source registered with the host (once), and the host's
/// sink; an error when the host cannot deliver to connections by pull.
fn outbox(
    states: Option<&bmux_plugin::PluginStateRegistry>,
) -> Result<(Arc<std::sync::RwLock<SceneOutbox>>, WireEventSinkHandle), String> {
    let states = states.ok_or_else(|| "targeted scene delivery unavailable".to_string())?;
    let sink = states
        .get::<WireEventSinkHandle>()
        .ok_or_else(|| "targeted scene delivery unavailable".to_string())?;
    let sink = sink
        .read()
        .map_err(|_| "scene sink poisoned".to_string())?
        .clone();
    let outbox = states.get_or_insert_with(SceneOutbox::default);
    let registered = *outbox
        .read()
        .map_err(|_| "scene outbox poisoned".to_string())?
        .registered
        .get_or_init(|| {
            let source = Arc::downgrade(&outbox);
            sink.0
                .register_pull_source(
                    bmux_scene_protocol::DELTA_KIND.to_string(),
                    Arc::new(move |recipient| {
                        source
                            .upgrade()
                            .and_then(|outbox| outbox.read().ok()?.pull(recipient))
                    }),
                )
                .is_ok()
        });
    if !registered {
        return Err("the host cannot deliver scenes by pull".to_string());
    }
    Ok((outbox, sink))
}

/// Make `scene` the latest scene for `recipient`, and ask the host to push it the changes.
pub(super) fn publish_scene(
    states: Option<&bmux_plugin::PluginStateRegistry>,
    recipient: Uuid,
    scene: &DecorationScene,
) {
    let result = outbox(states).and_then(|(outbox, sink)| {
        outbox
            .read()
            .map_err(|_| "scene outbox poisoned".to_string())?
            .slots()
            .entry(recipient)
            .or_default()
            .latest = Some(Arc::new(scene.clone()));
        sink.0.wake(recipient).map_err(|error| format!("{error:?}"))
    });
    if let Err(error) = result {
        switchy_log::warn!(%recipient, %error, "private decoration scene delivery failed; the scene remains queryable");
    }
}

/// `recipient`'s view stopped: it is sent nothing more, and a later one starts from a whole scene.
fn clear_scene(states: Option<&bmux_plugin::PluginStateRegistry>, recipient: Uuid) {
    if let Some(outbox) = states.and_then(bmux_plugin::PluginStateRegistry::get::<SceneOutbox>)
        && let Ok(outbox) = outbox.read()
    {
        outbox.slots().remove(&recipient);
    }
}

/// A personal view's checkpoint operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ViewCheckpoint {
    Checkpoint,
    Restore,
    Discard,
}

impl ViewRegistry {
    /// Make every open view follow a shared pane border override.
    pub(super) async fn set_shared_pane_border(&self, pane_id: Uuid, border: crate::BorderStyle) {
        let entries = self
            .entries
            .lock()
            .map(|entries| entries.values().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        for entry in entries {
            // The entry lock is not held across the engine round trip; a view
            // retired meanwhile ignores the command.
            let state = match entry.lock() {
                Ok(entry) if !entry.closed => entry.state.clone(),
                _ => continue,
            };
            let _ = crate::send_engine_command(&state, |reply| {
                DecorationEngineCommand::SetPaneBorder {
                    pane_id,
                    border,
                    reply,
                }
            })
            .await;
        }
    }

    fn entry(&self, caller: Uuid, shared: &SharedState) -> Result<Arc<Mutex<Entry>>, String> {
        let mut entries = self
            .entries
            .lock()
            .map_err(|_| "view registry poisoned".to_string())?;
        if !entries.contains_key(&caller) {
            if entries.len() >= MAX_VIEWS {
                return Err("decoration view limit reached".to_string());
            }
            let state = SharedState {
                runtime: Arc::new(DecorationRuntime {
                    recipient: Some(caller),
                    events: Mutex::new(shared.events()),
                    states: Mutex::new(shared.states()),
                    scene_revisions: Arc::clone(&shared.runtime.scene_revisions),
                    ..DecorationRuntime::default()
                }),
            };
            state.inherit_async_context(shared);
            entries.insert(
                caller,
                Arc::new(Mutex::new(Entry {
                    state,
                    lifetime: None,
                    retired: VecDeque::new(),
                    revision: 0,
                    closed: false,
                    theme_checkpoint: false,
                })),
            );
        }
        Ok(entries.get(&caller).expect("inserted view").clone())
    }

    /// The authenticated connection a personal operation acts for.
    pub(super) fn authenticated(caller: Option<Uuid>) -> Result<Uuid, String> {
        caller
            .filter(|id| !id.is_nil())
            .ok_or_else(|| "authenticated caller required".to_string())
    }

    /// Checkpoints of a personal view belong to the theme coordinator.
    pub(super) fn require_checkpoint_owner(caller_plugin: Option<&str>) -> Result<(), String> {
        if caller_plugin == Some("bmux.theme") {
            Ok(())
        } else {
            Err("only the theme coordinator may manage view checkpoints".to_string())
        }
    }

    /// Run `f` on `caller`'s view (created on first use), after copying the
    /// shared pane overrides into it. The target runtime is never
    /// request-controlled: it is the authenticated caller's.
    fn with_view<R>(
        &self,
        caller: Uuid,
        shared: &SharedState,
        f: impl FnOnce(&mut Entry) -> R,
    ) -> Result<R, String> {
        let entry = self.entry(caller, shared)?;
        let mut entry = entry
            .lock()
            .map_err(|_| "view operation lock poisoned".to_string())?;
        if entry.closed {
            return Err("view disconnected".into());
        }
        let state = entry.state.clone();
        let overrides = shared.read_model(|model| model.panes.clone());
        if state.read_model(|model| model.panes != overrides) {
            send_engine_command_blocking(&state, |reply| DecorationEngineCommand::CopyOverrides {
                panes: overrides,
                reply,
            })
            .ok_or_else(|| "view engine unavailable".to_string())?;
        }
        Ok(f(&mut entry))
    }

    /// `decoration-view-v1.update-layout` for `caller`'s view.
    pub(super) fn update_layout_for(
        &self,
        caller: Option<Uuid>,
        shared: &SharedState,
        req: view::UpdateLayoutRequest,
    ) -> Result<Result<(), String>, String> {
        self.with_view(Self::authenticated(caller)?, shared, |entry| {
            Self::update_layout(entry, req)
        })
    }

    /// `decoration-view-v1.scene`: `caller`'s private scene.
    pub(super) fn scene_for(
        &self,
        caller: Option<Uuid>,
        shared: &SharedState,
    ) -> Result<DecorationScene, String> {
        self.with_view(Self::authenticated(caller)?, shared, |entry| {
            entry.state.read_model(|model| model.scene.clone())
        })
    }

    /// `decoration-view-v1.close` of `caller`'s current view lifetime.
    pub(super) fn close_for(
        &self,
        caller: Option<Uuid>,
        shared: &SharedState,
        lifetime: Uuid,
    ) -> Result<Result<(), String>, String> {
        let caller = Self::authenticated(caller)?;
        self.with_view(caller, shared, |entry| Self::close(caller, entry, lifetime))
    }

    /// `decoration-commands.apply-view-theme-extension` on `caller`'s view.
    pub(super) fn apply_theme_for(
        &self,
        caller: Option<Uuid>,
        shared: &SharedState,
        req: commands::ApplyViewThemeExtensionRequest,
        access: &crate::ScriptHostAccess,
    ) -> Result<Result<(), crate::ValidationResult>, String> {
        self.with_view(Self::authenticated(caller)?, shared, |entry| {
            let candidates = req
                .config_dir_candidates
                .into_iter()
                .map(std::path::PathBuf::from)
                .collect::<Vec<_>>();
            crate::apply_theme_extension_toml(&entry.state, &req.toml, &candidates, access)
        })
    }

    /// The view checkpoint operations, for the theme coordinator only.
    pub(super) fn checkpoint_for(
        &self,
        caller: Option<Uuid>,
        caller_plugin: Option<&str>,
        shared: &SharedState,
        operation: ViewCheckpoint,
    ) -> Result<Result<(), String>, String> {
        let caller = Self::authenticated(caller)?;
        Self::require_checkpoint_owner(caller_plugin)?;
        self.with_view(caller, shared, |entry| {
            let result = send_engine_command_blocking(&entry.state, |reply| match operation {
                ViewCheckpoint::Checkpoint => DecorationEngineCommand::ScriptCheckpoint {
                    restore: false,
                    reply,
                },
                ViewCheckpoint::Restore => DecorationEngineCommand::ScriptCheckpoint {
                    restore: true,
                    reply,
                },
                ViewCheckpoint::Discard => {
                    DecorationEngineCommand::DiscardScriptCheckpoint { reply }
                }
            })
            .unwrap_or_else(|| Err("view engine unavailable".into()));
            match operation {
                ViewCheckpoint::Checkpoint if result.is_ok() => entry.theme_checkpoint = true,
                ViewCheckpoint::Restore | ViewCheckpoint::Discard if result.is_ok() => {
                    entry.theme_checkpoint = false;
                }
                _ => {}
            }
            result
        })
    }

    /// `restore-view-script-state-for`: restore `client`'s personal view
    /// checkpoint without a call from that client.
    ///
    /// Only the theme coordinator may, and only while a checkpoint it made
    /// for that client exists (an expired preview lease whose attachment
    /// stopped renewing it). Refused for any other caller, for a client
    /// without a view, and for a view without a theme-made checkpoint. The
    /// view is never created here.
    pub(super) fn restore_for_client(
        &self,
        caller_plugin: Option<&str>,
        client: Uuid,
        shared: &SharedState,
    ) -> Result<Result<(), String>, String> {
        Self::require_checkpoint_owner(caller_plugin)?;
        let client = Self::authenticated(Some(client))?;
        let entry = self
            .entries
            .lock()
            .map_err(|_| "view registry poisoned".to_string())?
            .get(&client)
            .cloned()
            .ok_or_else(|| "client has no view checkpoint".to_string())?;
        let mut entry = entry
            .lock()
            .map_err(|_| "view operation lock poisoned".to_string())?;
        if entry.closed {
            return Err("view disconnected".into());
        }
        if !entry.theme_checkpoint {
            return Err("client has no theme checkpoint".into());
        }
        let overrides = shared.read_model(|model| model.panes.clone());
        if entry.state.read_model(|model| model.panes != overrides) {
            send_engine_command_blocking(&entry.state, |reply| {
                DecorationEngineCommand::CopyOverrides {
                    panes: overrides,
                    reply,
                }
            })
            .ok_or_else(|| "view engine unavailable".to_string())?;
        }
        let result = send_engine_command_blocking(&entry.state, |reply| {
            DecorationEngineCommand::ScriptCheckpoint {
                restore: true,
                reply,
            }
        })
        .unwrap_or_else(|| Err("view engine unavailable".into()));
        if result.is_ok() {
            entry.theme_checkpoint = false;
        }
        Ok(result)
    }

    /// `decoration-input-hooks.handle-input` on `caller`'s view: only a hook
    /// that view's own scene registered is accepted.
    pub(super) fn handle_input_for(
        &self,
        caller: Option<Uuid>,
        shared: &SharedState,
        event: bmux_decoration_plugin_api::decoration_input_hooks::InputEvent,
    ) -> Result<bmux_decoration_plugin_api::decoration_input_hooks::InputResult, String> {
        self.with_view(Self::authenticated(caller)?, shared, |entry| {
            let state = entry.state.clone();
            if !state.read_model(|model| {
                model
                    .scene
                    .input_hooks
                    .iter()
                    .any(|hook| hook.id == event.hook_id)
            }) {
                return Err("stale or foreign decoration hook".to_string());
            }
            let result = match crate::send_attach_input_soft(
                &state,
                crate::input::event_from_wire(event),
                crate::INPUT_HOOK_SOFT_WAIT,
            ) {
                crate::SoftInputReply::Replied(result) => result,
                _ => bmux_plugin::AttachInputResult::default(),
            };
            Ok(crate::input::result_to_wire(result))
        })?
    }

    fn update_layout(entry: &mut Entry, req: view::UpdateLayoutRequest) -> Result<(), String> {
        if entry.closed {
            return Err("view disconnected".into());
        }
        if req.lifetime.is_nil() || req.surfaces.len() > MAX_SURFACES {
            return Err("invalid layout lifetime or surface bound".into());
        }
        if entry.retired.contains(&req.lifetime) {
            return Err("retired view lifetime".into());
        }
        if let Some(lifetime) = entry.lifetime
            && lifetime != req.lifetime
        {
            return Err("close current lifetime before replacement".into());
        }
        if entry.lifetime.is_some() && req.revision <= entry.revision {
            return Err("stale layout revision".into());
        }
        let snapshot = bmux_attach_layout_protocol::attach_layout_protocol::AttachLayoutSnapshot {
            surfaces: req.surfaces,
            revision: req.revision,
        };
        send_engine_command_blocking(&entry.state, |reply| {
            DecorationEngineCommand::LayoutAndFocus {
                snapshot,
                focused: req.focused_pane_id,
                reply,
            }
        })
        .ok_or("view engine unavailable")?;
        entry.lifetime = Some(req.lifetime);
        entry.revision = req.revision;
        Ok(())
    }

    fn close(caller: Uuid, entry: &mut Entry, lifetime: Uuid) -> Result<(), String> {
        if entry.lifetime != Some(lifetime) {
            return Err("stale view lifetime".into());
        }
        if entry.retired.len() >= MAX_RETIRED {
            return Err("view lifetime replacement limit reached; reconnect required".into());
        }
        entry.stop();
        entry.retired.push_back(lifetime);
        let host_async_handle = entry.state.host_async_handle();
        let async_runtime = entry.state.async_runtime();
        let events = entry.state.events();
        let states = entry.state.states();
        let scene_revisions = Arc::clone(&entry.state.runtime.scene_revisions);
        entry.state = SharedState {
            runtime: Arc::new(DecorationRuntime {
                recipient: Some(caller),
                events: Mutex::new(events),
                states: Mutex::new(states),
                scene_revisions,
                ..DecorationRuntime::default()
            }),
        };
        if let Some(handle) = host_async_handle {
            entry.state.set_host_async_handle(handle);
        }
        entry.state.set_async_runtime(async_runtime);
        entry.lifetime = None;
        entry.revision = 0;
        Ok(())
    }
}
