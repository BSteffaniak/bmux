//! Select the recording plugin packaged as a dynamic library.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// The recording plugin's backend packaged once per test process.
fn library() -> &'static PathBuf {
    static LIBRARY: OnceLock<PathBuf> = OnceLock::new();
    LIBRARY.get_or_init(|| {
        let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .expect("workspace root");
        super::packaging::package_plugin_dylib(
            &workspace.join("plugins/recording-plugin/Cargo.toml"),
            "recording-dylib-integration",
        )
    })
}

/// Install the dynamic recording plugin under `root/plugins` and return the
/// configuration that selects it, and the manifest it is selected from.
pub fn select_dynamic_recording(root: &Path) -> (String, PathBuf) {
    let library = library();
    let dir = root.join("plugins").join("bmux.recording");
    std::fs::create_dir_all(&dir).expect("create plugin dir");
    let installed = dir.join(library.file_name().expect("library file name"));
    std::fs::copy(library, &installed).expect("copy library");
    let manifest = dir.join("plugin.toml");
    std::fs::write(&manifest, super::packaging::sidecar(&installed)).expect("write sidecar");
    (
        format!(
            "[plugins.sources.\"bmux.recording\"]\nsource = \"dynamic\"\nmanifest = {}\n",
            serde_json::to_string(&manifest.to_string_lossy()).expect("manifest path")
        ),
        manifest,
    )
}
