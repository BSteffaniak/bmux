//! Listing what the repositories offer.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use bmux_plugin::{
    InstalledArtifactError, InstalledPlugin, PluginManifest, SelectedComponents, SelectedVersion,
    discover_installed_plugins,
};
use bmux_plugin_sdk::definition::ComponentRole;

use crate::config::Config;
use crate::error::Result;
use crate::index::{Artifact, Dependency, Index, Release};
use crate::repositories::{Inner, PluginRepositories, RepositoryInfo};
use crate::version;

/// What the repositories offer, from their last good indexes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Catalog {
    /// The featured ones first, then by plugin id and repository.
    pub plugins: Vec<PluginListing>,
    /// Repositories that could not be listed, or whose key changed.
    pub problems: Vec<RepositoryProblem>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepositoryProblem {
    pub repository: String,
    pub reason: String,
}

/// One plugin one repository offers: its newest release this host can use, or
/// its newest one when it can use none.
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent facts to show, not a state"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginListing {
    pub plugin_id: String,
    pub version: String,
    pub name: String,
    pub description: String,
    pub publisher: String,
    /// The repository's id.
    pub repository: String,
    pub repository_name: String,
    /// Whether the host does not ship the repository.
    pub third_party: bool,
    /// Whether a repository the host ships recommends it.
    pub featured: bool,
    pub capabilities: Vec<String>,
    pub optional_capabilities: Vec<String>,
    pub dependencies: Vec<Dependency>,
    /// Whether a running host may replace or remove the plugin.
    pub live_reload: bool,
    pub components: Vec<ComponentRole>,
    /// The size of the libraries this host would use, when it can.
    pub download_bytes: Option<u64>,
    pub availability: Availability,
    /// Every version the repository offers, newest first.
    pub versions: Vec<String>,
    /// The active installed version, wherever it came from.
    pub installed: Option<InstalledListing>,
    /// Whether the installed version came from here and this release replaces it.
    pub update_available: bool,
    /// Whether the host ships the plugin, which nothing may replace.
    pub bundled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledListing {
    pub version: String,
    /// The id of the repository it came from; `None` when installed by hand.
    pub repository: Option<String>,
    /// Whether it was built for this host build; `None` when not recorded.
    pub compatible: Option<bool>,
}

/// Whether this host can use a release.
#[derive(Debug, Clone, Copy, PartialEq, Eq, switchy_error_derive::Error)]
pub enum Availability {
    #[error("available")]
    Compatible,
    #[error("there is no build for this system")]
    NoBuildForTarget,
    #[error("there is no build for this version of the host")]
    OtherHostBuild,
    #[error("a component is missing from the build for this system")]
    Incomplete,
    #[error("its files are larger than this host accepts")]
    TooLarge,
    #[error("it has no part of the wanted kind")]
    NoSuchComponent,
}

impl PluginRepositories {
    /// The plugins whose id, name or description contains every word of
    /// `query`, in any letter case; all of them for an empty query. Works from
    /// local files, so also offline.
    ///
    /// # Errors
    ///
    /// Fails when the repository list or the install root cannot be read. One
    /// repository's problem is in [`Catalog::problems`].
    pub async fn search(&self, query: &str) -> Result<Catalog> {
        let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
        self.run(move |inner| inner.search(&words)).await
    }

    /// Everything the repositories offer; [`Self::search`] without a query.
    ///
    /// # Errors
    ///
    /// As [`Self::search`].
    pub async fn catalog(&self) -> Result<Catalog> {
        self.search("").await
    }

    /// Every installed plugin with its selection and active artifacts, each with
    /// its own result.
    ///
    /// # Errors
    ///
    /// Fails when the install root cannot be listed.
    pub async fn installed(
        &self,
    ) -> Result<BTreeMap<String, Result<InstalledPlugin, InstalledArtifactError>>> {
        self.run(|inner| Ok(discover_installed_plugins(&inner.config.install_root)?))
            .await
    }

    /// The installed plugins that need `plugin_id`, to show before removing it.
    ///
    /// # Errors
    ///
    /// Fails when the install root cannot be listed.
    pub async fn dependents(&self, plugin_id: &str) -> Result<Vec<String>> {
        let id = plugin_id.to_owned();
        self.run(move |inner| {
            let installed = discover_installed_plugins(&inner.config.install_root)?;
            Ok(installed
                .into_iter()
                .filter(|(_, plugin)| {
                    plugin.as_ref().is_ok_and(|plugin| {
                        dependencies(plugin)
                            .iter()
                            .any(|dependency| dependency.required && dependency.id == id)
                    })
                })
                .map(|(plugin_id, _)| plugin_id)
                .collect())
        })
        .await
    }
}

/// A repository and its last good index.
pub struct LoadedRepository {
    pub info: RepositoryInfo,
    pub index: Option<Index>,
}

impl Inner {
    pub fn load_repositories(&self) -> Result<Vec<LoadedRepository>> {
        let state = self.state.load()?;
        Ok(state
            .repositories(&self.config.builtin)
            .iter()
            .map(|repository| {
                let (info, index) = self.load(repository);
                LoadedRepository { info, index }
            })
            .collect())
    }

    fn search(&self, words: &[String]) -> Result<Catalog> {
        let installed = discover_installed_plugins(&self.config.install_root)?;
        let mut catalog = Catalog::default();
        let mut featured = Vec::new();
        for LoadedRepository { info, index } in self.load_repositories()? {
            let change = info.key_change.as_ref().map(ToString::to_string);
            for reason in change.into_iter().chain(info.problem.clone()) {
                catalog.problems.push(RepositoryProblem {
                    repository: info.id.clone(),
                    reason,
                });
            }
            let Some(index) = index else { continue };
            if !info.third_party {
                featured.extend(index.featured.iter().cloned());
            }
            let mut by_id: BTreeMap<&str, Vec<&Release>> = BTreeMap::new();
            for release in &index.plugins {
                by_id.entry(&release.id).or_default().push(release);
            }
            for (id, releases) in by_id {
                let installed = installed.get(id).and_then(|plugin| plugin.as_ref().ok());
                let listing = self.listing(&info, &index, releases, installed);
                if matches(&listing, words) {
                    catalog.plugins.push(listing);
                }
            }
        }
        // Unfeatured ones, which have no place in the list, come last.
        let place = |plugin: &PluginListing| {
            let place = featured.iter().position(|id| *id == plugin.plugin_id);
            place.filter(|_| plugin.featured).unwrap_or(usize::MAX)
        };
        catalog.plugins.sort_by(|left, right| {
            (place(left), &left.plugin_id).cmp(&(place(right), &right.plugin_id))
        });
        Ok(catalog)
    }

    fn listing(
        &self,
        info: &RepositoryInfo,
        index: &Index,
        mut releases: Vec<&Release>,
        installed: Option<&InstalledPlugin>,
    ) -> PluginListing {
        releases.sort_by(|left, right| version::compare(&right.version, &left.version));
        let current = installed.and_then(|plugin| current_version(plugin).ok().flatten());
        let only = current.as_ref().and_then(|current| current.only);
        let choices = releases
            .iter()
            .map(|release| (*release, choose_artifacts(release, &self.config, only)));
        let usable = choices.clone().find(|(_, artifacts)| artifacts.is_ok());
        // There is at least one release: they were grouped by id.
        let (release, artifacts) = usable
            .or_else(|| choices.clone().next())
            .unwrap_or_else(|| unreachable!("a listed plugin has a release"));
        let bundled = self.config.bundled.contains_key(&release.id);
        let update_available = !bundled
            && artifacts.as_ref().is_ok_and(|artifacts| {
                current.as_ref().is_some_and(|current| {
                    origin_id(current) == Some(info.id.as_str())
                        && replaces(release, artifacts, current)
                })
            });
        let components = [ComponentRole::Backend, ComponentRole::Frontend]
            .into_iter()
            .filter(|role| {
                release
                    .artifacts
                    .iter()
                    .any(|artifact| artifact.component == *role)
            })
            .collect();
        PluginListing {
            featured: !info.third_party && index.featured.contains(&release.id),
            plugin_id: release.id.clone(),
            version: release.version.clone(),
            name: release.name.clone(),
            description: release.description.clone(),
            publisher: release.publisher.clone(),
            repository: info.id.clone(),
            repository_name: index.name.clone(),
            third_party: info.third_party,
            capabilities: release.capabilities.clone(),
            optional_capabilities: release.optional_capabilities.clone(),
            dependencies: release.dependencies.clone(),
            live_reload: release.live_reload,
            components,
            download_bytes: artifacts
                .as_ref()
                .ok()
                .map(|artifacts| artifacts.iter().map(|artifact| artifact.size).sum()),
            availability: artifacts.err().unwrap_or(Availability::Compatible),
            versions: releases
                .iter()
                .map(|release| release.version.clone())
                .collect(),
            installed: current.map(|current| InstalledListing {
                repository: origin_id(&current).map(str::to_owned),
                compatible: current
                    .compatibility
                    .as_ref()
                    .map(|built_for| self.config.compatibility.contains(built_for)),
                version: current.version,
            }),
            update_available,
            bundled,
        }
    }
}

fn matches(listing: &PluginListing, words: &[String]) -> bool {
    let text = format!(
        "{}\n{}\n{}",
        listing.plugin_id, listing.name, listing.description
    )
    .to_lowercase();
    words.iter().all(|word| text.contains(word))
}

/// The libraries of `release` this host uses: all of its components, or the
/// `only` one, for one accepted host build.
pub fn choose_artifacts<'a>(
    release: &'a Release,
    config: &Config,
    only: Option<ComponentRole>,
) -> Result<Vec<&'a Artifact>, Availability> {
    let for_target: Vec<_> = release
        .artifacts
        .iter()
        .filter(|artifact| artifact.target == config.target)
        .collect();
    if for_target.is_empty() {
        return Err(Availability::NoBuildForTarget);
    }
    let roles: Vec<_> = [ComponentRole::Backend, ComponentRole::Frontend]
        .into_iter()
        .filter(|role| only.is_none_or(|only| only == *role))
        .filter(|role| {
            release
                .artifacts
                .iter()
                .any(|artifact| artifact.component == *role)
        })
        .collect();
    if roles.is_empty() {
        return Err(Availability::NoSuchComponent);
    }
    let accepted = &config.compatibility;
    for compatibility in accepted {
        let chosen: Option<Vec<_>> = roles
            .iter()
            .map(|role| {
                for_target.iter().copied().find(|artifact| {
                    artifact.component == *role && artifact.compatibility == *compatibility
                })
            })
            .collect();
        if let Some(chosen) = chosen {
            let limit = config.limits.library_bytes;
            if chosen.iter().any(|artifact| artifact.size > limit) {
                return Err(Availability::TooLarge);
            }
            return Ok(chosen);
        }
    }
    if for_target
        .iter()
        .any(|artifact| accepted.contains(&artifact.compatibility))
    {
        Err(Availability::Incomplete)
    } else {
        Err(Availability::OtherHostBuild)
    }
}

/// The directory names `artifacts` have once installed.
pub fn components(artifacts: &[&Artifact]) -> SelectedComponents {
    let mut components = SelectedComponents::default();
    for artifact in artifacts {
        components.set(artifact.component, artifact.directory());
    }
    components
}

/// Whether `release` is newer than `current`, or a new build of its version.
pub fn replaces(release: &Release, artifacts: &[&Artifact], current: &SelectedVersion) -> bool {
    match version::compare(&release.version, &current.version) {
        Ordering::Greater => true,
        Ordering::Equal => components(artifacts) != current.components,
        Ordering::Less => false,
    }
}

pub fn origin_id(version: &SelectedVersion) -> Option<&str> {
    version
        .origin
        .as_ref()
        .map(|origin| origin.repository.as_str())
}

/// The active version of an installed plugin. One without a selection is
/// described by its artifacts, which must share one version.
pub fn current_version(plugin: &InstalledPlugin) -> Result<Option<SelectedVersion>, String> {
    if let Some(selection) = &plugin.selection {
        return Ok(selection.current.clone());
    }
    let versions: BTreeSet<_> = plugin
        .active
        .iter()
        .map(|artifact| &artifact.version)
        .collect();
    if versions.len() > 1 {
        return Err("its components have different versions".into());
    }
    let mut components = SelectedComponents::default();
    for artifact in &plugin.active {
        components.set(
            artifact.component,
            format!(
                "{}-{}",
                artifact.library_sha256, artifact.declaration_sha256
            ),
        );
    }
    Ok(versions.first().map(|version| SelectedVersion {
        version: (*version).clone(),
        components,
        origin: None,
        compatibility: None,
        only: None,
    }))
}

/// What an installed plugin's active version depends on.
pub fn dependencies(plugin: &InstalledPlugin) -> Vec<Dependency> {
    let mut found: Vec<_> = plugin
        .active
        .iter()
        .filter_map(|artifact| PluginManifest::from_toml_str(&artifact.declaration).ok())
        .flat_map(|manifest| manifest.dependencies)
        .map(|dependency| Dependency {
            id: dependency.plugin_id,
            version_req: dependency.version_req,
            required: dependency.required,
        })
        .collect();
    found.sort();
    found.dedup();
    found
}

/// The host capabilities an installed plugin's active version requires or may use.
pub fn capabilities(plugin: &InstalledPlugin) -> BTreeSet<String> {
    plugin
        .active
        .iter()
        .filter_map(|artifact| PluginManifest::from_toml_str(&artifact.declaration).ok())
        .flat_map(|manifest| {
            manifest
                .required_capabilities
                .into_iter()
                .chain(manifest.optional_capabilities)
        })
        .map(|capability| capability.to_string())
        .collect()
}
