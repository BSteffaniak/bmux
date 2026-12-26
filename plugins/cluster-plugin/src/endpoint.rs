use bmux_cluster_plugin_api::cluster_types::AuthenticatedPeer;
use bmux_connections_plugin_api::{
    connection_types::{InvocationOptions, ServiceInvocation, ServiceInvokeKind},
    connections_commands, hosting_state,
    saved_host_types::SavedHost,
    saved_hosts_state,
};
use bmux_plugin::{ServiceCaller, ServiceCallerDispatchClient};
use bmux_plugin_sdk::{TypedDispatchClient, TypedDispatchClientError};
use std::future::Future;

/// How long an attach waits for a worker before it counts as unreachable for now: the time
/// without contact after which ADR-0004 calls a worker unavailable, and no longer than an
/// interactive lease lasts.
pub const ATTACH_WORKER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Generated typed-client transport bound to one explicit connection endpoint.
///
/// This stays private to the consuming plugin: the stable contracts remain the
/// generated plugin APIs, while `bmux.connections` owns endpoint transport.
#[derive(Debug)]
pub struct EndpointDispatchClient<'a, C: ServiceCaller + ?Sized> {
    caller: &'a C,
    endpoint: String,
    options: Option<InvocationOptions>,
}

impl<'a, C: ServiceCaller + ?Sized> EndpointDispatchClient<'a, C> {
    pub fn new(caller: &'a C, endpoint: impl Into<String>) -> Self {
        Self {
            caller,
            endpoint: endpoint.into(),
            options: None,
        }
    }

    /// Quorum transitions include learner catch-up, committed voter changes and
    /// waits for a leader, each bounded by the receiver's own progress bound
    /// ([`crate::consensus_runtime::QUORUM_WAIT`]); a loaded machine stretches
    /// them, so the transport's budget only guards a hang, and the receiver's
    /// answer, not the transport, ends the call. Never retry a consumed
    /// independent proof automatically.
    pub fn for_membership_transition(caller: &'a C, endpoint: impl Into<String>) -> Self {
        Self::new(caller, endpoint).with_options(InvocationOptions {
            timeout_ms: 120_000,
            max_attempts: 1,
            retry_backoff_ms: 0,
        })
    }

    /// One consensus RPC hop, bounded by the caller's own `timeout` and never
    /// retried, so the host gives up on the call when its caller does. Without
    /// it a call the caller abandoned (a peer that is down) keeps running in the
    /// host for the transport's default budget, holding host callback capacity
    /// the calls to the live peers need: a down voter then starves the
    /// elections and replication of the rest.
    pub fn for_consensus_rpc(
        caller: &'a C,
        endpoint: impl Into<String>,
        timeout: std::time::Duration,
    ) -> Self {
        Self::within(caller, endpoint, timeout)
    }

    /// One attempt bounded by `timeout`, in the host as well.
    pub fn within(
        caller: &'a C,
        endpoint: impl Into<String>,
        timeout: std::time::Duration,
    ) -> Self {
        Self::new(caller, endpoint).with_options(InvocationOptions {
            timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
            max_attempts: 1,
            retry_backoff_ms: 0,
        })
    }

    /// One call to a worker for an attached viewer, given up after [`ATTACH_WORKER_TIMEOUT`]
    /// (in the host too), so that a machine that is asleep holds neither the viewer's other
    /// panes nor the host's callbacks. Never repeated by the host: what a viewer typed must not
    /// reach the worker after the viewer was told that it was refused.
    pub fn for_attach(caller: &'a C, endpoint: impl Into<String>) -> Self {
        Self::within(caller, endpoint, ATTACH_WORKER_TIMEOUT)
    }

    pub const fn with_options(mut self, options: InvocationOptions) -> Self {
        self.options = Some(options);
        self
    }
}

impl<C> TypedDispatchClient for EndpointDispatchClient<'_, C>
where
    C: ServiceCaller + Sync + ?Sized,
{
    fn invoke_service_raw(
        &mut self,
        capability: &str,
        kind: bmux_ipc::InvokeServiceKind,
        interface_id: &str,
        operation: &str,
        payload: Vec<u8>,
    ) -> impl Future<Output = Result<Vec<u8>, TypedDispatchClientError>> + Send {
        let invocation = endpoint_invocation(
            &self.endpoint,
            self.options.clone(),
            capability,
            kind,
            interface_id,
            operation,
            payload,
        );
        let caller = self.caller;
        // The invocation's own budget is the host call's deadline, so the host
        // waits for the connections plugin as long as the plugin waits for the
        // endpoint (a voter change takes up to two minutes).
        let timeout = self
            .options
            .as_ref()
            .map(|options| std::time::Duration::from_millis(options.timeout_ms));
        async move {
            let client = ServiceCallerDispatchClient::new_async(caller);
            let mut client = match timeout {
                Some(timeout) => client.with_timeout(timeout),
                None => client,
            };
            invoke_at_endpoint(&mut client, invocation).await
        }
    }
}

/// One bounded attempt per probe: a refusal cannot succeed when repeated, and
/// a health check must never mask an unreachable member with retries.
const PROBE_OPTIONS: InvocationOptions = InvocationOptions {
    timeout_ms: 15_000,
    max_attempts: 1,
    retry_backoff_ms: 0,
};

/// The hosts this machine has paired with, from the connections plugin's
/// typed `saved-hosts-state` service.
pub async fn saved_hosts<C: ServiceCaller + Sync + ?Sized>(
    caller: &C,
) -> Result<Vec<SavedHost>, String> {
    let mut client = ServiceCallerDispatchClient::new_async(caller);
    saved_hosts_state::client::list_saved_hosts(&mut client)
        .await
        .map_err(|error| format!("listing saved hosts failed: {error}"))
}

/// A read-only health check of cluster member `target`: a saved host, reached
/// over the paired transport, that answers its `observe`-class hosting status.
/// `Doctor` also requires that the member reports hosting enabled without a
/// warning, under the host key this machine pinned when pairing.
///
/// Never runs against the local runtime: `local` is not a member endpoint.
pub async fn probe_saved_host<C: ServiceCaller + Sync + ?Sized>(
    caller: &C,
    probe: crate::HealthProbe,
    target: &str,
) -> Result<(), String> {
    probe_saved_host_via(
        &mut ServiceCallerDispatchClient::new_async(caller),
        probe,
        target,
    )
    .await
}

/// [`probe_saved_host`] over any typed dispatch transport `client`, such as
/// an attachment's captured async route.
pub async fn probe_saved_host_via<D: TypedDispatchClient>(
    client: &mut D,
    probe: crate::HealthProbe,
    target: &str,
) -> Result<(), String> {
    let target = target.trim();
    if target.is_empty() || target == "local" {
        return Err(
            "the local runtime is not a cluster member endpoint; name a saved host".to_string(),
        );
    }
    let saved = saved_hosts_state::client::list_saved_hosts(client)
        .await
        .map_err(|error| format!("listing saved hosts failed: {error}"))?
        .into_iter()
        .find(|host| host.alias == target)
        .ok_or_else(|| not_a_saved_host(target))?;
    let mut remote = RoutedEndpointClient {
        inner: client,
        endpoint: target.to_string(),
        options: Some(PROBE_OPTIONS),
    };
    let status = hosting_state::client::status(&mut remote)
        .await
        .map_err(|error| format!("member did not answer: {error}"))?;
    if matches!(probe, crate::HealthProbe::Doctor) {
        if status.endpoint_id != saved.host_key {
            return Err(format!(
                "member answered as {} but '{target}' is pinned to {}",
                status.endpoint_id, saved.host_key
            ));
        }
        if !status.enabled {
            return Err(format!(
                "member has remote hosting disabled ({})",
                status.source
            ));
        }
        if let Some(warning) = status.warning {
            return Err(format!("member hosting warning: {warning}"));
        }
    }
    Ok(())
}

/// An endpoint client over a borrowed typed dispatch transport: each call is
/// one `bmux.connections` invocation at `endpoint` through `inner`.
struct RoutedEndpointClient<'a, D> {
    inner: &'a mut D,
    endpoint: String,
    options: Option<InvocationOptions>,
}

impl<D: TypedDispatchClient> TypedDispatchClient for RoutedEndpointClient<'_, D> {
    fn invoke_service_raw(
        &mut self,
        capability: &str,
        kind: bmux_ipc::InvokeServiceKind,
        interface_id: &str,
        operation: &str,
        payload: Vec<u8>,
    ) -> impl Future<Output = Result<Vec<u8>, TypedDispatchClientError>> + Send {
        let invocation = endpoint_invocation(
            &self.endpoint,
            self.options.clone(),
            capability,
            kind,
            interface_id,
            operation,
            payload,
        );
        let inner = &mut *self.inner;
        async move { invoke_at_endpoint(inner, invocation).await }
    }
}

fn endpoint_invocation(
    endpoint: &str,
    options: Option<InvocationOptions>,
    capability: &str,
    kind: bmux_ipc::InvokeServiceKind,
    interface_id: &str,
    operation: &str,
    payload: Vec<u8>,
) -> ServiceInvocation {
    ServiceInvocation {
        target: endpoint.to_string(),
        capability: capability.to_string(),
        kind: match kind {
            bmux_ipc::InvokeServiceKind::Query => ServiceInvokeKind::InvokeQuery,
            bmux_ipc::InvokeServiceKind::Command => ServiceInvokeKind::InvokeCommand,
        },
        interface_id: interface_id.to_string(),
        operation: operation.to_string(),
        payload,
        options,
    }
}

async fn invoke_at_endpoint(
    client: &mut impl TypedDispatchClient,
    invocation: ServiceInvocation,
) -> Result<Vec<u8>, TypedDispatchClientError> {
    let interface = invocation.interface_id.clone();
    let operation = invocation.operation.clone();
    connections_commands::client::invoke_service(client, invocation)
        .await
        .map_err(|error| {
            TypedDispatchClientError::transport(
                &interface,
                &operation,
                format!("connections service dispatch failed: {error}"),
            )
        })?
        .map_err(|error| {
            TypedDispatchClientError::transport(
                interface,
                operation,
                format!("endpoint invocation failed: {error:?}"),
            )
        })
}

/// Why `target` cannot be a cluster member.
pub fn not_a_saved_host(target: &str) -> String {
    format!(
        "'{target}' is not a saved host; pair with it first (`bmux connect --pair --name {target}`)"
    )
}

#[derive(Debug)]
pub enum PeerAuthenticationFailure {
    Unreachable(String),
    Untrusted(String),
    Local(String),
}

impl std::fmt::Display for PeerAuthenticationFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreachable(reason) | Self::Untrusted(reason) | Self::Local(reason) => {
                formatter.write_str(reason)
            }
        }
    }
}

pub async fn peer_authentication_proof<C>(
    caller: &C,
    endpoint: &str,
    local_node_id: &str,
    expected_remote_node_id: &str,
) -> Result<bmux_cluster_plugin_api::cluster_types::PeerAuthProof, PeerAuthenticationFailure>
where
    C: ServiceCaller + Sync,
{
    peer_authentication_proof_via(
        caller,
        EndpointDispatchClient::new(caller, endpoint),
        local_node_id,
        expected_remote_node_id,
    )
    .await
}

/// [`peer_authentication_proof`], asking for the challenge through `remote`.
pub async fn peer_authentication_proof_via<C>(
    caller: &C,
    mut remote: EndpointDispatchClient<'_, C>,
    local_node_id: &str,
    expected_remote_node_id: &str,
) -> Result<bmux_cluster_plugin_api::cluster_types::PeerAuthProof, PeerAuthenticationFailure>
where
    C: ServiceCaller + Sync,
{
    let endpoint = remote.endpoint.clone();
    let challenge = bmux_cluster_plugin_api::cluster_peer_auth::client::challenge(
        &mut remote,
        local_node_id.to_string(),
    )
    .await
    .map_err(|error| {
        switchy_log::warn!(%endpoint, %local_node_id, %expected_remote_node_id, %error, "remote peer challenge failed");
        PeerAuthenticationFailure::Unreachable(format!("remote peer challenge failed: {error}"))
    })?;
    if challenge.verifier_node_id != expected_remote_node_id {
        switchy_log::warn!(
            %endpoint,
            %local_node_id,
            %expected_remote_node_id,
            actual_remote_node_id = %challenge.verifier_node_id,
            "endpoint challenge was signed by an unexpected remote member"
        );
        return Err(PeerAuthenticationFailure::Untrusted(
            "endpoint challenge was signed by an unexpected remote member".to_string(),
        ));
    }
    crate::membership::create_peer_auth_proof(caller, challenge).map_err(|error| {
        switchy_log::warn!(%endpoint, %local_node_id, %expected_remote_node_id, %error, "local peer proof failed");
        PeerAuthenticationFailure::Local(format!("local peer proof failed: {error}"))
    })
}

pub async fn mutually_authenticate_endpoint<C>(
    caller: &C,
    endpoint: &str,
    local_node_id: &str,
    expected_remote_node_id: &str,
) -> Result<AuthenticatedPeer, PeerAuthenticationFailure>
where
    C: ServiceCaller + Sync,
{
    mutually_authenticate_via(
        caller,
        || EndpointDispatchClient::new(caller, endpoint),
        local_node_id,
        expected_remote_node_id,
    )
    .await
}

/// [`mutually_authenticate_endpoint`], making each call through a client from
/// `remote`.
pub async fn mutually_authenticate_via<'a, C>(
    caller: &'a C,
    remote: impl Fn() -> EndpointDispatchClient<'a, C>,
    local_node_id: &str,
    expected_remote_node_id: &str,
) -> Result<AuthenticatedPeer, PeerAuthenticationFailure>
where
    C: ServiceCaller + Sync,
{
    let proof =
        peer_authentication_proof_via(caller, remote(), local_node_id, expected_remote_node_id)
            .await?;
    let mut remote = remote();
    let peer = bmux_cluster_plugin_api::cluster_peer_auth::client::authenticate(&mut remote, proof)
        .await
        .map_err(|error| {
            PeerAuthenticationFailure::Untrusted(format!(
                "remote peer authentication failed: {error}"
            ))
        })?;
    if peer.node_id != local_node_id {
        return Err(PeerAuthenticationFailure::Untrusted(
            "remote verifier did not authenticate the local claimant".to_string(),
        ));
    }
    Ok(peer)
}

/// Asks an unchecked member to authenticate, each call within `timeout` when
/// one is given, and records what that shows about it.
pub async fn probe_member_status<C>(
    caller: &C,
    local_node_id: &str,
    mut status: bmux_cluster_plugin_api::cluster_types::MemberStatus,
    timeout: Option<std::time::Duration>,
) -> bmux_cluster_plugin_api::cluster_types::MemberStatus
where
    C: ServiceCaller + Sync,
{
    use bmux_cluster_plugin_api::cluster_types::MemberLivenessState;

    if status.liveness != MemberLivenessState::Unchecked {
        return status;
    }
    let Some(endpoint) = status.member.endpoint.as_deref() else {
        return status;
    };
    let remote = || {
        timeout.map_or_else(
            || EndpointDispatchClient::new(caller, endpoint),
            |timeout| EndpointDispatchClient::within(caller, endpoint, timeout),
        )
    };
    match mutually_authenticate_via(caller, remote, local_node_id, &status.member.node_id).await {
        Ok(peer) if peer.node_id == local_node_id => {
            status.liveness = MemberLivenessState::Reachable;
            status.reachable = Some(true);
            status.authenticated_at_unix_ms = Some(peer.authenticated_at_unix_ms);
            status.reason = None;
        }
        Ok(_) => {
            status.liveness = MemberLivenessState::Untrusted;
            status.reachable = Some(true);
            status.trusted = false;
            status.reason = Some("endpoint authenticated as a different member".to_string());
        }
        Err(PeerAuthenticationFailure::Unreachable(error)) => {
            status.liveness = MemberLivenessState::Unreachable;
            status.reachable = Some(false);
            status.reason = Some(error);
        }
        Err(PeerAuthenticationFailure::Untrusted(error)) => {
            status.liveness = MemberLivenessState::Untrusted;
            status.reachable = Some(true);
            status.trusted = false;
            status.reason = Some(error);
        }
        Err(PeerAuthenticationFailure::Local(error)) => {
            status.liveness = MemberLivenessState::Untrusted;
            status.reachable = None;
            status.trusted = false;
            status.reason = Some(error);
        }
    }
    status.observed_at_unix_ms = crate::now_unix_ms();
    status
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_cluster_plugin_api::{
        cluster_query,
        cluster_types::{ClusterHostState, ClusterHostStatus, ClusterStatusResult},
    };
    use bmux_plugin_sdk::{PluginError, Result as PluginResult, ServiceKind};
    use switchy_thread::sync::Mutex;

    #[derive(Debug, Default)]
    struct RecordingCaller {
        invocation: Mutex<Option<ServiceInvocation>>,
    }

    impl ServiceCaller for RecordingCaller {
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
            interface_id: &str,
            operation: &str,
            payload: Vec<u8>,
        ) -> PluginResult<Vec<u8>> {
            assert_eq!(capability, "bmux.connections.invoke");
            assert_eq!(kind, ServiceKind::Command);
            assert_eq!(interface_id, "connections-commands");
            assert_eq!(operation, "invoke-service");
            let request: connections_commands::client::InvokeServiceRequest =
                bmux_plugin_sdk::decode_service_message(
                    bmux_plugin_sdk::service_contract::decode_for(
                        interface_id,
                        connections_commands::SERVICE_CONTRACT,
                        &payload,
                    )?,
                )?;
            *self.invocation.lock().expect("invocation lock poisoned") = Some(request.invocation);

            let endpoint_response = ClusterStatusResult {
                statuses: vec![ClusterHostStatus {
                    cluster: "synthetic".to_string(),
                    target: "worker-a".to_string(),
                    state: ClusterHostState::Ready,
                    reason: None,
                }],
            };
            let endpoint_payload = bmux_plugin_sdk::encode_service_message(&endpoint_response)?;
            let response =
                bmux_plugin_sdk::encode_service_message(&Ok::<
                    _,
                    bmux_connections_plugin_api::connection_types::ConnectionError,
                >(endpoint_payload))?;
            Ok(bmux_plugin_sdk::service_contract::encode_response(
                &response,
            ))
        }

        fn execute_kernel_request(
            &self,
            _request: bmux_ipc::Request,
        ) -> PluginResult<bmux_ipc::ResponsePayload> {
            Err(PluginError::UnsupportedHostOperation {
                operation: "execute_kernel_request",
            })
        }
    }

    #[tokio::test]
    async fn generated_client_routes_to_explicit_endpoint_through_connections_service() {
        let caller = RecordingCaller::default();
        let options = InvocationOptions {
            timeout_ms: 2_000,
            max_attempts: 2,
            retry_backoff_ms: 10,
        };
        let mut client =
            EndpointDispatchClient::new(&caller, "worker-a").with_options(options.clone());

        let response =
            cluster_query::client::status(&mut client, Some("synthetic".to_string()), Some(false))
                .await
                .expect("generated cluster query should route");
        assert_eq!(response.statuses.len(), 1);
        assert_eq!(response.statuses[0].target, "worker-a");

        let invocation = caller
            .invocation
            .lock()
            .expect("invocation lock poisoned")
            .clone()
            .expect("connections invocation should be recorded");
        assert_eq!(invocation.target, "worker-a");
        assert_eq!(invocation.capability, "bmux.server_clusters.read");
        assert_eq!(invocation.kind, ServiceInvokeKind::InvokeQuery);
        assert_eq!(invocation.interface_id, "cluster-query/v1");
        assert_eq!(invocation.operation, "status");
        assert_eq!(invocation.options, Some(options));
    }
}
