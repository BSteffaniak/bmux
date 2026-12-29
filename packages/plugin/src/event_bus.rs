//! Host-side typed event bus keyed by `PluginEventKind`.
//!
//! Two delivery modes coexist under the same kind namespace:
//!
//! - **Broadcast channels** (classic transient events). Plugins call
//!   [`EventBus::register_channel::<E>`] to own one; subscribers call
//!   [`EventBus::subscribe::<E>`]. Payloads fan out to every live
//!   subscriber exactly once. Late subscribers miss prior emissions.
//!   Suitable for: bell, recording-started, per-tick animation ticks.
//! - **State channels** (reactive state observation). Plugins call
//!   [`EventBus::register_state_channel::<T>`] with an initial value;
//!   subscribers call [`EventBus::subscribe_state::<T>`] and receive
//!   the current value synchronously plus a [`watch::Receiver`] for
//!   live updates. New subscribers always observe the latest value —
//!   no race windows. Suitable for: focused pane, zoom status,
//!   session list.
//!
//! Both modes share the same [`PluginEventKind`] namespace. Publishing
//! or subscribing with the wrong API surfaces a
//! [`EventBusError::ChannelDeliveryMismatch`] error.
//!
//! The BPDL schema declares delivery mode at the type level: a plain
//! `events T;` generates broadcast bindings; `@state events T;`
//! generates state-channel bindings (`STATE_KIND` + `StatePayload`).
//!
//! # Payloads
//!
//! A channel carries one [`EventPayload`] type, identified by its schema
//! ([`EventPayload::SCHEMA`]; BPDL generates it for every declared type).
//! Every typed operation checks the caller's schema against the channel's
//! and fails with [`EventBusError::PayloadTypeMismatch`] on a difference;
//! nothing is inferred from a payload's shape. Within one schema, values
//! travel as Rust values where both sides share the type, and serialized
//! where they cannot: every channel also serves serialized subscribers
//! ([`EventBus::subscribe_json`], [`EventBus::subscribe_state_json`], lazily
//! encoding only while one is observing) and serialized publishers
//! ([`EventBus::emit_json`], [`EventBus::emit_from_bytes`]), and a channel
//! registered serialized (by a dynamic plugin) serves typed in-process
//! subscribers of its schema by decoding each value once per subscribing
//! type.
//!
//! # Lifecycle
//!
//! 1. Plugin's `activate` calls either
//!    [`EventBus::register_channel::<E>`] (broadcast) or
//!    [`EventBus::register_state_channel::<T>`] (state) for each
//!    stream it owns, keyed by the BPDL-generated constant.
//! 2. Publishers call [`EventBus::emit::<E>`] (broadcast) or
//!    [`EventBus::publish_state::<T>`] (state); state publishes
//!    replace the retained value atomically.
//! 3. Subscribers call the matching `subscribe` / `subscribe_state`.
//!
//! # Ownership
//!
//! There is no process-wide bus. The host program constructs one root bus
//! with [`EventBus::new`] and hands each plugin activation a scoped view
//! from [`EventBus::scoped`] through the activation's capabilities (see
//! [`activation_binder`]). A scoped view shares the root's channels but owns
//! the registrations made through it: they are removed when the view is
//! dropped or its activation scope closes, and every operation on a view
//! whose scope has closed fails with [`EventBusError::Closed`]. Two
//! activations (including two instances of one plugin) therefore never share
//! ownership, and a dynamically loaded library cannot reach a bus it was not
//! handed.
//!
//! # Dynamic plugins
//!
//! A dynamic library cannot receive the in-process view: its copy of every
//! type is distinct. The host instead serves the same scoped view through a
//! serialized port on the plug-rt table (see [`remote`]), and inside the
//! library [`take_activation_event_bus`] returns a remote `EventBus` over it.
//! The whole API works on a remote bus with the same semantics, so plugin
//! code is identical in both packaging modes: registrations are made on the
//! host (owned by the activation, removed when it closes), typed values
//! cross serialized with their schema checked by the host, subscriptions are
//! host resources forwarded by plug-rt tasks the activation owns, and every
//! operation fails with [`EventBusError::Closed`] once the activation has
//! closed. A sender returned by a typed registration publishes to the host
//! too.

pub mod remote;

use bmux_plugin_runtime::{ActivationScope, AdmissionGuard};
use bmux_plugin_sdk::definition::ActivationCapabilities;
use bmux_plugin_sdk::{EVENT_BYTES_SCHEMA, EventBytes, EventPayload, PluginEventKind};
use serde_json::Value as JsonValue;
use std::any::{Any, TypeId};
use std::collections::BTreeMap;
use switchy_async::sync::{broadcast, watch};
use switchy_thread::sync::atomic::{AtomicU64, Ordering};
use switchy_thread::sync::{Arc, Mutex, RwLock};

/// Default capacity for newly-registered broadcast channels.
///
/// Plugins can override via [`EventBus::register_channel_with_capacity`].
pub const DEFAULT_EVENT_BUS_CAPACITY: usize = 1024;

/// Delivery semantics for a registered channel.
///
/// Reported by [`EventBusError::ChannelDeliveryMismatch`] so callers
/// can identify the kind of mismatch when they call the wrong API for
/// a registered kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryMode {
    /// Broadcast — transient events fanned out to live subscribers.
    Broadcast,
    /// State — last-published value retained and replayed to new
    /// subscribers before they see any live updates.
    State,
}

impl DeliveryMode {
    const fn other(self) -> Self {
        match self {
            Self::Broadcast => Self::State,
            Self::State => Self::Broadcast,
        }
    }
}

/// Serialized (JSON) form of one event on a channel, for subscribers that
/// do not share the channel's Rust payload type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonPluginEvent {
    pub interface: PluginEventKind,
    pub delivery: DeliveryMode,
    pub payload: JsonValue,
}

impl std::fmt::Display for DeliveryMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Broadcast => f.write_str("broadcast"),
            Self::State => f.write_str("state"),
        }
    }
}

/// Error variants the event bus can produce.
#[derive(Debug)]
pub enum EventBusError {
    /// Attempted to emit or subscribe on an interface that no plugin
    /// has registered a channel for.
    ChannelNotRegistered {
        /// The interface id that was queried.
        interface: String,
    },
    /// The channel carries a different payload schema than the caller's
    /// type. Indicates a registration/consumer mismatch.
    PayloadTypeMismatch {
        /// The interface id involved.
        interface: String,
        /// The payload schema the registered channel carries.
        expected: String,
        /// The payload schema of the caller's type.
        actual: String,
    },
    /// The registered channel uses a different delivery mode than the
    /// caller's API implies (e.g. calling [`EventBus::emit`] on a
    /// state channel, or [`EventBus::subscribe_state`] on a broadcast
    /// channel).
    ChannelDeliveryMismatch {
        /// The interface id involved.
        interface: String,
        /// The delivery mode the caller's API expects.
        expected: DeliveryMode,
        /// The delivery mode the registered channel actually uses.
        actual: DeliveryMode,
    },
    /// A value does not encode or decode as the channel's payload type.
    PayloadRejected {
        /// The interface id involved.
        interface: String,
        /// Why the value was refused.
        reason: String,
    },
    /// The activation scope that owns this bus view has closed; nothing is
    /// admitted through it any more.
    Closed,
    /// The host refused an operation on a remote bus for another reason.
    Remote(String),
}

impl std::fmt::Display for EventBusError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ChannelNotRegistered { interface } => {
                write!(f, "no event channel registered for interface `{interface}`")
            }
            Self::PayloadTypeMismatch {
                interface,
                expected,
                actual,
            } => write!(
                f,
                "event channel for `{interface}` carries payload schema `{expected}`; \
                 caller's payload schema is `{actual}`"
            ),
            Self::ChannelDeliveryMismatch {
                interface,
                expected,
                actual,
            } => write!(
                f,
                "event channel for `{interface}` is a {actual} channel; \
                 caller's API is {expected}"
            ),
            Self::PayloadRejected { interface, reason } => {
                write!(
                    f,
                    "event channel for `{interface}` refused a payload: {reason}"
                )
            }
            Self::Closed => f.write_str("event bus view closed with its activation scope"),
            Self::Remote(reason) => write!(f, "remote event bus: {reason}"),
        }
    }
}

impl std::error::Error for EventBusError {}

/// Result alias for event bus operations.
pub type EventBusResult<T> = std::result::Result<T, EventBusError>;

/// Error surface for serialized publication (`emit_from_bytes`).
#[derive(Debug, switchy_error_derive::Error)]
pub enum EventBusBytesError {
    #[error("failed to decode wire payload: {0}")]
    Decode(String),
    #[error(transparent)]
    Bus(#[from] EventBusError),
}

fn rejected(interface: &PluginEventKind, reason: impl Into<String>) -> EventBusError {
    EventBusError::PayloadRejected {
        interface: interface.as_str().to_string(),
        reason: reason.into(),
    }
}

type Erased = Arc<dyn Any + Send + Sync>;
/// Serialize one value of the channel's payload type (given erased).
type JsonEncoder = Arc<dyn Fn(&(dyn Any + Send + Sync)) -> Option<JsonValue> + Send + Sync>;
/// Decode one serialized publication into the channel's payload type and
/// deliver it on `channel`. Returns the broadcast receiver count.
type BytesDecoder = Arc<
    dyn Fn(&Channel, &PluginEventKind, &[u8]) -> Result<usize, EventBusBytesError> + Send + Sync,
>;

/// The serialized projection every channel serves. It is encoded only while
/// someone observes it.
struct JsonProjection {
    broadcast: broadcast::Sender<Arc<JsonPluginEvent>>,
    /// The retained serialized value of a state channel.
    state: Option<watch::Sender<Arc<JsonPluginEvent>>>,
    encode: JsonEncoder,
}

impl JsonProjection {
    fn observed(&self) -> bool {
        self.broadcast.receiver_count() > 0
            || self
                .state
                .as_ref()
                .is_some_and(|sender| sender.receiver_count() > 0)
    }

    fn publish(&self, interface: &PluginEventKind, delivery: DeliveryMode, payload: JsonValue) {
        let event = Arc::new(JsonPluginEvent {
            interface: interface.clone(),
            delivery,
            payload,
        });
        let _ = self.broadcast.send(Arc::clone(&event));
        if let Some(sender) = &self.state {
            sender.send_replace(event);
        }
    }
}

/// A typed view of a channel for subscribers whose Rust type differs from
/// the channel's (same schema): a channel registered serialized by a
/// dynamic plugin, observed in-process.
trait TypedView: Send + Sync {
    fn payload_type(&self) -> TypeId;
    fn sender(&self) -> Erased;
    /// Whether a publication must reach this view now.
    fn wanted(&self) -> bool;
    /// Whether the view has subscribers now.
    fn observed(&self) -> bool;
    /// Decode `payload`; the returned delivery sends it.
    fn prepare(&self, payload: &JsonValue) -> Result<Box<dyn FnOnce() + Send>, String>;
}

struct BroadcastView<T>(broadcast::Sender<Arc<T>>);

impl<T: EventPayload> TypedView for BroadcastView<T> {
    fn payload_type(&self) -> TypeId {
        TypeId::of::<T>()
    }
    fn sender(&self) -> Erased {
        Arc::new(self.0.clone())
    }
    fn wanted(&self) -> bool {
        self.observed()
    }
    fn observed(&self) -> bool {
        self.0.receiver_count() > 0
    }
    fn prepare(&self, payload: &JsonValue) -> Result<Box<dyn FnOnce() + Send>, String> {
        let value = Arc::new(T::deserialize(payload).map_err(|error| error.to_string())?);
        let sender = self.0.clone();
        Ok(Box::new(move || {
            let _ = sender.send(value);
        }))
    }
}

struct StateView<T>(watch::Sender<Arc<T>>);

impl<T: EventPayload> TypedView for StateView<T> {
    fn payload_type(&self) -> TypeId {
        TypeId::of::<T>()
    }
    fn sender(&self) -> Erased {
        Arc::new(self.0.clone())
    }
    /// A retained view stays current for its next subscriber.
    fn wanted(&self) -> bool {
        true
    }
    fn observed(&self) -> bool {
        self.0.receiver_count() > 0
    }
    fn prepare(&self, payload: &JsonValue) -> Result<Box<dyn FnOnce() + Send>, String> {
        let value = Arc::new(T::deserialize(payload).map_err(|error| error.to_string())?);
        let sender = self.0.clone();
        Ok(Box::new(move || {
            sender.send_replace(value);
        }))
    }
}

type Views = Arc<Mutex<Vec<Box<dyn TypedView>>>>;

/// One registered channel. Cheap to clone: operations clone it out of the
/// registry and release the registry lock before delivering.
#[derive(Clone)]
struct Channel {
    delivery: DeliveryMode,
    /// `broadcast::Sender<Arc<T>>` or `watch::Sender<Arc<T>>` of the
    /// channel's payload type `T`.
    sender: Erased,
    payload_type: TypeId,
    schema: Arc<str>,
    decoder: BytesDecoder,
    /// Reads the retained value of a state channel's typed sender.
    retained: fn(&Erased) -> Option<Erased>,
    /// Whether the typed sender has subscribers.
    typed_observed: fn(&Erased) -> bool,
    json: Arc<JsonProjection>,
    /// Serialized publication and delivery to views are ordered by this
    /// lock, so a new view is seeded with a value no publication overtakes.
    views: Views,
    /// Marked changed whenever somebody subscribed.
    joined: watch::Sender<()>,
}

fn typed_observed<T: EventPayload>(sender: &Erased) -> bool {
    sender
        .downcast_ref::<watch::Sender<Arc<T>>>()
        .map(watch::Sender::receiver_count)
        .or_else(|| {
            sender
                .downcast_ref::<broadcast::Sender<Arc<T>>>()
                .map(broadcast::Sender::receiver_count)
        })
        .is_some_and(|count| count > 0)
}

fn retained<T: EventPayload>(sender: &Erased) -> Option<Erased> {
    let sender = sender.downcast_ref::<watch::Sender<Arc<T>>>()?;
    let current: Arc<T> = sender.borrow().clone();
    Some(current)
}

fn lock_views(views: &Views) -> switchy_thread::sync::MutexGuard<'_, Vec<Box<dyn TypedView>>> {
    views
        .lock()
        .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner)
}

impl Channel {
    fn new<T: EventPayload>(
        delivery: DeliveryMode,
        sender: Erased,
        schema: Arc<str>,
        capacity: usize,
        state: Option<watch::Sender<Arc<JsonPluginEvent>>>,
    ) -> Self {
        let decoder: BytesDecoder = Arc::new(|channel, interface, bytes| {
            let value = T::from_wire(bytes).map_err(EventBusBytesError::Decode)?;
            Ok(channel.deliver::<T>(interface, value)?)
        });
        let encode: JsonEncoder = Arc::new(|value| {
            value
                .downcast_ref::<T>()
                .and_then(|value| serde_json::to_value(value).ok())
        });
        Self {
            delivery,
            sender,
            payload_type: TypeId::of::<T>(),
            schema,
            decoder,
            retained: retained::<T>,
            typed_observed: typed_observed::<T>,
            json: Arc::new(JsonProjection {
                broadcast: broadcast::channel(capacity).0,
                state,
                encode,
            }),
            views: Arc::default(),
            joined: watch::Sender::default(),
        }
    }

    fn observed(&self) -> bool {
        (self.typed_observed)(&self.sender)
            || self.json.observed()
            || lock_views(&self.views).iter().any(|view| view.observed())
    }

    /// Tell whoever publishes here that `subscription` was made.
    fn join<S>(&self, subscription: EventBusResult<S>) -> EventBusResult<S> {
        if subscription.is_ok() {
            self.joined.send_replace(());
        }
        subscription
    }

    fn broadcast<T: EventPayload>(
        capacity: usize,
        schema: Arc<str>,
    ) -> (Self, broadcast::Sender<Arc<T>>) {
        let (sender, _) = broadcast::channel::<Arc<T>>(capacity);
        let channel = Self::new::<T>(
            DeliveryMode::Broadcast,
            Arc::new(sender.clone()),
            schema,
            capacity,
            None,
        );
        (channel, sender)
    }

    fn state<T: EventPayload>(initial: T, schema: Arc<str>) -> (Self, watch::Sender<Arc<T>>) {
        let (sender, _) = watch::channel(Arc::new(initial));
        let (json_state, _) = watch::channel(Arc::new(JsonPluginEvent {
            interface: PluginEventKind::from_static(""),
            delivery: DeliveryMode::State,
            payload: JsonValue::Null,
        }));
        let channel = Self::new::<T>(
            DeliveryMode::State,
            Arc::new(sender.clone()),
            schema,
            DEFAULT_EVENT_BUS_CAPACITY,
            Some(json_state),
        );
        (channel, sender)
    }

    fn check(
        &self,
        interface: &PluginEventKind,
        delivery: DeliveryMode,
        schema: Option<&str>,
    ) -> EventBusResult<()> {
        if self.delivery != delivery {
            return Err(EventBusError::ChannelDeliveryMismatch {
                interface: interface.as_str().to_string(),
                expected: delivery,
                actual: self.delivery,
            });
        }
        match schema {
            Some(schema) if schema != &*self.schema => Err(EventBusError::PayloadTypeMismatch {
                interface: interface.as_str().to_string(),
                expected: self.schema.to_string(),
                actual: schema.to_string(),
            }),
            _ => Ok(()),
        }
    }

    fn typed_sender<S: Clone + 'static>(&self) -> Option<S> {
        self.sender.downcast_ref::<S>().cloned()
    }

    /// Deliver `value`, of the channel's own payload type `T`: to typed
    /// subscribers, views and (when observed) serialized subscribers.
    /// Views decode before anything is sent, so a refused value reaches no
    /// one.
    fn deliver<T: EventPayload>(
        &self,
        interface: &PluginEventKind,
        value: T,
    ) -> EventBusResult<usize> {
        let value = Arc::new(value);
        let views = lock_views(&self.views);
        let wanted = views.iter().any(|view| view.wanted());
        let observed = self.json.observed();
        let payload = if wanted || observed {
            Some(
                serde_json::to_value(value.as_ref())
                    .map_err(|error| rejected(interface, error.to_string()))?,
            )
        } else {
            None
        };
        let deliveries = match (&payload, wanted) {
            (Some(payload), true) => views
                .iter()
                .filter(|view| view.wanted())
                .map(|view| view.prepare(payload))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|reason| rejected(interface, reason))?,
            _ => Vec::new(),
        };
        let count = match self.delivery {
            // Nobody subscribed typed: nothing to queue.
            DeliveryMode::Broadcast => self
                .typed_sender::<broadcast::Sender<Arc<T>>>()
                .filter(|sender| sender.receiver_count() > 0)
                .map_or(0, |sender| sender.send(value).unwrap_or(0)),
            DeliveryMode::State => {
                if let Some(sender) = self.typed_sender::<watch::Sender<Arc<T>>>() {
                    // `send_replace` updates the retained value even with
                    // no live receivers, so late subscribers see it.
                    sender.send_replace(value);
                }
                0
            }
        };
        for delivery in deliveries {
            delivery();
        }
        drop(views);
        if observed && let Some(payload) = payload {
            self.json.publish(interface, self.delivery, payload);
        }
        Ok(count)
    }

    /// Publish `value` of a caller type `E` of the channel's schema: as a
    /// Rust value when `E` is the channel's type, else in its wire form.
    fn publish<E: EventPayload>(
        &self,
        interface: &PluginEventKind,
        value: E,
    ) -> EventBusResult<usize> {
        if self.payload_type == TypeId::of::<E>() {
            return self.deliver(interface, value);
        }
        let bytes = value
            .to_wire()
            .map_err(|reason| rejected(interface, reason))?;
        self.publish_bytes(interface, &bytes)
            .map_err(|error| match error {
                EventBusBytesError::Decode(reason) => rejected(interface, reason),
                EventBusBytesError::Bus(error) => error,
            })
    }

    fn publish_bytes(
        &self,
        interface: &PluginEventKind,
        bytes: &[u8],
    ) -> Result<usize, EventBusBytesError> {
        (self.decoder)(self, interface, bytes)
    }

    /// The current retained value of a state channel, serialized.
    fn current_json(&self, interface: &PluginEventKind) -> EventBusResult<JsonValue> {
        let current = self
            .current_erased()
            .ok_or_else(|| rejected(interface, "the channel retains no value"))?;
        (self.json.encode)(current.as_ref())
            .ok_or_else(|| rejected(interface, "the retained value does not serialize"))
    }

    /// The retained value of a state channel, erased.
    fn current_erased(&self) -> Option<Erased> {
        (self.retained)(&self.sender)
    }

    fn subscribe<E: EventPayload>(
        &self,
        interface: &PluginEventKind,
    ) -> EventBusResult<broadcast::Receiver<Arc<E>>> {
        if self.payload_type == TypeId::of::<E>() {
            return self
                .typed_sender::<broadcast::Sender<Arc<E>>>()
                .map(|sender| sender.subscribe())
                .ok_or_else(|| rejected(interface, "channel sender type"));
        }
        let mut views = lock_views(&self.views);
        if let Some(sender) = views
            .iter()
            .find(|view| view.payload_type() == TypeId::of::<E>())
            .and_then(|view| {
                view.sender()
                    .downcast_ref::<broadcast::Sender<Arc<E>>>()
                    .cloned()
            })
        {
            return Ok(sender.subscribe());
        }
        let (sender, receiver) = broadcast::channel(DEFAULT_EVENT_BUS_CAPACITY);
        views.push(Box::new(BroadcastView::<E>(sender)));
        drop(views);
        Ok(receiver)
    }

    fn subscribe_state<T: EventPayload>(
        &self,
        interface: &PluginEventKind,
    ) -> EventBusResult<(Arc<T>, watch::Receiver<Arc<T>>)> {
        if self.payload_type == TypeId::of::<T>() {
            let receiver = self
                .typed_sender::<watch::Sender<Arc<T>>>()
                .map(|sender| sender.subscribe())
                .ok_or_else(|| rejected(interface, "channel sender type"))?;
            let current = receiver.borrow().clone();
            return Ok((current, receiver));
        }
        let mut views = lock_views(&self.views);
        if let Some(sender) = views
            .iter()
            .find(|view| view.payload_type() == TypeId::of::<T>())
            .and_then(|view| {
                view.sender()
                    .downcast_ref::<watch::Sender<Arc<T>>>()
                    .cloned()
            })
        {
            let receiver = sender.subscribe();
            let current = receiver.borrow().clone();
            return Ok((current, receiver));
        }
        // Seeded under the view lock: no publication can slip between the
        // value read here and the view joining delivery.
        let current = self.current_json(interface)?;
        let current = Arc::new(
            T::deserialize(&current).map_err(|error| rejected(interface, error.to_string()))?,
        );
        let (sender, receiver) = watch::channel(Arc::clone(&current));
        views.push(Box::new(StateView::<T>(sender)));
        drop(views);
        Ok((current, receiver))
    }

    fn subscribe_json(&self) -> broadcast::Receiver<Arc<JsonPluginEvent>> {
        self.json.broadcast.subscribe()
    }

    fn subscribe_state_json(
        &self,
        interface: &PluginEventKind,
    ) -> EventBusResult<(Arc<JsonPluginEvent>, watch::Receiver<Arc<JsonPluginEvent>>)> {
        let Some(sender) = &self.json.state else {
            return Err(EventBusError::ChannelDeliveryMismatch {
                interface: interface.as_str().to_string(),
                expected: DeliveryMode::State,
                actual: DeliveryMode::Broadcast,
            });
        };
        // Publications serialize the projection only while it is observed:
        // refresh the retained value before joining.
        let views = lock_views(&self.views);
        let current = Arc::new(JsonPluginEvent {
            interface: interface.clone(),
            delivery: DeliveryMode::State,
            payload: self.current_json(interface)?,
        });
        sender.send_replace(Arc::clone(&current));
        let receiver = sender.subscribe();
        drop(views);
        Ok((current, receiver))
    }
}

/// Who subscribes to one channel, for a publisher whose values cost
/// something to make (see [`EventBus::observers`]).
pub struct Observers {
    channel: Channel,
    joined: watch::Receiver<()>,
}

impl Observers {
    /// Whether anybody subscribes to the channel now.
    #[must_use]
    pub fn any(&self) -> bool {
        self.channel.observed()
    }

    /// Wait until somebody subscribes who did not when this was made or last
    /// waited for.
    pub async fn joined(&mut self) {
        // The channel, and with it the sender, is held here.
        let _ = self.joined.changed().await;
    }
}

/// A registered channel and the registration that installed it.
struct ChannelEntry {
    /// Bus-unique registration identity, so an owner only ever removes the
    /// registration it made (never a newer one under the same kind).
    registration: u64,
    channel: Channel,
}

/// Channels shared by a root bus and every view scoped from it.
#[derive(Default)]
struct BusCore {
    entries: RwLock<BTreeMap<PluginEventKind, ChannelEntry>>,
    registrations: watch::Sender<()>,
    next_registration: AtomicU64,
}

impl BusCore {
    fn channel(&self, interface: &PluginEventKind) -> EventBusResult<Channel> {
        self.entries
            .read()
            .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner)
            .get(interface)
            .map(|entry| entry.channel.clone())
            .ok_or_else(|| EventBusError::ChannelNotRegistered {
                interface: interface.as_str().to_string(),
            })
    }

    fn checked(
        &self,
        interface: &PluginEventKind,
        delivery: DeliveryMode,
        schema: Option<&str>,
    ) -> EventBusResult<Channel> {
        let channel = self.channel(interface)?;
        channel.check(interface, delivery, schema)?;
        Ok(channel)
    }
}

/// The activation that owns a scoped view, and what it registered.
struct ScopeOwner {
    scope: ActivationScope,
    owned: Mutex<Vec<(PluginEventKind, u64)>>,
}

/// Typed event bus: a host-owned root, an activation-scoped view, or (inside
/// a dynamic plugin) a remote view of the host's activation view.
pub struct EventBus {
    core: Arc<BusCore>,
    owner: Option<ScopeOwner>,
    /// Set inside a dynamic plugin: the host's serialized event port.
    remote: Option<bmux_plugin_runtime::rt::events::RemoteEvents>,
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for EventBus {
    fn drop(&mut self) {
        self.release_owned();
    }
}

impl std::fmt::Debug for EventBus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self.core.entries.read().map_or(0, |g| g.len());
        f.debug_struct("EventBus")
            .field("channels", &count)
            .field("scoped", &self.owner.is_some())
            .field("remote", &self.remote.is_some())
            .finish_non_exhaustive()
    }
}

impl EventBus {
    /// Construct an empty root bus. The host program owns it and hands
    /// plugins scoped views; nothing else can reach it.
    #[must_use]
    pub fn new() -> Self {
        Self {
            core: Arc::default(),
            owner: None,
            remote: None,
        }
    }

    /// A dynamic plugin's view of its activation's host bus, over the
    /// serialized event port.
    #[must_use]
    pub fn remote(events: bmux_plugin_runtime::rt::events::RemoteEvents) -> Arc<Self> {
        Arc::new(Self {
            core: Arc::default(),
            owner: None,
            remote: Some(events),
        })
    }

    /// Whether this bus reaches the host through the serialized port.
    #[must_use]
    pub const fn is_remote(&self) -> bool {
        self.remote.is_some()
    }

    /// A view of this bus owned by one plugin activation.
    ///
    /// The view shares every channel with `self`. Channels registered
    /// through it belong to the activation: they are removed when the view
    /// is dropped or `scope` closes. Once `scope` closes, every emit,
    /// publish and subscribe through the view fails with
    /// [`EventBusError::Closed`] and registrations are not admitted.
    #[must_use]
    pub fn scoped(self: &Arc<Self>, scope: ActivationScope) -> Arc<Self> {
        Arc::new(Self {
            core: Arc::clone(&self.core),
            owner: Some(ScopeOwner {
                scope,
                owned: Mutex::new(Vec::new()),
            }),
            remote: None,
        })
    }

    /// Whether `self` and `other` deliver on the same channels.
    #[must_use]
    pub fn shares_channels_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.core, &other.core)
    }

    /// Admit one operation through a scoped view. A closed scope releases
    /// the view's registrations and rejects the operation.
    fn admit(&self) -> EventBusResult<Option<AdmissionGuard>> {
        let Some(owner) = &self.owner else {
            return Ok(None);
        };
        owner.scope.try_admit().map_or_else(
            |_| {
                self.release_owned();
                Err(EventBusError::Closed)
            },
            |guard| Ok(Some(guard)),
        )
    }

    /// Install `channel` under `interface`, recording ownership for a scoped
    /// view. Installs nothing when the view's scope has closed.
    fn insert_channel(&self, interface: PluginEventKind, channel: Channel) -> EventBusResult<()> {
        let admission = self.admit()?;
        let registration = self.core.next_registration.fetch_add(1, Ordering::Relaxed);
        if let Some(owner) = &self.owner
            && let Ok(mut owned) = owner.owned.lock()
        {
            owned.push((interface.clone(), registration));
        }
        let mut guard = self
            .core
            .entries
            .write()
            .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner);
        guard.insert(
            interface,
            ChannelEntry {
                registration,
                channel,
            },
        );
        drop(guard);
        drop(admission);
        self.core.registrations.send_replace(());
        Ok(())
    }

    /// Remove every channel this view registered that has not since been
    /// replaced by another registration.
    fn release_owned(&self) {
        let Some(owner) = &self.owner else {
            return;
        };
        let released = owner
            .owned
            .lock()
            .map_or_default(|mut registrations| std::mem::take(&mut *registrations));
        if released.is_empty() {
            return;
        }
        if let Ok(mut entries) = self.core.entries.write() {
            for (interface, registration) in released {
                if entries
                    .get(&interface)
                    .is_some_and(|entry| entry.registration == registration)
                {
                    entries.remove(&interface);
                }
            }
        }
        self.core.registrations.send_replace(());
    }

    /// Changes to the set of registered channels: the receiver is marked
    /// changed on every registration and release.
    ///
    /// # Errors
    /// The view's scope closed.
    pub(crate) fn registration_changes(&self) -> EventBusResult<watch::Receiver<()>> {
        let _admission = self.admit()?;
        Ok(self.core.registrations.subscribe())
    }

    /// Await a broadcast provider's registration without polling. Subscribing
    /// to registration changes before checking the catalog prevents lost wakes.
    ///
    /// # Errors
    /// Returns incompatible channel type or delivery errors immediately.
    pub async fn subscribe_when_registered<E: EventPayload>(
        &self,
        interface: &PluginEventKind,
    ) -> EventBusResult<broadcast::Receiver<Arc<E>>> {
        if let Some(remote) = &self.remote {
            return remote::subscribe_when_registered(remote, interface, || {
                remote::subscribe::<E>(remote, interface)
            })
            .await;
        }
        let mut registrations = self.registration_changes()?;
        loop {
            match self.subscribe::<E>(interface) {
                Err(EventBusError::ChannelNotRegistered { .. }) => {
                    if registrations.changed().await.is_err() {
                        return Err(EventBusError::Closed);
                    }
                }
                result => return result,
            }
        }
    }

    /// Await a state provider's registration without polling, like
    /// [`Self::subscribe_when_registered`] for retained state channels.
    ///
    /// # Errors
    /// Returns incompatible channel type or delivery errors immediately.
    pub async fn subscribe_state_when_registered<T: EventPayload>(
        &self,
        interface: &PluginEventKind,
    ) -> EventBusResult<(Arc<T>, watch::Receiver<Arc<T>>)> {
        if let Some(remote) = &self.remote {
            return remote::subscribe_when_registered(remote, interface, || {
                remote::subscribe_state::<T>(remote, interface)
            })
            .await;
        }
        let mut registrations = self.registration_changes()?;
        loop {
            match self.subscribe_state::<T>(interface) {
                Err(EventBusError::ChannelNotRegistered { .. }) => {
                    if registrations.changed().await.is_err() {
                        return Err(EventBusError::Closed);
                    }
                }
                result => return result,
            }
        }
    }

    /// Await a state channel's registration without polling, like
    /// [`Self::subscribe_state_when_registered`], and subscribe to its
    /// serialized form: for channels a provider registers through the
    /// serialized publication route (a dynamic plugin's, or any provider
    /// publishing JSON), which typed subscriptions refuse. The value is JSON
    /// `null` until the first publication.
    ///
    /// # Errors
    /// Returns incompatible channel type or delivery errors immediately.
    pub async fn subscribe_state_json_when_registered(
        &self,
        interface: &PluginEventKind,
    ) -> EventBusResult<(Arc<JsonPluginEvent>, watch::Receiver<Arc<JsonPluginEvent>>)> {
        if let Some(remote) = &self.remote {
            return remote::subscribe_when_registered(remote, interface, || {
                remote::subscribe_state_json(remote, interface, None)
            })
            .await;
        }
        let mut registrations = self.registration_changes()?;
        loop {
            match self.subscribe_state_json(interface) {
                Err(EventBusError::ChannelNotRegistered { .. }) => {
                    if registrations.changed().await.is_err() {
                        return Err(EventBusError::Closed);
                    }
                }
                result => return result,
            }
        }
    }

    /// Register a broadcast channel for `E` keyed by `interface`.
    ///
    /// Returns the `Sender` so the registering plugin can keep a
    /// handle for direct publishing. Subsequent registrations of the
    /// same interface id replace the channel (last writer wins).
    ///
    /// Uses [`DEFAULT_EVENT_BUS_CAPACITY`] as the broadcast channel
    /// capacity. For explicit control use
    /// [`Self::register_channel_with_capacity`].
    pub fn register_channel<E: EventPayload>(
        &self,
        interface: PluginEventKind,
    ) -> broadcast::Sender<Arc<E>> {
        self.register_channel_with_capacity::<E>(interface, DEFAULT_EVENT_BUS_CAPACITY)
    }

    /// Like [`Self::register_channel`] but with an explicit capacity.
    ///
    /// A registration the bus cannot admit (the view's scope closed, the
    /// host refused it) installs nothing; the returned sender then reaches
    /// no subscriber.
    pub fn register_channel_with_capacity<E: EventPayload>(
        &self,
        interface: PluginEventKind,
        capacity: usize,
    ) -> broadcast::Sender<Arc<E>> {
        if let Some(remote) = &self.remote {
            return remote::register_channel::<E>(remote, interface, capacity);
        }
        let (channel, sender) = Channel::broadcast::<E>(capacity, Arc::from(E::SCHEMA));
        let _ = self.insert_channel(interface, channel);
        sender
    }

    /// Register a state channel for `T` keyed by `interface`, seeded
    /// with `initial`.
    ///
    /// Unlike broadcast channels, state channels retain the last
    /// published value and replay it synchronously to any subscriber
    /// via [`Self::subscribe_state`]. Subsequent registrations of the
    /// same interface id replace the channel and reset the retained
    /// value to the new `initial`.
    ///
    /// Returns the underlying [`watch::Sender`] so the registering
    /// plugin can publish directly without re-looking up the entry.
    pub fn register_state_channel<T: EventPayload>(
        &self,
        interface: PluginEventKind,
        initial: T,
    ) -> watch::Sender<Arc<T>> {
        if let Some(remote) = &self.remote {
            return remote::register_state_channel(remote, interface, initial);
        }
        let (channel, sender) = Channel::state(initial, Arc::from(T::SCHEMA));
        let _ = self.insert_channel(interface, channel);
        sender
    }

    /// Register a channel whose payload type is known only by its schema
    /// (a dynamic plugin's registration through [`remote::BusScopeEvents`]).
    /// Its values are held serialized; typed subscribers of the schema
    /// decode them. A state channel is seeded with `initial`, in its
    /// publication form.
    fn register_serialized(
        &self,
        interface: PluginEventKind,
        schema: &str,
        state: bool,
        initial: &[u8],
    ) -> EventBusResult<()> {
        fn install<T: EventPayload>(
            bus: &EventBus,
            interface: PluginEventKind,
            schema: Arc<str>,
            state: bool,
            initial: &[u8],
        ) -> EventBusResult<()> {
            let channel = if state {
                let initial =
                    T::from_wire(initial).map_err(|reason| rejected(&interface, reason))?;
                Channel::state(initial, schema).0
            } else {
                Channel::broadcast::<T>(DEFAULT_EVENT_BUS_CAPACITY, schema).0
            };
            bus.insert_channel(interface, channel)
        }
        // Binary payloads keep their raw publication form; everything else
        // is held as JSON.
        if schema == EVENT_BYTES_SCHEMA {
            install::<EventBytes>(self, interface, Arc::from(schema), state, initial)
        } else {
            install::<JsonValue>(self, interface, Arc::from(schema), state, initial)
        }
    }

    /// Register a broadcast channel of untyped JSON values (schema
    /// [`bmux_plugin_sdk::JSON_VALUE_SCHEMA`]), owned like any other
    /// registration through this view.
    ///
    /// # Errors
    /// The view's scope closed, or the host refused a remote registration.
    pub fn register_json_channel(&self, interface: PluginEventKind) -> EventBusResult<()> {
        if let Some(remote) = &self.remote {
            return remote::register::<JsonValue>(remote, &interface, None);
        }
        let (channel, _) = Channel::broadcast::<JsonValue>(
            DEFAULT_EVENT_BUS_CAPACITY,
            Arc::from(bmux_plugin_sdk::JSON_VALUE_SCHEMA),
        );
        self.insert_channel(interface, channel)
    }

    /// Register an ordered stream of opaque bytes (schema
    /// [`bmux_plugin_sdk::EVENT_BYTES_SCHEMA`]): every publication is
    /// delivered in order and never parsed, for frames that carry their own
    /// encoding and sequence (a presentation stream).
    ///
    /// # Errors
    /// The view's scope closed, or the host refused a remote registration.
    pub fn register_bytes_channel(&self, interface: PluginEventKind) -> EventBusResult<()> {
        if let Some(remote) = &self.remote {
            return remote::register::<bmux_plugin_sdk::EventBytes>(remote, &interface, None);
        }
        let (channel, _) = Channel::broadcast::<bmux_plugin_sdk::EventBytes>(
            DEFAULT_EVENT_BUS_CAPACITY,
            Arc::from(bmux_plugin_sdk::EVENT_BYTES_SCHEMA),
        );
        self.insert_channel(interface, channel)
    }

    /// Register a retained state channel of untyped JSON values, owned like
    /// any other registration through this view. Its value is JSON `null`
    /// until the first publication.
    ///
    /// # Errors
    /// The view's scope closed, or the host refused a remote registration.
    pub fn register_json_state_channel(&self, interface: PluginEventKind) -> EventBusResult<()> {
        if let Some(remote) = &self.remote {
            return remote::register(remote, &interface, Some(&JsonValue::Null));
        }
        let (channel, _) = Channel::state(
            JsonValue::Null,
            Arc::from(bmux_plugin_sdk::JSON_VALUE_SCHEMA),
        );
        self.insert_channel(interface, channel)
    }

    /// Publish a JSON payload on any channel; the channel decodes it as its
    /// payload type.
    ///
    /// # Errors
    /// As [`Self::emit_from_bytes`].
    pub fn emit_json(
        &self,
        interface: &PluginEventKind,
        payload: &JsonValue,
    ) -> Result<bool, EventBusBytesError> {
        let bytes = serde_json::to_vec(payload)
            .map_err(|error| EventBusBytesError::Decode(error.to_string()))?;
        self.emit_from_bytes(interface, &bytes)
    }

    /// Publish a serialized payload on the channel registered for
    /// `interface`, decoded as the channel's payload type
    /// ([`EventPayload::from_wire`]: JSON unless the type has its own wire
    /// form). Payloads for a kind nobody registered yet are dropped
    /// (`Ok(false)`), so early wire events before a subscribing plugin
    /// activates don't fail loudly.
    ///
    /// # Errors
    ///
    /// Returns [`EventBusBytesError::Decode`] when the payload is not a
    /// value of the channel's payload type, and
    /// [`EventBusBytesError::Bus`] when the view is closed or the channel
    /// refuses it.
    pub fn emit_from_bytes(
        &self,
        interface: &PluginEventKind,
        payload: &[u8],
    ) -> Result<bool, EventBusBytesError> {
        self.publish_serialized(interface, None, payload)
    }

    /// Serialized publication, schema-checked when `schema` is given.
    fn publish_serialized(
        &self,
        interface: &PluginEventKind,
        schema: Option<&str>,
        payload: &[u8],
    ) -> Result<bool, EventBusBytesError> {
        if let Some(remote) = &self.remote {
            return remote::publish(remote, interface, schema, payload);
        }
        let _admission = self.admit()?;
        let channel = match self.core.channel(interface) {
            Ok(channel) => channel,
            Err(EventBusError::ChannelNotRegistered { .. }) if schema.is_none() => {
                return Ok(false);
            }
            Err(error) => return Err(error.into()),
        };
        if let Some(schema) = schema {
            channel.check(interface, channel.delivery, Some(schema))?;
        }
        channel.publish_bytes(interface, payload)?;
        Ok(true)
    }

    /// Emit an event on the broadcast channel registered for
    /// `interface`.
    ///
    /// Returns the number of in-process typed subscribers the event was
    /// queued for (same semantics as [`broadcast::Sender::send`]'s `Ok`
    /// path; 0 through a remote bus, which does not count the host's).
    ///
    /// # Errors
    ///
    /// Returns [`EventBusError::ChannelNotRegistered`] when no plugin
    /// has registered the interface yet;
    /// [`EventBusError::PayloadTypeMismatch`] when the registered
    /// channel's payload schema differs from `E`'s;
    /// [`EventBusError::ChannelDeliveryMismatch`] when the registered
    /// channel is a state channel (caller should use
    /// [`Self::publish_state`] instead). If all subscribers have been
    /// dropped, `Ok(0)` is returned (matching the "fire and forget"
    /// event model).
    pub fn emit<E: EventPayload>(
        &self,
        interface: &PluginEventKind,
        event: E,
    ) -> EventBusResult<usize> {
        if let Some(remote) = &self.remote {
            return remote::emit(remote, interface, &event).map(|()| 0);
        }
        let _admission = self.admit()?;
        self.core
            .checked(interface, DeliveryMode::Broadcast, Some(E::SCHEMA))?
            .publish(interface, event)
    }

    /// Publish a new value on the state channel registered for
    /// `interface`. Replaces the retained value atomically; all live
    /// subscribers' [`watch::Receiver::changed`] futures wake.
    ///
    /// # Errors
    ///
    /// Same error conditions as [`Self::emit`], except the delivery
    /// mismatch surfaces when the registered channel is a broadcast
    /// channel (caller should use [`Self::emit`] instead). Publish
    /// succeeds even when no subscribers are live — the retained
    /// value is still updated for future subscribers.
    pub fn publish_state<T: EventPayload>(
        &self,
        interface: &PluginEventKind,
        value: T,
    ) -> EventBusResult<()> {
        if let Some(remote) = &self.remote {
            return remote::emit(remote, interface, &value);
        }
        let _admission = self.admit()?;
        self.core
            .checked(interface, DeliveryMode::State, Some(T::SCHEMA))?
            .publish(interface, value)
            .map(|_| ())
    }

    /// Subscribe to events emitted on the broadcast channel for
    /// `interface`.
    ///
    /// # Errors
    ///
    /// Same error conditions as [`Self::emit`] minus the "no
    /// subscribers" case (a subscription always succeeds if the
    /// channel is registered and the payload schema matches).
    pub fn subscribe<E: EventPayload>(
        &self,
        interface: &PluginEventKind,
    ) -> EventBusResult<broadcast::Receiver<Arc<E>>> {
        if let Some(remote) = &self.remote {
            return remote::subscribe::<E>(remote, interface);
        }
        let _admission = self.admit()?;
        let channel = self
            .core
            .checked(interface, DeliveryMode::Broadcast, Some(E::SCHEMA))?;
        channel.join(channel.subscribe(interface))
    }

    /// Subscribe to the state channel for `interface`, returning the
    /// current retained value plus a [`watch::Receiver`] for live
    /// updates.
    ///
    /// The initial value reflects whatever was most recently passed
    /// to [`Self::register_state_channel`] or
    /// [`Self::publish_state`], whichever was last. The returned
    /// receiver fires on every subsequent `publish_state` call.
    ///
    /// # Errors
    ///
    /// Same as [`Self::subscribe`] but surfaces delivery mismatch
    /// when the registered channel is a broadcast channel.
    pub fn subscribe_state<T: EventPayload>(
        &self,
        interface: &PluginEventKind,
    ) -> EventBusResult<(Arc<T>, watch::Receiver<Arc<T>>)> {
        if let Some(remote) = &self.remote {
            return remote::subscribe_state::<T>(remote, interface);
        }
        let _admission = self.admit()?;
        let channel = self
            .core
            .checked(interface, DeliveryMode::State, Some(T::SCHEMA))?;
        channel.join(channel.subscribe_state(interface))
    }

    /// Subscribe to the serialized (JSON) form of a broadcast channel.
    ///
    /// # Errors
    ///
    /// Returns the same registration/delivery errors as typed
    /// [`Self::subscribe`], but without payload schema checks.
    pub fn subscribe_json(
        &self,
        interface: &PluginEventKind,
    ) -> EventBusResult<broadcast::Receiver<Arc<JsonPluginEvent>>> {
        self.subscribe_json_checked(interface, None)
    }

    fn subscribe_json_checked(
        &self,
        interface: &PluginEventKind,
        schema: Option<&str>,
    ) -> EventBusResult<broadcast::Receiver<Arc<JsonPluginEvent>>> {
        if let Some(remote) = &self.remote {
            return remote::subscribe_json(remote, interface, schema);
        }
        let _admission = self.admit()?;
        let channel = self
            .core
            .checked(interface, DeliveryMode::Broadcast, schema)?;
        channel.join(Ok(channel.subscribe_json()))
    }

    /// Subscribe to the serialized (JSON) form of a state channel. Returns
    /// the current retained value plus live updates.
    ///
    /// # Errors
    ///
    /// Returns the same registration/delivery errors as typed
    /// [`Self::subscribe_state`], but without payload schema checks.
    pub fn subscribe_state_json(
        &self,
        interface: &PluginEventKind,
    ) -> EventBusResult<(Arc<JsonPluginEvent>, watch::Receiver<Arc<JsonPluginEvent>>)> {
        self.subscribe_state_json_checked(interface, None)
    }

    fn subscribe_state_json_checked(
        &self,
        interface: &PluginEventKind,
        schema: Option<&str>,
    ) -> EventBusResult<(Arc<JsonPluginEvent>, watch::Receiver<Arc<JsonPluginEvent>>)> {
        if let Some(remote) = &self.remote {
            return remote::subscribe_state_json(remote, interface, schema);
        }
        let _admission = self.admit()?;
        let channel = self.core.checked(interface, DeliveryMode::State, schema)?;
        channel.join(channel.subscribe_state_json(interface))
    }

    /// Who subscribes to the channel registered for `interface`, in any form.
    /// `None` on a remote bus, whose host does not tell: somebody may.
    ///
    /// Describes this registration: ask again after registering the
    /// interface anew.
    ///
    /// # Errors
    /// No channel is registered for `interface`, or the view's scope closed.
    pub fn observers(&self, interface: &PluginEventKind) -> EventBusResult<Option<Observers>> {
        if self.remote.is_some() {
            return Ok(None);
        }
        let _admission = self.admit()?;
        let channel = self.core.channel(interface)?;
        let joined = channel.joined.subscribe();
        Ok(Some(Observers { channel, joined }))
    }

    /// Number of distinct interfaces currently registered (on this bus's
    /// own channels; a remote bus holds none).
    #[must_use]
    pub fn len(&self) -> usize {
        self.core
            .entries
            .read()
            .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner)
            .len()
    }

    /// `true` when no interfaces have registered channels.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Host activation binder that offers each activation a view of `bus`
/// scoped to that activation (see [`EventBus::scoped`]).
///
/// Register it on in-process executions before they activate. The plugin
/// takes the view with [`take_activation_event_bus`].
#[must_use]
pub fn activation_binder(bus: Arc<EventBus>) -> Arc<crate::ActivationBinder> {
    Arc::new(
        move |scope: &ActivationScope, capabilities: &ActivationCapabilities| {
            capabilities
                .insert(ActivationEventBus(bus.scoped(scope.clone())))
                .map_err(|error| bmux_plugin_sdk::PluginError::ServiceProtocol {
                    details: error.message,
                })
        },
    )
}

/// Take the event bus view the host supplied for a legacy author's
/// activation (in-process, or the remote view inside a dynamic plugin), or
/// `None` when there is none.
///
/// A plugin without a bus keeps running with its events disabled; it never
/// falls back to process-wide state. That is how a command of a plugin runs
/// outside a server, so it is no more than a debug record here: a server that
/// activates a plugin without a bus reports it itself.
#[must_use]
pub fn activation_event_bus(
    context: &bmux_plugin_sdk::NativeLifecycleContext,
) -> Option<Arc<EventBus>> {
    match take_activation_event_bus(&context.capabilities) {
        Ok(bus) => Some(bus),
        Err(error) => {
            switchy_log::debug!(
                plugin_id = %context.plugin_id,
                error = %error.message,
                "activation has no host event bus; this plugin's events are disabled"
            );
            None
        }
    }
}

/// The activation-scoped bus a host offers through [`activation_binder`].
pub struct ActivationEventBus(pub Arc<EventBus>);

/// Take the event bus view the host supplied for this activation: the
/// in-process view, or inside a dynamic plugin the remote view over the
/// entered instance's event port.
///
/// # Errors
/// Returns an explicit unavailable error when the host supplied no bus or
/// it was already taken. There is no process-wide fallback.
pub fn take_activation_event_bus(
    capabilities: &ActivationCapabilities,
) -> Result<Arc<EventBus>, bmux_plugin_sdk::PluginCommandError> {
    match capabilities.take::<ActivationEventBus>() {
        Ok(ActivationEventBus(bus)) => Ok(bus),
        // Inside a dynamic plugin the host serves this activation's view
        // through the serialized port of the entered instance scope.
        Err(error) => bmux_plugin_runtime::rt::events::RemoteEvents::current()
            .map(EventBus::remote)
            .ok_or(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_plugin_sdk::PluginEventKind;
    use serde::{Deserialize, Serialize, Serializer};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    struct SampleEvent {
        payload: u32,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    struct OtherEvent {
        value: String,
    }

    #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
    struct FocusSnapshot {
        focused: Option<u64>,
        revision: u64,
    }

    /// A publisher learns of subscribers of every form, and when they leave.
    #[test]
    fn observers_are_known_to_the_publisher() {
        fn waits(observers: &mut Observers) -> bool {
            let mut context = std::task::Context::from_waker(std::task::Waker::noop());
            std::future::Future::poll(std::pin::pin!(observers.joined()), &mut context).is_pending()
        }
        let bus = EventBus::new();
        let (state, events) = (
            PluginEventKind::from_static("test/observed-state"),
            PluginEventKind::from_static("test/observed-events"),
        );
        assert!(bus.observers(&state).is_err(), "nothing is registered");
        bus.register_state_channel(state.clone(), FocusSnapshot::default());
        bus.register_channel::<SampleEvent>(events.clone());
        let mut on_state = bus.observers(&state).unwrap().expect("a local bus tells");
        let mut on_events = bus.observers(&events).unwrap().expect("a local bus tells");
        assert!(!on_state.any() && waits(&mut on_state));

        let typed = bus.subscribe_state::<FocusSnapshot>(&state).unwrap();
        assert!(on_state.any() && !waits(&mut on_state));
        assert!(waits(&mut on_state), "told once");
        assert!(!on_events.any(), "of its own channel only");
        drop(typed);
        assert!(!on_state.any());

        let json = bus.subscribe_state_json(&state).unwrap();
        assert!(on_state.any() && !waits(&mut on_state));
        drop(json);
        assert!(!on_state.any());

        let typed = bus.subscribe::<SampleEvent>(&events).unwrap();
        assert!(on_events.any() && !waits(&mut on_events));
        drop(typed);
        assert!(!on_events.any());

        let json = bus.subscribe_json(&events).unwrap();
        assert!(on_events.any() && !waits(&mut on_events));
        drop(json);
        assert!(!on_events.any());
        assert!(waits(&mut on_state) && waits(&mut on_events));
    }

    /// A view keeps the retained value without a subscriber of its own.
    #[test]
    fn a_view_without_subscribers_is_not_observed() {
        let bus = EventBus::new();
        let state = PluginEventKind::from_static("test/observed-view");
        bus.register_json_state_channel(state.clone()).unwrap();
        bus.emit_json(&state, &serde_json::json!({ "focused": 1, "revision": 2 }))
            .unwrap();
        let observers = bus.observers(&state).unwrap().expect("a local bus tells");
        let subscription = bus.subscribe_state::<JsonValue>(&state).unwrap();
        assert!(observers.any());
        drop(subscription);
        assert!(!observers.any());
    }

    static JSON_EVENT_SERIALIZE_COUNT: AtomicUsize = AtomicUsize::new(0);
    static JSON_STATE_SERIALIZE_COUNT: AtomicUsize = AtomicUsize::new(0);

    #[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
    #[serde(transparent)]
    struct CountingEvent {
        value: u64,
    }

    impl Serialize for CountingEvent {
        fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            JSON_EVENT_SERIALIZE_COUNT.fetch_add(1, Ordering::SeqCst);
            serializer.serialize_u64(self.value)
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
    #[serde(transparent)]
    struct CountingSnapshot {
        value: u64,
    }

    impl Serialize for CountingSnapshot {
        fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            JSON_STATE_SERIALIZE_COUNT.fetch_add(1, Ordering::SeqCst);
            serializer.serialize_u64(self.value)
        }
    }

    macro_rules! test_payloads {
        ($($ty:ident),* $(,)?) => {
            $(impl EventPayload for $ty {
                const SCHEMA: &'static str = concat!("test.plugin/", stringify!($ty), "@1");
            })*
        };
    }

    test_payloads!(
        SampleEvent,
        OtherEvent,
        FocusSnapshot,
        CountingEvent,
        CountingSnapshot
    );

    const TEST_IFACE: PluginEventKind = PluginEventKind::from_static("test.plugin/test-events");
    const OTHER_IFACE: PluginEventKind = PluginEventKind::from_static("test.plugin/other-events");
    const STATE_IFACE: PluginEventKind = PluginEventKind::from_static("test.plugin/focus-state");

    #[switchy_async::test]
    async fn register_emit_subscribe_round_trip() {
        let bus = EventBus::new();
        let _sender = bus.register_channel::<SampleEvent>(TEST_IFACE);
        let mut subscriber = bus.subscribe::<SampleEvent>(&TEST_IFACE).unwrap();

        bus.emit(&TEST_IFACE, SampleEvent { payload: 42 }).unwrap();

        let received = subscriber.recv().await.expect("should receive event");
        assert_eq!(received.as_ref(), &SampleEvent { payload: 42 });
    }

    #[switchy_async::test]
    async fn multiple_subscribers_receive_fanout() {
        let bus = EventBus::new();
        bus.register_channel::<SampleEvent>(TEST_IFACE);

        let mut s1 = bus.subscribe::<SampleEvent>(&TEST_IFACE).unwrap();
        let mut s2 = bus.subscribe::<SampleEvent>(&TEST_IFACE).unwrap();

        let count = bus.emit(&TEST_IFACE, SampleEvent { payload: 7 }).unwrap();
        assert_eq!(count, 2, "both subscribers should be counted");

        assert_eq!(s1.recv().await.unwrap().payload, 7);
        assert_eq!(s2.recv().await.unwrap().payload, 7);
    }

    #[switchy_async::test]
    async fn broadcast_json_subscriber_receives_serialized_payload() {
        let bus = EventBus::new();
        bus.register_channel::<SampleEvent>(TEST_IFACE);
        let mut rx = bus.subscribe_json(&TEST_IFACE).unwrap();

        bus.emit(&TEST_IFACE, SampleEvent { payload: 99 }).unwrap();

        let event = rx.recv().await.unwrap();
        assert_eq!(event.interface, TEST_IFACE);
        assert_eq!(event.delivery, DeliveryMode::Broadcast);
        assert_eq!(event.payload["payload"], 99);
    }

    #[test]
    fn emit_on_unregistered_interface_errors() {
        let bus = EventBus::new();
        let result = bus.emit(&TEST_IFACE, SampleEvent { payload: 1 });
        assert!(matches!(
            result,
            Err(EventBusError::ChannelNotRegistered { .. })
        ));
    }

    #[test]
    fn subscribe_on_unregistered_interface_errors() {
        let bus = EventBus::new();
        let result = bus.subscribe::<SampleEvent>(&TEST_IFACE);
        assert!(matches!(
            result,
            Err(EventBusError::ChannelNotRegistered { .. })
        ));
    }

    #[test]
    fn payload_type_mismatch_is_detected() {
        let bus = EventBus::new();
        bus.register_channel::<SampleEvent>(TEST_IFACE);
        let result = bus.subscribe::<OtherEvent>(&TEST_IFACE);
        assert!(matches!(
            result,
            Err(EventBusError::PayloadTypeMismatch { .. })
        ));
    }

    #[switchy_async::test]
    async fn emit_with_no_subscribers_returns_zero() {
        let bus = EventBus::new();
        bus.register_channel::<SampleEvent>(TEST_IFACE);
        let count = bus.emit(&TEST_IFACE, SampleEvent { payload: 0 }).unwrap();
        assert_eq!(count, 0);
    }

    #[switchy_async::test]
    async fn independent_interfaces_do_not_interfere() {
        let bus = EventBus::new();
        bus.register_channel::<SampleEvent>(TEST_IFACE);
        bus.register_channel::<OtherEvent>(OTHER_IFACE);

        let mut sub = bus.subscribe::<OtherEvent>(&OTHER_IFACE).unwrap();
        bus.emit(&TEST_IFACE, SampleEvent { payload: 1 }).unwrap();
        bus.emit(
            &OTHER_IFACE,
            OtherEvent {
                value: "hello".to_string(),
            },
        )
        .unwrap();

        let received = sub.recv().await.unwrap();
        assert_eq!(received.value, "hello");
    }

    #[test]
    fn independent_roots_never_share_channels() {
        let a = Arc::new(EventBus::new());
        let b = Arc::new(EventBus::new());
        assert!(!a.shares_channels_with(&b));
        a.register_channel::<SampleEvent>(PluginEventKind::from_static("test.independent"));
        assert!(
            b.subscribe::<SampleEvent>(&PluginEventKind::from_static("test.independent"))
                .is_err()
        );
    }

    // ── State-channel primitive tests ───────────────────────────────

    #[switchy_async::test]
    async fn state_channel_subscribe_returns_initial_value_before_any_publish() {
        let bus = EventBus::new();
        bus.register_state_channel::<FocusSnapshot>(
            STATE_IFACE,
            FocusSnapshot {
                focused: None,
                revision: 0,
            },
        );
        let (initial, _rx) = bus.subscribe_state::<FocusSnapshot>(&STATE_IFACE).unwrap();
        assert_eq!(
            initial.as_ref(),
            &FocusSnapshot {
                focused: None,
                revision: 0,
            },
        );
    }

    #[switchy_async::test]
    async fn state_channel_replays_latest_value_to_late_subscribers() {
        let bus = EventBus::new();
        bus.register_state_channel::<FocusSnapshot>(
            STATE_IFACE,
            FocusSnapshot {
                focused: None,
                revision: 0,
            },
        );
        // Publish before anyone subscribes. Classic broadcast would
        // drop these; state channel retains them.
        bus.publish_state(
            &STATE_IFACE,
            FocusSnapshot {
                focused: Some(7),
                revision: 1,
            },
        )
        .unwrap();
        bus.publish_state(
            &STATE_IFACE,
            FocusSnapshot {
                focused: Some(8),
                revision: 2,
            },
        )
        .unwrap();

        // A subscriber arriving now should see the most recent
        // snapshot, not the initial value and not an intermediate.
        let (initial, _rx) = bus.subscribe_state::<FocusSnapshot>(&STATE_IFACE).unwrap();
        assert_eq!(
            initial.as_ref(),
            &FocusSnapshot {
                focused: Some(8),
                revision: 2,
            },
        );
    }

    #[switchy_async::test]
    async fn lazy_json_projection_serializes_state_only_when_observed() {
        JSON_STATE_SERIALIZE_COUNT.store(0, Ordering::SeqCst);
        let bus = EventBus::new();
        bus.register_state_channel::<CountingSnapshot>(STATE_IFACE, CountingSnapshot { value: 0 });
        assert_eq!(JSON_STATE_SERIALIZE_COUNT.load(Ordering::SeqCst), 0);

        bus.publish_state(&STATE_IFACE, CountingSnapshot { value: 1 })
            .unwrap();
        assert_eq!(JSON_STATE_SERIALIZE_COUNT.load(Ordering::SeqCst), 0);

        let (initial, mut rx) = bus.subscribe_state_json(&STATE_IFACE).unwrap();
        assert_eq!(initial.payload, JsonValue::from(1));
        assert_eq!(JSON_STATE_SERIALIZE_COUNT.load(Ordering::SeqCst), 1);

        bus.publish_state(&STATE_IFACE, CountingSnapshot { value: 2 })
            .unwrap();
        rx.changed().await.unwrap();
        assert_eq!(rx.borrow().payload, JsonValue::from(2));
        assert_eq!(JSON_STATE_SERIALIZE_COUNT.load(Ordering::SeqCst), 2);
    }

    #[switchy_async::test]
    async fn lazy_json_projection_serializes_broadcast_only_when_observed() {
        JSON_EVENT_SERIALIZE_COUNT.store(0, Ordering::SeqCst);
        let bus = EventBus::new();
        bus.register_channel::<CountingEvent>(TEST_IFACE);

        bus.emit(&TEST_IFACE, CountingEvent { value: 1 }).unwrap();
        assert_eq!(JSON_EVENT_SERIALIZE_COUNT.load(Ordering::SeqCst), 0);

        let mut rx = bus.subscribe_json(&TEST_IFACE).unwrap();
        bus.emit(&TEST_IFACE, CountingEvent { value: 2 }).unwrap();
        let event = rx.recv().await.unwrap();
        assert_eq!(event.payload, JsonValue::from(2));
        assert_eq!(JSON_EVENT_SERIALIZE_COUNT.load(Ordering::SeqCst), 1);
    }

    #[switchy_async::test]
    async fn state_json_subscriber_receives_initial_and_live_payloads() {
        let bus = EventBus::new();
        bus.register_state_channel::<FocusSnapshot>(
            STATE_IFACE,
            FocusSnapshot {
                focused: None,
                revision: 0,
            },
        );
        let (initial, mut rx) = bus.subscribe_state_json(&STATE_IFACE).unwrap();
        assert_eq!(initial.delivery, DeliveryMode::State);
        assert_eq!(initial.payload["revision"], 0);

        bus.publish_state(
            &STATE_IFACE,
            FocusSnapshot {
                focused: Some(12),
                revision: 1,
            },
        )
        .unwrap();

        rx.changed().await.unwrap();
        let event = rx.borrow().clone();
        assert_eq!(event.payload["focused"], 12);
        assert_eq!(event.payload["revision"], 1);
    }

    #[switchy_async::test]
    async fn state_channel_pushes_live_updates_to_existing_subscribers() {
        let bus = EventBus::new();
        bus.register_state_channel::<FocusSnapshot>(
            STATE_IFACE,
            FocusSnapshot {
                focused: None,
                revision: 0,
            },
        );
        let (_initial, mut rx) = bus.subscribe_state::<FocusSnapshot>(&STATE_IFACE).unwrap();
        bus.publish_state(
            &STATE_IFACE,
            FocusSnapshot {
                focused: Some(1),
                revision: 1,
            },
        )
        .unwrap();
        rx.changed().await.expect("watch should fire");
        let snapshot = rx.borrow().clone();
        assert_eq!(
            snapshot.as_ref(),
            &FocusSnapshot {
                focused: Some(1),
                revision: 1,
            },
        );
    }

    #[test]
    fn emit_on_state_channel_errors_with_delivery_mismatch() {
        let bus = EventBus::new();
        bus.register_state_channel::<FocusSnapshot>(
            STATE_IFACE,
            FocusSnapshot {
                focused: None,
                revision: 0,
            },
        );
        let err = bus
            .emit(
                &STATE_IFACE,
                FocusSnapshot {
                    focused: Some(1),
                    revision: 1,
                },
            )
            .expect_err("emit on state channel must fail");
        match err {
            EventBusError::ChannelDeliveryMismatch {
                expected, actual, ..
            } => {
                assert_eq!(expected, DeliveryMode::Broadcast);
                assert_eq!(actual, DeliveryMode::State);
            }
            other => panic!("expected delivery mismatch, got {other:?}"),
        }
    }

    #[test]
    fn publish_state_on_broadcast_channel_errors_with_delivery_mismatch() {
        let bus = EventBus::new();
        bus.register_channel::<SampleEvent>(TEST_IFACE);
        let err = bus
            .publish_state(&TEST_IFACE, SampleEvent { payload: 1 })
            .expect_err("publish_state on broadcast channel must fail");
        match err {
            EventBusError::ChannelDeliveryMismatch {
                expected, actual, ..
            } => {
                assert_eq!(expected, DeliveryMode::State);
                assert_eq!(actual, DeliveryMode::Broadcast);
            }
            other => panic!("expected delivery mismatch, got {other:?}"),
        }
    }

    #[switchy_async::test]
    async fn registration_wait_is_event_driven_and_validates_delivery() {
        use std::future::Future;
        let bus = EventBus::new();
        let kind = TEST_IFACE;
        let waiting = bus.subscribe_when_registered::<SampleEvent>(&kind);
        switchy_async::pin!(waiting);
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(
                waiting.as_mut().poll(cx).is_pending()
            ))
            .await
        );
        bus.register_channel::<SampleEvent>(kind.clone());
        let _receiver = waiting.await.unwrap();
        bus.register_state_channel(kind.clone(), 1_u64);
        assert!(matches!(
            bus.subscribe_when_registered::<u64>(&kind).await,
            Err(EventBusError::ChannelDeliveryMismatch { .. })
        ));
    }

    #[test]
    fn subscribe_state_on_broadcast_channel_errors_with_delivery_mismatch() {
        let bus = EventBus::new();
        bus.register_channel::<SampleEvent>(TEST_IFACE);
        let err = bus
            .subscribe_state::<SampleEvent>(&TEST_IFACE)
            .expect_err("subscribe_state on broadcast channel must fail");
        assert!(matches!(err, EventBusError::ChannelDeliveryMismatch { .. }));
    }

    #[test]
    fn subscribe_on_state_channel_errors_with_delivery_mismatch() {
        let bus = EventBus::new();
        bus.register_state_channel::<FocusSnapshot>(
            STATE_IFACE,
            FocusSnapshot {
                focused: None,
                revision: 0,
            },
        );
        let err = bus
            .subscribe::<FocusSnapshot>(&STATE_IFACE)
            .expect_err("subscribe on state channel must fail");
        assert!(matches!(err, EventBusError::ChannelDeliveryMismatch { .. }));
    }

    #[test]
    fn state_channel_payload_type_mismatch_is_detected() {
        let bus = EventBus::new();
        bus.register_state_channel::<FocusSnapshot>(
            STATE_IFACE,
            FocusSnapshot {
                focused: None,
                revision: 0,
            },
        );
        let err = bus
            .subscribe_state::<SampleEvent>(&STATE_IFACE)
            .expect_err("wrong payload type should fail");
        assert!(matches!(err, EventBusError::PayloadTypeMismatch { .. }));
    }

    // ── Activation-scoped views ─────────────────────────────────────

    fn activation() -> bmux_plugin_runtime::ActivationScope {
        let instance = bmux_plugin_runtime::InstanceScope::new(
            bmux_plugin_runtime::PluginRuntimeScopeId::from_uuid(switchy_uuid::Uuid::new_v4()),
        );
        instance
            .begin_activation(bmux_plugin_runtime::PluginConcurrencyConfig::Concurrent)
            .expect("activation")
    }

    #[switchy_async::test]
    async fn scoped_view_shares_channels_and_releases_its_registrations_on_drop() {
        let root = Arc::new(EventBus::new());
        let view = root.scoped(activation());
        assert!(view.shares_channels_with(&root));
        view.register_channel::<SampleEvent>(TEST_IFACE);
        let mut sub = root.subscribe::<SampleEvent>(&TEST_IFACE).unwrap();
        view.emit(&TEST_IFACE, SampleEvent { payload: 3 }).unwrap();
        assert_eq!(sub.recv().await.unwrap().payload, 3);
        drop(view);
        assert!(matches!(
            root.subscribe::<SampleEvent>(&TEST_IFACE),
            Err(EventBusError::ChannelNotRegistered { .. })
        ));
        assert!(sub.recv().await.is_err(), "owner drop closes the channel");
    }

    #[test]
    fn closed_scope_rejects_operations_and_releases_registrations() {
        let scope = activation();
        let root = Arc::new(EventBus::new());
        let view = root.scoped(scope.clone());
        view.register_state_channel::<FocusSnapshot>(STATE_IFACE, FocusSnapshot::default());
        scope.close().unwrap();
        assert!(matches!(
            view.publish_state(&STATE_IFACE, FocusSnapshot::default()),
            Err(EventBusError::Closed)
        ));
        assert!(matches!(
            view.subscribe_state::<FocusSnapshot>(&STATE_IFACE),
            Err(EventBusError::Closed)
        ));
        assert!(root.subscribe_state::<FocusSnapshot>(&STATE_IFACE).is_err());
        view.register_channel::<SampleEvent>(TEST_IFACE);
        assert!(
            root.subscribe::<SampleEvent>(&TEST_IFACE).is_err(),
            "a closed view admits no registration"
        );
    }

    #[test]
    fn owner_never_removes_a_newer_registration() {
        let root = Arc::new(EventBus::new());
        let first = root.scoped(activation());
        let second = root.scoped(activation());
        first.register_channel::<SampleEvent>(TEST_IFACE);
        second.register_channel::<SampleEvent>(TEST_IFACE);
        drop(first);
        assert!(root.subscribe::<SampleEvent>(&TEST_IFACE).is_ok());
        drop(second);
        assert!(root.subscribe::<SampleEvent>(&TEST_IFACE).is_err());
    }

    #[test]
    fn activation_binder_offers_each_activation_its_own_view() {
        let root = Arc::new(EventBus::new());
        let binder = activation_binder(Arc::clone(&root));
        let take = |scope: &bmux_plugin_runtime::ActivationScope| {
            let capabilities = ActivationCapabilities::default();
            binder(scope, &capabilities).unwrap();
            let bus = take_activation_event_bus(&capabilities).unwrap();
            assert!(take_activation_event_bus(&capabilities).is_err());
            bus
        };
        let (a, b) = (take(&activation()), take(&activation()));
        assert!(!Arc::ptr_eq(&a, &b));
        assert!(a.shares_channels_with(&root) && b.shares_channels_with(&root));
        assert!(take_activation_event_bus(&ActivationCapabilities::default()).is_err());
    }

    // ── Typed and serialized across one schema ──────────────────────

    #[switchy_async::test]
    async fn typed_channel_serves_schema_checked_serialized_subscribers() {
        let bus = EventBus::new();
        bus.register_channel::<SampleEvent>(TEST_IFACE);
        let mut json = bus
            .subscribe_json_checked(&TEST_IFACE, Some(SampleEvent::SCHEMA))
            .unwrap();
        assert!(matches!(
            bus.subscribe_json_checked(&TEST_IFACE, Some(OtherEvent::SCHEMA)),
            Err(EventBusError::PayloadTypeMismatch { .. })
        ));
        bus.emit(&TEST_IFACE, SampleEvent { payload: 5 }).unwrap();
        assert_eq!(json.recv().await.unwrap().payload["payload"], 5);
        // Serialized publication decodes as the channel's type.
        let mut typed = bus.subscribe::<SampleEvent>(&TEST_IFACE).unwrap();
        assert!(
            bus.emit_json(&TEST_IFACE, &serde_json::json!({ "payload": 6 }))
                .unwrap()
        );
        assert_eq!(typed.recv().await.unwrap().payload, 6);
        assert!(matches!(
            bus.emit_json(&TEST_IFACE, &serde_json::json!({ "other": true })),
            Err(EventBusBytesError::Decode(_))
        ));
    }

    #[switchy_async::test]
    async fn serialized_registration_serves_typed_subscribers_of_its_schema() {
        let bus = Arc::new(EventBus::new());
        bus.register_serialized(TEST_IFACE, SampleEvent::SCHEMA, false, b"")
            .unwrap();
        let mut first = bus.subscribe::<SampleEvent>(&TEST_IFACE).unwrap();
        let mut second = bus.subscribe::<SampleEvent>(&TEST_IFACE).unwrap();
        bus.emit_from_bytes(&TEST_IFACE, br#"{"payload":1}"#)
            .unwrap();
        bus.emit(&TEST_IFACE, SampleEvent { payload: 2 }).unwrap();
        for receiver in [&mut first, &mut second] {
            assert_eq!(receiver.recv().await.unwrap().payload, 1);
            assert_eq!(receiver.recv().await.unwrap().payload, 2);
        }
        // The schema decides, never the payload's shape.
        for result in [
            bus.subscribe::<OtherEvent>(&TEST_IFACE).map(drop),
            bus.subscribe::<JsonValue>(&TEST_IFACE).map(drop),
        ] {
            assert!(matches!(
                result,
                Err(EventBusError::PayloadTypeMismatch { .. })
            ));
        }
        // A payload a typed subscriber cannot decode reaches no one.
        let mut json = bus.subscribe_json(&TEST_IFACE).unwrap();
        assert!(matches!(
            bus.emit_from_bytes(&TEST_IFACE, br#"{"payload":"x"}"#),
            Err(EventBusBytesError::Bus(
                EventBusError::PayloadRejected { .. }
            ))
        ));
        bus.emit(&TEST_IFACE, SampleEvent { payload: 3 }).unwrap();
        assert_eq!(first.recv().await.unwrap().payload, 3);
        assert_eq!(json.recv().await.unwrap().payload["payload"], 3);
    }

    #[switchy_async::test]
    async fn serialized_state_registration_replays_latest_to_typed_subscribers() {
        let bus = Arc::new(EventBus::new());
        let initial = serde_json::to_vec(&FocusSnapshot {
            focused: Some(1),
            revision: 1,
        })
        .unwrap();
        bus.register_serialized(STATE_IFACE, FocusSnapshot::SCHEMA, true, &initial)
            .unwrap();
        let (current, mut updates) = bus.subscribe_state::<FocusSnapshot>(&STATE_IFACE).unwrap();
        assert_eq!(current.revision, 1);
        bus.publish_state(
            &STATE_IFACE,
            FocusSnapshot {
                focused: Some(2),
                revision: 2,
            },
        )
        .unwrap();
        updates.changed().await.unwrap();
        assert_eq!(updates.borrow().revision, 2);
        let (late, _) = bus.subscribe_state::<FocusSnapshot>(&STATE_IFACE).unwrap();
        assert_eq!(late.focused, Some(2), "a late subscriber sees the latest");
        let (json, _) = bus.subscribe_state_json(&STATE_IFACE).unwrap();
        assert_eq!(json.payload["revision"], 2);
    }

    #[test]
    fn binary_payloads_keep_their_raw_publication_form() {
        let bus = Arc::new(EventBus::new());
        bus.register_serialized(STATE_IFACE, EVENT_BYTES_SCHEMA, true, b"")
            .unwrap();
        bus.emit_from_bytes(&STATE_IFACE, &[0xff, 0, 7]).unwrap();
        let (current, _) = bus.subscribe_state::<EventBytes>(&STATE_IFACE).unwrap();
        assert_eq!(current.0, vec![0xff, 0, 7]);
    }

    // ── A dynamic plugin's remote bus ───────────────────────────────

    struct RemotePair {
        root: Arc<EventBus>,
        scope: bmux_plugin_runtime::ActivationScope,
        remote: Arc<EventBus>,
        host: &'static bmux_plugin_runtime::rt::host::PlugRtHost,
    }

    const REMOTE_INSTANCE: u64 = 41;

    /// A host bus whose activation view is served over a real plug-rt
    /// table, and the remote bus a dynamic plugin builds on it.
    fn remote_pair() -> RemotePair {
        let host = bmux_plugin_runtime::rt::host::PlugRtHost::new(
            switchy_async::runtime::Handle::current(),
            "test.event-bus",
        );
        let client: &'static bmux_plugin_runtime::rt::guest::Client = Box::leak(Box::new(
            unsafe { bmux_plugin_runtime::rt::guest::Client::adopt(host.table()) }
                .expect("valid host table"),
        ));
        let root = Arc::new(EventBus::new());
        let scope = activation();
        host.bind_scope_events(
            REMOTE_INSTANCE,
            Arc::new(remote::BusScopeEvents(root.scoped(scope.clone()))),
        );
        let remote = EventBus::remote(client.events(REMOTE_INSTANCE));
        RemotePair {
            root,
            scope,
            remote,
            host,
        }
    }

    async fn next<T: Clone>(receiver: &mut broadcast::Receiver<T>) -> T {
        switchy_async::time::timeout(std::time::Duration::from_secs(5), receiver.recv())
            .await
            .expect("event within the deadline")
            .expect("open channel")
    }

    async fn changed<T: Send + Sync>(receiver: &mut watch::Receiver<T>) {
        switchy_async::time::timeout(std::time::Duration::from_secs(5), receiver.changed())
            .await
            .expect("change within the deadline")
            .expect("open channel");
    }

    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn remote_typed_broadcast_fans_out_in_both_directions() {
        let pair = remote_pair();
        let sender = pair.remote.register_channel::<SampleEvent>(TEST_IFACE);
        let mut host_typed = pair.root.subscribe::<SampleEvent>(&TEST_IFACE).unwrap();
        let mut host_json = pair.root.subscribe_json(&TEST_IFACE).unwrap();
        let mut remote_typed = pair.remote.subscribe::<SampleEvent>(&TEST_IFACE).unwrap();
        pair.remote
            .emit(&TEST_IFACE, SampleEvent { payload: 1 })
            .unwrap();
        pair.root
            .emit(&TEST_IFACE, SampleEvent { payload: 2 })
            .unwrap();
        for expected in [1, 2] {
            assert_eq!(next(&mut host_typed).await.payload, expected);
            assert_eq!(next(&mut host_json).await.payload["payload"], expected);
            assert_eq!(next(&mut remote_typed).await.payload, expected);
        }
        // The sender a registration returns publishes to the host too.
        sender.send(Arc::new(SampleEvent { payload: 3 })).unwrap();
        assert_eq!(next(&mut host_typed).await.payload, 3);
    }

    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn host_state_replays_latest_to_remote_typed_subscribers() {
        let pair = remote_pair();
        pair.root
            .register_state_channel(STATE_IFACE, FocusSnapshot::default());
        pair.root
            .publish_state(
                &STATE_IFACE,
                FocusSnapshot {
                    focused: Some(1),
                    revision: 1,
                },
            )
            .unwrap();
        let (current, mut updates) = pair
            .remote
            .subscribe_state::<FocusSnapshot>(&STATE_IFACE)
            .unwrap();
        assert_eq!(current.revision, 1, "a new subscriber sees the latest");
        pair.remote
            .publish_state(
                &STATE_IFACE,
                FocusSnapshot {
                    focused: Some(2),
                    revision: 2,
                },
            )
            .unwrap();
        changed(&mut updates).await;
        assert_eq!(updates.borrow().revision, 2);
        let (host_current, _) = pair
            .root
            .subscribe_state::<FocusSnapshot>(&STATE_IFACE)
            .unwrap();
        assert_eq!(host_current.revision, 2);
    }

    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn remote_registrations_belong_to_the_activation() {
        let pair = remote_pair();
        let state = pair.remote.register_state_channel(
            STATE_IFACE,
            FocusSnapshot {
                focused: Some(4),
                revision: 4,
            },
        );
        let (current, mut host_updates) = pair
            .root
            .subscribe_state::<FocusSnapshot>(&STATE_IFACE)
            .unwrap();
        assert_eq!(current.revision, 4, "registered with its initial value");
        state.send_replace(Arc::new(FocusSnapshot {
            focused: None,
            revision: 5,
        }));
        changed(&mut host_updates).await;
        assert_eq!(host_updates.borrow().revision, 5);
        pair.scope.close().unwrap();
        assert!(matches!(
            pair.remote
                .publish_state(&STATE_IFACE, FocusSnapshot::default()),
            Err(EventBusError::Closed)
        ));
        assert!(matches!(
            pair.remote.subscribe_state::<FocusSnapshot>(&STATE_IFACE),
            Err(EventBusError::Closed)
        ));
        assert!(matches!(
            pair.root.subscribe_state::<FocusSnapshot>(&STATE_IFACE),
            Err(EventBusError::ChannelNotRegistered { .. })
        ));
        pair.host.unbind_scope(REMOTE_INSTANCE);
    }

    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn remote_schema_and_delivery_mismatches_are_errors() {
        let pair = remote_pair();
        pair.root.register_channel::<SampleEvent>(TEST_IFACE);
        assert!(matches!(
            pair.remote.subscribe::<OtherEvent>(&TEST_IFACE),
            Err(EventBusError::PayloadTypeMismatch { .. })
        ));
        assert!(matches!(
            pair.remote.emit(
                &TEST_IFACE,
                OtherEvent {
                    value: String::new()
                }
            ),
            Err(EventBusError::PayloadTypeMismatch { .. })
        ));
        assert!(matches!(
            pair.remote.subscribe_state::<SampleEvent>(&TEST_IFACE),
            Err(EventBusError::ChannelDeliveryMismatch {
                expected: DeliveryMode::State,
                actual: DeliveryMode::Broadcast,
                ..
            })
        ));
        assert!(matches!(
            pair.remote.subscribe::<SampleEvent>(&OTHER_IFACE),
            Err(EventBusError::ChannelNotRegistered { .. })
        ));
    }

    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn remote_registration_wait_wakes_on_host_registration() {
        use std::future::Future;
        let pair = remote_pair();
        let remote = Arc::clone(&pair.remote);
        let kind = STATE_IFACE;
        let waiting = remote.subscribe_state_when_registered::<FocusSnapshot>(&kind);
        switchy_async::pin!(waiting);
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(
                waiting.as_mut().poll(cx).is_pending()
            ))
            .await
        );
        pair.root.register_state_channel(
            STATE_IFACE,
            FocusSnapshot {
                focused: Some(9),
                revision: 9,
            },
        );
        let (current, _) = switchy_async::time::timeout(std::time::Duration::from_secs(5), waiting)
            .await
            .expect("woken by the registration")
            .unwrap();
        assert_eq!(current.revision, 9);
    }
}
