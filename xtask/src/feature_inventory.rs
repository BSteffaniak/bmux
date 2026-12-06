//! The feature inventory (`xtask/spec/feature-inventory-v1.json`): which
//! tests and differential oracles cover each feature, and on which platforms.
//!
//! Every reference is checked against `cargo metadata`, so the inventory
//! cannot name a crate, test target, fuzz target or simulation that does not
//! exist. Oracles carry their run command, so `cargo xtask run-oracles` runs
//! them from here instead of CI listing them a second time.

use crate::artifacts::{Result, error};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const SPEC: &str = "xtask/spec/feature-inventory-v1.json";
const SPEC_VERSION: u32 = 1;
/// Standalone workspaces the inventory can point into.
const FUZZ_MANIFEST: &str = "fuzz/Cargo.toml";
const SIMULATION_MANIFEST: &str = "simulation/Cargo.toml";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FeatureInventory {
    version: u32,
    features: Vec<FeatureEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FeatureEntry {
    name: String,
    #[serde(rename = "crate")]
    crate_name: String,
    tests: Vec<TestRef>,
    #[serde(default)]
    oracles: Vec<Oracle>,
    platforms: BTreeMap<Platform, Status>,
}

/// One automated check of a feature.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum TestRef {
    /// An integration test target: `cargo nextest run -p PACKAGE --test TEST`.
    Nextest(NextestTarget),
    /// The unit tests of a package's library.
    Unit(String),
    /// A cargo-fuzz target in `fuzz/`.
    Fuzz(String),
    /// A deterministic simulation: `cargo sim NAME`.
    Simulation(String),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NextestTarget {
    package: String,
    test: String,
}

/// A differential oracle: compares bmux against a reference implementation,
/// run only where its tools are installed.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Oracle {
    name: String,
    run: OracleRun,
    /// Platforms CI runs this oracle on.
    platforms: BTreeSet<Platform>,
}

/// How an oracle runs.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum OracleRun {
    /// An ignored test target: `cargo nextest run -p PACKAGE --test TEST --run-ignored only`.
    Nextest(NextestTarget),
    /// An external conformance suite run by the PTY conformance host:
    /// `cargo run -p bmux_pty_conformance -- SUITE`, declared in
    /// `tools/pty-conformance/suites/SUITE.toml`.
    PtyConformance(String),
}

/// The package that runs [`OracleRun::PtyConformance`] suites.
const PTY_CONFORMANCE_PACKAGE: &str = "bmux_pty_conformance";

/// Where the PTY conformance suites are declared, relative to its package.
const PTY_CONFORMANCE_SUITES: &str = "suites";

impl OracleRun {
    fn check(&self, workspaces: &Workspaces) -> Option<String> {
        match self {
            Self::Nextest(target) => check_nextest(workspaces, target),
            Self::PtyConformance(suite) => {
                let Some(package) = workspaces.main.get(PTY_CONFORMANCE_PACKAGE) else {
                    return Some(format!("no workspace package {PTY_CONFORMANCE_PACKAGE}"));
                };
                let spec = package
                    .manifest_dir()
                    .join(PTY_CONFORMANCE_SUITES)
                    .join(format!("{suite}.toml"));
                (!spec.is_file()).then(|| format!("no PTY conformance suite {}", spec.display()))
            }
        }
    }

    fn command(&self, root: &Path) -> Command {
        let mut command = Command::new(cargo());
        command.current_dir(root);
        match self {
            Self::Nextest(target) => {
                command
                    // --no-capture so the oracle's case counts reach the log.
                    .args(["nextest", "run", "--run-ignored", "only", "--no-fail-fast"])
                    .arg("--no-capture")
                    .args(["--package", &target.package])
                    .args(["--test", &target.test]);
            }
            Self::PtyConformance(suite) => {
                command
                    .args(["run", "--package", PTY_CONFORMANCE_PACKAGE, "--"])
                    .arg(suite);
            }
        }
        command
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Platform {
    Linux,
    Macos,
    Windows,
}

const PLATFORMS: [Platform; 3] = [Platform::Linux, Platform::Macos, Platform::Windows];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    /// The feature's tests and every one of its oracles run here in CI.
    Verified,
    Partial,
    Planned,
    Unsupported,
}

/// The parts of `cargo metadata --no-deps` the checks need.
#[derive(Debug, Deserialize)]
struct Metadata {
    packages: Vec<Package>,
}

#[derive(Debug, Deserialize)]
struct Package {
    name: String,
    manifest_path: PathBuf,
    targets: Vec<Target>,
}

#[derive(Debug, Deserialize)]
struct Target {
    name: String,
    kind: Vec<String>,
    src_path: PathBuf,
}

impl Package {
    fn manifest_dir(&self) -> &Path {
        self.manifest_path.parent().unwrap_or(&self.manifest_path)
    }

    fn target(&self, kind: &str, name: &str) -> Option<&Target> {
        self.targets
            .iter()
            .find(|target| target.name == name && target.kind.iter().any(|k| k == kind))
    }

    /// The library target (`lib`, `rlib` or `cdylib` crate types).
    fn library(&self) -> Option<&Target> {
        self.targets.iter().find(|target| {
            target
                .kind
                .iter()
                .any(|kind| matches!(kind.as_str(), "lib" | "rlib" | "cdylib"))
        })
    }
}

/// Packages of the workspaces the inventory refers to, by name.
struct Workspaces {
    main: BTreeMap<String, Package>,
    fuzz: BTreeMap<String, Package>,
    simulation: BTreeMap<String, Package>,
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask lives under workspace root")
        .to_path_buf()
}

fn cargo() -> std::ffi::OsString {
    std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into())
}

fn packages(root: &Path, manifest: &str) -> Result<BTreeMap<String, Package>> {
    let output = Command::new(cargo())
        .current_dir(root)
        .args([
            "metadata",
            "--no-deps",
            "--format-version",
            "1",
            "--manifest-path",
        ])
        .arg(root.join(manifest))
        .output()
        .map_err(|err| error(format!("cannot run cargo metadata: {err}")))?;
    if !output.status.success() {
        return Err(error(format!(
            "cargo metadata for {manifest} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    let metadata: Metadata = serde_json::from_slice(&output.stdout)
        .map_err(|err| error(format!("cannot parse cargo metadata for {manifest}: {err}")))?;
    Ok(metadata
        .packages
        .into_iter()
        .map(|package| (package.name.clone(), package))
        .collect())
}

fn load(root: &Path) -> Result<FeatureInventory> {
    let path = root.join(SPEC);
    let raw = fs::read_to_string(&path)
        .map_err(|err| error(format!("cannot read {}: {err}", path.display())))?;
    let inventory: FeatureInventory = serde_json::from_str(&raw)
        .map_err(|err| error(format!("cannot parse {}: {err}", path.display())))?;
    if inventory.version != SPEC_VERSION {
        return Err(error(format!(
            "unsupported feature inventory version {}",
            inventory.version
        )));
    }
    Ok(inventory)
}

/// Whether any Rust file under `dir` declares a test.
fn has_unit_test(dir: &Path) -> bool {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .any(|entry| {
            let path = entry.path();
            if path.is_dir() {
                has_unit_test(&path)
            } else {
                path.extension().is_some_and(|ext| ext == "rs")
                    && fs::read_to_string(&path).is_ok_and(|text| text.contains("#[test]"))
            }
        })
}

fn check_nextest(workspaces: &Workspaces, target: &NextestTarget) -> Option<String> {
    let Some(package) = workspaces.main.get(&target.package) else {
        return Some(format!("no workspace package {}", target.package));
    };
    package
        .target("test", &target.test)
        .is_none()
        .then(|| format!("{} has no test target {}", target.package, target.test))
}

fn check_test(workspaces: &Workspaces, test: &TestRef) -> Option<String> {
    match test {
        TestRef::Nextest(target) => check_nextest(workspaces, target),
        TestRef::Unit(name) => match workspaces.main.get(name).map(Package::library) {
            None => Some(format!("no workspace package {name}")),
            Some(None) => Some(format!("{name} has no library")),
            Some(Some(library)) => {
                let src = library.src_path.parent().unwrap_or(&library.src_path);
                (!has_unit_test(src)).then(|| format!("{name}'s library has no #[test]"))
            }
        },
        TestRef::Fuzz(name) => workspaces
            .fuzz
            .values()
            .all(|package| package.target("bin", name).is_none())
            .then(|| format!("no fuzz target {name} in {FUZZ_MANIFEST}")),
        TestRef::Simulation(name) => (!workspaces.simulation.contains_key(name))
            .then(|| format!("no simulation {name} in {SIMULATION_MANIFEST}")),
    }
}

fn check_feature(workspaces: &Workspaces, feature: &FeatureEntry) -> Vec<String> {
    let mut problems = Vec::new();
    if !workspaces.main.contains_key(&feature.crate_name) {
        problems.push(format!("no workspace package {}", feature.crate_name));
    }
    if feature.tests.is_empty() {
        problems.push("lists no tests".to_owned());
    }
    problems.extend(
        feature
            .tests
            .iter()
            .filter_map(|test| check_test(workspaces, test)),
    );
    for oracle in &feature.oracles {
        problems.extend(oracle.run.check(workspaces));
    }
    for platform in PLATFORMS {
        match feature.platforms.get(&platform) {
            None => problems.push(format!("has no {platform:?} status")),
            Some(Status::Verified) => problems.extend(
                feature
                    .oracles
                    .iter()
                    .filter(|oracle| !oracle.platforms.contains(&platform))
                    .map(|oracle| {
                        format!(
                            "claims {platform:?} verified, but oracle {} does not run there",
                            oracle.name
                        )
                    }),
            ),
            Some(_) => {}
        }
    }
    problems
}

fn check(inventory: &FeatureInventory, workspaces: &Workspaces) -> Vec<String> {
    let mut problems = Vec::new();
    let mut names = BTreeSet::new();
    let mut oracle_names = BTreeSet::new();
    if inventory.features.is_empty() {
        problems.push("the inventory lists no features".to_owned());
    }
    for feature in &inventory.features {
        if !names.insert(feature.name.as_str()) {
            problems.push(format!("duplicate feature {}", feature.name));
        }
        for oracle in &feature.oracles {
            if !oracle_names.insert(oracle.name.as_str()) {
                problems.push(format!("duplicate oracle {}", oracle.name));
            }
        }
        problems.extend(
            check_feature(workspaces, feature)
                .into_iter()
                .map(|problem| format!("{}: {problem}", feature.name)),
        );
    }
    problems
}

/// `cargo xtask verify-inventory`.
pub fn verify_inventory() -> Result<()> {
    let root = workspace_root();
    let inventory = load(&root)?;
    let workspaces = Workspaces {
        main: packages(&root, "Cargo.toml")?,
        fuzz: packages(&root, FUZZ_MANIFEST)?,
        simulation: packages(&root, SIMULATION_MANIFEST)?,
    };
    let problems = check(&inventory, &workspaces);
    if !problems.is_empty() {
        return Err(error(format!(
            "feature inventory verification failed:\n{}",
            problems.join("\n")
        )));
    }
    println!(
        "feature-inventory=ok features={} tests={} oracles={}",
        inventory.features.len(),
        inventory
            .features
            .iter()
            .map(|f| f.tests.len())
            .sum::<usize>(),
        inventory
            .features
            .iter()
            .map(|f| f.oracles.len())
            .sum::<usize>()
    );
    Ok(())
}

/// `cargo xtask run-oracles [NAME...]`: run the named oracles (every one when
/// none is named), each the way its [`OracleRun`] declares.
pub fn run_oracles(selected: &[String]) -> Result<()> {
    let root = workspace_root();
    let inventory = load(&root)?;
    let oracles: Vec<&Oracle> = inventory
        .features
        .iter()
        .flat_map(|feature| &feature.oracles)
        .filter(|oracle| selected.is_empty() || selected.contains(&oracle.name))
        .collect();
    if let Some(unknown) = selected
        .iter()
        .find(|name| !oracles.iter().any(|oracle| &oracle.name == *name))
    {
        return Err(error(format!("no oracle named {unknown} in {SPEC}")));
    }
    let mut failed = Vec::new();
    for oracle in oracles {
        println!("== oracle {}", oracle.name);
        let status = oracle
            .run
            .command(&root)
            .status()
            .map_err(|err| error(format!("cannot run oracle {}: {err}", oracle.name)))?;
        if !status.success() {
            failed.push(oracle.name.as_str());
        }
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(error(format!("oracles failed: {}", failed.join(", "))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn package(name: &str, targets: &[(&str, &str)]) -> (String, Package) {
        let targets = targets
            .iter()
            .map(|(kind, target)| Target {
                name: (*target).to_owned(),
                kind: vec![(*kind).to_owned()],
                src_path: PathBuf::from(format!("{target}.rs")),
            })
            .collect();
        (
            name.to_owned(),
            Package {
                name: name.to_owned(),
                manifest_path: PathBuf::from(format!("{name}/Cargo.toml")),
                targets,
            },
        )
    }

    fn workspaces() -> Workspaces {
        Workspaces {
            main: [package(
                "grid",
                &[("lib", "grid"), ("test", "fuzz"), ("test", "oracle")],
            )]
            .into_iter()
            .collect(),
            fuzz: [package("fuzz", &[("bin", "stream")])]
                .into_iter()
                .collect(),
            simulation: [package("pty", &[("bin", "pty")])].into_iter().collect(),
        }
    }

    fn feature(json: &str) -> FeatureEntry {
        serde_json::from_str(json).expect("feature parses")
    }

    const FEATURE: &str = r#"{
        "name": "grid", "crate": "grid",
        "tests": [
            {"nextest": {"package": "grid", "test": "fuzz"}},
            {"fuzz": "stream"},
            {"simulation": "pty"}
        ],
        "oracles": [
            {"name": "o", "run": {"nextest": {"package": "grid", "test": "oracle"}}, "platforms": ["linux"]}
        ],
        "platforms": {"linux": "verified", "macos": "partial", "windows": "planned"}
    }"#;

    #[test]
    fn valid_feature_passes() {
        assert_eq!(
            check_feature(&workspaces(), &feature(FEATURE)),
            Vec::<String>::new()
        );
    }

    #[test]
    fn verified_platform_needs_every_oracle_there() {
        let json = FEATURE.replace(r#""macos": "partial""#, r#""macos": "verified""#);
        let problems = check_feature(&workspaces(), &feature(&json));
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("oracle o does not run there"));
    }

    #[test]
    fn unknown_references_are_reported() {
        let json = FEATURE
            .replace(r#""crate": "grid""#, r#""crate": "nope""#)
            .replace(r#""test": "fuzz""#, r#""test": "missing""#)
            .replace(r#"{"fuzz": "stream"}"#, r#"{"fuzz": "gone"}"#)
            .replace(r#"{"simulation": "pty"}"#, r#"{"simulation": "gone"}"#);
        let problems = check_feature(&workspaces(), &feature(&json));
        assert_eq!(problems.len(), 4, "{problems:?}");
    }

    #[test]
    fn pty_conformance_oracle_needs_its_package_and_suite() {
        let json = FEATURE.replace(
            r#"{"nextest": {"package": "grid", "test": "oracle"}}"#,
            r#"{"pty_conformance": "nope"}"#,
        );
        let problems = check_feature(&workspaces(), &feature(&json));
        assert_eq!(
            problems,
            [format!("no workspace package {PTY_CONFORMANCE_PACKAGE}")]
        );
    }

    #[test]
    fn missing_platform_is_reported() {
        let json = FEATURE.replace(r#", "windows": "planned""#, "");
        let problems = check_feature(&workspaces(), &feature(&json));
        assert_eq!(problems, ["has no Windows status"]);
    }

    #[test]
    fn unknown_status_or_field_is_rejected() {
        let status = FEATURE.replace(r#""planned""#, r#""maybe""#);
        assert!(serde_json::from_str::<FeatureEntry>(&status).is_err());
        let field = FEATURE.replace(r#""crate""#, r#""extra": 1, "crate""#);
        assert!(serde_json::from_str::<FeatureEntry>(&field).is_err());
    }
}
