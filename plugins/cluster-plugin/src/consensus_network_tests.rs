use super::*;
use bmux_cluster_plugin_api::cluster_consensus_rpc_types::{
    AppendOutcome as AppendOutcomeV1, AppendRequest,
};
use bmux_cluster_plugin_api::cluster_consensus_rpc_v2_types::{
    AppendOutcome as AppendOutcomeV2, AppendResponse as AppendResponseV2,
};
use bmux_cluster_plugin_api::cluster_consensus_transfer_types::TransferProof;
use bmux_cluster_plugin_api::cluster_control_command::ClusterControlCommandService;
use bmux_cluster_plugin_api::cluster_control_state::ClusterControlStateService;
use bmux_cluster_plugin_api::cluster_types::{
    CommandId, ControlCommand, ControlCommandRequest, ControlReadConsistency, WorkspaceId,
};
use bmux_connections_plugin_api::{connection_types::ConnectionError, connections_commands};
use bmux_plugin_sdk::{PluginError, Result as PluginResult, ServiceKind, decode_service_message};
use switchy_fs::standard::temp_dir::TempDir;
use switchy_thread::sync::{Arc, Mutex};

fn signed_append_v2_fixture() -> (NodeIdentity, AppendRequest, AppendResponseV2) {
    let sender = NodeIdentity::new_for_test(41);
    let receiver = NodeIdentity::new_for_test(42);
    let mut request = AppendRequest {
        cluster_id: "cluster:v2-test".into(),
        sender: sender.node_id().as_bytes().to_vec(),
        recipient: receiver.node_id().as_bytes().to_vec(),
        request_id: switchy_uuid::Uuid::from_u128(123),
        term: 7,
        previous: None,
        entries: Vec::new(),
        leader_commit: None,
        proof: TransferProof {
            credential_serial: "serial".into(),
            signature: Vec::new(),
            peer: bmux_cluster_plugin_api::cluster_types::PeerAuthProof {
                challenge: bmux_cluster_plugin_api::cluster_types::PeerAuthChallenge {
                    protocol_version: 1,
                    cluster_id: "cluster:v2-test".into(),
                    verifier_node_id: receiver.node_id().to_string(),
                    verifier_credential_serial: "receiver-serial".into(),
                    audience_node_id: sender.node_id().to_string(),
                    nonce: "nonce".into(),
                    issued_at_unix_ms: 1,
                    expires_at_unix_ms: 2,
                    signature: "fixture".into(),
                },
                claimant_node_id: sender.node_id().to_string(),
                claimant_credential_serial: "serial".into(),
                claimant_signature: "fixture".into(),
            },
        },
    };
    request.proof.signature = sender.sign(&owned_append_v2_signing_payload(&request).unwrap());
    let mut response = AppendResponseV2 {
        request_id: request.request_id,
        source: receiver.node_id().as_bytes().to_vec(),
        term: 8,
        outcome: AppendOutcomeV2::StaleTerm,
        signature: Vec::new(),
    };
    response.signature =
        receiver.sign(&owned_append_v2_response_signing_payload(&request, &response).unwrap());
    (receiver, request, response)
}

#[test]
fn append_v2_stale_reply_is_signed_and_request_bound() {
    let (_, request, response) = signed_append_v2_fixture();
    verify_owned_append_v2_response(&request, &response).unwrap();
    let mut changed = response.clone();
    changed.term += 1;
    assert!(verify_owned_append_v2_response(&request, &changed).is_err());
    changed = response.clone();
    changed.request_id = switchy_uuid::Uuid::from_u128(999);
    assert!(verify_owned_append_v2_response(&request, &changed).is_err());
    changed = response.clone();
    changed.source = NodeIdentity::new_for_test(43).node_id().as_bytes().to_vec();
    assert!(verify_owned_append_v2_response(&request, &changed).is_err());
    changed = response.clone();
    changed.signature.clear();
    assert!(verify_owned_append_v2_response(&request, &changed).is_err());
    let mut other_request = request.clone();
    other_request.proof.signature[0] ^= 1;
    assert!(verify_owned_append_v2_response(&other_request, &response).is_err());
    other_request = request.clone();
    other_request.cluster_id.push('x');
    assert!(verify_owned_append_v2_response(&other_request, &response).is_err());
    other_request = request.clone();
    other_request.term -= 1;
    assert!(verify_owned_append_v2_response(&other_request, &response).is_err());
    other_request = request.clone();
    other_request.sender = NodeIdentity::new_for_test(44).node_id().as_bytes().to_vec();
    assert!(verify_owned_append_v2_response(&other_request, &response).is_err());
    other_request = request.clone();
    other_request.proof.credential_serial.push('x');
    assert!(verify_owned_append_v2_response(&other_request, &response).is_err());
    changed = response.clone();
    changed.signature = NodeIdentity::new_for_test(45)
        .sign(&owned_append_v2_response_signing_payload(&request, &response).unwrap());
    assert!(verify_owned_append_v2_response(&request, &changed).is_err());
}

#[test]
fn append_v2_rejection_cannot_claim_progress_or_reuse_v1_signatures() {
    let (receiver, request, mut response) = signed_append_v2_fixture();
    response.term = request.term;
    assert!(owned_append_v2_response_signing_payload(&request, &response).is_err());
    response.term = request.term - 1;
    assert!(owned_append_v2_response_signing_payload(&request, &response).is_err());
    response.term = request.term + 1;
    response.outcome = AppendOutcomeV2::Accepted {
        value: AppendOutcomeV1::Durable { matched: None },
    };
    assert!(owned_append_v2_response_signing_payload(&request, &response).is_err());
    response.term = request.term;
    let legacy = bmux_cluster_plugin_api::cluster_consensus_rpc_types::AppendResponse {
        request_id: response.request_id,
        source: response.source.clone(),
        term: response.term,
        outcome: AppendOutcomeV1::Durable { matched: None },
        signature: Vec::new(),
    };
    response.signature =
        receiver.sign(&owned_append_response_signing_payload(&request, &legacy).unwrap());
    assert!(verify_owned_append_v2_response(&request, &response).is_err());
    response.signature =
        receiver.sign(&owned_append_v2_response_signing_payload(&request, &response).unwrap());
    verify_owned_append_v2_response(&request, &response).unwrap();
    assert_ne!(
        owned_append_signing_payload(&request).unwrap(),
        owned_append_v2_signing_payload(&request).unwrap()
    );
}

#[test]
fn append_v2_requires_explicit_complete_negotiated_bundle() {
    let (_, _, enrollment) = enrolled_forwarding_callers(None);
    let mut member = enrollment.members[0].clone();
    member.negotiated_protocol.features =
        vec![bmux_cluster_plugin_api::cluster_consensus_rpc::INTERFACE_ID.to_string()];
    assert!(!supports_owned_append_v2(&member));
    member
        .negotiated_protocol
        .features
        .push(bmux_cluster_plugin_api::cluster_consensus_rpc_v2::INTERFACE_ID.to_string());
    assert!(supports_owned_append_v2(&member));
    for missing in [
        bmux_cluster_plugin_api::cluster_consensus_rpc::INTERFACE_ID,
        bmux_cluster_plugin_api::cluster_consensus_rpc_v2::INTERFACE_ID,
    ] {
        let mut incomplete = member.clone();
        incomplete
            .negotiated_protocol
            .features
            .retain(|feature| feature != missing.as_str());
        assert!(!supports_owned_append_v2(&incomplete));
    }
    // Enrollment negotiates exactly the served owned contracts.
    assert!(supports_owned_append_v2(&enrollment.members[0]));
}

#[test]
fn append_v2_authentication_requires_v2_request_signature() {
    let caller = ForwardingCaller::default();
    let identity = crate::membership::load_or_create_node_identity(&caller).unwrap();
    crate::membership::initialize_cluster(&caller, None, None).unwrap();
    let mut members = crate::membership::list_members(&caller).unwrap().members;
    let member = &mut members[0];
    member.negotiated_protocol.features = vec![
        bmux_cluster_plugin_api::cluster_consensus_rpc::INTERFACE_ID.to_string(),
        bmux_cluster_plugin_api::cluster_consensus_transfer::INTERFACE_ID.to_string(),
        bmux_cluster_plugin_api::cluster_consensus_rpc_v2::INTERFACE_ID.to_string(),
    ];
    *member = crate::membership::issue_membership_credential(
        &identity,
        member.cluster_id.parse().unwrap(),
        member.node_id.clone(),
        member.public_key.clone(),
        member.capabilities.clone(),
        member.negotiated_protocol.clone(),
        crate::now_unix_ms(),
    )
    .unwrap();
    let local = *identity.node_id();
    let (_, mut request, _) = signed_append_v2_fixture();
    request.cluster_id.clone_from(&members[0].cluster_id);
    request.sender = local.as_bytes().to_vec();
    request.recipient = local.as_bytes().to_vec();
    request.proof.peer.challenge = crate::membership::create_peer_auth_challenge_for_members(
        &caller,
        &crate::ClusterPeerChallengeRequest {
            claimant_node_id: local.to_string(),
        },
        &members,
    )
    .unwrap();
    request.proof.peer.claimant_node_id = local.to_string();
    request
        .proof
        .peer
        .claimant_credential_serial
        .clone_from(&members[0].credential_serial);
    request
        .proof
        .credential_serial
        .clone_from(&members[0].credential_serial);
    request.proof.peer.claimant_signature = crate::membership::encode_hex(
        &identity.sign(&crate::membership::canonical_peer_proof(&request.proof.peer).unwrap()),
    );
    request.proof.signature = identity.sign(&owned_append_signing_payload(&request).unwrap());
    assert!(authenticate_owned_append_v2(&caller, local, &members, &request).is_err());
    request.proof.signature = identity.sign(&owned_append_v2_signing_payload(&request).unwrap());
    assert_eq!(
        authenticate_owned_append_v2(&caller, local, &members, &request).unwrap(),
        local
    );
    assert!(authenticate_owned_append_v2(&caller, local, &members, &request).is_err());
}

#[tokio::test]
async fn consensus_rpc_dispatch_reports_a_stopped_node_without_progress() {
    use bmux_cluster_plugin_api::{
        cluster_consensus_rpc_types::RpcError,
        cluster_consensus_rpc_v2::{ClusterConsensusRpcClient, ClusterConsensusRpcService},
    };
    let (_, request, _) = signed_append_v2_fixture();
    let local = transfer_node(&request.recipient).unwrap();
    let handle = Arc::new(ConsensusRpcHandle::new(
        local,
        ConsensusNodeRegistry::default(),
    ));
    let mut registry = bmux_plugin_sdk::TypedServiceRegistry::new();
    bmux_cluster_plugin_api::cluster_consensus_rpc_v2::register_provider(&mut registry, handle)
        .unwrap();
    assert_eq!(registry.len(), 1);
    let (_, handle) = registry.iter().next().unwrap();
    assert_eq!(handle.interface_id().as_str(), "cluster-consensus-rpc/v2");
    let provider = handle
        .provider_as_trait::<dyn ClusterConsensusRpcService + Send + Sync>()
        .unwrap();
    let client = ClusterConsensusRpcClient::new(provider);
    // No local node runs: dispatch must report it, never synthesize signed progress.
    assert_eq!(client.append(request).await, Err(RpcError::Stopped));
}

pub struct ForwardingCaller {
    // Retain the selected durable scope for the whole forwarding fixture.
    _root: TempDir,
    connection: bmux_plugin_sdk::HostConnectionInfo,
    storage: Mutex<std::collections::BTreeMap<String, Vec<u8>>>,
    leader: Mutex<Option<Arc<ControlServiceHandle<Self>>>>,
    forwarded: Mutex<Vec<String>>,
    drop_next_mutation_response: switchy_thread::sync::atomic::AtomicBool,
    incompatible_protocol: switchy_thread::sync::atomic::AtomicBool,
    /// The leader's release does not provide `cluster-peer-observe`.
    earlier_leader: switchy_thread::sync::atomic::AtomicBool,
}

impl Default for ForwardingCaller {
    fn default() -> Self {
        let root = switchy_fs::standard::temp_dir::tempdir().expect("owned forwarding storage");
        let data_dir = root.path().to_string_lossy().into_owned();
        Self {
            _root: root,
            connection: bmux_plugin_sdk::HostConnectionInfo {
                config_dir: data_dir.clone(),
                config_dir_candidates: Vec::new(),
                runtime_dir: data_dir.clone(),
                state_dir: data_dir.clone(),
                data_dir,
            },
            storage: Mutex::default(),
            leader: Mutex::default(),
            forwarded: Mutex::default(),
            drop_next_mutation_response: switchy_thread::sync::atomic::AtomicBool::new(false),
            incompatible_protocol: switchy_thread::sync::atomic::AtomicBool::new(false),
            earlier_leader: switchy_thread::sync::atomic::AtomicBool::new(false),
        }
    }
}

impl ForwardingCaller {
    /// The leader's answer to a member-signed forwarded mutation.
    fn peer_mutation_response(
        &self,
        leader: &ControlServiceHandle<Self>,
        runtime: &tokio::runtime::Handle,
        payload: &[u8],
    ) -> PluginResult<Vec<u8>> {
        let request: bmux_cluster_plugin_api::cluster_peer_mutate::client::MutateRequest =
            decode_service_message(payload)?;
        let (_, command) = authenticate_request(
            leader.caller.as_ref(),
            super::PEER_MUTATE_OPERATION,
            leader.local_node_id,
            request.request,
        )
        .unwrap();
        let command = decode_service_message(&command)?;
        let response = answer_elsewhere(runtime, leader.mutate(command));
        if self
            .drop_next_mutation_response
            .swap(false, switchy_thread::sync::atomic::Ordering::SeqCst)
        {
            return Err(PluginError::UnsupportedHostOperation {
                operation: "injected response loss",
            });
        }
        bmux_plugin_sdk::encode_service_message(&response)
    }

    /// The leader's answer to a member that asks what it knows of the workers.
    fn peer_observation_response(
        &self,
        leader: &ControlServiceHandle<Self>,
        runtime: &tokio::runtime::Handle,
        payload: &[u8],
    ) -> PluginResult<Vec<u8>> {
        if self
            .earlier_leader
            .load(switchy_thread::sync::atomic::Ordering::SeqCst)
        {
            return Err(PluginError::UnsupportedHostOperation {
                operation: "no provider",
            });
        }
        let request: bmux_cluster_plugin_api::cluster_peer_observe::client::ObserveWorkersRequest =
            decode_service_message(payload)?;
        let (_, requested) = authenticate_request(
            leader.caller.as_ref(),
            super::PEER_OBSERVE_OPERATION,
            leader.local_node_id,
            request.request,
        )
        .unwrap();
        let requested: Option<String> = decode_service_message(&requested)?;
        let response = answer_elsewhere(
            runtime,
            leader.observe_workers_or_forward(requested.as_deref()),
        )
        .map(Option::unwrap);
        encode_service_message(&response)
    }

    fn bounded_forwarding_response(
        &self,
        leader: &ControlServiceHandle<Self>,
        runtime: &tokio::runtime::Handle,
        operation: &str,
        payload: &[u8],
    ) -> Result<Vec<u8>, Box<PluginError>> {
        use bmux_cluster_plugin_api::cluster_bounded_control_command::{
            ClusterBoundedControlCommandService, client::MutateLocalRequest,
        };
        if operation == "forwarding-protocol" {
            let protocol = if self
                .incompatible_protocol
                .load(switchy_thread::sync::atomic::Ordering::SeqCst)
            {
                0u16
            } else {
                answer_elsewhere(
                    runtime,
                    ClusterBoundedControlCommandService::forwarding_protocol(leader),
                )
            };
            return Ok(encode_service_message(&protocol)?);
        }
        let request: MutateLocalRequest = decode_service_message(payload)?;
        let response = answer_elsewhere(
            runtime,
            ClusterBoundedControlCommandService::mutate_local(leader, request.request),
        );
        if self
            .drop_next_mutation_response
            .swap(false, switchy_thread::sync::atomic::Ordering::SeqCst)
        {
            return Err(Box::new(PluginError::UnsupportedHostOperation {
                operation: "injected bounded response loss",
            }));
        }
        Ok(encode_service_message(&response)?)
    }
    fn storage_get_for_test(&self, payload: &[u8]) -> Result<Vec<u8>, Box<PluginError>> {
        let request: bmux_plugin_sdk::StorageGetRequest = decode_service_message(payload)?;
        Ok(encode_service_message(
            &bmux_plugin_sdk::StorageGetResponse {
                value: self
                    .storage
                    .lock()
                    .unwrap()
                    .get(request.key.as_str())
                    .cloned(),
            },
        )?)
    }

    fn storage_set_for_test(&self, payload: &[u8]) -> Result<Vec<u8>, Box<PluginError>> {
        let request: bmux_plugin_sdk::StorageSetRequest = decode_service_message(payload)?;
        self.storage
            .lock()
            .unwrap()
            .insert(request.key.as_str().into(), request.value);
        Ok(encode_service_message(&())?)
    }

    fn storage_call(
        &self,
        interface: &str,
        operation: &str,
        payload: &[u8],
    ) -> Option<PluginResult<Vec<u8>>> {
        match (interface, operation) {
            ("storage-query/v1", "get") => {
                Some(self.storage_get_for_test(payload).map_err(|error| *error))
            }
            ("storage-command/v1", "set") => {
                Some(self.storage_set_for_test(payload).map_err(|error| *error))
            }
            _ => None,
        }
    }

    fn set_leader(&self, leader: Arc<ControlServiceHandle<Self>>) {
        *self.leader.lock().unwrap() = Some(leader);
    }
}

/// The leader's answer, waited for by a thread of its own. The runtime parks a thread by one
/// token, whoever waits on it: were `answer` driven on the caller's thread, it would use up the
/// wake-ups of what the caller waits for beside this call (the other half of a `join!`), which
/// then sleeps until some timer.
fn answer_elsewhere<T: Send>(
    runtime: &tokio::runtime::Handle,
    answer: impl std::future::Future<Output = T> + Send,
) -> T {
    tokio::task::block_in_place(|| {
        std::thread::scope(|scope| scope.spawn(|| runtime.block_on(answer)).join().unwrap())
    })
}

/// What a caller waits for beside a forwarded call may be ready during that call.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn a_forwarded_call_leaves_its_callers_other_wakeups_alone() {
    let (ready, mut waited) = tokio::sync::oneshot::channel();
    let runtime = forwarding_runtime().unwrap();
    let mut ready = Some(ready);
    let beside = std::future::poll_fn(|context| {
        let polled = std::future::Future::poll(std::pin::Pin::new(&mut waited), context);
        if let Some(ready) = ready.take() {
            assert!(polled.is_pending());
            answer_elsewhere(&runtime, async {
                ready.send(()).unwrap();
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            });
        }
        polled
    });
    tokio::select! {
        biased;
        () = tokio::time::sleep(std::time::Duration::from_secs(10)) => panic!("the wake-up was lost"),
        result = beside => result.unwrap(),
    }
}

fn forwarding_runtime() -> Result<tokio::runtime::Handle, Box<PluginError>> {
    tokio::runtime::Handle::try_current().map_err(|_| {
        Box::new(PluginError::UnsupportedHostOperation {
            operation: "missing runtime",
        })
    })
}

impl ServiceCaller for ForwardingCaller {
    // The fake answers the asynchronous route as its synchronous one.
    fn call_service_async(
        &self,
        request: bmux_plugin_sdk::HostServiceOwnedRequest,
    ) -> bmux_plugin_sdk::definition::PluginFuture<'_, bmux_plugin_sdk::Result<Vec<u8>>> {
        Box::pin(std::future::ready(self.call_service_raw(
            &request.capability,
            request.kind,
            &request.interface,
            &request.operation,
            request.payload,
        )))
    }

    fn host_connection(&self) -> Option<&bmux_plugin_sdk::HostConnectionInfo> {
        Some(&self.connection)
    }

    fn call_service_raw(
        &self,
        _capability: &str,
        _kind: ServiceKind,
        interface_id: &str,
        operation: &str,
        payload: Vec<u8>,
    ) -> PluginResult<Vec<u8>> {
        if let Some(response) = self.storage_call(interface_id, operation, &payload) {
            return response;
        }
        if interface_id != connections_commands::INTERFACE_ID.as_str()
            || operation != connections_commands::OP_INVOKE_SERVICE.as_str()
        {
            return Err(PluginError::UnsupportedHostOperation {
                operation: "unexpected forwarded service",
            });
        }
        let request: connections_commands::client::InvokeServiceRequest =
            bmux_plugin_sdk::decode_service_message(
                bmux_plugin_sdk::service_contract::decode_for(
                    interface_id,
                    connections_commands::SERVICE_CONTRACT,
                    &payload,
                )?,
            )?;
        let invocation = request.invocation;
        self.forwarded.lock().unwrap().push(format!(
            "{}/{}",
            invocation.interface_id, invocation.operation
        ));
        let leader =
            self.leader
                .lock()
                .unwrap()
                .clone()
                .ok_or(PluginError::UnsupportedHostOperation {
                    operation: "missing leader",
                })?;
        let runtime = forwarding_runtime().map_err(|error| *error)?;
        let response_payload = match (
            invocation.interface_id.as_str(),
            invocation.operation.as_str(),
        ) {
            ("cluster-peer-mutate/v1", "mutate") => {
                self.peer_mutation_response(leader.as_ref(), &runtime, &invocation.payload)?
            }
            ("cluster-peer-observe/v1", "observe_workers") => {
                self.peer_observation_response(leader.as_ref(), &runtime, &invocation.payload)?
            }
            (
                "cluster-bounded-control-command/v1",
                operation @ ("forwarding-protocol" | "mutate-local"),
            ) => self
                .bounded_forwarding_response(
                    leader.as_ref(),
                    &runtime,
                    operation,
                    &invocation.payload,
                )
                .map_err(|error| *error)?,
            ("cluster-peer-auth/v1", "challenge") => {
                let request: bmux_cluster_plugin_api::cluster_peer_auth::client::ChallengeRequest =
                    decode_service_message(&invocation.payload)?;
                let response =
                    crate::membership::create_peer_auth_challenge(leader.caller.as_ref(), &request)
                        .unwrap();
                encode_service_message(&response)?
            }
            ("cluster-peer-read/v1", "read_linearizable") => {
                let request: bmux_cluster_plugin_api::cluster_peer_read::client::ReadLinearizableRequest = decode_service_message(&invocation.payload)?;
                let (_, query) = authenticate_request(
                    leader.caller.as_ref(),
                    PEER_READ_OPERATION,
                    leader.local_node_id,
                    request.request,
                )
                .unwrap();
                decode_service_message::<()>(&query)?;
                let node = leader.active().unwrap();
                let response = answer_elsewhere(&runtime, node.read_linearizable_view());
                encode_service_message(&response)?
            }
            _ => {
                return Err(PluginError::UnsupportedHostOperation {
                    operation: "unexpected forwarded invocation",
                });
            }
        };
        let response = bmux_plugin_sdk::encode_service_message(
            &Result::<Vec<u8>, ConnectionError>::Ok(response_payload),
        )?;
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

fn command(id: u128, workspace: u128) -> ControlCommand {
    ControlCommand {
        schema_version: 1,
        principal_id: "principal:forward".to_string(),
        command_id: CommandId {
            value: switchy_uuid::Uuid::from_u128(id),
        },
        issued_at_unix_ms: u64::try_from(id).unwrap(),
        request: ControlCommandRequest::CreateWorkspace {
            workspace_id: WorkspaceId {
                value: switchy_uuid::Uuid::from_u128(workspace),
            },
            name: Some(format!("forwarded-{workspace}")),
        },
    }
}

/// A leader's and a joined member's callers; the member joins with
/// `capabilities` (the default join role when `None`).
pub fn enrolled_forwarding_callers(
    capabilities: Option<bmux_cluster_plugin_api::cluster_types::ClusterNodeCapabilities>,
) -> (
    Arc<ForwardingCaller>,
    Arc<ForwardingCaller>,
    crate::ClusterJoinResult,
) {
    let leader_caller = Arc::new(ForwardingCaller::default());
    let caller = Arc::new(ForwardingCaller::default());
    crate::membership::load_or_create_node_identity(leader_caller.as_ref()).unwrap();
    let follower_identity =
        crate::membership::load_or_create_node_identity(caller.as_ref()).unwrap();
    crate::membership::initialize_cluster(leader_caller.as_ref(), None, None).unwrap();
    crate::membership::configure_local_consensus_endpoint(
        leader_caller.as_ref(),
        Some("tls://leader:7443"),
    )
    .unwrap();
    let token = crate::membership::create_enrollment_token(
        leader_caller.as_ref(),
        "forwarding",
        "tls://leader:7443",
        Some(60_000),
        capabilities,
    )
    .unwrap();
    let signed =
        crate::membership::decode_and_verify_enrollment_token(&token.token, crate::now_unix_ms())
            .unwrap();
    let endpoint = Some("tls://follower:7443".to_string());
    let protocol = crate::membership::current_protocol_offer();
    let possession_signature = crate::membership::create_enrollment_possession_proof(
        caller.as_ref(),
        &signed,
        endpoint.clone(),
        None,
        &protocol,
    )
    .unwrap();
    let enrollment = crate::membership::redeem_enrollment(
        leader_caller.as_ref(),
        &bmux_cluster_plugin_api::cluster_command::client::RedeemEnrollmentRequest {
            token: token.token.clone(),
            node_id: follower_identity.node_id().to_string(),
            public_key: follower_identity.public_key().to_string(),
            endpoint,
            transport: None,
            protocol,
            possession_signature,
        },
    )
    .unwrap();
    crate::membership::adopt_join_result(
        caller.as_ref(),
        &bmux_cluster_plugin_api::cluster_command::client::JoinRequest {
            token: token.token,
            issuer: "tls://leader:7443".into(),
            enrollment_result: enrollment.clone(),
        },
    )
    .unwrap();
    (leader_caller, caller, enrollment)
}

async fn start_forwarding_nodes(
    leader_root: &TempDir,
    follower_root: &TempDir,
    leader_id: NodeId,
    follower_id: NodeId,
    cluster_id: &str,
) -> (ConsensusNode, ConsensusNode) {
    use crate::consensus_runtime::Provisioning;
    let network = crate::consensus_runtime::tests::MemoryNetwork::default();
    let leader = crate::consensus_runtime::tests::start_node_as(
        leader_root.path(),
        cluster_id,
        leader_id,
        &network,
        Provisioning::Founder {
            endpoint: "tls://leader:7443".into(),
        },
    )
    .await;
    let follower = crate::consensus_runtime::tests::start_node_as(
        follower_root.path(),
        cluster_id,
        follower_id,
        &network,
        Provisioning::Joiner,
    )
    .await;
    crate::consensus_runtime::tests::wait_for_leader(&[&leader]).await;
    leader
        .change_voters(std::collections::BTreeMap::from([
            (leader_id, "tls://leader:7443".to_string()),
            (follower_id, "tls://follower:7443".to_string()),
        ]))
        .await
        .unwrap();
    (leader, follower)
}

/// Two forwarded mutations, then a forwarded read: each is a fresh peer
/// proof followed by the signed request.
fn expected_forwarded_requests() -> Vec<String> {
    ["cluster-peer-mutate/v1/mutate"; 2]
        .into_iter()
        .chain(["cluster-peer-read/v1/read_linearizable"])
        .flat_map(|request| {
            [
                "cluster-peer-auth/v1/challenge".to_string(),
                request.to_string(),
            ]
        })
        .collect()
}

/// Waits until `follower` has applied what `leader` has applied now.
async fn applied_as_far_as(
    follower: &crate::consensus_runtime::ConsensusNode,
    leader: &crate::consensus_runtime::ConsensusNode,
) {
    let decided = leader.control_revision();
    let mut applied = follower.revision_watch();
    tokio::time::timeout(
        std::time::Duration::from_secs(120),
        applied.wait_for(|revision| *revision >= decided),
    )
    .await
    .expect("the follower applies the command")
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn follower_forwards_mutations_and_linearizable_reads_once() {
    let leader_root = TempDir::new().unwrap();
    let follower_root = TempDir::new().unwrap();
    let (leader_caller, caller, enrollment) = enrolled_forwarding_callers(None);
    let leader_identity = crate::membership::load_node_identity(leader_caller.as_ref())
        .unwrap()
        .unwrap();
    let follower_identity = crate::membership::load_node_identity(caller.as_ref())
        .unwrap()
        .unwrap();
    let leader_id = *leader_identity.node_id();
    let follower_id = *follower_identity.node_id();
    let (leader, follower) = start_forwarding_nodes(
        &leader_root,
        &follower_root,
        leader_id,
        follower_id,
        &enrollment.member.cluster_id,
    )
    .await;

    let registry = ConsensusNodeRegistry::default();
    registry.insert(leader_id, leader.clone()).unwrap();
    registry.insert(follower_id, follower.clone()).unwrap();
    crate::consensus_membership::publish_members(
        leader.clone(),
        &leader_id.to_string(),
        enrollment.members,
    )
    .await
    .unwrap();
    let leader_service = Arc::new(ControlServiceHandle::new(
        leader_caller,
        leader_id,
        registry.clone(),
    ));
    caller.set_leader(leader_service);
    let follower_service = ControlServiceHandle::new(caller.clone(), follower_id, registry.clone());

    let before = leader.read_linearizable_view().await.unwrap();
    let mut metadata_bypass = command(99, 999);
    metadata_bypass.request = ControlCommandRequest::SetMemberState {
        node_id: before.members[0].node_id.clone(),
        expected_credential_serial: before.members[0].credential_serial.clone(),
        state: bmux_cluster_plugin_api::cluster_types::ClusterMemberState::Left,
    };
    assert!(matches!(
        follower_service.mutate(metadata_bypass.clone()).await,
        Err(bmux_cluster_plugin_api::cluster_types::ControlServiceError::Rejected { .. })
    ));
    metadata_bypass.request = ControlCommandRequest::UpsertMember {
        member: before.members[0].clone(),
    };
    assert!(matches!(
        follower_service.mutate(metadata_bypass).await,
        Err(bmux_cluster_plugin_api::cluster_types::ControlServiceError::Rejected { .. })
    ));
    assert_eq!(
        leader.read_linearizable_view().await.unwrap().revision,
        before.revision
    );
    follower_service.mutate(command(1, 100)).await.unwrap();
    caller
        .drop_next_mutation_response
        .store(true, switchy_thread::sync::atomic::Ordering::SeqCst);
    let lost = follower_service.mutate(command(2, 200)).await.unwrap_err();
    assert!(matches!(
        lost,
        bmux_cluster_plugin_api::cluster_types::ControlServiceError::RuntimeUnavailable {
            reason
        } if reason.contains("retry the same CommandId")
    ));
    // Its effect has reached the follower, which then answers the retry itself: a decided command
    // is only looked up.
    applied_as_far_as(&follower, &leader).await;
    let replay = follower_service.mutate(command(2, 200)).await.unwrap();
    assert_eq!(replay.command_id.value, switchy_uuid::Uuid::from_u128(2));
    let view = follower_service.read_linearizable().await.unwrap();
    assert_eq!(view.consistency, ControlReadConsistency::Linearizable);
    assert!(
        view.workspaces
            .iter()
            .any(|workspace| workspace.workspace_id.value == switchy_uuid::Uuid::from_u128(100))
    );
    assert!(
        view.workspaces
            .iter()
            .any(|workspace| workspace.workspace_id.value == switchy_uuid::Uuid::from_u128(200))
    );
    assert_eq!(
        *caller.forwarded.lock().unwrap(),
        expected_forwarded_requests()
    );

    assert_bounded_forwarding(&caller, &follower_service, &leader).await;
    activate_bounded_members(&leader).await;
    assert_activated_forwarding(&caller, &follower_service, &leader).await;
    assert_incompatible_forwarding(&caller, &follower_service).await;
    assert_redirect_stops(&caller, &follower_service, follower_id, registry).await;
    leader.shutdown().await.unwrap();
    follower.shutdown().await.unwrap();
}

/// A request that reached this node on a remote member's admitted stream: it
/// reads this node's storage, but the connections plugin refuses its endpoint
/// invocations (only a local caller or the host's own work may invoke one).
#[derive(Clone)]
struct AdmittedRequest(Arc<ForwardingCaller>);

impl ServiceCaller for AdmittedRequest {
    // The fake answers the asynchronous route as its synchronous one.
    fn call_service_async(
        &self,
        request: bmux_plugin_sdk::HostServiceOwnedRequest,
    ) -> bmux_plugin_sdk::definition::PluginFuture<'_, bmux_plugin_sdk::Result<Vec<u8>>> {
        Box::pin(std::future::ready(self.call_service_raw(
            &request.capability,
            request.kind,
            &request.interface,
            &request.operation,
            request.payload,
        )))
    }

    fn host_connection(&self) -> Option<&bmux_plugin_sdk::HostConnectionInfo> {
        self.0.host_connection()
    }

    fn call_service_raw(
        &self,
        capability: &str,
        kind: ServiceKind,
        interface_id: &str,
        operation: &str,
        payload: Vec<u8>,
    ) -> PluginResult<Vec<u8>> {
        if interface_id == connections_commands::INTERFACE_ID.as_str() {
            return Err(PluginError::ServiceProtocol {
                details: "endpoint invocation requires a local caller".into(),
            });
        }
        self.0
            .call_service_raw(capability, kind, interface_id, operation, payload)
    }

    fn execute_kernel_request(
        &self,
        request: bmux_ipc::Request,
    ) -> PluginResult<bmux_ipc::ResponsePayload> {
        self.0.execute_kernel_request(request)
    }
}

/// A follower serving a remote member's request (a joining voter's promotion,
/// say) reads authoritative membership from the leader as the plugin: the
/// forwarded read is this node's own cluster work, not the remote caller's,
/// whose origin may not invoke this machine's endpoints.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn follower_forwards_membership_reads_for_admitted_requests_as_the_plugin() {
    let leader_root = TempDir::new().unwrap();
    let follower_root = TempDir::new().unwrap();
    let (leader_caller, plugin, enrollment) =
        enrolled_forwarding_callers(Some(crate::membership::initializer_capabilities()));
    let leader_id = *crate::membership::load_node_identity(leader_caller.as_ref())
        .unwrap()
        .unwrap()
        .node_id();
    let follower_id = *crate::membership::load_node_identity(plugin.as_ref())
        .unwrap()
        .unwrap()
        .node_id();
    let (leader, follower) = start_forwarding_nodes(
        &leader_root,
        &follower_root,
        leader_id,
        follower_id,
        &enrollment.member.cluster_id,
    )
    .await;
    let registry = ConsensusNodeRegistry::default();
    registry.insert(leader_id, leader.clone()).unwrap();
    registry.insert(follower_id, follower.clone()).unwrap();
    crate::consensus_membership::publish_members(
        leader.clone(),
        &leader_id.to_string(),
        enrollment.members.clone(),
    )
    .await
    .unwrap();
    // The follower finds the leader's endpoint in the membership it applied.
    crate::consensus_runtime::tests::wait_for_revision(
        &follower,
        leader.read_stale_view().unwrap().revision,
    )
    .await;
    plugin.set_leader(Arc::new(ControlServiceHandle::new(
        leader_caller,
        leader_id,
        registry.clone(),
    )));
    let request = AdmittedRequest(plugin.clone());

    let members = crate::authoritative_members_via(&request, &registry, Some(&plugin))
        .await
        .unwrap();
    assert_eq!(
        members
            .members
            .iter()
            .map(|member| member.node_id.clone())
            .collect::<std::collections::BTreeSet<_>>(),
        enrollment
            .members
            .iter()
            .map(|member| member.node_id.clone())
            .collect()
    );
    assert_eq!(
        *plugin.forwarded.lock().unwrap(),
        [
            "cluster-peer-auth/v1/challenge",
            "cluster-peer-read/v1/read_linearizable"
        ]
    );
    leader.shutdown().await.unwrap();
    follower.shutdown().await.unwrap();
}

const LEADER: &str = "tls://leader:7443";
const FOLLOWER: &str = "tls://follower:7443";

/// A leader and a follower, both workers, and the follower's control service.
struct WorkspaceCluster {
    leader: ConsensusNode,
    follower: ConsensusNode,
    caller: Arc<ForwardingCaller>,
    service: ControlServiceHandle<ForwardingCaller>,
    _roots: [TempDir; 2],
}

impl WorkspaceCluster {
    async fn start() -> Self {
        let roots = [TempDir::new().unwrap(), TempDir::new().unwrap()];
        let (leader_caller, caller, enrollment) =
            enrolled_forwarding_callers(Some(crate::membership::initializer_capabilities()));
        let node_id = |caller: &ForwardingCaller| {
            *crate::membership::load_node_identity(caller)
                .unwrap()
                .unwrap()
                .node_id()
        };
        let (leader_id, follower_id) = (node_id(&leader_caller), node_id(&caller));
        let (leader, follower) = start_forwarding_nodes(
            &roots[0],
            &roots[1],
            leader_id,
            follower_id,
            &enrollment.member.cluster_id,
        )
        .await;
        let registry = ConsensusNodeRegistry::default();
        registry.insert(leader_id, leader.clone()).unwrap();
        registry.insert(follower_id, follower.clone()).unwrap();
        crate::consensus_membership::publish_members(
            leader.clone(),
            &leader_id.to_string(),
            enrollment.members,
        )
        .await
        .unwrap();
        // The follower finds the leader's endpoint in the membership it applied.
        crate::consensus_runtime::tests::wait_for_revision(
            &follower,
            leader.read_stale_view().unwrap().revision,
        )
        .await;
        caller.set_leader(Arc::new(ControlServiceHandle::new(
            leader_caller,
            leader_id,
            registry.clone(),
        )));
        let service = ControlServiceHandle::new(caller.clone(), follower_id, registry);
        Self {
            leader,
            follower,
            caller,
            service,
            _roots: roots,
        }
    }

    async fn stop(self) {
        self.leader.shutdown().await.unwrap();
        self.follower.shutdown().await.unwrap();
    }

    /// What the leader's reconciler commits for the next launch.
    async fn settle_next_launch(
        &self,
        availability: bmux_cluster_plugin_api::cluster_types::PaneAvailability,
        reason: Option<&str>,
    ) {
        use bmux_cluster_plugin_api::cluster_types::PaneAvailability;
        let pane = loop {
            let view = self.leader.read_linearizable_view().await.unwrap();
            let pending = view.panes.into_iter().find(|pane| {
                pane.execution.is_some() && pane.availability == PaneAvailability::Pending
            });
            if let Some(pane) = pending {
                break pane;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        };
        self.commit(ControlCommandRequest::SetPaneAvailability {
            pane_id: pane.pane_id,
            expected_revision: pane.revision,
            assignment: pane.execution.unwrap(),
            availability,
            reason: reason.map(ToString::to_string),
        })
        .await;
    }

    async fn commit(&self, request: ControlCommandRequest) {
        let mut command = command(0, 0);
        command.command_id.value = switchy_uuid::Uuid::new_v4();
        command.request = request;
        let response = self.leader.mutate(command).await.unwrap();
        assert!(
            matches!(
                response.result,
                bmux_cluster_plugin_api::cluster_types::ControlCommandResult::Accepted { .. }
            ),
            "{response:?}"
        );
    }

    /// Creates workspace `dev` on the leader while its launch ends like this.
    async fn create(
        &self,
        availability: bmux_cluster_plugin_api::cluster_types::PaneAvailability,
        reason: Option<&str>,
    ) -> Result<
        bmux_cluster_plugin_api::cluster_workspace_types::WorkspacePlaced,
        ControlServiceError,
    > {
        tokio::join!(
            crate::workspace_service::create(&self.service, "dev", launch_on_leader()),
            self.settle_next_launch(availability, reason),
        )
        .0
    }
}

fn launch_on_leader() -> bmux_cluster_plugin_api::cluster_workspace_types::WorkspaceLaunch {
    bmux_cluster_plugin_api::cluster_workspace_types::WorkspaceLaunch {
        node: Some(LEADER.to_string()),
        program: None,
        args: Vec::new(),
        cols: 80,
        rows: 24,
    }
}

fn reason_of<T: std::fmt::Debug>(result: Result<T, ControlServiceError>) -> String {
    match result.unwrap_err() {
        ControlServiceError::Rejected {
            error:
                bmux_cluster_plugin_api::cluster_types::ControlCommandError::InvalidTransition {
                    reason,
                },
        } => reason,
        other => panic!("{other:?}"),
    }
}

/// The leader starts panes, so a member asks it which workers can be reached;
/// only a leader of an earlier release leaves the member to look for itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pane_is_placed_by_what_the_leader_observes() {
    use bmux_cluster_plugin_api::cluster_types::MemberLivenessState;
    let cluster = WorkspaceCluster::start().await;
    let view = cluster
        .service
        .read_linearizable_or_forward()
        .await
        .unwrap();
    let liveness = |observed: &[bmux_cluster_plugin_api::cluster_types::MemberStatus],
                    endpoint: &str| {
        observed
            .iter()
            .find(|status| status.member.endpoint.as_deref() == Some(endpoint))
            .map(|status| status.liveness)
    };

    // Nothing answers the leader's own calls.
    let observed = crate::workspace_service::observe(&cluster.service, &view, None)
        .await
        .unwrap();
    assert_eq!(
        liveness(&observed, LEADER),
        Some(MemberLivenessState::Local)
    );
    assert_eq!(
        liveness(&observed, FOLLOWER),
        Some(MemberLivenessState::Unreachable)
    );
    let observed = crate::workspace_service::observe(&cluster.service, &view, Some(FOLLOWER))
        .await
        .unwrap();
    assert_eq!(observed.len(), 1);
    let error =
        crate::workspace_service::choose_member(&view, &observed, Some(FOLLOWER)).unwrap_err();
    assert!(error.contains("cannot be reached"), "{error}");

    cluster
        .caller
        .earlier_leader
        .store(true, switchy_thread::sync::atomic::Ordering::SeqCst);
    let observed = crate::workspace_service::observe(&cluster.service, &view, None)
        .await
        .unwrap();
    assert_eq!(
        liveness(&observed, FOLLOWER),
        Some(MemberLivenessState::Local)
    );
    assert!(matches!(
        liveness(&observed, LEADER),
        Some(MemberLivenessState::Reachable | MemberLivenessState::Untrusted)
    ));
    cluster.stop().await;
}

/// A queued launch can be cancelled, and a failed one does not keep its name.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_queued_workspace_is_cancelled_and_a_failed_one_replaced() {
    use bmux_cluster_plugin_api::cluster_types::{ControlCommandError, PaneAvailability};
    let cluster = WorkspaceCluster::start().await;
    let service = &cluster.service;

    let waits = Some("leader cannot be reached");
    let queued = reason_of(cluster.create(PaneAvailability::Unavailable, waits).await);
    let again =
        reason_of(crate::workspace_service::create(service, "dev", launch_on_leader()).await);
    for reason in [queued, again] {
        assert!(
            reason.contains("still queued: leader cannot be reached")
                && reason.contains("bmux cluster workspace remove dev"),
            "{reason}"
        );
    }
    let removed = crate::workspace_service::remove(service, "dev")
        .await
        .unwrap();
    assert_eq!(removed.unconfirmed_node.as_deref(), Some(LEADER));
    let view = cluster.leader.read_linearizable_view().await.unwrap();
    assert_eq!((view.panes.len(), view.tabs.len()), (0, 0));
    assert_eq!(
        crate::workspace_service::list(service).await.unwrap().len(),
        0
    );
    assert!(matches!(
        crate::workspace_service::remove(service, "dev").await,
        Err(ControlServiceError::Rejected {
            error: ControlCommandError::NotFound { .. }
        })
    ));

    // Each replacement is a new execution in a new workspace.
    let mut executions = std::collections::BTreeSet::new();
    for _ in 0..2 {
        let failed = cluster
            .create(PaneAvailability::Failed, Some("refused"))
            .await;
        let reason = reason_of(failed);
        assert!(reason.contains("refused"), "{reason}");
        let view = cluster.leader.read_linearizable_view().await.unwrap();
        assert_eq!(view.panes.len(), 1);
        executions.insert(view.panes[0].execution.clone().unwrap().execution_id.value);
    }
    // A removal that was interrupted after its first step.
    let pane = cluster.leader.read_linearizable_view().await.unwrap().panes[0].clone();
    cluster
        .commit(ControlCommandRequest::RemovePane {
            pane_id: pane.pane_id,
            expected_revision: pane.revision,
            expected_generation: None,
        })
        .await;
    let placed = cluster.create(PaneAvailability::Ready, None).await.unwrap();
    assert_eq!(placed.warning, None);
    assert!(!placed.workspace.created);
    let view = cluster.leader.read_linearizable_view().await.unwrap();
    executions.insert(view.panes[0].execution.clone().unwrap().execution_id.value);
    assert_eq!(executions.len(), 3);

    let listed = crate::workspace_service::list(service).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!((listed[0].panes, listed[0].ready), (1, 1));
    assert!(matches!(
        crate::workspace_service::create(service, "dev", launch_on_leader()).await,
        Err(ControlServiceError::Rejected {
            error: ControlCommandError::AlreadyExists { .. }
        })
    ));
    let reason = reason_of(crate::workspace_service::remove(service, "dev").await);
    assert!(reason.contains("has a pane that started"), "{reason}");
    cluster.stop().await;
}

fn bounded_invocations(count: usize) -> Vec<String> {
    (0..count)
        .flat_map(|_| ["forwarding-protocol", "mutate-local"])
        .map(|operation| format!("cluster-bounded-control-command/v1/{operation}"))
        .collect()
}

async fn assert_incompatible_forwarding(
    caller: &ForwardingCaller,
    service: &ControlServiceHandle<ForwardingCaller>,
) {
    caller.forwarded.lock().unwrap().clear();
    caller
        .incompatible_protocol
        .store(true, switchy_thread::sync::atomic::Ordering::SeqCst);
    let result = bmux_cluster_plugin_api::cluster_bounded_control_command::ClusterBoundedControlCommandService::mutate(service, command(800, 800)).await;
    assert!(
        matches!(result, Err(ControlServiceError::RuntimeUnavailable { reason }) if reason.contains("unsupported bounded forwarding protocol"))
    );
    assert_eq!(
        *caller.forwarded.lock().unwrap(),
        vec!["cluster-bounded-control-command/v1/forwarding-protocol".to_string()]
    );
    caller
        .incompatible_protocol
        .store(false, switchy_thread::sync::atomic::Ordering::SeqCst);
}

async fn assert_redirect_stops(
    caller: &Arc<ForwardingCaller>,
    service: &ControlServiceHandle<ForwardingCaller>,
    follower_id: NodeId,
    registry: ConsensusNodeRegistry,
) {
    caller.set_leader(Arc::new(ControlServiceHandle::new(
        caller.clone(),
        follower_id,
        registry,
    )));
    caller.forwarded.lock().unwrap().clear();
    // Route the forwarded hop back to a follower with the same leader hint.
    // It must return guidance instead of recursively issuing another RPC.
    let result = bmux_cluster_plugin_api::cluster_bounded_control_command::ClusterBoundedControlCommandService::mutate(service, command(700, 700)).await;
    assert!(matches!(result, Err(ControlServiceError::NotLeader { .. })));
    assert_eq!(*caller.forwarded.lock().unwrap(), bounded_invocations(1));
}

async fn activate_bounded_members(leader: &ConsensusNode) {
    let issuer = crate::membership::NodeIdentity::new_for_test(51);
    for seed in [51, 52] {
        let identity = crate::membership::NodeIdentity::new_for_test(seed);
        let member = crate::membership::issue_test_member(
            &issuer,
            leader.cluster_id().parse().unwrap(),
            &identity,
            &format!("tls://127.0.0.1:{}", 49000 + seed),
            crate::membership::initializer_capabilities(),
            42,
        );
        let mut publish = command(u128::from(seed), 0);
        publish.request = ControlCommandRequest::UpsertMember { member };
        leader.mutate(publish).await.unwrap();
    }
    leader
        .activate_feature(crate::control_codec::FeatureActivationCommand {
            principal_id: "principal:forward".into(),
            command_id: CommandId {
                value: switchy_uuid::Uuid::from_u128(500),
            },
            issued_at_unix_ms: 500,
            expected_control_revision: leader.persisted_control_state().revision,
            read_schema_floor: 2,
            write_schema_floor: 2,
            feature: "bounded-control-command-v1".into(),
        })
        .await
        .unwrap();
}

async fn assert_activated_forwarding(
    caller: &ForwardingCaller,
    service: &ControlServiceHandle<ForwardingCaller>,
    leader: &ConsensusNode,
) {
    use bmux_cluster_plugin_api::cluster_bounded_control_command::ClusterBoundedControlCommandService;
    caller.forwarded.lock().unwrap().clear();
    caller
        .drop_next_mutation_response
        .store(true, switchy_thread::sync::atomic::Ordering::SeqCst);
    assert!(matches!(
        ClusterBoundedControlCommandService::mutate(service, command(600, 600)).await,
        Err(ControlServiceError::RuntimeUnavailable { .. })
    ));
    let revision = leader.persisted_control_state().revision;
    let response = ClusterBoundedControlCommandService::mutate(service, command(600, 600))
        .await
        .unwrap();
    assert_eq!(response.control_revision, revision);
    assert_eq!(leader.persisted_control_state().revision, revision);
    let mut oversized = command(601, 0);
    oversized.request = ControlCommandRequest::CompleteWorkflow {
        original_command_id: CommandId {
            value: switchy_uuid::Uuid::from_u128(600),
        },
        response: vec![0; 1_048_576],
    };
    assert!(matches!(
        ClusterBoundedControlCommandService::mutate(service, oversized).await,
        Err(ControlServiceError::Rejected { .. })
    ));
    assert_eq!(leader.persisted_control_state().revision, revision);
    assert_eq!(*caller.forwarded.lock().unwrap(), bounded_invocations(3));
}

async fn assert_bounded_forwarding(
    caller: &ForwardingCaller,
    follower_service: &ControlServiceHandle<ForwardingCaller>,
    leader: &ConsensusNode,
) {
    caller.forwarded.lock().unwrap().clear();
    let bounded = || {
        bmux_cluster_plugin_api::cluster_bounded_control_command::ClusterBoundedControlCommandService::mutate(follower_service, command(3, 300))
    };
    assert!(matches!(
        bounded().await,
        Err(ControlServiceError::Rejected { .. })
    ));
    caller
        .drop_next_mutation_response
        .store(true, switchy_thread::sync::atomic::Ordering::SeqCst);
    assert!(matches!(
        bounded().await,
        Err(ControlServiceError::RuntimeUnavailable { .. })
    ));
    assert!(matches!(
        bounded().await,
        Err(ControlServiceError::Rejected { .. })
    ));
    assert_eq!(*caller.forwarded.lock().unwrap(), bounded_invocations(3),);
    assert!(
        !leader
            .persisted_control_state()
            .workspaces
            .contains_key(&switchy_uuid::Uuid::from_u128(300))
    );
}
