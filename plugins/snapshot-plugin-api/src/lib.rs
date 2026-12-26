//! Typed public API of the bmux snapshot plugin.
//!
//! The [`snapshot_types`], [`snapshot_state`], and
//! [`snapshot_commands`] modules are generated from
//! `bpdl/snapshot-plugin.bpdl` at compile time via the
//! [`bmux_plugin_schema_macros::schema!`] macro. The handwritten
//! modules in this crate remain non-transport utilities: snapshot file
//! envelopes and offline mutation helpers.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic)]
#![allow(clippy::module_name_repetitions)]

pub mod envelope;
pub mod offline_snapshot;
pub mod session_sections;

bmux_plugin_schema_macros::schema! {
    source: "bpdl/snapshot-plugin.bpdl",
    export: export_schema,
}

// ── Snapshot file ───────────────────────────────────────────────────

/// The combined snapshot's file name, under the host data directory's
/// `runtime` directory. Versioned so the combined envelope never
/// overwrites an older format.
pub const SNAPSHOT_FILE_NAME: &str = "bmux-snapshot-v1.json";
