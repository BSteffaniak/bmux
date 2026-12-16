// Interfaces that declare only types (no capability, no operations) still
// generate a complete module and plugin contract. The emitted text names no
// unread parameter (see `codegen_rust`'s unit test), so a build script that
// `include!`s it compiles under `deny(warnings)` too.
#![deny(warnings)]
bmux_plugin_schema_macros::schema_inline!(
    r#"
plugin p version 1;

interface plain {
    record item { id: u32 }
}

interface other {
    record wrapper { item: plain.item }
}
"#
);

fn main() {
    let _ = other::Wrapper {
        item: plain::Item { id: 1 },
    };
    assert!(<Contract as bmux_plugin_sdk::PluginContract>::service_contract_for("plain").is_none());
}
