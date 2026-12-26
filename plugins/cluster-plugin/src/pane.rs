#![allow(clippy::wildcard_imports)] // Private domain modules share crate-private models.

use super::*;

use bmux_clients_plugin_api::clients_state as api_clients_state;
use bmux_pane_runtime_plugin_api::{
    attach_runtime_commands as api_attach_runtime_commands,
    pane_runtime_commands as api_pane_runtime_commands,
    pane_runtime_state as api_pane_runtime_state,
};
use bmux_plugin::prompt::PromptPort;
use bmux_plugin::{HostRuntimeApi, ServiceCaller};
use bmux_plugin_sdk::{StorageGetRequest, StorageSetRequest, TypedDispatchClient};
use bmux_sessions_plugin_api::sessions_state as api_sessions_state;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub id: switchy_uuid::Uuid,
    pub name: Option<String>,
    pub client_count: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneSummary {
    pub id: switchy_uuid::Uuid,
    pub index: u32,
    pub name: Option<String>,
    pub focused: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionSelector {
    ById(switchy_uuid::Uuid),
    ByName(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PaneSelector {
    ById(switchy_uuid::Uuid),
    ByIndex(u32),
    Active,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PaneSplitDirection {
    Vertical,
    Horizontal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCreateRequest {
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCreateResponse {
    pub id: switchy_uuid::Uuid,
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionListResponse {
    pub sessions: Vec<SessionSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSelectRequest {
    pub selector: SessionSelector,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSelectResponse {
    pub session_id: switchy_uuid::Uuid,
    pub attach_token: switchy_uuid::Uuid,
    pub expires_at_epoch_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneListRequest {
    pub session: Option<SessionSelector>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneListResponse {
    pub panes: Vec<PaneSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneLaunchCommand {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneLaunchRequest {
    pub session: Option<SessionSelector>,
    pub target: Option<PaneSelector>,
    pub direction: PaneSplitDirection,
    pub name: Option<String>,
    pub command: PaneLaunchCommand,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneLaunchResponse {
    pub id: switchy_uuid::Uuid,
    pub session_id: switchy_uuid::Uuid,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneCloseRequest {
    pub session: Option<SessionSelector>,
    pub target: Option<PaneSelector>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneCloseResponse {
    pub id: switchy_uuid::Uuid,
    pub session_id: switchy_uuid::Uuid,
    pub session_closed: bool,
}

/// `Sync`: a launch holds its caller across a prompt's await.
pub trait ClusterRuntimeOps: Sync {
    fn durable_mutation(&self) -> Result<crate::durable_storage::MutationGuard, String> {
        #[cfg(test)]
        {
            crate::durable_storage::mutation_at(None)
        }
        #[cfg(not(test))]
        {
            Err("cluster storage scope unavailable".into())
        }
    }
    /// Aliases of the hosts this machine has paired with: the only cluster member
    /// endpoints.
    fn saved_hosts(
        &self,
    ) -> impl std::future::Future<Output = Result<BTreeSet<String>, String>> + Send;
    /// A read-only check of one saved host over the paired transport.
    fn probe_member(
        &self,
        probe: HealthProbe,
        target: &str,
    ) -> impl std::future::Future<Output = Result<(), String>> + Send;
    fn storage_get(
        &self,
        request: &StorageGetRequest,
    ) -> Result<bmux_plugin_sdk::StorageGetResponse, String>;
    fn storage_set(&self, request: &StorageSetRequest) -> Result<(), String>;
}

impl<T: HostRuntimeApi + Sync> ClusterRuntimeOps for T {
    fn durable_mutation(&self) -> Result<crate::durable_storage::MutationGuard, String> {
        let connection = self
            .host_connection()
            .ok_or("cluster storage scope unavailable")?;
        crate::durable_storage::configure(&connection.data_dir)?;
        crate::durable_storage::mutation_at(Some(
            &std::path::Path::new(&connection.data_dir).join("plugin-storage"),
        ))
    }
    async fn saved_hosts(&self) -> Result<BTreeSet<String>, String> {
        crate::endpoint::saved_hosts(self)
            .await
            .map(|hosts| hosts.into_iter().map(|host| host.alias).collect())
    }

    async fn probe_member(&self, probe: HealthProbe, target: &str) -> Result<(), String> {
        // Connections owns target resolution and authorization; a denial
        // must never trigger a local fallback or a retry.
        crate::endpoint::probe_saved_host(self, probe, target).await
    }

    fn storage_get(
        &self,
        request: &StorageGetRequest,
    ) -> Result<bmux_plugin_sdk::StorageGetResponse, String> {
        HostRuntimeApi::storage_get(self, request).map_err(|error| error.to_string())
    }

    fn storage_set(&self, request: &StorageSetRequest) -> Result<(), String> {
        HostRuntimeApi::storage_set(self, request).map_err(|error| error.to_string())
    }
}

type LaunchResult<T> = Result<T, String>;

/// What a cluster launch needs from its host. Every call is awaited, so a
/// launch an attachment started can run after its command returned, over the
/// attachment's captured async route ([`AttachedLaunch`]), and wait for a
/// person's answer in between.
pub trait LaunchOps: Sync {
    fn durable_mutation(&self) -> LaunchResult<crate::durable_storage::MutationGuard>;
    /// A read-only check of one saved host over the paired transport.
    fn probe_member(
        &self,
        probe: HealthProbe,
        target: &str,
    ) -> impl std::future::Future<Output = LaunchResult<()>> + Send;
    fn session_list(
        &self,
    ) -> impl std::future::Future<Output = LaunchResult<SessionListResponse>> + Send;
    fn session_create(
        &self,
        request: &SessionCreateRequest,
    ) -> impl std::future::Future<Output = LaunchResult<SessionCreateResponse>> + Send;
    fn session_select(
        &self,
        request: &SessionSelectRequest,
    ) -> impl std::future::Future<Output = LaunchResult<SessionSelectResponse>> + Send;
    fn pane_list(
        &self,
        request: &PaneListRequest,
    ) -> impl std::future::Future<Output = LaunchResult<PaneListResponse>> + Send;
    fn pane_launch(
        &self,
        request: &PaneLaunchRequest,
    ) -> impl std::future::Future<Output = LaunchResult<PaneLaunchResponse>> + Send;
    fn pane_close(
        &self,
        request: &PaneCloseRequest,
    ) -> impl std::future::Future<Output = LaunchResult<PaneCloseResponse>> + Send;
    /// Plugin storage is a host built-in, answered in process.
    fn read_storage(
        &self,
        request: &StorageGetRequest,
    ) -> LaunchResult<bmux_plugin_sdk::StorageGetResponse>;
    fn write_storage(&self, request: &StorageSetRequest) -> LaunchResult<()>;
}

/// A command or service context runs a launch through its own host route,
/// which answers each call before returning.
impl<T: HostRuntimeApi + Sync> LaunchOps for T {
    fn durable_mutation(&self) -> LaunchResult<crate::durable_storage::MutationGuard> {
        ClusterRuntimeOps::durable_mutation(self)
    }
    fn probe_member(
        &self,
        probe: HealthProbe,
        target: &str,
    ) -> impl std::future::Future<Output = LaunchResult<()>> + Send {
        ClusterRuntimeOps::probe_member(self, probe, target)
    }
    fn session_list(
        &self,
    ) -> impl std::future::Future<Output = LaunchResult<SessionListResponse>> + Send {
        let mut client = dispatch_client(self);
        async move { session_list(&mut client).await }
    }
    fn session_create(
        &self,
        request: &SessionCreateRequest,
    ) -> impl std::future::Future<Output = LaunchResult<SessionCreateResponse>> + Send {
        let mut client = dispatch_client(self);
        let request = request.clone();
        async move { session_create(&mut client, &request).await }
    }
    fn session_select(
        &self,
        request: &SessionSelectRequest,
    ) -> impl std::future::Future<Output = LaunchResult<SessionSelectResponse>> + Send {
        let mut client = dispatch_client(self);
        let request = request.clone();
        async move { session_select(&mut client, &request).await }
    }
    fn pane_list(
        &self,
        request: &PaneListRequest,
    ) -> impl std::future::Future<Output = LaunchResult<PaneListResponse>> + Send {
        let mut client = dispatch_client(self);
        let request = request.clone();
        async move { pane_list(&mut client, &request).await }
    }
    fn pane_launch(
        &self,
        request: &PaneLaunchRequest,
    ) -> impl std::future::Future<Output = LaunchResult<PaneLaunchResponse>> + Send {
        let mut client = dispatch_client(self);
        let request = request.clone();
        async move { pane_launch(&mut client, &request).await }
    }
    fn pane_close(
        &self,
        request: &PaneCloseRequest,
    ) -> impl std::future::Future<Output = LaunchResult<PaneCloseResponse>> + Send {
        let mut client = dispatch_client(self);
        let request = request.clone();
        async move { pane_close(&mut client, &request).await }
    }
    fn read_storage(
        &self,
        request: &StorageGetRequest,
    ) -> LaunchResult<bmux_plugin_sdk::StorageGetResponse> {
        ClusterRuntimeOps::storage_get(self, request)
    }
    fn write_storage(&self, request: &StorageSetRequest) -> LaunchResult<()> {
        ClusterRuntimeOps::storage_set(self, request)
    }
}

/// A launch an attachment started, after its command returned: sessions,
/// panes and member probes go over the attachment's captured async route
/// (under the attachment's identity), and plugin storage and the durable
/// mutation lock through the host services of the attachment's kept
/// activation, which serves this plugin's storage in process.
pub struct AttachedLaunch {
    route: bmux_plugin::AsyncServiceClient,
    host: switchy_thread::sync::Arc<bmux_plugin::TypedServiceCaller>,
}

impl AttachedLaunch {
    #[must_use]
    pub const fn new(
        route: bmux_plugin::AsyncServiceClient,
        host: switchy_thread::sync::Arc<bmux_plugin::TypedServiceCaller>,
    ) -> Self {
        Self { route, host }
    }
}

impl LaunchOps for AttachedLaunch {
    fn durable_mutation(&self) -> LaunchResult<crate::durable_storage::MutationGuard> {
        ClusterRuntimeOps::durable_mutation(&*self.host)
    }
    fn probe_member(
        &self,
        probe: HealthProbe,
        target: &str,
    ) -> impl std::future::Future<Output = LaunchResult<()>> + Send {
        let mut route = self.route.clone();
        let target = target.to_owned();
        async move { crate::endpoint::probe_saved_host_via(&mut route, probe, &target).await }
    }
    fn session_list(
        &self,
    ) -> impl std::future::Future<Output = LaunchResult<SessionListResponse>> + Send {
        let mut route = self.route.clone();
        async move { session_list(&mut route).await }
    }
    fn session_create(
        &self,
        request: &SessionCreateRequest,
    ) -> impl std::future::Future<Output = LaunchResult<SessionCreateResponse>> + Send {
        let mut route = self.route.clone();
        let request = request.clone();
        async move { session_create(&mut route, &request).await }
    }
    fn session_select(
        &self,
        request: &SessionSelectRequest,
    ) -> impl std::future::Future<Output = LaunchResult<SessionSelectResponse>> + Send {
        let mut route = self.route.clone();
        let request = request.clone();
        async move { session_select(&mut route, &request).await }
    }
    fn pane_list(
        &self,
        request: &PaneListRequest,
    ) -> impl std::future::Future<Output = LaunchResult<PaneListResponse>> + Send {
        let mut route = self.route.clone();
        let request = request.clone();
        async move { pane_list(&mut route, &request).await }
    }
    fn pane_launch(
        &self,
        request: &PaneLaunchRequest,
    ) -> impl std::future::Future<Output = LaunchResult<PaneLaunchResponse>> + Send {
        let mut route = self.route.clone();
        let request = request.clone();
        async move { pane_launch(&mut route, &request).await }
    }
    fn pane_close(
        &self,
        request: &PaneCloseRequest,
    ) -> impl std::future::Future<Output = LaunchResult<PaneCloseResponse>> + Send {
        let mut route = self.route.clone();
        let request = request.clone();
        async move { pane_close(&mut route, &request).await }
    }
    fn read_storage(
        &self,
        request: &StorageGetRequest,
    ) -> LaunchResult<bmux_plugin_sdk::StorageGetResponse> {
        ClusterRuntimeOps::storage_get(&*self.host, request)
    }
    fn write_storage(&self, request: &StorageSetRequest) -> LaunchResult<()> {
        ClusterRuntimeOps::storage_set(&*self.host, request)
    }
}

const fn dispatch_client<C: ServiceCaller + Sync + ?Sized>(
    caller: &C,
) -> bmux_plugin::ServiceCallerDispatchClient<'_, C> {
    bmux_plugin::ServiceCallerDispatchClient::new_async(caller)
}

pub fn typed_service_error(operation: &'static str, err: impl std::fmt::Display) -> String {
    format!("{operation} failed: {err}")
}

fn session_selector_to_api(selector: &SessionSelector) -> api_sessions_state::SessionSelector {
    match selector {
        SessionSelector::ById(id) => api_sessions_state::SessionSelector {
            id: Some(*id),
            name: None,
        },
        SessionSelector::ByName(name) => api_sessions_state::SessionSelector {
            id: None,
            name: Some(name.clone()),
        },
    }
}

fn session_selector_to_attach_api(
    selector: &SessionSelector,
) -> api_attach_runtime_commands::SessionSelector {
    match selector {
        SessionSelector::ById(id) => api_attach_runtime_commands::SessionSelector {
            id: Some(*id),
            name: None,
        },
        SessionSelector::ByName(name) => api_attach_runtime_commands::SessionSelector {
            id: None,
            name: Some(name.clone()),
        },
    }
}

async fn session_list(client: &mut impl TypedDispatchClient) -> LaunchResult<SessionListResponse> {
    let sessions = api_sessions_state::client::list_sessions(client)
        .await
        .map_err(|err| typed_service_error("sessions-state/list-sessions", err))?
        .into_iter()
        .map(|session| SessionSummary {
            id: session.id,
            name: session.name,
            client_count: session.client_count,
        })
        .collect();
    Ok(SessionListResponse { sessions })
}

async fn session_create(
    client: &mut impl TypedDispatchClient,
    request: &SessionCreateRequest,
) -> LaunchResult<SessionCreateResponse> {
    let result =
        api_pane_runtime_commands::client::new_session_with_runtime(client, request.name.clone())
            .await
            .map_err(|err| {
                typed_service_error("pane-runtime-commands/new-session-with-runtime", err)
            })?;
    let ack = result.map_err(|err| format!("new-session-with-runtime failed: {err:?}"))?;
    Ok(SessionCreateResponse {
        id: ack.session_id,
        name: request.name.clone(),
    })
}

async fn session_select(
    client: &mut impl TypedDispatchClient,
    request: &SessionSelectRequest,
) -> LaunchResult<SessionSelectResponse> {
    let result = api_attach_runtime_commands::client::attach_session(
        client,
        session_selector_to_attach_api(&request.selector),
        true,
    )
    .await
    .map_err(|err| typed_service_error("attach-runtime-commands/attach-session", err))?;
    let grant = result.map_err(|err| format!("attach-session failed: {err:?}"))?;
    Ok(SessionSelectResponse {
        session_id: grant.session_id,
        attach_token: grant.token,
        expires_at_epoch_ms: grant.expires_epoch_ms,
    })
}

async fn resolve_session_uuid(
    client: &mut impl TypedDispatchClient,
    selector: Option<&SessionSelector>,
) -> LaunchResult<switchy_uuid::Uuid> {
    match selector {
        Some(SessionSelector::ById(id)) => Ok(*id),
        Some(named @ SessionSelector::ByName(_)) => {
            let result =
                api_sessions_state::client::get_session(client, session_selector_to_api(named))
                    .await
                    .map_err(|err| typed_service_error("sessions-state/get-session", err))?;
            result
                .map(|session| session.id)
                .map_err(|err| format!("session selector did not resolve: {err:?}"))
        }
        None => {
            let result = api_clients_state::client::current_client(client)
                .await
                .map_err(|err| typed_service_error("clients-state/current-client", err))?;
            result
                .map_err(|err| format!("current client unavailable: {err:?}"))?
                .selected_session_id
                .ok_or_else(|| "current client has no selected session".to_string())
        }
    }
}

async fn pane_list(
    client: &mut impl TypedDispatchClient,
    request: &PaneListRequest,
) -> LaunchResult<PaneListResponse> {
    let session_id = match request.session.as_ref() {
        Some(selector) => Some(resolve_session_uuid(client, Some(selector)).await?),
        None => None,
    };
    let result = api_pane_runtime_state::client::list_panes(client, session_id)
        .await
        .map_err(|err| typed_service_error("pane-runtime-state/list-panes", err))?;
    let panes = result
        .map_err(|err| format!("list-panes failed: {err:?}"))?
        .panes
        .into_iter()
        .enumerate()
        .map(|(index, pane)| PaneSummary {
            id: pane.id,
            index: u32::try_from(index).unwrap_or(0),
            name: pane.name,
            focused: pane.focused,
        })
        .collect();
    Ok(PaneListResponse { panes })
}

fn pane_target_uuid(selector: Option<&PaneSelector>) -> Option<switchy_uuid::Uuid> {
    selector.and_then(|selector| match selector {
        PaneSelector::ById(id) => Some(*id),
        PaneSelector::ByIndex(_) | PaneSelector::Active => None,
    })
}

const fn split_direction_name(direction: PaneSplitDirection) -> &'static str {
    match direction {
        PaneSplitDirection::Horizontal => "horizontal",
        PaneSplitDirection::Vertical => "vertical",
    }
}

async fn pane_launch(
    client: &mut impl TypedDispatchClient,
    request: &PaneLaunchRequest,
) -> LaunchResult<PaneLaunchResponse> {
    let session_id = resolve_session_uuid(client, request.session.as_ref()).await?;
    let target = pane_target_uuid(request.target.as_ref());
    let result = api_pane_runtime_commands::client::launch_pane(
        client,
        session_id,
        target,
        split_direction_name(request.direction).to_string(),
        50,
        request.name.clone(),
        request.command.program.clone(),
        request.command.args.clone(),
        request.command.cwd.clone(),
    )
    .await
    .map_err(|err| typed_service_error("pane-runtime-commands/launch-pane", err))?;
    let ack = result.map_err(|err| format!("launch-pane failed: {err:?}"))?;
    Ok(PaneLaunchResponse {
        id: ack.pane_id,
        session_id: ack.session_id,
    })
}

async fn pane_close(
    client: &mut impl TypedDispatchClient,
    request: &PaneCloseRequest,
) -> LaunchResult<PaneCloseResponse> {
    let session_id = resolve_session_uuid(client, request.session.as_ref()).await?;
    let target = pane_target_uuid(request.target.as_ref());
    let result = api_pane_runtime_commands::client::close_pane(client, session_id, target)
        .await
        .map_err(|err| typed_service_error("pane-runtime-commands/close-pane", err))?;
    let ack = result.map_err(|err| format!("close-pane failed: {err:?}"))?;
    Ok(PaneCloseResponse {
        id: ack.pane_id,
        session_id: ack.session_id,
        session_closed: false,
    })
}

#[derive(Debug, Clone)]
pub struct ClusterPaneNewArgs {
    pub host: String,
    pub name: Option<String>,
}

#[derive(Debug, Clone)]
pub enum PaneRetryRef {
    Active,
    Index(u32),
    Name(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryFailurePolicy {
    Abort,
    Continue,
    Prompt,
}

#[derive(Debug, Clone)]
pub struct ClusterPaneRetryArgs {
    pub pane: PaneRetryRef,
    pub on_failure: RetryFailurePolicy,
    pub retries: u32,
}

#[derive(Debug, Clone)]
pub struct ClusterPaneMoveArgs {
    pub pane: PaneRetryRef,
    pub host: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClusterPaneBinding {
    pub target: String,
    pub cluster: Option<String>,
    pub source: String,
    #[serde(default)]
    pub state: ClusterConnectionState,
    #[serde(default)]
    pub retry_count: u32,
    #[serde(default)]
    pub last_error: Option<String>,
    pub updated_at_unix_ms: u64,
}

pub async fn execute_cluster_pane_new(
    caller: &impl LaunchOps,
    args: ClusterPaneNewArgs,
) -> Result<ClusterCommandPaneMutationResponse, String> {
    let host = args.host.as_str();
    probe_launch_target(caller, host, HealthProbe::Test)
        .await
        .map_err(|error| format!("target '{host}' is not ready: {error}"))?;

    let pane_name = args.name.or_else(|| Some(format!("host:{host}")));
    let response = caller
        .pane_launch(&PaneLaunchRequest {
            session: None,
            target: None,
            direction: PaneSplitDirection::Vertical,
            name: pane_name,
            command: PaneLaunchCommand {
                program: "bmux".to_string(),
                args: vec![
                    "connect".to_string(),
                    host.to_string(),
                    "--reconnect-forever".to_string(),
                ],
                cwd: None,
                env: BTreeMap::from([("BMUX_CLUSTER_TARGET".to_string(), host.to_string())]),
            },
        })
        .await
        .map_err(|error| format!("failed to create cluster pane for '{host}': {error}"))?;

    let binding = ClusterPaneBinding {
        target: host.to_string(),
        cluster: None,
        source: "new".to_string(),
        state: ClusterConnectionState::Connecting,
        retry_count: 0,
        last_error: None,
        updated_at_unix_ms: now_unix_ms(),
    };
    set_cluster_pane_binding(caller, &response.id.to_string(), Some(&binding))?;
    append_cluster_connection_event(
        caller,
        ClusterConnectionEvent {
            ts_unix_ms: now_unix_ms(),
            pane_id: Some(response.id.to_string()),
            cluster: None,
            target: Some(host.to_string()),
            source: Some("new".to_string()),
            state: ClusterConnectionState::Connecting,
            message: "pane launched for reconnecting host session".to_string(),
        },
    )?;
    let mut binding = binding;
    let _ = verify_launched_binding(
        caller,
        None,
        &response.id.to_string(),
        &mut binding,
        RetryFailurePolicy::Continue,
        0,
    )
    .await?;

    Ok(ClusterCommandPaneMutationResponse {
        target: host.to_string(),
        old_pane_id: None,
        old_name: None,
        new_pane_id: response.id.to_string(),
        session_id: response.session_id.to_string(),
    })
}

/// `prompts` asks a person under the prompt failure policy.
pub async fn execute_cluster_pane_retry(
    caller: &impl LaunchOps,
    prompts: Option<&PromptPort>,
    args: &ClusterPaneRetryArgs,
) -> Result<ClusterCommandPaneMutationResponse, String> {
    let list = caller
        .pane_list(&PaneListRequest { session: None })
        .await
        .map_err(|error| format!("failed listing panes: {error}"))?;

    let pane = resolve_retry_pane(&list.panes, &args.pane)?;
    let pane_id_text = pane.id.to_string();
    let binding = mark_retry_started(
        caller,
        &pane_id_text,
        resolve_cluster_binding_for_pane(caller, pane)?,
    )?;
    run_retry_probe_with_policy(caller, prompts, &pane_id_text, &binding, args).await?;

    let launch = caller
        .pane_launch(&PaneLaunchRequest {
            session: None,
            target: Some(PaneSelector::ById(pane.id)),
            direction: PaneSplitDirection::Vertical,
            name: pane.name.clone().or_else(|| {
                Some(format_pane_name(
                    binding.cluster.as_deref(),
                    &binding.target,
                ))
            }),
            command: PaneLaunchCommand {
                program: "bmux".to_string(),
                args: vec![
                    "connect".to_string(),
                    binding.target.clone(),
                    "--reconnect-forever".to_string(),
                ],
                cwd: None,
                env: BTreeMap::from([("BMUX_CLUSTER_TARGET".to_string(), binding.target.clone())]),
            },
        })
        .await
        .map_err(|error| format!("failed relaunching pane for '{}': {error}", binding.target))?;

    let new_binding = ClusterPaneBinding {
        target: binding.target.clone(),
        cluster: binding.cluster.clone(),
        source: "retry".to_string(),
        state: ClusterConnectionState::Connecting,
        retry_count: binding.retry_count,
        last_error: None,
        updated_at_unix_ms: now_unix_ms(),
    };
    set_cluster_pane_binding(caller, &launch.id.to_string(), Some(&new_binding))?;
    append_cluster_connection_event(
        caller,
        ClusterConnectionEvent {
            ts_unix_ms: now_unix_ms(),
            pane_id: Some(launch.id.to_string()),
            cluster: new_binding.cluster.clone(),
            target: Some(binding.target.clone()),
            source: Some("retry".to_string()),
            state: ClusterConnectionState::Connecting,
            message: "retry launched replacement pane".to_string(),
        },
    )?;
    let mut new_binding = new_binding;
    let _ = verify_launched_binding(
        caller,
        prompts,
        &launch.id.to_string(),
        &mut new_binding,
        args.on_failure,
        args.retries,
    )
    .await?;

    caller
        .pane_close(&PaneCloseRequest {
            session: None,
            target: Some(PaneSelector::ById(pane.id)),
        })
        .await
        .map_err(|error| format!("failed closing old pane {}: {error}", pane.id))?;
    set_cluster_pane_binding(caller, &pane.id.to_string(), None)?;

    Ok(ClusterCommandPaneMutationResponse {
        target: binding.target,
        old_pane_id: Some(pane.id.to_string()),
        old_name: pane.name.clone(),
        new_pane_id: launch.id.to_string(),
        session_id: launch.session_id.to_string(),
    })
}

pub fn mark_retry_started(
    caller: &impl LaunchOps,
    pane_id: &str,
    mut binding: ClusterPaneBinding,
) -> Result<ClusterPaneBinding, String> {
    binding.source = "retry".to_string();
    binding.state = ClusterConnectionState::Retrying;
    binding.retry_count = binding.retry_count.saturating_add(1);
    binding.last_error = None;
    binding.updated_at_unix_ms = now_unix_ms();
    set_cluster_pane_binding(caller, pane_id, Some(&binding))?;
    append_cluster_connection_event(
        caller,
        ClusterConnectionEvent {
            ts_unix_ms: now_unix_ms(),
            pane_id: Some(pane_id.to_string()),
            cluster: binding.cluster.clone(),
            target: Some(binding.target.clone()),
            source: Some("retry".to_string()),
            state: ClusterConnectionState::Retrying,
            message: "retry started".to_string(),
        },
    )?;
    Ok(binding)
}

pub fn mark_retry_probe_failed(
    caller: &impl LaunchOps,
    pane_id: &str,
    binding: &ClusterPaneBinding,
    error: &str,
) -> String {
    let failed = ClusterPaneBinding {
        target: binding.target.clone(),
        cluster: binding.cluster.clone(),
        source: "retry".to_string(),
        state: ClusterConnectionState::Degraded,
        retry_count: binding.retry_count,
        last_error: Some(error.to_string()),
        updated_at_unix_ms: now_unix_ms(),
    };
    let _ = set_cluster_pane_binding(caller, pane_id, Some(&failed));
    let _ = append_cluster_connection_event(
        caller,
        ClusterConnectionEvent {
            ts_unix_ms: now_unix_ms(),
            pane_id: Some(pane_id.to_string()),
            cluster: failed.cluster,
            target: Some(failed.target),
            source: Some("retry".to_string()),
            state: ClusterConnectionState::Degraded,
            message: format!("retry health probe failed: {error}"),
        },
    );
    format!("target '{}' is not ready: {error}", binding.target)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryPromptDecision {
    Retry,
    Continue,
    Abort,
}

pub async fn run_retry_probe_with_policy(
    caller: &impl LaunchOps,
    prompts: Option<&PromptPort>,
    pane_id: &str,
    binding: &ClusterPaneBinding,
    args: &ClusterPaneRetryArgs,
) -> Result<(), String> {
    let mut remaining_retries = args.retries;
    loop {
        match probe_launch_target(caller, &binding.target, HealthProbe::Test).await {
            Ok(()) => return Ok(()),
            Err(error) => {
                let message = mark_retry_probe_failed(caller, pane_id, binding, &error);
                if remaining_retries > 0 {
                    remaining_retries -= 1;
                    let _ = append_cluster_connection_event(
                        caller,
                        ClusterConnectionEvent {
                            ts_unix_ms: now_unix_ms(),
                            pane_id: Some(pane_id.to_string()),
                            cluster: binding.cluster.clone(),
                            target: Some(binding.target.clone()),
                            source: Some("retry".to_string()),
                            state: ClusterConnectionState::Retrying,
                            message: format!(
                                "retrying health probe (remaining retries: {remaining_retries})"
                            ),
                        },
                    );
                    continue;
                }

                match args.on_failure {
                    RetryFailurePolicy::Abort => return Err(message),
                    RetryFailurePolicy::Continue => {
                        let _ = append_cluster_connection_event(
                            caller,
                            ClusterConnectionEvent {
                                ts_unix_ms: now_unix_ms(),
                                pane_id: Some(pane_id.to_string()),
                                cluster: binding.cluster.clone(),
                                target: Some(binding.target.clone()),
                                source: Some("retry".to_string()),
                                state: ClusterConnectionState::Degraded,
                                message: "continuing launch despite failed health probe"
                                    .to_string(),
                            },
                        );
                        return Ok(());
                    }
                    RetryFailurePolicy::Prompt => {
                        match prompt_retry_decision(prompts, &binding.target, &error)
                            .await
                            .unwrap_or(RetryPromptDecision::Abort)
                        {
                            RetryPromptDecision::Retry => {}
                            RetryPromptDecision::Continue => return Ok(()),
                            RetryPromptDecision::Abort => return Err(message),
                        }
                    }
                }
            }
        }
    }
}

pub async fn verify_launched_binding(
    caller: &impl LaunchOps,
    prompts: Option<&PromptPort>,
    pane_id: &str,
    binding: &mut ClusterPaneBinding,
    on_failure: RetryFailurePolicy,
    retries: u32,
) -> Result<Option<String>, String> {
    let mut retries_remaining = retries;
    loop {
        match probe_launch_target(caller, &binding.target, HealthProbe::Test).await {
            Ok(()) => {
                binding.state = ClusterConnectionState::Ready;
                binding.last_error = None;
                binding.updated_at_unix_ms = now_unix_ms();
                set_cluster_pane_binding(caller, pane_id, Some(binding))?;
                append_cluster_connection_event(
                    caller,
                    ClusterConnectionEvent {
                        ts_unix_ms: now_unix_ms(),
                        pane_id: Some(pane_id.to_string()),
                        cluster: binding.cluster.clone(),
                        target: Some(binding.target.clone()),
                        source: Some(binding.source.clone()),
                        state: ClusterConnectionState::Ready,
                        message: "post-launch health probe passed".to_string(),
                    },
                )?;
                return Ok(None);
            }
            Err(error) => {
                binding.state = ClusterConnectionState::Degraded;
                binding.last_error = Some(error.clone());
                binding.updated_at_unix_ms = now_unix_ms();
                set_cluster_pane_binding(caller, pane_id, Some(binding))?;
                let reason = format!("post-launch health probe failed: {error}");
                append_cluster_connection_event(
                    caller,
                    ClusterConnectionEvent {
                        ts_unix_ms: now_unix_ms(),
                        pane_id: Some(pane_id.to_string()),
                        cluster: binding.cluster.clone(),
                        target: Some(binding.target.clone()),
                        source: Some(binding.source.clone()),
                        state: ClusterConnectionState::Degraded,
                        message: reason.clone(),
                    },
                )?;
                if retries_remaining > 0 {
                    retries_remaining -= 1;
                    append_cluster_connection_event(
                        caller,
                        ClusterConnectionEvent {
                            ts_unix_ms: now_unix_ms(),
                            pane_id: Some(pane_id.to_string()),
                            cluster: binding.cluster.clone(),
                            target: Some(binding.target.clone()),
                            source: Some(binding.source.clone()),
                            state: ClusterConnectionState::Retrying,
                            message: format!(
                                "retrying post-launch health probe (remaining retries: {retries_remaining})"
                            ),
                        },
                    )?;
                    continue;
                }

                return match decide_failure_policy_action(
                    on_failure,
                    prompts,
                    &binding.target,
                    &reason,
                )
                .await
                {
                    RetryPromptDecision::Retry => {
                        retries_remaining = 0;
                        continue;
                    }
                    RetryPromptDecision::Continue => Ok(Some(reason)),
                    RetryPromptDecision::Abort => Err(reason),
                };
            }
        }
    }
}

pub async fn decide_failure_policy_action(
    policy: RetryFailurePolicy,
    prompts: Option<&PromptPort>,
    target: &str,
    error: &str,
) -> RetryPromptDecision {
    match policy {
        RetryFailurePolicy::Abort => RetryPromptDecision::Abort,
        RetryFailurePolicy::Continue => RetryPromptDecision::Continue,
        RetryFailurePolicy::Prompt => prompt_retry_decision(prompts, target, error)
            .await
            .unwrap_or(RetryPromptDecision::Abort),
    }
}

/// Ask a person whether to retry `target`, through the prompt port of the
/// activation running the command. `None` without a port (no attachment
/// serves this instance prompts) or when the prompt fails: the caller aborts.
pub async fn prompt_retry_decision(
    prompts: Option<&PromptPort>,
    target: &str,
    error: &str,
) -> Option<RetryPromptDecision> {
    let request = prompt::PromptRequest::single_select(
        format!("Retry host '{target}'?"),
        vec![
            prompt::PromptOption::new("retry", "Retry health probe"),
            prompt::PromptOption::new("continue", "Continue launch anyway"),
            prompt::PromptOption::new("abort", "Abort"),
        ],
    )
    .message(format!("{error}\nChoose retry behavior."))
    .submit_label("Apply")
    .cancel_label("Abort");

    let response = prompts?.request(request).await.ok()?;
    match response {
        prompt::PromptResponse::Submitted(prompt::PromptValue::Single(choice)) => {
            match choice.as_str() {
                "retry" => Some(RetryPromptDecision::Retry),
                "continue" => Some(RetryPromptDecision::Continue),
                _ => Some(RetryPromptDecision::Abort),
            }
        }
        prompt::PromptResponse::Submitted(_) => Some(RetryPromptDecision::Abort),
        prompt::PromptResponse::Cancelled | prompt::PromptResponse::RejectedBusy => {
            Some(RetryPromptDecision::Abort)
        }
    }
}

pub async fn execute_cluster_pane_move(
    caller: &impl LaunchOps,
    args: ClusterPaneMoveArgs,
) -> Result<ClusterCommandPaneMutationResponse, String> {
    let list = caller
        .pane_list(&PaneListRequest { session: None })
        .await
        .map_err(|error| format!("failed listing panes: {error}"))?;

    let pane = resolve_retry_pane(&list.panes, &args.pane)?;
    let previous_binding = resolve_cluster_binding_for_pane(caller, pane)?;
    probe_launch_target(caller, &args.host, HealthProbe::Test)
        .await
        .map_err(|error| format!("target '{}' is not ready: {error}", args.host))?;

    let pane_name = retarget_pane_name_with_cluster(
        pane.name.as_deref(),
        previous_binding.cluster.as_deref(),
        &args.host,
    );
    let launch = caller
        .pane_launch(&PaneLaunchRequest {
            session: None,
            target: Some(PaneSelector::ById(pane.id)),
            direction: PaneSplitDirection::Vertical,
            name: pane_name,
            command: PaneLaunchCommand {
                program: "bmux".to_string(),
                args: vec![
                    "connect".to_string(),
                    args.host.clone(),
                    "--reconnect-forever".to_string(),
                ],
                cwd: None,
                env: BTreeMap::from([("BMUX_CLUSTER_TARGET".to_string(), args.host.clone())]),
            },
        })
        .await
        .map_err(|error| format!("failed moving pane to '{}': {error}", args.host))?;

    let new_binding = ClusterPaneBinding {
        target: args.host.clone(),
        cluster: previous_binding.cluster,
        source: "move".to_string(),
        state: ClusterConnectionState::Connecting,
        retry_count: previous_binding.retry_count,
        last_error: None,
        updated_at_unix_ms: now_unix_ms(),
    };
    set_cluster_pane_binding(caller, &launch.id.to_string(), Some(&new_binding))?;
    append_cluster_connection_event(
        caller,
        ClusterConnectionEvent {
            ts_unix_ms: now_unix_ms(),
            pane_id: Some(launch.id.to_string()),
            cluster: new_binding.cluster.clone(),
            target: Some(args.host.clone()),
            source: Some("move".to_string()),
            state: ClusterConnectionState::Connecting,
            message: "move launched replacement pane".to_string(),
        },
    )?;
    let mut new_binding = new_binding;
    let _ = verify_launched_binding(
        caller,
        None,
        &launch.id.to_string(),
        &mut new_binding,
        RetryFailurePolicy::Continue,
        0,
    )
    .await?;

    caller
        .pane_close(&PaneCloseRequest {
            session: None,
            target: Some(PaneSelector::ById(pane.id)),
        })
        .await
        .map_err(|error| format!("failed closing old pane {}: {error}", pane.id))?;
    set_cluster_pane_binding(caller, &pane.id.to_string(), None)?;

    Ok(ClusterCommandPaneMutationResponse {
        target: args.host,
        old_pane_id: Some(pane.id.to_string()),
        old_name: pane.name.clone(),
        new_pane_id: launch.id.to_string(),
        session_id: launch.session_id.to_string(),
    })
}

pub fn parse_pane_retry_ref(raw: String) -> PaneRetryRef {
    if raw.eq_ignore_ascii_case("active") {
        PaneRetryRef::Active
    } else if let Ok(index) = raw.parse::<u32>() {
        PaneRetryRef::Index(index)
    } else {
        PaneRetryRef::Name(raw)
    }
}

pub fn resolve_retry_pane<'a>(
    panes: &'a [PaneSummary],
    pane_ref: &PaneRetryRef,
) -> Result<&'a PaneSummary, String> {
    match pane_ref {
        PaneRetryRef::Active => panes
            .iter()
            .find(|pane| pane.focused)
            .ok_or_else(|| "no active pane found".to_string()),
        PaneRetryRef::Index(index) => panes
            .iter()
            .find(|pane| pane.index == *index)
            .ok_or_else(|| format!("pane index '{index}' not found")),
        PaneRetryRef::Name(name) => panes
            .iter()
            .find(|pane| pane.name.as_deref() == Some(name.as_str()))
            .ok_or_else(|| format!("pane name '{name}' not found")),
    }
}

#[cfg(test)]
pub fn parse_cluster_target_from_pane_name(name: Option<&str>) -> Option<String> {
    let value = name?.trim();
    if value.is_empty() {
        return None;
    }
    let (_prefix, target) = value.split_once(':')?;
    let target = target.trim();
    if target.is_empty() {
        None
    } else {
        Some(target.to_string())
    }
}

pub fn parse_cluster_and_target_from_pane_name(
    name: Option<&str>,
) -> Option<(Option<String>, String)> {
    let value = name?.trim();
    if value.is_empty() {
        return None;
    }
    let (prefix, target) = value.split_once(':')?;
    let prefix = prefix.trim();
    let target = target.trim();
    if target.is_empty() {
        return None;
    }
    let cluster = if prefix.eq_ignore_ascii_case("host") || prefix.is_empty() {
        None
    } else {
        Some(prefix.to_string())
    };
    Some((cluster, target.to_string()))
}

pub fn format_pane_name(cluster: Option<&str>, target: &str) -> String {
    if let Some(cluster) = cluster
        && !cluster.trim().is_empty()
    {
        return format!("{}:{target}", cluster.trim());
    }
    format!("host:{target}")
}

pub fn retarget_pane_name_with_cluster(
    name: Option<&str>,
    cluster: Option<&str>,
    target: &str,
) -> Option<String> {
    if let Some(cluster) = cluster
        && !cluster.trim().is_empty()
    {
        return Some(format_pane_name(Some(cluster), target));
    }
    retarget_pane_name(name, target)
}

pub fn resolve_cluster_binding_for_pane(
    caller: &impl LaunchOps,
    pane: &PaneSummary,
) -> Result<ClusterPaneBinding, String> {
    let pane_id = pane.id.to_string();
    match get_cluster_pane_binding(caller, &pane_id) {
        Ok(Some(binding)) if !binding.target.trim().is_empty() => return Ok(binding),
        Ok(_) | Err(_) => {}
    }
    let (cluster, target) = parse_cluster_and_target_from_pane_name(pane.name.as_deref())
        .ok_or_else(|| {
            format!(
                "cannot infer cluster target from pane name {:?}; expected '<cluster>:<target>' or 'host:<target>'",
                pane.name
            )
        })?;
    Ok(ClusterPaneBinding {
        target,
        cluster,
        source: "name-fallback".to_string(),
        state: ClusterConnectionState::Degraded,
        retry_count: 0,
        last_error: Some("metadata missing; inferred from pane name".to_string()),
        updated_at_unix_ms: now_unix_ms(),
    })
}

pub fn retarget_pane_name(name: Option<&str>, target: &str) -> Option<String> {
    let current = name?.trim();
    if current.is_empty() {
        return Some(format!("host:{target}"));
    }
    if let Some((prefix, _)) = current.split_once(':') {
        return Some(format!("{}:{target}", prefix.trim()));
    }
    Some(format!("host:{target}"))
}

#[cfg(test)]
mod probe_authority_tests {
    use super::*;
    use bmux_connections_plugin_api::{
        connection_types::{ConnectionError, ServiceInvokeKind},
        connections_commands, hosting_state,
        hosting_types::HostingStatus,
        saved_host_types::SavedHost,
        saved_hosts_state,
    };
    use bmux_plugin_sdk::{Result as PluginResult, ServiceKind};
    use switchy_thread::sync::Mutex;

    const PINNED: &str = "pinned-host-key";

    /// How the saved host answers its hosting status.
    enum Answer {
        Status { endpoint_id: &'static str },
        Refused,
    }

    /// A port that knows one saved host, `fixture`, and records every call.
    struct ProbePort {
        answers: Mutex<Vec<Answer>>,
        invocations: Mutex<Vec<String>>,
        listings: Mutex<usize>,
    }

    impl ProbePort {
        fn new(answers: Vec<Answer>) -> Self {
            Self {
                answers: Mutex::new(answers),
                invocations: Mutex::new(Vec::new()),
                listings: Mutex::new(0),
            }
        }

        fn invoke(&self, payload: &[u8]) -> PluginResult<Vec<u8>> {
            let request: connections_commands::client::InvokeServiceRequest =
                bmux_plugin_sdk::decode_service_message(
                    bmux_plugin_sdk::service_contract::decode_for(
                        connections_commands::INTERFACE_ID.as_str(),
                        connections_commands::SERVICE_CONTRACT,
                        payload,
                    )?,
                )?;
            let invocation = request.invocation;
            // A health probe is one read-only, observe-class call: never a retry,
            // never a command.
            assert_eq!(invocation.kind, ServiceInvokeKind::InvokeQuery);
            assert_eq!(
                invocation.interface_id,
                hosting_state::INTERFACE_ID.as_str()
            );
            assert_eq!(invocation.operation, "status");
            let options = invocation.options.expect("probe options");
            assert_eq!(options.max_attempts, 1);
            self.invocations
                .lock()
                .unwrap()
                .push(invocation.target.clone());
            let answer = self.answers.lock().unwrap().remove(0);
            let result = match answer {
                Answer::Status { endpoint_id } => {
                    Ok(bmux_plugin_sdk::encode_service_message(&HostingStatus {
                        enabled: true,
                        source: "remote enable".into(),
                        endpoint_id: endpoint_id.into(),
                        bound_addrs: Vec::new(),
                        relay_mode: "disabled".into(),
                        relay: None,
                        relay_connected: false,
                        relay_latency_ms: None,
                        warning: None,
                    })?)
                }
                Answer::Refused => Err(ConnectionError::ServiceFailed {
                    target: invocation.target,
                    reason: "remote principal may not use this route".into(),
                }),
            };
            Ok(bmux_plugin_sdk::service_contract::encode_response(
                &bmux_plugin_sdk::encode_service_message(&result)?,
            ))
        }
    }

    impl ServiceCaller for ProbePort {
        // The fake answers the asynchronous route as its synchronous one.
        fn call_service_async(
            &self,
            request: bmux_plugin_sdk::HostServiceOwnedRequest,
        ) -> bmux_plugin_sdk::definition::PluginFuture<'_, bmux_plugin_sdk::Result<Vec<u8>>>
        {
            Box::pin(std::future::ready(self.call_service_raw(
                &request.capability,
                request.kind,
                &request.interface,
                &request.operation,
                request.payload,
            )))
        }

        fn call_service_raw(
            &self,
            capability: &str,
            kind: ServiceKind,
            interface: &str,
            operation: &str,
            payload: Vec<u8>,
        ) -> PluginResult<Vec<u8>> {
            assert_eq!(capability, "bmux.connections.invoke");
            if interface == saved_hosts_state::INTERFACE_ID.as_str() {
                assert_eq!(kind, ServiceKind::Query);
                assert_eq!(operation, "list-saved-hosts");
                *self.listings.lock().unwrap() += 1;
                let hosts = vec![SavedHost {
                    alias: "fixture".into(),
                    host_key: PINNED.into(),
                    last_path: Some("direct".into()),
                }];
                return Ok(bmux_plugin_sdk::service_contract::encode_response(
                    &bmux_plugin_sdk::encode_service_message(&hosts)?,
                ));
            }
            assert_eq!(kind, ServiceKind::Command);
            assert_eq!(interface, connections_commands::INTERFACE_ID.as_str());
            assert_eq!(operation, "invoke-service");
            self.invoke(&payload)
        }

        fn execute_kernel_request(
            &self,
            _: bmux_ipc::Request,
        ) -> PluginResult<bmux_ipc::ResponsePayload> {
            panic!("member probes must never fall back to the local kernel")
        }
    }

    /// Probes through the production `HostRuntimeApi` path's own functions.
    struct Probing<'a>(&'a ProbePort);

    impl ClusterRuntimeOps for Probing<'_> {
        async fn saved_hosts(&self) -> Result<BTreeSet<String>, String> {
            crate::endpoint::saved_hosts(self.0)
                .await
                .map(|hosts| hosts.into_iter().map(|host| host.alias).collect())
        }
        async fn probe_member(&self, probe: HealthProbe, target: &str) -> Result<(), String> {
            crate::endpoint::probe_saved_host(self.0, probe, target).await
        }
        fn storage_get(
            &self,
            _: &StorageGetRequest,
        ) -> Result<bmux_plugin_sdk::StorageGetResponse, String> {
            unreachable!()
        }
        fn storage_set(&self, _: &StorageSetRequest) -> Result<(), String> {
            unreachable!()
        }
    }

    async fn statuses(port: &ProbePort, probe: HealthProbe) -> Vec<ClusterHostStatus> {
        let probing = Probing(port);
        let inventory = ClusterInventory {
            clusters: BTreeMap::from([(
                "fleet".into(),
                vec!["fixture".into(), "unpaired".into(), "local".into()],
            )]),
            saved_hosts: probing.saved_hosts().await.unwrap(),
        };
        collect_statuses_for_selector(&probing, &inventory, Some("fleet"), probe)
            .await
            .unwrap()
    }

    #[switchy_async::test]
    async fn only_saved_hosts_are_probed_and_only_over_the_paired_transport() {
        let port = ProbePort::new(vec![Answer::Status {
            endpoint_id: PINNED,
        }]);
        let statuses = statuses(&port, HealthProbe::Test).await;
        let state = |target: &str| {
            statuses
                .iter()
                .find(|status| status.target == target)
                .unwrap()
        };
        assert_eq!(state("fixture").state, ClusterHostState::Ready);
        for unsaved in ["unpaired", "local"] {
            assert_eq!(state(unsaved).state, ClusterHostState::Degraded);
            assert!(
                state(unsaved)
                    .reason
                    .as_deref()
                    .unwrap()
                    .contains("is not a saved host"),
                "{:?}",
                state(unsaved).reason
            );
        }
        assert_eq!(*port.invocations.lock().unwrap(), ["fixture"]);
        // `local` is refused even when named directly.
        let direct = crate::endpoint::probe_saved_host(&port, HealthProbe::Test, "local");
        assert!(
            direct
                .await
                .unwrap_err()
                .contains("not a cluster member endpoint")
        );
        assert_eq!(port.invocations.lock().unwrap().len(), 1);
    }

    #[switchy_async::test]
    async fn a_refused_probe_is_degraded_once_and_doctor_checks_the_pinned_key() {
        let port = ProbePort::new(vec![
            Answer::Refused,
            Answer::Status {
                endpoint_id: "someone-else",
            },
            Answer::Status {
                endpoint_id: PINNED,
            },
        ]);
        let refused = statuses(&port, HealthProbe::Test).await;
        assert_eq!(refused[0].state, ClusterHostState::Degraded);
        assert!(
            refused[0]
                .reason
                .as_deref()
                .unwrap()
                .contains("remote principal may not use this route"),
            "{:?}",
            refused[0].reason
        );
        // One call per probe: the refusal was not retried.
        assert_eq!(port.invocations.lock().unwrap().len(), 1);

        let mismatched = statuses(&port, HealthProbe::Doctor).await;
        assert_eq!(mismatched[0].state, ClusterHostState::Degraded);
        assert!(
            mismatched[0]
                .reason
                .as_deref()
                .unwrap()
                .contains("is pinned to pinned-host-key")
        );
        let healthy = statuses(&port, HealthProbe::Doctor).await;
        assert_eq!(healthy[0].state, ClusterHostState::Ready);
        assert_eq!(port.invocations.lock().unwrap().len(), 3);
    }
}
