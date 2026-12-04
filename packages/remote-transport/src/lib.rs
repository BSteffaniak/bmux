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
