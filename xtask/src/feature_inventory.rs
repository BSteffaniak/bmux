use crate::artifacts::{Result, error};
use serde::Deserialize;
use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Deserialize)]
struct FeatureInventory {
    version: u32,
    features: Vec<FeatureEntry>,
}

#[derive(Debug, Deserialize)]
struct FeatureEntry {
    name: String,
    #[serde(rename = "crate")]
    crate_name: String,
    tests: Vec<String>,
    oracles: Vec<String>,
    platforms: PlatformStatus,
}

#[derive(Debug, Deserialize)]
struct PlatformStatus {
    linux: String,
    macos: String,
    windows: String,
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask lives under workspace root")
        .to_path_buf()
}

fn validate_status(status: &str, feature: &str, platform: &str) -> Result<()> {
    match status {
        "verified" | "partial" | "planned" | "unsupported" => Ok(()),
        other => Err(error(format!(
            "feature '{feature}' has invalid {platform} status '{other}'"
        ))),
    }
}

pub fn verify_inventory() -> Result<()> {
    let root = workspace_root();
    let spec_path = root.join("xtask/spec/feature-inventory-v1.json");
    let raw = fs::read_to_string(&spec_path).map_err(|err| {
        error(format!(
            "failed to read feature inventory {}: {err}",
            spec_path.display()
        ))
    })?;
    let inventory: FeatureInventory = serde_json::from_str(&raw).map_err(|err| {
        error(format!(
            "failed to parse feature inventory {}: {err}",
            spec_path.display()
        ))
    })?;

    if inventory.version != 1 {
        return Err(error(format!(
            "unsupported feature inventory version {}",
            inventory.version
        )));
    }
    if inventory.features.is_empty() {
        return Err(error("feature inventory must contain at least one entry"));
    }

    let mut seen_names = BTreeSet::new();
    let mut missing_paths = Vec::new();

    for entry in &inventory.features {
        if entry.name.trim().is_empty() || entry.crate_name.trim().is_empty() {
            return Err(error("feature inventory entry has empty name or crate"));
        }
        if !seen_names.insert(entry.name.as_str()) {
            return Err(error(format!(
                "duplicate feature inventory entry: {}",
                entry.name
            )));
        }
        if entry.tests.is_empty() && entry.oracles.is_empty() {
            return Err(error(format!(
                "feature '{}' must reference at least one test or oracle path",
                entry.name
            )));
        }
        validate_status(&entry.platforms.linux, &entry.name, "linux")?;
        validate_status(&entry.platforms.macos, &entry.name, "macos")?;
        validate_status(&entry.platforms.windows, &entry.name, "windows")?;

        for rel in entry.tests.iter().chain(entry.oracles.iter()) {
            let full = root.join(rel);
            if !full.exists() {
                missing_paths.push(format!("{}: missing {rel}", entry.name));
            }
        }
    }

    if !missing_paths.is_empty() {
        return Err(error(format!(
            "feature inventory verification failed:\n{}",
            missing_paths.join("\n")
        )));
    }

    println!(
        "feature-inventory=ok features={} verified_paths={}",
        inventory.features.len(),
        inventory
            .features
            .iter()
            .map(|f| f.tests.len() + f.oracles.len())
            .sum::<usize>()
    );
    Ok(())
}
