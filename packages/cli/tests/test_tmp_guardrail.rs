//! Test fixtures create their directories under `bmux_test_tmp::root()`, which honours
//! `BMUX_TEST_TMP_ROOT`, never under a hard-coded `/tmp`.
//!
//! A fixture server's tree holds a retained copy of the bmux executable (over a
//! gigabyte for a debug build), hard-linked only when the tree shares a volume with
//! the run's executable digest cache. Fixtures that wrote straight to `/tmp` while the
//! run used `BMUX_TEST_TMP_ROOT` therefore copied it per test onto the system volume
//! and filled it.
//!
//! Two rules, over every crate's test code:
//! - no test code names `/tmp` or `/private/tmp` as a directory to create things in;
//! - the server and terminal fixtures (`packages/cli/tests`, `packages/bterm/tests`)
//!   never call `std::env::temp_dir()` for a fixture root. Elsewhere it is nextest's
//!   per-test `TMPDIR`, which `scripts/nextest-test-tmpdir.sh` already places under
//!   `BMUX_TEST_TMP_ROOT`; these fixtures' trees must land on the volume the run
//!   selected whichever way the tests run.
use std::path::{Path, PathBuf};

/// Test code that must use the system's `/tmp` itself, and why.
const ALLOWED_SYSTEM_TMP: &[(&str, &str)] = &[
    (
        "packages/config/src/artifact_approval/tests.rs",
        "asserts that /tmp, a macOS system alias of /private/tmp, is an accepted root",
    ),
    (
        "plugins/pane-runtime-plugin/src/runtime/reservations.rs",
        "asserts that /tmp, a macOS system alias of /private/tmp, is an accepted root",
    ),
];

/// Fixture trees whose directories must come from `bmux_test_tmp::root()`.
const FIXTURE_TREES: &[&str] = &["packages/cli/tests", "packages/bterm/tests"];

/// Top-level directories holding the workspace's crates.
const SCANNED: &[&str] = &["packages", "plugins", "examples", "xtask"];

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("workspace root")
}

fn rust_files(directory: &Path, files: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            if name != "target" && name != "node_modules" && !name.starts_with('.') {
                rust_files(&path, files);
            }
        } else if file_type.is_file() && name.ends_with(".rs") {
            files.push(path);
        }
    }
}

/// Whether the whole file is test code: integration tests, benches, and test modules
/// kept in their own files.
fn is_test_file(relative: &str) -> bool {
    let name = relative.rsplit('/').next().unwrap_or(relative);
    relative.contains("/tests/")
        || relative.contains("/benches/")
        || name == "tests.rs"
        || name.ends_with("_tests.rs")
}

/// Whether `line` is a `#[cfg(...)]` attribute selecting test builds.
fn is_test_cfg(line: &str) -> bool {
    let line = line.trim();
    line.starts_with("#[cfg(")
        && !line.contains("not(test")
        && (line.contains("(test") || line.contains(" test"))
}

/// The 1-based line number where a file's inline test module starts (a test `cfg`
/// attribute on a `mod`), or `None` when it has none. Everything after it counts as
/// test code: test modules close their files.
fn test_module_start(lines: &[&str]) -> Option<usize> {
    for (index, line) in lines.iter().enumerate() {
        if !is_test_cfg(line) {
            continue;
        }
        let item = lines[index + 1..]
            .iter()
            .map(|line| line.trim())
            .find(|line| !line.starts_with("#[") && !line.starts_with("//"));
        // `mod tests;` names a file of its own, which `is_test_file` covers.
        if item.is_some_and(|item| {
            (item.starts_with("mod ") || item.starts_with("pub mod ")) && item.ends_with('{')
        }) {
            return Some(index + 1);
        }
    }
    None
}

/// Spellings that make `/tmp` (or `/private/tmp`) the parent of something created.
fn system_tmp_roots() -> Vec<String> {
    let mut patterns = Vec::new();
    for root in ["/tmp", "/private/tmp"] {
        patterns.push(format!("from(\"{root}\""));
        patterns.push(format!("new(\"{root}\""));
        patterns.push(format!("_in(\"{root}\""));
        patterns.push(format!(", \"{root}\")"));
        patterns.push(format!("format!(\"{root}/"));
    }
    patterns
}

#[test]
fn test_fixtures_create_directories_under_the_test_tmp_root() {
    let root = workspace_root();
    let this_file = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/test_tmp_guardrail.rs");
    let mut files = Vec::new();
    for top in SCANNED {
        rust_files(&root.join(top), &mut files);
    }
    files.sort();
    assert!(
        files.len() > 100,
        "the scan found only {} Rust files under {}",
        files.len(),
        root.display()
    );
    let system_tmp = system_tmp_roots();
    let temp_dir_call = format!("env::{}()", "temp_dir");
    let mut violations = Vec::new();
    let mut allowed_used = vec![false; ALLOWED_SYSTEM_TMP.len()];
    for path in &files {
        if path.canonicalize().ok().as_deref() == this_file.canonicalize().ok().as_deref() {
            continue;
        }
        let relative = path
            .strip_prefix(&root)
            .expect("scanned file under the workspace")
            .to_string_lossy()
            .replace('\\', "/");
        let Ok(source) = std::fs::read_to_string(path) else {
            continue;
        };
        let lines: Vec<&str> = source.lines().collect();
        let first_test_line = if is_test_file(&relative) {
            Some(1)
        } else {
            test_module_start(&lines)
        };
        let Some(first_test_line) = first_test_line else {
            continue;
        };
        let fixture_tree = FIXTURE_TREES
            .iter()
            .any(|tree| relative.starts_with(&format!("{tree}/")));
        for (index, line) in lines.iter().enumerate().skip(first_test_line - 1) {
            let code = line.trim_start();
            if code.starts_with("//") {
                continue;
            }
            let number = index + 1;
            if system_tmp
                .iter()
                .any(|pattern| line.contains(pattern.as_str()))
            {
                match ALLOWED_SYSTEM_TMP
                    .iter()
                    .position(|(allowed, _)| *allowed == relative)
                {
                    Some(position) => allowed_used[position] = true,
                    None => violations.push(format!(
                        "{relative}:{number}: creates under the system /tmp; use bmux_test_tmp::root()\n    {}",
                        line.trim()
                    )),
                }
            }
            if fixture_tree && line.contains(&temp_dir_call) {
                violations.push(format!(
                    "{relative}:{number}: fixture root from the platform temporary directory; use bmux_test_tmp::root()\n    {}",
                    line.trim()
                ));
            }
        }
    }
    for ((path, reason), used) in ALLOWED_SYSTEM_TMP.iter().zip(allowed_used) {
        if !used {
            violations.push(format!(
                "{path}: allowed to use the system /tmp ({reason}) but no longer does; remove it from ALLOWED_SYSTEM_TMP"
            ));
        }
    }
    assert!(
        violations.is_empty(),
        "test code bypasses BMUX_TEST_TMP_ROOT (packages/test-tmp):\n{}",
        violations.join("\n")
    );
}

#[test]
fn guardrail_recognizes_test_code_and_system_tmp_roots() {
    assert!(is_test_file("packages/cli/tests/support/mod.rs"));
    assert!(is_test_file(
        "packages/config/src/application/snapshot_tests.rs"
    ));
    assert!(!is_test_file("packages/cli/src/runtime/plugin_kernel.rs"));
    let lines = [
        "fn product() {}",
        "#[cfg(test)]",
        "fn helper() {}",
        "#[cfg(all(test, unix))]",
        "#[allow(dead_code)]",
        "mod tests {",
    ];
    assert_eq!(test_module_start(&lines), Some(4));
    assert_eq!(test_module_start(&["#[cfg(test)]", "mod tests;"]), None);
    assert!(!is_test_cfg("#[cfg(feature = \"test-util\")]"));
    assert!(!is_test_cfg("#[cfg(not(test))]"));
    let patterns = system_tmp_roots();
    let hits = |line: &str| {
        patterns
            .iter()
            .any(|pattern| line.contains(pattern.as_str()))
    };
    let quote = '"';
    assert!(hits(&format!("PathBuf::from({quote}/tmp{quote})")));
    assert!(hits(&format!(".tempdir_in({quote}/private/tmp{quote})")));
    assert!(hits(&format!(
        "with_prefix_in({quote}x-{quote}, {quote}/tmp{quote})"
    )));
    assert!(hits(&format!("format!({quote}/tmp/bp-{{id}}{quote})")));
    assert!(!hits(&format!(
        "PathBuf::from({quote}/tmp/not-created{quote})"
    )));
    assert!(!hits(&format!("cwd: {quote}/tmp{quote}.to_string()")));
}

#[cfg(unix)]
#[test]
fn nextest_setup_stops_for_a_group_or_world_writable_umask() {
    let script = workspace_root().join("scripts/nextest-test-tmpdir.sh");
    let root = bmux_test_tmp::scratch_dir("nextest-setup-guard");
    let env_file = root.join("nextest.env");
    let run = |umask: &str, target_dir: Option<&str>| {
        let mut command = std::process::Command::new("sh");
        command
            .arg("-c")
            .arg("umask \"$1\" && exec \"$2\"")
            .arg("sh")
            .arg(umask)
            .arg(&script)
            .env("NEXTEST_ENV", &env_file)
            .env("BMUX_TEST_TMP_ROOT", &root);
        match target_dir {
            Some(dir) => command.env("CARGO_TARGET_DIR", dir),
            None => command.env_remove("CARGO_TARGET_DIR"),
        };
        command.output().expect("run nextest setup script")
    };
    for (umask, target_dir, expected_target) in [
        ("0002", None, "target"),
        ("0007", Some("/custom/target"), "/custom/target"),
        ("0020", None, "target"),
        ("0000", None, "target"),
    ] {
        let refused = run(umask, target_dir);
        assert!(
            !refused.status.success(),
            "setup accepted umask {umask}: {}",
            String::from_utf8_lossy(&refused.stderr)
        );
        assert!(refused.stdout.is_empty(), "unexpected stdout");
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert_eq!(stderr.lines().count(), 1, "one message: {stderr}");
        assert!(stderr.contains(&format!("umask {umask}")), "{stderr}");
        assert!(stderr.contains("umask 022"), "{stderr}");
        assert!(
            stderr.contains(&format!("chmod -R go-w {expected_target}")),
            "{stderr}"
        );
        assert!(!env_file.exists(), "refused run wrote NEXTEST_ENV");
    }

    for umask in ["0022", "0077"] {
        let _ = std::fs::remove_file(&env_file);
        let accepted = run(umask, None);
        assert!(
            accepted.status.success(),
            "setup refused umask {umask}: {}",
            String::from_utf8_lossy(&accepted.stderr)
        );
        let env = std::fs::read_to_string(&env_file).expect("setup wrote NEXTEST_ENV");
        assert!(env.contains("TMPDIR="), "{env}");
        assert!(env.contains("BMUX_EXECUTABLE_DIGEST_CACHE="), "{env}");
    }
}
