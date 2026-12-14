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

use bmux_cli_args::Parser;
use bmux_remote_transport::relay::{self, RelayPolicy};
use bmux_share_relay::{Config, start};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use switchy_share_relay::PublicBase;
use switchy_share_relay::front::ClientAddr;

bmux_cli_args::args! {
struct Cli {
    /// The links' domain: a share is https://<slug>.<domain>/.
    domain: String [.long()],
    /// Where the public front listens.
    http: SocketAddr [.long().default_value("0.0.0.0:8080")],
    /// Where machines dial the relay (QUIC over UDP): an address, or a
    /// host name and port (on Fly, `fly-global-services:4433`).
    quic: String [.long().default_value("0.0.0.0:4433")],
    /// `host:port` machines dial (default: the domain and the QUIC port).
    advertise: Option<String> [.long()],
    /// The links' scheme: https, or http for a relay without TLS anywhere.
    public_scheme: String [.long().default_value("https")],
    /// The links' port (default: the scheme's).
    public_port: Option<u16> [.long()],
    /// Where the relay keeps its endpoint key.
    key_file: PathBuf [.long().default_value("bmux-share-relay.key")],
    /// A certificate chain (PEM) for *.<domain>: serve HTTPS directly.
    tls_cert: Option<PathBuf> [.long().requires("tls_key")],
    /// The certificate's private key (PEM).
    tls_key: Option<PathBuf> [.long().requires("tls_cert")],
    /// Where to report abuse, shown on the relay's pages.
    contact: Option<String> [.long()],
    /// A file of blocked machines' endpoint keys, one per line.
    blocked: Option<PathBuf> [.long()],
    /// Read each visitor's address from this request header, which a proxy
    /// in front sets (`Fly-Client-IP` behind Fly's `http` handler). Only for
    /// a relay every visitor reaches through that proxy, which must replace
    /// the header: otherwise visitors name their own address.
    client_ip_header: Option<String> [.long().conflicts_with("proxy_protocol")],
    /// Read each visitor's address from a PROXY protocol header a proxy in
    /// front sends first on every connection (Fly's `proxy_proto` handler).
    proxy_protocol: bool [.long()],
    /// iroh relays machines may reach the relay through when their UDP
    /// doesn't: `auto` (iroh's public relays, then bmux's), `n0` (iroh's
    /// public relays), `bmux`, `none`, or relay URLs.
    iroh_relays: Vec<String> [.long().value_delimiter(',').default_value("auto")],
}
}

impl Parser for Cli {
    fn command() -> bmux_cli_args::Command {
        <Self as bmux_cli_args::Args>::augment_args(
            bmux_cli_args::Command::new("bmux-share-relay")
                .version(env!("CARGO_PKG_VERSION"))
                .about("A relay for bmux share links"),
        )
    }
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
    // The QUIC stack logs through `tracing`, the relay through `log`.
    let _ = switchy_log::tracing_bridge::TracingBridge::init();
    let _ = switchy_log::log_bridge::LogBridge::init();
    let Some(quic) = std::net::ToSocketAddrs::to_socket_addrs(cli.quic.as_str())
        .ok()
        .and_then(|mut addrs| addrs.find(SocketAddr::is_ipv4))
    else {
        eprintln!("bmux-share-relay: --quic {} is not an address", cli.quic);
        return ExitCode::FAILURE;
    };
    let relays = match cli.iroh_relays.as_slice() {
        [only] if relay::named(only).is_some() => relay::named(only).unwrap_or_default(),
        urls => RelayPolicy::Custom {
            urls: urls.to_vec(),
            standby: Vec::new(),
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
        client_addr: match (cli.client_ip_header, cli.proxy_protocol) {
            (Some(name), _) => ClientAddr::Header(name),
            (None, true) => ClientAddr::ProxyProtocol,
            (None, false) => ClientAddr::Socket,
        },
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
