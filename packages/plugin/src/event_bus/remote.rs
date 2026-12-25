//! The event bus across the dynamic-library boundary.
//!
//! The host serves an activation's scoped bus view as a serialized event port
//! ([`BusScopeEvents`], bound per instance through the plug-rt table). Inside
//! a dynamic plugin a remote [`EventBus`] forwards every operation to that
//! port: registrations are made on the host (owned by the activation), typed
//! values cross in serialized form with their payload schema, which the host
//! checks against the channel's, and subscription items cross as one JSON
//! wire event each. Subscriptions are host resources of the instance scope:
//! they are polled with real wakers by plug-rt tasks that the activation
//! owns, and released with the activation. A sender returned by a typed
//! registration is drained by such a task too, so its sends reach the host.
use super::{
    DEFAULT_EVENT_BUS_CAPACITY, DeliveryMode, EventBus, EventBusBytesError, EventBusError,
    EventBusResult, JsonPluginEvent, rejected,
};
use bmux_plugin_runtime::rt::{
    self,
    events::{
        EventPortError, EventStream, RemoteEvents, RemoteSubscription, ScopeEvents, SubscribeMode,
    },
};
use bmux_plugin_sdk::{EventPayload, PluginEventKind};
use switchy_async::sync::{broadcast, watch};
use switchy_thread::sync::Arc;

fn encode(event: &JsonPluginEvent) -> Option<Vec<u8>> {
    bmux_plugin_sdk::abi::host_events::encode_event(
        event.delivery == DeliveryMode::State,
        &event.payload,
    )
}

fn decode(interface: &PluginEventKind, bytes: &[u8]) -> Option<JsonPluginEvent> {
    let (state, payload) = bmux_plugin_sdk::abi::host_events::decode_event(bytes)?;
    Some(JsonPluginEvent {
        interface: interface.clone(),
        delivery: if state {
            DeliveryMode::State
        } else {
            DeliveryMode::Broadcast
        },
        payload,
    })
}

/// Restore the bus error a port refusal stands for. `delivery` is the
/// caller's API, `schema` the caller's payload schema.
fn port_error(
    error: EventPortError,
    interface: &PluginEventKind,
    delivery: Option<DeliveryMode>,
    schema: Option<&str>,
) -> EventBusError {
    let interface_name = || interface.as_str().to_string();
    match error {
        EventPortError::Closed => EventBusError::Closed,
        EventPortError::NotRegistered => EventBusError::ChannelNotRegistered {
            interface: interface_name(),
        },
        EventPortError::SchemaMismatch => EventBusError::PayloadTypeMismatch {
            interface: interface_name(),
            expected: "the host channel's (a different) schema".to_string(),
            actual: schema.unwrap_or_default().to_string(),
        },
        EventPortError::DeliveryMismatch => delivery.map_or_else(
            || EventBusError::Remote(error.to_string()),
            |expected| EventBusError::ChannelDeliveryMismatch {
                interface: interface_name(),
                expected,
                actual: expected.other(),
            },
        ),
        other @ (EventPortError::Unsupported | EventPortError::Rejected(_)) => {
            EventBusError::Remote(other.to_string())
        }
    }
}

/// Spawn `task` inside the port's instance scope, so the activation owns it
/// and teardown stops it even when the caller is outside the scope.
fn spawn<F>(remote: &RemoteEvents, name: &str, task: F)
where
    F: Future<Output = ()> + Send + 'static,
{
    let _scope = rt::enter_instance(remote.scope());
    drop(rt::spawn_named(name, task));
}

/// Register `interface` on the host with `T`'s schema: a state channel
/// seeded with `initial` when one is given, else a broadcast channel.
pub(super) fn register<T: EventPayload>(
    remote: &RemoteEvents,
    interface: &PluginEventKind,
    initial: Option<&T>,
) -> EventBusResult<()> {
    let initial = initial
        .map(T::to_wire)
        .transpose()
        .map_err(|reason| rejected(interface, reason))?;
    remote
        .register(
            interface.as_str(),
            T::SCHEMA,
            initial.is_some(),
            initial.as_deref().unwrap_or_default(),
        )
        .map_err(|error| port_error(error, interface, None, Some(T::SCHEMA)))
}

fn report_registration(interface: &PluginEventKind, result: EventBusResult<()>) {
    if let Err(error) = result {
        switchy_log::warn!(
            interface = interface.as_str(),
            %error,
            "remote event channel registration refused"
        );
    }
}

fn report_publish(interface: &PluginEventKind, error: &EventBusError) {
    switchy_log::debug!(interface = interface.as_str(), %error, "remote publish failed");
}

/// A broadcast registration on the host. Sends on the returned sender are
/// published to the host by a task the activation owns.
pub(super) fn register_channel<E: EventPayload>(
    remote: &RemoteEvents,
    interface: PluginEventKind,
    capacity: usize,
) -> broadcast::Sender<Arc<E>> {
    report_registration(&interface, register::<E>(remote, &interface, None));
    let (sender, mut receiver) = broadcast::channel::<Arc<E>>(capacity);
    let port = remote.clone();
    spawn(remote, "event-bus.remote-publisher", async move {
        loop {
            match receiver.recv().await {
                Ok(event) => match emit(&port, &interface, event.as_ref()) {
                    Err(EventBusError::Closed) => return,
                    Err(error) => report_publish(&interface, &error),
                    Ok(()) => {}
                },
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                // Every sender is gone: nothing more can be published.
                Err(broadcast::error::RecvError::Closed) => return,
            }
        }
    });
    sender
}

/// A state registration on the host seeded with `initial`. Values sent on
/// the returned sender are published to the host by a task the activation
/// owns.
pub(super) fn register_state_channel<T: EventPayload>(
    remote: &RemoteEvents,
    interface: PluginEventKind,
    initial: T,
) -> watch::Sender<Arc<T>> {
    report_registration(&interface, register(remote, &interface, Some(&initial)));
    let (sender, mut receiver) = watch::channel(Arc::new(initial));
    let port = remote.clone();
    spawn(remote, "event-bus.remote-state-publisher", async move {
        while receiver.changed().await.is_ok() {
            let value = receiver.borrow_and_update().clone();
            match emit(&port, &interface, value.as_ref()) {
                Err(EventBusError::Closed) => return,
                Err(error) => report_publish(&interface, &error),
                Ok(()) => {}
            }
        }
    });
    sender
}

/// Publish one typed value (broadcast or state) on the host, checked
/// against the channel's schema there.
pub(super) fn emit<E: EventPayload>(
    remote: &RemoteEvents,
    interface: &PluginEventKind,
    value: &E,
) -> EventBusResult<()> {
    let bytes = value
        .to_wire()
        .map_err(|reason| rejected(interface, reason))?;
    remote
        .publish(interface.as_str(), Some(E::SCHEMA), &bytes)
        .map_err(|error| match error {
            EventPortError::Rejected(reason) => rejected(interface, reason),
            error => port_error(error, interface, None, Some(E::SCHEMA)),
        })
}

/// Serialized publication. As in-process, an untyped payload for a kind
/// nobody registered is dropped (`Ok(false)`).
pub(super) fn publish(
    remote: &RemoteEvents,
    interface: &PluginEventKind,
    schema: Option<&str>,
    payload: &[u8],
) -> Result<bool, EventBusBytesError> {
    match remote.publish(interface.as_str(), schema, payload) {
        Ok(()) => Ok(true),
        Err(EventPortError::NotRegistered) if schema.is_none() => Ok(false),
        Err(EventPortError::Rejected(reason)) => Err(EventBusBytesError::Decode(reason)),
        Err(error) => Err(EventBusBytesError::Bus(port_error(
            error, interface, None, schema,
        ))),
    }
}

fn open(
    remote: &RemoteEvents,
    interface: &PluginEventKind,
    schema: Option<&str>,
    delivery: DeliveryMode,
) -> EventBusResult<RemoteSubscription> {
    let mode = match delivery {
        DeliveryMode::Broadcast => SubscribeMode::Broadcast,
        DeliveryMode::State => SubscribeMode::State,
    };
    remote
        .subscribe(interface.as_str(), schema, mode)
        .map_err(|error| port_error(error, interface, Some(delivery), schema))
}

/// Forward a host broadcast subscription into a local channel, converting
/// each wire event with `convert` (events it refuses are logged and
/// skipped). The forwarder ends, releasing the host subscription, when every
/// local receiver is gone or the host ends the stream.
fn forward_broadcast<T, F>(
    remote: &RemoteEvents,
    interface: &PluginEventKind,
    mut subscription: RemoteSubscription,
    convert: F,
) -> broadcast::Receiver<T>
where
    T: Clone + Send + Sync + 'static,
    F: Fn(JsonPluginEvent) -> Result<T, String> + Send + 'static,
{
    let (sender, receiver) = broadcast::channel(DEFAULT_EVENT_BUS_CAPACITY);
    let kind = interface.clone();
    spawn(remote, "event-bus.remote-subscription", async move {
        loop {
            switchy_async::select! {
                // Every local receiver is gone: release the host subscription.
                () = sender.closed() => return,
                next = subscription.next() => {
                    let Some(bytes) = next else { return };
                    let Some(event) = decode(&kind, &bytes) else { continue };
                    match convert(event) {
                        Ok(value) => { let _ = sender.send(value); }
                        Err(reason) => switchy_log::warn!(
                            interface = kind.as_str(),
                            %reason,
                            "remote event does not decode as its payload type"
                        ),
                    }
                }
            }
        }
    });
    receiver
}

/// Forward a host state subscription: its first item (the retained value,
/// ready at once) becomes the current value, later ones replace it.
fn forward_state<T, F>(
    remote: &RemoteEvents,
    interface: &PluginEventKind,
    mut subscription: RemoteSubscription,
    convert: F,
) -> EventBusResult<(Arc<T>, watch::Receiver<Arc<T>>)>
where
    T: Send + Sync + 'static,
    F: Fn(JsonPluginEvent) -> Result<T, String> + Send + 'static,
{
    // The host's state stream yields its retained value immediately.
    let first = match subscription
        .poll_next(&mut std::task::Context::from_waker(std::task::Waker::noop()))
    {
        std::task::Poll::Ready(Some(bytes)) => decode(interface, &bytes),
        _ => None,
    }
    .ok_or_else(|| EventBusError::Remote("state channel delivered no current value".into()))?;
    let current = Arc::new(convert(first).map_err(|reason| rejected(interface, reason))?);
    let (sender, receiver) = watch::channel(Arc::clone(&current));
    let kind = interface.clone();
    spawn(remote, "event-bus.remote-state", async move {
        loop {
            switchy_async::select! {
                () = sender.closed() => return,
                next = subscription.next() => {
                    let Some(bytes) = next else { return };
                    let Some(event) = decode(&kind, &bytes) else { continue };
                    match convert(event) {
                        Ok(value) => { sender.send_replace(Arc::new(value)); }
                        Err(reason) => switchy_log::warn!(
                            interface = kind.as_str(),
                            %reason,
                            "remote state does not decode as its payload type"
                        ),
                    }
                }
            }
        }
    });
    Ok((current, receiver))
}

fn typed<T: EventPayload>(event: &JsonPluginEvent) -> Result<T, String> {
    T::deserialize(&event.payload).map_err(|error| error.to_string())
}

pub(super) fn subscribe<E: EventPayload>(
    remote: &RemoteEvents,
    interface: &PluginEventKind,
) -> EventBusResult<broadcast::Receiver<Arc<E>>> {
    let subscription = open(remote, interface, Some(E::SCHEMA), DeliveryMode::Broadcast)?;
    Ok(forward_broadcast(
        remote,
        interface,
        subscription,
        |event| typed::<E>(&event).map(Arc::new),
    ))
}

pub(super) fn subscribe_state<T: EventPayload>(
    remote: &RemoteEvents,
    interface: &PluginEventKind,
) -> EventBusResult<(Arc<T>, watch::Receiver<Arc<T>>)> {
    let subscription = open(remote, interface, Some(T::SCHEMA), DeliveryMode::State)?;
    forward_state(remote, interface, subscription, |event| typed::<T>(&event))
}

pub(super) fn subscribe_json(
    remote: &RemoteEvents,
    interface: &PluginEventKind,
    schema: Option<&str>,
) -> EventBusResult<broadcast::Receiver<Arc<JsonPluginEvent>>> {
    let subscription = open(remote, interface, schema, DeliveryMode::Broadcast)?;
    Ok(forward_broadcast(
        remote,
        interface,
        subscription,
        |event| Ok(Arc::new(event)),
    ))
}

pub(super) fn subscribe_state_json(
    remote: &RemoteEvents,
    interface: &PluginEventKind,
    schema: Option<&str>,
) -> EventBusResult<(Arc<JsonPluginEvent>, watch::Receiver<Arc<JsonPluginEvent>>)> {
    let subscription = open(remote, interface, schema, DeliveryMode::State)?;
    forward_state(remote, interface, subscription, Ok)
}

/// Retry `subscribe` until the host has the channel, woken by the host's
/// registration changes rather than polling. The change stream is opened
/// before the first attempt, so a registration in between is not missed.
pub(super) async fn subscribe_when_registered<R>(
    remote: &RemoteEvents,
    interface: &PluginEventKind,
    subscribe: impl Fn() -> EventBusResult<R>,
) -> EventBusResult<R> {
    let mut changes = remote
        .subscribe("", None, SubscribeMode::Registrations)
        .map_err(|error| port_error(error, interface, None, None))?;
    loop {
        match subscribe() {
            Err(EventBusError::ChannelNotRegistered { .. }) => {
                // The first item is the current registration set; later
                // ones are changes. The stream ends with the activation.
                if changes.next().await.is_none() {
                    return Err(EventBusError::Closed);
                }
            }
            result => return result,
        }
    }
}

/// The host side: one activation's scoped bus view served as a serialized
/// event port for a dynamic plugin instance.
pub struct BusScopeEvents(pub Arc<EventBus>);

fn host_error(error: &EventBusError) -> EventPortError {
    match error {
        EventBusError::Closed => EventPortError::Closed,
        EventBusError::ChannelNotRegistered { .. } => EventPortError::NotRegistered,
        EventBusError::PayloadTypeMismatch { .. } => EventPortError::SchemaMismatch,
        EventBusError::ChannelDeliveryMismatch { .. } => EventPortError::DeliveryMismatch,
        other => EventPortError::Rejected(other.to_string()),
    }
}

impl ScopeEvents for BusScopeEvents {
    fn register(
        &self,
        kind: &str,
        schema: &str,
        state: bool,
        initial: &[u8],
    ) -> Result<(), EventPortError> {
        self.0
            .register_serialized(
                PluginEventKind::from(kind.to_string()),
                schema,
                state,
                initial,
            )
            .map_err(|error| host_error(&error))
    }

    fn publish(
        &self,
        kind: &str,
        schema: Option<&str>,
        payload: &[u8],
    ) -> Result<(), EventPortError> {
        // A remote publisher learns about an absent channel, which the
        // in-process serialized surface drops silently.
        match self
            .0
            .publish_serialized(&PluginEventKind::from(kind.to_string()), schema, payload)
        {
            Ok(true) => Ok(()),
            Ok(false) => Err(EventPortError::NotRegistered),
            Err(EventBusBytesError::Bus(error)) => Err(host_error(&error)),
            Err(EventBusBytesError::Decode(reason)) => Err(EventPortError::Rejected(reason)),
        }
    }

    fn subscribe(
        &self,
        kind: &str,
        schema: Option<&str>,
        mode: SubscribeMode,
    ) -> Result<Box<dyn EventStream>, EventPortError> {
        let interface = PluginEventKind::from(kind.to_string());
        let refused = |error: EventBusError| host_error(&error);
        match mode {
            SubscribeMode::Broadcast => {
                let receiver = self
                    .0
                    .subscribe_json_checked(&interface, schema)
                    .map_err(refused)?;
                Ok(rt::events::broadcast_stream(receiver, |event| {
                    encode(&event)
                }))
            }
            SubscribeMode::State => {
                let (_, receiver) = self
                    .0
                    .subscribe_state_json_checked(&interface, schema)
                    .map_err(refused)?;
                Ok(rt::events::watch_stream(receiver, |event| encode(&event)))
            }
            SubscribeMode::Registrations => {
                let receiver = self.0.registration_changes().map_err(refused)?;
                Ok(rt::events::watch_stream(receiver, |()| Some(Vec::new())))
            }
        }
    }
}

/// An in-process host-service subscription: each event's JSON payload.
struct PayloadStream(Box<dyn EventStream>);
impl bmux_plugin_sdk::HostEventStream for PayloadStream {
    fn poll_next(&mut self, cx: &mut std::task::Context<'_>) -> std::task::Poll<Option<Vec<u8>>> {
        self.0.poll_next(cx)
    }
}

fn payload(event: &JsonPluginEvent) -> Option<Vec<u8>> {
    serde_json::to_vec(&event.payload).ok()
}

fn bus_refusal(error: EventBusError) -> bmux_plugin_sdk::PluginError {
    match error {
        EventBusError::Closed => bmux_plugin_sdk::PluginError::InvocationCancelled,
        other => bmux_plugin_sdk::PluginError::ServiceProtocol {
            details: other.to_string(),
        },
    }
}

/// Register a serialized channel through `view` for
/// [`bmux_plugin_sdk::PluginHostServices::register_event_channel`]; the view's
/// activation owns it.
///
/// # Errors
/// The view's activation closed.
pub fn register_payloads(
    view: &Arc<EventBus>,
    kind: &str,
    state: bool,
) -> bmux_plugin_sdk::Result<()> {
    let kind = PluginEventKind::from(kind.to_string());
    if state {
        view.register_json_state_channel(kind)
    } else {
        view.register_json_channel(kind)
    }
    .map_err(bus_refusal)
}

/// Publish one JSON payload through `view` for
/// [`bmux_plugin_sdk::PluginHostServices::publish_event`].
///
/// # Errors
/// The view's activation closed, no channel is registered for `kind`, or the
/// payload does not decode as the channel's payload type.
pub fn publish_payload(
    view: &Arc<EventBus>,
    kind: &str,
    payload: &[u8],
) -> bmux_plugin_sdk::Result<()> {
    match view.emit_from_bytes(&PluginEventKind::from(kind.to_string()), payload) {
        Ok(true) => Ok(()),
        Ok(false) => Err(bmux_plugin_sdk::PluginError::ServiceProtocol {
            details: format!("no event channel `{kind}` is registered"),
        }),
        Err(EventBusBytesError::Bus(error)) => Err(bus_refusal(error)),
        Err(error) => Err(bmux_plugin_sdk::PluginError::ServiceProtocol {
            details: error.to_string(),
        }),
    }
}

/// Subscribe through `view` for [`bmux_plugin_sdk::PluginHostServices::subscribe_event`].
///
/// # Errors
/// The view's activation closed, or the channel is not registered.
pub fn subscribe_payloads(
    view: &Arc<EventBus>,
    kind: &str,
    state: bool,
) -> bmux_plugin_sdk::Result<bmux_plugin_sdk::HostEventSubscription> {
    let kind = PluginEventKind::from(kind.to_string());
    let refused = bus_refusal;
    let stream = if state {
        let (_, receiver) = view.subscribe_state_json(&kind).map_err(refused)?;
        rt::events::watch_stream(receiver, |event| payload(&event))
    } else {
        let receiver = view.subscribe_json(&kind).map_err(refused)?;
        rt::events::broadcast_stream(receiver, |event| payload(&event))
    };
    Ok(bmux_plugin_sdk::HostEventSubscription::new(PayloadStream(
        stream,
    )))
}
