//! The plugins a person's command or screen works on: those of the server it
//! is connected to or, without one, those of this machine.

use std::collections::BTreeMap;
use std::time::Duration;

use bmux_marketplace_plugin_api::marketplace_types::{
    Catalog, InstalledPlugin, JobState, Machine, MarketplaceError, Plan, PlannedPlugin,
    PluginRequest, PluginResult, Repository, RepositoryOffer,
};
use bmux_plugin::AsyncServiceClient;
use bmux_plugin_repository::{PluginFiles, RepositoryLocation};
use bmux_plugin_sdk::author;
use bmux_plugin_sdk::{PluginHostServices, TypedDispatchClient, TypedDispatchClientError};
use switchy_thread::sync::Arc;

use crate::convert::{describe, other};
use crate::declaration::provides::{
    marketplace_commands, marketplace_files, marketplace_plans, marketplace_resources,
    marketplace_state,
};
use crate::installer::Installer;

/// How often a job on the server is asked about.
const POLL: Duration = Duration::from_millis(150);

/// How far work is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Progress {
    pub activity: String,
    pub downloaded: u64,
    /// 0 while nothing is downloaded.
    pub download_bytes: u64,
}

/// A plan with what else a person should know before confirming it.
pub struct Planned {
    plan: Plan,
    /// The plugins no key vouches for.
    unsigned: Vec<String>,
    /// The plugins that bring files besides the parts that run.
    with_files: Vec<String>,
}

impl Planned {
    pub fn is_signed(&self, step: &PlannedPlugin) -> bool {
        !self.unsigned.contains(&step.id)
    }

    /// Whether `step` brings files, for whatever reads them where they are:
    /// shaders, say, for the window that shows them.
    pub fn has_files(&self, step: &PlannedPlugin) -> bool {
        self.with_files.contains(&step.id)
    }
}

impl std::ops::Deref for Planned {
    type Target = Plan;

    fn deref(&self) -> &Plan {
        &self.plan
    }
}

pub type Result<T> = std::result::Result<T, MarketplaceError>;

/// How the server is reached.
#[derive(Clone)]
pub enum Route {
    /// With the command under way, and only until it returns.
    Command(PluginHostServices),
    /// Through the attached client, for as long as it is attached.
    Attached(AsyncServiceClient),
}

impl TypedDispatchClient for Route {
    fn requires_service_contracts(&self) -> bool {
        match self {
            Self::Command(host) => host.requires_service_contracts(),
            Self::Attached(route) => route.requires_service_contracts(),
        }
    }

    async fn invoke_service_raw(
        &mut self,
        capability: &str,
        kind: bmux_ipc::InvokeServiceKind,
        interface_id: &str,
        operation: &str,
        payload: Vec<u8>,
    ) -> std::result::Result<Vec<u8>, TypedDispatchClientError> {
        match self {
            Self::Command(host) => {
                host.invoke_service_raw(capability, kind, interface_id, operation, payload)
                    .await
            }
            Self::Attached(route) => {
                route
                    .invoke_service_raw(capability, kind, interface_id, operation, payload)
                    .await
            }
        }
    }
}

#[derive(Clone)]
pub enum Place {
    /// The machine of the server this client is connected to.
    Server {
        state: Box<marketplace_state::v1::Client<Route>>,
        commands: Box<marketplace_commands::v1::Client<Route>>,
        files: Box<marketplace_files::v1::Client<Route>>,
        plans: Box<marketplace_plans::v1::Client<Route>>,
        resources: Box<marketplace_resources::v1::Client<Route>>,
    },
    /// This machine, with no server to tell.
    Here(Arc<Installer>),
}

fn unreachable(error: &author::Error) -> MarketplaceError {
    other(format!("the bmux server did not answer: {}", error.message))
}

/// Call the server's service or this machine's installer.
macro_rules! ask {
    ($place:expr, $client:ident . $remote:ident ( $($remote_arg:expr),* ), $local:ident ( $($local_arg:expr),* )) => {
        match $place {
            Self::Server { $client, .. } => $client
                .$remote($($remote_arg),*)
                .await
                .unwrap_or_else(|error| Err(unreachable(&error))),
            Self::Here(installer) => installer.$local($($local_arg),*).await,
        }
    };
}

impl Place {
    #[must_use]
    pub fn server(route: Route) -> Self {
        Self::Server {
            state: Box::new(marketplace_state::v1::Client::remote(route.clone())),
            commands: Box::new(marketplace_commands::v1::Client::remote(route.clone())),
            files: Box::new(marketplace_files::v1::Client::remote(route.clone())),
            plans: Box::new(marketplace_plans::v1::Client::remote(route.clone())),
            resources: Box::new(marketplace_resources::v1::Client::remote(route)),
        }
    }

    pub async fn machine(&self) -> Result<Machine> {
        ask!(self, state.machine(), machine())
    }

    pub async fn repositories(&self) -> Result<Vec<Repository>> {
        ask!(self, state.repositories(), repositories())
    }

    pub async fn search(&self, query: &str) -> Result<Catalog> {
        ask!(self, state.search(query.to_owned()), search(query))
    }

    pub async fn installed(&self) -> Result<Vec<InstalledPlugin>> {
        ask!(self, state.installed(), installed())
    }

    /// The plugins that run since `results`, but with a problem, and which.
    pub async fn troubled(&self, results: &[PluginResult]) -> BTreeMap<String, String> {
        match self.installed().await {
            Ok(installed) => crate::show::troubled(results, installed),
            Err(error) => {
                switchy_log::warn!(error = %describe(&error), "plugins' problems are unknown");
                BTreeMap::new()
            }
        }
    }

    pub async fn probe(&self, location: &str) -> Result<RepositoryOffer> {
        ask!(
            self,
            commands.probe_repository(location.to_owned()),
            probe(location)
        )
    }

    pub async fn add_repository(&self, location: &str, key: Option<&str>) -> Result<Repository> {
        ask!(
            self,
            commands.add_repository(location.to_owned(), key.map(str::to_owned)),
            add_repository(location, key)
        )
    }

    pub async fn remove_repository(&self, id: &str) -> Result<()> {
        ask!(
            self,
            commands.remove_repository(id.to_owned()),
            remove_repository(id)
        )
    }

    pub async fn approve_key(&self, id: &str, key: &str) -> Result<()> {
        ask!(
            self,
            commands.approve_key(id.to_owned(), key.to_owned()),
            approve_key(id, key)
        )
    }

    pub async fn refresh(&self) -> Result<Vec<Repository>> {
        ask!(self, commands.refresh(), refresh())
    }

    /// `plan`, made at this place, with which of its plugins are signed and
    /// which bring files.
    pub async fn planned(&self, plan: Plan) -> Result<Planned> {
        let unsigned = match self {
            Self::Server { plans, .. } => plans
                .unsigned(plan.token.clone())
                .await
                .unwrap_or_else(|error| Err(unreachable(&error))),
            Self::Here(installer) => installer.unsigned(&plan.token),
        }?;
        let with_files = match self {
            // An older server knows of no files, and so plans none.
            Self::Server { resources, .. } => resources
                .planned(plan.token.clone())
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default(),
            Self::Here(installer) => installer.with_files(&plan.token)?,
        };
        Ok(Planned {
            plan,
            unsigned,
            with_files,
        })
    }

    /// The versions of the plugins installed here once `steps` are carried out.
    pub async fn versions_after(
        &self,
        steps: &[PlannedPlugin],
    ) -> Result<BTreeMap<String, String>> {
        let installed = self.installed().await?;
        let mut versions = installed
            .into_iter()
            .filter_map(|plugin| Some((plugin.id, plugin.version?)))
            .collect::<BTreeMap<_, _>>();
        versions.extend(
            steps
                .iter()
                .map(|step| (step.id.clone(), step.version.clone())),
        );
        Ok(versions)
    }

    pub async fn plan_install(&self, plugins: Vec<PluginRequest>) -> Result<Planned> {
        let plan = ask!(self, commands.plan_install(plugins), plan_install(plugins));
        self.planned(plan?).await
    }

    /// Plan installing the plugins among the plain files at `location`.
    pub async fn plan_install_files(&self, location: &str, change_origin: bool) -> Result<Planned> {
        let plan = ask!(
            self,
            files.plan_install_files(location.to_owned(), change_origin),
            plan_install_files(location, change_origin)
        );
        self.planned(plan?).await
    }

    /// Plan updating the plugins `named`, or all of them.
    pub async fn plan_updates(&self, named: Vec<String>) -> Result<Planned> {
        let plan = ask!(self, commands.plan_updates(named), plan_updates(named));
        self.planned(plan?).await
    }

    /// Carry out a plan, telling `progress` what happens.
    pub async fn carry_out(
        &self,
        token: &str,
        progress: impl FnMut(&Progress) + Send,
    ) -> Result<Vec<PluginResult>> {
        match self {
            Self::Server { commands, .. } => {
                let started = commands.carry_out(token.to_owned()).await;
                self.follow(started, progress).await
            }
            Self::Here(installer) => {
                let plan = installer.take_plan(token)?;
                let job = installer.new_job();
                let work = installer.carry_out(&plan, &job);
                watch(installer, job.id(), work, progress).await
            }
        }
    }

    pub async fn remove(
        &self,
        id: &str,
        even_if_needed: bool,
        progress: impl FnMut(&Progress) + Send,
    ) -> Result<Vec<PluginResult>> {
        match self {
            Self::Server { commands, .. } => {
                let started = commands.remove(id.to_owned(), even_if_needed).await;
                self.follow(started, progress).await
            }
            Self::Here(installer) => {
                installer.check_removal(id, even_if_needed).await?;
                let job = installer.new_job();
                let work = installer.remove(id, &job);
                watch(installer, job.id(), work, progress).await
            }
        }
    }

    pub async fn roll_back(
        &self,
        id: &str,
        progress: impl FnMut(&Progress) + Send,
    ) -> Result<Vec<PluginResult>> {
        match self {
            Self::Server { commands, .. } => {
                let started = commands.roll_back(id.to_owned()).await;
                self.follow(started, progress).await
            }
            Self::Here(installer) => {
                let job = installer.new_job();
                let work = installer.roll_back(id, &job);
                watch(installer, job.id(), work, progress).await
            }
        }
    }

    async fn follow(
        &self,
        started: author::Result<Result<u64>>,
        mut progress: impl FnMut(&Progress) + Send,
    ) -> Result<Vec<PluginResult>> {
        let id = started.unwrap_or_else(|error| Err(unreachable(&error)))?;
        let Self::Server { state, .. } = self else {
            return finished(None);
        };
        loop {
            match state.job(id).await.map_err(|error| unreachable(&error))? {
                Some(JobState::Working {
                    activity,
                    downloaded,
                    download_bytes,
                }) => progress(&Progress {
                    activity,
                    downloaded,
                    download_bytes,
                }),
                job => return finished(job),
            }
            bmux_plugin_sdk::rt::time::sleep(POLL).await;
        }
    }
}

/// Do `work`, which reports to job `id` of `installer`, telling `progress`.
async fn watch(
    installer: &Installer,
    id: u64,
    work: impl Future<Output = ()> + Send,
    mut progress: impl FnMut(&Progress) + Send,
) -> Result<Vec<PluginResult>> {
    let mut work = std::pin::pin!(work);
    loop {
        let done = switchy_async::select! {
            () = &mut work => true,
            () = bmux_plugin_sdk::rt::time::sleep(POLL) => false,
        };
        match installer.job(id) {
            Some(JobState::Working {
                activity,
                downloaded,
                download_bytes,
            }) if !done => progress(&Progress {
                activity,
                downloaded,
                download_bytes,
            }),
            job if done => return finished(job),
            _ => {}
        }
    }
}

fn finished(job: Option<JobState>) -> Result<Vec<PluginResult>> {
    match job {
        Some(JobState::Done { results }) => Ok(results),
        Some(JobState::Failed { problem }) => Err(other(problem)),
        Some(JobState::Working { .. }) | None => Err(other(
            "what became of the change is unknown; see `bmux plugin installed`",
        )),
    }
}

/// The plain files `step` comes from; none for a repository's.
pub fn plain_files(step: &PlannedPlugin) -> Option<PluginFiles> {
    let files = PluginFiles::parse(&step.location).ok()?;
    let id = RepositoryLocation::Files(files.clone()).id();
    (id == step.repository).then_some(files)
}

/// The repository `named` by its id, name or location.
pub fn find_repository<'a>(repositories: &'a [Repository], named: &str) -> Result<&'a Repository> {
    let mut found = repositories.iter().filter(|repository| {
        repository.id == named
            || repository.location.trim_end_matches('/') == named.trim_end_matches('/')
            || repository.name.as_deref() == Some(named)
            || RepositoryLocation::parse(named).is_ok_and(|location| location.id() == repository.id)
    });
    match (found.next(), found.next()) {
        (Some(repository), None) => Ok(repository),
        (Some(_), Some(_)) => Err(other(format!(
            "several repositories are named '{named}'; use its id or location"
        ))),
        (None, _) => Err(other(format!("no repository '{named}' is configured"))),
    }
}

/// An error as an author error, for a command to fail with.
pub fn failure(error: &MarketplaceError) -> author::Error {
    author::Error::failed(describe(error))
}
