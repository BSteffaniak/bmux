#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! `bmux-ports`: apps reached by name instead of port, without bmux.
//!
//! The same gateway, discovery and certificates the bmux ports plugin uses,
//! as one small program for machines that don't run bmux:
//!
//! ```text
//! bmux-ports serve                      # the gateway, in the foreground
//! bmux-ports run --name api -- npm run dev
//! bmux-ports expose 3000 --name docs    # name a port by hand
//! bmux-ports list
//! bmux-ports trust                      # trust its HTTPS certificates
//! ```
//!
//! Without panes to watch, `serve` looks for apps when it needs them: when a
//! request names an app it doesn't know, or the index page is asked for, at
//! most once a second. It finds processes that ask for a name
//! (`BMUX_PORT_NAME`, which `run` sets) and the ports named with `expose`.
//! Apps on other machines need bmux and its paired hosts.
//!
//! One gateway serves a port: whichever of this program and a bmux server
//! binds it first. State (exposed names and the HTTPS CA) is kept in
//! `$BMUX_PORTS_STATE_DIR`, or `~/.local/state/bmux-ports` (on macOS,
//! `~/Library/Application Support/bmux-ports`).

mod apps;

use apps::Apps;
use bmux_cli_args::Parser;
use bmux_ports_gateway::{Router, serve_any};
use bmux_ports_model::exposed::{Entry, Store};
use bmux_ports_model::{Label, Route, Sharing, Transport};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

/// The gateway's port when none is given.
const DEFAULT_PORT: &str = "1355";

bmux_cli_args::args! {
struct Cli {
    command: Command [subcommand],
}
}

impl Parser for Cli {
    fn command() -> bmux_cli_args::Command {
        <Self as bmux_cli_args::Args>::augment_args(
            bmux_cli_args::Command::new("bmux-ports")
                .version(env!("CARGO_PKG_VERSION"))
                .about("Reach local apps by name instead of port"),
        )
    }
}

bmux_cli_args::subcommands! {
enum Command {
    /// Serve the gateway on loopback, in the foreground.
    Serve {
        port: u16 [.long().default_value(DEFAULT_PORT)],
        /// Serve plain HTTP only.
        no_https: bool [.long()],
    } [],
    /// Run a command with a free port in PORT, reachable by name while it runs.
    Run {
        /// The app's name (default: its working directory's name).
        name: Option<String> [.short().long()],
        /// The command and its arguments.
        command: Vec<String> [.required(true).trailing_var_arg(true).allow_hyphen_values(true)],
    } [],
    /// Name a port on this machine.
    Expose {
        port: u16 [],
        name: String [.short().long()],
    } [],
    /// Forget a name given with expose.
    Unexpose { name: String [] } [],
    /// List the apps reachable by name.
    List {
        /// The gateway's port, for the URLs.
        port: u16 [.long().default_value(DEFAULT_PORT)],
    } [],
    /// Trust the gateway's HTTPS certificates on this machine.
    Trust {
        /// Only print where the CA certificate is and how to trust it.
        print: bool [.long()],
    } [],
}
}

/// Where this program keeps its state.
fn state_dir() -> Result<PathBuf, String> {
    if let Some(dir) = std::env::var_os("BMUX_PORTS_STATE_DIR") {
        return Ok(PathBuf::from(dir));
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or("HOME is not set; set BMUX_PORTS_STATE_DIR")?;
    if cfg!(target_os = "macos") {
        return Ok(home.join("Library/Application Support/bmux-ports"));
    }
    Ok(std::env::var_os("XDG_STATE_HOME")
        .map_or_else(|| home.join(".local/state"), PathBuf::from)
        .join("bmux-ports"))
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("bmux-ports: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<ExitCode, String> {
    let state = state_dir()?;
    match cli.command {
        Command::Serve { port, no_https } => {
            let runtime = switchy_async::runtime::Builder::new()
                .build()
                .map_err(|error| error.to_string())?;
            runtime.block_on(serve(state, port, !no_https))?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Run { name, command } => {
            let code = bmux_ports_discovery::launch::exec(name.as_deref(), &command)
                .map_err(|error| format!("run {}: {error}", command[0]))?;
            Ok(ExitCode::from(u8::try_from(code).unwrap_or(1)))
        }
        Command::Expose { port, name } => {
            let name = Label::new(&name).map_err(|error| error.to_string())?;
            let store = Store::new(&state);
            let (mut entries, _) = store.load();
            if entries.iter().any(|entry| entry.name == name) {
                return Err(format!("{name} already names a port"));
            }
            entries.push(Entry {
                name: name.clone(),
                address: SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
                sharing: Sharing::Local,
                transport: Transport::Tcp,
            });
            store.save(&entries).map_err(|error| error.to_string())?;
            println!("{name} → 127.0.0.1:{port}");
            Ok(ExitCode::SUCCESS)
        }
        Command::Unexpose { name } => {
            let store = Store::new(&state);
            let (mut entries, _) = store.load();
            let before = entries.len();
            entries.retain(|entry| entry.name.as_str() != name);
            if entries.len() == before {
                return Err(format!("no port was named {name} with expose"));
            }
            store.save(&entries).map_err(|error| error.to_string())?;
            Ok(ExitCode::SUCCESS)
        }
        Command::List { port } => {
            let apps = Apps::new(&state).look();
            if apps.is_empty() {
                println!(
                    "no apps yet: `bmux-ports run -- <command>`, or `bmux-ports expose PORT --name NAME`"
                );
            }
            for app in apps {
                let url = Route {
                    app: app.name.clone(),
                    workspace: None,
                    host: None,
                }
                .url(false, port);
                println!("{:<20} {:<24} {url}", app.name.as_str(), app.address);
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Trust { print } => {
            let authority =
                bmux_ports_tls::Authority::load_or_create(&bmux_ports_tls::authority_dir(&state))
                    .map_err(|error| format!("the CA: {error}"))?;
            let certificate = authority.certificate_path();
            if print || !cfg!(target_os = "macos") {
                println!("{}", bmux_ports_tls::trust::instructions(&certificate));
                return Ok(ExitCode::SUCCESS);
            }
            let trusted =
                bmux_ports_tls::trust::install(&certificate).map_err(|error| error.to_string())?;
            Ok(if trusted {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
    }
}

/// Serve the gateway on `port` on loopback until the process ends.
async fn serve(state: PathBuf, port: u16, https: bool) -> Result<(), String> {
    let tls = if https {
        let authority =
            bmux_ports_tls::Authority::load_or_create(&bmux_ports_tls::authority_dir(&state))
                .map_err(|error| format!("the CA: {error}"))?;
        Some(
            Arc::new(authority)
                .server_config()
                .map_err(|error| error.to_string())?,
        )
    } else {
        None
    };
    let v4 =
        switchy_async::net::TcpListener::bind(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port))
            .await
            .map_err(|error| {
                format!(
                    "could not listen on 127.0.0.1:{port} ({error}); is a bmux server serving it?"
                )
            })?;
    let port = v4.local_addr().map_or(port, |address| address.port());
    let router: Arc<dyn Router> = Arc::new(Apps::new(&state));
    let admission = bmux_ports_gateway::Admission::default();
    eprintln!("bmux-ports: serving http://<app>.localhost:{port}/");
    if let Ok(v6) = switchy_async::net::TcpListener::bind(SocketAddr::new(
        IpAddr::V6(Ipv6Addr::LOCALHOST),
        port,
    ))
    .await
    {
        let (router, tls) = (Arc::clone(&router), tls.clone());
        switchy_async::task::spawn(accept(v6, router, port, tls, admission.clone()));
    }
    accept(v4, router, port, tls, admission).await;
    Ok(())
}

async fn accept(
    listener: switchy_async::net::TcpListener,
    router: Arc<dyn Router>,
    port: u16,
    tls: Option<Arc<bmux_ports_tls::rustls::ServerConfig>>,
    admission: bmux_ports_gateway::Admission,
) {
    loop {
        match listener.accept().await {
            Ok((stream, peer)) => {
                let Some(admitted) = admission.admit(peer.ip()) else {
                    continue;
                };
                let (router, tls) = (Arc::clone(&router), tls.clone());
                switchy_async::task::spawn(async move {
                    let _admitted = admitted;
                    let _ =
                        serve_any(stream, router.as_ref(), port, tls.as_ref(), Some(peer)).await;
                });
            }
            Err(_) => switchy_async::time::sleep(std::time::Duration::from_millis(100)).await,
        }
    }
}
