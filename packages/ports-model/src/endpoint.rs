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
        /// The listening process's working directory, when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        directory: Option<String>,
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
    /// What holds the endpoint's name, for a share of it to stay with
    /// ([`crate::grants::Grant::holder`]): its transport and, for a port
    /// named by hand, its address; for a program, its directory and
    /// program name. A restart of the same program (on another port, in
    /// another pane) holds it still; another program taking the name
    /// doesn't.
    #[must_use]
    pub fn holder(&self) -> String {
        let transport = match self.transport {
            Transport::Tcp => "tcp",
            Transport::Udp => "udp",
        };
        match &self.origin {
            Origin::Exposed => format!("{transport}|exposed|{}", self.address),
            Origin::Pane {
                command, directory, ..
            } => format!(
                "{transport}|program|{}|{}",
                command.as_deref().and_then(program).unwrap_or("?"),
                directory.as_deref().unwrap_or("?")
            ),
            Origin::Process { command, .. } => format!(
                "{transport}|program|{}|?",
                command.as_deref().and_then(program).unwrap_or("?")
            ),
        }
    }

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

/// Whether two [`Endpoint::holder`]s are the same holder: each part
/// equal, or not known (`?`) in either.
#[must_use]
pub fn same_holder(a: &str, b: &str) -> bool {
    let (a, b): (Vec<&str>, Vec<&str>) = (a.split('|').collect(), b.split('|').collect());
    a.len() == b.len()
        && a.iter()
            .zip(&b)
            .all(|(a, b)| a == b || *a == "?" || *b == "?")
}

/// A command line's program name, without its directory.
fn program(command: &str) -> Option<&str> {
    command
        .split_whitespace()
        .next()?
        .rsplit(['/', '\\'])
        .next()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_share_stays_with_the_program_holding_the_name() {
        let pane = |command: Option<&str>, directory: Option<&str>, port: u16| Endpoint {
            name: "web".parse().unwrap(),
            transport: Transport::Tcp,
            address: format!("127.0.0.1:{port}").parse().unwrap(),
            protocol: AppProtocol::Unknown,
            origin: Origin::Pane {
                session: Uuid::nil(),
                pane: Uuid::nil(),
                command: command.map(ToOwned::to_owned),
                directory: directory.map(ToOwned::to_owned),
            },
            sharing: Sharing::default(),
        };
        let shared = pane(
            Some("/usr/bin/node vite --port 5173"),
            Some("/src/web"),
            5173,
        )
        .holder();
        // Restarted, on another port: the same.
        let again = pane(Some("node vite --port 5174"), Some("/src/web"), 5174).holder();
        assert!(same_holder(&shared, &again), "{shared} {again}");
        // Not known for a moment: the same.
        assert!(same_holder(&shared, &pane(None, None, 5173).holder()));
        // Another program, or the same one elsewhere: not.
        assert!(!same_holder(
            &shared,
            &pane(Some("python3 -m http.server"), Some("/src/web"), 5173).holder()
        ));
        assert!(!same_holder(
            &shared,
            &pane(Some("node vite"), Some("/tmp"), 5173).holder()
        ));
        let mut exposed = pane(None, None, 8080);
        exposed.origin = Origin::Exposed;
        assert!(!same_holder(&shared, &exposed.holder()));
    }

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
