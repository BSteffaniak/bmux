//! The marketplace in an attached client, as a series of the client's prompts.
//!
//! It works on the plugins of the server the client is attached to. When that
//! server is on another machine, the clients' part of a plugin has to be on
//! this one: the person confirms both together, and this machine takes its
//! part from its own repositories, by its own trust, whatever the server says.

use std::collections::BTreeMap;
use std::sync::Arc;

use bmux_marketplace_plugin_api::marketplace_types::{
    InstalledPlugin, Listing, Machine, MarketplaceError, Part, Plan, PlannedPlugin, PluginRequest,
    PluginResult, Repository, ResultKind,
};
use bmux_plugin::prompt::PromptPort;
use bmux_plugin_sdk::host_points::host_installed_events;
use bmux_plugin_sdk::host_points::host_plugin_problems::PluginProblem;
use bmux_plugin_sdk::host_points::host_plugins_types::{Change, RunningPlugin};
use bmux_plugin_sdk::{
    PluginHostServices, PromptOption, PromptRequest, PromptResponse, PromptValue,
};

use crate::convert::{describe, other};
use crate::installer::{Host, HostFuture, Installer};
use crate::place::Place;
use crate::show;

const TITLE: &str = "Plugins";
const WIDTH: u16 = 92;
/// Wide enough for a plugin's line in the list.
const LIST_WIDTH: u16 = 84;

/// The attached client, which looks again at its plugins when told to.
pub struct AttachedClient(pub PluginHostServices);

impl Host for AttachedClient {
    fn sync<'a>(&'a self, id: &'a str) -> HostFuture<'a, Option<Result<Change, String>>> {
        let event = host_installed_events::EventPayload {
            plugin_id: id.to_owned(),
        };
        let told = serde_json::to_vec(&event)
            .map_err(|error| error.to_string())
            .and_then(|payload| {
                self.0
                    .publish_event(host_installed_events::EVENT_KIND.as_str(), &payload)
                    .map_err(|error| error.to_string())
            });
        if let Err(error) = told {
            switchy_log::warn!(%error, "the client was not told of its new plugins");
        }
        Box::pin(std::future::ready(None))
    }

    fn running(&self) -> HostFuture<'_, Vec<RunningPlugin>> {
        Box::pin(std::future::ready(Vec::new()))
    }

    fn problems(&self) -> HostFuture<'_, Vec<PluginProblem>> {
        Box::pin(std::future::ready(Vec::new()))
    }
}

/// Why a screen ended early.
enum Stop {
    /// The person left it, or the client is going away.
    Closed,
    Problem(MarketplaceError),
}

impl From<MarketplaceError> for Stop {
    fn from(error: MarketplaceError) -> Self {
        Self::Problem(error)
    }
}

type Step<T> = Result<T, Stop>;

/// See the [module documentation](self).
pub struct Ui {
    pub prompt: PromptPort,
    /// Where the plugins are.
    pub server: Place,
    /// This machine's.
    pub client: Arc<Installer>,
}

impl Ui {
    /// Browse until the person leaves.
    pub async fn run(self) {
        loop {
            match self.browse().await {
                Ok(()) | Err(Stop::Closed) => return,
                Err(Stop::Problem(error)) => {
                    if self.tell(TITLE, &[describe(&error)]).await.is_err() {
                        return;
                    }
                    // Nothing to browse without the server.
                    if self.server.machine().await.is_err() {
                        return;
                    }
                }
            }
        }
    }

    async fn ask(&self, request: PromptRequest) -> Step<PromptValue> {
        match self.prompt.request(request).await {
            Ok(PromptResponse::Submitted(value)) => Ok(value),
            Ok(PromptResponse::Cancelled | PromptResponse::RejectedBusy) | Err(_) => {
                Err(Stop::Closed)
            }
        }
    }

    async fn choose(&self, request: PromptRequest) -> Step<String> {
        match self.ask(request).await? {
            PromptValue::Single(choice) => Ok(choice),
            _ => Err(Stop::Closed),
        }
    }

    /// Ask for a yes; leaving the question is a no.
    async fn confirm(&self, title: &str, lines: &[String], yes: &str) -> bool {
        let request = PromptRequest::confirm(title)
            .message(lines.join("\n"))
            .confirm_labels(yes, "Cancel")
            .width_range(60, WIDTH);
        matches!(self.ask(request).await, Ok(PromptValue::Confirm(true)))
    }

    async fn tell(&self, title: &str, lines: &[String]) -> Step<()> {
        let request = menu(title, vec![PromptOption::new("ok", "OK")]).message(lines.join("\n"));
        self.ask(request).await.map(|_| ())
    }

    /// Say what is going on during `work`, which goes on when that is closed.
    async fn during<T>(&self, message: &str, work: impl Future<Output = T> + Send) -> T {
        let hide = vec![PromptOption::new("hide", "Continue in the background")];
        let shown = self.prompt.submit(menu(TITLE, hide).message(message));
        let done = work.await;
        drop(shown);
        done
    }

    async fn browse(&self) -> Step<()> {
        self.during("Reading the repositories...", self.server.refresh())
            .await?;
        loop {
            let catalog = self.server.search("").await?;
            let installed = self.server.installed().await?;
            let repositories = self.server.repositories().await?;
            let machine = self.server.machine().await?.name;
            let request = PromptRequest::search_select(
                TITLE,
                options(&catalog.plugins, &installed, &repositories),
            )
            .message(if repositories.is_empty() {
                format!(
                    "On {machine}. Plugins come from repositories: add one to see what it offers."
                )
            } else {
                format!("On {machine}")
            })
            .width_range(LIST_WIDTH, WIDTH)
            .search_placeholder("Search plugins")
            .submit_label("Open")
            .cancel_label("Close");
            let choice = self.choose(request).await?;
            let (kind, index) = choice.split_once(' ').unwrap_or((&choice, ""));
            let index = index.parse::<usize>().unwrap_or_default();
            let done = match kind {
                "update" => self.update().await,
                "featured" => {
                    let requests = show::featured_requests(&catalog.plugins);
                    self.install(requests).await
                }
                "repositories" => self.repositories().await,
                "plugin" => match catalog.plugins.get(index) {
                    Some(plugin) => {
                        let here = installed.iter().find(|here| here.id == plugin.plugin_id);
                        self.plugin(plugin, here).await
                    }
                    None => Ok(()),
                },
                _ => match installed.get(index) {
                    Some(plugin) => self.unlisted(plugin).await,
                    None => Ok(()),
                },
            };
            match done {
                Ok(()) | Err(Stop::Closed) => {}
                Err(Stop::Problem(error)) => self.tell(TITLE, &[describe(&error)]).await?,
            }
        }
    }

    async fn plugin(&self, plugin: &Listing, here: Option<&InstalledPlugin>) -> Step<()> {
        let mut actions = Vec::new();
        let ours = here.is_some_and(|here| here.repository.as_ref() == Some(&plugin.repository));
        if !plugin.bundled {
            if plugin.update_available {
                actions.push(PromptOption::new("install", "Update"));
            } else if here.is_none() && plugin.unavailable.is_none() {
                actions.push(PromptOption::new("install", "Install"));
            } else if here.is_some() && !ours && plugin.unavailable.is_none() {
                actions.push(PromptOption::new(
                    "replace",
                    "Replace the installed one with this one",
                ));
            }
            if let Some(here) = here.filter(|_| ours) {
                actions.extend(changes_to(here));
            }
        }
        actions.push(PromptOption::new("back", "Back"));
        let request = menu(&plugin.name, actions).message(show::details(plugin).join("\n"));
        let action = self.choose(request).await?;
        match action.as_str() {
            "install" | "replace" => {
                let request = PluginRequest {
                    id: plugin.plugin_id.clone(),
                    repository: Some(plugin.repository.clone()),
                    version: None,
                    change_origin: action == "replace",
                };
                self.install(vec![request]).await
            }
            action => self.change(&plugin.plugin_id, action).await,
        }
    }

    async fn install(&self, requests: Vec<PluginRequest>) -> Step<()> {
        let plan = self
            .during(
                "Working out what that takes...",
                self.server.plan_install(requests),
            )
            .await?;
        self.carry_out(plan).await
    }

    /// An installed plugin that no repository offers.
    async fn unlisted(&self, plugin: &InstalledPlugin) -> Step<()> {
        let mut lines = vec![format!(
            "version {}",
            plugin.version.as_deref().unwrap_or("unknown")
        )];
        lines.push("No configured repository offers it, so it gets no updates.".to_owned());
        lines.extend(plugin.problem.clone());
        let mut actions = changes_to(plugin);
        actions.push(PromptOption::new("back", "Back"));
        let request = menu(&plugin.id, actions).message(lines.join("\n"));
        let action = self.choose(request).await?;
        self.change(&plugin.id, &action).await
    }

    async fn change(&self, id: &str, action: &str) -> Step<()> {
        match action {
            "remove" => self.remove(id).await,
            "rollback" => self.roll_back(id).await,
            _ => Ok(()),
        }
    }

    async fn update(&self) -> Step<()> {
        let plan = self
            .during(
                "Looking for updates...",
                self.server.plan_updates(Vec::new()),
            )
            .await?;
        self.carry_out(plan).await
    }

    /// This machine, when the server is on another one.
    async fn other_machine(&self) -> Step<Option<Machine>> {
        let (server, client) = (self.server.machine().await?, self.client.machine().await?);
        Ok((server.id != client.id).then_some(client))
    }

    /// Show `plan`, with what this machine needs beside it, and carry both
    /// out once confirmed.
    async fn carry_out(&self, plan: Plan) -> Step<()> {
        let machine = self.server.machine().await?;
        let here = self.other_machine().await?;
        let ours = match &here {
            Some(_) if plan.conflicts.is_empty() => self.client_parts(&plan.steps).await?,
            _ => None,
        };
        let lines = show::plans((&plan, &machine), ours.as_ref().zip(here.as_ref()));
        if !plan.conflicts.is_empty() || plan.steps.is_empty() {
            return self.tell(TITLE, &lines).await;
        }
        if !self.confirm("Install?", &lines, "Install").await {
            return Ok(());
        }
        let results = self
            .during("Installing...", self.server.carry_out(&plan.token, |_| {}))
            .await?;
        let mut lines = results
            .iter()
            .map(|result| show::result(result).0)
            .collect::<Vec<_>>();
        let failed = results.iter().any(|result| !show::result(result).1);
        if let (Some(ours), Some(here)) = (ours, here)
            && ours.conflicts.is_empty()
            && !ours.steps.is_empty()
        {
            if failed {
                lines.push(format!("Nothing was changed on {}.", here.name));
            } else {
                lines.extend(self.install_here(&ours, &here).await);
            }
        }
        self.tell(TITLE, &lines).await
    }

    async fn install_here(&self, plan: &Plan, here: &Machine) -> Vec<String> {
        let place = Place::Here(Arc::clone(&self.client));
        let done = self
            .during(
                "Installing the clients' part here...",
                place.carry_out(&plan.token, |_| {}),
            )
            .await;
        match done {
            Ok(results) => results
                .iter()
                .map(|result| client_result(result, here))
                .collect(),
            Err(error) => vec![format!("On {}: {}", here.name, describe(&error))],
        }
    }

    /// The plan for the clients' part of `steps` on this machine; none when
    /// there is nothing to install or the person does not trust its source.
    async fn client_parts(&self, steps: &[PlannedPlugin]) -> Step<Option<Plan>> {
        let wanted = steps
            .iter()
            .filter(|step| step.parts.contains(&Part::Client))
            .collect::<Vec<_>>();
        if wanted.is_empty() {
            return Ok(None);
        }
        let known = self
            .during(
                "Reading this machine's repositories...",
                self.client.refresh(),
            )
            .await?;
        let missing = wanted
            .iter()
            .filter(|step| known.iter().all(|known| known.id != step.repository))
            .map(|step| (step.repository.as_str(), step.location.as_str()))
            .collect::<BTreeMap<_, _>>();
        let place = Place::Here(Arc::clone(&self.client));
        for location in missing.into_values() {
            if !self.add_from(&place, location).await? {
                return Ok(None);
            }
        }
        let requests = wanted
            .iter()
            .map(|step| PluginRequest {
                id: step.id.clone(),
                repository: Some(step.repository.clone()),
                version: Some(step.version.clone()),
                change_origin: false,
            })
            .collect();
        let mut there = self
            .server
            .installed()
            .await?
            .into_iter()
            .filter_map(|plugin| Some((plugin.id, plugin.version?)))
            .collect::<BTreeMap<_, _>>();
        there.extend(
            steps
                .iter()
                .map(|step| (step.id.clone(), step.version.clone())),
        );
        Ok(Some(self.client.plan_client_parts(requests, there).await?))
    }

    async fn remove(&self, id: &str) -> Step<()> {
        let machine = self.server.machine().await?;
        let here = match self.other_machine().await? {
            Some(here) if self.client.is_client_part(id).await? => Some(here),
            _ => None,
        };
        let also = here
            .as_ref()
            .map(|here| format!(" and its clients' part from {}", here.name))
            .unwrap_or_default();
        let question = format!("Remove {id} from {}{also}?", machine.name);
        if !self.confirm("Remove?", &[question], "Remove").await {
            return Ok(());
        }
        let removing = "Removing...";
        let removed = match self
            .during(removing, self.server.remove(id, false, |_| {}))
            .await
        {
            Err(MarketplaceError::NeededBy { plugins }) => {
                let question = format!(
                    "These need it and stop working without it: {}",
                    plugins.join(", ")
                );
                if !self.confirm("Remove?", &[question], "Remove anyway").await {
                    return Ok(());
                }
                self.during(removing, self.server.remove(id, true, |_| {}))
                    .await?
            }
            removed => removed?,
        };
        let mut lines = removed
            .iter()
            .map(|result| show::result(result).0)
            .collect::<Vec<_>>();
        if let Some(here) = here {
            let place = Place::Here(Arc::clone(&self.client));
            match place.remove(id, true, |_| {}).await {
                Ok(_) => lines.push(format!("Its clients' part is removed from {}.", here.name)),
                Err(error) => lines.push(format!("On {}: {}", here.name, describe(&error))),
            }
        }
        self.tell(TITLE, &lines).await
    }

    async fn roll_back(&self, id: &str) -> Step<()> {
        let machine = self.server.machine().await?;
        let question = format!(
            "Go back to the version of {id} that {} had before?",
            machine.name
        );
        if !self.confirm("Go back?", &[question], "Go back").await {
            return Ok(());
        }
        let results = self
            .during("Going back...", self.server.roll_back(id, |_| {}))
            .await?;
        let mut lines = results
            .iter()
            .map(|result| show::result(result).0)
            .collect::<Vec<_>>();
        if self.other_machine().await?.is_some() && self.client.is_client_part(id).await? {
            lines.push(
                "The clients' part on this machine is another version now; this client keeps \
                 showing what it had until they match."
                    .to_owned(),
            );
        }
        self.tell(TITLE, &lines).await
    }

    async fn repositories(&self) -> Step<()> {
        let repositories = self.server.repositories().await?;
        let mut choices = repositories
            .iter()
            .enumerate()
            .map(|(index, repository)| {
                let name = repository.name.as_deref().unwrap_or(&repository.location);
                PromptOption::new(index.to_string(), name).detail(standing(repository))
            })
            .collect::<Vec<_>>();
        choices.push(PromptOption::new("add", "Add a repository..."));
        choices.push(PromptOption::new("back", "Back"));
        let choice = self.choose(menu("Repositories", choices)).await?;
        if choice == "add" {
            let request = PromptRequest::text_input("Add a repository")
                .message("Its address: https://..., github:OWNER/REPO or a folder on the server")
                .input_required(true)
                .submit_label("Look")
                .width_range(60, WIDTH);
            let PromptValue::Text(location) = self.ask(request).await? else {
                return Ok(());
            };
            self.add_from(&self.server, location.trim()).await?;
            return Ok(());
        }
        match choice
            .parse::<usize>()
            .ok()
            .and_then(|index| repositories.get(index))
        {
            Some(repository) => self.repository(repository).await,
            None => Ok(()),
        }
    }

    /// Show what `location` offers and add it to `place` once its key is
    /// approved. Whether it was.
    async fn add_from(&self, place: &Place, location: &str) -> Step<bool> {
        let machine = place.machine().await?;
        let offer = self
            .during("Reading the repository...", place.probe(location))
            .await?;
        let mut lines = vec![format!("For installing plugins on {}:", machine.name)];
        lines.extend(show::offer(&offer));
        let yes = if offer.key.is_some() {
            "Trust this key"
        } else {
            "Add"
        };
        if !self.confirm("Add this repository?", &lines, yes).await {
            return Ok(false);
        }
        place
            .add_repository(&offer.location, offer.key.as_deref())
            .await?;
        Ok(true)
    }

    async fn repository(&self, repository: &Repository) -> Step<()> {
        let mut lines = vec![repository.location.clone(), standing(repository)];
        let mut actions = Vec::new();
        if let Some(change) = &repository.key_change {
            lines.extend(show::key_change(repository, change));
            actions.push(PromptOption::new("approve", "Trust the new key"));
        }
        actions.push(PromptOption::new("remove", "Stop using it"));
        actions.push(PromptOption::new("back", "Back"));
        let name = repository.name.as_deref().unwrap_or(&repository.location);
        let request = menu(name, actions).message(lines.join("\n"));
        match self.choose(request).await?.as_str() {
            "approve" => {
                let change = repository
                    .key_change
                    .as_ref()
                    .ok_or_else(|| other("its key has not changed"))?;
                let asked = show::key_change(repository, change);
                if self
                    .confirm("Trust the new key?", &asked, "Trust the new key")
                    .await
                {
                    self.server
                        .approve_key(&repository.id, &change.new_key)
                        .await?;
                }
                Ok(())
            }
            "remove" => {
                let question =
                    "Plugins installed from it stay, without updates. Stop using it?".to_owned();
                if self.confirm(name, &[question], "Stop using it").await {
                    self.server.remove_repository(&repository.id).await?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

fn menu(title: &str, choices: Vec<PromptOption>) -> PromptRequest {
    PromptRequest::single_select(title, choices).width_range(60, WIDTH)
}

/// What can be done to an installed plugin.
fn changes_to(plugin: &InstalledPlugin) -> Vec<PromptOption> {
    let mut actions = vec![PromptOption::new("remove", "Remove")];
    if let Some(previous) = &plugin.previous {
        actions.push(PromptOption::new(
            "rollback",
            format!("Go back to {previous}"),
        ));
    }
    actions
}

/// The main list: every plugin on offer, those only installed, and the rest.
fn options(
    offered: &[Listing],
    installed: &[InstalledPlugin],
    repositories: &[Repository],
) -> Vec<PromptOption> {
    let updates = offered
        .iter()
        .filter(|plugin| plugin.update_available)
        .count();
    let mut options = Vec::new();
    if updates > 0 {
        let label = format!("Update everything ({updates})");
        options.push(PromptOption::new("update", label));
    }
    let missing = show::missing_featured(offered)
        .map(|plugin| plugin.name.as_str())
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        let label = format!("Install the featured plugins ({})", missing.len());
        options.push(PromptOption::new("featured", label).detail(missing.join(", ")));
    }
    options.extend(offered.iter().enumerate().map(|(index, plugin)| {
        let state = show::state(plugin);
        let featured = if plugin.featured { "featured" } else { "" };
        let detail = [
            featured,
            &state,
            &plugin.repository_name,
            &plugin.description,
        ]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" - ");
        let label = format!("{} {}", plugin.name, plugin.version);
        PromptOption::new(format!("plugin {index}"), &label)
            .detail(detail)
            .search_text(format!(
                "{label} {} {}",
                plugin.plugin_id, plugin.description
            ))
    }));
    options.extend(
        installed
            .iter()
            .enumerate()
            .filter(|(_, here)| offered.iter().all(|plugin| plugin.plugin_id != here.id))
            .map(|(index, here)| {
                PromptOption::new(format!("installed {index}"), &here.id)
                    .detail("installed; no repository offers it")
            }),
    );
    let troubled = repositories
        .iter()
        .filter(|repository| repository.key_change.is_some() || repository.problem.is_some())
        .count();
    options.push(
        PromptOption::new("repositories", "Repositories...").detail(if troubled > 0 {
            format!("{} configured, {troubled} need a look", repositories.len())
        } else {
            format!("{} configured", repositories.len())
        }),
    );
    options
}

fn standing(repository: &Repository) -> String {
    if repository.key_change.is_some() {
        return "signed by another key now: nothing is installed from it until you approve it"
            .to_owned();
    }
    if let Some(problem) = &repository.problem {
        return problem.clone();
    }
    let owner = if repository.third_party {
        "not run by bmux"
    } else {
        "bmux's own"
    };
    repository.fingerprint.as_ref().map_or_else(
        || format!("{owner}, not signed"),
        |key| format!("{owner}, signed by {key}"),
    )
}

fn client_result(result: &PluginResult, here: &Machine) -> String {
    match &result.kind {
        ResultKind::Installed => {
            format!("The clients' part of {} is on {}.", result.id, here.name)
        }
        _ => format!("On {}: {}", here.name, show::result(result).0),
    }
}
