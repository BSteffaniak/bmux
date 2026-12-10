//! The test host's service routing: every plugin (and the test itself)
//! reaches providers through the host, exactly as in a real server.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};

use bmux_plugin::LoadedExecution;
use bmux_plugin_sdk::abi::{NativeOperation, NativeOutcome};
use bmux_plugin_sdk::definition::PluginFuture;
use bmux_plugin_sdk::{
    ApiVersion, CancellationToken, HostConnectionInfo, HostMetadata, HostScope,
    HostServiceDispatch, HostServiceOwnedRequest, HostServiceRequest, NativeServiceContext,
    NativeStreamingServiceContext, PluginError, PluginInvocationId, PortableServiceProvider,
    ProviderId, RegisteredService, ServiceEvent, ServiceEventSink, ServiceEventSinkHandle,
    ServiceKind, ServiceRequest, ServiceStreamContext, StorageGetRequest, StorageGetResponse,
    StorageSetRequest,
};

pub fn failure(details: impl Into<String>) -> PluginError {
    PluginError::ServiceProtocol {
        details: details.into(),
    }
}

pub fn host_metadata() -> HostMetadata {
    HostMetadata {
        product_name: "bmux-test-host".into(),
        product_version: env!("CARGO_PKG_VERSION").into(),
        plugin_api_version: ApiVersion::new(1, 0),
        plugin_abi_version: ApiVersion::new(2, 0),
    }
}

/// The host's directories, all inside this host's data directory (removed
/// with the host): configuration, runtime and state directories are
/// subdirectories a plugin creates when it needs them.
pub fn connection(data_dir: &std::path::Path) -> HostConnectionInfo {
    let under = |name: &str| data_dir.join(name).display().to_string();
    HostConnectionInfo {
        config_dir: under("config"),
        config_dir_candidates: Vec::new(),
        runtime_dir: under("runtime"),
        data_dir: data_dir.display().to_string(),
        state_dir: under("state"),
    }
}

/// The capability of the host's key-value storage primitive.
const STORAGE_CAPABILITY: &str = "bmux.storage";

/// Await one operation through its waker (no repolling), then acknowledge it.
pub async fn settle(
    execution: &LoadedExecution,
    id: u64,
) -> bmux_plugin_sdk::Result<NativeOutcome> {
    let outcome = std::future::poll_fn(|cx| match execution.poll(id, cx) {
        Ok(std::task::Poll::Ready(outcome)) => std::task::Poll::Ready(Ok(outcome)),
        Ok(std::task::Poll::Pending) => std::task::Poll::Pending,
        Err(error) => std::task::Poll::Ready(Err(error)),
    })
    .await?;
    // A failed lifecycle outcome cannot be acknowledged; name it.
    if let Err(error) = execution.acknowledge(id).await {
        return Err(match outcome {
            NativeOutcome::Error { message, .. } => failure(format!("{message} ({error})")),
            _ => error,
        });
    }
    Ok(outcome)
}

/// Answer the host intrinsic for an invocation's stream origin, as a server
/// answers it from the invocation itself (no grant involved). Nothing reaches
/// a test host over an admitted stream: every invocation is local.
fn stream_origin(request: &HostServiceOwnedRequest) -> Option<bmux_plugin_sdk::Result<Vec<u8>>> {
    stream_origin_of(request.kind, &request.interface, &request.operation)
}

fn stream_origin_of(
    kind: ServiceKind,
    interface: &str,
    operation: &str,
) -> Option<bmux_plugin_sdk::Result<Vec<u8>>> {
    (kind == bmux_plugin_sdk::ServiceKind::Query
        && interface == bmux_plugin_sdk::CORE_INVOCATION_INTERFACE_V1
        && operation == bmux_plugin_sdk::CORE_INVOCATION_STREAM_ORIGIN_OPERATION_V1)
        .then(|| bmux_plugin_sdk::encode_service_message(&bmux_plugin::StreamOrigin::Local))
}

/// Who serves one interface.
#[derive(Clone)]
enum Provider {
    /// A loaded plugin, reached through `PluginInstance::invoke` across its
    /// packaging boundary.
    Plugin {
        id: String,
        execution: Weak<LoadedExecution>,
        capability: String,
        kind: ServiceKind,
    },
    /// A fake registered by the test, reached through its checked adapter.
    Fake(Arc<dyn PortableServiceProvider>),
}

/// Interface id to provider, and the host primitives the test host serves
/// itself.
pub struct Routes {
    providers: Mutex<BTreeMap<String, Provider>>,
    /// The storage primitive's values, keyed by `(plugin, key)`.
    storage: Mutex<BTreeMap<(String, String), Vec<u8>>>,
    /// The capabilities each loaded plugin was granted, for the host
    /// dispatch of calls it serves on behalf of a client.
    grants: Mutex<BTreeMap<String, BTreeSet<String>>>,
    /// The deadline each host-service call arrived with, by `(caller,
    /// interface)`, in arrival order.
    deadlines: Mutex<Vec<HostCallDeadline>>,
    data_dir: PathBuf,
}

/// The deadline one host-service call arrived at the host with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostCallDeadline {
    /// The plugin (or test) that made the call.
    pub caller: String,
    pub interface: String,
    pub operation: String,
    /// The call's timeout as the host received it.
    pub timeout: Option<std::time::Duration>,
}

impl Routes {
    /// Routes for a host whose installation data lives in `data_dir`.
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            providers: Mutex::default(),
            storage: Mutex::default(),
            grants: Mutex::default(),
            deadlines: Mutex::default(),
            data_dir,
        }
    }

    /// The deadlines host-service calls have arrived with so far.
    pub fn deadlines(&self) -> Vec<HostCallDeadline> {
        self.deadlines
            .lock()
            .map(|deadlines| deadlines.clone())
            .unwrap_or_default()
    }

    fn record_deadline(&self, caller: &str, request: &HostServiceOwnedRequest) {
        if let Ok(mut deadlines) = self.deadlines.lock() {
            deadlines.push(HostCallDeadline {
                caller: caller.to_owned(),
                interface: request.interface.clone(),
                operation: request.operation.clone(),
                timeout: request.timeout,
            });
        }
    }

    /// The host's installation directories.
    pub fn connection(&self) -> HostConnectionInfo {
        connection(&self.data_dir)
    }

    /// Serve the host's storage primitive (`bmux.storage`: `storage-query/v1`
    /// get and `storage-command/v1` set) for `caller`, in memory and per
    /// plugin as a real host keeps it; `None` for any other call.
    fn storage(
        &self,
        caller: &str,
        capability: &str,
        interface: &str,
        operation: &str,
        payload: &[u8],
    ) -> Option<bmux_plugin_sdk::Result<Vec<u8>>> {
        if capability != STORAGE_CAPABILITY {
            return None;
        }
        let key = |key: &bmux_plugin_sdk::StorageKey| (caller.to_owned(), key.to_string());
        let served = match (interface, operation) {
            ("storage-query/v1", "get") => bmux_plugin_sdk::decode_service_message::<
                StorageGetRequest,
            >(payload)
            .and_then(|request| {
                let value = self
                    .storage
                    .lock()
                    .map_err(|_| failure("storage poisoned"))?
                    .get(&key(&request.key))
                    .cloned();
                bmux_plugin_sdk::encode_service_message(&StorageGetResponse { value })
            }),
            ("storage-command/v1", "set") => bmux_plugin_sdk::decode_service_message::<
                StorageSetRequest,
            >(payload)
            .and_then(|request| {
                self.storage
                    .lock()
                    .map_err(|_| failure("storage poisoned"))?
                    .insert(key(&request.key), request.value);
                bmux_plugin_sdk::encode_service_message(&())
            }),
            _ => return None,
        };
        Some(served)
    }

    pub fn add_plugin(
        &self,
        id: &str,
        execution: &Arc<LoadedExecution>,
        services: &[bmux_plugin_sdk::PluginService],
        granted: BTreeSet<String>,
    ) -> bmux_plugin_sdk::Result<()> {
        self.grants
            .lock()
            .map_err(|_| failure("routes poisoned"))?
            .insert(id.to_owned(), granted);
        let mut providers = self
            .providers
            .lock()
            .map_err(|_| failure("routes poisoned"))?;
        for service in services {
            if providers.contains_key(&service.interface_id) {
                return Err(failure(format!(
                    "interface '{}' already has a provider",
                    service.interface_id
                )));
            }
            providers.insert(
                service.interface_id.clone(),
                Provider::Plugin {
                    id: id.to_owned(),
                    execution: Arc::downgrade(execution),
                    capability: service.capability.as_str().to_owned(),
                    kind: service.kind,
                },
            );
        }
        drop(providers);
        Ok(())
    }

    pub fn add_fake(
        &self,
        provider: Arc<dyn PortableServiceProvider>,
    ) -> bmux_plugin_sdk::Result<()> {
        let interface = provider.descriptor().interface_id.as_str().to_owned();
        let mut providers = self
            .providers
            .lock()
            .map_err(|_| failure("routes poisoned"))?;
        if providers.contains_key(&interface) {
            return Err(failure(format!(
                "interface '{interface}' already has a provider"
            )));
        }
        providers.insert(interface, Provider::Fake(provider));
        drop(providers);
        Ok(())
    }

    /// Whether a loaded plugin or a fake serves `interface`.
    pub fn serves(&self, interface: &str) -> bmux_plugin_sdk::Result<bool> {
        Ok(self
            .providers
            .lock()
            .map_err(|_| failure("routes poisoned"))?
            .contains_key(interface))
    }

    fn provider(&self, interface: &str) -> bmux_plugin_sdk::Result<Provider> {
        self.providers
            .lock()
            .map_err(|_| failure("routes poisoned"))?
            .get(interface)
            .cloned()
            .ok_or_else(|| failure(format!("no provider serves '{interface}'")))
    }

    /// Serve one call from `caller`, which holds `granted` capabilities.
    pub fn call(
        self: &Arc<Self>,
        caller: &str,
        granted: Option<&BTreeSet<String>>,
        request: HostServiceOwnedRequest,
    ) -> PluginFuture<'static, bmux_plugin_sdk::Result<Vec<u8>>> {
        self.call_from(caller, None, granted, request)
    }

    /// [`Self::call`] on behalf of the connected client `client`, as the
    /// server attributes a call that arrives on a client's connection.
    pub fn call_from(
        self: &Arc<Self>,
        caller: &str,
        client: Option<switchy_uuid::Uuid>,
        granted: Option<&BTreeSet<String>>,
        request: HostServiceOwnedRequest,
    ) -> PluginFuture<'static, bmux_plugin_sdk::Result<Vec<u8>>> {
        let routes = Arc::clone(self);
        let caller = caller.to_owned();
        routes.record_deadline(&caller, &request);
        let denied = granted.is_some_and(|granted| !granted.contains(&request.capability));
        if let Some(origin) = stream_origin(&request) {
            return Box::pin(async move { origin });
        }
        Box::pin(async move {
            if denied {
                return Err(failure(format!(
                    "'{caller}' does not hold capability '{}'",
                    request.capability
                )));
            }
            if let Some(served) = routes.storage(
                &caller,
                &request.capability,
                &request.interface,
                &request.operation,
                &request.payload,
            ) {
                return served;
            }
            match routes.provider(&request.interface)? {
                Provider::Fake(provider) => {
                    provider
                        .dispatch_checked(&request.operation, &request.payload, None)
                        .await
                }
                Provider::Plugin {
                    id,
                    execution,
                    capability,
                    kind,
                } => {
                    if capability != request.capability {
                        return Err(failure(format!(
                            "'{}' is served under '{capability}', not '{}'",
                            request.interface, request.capability
                        )));
                    }
                    let execution = execution
                        .upgrade()
                        .ok_or_else(|| failure(format!("provider '{id}' was unloaded")))?;
                    let connection = routes.connection();
                    // A call made on behalf of a client gives the provider
                    // host services attributed to that client too, as a
                    // server's call-scoped services are: its onward calls
                    // act for the same client.
                    let dispatch = match client {
                        Some(client) => Some(Arc::new(Dispatch {
                            caller: id.clone(),
                            granted: routes
                                .grants
                                .lock()
                                .map_err(|_| failure("routes poisoned"))?
                                .get(&id)
                                .cloned()
                                .unwrap_or_default(),
                            routes: Arc::clone(&routes),
                            client: Some(client),
                        })),
                        None => None,
                    };
                    invoke(
                        &execution,
                        &id,
                        (&caller, client),
                        (&capability, kind),
                        request,
                        connection,
                        dispatch,
                    )
                    .await
                }
            }
        })
    }

    /// Serve one streaming call from `caller`: the provider's event frames
    /// reach `stream.events` in order, tagged with the caller's invocation,
    /// before the terminal response.
    pub fn stream(
        self: &Arc<Self>,
        caller: &str,
        granted: Option<&BTreeSet<String>>,
        request: HostServiceOwnedRequest,
        stream: ServiceStreamContext,
    ) -> PluginFuture<'static, bmux_plugin_sdk::Result<Vec<u8>>> {
        let routes = Arc::clone(self);
        let caller = caller.to_owned();
        let denied = granted.is_some_and(|granted| !granted.contains(&request.capability));
        if let Some(origin) = stream_origin(&request) {
            return Box::pin(async move { origin });
        }
        Box::pin(async move {
            if denied {
                return Err(failure(format!(
                    "'{caller}' does not hold capability '{}'",
                    request.capability
                )));
            }
            match routes.provider(&request.interface)? {
                Provider::Fake(provider) => {
                    provider
                        .dispatch_checked(&request.operation, &request.payload, Some(stream))
                        .await
                }
                Provider::Plugin {
                    id,
                    execution,
                    capability,
                    kind,
                } => {
                    if capability != request.capability {
                        return Err(failure(format!(
                            "'{}' is served under '{capability}', not '{}'",
                            request.interface, request.capability
                        )));
                    }
                    let execution = execution
                        .upgrade()
                        .ok_or_else(|| failure(format!("provider '{id}' was unloaded")))?;
                    let cancellation = stream.cancellation.clone();
                    let context = NativeStreamingServiceContext {
                        service: service_context(
                            &id,
                            (&caller, None),
                            &capability,
                            kind,
                            request,
                            routes.connection(),
                        )?,
                        events: ServiceEventSinkHandle::new(Retagged(stream)),
                    };
                    let operation =
                        execution.begin_streaming_with_cancellation(context, cancellation)?;
                    response(settle(&execution, operation).await?)
                }
            }
        })
    }
}

/// Delivers a provider's frames to the consumer under the consumer's own
/// invocation identity.
struct Retagged(ServiceStreamContext);
impl ServiceEventSink for Retagged {
    fn emit_event(&self, event: ServiceEvent) -> bmux_plugin_sdk::Result<()> {
        self.0.events.emit_event(ServiceEvent {
            invocation_id: self.0.invocation_id.clone(),
            payload: event.payload,
        })
    }
}

fn response(outcome: NativeOutcome) -> bmux_plugin_sdk::Result<Vec<u8>> {
    match outcome {
        NativeOutcome::Service(response) => match response.error {
            Some(error) => Err(failure(error.message)),
            None => Ok(response.payload),
        },
        NativeOutcome::Error { message, .. } => Err(failure(message)),
        other => Err(failure(format!("unexpected service outcome {other:?}"))),
    }
}

fn service_context(
    provider: &str,
    (caller, client): (&str, Option<switchy_uuid::Uuid>),
    capability: &str,
    kind: ServiceKind,
    request: HostServiceOwnedRequest,
    connection: HostConnectionInfo,
) -> bmux_plugin_sdk::Result<NativeServiceContext> {
    Ok(NativeServiceContext {
        plugin_id: provider.to_owned(),
        request: ServiceRequest {
            caller_plugin_id: caller.to_owned(),
            service: RegisteredService {
                capability: HostScope::new(capability)?,
                kind,
                interface_id: request.interface,
                provider: ProviderId::Plugin(provider.to_owned()),
            },
            operation: request.operation,
            payload: request.payload,
        },
        required_capabilities: vec![],
        provided_capabilities: vec![],
        services: vec![],
        available_capabilities: vec![],
        enabled_plugins: vec![],
        plugin_search_roots: vec![],
        host: host_metadata(),
        connection,
        settings: None,
        plugin_settings_map: BTreeMap::new(),
        caller_client_id: client,
        cancellation: CancellationToken::new(),
        host_kernel_bridge: None,
        host_service_port: None,
    })
}

async fn invoke(
    execution: &LoadedExecution,
    provider: &str,
    caller: (&str, Option<switchy_uuid::Uuid>),
    (capability, kind): (&str, ServiceKind),
    request: HostServiceOwnedRequest,
    connection: HostConnectionInfo,
    dispatch: Option<Arc<Dispatch>>,
) -> bmux_plugin_sdk::Result<Vec<u8>> {
    let context = service_context(provider, caller, capability, kind, request, connection)?;
    let operation = NativeOperation::Invoke {
        invocation_id: PluginInvocationId::new(),
        context,
    };
    let id = match dispatch {
        Some(dispatch) => execution.begin_with_dispatch(
            operation,
            bmux_plugin_sdk::ServiceCancellation::new(),
            execution.begin_invocation_scope()?,
            Some(dispatch),
            None,
        )?,
        None => execution.begin(operation)?,
    };
    response(settle(execution, id).await?)
}

/// One plugin's host dispatch: its calls are attributed to it and checked
/// against the capabilities it was granted.
pub struct Dispatch {
    pub caller: String,
    pub granted: BTreeSet<String>,
    pub routes: Arc<Routes>,
    /// The client the dispatching invocation acts for, if any.
    pub client: Option<switchy_uuid::Uuid>,
}

impl HostServiceDispatch for Dispatch {
    /// Host primitives (storage) are served synchronously too, as a real
    /// host serves them; plugin services only asynchronously.
    fn invoke(
        &self,
        _: &bmux_plugin_runtime::InvocationScope,
        request: HostServiceRequest<'_>,
    ) -> bmux_plugin_sdk::Result<Vec<u8>> {
        // An invocation's own origin is intrinsic, as a server answers it.
        if let Some(origin) = stream_origin_of(request.kind, request.interface, request.operation) {
            return origin;
        }
        if !self.granted.contains(request.capability) {
            return Err(failure(format!(
                "'{}' does not hold capability '{}'",
                self.caller, request.capability
            )));
        }
        self.routes
            .storage(
                &self.caller,
                request.capability,
                request.interface,
                request.operation,
                request.payload,
            )
            .unwrap_or_else(|| {
                Err(failure(format!(
                    "the test host serves '{}' asynchronously only",
                    request.interface
                )))
            })
    }

    /// A provider is present when a loaded plugin or a fake serves the
    /// interface, as a server's selected registry answers.
    fn selected_service_availability(
        &self,
        _: &bmux_plugin_runtime::InvocationScope,
        key: bmux_plugin_sdk::typed_dispatch::ServiceAvailabilityKey,
    ) -> PluginFuture<
        'static,
        bmux_plugin_sdk::Result<bmux_plugin_sdk::typed_dispatch::SelectedServiceAvailability>,
    > {
        use bmux_plugin_sdk::typed_dispatch::SelectedServiceAvailability;
        let answer = self.routes.serves(&key.interface_id).map(|serves| {
            if serves {
                SelectedServiceAvailability::Present
            } else {
                SelectedServiceAvailability::Absent
            }
        });
        Box::pin(async move { answer })
    }

    fn invoke_async(
        &self,
        _: &bmux_plugin_runtime::InvocationScope,
        request: HostServiceOwnedRequest,
    ) -> PluginFuture<'static, bmux_plugin_sdk::Result<Vec<u8>>> {
        self.routes
            .call_from(&self.caller, self.client, Some(&self.granted), request)
    }

    fn invoke_stream_async(
        &self,
        _: &bmux_plugin_runtime::InvocationScope,
        request: HostServiceOwnedRequest,
        stream: ServiceStreamContext,
    ) -> PluginFuture<'static, bmux_plugin_sdk::Result<Vec<u8>>> {
        self.routes
            .stream(&self.caller, Some(&self.granted), request, stream)
    }
}
