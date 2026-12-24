//! Typed public API of the bmux machines plugin.
//!
//! A provider plugin contributes to the [`extension_points::provider_v1`]
//! point; [`machine_commands`] reaches every provider. The modules are
//! generated from `bpdl/machines-plugin.bpdl`.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic)]
#![allow(clippy::module_name_repetitions)]

bmux_plugin_schema_macros::schema! {
    source: "bpdl/machines-plugin.bpdl",
    export: export_schema,
}
