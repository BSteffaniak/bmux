//! Which session a new window goes into: found, chosen by somebody or by what they always do,
//! and connected to. All of it on the attachment's thread; the window only asks and is told.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{SystemTime, UNIX_EPOCH};

use bmux_error::{Context as _, Result};
use bmux_start_screen::{Always, Outcome, Session, SessionState, StartScreen};
use switchy_async::runtime::Runtime;
use switchy_uuid::Uuid;

use super::startup::{Connected, PreparedConnection, StartupPhase, StartupStatus};
use crate::configuration::{OnLaunch, ResolvedConfiguration};
use crate::runtime_paths::RuntimeRoots;
use crate::runtime_selection::{RuntimeRequest, RuntimeSelection};
use crate::sessions::{Found, Home, Tab};
use crate::start_memory::StartMemory;

/// What was chosen, in which scene.
pub(super) struct Decision {
    pub(super) outcome: Outcome,
    pub(super) scene: usize,
}

/// The window's end.
pub(super) struct StartLink {
    offered: Arc<Mutex<Option<StartScreen>>>,
    /// Dropped with the window, which ends the wait for it.
    decided: mpsc::Sender<Decision>,
}

impl StartLink {
    /// What there is to choose from, once each time there is something new to choose.
    pub(super) fn offer(&self) -> Option<StartScreen> {
        self.offered
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    pub(super) fn decide(&self, decision: Decision) {
        // Refused only by a thread that ended, which says so itself.
        let _ = self.decided.send(decision);
    }
}

/// The attachment thread's end.
pub(super) struct Start {
    offered: Arc<Mutex<Option<StartScreen>>>,
    decisions: mpsc::Receiver<Decision>,
    memory: PathBuf,
    /// Ask, whatever somebody always does.
    ask: bool,
}

/// Where to go.
enum Goal {
    To(Found),
    /// To this one, whose server is stopped first, so that this build's can go on with it.
    Moved(Found),
    Fresh,
}

pub(super) fn link(memory: PathBuf, ask: bool) -> (StartLink, Start) {
    let offered = Arc::new(Mutex::new(None));
    let (decided, decisions) = mpsc::channel();
    let link = StartLink {
        offered: Arc::clone(&offered),
        decided,
    };
    let start = Start {
        offered,
        decisions,
        memory,
        ask,
    };
    (link, start)
}

impl Start {
    /// Find the sessions, have one chosen and connect to it.
    pub(super) fn connect(
        self,
        request: &RuntimeRequest,
        configuration: &ResolvedConfiguration,
        status: &StartupStatus,
    ) -> Result<Connected> {
        let mut runtime = executor()?;
        // Reading the bundle takes a while, and nothing about it depends on the choice.
        let (verified, selection) = mpsc::sync_channel(1);
        let (asked, captured) = (request.clone(), configuration.clone());
        std::thread::Builder::new()
            .name("bterm-verify".into())
            .spawn(move || {
                let _ = verified.send(asked.resolve(&captured));
            })
            .context("verify the companion")?;
        let mut selection = Err(selection);

        let settings = &configuration.native.start;
        let mut memory = StartMemory::load(&self.memory);
        let always = settings.on_launch.or(memory.on_launch);
        let mut found = runtime.block_on(find(request, configuration, &memory))?;
        let mut goal = always
            .filter(|_| !self.ask)
            .and_then(|always| automatic(always, &found));
        let build = request.build();
        let mut notice = None;
        loop {
            let chosen = if let Some(goal) = goal.take() {
                goal
            } else {
                let screen = StartScreen::new(shown(&found, build.as_deref(), now()))
                    .in_scene(scene(settings.scene.as_deref(), memory.scene.as_deref()))
                    .with_always(always.is_some_and(|always| always != OnLaunch::Ask))
                    .with_notice(notice.take());
                let screen = if settings.on_launch.is_some() {
                    screen.with_fixed_start()
                } else {
                    screen
                };
                *self.offered.lock().unwrap_or_else(PoisonError::into_inner) = Some(screen);
                status.enter(StartupPhase::Checking);
                let decision = self
                    .decisions
                    .recv()
                    .context("the window closed before a session was chosen")?;
                let (goal, always) = goal_of(decision.outcome, &found)?;
                // Read again: another window may have written it meanwhile.
                memory = StartMemory::load(&self.memory);
                memory.on_launch = always;
                memory.scene = bterm_start_scenes::names()
                    .nth(decision.scene % bterm_start_scenes::names().len())
                    .map(str::to_owned);
                goal
            };
            let own = match &mut selection {
                Ok(own) => own,
                Err(verifying) => {
                    let own = verifying.recv().context("verify the companion")??;
                    crate::startup_timing::mark("companion_verified");
                    selection = Ok(own);
                    selection.as_mut().ok().context("just verified")?
                }
            };
            status.enter(StartupPhase::Connecting);
            match runtime.block_on(open(&chosen, own, configuration)) {
                Ok(opened) => {
                    crate::startup_timing::mark("companion_connected");
                    memory.uses(opened.tab, now());
                    if let Err(error) = memory.save(&self.memory) {
                        eprintln!("bterm: what was chosen is not remembered: {error}");
                    }
                    return Ok(Connected {
                        connection: PreparedConnection {
                            client: opened.client,
                            runtime,
                        },
                        preparation: opened.preparation,
                        selection: opened.selection,
                        target: Some(opened.tab.to_string()),
                    });
                }
                // Without its own server there is nothing else to offer.
                Err(error) if matches!(chosen, Goal::Fresh) => return Err(error),
                Err(error) => {
                    eprintln!("bterm: cannot open the session: {error:#}");
                    runtime = executor()?;
                    found = runtime.block_on(find(request, configuration, &memory))?;
                    notice = Some(failure(&chosen, &found, &error));
                }
            }
        }
    }
}

/// Why `chosen` was not opened, for people, given what there is `now`.
fn failure(chosen: &Goal, now: &[Found], error: &bmux_error::Error) -> String {
    let (Goal::To(chosen) | Goal::Moved(chosen)) = chosen else {
        return format!("A new session cannot be opened: {}", error.root_cause());
    };
    let ran = matches!(chosen.home, Home::Running { .. });
    match now.iter().find(|session| session.has(chosen.front().id)) {
        Some(Found {
            home: Home::Saved { .. },
            ..
        }) if ran => "It has ended meanwhile, and can be brought back as it was saved".into(),
        None if ran => "It has ended meanwhile".into(),
        _ => format!("It cannot be opened: {}", error.root_cause()),
    }
}

/// Keeps the tasks of the client that is made on it.
fn executor() -> Result<Runtime> {
    switchy_async::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("create companion connection executor")
}

#[allow(clippy::cast_possible_truncation)] // milliseconds for the next 500 million years
fn now() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |since| since.as_millis() as u64)
}

/// Every session one could go into, those that run first and those used last before others.
async fn find(
    request: &RuntimeRequest,
    configuration: &ResolvedConfiguration,
    memory: &StartMemory,
) -> Result<Vec<Found>> {
    let Some((installation, scope)) = request.installation(configuration)? else {
        return Ok(Vec::new());
    };
    // Every target's transport is beside this one's.
    let any = installation.for_target(&"0".repeat(64))?;
    let ordinary = RuntimeRoots::standard("default").ok();
    let mut live = BTreeSet::new();
    let mut found = Vec::new();
    for server in crate::sessions::running(&any, ordinary.into_iter().collect()).await {
        if let Some(identity) = &server.identity {
            live.insert(identity.target_id()?);
        }
        found.extend(server.sessions);
    }
    for tab in found.iter_mut().flat_map(|session| &mut session.tabs) {
        tab.used = memory.used.get(&tab.id).copied();
    }
    found.sort_by_key(|found| std::cmp::Reverse(found.used()));
    match crate::sessions::saved(&installation, &scope, &live) {
        Ok(mut saved) => {
            crate::sessions::without(&mut saved, |tab| found.iter().any(|found| found.has(tab)));
            found.extend(saved);
        }
        // What runs can still be gone into.
        Err(error) => eprintln!("bterm: saved sessions are not offered: {error:#}"),
    }
    Ok(found)
}

/// Where somebody who always does the same goes now; `None` to ask, also when it is not
/// possible.
fn automatic(always: OnLaunch, found: &[Found]) -> Option<Goal> {
    let mut found = found.iter();
    match always {
        OnLaunch::Ask => None,
        // The first launch has nothing to go on with.
        OnLaunch::Continue => Some(found.next().cloned().map_or(Goal::Fresh, Goal::To)),
        OnLaunch::Saved => found
            .find(|found| matches!(found.home, Home::Saved { .. }))
            .cloned()
            .map(Goal::To),
        OnLaunch::Fresh => Some(Goal::Fresh),
    }
}

/// What the start screen knows a session by.
fn card_id(found: &Found) -> String {
    found.front().id.to_string()
}

fn known(id: &str, found: &[Found]) -> Result<Found> {
    let mut found = found.iter();
    let known = found.find(|found| card_id(found) == id);
    known.cloned().context("the chosen session is not known")
}

fn goal_of(outcome: Outcome, found: &[Found]) -> Result<(Goal, Option<OnLaunch>)> {
    if let Outcome::Move { id } = &outcome {
        return Ok((Goal::Moved(known(id, found)?), None));
    }
    let (id, always) = match outcome {
        Outcome::Open { id, always } | Outcome::BringBack { id, always } => (Some(id), always),
        Outcome::Fresh { always } => (None, always),
        Outcome::Move { .. } => (None, None),
    };
    let goal = match id {
        None => Goal::Fresh,
        Some(id) => Goal::To(known(&id, found)?),
    };
    let always = always.map(|always| match always {
        Always::Continue => OnLaunch::Continue,
        Always::BringBack => OnLaunch::Saved,
        Always::Fresh => OnLaunch::Fresh,
    });
    Ok((goal, always))
}

struct Opened {
    client: bmux_client::BmuxClient,
    preparation: Option<crate::runtime_launch::NativePreparation>,
    selection: RuntimeSelection,
    /// Where the window goes, by the id of what runs in it.
    tab: Uuid,
}

/// Connect to where `goal` is, or `own` server with it.
async fn open(
    goal: &Goal,
    own: &RuntimeSelection,
    configuration: &ResolvedConfiguration,
) -> Result<Opened> {
    let own_target = own
        .managed_identity()
        .map(|own| own.target_id())
        .transpose()?;
    let selection = match goal {
        // Another build's server is only joined, never started, stopped or changed.
        Goal::To(Found {
            home: Home::Running { roots, .. },
            ..
        }) if roots != own.roots() => RuntimeSelection::External {
            roots: roots.clone(),
        },
        _ => own.clone(),
    };
    if let Goal::To(Found {
        home: Home::Saved { target, roots },
        ..
    }) = goal
        && own_target.as_ref() != Some(target)
    {
        // Two servers must not both go on with one layout.
        bmux_error::ensure!(
            crate::runtime_launch::stopped(roots).await?,
            "its server still runs, but does not answer"
        );
    }
    let (mut client, preparation) =
        crate::runtime_launch::prepare_native_configured(&selection, configuration).await?;
    // Only now that this build's server is there does the other one stop.
    let from = match goal {
        Goal::To(Found {
            home: Home::Saved { target, .. },
            ..
        }) => Some(target),
        Goal::Moved(Found {
            home:
                Home::Running {
                    build: Some((_, target)),
                    roots,
                },
            ..
        }) => {
            end(roots).await?;
            Some(target)
        }
        _ => None,
    };
    let tab = match goal {
        Goal::Fresh => fresh(&mut client).await?,
        Goal::To(found) | Goal::Moved(found) => {
            if let Some(target) = from
                && own_target.as_ref() != Some(target)
            {
                let adopted = bmux_snapshot_plugin_api::snapshot_adopt_v1::client::adopt(
                    &mut client,
                    target.clone(),
                )
                .await?;
                // One tab may have failed; there are the others.
                if let Err(error) = adopted {
                    eprintln!("bterm: not all of the layout is back: {error:?}");
                }
            }
            let sessions =
                bmux_sessions_plugin_api::sessions_state::client::list_sessions(&mut client)
                    .await?;
            // Where somebody was, or as near to that as there still is.
            let mut tabs: Vec<_> = found.tabs.iter().collect();
            tabs.sort_by_key(|tab| tab.later);
            let there = |tab: &&Tab| sessions.iter().any(|session| session.id == tab.id);
            let tab = tabs.into_iter().find(there);
            tab.context("it is not there any more")?.id
        }
    };
    Ok(Opened {
        client,
        preparation,
        selection,
        tab,
    })
}

/// Stop the server with these `roots`, which saves its layout, and wait until it is gone.
async fn end(roots: &RuntimeRoots) -> Result<()> {
    let patience = std::time::Duration::from_secs(20);
    let mut server =
        crate::runtime_launch::connect_at_paths(&roots.config_paths(), patience).await?;
    server.stop_server().await?;
    drop(server);
    let gone = async {
        // One that is just leaving may answer with anything.
        while !matches!(crate::runtime_launch::stopped(roots).await, Ok(true)) {
            switchy_async::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    };
    switchy_async::time::timeout(patience, gone)
        .await
        .context("its server does not stop")
}

/// A session with nothing in it yet, beside those its server has.
async fn fresh(client: &mut bmux_client::BmuxClient) -> Result<Uuid> {
    use bmux_contexts_plugin_api::contexts_state;
    let made =
        bmux_workspaces_plugin_api::whole_sessions_commands_v1::client::new_session(client, None)
            .await?
            .map_err(|error| bmux_error::err!("create a session: {error:?}"))?;
    let tab = made.selected_context_id.context("it has no tab")?;
    let tabs = contexts_state::client::list_contexts(client).await?;
    let tab = tabs.iter().find(|known| known.id == tab);
    let shows = tab.and_then(|tab| tab.attributes.get(crate::sessions::BACKED_BY));
    shows
        .and_then(|id| Uuid::parse_str(id).ok())
        .context("the new session has no id")
}

/// Which scene to begin in: the settings', or the last one, or for `random` another one.
fn scene(configured: Option<&str>, last: Option<&str>) -> usize {
    let at = |name: &str| bterm_start_scenes::names().position(|known| known == name);
    match configured {
        Some("random") => {
            let count = bterm_start_scenes::names().len();
            let last = last.and_then(at).unwrap_or(0);
            // Any but the last one.
            let step = 1 + usize::try_from(now()).unwrap_or(0) % (count - 1).max(1);
            (last + step) % count
        }
        name => name.or(last).and_then(at).unwrap_or(0),
    }
}

/// How many programs end if the server that `session` runs on is stopped for the build `own`,
/// those of its other ones among `found` included; `None` if it is of that build, or no
/// companion at all.
fn moves(session: &Found, found: &[Found], own: Option<&str>) -> Option<usize> {
    let Home::Running {
        build: Some((build, _)),
        ..
    } = &session.home
    else {
        return None;
    };
    let there = found.iter().filter(|other| other.home == session.home);
    let tabs = there.flat_map(|session| &session.tabs);
    let panes = tabs.map(|tab| tab.picture.panes.len());
    (build != own?).then(|| panes.sum())
}

/// The workspace everybody has, which says nothing where it is the only one.
const DEFAULT_WORKSPACE: &str = "default";

fn shown(found: &[Found], own: Option<&str>, now: u64) -> Vec<Session> {
    let home = std::env::home_dir();
    let all = found;
    let sessions = found.iter().map(|found| {
        let named = |tab: &Tab| {
            tab.workspace
                .as_deref()
                .is_some_and(|name| name != DEFAULT_WORKSPACE)
        };
        let named = found.tabs.iter().any(named);
        let tabs: Vec<_> = found
            .tabs
            .iter()
            .map(|tab| bmux_start_screen::Tab {
                workspace: tab.workspace.clone().filter(|_| named).unwrap_or_default(),
                name: tab_name(tab),
                later: tab.later,
                picture: tab.picture.clone(),
            })
            .collect();
        let place = found.front().cwd.as_deref().map(|cwd| {
            let inside = home.as_deref().and_then(|home| cwd.strip_prefix(home).ok());
            match inside {
                Some(inside) if inside.as_os_str().is_empty() => "~".to_owned(),
                Some(inside) => format!("~/{}", inside.display()),
                None => cwd.display().to_string(),
            }
        });
        let state = match found.home {
            Home::Running { .. } => SessionState::Running,
            Home::Saved { .. } => SessionState::Saved,
        };
        let used = if found.tabs.iter().any(|tab| tab.clients > 0) {
            "open in another window".to_owned()
        } else {
            found.used().map(|used| ago(used, now)).unwrap_or_default()
        };
        Session {
            id: card_id(found),
            name: found.name.clone().unwrap_or_else(|| title(&tabs)),
            place: place.unwrap_or_default(),
            state,
            used,
            activity: activity(found),
            tabs,
            moves: moves(found, all, own),
        }
    });
    sessions.collect()
}

/// What `tab` is called: as somebody named it, else after its folder.
fn tab_name(tab: &Tab) -> String {
    // Tabs that nobody named are all called alike.
    let given = tab.name.clone().filter(|name| !is_default(name));
    let folder = || {
        Some(
            tab.cwd
                .as_deref()?
                .file_name()?
                .to_string_lossy()
                .into_owned(),
        )
    };
    let name = given.or_else(folder);
    name.unwrap_or_else(|| "shell".into())
}

/// What a session that nobody named is called: after its workspaces, or, where nobody made
/// any, its tabs, as many as fit in a title, those used last first.
fn title(tabs: &[bmux_start_screen::Tab]) -> String {
    /// Letters of a title.
    const ROOM: usize = 24;
    let mut recent: Vec<_> = tabs.iter().collect();
    recent.sort_by_key(|tab| tab.later);
    let mut names: Vec<&str> = Vec::new();
    for tab in recent {
        let name = if tab.workspace.is_empty() {
            &tab.name
        } else {
            &tab.workspace
        };
        if !names.contains(&name.as_str()) {
            names.push(name);
        }
    }
    let fits = |count: &usize| names[..*count].join(", ").chars().count() <= ROOM;
    let shown = (1..=names.len()).take_while(fits).last().unwrap_or(1);
    let title = names[..shown.min(names.len())].join(", ");
    match names.len().saturating_sub(shown) {
        0 => title,
        more => format!("{title} +{more}"),
    }
}

fn is_default(name: &str) -> bool {
    name.strip_prefix("tab-")
        .is_some_and(|number| number.bytes().all(|digit| digit.is_ascii_digit()))
}

/// More panes that do something make a session livelier.
#[allow(clippy::cast_precision_loss)] // a few panes
fn activity(found: &Found) -> f32 {
    const SHELLS: [&str; 9] = [
        "bash",
        "zsh",
        "fish",
        "nu",
        "sh",
        "dash",
        "pwsh",
        "powershell.exe",
        "cmd.exe",
    ];
    let panes = found.tabs.iter().flat_map(|tab| &tab.picture.panes);
    let busy = panes
        .filter(|pane| !SHELLS.contains(&pane.program.trim_start_matches('-')))
        .count();
    (busy as f32 / 5.0).min(1.0)
}

/// How long ago `used` was, in words.
fn ago(used: u64, now: u64) -> String {
    let minutes = now.saturating_sub(used) / 60_000;
    let (count, unit) = match minutes {
        0 => return "just now".into(),
        1..60 => (minutes, "minute"),
        60..1440 => (minutes / 60, "hour"),
        1440..2880 => return "yesterday".into(),
        2880..86_400 => (minutes / 1440, "day"),
        _ => return "long ago".into(),
    };
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} {unit}{plural} ago")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(id: u128, name: &str, saved: bool) -> Found {
        let roots = RuntimeRoots::from_root(std::env::temp_dir().join("bterm-start-test")).unwrap();
        Found {
            home: if saved {
                Home::Saved {
                    target: "a".repeat(64),
                    roots,
                }
            } else {
                Home::Running { build: None, roots }
            },
            name: None,
            tabs: vec![tab(id, None, name, 0)],
        }
    }

    fn tab(id: u128, workspace: Option<&str>, name: &str, later: usize) -> Tab {
        Tab {
            id: Uuid::from_u128(id),
            workspace: workspace.map(str::to_owned),
            name: Some(name.into()),
            later,
            cwd: Some(std::env::temp_dir().join("project")),
            used: None,
            clients: 0,
            picture: bmux_start_screen::Picture::default(),
        }
    }

    #[test]
    fn a_session_is_one_card_called_after_what_is_in_it() {
        let session = |tabs| Found {
            tabs,
            ..found(1, "", false)
        };
        let titles = |tabs| shown(&[session(tabs)], None, 0)[0].name.clone();
        let default = Some(DEFAULT_WORKSPACE);
        let loose = vec![
            tab(1, default, "editor", 1),
            tab(2, default, "tab-2", 0),
            tab(3, default, "a very long name of a tab", 2),
        ];
        assert_eq!(titles(loose), "project, editor +1");
        let workspaces = vec![
            tab(1, default, "editor", 1),
            tab(2, Some("bmux"), "one", 2),
            tab(3, Some("bmux"), "two", 0),
        ];
        assert_eq!(titles(workspaces), "bmux, default");
        let long = "one name that is longer than any title";
        assert_eq!(titles(vec![tab(1, None, long, 0)]), long);
    }

    #[test]
    fn a_name_somebody_gave_a_session_is_its_title() {
        let named = Found {
            name: Some("the big one".into()),
            ..found(1, "editor", false)
        };
        assert_eq!(shown(&[named], None, 0)[0].name, "the big one");
    }

    #[test]
    fn moving_a_session_ends_what_runs_in_the_others_of_its_server() {
        let on = |build: &str, id: u128| {
            let mut found = found(id, "one", false);
            if let Home::Running { build: of, .. } = &mut found.home {
                *of = Some((build.into(), "target".into()));
            }
            found.tabs[0].picture.panes = vec![bmux_start_screen::Pane::default(); 2];
            found
        };
        let all = [on("other", 1), on("other", 2), on("own", 3)];
        let moves: Vec<_> = shown(&all, Some("own"), 0)
            .iter()
            .map(|session| session.moves)
            .collect();
        assert_eq!(moves, [Some(4), Some(4), None]);
    }

    #[test]
    fn a_failure_says_what_became_of_the_session() {
        let error = bmux_error::Error::msg("refused").context("selected runtime /tmp/long");
        let ran = Goal::To(found(1, "one", false));
        let told = |now: &[Found]| failure(&ran, now, &error);
        assert!(told(&[found(1, "one", true)]).contains("brought back"));
        assert_eq!(told(&[found(2, "two", true)]), "It has ended meanwhile");
        let still = told(&[found(1, "one", false)]);
        assert_eq!(still, "It cannot be opened: refused");
    }

    fn id(goal: Option<Goal>) -> Option<u128> {
        match goal {
            Some(Goal::To(found)) => Some(found.front().id.as_u128()),
            _ => None,
        }
    }

    #[test]
    fn always_does_what_is_possible_and_asks_when_it_is_not() {
        let both = [found(1, "runs", false), found(2, "saved", true)];
        assert_eq!(id(automatic(OnLaunch::Continue, &both)), Some(1));
        assert_eq!(id(automatic(OnLaunch::Continue, &both[1..])), Some(2));
        assert_eq!(id(automatic(OnLaunch::Saved, &both)), Some(2));
        assert!(automatic(OnLaunch::Saved, &both[..1]).is_none());
        assert!(automatic(OnLaunch::Ask, &both).is_none());
        assert!(matches!(
            automatic(OnLaunch::Continue, &[]),
            Some(Goal::Fresh)
        ));
        assert!(matches!(
            automatic(OnLaunch::Fresh, &both),
            Some(Goal::Fresh)
        ));
    }

    #[test]
    fn a_choice_leads_to_its_session_and_is_remembered_by_kind() {
        let both = [found(1, "runs", false), found(2, "saved", true)];
        let outcome = Outcome::BringBack {
            id: Uuid::from_u128(2).to_string(),
            always: Some(Always::BringBack),
        };
        let (goal, always) = goal_of(outcome, &both).unwrap();
        assert_eq!(id(Some(goal)), Some(2));
        assert_eq!(always, Some(OnLaunch::Saved));
        let gone = Outcome::Open {
            id: Uuid::from_u128(9).to_string(),
            always: None,
        };
        assert!(goal_of(gone, &both).is_err());
    }

    #[test]
    fn sessions_that_nobody_named_are_called_after_their_folder() {
        let shown = shown(
            &[found(1, "tab-12", false), found(2, "tab-less", false)],
            None,
            0,
        );
        assert_eq!(shown[0].name, "project");
        assert_eq!(shown[1].name, "tab-less");
    }

    #[test]
    fn a_random_scene_is_never_the_last_one() {
        for last in bterm_start_scenes::names() {
            let next = scene(Some("random"), Some(last));
            assert_ne!(bterm_start_scenes::names().nth(next), Some(last));
        }
        assert_eq!(scene(None, Some("deep-space")), 1);
        assert_eq!(scene(Some("living-light"), Some("deep-space")), 0);
        assert_eq!(scene(None, Some("one that was removed")), 0);
    }

    #[test]
    fn times_are_told_in_words() {
        let minute = 60_000;
        let told = |minutes: u64| ago(0, minutes * minute);
        assert_eq!(told(0), "just now");
        assert_eq!(told(1), "1 minute ago");
        assert_eq!(told(125), "2 hours ago");
        assert_eq!(told(1500), "yesterday");
        assert_eq!(told(3 * 1440), "3 days ago");
        // A clock that was set back.
        assert_eq!(ago(minute, 0), "just now");
    }
}
