fn main() {
    // Set only by the plugin packager; selects the dylib entry in `plugin!`.
    println!("cargo::rustc-check-cfg=cfg(bmux_plugin_dylib)");
    // Set only by the plugin packager, with BMUX_PLUGIN_METADATA_FILE: the
    // metadata the packaged entry compiles into its record section.
    println!("cargo::rustc-check-cfg=cfg(bmux_plugin_metadata)");
    generate("bpdl/cli-bridge.bpdl", "cli_bridge.rs");
    generate("bpdl/host.bpdl", "host.rs");
    export("bpdl/host.bpdl", "export_host_schema", "host_export.rs");
    // Both emissions of one fixture, for `tests/type_emission_identity.rs`.
    generate_with(
        "tests/fixtures/identity.bpdl",
        "identity_full.rs",
        bmux_plugin_schema::codegen_rust::emit,
    );
    // Keyword names and a streaming-only interface, for
    // `tests/generated_code_warnings.rs`.
    generate("tests/fixtures/keywords.bpdl", "keywords.rs");
    generate_with(
        "tests/fixtures/identity.bpdl",
        "identity_types.rs",
        |schema| {
            bmux_plugin_schema::codegen_rust::emit_types(
                schema,
                &bmux_plugin_schema::codegen_rust::ImportMap::new(),
            )
        },
    );
}

/// Write `OUT_DIR/<output>`: the `#[macro_export]` macro `name` supplying
/// `source`'s BPDL text to a dependent crate's schema expansion, as
/// `schema! { export: .. }` does for a contract crate.
fn export(source: &str, name: &str, output_name: &str) {
    let text =
        std::fs::read_to_string(source).unwrap_or_else(|error| panic!("read {source}: {error}"));
    let output = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    std::fs::write(
        output.join(output_name),
        format!(
            "/// Supply `{source}` to a schema expansion callback.\n\
             #[macro_export]\n\
             macro_rules! {name} {{\n    \
                 ($callback:path, {{ $($context:tt)* }}, $index:literal) => {{\n        \
                     $callback! {{ {{ $($context)* }} $index, {text:?} }}\n    \
                 }};\n\
             }}\n"
        ),
    )
    .unwrap_or_else(|error| panic!("write {output_name}: {error}"));
}

/// Compile one BPDL contract into `OUT_DIR/<output>`.
fn generate(source: &str, output_name: &str) {
    generate_with(source, output_name, bmux_plugin_schema::codegen_rust::emit);
}

/// Compile one BPDL contract into `OUT_DIR/<output>` with `emit`.
fn generate_with(
    source: &str,
    output_name: &str,
    emit: impl FnOnce(&bmux_plugin_schema::ast::Schema) -> String,
) {
    println!("cargo:rerun-if-changed={source}");
    let text =
        std::fs::read_to_string(source).unwrap_or_else(|error| panic!("read {source}: {error}"));
    let schema = bmux_plugin_schema::compile(&text)
        .unwrap_or_else(|error| panic!("validate {source}: {error}"));
    let output = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    std::fs::write(output.join(output_name), emit(&schema))
        .unwrap_or_else(|error| panic!("write {output_name}: {error}"));
}
