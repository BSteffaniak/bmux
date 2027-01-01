//! The service: the plugins of the machine this server runs on.

use std::time::Duration;

use bmux_marketplace_plugin_api::marketplace_installed_v1::{Installed, STATE_KIND};
use bmux_marketplace_plugin_api::marketplace_types::{
    Catalog, InstalledPlugin, JobState, Machine, MarketplaceError, Plan, PluginRequest, Repository,
    RepositoryOffer,
};
use bmux_plugin_sdk::author::{self, Call};
use bmux_plugin_sdk::host_points::host_plugin_problems::PluginProblem;
use bmux_plugin_sdk::host_points::host_plugins_types::{Change, RunningPlugin};
use bmux_plugin_sdk::host_points::{
    host_plugin_problems, host_plugins_commands, host_plugins_state,
};
use bmux_plugin_sdk::{
    HOST_CALLER, HostServiceOwnedRequest, PluginHostServices, ServiceKind, remote_caller,
};
use switchy_thread::sync::Arc;
use switchy_thread::sync::atomic::{AtomicU64, Ordering};

use crate::MarketplacePlugin;
use crate::declaration::provides::{
    marketplace_commands, marketplace_files, marketplace_plans, marketplace_resources,
    marketplace_state,
};
use crate::installer::{Host, HostFuture, Installer, Job};

/// How long the host may take to replace a plugin: work under way ends first,
/// and an operating system may take minutes to check a library it has not seen.
const CHANGE_TIME: Duration = Duration::from_mins(10);

/// The server this plugin runs in.
pub struct Server {
    host: PluginHostServices,
    /// How often something was installed or removed.
    changes: AtomicU64,
}

impl Server {
    pub fn new(host: PluginHostServices) -> Self {
        // A command line has nobody to tell.
        if host.publishes_events()
            && let Err(error) = host.register_event_channel(STATE_KIND.as_str(), true)
        {
            switchy_log::warn!(%error, "nobody hears of what is installed");
        }
        Self {
            host,
            changes: AtomicU64::new(0),
        }
    }

    /// Tells whoever shows files of plugins, such as themes, that there may be others now.
    fn tell(&self) {
        let revision = self.changes.fetch_add(1, Ordering::Relaxed) + 1;
        let told = serde_json::to_vec(&Installed { revision })
            .map_err(|error| error.to_string())
            .and_then(|payload| {
                self.host
                    .publish_event(STATE_KIND.as_str(), &payload)
                    .map_err(|error| error.to_string())
            });
        if let Err(error) = told {
            switchy_log::warn!(%error, "nobody hears of what is installed");
        }
    }

    async fn call<R: serde::de::DeserializeOwned>(
        &self,
        (capability, kind): (&str, ServiceKind),
        interface: &str,
        operation: &str,
        request: &(impl serde::Serialize + Sync),
        time: Option<Duration>,
    ) -> Result<R, String> {
        let payload =
            bmux_plugin_sdk::encode_service_message(request).map_err(|error| error.to_string())?;
        let answer = self
            .host
            .call_service_async(
                HostServiceOwnedRequest::new(capability, kind, interface, operation, payload)
                    .with_timeout(time),
            )
            .await
            .map_err(|error| error.to_string())?;
        bmux_plugin_sdk::decode_service_message(&answer).map_err(|error| error.to_string())
    }

    async fn read<R: serde::de::DeserializeOwned + Default>(
        &self,
        interface: &str,
        operation: &str,
    ) -> R {
        self.call(
            ("bmux.plugins.read", ServiceKind::Query),
            interface,
            operation,
            &(),
            None,
        )
        .await
        .unwrap_or_else(|error| {
            switchy_log::warn!(%operation, %error, "the host did not describe its plugins");
            R::default()
        })
    }
}

impl Host for Server {
    fn sync<'a>(&'a self, id: &'a str) -> HostFuture<'a, Option<Result<Change, String>>> {
        Box::pin(async move {
            let changed = self
                .call(
                    ("bmux.plugins.manage", ServiceKind::Command),
                    host_plugins_commands::INTERFACE_ID_STR,
                    host_plugins_commands::OP_SYNC.as_str(),
                    &host_plugins_commands::client::SyncRequest {
                        plugin_id: id.to_owned(),
                        reload: false,
                    },
                    Some(CHANGE_TIME),
                )
                .await;
            self.tell();
            Some(changed)
        })
    }

    fn running(&self) -> HostFuture<'_, Vec<RunningPlugin>> {
        Box::pin(async {
            self.read(
                host_plugins_state::INTERFACE_ID_STR,
                host_plugins_state::OP_RUNNING.as_str(),
            )
            .await
        })
    }

    fn problems(&self) -> HostFuture<'_, Vec<PluginProblem>> {
        Box::pin(async {
            self.read(
                host_plugin_problems::INTERFACE_ID_STR,
                host_plugin_problems::OP_PROBLEMS.as_str(),
            )
            .await
        })
    }
}

type Answer<T> = author::Result<Result<T, MarketplaceError>>;

/// Refuse a call another plugin makes. A person's own client, and this
/// plugin's part in it, may ask, also from another machine: there its host
/// keeps the other plugins from using that name, and the connection was let
/// in to manage this one.
fn for_a_person(cx: &Call) -> Result<(), MarketplaceError> {
    match cx.caller_plugin_id() {
        Some(HOST_CALLER | crate::PLUGIN_ID) => Ok(()),
        Some(caller) if caller == remote_caller(crate::PLUGIN_ID) => Ok(()),
        _ => Err(MarketplaceError::NotAllowed),
    }
}

impl MarketplacePlugin {
    /// Start `work` on a job of its own.
    fn work<F>(
        &self,
        installer: &Arc<Installer>,
        work: impl FnOnce(Arc<Installer>, Job) -> F,
    ) -> Result<u64, MarketplaceError>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let tasks = self
            .tasks
            .get()
            .ok_or_else(|| crate::convert::other("the server cannot start work"))?;
        let job = installer.new_job();
        let id = job.id();
        drop(tasks.spawn_with_name("change plugins", work(Arc::clone(installer), job)));
        Ok(id)
    }

    fn allowed(&self, cx: &Call) -> author::Result<Result<&Arc<Installer>, MarketplaceError>> {
        if let Err(refusal) = for_a_person(cx) {
            return Ok(Err(refusal));
        }
        self.installer
            .get()
            .map(Ok)
            .ok_or_else(|| author::Error::unavailable("the marketplace is not active"))
    }
}

/// The installer, or the refusal as the operation's answer.
macro_rules! installer {
    ($self:ident, $cx:ident) => {
        match $self.allowed($cx)? {
            Ok(installer) => installer,
            Err(refusal) => return Ok(Err(refusal)),
        }
    };
}

// Contract operations are `async fn` by signature; some have nothing to await.
#[allow(clippy::unused_async_trait_impl)]
impl marketplace_state::v1::MarketplaceState for MarketplacePlugin {
    async fn machine(&self, cx: &Call) -> Answer<Machine> {
        Ok(installer!(self, cx).machine().await)
    }

    async fn repositories(&self, cx: &Call) -> Answer<Vec<Repository>> {
        Ok(installer!(self, cx).repositories().await)
    }

    async fn search(&self, cx: &Call, query: String) -> Answer<Catalog> {
        Ok(installer!(self, cx).search(&query).await)
    }

    async fn installed(&self, cx: &Call) -> Answer<Vec<InstalledPlugin>> {
        Ok(installer!(self, cx).installed().await)
    }

    async fn job(&self, cx: &Call, id: u64) -> author::Result<Option<JobState>> {
        Ok(self
            .allowed(cx)?
            .ok()
            .and_then(|installer| installer.job(id)))
    }
}

// As above.
#[allow(clippy::unused_async_trait_impl)]
impl marketplace_files::v1::MarketplaceFiles for MarketplacePlugin {
    async fn plan_install_files(
        &self,
        cx: &Call,
        location: String,
        change_origin: bool,
    ) -> Answer<Plan> {
        Ok(installer!(self, cx)
            .plan_install_files(&location, change_origin)
            .await)
    }
}

// As above.
#[allow(clippy::unused_async_trait_impl)]
impl marketplace_plans::v1::MarketplacePlans for MarketplacePlugin {
    async fn unsigned(&self, cx: &Call, token: String) -> Answer<Vec<String>> {
        Ok(installer!(self, cx).unsigned(&token))
    }
}

// As above.
#[allow(clippy::unused_async_trait_impl)]
impl marketplace_resources::v1::MarketplaceResources for MarketplacePlugin {
    async fn planned(&self, cx: &Call, token: String) -> Answer<Vec<String>> {
        Ok(installer!(self, cx).with_files(&token))
    }
}

// As above: a job only starts here.
#[allow(clippy::unused_async_trait_impl)]
impl marketplace_commands::v1::MarketplaceCommands for MarketplacePlugin {
    async fn probe_repository(&self, cx: &Call, location: String) -> Answer<RepositoryOffer> {
        Ok(installer!(self, cx).probe(&location).await)
    }

    async fn add_repository(
        &self,
        cx: &Call,
        location: String,
        key: Option<String>,
    ) -> Answer<Repository> {
        Ok(installer!(self, cx)
            .add_repository(&location, key.as_deref())
            .await)
    }

    async fn remove_repository(&self, cx: &Call, id: String) -> Answer<()> {
        Ok(installer!(self, cx).remove_repository(&id).await)
    }

    async fn approve_key(&self, cx: &Call, id: String, key: String) -> Answer<()> {
        Ok(installer!(self, cx).approve_key(&id, &key).await)
    }

    async fn refresh(&self, cx: &Call) -> Answer<Vec<Repository>> {
        Ok(installer!(self, cx).refresh().await)
    }

    async fn plan_install(&self, cx: &Call, plugins: Vec<PluginRequest>) -> Answer<Plan> {
        Ok(installer!(self, cx).plan_install(plugins).await)
    }

    async fn plan_updates(&self, cx: &Call, plugins: Vec<String>) -> Answer<Plan> {
        Ok(installer!(self, cx).plan_updates(plugins).await)
    }

    async fn carry_out(&self, cx: &Call, token: String) -> Answer<u64> {
        let installer = installer!(self, cx);
        Ok(installer.take_plan(&token).and_then(|plan| {
            self.work(installer, |installer, job| async move {
                installer.carry_out(&plan, &job).await;
            })
        }))
    }

    async fn remove(&self, cx: &Call, id: String, even_if_needed: bool) -> Answer<u64> {
        let installer = installer!(self, cx);
        if let Err(refusal) = installer.check_removal(&id, even_if_needed).await {
            return Ok(Err(refusal));
        }
        Ok(self.work(installer, |installer, job| async move {
            installer.remove(&id, &job).await;
        }))
    }

    async fn roll_back(&self, cx: &Call, id: String) -> Answer<u64> {
        let installer = installer!(self, cx);
        Ok(self.work(installer, |installer, job| async move {
            installer.roll_back(&id, &job).await;
        }))
    }
}
