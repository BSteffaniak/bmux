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
//! Only entries this module created are recorded as cluster-owned, and only
//! those are removed when their member leaves, is revoked, or changes keys.
//! A member missing from a membership list is not removed: an issuer admits a
//! joiner before the joiner's membership commits. Saved hosts and devices the
//! owner created by hand are never changed.
use crate::ClusterRuntimeOps;
use crate::membership::{load_identity_record, store_identity_record};
use bmux_cluster_plugin_api::cluster_types::{ClusterMember, ClusterMemberState, MemberTransport};
use bmux_connections_plugin_api::{peer_trust_commands, peer_trust_state, peer_trust_types};
use bmux_plugin::{ServiceCaller, ServiceCallerDispatchClient};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::future::Future;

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
    ) -> impl Future<Output = Result<bool, String>> + Send;
    fn revoke_device(&self, device_key: &str) -> impl Future<Output = Result<bool, String>> + Send;
}

/// What a membership list asks of this node: the members to trust (active,
/// with an advertised endpoint and a transport identity) and the node ids of
/// members that left or were revoked.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    pub wanted: Vec<Wanted>,
    pub departed: Vec<String>,
}

#[must_use]
pub fn plan(members: &[ClusterMember], local_node_id: &str) -> Plan {
    let mut plan = Plan::default();
    for member in members {
        if member.state != ClusterMemberState::Active {
            plan.departed.push(member.node_id.clone());
            continue;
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
    let departed = |node_id: &str| plan.departed.iter().any(|id| id == node_id);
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
            Ok(true) => {
                owned
                    .devices
                    .insert(want.node_id.clone(), want.transport.device_key.clone());
            }
            Ok(false) => {}
            Err(error) => problems.push(format!("admitting member {}: {error}", want.alias)),
        }
    }
    problems
}

/// Reconcile this node's connections state with `members` under the cluster's
/// durable mutation lock.
// The cluster's durable mutation lock is thread-bound, so this future is not
// `Send`: callers drive it to completion on one thread (`block_on` from a
// service handler, or on a blocking thread for the background pass).
#[allow(clippy::future_not_send)]
pub async fn reconcile<C>(caller: &C, local_node_id: &str, members: &[ClusterMember]) -> Vec<String>
where
    C: ServiceCaller + ClusterRuntimeOps + Sync,
{
    let plan = plan(members, local_node_id);
    let _guard = match caller.durable_mutation() {
        Ok(guard) => guard,
        Err(error) => return vec![format!("cluster storage is unavailable: {error}")],
    };
    let mut owned = match load_owned(caller) {
        Ok(owned) => owned,
        Err(error) => return vec![error],
    };
    let before = owned.clone();
    let mut problems = apply(&Connections(caller), &mut owned, &plan).await;
    if owned != before
        && let Err(error) = store_identity_record(caller, OWNED_STORAGE_KEY, &owned)
    {
        problems.push(error);
    }
    for problem in &problems {
        switchy_log::warn!(%problem, "cluster member transport trust incomplete");
    }
    problems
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
    let mut client = ServiceCallerDispatchClient::new(caller);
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
        let mut client = ServiceCallerDispatchClient::new(self.0);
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
        let mut client = ServiceCallerDispatchClient::new(self.0);
        peer_trust_commands::client::forget_saved_host(
            &mut client,
            alias.to_string(),
            host_key.to_string(),
        )
        .await
        .map_err(|error| error.to_string())
    }

    async fn admit_device(&self, device_key: &str, name: &str) -> Result<bool, String> {
        let mut client = ServiceCallerDispatchClient::new(self.0);
        peer_trust_commands::client::admit_device(
            &mut client,
            device_key.to_string(),
            name.to_string(),
        )
        .await
        .map(|admitted| admitted.created)
        .map_err(|error| error.to_string())
    }

    async fn revoke_device(&self, device_key: &str) -> Result<bool, String> {
        let mut client = ServiceCallerDispatchClient::new(self.0);
        peer_trust_commands::client::revoke_device_key(&mut client, device_key.to_string())
            .await
            .map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Fake {
        /// alias -> host key, the hosts the owner saved by hand included.
        hosts: Mutex<BTreeMap<String, String>>,
        /// Active device keys.
        devices: Mutex<Vec<String>>,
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
        async fn admit_device(&self, device_key: &str, _name: &str) -> Result<bool, String> {
            let mut devices = self.devices.lock().unwrap();
            if devices.iter().any(|key| key == device_key) {
                return Ok(false);
            }
            devices.push(device_key.into());
            Ok(true)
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
            departed: Vec::new(),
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
            departed: Vec::new(),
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
                departed: Vec::new(),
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
            departed: Vec::new(),
        };
        apply(&fake, &mut owned, &one("d2")).await;
        apply(&fake, &mut owned, &one("d2b")).await;
        assert_eq!(*fake.devices.lock().unwrap(), vec!["d2b".to_string()]);
        assert_eq!(owned.devices.get("n2").map(String::as_str), Some("d2b"));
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
        let plan = plan(&[base, left, no_transport], "n1");
        assert_eq!(plan.wanted.len(), 1);
        assert!(plan.wanted[0].local);
        assert_eq!(plan.departed, vec!["n2".to_string()]);
    }
}
