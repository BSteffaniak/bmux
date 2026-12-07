//! `bmux ports forward NAME[.WORKSPACE][.HOST] [--listen PORT] [--udp]`:
//! any TCP protocol to an app by name, not only HTTP, or with `--udp` a UDP
//! app named with `expose --udp`. Names resolve as the gateway resolves
//! them (see [`crate::gateway`]).
//!
//! The command listens on a loopback port of the machine running it and
//! relays each connection, byte for byte, to the app: one on this machine
//! (`db`), or one on a saved host (`db.desk`) through the connections
//! plugin's tunnels, where the host checks this device's role as it does for
//! the gateway. So `bmux ports forward db.desk --listen 5432` then
//! `psql -h 127.0.0.1` reaches Postgres on `desk`. It runs until
//! interrupted.
//!
//! With `--udp` it relays datagrams instead: each local sender (a source
//! address) gets its own way to the app, a socket of its own here or a
//! tunnel stream to the host, so the app's replies return to that sender.
//! A sender quiet for [`UDP_IDLE`] is forgotten.
use crate::declaration::provides::ports_state;
use crate::declaration::requires::forward_tunnels;
use bmux_plugin_sdk::PluginHostServices;
use bmux_plugin_sdk::author::{self, Call};
use bmux_plugin_sdk::prelude::NativeCommandContext;
use bmux_plugin_sdk::rt;
use bmux_ports_gateway::Upstream;
use bmux_ports_model::{AppName, Pick, Route, pick};
use bmux_ports_plugin_api::ports_types::Transport;
use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use switchy_async::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// How long a UDP sender may stay quiet before its way to the app closes.
const UDP_IDLE: Duration = Duration::from_secs(120);
/// Datagrams waiting for one sender's way to the app; more are dropped.
const UDP_QUEUE: usize = 256;
/// The largest datagram relayed.
const MAX_DATAGRAM: usize = u16::MAX as usize;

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

/// What `ports forward` was asked for.
#[derive(Debug)]
struct Options {
    route: Route,
    /// The port to listen on (`--listen`, default any).
    listen: u16,
    /// Relay datagrams to a UDP app (`--udp`).
    udp: bool,
}

/// `NAME[.WORKSPACE][.HOST]`, `--listen PORT` and `--udp`.
fn arguments(arguments: &[String]) -> Result<Options, String> {
    let mut route = None;
    let mut listen = 0;
    let mut udp = false;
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
        } else if argument == "--udp" {
            udp = true;
        } else if !argument.starts_with('-') && route.is_none() {
            route =
                Some(target(argument).ok_or_else(|| format!("{argument:?} is not an app name"))?);
        }
    }
    Ok(Options {
        route: route.ok_or("give an app's name, as in `bmux ports forward db.desk`")?,
        listen,
        udp,
    })
}

/// Why the transport asked for isn't the app's.
fn mismatch(name: &str, udp_app: bool) -> String {
    if udp_app {
        format!("{name} is a UDP app; forward it with --udp")
    } else {
        format!("{name} is a TCP app; forward it without --udp")
    }
}

/// The address of the app `name` here (its full name, or a short name only
/// one app has), if it uses `transport`.
async fn local_address(
    host: &PluginHostServices,
    name: &AppName,
    transport: Transport,
) -> Result<SocketAddr, String> {
    let endpoints = ports_state::v1::Client::remote(host.clone())
        .list_endpoints()
        .await
        .map_err(|error| error.to_string())?;
    let (address, found) = match pick(
        endpoints.iter().filter_map(|endpoint| {
            Some((
                endpoint.name.parse::<AppName>().ok()?,
                (endpoint.address.as_str(), endpoint.transport),
            ))
        }),
        name,
    ) {
        Pick::One(found) => found,
        Pick::None => return Err(format!("no app is named {name}")),
        Pick::Several(names) => return Err(several(name, &names)),
    };
    if found != transport {
        return Err(mismatch(&name.to_string(), found == Transport::Udp));
    }
    let address: SocketAddr = address
        .parse()
        .map_err(|_| "the app's address is invalid".to_owned())?;
    Ok(if address.ip().is_unspecified() {
        SocketAddr::new(Ipv4Addr::LOCALHOST.into(), address.port())
    } else {
        address
    })
}

/// Why a short name several workspaces have reaches none of their apps.
pub fn several(name: &AppName, names: &[AppName]) -> String {
    let names: Vec<String> = names.iter().map(ToString::to_string).collect();
    format!(
        "several workspaces have an app named {name}; give one of {}",
        names.join(", ")
    )
}

/// Where the app a route names is.
enum Reached {
    /// On this machine, by this name.
    Here(AppName),
    /// On a saved host, through this tunnel.
    Tunnel(forward_tunnels::Tunnel),
}

/// Find the app `route` names: here, or through a tunnel to its host.
async fn reach(host: &PluginHostServices, route: &Route) -> Result<Reached, String> {
    use forward_tunnels::TunnelError;
    let Some(saved) = &route.host else {
        return Ok(Reached::Here(route.name()));
    };
    let name = route.name();
    match forward_tunnels::v1::Client::remote(host.clone())
        .open(saved.to_string(), name.to_string())
        .await
        .map_err(|error| format!("remote access is unavailable ({error})"))?
    {
        Ok(tunnel) => Ok(Reached::Tunnel(tunnel)),
        // `db.<label>`, with no saved host `<label>`: the app in workspace
        // `<label>` here.
        Err(TunnelError::HostNotFound) => route.as_workspace().map_or_else(
            || Err(format!("no saved host is named {saved}")),
            |here| Ok(Reached::Here(here.name())),
        ),
        Err(TunnelError::ThisMachine) => Ok(Reached::Here(name)),
        Err(TunnelError::NotFound) => Err(format!("{saved} has no app named {name}")),
        Err(TunnelError::Forbidden) => {
            Err(format!("{saved} doesn't share {name} with this device"))
        }
        Err(TunnelError::Unreachable { reason } | TunnelError::Unavailable { reason }) => {
            Err(reason)
        }
    }
}

/// A stream to the TCP app `route` names.
async fn open(host: &PluginHostServices, route: &Route) -> Result<Upstream, String> {
    match reach(host, route).await? {
        Reached::Here(name) => {
            let address = local_address(host, &name, Transport::Tcp).await?;
            let stream = rt::net::TcpStream::connect(address)
                .await
                .map_err(|error| error.to_string())?;
            Ok(Box::new(stream) as Upstream)
        }
        Reached::Tunnel(tunnel) if tunnel.datagrams => Err(mismatch(&route.host_name(), true)),
        Reached::Tunnel(tunnel) => crate::gateway::connect_tunnel(&tunnel)
            .await
            .map_err(|error| error.to_string()),
    }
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
    let options = arguments(&context.arguments).map_err(|error| failed("ports forward", error))?;
    let host = cx.require_host("ports forward")?.clone();
    let listen = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), options.listen);
    if options.udp {
        return forward_datagrams(host, options.route, listen).await;
    }
    let route = options.route;
    let listener = rt::net::TcpListener::bind(listen)
        .await
        .map_err(|error| failed(&format!("listen on {listen}"), error))?;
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

// ---- UDP --------------------------------------------------------------------

/// One local sender's way to a UDP app.
enum Datagrams {
    /// A socket of its own, connected to the app here.
    Socket(rt::net::UdpSocket),
    /// A tunnel stream to the host carrying framed datagrams.
    Tunnel(Upstream),
}

/// One datagram as a tunnel carries it: its length (u16 BE), then it.
fn frame(payload: &[u8]) -> Option<Vec<u8>> {
    let length = u16::try_from(payload.len()).ok()?;
    let mut frame = Vec::with_capacity(2 + payload.len());
    frame.extend_from_slice(&length.to_be_bytes());
    frame.extend_from_slice(payload);
    Some(frame)
}

/// Read one framed datagram; `None` at the end of the stream.
async fn read_frame<R: switchy_async::io::AsyncRead + Unpin>(
    reader: &mut R,
) -> std::io::Result<Option<Vec<u8>>> {
    let mut length = [0; 2];
    match reader.read_exact(&mut length).await {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let mut payload = vec![0; usize::from(u16::from_be_bytes(length))];
    reader.read_exact(&mut payload).await?;
    Ok(Some(payload))
}

/// A way to the UDP app `route` names.
async fn open_datagrams(host: &PluginHostServices, route: &Route) -> Result<Datagrams, String> {
    match reach(host, route).await? {
        Reached::Here(name) => {
            let address = local_address(host, &name, Transport::Udp).await?;
            rt::net::UdpSocket::connect(address)
                .await
                .map(Datagrams::Socket)
                .map_err(|error| error.to_string())
        }
        Reached::Tunnel(tunnel) if !tunnel.datagrams => Err(mismatch(&route.host_name(), false)),
        Reached::Tunnel(tunnel) => crate::gateway::connect_tunnel(&tunnel)
            .await
            .map(Datagrams::Tunnel)
            .map_err(|error| error.to_string()),
    }
}

type Senders = Arc<Mutex<HashMap<SocketAddr, switchy_async::sync::mpsc::BoundedSender<Vec<u8>>>>>;

/// Relay datagrams between local senders and the UDP app `route` names.
async fn forward_datagrams(
    host: PluginHostServices,
    route: Route,
    listen: SocketAddr,
) -> author::Result<i32> {
    let socket = Arc::new(
        rt::net::UdpSocket::bind(listen)
            .await
            .map_err(|error| failed(&format!("listen on udp {listen}"), error))?,
    );
    let address = socket
        .local_addr()
        .map_err(|error| failed("listen", error))?;
    println!("{} → udp {address} (Ctrl-C to stop)", route.host_name());
    let senders: Senders = Arc::default();
    let mut buffer = vec![0; MAX_DATAGRAM];
    loop {
        let (length, peer) = match socket.recv_from(&mut buffer).await {
            Ok(received) => received,
            // A sender that went away (an ICMP error for an earlier reply).
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::ConnectionReset
                ) =>
            {
                continue;
            }
            Err(error) => {
                eprintln!("receive: {error}");
                rt::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let datagram = buffer[..length].to_vec();
        let mut known = senders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(sender) = known.get(&peer) {
            // A full queue drops the datagram, as a busy network would.
            if sender.try_send(datagram).is_ok() {
                continue;
            }
            if !sender.is_closed() {
                continue;
            }
            known.remove(&peer);
            continue;
        }
        let (sender, queue) = switchy_async::sync::mpsc::channel(UDP_QUEUE);
        let _ = sender.try_send(datagram);
        known.insert(peer, sender);
        drop(known);
        let (host, route, socket, senders) = (
            host.clone(),
            route.clone(),
            Arc::clone(&socket),
            Arc::clone(&senders),
        );
        drop(rt::spawn_named("ports-forward-udp-sender", async move {
            match open_datagrams(&host, &route).await {
                Ok(datagrams) => exchange(datagrams, queue, &socket, peer).await,
                Err(error) => eprintln!("{}: {error}", route.host_name()),
            }
            senders
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&peer);
        }));
    }
}

/// Carry one sender's datagrams to the app and the app's back to it, until
/// the sender is quiet for [`UDP_IDLE`] or the way to the app ends.
async fn exchange(
    datagrams: Datagrams,
    mut queue: switchy_async::sync::mpsc::BoundedReceiver<Vec<u8>>,
    socket: &rt::net::UdpSocket,
    peer: SocketAddr,
) {
    match datagrams {
        Datagrams::Socket(app) => {
            let outbound = async {
                while let Ok(Some(datagram)) = rt::time::timeout(UDP_IDLE, queue.recv()).await {
                    let _ = app.send(&datagram).await;
                }
            };
            let inbound = async {
                let mut buffer = vec![0; MAX_DATAGRAM];
                loop {
                    match app.recv(&mut buffer).await {
                        Ok(length) => {
                            let _ = socket.send_to(&buffer[..length], peer).await;
                        }
                        // Nothing listening yet, or a restart: keep going.
                        Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused => {}
                        Err(_) => return,
                    }
                }
            };
            switchy_async::select! {
                () = outbound => {},
                () = inbound => {},
            }
        }
        Datagrams::Tunnel(stream) => {
            let (mut read, mut write) = switchy_async::io::split(stream);
            let outbound = async {
                while let Ok(Some(datagram)) = rt::time::timeout(UDP_IDLE, queue.recv()).await {
                    let Some(framed) = frame(&datagram) else {
                        continue;
                    };
                    if write.write_all(&framed).await.is_err() {
                        return;
                    }
                }
                // Finishing our side ends the host's.
                let _ = write.shutdown().await;
            };
            let inbound = async {
                while let Ok(Some(datagram)) = read_frame(&mut read).await {
                    let _ = socket.send_to(&datagram, peer).await;
                }
            };
            switchy_async::join!(outbound, inbound);
        }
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
        let options = arguments(&strings(&["db.desk", "--listen", "5432"])).unwrap();
        assert_eq!(
            (
                options.route.host_name().as_str(),
                options.listen,
                options.udp
            ),
            ("db.desk.localhost", 5432, false)
        );
        assert_eq!(
            arguments(&strings(&["--listen=1", "db"])).unwrap().listen,
            1
        );
        assert!(arguments(&strings(&["dns", "--udp"])).unwrap().udp);
        assert!(arguments(&strings(&["--listen", "x", "db"])).is_err());
        assert!(arguments(&strings(&[])).is_err());
    }

    #[switchy_async::test]
    async fn framed_datagrams_keep_their_boundaries() {
        let mut stream = frame(b"one").unwrap();
        stream.extend(frame(b"").unwrap());
        stream.extend(frame(&[7; 300]).unwrap());
        let mut reader = stream.as_slice();
        assert_eq!(read_frame(&mut reader).await.unwrap().unwrap(), b"one");
        assert_eq!(read_frame(&mut reader).await.unwrap().unwrap(), b"");
        assert_eq!(
            read_frame(&mut reader).await.unwrap().unwrap(),
            vec![7; 300]
        );
        assert_eq!(read_frame(&mut reader).await.unwrap(), None);
        assert!(frame(&vec![0; MAX_DATAGRAM + 1]).is_none());
    }
}
