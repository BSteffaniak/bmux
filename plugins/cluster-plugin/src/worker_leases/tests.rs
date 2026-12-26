use super::*;
use crate::membership::{ClusterId, NodeIdentity};
use bmux_cluster_plugin_api::cluster_types::{
    ClusterConsensusRole, ClusterNodeCapabilities, ExecutionAssignment, LogicalPaneId,
    LogicalPaneRecord, LogicalTabId, PaneAvailability, PaneRestartPolicy, PlacementIntent,
};

const WORKSPACE: u128 = 1;

fn id(value: u128) -> switchy_uuid::Uuid {
    switchy_uuid::Uuid::from_u128(value)
}

fn member(identity: &NodeIdentity) -> ClusterMember {
    let cluster: ClusterId = "cluster:00000000-0000-0000-0000-000000000001"
        .parse()
        .unwrap();
    crate::membership::issue_test_member(
        identity,
        cluster,
        identity,
        &format!("memory://{}", identity.node_id()),
        ClusterNodeCapabilities {
            consensus_role: ClusterConsensusRole::Voter,
            worker: true,
            ingress: true,
        },
        1,
    )
}

fn pane(execution: u128, generation: u64, worker: &NodeIdentity) -> LogicalPaneRecord {
    LogicalPaneRecord {
        pane_id: LogicalPaneId {
            value: id(execution + 100),
        },
        workspace_id: WorkspaceId {
            value: id(WORKSPACE),
        },
        tab_id: LogicalTabId { value: id(2) },
        name: None,
        restart_policy: PaneRestartPolicy::Manual,
        placement: PlacementIntent {
            explicit_node_id: None,
            required_labels: Vec::new(),
            preferred_labels: Vec::new(),
        },
        availability: PaneAvailability::Ready,
        availability_reason: None,
        execution: Some(ExecutionAssignment {
            node_id: worker.node_id().to_string(),
            generation,
            execution_id: ExecutionId {
                value: id(execution),
            },
        }),
        revision: 1,
    }
}

fn request(execution: u128, generation: u64) -> WorkerLeaseRequest {
    WorkerLeaseRequest {
        workspace_id: WorkspaceId {
            value: id(WORKSPACE),
        },
        execution_id: ExecutionId {
            value: id(execution),
        },
        generation,
        principal_id: "principal:test".to_string(),
    }
}

struct Leader {
    ledger: LeaseLedger,
    identity: NodeIdentity,
    other: NodeIdentity,
    term: u64,
    view: ControlStateView,
}

impl Leader {
    fn new() -> Self {
        let (identity, other) = (NodeIdentity::new_for_test(1), NodeIdentity::new_for_test(2));
        let mut view =
            crate::control_state::ControlState::new("cluster:00000000-0000-0000-0000-000000000001")
                .to_view(
                    bmux_cluster_plugin_api::cluster_types::ControlReadConsistency::Linearizable,
                );
        view.members = vec![member(&identity), member(&other)];
        view.panes = vec![pane(10, 1, &identity), pane(11, 1, &identity)];
        Self {
            ledger: LeaseLedger::default(),
            identity,
            other,
            term: 3,
            view,
        }
    }

    fn issue(
        &mut self,
        requester: &str,
        request: &WorkerLeaseRequest,
    ) -> Result<WorkerAuthority, ControlServiceError> {
        self.ledger
            .issue(
                &self.identity,
                self.term,
                &self.view,
                requester,
                request,
                1_000,
            )
            .map(|(authority, _)| authority)
    }

    fn sequence(&mut self, execution: u128) -> u64 {
        let requester = self.identity.node_id().to_string();
        self.issue(&requester, &request(execution, 1))
            .unwrap()
            .lease_sequence
    }
}

/// Members typing in turn, and one that restarted, rank equal; their leases are still told
/// apart and dated in order though the clock stands still.
#[test]
fn every_ingress_of_a_term_gets_the_same_sequence() {
    let mut leader = Leader::new();
    let (one, other) = (
        leader.identity.node_id().to_string(),
        leader.other.node_id().to_string(),
    );
    let leases: Vec<_> = [&one, &other, &one, &other]
        .into_iter()
        .map(|requester| leader.issue(requester, &request(10, 1)).unwrap())
        .collect();
    for pair in leases.windows(2) {
        assert_eq!(pair[0].lease_sequence, pair[1].lease_sequence);
        assert!(pair[0].lease_issued_at_unix_ms < pair[1].lease_issued_at_unix_ms);
        assert_ne!(pair[0].lease_id, pair[1].lease_id);
    }
    for lease in leases {
        assert_eq!((lease.control_term, &lease.issuer_node_id), (3, &one));
        crate::membership::verify_node_signature(
            &lease.issuer_node_id,
            &crate::worker_runtime::canonical_unsigned_authority(&lease).unwrap(),
            &lease.lease_signature,
        )
        .unwrap();
    }
}

#[test]
fn what_must_be_fenced_off_advances_the_sequence() {
    let mut leader = Leader::new();
    let (first, other) = (leader.sequence(10), leader.sequence(11));
    assert_eq!(leader.sequence(10), first);

    // A lifecycle lease ranks above the interactive ones before it, and below those after.
    let lifecycle = leader.ledger.next_lifecycle(&ExecutionId { value: id(10) });
    assert!(lifecycle > first);
    let after = leader.sequence(10);
    assert!(after > lifecycle);
    assert_eq!(
        leader.sequence(11),
        other,
        "another execution is not fenced"
    );

    // A revoked member's leases rank below everyone's next one.
    let revoked = leader.other.node_id().to_string();
    leader.view.members[1].state = ClusterMemberState::Revoked;
    assert!(leader.sequence(10) > after);
    assert!(leader.sequence(11) > other);
    assert!(matches!(
        leader.issue(&revoked, &request(10, 1)),
        Err(ControlServiceError::Rejected {
            error: ControlCommandError::MemberInactive { .. }
        })
    ));

    let before = leader.sequence(10);
    leader.term += 1;
    assert!(leader.sequence(10) > before);
}

#[test]
fn only_the_assigned_generation_gets_a_lease() {
    let mut leader = Leader::new();
    let requester = leader.identity.node_id().to_string();
    let first = leader.issue(&requester, &request(10, 1)).unwrap();
    leader.view.panes[0] = pane(10, 2, &leader.identity);
    assert!(matches!(
        leader.issue(&requester, &request(10, 1)),
        Err(ControlServiceError::Rejected {
            error: ControlCommandError::NotFound { .. }
        })
    ));
    let next = leader.issue(&requester, &request(10, 2)).unwrap();
    assert!(next.lease_sequence > first.lease_sequence);
    // An execution no longer assigned is forgotten.
    leader.view.panes.truncate(1);
    leader.issue(&requester, &request(10, 2)).unwrap();
    assert_eq!(leader.ledger.interactive.len(), 1);
}

/// ADR-0008's second counts from the end of the lease, also when that falls into the pause
/// between two renewals that fail.
#[test]
fn a_lease_that_runs_out_between_failed_renewals_has_lapsed() {
    let mut leader = Leader::new();
    let requester = leader.identity.node_id().to_string();
    let now = Instant::now();
    let slot = LeaseSlot::new();
    assert_eq!(slot.want(), (true, ACQUIRE_WAIT));
    assert!(slot.finish(Ok(HeldLease {
        endpoint: "memory://worker".to_string(),
        authority: leader.issue(&requester, &request(10, 1)).unwrap(),
        worker: member(&leader.identity),
        acquired_at: now,
        expires_at: now + Duration::from_secs(5),
        acquisition: Duration::ZERO,
        revision: 1,
    })));
    assert_eq!(slot.next_acquisition(), Some(now + RENEW_AFTER));
    assert!(slot.finish(Err(WorkerServiceError::Unavailable {
        reason: "no quorum".to_string(),
    })));
    slot.state().held.as_mut().unwrap().expires_at = Instant::now();
    assert_eq!(slot.next_acquisition(), None);
    assert_eq!(slot.want(), (true, LAPSED_WAIT));
}

/// The worker's member record changed, and nothing answers at its previous address: the grant
/// does not wait for that. While the record is the same, the authentication is used.
#[switchy_async::test]
async fn a_grant_for_another_member_record_does_not_wait_for_the_previous_address() {
    let mut leader = Leader::new();
    let requester = leader.identity.node_id().to_string();
    let (authority, worker) = leader
        .ledger
        .issue(
            &leader.identity,
            leader.term,
            &leader.view,
            &requester,
            &request(10, 1),
            1_000,
        )
        .unwrap();
    let grant = WorkerLeaseGrant {
        authority,
        worker: worker.clone(),
        control_revision: 1,
    };
    let granted = || std::future::ready(Ok(grant.clone()));
    let mut moved = worker.clone();
    moved.endpoint = Some("memory://previous".to_string());

    let answer = grant_and_authentication(granted(), std::future::pending(), Some(&moved));
    let (_, endpoint) = timeout(Duration::from_secs(60), answer)
        .await
        .expect("waited for the previous address")
        .unwrap();
    assert_eq!(endpoint, None);

    // It may as well have answered before the grant came.
    let answered = || std::future::ready(Some(Ok("memory://previous".to_string())));
    let (_, endpoint) = grant_and_authentication(granted(), answered(), Some(&moved))
        .await
        .unwrap();
    assert_eq!(endpoint, None);
    let (_, endpoint) = grant_and_authentication(granted(), answered(), Some(&worker))
        .await
        .unwrap();
    assert_eq!(endpoint, Some(Ok("memory://previous".to_string())));

    // One that did not answer is not asked again for the same grant.
    let silent = || {
        std::future::ready(Some(Err(WorkerServiceError::Unavailable {
            reason: "no answer".to_string(),
        })))
    };
    let (_, endpoint) = grant_and_authentication(granted(), silent(), Some(&worker))
        .await
        .unwrap();
    assert!(matches!(endpoint, Some(Err(_))), "{endpoint:?}");
}
