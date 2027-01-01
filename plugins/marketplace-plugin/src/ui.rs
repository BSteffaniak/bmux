//! The marketplace in an attached client: one screen over the panes.
//!
//! The screen ([`screen`], drawn by [`view`]) never waits. What a person asks
//! of it is carried out here, in one task per attachment, which writes what
//! comes of it back into the screen. Closing the screen hides it: a change
//! under way goes on, and opening it again shows how far it is.
//!
//! It works on the plugins of the server the client is attached to. When that
//! server is on another machine, the clients' part of a plugin has to be on
//! this one, and so do files such as shaders, which the window draws with: the person confirms both together, and this machine takes its
//! part from its own repositories, by its own trust, whatever the server says.

mod look;
mod screen;
#[cfg(test)]
mod tests;
mod view;

use std::collections::BTreeMap;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use bmux_attach_input_protocol::kept::{KeptPresentation, follow_state};
use bmux_marketplace_plugin_api::marketplace_types::{
    Machine, MarketplaceError, Part, PlannedPlugin, PluginRequest, PluginResult, RepositoryOffer,
    ResultKind,
};
use bmux_plugin::layout::{PluginLayoutId, PluginLayoutRequest};
use bmux_plugin::surface::PluginSurfaceTarget;
use bmux_plugin_repository::PluginFiles;
use bmux_plugin_sdk::PluginHostServices;
use bmux_plugin_sdk::host_points::host_installed_events;
use bmux_plugin_sdk::host_points::host_plugin_problems::PluginProblem;
use bmux_plugin_sdk::host_points::host_plugins_types::{Change, RunningPlugin};
use bmux_plugin_ui::{Mount, MountedUi, UiHandle};
use switchy_async::sync::mpsc;
use switchy_thread::sync::{Arc, Mutex, PoisonError};

use crate::convert::{describe, other};
use crate::installer::{Host, HostFuture, Installer};
use crate::place::{Place, Planned, Progress, plain_files};
use crate::show;
use look::Palette;
use screen::{Answer, Ask, Data, Dialog, Line, Screen};

/// How often what is under way is drawn again.
const BEAT: Duration = Duration::from_millis(90);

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

/// Why something a person asked for ended early.
enum Stop {
    /// They decided against it, or the client is going away.
    Closed,
    Problem(MarketplaceError),
}

impl From<MarketplaceError> for Stop {
    fn from(error: MarketplaceError) -> Self {
        Self::Problem(error)
    }
}

type Step<T> = Result<T, Stop>;

/// The screen of one attachment, taken down when dropped.
pub struct Shown {
    screen: MountedUi<Screen>,
    server: Arc<Mutex<Option<Place>>>,
    asks: mpsc::UnboundedSender<Ask>,
}

impl Shown {
    /// Mount the screen, closed. The returned task does what it is asked.
    pub fn mount(
        presentation: &KeptPresentation,
        client: Arc<Installer>,
    ) -> (Self, impl Future<Output = ()> + Send + 'static) {
        let (asks, asked) = mpsc::unbounded_channel();
        let id = presentation.plugin_id();
        let layout = PluginLayoutId::new(id, "screen");
        let target = PluginSurfaceTarget::Layout(layout.clone());
        let screen = MountedUi::mount(
            &presentation.scope(),
            Screen::new(asks.clone()),
            Mount::new(id, "marketplace", target).input(bmux_attach_input_protocol::endpoint(
                "bmux.marketplace.screen",
            )),
            Some(PluginLayoutRequest::overlay(layout, 0)),
        );
        let server = Arc::new(Mutex::new(None));
        let flows = Flows {
            screen: screen.handle(),
            server: Arc::clone(&server),
            client,
        };
        let shown = Self {
            screen,
            server,
            asks,
        };
        (shown, flows.run(asked))
    }

    /// Open the screen on the plugins of `server`, or close it when it is open.
    pub fn toggle(&self, server: Place) {
        let mut opened = false;
        self.screen.update(|screen| {
            screen.open = !screen.open;
            opened = screen.open;
        });
        if opened {
            *self.server.lock().unwrap_or_else(PoisonError::into_inner) = Some(server);
            // Fails only once the task ended with its attachment.
            let _ = self.asks.send(Ask::Refresh);
        }
    }

    /// Follow the theme until the activation `host` belongs to ends.
    pub fn follow_theme(
        &self,
        host: &PluginHostServices,
    ) -> Result<impl Future<Output = ()> + Send + 'static, String> {
        let mut theme = follow_state(
            host,
            bmux_appearance::RUNTIME_APPEARANCE_STATE_KIND.as_str(),
            bmux_appearance::RuntimeAppearance::default(),
        )?;
        let screen = self.screen.handle();
        Ok(async move {
            loop {
                let look = Palette::from_appearance(&theme.borrow_and_update());
                screen.update_if(|screen| {
                    let changed = screen.look != look;
                    screen.look = look;
                    changed && screen.open
                });
                if theme.changed().await.is_err() {
                    return;
                }
            }
        })
    }
}

struct Flows {
    screen: UiHandle<Screen>,
    /// Where the plugins are, as of the last time the screen was opened.
    server: Arc<Mutex<Option<Place>>>,
    /// This machine's.
    client: Arc<Installer>,
}

impl Flows {
    /// Do what is asked, one change at a time, and read the repositories
    /// beside it.
    async fn run(self, mut asked: mpsc::UnboundedReceiver<Ask>) {
        let mut change = Slot::default();
        let mut check = Slot::default();
        loop {
            // Nothing moves unless something is under way.
            let busy = change.0.is_some() || check.0.is_some();
            switchy_async::select! {
                ask = asked.recv() => match ask {
                    None => return,
                    Some(Ask::Refresh) if check.0.is_none() => {
                        check = Slot(Some(Box::pin(self.check())));
                    }
                    Some(ask) if ask != Ask::Refresh && change.0.is_none() => {
                        change = Slot(Some(Box::pin(self.change(ask))));
                    }
                    // Already at it.
                    Some(_) => {}
                },
                () = &mut change => {}
                () = &mut check => {}
                () = bmux_plugin_sdk::rt::time::sleep(BEAT), if busy => self.beat(),
            }
        }
    }

    fn beat(&self) {
        self.screen.update_if(|screen| {
            let moving = screen.work.is_some() || screen.checking;
            screen.beat += usize::from(moving);
            moving && screen.open
        });
    }

    fn server(&self) -> Step<Place> {
        self.server
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or(Stop::Closed)
    }

    /// Show what is known at once, and then what the repositories say now.
    async fn check(&self) {
        self.screen.update(|screen| screen.checking = true);
        self.read().await;
        let done = match self.server() {
            Ok(server) => server.refresh().await.map(|_| ()),
            Err(_) => Ok(()),
        };
        self.read().await;
        self.screen.update(|screen| {
            screen.checking = false;
            if let Err(error) = done {
                screen.notice = Some(describe(&error));
            }
        });
    }

    /// Read the plugins again, from what was last fetched.
    async fn read(&self) {
        let Ok(server) = self.server() else { return };
        let read = async {
            let catalog = server.search("").await?;
            Ok::<_, MarketplaceError>(Data {
                machine: server.machine().await?.name,
                plugins: catalog.plugins,
                installed: server.installed().await?,
                repositories: server.repositories().await?,
            })
        };
        let read = read.await;
        self.screen.update(|screen| match read {
            Ok(data) => screen.show(data),
            Err(error) => screen.problem = Some(describe(&error)),
        });
    }

    async fn change(&self, ask: Ask) {
        let done = match ask {
            Ask::Refresh => Ok(()),
            Ask::Install(requests) => self.install(requests).await,
            Ask::Update(named) => self.update(named).await,
            Ask::Remove(id) => self.remove(&id).await,
            Ask::RollBack(id) => self.roll_back(&id).await,
            Ask::PickVersion { plugin, versions } => self.pick_version(plugin, &versions).await,
            Ask::AddRepository => self.add_repository().await,
            Ask::Link(link) => self.link(link).await,
            Ask::RemoveRepository(id) => self.remove_repository(&id).await,
            Ask::ApproveKey(id) => self.approve_key(&id).await,
        };
        self.read().await;
        if let Err(Stop::Problem(error)) = done {
            self.tell("That did not work", vec![Line::Bad(describe(&error))]);
        }
    }

    /// Ask for a yes; leaving the question is a no.
    async fn confirm(&self, dialog: Dialog) -> bool {
        self.ask(dialog).await.is_some()
    }

    async fn ask(&self, dialog: Dialog) -> Option<Answer> {
        let mut answer = None;
        self.screen
            .update(|screen| answer = Some(screen.ask(dialog)));
        answer?.await.ok()
    }

    fn tell(&self, title: &str, lines: Vec<Line>) {
        let dialog = Dialog::new(title, lines);
        // There is nothing to answer.
        self.screen.update(|screen| drop(screen.ask(dialog)));
    }

    /// Say what is going on during `work`.
    async fn during<T>(&self, activity: &str, work: impl Future<Output = T> + Send) -> T {
        self.progress(&Progress {
            activity: activity.to_owned(),
            ..Progress::default()
        });
        let done = work.await;
        self.screen.update(|screen| screen.work = None);
        done
    }

    fn progress(&self, progress: &Progress) {
        self.screen.update_if(|screen| {
            screen.work = Some(progress.clone());
            screen.open
        });
    }

    async fn install(&self, requests: Vec<PluginRequest>) -> Step<()> {
        let server = self.server()?;
        let change_origin = requests.iter().any(|request| request.change_origin);
        let plan = self
            .during("Working out what that takes", server.plan_install(requests))
            .await?;
        self.carry_out(&server, plan, change_origin).await
    }

    async fn pick_version(&self, plugin: PluginRequest, versions: &[String]) -> Step<()> {
        let question = Dialog::new(
            format!("Which version of {}?", self.name(&plugin.id)),
            vec![Line::Text(versions.join(", "))],
        );
        let question = question.asking("Choose").input("Its number");
        let Some(Answer::Text(version)) = self.ask(question).await else {
            return Ok(());
        };
        if !versions.contains(&version) {
            return Err(other(format!("there is no version {version}")).into());
        }
        let version = Some(version);
        self.install(vec![PluginRequest { version, ..plugin }])
            .await
    }

    /// Install what is at `given`, or at a link asked for.
    async fn link(&self, given: Option<String>) -> Step<()> {
        let location = if let Some(given) = given {
            given
        } else {
            let question = Dialog::new(
                "Install from a link",
                vec![
                    Line::Text("Where the plugin is:".to_owned()),
                    Line::Muted(
                        "github:OWNER/REPO, https://example.org/plugin.so or a path on the server"
                            .to_owned(),
                    ),
                ],
            );
            let question = question.asking("Look").input("Its address");
            let Some(Answer::Text(typed)) = self.ask(question).await else {
                return Ok(());
            };
            screen::link(&typed).unwrap_or(typed)
        };
        self.take(&location).await
    }

    /// Add the repository at `location` or, when there is none, install the
    /// plain files there.
    async fn take(&self, location: &str) -> Step<()> {
        let server = self.server()?;
        let no_repository = match self
            .during("Looking at what is there", server.probe(location))
            .await
        {
            Ok(offer) => {
                if self.add(&server, offer).await? {
                    self.screen.update(|screen| {
                        screen.search.clear();
                        screen.notice = Some("The repository is added".to_owned());
                    });
                }
                return Ok(());
            }
            Err(error) => describe(&error),
        };
        let read = self
            .during(
                "Reading the plugin",
                server.plan_install_files(location, false),
            )
            .await;
        let plan = match read {
            Ok(plan) => plan,
            Err(error) => {
                let no_files = describe(&error);
                let mut lines = vec![Line::Bad(no_files.clone())];
                if no_repository != no_files {
                    let why = format!("Nor is it a repository: {no_repository}");
                    lines.push(Line::Muted(why));
                }
                self.tell("There is nothing to install", lines);
                return Ok(());
            }
        };
        if plan.conflicts.is_empty() {
            return self.carry_out(&server, plan, false).await;
        }
        // Perhaps only because it is here already, from another place.
        let instead = self
            .during(
                "Reading the plugin",
                server.plan_install_files(location, true),
            )
            .await?;
        if !instead.conflicts.is_empty() {
            return self.carry_out(&server, plan, false).await;
        }
        let mut lines = plan
            .conflicts
            .iter()
            .map(|conflict| Line::Warn(conflict.clone()))
            .collect::<Vec<_>>();
        lines.push(Line::Text(format!(
            "From now on it would come from {location}."
        )));
        let question = Dialog::new("Change where it comes from?", lines);
        if self.confirm(question.asking("Change it").careful()).await {
            self.carry_out(&server, instead, true).await?;
        }
        Ok(())
    }

    async fn update(&self, named: Vec<String>) -> Step<()> {
        let server = self.server()?;
        let plan = self
            .during("Looking for updates", server.plan_updates(named))
            .await?;
        self.carry_out(&server, plan, false).await
    }

    /// This machine, when the server is on another one.
    async fn other_machine(&self, server: &Place) -> Step<Option<Machine>> {
        let (server, client) = (server.machine().await?, self.client.machine().await?);
        Ok((server.id != client.id).then_some(client))
    }

    /// Show `plan`, with what this machine needs beside it, and carry both
    /// out once confirmed.
    async fn carry_out(&self, server: &Place, plan: Planned, change_origin: bool) -> Step<()> {
        let machine = server.machine().await?;
        let here = self.other_machine(server).await?;
        let ours = match &here {
            Some(_) if plan.conflicts.is_empty() => {
                self.client_parts(server, &plan, change_origin).await?
            }
            _ => Ours::default(),
        };
        let lines = plans((&plan, &machine), here.as_ref().map(|here| (&ours, here)));
        if !plan.conflicts.is_empty() {
            self.tell("That is not possible", lines);
            return Ok(());
        }
        if plan.steps.is_empty() {
            self.tell("Nothing to do", lines);
            return Ok(());
        }
        let updates = plan.steps.iter().all(|step| step.replaces.is_some());
        let (question, yes, done) = if updates {
            ("Update", "Update", "Updated")
        } else {
            ("Install", "Install", "Installed")
        };
        let question = match plan.steps.as_slice() {
            [only] => format!("{question} {}?", view::name(&only.name)),
            steps => format!("{question} {} plugins?", steps.len()),
        };
        if !self.confirm(Dialog::new(question, lines).asking(yes)).await {
            return Ok(());
        }
        let results = self
            .during(
                "Installing",
                server.carry_out(&plan.token, |progress| self.progress(progress)),
            )
            .await?;
        let failed = results.iter().any(|result| !show::result(result, None).1);
        let troubled = server.troubled(&results).await;
        let mut lines = self.outcomes(&results, &troubled);
        let ready = ours
            .plans
            .iter()
            .filter(|ours| ours.conflicts.is_empty() && !ours.steps.is_empty())
            .collect::<Vec<_>>();
        if let Some(here) = here.filter(|_| !ready.is_empty()) {
            if failed {
                let text = format!("Nothing was changed on {}.", here.name);
                lines.push(Line::Muted(text));
            } else {
                for ours in ready {
                    lines.extend(self.install_here(ours, &here).await);
                }
            }
        }
        lines.extend(shortcuts(&results, &troubled));
        self.screen.update(|screen| {
            screen.marked.clear();
            if screen::link(screen.search.text()).is_some() {
                screen.search.clear();
            }
        });
        let title = if failed || !troubled.is_empty() {
            "Not everything worked"
        } else {
            done
        };
        self.tell(title, lines);
        Ok(())
    }

    /// What `results` say, where those `troubled` run with a problem.
    fn outcomes(&self, results: &[PluginResult], troubled: &BTreeMap<String, String>) -> Vec<Line> {
        results
            .iter()
            .map(|result| outcome(result, self.name(&result.id), troubled.get(&result.id)))
            .collect()
    }

    /// What people know the plugin `id` as.
    fn name(&self, id: &str) -> String {
        let name = self.screen.read(|screen| {
            let mut plugins = screen.data.iter().flat_map(|data| &data.plugins);
            let plugin = plugins.find(|plugin| plugin.plugin_id == id)?;
            Some(view::name(&plugin.name).to_owned())
        });
        name.flatten().unwrap_or_else(|| id.to_owned())
    }

    async fn install_here(&self, plan: &Planned, here: &Machine) -> Vec<Line> {
        let place = Place::Here(Arc::clone(&self.client));
        let done = self
            .during(
                "Installing the clients' part here",
                place.carry_out(&plan.token, |progress| self.progress(progress)),
            )
            .await;
        match done {
            Ok(results) => results
                .iter()
                .map(|result| client_result(result, here))
                .collect(),
            Err(error) => vec![Line::Bad(format!("On {}: {}", here.name, describe(&error)))],
        }
    }

    /// What the clients' part of `plan`, and its files, take on this machine. Nothing is
    /// planned from a source the person does not trust.
    async fn client_parts(
        &self,
        server: &Place,
        plan: &Planned,
        change_origin: bool,
    ) -> Step<Ours> {
        let mut ours = Ours::default();
        // By where it comes from: repositories together, and each place of
        // plain files.
        let mut wanted = BTreeMap::<_, (Option<PluginFiles>, Vec<&PlannedPlugin>)>::new();
        for step in plan
            .steps
            .iter()
            .filter(|step| step.parts.contains(&Part::Client) || plan.has_files(step))
        {
            let files = plain_files(step);
            let place = files.as_ref().map(|_| step.location.as_str());
            let (_, steps) = wanted.entry(place).or_insert((files, Vec::new()));
            steps.push(step);
        }
        if wanted.is_empty() {
            return Ok(ours);
        }
        let there = server.versions_after(&plan.steps).await?;
        let place = Place::Here(Arc::clone(&self.client));
        for (files, steps) in wanted.into_values() {
            let names = steps
                .iter()
                .map(|step| view::name(&step.name))
                .collect::<Vec<_>>()
                .join(", ");
            if files.is_none() && !self.trusts(&place, &steps).await? {
                continue;
            }
            // A path means something else on this machine.
            if let Some(PluginFiles::Local(_)) = files {
                ours.missing.push(format!(
                    "The clients' part of {names} is not installed here: its files are on the \
                     server's machine. From a GitHub release or a website both get it."
                ));
                continue;
            }
            let from_files = files.is_some();
            let requests = steps
                .iter()
                .map(|step| PluginRequest {
                    id: step.id.clone(),
                    repository: Some(step.repository.clone()),
                    version: Some(step.version.clone()),
                    change_origin,
                })
                .collect();
            let plan = self
                .client
                .plan_client_parts(files, requests, there.clone());
            match self.during("Reading the clients' part", plan).await {
                Ok(plan) => ours.plans.push(place.planned(plan).await?),
                Err(error) if from_files => ours.missing.push(format!(
                    "The clients' part of {names} is not installed here: {}",
                    describe(&error)
                )),
                Err(error) => return Err(error.into()),
            }
        }
        Ok(ours)
    }

    /// Whether this machine has the repositories of `steps`, after asking to
    /// add those it lacks.
    async fn trusts(&self, here: &Place, steps: &[&PlannedPlugin]) -> Step<bool> {
        let known = self
            .during("Reading this machine's repositories", self.client.refresh())
            .await?;
        let missing = steps
            .iter()
            .filter(|step| known.iter().all(|known| known.id != step.repository))
            .map(|step| (step.repository.as_str(), step.location.as_str()))
            .collect::<BTreeMap<_, _>>();
        for location in missing.into_values() {
            let offer = self
                .during("Reading the repository", here.probe(location))
                .await?;
            if !self.add(here, offer).await? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    async fn remove(&self, id: &str) -> Step<()> {
        let server = self.server()?;
        let machine = server.machine().await?;
        let here = match self.other_machine(&server).await? {
            Some(here) if self.client.is_client_part(id).await? => Some(here),
            _ => None,
        };
        let also = here
            .as_ref()
            .map_or_default(|here| format!(", and what is for clients from {}", here.name));
        let question = Dialog::new(
            format!("Remove {}?", self.name(id)),
            vec![Line::Text(format!(
                "It is taken off {}{also}.",
                machine.name
            ))],
        );
        if !self.confirm(question.asking("Remove").careful()).await {
            return Ok(());
        }
        let removing = "Removing";
        let removed = match self
            .during(removing, server.remove(id, false, |_| {}))
            .await
        {
            Err(MarketplaceError::NeededBy { plugins }) => {
                let mut lines = vec![Line::Text(
                    "These need it and stop working without it:".to_owned(),
                )];
                lines.extend(plugins.into_iter().map(Line::Warn));
                let question = Dialog::new("Other plugins need it", lines);
                if !self
                    .confirm(question.asking("Remove anyway").careful())
                    .await
                {
                    return Ok(());
                }
                self.during(removing, server.remove(id, true, |_| {}))
                    .await?
            }
            removed => removed?,
        };
        let mut lines = self.outcomes(&removed, &BTreeMap::new());
        if let Some(here) = here {
            let place = Place::Here(Arc::clone(&self.client));
            lines.push(match place.remove(id, true, |_| {}).await {
                Ok(_) => Line::Good(format!("It is removed from {} too.", here.name)),
                Err(error) => Line::Bad(format!("On {}: {}", here.name, describe(&error))),
            });
        }
        self.tell("Removed", lines);
        Ok(())
    }

    async fn roll_back(&self, id: &str) -> Step<()> {
        let server = self.server()?;
        let machine = server.machine().await?;
        let text = format!(
            "{} goes back to the version of {} it had before.",
            machine.name,
            self.name(id)
        );
        let question = Dialog::new("Go back to the previous version?", vec![Line::Text(text)]);
        if !self.confirm(question.asking("Go back")).await {
            return Ok(());
        }
        let results = self
            .during("Going back", server.roll_back(id, |_| {}))
            .await?;
        let troubled = server.troubled(&results).await;
        let mut lines = self.outcomes(&results, &troubled);
        let here = match self.other_machine(&server).await? {
            Some(here) if self.client.is_client_part(id).await? => Some(here),
            _ => None,
        };
        if let Some(here) = &here
            && self.client.has_only_files(id).await?
        {
            // This client does not have to match the server for them.
            let place = Place::Here(Arc::clone(&self.client));
            lines.push(match place.roll_back(id, |_| {}).await {
                Ok(_) => Line::Good(format!("{} went back too.", here.name)),
                Err(error) => Line::Bad(format!("On {}: {}", here.name, describe(&error))),
            });
        } else if here.is_some() {
            lines.push(Line::Warn(
                "The clients' part on this machine is another version now; this client keeps \
                 showing what it had until they match."
                    .to_owned(),
            ));
        }
        self.tell("Went back", lines);
        Ok(())
    }

    async fn add_repository(&self) -> Step<()> {
        let question = Dialog::new(
            "Add a repository",
            vec![
                Line::Text("Its address, or a folder on the server:".to_owned()),
                Line::Muted("https://example.org/plugins or github:OWNER/REPO".to_owned()),
            ],
        );
        let question = question.asking("Look").input("Its address");
        let Some(Answer::Text(location)) = self.ask(question).await else {
            return Ok(());
        };
        self.take(&screen::link(&location).unwrap_or(location))
            .await
    }

    /// Show what a repository offers and add it to `place` once its key is
    /// approved. Whether it was.
    async fn add(&self, place: &Place, offer: RepositoryOffer) -> Step<bool> {
        let machine = place.machine().await?;
        let mut lines = vec![Line::Heading(offer.name.clone())];
        if !offer.description.is_empty() {
            lines.push(Line::Text(offer.description.clone()));
        }
        lines.push(Line::Muted(offer.location.clone()));
        lines.push(Line::Gap);
        lines.push(Line::Text(format!(
            "{} for installing on {}.",
            match offer.plugins {
                1 => "1 plugin".to_owned(),
                count => format!("{count} plugins"),
            },
            machine.name
        )));
        lines.push(offer.fingerprint.as_ref().map_or_else(
            || {
                Line::Warn(
                    "It is not signed: whoever can write to the folder decides what it offers."
                        .to_owned(),
                )
            },
            |fingerprint| Line::Text(format!("Signed by {fingerprint}")),
        ));
        lines.push(Line::Gap);
        if offer.third_party {
            lines.push(Line::Warn(
                "This repository is not run by bmux. Compare the key with one its owner gave \
                 you some other way."
                    .to_owned(),
            ));
        }
        lines.push(Line::Muted(show::NATIVE_CODE.to_owned()));
        let yes = if offer.key.is_some() {
            "Trust this key"
        } else {
            "Add"
        };
        let question = Dialog::new("Add this repository?", lines);
        if !self.confirm(question.asking(yes).careful()).await {
            return Ok(false);
        }
        place
            .add_repository(&offer.location, offer.key.as_deref())
            .await?;
        Ok(true)
    }

    async fn approve_key(&self, id: &str) -> Step<()> {
        let server = self.server()?;
        let repositories = server.repositories().await?;
        let repository = repositories
            .iter()
            .find(|repository| repository.id == id)
            .ok_or_else(|| other("that repository is gone"))?;
        let change = repository
            .key_change
            .as_ref()
            .ok_or_else(|| other("its key has not changed"))?;
        let [what, meaning] = show::key_change(repository, change);
        let meaning = if change.endorsed {
            Line::Text(meaning)
        } else {
            Line::Warn(meaning)
        };
        let question = Dialog::new("Trust the new key?", vec![Line::Text(what), meaning]);
        if self
            .confirm(question.asking("Trust the new key").careful())
            .await
        {
            self.during(
                "Reading the repository",
                server.approve_key(id, &change.new_key),
            )
            .await?;
        }
        Ok(())
    }

    async fn remove_repository(&self, id: &str) -> Step<()> {
        let server = self.server()?;
        let question = Dialog::new(
            "Stop using this repository?",
            vec![Line::Text(
                "Plugins installed from it stay, without updates.".to_owned(),
            )],
        );
        if self
            .confirm(question.asking("Stop using it").careful())
            .await
        {
            server.remove_repository(id).await?;
        }
        Ok(())
    }
}

/// Work under way; without any it never ends.
#[derive(Default)]
struct Slot<'a>(Option<Pin<Box<dyn Future<Output = ()> + Send + 'a>>>);

impl Future for Slot<'_> {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let Some(work) = &mut self.0 else {
            return Poll::Pending;
        };
        let done = work.as_mut().poll(cx);
        if done.is_ready() {
            self.0 = None;
        }
        done
    }
}

/// What a change takes on this machine, when the server is on another one.
#[derive(Default)]
struct Ours {
    plans: Vec<Planned>,
    /// What cannot be had here, and why.
    missing: Vec<String>,
}

/// What each plan does on its machine, for a person to confirm.
fn plans(server: (&Planned, &Machine), client: Option<(&Ours, &Machine)>) -> Vec<Line> {
    let mut lines = Vec::new();
    let ours = client.iter().flat_map(|(ours, here)| {
        let plans = ours.plans.iter();
        plans.map(|plan| ((plan, *here), "For this client"))
    });
    let plans = std::iter::once((server, "For the server"))
        .chain(ours)
        .collect::<Vec<_>>();
    let both = plans.len() > 1;
    for ((plan, machine), part) in &plans {
        if !plan.steps.is_empty() {
            lines.push(Line::Heading(if both {
                // A long name is cut at the end of the line, so what tells the two apart is first.
                format!("{part}, on {}", machine.name)
            } else {
                format!("On {}", machine.name)
            }));
            for step in &plan.steps {
                lines.push(Line::Gap);
                planned(plan, step, &mut lines);
            }
            lines.push(Line::Gap);
            let size = show::size(plan.download_bytes);
            lines.push(Line::Muted(format!("{size} to download")));
        }
        for id in &plan.unchanged {
            lines.push(Line::Good(format!(
                "{id} is up to date on {}",
                machine.name
            )));
        }
        for conflict in &plan.conflicts {
            lines.push(Line::Bad(format!("On {}: {conflict}", machine.name)));
        }
    }
    if let Some((ours, _)) = client {
        lines.extend(ours.missing.iter().cloned().map(Line::Warn));
    }
    if plans.iter().any(|((plan, _), _)| !plan.steps.is_empty()) {
        lines.push(Line::Gap);
        for meaning in show::meanings(plans.iter().map(|((plan, _), _)| *plan)) {
            lines.push(if meaning == show::NATIVE_CODE {
                Line::Warn(meaning.to_owned())
            } else {
                Line::Muted(meaning.to_owned())
            });
        }
        if show::any_signed(plans.iter().map(|((plan, _), _)| *plan)) {
            lines.push(Line::Muted(show::SIGNATURE.to_owned()));
        }
    }
    lines
}

fn planned(plan: &Planned, step: &PlannedPlugin, lines: &mut Vec<Line>) {
    let version = step.replaces.as_ref().map_or_else(
        || step.version.clone(),
        |old| format!("{old} → {}", step.version),
    );
    let needed = if step.requested {
        ""
    } else {
        ", needed by the others"
    };
    lines.push(Line::Plugin {
        id: step.id.clone(),
        name: view::name(&step.name).to_owned(),
        what: format!("{version} by {}{needed}", step.publisher),
    });
    let parts = show::parts(&step.parts);
    lines.push(Line::About(if step.third_party {
        format!(
            "from {} ({}), which is not run by bmux",
            step.repository_name, step.location
        )
    } else {
        format!("from {}, runs {parts}", step.repository_name)
    }));
    if step.third_party {
        lines.push(Line::About(format!("runs {parts}")));
    }
    if let Some(files) = show::files(plan, step) {
        lines.push(Line::About(files.to_owned()));
    }
    if !plan.is_signed(step) {
        lines.push(Line::About(show::UNSIGNED.to_owned()));
    }
    if let Some(newer) = &step.held_back {
        lines.push(Line::About(format!(
            "{newer} exists, but other plugins need this version"
        )));
    }
    let (asks, list) = if step.replaces.is_some() {
        ("Newly asks for", &step.added_capabilities)
    } else {
        ("Asks for", &step.capabilities)
    };
    if !list.is_empty() {
        lines.push(Line::About(format!("{asks} {}", list.join(", "))));
    }
    if step.replaces.is_some() && !step.live_reload {
        lines.push(Line::About("Needs bmux to restart.".to_owned()));
    }
}

/// What `result` says, of the plugin people know as `name`.
fn outcome(result: &PluginResult, name: String, problem: Option<&String>) -> Line {
    let named = PluginResult {
        id: name,
        ..result.clone()
    };
    let (text, good) = show::result(&named, problem);
    match (&result.kind, good) {
        (ResultKind::NeedsRestart { .. }, _) | (ResultKind::Running, false) => Line::Warn(text),
        (_, true) => Line::Good(text),
        (_, false) => Line::Bad(text),
    }
}

/// The keys what was just installed answers.
fn shortcuts(results: &[PluginResult], troubled: &BTreeMap<String, String>) -> Vec<Line> {
    let shortcuts = results
        .iter()
        .filter(|result| show::result(result, troubled.get(&result.id)).1)
        .flat_map(|result| &result.shortcuts)
        .map(|shortcut| {
            let prefix = if shortcut.after_prefix { "prefix " } else { "" };
            (format!("{prefix}{}", shortcut.keys), &shortcut.action)
        })
        .collect::<Vec<_>>();
    let widest = shortcuts.iter().map(|(keys, _)| keys.len()).max();
    let mut lines = shortcuts
        .iter()
        .map(|(keys, action)| Line::Shortcut {
            keys: format!("{keys:<0$}", widest.unwrap_or_default()),
            action: (*action).clone(),
        })
        .collect::<Vec<_>>();
    if !lines.is_empty() {
        lines.insert(0, Line::Heading("Try it".to_owned()));
    }
    lines
}

fn client_result(result: &PluginResult, here: &Machine) -> Line {
    match &result.kind {
        ResultKind::Installed => Line::Good(format!(
            "The clients' part of {} is on {}.",
            result.id, here.name
        )),
        // Files alone.
        ResultKind::Running => Line::Good(format!("{} is on {}.", result.id, here.name)),
        _ => Line::Bad(format!(
            "On {}: {}",
            here.name,
            show::result(result, None).0
        )),
    }
}
