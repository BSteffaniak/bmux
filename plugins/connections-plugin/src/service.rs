//! Service routing. Hosting administration is `owner-local` in BPDL (never
//! reachable from a remote stream); handlers also require a local caller.
use crate::host::Host;
use crate::roles::PermissionsGrants;
use crate::trust::{Device, DeviceState, Role};
use bmux_connections_plugin_api::hosting_types::{self as api, DeviceRole, PairingEventKind};
use bmux_connections_plugin_api::{
    connections_commands, forward_tunnels, hosting_admin_state, hosting_commands, hosting_state,
    pairing_client_commands, peer_trust_commands, peer_trust_state, peer_trust_types,
    saved_host_types, saved_hosts_state,
};
use bmux_plugin::ServiceCaller;
use bmux_plugin_sdk::prelude::*;
use std::time::Duration;

const MAX_EVENT_WAIT: Duration = Duration::from_secs(30);

fn failed(code: &str) -> impl Fn(bmux_error::Error) -> ServiceResponse + '_ {
    move |error| ServiceResponse::error(code, format!("{error:#}"))
}

fn require_local(context: &NativeServiceContext) -> Result<(), ServiceResponse> {
    let caller = bmux_plugin::TypedServiceCaller::from_service_context(context);
    match caller.current_stream_origin() {
        Ok(bmux_ipc::StreamProvenance::Local) => Ok(()),
        _ => Err(ServiceResponse::error(
            "owner_required",
            "remote hosting administration requires the local owner",
        )),
    }
}

/// Typed endpoint calls come from local callers or host-internal plugin work.
fn require_local_or_internal(context: &NativeServiceContext) -> Result<(), ServiceResponse> {
    let caller = bmux_plugin::TypedServiceCaller::from_service_context(context);
    match caller.current_stream_origin() {
        Ok(bmux_ipc::StreamProvenance::Local | bmux_ipc::StreamProvenance::HostInternal) => Ok(()),
        _ => Err(ServiceResponse::error(
            "owner_required",
            "endpoint invocation requires a local caller",
        )),
    }
}

fn host(host: Option<&Host>) -> Result<&Host, ServiceResponse> {
    host.ok_or_else(|| {
        ServiceResponse::error(
            "unavailable",
            "remote hosting is not active in this process",
        )
    })
}

const fn role(role: DeviceRole) -> Role {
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

// The generated-operation routing table reads best as one list.
#[allow(clippy::too_many_lines)]
pub fn invoke(owner: Option<&Host>, context: &NativeServiceContext) -> ServiceResponse {
    bmux_plugin_sdk::route_service!(context, {
        hosting_state::client::StatusEndpoint => |(): (), _ctx| {
            Ok::<_, ServiceResponse>(status(host(owner)?))
        },
        hosting_admin_state::client::ListDevicesEndpoint => |(): (), ctx| {
            require_local(ctx)?;
            let caller = bmux_plugin::TypedServiceCaller::from_service_context(ctx);
            let devices = host(owner)?
                .list_devices(&PermissionsGrants { caller: &caller })
                .map_err(failed("trust_store"))?;
            Ok::<_, ServiceResponse>(devices.into_iter().map(device).collect::<Vec<_>>())
        },
        hosting_admin_state::client::LiveConnectionsEndpoint => |(): (), ctx| {
            require_local(ctx)?;
            Ok::<_, ServiceResponse>(
                host(owner)?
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
                    .collect::<Vec<_>>(),
            )
        },
        hosting_admin_state::client::AuditLogEndpoint => |request, ctx| {
            require_local(ctx)?;
            let caller = bmux_plugin::TypedServiceCaller::from_service_context(ctx);
            let limit = request.limit.min(MAX_AUDIT_EVENTS) as usize;
            let events = host(owner)?
                .audit_log(limit, &PermissionsGrants { caller: &caller })
                .map_err(failed("trust_store"))?;
            Ok::<_, ServiceResponse>(events.into_iter().map(audit_event).collect::<Vec<_>>())
        },
        hosting_commands::client::SetEnabledEndpoint => |request, ctx| {
            require_local(ctx)?;
            let host = host(owner)?;
            let caller = bmux_plugin::TypedServiceCaller::from_service_context(ctx);
            host.set_enabled(request.enabled, &PermissionsGrants { caller: &caller })
                .map_err(failed("hosting"))?;
            Ok::<_, ServiceResponse>(status(host))
        },
        hosting_commands::client::BeginPairingEndpoint => |request, ctx| {
            require_local(ctx)?;
            let opened = host(owner)?
                .begin_pairing(
                    role(request.role),
                    request.name,
                    Duration::from_secs(request.ttl_seconds),
                )
                .map_err(failed("pairing"))?;
            Ok::<_, ServiceResponse>(api::PairingSession {
                session_id: opened.session_id,
                link: opened.link,
                expires_at: opened.expires_at,
            })
        },
        hosting_commands::client::NextPairingEventEndpoint => |request, ctx| {
            require_local(ctx)?;
            let wait = Duration::from_millis(request.wait_ms).min(MAX_EVENT_WAIT);
            host(owner)?
                .next_pairing_event(&request.session_id, wait)
                .map(event)
                .map_err(failed("pairing"))
        },
        hosting_commands::client::DecidePairingEndpoint => |request, ctx| {
            require_local(ctx)?;
            let caller = bmux_plugin::TypedServiceCaller::from_service_context(ctx);
            host(owner)?
                .decide_pairing(
                    &request.session_id,
                    &request.request_id,
                    request.approve,
                    &PermissionsGrants { caller: &caller },
                )
                .map(|approved| approved.map(device))
                .map_err(failed("pairing"))
        },
        hosting_commands::client::EndPairingEndpoint => |request, ctx| {
            require_local(ctx)?;
            host(owner)?.end_pairing(&request.session_id);
            Ok::<_, ServiceResponse>(true)
        },
        hosting_commands::client::RevokeDeviceEndpoint => |request, ctx| {
            require_local(ctx)?;
            let caller = bmux_plugin::TypedServiceCaller::from_service_context(ctx);
            host(owner)?
                .revoke(&request.device, &PermissionsGrants { caller: &caller })
                .map(device)
                .map_err(failed("revoke"))
        },
        hosting_commands::client::SetDeviceRoleEndpoint => |request, ctx| {
            require_local(ctx)?;
            let caller = bmux_plugin::TypedServiceCaller::from_service_context(ctx);
            host(owner)?
                .set_role(&request.device, role(request.role), &PermissionsGrants { caller: &caller })
                .map(device)
                .map_err(failed("role"))
        },
        saved_hosts_state::client::ListSavedHostsEndpoint => |(): (), ctx| {
            require_local_or_internal(ctx)?;
            let paths = crate::cli::paths_from(&ctx.connection);
            crate::connector::SavedHostConnector::new(paths)
                .saved_hosts()
                .map_err(failed("known_hosts"))
        },
        pairing_client_commands::client::RedeemPairingEndpoint => |request, ctx| {
            require_local(ctx)?;
            let paths = crate::cli::paths_from(&ctx.connection);
            let request = request.request;
            let pair = crate::paired_hosts::PairRequest {
                link: request.link,
                alias: request.alias,
                device_name: request.device_name.unwrap_or_else(crate::host::host_name),
            };
            let paired = crate::host::wait(async move {
                crate::paired_hosts::PairedHosts::new(paths).pair(pair, |_| {}).await
            })
            .and_then(|paired| paired)
            .map_err(failed("pairing"))?;
            Ok::<_, ServiceResponse>(saved_host_types::SavedHost {
                alias: paired.alias,
                host_key: paired.host_key,
                last_path: paired.last_path,
            })
        },
        peer_trust_state::client::TransportIdentityEndpoint => |(): (), ctx| {
            require_local_or_internal(ctx)?;
            let identity = host(owner)?
                .transport_identity()
                .map_err(failed("identity"))?;
            Ok::<_, ServiceResponse>(peer_trust_types::TransportIdentity {
                host_key: identity.host_key,
                device_key: identity.device_key,
                addrs: identity.addrs.iter().map(ToString::to_string).collect(),
                relay: identity.relay,
                host_name: identity.host_name,
            })
        },
        peer_trust_commands::client::AdmitDeviceEndpoint => |request, ctx| {
            require_local_or_internal(ctx)?;
            let caller = bmux_plugin::TypedServiceCaller::from_service_context(ctx);
            let (admitted, created) = host(owner)?
                .admit_peer(&request.device_key, &request.name, &PermissionsGrants { caller: &caller })
                .map_err(failed("trust_store"))?;
            Ok::<_, ServiceResponse>(peer_trust_types::AdmittedDevice {
                device: device(admitted),
                created,
            })
        },
        peer_trust_commands::client::RevokeDeviceKeyEndpoint => |request, ctx| {
            require_local_or_internal(ctx)?;
            let caller = bmux_plugin::TypedServiceCaller::from_service_context(ctx);
            host(owner)?
                .revoke_key(&request.device_key, &PermissionsGrants { caller: &caller })
                .map_err(failed("trust_store"))
        },
        peer_trust_commands::client::EnsureSavedHostEndpoint => |request, ctx| {
            require_local_or_internal(ctx)?;
            let paths = crate::cli::paths_from(&ctx.connection);
            let peer = request.host;
            let addrs = peer
                .addrs
                .iter()
                .map(|addr| addr.parse())
                .collect::<Result<Vec<std::net::SocketAddr>, _>>()
                .map_err(|error| ServiceResponse::error("invalid_request", format!("invalid address hint: {error}")))?;
            let alias = peer.alias.clone();
            let (saved, created) = crate::peer_trust::ensure_saved_host(
                &paths.state_dir,
                crate::peer_trust::PeerHost {
                    alias: peer.alias,
                    host_key: peer.host_key,
                    addrs,
                    relay: peer.relay,
                },
            )
            .map_err(failed("known_hosts"))?;
            Ok::<_, ServiceResponse>(peer_trust_types::EnsuredHost {
                host: saved_host_types::SavedHost {
                    alias,
                    host_key: saved.host_key,
                    last_path: saved.last_path,
                },
                created,
            })
        },
        peer_trust_commands::client::ForgetSavedHostEndpoint => |request, ctx| {
            require_local_or_internal(ctx)?;
            let paths = crate::cli::paths_from(&ctx.connection);
            crate::peer_trust::forget_saved_host(&paths.state_dir, &request.alias, &request.host_key)
                .map_err(failed("known_hosts"))
        },
        forward_tunnels::client::OpenEndpoint => |request, ctx| {
            require_local_or_internal(ctx)?;
            let paths = crate::cli::paths_from(&ctx.connection);
            crate::host::wait(async move {
                crate::tunnels::open(&paths, &request.host, &request.target).await
            })
            .map_err(failed("unavailable"))
        },
        connections_commands::client::InvokeServiceEndpoint => |request, ctx| {
            require_local_or_internal(ctx)?;
            let paths = crate::cli::paths_from(&ctx.connection);
            let cancellation = ctx.cancellation.clone();
            crate::host::wait(async move {
                crate::invoke::invoke(&paths, &cancellation, request.invocation).await
            })
            .map_err(failed("unavailable"))
        },
    })
}
