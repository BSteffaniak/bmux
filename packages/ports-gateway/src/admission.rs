//! How many connections a gateway holds at once.
//!
//! Every connection the gateway holds is a file descriptor of the process
//! serving it (the bmux server, with its terminals): a client that opens
//! thousands and sends nothing must not use them all up. [`Admission`]
//! takes a connection only while fewer than its limit are open, and fewer
//! than a per-address limit from the same other machine; one more is
//! closed at once. The head of each request has a deadline too
//! ([`crate::HEAD_TIMEOUT`]).

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, PoisonError};

/// Connections a gateway holds at once by default.
pub const MAX_CONNECTIONS: usize = 512;

/// Connections a gateway holds at once from one other machine by default.
pub const MAX_PER_PEER: usize = 64;

#[derive(Debug, Default)]
struct Counts {
    total: usize,
    by_peer: HashMap<IpAddr, usize>,
}

/// The connections a gateway holds (see the [module documentation](self)).
#[derive(Clone, Debug)]
pub struct Admission {
    counts: Arc<Mutex<Counts>>,
    max: usize,
    max_per_peer: usize,
}

impl Default for Admission {
    fn default() -> Self {
        Self::new(MAX_CONNECTIONS, MAX_PER_PEER)
    }
}

impl Admission {
    /// At most `max` connections at once, and `max_per_peer` from one
    /// address other than loopback.
    #[must_use]
    pub fn new(max: usize, max_per_peer: usize) -> Self {
        Self {
            counts: Arc::default(),
            max,
            max_per_peer,
        }
    }

    /// Take a connection from `peer`, unless the gateway holds as many as
    /// it may; held until the [`Admitted`] is dropped.
    #[must_use]
    pub fn admit(&self, peer: IpAddr) -> Option<Admitted> {
        let peer = peer.to_canonical();
        let mut counts = self.counts.lock().unwrap_or_else(PoisonError::into_inner);
        if counts.total >= self.max {
            return None;
        }
        let counted = !peer.is_loopback();
        if counted {
            let from_peer = counts.by_peer.entry(peer).or_default();
            if *from_peer >= self.max_per_peer {
                return None;
            }
            *from_peer += 1;
        }
        counts.total += 1;
        drop(counts);
        Some(Admitted {
            counts: Arc::clone(&self.counts),
            peer: counted.then_some(peer),
        })
    }
}

/// One connection an [`Admission`] holds, until dropped.
#[derive(Debug)]
pub struct Admitted {
    counts: Arc<Mutex<Counts>>,
    peer: Option<IpAddr>,
}

impl Drop for Admitted {
    fn drop(&mut self) {
        let mut counts = self.counts.lock().unwrap_or_else(PoisonError::into_inner);
        counts.total = counts.total.saturating_sub(1);
        if let Some(peer) = self.peer
            && let Some(from_peer) = counts.by_peer.get_mut(&peer)
        {
            *from_peer = from_peer.saturating_sub(1);
            if *from_peer == 0 {
                counts.by_peer.remove(&peer);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connections_are_held_up_to_their_limits() {
        let admission = Admission::new(4, 2);
        let lan: IpAddr = "192.168.1.9".parse().unwrap();
        let first = admission.admit(lan).unwrap();
        let _second = admission.admit(lan).unwrap();
        assert!(admission.admit(lan).is_none(), "one machine's limit");
        let loopback: IpAddr = "127.0.0.1".parse().unwrap();
        let _local = admission.admit(loopback).unwrap();
        let _other = admission.admit("192.168.1.10".parse().unwrap()).unwrap();
        assert!(admission.admit(loopback).is_none(), "the gateway's limit");
        drop(first);
        assert!(admission.admit(lan).is_some());
    }
}
