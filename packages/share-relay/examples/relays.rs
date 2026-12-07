//! Check a relay policy from this machine: bind two endpoints under it,
//! wait until one has a home relay, then dial it from the other knowing
//! only that relay (no direct address), so the connection starts on the
//! relay; report its paths for a few seconds, then exchange a message.
//!
//! ```text
//! cargo run -p bmux_share_relay --example relays -- bmux
//! cargo run -p bmux_share_relay --example relays -- auto
//! ```

use bmux_plugin_runtime::background::BackgroundTasks;
use bmux_plugin_runtime::rt::io::{HostIo, HostIoSet};
use bmux_plugin_runtime::rt::quic;
use bmux_remote_transport::relay::RelayPolicy;
use std::time::{Duration, Instant};
use switchy_async::io::AsyncWriteExt as _;

const ALPN: &[u8] = b"bmux/relay-check/1";

#[tokio::main]
async fn main() {
    let name = std::env::args().nth(1).unwrap_or_else(|| "auto".to_owned());
    let Some(policy) = RelayPolicy::named(&name) else {
        eprintln!("relay policy is auto, n0, bmux or disabled, not {name:?}");
        std::process::exit(2);
    };
    let scope = BackgroundTasks::new().with_host_io(HostIoSet::NONE.with(HostIo::Quic));
    let config = |alpns: Vec<Vec<u8>>| {
        let mut config = bmux_remote_transport::transport::config(
            &quic::SecretKey::generate(),
            &policy,
            None,
            &[],
        );
        config.alpns = alpns;
        config
    };
    let host_config = config(vec![ALPN.to_vec()]);
    let client_config = config(Vec::new());
    let started = Instant::now();
    let host = scope
        .scoped(quic::Endpoint::bind(&host_config))
        .await
        .unwrap();
    let client = scope
        .scoped(quic::Endpoint::bind(&client_config))
        .await
        .unwrap();
    if tokio::time::timeout(Duration::from_secs(20), scope.scoped(host.online()))
        .await
        .is_err()
    {
        eprintln!("no home relay after 20s: {:?}", host.relay_info());
        std::process::exit(1);
    }
    let info = host.relay_info();
    println!(
        "{name}: home relay {:?} after {:?}; latencies {:?}",
        info.home,
        started.elapsed(),
        info.latencies
    );
    let Some(relay) = info.home.first().map(|(url, _)| url.clone()) else {
        eprintln!("no home relay");
        std::process::exit(1);
    };
    let addr = quic::EndpointAddr::new(host.id()).with_relay_url(relay.parse().unwrap());
    let accepting = host.clone();
    let server = tokio::spawn(scope.scoped(async move {
        let incoming = accepting.accept().await.unwrap().unwrap();
        let connection = incoming.accept().await.unwrap();
        let (mut send, mut recv) = connection.accept_bi().await.unwrap();
        let asked = recv.read_to_end(64).await.unwrap();
        send.write_all(&asked).await.unwrap();
        send.finish().unwrap();
        connection.closed().await;
    }));
    let dialled = Instant::now();
    let connection = scope
        .scoped(client.connect(&addr, ALPN, quic::TransportLimits::default()))
        .await
        .unwrap();
    println!("connected through the relay in {:?}", dialled.elapsed());
    for _ in 0..6 {
        let paths: Vec<String> = connection
            .paths()
            .iter()
            .map(|path| {
                format!(
                    "{}{} {:?}",
                    if path.selected { "*" } else { "" },
                    path.remote,
                    path.rtt
                )
            })
            .collect();
        println!("  {:>5.1?}  {}", dialled.elapsed(), paths.join(", "));
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let (mut send, mut recv) = scope.scoped(connection.open_bi()).await.unwrap();
    scope.scoped(send.write_all(b"ping")).await.unwrap();
    send.finish().unwrap();
    let echoed = scope.scoped(recv.read_to_end(64)).await.unwrap();
    assert_eq!(echoed, b"ping");
    println!("echoed a message; done in {:?}", started.elapsed());
    connection.close(0, b"done");
    let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
}
