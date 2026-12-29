//! Deciding what to install.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use bmux_plugin::{SelectedVersion, SelectionOrigin, discover_installed_plugins};
use bmux_plugin_sdk::definition::ComponentRole;
use iroh_base::PublicKey;

use crate::catalog::{
    Availability, ChosenFiles, LoadedRepository, capabilities, choose_files, current_version,
    dependencies, origin_id, replaces,
};
use crate::error::{Error, Result};
use crate::files::FilesIndex;
use crate::index::{self, Artifact, Dependency, Expected, Refusal, Release, ResourceArchive};
use crate::location::{PluginFiles, RepositoryLocation};
use crate::repositories::{Inner, PluginRepositories, RepositoryInfo};
use crate::state::Repository;
use crate::version;

/// More rounds than any sane dependency graph needs.
const MAX_ROUNDS: usize = 1_000;

/// What the user asks for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlanRequest {
    /// The plugins to install, or to update when they are installed.
    pub plugins: Vec<PluginRequest>,
    /// Plugins the host has from elsewhere (a development folder, say) and
    /// their versions, besides the bundled ones. They satisfy dependencies and
    /// are never installed over.
    pub present: BTreeMap<String, String>,
    pub parts: Parts,
}

/// Which components of the plugins a plan installs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Parts {
    #[default]
    All,
    /// Those a plugin was installed with.
    AsInstalled,
    /// This one alone, unless the plugin is already here with others.
    Only(ComponentRole),
}

impl PlanRequest {
    /// Install or update one plugin.
    #[must_use]
    pub fn plugin(plugin: PluginRequest) -> Self {
        Self {
            plugins: vec![plugin],
            ..Self::default()
        }
    }
}

/// One plugin to install or update.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginRequest {
    pub plugin_id: String,
    /// The repository to take it from. Needed when several offer the plugin; an
    /// installed plugin comes from its own repository.
    pub repository: Option<String>,
    /// This exact version, which may be older than the installed one, instead of
    /// the newest one that fits.
    pub version: Option<String>,
    /// Replace an installed plugin that came from another repository, was
    /// installed by hand or is damaged. Only on the user's explicit wish.
    pub change_origin: bool,
}

impl PluginRequest {
    #[must_use]
    pub fn new(plugin_id: impl Into<String>) -> Self {
        Self {
            plugin_id: plugin_id.into(),
            ..Self::default()
        }
    }
}

/// What a request would do. Show it before [`PluginRepositories::stage`].
#[derive(Debug, Clone, Default)]
pub struct InstallPlan {
    /// What to install, dependencies before the plugins that need them.
    pub steps: Vec<PlannedPlugin>,
    /// Requested plugins that already have the version they would get.
    pub unchanged: Vec<String>,
    /// Why the plan cannot be installed; empty when it can.
    pub conflicts: Vec<Conflict>,
    /// Bytes to download: the files that are not installed yet.
    pub download_bytes: u64,
    /// The plain files it installs from. Staging remembers their place.
    pub(crate) files: Option<FilesIndex>,
}

/// One plugin to install.
#[derive(Debug, Clone)]
pub struct PlannedPlugin {
    pub plugin_id: String,
    pub version: String,
    pub name: String,
    pub description: String,
    pub publisher: String,
    /// The id and the name of the repository it comes from.
    pub repository: String,
    pub repository_name: String,
    pub location: RepositoryLocation,
    pub third_party: bool,
    /// The active version it replaces.
    pub replaces: Option<String>,
    /// A newer version that other plugins' requirements rule out.
    pub held_back: Option<String>,
    /// Whether it was asked for, rather than needed by another.
    pub requested: bool,
    pub capabilities: Vec<String>,
    pub optional_capabilities: Vec<String>,
    /// Capabilities of either kind that the replaced version did not declare.
    pub added_capabilities: Vec<String>,
    pub dependencies: Vec<Dependency>,
    /// Whether a running host may replace or remove the plugin.
    pub live_reload: bool,
    /// None for a package of resource files alone, which runs no code.
    pub components: Vec<PlannedComponent>,
    pub resources: Option<PlannedResources>,
    pub(crate) source: PlanSource,
}

impl PlannedPlugin {
    /// Whether an approved key signed what the repository says about it.
    #[must_use]
    pub const fn is_signed(&self) -> bool {
        self.source.key.is_some()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedComponent {
    pub component: ComponentRole,
    pub size: u64,
    pub library_sha256: String,
    /// Whether the library is already installed, so nothing is downloaded.
    pub installed: bool,
}

/// The archive of a release's resource files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedResources {
    pub size: u64,
    pub sha256: String,
    /// Whether the files are already installed, so nothing is downloaded.
    pub installed: bool,
}

/// What a plan was made from; staging refuses it once this has changed.
#[derive(Debug, Clone)]
pub struct PlanSource {
    pub release: Release,
    pub artifacts: Vec<Artifact>,
    pub resources: Option<ResourceArchive>,
    pub key: Option<PublicKey>,
    pub revision: Option<u64>,
    /// The version staging installs.
    pub selected: SelectedVersion,
    /// The version active when the plan was made.
    pub current: Option<SelectedVersion>,
    /// Whether the user agreed to replace a damaged installation.
    pub replace_damaged: bool,
}

/// Why a request cannot be carried out.
#[derive(Debug, Clone, PartialEq, Eq, switchy_error_derive::Error)]
pub enum Conflict {
    #[error("the host provides '{plugin_id}' itself; it is never replaced")]
    ProvidedByHost { plugin_id: String },
    #[error("no repository offers '{plugin_id}'{}", which_need(needed_by))]
    NotFound {
        plugin_id: String,
        /// The plugins that need it; empty when it was requested.
        needed_by: Vec<String>,
    },
    #[error("several repositories offer '{plugin_id}' ({}); choose one", repositories.join(", "))]
    Ambiguous {
        plugin_id: String,
        repositories: Vec<String>,
    },
    #[error(
        "'{plugin_id}' was installed {}; nothing from elsewhere replaces it unless you ask to change where it comes from",
        installed_from.as_ref().map_or_else(|| "by hand".to_owned(), |id| format!("from {id}"))
    )]
    OtherOrigin {
        plugin_id: String,
        /// The id of its repository; `None` when installed by hand.
        installed_from: Option<String>,
    },
    #[error("the repository '{repository}' of '{plugin_id}' cannot be used: {reason}")]
    RepositoryUnavailable {
        plugin_id: String,
        repository: String,
        reason: String,
    },
    #[error("'{plugin_id}' cannot be used here: {reason}")]
    Incompatible {
        plugin_id: String,
        reason: Availability,
    },
    #[error("no version of '{plugin_id}' is {}", requirements.join(" and "))]
    NoVersion {
        plugin_id: String,
        /// Each requirement and where it comes from.
        requirements: Vec<String>,
    },
    #[error("the host has '{plugin_id}' {version}, but needed is {}", requirements.join(" and "))]
    HostVersion {
        plugin_id: String,
        version: String,
        requirements: Vec<String>,
    },
    #[error("the installed '{plugin_id}' is damaged: {reason}")]
    Damaged { plugin_id: String, reason: String },
    #[error("the plugins' requirements could not be resolved together")]
    Unresolvable,
}

fn which_need(plugins: &[String]) -> String {
    if plugins.is_empty() {
        String::new()
    } else {
        format!(", which {} needs", plugins.join(" and "))
    }
}

impl PluginRepositories {
    /// Work out what installing or updating the requested plugins takes, from
    /// the last good indexes and the installed plugins. Nothing is changed.
    ///
    /// # Errors
    ///
    /// Fails when the repository list or the install root cannot be read. What
    /// stands in the way of the request itself is in [`InstallPlan::conflicts`].
    pub async fn plan(&self, request: PlanRequest) -> Result<InstallPlan> {
        self.run(move |inner| inner.plan(request)).await
    }

    /// Read the plugin libraries at `files` and plan installing every plugin
    /// among them, or updating it. Nothing is stored or changed. `change_origin`
    /// and `present` are as in [`PluginRequest`] and [`PlanRequest`].
    ///
    /// # Errors
    ///
    /// Fails when the files cannot be read, or none is a plugin for this
    /// system, and with [`Error::SignedOnly`] where only signed repositories
    /// are accepted.
    pub async fn plan_files(
        &self,
        files: PluginFiles,
        change_origin: bool,
        present: BTreeMap<String, String>,
    ) -> Result<InstallPlan> {
        let request = PlanRequest {
            present,
            ..PlanRequest::default()
        };
        self.run(move |inner| inner.plan_files(files, request, change_origin))
            .await
    }

    /// Plan installing just what `request` names of the plugins at `files`,
    /// wherever it says they come from; every one when it names none. Otherwise
    /// as [`Self::plan_files`].
    ///
    /// # Errors
    ///
    /// As [`Self::plan_files`].
    pub async fn plan_some_files(
        &self,
        files: PluginFiles,
        request: PlanRequest,
    ) -> Result<InstallPlan> {
        self.run(move |inner| inner.plan_files(files, request, false))
            .await
    }

    /// Plan updating the plugins installed from a repository: all of them, or
    /// those `named`.
    ///
    /// # Errors
    ///
    /// As [`Self::plan`].
    pub async fn plan_updates(
        &self,
        named: Vec<String>,
        present: BTreeMap<String, String>,
    ) -> Result<InstallPlan> {
        self.run(move |inner| {
            let plugins = discover_installed_plugins(&inner.config.install_root)?
                .into_iter()
                .filter(|(id, _)| {
                    (named.is_empty() || named.contains(id))
                        && !inner.config.bundled.contains_key(id)
                        && !present.contains_key(id)
                })
                .filter(|(_, plugin)| {
                    plugin.as_ref().is_ok_and(|plugin| {
                        matches!(current_version(plugin), Ok(Some(current)) if current.origin.is_some())
                    })
                })
                .map(|(id, _)| PluginRequest::new(id))
                .collect();
            inner.plan(PlanRequest {
                plugins,
                present,
                parts: Parts::AsInstalled,
            })
        })
        .await
    }
}

/// An installed plugin's active version.
struct Current {
    version: SelectedVersion,
    dependencies: Vec<Dependency>,
    capabilities: BTreeSet<String>,
}

/// A release picked for a plugin.
struct Choice<'a> {
    repository: &'a LoadedRepository,
    release: &'a Release,
    files: ChosenFiles<'a>,
    newest: &'a str,
}

struct Requirement {
    plugin: String,
    version_req: String,
    required: bool,
}

impl fmt::Display for Requirement {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} (for '{}')", self.version_req, self.plugin)
    }
}

struct Resolver<'a> {
    inner: &'a Inner,
    repositories: &'a [LoadedRepository],
    /// Versions the host provides itself.
    host: BTreeMap<String, String>,
    requests: BTreeMap<String, PluginRequest>,
    parts: Parts,
    installed: BTreeMap<String, Current>,
    damaged: BTreeMap<String, String>,
    chosen: BTreeMap<String, Choice<'a>>,
    failed: BTreeSet<String>,
    conflicts: Vec<Conflict>,
}

impl Inner {
    fn plan_files(
        &self,
        files: PluginFiles,
        mut request: PlanRequest,
        change_origin: bool,
    ) -> Result<InstallPlan> {
        if self.config.signed_only {
            return Err(Error::SignedOnly);
        }
        let location = RepositoryLocation::Files(files).resolved()?;
        let RepositoryLocation::Files(files) = &location else {
            unreachable!("resolving keeps the kind of a location");
        };
        let id = location.id();
        let mut repository = self
            .state
            .load()?
            .repository(&self.config.builtin, &id)
            .unwrap_or_else(|_| Repository::new(location.clone(), None));
        let made = self.read_files(&repository, files)?;
        let index = match &made {
            None => self.cached_index(&repository)?,
            Some(made) => index::verify(&made.bytes, &Expected::Unsigned)
                .map_err(|refusal| match refusal {
                    Refusal::Error(error) => error,
                    Refusal::OtherKey(_) => Error::Signature,
                })?
                .index()?,
        };
        repository.record.revision = Some(index.revision);
        if request.plugins.is_empty() {
            let all = index.plugins.iter().map(|release| PluginRequest {
                change_origin,
                ..PluginRequest::new(release.id.clone())
            });
            request.plugins.extend(all);
        }
        for plugin in &mut request.plugins {
            plugin.repository = Some(id.clone());
        }
        let mut repositories = self.load_repositories()?;
        repositories.retain(|repository| repository.info.id != id);
        let (info, index) = Self::describe(&repository, Ok(index));
        repositories.push(LoadedRepository { info, index });
        Ok(InstallPlan {
            files: made,
            ..self.plan_from(request, &repositories)?
        })
    }

    fn plan(&self, request: PlanRequest) -> Result<InstallPlan> {
        self.plan_from(request, &self.load_repositories()?)
    }

    fn plan_from(
        &self,
        request: PlanRequest,
        repositories: &[LoadedRepository],
    ) -> Result<InstallPlan> {
        let mut host = request.present;
        host.extend(self.config.bundled.clone());
        let mut installed = BTreeMap::new();
        let mut damaged = BTreeMap::new();
        for (id, plugin) in discover_installed_plugins(&self.config.install_root)? {
            let found = plugin
                .map_err(|error| error.to_string())
                .and_then(|plugin| Ok((current_version(&plugin)?, plugin)));
            match found {
                Ok((Some(version), plugin)) => {
                    installed.insert(
                        id,
                        Current {
                            version,
                            dependencies: dependencies(&plugin),
                            capabilities: capabilities(&plugin),
                        },
                    );
                }
                Ok((None, _)) => {}
                Err(reason) => {
                    damaged.insert(id, reason);
                }
            }
        }
        let mut resolver = Resolver {
            inner: self,
            repositories,
            host,
            parts: request.parts,
            requests: request
                .plugins
                .into_iter()
                .map(|plugin| (plugin.plugin_id.clone(), plugin))
                .collect(),
            installed,
            damaged,
            chosen: BTreeMap::new(),
            failed: BTreeSet::new(),
            conflicts: Vec::new(),
        };
        resolver.resolve();
        Ok(resolver.into_plan())
    }
}

impl<'a> Resolver<'a> {
    /// The one component of `id` to install, or `None` for all.
    fn only(&self, id: &str) -> Option<ComponentRole> {
        let installed = self.installed.get(id).map(|current| current.version.only);
        match (self.parts, installed) {
            (Parts::All, _) | (Parts::AsInstalled, None) => None,
            (Parts::AsInstalled, Some(only)) => only,
            (Parts::Only(role), None) => Some(role),
            (Parts::Only(role), Some(only)) => only.filter(|only| *only == role),
        }
    }

    fn resolve(&mut self) {
        let requested: Vec<_> = self.requests.keys().cloned().collect();
        for id in &requested {
            if self.host.contains_key(id) {
                self.fail(
                    id,
                    Conflict::ProvidedByHost {
                        plugin_id: id.clone(),
                    },
                );
            } else {
                self.choose(id);
            }
        }
        for _ in 0..MAX_ROUNDS {
            self.drop_unneeded();
            let needed: BTreeSet<String> = self
                .chosen
                .values()
                .flat_map(|choice| &choice.release.dependencies)
                .map(|dependency| dependency.id.clone())
                .chain(self.chosen.keys().cloned())
                .collect();
            let mut changed = false;
            for id in needed {
                if !self.failed.contains(&id) && !self.is_satisfied(&id) {
                    changed |= self.choose(&id);
                }
            }
            if !changed {
                return;
            }
        }
        self.conflicts.push(Conflict::Unresolvable);
    }

    /// Whether what `id` will be satisfies everything that depends on it.
    /// Reports a version the host provides that does not.
    fn is_satisfied(&mut self, id: &str) -> bool {
        let requirements = self.requirements(id);
        let provided = self.host.get(id).cloned();
        let version = self
            .chosen
            .get(id)
            .map(|choice| choice.release.version.clone())
            .or_else(|| provided.clone())
            .or_else(|| {
                self.installed
                    .get(id)
                    .map(|current| current.version.version.clone())
            });
        let Some(version) = version else {
            return !requirements.iter().any(|requirement| requirement.required);
        };
        // One part of a plugin is not what a whole one needs.
        if self.parts == Parts::All
            && provided.is_none()
            && !self.chosen.contains_key(id)
            && requirements.iter().any(|requirement| {
                requirement.required && self.chosen.contains_key(&requirement.plugin)
            })
            && self
                .installed
                .get(id)
                .is_some_and(|current| current.version.only.is_some())
        {
            return false;
        }
        let satisfied = requirements
            .iter()
            .all(|requirement| version::satisfies(&version, &requirement.version_req));
        if !satisfied && provided.is_some() {
            self.fail(
                id,
                Conflict::HostVersion {
                    plugin_id: id.to_owned(),
                    version,
                    requirements: requirements.iter().map(ToString::to_string).collect(),
                },
            );
            return true;
        }
        satisfied
    }

    /// What the chosen plugins, and the installed ones that stay, require of `id`.
    fn requirements(&self, id: &str) -> Vec<Requirement> {
        let chosen = self
            .chosen
            .iter()
            .map(|(plugin, choice)| (plugin, &choice.release.dependencies));
        let staying = self
            .installed
            .iter()
            .filter(|(plugin, _)| !self.chosen.contains_key(*plugin))
            .map(|(plugin, current)| (plugin, &current.dependencies));
        chosen
            .chain(staying)
            .flat_map(|(plugin, dependencies)| {
                dependencies
                    .iter()
                    .filter(|dependency| dependency.id == id)
                    .map(|dependency| Requirement {
                        plugin: plugin.clone(),
                        version_req: dependency.version_req.clone(),
                        required: dependency.required,
                    })
            })
            .collect()
    }

    /// Pick a release of `id` that fits every requirement. Returns whether the
    /// choice changed; a conflict counts as no change.
    fn choose(&mut self, id: &str) -> bool {
        match self.pick(id) {
            Ok(None) => false,
            Ok(Some(choice)) => {
                let same = self
                    .chosen
                    .get(id)
                    .is_some_and(|existing| std::ptr::eq(existing.release, choice.release));
                self.chosen.insert(id.to_owned(), choice);
                !same
            }
            Err(conflict) => {
                self.fail(id, conflict);
                false
            }
        }
    }

    fn fail(&mut self, id: &str, conflict: Conflict) {
        self.chosen.remove(id);
        self.failed.insert(id.to_owned());
        self.conflicts.push(conflict);
    }

    /// The release to install, or `None` to keep the installed version.
    fn pick(&self, id: &str) -> Result<Option<Choice<'a>>, Conflict> {
        let plugin_id = id.to_owned();
        let repository = self.repository_of(id)?;
        let request = self.requests.get(id);
        let wanted = request.and_then(|request| request.version.as_deref());
        let requirements = self.requirements(id);
        let fits = |version: &str| {
            wanted.is_none_or(|wanted| wanted == version)
                && requirements
                    .iter()
                    .all(|requirement| version::satisfies(version, &requirement.version_req))
        };
        let only = self.only(id);
        let mut releases: Vec<&'a Release> = repository
            .index
            .iter()
            .flat_map(|index| &index.plugins)
            .filter(|release| release.id == id)
            .collect();
        releases.sort_by(|left, right| version::compare(&right.version, &left.version));
        let Some(newest) = releases
            .iter()
            .find(|release| choose_files(release, &self.inner.config, only).is_ok())
            .or_else(|| releases.first())
        else {
            return Err(Conflict::NotFound {
                plugin_id,
                needed_by: self.needed_by(id),
            });
        };
        let mut unusable = None;
        for release in releases
            .iter()
            .copied()
            .filter(|release| fits(&release.version))
        {
            match choose_files(release, &self.inner.config, only) {
                Ok(files) => {
                    let current = self.installed.get(id).filter(|current| {
                        origin_id(&current.version) == Some(repository.info.id.as_str())
                    });
                    // Never go back to an older version unasked.
                    if wanted.is_none()
                        && current.is_some_and(|current| {
                            fits(&current.version.version)
                                && version::compare(&release.version, &current.version.version)
                                    .is_lt()
                        })
                    {
                        return Ok(None);
                    }
                    return Ok(Some(Choice {
                        repository,
                        release,
                        files,
                        newest: &newest.version,
                    }));
                }
                Err(reason) => {
                    unusable.get_or_insert(reason);
                }
            }
        }
        Err(unusable.map_or_else(
            || Conflict::NoVersion {
                plugin_id: plugin_id.clone(),
                requirements: wanted
                    .map(ToOwned::to_owned)
                    .into_iter()
                    .chain(requirements.iter().map(ToString::to_string))
                    .collect(),
            },
            |reason| Conflict::Incompatible {
                plugin_id: plugin_id.clone(),
                reason,
            },
        ))
    }

    /// The repository `id` comes from: its own when it is installed, the one
    /// the user named, or the only one that offers it.
    fn repository_of(&self, id: &str) -> Result<&'a LoadedRepository, Conflict> {
        let plugin_id = id.to_owned();
        let request = self.requests.get(id);
        let named = request.and_then(|request| request.repository.as_deref());
        let change_origin = request.is_some_and(|request| request.change_origin);
        if !change_origin {
            if let Some(reason) = self.damaged.get(id) {
                return Err(Conflict::Damaged {
                    plugin_id,
                    reason: reason.clone(),
                });
            }
            if let Some(current) = self.installed.get(id) {
                let origin = origin_id(&current.version);
                return match origin {
                    Some(origin) if named.is_none_or(|named| named == origin) => {
                        self.usable_repository(id, origin)
                    }
                    _ => Err(Conflict::OtherOrigin {
                        plugin_id,
                        installed_from: origin.map(ToOwned::to_owned),
                    }),
                };
            }
        }
        if let Some(named) = named {
            return self.usable_repository(id, named);
        }
        let offering: Vec<_> = self
            .repositories
            .iter()
            .filter(|repository| {
                repository
                    .index
                    .iter()
                    .flat_map(|index| &index.plugins)
                    .any(|release| release.id == id)
            })
            .collect();
        match offering[..] {
            [] => Err(Conflict::NotFound {
                plugin_id,
                needed_by: self.needed_by(id),
            }),
            [repository] => self.usable_repository(id, &repository.info.id),
            _ => Err(Conflict::Ambiguous {
                plugin_id,
                repositories: offering
                    .iter()
                    .map(|repository| repository.info.id.clone())
                    .collect(),
            }),
        }
    }

    fn usable_repository(
        &self,
        plugin_id: &str,
        id: &str,
    ) -> Result<&'a LoadedRepository, Conflict> {
        let unavailable = |reason: String| {
            Err(Conflict::RepositoryUnavailable {
                plugin_id: plugin_id.to_owned(),
                repository: id.to_owned(),
                reason,
            })
        };
        let Some(repository) = self
            .repositories
            .iter()
            .find(|repository| repository.info.id == id)
        else {
            return unavailable("it is not configured".into());
        };
        let RepositoryInfo {
            key_change,
            problem,
            ..
        } = &repository.info;
        if let Some(change) = key_change {
            return unavailable(change.to_string());
        }
        if let Some(problem) = problem {
            return unavailable(problem.clone());
        }
        Ok(repository)
    }

    fn needed_by(&self, id: &str) -> Vec<String> {
        if self.requests.contains_key(id) {
            return Vec::new();
        }
        self.requirements(id)
            .into_iter()
            .filter(|requirement| requirement.required)
            .map(|requirement| requirement.plugin)
            .collect()
    }

    /// Forget choices nothing requested leads to any more.
    fn drop_unneeded(&mut self) {
        let order = self.order();
        self.chosen.retain(|id, _| order.contains(id));
    }

    /// The chosen plugins that the requested ones lead to, dependencies first.
    fn order(&self) -> Vec<String> {
        fn visit(
            resolver: &Resolver<'_>,
            id: &str,
            seen: &mut BTreeSet<String>,
            order: &mut Vec<String>,
        ) {
            let Some(choice) = resolver.chosen.get(id) else {
                return;
            };
            if !seen.insert(id.to_owned()) {
                return;
            }
            for dependency in &choice.release.dependencies {
                visit(resolver, &dependency.id, seen, order);
            }
            order.push(id.to_owned());
        }
        let mut order = Vec::new();
        let mut seen = BTreeSet::new();
        for id in self.requests.keys() {
            visit(self, id, &mut seen, &mut order);
        }
        order
    }

    fn into_plan(mut self) -> InstallPlan {
        let mut plan = InstallPlan::default();
        for id in self.order() {
            let Some(choice) = self.chosen.remove(&id) else {
                continue;
            };
            if let Some(step) = self.step(&id, &choice) {
                let libraries = step.components.iter();
                let resources = step.resources.iter();
                plan.download_bytes += libraries
                    .map(|component| (component.size, component.installed))
                    .chain(resources.map(|files| (files.size, files.installed)))
                    .filter(|(_, installed)| !installed)
                    .map(|(size, _)| size)
                    .sum::<u64>();
                plan.steps.push(step);
            }
        }
        plan.unchanged = self
            .requests
            .keys()
            .filter(|id| {
                !self.failed.contains(*id) && plan.steps.iter().all(|step| step.plugin_id != **id)
            })
            .cloned()
            .collect();
        plan.conflicts = self.conflicts;
        plan
    }

    /// The step installing `choice`, or `None` when it is what is active.
    fn step(&self, id: &str, choice: &Choice<'_>) -> Option<PlannedPlugin> {
        let Choice {
            repository: LoadedRepository { info, index },
            release,
            files,
            newest,
        } = choice;
        let artifacts = &files.artifacts;
        let current = self.installed.get(id);
        let request = self.requests.get(id);
        let same_origin =
            current.is_some_and(|current| origin_id(&current.version) == Some(info.id.as_str()));
        let exact = request.is_some_and(|request| request.version.is_some());
        if let Some(current) = current
            && same_origin
            && !replaces(release, files, &current.version)
            && !(exact && release.version != current.version.version)
        {
            return None;
        }
        let selected = SelectedVersion {
            version: release.version.clone(),
            components: files.components(),
            origin: Some(SelectionOrigin {
                repository: info.id.clone(),
                url: info.location.to_string(),
                key_fingerprint: info.fingerprint.clone(),
            }),
            compatibility: artifacts
                .first()
                .map(|artifact| artifact.compatibility.clone()),
            only: self.only(id).filter(|only| {
                // Files alone are there for a component too when they are for
                // that of another machine's server.
                release.artifacts.is_empty()
                    || release
                        .artifacts
                        .iter()
                        .any(|artifact| artifact.component != *only)
            }),
        };
        let declared = |capability: &String| {
            current.is_some_and(|current| current.capabilities.contains(capability))
        };
        Some(PlannedPlugin {
            plugin_id: id.to_owned(),
            version: release.version.clone(),
            name: release.name.clone(),
            description: release.description.clone(),
            publisher: release.publisher.clone(),
            repository: info.id.clone(),
            repository_name: index.as_ref().map_or_default(|index| index.name.clone()),
            location: info.location.clone(),
            third_party: info.third_party,
            replaces: current.map(|current| current.version.version.clone()),
            held_back: (!exact && *newest != release.version).then(|| (*newest).to_owned()),
            requested: request.is_some(),
            capabilities: release.capabilities.clone(),
            optional_capabilities: release.optional_capabilities.clone(),
            added_capabilities: release
                .capabilities
                .iter()
                .chain(&release.optional_capabilities)
                .filter(|capability| !declared(capability))
                .cloned()
                .collect(),
            dependencies: release.dependencies.clone(),
            live_reload: release.live_reload,
            components: artifacts
                .iter()
                .map(|artifact| PlannedComponent {
                    component: artifact.component,
                    size: artifact.size,
                    library_sha256: artifact.library_sha256.clone(),
                    installed: self.inner.is_intact(id, release, artifact),
                })
                .collect(),
            resources: files.resources.map(|archive| PlannedResources {
                size: archive.size,
                sha256: archive.sha256.clone(),
                installed: self.inner.has_resources(id, &release.version, archive),
            }),
            source: PlanSource {
                release: (*release).clone(),
                artifacts: artifacts
                    .iter()
                    .map(|artifact| (*artifact).clone())
                    .collect(),
                resources: files.resources.cloned(),
                key: info.key,
                revision: info.revision,
                selected,
                current: current.map(|current| current.version.clone()),
                replace_damaged: request.is_some_and(|request| request.change_origin)
                    && self.damaged.contains_key(id),
            },
        })
    }
}
