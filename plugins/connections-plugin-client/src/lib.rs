//! The client side of the connections plugin.
//!
//! A program links this crate whether or not it contains the plugin. Both
//! read the same saved hosts and device key ([`bmux_remote_transport`]), so
//! `--target NAME` works with an installed plugin too, whose own connections
//! could not leave its library.

// On Linux, the connection futures hold a deep nest of network link types.
#![recursion_limit = "256"]
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic)]
#![allow(clippy::module_name_repetitions, clippy::missing_errors_doc)]

pub mod config;
pub mod connector;
pub mod kiosk_attach;

/// The client profile whose device key and saved hosts bmux uses.
pub const CLIENT_PROFILE: &str = "default";
