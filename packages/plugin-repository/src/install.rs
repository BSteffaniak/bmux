//! Installing, activating, rolling back and removing plugins.
//!
//! Everything that changes the install root holds its lock, so any number of
//! processes can. Before, libraries and resource files are downloaded and checked in memory, then
//! prepared in a private directory hidden from readers of the layout; it is
//! inside the install root so that publishing is a rename within one filesystem.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use bmux_plugin::{
    ARTIFACT_RECEIPT_FILE, ARTIFACT_RECEIPT_SCHEMA_VERSION, InstalledArtifact, InstalledResources,
    PLUGIN_RESOURCES_DIRECTORY, PLUGIN_SELECTION_FILE, PLUGIN_SELECTION_FORMAT, PluginSelection,
    SelectedComponents, SelectedVersion, discover_installed_plugins, filesystem,
    read_plugin_selection, selected_version_artifacts, selected_version_resources,
};
use bmux_plugin_sdk::definition::ComponentRole;
use switchy_fs::standard::temp_dir::{Builder, TempDir};

use crate::catalog::current_version;
use crate::error::{Error, Result, io};
use crate::index::{Artifact, Release, ResourceArchive, is_valid_id};
use crate::inspect::{LibraryFacts, verify_library};
use crate::lock::FileLock;
use crate::plan::{InstallPlan, PlannedPlugin};
use crate::repositories::{Inner, PluginRepositories};
use crate::resources::{ResourceFiles, verify_archive};
use crate::state::write_json;

const STAGING_PREFIX: &str = ".staging-";
const LOCK_FILE: &str = ".lock";
const DECLARATION_FILE: &str = "plugin.toml";
/// Where in a plugin's directory the parts of its versions are.
const PLACES: [&str; 3] = ["backend", "frontend", PLUGIN_RESOURCES_DIRECTORY];

/// Plugins that are installed but not active yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedInstall {
    /// Dependencies before the plugins that need them.
    pub plugins: Vec<StagedPlugin>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedPlugin {
    pub plugin_id: String,
    pub version: SelectedVersion,
    /// The installed artifacts, for a running host to load.
    pub artifacts: Vec<InstalledArtifact>,
    /// The installed resource files, if the version has some.
    pub resources: Option<InstalledResources>,
    /// The version that is active until [`PluginRepositories::activate`].
    pub replaces: Option<SelectedVersion>,
    /// Whether the plugin lets a running host replace it.
    pub live_reload: bool,
}

/// Which artifact directories were deleted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Cleanup {
    pub removed: Vec<PathBuf>,
    /// Unneeded ones left because they are in use or could not be deleted;
    /// [`PluginRepositories::prune`] tries them again.
    pub kept: Vec<PathBuf>,
}

impl PluginRepositories {
    /// Download and check a plan's libraries and resource files and install them
    /// without activating any: whatever is active stays so, also after a restart.
    ///
    /// Each library must have the size and digest the signed index states, and
    /// the record inside it (read without loading it) must agree with the index
    /// about the plugin's id, version, component, capabilities, dependencies,
    /// live reload support, declaration and ABI. Resource files must be of that
    /// id and version, in an archive that says nothing else, within the limits
    /// [`ResourceFiles`] has.
    ///
    /// # Errors
    ///
    /// Fails for a plan with conflicts, for one the repositories or installed
    /// plugins have changed since ([`Error::Stale`]), and for a library that
    /// cannot be read or fails a check. Nothing of it is active then.
    pub async fn stage(&self, plan: &InstallPlan) -> Result<StagedInstall> {
        self.stage_with(plan, |_| {}).await
    }

    /// [`Self::stage`], telling `downloaded` how many of the plan's
    /// [`InstallPlan::download_bytes`] have arrived so far. It is called often,
    /// from the thread that downloads.
    ///
    /// # Errors
    ///
    /// As [`Self::stage`].
    pub async fn stage_with(
        &self,
        plan: &InstallPlan,
        downloaded: impl Fn(u64) + Send + 'static,
    ) -> Result<StagedInstall> {
        let plan = plan.clone();
        self.run(move |inner| inner.stage(&plan, &downloaded)).await
    }

    /// Make staged plugins the active versions, keeping the replaced ones for
    /// [`Self::rollback`]. Returns the new selections.
    ///
    /// # Errors
    ///
    /// Fails, leaving the active versions as they were, when something else
    /// changed a plugin since it was staged or a library is missing or damaged.
    pub async fn activate(&self, staged: &StagedInstall) -> Result<Vec<PluginSelection>> {
        let staged = staged.clone();
        self.run(move |inner| inner.activate(&staged)).await
    }

    /// [`Self::stage`] and [`Self::activate`] in one step, for a host that loads
    /// the plugins when it starts.
    ///
    /// # Errors
    ///
    /// As both.
    pub async fn apply(&self, plan: &InstallPlan) -> Result<Vec<PluginSelection>> {
        let plan = plan.clone();
        self.run(move |inner| inner.activate(&inner.stage(&plan, &|_| {})?))
            .await
    }

    /// Give up on staged plugins (when a running host could not load one, say)
    /// and delete their files, except directories listed in `in_use`.
    ///
    /// # Errors
    ///
    /// Fails when a selection cannot be read or written.
    pub async fn discard(&self, staged: &StagedInstall, in_use: Vec<PathBuf>) -> Result<Cleanup> {
        let staged = staged.clone();
        self.run(move |inner| inner.discard(&staged, &InUse::new(&in_use)))
            .await
    }

    /// Go back to the version active before the current one, which becomes the
    /// previous one: a second rollback undoes the first. Returns the new
    /// selection; [`PluginSelection::previous`] read beforehand is the version
    /// that will be active.
    ///
    /// # Errors
    ///
    /// Fails when there is no previous version or its files are missing or
    /// damaged.
    pub async fn rollback(&self, plugin_id: &str) -> Result<PluginSelection> {
        let id = plugin_id.to_owned();
        self.run(move |inner| inner.rollback(&id)).await
    }

    /// Remove a plugin: it is inactive from the first moment, then its files are
    /// deleted, except artifact directories listed in `in_use`.
    ///
    /// # Errors
    ///
    /// Fails when the plugin is not installed or cannot be made inactive.
    pub async fn remove(&self, plugin_id: &str, in_use: Vec<PathBuf>) -> Result<Cleanup> {
        let id = plugin_id.to_owned();
        self.run(move |inner| {
            let cleanup = inner.remove(&id, &InUse::new(&in_use))?;
            // The plugin is gone either way; the next prune tries again.
            let _ = inner.forget_unused_files();
            Ok(cleanup)
        })
        .await
    }

    /// Delete installed versions that are neither active, previous nor staged,
    /// except directories listed in `in_use`, and what interrupted downloads
    /// left behind. Plugins without a selection are left alone.
    ///
    /// # Errors
    ///
    /// Fails when the install root cannot be read.
    pub async fn prune(&self, in_use: Vec<PathBuf>) -> Result<Cleanup> {
        self.run(move |inner| {
            let cleanup = inner.prune(&InUse::new(&in_use))?;
            inner.forget_unused_files()?;
            Ok(cleanup)
        })
        .await
    }
}

/// Artifact directories a caller still uses, by plugin, component and name, so
/// it does not matter how the caller spells the root.
struct InUse(BTreeSet<PathBuf>);

impl InUse {
    fn new(directories: &[PathBuf]) -> Self {
        Self(
            directories
                .iter()
                .filter_map(|directory| artifact_key(directory))
                .collect(),
        )
    }

    fn contains(&self, directory: &Path) -> bool {
        artifact_key(directory).is_some_and(|key| self.0.contains(&key))
    }
}

fn artifact_key(directory: &Path) -> Option<PathBuf> {
    let component = directory.parent()?;
    let plugin = component.parent()?;
    Some(
        Path::new(plugin.file_name()?)
            .join(component.file_name()?)
            .join(directory.file_name()?),
    )
}

/// A private directory for downloads, deleted when dropped. Its lock tells a
/// download in progress from one that was interrupted.
struct Staging {
    // Released before the directory is deleted, which Windows requires.
    _lock: FileLock,
    directory: TempDir,
}

impl Staging {
    /// Where the artifact of `release` is prepared, as a layout of its own.
    fn root(&self) -> PathBuf {
        self.directory.path().join("layout")
    }
}

impl Inner {
    fn root(&self) -> &Path {
        &self.config.install_root
    }

    fn lock_root(&self) -> Result<FileLock> {
        let root = self.root();
        fs::create_dir_all(root).map_err(io(root))?;
        let path = root.join(LOCK_FILE);
        FileLock::acquire(&path).map_err(io(&path))
    }

    fn stage(&self, plan: &InstallPlan, downloaded: &dyn Fn(u64)) -> Result<StagedInstall> {
        if !plan.conflicts.is_empty() {
            return Err(Error::Conflicts(plan.conflicts.clone()));
        }
        if let Some(files) = &plan.files {
            self.record_files(files)?;
        }
        self.check_sources(plan)?;
        let staging = {
            let _lock = self.lock_root()?;
            self.remove_interrupted()?;
            self.new_staging()?
        };
        let mut arrived = 0;
        for step in &plan.steps {
            let release = &step.source.release;
            for artifact in &step.source.artifacts {
                if let Some(installed) = self.intact(&step.plugin_id, release, artifact) {
                    let path = &installed.library_path;
                    let bytes = fs::read(path).map_err(io(path))?;
                    verify_library(&bytes, release, artifact)?;
                } else {
                    self.download(&staging, step, artifact, &|bytes| {
                        downloaded(arrived + bytes);
                    })?;
                    arrived += artifact.size;
                }
            }
            if let Some(archive) = &step.source.resources
                && !self.has_resources(&step.plugin_id, &release.version, archive)
            {
                self.download_resources(&staging, step, archive, &|bytes| {
                    downloaded(arrived + bytes);
                })?;
                arrived += archive.size;
            }
        }
        let _lock = self.lock_root()?;
        let installed = plan
            .steps
            .iter()
            .map(|step| self.install(&staging, step))
            .collect::<Result<_>>();
        if installed.is_err() {
            let steps = plan.steps.iter();
            let staged = steps.map(|step| (step.plugin_id.as_str(), &step.source.selected));
            // Best effort: the error that stopped the installation is reported.
            let _ = self.unstage(staged, &InUse::new(&[]));
        }
        Ok(StagedInstall {
            plugins: installed?,
        })
    }

    /// The plan's repositories are still what the user saw and approved.
    fn check_sources(&self, plan: &InstallPlan) -> Result<()> {
        let state = self.state.load()?;
        for step in &plan.steps {
            let repository = state.repository(&self.config.builtin, &step.repository)?;
            if let Some(change) = repository.pending_key_change() {
                return Err(Error::KeyChanged(Box::new(change)));
            }
            if repository.key != step.source.key
                || repository.record.revision != step.source.revision
            {
                return Err(Error::Stale(format!(
                    "the repository '{}' has changed",
                    step.repository
                )));
            }
            // Checks its expiry again.
            self.cached_index(&repository)?;
        }
        Ok(())
    }

    fn new_staging(&self) -> Result<Staging> {
        let root = self.root();
        let directory = Builder::new()
            .prefix(STAGING_PREFIX)
            .tempdir_in(root)
            .map_err(io(root))?;
        let path = directory.path().join(LOCK_FILE);
        let lock = FileLock::acquire(&path).map_err(io(&path))?;
        Ok(Staging {
            _lock: lock,
            directory,
        })
    }

    /// Delete the staging directories of downloads that no longer run. The
    /// caller holds the root lock, under which they are created.
    fn remove_interrupted(&self) -> Result<()> {
        let root = self.root();
        for entry in fs::read_dir(root).map_err(io(root))? {
            let entry = entry.map_err(io(root))?;
            if !entry
                .file_name()
                .to_string_lossy()
                .starts_with(STAGING_PREFIX)
            {
                continue;
            }
            let path = entry.path();
            // Neither a busy one nor one that cannot be deleted is in the way.
            if matches!(FileLock::try_acquire(&path.join(LOCK_FILE)), Ok(Some(_))) {
                let _ = fs::remove_dir_all(&path);
            }
        }
        Ok(())
    }

    /// Download one library into `staging`, check it and lay it out as it will
    /// be installed.
    fn download(
        &self,
        staging: &Staging,
        step: &PlannedPlugin,
        artifact: &Artifact,
        downloaded: &dyn Fn(u64),
    ) -> Result<()> {
        let release = &step.source.release;
        let limit = self.config.limits.library_bytes;
        if artifact.size > limit {
            return Err(Error::TooLarge {
                what: format!("the library of '{}'", step.plugin_id),
                limit,
            });
        }
        let library =
            self.fetcher
                .file(&step.location, &artifact.file, artifact.size, downloaded)?;
        let facts = verify_library(&library, release, artifact)?;
        let layout = staging.root();
        lay_out(&layout, &facts, artifact, &library)?;
        // The reader every host uses accepts exactly what will be published.
        for installed in
            selected_version_artifacts(&layout, &facts.id, &one_component(release, artifact))?
        {
            installed.verify_library()?;
        }
        Ok(())
    }

    /// Download resource files into `staging`, check them and lay them out as
    /// they will be installed.
    fn download_resources(
        &self,
        staging: &Staging,
        step: &PlannedPlugin,
        archive: &ResourceArchive,
        downloaded: &dyn Fn(u64),
    ) -> Result<()> {
        let limit = self.config.limits.resource_bytes;
        if archive.size > limit {
            return Err(Error::TooLarge {
                what: format!("the archive of resource files of '{}'", step.plugin_id),
                limit,
            });
        }
        let bytes = self
            .fetcher
            .file(&step.location, &archive.file, archive.size, downloaded)?;
        let files = verify_archive(&bytes, &step.source.release, archive)?;
        let layout = staging.root();
        files.lay_out(&layout.join(resources_directory(&step.plugin_id, archive)))?;
        // As the reader every host uses sees them.
        let version = &step.source.release.version;
        check_resources(&layout, &step.plugin_id, version, archive)
    }

    /// Whether the resource files are installed, and undamaged.
    pub fn has_resources(&self, id: &str, version: &str, archive: &ResourceArchive) -> bool {
        check_resources(self.root(), id, version, archive).is_ok()
    }

    /// Publish one plugin's prepared artifacts, recorded as staged. The caller
    /// holds the root lock.
    fn install(&self, staging: &Staging, step: &PlannedPlugin) -> Result<StagedPlugin> {
        let root = self.root();
        let id = &step.plugin_id;
        let source = &step.source;
        let changed = || Error::Stale(format!("the installed '{id}' has changed"));
        let (selection, current) = match self.active(id) {
            Ok(found) => found,
            Err(_) if source.replace_damaged => (None, None),
            Err(error) => return Err(error),
        };
        if current != source.current {
            return Err(changed());
        }
        // First, so that new artifacts are never taken for active ones: without
        // a selection an only artifact is active.
        self.save(&PluginSelection {
            format: PLUGIN_SELECTION_FORMAT,
            plugin_id: id.clone(),
            current: current.clone(),
            previous: selection.and_then(|selection| selection.previous),
            staged: Some(source.selected.clone()),
        })?;
        for artifact in &source.artifacts {
            if self.intact(id, &source.release, artifact).is_some() {
                continue;
            }
            let place = artifact_directory(id, artifact.component, &artifact.directory());
            self.publish(staging, &place, &artifact.directory(), changed)?;
        }
        if let Some(archive) = &source.resources
            && !self.has_resources(id, &source.release.version, archive)
        {
            let place = resources_directory(id, archive);
            self.publish(staging, &place, &archive.sha256, changed)?;
        }
        Ok(StagedPlugin {
            plugin_id: id.clone(),
            artifacts: selected_version_artifacts(root, id, &source.selected)?,
            resources: selected_version_resources(root, id, &source.selected)?,
            version: source.selected.clone(),
            replaces: current,
            live_reload: step.live_reload,
        })
    }

    /// Move what was prepared at `place` in `staging` to its place in the install
    /// root. `changed` is the error when nothing was.
    fn publish(
        &self,
        staging: &Staging,
        place: &Path,
        name: &str,
        changed: impl Fn() -> Error,
    ) -> Result<()> {
        let root = self.root();
        let destination = root.join(place);
        let prepared = staging.root().join(place);
        if !prepared.is_dir() {
            return Err(changed());
        }
        if fs::symlink_metadata(&destination).is_ok() {
            // A damaged one in its place.
            let aside = staging.directory.path().join(name);
            fs::rename(&destination, &aside).map_err(io(&destination))?;
        }
        let parent = destination.parent().unwrap_or(root);
        fs::create_dir_all(parent).map_err(io(parent))?;
        filesystem::rename_new(&prepared, &destination).map_err(io(&destination))
    }

    /// The selection of a plugin and its active version, which one without a
    /// selection may have too.
    fn active(&self, id: &str) -> Result<(Option<PluginSelection>, Option<SelectedVersion>)> {
        let Some(plugin) = discover_installed_plugins(self.root())?.remove(id) else {
            return Ok((None, None));
        };
        let plugin = plugin?;
        let current = current_version(&plugin)
            .map_err(|reason| Error::Stale(format!("the installed '{id}' is damaged: {reason}")))?;
        Ok((plugin.selection, current))
    }

    /// The installed artifact, if it is there with the right bytes.
    fn intact(
        &self,
        id: &str,
        release: &Release,
        artifact: &Artifact,
    ) -> Option<InstalledArtifact> {
        selected_version_artifacts(self.root(), id, &one_component(release, artifact))
            .ok()?
            .into_iter()
            .next()
            .filter(|installed| installed.verify_library().is_ok())
    }

    pub fn is_intact(&self, id: &str, release: &Release, artifact: &Artifact) -> bool {
        self.intact(id, release, artifact).is_some()
    }

    fn save(&self, selection: &PluginSelection) -> Result<()> {
        let directory = self.root().join(&selection.plugin_id);
        fs::create_dir_all(&directory).map_err(io(&directory))?;
        write_json(&directory.join(PLUGIN_SELECTION_FILE), selection)
    }

    /// `version` is installed and undamaged.
    fn check_version(&self, id: &str, version: &SelectedVersion) -> Result<()> {
        for artifact in selected_version_artifacts(self.root(), id, version)? {
            artifact.verify_library()?;
        }
        selected_version_resources(self.root(), id, version)?
            .map_or(Ok(()), |resources| verify_resources(&resources))
    }

    fn activate(&self, staged: &StagedInstall) -> Result<Vec<PluginSelection>> {
        let _lock = self.lock_root()?;
        let mut changes = Vec::new();
        for StagedPlugin {
            plugin_id, version, ..
        } in &staged.plugins
        {
            let selection = read_plugin_selection(self.root(), plugin_id)?;
            let Some(old) = selection.filter(|selection| {
                selection.staged.as_ref() == Some(version)
                    || (selection.staged.is_none() && selection.current.as_ref() == Some(version))
            }) else {
                return Err(Error::Stale(format!(
                    "'{plugin_id}' {} is no longer staged",
                    version.version
                )));
            };
            self.check_version(plugin_id, version)?;
            let mut new = old.clone();
            if new.staged.take().is_some() && old.current.as_ref() != Some(version) {
                new.previous = new.current.replace(version.clone());
            }
            changes.push((old, new));
        }
        for (index, (_, new)) in changes.iter().enumerate() {
            if let Err(error) = self.save(new) {
                for (old, _) in &changes[..index] {
                    // Best effort: the error that stopped the change is reported.
                    let _ = self.save(old);
                }
                return Err(error);
            }
        }
        Ok(changes.into_iter().map(|(_, new)| new).collect())
    }

    fn discard(&self, staged: &StagedInstall, in_use: &InUse) -> Result<Cleanup> {
        let _lock = self.lock_root()?;
        let plugins = staged.plugins.iter();
        self.unstage(
            plugins.map(|plugin| (plugin.plugin_id.as_str(), &plugin.version)),
            in_use,
        )
    }

    /// Forget those of the given versions that are still staged. The caller holds
    /// the root lock.
    fn unstage<'a>(
        &self,
        staged: impl Iterator<Item = (&'a str, &'a SelectedVersion)>,
        in_use: &InUse,
    ) -> Result<Cleanup> {
        let mut cleanup = Cleanup::default();
        for (id, version) in staged {
            let selection = read_plugin_selection(self.root(), id)?;
            let Some(mut selection) =
                selection.filter(|selection| selection.staged.as_ref() == Some(version))
            else {
                continue;
            };
            selection.staged = None;
            self.save(&selection)?;
            self.sweep(&selection, Some(version), in_use, &mut cleanup);
        }
        Ok(cleanup)
    }

    fn rollback(&self, id: &str) -> Result<PluginSelection> {
        let _lock = self.lock_root()?;
        let mut selection = read_plugin_selection(self.root(), id)?
            .ok_or_else(|| Error::NoPreviousVersion(id.to_owned()))?;
        let previous = selection
            .previous
            .take()
            .ok_or_else(|| Error::NoPreviousVersion(id.to_owned()))?;
        self.check_version(id, &previous)?;
        selection.previous = selection.current.replace(previous);
        self.save(&selection)?;
        Ok(selection)
    }

    fn remove(&self, id: &str, in_use: &InUse) -> Result<Cleanup> {
        let _lock = self.lock_root()?;
        // A valid id is a plain directory name.
        let installed = is_valid_id(id) && {
            let directory = self.root().join(id);
            // A selection that cannot be read is removed like any other.
            directory.join(PLUGIN_SELECTION_FILE).exists() || has_artifacts(&directory)
        };
        if !installed {
            return Err(Error::NotInstalled(id.to_owned()));
        }
        let selection = PluginSelection {
            format: PLUGIN_SELECTION_FORMAT,
            plugin_id: id.to_owned(),
            current: None,
            previous: None,
            staged: None,
        };
        // First, so that files left behind are never taken for an active plugin.
        self.save(&selection)?;
        let mut cleanup = Cleanup::default();
        self.sweep(&selection, None, in_use, &mut cleanup);
        Ok(cleanup)
    }

    fn prune(&self, in_use: &InUse) -> Result<Cleanup> {
        let _lock = self.lock_root()?;
        self.remove_interrupted()?;
        let mut cleanup = Cleanup::default();
        for plugin in discover_installed_plugins(self.root())?.into_values() {
            if let Ok(selection) = plugin.map(|plugin| plugin.selection)
                && let Some(selection) = selection
            {
                self.sweep(&selection, None, in_use, &mut cleanup);
            }
        }
        Ok(cleanup)
    }

    /// Delete a plugin's artifacts that `selection` does not name (of those
    /// only `only`'s, if given), and the plugin's directory once a selection
    /// that names nothing has no artifacts left.
    fn sweep(
        &self,
        selection: &PluginSelection,
        only: Option<&SelectedVersion>,
        in_use: &InUse,
        cleanup: &mut Cleanup,
    ) {
        let plugin = self.root().join(&selection.plugin_id);
        let named = [&selection.current, &selection.previous, &selection.staged];
        let is_part = |version: &SelectedVersion, place: &str, name: &str| {
            version
                .components
                .directories()
                .any(|entry| entry == (place, name))
        };
        for place in PLACES {
            for directory in artifact_directories(&plugin.join(place)) {
                let name = directory
                    .file_name()
                    .map_or_default(|name| name.to_string_lossy().into_owned());
                let needed = named
                    .iter()
                    .copied()
                    .flatten()
                    .any(|version| is_part(version, place, &name));
                if needed || only.is_some_and(|only| !is_part(only, place, &name)) {
                    continue;
                }
                if !in_use.contains(&directory) && fs::remove_dir_all(&directory).is_ok() {
                    cleanup.removed.push(directory);
                } else {
                    cleanup.kept.push(directory);
                }
            }
        }
        if named.iter().all(|version| version.is_none()) && !has_artifacts(&plugin) {
            // Deletes directories only when empty; one left empty is no plugin.
            let _ = fs::remove_file(plugin.join(PLUGIN_SELECTION_FILE));
            for place in PLACES {
                let _ = fs::remove_dir(plugin.join(place));
            }
            let _ = fs::remove_dir(&plugin);
        }
    }
}

/// Write the artifact of `facts` and its checked `library` under `layout`.
fn lay_out(layout: &Path, facts: &LibraryFacts, artifact: &Artifact, library: &[u8]) -> Result<()> {
    let directory = layout.join(artifact_directory(
        &facts.id,
        facts.component,
        &artifact.directory(),
    ));
    fs::create_dir_all(&directory).map_err(io(&directory))?;
    let stem: String = facts
        .id
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character
            } else {
                '_'
            }
        })
        .collect();
    let library_name = match facts.extension {
        "dll" => format!("{stem}.dll"),
        extension => format!("lib{stem}.{extension}"),
    };
    let receipt = serde_json::json!({
        "schema_version": ARTIFACT_RECEIPT_SCHEMA_VERSION,
        "plugin_id": facts.id,
        "component": facts.component,
        "sha256": facts.library_sha256,
        "declaration_sha256": facts.declaration_sha256,
        "library": library_name,
        "declaration": DECLARATION_FILE,
        "shared_descriptor": facts.descriptor,
    });
    let library_path = directory.join(library_name);
    filesystem::publish_new(&library_path, library).map_err(io(&library_path))?;
    let declaration = directory.join(DECLARATION_FILE);
    filesystem::publish_new(&declaration, facts.declaration.as_bytes())
        .map_err(io(&declaration))?;
    let receipt_path = directory.join(ARTIFACT_RECEIPT_FILE);
    write_json(&receipt_path, &receipt)?;
    // The loader shares one image of an executable library between processes; it
    // copies any other for each.
    set_mode(&library_path, 0o755).map_err(io(&library_path))?;
    for file in [&declaration, &receipt_path] {
        make_readable(file).map_err(io(file))?;
    }
    Ok(())
}

/// Give a file the mode a packaged one has: temporary files are created private,
/// but other users may run the host or read a published folder.
pub fn make_readable(path: &Path) -> std::io::Result<()> {
    set_mode(path, 0o644)
}

// Systems without file modes do nothing here; the callers handle the same result on all.
#[cfg_attr(
    not(unix),
    allow(clippy::missing_const_for_fn, clippy::unnecessary_wraps)
)]
fn set_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
        Ok(())
    }
}

/// `release` reduced to one component, to read that artifact.
fn one_component(release: &Release, artifact: &Artifact) -> SelectedVersion {
    let mut components = SelectedComponents::default();
    components.set(artifact.component, artifact.directory());
    SelectedVersion {
        version: release.version.clone(),
        components,
        origin: None,
        compatibility: None,
        only: None,
    }
}

/// An artifact's place below the install root.
fn artifact_directory(id: &str, component: ComponentRole, name: &str) -> PathBuf {
    Path::new(id).join(role_name(component)).join(name)
}

/// The place of resource files below the install root.
fn resources_directory(id: &str, archive: &ResourceArchive) -> PathBuf {
    Path::new(id)
        .join(PLUGIN_RESOURCES_DIRECTORY)
        .join(&archive.sha256)
}

/// Refuse resource files that are not in the layout at `root`, or not as
/// `archive` had them.
fn check_resources(root: &Path, id: &str, version: &str, archive: &ResourceArchive) -> Result<()> {
    let version = SelectedVersion {
        version: version.to_owned(),
        components: SelectedComponents {
            resources: Some(archive.sha256.clone()),
            ..SelectedComponents::default()
        },
        origin: None,
        compatibility: None,
        only: None,
    };
    selected_version_resources(root, id, &version)?
        .map_or_else(|| Err(damaged(id)), |found| verify_resources(&found))
}

/// The files make the archive again they came in.
fn verify_resources(resources: &InstalledResources) -> Result<()> {
    ResourceFiles::read(&resources.directory)
        .ok()
        .filter(|files| files.sha256() == resources.archive_sha256)
        .map_or_else(|| Err(damaged(&resources.plugin_id)), |_| Ok(()))
}

fn damaged(id: &str) -> Error {
    Error::DamagedResources(id.to_owned())
}

const fn role_name(component: ComponentRole) -> &'static str {
    match component {
        ComponentRole::Backend => "backend",
        ComponentRole::Frontend => "frontend",
    }
}

/// The visible directories in a component's directory; none when it is missing.
fn artifact_directories(component: &Path) -> Vec<PathBuf> {
    let mut directories: Vec<_> = fs::read_dir(component)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    directories.sort();
    directories
}

fn has_artifacts(plugin: &Path) -> bool {
    PLACES
        .into_iter()
        .any(|place| !artifact_directories(&plugin.join(place)).is_empty())
}
