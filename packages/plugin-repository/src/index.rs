//! The signed index a repository publishes.

use std::collections::BTreeSet;

use bmux_plugin::PluginId;
use bmux_plugin_sdk::HostScope;
use bmux_plugin_sdk::definition::ComponentRole;
use iroh_base::{PublicKey, SecretKey, Signature};
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::key::decode_hex;
use crate::text::clean;
use crate::{location, version};

/// The index file's name.
pub const INDEX_FILE: &str = "index.json";
/// The envelope and payload format this version reads and writes.
pub const INDEX_FORMAT: u32 = 1;

/// Prefixes the signed payload, so the signature means nothing elsewhere.
const DOMAIN: &[u8] = b"plugin repository index, format 1\0";

const MAX_SIGNATURES: usize = 8;
const MAX_RELEASES: usize = 10_000;
const MAX_ARTIFACTS: usize = 512;
const MAX_ENTRIES: usize = 512;
pub const NAME_CHARS: usize = 100;
pub const DESCRIPTION_CHARS: usize = 2_000;

/// What a repository offers: the payload of `index.json`.
///
/// Read from a repository, its texts are free of control characters and bounded,
/// and its ids, versions, digests and file names are well formed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Index {
    /// [`INDEX_FORMAT`].
    pub format: u32,
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Grows with every published index.
    pub revision: u64,
    /// Unix seconds.
    pub issued_at: u64,
    /// Unix seconds; the index is refused from then on.
    pub expires_at: u64,
    /// The key that will sign the repository next, when its owner is changing it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub successor: Option<PublicKey>,
    /// Ids of the plugins to show first, in this order. A host follows it only
    /// for a repository it ships.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub featured: Vec<String>,
    pub plugins: Vec<Release>,
}

/// One version of one plugin. All but `publisher` comes from the plugin's own
/// embedded record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Release {
    pub id: String,
    pub version: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub publisher: String,
    /// The host capabilities the plugin requires.
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// Those it uses when the host has them.
    #[serde(default)]
    pub optional_capabilities: Vec<String>,
    #[serde(default)]
    pub dependencies: Vec<Dependency>,
    /// Whether a running host may replace or remove the plugin.
    #[serde(default)]
    pub live_reload: bool,
    pub artifacts: Vec<Artifact>,
    /// Files that are no libraries, for every system. A release may have only
    /// these.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<ResourceArchive>,
}

/// The archive of a release's resource files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceArchive {
    /// As [`Artifact::file`].
    pub file: String,
    pub size: u64,
    pub sha256: String,
}

/// The payload as it is written: releases with resource files apart from the
/// others. Hosts from before there were any skip that list; they would refuse
/// an index with a release that has no libraries, and install one that has some
/// without its files.
#[derive(Serialize)]
struct Payload<'a> {
    #[serde(flatten)]
    index: &'a Index,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    resource_releases: Vec<Release>,
}

#[derive(Deserialize)]
struct ResourceReleases {
    #[serde(default)]
    resource_releases: Vec<Release>,
}

/// Another plugin a release needs, or accepts only in some versions.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Dependency {
    pub id: String,
    pub version_req: String,
    /// Whether the plugin needs it at all; the version applies either way.
    pub required: bool,
}

/// One component's library for one target and host build.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Artifact {
    pub target: String,
    pub component: ComponentRole,
    /// A file name beside the index or, over HTTP, an absolute address.
    pub file: String,
    pub size: u64,
    pub library_sha256: String,
    pub declaration_sha256: String,
    /// The plugin ABI version and capability bits of the library's descriptor.
    pub abi_version: u32,
    pub abi_capabilities: u64,
    /// Which host builds may load the library: an opaque string the host
    /// compares with the ones it accepts.
    pub compatibility: String,
}

impl Artifact {
    /// The artifact's directory name in the installed layout.
    pub(crate) fn directory(&self) -> String {
        format!("{}-{}", self.library_sha256, self.declaration_sha256)
    }
}

#[derive(Serialize, Deserialize)]
struct Envelope {
    format: u32,
    payload: String,
    signatures: Vec<EnvelopeSignature>,
}

#[derive(Serialize, Deserialize)]
struct EnvelopeSignature {
    key: String,
    signature: String,
}

impl EnvelopeSignature {
    fn key(&self) -> Option<PublicKey> {
        PublicKey::from_bytes(&decode_hex(&self.key)?).ok()
    }

    fn verifies(&self, key: &PublicKey, message: &[u8]) -> bool {
        decode_hex::<64>(&self.signature)
            .is_some_and(|bytes| key.verify(message, &Signature::from_bytes(&bytes)).is_ok())
    }
}

/// Which signature an index must carry.
pub enum Expected<'a> {
    /// This key's.
    Key(&'a PublicKey),
    /// None: a folder approved while it was unsigned.
    Unsigned,
    /// Any one valid signature, or none if `unsigned_ok`.
    Any { unsigned_ok: bool },
}

/// An index whose signature has been checked, still unparsed.
#[derive(Debug)]
pub struct Verified {
    pub key: Option<PublicKey>,
    pub payload_sha256: String,
    payload: String,
}

/// Why [`verify`] refused an index.
#[derive(Debug)]
pub enum Refusal {
    Error(Error),
    /// Another key validly signed it.
    OtherKey(PublicKey),
}

/// Check the envelope's signature without looking into its payload.
pub fn verify(bytes: &[u8], expected: &Expected<'_>) -> Result<Verified, Refusal> {
    let refuse = |error| Err(Refusal::Error(error));
    let envelope: Envelope = match serde_json::from_slice(bytes) {
        Ok(envelope) => envelope,
        Err(error) => return refuse(index_error(error)),
    };
    if envelope.format != INDEX_FORMAT {
        return refuse(unsupported(envelope.format));
    }
    if envelope.signatures.len() > MAX_SIGNATURES {
        return refuse(index_error("too many signatures"));
    }
    let message = message(&envelope.payload);
    let any_signer = || {
        envelope
            .signatures
            .iter()
            .find_map(|entry| entry.key().filter(|key| entry.verifies(key, &message)))
    };
    let unsigned = envelope.signatures.is_empty();
    let key = match expected {
        Expected::Key(key) => {
            let entry = envelope
                .signatures
                .iter()
                .find(|entry| entry.key().as_ref() == Some(*key));
            match entry {
                Some(entry) if entry.verifies(key, &message) => Some(**key),
                Some(_) => return refuse(Error::Signature),
                None if unsigned => return refuse(Error::Unsigned),
                None => {
                    return Err(
                        any_signer().map_or(Refusal::Error(Error::Signature), Refusal::OtherKey)
                    );
                }
            }
        }
        Expected::Unsigned if unsigned => None,
        Expected::Unsigned => {
            return Err(any_signer().map_or(Refusal::Error(Error::Signature), Refusal::OtherKey));
        }
        Expected::Any { unsigned_ok } if unsigned => {
            if !unsigned_ok {
                return refuse(Error::Unsigned);
            }
            None
        }
        Expected::Any { .. } => match any_signer() {
            Some(key) => Some(key),
            None => return refuse(Error::Signature),
        },
    };
    Ok(Verified {
        key,
        payload_sha256: switchy_digest::sha256_hex(&envelope.payload),
        payload: envelope.payload,
    })
}

impl Verified {
    /// Parse and validate the payload.
    pub fn index(&self) -> Result<Index> {
        #[derive(Deserialize)]
        struct Format {
            format: u32,
        }
        let Format { format } = serde_json::from_str(&self.payload).map_err(index_error)?;
        if format != INDEX_FORMAT {
            return Err(unsupported(format));
        }
        let mut index: Index = serde_json::from_str(&self.payload).map_err(index_error)?;
        let ResourceReleases { resource_releases } =
            serde_json::from_str(&self.payload).map_err(index_error)?;
        if index
            .plugins
            .iter()
            .any(|release| release.resources.is_some())
            || resource_releases
                .iter()
                .any(|release| release.resources.is_none())
        {
            return Err(index_error("a release is in the wrong list"));
        }
        index.plugins.extend(resource_releases);
        index.validate()?;
        Ok(index)
    }
}

/// The contents of `index.json` for `index`, signed by every one of `keys`.
///
/// Signing with the old and the new key while changing keys lets hosts that
/// approved either one read the index. No keys make an unsigned index, which
/// hosts accept only from a local folder.
///
/// # Errors
///
/// Fails when `index` is not valid.
pub fn sign_index(index: &Index, keys: &[SecretKey]) -> Result<Vec<u8>> {
    if keys.len() > MAX_SIGNATURES {
        return Err(index_error("too many signatures"));
    }
    let mut index = index.clone();
    index.validate()?;
    let (resource_releases, plugins) = std::mem::take(&mut index.plugins)
        .into_iter()
        .partition(|release| release.resources.is_some());
    index.plugins = plugins;
    let payload = Payload {
        index: &index,
        resource_releases,
    };
    let payload = serde_json::to_string(&payload).map_err(index_error)?;
    let message = message(&payload);
    let signatures = keys
        .iter()
        .map(|key| EnvelopeSignature {
            key: key.public().to_string(),
            signature: switchy_digest::hex(&key.sign(&message).to_bytes()),
        })
        .collect();
    let envelope = Envelope {
        format: INDEX_FORMAT,
        payload,
        signatures,
    };
    let mut bytes = serde_json::to_vec_pretty(&envelope).map_err(index_error)?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn message(payload: &str) -> Vec<u8> {
    [DOMAIN, payload.as_bytes()].concat()
}

/// `reason` can quote the file, so it is cleaned.
#[allow(
    clippy::needless_pass_by_value,
    reason = "so that it can be given to `map_err`"
)]
fn index_error(reason: impl ToString) -> Error {
    Error::Index(clean(&reason.to_string(), 300))
}

fn unsupported(format: u32) -> Error {
    index_error(format!("format {format} is newer than this version reads"))
}

impl Index {
    /// Refuse malformed identifiers and clean free text.
    fn validate(&mut self) -> Result<()> {
        self.name = clean(&self.name, NAME_CHARS);
        self.description = clean(&self.description, DESCRIPTION_CHARS);
        if self.name.is_empty() {
            return Err(index_error("the repository has no name"));
        }
        if self.issued_at >= self.expires_at {
            return Err(index_error("it expires before it was issued"));
        }
        if self.plugins.len() > MAX_RELEASES {
            return Err(index_error("too many releases"));
        }
        if self.featured.len() > MAX_ENTRIES || !self.featured.iter().all(|id| is_valid_id(id)) {
            return Err(index_error("its featured plugins are invalid"));
        }
        let mut seen = BTreeSet::new();
        for release in &mut self.plugins {
            release.validate()?;
            if !seen.insert((release.id.clone(), release.version.clone())) {
                return Err(index_error(format!(
                    "'{}' {} is listed twice",
                    release.id, release.version
                )));
            }
        }
        Ok(())
    }
}

impl Release {
    fn validate(&mut self) -> Result<()> {
        if !is_valid_id(&self.id) {
            return Err(index_error(format!("invalid plugin id '{}'", self.id)));
        }
        let id = &self.id;
        let fail = |what: &str| Err(index_error(format!("'{id}' has {what}")));
        if !version::is_valid(&self.version) {
            return fail("an invalid version");
        }
        self.name = clean(&self.name, NAME_CHARS);
        self.description = clean(&self.description, DESCRIPTION_CHARS);
        self.publisher = clean(&self.publisher, NAME_CHARS);
        if self.name.is_empty() || self.publisher.is_empty() {
            return fail("no name or publisher");
        }
        if self.capabilities.len() > MAX_ENTRIES
            || self.optional_capabilities.len() > MAX_ENTRIES
            || self.dependencies.len() > MAX_ENTRIES
            || self.artifacts.len() > MAX_ARTIFACTS
        {
            return fail("too many entries");
        }
        let capability = |name: &String| name.len() <= 200 && HostScope::new(name.as_str()).is_ok();
        if !self.capabilities.iter().all(capability)
            || !self.optional_capabilities.iter().all(capability)
        {
            return fail("an invalid capability");
        }
        let mut seen = BTreeSet::new();
        for dependency in &self.dependencies {
            if !is_valid_id(&dependency.id)
                || dependency.id == self.id
                || !version::is_valid_requirement(&dependency.version_req)
                || !seen.insert(&dependency.id)
            {
                return fail("an invalid dependency");
            }
        }
        if self.artifacts.is_empty() {
            if self.resources.is_none() {
                return fail("no artifacts");
            }
            // Files ask for nothing and nothing has to restart for them.
            if !self.capabilities.is_empty()
                || !self.optional_capabilities.is_empty()
                || !self.live_reload
            {
                return fail("only resource files, but asks for what a library would");
            }
        }
        if self
            .resources
            .as_ref()
            .is_some_and(|archive| !archive.is_valid())
        {
            return fail("invalid resource files");
        }
        let mut seen = BTreeSet::new();
        for artifact in &self.artifacts {
            if !artifact.is_valid() {
                return fail("an invalid artifact");
            }
            let backend = artifact.component == ComponentRole::Backend;
            if !seen.insert((&artifact.target, backend, &artifact.compatibility)) {
                return fail("two artifacts for one target, component and host build");
            }
        }
        Ok(())
    }
}

impl ResourceArchive {
    fn is_valid(&self) -> bool {
        self.size > 0 && is_digest(&self.sha256) && is_file(&self.file)
    }
}

fn is_digest(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// A file name beside the index or an address.
fn is_file(file: &str) -> bool {
    is_file_name(file) || (file.len() <= 2_000 && location::http_url(file).is_some())
}

impl Artifact {
    fn is_valid(&self) -> bool {
        let compatibility = &self.compatibility;
        !self.target.is_empty()
            && self.target.len() <= 100
            && self
                .target
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
            && self.size > 0
            && is_digest(&self.library_sha256)
            && is_digest(&self.declaration_sha256)
            && !compatibility.is_empty()
            && compatibility.len() <= 200
            && compatibility.bytes().all(|byte| byte.is_ascii_graphic())
            && is_file(&self.file)
    }
}

/// A plain file name: no separators, no `..`, nothing hidden.
pub fn is_file_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 200
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
}

/// A plugin id that is also a safe directory name on every system: Windows
/// drops a trailing dot and reserves device names, with any extension.
pub fn is_valid_id(id: &str) -> bool {
    id.len() <= 128 && !id.ends_with('.') && !is_device_name(id) && PluginId::new(id).is_ok()
}

/// Whether Windows takes the lowercase `name` for a device.
pub fn is_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or_default();
    matches!(stem, "con" | "prn" | "aux" | "nul")
        || (stem.len() == 4
            && (stem.starts_with("com") || stem.starts_with("lpt"))
            && stem.as_bytes()[3].is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index() -> Index {
        Index {
            format: INDEX_FORMAT,
            name: "Example".into(),
            description: String::new(),
            revision: 1,
            issued_at: 1,
            expires_at: 2,
            successor: None,
            featured: Vec::new(),
            plugins: vec![Release {
                id: "example.one".into(),
                version: "1.0.0".into(),
                name: "One".into(),
                description: String::new(),
                publisher: "Someone".into(),
                capabilities: vec!["example.read".into()],
                optional_capabilities: Vec::new(),
                dependencies: Vec::new(),
                live_reload: false,
                artifacts: vec![Artifact {
                    target: "x86_64-unknown-linux-gnu".into(),
                    component: ComponentRole::Backend,
                    file: "a.so".into(),
                    size: 1,
                    library_sha256: "a".repeat(64),
                    declaration_sha256: "b".repeat(64),
                    abi_version: 3,
                    abi_capabilities: 31,
                    compatibility: "build-1".into(),
                }],
                resources: None,
            }],
        }
    }

    fn altered(alter: impl FnOnce(&mut Release)) -> Result<Vec<u8>> {
        let mut index = index();
        alter(&mut index.plugins[0]);
        sign_index(&index, &[])
    }

    /// An envelope around any payload, as a repository's owner could sign it.
    fn envelope(payload: String, key: &SecretKey) -> Vec<u8> {
        let signature = key.sign(&message(&payload));
        serde_json::to_vec(&Envelope {
            format: INDEX_FORMAT,
            payload,
            signatures: vec![EnvelopeSignature {
                key: key.public().to_string(),
                signature: switchy_digest::hex(&signature.to_bytes()),
            }],
        })
        .unwrap()
    }

    #[test]
    fn malformed_identifiers_and_names_are_refused() {
        assert!(altered(|_| {}).is_ok());
        for id in [
            "../evil", "a/b", "", ".hidden", "Example", "a\u{1b}", "nul.x", "com1", "a.",
        ] {
            assert!(altered(|release| release.id = id.into()).is_err(), "{id}");
        }
        for file in [
            "../a.so",
            "/etc/passwd",
            "a/b.so",
            "a\\b.so",
            "..",
            ".a",
            "",
            "file:///etc/passwd",
            "https://user:secret@example.com/a.so",
        ] {
            assert!(
                altered(|release| release.artifacts[0].file = file.into()).is_err(),
                "{file}"
            );
        }
        for digest in ["../..", "", &"A".repeat(64)] {
            assert!(
                altered(|release| release.artifacts[0].library_sha256 = digest.into()).is_err()
            );
        }
        assert!(altered(|release| release.version = "1".into()).is_err());
        assert!(altered(|release| release.capabilities = vec!["\u{1b}[2J".into()]).is_err());
        assert!(altered(|release| release.artifacts[0].compatibility = "a b".into()).is_err());
        assert!(altered(|release| release.artifacts.push(release.artifacts[0].clone())).is_err());
    }

    #[test]
    fn free_text_is_cleaned_when_read() {
        let key = SecretKey::generate();
        let mut raw = index();
        raw.name = "Ex\u{1b}]0;title\u{7}ample".into();
        raw.plugins[0].description = format!("a\u{202e}b\n{}", "x".repeat(5_000));
        raw.plugins[0].publisher = "\u{9b}Some\u{2066}one".into();
        // Signed as is, past `sign_index`'s own cleaning.
        let bytes = envelope(serde_json::to_string(&raw).unwrap(), &key);
        let read = verify(&bytes, &Expected::Key(&key.public())).unwrap();
        let read = read.index().unwrap();
        assert_eq!(read.name, "Ex]0;title".to_owned() + "ample");
        assert_eq!(read.plugins[0].publisher, "Someone");
        assert!(read.plugins[0].description.starts_with("ab x"));
        assert_eq!(read.plugins[0].description.chars().count(), 2_000);
    }

    #[test]
    fn the_signature_is_checked_before_the_payload_is_read() {
        let key = SecretKey::generate();
        let bytes = envelope("not json".into(), &key);
        let verified = verify(&bytes, &Expected::Key(&key.public())).unwrap();
        assert!(matches!(verified.index(), Err(Error::Index(_))));
        // The same payload under a broken signature is a signature error.
        let text = String::from_utf8(bytes)
            .unwrap()
            .replace("not json", "not_json");
        assert!(matches!(
            verify(text.as_bytes(), &Expected::Key(&key.public())),
            Err(Refusal::Error(Error::Signature))
        ));
    }

    #[test]
    fn a_signature_over_the_bare_payload_does_not_count() {
        let key = SecretKey::generate();
        let payload = serde_json::to_string(&index()).unwrap();
        let bytes = serde_json::to_vec(&Envelope {
            format: INDEX_FORMAT,
            signatures: vec![EnvelopeSignature {
                key: key.public().to_string(),
                signature: switchy_digest::hex(&key.sign(payload.as_bytes()).to_bytes()),
            }],
            payload,
        })
        .unwrap();
        assert!(matches!(
            verify(&bytes, &Expected::Any { unsigned_ok: true }),
            Err(Refusal::Error(Error::Signature))
        ));
    }

    #[test]
    fn a_later_format_says_so() {
        let mut later = index();
        later.format = 2;
        let key = SecretKey::generate();
        let bytes = envelope(serde_json::to_string(&later).unwrap(), &key);
        let error = verify(&bytes, &Expected::Key(&key.public()))
            .unwrap()
            .index()
            .unwrap_err();
        assert!(error.to_string().contains("format 2"), "{error}");
    }
}
