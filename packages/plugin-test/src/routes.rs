//! The test host's service routing: every plugin (and the test itself)
//! reaches providers through the host, exactly as in a real server.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use switchy_thread::sync::{Arc, Mutex, Weak};

use bmux_plugin::{CallbackEntryLease, LoadedExecution, WeakCallbackEntryLease, host_storage};
use bmux_plugin_sdk::abi::{NativeOperation, NativeOutcome};
use bmux_plugin_sdk::definition::PluginFuture;
use bmux_plugin_sdk::{
    ApiVersion, CancellationToken, HostConnectionInfo, HostMetadata, HostScope,
    HostServiceDispatch, HostServiceOwnedRequest, HostServiceRequest, NativeCommandContext,
    NativeCommandInvocationSource, NativeServiceContext, NativeStreamingServiceContext,
    PluginCliCommandRequest, PluginCliCommandResponse, PluginError, PluginInvocationId,
    PortableServiceProvider, ProviderId, RegisteredService, ServiceCancellation, ServiceEvent,
    ServiceEventSink, ServiceEventSinkHandle, ServiceKind, ServiceRequest, ServiceStreamContext,
    StorageGetRequest, StorageGetResponse, StorageSetRequest,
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

/// One call a loaded plugin made through the host, as the host attributed
/// it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallRecord {
    /// The plugin the host attributed the call to.
    pub caller: String,
    /// The called interface.
    pub interface: String,
    /// The called operation.
    pub operation: String,
    /// Whether the call carried the caller's live callback entry as its
    /// call-chain parent (made while the caller's body held its entry).
    pub entered: bool,
}

/// The command context a host hands `plugin_id`'s `command`.
pub fn command_context(
    plugin_id: &str,
    command: &str,
    arguments: Vec<String>,
    invocation_source: NativeCommandInvocationSource,
    connection: HostConnectionInfo,
) -> NativeCommandContext {
    NativeCommandContext {
        plugin_id: plugin_id.to_owned(),
        command: command.to_owned(),
        arguments,
        required_capabilities: vec![],
        provided_capabilities: vec![],
        services: vec![],
        available_capabilities: vec![],
        enabled_plugins: vec![],
        plugin_search_roots: vec![],
        registered_plugins: vec![],
        active_keybindings: vec![],
        host: host_metadata(),
        connection,
        settings: None,
        plugin_settings_map: BTreeMap::new(),
        caller_client_id: None,
        invocation_source,
        host_service_port: None,
        host_kernel_bridge: None,
    }
}

/// Close an invocation scope whose operation never started.
fn abandon_unstarted(
    invocation: &bmux_plugin_runtime::InvocationScope,
    error: PluginError,
) -> PluginError {
    if let Err(cleanup) = invocation.close() {
        return failure(format!("{error}; scope close failed: {cleanup}"));
    }
    if let Err(cleanup) = invocation.finish() {
        return failure(format!("{error}; scope cleanup retained: {cleanup}"));
    }
    error
}

/// Await one operation through its waker (no repolling), then acknowledge it: also when the
/// caller goes away first, as a server does for a client that left.
pub async fn settle(
    execution: &Arc<LoadedExecution>,
    id: u64,
) -> bmux_plugin_sdk::Result<NativeOutcome> {
    let mut left = SettleOnDrop {
        execution: Some(Arc::clone(execution)),
        id,
    };
    let outcome = observe(execution, id).await;
    left.execution = None;
    outcome
}

/// Cancels an operation nobody waits for any more, and collects its outcome: a deactivation
/// waits for that.
struct SettleOnDrop {
    execution: Option<Arc<LoadedExecution>>,
    id: u64,
}

impl Drop for SettleOnDrop {
    fn drop(&mut self) {
        if let Some(execution) = self.execution.take()
            && let Ok(runtime) = switchy_async::runtime::Handle::try_current()
        {
            let id = self.id;
            let _ = execution.cancel(id);
            runtime.spawn(async move {
                let _ = observe(&execution, id).await;
            });
        }
    }
}

async fn observe(execution: &LoadedExecution, id: u64) -> bmux_plugin_sdk::Result<NativeOutcome> {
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
    /// The storage primitive's values, keyed by `(plugin, key)`, unless `stores_files`.
    storage: Mutex<BTreeMap<(String, String), Vec<u8>>>,
    /// Whether what plugins store is kept in files, as a server's host keeps it.
    stores_files: bool,
    /// The capabilities each loaded plugin was granted, for the host
    /// dispatch of calls it serves on behalf of a client.
    grants: Mutex<BTreeMap<String, BTreeSet<String>>>,
    /// The deadline each host-service call arrived with, by `(caller,
    /// interface)`, in arrival order.
    deadlines: Mutex<Vec<HostCallDeadline>>,
    /// Each loaded plugin's instance, for the commands it runs.
    executions: Mutex<BTreeMap<String, Weak<LoadedExecution>>>,
    /// Every call a loaded plugin made through the host, in order.
    calls: Mutex<Vec<CallRecord>>,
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
    /// Routes for a host whose installation data lives in `data_dir`, and what its plugins
    /// store too when `stores_files`.
    pub fn new(data_dir: PathBuf, stores_files: bool) -> Self {
        Self {
            providers: Mutex::default(),
            storage: Mutex::default(),
            stores_files,
            grants: Mutex::default(),
            deadlines: Mutex::default(),
            executions: Mutex::default(),
            calls: Mutex::default(),
            data_dir,
        }
    }

    /// The deadlines host-service calls have arrived with so far.
    pub fn deadlines(&self) -> Vec<HostCallDeadline> {
        self.deadlines
            .lock()
            .map_or_default(|deadlines| deadlines.clone())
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
    /// get and `storage-command/v1` set) for `caller`, per plugin as a real
    /// host keeps it: in its files on an installation the host does not own, else in
    /// memory; `None` for any other call.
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
        let file = |key: &bmux_plugin_sdk::StorageKey| {
            host_storage::path(&self.data_dir, caller, key.as_ref())
        };
        let served = match (interface, operation) {
            ("storage-query/v1", "get") => bmux_plugin_sdk::decode_service_message::<
                StorageGetRequest,
            >(payload)
            .and_then(|request| {
                let value = if self.stores_files {
                    host_storage::read(&file(&request.key))
                        .map_err(|error| failure(error.to_string()))?
                } else {
                    self.storage
                        .lock()
                        .map_err(|_| failure("storage poisoned"))?
                        .get(&key(&request.key))
                        .cloned()
                };
                bmux_plugin_sdk::encode_service_message(&StorageGetResponse { value })
            }),
            ("storage-command/v1", "set") => bmux_plugin_sdk::decode_service_message::<
                StorageSetRequest,
            >(payload)
            .and_then(|request| {
                if self.stores_files {
                    host_storage::write(&file(&request.key), &request.value)
                        .map_err(|error| failure(error.to_string()))?;
                } else {
                    self.storage
                        .lock()
                        .map_err(|_| failure("storage poisoned"))?
                        .insert(key(&request.key), request.value);
                }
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
        self.executions
            .lock()
            .map_err(|_| failure("routes poisoned"))?
            .insert(id.to_owned(), Arc::downgrade(execution));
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

    /// Every call loaded plugins made through the host so far, in order.
    pub fn calls(&self) -> bmux_plugin_sdk::Result<Vec<CallRecord>> {
        Ok(self
            .calls
            .lock()
            .map_err(|_| failure("routes poisoned"))?
            .clone())
    }

    fn record(&self, record: CallRecord) -> bmux_plugin_sdk::Result<()> {
        self.calls
            .lock()
            .map_err(|_| failure("routes poisoned"))?
            .push(record);
        Ok(())
    }

    fn grants_of(&self, plugin_id: &str) -> bmux_plugin_sdk::Result<BTreeSet<String>> {
        Ok(self
            .grants
            .lock()
            .map_err(|_| failure("routes poisoned"))?
            .get(plugin_id)
            .cloned()
            .unwrap_or_default())
    }

    fn execution(&self, plugin_id: &str) -> bmux_plugin_sdk::Result<Arc<LoadedExecution>> {
        self.executions
            .lock()
            .map_err(|_| failure("routes poisoned"))?
            .get(plugin_id)
            .and_then(Weak::upgrade)
            .ok_or_else(|| failure(format!("plugin '{plugin_id}' is not loaded")))
    }

    /// Run `context.command` on `plugin_id`'s instance, as a server runs a
    /// command: inside a callback entry of its own invocation (a child of
    /// `parent` for a nested plugin command, so the call chain's ancestry
    /// holds), with host dispatch bound to that entry and attributed to the
    /// plugin. A call the body makes outside its entry is refused.
    ///
    /// Every command runs on the plugin's loaded instance (the test host
    /// keeps no separate CLI instances), so a nested command back into a
    /// plugin already on the call chain is refused as recursion.
    pub async fn run_command(
        self: &Arc<Self>,
        plugin_id: &str,
        context: NativeCommandContext,
        parent: Option<&CallbackEntryLease>,
    ) -> bmux_plugin_sdk::Result<NativeOutcome> {
        let execution = self.execution(plugin_id)?;
        let invocation = execution.begin_invocation_scope()?;
        let binding = parent
            .map_or_else(
                || execution.bind_root_callback(invocation.clone(), ServiceCancellation::new()),
                |parent| {
                    execution.bind_child_callback(
                        parent,
                        invocation.clone(),
                        ServiceCancellation::new(),
                    )
                },
            )
            .map_err(|error| abandon_unstarted(&invocation, error))?;
        let routes = Arc::clone(self);
        let caller = plugin_id.to_owned();
        let granted = self.grants_of(plugin_id)?;
        let dispatch = binding.host_dispatch(Arc::new(move |entry| {
            Ok(Arc::new(Dispatch {
                caller: caller.clone(),
                granted: granted.clone(),
                routes: Arc::clone(&routes),
                client: None,
                parent: Some(entry.downgrade()),
            }))
        }));
        let id = execution
            .begin_with_callback_dispatch(
                NativeOperation::Command {
                    invocation_id: PluginInvocationId::new(),
                    context,
                },
                binding,
                Some(dispatch),
                None,
            )
            .map_err(|error| abandon_unstarted(&invocation, error))?;
        settle(&execution, id).await
    }

    /// Serve a nested plugin command (`plugin_command_run`) from `caller`,
    /// whose live callback entry `parent` the nested command runs under.
    async fn nested_command(
        self: Arc<Self>,
        caller: String,
        parent: Option<WeakCallbackEntryLease>,
        payload: Vec<u8>,
    ) -> bmux_plugin_sdk::Result<Vec<u8>> {
        // A generated client sends a checked frame and expects an accepted
        // one back; a legacy `plugin_command_run` sends the bare message.
        let checked = bmux_plugin_sdk::service_contract::is_checked(&payload);
        let message = if checked {
            bmux_plugin_sdk::service_contract::decode_for(
                bmux_plugin_sdk::cli_bridge::cli_command::INTERFACE_ID.as_str(),
                bmux_plugin_sdk::cli_bridge::cli_command::SERVICE_CONTRACT,
                &payload,
            )?
        } else {
            &payload
        };
        let request: PluginCliCommandRequest = bmux_plugin_sdk::decode_service_message(message)?;
        if request.protocol_version != bmux_plugin_sdk::CORE_CLI_BRIDGE_PROTOCOL_V1 {
            return Err(failure("unsupported plugin command protocol version"));
        }
        let parent = parent
            .as_ref()
            .and_then(WeakCallbackEntryLease::upgrade)
            .ok_or_else(|| {
                failure(format!(
                    "'{caller}': nested plugin command requires live callback dependency"
                ))
            })?;
        let context = command_context(
            &request.plugin_id,
            &request.command_name,
            request.arguments,
            NativeCommandInvocationSource::default(),
            self.connection(),
        );
        let outcome = self
            .run_command(&request.plugin_id, context, Some(&parent))
            .await;
        drop(parent);
        let response = match outcome? {
            NativeOutcome::Command(outcome) => match outcome.error {
                Some(error) => PluginCliCommandResponse::failed(outcome.exit_code, error),
                None => PluginCliCommandResponse::new(outcome.exit_code),
            },
            NativeOutcome::Error { message, .. } => return Err(failure(message)),
            other => return Err(failure(format!("unexpected command outcome {other:?}"))),
        };
        let response = bmux_plugin_sdk::encode_service_message(&response)?;
        Ok(if checked {
            bmux_plugin_sdk::service_contract::encode_response(&response)
        } else {
            response
        })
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
                            parent: None,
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
    fn poll_ready(
        &self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<bmux_plugin_sdk::Result<()>> {
        self.0.events.poll_ready(cx)
    }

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
        required_capabilities: [].into(),
        provided_capabilities: [].into(),
        services: [].into(),
        available_capabilities: [].into(),
        enabled_plugins: [].into(),
        plugin_search_roots: [].into(),
        host: host_metadata(),
        connection,
        settings: None,
        plugin_settings_map: BTreeMap::new().into(),
        caller_client_id: client,
        cancellation: CancellationToken::new(),
        host_kernel_bridge: None,
        host_service_port: None,
    })
}

async fn invoke(
    execution: &Arc<LoadedExecution>,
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
    /// The callback entry the dispatching invocation's body holds, for calls
    /// made inside it: the call-chain parent of a nested plugin command.
    pub parent: Option<WeakCallbackEntryLease>,
}

impl Dispatch {
    fn entered(&self) -> bool {
        self.parent
            .as_ref()
            .and_then(WeakCallbackEntryLease::upgrade)
            .is_some()
    }
}

/// Whether `request` runs a plugin command (`plugin_command_run`).
fn is_nested_command(request: &HostServiceOwnedRequest) -> bool {
    request.capability == bmux_plugin_sdk::CORE_CLI_COMMAND_CAPABILITY
        && request.kind == ServiceKind::Command
        && request.interface == bmux_plugin_sdk::CORE_CLI_COMMAND_INTERFACE_V1
        && request.operation == bmux_plugin_sdk::CORE_CLI_COMMAND_RUN_PLUGIN_OPERATION_V1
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

    /// Plugin services, and nested plugin commands (run under the caller's
    /// live entry), served asynchronously; each call is recorded as the host
    /// attributed it.
    fn invoke_async(
        &self,
        _: &bmux_plugin_runtime::InvocationScope,
        request: HostServiceOwnedRequest,
    ) -> PluginFuture<'static, bmux_plugin_sdk::Result<Vec<u8>>> {
        if let Err(error) = self.routes.record(CallRecord {
            caller: self.caller.clone(),
            interface: request.interface.clone(),
            operation: request.operation.clone(),
            entered: self.entered(),
        }) {
            return Box::pin(async move { Err(error) });
        }
        if is_nested_command(&request) {
            if !self.granted.contains(request.capability.as_str()) {
                let error = failure(format!(
                    "'{}' does not hold capability '{}'",
                    self.caller, request.capability
                ));
                return Box::pin(async move { Err(error) });
            }
            return Box::pin(Arc::clone(&self.routes).nested_command(
                self.caller.clone(),
                self.parent.clone(),
                request.payload,
            ));
        }
        self.routes
            .call_from(&self.caller, self.client, Some(&self.granted), request)
    }

    fn invoke_stream_async(
        &self,
        _: &bmux_plugin_runtime::InvocationScope,
        request: HostServiceOwnedRequest,
        stream: ServiceStreamContext,
    ) -> PluginFuture<'static, bmux_plugin_sdk::Result<Vec<u8>>> {
        if let Err(error) = self.routes.record(CallRecord {
            caller: self.caller.clone(),
            interface: request.interface.clone(),
            operation: request.operation.clone(),
            entered: self.entered(),
        }) {
            return Box::pin(async move { Err(error) });
        }
        self.routes
            .stream(&self.caller, Some(&self.granted), request, stream)
    }
}
