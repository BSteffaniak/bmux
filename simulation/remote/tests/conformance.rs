//! `switchy_p2p`'s conformance suite against bmux's QUIC layer (`rt::quic`), whose endpoints are
//! the simulated network's here.

use async_trait::async_trait;
use bmux_plugin_runtime::{
    background::BackgroundTasks,
    rt::{
        io::HostIo,
        quic::{Endpoint, EndpointConfig, RelayMode, SecretKey, p2p::P2pEndpoint},
    },
};
use switchy_p2p::{
    Connection as _, Endpoint as _,
    conformance::{self, Harness},
    simulator::{SimRelay, relay_url, simulate},
};

/// Linked for the simulations' `getrandom` backend.
use remote as _;

/// Endpoints on two machines, bound as `relay` says.
struct Machines {
    relay: RelayMode,
    tasks: BackgroundTasks,
}

impl Machines {
    fn new(relay: RelayMode) -> Self {
        Self {
            relay,
            tasks: BackgroundTasks::new().with_host_io([HostIo::Quic].iter().collect()),
        }
    }

    async fn bind(&self, machine: &str) -> P2pEndpoint {
        let config = EndpointConfig {
            relay: self.relay.clone(),
            ..EndpointConfig::new(SecretKey::generate())
        };
        let bind = self
            .tasks
            .scoped(async { Endpoint::bind(&config).await.expect("binds") });
        P2pEndpoint::new(switchy_network::in_node(machine, bind).await)
    }
}

#[async_trait]
impl Harness for Machines {
    type Endpoint = P2pEndpoint;

    async fn pair(&self) -> (P2pEndpoint, P2pEndpoint) {
        (self.bind("laptop").await, self.bind("desktop").await)
    }
}

macro_rules! conformance_tests {
    ($($test:ident),* $(,)?) => {$(
        #[test]
        fn $test() {
            simulate(1, || async {
                conformance::$test(&Machines::new(RelayMode::Disabled)).await;
            });
        }
    )*};
}

conformance_tests!(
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

#[test]
fn machines_that_cannot_reach_each_other_meet_at_a_custom_relay() {
    simulate(2, || async {
        let _relay = SimRelay::spawn("relay.example", None).expect("a relay");
        switchy_network::partition(["laptop"], ["desktop"]);
        let machines = Machines::new(RelayMode::Custom {
            urls: vec![relay_url("relay.example")],
        });
        let (_a, _b, dialed, _accepted) = conformance::connected(&machines).await;
        assert!(dialed.routes().iter().all(|route| route.kind.is_relayed()));
    });
}

#[test]
fn a_fallback_relay_serves_where_the_public_ones_do_not() {
    simulate(3, || async {
        let _relay = SimRelay::spawn("relay.example", None).expect("a relay");
        let machines = Machines::new(RelayMode::Fallback {
            urls: vec![relay_url("relay.example")],
        });
        let endpoint = machines.bind("laptop").await;
        endpoint.online().await;
        assert!(
            endpoint
                .addr()
                .relays()
                .any(|url| url == relay_url("relay.example")),
            "{:?}",
            endpoint.addr()
        );
    });
}
