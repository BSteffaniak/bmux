//! The host's wire-event sink as an activation port, in both packaging modes.
//!
//! A host that serves streaming clients offers each activation its
//! [`WireEventSink`] ([`offer`]). A plugin takes it with
//! [`WireEventPort::for_activation`] and uses it as a [`WireEventSink`]:
//! in process the port is the host's sink; inside a dynamic library its calls
//! reach the same sink through the plug-rt activation service
//! [`WIRE_EVENTS_SERVICE`], each answered while the call opens, so the sink
//! stays synchronous.
//!
//! A dynamic library cannot be called while the host sends, so a remote pull
//! source ([`WireEventSink::register_pull_source`]) is read one payload
//! ahead: when the plugin wakes a recipient that has nothing waiting on the
//! host, the source is read and its payload waits on the host, which the
//! host's own source hands to the sender. Once the host took it, the plugin
//! is told (a doorbell on the registration call), and a recipient woken
//! meanwhile is read again. So the source is read once per payload the host
//! sends, never ahead of a payload not yet sent: a source that computes a
//! delta from what it last returned stays consistent, as when bundled.
use std::collections::{BTreeMap, BTreeSet};
use switchy_thread::sync::{Arc, Mutex};

use bmux_ipc::Event;
use bmux_plugin_runtime::rt::services::{ScopeServices, ServiceOutcome, StreamEvents};
use bmux_plugin_sdk::definition::ActivationCapabilities;
use bmux_plugin_sdk::{WireEventSink, WireEventSinkError, WirePullSource};
use switchy_uuid::Uuid;

use crate::host_ports::{self, Route};

/// The activation service a dynamic plugin's [`WireEventPort`] reaches.
pub const WIRE_EVENTS_SERVICE: &str = "bmux.wire-events";

/// Pull payloads one dynamic activation keeps waiting on the host at once
/// (one per kind and recipient).
const MAX_STAGED_PAYLOADS: usize = 4096;

/// The host's sink, offered as an activation capability.
struct OfferedSink(Arc<dyn WireEventSink>);

/// Offer `sink` to the activation of `capabilities`.
///
/// # Errors
/// It was already offered.
pub fn offer(
    capabilities: &ActivationCapabilities,
    sink: Arc<dyn WireEventSink>,
) -> Result<(), bmux_plugin_sdk::PluginCommandError> {
    host_ports::offer(
        capabilities,
        WIRE_EVENTS_SERVICE,
        OfferedSink(Arc::clone(&sink)),
        Arc::new(HostWireEvents {
            sink,
            pulls: Arc::default(),
        }),
    )
}

#[derive(serde::Serialize, serde::Deserialize)]
enum Request {
    Publish(Event),
    IsConnected(Uuid),
    PublishRetainedTo {
        recipient: Uuid,
        kind: String,
        payload: Vec<u8>,
    },
    ClearRetainedTo {
        recipient: Uuid,
        kind: String,
    },
    /// Register a pull source for `kind`; the call stays open, ringing once
    /// the host took a waiting payload of that kind.
    RegisterPull(String),
    /// Which recipients' payloads of `kind` the host took since last asked.
    TakePulled(String),
    /// Wake `recipient`, with payloads to wait for the host by kind.
    Wake {
        recipient: Uuid,
        staged: Vec<(String, Vec<u8>)>,
    },
    /// Whether the pull source of `kind` holds data back for `recipient`.
    HoldBack {
        recipient: Uuid,
        kind: String,
        held: bool,
    },
}

type Reply = Result<Option<bool>, String>;

/// One remote pull source and which recipients it was read for.
struct RemotePull {
    source: WirePullSource,
    /// A payload read for them waits on the host.
    outstanding: BTreeSet<Uuid>,
    /// Woken while their payload waited: read again once it is taken.
    dirty: BTreeSet<Uuid>,
}

type RemotePulls = Arc<Mutex<BTreeMap<String, RemotePull>>>;

/// A plugin's route to the host's wire-event sink.
#[derive(Clone)]
pub struct WireEventPort(Inner);

#[derive(Clone)]
enum Inner {
    Local(Arc<dyn WireEventSink>),
    Remote { scope: u64, pulls: RemotePulls },
}

impl WireEventPort {
    /// The port the host offered this activation, if any.
    #[must_use]
    pub fn for_activation(capabilities: &ActivationCapabilities) -> Option<Self> {
        Some(Self(
            match host_ports::take::<OfferedSink>(capabilities, WIRE_EVENTS_SERVICE)? {
                Route::Local(OfferedSink(sink)) => Inner::Local(sink),
                Route::Remote { scope } => Inner::Remote {
                    scope,
                    pulls: Arc::default(),
                },
            },
        ))
    }

    /// This port as a shared sink.
    #[must_use]
    pub fn into_sink(self) -> Arc<dyn WireEventSink> {
        match self.0 {
            Inner::Local(sink) => sink,
            remote @ Inner::Remote { .. } => Arc::new(Self(remote)),
        }
    }

    fn call(scope: u64, request: &Request) -> Reply {
        let bytes =
            bmux_plugin_sdk::encode_service_message(request).map_err(|error| error.to_string())?;
        let answer = host_ports::query(scope, WIRE_EVENTS_SERVICE, &bytes)
            .ok_or_else(|| "wire event host unavailable".to_owned())?;
        bmux_plugin_sdk::decode_service_message::<Reply>(&answer)
            .map_err(|error| error.to_string())?
    }

    fn remote(&self, request: &Request) -> Result<Option<bool>, WireEventSinkError> {
        let Inner::Remote { scope, .. } = &self.0 else {
            return Err(WireEventSinkError::PublishFailed(
                "not a remote port".into(),
            ));
        };
        Self::call(*scope, request).map_err(WireEventSinkError::PublishFailed)
    }

    /// Read `kind`'s source for `recipient` unless a payload read for it
    /// still waits on the host (then read it once that one is taken).
    fn read_ahead(pull: &mut RemotePull, kind: &str, recipient: Uuid) -> Option<(String, Vec<u8>)> {
        if pull.outstanding.contains(&recipient) {
            pull.dirty.insert(recipient);
            return None;
        }
        let payload = (pull.source)(recipient)?;
        pull.outstanding.insert(recipient);
        Some((kind.to_owned(), payload))
    }
}

/// Follow `kind`'s registration call: each ring, read again for the
/// recipients whose payloads the host took and that were woken meanwhile.
async fn follow_pulls(
    scope: u64,
    kind: String,
    pulls: RemotePulls,
    mut call: bmux_plugin_runtime::rt::services::ServiceStream,
) {
    use bmux_plugin_runtime::rt::services::StreamItem;
    while let Ok(StreamItem::Event(_)) = call.next().await {
        let request = Request::TakePulled(kind.clone());
        let taken = bmux_plugin_sdk::encode_service_message(&request)
            .ok()
            .and_then(|bytes| host_ports::query(scope, WIRE_EVENTS_SERVICE, &bytes))
            .and_then(|answer| {
                bmux_plugin_sdk::decode_service_message::<Result<Vec<Uuid>, String>>(&answer).ok()
            })
            .and_then(Result::ok)
            .unwrap_or_default();
        let mut wakes = Vec::new();
        if let Ok(mut pulls) = pulls.lock()
            && let Some(pull) = pulls.get_mut(&kind)
        {
            for recipient in taken {
                pull.outstanding.remove(&recipient);
                if pull.dirty.remove(&recipient)
                    && let Some(staged) = WireEventPort::read_ahead(pull, &kind, recipient)
                {
                    wakes.push((recipient, staged));
                }
            }
        }
        for (recipient, staged) in wakes {
            let _ = WireEventPort::call(
                scope,
                &Request::Wake {
                    recipient,
                    staged: vec![staged],
                },
            );
        }
    }
}

impl WireEventSink for WireEventPort {
    fn publish(&self, event: Event) -> Result<(), WireEventSinkError> {
        match &self.0 {
            Inner::Local(sink) => sink.publish(event),
            Inner::Remote { .. } => self.remote(&Request::Publish(event)).map(|_| ()),
        }
    }

    fn is_connected(&self, recipient: Uuid) -> Option<bool> {
        match &self.0 {
            Inner::Local(sink) => sink.is_connected(recipient),
            Inner::Remote { .. } => self.remote(&Request::IsConnected(recipient)).ok()?,
        }
    }

    fn publish_retained_to(
        &self,
        recipient: Uuid,
        kind: String,
        payload: Vec<u8>,
    ) -> Result<(), WireEventSinkError> {
        match &self.0 {
            Inner::Local(sink) => sink.publish_retained_to(recipient, kind, payload),
            Inner::Remote { .. } => self
                .remote(&Request::PublishRetainedTo {
                    recipient,
                    kind,
                    payload,
                })
                .map(|_| ()),
        }
    }

    fn clear_retained_to(&self, recipient: Uuid, kind: &str) -> Result<(), WireEventSinkError> {
        match &self.0 {
            Inner::Local(sink) => sink.clear_retained_to(recipient, kind),
            Inner::Remote { .. } => self
                .remote(&Request::ClearRetainedTo {
                    recipient,
                    kind: kind.to_owned(),
                })
                .map(|_| ()),
        }
    }

    fn register_pull_source(
        &self,
        kind: String,
        source: WirePullSource,
    ) -> Result<(), WireEventSinkError> {
        use bmux_plugin_runtime::rt::{self, services::StreamItem};
        let (scope, pulls) = match &self.0 {
            Inner::Local(sink) => return sink.register_pull_source(kind, source),
            Inner::Remote { scope, pulls } => (*scope, Arc::clone(pulls)),
        };
        let failed = |message: &str| WireEventSinkError::PublishFailed(message.to_owned());
        let request = bmux_plugin_sdk::encode_service_message(&Request::RegisterPull(kind.clone()))
            .map_err(|error| WireEventSinkError::PublishFailed(error.to_string()))?;
        let mut call = rt::services::open_scope_service(scope, WIRE_EVENTS_SERVICE, &request, 1)
            .ok_or_else(|| failed("wire event host unavailable"))?;
        // The host answers the registration while it opens the call.
        let context = std::task::Context::from_waker(std::task::Waker::noop());
        let std::task::Poll::Ready(Ok(StreamItem::Event(answer))) = call.poll_next(&context) else {
            return Err(failed("wire event host refused the pull source"));
        };
        bmux_plugin_sdk::decode_service_message::<Reply>(&answer)
            .map_err(|error| WireEventSinkError::PublishFailed(error.to_string()))?
            .map_err(WireEventSinkError::PublishFailed)?;
        pulls
            .lock()
            .map_err(|_| failed("pull sources poisoned"))?
            .insert(
                kind.clone(),
                RemotePull {
                    source,
                    outstanding: BTreeSet::new(),
                    dirty: BTreeSet::new(),
                },
            );
        let _scope = rt::enter_instance(scope);
        drop(rt::spawn_named(
            "bmux-wire-event-pulls",
            follow_pulls(scope, kind, pulls, call),
        ));
        Ok(())
    }

    fn wake(&self, recipient: Uuid) -> Result<(), WireEventSinkError> {
        match &self.0 {
            Inner::Local(sink) => sink.wake(recipient),
            Inner::Remote { pulls, .. } => {
                let staged = pulls
                    .lock()
                    .map_err(|_| WireEventSinkError::PublishFailed("poisoned".into()))?
                    .iter_mut()
                    .filter_map(|(kind, pull)| Self::read_ahead(pull, kind, recipient))
                    .collect();
                self.remote(&Request::Wake { recipient, staged })
                    .map(|_| ())
            }
        }
    }

    fn hold_back(&self, recipient: Uuid, kind: &str, held: bool) -> Result<(), WireEventSinkError> {
        match &self.0 {
            Inner::Local(sink) => sink.hold_back(recipient, kind, held),
            Inner::Remote { .. } => self
                .remote(&Request::HoldBack {
                    recipient,
                    kind: kind.to_owned(),
                    held,
                })
                .map(|_| ()),
        }
    }
}

/// Payloads a remote port's sources returned, waiting for the host to
/// send them, and which the host took since the plugin last asked.
#[derive(Default)]
struct Pulls {
    staged: BTreeMap<(String, Uuid), Vec<u8>>,
    taken: BTreeMap<String, BTreeSet<Uuid>>,
    rings: BTreeMap<String, StreamEvents>,
}

/// One dynamic activation's route to the host's sink.
struct HostWireEvents {
    sink: Arc<dyn WireEventSink>,
    pulls: Arc<Mutex<Pulls>>,
}

impl HostWireEvents {
    fn pulls(&self) -> Result<switchy_thread::sync::MutexGuard<'_, Pulls>, String> {
        self.pulls
            .lock()
            .map_err(|_| "wire event pulls poisoned".to_owned())
    }

    fn serve(&self, request: Request, events: &StreamEvents) -> Result<Vec<u8>, String> {
        let failed = |error: WireEventSinkError| error.to_string();
        let reply: Reply = match request {
            Request::Publish(event) => self.sink.publish(event).map(|()| None).map_err(failed),
            Request::IsConnected(recipient) => Ok(self.sink.is_connected(recipient)),
            Request::PublishRetainedTo {
                recipient,
                kind,
                payload,
            } => self
                .sink
                .publish_retained_to(recipient, kind, payload)
                .map(|()| None)
                .map_err(failed),
            Request::ClearRetainedTo { recipient, kind } => self
                .sink
                .clear_retained_to(recipient, &kind)
                .map(|()| None)
                .map_err(failed),
            Request::RegisterPull(kind) => self.register_pull(kind, events),
            Request::HoldBack {
                recipient,
                kind,
                held,
            } => self
                .sink
                .hold_back(recipient, &kind, held)
                .map(|()| None)
                .map_err(failed),
            Request::TakePulled(kind) => {
                let taken: Result<Vec<Uuid>, String> = Ok(self
                    .pulls()?
                    .taken
                    .remove(&kind)
                    .unwrap_or_default()
                    .into_iter()
                    .collect());
                return bmux_plugin_sdk::encode_service_message(&taken)
                    .map_err(|error| error.to_string());
            }
            Request::Wake { recipient, staged } => {
                {
                    let mut pulls = self.pulls()?;
                    for (kind, payload) in staged {
                        if pulls.staged.len() >= MAX_STAGED_PAYLOADS
                            && !pulls.staged.contains_key(&(kind.clone(), recipient))
                        {
                            return Err("wire event staging capacity exceeded".into());
                        }
                        pulls.staged.insert((kind, recipient), payload);
                    }
                }
                self.sink.wake(recipient).map(|()| None).map_err(failed)
            }
        };
        bmux_plugin_sdk::encode_service_message(&reply).map_err(|error| error.to_string())
    }

    fn register_pull(&self, kind: String, events: &StreamEvents) -> Reply {
        {
            let mut pulls = self.pulls()?;
            if pulls.rings.contains_key(&kind) {
                return Err(format!("pull source {kind} registered twice"));
            }
            pulls.rings.insert(kind.clone(), events.clone());
        }
        // The host keeps a source for its life; this activation's payloads
        // go with its scope.
        let pulls = Arc::downgrade(&self.pulls);
        let pulled = kind.clone();
        self.sink
            .register_pull_source(
                kind,
                Arc::new(move |recipient| {
                    let pulls = pulls.upgrade()?;
                    let mut pulls = pulls.lock().ok()?;
                    let payload = pulls.staged.remove(&(pulled.clone(), recipient))?;
                    pulls
                        .taken
                        .entry(pulled.clone())
                        .or_default()
                        .insert(recipient);
                    // A refused ring leaves one undelivered: the plugin
                    // still asks what was taken.
                    if let Some(ring) = pulls.rings.get(&pulled) {
                        let _ = ring.push(Vec::new());
                    }
                    drop(pulls);
                    Some(payload)
                }),
            )
            .map(|()| None)
            .map_err(|error| error.to_string())
    }
}

impl ScopeServices for HostWireEvents {
    fn provides(&self, name: &str) -> bool {
        name == WIRE_EVENTS_SERVICE
    }

    fn open(&self, name: &str, request: Vec<u8>, events: StreamEvents) -> Option<ServiceOutcome> {
        if name != WIRE_EVENTS_SERVICE {
            return None;
        }
        let decoded = bmux_plugin_sdk::decode_service_message::<Request>(&request);
        let registers = matches!(decoded, Ok(Request::RegisterPull(_)));
        let answer = decoded
            .map_err(|error| error.to_string())
            .and_then(|request| self.serve(request, &events))
            .unwrap_or_else(|error| {
                bmux_plugin_sdk::encode_service_message(&Reply::Err(error)).unwrap_or_default()
            });
        let _ = events.push(answer);
        if registers {
            // The registration stays open (its rings) until the plugin's
            // scope closes.
            return Some(Box::pin(std::future::pending()));
        }
        Some(Box::pin(async { Vec::new() }))
    }
}
