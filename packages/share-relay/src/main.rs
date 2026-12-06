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
    /// Where machines dial the relay (QUIC over UDP).
    #[arg(long, default_value = "0.0.0.0:4433")]
    quic: SocketAddr,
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
}

fn main() -> ExitCode {
    let cli = Cli::parse();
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
        quic: cli.quic,
        advertise: cli
            .advertise
            .unwrap_or_else(|| format!("{}:{}", cli.domain, cli.quic.port())),
        key_file: cli.key_file,
        tls: cli.tls_cert.zip(cli.tls_key),
        contact: cli.contact,
        blocked: cli.blocked,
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
