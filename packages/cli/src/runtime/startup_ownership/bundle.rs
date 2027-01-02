//! What a managed companion checks of the bundle it was started from, on the systems where it
//! proves itself by its files: that the manifest beside it is the selected one, that every
//! listed file holds the listed bytes, and that the listed companion is the program running.
//!
//! How a file is opened, and what tells it from another, is the system's own part.
use std::collections::BTreeSet;
// Native only: no simulated launch is managed.
use std::fs::File;
use std::path::{Component, Path, PathBuf};

use bmux_error::{Context as _, Result, ensure};
use serde::{Deserialize, Serialize};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    schema_version: u32,
    compatibility_id: String,
    target: String,
    artifacts: Vec<Artifact>,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Artifact {
    role: String,
    path: PathBuf,
    sha256: String,
    /// What lets Bterm read a large file faster (schema 2). Here every file is hashed as
    /// a whole, and this only carried into the manifest's digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pieces: Option<Pieces>,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Pieces {
    bytes: u64,
    count: u64,
    length: u64,
    sha256: Vec<String>,
}

/// What the launcher says it selected.
pub(super) struct Selected {
    /// The digest the running program must have.
    pub(super) executable: String,
    identity: serde_json::Value,
}

impl Selected {
    pub(super) fn from_environment() -> Result<Self> {
        let executable = switchy_env::var("BMUX_MANAGED_EXECUTABLE_SHA256")
            .context("managed launch requires verified executable SHA-256 evidence")?;
        let identity: serde_json::Value =
            serde_json::from_str(&switchy_env::var("BMUX_MANAGED_TARGET_IDENTITY")?)?;
        ensure!(
            identity["companion_sha256"].as_str() == Some(executable.as_str()),
            "managed executable claim differs from selected target"
        );
        Ok(Self {
            executable,
            identity,
        })
    }

    /// Check the bundle in `root`, built for `target`, whose companion must be the program
    /// that `running` identifies.
    pub(super) fn verify_bundle<I: PartialEq>(
        &self,
        root: &Path,
        target: &str,
        running: &I,
        open: impl Fn(&Path) -> Result<File>,
        identify: impl Fn(&File) -> Result<I>,
    ) -> Result<()> {
        let manifest: Manifest = serde_json::from_reader(open(&root.join("bterm-bundle.json"))?)?;
        ensure!(
            matches!(manifest.schema_version, 1 | 2)
                && manifest.compatibility_id == "bterm-bmux-v1"
                && manifest.target == target,
            "unsupported managed bundle contract"
        );
        let artifact_set = hex_digest(&switchy_digest::sha256(serde_json::to_vec(&manifest)?));
        ensure!(
            self.identity["artifact_set_sha256"].as_str() == Some(artifact_set.as_str()),
            "managed bundle manifest differs from selected target"
        );
        let mut paths = BTreeSet::new();
        let mut companions = 0;
        let mut frontends = 0;
        for artifact in &manifest.artifacts {
            ensure!(
                !artifact.path.as_os_str().is_empty()
                    && artifact
                        .path
                        .components()
                        .all(|part| matches!(part, Component::Normal(_)))
                    && paths.insert(&artifact.path),
                "invalid or duplicate managed bundle artifact path"
            );
            let path = switchy_fs::sync::canonicalize(root.join(&artifact.path))?;
            ensure!(
                path.starts_with(root),
                "managed bundle artifact escapes its root"
            );
            let file = open(&path)?;
            ensure!(
                hash(file.try_clone()?)? == artifact.sha256,
                "managed bundle artifact digest mismatch"
            );
            if artifact.role == "companion" {
                companions += 1;
                ensure!(
                    identify(&file)? == *running && artifact.sha256 == self.executable,
                    "manifest companion is not the executing immutable image"
                );
            }
            if artifact.role == "frontend" {
                frontends += 1;
            }
        }
        ensure!(
            companions == 1 && frontends == 1,
            "managed bundle requires exactly one companion and frontend"
        );
        Ok(())
    }
}

/// The digest of `file`'s bytes, read once per build rather than on every managed start.
///
/// Where a digest is remembered (not on Windows), it is keyed on the file's full identity
/// (device, inode, size, mode, owner, modification and status-change times) in a directory
/// only this user can write, and any difference reads the file again. Every caller still
/// compares it with the digest it expects, so a remembered answer attests the same bytes a
/// fresh one would.
pub(super) fn hash(mut file: File) -> Result<String> {
    bmux_plugin::opened_executable_sha256(&mut file).map_err(bmux_error::Error::msg)
}

fn hex_digest(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut result = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(&mut result, "{byte:02x}").expect("writing into String cannot fail");
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_encoding_is_lowercase_full_width() {
        assert_eq!(hex_digest(&[0, 15, 16, 255]), "000f10ff");
        assert_eq!(
            hex_digest(&switchy_digest::sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
