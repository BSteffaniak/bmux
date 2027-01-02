use super::*;
use crate::consensus_network::forwarding_tests::{ForwardingCaller, enrolled_forwarding_callers};
use bmux_cluster_plugin_api::{
    cluster_command, cluster_control_state, cluster_peer_auth,
    cluster_types::{ControlReadConsistency, ControlServiceError, ControlStateView},
};
use bmux_connections_plugin_api::{
    connection_types::{ConnectionError, ServiceInvocation},
    connections_commands,
};
use bmux_plugin_sdk::{
    HostServiceOwnedRequest, PluginError, Result as PluginResult, ServiceKind,
    decode_service_message, definition::PluginFuture, encode_service_message, service_contract,
};
use switchy_thread::sync::{Arc, Mutex};

/// The commands of a voter that the next leader takes out of the voters, as an earlier request
/// asked, right after this machine read the members: from then on it hears of no leader.
struct RemovedMeanwhile {
    leaver: Arc<ForwardingCaller>,
    issuer: Arc<ForwardingCaller>,
    /// What the only read that a leader confirms says.
    view: Mutex<Option<ControlStateView>>,
}

impl RemovedMeanwhile {
    /// What this machine's own server answers.
    fn local(&self, interface: &str, operation: &str, payload: &[u8]) -> PluginResult<Vec<u8>> {
        match (interface, operation) {
            ("cluster-control-state/v1", "read_linearizable") => {
                service_contract::decode_for(
                    interface,
                    cluster_control_state::SERVICE_CONTRACT,
                    payload,
                )?;
                let view = self.view.lock().unwrap().take();
                encode_service_message(&view.ok_or(ControlServiceError::NotLeader {
                    leader_node_id: None,
                    leader_endpoint: None,
                }))
            }
            ("cluster-command/v1", "leave") => {
                let request: cluster_command::client::LeaveRequest =
                    decode_service_message(service_contract::decode_for(
                        interface,
                        cluster_command::SERVICE_CONTRACT,
                        payload,
                    )?)?;
                encode_service_message(
                    &crate::membership::commit_leave(self.leaver.as_ref(), &request.leave_id)
                        .unwrap(),
                )
            }
            _ => panic!("unexpected request {interface}/{operation}"),
        }
    }

    /// What the member that takes it out answers.
    fn remote(&self, invocation: &ServiceInvocation) -> PluginResult<Vec<u8>> {
        assert_eq!(invocation.target, "tls://leader:7443");
        let issuer = self.issuer.as_ref();
        let payload = &invocation.payload;
        match (
            invocation.interface_id.as_str(),
            invocation.operation.as_str(),
        ) {
            ("cluster-peer-auth/v1", "challenge") => {
                let request: cluster_peer_auth::client::ChallengeRequest =
                    decode_service_message(payload)?;
                encode_service_message(
                    &crate::membership::create_peer_auth_challenge(issuer, &request).unwrap(),
                )
            }
            ("cluster-peer-auth/v1", "authenticate") => {
                let request: cluster_peer_auth::client::AuthenticateRequest =
                    decode_service_message(payload)?;
                encode_service_message(
                    &crate::membership::authenticate_peer(issuer, &request).unwrap(),
                )
            }
            ("cluster-command/v1", "consensus_remove_voter") => {
                let request: cluster_command::client::ConsensusRemoveVoterRequest =
                    decode_service_message(payload)?;
                let members = list_members(issuer).unwrap();
                assert!(consensus_membership::removes_itself(
                    &request.authorization,
                    members.cluster_id.as_deref().unwrap(),
                ));
                encode_service_message(&members)
            }
            ("cluster-command/v1", "accept_leave") => {
                let request: ClusterCommandAcceptLeaveRequest = decode_service_message(payload)?;
                encode_service_message(&crate::membership::accept_leave(issuer, &request).unwrap())
            }
            (interface, operation) => panic!("unexpected request {interface}/{operation}"),
        }
    }
}

impl ServiceCaller for RemovedMeanwhile {
    fn call_service_async(
        &self,
        request: HostServiceOwnedRequest,
    ) -> PluginFuture<'_, PluginResult<Vec<u8>>> {
        Box::pin(std::future::ready(self.call_service_raw(
            &request.capability,
            request.kind,
            &request.interface,
            &request.operation,
            request.payload,
        )))
    }

    fn host_connection(&self) -> Option<&bmux_plugin_sdk::HostConnectionInfo> {
        self.leaver.host_connection()
    }

    fn call_service_raw(
        &self,
        capability: &str,
        kind: ServiceKind,
        interface: &str,
        operation: &str,
        payload: Vec<u8>,
    ) -> PluginResult<Vec<u8>> {
        if interface.starts_with("storage-") {
            return self
                .leaver
                .call_service_raw(capability, kind, interface, operation, payload);
        }
        let response = if interface == connections_commands::INTERFACE_ID.as_str() {
            assert_eq!(
                operation,
                connections_commands::OP_INVOKE_SERVICE.as_str(),
                "no other command of the connections plugin is needed"
            );
            let request: connections_commands::client::InvokeServiceRequest =
                decode_service_message(service_contract::decode_for(
                    interface,
                    connections_commands::SERVICE_CONTRACT,
                    &payload,
                )?)?;
            let answer = self.remote(&request.invocation)?;
            encode_service_message(&Ok::<_, ConnectionError>(answer))?
        } else {
            self.local(interface, operation, &payload)?
        };
        Ok(service_contract::encode_response(&response))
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

/// A leave that a leadership change interrupted is asked for again, while the next leader may
/// finish it at any time. The member that is asked still answers, though this machine is out of
/// the voters by then.
#[tokio::test]
async fn a_voter_taken_out_after_it_read_the_members_leaves() {
    let (issuer, leaver, enrollment) =
        enrolled_forwarding_callers(Some(crate::membership::initializer_capabilities()));
    let node_id = enrollment.member.node_id.clone();
    let prepared = crate::membership::prepare_leave(leaver.as_ref()).unwrap();
    let context = RemovedMeanwhile {
        leaver: Arc::clone(&leaver),
        issuer: Arc::clone(&issuer),
        view: Mutex::new(Some(ControlStateView {
            schema_version: 1,
            cluster_id: enrollment.member.cluster_id,
            revision: 1,
            membership_epoch: Some("epoch".into()),
            members: enrollment.members,
            workspaces: Vec::new(),
            tabs: Vec::new(),
            panes: Vec::new(),
            pending_workflows: Vec::new(),
            consistency: ControlReadConsistency::Linearizable,
        })),
    };

    assert_eq!(leave_prepared(&context, &prepared).await, Ok(EXIT_OK));

    let left = list_members(issuer.as_ref())
        .unwrap()
        .members
        .into_iter()
        .find(|member| member.node_id == node_id)
        .unwrap();
    assert_eq!(left.state, ClusterMemberState::Left);
    assert_eq!(list_members(leaver.as_ref()).unwrap().cluster_id, None);
}

#[test]
fn a_join_goes_on_for_a_while_and_for_three_attempts_at_least() {
    let now = bmux_plugin_sdk::rt::time::Instant::now();
    let allowed = |attempt, until| StartsOver { attempt, until }.allowed();
    // Attempts that are interrupted quickly, by a cluster that elects again and again.
    assert!(allowed(20, now + StartsOver::FOR));
    assert!(!allowed(StartsOver::ATTEMPTS, now));
    // Attempts that each took longer than that.
    assert!(allowed(StartsOver::ATTEMPTS - 1, now));
}
