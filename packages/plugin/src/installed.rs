//! Reader for the packaged plugin install layout.
//!
//! `scripts/package-plugin.py --install-root ROOT` publishes each packaged
//! component as an immutable, content-addressed directory:
//!
//! ```text
//! ROOT/<plugin id>/<component>/<library sha256>-<declaration sha256>/
//!     artifact.json   receipt: identity, digests, file names, observed descriptor
//!     plugin.toml     the declaration the library embeds, verbatim
//!     <library>       the platform's dynamic library, named by the receipt
//! ```
//!
//! This module is the authority for reading that layout; the packager's
//! `--discover-root` applies the same checks and `tests/installed_layout_parity.rs`
//! runs both against the same installs. Discovery reads receipts and
//! declarations but never opens or hashes a library, so listing installed
//! plugins never touches native code: [`InstalledArtifact::verify_library`]
//! checks the library's digest when a host is about to use it, and loading
//! still checks the library's embedded declaration. Hidden entries (an
//! installer's `.pending-*` staging directory) are never artifacts.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use bmux_plugin_sdk::abi;
use bmux_plugin_sdk::definition::ComponentRole;

/// The receipt file of an installed artifact.
pub const ARTIFACT_RECEIPT_FILE: &str = "artifact.json";

/// The receipt schema this reader understands.
pub const ARTIFACT_RECEIPT_SCHEMA_VERSION: u32 = 1;

/// The largest receipt read; receipts are small JSON documents.
const MAX_RECEIPT_BYTES: u64 = 2 * 1024 * 1024;

/// The most artifacts one root may hold; a larger inventory is refused.
const MAX_INSTALLED_ARTIFACTS: usize = 4096;

/// The descriptor capability profiles the packager publishes, by descriptor
/// version. Each profile is a complete capability level, not any subset of the
/// SDK's supported bits.
const fn published_capability_profiles(version: u32) -> &'static [u64] {
    const V2: &[u64] = &[abi::SCOPED_CAPABILITIES_V2];
    const CALLBACK_AUTHORITY: u64 = abi::SCOPED_CAPABILITIES_V3_CALLBACK_AUTHORITY_V1;
    const HOST_WAKE: u64 = CALLBACK_AUTHORITY | abi::CAP_HOST_WAKE_V1;
    const REFUSAL: u64 = HOST_WAKE | abi::CAP_STREAM_REFUSAL_V1;
    const FRAME_BYTES: u64 = REFUSAL | abi::CAP_STREAM_FRAME_BYTES_V1;
    const V3: &[u64] = &[
        abi::SCOPED_CAPABILITIES_V2 | abi::CAP_KERNEL_REQUESTS,
        abi::SCOPED_CAPABILITIES_V3_LEGACY,
        abi::SCOPED_CAPABILITIES_V3_AVAILABILITY,
        abi::SCOPED_CAPABILITIES_V3_RETAINED_V1,
        abi::SCOPED_CAPABILITIES_V3_RECOVERY_V2,
        CALLBACK_AUTHORITY,
        HOST_WAKE,
        REFUSAL,
        FRAME_BYTES,
        FRAME_BYTES | abi::CAP_STREAM_CREDIT_V1,
    ];
    match version {
        abi::ABI_VERSION_V2 => V2,
        abi::ABI_VERSION => V3,
        _ => &[],
    }
}

/// Why an install root could not be read.
#[derive(Debug, switchy_error_derive::Error)]
pub enum InstalledArtifactError {
    #[error("reading {}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("{}: {reason}", path.display())]
    Invalid { path: PathBuf, reason: String },
    #[error(
        "{count} {} artifacts are installed for '{plugin_id}' in {}; remove all but the one to load",
        role_name(*component),
        path.display()
    )]
    Ambiguous {
        path: PathBuf,
        plugin_id: String,
        component: ComponentRole,
        count: usize,
    },
}

/// The descriptor the packager observed in the library when it was installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InstalledDescriptor {
    pub version: u32,
    pub capabilities: u64,
}

/// One installed artifact whose receipt, layout and declaration agree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledArtifact {
    pub plugin_id: String,
    pub component: ComponentRole,
    /// The build label the packager recorded; the digests are the identity.
    pub artifact_id: Option<String>,
    pub library_sha256: String,
    pub declaration_sha256: String,
    pub descriptor: InstalledDescriptor,
    /// The artifact's directory.
    pub directory: PathBuf,
    pub receipt_path: PathBuf,
    pub declaration_path: PathBuf,
    /// The platform library the receipt names. Discovery checks only that it
    /// is a regular file, never its contents.
    pub library_path: PathBuf,
    /// The declaration text, verified against `declaration_sha256`.
    pub declaration: String,
}

impl InstalledArtifact {
    /// Check the library's bytes against the receipt's digest.
    ///
    /// Hashing a path is no protection against a later replacement: a loader
    /// binds the identity to the bytes it maps (for example by loading a
    /// private copy).
    ///
    /// # Errors
    ///
    /// Returns an error when the library cannot be read or its digest differs.
    pub fn verify_library(&self) -> Result<(), InstalledArtifactError> {
        let mut file = fs::File::open(&self.library_path).map_err(io(&self.library_path))?;
        let mut hash = switchy_digest::Sha256::new();
        let mut buffer = vec![0_u8; 65536].into_boxed_slice();
        loop {
            let count = file.read(&mut buffer).map_err(io(&self.library_path))?;
            if count == 0 {
                break;
            }
            hash.update(&buffer[..count]);
        }
        if hex(&hash.finalize()) != self.library_sha256 {
            return Err(invalid(
                &self.library_path,
                "library does not match its receipt digest",
            ));
        }
        Ok(())
    }
}

/// Every artifact installed under `root`, of every plugin and component,
/// ordered by path. A missing root is an empty installation.
///
/// # Errors
///
/// Returns an error when the root cannot be read, or any receipt, layout or
/// declaration is malformed or disagrees with another: one bad artifact fails
/// the whole listing rather than silently disappearing from it.
pub fn discover_installed_artifacts(
    root: &Path,
) -> Result<Vec<InstalledArtifact>, InstalledArtifactError> {
    if !root.try_exists().map_err(io(root))? {
        return Ok(Vec::new());
    }
    let mut found = Vec::new();
    for plugin_dir in visible_directories(root)? {
        for component_dir in visible_directories(&plugin_dir)? {
            for artifact_dir in visible_directories(&component_dir)? {
                // A directory without a receipt is not an artifact.
                if !artifact_dir.join(ARTIFACT_RECEIPT_FILE).is_file() {
                    continue;
                }
                if found.len() >= MAX_INSTALLED_ARTIFACTS {
                    return Err(invalid(root, "installed artifact inventory limit exceeded"));
                }
                found.push(read_installed_artifact(&artifact_dir)?);
            }
        }
    }
    Ok(found)
}

/// The installed `component` of each plugin under `root`, by plugin id.
///
/// # Errors
///
/// Returns the errors of [`discover_installed_artifacts`], and refuses a plugin
/// with more than one installed `component`: selection is never guessed.
pub fn discover_installed_components(
    root: &Path,
    component: ComponentRole,
) -> Result<BTreeMap<String, InstalledArtifact>, InstalledArtifactError> {
    let mut by_plugin: BTreeMap<String, Vec<InstalledArtifact>> = BTreeMap::new();
    for artifact in discover_installed_artifacts(root)? {
        if artifact.component == component {
            by_plugin
                .entry(artifact.plugin_id.clone())
                .or_default()
                .push(artifact);
        }
    }
    by_plugin
        .into_iter()
        .map(|(plugin_id, mut artifacts)| {
            if artifacts.len() > 1 {
                return Err(InstalledArtifactError::Ambiguous {
                    path: root.join(&plugin_id).join(role_name(component)),
                    plugin_id,
                    component,
                    count: artifacts.len(),
                });
            }
            let artifact = artifacts.remove(0);
            Ok((plugin_id, artifact))
        })
        .collect()
}

#[derive(serde::Deserialize)]
struct Receipt {
    schema_version: u32,
    plugin_id: String,
    component: String,
    #[serde(default)]
    artifact_id: Option<String>,
    sha256: String,
    declaration_sha256: String,
    library: String,
    declaration: String,
    shared_descriptor: SharedDescriptor,
}

#[derive(serde::Deserialize)]
struct SharedDescriptor {
    version: u32,
    capabilities: u64,
    metadata: EmbeddedMetadata,
}

/// The library's embedded metadata as the packager observed it.
#[derive(serde::Deserialize)]
struct EmbeddedMetadata {
    plugin_id: Option<String>,
    version: Option<String>,
    roles: Option<Vec<String>>,
    manifest_toml: Option<String>,
    #[serde(default)]
    required_capabilities: Vec<String>,
}

/// The declaration fields the receipt is checked against.
#[derive(serde::Deserialize)]
struct Declaration {
    id: String,
    version: String,
    #[serde(default)]
    required_capabilities: Vec<String>,
}

fn read_installed_artifact(directory: &Path) -> Result<InstalledArtifact, InstalledArtifactError> {
    let receipt_path = directory.join(ARTIFACT_RECEIPT_FILE);
    if fs::metadata(&receipt_path)
        .map_err(io(&receipt_path))?
        .len()
        > MAX_RECEIPT_BYTES
    {
        return Err(invalid(&receipt_path, "oversized artifact receipt"));
    }
    let receipt_bytes = fs::read(&receipt_path).map_err(io(&receipt_path))?;
    let receipt: Receipt = serde_json::from_slice(&receipt_bytes)
        .map_err(|error| invalid(&receipt_path, format!("invalid artifact receipt: {error}")))?;
    if receipt.schema_version != ARTIFACT_RECEIPT_SCHEMA_VERSION {
        return Err(invalid(
            &receipt_path,
            "unsupported artifact receipt version",
        ));
    }

    let library_path = regular_file(directory, &receipt.library, &receipt_path)?;
    let declaration_path = regular_file(directory, &receipt.declaration, &receipt_path)?;
    let declaration_bytes = fs::read(&declaration_path).map_err(io(&declaration_path))?;
    if hex(&switchy_digest::sha256(&declaration_bytes)) != receipt.declaration_sha256 {
        return Err(invalid(
            &declaration_path,
            "declaration does not match its receipt digest",
        ));
    }

    let component = directory.parent();
    let plugin_dir = component.and_then(Path::parent);
    let name_of = |path: Option<&Path>| {
        path.and_then(Path::file_name)
            .map(|name| name.to_string_lossy().into_owned())
    };
    let expected_name = format!("{}-{}", receipt.sha256, receipt.declaration_sha256);
    if name_of(Some(directory)).as_deref() != Some(expected_name.as_str())
        || name_of(component).as_deref() != Some(receipt.component.as_str())
        || name_of(plugin_dir).as_deref() != Some(receipt.plugin_id.as_str())
    {
        return Err(invalid(
            &receipt_path,
            "artifact identity does not match its layout",
        ));
    }
    let role = match receipt.component.as_str() {
        "backend" => ComponentRole::Backend,
        "frontend" => ComponentRole::Frontend,
        _ => return Err(invalid(&receipt_path, "unknown artifact component")),
    };

    let declaration_text = String::from_utf8(declaration_bytes)
        .map_err(|_| invalid(&declaration_path, "declaration is not UTF-8"))?;
    let declaration: Declaration = bmux_toml::from_str(&declaration_text).map_err(|error| {
        invalid(
            &declaration_path,
            format!("invalid artifact declaration: {error}"),
        )
    })?;
    if declaration.id != receipt.plugin_id {
        return Err(invalid(
            &declaration_path,
            "declaration names another plugin",
        ));
    }

    let descriptor = &receipt.shared_descriptor;
    let embedded = &descriptor.metadata;
    let sorted = |capabilities: &[String]| {
        let mut sorted = capabilities.to_vec();
        sorted.sort();
        sorted
    };
    if !published_capability_profiles(descriptor.version).contains(&descriptor.capabilities)
        || embedded.plugin_id.as_deref() != Some(receipt.plugin_id.as_str())
        || embedded.roles.as_deref() != Some(std::slice::from_ref(&receipt.component))
        || embedded.version.as_deref() != Some(declaration.version.as_str())
        || embedded.manifest_toml.as_deref() != Some(declaration_text.as_str())
        || sorted(&embedded.required_capabilities) != sorted(&declaration.required_capabilities)
    {
        return Err(invalid(
            &receipt_path,
            "artifact descriptor does not match its declaration",
        ));
    }

    Ok(InstalledArtifact {
        plugin_id: receipt.plugin_id,
        component: role,
        artifact_id: receipt.artifact_id,
        library_sha256: receipt.sha256,
        declaration_sha256: receipt.declaration_sha256,
        descriptor: InstalledDescriptor {
            version: descriptor.version,
            capabilities: descriptor.capabilities,
        },
        directory: directory.to_path_buf(),
        receipt_path,
        declaration_path,
        library_path,
        declaration: declaration_text,
    })
}

/// Subdirectories of `path` (following links), skipping hidden entries.
fn visible_directories(path: &Path) -> Result<Vec<PathBuf>, InstalledArtifactError> {
    let mut directories = Vec::new();
    for entry in fs::read_dir(path).map_err(io(path))? {
        let entry = entry.map_err(io(path))?;
        let hidden = entry.file_name().to_string_lossy().starts_with('.');
        if !hidden && entry.path().is_dir() {
            directories.push(entry.path());
        }
    }
    directories.sort();
    Ok(directories)
}

/// The regular file `name` inside `directory`: a bare file name, never a path
/// or a link. Only its metadata is read.
fn regular_file(
    directory: &Path,
    name: &str,
    receipt: &Path,
) -> Result<PathBuf, InstalledArtifactError> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || Path::new(name).file_name() != Some(name.as_ref())
    {
        return Err(invalid(
            receipt,
            "artifact receipt names a path, not a file",
        ));
    }
    let path = directory.join(name);
    if !fs::symlink_metadata(&path).map_err(io(&path))?.is_file() {
        return Err(invalid(&path, "artifact file is not a regular file"));
    }
    Ok(path)
}

const fn role_name(role: ComponentRole) -> &'static str {
    match role {
        ComponentRole::Backend => "backend",
        ComponentRole::Frontend => "frontend",
    }
}

/// Lowercase hexadecimal, as receipts record digests.
fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

fn io(path: &Path) -> impl FnOnce(std::io::Error) -> InstalledArtifactError + '_ {
    move |source| InstalledArtifactError::Io {
        path: path.to_path_buf(),
        source,
    }
}

fn invalid(path: &Path, reason: impl Into<String>) -> InstalledArtifactError {
    InstalledArtifactError::Invalid {
        path: path.to_path_buf(),
        reason: reason.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn published_profiles_are_the_packagers() {
        // scripts/package-plugin.py SUPPORTED_CAPABILITIES_BY_ABI.
        assert_eq!(published_capability_profiles(2), &[15]);
        assert_eq!(
            published_capability_profiles(3),
            &[31, 127, 255, 511, 1023, 2047, 4095, 8191, 16383, 32767]
        );
        assert_eq!(
            published_capability_profiles(3).last(),
            Some(&abi::DESCRIPTOR_CAPABILITIES)
        );
        assert_eq!(published_capability_profiles(4), &[] as &[u64]);
    }
}
