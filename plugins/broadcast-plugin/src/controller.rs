//! Server-process controller. One serialized relay worker; one pending full repair.
use crate::relay::Relay;
use bmux_broadcast_plugin_api::{broadcast_control_v1::Status, broadcast_output_v1::SourceState};
use bmux_plugin_sdk::rt;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use switchy_uuid::Uuid;
use tokio::sync::{Notify, mpsc, oneshot, watch};

const SOURCE_LEASE: Duration = Duration::from_secs(6);
/// How often the publisher renews its relay lease, and how soon a failed renewal is retried.
const HEARTBEAT_PERIOD: Duration = Duration::from_secs(3);
const HEARTBEAT_RETRY: Duration = Duration::from_secs(1);
const MAX_SOURCES: usize = 32;
/// The relay worker has ended, or is being dropped: it answers no request any more.
const WORKER_GONE: &str = "controller_stopped";
/// How long a shutdown waits for a worker being dropped to end.
const WORKER_END_LIMIT: Duration = Duration::from_secs(5);
/// A shutdown whose stop the relay did not confirm, as the user reads it.
const CLEANUP_REQUIRED: &str = "broadcast_cleanup_required: the relay did not confirm that the broadcast stopped. Viewers may see its last frame until the relay's lease ends, within 15 seconds. Restart bmux before using the broadcast plugin again";
struct Source {
    owner: Uuid,
    expires: Instant,
    last: Option<(u64, String, u64)>,
    content: Option<[u8; 32]>,
    terminal_stop: Option<watch::Sender<bool>>,
    observer_seen: Option<Instant>,
    label: String,
}
struct Pending {
    refresh: u64,
    bytes: Vec<u8>,
    relay_revision: Option<u64>,
}
struct Owned {
    owner: Uuid,
    token: String,
    source: String,
    profile: Option<String>,
}
struct State {
    observations: crate::diagnostics::Shared,
    sources: BTreeMap<String, Source>,
    selected: Option<String>,
    // Retained even after lease loss/unregister: a selected ID must not rebind
    // to another authenticated view while its publication is still selected.
    selected_owner: Option<Uuid>,
    refresh: u64,
    local: &'static str,
    remote: &'static str,
    error: Option<&'static str>,
    pending: Option<Pending>,
    suppressed: u64,
    coalesced: u64,
    owned: Option<Owned>,
    viewer_url: Option<String>,
    starts: BTreeMap<String, (Uuid, Option<String>)>,
}
impl Default for State {
    fn default() -> Self {
        Self {
            observations: crate::diagnostics::Shared::default(),
            sources: BTreeMap::new(),
            selected: None,
            selected_owner: None,
            refresh: 1,
            local: "stopped",
            remote: "offline",
            error: None,
            pending: None,
            suppressed: 0,
            coalesced: 0,
            owned: None,
            viewer_url: None,
            starts: BTreeMap::new(),
        }
    }
}
impl State {
    fn status(&self) -> Status {
        Status {
            local: self.local.into(),
            remote: self.remote.into(),
            source_id: self.selected.clone(),
            error_code: self.error.map(str::to_owned),
        }
    }
    fn invalidate(&mut self) {
        if let Ok(mut observations) = self.observations.lock() {
            observations.invalidate();
        }
        self.refresh = self.refresh.saturating_add(1);
        self.pending = None;
    }
    fn available(&self) -> bool {
        self.selected
            .as_ref()
            .and_then(|id| self.sources.get(id))
            .is_some_and(|s| s.expires > Instant::now())
    }
    fn source_state(&self, id: &str) -> SourceState {
        SourceState {
            refresh: self.refresh,
            selected: self.local == "running"
                && self.selected.as_deref() == Some(id)
                && self.available(),
        }
    }
}
pub enum Control {
    Start(Box<Relay>, String),
    Pause,
    Resume,
    Stop,
    Source(String),
    Shutdown,
}
struct Request {
    control: Control,
    reply: oneshot::Sender<Status>,
}
/// The relay a worker drives. When the worker is dropped (its activation's
/// tasks were aborted for teardown) the relay goes back to `slot`, so
/// deactivation can still tell the relay the publication stopped.
type RelaySlot = Arc<Mutex<Option<Box<Relay>>>>;
struct HeldRelay {
    relay: Option<Box<Relay>>,
    slot: RelaySlot,
}
impl Drop for HeldRelay {
    fn drop(&mut self) {
        if let Some(relay) = self.relay.take()
            && let Ok(mut slot) = self.slot.lock()
        {
            *slot = Some(relay);
        }
    }
}
/// Owner-bound presentation mechanism. No process-global renderer is selected
/// by the shared definition; both controller and worker use this exact port.
pub trait IndicatorPort: Send + Sync {
    fn update(&self, local: &str, remote: &str);
    fn remove(&self);
    fn status(&self) -> bmux_broadcast_plugin_api::broadcast_presentation_v1::Indicator;
    /// Publish the indicator as state (`broadcast-indicator-state-v1`) on this
    /// activation's `events`, now and on every change; `None` ends that.
    fn publish_state(&self, _events: Option<Arc<bmux_plugin::EventBus>>) {}
}
pub struct Controller {
    indicator: Arc<dyn IndicatorPort>,
    state: Arc<Mutex<State>>,
    commands: mpsc::Sender<Request>,
    gate: watch::Sender<u64>,
    /// Serializes operations that wait for the worker's reply.
    operation: tokio::sync::Mutex<()>,
    worker: Mutex<Option<rt::JoinHandle<()>>>,
    terminals: Mutex<Vec<rt::JoinHandle<()>>>,
    dirty: Arc<Notify>,
    relay: RelaySlot,
}
impl Controller {
    #[cfg(test)]
    pub fn new() -> Result<Self, &'static str> {
        Self::with_indicator(Arc::new(crate::indicator::FactIndicator::default()))
    }
    /// A controller whose relay worker is a plug-rt task in the current
    /// activation scope: teardown aborts it with the activation.
    pub fn with_indicator(indicator: Arc<dyn IndicatorPort>) -> Result<Self, &'static str> {
        let state = Arc::new(Mutex::new(State::default()));
        let (commands, receiver) = mpsc::channel(8);
        let (gate, worker_gate) = watch::channel(1);
        let dirty = Arc::new(Notify::new());
        let relay = RelaySlot::default();
        let worker = rt::spawn_named(
            "broadcast-relay-worker",
            worker(
                state.clone(),
                receiver,
                worker_gate,
                dirty.clone(),
                Arc::clone(&indicator),
                HeldRelay {
                    relay: None,
                    slot: relay.clone(),
                },
            ),
        );
        if worker.is_finished() {
            return Err("executor_unavailable");
        }
        Ok(Self {
            indicator,
            state,
            commands,
            gate,
            operation: tokio::sync::Mutex::new(()),
            worker: Mutex::new(Some(worker)),
            terminals: Mutex::new(Vec::new()),
            dirty,
            relay,
        })
    }
    pub fn diagnostics(
        &self,
    ) -> Result<bmux_broadcast_plugin_api::broadcast_diagnostics_v1::Snapshot, &'static str> {
        let state = self.state.lock().map_err(|_| "controller_unavailable")?;
        let observations = state
            .observations
            .lock()
            .map_err(|_| "controller_unavailable")?;
        let mut snapshot = observations.snapshot(
            state.local,
            state.remote,
            state.refresh,
            state.suppressed,
            state.coalesced,
        );
        snapshot.local_error_code = state.error.map(str::to_owned);
        snapshot.source_lease_remaining_ms = state
            .selected
            .as_ref()
            .and_then(|id| state.sources.get(id))
            .map(|source| {
                u64::try_from(
                    source
                        .expires
                        .saturating_duration_since(Instant::now())
                        .as_millis(),
                )
                .unwrap_or(u64::MAX)
            });
        if let Some(source) = state.selected.as_ref().and_then(|id| state.sources.get(id)) {
            snapshot.observer_state = Some(
                if source.terminal_stop.is_some() {
                    if source.expires <= Instant::now() {
                        "lease_expired"
                    } else {
                        "registered"
                    }
                } else {
                    "external_producer"
                }
                .into(),
            );
            snapshot.observer_age_ms = source
                .observer_seen
                .map(|at| u64::try_from(at.elapsed().as_millis()).unwrap_or(u64::MAX));
            snapshot.observer_exit = None;
        }
        Ok(snapshot)
    }
    pub fn events(
        &self,
        last: u32,
    ) -> Result<Vec<bmux_broadcast_plugin_api::broadcast_diagnostics_v1::Event>, &'static str> {
        let state = self.state.lock().map_err(|_| "controller_unavailable")?;
        let observations = state
            .observations
            .lock()
            .map_err(|_| "controller_unavailable")?;
        Ok(observations.events(last))
    }
    pub fn status(&self) -> Result<Status, &'static str> {
        Ok(self
            .state
            .lock()
            .map_err(|_| "controller_unavailable")?
            .status())
    }
    async fn control(&self, control: Control) -> Result<Status, &'static str> {
        let _operation = self.operation.lock().await;
        self.control_locked(control, None).await
    }
    /// Explicit publication-wide operator path; service callers must prove local authority.
    /// Scoped integrations must keep using `control_owned` / `stop_owned`.
    pub async fn control_publication(&self, control: Control) -> Result<Status, &'static str> {
        if !matches!(
            control,
            Control::Start(_, _)
                | Control::Pause
                | Control::Resume
                | Control::Stop
                | Control::Source(_)
        ) {
            return Err("invalid_publication_control");
        }
        self.control(control).await
    }
    pub async fn control_owned(
        &self,
        owner: Uuid,
        control: Control,
    ) -> Result<Status, &'static str> {
        let _operation = self.operation.lock().await;
        self.control_locked(control, Some(owner)).await
    }
    async fn control_locked(
        &self,
        control: Control,
        owner: Option<Uuid>,
    ) -> Result<Status, &'static str> {
        let response = self.admit(control, owner)?;
        rt::time::timeout(Duration::from_secs(10), response)
            .await
            .map_err(|_| "controller_timeout")?
            .map_err(|_| WORKER_GONE)
    }
    /// Admit `control`: the local gate transition and the worker request,
    /// atomically. A full command queue rejects the action without changing
    /// local state, and so does one whose worker is gone.
    fn admit(
        &self,
        control: Control,
        owner: Option<Uuid>,
    ) -> Result<oneshot::Receiver<Status>, &'static str> {
        let (reply, response) = oneshot::channel();
        let mut state = self.state.lock().map_err(|_| "controller_unavailable")?;
        if let Some(owner) = owner {
            if state.local != "stopped" && state.selected_owner != Some(owner) {
                return Err("source_not_owned");
            }
            if let Control::Start(_, id) | Control::Source(id) = &control
                && state
                    .sources
                    .get(id)
                    .is_none_or(|source| source.owner != owner)
            {
                return Err("source_not_owned");
            }
        }
        let permit = self.commands.try_reserve().map_err(|error| match error {
            mpsc::error::TrySendError::Full(()) => "controller_busy",
            mpsc::error::TrySendError::Closed(()) => WORKER_GONE,
        })?;
        match &control {
            Control::Start(_, id) => {
                if state.local != "stopped"
                    || state
                        .sources
                        .get(id)
                        .is_none_or(|s| s.expires <= Instant::now())
                {
                    return Err("source_unavailable_or_already_started");
                }
                state.selected_owner = state.sources.get(id).map(|source| source.owner);
                state.selected = Some(id.clone());
                if let Some(source) = state.sources.get_mut(id) {
                    source.last = None;
                    source.content = None;
                }
                state.local = "starting";
            }
            Control::Pause => {
                if state.local != "running" && state.local != "recovering" {
                    return Err("not_running");
                }
                state.local = "paused";
            }
            Control::Resume => {
                if state.local != "paused"
                    && state.local != "unavailable"
                    && state.local != "recovering"
                {
                    return Err("not_paused");
                }
                if !state.available() {
                    return Err("source_unavailable");
                }
                state.local = "starting";
            }
            Control::Stop | Control::Shutdown => {
                state.local = "stopped";
                // Explicit stop closes only the selected publication's observers;
                // unrelated registered sources remain available for later selection.
                let stop_owner = if matches!(&control, Control::Shutdown) {
                    None
                } else {
                    owner.or(state.selected_owner)
                };
                for source in state.sources.values() {
                    if stop_owner.is_some_and(|owner| owner != source.owner) {
                        continue;
                    }
                    if let Some(stop) = &source.terminal_stop {
                        stop.send_replace(true);
                    }
                }
            }
            Control::Source(id) => {
                if state
                    .sources
                    .get(id)
                    .is_none_or(|s| s.expires <= Instant::now())
                {
                    return Err("source_unavailable");
                }
                if state.local == "stopped" {
                    return Err("not_started");
                }
                state.selected_owner = state.sources.get(id).map(|source| source.owner);
                state.selected = Some(id.clone());
                if let Some(source) = state.sources.get_mut(id) {
                    source.last = None;
                    source.content = None;
                }
                if state.local != "paused" {
                    state.local = "starting";
                }
            }
        }
        if matches!(
            &control,
            Control::Start(_, _) | Control::Source(_) | Control::Stop | Control::Shutdown
        ) {
            state.owned = None;
            if !matches!(&control, Control::Source(_)) {
                state.viewer_url = None;
            }
        }
        state.invalidate();
        self.indicator.update(state.local, state.remote);
        self.gate.send_replace(state.refresh);
        permit.send(Request { control, reply });
        drop(state);
        Ok(response)
    }
    pub fn register_label(
        &self,
        owner: Uuid,
        id: &str,
        label: &str,
    ) -> Result<bmux_broadcast_plugin_api::broadcast_turnkey_v1::SourceDescriptor, &'static str>
    {
        if label.is_empty()
            || label.len() > 64
            || !label.bytes().all(|b| b.is_ascii_graphic() || b == b' ')
        {
            return Err("invalid_source_label");
        }
        self.source(owner, id, true)?;
        let mut state = self.state.lock().map_err(|_| "controller_unavailable")?;
        let selected = state.selected.as_deref() == Some(id);
        let source = state.sources.get_mut(id).ok_or("source_not_registered")?;
        if source.owner != owner {
            return Err("source_not_owned");
        }
        source.label = label.into();
        Ok(
            bmux_broadcast_plugin_api::broadcast_turnkey_v1::SourceDescriptor {
                source_id: id.into(),
                label: label.into(),
                selected,
            },
        )
    }
    pub fn sources(
        &self,
    ) -> Result<Vec<bmux_broadcast_plugin_api::broadcast_turnkey_v1::SourceDescriptor>, &'static str>
    {
        let state = self.state.lock().map_err(|_| "controller_unavailable")?;
        Ok(state
            .sources
            .iter()
            .filter(|(_, source)| source.expires > Instant::now())
            .map(
                |(id, source)| bmux_broadcast_plugin_api::broadcast_turnkey_v1::SourceDescriptor {
                    source_id: id.clone(),
                    label: source.label.clone(),
                    selected: state.selected.as_ref() == Some(id),
                },
            )
            .collect())
    }
    pub fn turnkey_status(
        &self,
    ) -> Result<bmux_broadcast_plugin_api::broadcast_turnkey_v1::BroadcastStatus, &'static str>
    {
        let state = self.state.lock().map_err(|_| "controller_unavailable")?;
        let status = state.status();
        Ok(
            bmux_broadcast_plugin_api::broadcast_turnkey_v1::BroadcastStatus {
                local: status.local,
                remote: status.remote,
                source_id: status.source_id,
                error_code: status.error_code,
                viewer_url: state.viewer_url.clone(),
            },
        )
    }
    /// Operator start keeps the producer's ownership and returns no scoped cleanup token.
    pub async fn start_profile_publication(
        &self,
        id: &str,
        relay: Relay,
        url: String,
        state_root: &std::path::Path,
    ) -> Result<bmux_broadcast_plugin_api::broadcast_turnkey_v1::BroadcastStatus, &'static str>
    {
        let _operation = self.operation.lock().await;
        {
            let state = self.state.lock().map_err(|_| "controller_unavailable")?;
            if state.local != "stopped"
                || state
                    .sources
                    .get(id)
                    .is_none_or(|source| source.expires <= Instant::now())
            {
                return Err("source_unavailable_or_already_started");
            }
        }
        // Retain the no-replay fence used by profile starts. Never register or
        // renew someone else's source as part of operator selection.
        crate::start_identity::claim(state_root, id)?;
        let result = self
            .control_locked(Control::Start(Box::new(relay), id.into()), None)
            .await;
        let mut state = self.state.lock().map_err(|_| "controller_unavailable")?;
        if state.selected.as_deref() != Some(id) || state.local == "stopped" {
            return Err(result.err().unwrap_or("start_not_admitted"));
        }
        state.viewer_url = Some(url);
        drop(state);
        self.turnkey_status()
    }
    pub async fn start_owned(
        &self,
        owner: Uuid,
        id: &str,
        profile: Option<String>,
        relay: Relay,
        url: String,
        state_root: &std::path::Path,
    ) -> Result<bmux_broadcast_plugin_api::broadcast_turnkey_v1::Publication, &'static str> {
        let _operation = self.operation.lock().await;
        {
            let state = self.state.lock().map_err(|_| "controller_unavailable")?;
            if state
                .sources
                .get(id)
                .is_none_or(|source| source.owner != owner || source.expires <= Instant::now())
            {
                return Err("source_not_owned");
            }
            if let Some(owned) = &state.owned {
                if owned.owner == owner
                    && owned.source == id
                    && owned.profile == profile
                    && state.local != "stopped"
                {
                    return Ok(owned_publication(&state, &owned.token));
                }
                return Err("publication_already_owned");
            }
            if state.local != "stopped" {
                return Err("source_unavailable_or_already_started");
            }
            if state.starts.contains_key(id) {
                return Err("start_identity_superseded");
            }
            if state.starts.len() >= 1024 {
                return Err("start_identity_limit");
            }
        }
        crate::start_identity::claim(state_root, id)?;
        // Keep the token even on remote uncertainty: retries return the same admitted start.
        let result = self
            .control_locked(Control::Start(Box::new(relay), id.into()), Some(owner))
            .await;
        let mut state = self.state.lock().map_err(|_| "controller_unavailable")?;
        if state.selected.as_deref() != Some(id) || state.local == "stopped" {
            return Err(result.err().unwrap_or("start_not_admitted"));
        }
        let token = Uuid::new_v4().to_string();
        state.starts.insert(id.into(), (owner, profile.clone()));
        state.owned = Some(Owned {
            owner,
            token: token.clone(),
            source: id.into(),
            profile,
        });
        state.viewer_url = Some(url);
        Ok(owned_publication(&state, &token))
    }
    pub async fn stop_owned(&self, owner: Uuid, token: &str) -> Result<bool, &'static str> {
        let _operation = self.operation.lock().await;
        {
            let state = self.state.lock().map_err(|_| "controller_unavailable")?;
            if state.owned.as_ref().is_none_or(|owned| {
                owned.owner != owner
                    || owned.token != token
                    || state.selected.as_ref() != Some(&owned.source)
            }) {
                return Ok(false);
            }
        }
        self.control_locked(Control::Stop, Some(owner)).await?;
        Ok(true)
    }
    pub fn source(
        &self,
        owner: Uuid,
        id: &str,
        register: bool,
    ) -> Result<SourceState, &'static str> {
        Uuid::parse_str(id).map_err(|_| "invalid_source")?;
        let mut state = self.state.lock().map_err(|_| "controller_unavailable")?;
        let now = Instant::now();
        if state.selected.as_deref() == Some(id)
            && state
                .selected_owner
                .is_some_and(|selected_owner| selected_owner != owner)
        {
            return Err("source_not_owned");
        }
        if let Some(source) = state.sources.get(id) {
            if source.expires > now && source.owner != owner {
                return Err("source_not_owned");
            }
            if source.expires <= now && !register {
                return Err("source_expired");
            }
        } else if !register {
            return Err("source_not_registered");
        }
        let expired = state
            .sources
            .get(id)
            .is_some_and(|source| source.expires <= now);
        if expired {
            if let Some(stop) = state
                .sources
                .remove(id)
                .and_then(|source| source.terminal_stop)
            {
                stop.send_replace(true);
            }
            if state.selected.as_deref() == Some(id) && state.local != "stopped" {
                state.invalidate();
                state.local = "unavailable";
                self.gate.send_replace(state.refresh);
            }
        }
        if let Some(source) = state.sources.get_mut(id) {
            source.expires = now + SOURCE_LEASE;
            if source.terminal_stop.is_some() {
                source.observer_seen = Some(now);
            }
        } else {
            state.sources.retain(|_, source| source.expires > now);
            if state.sources.len() >= MAX_SOURCES {
                return Err("source_limit");
            }
            state.sources.insert(
                id.into(),
                Source {
                    owner,
                    expires: now + SOURCE_LEASE,
                    last: None,
                    content: None,
                    terminal_stop: None,
                    observer_seen: None,
                    label: "Source".into(),
                },
            );
        }
        if state.selected.as_deref() == Some(id)
            && let Ok(mut observations) = state.observations.lock()
        {
            observations.poll();
        }
        Ok(state.source_state(id))
    }
    pub fn unregister(&self, owner: Uuid, id: &str) -> Result<bool, &'static str> {
        self.unregister_with_error(owner, id, None)
    }

    fn unregister_with_error(
        &self,
        owner: Uuid,
        id: &str,
        observer_error: Option<&'static str>,
    ) -> Result<bool, &'static str> {
        let mut state = self.state.lock().map_err(|_| "controller_unavailable")?;
        if state.sources.get(id).is_none_or(|s| s.owner != owner) {
            return Err("source_not_owned");
        }
        let removed = state.sources.remove(id);
        let terminal_observer = removed
            .as_ref()
            .is_some_and(|source| source.terminal_stop.is_some());
        if let Some(stop) = removed.and_then(|source| source.terminal_stop) {
            stop.send_replace(true);
        }
        if state.selected.as_deref() == Some(id) && state.local != "stopped" {
            state.invalidate();
            state.local = "unavailable";
            if let Some(code) = observer_error {
                state.error = Some(code);
            }
            if let Ok(mut observations) = state.observations.lock() {
                observations.observer(
                    if terminal_observer {
                        "exited"
                    } else {
                        "unregistered"
                    },
                    observer_error,
                );
            }
            self.gate.send_replace(state.refresh);
        }
        Ok(true)
    }
    pub async fn terminal(
        self: &Arc<Self>,
        owner: Uuid,
        id: String,
        selection: crate::terminal::RuntimeSelection,
        target: Uuid,
        (cols, rows): (u16, u16),
        cancellation: Option<bmux_plugin_sdk::ServiceCancellation>,
    ) -> Result<Status, &'static str> {
        if !rt::runtime_available() {
            return Err("executor_unavailable");
        }
        // Verify the explicit executable before registering any source
        // authority, and before taking the operation lock: the runtime is the
        // caller's choice and may be slow or never answer, which must cost
        // only this caller's wait (it ends when the caller stops waiting),
        // never every other operation queued behind the lock.
        selection
            .verify(crate::identity::cancelled(cancellation))
            .await?;
        let _operation = self.operation.lock().await;
        self.source(owner, &id, true)?;
        let (stop, stopped) = watch::channel(false);
        {
            let mut state = self.state.lock().map_err(|_| "controller_unavailable")?;
            let source = state.sources.get_mut(&id).ok_or("source_not_registered")?;
            if source.terminal_stop.is_some() {
                return Err("terminal_already_registered");
            }
            source.terminal_stop = Some(stop);
            source.observer_seen = Some(Instant::now());
            if let Ok(mut observations) = state.observations.lock() {
                observations.observer("running", None);
            }
        }
        let controller = self.clone();
        let handle = rt::spawn_named("broadcast-terminal-observer", async move {
            let (frames, mut latest) = watch::channel(None);
            let observation =
                crate::terminal::observe(selection, target, cols, rows, frames, stopped);
            switchy_async::pin!(observation);
            let mut gate = controller.gate.subscribe();
            // Lease renewal never creates a frame or re-encodes output.
            let mut lease = rt::time::interval(SOURCE_LEASE / 2);
            let mut sent = None;
            let observer_error = loop {
                switchy_async::select! {
                    result = &mut observation => break result.err(),
                    _ = lease.tick() => {
                        if controller.source(owner, &id, false).is_err() { break None; }
                        continue;
                    },
                    result = gate.changed() => { if result.is_err() { break None; } },
                    result = latest.changed() => {
                        if result.is_err() { break observation.await.err(); }
                    },
                }
                let Ok(source) = controller.source(owner, &id, false) else {
                    break None;
                };
                if !source.selected {
                    continue;
                }
                let bytes: Option<Arc<[u8]>> = latest.borrow().clone();
                if let Some(bytes) = bytes {
                    // The frame last accepted for this refresh, held so its
                    // identity cannot be reused by a later frame.
                    let unsent = !sent.as_ref().is_some_and(|(refresh, last)| {
                        *refresh == source.refresh && Arc::ptr_eq(last, &bytes)
                    });
                    if unsent
                        && controller
                            .publish(owner, &id, source.refresh, bytes.to_vec())
                            .is_ok_and(|accepted| accepted)
                    {
                        sent = Some((source.refresh, bytes));
                    }
                }
            };
            let _ = controller.unregister_with_error(owner, &id, observer_error);
        });
        let mut terminals = self.terminals.lock().map_err(|_| "executor_unavailable")?;
        terminals.retain(|handle| !handle.is_finished());
        terminals.push(handle);
        drop(terminals);
        self.status()
    }

    /// Stop the publication for teardown: the relay is told it stopped and
    /// every terminal observer ends.
    ///
    /// While the worker runs this is a `Shutdown` control. Once the
    /// activation's tasks were aborted (deactivation) the worker is gone: the
    /// observers were dropped with their children, and the relay the worker
    /// held is told to stop here.
    pub async fn shutdown_checked(&self) -> Result<(), &'static str> {
        let worker = self
            .worker
            .lock()
            .map_err(|_| "executor_unavailable")?
            .take();
        match worker {
            Some(mut worker) if !worker.is_finished() => {
                let status = self.control(Control::Shutdown).await;
                match status {
                    Ok(status) if status.remote == "offline" => {
                        worker.await.map_err(|_| "executor_failed")?;
                    }
                    Err(WORKER_GONE) => {
                        // Teardown aborted it but was still dropping it. Once it has ended,
                        // it has given back the relay.
                        let ended = rt::time::timeout(WORKER_END_LIMIT, &mut worker).await;
                        if ended.is_err() {
                            *self.worker.lock().map_err(|_| "executor_unavailable")? = Some(worker);
                            return Err(CLEANUP_REQUIRED);
                        }
                        self.stop_released_relay().await?;
                    }
                    other => {
                        // Keep the worker: it retries the unacknowledged stop.
                        *self.worker.lock().map_err(|_| "executor_unavailable")? = Some(worker);
                        other?;
                        return Err(CLEANUP_REQUIRED);
                    }
                }
            }
            _ => self.stop_released_relay().await?,
        }
        let terminals: Vec<_> = self
            .terminals
            .lock()
            .map_err(|_| "executor_unavailable")?
            .drain(..)
            .collect();
        let mut failed = false;
        for terminal in terminals {
            failed |= terminal.await.is_err_and(|error| error.is_panic());
        }
        if failed {
            return Err("terminal_executor_failed");
        }
        Ok(())
    }

    /// Stop what the aborted worker left: local state and observers, then
    /// the relay it held, if any.
    async fn stop_released_relay(&self) -> Result<(), &'static str> {
        {
            let mut state = self.state.lock().map_err(|_| "controller_unavailable")?;
            state.local = "stopped";
            for source in state.sources.values() {
                if let Some(stop) = &source.terminal_stop {
                    stop.send_replace(true);
                }
            }
            state.owned = None;
            state.viewer_url = None;
            state.invalidate();
        }
        let relay = self
            .relay
            .lock()
            .map_err(|_| "controller_unavailable")?
            .take();
        let result = match &relay {
            Some(relay) => relay.mutation("stop", None).await,
            None => Ok(()),
        };
        let mut state = self.state.lock().map_err(|_| "controller_unavailable")?;
        if result.is_ok() {
            state.remote = "offline";
            state.error = None;
        } else {
            state.remote = "stop_unacknowledged";
            state.error = result.err();
            drop(state);
            // Keep the relay, as an unacknowledged stop keeps it.
            *self.relay.lock().map_err(|_| "controller_unavailable")? = relay;
            return Err(CLEANUP_REQUIRED);
        }
        self.indicator.update(state.local, state.remote);
        Ok(())
    }
    #[cfg(test)]
    pub async fn shutdown(&self) {
        let _ = self.shutdown_checked().await;
    }

    pub fn publish(
        &self,
        owner: Uuid,
        id: &str,
        refresh: u64,
        bytes: Vec<u8>,
    ) -> Result<bool, &'static str> {
        if bytes.is_empty() || bytes.len() > crate::relay::MAX_FRAME_BYTES {
            return Err("frame_bound");
        }
        // Validation happens off the render path, before touching pending authority.
        let frame = bmux_web_renderer::decode_binary(&bytes, None).map_err(|_| "invalid_frame")?;
        if frame.revision() == 0 {
            return Err("invalid_frame");
        }
        let key = content_key(&frame)?;
        let mut state = self.state.lock().map_err(|_| "controller_unavailable")?;
        if !state.source_state(id).selected || state.refresh != refresh {
            return Ok(false);
        }
        let source = state.sources.get_mut(id).ok_or("source_not_registered")?;
        if source.owner != owner {
            return Err("source_not_owned");
        }
        if source
            .last
            .as_ref()
            .is_some_and(|(_, generation, _)| generation != frame.generation())
        {
            source.last = None;
            state.invalidate();
            self.gate.send_replace(state.refresh);
            return Ok(false);
        }
        if source
            .last
            .as_ref()
            .is_some_and(|(old_refresh, _generation, revision)| {
                *old_refresh == refresh && *revision >= frame.revision()
            })
        {
            return Err("stale_frame");
        }
        let duplicate = source
            .last
            .as_ref()
            .is_some_and(|(old_refresh, _, _)| *old_refresh == refresh)
            && source.content == Some(key);
        source.last = Some((refresh, frame.generation().into(), frame.revision()));
        source.content = Some(key);
        if let Ok(mut observations) = state.observations.lock() {
            observations.generation(frame.generation());
            observations.source(frame.revision(), duplicate);
        }
        if duplicate {
            state.suppressed = state.suppressed.saturating_add(1);
            return Ok(true);
        }
        if state.pending.is_some() {
            state.coalesced = state.coalesced.saturating_add(1);
        }
        state.pending = Some(Pending {
            refresh,
            bytes,
            relay_revision: None,
        });
        self.dirty.notify_one();
        Ok(true)
    }
}

#[derive(Clone, Copy, serde::Serialize)]
pub struct DeliveryCounters {
    pub suppressed: u64,
    pub coalesced: u64,
}

impl Controller {
    pub fn delivery_counters(&self) -> Result<DeliveryCounters, &'static str> {
        let state = self.state.lock().map_err(|_| "controller_unavailable")?;
        Ok(DeliveryCounters {
            suppressed: state.suppressed,
            coalesced: state.coalesced,
        })
    }
}

fn content_key(frame: &bmux_web_renderer::BrowserFrame) -> Result<[u8; 32], &'static str> {
    let mut value = serde_json::to_value(frame).map_err(|_| "invalid_frame")?;
    let object = value.as_object_mut().ok_or("invalid_frame")?;
    object.remove("revision");
    object.remove("damage");
    Ok(switchy_digest::sha256(
        serde_json::to_vec(&value).map_err(|_| "invalid_frame")?,
    ))
}

fn owned_publication(
    state: &State,
    token: &str,
) -> bmux_broadcast_plugin_api::broadcast_turnkey_v1::Publication {
    let status = state.status();
    bmux_broadcast_plugin_api::broadcast_turnkey_v1::Publication {
        token: token.into(),
        local: status.local,
        remote: status.remote,
        source_id: status.source_id,
        error_code: status.error_code,
        viewer_url: state.viewer_url.clone(),
    }
}
async fn worker(
    state: Arc<Mutex<State>>,
    mut commands: mpsc::Receiver<Request>,
    mut gate: watch::Receiver<u64>,
    dirty: Arc<Notify>,
    indicator: Arc<dyn IndicatorPort>,
    mut held: HeldRelay,
) {
    let relay = &mut held.relay;
    let mut revision = 0_u64;
    let mut heartbeat = Instant::now();
    let mut source_paused = false;
    let mut retry_after = Instant::now();
    let fps = std::env::var("BMUX_BROADCAST_MAX_FPS")
        .ok()
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|fps| (1..=60).contains(fps))
        .unwrap_or(60);
    let period = Duration::from_secs_f64(1.0 / f64::from(fps));
    let mut next_frame = Instant::now();
    loop {
        let deadline = {
            let Ok(current) = state.lock() else {
                break;
            };
            let now = Instant::now();
            let mut deadline = now + Duration::from_secs(60);
            if relay.is_some() && current.local != "stopped"
                || current.remote == "stop_unacknowledged"
            {
                deadline = deadline.min(heartbeat + HEARTBEAT_PERIOD);
            }
            if matches!(current.local, "running" | "recovering") {
                if let Some(source) = current
                    .selected
                    .as_ref()
                    .and_then(|id| current.sources.get(id))
                {
                    deadline = deadline.min(source.expires);
                }
                if relay.is_some() && (current.local == "recovering" || current.pending.is_some()) {
                    deadline = deadline.min(retry_after.max(next_frame));
                }
            }
            if relay.is_some() && current.local == "unavailable" && !source_paused {
                deadline = now;
            }
            deadline.saturating_duration_since(now)
        };
        switchy_async::select! {
            request = commands.recv() => {
                let Some(request) = request else { break; };
                let shutdown = matches!(&request.control, Control::Shutdown);
                let result = match request.control {
                    Control::Start(mut next, _) => { if let Ok(state) = state.lock() { next.observe(state.observations.clone()); } let result = next.start().await; *relay = Some(next); if result.is_ok() { revision = 0; source_paused = false; } result }
                    Control::Pause => match relay.as_deref() { Some(relay) => relay.mutation("pause", None).await, None => Err("not_started") },
                    Control::Stop | Control::Shutdown => match relay.as_deref() { Some(relay) => relay.mutation("stop", None).await, None => Ok(()) },
                    Control::Resume | Control::Source(_) => match relay.as_deref() {
                        Some(relay) => {
                            let remain_paused = state.lock().is_ok_and(|state| state.local == "paused");
                            let paused = relay.mutation("pause", None).await;
                            if paused.is_ok() && !remain_paused { relay.mutation("resume", None).await } else { paused }
                        },
                        None => Err("not_started")
                    },
                };
                if let Ok(mut state) = state.lock() {
                    // A source observer may fail while the relay request is in
                    // flight. A successful relay reply must not erase that local
                    // failure or make its unavailable source appear healthy.
                    if result.is_err() || state.local != "unavailable" {
                        state.error = result.err();
                    }
                    match state.local {
                        "starting" if result.is_ok() => { state.local = "running"; state.remote = "starting"; source_paused = false; }
                        "starting" => { state.local = "unavailable"; state.remote = "unknown"; }
                        "paused" => state.remote = if result.is_ok() { "paused" } else { "unknown" },
                        "stopped" => { state.remote = if result.is_ok() { "offline" } else { "stop_unacknowledged" }; if result.is_ok() { *relay = None; } }
                        _ => {}
                    }
                    let _ = request.reply.send(state.status());
                }
                if shutdown && result.is_ok() { break; }
                gate.borrow_and_update();
                heartbeat = Instant::now();
            }
            _ = dirty.notified() => { continue; }
            result = gate.changed() => { if result.is_err() { break; } continue; }
            () = rt::time::sleep(deadline) => {
                let (pending, should_pause) = {
                    let Ok(mut state) = state.lock() else { break; };
                    let expired = matches!(state.local, "running" | "recovering") && !state.available();
                    if expired { state.invalidate(); state.local = "unavailable"; state.error = Some("source_expired"); }
                    let pause = state.local == "unavailable" && !source_paused;
                    gate.borrow_and_update();
                    let pending = if relay.is_some() && state.local == "running" && Instant::now() >= retry_after.max(next_frame) { state.pending.take().filter(|p| p.refresh == state.refresh) } else { None };
                    (pending, pause)
                };
                let Some(remote) = relay.as_ref() else { continue; };
                if should_pause {
                    let result = remote.mutation("pause", None).await;
                    if let Ok(mut state) = state.lock() { state.remote = if result.is_ok() { "paused" } else { "unknown" }; }
                    source_paused = result.is_ok();
                }
                if let Some(pending) = pending {
                    let Some(next) = pending.relay_revision.or_else(|| revision.checked_add(1)) else { continue; };
                    let lease_guard = async {
                        loop {
                            rt::time::sleep(Duration::from_millis(25)).await;
                            let Ok(state) = state.lock() else { return "controller_unavailable"; };
                            if state.refresh != pending.refresh || state.local != "running" { return "upload_invalidated"; }
                            if !state.available() { return "source_expired"; }
                        }
                    };
                    let result = switchy_async::select! {
                        result = remote.mutation("frame", Some((next, &pending.bytes))) => result,
                        _ = gate.changed() => Err("upload_invalidated"),
                        code = lease_guard => Err(code),
                    };
                    revision = next;
                    next_frame = Instant::now() + period;
                    if let Ok(mut state) = state.lock()
                        && state.refresh == pending.refresh && state.local == "running" {
                            state.error = result.err();
                            state.remote = if result.is_ok() { "live" } else { "unknown" };
                            if matches!(result, Err("relay_unreachable" | "relay_transient")) {
                                retry_after = Instant::now() + Duration::from_secs(1);
                                if state.pending.is_none() { state.pending = Some(Pending { refresh: pending.refresh, bytes: pending.bytes, relay_revision: Some(next) }); }
                            }
                            if result == Err("relay_epoch_lost") { state.invalidate(); state.local = "recovering"; retry_after = Instant::now() + Duration::from_secs(1); }
                            if result == Err("source_expired") { state.invalidate(); state.local = "unavailable"; }
                    }
                }
                if heartbeat.elapsed() >= HEARTBEAT_PERIOD {
                    let operation = match state.lock().ok().map(|s| (s.local, s.remote)) {
                        Some(("stopped", "stop_unacknowledged")) => "stop",
                        Some(("stopped", _)) => continue,
                        Some(("paused" | "unavailable", remote)) if remote != "paused" => "pause",
                        _ => "heartbeat",
                    };
                    let result = remote.mutation(operation, None).await;
                    let failed = result.is_err();
                    if let Ok(mut state) = state.lock() {
                        if let Err(code) = result {
                            state.error = Some(code);
                            if state.local != "stopped" { state.remote = "unknown"; }
                            if code == "relay_epoch_lost" && state.local == "running" { state.invalidate(); state.local = "recovering"; retry_after = Instant::now() + Duration::from_secs(1); }
                        }
                        else if operation == "stop" { state.remote = "offline"; state.error = None; }
                        else if operation == "pause" { state.remote = "paused"; }
                    }
                    // A failed heartbeat is retried after 1 s instead of the usual 3 s, so one
                    // lost request cannot use up most of the relay's 15 s lease.
                    heartbeat = if failed {
                        Instant::now().checked_sub(HEARTBEAT_PERIOD - HEARTBEAT_RETRY).unwrap_or_else(Instant::now)
                    } else {
                        Instant::now()
                    };
                }
                let recover = state.lock().is_ok_and(|state| state.local == "recovering" && state.available()) && Instant::now() >= retry_after;
                if recover {
                    let Some(remote) = relay.as_mut() else { continue; };
                    gate.borrow_and_update();
                    let result = switchy_async::select! {
                        result = remote.start() => result,
                        _ = gate.changed() => Err("upload_invalidated"),
                    };
                    retry_after = Instant::now() + Duration::from_secs(1);
                    if let Ok(mut state) = state.lock()
                        && state.local == "recovering" && state.available() {
                            if result.is_ok() { state.invalidate(); state.local = "running"; state.remote = "starting"; state.error = None; revision = 0; source_paused = false; }
                            else { state.error = result.err(); }
                    }
                }
            }
        }
        if let Ok(state) = state.lock() {
            if let Ok(mut observations) = state.observations.lock() {
                observations.transition(state.local, state.remote);
            }
            indicator.update(state.local, state.remote);
        }
    }
    indicator.remove();
}

#[cfg(test)]
#[path = "turnkey_tests.rs"]
mod turnkey_tests;

#[cfg(test)]
#[path = "recovery_tests.rs"]
mod recovery_tests;

#[cfg(test)]
#[path = "teardown_tests.rs"]
mod teardown_tests;

#[cfg(test)]
#[path = "controller_tests.rs"]
mod lifecycle_tests;

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn source_ownership_refresh_and_bounds() {
        let controller = Controller::new().unwrap();
        let owner = Uuid::new_v4();
        let id = Uuid::new_v4().to_string();
        assert!(!controller.source(owner, &id, true).unwrap().selected);
        assert!(controller.source(Uuid::new_v4(), &id, false).is_err());
        {
            let mut state = controller.state.lock().unwrap();
            state.selected = Some(id.clone());
            state.local = "running";
        }
        let before = controller.source(owner, &id, false).unwrap();
        assert!(before.selected);
        {
            let mut state = controller.state.lock().unwrap();
            state.invalidate();
            state.local = "paused";
        }
        let after = controller.source(owner, &id, false).unwrap();
        assert!(after.refresh > before.refresh);
        assert!(!after.selected);
        assert!(
            controller
                .publish(owner, &id, before.refresh, vec![0; 8 * 1024 * 1024 + 1])
                .is_err()
        );
        assert!(controller.unregister(owner, &id).unwrap());
        assert!(controller.source(owner, &id, false).is_err());
        controller.shutdown().await;
    }
}
