//! Shared packager helper for dylib integration tests.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

/// Package a plugin crate that exports its own entry (`plugin!` plus the
/// `dynamic-backend` feature) as a backend dylib with the shared packager,
/// using the profile of the `bmux` binary under test. No wrapper crate is
/// generated: the packager runs `cargo rustc --crate-type cdylib` on the
/// crate itself in a target directory reserved for dylib builds.
#[allow(dead_code)] // Compiled into integration targets that package only other components.
#[must_use]
pub fn package_plugin_dylib(implementation_manifest: &Path, artifact_id: &str) -> PathBuf {
    package_plugin_component(implementation_manifest, artifact_id, "backend")
}

/// Package one component (`backend` or `frontend`) of a plugin crate as a
/// dylib, as [`package_plugin_dylib`] does for a backend.
#[must_use]
pub fn package_plugin_component(
    implementation_manifest: &Path,
    artifact_id: &str,
    component: &str,
) -> PathBuf {
    package_plugin_component_with(implementation_manifest, artifact_id, component, &[], None)
}

/// [`package_plugin_component`], building with `env` set; or,
/// with an `install_root`, the artifact's directory installed there.
#[must_use]
pub fn package_plugin_component_with(
    implementation_manifest: &Path,
    artifact_id: &str,
    component: &str,
    env: &[(&str, &str)],
    install_root: Option<&Path>,
) -> PathBuf {
    let profile_dir = super::support::bmux_binary()
        .parent()
        .expect("bmux binary directory")
        .to_path_buf();
    let target_dir = profile_dir.parent().expect("cargo target directory");
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root");
    let mut command = Command::new("python3");
    command
        .current_dir(workspace)
        .envs(env.iter().copied())
        .arg("-B")
        .arg("scripts/package-plugin.py")
        .arg("--implementation-manifest")
        .arg(implementation_manifest)
        .args([
            "--component",
            component,
            "--build",
            "--artifact-id",
            artifact_id,
        ])
        .arg("--cargo-target-dir")
        .arg(target_dir.join("plugin-dylib"));
    if profile_dir
        .file_name()
        .is_some_and(|name| name == "release")
    {
        command.arg("--release");
    }
    if let Some(root) = install_root {
        command.arg("--install-root").arg(root);
    }
    // Past the test's captured output, which nobody sees if its time runs out here.
    let _ = writeln!(
        std::io::stderr(),
        "packaging {artifact_id}: on a cold target this waits for the builds of other tests"
    );
    let started = Instant::now();
    let output = command
        .output()
        .expect("run shared plugin packager (python3 3.11+ required)");
    let _ = writeln!(
        std::io::stderr(),
        "packaged {artifact_id} in {:.0?}",
        started.elapsed()
    );
    super::support::assert_success(&output, "package plugin dylib");
    // The packager prints the library Cargo reported; never guess a file name.
    let library = String::from_utf8_lossy(&output.stdout)
        .lines()
        .last()
        .map(PathBuf::from)
        .expect("packager prints the built library");
    assert!(library.exists(), "missing {}", library.display());
    library
}

/// The sidecar packaging publishes for `library`: the artifact's embedded
/// manifest, with `entry` pointing at the library.
#[allow(dead_code)] // Compiled into integration targets that do not all publish sidecars.
#[must_use]
pub fn sidecar(library: &Path) -> String {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root");
    let declaration = Command::new("python3")
        .current_dir(workspace)
        .arg("-B")
        .arg("scripts/package-plugin.py")
        .arg("--declaration-of")
        .arg(library)
        .output()
        .expect("read the artifact's embedded declaration");
    super::support::assert_success(&declaration, "read embedded declaration");
    let manifest = String::from_utf8(declaration.stdout).expect("declaration is UTF-8");
    let mut lines = manifest
        .lines()
        .filter(|line| !line.starts_with("entry "))
        .map(str::to_owned)
        .collect::<Vec<_>>();
    lines.insert(0, format!("entry = {:?}", library.display().to_string()));
    lines.join("\n")
}
