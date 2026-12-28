//! What `cargo metadata` tells of the simulation workspace.

use std::{path::Path, process::Command};

use crate::artifacts::{Result, error};

/// The simulation workspace's `cargo metadata`.
pub fn metadata(cargo: &std::ffi::OsStr, simulation: &Path) -> Result<serde_json::Value> {
    let output = Command::new(cargo)
        .current_dir(simulation)
        .args(["metadata", "--format-version", "1"])
        .output()?;
    if !output.status.success() {
        return Err(error(format!(
            "cargo metadata failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|e| error(format!("cargo metadata printed no JSON: {e}")))
}

/// The package `name` in `metadata`.
pub fn package<'a>(metadata: &'a serde_json::Value, name: &str) -> Option<&'a serde_json::Value> {
    metadata
        .get("packages")?
        .as_array()?
        .iter()
        .find(|package| package.get("name").and_then(serde_json::Value::as_str) == Some(name))
}

/// The name of the program of simulation `name`, which need not be the package's.
pub fn program(metadata: &serde_json::Value, name: &str) -> Result<String> {
    package(metadata, name)
        .and_then(|package| package.get("targets")?.as_array())
        .and_then(|targets| {
            targets.iter().find(|target| {
                target
                    .get("kind")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|kinds| kinds.contains(&"bin".into()))
            })
        })
        .and_then(|target| target.get("name")?.as_str())
        .map(str::to_owned)
        .ok_or_else(|| error(format!("simulation {name} has no program")))
}

#[cfg(test)]
mod tests {
    use super::program;

    #[test]
    fn a_program_may_have_another_name_than_its_package() {
        let metadata = serde_json::json!({ "packages": [
            { "name": "bmux", "targets": [
                { "name": "bmux", "kind": ["lib"] },
                { "name": "bmux-sim", "kind": ["bin"] },
            ] },
            { "name": "check", "targets": [{ "name": "check", "kind": ["lib"] }] },
        ] });
        assert_eq!(program(&metadata, "bmux").unwrap(), "bmux-sim");
        assert!(program(&metadata, "check").is_err());
        assert!(program(&metadata, "none").is_err());
    }
}
