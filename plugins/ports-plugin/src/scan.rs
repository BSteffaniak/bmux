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

/// How long after a lookup that ran `elapsed` after a pane's last event the
/// pane is due again, by [`BACKOFF`], then [`LINGER`]: at the next of those
/// moments, or one whole interval later when that is nearly there already
/// (the lookup was brought forward, [`Schedule::take_due`]). Never longer than
/// the interval that `elapsed` is in, so a pane whose lookup was brought
/// forward never waits longer for the next than the schedule has it wait there.
fn wait_after(elapsed: Duration) -> Duration {
    let mut from = Duration::ZERO;
    let mut lingering = Duration::ZERO;
    let moments = BACKOFF.into_iter().chain(LINGER.into_iter().map(|wait| {
        lingering += wait;
        BACKOFF[BACKOFF.len() - 1] + lingering
    }));
    for moment in moments {
        if elapsed < moment {
            let interval = moment.saturating_sub(from);
            return if elapsed.saturating_sub(from) < interval / 2 {
                moment.saturating_sub(elapsed)
            } else {
                interval
            };
        }
        from = moment;
    }
    LINGER[LINGER.len() - 1]
}

/// A pane something happened in, until it needs no more lookups.
#[derive(Debug)]
struct Waiting {
    /// When something last happened in it.
    since: Instant,
    /// Its last lookup since, or `since`.
    looked: Instant,
    /// Its program ended: unless another runs by now, one lookup is enough.
    exited: bool,
}

impl Waiting {
    fn wait(&self) -> Duration {
        wait_after(self.looked.duration_since(self.since))
    }
}

/// What a lookup says about a pane that was due.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Looked {
    /// Its tree still runs something that listens on nothing. Also when the
    /// lookup failed, so it is tried again.
    Starting,
    /// It listens, or runs nothing besides its own process.
    Settled,
    /// No process runs in it.
    Ended,
    /// There is no such pane.
    Gone,
}

/// The lookups panes are due, after something happened in them.
#[derive(Debug, Default)]
struct Schedule {
    panes: HashMap<Pane, Waiting>,
}

impl Schedule {
    /// Something happened in `pane` at `now` (`exited`: its program ended):
    /// start its lookups over.
    fn start(&mut self, pane: Pane, exited: bool, now: Instant) {
        self.panes.insert(
            pane,
            Waiting {
                since: now,
                looked: now,
                exited,
            },
        );
    }

    /// When the next lookup is due, if any is left.
    fn next_due(&self) -> Option<Instant> {
        self.panes
            .values()
            .map(|waiting| waiting.looked + waiting.wait())
            .min()
    }

    /// The panes to look up at `now`, all in one go. When any is due, those
    /// past half of their wait join it: many panes that did something around
    /// the same time (a restored layout, a row of new tabs) soon share every
    /// lookup, instead of each having its own.
    fn take_due(&mut self, now: Instant) -> HashSet<Pane> {
        if self.next_due().is_none_or(|due| due > now) {
            return HashSet::new();
        }
        self.panes
            .iter_mut()
            .filter(|(_, waiting)| now.duration_since(waiting.looked) >= waiting.wait() / 2)
            .map(|(pane, waiting)| {
                waiting.looked = now;
                *pane
            })
            .collect()
    }

    /// What the lookup that `pane` was due found. Past its backoff only a pane
    /// still starting something is looked up again, and one that ended never.
    fn looked_up(&mut self, pane: Pane, looked: Looked) {
        let Some(waiting) = self.panes.get_mut(&pane) else {
            return;
        };
        let over = waiting.looked.duration_since(waiting.since) >= BACKOFF[BACKOFF.len() - 1];
        let done = match looked {
            Looked::Starting => false,
            Looked::Settled => over,
            // A new program may only just be starting in it, unless the last
            // thing that happened is that its program ended.
            Looked::Ended => over || waiting.exited,
            Looked::Gone => true,
        };
        if done {
            self.panes.remove(&pane);
        } else if looked != Looked::Ended {
            waiting.exited = false;
        }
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
        let _ = self.look_up(&Wanted::Every, "refresh").await;
        *refreshed = Some(Instant::now());
    }

    /// Something happened in `pane` (`exited`: its program ended): look it up
    /// on the backoff from now.
    fn touch(&self, pane: Pane, exited: bool) {
        lock(&self.schedule).start(pane, exited, Instant::now());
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
                self.touch(pane, false);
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
                self.touch((*session_id, *pane_id), true);
            }
            PaneEvent::Restarted {
                session_id,
                pane_id,
            }
            | PaneEvent::ForegroundChanged {
                session_id,
                pane_id,
                ..
            } => self.touch((*session_id, *pane_id), false),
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

    /// A workspace changed (created, renamed, removed): read them again now if
    /// an app is named for one, else with the first app.
    async fn workspaces_changed(&self) {
        *lock(&self.workspaces_read) = None;
        if !self.registry.names().is_empty() {
            self.read_workspaces().await;
        }
    }

    /// Look up the `wanted` panes, all in one reading of the system, and update
    /// the registry with what their trees listen on. `cause` names what asked,
    /// in the log. Answers what it says about each pane (one left out is gone),
    /// or `None` when the lookup failed.
    async fn look_up(&self, wanted: &Wanted, cause: &'static str) -> Option<HashMap<Pane, Looked>> {
        self.try_look_up(wanted, cause)
            .await
            .inspect_err(|error| switchy_log::warn!(error = %error, "ports.lookup_failed"))
            .ok()
    }

    async fn try_look_up(
        &self,
        wanted: &Wanted,
        cause: &'static str,
    ) -> Result<HashMap<Pane, Looked>, String> {
        let processes = self
            .panes
            .list_pane_processes()
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| format!("{error:?}"))?;
        let panes: HashMap<Pane, Option<u32>> = {
            let integrated = lock(&self.integrated);
            processes
                .panes
                .iter()
                .map(|pane| ((pane.session_id, pane.pane_id), pane.pid))
                .filter(|(pane, _)| wanted.includes(pane, &integrated))
                .collect()
        };
        let (found, busy) = find(&self.panes, &panes).await?;
        let covered = match wanted {
            Wanted::Every => None,
            // Also those that are gone, whose ports are dropped.
            Wanted::These(due) | Wanted::TheseAndUnintegrated(due) => {
                Some(due.iter().chain(panes.keys()).copied().collect())
            }
        };
        // Which workspace a session is in matters only for apps' names.
        if !found.is_empty() || !self.registry.names().is_empty() {
            self.read_workspaces().await;
        }
        let listening: HashSet<Pane> = found
            .iter()
            .map(|found| (found.session, found.pane))
            .collect();
        if let Some(apps) = self.registry.set_found(covered.as_ref(), found) {
            switchy_log::info!(cause, apps = ?apps, "ports.apps_changed");
        }
        Ok(panes
            .into_iter()
            .map(|(pane, pid)| {
                let looked = match pid {
                    None => Looked::Ended,
                    Some(_) if busy.contains(&pane) && !listening.contains(&pane) => {
                        Looked::Starting
                    }
                    Some(_) => Looked::Settled,
                };
                (pane, looked)
            })
            .collect())
    }
}

/// The panes a lookup is for.
enum Wanted {
    Every,
    These(HashSet<Pane>),
    /// These, and every pane no shell-integration event ever came from.
    TheseAndUnintegrated(HashSet<Pane>),
}

impl Wanted {
    fn includes(&self, pane: &Pane, integrated: &HashSet<Pane>) -> bool {
        match self {
            Self::Every => true,
            Self::These(due) => due.contains(pane),
            Self::TheseAndUnintegrated(due) => due.contains(pane) || !integrated.contains(pane),
        }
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
    let _ = scanner.look_up(&Wanted::Every, "activation").await;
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
                let sweep = now >= sweep_at;
                if due.is_empty() && !sweep {
                    continue;
                }
                let (wanted, cause) = if sweep {
                    sweep_at = now + SWEEP;
                    (Wanted::TheseAndUnintegrated(due.clone()), "sweep")
                } else {
                    (Wanted::These(due.clone()), "event")
                };
                let looked = scanner.look_up(&wanted, cause).await;
                let mut schedule = lock(&scanner.schedule);
                for pane in due {
                    let looked = looked.as_ref().map_or(Looked::Starting, |looked| {
                        looked.get(&pane).copied().unwrap_or(Looked::Gone)
                    });
                    schedule.looked_up(pane, looked);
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

/// Every port listening in the trees of `panes` (each pane's root process),
/// and the panes whose trees run anything besides that process.
async fn find(
    client: &pane_runtime_state::v1::Client,
    panes: &HashMap<Pane, Option<u32>>,
) -> Result<(Vec<Found>, HashSet<Pane>), String> {
    let roots: HashMap<u32, Pane> = panes
        .iter()
        .filter_map(|(pane, pid)| Some(((*pid)?, *pane)))
        .collect();
    if roots.is_empty() {
        return Ok((Vec::new(), HashSet::new()));
    }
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
    if found.is_empty() {
        return Ok((Vec::new(), busy));
    }
    // Signals only improve names; a pane runtime without them still finds.
    let signals: HashMap<Pane, (Option<String>, Option<String>)> = client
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

    fn pane(id: u128) -> Pane {
        (Uuid::from_u128(1), Uuid::from_u128(id))
    }

    #[test]
    fn lookups_follow_the_backoff_from_each_event_then_stop() {
        let mut schedule = Schedule::default();
        let start = Instant::now();
        let pane = pane(2);
        assert_eq!(schedule.next_due(), None);
        schedule.start(pane, false, start);
        assert_eq!(schedule.next_due(), Some(start + BACKOFF[0]));
        assert!(schedule.take_due(start).is_empty());
        for delay in BACKOFF {
            assert_eq!(schedule.next_due(), Some(start + delay));
            assert_eq!(schedule.take_due(start + delay), HashSet::from([pane]));
            schedule.looked_up(pane, Looked::Settled);
        }
        // Done: nothing left until the pane does something again.
        assert_eq!(schedule.next_due(), None);
        let later = start + Duration::from_secs(120);
        schedule.start(pane, false, later);
        assert_eq!(schedule.next_due(), Some(later + BACKOFF[0]));
        // Another event starts the backoff over.
        let again = later + Duration::from_secs(5);
        schedule.take_due(later + BACKOFF[0]);
        schedule.start(pane, false, again);
        assert_eq!(schedule.next_due(), Some(again + BACKOFF[0]));
    }

    #[test]
    fn a_pane_still_starting_a_server_lingers_after_the_backoff() {
        let mut schedule = Schedule::default();
        let start = Instant::now();
        let pane = pane(2);
        schedule.start(pane, false, start);
        for delay in BACKOFF {
            assert_eq!(schedule.take_due(start + delay), HashSet::from([pane]));
            schedule.looked_up(pane, Looked::Starting);
        }
        // Each wait is longer, the last repeats.
        let mut at = start + BACKOFF[BACKOFF.len() - 1];
        for delay in LINGER
            .iter()
            .chain(std::iter::once(&LINGER[LINGER.len() - 1]))
        {
            at += *delay;
            assert_eq!(schedule.next_due(), Some(at));
            assert_eq!(schedule.take_due(at), HashSet::from([pane]));
            schedule.looked_up(pane, Looked::Starting);
        }
        // It listens now (or went back to its prompt): no more lookups.
        schedule.looked_up(pane, Looked::Settled);
        assert_eq!(schedule.next_due(), None);
    }

    #[test]
    fn a_pane_whose_program_ended_is_looked_up_once() {
        let mut schedule = Schedule::default();
        let start = Instant::now();
        let at = start + BACKOFF[0];
        // Its program ended, or it was closed: its ports go, and that is all.
        for looked in [Looked::Ended, Looked::Gone] {
            schedule.start(pane(2), true, start);
            assert_eq!(schedule.take_due(at), HashSet::from([pane(2)]));
            schedule.looked_up(pane(2), looked);
            assert_eq!(schedule.next_due(), None, "{looked:?}");
        }
        // Another program runs in it by then: that may start a server.
        schedule.start(pane(2), true, start);
        schedule.take_due(at);
        schedule.looked_up(pane(2), Looked::Settled);
        assert_eq!(schedule.next_due(), Some(start + BACKOFF[1]));
        // A restarted program whose process is not there yet is waited for.
        schedule.start(pane(2), false, start);
        schedule.take_due(at);
        schedule.looked_up(pane(2), Looked::Ended);
        assert_eq!(schedule.next_due(), Some(start + BACKOFF[1]));
    }

    /// Runs `schedule` to its end and returns each lookup's moment and panes.
    fn lookups(schedule: &mut Schedule) -> Vec<(Instant, HashSet<Pane>)> {
        let mut lookups = Vec::new();
        while let Some(at) = schedule.next_due() {
            let panes = schedule.take_due(at);
            assert!(!panes.is_empty());
            for pane in &panes {
                schedule.looked_up(*pane, Looked::Settled);
            }
            lookups.push((at, panes));
        }
        lookups
    }

    #[test]
    fn many_panes_share_their_lookups_and_none_waits_longer_for_it() {
        let start = Instant::now();
        let alone = {
            let mut schedule = Schedule::default();
            schedule.start(pane(0), false, start);
            lookups(&mut schedule).len()
        };
        // Fifty panes, something happening in one after the other, 20 ms apart.
        let events: Vec<_> = (0..50_u32)
            .map(|index| {
                (
                    pane(u128::from(index)),
                    start + index * Duration::from_millis(20),
                )
            })
            .collect();
        let mut schedule = Schedule::default();
        for (pane, at) in &events {
            schedule.start(*pane, false, *at);
        }
        let shared = lookups(&mut schedule);
        // Not 50 times as many; the first second has more, as the events come.
        assert!(shared.len() <= 3 * alone, "{} for {alone}", shared.len());
        for (pane, since) in events {
            // Between two of its own lookups a pane never waits longer than the
            // schedule has it wait there, and the last is not before its end.
            let mut last = since;
            for (at, _) in shared.iter().filter(|(_, panes)| panes.contains(&pane)) {
                let elapsed = last.duration_since(since);
                let next = BACKOFF.iter().position(|moment| elapsed < *moment).unwrap();
                let from = next
                    .checked_sub(1)
                    .map_or(Duration::ZERO, |index| BACKOFF[index]);
                assert!(
                    at.duration_since(last) <= BACKOFF[next].saturating_sub(from),
                    "{elapsed:?}"
                );
                last = *at;
            }
            assert!(last.duration_since(since) >= BACKOFF[BACKOFF.len() - 1]);
        }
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
