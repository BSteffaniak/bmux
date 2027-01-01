//! Loopback Iroh tests (relay disabled) of hosting, pairing, the session
//! listener and the connection manager, against a fake server ingress.
use super::*;
use crate::link::PairingLink;
use crate::pairing::client::pair;
use crate::roles::memory::MemoryGrants;
use crate::transport::PAIR_ALPN;
use crate::transport::manager::{ConnectionManager, HostRoute, refusal};
use bmux_ipc::transport::ErasedIpcStream;
use bmux_plugin::stream_admission::{
    IngressPort, StreamAdmissionBinding, StreamIngress, StreamIngressError, StreamIngressHandle,
};
use bmux_plugin_runtime::rt::io::{HostIo, HostIoSet};
use bmux_remote_transport::transport::forward::{Refusal, Resolution, Resolver, Target};
use bmux_remote_transport::transport::links::StreamKind;
use bmux_test_support::wait::HANG_GUARD;
use std::sync::atomic::Ordering;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

type Accepted = (ErasedIpcStream, Arc<StreamAdmissionBinding>);

/// The host IO a host process grants its own dialing; this test is the host.
fn host_grant() -> bmux_plugin_runtime::background::BackgroundTasks {
    use bmux_plugin_runtime::rt::io::HostIo;
    bmux_plugin_runtime::background::BackgroundTasks::new().with_host_io(
        [HostIo::Quic, HostIo::TcpConnect, HostIo::Udp]
            .iter()
            .collect(),
    )
}

fn host_scope<F: std::future::Future>(future: F) -> impl std::future::Future<Output = F::Output> {
    host_grant().scoped(future)
}

/// Synchronous host entries run on blocking threads with the host runtime
/// entered, never on a runtime worker; tests call them the same way.
fn blocking<T: Send>(work: impl FnOnce() -> T + Send) -> T {
    let runtime = tokio::runtime::Handle::current();
    std::thread::scope(|scope| {
        scope
            .spawn(move || {
                let _entered = runtime.enter();
                let _granted = host_grant().enter();
                work()
            })
            .join()
            .expect("blocking host entry panicked")
    })
}

struct FakeIngress(tokio::sync::mpsc::UnboundedSender<Accepted>);

impl StreamIngress for FakeIngress {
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

struct Fixture {
    root: switchy_fs::standard::temp_dir::TempDir,
    host: Host,
    grants: MemoryGrants,
    accepted: tokio::sync::mpsc::UnboundedReceiver<Accepted>,
}

fn settings() -> RemoteSettings {
    RemoteSettings {
        relay: RelayPolicy::Disabled,
        bind_addr: Some("127.0.0.1:0".parse().unwrap()),
        ..RemoteSettings::default()
    }
}

fn hosting() -> Fixture {
    hosting_with(None)
}

/// A hosting fixture that resolves forward targets with `forward`.
fn hosting_with(forward: Option<Arc<dyn Resolver>>) -> Fixture {
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let host = Host::new(root.path(), settings()).unwrap();
    host.set_forward(forward);
    let (sender, accepted) = tokio::sync::mpsc::unbounded_channel();
    host.set_ingress(Some(IngressPort::Local(StreamIngressHandle::new(
        Arc::new(FakeIngress(sender)),
    ))));
    let grants = MemoryGrants::default();
    blocking(|| host.set_enabled(true, &grants)).unwrap();
    assert!(host.status().enabled);
    Fixture {
        root,
        host,
        grants,
        accepted,
    }
}

fn device() -> Arc<ConnectionManager> {
    device_with(false)
}

fn device_with(links: bool) -> Arc<ConnectionManager> {
    ConnectionManager::shared(
        &bmux_plugin_sdk::rt::quic::SecretKey::generate(),
        &crate::transport::manager::ClientTransport {
            relay: RelayPolicy::Disabled,
            bind_addr: Some("127.0.0.1:0".parse().unwrap()),
            link_tuning: bmux_remote_transport::transport::links::RoutePolicyOverrides::default(),
            links,
        },
    )
}

fn route(fixture: &Fixture) -> HostRoute {
    let status = fixture.host.status();
    HostRoute {
        host_key: status.endpoint_id.parse().unwrap(),
        addrs: status
            .bound_addrs
            .iter()
            .map(|addr| addr.parse().unwrap())
            .collect(),
        relay: None,
    }
}

/// Pair `manager` through a real pairing session; the owner answers `approve`.
async fn pair_device(
    fixture: &Fixture,
    manager: &Arc<ConnectionManager>,
    approve: bool,
) -> bmux_error::Result<crate::pairing::client::Paired> {
    pair_named(fixture, manager, "laptop", approve).await
}

async fn pair_named(
    fixture: &Fixture,
    manager: &Arc<ConnectionManager>,
    name: &str,
    approve: bool,
) -> bmux_error::Result<crate::pairing::client::Paired> {
    pair_answered(fixture, manager, name, |session, request| {
        let decided = fixture
            .host
            .decide_pairing(session, request, approve, &fixture.grants)
            .unwrap();
        assert_eq!(decided.is_some(), approve);
    })
    .await
}

/// Pair `manager`; `answer` decides on its request, by session and request id.
async fn pair_answered(
    fixture: &Fixture,
    manager: &Arc<ConnectionManager>,
    name: &str,
    answer: impl FnOnce(&str, &str),
) -> bmux_error::Result<crate::pairing::client::Paired> {
    let opened = blocking(|| {
        fixture
            .host
            .begin_pairing(Role::Full, Some(name.into()), Duration::from_secs(60))
    })
    .unwrap();
    let link = PairingLink::decode(&opened.link).unwrap();
    let device_key = manager.device_endpoint().await.unwrap().id();
    let shown = Arc::new(Mutex::new(None));
    let client = {
        let manager = Arc::clone(manager);
        let shown = Arc::clone(&shown);
        bmux_plugin_sdk::rt::spawn(async move {
            pair(
                &manager,
                device_key,
                &link,
                "my laptop",
                Role::Full,
                |phrase| {
                    *shown.lock().unwrap() = Some(phrase.to_owned());
                },
            )
            .await
        })
    };
    let Event::Request {
        request_id, phrase, ..
    } = fixture
        .host
        .next_pairing_event(&opened.session_id, HANG_GUARD)
        .await
        .unwrap()
    else {
        panic!("expected a pairing request");
    };
    answer(&opened.session_id, &request_id);
    let paired = client.await.unwrap();
    assert_eq!(shown.lock().unwrap().as_deref(), Some(phrase.as_str()));
    fixture.host.end_pairing(&opened.session_id);
    paired
}

async fn echo_once(
    manager: &ConnectionManager,
    fixture: &mut Fixture,
) -> Arc<StreamAdmissionBinding> {
    let (mut stream, path) = open_stream(manager, &route(fixture), HANG_GUARD)
        .await
        .unwrap();
    assert_eq!(path, "direct");
    let envelope = bmux_ipc::Envelope::new(7, bmux_ipc::EnvelopeKind::Request, b"ping".to_vec());
    stream.send_envelope(&envelope).await.unwrap();
    let (mut served, binding) = tokio::time::timeout(HANG_GUARD, fixture.accepted.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(served.recv_envelope().await.unwrap().payload, b"ping");
    binding
}

#[tokio::test(flavor = "multi_thread")]
async fn pairing_then_session_streams_reach_the_server_as_the_principal() {
    host_scope(async move {
        let mut fixture = hosting();
        let manager = device();
        let paired = pair_device(&fixture, &manager, true).await.unwrap();
        let devices = fixture.host.list_devices(&fixture.grants).unwrap();
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].name, "laptop");
        assert_eq!(devices[0].principal, paired.principal);
        assert_eq!(
            fixture.grants.get(paired.principal).unwrap(),
            Some(Role::Full)
        );
        let binding = echo_once(&manager, &mut fixture).await;
        assert_eq!(binding.subject_id(), paired.principal);
        // A second client in this process shares the endpoint and the connection.
        let again = echo_once(&manager, &mut fixture).await;
        assert_eq!(again.connection_id(), binding.connection_id());
        assert_eq!(manager.live_connections().await, 1);
        assert_eq!(
            manager.endpoint().await.unwrap().bound_sockets(),
            manager.endpoint().await.unwrap().bound_sockets()
        );
        assert_eq!(fixture.host.live_connections().len(), 1);

        // Role changes keep the connection; the authorizer applies the new role.
        let changed = fixture
            .host
            .set_role("laptop", Role::ViewOnly, &fixture.grants)
            .unwrap();
        assert_eq!(changed.role, Role::ViewOnly);
        assert_eq!(
            fixture.grants.get(paired.principal).unwrap(),
            Some(Role::ViewOnly)
        );
        assert!(!binding.is_revoked());

        // Revocation closes the live connection now and refuses reconnects.
        let connection = manager
            .connection(&route(&fixture), HANG_GUARD)
            .await
            .unwrap();
        fixture.host.revoke("laptop", &fixture.grants).unwrap();
        tokio::time::timeout(HANG_GUARD, binding.revoked())
            .await
            .expect("revocation reaches the binding");
        tokio::time::timeout(HANG_GUARD, connection.closed())
            .await
            .unwrap();
        assert!(refusal(&connection).unwrap().contains("revoked"));
        assert_eq!(fixture.grants.get(paired.principal).unwrap(), None);
        // The host refuses the reconnect's delegation. A revoked device is told
        // so (it knows its own key), not "not paired".
        let error = manager
            .connection(&route(&fixture), HANG_GUARD)
            .await
            .unwrap_err();
        let refused = error
            .chain()
            .find_map(|cause| cause.downcast_ref::<crate::transport::manager::Refused>())
            .unwrap_or_else(|| panic!("expected a refusal, got {error:#}"));
        assert!(refused.is_revoked(), "{refused}");
        assert!(fixture.accepted.try_recv().is_err());

        // The audit log saw the whole story, oldest first, without secrets.
        // Connection events are written off the runtime workers: wait for them.
        let wanted = [
            AuditKind::Paired,
            AuditKind::Connected,
            AuditKind::RoleChanged,
            AuditKind::Revoked,
            AuditKind::Disconnected,
            AuditKind::Refused,
        ];
        let deadline = std::time::Instant::now() + HANG_GUARD;
        let events = loop {
            let events = blocking(|| fixture.host.audit_log(100, &fixture.grants)).unwrap();
            let kinds: Vec<_> = events.iter().map(|event| event.kind).collect();
            if wanted.iter().all(|kind| kinds.contains(kind))
                || std::time::Instant::now() > deadline
            {
                break events;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        let kinds: Vec<_> = events.iter().map(|event| event.kind).collect();
        for kind in wanted {
            assert!(kinds.contains(&kind), "{kind:?} missing from {kinds:?}");
        }
        let position = |kind| kinds.iter().position(|k| *k == kind).unwrap();
        assert!(position(AuditKind::Paired) < position(AuditKind::Revoked));
        assert!(
            events
                .iter()
                .all(|event| event.device_name.as_deref() == Some("laptop"))
        );
        blocking(|| fixture.host.stop()).unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn unknown_devices_are_closed_at_the_handshake_and_pairing_needs_a_session() {
    host_scope(async move {
        let mut fixture = hosting();
        let stranger = device();
        // The host closes the connection instead of admitting its delegation.
        let error = stranger
            .connection(&route(&fixture), HANG_GUARD)
            .await
            .unwrap_err();
        let refused = error
            .chain()
            .find_map(|cause| cause.downcast_ref::<crate::transport::manager::Refused>())
            .unwrap_or_else(|| panic!("expected a refusal, got {error:#}"));
        assert!(refused.is_permanent() && !refused.is_revoked(), "{refused}");
        assert!(fixture.accepted.try_recv().is_err());
        // Without an open pairing session the pairing ALPN is not offered.
        assert!(
            stranger
                .dial(&route(&fixture), PAIR_ALPN, HANG_GUARD)
                .await
                .is_err()
        );
        blocking(|| fixture.host.stop()).unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn rejected_and_failed_approvals_leave_no_device() {
    host_scope(async move {
        let fixture = hosting();
        let manager = device();
        let rejected = pair_device(&fixture, &manager, false).await.unwrap_err();
        assert!(rejected.to_string().contains("rejected"), "{rejected:#}");
        assert_eq!(fixture.host.list_devices(&fixture.grants).unwrap(), []);
        fixture.grants.fail.store(true, Ordering::SeqCst);
        let opened = blocking(|| {
            fixture
                .host
                .begin_pairing(Role::Full, None, Duration::from_secs(60))
        })
        .unwrap();
        let link = PairingLink::decode(&opened.link).unwrap();
        let device_key = manager.device_endpoint().await.unwrap().id();
        let client = {
            let manager = Arc::clone(&manager);
            bmux_plugin_sdk::rt::spawn(async move {
                pair(&manager, device_key, &link, "x", Role::Full, |_| {}).await
            })
        };
        let Event::Request { request_id, .. } = fixture
            .host
            .next_pairing_event(&opened.session_id, HANG_GUARD)
            .await
            .unwrap()
        else {
            panic!("expected a request");
        };
        assert!(
            fixture
                .host
                .decide_pairing(&opened.session_id, &request_id, true, &fixture.grants)
                .is_err()
        );
        assert!(
            client
                .await
                .unwrap()
                .unwrap_err()
                .to_string()
                .contains("could not complete")
        );
        assert_eq!(fixture.host.list_devices(&fixture.grants).unwrap(), []);
        blocking(|| fixture.host.stop()).unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn hosting_policy_and_single_host_lock() {
    host_scope(async move {
        let fixture = hosting();
        // Another runtime of the same user cannot host at the same time.
        let second = Host::new(fixture.root.path(), settings()).unwrap();
        let (sender, _accepted) = tokio::sync::mpsc::unbounded_channel();
        second.set_ingress(Some(IngressPort::Local(StreamIngressHandle::new(
            Arc::new(FakeIngress(sender)),
        ))));
        assert!(blocking(|| second.start(&fixture.grants)).is_err());
        assert_eq!(preference(fixture.root.path()).unwrap(), Some(true));
        blocking(|| fixture.host.set_enabled(false, &fixture.grants)).unwrap();
        assert!(!fixture.host.status().enabled);
        assert_eq!(fixture.host.status().source, "remote disable");
        blocking(|| second.start(&fixture.grants)).unwrap();
        blocking(|| second.stop()).unwrap();
        // An explicit configuration prohibition wins over everything.
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let prohibited = Host::new(
            root.path(),
            RemoteSettings {
                allow_full_runtime_ingress: Some(false),
                ..settings()
            },
        )
        .unwrap();
        assert!(blocking(|| prohibited.set_enabled(true, &fixture.grants)).is_err());
        assert_eq!(prohibited.status().source, "config: prohibited");
        // Pairing needs hosting.
        assert!(
            prohibited
                .begin_pairing(Role::Full, None, Duration::from_secs(60))
                .is_err()
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reset_host_is_a_new_host() {
    host_scope(async move {
        let fixture = hosting();
        let manager = device();
        pair_device(&fixture, &manager, true).await.unwrap();
        let before = route(&fixture);
        blocking(|| fixture.host.reset(&fixture.grants)).unwrap();
        assert!(fixture.host.status().enabled, "hosting continues");
        let after = route(&fixture);
        assert_ne!(after.host_key, before.host_key);
        assert_eq!(
            HostKey::load_or_create(fixture.root.path())
                .unwrap()
                .public(),
            after.host_key
        );
        let devices = fixture.host.list_devices(&fixture.grants).unwrap();
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].state, DeviceState::Revoked);
        assert!(open_stream(&manager, &after, HANG_GUARD).await.is_err());
        blocking(|| fixture.host.stop()).unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn hosting_restarts_while_a_late_write_still_has_the_trust_store() {
    host_scope(async move {
        let fixture = hosting();
        // As an ended connection's audit event does while the disk is slow.
        let write_late = || {
            let trust = Arc::clone(&lock(&fixture.host.hosting).as_ref().unwrap().trust);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(2));
                drop(trust);
            })
        };
        let writer = write_late();
        let before = fixture.host.status().endpoint_id;
        blocking(|| fixture.host.reset(&fixture.grants)).unwrap();
        assert!(fixture.host.status().enabled);
        assert_ne!(fixture.host.status().endpoint_id, before);
        writer.join().unwrap();

        let writer = write_late();
        blocking(|| fixture.host.set_enabled(false, &fixture.grants)).unwrap();
        blocking(|| fixture.host.set_enabled(true, &fixture.grants)).unwrap();
        writer.join().unwrap();
        blocking(|| fixture.host.stop()).unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reset_starts_hosting_that_should_be_on_and_no_other() {
    host_scope(async move {
        let fixture = hosting();
        // As after a reset that could not start hosting again.
        blocking(|| fixture.host.stop()).unwrap();
        assert!(!fixture.host.status().enabled);
        blocking(|| fixture.host.reset(&fixture.grants)).unwrap();
        assert!(fixture.host.status().enabled);

        // One that cannot start it says what was done and what helps.
        let before = fixture.host.status().endpoint_id;
        let ingress = lock(&fixture.host.ingress).take();
        let error = blocking(|| fixture.host.reset(&fixture.grants)).unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("has a new host key"), "{error}");
        assert!(error.contains("`bmux remote enable --yes`"), "{error}");
        let status = fixture.host.status();
        assert!(!status.enabled && status.warning.is_some());
        assert_ne!(status.endpoint_id, before);
        fixture.host.set_ingress(ingress);
        blocking(|| fixture.host.set_enabled(true, &fixture.grants)).unwrap();
        assert_eq!(fixture.host.status().warning, None);

        blocking(|| fixture.host.set_enabled(false, &fixture.grants)).unwrap();
        blocking(|| fixture.host.reset(&fixture.grants)).unwrap();
        assert!(!fixture.host.status().enabled);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_changed_host_key_is_reported_as_such() {
    host_scope(async move {
        let fixture = hosting();
        let manager = device();
        let mut wrong = route(&fixture);
        wrong.host_key = bmux_plugin_sdk::rt::quic::SecretKey::generate().public();
        let error = open_stream(&manager, &wrong, HANG_GUARD).await.unwrap_err();
        let explained = crate::connector::explain("desk", error).to_string();
        assert!(explained.contains("different host key"), "{explained}");
        assert!(explained.contains("bmux remote forget desk"));
        blocking(|| fixture.host.stop()).unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn links_carry_external_addresses_and_the_configured_relay() {
    host_scope(async move {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let external: std::net::SocketAddr = "192.0.2.7:4433".parse().unwrap();
        let host = Host::new(
            root.path(),
            RemoteSettings {
                external_addrs: vec![external],
                relay: RelayPolicy::Custom {
                    urls: vec!["http://127.0.0.1:9/".into()],
                    standby: Vec::new(),
                },
                ..settings()
            },
        )
        .unwrap();
        let (sender, _accepted) = tokio::sync::mpsc::unbounded_channel();
        host.set_ingress(Some(IngressPort::Local(StreamIngressHandle::new(
            Arc::new(FakeIngress(sender)),
        ))));
        blocking(|| host.set_enabled(true, &MemoryGrants::default())).unwrap();
        let opened = blocking(|| host.begin_pairing(Role::Full, None, Duration::ZERO)).unwrap();
        let link = PairingLink::decode(&opened.link).unwrap();
        assert_eq!(link.addrs.first(), Some(&external));
        assert!(link.addrs.iter().any(|addr| addr.ip().is_loopback()));
        assert_eq!(link.relay.as_deref(), Some("http://127.0.0.1:9/"));
        assert!(opened.expires_at > crate::trust::now_secs() + 500);
        blocking(|| host.stop()).unwrap();
    })
    .await;
}

/// Under `auto` with links, the primary endpoint is homed on n0's relays
/// alone: before any endpoint is on a relay, hints name bmux's (where the
/// standby endpoint is homed), as `auto` hosts without links always did by
/// falling back there.
#[test]
fn auto_hosts_with_links_hint_the_standby_relay() {
    let configured = |links: bool| {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let host = Host::new(
            root.path(),
            RemoteSettings {
                relay: RelayPolicy::Auto,
                links,
                ..settings()
            },
        )
        .unwrap();
        host.configured_relay()
    };
    let expected = Some(bmux_remote_transport::relay::BMUX_RELAYS[0].to_owned());
    assert_eq!(configured(true), expected);
    assert_eq!(configured(false), None);
}

/// Opens a stream to the host and sends one frame, so the host sees it.
async fn open_and_send(
    manager: &ConnectionManager,
    fixture: &Fixture,
) -> bmux_ipc::transport::ErasedIpcStream {
    let (mut stream, _) = open_stream(manager, &route(fixture), HANG_GUARD)
        .await
        .unwrap();
    let envelope = bmux_ipc::Envelope::new(1, bmux_ipc::EnvelopeKind::Request, b"x".to_vec());
    stream.send_envelope(&envelope).await.unwrap();
    stream
}

#[tokio::test(flavor = "multi_thread")]
async fn remote_streams_are_bounded_per_connection_and_in_total() {
    host_scope(async move {
        use crate::transport::listener::MAX_REMOTE_STREAMS;
        let mut fixture = hosting();
        let first = device();
        let second = device();
        pair_named(&fixture, &first, "first", true).await.unwrap();
        pair_named(&fixture, &second, "second", true).await.unwrap();

        // One connection holds at most 32 streams: the 33rd waits for QUIC credit.
        let mut clients = Vec::new();
        let mut served = Vec::new();
        for _ in 0..32 {
            clients.push(open_and_send(&first, &fixture).await);
            served.push(
                tokio::time::timeout(HANG_GUARD, fixture.accepted.recv())
                    .await
                    .unwrap()
                    .unwrap(),
            );
        }
        let waiting = tokio::time::timeout(Duration::from_secs(1), async {
            let (mut stream, _) = open_stream(&first, &route(&fixture), HANG_GUARD)
                .await
                .unwrap();
            let envelope =
                bmux_ipc::Envelope::new(1, bmux_ipc::EnvelopeKind::Request, b"x".to_vec());
            stream.send_envelope(&envelope).await
        })
        .await;
        assert!(waiting.is_err(), "a 33rd stream on one connection opened");
        assert!(fixture.accepted.try_recv().is_err());

        // Every device together holds at most MAX_REMOTE_STREAMS; past it a stream is reset.
        for _ in 32..MAX_REMOTE_STREAMS {
            clients.push(open_and_send(&second, &fixture).await);
            served.push(
                tokio::time::timeout(HANG_GUARD, fixture.accepted.recv())
                    .await
                    .unwrap()
                    .unwrap(),
            );
        }
        let mut refused = open_and_send(&second, &fixture).await;
        assert!(
            tokio::time::timeout(HANG_GUARD, refused.recv_envelope())
                .await
                .unwrap()
                .is_err(),
            "a stream past the total limit was served"
        );
        assert!(fixture.accepted.try_recv().is_err());

        // A stream the server finishes frees its share.
        drop(served.pop());
        let _admitted = open_and_send(&second, &fixture).await;
        let (mut stream, _) = tokio::time::timeout(HANG_GUARD, fixture.accepted.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stream.recv_envelope().await.unwrap().payload, b"x");
        drop(clients);
        blocking(|| fixture.host.stop()).unwrap();
    })
    .await;
}

/// One new bmux stream to `route`, plus the path in use.
async fn open_stream(
    manager: &ConnectionManager,
    route: &HostRoute,
    timeout: Duration,
) -> bmux_error::Result<(bmux_ipc::transport::ErasedIpcStream, &'static str)> {
    let (stream, path) = manager.open_stream(route, timeout).await?;
    Ok((
        bmux_ipc::transport::ErasedIpcStream::new(Box::new(stream)),
        path,
    ))
}

fn loopback_transport() -> crate::transport::manager::ClientTransport {
    crate::transport::manager::ClientTransport {
        relay: RelayPolicy::Disabled,
        bind_addr: Some("127.0.0.1:0".parse().unwrap()),
        link_tuning: bmux_remote_transport::transport::links::RoutePolicyOverrides::default(),
        links: false,
    }
}

/// Two processes of one device (two attaches, to one host or two) connect at
/// once, each from an endpoint key of its own (a relay serves one connection
/// per endpoint id, so a shared one would evict the other), and the host
/// admits both as the device.
#[tokio::test(flavor = "multi_thread")]
async fn two_processes_of_one_device_connect_at_once_as_that_device() {
    host_scope(async move {
        let mut fixture = hosting();
        let device_key = bmux_plugin_sdk::rt::quic::SecretKey::generate();
        let first = ConnectionManager::separate_process(&device_key, &loopback_transport());
        let second = ConnectionManager::separate_process(&device_key, &loopback_transport());
        let paired = pair_device(&fixture, &first, true).await.unwrap();
        let first_binding = echo_once(&first, &mut fixture).await;
        let second_binding = echo_once(&second, &mut fixture).await;
        assert_eq!(first_binding.subject_id(), paired.principal);
        assert_eq!(second_binding.subject_id(), paired.principal);
        let first_id = first.endpoint().await.unwrap().id();
        let second_id = second.endpoint().await.unwrap().id();
        assert_ne!(first_id, second_id);
        assert_ne!(first_id, device_key.public());
        assert_ne!(second_id, device_key.public());
        // Both stay connected, both counted as the one device.
        assert_eq!(first.live_connections().await, 1);
        assert_eq!(second.live_connections().await, 1);
        let live = fixture.host.live_connections();
        assert_eq!(live.len(), 2);
        assert!(
            live.iter()
                .all(|summary| summary.device_key == device_key.public().to_string())
        );
        // The connections each process holds (cached, so these are the ones above).
        let connections = [
            first
                .connection(&route(&fixture), HANG_GUARD)
                .await
                .unwrap(),
            second
                .connection(&route(&fixture), HANG_GUARD)
                .await
                .unwrap(),
        ];
        // Revoking the device ends both.
        fixture.host.revoke("laptop", &fixture.grants).unwrap();
        tokio::time::timeout(HANG_GUARD, second_binding.revoked())
            .await
            .unwrap();
        // Ended on the host is not yet ended here: until the host's close arrives, a
        // process still holds its connection and opens a stream on it locally.
        for connection in &connections {
            tokio::time::timeout(HANG_GUARD, connection.closed())
                .await
                .expect("the host's close reaches the device");
            assert!(refusal(connection).unwrap().contains("revoked"));
        }
        for manager in [&first, &second] {
            let error = open_stream(manager, &route(&fixture), HANG_GUARD)
                .await
                .unwrap_err();
            let refused = error
                .chain()
                .find_map(|cause| cause.downcast_ref::<crate::transport::manager::Refused>())
                .unwrap_or_else(|| panic!("expected a refusal, got {error:#}"));
            assert!(refused.is_permanent());
        }
        blocking(|| fixture.host.stop()).unwrap();
    })
    .await;
}

/// A device that is not paired is refused on `bmux/session/2` as on
/// `bmux/session/1`, with the reason.
#[tokio::test(flavor = "multi_thread")]
async fn an_unpaired_device_is_refused_on_session_v2() {
    host_scope(async move {
        let fixture = hosting();
        let manager = device();
        let error = open_stream(&manager, &route(&fixture), HANG_GUARD)
            .await
            .unwrap_err();
        let refused = error
            .chain()
            .find_map(|cause| cause.downcast_ref::<crate::transport::manager::Refused>())
            .unwrap_or_else(|| panic!("expected a refusal, got {error:#}"));
        assert!(refused.is_permanent());
        assert!(!refused.is_revoked());
        blocking(|| fixture.host.stop()).unwrap();
    })
    .await;
}

/// Once paired, a device reaches the host anew: a connection from before belongs
/// to the pairing before, and may be about to say that one was revoked.
#[tokio::test(flavor = "multi_thread")]
async fn a_paired_device_leaves_the_connections_it_had_to_the_host() {
    host_scope(async move {
        for links in [false, true] {
            let mut fixture = hosting();
            let manager = device_with(links);
            let paired = pair_device(&fixture, &manager, true).await.unwrap();
            let before = echo_once(&manager, &mut fixture).await;
            assert_eq!(manager.live_connections().await, 1, "links: {links}");

            manager.paired(&route(&fixture).host_key).await;
            assert_eq!(manager.live_connections().await, 0, "links: {links}");
            let after = echo_once(&manager, &mut fixture).await;
            assert_ne!(after.connection_id(), before.connection_id());
            assert_eq!(after.subject_id(), paired.principal);
            blocking(|| fixture.host.stop()).unwrap();
        }
    })
    .await;
}

/// A peer that completes the `bmux/session/2` handshake and then sends no
/// delegation is dropped within the delegation deadline, freeing its handshake
/// slot. It may be a paired device on a slow path, so it is told to try again,
/// not that it is not paired.
#[tokio::test(flavor = "multi_thread")]
async fn a_silent_session_v2_peer_is_dropped_within_the_delegation_deadline() {
    host_scope(async move {
        let fixture = hosting();
        let route = route(&fixture);
        let peer = bmux_plugin_sdk::rt::quic::Endpoint::bind(&crate::transport::config(
            &bmux_plugin_sdk::rt::quic::SecretKey::generate(),
            &RelayPolicy::Disabled,
            Some("127.0.0.1:0".parse().unwrap()),
            &[],
        ))
        .await
        .unwrap();
        let addr = crate::transport::endpoint_addr(route.host_key, &route.addrs, None).unwrap();
        let started = std::time::Instant::now();
        let connection = peer
            .connect(
                &addr,
                crate::transport::SESSION_V2_ALPN,
                bmux_plugin_sdk::rt::quic::TransportLimits::default(),
            )
            .await
            .unwrap();
        let closed = tokio::time::timeout(HANG_GUARD, connection.closed())
            .await
            .expect("the host keeps a silent peer");
        // Started before dialing, so the host's deadline cannot have started
        // earlier: a loaded machine only lengthens the wait. That the host
        // ended the wait is shown by its close code below, not by a bound on
        // how quickly it did.
        let waited = started.elapsed();
        assert!(
            waited
                >= crate::transport::delegation::RECEIVE_TIMEOUT
                    .saturating_sub(Duration::from_millis(500)),
            "dropped before the deadline ({waited:?}): {closed:?}"
        );
        assert_eq!(
            closed.application_code(),
            Some(u64::from(crate::transport::close::LATE)),
            "expected the host to close the connection, got {closed:?}"
        );
        peer.close().await;
        blocking(|| fixture.host.stop()).unwrap();
    })
    .await;
}

/// A host from before `bmux/session/2` is dialed on `bmux/session/1` as the
/// device itself.
#[tokio::test(flavor = "multi_thread")]
async fn a_host_without_session_v2_is_dialed_as_the_device() {
    host_scope(async move {
        let host_key = bmux_plugin_sdk::rt::quic::SecretKey::generate();
        let endpoint =
            bmux_plugin_sdk::rt::quic::Endpoint::bind(&bmux_plugin_sdk::rt::quic::EndpointConfig {
                alpns: vec![crate::transport::SESSION_ALPN.to_vec()],
                ..crate::transport::config(
                    &host_key,
                    &RelayPolicy::Disabled,
                    Some("127.0.0.1:0".parse().unwrap()),
                    &[],
                )
            })
            .await
            .unwrap();
        let route = HostRoute {
            host_key: host_key.public(),
            addrs: endpoint.bound_sockets(),
            relay: None,
        };
        let accepted = bmux_plugin_sdk::rt::spawn({
            let endpoint = endpoint.clone();
            async move {
                loop {
                    let incoming = endpoint.accept().await.unwrap().unwrap();
                    // The `bmux/session/2` attempt fails its handshake here.
                    if let Ok(connection) = incoming.accept().await {
                        return connection;
                    }
                }
            }
        });
        let device_key = bmux_plugin_sdk::rt::quic::SecretKey::generate();
        let manager = ConnectionManager::separate_process(&device_key, &loopback_transport());
        let connection = manager.connection(&route, HANG_GUARD).await.unwrap();
        assert_eq!(connection.alpn(), crate::transport::SESSION_ALPN);
        let served = tokio::time::timeout(HANG_GUARD, accepted)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(served.remote_id(), device_key.public());
        // Later dials go straight to `bmux/session/1`.
        manager.forget(&route, &connection).await;
        connection.close(0, b"done");
        endpoint.close().await;
    })
    .await;
}

/// The connection a killed host process leaves looks open for a while, and nothing answers on it.
#[tokio::test(flavor = "multi_thread")]
async fn a_host_that_no_longer_answers_on_a_connection_is_greeted_on_a_new_one() {
    host_scope(async move {
        let host_key = bmux_plugin_sdk::rt::quic::SecretKey::generate();
        let endpoint =
            bmux_plugin_sdk::rt::quic::Endpoint::bind(&bmux_plugin_sdk::rt::quic::EndpointConfig {
                alpns: vec![crate::transport::SESSION_ALPN.to_vec()],
                ..crate::transport::config(
                    &host_key,
                    &RelayPolicy::Disabled,
                    Some("127.0.0.1:0".parse().unwrap()),
                    &[],
                )
            })
            .await
            .unwrap();
        let route = HostRoute {
            host_key: host_key.public(),
            addrs: endpoint.bound_sockets(),
            relay: None,
        };
        // Answers each greeting with the number of its connection; on the first connection, only
        // the first greeting.
        let host = bmux_plugin_sdk::rt::spawn({
            let endpoint = endpoint.clone();
            async move {
                let mut connections = Vec::new();
                loop {
                    let incoming = endpoint.accept().await.unwrap().unwrap();
                    let Ok(connection) = incoming.accept().await else {
                        continue;
                    };
                    let number = u8::try_from(connections.len()).unwrap();
                    connections.push(connection.clone());
                    bmux_plugin_sdk::rt::spawn(async move {
                        let mut unanswered = Vec::new();
                        while let Ok((mut send, mut recv)) = connection.accept_bi().await {
                            let mut greeting = [0; 2];
                            recv.read_exact(&mut greeting).await.unwrap();
                            if number > 0 || unanswered.is_empty() {
                                send.write_all(&[number]).await.unwrap();
                                send.flush().await.unwrap();
                            }
                            unanswered.push((send, recv));
                        }
                    });
                }
            }
        });
        let device_key = bmux_plugin_sdk::rt::quic::SecretKey::generate();
        let manager = ConnectionManager::separate_process(&device_key, &loopback_transport());
        let greeted = || async {
            let greet = |mut stream: crate::transport::manager::SessionStream| async move {
                stream.write_all(b"hi").await?;
                stream.flush().await?;
                stream.read_u8().await
            };
            let answer = manager.greet(&route, HANG_GUARD, greet);
            tokio::time::timeout(HANG_GUARD, answer)
                .await
                .expect("the host answers")
                .unwrap()
                .0
                .unwrap()
        };
        assert_eq!(greeted().await, 0);
        assert_eq!(greeted().await, 1, "on a new connection");
        assert_eq!(greeted().await, 1, "which is the one used from then on");
        host.abort();
        endpoint.close().await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_paired_as_a_peer_is_the_same_device_when_it_is_admitted_again() {
    host_scope(async move {
        let fixture = hosting();
        let manager = device();
        let device_key = manager.device_endpoint().await.unwrap().id().to_string();
        let paired = pair_answered(&fixture, &manager, "node-b", |session, request| {
            fixture
                .host
                .approve_peer(session, request, &fixture.grants)
                .unwrap();
        })
        .await
        .unwrap();
        assert_eq!(
            paired.principal,
            crate::peer_trust::peer_principal(&device_key)
        );
        assert!(blocking(|| fixture.host.revoke_key(&device_key, &fixture.grants)).unwrap());
        let (admitted, created) = blocking(|| {
            fixture
                .host
                .admit_peer(&device_key, "node-b", &fixture.grants)
        })
        .unwrap();
        assert!(created);
        assert_eq!(admitted.principal, paired.principal);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn admitted_peers_act_with_the_derived_principal_until_revoked() {
    host_scope(async move {
        let fixture = hosting();
        let peer = bmux_plugin_sdk::rt::quic::SecretKey::generate()
            .public()
            .to_string();
        let (admitted, created) =
            blocking(|| fixture.host.admit_peer(&peer, "node-b", &fixture.grants)).unwrap();
        assert!(created);
        assert_eq!(admitted.principal, crate::peer_trust::peer_principal(&peer));
        assert_eq!(admitted.state, crate::trust::DeviceState::Active);
        assert_eq!(
            fixture
                .grants
                .roles
                .lock()
                .unwrap()
                .get(&admitted.principal),
            Some(&Role::Full)
        );
        // Admitting again changes nothing; a name in use gets a suffix.
        let (_, created) =
            blocking(|| fixture.host.admit_peer(&peer, "node-b", &fixture.grants)).unwrap();
        assert!(!created);
        let other = bmux_plugin_sdk::rt::quic::SecretKey::generate()
            .public()
            .to_string();
        let (second, _) =
            blocking(|| fixture.host.admit_peer(&other, "node-b", &fixture.grants)).unwrap();
        assert_eq!(second.name, "node-b-2");
        // A host never admits its own host key.
        let own = fixture.host.status().endpoint_id;
        assert!(blocking(|| fixture.host.admit_peer(&own, "self", &fixture.grants)).is_err());

        assert!(blocking(|| fixture.host.revoke_key(&peer, &fixture.grants)).unwrap());
        assert!(!blocking(|| fixture.host.revoke_key(&peer, &fixture.grants)).unwrap());
        assert!(
            fixture
                .grants
                .roles
                .lock()
                .unwrap()
                .get(&admitted.principal)
                .is_none()
        );

        // Revoked by the cluster (the member left): rejoining re-admits it.
        let (again, created) =
            blocking(|| fixture.host.admit_peer(&peer, "node-b", &fixture.grants)).unwrap();
        assert!(created);
        assert_eq!(again.state, crate::trust::DeviceState::Active);
        // Revoked by the owner: membership never brings it back.
        let revoked = blocking(|| fixture.host.revoke(&peer, &fixture.grants)).unwrap();
        assert_eq!(revoked.revoked_by, Some(crate::trust::RevokedBy::Owner));
        let (kept, created) =
            blocking(|| fixture.host.admit_peer(&peer, "node-b", &fixture.grants)).unwrap();
        assert!(!created);
        assert_eq!(kept.state, crate::trust::DeviceState::Revoked);
        let identity = fixture.host.transport_identity().unwrap();
        assert_eq!(identity.host_key, own);
        assert_ne!(identity.device_key, identity.host_key);
        assert_ne!(identity.addrs, Vec::<std::net::SocketAddr>::new());
    })
    .await;
}

/// Demote the linked device: forwards it joined as full end, the link
/// stays, and later forwards get the new role. Returns a fresh `echo` stream.
async fn demote_and_forward(
    fixture: &Fixture,
    manager: &ConnectionManager,
    route: &HostRoute,
) -> bmux_remote_transport::transport::forward::ForwardStream {
    let full = manager
        .open_forward(route, "full-echo", HANG_GUARD)
        .await
        .unwrap()
        .unwrap();
    let mut full = full.stream;
    blocking(|| {
        fixture
            .host
            .set_role("laptop", Role::ViewOnly, &fixture.grants)
    })
    .unwrap();
    let mut rest = Vec::new();
    let ended = tokio::time::timeout(HANG_GUARD, full.read_to_end(&mut rest))
        .await
        .expect("a demoted device's full-only stream ends");
    assert!(ended.is_err() || rest.is_empty());
    assert_eq!(
        manager
            .open_forward(route, "full-echo", HANG_GUARD)
            .await
            .unwrap()
            .err(),
        Some(Refusal::Forbidden)
    );
    let mut stream = manager
        .open_forward(route, "echo", HANG_GUARD)
        .await
        .unwrap()
        .unwrap()
        .stream;
    stream.write_all(b"pong").await.unwrap();
    let mut echoed = [0; 4];
    stream.read_exact(&mut echoed).await.unwrap();
    assert_eq!(&echoed, b"pong");
    stream
}

/// `echo` is a TCP echo service on the host and `udp-echo` a UDP service;
/// nothing else exists.
struct EchoTarget(std::net::SocketAddr);

impl Resolver for EchoTarget {
    fn resolve<'a>(&'a self, device: &'a crate::trust::Device, target: &'a str) -> Resolution<'a> {
        Box::pin(async move {
            // The name the owner approved, not the one the device sent.
            assert_eq!(device.name, "laptop");
            match target {
                "echo" => Ok(Target::Tcp(self.0)),
                // Reachable with the full role only.
                "full-echo" if device.role == Role::Full => Ok(Target::Tcp(self.0)),
                "full-echo" => Err(Refusal::Forbidden),
                "udp-echo" => Ok(Target::Udp("127.0.0.1:9".parse().unwrap())),
                _ => Err(Refusal::NotFound),
            }
        })
    }
}

async fn echo_service() -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    bmux_plugin_sdk::rt::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            bmux_plugin_sdk::rt::spawn(async move {
                let (mut read, mut write) = socket.split();
                let _ = tokio::io::copy(&mut read, &mut write).await;
            });
        }
    });
    address
}

/// A paired device reaches a host target over `bmux/forward/1` through the
/// real listener; revoking the device ends its forwarded streams, and the
/// host refuses its next forward connection.
#[tokio::test(flavor = "multi_thread")]
async fn a_paired_device_forwards_to_a_host_target_until_revoked() {
    host_scope(async move {
        let mut fixture = hosting_with(Some(Arc::new(EchoTarget(echo_service().await))));
        let manager = device();
        pair_device(&fixture, &manager, true).await.unwrap();
        let route = route(&fixture);
        let forwarded = manager
            .open_forward(&route, "echo", HANG_GUARD)
            .await
            .unwrap()
            .unwrap();
        assert!(!forwarded.datagrams);
        let mut stream = forwarded.stream;
        stream.write_all(b"ping").await.unwrap();
        let mut echoed = [0; 4];
        stream.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"ping");
        assert_eq!(
            manager
                .open_forward(&route, "nothing", HANG_GUARD)
                .await
                .unwrap()
                .err(),
            Some(Refusal::NotFound)
        );
        // A stream offered as a loopback port carries the same bytes to a
        // local program that sends the token first.
        let offered = manager
            .open_forward(&route, "echo", HANG_GUARD)
            .await
            .unwrap()
            .unwrap()
            .stream;
        let (offer, relay) = bmux_plugin_runtime::background::BackgroundTasks::new()
            .with_host_io(HostIoSet::NONE.with(HostIo::TcpListen))
            .scoped(bmux_remote_transport::transport::tunnel::offer(
                offered, HANG_GUARD,
            ))
            .await
            .unwrap();
        let relay = tokio::spawn(relay);
        let mut local = tokio::net::TcpStream::connect(offer.address).await.unwrap();
        local.write_all(&offer.token).await.unwrap();
        local.write_all(b"pong").await.unwrap();
        local.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"pong");
        drop(local);
        relay.await.unwrap();
        // A UDP target opens a datagram stream.
        let udp = manager
            .open_forward(&route, "udp-echo", HANG_GUARD)
            .await
            .unwrap()
            .unwrap();
        assert!(udp.datagrams);
        drop(udp);
        // Forwarded streams never reach the server.
        assert!(fixture.accepted.try_recv().is_err());
        // A device without links forwards on `bmux/forward/1`, though the
        // host serves links.
        let live = fixture.host.live_connections();
        assert_eq!(live.len(), 1);
        assert!(live[0].link.is_none(), "an old client's plain connection");

        fixture.host.revoke("laptop", &fixture.grants).unwrap();
        let mut rest = Vec::new();
        let ended = tokio::time::timeout(HANG_GUARD, stream.read_to_end(&mut rest))
            .await
            .expect("a revoked device's stream ends");
        assert!(ended.is_err() || rest.is_empty());
        let refused = manager
            .open_forward(&route, "echo", HANG_GUARD)
            .await
            .unwrap_err();
        assert!(format!("{refused:#}").contains("revoked"), "{refused:#}");
    })
    .await;
}

/// A host that resolves no forward targets does not offer `bmux/forward/1`.
#[tokio::test(flavor = "multi_thread")]
async fn a_host_without_forward_targets_refuses_forwarding() {
    host_scope(async move {
        let fixture = hosting();
        let manager = device();
        pair_device(&fixture, &manager, true).await.unwrap();
        let error = manager
            .open_forward(&route(&fixture), "echo", HANG_GUARD)
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("does not forward streams"),
            "{error:#}"
        );
    })
    .await;
}

/// A device whose session streams go over links.
fn linked_device() -> Arc<ConnectionManager> {
    ConnectionManager::shared(
        &bmux_plugin_sdk::rt::quic::SecretKey::generate(),
        &crate::transport::manager::ClientTransport {
            links: true,
            ..loopback_transport()
        },
    )
}

/// A host that does or does not serve links.
fn hosting_links(links: bool) -> Fixture {
    hosting_links_with(links, None)
}

/// A host that does or does not serve links, resolving forward targets
/// with `forward`.
fn hosting_links_with(links: bool, forward: Option<Arc<dyn Resolver>>) -> Fixture {
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let host = Host::new(
        root.path(),
        RemoteSettings {
            links,
            ..settings()
        },
    )
    .unwrap();
    host.set_forward(forward);
    let (sender, accepted) = tokio::sync::mpsc::unbounded_channel();
    host.set_ingress(Some(IngressPort::Local(StreamIngressHandle::new(
        Arc::new(FakeIngress(sender)),
    ))));
    let grants = MemoryGrants::default();
    blocking(|| host.set_enabled(true, &grants)).unwrap();
    Fixture {
        root,
        host,
        grants,
        accepted,
    }
}

fn refusal_of(error: &bmux_error::Error) -> &crate::transport::manager::Refused {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<crate::transport::manager::Refused>())
        .unwrap_or_else(|| panic!("expected a refusal, got {error:#}"))
}

/// New client, new host: the session stream crosses a link, the host sees
/// a link (its report) for the device, and revoking the device closes the
/// link and refuses the next one.
#[tokio::test(flavor = "multi_thread")]
async fn a_linked_device_streams_over_a_link_until_revoked() {
    host_scope(async move {
        let mut fixture = hosting_links(true);
        let manager = linked_device();
        let paired = pair_device(&fixture, &manager, true).await.unwrap();
        let binding = echo_once(&manager, &mut fixture).await;
        assert_eq!(binding.subject_id(), paired.principal);
        // A second stream shares the link.
        let again = echo_once(&manager, &mut fixture).await;
        assert_eq!(again.connection_id(), binding.connection_id());
        let link = manager
            .link(&route(&fixture), HANG_GUARD)
            .await
            .unwrap()
            .expect("the host serves links");
        assert_eq!(link.report().routes.len(), 1);
        let live = fixture.host.live_connections();
        assert_eq!(live.len(), 1);
        let report = live[0].link.as_ref().expect("a link, not a connection");
        assert_eq!(report["dialer"], false, "{report}");
        assert_eq!(report["routes"].as_array().unwrap().len(), 1, "{report}");
        let connector = fixture.host.links_report().expect("links are served");
        assert_eq!(connector["links"].as_array().unwrap().len(), 1);
        // Not a plain connection: nothing was dialed on the plain ALPNs.
        assert_eq!(manager.live_connections().await, 1);

        fixture.host.revoke("laptop", &fixture.grants).unwrap();
        tokio::time::timeout(HANG_GUARD, binding.revoked())
            .await
            .expect("revocation reaches the binding");
        tokio::time::timeout(HANG_GUARD, link.link().closed())
            .await
            .unwrap();
        assert_eq!(
            link.close_code(),
            Some(u64::from(crate::transport::close::REVOKED))
        );
        let error = open_stream(&manager, &route(&fixture), HANG_GUARD)
            .await
            .map(|_| ())
            .unwrap_err();
        assert!(refusal_of(&error).is_revoked(), "{error:#}");
        blocking(|| fixture.host.stop()).unwrap();
    })
    .await;
}

/// A link that is given up, as one that seems dead is, takes no new streams. Those open on it go
/// on, and it closes with the last of them.
#[tokio::test(flavor = "multi_thread")]
async fn streams_go_on_over_a_link_that_was_given_up() {
    host_scope(async move {
        let mut fixture = hosting_links(true);
        let manager = linked_device();
        pair_device(&fixture, &manager, true).await.unwrap();
        let (mut stream, _) = open_stream(&manager, &route(&fixture), HANG_GUARD)
            .await
            .unwrap();
        let envelope = |payload: &[u8]| {
            bmux_ipc::Envelope::new(7, bmux_ipc::EnvelopeKind::Request, payload.to_vec())
        };
        stream.send_envelope(&envelope(b"before")).await.unwrap();
        let (mut served, old) = tokio::time::timeout(HANG_GUARD, fixture.accepted.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(served.recv_envelope().await.unwrap().payload, b"before");

        // Gives up what there is to the host.
        manager.paired(&route(&fixture).host_key).await;
        let new = echo_once(&manager, &mut fixture).await;
        assert_ne!(new.connection_id(), old.connection_id());

        stream.send_envelope(&envelope(b"after")).await.unwrap();
        let received = tokio::time::timeout(HANG_GUARD, served.recv_envelope()).await;
        assert_eq!(received.unwrap().unwrap().payload, b"after");
        served.send_envelope(&envelope(b"answer")).await.unwrap();
        let answer = tokio::time::timeout(HANG_GUARD, stream.recv_envelope()).await;
        assert_eq!(answer.unwrap().unwrap().payload, b"answer");

        assert_eq!(fixture.host.live_connections().len(), 2);
        drop(stream);
        bmux_test_support::wait::until_async(
            "the link to close",
            || fixture.host.live_connections().len() == 1,
            || tokio::time::sleep(bmux_test_support::wait::POLL_INTERVAL),
        )
        .await;
        blocking(|| fixture.host.stop()).unwrap();
    })
    .await;
}

/// A link channel from a device that is not paired never joins a link: it
/// is refused at its delegation, as a plain connection is.
#[tokio::test(flavor = "multi_thread")]
async fn an_unpaired_device_gets_no_link() {
    host_scope(async move {
        let mut fixture = hosting_links(true);
        let stranger = linked_device();
        let error = stranger
            .link(&route(&fixture), HANG_GUARD)
            .await
            .map(|_| ())
            .unwrap_err();
        let refused = refusal_of(&error);
        assert!(refused.is_permanent() && !refused.is_revoked(), "{refused}");
        assert!(fixture.accepted.try_recv().is_err());
        assert_eq!(fixture.host.live_connections().len(), 0);
        let connector = fixture.host.links_report().unwrap();
        assert!(
            connector["links"].as_array().unwrap().is_empty(),
            "{connector}"
        );
    })
    .await;
}

/// New client, old host (one that refuses the link ALPN): the client falls
/// back to plain `bmux/session/2`. Old client, new host: a client without
/// links reaches a host that serves them on the plain ALPN.
#[tokio::test(flavor = "multi_thread")]
async fn links_fall_back_to_plain_both_ways() {
    host_scope(async move {
        let mut old_host = hosting_links(false);
        let manager = linked_device();
        pair_device(&old_host, &manager, true).await.unwrap();
        echo_once(&manager, &mut old_host).await;
        assert!(
            manager
                .link(&route(&old_host), HANG_GUARD)
                .await
                .unwrap()
                .is_none(),
            "a host without links is reached on the plain ALPN"
        );
        let live = old_host.host.live_connections();
        assert_eq!(live.len(), 1);
        assert!(live[0].link.is_none());
        assert!(old_host.host.links_report().is_none());

        let mut new_host = hosting_links(true);
        let old_client = device();
        pair_device(&new_host, &old_client, true).await.unwrap();
        echo_once(&old_client, &mut new_host).await;
        let live = new_host.host.live_connections();
        assert_eq!(live.len(), 1);
        assert!(live[0].link.is_none(), "an old client's plain connection");
    })
    .await;
}

/// The forward streams of a link report (the side's `resumable`).
fn forward_streams(report: &serde_json::Value) -> serde_json::Value {
    report["resumable"]["kinds"]
        .as_array()
        .and_then(|kinds| kinds.iter().find(|kind| kind["kind"] == "forward"))
        .cloned()
        .unwrap_or_else(|| panic!("no forward streams in {report}"))
}

/// New client, new host: a forward goes over the device's link as a
/// stream of its own kind, answered by the host's resolver as on
/// `bmux/forward/1` (refusals, UDP targets), with no forward connection
/// beside the link. Both sides count the link's forwards and their bytes,
/// and revoking the device ends the forwarded stream.
#[tokio::test(flavor = "multi_thread")]
async fn a_linked_device_forwards_over_its_link_until_revoked() {
    host_scope(async move {
        let mut fixture =
            hosting_links_with(true, Some(Arc::new(EchoTarget(echo_service().await))));
        let manager = linked_device();
        pair_device(&fixture, &manager, true).await.unwrap();
        let route = route(&fixture);
        let forwarded = manager
            .open_forward(&route, "echo", HANG_GUARD)
            .await
            .unwrap()
            .unwrap();
        assert!(!forwarded.datagrams);
        let mut stream = forwarded.stream;
        stream.write_all(b"ping").await.unwrap();
        let mut echoed = [0; 4];
        stream.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"ping");
        assert_eq!(
            manager
                .open_forward(&route, "nothing", HANG_GUARD)
                .await
                .unwrap()
                .err(),
            Some(Refusal::NotFound)
        );
        let udp = manager
            .open_forward(&route, "udp-echo", HANG_GUARD)
            .await
            .unwrap()
            .unwrap();
        assert!(udp.datagrams);
        drop(udp);
        assert!(fixture.accepted.try_recv().is_err());

        // One link and nothing else: no `bmux/forward/1` connection.
        assert_eq!(manager.live_connections().await, 1);
        let link = manager
            .link(&route, HANG_GUARD)
            .await
            .unwrap()
            .expect("the host serves links");
        let ours = forward_streams(&link.report_json());
        assert_eq!(ours["opened"], 3, "{ours}");
        // Each request (version, length, name), and the echoed `ping`.
        assert_eq!(
            ours["bytes_sent"].as_u64().unwrap(),
            (3 + 4) + 4 + (3 + 7) + (3 + 8),
            "{ours}"
        );
        let live = fixture.host.live_connections();
        assert_eq!(live.len(), 1);
        let report = live[0].link.as_ref().expect("a link, not a connection");
        let theirs = forward_streams(report);
        assert_eq!(theirs["opened"], 3, "{report}");
        assert!(theirs["open"].as_u64().unwrap() >= 1, "{report}");
        assert!(theirs["bytes_received"].as_u64().unwrap() >= 4, "{report}");

        let mut stream = demote_and_forward(&fixture, &manager, &route).await;

        fixture.host.revoke("laptop", &fixture.grants).unwrap();
        let mut rest = Vec::new();
        let ended = tokio::time::timeout(HANG_GUARD, stream.read_to_end(&mut rest))
            .await
            .expect("a revoked device's forwarded stream ends");
        assert!(ended.is_err() || rest.is_empty());
        let refused = manager
            .open_forward(&route, "echo", HANG_GUARD)
            .await
            .unwrap_err();
        assert!(refusal_of(&refused).is_revoked(), "{refused:#}");
        blocking(|| fixture.host.stop()).unwrap();
    })
    .await;
}

/// New client, hosts that take no forwards on links: one without links
/// gets the forward on `bmux/forward/1`; one with links but no forward
/// targets says so when asked, and the client's forward then meets the plain
/// ALPN's refusal, as it would without links.
#[tokio::test(flavor = "multi_thread")]
async fn a_linked_device_forwards_on_bmux_forward_to_hosts_without_link_forwards() {
    host_scope(async move {
        let old_host = hosting_links_with(false, Some(Arc::new(EchoTarget(echo_service().await))));
        let manager = linked_device();
        pair_device(&old_host, &manager, true).await.unwrap();
        let mut stream = manager
            .open_forward(&route(&old_host), "echo", HANG_GUARD)
            .await
            .unwrap()
            .unwrap()
            .stream;
        stream.write_all(b"ping").await.unwrap();
        let mut echoed = [0; 4];
        stream.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"ping");
        let live = old_host.host.live_connections();
        assert_eq!(live.len(), 1);
        assert!(live[0].link.is_none(), "a plain forward connection");

        let no_forwards = hosting_links(true);
        let manager = linked_device();
        pair_device(&no_forwards, &manager, true).await.unwrap();
        let link = manager
            .link(&route(&no_forwards), HANG_GUARD)
            .await
            .unwrap()
            .expect("the host serves links");
        assert!(link.accepts(StreamKind::Session).await.unwrap());
        assert!(!link.accepts(StreamKind::Forward).await.unwrap());
        let error = manager
            .open_forward(&route(&no_forwards), "echo", HANG_GUARD)
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("does not forward streams"),
            "{error:#}"
        );
    })
    .await;
}

/// A server that stops cancels its calls, and waits until they ended.
#[tokio::test]
async fn cancelling_a_call_ends_its_dial_that_nobody_answers() {
    use crate::known_hosts::{KnownHost, KnownHosts};
    use bmux_connections_plugin_api::connection_types::{
        ConnectionError, ServiceInvocation, ServiceInvokeKind,
    };
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let paths = bmux_config::ConfigPaths::new(
        root.path().join("c"),
        root.path().join("r"),
        root.path().join("d"),
        root.path().join("s"),
    );
    std::fs::create_dir_all(&paths.config_dir).unwrap();
    std::fs::write(
        paths.config_dir.join("bmux.toml"),
        "[plugins.settings.\"bmux.connections\".remote.relay]\nmode = \"disabled\"\n",
    )
    .unwrap();
    // Takes packets and says nothing, as a machine that was switched off.
    let gone = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    KnownHosts::open(&paths.state_dir, crate::cli::CLIENT_PROFILE)
        .unwrap()
        .insert(
            "gone",
            KnownHost {
                host_key: bmux_plugin_sdk::rt::quic::SecretKey::generate()
                    .public()
                    .to_string(),
                addrs: vec![gone.local_addr().unwrap()],
                relay: None,
                principal: switchy_uuid::Uuid::from_u128(1),
                role: None,
                last_path: None,
                last_runtime: None,
            },
        )
        .unwrap();
    let cancellation = bmux_plugin_sdk::ServiceCancellation::new();
    let invocation = ServiceInvocation {
        target: "gone".into(),
        capability: "x".into(),
        kind: ServiceInvokeKind::InvokeQuery,
        interface_id: "x".into(),
        operation: "x".into(),
        payload: vec![],
        options: None,
    };
    let mut call = std::pin::pin!(host_scope(crate::invoke::invoke(
        &paths,
        &cancellation,
        None,
        invocation
    )));
    let mut packet = [0; 2048];
    tokio::select! {
        result = &mut call => panic!("ended before it dialled: {result:?}"),
        dialled = gone.recv_from(&mut packet) => drop(dialled.unwrap()),
    }
    cancellation.cancel();
    // The dial's own limit is longer.
    let ended = tokio::time::timeout(Duration::from_secs(5), call).await;
    assert_eq!(
        ended.expect("the dial ends when it is cancelled"),
        Err(ConnectionError::Cancelled {
            target: "gone".into()
        })
    );
}
