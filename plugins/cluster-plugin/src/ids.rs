//! Identifiers the cluster creates: commands, snapshots, incarnations, node keys and the like.
//!
//! Natively they are random (version 4) UUIDs. In a simulated run (the `simulator` feature)
//! their random bits come from the run's seed, so a run replays with the same identifiers, and
//! from one stream for the whole run, so a host restarted within it never repeats one.

use switchy_uuid::Uuid;

/// A new identifier.
#[must_use]
pub fn new_uuid() -> Uuid {
    #[cfg(feature = "simulator")]
    {
        let mut bytes = [0_u8; 16];
        switchy_simulation::stream("bmux_cluster_ids")
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .fill_bytes(&mut bytes);
        Uuid::from_random_bytes(bytes)
    }
    #[cfg(not(feature = "simulator"))]
    Uuid::new_v4()
}

/// A new node secret key.
///
/// Natively it is iroh's (from the operating system's cryptographic randomness). In a simulated
/// run its bytes come from the run's seed, like the identifiers above.
#[must_use]
pub fn new_secret_key() -> bmux_plugin_sdk::rt::quic::SecretKey {
    #[cfg(feature = "simulator")]
    {
        let mut bytes = [0_u8; 32];
        switchy_simulation::stream("bmux_cluster_ids")
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .fill_bytes(&mut bytes);
        bmux_plugin_sdk::rt::quic::SecretKey::from_bytes(&bytes)
    }
    #[cfg(not(feature = "simulator"))]
    bmux_plugin_sdk::rt::quic::SecretKey::generate()
}
