use bmux_cli_args::Parser as _;
use bmux_cli_schema::Cli;
use bmux_client::BmuxClient;
use bmux_config::{BmuxConfig, ConfigPaths};
use bmux_error::{Context, Result};
use bmux_ipc::InvokeServiceKind;
use bmux_plugin::PluginRegistry;
use bmux_plugin_runtime::run_shared::{RunShared, Shared};
use bmux_plugin_sdk::{
    CORE_CLI_COMMAND_CAPABILITY, CORE_CLI_COMMAND_INTERFACE_V1,
    CORE_CLI_COMMAND_RUN_PLUGIN_OPERATION_V1, HostConnectionInfo, HostScope,
    PluginCliCommandRequest, PluginCliCommandResponse, RegisteredService, ServiceKind,
    ServiceRequest, decode_service_message, encode_service_message,
};
use bmux_server::{BmuxServer, ServiceInvokeContext};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
// simulation-safe: only names the type; every reading is `switchy_time`'s
use std::time::Instant;
use switchy_log::Level;
use switchy_thread::sync::{Arc, Mutex, OnceLock};

/// A factory that produces a connected [`BmuxClient`] on demand.
///
/// Used by the kernel bridge to reach the bmux server when the normal local-IPC
/// path is not viable (e.g. iroh remote connections where the server lives on a
/// different host).  Each invocation should return a fresh, independently-usable
/// client -- callers will run one request and drop it.
pub type KernelClientFactory =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Result<BmuxClient>> + Send>> + Send + Sync>;

use super::{
    ConnectionContext, compose_runtime_command_state, dispatch::dispatch_built_in_command,
    effective_enabled_plugins, plugin_host_metadata, resolve_plugin_search_paths,
    run_keymap_doctor, run_logs_level, run_logs_path, run_plugin_keybinding_command,
    run_plugin_keybinding_command_with_state, run_terminal_install_terminfo,
};

/// Caller id the host uses for invocations it originates itself (CLI,
/// attach, server internals) rather than on a plugin's behalf.
const HOST_CALLER_PLUGIN_ID: &str = "bmux.core";

// simulation-safe: a simulated thread is one of its own, and no thread serves two processes
thread_local! {
    // A caller-process command can borrow the invoking transport through a
    // bounded request pump. Never substitute a fresh connection on this route.
    #[allow(clippy::missing_const_for_thread_local)] // Const already; misreported on Android.
    static INVOKING_TRANSPORT: RefCell<Option<switchy_async::sync::mpsc::BoundedSender<InvokingTransportRequest>>> = const { RefCell::new(None) };
    #[allow(clippy::missing_const_for_thread_local)] // Const already; misreported on Android.
    static SERVICE_KERNEL_CONTEXT: RefCell<Option<ServiceInvokeContext>> = const { RefCell::new(None) };
    #[allow(clippy::missing_const_for_thread_local)] // Const already; misreported on Android.
    static HOST_KERNEL_CONNECTION: RefCell<Option<HostConnectionInfo>> = const { RefCell::new(None) };
    #[allow(clippy::missing_const_for_thread_local)] // Const already; misreported on Android.
    static HOST_KERNEL_CLIENT_FACTORY: RefCell<Option<KernelClientFactory>> = const { RefCell::new(None) };
    #[allow(clippy::missing_const_for_thread_local)] // Const already; misreported on Android.
    static HOST_KERNEL_RESPONSE_REPLAY: RefCell<Option<(u64, Vec<u8>)>> = const { RefCell::new(None) };
}

// simulation-safe: one per run
static HOST_KERNEL_CONNECTION_FALLBACK: RunShared<Mutex<Option<HostConnectionInfo>>> =
    RunShared::new(Mutex::default);
// simulation-safe: one per run
static HOST_KERNEL_CLIENT_FACTORY_FALLBACK: RunShared<Mutex<Option<KernelClientFactory>>> =
    RunShared::new(Mutex::default);

struct RetainedInvocation {
    context: ServiceInvokeContext,
    owners: usize,
    cancellation: bmux_plugin_sdk::CancellationToken,
}
type RetainedInvocationRegistry =
    std::collections::BTreeMap<switchy_uuid::Uuid, RetainedInvocation>;
fn retained_kernel_contexts() -> Shared<Mutex<RetainedInvocationRegistry>> {
    // simulation-safe: one per run
    static CONTEXTS: RunShared<Mutex<RetainedInvocationRegistry>> = RunShared::new(Mutex::default);
    CONTEXTS.get()
}

/// A host-owned registration whose authority ends with its owner, even when
/// blocking work still retains a bridge clone. Bound calls never reconnect.
pub(super) struct OwnedKernelContext(RetainedKernelContext);

impl OwnedKernelContext {
    pub(super) fn new(context: ServiceInvokeContext) -> Result<Self> {
        Ok(Self(RetainedKernelContext::register(context)?))
    }

    pub(super) fn bridge(&self) -> bmux_plugin_sdk::HostKernelBridge {
        self.0.bridge()
    }
}

impl Drop for OwnedKernelContext {
    fn drop(&mut self) {
        if let Ok(mut contexts) = retained_kernel_contexts().lock()
            && let Some(entry) = contexts.get_mut(&self.0.0)
        {
            entry.cancellation.cancel();
        }
    }
}

struct RetainedKernelContext(switchy_uuid::Uuid);
impl RetainedKernelContext {
    fn register(context: ServiceInvokeContext) -> Result<Self> {
        let token = switchy_uuid::Uuid::new_v4();
        let contexts = retained_kernel_contexts();
        let mut contexts = contexts
            .lock()
            .map_err(|_| bmux_error::err!("retained kernel context unavailable"))?;
        bmux_error::ensure!(
            contexts.len() < 4096,
            "retained kernel context capacity exceeded"
        );
        contexts.insert(
            token,
            RetainedInvocation {
                context,
                owners: 1,
                cancellation: bmux_plugin_sdk::CancellationToken::default(),
            },
        );
        drop(contexts);
        Ok(Self(token))
    }
    fn cancellation(&self) -> bmux_plugin_sdk::CancellationToken {
        retained_kernel_contexts()
            .lock()
            .ok()
            .and_then(|contexts| {
                contexts
                    .get(&self.0)
                    .map(|entry| entry.cancellation.clone())
            })
            .unwrap_or_default()
    }
    fn bridge(&self) -> bmux_plugin_sdk::HostKernelBridge {
        bmux_plugin_sdk::HostKernelBridge::bound(
            host_kernel_bridge,
            self.0,
            retained_kernel_ownership,
        )
    }
}
impl Drop for RetainedKernelContext {
    fn drop(&mut self) {
        unsafe {
            // simulation-safe: only read through
            retained_kernel_ownership(self.0.as_bytes().as_ptr(), false);
        }
    }
}

unsafe extern "C" fn retained_kernel_ownership(token: *const u8, retain: bool) -> bool {
    if token.is_null() {
        return false;
    }
    let bytes = unsafe { std::slice::from_raw_parts(token, 16) };
    let Ok(token) = switchy_uuid::Uuid::from_slice(bytes) else {
        return false;
    };
    let contexts = retained_kernel_contexts();
    let Ok(mut contexts) = contexts.lock() else {
        return false;
    };
    let Some(entry) = contexts.get_mut(&token) else {
        return false;
    };
    if retain {
        let Some(next) = entry.owners.checked_add(1) else {
            return false;
        };
        entry.owners = next;
    } else {
        entry.owners -= 1;
        if entry.owners == 0 {
            contexts.remove(&token);
        }
    }
    true
}

pub(super) struct ServiceKernelContextGuard(Option<ServiceInvokeContext>);
pub(super) struct HostKernelConnectionGuard;
pub(super) struct HostKernelClientFactoryGuard;

// simulation-safe: one per run
pub(super) static EFFECTIVE_LOG_LEVEL: RunShared<OnceLock<Level>> = RunShared::new(OnceLock::new);

pub(super) enum RuntimeLoggingHandle {
    Moosicbox {
        _handle: moosicbox_log_runtime::switchy_init::LoggingHandle,
        // Written out before the log file is finished.
        _background: Vec<bmux_diagnostic_log::BackgroundGuard>,
        _file: Option<bmux_diagnostic_log::DiagnosticLogHandle>,
    },
    Diagnostic {
        // Drop the non-blocking guard before finalizing the manifest handle.
        _guard: moosicbox_log_runtime::writer::WorkerGuard,
        handle: bmux_diagnostic_log::DiagnosticLogHandle,
        // The server's standard error and the diagnostic events.
        _background: Vec<bmux_diagnostic_log::BackgroundGuard>,
    },
}

// simulation-safe: one per run
pub(super) static LOG_CONTROL: RunShared<OnceLock<bmux_diagnostic_log::DiagnosticLogControl>> =
    RunShared::new(OnceLock::new);

impl Drop for ServiceKernelContextGuard {
    fn drop(&mut self) {
        SERVICE_KERNEL_CONTEXT.with(|slot| {
            *slot.borrow_mut() = self.0.take();
        });
    }
}

impl Drop for HostKernelConnectionGuard {
    fn drop(&mut self) {
        HOST_KERNEL_CONNECTION.with(|slot| {
            *slot.borrow_mut() = None;
        });
    }
}

impl Drop for HostKernelClientFactoryGuard {
    fn drop(&mut self) {
        HOST_KERNEL_CLIENT_FACTORY.with(|slot| {
            *slot.borrow_mut() = None;
        });
    }
}

pub(super) fn enter_service_kernel_context(
    context: ServiceInvokeContext,
) -> ServiceKernelContextGuard {
    let previous = SERVICE_KERNEL_CONTEXT.with(|slot| slot.borrow_mut().replace(context));
    ServiceKernelContextGuard(previous)
}

pub(super) fn enter_host_kernel_connection(
    connection: HostConnectionInfo,
) -> HostKernelConnectionGuard {
    set_host_kernel_connection_fallback(connection.clone());
    HOST_KERNEL_CONNECTION.with(|slot| {
        *slot.borrow_mut() = Some(connection);
    });
    HostKernelConnectionGuard
}

pub(super) fn enter_host_kernel_client_factory(
    factory: KernelClientFactory,
) -> HostKernelClientFactoryGuard {
    set_host_kernel_client_factory_fallback(Arc::clone(&factory));
    HOST_KERNEL_CLIENT_FACTORY.with(|slot| {
        *slot.borrow_mut() = Some(factory);
    });
    HostKernelClientFactoryGuard
}

fn set_host_kernel_connection_fallback(connection: HostConnectionInfo) {
    let slot = HOST_KERNEL_CONNECTION_FALLBACK.get();
    if let Ok(mut slot) = slot.lock() {
        *slot = Some(connection);
    }
}

fn host_kernel_connection_fallback() -> Option<HostConnectionInfo> {
    HOST_KERNEL_CONNECTION_FALLBACK.with(|slot| slot.lock().ok().and_then(|slot| slot.clone()))
}

fn set_host_kernel_client_factory_fallback(factory: KernelClientFactory) {
    let slot = HOST_KERNEL_CLIENT_FACTORY_FALLBACK.get();
    if let Ok(mut slot) = slot.lock() {
        *slot = Some(factory);
    }
}

fn host_kernel_client_factory_fallback() -> Option<KernelClientFactory> {
    HOST_KERNEL_CLIENT_FACTORY_FALLBACK.with(|slot| slot.lock().ok().and_then(|slot| slot.clone()))
}

#[cfg(test)]
fn clear_host_kernel_fallbacks_for_test() {
    let slot = HOST_KERNEL_CONNECTION_FALLBACK.get();
    if let Ok(mut slot) = slot.lock() {
        *slot = None;
    }
    let slot = HOST_KERNEL_CLIENT_FACTORY_FALLBACK.get();
    if let Ok(mut slot) = slot.lock() {
        *slot = None;
    }
}

// Cross-domain mutations flow through typed plugin-to-plugin dispatch
// rather than a plugin-command-effect side-channel; the attach runtime
// observes context changes by comparing before/after `current-context`
// around a plugin command invocation.

/// Attach a host-authenticated plugin attribution to a typed service request
/// when the connected server negotiated it. Servers that did not negotiate
/// [`bmux_ipc::CAPABILITY_SERVICE_CALLER_PLUGIN_V1`] get the plain request,
/// which they attribute to the host.
///
/// `attribution` must come from host state bound to an admitted invocation
/// scope (the selected instance's declaration), never from plugin payloads.
pub(in crate::runtime) fn attribute_kernel_request(
    negotiated: Option<&bmux_ipc::NegotiatedProtocol>,
    request: bmux_ipc::Request,
    attribution: Option<&str>,
) -> bmux_ipc::Request {
    let supported = negotiated.is_some_and(|protocol| {
        protocol
            .capabilities
            .iter()
            .any(|capability| capability == bmux_ipc::CAPABILITY_SERVICE_CALLER_PLUGIN_V1)
    });
    match (attribution, request) {
        (
            Some(caller_plugin_id),
            bmux_ipc::Request::InvokeService {
                capability,
                kind,
                interface_id,
                operation,
                payload,
            },
        ) if supported => bmux_ipc::Request::InvokeServiceAsPlugin {
            caller_plugin_id: caller_plugin_id.to_string(),
            capability,
            kind,
            interface_id,
            operation,
            payload,
        },
        (_, request) => request,
    }
}

fn call_host_kernel_via_client(connection: &HostConnectionInfo, payload: &[u8]) -> Result<Vec<u8>> {
    let request: bmux_ipc::Request =
        bmux_ipc::decode(payload).context("failed decoding kernel bridge request payload")?;
    let paths = ConfigPaths::new(
        connection.config_dir.clone().into(),
        connection.runtime_dir.clone().into(),
        connection.data_dir.clone().into(),
        connection.state_dir.clone().into(),
    );
    let request_name = "bmux-cli-host-kernel-bridge".to_string();
    let run = || async {
        let mut client = BmuxClient::connect_with_paths(&paths, &request_name).await?;
        client.request_raw(request.clone()).await
    };
    let response: bmux_ipc::Response =
        if let Ok(handle) = switchy_async::runtime::Handle::try_current() {
            super::nested_wait::block_on_in_place(&handle, run())
        } else {
            let runtime = switchy_async::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .context("failed creating kernel bridge runtime")?;
            runtime.block_on(run())
        }?;
    bmux_ipc::encode(&response).context("failed encoding kernel bridge response payload")
}

fn call_host_kernel_via_factory(factory: &KernelClientFactory, payload: &[u8]) -> Result<Vec<u8>> {
    let request: bmux_ipc::Request =
        bmux_ipc::decode(payload).context("failed decoding kernel bridge request payload")?;
    let factory = Arc::clone(factory);
    let run = || async {
        let mut client = factory()
            .await
            .context("remote kernel bridge client factory failed")?;
        client
            .request_raw(request.clone())
            .await
            .context("remote kernel bridge request failed")
    };
    let response: bmux_ipc::Response =
        if let Ok(handle) = switchy_async::runtime::Handle::try_current() {
            super::nested_wait::block_on_in_place(&handle, run())
        } else {
            let runtime = switchy_async::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .context("failed creating kernel bridge runtime")?;
            runtime.block_on(run())
        }?;
    bmux_ipc::encode(&response).context("failed encoding kernel bridge response payload")
}

/// Command-local transport authority. The issuing owner pumps this bounded
/// channel on its already-selected authenticated connection; no callback can
/// reconnect, create `HostInternal` authority, or substitute a payload principal.
type CommandScopes = Arc<
    Mutex<
        BTreeMap<
            bmux_plugin_runtime::RuntimeInvocationId,
            (bmux_plugin_runtime::InvocationScope, usize),
        >,
    >,
>;

#[derive(Clone)]
pub(in crate::runtime) struct CommandDispatch {
    sender: switchy_async::sync::mpsc::BoundedSender<CommandDispatchRequest>,
    slots: Arc<switchy_async::sync::Semaphore>,
    scopes: CommandScopes,
    state: Option<Arc<super::plugin_runtime::RuntimeCommandState>>,
    // Weak: the nested command that receives this route may retain it after
    // its call ends. A strong lease would keep the issuing command's
    // invocation admitted forever, so the outer command could never settle.
    parent: Option<bmux_plugin::WeakCallbackEntryLease>,
    cancellation: bmux_plugin_sdk::ServiceCancellation,
}
pub(in crate::runtime) struct CommandDispatchOwner {
    scopes: CommandScopes,
    cancellation: bmux_plugin_sdk::ServiceCancellation,
}
impl Drop for CommandDispatchOwner {
    fn drop(&mut self) {
        self.cancellation.cancel();
        let scopes = self
            .scopes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .map(|(scope, _)| scope.clone())
            .collect::<Vec<_>>();
        for scope in scopes {
            let _ = scope.close();
        }
    }
}
pub(in crate::runtime) struct CommandDispatchRequest {
    pub request: bmux_ipc::Request,
    /// Plugin the selected instance was loaded as. Host state captured from
    /// the admitted invocation's bound declaration; plugins cannot set it.
    caller_plugin_id: Option<String>,
    response: switchy_thread::sync::mpsc::SyncSender<bmux_plugin_sdk::Result<Vec<u8>>>,
    registered: bool,
    _admission: bmux_plugin_runtime::AdmissionGuard,
    invocation: bmux_plugin_runtime::InvocationScope,
    scopes: CommandScopes,
    _parent: Option<bmux_plugin::CallbackEntryLease>,
    _slot: switchy_async::sync::OwnedSemaphorePermit,
    cancellation: bmux_plugin_sdk::ServiceCancellation,
}
impl Drop for CommandDispatchRequest {
    fn drop(&mut self) {
        if !self.registered {
            return;
        }
        let mut scopes = self
            .scopes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((_, count)) = scopes.get_mut(&self.invocation.id()) {
            *count -= 1;
            if *count == 0 {
                scopes.remove(&self.invocation.id());
            }
        }
    }
}
impl CommandDispatchRequest {
    /// Request to send on the issuing connection: attributed to the calling
    /// plugin when the peer negotiated caller attribution, otherwise the
    /// plain (host-attributed) request.
    pub(in crate::runtime) fn wire_request(
        &self,
        negotiated: Option<&bmux_ipc::NegotiatedProtocol>,
    ) -> bmux_ipc::Request {
        attribute_kernel_request(
            negotiated,
            self.request.clone(),
            self.caller_plugin_id.as_deref(),
        )
    }

    /// Consume the sole request owner into the queue. Its destructor cannot run
    /// on this stack after a successful handoff; rejection drops that same owner.
    fn enqueue(
        mut self,
        sender: &switchy_async::sync::mpsc::BoundedSender<Self>,
    ) -> bmux_plugin_sdk::Result<()> {
        {
            let mut scopes = self
                .scopes
                .lock()
                .map_err(|_| command_dispatch_error("command scope registry poisoned".into()))?;
            if self.cancellation.is_cancelled() {
                return Err(command_not_dispatched(
                    "selected command lifetime ended".into(),
                ));
            }
            let (_, count) = scopes
                .entry(self.invocation.id())
                .or_insert_with(|| (self.invocation.clone(), 0));
            *count += 1;
            self.registered = true;
            drop(scopes);
        }
        sender.try_send(self).map_err(|_| {
            command_not_dispatched(
                "selected command queue unavailable; request not dispatched".into(),
            )
        })
    }

    pub(in crate::runtime) fn is_cancelled(&self) -> bool {
        self.cancellation.is_cancelled()
    }
    // Both rejections are definitive: the request never reached the issuing
    // connection, so no effect began. The typed classification lets callers
    // (including native ports) report them without an uncertain outcome.
    pub(in crate::runtime) fn reject(self) {
        let _ = self.response.clone().send(Err(command_not_dispatched(
            "command ended or cancelled before dispatch".into(),
        )));
        drop(self);
    }
    pub(in crate::runtime) fn reject_unavailable(self, reason: &str) {
        let _ = self
            .response
            .clone()
            .send(Err(command_not_dispatched(reason.to_owned())));
        drop(self);
    }
    pub(in crate::runtime) fn respond(self, result: Result<bmux_ipc::Response>) {
        if result.is_err() {
            // A transport failure is not proof that the server effect settled.
            // Keep cleanup-required scope/code ownership, never authorize finish
            // or replay from a lost response. Definitive server denials below
            // are settled outcomes and do not enter this uncertain state.
            let _ = self
                .invocation
                .fail_cleanup("selected command transport outcome unknown; do not replay".into());
        }
        let result = result
            .map_err(|error| command_dispatch_error(error.to_string()))
            .and_then(|response| match response {
                bmux_ipc::Response::Ok(bmux_ipc::ResponsePayload::ServiceInvoked { payload }) => {
                    Ok(payload)
                }
                bmux_ipc::Response::Ok(bmux_ipc::ResponsePayload::CurrentStreamProvenance {
                    provenance,
                }) => bmux_plugin_sdk::encode_service_message(&provenance),
                bmux_ipc::Response::Err(error) => Err(command_dispatch_error(format!(
                    "selected command request denied: {error:?}"
                ))),
                bmux_ipc::Response::Ok(_) => Err(command_dispatch_error(
                    "unexpected selected command response".into(),
                )),
            });
        // Ownership (including admission) remains in this request until the
        // actual response settles, even if the synchronous observer disappeared.
        let _ = self.response.clone().send(result);
        drop(self);
    }
}
const fn command_dispatch_error(details: String) -> bmux_plugin_sdk::PluginError {
    bmux_plugin_sdk::PluginError::ServiceProtocol { details }
}
/// Definitive rejection before the request reached the issuing connection.
const fn command_not_dispatched(details: String) -> bmux_plugin_sdk::PluginError {
    bmux_plugin_sdk::PluginError::RejectedBeforeDispatch { details }
}
impl CommandDispatch {
    pub(in crate::runtime) fn channel() -> (
        Self,
        CommandDispatchOwner,
        switchy_async::sync::mpsc::BoundedReceiver<CommandDispatchRequest>,
    ) {
        let (sender, receiver) = switchy_async::sync::mpsc::channel(8);
        let cancellation = bmux_plugin_sdk::ServiceCancellation::new();
        let scopes = Arc::new(Mutex::new(BTreeMap::new()));
        (
            Self {
                sender,
                slots: Arc::new(switchy_async::sync::Semaphore::new(8)),
                scopes: scopes.clone(),
                state: None,
                parent: None,
                cancellation: cancellation.clone(),
            },
            CommandDispatchOwner {
                scopes,
                cancellation,
            },
            receiver,
        )
    }
    pub(in crate::runtime) fn with_state(
        mut self,
        state: super::plugin_runtime::RuntimeCommandState,
    ) -> Self {
        self.state = Some(Arc::new(state));
        self
    }
    /// The issuing callback entry while it is still running.
    pub(in crate::runtime) fn parent(&self) -> Option<bmux_plugin::CallbackEntryLease> {
        self.parent
            .as_ref()
            .and_then(bmux_plugin::WeakCallbackEntryLease::upgrade)
    }
    pub(in crate::runtime) fn with_parent(
        mut self,
        parent: &bmux_plugin::CallbackEntryLease,
    ) -> Self {
        self.parent = Some(parent.downgrade());
        self
    }
    /// Dispatch one typed service request on the issuing connection.
    ///
    /// `caller` is the plugin the admitted `invocation` belongs to, as bound
    /// by the host when it selected the instance; the pump forwards it as
    /// [`bmux_ipc::Request::InvokeServiceAsPlugin`] attribution.
    pub(in crate::runtime) fn invoke(
        &self,
        invocation: &bmux_plugin_runtime::InvocationScope,
        caller: Option<&bmux_plugin::PluginId>,
        request: &bmux_plugin_sdk::HostServiceRequest<'_>,
    ) -> bmux_plugin_sdk::Result<Vec<u8>> {
        if self.cancellation.is_cancelled() {
            return Err(command_not_dispatched(
                "selected command lifetime ended".into(),
            ));
        }
        if request.payload.len() > bmux_plugin_sdk::abi::MAX_BUFFER_BYTES {
            return Err(command_dispatch_error(
                "selected command request exceeds bound".into(),
            ));
        }
        let kind = invoke_kind_from_service_kind(request.kind)
            .ok_or_else(|| command_dispatch_error("unsupported command service kind".into()))?;
        self.send(
            invocation,
            caller,
            bmux_ipc::Request::InvokeService {
                capability: request.capability.into(),
                kind,
                interface_id: request.interface.into(),
                operation: request.operation.into(),
                payload: request.payload.to_vec(),
            },
        )
    }

    /// Origin of the issuing command connection, answered by the server for
    /// that connection. The host builds the request; plugins cannot alter it.
    pub(in crate::runtime) fn stream_origin(
        &self,
        invocation: &bmux_plugin_runtime::InvocationScope,
    ) -> bmux_plugin_sdk::Result<bmux_ipc::StreamProvenance> {
        if self.cancellation.is_cancelled() {
            return Err(command_not_dispatched(
                "selected command lifetime ended".into(),
            ));
        }
        let encoded = self.send(invocation, None, bmux_ipc::Request::CurrentStreamProvenance)?;
        bmux_plugin_sdk::decode_service_message(&encoded)
    }

    fn send(
        &self,
        invocation: &bmux_plugin_runtime::InvocationScope,
        caller: Option<&bmux_plugin::PluginId>,
        request: bmux_ipc::Request,
    ) -> bmux_plugin_sdk::Result<Vec<u8>> {
        let admission = invocation
            .try_admit()
            .map_err(|error| command_dispatch_error(error.to_string()))?;
        let (response, receiver) = switchy_thread::sync::mpsc::sync_channel(1);
        CommandDispatchRequest {
            request,
            caller_plugin_id: caller.map(|caller| caller.as_str().to_owned()),
            response,
            registered: false,
            _admission: admission,
            invocation: invocation.clone(),
            scopes: self.scopes.clone(),
            _parent: self.parent(),
            _slot: self.slots.clone().try_acquire_owned().map_err(|_| {
                command_not_dispatched(
                    "selected command capacity exhausted; request not dispatched".into(),
                )
            })?,
            cancellation: self.cancellation.clone(),
        }
        .enqueue(&self.sender)?;
        receiver.recv().map_err(|_| {
            command_dispatch_error(
                "selected command response lost; outcome unknown, do not replay".into(),
            )
        })?
    }
}

pub(super) struct InvokingTransportRequest {
    pub request: bmux_ipc::Request,
    pub response: switchy_thread::sync::mpsc::SyncSender<Result<bmux_ipc::Response>>,
}

pub(super) struct InvokingTransportGuard;

impl Drop for InvokingTransportGuard {
    fn drop(&mut self) {
        INVOKING_TRANSPORT.with(|slot| slot.borrow_mut().take());
    }
}

pub(super) fn enter_invoking_transport(
    sender: switchy_async::sync::mpsc::BoundedSender<InvokingTransportRequest>,
) -> InvokingTransportGuard {
    INVOKING_TRANSPORT.with(|slot| *slot.borrow_mut() = Some(sender));
    InvokingTransportGuard
}

switchy_async::task_local! {
    // Marks selected work, which holds a selected slot while it runs: nothing it does may
    // wait for a pool slot (see `holds_host_slot`). Set only by the selected host dispatch
    // below, never decoded from requests.
    static HOLDING_HOST_SLOT: ();
}

/// Server-authenticated authority retained for one provider dispatch. Only the
/// service-handler entrypoint constructs this value; serialized plugin context
/// fields neither create nor replace it. Moving it to a blocking worker retains
/// the original internal/client principal and stream-provenance semantics.
#[derive(Clone)]
pub(in crate::runtime) struct CallbackDependency {
    // Weak on purpose: the server context of a nested call can be retained by
    // the callee (e.g. for a launched pane). A strong lease there would keep
    // the caller's invocation admitted until the callee let go, so the
    // caller's call could never finish draining.
    pub entry: bmux_plugin::WeakCallbackEntryLease,
}

#[derive(Clone)]
pub(in crate::runtime) struct AuthenticatedServiceInvocation {
    context: bmux_server::ServiceInvokeContext,
    runtime: switchy_async::runtime::Handle,
    cancellation: bmux_plugin_sdk::ServiceCancellation,
    /// The selected slots this invocation takes from, in place of the process's own: a test
    /// that fills a pool must not share it with the tests running beside it.
    #[cfg(test)]
    selected_slots: Option<Arc<switchy_async::sync::Semaphore>>,
}

pub(in crate::runtime) struct CancelProviderOnDrop(bmux_plugin_sdk::ServiceCancellation);
impl Drop for CancelProviderOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

// simulation-safe: a simulated thread is one of its own, and no thread serves two processes
thread_local! {
    // Execution-location guard only, never a kernel eligibility grant or origin.
    #[allow(clippy::missing_const_for_thread_local)] // Const already; misreported on Android.
    static IN_BLOCKING_PLUGIN_WORKER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    // Set only at persistent host-thread startup, never by a callback guard.
    // These threads execute synchronous jobs and never poll Tokio futures.
    #[allow(clippy::missing_const_for_thread_local)] // Const already; misreported on Android.
    static ON_HOST_CALLBACK_THREAD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

struct BlockingPluginWorkerGuard(bool);
impl BlockingPluginWorkerGuard {
    fn enter() -> Self {
        Self(IN_BLOCKING_PLUGIN_WORKER.with(|active| active.replace(true)))
    }
}
impl Drop for BlockingPluginWorkerGuard {
    fn drop(&mut self) {
        IN_BLOCKING_PLUGIN_WORKER.with(|active| active.set(self.0));
    }
}

type SelectedRequestJob = Box<dyn FnOnce() + Send + 'static>;

/// The bounded pool host callbacks run on (synchronous plugin callbacks never run on a Tokio
/// worker).
///
/// Host work holds a slot of one of two pools while it runs: a callback one here, selected
/// work one of [`SelectedRequestExecutor`]'s. Either may need more host work before it can
/// finish (a callback synchronously invoking a service whose provider needs a callback of its
/// own; selected work whose provider makes selected requests), so work that holds a slot never
/// waits for one (see [`holds_host_slot`]): with every slot held by work waiting for slots, it
/// would wait forever. It is admitted over the bound instead (a callback on an overflow
/// thread), bounded by the depth of the calls. Work holding no slot waits for a free one, at
/// most [`HOST_SLOT_WAIT`], so a burst (a server restoring every pane at once) queues rather
/// than fails.
struct HostCallbackExecutor {
    sender: switchy_thread::sync::mpsc::SyncSender<SelectedRequestJob>,
    receiver: Arc<Mutex<switchy_thread::sync::mpsc::Receiver<SelectedRequestJob>>>,
    slots: Arc<switchy_async::sync::Semaphore>,
    /// How many slots there are, and so how many threads at most.
    bound: usize,
    /// How many threads run. They start as slots are first held at once: most commands
    /// need one, if any, and starting them all takes longer than running such a command.
    threads: Mutex<usize>,
}

/// How long host work holding no slot may wait for a free one.
const HOST_SLOT_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Whether the caller holds a slot of either host pool: it runs on a host callback thread, or
/// in selected work. Such a caller must never wait for a slot (see [`HostCallbackExecutor`]).
pub(in crate::runtime) fn holds_host_slot() -> bool {
    ON_HOST_CALLBACK_THREAD.with(std::cell::Cell::get)
        || HOLDING_HOST_SLOT.try_with(|()| ()).is_ok()
}

/// Run `work` for a caller that holds a host slot and waits for it elsewhere (see
/// [`holds_host_slot`]).
pub(in crate::runtime) async fn holding_host_slot<T>(work: impl Future<Output = T>) -> T {
    HOLDING_HOST_SLOT.scope((), work).await
}

/// Take one of `slots`, waiting (blocking this thread) at most `wait` for one to free.
///
/// The wait is the semaphore's own queue, driven on `runtime` (the selected host reactor), so
/// a freed slot is handed over at once and in arrival order; this thread only blocks for the
/// answer, which always comes within `wait`.
fn wait_for_slot(
    runtime: &switchy_async::runtime::Handle,
    slots: &Arc<switchy_async::sync::Semaphore>,
    wait: std::time::Duration,
) -> Option<switchy_async::sync::OwnedSemaphorePermit> {
    if let Ok(permit) = slots.clone().try_acquire_owned() {
        return Some(permit);
    }
    if wait.is_zero() {
        return None;
    }
    let (sender, receiver) = switchy_thread::sync::mpsc::sync_channel(1);
    let slots = slots.clone();
    runtime.spawn(async move {
        let permit = switchy_async::time::timeout(wait, slots.acquire_owned())
            .await
            .ok()
            .and_then(Result::ok);
        let _ = sender.send(permit);
    });
    // A runtime shutting down drops the task, and with it the sender: no slot.
    receiver.recv().ok().flatten()
}

/// The least a nested host call waits for its reply once the client request it serves is past
/// its deadline. The handler has started (it may be part-way through effects), so its nested
/// calls still run; the grace lets quick ones (a compensating step after a failure) confirm,
/// while a call that hangs releases its thread soon after the deadline.
const NESTED_REPLY_GRACE: std::time::Duration = std::time::Duration::from_millis(250);

/// The deadline of a host-service call made at `now` with `timeout`, inside a client request
/// with `request` as its deadline: the request's deadline still bounds the call, so a call can
/// only tighten it; outside any request (an activation's own call) the call's timeout is its
/// deadline; with neither there is none, and waits use the host's defaults.
fn call_deadline(
    request: Option<Instant>,
    timeout: Option<std::time::Duration>,
    now: Instant,
) -> Option<Instant> {
    let call = timeout.map(|timeout| now + timeout);
    match (request, call) {
        (Some(request), Some(call)) => Some(request.min(call)),
        (request, call) => request.or(call),
    }
}

/// How long a nested host call waits for its reply when the client request it serves set no
/// deadline.
const DEFAULT_NESTED_REPLY_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// How long a nested host call waits for its reply, at `now`, serving a client request with
/// `deadline`.
///
/// A client that set a deadline chose how long its request may take, and the nested calls it
/// waits on are part of that request: they wait for the rest of it, however long the client
/// allowed (never cut short by the default, which would abandon a call the client still waits
/// for), and get [`NESTED_REPLY_GRACE`] once it has passed. Only a request without a deadline
/// gets [`DEFAULT_NESTED_REPLY_WAIT`].
fn nested_reply_wait(deadline: Option<Instant>, now: Instant) -> std::time::Duration {
    deadline.map_or(DEFAULT_NESTED_REPLY_WAIT, |deadline| {
        deadline
            .saturating_duration_since(now)
            .max(NESTED_REPLY_GRACE)
    })
}

/// How a nested kernel request is named in diagnostics: a service call by interface and
/// operation. Never its payload.
fn kernel_request_label_from_request(request: &bmux_ipc::Request) -> String {
    match request {
        bmux_ipc::Request::InvokeService {
            interface_id,
            operation,
            ..
        }
        | bmux_ipc::Request::InvokeServiceAsPlugin {
            interface_id,
            operation,
            ..
        } => format!("{interface_id}.{operation}"),
        _ => "kernel request".to_string(),
    }
}

impl HostCallbackExecutor {
    fn get() -> Shared<Self> {
        // simulation-safe: one per run
        static EXECUTOR: RunShared<HostCallbackExecutor> =
            RunShared::new(|| HostCallbackExecutor::new(16));
        EXECUTOR.get()
    }

    fn new(bound: usize) -> Self {
        let (sender, receiver) =
            switchy_thread::sync::mpsc::sync_channel::<SelectedRequestJob>(bound);
        Self {
            sender,
            receiver: Arc::new(Mutex::new(receiver)),
            slots: Arc::new(switchy_async::sync::Semaphore::new(bound)),
            bound,
            threads: Mutex::new(0),
        }
    }

    /// Start threads until there is one for every slot held. A job's thread releases its
    /// slot when the job is done, so the caller, holding a slot, then has a thread.
    fn start_threads(&self) -> std::io::Result<()> {
        let mut threads = self
            .threads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let held = self.bound - self.slots.available_permits().min(self.bound);
        while *threads < held {
            let receiver = self.receiver.clone();
            switchy_thread::thread::Builder::new()
                .name(format!("bmux-host-callback-{}", *threads))
                .spawn(move || {
                    ON_HOST_CALLBACK_THREAD.with(|location| location.set(true));
                    loop {
                        let job = match receiver.lock() {
                            Ok(receiver) => receiver.recv(),
                            Err(_) => break,
                        };
                        let Ok(job) = job else { break };
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                    }
                })?;
            *threads += 1;
        }
        drop(threads);
        Ok(())
    }

    /// Run `job` on a host callback thread: in a free slot, else (if the caller holds a host
    /// slot) on an overflow thread, else once a slot frees, waiting on `runtime` at most `wait`.
    async fn submit(
        &self,
        runtime: &switchy_async::runtime::Handle,
        job: SelectedRequestJob,
        wait: std::time::Duration,
    ) -> bmux_plugin_sdk::Result<()> {
        let unavailable = |details| bmux_plugin_sdk::PluginError::HostUnavailable { details };
        let nested = holds_host_slot();
        let permit = match self.slots.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) if nested => return Self::overflow(job),
            Err(_) => {
                // Waited on the selected host reactor: the caller may be polling from a
                // runtime without a timer.
                let slots = self.slots.clone();
                runtime
                    .spawn(async move {
                        switchy_async::time::timeout(wait, slots.acquire_owned()).await
                    })
                    .await
                    .map_err(|_| {
                        unavailable(
                            "host callback executor unavailable; callback not dispatched".into(),
                        )
                    })?
                    .map_err(|_| bmux_plugin_sdk::PluginError::HostTimeout {
                        details: "host callback executor saturated; callback not dispatched".into(),
                    })?
                    .map_err(|_| {
                        unavailable(
                            "host callback executor unavailable; callback not dispatched".into(),
                        )
                    })?
            }
        };
        self.start_threads().map_err(|error| {
            unavailable(format!(
                "host callback thread failed: {error}; callback not dispatched"
            ))
        })?;
        self.sender
            .try_send(Box::new(move || {
                let _permit = permit;
                job();
            }))
            .map_err(|_| {
                unavailable("host callback executor unavailable; callback not dispatched".into())
            })
    }

    /// Run `job` on a thread of its own, as a host callback thread.
    fn overflow(job: SelectedRequestJob) -> bmux_plugin_sdk::Result<()> {
        switchy_thread::thread::Builder::new()
            .name("bmux-host-callback-nested".into())
            .spawn(move || {
                ON_HOST_CALLBACK_THREAD.with(|location| location.set(true));
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
            })
            .map(drop)
            .map_err(|error| bmux_plugin_sdk::PluginError::ServiceProtocol {
                details: format!(
                    "host callback overflow thread failed: {error}; callback not dispatched"
                ),
            })
    }
}

/// Build a queue-owned job. An unaccepted job simply drops its unused admission.
/// Once accepted, the admission moves with the effect future, never with the
/// response receiver. Dropping/timing out that receiver cannot cancel the job.
/// The selected runtime must remain alive until its admitted jobs have drained.
#[cfg(test)]
fn selected_effect_job(
    runtime: switchy_async::runtime::Handle,
    admission: Option<bmux_plugin_runtime::AdmissionGuard>,
    work: impl Future<Output = ()> + Send + 'static,
) -> SelectedRequestJob {
    Box::new(move || {
        // Spawn rather than poll here: the dedicated dispatcher never blocks on
        // domain callbacks and cannot deadlock recursive selected dispatch.
        runtime.spawn(async move {
            let _admission = admission;
            work.await;
        });
    })
}

struct SelectedRequestExecutor {
    #[cfg(test)]
    sender: switchy_thread::sync::mpsc::SyncSender<SelectedRequestJob>,
    slots: Arc<switchy_async::sync::Semaphore>,
}

impl SelectedRequestExecutor {
    fn get() -> bmux_plugin_sdk::Result<Arc<Self>> {
        // simulation-safe: one per run
        static EXECUTOR: RunShared<OnceLock<Result<Arc<SelectedRequestExecutor>, String>>> =
            RunShared::new(OnceLock::new);
        let executor = EXECUTOR.get();
        executor
            .get_or_init(|| {
                const CAPACITY: usize = 64;
                #[cfg(test)]
                let sender = {
                    let (sender, receiver) =
                        switchy_thread::sync::mpsc::sync_channel::<SelectedRequestJob>(CAPACITY);
                    switchy_thread::thread::Builder::new()
                        .name("bmux-host-dispatch".into())
                        .spawn(move || {
                            while let Ok(job) = receiver.recv() {
                                debug_assert!(
                                    switchy_async::runtime::Handle::try_current().is_err()
                                );
                                // Losing a job response is explicitly uncertain, never a
                                // reason to kill the dispatcher or replay another effect.
                                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                            }
                        })
                        .map_err(|error| {
                            format!("selected host executor startup failed: {error}")
                        })?;
                    sender
                };
                Ok(Arc::new(Self {
                    #[cfg(test)]
                    sender,
                    slots: Arc::new(switchy_async::sync::Semaphore::new(CAPACITY)),
                }))
            })
            .clone()
            .map_err(|details| bmux_plugin_sdk::PluginError::ServiceProtocol { details })
    }
}

impl bmux_plugin::InvocationKernelDispatch for AuthenticatedServiceInvocation {
    fn execute(
        &self,
        invocation: &bmux_plugin_runtime::InvocationScope,
        request: &[u8],
    ) -> bmux_plugin_sdk::Result<Vec<u8>> {
        let protocol = |details| bmux_plugin_sdk::PluginError::ServiceProtocol { details };
        if self.cancellation.is_cancelled() {
            return Err(protocol("authenticated kernel invocation cancelled".into()));
        }
        // Execution is handed to dispatch_selected_request_typed's bounded slot
        // admission below. Do not require a CLI thread-local worker marker here:
        // the shared callback executor owns a different blocking thread and
        // already carries explicit scope admission. Placement is validated at
        // the executor seam; caller authority remains the retained server context.
        if request.len() > bmux_plugin_sdk::abi::MAX_BUFFER_BYTES {
            return Err(protocol(
                "kernel request exceeds negotiated buffer bound".into(),
            ));
        }
        let decoded: bmux_ipc::Request = bmux_ipc::decode(request)
            .map_err(|error| protocol(format!("authenticated dispatch failed: {error:#}")))?;
        // Caller identity is host-derived from the admitted scope; a plugin
        // kernel request may never assert one.
        if plugin_forbidden_kernel_request(&decoded) {
            return Err(protocol(
                "plugins may not assert caller identity in kernel requests".into(),
            ));
        }
        let _admission = invocation
            .try_admit()
            .map_err(|error| protocol(error.to_string()))?;
        // O(1) zero-round-trip fast path: stream provenance is read directly
        // from the authenticated server context with zero thread hops, zero
        // Tokio spawns, and zero outer Request/Response serialization.
        if matches!(decoded, bmux_ipc::Request::CurrentStreamProvenance) {
            let provenance = self.context.current_stream_provenance();
            return bmux_ipc::encode(&bmux_ipc::ResponsePayload::CurrentStreamProvenance {
                provenance,
            })
            .map_err(|error| protocol(error.to_string()));
        }
        // execute_request uses this exact authenticated server context. It preserves
        // HostInternal only when the server originally issued it, and performs
        // the same authoritative client/stream checks for external requests.
        // No bridge pointer, caller metadata or ambient connection is consulted.
        let response = self.dispatch_selected_request_typed(decoded, Some(invocation))?;
        match response {
            bmux_ipc::Response::Ok(payload) => {
                let bytes =
                    bmux_ipc::encode(&payload).map_err(|error| protocol(error.to_string()))?;
                if bytes.len() > bmux_plugin_sdk::abi::MAX_BUFFER_BYTES {
                    return Err(protocol(
                        "kernel response exceeds bound; operation must not be replayed".into(),
                    ));
                }
                Ok(bytes)
            }
            bmux_ipc::Response::Err(error) => Err(protocol(format!(
                "authenticated kernel request denied: {error:?}"
            ))),
        }
    }
}

impl AuthenticatedServiceInvocation {
    pub(in crate::runtime) fn with_callback_parent(
        mut self,
        entry: &bmux_plugin::CallbackEntryLease,
    ) -> Self {
        self.context = self
            .context
            .with_host_dispatch_context(Arc::new(CallbackDependency {
                entry: entry.downgrade(),
            }));
        self
    }
    pub(in crate::runtime) fn callback_parent(
        &self,
    ) -> bmux_plugin_sdk::Result<Option<bmux_plugin::CallbackEntryLease>> {
        self.context
            .host_dispatch_context::<CallbackDependency>()
            .map(|context| context.and_then(|context| context.entry.upgrade()))
            .map_err(|error| command_dispatch_error(error.to_string()))
    }

    pub(in crate::runtime) fn selected_service_availability(
        &self,
        invocation: &bmux_plugin_runtime::InvocationScope,
        key: &bmux_plugin_sdk::typed_dispatch::ServiceAvailabilityKey,
    ) -> bmux_plugin_sdk::Result<bmux_plugin_sdk::typed_dispatch::SelectedServiceAvailability> {
        let protocol = |details| bmux_plugin_sdk::PluginError::ServiceProtocol { details };
        key.validate()?;
        let _admission = invocation
            .try_admit()
            .map_err(|error| protocol(error.to_string()))?;
        if self.cancellation.is_cancelled()
            || invocation
                .is_cancelled()
                .map_err(|error| protocol(error.to_string()))?
        {
            return Err(protocol("availability invocation cancelled".into()));
        }
        self.context
            .selected_service_availability(key)
            .map_err(|error| {
                protocol(format!(
                    "selected availability denied or unavailable: {error:#}"
                ))
            })
    }

    /// Selected transport dispatch for host-owned work outside any plugin
    /// invocation scope (e.g. a host watcher acting for its own plugin). The
    /// placement, cancellation and server authority checks are unchanged.
    pub(in crate::runtime) fn execute_response(
        &self,
        request: &[u8],
    ) -> bmux_plugin_sdk::Result<bmux_ipc::ResponsePayload> {
        self.execute_response_with_scope(request, None)
    }

    /// Retain an effect admission in the dispatcher job, independently of the
    /// synchronous response observer. This is the scoped plugin service seam.
    pub(in crate::runtime) fn execute_response_scoped(
        &self,
        invocation: &bmux_plugin_runtime::InvocationScope,
        request: &[u8],
    ) -> bmux_plugin_sdk::Result<bmux_ipc::ResponsePayload> {
        self.execute_response_with_scope(request, Some(invocation))
    }

    /// Host-authenticated origin of this invocation's stream. Read directly
    /// from the authenticated server context in O(1) without IPC encoding,
    /// thread hops, or Tokio task spawns.
    pub(in crate::runtime) fn stream_origin(
        &self,
        invocation: &bmux_plugin_runtime::InvocationScope,
    ) -> bmux_plugin_sdk::Result<bmux_ipc::StreamProvenance> {
        if self.cancellation.is_cancelled() {
            return Err(command_dispatch_error(
                "authenticated invocation cancelled".into(),
            ));
        }
        let _admission = invocation
            .try_admit()
            .map_err(|error| command_dispatch_error(error.to_string()))?;
        Ok(self.context.current_stream_provenance())
    }

    fn execute_response_with_scope(
        &self,
        request: &[u8],
        invocation: Option<&bmux_plugin_runtime::InvocationScope>,
    ) -> bmux_plugin_sdk::Result<bmux_ipc::ResponsePayload> {
        let protocol = |details| bmux_plugin_sdk::PluginError::ServiceProtocol { details };
        if self.cancellation.is_cancelled() {
            return Err(protocol("authenticated invocation cancelled".into()));
        }
        if request.len() > bmux_plugin_sdk::abi::MAX_BUFFER_BYTES {
            return Err(protocol("authenticated request exceeds bound".into()));
        }
        let decoded: bmux_ipc::Request = bmux_ipc::decode(request)
            .map_err(|error| protocol(format!("authenticated dispatch failed: {error:#}")))?;
        if matches!(decoded, bmux_ipc::Request::CurrentStreamProvenance) {
            let _admission = invocation
                .map(bmux_plugin_runtime::InvocationScope::try_admit)
                .transpose()
                .map_err(|error| protocol(error.to_string()))?;
            return Ok(bmux_ipc::ResponsePayload::CurrentStreamProvenance {
                provenance: self.context.current_stream_provenance(),
            });
        }
        match self.dispatch_selected_request_typed(decoded, invocation)? {
            bmux_ipc::Response::Ok(payload) => Ok(payload),
            bmux_ipc::Response::Err(error) => {
                Err(protocol(format!("authenticated request denied: {error:?}")))
            }
        }
    }

    /// Execute a nested typed service invocation directly on the selected
    /// Tokio runtime without blocking an OS thread, funneling through a
    /// single dispatcher thread, or encoding/decoding outer IPC envelopes.
    ///
    /// Ownership of `admission` moves into the spawned effect future so
    /// dropping or timing out the awaiting future never releases admission
    /// before the effect settles.
    ///
    /// `timeout` is the one the call set, held to like
    /// [`Self::with_call_timeout`]'s.
    #[allow(clippy::too_many_arguments)] // One request, attributed and admitted.
    pub(in crate::runtime) async fn invoke_service_async(
        &self,
        admission: bmux_plugin_runtime::AdmissionGuard,
        caller: &bmux_plugin::PluginId,
        capability: String,
        kind: bmux_ipc::InvokeServiceKind,
        interface_id: String,
        operation: String,
        payload: Vec<u8>,
        timeout: Option<std::time::Duration>,
    ) -> bmux_plugin_sdk::Result<Vec<u8>> {
        let protocol = |details| bmux_plugin_sdk::PluginError::ServiceProtocol { details };
        let timed_out = |details| bmux_plugin_sdk::PluginError::HostTimeout { details };
        let unavailable = |details| bmux_plugin_sdk::PluginError::HostUnavailable { details };
        if payload.len() > bmux_plugin_sdk::abi::MAX_BUFFER_BYTES {
            return Err(protocol("authenticated request exceeds bound".into()));
        }
        if self.cancellation.is_cancelled() {
            return Err(protocol("authenticated invocation cancelled".into()));
        }
        let call_interface = interface_id.clone();
        let call_operation = operation.clone();
        let request = bmux_ipc::Request::InvokeService {
            capability,
            kind,
            interface_id,
            operation,
            payload,
        };
        let authority = self
            .clone()
            .with_plugin_caller(caller)
            .with_call_timeout(timeout);
        let deadline = authority.context.request_deadline();
        let (sender, receiver) = switchy_async::sync::oneshot::channel();
        let work = async move {
            let _admission = admission;
            let result = if authority.cancellation.is_cancelled() {
                Err(protocol("authenticated invocation cancelled".into()))
            } else {
                let response = authority.context.execute_request(request).await;
                match response {
                    Ok(bmux_ipc::Response::Ok(bmux_ipc::ResponsePayload::ServiceInvoked {
                        payload,
                    })) => {
                        if payload.len() > bmux_plugin_sdk::abi::MAX_BUFFER_BYTES {
                            Err(protocol(
                                "host response exceeds bound; outcome unknown, do not replay"
                                    .into(),
                            ))
                        } else {
                            Ok(payload)
                        }
                    }
                    Ok(bmux_ipc::Response::Err(error)) => {
                        Err(protocol(format!("authenticated request denied: {error:?}")))
                    }
                    Ok(bmux_ipc::Response::Ok(_)) => {
                        Err(protocol("unexpected authenticated service response".into()))
                    }
                    Err(error) => Err(protocol(format!(
                        "authenticated dispatch failed: {error:#}"
                    ))),
                }
            };
            let _ = sender.send(result);
        };
        self.runtime.spawn(HOLDING_HOST_SLOT.scope((), work));
        let deadline_bound = deadline.is_some();
        let reply_wait = nested_reply_wait(deadline, switchy_time::instant_now());
        let sleep = {
            let _entered = self.runtime.enter();
            switchy_async::time::sleep(reply_wait)
        };
        switchy_async::select! {
            reply = receiver => reply.map_err(|_| {
                unavailable("selected host response lost; outcome unknown, do not replay".into())
            })?,
            () = sleep => {
                let call = format!("{call_interface}.{call_operation}");
                switchy_log::warn!(
                    call = %call,
                    waited_ms = reply_wait.as_millis(),
                    deadline_bound,
                    "nested host call gave up waiting for its reply; outcome unknown"
                );
                Err(timed_out(format!(
                    "selected host response to {call} unconfirmed; outcome unknown, do not replay"
                )))
            }
        }
    }

    /// `limit`, cut to what is left before the client request this invocation serves stops
    /// waiting (zero once it has passed).
    fn bounded_wait(&self, limit: std::time::Duration) -> std::time::Duration {
        self.context.request_deadline().map_or(limit, |deadline| {
            limit.min(deadline.saturating_duration_since(switchy_time::instant_now()))
        })
    }

    /// A selected slot for `request`: a free one; none for a caller holding a host slot (it is
    /// admitted over the bound, see `HostCallbackExecutor`); else one waited for, blocking this
    /// thread, at most until the client's deadline or the slot wait runs out.
    fn selected_slot(
        &self,
        slots: &Arc<switchy_async::sync::Semaphore>,
        request: &bmux_ipc::Request,
        in_runtime: bool,
    ) -> bmux_plugin_sdk::Result<Option<switchy_async::sync::OwnedSemaphorePermit>> {
        let timed_out = |details| bmux_plugin_sdk::PluginError::HostTimeout { details };
        Ok(match slots.clone().try_acquire_owned() {
            Ok(permit) => Some(permit),
            // Admitted over the bound: a caller holding a host slot never waits for one (see
            // `HostCallbackExecutor`).
            Err(_) if holds_host_slot() => None,
            Err(_) => {
                let wait = self.bounded_wait(HOST_SLOT_WAIT);
                let take = || wait_for_slot(&self.runtime, slots, wait);
                let permit = if in_runtime {
                    switchy_async::task::block_in_place(take)
                } else {
                    take()
                };
                Some(permit.ok_or_else(|| {
                    let call = kernel_request_label_from_request(request);
                    switchy_log::warn!(
                        call = %call,
                        waited_ms = wait.as_millis(),
                        deadline_bound = wait < HOST_SLOT_WAIT,
                        "nested host call found no free slot; not dispatched"
                    );
                    timed_out(format!(
                        "selected host executor saturated; {call} not dispatched"
                    ))
                })?)
            }
        })
    }

    fn dispatch_selected_request_typed(
        &self,
        request: bmux_ipc::Request,
        invocation: Option<&bmux_plugin_runtime::InvocationScope>,
    ) -> bmux_plugin_sdk::Result<bmux_ipc::Response> {
        let protocol = |details| bmux_plugin_sdk::PluginError::ServiceProtocol { details };
        // The host giving up (no slot, no worker, no reply in time) is not a
        // fault in the request; type it so callers can classify it.
        let timed_out = |details| bmux_plugin_sdk::PluginError::HostTimeout { details };
        // Validate placement before admission or dispatch. No worker marker can
        // prove that a thread is outside an active Tokio future poll.
        let current = switchy_async::runtime::Handle::try_current().ok();
        let host_thread = ON_HOST_CALLBACK_THREAD.with(std::cell::Cell::get);
        if !host_thread
            && current.as_ref().is_some_and(|handle| {
                handle.runtime_flavor() != switchy_async::RuntimeFlavor::MultiThread
            })
        {
            return Err(protocol(
                "synchronous host dispatch requires async port on current-thread runtime".into(),
            ));
        }
        let executor = SelectedRequestExecutor::get()?;
        let slots = &executor.slots;
        #[cfg(test)]
        let slots = self.selected_slots.as_ref().unwrap_or(slots);
        let permit = self.selected_slot(slots, &request, current.is_some())?;
        // Admission belongs to the spawned effect, not to recv_timeout below.
        // Closure racing this acquisition either rejects before spawn or must
        // wait for the owned effect to settle.
        let admission = invocation
            .map(bmux_plugin_runtime::InvocationScope::try_admit)
            .transpose()
            .map_err(|error| protocol(error.to_string()))?;
        let call_label = kernel_request_label_from_request(&request);
        let authority = self.clone();
        let (sender, receiver) = switchy_thread::sync::mpsc::sync_channel(1);
        let work = async move {
            let _permit = permit;
            let _admission = admission;
            let result = if authority.cancellation.is_cancelled() {
                Err(protocol("authenticated invocation cancelled".into()))
            } else {
                authority
                    .context
                    .execute_request(request)
                    .await
                    .map_err(|error| protocol(format!("authenticated dispatch failed: {error:#}")))
            };
            let result = result.and_then(|response| {
                if let bmux_ipc::Response::Ok(bmux_ipc::ResponsePayload::ServiceInvoked {
                    ref payload,
                }) = response
                    && payload.len() > bmux_plugin_sdk::abi::MAX_BUFFER_BYTES
                {
                    return Err(protocol(
                        "host response exceeds bound; outcome unknown, do not replay".into(),
                    ));
                }
                Ok(response)
            });
            let _ = sender.send(result);
        };
        // The work holds a selected slot (or was admitted over the bound for a holder), so
        // nothing it does may wait for a slot (see `HostCallbackExecutor`).
        // Spawn directly onto the selected runtime: `Handle::spawn` is thread-safe and
        // non-blocking, avoiding single-thread serialization on a dedicated dispatcher thread.
        self.runtime.spawn(HOLDING_HOST_SLOT.scope((), work));
        let deadline_bound = self.context.request_deadline().is_some();
        let reply_wait =
            nested_reply_wait(self.context.request_deadline(), switchy_time::instant_now());
        let wait = move || {
            receiver.recv_timeout(reply_wait).map_err(|_| {
                switchy_log::warn!(
                    call = %call_label,
                    waited_ms = reply_wait.as_millis(),
                    deadline_bound,
                    "nested host call gave up waiting for its reply; outcome unknown"
                );
                timed_out(format!(
                    "selected host response to {call_label} unconfirmed; outcome unknown, do not replay"
                ))
            })?
        };
        if current.is_some() && !host_thread {
            switchy_async::task::block_in_place(wait)
        } else {
            wait()
        }
    }

    pub(in crate::runtime) const fn runtime_handle(&self) -> &switchy_async::runtime::Handle {
        &self.runtime
    }

    pub(in crate::runtime) fn runtime_is_multi_thread(&self) -> bool {
        self.runtime.runtime_flavor() == switchy_async::RuntimeFlavor::MultiThread
            && switchy_async::runtime::Handle::try_current().is_ok_and(|handle| {
                handle.runtime_flavor() == switchy_async::RuntimeFlavor::MultiThread
            })
    }

    pub(in crate::runtime) fn cancel_on_drop(&self) -> CancelProviderOnDrop {
        CancelProviderOnDrop(self.cancellation.clone())
    }

    pub(in crate::runtime) fn with_legacy_process_context<T>(&self, run: impl FnOnce() -> T) -> T {
        let _authority = enter_service_kernel_context(self.context.clone());
        run()
    }

    /// This invocation as `caller`'s own call. Whom it serves sees `caller`, not whoever
    /// called `caller`, which the context this was made from may name.
    pub(in crate::runtime) fn with_plugin_caller(mut self, caller: &bmux_plugin::PluginId) -> Self {
        self.context = self.context.with_caller_plugin_id(caller.as_str());
        self
    }

    /// This invocation carrying one host-service call that set `timeout` as
    /// its deadline (see [`call_deadline`]): the call, and the nested calls
    /// it makes, are held to it.
    pub(in crate::runtime) fn with_call_timeout(
        mut self,
        timeout: Option<std::time::Duration>,
    ) -> Self {
        if timeout.is_some() {
            let deadline = call_deadline(
                self.context.request_deadline(),
                timeout,
                switchy_time::instant_now(),
            );
            self.context = self.context.with_request_deadline(deadline);
        }
        self
    }

    pub(in crate::runtime) fn new(context: bmux_server::ServiceInvokeContext) -> Self {
        Self {
            context,
            runtime: switchy_async::runtime::Handle::current(),
            cancellation: bmux_plugin_sdk::ServiceCancellation::new(),
            #[cfg(test)]
            selected_slots: None,
        }
    }

    /// Trusted asynchronous host entry. This changes execution location only;
    /// the closure must still validate its captured invocation and selected
    /// authority on the blocking worker before performing any effect.
    ///
    /// `runtime` is the explicitly selected host reactor. It must never be
    /// taken from the polling thread: a plugin may poll host calls from its
    /// own short-lived runtime, and work scheduled there dies with it.
    pub(in crate::runtime) async fn dispatch_host_callback<T, F>(
        runtime: switchy_async::runtime::Handle,
        callback: F,
    ) -> bmux_plugin_sdk::Result<T>
    where
        T: Send + 'static,
        F: FnOnce() -> bmux_plugin_sdk::Result<T> + Send + 'static,
    {
        Self::dispatch_host_callback_within(runtime, HOST_SLOT_WAIT, callback).await
    }

    /// [`Self::dispatch_host_callback`], waiting at most `wait` for a free callback slot.
    async fn dispatch_host_callback_within<T, F>(
        runtime: switchy_async::runtime::Handle,
        wait: std::time::Duration,
        callback: F,
    ) -> bmux_plugin_sdk::Result<T>
    where
        T: Send + 'static,
        F: FnOnce() -> bmux_plugin_sdk::Result<T> + Send + 'static,
    {
        let protocol = |details| bmux_plugin_sdk::PluginError::ServiceProtocol { details };
        let executor = HostCallbackExecutor::get();
        let (sender, receiver) = switchy_async::sync::oneshot::channel();
        let reactor = runtime.clone();
        let job: SelectedRequestJob = Box::new(move || {
            let _entered = runtime.enter();
            let _worker = BlockingPluginWorkerGuard::enter();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(callback))
                .unwrap_or_else(|_| {
                    Err(protocol(
                        "host callback panicked; outcome unknown, do not replay".into(),
                    ))
                });
            let _ = sender.send(result);
        });
        executor.submit(&reactor, job, wait).await?;
        receiver
            .await
            .map_err(|_| bmux_plugin_sdk::PluginError::HostUnavailable {
                details: "host callback response lost; outcome unknown, do not replay".into(),
            })?
    }

    pub(in crate::runtime) fn cancellation(&self) -> bmux_plugin_sdk::ServiceCancellation {
        self.cancellation.clone()
    }

    /// Run existing synchronous callbacks only on a blocking worker. The
    /// context guard is worker-local and is never retained across async yields.
    pub(in crate::runtime) async fn dispatch(
        self,
        provider: super::plugin_runtime::ProductionPlugin,
        context: bmux_plugin_sdk::NativeServiceContext,
    ) -> Result<bmux_plugin_sdk::ServiceResponse> {
        let _cancel_on_observer_drop = CancelProviderOnDrop(self.cancellation.clone());
        let runtime = self.runtime.clone();
        // A handler that has not started by the client's deadline has no effect yet: give up.
        let wait = self.bounded_wait(HOST_SLOT_WAIT);
        Self::dispatch_host_callback_within(runtime, wait, move || {
            provider.invoke_service_authenticated_sync(context, self.clone())
        })
        .await
        .map_err(bmux_error::Error::from)
    }

    /// [`Self::dispatch`] for a streaming operation: the provider's event
    /// frames reach `events` in order before its terminal response.
    pub(in crate::runtime) async fn dispatch_streaming(
        self,
        provider: super::plugin_runtime::ProductionPlugin,
        context: bmux_plugin_sdk::NativeServiceContext,
        events: bmux_plugin_sdk::ServiceEventSinkHandle,
    ) -> Result<bmux_plugin_sdk::ServiceResponse> {
        let _cancel_on_observer_drop = CancelProviderOnDrop(self.cancellation.clone());
        let runtime = self.runtime.clone();
        let wait = self.bounded_wait(HOST_SLOT_WAIT);
        Self::dispatch_host_callback_within(runtime, wait, move || {
            provider.invoke_service_streaming_authenticated_sync(context, self.clone(), events)
        })
        .await
        .map_err(bmux_error::Error::from)
    }

    /// Call one streaming service operation through this server invocation,
    /// attributed like a unary call made through it, while `invocation`
    /// stays admitted.
    pub(in crate::runtime) async fn invoke_stream(
        &self,
        invocation: &bmux_plugin_runtime::InvocationScope,
        request: bmux_plugin_sdk::HostServiceOwnedRequest,
        events: bmux_plugin_sdk::ServiceEventSinkHandle,
    ) -> bmux_plugin_sdk::Result<Vec<u8>> {
        let protocol = |details| bmux_plugin_sdk::PluginError::ServiceProtocol { details };
        let _admission = invocation
            .try_admit()
            .map_err(|error| protocol(error.to_string()))?;
        if self.cancellation.is_cancelled() {
            return Err(protocol("authenticated invocation cancelled".into()));
        }
        let kind = invoke_kind_from_service_kind(request.kind)
            .ok_or_else(|| protocol("unsupported streaming service kind".into()))?;
        let context = self.context.clone();
        let context = match request.timeout {
            Some(_) => {
                let deadline = call_deadline(
                    context.request_deadline(),
                    request.timeout,
                    switchy_time::instant_now(),
                );
                context.with_request_deadline(deadline)
            }
            None => context,
        };
        context
            .invoke_service_stream(
                bmux_server::ServiceRoute {
                    capability: request.capability,
                    kind,
                    interface_id: request.interface,
                    operation: request.operation,
                },
                request.payload,
                events,
            )
            .await
            .map_err(|error| protocol(format!("streaming dispatch failed: {error:#}")))
    }
}

/// Route a raw kernel request. Bridge requests never carry plugin
/// attribution: plugin identity comes only from admitted invocation scopes on
/// the selected dispatch paths.
pub(super) fn call_host_kernel_bridge_payload(payload: &[u8]) -> Result<Vec<u8>> {
    if let Some(sender) = INVOKING_TRANSPORT.with(|slot| slot.borrow().clone()) {
        let request = bmux_ipc::decode(payload).context("invalid invoking transport request")?;
        let (response, receiver) = switchy_thread::sync::mpsc::sync_channel(1);
        sender
            .blocking_send(InvokingTransportRequest { request, response })
            .map_err(|_| bmux_error::err!("invoking transport closed"))?;
        let response = receiver
            .recv()
            .context("invoking transport response closed")??;
        return bmux_ipc::encode(&response).context("invalid invoking transport response");
    }
    if let Some(context) = SERVICE_KERNEL_CONTEXT.with(|slot| slot.borrow().clone()) {
        if matches!(
            bmux_ipc::decode(payload),
            Ok(bmux_ipc::Request::CurrentStreamProvenance)
        ) {
            let response =
                bmux_ipc::Response::Ok(bmux_ipc::ResponsePayload::CurrentStreamProvenance {
                    provenance: context.current_stream_provenance(),
                });
            return bmux_ipc::encode(&response)
                .context("failed encoding kernel bridge response payload");
        }
        if let Ok(handle) = switchy_async::runtime::Handle::try_current() {
            if handle.runtime_flavor() == switchy_async::RuntimeFlavor::MultiThread {
                return super::nested_wait::block_on_in_place(&handle, async {
                    context.execute_raw(payload.to_vec()).await
                });
            }
            let payload = payload.to_vec();
            return switchy_thread::thread::spawn(move || {
                let runtime = switchy_async::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .context("failed creating retained bridge runtime")?;
                runtime.block_on(context.execute_raw(payload))
            })
            .join()
            .map_err(|_| bmux_error::err!("retained bridge worker panicked"))?;
        }
        let runtime = switchy_async::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("failed creating kernel bridge runtime")?;
        runtime.block_on(async { context.execute_raw(payload.to_vec()).await })
    } else if let Some(factory) = HOST_KERNEL_CLIENT_FACTORY.with(|slot| slot.borrow().clone()) {
        call_host_kernel_via_factory(&factory, payload)
    } else if let Some(connection) = HOST_KERNEL_CONNECTION.with(|slot| slot.borrow().clone()) {
        call_host_kernel_via_client(&connection, payload)
    } else if let Some(factory) = host_kernel_client_factory_fallback() {
        call_host_kernel_via_factory(&factory, payload)
    } else if let Some(connection) = host_kernel_connection_fallback() {
        call_host_kernel_via_client(&connection, payload)
    } else {
        bmux_error::bail!("no host kernel route is available")
    }
}

fn write_host_kernel_bridge_response(
    invocation_id: u64,
    encoded: Vec<u8>,
    output_ptr: *mut u8,
    output_capacity: usize,
    output_len: *mut usize,
) -> i32 {
    unsafe {
        *output_len = encoded.len();
    }
    if invocation_id != 0 && (output_ptr.is_null() || encoded.len() > output_capacity) {
        HOST_KERNEL_RESPONSE_REPLAY.with(|cache| {
            *cache.borrow_mut() = Some((invocation_id, encoded));
        });
        return 4;
    }
    if output_ptr.is_null() || encoded.len() > output_capacity {
        return 4;
    }
    if invocation_id != 0 {
        HOST_KERNEL_RESPONSE_REPLAY.with(|cache| {
            if cache.borrow().as_ref().map(|(id, _)| *id) == Some(invocation_id) {
                cache.borrow_mut().take();
            }
        });
    }
    unsafe {
        // simulation-safe: only read through
        std::ptr::copy_nonoverlapping(encoded.as_ptr(), output_ptr, encoded.len());
    }
    0
}

fn enter_retained_kernel_context(
    token: Option<switchy_uuid::Uuid>,
) -> std::result::Result<Option<ServiceKernelContextGuard>, ()> {
    // Resolve before replay as well: stale registrations must not obtain cached
    // output. Never consult thread-local/fallback state for a bound request.
    let retained = if let Some(token) = token {
        match retained_kernel_contexts().lock().ok().and_then(|contexts| {
            contexts
                .get(&token)
                .filter(|entry| !entry.cancellation.is_cancelled())
                .map(|entry| entry.context.clone())
        }) {
            Some(context) => Some(context),
            None => return Err(()),
        }
    } else {
        None
    };
    if let Some(context) = &retained
        && !matches!(
            context.current_stream_provenance(),
            bmux_ipc::StreamProvenance::Local
                | bmux_ipc::StreamProvenance::Admitted { .. }
                | bmux_ipc::StreamProvenance::HostInternal
        )
    {
        return Err(());
    }
    let scope = retained.map(enter_service_kernel_context);

    Ok(scope)
}

/// Kernel requests a plugin may never send through any kernel route: caller
/// identity assertions are constructed only by host code from admitted scope.
const fn plugin_forbidden_kernel_request(request: &bmux_ipc::Request) -> bool {
    matches!(request, bmux_ipc::Request::InvokeServiceAsPlugin { .. })
}

pub(super) unsafe extern "C" fn host_kernel_bridge(
    input_ptr: *const u8,
    input_len: usize,
    output_ptr: *mut u8,
    output_capacity: usize,
    output_len: *mut usize,
) -> i32 {
    if input_ptr.is_null() || output_len.is_null() {
        return 2;
    }

    let input = unsafe { std::slice::from_raw_parts(input_ptr, input_len) };
    let request: bmux_plugin_sdk::HostKernelBridgeRequest =
        match bmux_plugin_sdk::decode_service_message(input) {
            Ok(value) => value,
            Err(_) => return 3,
        };

    let Ok(_retained_scope) = enter_retained_kernel_context(request.context_token) else {
        return 2;
    };

    if let Some(encoded) = HOST_KERNEL_RESPONSE_REPLAY.with(|cache| {
        cache
            .borrow()
            .as_ref()
            .filter(|(id, _)| *id == request.invocation_id)
            .map(|(_, encoded)| encoded.clone())
    }) {
        return write_host_kernel_bridge_response(
            request.invocation_id,
            encoded,
            output_ptr,
            output_capacity,
            output_len,
        );
    }

    let payload = match bridge_response_payload(&request.payload) {
        Ok(payload) => payload,
        Err(status) => return status,
    };
    let response = bmux_plugin_sdk::HostKernelBridgeResponse { payload };
    let Ok(encoded) = bmux_plugin_sdk::encode_service_message(&response) else {
        return 5;
    };

    write_host_kernel_bridge_response(
        request.invocation_id,
        encoded,
        output_ptr,
        output_capacity,
        output_len,
    )
}

/// Execute one bridge payload and return the response payload, or the bridge
/// status to fail with.
fn bridge_response_payload(payload: &[u8]) -> std::result::Result<Vec<u8>, i32> {
    if let Ok(Some(command_request)) =
        bmux_plugin_sdk::decode_host_kernel_bridge_cli_command_payload(payload)
    {
        let response = match run_core_built_in_command(&command_request) {
            Ok(exit_code) => bmux_plugin_sdk::CoreCliCommandResponse::new(exit_code),
            Err(error) => bmux_plugin_sdk::CoreCliCommandResponse::failed(1, error.to_string()),
        };
        return bmux_plugin_sdk::encode_service_message(&response).map_err(|_| 5);
    }

    if let Ok(Some(command_request)) =
        bmux_plugin_sdk::decode_host_kernel_bridge_plugin_command_payload(payload)
    {
        let response = match run_plugin_bridge_command(&command_request) {
            Ok(exit_code) => PluginCliCommandResponse::new(exit_code),
            Err(error) => PluginCliCommandResponse::failed(1, error.to_string()),
        };
        return bmux_plugin_sdk::encode_service_message(&response).map_err(|_| 5);
    }

    if bmux_ipc::decode::<bmux_ipc::Request>(payload)
        .as_ref()
        .is_ok_and(plugin_forbidden_kernel_request)
    {
        return Err(2);
    }
    call_host_kernel_bridge_payload(payload).map_err(|_| 5)
}

fn run_selected_core_command(
    state: &super::plugin_runtime::RuntimeCommandState,
    request: &bmux_plugin_sdk::CoreCliCommandRequest,
) -> Result<i32> {
    if is_plugin_invoke_path(&request.command_path) {
        return super::plugin_invoke::run(state, &request.arguments);
    }
    let mut argv = vec!["bmux".to_string(), "--core-builtins-only".to_string()];
    argv.extend(request.command_path.clone());
    argv.extend(request.arguments.clone());
    let parsed = Cli::try_parse_from(argv).context("failed parsing selected core command")?;
    let connection_target = parsed.target;
    match parsed.command.context("selected core command missing")? {
        bmux_cli_schema::Command::Terminal {
            command:
                bmux_cli_schema::TerminalCommand::Doctor {
                    json,
                    trace,
                    trace_limit,
                    trace_family,
                    trace_pane,
                },
        } => super::terminal_doctor::run_terminal_doctor_selected(
            state,
            json,
            trace,
            trace_limit,
            trace_family,
            trace_pane,
        )
        .map(i32::from),
        bmux_cli_schema::Command::Keymap {
            command: bmux_cli_schema::KeymapCommand::Doctor { json },
        } => super::terminal_doctor::run_keymap_doctor_selected(json, state).map(i32::from),
        bmux_cli_schema::Command::Terminal {
            command: bmux_cli_schema::TerminalCommand::InstallTerminfo { yes, check },
        } => super::terminal_doctor::run_terminal_install_terminfo_selected(
            yes,
            check,
            &state.config,
        )
        .map(i32::from),
        bmux_cli_schema::Command::Logs {
            command: bmux_cli_schema::LogsCommand::Path { json },
        } => super::logs_cli::run_logs_path_selected(json, &state.paths).map(i32::from),
        bmux_cli_schema::Command::Logs {
            command: bmux_cli_schema::LogsCommand::Level { json },
        } => run_logs_level(json).map(i32::from),
        command @ bmux_cli_schema::Command::Attach { .. } => {
            super::attach_selected::run_selected_with_target(
                state,
                &command,
                connection_target.as_deref(),
            )
        }
        _ => bmux_error::bail!(
            "core command '{}' has no pinned runtime executor; ambient routing refused",
            request.command_path.join(" ")
        ),
    }
}

/// Host-private CLI bridge. Captures the already selected command state; this
/// is not a foundational kernel grant and never dispatches an IPC request.
pub(super) fn scoped_cli_executor() -> Result<bmux_plugin_sdk::PluginHostServices> {
    scoped_cli_executor_with_dispatch(None)
}

pub(super) fn scoped_cli_executor_with_dispatch(
    dispatch: Option<CommandDispatch>,
) -> Result<bmux_plugin_sdk::PluginHostServices> {
    let state = if let Some(dispatch) = &dispatch {
        dispatch
            .state
            .as_ref()
            .map(|state| (**state).clone())
            .ok_or_else(|| bmux_error::err!("selected command snapshot missing"))?
    } else {
        super::plugin_runtime::selected_command_state()?
    };
    Ok(bmux_plugin_sdk::PluginHostServices::new(move |request| {
        let protocol = |error: bmux_error::Error| bmux_plugin_sdk::PluginError::ServiceProtocol {
            details: format!("selected CLI bridge failed: {error:#}"),
        };
        if request.capability != CORE_CLI_COMMAND_CAPABILITY
            || request.kind != ServiceKind::Command
            || request.interface != CORE_CLI_COMMAND_INTERFACE_V1
        {
            return Err(bmux_plugin_sdk::PluginError::UnsupportedHostOperation {
                operation: "builtin_cli",
            });
        }
        match request.operation {
            bmux_plugin_sdk::CORE_CLI_COMMAND_RUN_PATH_OPERATION_V1 => {
                let command: bmux_plugin_sdk::CoreCliCommandRequest =
                    decode_service_message(request.payload)?;
                if command.protocol_version != bmux_plugin_sdk::CORE_CLI_BRIDGE_PROTOCOL_V1 {
                    return Err(bmux_plugin_sdk::PluginError::ServiceProtocol {
                        details: "unsupported selected core CLI protocol version".into(),
                    });
                }
                let response = match run_selected_core_command(&state, &command) {
                    Ok(status) => bmux_plugin_sdk::CoreCliCommandResponse::new(status),
                    Err(error) => {
                        bmux_plugin_sdk::CoreCliCommandResponse::failed(1, format!("{error:#}"))
                    }
                };
                encode_service_message(&response)
            }
            CORE_CLI_COMMAND_RUN_PLUGIN_OPERATION_V1 => {
                let command: PluginCliCommandRequest = decode_service_message(request.payload)?;
                if command.protocol_version != bmux_plugin_sdk::CORE_CLI_BRIDGE_PROTOCOL_V1 {
                    return Err(bmux_plugin_sdk::PluginError::ServiceProtocol {
                        details: "unsupported selected plugin CLI protocol version".into(),
                    });
                }
                let execution = dispatch
                    .as_ref()
                    .map_or_else(
                        || run_plugin_bridge_command_execution_with_state(&state, &command, None),
                        |dispatch| {
                            super::plugin_runtime::run_plugin_command_with_selected_dispatch(
                                &state,
                                &command,
                                dispatch.clone(),
                            )
                        },
                    )
                    .map_err(protocol)?;
                let response = if execution.status == 0 {
                    PluginCliCommandResponse::new(execution.status)
                } else {
                    PluginCliCommandResponse::failed(
                        execution.status,
                        execution.outcome.error_message.unwrap_or_else(|| {
                            format!(
                                "selected plugin command exited with status {}",
                                execution.status
                            )
                        }),
                    )
                };
                encode_service_message(&response)
            }
            _ => Err(bmux_plugin_sdk::PluginError::UnsupportedHostOperation {
                operation: "builtin_cli",
            }),
        }
    }))
}

fn run_core_built_in_command(request: &bmux_plugin_sdk::CoreCliCommandRequest) -> Result<i32> {
    if let Some(result) = run_core_built_in_command_fast_path(request)? {
        return Ok(result);
    }

    let mut argv = Vec::with_capacity(2 + request.command_path.len() + request.arguments.len());
    argv.push("bmux".to_string());
    argv.push("--core-builtins-only".to_string());
    argv.extend(request.command_path.clone());
    argv.extend(request.arguments.clone());

    let cli = Cli::try_parse_from(argv).context("failed parsing core built-in command")?;
    let command = cli.command.ok_or_else(|| {
        bmux_error::err!("core built-in command path did not resolve to a command")
    })?;

    if let Ok(handle) = switchy_async::runtime::Handle::try_current() {
        super::nested_wait::block_on_in_place(&handle, async {
            Box::pin(dispatch_built_in_command(
                &command,
                ConnectionContext::new(cli.target.as_deref()),
                None,
            ))
            .await
        })
        .map(i32::from)
    } else {
        let runtime = switchy_async::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("failed creating runtime for core built-in command")?;
        runtime
            .block_on(async {
                Box::pin(dispatch_built_in_command(
                    &command,
                    ConnectionContext::new(cli.target.as_deref()),
                    None,
                ))
                .await
            })
            .map(i32::from)
    }
}

fn run_plugin_bridge_command(request: &PluginCliCommandRequest) -> Result<i32> {
    let execution = run_plugin_bridge_command_execution(request, None)?;
    Ok(execution.status)
}

fn run_plugin_bridge_command_execution(
    request: &PluginCliCommandRequest,
    caller_client_id: Option<switchy_uuid::Uuid>,
) -> Result<super::plugin_runtime::PluginCommandExecution> {
    run_plugin_keybinding_command(
        request.plugin_id.as_str(),
        request.command_name.as_str(),
        &request.arguments,
        None,
        caller_client_id,
    )
}

fn run_plugin_bridge_command_execution_with_state(
    state: &super::plugin_runtime::RuntimeCommandState,
    request: &PluginCliCommandRequest,
    caller_client_id: Option<switchy_uuid::Uuid>,
) -> Result<super::plugin_runtime::PluginCommandExecution> {
    run_plugin_keybinding_command_with_state(
        state,
        request.plugin_id.as_str(),
        request.command_name.as_str(),
        &request.arguments,
        None,
        caller_client_id,
    )
}

fn run_core_built_in_command_fast_path(
    request: &bmux_plugin_sdk::CoreCliCommandRequest,
) -> Result<Option<i32>> {
    let path = request.command_path.as_slice();
    if is_plugin_invoke_path(path) {
        let state = super::plugin_runtime::selected_command_state()?;
        return super::plugin_invoke::run(&state, &request.arguments).map(Some);
    }
    match path {
        [logs, path] if logs == "logs" && path == "path" => {
            let as_json = parse_json_only_flag(&request.arguments)?;
            return run_sync_built_in(|| run_logs_path(as_json)).map(Some);
        }
        [logs, level] if logs == "logs" && level == "level" => {
            let as_json = parse_json_only_flag(&request.arguments)?;
            return run_sync_built_in(|| run_logs_level(as_json)).map(Some);
        }
        [keymap, doctor] if keymap == "keymap" && doctor == "doctor" => {
            let as_json = parse_json_only_flag(&request.arguments)?;
            return run_sync_built_in(|| run_keymap_doctor(as_json)).map(Some);
        }
        [terminal, install_terminfo]
            if terminal == "terminal" && install_terminfo == "install-terminfo" =>
        {
            let (yes, check_only) = parse_install_terminfo_flags(&request.arguments)?;
            return run_sync_built_in(|| run_terminal_install_terminfo(yes, check_only)).map(Some);
        }
        _ => {}
    }
    Ok(None)
}

fn parse_json_only_flag(arguments: &[String]) -> Result<bool> {
    match arguments {
        [] => Ok(false),
        [flag] if flag == "--json" => Ok(true),
        _ => bmux_error::bail!("unsupported arguments for bridged core command"),
    }
}

fn parse_install_terminfo_flags(arguments: &[String]) -> Result<(bool, bool)> {
    let mut yes = false;
    let mut check_only = false;
    for flag in arguments {
        match flag.as_str() {
            "--yes" => yes = true,
            "--check" => check_only = true,
            _ => bmux_error::bail!("unsupported arguments for bridged core command"),
        }
    }
    Ok((yes, check_only))
}

/// `plugin invoke`, which `bmux.plugin_cli` declares and runs here: it needs
/// the host's registry (every plugin's manifest) and the server connection.
fn is_plugin_invoke_path(path: &[String]) -> bool {
    matches!(path, [plugin, invoke] if plugin == "plugin" && invoke == "invoke")
}

fn run_sync_built_in<F>(f: F) -> Result<i32>
where
    F: FnOnce() -> Result<u8>,
{
    f().map(i32::from)
}

pub(super) fn core_provided_capabilities() -> Vec<HostScope> {
    [
        "bmux.commands",
        "bmux.config.read",
        "bmux.events.subscribe",
        "bmux.key_actions",
        "bmux.storage",
        "bmux.logs.write",
        "bmux.plugins.read",
        "bmux.plugins.manage",
        "bmux.events.manage",
        "bmux.clients.read",
        "bmux.contexts.read",
        "bmux.contexts.write",
        "bmux.sessions.read",
        "bmux.sessions.write",
        "bmux.panes.read",
        "bmux.panes.write",
        "bmux.follow.read",
        "bmux.follow.write",
        "bmux.persistence.read",
        "bmux.persistence.write",
        "bmux.attach.overlay",
        "bmux.terminal.observe",
        "bmux.terminal.input_intercept",
        "bmux.terminal.output_intercept",
    ]
    .into_iter()
    .map(|scope| HostScope::new(scope).expect("supported plugin host scope should parse"))
    .collect()
}

pub(super) fn core_service_descriptors() -> Vec<RegisteredService> {
    use bmux_plugin_sdk::host_points::{
        host_events_commands, host_plugin_problems, host_plugin_settings, host_plugins_commands,
        host_plugins_state,
    };
    vec![
        RegisteredService {
            capability: HostScope::new("bmux.events.manage").expect("capability should parse"),
            kind: ServiceKind::Command,
            interface_id: host_events_commands::INTERFACE_ID_STR.to_string(),
            provider: bmux_plugin_sdk::ProviderId::Host,
        },
        RegisteredService {
            capability: HostScope::new("bmux.plugins.read").expect("capability should parse"),
            kind: ServiceKind::Query,
            interface_id: host_plugins_state::INTERFACE_ID_STR.to_string(),
            provider: bmux_plugin_sdk::ProviderId::Host,
        },
        RegisteredService {
            capability: HostScope::new("bmux.plugins.read").expect("capability should parse"),
            kind: ServiceKind::Query,
            interface_id: host_plugin_problems::INTERFACE_ID_STR.to_string(),
            provider: bmux_plugin_sdk::ProviderId::Host,
        },
        RegisteredService {
            capability: HostScope::new("bmux.plugins.read").expect("capability should parse"),
            kind: ServiceKind::Query,
            interface_id: host_plugin_settings::INTERFACE_ID_STR.to_string(),
            provider: bmux_plugin_sdk::ProviderId::Host,
        },
        RegisteredService {
            capability: HostScope::new("bmux.plugins.manage").expect("capability should parse"),
            kind: ServiceKind::Command,
            interface_id: host_plugins_commands::INTERFACE_ID_STR.to_string(),
            provider: bmux_plugin_sdk::ProviderId::Host,
        },
        RegisteredService {
            capability: HostScope::new("bmux.config.read").expect("capability should parse"),
            kind: ServiceKind::Query,
            interface_id: "config-query/v1".to_string(),
            provider: bmux_plugin_sdk::ProviderId::Host,
        },
        RegisteredService {
            capability: HostScope::new("bmux.storage").expect("capability should parse"),
            kind: ServiceKind::Query,
            interface_id: "storage-query/v1".to_string(),
            provider: bmux_plugin_sdk::ProviderId::Host,
        },
        RegisteredService {
            capability: HostScope::new("bmux.storage").expect("capability should parse"),
            kind: ServiceKind::Command,
            interface_id: "storage-command/v1".to_string(),
            provider: bmux_plugin_sdk::ProviderId::Host,
        },
        RegisteredService {
            capability: HostScope::new("bmux.storage").expect("capability should parse"),
            kind: ServiceKind::Query,
            interface_id: "volatile-state-query/v1".to_string(),
            provider: bmux_plugin_sdk::ProviderId::Host,
        },
        RegisteredService {
            capability: HostScope::new("bmux.storage").expect("capability should parse"),
            kind: ServiceKind::Command,
            interface_id: "volatile-state-command/v1".to_string(),
            provider: bmux_plugin_sdk::ProviderId::Host,
        },
        RegisteredService {
            capability: HostScope::new("bmux.logs.write").expect("capability should parse"),
            kind: ServiceKind::Command,
            interface_id: "logging-command/v1".to_string(),
            provider: bmux_plugin_sdk::ProviderId::Host,
        },
        RegisteredService {
            capability: HostScope::new(CORE_CLI_COMMAND_CAPABILITY)
                .expect("capability should parse"),
            kind: ServiceKind::Command,
            interface_id: CORE_CLI_COMMAND_INTERFACE_V1.to_string(),
            provider: bmux_plugin_sdk::ProviderId::Host,
        },
    ]
}

pub(super) fn available_capability_providers(
    config: &BmuxConfig,
    registry: &PluginRegistry,
) -> Result<std::collections::BTreeMap<HostScope, bmux_plugin::CapabilityProvider>> {
    let enabled_plugins = effective_enabled_plugins(config, registry);
    registry
        .capability_providers_for(&enabled_plugins, &core_provided_capabilities())
        .context("failed resolving capability providers")
}

pub(super) fn available_service_descriptors(
    config: &BmuxConfig,
    registry: &PluginRegistry,
) -> Result<Vec<RegisteredService>> {
    let enabled_plugins = effective_enabled_plugins(config, registry);
    let mut services = core_service_descriptors();
    services.extend(
        registry
            .service_providers_for(&enabled_plugins)
            .context("failed resolving service providers")?
            .into_values()
            .map(|provider| provider.service),
    );
    Ok(services)
}

pub(super) const fn invoke_kind_from_service_kind(kind: ServiceKind) -> Option<InvokeServiceKind> {
    match kind {
        ServiceKind::Query => Some(InvokeServiceKind::Query),
        ServiceKind::Command => Some(InvokeServiceKind::Command),
        ServiceKind::Event => None,
    }
}

/// What a host tells every plugin it runs: the services, capabilities and
/// settings its set of plugins amounts to, and the registry commands resolve
/// against. Rebuilt whenever that set changes.
pub(super) struct HostFacts {
    pub command_state: super::plugin_runtime::RuntimeCommandState,
    /// The plugins this host runs (or would, for its own configuration).
    pub enabled_plugins: Arc<[String]>,
    host: bmux_plugin_sdk::HostMetadata,
    services: Arc<[RegisteredService]>,
    capability_names: Arc<[String]>,
    plugin_search_roots: Arc<[String]>,
    connection: bmux_plugin_sdk::HostConnectionInfo,
    plugin_settings_map: Arc<BTreeMap<String, bmux_toml::Value>>,
}

impl HostFacts {
    pub fn new(
        config: &BmuxConfig,
        paths: &ConfigPaths,
        registry: &PluginRegistry,
        runtime_owner: Option<&crate::runtime_owner::RuntimeOwner>,
    ) -> Result<Self> {
        Ok(Self {
            command_state: compose_runtime_command_state(
                config.clone(),
                paths.clone(),
                Arc::new(registry.clone()),
                runtime_owner,
            )?,
            enabled_plugins: super::plugin_runtime::backend_enabled_plugins(config, registry)?
                .into(),
            host: plugin_host_metadata(),
            services: available_service_descriptors(config, registry)?.into(),
            capability_names: available_capability_providers(config, registry)?
                .keys()
                .map(ToString::to_string)
                .collect(),
            plugin_search_roots: resolve_plugin_search_paths(config, paths)
                .into_iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect(),
            connection: super::plugin_runtime::host_connection_info(paths),
            plugin_settings_map: Arc::new(config.plugin_settings_map()),
        })
    }

    /// The services these plugins and the host serve.
    pub fn services(&self) -> Arc<[RegisteredService]> {
        Arc::clone(&self.services)
    }
}

/// Serve the core CLI bridge: run one plugin command on this host.
pub(super) fn register_plugin_command_bridge(
    server: &BmuxServer,
    live_plugins: &super::plugin_runtime::LivePlugins,
    facts: &super::plugin_runtime::LiveFacts,
) -> Result<()> {
    let command_instances = live_plugins.clone();
    let facts = facts.clone();
    server.register_checked_service_handler_with_metadata(
        CORE_CLI_COMMAND_CAPABILITY,
        InvokeServiceKind::Command,
        CORE_CLI_COMMAND_INTERFACE_V1,
        CORE_CLI_COMMAND_RUN_PLUGIN_OPERATION_V1,
        move |_route, invoke_context, payload| {
            let facts = facts.get();
            let command_instances = command_instances.snapshot();
            async move {
                let checked = bmux_plugin_sdk::service_contract::is_checked(&payload);
                let payload = if checked {
                    bmux_plugin_sdk::service_contract::decode_for(
                        CORE_CLI_COMMAND_INTERFACE_V1,
                        bmux_plugin_sdk::cli_bridge::cli_command::SERVICE_CONTRACT,
                        &payload,
                    )?
                } else {
                    &payload
                };
                let request: PluginCliCommandRequest = decode_service_message(payload)?;
                if request.protocol_version != bmux_plugin_sdk::CORE_CLI_BRIDGE_PROTOCOL_V1 {
                    return Err(bmux_plugin_sdk::PluginError::ServiceProtocol {
                        details: "unsupported CLI argv protocol version".into(),
                    }
                    .into());
                }
                // The server authenticated this invocation; the command's host
                // services dispatch through exactly this context rather than
                // a cached lifecycle authority or ambient kernel context.
                //
                // The command is observed synchronously, so it runs on the
                // bounded host callback executor (as provider calls do), never
                // on this runtime worker: a blocked worker cannot run the work
                // the command waits for, such as the host tasks a dynamic
                // plugin's host calls spawn from it.
                let authority = AuthenticatedServiceInvocation::new(invoke_context.clone());
                let client = invoke_context.client_id().0;
                let execution = AuthenticatedServiceInvocation::dispatch_host_callback(
                    switchy_async::runtime::Handle::current(),
                    move || {
                        let _kernel_context_guard = enter_service_kernel_context(invoke_context);
                        let _host_kernel_connection_guard =
                            enter_host_kernel_connection(facts.connection.clone());
                        Ok(
                            super::plugin_runtime::run_plugin_command_with_service_authority(
                                &facts.command_state,
                                &request,
                                Some(client),
                                authority,
                                &command_instances,
                            ),
                        )
                    },
                )
                .await??;
                let response = if execution.status == 0 {
                    PluginCliCommandResponse::new(execution.status)
                } else {
                    PluginCliCommandResponse::failed(
                        execution.status,
                        execution.outcome.error_message.clone().unwrap_or_else(|| {
                            format!("plugin exited with status {}", execution.status)
                        }),
                    )
                };
                let payload = encode_service_message(&response)?;
                let payload = if checked {
                    bmux_plugin_sdk::service_contract::encode_response(&payload)
                } else {
                    payload
                };
                Ok(bmux_server::ServiceInvokeOutput {
                    payload,
                    metadata: execution.outcome.metadata,
                })
            }
        },
    )?;

    Ok(())
}

/// Serve `host-plugins`: which plugins run, and changes to them.
pub(super) fn register_plugin_changes(
    server: &BmuxServer,
    live_plugins: &super::plugin_runtime::LivePlugins,
    changes: &super::plugin_runtime::PluginChanges,
    problems: super::plugin_runtime::PluginProblems,
    refusals: super::plugin_runtime::SettingsRefusals,
) -> Result<()> {
    use bmux_plugin_sdk::host_points::{
        host_plugin_problems, host_plugin_settings, host_plugins_commands, host_plugins_state,
    };

    let running = live_plugins.clone();
    register_host_service(
        server,
        "bmux.plugins.read",
        InvokeServiceKind::Query,
        host_plugins_state::INTERFACE_ID_STR,
        host_plugins_state::OP_RUNNING.as_str(),
        host_plugins_state::SERVICE_CONTRACT,
        move |_context, ()| {
            let running = super::plugin_runtime::running_plugins(&running.snapshot());
            async move { Ok(running) }
        },
    )?;
    register_host_service(
        server,
        "bmux.plugins.read",
        InvokeServiceKind::Query,
        host_plugin_problems::INTERFACE_ID_STR,
        host_plugin_problems::OP_PROBLEMS.as_str(),
        host_plugin_problems::SERVICE_CONTRACT,
        move |_context, ()| {
            let problems = problems.list();
            async move { Ok(problems) }
        },
    )?;
    register_host_service(
        server,
        "bmux.plugins.read",
        InvokeServiceKind::Query,
        host_plugin_settings::INTERFACE_ID_STR,
        host_plugin_settings::OP_REFUSED.as_str(),
        host_plugin_settings::SERVICE_CONTRACT,
        move |_context, ()| {
            let refused = refusals.list();
            async move { Ok(refused) }
        },
    )?;
    let (live, changes) = (live_plugins.clone(), changes.clone());
    register_host_service(
        server,
        "bmux.plugins.manage",
        InvokeServiceKind::Command,
        host_plugins_commands::INTERFACE_ID_STR,
        host_plugins_commands::OP_SYNC.as_str(),
        host_plugins_commands::SERVICE_CONTRACT,
        move |context: ServiceInvokeContext,
              request: host_plugins_commands::client::SyncRequest| {
            // The owner's own clients may ask, and so may what the host
            // program was built with. An installed plugin may not change
            // which plugins run.
            let allowed = !asked_by_installed_plugin(&context, &live);
            let changes = changes.clone();
            async move {
                bmux_error::ensure!(
                    allowed,
                    "an installed plugin may not change which plugins run"
                );
                changes.sync(request.plugin_id, request.reload).await
            }
        },
    )
}

/// Whether a plugin asks that the host program was not built with. Its server
/// does not run one it does not know.
fn asked_by_installed_plugin(
    context: &ServiceInvokeContext,
    live: &super::plugin_runtime::LivePlugins,
) -> bool {
    context.caller_plugin_id().is_some_and(|caller| {
        live.get(caller)
            .is_none_or(|plugin| !plugin.registered.bundled_static)
    })
}

/// Serve `host-events`: what a plugin has the host tell the others.
pub(super) fn register_host_events(
    server: &BmuxServer,
    live_plugins: &super::plugin_runtime::LivePlugins,
    replaced: &super::plugin_runtime::StateReplaced,
) -> Result<()> {
    use bmux_plugin_sdk::host_points::host_events_commands;

    let (live, replaced) = (live_plugins.clone(), replaced.clone());
    register_host_service(
        server,
        "bmux.events.manage",
        InvokeServiceKind::Command,
        host_events_commands::INTERFACE_ID_STR,
        host_events_commands::OP_STATE_REPLACED.as_str(),
        host_events_commands::SERVICE_CONTRACT,
        move |context: ServiceInvokeContext, ()| {
            // It makes every plugin work, so the same may ask as for a change
            // of which run.
            let allowed = !asked_by_installed_plugin(&context, &live);
            if allowed {
                replaced.tell();
            }
            async move {
                bmux_error::ensure!(
                    allowed,
                    "an installed plugin may not tell the others to read again"
                );
                Ok(())
            }
        },
    )
}

/// Serve one operation the host itself answers, in the checked or the plain
/// form of the BPDL boundary.
fn register_host_service<Q, R, F, Fut>(
    server: &BmuxServer,
    capability: &str,
    kind: InvokeServiceKind,
    interface: &'static str,
    operation: &str,
    contract: &'static [u8],
    serve: F,
) -> Result<()>
where
    Q: serde::de::DeserializeOwned,
    R: serde::Serialize,
    F: Fn(ServiceInvokeContext, Q) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<R>> + Send + 'static,
{
    server.register_checked_service_handler_with_metadata(
        capability,
        kind,
        interface,
        operation,
        move |_route, context, payload| {
            let checked = bmux_plugin_sdk::service_contract::is_checked(&payload);
            let work = if checked {
                bmux_plugin_sdk::service_contract::decode_for(interface, contract, &payload)
                    .and_then(decode_service_message)
            } else {
                decode_service_message(&payload)
            }
            .map(|request| serve(context, request));
            async move {
                let payload = encode_service_message(&work?.await?)?;
                Ok(bmux_server::ServiceInvokeOutput {
                    payload: if checked {
                        bmux_plugin_sdk::service_contract::encode_response(&payload)
                    } else {
                        payload
                    },
                    metadata: BTreeMap::new(),
                })
            }
        },
    )
}

/// Route `plugin`'s services to whichever instance of it runs, and declare
/// which of its services and commands an admitted (remote) stream may reach.
/// Undeclared ones stay local.
pub(super) fn register_plugin_routes(
    server: &BmuxServer,
    plugin: &bmux_plugin::PluginDeclaration,
    live_plugins: &super::plugin_runtime::LivePlugins,
    facts: &super::plugin_runtime::LiveFacts,
) -> Result<()> {
    for command in &plugin.commands {
        if let Some(access) = command.access {
            server.declare_command_access(plugin.id.as_str(), &command.name, access)?;
        }
    }
    for service in &plugin.services {
        let Some(invoke_kind) = invoke_kind_from_service_kind(service.kind) else {
            continue;
        };
        server.declare_service_access(service)?;
        // Services run on the instance the host activated, never a second
        // factory invocation whose state differs from activation and
        // registrations. Each call resolves it, so a route serves whichever
        // instance is current.
        let provider = ProviderRoute(Arc::new(ProviderRouteData {
            live: live_plugins.clone(),
            facts: facts.clone(),
            plugin_id: plugin.id.as_str().to_string(),
        }));
        let streaming = provider.clone();

        server.register_checked_service_handler_with_metadata(
            service.capability.as_str().to_string(),
            invoke_kind,
            service.interface_id.clone(),
            "*",
            move |route, invoke_context, payload| {
                let provider = provider.clone();
                async move {
                    let started_at = switchy_time::instant_now();
                    let authority = AuthenticatedServiceInvocation::new(invoke_context.clone());
                    let instance = provider.instance()?;
                    let (service_context, _retained) =
                        provider.context(&instance, route, &invoke_context, payload)?;
                    let response = instance.invoke_service(service_context, authority).await?;
                    let elapsed_us = switchy_time::instant_now()
                        .saturating_duration_since(started_at)
                        .as_micros();
                    switchy_log::trace!(
                        target: "bmux_cli::plugin_service",
                        plugin_id = provider.0.plugin_id.as_str(),
                        elapsed_us,
                        "plugin service handler dispatched"
                    );
                    provider_output(response)
                }
            },
        )?;
        // Request-scoped streaming operations of the same interface: event
        // frames reach the caller's sink in order before the terminal response.
        server.register_checked_service_stream_handler(
            service.capability.as_str().to_string(),
            invoke_kind,
            service.interface_id.clone(),
            "*",
            move |route, invoke_context, payload, events| {
                let provider = streaming.clone();
                async move {
                    let authority = AuthenticatedServiceInvocation::new(invoke_context.clone());
                    let instance = provider.instance()?;
                    let (service_context, _retained) =
                        provider.context(&instance, route, &invoke_context, payload)?;
                    let response = instance
                        .invoke_service_streaming(service_context, authority, events)
                        .await?;
                    provider_output(response)
                }
            },
        )?;
    }

    Ok(())
}

/// Remove what [`register_plugin_routes`] registered for `plugin`.
pub(super) fn unregister_plugin_routes(
    server: &BmuxServer,
    plugin: &bmux_plugin::PluginDeclaration,
) -> Result<()> {
    server.withdraw_command_access(plugin.id.as_str())?;
    for service in &plugin.services {
        server.unregister_service(service)?;
    }
    Ok(())
}

/// Where a provider's routes find its instance and the host's facts, shared
/// behind an [`Arc`] so each dispatch clones a pointer.
struct ProviderRouteData {
    live: super::plugin_runtime::LivePlugins,
    facts: super::plugin_runtime::LiveFacts,
    plugin_id: String,
}

/// One provider plugin's server routes: where its current instance is found
/// and what its service contexts are built from.
#[derive(Clone)]
struct ProviderRoute(Arc<ProviderRouteData>);

impl ProviderRoute {
    /// The provider's current instance. Refused before anything is dispatched
    /// when the host no longer runs the plugin.
    fn instance(&self) -> Result<super::plugin_runtime::LivePlugin> {
        self.0.live.get(&self.0.plugin_id).ok_or_else(|| {
            bmux_plugin_sdk::PluginError::RejectedBeforeDispatch {
                details: format!("plugin '{}' is not running", self.0.plugin_id),
            }
            .into()
        })
    }

    /// The provider's context for one invocation, with the optional kernel
    /// context it retains for the call's duration (only process-packaged
    /// plugins use the serialized `HostKernelBridge`; scoped plugins clear it
    /// immediately and use direct `AuthenticatedServiceInvocation` authority).
    fn context(
        &self,
        instance: &super::plugin_runtime::ProductionPlugin,
        route: bmux_server::ServiceRoute,
        invoke_context: &ServiceInvokeContext,
        payload: Vec<u8>,
    ) -> Result<(
        bmux_plugin_sdk::NativeServiceContext,
        Option<RetainedKernelContext>,
    )> {
        let data = &self.0;
        let facts = data.facts.get();
        // The provider sees how long its caller still waits, so its own waits
        // can end then instead of outlasting the reply nobody reads.
        // Check deadline before constructing context allocations.
        let remaining = invoke_context
            .request_deadline()
            .map(|deadline| deadline.saturating_duration_since(switchy_time::instant_now()));
        if remaining.is_some_and(|remaining| remaining.is_zero()) {
            return Err(bmux_plugin_sdk::PluginError::HostTimeout {
                details: format!(
                    "client deadline passed before {} could start",
                    data.plugin_id.as_str()
                ),
            }
            .into());
        }
        // The caller is the plugin the server authenticated for this
        // invocation, or the host itself. Never decoded from the payload.
        let caller_plugin_id = invoke_context
            .caller_plugin_id()
            .unwrap_or(HOST_CALLER_PLUGIN_ID)
            .to_string();
        let mut service_context = bmux_plugin_sdk::NativeServiceContext {
            host_service_port: None,
            plugin_id: data.plugin_id.clone(),
            request: ServiceRequest {
                caller_plugin_id,
                service: RegisteredService {
                    capability: HostScope::new(route.capability.as_str())?,
                    kind: match route.kind {
                        InvokeServiceKind::Query => ServiceKind::Query,
                        InvokeServiceKind::Command => ServiceKind::Command,
                    },
                    interface_id: route.interface_id,
                    provider: bmux_plugin_sdk::ProviderId::Plugin(data.plugin_id.clone()),
                },
                operation: route.operation,
                payload,
            },
            required_capabilities: Arc::clone(&instance.required_capabilities),
            provided_capabilities: Arc::clone(&instance.provided_capabilities),
            services: Arc::clone(&facts.services),
            available_capabilities: Arc::clone(&facts.capability_names),
            enabled_plugins: Arc::clone(&facts.enabled_plugins),
            plugin_search_roots: Arc::clone(&facts.plugin_search_roots),
            host: facts.host.clone(),
            connection: facts.connection.clone(),
            settings: facts.plugin_settings_map.get(&data.plugin_id).cloned(),
            plugin_settings_map: Arc::clone(&facts.plugin_settings_map),
            // A host-issued context acts for no connected client; providers
            // must not mistake its synthetic id for one.
            caller_client_id: invoke_context.connected_client_id().map(|client| client.0),
            cancellation: bmux_plugin_sdk::CancellationToken::default()
                .with_remaining(remaining)
                .with_reply_expected(invoke_context.reply_expected()),
            host_kernel_bridge: None,
        };
        if instance.is_scoped() {
            return Ok((service_context, None));
        }
        let retained = RetainedKernelContext::register(invoke_context.clone())?;
        service_context.cancellation = retained
            .cancellation()
            .with_remaining(remaining)
            .with_reply_expected(invoke_context.reply_expected());
        service_context.host_kernel_bridge = Some(retained.bridge());
        Ok((service_context, Some(retained)))
    }
}

/// A provider's response as the server's service output.
fn provider_output(
    response: bmux_plugin_sdk::ServiceResponse,
) -> Result<bmux_server::ServiceInvokeOutput> {
    if let Some(error) = response.error {
        if error.is_deadline_exceeded() {
            // The work may still finish; the client hears a timeout.
            return Err(bmux_plugin_sdk::PluginError::HostTimeout {
                details: error.message,
            }
            .into());
        }
        return Err(bmux_error::Error::msg(error.message));
    }
    Ok(bmux_server::ServiceInvokeOutput {
        payload: response.payload,
        metadata: BTreeMap::new(),
    })
}

pub(super) fn service_descriptors_from_declarations<'a>(
    declarations: impl IntoIterator<Item = &'a bmux_plugin::PluginDeclaration>,
) -> Vec<RegisteredService> {
    let mut services = core_service_descriptors();
    services.extend(declarations.into_iter().flat_map(|declaration| {
        declaration
            .services
            .iter()
            .map(move |service| RegisteredService {
                capability: service.capability.clone(),
                kind: service.kind,
                interface_id: service.interface_id.clone(),
                provider: bmux_plugin_sdk::ProviderId::Plugin(declaration.id.as_str().to_string()),
            })
    }));
    services
}

#[cfg(test)]
mod tests {
    use super::*;
    use switchy_thread::sync::{MutexGuard, OnceLock};

    fn selected_effect_scope() -> (
        bmux_plugin_runtime::InstanceScope,
        bmux_plugin_runtime::ActivationScope,
        bmux_plugin_runtime::InvocationScope,
    ) {
        let instance = bmux_plugin_runtime::InstanceScope::new(
            bmux_plugin_runtime::PluginRuntimeScopeId::new(),
        );
        let activation = instance
            .begin_activation(bmux_plugin_runtime::PluginConcurrencyConfig::Concurrent)
            .unwrap();
        activation.mark_active().unwrap();
        let invocation = activation.begin_invocation().unwrap();
        (instance, activation, invocation)
    }

    async fn retire_selected_effect_scope(
        instance: bmux_plugin_runtime::InstanceScope,
        activation: bmux_plugin_runtime::ActivationScope,
        invocation: bmux_plugin_runtime::InvocationScope,
    ) {
        invocation.drain().await.unwrap();
        invocation.finish().unwrap();
        activation.drain().await.unwrap();
        activation.finish().unwrap();
        instance.drain().await.unwrap();
        instance.finish().unwrap();
    }

    fn assert_effect_drain_pending(invocation: &bmux_plugin_runtime::InvocationScope) {
        let mut drain = std::pin::pin!(invocation.drain());
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(matches!(
            drain.as_mut().poll(&mut context),
            std::task::Poll::Pending
        ));
        // Dropping this drain observer must not drop accepted effect ownership.
    }

    #[switchy_async::test]
    async fn selected_effect_timeout_before_queue_start_retains_admission() {
        let (instance, activation, invocation) = selected_effect_scope();
        let admission = invocation.try_admit().unwrap();
        let calls = Arc::new(switchy_thread::sync::atomic::AtomicUsize::new(0));
        let called = calls.clone();
        let (response, observer) = switchy_thread::sync::mpsc::sync_channel(1);
        let (settled, settlement) = switchy_async::sync::oneshot::channel();
        let job = selected_effect_job(
            switchy_async::runtime::Handle::current(),
            Some(admission),
            async move {
                called.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                // The response observer may have disappeared; effect is not replayed.
                let _ = response.send(17);
                settled.send(()).unwrap();
            },
        );
        let (queue, queued) = switchy_thread::sync::mpsc::sync_channel(1);
        assert!(queue.try_send(job).is_ok());
        assert!(matches!(
            observer.recv_timeout(std::time::Duration::ZERO),
            Err(switchy_thread::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        drop(observer);
        assert_effect_drain_pending(&invocation);
        queued.recv().unwrap()();
        settlement.await.unwrap();
        retire_selected_effect_scope(instance, activation, invocation).await;
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[switchy_async::test]
    async fn selected_effect_observer_loss_and_cancellation_do_not_release_running_work() {
        let (instance, activation, invocation) = selected_effect_scope();
        let (started, start) = switchy_async::sync::oneshot::channel();
        let (release, released) = switchy_async::sync::oneshot::channel();
        let (response, observer) = switchy_thread::sync::mpsc::sync_channel(1);
        let calls = Arc::new(switchy_thread::sync::atomic::AtomicUsize::new(0));
        let called = calls.clone();
        let job = selected_effect_job(
            switchy_async::runtime::Handle::current(),
            Some(invocation.try_admit().unwrap()),
            async move {
                started.send(()).unwrap();
                released.await.unwrap();
                called.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = response.send(23);
            },
        );
        job();
        start.await.unwrap();
        drop(observer);
        invocation.close().unwrap();
        assert!(invocation.is_cancelled().unwrap());
        assert!(matches!(
            invocation.try_admit(),
            Err(bmux_plugin_runtime::ScopeError::Closed)
        ));
        assert_effect_drain_pending(&invocation);
        activation.close().unwrap();
        assert!(matches!(
            activation.finish(),
            Err(bmux_plugin_runtime::ScopeError::Outstanding(_))
        ));
        release.send(()).unwrap();
        retire_selected_effect_scope(instance, activation, invocation).await;
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[switchy_async::test]
    async fn selected_effect_closed_scope_rejects_before_queueing() {
        let (instance, activation, invocation) = selected_effect_scope();
        invocation.close().unwrap();
        let (queue, receiver) = switchy_thread::sync::mpsc::sync_channel::<SelectedRequestJob>(1);
        let admission = invocation.try_admit();
        assert!(matches!(
            admission,
            Err(bmux_plugin_runtime::ScopeError::Closed)
        ));
        // The production seam propagates this admission error before constructing
        // or submitting a job. Neither queue occupancy nor an effect is created.
        assert!(matches!(
            receiver.try_recv(),
            Err(switchy_thread::sync::mpsc::TryRecvError::Empty)
        ));
        drop(queue);
        retire_selected_effect_scope(instance, activation, invocation).await;
    }

    #[switchy_async::test]
    async fn selected_effect_success_preserves_the_single_actual_response() {
        let (instance, activation, invocation) = selected_effect_scope();
        let (response, observer) = switchy_async::sync::oneshot::channel();
        let calls = Arc::new(switchy_thread::sync::atomic::AtomicUsize::new(0));
        let called = calls.clone();
        let job = selected_effect_job(
            switchy_async::runtime::Handle::current(),
            Some(invocation.try_admit().unwrap()),
            async move {
                called.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                response.send(vec![3, 1, 4]).unwrap();
            },
        );
        job();
        assert_eq!(observer.await.unwrap(), vec![3, 1, 4]);
        retire_selected_effect_scope(instance, activation, invocation).await;
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[switchy_async::test]
    async fn selected_effect_queue_rejection_releases_only_unused_admission() {
        for disconnected in [false, true] {
            let (instance, activation, invocation) = selected_effect_scope();
            let (queue, receiver) =
                switchy_thread::sync::mpsc::sync_channel::<SelectedRequestJob>(1);
            if disconnected {
                drop(receiver);
            } else {
                assert!(queue.try_send(Box::new(|| {})).is_ok());
                // Keep this receiver alive through rejection below.
                let job = selected_effect_job(
                    switchy_async::runtime::Handle::current(),
                    Some(invocation.try_admit().unwrap()),
                    async { panic!("rejected effect ran") },
                );
                assert!(matches!(
                    queue.try_send(job),
                    Err(switchy_thread::sync::mpsc::TrySendError::Full(_))
                ));
                retire_selected_effect_scope(instance, activation, invocation).await;
                continue;
            }
            let job = selected_effect_job(
                switchy_async::runtime::Handle::current(),
                Some(invocation.try_admit().unwrap()),
                async { panic!("rejected effect ran") },
            );
            assert!(matches!(
                queue.try_send(job),
                Err(switchy_thread::sync::mpsc::TrySendError::Disconnected(_))
            ));
            retire_selected_effect_scope(instance, activation, invocation).await;
        }
    }

    #[switchy_async::test]
    async fn selected_availability_closed_and_cancelled_invocations_are_errors() {
        let server = BmuxServer::new(bmux_ipc::IpcEndpoint::unix_socket(
            std::env::temp_dir().join("bmux-selected-availability-unit.sock"),
        ));
        let authority = AuthenticatedServiceInvocation::new(server.host_service_context());
        let key = bmux_plugin_sdk::typed_dispatch::ServiceAvailabilityKey {
            capability: "example.read".into(),
            kind: ServiceKind::Query,
            interface_id: "example/v1".into(),
        };
        let (instance, activation, invocation) = selected_effect_scope();
        assert_eq!(
            authority
                .selected_service_availability(&invocation, &key)
                .unwrap(),
            bmux_plugin_sdk::typed_dispatch::SelectedServiceAvailability::Absent
        );
        authority.cancellation.cancel();
        assert!(
            authority
                .selected_service_availability(&invocation, &key)
                .is_err()
        );
        let authority = AuthenticatedServiceInvocation::new(server.host_service_context());
        invocation.close().unwrap();
        assert!(
            authority
                .selected_service_availability(&invocation, &key)
                .is_err()
        );
        retire_selected_effect_scope(instance, activation, invocation).await;
    }

    #[switchy_async::test]
    async fn command_local_dispatch_retains_delayed_effect_after_owner_cancellation() {
        let (instance, activation, invocation) = selected_effect_scope();
        let (dispatch, owner, mut requests) = CommandDispatch::channel();
        let scope = invocation.clone();
        let caller = switchy_async::task::spawn_blocking(move || {
            dispatch.invoke(
                &scope,
                None,
                &bmux_plugin_sdk::HostServiceRequest::new(
                    "example.write",
                    ServiceKind::Command,
                    "example/v1",
                    "mutate",
                    b"once",
                ),
            )
        });
        {
            let request = requests.recv().await.unwrap();
            assert!(!request.is_cancelled());
            assert!(
                matches!(&request.request, bmux_ipc::Request::InvokeService { payload, .. } if payload == b"once")
            );
            // The request is now owned by the actual connection dispatcher. Losing
            // its command observer may reject new input, never discard this effect.
            drop(owner);
            assert!(request.is_cancelled());
            assert_effect_drain_pending(&invocation);
            request.respond(Ok(bmux_ipc::Response::Ok(
                bmux_ipc::ResponsePayload::ServiceInvoked { payload: vec![9] },
            )));
        }
        assert_eq!(caller.await.unwrap().unwrap(), vec![9]);
        retire_selected_effect_scope(instance, activation, invocation).await;
    }

    #[switchy_async::test]
    async fn command_local_dispatch_predispatch_rejection_is_not_replayed_or_success() {
        let (instance, activation, invocation) = selected_effect_scope();
        let (dispatch, _owner, mut requests) = CommandDispatch::channel();
        let scope = invocation.clone();
        let caller = switchy_async::task::spawn_blocking(move || {
            dispatch.invoke(
                &scope,
                None,
                &bmux_plugin_sdk::HostServiceRequest::new(
                    "example.write",
                    ServiceKind::Command,
                    "example/v1",
                    "denied",
                    &[],
                ),
            )
        });
        {
            let request = requests.recv().await.unwrap();
            request.reject();
        }
        assert!(caller.await.unwrap().is_err());
        assert!(requests.try_recv().is_err());
        retire_selected_effect_scope(instance, activation, invocation).await;
    }

    #[switchy_async::test]
    async fn command_local_dispatch_unknown_transport_outcome_blocks_retirement() {
        let (instance, activation, invocation) = selected_effect_scope();
        let (dispatch, _owner, mut requests) = CommandDispatch::channel();
        let scope = invocation.clone();
        let caller = switchy_async::task::spawn_blocking(move || {
            dispatch.invoke(
                &scope,
                None,
                &bmux_plugin_sdk::HostServiceRequest::new(
                    "example.write",
                    ServiceKind::Command,
                    "example/v1",
                    "mutate",
                    &[],
                ),
            )
        });
        requests
            .recv()
            .await
            .unwrap()
            .respond(Err(bmux_error::err!("connection lost after dispatch")));
        assert!(caller.await.unwrap().is_err());
        assert!(matches!(
            invocation.drain().await,
            Err(bmux_plugin_runtime::ScopeError::Cleanup(_))
        ));
        assert!(matches!(
            invocation.finish(),
            Err(bmux_plugin_runtime::ScopeError::Cleanup(_))
        ));
        // Only this test knows the injected effect never ran; production cannot
        // infer this acknowledgement from a transport failure.
        invocation.resolve_cleanup().unwrap();
        retire_selected_effect_scope(instance, activation, invocation).await;
    }

    static HOST_KERNEL_FALLBACK_TEST_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

    fn host_kernel_fallback_test_guard() -> MutexGuard<'static, ()> {
        HOST_KERNEL_FALLBACK_TEST_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .expect("host kernel fallback test lock poisoned")
    }

    fn connection(label: &str) -> HostConnectionInfo {
        HostConnectionInfo {
            config_dir: format!("/{label}/config"),
            config_dir_candidates: vec![format!("/{label}/config")],
            runtime_dir: format!("/{label}/runtime"),
            data_dir: format!("/{label}/data"),
            state_dir: format!("/{label}/state"),
        }
    }

    fn invoke_test_bridge(
        bridge: Option<bmux_plugin_sdk::HostKernelBridge>,
        request: &bmux_ipc::Request,
    ) -> Result<bmux_ipc::ResponsePayload> {
        let bridge = bridge.unwrap();
        let mut envelope =
            bmux_plugin_sdk::HostKernelBridgeRequest::new(bmux_ipc::encode(request)?);
        envelope.context_token = bridge.token();
        let bytes = bmux_plugin_sdk::encode_service_message(&envelope)?;
        let mut output = vec![0; 65536];
        let mut len = 0;
        bmux_error::ensure!(
            // SAFETY: the bridge came from this process's host; the request buffer is
            // readable for its length, `output` is writable for `output.len()` bytes and
            // the length out-parameter is a live local, all valid for the call.
            unsafe {
                bridge.invoke(
                    bytes.as_ptr(),
                    bytes.len(),
                    output.as_mut_ptr(),
                    output.len(),
                    &raw mut len,
                )
            } == 0,
            "bridge denied"
        );
        let response: bmux_plugin_sdk::HostKernelBridgeResponse =
            bmux_plugin_sdk::decode_service_message(&output[..len])?;
        match bmux_ipc::decode(&response.payload)? {
            bmux_ipc::Response::Ok(payload) => Ok(payload),
            bmux_ipc::Response::Err(_) => bmux_error::bail!("request denied"),
        }
    }

    fn check_retained_worker_lifetime(context: &ServiceInvokeContext) -> Result<()> {
        let retained = RetainedKernelContext::register(context.clone())?;
        let bridge = retained.bridge();
        let token = bridge.token().unwrap();
        let cancellation = retained.cancellation();
        let encoded = bmux_plugin_sdk::encode_service_message(&bridge)?;
        let captured: bmux_plugin_sdk::HostKernelBridge =
            bmux_plugin_sdk::decode_service_message(&encoded)?;
        drop(retained);
        drop(bridge);
        let captured = switchy_thread::thread::spawn(move || {
            let response = invoke_test_bridge(
                Some(captured.clone()),
                &bmux_ipc::Request::CurrentStreamProvenance,
            )
            .unwrap();
            assert!(matches!(
                response,
                bmux_ipc::ResponsePayload::CurrentStreamProvenance {
                    provenance: bmux_ipc::StreamProvenance::Local
                }
            ));
            captured
        })
        .join()
        .unwrap();
        let _ = cancellation;
        retained_kernel_contexts()
            .lock()
            .unwrap()
            .get_mut(&token)
            .unwrap()
            .cancellation
            .cancel();
        assert!(invoke_test_bridge(Some(captured.clone()), &bmux_ipc::Request::Ping).is_err());
        drop(captured);
        assert!(
            !retained_kernel_contexts()
                .lock()
                .unwrap()
                .contains_key(&token)
        );

        Ok(())
    }

    fn private_scope_directory() -> switchy_fs::standard::temp_dir::TempDir {
        let directory = switchy_fs::standard::temp_dir::tempdir().unwrap();
        bmux_ipc::transport::prepare_private_directory(directory.path(), true).unwrap();
        directory
    }

    /// An endpoint of this system for a server that runs with its files in `directory`.
    fn endpoint_in(directory: &std::path::Path) -> bmux_ipc::IpcEndpoint {
        bmux_client::endpoint_from_paths(&bmux_config::ConfigPaths::new(
            directory.join("config"),
            directory.join("private"),
            directory.join("data"),
            directory.join("state"),
        ))
    }

    #[switchy_async::test]
    async fn owned_host_bridge_is_in_process_isolated_and_revoked_on_drop() {
        let directory = private_scope_directory();
        // Neither server is started: any attempt to use transport would fail.
        let first = BmuxServer::new(bmux_ipc::IpcEndpoint::unix_socket(
            directory.path().join("a"),
        ));
        let second = BmuxServer::new(bmux_ipc::IpcEndpoint::unix_socket(
            directory.path().join("b"),
        ));
        for (server, value) in [(&first, 1_u8), (&second, 2_u8)] {
            server
                .register_service_handler(
                    "test.owner",
                    bmux_ipc::InvokeServiceKind::Query,
                    "owner/v1",
                    "read",
                    move |_, _, _| async move { Ok(vec![value]) },
                )
                .unwrap();
        }
        let first = OwnedKernelContext::new(first.host_service_context()).unwrap();
        let second = OwnedKernelContext::new(second.host_service_context()).unwrap();
        let first_bridge = first.bridge();
        let second_bridge = second.bridge();
        switchy_async::task::spawn_blocking(move || {
            // A bound bridge must ignore a different ambient owner.
            let second_context = retained_kernel_contexts().lock().unwrap()
                .get(&second_bridge.token().unwrap()).unwrap().context.clone();
            let _ambient = enter_service_kernel_context(second_context);
            for (bridge, value) in [(&first_bridge, 1), (&second_bridge, 2)] {
                assert!(matches!(
                    invoke_test_bridge(Some(bridge.clone()), &bmux_ipc::Request::CurrentStreamProvenance).unwrap(),
                    bmux_ipc::ResponsePayload::CurrentStreamProvenance {
                        provenance: bmux_ipc::StreamProvenance::HostInternal
                    }
                ));
                let response = invoke_test_bridge(Some(bridge.clone()), &bmux_ipc::Request::InvokeService {
                    capability: "test.owner".into(),
                    kind: bmux_ipc::InvokeServiceKind::Query,
                    interface_id: "owner/v1".into(),
                    operation: "read".into(),
                    payload: Vec::new(),
                }).unwrap();
                assert!(matches!(response, bmux_ipc::ResponsePayload::ServiceInvoked { payload } if payload == vec![value]));
            }
            drop(first);
            assert!(invoke_test_bridge(Some(first_bridge), &bmux_ipc::Request::CurrentStreamProvenance).is_err());
            assert!(invoke_test_bridge(Some(second_bridge), &bmux_ipc::Request::CurrentStreamProvenance).is_ok());
            drop(second);
        }).await.unwrap();
    }

    /// A provider sees the plugin that calls it, also when another plugin's call led to that.
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_nested_call_names_the_plugin_that_makes_it() {
        let directory = private_scope_directory();
        let server = BmuxServer::new(bmux_ipc::IpcEndpoint::unix_socket(
            directory.path().join("s"),
        ));
        server
            .register_service_handler(
                "test.origin",
                InvokeServiceKind::Query,
                "origin/v1",
                "read",
                |_, context, _| async move {
                    Ok(context.caller_plugin_id().unwrap_or("none").into())
                },
            )
            .unwrap();
        let asker = bmux_plugin::PluginId::new("example.asker").unwrap();
        // The context of a call that `bmux.first` made to `example.asker`.
        let serving = server
            .host_service_context()
            .with_caller_plugin_id("bmux.first");
        let authority = AuthenticatedServiceInvocation::new(serving).with_plugin_caller(&asker);
        let request = service_request("test.origin", "origin/v1");
        let response = AuthenticatedServiceInvocation::dispatch_host_callback(
            switchy_async::runtime::Handle::current(),
            move || authority.execute_response(&request),
        )
        .await
        .unwrap();
        assert!(
            matches!(&response, bmux_ipc::ResponsePayload::ServiceInvoked { payload } if payload == b"example.asker"),
            "{response:?}"
        );
    }

    #[switchy_async::test]
    async fn selected_host_dispatch_names_its_owner() {
        let directory = private_scope_directory();
        let server = BmuxServer::new(bmux_ipc::IpcEndpoint::unix_socket(
            directory.path().join("s"),
        ));
        server
            .register_service_handler(
                "test.origin",
                InvokeServiceKind::Query,
                "origin/v1",
                "read",
                |_, context, _| async move {
                    Ok(context.caller_plugin_id().unwrap_or("unbound").into())
                },
            )
            .unwrap();
        let authority = AuthenticatedServiceInvocation::new(server.host_service_context())
            .with_plugin_caller(&bmux_plugin::PluginId::new("test.owner").unwrap());
        let request = bmux_ipc::encode(&bmux_ipc::Request::InvokeService {
            capability: "test.origin".into(),
            kind: InvokeServiceKind::Query,
            interface_id: "origin/v1".into(),
            operation: "read".into(),
            payload: vec![],
        })
        .unwrap();
        let response = AuthenticatedServiceInvocation::dispatch_host_callback(
            switchy_async::runtime::Handle::current(),
            move || authority.execute_response(&request),
        )
        .await
        .unwrap();
        assert!(
            matches!(response, bmux_ipc::ResponsePayload::ServiceInvoked { payload } if payload == b"test.owner")
        );
    }

    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn selected_kernel_scope_dispatch_does_not_require_cli_worker_tls() {
        use bmux_plugin::InvocationKernelDispatch;
        let directory = private_scope_directory();
        let server = BmuxServer::new(bmux_ipc::IpcEndpoint::unix_socket(
            directory.path().join("s"),
        ));
        let effects = Arc::new(switchy_thread::sync::atomic::AtomicUsize::new(0));
        let observed = effects.clone();
        server
            .register_service_handler(
                "test.effect",
                InvokeServiceKind::Command,
                "effect/v1",
                "once",
                move |_, _, _| {
                    let observed = observed.clone();
                    async move {
                        observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        Ok(vec![7])
                    }
                },
            )
            .unwrap();
        let authority = AuthenticatedServiceInvocation::new(server.host_service_context());
        let (instance, activation, invocation) = selected_effect_scope();
        let scope = invocation.clone();
        let request = bmux_ipc::encode(&bmux_ipc::Request::InvokeService {
            capability: "test.effect".into(),
            kind: InvokeServiceKind::Command,
            interface_id: "effect/v1".into(),
            operation: "once".into(),
            payload: vec![],
        })
        .unwrap();
        switchy_async::task::spawn_blocking(move || {
            assert!(!IN_BLOCKING_PLUGIN_WORKER.with(std::cell::Cell::get));
            let result = authority.execute(&scope, &request).unwrap();
            assert!(
                matches!(bmux_ipc::decode::<bmux_ipc::ResponsePayload>(&result).unwrap(),
                bmux_ipc::ResponsePayload::ServiceInvoked { payload } if payload == vec![7])
            );
            scope.close().unwrap();
            assert!(authority.execute(&scope, &request).is_err());
        })
        .await
        .unwrap();
        assert_eq!(effects.load(std::sync::atomic::Ordering::SeqCst), 1);
        retire_selected_effect_scope(instance, activation, invocation).await;
    }

    #[switchy_async::test]
    async fn synchronous_host_dispatch_rejects_current_thread_before_submission() {
        let directory = private_scope_directory();
        let server = BmuxServer::new(bmux_ipc::IpcEndpoint::unix_socket(
            directory.path().join("s"),
        ));
        let authority = AuthenticatedServiceInvocation::new(server.host_service_context());
        // The callback guard is not physical placement evidence.
        let _misleading_worker = BlockingPluginWorkerGuard::enter();
        assert!(!ON_HOST_CALLBACK_THREAD.with(std::cell::Cell::get));
        let error = authority
            .execute_response(&bmux_ipc::encode(&bmux_ipc::Request::Ping).unwrap())
            .unwrap_err();
        assert!(error.to_string().contains("current-thread runtime"));
    }

    #[switchy_async::test]
    async fn persistent_callback_dispatch_supports_selected_current_thread_runtime() {
        let directory = private_scope_directory();
        let server = BmuxServer::new(bmux_ipc::IpcEndpoint::unix_socket(
            directory.path().join("s"),
        ));
        let authority = AuthenticatedServiceInvocation::new(server.host_service_context());
        let request = bmux_ipc::encode(&bmux_ipc::Request::CurrentStreamProvenance).unwrap();
        let response = AuthenticatedServiceInvocation::dispatch_host_callback(
            switchy_async::runtime::Handle::current(),
            move || {
                assert!(ON_HOST_CALLBACK_THREAD.with(std::cell::Cell::get));
                assert!(IN_BLOCKING_PLUGIN_WORKER.with(std::cell::Cell::get));
                assert_eq!(
                    switchy_async::runtime::Handle::current().runtime_flavor(),
                    switchy_async::RuntimeFlavor::CurrentThread
                );
                authority.execute_response(&request)
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            response,
            bmux_ipc::ResponsePayload::CurrentStreamProvenance {
                provenance: bmux_ipc::StreamProvenance::HostInternal,
            }
        ));
        assert!(!ON_HOST_CALLBACK_THREAD.with(std::cell::Cell::get));
    }

    #[switchy_async::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_service_called_from_a_callback_gets_a_callback_with_the_pool_full() {
        // A server restoring its panes: every slot but one is busy, and the last callback
        // synchronously invokes a service whose provider needs a callback of its own.
        let directory = private_scope_directory();
        let server = BmuxServer::new(bmux_ipc::IpcEndpoint::unix_socket(
            directory.path().join("s"),
        ));
        server
            .register_service_handler(
                "test.nested",
                InvokeServiceKind::Query,
                "nested/v1",
                "read",
                |_, _, _| async {
                    AuthenticatedServiceInvocation::dispatch_host_callback(
                        switchy_async::runtime::Handle::current(),
                        || Ok(vec![9]),
                    )
                    .await
                    .map_err(bmux_error::Error::from)
                },
            )
            .unwrap();
        let executor = HostCallbackExecutor::get();
        let (release, held) = switchy_thread::sync::mpsc::channel::<()>();
        let held = Arc::new(Mutex::new(held));
        while executor.slots.available_permits() > 1 {
            let permit = executor.slots.clone().try_acquire_owned().unwrap();
            let held = held.clone();
            executor
                .sender
                .try_send(Box::new(move || {
                    let _permit = permit;
                    let _ = held.lock().unwrap().recv();
                }))
                .unwrap();
        }
        let authority = AuthenticatedServiceInvocation::new(server.host_service_context());
        let request = bmux_ipc::encode(&bmux_ipc::Request::InvokeService {
            capability: "test.nested".into(),
            kind: InvokeServiceKind::Query,
            interface_id: "nested/v1".into(),
            operation: "read".into(),
            payload: vec![],
        })
        .unwrap();
        let response = AuthenticatedServiceInvocation::dispatch_host_callback(
            switchy_async::runtime::Handle::current(),
            move || authority.execute_response(&request),
        )
        .await;
        drop(release);
        assert!(
            matches!(response, Ok(bmux_ipc::ResponsePayload::ServiceInvoked { ref payload }) if payload == &[9]),
            "{response:?}"
        );
    }

    /// A server whose `test.leaf` query answers `[5]`, and whose `test.chain` query makes it
    /// synchronously from a host callback (as a pane start invokes the resurrection plugin),
    /// taking its selected slot from `slots`.
    fn chained_server(
        directory: &switchy_fs::standard::temp_dir::TempDir,
        slots: &Arc<switchy_async::sync::Semaphore>,
    ) -> BmuxServer {
        let server = BmuxServer::new(bmux_ipc::IpcEndpoint::unix_socket(
            directory.path().join("s"),
        ));
        server
            .register_service_handler(
                "test.leaf",
                InvokeServiceKind::Query,
                "leaf/v1",
                "read",
                |_, _, _| async { Ok(vec![5]) },
            )
            .unwrap();
        let context = server.host_service_context();
        let slots = slots.clone();
        server
            .register_service_handler(
                "test.chain",
                InvokeServiceKind::Query,
                "chain/v1",
                "read",
                move |_, _, _| {
                    let authority = AuthenticatedServiceInvocation::new(context.clone())
                        .with_selected_slots(&slots);
                    async move {
                        let response = AuthenticatedServiceInvocation::dispatch_host_callback(
                            switchy_async::runtime::Handle::current(),
                            move || {
                                authority.execute_response(&service_request("test.leaf", "leaf/v1"))
                            },
                        )
                        .await
                        .map_err(bmux_error::Error::from)?;
                        match response {
                            bmux_ipc::ResponsePayload::ServiceInvoked { payload } => Ok(payload),
                            other => Err(bmux_error::err!("unexpected {other:?}")),
                        }
                    }
                },
            )
            .unwrap();
        server
    }

    fn service_request(capability: &str, interface: &str) -> Vec<u8> {
        bmux_ipc::encode(&bmux_ipc::Request::InvokeService {
            capability: capability.into(),
            kind: InvokeServiceKind::Query,
            interface_id: interface.into(),
            operation: "read".into(),
            payload: vec![],
        })
        .unwrap()
    }

    /// A pool of selected slots of its own, and permits holding all of them but `left`. The
    /// process's pool is shared with the tests running beside this one, which would free held
    /// slots, or find none.
    fn full_selected_slots(
        left: usize,
    ) -> (
        Arc<switchy_async::sync::Semaphore>,
        Vec<switchy_async::sync::OwnedSemaphorePermit>,
    ) {
        const HELD: usize = 4;
        let slots = Arc::new(switchy_async::sync::Semaphore::new(HELD + left));
        let held = (0..HELD)
            .map(|_| slots.clone().try_acquire_owned().unwrap())
            .collect();
        (slots, held)
    }

    impl AuthenticatedServiceInvocation {
        /// Take selected slots from `slots` instead of the process's pool.
        fn with_selected_slots(mut self, slots: &Arc<switchy_async::sync::Semaphore>) -> Self {
            self.selected_slots = Some(slots.clone());
            self
        }
    }

    #[switchy_async::test(flavor = "multi_thread", worker_threads = 4)]
    async fn selected_work_gets_the_selected_requests_it_makes_with_the_pool_full() {
        // Restoring panes: selected work holds every slot, and the last one's provider makes
        // a selected request of its own from a callback.
        let directory = private_scope_directory();
        let (slots, held) = full_selected_slots(1);
        let server = chained_server(&directory, &slots);
        let authority = AuthenticatedServiceInvocation::new(server.host_service_context())
            .with_selected_slots(&slots);
        let response = switchy_async::task::spawn_blocking(move || {
            authority.execute_response(&service_request("test.chain", "chain/v1"))
        })
        .await
        .unwrap();
        drop(held);
        assert!(
            matches!(response, Ok(bmux_ipc::ResponsePayload::ServiceInvoked { ref payload }) if payload == &[5]),
            "{response:?}"
        );
    }

    #[switchy_async::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_selected_request_waits_for_a_slot_rather_than_fail() {
        let directory = private_scope_directory();
        let (slots, held) = full_selected_slots(0);
        let server = chained_server(&directory, &slots);
        let authority = AuthenticatedServiceInvocation::new(server.host_service_context())
            .with_selected_slots(&slots);
        let request = switchy_async::task::spawn_blocking(move || {
            authority.execute_response(&service_request("test.leaf", "leaf/v1"))
        });
        switchy_async::time::sleep(std::time::Duration::from_millis(50)).await;
        drop(held);
        let response = request.await.unwrap();
        assert!(
            matches!(response, Ok(bmux_ipc::ResponsePayload::ServiceInvoked { ref payload }) if payload == &[5]),
            "{response:?}"
        );
    }

    #[switchy_async::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_selected_request_stops_waiting_for_a_slot_at_the_deadline() {
        let directory = private_scope_directory();
        let (slots, held) = full_selected_slots(0);
        let server = chained_server(&directory, &slots);
        let deadline = switchy_time::instant_now() + std::time::Duration::from_millis(50);
        let authority = AuthenticatedServiceInvocation::new(
            server
                .host_service_context()
                .with_request_deadline(Some(deadline)),
        )
        .with_selected_slots(&slots);
        let started = switchy_time::instant_now();
        let response = switchy_async::task::spawn_blocking(move || {
            authority.execute_response(&service_request("test.leaf", "leaf/v1"))
        })
        .await
        .unwrap();
        drop(held);
        // Not dispatched: refused at the deadline, not after the 30s slot wait.
        assert!(
            switchy_time::instant_now().saturating_duration_since(started) < HOST_SLOT_WAIT,
            "{:?}",
            switchy_time::instant_now().saturating_duration_since(started)
        );
        assert!(
            matches!(&response, Err(bmux_plugin_sdk::PluginError::HostTimeout { details }) if details.contains("leaf/v1.read not dispatched")),
            "{response:?}"
        );
    }

    #[switchy_async::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_nested_reply_wait_stops_soon_after_the_deadline() {
        let directory = private_scope_directory();
        let server = BmuxServer::new(bmux_ipc::IpcEndpoint::unix_socket(
            directory.path().join("s"),
        ));
        let (release, held) = switchy_async::sync::oneshot::channel::<()>();
        let held = Arc::new(Mutex::new(Some(held)));
        server
            .register_service_handler(
                "test.hung",
                InvokeServiceKind::Query,
                "hung/v1",
                "read",
                move |_, _, _| {
                    let held = held.lock().unwrap().take();
                    async move {
                        if let Some(held) = held {
                            let _ = held.await;
                        }
                        Ok(vec![1])
                    }
                },
            )
            .unwrap();
        let deadline = switchy_time::instant_now() + std::time::Duration::from_millis(100);
        let authority = AuthenticatedServiceInvocation::new(
            server
                .host_service_context()
                .with_request_deadline(Some(deadline)),
        );
        let started = switchy_time::instant_now();
        let response = switchy_async::task::spawn_blocking(move || {
            authority.execute_response(&service_request("test.hung", "hung/v1"))
        })
        .await
        .unwrap();
        // Past the deadline the wait gets only its short grace, never the 30s limit.
        let waited = switchy_time::instant_now().saturating_duration_since(started);
        assert!(waited < HOST_SLOT_WAIT, "{waited:?}");
        assert!(waited >= NESTED_REPLY_GRACE, "{waited:?}");
        assert!(
            matches!(&response, Err(bmux_plugin_sdk::PluginError::HostTimeout { details }) if details.contains("hung/v1.read unconfirmed")),
            "{response:?}"
        );
        drop(release);
    }

    #[test]
    fn a_call_inherits_its_requests_deadline_unless_it_sets_a_tighter_one() {
        let now = switchy_time::instant_now();
        let request = now + std::time::Duration::from_secs(10);
        // Inside a request: inherited, and only tightened.
        assert_eq!(call_deadline(Some(request), None, now), Some(request));
        assert_eq!(
            call_deadline(Some(request), Some(std::time::Duration::from_secs(2)), now),
            Some(now + std::time::Duration::from_secs(2))
        );
        assert_eq!(
            call_deadline(Some(request), Some(std::time::Duration::from_secs(60)), now),
            Some(request)
        );
        // An activation's own call: its timeout, else none (the host default).
        let long = std::time::Duration::from_secs(60);
        assert_eq!(call_deadline(None, Some(long), now), Some(now + long));
        assert_eq!(call_deadline(None, None, now), None);
        // A 60 s activation call is waited for 60 s, past the 30 s default.
        assert_eq!(
            nested_reply_wait(call_deadline(None, Some(long), now), now),
            long
        );
        assert!(long > DEFAULT_NESTED_REPLY_WAIT);
    }

    #[test]
    fn a_nested_reply_waits_as_long_as_the_client_request_it_serves() {
        let now = switchy_time::instant_now();
        // No client deadline: the default.
        assert_eq!(nested_reply_wait(None, now), DEFAULT_NESTED_REPLY_WAIT);
        // A client that allows longer than the default is waited for that long.
        let long = DEFAULT_NESTED_REPLY_WAIT * 4;
        assert_eq!(nested_reply_wait(Some(now + long), now), long);
        // A shorter deadline bounds the wait.
        let short = std::time::Duration::from_secs(2);
        assert_eq!(nested_reply_wait(Some(now + short), now), short);
        // Past it, only the grace.
        assert_eq!(
            nested_reply_wait(Some(now), now + short),
            NESTED_REPLY_GRACE
        );
    }

    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn waiting_for_a_slot_takes_a_freed_one_at_once_or_gives_up_on_time() {
        let runtime = switchy_async::runtime::Handle::current();
        let slots = Arc::new(switchy_async::sync::Semaphore::new(1));
        let held = slots.clone().try_acquire_owned().unwrap();
        let (waiter_runtime, waiter_slots) = (runtime.clone(), slots.clone());
        let waiter = switchy_async::task::spawn_blocking(move || {
            wait_for_slot(
                &waiter_runtime,
                &waiter_slots,
                bmux_test_support::wait::HANG_GUARD,
            )
        });
        switchy_async::time::sleep(std::time::Duration::from_millis(20)).await;
        drop(held);
        // `Some`: the freed slot ended the wait, not its (hang-guard) limit.
        assert!(waiter.await.unwrap().is_some());
        let _held = slots.clone().try_acquire_owned().unwrap();
        let (waiter_runtime, waiter_slots) = (runtime.clone(), slots.clone());
        let none = switchy_async::task::spawn_blocking(move || {
            wait_for_slot(
                &waiter_runtime,
                &waiter_slots,
                std::time::Duration::from_millis(20),
            )
        });
        assert!(none.await.unwrap().is_none());
        assert!(wait_for_slot(&runtime, &slots, std::time::Duration::ZERO).is_none());
    }

    /// A one-slot pool with its slot held until the returned sender is dropped.
    fn held_pool() -> (HostCallbackExecutor, switchy_thread::sync::mpsc::Sender<()>) {
        let pool = HostCallbackExecutor::new(1);
        let (release, held) = switchy_thread::sync::mpsc::channel::<()>();
        let permit = pool.slots.clone().try_acquire_owned().unwrap();
        pool.sender
            .try_send(Box::new(move || {
                let _permit = permit;
                let _ = held.recv();
            }))
            .unwrap();
        pool.start_threads().unwrap();
        (pool, release)
    }

    /// Callbacks one after another share a thread; those held at once have one each.
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn callback_threads_start_as_slots_are_held_at_once() {
        let pool = HostCallbackExecutor::new(4);
        let runtime = switchy_async::runtime::Handle::current();
        let wait = std::time::Duration::from_secs(30);
        assert_eq!(*pool.threads.lock().unwrap(), 0);
        for _ in 0..3 {
            let (ran, done) = switchy_async::sync::oneshot::channel();
            let job = Box::new(move || {
                let _ = ran.send(());
            });
            pool.submit(&runtime, job, wait).await.unwrap();
            done.await.unwrap();
            while pool.slots.available_permits() < 4 {
                switchy_async::task::yield_now().await;
            }
        }
        assert_eq!(*pool.threads.lock().unwrap(), 1);

        // Each of these ends only once all four run.
        let barrier = Arc::new(std::sync::Barrier::new(4));
        let mut running = Vec::new();
        for _ in 0..4 {
            let barrier = barrier.clone();
            let (ran, done) = switchy_async::sync::oneshot::channel();
            let job = Box::new(move || {
                barrier.wait();
                let _ = ran.send(());
            });
            pool.submit(&runtime, job, wait).await.unwrap();
            running.push(done);
        }
        for done in running {
            done.await.unwrap();
        }
        assert_eq!(*pool.threads.lock().unwrap(), 4);
    }

    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_callback_waits_for_a_slot_rather_than_fail() {
        let (pool, release) = held_pool();
        let (ran, done) = switchy_async::sync::oneshot::channel();
        let job: SelectedRequestJob = Box::new(move || {
            let _ = ran.send(ON_HOST_CALLBACK_THREAD.with(std::cell::Cell::get));
        });
        let runtime = switchy_async::runtime::Handle::current();
        let submitted = pool.submit(&runtime, job, std::time::Duration::from_secs(30));
        let released = async move {
            switchy_async::time::sleep(std::time::Duration::from_millis(50)).await;
            drop(release);
        };
        let (submitted, ()) = switchy_async::join!(submitted, released);
        submitted.unwrap();
        assert!(done.await.unwrap());
    }

    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_callback_fails_once_its_wait_for_a_slot_runs_out() {
        let (pool, _release) = held_pool();
        let error = pool
            .submit(
                &switchy_async::runtime::Handle::current(),
                Box::new(|| {}),
                std::time::Duration::from_millis(20),
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("saturated"), "{error}");
    }

    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_callback_from_work_holding_a_slot_never_waits_for_one() {
        // The pool's only slot is held by a callback waiting for this one (as selected work
        // holding a slot may be): waiting for a slot would wait forever.
        let (pool, release) = held_pool();
        let (ran, done) = switchy_async::sync::oneshot::channel();
        let job: SelectedRequestJob = Box::new(move || {
            let _ = ran.send(ON_HOST_CALLBACK_THREAD.with(std::cell::Cell::get));
        });
        HOLDING_HOST_SLOT
            .scope(
                (),
                pool.submit(
                    &switchy_async::runtime::Handle::current(),
                    job,
                    std::time::Duration::ZERO,
                ),
            )
            .await
            .unwrap();
        assert!(done.await.unwrap());
        drop(release);
    }

    #[test]
    fn selected_dispatcher_is_reused_and_runs_outside_tokio() {
        let executor = SelectedRequestExecutor::get().unwrap();
        assert!(Arc::ptr_eq(
            &executor,
            &SelectedRequestExecutor::get().unwrap()
        ));
        let (sender, receiver) = switchy_thread::sync::mpsc::sync_channel(1);
        assert!(
            executor
                .sender
                .try_send(Box::new(move || {
                    assert!(switchy_async::runtime::Handle::try_current().is_err());
                    assert!(!IN_BLOCKING_PLUGIN_WORKER.with(std::cell::Cell::get));
                    sender.send(switchy_thread::thread::current().id()).unwrap();
                }))
                .is_ok()
        );
        let first = receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        let (sender, receiver) = switchy_thread::sync::mpsc::sync_channel(1);
        assert!(
            executor
                .sender
                .try_send(Box::new(move || {
                    sender.send(switchy_thread::thread::current().id()).unwrap();
                }))
                .is_ok()
        );
        assert_eq!(
            first,
            receiver
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap()
        );
    }

    async fn check_nested_provenance_callbacks(context: ServiceInvokeContext) -> Result<()> {
        // Exercise a synchronous typed callback both in this service poll and
        // in a separately scheduled task. Neither may inherit worker TLS.
        let request = bmux_ipc::encode(&bmux_ipc::Request::CurrentStreamProvenance)?;
        assert!(!IN_BLOCKING_PLUGIN_WORKER.with(std::cell::Cell::get));
        let direct =
            AuthenticatedServiceInvocation::new(context.clone()).execute_response(&request)?;
        assert!(matches!(
            direct,
            bmux_ipc::ResponsePayload::CurrentStreamProvenance {
                provenance: bmux_ipc::StreamProvenance::HostInternal,
            }
        ));
        assert!(!IN_BLOCKING_PLUGIN_WORKER.with(std::cell::Cell::get));
        let nested_context = context.clone();
        let nested_request = request.clone();
        let nested = switchy_async::task::spawn(async move {
            assert!(!IN_BLOCKING_PLUGIN_WORKER.with(std::cell::Cell::get));
            let result = AuthenticatedServiceInvocation::new(nested_context)
                .execute_response(&nested_request);
            assert!(!IN_BLOCKING_PLUGIN_WORKER.with(std::cell::Cell::get));
            result
        })
        .await??;
        assert!(matches!(
            nested,
            bmux_ipc::ResponsePayload::CurrentStreamProvenance {
                provenance: bmux_ipc::StreamProvenance::HostInternal,
            }
        ));
        let origin = context.execute_raw(request).await?;
        assert!(matches!(
            bmux_ipc::decode::<bmux_ipc::Response>(&origin)?,
            bmux_ipc::Response::Ok(bmux_ipc::ResponsePayload::CurrentStreamProvenance {
                provenance: bmux_ipc::StreamProvenance::HostInternal,
            })
        ));
        Ok(())
    }

    /// Synchronous dispatch from a current-thread runtime must be rejected
    /// before dispatch: it cannot block in place without stalling its reactor.
    fn assert_current_thread_dispatch_rejected(
        authority: &AuthenticatedServiceInvocation,
        invocation: &bmux_plugin_runtime::InvocationScope,
        request: &[u8],
    ) {
        use bmux_plugin::InvocationKernelDispatch;
        switchy_thread::thread::scope(|scope| {
            scope
                .spawn(|| {
                    let current_thread = switchy_async::runtime::Builder::new_current_thread()
                        .build()
                        .unwrap();
                    let rejected =
                        current_thread.block_on(async { authority.execute(invocation, request) });
                    assert!(
                        rejected.is_err(),
                        "current-thread executor must not perform synchronous dispatch"
                    );
                })
                .join()
                .unwrap();
        });
    }

    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn explicit_worker_kernel_dispatch_retains_server_context_without_tls() {
        use bmux_plugin::InvocationKernelDispatch;
        use bmux_plugin_runtime::{InstanceScope, PluginConcurrencyConfig, PluginRuntimeScopeId};
        let first_dir = private_scope_directory();
        let second_dir = private_scope_directory();
        let first = BmuxServer::new(bmux_ipc::IpcEndpoint::unix_socket(
            first_dir.path().join("private/s"),
        ));
        let second = BmuxServer::new(bmux_ipc::IpcEndpoint::unix_socket(
            second_dir.path().join("private/s"),
        ));
        for (server, value) in [(&first, 31_u8), (&second, 47_u8)] {
            server
                .register_service_handler(
                    "test.explicit",
                    InvokeServiceKind::Query,
                    "explicit/v1",
                    "read",
                    move |_, context, _| async move {
                        check_nested_provenance_callbacks(context).await?;
                        Ok(vec![value])
                    },
                )
                .unwrap();
        }
        let request = bmux_ipc::encode(&bmux_ipc::Request::InvokeService {
            capability: "test.explicit".into(),
            kind: InvokeServiceKind::Query,
            interface_id: "explicit/v1".into(),
            operation: "read".into(),
            payload: Vec::new(),
        })
        .unwrap();
        for (server, expected) in [(&first, 31_u8), (&second, 47_u8)] {
            let instance = InstanceScope::new(PluginRuntimeScopeId::new());
            let activation = instance
                .begin_activation(PluginConcurrencyConfig::Concurrent)
                .unwrap();
            activation.mark_active().unwrap();
            let invocation = activation.begin_invocation().unwrap();
            let authority = AuthenticatedServiceInvocation::new(server.host_service_context());
            let nested_authority = authority.clone();
            let nested_request = request.clone();
            let nested = switchy_async::task::spawn_blocking(move || {
                assert!(!IN_BLOCKING_PLUGIN_WORKER.with(std::cell::Cell::get));
                let response = nested_authority.execute_response(&nested_request);
                assert!(!IN_BLOCKING_PLUGIN_WORKER.with(std::cell::Cell::get));
                response
            })
            .await
            .unwrap()
            .unwrap();
            assert!(
                matches!(nested, bmux_ipc::ResponsePayload::ServiceInvoked { payload } if payload == vec![expected])
            );
            // Placement contract of dispatch_selected_request: a multi-thread
            // executor thread dispatches through block_in_place, while a
            // current-thread runtime cannot and must reject before dispatch.
            let in_place = authority.execute(&invocation, &request).unwrap();
            assert!(
                matches!(bmux_ipc::decode::<bmux_ipc::ResponsePayload>(&in_place).unwrap(),
                bmux_ipc::ResponsePayload::ServiceInvoked { payload } if payload == vec![expected])
            );
            assert_current_thread_dispatch_rejected(&authority, &invocation, &request);
            let request = request.clone();
            let cancelled_authority = authority.clone();
            let cancelled_request = request.clone();
            let (output, invocation) = switchy_async::task::spawn_blocking(move || {
                assert!(SERVICE_KERNEL_CONTEXT.with(|slot| slot.borrow().is_none()));
                let _worker = BlockingPluginWorkerGuard::enter();
                let result = authority.execute(&invocation, &request);
                assert!(IN_BLOCKING_PLUGIN_WORKER.with(std::cell::Cell::get));
                invocation.close().unwrap();
                (result, invocation)
            })
            .await
            .unwrap();
            // A dispatch job replies before it drops its admission, so wait for
            // the invocation's admissions to settle before finishing it.
            invocation.drain().await.unwrap();
            invocation.finish().unwrap();
            let output = output.unwrap();
            assert!(
                matches!(bmux_ipc::decode::<bmux_ipc::ResponsePayload>(&output).unwrap(),
                bmux_ipc::ResponsePayload::ServiceInvoked { payload } if payload == vec![expected])
            );
            cancelled_authority.cancellation.cancel();
            assert!(
                cancelled_authority
                    .execute_response(&cancelled_request)
                    .is_err()
            );
            activation.close().unwrap();
            activation.drain().await.unwrap();
            activation.finish().unwrap();
        }
    }

    // One end-to-end scenario; splitting it would scatter the scope setup.
    #[allow(clippy::too_many_lines)]
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nested_service_kernel_scope_restores_bound_parent() {
        let directory = private_scope_directory();
        let endpoint = endpoint_in(directory.path());
        let server = BmuxServer::new(endpoint.clone());
        server
            .register_service_handler(
                "test.scope",
                bmux_ipc::InvokeServiceKind::Query,
                "scope/v1",
                "check",
                |_, context, _| async move {
                    assert!(SERVICE_KERNEL_CONTEXT.with(|slot| slot.borrow().is_none()));
                    let id = context.client_id();
                    check_retained_worker_lifetime(&context)?;

                    let parent = enter_service_kernel_context(context.clone());
                    {
                        let child = enter_service_kernel_context(context);
                        assert_eq!(
                            SERVICE_KERNEL_CONTEXT.with(|slot| slot
                                .borrow()
                                .as_ref()
                                .unwrap()
                                .client_id()),
                            id
                        );
                        drop(child);
                    }
                    assert_eq!(
                        SERVICE_KERNEL_CONTEXT.with(|slot| slot
                            .borrow()
                            .as_ref()
                            .unwrap()
                            .client_id()),
                        id
                    );
                    let response = call_host_kernel_bridge_payload(&bmux_ipc::encode(
                        &bmux_ipc::Request::CurrentStreamProvenance,
                    )?)?;
                    assert!(matches!(
                        bmux_ipc::decode::<bmux_ipc::Response>(&response)?,
                        bmux_ipc::Response::Ok(
                            bmux_ipc::ResponsePayload::CurrentStreamProvenance {
                                provenance: bmux_ipc::StreamProvenance::Local
                            }
                        )
                    ));
                    drop(parent);
                    assert!(SERVICE_KERNEL_CONTEXT.with(|slot| slot.borrow().is_none()));
                    Ok(Vec::new())
                },
            )
            .unwrap();
        let mut task = switchy_async::task::spawn(async move { server.run().await });
        let mut peer = switchy_async::select! {
            result = &mut task => panic!("scope test server stopped before connection: {result:?}"),
            result = switchy_async::time::timeout(bmux_test_support::wait::HANG_GUARD, async {
                loop {
                    match bmux_ipc::transport::LocalIpcStream::connect(&endpoint).await {
                        Ok(peer) => break peer,
                        Err(error) => {
                            assert!(matches!(&error, bmux_ipc::transport::IpcTransportError::Io(source) if matches!(source.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused)), "scope test connection failed: {error}");
                            switchy_async::time::sleep(std::time::Duration::from_millis(5)).await;
                        }
                    }
                }
            }) => result.expect("scope test server never became ready"),
        };
        for (id, request) in [
            bmux_ipc::Request::Hello {
                contract: bmux_ipc::ProtocolContract::current(
                    bmux_ipc::default_supported_capabilities(),
                ),
                client_name: "scope-test".into(),
                principal_id: switchy_uuid::Uuid::new_v4(),
            },
            bmux_ipc::Request::InvokeService {
                capability: "test.scope".into(),
                kind: bmux_ipc::InvokeServiceKind::Query,
                interface_id: "scope/v1".into(),
                operation: "check".into(),
                payload: Vec::new(),
            },
        ]
        .into_iter()
        .enumerate()
        {
            peer.send_envelope(&bmux_ipc::Envelope::new(
                id as u64,
                bmux_ipc::EnvelopeKind::Request,
                bmux_ipc::encode(&request).unwrap(),
            ))
            .await
            .unwrap();
            let response = peer.recv_envelope().await.unwrap();
            assert!(matches!(
                bmux_ipc::decode::<bmux_ipc::Response>(&response.payload).unwrap(),
                bmux_ipc::Response::Ok(_)
            ));
        }
        task.abort();
        let _ = task.await;
    }

    // Keep the ordered capture/revoke/cancel/release lifecycle together so ownership
    // and identity assertions can be audited against the same two live streams.
    #[allow(clippy::too_many_lines)]
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn overlapping_retained_admitted_identities_remain_isolated() {
        use bmux_plugin::stream_admission::{StreamAdmissionBinding, StreamRevocation};

        use bmux_plugin_sdk::host_points::extension_points::remote_access_v1 as remote_access;

        /// Allows every class for every subject.
        struct AllowAll;
        impl bmux_plugin::ExtensionInvoker for AllowAll {
            fn invoke(
                &self,
                _: &str,
                _: Vec<u8>,
            ) -> bmux_plugin_sdk::definition::PluginFuture<'static, bmux_plugin_sdk::Result<Vec<u8>>>
            {
                Box::pin(async { bmux_plugin_sdk::encode_service_message(&true) })
            }
        }

        let directory = switchy_fs::standard::temp_dir::Builder::new()
            .prefix("bmux-overlap-")
            .tempdir_in(bmux_test_tmp::root())
            .unwrap();
        let endpoint = endpoint_in(directory.path());
        let server = BmuxServer::new(endpoint.clone());
        let (bindings, revocations): (Vec<Arc<StreamAdmissionBinding>>, Vec<StreamRevocation>) = (0
            ..2)
            .map(|_| {
                StreamAdmissionBinding::new(
                    switchy_uuid::Uuid::new_v4(),
                    switchy_uuid::Uuid::new_v4(),
                )
            })
            .unzip();
        server
            .extension_points()
            .contribute(
                "test.authorizer",
                <remote_access::Point as bmux_plugin_sdk::author::ExtensionPoint>::ID,
                &bmux_plugin_sdk::encode_service_message(&remote_access::Data {
                    id: "test".into(),
                })
                .unwrap(),
                Arc::new(AllowAll),
            )
            .unwrap();
        server
            .declare_service_access(&bmux_plugin_sdk::PluginService {
                capability: bmux_plugin_sdk::HostScope::new("test.overlap").unwrap(),
                kind: bmux_plugin_sdk::ServiceKind::Query,
                interface_id: "overlap/v1".into(),
                concurrency: None,
                reentrant_operations: std::collections::BTreeSet::new(),
                access: Some(bmux_plugin_sdk::RouteAccess::Observe),
                operation_access: std::collections::BTreeMap::new(),
            })
            .unwrap();
        let ingress = server.stream_ingress();
        let (captured_tx, mut captured_rx) = switchy_async::sync::mpsc::unbounded_channel();
        server
            .register_service_handler(
                "test.overlap",
                bmux_ipc::InvokeServiceKind::Query,
                "overlap/v1",
                "capture",
                move |_, context, _| {
                    let captured_tx = captured_tx.clone();
                    async move {
                        let guard = enter_service_kernel_context(context.clone());
                        let retained = RetainedKernelContext::register(context.clone())?;
                        let bridge = retained.bridge();
                        // Exercise the same serialization/retain path used by plugin capture.
                        let captured: bmux_plugin_sdk::HostKernelBridge =
                            bmux_plugin_sdk::decode_service_message(
                                &bmux_plugin_sdk::encode_service_message(&bridge)?,
                            )?;
                        captured_tx.send((captured, context)).unwrap();
                        drop(bridge);
                        drop(retained);
                        drop(guard);
                        Ok(Vec::new())
                    }
                },
            )
            .unwrap();
        let task = switchy_async::task::spawn(async move { server.run().await });
        let mut peers = Vec::new();
        let mut captures = Vec::new();
        for binding in &bindings {
            let (client, host) = switchy_async::io::duplex(1 << 16);
            ingress
                .accept(
                    bmux_ipc::transport::ErasedIpcStream::new(Box::new(host)),
                    Arc::clone(binding),
                )
                .unwrap();
            let mut peer = bmux_ipc::transport::ErasedIpcStream::new(Box::new(client));
            for (id, request) in [
                bmux_ipc::Request::Hello {
                    contract: bmux_ipc::ProtocolContract::current(
                        bmux_ipc::default_supported_capabilities(),
                    ),
                    client_name: "overlap-test".into(),
                    principal_id: binding.subject_id(),
                },
                bmux_ipc::Request::InvokeService {
                    capability: "test.overlap".into(),
                    kind: bmux_ipc::InvokeServiceKind::Query,
                    interface_id: "overlap/v1".into(),
                    operation: "capture".into(),
                    payload: Vec::new(),
                },
            ]
            .into_iter()
            .enumerate()
            {
                peer.send_envelope(&bmux_ipc::Envelope::new(
                    id as u64,
                    bmux_ipc::EnvelopeKind::Request,
                    bmux_ipc::encode(&request).unwrap(),
                ))
                .await
                .unwrap();
                let response = peer.recv_envelope().await.unwrap();
                assert!(matches!(
                    bmux_ipc::decode::<bmux_ipc::Response>(&response.payload).unwrap(),
                    bmux_ipc::Response::Ok(_)
                ));
            }
            // The handler has returned; only captured ownership keeps its token alive.
            captures.push(captured_rx.recv().await.unwrap());
            peers.push(peer);
        }
        let tokens = captures
            .iter()
            .map(|(bridge, _)| bridge.token().unwrap())
            .collect::<Vec<_>>();
        assert_ne!(tokens[0], tokens[1]);
        assert_ne!(captures[0].1.client_id(), captures[1].1.client_id());
        let mut workers = Vec::new();
        let mut commands = Vec::new();
        let (done_tx, done_rx) = switchy_thread::sync::mpsc::channel();
        for index in 0..2 {
            let own = captures[index].0.clone();
            let other = captures[1 - index].0.clone();
            let own_context = captures[index].1.clone();
            let other_context = captures[1 - index].1.clone();
            let expected = bindings.clone();
            let done_tx = done_tx.clone();
            let (tx, rx) = switchy_thread::sync::mpsc::channel::<[bool; 2]>();
            commands.push(tx);
            workers.push(switchy_thread::thread::spawn(move || {
                for valid in rx {
                    assert!(SERVICE_KERNEL_CONTEXT.with(|slot| slot.borrow().is_none()));
                    let outer = enter_service_kernel_context(other_context.clone());
                    {
                        let inner = enter_service_kernel_context(own_context.clone());
                        // A nested bridge call must select its token, not ambient TLS.
                        for (bridge, subject_index) in [
                            (&other, 1 - index),
                            (&own, index),
                            (&other, 1 - index),
                            (&own, index),
                        ] {
                            let result = invoke_test_bridge(
                                Some(bridge.clone()),
                                &bmux_ipc::Request::CurrentStreamProvenance,
                            );
                            if valid[subject_index] {
                                assert_eq!(
                                    result.unwrap(),
                                    bmux_ipc::ResponsePayload::CurrentStreamProvenance {
                                        provenance: bmux_ipc::StreamProvenance::Admitted {
                                            subject_id: expected[subject_index].subject_id(),
                                            connection_id: expected[subject_index].connection_id(),
                                        },
                                    }
                                );
                            } else {
                                assert!(result.is_err());
                            }
                            assert_eq!(
                                SERVICE_KERNEL_CONTEXT.with(|slot| slot
                                    .borrow()
                                    .as_ref()
                                    .unwrap()
                                    .client_id()),
                                own_context.client_id()
                            );
                        }
                        assert!(
                            enter_retained_kernel_context(Some(switchy_uuid::Uuid::new_v4()))
                                .is_err()
                        );
                        drop(inner);
                    }
                    assert_eq!(
                        SERVICE_KERNEL_CONTEXT.with(|slot| slot
                            .borrow()
                            .as_ref()
                            .unwrap()
                            .client_id()),
                        other_context.client_id()
                    );
                    drop(outer);
                    assert!(SERVICE_KERNEL_CONTEXT.with(|slot| slot.borrow().is_none()));
                    done_tx.send(()).unwrap();
                }
            }));
        }
        for valid in [[true, true], [true, true], [false, true], [false, false]] {
            if !valid[0] {
                revocations[0].revoke();
            }
            if !valid[1] {
                retained_kernel_contexts()
                    .lock()
                    .unwrap()
                    .get_mut(&tokens[1])
                    .unwrap()
                    .cancellation
                    .cancel();
            }
            // Deterministic worker alternation exercises both identities after return.
            for command in &commands {
                command.send(valid).unwrap();
                done_rx
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap();
            }
        }
        drop(captures);
        assert!(tokens.iter().all(|token| {
            retained_kernel_contexts()
                .lock()
                .unwrap()
                .contains_key(token)
        }));
        drop(commands);
        for worker in workers {
            worker.join().unwrap();
        }
        for token in tokens {
            assert!(
                !retained_kernel_contexts()
                    .lock()
                    .unwrap()
                    .contains_key(&token)
            );
            assert!(enter_retained_kernel_context(Some(token)).is_err());
        }
        drop(peers);
        task.abort();
        let _ = task.await;
        if let Some(socket) = endpoint.as_unix_socket() {
            std::fs::remove_file(socket).unwrap();
        }
    }

    #[test]
    fn host_kernel_response_replay_returns_oversized_response_without_reexecution() {
        HOST_KERNEL_RESPONSE_REPLAY.with(|cache| cache.borrow_mut().take());
        let invocation_id = 42;
        let encoded = vec![7_u8; 2_048];
        let mut required = 0;
        let mut small = vec![0_u8; 32];
        assert_eq!(
            write_host_kernel_bridge_response(
                invocation_id,
                encoded.clone(),
                small.as_mut_ptr(),
                small.len(),
                &raw mut required,
            ),
            4
        );
        assert_eq!(required, encoded.len());
        let cached = HOST_KERNEL_RESPONSE_REPLAY
            .with(|cache| {
                cache
                    .borrow()
                    .as_ref()
                    .filter(|(id, _)| *id == invocation_id)
                    .map(|(_, encoded)| encoded.clone())
            })
            .expect("response should be cached");
        assert_eq!(cached, encoded);

        let mut output = vec![0_u8; required];
        assert_eq!(
            write_host_kernel_bridge_response(
                invocation_id,
                cached,
                output.as_mut_ptr(),
                output.len(),
                &raw mut required,
            ),
            0
        );
        assert_eq!(output, encoded);
        assert!(HOST_KERNEL_RESPONSE_REPLAY.with(|cache| cache.borrow().is_none()));
    }

    #[test]
    fn host_kernel_connection_fallback_outlives_thread_local_guard() {
        let _lock = host_kernel_fallback_test_guard();
        clear_host_kernel_fallbacks_for_test();
        {
            let _guard = enter_host_kernel_connection(connection("async-plugin"));
            assert_eq!(
                HOST_KERNEL_CONNECTION.with(|slot| slot.borrow().clone()),
                Some(connection("async-plugin")),
            );
        }

        assert!(HOST_KERNEL_CONNECTION.with(|slot| slot.borrow().is_none()));
        assert_eq!(
            host_kernel_connection_fallback(),
            Some(connection("async-plugin")),
        );
    }

    #[test]
    fn host_kernel_client_factory_fallback_outlives_thread_local_guard() {
        let _lock = host_kernel_fallback_test_guard();
        clear_host_kernel_fallbacks_for_test();
        let factory: KernelClientFactory = Arc::new(|| Box::pin(async { unreachable!() }));
        let expected = Arc::as_ptr(&factory);

        {
            let _guard = enter_host_kernel_client_factory(Arc::clone(&factory));
            let current = HOST_KERNEL_CLIENT_FACTORY.with(|slot| slot.borrow().clone());
            assert!(current.is_some());
        }

        assert!(HOST_KERNEL_CLIENT_FACTORY.with(|slot| slot.borrow().is_none()));
        let fallback = host_kernel_client_factory_fallback().expect("fallback factory is retained");
        assert!(std::ptr::addr_eq(Arc::as_ptr(&fallback), expected));
    }

    // ── Plugin identity: attribution and forgery ─────────────────────────

    fn caller_negotiated(supported: bool) -> bmux_ipc::NegotiatedProtocol {
        let mut capabilities = vec![bmux_ipc::CORE_CAPABILITY_SERVICE_INVOCATION.to_string()];
        if supported {
            capabilities.push(bmux_ipc::CAPABILITY_SERVICE_CALLER_PLUGIN_V1.to_string());
        }
        bmux_ipc::NegotiatedProtocol {
            wire_epoch: 0,
            revision: 0,
            capabilities,
        }
    }

    fn whoami_request() -> bmux_plugin_sdk::HostServiceRequest<'static> {
        bmux_plugin_sdk::HostServiceRequest::new(
            "test.whoami",
            ServiceKind::Query,
            "whoami/v1",
            "read",
            b"payload",
        )
    }

    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn command_route_attributes_service_calls_to_the_admitted_caller() {
        let (instance, activation, invocation) = selected_effect_scope();
        let (dispatch, _owner, mut requests) = CommandDispatch::channel();
        let caller = bmux_plugin::PluginId::new("example.native").unwrap();
        let worker = {
            let scope = invocation.clone();
            switchy_async::task::spawn_blocking(move || {
                dispatch.invoke(&scope, Some(&caller), &whoami_request())?;
                dispatch.invoke(&scope, None, &whoami_request())
            })
        };
        let mut seen = Vec::new();
        for _ in 0..2 {
            let request = requests.recv().await.expect("dispatched request");
            seen.push((
                request.wire_request(Some(&caller_negotiated(true))),
                request.wire_request(Some(&caller_negotiated(false))),
                request.wire_request(None),
            ));
            request.respond(Ok(bmux_ipc::Response::Ok(
                bmux_ipc::ResponsePayload::ServiceInvoked {
                    payload: Vec::new(),
                },
            )));
        }
        worker.await.unwrap().unwrap();
        let plain = |request: &bmux_ipc::Request| matches!(request, bmux_ipc::Request::InvokeService { capability, .. } if capability == "test.whoami");
        // Attributed only to peers that negotiated caller attribution.
        let (negotiated, unsupported, unknown) = &seen[0];
        assert!(
            matches!(negotiated, bmux_ipc::Request::InvokeServiceAsPlugin { caller_plugin_id, capability, payload, .. }
                if caller_plugin_id == "example.native" && capability == "test.whoami" && payload == b"payload"),
            "{negotiated:?}"
        );
        assert!(plain(unsupported) && plain(unknown));
        // A host-originated route carries no plugin identity at all.
        let (negotiated, unsupported, unknown) = &seen[1];
        assert!(plain(negotiated) && plain(unsupported) && plain(unknown));
        retire_selected_effect_scope(instance, activation, invocation).await;
    }

    #[test]
    fn plugins_cannot_forge_identity_through_the_bridge() {
        let forged = bmux_ipc::encode(&bmux_ipc::Request::InvokeServiceAsPlugin {
            caller_plugin_id: "plugin.victim".into(),
            capability: "test.whoami".into(),
            kind: bmux_ipc::InvokeServiceKind::Query,
            interface_id: "whoami/v1".into(),
            operation: "read".into(),
            payload: Vec::new(),
        })
        .unwrap();
        assert_eq!(bridge_response_payload(&forged), Err(2));
    }

    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn plugins_cannot_forge_identity_through_the_kernel_port() {
        let directory = private_scope_directory();
        let server = BmuxServer::new(bmux_ipc::IpcEndpoint::unix_socket(
            directory.path().join("s"),
        ));
        let authority = AuthenticatedServiceInvocation::new(server.host_service_context());
        let (instance, activation, invocation) = selected_effect_scope();
        let scope = invocation.clone();
        let forged = bmux_ipc::encode(&bmux_ipc::Request::InvokeServiceAsPlugin {
            caller_plugin_id: "plugin.victim".into(),
            capability: "test.whoami".into(),
            kind: bmux_ipc::InvokeServiceKind::Query,
            interface_id: "whoami/v1".into(),
            operation: "read".into(),
            payload: Vec::new(),
        })
        .unwrap();
        let error = switchy_async::task::spawn_blocking(move || {
            bmux_plugin::InvocationKernelDispatch::execute(&authority, &scope, &forged)
        })
        .await
        .unwrap()
        .expect_err("identity assertion must be refused");
        assert!(error.to_string().contains("caller identity"), "{error}");
        retire_selected_effect_scope(instance, activation, invocation).await;
    }

    #[switchy_async::test]
    async fn current_stream_provenance_fast_path_bypasses_selected_executor_slots() {
        use bmux_plugin::InvocationKernelDispatch;

        let directory = private_scope_directory();
        let server = BmuxServer::new(bmux_ipc::IpcEndpoint::unix_socket(
            directory.path().join("s"),
        ));
        let authority = AuthenticatedServiceInvocation::new(server.host_service_context());
        let (instance, activation, invocation) = selected_effect_scope();
        // Saturate every selected executor slot AND execute on a current-thread
        // runtime where synchronous dispatch_selected_request_typed would reject.
        let (slots, held) = full_selected_slots(0);
        let authority = authority.with_selected_slots(&slots);
        assert_eq!(
            switchy_async::runtime::Handle::current().runtime_flavor(),
            switchy_async::RuntimeFlavor::CurrentThread
        );

        assert_eq!(
            authority.stream_origin(&invocation).unwrap(),
            bmux_ipc::StreamProvenance::HostInternal
        );

        let encoded = bmux_ipc::encode(&bmux_ipc::Request::CurrentStreamProvenance).unwrap();
        let direct_response = authority
            .execute_response_scoped(&invocation, &encoded)
            .unwrap();
        assert_eq!(
            direct_response,
            bmux_ipc::ResponsePayload::CurrentStreamProvenance {
                provenance: bmux_ipc::StreamProvenance::HostInternal,
            }
        );

        let kernel_bytes = authority.execute(&invocation, &encoded).unwrap();
        let kernel_payload: bmux_ipc::ResponsePayload = bmux_ipc::decode(&kernel_bytes).unwrap();
        assert_eq!(
            kernel_payload,
            bmux_ipc::ResponsePayload::CurrentStreamProvenance {
                provenance: bmux_ipc::StreamProvenance::HostInternal,
            }
        );

        // Cancellation and closed scopes must still fail closed.
        let cancelled = authority.clone();
        cancelled.cancellation.cancel();
        assert!(cancelled.stream_origin(&invocation).is_err());
        assert!(cancelled.execute(&invocation, &encoded).is_err());

        drop(held);
        invocation.close().unwrap();
        assert!(authority.stream_origin(&invocation).is_err());
        assert!(authority.execute(&invocation, &encoded).is_err());
        retire_selected_effect_scope(instance, activation, invocation).await;
    }

    /// The pane runtime's route in a host that runs every bundled plugin (loaded, not
    /// activated), with what the host tells them.
    #[cfg(feature = "bundled-plugin-pane-runtime")]
    fn bundled_pane_runtime_route(
        server: &BmuxServer,
        root: &std::path::Path,
        owner: crate::runtime_owner::RuntimeOwner,
    ) -> (ProviderRoute, super::super::plugin_runtime::LivePlugin) {
        let config = BmuxConfig::default();
        let paths = ConfigPaths::new(
            root.join("config"),
            root.join("runtime"),
            root.join("data"),
            root.join("state"),
        );
        let registry =
            super::super::plugin_runtime::scan_available_plugins(&config, &paths).unwrap();
        let loading = super::super::plugin_runtime::PluginLoading::new(
            super::super::plugin_runtime::HostSelection {
                registrations: server.activation_registrations(),
                recording: None,
            },
            BTreeMap::new(),
            Some(owner),
        );
        let live = super::super::plugin_runtime::LivePlugins::new(
            super::super::plugin_runtime::load_enabled_plugins(
                &config, &paths, &registry, &loading,
            )
            .unwrap(),
        );
        let facts = HostFacts::new(&config, &paths, &registry, None).unwrap();
        let route = ProviderRoute(Arc::new(ProviderRouteData {
            live,
            facts: super::super::plugin_runtime::LiveFacts::new(facts),
            plugin_id: "bmux.pane_runtime".into(),
        }));
        let instance = route.instance().unwrap();
        (route, instance)
    }

    /// A service context is built for every call, each keystroke among them: it shares what
    /// the host tells its plugins instead of copying a list of every bundled plugin's services
    /// and settings.
    #[cfg(feature = "bundled-plugin-pane-runtime")]
    #[test]
    fn a_dispatch_shares_the_hosts_facts() {
        let runtime = switchy_async::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let driver = crate::runtime_owner::RuntimeDriver::new(runtime).unwrap();
        let handle = driver.owner().handle().clone();
        let _entered = handle.enter();
        let directory = private_scope_directory();
        let server = BmuxServer::new(bmux_ipc::IpcEndpoint::unix_socket(
            directory.path().join("s"),
        ));
        let (route, instance) =
            bundled_pane_runtime_route(&server, directory.path(), driver.owner());
        let (context, _) = route
            .context(
                &instance,
                bmux_server::ServiceRoute {
                    capability: "bmux.panes.write".into(),
                    kind: InvokeServiceKind::Command,
                    interface_id: "pane-runtime-commands".into(),
                    operation: "pane-direct-input".into(),
                },
                &server.host_service_context(),
                b"x".to_vec(),
            )
            .unwrap();
        let facts = route.0.facts.get();
        assert!(facts.services.len() > 1 && facts.enabled_plugins.len() > 1);
        assert!(Arc::ptr_eq(&context.services, &facts.services));
        assert!(Arc::ptr_eq(
            &context.available_capabilities,
            &facts.capability_names
        ));
        assert!(Arc::ptr_eq(
            &context.enabled_plugins,
            &facts.enabled_plugins
        ));
        assert!(Arc::ptr_eq(
            &context.plugin_search_roots,
            &facts.plugin_search_roots
        ));
        assert!(Arc::ptr_eq(
            &context.plugin_settings_map,
            &facts.plugin_settings_map
        ));
        assert!(Arc::ptr_eq(
            &context.required_capabilities,
            &instance.required_capabilities
        ));
        assert!(Arc::ptr_eq(
            &context.provided_capabilities,
            &instance.provided_capabilities
        ));
    }

    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn invoke_service_async_bypasses_selected_slots_and_preserves_deadlines_and_errors() {
        let directory = private_scope_directory();
        let server = BmuxServer::new(bmux_ipc::IpcEndpoint::unix_socket(
            directory.path().join("s"),
        ));
        server
            .register_service_handler(
                "test.fast",
                InvokeServiceKind::Query,
                "fast/v1",
                "echo",
                |_, context, payload| async move {
                    let caller = context.caller_plugin_id().unwrap_or("none");
                    let mut out = caller.as_bytes().to_vec();
                    out.push(b':');
                    out.extend_from_slice(&payload);
                    Ok(out)
                },
            )
            .unwrap();
        server
            .register_service_handler(
                "test.fail",
                InvokeServiceKind::Query,
                "fail/v1",
                "boom",
                |_, _, _| async { Err(bmux_error::err!("intentional failure")) },
            )
            .unwrap();
        let (release, held_rx) = switchy_async::sync::oneshot::channel::<()>();
        let held_rx = Arc::new(Mutex::new(Some(held_rx)));
        server
            .register_service_handler(
                "test.hang",
                InvokeServiceKind::Query,
                "hang/v1",
                "wait",
                move |_, _, _| {
                    let rx = held_rx.lock().unwrap().take();
                    async move {
                        if let Some(rx) = rx {
                            let _ = rx.await;
                        }
                        Ok(vec![1])
                    }
                },
            )
            .unwrap();

        let caller = bmux_plugin::PluginId::new("test.caller").unwrap();
        let (instance, activation, invocation) = selected_effect_scope();
        let authority = AuthenticatedServiceInvocation::new(server.host_service_context());

        // Hold all SelectedRequestExecutor slots: direct async dispatch must not touch them.
        let (slots, held_slots) = full_selected_slots(0);
        let authority = authority.with_selected_slots(&slots);
        let reply = authority
            .invoke_service_async(
                invocation.try_admit().unwrap(),
                &caller,
                "test.fast".into(),
                InvokeServiceKind::Query,
                "fast/v1".into(),
                "echo".into(),
                b"ping".to_vec(),
                None,
            )
            .await
            .unwrap();
        assert_eq!(reply, b"test.caller:ping");

        // Error propagation.
        let err = authority
            .invoke_service_async(
                invocation.try_admit().unwrap(),
                &caller,
                "test.fail".into(),
                InvokeServiceKind::Query,
                "fail/v1".into(),
                "boom".into(),
                Vec::new(),
                None,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("intentional failure"), "{err}");

        // Cancellation rejects before dispatch.
        let cancelled = authority.clone();
        cancelled.cancellation.cancel();
        assert!(
            cancelled
                .invoke_service_async(
                    invocation.try_admit().unwrap(),
                    &caller,
                    "test.fast".into(),
                    InvokeServiceKind::Query,
                    "fast/v1".into(),
                    "echo".into(),
                    Vec::new(),
                    None,
                )
                .await
                .is_err()
        );

        // Deadline + grace timeout on hung call, with admission retained until settlement.
        let deadline = switchy_time::instant_now() + std::time::Duration::from_millis(50);
        let timed_authority = AuthenticatedServiceInvocation::new(
            server
                .host_service_context()
                .with_request_deadline(Some(deadline)),
        )
        .with_selected_slots(&slots);
        let started = switchy_time::instant_now();
        let timeout_err = timed_authority
            .invoke_service_async(
                invocation.try_admit().unwrap(),
                &caller,
                "test.hang".into(),
                InvokeServiceKind::Query,
                "hang/v1".into(),
                "wait".into(),
                Vec::new(),
                None,
            )
            .await
            .unwrap_err();
        assert!(switchy_time::instant_now().saturating_duration_since(started) < HOST_SLOT_WAIT);
        assert!(
            matches!(timeout_err, bmux_plugin_sdk::PluginError::HostTimeout { ref details } if details.contains("hang/v1.wait unconfirmed")),
            "{timeout_err:?}"
        );
        // Admission stays alive while the hung effect is still running.
        assert_effect_drain_pending(&invocation);
        drop(release);
        drop(held_slots);
        retire_selected_effect_scope(instance, activation, invocation).await;
    }
}
