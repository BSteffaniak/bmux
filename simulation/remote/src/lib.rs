//! Deterministic simulation of bmux's remote access.
//!
//! For now, bmux's QUIC layer on the simulated network (`tests/conformance.rs`).

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery)]

/// Linked for its `getrandom` backend (see the manifest).
use switchy_random as _;
