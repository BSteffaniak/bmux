//! Explicit host-owned artifact approvals. Never merged with ordinary configuration.
//!
//! See `artifact_approval/README.md` for the versioned authority and storage contract.
use crate::ConfigPaths;
use serde::Deserialize;
use std::{
    collections::BTreeSet,
    io::Read,
    path::{Path, PathBuf},
};

pub const APPROVAL_FILE: &str = "trusted-plugin-artifacts.toml";
const MAX_BYTES: usize = 1024 * 1024;
const MAX_APPROVALS: usize = 128;

#[derive(Debug, switchy_error_derive::Error)]
pub enum ArtifactApprovalError {
    #[error("artifact approval I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid artifact approval document: {0}")]
    Parse(#[from] bmux_toml::Error),
    #[error("artifact approval authority rejected: {0}")]
    Invalid(String),
}

/// Generic observation labels, not execution authority or a grant.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactApproval {
    plugin_id: String,
    artifact_sha256: String,
    role: String,
    request_policy: String,
}
impl ArtifactApproval {
    #[must_use]
    pub fn plugin_id(&self) -> &str {
        &self.plugin_id
    }
    #[must_use]
    pub fn artifact_sha256(&self) -> &str {
        &self.artifact_sha256
    }
    #[must_use]
    pub fn role(&self) -> &str {
        &self.role
    }
    #[must_use]
    pub fn request_policy(&self) -> &str {
        &self.request_policy
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    schema_version: u32,
    runtime_dir: PathBuf,
    approvals: Vec<ArtifactApproval>,
}

/// Loaded only through protected host storage; not deserializable from plugin config.
#[derive(Debug)]
pub struct ArtifactApprovalStore {
    runtime_dir: PathBuf,
    approvals: Vec<ArtifactApproval>,
}
impl ArtifactApprovalStore {
    /// Load exactly the selected primary host configuration directory, without fallback.
    /// Absence is not an approval. No directories or files are created.
    ///
    /// # Errors
    /// Rejects insecure paths, unsupported platforms/schema versions, invalid/conflicting
    /// entries, oversized input and a document belonging to another runtime.
    pub fn load(paths: &ConfigPaths) -> Result<Option<Self>, ArtifactApprovalError> {
        let file = match open_protected(&paths.config_dir) {
            Ok(file) => file,
            Err(ArtifactApprovalError::Io(error))
                if error.kind() == std::io::ErrorKind::NotFound =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let mut bytes = Vec::new();
        file.take(u64::try_from(MAX_BYTES).map_err(|_| invalid("invalid document bound"))? + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_BYTES {
            return Err(invalid("document exceeds 1 MiB"));
        }
        let text = std::str::from_utf8(&bytes).map_err(|_| invalid("document is not UTF-8"))?;
        Self::parse_for_runtime(text, &paths.runtime_dir).map(Some)
    }

    fn parse_for_runtime(text: &str, runtime: &Path) -> Result<Self, ArtifactApprovalError> {
        let mut document: Document = bmux_toml::from_str(text)?;
        if document.schema_version != 1 {
            return Err(invalid("unsupported schema_version"));
        }
        if !switchy_fs::is_absolute(runtime)
            || document.runtime_dir != runtime
            || runtime.components().any(|component| {
                matches!(
                    component,
                    std::path::Component::ParentDir | std::path::Component::CurDir
                )
            })
        {
            return Err(invalid(
                "document does not belong to selected absolute runtime directory",
            ));
        }
        if document.approvals.len() > MAX_APPROVALS {
            return Err(invalid("too many approvals"));
        }
        let mut identities = BTreeSet::new();
        for approval in &mut document.approvals {
            if !label(&approval.plugin_id)
                || !label(&approval.request_policy)
                || !matches!(approval.role.as_str(), "backend" | "frontend")
                || approval.artifact_sha256.len() != 64
                || !approval
                    .artifact_sha256
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit())
            {
                return Err(invalid(
                    "invalid approval identity, role, digest or policy label",
                ));
            }
            approval.artifact_sha256.make_ascii_lowercase();
            // One artifact per logical component and policy. Conflicting pins are never ordered.
            if !identities.insert((approval.plugin_id.clone(), approval.role.clone())) {
                return Err(invalid("duplicate/conflicting component approval"));
            }
        }
        Ok(Self {
            runtime_dir: document.runtime_dir,
            approvals: document.approvals,
        })
    }

    /// Host composition must validate every selector before issuing any grant.
    pub fn iter(&self) -> impl Iterator<Item = &ArtifactApproval> {
        self.approvals.iter()
    }

    #[must_use]
    pub fn runtime_dir(&self) -> &Path {
        &self.runtime_dir
    }

    /// Exact artifact matching; this is configuration evidence, never a loader receipt.
    #[must_use]
    pub fn find(
        &self,
        plugin_id: &str,
        role: &str,
        observed_sha256: &str,
    ) -> Option<&ArtifactApproval> {
        self.approvals.iter().find(|approval| {
            approval.plugin_id == plugin_id
                && approval.role == role
                && approval
                    .artifact_sha256
                    .eq_ignore_ascii_case(observed_sha256)
        })
    }
}
fn invalid(message: &str) -> ArtifactApprovalError {
    ArtifactApprovalError::Invalid(message.into())
}
fn label(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"._-/".contains(&byte)
        })
}

#[cfg(all(unix, not(feature = "simulator")))]
mod protected;
#[cfg(all(unix, not(feature = "simulator")))]
use protected::open_protected;

#[cfg(any(not(unix), feature = "simulator"))]
fn open_protected(root: &Path) -> Result<switchy_fs::sync::File, ArtifactApprovalError> {
    // Absence approves nothing, so it needs no protected-storage contract and
    // must not stop the host from starting. A present document still fails
    // closed until this platform's ownership/permission checks exist. A simulated
    // machine has neither owners nor permissions to check.
    if !switchy_fs::is_absolute(root) {
        return Err(invalid("host configuration directory must be absolute"));
    }
    match switchy_fs::sync::symlink_metadata(root.join(APPROVAL_FILE)) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(error.into()),
        _ => Err(invalid(
            "protected artifact approvals are unsupported on this platform",
        )),
    }
}

#[cfg(test)]
#[path = "artifact_approval/tests.rs"]
mod tests;
