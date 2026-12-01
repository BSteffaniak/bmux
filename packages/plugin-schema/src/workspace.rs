//! Plugin manifests generated from a source tree, without building plugins.
//!
//! Tools and tests that inspect plugins from files alone (CLI rebuilds,
//! architecture guardrails, ownership audits) use this module to find the
//! BPDL package a plugin crate implements and to generate its manifest
//! exactly as `schema!`/`plugin_manifest!` do at compile time.
//!
//! A plugin crate implements the package that declares a `component` in its
//! own `bpdl/` directory or, when the package lives in a contract crate, in
//! the sibling `<crate>-api/bpdl/` directory. Such a contract crate itself
//! implements nothing.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::ir::{Package, PackageSet};
use crate::manifest::Release;

/// Why a source-tree manifest could not be produced.
#[derive(Debug, switchy_error_derive::Error)]
pub enum WorkspaceError {
    #[error("failed to read {}: {message}", path.display())]
    Read { path: PathBuf, message: String },
    #[error("{}: {source}", path.display())]
    Schema {
        path: PathBuf,
        #[source]
        source: crate::Error,
    },
    #[error("{}: {message}", path.display())]
    Cargo { path: PathBuf, message: String },
}

fn read(path: &Path) -> Result<String, WorkspaceError> {
    fs::read_to_string(path).map_err(|error| WorkspaceError::Read {
        path: path.to_path_buf(),
        message: error.to_string(),
    })
}

fn subdirectories(dir: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_dir()
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| !name.starts_with('.') && name != "target")
        })
        .collect();
    dirs.sort();
    dirs
}

/// The packages declared by `crate_dir/bpdl/*.bpdl`, in file order.
///
/// # Errors
///
/// Returns an error when a schema cannot be read or does not compile.
pub fn crate_packages(crate_dir: &Path) -> Result<Vec<Package>, WorkspaceError> {
    let mut files: Vec<PathBuf> = fs::read_dir(crate_dir.join("bpdl"))
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("bpdl"))
        .collect();
    files.sort();
    files
        .into_iter()
        .map(|path| {
            let schema = crate::compile(&read(&path)?)
                .map_err(|source| WorkspaceError::Schema { path, source })?;
            Ok(crate::ir::lower(&schema))
        })
        .collect()
}

/// Every BPDL package under `root/<group>/<crate>/bpdl/`, keyed by id.
///
/// # Errors
///
/// Returns an error when a schema cannot be read or does not compile.
pub fn packages(root: &Path) -> Result<BTreeMap<String, Package>, WorkspaceError> {
    let mut packages = BTreeMap::new();
    for group in subdirectories(root) {
        for krate in subdirectories(&group) {
            for package in crate_packages(&krate)? {
                packages.insert(package.id.clone(), package);
            }
        }
    }
    Ok(packages)
}

fn with_component(packages: Vec<Package>) -> Option<Package> {
    packages
        .into_iter()
        .find(|package| package.surface.component.is_some())
}

/// The package the plugin crate at `crate_dir` implements, if any.
///
/// # Errors
///
/// Returns an error when a candidate schema does not compile.
pub fn implementation_package(crate_dir: &Path) -> Result<Option<Package>, WorkspaceError> {
    let Some(name) = crate_dir.file_name().and_then(|name| name.to_str()) else {
        return Ok(None);
    };
    // A contract crate next to its implementation implements nothing.
    if name.strip_suffix("-api").is_some_and(|implementation| {
        crate_dir
            .with_file_name(implementation)
            .join("Cargo.toml")
            .is_file()
    }) {
        return Ok(None);
    }
    if let Some(package) = with_component(crate_packages(crate_dir)?) {
        return Ok(Some(package));
    }
    Ok(with_component(crate_packages(
        &crate_dir.with_file_name(format!("{name}-api")),
    )?))
}

fn cargo_table(path: &Path) -> Result<bmux_toml::Table, WorkspaceError> {
    bmux_toml::from_str(&read(path)?).map_err(|error| WorkspaceError::Cargo {
        path: path.to_path_buf(),
        message: error.to_string(),
    })
}

/// The Cargo package version of the crate at `crate_dir`, resolving
/// `version.workspace = true` through the enclosing workspace.
///
/// # Errors
///
/// Returns an error when a manifest cannot be read or names no version.
pub fn crate_version(crate_dir: &Path) -> Result<String, WorkspaceError> {
    let manifest = crate_dir.join("Cargo.toml");
    let table = cargo_table(&manifest)?;
    let missing = |path: &Path| WorkspaceError::Cargo {
        path: path.to_path_buf(),
        message: "no package version".into(),
    };
    match table
        .get("package")
        .and_then(|package| package.get("version"))
    {
        Some(bmux_toml::Value::String(version)) => Ok(version.clone()),
        Some(bmux_toml::Value::Table(inherit))
            if inherit.get("workspace").and_then(bmux_toml::Value::as_bool) == Some(true) =>
        {
            for dir in crate_dir.ancestors().skip(1) {
                let candidate = dir.join("Cargo.toml");
                if !candidate.is_file() {
                    continue;
                }
                let workspace = cargo_table(&candidate)?;
                if let Some(workspace) = workspace.get("workspace") {
                    return workspace
                        .get("package")
                        .and_then(|package| package.get("version"))
                        .and_then(bmux_toml::Value::as_str)
                        .map(str::to_string)
                        .ok_or_else(|| missing(&candidate));
                }
            }
            Err(missing(&manifest))
        }
        _ => Err(missing(&manifest)),
    }
}

/// The manifest TOML the plugin crate at `crate_dir` embeds, generated
/// from `packages` (every package its world may import), or `None` when
/// the crate implements no BPDL plugin package.
///
/// # Errors
///
/// Returns an error when the package, its imports or the crate version
/// cannot be resolved.
pub fn crate_manifest(
    crate_dir: &Path,
    packages: &BTreeMap<String, Package>,
) -> Result<Option<String>, WorkspaceError> {
    let Some(package) = implementation_package(crate_dir)? else {
        return Ok(None);
    };
    let mut set = PackageSet::new();
    for other in packages.values() {
        set.insert(other.clone());
    }
    let release = Release {
        version: crate_version(crate_dir)?,
    };
    crate::manifest::generate(&set, &package, &release)
        .map(Some)
        .map_err(|source| WorkspaceError::Schema {
            path: crate_dir.to_path_buf(),
            source,
        })
}
