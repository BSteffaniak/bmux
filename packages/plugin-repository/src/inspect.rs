//! What a plugin library says about itself, read without loading it.

use bmux_plugin::PluginManifest;
use bmux_plugin_sdk::definition::ComponentRole;
use serde::Deserialize;
use serde_json::Value;

use crate::error::{Error, Result};
use crate::index::{Artifact, DESCRIPTION_CHARS, Dependency, NAME_CHARS, Release};
use crate::text::clean;

/// A library's embedded record and the declaration inside it.
#[derive(Debug, Clone)]
pub struct LibraryFacts {
    pub id: String,
    pub version: String,
    pub component: ComponentRole,
    pub name: String,
    pub description: String,
    /// Sorted.
    pub capabilities: Vec<String>,
    /// Sorted.
    pub optional_capabilities: Vec<String>,
    /// Sorted.
    pub dependencies: Vec<Dependency>,
    pub live_reload: bool,
    /// The plugin interface it was built with; none in an older library.
    pub plugin_interface: Option<u32>,
    /// Whether it works only with the host build it was made with.
    pub exact_host: bool,
    pub abi_version: u32,
    pub abi_capabilities: u64,
    pub library_sha256: String,
    pub declaration_sha256: String,
    /// The declaration, verbatim.
    pub declaration: String,
    /// The descriptor as an install receipt records it.
    pub descriptor: Value,
    /// The platform's dynamic library extension.
    pub extension: &'static str,
}

#[derive(Deserialize)]
struct Metadata {
    plugin_id: String,
    version: String,
    roles: Vec<ComponentRole>,
    #[serde(default)]
    required_capabilities: Vec<String>,
    manifest_toml: Option<String>,
}

/// Read `library`'s record. Its declaration must be one this host accepts and
/// must agree with the rest of the record.
pub fn inspect(library: &[u8]) -> Result<LibraryFacts> {
    let extension = match library.get(..4) {
        Some([0x7f, b'E', b'L', b'F']) => "so",
        Some([b'M', b'Z', ..]) => "dll",
        _ => "dylib",
    };
    let record = bmux_plugin_artifact::read_record(library).map_err(library_error)?;
    let observation = bmux_plugin_artifact::observation_json(
        record.abi_version,
        record.capabilities,
        &record.metadata,
    )
    .map_err(library_error)?;
    let descriptor: Value = serde_json::from_str(&observation).map_err(library_error)?;
    let metadata = Metadata::deserialize(&descriptor["metadata"]).map_err(library_error)?;
    let declaration = metadata
        .manifest_toml
        .ok_or_else(|| library_error("it embeds no declaration"))?;
    let manifest = PluginManifest::from_toml_str(&declaration).map_err(library_error)?;
    manifest.to_declaration().map_err(library_error)?;
    let [component] = metadata.roles[..] else {
        return Err(library_error("it does not have exactly one component"));
    };
    let sorted = |mut values: Vec<String>| {
        values.sort();
        values.dedup();
        values
    };
    let capabilities = sorted(
        manifest
            .required_capabilities
            .iter()
            .map(ToString::to_string)
            .collect(),
    );
    if (manifest.id.as_str(), &manifest.version, &capabilities)
        != (
            metadata.plugin_id.as_str(),
            &metadata.version,
            &sorted(metadata.required_capabilities),
        )
    {
        return Err(library_error("its record disagrees with its declaration"));
    }
    let mut dependencies: Vec<_> = manifest
        .dependencies
        .iter()
        .map(|dependency| Dependency {
            id: dependency.plugin_id.clone(),
            version_req: dependency.version_req.clone(),
            required: dependency.required,
        })
        .collect();
    dependencies.sort();
    Ok(LibraryFacts {
        id: manifest.id,
        version: manifest.version,
        component,
        name: manifest.name,
        description: manifest.description.unwrap_or_default(),
        capabilities,
        optional_capabilities: sorted(
            manifest
                .optional_capabilities
                .iter()
                .map(ToString::to_string)
                .collect(),
        ),
        dependencies,
        live_reload: manifest.live_reload,
        plugin_interface: manifest.plugin_interface,
        exact_host: manifest.exact_host,
        abi_version: record.abi_version,
        abi_capabilities: record.capabilities,
        library_sha256: switchy_digest::sha256_hex(library),
        declaration_sha256: switchy_digest::sha256_hex(&declaration),
        declaration,
        descriptor,
        extension,
    })
}

/// Check a library's bytes against what the signed index states, size and digest
/// first, and return what it says about itself.
pub fn verify_library(
    bytes: &[u8],
    release: &Release,
    artifact: &Artifact,
) -> Result<LibraryFacts> {
    if bytes.len() as u64 != artifact.size {
        return Err(Error::Size {
            file: artifact.file.clone(),
            expected: artifact.size,
            actual: bytes.len() as u64,
        });
    }
    if switchy_digest::sha256_hex(bytes) != artifact.library_sha256 {
        return Err(Error::Digest {
            file: artifact.file.clone(),
        });
    }
    let facts = inspect(bytes)?;
    facts.agree_with(release, artifact)?;
    Ok(facts)
}

impl LibraryFacts {
    /// The compatibility string of hosts that may load the library: those with
    /// its plugin interface or, when it says that it needs that or says
    /// nothing, only the host `build` it was made with.
    #[must_use]
    pub fn compatibility(&self, build: &str) -> String {
        self.plugin_interface
            .filter(|_| !self.exact_host)
            .map_or_else(|| build.to_owned(), bmux_plugin::interface_compatibility)
    }

    /// Refuse a library that says anything else than the signed index does.
    fn agree_with(&self, release: &Release, artifact: &Artifact) -> Result<()> {
        let sorted = |values: &[String]| {
            let mut values = values.to_vec();
            values.sort();
            values
        };
        let mut dependencies = release.dependencies.clone();
        dependencies.sort();
        let checks = [
            ("id", self.id == release.id),
            ("version", self.version == release.version),
            ("component", self.component == artifact.component),
            ("name", clean(&self.name, NAME_CHARS) == release.name),
            (
                "description",
                clean(&self.description, DESCRIPTION_CHARS) == release.description,
            ),
            (
                "capabilities",
                self.capabilities == sorted(&release.capabilities),
            ),
            (
                "optional capabilities",
                self.optional_capabilities == sorted(&release.optional_capabilities),
            ),
            ("dependencies", self.dependencies == dependencies),
            (
                "live reload support",
                self.live_reload == release.live_reload,
            ),
            (
                "plugin interface",
                self.compatibility(&artifact.compatibility) == artifact.compatibility
                    && !(self.exact_host
                        && bmux_plugin::is_interface_compatibility(&artifact.compatibility)),
            ),
            (
                "declaration",
                self.declaration_sha256 == artifact.declaration_sha256,
            ),
            (
                "ABI",
                self.abi_version == artifact.abi_version
                    && self.abi_capabilities == artifact.abi_capabilities,
            ),
        ];
        match checks.into_iter().find(|(_, agrees)| !agrees) {
            None => Ok(()),
            Some((field, _)) => Err(Error::Record {
                plugin_id: release.id.clone(),
                field,
            }),
        }
    }
}

/// `reason` can quote the library, so it is cleaned.
#[allow(
    clippy::needless_pass_by_value,
    reason = "so that it can be given to `map_err`"
)]
fn library_error(reason: impl ToString) -> Error {
    Error::Library(clean(&reason.to_string(), 300))
}
