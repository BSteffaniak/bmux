//! Generic process-local handlers for attach presentation input endpoints.

use crate::{AttachInputEndpoint, AttachInputEvent, AttachInputResult};
use std::collections::BTreeMap;
use switchy_thread::sync::{Arc, RwLock};

pub type AttachPresentationInputHandler =
    Arc<dyn Fn(&AttachInputEvent) -> Option<AttachInputResult> + Send + Sync>;

/// Explicit opt-in lifecycle callback for process-local retained controls.
///
/// The argument is the owner-scoped hook identity losing focus. The return
/// value indicates that retained presentation changed. No input is synthesized.
pub type AttachPresentationFocusLostHandler = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// Opt-in observer of a retained control's keyboard focus.
///
/// Called with the owner-scoped hook identity and `true` when it gains focus,
/// `false` when it loses it, however that happened (a click, hovering with
/// focus-on-hover, the keyboard, or the control going away).
///
/// Unlike [`AttachPresentationFocusLostHandler`], observing focus changes
/// nothing about input: a click elsewhere still reaches its target. The
/// return value indicates that retained presentation changed.
pub type AttachPresentationFocusChangedHandler = Arc<dyn Fn(&str, bool) -> bool + Send + Sync>;

pub type AttachPresentationPasteHandler =
    Arc<dyn Fn(&str, &str) -> AttachInputResult + Send + Sync>;

/// Opt-in notification for a successfully flushed retained surface revision.
pub type AttachPresentationCommittedHandler = Arc<dyn Fn(u64) + Send + Sync>;

pub type AttachPresentationResponseHandler = Arc<dyn Fn(&[u8]) -> AttachInputResult + Send + Sync>;

/// A plugin command answered by one runtime's presentation instead of a plugin
/// instance. It receives the command's arguments and reports like an input hook.
pub type AttachPresentationCommandHandler =
    Arc<dyn Fn(&[String]) -> AttachInputResult + Send + Sync>;

/// Identity of a presentation command: the plugin that declares it and its name.
type PresentationCommandKey = (String, String);

/// Outcome of dispatch to a process-local presentation input endpoint.
///
/// Only `Unregistered` indicates that no local handler owns the endpoint.
/// `Unhandled` is a local decline, not permission to retry through a remote
/// service. A `Handled` result need not consume the event (for example, a
/// handler may only update presentation).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachPresentationInputDispatch {
    Unregistered,
    Unhandled,
    Handled(AttachInputResult),
}

impl AttachPresentationInputDispatch {
    #[must_use]
    pub const fn is_registered(&self) -> bool {
        !matches!(self, Self::Unregistered)
    }

    /// Discard registration information for callers that do not route input.
    #[must_use]
    pub fn into_result(self) -> Option<AttachInputResult> {
        match self {
            Self::Handled(result) => Some(result),
            Self::Unregistered | Self::Unhandled => None,
        }
    }
}

/// An answer from a presentation whose input runs somewhere else (a plugin
/// instance's own image), delivered asynchronously.
pub type PresentationFuture<T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'static>>;

/// Delivers input to a presentation whose handlers this registry does not
/// hold: the host forwards each call and awaits its answer.
///
/// What it takes is described by the [`PresentationRoutes`] it is forwarded
/// with.
pub trait PresentationInputForwarder: Send + Sync {
    /// Input addressed to one of its endpoints.
    fn input(
        &self,
        endpoint: AttachInputEndpoint,
        event: AttachInputEvent,
    ) -> PresentationFuture<Option<AttachInputResult>>;
    /// A shortcut nothing focused took.
    fn shortcut(&self, event: AttachInputEvent) -> PresentationFuture<Option<AttachInputResult>>;
    /// Text pasted into one of its focused controls.
    fn paste(
        &self,
        endpoint: AttachInputEndpoint,
        hook: String,
        text: String,
    ) -> PresentationFuture<Option<AttachInputResult>>;
    /// One of its controls gained or lost focus; whether it changed what it shows.
    fn focus_changed(
        &self,
        endpoint: AttachInputEndpoint,
        hook: String,
        focused: bool,
    ) -> PresentationFuture<bool>;
    /// One of its controls lost focus; whether it changed what it shows.
    fn focus_lost(&self, endpoint: AttachInputEndpoint, hook: String) -> PresentationFuture<bool>;
    /// A surface revision it published reached the terminal. Not awaited.
    fn committed(&self, endpoint: AttachInputEndpoint, revision: u64);
    /// The answer to a service it asked the host to invoke.
    fn response(
        &self,
        endpoint: AttachInputEndpoint,
        payload: Vec<u8>,
    ) -> PresentationFuture<Option<AttachInputResult>>;
    /// One of its presentation commands.
    fn command(
        &self,
        name: String,
        arguments: Vec<String>,
    ) -> PresentationFuture<Option<AttachInputResult>>;
}

/// What one endpoint of a presentation takes.
#[allow(clippy::struct_excessive_bools)] // One independent flag per kind of input.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PresentationEndpointRoutes {
    pub endpoint: AttachInputEndpoint,
    pub input: bool,
    pub shortcut: bool,
    pub paste: bool,
    pub focus_changed: bool,
    pub focus_lost: bool,
    pub committed: bool,
    pub response: bool,
}

/// Everything one presentation's registrations take: its endpoints, and the
/// presentation commands it answers (by name, under its plugin's id).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PresentationRoutes {
    pub endpoints: Vec<PresentationEndpointRoutes>,
    pub commands: Vec<String>,
}

impl PresentationRoutes {
    fn takes(
        &self,
        endpoint: &AttachInputEndpoint,
        kind: fn(&PresentationEndpointRoutes) -> bool,
    ) -> bool {
        self.endpoints
            .iter()
            .any(|routes| routes.endpoint == *endpoint && kind(routes))
    }
}

/// A presentation whose input is forwarded.
#[derive(Clone)]
struct Forwarded {
    /// Where it is offered shortcuts, lowest first.
    order: i64,
    routes: PresentationRoutes,
    forwarder: Arc<dyn PresentationInputForwarder>,
}

/// Called whenever the registry's own registrations change.
pub type AttachPresentationInputObserver = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
pub struct AttachPresentationInputRegistry {
    shortcuts: RwLock<BTreeMap<AttachInputEndpoint, AttachPresentationInputHandler>>,
    responses: RwLock<BTreeMap<AttachInputEndpoint, AttachPresentationResponseHandler>>,
    committed: RwLock<BTreeMap<AttachInputEndpoint, AttachPresentationCommittedHandler>>,
    paste: RwLock<BTreeMap<AttachInputEndpoint, AttachPresentationPasteHandler>>,
    handlers: RwLock<BTreeMap<AttachInputEndpoint, AttachPresentationInputHandler>>,
    focus_lost: RwLock<BTreeMap<AttachInputEndpoint, AttachPresentationFocusLostHandler>>,
    focus_changed: RwLock<BTreeMap<AttachInputEndpoint, AttachPresentationFocusChangedHandler>>,
    commands: RwLock<BTreeMap<PresentationCommandKey, AttachPresentationCommandHandler>>,
    /// Presentations whose input is forwarded, by owning plugin id.
    forwarded: RwLock<BTreeMap<String, Forwarded>>,
    observer: RwLock<Option<AttachPresentationInputObserver>>,
}

fn insert<K: Ord, V>(map: &RwLock<BTreeMap<K, V>>, key: K, value: V) {
    if let Ok(mut map) = map.write() {
        map.insert(key, value);
    }
}

fn lookup<K: Ord, V: Clone>(map: &RwLock<BTreeMap<K, V>>, key: &K) -> Option<V> {
    map.read()
        .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner)
        .get(key)
        .cloned()
}

impl AttachPresentationInputRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Call `observer` whenever this registry's own registrations change
    /// (a presentation that forwards them elsewhere follows its routes).
    pub fn set_observer(&self, observer: Option<AttachPresentationInputObserver>) {
        if let Ok(mut slot) = self.observer.write() {
            *slot = observer;
        }
    }

    fn changed(&self) {
        let observer = self.observer.read().ok().and_then(|slot| slot.clone());
        if let Some(observer) = observer {
            observer();
        }
    }

    /// Forward the input `routes` describe to `forwarder`, on behalf of
    /// `owner`'s presentation, until [`Self::withdraw`]. Handlers registered
    /// here directly take precedence for the same endpoint; forwarded
    /// presentations are offered shortcuts by `order`, lowest first.
    pub fn forward(
        &self,
        owner: impl Into<String>,
        order: i64,
        routes: PresentationRoutes,
        forwarder: Arc<dyn PresentationInputForwarder>,
    ) {
        insert(
            &self.forwarded,
            owner.into(),
            Forwarded {
                order,
                routes,
                forwarder,
            },
        );
    }

    /// Stop forwarding `owner`'s input.
    pub fn withdraw(&self, owner: &str) {
        if let Ok(mut forwarded) = self.forwarded.write() {
            forwarded.remove(owner);
        }
    }

    fn forwarded_for(
        &self,
        endpoint: &AttachInputEndpoint,
        kind: fn(&PresentationEndpointRoutes) -> bool,
    ) -> Option<Arc<dyn PresentationInputForwarder>> {
        self.forwarded
            .read()
            .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner)
            .values()
            .find(|forwarded| forwarded.routes.takes(endpoint, kind))
            .map(|forwarded| Arc::clone(&forwarded.forwarder))
    }

    /// What this registry's own registrations take, with the presentation
    /// commands registered under `owner`.
    #[must_use]
    pub fn routes(&self, owner: &str) -> PresentationRoutes {
        fn keys<V>(map: &RwLock<BTreeMap<AttachInputEndpoint, V>>) -> Vec<AttachInputEndpoint> {
            map.read()
                .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner)
                .keys()
                .cloned()
                .collect()
        }
        let input = keys(&self.handlers);
        let shortcut = keys(&self.shortcuts);
        let paste = keys(&self.paste);
        let focus_changed = keys(&self.focus_changed);
        let focus_lost = keys(&self.focus_lost);
        let committed = keys(&self.committed);
        let response = keys(&self.responses);
        let endpoints = [
            &input,
            &shortcut,
            &paste,
            &focus_changed,
            &focus_lost,
            &committed,
            &response,
        ]
        .into_iter()
        .flatten()
        .cloned()
        .collect::<std::collections::BTreeSet<_>>();
        PresentationRoutes {
            endpoints: endpoints
                .into_iter()
                .map(|endpoint| PresentationEndpointRoutes {
                    input: input.contains(&endpoint),
                    shortcut: shortcut.contains(&endpoint),
                    paste: paste.contains(&endpoint),
                    focus_changed: focus_changed.contains(&endpoint),
                    focus_lost: focus_lost.contains(&endpoint),
                    committed: committed.contains(&endpoint),
                    response: response.contains(&endpoint),
                    endpoint,
                })
                .collect(),
            commands: self
                .commands
                .read()
                .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner)
                .keys()
                .filter(|(plugin_id, _)| plugin_id == owner)
                .map(|(_, name)| name.clone())
                .collect(),
        }
    }

    pub fn register_shortcut(
        &self,
        endpoint: AttachInputEndpoint,
        handler: AttachPresentationInputHandler,
    ) {
        insert(&self.shortcuts, endpoint, handler);
        self.changed();
    }

    /// Offer a shortcut nothing focused took to each presentation that takes
    /// shortcuts; the first that consumes it wins.
    #[allow(clippy::needless_collect)] // Release registry lock before invoking callbacks that may unregister themselves.
    pub async fn shortcut(&self, event: &AttachInputEvent) -> Option<AttachInputResult> {
        // Release the registry lock before invoking plugin code.
        let handlers = self
            .shortcuts
            .read()
            .ok()?
            .values()
            .cloned()
            .collect::<Vec<_>>();
        if let Some(result) = handlers
            .into_iter()
            .find_map(|handler| handler(event).filter(|result| result.consumed))
        {
            return Some(result);
        }
        let mut forwarders = self
            .forwarded
            .read()
            .ok()?
            .iter()
            .filter(|(_, forwarded)| {
                forwarded
                    .routes
                    .endpoints
                    .iter()
                    .any(|routes| routes.shortcut)
            })
            .map(|(owner, forwarded)| {
                (
                    forwarded.order,
                    owner.clone(),
                    Arc::clone(&forwarded.forwarder),
                )
            })
            .collect::<Vec<_>>();
        forwarders.sort_by(|left, right| (left.0, &left.1).cmp(&(right.0, &right.1)));
        let forwarders = forwarders
            .into_iter()
            .map(|(_, _, forwarder)| forwarder)
            .collect::<Vec<_>>();
        for forwarder in forwarders {
            if let Some(result) = forwarder
                .shortcut(event.clone())
                .await
                .filter(|result| result.consumed)
            {
                return Some(result);
            }
        }
        None
    }

    pub fn register_response(
        &self,
        endpoint: AttachInputEndpoint,
        handler: AttachPresentationResponseHandler,
    ) {
        insert(&self.responses, endpoint, handler);
        self.changed();
    }

    pub async fn response(
        &self,
        endpoint: &AttachInputEndpoint,
        payload: &[u8],
    ) -> Option<AttachInputResult> {
        if let Some(handler) = lookup(&self.responses, endpoint) {
            return Some(handler(payload));
        }
        let forwarder = self.forwarded_for(endpoint, |routes| routes.response)?;
        forwarder.response(endpoint.clone(), payload.to_vec()).await
    }

    pub fn register(&self, endpoint: AttachInputEndpoint, handler: AttachPresentationInputHandler) {
        insert(&self.handlers, endpoint, handler);
        self.changed();
    }

    /// Dispatch without confusing an absent handler with a decline.
    pub async fn dispatch(
        &self,
        endpoint: &AttachInputEndpoint,
        event: &AttachInputEvent,
    ) -> AttachPresentationInputDispatch {
        // A poisoned lock does not establish absence. Recover the registered
        // handler, and release the registry lock before invoking plugin code.
        if let Some(handler) = lookup(&self.handlers, endpoint) {
            return handler(event).map_or(
                AttachPresentationInputDispatch::Unhandled,
                AttachPresentationInputDispatch::Handled,
            );
        }
        let Some(forwarder) = self.forwarded_for(endpoint, |routes| routes.input) else {
            return AttachPresentationInputDispatch::Unregistered;
        };
        forwarder
            .input(endpoint.clone(), event.clone())
            .await
            .map_or(
                AttachPresentationInputDispatch::Unhandled,
                AttachPresentationInputDispatch::Handled,
            )
    }

    /// Invoke, discarding registration information.
    ///
    /// Routing callers should use [`Self::dispatch`] instead.
    pub async fn invoke(
        &self,
        endpoint: &AttachInputEndpoint,
        event: &AttachInputEvent,
    ) -> Option<AttachInputResult> {
        self.dispatch(endpoint, event).await.into_result()
    }

    pub fn register_focus_changed(
        &self,
        endpoint: AttachInputEndpoint,
        handler: AttachPresentationFocusChangedHandler,
    ) {
        insert(&self.focus_changed, endpoint, handler);
        self.changed();
    }

    /// Tell `endpoint`'s observer that `hook_id` gained (`true`) or lost
    /// focus. Returns whether its presentation changed.
    pub async fn notify_focus_changed(
        &self,
        endpoint: &AttachInputEndpoint,
        hook_id: &str,
        focused: bool,
    ) -> bool {
        if let Some(handler) = lookup(&self.focus_changed, endpoint) {
            return handler(hook_id, focused);
        }
        match self.forwarded_for(endpoint, |routes| routes.focus_changed) {
            Some(forwarder) => {
                forwarder
                    .focus_changed(endpoint.clone(), hook_id.to_owned(), focused)
                    .await
            }
            None => false,
        }
    }

    pub fn register_focus_lost(
        &self,
        endpoint: AttachInputEndpoint,
        handler: AttachPresentationFocusLostHandler,
    ) {
        insert(&self.focus_lost, endpoint, handler);
        self.changed();
    }

    #[must_use]
    pub fn observes_focus_loss(&self, endpoint: &AttachInputEndpoint) -> bool {
        self.focus_lost
            .read()
            .is_ok_and(|handlers| handlers.contains_key(endpoint))
            || self
                .forwarded_for(endpoint, |routes| routes.focus_lost)
                .is_some()
    }

    /// Tell `endpoint`'s observer that `hook_id` lost focus: whether its
    /// presentation changed. The notification is made now, in order with
    /// other input; a forwarded presentation's answer may come later (a
    /// caller that cannot wait drops the future, and the presentation's
    /// republication shows what changed).
    pub fn notify_focus_lost(
        &self,
        endpoint: &AttachInputEndpoint,
        hook_id: &str,
    ) -> PresentationFuture<bool> {
        if let Some(handler) = lookup(&self.focus_lost, endpoint) {
            return Box::pin(std::future::ready(handler(hook_id)));
        }
        match self.forwarded_for(endpoint, |routes| routes.focus_lost) {
            Some(forwarder) => forwarder.focus_lost(endpoint.clone(), hook_id.to_owned()),
            None => Box::pin(std::future::ready(false)),
        }
    }

    pub fn register_paste(
        &self,
        endpoint: AttachInputEndpoint,
        handler: AttachPresentationPasteHandler,
    ) {
        insert(&self.paste, endpoint, handler);
        self.changed();
    }

    pub async fn paste(
        &self,
        endpoint: &AttachInputEndpoint,
        hook: &str,
        text: &str,
    ) -> Option<AttachInputResult> {
        if let Some(handler) = lookup(&self.paste, endpoint) {
            return Some(handler(hook, text));
        }
        let forwarder = self.forwarded_for(endpoint, |routes| routes.paste)?;
        forwarder
            .paste(endpoint.clone(), hook.to_owned(), text.to_owned())
            .await
    }

    pub fn register_committed(
        &self,
        endpoint: AttachInputEndpoint,
        handler: AttachPresentationCommittedHandler,
    ) {
        insert(&self.committed, endpoint, handler);
        self.changed();
    }

    /// Tell `endpoint` its surface `revision` reached the terminal. A
    /// forwarded presentation is told without waiting for it.
    pub fn committed(&self, endpoint: &AttachInputEndpoint, revision: u64) {
        if let Some(handler) = lookup(&self.committed, endpoint) {
            handler(revision);
        } else if let Some(forwarder) = self.forwarded_for(endpoint, |routes| routes.committed) {
            forwarder.committed(endpoint.clone(), revision);
        }
    }

    /// Answer `plugin_id`'s `command_name` in this runtime's presentation.
    ///
    /// The runtime offers a registered command here before running it on a
    /// plugin instance, so state that only the presentation holds (such as
    /// what this one client shows) can be changed by a keybinding.
    pub fn register_command(
        &self,
        plugin_id: impl Into<String>,
        command_name: impl Into<String>,
        handler: AttachPresentationCommandHandler,
    ) {
        insert(
            &self.commands,
            (plugin_id.into(), command_name.into()),
            handler,
        );
        self.changed();
    }

    /// Run a presentation command. `None` means no presentation in this
    /// runtime answers it, so the caller runs it on a plugin instance.
    pub async fn command(
        &self,
        plugin_id: &str,
        command_name: &str,
        arguments: &[String],
    ) -> Option<AttachInputResult> {
        // Release the registry lock before invoking plugin code.
        if let Some(handler) = lookup(
            &self.commands,
            &(plugin_id.to_string(), command_name.to_string()),
        ) {
            return Some(handler(arguments));
        }
        let forwarder = self
            .forwarded
            .read()
            .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner)
            .get(plugin_id)
            .filter(|forwarded| {
                forwarded
                    .routes
                    .commands
                    .iter()
                    .any(|name| name == command_name)
            })
            .map(|forwarded| Arc::clone(&forwarded.forwarder))?;
        forwarder
            .command(command_name.to_owned(), arguments.to_vec())
            .await
    }

    /// Remove every presentation command `plugin_id` registered.
    pub fn remove_commands(&self, plugin_id: &str) {
        if let Ok(mut handlers) = self.commands.write() {
            handlers.retain(|(owner, _), _| owner != plugin_id);
        }
        self.changed();
    }

    pub fn remove(&self, endpoint: &AttachInputEndpoint) {
        fn take<V>(map: &RwLock<BTreeMap<AttachInputEndpoint, V>>, endpoint: &AttachInputEndpoint) {
            if let Ok(mut map) = map.write() {
                map.remove(endpoint);
            }
        }
        take(&self.shortcuts, endpoint);
        take(&self.responses, endpoint);
        take(&self.committed, endpoint);
        take(&self.paste, endpoint);
        take(&self.focus_lost, endpoint);
        take(&self.focus_changed, endpoint);
        take(&self.handlers, endpoint);
        self.changed();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[switchy_async::test]
    async fn presentation_commands_route_by_plugin_and_name_until_removed() {
        let registry = AttachPresentationInputRegistry::new();
        assert!(
            registry
                .command("example.one", "toggle", &[])
                .await
                .is_none()
        );
        registry.register_command(
            "example.one",
            "toggle",
            Arc::new(|arguments: &[String]| AttachInputResult {
                consumed: true,
                status_message: Some(arguments.join(",")),
                ..AttachInputResult::default()
            }),
        );
        registry.register_command(
            "example.two",
            "toggle",
            Arc::new(|_: &[String]| AttachInputResult::default()),
        );
        let result = registry
            .command("example.one", "toggle", &["a".into(), "b".into()])
            .await
            .expect("registered command");
        assert!(result.consumed);
        assert_eq!(result.status_message.as_deref(), Some("a,b"));
        assert!(registry.command("example.one", "show", &[]).await.is_none());

        registry.remove_commands("example.one");
        assert!(
            registry
                .command("example.one", "toggle", &[])
                .await
                .is_none()
        );
        assert!(
            registry
                .command("example.two", "toggle", &[])
                .await
                .is_some()
        );
    }

    #[switchy_async::test]
    async fn focus_loss_is_opt_in_and_removed_with_handler() {
        let registry = AttachPresentationInputRegistry::new();
        let endpoint = AttachInputEndpoint {
            capability: "example.input".to_string(),
            interface_id: "presentation-input".to_string(),
            operation: "handle-input".to_string(),
        };
        assert!(!registry.observes_focus_loss(&endpoint));
        assert!(
            !registry
                .notify_focus_lost(&endpoint, "owner:surface:region")
                .await
        );
        registry.register_focus_lost(
            endpoint.clone(),
            Arc::new(|hook| {
                assert_eq!(hook, "owner:surface:region");
                true
            }),
        );
        assert!(registry.observes_focus_loss(&endpoint));
        assert!(
            registry
                .notify_focus_lost(&endpoint, "owner:surface:region")
                .await
        );
        registry.remove(&endpoint);
        assert!(
            !registry
                .notify_focus_lost(&endpoint, "owner:surface:region")
                .await
        );
    }

    fn input_event() -> AttachInputEvent {
        AttachInputEvent {
            click_count: 0,
            target: None,
            hook_id: String::new(),
            event_kind: "pointer".to_string(),
            phase: "move".to_string(),
            button: None,
            key: None,
            col: Some(0),
            row: Some(0),
            wheel_delta: 0,
            modifiers: crate::AttachInputModifiers::default(),
            focused_pane: None,
            hovered_pane: None,
            screen_col: None,
            screen_row: None,
            allocation: None,
        }
    }

    fn input_endpoint() -> AttachInputEndpoint {
        AttachInputEndpoint {
            capability: "example.input".to_string(),
            interface_id: "presentation-input".to_string(),
            operation: "handle-input".to_string(),
        }
    }

    #[switchy_async::test]
    async fn dispatch_distinguishes_absent_and_declining_handlers() {
        let registry = AttachPresentationInputRegistry::new();
        let endpoint = input_endpoint();
        let mut event = input_event();
        for kind in ["pointer", "key"] {
            event.event_kind = kind.to_string();
            assert!(matches!(
                registry.dispatch(&endpoint, &event).await,
                AttachPresentationInputDispatch::Unregistered
            ));
            assert!(!registry.dispatch(&endpoint, &event).await.is_registered());
            assert!(registry.invoke(&endpoint, &event).await.is_none());
            registry.register(endpoint.clone(), Arc::new(|_| None));
            assert!(matches!(
                registry.dispatch(&endpoint, &event).await,
                AttachPresentationInputDispatch::Unhandled
            ));
            assert!(registry.dispatch(&endpoint, &event).await.is_registered());
            assert!(registry.invoke(&endpoint, &event).await.is_none());
            registry.remove(&endpoint);
        }
    }

    #[switchy_async::test]
    async fn dispatch_preserves_handled_results_even_when_not_consumed() {
        let registry = AttachPresentationInputRegistry::new();
        let endpoint = input_endpoint();
        let event = input_event();
        for consumed in [false, true] {
            registry.register(
                endpoint.clone(),
                Arc::new(move |_| {
                    Some(AttachInputResult {
                        consumed,
                        dirty: true,
                        ..AttachInputResult::default()
                    })
                }),
            );
            let outcome = registry.dispatch(&endpoint, &event).await;
            assert!(outcome.is_registered());
            let AttachPresentationInputDispatch::Handled(result) = outcome else {
                panic!("registered handler returned a result");
            };
            assert_eq!(result.consumed, consumed);
            assert!(result.dirty);
            let legacy = registry.invoke(&endpoint, &event).await.unwrap();
            assert_eq!(legacy.consumed, consumed);
            assert!(legacy.dirty);
        }
    }

    #[switchy_async::test]
    async fn dispatch_recovers_registration_from_a_poisoned_lock() {
        let registry = AttachPresentationInputRegistry::new();
        let endpoint = input_endpoint();
        registry.register(endpoint.clone(), Arc::new(|_| None));
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = registry.handlers.write().unwrap();
            panic!("poison registry lock");
        }));
        assert!(poisoned.is_err());
        assert!(matches!(
            registry.dispatch(&endpoint, &input_event()).await,
            AttachPresentationInputDispatch::Unhandled
        ));
    }

    #[switchy_async::test]
    async fn registered_handler_is_invoked_by_endpoint() {
        let registry = AttachPresentationInputRegistry::new();
        let endpoint = AttachInputEndpoint {
            capability: "example.input".to_string(),
            interface_id: "presentation-input".to_string(),
            operation: "handle-input".to_string(),
        };
        registry.register(
            endpoint.clone(),
            Arc::new(|_| {
                Some(AttachInputResult {
                    consumed: true,
                    ..AttachInputResult::default()
                })
            }),
        );
        let event = AttachInputEvent {
            click_count: 0,
            target: None,
            hook_id: String::new(),
            event_kind: "pointer".to_string(),
            phase: "move".to_string(),
            button: None,
            key: None,
            col: Some(0),
            row: Some(0),
            wheel_delta: 0,
            modifiers: crate::AttachInputModifiers::default(),
            focused_pane: None,
            hovered_pane: None,
            screen_col: None,
            screen_row: None,
            allocation: None,
        };
        assert!(registry.invoke(&endpoint, &event).await.unwrap().consumed);
    }
}
