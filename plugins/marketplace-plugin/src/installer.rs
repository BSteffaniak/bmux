//! Installing plugins on one machine: the repository library, and a running
//! server brought in line with what it installed.
//!
//! A change is planned first and carried out by the plan's token, so what a
//! person confirmed is exactly what happens. Carrying one out downloads and
//! checks everything before anything is selected, and then has the server
//! start each plugin. One that does not start is taken back: the version
//! before it is selected again, or none.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;

use bmux_marketplace_plugin_api::marketplace_types::{
    InstalledPlugin, JobState, Machine, MarketplaceError, Plan, PluginRequest, PluginResult,
    Repository, RepositoryOffer, ResultKind, Shortcut,
};
use bmux_plugin::SelectedComponents;
use bmux_plugin_repository::{
    Config, InstallPlan, Parts, PlanRequest, PlannedPlugin, PluginFiles, PluginRepositories,
    PublicKey, RepositoryLocation,
};
use bmux_plugin_sdk::definition::ComponentRole;
use bmux_plugin_sdk::host_points::host_plugin_problems::PluginProblem;
use bmux_plugin_sdk::host_points::host_plugins_types::{Change, RunningPlugin};
use switchy_fs::sync as fs;
use switchy_thread::sync::{Arc, Mutex, PoisonError};

use crate::convert::{self, ErrorOf, other};

type Result<T, E = MarketplaceError> = std::result::Result<T, E>;
pub type HostFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Plans waiting to be carried out, and finished jobs waiting to be read.
const KEPT: usize = 16;

/// The server whose plugins these are.
pub trait Host: Send + Sync {
    /// Bring one plugin in line with what is installed. `None` when no server
    /// runs.
    fn sync<'a>(&'a self, id: &'a str) -> HostFuture<'a, Option<Result<Change, String>>>;
    fn running(&self) -> HostFuture<'_, Vec<RunningPlugin>>;
    fn problems(&self) -> HostFuture<'_, Vec<PluginProblem>>;
}

/// No server runs: what is installed is used when one starts.
pub struct NoServer;

impl Host for NoServer {
    fn sync<'a>(&'a self, _id: &'a str) -> HostFuture<'a, Option<Result<Change, String>>> {
        Box::pin(std::future::ready(None))
    }

    fn running(&self) -> HostFuture<'_, Vec<RunningPlugin>> {
        Box::pin(std::future::ready(Vec::new()))
    }

    fn problems(&self) -> HostFuture<'_, Vec<PluginProblem>> {
        Box::pin(std::future::ready(Vec::new()))
    }
}

/// Work under way or finished.
#[derive(Default)]
struct Jobs {
    last: u64,
    states: BTreeMap<u64, JobState>,
}

impl Jobs {
    fn record(&mut self, id: u64, state: JobState) {
        self.states.insert(id, state);
        while self.states.len() > KEPT {
            self.states.pop_first();
        }
    }
}

/// What a job reports to.
#[derive(Clone)]
pub struct Job {
    id: u64,
    jobs: Arc<Mutex<Jobs>>,
}

impl Job {
    #[must_use]
    pub const fn id(&self) -> u64 {
        self.id
    }

    fn set(&self, state: JobState) {
        self.jobs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .record(self.id, state);
    }

    fn working(&self, activity: impl Into<String>) {
        self.downloading(activity, 0, 0);
    }

    fn downloading(&self, activity: impl Into<String>, downloaded: u64, download_bytes: u64) {
        self.set(JobState::Working {
            activity: activity.into(),
            downloaded,
            download_bytes,
        });
    }

    fn finish(&self, outcome: Result<Vec<PluginResult>>) {
        self.set(match outcome {
            Ok(results) => JobState::Done { results },
            Err(error) => JobState::Failed {
                problem: convert::describe(&error),
            },
        });
    }
}

/// Where one machine keeps plugins and what is known of repositories.
pub struct Places {
    pub data_dir: PathBuf,
    pub state_dir: PathBuf,
}

/// `[plugins.settings."bmux.marketplace"]`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Settings {
    /// Install only from signed repositories: neither plain files nor unsigned
    /// folders.
    pub signed_only: bool,
}

impl Settings {
    /// Read the plugin's settings. A mistake in them must not lift a
    /// restriction, so it is an error.
    pub fn parse(settings: Option<&bmux_toml::Value>) -> Result<Self, String> {
        let mut parsed = Self::default();
        let Some(settings) = settings else {
            return Ok(parsed);
        };
        let table = settings
            .as_table()
            .ok_or("the bmux.marketplace settings must be a table")?;
        for (key, value) in table {
            match key.as_str() {
                "signed_only" => {
                    parsed.signed_only = value
                        .as_bool()
                        .ok_or("bmux.marketplace `signed_only` must be true or false")?;
                }
                other => return Err(format!("unknown bmux.marketplace setting `{other}`")),
            }
        }
        Ok(parsed)
    }
}

/// See the [module documentation](self).
pub struct Installer {
    repositories: PluginRepositories,
    host: Arc<dyn Host>,
    /// Plugins from elsewhere, such as a development folder.
    present: BTreeMap<String, String>,
    plans: Mutex<Vec<(String, InstallPlan)>>,
    jobs: Arc<Mutex<Jobs>>,
    /// One change at a time.
    changing: switchy_async::sync::Mutex<()>,
}

impl Installer {
    /// The installer for `places`, with the plugins `registered` there.
    #[must_use]
    pub fn new(
        places: &Places,
        settings: Settings,
        registered: &[bmux_plugin_sdk::RegisteredPluginInfo],
        host: Arc<dyn Host>,
    ) -> Self {
        let root = places.data_dir.join("installed-plugins");
        let own = places.state_dir.join("plugins").join("marketplace");
        let mut config = Config::new(
            own.join("repositories.json"),
            own.join("indexes"),
            root.clone(),
            bmux_plugin::HOST_TARGET,
            bmux_plugin::host_compatibility(),
        );
        config.signed_only = settings.signed_only;
        config.builtin = crate::official::repositories();
        config.user_agent = Some("bmux".to_owned());
        let versions = |bundled: bool| {
            registered
                .iter()
                .filter(|plugin| plugin.bundled_static == bundled)
                .filter(|plugin| bundled || !is_under(&root, plugin.dynamic_manifest.as_deref()))
                .map(|plugin| (plugin.id.clone(), plugin.version.clone()))
                .collect()
        };
        config.bundled = versions(true);
        Self {
            present: versions(false),
            repositories: PluginRepositories::new(config),
            host,
            plans: Mutex::default(),
            jobs: Arc::default(),
            changing: switchy_async::sync::Mutex::new(()),
        }
    }

    /// This place, told apart from any other by a file kept in it.
    pub async fn machine(&self) -> Result<Machine> {
        let config = self.repositories.config();
        let file = config.install_root.join(".place");
        let id = bmux_plugin_sdk::rt::spawn_blocking(move || place_id(&file))
            .await
            .map_err(|error| other(error.to_string()))?
            .map_err(|error| other(error.to_string()))?;
        Ok(Machine {
            id,
            name: host_name().unwrap_or_else(|| "this machine".to_owned()),
            target: config.target.clone(),
            compatibility: config.compatibility.join(", "),
        })
    }

    pub async fn repositories(&self) -> Result<Vec<Repository>> {
        let infos = self.repositories.repositories().await.map_err(lib)?;
        Ok(infos.into_iter().map(convert::repository).collect())
    }

    pub async fn probe(&self, location: &str) -> Result<RepositoryOffer> {
        let location = RepositoryLocation::parse(location).map_err(lib)?;
        let probe = self.repositories.probe(location).await.map_err(lib)?;
        Ok(convert::offer(probe))
    }

    pub async fn add_repository(&self, location: &str, key: Option<&str>) -> Result<Repository> {
        let location = RepositoryLocation::parse(location).map_err(lib)?;
        let key = key.map(parse_key).transpose()?;
        let info = self.repositories.add(location, key).await.map_err(lib)?;
        Ok(convert::repository(info))
    }

    pub async fn remove_repository(&self, id: &str) -> Result<()> {
        self.repositories.remove_repository(id).await.map_err(lib)
    }

    pub async fn approve_key(&self, id: &str, key: &str) -> Result<()> {
        self.repositories
            .approve_key(id, parse_key(key)?)
            .await
            .map_err(lib)?;
        self.repositories.refresh(id).await.map(|_| ()).map_err(lib)
    }

    /// Fetch every index again. One that fails keeps its last good index and
    /// says why.
    pub async fn refresh(&self) -> Result<Vec<Repository>> {
        let known = self.repositories.repositories().await.map_err(lib)?;
        let mut listed = Vec::with_capacity(known.len());
        for info in known {
            listed.push(match self.repositories.refresh(&info.id).await {
                Ok(info) => convert::repository(info),
                Err(error) => {
                    let mut old = convert::repository(info);
                    match lib(error) {
                        MarketplaceError::KeyChanged { change } => old.key_change = Some(change),
                        error => old.problem = Some(convert::describe(&error)),
                    }
                    old
                }
            });
        }
        Ok(listed)
    }

    pub async fn search(
        &self,
        query: &str,
    ) -> Result<bmux_marketplace_plugin_api::marketplace_types::Catalog> {
        let catalog = self.repositories.search(query).await.map_err(lib)?;
        Ok(convert::catalog(catalog))
    }

    pub async fn installed(&self) -> Result<Vec<InstalledPlugin>> {
        let repositories = self.repositories.repositories().await.map_err(lib)?;
        let running = self.host.running().await;
        let problems = self.host.problems().await;
        let installed = self.repositories.installed().await.map_err(lib)?;
        Ok(installed
            .into_iter()
            .map(|(id, plugin)| {
                let mut listed = convert::installed(id, plugin, &repositories);
                listed.running = running
                    .iter()
                    .find(|plugin| plugin.id == listed.id && !plugin.bundled)
                    .map(|plugin| plugin.version.clone());
                if listed.problem.is_none() {
                    listed.problem = problems
                        .iter()
                        .find(|problem| problem.id == listed.id)
                        .map(|problem| problem.reason.clone());
                }
                listed
            })
            .filter(|plugin| plugin.version.is_some() || plugin.problem.is_some())
            .collect())
    }

    pub async fn plan_install(&self, plugins: Vec<PluginRequest>) -> Result<Plan> {
        let request = PlanRequest {
            plugins: plugins.into_iter().map(convert::request).collect(),
            present: self.present.clone(),
            parts: Parts::All,
        };
        let plan = self.repositories.plan(request).await.map_err(lib)?;
        Ok(self.keep_plan(plan))
    }

    /// Plan installing the plugins among the plain files at `location`.
    pub async fn plan_install_files(&self, location: &str, change_origin: bool) -> Result<Plan> {
        let files = PluginFiles::parse(location).map_err(lib)?;
        let plan = self
            .repositories
            .plan_files(files, change_origin, self.present.clone())
            .await
            .map_err(lib)?;
        Ok(self.keep_plan(plan))
    }

    /// Plan installing just the clients' part of `plugins` here, and their files, for a server
    /// on another machine that has the plugins in `there`. From `files`, when
    /// they are plain ones.
    pub async fn plan_client_parts(
        &self,
        files: Option<PluginFiles>,
        plugins: Vec<PluginRequest>,
        there: BTreeMap<String, String>,
    ) -> Result<Plan> {
        let mut present = there;
        present.extend(self.present.clone());
        present.retain(|id, _| plugins.iter().all(|plugin| plugin.id != *id));
        let request = PlanRequest {
            plugins: plugins.into_iter().map(convert::request).collect(),
            present,
            parts: Parts::Only(ComponentRole::Frontend),
        };
        let plan = match files {
            Some(files) => self.repositories.plan_some_files(files, request).await,
            None => self.repositories.plan(request).await,
        }
        .map_err(lib)?;
        Ok(self.keep_plan(plan))
    }

    /// Whether just the clients' part of `id` is installed here, which files alone are too
    /// when they came for a server on another machine.
    pub async fn is_client_part(&self, id: &str) -> Result<bool> {
        let installed = self.repositories.installed().await.map_err(lib)?;
        Ok(installed
            .get(id)
            .and_then(|plugin| plugin.as_ref().ok())
            .and_then(|plugin| plugin.selection.as_ref()?.current.as_ref())
            .is_some_and(|current| current.only == Some(ComponentRole::Frontend)))
    }

    /// Whether the installed version of `id` is files alone.
    pub async fn has_only_files(&self, id: &str) -> Result<bool> {
        let installed = self.repositories.installed().await.map_err(lib)?;
        Ok(installed
            .get(id)
            .and_then(|plugin| plugin.as_ref().ok())
            .is_some_and(|plugin| plugin.active.is_empty() && plugin.resources.is_some()))
    }

    /// Plan updating the plugins `named`, or all that came from a repository.
    pub async fn plan_updates(&self, named: Vec<String>) -> Result<Plan> {
        if !named.is_empty() {
            let installed = self.repositories.installed().await.map_err(lib)?;
            if let Some(missing) = named.iter().find(|id| !installed.contains_key(*id)) {
                return Err(other(format!("'{missing}' is not installed")));
            }
        }
        let plan = self
            .repositories
            .plan_updates(named, self.present.clone())
            .await
            .map_err(lib)?;
        Ok(self.keep_plan(plan))
    }

    fn keep_plan(&self, plan: InstallPlan) -> Plan {
        let token = switchy_uuid::Uuid::new_v4().simple();
        let shown = convert::plan(token.clone(), &plan);
        let mut plans = self.plans.lock().unwrap_or_else(PoisonError::into_inner);
        if plans.len() == KEPT {
            plans.remove(0);
        }
        plans.push((token, plan));
        shown
    }

    /// The plugins of the plan `token` names that no key vouches for.
    pub fn unsigned(&self, token: &str) -> Result<Vec<String>> {
        self.steps(token, |step| !step.is_signed())
    }

    /// The plugins of the plan `token` names that bring files besides the parts
    /// that run.
    pub fn with_files(&self, token: &str) -> Result<Vec<String>> {
        self.steps(token, |step| step.resources.is_some())
    }

    /// The `wanted` plugins of the plan `token` names.
    fn steps(&self, token: &str, wanted: impl Fn(&PlannedPlugin) -> bool) -> Result<Vec<String>> {
        self.plans
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|(known, _)| known == token)
            .map(|(_, plan)| {
                plan.steps
                    .iter()
                    .filter(|step| wanted(step))
                    .map(|step| step.plugin_id.clone())
                    .collect()
            })
            .ok_or(MarketplaceError::OutdatedPlan)
    }

    /// Take the plan `token` names; it is good for one use.
    pub fn take_plan(&self, token: &str) -> Result<InstallPlan> {
        let mut plans = self.plans.lock().unwrap_or_else(PoisonError::into_inner);
        let at = plans
            .iter()
            .position(|(known, _)| known == token)
            .ok_or(MarketplaceError::OutdatedPlan)?;
        Ok(plans.remove(at).1)
    }

    /// A job to report work to.
    #[must_use]
    pub fn new_job(&self) -> Job {
        let mut jobs = self.jobs.lock().unwrap_or_else(PoisonError::into_inner);
        jobs.last += 1;
        let job = Job {
            id: jobs.last,
            jobs: Arc::clone(&self.jobs),
        };
        drop(jobs);
        job.working("Waiting for other changes to finish");
        job
    }

    #[must_use]
    pub fn job(&self, id: u64) -> Option<JobState> {
        let jobs = self.jobs.lock().unwrap_or_else(PoisonError::into_inner);
        jobs.states.get(&id).cloned()
    }

    /// Install `plan`'s plugins and have the server use them.
    pub async fn carry_out(&self, plan: &InstallPlan, job: &Job) {
        let _one = self.changing.lock().await;
        job.finish(self.install(plan, job).await);
    }

    async fn install(&self, plan: &InstallPlan, job: &Job) -> Result<Vec<PluginResult>> {
        let names = plan
            .steps
            .iter()
            .map(|step| step.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let activity = format!("Downloading and checking {names}");
        let size = plan.download_bytes;
        job.downloading(&activity, 0, size);
        let told = job.clone();
        let staged = self
            .repositories
            .stage_with(plan, move |bytes| told.downloading(&activity, bytes, size))
            .await
            .map_err(lib)?;
        if let Err(error) = self.repositories.activate(&staged).await {
            let _ = self.repositories.discard(&staged, Vec::new()).await;
            return Err(lib(error));
        }
        let mut results = Vec::with_capacity(staged.plugins.len());
        for plugin in &staged.plugins {
            job.working(format!("Starting {}", plugin.plugin_id));
            let kind = self
                .start(
                    &plugin.plugin_id,
                    plugin.replaces.is_some(),
                    &plugin.version.components,
                )
                .await;
            results.push(PluginResult {
                id: plugin.plugin_id.clone(),
                version: Some(plugin.version.version.clone()),
                kind,
                shortcuts: shortcuts(
                    &plugin.plugin_id,
                    plugin
                        .artifacts
                        .iter()
                        .map(|part| part.declaration.as_str()),
                ),
            });
        }
        // Versions nothing can go back to any more.
        if let Err(error) = self.repositories.prune(Vec::new()).await {
            switchy_log::warn!(%error, "old plugin versions not deleted");
        }
        Ok(results)
    }

    /// Have the server use the selected version of `id`, or take the change
    /// back.
    async fn start(
        &self,
        id: &str,
        had_version: bool,
        components: &SelectedComponents,
    ) -> ResultKind {
        if components.iter().next().is_none() {
            return self.start_files(id).await;
        }
        let for_server = components.backend.is_some();
        let error = match self.host.sync(id).await {
            None => return ResultKind::Installed,
            Some(Ok(Change::Started | Change::Replaced)) => return ResultKind::Running,
            Some(Ok(Change::Unchanged | Change::Stopped)) => {
                let runs = !for_server
                    || self
                        .host
                        .running()
                        .await
                        .iter()
                        .any(|plugin| plugin.id == id);
                return if runs {
                    ResultKind::Running
                } else {
                    ResultKind::Installed
                };
            }
            Some(Ok(Change::NeedsRestart { reason })) => {
                return ResultKind::NeedsRestart { reason };
            }
            Some(Ok(Change::RolledBack { error } | Change::Failed { error }) | Err(error)) => error,
        };
        let undone = if had_version {
            self.repositories.rollback(id).await.map(|_| ())
        } else {
            self.repositories.remove(id, Vec::new()).await.map(|_| ())
        };
        if let Err(problem) = undone {
            return ResultKind::Failed {
                error: format!("{error}; going back failed too: {problem}"),
            };
        }
        // Whatever the server had to stop for the attempt runs again.
        let back = self.host.sync(id).await;
        match back {
            Some(Err(problem)) => ResultKind::Failed {
                error: format!("{error}; the version before it does not run: {problem}"),
            },
            Some(Ok(Change::NeedsRestart { reason })) => ResultKind::NeedsRestart { reason },
            _ if had_version => ResultKind::RolledBack { error },
            _ => ResultKind::Failed { error },
        }
    }

    /// Files alone are in use once selected. The server hears of it because a
    /// version before may have run there.
    async fn start_files(&self, id: &str) -> ResultKind {
        match self.host.sync(id).await {
            Some(Ok(Change::NeedsRestart { reason })) => {
                return ResultKind::NeedsRestart { reason };
            }
            Some(Err(error) | Ok(Change::Failed { error } | Change::RolledBack { error })) => {
                // Not the files' doing, and nothing they need.
                switchy_log::warn!(%id, %error, "the server did not take note of new files");
            }
            _ => {}
        }
        ResultKind::Running
    }

    /// Refuse to remove a plugin others need.
    pub async fn check_removal(&self, id: &str, even_if_needed: bool) -> Result<()> {
        if even_if_needed {
            return Ok(());
        }
        let plugins = self.repositories.dependents(id).await.map_err(lib)?;
        if plugins.is_empty() {
            Ok(())
        } else {
            Err(MarketplaceError::NeededBy { plugins })
        }
    }

    pub async fn remove(&self, id: &str, job: &Job) {
        let _one = self.changing.lock().await;
        job.working(format!("Removing {id}"));
        let removed = self.repositories.remove(id, Vec::new()).await.map_err(lib);
        job.finish(match removed {
            Err(error) => Err(error),
            Ok(_) => Ok(vec![PluginResult {
                id: id.to_owned(),
                version: None,
                kind: match self.host.sync(id).await {
                    Some(Ok(Change::NeedsRestart { reason })) => {
                        ResultKind::NeedsRestart { reason }
                    }
                    Some(Err(error)) => ResultKind::NeedsRestart { reason: error },
                    _ => ResultKind::Removed,
                },
                shortcuts: Vec::new(),
            }]),
        });
    }

    pub async fn roll_back(&self, id: &str, job: &Job) {
        let _one = self.changing.lock().await;
        job.working(format!("Going back to the previous version of {id}"));
        let selection = self.repositories.rollback(id).await.map_err(lib);
        job.finish(match selection {
            Err(error) => Err(error),
            Ok(selection) => {
                let current = selection.current;
                let components = current
                    .as_ref()
                    .map(|current| current.components.clone())
                    .unwrap_or_default();
                Ok(vec![PluginResult {
                    id: id.to_owned(),
                    version: current.map(|current| current.version),
                    // The version it came from is the one to return to.
                    kind: self.start(id, true, &components).await,
                    shortcuts: Vec::new(),
                }])
            }
        });
    }
}

/// The keys `id` answers by default, as its installed parts declare them.
fn shortcuts<'a>(id: &str, declarations: impl Iterator<Item = &'a str>) -> Vec<Shortcut> {
    let mut found = BTreeMap::new();
    for declaration in declarations {
        let Ok(manifest) = bmux_plugin::PluginManifest::from_toml_str(declaration) else {
            continue;
        };
        for (keys, after_prefix) in [
            (&manifest.keybindings.global, false),
            (&manifest.keybindings.runtime, true),
        ] {
            for (keys, action) in keys {
                let command = action
                    .strip_prefix("plugin:")
                    .and_then(|action| action.strip_prefix(id)?.strip_prefix(':'))
                    .and_then(|name| manifest.commands.iter().find(|known| known.name == name));
                if let Some(command) = command {
                    found.insert(
                        (after_prefix, bmux_plugin_repository::clean(keys, 40)),
                        bmux_plugin_repository::clean(&command.summary, 120),
                    );
                }
            }
        }
    }
    found
        .into_iter()
        .map(|((after_prefix, keys), action)| Shortcut {
            keys,
            after_prefix,
            action,
        })
        .collect()
}

fn lib(error: bmux_plugin_repository::Error) -> MarketplaceError {
    ErrorOf::from(error).0
}

fn parse_key(key: &str) -> Result<PublicKey> {
    key.parse()
        .map_err(|_| other("that is not a repository's public key"))
}

fn is_under(root: &Path, manifest: Option<&str>) -> bool {
    manifest.is_some_and(|manifest| Path::new(manifest).starts_with(root))
}

/// What this machine is called.
#[cfg(not(feature = "simulator"))]
use bmux_ports_discovery::host_name;

/// What this simulated machine is called.
#[cfg(feature = "simulator")]
fn host_name() -> Option<String> {
    let name = fs::read_to_string("/etc/hostname").ok()?;
    Some(name.trim().to_owned()).filter(|name| !name.is_empty())
}

/// The id kept in `file`, made on first use.
fn place_id(file: &Path) -> std::io::Result<String> {
    match fs::read_to_string(file) {
        Ok(id) if !id.trim().is_empty() => return Ok(id.trim().to_owned()),
        // A power cut left it empty, as it was written by an earlier version.
        Ok(_) => fs::remove_file(file)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    if let Some(root) = file.parent() {
        bmux_plugin::filesystem::create_dir_all_durable(root)?;
    }
    let id = switchy_uuid::Uuid::new_v4().simple();
    // Whole or not at all, also after a power cut.
    match bmux_plugin::filesystem::publish_new(file, id.as_bytes()) {
        Ok(()) => Ok(id),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            Ok(fs::read_to_string(file)?.trim().to_owned())
        }
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_place_keeps_its_id_and_never_an_empty_one() {
        let folder = switchy_fs::tempdir().unwrap();
        let file = folder.path().join("plugins/.place");
        let id = place_id(&file).unwrap();
        assert_ne!(id, "");
        assert_eq!(place_id(&file).unwrap(), id);
        fs::write(&file, "").unwrap();
        let again = place_id(&file).unwrap();
        assert_ne!(again, "");
        assert_eq!(place_id(&file).unwrap(), again);
    }

    #[test]
    fn a_mistake_in_the_settings_is_told() {
        let parse = |text: &str| {
            let settings: bmux_toml::Value = bmux_toml::from_str(text).unwrap();
            Settings::parse(Some(&settings))
        };
        assert_eq!(Settings::parse(None), Ok(Settings::default()));
        assert!(parse("signed_only = true").unwrap().signed_only);
        for wrong in ["signed-only = true", "signed_only = \"yes\""] {
            let error = parse(wrong).unwrap_err();
            assert!(error.contains("bmux.marketplace"), "{error}");
        }
    }

    #[test]
    fn a_plugin_tells_its_own_shortcuts() {
        let declaration = r#"
            id = "example.one"
            name = "One"
            version = "1.0.0"

            [[commands]]
            name = "show"
            path = ["show"]
            summary = "Show it"

            [keybindings.global]
            "ctrl+o" = "plugin:example.one:show"
            "ctrl+q" = "quit"
            "ctrl+x" = "plugin:example.one:missing"

            [keybindings.runtime]
            "o" = "plugin:example.one:show"
            "t" = "plugin:example.other:show"
        "#;
        // Both parts declare the same.
        let found = shortcuts("example.one", [declaration, declaration, "?"].into_iter());
        let found = found
            .iter()
            .map(|found| (&found.keys[..], found.after_prefix, &found.action[..]))
            .collect::<Vec<_>>();
        assert_eq!(
            found,
            [("ctrl+o", false, "Show it"), ("o", true, "Show it")]
        );
    }
}
