#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]
// The embedded attach client's future (native_view) nests deeper than the default
// limit allows the compiler to lay out.
#![recursion_limit = "256"]

//! Shared mobile domain primitives for bmux clients.
//!
//! A mobile client is a paired device: it pairs with a host through the
//! host's `bmux-pair:` link and reaches saved hosts through the connections
//! plugin's connector, exactly as `bmux connect` does on a desktop. Its
//! terminal is the same attach client bterm embeds, drawn natively
//! ([`NativeTerminalView`]).

pub mod agents;
pub mod connection;
pub mod error;
pub mod native_view;
pub mod paired_host;

pub use agents::{AgentAlert, AgentAlertKind, AgentWatcher};
pub use connection::{
    ConnectionManager, ConnectionRequest, ConnectionState, ConnectionStatus, HostProbe,
};
pub use error::{MobileCoreError, Result};
pub use native_view::{
    NativeClipboard, NativeKey, NativePointerAction, NativeSurface, NativeTab, NativeTerminalView,
    NativeViewSnapshot, NativeViewStatus,
};
pub use paired_host::{
    PairedHost, PairedHostRole, PairedHostStore, PairingLinkInfo, PairingRequest, PairingState,
    PairingStatus,
};
