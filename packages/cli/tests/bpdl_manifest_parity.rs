//! Parity between the hand-written `plugin.toml` manifests and the
//! manifests generated from BPDL alone. Temporary: it has no input once
//! the hand-written files are deleted.

use std::path::{Path, PathBuf};

use bmux_plugin::PluginManifest;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root")
        .to_path_buf()
}

/// Keys the old generator derived from the world, unchanged by the move.
const WORLD_KEYS: &[&str] = &[
    "services",
    "contracts",
    "provided_capabilities",
    "required_capabilities",
    "optional_capabilities",
];

fn normalize(mut manifest: PluginManifest) -> PluginManifest {
    // The release version now comes from Cargo; the entry and runtime are
    // installation-local and written by packaging.
    manifest.version = String::new();
    manifest.entry = None;
    for command in &mut manifest.commands {
        command.path = command.canonical_path();
    }
    manifest
}

#[test]
fn generated_manifests_match_the_hand_written_ones() {
    let root = workspace_root();
    let packages = bmux_plugin_schema::workspace::packages(&root).expect("workspace packages");
    let mut crates: Vec<PathBuf> = ["plugins", "examples"]
        .iter()
        .flat_map(|group| std::fs::read_dir(root.join(group)).expect("group"))
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|dir| dir.join("plugin.toml").is_file() && dir.join("Cargo.toml").is_file())
        .collect();
    crates.sort();
    let mut compared = 0;
    for dir in crates {
        let Some(generated) = bmux_plugin_schema::workspace::crate_manifest(&dir, &packages)
            .unwrap_or_else(|error| panic!("{}: {error}", dir.display()))
        else {
            continue;
        };
        let generated_table: toml::Table = toml::from_str(&generated).expect("generated TOML");
        let mut expected: toml::Table =
            toml::from_str(&std::fs::read_to_string(dir.join("plugin.toml")).expect("read"))
                .expect("hand-written TOML");
        for key in WORLD_KEYS {
            match generated_table.get(*key) {
                Some(value) => expected.insert((*key).to_string(), value.clone()),
                None => expected.remove(*key),
            };
        }
        // Typed BPDL commands were generated before too, and claimed their paths.
        let package = bmux_plugin_schema::workspace::implementation_package(&dir)
            .expect("package")
            .expect("package");
        if !package.commands.is_empty() {
            let typed: Vec<toml::Value> = generated_table["commands"]
                .as_array()
                .expect("commands")
                .iter()
                .filter(|command| {
                    package
                        .commands
                        .iter()
                        .any(|typed| command["name"].as_str() == Some(typed.name.as_str()))
                })
                .cloned()
                .collect();
            let mut commands = typed;
            if let Some(toml::Value::Array(hand)) = expected.remove("commands") {
                commands.extend(hand);
            }
            expected.insert("commands".into(), toml::Value::Array(commands));
            let mut paths = match expected.remove("owns_paths") {
                Some(toml::Value::Array(paths)) => paths,
                _ => Vec::new(),
            };
            for command in &package.commands {
                paths.push(toml::Value::Array(vec![command.name.clone().into()]));
            }
            expected.insert("owns_paths".into(), toml::Value::Array(paths));
        }
        assert_eq!(
            expected.get("bundled_only"),
            generated_table.get("bundled_only"),
            "{}: bundled_only",
            dir.display()
        );
        let expected = normalize(
            PluginManifest::from_toml_str(&toml::to_string(&expected).expect("render"))
                .unwrap_or_else(|error| panic!("{}: {error}", dir.display())),
        );
        let generated = normalize(
            PluginManifest::from_toml_str(&generated)
                .unwrap_or_else(|error| panic!("{}: {error}", dir.display())),
        );
        assert_eq!(expected, generated, "{}", dir.display());
        compared += 1;
    }
    assert_eq!(compared, 33, "every BPDL plugin crate is compared");
}
