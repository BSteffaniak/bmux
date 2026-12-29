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
//!
//! # Resource files
//!
//! A version may also have files that no component is, the same on every system,
//! or nothing but those. They are installed as they are, with the plugin's
//! identity in a `plugin.toml` among them:
//!
//! ```text
//! ROOT/<plugin id>/resources/<archive sha256>/
//!     plugin.toml     says at least the plugin's `id` and `version`
//!     ...             anything else, for whoever knows what it is
//! ```
//!
//! What they are for is up to whoever reads them ([`installed_resources`]); the
//! host neither loads nor runs any. The digest is that of the archive they came
//! in, which `bmux_plugin_repository` makes again from the files to find damage.
//!
//! # The active version
//!
//! Several versions of a plugin may be installed side by side. An installer
//! that manages versions says which one is active in one file per plugin,
//! replaced atomically:
//!
//! ```text
//! ROOT/<plugin id>/selection.json    a [`PluginSelection`]
//! ```
//!
//! With a selection, exactly the artifacts of its `current` version are active
//! (none when it has no current version) and other installed versions are
//! ignored. Without one, the single installed artifact of each component is
//! active and several are refused. A selection that names something that is not
//! installed is an error for that plugin, never a guess:
//! [`discover_installed_plugins`] reports each plugin's result separately, so
//! one broken plugin does not hide the others.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use bmux_plugin_sdk::abi;
use bmux_plugin_sdk::definition::ComponentRole;
use switchy_fs::sync as fs;

use crate::files;

/// The receipt file of an installed artifact.
pub const ARTIFACT_RECEIPT_FILE: &str = "artifact.json";

/// The receipt schema this reader understands.
pub const ARTIFACT_RECEIPT_SCHEMA_VERSION: u32 = 1;

/// The file naming a plugin's active version, in the plugin's directory.
pub const PLUGIN_SELECTION_FILE: &str = "selection.json";

/// The directory of a plugin's resource files, beside its components'.
pub const PLUGIN_RESOURCES_DIRECTORY: &str = "resources";

/// The file among a plugin's resource files that says whose they are.
pub const PLUGIN_RESOURCES_DECLARATION: &str = "plugin.toml";

/// The selection format this reader understands.
pub const PLUGIN_SELECTION_FORMAT: u32 = 1;

/// The largest selection read.
const MAX_SELECTION_BYTES: u64 = 64 * 1024;

/// The largest receipt read; receipts are small JSON documents.
const MAX_RECEIPT_BYTES: u64 = 2 * 1024 * 1024;

/// The largest declaration of resource files read.
const MAX_DECLARATION_BYTES: u64 = 256 * 1024;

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

/// The target triple this loader loads libraries for.
pub const HOST_TARGET: &str = env!("BMUX_PLUGIN_TARGET");

/// This build of the host, for the few plugins that work only with the build
/// they were made with (`exact-host`).
///
/// Published builds are told apart by `BMUX_BUILD_ID`, set when they are
/// compiled. Development builds of one version accept each other's plugins.
pub const HOST_BUILD: &str = env!("BMUX_PLUGIN_HOST_BUILD");

const INTERFACE_PREFIX: &str = "interface-";

/// How installers and repositories write that a library works with every host of
/// plugin interface `interface`.
#[must_use]
pub fn interface_compatibility(interface: u32) -> String {
    format!("{INTERFACE_PREFIX}{interface}")
}

/// Whether `compatibility` names a plugin interface, not one host build.
#[must_use]
pub fn is_interface_compatibility(compatibility: &str) -> bool {
    compatibility.starts_with(INTERFACE_PREFIX)
}

/// What a library this host loads may have been built for, preferred first.
#[must_use]
pub fn host_compatibility() -> Vec<String> {
    vec![
        interface_compatibility(bmux_plugin_sdk::PLUGIN_INTERFACE),
        HOST_BUILD.to_owned(),
    ]
}

/// Why this host does not load a library built for `built_for`, if it does not.
fn incompatible(built_for: &str) -> Option<String> {
    let ours = bmux_plugin_sdk::PLUGIN_INTERFACE;
    match built_for
        .strip_prefix(INTERFACE_PREFIX)
        .and_then(|interface| interface.parse::<u32>().ok())
    {
        Some(interface) if interface == ours => None,
        Some(interface) if interface > ours => Some(format!(
            "it needs a newer bmux (plugin interface {interface}; this one has {ours})"
        )),
        Some(interface) => Some(format!(
            "it needs an update by its author (it was made for plugin interface {interface}; this bmux has {ours})"
        )),
        None if built_for == HOST_BUILD => None,
        None => Some(format!(
            "it works only with bmux {built_for}, and this is {HOST_BUILD}; update it"
        )),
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
    /// The version the declaration and the embedded metadata state.
    pub version: String,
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

/// One version's installed resource files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledResources {
    pub plugin_id: String,
    pub version: String,
    /// The digest of the archive they came in, also their directory's name.
    pub archive_sha256: String,
    /// The directory they are in, laid out as in the archive.
    pub directory: PathBuf,
    /// The text of their `plugin.toml`.
    pub declaration: String,
}

impl InstalledPlugin {
    /// The active version, going by its files.
    #[must_use]
    pub fn active_version(&self) -> Option<&str> {
        self.active
            .first()
            .map(|artifact| artifact.version.as_str())
            .or_else(|| Some(self.resources.as_ref()?.version.as_str()))
    }

    /// Refuse a version that was installed for another build of the host.
    ///
    /// # Errors
    ///
    /// Returns the reason, for people.
    pub fn check_compatibility(&self) -> Result<(), String> {
        let built_for = self
            .selection
            .as_ref()
            .and_then(|selection| selection.current.as_ref())
            .and_then(|current| current.compatibility.as_deref());
        built_for.and_then(incompatible).map_or(Ok(()), Err)
    }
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

/// Which installed version of a plugin is active (`selection.json`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PluginSelection {
    /// [`PLUGIN_SELECTION_FORMAT`].
    pub format: u32,
    pub plugin_id: String,
    /// The active version; without one the plugin is installed but not active.
    #[serde(default)]
    pub current: Option<SelectedVersion>,
    /// The version that was active before, kept for rollback.
    #[serde(default)]
    pub previous: Option<SelectedVersion>,
    /// A version installed but not activated yet. It never loads by itself.
    #[serde(default)]
    pub staged: Option<SelectedVersion>,
}

/// One installed version a [`PluginSelection`] names.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SelectedVersion {
    pub version: String,
    pub components: SelectedComponents,
    /// Where the version came from; absent for one installed by hand.
    #[serde(default)]
    pub origin: Option<SelectionOrigin>,
    /// The installer's opaque statement of which host the version was built for.
    #[serde(default)]
    pub compatibility: Option<String>,
    /// Set when just this component is wanted here though the version has
    /// others, as for the client's part of a plugin of another machine's
    /// server. Updates keep to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub only: Option<ComponentRole>,
}

/// The artifact directory name of each component of one version.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SelectedComponents {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frontend: Option<String>,
    /// The directory name of the version's resource files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<String>,
}

impl SelectedComponents {
    /// Set the directory name of `component`.
    pub fn set(&mut self, component: ComponentRole, directory: String) {
        match component {
            ComponentRole::Backend => self.backend = Some(directory),
            ComponentRole::Frontend => self.frontend = Some(directory),
        }
    }

    /// Every directory the version consists of: its place in the plugin's
    /// directory and its name there.
    pub fn directories(&self) -> impl Iterator<Item = (&'static str, &str)> {
        let resources = self.resources.as_deref();
        self.iter()
            .map(|(component, name)| (role_name(component), name))
            .chain(resources.map(|name| (PLUGIN_RESOURCES_DIRECTORY, name)))
    }

    /// The named components and their directory names, without the resource
    /// files.
    pub fn iter(&self) -> impl Iterator<Item = (ComponentRole, &str)> {
        [
            (ComponentRole::Backend, self.backend.as_deref()),
            (ComponentRole::Frontend, self.frontend.as_deref()),
        ]
        .into_iter()
        .filter_map(|(role, name)| name.map(|name| (role, name)))
    }
}

/// The repository a version was installed from.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SelectionOrigin {
    /// The installer's identifier of the repository.
    pub repository: String,
    pub url: String,
    /// Fingerprint of the key that signed the repository's index, if signed.
    #[serde(default)]
    pub key_fingerprint: Option<String>,
}

/// One plugin's active artifacts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledPlugin {
    pub plugin_id: String,
    /// The plugin's selection, when an installer manages its versions.
    pub selection: Option<PluginSelection>,
    /// The artifacts to use, at most one per component. Empty when the
    /// selection has no current version, and for a plugin that has only
    /// resource files.
    pub active: Vec<InstalledArtifact>,
    /// The active version's resource files, if it has some.
    pub resources: Option<InstalledResources>,
}

/// The active artifacts of every plugin under `root`, by plugin id, each with
/// its own result: a plugin that cannot be read never hides another.
///
/// A plugin directory that holds neither a selection nor an artifact is not a
/// plugin and is left out.
///
/// # Errors
///
/// Returns an error only when `root` itself cannot be listed. A plugin's own
/// error covers a malformed selection, a selected artifact that is missing or
/// invalid and, without a selection, everything
/// [`discover_installed_components`] refuses.
pub fn discover_installed_plugins(
    root: &Path,
) -> Result<BTreeMap<String, Result<InstalledPlugin, InstalledArtifactError>>, InstalledArtifactError>
{
    if !files::exists(root).map_err(io(root))? {
        return Ok(BTreeMap::new());
    }
    let mut plugins = BTreeMap::new();
    for plugin_dir in visible_directories(root)? {
        let plugin_id = directory_name(&plugin_dir);
        match read_installed_plugin(&plugin_dir) {
            Ok(plugin) if plugin.selection.is_none() && plugin.active_version().is_none() => {}
            result => {
                plugins.insert(plugin_id, result);
            }
        }
    }
    Ok(plugins)
}

/// Let another installation under `to`, such as a sandbox's, use the active
/// version of each plugin under `from` that `wanted` names. Returns their ids.
///
/// The artifacts are shared as hard links, or copied where the file system has
/// none: they never change once installed, and either installation may drop its
/// own without the other noticing. A plugin that cannot be read is left out.
///
/// # Errors
///
/// Returns an error when `from` cannot be listed or `to` cannot be written.
pub fn share_installed_plugins(
    from: &Path,
    to: &Path,
    wanted: impl Fn(&str) -> bool,
) -> Result<Vec<String>, InstalledArtifactError> {
    let mut shared = Vec::new();
    for (plugin_id, plugin) in discover_installed_plugins(from)? {
        let Ok(plugin) = plugin else { continue };
        if plugin.active_version().is_none() || !wanted(&plugin_id) {
            continue;
        }
        let directory = to.join(&plugin_id);
        for artifact in &plugin.active {
            let target = directory
                .join(role_name(artifact.component))
                .join(directory_name(&artifact.directory));
            fs::create_dir_all(&target).map_err(io(&target))?;
            for file in [
                &artifact.receipt_path,
                &artifact.declaration_path,
                &artifact.library_path,
            ] {
                share_file(file, &target.join(directory_name(file)))?;
            }
        }
        if let Some(resources) = &plugin.resources {
            let target = directory
                .join(PLUGIN_RESOURCES_DIRECTORY)
                .join(&resources.archive_sha256);
            share_directory(&resources.directory, &target)?;
        }
        // It says which bmux the version was built for.
        if let Some(mut selection) = plugin.selection {
            selection.previous = None;
            selection.staged = None;
            let path = directory.join(PLUGIN_SELECTION_FILE);
            let selection = serde_json::to_vec(&selection)
                .map_err(|error| invalid(&path, error.to_string()))?;
            fs::write(&path, selection).map_err(io(&path))?;
        }
        shared.push(plugin_id);
    }
    Ok(shared)
}

fn share_file(file: &Path, target: &Path) -> Result<(), InstalledArtifactError> {
    if fs::hard_link(file, target).is_err() {
        let contents = fs::read(file).map_err(io(file))?;
        fs::write(target, contents).map_err(io(target))?;
    }
    Ok(())
}

fn share_directory(from: &Path, to: &Path) -> Result<(), InstalledArtifactError> {
    fs::create_dir_all(to).map_err(io(to))?;
    for entry in fs::read_dir_sorted(from).map_err(io(from))? {
        let (path, target) = (entry.path(), to.join(entry.file_name()));
        let kind = fs::symlink_metadata(&path).map_err(io(&path))?;
        // Resource files hold nothing else.
        if kind.is_dir() {
            share_directory(&path, &target)?;
        } else if kind.is_file() {
            share_file(&path, &target)?;
        }
    }
    Ok(())
}

/// The active resource files of every plugin under `root` that has some,
/// ordered by plugin id. Cheaper than [`discover_installed_plugins`]: nothing
/// is read of components.
///
/// To notice an installation, an update, a rollback or a removal, watch `root`
/// and each directory in it for changes (not what is below those), and call
/// this again after one: a plugin's selection is replaced in one step.
///
/// What cannot be read is left out; [`discover_installed_plugins`] says why.
#[must_use]
pub fn installed_resources(root: &Path) -> Vec<InstalledResources> {
    let active = |plugin_dir: &Path| match read_selection(plugin_dir).ok()? {
        Some(selection) => version_resources(plugin_dir, &selection.current?).ok()?,
        None => only_resources(plugin_dir).ok()?,
    };
    visible_directories(root)
        .unwrap_or_default()
        .iter()
        .filter_map(|plugin_dir| active(plugin_dir))
        .collect()
}

fn read_installed_plugin(plugin_dir: &Path) -> Result<InstalledPlugin, InstalledArtifactError> {
    let plugin_id = directory_name(plugin_dir);
    let selection = read_selection(plugin_dir)?;
    let (active, resources) = if let Some(selection) = &selection {
        match &selection.current {
            None => (Vec::new(), None),
            Some(current) => (
                version_artifacts(plugin_dir, current)?,
                version_resources(plugin_dir, current)?,
            ),
        }
    } else {
        let mut artifacts = Vec::new();
        collect_artifacts(plugin_dir, plugin_dir, &mut artifacts)?;
        for component in [ComponentRole::Backend, ComponentRole::Frontend] {
            let count = artifacts
                .iter()
                .filter(|artifact| artifact.component == component)
                .count();
            if count > 1 {
                return Err(ambiguous(plugin_dir, component, count));
            }
        }
        (artifacts, only_resources(plugin_dir)?)
    };
    Ok(InstalledPlugin {
        plugin_id,
        selection,
        active,
        resources,
    })
}

/// The selection of `plugin_id` under `root`, or `None` when it has none. The
/// artifacts it names are not checked.
///
/// # Errors
///
/// Returns an error for an id that is not one plain directory name and for a
/// selection that cannot be read or is malformed.
pub fn read_plugin_selection(
    root: &Path,
    plugin_id: &str,
) -> Result<Option<PluginSelection>, InstalledArtifactError> {
    read_selection(&plugin_directory(root, plugin_id)?)
}

/// The installed artifacts `version` of `plugin_id` names, whether or not it is
/// the active one: a host reads a staged version this way before it commits to it.
///
/// # Errors
///
/// Returns an error when `version` names neither a component nor resource
/// files, or an artifact that is not installed, is invalid or states another
/// version.
pub fn selected_version_artifacts(
    root: &Path,
    plugin_id: &str,
    version: &SelectedVersion,
) -> Result<Vec<InstalledArtifact>, InstalledArtifactError> {
    version_artifacts(&plugin_directory(root, plugin_id)?, version)
}

/// The installed resource files `version` of `plugin_id` names, if it names
/// some. Their contents are not checked.
///
/// # Errors
///
/// Returns an error when they are not installed, or belong to another plugin or
/// version.
pub fn selected_version_resources(
    root: &Path,
    plugin_id: &str,
    version: &SelectedVersion,
) -> Result<Option<InstalledResources>, InstalledArtifactError> {
    version_resources(&plugin_directory(root, plugin_id)?, version)
}

fn plugin_directory(root: &Path, plugin_id: &str) -> Result<PathBuf, InstalledArtifactError> {
    if plugin_id.starts_with('.') || Path::new(plugin_id).file_name() != Some(plugin_id.as_ref()) {
        return Err(invalid(root, "the plugin id is not a directory name"));
    }
    Ok(root.join(plugin_id))
}

fn read_selection(plugin_dir: &Path) -> Result<Option<PluginSelection>, InstalledArtifactError> {
    let path = plugin_dir.join(PLUGIN_SELECTION_FILE);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io(&path)(error)),
    };
    if !metadata.is_file() {
        return Err(invalid(&path, "plugin selection is not a regular file"));
    }
    if metadata.len() > MAX_SELECTION_BYTES {
        return Err(invalid(&path, "oversized plugin selection"));
    }
    let bytes = fs::read(&path).map_err(io(&path))?;
    let selection: PluginSelection = serde_json::from_slice(&bytes)
        .map_err(|error| invalid(&path, format!("invalid plugin selection: {error}")))?;
    if selection.format != PLUGIN_SELECTION_FORMAT {
        return Err(invalid(&path, "unsupported plugin selection format"));
    }
    if selection.plugin_id != directory_name(plugin_dir) {
        return Err(invalid(&path, "plugin selection names another plugin"));
    }
    Ok(Some(selection))
}

fn version_artifacts(
    plugin_dir: &Path,
    version: &SelectedVersion,
) -> Result<Vec<InstalledArtifact>, InstalledArtifactError> {
    let selection = plugin_dir.join(PLUGIN_SELECTION_FILE);
    let mut artifacts = Vec::new();
    for (component, name) in version.components.iter() {
        if !is_artifact_directory_name(name) {
            return Err(invalid(
                &selection,
                "plugin selection names a path, not an artifact",
            ));
        }
        let directory = plugin_dir.join(role_name(component)).join(name);
        if !files::is_file(&directory.join(ARTIFACT_RECEIPT_FILE)) {
            return Err(invalid(
                &selection,
                format!(
                    "the selected {} artifact {name} is not installed",
                    role_name(component)
                ),
            ));
        }
        let artifact = read_installed_artifact(&directory)?;
        if artifact.version != version.version {
            return Err(invalid(
                &selection,
                "the selected artifact states another version",
            ));
        }
        artifacts.push(artifact);
    }
    if artifacts.is_empty() && version.components.resources.is_none() {
        return Err(invalid(&selection, "the selected version has no component"));
    }
    Ok(artifacts)
}

fn version_resources(
    plugin_dir: &Path,
    version: &SelectedVersion,
) -> Result<Option<InstalledResources>, InstalledArtifactError> {
    let Some(name) = &version.components.resources else {
        return Ok(None);
    };
    let selection = plugin_dir.join(PLUGIN_SELECTION_FILE);
    if !is_digest(name) {
        return Err(invalid(
            &selection,
            "plugin selection names a path, not resource files",
        ));
    }
    let directory = plugin_dir.join(PLUGIN_RESOURCES_DIRECTORY).join(name);
    if !files::is_dir(&directory) {
        return Err(invalid(
            &selection,
            format!("the selected resource files {name} are not installed"),
        ));
    }
    let resources = read_installed_resources(&directory)?;
    if resources.version != version.version {
        return Err(invalid(
            &selection,
            "the selected resource files state another version",
        ));
    }
    Ok(Some(resources))
}

/// The resource files of a plugin without a selection, which may have only one
/// version of them.
fn only_resources(plugin_dir: &Path) -> Result<Option<InstalledResources>, InstalledArtifactError> {
    let place = plugin_dir.join(PLUGIN_RESOURCES_DIRECTORY);
    if !files::is_dir(&place) {
        return Ok(None);
    }
    let mut found = visible_directories(&place)?;
    found.retain(|directory| is_digest(&directory_name(directory)));
    match &found[..] {
        [] => Ok(None),
        [only] => read_installed_resources(only).map(Some),
        several => Err(invalid(
            &place,
            format!(
                "{} versions of its resource files are installed; remove all but the one to use",
                several.len()
            ),
        )),
    }
}

fn read_installed_resources(
    directory: &Path,
) -> Result<InstalledResources, InstalledArtifactError> {
    #[derive(serde::Deserialize)]
    struct Identity {
        id: String,
        version: String,
    }
    let path = regular_file(directory, PLUGIN_RESOURCES_DECLARATION, directory)?;
    if fs::metadata(&path).map_err(io(&path))?.len() > MAX_DECLARATION_BYTES {
        return Err(invalid(&path, "oversized declaration of resource files"));
    }
    let declaration = String::from_utf8(fs::read(&path).map_err(io(&path))?)
        .map_err(|_| invalid(&path, "declaration is not UTF-8"))?;
    let identity: Identity = bmux_toml::from_str(&declaration)
        .map_err(|error| invalid(&path, format!("invalid declaration: {error}")))?;
    let plugin_dir = directory.parent().and_then(Path::parent);
    if plugin_dir.map(directory_name).as_ref() != Some(&identity.id) {
        return Err(invalid(&path, "declaration names another plugin"));
    }
    Ok(InstalledResources {
        plugin_id: identity.id,
        version: identity.version,
        archive_sha256: directory_name(directory),
        directory: directory.to_path_buf(),
        declaration,
    })
}

/// `<library sha256>-<declaration sha256>`, both lowercase hexadecimal.
fn is_artifact_directory_name(name: &str) -> bool {
    name.split_once('-')
        .is_some_and(|(library, declaration)| is_digest(library) && is_digest(declaration))
}

/// A SHA-256 digest in lowercase hexadecimal.
fn is_digest(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn directory_name(path: &Path) -> String {
    path.file_name()
        .map_or_default(|name| name.to_string_lossy().into_owned())
}

fn ambiguous(plugin_dir: &Path, component: ComponentRole, count: usize) -> InstalledArtifactError {
    InstalledArtifactError::Ambiguous {
        path: plugin_dir.join(role_name(component)),
        plugin_id: directory_name(plugin_dir),
        component,
        count,
    }
}

/// Every artifact installed under `root`, of every plugin and component and
/// whichever is active, ordered by path. A missing root is an empty installation.
///
/// # Errors
///
/// Returns an error when the root cannot be read, or any receipt, layout or
/// declaration is malformed or disagrees with another: one bad artifact fails
/// the whole listing rather than silently disappearing from it.
pub fn discover_installed_artifacts(
    root: &Path,
) -> Result<Vec<InstalledArtifact>, InstalledArtifactError> {
    if !files::exists(root).map_err(io(root))? {
        return Ok(Vec::new());
    }
    let mut found = Vec::new();
    for plugin_dir in visible_directories(root)? {
        collect_artifacts(root, &plugin_dir, &mut found)?;
    }
    Ok(found)
}

/// Append every artifact of the plugin at `plugin_dir`.
fn collect_artifacts(
    root: &Path,
    plugin_dir: &Path,
    found: &mut Vec<InstalledArtifact>,
) -> Result<(), InstalledArtifactError> {
    for component_dir in visible_directories(plugin_dir)? {
        for artifact_dir in visible_directories(&component_dir)? {
            // A directory without a receipt is not an artifact.
            if !files::is_file(&artifact_dir.join(ARTIFACT_RECEIPT_FILE)) {
                continue;
            }
            if found.len() >= MAX_INSTALLED_ARTIFACTS {
                return Err(invalid(root, "installed artifact inventory limit exceeded"));
            }
            found.push(read_installed_artifact(&artifact_dir)?);
        }
    }
    Ok(())
}

/// The active `component` of each plugin under `root`, by plugin id: the one
/// its selection names, or the only installed one of a plugin without a
/// selection.
///
/// # Errors
///
/// Fails as a whole when any plugin cannot be read (use
/// [`discover_installed_plugins`] to keep the others): for a malformed
/// selection or a selected artifact that is missing or invalid and, for plugins
/// without a selection, the errors of [`discover_installed_artifacts`] and more
/// than one installed `component`: selection is never guessed.
pub fn discover_installed_components(
    root: &Path,
    component: ComponentRole,
) -> Result<BTreeMap<String, InstalledArtifact>, InstalledArtifactError> {
    if !files::exists(root).map_err(io(root))? {
        return Ok(BTreeMap::new());
    }
    let mut found = Vec::new();
    for plugin_dir in visible_directories(root)? {
        match read_selection(&plugin_dir)? {
            Some(PluginSelection {
                current: Some(current),
                ..
            }) => found.extend(version_artifacts(&plugin_dir, &current)?),
            Some(_) => {}
            None => collect_artifacts(root, &plugin_dir, &mut found)?,
        }
    }
    let mut by_plugin: BTreeMap<String, Vec<InstalledArtifact>> = BTreeMap::new();
    for artifact in found {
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
                return Err(ambiguous(
                    &root.join(&plugin_id),
                    component,
                    artifacts.len(),
                ));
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
        version: declaration.version,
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
    for entry in fs::read_dir_sorted(path).map_err(io(path))? {
        let hidden = entry.file_name().to_string_lossy().starts_with('.');
        if !hidden && files::is_dir(&entry.path()) {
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
    fn a_library_is_loaded_for_its_interface_and_only_a_strict_one_for_its_build() {
        let ours = bmux_plugin_sdk::PLUGIN_INTERFACE;
        for fits in host_compatibility() {
            assert_eq!(incompatible(&fits), None);
        }
        let newer = incompatible(&interface_compatibility(ours + 1)).unwrap();
        assert!(newer.contains("newer bmux"), "{newer}");
        let older = incompatible(&interface_compatibility(ours - 1)).unwrap();
        assert!(older.contains("update by its author"), "{older}");
        let other = incompatible("9.9.9+other").unwrap();
        assert!(other.contains("only with bmux 9.9.9+other"), "{other}");
    }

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
