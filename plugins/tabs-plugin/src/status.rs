//! What each tab is doing, published on the `tabs-status` state channel.
//!
//! Pane signals (title, OSC 7 directory, bell, notifications, OSC 133 exit
//! status, output) arrive as pane-runtime events and are kept per pane. Whenever
//! something it shows may have changed, or changes by itself with time
//! ([`StatusBoard::next_look`]), the board turns them, each tab's panes and
//! running commands, and the git status of the focused pane's directory into
//! one snapshot, published only when it changed.
//!
//! A pane's directory comes from two sources. The pane runtime's listing
//! carries the directory the shell reported through bmux's shell integration
//! (or the operating system reported for its process): trusted. OSC 7 is
//! whatever any output claimed (a program, a remote shell over ssh, or a file
//! someone printed), so it is shown only while the command that was running
//! when it arrived still runs, a remote host is named as such, and git only
//! ever runs in a trusted directory.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, UNIX_EPOCH};
use switchy_thread::sync::atomic::{AtomicBool, Ordering};

use bmux_agents_plugin_api::agent_states::{AgentSnapshot, AgentState, PaneAgent};
use bmux_plugin_sdk::rt::process::{Command, Stdio};
use bmux_plugin_sdk::rt::time::timeout;
use bmux_ports_plugin_api::ports_apps::AppsSnapshot;
use bmux_tabs_plugin_api::tabs_bells::TabBells;
use bmux_tabs_plugin_api::tabs_notifications_v1::TabNotifications;
use bmux_tabs_plugin_api::tabs_status::{AgentActivity, GitStatus, TabAgent, TabApp, TabStatus};

use crate::attention::{
    AgentSignal, AttentionBook, Exit, FailedClears, Loaded, Observation, PaneMarks, Signals,
};
use switchy_thread::sync::Arc;
use switchy_time::Instant;
use switchy_uuid::Uuid;

/// How long a git status stays fresh.
const GIT_TTL: Duration = Duration::from_secs(4);
/// The least time [`StatusBoard::next_look`] waits: what is due already was
/// just looked at.
const MIN_WAIT: Duration = Duration::from_millis(50);
/// How long `git status` or `hostname` may take before it is abandoned.
const PROCESS_TIMEOUT: Duration = Duration::from_secs(2);

#[must_use]
pub fn now_ms() -> u64 {
    switchy_time::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// A directory named by OSC 7.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Location {
    /// A path on this machine.
    Local(String),
    /// A path on another machine (for example through ssh).
    Remote { host: String, path: String },
}

impl Location {
    fn display(&self) -> String {
        match self {
            Self::Local(path) => path.clone(),
            Self::Remote { host, path } => format!("{host}:{path}"),
        }
    }
}

/// Which execution an OSC 7 directory describes.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Binding {
    /// Came with the last reading. The panes were listed before it, so that none runs a
    /// command there does not say that none reported it.
    Pending,
    /// Came with an earlier reading, and was still [`Self::Pending`] at the last one.
    Overdue,
    /// The command that was running when it arrived; dropped when that ends.
    Command(String),
    /// The shell itself, which reports its directory no other way.
    Shell,
}

/// A directory a pane's output reported with OSC 7.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Reported {
    location: Location,
    binding: Binding,
}

/// Signals one pane's program sent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct PaneSignals {
    title: Option<String>,
    reported: Option<Reported>,
    output_at_ms: Option<u64>,
    attention_at_ms: Option<u64>,
    attention: Option<String>,
    last_exit: Option<(u64, u32)>,
}

/// One pane of a tab, as the pane runtime lists it.
#[derive(Debug, Clone)]
pub struct PaneInfo {
    pub id: Uuid,
    pub focused: bool,
    pub running_command: Option<String>,
    /// The directory shell integration (or the operating system) last
    /// reported for the pane's shell: trusted, unlike OSC 7.
    pub cwd: Option<String>,
}

/// One tab and its panes.
#[derive(Debug, Clone)]
pub struct TabPanes {
    pub tab_id: Uuid,
    pub panes: Vec<PaneInfo>,
}

impl TabPanes {
    /// Its focused pane, or its first.
    fn focused(&self) -> Option<&PaneInfo> {
        self.panes
            .iter()
            .find(|pane| pane.focused)
            .or_else(|| self.panes.first())
    }
}

/// What a pane's program last signalled, as the pane runtime retains it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RetainedSignals {
    pub pane_id: Uuid,
    pub title: Option<String>,
    pub working_directory: Option<String>,
    pub notifications: u64,
    pub last_notification: Option<String>,
    pub bells: u64,
    pub exit_status: Option<u32>,
    pub screen_revision: u64,
}

/// The notifications a pane sent while no coding agent ran in it: what its
/// tab counts (the agents plugin alerts for an agent's).
#[derive(Debug, Clone, Default)]
struct PaneNotices {
    count: u64,
    /// The latest one's text, and its place among all panes' notifications.
    latest: Option<String>,
    order: u64,
}

/// Something each tab counts: how much of it arrived in its panes while they were in it. A
/// tab's count never falls, and a pane that comes or goes leaves it as it is.
#[derive(Debug, Default)]
struct Tally {
    tabs: BTreeMap<Uuid, u64>,
    /// How much of each pane's own count has been added to a tab.
    counted: BTreeMap<Uuid, u64>,
}

impl Tally {
    /// Add what `pane`, now in `tab`, has beyond what was added before. Returns whether there
    /// was any.
    fn add(&mut self, tab: Uuid, pane: Uuid, count: u64) -> bool {
        let before = self.counted.insert(pane, count).unwrap_or(0);
        // A count that went back belongs to a restarted program.
        let new = count.checked_sub(before).unwrap_or(count);
        *self.tabs.entry(tab).or_default() += new;
        new > 0
    }

    fn of(&self, tab: Uuid) -> u64 {
        self.tabs.get(&tab).copied().unwrap_or(0)
    }

    fn retain_tabs(&mut self, tabs: &[TabPanes]) {
        self.tabs
            .retain(|tab, _| tabs.iter().any(|live| live.tab_id == *tab));
    }
}

/// The tab a pane was last found in, and what was seen of it there.
#[derive(Debug, Default)]
struct Placed {
    /// `None` while no listed tab has it.
    tab: Option<Uuid>,
    marks: PaneMarks,
}

#[derive(Debug, Default)]
pub struct StatusBoard {
    panes: BTreeMap<Uuid, PaneSignals>,
    /// Each pane's notifications outside an agent. Counted as they arrive, so
    /// an agent that ends leaves none of its own to look new.
    notices: BTreeMap<Uuid, PaneNotices>,
    notices_taken: u64,
    /// Each pane's retained signals as last taken.
    seen: BTreeMap<Uuid, RetainedSignals>,
    /// The panes in the last reading; `None` before the first.
    last_read: Option<BTreeSet<Uuid>>,
    /// Each pane's agent, from the agents plugin.
    agents: BTreeMap<Uuid, PaneAgent>,
    /// Each pane's apps, from the ports plugin.
    apps: BTreeMap<Uuid, Vec<TabApp>>,
    git: BTreeMap<String, (Instant, Option<GitStatus>)>,
    /// Whether a look for a repository is still under way (see [`git_status`]).
    looking: Arc<AtomicBool>,
    /// This machine's name, once known ([`hostname`]).
    local_host: Option<String>,
    published: Option<Vec<TabStatus>>,
    published_bells: Option<Vec<TabBells>>,
    published_notifications: Option<Vec<TabNotifications>>,
    bells: Tally,
    notifications: Tally,
    /// The text of the last notification each tab counted.
    last_notifications: BTreeMap<Uuid, Option<String>>,
    placed: BTreeMap<Uuid, Placed>,
    /// What deserves a look in each tab, and whether anyone has looked.
    attention: AttentionBook,
    /// The attention book changed since it was last taken to be saved.
    attention_changed: bool,
    failed_clears: FailedClears,
    /// The saved book has been read (or there was none).
    attention_loaded: bool,
    /// The saved book may be overwritten: not one in a newer format.
    attention_writable: bool,
    /// The book as last written, and when: a write happens only when the
    /// book's bytes differ, at most once per [`SAVE_INTERVAL_MS`].
    saved_bytes: Option<Vec<u8>>,
    saved_at_ms: Option<u64>,
    /// When each recorded tab was first found missing from the tab list.
    missing_since: BTreeMap<Uuid, u64>,
    /// When a tab built last changes state by itself.
    ages_at_ms: Option<u64>,
}

/// How long a tab may be missing from the tab list before what it recorded is
/// forgotten: tabs come back one by one after a restart.
const FORGET_MISSING_TAB_MS: u64 = 60_000;
/// How often the attention book is written at most: a pane ringing its bell
/// over and over changes it every refresh.
pub const SAVE_INTERVAL_MS: u64 = 5_000;
/// When to try again what failed: reading or writing the saved book.
pub const RETRY: Duration = Duration::from_secs(1);

impl StatusBoard {
    /// Record what is new in a tab, mark it seen when looked at, and decide
    /// its state. `moved` are the marks of the panes that left it for another
    /// tab; `None` when no pane left it.
    fn tab_state(
        &mut self,
        tab: &TabPanes,
        observation: &Observation,
        moved: Option<&Vec<PaneMarks>>,
        looked_at: bool,
        now_ms: u64,
    ) -> (bmux_tabs_plugin_api::tabs_status::TabState, Option<u64>) {
        // Each pane's agent counts, not only the one the tab shows: its finish
        // is to be marked in the tab it is in.
        self.ages_at_ms = tab
            .panes
            .iter()
            .filter_map(|pane| self.agents.get(&pane.id))
            .filter_map(|agent| agent_signal(agent).finishes_at_ms(now_ms))
            .chain(self.ages_at_ms)
            .chain(observation.ages_at_ms(now_ms))
            .min();
        let id = tab.tab_id;
        let known = tab
            .panes
            .iter()
            .filter_map(|pane| self.placed.get(&pane.id));
        if moved.is_some() || known.clone().any(|placed| placed.tab != Some(id)) {
            let marks = known.map(|placed| placed.marks).collect::<Vec<_>>();
            let moved = moved.map_or(&[][..], Vec::as_slice);
            let attention = &mut self.attention;
            self.attention_changed |=
                attention.panes_changed(id, observation, &marks, moved, now_ms);
        }
        self.attention_changed |= self.attention.observe(id, observation, looked_at, now_ms);
        for pane in &tab.panes {
            let signals = self.pane_signals(pane.id, now_ms);
            let placed = self.placed.entry(pane.id).or_default();
            placed.tab = Some(id);
            placed.marks.observe(signals, looked_at);
        }
        self.attention
            .state(id, observation, self.failed_clears, now_ms)
    }

    /// When `pane` last had each kind of event.
    fn pane_signals(&self, pane: Uuid, now_ms: u64) -> Signals {
        let signals = self.panes.get(&pane);
        [
            self.agents
                .get(&pane)
                .and_then(|agent| agent_signal(agent).finish(now_ms)),
            signals.and_then(|signals| signals.attention_at_ms),
            signals
                .and_then(|signals| signals.last_exit)
                .filter(|(_, status)| *status != 0)
                .map(|(at, _)| at),
        ]
    }

    /// The tabs a pane left since the last look, each with the marks of the
    /// panes that are elsewhere now: those of closed ones are not among them.
    fn left_tabs(
        &mut self,
        tabs: &[TabPanes],
        live: &BTreeSet<Uuid>,
    ) -> BTreeMap<Uuid, Vec<PaneMarks>> {
        let now_in = tabs
            .iter()
            .flat_map(|tab| tab.panes.iter().map(|pane| (pane.id, tab.tab_id)))
            .collect::<BTreeMap<_, _>>();
        let mut left = BTreeMap::<_, Vec<_>>::new();
        for (pane, placed) in &mut self.placed {
            if let Some(tab) = placed.tab.take_if(|tab| now_in.get(pane) != Some(tab)) {
                let moved = left.entry(tab).or_default();
                if live.contains(pane) {
                    moved.push(placed.marks);
                }
            }
        }
        left
    }

    /// Forget what tabs recorded once they have been missing from the tab
    /// list for [`FORGET_MISSING_TAB_MS`].
    fn forget_missing_tabs(&mut self, tabs: &[TabPanes], now_ms: u64) {
        let live = |tab: &Uuid| tabs.iter().any(|live| live.tab_id == *tab);
        let missing_since = &mut self.missing_since;
        missing_since.retain(|tab, _| !live(tab));
        for tab in self.attention.tabs.keys().filter(|tab| !live(tab)) {
            missing_since.entry(*tab).or_insert(now_ms);
        }
        if self.attention.retain(|tab| {
            missing_since
                .get(tab)
                .is_none_or(|since| now_ms.saturating_sub(*since) < FORGET_MISSING_TAB_MS)
        }) {
            self.attention_changed = true;
            let recorded = &self.attention.tabs;
            missing_since.retain(|tab, _| recorded.contains_key(tab));
        }
    }

    /// Whether the saved attention book still needs reading.
    #[must_use]
    pub const fn attention_unloaded(&self) -> bool {
        !self.attention_loaded
    }

    /// End failed states by `failed_clears` (the plugin's setting).
    pub const fn set_failed_clears(&mut self, failed_clears: FailedClears) {
        self.failed_clears = failed_clears;
    }

    /// Start from what was saved. A book in a newer format is left alone; a
    /// damaged one is replaced by a fresh one.
    pub fn load_attention(&mut self, saved: Loaded) {
        self.attention_loaded = true;
        match saved {
            Loaded::Book(mut book) => {
                book.mark_restored();
                self.attention = book;
                self.attention_writable = true;
            }
            Loaded::Nothing | Loaded::Corrupt(_) => {
                self.attention_writable = true;
                // Replace a damaged save even before anything changes.
                self.attention_changed = true;
            }
            Loaded::Unsupported => self.attention_writable = false,
        }
    }

    /// The attention book's bytes to write at `now_ms`: when they differ
    /// from what was last written, the book may be written, and the last
    /// write was [`SAVE_INTERVAL_MS`] ago or more, or `flush` asks for it
    /// now. Report the outcome with [`StatusBoard::attention_written`].
    pub fn attention_to_save(&mut self, now_ms: u64, flush: bool) -> Option<Vec<u8>> {
        if !self.attention_changed || !self.attention_writable {
            return None;
        }
        if !flush
            && self
                .saved_at_ms
                .is_some_and(|at| now_ms.saturating_sub(at) < SAVE_INTERVAL_MS)
        {
            return None;
        }
        self.attention_changed = false;
        let bytes = match self.attention.to_bytes() {
            Ok(bytes) => bytes,
            Err(error) => {
                switchy_log::warn!(%error, "tabs attention not encoded");
                return None;
            }
        };
        if self.saved_bytes.as_deref() == Some(bytes.as_slice()) {
            return None;
        }
        self.saved_at_ms = Some(now_ms);
        Some(bytes)
    }

    /// Record whether `bytes`, from [`StatusBoard::attention_to_save`], were
    /// written; a failed write is retried.
    pub fn attention_written(&mut self, bytes: Vec<u8>, written: bool) {
        if written {
            self.saved_bytes = Some(bytes);
        } else {
            self.attention_changed = true;
        }
    }

    /// Take the agents plugin's latest snapshot.
    pub fn set_agents(&mut self, snapshot: &AgentSnapshot) {
        self.agents = snapshot
            .panes
            .iter()
            .map(|agent| (agent.pane_id, agent.clone()))
            .collect();
    }

    /// Take the ports plugin's latest apps.
    pub fn set_apps(&mut self, snapshot: &AppsSnapshot) {
        self.apps.clear();
        for app in &snapshot.apps {
            self.apps.entry(app.pane_id).or_default().push(TabApp {
                name: app.name.clone(),
                url: app.url.clone(),
            });
        }
    }

    /// The apps in the tab's panes, by name.
    fn tab_apps(&self, tab: &TabPanes) -> Vec<TabApp> {
        let mut apps: Vec<TabApp> = tab
            .panes
            .iter()
            .filter_map(|pane| self.apps.get(&pane.id))
            .flatten()
            .cloned()
            .collect();
        apps.sort_by(|a, b| a.name.cmp(&b.name));
        apps.dedup_by(|a, b| a.name == b.name);
        apps
    }

    /// The tab's most pressing agent: blocked, then working, then the
    /// focused pane's, then any.
    fn tab_agent(&self, tab: &TabPanes) -> Option<TabAgent> {
        let urgency = |state: AgentState| match state {
            AgentState::Blocked => 2,
            AgentState::Working => 1,
            AgentState::Idle => 0,
        };
        tab.panes
            .iter()
            .filter_map(|pane| Some((pane, self.agents.get(&pane.id)?)))
            .max_by_key(|(pane, agent)| (urgency(agent.state), pane.focused))
            .map(|(_, agent)| TabAgent {
                name: agent.agent.clone(),
                activity: activity(agent.state),
                message: agent.message.clone(),
                changed_at_ms: agent.changed_at_ms,
                finished_at_ms: agent.finished_at_ms,
                background_shell_count: agent.background_shell_count,
                background_shell_since_ms: agent.background_shell_since_ms,
            })
    }

    /// The tab's latest exit, judged by its own pane: a command running in
    /// another pane does not end a failure.
    fn latest_exit(&self, tab: &TabPanes) -> Option<Exit> {
        tab.panes
            .iter()
            .filter_map(|pane| {
                let (at_ms, status) = self.panes.get(&pane.id)?.last_exit?;
                Some(Exit {
                    at_ms,
                    status,
                    rerun: pane.running_command.is_some(),
                })
            })
            .max_by_key(|exit| exit.at_ms)
    }

    fn shell_command(&self, tab: &TabPanes) -> Option<String> {
        let mut first = None;
        for pane in &tab.panes {
            if let Some(command) = pane.running_command.as_deref()
                && !command.trim().is_empty()
                && !self.agents.contains_key(&pane.id)
            {
                if pane.focused {
                    return Some(command.to_owned());
                }
                first.get_or_insert(command);
            }
        }
        first.map(str::to_owned)
    }

    /// Take every pane's retained signals at `now_ms`. What changed since the
    /// board last looked is new: a reported directory, a notification or
    /// bell (attention), a finished command's status, or the screen's
    /// content changing (output). Reading state rather than events, nothing
    /// is missed when events are.
    ///
    /// What the first reading finds is history. A pane first seen in a later
    /// one started since, so all it has sent is new. A failed read must not
    /// come here as an empty one: it would be the first.
    pub fn apply_signals(&mut self, panes: &[RetainedSignals], now_ms: u64) {
        let read = panes.iter().map(|pane| pane.pane_id).collect();
        let first_reading = self.last_read.replace(read).is_none();
        for retained in panes {
            let seen = self.seen.insert(retained.pane_id, retained.clone());
            // Counters that went back belong to a restarted program.
            let seen = seen.filter(|seen| {
                seen.notifications <= retained.notifications && seen.bells <= retained.bells
            });
            let sent = retained
                .notifications
                .saturating_sub(seen.as_ref().map_or(0, |seen| seen.notifications));
            if sent > 0 && !self.agents.contains_key(&retained.pane_id) {
                self.notices_taken += 1;
                let notices = self.notices.entry(retained.pane_id).or_default();
                notices.count += sent;
                notices.latest.clone_from(&retained.last_notification);
                notices.order = self.notices_taken;
            }
            let signals = self.panes.entry(retained.pane_id).or_default();
            if let Some(reported) = &mut signals.reported
                && reported.binding == Binding::Pending
            {
                reported.binding = Binding::Overdue;
            }
            signals.title = retained
                .title
                .clone()
                .filter(|title| !title.trim().is_empty());
            if retained.working_directory.is_some()
                && seen
                    .as_ref()
                    .is_none_or(|seen| seen.working_directory != retained.working_directory)
            {
                signals.reported = retained
                    .working_directory
                    .as_deref()
                    .and_then(|location| parse_location(location, self.local_host.as_deref()))
                    .map(|location| Reported {
                        location,
                        binding: Binding::Pending,
                    });
            }
            let counted = seen
                .as_ref()
                .map(|seen| (seen.notifications, seen.bells))
                .or_else(|| (!first_reading).then_some((0, 0)));
            if let Some((notifications, bells)) = counted {
                if retained.notifications > notifications {
                    signals.attention_at_ms = Some(now_ms);
                    signals.attention.clone_from(&retained.last_notification);
                } else if retained.bells > bells {
                    signals.attention_at_ms = Some(now_ms);
                }
            }
            if seen
                .as_ref()
                .is_some_and(|seen| seen.screen_revision != retained.screen_revision)
            {
                signals.output_at_ms = Some(now_ms);
            }
            if seen
                .as_ref()
                .is_none_or(|seen| seen.exit_status != retained.exit_status)
            {
                signals.last_exit = retained.exit_status.map(|status| (now_ms, status));
            }
        }
    }

    /// Build every tab's status at `now_ms`, with its state: tabs in
    /// `looked_at` are shown by a client whose terminal has focus. A pane's
    /// directory is what the running command reported with OSC 7, else what
    /// its shell reported; its git status is the last recorded.
    pub fn build(
        &mut self,
        tabs: &[TabPanes],
        looked_at: &BTreeSet<Uuid>,
        now_ms: u64,
    ) -> Vec<TabStatus> {
        // The tabs were listed before the signals were read: a pane started in
        // between is only in the reading, and what it sent is not forgotten.
        let live = tabs
            .iter()
            .flat_map(|tab| tab.panes.iter().map(|pane| pane.id))
            .chain(self.last_read.iter().flatten().copied())
            .collect::<BTreeSet<_>>();
        self.panes.retain(|pane, _| live.contains(pane));
        self.seen.retain(|pane, _| live.contains(pane));
        self.notices.retain(|pane, _| live.contains(pane));
        for tally in [&mut self.bells, &mut self.notifications] {
            tally.counted.retain(|pane, _| live.contains(pane));
        }
        let left = self.left_tabs(tabs, &live);
        self.placed.retain(|pane, _| live.contains(pane));
        self.forget_missing_tabs(tabs, now_ms);
        self.settle(tabs);
        self.ages_at_ms = None;
        tabs.iter()
            .map(|tab| {
                let focused = tab.focused();
                let signals = focused.and_then(|pane| self.panes.get(&pane.id)).cloned();
                let (cwd, git_directory) = self.directories(focused);
                let git = git_directory
                    .and_then(|directory| self.git.get(&directory))
                    .and_then(|(_, status)| status.clone());
                let tab_signals = tab
                    .panes
                    .iter()
                    .filter_map(|pane| self.panes.get(&pane.id))
                    .collect::<Vec<_>>();
                let attention = tab_signals
                    .iter()
                    .filter_map(|signals| {
                        signals
                            .attention_at_ms
                            .map(|at| (at, signals.attention.clone()))
                    })
                    .max_by_key(|(at, _)| *at);
                let agent = self.tab_agent(tab);
                let last_exit = self.latest_exit(tab);
                let output_at_ms = tab_signals
                    .iter()
                    .filter_map(|signals| signals.output_at_ms)
                    .max();
                let running_command = focused.and_then(|pane| pane.running_command.clone());
                let (state, state_since_ms) = self.tab_state(
                    tab,
                    &Observation {
                        agent: agent.as_ref().map(|agent| AgentSignal {
                            activity: agent.activity,
                            changed_at_ms: agent.changed_at_ms,
                            finished_at_ms: agent.finished_at_ms,
                        }),
                        running: running_command.is_some(),
                        output_at_ms,
                        attention_at_ms: attention.as_ref().map(|(at, _)| *at),
                        last_exit,
                    },
                    left.get(&tab.tab_id),
                    looked_at.contains(&tab.tab_id),
                    now_ms,
                );
                TabStatus {
                    tab_id: tab.tab_id,
                    panes: u32::try_from(tab.panes.len()).unwrap_or(u32::MAX),
                    running_command,
                    shell_command: self.shell_command(tab),
                    apps: self.tab_apps(tab),
                    cwd,
                    title: signals.and_then(|signals| signals.title),
                    git,
                    last_exit: last_exit.map(|exit| exit.status),
                    output_at_ms,
                    attention_at_ms: attention.as_ref().map(|(at, _)| *at),
                    attention: attention.and_then(|(_, text)| text),
                    agent,
                    state,
                    state_since_ms,
                }
            })
            .collect()
    }

    /// Each tab's bells: those its panes rang while they were in it. `None`
    /// when they are what was last published; records them otherwise.
    pub fn changed_bells(&mut self, tabs: &[TabPanes]) -> Option<Vec<TabBells>> {
        for tab in tabs {
            for pane in &tab.panes {
                if let Some(signals) = self.seen.get(&pane.id) {
                    self.bells.add(tab.tab_id, pane.id, signals.bells);
                }
            }
        }
        self.bells.retain_tabs(tabs);
        let bells = tabs
            .iter()
            .map(|tab| TabBells {
                tab_id: tab.tab_id,
                bells: self.bells.of(tab.tab_id),
            })
            .collect::<Vec<_>>();
        if self.published_bells.as_ref() == Some(&bells) {
            return None;
        }
        self.published_bells = Some(bells.clone());
        Some(bells)
    }

    /// Each tab's notifications sent outside an agent, counted as its bells
    /// are, with the newest one's text. `None` when they are what was last
    /// published; records them otherwise.
    pub fn changed_notifications(&mut self, tabs: &[TabPanes]) -> Option<Vec<TabNotifications>> {
        for tab in tabs {
            let mut newest: Option<&PaneNotices> = None;
            for pane in &tab.panes {
                if let Some(notices) = self.notices.get(&pane.id)
                    && self.notifications.add(tab.tab_id, pane.id, notices.count)
                    && newest.is_none_or(|newest| newest.order < notices.order)
                {
                    newest = Some(notices);
                }
            }
            if let Some(newest) = newest {
                self.last_notifications
                    .insert(tab.tab_id, newest.latest.clone());
            }
        }
        self.notifications.retain_tabs(tabs);
        self.last_notifications
            .retain(|tab, _| self.notifications.tabs.contains_key(tab));
        let notifications = tabs
            .iter()
            .map(|tab| TabNotifications {
                tab_id: tab.tab_id,
                notifications: self.notifications.of(tab.tab_id),
                last_notification: self.last_notifications.get(&tab.tab_id).cloned().flatten(),
            })
            .collect::<Vec<_>>();
        if self.published_notifications.as_ref() == Some(&notifications) {
            return None;
        }
        self.published_notifications = Some(notifications.clone());
        Some(notifications)
    }

    /// Whether `tabs` differs from what was last published; records it when so.
    pub fn changed(&mut self, tabs: &[TabStatus]) -> bool {
        if self.published.as_deref() == Some(tabs) {
            return false;
        }
        self.published = Some(tabs.to_vec());
        true
    }

    fn settle(&mut self, tabs: &[TabPanes]) {
        for pane in tabs.iter().flat_map(|tab| &tab.panes) {
            if let Some(signals) = self.panes.get_mut(&pane.id) {
                settle(signals, pane);
            }
        }
    }

    /// The directory `focused` shows, and the one git may be asked about.
    fn directories(&self, focused: Option<&PaneInfo>) -> (Option<String>, Option<String>) {
        let reported = focused
            .and_then(|pane| self.panes.get(&pane.id))
            .and_then(|signals| signals.reported.as_ref())
            .filter(|reported| !matches!(reported.binding, Binding::Pending | Binding::Overdue));
        let trusted = focused.and_then(|pane| pane.cwd.clone());
        match reported.map(|reported| &reported.location) {
            Some(Location::Local(path)) => (
                Some(path.clone()),
                trusted.filter(|trusted| trusted == path),
            ),
            Some(remote @ Location::Remote { .. }) => (Some(remote.display()), None),
            None => (trusted.clone(), trusted),
        }
    }

    /// How long after `now_ms` the board must be built again although nothing
    /// signals a change: when a tab's state changes with time, a changed
    /// attention book may be written, a missing tab is forgotten or, while
    /// somebody is `attended` to see it, the git status of a directory `tabs`
    /// shows is no longer fresh. `None` when only a signal can change it.
    #[must_use]
    pub fn next_look(&self, tabs: &[TabPanes], attended: bool, now_ms: u64) -> Option<Duration> {
        let retry = self.attention_unloaded().then_some(RETRY);
        let save = (self.attention_changed && self.attention_writable).then(|| {
            self.saved_at_ms.map_or(RETRY, |at| {
                Duration::from_millis((at + SAVE_INTERVAL_MS).saturating_sub(now_ms)).max(MIN_WAIT)
            })
        });
        let forget = self.missing_since.values().min();
        let aging = [
            self.ages_at_ms,
            forget.map(|since| since + FORGET_MISSING_TAB_MS),
        ]
        .into_iter()
        .flatten()
        .min()
        .map(|at| Duration::from_millis(at.saturating_sub(now_ms)).max(MIN_WAIT));
        let git = tabs
            .iter()
            .filter(|_| attended)
            .filter_map(|tab| self.directories(tab.focused()).1)
            .map(|directory| {
                self.git.get(&directory).map_or(MIN_WAIT, |(at, _)| {
                    GIT_TTL.saturating_sub(at.elapsed()).max(MIN_WAIT)
                })
            })
            .min();
        [retry, save, aging, git].into_iter().flatten().min()
    }

    /// The directories [`Self::build`] shows the git status of whose status is not known or
    /// no longer fresh: ask [`git_status`] with the board unlocked, and [`Self::record_git`].
    pub fn stale_git(&mut self, tabs: &[TabPanes]) -> Vec<String> {
        self.settle(tabs);
        let mut stale = Vec::new();
        for tab in tabs {
            let (_, Some(directory)) = self.directories(tab.focused()) else {
                continue;
            };
            let fresh = self
                .git
                .get(&directory)
                .is_some_and(|(at, _)| at.elapsed() < GIT_TTL);
            if !fresh && !stale.contains(&directory) {
                stale.push(directory);
            }
        }
        stale
    }

    /// Whether a look for a repository is still under way, for [`git_status`].
    #[must_use]
    pub fn looking(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.looking)
    }

    /// Record the git status `directory` has now.
    pub fn record_git(&mut self, directory: String, status: Option<GitStatus>) {
        self.git.insert(directory, (Instant::now(), status));
    }

    /// Record this machine's name.
    pub fn set_local_host(&mut self, name: Option<String>) {
        self.local_host = name;
    }

    #[cfg(test)]
    fn git_cache_len(&self) -> usize {
        self.git.len()
    }
}

const fn activity(state: AgentState) -> AgentActivity {
    match state {
        AgentState::Idle => AgentActivity::Idle,
        AgentState::Working => AgentActivity::Working,
        AgentState::Blocked => AgentActivity::Blocked,
    }
}

const fn agent_signal(agent: &PaneAgent) -> AgentSignal {
    AgentSignal {
        activity: activity(agent.state),
        changed_at_ms: agent.changed_at_ms,
        finished_at_ms: agent.finished_at_ms,
    }
}

/// Keep an OSC 7 directory only while it still describes the pane: bound to
/// the command running when the board first sees it, dropped when that
/// command ends (the shell's own report is authoritative again), and kept for
/// a shell with no other way to report its directory. Without a command it
/// waits for a listing made after it came, which may have one.
fn settle(signals: &mut PaneSignals, pane: &PaneInfo) {
    let Some(reported) = signals.reported.as_mut() else {
        return;
    };
    let keep = match (&reported.binding, &pane.running_command) {
        (Binding::Pending | Binding::Overdue, Some(command)) => {
            reported.binding = Binding::Command(command.clone());
            true
        }
        (Binding::Pending | Binding::Overdue, None) if pane.cwd.is_none() => {
            reported.binding = Binding::Shell;
            true
        }
        (Binding::Pending, None) => true,
        (Binding::Command(bound), Some(command)) => bound == command,
        (Binding::Shell, _) => pane.cwd.is_none(),
        (Binding::Overdue | Binding::Command(_), None) => false,
    };
    if !keep {
        signals.reported = None;
    }
}

/// The directory an OSC 7 location names: `file://host/path` (percent
/// decoded), kitty's `kitty-shell-cwd://host/path` (verbatim) or a bare
/// absolute path. A host other than this machine (`local_host`, compared by
/// its first label, case-insensitively) makes it remote.
#[must_use]
pub fn parse_location(location: &str, local_host: Option<&str>) -> Option<Location> {
    let (host, path) = if let Some(rest) = location.strip_prefix("file://") {
        let (host, path) = split_authority(rest)?;
        (host, percent_decode(path)?)
    } else if let Some(rest) = location.strip_prefix("kitty-shell-cwd://") {
        let (host, path) = split_authority(rest)?;
        (host, path.to_string())
    } else {
        ("", location.to_string())
    };
    if !path.starts_with('/') || path.chars().any(char::is_control) {
        return None;
    }
    if is_local_host(host, local_host) {
        Some(Location::Local(path))
    } else {
        Some(Location::Remote {
            host: host.to_string(),
            path,
        })
    }
}

fn split_authority(rest: &str) -> Option<(&str, &str)> {
    let slash = rest.find('/')?;
    Some((&rest[..slash], &rest[slash..]))
}

fn percent_decode(path: &str) -> Option<String> {
    let bytes = path.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let escape = bytes
            .get(index + 1..index + 3)
            .filter(|hex| bytes[index] == b'%' && hex.iter().all(u8::is_ascii_hexdigit));
        if let Some(hex) = escape {
            let hex = std::str::from_utf8(hex).ok()?;
            decoded.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

fn is_local_host(host: &str, local_host: Option<&str>) -> bool {
    let short = |name: &str| {
        name.split('.')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase()
    };
    match host {
        "" | "localhost" | "127.0.0.1" | "::1" | "[::1]" => true,
        // Without a known name, a host cannot be told apart; git is gated on
        // the trusted directory regardless.
        host => local_host.is_none_or(|local| short(local) == short(host)),
    }
}

/// This machine's name.
pub async fn hostname() -> Option<String> {
    let name = output_of(&mut Command::new("hostname")).await?;
    let name = name.trim();
    (!name.is_empty()).then(|| name.to_string())
}

/// [`git_status`] of each of `directories`, one after the other.
pub async fn git_statuses(
    directories: Vec<String>,
    looking: &Arc<AtomicBool>,
) -> Vec<(String, Option<GitStatus>)> {
    let mut probed = Vec::with_capacity(directories.len());
    for directory in directories {
        let status = git_status(&directory, Arc::clone(looking)).await;
        probed.push((directory, status));
    }
    probed
}

/// The git status of `directory`, or `None` outside a repository, when git is
/// unavailable, or when it takes longer than [`PROCESS_TIMEOUT`]. `looking`
/// tells that an earlier look for a repository is still under way.
async fn git_status(directory: &str, looking: Arc<AtomicBool>) -> Option<GitStatus> {
    // Git takes a relative one from the server's own directory.
    if !switchy_fs::is_absolute(directory) {
        return None;
    }
    // Most directories are in no repository, and git, a process every
    // `GIT_TTL`, is a lot to learn that with. A file system that does not
    // answer keeps one look waiting at most.
    if !looking.swap(true, Ordering::AcqRel) {
        let looked_in = directory.to_owned();
        let look = bmux_plugin_sdk::rt::spawn_blocking(move || {
            let found = may_be_in_repository(&looked_in);
            looking.store(false, Ordering::Release);
            found
        });
        if !timeout(PROCESS_TIMEOUT, look).await.ok()?.unwrap_or(true) {
            return None;
        }
    }
    // Repository configuration can name commands git runs during `status`
    // (`core.fsmonitor`); the board's polling must never start one.
    let mut git = Command::new("git");
    git.args([
        "-c",
        "core.fsmonitor=false",
        "-C",
        directory,
        "status",
        "--porcelain=v2",
        "--branch",
        "--untracked-files=normal",
    ])
    .env("GIT_OPTIONAL_LOCKS", "0")
    .env("GIT_TERMINAL_PROMPT", "0");
    parse_porcelain(&output_of(&mut git).await?)
}

/// Whether git may find a repository from `directory`: it, or a directory
/// above it, has a `.git`, or that cannot be told.
fn may_be_in_repository(directory: &str) -> bool {
    use switchy_fs::sync::{canonicalize, symlink_metadata};
    // These name a repository wherever it is.
    if ["GIT_DIR", "GIT_WORK_TREE"]
        .iter()
        .any(|name| switchy_env::var_os(name).is_some())
    {
        return true;
    }
    // Git looks above where the directory really is.
    let Ok(directory) = canonicalize(directory) else {
        return true;
    };
    directory.ancestors().any(|above| {
        !matches!(
            symlink_metadata(above.join(".git")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound
        )
    })
}

/// What `command` prints, when it succeeds within [`PROCESS_TIMEOUT`]; one that takes
/// longer is killed.
async fn output_of(command: &mut Command) -> Option<String> {
    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let output = timeout(PROCESS_TIMEOUT, child.wait_with_output())
        .await
        .ok()?
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8(output.stdout).ok())?
}

/// Parse `git status --porcelain=v2 --branch`.
#[must_use]
pub fn parse_porcelain(output: &str) -> Option<GitStatus> {
    let mut branch = None;
    let mut status = GitStatus {
        branch: String::new(),
        dirty: false,
        ahead: 0,
        behind: 0,
    };
    let mut oid = None;
    for line in output.lines() {
        if let Some(head) = line.strip_prefix("# branch.head ") {
            branch = Some(head.to_string());
        } else if let Some(commit) = line.strip_prefix("# branch.oid ") {
            oid = Some(commit.chars().take(7).collect::<String>());
        } else if let Some(counts) = line.strip_prefix("# branch.ab ") {
            for count in counts.split_whitespace() {
                if let Some(ahead) = count.strip_prefix('+') {
                    status.ahead = ahead.parse().unwrap_or(0);
                } else if let Some(behind) = count.strip_prefix('-') {
                    status.behind = behind.parse().unwrap_or(0);
                }
            }
        } else if !line.starts_with('#') && !line.is_empty() {
            status.dirty = true;
        }
    }
    status.branch = match branch? {
        detached if detached == "(detached)" => oid.unwrap_or(detached),
        branch => branch,
    };
    Some(status)
}

#[cfg(test)]
mod tests {
    use super::*;

    impl StatusBoard {
        /// Build the statuses as the observer does, `git` answering for the directories asked
        /// about.
        fn build_with(
            &mut self,
            tabs: &[TabPanes],
            looked_at: &BTreeSet<Uuid>,
            now_ms: u64,
            git: &mut dyn FnMut(&str) -> Option<GitStatus>,
        ) -> Vec<TabStatus> {
            for directory in self.stale_git(tabs) {
                let status = git(&directory);
                self.record_git(directory, status);
            }
            self.build(tabs, looked_at, now_ms)
        }
    }

    use bmux_tabs_plugin_api::tabs_status::TabState;

    fn tab(tab: u128, panes: &[(u128, bool, Option<&str>)]) -> TabPanes {
        TabPanes {
            tab_id: Uuid::from_u128(tab),
            panes: panes
                .iter()
                .map(|(id, focused, command)| PaneInfo {
                    id: Uuid::from_u128(*id),
                    focused: *focused,
                    running_command: command.map(str::to_string),
                    cwd: match id {
                        11 => Some("/repo".to_string()),
                        13 => Some("/elsewhere".to_string()),
                        _ => None,
                    },
                })
                .collect(),
        }
    }

    /// The board is looked at again by itself only when time alone changes
    /// what it shows, exactly then.
    #[test]
    fn only_what_time_changes_is_looked_at_again_unasked() {
        let mut board = StatusBoard::default();
        board.load_attention(Loaded::Nothing);
        let bytes = board.attention_to_save(0, false).unwrap();
        board.attention_written(bytes, true);
        let tabs = [tab(1, &[(11, true, None)])];
        board.apply_signals(
            &[RetainedSignals {
                pane_id: Uuid::from_u128(11),
                ..RetainedSignals::default()
            }],
            0,
        );
        board.build_with(&tabs, &BTreeSet::new(), 10_000, &mut |_| None);
        assert_eq!(board.next_look(&tabs, false, 10_000), None, "nobody looks");
        // Attached clients see the directory's git status no older than its TTL.
        let git = board.next_look(&tabs, true, 10_000).unwrap();
        assert!(git <= GIT_TTL && git > GIT_TTL / 2, "{git:?}");

        // Output of a running command counts as work until it is old.
        let running = [tab(1, &[(12, true, Some("make"))])];
        for screen_revision in [1, 2] {
            board.apply_signals(
                &[RetainedSignals {
                    pane_id: Uuid::from_u128(12),
                    screen_revision,
                    ..RetainedSignals::default()
                }],
                20_000,
            );
        }
        let state = |board: &mut StatusBoard, now_ms| {
            board.build_with(&running, &BTreeSet::new(), now_ms, &mut |_| None)[0].state
        };
        assert_eq!(state(&mut board, 20_100), TabState::Working);
        let ages = board.next_look(&running, false, 20_100).unwrap();
        assert_eq!(ages, Duration::from_millis(2_900));
        assert_eq!(state(&mut board, 22_999), TabState::Working);
        assert_eq!(state(&mut board, 20_100 + 2_900), TabState::Idle);
        assert_eq!(board.next_look(&running, false, 23_000), None);

        // A changed attention book is written once its interval allows.
        board.attention_changed = true;
        board.saved_at_ms = Some(23_000);
        assert_eq!(
            board.next_look(&running, false, 24_000),
            Some(Duration::from_millis(SAVE_INTERVAL_MS - 1_000))
        );
        // A book not read yet is asked for again.
        assert_eq!(StatusBoard::default().next_look(&[], false, 0), Some(RETRY));
    }

    /// An agent that stopped working has finished once it stays idle, without
    /// another signal.
    #[test]
    fn a_finish_settles_at_its_time() {
        let idle = Observation {
            agent: Some(AgentSignal {
                activity: AgentActivity::Idle,
                changed_at_ms: 5_000,
                finished_at_ms: Some(5_000),
            }),
            ..Observation::default()
        };
        assert_eq!(idle.ages_at_ms(5_100), Some(6_500));
        assert_eq!(idle.ages_at_ms(6_500), None);
    }

    /// Also of an agent whose tab shows another one: it goes along when its
    /// pane moves.
    #[test]
    fn a_finish_the_tab_does_not_show_settles_at_its_time_too() {
        let agent = |pane, state, finished_at_ms| PaneAgent {
            session_id: Uuid::from_u128(9),
            pane_id: Uuid::from_u128(pane),
            agent: "claude".into(),
            state,
            source: bmux_agents_plugin_api::agent_states::AgentSource::Report,
            rule: None,
            message: None,
            changed_at_ms: 5_000,
            finished_at_ms,
            background_shell_count: None,
            background_shell_since_ms: None,
        };
        let tabs = [tab(1, &[(21, true, None), (22, false, None)])];
        let mut board = StatusBoard::default();
        board.load_attention(Loaded::Nothing);
        board.set_agents(&AgentSnapshot {
            panes: vec![
                agent(21, AgentState::Blocked, None),
                agent(22, AgentState::Idle, Some(5_000)),
            ],
            revision: 1,
        });
        states(&mut board, &tabs, 5_100);
        assert_eq!(board.ages_at_ms, Some(6_500));
        states(&mut board, &tabs, 6_500);
        assert_eq!(board.ages_at_ms, None);
    }

    /// Each tab's bells are its panes' retained counts summed, published
    /// only when they change.
    #[test]
    fn tabs_count_their_panes_bells() {
        let mut board = StatusBoard::default();
        let tabs = [
            tab(1, &[(11, true, None), (12, false, None)]),
            tab(2, &[(13, true, None)]),
        ];
        let bells = |pane: u128, bells: u64| RetainedSignals {
            pane_id: Uuid::from_u128(pane),
            bells,
            ..RetainedSignals::default()
        };
        board.apply_signals(&[bells(11, 2), bells(12, 3), bells(13, 0)], 0);
        let counts = |published: Option<Vec<TabBells>>| {
            published.map(|tabs| tabs.iter().map(|tab| tab.bells).collect::<Vec<_>>())
        };
        assert_eq!(counts(board.changed_bells(&tabs)), Some(vec![5, 0]));
        assert_eq!(counts(board.changed_bells(&tabs)), None);
        board.apply_signals(&[bells(11, 2), bells(12, 3), bells(13, 1)], 1);
        assert_eq!(counts(board.changed_bells(&tabs)), Some(vec![5, 1]));
    }

    fn rang(pane: u128, bells: u64) -> RetainedSignals {
        RetainedSignals {
            pane_id: Uuid::from_u128(pane),
            bells,
            ..RetainedSignals::default()
        }
    }

    /// The tabs' states with only tab 1 looked at.
    fn states(board: &mut StatusBoard, tabs: &[TabPanes], now_ms: u64) -> Vec<TabState> {
        board
            .build_with(
                tabs,
                &BTreeSet::from([Uuid::from_u128(1)]),
                now_ms,
                &mut |_| None,
            )
            .iter()
            .map(|status| status.state)
            .collect()
    }

    /// When a pane of `tab` last asked for attention, and its text.
    fn attention(board: &mut StatusBoard, tab: &TabPanes) -> (Option<u64>, Option<String>) {
        let tabs = std::slice::from_ref(tab);
        let status = board
            .build_with(tabs, &BTreeSet::new(), 3, &mut |_| None)
            .remove(0);
        (status.attention_at_ms, status.attention)
    }

    /// A pane may ring, or send a notification, before the board first sees it.
    #[test]
    fn a_new_panes_first_bell_needs_input() {
        let first = tab(1, &[(21, true, None)]);
        let tabs = [
            first.clone(),
            tab(2, &[(22, true, None)]),
            tab(3, &[(23, true, None)]),
        ];
        let mut board = StatusBoard::default();
        board.apply_signals(&[rang(21, 0)], 1);
        assert_eq!(states(&mut board, &[first], 1), [TabState::Idle]);
        let notified = RetainedSignals {
            notifications: 1,
            last_notification: Some("done".into()),
            ..rang(23, 0)
        };
        for now_ms in [2, 3] {
            board.apply_signals(&[rang(21, 0), rang(22, 1), notified.clone()], now_ms);
            assert_eq!(
                states(&mut board, &tabs, now_ms),
                [TabState::Idle, TabState::NeedsInput, TabState::NeedsInput]
            );
        }
        assert_eq!(
            attention(&mut board, &tabs[2]),
            (Some(2), Some("done".into()))
        );
    }

    /// A reading may hold a pane that started after the tabs were listed.
    #[test]
    fn a_pane_missing_from_an_older_tab_list_is_not_forgotten() {
        let first = tab(1, &[(21, true, None)]);
        let tabs = [first.clone(), tab(2, &[(22, true, None)])];
        let mut board = StatusBoard::default();
        board.apply_signals(&[rang(21, 0), rang(22, 0)], 1);
        assert_eq!(
            states(&mut board, std::slice::from_ref(&first), 1),
            [TabState::Idle]
        );
        board.apply_signals(&[rang(21, 0), rang(22, 1)], 2);
        assert_eq!(states(&mut board, &[first], 2), [TabState::Idle]);
        // Nothing new since: it is flagged for when it rang.
        board.apply_signals(&[rang(21, 0), rang(22, 1)], 3);
        assert_eq!(
            states(&mut board, &tabs, 3),
            [TabState::Idle, TabState::NeedsInput]
        );
        assert_eq!(attention(&mut board, &tabs[1]), (Some(2), None));
    }

    /// What the first reading finds is history, also for a pane whose tab was
    /// not listed yet; what a pane sends later is not.
    #[test]
    fn only_bells_of_the_first_reading_are_history() {
        let first = tab(1, &[(21, true, None)]);
        let tabs = [
            first.clone(),
            tab(2, &[(22, true, None)]),
            tab(3, &[(23, true, None)]),
        ];
        let mut board = StatusBoard::default();
        board.apply_signals(&[rang(21, 0), rang(22, 1)], 1);
        assert_eq!(states(&mut board, &[first], 1), [TabState::Idle]);
        board.apply_signals(&[rang(21, 0), rang(22, 1), rang(23, 1)], 2);
        assert_eq!(
            states(&mut board, &tabs, 2),
            [TabState::Idle, TabState::Idle, TabState::NeedsInput]
        );
    }

    /// A new pane's first bell is recorded in a tab someone looks at too, and
    /// seen at once.
    #[test]
    fn a_new_panes_first_bell_is_seen_where_someone_looks() {
        let tabs = [tab(1, &[(21, true, None)])];
        let mut board = StatusBoard::default();
        board.apply_signals(&[], 1);
        board.apply_signals(&[rang(21, 1)], 2);
        assert_eq!(states(&mut board, &tabs, 2), [TabState::Idle]);
        assert_eq!(attention(&mut board, &tabs[0]), (Some(2), None));
        // Nor does it come back once nobody does.
        let status = board.build_with(&tabs, &BTreeSet::new(), 3, &mut |_| None);
        assert_eq!(status[0].state, TabState::Idle);
    }

    /// A tab counts the notifications its panes send, with the newest one's
    /// text whichever pane sent it. An agent's are left out, also once the
    /// agent has ended: they would look new then.
    #[test]
    fn tabs_count_notifications_sent_outside_agents() {
        let mut board = StatusBoard::default();
        let tabs = [tab(1, &[(11, true, None), (12, false, None)])];
        let sent = |pane: u128, notifications: u64| RetainedSignals {
            pane_id: Uuid::from_u128(pane),
            notifications,
            last_notification: Some(format!("{pane} sent {notifications}")),
            ..RetainedSignals::default()
        };
        let published = |board: &mut StatusBoard| {
            board.changed_notifications(&tabs).map(|tabs| {
                let tab = tabs.into_iter().next().unwrap();
                (tab.notifications, tab.last_notification.unwrap())
            })
        };
        board.apply_signals(&[sent(11, 1)], 0);
        assert_eq!(published(&mut board), Some((1, "11 sent 1".into())));
        board.apply_signals(&[sent(11, 1), sent(12, 1)], 1);
        assert_eq!(published(&mut board), Some((2, "12 sent 1".into())));
        board.apply_signals(&[sent(11, 2), sent(12, 1)], 2);
        assert_eq!(published(&mut board), Some((3, "11 sent 2".into())));

        board.set_agents(&AgentSnapshot {
            panes: vec![PaneAgent {
                session_id: Uuid::from_u128(9),
                pane_id: Uuid::from_u128(12),
                agent: "claude".into(),
                state: AgentState::Working,
                source: bmux_agents_plugin_api::agent_states::AgentSource::Report,
                rule: None,
                message: None,
                changed_at_ms: 3,
                finished_at_ms: None,
                background_shell_count: None,
                background_shell_since_ms: None,
            }],
            revision: 1,
        });
        board.apply_signals(&[sent(11, 2), sent(12, 5)], 3);
        assert_eq!(published(&mut board), None, "the agent's own");
        board.set_agents(&AgentSnapshot {
            panes: Vec::new(),
            revision: 2,
        });
        board.apply_signals(&[sent(11, 2), sent(12, 5)], 4);
        assert_eq!(published(&mut board), None, "the agent ended");
        board.apply_signals(&[sent(11, 2), sent(12, 6)], 5);
        assert_eq!(published(&mut board), Some((4, "12 sent 6".into())));
        // A restarted program counts from the start again.
        board.apply_signals(&[sent(11, 1), sent(12, 6)], 6);
        assert_eq!(published(&mut board), Some((5, "11 sent 1".into())));
    }

    /// Notification counts are kept and forgotten as bells are: kept for a
    /// pane that started after the tabs were listed, gone with a closed one.
    #[test]
    fn notification_counts_last_as_long_as_their_pane() {
        let first = tab(1, &[(21, true, None)]);
        let tabs = [first.clone(), tab(2, &[(22, true, None)])];
        let sent = |pane: u128, notifications: u64| RetainedSignals {
            notifications,
            ..rang(pane, notifications)
        };
        let counts = |board: &mut StatusBoard| {
            let bells = board.changed_bells(&tabs)?;
            let notifications = board.changed_notifications(&tabs)?;
            let bells = bells.iter().map(|tab| tab.bells).collect::<Vec<_>>();
            let sent = notifications.iter().map(|tab| tab.notifications);
            assert_eq!(bells, sent.collect::<Vec<_>>());
            Some(bells)
        };
        let mut board = StatusBoard::default();
        board.apply_signals(&[sent(21, 0), sent(22, 2)], 1);
        states(&mut board, std::slice::from_ref(&first), 1);
        assert_eq!(counts(&mut board), Some(vec![0, 2]));
        board.apply_signals(&[sent(21, 0), sent(22, 2)], 2);
        states(&mut board, &tabs, 2);
        assert_eq!(counts(&mut board), None, "nothing new");
        // The pane closed: what it sent stays counted, and a later one's
        // first is one more.
        board.apply_signals(&[sent(21, 0)], 3);
        states(&mut board, &[first], 3);
        assert_eq!(counts(&mut board), None);
        board.apply_signals(&[sent(21, 0), sent(22, 1)], 4);
        assert_eq!(counts(&mut board), Some(vec![0, 3]));
    }

    /// Tab 1 (looked at) and tab 2, with pane 13 in the given one.
    fn with_pane_13_in(place: u128) -> [TabPanes; 2] {
        let mut tabs = [tab(1, &[(11, true, None)]), tab(2, &[(12, true, None)])];
        tabs[usize::from(place == 2)]
            .panes
            .extend(tab(9, &[(13, false, None)]).panes);
        tabs
    }

    /// A pane that moves to another tab brings nothing old there, and what
    /// arrives from then on counts there.
    #[test]
    fn a_moved_panes_old_bells_and_notifications_do_not_alert_again() {
        let sent = |pane: u128, count: u64| RetainedSignals {
            notifications: count,
            last_notification: Some(format!("{pane} sent {count}")),
            ..rang(pane, count)
        };
        let published = |board: &mut StatusBoard, tabs: &[TabPanes]| {
            let bells = board.changed_bells(tabs)?;
            let notifications = board.changed_notifications(tabs)?;
            for (bells, notifications) in bells.iter().zip(&notifications) {
                assert_eq!(bells.bells, notifications.notifications);
            }
            let count = |tab: TabNotifications| (tab.notifications, tab.last_notification);
            Some(notifications.into_iter().map(count).collect::<Vec<_>>())
        };
        let said = |count: u64, text: &str| (count, Some(text.to_string()));
        let mut board = StatusBoard::default();
        let before = with_pane_13_in(1);
        board.apply_signals(&[sent(11, 0), sent(12, 0), sent(13, 0)], 1);
        states(&mut board, &before, 1);
        published(&mut board, &before);
        board.apply_signals(&[sent(11, 0), sent(12, 1), sent(13, 3)], 2);
        states(&mut board, &before, 2);
        let counted = vec![said(3, "13 sent 3"), said(1, "12 sent 1")];
        assert_eq!(published(&mut board, &before), Some(counted));

        let after = with_pane_13_in(2);
        states(&mut board, &after, 3);
        assert_eq!(published(&mut board, &after), None, "it only moved");
        board.apply_signals(&[sent(11, 0), sent(12, 1), sent(13, 4)], 4);
        states(&mut board, &after, 4);
        let counted = vec![said(3, "13 sent 3"), said(2, "13 sent 4")];
        assert_eq!(published(&mut board, &after), Some(counted));
        // And back.
        states(&mut board, &before, 5);
        assert_eq!(published(&mut board, &before), None);
        // A restarted program counts from the start again.
        board.apply_signals(&[sent(11, 0), sent(12, 1), sent(13, 1)], 6);
        let counted = vec![said(4, "13 sent 1"), said(2, "13 sent 4")];
        assert_eq!(published(&mut board, &before), Some(counted));
    }

    /// What was seen of a pane in one tab is seen in the next, and what was
    /// not seen goes along: the tab it left has it no more.
    #[test]
    fn what_was_seen_of_a_pane_moves_with_it() {
        let failed = |pane: u128, bells: u64, status: Option<u32>| RetainedSignals {
            exit_status: status,
            ..rang(pane, bells)
        };
        let nobody = BTreeSet::new();
        let states_unseen = |board: &mut StatusBoard, tabs: &[TabPanes], now_ms| {
            board
                .build_with(tabs, &nobody, now_ms, &mut |_| None)
                .iter()
                .map(|status| status.state)
                .collect::<Vec<_>>()
        };
        for (bells, status, state) in [
            (1, None, TabState::NeedsInput),
            (0, Some(1), TabState::Failed),
        ] {
            let (first, second) = (with_pane_13_in(1), with_pane_13_in(2));
            let quiet = [rang(11, 0), rang(12, 0), rang(13, 0)];
            let calls = [rang(11, 0), rang(12, 0), failed(13, bells, status)];
            let mut board = StatusBoard::default();
            board.apply_signals(&quiet, 1);
            states_unseen(&mut board, &first, 1);
            board.apply_signals(&calls, 2);
            assert_eq!(
                states_unseen(&mut board, &first, 2),
                [state, TabState::Idle]
            );
            // Unseen, it goes along, also when the pane is in no tab for a moment.
            let between = [first[1].clone(), tab(1, &[(11, true, None)])];
            assert_eq!(
                states_unseen(&mut board, &between, 3),
                [TabState::Idle, TabState::Idle]
            );
            assert_eq!(
                states_unseen(&mut board, &second, 4),
                [TabState::Idle, state]
            );
            // Back in tab 1, which someone looks at; seen there, it is seen
            // everywhere, also after a move.
            assert_eq!(
                states(&mut board, &first, 5),
                [TabState::Idle, TabState::Idle]
            );
            for tabs in [&second, &first] {
                board.apply_signals(&calls, 6);
                assert_eq!(
                    states_unseen(&mut board, tabs, 6),
                    [TabState::Idle, TabState::Idle]
                );
            }
        }
    }

    /// An older bell, seen long ago, is not new for being the last one left.
    #[test]
    fn the_last_bell_leaving_a_tab_uncovers_no_older_one() {
        let mut board = StatusBoard::default();
        let (first, second) = (with_pane_13_in(1), with_pane_13_in(2));
        board.apply_signals(&[rang(11, 0), rang(12, 0), rang(13, 0)], 1);
        states(&mut board, &first, 1);
        board.apply_signals(&[rang(11, 1), rang(12, 0), rang(13, 0)], 2);
        states(&mut board, &first, 2);
        board.apply_signals(&[rang(11, 1), rang(12, 0), rang(13, 1)], 3);
        states(&mut board, &first, 3);
        for tabs in [&second[..], &first, &[tab(1, &[(11, true, None)])]] {
            if tabs.len() == 1 {
                board.apply_signals(&[rang(11, 1)], 4);
            }
            let built = board.build_with(tabs, &BTreeSet::new(), 4, &mut |_| None);
            assert!(built.iter().all(|status| status.state == TabState::Idle));
        }
    }

    /// A tab whose agent finished while nobody looked is published done
    /// until a focused client shows it. What it recorded is saved and
    /// survives a restart, where the agent comes back with no finish time
    /// (the agents plugin keeps it only in memory), and the tab briefly
    /// missing from the list.
    #[test]
    fn a_finished_agent_is_done_until_looked_at_and_that_is_saved() {
        let tabs = [tab(1, &[(11, true, Some("claude"))])];
        let tab_id = Uuid::from_u128(1);
        let agent = |changed_at_ms: u64, finished_at_ms: Option<u64>| AgentSnapshot {
            panes: vec![PaneAgent {
                session_id: Uuid::from_u128(9),
                pane_id: Uuid::from_u128(11),
                agent: "claude".into(),
                state: AgentState::Idle,
                source: bmux_agents_plugin_api::agent_states::AgentSource::Report,
                rule: None,
                message: None,
                changed_at_ms,
                finished_at_ms,
                background_shell_count: None,
                background_shell_since_ms: None,
            }],
            revision: 1,
        };
        let nobody = std::collections::BTreeSet::new();
        let looking = std::collections::BTreeSet::from([tab_id]);
        let mut board = StatusBoard::default();
        board.load_attention(Loaded::Nothing);
        board.set_agents(&agent(10_000, None));
        let state = |built: Vec<TabStatus>| (built[0].state, built[0].state_since_ms);
        assert_eq!(
            state(board.build_with(&tabs, &nobody, 10_000, &mut |_| None)),
            (TabState::Idle, None),
            "an idle agent with no observed work"
        );
        board.set_agents(&agent(10_000, Some(10_000)));
        assert_eq!(
            state(board.build_with(&tabs, &nobody, 12_000, &mut |_| None)),
            (TabState::Done, Some(10_000))
        );
        let saved = board
            .attention_to_save(12_000, false)
            .expect("the finish is saved");
        board.attention_written(saved.clone(), true);
        assert_eq!(board.attention_to_save(30_000, false), None, "once");

        // The server restarts: the agents plugin knows the agent again, but
        // not when it finished. The saved finish is still done.
        let restart = || {
            let mut restarted = StatusBoard::default();
            restarted.load_attention(Loaded::from_bytes(Some(&saved)));
            restarted.set_agents(&agent(20_000, None));
            restarted
        };
        let mut restarted = restart();
        // Missing from the list for a while keeps it.
        restarted.build_with(&[], &nobody, 20_000, &mut |_| None);
        restarted.build_with(&[tab(2, &[(12, true, None)])], &nobody, 40_000, &mut |_| {
            None
        });
        assert_eq!(
            state(restarted.build_with(&tabs, &nobody, 41_000, &mut |_| None)),
            (TabState::Done, Some(10_000))
        );
        assert_eq!(
            state(restarted.build_with(&tabs, &looking, 42_000, &mut |_| None)),
            (TabState::Idle, None),
            "looked at"
        );
        let seen = restarted.attention_to_save(42_000, false);
        assert!(seen.is_some(), "the seen mark is saved");

        // Working again after the restart supersedes the saved finish.
        let mut relaunched = restart();
        let mut working = agent(43_000, None);
        working.panes[0].state = AgentState::Working;
        relaunched.set_agents(&working);
        assert_eq!(
            state(relaunched.build_with(&tabs, &nobody, 43_000, &mut |_| None)).0,
            TabState::Working
        );
        relaunched.set_agents(&agent(44_000, Some(44_000)));
        assert_eq!(
            state(relaunched.build_with(&tabs, &nobody, 44_000, &mut |_| None)),
            (TabState::Stopped, Some(44_000)),
            "the old finish is gone; the new one settles first"
        );

        // Missing for long enough, it is forgotten.
        let other = [tab(2, &[(12, true, None)])];
        restarted.build_with(&other, &nobody, 50_000, &mut |_| None);
        restarted.build_with(&other, &nobody, 50_000 + FORGET_MISSING_TAB_MS, &mut |_| {
            None
        });
        assert!(!restarted.attention.tabs.contains_key(&tab_id));

        // A book in a newer format is neither used nor overwritten.
        let mut future = StatusBoard::default();
        future.load_attention(Loaded::Unsupported);
        future.set_agents(&agent(10_000, Some(10_000)));
        future.build_with(&tabs, &nobody, 12_000, &mut |_| None);
        assert_eq!(future.attention_to_save(12_000, true), None);

        // A damaged one is replaced, even before anything changes.
        let mut damaged = StatusBoard::default();
        damaged.load_attention(Loaded::from_bytes(Some(&saved[..saved.len() / 2])));
        assert!(damaged.attention_to_save(0, false).is_some());
    }

    /// A command that fails in a split is failed while the focused pane runs
    /// an editor, until a command runs in the split again.
    #[test]
    fn a_failure_in_a_split_shows_while_the_focused_pane_runs() {
        let nobody = std::collections::BTreeSet::new();
        let mut board = StatusBoard::default();
        let exit = |status: Option<u32>| RetainedSignals {
            pane_id: Uuid::from_u128(12),
            exit_status: status,
            ..RetainedSignals::default()
        };
        board.apply_signals(&[exit(None)], 1_000);
        board.apply_signals(&[exit(Some(101))], 2_000);
        let split = |command: Option<&'static str>| {
            [tab(1, &[(11, true, Some("nvim")), (12, false, command)])]
        };
        assert_eq!(
            board.build_with(&split(None), &nobody, 2_000, &mut |_| None)[0].state,
            TabState::Failed
        );
        assert_eq!(
            board.build_with(&split(Some("cargo test")), &nobody, 3_000, &mut |_| None)[0].state,
            TabState::Idle
        );
    }

    /// Changes are written at most once per [`SAVE_INTERVAL_MS`], only when
    /// the saved bytes differ, and a flush or failed write loses nothing.
    #[test]
    fn the_attention_book_is_written_sparingly() {
        let tabs = [tab(1, &[(11, true, None)])];
        let nobody = std::collections::BTreeSet::new();
        let mut board = StatusBoard::default();
        board.load_attention(Loaded::Nothing);
        let bell = |board: &mut StatusBoard, bells: u64, now: u64| {
            board.apply_signals(
                &[RetainedSignals {
                    pane_id: Uuid::from_u128(11),
                    bells,
                    ..RetainedSignals::default()
                }],
                now,
            );
            board.build_with(&tabs, &nobody, now, &mut |_| None);
        };
        bell(&mut board, 0, 0);
        let first = board.attention_to_save(0, false).expect("written");
        board.attention_written(first, true);
        bell(&mut board, 1, 1_000);
        bell(&mut board, 2, 2_000);
        assert_eq!(board.attention_to_save(2_000, false), None, "too soon");
        let flushed = board.attention_to_save(2_000, true).expect("flushed");
        board.attention_written(flushed, false);
        assert_eq!(board.attention_to_save(3_000, false), None, "too soon");
        let retried = board
            .attention_to_save(2_000 + SAVE_INTERVAL_MS, false)
            .expect("a failed write is retried");
        board.attention_written(retried, true);
        // Nothing new: nothing written, however long it has been.
        bell(&mut board, 2, 20_000);
        assert_eq!(board.attention_to_save(20_000, false), None);
    }

    #[test]
    fn locations_name_local_and_remote_directories() {
        let local = |path: &str| Some(Location::Local(path.into()));
        let here = Some("Mac.local");
        assert_eq!(
            parse_location("file://mac/Users/me/my%20repo", here),
            local("/Users/me/my repo")
        );
        assert_eq!(parse_location("file:///tmp", here), local("/tmp"));
        assert_eq!(parse_location("file://localhost/tmp", here), local("/tmp"));
        assert_eq!(parse_location("file://MAC.lan/tmp", here), local("/tmp"));
        assert_eq!(
            parse_location("file://build-box/home/ci", here),
            Some(Location::Remote {
                host: "build-box".into(),
                path: "/home/ci".into(),
            })
        );
        assert_eq!(
            parse_location("kitty-shell-cwd://mac/a b%20", here),
            local("/a b%20")
        );
        assert_eq!(parse_location("/tmp", here), local("/tmp"));
        // Malformed escapes stay literal; a host cannot be judged without a name.
        assert_eq!(parse_location("file:///a%+1%4", here), local("/a%+1%4"));
        assert_eq!(parse_location("file://any/tmp", None), local("/tmp"));
        assert_eq!(parse_location("relative", here), None);
        assert_eq!(parse_location("file://host", here), None);
        assert_eq!(parse_location("file:///a%0Ab", here), None);
    }

    #[test]
    fn tabs_carry_the_apps_in_their_panes() {
        use bmux_ports_plugin_api::ports_apps::PaneApp;
        let mut board = StatusBoard::default();
        let session = Uuid::from_u128(9);
        let tabs = [
            tab(1, &[(11, true, None), (12, false, None)]),
            tab(2, &[(21, true, None)]),
        ];
        let app = |pane: u128, name: &str| PaneApp {
            session_id: session,
            pane_id: Uuid::from_u128(pane),
            name: name.into(),
            url: Some(format!("http://{name}.localhost:1355/")),
        };
        let statuses = |board: &mut StatusBoard| {
            board.build_with(
                &tabs,
                &std::collections::BTreeSet::new(),
                now_ms(),
                &mut |_| None,
            )
        };
        board.set_apps(&AppsSnapshot {
            apps: vec![app(12, "web"), app(11, "api")],
            revision: 1,
        });
        let names = |status: &TabStatus| -> Vec<String> {
            status.apps.iter().map(|app| app.name.clone()).collect()
        };
        let built = statuses(&mut board);
        // Every pane of the tab, sorted by name; none in the other tab.
        assert_eq!(names(&built[0]), ["api", "web"]);
        assert_eq!(
            built[0].apps[0].url.as_deref(),
            Some("http://api.localhost:1355/")
        );
        assert_eq!(names(&built[1]), [] as [String; 0]);
        // A snapshot replaces the last one whole.
        board.set_apps(&AppsSnapshot {
            apps: vec![app(21, "docs")],
            revision: 2,
        });
        let built = statuses(&mut board);
        assert_eq!(names(&built[0]), [] as [String; 0]);
        assert_eq!(names(&built[1]), ["docs"]);
    }

    #[test]
    fn tabs_carry_their_most_pressing_agent() {
        let mut board = StatusBoard::default();
        let session = Uuid::from_u128(9);
        let tabs = [tab(1, &[(11, true, Some("claude")), (12, false, None)])];
        // The tab's most pressing agent is folded in.
        let agent = |pane: u128, state| PaneAgent {
            session_id: session,
            pane_id: Uuid::from_u128(pane),
            agent: format!("agent{pane}"),
            state,
            source: bmux_agents_plugin_api::agent_states::AgentSource::Report,
            rule: None,
            message: Some("approve?".into()),
            changed_at_ms: 5,
            finished_at_ms: None,
            background_shell_count: None,
            background_shell_since_ms: None,
        };
        board.set_agents(&AgentSnapshot {
            panes: vec![agent(11, AgentState::Idle), agent(12, AgentState::Blocked)],
            revision: 1,
        });
        let with_agents = board.build_with(
            &tabs,
            &std::collections::BTreeSet::new(),
            now_ms(),
            &mut |_| None,
        );
        let tab_agent = with_agents[0].agent.as_ref().unwrap();
        assert_eq!(
            (tab_agent.name.as_str(), tab_agent.activity),
            ("agent12", AgentActivity::Blocked)
        );
        assert_eq!(tab_agent.message.as_deref(), Some("approve?"));
        board.set_agents(&AgentSnapshot {
            panes: vec![agent(11, AgentState::Idle), agent(12, AgentState::Idle)],
            revision: 2,
        });
        let focused_agent = board.build_with(
            &tabs,
            &std::collections::BTreeSet::new(),
            now_ms(),
            &mut |_| None,
        );
        assert_eq!(focused_agent[0].agent.as_ref().unwrap().name, "agent11");
    }

    #[test]
    fn quiet_foreground_jobs_are_reported_separately_from_agents() {
        use bmux_agents_plugin_api::agent_states::AgentSource;

        let mut board = StatusBoard::default();
        board.set_agents(&AgentSnapshot {
            panes: vec![PaneAgent {
                session_id: Uuid::from_u128(9),
                pane_id: Uuid::from_u128(11),
                agent: "claude".into(),
                state: AgentState::Working,
                source: AgentSource::Report,
                rule: None,
                message: None,
                changed_at_ms: 1,
                finished_at_ms: None,
                background_shell_count: None,
                background_shell_since_ms: None,
            }],
            revision: 1,
        });
        let tabs = [
            tab(
                1,
                &[(11, true, Some("claude")), (12, false, Some("sleep 30"))],
            ),
            tab(
                2,
                &[(21, false, Some("nvim")), (22, true, Some("cargo build"))],
            ),
            tab(3, &[(31, true, None)]),
        ];
        let looked_at = std::collections::BTreeSet::new();
        let status = board.build_with(&tabs, &looked_at, 30_000, &mut |_| None);
        assert_eq!(status[0].running_command.as_deref(), Some("claude"));
        assert_eq!(status[0].shell_command.as_deref(), Some("sleep 30"));
        assert_eq!(
            status[0].agent.as_ref().unwrap().activity,
            AgentActivity::Working
        );
        assert_eq!(status[1].shell_command.as_deref(), Some("cargo build"));
        assert_eq!(status[2].shell_command, None);

        let tabs = [tab(1, &[(11, true, Some("claude")), (12, false, None)])];
        let status = board.build_with(&tabs, &looked_at, 31_000, &mut |_| None);
        assert_eq!(status[0].shell_command, None);
    }

    #[test]
    fn reported_directories_last_as_long_as_the_command_that_reported_them() {
        let pane = Uuid::from_u128(1);
        let tabs = |command: Option<&str>, cwd: Option<&str>| {
            [TabPanes {
                tab_id: Uuid::from_u128(2),
                panes: vec![PaneInfo {
                    id: pane,
                    focused: true,
                    running_command: command.map(str::to_string),
                    cwd: cwd.map(str::to_string),
                }],
            }]
        };
        let report = |board: &mut StatusBoard, location: &str| {
            board.apply_signals(
                &[RetainedSignals {
                    pane_id: pane,
                    working_directory: Some(location.into()),
                    ..RetainedSignals::default()
                }],
                0,
            );
        };
        let git_reads = std::cell::RefCell::new(Vec::new());
        let build = |board: &mut StatusBoard, command, cwd| {
            let built = board.build_with(
                &tabs(command, cwd),
                &std::collections::BTreeSet::new(),
                now_ms(),
                &mut |dir| {
                    git_reads.borrow_mut().push(dir.to_string());
                    None
                },
            );
            built[0].cwd.clone()
        };
        let mut board = StatusBoard::default();
        board.set_local_host(Some("laptop".to_string()));
        let repo = Some("/repo");

        // Whatever a program reports is shown while it runs, but git only
        // ever reads the shell's own directory.
        report(&mut board, "file:///tmp/planted");
        assert_eq!(
            build(&mut board, Some("cat notes"), repo).as_deref(),
            Some("/tmp/planted")
        );
        assert_eq!(
            build(&mut board, Some("cat notes"), repo).as_deref(),
            Some("/tmp/planted")
        );
        // When it ends, the shell's directory is authoritative again.
        assert_eq!(build(&mut board, None, repo).as_deref(), Some("/repo"));
        assert_eq!(*git_reads.borrow(), ["/repo"]);

        // A remote shell's directory names its host and is never read.
        report(&mut board, "file://build-box.example/home/ci");
        assert_eq!(
            build(&mut board, Some("ssh build-box"), repo).as_deref(),
            Some("build-box.example:/home/ci")
        );
        // Another command, even before the board saw the shell's prompt, drops it.
        assert_eq!(
            build(&mut board, Some("make"), repo).as_deref(),
            Some("/repo")
        );
        // A report that arrives while the shell sits at its prompt is
        // superseded by the shell's own report.
        report(&mut board, "file:///else");
        assert_eq!(build(&mut board, None, repo).as_deref(), Some("/repo"));
        // Also when a command starts later: the board has read the pane since.
        report(&mut board, "file:///else");
        assert_eq!(build(&mut board, None, repo).as_deref(), Some("/repo"));
        assert_eq!(
            build(&mut board, Some("make"), repo).as_deref(),
            Some("/repo")
        );
        // The panes are listed before their reports are read, so a command can have begun,
        // and reported, in between.
        report(&mut board, "file:///begun");
        assert_eq!(build(&mut board, None, repo).as_deref(), Some("/repo"));
        report(&mut board, "file:///begun");
        assert_eq!(
            build(&mut board, Some("cat notes"), repo).as_deref(),
            Some("/begun")
        );
        assert_eq!(build(&mut board, None, repo).as_deref(), Some("/repo"));
        // A report agreeing with the shell's directory is read.
        report(&mut board, "file:///repo");
        assert_eq!(
            build(&mut board, Some("nvim"), repo).as_deref(),
            Some("/repo")
        );

        // A shell with no other way to report keeps its OSC 7 directory, unread.
        let mut board = StatusBoard::default();
        git_reads.borrow_mut().clear();
        report(&mut board, "file:///srv");
        assert_eq!(build(&mut board, None, None).as_deref(), Some("/srv"));
        assert_eq!(
            build(&mut board, Some("make"), None).as_deref(),
            Some("/srv")
        );
        assert!(git_reads.borrow().is_empty());
    }

    #[test]
    fn git_is_asked_only_where_it_may_find_a_repository() {
        let root = switchy_fs::tempdir().expect("temporary directory");
        let inside = root.path().join("repository/some/where");
        let outside = root.path().join("elsewhere");
        for directory in [&inside, &outside] {
            switchy_fs::sync::create_dir_all(directory).expect("create directories");
        }
        let asked = |path: &std::path::Path| may_be_in_repository(path.to_str().expect("UTF-8"));
        assert!(!asked(&inside) && !asked(&outside));
        // A linked worktree's is a file.
        switchy_fs::sync::write(root.path().join("repository/.git"), "gitdir: x")
            .expect("write .git");
        assert!(asked(&inside) && !asked(&outside));
        assert!(asked(&root.path().join("gone")), "git tells");
        #[cfg(unix)]
        {
            let link = outside.join("link");
            switchy_fs::sync::symlink(&inside, &link).expect("link");
            assert!(asked(&link), "from where it really is");
        }
    }

    #[test]
    fn porcelain_reports_branch_counts_and_changes() {
        let clean = "# branch.oid 0123456789\n# branch.head main\n# branch.upstream origin/main\n# branch.ab +2 -1\n";
        assert_eq!(
            parse_porcelain(clean),
            Some(GitStatus {
                branch: "main".into(),
                dirty: false,
                ahead: 2,
                behind: 1,
            })
        );
        let dirty = "# branch.oid 0123456789abc\n# branch.head (detached)\n? new-file\n";
        assert_eq!(
            parse_porcelain(dirty),
            Some(GitStatus {
                branch: "0123456".into(),
                dirty: true,
                ahead: 0,
                behind: 0,
            })
        );
        assert_eq!(parse_porcelain(""), None);
    }

    #[test]
    fn tabs_summarize_their_panes_signals() {
        let mut board = StatusBoard::default();
        let focused = Uuid::from_u128(11);
        let other = Uuid::from_u128(12);
        // First look: the focused pane's directory and title; the other pane
        // as it was.
        let focused_signals = RetainedSignals {
            pane_id: focused,
            title: Some("vim".into()),
            working_directory: Some("file:///repo".into()),
            ..RetainedSignals::default()
        };
        let mut other_signals = RetainedSignals {
            pane_id: other,
            ..RetainedSignals::default()
        };
        board.apply_signals(&[focused_signals.clone(), other_signals.clone()], 10);
        // Then the other pane's screen changed, it asked for attention, and
        // its command failed: seen however many events about it were missed.
        other_signals.screen_revision = 7;
        other_signals.notifications = 1;
        other_signals.last_notification = Some("claude: needs input".into());
        other_signals.exit_status = Some(1);
        board.apply_signals(&[focused_signals, other_signals.clone()], 30);
        // Redraws that change nothing are not output.
        board.apply_signals(&[other_signals], 40);
        let mut git_reads = 0;
        let tabs = [tab(1, &[(11, true, Some("nvim")), (12, false, None)])];
        let built = board.build_with(
            &tabs,
            &std::collections::BTreeSet::new(),
            now_ms(),
            &mut |cwd| {
                git_reads += 1;
                (cwd == "/repo").then(|| GitStatus {
                    branch: "main".into(),
                    dirty: true,
                    ahead: 0,
                    behind: 0,
                })
            },
        );
        assert_eq!(built.len(), 1);
        let status = &built[0];
        assert_eq!(status.panes, 2);
        assert_eq!(status.running_command.as_deref(), Some("nvim"));
        assert_eq!(status.cwd.as_deref(), Some("/repo"));
        assert_eq!(status.title.as_deref(), Some("vim"));
        assert_eq!(
            status.git.as_ref().map(|git| git.branch.as_str()),
            Some("main")
        );
        assert_eq!(status.last_exit, Some(1));
        assert_eq!(status.output_at_ms, Some(30));
        assert_eq!(status.attention_at_ms, Some(30));
        assert_eq!(status.attention.as_deref(), Some("claude: needs input"));
        assert_eq!(status.agent, None);
        // Git status is cached.
        board.build_with(
            &tabs,
            &std::collections::BTreeSet::new(),
            now_ms(),
            &mut |_| unreachable!("cached"),
        );
        assert_eq!(git_reads, 1);
        assert!(board.changed(&built));
        assert!(!board.changed(&built));
        // A pane without OSC 7 uses the shell's directory, and closed panes are forgotten.
        board.apply_signals(&[], 50);
        let tabs = [tab(1, &[(13, true, None)])];
        let built = board.build_with(
            &tabs,
            &std::collections::BTreeSet::new(),
            now_ms(),
            &mut |_| None,
        );
        assert_eq!(built[0].cwd.as_deref(), Some("/elsewhere"));
        assert_eq!(board.git_cache_len(), 2);
        assert!(board.panes.is_empty());
    }
}
