//! Connecting links to hosts that refuse them.
use super::*;
use bmux_test_support::wait::HANG_GUARD;
use switchy_connect::policy::RoutePolicy;
use switchy_connect::pool::LinkPool;
use switchy_connect::{Connector, ConnectorConfig};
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
#[switchy_async::test(flavor = "multi_thread")]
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

/// What links log, pinned as bmux logged it before `switchy_connect` took
/// the logging over: each record as `LEVEL target: name=kind:value ...`,
/// the kinds telling numbers, booleans and text apart.
mod logged {
    use std::fmt::{self, Write as _};
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::{Duration, SystemTime};

    use switchy_connect::observe::{
        CriterionScore, DecisionOutcome, RouteDecision, ScoredRoute, SwitchReason,
        ThrottleEvidence, ThrottleSource,
    };
    use switchy_connect::{LinkEvent, LinkRoute};
    use switchy_log::field::{Field, Fields, Visit};
    use switchy_log::span::SpanData;
    use switchy_log::{Event, Interest, LevelFilter, Metadata, Subscriber};
    use switchy_p2p::{CloseReason, Details, RouteInfo, RouteKind};

    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<String>>>);

    struct Line(String);

    impl Line {
        fn push(&mut self, field: &Field, kind: &str, value: &dyn fmt::Display) {
            let _ = write!(self.0, " {field}={kind}:{value}");
        }
    }

    impl Visit for Line {
        fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
            self.push(field, "text", &format!("{value:?}"));
        }
        fn record_str(&mut self, field: &Field, value: &str) {
            self.push(field, "str", &value);
        }
        fn record_u64(&mut self, field: &Field, value: u64) {
            self.push(field, "u64", &value);
        }
        fn record_i64(&mut self, field: &Field, value: i64) {
            self.push(field, "i64", &value);
        }
        fn record_bool(&mut self, field: &Field, value: bool) {
            self.push(field, "bool", &value);
        }
    }

    /// Records at debug and above, as bmux's default verbose log keeps them.
    impl Subscriber for Capture {
        fn interest(&self, _: &Metadata<'_>) -> Interest {
            Interest::Sometimes
        }
        fn enabled(&self, metadata: &Metadata<'_>) -> bool {
            LevelFilter::DEBUG.admits(metadata.level())
        }
        fn max_level(&self) -> LevelFilter {
            LevelFilter::DEBUG
        }
        fn event(&self, event: &Event<'_>) {
            let metadata = event.metadata();
            let mut line = Line(format!("{} {}:", metadata.level(), metadata.target()));
            event.fields().record(&mut line);
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(line.0);
        }
        fn new_span(&self, _: &SpanData, _: &dyn Fields) {}
        fn record(&self, _: &SpanData, _: &dyn Fields) {}
    }

    fn route(id: u32, backend: &str, kind: RouteKind, remote: &str) -> LinkRoute {
        let info = RouteInfo {
            kind,
            remote: remote.to_owned(),
            rtt: Some(Duration::from_millis(30)),
            selected: true,
            stats: None,
            details: Details::new(),
        };
        LinkRoute {
            id,
            backend: backend.to_owned(),
            route: info.clone(),
            paths: vec![info],
            current: true,
            draining: false,
            throughput: Some(1_000),
            throttled: false,
        }
    }

    fn decision(outcome: DecisionOutcome) -> RouteDecision {
        let scored = |route: u32, backend: &str, total: f64| ScoredRoute {
            route,
            backend: backend.to_owned(),
            kind: RouteKind::Direct,
            rtt: None,
            throughput: None,
            throttled: false,
            total,
            breakdown: vec![CriterionScore {
                criterion: "prefer".to_owned(),
                weight: 1.0,
                score: 1.0,
            }],
        };
        RouteDecision {
            at: SystemTime::UNIX_EPOCH,
            candidates: vec![scored(2, "bmux", 5.5), scored(1, "n0\u{1b}[2J", 1.0 / 3.0)],
            current: Some(1),
            best: Some(2),
            chosen: Some(2),
            outcome,
        }
    }

    /// Every event a link records, once each.
    #[allow(clippy::too_many_lines)] // One entry per event.
    fn events() -> Vec<LinkEvent> {
        let relay = route(
            1,
            "n0",
            RouteKind::Relayed {
                relay: "https://n0.example/".to_owned(),
            },
            "https://n0.example/",
        );
        let peers = route(2, "evil\u{7}", RouteKind::Direct, "192.0.2.7:7443\n");
        vec![
            LinkEvent::Switched {
                from: None,
                to: relay.clone(),
                reason: SwitchReason::First,
            },
            LinkEvent::Switched {
                from: Some(relay.clone()),
                to: peers.clone(),
                reason: SwitchReason::Throttled,
            },
            LinkEvent::RouteDraining {
                route: relay.clone(),
            },
            LinkEvent::RouteAdded {
                route: peers,
                standby: true,
            },
            LinkEvent::RouteClosed {
                route: relay,
                reason: CloseReason::ApplicationClosed {
                    code: 7,
                    reason: b"done".to_vec(),
                },
            },
            LinkEvent::RouteRefused {
                backend: "bmux".to_owned(),
                route: 3,
                reason: "the link already has a live route on bmux".to_owned(),
            },
            LinkEvent::Throttled {
                route: 1,
                evidence: ThrottleEvidence {
                    source: ThrottleSource::Peer,
                    rates: vec![16_000, 16_100, 15_900],
                    rtt: Some(Duration::from_millis(400)),
                    min_rtt: Some(Duration::from_millis(2)),
                    hold: Duration::from_secs(60),
                    strikes: 2,
                },
            },
            LinkEvent::Unthrottled {
                route: 1,
                source: ThrottleSource::Local,
            },
            LinkEvent::Decided {
                decision: decision(DecisionOutcome::Settling {
                    remaining: Duration::from_millis(1_500),
                }),
            },
            LinkEvent::PeerDecided {
                decision: decision(DecisionOutcome::Switch {
                    reason: SwitchReason::Better,
                }),
            },
            LinkEvent::PeerDecided {
                decision: decision(DecisionOutcome::NotBetterEnough { improvement: 0.1 }),
            },
            LinkEvent::Reconnecting { attempt: 4 },
            LinkEvent::Closed {
                reason: CloseReason::TimedOut,
            },
        ]
    }

    /// The target bmux's link records have.
    const TARGET: &str = "bmux_remote_transport::transport::links";

    /// The records, captured from bmux's own logging of them before it
    /// moved to `switchy_connect` (routes added and decisions at debug;
    /// draining routes and redial rounds only at trace, which bmux did not
    /// log before).
    #[test]
    fn link_events_log_as_they_did() {
        let capture = Capture::default();
        let lines = capture.0.clone();
        switchy_log::with_default(capture, || {
            let log = super::link_log();
            for event in events() {
                log.event(7, &event);
            }
            // As `connections.link.events_missed` was logged when a reader
            // of a link's events fell behind.
            log.missed(7, 3);
        });
        let lines = lines.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let expected = [
            r"INFO {T}: message=text:connections.link.switched link=u64:7 from=text:none to=text:n0 relay https://n0.example/ reason=text:First",
            r"INFO {T}: message=text:connections.link.switched link=u64:7 from=text:n0 relay https://n0.example/ to=text:evil\u{7} direct 192.0.2.7:7443\n reason=text:Throttled",
            r"DEBUG {T}: message=text:connections.link.route_added link=u64:7 route=text:evil\u{7} direct 192.0.2.7:7443\n standby=bool:true",
            r"INFO {T}: message=text:connections.link.route_closed link=u64:7 route=text:n0 relay https://n0.example/ reason=text:closed by peer: 7 (done)",
            r"INFO {T}: message=text:connections.link.route_refused link=u64:7 backend=text:bmux reason=text:the link already has a live route on bmux",
            r"INFO {T}: message=text:connections.link.throttled link=u64:7 route=u64:1 evidence=text:ThrottleEvidence { source: Peer, rates: [16000, 16100, 15900], rtt: Some(400ms), min_rtt: Some(2ms), hold: 60s, strikes: 2 }",
            r"INFO {T}: message=text:connections.link.unthrottled link=u64:7 route=u64:1 source=text:Local",
            r"DEBUG {T}: message=text:connections.link.decided link=u64:7 outcome=text:Settling { remaining: 1.5s } chosen=text:Some(2) scores=text:bmux#2=5.500 n0\u{1b}[2J#1=0.333",
            r"INFO {T}: message=text:connections.link.peer_decided link=u64:7 outcome=text:Switch { reason: Better } from=text:Some(1) to=text:Some(2) scores=text:bmux#2=5.500 n0\u{1b}[2J#1=0.333",
            r"DEBUG {T}: message=text:connections.link.peer_decided link=u64:7 outcome=text:NotBetterEnough { improvement: 0.1 } chosen=text:Some(2) scores=text:bmux#2=5.500 n0\u{1b}[2J#1=0.333",
            r"INFO {T}: message=text:connections.link.closed link=u64:7 reason=text:timed out",
            r"DEBUG {T}: message=text:connections.link.events_missed link=u64:7 missed=u64:3",
        ]
        .map(|line| line.replace("{T}", TARGET));
        assert_eq!(lines, expected, "{lines:#?}");
    }
}
