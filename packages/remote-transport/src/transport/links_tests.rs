//! Connecting links to hosts that refuse them.
use super::*;
use bmux_test_support::wait::HANG_GUARD;
use switchy_p2p::{NO_APPLICATION_PROTOCOL, SecretKey};

/// A route to a host whose links are off: it refuses the protocol at once.
struct Refusing;

/// A route through a home the host is not on: its dial never ends.
struct Silent;

#[async_trait]
impl Backend for Refusing {
    fn name(&self) -> &'static str {
        "n0"
    }

    fn can_reach(&self, _addr: &PeerAddr) -> bool {
        true
    }

    fn local_hints(&self) -> Vec<AddrHint> {
        Vec::new()
    }

    async fn dial(
        &self,
        _addr: &PeerAddr,
        _protocol: &[u8],
        _limits: &TransportLimits,
        _context: &DialContext,
    ) -> std::result::Result<Channel, ConnectError> {
        Err(ConnectError::handshake(
            "peer refused every protocol",
            Some(CloseReason::ConnectionClosed {
                code: NO_APPLICATION_PROTOCOL,
                reason: Vec::new(),
            }),
        ))
    }

    async fn accept(&self) -> Option<Channel> {
        None
    }

    fn set_protocols(&self, _protocols: &[Vec<u8>]) -> io::Result<()> {
        Ok(())
    }

    async fn close(&self) {}
}

#[async_trait]
impl Backend for Silent {
    fn name(&self) -> &'static str {
        "bmux"
    }

    fn can_reach(&self, _addr: &PeerAddr) -> bool {
        true
    }

    fn local_hints(&self) -> Vec<AddrHint> {
        Vec::new()
    }

    async fn dial(
        &self,
        _addr: &PeerAddr,
        _protocol: &[u8],
        _limits: &TransportLimits,
        _context: &DialContext,
    ) -> std::result::Result<Channel, ConnectError> {
        std::future::pending().await
    }

    async fn accept(&self) -> Option<Channel> {
        None
    }

    fn set_protocols(&self, _protocols: &[Vec<u8>]) -> io::Result<()> {
        Ok(())
    }

    async fn close(&self) {}
}

fn two_homes() -> Connector {
    Connector::new(
        ConnectorConfig {
            secret: SecretKey::from_bytes(&[1; 32]),
            protocols: Vec::new(),
            policy: RoutePolicy::default(),
        },
        vec![
            Arc::new(Refusing) as Arc<dyn Backend>,
            Arc::new(Silent) as Arc<dyn Backend>,
        ],
    )
}

/// With two homes, where only the primary reaches a host whose links are
/// off, the refusal ends the dial at once (the other home's dial would run
/// until its handshake gives up) and reads as [`unsupported`], then again
/// without a dial while the pool remembers it.
#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_on_one_route_ends_the_connect() {
    let connector = two_homes();
    let addr = PeerAddr::new(SecretKey::from_bytes(&[2; 32]).public());
    let limits = TransportLimits::default();

    // What the connector does alone: it waits for the silent route.
    assert!(
        rt::time::timeout(
            Duration::from_millis(200),
            connector.connect_with(&addr, SESSION_V2_ALPN, &limits),
        )
        .await
        .is_err(),
        "connect_with waits for every route"
    );

    let pool = LinkPool::new(connector).with_unsupported_memory(LINKLESS_RECHECK);
    let dial = Dial::new(addr.clone(), SESSION_V2_ALPN);
    let error = rt::time::timeout(HANG_GUARD, pool.link(addr.id, dial.clone()))
        .await
        .expect("the refusal ends the dial")
        .expect_err("the host refuses links");
    assert!(
        matches!(&error, PoolError::Unsupported(Some(error)) if error.is_no_application_protocol()),
        "{error:?}"
    );
    let error = bmux_error::Error::new(error).context("could not reach the host");
    assert!(unsupported(&error));
    let remembered = pool.link(addr.id, dial).await.expect_err("remembered");
    assert_eq!(remembered, PoolError::Unsupported(None));
    assert!(unsupported(&bmux_error::Error::new(remembered)));
    pool.close(0, b"done").await;
}

/// bmux's stream kinds at their limits fit the stream credit each route of
/// a host's link has, with the streams the link needs itself to spare; the
/// configuration names them by their wire ids under the `BRS1` tag.
#[test]
fn the_stream_limits_fit_a_routes_credit() {
    let config = resume_config();
    config.fits(ROUTE_STREAM_CREDIT).unwrap();
    assert_eq!(config.tag, *b"BRS1");
    assert_eq!(config.default_kind, StreamKind::Session.id());
    for kind in [StreamKind::Session, StreamKind::Forward] {
        let configured = config.kind(kind.id()).expect("configured");
        assert_eq!(configured.name, kind.name());
        assert_eq!(StreamKind::from_id(kind.id()), Some(kind));
    }
    assert_eq!(
        config.kind(StreamKind::Forward.id()).unwrap().window,
        FORWARD_WINDOW
    );
}
