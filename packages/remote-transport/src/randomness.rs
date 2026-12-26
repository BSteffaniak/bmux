//! Where this crate's secrets come from: the operating system, except in a simulation,
//! whose run gives them so that it replays.
//!
//! Each choice is made here by this crate's own `simulator` feature, so nothing another
//! crate enables can weaken a real build's secrets.
use bmux_plugin_runtime::rt::quic::SecretKey;

/// Fill `bytes` from the operating system's secure randomness.
#[cfg(not(feature = "simulator"))]
pub fn fill(bytes: &mut [u8]) -> std::io::Result<()> {
    switchy_random::os_fill_bytes(bytes) // simulation-safe: not in simulations
}

/// Fill `bytes` from the run.
#[cfg(feature = "simulator")]
pub fn fill(bytes: &mut [u8]) -> std::io::Result<()> {
    switchy_random::secure_fill_bytes(bytes).map_err(std::io::Error::other)
}

/// A new secret key.
#[cfg(not(feature = "simulator"))]
pub fn secret_key() -> SecretKey {
    SecretKey::generate() // simulation-safe: not in simulations
}

/// A new secret key of the run's.
#[cfg(feature = "simulator")]
pub fn secret_key() -> SecretKey {
    let mut bytes = [0; 32];
    fill(&mut bytes).expect("a run always has randomness");
    SecretKey::from_bytes(&bytes)
}
