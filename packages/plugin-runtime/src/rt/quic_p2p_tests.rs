//! `switchy_p2p`'s conformance suite against `rt::quic::p2p` through the
//! bundled facade and through the exact dynamic boundary (`PlugRtV1` host
//! table + plugin-side handles) in process, and the dynamic route against a
//! host from before the contract's host operations.
use super::abi::{PlugRtV1, RT_INVALID, RtIoError, RtStatus};
use super::guest::Client;
use super::host::PlugRtHost;
use super::io::{HostIo, HostIoSet};
use super::quic::p2p::P2pEndpoint;
use super::quic::{Endpoint, EndpointConfig, RelayMode, SecretKey};
use crate::background::BackgroundTasks;
use async_trait::async_trait;
use std::{ffi::c_void, sync::OnceLock};
use switchy_async::io::{AsyncReadExt as _, AsyncWriteExt as _};
use switchy_p2p::conformance::{self, Harness};
use switchy_p2p::{Connection as _, Endpoint as _, EndpointEvent, SendStream as _, StreamError};

fn quic_only() -> HostIoSet {
    [HostIo::Quic].iter().collect()
}

/// A loopback endpoint without relays, accepting nothing yet.
fn config() -> EndpointConfig {
    #[cfg(feature = "simulator")]
    super::quic_tests::clock_in_milliseconds();
    EndpointConfig {
        relay: RelayMode::Disabled,
        bind_addr: Some("127.0.0.1:0".parse().unwrap()),
        ..EndpointConfig::new(SecretKey::generate())
    }
}

/// Endpoints bound through the bundled facade, in a scope granted QUIC.
struct Bundled(BackgroundTasks);

#[async_trait]
impl Harness for Bundled {
    type Endpoint = P2pEndpoint;

    async fn pair(&self) -> (P2pEndpoint, P2pEndpoint) {
        self.0
            .scoped(async {
                (
                    P2pEndpoint::new(Endpoint::bind(&config()).await.unwrap()),
                    P2pEndpoint::new(Endpoint::bind(&config()).await.unwrap()),
                )
            })
            .await
    }
}

fn bundled() -> Bundled {
    Bundled(BackgroundTasks::new().with_host_io(quic_only()))
}

/// Endpoints the host binds for a dynamic plugin's scope.
struct Dynamic {
    client: &'static Client,
    scope: u64,
}

#[async_trait]
impl Harness for Dynamic {
    type Endpoint = P2pEndpoint;

    async fn pair(&self) -> (P2pEndpoint, P2pEndpoint) {
        let route = || self.client.host_io(self.scope);
        (
            P2pEndpoint::new(route().quic_bind(&config()).await.unwrap()),
            P2pEndpoint::new(route().quic_bind(&config()).await.unwrap()),
        )
    }
}

fn host() -> &'static PlugRtHost {
    let host = PlugRtHost::new(
        switchy_async::runtime::Handle::current(),
        "test.plug-rt-quic-p2p",
    );
    host.assume_fingerprint_match(true);
    host.bind_scope(1, BackgroundTasks::new().with_host_io(quic_only()));
    host
}

fn dynamic() -> Dynamic {
    let host = host();
    let client = unsafe { Client::adopt(host.table()) }.expect("valid host table");
    Dynamic {
        client: Box::leak(Box::new(client)),
        scope: 1,
    }
}

macro_rules! conformance_tests {
    ($harness:ident: $($test:ident),* $(,)?) => {
        mod $harness {
            $(
                #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
                async fn $test() {
                    switchy_p2p::conformance::$test(&super::$harness()).await;
                }
            )*
        }
    };
}

macro_rules! all_conformance_tests {
    ($($harness:ident),*) => {
        $(
            conformance_tests!(
                $harness:
                connect_and_accept,
                wrong_protocol_is_refused,
                wrong_peer_id_is_refused,
                bidirectional_round_trip,
                large_transfer,
                many_concurrent_streams,
                reset_and_stop_codes,
                stopped_outlives_its_stream,
                close_reaches_the_peer,
                endpoint_close_ends_accept,
                routes_are_reported,
                datagrams,
                dial_and_accept_are_observable,
                refused_protocol_is_observable,
                close_is_observable,
                routes_are_observable,
                history_outlives_the_connection,
                subscribe_and_replay,
                abandoned_dial_and_accept_are_observable,
                refusal_reason_is_observable,
                dial_tags_are_observable,
            );
        )*
    };
}

all_conformance_tests!(bundled, dynamic);

/// The real `io_open` of the host behind [`older_host_io_open`].
static NEWER_IO_OPEN: OnceLock<
    unsafe extern "C" fn(
        *const c_void,
        u64,
        *const u8,
        usize,
        *mut u64,
        *mut RtIoError,
    ) -> RtStatus,
> = OnceLock::new();

/// A host from before the contract's host operations: it cannot parse
/// observer subscriptions or stream error queries.
unsafe extern "C" fn older_host_io_open(
    host: *const c_void,
    scope: u64,
    request: *const u8,
    length: usize,
    out: *mut u64,
    error: *mut RtIoError,
) -> RtStatus {
    let bytes = unsafe { std::slice::from_raw_parts(request, length) };
    let op = serde_json::from_slice::<serde_json::Value>(bytes)
        .ok()
        .and_then(|request| request["op"].as_str().map(ToOwned::to_owned));
    if matches!(
        op.as_deref(),
        Some("quic-observe-subscribe" | "quic-observe-next" | "quic-stream-error")
    ) {
        return RT_INVALID;
    }
    let newer = NEWER_IO_OPEN.get().expect("the newer io_open");
    unsafe { newer(host, scope, request, length, out, error) }
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_host_still_serves_the_contract_with_less() {
    let host = host();
    let mut older: PlugRtV1 = unsafe { std::ptr::read(host.table()) };
    let _ = NEWER_IO_OPEN.set(older.io_open);
    older.io_open = older_host_io_open;
    let older: &'static PlugRtV1 = Box::leak(Box::new(older));
    let client: &'static Client = Box::leak(Box::new(
        unsafe { Client::adopt(older) }.expect("valid host table"),
    ));
    let harness = Dynamic { client, scope: 1 };

    // Connections, streams and codes work as with a newer host.
    conformance::bidirectional_round_trip(&harness).await;
    let (a, b, dialed, accepted) = conformance::connected(&harness).await;

    // The history catches up on every `observer()` call, without a
    // subscription.
    let history = a.observer().history();
    assert!(
        history.iter().any(|observed| matches!(
            observed.event,
            EndpointEvent::DialSucceeded { connection, .. } if connection == dialed.stable_id()
        )),
        "{history:#?}"
    );
    assert!(!dialed.routes().is_empty(), "routes from the host's paths");
    assert!(!b.status().bound.is_empty(), "status from the host's info");

    // A reset reaches the reader as a reset, without its code's structure.
    let (mut send, _recv) = dialed.open_bi().await.unwrap();
    send.write_all(b"x").await.unwrap();
    let (_peer_send, mut peer_recv) = accepted.accept_bi().await.unwrap();
    let mut first = [0; 1];
    peer_recv.read_exact(&mut first).await.unwrap();
    send.reset(42).unwrap();
    let mut rest = Vec::new();
    let error = peer_recv.read_to_end(&mut rest).await.unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::ConnectionReset, "{error}");
    assert_eq!(StreamError::of(&error), None);

    dialed.close(0, b"done");
    a.close().await;
    b.close().await;
    assert!(a.is_closed());
    // An undeclared code QUIC cannot carry is refused before the host.
    let (_a, _b, dialed, _accepted) = conformance::connected(&harness).await;
    let (mut send, _) = dialed.open_bi().await.unwrap();
    assert_eq!(
        send.reset(u64::MAX).unwrap_err().kind(),
        std::io::ErrorKind::InvalidInput
    );
}
