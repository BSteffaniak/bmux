//! What the server reports to the program it runs in.
use super::{BmuxServer, EVENT_PUSH_CHANNEL_CAPACITY, Event, ServerState};
use std::collections::VecDeque;
use switchy_async::sync::broadcast;
use switchy_thread::sync::{Arc, PoisonError, RwLock};

/// Whether the host wants an event.
type Wanted = Arc<dyn Fn(&Event) -> bool + Send + Sync>;

/// Where the events for the host go. Theirs is a channel of its own, so that
/// frequent ones the host does not want push nothing out of it.
#[derive(Default)]
pub struct HostChannel(RwLock<Option<(Wanted, broadcast::Sender<Event>)>>);

impl HostChannel {
    /// Offer `event` to the host. Requests addressed to one client may carry key
    /// material and never go there, whatever the host wants.
    pub fn offer(&self, event: &Event) {
        if matches!(event, Event::DeviceSealBrokerRequest { .. }) {
            return;
        }
        let host = self.0.read().unwrap_or_else(PoisonError::into_inner);
        // Asking the host may take locks of its own, so not under this one.
        let Some((wanted, events)) = host.clone() else {
            return;
        };
        drop(host);
        if events.receiver_count() > 0 && wanted(event) {
            let _ = events.send(event.clone());
        }
    }
}

/// The events a server reports from when this was made, in order and without a
/// connection that could break: see [`BmuxServer::host_events`].
pub struct HostEvents {
    state: Arc<ServerState>,
    wanted: Wanted,
    /// Retained state as it is when the host begins to read, from then on.
    retained: Option<VecDeque<Event>>,
    events: broadcast::Receiver<Event>,
}

/// One answer of [`HostEvents::next`].
#[derive(Debug)]
pub enum HostEvent {
    Reported(Event),
    /// The host was too slow: this many events it wanted are gone.
    Missed(u64),
}

impl BmuxServer {
    /// The events that are `wanted`, from now on. They wait until the host reads
    /// them, which begins with the state the server then retains. `wanted` is
    /// asked for every event where it is reported, so it must be quick. A
    /// second call ends the first one's events.
    #[must_use]
    pub fn host_events(
        &self,
        wanted: impl Fn(&Event) -> bool + Send + Sync + 'static,
    ) -> HostEvents {
        let wanted: Wanted = Arc::new(wanted);
        let (sender, events) = broadcast::channel(EVENT_PUSH_CHANNEL_CAPACITY);
        *self
            .state
            .host_channel
            .0
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some((Arc::clone(&wanted), sender));
        HostEvents {
            state: Arc::clone(&self.state),
            wanted,
            retained: None,
            events,
        }
    }
}

impl HostEvents {
    /// The next event, or `None` when others are read instead.
    pub async fn next(&mut self) -> Option<HostEvent> {
        let retained = self.retained.get_or_insert_with(|| {
            let replayers = self.state.state_replayers();
            let events = replayers.iter().filter_map(|replay| replay());
            events.filter(|event| (self.wanted)(event)).collect()
        });
        if let Some(event) = retained.pop_front() {
            return Some(HostEvent::Reported(event));
        }
        match self.events.recv().await {
            Ok(event) => Some(HostEvent::Reported(event)),
            Err(broadcast::error::RecvError::Lagged(missed)) => Some(HostEvent::Missed(missed)),
            Err(broadcast::error::RecvError::Closed) => None,
        }
    }
}

impl Drop for HostEvents {
    fn drop(&mut self) {
        // What the host asks may hold on to all its plugins.
        let mut host = self
            .state
            .host_channel
            .0
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some((wanted, _)) = &*host
            && Arc::ptr_eq(wanted, &self.wanted)
        {
            *host = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emit_event;
    use bmux_ipc::IpcEndpoint;
    use switchy_uuid::Uuid;

    fn server() -> BmuxServer {
        BmuxServer::new(IpcEndpoint::unix_socket("host-events-test"))
    }

    fn reported(kind: impl Into<String>) -> Event {
        Event::PluginBusEvent {
            kind: kind.into(),
            payload: b"{}".to_vec(),
        }
    }

    /// The kind of what comes next, or how much is missing.
    async fn next(events: &mut HostEvents) -> String {
        match events.next().await.expect("a server") {
            HostEvent::Reported(Event::PluginBusEvent { kind, .. }) => kind,
            HostEvent::Reported(event) => format!("{event:?}"),
            HostEvent::Missed(count) => format!("missed {count}"),
        }
    }

    #[switchy_async::test]
    async fn retained_state_comes_before_what_happens_later() {
        let server = server();
        let kind = bmux_plugin_sdk::PluginEventKind::from("example.remote/list".to_string());
        let bus = server.plugin_event_bus();
        bus.register_json_state_channel(kind.clone()).unwrap();
        bus.emit_json(&kind, &serde_json::json!({ "revision": 1 }))
            .unwrap();
        server.spawn_plugin_bus_json_state_forwarder(&kind).unwrap();
        let mut events = server.host_events(|_| true);
        emit_event(&server.state, reported("example.remote/later")).unwrap();
        assert_eq!(next(&mut events).await, "example.remote/list");
        assert_eq!(next(&mut events).await, "example.remote/later");
    }

    /// A request to one client may carry key material, which no plugin may see.
    #[switchy_async::test]
    async fn a_device_seal_request_never_reaches_the_host() {
        let server = server();
        let mut events = server.host_events(|_| true);
        // It is on the channel that the host listens to.
        let mut pushed = server.state.event_broadcast.subscribe();
        for target_client_id in [Uuid::nil(), Uuid::new_v4()] {
            let request = Event::DeviceSealBrokerRequest {
                request_id: Uuid::new_v4(),
                target_client_id,
                payload: b"secret".to_vec(),
            };
            emit_event(&server.state, request).unwrap();
            assert!(matches!(
                pushed.try_recv(),
                Ok(Event::DeviceSealBrokerRequest { .. })
            ));
        }
        emit_event(&server.state, reported("after")).unwrap();
        assert_eq!(next(&mut events).await, "after");
    }

    #[switchy_async::test]
    async fn what_the_host_does_not_want_pushes_nothing_out() {
        let server = server();
        let mut events = server.host_events(
            |event| !matches!(event, Event::PluginBusEvent { kind, .. } if kind == "output"),
        );
        emit_event(&server.state, reported("before")).unwrap();
        for _ in 0..4 * EVENT_PUSH_CHANNEL_CAPACITY {
            emit_event(&server.state, reported("output")).unwrap();
        }
        emit_event(&server.state, reported("after")).unwrap();
        assert_eq!(next(&mut events).await, "before");
        assert_eq!(next(&mut events).await, "after");
    }

    #[switchy_async::test]
    async fn a_slow_host_learns_how_much_it_missed() {
        let server = server();
        let mut events = server.host_events(|_| true);
        for number in 0..EVENT_PUSH_CHANNEL_CAPACITY + 3 {
            emit_event(&server.state, reported(number.to_string())).unwrap();
        }
        assert_eq!(next(&mut events).await, "missed 3");
        assert_eq!(next(&mut events).await, "3");
    }
}
