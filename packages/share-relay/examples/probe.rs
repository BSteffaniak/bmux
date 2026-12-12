//! Probe a share relay from this machine: dial it, publish a share of a tiny
//! HTTP app, and serve it until interrupted.
//!
//! ```text
//! cargo run -p bmux_share_relay --example probe -- <relay-address>
//! ```

use bmux_plugin_runtime::background::BackgroundTasks;
use bmux_plugin_runtime::rt::io::{HostIo, HostIoSet};
use bmux_plugin_runtime::rt::quic;
use bmux_remote_transport::transport::forward::{Refusal, Resolve, Target};
use bmux_remote_transport::transport::share::{HostSession, RelayAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

#[tokio::main]
async fn main() {
    let relay: RelayAddr = std::env::args()
        .nth(1)
        .expect("relay address")
        .parse()
        .unwrap();
    let app = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = app.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = app.accept().await {
            tokio::spawn(async move {
                let mut buffer = [0; 4096];
                let read = socket.read(&mut buffer).await.unwrap_or(0);
                println!("app got:\n{}", String::from_utf8_lossy(&buffer[..read]));
                let body = "hello from the share probe";
                let _ = socket
                    .write_all(
                        format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
                            .as_bytes(),
                    )
                    .await;
            });
        }
    });
    let scope = BackgroundTasks::new()
        .with_host_io(HostIoSet::NONE.with(HostIo::Quic).with(HostIo::TcpConnect));
    let started = Instant::now();
    let endpoint = scope
        .scoped(quic::Endpoint::bind(
            &bmux_remote_transport::transport::config(
                &quic::SecretKey::generate(),
                &bmux_remote_transport::relay::RelayPolicy::N0,
                None,
                &[],
            ),
        ))
        .await
        .unwrap();
    println!(
        "bound {:?} in {:?}",
        endpoint.bound_sockets(),
        started.elapsed()
    );
    let session = Arc::new(
        scope
            .scoped(HostSession::connect(
                &endpoint,
                &relay,
                Duration::from_secs(20),
            ))
            .await
            .unwrap(),
    );
    println!("connected in {:?}", started.elapsed());
    let (slug, url) = scope
        .scoped(session.publish("probe", &[1; 16]))
        .await
        .unwrap()
        .unwrap();
    println!("published {url} in {:?}", started.elapsed());
    let resolve: Resolve = Arc::new(move |asked: String| {
        let slug = slug.clone();
        Box::pin(async move {
            println!("relay asked for {asked}");
            if asked == slug {
                Ok(Target::Tcp(target))
            } else {
                Err(Refusal::NotFound)
            }
        })
    });
    let forwards = bmux_remote_transport::transport::forward::forwarding(8);
    scope.scoped(session.serve(resolve, &forwards)).await;
    println!("connection closed after {:?}", started.elapsed());
}
