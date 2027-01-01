//! Publishing a repository: digest-named files and a signed index.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use bmux_plugin::{InstalledArtifact, discover_installed_components, filesystem};
use bmux_plugin_runtime::rt;
use bmux_plugin_sdk::definition::ComponentRole;
use iroh_base::{PublicKey, SecretKey};

use crate::config::{Clock, Limits};
use crate::error::{Error, Result, io};
use crate::fetch::Fetcher;
use crate::fs;
use crate::index::{
    self, Artifact, DESCRIPTION_CHARS, Expected, INDEX_FILE, INDEX_FORMAT, Index, NAME_CHARS,
    Refusal, Release, ResourceArchive, is_file_name, sign_index,
};
use crate::inspect::{LibraryFacts, inspect, verify_library};
use crate::install::make_readable;
use crate::key::fingerprint;
use crate::location::RepositoryLocation;
use crate::lock::FileLock;
use crate::resources::{ResourceCheck, ResourceFacts, ResourceFiles, verify_archive};
use crate::text::clean;

/// What to publish, and as what.
#[derive(Debug, Clone)]
pub struct PublishOptions {
    /// The folder to write. An index already there is the previous one.
    pub output: PathBuf,
    /// The installed layouts to publish the active plugins of, one or more per
    /// target.
    pub sources: Vec<PublishSource>,
    /// Folders of resource files to publish, each with a `plugin.toml` that says
    /// whose they are. They join the libraries of the same id and version, or are
    /// a package of their own, which runs no code. Hidden files are left out.
    pub resources: Vec<PathBuf>,
    /// Looks at each of these folders before anything is written.
    pub check: Option<ResourceCheck>,
    /// The repository's name and description.
    pub name: String,
    pub description: String,
    /// Who publishes the plugins; a plugin's record does not say.
    pub publisher: String,
    /// The index's revision, which must exceed the previous one's; by default
    /// the next one.
    pub revision: Option<u64>,
    /// How long hosts accept the index. Publish again before it ends, also when
    /// nothing has changed.
    pub lifetime: Duration,
    /// The key that will sign next. To change keys, publish with this set, later
    /// sign with both keys, and at last with the new one alone.
    pub successor: Option<PublicKey>,
    /// Ids of the plugins to show first, in this order.
    pub featured: Vec<String>,
    /// What to keep offering of the previous index, besides what these sources
    /// replace. Unless it is nothing, one of the keys must have signed that index.
    pub keep: Keep,
    pub clock: Clock,
}

/// Which artifacts of the previous index stay on offer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Keep {
    #[default]
    Nothing,
    Everything,
    /// Those for host builds with these compatibility strings, and every package
    /// of resource files alone, which is for no build in particular.
    Builds(Vec<String>),
}

/// A folder in the installed layout, as `package-plugin.py --install-root`
/// writes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishSource {
    pub install_root: PathBuf,
    /// The target triple its libraries were built for.
    pub target: String,
    /// The compatibility string of the host build they were built with. Only for
    /// libraries that need that very build; the others record their interface.
    pub compatibility: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishReport {
    pub revision: u64,
    /// Unix seconds.
    pub expires_at: u64,
    pub releases: usize,
    /// The files the index names, sorted. Upload these before the index.
    pub files: Vec<String>,
    /// Files of the previous index that are not in the output folder, so
    /// could not be checked. They must still be where the repository is served.
    pub unchecked: Vec<String>,
    pub index: PathBuf,
    /// What [`PublishOptions::check`] had to say about folders it did not refuse.
    pub notes: Vec<String>,
    /// Fingerprints of the keys that signed the index.
    pub signed_by: Vec<String>,
}

/// Write a repository folder: the libraries and archives of resource files,
/// named by digest, and then the signed index.
///
/// Everything the index says about a plugin except its publisher comes from the record inside its library, or
/// from the `plugin.toml` of a package without one.
///
/// The result is read back the way a host reads it before the index replaces the
/// previous one. No keys make an unsigned repository, which hosts accept only as
/// a local folder.
///
/// # Errors
///
/// Fails for a source that is not a valid installed layout, for libraries of one
/// plugin version that disagree with each other, for resource files that are
/// not acceptable or do not pass [`PublishOptions::check`], for a revision that does not
/// exceed the previous one, and for files that cannot be written. The previous
/// index stays then.
pub async fn publish(options: PublishOptions, keys: Vec<SecretKey>) -> Result<PublishReport> {
    rt::spawn_blocking(move || run(&options, &keys))
        .await
        .map_err(|error| Error::Interrupted(error.to_string()))?
}

fn run(options: &PublishOptions, keys: &[SecretKey]) -> Result<PublishReport> {
    let mut notes = Vec::new();
    let resources = read_resources(options, &mut notes)?;
    let output = &options.output;
    fs::create_dir_all(output).map_err(io(output))?;
    let output = &fs::canonicalize(output).map_err(io(output))?;
    let lock = output.join(".publish.lock");
    let _lock = FileLock::acquire(&lock).map_err(io(&lock))?;
    let location = RepositoryLocation::Folder(output.clone());

    let previous = previous_index(output, &location, options, keys)?;
    let seen = previous.as_ref().map_or(0, |index| index.revision);
    let revision = options.revision.unwrap_or(seen + 1);
    if revision <= seen {
        return Err(refuse(format!(
            "revision {revision} does not exceed the previous index's {seen}"
        )));
    }

    let mut releases: BTreeMap<(String, String), Release> = BTreeMap::new();
    for source in &options.sources {
        for role in [ComponentRole::Backend, ComponentRole::Frontend] {
            for installed in discover_installed_components(&source.install_root, role)?.values() {
                add_library(&mut releases, output, options, source, installed)?;
            }
        }
    }
    for (files, facts) in &resources {
        add_resources(&mut releases, output, options, files, facts)?;
    }
    for mut release in previous.into_iter().flat_map(|index| index.plugins) {
        let only_files = release.artifacts.is_empty();
        release.artifacts.retain(|artifact| match &options.keep {
            Keep::Nothing => false,
            Keep::Everything => true,
            Keep::Builds(builds) => builds.contains(&artifact.compatibility),
        });
        // Files whose libraries are gone are no package of their own.
        if !release.artifacts.is_empty() || (only_files && options.keep != Keep::Nothing) {
            keep_release(&mut releases, release);
        }
    }
    if releases.is_empty() {
        return Err(refuse("there are no plugins to publish"));
    }
    for id in &options.featured {
        if !releases.values().any(|release| release.id == *id) {
            return Err(refuse(format!(
                "'{id}' is to be featured but is not published"
            )));
        }
    }

    let issued_at = options.clock.now();
    let index = Index {
        format: INDEX_FORMAT,
        name: options.name.clone(),
        description: options.description.clone(),
        revision,
        issued_at,
        expires_at: issued_at.saturating_add(options.lifetime.as_secs()),
        successor: options.successor,
        featured: options.featured.clone(),
        plugins: releases.into_values().collect(),
    };
    let bytes = sign_index(&index, keys)?;
    let limit = Limits::default().index_bytes;
    if bytes.len() as u64 > limit {
        return Err(Error::TooLarge {
            what: "the new index".into(),
            limit,
        });
    }
    let (files, unchecked) = check_output(output, &bytes, keys)?;

    let path = output.join(INDEX_FILE);
    filesystem::replace(&path, &bytes).map_err(io(&path))?;
    make_readable(&path).map_err(io(&path))?;
    if Fetcher::default().index(&location, limit)? != bytes {
        return Err(refuse("the index was not written correctly"));
    }
    Ok(PublishReport {
        revision,
        expires_at: index.expires_at,
        releases: index.plugins.len(),
        files,
        unchecked,
        index: path,
        notes,
        signed_by: keys.iter().map(|key| fingerprint(&key.public())).collect(),
    })
}

/// The index being replaced. To carry its entries over, one of `keys` must have
/// signed it: another's entries are not signed again.
fn previous_index(
    output: &Path,
    location: &RepositoryLocation,
    options: &PublishOptions,
    keys: &[SecretKey],
) -> Result<Option<Index>> {
    match fs::metadata(output.join(INDEX_FILE)) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io(output)(error)),
    }
    let bytes = Fetcher::default().index(location, Limits::default().index_bytes)?;
    let ours = keys
        .iter()
        .find_map(|key| index::verify(&bytes, &Expected::Key(&key.public())).ok());
    let unsigned = || index::verify(&bytes, &Expected::Unsigned).ok();
    let verified = match ours.or_else(|| if keys.is_empty() { unsigned() } else { None }) {
        Some(verified) => verified,
        None if options.keep != Keep::Nothing => {
            return Err(refuse(
                "the previous index is not signed by this key, so its entries cannot be kept",
            ));
        }
        None => {
            index::verify(&bytes, &Expected::Any { unsigned_ok: true }).map_err(refusal_error)?
        }
    };
    verified.index().map(Some)
}

/// Copy one installed library into `output` and list it.
fn add_library(
    releases: &mut BTreeMap<(String, String), Release>,
    output: &Path,
    options: &PublishOptions,
    source: &PublishSource,
    installed: &InstalledArtifact,
) -> Result<()> {
    let path = &installed.library_path;
    let bytes = fs::read(path).map_err(io(path))?;
    let facts = inspect(&bytes)?;
    let embedded = (&facts.id, facts.component);
    if embedded != (&installed.plugin_id, installed.component)
        || facts.library_sha256 != installed.library_sha256
        || facts.declaration_sha256 != installed.declaration_sha256
    {
        return Err(refuse(format!(
            "the installed library of '{}' disagrees with its receipt",
            installed.plugin_id
        )));
    }
    let expected = if source.target.contains("windows") {
        "dll"
    } else if source.target.contains("apple") {
        "dylib"
    } else {
        "so"
    };
    if facts.extension != expected {
        return Err(refuse(format!(
            "the library of '{}' was not built for {}",
            facts.id, source.target
        )));
    }
    let artifact = Artifact {
        target: source.target.clone(),
        component: facts.component,
        file: format!("{}.{}", facts.library_sha256, facts.extension),
        size: bytes.len() as u64,
        library_sha256: facts.library_sha256.clone(),
        declaration_sha256: facts.declaration_sha256.clone(),
        abi_version: facts.abi_version,
        abi_capabilities: facts.abi_capabilities,
        compatibility: facts.compatibility(&source.compatibility),
    };
    list_library(releases, &facts, &options.publisher, artifact.clone()).map_err(refuse)?;
    write_file(output, &artifact.file, &bytes)
}

/// Read and check every folder of resource files, adding what there is to know
/// about them to `notes`.
fn read_resources(
    options: &PublishOptions,
    notes: &mut Vec<String>,
) -> Result<Vec<(ResourceFiles, ResourceFacts)>> {
    let mut read: Vec<(ResourceFiles, ResourceFacts)> = Vec::new();
    for folder in &options.resources {
        let refuse = |reason: String| refuse(format!("{}: {reason}", folder.display()));
        let files = ResourceFiles::read(folder).map_err(|error| refuse(error.to_string()))?;
        let facts = files.facts().map_err(|error| refuse(error.to_string()))?;
        if let Some(ResourceCheck(check)) = options.check {
            let known = check(files.files()).map_err(refuse)?;
            notes.extend(known.iter().map(|note| format!("{}: {note}", facts.id)));
        }
        if read
            .iter()
            .any(|(_, other)| (&other.id, &other.version) == (&facts.id, &facts.version))
        {
            return Err(refuse(format!(
                "another folder has the files of '{}' {} too",
                facts.id, facts.version
            )));
        }
        read.push((files, facts));
    }
    Ok(read)
}

/// Write the archive of `files` into `output` and list it.
fn add_resources(
    releases: &mut BTreeMap<(String, String), Release>,
    output: &Path,
    options: &PublishOptions,
    files: &ResourceFiles,
    facts: &ResourceFacts,
) -> Result<()> {
    let bytes = files.archive();
    let sha256 = switchy_digest::sha256_hex(&bytes);
    let archive = ResourceArchive {
        file: format!("{sha256}.tar"),
        size: bytes.len() as u64,
        sha256,
    };
    let release = releases
        .entry((facts.id.clone(), facts.version.clone()))
        .or_insert_with(|| Release {
            id: facts.id.clone(),
            version: facts.version.clone(),
            name: facts.name.clone(),
            description: facts.description.clone(),
            publisher: options.publisher.clone(),
            capabilities: Vec::new(),
            optional_capabilities: Vec::new(),
            dependencies: facts.dependencies.clone(),
            live_reload: true,
            artifacts: Vec::new(),
            resources: None,
        });
    release.resources = Some(archive.clone());
    write_file(output, &archive.file, &bytes)
}

/// Add `artifact`, the library that says `facts`, to the release it is of.
/// Fails with the reason when the release's other libraries contradict it.
pub fn list_library(
    releases: &mut BTreeMap<(String, String), Release>,
    facts: &LibraryFacts,
    publisher: &str,
    artifact: Artifact,
) -> Result<(), String> {
    let release = Release {
        id: facts.id.clone(),
        version: facts.version.clone(),
        name: facts.name.clone(),
        description: facts.description.clone(),
        publisher: publisher.to_owned(),
        capabilities: facts.capabilities.clone(),
        optional_capabilities: facts.optional_capabilities.clone(),
        dependencies: facts.dependencies.clone(),
        live_reload: facts.live_reload,
        artifacts: Vec::new(),
        resources: None,
    };
    let listed = releases
        .entry((release.id.clone(), release.version.clone()))
        .or_insert_with(|| release.clone());
    if (Release {
        artifacts: Vec::new(),
        ..listed.clone()
    }) != release
    {
        return Err(format!(
            "the libraries of '{}' {} do not agree about the plugin",
            release.id, release.version
        ));
    }
    if listed
        .artifacts
        .iter()
        .any(|other| same_use(other, &artifact))
    {
        return Err(format!(
            "two libraries are the same component of '{}' {}",
            release.id, release.version
        ));
    }
    listed.artifacts.push(artifact);
    Ok(())
}

/// Whether two artifacts are for the same component, target and host build.
fn same_use(left: &Artifact, right: &Artifact) -> bool {
    left.component == right.component
        && left.target == right.target
        && left.compatibility == right.compatibility
}

/// Keep what a previously published release offers and the new one does not. A
/// release whose description of the plugin changed replaces the old one whole.
fn keep_release(releases: &mut BTreeMap<(String, String), Release>, previous: Release) {
    let key = (previous.id.clone(), previous.version.clone());
    let Some(release) = releases.get_mut(&key) else {
        releases.insert(key, previous);
        return;
    };
    let about = |release: &Release| Release {
        name: clean(&release.name, NAME_CHARS),
        description: clean(&release.description, DESCRIPTION_CHARS),
        publisher: clean(&release.publisher, NAME_CHARS),
        artifacts: Vec::new(),
        resources: None,
        ..release.clone()
    };
    if about(release) != about(&previous) {
        return;
    }
    // Components of one host build belong together, so builds are kept whole.
    let rebuilt: Vec<_> = release
        .artifacts
        .iter()
        .map(|artifact| (artifact.target.clone(), artifact.compatibility.clone()))
        .collect();
    release.artifacts.extend(
        previous
            .artifacts
            .into_iter()
            .filter(|old| !rebuilt.contains(&(old.target.clone(), old.compatibility.clone()))),
    );
    if release.resources.is_none() {
        release.resources = previous.resources;
    }
}

fn write_file(output: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    let path = output.join(name);
    match fs::read(&path) {
        Ok(existing) if existing == bytes => return Ok(()),
        // Named by its digest, so a file with other bytes is damaged.
        Ok(_) => filesystem::replace(&path, bytes).map_err(io(&path))?,
        Err(_) => filesystem::publish_new(&path, bytes).map_err(io(&path))?,
    }
    make_readable(&path).map_err(io(&path))
}

/// Read the new index and its files as a host does. Returns the files it
/// names and those that are not in `output`.
fn check_output(
    output: &Path,
    bytes: &[u8],
    keys: &[SecretKey],
) -> Result<(Vec<String>, Vec<String>)> {
    let public: Vec<_> = keys.iter().map(SecretKey::public).collect();
    let expected: Vec<_> = if public.is_empty() {
        vec![Expected::Unsigned]
    } else {
        public.iter().map(Expected::Key).collect()
    };
    let mut checked = None;
    for expected in &expected {
        checked = Some(
            index::verify(bytes, expected)
                .map_err(refusal_error)?
                .index()?,
        );
    }
    let index = checked.ok_or_else(|| refuse("the index could not be checked"))?;
    let mut files = Vec::new();
    let mut unchecked = Vec::new();
    for release in &index.plugins {
        let mut read = |file: &String| {
            files.push(file.clone());
            let path = output.join(file);
            if is_file_name(file) && fs::is_file(&path) {
                return fs::read(&path).map(Some).map_err(io(&path));
            }
            unchecked.push(file.clone());
            Ok(None)
        };
        for artifact in &release.artifacts {
            if let Some(library) = read(&artifact.file)? {
                verify_library(&library, release, artifact)?;
            }
        }
        if let Some(archive) = &release.resources
            && let Some(bytes) = read(&archive.file)?
        {
            verify_archive(&bytes, release, archive)?;
        }
    }
    files.sort();
    files.dedup();
    unchecked.sort();
    unchecked.dedup();
    Ok((files, unchecked))
}

fn refusal_error(refusal: Refusal) -> Error {
    match refusal {
        Refusal::Error(error) => error,
        Refusal::OtherKey(_) => Error::Signature,
    }
}

fn refuse(reason: impl Into<String>) -> Error {
    Error::Publish(reason.into())
}
