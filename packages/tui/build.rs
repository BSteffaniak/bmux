//! Generate the terminal input contract's types (`bpdl/tui-input.bpdl`) for
//! `input_contract::bpdl`, and publish the schema's path to the build scripts of
//! crates that depend on this one (`DEP_BMUX_TUI_TUI_INPUT_BPDL`), so another
//! package's schema can import it.

fn main() {
    let source = "bpdl/tui-input.bpdl";
    println!("cargo:rerun-if-changed={source}");
    let manifest = std::path::PathBuf::from(
        std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"),
    );
    println!(
        "cargo::metadata=tui_input_bpdl={}",
        manifest.join(source).display()
    );
    let text =
        std::fs::read_to_string(source).unwrap_or_else(|error| panic!("read {source}: {error}"));
    let schema = bmux_plugin_schema::compile(&text)
        .unwrap_or_else(|error| panic!("validate {source}: {error}"));
    // The data types and their identity alone: nothing hosts or calls a
    // service of this contract, so the output needs no plugin SDK.
    let generated = bmux_plugin_schema::codegen_rust::emit_types(
        &schema,
        &bmux_plugin_schema::codegen_rust::ImportMap::new(),
    );
    let output = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    std::fs::write(output.join("tui_input.rs"), generated)
        .unwrap_or_else(|error| panic!("write tui_input.rs: {error}"));
}
