//! The attach presentation port: what a plugin instance an attachment keeps
//! shows and signals on that attachment, in both packaging modes.
//!
//! An attachment keeps one instance of every enabled plugin that contributes
//! to its presentation extension point, for the attachment's lifetime, and
//! offers each activation this port ([`offer`]). Through it the instance
//! publishes its surfaces and layout requests (the port is a
//! [`PresentationOutput`]), tells the host which input its own registry takes
//! ([`PresentationRoutes`]), posts alerts for the attached terminal and
//! publishes presentation facts. Everything crossing it is serializable data:
//! in process the instance calls the host object directly, and inside a
//! dynamic library the same calls are plug-rt queries of the instance scope
//! (`crate::host_ports`), answered while the call opens.
//!
//! The host binds one port per plugin: what crosses it is always that
//! plugin's (its surfaces, layouts and facts), never another's. Facts every
//! presentation of the attachment publishes are retained by the host
//! ([`AttachPresentationFacts`]) and readable by all of them as state on the
//! attachment's event bus ([`PRESENTATION_FACTS_KIND`]).

use std::collections::{BTreeMap, BTreeSet};
use switchy_thread::sync::{Arc, Mutex, RwLock};

use bmux_plugin_runtime::rt::services::{ScopeServices, ServiceOutcome, StreamEvents};
use bmux_plugin_sdk::PluginCommandError;
use bmux_plugin_sdk::definition::ActivationCapabilities;
use bmux_presentation_state::{PresentationFactRegistry, PresentationFactSnapshot};

use crate::attach_presentation::{PresentationOutput, RegistryOutput};
use crate::host_ports::Route;
use crate::layout::{PluginLayoutId, PluginLayoutRequest};
use crate::surface::PluginSurfacePublication;
use crate::{
    AttachAlert, AttachAlerts, AttachBellPolicy, AttachPresentationResources, EventBus,
    ExtensionRect, PluginEventKind, PresentationRoutes,
};

/// The activation service a dynamic plugin's [`AttachPresentationPort`] reaches.
pub const ATTACH_PRESENTATION_SERVICE: &str = "bmux.attach-presentation";

/// The state channel, on an attachment's event bus, holding every
/// presentation fact its kept instances published
/// ([`PresentationFactsState`], as JSON).
pub const PRESENTATION_FACTS_KIND: &str = "bmux.attach/presentation-facts";

/// Every producer's retained presentation facts on one attachment.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PresentationFactsState {
    pub producers: BTreeMap<String, PresentationFactSnapshot>,
}

/// What an attached terminal's alerts follow.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PresentationAlertState {
    /// Which bells reach the terminal.
    pub bell_policy: AttachBellPolicy,
    /// Whether the terminal has focus.
    pub terminal_focused: bool,
}

/// The host side of one plugin's port: every call is that plugin's.
pub trait AttachPresentationHost: Send + Sync {
    /// Apply one change set to the plugin's surfaces.
    ///
    /// # Errors
    /// As [`PresentationOutput::apply_surfaces`].
    fn apply_surfaces(&self, publication: PluginSurfacePublication) -> Result<(), String>;
    /// Whether the plugin still publishes any surface.
    fn has_surfaces(&self) -> bool;
    /// Withdraw every surface the plugin published.
    fn remove_surfaces(&self);
    /// Create or replace one of the plugin's layout requests; the host then
    /// sends the plugin the space it allocates it.
    ///
    /// # Errors
    /// The request is another plugin's, or is refused.
    fn upsert_layout(&self, request: PluginLayoutRequest) -> Result<(), String>;
    /// Withdraw one of the plugin's layout requests.
    fn remove_layout(&self, id: &PluginLayoutId);
    /// The input the plugin's own registry takes now.
    fn routes(&self, routes: PresentationRoutes);
    /// Post an alert for the attached terminal.
    fn post_alert(&self, alert: AttachAlert);
    /// What the attached terminal's alerts follow now.
    fn alert_state(&self) -> PresentationAlertState;
    /// Replace the plugin's presentation facts.
    ///
    /// # Errors
    /// The snapshot is refused (bounds, a conflicting revision).
    fn publish_facts(&self, snapshot: PresentationFactSnapshot) -> Result<(), String>;
    /// Withdraw the plugin's presentation facts.
    fn remove_facts(&self);
}

#[derive(serde::Serialize, serde::Deserialize)]
enum Request {
    ApplySurfaces(PluginSurfacePublication),
    HasSurfaces,
    RemoveSurfaces,
    UpsertLayout(PluginLayoutRequest),
    RemoveLayout(PluginLayoutId),
    Routes(PresentationRoutes),
    PostAlert(AttachAlert),
    AlertState,
    PublishFacts(PresentationFactSnapshot),
    RemoveFacts,
}

#[derive(serde::Serialize, serde::Deserialize)]
enum Answer {
    Done,
    Refused(String),
    Bool(bool),
    Alerts(PresentationAlertState),
}

fn serve(host: &dyn AttachPresentationHost, request: Request) -> Answer {
    let done = |result: Result<(), String>| result.map_or_else(Answer::Refused, |()| Answer::Done);
    match request {
        Request::ApplySurfaces(publication) => done(host.apply_surfaces(publication)),
        Request::HasSurfaces => Answer::Bool(host.has_surfaces()),
        Request::RemoveSurfaces => {
            host.remove_surfaces();
            Answer::Done
        }
        Request::UpsertLayout(request) => done(host.upsert_layout(request)),
        Request::RemoveLayout(id) => {
            host.remove_layout(&id);
            Answer::Done
        }
        Request::Routes(routes) => {
            host.routes(routes);
            Answer::Done
        }
        Request::PostAlert(alert) => {
            host.post_alert(alert);
            Answer::Done
        }
        Request::AlertState => Answer::Alerts(host.alert_state()),
        Request::PublishFacts(snapshot) => done(host.publish_facts(snapshot)),
        Request::RemoveFacts => {
            host.remove_facts();
            Answer::Done
        }
    }
}

struct Offered(Arc<dyn AttachPresentationHost>);

/// Offer `host` to the activation of `capabilities` as its attach
/// presentation port.
///
/// # Errors
/// It was already offered.
pub fn offer(
    capabilities: &ActivationCapabilities,
    host: Arc<dyn AttachPresentationHost>,
) -> Result<(), PluginCommandError> {
    crate::host_ports::offer(
        capabilities,
        ATTACH_PRESENTATION_SERVICE,
        Offered(Arc::clone(&host)),
        Arc::new(Served(host)),
    )
}

/// A kept plugin instance's route to the attachment that keeps it.
#[derive(Clone)]
pub struct AttachPresentationPort(Route<Arc<dyn AttachPresentationHost>>);

impl std::fmt::Debug for AttachPresentationPort {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("AttachPresentationPort")
            .field(&matches!(self.0, Route::Local(_)))
            .finish()
    }
}

impl AttachPresentationPort {
    /// The port the attachment that keeps this activation offered it; `None`
    /// for any other activation (a server's, a command's).
    #[must_use]
    pub fn for_activation(capabilities: &ActivationCapabilities) -> Option<Self> {
        Some(Self(
            match crate::host_ports::take::<Offered>(capabilities, ATTACH_PRESENTATION_SERVICE)? {
                Route::Local(Offered(host)) => Route::Local(host),
                Route::Remote { scope } => Route::Remote { scope },
            },
        ))
    }

    /// A port straight to `host` (a host that keeps a presentation in its
    /// own process image, or a test).
    #[must_use]
    pub fn local(host: Arc<dyn AttachPresentationHost>) -> Self {
        Self(Route::Local(host))
    }

    fn call(&self, request: Request) -> Result<Answer, String> {
        match &self.0 {
            Route::Local(host) => Ok(serve(host.as_ref(), request)),
            Route::Remote { scope } => {
                let bytes = bmux_plugin_sdk::encode_service_message(&request)
                    .map_err(|error| error.to_string())?;
                let answer = crate::host_ports::query(*scope, ATTACH_PRESENTATION_SERVICE, &bytes)
                    .ok_or_else(|| "attach presentation host unavailable".to_owned())?;
                bmux_plugin_sdk::decode_service_message(&answer).map_err(|error| error.to_string())
            }
        }
    }

    fn done(&self, request: Request) -> Result<(), String> {
        match self.call(request)? {
            Answer::Refused(error) => Err(error),
            Answer::Done | Answer::Bool(_) | Answer::Alerts(_) => Ok(()),
        }
    }

    /// Tell the host which input the presentation's own registry takes.
    ///
    /// # Errors
    /// The host is unavailable.
    pub fn routes(&self, routes: PresentationRoutes) -> Result<(), String> {
        self.done(Request::Routes(routes))
    }

    /// Post `alert` for the attached terminal.
    ///
    /// # Errors
    /// The host is unavailable.
    pub fn post_alert(&self, alert: AttachAlert) -> Result<(), String> {
        self.done(Request::PostAlert(alert))
    }

    /// What the attached terminal's alerts follow now.
    ///
    /// # Errors
    /// The host is unavailable.
    pub fn alert_state(&self) -> Result<PresentationAlertState, String> {
        match self.call(Request::AlertState)? {
            Answer::Alerts(state) => Ok(state),
            Answer::Refused(error) => Err(error),
            Answer::Done | Answer::Bool(_) => Err("unexpected alert state answer".to_owned()),
        }
    }

    /// Replace this plugin's presentation facts on the attachment.
    ///
    /// # Errors
    /// The host is unavailable or refused the snapshot.
    pub fn publish_facts(&self, snapshot: PresentationFactSnapshot) -> Result<(), String> {
        self.done(Request::PublishFacts(snapshot))
    }

    /// Withdraw this plugin's presentation facts.
    ///
    /// # Errors
    /// The host is unavailable.
    pub fn remove_facts(&self) -> Result<(), String> {
        self.done(Request::RemoveFacts)
    }
}

/// The port publishes the plugin's own surfaces and layouts: the host knows
/// whose they are, so `owner` names only what the presentation believes.
impl PresentationOutput for AttachPresentationPort {
    fn apply_surfaces(
        &self,
        _owner: &str,
        publication: PluginSurfacePublication,
    ) -> Result<(), String> {
        self.done(Request::ApplySurfaces(publication))
    }

    fn has_surfaces(&self, _owner: &str) -> bool {
        matches!(self.call(Request::HasSurfaces), Ok(Answer::Bool(true)))
    }

    fn remove_surfaces(&self, _owner: &str) {
        let _ = self.done(Request::RemoveSurfaces);
    }

    fn upsert_layout(&self, request: PluginLayoutRequest) -> Result<(), String> {
        self.done(Request::UpsertLayout(request))
    }

    fn remove_layout(&self, id: &PluginLayoutId) {
        let _ = self.done(Request::RemoveLayout(id.clone()));
    }
}

/// The port's plug-rt service for a dynamic instance.
struct Served(Arc<dyn AttachPresentationHost>);

impl ScopeServices for Served {
    fn provides(&self, name: &str) -> bool {
        name == ATTACH_PRESENTATION_SERVICE
    }

    fn open(&self, name: &str, request: Vec<u8>, events: StreamEvents) -> Option<ServiceOutcome> {
        if name != ATTACH_PRESENTATION_SERVICE {
            return None;
        }
        let request = bmux_plugin_sdk::decode_service_message::<Request>(&request).ok()?;
        let answer =
            bmux_plugin_sdk::encode_service_message(&serve(self.0.as_ref(), request)).ok()?;
        Some(crate::host_ports::answer(&events, answer))
    }
}

/// Presentation facts retained for one attachment, readable by its kept
/// instances as [`PRESENTATION_FACTS_KIND`] state on its event bus.
pub struct AttachPresentationFacts {
    /// Validates each producer's snapshot (bounds, revisions).
    registry: PresentationFactRegistry,
    state: Mutex<PresentationFactsState>,
    events: Arc<EventBus>,
}

impl AttachPresentationFacts {
    /// Facts published on `events`.
    ///
    /// # Errors
    /// The state channel cannot be registered.
    pub fn new(events: Arc<EventBus>) -> Result<Self, String> {
        events
            .register_json_state_channel(PluginEventKind::from(PRESENTATION_FACTS_KIND))
            .map_err(|error| error.to_string())?;
        let facts = Self {
            registry: PresentationFactRegistry::new(),
            state: Mutex::default(),
            events,
        };
        facts.announce(&PresentationFactsState::default());
        Ok(facts)
    }

    fn announce(&self, state: &PresentationFactsState) {
        let Ok(value) = serde_json::to_value(state) else {
            return;
        };
        if let Err(error) = self
            .events
            .emit_json(&PluginEventKind::from(PRESENTATION_FACTS_KIND), &value)
        {
            switchy_log::debug!(%error, "presentation facts not announced");
        }
    }

    /// Replace `producer`'s facts.
    ///
    /// # Errors
    /// The snapshot is refused.
    pub fn publish(
        &self,
        producer: &str,
        snapshot: PresentationFactSnapshot,
    ) -> Result<(), String> {
        let outcome = self
            .registry
            .publish(producer, snapshot.clone())
            .map_err(|error| error.to_string())?;
        if outcome != bmux_presentation_state::PresentationFactPublishOutcome::Applied {
            return Ok(());
        }
        let mut state = self.state.lock().map_err(|_| "facts poisoned".to_owned())?;
        state.producers.insert(producer.to_owned(), snapshot);
        self.announce(&state);
        drop(state);
        Ok(())
    }

    /// Withdraw `producer`'s facts.
    pub fn remove(&self, producer: &str) {
        if !self.registry.remove_producer(producer) {
            return;
        }
        if let Ok(mut state) = self.state.lock() {
            state.producers.remove(producer);
            self.announce(&state);
        }
    }
}

/// Keeps a mirror of an attachment's facts ([`PresentationFactsState`]) in a
/// registry of the reader's own.
///
/// Applying a state replaces every producer's snapshot and drops producers
/// it no longer names.
pub fn mirror_facts(
    registry: &PresentationFactRegistry,
    state: &PresentationFactsState,
    held: &mut BTreeSet<String>,
) {
    for (producer, snapshot) in &state.producers {
        if registry.publish(producer, snapshot.clone()).is_err() {
            // A producer that restarted counts its revisions again.
            registry.remove_producer(producer);
            let _ = registry.publish(producer, snapshot.clone());
        }
    }
    for gone in held
        .iter()
        .filter(|producer| !state.producers.contains_key(*producer))
    {
        registry.remove_producer(gone);
    }
    *held = state.producers.keys().cloned().collect();
}

/// Called with the space the host allocates one of a plugin's layouts.
pub type AllocatedLayout = Arc<dyn Fn(PluginLayoutId, ExtensionRect) + Send + Sync>;

/// Called with the input a plugin's own registry takes.
pub type ChangedRoutes = Arc<dyn Fn(PresentationRoutes) + Send + Sync>;

/// The host side of one plugin's port over an attach runtime's registries.
///
/// Surfaces and layouts go to the registries under the plugin's id; each
/// layout's allocations go to `allocated`, and routes to `changed_routes`,
/// for the host to forward. [`Self::withdraw`] (or dropping it) takes
/// everything the plugin published down; the port then refuses what the
/// plugin still sends.
pub struct RegistryPresentationHost {
    plugin_id: String,
    output: RegistryOutput,
    allocations: Arc<crate::layout::AllocationRegistry>,
    input: Arc<crate::AttachPresentationInputRegistry>,
    /// Taken down: later calls change nothing.
    withdrawn: switchy_thread::sync::atomic::AtomicBool,
    alerts: Arc<RwLock<AttachAlerts>>,
    facts: Arc<AttachPresentationFacts>,
    allocated: AllocatedLayout,
    changed_routes: ChangedRoutes,
    layouts: Mutex<BTreeSet<PluginLayoutId>>,
}

impl RegistryPresentationHost {
    /// `plugin_id`'s port onto `resources`.
    #[must_use]
    pub fn new(
        plugin_id: impl Into<String>,
        resources: &AttachPresentationResources,
        alerts: Arc<RwLock<AttachAlerts>>,
        facts: Arc<AttachPresentationFacts>,
        allocated: AllocatedLayout,
        changed_routes: ChangedRoutes,
    ) -> Self {
        Self {
            plugin_id: plugin_id.into(),
            output: RegistryOutput {
                surfaces: Arc::clone(&resources.surfaces),
                layouts: Arc::clone(&resources.layouts),
            },
            allocations: Arc::clone(&resources.allocations),
            input: Arc::clone(&resources.input),
            withdrawn: switchy_thread::sync::atomic::AtomicBool::new(false),
            alerts,
            facts,
            allocated,
            changed_routes,
            layouts: Mutex::default(),
        }
    }

    /// The plugin this port belongs to.
    #[must_use]
    pub fn plugin_id(&self) -> &str {
        &self.plugin_id
    }

    /// Take down everything the plugin published, and stop forwarding it
    /// input.
    pub fn withdraw(&self) {
        self.withdrawn
            .store(true, switchy_thread::sync::atomic::Ordering::Release);
        self.input.withdraw(&self.plugin_id);
        let layouts = self
            .layouts
            .lock()
            .map(|mut layouts| std::mem::take(&mut *layouts))
            .unwrap_or_default();
        for id in layouts {
            self.allocations.remove(&id);
            self.output.remove_layout(&id);
        }
        self.output.layouts.remove_owner(&self.plugin_id);
        self.output.remove_surfaces(&self.plugin_id);
        self.facts.remove(&self.plugin_id);
    }
}

impl Drop for RegistryPresentationHost {
    fn drop(&mut self) {
        self.withdraw();
    }
}

impl RegistryPresentationHost {
    fn live(&self) -> Result<(), String> {
        if self
            .withdrawn
            .load(switchy_thread::sync::atomic::Ordering::Acquire)
        {
            Err(format!(
                "the presentation of '{}' was taken down",
                self.plugin_id
            ))
        } else {
            Ok(())
        }
    }
}

impl AttachPresentationHost for RegistryPresentationHost {
    fn apply_surfaces(&self, publication: PluginSurfacePublication) -> Result<(), String> {
        self.live()?;
        self.output.apply_surfaces(&self.plugin_id, publication)
    }

    fn has_surfaces(&self) -> bool {
        self.output.has_surfaces(&self.plugin_id)
    }

    fn remove_surfaces(&self) {
        self.output.remove_surfaces(&self.plugin_id);
    }

    fn upsert_layout(&self, request: PluginLayoutRequest) -> Result<(), String> {
        if request.id.owner_plugin_id != self.plugin_id {
            return Err(format!(
                "plugin '{}' cannot request layout '{}' of '{}'",
                self.plugin_id, request.id.local_id, request.id.owner_plugin_id
            ));
        }
        self.live()?;
        let id = request.id.clone();
        self.output.upsert_layout(request)?;
        let fresh = self
            .layouts
            .lock()
            .is_ok_and(|mut layouts| layouts.insert(id.clone()));
        if fresh {
            let allocated = Arc::clone(&self.allocated);
            let layout = id.clone();
            self.allocations
                .register(id, Arc::new(move |rect| allocated(layout.clone(), rect)));
        }
        Ok(())
    }

    fn remove_layout(&self, id: &PluginLayoutId) {
        if id.owner_plugin_id != self.plugin_id {
            return;
        }
        if let Ok(mut layouts) = self.layouts.lock() {
            layouts.remove(id);
        }
        self.allocations.remove(id);
        self.output.remove_layout(id);
    }

    fn routes(&self, routes: PresentationRoutes) {
        if self.live().is_ok() {
            (self.changed_routes)(routes);
        }
    }

    fn post_alert(&self, alert: AttachAlert) {
        if let Ok(mut alerts) = self.alerts.write() {
            alerts.post(alert);
        }
    }

    fn alert_state(&self) -> PresentationAlertState {
        self.alerts
            .read()
            .map(|alerts| PresentationAlertState {
                bell_policy: alerts.bell_policy(),
                terminal_focused: alerts.terminal_focused(),
            })
            .unwrap_or_default()
    }

    fn publish_facts(&self, snapshot: PresentationFactSnapshot) -> Result<(), String> {
        self.live()?;
        self.facts.publish(&self.plugin_id, snapshot)
    }

    fn remove_facts(&self) {
        self.facts.remove(&self.plugin_id);
    }
}
