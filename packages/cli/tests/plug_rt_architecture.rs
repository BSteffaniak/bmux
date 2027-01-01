//! One Tokio runtime per host process: plugin-side code never builds one.
//!
//! Plugin code reaches the host runtime through plug-rt
//! (`bmux_plugin_sdk::rt`). A plugin that still calls Tokio's runtime APIs
//! directly cannot run as a dynamic library, so it must declare
//! `bundled_only` and the dynamic loader refuses it with a typed error.
use std::path::{Path, PathBuf};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Production Rust sources under `dir`: test files, `tests/` directories and
/// trailing `mod tests` blocks are excluded.
fn production_sources(dir: &Path, out: &mut Vec<(PathBuf, String)>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if path.is_dir() {
            if name == "target" || name == "tests" || name.starts_with('.') {
                continue;
            }
            production_sources(&path, out);
        } else if name.ends_with(".rs")
            && name != "tests.rs"
            && !name.ends_with("_tests.rs")
            && let Ok(source) = std::fs::read_to_string(&path)
        {
            let production = source
                .split("\n#[cfg(test)]\nmod tests")
                .next()
                .unwrap_or(&source)
                .split("\nmod tests {")
                .next()
                .unwrap_or(&source)
                .to_string();
            out.push((path, production));
        }
    }
}

/// The BPDL package the plugin crate at `dir` implements, if any.
fn implemented_package(dir: &Path) -> Option<bmux_plugin_schema::ir::Package> {
    bmux_plugin_schema::workspace::implementation_package(dir)
        .unwrap_or_else(|error| panic!("{}: {error}", dir.display()))
}

/// Crates whose code is linked into plugins (bundled or dynamic).
fn plugin_side_crates() -> Vec<PathBuf> {
    let root = workspace_root();
    let mut crates = vec![
        root.join("packages/plugin-sdk"),
        root.join("packages/plugin-runtime"),
    ];
    for parent in ["plugins", "examples"] {
        let Ok(entries) = std::fs::read_dir(root.join(parent)) else {
            continue;
        };
        for entry in entries.flatten() {
            if implemented_package(&entry.path()).is_some() {
                crates.push(entry.path());
            }
        }
    }
    crates.sort();
    crates
}

const RUNTIME_CONSTRUCTION: [&str; 3] = [
    "Builder::new_current_thread(",
    "Builder::new_multi_thread(",
    "switchy_async::runtime::Runtime::new(",
];

/// Remaining legacy executors built by synchronous command and service bridges in
/// bundled-only plugins, with their exact counts. Every command now runs as an
/// async entry on plug-rt, so none remain; this list may never grow again.
const LEGACY_SYNC_COMMAND_EXECUTORS: [(&str, usize); 0] = [];

/// Runtimes that are not command or service executors: the pane runtime simulation's own
/// (built under the simulator, where it is the simulated run's runtime). Already present when
/// plugin runtimes were Tokio's, and not counted then, when only Tokio's were.
const SIMULATION_RUNTIMES: [(&str, usize); 1] =
    [("plugins/pane-runtime-plugin/src/runtime/simulation.rs", 1)];

/// plug-rt's own runtime for an image that runs `switchy_async` on its own Tokio backend
/// (`dylib-tokio`, and every Windows image): the host runs such an image's code on host
/// threads, where its separately linked Tokio has no runtime, so plug-rt starts one per image
/// and enters it with every scope (`rt::scope::own_tokio`). Not a command or service
/// executor, and plug-rt is the only place that may build it.
const PLUG_RT_IMAGE_RUNTIMES: [(&str, usize); 1] = [("packages/plugin-runtime/src/rt/scope.rs", 1)];

#[test]
fn plugin_code_never_builds_a_runtime() {
    let root = workspace_root();
    let mut observed: Vec<(String, usize)> = Vec::new();
    for krate in plugin_side_crates() {
        let mut sources = Vec::new();
        production_sources(&krate.join("src"), &mut sources);
        for (path, source) in sources {
            let count: usize = RUNTIME_CONSTRUCTION
                .iter()
                .map(|marker| source.matches(marker).count())
                .sum();
            if count > 0 {
                let relative = path
                    .strip_prefix(&root)
                    .unwrap_or(&path)
                    .display()
                    .to_string()
                    .replace('\\', "/")
                    .replace("../", "");
                observed.push((relative, count));
            }
        }
    }
    let mut allowed: Vec<(String, usize)> = LEGACY_SYNC_COMMAND_EXECUTORS
        .iter()
        .chain(&SIMULATION_RUNTIMES)
        .chain(&PLUG_RT_IMAGE_RUNTIMES)
        .map(|(path, count)| ((*path).to_string(), *count))
        .collect();
    observed.sort();
    allowed.sort();
    assert_eq!(
        observed, allowed,
        "plugin-side code must use plug-rt (bmux_plugin_sdk::rt) instead of building a Tokio \
         runtime; the legacy list may only shrink",
    );
}

/// Tokio APIs that need a runtime context in the calling image. Inside a
/// dynamic library they find none and panic.
const RUNTIME_BOUND_TOKIO: [&str; 10] = [
    "switchy_async::task::spawn(",
    "switchy_async::time::",
    "switchy_async::task::spawn",
    "switchy_async::task::block_in_place",
    "switchy_async::net::",
    "switchy_async::process::",
    "Handle::current()",
    "Handle::try_current()",
    "Builder::new_current_thread(",
    "Builder::new_multi_thread(",
];

#[test]
fn plugins_calling_tokio_runtime_apis_are_bundled_only() {
    let mut undeclared = Vec::new();
    for krate in plugin_side_crates() {
        let Some(package) = implemented_package(&krate) else {
            continue;
        };
        let declared = package
            .surface
            .component
            .is_some_and(|component| component.bundled_only.is_some());
        let mut sources = Vec::new();
        production_sources(&krate.join("src"), &mut sources);
        let uses_tokio_runtime = sources.iter().any(|(_, source)| {
            RUNTIME_BOUND_TOKIO
                .iter()
                .any(|marker| source.contains(marker))
        });
        if uses_tokio_runtime && !declared {
            undeclared.push(krate.display().to_string());
        }
    }
    assert!(
        undeclared.is_empty(),
        "plugins that call Tokio runtime APIs directly cannot load as dynamic libraries; port \
         them to plug-rt or declare `bundled-only \"<reason>\";` in their BPDL `component`: \
         {undeclared:#?}",
    );
}

/// Host IO is granted by the host, never by plugin code: a plugin's grant is
/// what it declared (`Declarations::host_io`), bound by the loader. Plugin-side
/// code (and libraries linked into plugins, such as the remote transport)
/// never builds a host IO grant of its own. Inside a dynamic plugin such a
/// grant would be inert anyway (opens go through the scope the host bound);
/// bundled, it would bypass the declaration.
#[test]
fn plugin_code_never_grants_itself_host_io() {
    const GRANTS: [&str; 3] = ["with_host_io(", "enter_host_scope", "host_scope("];
    let root = workspace_root();
    let mut crates = plugin_side_crates();
    crates.push(root.join("packages/remote-transport"));
    let mut granting = Vec::new();
    for krate in crates {
        // The runtime defines grants and the SDK carries declarations.
        if krate.ends_with("plugin-runtime") || krate.ends_with("plugin-sdk") {
            continue;
        }
        let mut sources = Vec::new();
        production_sources(&krate.join("src"), &mut sources);
        for (path, source) in sources {
            let tests = ["\n#[cfg(test)]", "\n#[cfg(all(test,"]
                .iter()
                .filter_map(|start| source.find(start))
                .min();
            let production = &source[..tests.unwrap_or(source.len())];
            if GRANTS.iter().any(|grant| production.contains(grant)) {
                granting.push(path.display().to_string());
            }
        }
    }
    assert!(
        granting.is_empty(),
        "plugin-side code must not build host IO grants; declare host IO instead: {granting:#?}"
    );
}

/// `rt::linked` is the runtime access of libraries linked into hosts as well
/// as plugins: bundled, it is the image's own runtime, with no host IO check.
/// Plugin code uses plug-rt itself (`rt::spawn`, `rt::net`), checked against
/// its declarations in both packaging modes.
#[test]
fn plugin_code_never_uses_linked_library_runtime_access() {
    let mut linked = Vec::new();
    for krate in plugin_side_crates() {
        if krate.ends_with("plugin-runtime") || krate.ends_with("plugin-sdk") {
            continue;
        }
        let mut sources = Vec::new();
        production_sources(&krate.join("src"), &mut sources);
        for (path, source) in sources {
            if source.contains("rt::linked") || source.contains("linked::net") {
                linked.push(path.display().to_string());
            }
        }
    }
    assert!(
        linked.is_empty(),
        "plugin code must use plug-rt (rt::spawn, rt::net), not rt::linked: {linked:#?}"
    );
}

/// Libraries a dynamic plugin links whose production code reaches the async
/// runtime only through `rt::linked` and `rt::time`, so they run inside a
/// dynamic library too.
const DYLIB_SAFE_LIBRARIES: [&str; 4] = [
    "packages/playbook",
    "packages/tui-runtime",
    "packages/web-host",
    "packages/presenter-runtime",
];

/// Their test-only sources: test modules, acceptance suites and the
/// deterministic program harness (a test runtime of its own).
const DYLIB_SAFE_TEST_SOURCES: [&str; 6] = [
    "packages/tui-runtime/src/testing.rs",
    "packages/tui-runtime/src/testing",
    "packages/tui-runtime/src/telemetry_bench.rs",
    "packages/web-host/src/acceptance.rs",
    "packages/web-host/src/auth_acceptance.rs",
    "packages/web-host/src/network_acceptance.rs",
];

#[test]
fn dylib_safe_libraries_never_call_the_runtime_of_their_image_directly() {
    const MARKERS: [&str; 12] = [
        "tokio::spawn(",
        "tokio::task::spawn",
        "tokio::time::",
        "tokio::net::",
        "tokio::process::",
        "tokio::signal::",
        "switchy_async::task::spawn",
        "switchy_async::time::",
        "switchy_async::net::",
        "switchy_async::process::",
        "Handle::current()",
        "block_in_place",
    ];
    let root = workspace_root();
    let skipped: Vec<PathBuf> = DYLIB_SAFE_TEST_SOURCES
        .iter()
        .map(|path| root.join(path))
        .collect();
    let mut direct = Vec::new();
    for library in DYLIB_SAFE_LIBRARIES {
        let mut sources = Vec::new();
        production_sources(&root.join(library).join("src"), &mut sources);
        for (path, source) in sources {
            if skipped.iter().any(|skip| path.starts_with(skip)) {
                continue;
            }
            // Inline test modules follow the production code.
            let production = source.split("\n#[cfg(test)]\n").next().unwrap_or(&source);
            for marker in MARKERS {
                if production.contains(marker) {
                    direct.push(format!("{}: {marker}", path.display()));
                }
            }
        }
    }
    assert!(
        direct.is_empty(),
        "libraries linked into dynamic plugins reach the runtime through rt::linked and \
         rt::time, never their image's runtime directly: {direct:#?}"
    );
}
