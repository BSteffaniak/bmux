#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! `bmux-share-relay`: run a relay for bmux share links.
//!
//! ```text
//! bmux-share-relay --domain share.example.com \
//!     --tls-cert wildcard.pem --tls-key wildcard-key.pem --http 0.0.0.0:443
//! ```
//!
//! It prints its address; machines that share through it set it in their
//! ports settings (`[plugins.settings."bmux.ports".share] relay = "..."`).
//! Point `*.<domain>` (DNS) at the relay, and open the QUIC port (UDP) and
//! the HTTP(S) port (TCP).

use bmux_remote_transport::relay::RelayPolicy;
use bmux_remote_transport::transport::share::PublicBase;
use bmux_share_relay::{Config, start};
use clap::Parser;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser)]
#[command(
    name = "bmux-share-relay",
    version,
    about = "A relay for bmux share links"
)]
struct Cli {
    /// The links' domain: a share is https://<slug>.<domain>/.
    #[arg(long)]
    domain: String,
    /// Where the public front listens.
    #[arg(long, default_value = "0.0.0.0:8080")]
    http: SocketAddr,
    /// Where machines dial the relay (QUIC over UDP): an address, or a
    /// host name and port (on Fly, `fly-global-services:4433`).
    #[arg(long, default_value = "0.0.0.0:4433")]
    quic: String,
    /// `host:port` machines dial (default: the domain and the QUIC port).
    #[arg(long)]
    advertise: Option<String>,
    /// The links' scheme: https, or http for a relay without TLS anywhere.
    #[arg(long, default_value = "https")]
    public_scheme: String,
    /// The links' port (default: the scheme's).
    #[arg(long)]
    public_port: Option<u16>,
    /// Where the relay keeps its endpoint key.
    #[arg(long, default_value = "bmux-share-relay.key")]
    key_file: PathBuf,
    /// A certificate chain (PEM) for *.<domain>: serve HTTPS directly.
    #[arg(long, requires = "tls_key")]
    tls_cert: Option<PathBuf>,
    /// The certificate's private key (PEM).
    #[arg(long, requires = "tls_cert")]
    tls_key: Option<PathBuf>,
    /// Where to report abuse, shown on the relay's pages.
    #[arg(long)]
    contact: Option<String>,
    /// A file of blocked machines' endpoint keys, one per line.
    #[arg(long)]
    blocked: Option<PathBuf>,
    /// iroh relays machines may reach the relay through when their UDP
    /// doesn't: `auto` (iroh's public relays, then bmux's), `n0` (iroh's
    /// public relays), `bmux`, `none`, or relay URLs.
    #[arg(long, value_delimiter = ',', default_value = "auto")]
    iroh_relays: Vec<String>,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    // Logs to stderr (Fly collects them), `RUST_LOG` choosing how much.
    let filter = std::env::var("RUST_LOG").unwrap_or_else(|_| "info".to_owned());
    let _ = switchy_log::set_global_default(switchy_log::registry::Registry::new(
        switchy_log::filter::Filter::new(&filter),
        vec![Box::new(switchy_log::fmt::FmtLayer::new(
            switchy_log::fmt::Stderr,
        ))],
    ));
    // The QUIC stack logs through `tracing`.
    let _ = switchy_log::tracing_bridge::TracingBridge::init();
    let Some(quic) = std::net::ToSocketAddrs::to_socket_addrs(cli.quic.as_str())
        .ok()
        .and_then(|mut addrs| addrs.find(SocketAddr::is_ipv4))
    else {
        eprintln!("bmux-share-relay: --quic {} is not an address", cli.quic);
        return ExitCode::FAILURE;
    };
    let relays = match cli.iroh_relays.as_slice() {
        [only] if RelayPolicy::named(only).is_some() => {
            RelayPolicy::named(only).unwrap_or_default()
        }
        urls => RelayPolicy::Custom {
            urls: urls.to_vec(),
        },
    };
    let default_port = if cli.public_scheme == "https" {
        443
    } else {
        80
    };
    let config = Config {
        public: PublicBase {
            scheme: cli.public_scheme.clone(),
            domain: cli.domain.to_ascii_lowercase(),
            port: cli.public_port.unwrap_or(default_port),
        },
        http: cli.http,
        quic,
        advertise: cli
            .advertise
            .unwrap_or_else(|| format!("{}:{}", cli.domain, quic.port())),
        key_file: cli.key_file,
        tls: cli.tls_cert.zip(cli.tls_key),
        contact: cli.contact,
        blocked: cli.blocked,
        relays,
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("bmux-share-relay: {error}");
            return ExitCode::FAILURE;
        }
    };
    runtime.block_on(async {
        match start(&config).await {
            Ok(running) => {
                println!(
                    "relay address (set it as the ports share relay): {}",
                    running.address
                );
                println!("links: {}", config.public.url("<slug>"));
                let _ = tokio::signal::ctrl_c().await;
                running.stop().await;
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("bmux-share-relay: {error:#}");
                ExitCode::FAILURE
            }
        }
    })
}
