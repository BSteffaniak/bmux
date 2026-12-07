//! An app's port: what it is called, where it listens, and where it came
//! from.
use crate::app_name::AppName;
use crate::sharing::Sharing;
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use switchy_uuid::Uuid;

/// The transport an endpoint listens on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Transport {
    #[default]
    Tcp,
    /// Named by hand only (`expose --udp`): a bound UDP socket looks the same
    /// whether it serves or only asks (a resolver's, say), so none is found
    /// on its own.
    Udp,
}

/// What an endpoint speaks above its transport, as far as anyone knows.
///
/// The gateway routes HTTP by host name on its shared port; anything else
/// gets a port of its own on the reaching device.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AppProtocol {
    /// HTTP/1.1 or HTTP/2, possibly upgraded to WebSocket.
    Http,
    /// Not known to be HTTP: forwarded as plain bytes.
    #[default]
    Unknown,
}

/// Where an endpoint came from.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Origin {
    /// Found listening in a pane's process tree.
    Pane {
        session: Uuid,
        pane: Uuid,
        /// The listening process's command line, when known.
        command: Option<String>,
    },
    /// Found listening in a process outside any pane (the standalone tool's
    /// `run`, say).
    Process { pid: u32, command: Option<String> },
    /// Named by hand (`expose`), whatever listens there.
    Exposed,
}

/// One app's port on the machine that runs it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Endpoint {
    /// Unique among the machine's endpoints.
    pub name: AppName,
    pub transport: Transport,
    /// Where the app listens, as seen from its machine. A wildcard address
    /// (`0.0.0.0`, `::`) is reached on loopback.
    pub address: SocketAddr,
    pub protocol: AppProtocol,
    pub origin: Origin,
    pub sharing: Sharing,
}

impl Endpoint {
    /// The address the machine itself connects to: the listening address,
    /// with a wildcard replaced by loopback of the same family.
    #[must_use]
    pub fn connect_address(&self) -> SocketAddr {
        let mut address = self.address;
        if address.ip().is_unspecified() {
            address.set_ip(match address {
                SocketAddr::V4(_) => std::net::Ipv4Addr::LOCALHOST.into(),
                SocketAddr::V6(_) => std::net::Ipv6Addr::LOCALHOST.into(),
            });
        }
        address
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint(address: &str) -> Endpoint {
        Endpoint {
            name: "web".parse().unwrap(),
            transport: Transport::Tcp,
            address: address.parse().unwrap(),
            protocol: AppProtocol::Http,
            origin: Origin::Exposed,
            sharing: Sharing::default(),
        }
    }

    #[test]
    fn wildcard_listeners_are_reached_on_loopback() {
        assert_eq!(
            endpoint("0.0.0.0:3000").connect_address(),
            "127.0.0.1:3000".parse().unwrap()
        );
        assert_eq!(
            endpoint("[::]:3000").connect_address(),
            "[::1]:3000".parse().unwrap()
        );
        assert_eq!(
            endpoint("127.0.0.1:5173").connect_address(),
            "127.0.0.1:5173".parse().unwrap()
        );
        assert_eq!(
            endpoint("[::1]:8080").connect_address(),
            "[::1]:8080".parse().unwrap()
        );
    }
}
