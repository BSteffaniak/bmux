//! The connections plugin hosting remote access in both packaging modes, by
//! `TestHost`, over its real IO path: the owner enables hosting and opens a
//! pairing session through the generated services; a device in this test
//! pairs over QUIC (`bmux/pair/1`), then opens a session stream over a link
//! (`switchy-link/1:bmux/session/2`, never the plain `bmux/session/2`
//! fallback) that reaches the host's server ingress acting as the paired
//! principal, and revoking the device ends it.
//!
//! Bundled, the plugin drives Iroh in process; as a dylib its endpoints are
//! host objects behind plug-rt, its links run on the executor plug-rt
//! installs into the library (`switchy_async`'s injected backend over the
//! host table), and its session streams reach the server through the host's
//! stream admission service.

// `contract()` drives pairing, a session stream and revocation in one async
// body; laying out its future nests deeper than the default limit of 128.
#![recursion_limit = "256"]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use bmux_connections_plugin_api::hosting_commands;
use bmux_connections_plugin_api::hosting_types::{DeviceRole, PairingEventKind};
use bmux_ipc::transport::ErasedIpcStream;
use bmux_permissions_plugin_api::remote_role_types::{RemoteRole, RemoteRoleAck};
use bmux_permissions_plugin_api::{
    peer_role_commands, remote_rights, remote_role_commands, remote_role_state,
};
use bmux_plugin::stream_admission::{
    StreamAdmissionBinding, StreamIngress, StreamIngressError, StreamIngressHandle,
};
use bmux_plugin_sdk::author::{self, Call};
use bmux_plugin_test::{Mode, TestHost, both_modes};
use bmux_remote_transport::link::PairingLink;
use bmux_remote_transport::pairing::client::pair;
use bmux_remote_transport::relay::RelayPolicy;
use bmux_remote_transport::transport::manager::{ClientTransport, ConnectionManager, HostRoute};
use bmux_remote_transport::trust::Role;
use switchy_uuid::Uuid;

use bmux_test_support::wait::HANG_GUARD as WAIT;

/// The host IO a host process grants its own dialing; this test is the host.
fn host_grant() -> bmux_plugin_runtime::background::BackgroundTasks {
    use bmux_plugin_runtime::rt::io::HostIo;
    bmux_plugin_runtime::background::BackgroundTasks::new()
        .with_host_io([HostIo::Quic, HostIo::TcpConnect].iter().collect())
}

fn host_scope<F: std::future::Future>(future: F) -> impl std::future::Future<Output = F::Output> {
    host_grant().scoped(future)
}

/// The permissions plugin's remote roles, in memory.
#[derive(Clone, Default)]
struct FakeRoles(Arc<Mutex<BTreeMap<Uuid, RemoteRole>>>);

impl FakeRoles {
    fn get(&self, principal: Uuid) -> Option<RemoteRole> {
        self.0.lock().unwrap().get(&principal).copied()
    }
}

const ACK: RemoteRoleAck = RemoteRoleAck { ok: true };

impl remote_role_commands::v1::RemoteRoleCommands for FakeRoles {
    async fn set_remote_role(
        &self,
        _cx: &Call,
        principal_id: Uuid,
        role: RemoteRole,
    ) -> author::Result<RemoteRoleAck> {
        self.0.lock().unwrap().insert(principal_id, role);
        Ok(ACK)
    }

    async fn clear_remote_role(
        &self,
        _cx: &Call,
        principal_id: Uuid,
    ) -> author::Result<RemoteRoleAck> {
        self.0.lock().unwrap().remove(&principal_id);
        Ok(ACK)
    }
}

impl peer_role_commands::v1::PeerRoleCommands for FakeRoles {
    async fn grant_peer_role(
        &self,
        _cx: &Call,
        principal_id: Uuid,
    ) -> author::Result<RemoteRoleAck> {
        self.0
            .lock()
            .unwrap()
            .entry(principal_id)
            .or_insert(RemoteRole::Full);
        Ok(ACK)
    }

    async fn clear_peer_role(
        &self,
        _cx: &Call,
        principal_id: Uuid,
    ) -> author::Result<RemoteRoleAck> {
        self.0.lock().unwrap().remove(&principal_id);
        Ok(ACK)
    }
}

impl remote_role_state::v1::RemoteRoleState for FakeRoles {
    async fn remote_role(
        &self,
        _cx: &Call,
        principal_id: Uuid,
    ) -> author::Result<Option<RemoteRole>> {
        Ok(self.get(principal_id))
    }
}

impl remote_rights::v1::RemoteRights for FakeRoles {
    async fn may_run_commands(&self, _cx: &Call, principal_id: Uuid) -> author::Result<bool> {
        Ok(self.get(principal_id) == Some(RemoteRole::Full))
    }
}

type Accepted = (ErasedIpcStream, Arc<StreamAdmissionBinding>);

/// The server's side of admitted streams: the test receives each one.
struct FakeServer(switchy_async::sync::mpsc::UnboundedSender<Accepted>);

impl StreamIngress for FakeServer {
    fn accept(
        &self,
        stream: ErasedIpcStream,
        binding: Arc<StreamAdmissionBinding>,
    ) -> Result<(), StreamIngressError> {
        self.0
            .send((stream, binding))
            .map_err(|_| StreamIngressError::Unavailable)
    }
}

fn settings() -> bmux_toml::Value {
    bmux_toml::from_str(
        r#"
        [remote]
        bind_addr = "127.0.0.1:0"
        relay = { mode = "disabled" }
        "#,
    )
    .expect("valid settings")
}

fn failed(mode: Mode, what: impl std::fmt::Display) -> author::Error {
    author::Error::failed(format!("{mode:?}: {what}"))
}

async fn within<T>(
    mode: Mode,
    what: &str,
    future: impl std::future::Future<Output = T>,
) -> author::Result<T> {
    switchy_async::time::timeout(WAIT, future)
        .await
        .map_err(|_| failed(mode, format!("{what} timed out")))
}

async fn contract(mode: Mode) -> author::Result<()> {
    let roles = FakeRoles::default();
    let (server, mut accepted) = switchy_async::sync::mpsc::unbounded_channel();
    let host = TestHost::new(mode)
        .settings("bmux.connections", settings())
        .stream_ingress(StreamIngressHandle::new(Arc::new(FakeServer(server))))
        .fake::<dyn remote_role_commands::v1::RemoteRoleCommands, _>(roles.clone())?
        .fake::<dyn peer_role_commands::v1::PeerRoleCommands, _>(roles.clone())?
        .fake::<dyn remote_role_state::v1::RemoteRoleState, _>(roles.clone())?
        .fake::<dyn remote_rights::v1::RemoteRights, _>(roles.clone())?
        .load(bmux_connections_plugin::plugin_crate())
        .await?;
    let refused = host
        .remote::<hosting_commands::v1::Client>()
        .set_enabled(true)
        .await;
    assert!(refused.is_err(), "{mode:?}: another plugin: {refused:?}");
    let hosting = host.remote_as_person::<hosting_commands::v1::Client>();
    let status = hosting.set_enabled(true).await?;
    assert!(status.enabled, "{mode:?}: hosting started");
    assert!(
        status
            .bound_addrs
            .iter()
            .all(|addr| addr.starts_with("127.0.0.1:")),
        "{mode:?}: {:?}",
        status.bound_addrs
    );
    let session = hosting
        .begin_pairing(DeviceRole::Full, Some("laptop".to_owned()), 60)
        .await?;
    let link = PairingLink::decode(&session.link).map_err(|error| failed(mode, error))?;

    // A device in this process: its own endpoint, granted host IO here.
    let device = bmux_plugin_sdk::rt::quic::SecretKey::generate();
    let manager = ConnectionManager::separate_process(
        &device,
        &ClientTransport {
            relay: RelayPolicy::Disabled,
            bind_addr: Some("127.0.0.1:0".parse().expect("address")),
            // Both packagings serve links: the stream must go over one.
            link_tuning: bmux_remote_transport::transport::links::RoutePolicyOverrides::default(),
            links: true,
        },
    );
    let pairing = {
        let manager = Arc::clone(&manager);
        let link = link.clone();
        let device = device.public();
        switchy_async::task::spawn(host_scope(async move {
            pair(&manager, device, &link, "laptop", Role::Full, |_| {}).await
        }))
    };
    // The owner sees the request and approves it.
    let request = hosting
        .next_pairing_event(session.session_id.clone(), 10_000)
        .await?;
    assert_eq!(request.kind, PairingEventKind::Request, "{mode:?}");
    assert_eq!(request.device_key, Some(device.public().to_string()));
    let approved = hosting
        .decide_pairing(
            session.session_id.clone(),
            request.request_id.clone().unwrap_or_default(),
            true,
        )
        .await?
        .ok_or_else(|| failed(mode, "the request was not approved"))?;
    let paired = within(mode, "pairing", pairing)
        .await?
        .map_err(|error| failed(mode, error))?
        .map_err(|error| failed(mode, format!("{error:#}")))?;
    assert_eq!(paired.principal, approved.principal, "{mode:?}");
    assert_eq!(
        roles.get(paired.principal),
        Some(RemoteRole::Full),
        "{mode:?}"
    );
    assert!(hosting.end_pairing(session.session_id).await?);

    // A session stream reaches the server as the paired principal.
    let route = HostRoute {
        host_key: link.host_key,
        addrs: link.addrs.clone(),
        relay: None,
    };
    let (mut stream, path) = within(
        mode,
        "session stream",
        host_scope(manager.open_stream(&route, WAIT)),
    )
    .await?
    .map(|(stream, path)| (ErasedIpcStream::new(Box::new(stream)), path))
    .map_err(|error| failed(mode, format!("{error:#}")))?;
    assert_eq!(path, "direct", "{mode:?}");
    // Over a link, not the plain ALPN a linkless host gets.
    let dialer = host_scope(manager.dialer())
        .await
        .map_err(|error| failed(mode, format!("{error:#}")))?;
    let host_link = dialer
        .existing(&route)
        .ok_or_else(|| failed(mode, "the session stream did not go over a link"))?;
    assert!(!host_link.is_closed(), "{mode:?}: the link is up");
    assert_eq!(dialer.live_links(), 1, "{mode:?}");
    let ping = bmux_ipc::Envelope::new(7, bmux_ipc::EnvelopeKind::Request, b"ping".to_vec());
    stream
        .send_envelope(&ping)
        .await
        .map_err(|error| failed(mode, error))?;
    let (mut served, binding) = within(mode, "admission", accepted.recv())
        .await?
        .ok_or_else(|| failed(mode, "the server ingress closed"))?;
    assert_eq!(binding.subject_id(), paired.principal, "{mode:?}");
    let received = within(mode, "ping", served.recv_envelope())
        .await?
        .map_err(|error| failed(mode, error))?;
    assert_eq!(received.payload, b"ping", "{mode:?}");
    let pong = bmux_ipc::Envelope::new(7, bmux_ipc::EnvelopeKind::Response, b"pong".to_vec());
    served
        .send_envelope(&pong)
        .await
        .map_err(|error| failed(mode, error))?;
    let answered = within(mode, "pong", stream.recv_envelope())
        .await?
        .map_err(|error| failed(mode, error))?;
    assert_eq!(answered.payload, b"pong", "{mode:?}");

    // Revoking the device revokes its binding and closes the connection.
    hosting.revoke_device("laptop".to_owned()).await?;
    within(mode, "revocation", binding.revoked()).await?;
    assert_eq!(
        roles.get(paired.principal),
        None,
        "{mode:?}: the role is cleared"
    );
    drop((stream, served));
    assert!(
        hosting
            .set_enabled(false)
            .await
            .is_ok_and(|status| !status.enabled)
    );
    host.shutdown().await
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn connections_pairs_and_serves_sessions_in_both_modes() {
    both_modes(contract).await.unwrap();
}
