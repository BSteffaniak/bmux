//! Finding ports listening in panes, when something happened.
//!
//! No operating system tells an unprivileged process that another one
//! started listening, so the scanner looks when a listener can have
//! appeared or gone, and only where:
//!
//! * a pane's foreground job starts, ends or runs another program (the pane
//!   runtime's `foreground-changed`, with or without shell integration), a
//!   command starts or finishes (shell integration's OSC 133 C and D, which
//!   also covers commands sent to the background), or a pane exits or
//!   restarts: that pane's tree is looked up right away and again on a
//!   backoff ([`BACKOFF`]), since a server takes a moment to listen; past
//!   it, a pane whose tree still runs something (in the foreground or the
//!   background) and listens on nothing is looked up less and less often
//!   ([`LINGER`]) until it listens, goes back to its prompt, or exits;
//! * a request names an app nobody knows yet, or the apps are listed: every
//!   pane is looked up first ([`Scanner::refresh`]), at most once per
//!   [`REFRESH_EVERY`];
//! * at activation, every pane once;
//! * panes that never sent a shell-integration event are swept every
//!   [`SWEEP`]: there, a server sent to the background changes no
//!   foreground job and sends no mark, so nothing else says it started.
//!
//! A lookup reads only the panes' process trees
//! ([`Snapshot::read_trees`]), so its cost follows the panes looked at.
//!
//! A port is named after what it serves: the listening process's working
//! directory (usually the project), else the directory the pane's shell last
//! reported (OSC 7), else the pane's title, else the listening program.
//! Sockets of this process (the gateway itself) are never apps.
use crate::declaration::requires::{
    pane_runtime_events, pane_runtime_state, pane_runtime_terminal_events, workspaces_events,
};
use crate::registry::{Found, Registry};
use bmux_plugin_sdk::PluginHostServices;
use bmux_plugin_sdk::author::Subscription;
use bmux_plugin_sdk::rt;
use bmux_plugin_sdk::rt::time::Instant;
use bmux_ports_discovery::Snapshot;
use bmux_ports_model::Label;
use pane_runtime_events::PaneEvent;
use pane_runtime_terminal_events::{PromptMarkKind, TerminalEvent};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use switchy_uuid::Uuid;
use workspaces_events::WorkspaceEvent;

/// A pane: its session and its id.
type Pane = (Uuid, Uuid);

/// When a pane's tree is looked up again after something happened in it,
/// from the moment it happened: every few hundred milliseconds while a
/// server is most likely starting, then less often, for ones that build
/// first. Each lookup reads only that pane's tree.
pub const BACKOFF: [Duration; 18] = [
    Duration::from_millis(100),
    Duration::from_millis(300),
    Duration::from_millis(600),
    Duration::from_secs(1),
    Duration::from_millis(1_400),
    Duration::from_millis(1_900),
    Duration::from_millis(2_500),
    Duration::from_millis(3_200),
    Duration::from_secs(4),
    Duration::from_secs(5),
    Duration::from_millis(6_500),
    Duration::from_millis(8_500),
    Duration::from_secs(11),
    Duration::from_secs(15),
    Duration::from_secs(20),
    Duration::from_secs(27),
    Duration::from_secs(35),
    Duration::from_secs(45),
];

/// How long a pane waits between lookups once [`BACKOFF`] ran out while its
/// tree still runs something and listens on nothing: a server that builds
/// for minutes before it listens is still found, without looking at a pane
/// whose command is long done. The last interval repeats.
pub const LINGER: [Duration; 3] = [
    Duration::from_secs(60),
    Duration::from_secs(120),
    Duration::from_secs(300),
];

/// How often panes without shell integration are swept.
pub const SWEEP: Duration = Duration::from_secs(60);

/// How often a refresh on demand may look up every pane.
pub const REFRESH_EVERY: Duration = Duration::from_secs(1);

/// The lookups a pane is due, after something happened in it.
#[derive(Debug, Default)]
struct Schedule {
    /// Each pane with [`BACKOFF`] lookups left: when it started and how
    /// many ran.
    panes: HashMap<Pane, (Instant, usize)>,
    /// Panes past their backoff that still run something without listening
    /// ([`LINGER`]): when the next lookup is due (`None` while one runs) and
    /// how many ran.
    lingering: HashMap<Pane, (Option<Instant>, usize)>,
}

impl Schedule {
    /// Something happened in `pane` at `now`: start its lookups over.
    fn start(&mut self, pane: Pane, now: Instant) {
        self.lingering.remove(&pane);
        self.panes.insert(pane, (now, 0));
    }

    /// When the next lookup is due, if any is left.
    fn next_due(&self) -> Option<Instant> {
        let backoff = self
            .panes
            .values()
            .filter_map(|(started, ran)| BACKOFF.get(*ran).map(|delay| *started + *delay));
        let lingering = self.lingering.values().filter_map(|(next, _)| *next);
        backoff.chain(lingering).min()
    }

    /// The panes due at `now`, counting their lookups as run; panes whose
    /// backoff ran out are dropped from it (see [`Self::looked_up`]).
    fn take_due(&mut self, now: Instant) -> HashSet<Pane> {
        let mut due = HashSet::new();
        self.panes.retain(|pane, (started, ran)| {
            if BACKOFF
                .get(*ran)
                .is_some_and(|delay| *started + *delay <= now)
            {
                due.insert(*pane);
                *ran += 1;
            }
            *ran < BACKOFF.len()
        });
        for (pane, (next, _)) in &mut self.lingering {
            if next.is_some_and(|at| at <= now) {
                due.insert(*pane);
                *next = None;
            }
        }
        due
    }

    /// `pane` was looked up at `now` as it fell due; `waiting` says whether
    /// its tree still runs something that listens on nothing (`true` too
    /// when the lookup failed, so it is tried again). Past its backoff, a
    /// waiting pane lingers; any other stops being looked up.
    fn looked_up(&mut self, pane: Pane, waiting: bool, now: Instant) {
        if self.panes.contains_key(&pane) {
            return;
        }
        if !waiting {
            self.lingering.remove(&pane);
            return;
        }
        let entry = self.lingering.entry(pane).or_insert((None, 0));
        let delay = LINGER[entry.1.min(LINGER.len() - 1)];
        *entry = (Some(now + delay), entry.1 + 1);
    }
}

/// Looks up panes' listening ports and keeps the registry current.
pub struct Scanner {
    panes: pane_runtime_state::v1::Client,
    /// Asks which workspace each session is in ([`crate::workspaces`]).
    host: Option<PluginHostServices>,
    /// When the workspaces were last read; `None` once they may have changed.
    workspaces_read: Mutex<Option<Instant>>,
    registry: Arc<Registry>,
    schedule: Mutex<Schedule>,
    /// Panes that sent a shell-integration event; the rest are swept.
    integrated: Mutex<HashSet<Pane>>,
    /// When every pane was last looked up on demand.
    refreshed: switchy_async::sync::Mutex<Option<Instant>>,
    /// Wakes the scheduling loop when a pane's lookups start over.
    wake: switchy_async::sync::Notify,
}

impl Scanner {
    pub fn new(
        panes: pane_runtime_state::v1::Client,
        host: Option<PluginHostServices>,
        registry: Arc<Registry>,
    ) -> Self {
        Self {
            panes,
            host,
            workspaces_read: Mutex::default(),
            registry,
            schedule: Mutex::default(),
            integrated: Mutex::default(),
            refreshed: switchy_async::sync::Mutex::new(None),
            wake: switchy_async::sync::Notify::new(),
        }
    }

    /// Look up every pane now, unless that was done within
    /// [`REFRESH_EVERY`]. Callers about to answer from the registry (a
    /// request for an unknown name, a listing) call this first.
    pub async fn refresh(&self) {
        let mut refreshed = self.refreshed.lock().await;
        let now = Instant::now();
        if refreshed.is_some_and(|at| now.duration_since(at) < REFRESH_EVERY) {
            return;
        }
        let _ = self.look_up(None, "refresh").await;
        *refreshed = Some(Instant::now());
    }

    /// Something happened in `pane`: look it up on the backoff from now.
    fn touch(&self, pane: Pane) {
        lock(&self.schedule).start(pane, Instant::now());
        self.wake.notify_one();
    }

    fn handle_terminal(&self, event: &TerminalEvent) {
        if let TerminalEvent::PromptMark {
            session_id,
            pane_id,
            kind,
            ..
        } = event
        {
            let pane = (*session_id, *pane_id);
            lock(&self.integrated).insert(pane);
            if matches!(
                kind,
                PromptMarkKind::CommandExecuted | PromptMarkKind::CommandFinished
            ) {
                self.touch(pane);
            }
        }
    }

    fn handle_pane(&self, event: &PaneEvent) {
        match event {
            PaneEvent::Exited {
                session_id,
                pane_id,
                ..
            } => {
                lock(&self.integrated).remove(&(*session_id, *pane_id));
                self.touch((*session_id, *pane_id));
            }
            PaneEvent::Restarted {
                session_id,
                pane_id,
            }
            | PaneEvent::ForegroundChanged {
                session_id,
                pane_id,
                ..
            } => self.touch((*session_id, *pane_id)),
            _ => {}
        }
    }

    /// Read which workspace each session is in again, unless that was done
    /// within [`REFRESH_EVERY`] and no workspace changed since.
    async fn read_workspaces(&self) {
        let Some(host) = &self.host else {
            return;
        };
        let now = Instant::now();
        if lock(&self.workspaces_read).is_some_and(|at| now.duration_since(at) < REFRESH_EVERY) {
            return;
        }
        *lock(&self.workspaces_read) = Some(now);
        let workspaces = crate::workspaces::read(host).await.unwrap_or_default();
        if self.registry.set_workspaces(workspaces) {
            switchy_log::info!(apps = ?self.registry.names(), "ports.apps_renamed");
        }
    }

    /// A workspace changed (created, renamed, removed): read them again now.
    async fn workspaces_changed(&self) {
        *lock(&self.workspaces_read) = None;
        self.read_workspaces().await;
    }

    /// Look up `panes` (`None`: every pane) and update the registry with
    /// what their trees listen on. `cause` names what asked, in the log.
    /// Answers the panes whose trees run something that listens on nothing
    /// yet, or `None` when the lookup failed.
    async fn look_up(
        &self,
        panes: Option<HashSet<Pane>>,
        cause: &'static str,
    ) -> Option<HashSet<Pane>> {
        self.read_workspaces().await;
        match find(&self.panes, panes.as_ref()).await {
            Ok((found, busy)) => {
                let listening: HashSet<Pane> = found
                    .iter()
                    .map(|found| (found.session, found.pane))
                    .collect();
                if let Some(apps) = self.registry.set_found(panes.as_ref(), found) {
                    switchy_log::info!(cause, apps = ?apps, "ports.apps_changed");
                }
                Some(busy.difference(&listening).copied().collect())
            }
            Err(error) => {
                switchy_log::warn!(error = %error, "ports.lookup_failed");
                None
            }
        }
    }

    /// The panes no shell-integration event ever came from.
    async fn unintegrated(&self) -> Option<HashSet<Pane>> {
        let processes = self.panes.list_pane_processes().await.ok()?.ok()?;
        let integrated = lock(&self.integrated);
        Some(
            processes
                .panes
                .iter()
                .map(|pane| (pane.session_id, pane.pane_id))
                .filter(|pane| !integrated.contains(pane))
                .collect(),
        )
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Follow the panes' events and run their lookups until the activation ends.
pub async fn run(
    scanner: Arc<Scanner>,
    terminal: pane_runtime_terminal_events::v1::Client,
    lifecycle: pane_runtime_events::v1::Client,
    workspaces: Option<workspaces_events::v1::Client>,
) {
    let _ = scanner.look_up(None, "activation").await;
    // A channel that cannot be followed is left alone; the other triggers
    // still work.
    let mut terminal: Option<Subscription<TerminalEvent>> = terminal
        .subscribe_terminal_event()
        .await
        .inspect_err(
            |error| switchy_log::warn!(error = %error, "ports.terminal_events_unavailable"),
        )
        .ok();
    let mut lifecycle: Option<Subscription<PaneEvent>> = lifecycle
        .subscribe_pane_event()
        .await
        .inspect_err(|error| switchy_log::warn!(error = %error, "ports.pane_events_unavailable"))
        .ok();
    // Without the workspaces plugin, apps are named as one set.
    let mut workspaces: Option<Subscription<WorkspaceEvent>> = match workspaces {
        Some(workspaces) => workspaces.subscribe_workspace_event().await.ok(),
        None => None,
    };
    let mut sweep_at = Instant::now() + SWEEP;
    loop {
        let due_at = lock(&scanner.schedule)
            .next_due()
            .unwrap_or(sweep_at)
            .min(sweep_at);
        switchy_async::select! {
            event = next(&mut terminal) => match event {
                Some(Ok(event)) => scanner.handle_terminal(&event),
                Some(Err(error)) => switchy_log::debug!(error = %error.message, "ports.terminal_event_unreadable"),
                None => terminal = None,
            },
            event = next(&mut lifecycle) => match event {
                Some(Ok(event)) => scanner.handle_pane(&event),
                Some(Err(error)) => switchy_log::debug!(error = %error.message, "ports.pane_event_unreadable"),
                None => lifecycle = None,
            },
            event = next(&mut workspaces) => match event {
                Some(Ok(_)) => scanner.workspaces_changed().await,
                Some(Err(error)) => switchy_log::debug!(error = %error.message, "ports.workspace_event_unreadable"),
                None => workspaces = None,
            },
            () = scanner.wake.notified() => {}
            () = rt::time::sleep_until(due_at) => {
                let now = Instant::now();
                let due = lock(&scanner.schedule).take_due(now);
                if !due.is_empty() {
                    let waiting = scanner.look_up(Some(due.clone()), "event").await;
                    let mut schedule = lock(&scanner.schedule);
                    for pane in due {
                        let waiting = waiting.as_ref().is_none_or(|waiting| waiting.contains(&pane));
                        schedule.looked_up(pane, waiting, now);
                    }
                }
                if now >= sweep_at {
                    sweep_at = now + SWEEP;
                    if let Some(panes) = scanner.unintegrated().await
                        && !panes.is_empty()
                    {
                        let _ = scanner.look_up(Some(panes), "sweep").await;
                    }
                }
            }
        }
    }
}

/// The next event of a followed channel; pending forever once it ended.
async fn next<E: serde::de::DeserializeOwned>(
    subscription: &mut Option<Subscription<E>>,
) -> Option<bmux_plugin_sdk::author::Result<E>> {
    match subscription {
        Some(subscription) => subscription.next().await,
        None => std::future::pending().await,
    }
}

/// Every port listening in the trees of `only` (`None`: every pane), and
/// the panes whose trees run anything besides their own process.
async fn find(
    panes: &pane_runtime_state::v1::Client,
    only: Option<&HashSet<Pane>>,
) -> Result<(Vec<Found>, HashSet<Pane>), String> {
    let processes = panes
        .list_pane_processes()
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| format!("{error:?}"))?;
    let roots: HashMap<u32, Pane> = processes
        .panes
        .iter()
        .filter(|pane| only.is_none_or(|only| only.contains(&(pane.session_id, pane.pane_id))))
        .filter_map(|pane| Some((pane.pid?, (pane.session_id, pane.pane_id))))
        .collect();
    if roots.is_empty() {
        return Ok((Vec::new(), HashSet::new()));
    }
    // Signals only improve names; a pane runtime without them still finds.
    let signals: HashMap<Pane, (Option<String>, Option<String>)> = panes
        .list_pane_signals()
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default()
        .into_iter()
        .map(|signals| {
            (
                (signals.session_id, signals.pane_id),
                (signals.working_directory, signals.title),
            )
        })
        .collect();
    let pids: Vec<u32> = roots.keys().copied().collect();
    let (found, busy) = rt::spawn_blocking_named("ports-lookup", move || {
        Snapshot::read_trees(&pids).map(|snapshot| (snapshot.under(&pids), snapshot.busy(&pids)))
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| error.to_string())?;
    let busy: HashSet<Pane> = busy
        .iter()
        .filter_map(|root| roots.get(root).copied())
        .collect();
    let own = std::process::id();
    let found = found
        .into_iter()
        .filter(|found| found.pid != own)
        .filter_map(|found| {
            let (session, pane) = *roots.get(&found.root)?;
            let (directory, title) = signals.get(&(session, pane)).cloned().unwrap_or_default();
            Some(Found {
                session,
                pane,
                address: found.address,
                // A name the process asks for (`bmux ports run --name`)
                // comes first.
                wish: found
                    .name
                    .as_deref()
                    .and_then(Label::derive)
                    .unwrap_or_else(|| {
                        wish(
                            found.directory.as_deref().and_then(std::path::Path::to_str),
                            directory.as_deref(),
                            title.as_deref(),
                            found.command.as_deref(),
                        )
                    }),
                command: found.command,
                directory: found
                    .directory
                    .as_deref()
                    .and_then(std::path::Path::to_str)
                    .map(ToOwned::to_owned),
            })
        })
        .collect();
    Ok((found, busy))
}

/// The name a pane's port asks for.
fn wish(
    process_directory: Option<&str>,
    directory: Option<&str>,
    title: Option<&str>,
    command: Option<&str>,
) -> Label {
    process_directory
        .and_then(last_component)
        .and_then(Label::derive)
        .or_else(|| directory.and_then(last_component).and_then(Label::derive))
        .or_else(|| title.and_then(Label::derive))
        .or_else(|| command.and_then(program).and_then(Label::derive))
        .unwrap_or_else(|| Label::new("app").expect("`app` is a label"))
}

/// The last path component of an OSC 7 working directory
/// (`file://host/path/to/dir`) or a plain path.
fn last_component(directory: &str) -> Option<&str> {
    let path = directory.strip_prefix("file://").map_or(directory, |rest| {
        rest.find('/').map_or("", |slash| &rest[slash..])
    });
    path.split('/').rfind(|component| !component.is_empty())
}

/// A command line's program name, without its directory.
fn program(command: &str) -> Option<&str> {
    let program = command.split_whitespace().next()?;
    program.rsplit('/').next()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookups_follow_the_backoff_from_each_event_then_stop() {
        let mut schedule = Schedule::default();
        let start = Instant::now();
        let pane = (Uuid::from_u128(1), Uuid::from_u128(2));
        assert_eq!(schedule.next_due(), None);
        schedule.start(pane, start);
        assert_eq!(schedule.next_due(), Some(start + BACKOFF[0]));
        assert!(schedule.take_due(start).is_empty());
        for delay in BACKOFF {
            assert_eq!(schedule.next_due(), Some(start + delay));
            assert_eq!(schedule.take_due(start + delay), HashSet::from([pane]));
        }
        // Done: nothing left until the pane does something again.
        assert_eq!(schedule.next_due(), None);
        let later = start + Duration::from_secs(120);
        schedule.start(pane, later);
        assert_eq!(schedule.next_due(), Some(later + BACKOFF[0]));
        // Another event starts the backoff over.
        let again = later + Duration::from_secs(5);
        schedule.take_due(later + BACKOFF[0]);
        schedule.start(pane, again);
        assert_eq!(schedule.next_due(), Some(again + BACKOFF[0]));
    }

    #[test]
    fn a_pane_still_starting_a_server_lingers_after_the_backoff() {
        let mut schedule = Schedule::default();
        let start = Instant::now();
        let pane = (Uuid::from_u128(1), Uuid::from_u128(2));
        schedule.start(pane, start);
        // Lookups during the backoff don't linger: the backoff goes on.
        for delay in &BACKOFF[..BACKOFF.len() - 1] {
            schedule.take_due(start + *delay);
            schedule.looked_up(pane, true, start + *delay);
        }
        // The last one finds the pane still running something that listens
        // on nothing: it lingers, each wait longer, the last repeating.
        let mut at = start + BACKOFF[BACKOFF.len() - 1];
        assert_eq!(schedule.take_due(at), HashSet::from([pane]));
        for delay in LINGER
            .iter()
            .chain(std::iter::once(&LINGER[LINGER.len() - 1]))
        {
            schedule.looked_up(pane, true, at);
            assert_eq!(schedule.next_due(), Some(at + *delay));
            // Nothing is due while a lookup runs.
            at += *delay;
            assert_eq!(schedule.take_due(at), HashSet::from([pane]));
            assert_eq!(schedule.next_due(), None);
        }
        // It listens now (or went back to its prompt): no more lookups.
        schedule.looked_up(pane, false, at);
        assert_eq!(schedule.next_due(), None);
        // A failed lookup counts as still waiting; an event starts over.
        schedule.looked_up(pane, true, at);
        assert!(schedule.next_due().is_some());
        schedule.start(pane, at);
        assert_eq!(schedule.next_due(), Some(at + BACKOFF[0]));
        assert!(schedule.lingering.is_empty());
    }

    #[test]
    fn ports_are_named_for_the_directory_then_title_then_program() {
        assert_eq!(
            wish(
                Some("/Users/me/src/api"),
                Some("file://h/Users/me"),
                Some("vim"),
                None
            )
            .as_str(),
            "api"
        );
        assert_eq!(
            wish(
                None,
                Some("file://mac.local/Users/me/src/my_site/"),
                Some("vim"),
                Some("node")
            )
            .as_str(),
            "my-site"
        );
        assert_eq!(
            wish(Some("/"), None, Some("API server"), Some("node")).as_str(),
            "api-server"
        );
        assert_eq!(
            wish(
                None,
                None,
                None,
                Some("/usr/local/bin/python3 -m http.server")
            )
            .as_str(),
            "python3"
        );
        assert_eq!(
            wish(None, Some("file://host/"), Some("!!"), None).as_str(),
            "app"
        );
    }

    #[test]
    fn working_directories_give_their_last_component() {
        assert_eq!(last_component("file://host/a/b"), Some("b"));
        assert_eq!(last_component("file:///a/b/"), Some("b"));
        assert_eq!(last_component("/plain/path"), Some("path"));
        assert_eq!(last_component("file://host"), None);
        assert_eq!(last_component("/"), None);
    }
}
