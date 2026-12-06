#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
//! Helpers shared by bmux's deterministic fuzz tests, differential oracles,
//! conformance corpora and frozen wire fixtures.
//!
//! This crate is a dev-dependency only; nothing in it ships in a product binary.

pub mod bless;
pub mod oracle;
pub mod rng;
pub mod wire_fixture;
pub mod xterm_oracle;
