//! The cluster's services, run in both packaging modes by `TestHost`: a node
//! loads its identity, initializes a cluster with a consensus endpoint, and
//! its single-voter consensus runtime (driver, durable store and timers on
//! plug-rt) elects it, so a linearizable membership read answers with the
//! node as an active voter. The host's deactivation shuts the node down.
//! Tasks, timers and blocking work run on plug-rt and every wait is awaited,
//! so the same code runs bundled and inside a dynamic library.
#![cfg(unix)]

use bmux_cluster_plugin_api::cluster_types::{
    ClusterConsensusRole, ClusterMemberState, ControlServiceError,
};
use bmux_cluster_plugin_api::{cluster_command, cluster_control_state, cluster_query};
use bmux_connections_plugin_api::{peer_trust_commands, peer_trust_state, peer_trust_types};
use bmux_plugin_sdk::author::{self, Call};
use bmux_plugin_test::{Mode, TestHost};
use std::time::Duration;

/// The connections plugin's peer trust: this node has a transport identity
/// but pairs with no one, so reconciling member trust records problems only.
struct NoPeers;

fn unpaired<T>() -> author::Result<T> {
    Err(author::Error::failed("this test host pairs with no one"))
}

// Fakes answer at once; the traits are async by signature.
#[allow(clippy::unused_async_trait_impl)]
impl peer_trust_state::v1::PeerTrustState for NoPeers {
    async fn transport_identity(
        &self,
        _cx: &Call,
    ) -> author::Result<peer_trust_types::TransportIdentity> {
        Ok(peer_trust_types::TransportIdentity {
            host_key: bmux_plugin_sdk::rt::quic::SecretKey::generate()
                .public()
                .to_string(),
            device_key: bmux_plugin_sdk::rt::quic::SecretKey::generate()
                .public()
                .to_string(),
            addrs: Vec::new(),
            relay: None,
            host_name: "node-a".to_string(),
        })
    }
}

#[allow(clippy::unused_async_trait_impl)]
impl peer_trust_commands::v1::PeerTrustCommands for NoPeers {
    async fn admit_device(
        &self,
        _cx: &Call,
        _device_key: String,
        _name: String,
    ) -> author::Result<peer_trust_types::AdmittedDevice> {
        unpaired()
    }
    async fn revoke_device_key(&self, _cx: &Call, _device_key: String) -> author::Result<bool> {
        unpaired()
    }
    async fn ensure_saved_host(
        &self,
        _cx: &Call,
        _host: peer_trust_types::PeerHost,
    ) -> author::Result<peer_trust_types::EnsuredHost> {
        unpaired()
    }
    async fn forget_saved_host(
        &self,
        _cx: &Call,
        _alias: String,
        _host_key: String,
    ) -> author::Result<bool> {
        unpaired()
    }
}

/// Read committed control state once the node's election settles.
async fn read_elected(
    state: &cluster_control_state::v1::Client,
    mode: Mode,
) -> author::Result<bmux_cluster_plugin_api::cluster_types::ControlStateView> {
    let deadline = std::time::Instant::now() + bmux_test_support::wait::HANG_GUARD;
    loop {
        match state.read_linearizable().await? {
            Ok(view) => return Ok(view),
            Err(
                error @ (ControlServiceError::NotLeader { .. }
                | ControlServiceError::QuorumUnavailable { .. }
                | ControlServiceError::RuntimeUnavailable { .. }),
            ) if std::time::Instant::now() < deadline => {
                let _ = error;
                switchy_async::time::sleep(Duration::from_millis(50)).await;
            }
            Err(error) => {
                return Err(author::Error::failed(format!(
                    "{mode:?}: linearizable read failed: {error:?}"
                )));
            }
        }
    }
}

async fn contract(mode: Mode) -> author::Result<()> {
    let host = TestHost::new(mode)
        .fake::<dyn peer_trust_state::v1::PeerTrustState, _>(NoPeers)?
        .fake::<dyn peer_trust_commands::v1::PeerTrustCommands, _>(NoPeers)?
        .load(bmux_cluster_plugin::plugin_crate())
        .await?
        .start()
        .await?;
    let query = host.remote::<cluster_query::v1::Client>();
    let command = host.remote::<cluster_command::v1::Client>();
    let state = host.remote::<cluster_control_state::v1::Client>();

    // Activation loaded (or created) the node's identity; no cluster yet.
    let before = query.identity().await?;
    assert!(!before.node_id.is_empty(), "{mode:?}: {before:?}");
    assert_eq!(before.cluster_id, None, "{mode:?}: {before:?}");
    // Initializing with an endpoint founds the cluster and starts its
    // consensus runtime, which publishes the founding membership.
    let identity = command
        .init(Some("node-a".into()), Some("both-modes".into()))
        .await?;
    assert_eq!(identity.node_id, before.node_id, "{mode:?}");
    let cluster_id = identity.cluster_id.clone().expect("cluster id");
    assert_eq!(query.identity().await?.cluster_id, Some(cluster_id.clone()));

    // The sole voter elects itself: a linearizable read is served.
    let view = read_elected(&state, mode).await?;
    assert_eq!(view.cluster_id, cluster_id, "{mode:?}");
    let voter = view
        .members
        .iter()
        .find(|member| member.node_id == identity.node_id)
        .unwrap_or_else(|| panic!("{mode:?}: founder is a member: {view:?}"));
    assert_eq!(voter.state, ClusterMemberState::Active, "{mode:?}");
    assert_eq!(
        voter.capabilities.consensus_role,
        ClusterConsensusRole::Voter,
        "{mode:?}"
    );
    let members = query.members().await?;
    assert_eq!(members.cluster_id, Some(cluster_id), "{mode:?}");
    assert_eq!(members.members.len(), 1, "{mode:?}: {members:?}");

    // Deactivation shuts the consensus node down.
    host.shutdown().await
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn cluster_contract_bundled() {
    contract(Mode::Bundled).await.unwrap();
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn cluster_contract_dylib() {
    contract(Mode::Dylib).await.unwrap();
}
