//! The plugin side of a presentation an attachment keeps.
//!
//! An attach host keeps one instance of every enabled plugin that
//! contributes to [`presentation_v1`] for the attachment's lifetime, and
//! offers each activation its attach presentation port
//! ([`bmux_plugin::attach_presentation_port`]). A [`KeptPresentation`] is
//! what such an activation shows with: UIs mount on its
//! [`KeptPresentation::scope`], which publishes through the port and keeps
//! the presentation's own input and allocation registries. Its routes (what
//! those registries take) follow every registration to the host, which
//! forwards matching input as [`presentation_v1`] calls; a plugin answers
//! them by implementing [`PresentationContributor`]. The same code runs
//! bundled and as a dynamic library.
//!
//! What the presentation follows on the attachment (forwarded server state,
//! the attachment's own state, its presentation facts) it reads as JSON
//! state through the activation's host services ([`follow_state`],
//! [`follow_facts`]), never from a live host object.

use std::collections::BTreeSet;
use switchy_thread::sync::Arc;

use bmux_plugin::attach_presentation_port::{
    AttachPresentationHost, AttachPresentationPort, PRESENTATION_FACTS_KIND,
    PresentationFactsState, RegistryPresentationHost, mirror_facts,
};
use bmux_plugin::layout::{AllocationRegistry, PluginLayoutId};
use bmux_plugin::{AttachInputEndpoint, AttachInputResult, AttachPresentationInputRegistry};
use bmux_plugin_sdk::author;
use bmux_plugin_sdk::definition::ActivationCapabilities;
use bmux_presentation_state::PresentationFactRegistry;
use switchy_async::sync::watch;

use crate::attach_input::{InputEndpoint, InputEvent, InputRect, InputResult};
use crate::extension_points::presentation_v1;

/// A presentation one attachment keeps: the port it publishes through and
/// the registries the attachment's input reaches.
pub struct KeptPresentation {
    plugin_id: String,
    port: AttachPresentationPort,
    input: Arc<AttachPresentationInputRegistry>,
    allocations: Arc<AllocationRegistry>,
}

impl std::fmt::Debug for KeptPresentation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("KeptPresentation")
            .field("plugin_id", &self.plugin_id)
            .finish_non_exhaustive()
    }
}

impl KeptPresentation {
    /// The presentation of `plugin_id`'s activation when an attachment keeps
    /// it (its capabilities carry the attach presentation port); `None` for
    /// any other activation.
    #[must_use]
    pub fn for_activation(
        plugin_id: impl Into<String>,
        capabilities: &ActivationCapabilities,
    ) -> Option<Arc<Self>> {
        AttachPresentationPort::for_activation(capabilities).map(|port| Self::new(plugin_id, port))
    }

    /// `plugin_id`'s presentation publishing through `port`. Every change to
    /// its input registrations reaches the host as routes.
    #[must_use]
    pub fn new(plugin_id: impl Into<String>, port: AttachPresentationPort) -> Arc<Self> {
        let presentation = Arc::new(Self {
            plugin_id: plugin_id.into(),
            port,
            input: Arc::new(AttachPresentationInputRegistry::new()),
            allocations: Arc::new(AllocationRegistry::default()),
        });
        let weak = Arc::downgrade(&presentation);
        presentation.input.set_observer(Some(Arc::new(move || {
            if let Some(presentation) = weak.upgrade() {
                presentation.announce_routes();
            }
        })));
        presentation
    }

    fn announce_routes(&self) {
        if let Err(error) = self.port.routes(self.input.routes(&self.plugin_id)) {
            switchy_log::warn!(plugin_id = %self.plugin_id, %error, "presentation routes not sent");
        }
    }

    /// The plugin this presentation belongs to.
    #[must_use]
    pub fn plugin_id(&self) -> &str {
        &self.plugin_id
    }

    /// What UIs mount on: output through the port, input and allocations
    /// from this presentation's own registries.
    #[must_use]
    pub fn scope(&self) -> bmux_plugin::PresentationScope {
        bmux_plugin::PresentationScope {
            output: Arc::new(self.port.clone()),
            input: Arc::clone(&self.input),
            allocations: Arc::clone(&self.allocations),
        }
    }

    /// The attach presentation port (alerts, facts).
    #[must_use]
    pub const fn port(&self) -> &AttachPresentationPort {
        &self.port
    }

    /// The presentation's own input registry.
    #[must_use]
    pub const fn input(&self) -> &Arc<AttachPresentationInputRegistry> {
        &self.input
    }

    /// The presentation's own allocation registry.
    #[must_use]
    pub const fn allocations(&self) -> &Arc<AllocationRegistry> {
        &self.allocations
    }
}

impl Drop for KeptPresentation {
    fn drop(&mut self) {
        self.input.set_observer(None);
    }
}

/// What the activation an attachment keeps runs: its presentation and what
/// the plugin installed on it, until [`Self::clear`] drops both.
pub struct KeptSlot<T> {
    kept: switchy_thread::sync::Mutex<Option<(Arc<KeptPresentation>, T)>>,
}

impl<T> Default for KeptSlot<T> {
    fn default() -> Self {
        Self {
            kept: switchy_thread::sync::Mutex::new(None),
        }
    }
}

impl<T> KeptSlot<T> {
    /// Keep `installed`, running on `presentation`.
    pub fn set(&self, presentation: Arc<KeptPresentation>, installed: T) {
        let previous = self
            .kept
            .lock()
            .map(|mut kept| kept.replace((presentation, installed)));
        drop(previous);
    }

    /// The kept presentation, if any.
    #[must_use]
    pub fn presentation(&self) -> Option<Arc<KeptPresentation>> {
        self.kept.lock().ok().and_then(|kept| {
            kept.as_ref()
                .map(|(presentation, _)| Arc::clone(presentation))
        })
    }

    /// Read what was installed.
    pub fn with<R>(&self, read: impl FnOnce(&T) -> R) -> Option<R> {
        self.kept
            .lock()
            .ok()
            .and_then(|kept| kept.as_ref().map(|(_, installed)| read(installed)))
    }

    /// Drop what was installed and the presentation (the activation ended).
    pub fn clear(&self) {
        let previous = self.kept.lock().map(|mut kept| kept.take());
        drop(previous);
    }
}

/// A plugin whose activation an attachment may keep: it answers
/// [`presentation_v1`] with the presentation of its current activation.
///
/// Contribute to the point in the plugin's BPDL package
/// (`contribute attach_input.presentation@1 { order: .. }`) and declare
/// `extend::<presentation_v1::Point>()`; the behavior comes with this trait.
pub trait PresentationContributor: Send + Sync + 'static {
    /// The presentation of the activation an attachment keeps, if any.
    fn kept_presentation(&self) -> Option<Arc<KeptPresentation>>;
}

fn presentation_of(
    contributor: &impl PresentationContributor,
) -> author::Result<Arc<KeptPresentation>> {
    contributor
        .kept_presentation()
        .ok_or_else(|| author::Error::unavailable("no attachment keeps this presentation"))
}

// The behaviors are async by signature; acknowledgements and allocations are
// synchronous registry notifications.
#[allow(clippy::unused_async_trait_impl)]
impl<P: PresentationContributor> presentation_v1::Behavior for P {
    async fn input(
        &self,
        _cx: &author::Call,
        endpoint: InputEndpoint,
        event: InputEvent,
    ) -> author::Result<Option<InputResult>> {
        let presentation = presentation_of(self)?;
        Ok(presentation
            .input
            .invoke(&endpoint.into(), &event.into())
            .await
            .map(Into::into))
    }

    async fn shortcut(
        &self,
        _cx: &author::Call,
        event: InputEvent,
    ) -> author::Result<Option<InputResult>> {
        let presentation = presentation_of(self)?;
        Ok(presentation
            .input
            .shortcut(&event.into())
            .await
            .map(Into::into))
    }

    async fn paste(
        &self,
        _cx: &author::Call,
        endpoint: InputEndpoint,
        hook: String,
        text: String,
    ) -> author::Result<Option<InputResult>> {
        let presentation = presentation_of(self)?;
        Ok(presentation
            .input
            .paste(&endpoint.into(), &hook, &text)
            .await
            .map(Into::into))
    }

    async fn focus_changed(
        &self,
        _cx: &author::Call,
        endpoint: InputEndpoint,
        hook: String,
        focused: bool,
    ) -> author::Result<bool> {
        let presentation = presentation_of(self)?;
        Ok(presentation
            .input
            .notify_focus_changed(&endpoint.into(), &hook, focused)
            .await)
    }

    async fn focus_lost(
        &self,
        _cx: &author::Call,
        endpoint: InputEndpoint,
        hook: String,
    ) -> author::Result<bool> {
        let presentation = presentation_of(self)?;
        Ok(presentation
            .input
            .notify_focus_lost(&endpoint.into(), &hook)
            .await)
    }

    async fn committed(
        &self,
        _cx: &author::Call,
        endpoint: InputEndpoint,
        revision: u64,
    ) -> author::Result<()> {
        let presentation = presentation_of(self)?;
        let endpoint: AttachInputEndpoint = endpoint.into();
        presentation.input.committed(&endpoint, revision);
        Ok(())
    }

    async fn response(
        &self,
        _cx: &author::Call,
        endpoint: InputEndpoint,
        payload: Vec<u8>,
    ) -> author::Result<Option<InputResult>> {
        let presentation = presentation_of(self)?;
        Ok(presentation
            .input
            .response(&endpoint.into(), &payload)
            .await
            .map(Into::into))
    }

    async fn run_command(
        &self,
        _cx: &author::Call,
        name: String,
        arguments: Vec<String>,
    ) -> author::Result<Option<InputResult>> {
        let presentation = presentation_of(self)?;
        let result: Option<AttachInputResult> = presentation
            .input
            .command(&presentation.plugin_id, &name, &arguments)
            .await;
        Ok(result.map(Into::into))
    }

    async fn allocated(
        &self,
        _cx: &author::Call,
        layout: String,
        rect: InputRect,
    ) -> author::Result<()> {
        let presentation = presentation_of(self)?;
        presentation.allocations.notify(
            &PluginLayoutId::new(presentation.plugin_id.clone(), layout),
            rect.into(),
        );
        Ok(())
    }
}

/// Where a kept presentation reads state: its activation's host services
/// ([`bmux_plugin_sdk::PluginHostServices`]), or an in-process bus
/// ([`BusSource`]).
pub trait StateSource {
    /// Subscribe to the serialized form of one state channel.
    ///
    /// # Errors
    /// The channel is not registered, or cannot be observed.
    fn subscribe_state(&self, kind: &str)
    -> Result<bmux_plugin_sdk::HostEventSubscription, String>;
    /// Register a JSON state channel, owned like the subscription.
    ///
    /// # Errors
    /// The host refused the channel.
    fn register_state(&self, kind: &str) -> Result<(), String>;
}

impl StateSource for bmux_plugin_sdk::PluginHostServices {
    fn subscribe_state(
        &self,
        kind: &str,
    ) -> Result<bmux_plugin_sdk::HostEventSubscription, String> {
        self.subscribe_event(kind, true)
            .map_err(|error| error.to_string())
    }

    fn register_state(&self, kind: &str) -> Result<(), String> {
        self.register_event_channel(kind, true)
            .map_err(|error| error.to_string())
    }
}

/// State read straight from an in-process event bus.
#[derive(Clone)]
pub struct BusSource(pub Arc<bmux_plugin::EventBus>);

impl StateSource for BusSource {
    fn subscribe_state(
        &self,
        kind: &str,
    ) -> Result<bmux_plugin_sdk::HostEventSubscription, String> {
        bmux_plugin::subscribe_event_payloads(&self.0, kind, true)
            .map_err(|error| error.to_string())
    }

    fn register_state(&self, kind: &str) -> Result<(), String> {
        self.0
            .register_json_state_channel(bmux_plugin::PluginEventKind::from(kind.to_owned()))
            .map_err(|error| error.to_string())
    }
}

/// Follow state channel `kind` as `T`, starting from `initial` until its
/// first value. A channel nobody registered yet (one the server forwards
/// before anything subscribes) is registered as JSON state. A value that
/// does not decode as `T` is skipped. The receiver ends when the
/// subscription does (the activation was released).
///
/// # Errors
/// The channel can be neither observed nor registered.
pub fn follow_state<T>(
    source: &impl StateSource,
    kind: &str,
    initial: T,
) -> Result<watch::Receiver<Arc<T>>, String>
where
    T: serde::de::DeserializeOwned + Send + Sync + 'static,
{
    let mut subscription = if let Ok(subscription) = source.subscribe_state(kind) {
        subscription
    } else {
        source.register_state(kind)?;
        source.subscribe_state(kind)?
    };
    let (sender, receiver) = watch::channel(Arc::new(initial));
    let kind = kind.to_owned();
    drop(bmux_plugin_sdk::rt::spawn_named(
        "presentation-follow-state",
        async move {
            loop {
                let payload = switchy_async::select! {
                    payload = subscription.next() => payload,
                    () = sender.closed() => None,
                };
                let Some(payload) = payload else {
                    return;
                };
                if payload.as_slice() == b"null" {
                    continue;
                }
                match serde_json::from_slice::<T>(&payload) {
                    Ok(value) => {
                        if sender.send(Arc::new(value)).is_err() {
                            return;
                        }
                    }
                    Err(error) => {
                        switchy_log::debug!(kind = %kind, %error, "state value skipped");
                    }
                }
            }
        },
    ));
    Ok(receiver)
}

/// The attachment's presentation facts, mirrored into a registry of the
/// caller's own that follows every change.
///
/// # Errors
/// The facts channel cannot be followed.
pub fn follow_facts(source: &impl StateSource) -> Result<Arc<PresentationFactRegistry>, String> {
    let mut states = follow_state(
        source,
        PRESENTATION_FACTS_KIND,
        PresentationFactsState::default(),
    )?;
    let registry = Arc::new(PresentationFactRegistry::new());
    let mirror = Arc::downgrade(&registry);
    let mut held = BTreeSet::new();
    mirror_facts(&registry, &states.borrow_and_update(), &mut held);
    drop(bmux_plugin_sdk::rt::spawn_named(
        "presentation-follow-facts",
        async move {
            while states.changed().await.is_ok() {
                let Some(registry) = mirror.upgrade() else {
                    return;
                };
                let state = states.borrow_and_update().clone();
                mirror_facts(&registry, &state, &mut held);
            }
        },
    ));
    Ok(registry)
}

/// A presentation kept in the host's own process image: it publishes
/// straight to `resources` through a [`RegistryPresentationHost`], and the
/// host registry's input reaches its own registry directly instead of
/// through the extension point (a host that runs the plugin itself, or a
/// test standing in for an attachment).
///
/// Dropping the returned host takes down what the presentation published.
#[must_use]
pub fn in_process(
    plugin_id: &str,
    resources: &bmux_plugin::AttachPresentationResources,
    alerts: Arc<switchy_thread::sync::RwLock<bmux_plugin::AttachAlerts>>,
    facts: Arc<bmux_plugin::attach_presentation_port::AttachPresentationFacts>,
) -> (Arc<KeptPresentation>, Arc<RegistryPresentationHost>) {
    let kept = Arc::new(std::sync::OnceLock::<
        switchy_thread::sync::Weak<KeptPresentation>,
    >::new());
    let host = Arc::new(RegistryPresentationHost::new(
        plugin_id,
        resources,
        alerts,
        facts,
        {
            let kept = Arc::clone(&kept);
            Arc::new(move |layout, rect| {
                if let Some(presentation) = kept.get().and_then(switchy_thread::sync::Weak::upgrade)
                {
                    presentation.allocations.notify(&layout, rect);
                }
            })
        },
        {
            let kept = Arc::clone(&kept);
            let input = Arc::downgrade(&resources.input);
            let owner = plugin_id.to_owned();
            Arc::new(move |routes| {
                let (Some(input), Some(presentation)) = (
                    input.upgrade(),
                    kept.get().and_then(switchy_thread::sync::Weak::upgrade),
                ) else {
                    return;
                };
                input.forward(
                    owner.clone(),
                    0,
                    routes,
                    Arc::new(Direct(Arc::downgrade(&presentation))),
                );
            })
        },
    ));
    let presentation = KeptPresentation::new(
        plugin_id,
        AttachPresentationPort::local(Arc::clone(&host) as Arc<dyn AttachPresentationHost>),
    );
    let _ = kept.set(Arc::downgrade(&presentation));
    (presentation, host)
}

/// Input forwarded to a presentation in the same process image.
struct Direct(switchy_thread::sync::Weak<KeptPresentation>);

impl Direct {
    fn with<T: Send + 'static>(
        &self,
        work: impl FnOnce(Arc<KeptPresentation>) -> bmux_plugin::PresentationFuture<T>,
        absent: T,
    ) -> bmux_plugin::PresentationFuture<T> {
        match self.0.upgrade() {
            Some(presentation) => work(presentation),
            None => Box::pin(std::future::ready(absent)),
        }
    }
}

impl bmux_plugin::PresentationInputForwarder for Direct {
    fn input(
        &self,
        endpoint: AttachInputEndpoint,
        event: bmux_plugin::AttachInputEvent,
    ) -> bmux_plugin::PresentationFuture<Option<AttachInputResult>> {
        self.with(
            |presentation| {
                Box::pin(async move { presentation.input.invoke(&endpoint, &event).await })
            },
            None,
        )
    }

    fn shortcut(
        &self,
        event: bmux_plugin::AttachInputEvent,
    ) -> bmux_plugin::PresentationFuture<Option<AttachInputResult>> {
        self.with(
            |presentation| Box::pin(async move { presentation.input.shortcut(&event).await }),
            None,
        )
    }

    fn paste(
        &self,
        endpoint: AttachInputEndpoint,
        hook: String,
        text: String,
    ) -> bmux_plugin::PresentationFuture<Option<AttachInputResult>> {
        self.with(
            |presentation| {
                Box::pin(async move { presentation.input.paste(&endpoint, &hook, &text).await })
            },
            None,
        )
    }

    fn focus_changed(
        &self,
        endpoint: AttachInputEndpoint,
        hook: String,
        focused: bool,
    ) -> bmux_plugin::PresentationFuture<bool> {
        self.with(
            |presentation| {
                Box::pin(async move {
                    presentation
                        .input
                        .notify_focus_changed(&endpoint, &hook, focused)
                        .await
                })
            },
            false,
        )
    }

    fn focus_lost(
        &self,
        endpoint: AttachInputEndpoint,
        hook: String,
    ) -> bmux_plugin::PresentationFuture<bool> {
        self.with(
            |presentation| {
                Box::pin(
                    async move { presentation.input.notify_focus_lost(&endpoint, &hook).await },
                )
            },
            false,
        )
    }

    fn committed(&self, endpoint: AttachInputEndpoint, revision: u64) {
        if let Some(presentation) = self.0.upgrade() {
            presentation.input.committed(&endpoint, revision);
        }
    }

    fn response(
        &self,
        endpoint: AttachInputEndpoint,
        payload: Vec<u8>,
    ) -> bmux_plugin::PresentationFuture<Option<AttachInputResult>> {
        self.with(
            |presentation| {
                Box::pin(async move { presentation.input.response(&endpoint, &payload).await })
            },
            None,
        )
    }

    fn command(
        &self,
        name: String,
        arguments: Vec<String>,
    ) -> bmux_plugin::PresentationFuture<Option<AttachInputResult>> {
        self.with(
            |presentation| {
                Box::pin(async move {
                    presentation
                        .input
                        .command(&presentation.plugin_id, &name, &arguments)
                        .await
                })
            },
            None,
        )
    }
}
