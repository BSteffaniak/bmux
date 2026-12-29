//! The Rust installed-layout reader and the packager's `--discover-root` agree.
//!
//! Every fixture is published by the packager's own `install` (with the
//! library's descriptor observation supplied, since the fixture library is not
//! native code), then altered and read by both: `scripts/package-plugin.py
//! --discover-root` and `discover_installed_artifacts` plus `verify_library`
//! (the packager's inventory hashes libraries; Rust listing defers that).
//! Needs Python 3.11+, as the test host's packaging does.

use std::path::{Path, PathBuf};
use std::process::Command;

use bmux_plugin::{
    ARTIFACT_RECEIPT_FILE, InstalledArtifactError, PLUGIN_SELECTION_FILE,
    discover_installed_artifacts, discover_installed_components, discover_installed_plugins,
    installed_resources, read_plugin_selection, selected_version_artifacts,
    share_installed_plugins,
};
use bmux_plugin_sdk::definition::ComponentRole;
use serde_json::{Value, json};

/// Python 3, as `packages/plugin-test` runs the packager.
const PYTHON: &str = if cfg!(windows) { "python" } else { "python3" };

fn packager() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/package-plugin.py")
}

fn temp_dir() -> switchy_fs::standard::temp_dir::TempDir {
    switchy_fs::standard::temp_dir::Builder::new()
        .prefix("bmux-installed-layout-")
        .tempdir()
        .expect("isolated temp dir")
}

/// Publish through the packager's `install`, as `--install-root` does after a build.
const PUBLISH: &str = r#"
import importlib.util, json, sys
from pathlib import Path
from unittest.mock import patch
spec = importlib.util.spec_from_file_location("packager", sys.argv[1])
packager = importlib.util.module_from_spec(spec)
spec.loader.exec_module(packager)
with patch.object(packager, "artifact_metadata", return_value=json.loads(sys.argv[5])):
    print(packager.install(Path(sys.argv[3]), Path(sys.argv[2]), sys.argv[4], "parity"))
"#;

fn declaration(plugin_id: &str) -> String {
    format!(
        "id = \"{plugin_id}\"\nname = \"Parity\"\nversion = \"1.0.0\"\nrequired_capabilities = [\"example.read\", \"example.write\"]\n"
    )
}

/// Publish one artifact into `root` and return its directory.
fn publish(
    root: &Path,
    plugin_id: &str,
    component: &str,
    descriptor: (u32, u64),
    library: &[u8],
) -> PathBuf {
    // Hidden, so neither reader takes it for a plugin.
    let staging = root.join(".libraries");
    std::fs::create_dir_all(&staging).unwrap();
    let library_path = staging.join(format!("lib{}-{component}.so", plugin_id.replace('.', "_")));
    std::fs::write(&library_path, library).unwrap();
    let observed = json!({
        "version": descriptor.0,
        "capabilities": descriptor.1,
        "metadata": {
            "plugin_id": plugin_id,
            "version": "1.0.0",
            "roles": [component],
            // Order differs from the declaration's: compared as sets.
            "required_capabilities": ["example.write", "example.read"],
            "contracts": [],
            "manifest_toml": declaration(plugin_id),
        },
    });
    let output = Command::new(PYTHON)
        .arg("-B")
        .arg("-c")
        .arg(PUBLISH)
        .arg(packager())
        .arg(root)
        .arg(&library_path)
        .arg(component)
        .arg(observed.to_string())
        .output()
        .unwrap_or_else(|error| panic!("run {PYTHON} (3.11+): {error}"));
    assert!(
        output.status.success(),
        "packager install failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    PathBuf::from(String::from_utf8(output.stdout).unwrap().trim())
}

/// An artifact's identity as both readers report it.
type Identity = (String, String, String, String, PathBuf);

fn python_discover(root: &Path) -> Result<Vec<Identity>, String> {
    let output = Command::new(PYTHON)
        .arg("-B")
        .arg(packager())
        .arg("--discover-root")
        .arg(root)
        .output()
        .unwrap_or_else(|error| panic!("run {PYTHON} (3.11+): {error}"));
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into_owned());
    }
    let found: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    Ok(found
        .iter()
        .map(|receipt| {
            let field = |key: &str| receipt[key].as_str().unwrap().to_owned();
            (
                field("plugin_id"),
                field("component"),
                field("sha256"),
                field("declaration_sha256"),
                std::fs::canonicalize(field("receipt_path")).unwrap(),
            )
        })
        .collect())
}

fn rust_discover(root: &Path) -> Result<Vec<Identity>, String> {
    let artifacts = discover_installed_artifacts(root).map_err(|error| error.to_string())?;
    artifacts
        .iter()
        .map(|artifact| {
            artifact
                .verify_library()
                .map_err(|error| error.to_string())?;
            let component = match artifact.component {
                ComponentRole::Backend => "backend",
                ComponentRole::Frontend => "frontend",
            };
            Ok((
                artifact.plugin_id.clone(),
                component.to_owned(),
                artifact.library_sha256.clone(),
                artifact.declaration_sha256.clone(),
                std::fs::canonicalize(&artifact.receipt_path).unwrap(),
            ))
        })
        .collect()
}

/// A root holding a backend and a frontend of one plugin and an older-ABI
/// backend of another; returns the first backend's directory.
fn installation(root: &Path) -> PathBuf {
    let backend = publish(root, "example.one", "backend", (3, 2047), b"one backend");
    publish(root, "example.one", "frontend", (3, 32767), b"one frontend");
    publish(root, "example.two", "backend", (2, 15), b"two backend");
    backend
}

fn edit_receipt(artifact: &Path, edit: impl FnOnce(&mut Value)) {
    let path = artifact.join(ARTIFACT_RECEIPT_FILE);
    let mut receipt: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    edit(&mut receipt);
    std::fs::write(&path, receipt.to_string()).unwrap();
}

fn copy_dir(source: &Path, destination: &Path) {
    std::fs::create_dir_all(destination).unwrap();
    for entry in std::fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        std::fs::copy(entry.path(), destination.join(entry.file_name())).unwrap();
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    switchy_digest::sha256(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[test]
fn installed_layout_readers_agree() {
    let baseline = temp_dir();
    installation(baseline.path());
    let expected = python_discover(baseline.path()).expect("python reads the installation");
    assert_eq!(expected.len(), 3);
    assert_eq!(rust_discover(baseline.path()).as_ref(), Ok(&expected));

    type Alteration = fn(&Path, &Path);
    let cases: &[(&str, bool, Alteration)] = &[
        ("tampered library", false, |_, artifact| {
            std::fs::write(artifact.join("libexample_one-backend.so"), b"tampered").unwrap();
        }),
        ("missing library", false, |_, artifact| {
            std::fs::remove_file(artifact.join("libexample_one-backend.so")).unwrap();
        }),
        ("tampered declaration", false, |_, artifact| {
            std::fs::write(artifact.join("plugin.toml"), declaration("example.other")).unwrap();
        }),
        ("receipt schema version", false, |_, artifact| {
            edit_receipt(artifact, |receipt| receipt["schema_version"] = json!(2));
        }),
        ("receipt component", false, |_, artifact| {
            edit_receipt(artifact, |receipt| receipt["component"] = json!("frontend"));
        }),
        ("receipt library path", false, |_, artifact| {
            edit_receipt(artifact, |receipt| {
                receipt["library"] = json!("../plugin.toml")
            });
        }),
        (
            "capabilities outside every profile",
            false,
            |_, artifact| {
                edit_receipt(artifact, |receipt| {
                    receipt["shared_descriptor"]["capabilities"] = json!(63);
                });
            },
        ),
        (
            "capabilities below the version's base",
            false,
            |_, artifact| {
                edit_receipt(artifact, |receipt| {
                    receipt["shared_descriptor"]["capabilities"] = json!(15);
                });
            },
        ),
        ("unknown descriptor version", false, |_, artifact| {
            edit_receipt(artifact, |receipt| {
                receipt["shared_descriptor"]["version"] = json!(4)
            });
        }),
        ("embedded version", false, |_, artifact| {
            edit_receipt(artifact, |receipt| {
                receipt["shared_descriptor"]["metadata"]["version"] = json!("2.0.0");
            });
        }),
        ("embedded roles", false, |_, artifact| {
            edit_receipt(artifact, |receipt| {
                receipt["shared_descriptor"]["metadata"]["roles"] = json!(["backend", "frontend"]);
            });
        }),
        ("embedded required capabilities", false, |_, artifact| {
            edit_receipt(artifact, |receipt| {
                receipt["shared_descriptor"]["metadata"]["required_capabilities"] = json!([]);
            });
        }),
        ("malformed receipt", false, |_, artifact| {
            std::fs::write(artifact.join(ARTIFACT_RECEIPT_FILE), b"{").unwrap();
        }),
        ("oversized receipt", false, |_, artifact| {
            let path = artifact.join(ARTIFACT_RECEIPT_FILE);
            let mut receipt = std::fs::read(&path).unwrap();
            receipt.resize(receipt.len() + 2 * 1024 * 1024, b' ');
            std::fs::write(path, receipt).unwrap();
        }),
        ("renamed artifact directory", false, |_, artifact| {
            std::fs::rename(artifact, artifact.with_file_name("0-0")).unwrap();
        }),
        ("declaration of another plugin", false, |_, artifact| {
            // Consistent digests, names and embedded copy; only the id differs.
            let text = declaration("example.other");
            std::fs::write(artifact.join("plugin.toml"), &text).unwrap();
            let digest = sha256_hex(text.as_bytes());
            let mut library_digest = String::new();
            edit_receipt(artifact, |receipt| {
                receipt["declaration_sha256"] = json!(digest);
                receipt["shared_descriptor"]["metadata"]["manifest_toml"] = json!(text);
                library_digest = receipt["sha256"].as_str().unwrap().to_owned();
            });
            std::fs::rename(
                artifact,
                artifact.with_file_name(format!("{library_digest}-{digest}")),
            )
            .unwrap();
        }),
        ("hidden staging directory", true, |_, artifact| {
            copy_dir(
                artifact,
                &artifact.with_file_name(".pending-1").join("artifact"),
            );
        }),
        ("hidden artifact-depth directory", true, |_, artifact| {
            copy_dir(artifact, &artifact.with_file_name(".retired"));
        }),
        ("hidden plugin directory", true, |root, artifact| {
            let copy = root.join(".example.one").join("backend");
            copy_dir(artifact, &copy.join(artifact.file_name().unwrap()));
        }),
        ("directory without a receipt", true, |_, artifact| {
            std::fs::create_dir_all(artifact.with_file_name("incomplete")).unwrap();
        }),
        ("stray files", true, |root, artifact| {
            std::fs::write(root.join("README"), b"").unwrap();
            std::fs::write(artifact.parent().unwrap().join("notes"), b"").unwrap();
        }),
        #[cfg(unix)]
        ("linked library", false, |_, artifact| {
            let library = artifact.join("libexample_one-backend.so");
            let copy = artifact.with_extension("so");
            std::fs::rename(&library, &copy).unwrap();
            std::os::unix::fs::symlink(&copy, &library).unwrap();
        }),
    ];
    for (name, accepted, alter) in cases {
        let root = temp_dir();
        let artifact = installation(root.path());
        alter(root.path(), &artifact);
        let python = python_discover(root.path());
        let rust = rust_discover(root.path());
        assert_eq!(
            python.is_ok(),
            *accepted,
            "{name}: python accepted={}: {python:?}",
            python.is_ok()
        );
        assert_eq!(
            rust.is_ok(),
            *accepted,
            "{name}: rust accepted={}: {rust:?}",
            rust.is_ok()
        );
        if let (Ok(python), Ok(rust)) = (python, rust) {
            assert_eq!(python, rust, "{name}");
            assert_eq!(python.len(), 3, "{name}");
        }
    }
}

#[test]
fn listing_never_reads_the_library_and_selection_is_never_guessed() {
    let root = temp_dir();
    let backend = installation(root.path());

    let backends = discover_installed_components(root.path(), ComponentRole::Backend).unwrap();
    assert_eq!(
        backends.keys().map(String::as_str).collect::<Vec<_>>(),
        ["example.one", "example.two"]
    );
    let one = &backends["example.one"];
    assert_eq!(one.directory, backend);
    assert_eq!(one.declaration_path, backend.join("plugin.toml"));
    // The receipt names the platform library.
    assert_eq!(one.library_path, backend.join("libexample_one-backend.so"));
    assert_eq!(one.artifact_id.as_deref(), Some("parity"));
    assert_eq!(
        (one.descriptor.version, one.descriptor.capabilities),
        (3, 2047)
    );
    assert_eq!(one.declaration, declaration("example.one"));
    let frontends = discover_installed_components(root.path(), ComponentRole::Frontend).unwrap();
    assert_eq!(frontends.len(), 1);

    // Listing checks the library's metadata only; its bytes are checked when used.
    std::fs::write(one.library_path.clone(), b"replaced").unwrap();
    assert!(discover_installed_artifacts(root.path()).is_ok());
    assert!(one.verify_library().is_err());

    publish(
        root.path(),
        "example.one",
        "backend",
        (3, 2047),
        b"second backend",
    );
    let error = discover_installed_components(root.path(), ComponentRole::Backend).unwrap_err();
    assert!(
        matches!(&error, InstalledArtifactError::Ambiguous { plugin_id, count: 2, .. } if plugin_id == "example.one"),
        "{error}"
    );
    // Other components are still selectable.
    assert!(discover_installed_components(root.path(), ComponentRole::Frontend).is_ok());

    let missing = root.path().join("missing");
    assert!(discover_installed_artifacts(&missing).unwrap().is_empty());
}

fn select(root: &Path, plugin_id: &str, current: &Value) {
    std::fs::write(
        root.join(plugin_id).join(PLUGIN_SELECTION_FILE),
        json!({"format": 1, "plugin_id": plugin_id, "current": current}).to_string(),
    )
    .unwrap();
}

fn directory_name(artifact: &Path) -> String {
    artifact.file_name().unwrap().to_str().unwrap().to_owned()
}

#[test]
fn a_selection_names_the_active_version_among_several() {
    let root = temp_dir();
    let first = installation(root.path());
    let second = publish(
        root.path(),
        "example.one",
        "backend",
        (3, 2047),
        b"second backend",
    );
    let expected = python_discover(root.path()).unwrap();
    assert_eq!(expected.len(), 4);
    for chosen in [&first, &second] {
        select(
            root.path(),
            "example.one",
            &json!({"version": "1.0.0", "components": {"backend": directory_name(chosen)}}),
        );
        let backends = discover_installed_components(root.path(), ComponentRole::Backend).unwrap();
        assert_eq!(&backends["example.one"].directory, chosen);
        assert!(backends.contains_key("example.two"));
        // The selection names no frontend, so the installed one is not active.
        let frontends =
            discover_installed_components(root.path(), ComponentRole::Frontend).unwrap();
        assert!(frontends.is_empty());
        // Both inventories still list every version.
        assert_eq!(python_discover(root.path()).as_ref(), Ok(&expected));
        assert_eq!(rust_discover(root.path()).as_ref(), Ok(&expected));
    }

    // A version that is not selected may even be broken.
    std::fs::write(first.join(ARTIFACT_RECEIPT_FILE), b"{").unwrap();
    let plugins = discover_installed_plugins(root.path()).unwrap();
    assert_eq!(
        plugins["example.one"].as_ref().unwrap().active[0].directory,
        second
    );

    // No current version: installed, but not active.
    select(root.path(), "example.one", &Value::Null);
    let plugins = discover_installed_plugins(root.path()).unwrap();
    assert!(plugins["example.one"].as_ref().unwrap().active.is_empty());
    let backends = discover_installed_components(root.path(), ComponentRole::Backend).unwrap();
    assert_eq!(backends.keys().collect::<Vec<_>>(), ["example.two"]);
}

#[test]
fn a_broken_selection_is_that_plugins_error_only() {
    let root = temp_dir();
    let backend = installation(root.path());
    let name = directory_name(&backend);
    let digest = "0".repeat(64);
    let cases = [
        (
            "a directory that is not installed",
            json!({"version": "1.0.0", "components": {"backend": format!("{digest}-{digest}")}}),
        ),
        (
            "a component that is not installed there",
            json!({"version": "1.0.0", "components": {"backend": name, "frontend": name}}),
        ),
        (
            "a path",
            json!({"version": "1.0.0", "components": {"backend": format!("../backend/{name}")}}),
        ),
        (
            "no component",
            json!({"version": "1.0.0", "components": {}}),
        ),
        (
            "another version",
            json!({"version": "2.0.0", "components": {"backend": name}}),
        ),
    ];
    for (case, current) in cases {
        select(root.path(), "example.one", &current);
        let plugins = discover_installed_plugins(root.path()).unwrap();
        assert!(plugins["example.one"].is_err(), "{case}");
        assert_eq!(
            plugins["example.two"].as_ref().unwrap().active.len(),
            1,
            "{case}"
        );
        assert!(
            discover_installed_components(root.path(), ComponentRole::Backend).is_err(),
            "{case}"
        );
        let selection = read_plugin_selection(root.path(), "example.one")
            .unwrap()
            .unwrap();
        assert!(
            selected_version_artifacts(root.path(), "example.one", &selection.current.unwrap())
                .is_err(),
            "{case}"
        );
    }

    let selection = root.path().join("example.one").join(PLUGIN_SELECTION_FILE);
    for text in [
        "{".to_owned(),
        json!({"format": 2, "plugin_id": "example.one"}).to_string(),
        json!({"format": 1, "plugin_id": "example.two"}).to_string(),
        " ".repeat(65 * 1024),
    ] {
        std::fs::write(&selection, &text).unwrap();
        let plugins = discover_installed_plugins(root.path()).unwrap();
        assert!(plugins["example.one"].is_err());
        assert!(plugins["example.two"].is_ok());
    }
    assert!(read_plugin_selection(root.path(), "../example.one").is_err());

    // Without a selection, several versions are ambiguous for that plugin only.
    std::fs::remove_file(&selection).unwrap();
    publish(
        root.path(),
        "example.one",
        "backend",
        (3, 2047),
        b"second backend",
    );
    let plugins = discover_installed_plugins(root.path()).unwrap();
    assert!(matches!(
        &plugins["example.one"],
        Err(InstalledArtifactError::Ambiguous { count: 2, .. })
    ));
    assert!(plugins["example.two"].is_ok());
    assert!(
        discover_installed_plugins(&root.path().join("missing"))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_shared_plugin_outlives_the_installation_it_came_from() {
    let from = temp_dir();
    let to = temp_dir();
    let first = installation(from.path());
    let second = publish(
        from.path(),
        "example.one",
        "backend",
        (3, 2047),
        b"second backend",
    );
    select(
        from.path(),
        "example.one",
        &json!({"version": "1.0.0", "components": {"backend": directory_name(&second)}, "compatibility": "other build"}),
    );
    let shared = share_installed_plugins(from.path(), to.path(), |id| id == "example.one").unwrap();
    assert_eq!(shared, ["example.one"]);

    // Only the active version of the one asked for.
    let plugins = discover_installed_plugins(to.path()).unwrap();
    assert_eq!(plugins.len(), 1);
    let plugin = plugins["example.one"].as_ref().unwrap();
    assert_eq!(plugin.active.len(), 1);
    assert!(
        !to.path()
            .join("example.one/backend")
            .join(directory_name(&first))
            .exists()
    );
    assert!(plugin.check_compatibility().is_err());

    // Dropping the copy leaves the original whole, and the other way around.
    std::fs::remove_dir_all(to.path().join("example.one")).unwrap();
    discover_installed_plugins(from.path()).unwrap()["example.one"]
        .as_ref()
        .unwrap()
        .active[0]
        .verify_library()
        .unwrap();
    share_installed_plugins(from.path(), to.path(), |id| id == "example.one").unwrap();
    std::fs::remove_dir_all(from.path().join("example.one")).unwrap();
    discover_installed_plugins(to.path()).unwrap()["example.one"]
        .as_ref()
        .unwrap()
        .active[0]
        .verify_library()
        .unwrap();
}

/// Put resource files of `plugin_id` where an installer does.
fn install_resources(root: &Path, plugin_id: &str, version: &str, digit: &str) -> String {
    let name = digit.repeat(64);
    let directory = root.join(plugin_id).join("resources").join(&name);
    std::fs::create_dir_all(directory.join("pictures")).unwrap();
    let declaration = format!("id = {plugin_id:?}\nname = \"Files\"\nversion = {version:?}\n");
    std::fs::write(directory.join("plugin.toml"), declaration).unwrap();
    std::fs::write(directory.join("pictures/one.txt"), version).unwrap();
    name
}

#[test]
fn resource_files_are_found_with_and_without_a_library() {
    const PACK: &str = "example.pack";
    let root = temp_dir();
    installation(root.path());
    let first = install_resources(root.path(), PACK, "1.0.0", "a");
    let read = || discover_installed_plugins(root.path()).unwrap();
    let active = || {
        let found = installed_resources(root.path());
        let versions = found.into_iter().map(|one| (one.plugin_id, one.version));
        versions.collect::<Vec<_>>()
    };
    let is = |id: &str, version: &str| (id.to_owned(), version.to_owned());

    // Without a selection a single version is the active one, several are an error.
    let plugins = read();
    let pack = plugins[PACK].as_ref().unwrap();
    assert!(pack.active.is_empty() && pack.check_compatibility().is_ok());
    assert_eq!(pack.active_version(), Some("1.0.0"));
    assert_eq!(active(), [is(PACK, "1.0.0")]);
    let second = install_resources(root.path(), PACK, "2.0.0", "b");
    assert!(read()[PACK].is_err());
    assert_eq!(active(), []);

    // The packager's reader takes neither for a library.
    let python = python_discover(root.path()).unwrap();
    assert_eq!(
        python.len(),
        discover_installed_artifacts(root.path()).unwrap().len()
    );

    let choose = |version: &str, name: &str| {
        let current = json!({"version": version, "components": {"resources": name}});
        select(root.path(), PACK, &current);
    };
    choose("2.0.0", &second);
    assert_eq!(active(), [is(PACK, "2.0.0")]);
    choose("1.0.0", &first);
    assert_eq!(active(), [is(PACK, "1.0.0")]);
    // Neither another version's files, nor missing ones, nor a path.
    for (version, name) in [
        ("1.0.0", second.as_str()),
        ("1.0.0", &"c".repeat(64)),
        ("1.0.0", "../../example.one"),
    ] {
        choose(version, name);
        assert!(read()[PACK].is_err(), "{name}");
        assert_eq!(active(), []);
    }

    // Shared with another installation like a library.
    choose("1.0.0", &first);
    let to = temp_dir();
    let shared = share_installed_plugins(root.path(), to.path(), |id| id == PACK).unwrap();
    assert_eq!(shared, [PACK]);
    let [there] = &installed_resources(to.path())[..] else {
        panic!("the active version alone is shared");
    };
    let text = std::fs::read_to_string(there.directory.join("pictures/one.txt")).unwrap();
    assert_eq!(text, "1.0.0");
}
