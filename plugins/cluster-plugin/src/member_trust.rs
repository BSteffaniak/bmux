//! Paired-transport trust derived from committed cluster membership.
//!
//! Every active member records its machine's transport identity (host key,
//! device key, address hints) in its member record, bound into its enrollment
//! possession proof. Each node turns committed membership into connections
//! state: every member, this node included, is saved as a host under its
//! advertised endpoint (a saved host that is this machine is reached over the
//! local socket), and every other member's device is admitted with the full
//! role. Membership already lets members run programs on each other, so it
//! implies full mutual trust; pairing alone still never grants membership.
//!
//! Only entries this module created, and the pairing a cluster invite made
//! (claimed once the join succeeds), are recorded as cluster-owned. Only
//! those are removed: a member's when it leaves, is revoked, or changes keys,
//! and all of them when this node leaves or is revoked itself. A member
//! missing from a membership list is not removed: an issuer admits a joiner
//! before the joiner's membership commits. Saved hosts and devices the owner
//! created by hand are never changed.
use crate::ClusterRuntimeOps;
use crate::membership::{
    enrolled_devices, load_cluster_id, load_identity_record, store_identity_record,
};
use bmux_cluster_plugin_api::cluster_types::{ClusterMember, ClusterMemberState, MemberTransport};
use bmux_connections_plugin_api::{
    hosting_types, peer_trust_commands, peer_trust_state, peer_trust_types,
};
use bmux_plugin::{ServiceCaller, ServiceCallerDispatchClient};
use bmux_plugin_sdk::rt::time::Instant;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::time::Duration;
use switchy_thread::sync::{Arc, Mutex, PoisonError};

/// What one plugin instance's reconcile passes share.
#[derive(Debug, Default, Clone)]
pub struct Passes(Arc<PassesInner>);

#[derive(Debug, Default)]
struct PassesInner {
    /// Passes run one at a time, so two member views never interleave their
    /// connections changes.
    turn: switchy_async::sync::Mutex<()>,
    /// When a pass first saw each member that left: the start of its
    /// [`LEAVE_GRACE`]. Lost on restart, which only lengthens the grace.
    leaves_seen: Mutex<BTreeMap<String, Instant>>,
}

const OWNED_STORAGE_KEY: &str = "cluster.transport.owned.v1";
const OWNED_VERSION: u8 = 1;

/// Connections entries this node created for members, by member node id.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnedTrust {
    version: u8,
    /// Admitted device keys.
    devices: BTreeMap<String, String>,
    /// Saved hosts: alias and pinned host key.
    hosts: BTreeMap<String, OwnedHost>,
    /// Members whose device the owner revoked by hand on this machine
    /// (`bmux remote revoke`), by node id: device key. They stay untrusted
    /// here while the cluster lists them; `cluster status` reports each.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    refused: BTreeMap<String, String>,
    /// Devices a `cluster invite` approved whose machine has not joined yet,
    /// by device key: when (unix ms) to revoke the device if no member carries
    /// it by then. Written before the approval, so an invite interrupted
    /// after approving leaves no untracked full pairing behind.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pending: BTreeMap<String, u64>,
}

/// What admitting a member's device did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    /// The device is newly active.
    Created,
    /// The device was already active (paired by hand, or admitted before).
    Existing,
    /// The owner revoked the device by hand: it stays revoked until it is
    /// paired again.
    OwnerRevoked,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnedHost {
    alias: String,
    host_key: String,
}

/// What one member needs on this node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wanted {
    node_id: String,
    alias: String,
    transport: MemberTransport,
    /// The local node is reached over the local socket: no device to admit.
    local: bool,
}

impl OwnedTrust {
    /// Pass what the cluster owns for a former member on to the member that joined with the same
    /// connection since: a machine that left and joined again, which is a new member then.
    fn hand_over(&mut self, wanted: &[Wanted]) {
        let former = |node_id: &str| wanted.iter().all(|want| want.node_id != node_id);
        for want in wanted.iter().filter(|want| !want.local) {
            let transport = &want.transport;
            for (node_id, host) in self.hosts.clone() {
                if former(&node_id)
                    && host.alias == want.alias
                    && host.host_key == transport.host_key
                {
                    self.hosts.remove(&node_id);
                    self.hosts.entry(want.node_id.clone()).or_insert(host);
                }
            }
            for (node_id, key) in self.devices.clone() {
                if former(&node_id) && key == transport.device_key {
                    self.devices.remove(&node_id);
                    self.devices.entry(want.node_id.clone()).or_insert(key);
                }
            }
        }
    }
}

/// The connections operations reconciliation uses; the production binding
/// calls the connections plugin's typed services.
pub trait PeerTrust {
    fn ensure_saved_host(
        &self,
        alias: &str,
        transport: &MemberTransport,
    ) -> impl Future<Output = Result<bool, String>> + Send;
    fn forget_saved_host(
        &self,
        alias: &str,
        host_key: &str,
    ) -> impl Future<Output = Result<bool, String>> + Send;
    fn admit_device(
        &self,
        device_key: &str,
        name: &str,
    ) -> impl Future<Output = Result<Admission, String>> + Send;
    fn revoke_device(&self, device_key: &str) -> impl Future<Output = Result<bool, String>> + Send;
}

/// How long members keep trusting a member that left: its leave commits in
/// steps (voter removal, then acceptance by its issuer) over the connection
/// that trust carries, so revoking at the first step would cut the rest.
pub const LEAVE_GRACE: Duration = Duration::from_secs(15);

/// What a membership list asks of this node: the members to trust (active,
/// with an advertised endpoint and a transport identity), the node ids of
/// members to remove (revoked, or left longer than [`LEAVE_GRACE`] ago), and
/// those that left more recently (kept for now). `release_all` removes
/// everything the cluster owns: this node is no longer a member.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    pub wanted: Vec<Wanted>,
    pub departed: Vec<String>,
    pub leaving: Vec<String>,
    pub release_all: bool,
    /// Devices of machines this node enrolled ([`enrolled_devices`]): their invite pairings
    /// are kept past their time, as their joins may be under way.
    pub enrolled: BTreeSet<String>,
    /// Now, in unix ms: invite pairings pending past this are revoked.
    pub now_unix_ms: u64,
}

impl Plan {
    const RELEASE_ALL: Self = Self {
        wanted: Vec::new(),
        departed: Vec::new(),
        leaving: Vec::new(),
        release_all: true,
        enrolled: BTreeSet::new(),
        now_unix_ms: 0,
    };

    /// Move members whose leave was first seen (recorded in `seen`) at least
    /// [`LEAVE_GRACE`] before `now` to `departed`. Returns when the next
    /// remaining one is due.
    fn settle(&mut self, now: Instant, seen: &mut BTreeMap<String, Instant>) -> Option<Instant> {
        seen.retain(|node_id, _| self.leaving.contains(node_id));
        let mut next = None::<Instant>;
        let leaving = std::mem::take(&mut self.leaving);
        for node_id in leaving {
            let due = *seen.entry(node_id.clone()).or_insert(now) + LEAVE_GRACE;
            if due <= now {
                self.departed.push(node_id);
            } else {
                next = Some(next.map_or(due, |next| next.min(due)));
                self.leaving.push(node_id);
            }
        }
        next
    }
}

#[must_use]
pub fn plan(members: &[ClusterMember], local_node_id: &str) -> Plan {
    // A node that was revoked releases at once. One that is leaving still
    // needs its trust to finish the leave and releases when the leave
    // commits locally (its cluster identity is then gone).
    if members.iter().any(|member| {
        member.node_id == local_node_id && member.state == ClusterMemberState::Revoked
    }) {
        return Plan::RELEASE_ALL;
    }
    let mut plan = Plan::default();
    for member in members {
        match member.state {
            ClusterMemberState::Active => {}
            ClusterMemberState::Revoked => {
                plan.departed.push(member.node_id.clone());
                continue;
            }
            ClusterMemberState::Left if member.node_id == local_node_id => continue,
            ClusterMemberState::Left => {
                plan.leaving.push(member.node_id.clone());
                continue;
            }
        }
        if let (Some(alias), Some(transport)) = (&member.endpoint, &member.transport) {
            plan.wanted.push(Wanted {
                node_id: member.node_id.clone(),
                alias: alias.clone(),
                transport: transport.clone(),
                local: member.node_id == local_node_id,
            });
        }
    }
    plan
}

/// Bring connections state in line with `plan`, updating `owned`. Returns
/// one message per member that could not be trusted (for example an alias
/// that already names a different saved host); other members still proceed.
pub async fn apply(
    peers: &(impl PeerTrust + Sync),
    owned: &mut OwnedTrust,
    plan: &Plan,
) -> Vec<String> {
    let mut problems = Vec::new();
    let wanted = plan.wanted.as_slice();
    let departed = |node_id: &str| plan.release_all || plan.departed.iter().any(|id| id == node_id);
    owned.hand_over(wanted);
    owned.refused.retain(|node_id, _| {
        !departed(node_id)
            && wanted
                .iter()
                .any(|want| &want.node_id == node_id && !want.local)
    });
    // Remove what this node owns for members that departed or changed first,
    // so a changed alias or key is re-created below.
    let stale_host = |node_id: &str, host: &OwnedHost| {
        departed(node_id)
            || wanted.iter().any(|want| {
                want.node_id == node_id
                    && (want.alias != host.alias || want.transport.host_key != host.host_key)
            })
    };
    let stale_hosts: Vec<_> = owned
        .hosts
        .iter()
        .filter(|(node_id, host)| stale_host(node_id, host))
        .map(|(node_id, host)| (node_id.clone(), host.clone()))
        .collect();
    for (node_id, host) in stale_hosts {
        match peers.forget_saved_host(&host.alias, &host.host_key).await {
            Ok(_) => {
                owned.hosts.remove(&node_id);
            }
            Err(error) => problems.push(format!("forgetting saved host {}: {error}", host.alias)),
        }
    }
    let stale_devices: Vec<_> = owned
        .devices
        .iter()
        .filter(|(node_id, key)| {
            departed(node_id)
                || wanted.iter().any(|want| {
                    &want.node_id == *node_id && (want.local || &want.transport.device_key != *key)
                })
        })
        .map(|(node_id, key)| (node_id.clone(), key.clone()))
        .collect();
    for (node_id, key) in stale_devices {
        match peers.revoke_device(&key).await {
            Ok(_) => {
                owned.devices.remove(&node_id);
            }
            Err(error) => problems.push(format!("revoking device of {node_id}: {error}")),
        }
    }
    settle_pending(peers, owned, plan, &mut problems).await;
    for want in wanted {
        match peers.ensure_saved_host(&want.alias, &want.transport).await {
            Ok(true) => {
                owned.hosts.insert(
                    want.node_id.clone(),
                    OwnedHost {
                        alias: want.alias.clone(),
                        host_key: want.transport.host_key.clone(),
                    },
                );
            }
            Ok(false) => {}
            Err(error) => problems.push(format!("saving member {}: {error}", want.alias)),
        }
        if want.local {
            continue;
        }
        match peers
            .admit_device(&want.transport.device_key, &want.alias)
            .await
        {
            Ok(Admission::Created) => {
                owned.refused.remove(&want.node_id);
                owned
                    .devices
                    .insert(want.node_id.clone(), want.transport.device_key.clone());
            }
            Ok(Admission::Existing) => {
                owned.refused.remove(&want.node_id);
            }
            // Not a problem to retry: the owner's revocation stands until
            // the device is paired again. `cluster status` reports it.
            Ok(Admission::OwnerRevoked) => {
                owned
                    .refused
                    .insert(want.node_id.clone(), want.transport.device_key.clone());
            }
            Err(error) => problems.push(format!("admitting member {}: {error}", want.alias)),
        }
    }
    problems
}

/// Invite pairings: claimed by the member that joined with the device, or
/// revoked once they expire (or this node leaves) without one. A machine this
/// node enrolled keeps its pairing until it is revoked: the change that makes
/// it a voter may be proposed, and then the cluster may need it to commit.
async fn settle_pending(
    peers: &(impl PeerTrust + Sync),
    owned: &mut OwnedTrust,
    plan: &Plan,
    problems: &mut Vec<String>,
) {
    let wanted = plan.wanted.as_slice();
    let pending: Vec<_> = owned
        .pending
        .iter()
        .map(|(key, at)| (key.clone(), *at))
        .collect();
    for (device_key, expires_at) in pending {
        if let Some(joined) = wanted
            .iter()
            .find(|want| !want.local && want.transport.device_key == device_key)
            .filter(|_| !plan.release_all)
        {
            owned
                .devices
                .entry(joined.node_id.clone())
                .or_insert_with(|| device_key.clone());
            owned.pending.remove(&device_key);
        } else if plan.release_all
            || (expires_at <= plan.now_unix_ms && !plan.enrolled.contains(&device_key))
        {
            match peers.revoke_device(&device_key).await {
                Ok(_) => {
                    owned.pending.remove(&device_key);
                }
                Err(error) => problems.push(format!(
                    "revoking an unclaimed invite pairing ({}): {error}",
                    &device_key[..device_key.len().min(12)]
                )),
            }
        }
    }
}

/// Reconcile this node's connections state with `members`. A node that holds
/// no cluster identity (it left) releases everything the cluster owns,
/// whatever `members` says.
///
/// The cluster's durable mutation lock is held only to read the owned record
/// and to write back what this pass changed (merged into the record as it is
/// then), never across the connections calls in between.
pub async fn reconcile<C>(
    passes: &Passes,
    caller: &C,
    local_node_id: &str,
    members: &[ClusterMember],
) -> Reconciled
where
    C: ServiceCaller + ClusterRuntimeOps + Sync,
{
    let failed = |problem: String| Reconciled {
        problems: vec![problem],
        recheck_at: None,
    };
    let _pass = passes.0.turn.lock().await;
    let (plan, before, recheck_at) = {
        let _guard = match caller.durable_mutation() {
            Ok(guard) => guard,
            Err(error) => return failed(format!("cluster storage is unavailable: {error}")),
        };
        let mut plan = match load_cluster_id(caller) {
            Ok(Some(_)) => plan(members, local_node_id),
            Ok(None) => Plan::RELEASE_ALL,
            Err(error) => return failed(error),
        };
        plan.now_unix_ms = crate::storage::now_unix_ms();
        plan.enrolled = match enrolled_devices(caller) {
            Ok(enrolled) => enrolled,
            Err(error) => return failed(error),
        };
        let recheck_at = plan.settle(
            Instant::now(),
            &mut passes
                .0
                .leaves_seen
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        match load_owned(caller) {
            Ok(owned) => (plan, owned, recheck_at),
            Err(error) => return failed(error),
        }
    };
    let mut owned = before.clone();
    let mut problems = apply(&Connections(caller), &mut owned, &plan).await;
    if owned != before
        && let Err(error) = store_changes(caller, &before, &owned)
    {
        problems.push(error);
    }
    for problem in &problems {
        switchy_log::warn!(%problem, "cluster member transport trust incomplete");
    }
    // Run again when the next invite pairing expires.
    let pending_due = owned
        .pending
        .values()
        .filter(|at| **at > plan.now_unix_ms)
        .min()
        .map(|at| Instant::now() + Duration::from_millis(at - plan.now_unix_ms));
    let recheck_at = match (recheck_at, pending_due) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    Reconciled {
        problems,
        recheck_at,
    }
}

/// Write what a pass changed (`before` to `after`) into the owned record as it
/// is now, under the durable mutation lock: entries others recorded meanwhile
/// (a claim) are kept.
fn store_changes<C: ClusterRuntimeOps>(
    caller: &C,
    before: &OwnedTrust,
    after: &OwnedTrust,
) -> Result<(), String> {
    fn merge<V: Clone + PartialEq>(
        before: &BTreeMap<String, V>,
        after: &BTreeMap<String, V>,
        current: &mut BTreeMap<String, V>,
    ) {
        for key in before.keys().chain(after.keys()) {
            if before.get(key) != after.get(key) {
                match after.get(key) {
                    Some(value) => current.insert(key.clone(), value.clone()),
                    None => current.remove(key),
                };
            }
        }
    }
    let _guard = caller.durable_mutation()?;
    let mut current = load_owned(caller)?;
    let loaded = current.clone();
    merge(&before.devices, &after.devices, &mut current.devices);
    merge(&before.hosts, &after.hosts, &mut current.hosts);
    merge(&before.refused, &after.refused, &mut current.refused);
    merge(&before.pending, &after.pending, &mut current.pending);
    if current == loaded {
        return Ok(());
    }
    store_identity_record(caller, OWNED_STORAGE_KEY, &current)
}

/// The outcome of one reconciliation pass.
#[derive(Debug, Default)]
pub struct Reconciled {
    /// Members that could not be trusted or released; retried later.
    pub problems: Vec<String>,
    /// When a member that left is due to be released: run again then.
    pub recheck_at: Option<Instant>,
}

/// An entry the invite flow created outside reconciliation, claimed for
/// `node_id` once that member joined so it is removed like the others.
pub enum Claim<'a> {
    /// The saved host a joiner paired with the invite's issuer.
    Host { alias: &'a str, host_key: &'a str },
    /// The device an issuer approved from the invite's pairing.
    Device { device_key: &'a str },
}

/// Record `claim` as cluster-owned for `node_id`, unless the cluster already
/// owns an entry of that kind for it.
///
/// # Errors
/// Fails when cluster storage is unavailable or the record is corrupt.
pub fn claim<C: ClusterRuntimeOps>(
    caller: &C,
    node_id: &str,
    claim: &Claim<'_>,
) -> Result<(), String> {
    let _guard = caller.durable_mutation()?;
    let mut owned = load_owned(caller)?;
    let before = owned.clone();
    match *claim {
        Claim::Host { alias, host_key } => {
            owned
                .hosts
                .entry(node_id.to_string())
                .or_insert_with(|| OwnedHost {
                    alias: alias.to_string(),
                    host_key: host_key.to_string(),
                });
        }
        Claim::Device { device_key } => {
            owned
                .devices
                .entry(node_id.to_string())
                .or_insert_with(|| device_key.to_string());
            owned.pending.remove(device_key);
        }
    }
    if owned == before {
        return Ok(());
    }
    store_identity_record(caller, OWNED_STORAGE_KEY, &owned)
}

/// Record that a `cluster invite` is about to approve `device_key`: unless a
/// member claims it first, reconciliation revokes it at `expires_at_unix_ms`.
///
/// # Errors
/// Fails when cluster storage is unavailable or the record is corrupt.
pub fn note_pending_invite<C: ClusterRuntimeOps>(
    caller: &C,
    device_key: &str,
    expires_at_unix_ms: u64,
) -> Result<(), String> {
    let _guard = caller.durable_mutation()?;
    let mut owned = load_owned(caller)?;
    owned
        .pending
        .insert(device_key.to_string(), expires_at_unix_ms);
    store_identity_record(caller, OWNED_STORAGE_KEY, &owned)
}

/// Forget a pending invite pairing (it was refused, or undone by hand).
///
/// # Errors
/// Fails when cluster storage is unavailable or the record is corrupt.
pub fn forget_pending_invite<C: ClusterRuntimeOps>(
    caller: &C,
    device_key: &str,
) -> Result<(), String> {
    let _guard = caller.durable_mutation()?;
    let mut owned = load_owned(caller)?;
    if owned.pending.remove(device_key).is_none() {
        return Ok(());
    }
    store_identity_record(caller, OWNED_STORAGE_KEY, &owned)
}

/// Whether the cluster paired `device_key`, not this machine's owner: by an invite no member
/// claimed yet, or for a member, maybe one that left.
///
/// # Errors
/// Fails when cluster storage is unavailable or the record is corrupt.
pub fn is_cluster_owned<C: ClusterRuntimeOps>(
    caller: &C,
    device_key: &str,
) -> Result<bool, String> {
    load_owned(caller).map(|owned| {
        owned.pending.contains_key(device_key)
            || owned.devices.values().any(|key| key == device_key)
    })
}

/// Revoke `device_key`, which the cluster paired, so the device can pair again.
///
/// # Errors
/// Fails when connections refuses it, or cluster storage is unavailable.
pub async fn release_device<C>(caller: &C, device_key: &str) -> Result<(), String>
where
    C: ClusterRuntimeOps + ServiceCaller + Sync,
{
    undo_pairing(caller, &Claim::Device { device_key }).await?;
    let _guard = caller.durable_mutation()?;
    let mut owned = load_owned(caller)?;
    owned.pending.remove(device_key);
    owned.devices.retain(|_, key| key != device_key);
    store_identity_record(caller, OWNED_STORAGE_KEY, &owned)
}

/// Whether an invite pairing waits to be claimed or revoked.
///
/// # Errors
/// Fails when cluster storage is unavailable or the record is corrupt.
pub fn has_pending_invites<C: ClusterRuntimeOps>(caller: &C) -> Result<bool, String> {
    load_owned(caller).map(|owned| !owned.pending.is_empty())
}

/// Remove an invite's pairing that never became a membership: the joiner's
/// saved host for the issuer, or the issuer's approved device.
///
/// # Errors
/// Fails when the connections plugin refuses or is unavailable.
pub async fn undo_pairing<C: ServiceCaller + Sync + ?Sized>(
    caller: &C,
    claim: &Claim<'_>,
) -> Result<(), String> {
    let peers = Connections(caller);
    match *claim {
        Claim::Host { alias, host_key } => peers.forget_saved_host(alias, host_key).await,
        Claim::Device { device_key } => peers.revoke_device(device_key).await,
    }
    .map(drop)
}

/// Members this machine refuses to trust because the owner revoked their
/// device by hand, by node id: device key (see [`OwnedTrust`]).
///
/// # Errors
/// Fails when cluster storage is unavailable or the record is corrupt.
pub fn refused_members<C: ClusterRuntimeOps>(
    caller: &C,
) -> Result<BTreeMap<String, String>, String> {
    load_owned(caller).map(|owned| owned.refused)
}

fn load_owned<C: ClusterRuntimeOps>(caller: &C) -> Result<OwnedTrust, String> {
    let Some(bytes) = load_identity_record(caller, OWNED_STORAGE_KEY)? else {
        return Ok(OwnedTrust {
            version: OWNED_VERSION,
            ..OwnedTrust::default()
        });
    };
    let owned: OwnedTrust = serde_json::from_slice(&bytes)
        .map_err(|error| format!("cluster-owned transport record is corrupt: {error}"))?;
    if owned.version != OWNED_VERSION {
        return Err(format!(
            "unsupported cluster-owned transport record version {}",
            owned.version
        ));
    }
    Ok(owned)
}

/// This machine's paired-transport identity, from the connections plugin.
///
/// # Errors
/// Fails when the connections plugin is unavailable or has no host.
pub async fn local_transport<C: ServiceCaller + Sync + ?Sized>(
    caller: &C,
) -> Result<(MemberTransport, String), String> {
    let mut client = ServiceCallerDispatchClient::new_async(caller);
    let identity = peer_trust_state::client::transport_identity(&mut client)
        .await
        .map_err(|error| format!("reading this machine's transport identity failed: {error}"))?;
    Ok((
        MemberTransport {
            host_key: identity.host_key,
            device_key: identity.device_key,
            addrs: identity.addrs,
            relay: identity.relay,
        },
        identity.host_name,
    ))
}

struct Connections<'a, C: ?Sized>(&'a C);

impl<C: ServiceCaller + Sync + ?Sized> PeerTrust for Connections<'_, C> {
    async fn ensure_saved_host(
        &self,
        alias: &str,
        transport: &MemberTransport,
    ) -> Result<bool, String> {
        let mut client = ServiceCallerDispatchClient::new_async(self.0);
        peer_trust_commands::client::ensure_saved_host(
            &mut client,
            peer_trust_types::PeerHost {
                alias: alias.to_string(),
                host_key: transport.host_key.clone(),
                addrs: transport.addrs.clone(),
                relay: transport.relay.clone(),
            },
        )
        .await
        .map(|ensured| ensured.created)
        .map_err(|error| error.to_string())
    }

    async fn forget_saved_host(&self, alias: &str, host_key: &str) -> Result<bool, String> {
        let mut client = ServiceCallerDispatchClient::new_async(self.0);
        peer_trust_commands::client::forget_saved_host(
            &mut client,
            alias.to_string(),
            host_key.to_string(),
        )
        .await
        .map_err(|error| error.to_string())
    }

    async fn admit_device(&self, device_key: &str, name: &str) -> Result<Admission, String> {
        let mut client = ServiceCallerDispatchClient::new_async(self.0);
        peer_trust_commands::client::admit_device(
            &mut client,
            device_key.to_string(),
            name.to_string(),
        )
        .await
        .map(|admitted| {
            if admitted.created {
                Admission::Created
            } else if admitted.device.state == hosting_types::DeviceState::Revoked {
                Admission::OwnerRevoked
            } else {
                Admission::Existing
            }
        })
        .map_err(|error| error.to_string())
    }

    async fn revoke_device(&self, device_key: &str) -> Result<bool, String> {
        let mut client = ServiceCallerDispatchClient::new_async(self.0);
        peer_trust_commands::client::revoke_device_key(&mut client, device_key.to_string())
            .await
            .map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use switchy_thread::sync::Mutex;

    #[derive(Default)]
    struct Fake {
        /// alias -> host key, the hosts the owner saved by hand included.
        hosts: Mutex<BTreeMap<String, String>>,
        /// Active device keys.
        devices: Mutex<Vec<String>>,
        /// Device keys the owner revoked by hand.
        owner_revoked: Mutex<Vec<String>>,
    }

    // The fake answers immediately (the trait's methods are async for the
    // production binding), and each method holds its lock for its whole short
    // body on purpose.
    #[allow(clippy::unused_async_trait_impl, clippy::significant_drop_tightening)]
    impl PeerTrust for Fake {
        async fn ensure_saved_host(
            &self,
            alias: &str,
            transport: &MemberTransport,
        ) -> Result<bool, String> {
            let mut hosts = self.hosts.lock().unwrap();
            match hosts.get(alias) {
                Some(key) if key == &transport.host_key => Ok(false),
                Some(_) => Err("different host".into()),
                None => {
                    hosts.insert(alias.into(), transport.host_key.clone());
                    Ok(true)
                }
            }
        }
        async fn forget_saved_host(&self, alias: &str, host_key: &str) -> Result<bool, String> {
            let mut hosts = self.hosts.lock().unwrap();
            if hosts.get(alias).is_some_and(|key| key == host_key) {
                hosts.remove(alias);
                return Ok(true);
            }
            Ok(false)
        }
        async fn admit_device(&self, device_key: &str, _name: &str) -> Result<Admission, String> {
            if self
                .owner_revoked
                .lock()
                .unwrap()
                .iter()
                .any(|key| key == device_key)
            {
                return Ok(Admission::OwnerRevoked);
            }
            let mut devices = self.devices.lock().unwrap();
            if devices.iter().any(|key| key == device_key) {
                return Ok(Admission::Existing);
            }
            devices.push(device_key.into());
            Ok(Admission::Created)
        }
        async fn revoke_device(&self, device_key: &str) -> Result<bool, String> {
            let mut devices = self.devices.lock().unwrap();
            let before = devices.len();
            devices.retain(|key| key != device_key);
            Ok(devices.len() != before)
        }
    }

    fn want(node: &str, alias: &str, host: &str, device: &str, local: bool) -> Wanted {
        Wanted {
            node_id: node.into(),
            alias: alias.into(),
            transport: MemberTransport {
                host_key: host.into(),
                device_key: device.into(),
                addrs: Vec::new(),
                relay: None,
            },
            local,
        }
    }

    #[switchy_async::test]
    async fn members_are_saved_and_admitted_and_the_local_node_only_saved() {
        let fake = Fake::default();
        let mut owned = OwnedTrust::default();
        let wanted = Plan {
            wanted: vec![
                want("n1", "laptop", "h1", "d1", true),
                want("n2", "desktop", "h2", "d2", false),
            ],
            ..Plan::default()
        };
        assert_eq!(
            apply(&fake, &mut owned, &wanted).await,
            Vec::<String>::new()
        );
        assert_eq!(fake.hosts.lock().unwrap().len(), 2);
        assert_eq!(*fake.devices.lock().unwrap(), vec!["d2".to_string()]);
        assert_eq!(owned.hosts.len(), 2);
        assert_eq!(owned.devices.len(), 1);
        // Idempotent.
        let before = owned.clone();
        assert_eq!(
            apply(&fake, &mut owned, &wanted).await,
            Vec::<String>::new()
        );
        assert_eq!(owned, before);
    }

    #[switchy_async::test]
    async fn departed_members_lose_only_what_the_cluster_created() {
        let fake = Fake::default();
        // The owner paired with `desktop` by hand: its host and device are not ours.
        fake.hosts
            .lock()
            .unwrap()
            .insert("desktop".into(), "h2".into());
        fake.devices.lock().unwrap().push("d2".into());
        let mut owned = OwnedTrust::default();
        let all = Plan {
            wanted: vec![
                want("n2", "desktop", "h2", "d2", false),
                want("n3", "server", "h3", "d3", false),
            ],
            ..Plan::default()
        };
        assert_eq!(apply(&fake, &mut owned, &all).await, Vec::<String>::new());
        assert_eq!(owned.hosts.len(), 1);
        assert_eq!(owned.devices.len(), 1);

        // Absent from a list (for example not yet committed): kept.
        assert_eq!(
            apply(&fake, &mut owned, &Plan::default()).await,
            Vec::<String>::new()
        );
        assert_eq!(owned.hosts.len(), 1);

        let gone = Plan {
            wanted: Vec::new(),
            departed: vec!["n2".into(), "n3".into()],
            ..Plan::default()
        };
        assert_eq!(apply(&fake, &mut owned, &gone).await, Vec::<String>::new());
        assert!(owned.hosts.is_empty() && owned.devices.is_empty());
        assert_eq!(
            fake.hosts
                .lock()
                .unwrap()
                .get("desktop")
                .map(String::as_str),
            Some("h2")
        );
        assert_eq!(*fake.devices.lock().unwrap(), vec!["d2".to_string()]);
    }

    #[switchy_async::test]
    async fn a_machine_that_joins_again_keeps_the_connection_of_its_former_membership() {
        let fake = Fake::default();
        let mut owned = OwnedTrust::default();
        let member = |node: &str| Plan {
            wanted: vec![want(node, "desktop", "h2", "d2", false)],
            ..Plan::default()
        };
        assert_eq!(
            apply(&fake, &mut owned, &member("before")).await,
            Vec::<String>::new()
        );
        // It left, and joined again as a new member with the connection it had.
        for departed in [Vec::new(), vec!["before".to_string()]] {
            let again = Plan {
                departed,
                ..member("again")
            };
            assert_eq!(apply(&fake, &mut owned, &again).await, Vec::<String>::new());
            assert_eq!(*fake.devices.lock().unwrap(), vec!["d2".to_string()]);
            assert_eq!(fake.hosts.lock().unwrap().len(), 1);
            assert!(owned.devices.contains_key("again") && owned.devices.len() == 1);
            assert!(owned.hosts.contains_key("again") && owned.hosts.len() == 1);
        }
    }

    #[switchy_async::test]
    async fn an_expired_invite_keeps_the_pairing_of_a_machine_still_joining() {
        let fake = Fake::default();
        *fake.devices.lock().unwrap() = vec!["joining".to_string(), "never".to_string()];
        let mut owned = OwnedTrust {
            pending: [("joining".to_string(), 1), ("never".to_string(), 1)].into(),
            ..OwnedTrust::default()
        };
        let mut due = Plan {
            enrolled: ["joining".to_string()].into(),
            now_unix_ms: 2,
            ..Plan::default()
        };
        assert_eq!(apply(&fake, &mut owned, &due).await, Vec::<String>::new());
        assert_eq!(*fake.devices.lock().unwrap(), vec!["joining".to_string()]);
        assert!(owned.pending.contains_key("joining") && owned.pending.len() == 1);

        // Its enrollment was revoked.
        due.enrolled.clear();
        assert_eq!(apply(&fake, &mut owned, &due).await, Vec::<String>::new());
        assert!(fake.devices.lock().unwrap().is_empty() && owned.pending.is_empty());
    }

    #[switchy_async::test]
    async fn a_conflicting_alias_is_reported_and_other_members_proceed() {
        let fake = Fake::default();
        fake.hosts
            .lock()
            .unwrap()
            .insert("desktop".into(), "other".into());
        let mut owned = OwnedTrust::default();
        let problems = apply(
            &fake,
            &mut owned,
            &Plan {
                wanted: vec![
                    want("n2", "desktop", "h2", "d2", false),
                    want("n3", "server", "h3", "d3", false),
                ],
                ..Plan::default()
            },
        )
        .await;
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("desktop"));
        assert!(fake.hosts.lock().unwrap().contains_key("server"));
    }

    #[switchy_async::test]
    async fn a_changed_device_key_replaces_the_admitted_one() {
        let fake = Fake::default();
        let mut owned = OwnedTrust::default();
        let one = |device: &str| Plan {
            wanted: vec![want("n2", "desktop", "h2", device, false)],
            ..Plan::default()
        };
        apply(&fake, &mut owned, &one("d2")).await;
        apply(&fake, &mut owned, &one("d2b")).await;
        assert_eq!(*fake.devices.lock().unwrap(), vec!["d2b".to_string()]);
        assert_eq!(owned.devices.get("n2").map(String::as_str), Some("d2b"));
    }

    #[switchy_async::test]
    async fn an_owner_revoked_device_stays_revoked_and_is_reported() {
        let fake = Fake::default();
        let mut owned = OwnedTrust::default();
        let one = Plan {
            wanted: vec![want("n2", "desktop", "h2", "d2", false)],
            ..Plan::default()
        };
        assert_eq!(apply(&fake, &mut owned, &one).await, Vec::<String>::new());
        // The owner revokes the member's device with `bmux remote revoke`.
        fake.devices.lock().unwrap().clear();
        fake.owner_revoked.lock().unwrap().push("d2".into());
        // Reconciling never brings it back, and it is not a problem to retry.
        assert_eq!(apply(&fake, &mut owned, &one).await, Vec::<String>::new());
        assert!(fake.devices.lock().unwrap().is_empty());
        assert_eq!(owned.refused.get("n2").map(String::as_str), Some("d2"));
        // Paired again by the owner: trusted, and no longer reported.
        fake.owner_revoked.lock().unwrap().clear();
        fake.devices.lock().unwrap().push("d2".into());
        apply(&fake, &mut owned, &one).await;
        assert!(owned.refused.is_empty());
        // A member that departs is no longer reported either.
        fake.devices.lock().unwrap().clear();
        fake.owner_revoked.lock().unwrap().push("d2".into());
        apply(&fake, &mut owned, &one).await;
        assert!(!owned.refused.is_empty());
        let gone = Plan {
            departed: vec!["n2".into()],
            ..Plan::default()
        };
        apply(&fake, &mut owned, &gone).await;
        assert!(owned.refused.is_empty());
    }

    #[switchy_async::test]
    async fn invite_pairings_are_claimed_by_their_member_or_revoked_when_due() {
        let fake = Fake::default();
        fake.devices
            .lock()
            .unwrap()
            .extend(["d2".into(), "d3".into()]);
        let mut owned = OwnedTrust::default();
        owned.pending.insert("d2".into(), 1_000);
        owned.pending.insert("d3".into(), 1_000);
        // Not due yet, and nobody joined: kept.
        let early = Plan {
            now_unix_ms: 500,
            ..Plan::default()
        };
        assert_eq!(apply(&fake, &mut owned, &early).await, Vec::<String>::new());
        assert_eq!(owned.pending.len(), 2);
        // `d2`'s machine joined: it is claimed. `d3`'s never did: revoked.
        let due = Plan {
            wanted: vec![want("n2", "desktop", "h2", "d2", false)],
            now_unix_ms: 1_000,
            ..Plan::default()
        };
        assert_eq!(apply(&fake, &mut owned, &due).await, Vec::<String>::new());
        assert!(owned.pending.is_empty());
        assert_eq!(owned.devices.get("n2").map(String::as_str), Some("d2"));
        assert_eq!(*fake.devices.lock().unwrap(), vec!["d2".to_string()]);
    }

    #[test]
    fn active_members_with_transport_are_wanted_and_inactive_ones_departed() {
        let base = ClusterMember {
            cluster_id: "c".into(),
            node_id: "n1".into(),
            public_key: "k".into(),
            endpoint: Some("laptop".into()),
            transport: Some(MemberTransport {
                host_key: "h".into(),
                device_key: "d".into(),
                addrs: Vec::new(),
                relay: None,
            }),
            capabilities: crate::membership::initializer_capabilities(),
            credential_serial: String::new(),
            credential_issuer_node_id: String::new(),
            credential_issuer_public_key: String::new(),
            credential_issued_at_unix_ms: 0,
            credential_expires_at_unix_ms: 0,
            credential_signature: String::new(),
            negotiated_protocol: crate::membership::negotiate_protocol(
                &crate::membership::current_protocol_offer(),
                &crate::membership::current_protocol_offer(),
            )
            .expect("protocol"),
            joined_at_unix_ms: 0,
            updated_at_unix_ms: 0,
            state: ClusterMemberState::Active,
        };
        let mut left = base.clone();
        left.node_id = "n2".into();
        left.state = ClusterMemberState::Left;
        let mut no_transport = base.clone();
        no_transport.node_id = "n3".into();
        no_transport.transport = None;
        let plan = plan(&[base, left.clone(), no_transport], "n1");
        assert_eq!(plan.wanted.len(), 1);
        assert!(plan.wanted[0].local);
        assert_eq!(plan.departed, Vec::<String>::new());
        assert_eq!(plan.leaving, vec!["n2".to_string()]);
        assert!(!plan.release_all);

        let mut revoked_self = left;
        revoked_self.node_id = "n1".into();
        revoked_self.state = ClusterMemberState::Revoked;
        assert_eq!(super::plan(&[revoked_self], "n1"), Plan::RELEASE_ALL);
    }

    #[test]
    fn members_that_left_are_released_after_the_grace() {
        let start = Instant::now();
        let mut seen = BTreeMap::new();
        let leaving = || Plan {
            leaving: vec!["n2".into()],
            ..Plan::default()
        };
        let mut first = leaving();
        assert_eq!(first.settle(start, &mut seen), Some(start + LEAVE_GRACE));
        assert_eq!(first.departed, Vec::<String>::new());
        let mut later = leaving();
        assert_eq!(later.settle(start + LEAVE_GRACE, &mut seen), None);
        assert_eq!(later.departed, vec!["n2".to_string()]);
        // A member no longer leaving (forgotten, or rejoined) starts over.
        Plan::default().settle(start, &mut seen);
        assert_eq!(seen, BTreeMap::new());
    }

    #[switchy_async::test]
    async fn leaving_releases_everything_the_cluster_owns_and_nothing_else() {
        let fake = Fake::default();
        fake.hosts
            .lock()
            .unwrap()
            .insert("mine".into(), "hm".into());
        fake.devices.lock().unwrap().push("dm".into());
        let mut owned = OwnedTrust::default();
        let all = Plan {
            wanted: vec![
                want("n1", "laptop", "h1", "d1", true),
                want("n2", "desktop", "h2", "d2", false),
            ],
            ..Plan::default()
        };
        apply(&fake, &mut owned, &all).await;
        // A pairing claimed from an invite is released too.
        fake.devices.lock().unwrap().push("d3".into());
        owned.devices.insert("n3".into(), "d3".into());

        assert_eq!(
            apply(&fake, &mut owned, &Plan::RELEASE_ALL).await,
            Vec::<String>::new()
        );
        assert_eq!(owned, OwnedTrust::default());
        assert_eq!(
            fake.hosts.lock().unwrap().keys().collect::<Vec<_>>(),
            vec!["mine"]
        );
        assert_eq!(*fake.devices.lock().unwrap(), vec!["dm".to_string()]);
    }
}
