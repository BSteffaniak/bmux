//! Typed public API of the bmux marketplace plugin.
//!
//! Browsing signed plugin repositories and installing plugins from them on the
//! machine the service runs on. Any interface can drive it: search, make a
//! plan, show it to a person, carry it out and follow the job. The modules
//! are generated from `bpdl/marketplace-plugin.bpdl`; repositories and
//! installing are `bmux_plugin_repository`'s.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic)]
#![allow(clippy::module_name_repetitions)]

bmux_plugin_schema_macros::schema! {
    source: "bpdl/marketplace-plugin.bpdl",
    export: export_schema,
    imports: {
        attach_input: {
            schema: ::bmux_attach_input_protocol::export_schema,
            crate_path: ::bmux_attach_input_protocol,
        },
    },
}
