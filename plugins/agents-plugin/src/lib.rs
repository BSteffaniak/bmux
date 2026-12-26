#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Which panes run a coding agent, and what each agent is doing.
//!
//! On the server, an observer follows every pane's foreground job to
//! identify agents ([`identify`]), reads agents' screens with their rules
//! ([`rules`]), listens for the reports agents send through their hooks, and
//! publishes each pane's state on `bmux.agents/agent-states` ([`tracker`]).
//! `bmux agents status` lists it; `bmux agents report` reports from a pane;
//! `bmux agents install claude` adds Claude Code hooks that report
//! ([`integration`]).

/// Plugin declaration generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::plugin_manifest! {
        package: {
            schema: ::bmux_agents_plugin_api::export_schema,
            crate_path: ::bmux_agents_plugin_api,
        },
        imports: {
            attach_input: {
                schema: ::bmux_attach_input_protocol::export_schema,
                crate_path: ::bmux_attach_input_protocol,
            },
        },
    }
}

mod alerts;
mod identify;

use bmux_attach_input_protocol::extension_points::presentation_v1;
use bmux_attach_input_protocol::kept::{KeptPresentation, KeptSlot, PresentationContributor};
mod integration;
mod rules;
mod tracker;

pub use alerts::AgentAlerts;

use std::collections::HashMap;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bmux_agents_plugin_api::agent_states::{self, AgentSnapshot, AgentSource, AgentState};
use bmux_pane_runtime_plugin_api::pane_runtime_state as api_pane_state;
use bmux_plugin_sdk::author::{self, Activation, Call, Deactivation, Declarations, Plugin};
use bmux_plugin_sdk::prelude::*;
use bmux_plugin_sdk::rt::time::sleep;
use declaration::provides::agents_state::v1::AgentsState;

/// The least time between two passes: a burst of output wakes the observer
/// once per this, not once per event.
const MIN_PASS_INTERVAL: Duration = Duration::from_millis(100);
/// While a pane has an agent, a pass runs at least this often, so time alone
/// (an agent without rules going quiet) is noticed. Without one, only events
/// start a pass.
const SAFETY_PASS: Duration = Duration::from_secs(1);

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// `[plugins.settings."bmux.agents"]`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Settings {
    /// More programs to treat as agents (with no screen rules).
    agents: Vec<String>,
    /// More names or exact paths each agent runs as, by agent id.
    aliases: std::collections::BTreeMap<String, Vec<String>>,
    /// Patterns of command lines each agent runs as: `(agent id, regex)`.
    patterns: Vec<(String, String)>,
    /// Read agents' screens with their rules (on by default).
    screen_rules: bool,
}

impl Settings {
    fn parse(value: Option<&bmux_toml::Value>) -> Result<Self, String> {
        let mut settings = Self {
            screen_rules: true,
            ..Self::default()
        };
        let Some(value) = value else {
            return Ok(settings);
        };
        let table = value
            .as_table()
            .ok_or("bmux.agents settings must be a table")?;
        for (key, value) in table {
            match key.as_str() {
                "agents" => {
                    settings.agents = value
                        .as_array()
                        .ok_or("agents must be a list of program names")?
                        .iter()
                        .map(|name| {
                            name.as_str()
                                .map(str::to_string)
                                .ok_or("agents must be a list of program names")
                        })
                        .collect::<Result<_, _>>()?;
                }
                "aliases" => {
                    (settings.aliases, settings.patterns) = parse_aliases(value)?;
                }
                // Read by each attach client (see [`alerts`]); checked here.
                "notify" => {
                    alerts::NotifySettings::parse(Some(value))?;
                }
                "screen_rules" => {
                    settings.screen_rules = value
                        .as_bool()
                        .ok_or("screen_rules must be true or false")?;
                }
                other => return Err(format!("unknown bmux.agents setting `{other}`")),
            }
        }
        Ok(settings)
    }
}

/// `aliases`: each agent id's list of program names, exact paths, and
/// `{ regex = "…" }` patterns of whole command lines.
type Aliases = (
    std::collections::BTreeMap<String, Vec<String>>,
    Vec<(String, String)>,
);

fn parse_aliases(value: &bmux_toml::Value) -> Result<Aliases, String> {
    const SHAPE: &str =
        "aliases must map agent ids to lists of program names, paths or { regex = \"…\" } patterns";
    let mut names = std::collections::BTreeMap::new();
    let mut patterns = Vec::new();
    for (agent, entries) in value.as_table().ok_or(SHAPE)? {
        let mut agent_names = Vec::new();
        for entry in entries.as_array().ok_or(SHAPE)? {
            if let Some(name) = entry.as_str() {
                agent_names.push(name.to_string());
                continue;
            }
            let pattern = entry
                .as_table()
                .filter(|table| table.len() == 1)
                .and_then(|table| table.get("regex"))
                .and_then(bmux_toml::Value::as_str)
                .ok_or(SHAPE)?;
            switchy_regex::Regex::new(pattern)
                .map_err(|error| format!("aliases.{agent}: invalid regex `{pattern}`: {error}"))?;
            patterns.push((agent.clone(), pattern.to_string()));
        }
        names.insert(agent.clone(), agent_names);
    }
    Ok((names, patterns))
}

/// Every agent's rules and names.
struct Knowledge {
    rules: HashMap<String, rules::Agent>,
    catalog: identify::Catalog,
    screen_rules: bool,
}

impl Knowledge {
    /// The bundled rule files, then each config directory's `agents/*.toml`
    /// (the first directory wins), which replace bundled files by id.
    fn load(settings: &Settings, config_dirs: &[PathBuf]) -> Self {
        let mut rules = HashMap::new();
        for (name, source) in rules::BUNDLED {
            match rules::Agent::parse(source) {
                Ok(agent) => {
                    rules.insert(agent.id.clone(), agent);
                }
                Err(error) => switchy_log::warn!(%name, %error, "bundled agent rules unreadable"),
            }
        }
        for dir in config_dirs.iter().rev() {
            let Ok(entries) = std::fs::read_dir(dir.join("agents")) else {
                continue;
            };
            let mut paths = entries
                .filter_map(|entry| entry.ok().map(|entry| entry.path()))
                .filter(|path| {
                    path.extension()
                        .is_some_and(|extension| extension == "toml")
                })
                .collect::<Vec<_>>();
            paths.sort();
            for path in paths {
                match std::fs::read_to_string(&path)
                    .map_err(|error| error.to_string())
                    .and_then(|source| rules::Agent::parse(&source))
                {
                    Ok(agent) => {
                        rules.insert(agent.id.clone(), agent);
                    }
                    Err(error) => {
                        switchy_log::warn!(path = %path.display(), %error, "agent rules unreadable");
                    }
                }
            }
        }
        let mut extra = identify::DEFAULT_RULELESS_AGENTS
            .iter()
            .map(|name| (*name).to_string())
            .collect::<Vec<_>>();
        extra.extend(settings.agents.iter().cloned());
        // Configured aliases come last, so they win over the rule files'.
        let catalog = identify::Catalog::new(
            rules
                .values()
                .map(|agent| (agent.id.as_str(), agent.aliases.as_slice()))
                .chain(
                    settings
                        .aliases
                        .iter()
                        .map(|(agent, names)| (agent.as_str(), names.as_slice())),
                ),
            &extra,
        )
        .with_patterns(settings.patterns.iter().filter_map(|(agent, pattern)| {
            switchy_regex::Regex::new(pattern)
                .ok()
                .map(|pattern| (pattern, agent.clone()))
        }));
        Self {
            rules,
            catalog,
            screen_rules: settings.screen_rules,
        }
    }

    fn rules_for(&self, agent: &str) -> Option<&rules::Agent> {
        self.screen_rules.then(|| self.rules.get(agent)).flatten()
    }
}

static REVISION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[derive(Default)]
pub struct AgentsPlugin {
    tracker: Arc<Mutex<tracker::Tracker>>,
    /// The alerts of the attachment that keeps this activation.
    alerts: KeptSlot<AgentAlerts>,
}

impl PresentationContributor for AgentsPlugin {
    fn kept_presentation(&self) -> Option<Arc<KeptPresentation>> {
        self.alerts.presentation()
    }
}

impl Plugin for AgentsPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn AgentsState>()
            .commands::<dyn declaration::Commands>()
            // Each attachment keeps an instance that alerts its terminal.
            .extend::<presentation_v1::Point>();
    }

    // `Plugin::activate` is async by signature; activation registers the
    // state channel and starts the observer, with nothing to await.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn activate(&self, cx: &mut Activation) -> author::Result<()> {
        // The instance an attachment keeps only alerts that attachment's
        // terminal; the server's instance tracks the agents.
        if let Some(presentation) =
            KeptPresentation::for_activation(cx.plugin_id(), cx.capabilities())
        {
            let alerts = AgentAlerts::install(cx.settings(), &presentation, &cx.host()?)
                .map_err(author::Error::invalid_arguments)?;
            self.alerts.set(presentation, alerts);
            return Ok(());
        }
        let settings =
            Settings::parse(cx.settings()).map_err(PluginCommandError::invalid_arguments)?;
        let context = cx.native_with_capabilities();
        let Some(events) = bmux_plugin::activation_event_bus(&context) else {
            return Ok(());
        };
        events.register_state_channel::<AgentSnapshot>(
            agent_states::STATE_KIND,
            AgentSnapshot {
                panes: Vec::new(),
                revision: 0,
            },
        );
        let (Some(tasks), Ok(host)) = (cx.tasks(), cx.host()) else {
            return Ok(());
        };
        let mut config_dirs = context
            .connection
            .config_dir_candidates
            .iter()
            .map(PathBuf::from)
            .collect::<Vec<_>>();
        if config_dirs.is_empty() {
            config_dirs.push(PathBuf::from(&context.connection.config_dir));
        }
        let observer = Observer {
            host,
            tracker: Arc::clone(&self.tracker),
            knowledge: Arc::new(Knowledge::load(&settings, &config_dirs)),
            events,
        };
        observer.spawn(tasks)
    }

    // `Plugin::deactivate` is async by signature; stopping the alerts is a
    // synchronous drop.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn deactivate(&self, _cx: &mut Deactivation) -> author::Result<()> {
        self.alerts.clear();
        Ok(())
    }
}

impl AgentsState for AgentsPlugin {
    // Provider methods are `async fn` by signature; the snapshot reads local
    // state only, with nothing to await.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn list_agents(&self, _cx: &Call) -> author::Result<AgentSnapshot> {
        let panes = self
            .tracker
            .lock()
            .map_or_default(|tracker| tracker.snapshot());
        Ok(AgentSnapshot {
            panes,
            revision: REVISION.load(std::sync::atomic::Ordering::Relaxed),
        })
    }
}

// Commands run on this instance; none needs the command's callback entry.
impl declaration::Commands for AgentsPlugin {
    async fn status(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        status(cx, &context).await
    }

    // The other commands are synchronous and local to the calling process.
    #[allow(clippy::unused_async_trait_impl)]
    async fn report(&self, _cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        Self::run_command(&context)
    }

    #[allow(clippy::unused_async_trait_impl)]
    async fn install(&self, _cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        Self::run_command(&context)
    }

    #[allow(clippy::unused_async_trait_impl)]
    async fn uninstall(&self, _cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        Self::run_command(&context)
    }
}

impl AgentsPlugin {
    fn run_command(context: &NativeCommandContext) -> Result<i32, PluginCommandError> {
        match context.command.as_str() {
            "report" => report(&context.arguments),
            "install" | "uninstall" => {
                let agent = positional(&context.arguments, 0)
                    .ok_or_else(|| PluginCommandError::invalid_arguments("name an agent"))?;
                if !integration::SUPPORTED.contains(&agent.as_str()) {
                    return Err(PluginCommandError::invalid_arguments(format!(
                        "no integration for `{agent}`; available: {}",
                        integration::SUPPORTED.join(", ")
                    )));
                }
                let home = std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .ok_or_else(|| PluginCommandError::unavailable("HOME is not set"))?;
                let dir = integration::claude_dir(
                    &home,
                    std::env::var("CLAUDE_CONFIG_DIR").ok().as_deref(),
                );
                let outcome = if context.command == "install" {
                    integration::install_claude(&dir)
                } else {
                    integration::uninstall_claude(&dir)
                }
                .map_err(PluginCommandError::failed)?;
                println!("{outcome}");
                Ok(EXIT_OK)
            }
            other => Err(PluginCommandError::invalid_arguments(format!(
                "unknown agents command `{other}`"
            ))),
        }
    }
}

/// Follows panes and publishes their agents' states.
struct Observer {
    host: PluginHostServices,
    tracker: Arc<Mutex<tracker::Tracker>>,
    knowledge: Arc<Knowledge>,
    events: Arc<bmux_plugin::EventBus>,
}

impl Observer {
    /// Two loops: terminal and pane events only wake the pass (missing one
    /// costs nothing, since the pass reads current state); the pass reads
    /// every pane's retained signals, its retained foreground jobs when their
    /// revision moved, and changed screens, settles and publishes.
    fn spawn(self, tasks: &bmux_plugin_sdk::HostAsyncHandle) -> Result<(), PluginCommandError> {
        use bmux_pane_runtime_plugin_api::pane_runtime_events::{self, PaneEvent};
        use bmux_pane_runtime_plugin_api::pane_runtime_terminal_events::{self, TerminalEvent};
        let observer = Arc::new(self);
        let wake = Arc::new(switchy_async::sync::Notify::new());

        let events = Arc::clone(&observer.events);
        let wake_on_event = Arc::clone(&wake);
        tasks
            .spawn_background("agents-wake", move |mut cancellation| async move {
                let terminal_kind = pane_runtime_terminal_events::EVENT_KIND;
                let pane_kind = pane_runtime_events::EVENT_KIND;
                let mut terminal = None;
                let mut panes = None;
                // A channel that cannot be followed (an incompatible type)
                // fails at once and every time: retrying it would spin.
                let (mut terminal_refused, mut panes_refused) = (false, false);
                loop {
                    switchy_async::select! {
                        () = cancellation.cancelled() => return Ok(()),
                        ready = events.subscribe_when_registered::<TerminalEvent>(&terminal_kind), if terminal.is_none() && !terminal_refused => {
                            terminal_refused = ready.is_err();
                            terminal = ready.ok();
                        }
                        ready = events.subscribe_when_registered::<PaneEvent>(&pane_kind), if panes.is_none() && !panes_refused => {
                            panes_refused = ready.is_err();
                            panes = ready.ok();
                        }
                        event = receive(&mut terminal) => {
                            if matches!(event, Err(switchy_async::sync::broadcast::error::RecvError::Closed)) {
                                terminal = None;
                            }
                            // An event, or events missed: either way, look again.
                            wake_on_event.notify_one();
                        }
                        event = receive(&mut panes) => {
                            if matches!(event, Err(switchy_async::sync::broadcast::error::RecvError::Closed)) {
                                panes = None;
                            }
                            wake_on_event.notify_one();
                        }
                    }
                }
            })
            .map_err(PluginCommandError::failed)?;

        tasks
            .spawn_background("agents-observer", move |mut cancellation| async move {
                let mut timed = true;
                loop {
                    switchy_async::select! {
                        () = cancellation.cancelled() => return Ok(()),
                        () = wake.notified() => {}
                        () = sleep(SAFETY_PASS), if timed => {}
                    }
                    timed = observer.pass().await;
                    switchy_async::select! {
                        () = cancellation.cancelled() => return Ok(()),
                        () = sleep(MIN_PASS_INTERVAL) => {}
                    }
                }
            })
            .map_err(PluginCommandError::failed)
    }

    /// List the panes' foreground jobs and identify their agents. A listing
    /// that fails (the pane runtime cannot read its panes) says nothing about
    /// any job, so every agent stays as it was.
    async fn list_jobs(&self) {
        let Some(jobs) = foreground_jobs(&self.host).await else {
            return;
        };
        if let Ok(mut tracker) = self.tracker.lock() {
            tracker.set_jobs(&jobs, &self.knowledge.catalog);
        }
    }

    /// One pass: read every pane's retained signals, its foreground jobs when
    /// any changed, and its agent's changed screen; settle, and publish what
    /// changed. Returns whether time alone can change the next pass's answer:
    /// a pane has an agent, or something could not be read.
    async fn pass(&self) -> bool {
        let Some(views) = pane_views(&self.host).await else {
            return true;
        };
        let jobs_changed = {
            let Ok(mut tracker) = self.tracker.lock() else {
                return true;
            };
            tracker.set_views(views);
            tracker.foregrounds_changed()
        };
        if jobs_changed {
            self.list_jobs().await;
        }
        let screens = {
            let Ok(tracker) = self.tracker.lock() else {
                return true;
            };
            tracker.screens_to_read()
        };
        for (session_id, pane_id) in screens {
            let Some((revision, text)) = screen_text(&self.host, session_id, pane_id).await else {
                continue;
            };
            let Ok(mut tracker) = self.tracker.lock() else {
                return true;
            };
            let rules = tracker
                .agent(pane_id)
                .and_then(|agent| self.knowledge.rules_for(agent));
            tracker.apply_screen(pane_id, revision, &text, rules, now_ms());
        }
        let Ok(mut tracker) = self.tracker.lock() else {
            return true;
        };
        tracker.settle(now_ms(), |agent| self.knowledge.rules_for(agent));
        let panes = tracker.snapshot();
        let timed = tracker.follows_time();
        if !tracker.changed(&panes) {
            return timed;
        }
        drop(tracker);
        let snapshot = AgentSnapshot {
            panes,
            revision: REVISION.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1,
        };
        if let Err(error) = self
            .events
            .publish_state(&agent_states::STATE_KIND, snapshot)
        {
            switchy_log::warn!(%error, "cannot publish agent states");
        }
        timed
    }
}

/// Every pane's retained signals.
async fn pane_views(host: &PluginHostServices) -> Option<Vec<tracker::PaneView>> {
    let panes = api_pane_state::v1::Client::remote(host.clone())
        .list_pane_signals()
        .await
        .map_err(|error| switchy_log::debug!(%error, "cannot list pane signals"))
        .ok()?
        .ok()?;
    Some(
        panes
            .into_iter()
            .map(|pane| tracker::PaneView {
                session_id: pane.session_id,
                pane_id: pane.pane_id,
                title: pane.title,
                progress: pane.progress,
                last_notification: pane.last_notification,
                report: pane.report.map(|report| tracker::Report {
                    state: report.state,
                    agent: report.agent,
                    message: report.message,
                }),
                reports: pane.reports,
                screen_revision: pane.screen_revision,
                foreground_revision: pane.foreground_revision,
            })
            .collect(),
    )
}

async fn receive<E: Send + Sync>(
    receiver: &mut Option<switchy_async::sync::broadcast::Receiver<Arc<E>>>,
) -> Result<Arc<E>, switchy_async::sync::broadcast::error::RecvError> {
    match receiver {
        Some(receiver) => receiver.recv().await,
        None => std::future::pending().await,
    }
}

async fn foreground_jobs(host: &PluginHostServices) -> Option<Vec<tracker::Job>> {
    let jobs = api_pane_state::v1::Client::remote(host.clone())
        .list_foreground_jobs()
        .await
        .map_err(|error| switchy_log::debug!(%error, "cannot list foreground jobs"))
        .ok()?
        .ok()?;
    Some(
        jobs.into_iter()
            .map(|job| tracker::Job {
                session_id: job.session_id,
                pane_id: job.pane_id,
                process_group_id: job.process_group_id,
                commands: job.commands,
                known: job.observation
                    == bmux_pane_runtime_plugin_api::pane_runtime_state::ForegroundObservation::Known,
            })
            .collect(),
    )
}

async fn screen_text(
    host: &PluginHostServices,
    session_id: switchy_uuid::Uuid,
    pane_id: switchy_uuid::Uuid,
) -> Option<(u64, String)> {
    api_pane_state::v1::Client::remote(host.clone())
        .pane_screen_text(session_id, pane_id)
        .await
        .ok()?
        .ok()
        .map(|screen| (screen.revision, screen.text))
}

fn positional(arguments: &[String], index: usize) -> Option<String> {
    let mut skip_value = false;
    arguments
        .iter()
        .filter(|argument| {
            if std::mem::take(&mut skip_value) {
                return false;
            }
            if argument.starts_with("--") {
                skip_value = !argument.contains('=');
                return false;
            }
            true
        })
        .nth(index)
        .cloned()
}

fn option(arguments: &[String], name: &str) -> Option<String> {
    let flag = format!("--{name}");
    let prefix = format!("--{name}=");
    arguments.iter().enumerate().find_map(|(index, argument)| {
        if *argument == flag {
            arguments.get(index + 1).cloned()
        } else {
            argument.strip_prefix(&prefix).map(str::to_string)
        }
    })
}

/// `bmux agents report <state> [--agent NAME] [--message TEXT]`: write the
/// pane's authenticated report to the terminal this runs in.
fn report(arguments: &[String]) -> Result<i32, PluginCommandError> {
    let state = positional(arguments, 0)
        .ok_or_else(|| PluginCommandError::invalid_arguments("name a state"))?;
    if !matches!(state.as_str(), "working" | "blocked" | "idle" | "release") {
        return Err(PluginCommandError::invalid_arguments(format!(
            "unknown state `{state}`: use working, blocked, idle or release"
        )));
    }
    let marker = std::env::var("BMUX_SHELL_MARKER").map_err(|_| {
        PluginCommandError::unavailable("not inside a bmux pane (BMUX_SHELL_MARKER is not set)")
    })?;
    let sequence = report_sequence(
        &marker,
        &state,
        option(arguments, "agent").as_deref(),
        option(arguments, "message").as_deref(),
    );
    let mut terminal = std::fs::OpenOptions::new()
        .write(true)
        .open(if cfg!(windows) { "CONOUT$" } else { "/dev/tty" })
        .map_err(|error| {
            PluginCommandError::unavailable(format!("no terminal to report to: {error}"))
        })?;
    terminal
        .write_all(sequence.as_bytes())
        .and_then(|()| terminal.flush())
        .map_err(|error| PluginCommandError::failed(error.to_string()))?;
    Ok(EXIT_OK)
}

/// `OSC 633;bmux;<marker>;agent;<state>;<base64 agent>;<base64 message>`.
fn report_sequence(
    marker: &str,
    state: &str,
    agent: Option<&str>,
    message: Option<&str>,
) -> String {
    format!(
        "\x1b]633;bmux;{marker};agent;{state};{};{}\x07",
        agent.map_or_default(base64),
        message.map_or_default(base64)
    )
}

fn base64(text: &str) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let triple = chunk.iter().enumerate().fold(0_u32, |acc, (index, byte)| {
            acc | (u32::from(*byte) << (16 - 8 * index))
        });
        for index in 0..4 {
            if index <= chunk.len() {
                out.push(char::from(
                    ALPHABET[((triple >> (18 - 6 * index)) & 0x3f) as usize],
                ));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// `bmux agents status [--json]`.
async fn status(cx: &Call, context: &NativeCommandContext) -> Result<i32, PluginCommandError> {
    let host = cx.require_host("status")?.clone();
    let snapshot = bmux_agents_plugin_api::agents_state::v1::Client::remote(host)
        .list_agents()
        .await
        .map_err(|error| PluginCommandError::unavailable(format!("agents unavailable: {error}")))?;
    if context
        .arguments
        .iter()
        .any(|argument| argument == "--json")
    {
        let json = serde_json::to_string_pretty(&snapshot)
            .map_err(|error| PluginCommandError::failed(error.to_string()))?;
        println!("{json}");
        return Ok(EXIT_OK);
    }
    if snapshot.panes.is_empty() {
        println!("no agents running");
        return Ok(EXIT_OK);
    }
    let now = now_ms();
    for pane in snapshot.panes {
        let state = match pane.state {
            AgentState::Idle => "idle",
            AgentState::Working => "working",
            AgentState::Blocked => "blocked",
        };
        let source = match (pane.source, pane.rule.as_deref()) {
            (AgentSource::Report, _) => "reported".to_string(),
            (AgentSource::Screen, Some(rule)) => format!("screen rule {rule}"),
            (AgentSource::Screen, None) => "screen".to_string(),
            (AgentSource::Activity, _) => "output activity".to_string(),
        };
        let age = now.saturating_sub(pane.changed_at_ms) / 1000;
        print!(
            "{}\t{}\t{state} for {age}s\t({source})",
            pane.pane_id, pane.agent
        );
        if let Some(message) = pane.message {
            print!("\t{message}");
        }
        println!();
    }
    Ok(EXIT_OK)
}

bmux_plugin_sdk::plugin!(AgentsPlugin);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_name_extra_agents_and_refuse_unknown_keys() {
        assert_eq!(
            Settings::parse(None).unwrap(),
            Settings {
                screen_rules: true,
                ..Settings::default()
            }
        );
        let value =
            bmux_toml::from_str::<bmux_toml::Value>("agents = ['mybot']\nscreen_rules = false")
                .unwrap();
        assert_eq!(
            Settings::parse(Some(&value)).unwrap(),
            Settings {
                agents: vec!["mybot".into()],
                screen_rules: false,
                ..Settings::default()
            }
        );
        let value = bmux_toml::from_str::<bmux_toml::Value>("aliases = { claude = 3 }").unwrap();
        assert!(
            Settings::parse(Some(&value))
                .unwrap_err()
                .contains("aliases")
        );
        let value = bmux_toml::from_str::<bmux_toml::Value>("agent = ['typo']").unwrap();
        assert!(Settings::parse(Some(&value)).unwrap_err().contains("agent"));
    }

    #[test]
    fn user_rules_replace_bundled_ones_and_add_agents() {
        let dir = switchy_fs::standard::temp_dir::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("agents")).unwrap();
        std::fs::write(
            dir.path().join("agents/mine.toml"),
            "id = 'mine'\naliases = ['my-agent']\n[[rules]]\nid = 'busy'\nstate = 'working'\ncontains = ['busy']",
        )
        .unwrap();
        std::fs::write(dir.path().join("agents/broken.toml"), "nonsense").unwrap();
        let knowledge = Knowledge::load(&Settings::parse(None).unwrap(), &[dir.path().into()]);
        assert!(knowledge.rules_for("claude").is_some());
        assert!(knowledge.rules_for("mine").is_some());
        assert_eq!(
            knowledge
                .catalog
                .identify(&["my-agent --go".into()])
                .as_deref(),
            Some("mine")
        );
        assert_eq!(
            knowledge.catalog.identify(&["aider".into()]).as_deref(),
            Some("aider")
        );
        let off = Settings {
            screen_rules: false,
            ..Settings::default()
        };
        assert!(Knowledge::load(&off, &[]).rules_for("claude").is_none());
    }

    #[test]
    fn bundled_bcode_rules_recognize_path_and_development_launches() {
        let knowledge = Knowledge::load(&Settings::parse(None).unwrap(), &[]);
        assert!(knowledge.rules_for("bcode").is_some());
        for command in [
            "bcode",
            "/home/me/GitHub/bcode/target/aarch64-apple-darwin/release/bcode",
        ] {
            assert_eq!(
                knowledge
                    .catalog
                    .identify(&[command.to_string()])
                    .as_deref(),
                Some("bcode")
            );
        }
    }

    #[test]
    fn configured_aliases_name_agents_with_or_without_rules() {
        let value = bmux_toml::from_str::<bmux_toml::Value>(
            "[aliases]\nclaude = ['work-claude', '/opt/ai/bin/run-agent']\nmybot = ['mb']",
        )
        .unwrap();
        let settings = Settings::parse(Some(&value)).unwrap();
        let knowledge = Knowledge::load(&settings, &[]);
        let identify = |command: &str| knowledge.catalog.identify(&[command.to_string()]);
        // A rule-backed agent keeps its screen rules under its other names.
        assert_eq!(identify("work-claude --resume").as_deref(), Some("claude"));
        assert_eq!(identify("/opt/ai/bin/run-agent").as_deref(), Some("claude"));
        assert!(knowledge.rules_for("claude").is_some());
        // Any other id is an agent without rules.
        assert_eq!(identify("mb").as_deref(), Some("mybot"));
        assert!(knowledge.rules_for("mybot").is_none());
        assert_eq!(identify("/usr/bin/run-agent"), None);
    }

    #[test]
    fn alias_patterns_match_whole_command_lines() {
        let value = bmux_toml::from_str::<bmux_toml::Value>(
            r"aliases = { claude = [{ regex = '^/nix/store/[^/]+-claude-code[^/]*/bin/' }, 'cc'], helper = [{ regex = '\bagent-runner\b.*--model' }] }",
        )
        .unwrap();
        let settings = Settings::parse(Some(&value)).unwrap();
        let knowledge = Knowledge::load(&settings, &[]);
        let identify = |command: &str| knowledge.catalog.identify(&[command.to_string()]);
        assert_eq!(
            identify("/nix/store/abc-claude-code-2.1/bin/launcher --resume").as_deref(),
            Some("claude")
        );
        assert_eq!(identify("cc").as_deref(), Some("claude"));
        assert_eq!(
            identify("python3 /srv/agent-runner.py --model big").as_deref(),
            Some("helper")
        );
        assert_eq!(identify("python3 /srv/agent-runner.py"), None);
        // A later process of the job can match too.
        assert_eq!(
            knowledge
                .catalog
                .identify(&["tee log".into(), "/srv/agent-runner --model x".into()])
                .as_deref(),
            Some("helper")
        );

        for (source, error) in [
            ("aliases = { claude = [{ regex = '(' }] }", "invalid regex"),
            ("aliases = { claude = [{ pattern = 'x' }] }", "aliases"),
            (
                "aliases = { claude = [{ regex = 'x', other = 1 }] }",
                "aliases",
            ),
        ] {
            let value = bmux_toml::from_str::<bmux_toml::Value>(source).unwrap();
            let message = Settings::parse(Some(&value)).unwrap_err();
            assert!(message.contains(error), "{source}: {message}");
        }
    }

    #[test]
    fn reports_are_marked_osc_sequences() {
        assert_eq!(
            report_sequence("tok", "blocked", Some("claude"), Some("approve?")),
            "\x1b]633;bmux;tok;agent;blocked;Y2xhdWRl;YXBwcm92ZT8=\x07"
        );
        assert_eq!(
            report_sequence("tok", "idle", None, None),
            "\x1b]633;bmux;tok;agent;idle;;\x07"
        );
        assert_eq!(base64("ab"), "YWI=");
        assert_eq!(base64("a"), "YQ==");
        assert_eq!(base64(""), "");
    }

    #[test]
    fn arguments_separate_positionals_from_options() {
        let arguments = [
            "--agent".to_string(),
            "x".into(),
            "working".into(),
            "--message=hi".into(),
        ];
        assert_eq!(positional(&arguments, 0).as_deref(), Some("working"));
        assert_eq!(option(&arguments, "agent").as_deref(), Some("x"));
        assert_eq!(option(&arguments, "message").as_deref(), Some("hi"));
    }
}
