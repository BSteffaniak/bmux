#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
//! Helpers shared by bmux's deterministic fuzz tests, differential oracles,
//! conformance corpora, frozen wire fixtures, reserved ports, and waits on test
//! conditions.
//!
//! This crate is a dev-dependency only; nothing in it ships in a product binary.

pub mod bless;
pub mod oracle;
pub mod port;
pub mod rng;
pub mod wait;
pub mod wire_fixture;
pub mod xterm_oracle;

pub use bmux_test_tmp::{scratch_dir, share_executable_digests};
