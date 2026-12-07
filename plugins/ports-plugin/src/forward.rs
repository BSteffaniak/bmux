//! `bmux ports forward NAME[.WORKSPACE][.HOST] [--listen PORT]`: any TCP
//! protocol to an app by name, not only HTTP. Names resolve as the gateway
//! resolves them (see [`crate::gateway`]).
//!
//! The command listens on a loopback port of the machine running it and
//! relays each connection, byte for byte, to the app: one on this machine
//! (`db`), or one on a saved host (`db.desk`) through the connections
//! plugin's tunnels, where the host checks this device's role as it does for
//! the gateway. So `bmux ports forward db.desk --listen 5432` then
//! `psql -h 127.0.0.1` reaches Postgres on `desk`. It runs until
//! interrupted.
use crate::declaration::provides::ports_state;
use crate::declaration::requires::forward_tunnels;
use bmux_plugin_sdk::PluginHostServices;
use bmux_plugin_sdk::author::{self, Call};
use bmux_plugin_sdk::prelude::NativeCommandContext;
use bmux_plugin_sdk::rt;
use bmux_ports_gateway::Upstream;
use bmux_ports_model::{AppName, Pick, Route, pick};
use std::net::{Ipv4Addr, SocketAddr};
use switchy_async::io::AsyncWriteExt as _;

fn failed(what: &str, error: impl std::fmt::Display) -> author::Error {
    author::Error::failed(format!("{what}: {error}"))
}

/// The route a target names: `db`, `db.desk`, or either as a full
/// `.localhost` name.
pub fn target(text: &str) -> Option<Route> {
    let name = text.trim_end_matches('.');
    if name.to_ascii_lowercase().ends_with(".localhost") {
        Route::parse(name)
    } else {
        Route::parse(&format!("{name}.localhost"))
    }
}

/// `NAME[.WORKSPACE][.HOST]` and the port to listen on (`--listen`, default any).
fn arguments(arguments: &[String]) -> Result<(Route, u16), String> {
    let mut route = None;
    let mut listen = 0;
    let mut iter = arguments.iter();
    while let Some(argument) = iter.next() {
        if let Some(value) = argument.strip_prefix("--listen=") {
            listen = value
                .parse()
                .map_err(|_| format!("--listen {value:?} is not a port"))?;
        } else if argument == "--listen" || argument == "-l" {
            let value = iter.next().ok_or("--listen needs a port")?;
            listen = value
                .parse()
                .map_err(|_| format!("--listen {value:?} is not a port"))?;
        } else if !argument.starts_with('-') && route.is_none() {
            route =
                Some(target(argument).ok_or_else(|| format!("{argument:?} is not an app name"))?);
        }
    }
    Ok((
        route.ok_or("give an app's name, as in `bmux ports forward db.desk`")?,
        listen,
    ))
}

/// The address of the app `name` here: its full name, or a short name only
/// one app has.
async fn local(host: &PluginHostServices, name: &AppName) -> Result<Upstream, String> {
    let endpoints = ports_state::v1::Client::remote(host.clone())
        .list_endpoints()
        .await
        .map_err(|error| error.to_string())?;
    let address = match pick(
        endpoints.iter().filter_map(|endpoint| {
            Some((
                endpoint.name.parse::<AppName>().ok()?,
                endpoint.address.as_str(),
            ))
        }),
        name,
    ) {
        Pick::One(address) => address,
        Pick::None => return Err(format!("no app is named {name}")),
        Pick::Several(names) => return Err(several(name, &names)),
    };
    let address: SocketAddr = address
        .parse()
        .map_err(|_| "the app's address is invalid".to_owned())?;
    let address = if address.ip().is_unspecified() {
        SocketAddr::new(Ipv4Addr::LOCALHOST.into(), address.port())
    } else {
        address
    };
    let stream = rt::net::TcpStream::connect(address)
        .await
        .map_err(|error| error.to_string())?;
    Ok(Box::new(stream) as Upstream)
}

/// Why a short name several workspaces have reaches none of their apps.
pub fn several(name: &AppName, names: &[AppName]) -> String {
    let names: Vec<String> = names.iter().map(ToString::to_string).collect();
    format!(
        "several workspaces have an app named {name}; give one of {}",
        names.join(", ")
    )
}

/// A stream to the app `route` names.
async fn open(host: &PluginHostServices, route: &Route) -> Result<Upstream, String> {
    use forward_tunnels::TunnelError;
    let Some(saved) = &route.host else {
        return local(host, &route.name()).await;
    };
    let name = route.name();
    let tunnel = match forward_tunnels::v1::Client::remote(host.clone())
        .open(saved.to_string(), name.to_string())
        .await
        .map_err(|error| format!("remote access is unavailable ({error})"))?
    {
        Ok(tunnel) => tunnel,
        // `db.<label>`, with no saved host `<label>`: the app in workspace
        // `<label>` here.
        Err(TunnelError::HostNotFound) => {
            return match route.as_workspace() {
                Some(here) => local(host, &here.name())
                    .await
                    .map_err(|error| format!("no saved host is named {saved}, and {error}")),
                None => Err(format!("no saved host is named {saved}")),
            };
        }
        Err(TunnelError::ThisMachine) => return local(host, &name).await,
        Err(TunnelError::NotFound) => {
            return Err(format!("{saved} has no app named {name}"));
        }
        Err(TunnelError::Forbidden) => {
            return Err(format!("{saved} doesn't share {name} with this device"));
        }
        Err(TunnelError::Unreachable { reason } | TunnelError::Unavailable { reason }) => {
            return Err(reason);
        }
    };
    crate::gateway::connect_tunnel(&tunnel)
        .await
        .map_err(|error| error.to_string())
}

/// Copy both ways until both directions end, finishing each side's writing
/// when its input ends.
async fn relay(client: rt::net::TcpStream, upstream: Upstream) {
    let (mut client_read, mut client_write) = switchy_async::io::split(client);
    let (mut upstream_read, mut upstream_write) = switchy_async::io::split(upstream);
    let forward = async {
        let _ = switchy_async::io::copy(&mut client_read, &mut upstream_write).await;
        let _ = upstream_write.shutdown().await;
    };
    let backward = async {
        let _ = switchy_async::io::copy(&mut upstream_read, &mut client_write).await;
        let _ = client_write.shutdown().await;
    };
    switchy_async::join!(forward, backward);
}

pub async fn forward(cx: &Call, context: &NativeCommandContext) -> author::Result<i32> {
    let (route, listen) =
        arguments(&context.arguments).map_err(|error| failed("ports forward", error))?;
    let host = cx.require_host("ports forward")?.clone();
    let listener = rt::net::TcpListener::bind(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), listen))
        .await
        .map_err(|error| failed(&format!("listen on 127.0.0.1:{listen}"), error))?;
    let address = listener
        .local_addr()
        .map_err(|error| failed("listen", error))?;
    println!("{} → {address} (Ctrl-C to stop)", route.host_name());
    loop {
        let (client, _) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(error) => {
                eprintln!("accept: {error}");
                rt::time::sleep(std::time::Duration::from_millis(100)).await;
                continue;
            }
        };
        let (host, route) = (host.clone(), route.clone());
        drop(rt::spawn_named("ports-forward-connection", async move {
            match open(&host, &route).await {
                Ok(upstream) => relay(client, upstream).await,
                Err(error) => eprintln!("{}: {error}", route.host_name()),
            }
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(words: &[&str]) -> Vec<String> {
        words.iter().map(|&word| word.to_owned()).collect()
    }

    #[test]
    fn targets_name_apps_here_or_on_saved_hosts() {
        assert_eq!(target("db").unwrap().host_name(), "db.localhost");
        assert_eq!(target("db.desk").unwrap().host_name(), "db.desk.localhost");
        assert_eq!(
            target("db.desk.localhost").unwrap().host_name(),
            "db.desk.localhost"
        );
        assert_eq!(
            target("db.work.desk").unwrap().host_name(),
            "db.work.desk.localhost"
        );
        assert!(target("a.b.c.d").is_none());
        let (route, port) = arguments(&strings(&["db.desk", "--listen", "5432"])).unwrap();
        assert_eq!(
            (route.host_name().as_str(), port),
            ("db.desk.localhost", 5432)
        );
        assert_eq!(arguments(&strings(&["--listen=1", "db"])).unwrap().1, 1);
        assert!(arguments(&strings(&["--listen", "x", "db"])).is_err());
        assert!(arguments(&strings(&[])).is_err());
    }
}
