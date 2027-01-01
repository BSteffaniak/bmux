//! QUIC through the bundled facade and through the exact dynamic boundary
//! (`PlugRtV1` host table + plugin-side handles) in process: connect and
//! accept, streams, close codes and reasons, reset, stopped, refusal before
//! the handshake, waiting for online, observations, grants and teardown.
use super::guest::Client;
use super::host::PlugRtHost;
use super::io::{HostIo, HostIoSet};
use super::quic::{
    CloseReason, ConnectStage, Connection, Endpoint, EndpointAddr, EndpointConfig, IncomingAddr,
    Observation, RelayMode, SecretKey, TransportLimits,
};
use crate::background::BackgroundTasks;
use std::{io, time::Duration};
use switchy_async::io::{AsyncReadExt, AsyncWriteExt};

const ALPN: &[u8] = b"test/quic/1";

/// Steps of a simulated clock are of a length of their own in each run, up to days: longer than
/// any time these tests wait.
#[cfg(feature = "simulator")]
pub fn clock_in_milliseconds() {
    let _ = switchy_thread::simulator::scheduler();
    if switchy_time::simulator::step_multiplier() != 1 {
        switchy_time::simulator::set_step_multiplier(1);
    }
}

fn quic_only() -> HostIoSet {
    [HostIo::Quic].iter().collect()
}

fn dynamic() -> (&'static PlugRtHost, &'static Client) {
    let host = PlugRtHost::new(
        switchy_async::runtime::Handle::current(),
        "test.plug-rt-quic",
    );
    host.assume_fingerprint_match(true);
    let client = unsafe { Client::adopt(host.table()) }.expect("valid host table");
    (host, Box::leak(Box::new(client)))
}

fn config(alpns: &[&[u8]]) -> EndpointConfig {
    #[cfg(feature = "simulator")]
    clock_in_milliseconds();
    EndpointConfig {
        alpns: alpns.iter().map(|alpn| alpn.to_vec()).collect(),
        relay: RelayMode::Disabled,
        bind_addr: Some("127.0.0.1:0".parse().unwrap()),
        ..EndpointConfig::new(SecretKey::generate())
    }
}

/// Where `endpoint` can be dialed: its key and its bound loopback address.
fn dial_addr(endpoint: &Endpoint) -> EndpointAddr {
    let mut addr = EndpointAddr::new(endpoint.id());
    for bound in endpoint.bound_sockets() {
        addr = addr.with_ip_addr(bound);
    }
    addr
}

#[track_caller]
fn within<F: std::future::Future>(future: F) -> impl std::future::Future<Output = F::Output> {
    let caller = std::panic::Location::caller();
    async move {
        switchy_async::time::timeout(bmux_test_support::wait::HANG_GUARD, future)
            .await
            .unwrap_or_else(|_| panic!("QUIC step at {caller} timed out"))
    }
}

/// The contract both packaging modes share, between a `server` and a
/// `client` endpoint bound through the same route.
async fn contract(server: Endpoint, client: Endpoint) {
    assert_ne!(server.id(), client.id());
    assert!(
        server
            .bound_sockets()
            .iter()
            .all(|addr| addr.ip().is_loopback())
    );

    // Connect, accept, and a stream both ways.
    let accepting = {
        let server = server.clone();
        switchy_async::task::spawn(async move {
            let incoming = server
                .accept()
                .await
                .unwrap()
                .expect("an incoming connection");
            assert!(matches!(incoming.remote_addr(), IncomingAddr::Ip { .. }));
            let connection = incoming.accept().await.unwrap();
            let (mut send, mut recv) = connection.accept_bi().await.unwrap();
            let mut hello = [0; 5];
            recv.read_exact(&mut hello).await.unwrap();
            send.write_all(&hello).await.unwrap();
            send.finish().unwrap();
            let rest = recv.read_to_end(1 << 20).await.unwrap();
            (connection, rest)
        })
    };
    let connection = within(client.connect(&dial_addr(&server), ALPN, TransportLimits::default()))
        .await
        .unwrap();
    assert_eq!(connection.alpn(), ALPN);
    assert_eq!(connection.remote_id(), server.id());
    assert!(connection.close_reason().is_none());
    assert!(!connection.paths().is_empty(), "a direct path is open");
    let (mut send, mut recv) = within(connection.open_bi()).await.unwrap();
    send.write_all(b"hello").await.unwrap();
    let mut echo = [0; 5];
    within(recv.read_exact(&mut echo)).await.unwrap();
    assert_eq!(&echo, b"hello");
    let large = vec![7_u8; 300_000];
    send.write_all(&large).await.unwrap();
    send.finish().unwrap();
    assert_eq!(within(recv.read_to_end(16)).await.unwrap(), b"");
    let (accepted, rest) = within(accepting).await.unwrap();
    assert_eq!(rest, large);
    assert_eq!(accepted.remote_id(), client.id());
    observed(&server, &client, &connection);

    // Reset: the reader learns the stream was abandoned.
    let (mut send, _recv) = within(connection.open_bi()).await.unwrap();
    send.write_all(b"x").await.unwrap();
    let (_, mut peer_recv) = within(accepted.accept_bi()).await.unwrap();
    send.reset(7).unwrap();
    let error = within(peer_recv.read_to_end(1 << 10)).await.unwrap_err();
    assert!(error.to_string().contains('7'), "{error}");

    // Stopped: the writer learns the peer stopped reading, with its code.
    let (mut send, _recv) = within(connection.open_bi()).await.unwrap();
    send.write_all(b"y").await.unwrap();
    let (_peer_send, mut peer_recv) = within(accepted.accept_bi()).await.unwrap();
    peer_recv.stop(9).unwrap();
    assert_eq!(within(send.stopped()).await, Ok(Some(9)));

    // Close: the peer reads the application code and reason.
    accepted.close(403, b"device revoked");
    let reason = within(connection.closed()).await;
    assert_eq!(
        reason,
        CloseReason::ApplicationClosed {
            code: 403,
            reason: b"device revoked".to_vec()
        }
    );
    assert_eq!(connection.close_reason(), Some(reason));
    assert!(
        within(connection.open_bi()).await.is_err(),
        "no streams on a closed connection"
    );

    // Refusal before the handshake costs the dialer its connect.
    let refusing = {
        let server = server.clone();
        switchy_async::task::spawn(async move {
            server.accept().await.unwrap().expect("incoming").refuse();
        })
    };
    let refused = within(client.connect(&dial_addr(&server), ALPN, TransportLimits::default()))
        .await
        .unwrap_err();
    assert_eq!(refused.stage, ConnectStage::Handshake, "{refused}");
    within(refusing).await.unwrap();

    // An ALPN the server does not accept fails the handshake, as TLS's
    // `no_application_protocol`, on both sides.
    let failing = {
        let server = server.clone();
        switchy_async::task::spawn(async move {
            server
                .accept()
                .await
                .unwrap()
                .expect("incoming")
                .accept()
                .await
        })
    };
    let unsupported = within(client.connect(
        &dial_addr(&server),
        b"test/other",
        TransportLimits::default(),
    ))
    .await
    .unwrap_err();
    assert!(unsupported.is_no_application_protocol(), "{unsupported:?}");
    assert_eq!(unsupported.stage, ConnectStage::Handshake);
    // A simulated server refuses it by itself, and goes on waiting for another.
    #[cfg(feature = "simulator")]
    {
        failing.abort();
        assert!(failing.await.is_err(), "nothing was there to accept");
    }
    #[cfg(not(feature = "simulator"))]
    assert!(
        within(failing).await.unwrap().is_err(),
        "the server's side fails too"
    );
    // Accepting it after `set_alpns` works.
    server
        .set_alpns(vec![ALPN.to_vec(), b"test/other".to_vec()])
        .unwrap();
    let accepting = {
        let server = server.clone();
        switchy_async::task::spawn(async move {
            server
                .accept()
                .await
                .unwrap()
                .unwrap()
                .accept()
                .await
                .unwrap()
        })
    };
    let other = within(client.connect(
        &dial_addr(&server),
        b"test/other",
        TransportLimits::default(),
    ))
    .await
    .unwrap();
    assert_eq!(other.alpn(), b"test/other");
    let other_side = within(accepting).await.unwrap();
    other.close(0, b"done");
    assert_eq!(
        within(other_side.closed()).await.application_code(),
        Some(0)
    );

    // Without relays the endpoint never reports online; waiting is woken
    // only by the host and cancelling it releases it.
    // A simulated one without relays is online once bound.
    #[cfg(not(feature = "simulator"))]
    assert!(
        switchy_async::time::timeout(Duration::from_millis(200), client.online())
            .await
            .is_err()
    );

    client.close().await;
    assert!(within(client.accept()).await.unwrap().is_none(), "closed");
    server.close().await;
    // A closed endpoint has nothing to accept: replacing its ALPNs is not
    // an error.
    server.set_alpns(vec![ALPN.to_vec()]).unwrap();
}

/// The endpoints' and the connection's observations cross the boundary:
/// the dial and its acceptance with their outcomes, and backend details.
fn observed(server: &Endpoint, client: &Endpoint, connection: &Connection) {
    let kinds = |observation: &Observation| {
        observation
            .events
            .iter()
            .map(|event| event.kind.clone())
            .collect::<Vec<_>>()
    };
    let dialed = client.observation();
    let started = dialed
        .events
        .iter()
        .find(|event| event.kind == "dial_started")
        .unwrap_or_else(|| panic!("no dial_started in {:?}", kinds(&dialed)));
    let succeeded = dialed
        .events
        .iter()
        .find(|event| event.kind == "dial_succeeded")
        .unwrap_or_else(|| panic!("no dial_succeeded in {:?}", kinds(&dialed)));
    assert_eq!(started.fields["attempt"], succeeded.fields["attempt"]);
    assert!(started.seq < succeeded.seq);
    // Simulated endpoints have other details.
    #[cfg(not(feature = "simulator"))]
    assert!(
        dialed.details.contains_key("relay_mode"),
        "{:?}",
        dialed.details.keys()
    );
    let accepted = server.observation();
    assert!(
        kinds(&accepted)
            .iter()
            .any(|kind| kind == "incoming_accepted"),
        "{:?}",
        kinds(&accepted)
    );
    let details = connection.observation().details;
    #[cfg(feature = "simulator")]
    assert!(!details.is_empty());
    #[cfg(not(feature = "simulator"))]
    assert!(details.contains_key("handshake"), "{:?}", details.keys());
}

/// A dial with default limits keeps the limits `client` was bound with
/// (one bidirectional stream from its peer at a time); `server` is bound
/// with defaults.
async fn dial_keeps_bound_limits(server: Endpoint, client: Endpoint) {
    let accepting = {
        let server = server.clone();
        switchy_async::task::spawn(async move {
            server
                .accept()
                .await
                .unwrap()
                .unwrap()
                .accept()
                .await
                .unwrap()
        })
    };
    let connection = within(client.connect(&dial_addr(&server), ALPN, TransportLimits::default()))
        .await
        .unwrap();
    let accepted = within(accepting).await.unwrap();
    let (mut first, _first_recv) = within(accepted.open_bi()).await.unwrap();
    first.write_all(b"1").await.unwrap();
    let (_, mut first_peer) = within(connection.accept_bi()).await.unwrap();
    let mut one = [0; 1];
    within(first_peer.read_exact(&mut one)).await.unwrap();
    assert!(
        switchy_async::time::timeout(Duration::from_millis(300), accepted.open_bi())
            .await
            .is_err(),
        "the client's bound limit of one stream holds for its default dial"
    );
    connection.close(0, b"done");
    client.close().await;
    server.close().await;
}

fn one_stream(mut config: EndpointConfig) -> EndpointConfig {
    config.transport.max_concurrent_bidi_streams = Some(1);
    config
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn bundled_quic_contract_and_grants() {
    let refused = Endpoint::bind(&config(&[ALPN])).await.unwrap_err();
    assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied);
    let narrow = BackgroundTasks::new().with_host_io([HostIo::TcpConnect].iter().collect());
    let error = narrow
        .scoped(Endpoint::bind(&config(&[ALPN])))
        .await
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert!(error.to_string().contains("quic"), "{error}");

    let tasks = BackgroundTasks::new().with_host_io(quic_only());
    let (server, client) = tasks
        .scoped(async {
            (
                Endpoint::bind(&config(&[ALPN])).await.unwrap(),
                Endpoint::bind(&config(&[])).await.unwrap(),
            )
        })
        .await;
    contract(server, client).await;

    let (server, client) = tasks
        .scoped(async {
            (
                Endpoint::bind(&config(&[ALPN])).await.unwrap(),
                Endpoint::bind(&one_stream(config(&[]))).await.unwrap(),
            )
        })
        .await;
    dial_keeps_bound_limits(server, client).await;
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn dynamic_quic_contract_grants_and_teardown() {
    let (host, client) = dynamic();
    // A scope without the grant is refused before anything binds.
    host.bind_scope(
        50,
        BackgroundTasks::new().with_host_io([HostIo::TcpListen].iter().collect()),
    );
    let denied = client
        .host_io(50)
        .quic_bind(&config(&[ALPN]))
        .await
        .unwrap_err();
    assert_eq!(denied.kind(), io::ErrorKind::PermissionDenied);
    assert!(denied.to_string().contains("quic"), "{denied}");
    let unscoped = client.host_io(0).quic_bind(&config(&[ALPN])).await;
    assert_eq!(
        unscoped.unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );

    host.bind_scope(51, BackgroundTasks::new().with_host_io(quic_only()));
    let route = client.host_io(51);
    let baseline = host.io_object_count();
    let server = route.quic_bind(&config(&[ALPN])).await.unwrap();
    let dialer = route.quic_bind(&config(&[])).await.unwrap();
    contract(server, dialer).await;
    let server = route.quic_bind(&config(&[ALPN])).await.unwrap();
    let dialer = route.quic_bind(&one_stream(config(&[]))).await.unwrap();
    dial_keeps_bound_limits(server, dialer).await;
    // Every settled operation released its object; only what the test still
    // holds (nothing) or what closed with it remains until the scope ends.
    host.unbind_scope(51);
    assert_eq!(
        host.io_object_count(),
        baseline,
        "the scope released everything"
    );
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scope_never_reaches_another_scopes_quic_objects() {
    let (host, client) = dynamic();
    host.bind_scope(61, BackgroundTasks::new().with_host_io(quic_only()));
    host.bind_scope(62, BackgroundTasks::new().with_host_io(quic_only()));
    let owner = client
        .host_io(61)
        .quic_bind(&config(&[ALPN]))
        .await
        .unwrap();
    let foreign = owner.object_id().expect("a host object");
    // Scope 62 names scope 61's endpoint: refused as if it did not exist.
    let table = host.table();
    let request = serde_json::to_vec(&super::io::OpenRequest::QuicSetAlpns {
        endpoint: foreign,
        alpns: Vec::new(),
    })
    .unwrap();
    let mut id = 0;
    let mut error = super::abi::RtIoError::empty();
    let status = unsafe {
        ((*table).io_open)(
            (*table).host,
            62,
            request.as_ptr(),
            request.len(),
            &raw mut id,
            &raw mut error,
        )
    };
    assert_eq!(status, super::abi::RT_IO_ERROR);
    assert_eq!(
        super::io::import_error(&error).kind(),
        io::ErrorKind::NotFound
    );
    owner.close().await;
    host.unbind_scope(61);
    host.unbind_scope(62);
}

/// An older host's `io_open`: it parses no QUIC request.
unsafe extern "C" fn older_io_open(
    _: *const std::ffi::c_void,
    _: u64,
    _: *const u8,
    _: usize,
    _: *mut u64,
    _: *mut super::abi::RtIoError,
) -> super::abi::RtStatus {
    super::abi::RT_INVALID
}

#[switchy_async::test]
async fn a_host_without_quic_is_named_as_such() {
    let (host, _) = dynamic();
    host.bind_scope(71, BackgroundTasks::new().with_host_io(quic_only()));
    // This host answers a request it cannot parse with `RT_INVALID`.
    let table = host.table();
    let unknown = br#"{"op":"quic-from-the-future","endpoint":1}"#;
    let mut id = 0;
    let mut error = super::abi::RtIoError::empty();
    let status = unsafe {
        ((*table).io_open)(
            (*table).host,
            71,
            unknown.as_ptr(),
            unknown.len(),
            &raw mut id,
            &raw mut error,
        )
    };
    assert_eq!(status, super::abi::RT_INVALID);
    // A host from before `rt::quic` answers every QUIC request that way; the
    // guest names it a host lacking QUIC.
    let mut older = unsafe { std::ptr::read(table) };
    older.io_open = older_io_open;
    let older: &'static super::abi::PlugRtV1 = Box::leak(Box::new(older));
    let client: &'static Client = Box::leak(Box::new(
        unsafe { Client::adopt(older) }.expect("valid host table"),
    ));
    let refused = client
        .host_io(71)
        .quic_bind(&config(&[ALPN]))
        .await
        .unwrap_err();
    assert_eq!(refused.kind(), io::ErrorKind::Unsupported, "{refused}");
    assert!(refused.to_string().contains("lacks QUIC"), "{refused}");
    host.unbind_scope(71);
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_handed_off_stream_is_served_by_the_host_only_for_its_own_scope() {
    let (host, client) = dynamic();
    host.bind_scope(81, BackgroundTasks::new().with_host_io(quic_only()));
    host.bind_scope(82, BackgroundTasks::new().with_host_io(quic_only()));
    let route = client.host_io(81);
    let server = route.quic_bind(&config(&[ALPN])).await.unwrap();
    let dialer = route.quic_bind(&config(&[])).await.unwrap();
    let accepting = {
        let server = server.clone();
        switchy_async::task::spawn(async move {
            server
                .accept()
                .await
                .unwrap()
                .unwrap()
                .accept()
                .await
                .unwrap()
        })
    };
    let connection = within(dialer.connect(&dial_addr(&server), ALPN, TransportLimits::default()))
        .await
        .unwrap();
    let accepted = within(accepting).await.unwrap();
    let (mut send, mut recv) = within(connection.open_bi()).await.unwrap();
    send.write_all(b"ping").await.unwrap();
    let (peer_send, peer_recv) = within(accepted.accept_bi()).await.unwrap();
    let super::io::HandOff::Remote(objects) = super::quic::hand_off(peer_send, peer_recv).unwrap()
    else {
        panic!("a dynamic stream hands off host objects");
    };
    let (read, write) = objects.release();
    // Another scope cannot take them, and the refusal leaves them in place.
    assert!(host.take_duplex(82, read, write).is_err());
    assert!(host.take_duplex(81, read, read).is_err());
    let mut duplex = host.take_duplex(81, read, write).unwrap();
    assert!(host.take_duplex(81, read, write).is_err(), "taken once");
    let mut ping = [0; 4];
    within(duplex.read_exact(&mut ping)).await.unwrap();
    assert_eq!(&ping, b"ping");
    duplex.write_all(b"pong").await.unwrap();
    duplex.shutdown().await.unwrap();
    assert_eq!(within(recv.read_to_end(16)).await.unwrap(), b"pong");
    connection.close(0, b"done");
    server.close().await;
    dialer.close().await;
    host.unbind_scope(81);
    host.unbind_scope(82);
}
