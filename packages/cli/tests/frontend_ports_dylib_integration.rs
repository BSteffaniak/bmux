//! Frontend prompt and action ports across the dylib boundary, end to end.
//!
//! Each test packages one shipped plugin as a dynamic library straight from
//! its own crate, selects it with `plugins.sources` in an isolated sandbox
//! config, and runs a real-attach playbook whose prompt outlives the command
//! that opened it and whose answer is dispatched as a runtime action. The
//! plugin's prompts and actions reach the attachment's real prompt host and
//! dispatcher only through the plug-rt activation services the loader serves
//! (`bmux_plugin::activation_ports`). The playbook's own process (which runs
//! the attach and its caller-process commands) selects the dylib in its
//! config; the sandbox server does too, so a backend library also serves the
//! server's provider calls and must deactivate cleanly when the server stops.
//! The same playbooks run bundled in `playbook_integration.rs`.
// Runs playbooks, which need the bundled playbook plugin.
#![cfg(all(unix, feature = "bundled-plugin-playbook"))]
#[path = "support/packaging.rs"]
mod packaging;
#[allow(dead_code)] // Reuse isolated paths and binary selection only.
mod support;

use std::path::{Path, PathBuf};
use std::process::Command;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root")
        .to_path_buf()
}

fn fixtures() -> PathBuf {
    workspace_root().join("packages/cli/tests/fixtures/playbooks")
}

/// One shipped plugin to load as a dylib: its id, crate directory and the
/// component to package. A dual-role plugin is selected by one manifest, so
/// it runs as the single component the library exports.
struct Dylib {
    plugin_id: &'static str,
    crate_dir: &'static str,
    component: &'static str,
}

/// Run `fixture` with its sandbox config extended by a dynamic source for
/// each of `dylibs`.
fn run_with_dylibs(fixture: &str, dylibs: &[Dylib]) -> (serde_json::Value, bool) {
    let root = support::TempDirGuard::new("frontend-ports-dylib");
    for dir in ["config", "runtime", "data", "state", "logs", "plugins"] {
        std::fs::create_dir_all(root.path().join(dir)).expect("create sandbox dir");
    }
    let dsl = std::fs::read_to_string(fixtures().join(fixture)).expect("read fixture");
    let config_line = dsl
        .lines()
        .find(|line| line.starts_with("@sandbox-config "))
        .expect("fixture names a sandbox config");
    let config_path =
        workspace_root().join(config_line.trim_start_matches("@sandbox-config ").trim());
    let mut config = std::fs::read_to_string(&config_path).expect("read sandbox config");
    for dylib in dylibs {
        let library = packaging::package_plugin_component(
            &workspace_root().join(dylib.crate_dir).join("Cargo.toml"),
            &format!("frontend-ports-{}-{}", dylib.plugin_id, dylib.component),
            dylib.component,
        );
        let dir = root.path().join("plugins").join(dylib.plugin_id);
        std::fs::create_dir_all(&dir).expect("create plugin dir");
        // Both components of a crate build to one file name in the shared
        // dylib target directory: load a private copy.
        let installed = dir.join(library.file_name().expect("library file name"));
        std::fs::copy(&library, &installed).expect("copy library");
        let manifest = dir.join("plugin.toml");
        std::fs::write(&manifest, packaging::sidecar(&installed)).expect("write sidecar");
        let source = format!(
            "\n[plugins.sources.{:?}]\nsource = \"dynamic\"\nmanifest = {:?}\n",
            dylib.plugin_id,
            manifest.display().to_string()
        );
        config.push_str(&source);
    }
    let sandbox_config = root.path().join("sandbox.toml");
    std::fs::write(&sandbox_config, &config).expect("write sandbox config");
    // Caller-process commands (the attach's kept instances among them) run
    // in the playbook's own process, which reads its own config: give it the
    // plugin sources and settings too.
    std::fs::write(root.path().join("config/bmux.toml"), &config).expect("write client config");
    let playbook = root.path().join(fixture);
    std::fs::write(
        &playbook,
        dsl.replace(
            config_line,
            &format!("@sandbox-config {}", sandbox_config.display()),
        ),
    )
    .expect("write playbook");

    let output = support::hang_guard_playbook_budgets(&mut Command::new(support::bmux_binary()))
        .args(["playbook", "run", "--json"])
        .arg(&playbook)
        .current_dir(workspace_root())
        .env("BMUX_CONFIG_DIR", root.path().join("config"))
        .env("BMUX_RUNTIME_DIR", root.path().join("runtime"))
        .env("BMUX_DATA_DIR", root.path().join("data"))
        .env("BMUX_STATE_DIR", root.path().join("state"))
        .env("BMUX_LOG_DIR", root.path().join("logs"))
        .env("BMUX_PLAYBOOK_ENV_MODE", "clean")
        .output()
        .expect("run bmux playbook");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let json: serde_json::Value = serde_json::from_str(&stdout).unwrap_or_else(|error| {
        panic!("playbook JSON for {fixture}: {error}\nstdout: {stdout}\nstderr: {stderr}")
    });
    let pass = json["pass"].as_bool().unwrap_or(false);
    if !pass {
        let start = stderr.len().saturating_sub(16_384);
        let start = (start..=stderr.len())
            .find(|&index| stderr.is_char_boundary(index))
            .unwrap_or(stderr.len());
        eprintln!("playbook stderr tail for {fixture}:\n{}", &stderr[start..]);
    }
    (json, pass)
}

#[test]
fn dynamic_tabs_rename_through_the_attachments_ports() {
    let (json, pass) = run_with_dylibs(
        "tab_rename_prompt_real_attach.dsl",
        &[Dylib {
            plugin_id: "bmux.tabs",
            crate_dir: "plugins/tabs-plugin",
            // The attachment keeps this library as its instance for the
            // command whose prompt outlives it; the server serves the tab
            // bar's provider calls from its own copy.
            component: "backend",
        }],
    );
    assert!(pass, "a dynamic tabs rename should apply: {json:#}");
}

#[test]
fn dynamic_theme_picker_previews_restores_and_commits() {
    let (json, pass) = run_with_dylibs(
        "theme_picker_real_attach.dsl",
        &[Dylib {
            plugin_id: "bmux.theme",
            crate_dir: "plugins/theme-plugin",
            // The attachment keeps this library as its instance for the
            // command whose prompt outlives it, and its picker reaches the
            // server, which serves it from its own copy, through the
            // command's captured async route. The server's copy keeps the
            // host services of the attachment's first call in its state and
            // must still deactivate cleanly when the server stops.
            component: "backend",
        }],
    );
    assert!(pass, "the dynamic theme picker should work: {json:#}");
}

#[test]
fn dynamic_finder_switches_tabs() {
    let (json, pass) = run_with_dylibs(
        "finder_relevance.dsl",
        &[Dylib {
            plugin_id: "bmux.finder",
            crate_dir: "plugins/finder-plugin",
            component: "frontend",
        }],
    );
    assert!(pass, "the dynamic finder should work: {json:#}");
}

#[test]
fn dynamic_command_palette_dispatches_its_selection() {
    let (json, pass) = run_with_dylibs(
        "command_palette_real_attach.dsl",
        &[Dylib {
            plugin_id: "bmux.command_palette",
            crate_dir: "plugins/command-palette-plugin",
            component: "frontend",
        }],
    );
    assert!(
        pass,
        "the dynamic command palette should dispatch: {json:#}"
    );
}

#[test]
fn dynamic_prompted_action_dispatches_its_form() {
    let (json, pass) = run_with_dylibs(
        "prompted_action_real_attach.dsl",
        &[Dylib {
            plugin_id: "bmux.prompted_actions",
            crate_dir: "plugins/prompted-actions-plugin",
            component: "frontend",
        }],
    );
    assert!(
        pass,
        "the dynamic prompted action should dispatch: {json:#}"
    );
}

#[test]
fn dynamic_cluster_launches_report_after_their_command() {
    let (json, pass) = run_with_dylibs(
        "cluster_up_real_attach.dsl",
        &[Dylib {
            plugin_id: "bmux.cluster",
            crate_dir: "plugins/cluster-plugin",
            // The attachment keeps this library as its instance for
            // `cluster-up` and `cluster-pane-retry`, whose launches outlive
            // their command: they reach the server through the command's
            // captured async route, which the library captures inside the
            // command's callback entry, and report through the attachment's
            // action port.
            component: "frontend",
        }],
    );
    assert!(
        pass,
        "dynamic cluster launches should start on the kept instance and report after their command returns: {json:#}"
    );
}

#[test]
fn dynamic_tab_bar_and_sidebar_present_in_the_attachment() {
    let (json, pass) = run_with_dylibs(
        "kept_presentations_real_attach.dsl",
        &[
            Dylib {
                plugin_id: "bmux.tab_bar",
                crate_dir: "plugins/tab-bar-plugin",
                // The attachment keeps this library for its tab bar, which
                // publishes through its attach presentation port and takes
                // the attachment's input through the presentation point; the
                // server serves status items and toasts from its own copy.
                component: "backend",
            },
            Dylib {
                plugin_id: "bmux.sidebar",
                crate_dir: "plugins/sidebar-plugin",
                component: "frontend",
            },
        ],
    );
    assert!(
        pass,
        "the dynamic tab bar and sidebar should present in the attachment: {json:#}"
    );
}
