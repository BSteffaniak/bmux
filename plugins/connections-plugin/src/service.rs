//! The generated service providers. Hosting administration is `owner-local`
//! in BPDL (never reachable from a remote stream); handlers also require a
//! local caller, asked of the host for the invocation itself.
use crate::ConnectionsInstance;
use crate::host::Host;
use crate::roles::{PermissionsGrants, RoleGrants};
use crate::trust::{Device, DeviceState, Role};
use bmux_connections_plugin_api::hosting_types::{self as api, DeviceRole, PairingEventKind};
use bmux_connections_plugin_api::{
    connection_types, connections_commands, forward_tunnels, host_types, hosting_admin_state,
    hosting_commands, hosting_identity, hosting_links, hosting_observe, hosting_state, hosts_state,
    pairing_client_commands, peer_pairing_commands, peer_trust_commands, peer_trust_state,
    peer_trust_types, pinned_tunnels, saved_host_types, saved_hosts_state, share_links,
};
use bmux_plugin_sdk::HOST_CALLER;
use bmux_plugin_sdk::author::{self, Call};
use std::time::Duration;
use switchy_thread::sync::Arc;

const MAX_EVENT_WAIT: Duration = Duration::from_secs(30);

const fn self_role(role: DeviceRole) -> Role {
    match role {
        DeviceRole::Full => Role::Full,
        DeviceRole::ViewOnly => Role::ViewOnly,
    }
}

const fn api_role(role: Role) -> DeviceRole {
    match role {
        Role::Full => DeviceRole::Full,
        Role::ViewOnly => DeviceRole::ViewOnly,
    }
}

pub fn device(device: Device) -> api::Device {
    api::Device {
        device_key: device.key,
        principal: device.principal,
        name: device.name,
        state: match device.state {
            DeviceState::Pending => api::DeviceState::Pending,
            DeviceState::Active => api::DeviceState::Active,
            DeviceState::Revoked => api::DeviceState::Revoked,
        },
        role: api_role(device.role),
        revision: device.revision,
        approved_at: device.approved_at,
        last_seen: device.last_seen,
    }
}

fn status(host: &Host) -> api::HostingStatus {
    let status = host.status();
    api::HostingStatus {
        enabled: status.enabled,
        source: status.source.to_owned(),
        endpoint_id: status.endpoint_id,
        bound_addrs: status.bound_addrs,
        relay_mode: status.relay_mode.to_owned(),
        relay: status.relay,
        relay_connected: status.relay_connected,
        relay_latency_ms: status.relay_latency.map(millis),
        warning: status.warning,
    }
}

/// `status` without what only the local owner should see: the bound
/// addresses, the relay this machine is homed on, and any warning.
fn redacted(status: api::HostingStatus) -> api::HostingStatus {
    api::HostingStatus {
        bound_addrs: Vec::new(),
        relay: None,
        relay_latency_ms: None,
        warning: None,
        ..status
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Most audit events one call returns.
const MAX_AUDIT_EVENTS: u32 = 1_000;

pub fn audit_event(event: crate::audit::Event) -> api::AuditEvent {
    use crate::audit::Kind;
    api::AuditEvent {
        at: event.at,
        kind: match event.kind {
            Kind::Paired => api::AuditEventKind::Paired,
            Kind::PairRejected => api::AuditEventKind::PairRejected,
            Kind::Revoked => api::AuditEventKind::Revoked,
            Kind::RoleChanged => api::AuditEventKind::RoleChanged,
            Kind::Connected => api::AuditEventKind::Connected,
            Kind::Disconnected => api::AuditEventKind::Disconnected,
            Kind::Refused => api::AuditEventKind::Refused,
        },
        device_key: event.device_key,
        device_name: event.device_name,
        role: event.role.map(api_role),
        detail: event.detail,
    }
}

fn event(event: crate::pairing::Event) -> api::PairingEvent {
    use crate::pairing::Event;
    let empty = |kind| api::PairingEvent {
        kind,
        request_id: None,
        device_name: None,
        device_key: None,
        phrase: None,
        reason: None,
    };
    match event {
        Event::Request {
            request_id,
            device_name,
            device_key,
            phrase,
        } => api::PairingEvent {
            request_id: Some(request_id),
            device_name: Some(device_name),
            device_key: Some(device_key),
            phrase: Some(phrase),
            ..empty(PairingEventKind::Request)
        },
        Event::Withdrawn { request_id } => api::PairingEvent {
            request_id: Some(request_id),
            ..empty(PairingEventKind::Withdrawn)
        },
        Event::Ended { reason } => api::PairingEvent {
            reason: Some(
                serde_json::to_value(reason)
                    .ok()
                    .and_then(|value| value.as_str().map(ToOwned::to_owned))
                    .unwrap_or_default(),
            ),
            ..empty(PairingEventKind::Ended)
        },
        Event::Idle => empty(PairingEventKind::Idle),
    }
}

// ---- Generated providers ------------------------------------------------------

/// The invocation's stream origin, from the host (never from request data).
async fn origin(cx: &Call) -> Option<bmux_ipc::StreamProvenance> {
    let request = bmux_plugin_sdk::HostServiceOwnedRequest::new(
        bmux_plugin_sdk::CORE_INVOCATION_CAPABILITY,
        bmux_plugin_sdk::ServiceKind::Query,
        bmux_plugin_sdk::CORE_INVOCATION_INTERFACE_V1,
        bmux_plugin_sdk::CORE_INVOCATION_STREAM_ORIGIN_OPERATION_V1,
        Vec::new(),
    );
    let payload = cx.host()?.call_service_async(request).await.ok()?;
    bmux_plugin_sdk::decode_service_message(&payload).ok()
}

/// Hosting administration requires the local owner.
async fn require_local(cx: &Call) -> author::Result<()> {
    match origin(cx).await {
        Some(bmux_ipc::StreamProvenance::Local) => Ok(()),
        _ => Err(author::Error::failed(
            "remote hosting administration requires the local owner",
        )),
    }
}

/// The plugins that change which devices this machine trusts as part of what
/// the owner has them do: this one's command line, and the cluster, which
/// vouches for the devices of its members.
const TRUST_AUTHORITIES: [&str; 2] = ["bmux.connections", CLUSTER];
const CLUSTER: &str = "bmux.cluster";

/// Whether the owner asks, or a plugin that may for them. Any other plugin a
/// local client runs comes over the same kind of stream, so the stream alone
/// does not tell.
fn may_change_trust(cx: &Call) -> bool {
    cx.caller_plugin_id()
        .is_some_and(|caller| caller == HOST_CALLER || TRUST_AUTHORITIES.contains(&caller))
}

/// What decides which devices may connect requires the local owner.
async fn require_owner(cx: &Call) -> author::Result<()> {
    require_local(cx).await?;
    if may_change_trust(cx) {
        Ok(())
    } else {
        Err(author::Error::failed(
            "another plugin may not change which devices may connect",
        ))
    }
}

/// Peer trust changes come from the local owner, or from the cluster plugin's
/// host-internal work; no other plugin may admit or revoke devices.
async fn require_owner_or_peer_authority(cx: &Call) -> author::Result<()> {
    match origin(cx).await {
        Some(bmux_ipc::StreamProvenance::Local) if may_change_trust(cx) => Ok(()),
        Some(bmux_ipc::StreamProvenance::HostInternal)
            if cx.caller_plugin_id() == Some(CLUSTER) =>
        {
            Ok(())
        }
        _ => Err(author::Error::failed(
            "admitting or revoking peer devices requires the local owner or cluster membership",
        )),
    }
}

/// Typed endpoint calls come from local callers or host-internal plugin work.
async fn require_local_or_internal(cx: &Call) -> author::Result<()> {
    match origin(cx).await {
        Some(bmux_ipc::StreamProvenance::Local | bmux_ipc::StreamProvenance::HostInternal) => {
            Ok(())
        }
        _ => Err(author::Error::failed(
            "endpoint invocation requires a local caller",
        )),
    }
}

// A `map_err` function: errors arrive by value.
#[allow(clippy::needless_pass_by_value)]
fn failed(error: bmux_error::Error) -> author::Error {
    author::Error::failed(format!("{error:#}"))
}

impl ConnectionsInstance {
    /// The hosting state of this activation.
    fn hosting(&self) -> author::Result<Arc<Host>> {
        self.host()
            .ok_or_else(|| author::Error::failed("remote hosting is not active in this process"))
    }

    /// This instance's config paths: its activation's, or the invoking CLI's.
    fn config_paths(&self) -> author::Result<bmux_config::ConfigPaths> {
        self.paths()
            .ok_or_else(|| author::Error::failed("connections plugin is not activated"))
    }

    /// Run `work` on `host` with the permissions plugin's grants (through
    /// `cx`'s host services) on the blocking pool: the trust store and the
    /// key files are synchronous.
    async fn with_grants<T: Send + 'static>(
        &self,
        cx: &Call,
        name: &str,
        work: impl FnOnce(&Host, &dyn RoleGrants) -> bmux_error::Result<T> + Send + 'static,
    ) -> author::Result<T> {
        let host = self.hosting()?;
        let grants = PermissionsGrants::new(cx.host().cloned());
        author::blocking(name, move || work(&host, &grants))
            .await?
            .map_err(failed)
    }

    async fn on_host<T: Send + 'static>(
        &self,
        name: &str,
        work: impl FnOnce(&Host) -> bmux_error::Result<T> + Send + 'static,
    ) -> author::Result<T> {
        let host = self.hosting()?;
        author::blocking(name, move || work(&host))
            .await?
            .map_err(failed)
    }
}

impl hosting_state::v1::HostingState for ConnectionsInstance {
    async fn status(&self, cx: &Call) -> author::Result<api::HostingStatus> {
        let host = self.hosting()?;
        let status = status(&host);
        Ok(match origin(cx).await {
            Some(bmux_ipc::StreamProvenance::Local | bmux_ipc::StreamProvenance::HostInternal) => {
                status
            }
            // A remote caller learns whether hosting runs, not where this
            // machine listens or what went wrong with it.
            _ => redacted(status),
        })
    }
}

impl hosting_observe::v1::HostingObserve for ConnectionsInstance {
    async fn endpoint(&self, cx: &Call) -> author::Result<api::Observation> {
        require_local(cx).await?;
        Ok(crate::observe::typed(&self.hosting()?.observation()))
    }

    async fn live_connections(&self, cx: &Call) -> author::Result<Vec<api::LiveObservation>> {
        require_local(cx).await?;
        Ok(self
            .hosting()?
            .live_connections()
            .into_iter()
            .map(|live| api::LiveObservation {
                device_key: live.device_key,
                name: live.device_name,
                connected_secs: live.connected_secs,
                observation: crate::observe::typed(&live.observation),
            })
            .collect())
    }
}

impl hosting_links::v1::HostingLinks for ConnectionsInstance {
    async fn connector(&self, cx: &Call) -> author::Result<Option<String>> {
        require_local(cx).await?;
        Ok(self
            .hosting()?
            .links_report()
            .map(|report| report.to_string()))
    }

    async fn live_links(&self, cx: &Call) -> author::Result<Vec<hosting_links::LiveLink>> {
        require_local(cx).await?;
        Ok(self
            .hosting()?
            .live_connections()
            .into_iter()
            .filter_map(|live| {
                Some(hosting_links::LiveLink {
                    device_key: live.device_key,
                    name: live.device_name,
                    connected_secs: live.connected_secs,
                    report_json: live.link?.to_string(),
                })
            })
            .collect())
    }
}

impl hosting_admin_state::v1::HostingAdminState for ConnectionsInstance {
    async fn list_devices(&self, cx: &Call) -> author::Result<Vec<api::Device>> {
        require_local(cx).await?;
        let devices = self
            .with_grants(cx, "connections-list-devices", |host, grants| {
                host.list_devices(grants)
            })
            .await?;
        Ok(devices.into_iter().map(device).collect())
    }

    async fn live_connections(&self, cx: &Call) -> author::Result<Vec<api::LiveConnection>> {
        require_local(cx).await?;
        Ok(self
            .hosting()?
            .live_connections()
            .into_iter()
            .map(|live| api::LiveConnection {
                device_key: live.device_key,
                name: live.device_name,
                path: live.path.to_owned(),
                rtt_ms: live.rtt.map(millis),
                connected_secs: live.connected_secs,
                paths: live
                    .paths
                    .into_iter()
                    .map(|path| api::ConnectionPath {
                        kind: path.kind.to_owned(),
                        remote: path.remote,
                        rtt_ms: millis(path.rtt),
                        selected: path.selected,
                    })
                    .collect(),
            })
            .collect())
    }

    async fn audit_log(&self, cx: &Call, limit: u32) -> author::Result<Vec<api::AuditEvent>> {
        require_local(cx).await?;
        let limit = limit.min(MAX_AUDIT_EVENTS) as usize;
        let events = self
            .with_grants(cx, "connections-audit-log", move |host, grants| {
                host.audit_log(limit, grants)
            })
            .await?;
        Ok(events.into_iter().map(audit_event).collect())
    }
}

impl hosting_commands::v1::HostingCommands for ConnectionsInstance {
    async fn set_enabled(&self, cx: &Call, enabled: bool) -> author::Result<api::HostingStatus> {
        require_owner(cx).await?;
        let host = self.hosting()?;
        self.with_grants(cx, "connections-set-enabled", move |host, grants| {
            host.set_enabled(enabled, grants)
        })
        .await?;
        Ok(status(&host))
    }

    async fn begin_pairing(
        &self,
        cx: &Call,
        role: DeviceRole,
        name: Option<String>,
        ttl_seconds: u64,
    ) -> author::Result<api::PairingSession> {
        require_owner(cx).await?;
        let opened = self
            .on_host("connections-begin-pairing", move |host| {
                host.begin_pairing(self_role(role), name, Duration::from_secs(ttl_seconds))
            })
            .await?;
        Ok(api::PairingSession {
            session_id: opened.session_id,
            link: opened.link,
            expires_at: opened.expires_at,
        })
    }

    async fn next_pairing_event(
        &self,
        cx: &Call,
        session_id: String,
        wait_ms: u64,
    ) -> author::Result<api::PairingEvent> {
        require_owner(cx).await?;
        let wait = Duration::from_millis(wait_ms).min(MAX_EVENT_WAIT);
        self.hosting()?
            .next_pairing_event(&session_id, wait)
            .await
            .map(event)
            .map_err(failed)
    }

    async fn decide_pairing(
        &self,
        cx: &Call,
        session_id: String,
        request_id: String,
        approve: bool,
    ) -> author::Result<Option<api::Device>> {
        require_owner(cx).await?;
        let approved = self
            .with_grants(cx, "connections-decide-pairing", move |host, grants| {
                host.decide_pairing(&session_id, &request_id, approve, grants)
            })
            .await?;
        Ok(approved.map(device))
    }

    async fn end_pairing(&self, cx: &Call, session_id: String) -> author::Result<bool> {
        require_owner(cx).await?;
        self.hosting()?.end_pairing(&session_id);
        Ok(true)
    }

    async fn revoke_device(
        &self,
        cx: &Call,
        device_selector: String,
    ) -> author::Result<api::Device> {
        require_owner(cx).await?;
        self.with_grants(cx, "connections-revoke", move |host, grants| {
            host.revoke(&device_selector, grants)
        })
        .await
        .map(device)
    }

    async fn set_device_role(
        &self,
        cx: &Call,
        device_selector: String,
        role: DeviceRole,
    ) -> author::Result<api::Device> {
        require_owner(cx).await?;
        self.with_grants(cx, "connections-set-role", move |host, grants| {
            host.set_role(&device_selector, self_role(role), grants)
        })
        .await
        .map(device)
    }
}

impl hosting_identity::v1::HostingIdentity for ConnectionsInstance {
    async fn reset(&self, cx: &Call) -> author::Result<api::HostingStatus> {
        require_owner(cx).await?;
        let host = self.hosting()?;
        self.with_grants(cx, "connections-reset-identity", Host::reset)
            .await?;
        Ok(status(&host))
    }
}

impl saved_hosts_state::v1::SavedHostsState for ConnectionsInstance {
    async fn list_saved_hosts(
        &self,
        cx: &Call,
    ) -> author::Result<Vec<saved_host_types::SavedHost>> {
        require_local_or_internal(cx).await?;
        let paths = self.config_paths()?;
        author::blocking("connections-saved-hosts", move || {
            crate::connector::SavedHostConnector::new(paths).saved_hosts()
        })
        .await?
        .map_err(failed)
    }
}

impl pairing_client_commands::v1::PairingClientCommands for ConnectionsInstance {
    async fn redeem_pairing(
        &self,
        cx: &Call,
        request: saved_host_types::PairingRedemption,
    ) -> author::Result<saved_host_types::SavedHost> {
        require_local(cx).await?;
        let pair = crate::paired_hosts::PairRequest {
            link: request.link,
            alias: request.alias,
            device_name: request
                .device_name
                .unwrap_or_else(crate::machine_name::machine_name),
        };
        let paired = crate::paired_hosts::PairedHosts::new(self.config_paths()?)
            .pair(pair, |_| {})
            .await
            .map_err(failed)?;
        Ok(saved_host_types::SavedHost {
            alias: paired.alias,
            host_key: paired.host_key,
            last_path: paired.last_path,
        })
    }
}

impl peer_trust_state::v1::PeerTrustState for ConnectionsInstance {
    async fn transport_identity(
        &self,
        cx: &Call,
    ) -> author::Result<peer_trust_types::TransportIdentity> {
        require_local_or_internal(cx).await?;
        let identity = self
            .on_host("connections-identity", Host::transport_identity)
            .await?;
        Ok(peer_trust_types::TransportIdentity {
            host_key: identity.host_key,
            device_key: identity.device_key,
            addrs: identity.addrs.iter().map(ToString::to_string).collect(),
            relay: identity.relay,
            host_name: identity.host_name,
        })
    }
}

impl peer_pairing_commands::v1::PeerPairingCommands for ConnectionsInstance {
    async fn approve_peer(
        &self,
        cx: &Call,
        session_id: String,
        request_id: String,
    ) -> author::Result<api::Device> {
        require_owner(cx).await?;
        self.with_grants(cx, "connections-approve-peer", move |host, grants| {
            host.approve_peer(&session_id, &request_id, grants)
        })
        .await
        .map(device)
    }

    async fn refused_by(&self, cx: &Call, alias: String) -> author::Result<bool> {
        require_local(cx).await?;
        crate::connector::SavedHostConnector::new(self.config_paths()?)
            .refused_by(&alias, "bmux-connections-peer")
            .await
            .map_err(failed)
    }
}

impl peer_trust_commands::v1::PeerTrustCommands for ConnectionsInstance {
    async fn admit_device(
        &self,
        cx: &Call,
        device_key: String,
        name: String,
    ) -> author::Result<peer_trust_types::AdmittedDevice> {
        require_owner_or_peer_authority(cx).await?;
        let (admitted, created) = self
            .with_grants(cx, "connections-admit-peer", move |host, grants| {
                host.admit_peer(&device_key, &name, grants)
            })
            .await?;
        Ok(peer_trust_types::AdmittedDevice {
            device: device(admitted),
            created,
        })
    }

    async fn revoke_device_key(&self, cx: &Call, device_key: String) -> author::Result<bool> {
        require_owner_or_peer_authority(cx).await?;
        self.with_grants(cx, "connections-revoke-key", move |host, grants| {
            host.revoke_key(&device_key, grants)
        })
        .await
    }

    async fn ensure_saved_host(
        &self,
        cx: &Call,
        host: peer_trust_types::PeerHost,
    ) -> author::Result<peer_trust_types::EnsuredHost> {
        require_local_or_internal(cx).await?;
        let paths = self.config_paths()?;
        let addrs = host
            .addrs
            .iter()
            .map(|addr| addr.parse())
            .collect::<Result<Vec<std::net::SocketAddr>, _>>()
            .map_err(|error| author::Error::failed(format!("invalid address hint: {error}")))?;
        let alias = host.alias.clone();
        let (saved, created) = author::blocking("connections-ensure-saved-host", move || {
            crate::peer_trust::ensure_saved_host(
                &paths.state_dir,
                crate::peer_trust::PeerHost {
                    alias: host.alias,
                    host_key: host.host_key,
                    addrs,
                    relay: host.relay,
                },
            )
        })
        .await?
        .map_err(failed)?;
        Ok(peer_trust_types::EnsuredHost {
            host: saved_host_types::SavedHost {
                alias,
                host_key: saved.host_key,
                last_path: saved.last_path,
            },
            created,
        })
    }

    async fn forget_saved_host(
        &self,
        cx: &Call,
        alias: String,
        host_key: String,
    ) -> author::Result<bool> {
        require_local_or_internal(cx).await?;
        let paths = self.config_paths()?;
        author::blocking("connections-forget-saved-host", move || {
            crate::peer_trust::forget_saved_host(&paths.state_dir, &alias, &host_key)
        })
        .await?
        .map_err(failed)
    }
}

impl connections_commands::v1::ConnectionsCommands for ConnectionsInstance {
    async fn invoke_service(
        &self,
        cx: &Call,
        invocation: connection_types::ServiceInvocation,
    ) -> author::Result<Result<Vec<u8>, connection_types::ConnectionError>> {
        require_local_or_internal(cx).await?;
        let paths = self.config_paths()?;
        let cancellation = cx
            .cancellation()
            .cloned()
            .unwrap_or_else(bmux_plugin_sdk::ServiceCancellation::none);
        // Who asks is told there, or a plugin would pass for a person.
        let caller = cx
            .caller_plugin_id()
            .filter(|caller| *caller != HOST_CALLER);
        Ok(crate::invoke::invoke(&paths, &cancellation, caller, invocation).await)
    }
}

impl hosts_state::v1::HostsState for ConnectionsInstance {
    async fn list_hosts(&self, cx: &Call) -> author::Result<hosts_state::Hosts> {
        require_local_or_internal(cx).await?;
        let paths = self.config_paths()?;
        self.sources().all(&paths).await.map_err(failed)
    }

    async fn reach(
        &self,
        cx: &Call,
        name: String,
    ) -> author::Result<Result<host_types::HostReach, host_types::HostError>> {
        require_local_or_internal(cx).await?;
        let paths = self.config_paths()?;
        self.sources().reach(&paths, &name).await.map_err(failed)
    }
}

impl forward_tunnels::v1::ForwardTunnels for ConnectionsInstance {
    async fn open(
        &self,
        cx: &Call,
        host: String,
        target: String,
    ) -> author::Result<Result<forward_tunnels::Tunnel, forward_tunnels::TunnelError>> {
        require_local_or_internal(cx).await?;
        let paths = self.config_paths()?;
        Ok(crate::tunnels::open(&paths, &host, None, &target).await)
    }
}

impl pinned_tunnels::v1::PinnedTunnels for ConnectionsInstance {
    async fn open(
        &self,
        cx: &Call,
        host: String,
        host_key: String,
        target: String,
    ) -> author::Result<Result<forward_tunnels::Tunnel, forward_tunnels::TunnelError>> {
        require_local_or_internal(cx).await?;
        let paths = self.config_paths()?;
        Ok(crate::tunnels::open(&paths, &host, Some(&host_key), &target).await)
    }
}

impl share_links::v1::ShareLinks for ConnectionsInstance {
    async fn publish(
        &self,
        cx: &Call,
        relay: String,
        app: String,
        secret: String,
    ) -> author::Result<Result<share_links::Published, share_links::ShareError>> {
        require_local_or_internal(cx).await?;
        let shares = self
            .shares()
            .ok_or_else(|| author::Error::failed("share links run in the server"))?;
        Ok(shares.publish(&relay, &app, &secret).await)
    }

    async fn withdraw(
        &self,
        cx: &Call,
        relay: String,
        slug: String,
    ) -> author::Result<Result<(), share_links::ShareError>> {
        require_local_or_internal(cx).await?;
        let shares = self
            .shares()
            .ok_or_else(|| author::Error::failed("share links run in the server"))?;
        Ok(shares.withdraw(&relay, &slug).await)
    }
}
