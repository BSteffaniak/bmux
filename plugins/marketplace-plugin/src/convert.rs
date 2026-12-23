//! The repository library's answers in the terms of the typed contract.

use bmux_marketplace_plugin_api::marketplace_types as wire;
use bmux_plugin::InstalledPlugin;
use bmux_plugin_repository as library;
use bmux_plugin_sdk::definition::ComponentRole;

impl From<library::Error> for ErrorOf {
    fn from(error: library::Error) -> Self {
        Self(match error {
            library::Error::KeyChanged(change) => wire::MarketplaceError::KeyChanged {
                change: key_change(&change),
            },
            library::Error::Stale(_) => wire::MarketplaceError::OutdatedPlan,
            error => wire::MarketplaceError::Other {
                reason: error.to_string(),
            },
        })
    }
}

/// A contract error made from the library's, for `?`.
pub struct ErrorOf(pub wire::MarketplaceError);

pub fn other(reason: impl Into<String>) -> wire::MarketplaceError {
    wire::MarketplaceError::Other {
        reason: reason.into(),
    }
}

/// An error as a person reads it.
pub fn describe(error: &wire::MarketplaceError) -> String {
    match error {
        wire::MarketplaceError::NotAllowed => {
            "only a person may change which plugins are installed".to_owned()
        }
        wire::MarketplaceError::OutdatedPlan => {
            "something changed since this was planned; try again".to_owned()
        }
        wire::MarketplaceError::KeyChanged { change } => format!(
            "the repository is now signed by another key ({}); its updates stop until you approve it",
            change.new_fingerprint
        ),
        wire::MarketplaceError::NeededBy { plugins } => {
            format!("installed plugins need it: {}", plugins.join(", "))
        }
        wire::MarketplaceError::Other { reason } => reason.clone(),
    }
}

fn key_change(change: &library::KeyChange) -> wire::KeyChange {
    wire::KeyChange {
        repository: change.repository.clone(),
        old_fingerprint: change.old_fingerprint.clone(),
        new_key: change.new.to_string(),
        new_fingerprint: change.new_fingerprint.clone(),
        endorsed: change.endorsed,
    }
}

pub fn repository(info: library::RepositoryInfo) -> wire::Repository {
    wire::Repository {
        id: info.id,
        location: info.location.to_string(),
        name: info.name,
        description: info.description,
        third_party: info.third_party,
        fingerprint: info.fingerprint,
        revision: info.revision,
        expires_at: info.expires_at,
        key_change: info.key_change.as_ref().map(key_change),
        problem: info.problem,
    }
}

pub fn offer(probe: library::Probe) -> wire::RepositoryOffer {
    wire::RepositoryOffer {
        id: probe.id,
        location: probe.location.to_string(),
        name: probe.name,
        description: probe.description,
        key: probe.key.map(|key| key.to_string()),
        fingerprint: probe.fingerprint,
        third_party: probe.third_party,
        plugins: u64::try_from(probe.plugins).unwrap_or(u64::MAX),
    }
}

pub const fn part(role: ComponentRole) -> wire::Part {
    match role {
        ComponentRole::Backend => wire::Part::Server,
        ComponentRole::Frontend => wire::Part::Client,
    }
}

fn listing(plugin: library::PluginListing) -> wire::Listing {
    let unavailable = (plugin.availability != library::Availability::Compatible)
        .then(|| plugin.availability.to_string());
    wire::Listing {
        plugin_id: plugin.plugin_id,
        version: plugin.version,
        name: plugin.name,
        description: plugin.description,
        publisher: plugin.publisher,
        repository: plugin.repository,
        repository_name: plugin.repository_name,
        third_party: plugin.third_party,
        featured: plugin.featured,
        capabilities: plugin.capabilities,
        optional_capabilities: plugin.optional_capabilities,
        dependencies: plugin
            .dependencies
            .into_iter()
            .map(|dependency| wire::Dependency {
                id: dependency.id,
                version_req: dependency.version_req,
                required: dependency.required,
            })
            .collect(),
        live_reload: plugin.live_reload,
        parts: plugin.components.into_iter().map(part).collect(),
        download_bytes: plugin.download_bytes,
        unavailable,
        versions: plugin.versions,
        installed: plugin.installed.map(|installed| wire::InstalledVersion {
            version: installed.version,
            repository: installed.repository,
            compatible: installed.compatible,
        }),
        update_available: plugin.update_available,
        bundled: plugin.bundled,
    }
}

pub fn catalog(catalog: library::Catalog) -> wire::Catalog {
    wire::Catalog {
        plugins: catalog.plugins.into_iter().map(listing).collect(),
        problems: catalog
            .problems
            .into_iter()
            .map(|problem| wire::RepositoryProblem {
                repository: problem.repository,
                reason: problem.reason,
            })
            .collect(),
    }
}

pub fn plan(token: String, plan: &library::InstallPlan) -> wire::Plan {
    wire::Plan {
        token,
        steps: plan
            .steps
            .iter()
            .map(|step| wire::PlannedPlugin {
                id: step.plugin_id.clone(),
                version: step.version.clone(),
                name: step.name.clone(),
                publisher: step.publisher.clone(),
                repository: step.repository.clone(),
                repository_name: step.repository_name.clone(),
                location: step.location.to_string(),
                third_party: step.third_party,
                replaces: step.replaces.clone(),
                held_back: step.held_back.clone(),
                requested: step.requested,
                capabilities: step
                    .capabilities
                    .iter()
                    .chain(&step.optional_capabilities)
                    .cloned()
                    .collect(),
                added_capabilities: step.added_capabilities.clone(),
                live_reload: step.live_reload,
                parts: step
                    .components
                    .iter()
                    .map(|component| part(component.component))
                    .collect(),
            })
            .collect(),
        unchanged: plan.unchanged.clone(),
        conflicts: plan.conflicts.iter().map(ToString::to_string).collect(),
        download_bytes: plan.download_bytes,
    }
}

pub fn request(request: wire::PluginRequest) -> library::PluginRequest {
    library::PluginRequest {
        plugin_id: request.id,
        repository: request.repository,
        version: request.version,
        change_origin: request.change_origin,
    }
}

/// An installed plugin, without what only the host knows.
pub fn installed(
    id: String,
    plugin: Result<InstalledPlugin, bmux_plugin::InstalledArtifactError>,
    repositories: &[library::RepositoryInfo],
) -> wire::InstalledPlugin {
    let mut listed = wire::InstalledPlugin {
        id,
        version: None,
        previous: None,
        repository: None,
        repository_name: None,
        parts: Vec::new(),
        running: None,
        problem: None,
    };
    match plugin {
        Ok(plugin) => {
            listed.version = plugin.active.first().map(|part| part.version.clone());
            listed.parts = plugin
                .active
                .iter()
                .map(|artifact| part(artifact.component))
                .collect();
            if let Some(selection) = plugin.selection {
                listed.previous = selection.previous.map(|previous| previous.version);
                listed.repository = selection
                    .current
                    .and_then(|current| current.origin)
                    .map(|origin| origin.repository);
            }
        }
        Err(error) => listed.problem = Some(error.to_string()),
    }
    listed.repository_name = listed.repository.as_ref().and_then(|id| {
        repositories
            .iter()
            .find(|repository| &repository.id == id)
            .map(|repository| {
                repository
                    .name
                    .clone()
                    .unwrap_or_else(|| repository.location.to_string())
            })
    });
    listed
}
