#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Key types and keyboard protocol encoding/decoding for bmux.
//!
//! This crate provides:
//! - Canonical key types ([`KeyCode`], [`Modifiers`], [`KeyStroke`])
//! - Kitty keyboard protocol (CSI u) encoding and decoding ([`csi_u`]) (behind the `csi-u` feature)
//! - Legacy VT/xterm encoding and decoding ([`legacy`])
//! - Unified encoding entry point ([`encode`])
//! - Keypad, media and lone modifier keys ([`functional`])
//! - Pasted text, sanitized for bracketed paste ([`paste`])

#[cfg(feature = "csi-u")]
pub mod csi_u;
pub mod encode;
pub mod functional;
pub mod legacy;
pub mod parse;
pub mod paste;
pub mod types;

pub use parse::{ParseKeyError, parse_key_chord, parse_key_stroke};
pub use types::{KeyCode, KeyEventKind, KeyStroke, Modifiers};
