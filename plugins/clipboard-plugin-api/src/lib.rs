//! Typed public API of the bmux clipboard plugin.
//!
//! Copying to, reading and synchronizing the clipboard of the machine the plugin runs on. The
//! modules are generated from `bpdl/clipboard-plugin.bpdl`.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic)]
#![allow(clippy::module_name_repetitions)]

bmux_plugin_schema_macros::schema! {
    source: "bpdl/clipboard-plugin.bpdl",
    export: export_schema,
}
