//! The manifest a workspace plugin embeds, generated from files alone.
//!
//! Every manifest key is generated from the plugin's BPDL package (and its
//! crate's Cargo version). Tests that inspect a plugin's manifest read it
//! exactly as `schema!` and `plugin_manifest!` produce it, without linking
//! plugin code.

use std::path::{Path, PathBuf};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("bmux_cli lives under packages/cli")
        .to_path_buf()
}

/// The generated manifest TOML of the plugin crate at `plugin_dir`, or
/// `None` when the crate implements no BPDL plugin package.
#[must_use]
pub fn try_generated_manifest(plugin_dir: &Path) -> Option<String> {
    static PACKAGES: std::sync::OnceLock<
        std::collections::BTreeMap<String, bmux_plugin_schema::ir::Package>,
    > = std::sync::OnceLock::new();
    let packages = PACKAGES.get_or_init(|| {
        bmux_plugin_schema::workspace::packages(&workspace_root())
            .unwrap_or_else(|error| panic!("workspace BPDL: {error}"))
    });
    bmux_plugin_schema::workspace::crate_manifest(plugin_dir, packages)
        .unwrap_or_else(|error| panic!("{}: {error}", plugin_dir.display()))
}

/// The generated manifest TOML of the plugin crate at `plugin_dir`.
#[must_use]
// Shared test support: not every test binary that includes it calls this.
#[allow(dead_code)]
pub fn generated_manifest(plugin_dir: &Path) -> String {
    try_generated_manifest(plugin_dir)
        .unwrap_or_else(|| panic!("{} implements no BPDL plugin", plugin_dir.display()))
}
