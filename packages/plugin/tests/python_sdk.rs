//! The Python SDK's own tests (`packages/plugin-ui-python/tests`), which need
//! nothing but Python.
#![cfg(unix)]

use std::path::Path;
use std::process::Command;

#[test]
fn the_python_sdk_passes_its_tests() {
    let sdk = Path::new(env!("CARGO_MANIFEST_DIR")).join("../plugin-ui-python");
    let output = Command::new("python3")
        .args(["-B", "-m", "unittest", "discover", "-s", "tests"])
        .current_dir(&sdk)
        .output()
        .expect("run python3");
    let report = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{report}");
    assert!(
        report.contains("Ran ") && !report.contains("Ran 0 tests"),
        "{report}"
    );
}
