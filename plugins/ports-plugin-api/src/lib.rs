//! Typed public API of the bmux ports plugin.
//!
//! Apps listening in panes get names instead of ports: `api.localhost` on
//! this machine, through the plugin's gateway, and the forward target `api`
//! for paired devices (the connections plugin's `forward-targets`, which the
//! ports plugin provides). The modules are generated from
//! `bpdl/ports-plugin.bpdl`; the naming and sharing rules themselves live in
//! `bmux_ports_model`.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic)]
#![allow(clippy::module_name_repetitions)]

bmux_plugin_schema_macros::schema! {
    source: "bpdl/ports-plugin.bpdl",
    export: export_schema,
    imports: {
        connections: {
            schema: ::bmux_connections_plugin_api::export_schema,
            crate_path: ::bmux_connections_plugin_api,
        },
        pane: {
            schema: ::bmux_pane_runtime_plugin_api::export_schema,
            crate_path: ::bmux_pane_runtime_plugin_api,
        },
    },
}
