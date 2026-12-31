#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]
// A pairing's future holds an Iroh endpoint, whose types nest deeper than the default
// limit lets the compiler check on Linux.
#![recursion_limit = "256"]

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
//! * [`pairings`]: whose device key and saved hosts a state directory uses.
//! * [`link`]: the one-time `bmux-pair:` pairing link.
//! * [`pairing`]: the host's pairing sessions and the pairing exchange.
//! * [`transport`]: ALPNs, endpoints, the per-process connection manager and
//!   session delegation.
//! * [`relay`]: which relays an endpoint may use.
//! * [`audit`]: the host's bounded audit log.
//! * [`command`]: commands a device runs on a host.

pub mod audit;
pub mod command;
pub mod identity;
pub mod known_hosts;
pub mod link;
pub mod pairing;
pub mod pairings;
mod randomness;
pub mod relay;
pub mod storage;
pub mod transport;
pub mod trust;
mod trust_file;

/// Run `future` with the host IO grant a host process would give its own
/// dialing (tests run as the host).
#[cfg(all(test, not(feature = "simulator")))]
pub(crate) fn host_scope<F: std::future::Future>(
    future: F,
) -> impl std::future::Future<Output = F::Output> {
    use bmux_plugin_runtime::rt::io::HostIo;
    bmux_plugin_runtime::background::BackgroundTasks::new()
        .with_host_io(
            [HostIo::Quic, HostIo::TcpConnect, HostIo::Udp]
                .iter()
                .collect(),
        )
        .scoped(future)
}
