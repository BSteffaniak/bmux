//! The async command route across the plug-rt boundary.
//!
//! A host installs a command's route on the thread that enters the command
//! ([`super::enter_async_command_route`]). A dynamic plugin's copy of this
//! crate has its own thread-locals and never sees it, and a live channel
//! cannot cross the native ABI. Instead the loader serves every dynamic
//! instance scope an activation service ([`HostCommandRoutes`]): inside a
//! callback entry the plugin names the entry's invocation port, and the host
//! retains the route it issued that entry's command with, under a key the
//! plugin chose. Calls on the captured client carry the key; dropping the
//! last clone releases it, and the scope's teardown releases every route it
//! still holds.
//!
//! Capture and release are answered synchronously (the host acts while the
//! plugin's open call is still on the stack, and acknowledges a capture with
//! an event frame queued before it returns), so capture works inside a
//! blocking entry body, which cannot await.
use std::{
    collections::BTreeMap,
    task::{Context, Poll, Waker},
};
use switchy_thread::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};

use bmux_ipc::InvokeServiceKind;
use bmux_plugin_runtime::rt::services::{ScopeServices, ServiceOutcome, StreamEvents, StreamItem};
use bmux_plugin_sdk::{TransportFailure, TypedDispatchClient, TypedDispatchClientError};
use serde::{Deserialize, Serialize};

use super::{AsyncServiceClient, Route};

/// The activation service that serves captured command routes.
pub const ASYNC_COMMAND_ROUTE_SERVICE: &str = "bmux.async-command-route";
/// The key the loader binds [`HostCommandRoutes`] under in a scope.
pub const BINDING_KEY: &str = "bmux.async-command-route";
/// The most routes one instance scope may hold at once.
const MAX_RETAINED_ROUTES: usize = 64;

#[derive(Serialize, Deserialize)]
enum Request {
    /// Retain the route of live entry port `port` under `key`.
    Capture { port: u64, key: u64 },
    /// Release the route held under `key`.
    Release { key: u64 },
    /// Make one call on the route held under `key`.
    Call { key: u64, call: Call },
}

/// One service call made on a captured route.
#[derive(Serialize, Deserialize)]
pub(super) struct Call {
    pub(super) wait_for_capacity: bool,
    pub(super) capability: String,
    pub(super) kind: InvokeServiceKind,
    pub(super) interface_id: String,
    pub(super) operation: String,
    pub(super) payload: Vec<u8>,
}

/// The capture acknowledgement.
///
/// What the plugin's client must know of the host's route to encode requests
/// for it.
#[derive(Serialize, Deserialize)]
struct Captured {
    checked_service_contracts: bool,
}

/// How a call on the host's route failed.
#[derive(Serialize, Deserialize)]
enum Failure {
    Timeout,
    Unavailable,
    ConnectionLost,
    Protocol,
    Other,
}

#[derive(Serialize, Deserialize)]
struct CallError {
    failure: Failure,
    details: String,
}

impl From<TypedDispatchClientError> for CallError {
    fn from(error: TypedDispatchClientError) -> Self {
        match error {
            TypedDispatchClientError::Transport {
                failure, details, ..
            } => Self {
                failure: match failure {
                    TransportFailure::Timeout { .. } => Failure::Timeout,
                    TransportFailure::Unavailable => Failure::Unavailable,
                    TransportFailure::ConnectionLost(_) => Failure::ConnectionLost,
                    TransportFailure::Protocol => Failure::Protocol,
                    TransportFailure::Other => Failure::Other,
                },
                details,
            },
            other => Self {
                failure: Failure::Other,
                details: other.to_string(),
            },
        }
    }
}

impl CallError {
    fn closed() -> Self {
        Self {
            failure: Failure::ConnectionLost,
            details: "async service route closed".into(),
        }
    }

    fn into_client_error(self, interface_id: &str, operation: &str) -> TypedDispatchClientError {
        let failure = match self.failure {
            Failure::Timeout => TransportFailure::Timeout { after: None },
            Failure::Unavailable => TransportFailure::Unavailable,
            Failure::ConnectionLost => {
                TransportFailure::ConnectionLost(std::io::ErrorKind::BrokenPipe)
            }
            Failure::Protocol => TransportFailure::Protocol,
            Failure::Other => TransportFailure::Other,
        };
        TypedDispatchClientError::transport_failure(interface_id, operation, failure, self.details)
    }
}

type Outcome = Result<Vec<u8>, CallError>;

fn ready(bytes: Vec<u8>) -> ServiceOutcome {
    Box::pin(async move { bytes })
}

/// Resolves a live callback entry port of a scope's instance to the route
/// its command was issued with.
pub type EntryRouteResolver = dyn Fn(u64) -> Option<AsyncServiceClient> + Send + Sync;

/// The command routes one dynamic instance scope holds.
pub struct HostCommandRoutes {
    resolve: Box<EntryRouteResolver>,
    retained: Mutex<BTreeMap<u64, AsyncServiceClient>>,
}

impl HostCommandRoutes {
    #[allow(clippy::missing_const_for_fn)] // the simulator's lock is not made in a constant
    pub fn new(resolve: Box<EntryRouteResolver>) -> Self {
        Self {
            resolve,
            retained: Mutex::new(BTreeMap::new()),
        }
    }

    fn retained(&self) -> switchy_thread::sync::MutexGuard<'_, BTreeMap<u64, AsyncServiceClient>> {
        self.retained
            .lock()
            .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner)
    }

    fn capture(&self, port: u64, key: u64, events: &StreamEvents) -> Option<ServiceOutcome> {
        let route = (self.resolve)(port)?;
        let ack = bmux_plugin_sdk::encode_service_message(&Captured {
            checked_service_contracts: route.requires_service_contracts(),
        })
        .ok()?;
        {
            let mut retained = self.retained();
            if retained.len() >= MAX_RETAINED_ROUTES || retained.contains_key(&key) {
                return None;
            }
            retained.insert(key, route);
        }
        if events.push(ack).is_err() {
            let released = self.retained().remove(&key);
            drop(released);
            return None;
        }
        Some(ready(Vec::new()))
    }
}

impl ScopeServices for HostCommandRoutes {
    fn provides(&self, name: &str) -> bool {
        name == ASYNC_COMMAND_ROUTE_SERVICE
    }

    fn open(&self, name: &str, request: Vec<u8>, events: StreamEvents) -> Option<ServiceOutcome> {
        if name != ASYNC_COMMAND_ROUTE_SERVICE {
            return None;
        }
        match bmux_plugin_sdk::decode_service_message::<Request>(&request).ok()? {
            Request::Capture { port, key } => self.capture(port, key, &events),
            Request::Release { key } => {
                // The route drops outside the registry lock.
                let released = self.retained().remove(&key);
                drop(released);
                Some(ready(Vec::new()))
            }
            Request::Call { key, call } => {
                let route = self.retained().get(&key).cloned();
                Some(Box::pin(async move {
                    let outcome: Outcome = match route {
                        None => Err(CallError::closed()),
                        Some(route) => {
                            let mut route = if call.wait_for_capacity {
                                route.with_backpressure()
                            } else {
                                route
                            };
                            route
                                .invoke_service_raw(
                                    &call.capability,
                                    call.kind,
                                    &call.interface_id,
                                    &call.operation,
                                    call.payload,
                                )
                                .await
                                .map_err(CallError::from)
                        }
                    };
                    bmux_plugin_sdk::encode_service_message(&outcome).unwrap_or_default()
                }))
            }
        }
    }
}

/// A host route retained for this dynamic plugin's instance scope.
///
/// Released when the last captured client holding it drops.
#[derive(Debug)]
pub struct RemoteRoute {
    scope: u64,
    key: u64,
}

impl RemoteRoute {
    pub(super) async fn call(&self, call: Call) -> Result<Vec<u8>, TypedDispatchClientError> {
        let interface_id = call.interface_id.clone();
        let operation = call.operation.clone();
        let closed = || CallError::closed().into_client_error(&interface_id, &operation);
        let request = bmux_plugin_sdk::encode_service_message(&Request::Call {
            key: self.key,
            call,
        })
        .map_err(|error| {
            TypedDispatchClientError::transport(&interface_id, &operation, error.to_string())
        })?;
        let mut stream = bmux_plugin_runtime::rt::services::open_scope_service(
            self.scope,
            ASYNC_COMMAND_ROUTE_SERVICE,
            &request,
            1,
        )
        .ok_or_else(closed)?;
        let outcome = loop {
            match stream.next().await.map_err(|_| closed())? {
                StreamItem::Event(_) => {}
                StreamItem::Terminal(outcome) => break outcome,
            }
        };
        bmux_plugin_sdk::decode_service_message::<Outcome>(&outcome)
            .map_err(|error| {
                TypedDispatchClientError::transport_failure(
                    &interface_id,
                    &operation,
                    TransportFailure::Protocol,
                    error.to_string(),
                )
            })?
            .map_err(|error| error.into_client_error(&interface_id, &operation))
    }
}

impl Drop for RemoteRoute {
    fn drop(&mut self) {
        // Answered while this call is on the stack; nothing to await.
        if let Ok(request) =
            bmux_plugin_sdk::encode_service_message(&Request::Release { key: self.key })
        {
            drop(bmux_plugin_runtime::rt::services::open_scope_service(
                self.scope,
                ASYNC_COMMAND_ROUTE_SERVICE,
                &request,
                1,
            ));
        }
    }
}

/// Capture the route of the callback entry running on this thread, inside a
/// dynamic plugin.
///
/// `None` in process, outside an entry, or when the host issued the entry's
/// command without a route.
pub(super) fn capture() -> Option<AsyncServiceClient> {
    // simulation-safe: only used within a dynamic library, which a run never loads
    static NEXT_KEY: AtomicU64 = AtomicU64::new(1);
    if !bmux_plugin_runtime::rt::is_dynamic_build() {
        return None;
    }
    let scope = bmux_plugin_runtime::rt::current_instance();
    let port = bmux_plugin_sdk::abi::entered_port()?;
    let key = NEXT_KEY.fetch_add(1, Ordering::Relaxed);
    let request = bmux_plugin_sdk::encode_service_message(&Request::Capture { port, key }).ok()?;
    let mut stream = bmux_plugin_runtime::rt::services::open_scope_service(
        scope,
        ASYNC_COMMAND_ROUTE_SERVICE,
        &request,
        1,
    )?;
    if stream.refused().is_some() {
        return None;
    }
    // Retained from here on: released on any failure below.
    let route = Arc::new(RemoteRoute { scope, key });
    let Poll::Ready(Ok(StreamItem::Event(ack))) =
        stream.poll_next(&Context::from_waker(Waker::noop()))
    else {
        return None;
    };
    let captured = bmux_plugin_sdk::decode_service_message::<Captured>(&ack).ok()?;
    Some(AsyncServiceClient {
        checked_service_contracts: captured.checked_service_contracts,
        wait_for_capacity: false,
        route: Route::Remote(route),
        services: None,
        // The host attributes the calls it receives on the route it kept.
        caller: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_plugin_runtime::background::BackgroundTasks;
    use bmux_plugin_runtime::rt::guest::Client;
    use bmux_plugin_runtime::rt::host::PlugRtHost;

    fn encode(request: &Request) -> Vec<u8> {
        bmux_plugin_sdk::encode_service_message(request).unwrap()
    }

    fn call(key: u64, operation: &str) -> Request {
        Request::Call {
            key,
            call: Call {
                wait_for_capacity: false,
                capability: "test.capability".into(),
                kind: InvokeServiceKind::Query,
                interface_id: "test-interface".into(),
                operation: operation.into(),
                payload: vec![3],
            },
        }
    }

    /// A scope's routes: a capture of a live entry port retains its route
    /// (acknowledged before the open returns), calls reach the host's
    /// channel, a release ends them, and a port without a route is refused
    /// synchronously.
    #[switchy_async::test]
    async fn captured_routes_serve_calls_until_released() {
        let host = PlugRtHost::new(switchy_async::runtime::Handle::current(), "test.routes");
        let client: &'static Client =
            Box::leak(Box::new(unsafe { Client::adopt(host.table()) }.unwrap()));
        let tasks = BackgroundTasks::new();
        host.bind_scope(9, tasks.clone());
        let (sender, mut requests) = switchy_async::sync::mpsc::channel(1);
        let route = AsyncServiceClient::bind(super::super::ASYNC_SERVICE_ROUTE_V1, sender)
            .unwrap()
            .with_service_contracts(true);
        host.bind_scope_services(
            9,
            BINDING_KEY,
            Arc::new(HostCommandRoutes::new(Box::new(move |port| {
                (port == 5).then(|| route.clone())
            }))),
        );
        assert!(client.scope_service_provided(9, ASYNC_COMMAND_ROUTE_SERVICE));

        let refused = client.scope_service_open(
            9,
            ASYNC_COMMAND_ROUTE_SERVICE,
            &encode(&Request::Capture { port: 6, key: 1 }),
            1,
        );
        assert!(refused.refused().is_some());

        let mut captured = client.scope_service_open(
            9,
            ASYNC_COMMAND_ROUTE_SERVICE,
            &encode(&Request::Capture { port: 5, key: 1 }),
            1,
        );
        let Poll::Ready(Ok(StreamItem::Event(ack))) =
            captured.poll_next(&Context::from_waker(Waker::noop()))
        else {
            panic!("capture is acknowledged before its open returns");
        };
        assert!(
            bmux_plugin_sdk::decode_service_message::<Captured>(&ack)
                .unwrap()
                .checked_service_contracts
        );
        drop(captured);
        // A key is retained once.
        assert!(
            client
                .scope_service_open(
                    9,
                    ASYNC_COMMAND_ROUTE_SERVICE,
                    &encode(&Request::Capture { port: 5, key: 1 }),
                    1,
                )
                .refused()
                .is_some()
        );

        let mut answered =
            client.scope_service_open(9, ASYNC_COMMAND_ROUTE_SERVICE, &encode(&call(1, "read")), 1);
        let request = requests.recv().await.unwrap();
        assert_eq!(request.operation, "read");
        assert_eq!(request.payload, vec![3]);
        request.respond(Ok(vec![4])).unwrap();
        let StreamItem::Terminal(outcome) = answered.next().await.unwrap() else {
            panic!("a call has no events");
        };
        assert_eq!(
            bmux_plugin_sdk::decode_service_message::<Outcome>(&outcome)
                .unwrap()
                .ok(),
            Some(vec![4])
        );

        drop(client.scope_service_open(
            9,
            ASYNC_COMMAND_ROUTE_SERVICE,
            &encode(&Request::Release { key: 1 }),
            1,
        ));
        let mut released =
            client.scope_service_open(9, ASYNC_COMMAND_ROUTE_SERVICE, &encode(&call(1, "late")), 1);
        let StreamItem::Terminal(outcome) = released.next().await.unwrap() else {
            panic!("a call has no events");
        };
        let error = bmux_plugin_sdk::decode_service_message::<Outcome>(&outcome)
            .unwrap()
            .unwrap_err()
            .into_client_error("test-interface", "late");
        assert!(matches!(
            error,
            TypedDispatchClientError::Transport {
                failure: TransportFailure::ConnectionLost(_),
                ..
            }
        ));
        assert!(requests.try_recv().is_err());
        host.unbind_scope(9);
        tasks
            .shutdown(std::time::Duration::from_secs(1))
            .await
            .unwrap();
    }
}
