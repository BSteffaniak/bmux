//! Application routing over the shared scoped executor. Native v1 is not a
//! fallback: only explicitly process-packaged plugins use the legacy adapter.
#[cfg(test)]
#[path = "selected_tests.rs"]
mod selected_tests;
use super::load_process_plugin;
use super::process_host::ProcessCalls;
use bmux_config::BmuxConfig;
use bmux_plugin::{PluginRuntime, ProcessInvocation};
use bmux_plugin_runtime::PluginRuntimeScopeId;
use bmux_plugin_sdk::abi::{NativeOperation, NativeOutcome};
use bmux_plugin_sdk::{
    CURRENT_PLUGIN_ABI_VERSION, CURRENT_PLUGIN_API_VERSION, HostMetadata, HostScope,
    NativeCommandContext, NativeLifecycleContext, PluginCommandOutcome, PluginEvent,
};
use bmux_plugin_sdk::{PluginError, TypedServiceRegistrationContext, TypedServiceRegistry};
use std::{collections::BTreeMap, future::Future, sync::Arc};

/// What a host selects for every plugin it loads: its activation
/// registrations and its recording ports.
pub(in crate::runtime) struct HostSelection {
    pub registrations: bmux_plugin::ActivationRegistrationRegistry,
    pub recording: Option<crate::runtime::recording_bridge::RecordingHostPorts>,
}

pub(in crate::runtime) struct ExecutionOwner<'a> {
    pub cli_command: Option<&'a str>,
    pub runtime_owner: Option<crate::runtime_owner::RuntimeOwner>,
    pub runtime: PluginRuntimeScopeId,
    /// The host's activation registrations.
    pub registrations: bmux_plugin::ActivationRegistrationRegistry,
    /// The host's recording ports, offered to the plugins they serve.
    pub recording: Option<crate::runtime::recording_bridge::RecordingHostPorts>,
    pub loader: &'a bmux_plugin::NativePluginLoader,
    pub definitions: &'a BTreeMap<String, bmux_plugin_sdk::definition::PluginDefinition>,
    pub approval_store: Option<&'a bmux_config::artifact_approval::ArtifactApprovalStore>,
    pub runtime_dir: &'a std::path::Path,
}

impl ExecutionOwner<'_> {
    /// Where a process plugin's calls run.
    fn process_runtime(&self) -> Option<switchy_async::runtime::Handle> {
        let owner = self.runtime_owner.as_ref()?;
        Some(owner.handle().clone())
    }
}

#[derive(Clone)]
pub(in crate::runtime) struct ProductionPlugin {
    pub registered: bmux_plugin::RegisteredPlugin,
    pub declaration: bmux_plugin::PluginDeclaration,
    declaration_arc: Arc<bmux_plugin::PluginDeclaration>,
    /// The capabilities it declares to need (or use when there), as its service contexts
    /// name them.
    pub required_capabilities: Arc<[String]>,
    /// The capabilities it provides, likewise.
    pub provided_capabilities: Arc<[String]>,
    backend: Backend,
    active: Arc<switchy_thread::sync::atomic::AtomicBool>,
    kernel_grant: Option<super::kernel_policy::InstanceKernelGrant>,
    lifecycle_authority: Arc<
        switchy_thread::sync::OnceLock<
            crate::runtime::plugin_kernel::AuthenticatedServiceInvocation,
        >,
    >,
    builtins: Arc<switchy_thread::sync::OnceLock<Arc<bmux_plugin::InvocationHostBuiltins>>>,
    /// What the host advertises to this instance, once it is bound.
    services: Arc<switchy_thread::sync::OnceLock<bmux_plugin::AdvertisedServices>>,
    /// Shared by this instance's handles; each running call holds one more
    /// reference to the token inside.
    calls: Arc<CallToken>,
    /// The host's events that wait for this instance.
    events: Arc<super::event_queue::EventQueue>,
    /// The calls an active process plugin makes on its own.
    own_calls: Arc<switchy_thread::sync::Mutex<Option<ProcessCalls>>>,
    /// Where a process plugin's calls run.
    process_runtime: Option<switchy_async::runtime::Handle>,
}

/// Counts an instance's running calls by the references to it.
type CallToken = Arc<()>;

#[derive(Clone)]
enum Backend {
    Scoped(Arc<bmux_plugin::LoadedExecution>),
    Process(Arc<bmux_plugin::LoadedPlugin>),
}
pub(super) fn failure(details: impl Into<String>) -> PluginError {
    PluginError::ServiceProtocol {
        details: details.into(),
    }
}

/// A host call refused before it was dispatched: its invocation no longer
/// admits work, or the caller did not declare the capability. No effect
/// began, so the refusal is typed as such; a dynamic caller's port then sees
/// an explicit pre-dispatch rejection instead of an unknown transport failure,
/// which would poison the port and fail the plugin's deactivation.
fn not_dispatched(details: impl Into<String>) -> PluginError {
    PluginError::RejectedBeforeDispatch {
        details: details.into(),
    }
}

/// Release an invocation scope allocated for an operation that never started.
///
/// An operation refused after its scope was allocated (a closing activation,
/// exhausted capacity, a closed callback parent) never takes the scope over: an
/// unreleased one stays an unfinished child of the activation, which then can
/// never finish cleanup. Finish succeeds only when nothing owns the scope; a
/// scope that uncertain foreign work may own remains retained and is reported.
fn abandon_unstarted(
    invocation: &bmux_plugin_runtime::InvocationScope,
    error: PluginError,
) -> PluginError {
    if let Err(cleanup) = invocation.close() {
        return failure(format!(
            "operation admission failed: {error}; scope close failed: {cleanup}"
        ));
    }
    if let Err(cleanup) = invocation.finish() {
        return failure(format!(
            "operation admission failed: {error}; scope cleanup retained: {cleanup}"
        ));
    }
    error
}

fn observation_ack_error(id: u64, outcome: &NativeOutcome, error: &PluginError) -> PluginError {
    match outcome {
        NativeOutcome::Error { code, message } => failure(format!(
            "plugin operation {id} failed ({code}): {message}; retained cleanup/acknowledgement blocker: {error}"
        )),
        _ => failure(format!(
            "plugin operation {id} outcome acknowledgement failed; retained, not retried: {error}"
        )),
    }
}

/// Same-instance re-entry policy for one provider invocation.
///
/// Only a query whose operation the provider's declaration marks `@reentrant`
/// (BPDL-generated evidence) may enter while an ancestor entry of the same
/// instance is live; everything else keeps the default rejection.
fn provider_reentry(
    declaration: &bmux_plugin::PluginDeclaration,
    request: &bmux_plugin_sdk::ServiceRequest,
) -> bmux_plugin::CallbackReentry {
    let service = &request.service;
    let declared = service.kind == bmux_plugin_sdk::ServiceKind::Query
        && declaration.services.iter().any(|declared| {
            declared.capability == service.capability
                && declared.kind == service.kind
                && declared.interface_id == service.interface_id
                && declared.is_reentrant_query(&request.operation)
        });
    if declared {
        bmux_plugin::CallbackReentry::AllowQuery
    } else {
        bmux_plugin::CallbackReentry::Reject
    }
}

#[derive(Clone)]
pub(super) struct KernelServices {
    declaration: Arc<bmux_plugin::PluginDeclaration>,
    instance: bmux_plugin_runtime::PluginInstanceId,
    authority: Option<crate::runtime::plugin_kernel::AuthenticatedServiceInvocation>,
    services: bmux_plugin::AdvertisedServices,
    builtins: Arc<switchy_thread::sync::OnceLock<Arc<bmux_plugin::InvocationHostBuiltins>>>,
    command_route: Option<crate::runtime::plugin_kernel::CommandDispatch>,
    /// The instance's selected host reactor, never the polling thread's.
    runtime: switchy_async::runtime::Handle,
}

/// The host reactor explicitly selected for a scoped instance's callbacks.
fn host_runtime(
    execution: &bmux_plugin::LoadedExecution,
) -> bmux_plugin_sdk::Result<switchy_async::runtime::Handle> {
    execution
        .callback_runtime()
        .ok_or_else(|| failure("selected callback runtime is not bound"))
}

/// Pure in-memory host builtin interfaces that never perform blocking disk or
/// subprocess I/O and can execute directly without bouncing to a blocking
/// callback thread.
fn is_in_memory_host_builtin(interface: &str) -> bool {
    matches!(
        interface,
        "config-query/v1"
            | "volatile-state-query/v1"
            | "volatile-state-command/v1"
            | "logging-command/v1"
    )
}

impl KernelServices {
    fn declares_capability(&self, requested: &str) -> bool {
        self.declaration
            .required_capabilities
            .iter()
            .chain(&self.declaration.optional_capabilities)
            .chain(&self.declaration.provided_capabilities)
            .any(|capability| capability.as_str() == requested)
    }

    /// Host dispatch for one command operation bound to `binding`. Command
    /// bodies hold their callback entry for their whole run, so every call
    /// goes through that entry and carries it as its call-chain parent; a
    /// call outside it is refused.
    fn command_dispatch(
        self,
        binding: &bmux_plugin::CallbackBinding,
    ) -> Arc<dyn bmux_plugin_sdk::HostServiceDispatch> {
        binding.host_dispatch(Arc::new(move |entry| {
            Ok(Arc::new(self.with_callback_parent(entry)))
        }))
    }
    fn with_callback_parent(&self, entry: &bmux_plugin::CallbackEntryLease) -> Self {
        Self {
            declaration: Arc::clone(&self.declaration),
            instance: self.instance,
            authority: self
                .authority
                .clone()
                .map(|authority| authority.with_callback_parent(entry)),
            services: self.services.clone(),
            builtins: Arc::clone(&self.builtins),
            command_route: self
                .command_route
                .clone()
                .map(|route| route.with_parent(entry)),
            runtime: self.runtime.clone(),
        }
    }
    /// Answer host-intrinsic facts about this exact admitted invocation. No
    /// declaration or kernel grant is involved: the answer comes only from the
    /// invocation's authenticated server context or its issuing command route.
    fn invocation_intrinsic(
        &self,
        invocation: &bmux_plugin_runtime::InvocationScope,
        request: &bmux_plugin_sdk::HostServiceRequest<'_>,
    ) -> bmux_plugin_sdk::Result<Vec<u8>> {
        if request.kind != bmux_plugin_sdk::ServiceKind::Query
            || request.interface != bmux_plugin_sdk::CORE_INVOCATION_INTERFACE_V1
            || request.operation != bmux_plugin_sdk::CORE_INVOCATION_STREAM_ORIGIN_OPERATION_V1
            || !request.payload.is_empty()
        {
            return Err(failure("unsupported host invocation intrinsic"));
        }
        let origin = if let Some(authority) = &self.authority {
            authority.stream_origin(invocation)?
        } else if let Some(route) = &self.command_route {
            route.stream_origin(invocation)?
        } else {
            return Err(failure(
                "invocation origin requires an authenticated selected context",
            ));
        };
        bmux_plugin_sdk::encode_service_message(&origin)
    }

    async fn invoke_owned_blocking(
        self,
        invocation: bmux_plugin_runtime::InvocationScope,
        admission: bmux_plugin_runtime::AdmissionGuard,
        request: bmux_plugin_sdk::HostServiceOwnedRequest,
    ) -> bmux_plugin_sdk::Result<Vec<u8>> {
        // Keep scope ownership and authoritative server context through the
        // blocking callback. No request metadata creates authority, no result
        // failure triggers replay, and drop never claims to undo an effect.
        let runtime = self.runtime.clone();
        crate::runtime::plugin_kernel::AuthenticatedServiceInvocation::dispatch_host_callback(
            runtime,
            move || {
                let _admission = admission;
                bmux_plugin_sdk::HostServiceDispatch::invoke(
                    &self,
                    &invocation,
                    request.as_request(),
                )
            },
        )
        .await
    }

    /// Hands `request` to the server as this caller's, with the timeout it set.
    async fn invoke_on_server(
        &self,
        authority: &crate::runtime::plugin_kernel::AuthenticatedServiceInvocation,
        admission: bmux_plugin_runtime::AdmissionGuard,
        kind: bmux_ipc::InvokeServiceKind,
        request: bmux_plugin_sdk::HostServiceOwnedRequest,
    ) -> bmux_plugin_sdk::Result<Vec<u8>> {
        authority
            .invoke_service_async(
                admission,
                &self.declaration.id,
                request.capability,
                kind,
                request.interface,
                request.operation,
                request.payload,
                request.timeout,
            )
            .await
    }

    async fn invoke_owned(
        self,
        invocation: bmux_plugin_runtime::InvocationScope,
        request: bmux_plugin_sdk::HostServiceOwnedRequest,
    ) -> bmux_plugin_sdk::Result<Vec<u8>> {
        request.validate()?;
        if invocation.instance_id() != self.instance {
            return Err(failure("host service caller instance mismatch"));
        }
        let admission = invocation
            .try_admit()
            .map_err(|error| not_dispatched(error.to_string()))?;

        // Host-intrinsic stream provenance: O(1) direct read when backed by
        // an authenticated server context, zero thread hops.
        if request.capability == bmux_plugin_sdk::CORE_INVOCATION_CAPABILITY {
            if self.authority.is_some() {
                let _admission = admission;
                return self.invocation_intrinsic(&invocation, &request.as_request());
            }
            return self
                .invoke_owned_blocking(invocation, admission, request)
                .await;
        }

        if !self.declares_capability(&request.capability) {
            return Err(not_dispatched(
                "host service capability not declared by caller",
            ));
        }

        // Nested plugin CLI command on an authenticated server authority:
        // dispatch directly on the Tokio runtime without blocking a callback thread.
        if request.capability == bmux_plugin_sdk::CORE_CLI_COMMAND_CAPABILITY
            && request.kind == bmux_plugin_sdk::ServiceKind::Command
            && request.interface == bmux_plugin_sdk::CORE_CLI_COMMAND_INTERFACE_V1
            && request.operation == bmux_plugin_sdk::CORE_CLI_COMMAND_RUN_PLUGIN_OPERATION_V1
        {
            if self.command_route.is_none()
                && let Some(authority) = &self.authority
            {
                let _parent = authority.callback_parent()?.ok_or_else(|| {
                    failure("nested plugin command requires live callback dependency")
                })?;
                let kind = bmux_ipc::InvokeServiceKind::Command;
                return self
                    .invoke_on_server(authority, admission, kind, request)
                    .await;
            }
            return self
                .invoke_owned_blocking(invocation, admission, request)
                .await;
        }

        let services = self.services.get();
        let selected_service = services.iter().find(|service| {
            service.capability.as_str() == request.capability
                && service.kind == request.kind
                && service.interface_id == request.interface
        });
        let can_check_builtins_inline = selected_service.is_some_and(|service| {
            matches!(service.provider, bmux_plugin_sdk::ProviderId::Plugin(_))
                || is_in_memory_host_builtin(service.interface_id.as_str())
                || !bmux_plugin::is_host_builtin(service.interface_id.as_str())
        });
        if let Some(builtins) = self.builtins.get() {
            if can_check_builtins_inline {
                if let Some(response) = builtins.try_invoke(&invocation, &request.as_request())? {
                    return Ok(response);
                }
            } else {
                // Storage I/O, CLI builtins, or unadvertised-service diagnostics
                // stay on the blocking callback executor.
                return self
                    .invoke_owned_blocking(invocation, admission, request)
                    .await;
            }
        } else if let Some(service) = selected_service
            && matches!(service.provider, bmux_plugin_sdk::ProviderId::Host)
        {
            return Err(failure(
                "selected host primitives have not been bound to runtime roots",
            ));
        }

        // Direct async dispatch onto the Tokio runtime for in-process server
        // invocations: zero HostCallbackExecutor slots, zero OS thread hops,
        // zero bmux-host-dispatch serialization, zero outer IPC encode/decode.
        if let Some(authority) = &self.authority {
            let kind = match request.kind {
                bmux_plugin_sdk::ServiceKind::Query => bmux_ipc::InvokeServiceKind::Query,
                bmux_plugin_sdk::ServiceKind::Command => bmux_ipc::InvokeServiceKind::Command,
                bmux_plugin_sdk::ServiceKind::Event => {
                    return Err(failure("unsupported host service kind"));
                }
            };
            return self
                .invoke_on_server(authority, admission, kind, request)
                .await;
        }

        self.invoke_owned_blocking(invocation, admission, request)
            .await
    }

    /// Run a plugin command requested from inside another plugin's callback.
    fn invoke_nested_cli_command(
        &self,
        invocation: &bmux_plugin_runtime::InvocationScope,
        request: bmux_plugin_sdk::HostServiceRequest<'_>,
    ) -> bmux_plugin_sdk::Result<Vec<u8>> {
        // Nested commands must inherit this actual entry's issuing route,
        // never the instance-cached builtin executor or another TLS route.
        // A server service callback has an authenticated server invocation,
        // not a CLI transport. Dispatch on that invocation only while its
        // actual callback entry is live; never fall back to lifecycle roots.
        if self.command_route.is_none()
            && let Some(authority) = &self.authority
        {
            let _parent = authority.callback_parent()?.ok_or_else(|| {
                failure("nested plugin command requires live callback dependency")
            })?;
            let bytes = bmux_ipc::encode(&bmux_ipc::Request::InvokeService {
                capability: request.capability.into(),
                kind: bmux_ipc::InvokeServiceKind::Command,
                interface_id: request.interface.into(),
                operation: request.operation.into(),
                payload: request.payload.to_vec(),
            })
            .map_err(|error| failure(error.to_string()))?;
            return match authority
                .clone()
                .with_plugin_caller(&self.declaration.id)
                .with_call_timeout(request.timeout)
                .execute_response_scoped(invocation, &bytes)?
            {
                bmux_ipc::ResponsePayload::ServiceInvoked { payload } => Ok(payload),
                _ => Err(failure("unexpected authenticated nested command response")),
            };
        }
        let route = match &self.command_route {
            Some(route) if route.parent().is_some() => route.clone(),
            Some(_) => {
                return Err(failure(
                    "nested plugin command requires live callback dependency",
                ));
            }
            None => {
                return Err(failure(
                    "nested plugin command requires selected invocation transport",
                ));
            }
        };
        crate::runtime::plugin_kernel::scoped_cli_executor_with_dispatch(
            self.declaration.id.as_str(),
            Some(route.run_by(self.declaration.id.as_str())),
        )
        .map_err(|error| failure(error.to_string()))?
        .invoke(request)
    }
}

/// A provider's frames delivered under the calling invocation's identity.
struct CallerFrames(bmux_plugin_sdk::ServiceStreamContext);
impl bmux_plugin_sdk::ServiceEventSink for CallerFrames {
    fn poll_ready(
        &self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<bmux_plugin_sdk::Result<()>> {
        self.0.events.poll_ready(cx)
    }

    fn emit_event(&self, event: bmux_plugin_sdk::ServiceEvent) -> bmux_plugin_sdk::Result<()> {
        self.0.events.emit_event(bmux_plugin_sdk::ServiceEvent {
            invocation_id: self.0.invocation_id.clone(),
            payload: event.payload,
        })
    }
}

impl bmux_plugin_sdk::HostServiceDispatch for KernelServices {
    fn selected_service_availability(
        &self,
        invocation: &bmux_plugin_runtime::InvocationScope,
        key: bmux_plugin_sdk::typed_dispatch::ServiceAvailabilityKey,
    ) -> bmux_plugin_sdk::definition::PluginFuture<
        'static,
        bmux_plugin_sdk::Result<bmux_plugin_sdk::typed_dispatch::SelectedServiceAvailability>,
    > {
        let host = self.clone();
        let invocation = invocation.clone();
        Box::pin(async move {
            key.validate()?;
            if invocation.instance_id() != host.instance {
                return Err(failure("host availability caller instance mismatch"));
            }
            let _admission = invocation
                .try_admit()
                .map_err(|error| not_dispatched(error.to_string()))?;
            if !host.declares_capability(&key.capability) {
                return Err(not_dispatched(
                    "host availability capability not declared by caller",
                ));
            }
            let authority = host
                .authority
                .as_ref()
                .ok_or_else(|| failure("availability requires authenticated selected context"))?;
            authority.selected_service_availability(&invocation, &key)
        })
    }

    fn invoke_async(
        &self,
        invocation: &bmux_plugin_runtime::InvocationScope,
        request: bmux_plugin_sdk::HostServiceOwnedRequest,
    ) -> bmux_plugin_sdk::definition::PluginFuture<'static, bmux_plugin_sdk::Result<Vec<u8>>> {
        Box::pin(self.clone().invoke_owned(invocation.clone(), request))
    }

    /// Streaming calls take the unary route's checks (instance, admission,
    /// declared capability) and go through the authenticated server
    /// invocation; frames reach the caller under its own invocation id.
    fn invoke_stream_async(
        &self,
        invocation: &bmux_plugin_runtime::InvocationScope,
        request: bmux_plugin_sdk::HostServiceOwnedRequest,
        stream: bmux_plugin_sdk::ServiceStreamContext,
    ) -> bmux_plugin_sdk::definition::PluginFuture<'static, bmux_plugin_sdk::Result<Vec<u8>>> {
        let host = self.clone();
        let invocation = invocation.clone();
        Box::pin(async move {
            if invocation.instance_id() != host.instance {
                return Err(failure("host service caller instance mismatch"));
            }
            if !host.declares_capability(&request.capability) {
                return Err(not_dispatched(
                    "host service capability not declared by caller",
                ));
            }
            let authority = host.authority.as_ref().ok_or_else(|| {
                failure("streaming host calls need an authenticated server invocation")
            })?;
            let events = bmux_plugin_sdk::ServiceEventSinkHandle::new(CallerFrames(stream.clone()));
            authority
                .clone()
                .with_plugin_caller(&host.declaration.id)
                .invoke_stream(&invocation, request, events)
                .await
        })
    }

    fn invoke(
        &self,
        invocation: &bmux_plugin_runtime::InvocationScope,
        request: bmux_plugin_sdk::HostServiceRequest<'_>,
    ) -> bmux_plugin_sdk::Result<Vec<u8>> {
        if invocation.instance_id() != self.instance {
            return Err(failure("host service caller instance mismatch"));
        }
        let _admission = invocation
            .try_admit()
            .map_err(|error| not_dispatched(error.to_string()))?;
        if request.capability == bmux_plugin_sdk::CORE_INVOCATION_CAPABILITY {
            return self.invocation_intrinsic(invocation, &request);
        }
        if !self.declares_capability(request.capability) {
            return Err(not_dispatched(
                "host service capability not declared by caller",
            ));
        }
        if request.capability == bmux_plugin_sdk::CORE_CLI_COMMAND_CAPABILITY
            && request.kind == bmux_plugin_sdk::ServiceKind::Command
            && request.interface == bmux_plugin_sdk::CORE_CLI_COMMAND_INTERFACE_V1
            && request.operation == bmux_plugin_sdk::CORE_CLI_COMMAND_RUN_PLUGIN_OPERATION_V1
        {
            return self.invoke_nested_cli_command(invocation, request);
        }
        let services = self.services.get();
        let selected_service = services.iter().find(|service| {
            service.capability.as_str() == request.capability
                && service.kind == request.kind
                && service.interface_id == request.interface
        });
        if let Some(builtins) = self.builtins.get() {
            if let Some(response) = builtins.try_invoke(invocation, &request)? {
                return Ok(response);
            }
        } else if let Some(service) = selected_service
            && matches!(service.provider, bmux_plugin_sdk::ProviderId::Host)
        {
            return Err(failure(
                "selected host primitives have not been bound to runtime roots",
            ));
        }
        let kind = match request.kind {
            bmux_plugin_sdk::ServiceKind::Query => bmux_ipc::InvokeServiceKind::Query,
            bmux_plugin_sdk::ServiceKind::Command => bmux_ipc::InvokeServiceKind::Command,
            bmux_plugin_sdk::ServiceKind::Event => {
                return Err(failure("unsupported host service kind"));
            }
        };
        let bytes = bmux_ipc::encode(&bmux_ipc::Request::InvokeService {
            capability: request.capability.into(),
            kind,
            interface_id: request.interface.into(),
            operation: request.operation.into(),
            payload: request.payload.to_vec(),
        })
        .map_err(|error| failure(error.to_string()))?;
        if let Some(authority) = &self.authority {
            return match authority
                .clone()
                .with_plugin_caller(&self.declaration.id)
                .with_call_timeout(request.timeout)
                .execute_response_scoped(invocation, &bytes)?
            {
                bmux_ipc::ResponsePayload::ServiceInvoked { payload } => Ok(payload),
                _ => Err(failure("unexpected authenticated service response")),
            };
        }
        if let Some(route) = &self.command_route {
            // Attribution is the declaration this host bound to the admitted
            // instance (checked above), never anything in the request.
            return route.invoke(invocation, Some(&self.declaration.id), &request);
        }
        Err(failure(
            "scoped host service invocation has no explicit authenticated dispatch context",
        ))
    }
}

// This routing facade preserves the SDK's public PluginError contract; boxing
// it here would change the loader/service interface and discard typed errors.
#[allow(clippy::result_large_err)]
fn names<'a>(capabilities: impl IntoIterator<Item = &'a HostScope>) -> Arc<[String]> {
    capabilities.into_iter().map(ToString::to_string).collect()
}

impl ProductionPlugin {
    pub(in crate::runtime) fn load(
        plugin: &bmux_plugin::RegisteredPlugin,
        host: &HostMetadata,
        capabilities: &BTreeMap<HostScope, bmux_plugin::CapabilityProvider>,
        config: &BmuxConfig,
        owner: ExecutionOwner<'_>,
    ) -> bmux_plugin_sdk::Result<Self> {
        Self::load_component(
            plugin,
            host,
            capabilities,
            config,
            owner,
            super::deployed_component_role(&plugin.manifest).map_err(|error| *error)?,
        )
    }

    pub(in crate::runtime) fn load_component(
        plugin: &bmux_plugin::RegisteredPlugin,
        host: &HostMetadata,
        capabilities: &BTreeMap<HostScope, bmux_plugin::CapabilityProvider>,
        config: &BmuxConfig,
        owner: ExecutionOwner<'_>,
        role: bmux_plugin_sdk::definition::ComponentRole,
    ) -> bmux_plugin_sdk::Result<Self> {
        let mut kernel_grant = None;
        let process_runtime = owner.process_runtime();
        let builtins = Arc::new(switchy_thread::sync::OnceLock::new());
        let backend = if plugin.manifest.runtime == PluginRuntime::Process {
            Backend::Process(Arc::new(load_process_plugin(plugin, host, capabilities)?))
        } else {
            let runtime_owner = owner.runtime_owner.ok_or_else(|| failure(
                "selected plugin execution requires actual primary runtime owner; use run_cli_with_runtime"))?;
            let selected = Self::select(plugin, role)?;
            let kernel_approval = super::trusted_bundled_kernel_policy(plugin)?
                .map(|policy| policy.approve(&selected))
                .transpose()?;
            let native_approval = owner
                .approval_store
                .map(|store| {
                    super::kernel_policy::NativeKernelApproval::for_selected(
                        store,
                        &selected,
                        owner.runtime_dir,
                        matches!(
                            config.plugins.sources.get(&plugin.manifest.id),
                            Some(bmux_config::PluginSourceConfig::Dynamic { .. })
                        ),
                    )
                })
                .transpose()?
                .flatten();
            let capabilities = capabilities
                .keys()
                .map(ToString::to_string)
                .collect::<Vec<_>>();
            let loader = owner.loader.with_libraries(runtime_owner.libraries());
            // Startup explicitly selects trusted native execution; shared loading
            // pins copied artifact bytes and verifies embedded identity.
            let execution = unsafe {
                // A host definition overrides only the bundled implementation;
                // a dynamic selection loads the library's own definition.
                if let Some(definition) = owner
                    .definitions
                    .get(&plugin.manifest.id)
                    .filter(|_| plugin.bundled_static)
                {
                    loader.load_selected_execution_with_definition(
                        &selected,
                        owner.runtime,
                        &capabilities,
                        definition.clone(),
                        switchy_async::runtime::Handle::current(),
                        owner.cli_command,
                    )
                } else {
                    loader.load_selected_execution_with_owner(
                        &selected,
                        owner.runtime,
                        &capabilities,
                        switchy_async::runtime::Handle::current(),
                        owner.cli_command,
                    )
                }
            }?;
            execution
                .bind_callback_runtime_owner(runtime_owner.handle().clone(), runtime_owner.pin())?;
            kernel_grant = if let Some(approval) = native_approval {
                Some(approval.bind_created(&execution, owner.runtime)?)
            } else {
                kernel_approval
                    .map(|approval| approval.bind_created(&execution))
                    .transpose()?
            };
            execution.bind_registrations(owner.registrations)?;
            if let Some(binder) = owner
                .recording
                .as_ref()
                .and_then(|recording| recording.binder_for(plugin.declaration.id.as_str()))
            {
                execution.bind_activation_binder(binder)?;
            }
            Backend::Scoped(execution)
        };
        let declaration_arc = Arc::new(plugin.declaration.clone());
        Ok(Self {
            registered: plugin.clone(),
            declaration: plugin.declaration.clone(),
            declaration_arc,
            required_capabilities: names(
                plugin
                    .declaration
                    .required_capabilities
                    .iter()
                    .chain(&plugin.declaration.optional_capabilities),
            ),
            provided_capabilities: names(&plugin.declaration.provided_capabilities),
            backend,
            active: Arc::new(switchy_thread::sync::atomic::AtomicBool::new(false)),
            kernel_grant,
            lifecycle_authority: Arc::new(switchy_thread::sync::OnceLock::new()),
            builtins,
            services: Arc::new(switchy_thread::sync::OnceLock::new()),
            calls: Arc::default(),
            events: Arc::default(),
            own_calls: Arc::default(),
            process_runtime,
        })
    }

    /// `plugin`'s `role` component, checked against this host's API and ABI.
    fn select(
        plugin: &bmux_plugin::RegisteredPlugin,
        role: bmux_plugin_sdk::definition::ComponentRole,
    ) -> bmux_plugin_sdk::Result<bmux_plugin::SelectedPluginCandidate> {
        // Its own library when the plugin is installed as two.
        let plugin = plugin.component(role).unwrap_or(plugin);
        let mut inventory = bmux_plugin::PluginCandidateInventory::new();
        inventory.add_registered_plugin(plugin)?;
        inventory.select(&bmux_plugin::PluginSelectionRequest {
            plugin_id: plugin.manifest.id.clone(),
            role,
            preference: if plugin.bundled_static {
                bmux_plugin::PluginCandidatePreference::Bundled
            } else {
                bmux_plugin::PluginCandidatePreference::Dynamic {
                    manifest_path: plugin.manifest_path.clone(),
                }
            },
            plugin_api: CURRENT_PLUGIN_API_VERSION,
            native_abi: CURRENT_PLUGIN_ABI_VERSION,
            contracts: Vec::new(),
        })
    }

    /// Whether a service, command or event runs on this instance.
    pub(in crate::runtime) fn has_running_calls(&self) -> bool {
        CallToken::strong_count(&self.calls) > 1
    }

    /// The tasks and blocking jobs this instance started that still run.
    pub(in crate::runtime) fn background_work(&self) -> Vec<String> {
        match &self.backend {
            Backend::Process(_) => Vec::new(),
            Backend::Scoped(execution) => execution.pending_background_work(),
        }
    }

    /// Why this instance may still be at work, or `None` once it deactivated
    /// and everything it started ended. Releasing an instance only reports
    /// blocking work that outlasted the teardown deadline, so ask here.
    pub(in crate::runtime) fn unfinished(&self) -> Option<String> {
        let Backend::Scoped(execution) = &self.backend else {
            return None;
        };
        let running = self.background_work();
        if !running.is_empty() {
            return Some(format!("it still runs {}", running.join(", ")));
        }
        (!execution.is_destroyed()).then(|| "it did not deactivate".to_string())
    }

    pub(in crate::runtime) const fn is_scoped(&self) -> bool {
        matches!(self.backend, Backend::Scoped(_))
    }

    fn can_dispatch_direct_async(
        &self,
        authority: &crate::runtime::plugin_kernel::AuthenticatedServiceInvocation,
    ) -> bool {
        self.registered.bundled_static
            && matches!(self.backend, Backend::Scoped(_))
            && authority.runtime_is_multi_thread()
    }

    /// What a process plugin's calls run as while it serves an invocation:
    /// `authority` or `command_route`, or its lifecycle's authority without
    /// either. None for a plugin that calls nobody (`process_protocol = 1`).
    fn process_calls(
        &self,
        plugin: &bmux_plugin::LoadedPlugin,
        services: &[bmux_plugin_sdk::RegisteredService],
        authority: Option<crate::runtime::plugin_kernel::AuthenticatedServiceInvocation>,
        command_route: Option<&crate::runtime::plugin_kernel::CommandDispatch>,
    ) -> bmux_plugin_sdk::Result<Option<ProcessCalls>> {
        if !plugin.calls_host() {
            return Ok(None);
        }
        let authority = authority.or_else(|| self.lifecycle_authority.get().cloned());
        let runtime = authority
            .as_ref()
            .map(|authority| authority.runtime_handle().clone())
            .or_else(|| self.process_runtime.clone())
            .or_else(|| switchy_async::runtime::Handle::try_current().ok())
            .ok_or_else(|| failure("no runtime for the calls of a process plugin"))?;
        ProcessCalls::new(runtime.clone(), |instance| KernelServices {
            declaration: Arc::clone(&self.declaration_arc),
            instance,
            authority,
            services: self.advertised(services),
            builtins: Arc::clone(&self.builtins),
            command_route: command_route.cloned(),
            runtime,
        })
        .map(Some)
    }

    /// Serve `context` on a process plugin, streaming to `events` if there are
    /// any. The plugin is told when nobody waits for it any more.
    fn invoke_process_service(
        &self,
        plugin: &bmux_plugin::LoadedPlugin,
        context: &bmux_plugin_sdk::NativeServiceContext,
        authority: &crate::runtime::plugin_kernel::AuthenticatedServiceInvocation,
        events: Option<bmux_plugin_sdk::ServiceEventSinkHandle>,
    ) -> bmux_plugin_sdk::Result<bmux_plugin_sdk::ServiceResponse> {
        let calls = self.process_calls(plugin, &context.services, Some(authority.clone()), None)?;
        let with = ProcessInvocation {
            host: calls.as_ref().map(ProcessCalls::host),
            cancellation: Some(authority.cancellation()),
            events,
        };
        authority.with_legacy_process_context(|| plugin.invoke_service_with(context, &with))
    }

    /// The list this instance's host calls resolve in, which starts as
    /// `services`.
    fn advertised(
        &self,
        services: &[bmux_plugin_sdk::RegisteredService],
    ) -> bmux_plugin::AdvertisedServices {
        self.services
            .get_or_init(|| services.to_vec().into())
            .clone()
    }

    /// Replace what the host advertises to this running instance. One that
    /// is not bound yet takes the list of the context it is activated with.
    pub(in crate::runtime) fn advertise(
        &self,
        services: &Arc<[bmux_plugin_sdk::RegisteredService]>,
    ) {
        if let Some(advertised) = self.services.get() {
            advertised.set(Arc::clone(services));
        }
    }

    async fn observe_direct(
        execution: &bmux_plugin::LoadedExecution,
        id: u64,
    ) -> bmux_plugin_sdk::Result<NativeOutcome> {
        let outcome = std::future::poll_fn(|cx| match execution.poll(id, cx) {
            Ok(std::task::Poll::Ready(outcome)) => std::task::Poll::Ready(Ok(outcome)),
            Ok(std::task::Poll::Pending) => std::task::Poll::Pending,
            Err(error) => std::task::Poll::Ready(Err(error)),
        })
        .await?;
        execution
            .acknowledge(id)
            .await
            .map_err(|error| observation_ack_error(id, &outcome, &error))?;
        match outcome {
            NativeOutcome::Error { code, message } => {
                Err(failure(format!("plugin outcome {code}: {message}")))
            }
            outcome => Ok(outcome),
        }
    }

    async fn observe(
        execution: &Arc<bmux_plugin::LoadedExecution>,
        id: u64,
    ) -> bmux_plugin_sdk::Result<NativeOutcome> {
        Self::observe_with_cleanup(execution, id, false).await
    }

    async fn observe_with_cleanup(
        execution: &Arc<bmux_plugin::LoadedExecution>,
        id: u64,
        deactivation: bool,
    ) -> bmux_plugin_sdk::Result<NativeOutcome> {
        // Waker-driven: the operation (or its loader-side settlement,
        // cancellation, deadline, or legacy-guest repoll) wakes this signal.
        // No observer-imposed deadline: timeouts are explicit caller policy.
        let signal = bmux_plugin::OperationSignal::new();
        let outcome = loop {
            let waker = signal.waker();
            let owned = Arc::clone(execution);
            // Legacy author hooks and services may synchronously call typed
            // hosts while being polled. Poll them on the bounded callback
            // executor, never a Tokio worker; keep the actual observer waker.
            let polled = crate::runtime::plugin_kernel::AuthenticatedServiceInvocation::dispatch_host_callback(
                host_runtime(execution)?,
                move || owned.poll(id, &mut std::task::Context::from_waker(&waker)),
            ).await?;
            if let std::task::Poll::Ready(outcome) = polled {
                break outcome;
            }
            signal.wait().await?;
        };
        let acknowledgement = if deactivation
            && matches!(outcome, NativeOutcome::Unit)
            && execution
                .scope()
                .state()
                .map_err(|error| failure(error.to_string()))?
                == bmux_plugin_runtime::LifecycleState::CleanupRequired
        {
            // Only successful terminal deactivation can prove repair. The
            // loader checks retirement/resources before discarding failures.
            execution.acknowledge_repaired_cleanup(id).await
        } else {
            execution.acknowledge(id).await
        };
        acknowledgement.map_err(|error| observation_ack_error(id, &outcome, &error))?;
        match outcome {
            NativeOutcome::Error { code, message } => {
                Err(failure(format!("plugin outcome {code}: {message}")))
            }
            outcome => Ok(outcome),
        }
    }

    fn observe_sync(
        execution: &bmux_plugin::LoadedExecution,
        id: u64,
    ) -> bmux_plugin_sdk::Result<NativeOutcome> {
        // Synchronous CLI callbacks cannot enter a second async runtime. Block
        // on a waker-driven signal: no periodic polling and no hidden deadline.
        let signal = bmux_plugin::OperationSignal::new();
        let waker = signal.waker();
        let mut cx = std::task::Context::from_waker(&waker);
        let outcome = loop {
            if let std::task::Poll::Ready(outcome) = execution.poll(id, &mut cx)? {
                break outcome;
            }
            signal.wait_blocking()?;
        };
        let mut ack = std::pin::pin!(execution.acknowledge(id));
        loop {
            if let std::task::Poll::Ready(result) = ack.as_mut().poll(&mut cx) {
                result.map_err(|error| observation_ack_error(id, &outcome, &error))?;
                break;
            }
            signal.wait_blocking()?;
        }
        match outcome {
            NativeOutcome::Error { code, message } => {
                Err(failure(format!("plugin outcome {code}: {message}")))
            }
            outcome => Ok(outcome),
        }
    }

    fn bind_host_builtins(
        &self,
        connection: &bmux_plugin_sdk::HostConnectionInfo,
        services: &[bmux_plugin_sdk::RegisteredService],
        settings: &BTreeMap<String, bmux_toml::Value>,
    ) -> bmux_plugin_sdk::Result<()> {
        if self.builtins.get().is_some() {
            return Ok(());
        }
        let granted: Vec<HostScope> = self
            .declaration
            .required_capabilities
            .iter()
            .chain(self.declaration.optional_capabilities.iter())
            .chain(self.declaration.provided_capabilities.iter())
            .cloned()
            .collect();
        let cli = if granted.iter().any(|capability: &HostScope| {
            capability.as_str() == bmux_plugin_sdk::CORE_CLI_COMMAND_CAPABILITY
        }) {
            Some(
                crate::runtime::plugin_kernel::scoped_cli_executor(self.declaration.id.as_str())
                    .map_err(|error| {
                        failure(format!("selected CLI executor binding failed: {error:#}"))
                    })?,
            )
        } else {
            None
        };
        let primitives = bmux_plugin::InvocationHostBuiltins::new(
            bmux_plugin::PluginId::new(self.declaration.id.as_str())?,
            connection.clone(),
            self.advertised(services),
            granted,
            settings.clone(),
            cli,
        )?;
        self.builtins
            .set(Arc::new(primitives))
            .map_err(|_| failure("host primitive binding raced; instance requires recovery"))?;
        Ok(())
    }

    pub(in crate::runtime) fn bind_lifecycle_authority(
        &self,
        context: bmux_server::ServiceInvokeContext,
    ) -> bmux_plugin_sdk::Result<()> {
        self.lifecycle_authority
            .set(crate::runtime::plugin_kernel::AuthenticatedServiceInvocation::new(context))
            .map_err(|_| failure("lifecycle authority already bound"))
    }

    /// Offer this instance's activations views of the host event bus and
    /// the host's ports (`ports`), each scoped to the activation, in either
    /// packaging mode. A process plugin's declared publications reach the
    /// event bus; it returns `false` because the ports stay in process.
    pub(in crate::runtime) fn bind_host_handles(
        &self,
        bus: &Arc<bmux_plugin::EventBus>,
        ports: &Arc<bmux_plugin::ActivationBinder>,
    ) -> bmux_plugin_sdk::Result<bool> {
        match &self.backend {
            Backend::Scoped(execution) => {
                execution.bind_event_bus(bus)?;
                execution.bind_activation_binder(Arc::clone(ports))?;
                Ok(true)
            }
            // A process plugin publishes its declared event kinds through its
            // protocol (`ProcessInvocationResponse::Publish`) onto this bus;
            // the in-process host objects cannot reach it.
            Backend::Process(plugin) => {
                plugin.bind_event_bus(Arc::clone(bus));
                follow_stream_requests(plugin, bus);
                Ok(false)
            }
        }
    }

    /// Register a trusted host activation binder before this instance activates.
    pub(in crate::runtime) fn bind_activation_binder(
        &self,
        binder: Arc<bmux_plugin::ActivationBinder>,
    ) -> bmux_plugin_sdk::Result<()> {
        match &self.backend {
            Backend::Scoped(execution) => execution.bind_activation_binder(binder),
            Backend::Process(_) => Err(failure(
                "host activation capabilities cannot reach a process-packaged plugin",
            )),
        }
    }

    /// Activate a host-owned instance once for its owner's lifetime. No
    /// per-command transport is captured as the activation's host route: each
    /// later command binds its own dispatch.
    pub(in crate::runtime) fn activate_owned(
        &self,
        context: &NativeCommandContext,
    ) -> bmux_plugin_sdk::Result<()> {
        let Backend::Scoped(execution) = &self.backend else {
            return Err(failure("host-owned activation requires a scoped instance"));
        };
        if self
            .active
            .load(switchy_thread::sync::atomic::Ordering::Acquire)
        {
            return Ok(());
        }
        let mut context = context.clone();
        context.host_kernel_bridge = None;
        self.bind_host_builtins(
            &context.connection,
            &context.services,
            &context.plugin_settings_map,
        )?;
        self.activate_scoped_command(execution, &context, None)
    }

    /// Activate this instance for a server's lifetime.
    pub(in crate::runtime) async fn activate_async(
        &self,
        context: &NativeLifecycleContext,
    ) -> bmux_plugin_sdk::Result<i32> {
        self.bind_host_builtins(
            &context.connection,
            &context.services,
            &context.plugin_settings_map,
        )?;
        match &self.backend {
            Backend::Process(plugin) => {
                let calls = self.process_calls(plugin, &context.services, None, None)?;
                let with = ProcessInvocation {
                    host: calls.as_ref().map(ProcessCalls::host),
                    ..ProcessInvocation::default()
                };
                let activated = on_blocking_worker(plugin, context, move |plugin, context| {
                    plugin.activate_with(context, &with)
                })
                .await;
                if activated.is_ok() {
                    self.set_own_calls(calls);
                    self.active
                        .store(true, switchy_thread::sync::atomic::Ordering::Release);
                }
                activated
            }
            Backend::Scoped(execution) => {
                // A command's activation does without a bus; a server's would
                // leave everything that follows the plugin's events stale.
                if !execution.has_event_bus() {
                    switchy_log::warn!(
                        plugin_id = %context.plugin_id,
                        "server activates a plugin without an event bus; its events are disabled"
                    );
                }
                let lifecycle_host = Arc::new(KernelServices {
                    declaration: Arc::clone(&self.declaration_arc),
                    instance: execution.scope().id(),
                    authority: self.lifecycle_authority.get().cloned(),
                    services: self.advertised(&context.services),
                    builtins: Arc::clone(&self.builtins),
                    command_route: None,
                    runtime: host_runtime(execution)?,
                });
                execution.bind_host_dispatch(lifecycle_host.clone())?;
                let lifecycle_execution = Arc::downgrade(execution);
                execution.bind_lifecycle_callback_factory(Arc::new(move |root| {
                    let callback = if let Some(authority) = &lifecycle_host.authority {
                        if let Some(parent) = authority.callback_parent()? {
                            Some(
                                lifecycle_execution
                                    .upgrade()
                                    .ok_or_else(|| {
                                        failure("lifecycle execution owner unavailable")
                                    })?
                                    .bind_child_callback(
                                        &parent,
                                        root.invocation().clone(),
                                        bmux_plugin_sdk::ServiceCancellation::new(),
                                    )?,
                            )
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    let binding = callback.as_ref().unwrap_or(root);
                    let selected = lifecycle_host.clone();
                    let host = binding.host_dispatch(Arc::new(move |entry| {
                        Ok(Arc::new((selected).with_callback_parent(entry)))
                    }));
                    Ok(bmux_plugin::LifecycleCallbackDispatch {
                        callback,
                        host: Some(host),
                        kernel: None,
                    })
                }))?;
                let mut context = context.clone();
                context.host_kernel_bridge = None;
                let id = execution.begin_activation(context, self.registered.manifest.concurrency)
                    .map_err(|error| failure(format!(
                        "selected lifecycle activation admission failed: plugin={} error={error}",
                        self.registered.manifest.id,
                    )))?;
                match Self::observe(execution, id).await? {
                    NativeOutcome::Unit => {
                        self.active
                            .store(true, switchy_thread::sync::atomic::Ordering::Release);
                        Ok(0)
                    }
                    _ => Err(failure("unexpected activation outcome")),
                }
            }
        }
    }
    /// Let this plugin own the extension points under its id in `points`,
    /// and offer each of its activations the port to read them (in process,
    /// or over plug-rt for a dynamic library). Process plugins own none.
    pub(in crate::runtime) fn bind_owned_extensions(
        &self,
        points: &Arc<bmux_plugin::ExtensionPoints>,
    ) {
        let Backend::Scoped(execution) = &self.backend else {
            return;
        };
        // A dynamic artifact without a plug-rt table cannot be served the
        // port; it owns no points.
        if let Err(error) = execution.bind_activation_binder(bmux_plugin::owned_extensions::binder(
            Arc::clone(points),
            self.declaration.id.as_str().to_owned(),
        )) {
            switchy_log::debug!(
                plugin_id = self.declaration.id.as_str(),
                %error,
                "plugin owns no extension points"
            );
            return;
        }
        points.adopt_owner(self.declaration.id.as_str());
    }

    /// Hand `points` the extension contributions of this active instance;
    /// each one calls back into the instance across its packaging boundary.
    pub(in crate::runtime) async fn contribute_extensions(
        &self,
        points: &bmux_plugin::ExtensionPoints,
    ) -> bmux_plugin_sdk::Result<()> {
        let Backend::Scoped(execution) = &self.backend else {
            return Ok(());
        };
        let id = execution.begin(NativeOperation::Registrations)?;
        let NativeOutcome::Registrations(registrations) = Self::observe(execution, id).await?
        else {
            return Err(failure("unexpected registrations outcome"));
        };
        let invoker: Arc<dyn bmux_plugin::ExtensionInvoker> =
            Arc::new(InstanceExtensions(Arc::downgrade(execution)));
        points.contribute_registrations(self.declaration.id.as_str(), &registrations, &invoker)
    }

    pub(in crate::runtime) fn collect_typed_services(
        &self,
        context: TypedServiceRegistrationContext<'_>,
    ) -> bmux_plugin_sdk::Result<TypedServiceRegistry> {
        match &self.backend {
            Backend::Process(plugin) => Ok(plugin.collect_typed_services(context)),
            Backend::Scoped(execution) => execution.collect_typed_services(context),
        }
    }
    pub(in crate::runtime) fn cancel_background_tasks(&self) -> bmux_plugin_sdk::Result<()> {
        match &self.backend {
            // Process plugins own no host activation tasks.
            Backend::Process(_) => Ok(()),
            Backend::Scoped(execution) => execution.cancel_background_tasks(),
        }
    }
    pub(in crate::runtime) async fn drain_background_tasks(&self) -> bmux_plugin_sdk::Result<()> {
        match &self.backend {
            Backend::Process(_) => Ok(()),
            Backend::Scoped(execution) => execution.drain_background_tasks().await,
        }
    }
    /// Whether there is an activation to end: one that succeeded, or failed
    /// without being cleaned up.
    pub(in crate::runtime) fn needs_deactivation(&self) -> bool {
        use bmux_plugin_runtime::LifecycleState;
        match &self.backend {
            Backend::Process(_) => self
                .active
                .load(switchy_thread::sync::atomic::Ordering::Acquire),
            Backend::Scoped(execution) => !matches!(
                execution.scope().state(),
                Ok(LifecycleState::Created | LifecycleState::Destroyed)
            ),
        }
    }

    /// Whether nothing of this instance is left to stop.
    pub(in crate::runtime) fn is_released(&self) -> bool {
        matches!(&self.backend, Backend::Scoped(execution) if execution.is_destroyed())
    }

    /// Let go of an instance without an activation, and of the runtime it
    /// holds. Once more does nothing.
    pub(in crate::runtime) async fn release_unactivated(&self) -> bmux_plugin_sdk::Result<()> {
        match &self.backend {
            Backend::Process(_) => Ok(()),
            Backend::Scoped(execution) => execution.destroy().await,
        }
    }

    pub(in crate::runtime) async fn deactivate_async(
        &self,
        context: &NativeLifecycleContext,
    ) -> bmux_plugin_sdk::Result<i32> {
        match &self.backend {
            Backend::Process(plugin) => {
                let deactivated =
                    on_blocking_worker(plugin, context, bmux_plugin::LoadedPlugin::deactivate)
                        .await;
                self.set_own_calls(None);
                if deactivated.is_ok() {
                    self.active
                        .store(false, switchy_thread::sync::atomic::Ordering::Release);
                }
                deactivated
            }
            Backend::Scoped(execution) => {
                let mut context = context.clone();
                context.host_kernel_bridge = None;
                let id = execution.begin_deactivation(context).await?;
                match Self::observe_with_cleanup(execution, id, true).await? {
                    NativeOutcome::Unit => {
                        execution.destroy().await?;
                        Ok(0)
                    }
                    _ => Err(failure("unexpected deactivation outcome")),
                }
            }
        }
    }
    fn set_own_calls(&self, calls: Option<ProcessCalls>) {
        let earlier = std::mem::replace(
            &mut *self
                .own_calls
                .lock()
                .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner),
            calls,
        );
        drop(earlier);
    }

    /// Handle `event`, whether or not this plugin subscribes to it.
    fn handle_event(&self, event: &PluginEvent) -> bmux_plugin_sdk::Result<Option<i32>> {
        let _running = CallToken::clone(&self.calls);
        match &self.backend {
            Backend::Process(plugin) => plugin.dispatch_event(event),
            Backend::Scoped(execution) => {
                let invocation = execution.begin_invocation_scope()?;
                let started = execution
                    .bind_root_callback(
                        invocation.clone(),
                        bmux_plugin_sdk::ServiceCancellation::new(),
                    )
                    .and_then(|binding| {
                        execution.begin_with_callback_dispatch(
                            NativeOperation::Event(event.clone()),
                            binding,
                            None,
                            None,
                        )
                    });
                let id = started.map_err(|error| abandon_unstarted(&invocation, error))?;
                match Self::observe_sync(execution, id)? {
                    NativeOutcome::Unit => Ok(Some(0)),
                    _ => Err(failure("unexpected event outcome")),
                }
            }
        }
    }
    #[cfg(test)]
    pub(super) fn run_command_with_context_and_outcome(
        &self,
        command: &str,
        args: &[String],
        context: Option<&NativeCommandContext>,
    ) -> bmux_plugin_sdk::Result<(i32, PluginCommandOutcome)> {
        self.run_command_with_dispatch(command, args, context, None, None)
    }

    /// Activate a command-only scoped instance before its first command.
    /// Command-only activation needs the same selected host dispatcher as
    /// async lifecycle activation. The loader derives each command's owned
    /// port from this binding.
    fn activate_scoped_command(
        &self,
        execution: &Arc<bmux_plugin::LoadedExecution>,
        context: &NativeCommandContext,
        command_route: Option<&crate::runtime::plugin_kernel::CommandDispatch>,
    ) -> bmux_plugin_sdk::Result<()> {
        let lifecycle_host = Arc::new(KernelServices {
            declaration: Arc::clone(&self.declaration_arc),
            instance: execution.scope().id(),
            authority: self.lifecycle_authority.get().cloned(),
            services: self.advertised(&context.services),
            builtins: Arc::clone(&self.builtins),
            command_route: command_route.cloned(),
            runtime: host_runtime(execution)?,
        });
        execution.bind_host_dispatch(lifecycle_host.clone())?;
        let lifecycle_execution = Arc::downgrade(execution);
        execution.bind_lifecycle_callback_factory(Arc::new(move |root| {
            let callback = if let Some(parent) = lifecycle_host
                .command_route
                .as_ref()
                .and_then(crate::runtime::plugin_kernel::CommandDispatch::parent)
            {
                Some(
                    lifecycle_execution
                        .upgrade()
                        .ok_or_else(|| failure("nested lifecycle execution unavailable"))?
                        .bind_child_callback(
                            &parent,
                            root.invocation().clone(),
                            bmux_plugin_sdk::ServiceCancellation::new(),
                        )?,
                )
            } else {
                None
            };
            let binding = callback.as_ref().unwrap_or(root);
            let selected = lifecycle_host.clone();
            let host = binding.host_dispatch(Arc::new(move |entry| {
                Ok(Arc::new((selected).with_callback_parent(entry)))
            }));
            Ok(bmux_plugin::LifecycleCallbackDispatch {
                callback,
                host: Some(host),
                kernel: None,
            })
        }))?;
        let activation =
            execution.begin_command_activation(context, self.registered.manifest.concurrency)?;
        if !matches!(
            Self::observe_sync(execution, activation)?,
            NativeOutcome::Unit
        ) {
            return Err(failure("unexpected command activation outcome"));
        }
        // observe_sync acknowledges the lifecycle operation before
        // command admission on this same scoped implementation.
        self.active
            .store(true, switchy_thread::sync::atomic::Ordering::Release);
        Ok(())
    }

    /// Run a process plugin's command. It calls its host through its process
    /// protocol, with the authority of the invocation that runs the command.
    fn run_process_command(
        &self,
        plugin: &bmux_plugin::LoadedPlugin,
        command: &str,
        args: &[String],
        context: Option<&NativeCommandContext>,
        command_route: Option<&crate::runtime::plugin_kernel::CommandDispatch>,
        authority: Option<&crate::runtime::plugin_kernel::AuthenticatedServiceInvocation>,
    ) -> bmux_plugin_sdk::Result<(i32, PluginCommandOutcome)> {
        if let Some(context) = context.filter(|_| plugin.calls_host()) {
            self.bind_host_builtins(
                &context.connection,
                &context.services,
                &context.plugin_settings_map,
            )?;
        }
        let services = context.map_or(&[][..], |context| context.services.as_slice());
        let calls = self.process_calls(plugin, services, authority.cloned(), command_route)?;
        let with = ProcessInvocation {
            host: calls.as_ref().map(ProcessCalls::host),
            cancellation: authority
                .map(crate::runtime::plugin_kernel::AuthenticatedServiceInvocation::cancellation),
            events: None,
        };
        let run = || plugin.run_command_with(command, args, context, &with);
        authority.map_or_else(run, |authority| authority.with_legacy_process_context(run))
    }

    /// Run one command on its explicitly selected authority.
    ///
    /// `command_route` is the issuing CLI's selected transport; `authority` is
    /// the authenticated server invocation that requested the command (for
    /// example the core CLI bridge service). At most one may be supplied: a
    /// command never merges two callers' authority, and without either it only
    /// has this instance's lifecycle authority.
    pub(in crate::runtime) fn run_command_with_dispatch(
        &self,
        command: &str,
        args: &[String],
        context: Option<&NativeCommandContext>,
        command_route: Option<&crate::runtime::plugin_kernel::CommandDispatch>,
        authority: Option<crate::runtime::plugin_kernel::AuthenticatedServiceInvocation>,
    ) -> bmux_plugin_sdk::Result<(i32, PluginCommandOutcome)> {
        if command_route.is_some() && authority.is_some() {
            return Err(failure(
                "plugin command has both a selected transport and a server authority",
            ));
        }
        let _running = CallToken::clone(&self.calls);
        match &self.backend {
            Backend::Process(plugin) => self.run_process_command(
                plugin,
                command,
                args,
                context,
                command_route,
                authority.as_ref(),
            ),
            Backend::Scoped(execution) => {
                let mut context = context
                    .cloned()
                    .ok_or_else(|| failure("scoped command context required"))?;
                self.bind_host_builtins(
                    &context.connection,
                    &context.services,
                    &context.plugin_settings_map,
                )?;
                context.host_kernel_bridge = None;
                if !self
                    .active
                    .load(switchy_thread::sync::atomic::Ordering::Acquire)
                {
                    self.activate_scoped_command(execution, &context, command_route)?;
                }
                // A server-authenticated command inherits that invocation's
                // cancellation and callback ancestry, exactly like a provider
                // dispatched on the same authority; a CLI route supplies its own.
                let callback_parent = match command_route {
                    Some(route) => route.parent(),
                    None => authority
                        .as_ref()
                        .map(crate::runtime::plugin_kernel::AuthenticatedServiceInvocation::callback_parent)
                        .transpose()?
                        .flatten(),
                };
                let cancellation = authority.as_ref().map_or_else(
                    bmux_plugin_sdk::ServiceCancellation::new,
                    crate::runtime::plugin_kernel::AuthenticatedServiceInvocation::cancellation,
                );
                let runtime = host_runtime(execution)?;
                let invocation = execution.begin_invocation_scope()?;
                let binding = if let Some(parent) = callback_parent {
                    execution.bind_child_callback(&parent, invocation.clone(), cancellation)
                } else {
                    execution.bind_root_callback(invocation.clone(), cancellation)
                }
                .and_then(|binding| {
                    // The issuing thread holds this command's async service
                    // route; the command body may run elsewhere (an async
                    // handler is a host task), so the route travels with
                    // the invocation instead of the thread.
                    match bmux_plugin::capture_async_command_route(
                        bmux_plugin::ASYNC_SERVICE_ROUTE_V1,
                    ) {
                        Ok(route) => binding.with_async_command_route(
                            route.for_plugin(self.declaration.id.as_str()),
                        ),
                        Err(_) => Ok(binding),
                    }
                })
                .map_err(|error| abandon_unstarted(&invocation, error))?;
                let kernel = self
                    .kernel_grant
                    .as_ref()
                    .zip(authority.clone())
                    .map(|(grant, authority)| grant.bind_context(authority, binding.clone()));
                let dispatch = KernelServices {
                    declaration: Arc::clone(&self.declaration_arc),
                    instance: execution.scope().id(),
                    authority: authority.or_else(|| self.lifecycle_authority.get().cloned()),
                    services: self.advertised(&context.services),
                    builtins: Arc::clone(&self.builtins),
                    command_route: command_route.cloned(),
                    runtime,
                }
                .command_dispatch(&binding);
                let started = execution.begin_with_callback_dispatch(
                    NativeOperation::Command {
                        invocation_id: bmux_plugin_sdk::PluginInvocationId::new(),
                        context,
                    },
                    binding,
                    Some(dispatch),
                    kernel,
                );
                let id = started.map_err(|error| abandon_unstarted(&invocation, error))?;
                match Self::observe_sync(execution, id)? {
                    NativeOutcome::Command(outcome) => Ok((
                        outcome.exit_code,
                        PluginCommandOutcome {
                            error_message: outcome.error,
                            metadata: outcome.metadata,
                        },
                    )),
                    _ => Err(failure("unexpected command outcome")),
                }
            }
        }
    }
    pub(in crate::runtime) fn invoke_service_sync(
        &self,
        context: &bmux_plugin_sdk::NativeServiceContext,
    ) -> bmux_plugin_sdk::Result<bmux_plugin_sdk::ServiceResponse> {
        match &self.backend {
            Backend::Process(plugin) => plugin.invoke_service(context),
            Backend::Scoped(execution) => {
                let mut context = context.clone();
                context.host_kernel_bridge = None;
                let id = execution.begin(NativeOperation::Invoke {
                    invocation_id: bmux_plugin_sdk::PluginInvocationId::new(),
                    context,
                })?;
                match Self::observe_sync(execution, id)? {
                    NativeOutcome::Service(response) => Ok(response),
                    _ => Err(failure("unexpected synchronous service outcome")),
                }
            }
        }
    }

    fn start_scoped_service(
        &self,
        execution: &Arc<bmux_plugin::LoadedExecution>,
        mut context: bmux_plugin_sdk::NativeServiceContext,
        authority: crate::runtime::plugin_kernel::AuthenticatedServiceInvocation,
    ) -> bmux_plugin_sdk::Result<u64> {
        switchy_log::debug!(
            provider = self.declaration.id.as_str(),
            interface = context.request.service.interface_id.as_str(),
            operation = context.request.operation.as_str(),
            kernel_granted = self.kernel_grant.is_some(),
            "scoped authenticated provider dispatch"
        );
        let cancellation = authority.cancellation();
        let callback_parent = authority.callback_parent()?;
        let kernel_authority = self.kernel_grant.as_ref().map(|_| authority.clone());
        let host = Arc::new(KernelServices {
            declaration: Arc::clone(&self.declaration_arc),
            instance: execution.scope().id(),
            authority: Some(authority),
            services: self.advertised(&context.services),
            builtins: Arc::clone(&self.builtins),
            command_route: None,
            runtime: host_runtime(execution)?,
        });
        let reentry = provider_reentry(&self.declaration, &context.request);
        context.host_kernel_bridge = None;
        context.host_service_port = None;
        let invocation = execution.begin_invocation_scope().map_err(|error| failure(format!(
            "selected provider invocation allocation failed: provider={} interface={} operation={} error={error}",
            self.declaration.id.as_str(), context.request.service.interface_id, context.request.operation,
        )))?;
        let binding = if let Some(parent) = callback_parent {
            execution.bind_child_callback_with(&parent, invocation.clone(), cancellation, reentry)
        } else {
            execution.bind_root_callback(invocation.clone(), cancellation)
        }
        .map_err(|error| abandon_unstarted(&invocation, error))?;
        // Kernel requests made inside the author entry carry that entry as
        // their call-chain parent, like the entered host route below.
        let kernel = self
            .kernel_grant
            .as_ref()
            .zip(kernel_authority)
            .map(|(grant, authority)| grant.bind_context(authority, binding.clone()));
        let host = binding.host_dispatch(Arc::new(move |entry| {
            Ok(Arc::new((host).with_callback_parent(entry)))
        }));
        let started = execution.begin_with_callback_dispatch(
            NativeOperation::Invoke {
                invocation_id: bmux_plugin_sdk::PluginInvocationId::new(),
                context,
            },
            binding,
            Some(host),
            kernel,
        );
        started.map_err(|error| abandon_unstarted(&invocation, error))
    }

    pub(in crate::runtime) fn invoke_service_authenticated_sync(
        &self,
        context: bmux_plugin_sdk::NativeServiceContext,
        authority: crate::runtime::plugin_kernel::AuthenticatedServiceInvocation,
    ) -> bmux_plugin_sdk::Result<bmux_plugin_sdk::ServiceResponse> {
        let execution = match &self.backend {
            Backend::Scoped(execution) => execution,
            Backend::Process(plugin) => {
                return self.invoke_process_service(plugin, &context, &authority, None);
            }
        };
        let id = self.start_scoped_service(execution, context, authority)?;
        match Self::observe_sync(execution, id)? {
            NativeOutcome::Service(response) => Ok(response),
            _ => Err(failure("unexpected authenticated service outcome")),
        }
    }

    async fn invoke_service_authenticated_async(
        &self,
        context: bmux_plugin_sdk::NativeServiceContext,
        authority: crate::runtime::plugin_kernel::AuthenticatedServiceInvocation,
    ) -> bmux_plugin_sdk::Result<bmux_plugin_sdk::ServiceResponse> {
        let Backend::Scoped(execution) = &self.backend else {
            return Err(failure("direct async dispatch requires a scoped plugin"));
        };
        let _cancel_on_observer_drop = authority.cancel_on_drop();
        let runtime = authority.runtime_handle().clone();
        let cancellation = authority.cancellation();
        let id = self.start_scoped_service(execution, context, authority)?;
        let mut guard = DriveDirectOperationOnDrop {
            runtime,
            execution: Some(Arc::clone(execution)),
            id,
            cancellation,
        };
        let outcome = Self::observe_direct(execution, id).await;
        guard.disarm();
        match outcome? {
            NativeOutcome::Service(response) => Ok(response),
            _ => Err(failure("unexpected authenticated service outcome")),
        }
    }

    pub(in crate::runtime) async fn invoke_service(
        &self,
        context: bmux_plugin_sdk::NativeServiceContext,
        authority: crate::runtime::plugin_kernel::AuthenticatedServiceInvocation,
    ) -> bmux_error::Result<bmux_plugin_sdk::ServiceResponse> {
        let _running = CallToken::clone(&self.calls);
        if self.can_dispatch_direct_async(&authority) {
            return self
                .invoke_service_authenticated_async(context, authority)
                .await
                .map_err(bmux_error::Error::from);
        }
        authority.dispatch(self.clone(), context).await
    }

    /// Serve one streaming operation on this provider: its event frames go
    /// to `events` in order before the terminal response.
    pub(in crate::runtime) async fn invoke_service_streaming(
        &self,
        context: bmux_plugin_sdk::NativeServiceContext,
        authority: crate::runtime::plugin_kernel::AuthenticatedServiceInvocation,
        events: bmux_plugin_sdk::ServiceEventSinkHandle,
    ) -> bmux_error::Result<bmux_plugin_sdk::ServiceResponse> {
        let _running = CallToken::clone(&self.calls);
        if self.can_dispatch_direct_async(&authority) {
            return self
                .invoke_service_streaming_authenticated_async(context, authority, events)
                .await
                .map_err(bmux_error::Error::from);
        }
        authority
            .dispatch_streaming(self.clone(), context, events)
            .await
    }

    fn start_scoped_streaming_service(
        &self,
        execution: &Arc<bmux_plugin::LoadedExecution>,
        mut service: bmux_plugin_sdk::NativeServiceContext,
        authority: crate::runtime::plugin_kernel::AuthenticatedServiceInvocation,
        events: bmux_plugin_sdk::ServiceEventSinkHandle,
    ) -> bmux_plugin_sdk::Result<u64> {
        let cancellation = authority.cancellation();
        let callback_parent = authority.callback_parent()?;
        let kernel_authority = self.kernel_grant.as_ref().map(|_| authority.clone());
        let host = Arc::new(KernelServices {
            declaration: Arc::clone(&self.declaration_arc),
            instance: execution.scope().id(),
            authority: Some(authority),
            services: self.advertised(&service.services),
            builtins: Arc::clone(&self.builtins),
            command_route: None,
            runtime: host_runtime(execution)?,
        });
        let reentry = provider_reentry(&self.declaration, &service.request);
        service.host_kernel_bridge = None;
        service.host_service_port = None;
        let invocation = execution.begin_invocation_scope()?;
        let binding = if let Some(parent) = callback_parent {
            execution.bind_child_callback_with(&parent, invocation.clone(), cancellation, reentry)
        } else {
            execution.bind_root_callback(invocation.clone(), cancellation)
        }
        .map_err(|error| abandon_unstarted(&invocation, error))?;
        let kernel = self
            .kernel_grant
            .as_ref()
            .zip(kernel_authority)
            .map(|(grant, authority)| grant.bind_context(authority, binding.clone()));
        let host = binding.host_dispatch(Arc::new(move |entry| {
            Ok(Arc::new((host).with_callback_parent(entry)))
        }));
        let started = execution.begin_streaming_with_callback_dispatch(
            bmux_plugin_sdk::NativeStreamingServiceContext { service, events },
            binding,
            Some(host),
            kernel,
        );
        started.map_err(|error| abandon_unstarted(&invocation, error))
    }

    /// The streaming counterpart of `invoke_service_authenticated_sync`: the
    /// same authority, callback ancestry and host dispatch, with an event sink.
    pub(in crate::runtime) fn invoke_service_streaming_authenticated_sync(
        &self,
        context: bmux_plugin_sdk::NativeServiceContext,
        authority: crate::runtime::plugin_kernel::AuthenticatedServiceInvocation,
        events: bmux_plugin_sdk::ServiceEventSinkHandle,
    ) -> bmux_plugin_sdk::Result<bmux_plugin_sdk::ServiceResponse> {
        let execution = match &self.backend {
            Backend::Scoped(execution) => execution,
            Backend::Process(plugin) => {
                return self.invoke_process_service(plugin, &context, &authority, Some(events));
            }
        };
        let id = self.start_scoped_streaming_service(execution, context, authority, events)?;
        match Self::observe_sync(execution, id)? {
            NativeOutcome::Service(response) => Ok(response),
            _ => Err(failure("unexpected streaming service outcome")),
        }
    }

    async fn invoke_service_streaming_authenticated_async(
        &self,
        context: bmux_plugin_sdk::NativeServiceContext,
        authority: crate::runtime::plugin_kernel::AuthenticatedServiceInvocation,
        events: bmux_plugin_sdk::ServiceEventSinkHandle,
    ) -> bmux_plugin_sdk::Result<bmux_plugin_sdk::ServiceResponse> {
        let Backend::Scoped(execution) = &self.backend else {
            return Err(failure("direct async dispatch requires a scoped plugin"));
        };
        let _cancel_on_observer_drop = authority.cancel_on_drop();
        let runtime = authority.runtime_handle().clone();
        let cancellation = authority.cancellation();
        let id = self.start_scoped_streaming_service(execution, context, authority, events)?;
        let mut guard = DriveDirectOperationOnDrop {
            runtime,
            execution: Some(Arc::clone(execution)),
            id,
            cancellation,
        };
        let outcome = Self::observe_direct(execution, id).await;
        guard.disarm();
        match outcome? {
            NativeOutcome::Service(response) => Ok(response),
            _ => Err(failure("unexpected streaming service outcome")),
        }
    }
}

/// Ensures a directly-observed static plugin operation is always cancelled,
/// driven to settlement, and acknowledged if the observer future is dropped
/// mid-flight so its `InvocationScope` never leaks unretired.
struct DriveDirectOperationOnDrop {
    runtime: switchy_async::runtime::Handle,
    execution: Option<Arc<bmux_plugin::LoadedExecution>>,
    id: u64,
    cancellation: bmux_plugin_sdk::ServiceCancellation,
}

impl DriveDirectOperationOnDrop {
    fn disarm(&mut self) {
        self.execution = None;
    }
}

impl Drop for DriveDirectOperationOnDrop {
    fn drop(&mut self) {
        if let Some(execution) = self.execution.take() {
            self.cancellation.cancel();
            let id = self.id;
            self.runtime.spawn(async move {
                let _ = ProductionPlugin::observe_direct(&execution, id).await;
            });
        }
    }
}

impl super::event_queue::EventTarget for ProductionPlugin {
    fn plugin_id(&self) -> &str {
        self.declaration.id.as_str()
    }

    fn receives(&self, event: &PluginEvent) -> bool {
        if matches!(&self.backend, Backend::Scoped(execution) if execution.ignores_events()) {
            return false;
        }
        let subscriptions = &self.declaration.event_subscriptions;
        subscriptions.is_empty()
            || event.missed_events().is_some()
            || subscriptions
                .iter()
                .any(|subscription| subscription.matches(event))
    }

    fn handle(&self, event: &PluginEvent) -> bmux_error::Result<()> {
        match self.handle_event(event)? {
            None | Some(0) => Ok(()),
            Some(status) => bmux_error::bail!("it answered with status {status}"),
        }
    }

    fn queue(&self) -> &super::event_queue::EventQueue {
        &self.events
    }
}

/// Run a lifecycle `step` of a process plugin, which waits for the process,
/// beside the calling task: that may be the one that serves everybody.
async fn on_blocking_worker(
    plugin: &Arc<bmux_plugin::LoadedPlugin>,
    context: &NativeLifecycleContext,
    step: impl FnOnce(
        &bmux_plugin::LoadedPlugin,
        &NativeLifecycleContext,
    ) -> bmux_plugin_sdk::Result<i32>
    + Send
    + 'static,
) -> bmux_plugin_sdk::Result<i32> {
    let (plugin, context) = (Arc::clone(plugin), context.clone());
    switchy_async::task::spawn_blocking(move || step(&plugin, &context))
        .await
        .map_err(|error| failure(format!("process plugin lifecycle worker failed: {error}")))?
}

/// For each stream `plugin` declares, deliver what attach clients send back
/// on it to the process as events: resync requests (`<stream>/resync`, with
/// no payload), so it answers with a snapshot, and input for the stream's
/// content (`<stream>/input`, whose payload is the frame's bytes as a JSON
/// array). The channels are registered here, on the server's bus, so
/// nothing is dropped before the plugin publishes anything.
fn follow_stream_requests(
    plugin: &Arc<bmux_plugin::LoadedPlugin>,
    bus: &Arc<bmux_plugin::EventBus>,
) {
    for publication in &plugin.declaration.event_publications {
        if publication.delivery != bmux_plugin_sdk::PluginEventDelivery::Stream {
            continue;
        }
        let stream = publication.kind.as_str();
        follow_stream_request(plugin, bus, format!("{stream}/resync"), false);
        follow_stream_request(
            plugin,
            bus,
            bmux_plugin::surface::stream_input_kind(stream),
            true,
        );
    }
}

/// Deliver the frames attach clients send on `kind` to `plugin` as events,
/// carrying their bytes when `with_bytes`.
fn follow_stream_request(
    plugin: &Arc<bmux_plugin::LoadedPlugin>,
    bus: &Arc<bmux_plugin::EventBus>,
    kind: String,
    with_bytes: bool,
) {
    let kind = bmux_plugin_sdk::PluginEventKind::from(kind);
    if let Err(error) = bus.register_bytes_channel(kind.clone()) {
        switchy_log::warn!(%kind, %error, "cannot follow stream requests");
        return;
    }
    let Ok(mut requests) = bus.subscribe::<bmux_plugin_sdk::EventBytes>(&kind) else {
        return;
    };
    let plugin = Arc::downgrade(plugin);
    switchy_async::task::spawn(async move {
        loop {
            let payload = match requests.recv().await {
                Ok(bytes) if with_bytes => serde_json::Value::from(bytes.0.clone()),
                Ok(_) => bmux_plugin_sdk::PluginEventPayload::default(),
                // Lost input is gone; a lost resync is asked for again.
                Err(switchy_async::sync::broadcast::error::RecvError::Lagged(_)) if with_bytes => {
                    continue;
                }
                Err(switchy_async::sync::broadcast::error::RecvError::Lagged(_)) => {
                    bmux_plugin_sdk::PluginEventPayload::default()
                }
                Err(switchy_async::sync::broadcast::error::RecvError::Closed) => return,
            };
            let Some(plugin) = plugin.upgrade() else {
                return;
            };
            let event = bmux_plugin_sdk::PluginEvent {
                kind: kind.clone(),
                payload,
            };
            // The process answers on a blocking worker, never on the
            // runtime that polls the bus.
            let delivered =
                switchy_async::task::spawn_blocking(move || plugin.dispatch_event(&event)).await;
            if let Ok(Err(error)) = delivered {
                switchy_log::warn!(%error, "stream request not delivered");
            }
        }
    });
}

/// One loaded instance's contribution behaviors, called through its
/// extension port (in process or across the dylib boundary).
struct InstanceExtensions(std::sync::Weak<bmux_plugin::LoadedExecution>);

impl bmux_plugin::ExtensionInvoker for InstanceExtensions {
    fn invoke(
        &self,
        extension_point: &str,
        payload: Vec<u8>,
    ) -> bmux_plugin_sdk::definition::PluginFuture<'static, bmux_plugin_sdk::Result<Vec<u8>>> {
        let execution = self.0.upgrade();
        let contract = extension_point.to_owned();
        Box::pin(async move {
            let execution =
                execution.ok_or_else(|| failure("the contributing instance is gone"))?;
            let id = execution.begin(NativeOperation::Extension {
                invocation_id: bmux_plugin_sdk::PluginInvocationId::new(),
                contract,
                payload,
            })?;
            match ProductionPlugin::observe(&execution, id).await? {
                NativeOutcome::Bytes(bytes) => Ok(bytes),
                other => Err(failure(format!("unexpected extension outcome {other:?}"))),
            }
        })
    }
}
