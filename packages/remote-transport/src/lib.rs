#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Remote access for bmux without the rest of bmux: who a device is, which
//! devices a host trusts, how a device pairs with a host, and the Iroh (QUIC)
//! connections between them, direct when possible and through a relay
//! otherwise.
//!
//! The connections plugin hosts bmux sessions over this crate; anything else
//! that needs a paired device's connection to a host (forwarding an app's
//! port, say) uses the same identity, trust and pairing, so a device pairs
//! once for all of them.
//!
//! * [`identity`]: this machine's device key and host key, kept in the
//!   [`storage`] record store.
//! * [`trust`]: the host's paired devices, their roles and revocations.
//! * [`known_hosts`]: hosts saved on a connecting device, pinned by key.
//! * [`link`]: the one-time `bmux-pair:` pairing link.
//! * [`pairing`]: the host's pairing sessions and the pairing exchange.
//! * [`transport`]: ALPNs, endpoints, the per-process connection manager and
//!   session delegation.
//! * [`relay`]: which relays an endpoint may use.
//! * [`audit`]: the host's bounded audit log.

pub mod audit;
pub mod identity;
pub mod known_hosts;
pub mod link;
pub mod pairing;
pub mod relay;
pub mod storage;
pub mod transport;
pub mod trust;

use std::future::Future;

/// Run `future` with the host IO remote access needs granted.
///
/// That is QUIC endpoints, and TCP for forwarded streams, for host code
/// outside any plugin scope: the CLI's saved-host connector, an app
/// embedding the client. Plugin code never calls this; its own declared
/// grant applies.
pub fn host_scope<F: Future>(future: F) -> impl Future<Output = F::Output> {
    host_tasks().scoped(future)
}

/// [`host_scope`] for a blocking host thread: entered while the guard lives.
pub fn enter_host_scope() -> bmux_plugin_runtime::rt::ScopeGuard {
    host_tasks().enter()
}

fn host_tasks() -> bmux_plugin_runtime::background::BackgroundTasks {
    use bmux_plugin_runtime::rt::io::HostIo;
    bmux_plugin_runtime::background::BackgroundTasks::new()
        .with_host_io([HostIo::Quic, HostIo::TcpConnect].iter().collect())
}
