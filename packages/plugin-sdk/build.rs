fn main() {
    // Set only by the plugin packager; selects the dylib entry in `plugin!`.
    println!("cargo::rustc-check-cfg=cfg(bmux_plugin_dylib)");
    generate("bpdl/cli-bridge.bpdl", "cli_bridge.rs");
    generate("bpdl/host-lifecycle.bpdl", "host_lifecycle.rs");
}

/// Compile one BPDL contract into `OUT_DIR/<output>`.
fn generate(source: &str, output_name: &str) {
    println!("cargo:rerun-if-changed={source}");
    let text =
        std::fs::read_to_string(source).unwrap_or_else(|error| panic!("read {source}: {error}"));
    let schema = bmux_plugin_schema::compile(&text)
        .unwrap_or_else(|error| panic!("validate {source}: {error}"));
    let output = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    std::fs::write(
        output.join(output_name),
        bmux_plugin_schema::codegen_rust::emit(&schema),
    )
    .unwrap_or_else(|error| panic!("write {output_name}: {error}"));
}
