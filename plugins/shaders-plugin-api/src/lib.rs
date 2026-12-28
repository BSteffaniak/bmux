//! Typed public API of the bmux shaders plugin.
//!
//! Which shaders attached windows draw, and changing them while they run. The modules are
//! generated from `bpdl/shaders-plugin.bpdl`.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic)]
#![allow(clippy::module_name_repetitions)]

bmux_plugin_schema_macros::schema! {
    source: "bpdl/shaders-plugin.bpdl",
    export: export_schema,
    imports: {
        attach_input: {
            schema: ::bmux_attach_input_protocol::export_schema,
            crate_path: ::bmux_attach_input_protocol,
        },
    },
}
