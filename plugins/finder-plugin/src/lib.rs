#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

/// Plugin declaration generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::schema! {
        source: "bpdl/finder-plugin.bpdl",
        manifest: true,
    }
}

use bmux_contexts_plugin_api::{contexts_state, contexts_visits_v1};
use bmux_plugin::{action_dispatch, prompt};
use bmux_plugin_sdk::author::{self, Activation, Call, Deactivation, Declarations, Plugin};
use bmux_plugin_sdk::prelude::*;
use bmux_plugin_sdk::prompt::{PromptOrderedMatchMode, PromptSearchOrder};
use bmux_plugin_sdk::rt;
use bmux_plugin_sdk::{
    PluginHostServices, PromptOption, PromptRequest, PromptResponse, PromptSearchMatchMode,
    PromptValue,
};
use bmux_tabs_plugin_api::tabs_list::TabListEntry;
use bmux_tabs_plugin_api::{tabs_catalog_v1, tabs_personal_attachment, tabs_personal_views};
use bmux_workspaces_plugin_api::whole_sessions_state_v1::{self, SessionSummary};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use switchy_log::warn;
use switchy_thread::sync::atomic::{AtomicBool, Ordering};
use switchy_uuid::Uuid;

const DEFAULT_ENTRY_FORMAT: &str = "{workspace}/{tab}";

#[derive(Default)]
pub struct FinderPlugin {
    binding: bmux_plugin::activation_ports::ActivationPorts,
    tasks: FinderTasks,
}

/// A finder is open from prompt submission until its response is delivered,
/// not until its response task exits: the task's follow-up switch dispatch
/// must never keep a later invocation (made after that switch) closed.
#[derive(Default)]
struct FinderTasks {
    open: Arc<AtomicBool>,
    running: switchy_thread::sync::Mutex<Vec<rt::JoinHandle<()>>>,
}

/// Releases the open finder when its response is delivered or its task drops.
struct OpenFinder(Arc<AtomicBool>);

impl Drop for OpenFinder {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Drop for FinderPlugin {
    fn drop(&mut self) {
        if let Ok(running) = self.tasks.running.get_mut() {
            for task in running.drain(..) {
                task.abort();
            }
        }
    }
}

impl FinderPlugin {
    /// Supply ports for one subsequent scoped activation; no channels are live
    /// until `PluginInstance::activate` binds that activation.
    #[must_use]
    pub fn with_ports(
        prompt: prompt::PromptPort,
        actions: action_dispatch::ActionDispatchPort,
    ) -> Self {
        Self {
            binding: bmux_plugin::activation_ports::ActivationPorts::fixed(prompt, actions),
            tasks: FinderTasks::default(),
        }
    }

    async fn open_finder(
        &self,
        cx: &Call,
        context: &NativeCommandContext,
        mode: FinderMode,
    ) -> Result<i32, PluginCommandError> {
        let (prompt, actions) = self.binding.ports()?;
        let host = cx.require_host(&context.command)?;
        show_finder(host, context, &self.tasks, &prompt, actions, mode).await
    }

    async fn open_sessions(
        &self,
        cx: &Call,
        context: &NativeCommandContext,
    ) -> Result<i32, PluginCommandError> {
        let (prompt, actions) = self.binding.ports()?;
        let host = cx.require_host(&context.command)?;
        show_sessions(host, &self.tasks, prompt, actions).await
    }

    async fn open_views(
        &self,
        cx: &Call,
        context: &NativeCommandContext,
    ) -> Result<i32, PluginCommandError> {
        let (prompt, actions) = self.binding.ports()?;
        let host = cx.require_host(&context.command)?;
        show_views(host, &self.tasks, prompt, actions).await
    }
}

/// Response tasks run on plug-rt, which needs the host runtime.
fn require_runtime() -> Result<(), PluginCommandError> {
    if rt::runtime_available() {
        Ok(())
    } else {
        Err(PluginCommandError::unavailable(
            "finder requires a frontend async runtime",
        ))
    }
}

/// What the finder is opened for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FinderMode {
    /// `show`: discover any tab and switch to it, adding it to this
    /// attachment's view first when it is not in it.
    Open,
    /// `add-to-view`: add a tab that is not in the view, without switching.
    AddToView,
}

/// Which tabs this attachment's personal view holds.
///
/// A workspace the view has not arranged yet counts as holding all of its
/// tabs: the view is seeded with them when the attachment first visits it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ViewMembership {
    arranged: BTreeSet<Uuid>,
    members: BTreeSet<Uuid>,
    /// The view's personal labels of its member tabs.
    labels: BTreeMap<Uuid, String>,
}

impl ViewMembership {
    fn contains(&self, tab: &TabListEntry) -> bool {
        !self.arranged.contains(&tab.workspace_id) || self.members.contains(&tab.id)
    }

    fn label(&self, tab: Uuid) -> Option<&str> {
        self.labels.get(&tab).map(String::as_str)
    }
}

/// The invoking attachment's view membership, or `None` when it has no
/// personal view (no attachment or principal, or a tabs plugin without
/// personal views); the finder then works on shared tabs alone.
async fn load_view(host: &PluginHostServices) -> Option<ViewMembership> {
    let binding = tabs_personal_attachment::v1::Client::remote(host.clone())
        .current_binding()
        .await
        .ok()?
        .ok()?;
    let view = tabs_personal_views::v1::Client::remote(host.clone())
        .get_view(binding.view_id)
        .await
        .ok()?
        .ok()?;
    let arranged = view
        .workspaces
        .iter()
        .filter(|arrangement| arrangement.initialized);
    Some(ViewMembership {
        arranged: arranged
            .clone()
            .map(|arrangement| arrangement.workspace_id)
            .collect(),
        members: arranged
            .clone()
            .flat_map(|arrangement| &arrangement.members)
            .map(|member| member.context_id)
            .collect(),
        labels: arranged
            .flat_map(|arrangement| &arrangement.members)
            .filter_map(|member| Some((member.context_id, member.label.clone()?)))
            .collect(),
    })
}

/// The action a chosen tab dispatches. Opening and adding go through the
/// tabs plugin, which owns the view; without a view the finder switches
/// through the workspaces authority as before personal views.
fn finder_action(mode: FinderMode, view: bool, context_id: Uuid) -> String {
    match (mode, view) {
        (FinderMode::Open, true) => format!("plugin:bmux.tabs:open-tab {context_id}"),
        (FinderMode::Open, false) => format!("plugin:bmux.workspaces:activate-tab {context_id}"),
        (FinderMode::AddToView, _) => format!("plugin:bmux.tabs:add-tab-to-view {context_id}"),
    }
}

/// The view picker's choice that creates an empty view.
const NEW_EMPTY_VIEW: &str = "new:empty";
/// The view picker's choice that creates a copy of the current view.
const NEW_COPIED_VIEW: &str = "new:copy";

/// An action argument quoted for the action parser's shell-style splitting.
fn quote_argument(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// The view picker's options: every view of the caller's owner (marking the
/// current and the default one), then the two ways to create a view.
fn view_options(
    views: &[bmux_tabs_plugin_api::tabs_personal_views::PersonalViewSummary],
    current: Option<Uuid>,
) -> Vec<PromptOption> {
    views
        .iter()
        .map(|view| {
            let marks: Vec<&str> = [
                (current == Some(view.view_id)).then_some("current"),
                view.is_default.then_some("default"),
            ]
            .into_iter()
            .flatten()
            .collect();
            PromptOption::new(view.view_id.to_string(), view.name.clone()).detail(
                if marks.is_empty() {
                    "tab view".to_string()
                } else {
                    format!("tab view · {}", marks.join(" · "))
                },
            )
        })
        .chain([
            PromptOption::new(NEW_EMPTY_VIEW, "New empty view…")
                .detail("create a view with no tabs and switch to it"),
            PromptOption::new(NEW_COPIED_VIEW, "New view from this one…")
                .detail("copy this view's tabs, order and labels, and switch to it"),
        ])
        .collect()
}

/// The action a view picker choice dispatches, once a new view is named.
fn view_action(choice: &str, name: Option<&str>) -> Option<String> {
    match (choice, name) {
        (NEW_EMPTY_VIEW, Some(name)) => Some(format!(
            "plugin:bmux.tabs:create-view {}",
            quote_argument(name)
        )),
        (NEW_COPIED_VIEW, Some(name)) => Some(format!(
            "plugin:bmux.tabs:create-view {} --copy",
            quote_argument(name)
        )),
        (NEW_EMPTY_VIEW | NEW_COPIED_VIEW, None) => None,
        (view, _) => Uuid::parse_str(view)
            .ok()
            .map(|view| format!("plugin:bmux.tabs:switch-view {view}")),
    }
}

/// The view picker: a searchable list of the caller's tab views. Choosing
/// one switches this attachment to it; the two "New …" choices ask for a
/// name, then create the view and switch to it.
async fn show_views(
    host: &PluginHostServices,
    tasks: &FinderTasks,
    prompt: prompt::PromptPort,
    actions: action_dispatch::ActionDispatchPort,
) -> Result<i32, PluginCommandError> {
    require_runtime()?;
    let current = tabs_personal_attachment::v1::Client::remote(host.clone())
        .current_binding()
        .await
        .ok()
        .and_then(Result::ok)
        .map(|binding| binding.view_id)
        .ok_or_else(|| {
            PluginCommandError::unavailable("this attachment has no personal tab view")
        })?;
    let views = tabs_personal_views::v1::Client::remote(host.clone())
        .list_views()
        .await
        .map_err(|error| {
            PluginCommandError::unavailable(format!("tab views unavailable: {error}"))
        })?
        .map_err(|error| {
            PluginCommandError::unavailable(format!("tab views unavailable: {error:?}"))
        })?;
    let request = PromptRequest::search_select("Tab Views", view_options(&views, Some(current)))
        .width_range(60, 60)
        .max_height(20)
        .message("Switch this attachment to another tab view")
        .submit_label("Switch")
        .search_placeholder("Search views");
    let mut running = tasks
        .running
        .lock()
        .map_err(|_| PluginCommandError::unavailable("finder task owner requires recovery"))?;
    running.retain(|task| !task.is_finished());
    if tasks.open.swap(true, Ordering::AcqRel) {
        return Err(PluginCommandError::unavailable("finder is already open"));
    }
    let open = OpenFinder(tasks.open.clone());
    let (response, acting) = prompt.submit_acting(request).map_err(|error| {
        PluginCommandError::unavailable(format!("finder prompt unavailable: {error}"))
    })?;
    running.push(rt::spawn_named("finder-views", async move {
        let _acting = acting;
        let Ok(PromptResponse::Submitted(PromptValue::Single(choice))) = response.await else {
            return;
        };
        let name = if choice == NEW_EMPTY_VIEW || choice == NEW_COPIED_VIEW {
            let named = prompt
                .request(
                    PromptRequest::text_input("New Tab View")
                        .message("Name the new tab view")
                        .input_placeholder("view name")
                        .input_required(true)
                        .submit_label("Create"),
                )
                .await;
            match named {
                Ok(PromptResponse::Submitted(PromptValue::Text(name)))
                    if !name.trim().is_empty() =>
                {
                    Some(name.trim().to_string())
                }
                _ => return,
            }
        } else {
            None
        };
        drop(open);
        if let Some(action) = view_action(&choice, name.as_deref())
            && let Err(error) = actions.dispatch(&action)
        {
            warn!(%error, "finder: tab view switch failed");
        }
    }));
    drop(running);
    Ok(EXIT_OK)
}

/// The session the caller is in; `None` where nobody tells.
async fn current_session(host: &PluginHostServices) -> Option<SessionSummary> {
    let sessions = whole_sessions_state_v1::v1::Client::remote(host.clone())
        .list_sessions()
        .await
        .ok()?
        .ok()?;
    sessions.into_iter().find(|session| session.active)
}

/// The choice that makes a new session.
const NEW_SESSION: &str = "new-session";

/// The sessions to go to, those used last first and the caller's own after
/// them, then a new one. One without a tab is nothing to go to. `used` has the
/// tabs as they were used, the last one first.
fn session_options(sessions: &[SessionSummary], used: &[Uuid]) -> Vec<PromptOption> {
    let counted = |count: usize, one: &str| match count {
        1 => format!("1 {one}"),
        count => format!("{count} {one}s"),
    };
    let mut sessions: Vec<_> = sessions
        .iter()
        .filter(|session| !session.tab_ids.is_empty())
        .collect();
    sessions.sort_by_key(|session| {
        let latest = used.iter().position(|tab| session.tab_ids.contains(tab));
        (session.active, latest.unwrap_or(usize::MAX))
    });
    sessions
        .into_iter()
        .map(|session| {
            let mut detail = vec![
                counted(session.workspace_ids.len(), "workspace"),
                counted(session.tab_ids.len(), "tab"),
            ];
            if session.active {
                detail.push("you are here".into());
            }
            PromptOption::new(session.id.to_string(), session.label.clone())
                .detail(detail.join(" · "))
        })
        .chain([PromptOption::new(NEW_SESSION, "New session…")
            .detail("an empty one, beside those that run")])
        .collect()
}

/// The action a session picker choice dispatches; a new one may stay unnamed.
fn session_action(choice: &str, name: &str) -> Option<String> {
    if choice == NEW_SESSION {
        return Some(if name.is_empty() {
            "plugin:bmux.workspaces:new-session".to_string()
        } else {
            format!(
                "plugin:bmux.workspaces:new-session --name {}",
                quote_argument(name)
            )
        });
    }
    let session = Uuid::parse_str(choice).ok()?;
    Some(format!("plugin:bmux.workspaces:switch-session {session}"))
}

/// The session picker: a searchable list of the server's sessions. Choosing
/// one goes to the tab used last in it.
async fn show_sessions(
    host: &PluginHostServices,
    tasks: &FinderTasks,
    prompt: prompt::PromptPort,
    actions: action_dispatch::ActionDispatchPort,
) -> Result<i32, PluginCommandError> {
    require_runtime()?;
    let unavailable =
        |error: String| PluginCommandError::unavailable(format!("sessions unavailable: {error}"));
    let sessions = whole_sessions_state_v1::v1::Client::remote(host.clone())
        .list_sessions()
        .await
        .map_err(|error| unavailable(error.to_string()))?
        .map_err(|error| unavailable(format!("{error:?}")))?;
    let used = contexts_state::v1::Client::remote(host.clone())
        .list_contexts()
        .await
        .map_err(|error| unavailable(error.to_string()))?;
    let used: Vec<Uuid> = used.iter().map(|tab| tab.id).collect();
    let request = PromptRequest::search_select("Sessions", session_options(&sessions, &used))
        .width_range(60, 60)
        .max_height(20)
        .message("Go to another session, with all its workspaces and tabs")
        .submit_label("Go")
        .search_placeholder("Search sessions");
    let mut running = tasks
        .running
        .lock()
        .map_err(|_| PluginCommandError::unavailable("finder task owner requires recovery"))?;
    running.retain(|task| !task.is_finished());
    if tasks.open.swap(true, Ordering::AcqRel) {
        return Err(PluginCommandError::unavailable("finder is already open"));
    }
    let open = OpenFinder(tasks.open.clone());
    let (response, acting) = prompt.submit_acting(request).map_err(|error| {
        PluginCommandError::unavailable(format!("finder prompt unavailable: {error}"))
    })?;
    running.push(rt::spawn_named("finder-sessions", async move {
        // What is typed after the answer goes to the session it picks.
        let _acting = acting;
        let Ok(PromptResponse::Submitted(PromptValue::Single(choice))) = response.await else {
            return;
        };
        let (name, _acting) = if choice == NEW_SESSION {
            let named = prompt
                .request_acting(
                    PromptRequest::text_input("New Session")
                        .message("Name the new session, or leave it empty")
                        .input_placeholder("session name")
                        .submit_label("Create"),
                )
                .await;
            let Ok((PromptResponse::Submitted(PromptValue::Text(name)), acting)) = named else {
                return;
            };
            (name.trim().to_string(), Some(acting))
        } else {
            (String::new(), None)
        };
        drop(open);
        if let Some(action) = session_action(&choice, &name)
            && let Err(error) = actions.dispatch(&action)
        {
            warn!(%error, "finder: session switch failed");
        }
    }));
    drop(running);
    Ok(EXIT_OK)
}

// Commands may run outside the process owning the reactive catalog. Query
// the provider so discovery also reflects the invoking client's selection.
async fn load_windows(host: &PluginHostServices) -> Result<Vec<TabListEntry>, PluginCommandError> {
    let tabs = tabs_catalog_v1::v1::Client::remote(host.clone())
        .list_tabs()
        .await
        .map_err(|error| PluginCommandError::unavailable(format!("tab list unavailable: {error}")))?
        .map_err(PluginCommandError::unavailable)?;
    tabs.into_iter()
        .map(|tab| {
            Ok(TabListEntry {
                id: Uuid::parse_str(&tab.id).map_err(|error| {
                    PluginCommandError::failed(format!("invalid tab ID: {error}"))
                })?,
                name: tab.name,
                active: tab.active,
                workspace: tab.workspace,
                workspace_id: tab.workspace_id,
            })
        })
        .collect()
}

#[allow(clippy::too_many_lines)] // One prompt request assembled from settings, catalog, view and visits.
async fn show_finder(
    host: &PluginHostServices,
    context: &NativeCommandContext,
    tasks: &FinderTasks,
    prompt: &prompt::PromptPort,
    actions: action_dispatch::ActionDispatchPort,
    mode: FinderMode,
) -> Result<i32, PluginCommandError> {
    require_runtime()?;
    let _workspace_contract = bmux_workspaces_plugin_api::workspaces_state::INTERFACE_ID.as_str();
    let settings =
        FinderSettings::parse(context.settings.as_ref()).map_err(PluginCommandError::failed)?;
    let mut tabs = load_windows(host).await?;
    if settings.scope != FinderScope::AllSessions
        && let Some(own) = current_session(host).await
    {
        tabs.retain(|tab| own.workspace_ids.contains(&tab.workspace_id));
    }
    let active_workspace_id = tabs
        .iter()
        .find(|tab| tab.active)
        .map(|tab| tab.workspace_id);
    let view = load_view(host).await;
    if mode == FinderMode::AddToView && view.is_none() {
        return Err(PluginCommandError::unavailable(
            "this attachment has no personal tab view to add to",
        ));
    }
    let mut entries = build_entries(&tabs, &settings, active_workspace_id, view.as_ref());
    if mode == FinderMode::AddToView {
        entries.retain(|entry| entry.in_view == Some(false));
    }
    if entries.is_empty() {
        warn!("finder: no tabs available");
        return Ok(EXIT_OK);
    }
    let visits = if settings.sort_order == SortOrder::LastVisited
        || settings.filtered_sort_order == FilteredSortOrder::Order(SortOrder::LastVisited)
    {
        contexts_visits_v1::v1::Client::remote(host.clone())
            .list_visits()
            .await
            .map_err(|error| {
                PluginCommandError::unavailable(format!("visit history unavailable: {error}"))
            })?
            .map_err(PluginCommandError::unavailable)?
    } else {
        Vec::new()
    };
    let options = ordered_options(&entries, &tabs, &visits, &settings);
    let (title, submit) = match mode {
        FinderMode::Open => ("Find Tab", "Switch"),
        FinderMode::AddToView => ("Add Tab to View", "Add"),
    };
    let request = PromptRequest::search_select(title, options)
        .width_range(90, 90)
        .max_height(30)
        .message(settings.message())
        .submit_label(submit)
        .search_match_mode(PromptSearchMatchMode::OrderedV1 {
            matching: match settings.match_mode {
                MatchMode::Fuzzy => PromptOrderedMatchMode::Fuzzy,
                MatchMode::Prefix => PromptOrderedMatchMode::Prefix,
                MatchMode::Substring => PromptOrderedMatchMode::Substring,
            },
            relevance: settings.filtered_sort_order == FilteredSortOrder::Relevance,
        })
        .search_wrap_selection(settings.wrap_selection)
        .search_placeholder("Search workspace or tab");
    let mut running = tasks
        .running
        .lock()
        .map_err(|_| PluginCommandError::unavailable("finder task owner requires recovery"))?;
    running.retain(|task| !task.is_finished());
    if tasks.open.swap(true, Ordering::AcqRel) {
        return Err(PluginCommandError::unavailable("finder is already open"));
    }
    // Dropped on a failed submission, so the finder never stays open unused.
    let open = OpenFinder(tasks.open.clone());
    let (response, acting) = prompt.submit_acting(request).map_err(|error| {
        PluginCommandError::unavailable(format!("finder prompt unavailable: {error}"))
    })?;
    let action = move |context_id| finder_action(mode, view.is_some(), context_id);
    running.push(rt::spawn_named("finder", async move {
        // What is typed after the answer goes to the tab it picks.
        let _acting = acting;
        handle_response(entries, response, actions, open, action).await;
    }));
    drop(running);
    Ok(EXIT_OK)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FinderScope {
    /// Every tab of the server.
    AllSessions,
    /// Every one of the session one is in.
    AllWorkspaces,
    CurrentWorkspace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MatchMode {
    Fuzzy,
    Prefix,
    Substring,
}

impl From<MatchMode> for PromptSearchMatchMode {
    fn from(value: MatchMode) -> Self {
        match value {
            MatchMode::Fuzzy => Self::Fuzzy,
            MatchMode::Prefix => Self::Prefix,
            MatchMode::Substring => Self::Substring,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SortOrder {
    LastVisited,
    WorkspaceTab,
    Alphabetical,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FilteredSortOrder {
    Inherit,
    Relevance,
    Order(SortOrder),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CurrentTab {
    Hidden,
    Last,
    InOrder,
}

fn parse_sort(value: &str) -> Result<SortOrder, String> {
    match value {
        "last_visited" => Ok(SortOrder::LastVisited),
        "workspace_tab" => Ok(SortOrder::WorkspaceTab),
        "alphabetical" => Ok(SortOrder::Alphabetical),
        _ => Err(format!("invalid finder sort order '{value}'")),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FinderSettings {
    scope: FinderScope,
    include_workspace_name: bool,
    match_mode: MatchMode,
    entry_format: String,
    sort_order: SortOrder,
    filtered_sort_order: FilteredSortOrder,
    current_tab: CurrentTab,
    wrap_selection: bool,
}

impl Default for FinderSettings {
    fn default() -> Self {
        Self {
            scope: FinderScope::AllWorkspaces,
            include_workspace_name: true,
            match_mode: MatchMode::Fuzzy,
            entry_format: DEFAULT_ENTRY_FORMAT.to_string(),
            sort_order: SortOrder::LastVisited,
            filtered_sort_order: FilteredSortOrder::Relevance,
            current_tab: CurrentTab::Hidden,
            wrap_selection: true,
        }
    }
}

impl FinderSettings {
    fn parse(settings: Option<&bmux_toml::Value>) -> Result<Self, String> {
        let Some(settings) = settings else {
            return Ok(Self::default());
        };
        let Some(table) = settings.as_table() else {
            return Err("finder settings must be a table".to_string());
        };
        let scope = match table.get("scope").and_then(bmux_toml::Value::as_str) {
            None | Some("all_workspaces") => FinderScope::AllWorkspaces,
            Some("all_sessions") => FinderScope::AllSessions,
            Some("current_workspace") => FinderScope::CurrentWorkspace,
            Some(other) => {
                return Err(format!(
                    "invalid finder scope '{other}' (expected all_sessions, all_workspaces or current_workspace)"
                ));
            }
        };
        let include_workspace_name =
            table
                .get("include_workspace_name")
                .map_or(Ok(true), |value| {
                    value.as_bool().ok_or_else(|| {
                        "invalid include_workspace_name value (expected boolean)".to_string()
                    })
                })?;
        let match_mode = match table.get("match_mode").and_then(bmux_toml::Value::as_str) {
            None | Some("fuzzy") => MatchMode::Fuzzy,
            Some("prefix") => MatchMode::Prefix,
            Some("substring") => MatchMode::Substring,
            Some(other) => {
                return Err(format!(
                    "invalid finder match_mode '{other}' (expected fuzzy, prefix, or substring)"
                ));
            }
        };
        let entry_format = table
            .get("entry_format")
            .map_or(Ok(DEFAULT_ENTRY_FORMAT), |value| {
                value
                    .as_str()
                    .ok_or_else(|| "invalid entry_format value (expected string)".to_string())
            })?
            .to_string();
        validate_entry_format(&entry_format)?;
        let text = |key: &str, default: &str| -> Result<String, String> {
            table.get(key).map_or_else(
                || Ok(default.to_string()),
                |value| {
                    value
                        .as_str()
                        .map(str::to_string)
                        .ok_or_else(|| format!("finder {key} must be a string"))
                },
            )
        };
        let sort_order = parse_sort(&text("sort_order", "last_visited")?)?;
        let filtered_sort_order = match text("filtered_sort_order", "relevance")?.as_str() {
            "inherit" => FilteredSortOrder::Inherit,
            "relevance" => FilteredSortOrder::Relevance,
            other => FilteredSortOrder::Order(parse_sort(other)?),
        };
        let current_tab = match text("current_tab", "hidden")?.as_str() {
            "hidden" => CurrentTab::Hidden,
            "last" => CurrentTab::Last,
            "in_order" => CurrentTab::InOrder,
            other => return Err(format!("invalid finder current_tab '{other}'")),
        };
        Ok(Self {
            scope,
            include_workspace_name,
            match_mode,
            entry_format,
            sort_order,
            filtered_sort_order,
            current_tab,
            wrap_selection: table.get("wrap_selection").map_or(Ok(true), |value| {
                value
                    .as_bool()
                    .ok_or_else(|| "finder wrap_selection must be a boolean".to_string())
            })?,
        })
    }

    const fn message(&self) -> &'static str {
        match self.scope {
            FinderScope::AllSessions => "Search tabs across all sessions",
            FinderScope::AllWorkspaces => "Search tabs across all workspaces",
            FinderScope::CurrentWorkspace => "Search tabs in the current workspace",
        }
    }
}

fn ordered_options(
    entries: &[FinderEntry],
    tabs: &[TabListEntry],
    visits: &[Uuid],
    settings: &FinderSettings,
) -> Vec<PromptOption> {
    let visit_ranks: BTreeMap<_, _> = visits
        .iter()
        .enumerate()
        .map(|(rank, id)| (*id, rank))
        .collect();
    let ranks = |sort: SortOrder| {
        let mut indices: Vec<_> = (0..entries.len()).collect();
        indices.sort_by(|left, right| {
            let a = &entries[*left];
            let b = &entries[*right];
            match sort {
                SortOrder::LastVisited => visit_ranks
                    .get(&a.context_id)
                    .copied()
                    .unwrap_or(usize::MAX)
                    .cmp(
                        &visit_ranks
                            .get(&b.context_id)
                            .copied()
                            .unwrap_or(usize::MAX),
                    ),
                SortOrder::WorkspaceTab => std::cmp::Ordering::Equal,
                SortOrder::Alphabetical => a.label.cmp(&b.label),
            }
            .then_with(|| left.cmp(right))
        });
        let mut result = vec![0; entries.len()];
        for (rank, index) in indices.into_iter().enumerate() {
            result[index] = rank;
        }
        result
    };
    let initial = ranks(settings.sort_order);
    let filtered = ranks(match settings.filtered_sort_order {
        FilteredSortOrder::Order(order) => order,
        FilteredSortOrder::Inherit | FilteredSortOrder::Relevance => settings.sort_order,
    });
    let active = tabs.iter().find(|tab| tab.active).map(|tab| tab.id);
    entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            let mut option = PromptOption::new(entry.context_id.to_string(), entry.label.clone())
                .search_text(entry.search_text.clone())
                .detail(entry.detail.clone());
            option.search_primary = Some(entry.search_primary.clone());
            // Tabs in this attachment's view come first, then the other
            // shared tabs, then (when placed last) the current tab.
            option.search_order = Some(PromptSearchOrder {
                group: 2 * u8::from(
                    settings.current_tab == CurrentTab::Last && active == Some(entry.context_id),
                ) + u8::from(entry.in_view == Some(false)),
                initial: initial[index],
                filtered: filtered[index],
            });
            option
        })
        .collect()
}

fn validate_entry_format(format: &str) -> Result<(), String> {
    let remainder = format.replace("{workspace}", "").replace("{tab}", "");
    if remainder.contains('{') || remainder.contains('}') {
        return Err("invalid entry_format placeholder (supported: {workspace}, {tab})".to_string());
    }
    Ok(())
}

#[derive(Clone)]
struct FinderEntry {
    context_id: Uuid,
    label: String,
    detail: String,
    search_text: String,
    /// The name shown: this view's label of the tab, else its shared name.
    search_primary: String,
    /// Whether this attachment's view holds the tab; `None` without a view.
    in_view: Option<bool>,
}

fn build_entries(
    tabs: &[TabListEntry],
    settings: &FinderSettings,
    active_workspace_id: Option<Uuid>,
    view: Option<&ViewMembership>,
) -> Vec<FinderEntry> {
    tabs.iter()
        .filter(|tab| settings.current_tab != CurrentTab::Hidden || !tab.active)
        .filter(|tab| {
            settings.scope != FinderScope::CurrentWorkspace
                || active_workspace_id == Some(tab.workspace_id)
        })
        .map(|entry| {
            // This view's label for the tab, when it has one, shows in place
            // of the shared name; both stay searchable.
            let personal = view.and_then(|view| view.label(entry.id));
            let shown = personal.unwrap_or(&entry.name);
            let label = settings
                .entry_format
                .replace("{workspace}", &entry.workspace)
                .replace("{tab}", shown);
            let names = personal.map_or_else(
                || entry.name.clone(),
                |personal| format!("{personal} {}", entry.name),
            );
            let search_source = if settings.include_workspace_name {
                format!("{}/{names}", entry.workspace)
            } else {
                names
            };
            let in_view = view.map(|view| view.contains(entry));
            let membership = match in_view {
                Some(true) => " · in your view",
                Some(false) => " · not in your view",
                None => "",
            };
            let shared =
                personal.map_or_else(String::new, |_| format!(" (shared name {})", entry.name));
            FinderEntry {
                context_id: entry.id,
                label,
                detail: format!(
                    "workspace {} · tab {shown}{shared}{membership}",
                    entry.workspace
                ),
                search_text: search_source,
                search_primary: shown.to_string(),
                in_view,
            }
        })
        .collect()
}

async fn handle_response(
    entries: Vec<FinderEntry>,
    response: switchy_async::sync::oneshot::Receiver<PromptResponse>,
    actions: action_dispatch::ActionDispatchPort,
    open: OpenFinder,
    action: impl FnOnce(Uuid) -> String,
) {
    let response = response.await;
    // The prompt closed when it delivered this response. Release before the
    // switch dispatch so an invocation after the switch cannot be rejected.
    drop(open);
    let selected = match response {
        Ok(PromptResponse::Submitted(PromptValue::Single(value))) => value,
        Ok(
            PromptResponse::Cancelled | PromptResponse::RejectedBusy | PromptResponse::Submitted(_),
        )
        | Err(_) => return,
    };
    let Some(entry) = Uuid::parse_str(&selected)
        .ok()
        .and_then(|id| entries.iter().find(|entry| entry.context_id == id))
    else {
        warn!(selected, "finder: invalid selection");
        return;
    };
    let action = action(entry.context_id);
    if let Err(error) = actions.dispatch(&action) {
        warn!(%error, "finder: tab switch failed");
    }
}

impl declaration::Commands for FinderPlugin {
    async fn show(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        not_cancelled(cx)?;
        self.open_finder(cx, &context, FinderMode::Open).await
    }

    async fn add_to_view(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        not_cancelled(cx)?;
        self.open_finder(cx, &context, FinderMode::AddToView).await
    }

    async fn sessions(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        not_cancelled(cx)?;
        self.open_sessions(cx, &context).await
    }

    async fn views(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        not_cancelled(cx)?;
        self.open_views(cx, &context).await
    }
}

/// A cancelled invocation opens nothing.
fn not_cancelled(cx: &Call) -> author::Result<()> {
    if cx
        .cancellation()
        .is_some_and(bmux_plugin_sdk::ServiceCancellation::is_cancelled)
    {
        return Err(PluginCommandError::unavailable(
            "finder invocation cancelled",
        ));
    }
    Ok(())
}

impl Plugin for FinderPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.commands::<dyn declaration::Commands>();
    }

    fn activate(
        &self,
        cx: &mut Activation,
    ) -> impl std::future::Future<Output = author::Result<()>> + Send {
        std::future::ready(self.binding.activate(cx.lifecycle()))
    }

    async fn deactivate(&self, cx: &mut Deactivation) -> author::Result<()> {
        self.binding.close(cx.lifecycle())?;
        let running =
            std::mem::take(&mut *self.tasks.running.lock().map_err(|_| {
                PluginCommandError::unavailable("finder task owner requires recovery")
            })?);
        for task in running {
            task.abort();
            let _ = task.await;
        }
        self.binding.drained(cx.lifecycle())
    }
}

/// Define a frontend whose channels bind at activation time.
///
/// The trusted host must create both ports from the activation belonging to
/// this lifecycle context, retain its inboxes, and never select global channels.
/// # Panics
/// Panics if the embedded plugin declaration is rejected.
#[must_use]
pub fn plugin_definition_with_activation_ports(
    bind: impl Fn(
        &bmux_plugin_sdk::definition::PluginLifecycleContext,
    ) -> Result<
        (
            bmux_plugin::prompt::PromptPort,
            bmux_plugin::action_dispatch::ActionDispatchPort,
        ),
        PluginCommandError,
    > + Send
    + Sync
    + 'static,
) -> bmux_plugin_sdk::definition::PluginDefinition {
    let bind: bmux_plugin::activation_ports::Binder = std::sync::Arc::new(bind);
    bmux_plugin_sdk::author::definition::<FinderPlugin>(
        crate::declaration::PLUGIN_MANIFEST,
        crate::declaration::SERVICE_CONTRACTS,
        move |scope| {
            Ok(FinderPlugin {
                binding: bmux_plugin::activation_ports::ActivationPorts::deferred(
                    scope.clone(),
                    bind.clone(),
                ),
                tasks: FinderTasks::default(),
            })
        },
    )
    .expect("embedded plugin declaration must be valid")
}

/// Retain compatibility with the create-context injector signature.
///
/// Callers must supply the exact activation's channels. The injector now runs
/// at activation, never at creation.
#[must_use]
pub fn plugin_definition_with_ports(
    inject: impl Fn(
        bmux_plugin_sdk::definition::PluginCreateContext,
    ) -> Result<
        (
            bmux_plugin::prompt::PromptPort,
            bmux_plugin::action_dispatch::ActionDispatchPort,
        ),
        PluginCommandError,
    > + Send
    + Sync
    + 'static,
) -> bmux_plugin_sdk::definition::PluginDefinition {
    plugin_definition_with_activation_ports(move |context| inject(context.scope.clone()))
}

bmux_plugin_sdk::plugin!(
    FinderPlugin,
    create = |scope| Ok(FinderPlugin {
        binding: bmux_plugin::activation_ports::ActivationPorts::from_activation(scope.clone()),
        tasks: FinderTasks::default(),
    })
);

#[cfg(test)]
mod tests {
    #[switchy_async::test]
    async fn author_factory_does_not_bind_until_activation() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let definition = super::plugin_definition_with_activation_ports(move |_| {
            observed.fetch_add(1, Ordering::SeqCst);
            Err(bmux_plugin_sdk::PluginCommandError::unavailable(
                "selected test host has no frontend",
            ))
        });
        let instance = bmux_plugin_runtime::InstanceScope::new(
            bmux_plugin_runtime::PluginRuntimeScopeId::default(),
        );
        let owner = instance
            .begin_activation(bmux_plugin_runtime::PluginConcurrencyConfig::Concurrent)
            .unwrap();
        let scope = bmux_plugin_sdk::definition::PluginCreateContext {
            cli_command: None,
            runtime_scope: owner.runtime_id(),
            instance: owner.instance_id(),
            role: bmux_plugin_sdk::definition::ComponentRole::Frontend,
        };
        let plugin = definition.create(scope.clone()).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let lifecycle = bmux_plugin::activation_ports::lifecycle_context(scope, owner.id());
        assert!(plugin.activate(lifecycle).await.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    use super::*;

    #[switchy_async::test]
    async fn finder_dispatches_one_exact_activation_action() {
        let instance = bmux_plugin_runtime::InstanceScope::new(
            bmux_plugin_runtime::PluginRuntimeScopeId::default(),
        );
        let owner = instance
            .begin_activation(bmux_plugin_runtime::PluginConcurrencyConfig::Concurrent)
            .unwrap();
        owner.mark_active().unwrap();
        let (actions, mut received) =
            action_dispatch::ActionDispatchPort::channel(owner, 1).unwrap();
        let id = Uuid::from_u128(42);
        let (response, selection) = switchy_async::sync::oneshot::channel();
        response
            .send(PromptResponse::Submitted(PromptValue::Single(
                id.to_string(),
            )))
            .unwrap();
        handle_response(
            vec![FinderEntry {
                context_id: id,
                label: "other/tab".into(),
                detail: String::new(),
                search_text: String::new(),
                search_primary: String::new(),
                in_view: None,
            }],
            selection,
            actions.clone(),
            OpenFinder(Arc::new(AtomicBool::new(true))),
            |id| finder_action(FinderMode::Open, false, id),
        )
        .await;
        assert_eq!(
            received.recv().await.unwrap().action,
            format!("plugin:bmux.workspaces:activate-tab {id}")
        );
        assert!(
            switchy_async::time::timeout(std::time::Duration::from_millis(10), received.recv())
                .await
                .is_err()
        );
    }

    #[switchy_async::test]
    async fn finder_closes_before_dispatching_its_switch() {
        let instance = bmux_plugin_runtime::InstanceScope::new(
            bmux_plugin_runtime::PluginRuntimeScopeId::default(),
        );
        let owner = instance
            .begin_activation(bmux_plugin_runtime::PluginConcurrencyConfig::Concurrent)
            .unwrap();
        owner.mark_active().unwrap();
        let (actions, mut received) =
            action_dispatch::ActionDispatchPort::channel(owner, 1).unwrap();
        let id = Uuid::from_u128(7);
        let (response, selection) = switchy_async::sync::oneshot::channel();
        let open = Arc::new(AtomicBool::new(true));
        let task = switchy_async::task::spawn(handle_response(
            vec![FinderEntry {
                context_id: id,
                label: "other/tab".into(),
                detail: String::new(),
                search_text: String::new(),
                search_primary: String::new(),
                in_view: None,
            }],
            selection,
            actions,
            OpenFinder(open.clone()),
            |id| finder_action(FinderMode::Open, true, id),
        ));
        assert!(open.load(Ordering::Acquire));
        response
            .send(PromptResponse::Submitted(PromptValue::Single(
                id.to_string(),
            )))
            .unwrap();
        // Observing the switch implies the finder already accepts a reopen,
        // whether or not its response task has exited.
        received.recv().await.unwrap();
        assert!(!open.load(Ordering::Acquire));
        task.await.unwrap();
    }

    /// A command without host services fails before prompting, and leaves
    /// the finder closed for the next invocation.
    #[switchy_async::test]
    async fn commands_without_host_services_open_nothing() {
        use super::declaration::Commands as _;
        let instance = bmux_plugin_runtime::InstanceScope::new(
            bmux_plugin_runtime::PluginRuntimeScopeId::default(),
        );
        let owner = instance
            .begin_activation(bmux_plugin_runtime::PluginConcurrencyConfig::Concurrent)
            .unwrap();
        owner.mark_active().unwrap();
        let (prompt, mut prompts) = prompt::PromptPort::channel(owner.clone(), 2).unwrap();
        let (actions, _received) =
            action_dispatch::ActionDispatchPort::channel(owner.clone(), 2).unwrap();
        let plugin = FinderPlugin::with_ports(prompt, actions);
        let scope = bmux_plugin_sdk::definition::PluginCreateContext {
            cli_command: None,
            runtime_scope: owner.runtime_id(),
            instance: owner.instance_id(),
            role: bmux_plugin_sdk::definition::ComponentRole::Frontend,
        };
        plugin
            .binding
            .activate(&bmux_plugin::activation_ports::lifecycle_context(
                scope,
                owner.id(),
            ))
            .unwrap();
        let cx = Call::default();
        let context = |command: &str| NativeCommandContext {
            plugin_id: "bmux.finder".into(),
            command: command.into(),
            arguments: Vec::new(),
            required_capabilities: Vec::new(),
            provided_capabilities: Vec::new(),
            services: Vec::new(),
            available_capabilities: Vec::new(),
            enabled_plugins: Vec::new(),
            plugin_search_roots: Vec::new(),
            registered_plugins: Vec::new(),
            active_keybindings: Vec::new(),
            host: bmux_plugin_sdk::HostMetadata {
                product_name: "test".into(),
                product_version: "test".into(),
                plugin_api_version: bmux_plugin_sdk::ApiVersion::new(1, 1),
                plugin_abi_version: bmux_plugin_sdk::ApiVersion::new(1, 1),
            },
            connection: bmux_plugin_sdk::HostConnectionInfo {
                config_dir: String::new(),
                config_dir_candidates: Vec::new(),
                runtime_dir: String::new(),
                data_dir: String::new(),
                state_dir: String::new(),
            },
            settings: None,
            plugin_settings_map: BTreeMap::new(),
            caller_client_id: None,
            invocation_source: bmux_plugin_sdk::NativeCommandInvocationSource::Unknown,
            host_kernel_bridge: None,
            host_service_port: None,
        };
        for error in [
            plugin.show(&cx, context("show")).await.unwrap_err(),
            plugin
                .add_to_view(&cx, context("add-to-view"))
                .await
                .unwrap_err(),
            plugin.views(&cx, context("views")).await.unwrap_err(),
        ] {
            assert!(
                error.message.contains("needs host services"),
                "{}",
                error.message
            );
        }
        assert!(!plugin.tasks.open.load(Ordering::Acquire));
        assert!(matches!(prompts.try_recv(), Ok(None)));
    }

    #[switchy_async::test]
    async fn aborted_response_task_releases_the_finder() {
        let (_response, selection) = switchy_async::sync::oneshot::channel::<PromptResponse>();
        let instance = bmux_plugin_runtime::InstanceScope::new(
            bmux_plugin_runtime::PluginRuntimeScopeId::default(),
        );
        let owner = instance
            .begin_activation(bmux_plugin_runtime::PluginConcurrencyConfig::Concurrent)
            .unwrap();
        owner.mark_active().unwrap();
        let (actions, _received) = action_dispatch::ActionDispatchPort::channel(owner, 1).unwrap();
        let open = Arc::new(AtomicBool::new(true));
        let task = switchy_async::task::spawn(handle_response(
            Vec::new(),
            selection,
            actions,
            OpenFinder(open.clone()),
            |id| finder_action(FinderMode::Open, true, id),
        ));
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(!open.load(Ordering::Acquire));
    }

    fn window(
        id: u128,
        workspace_id: u128,
        workspace: &str,
        name: &str,
        active: bool,
    ) -> TabListEntry {
        TabListEntry {
            id: Uuid::from_u128(id),
            name: name.to_string(),
            active,
            workspace: workspace.to_string(),
            workspace_id: Uuid::from_u128(workspace_id),
        }
    }

    #[test]
    fn sessions_are_offered_as_they_were_used_the_own_one_last() {
        let session = |id: u128, label: &str, tabs: &[u128], active: bool| SessionSummary {
            id: Uuid::from_u128(id),
            name: None,
            label: label.into(),
            workspace_ids: vec![Uuid::from_u128(id)],
            tab_ids: tabs.iter().copied().map(Uuid::from_u128).collect(),
            active,
        };
        let sessions = [
            session(1, "here", &[11], true),
            session(2, "long ago", &[21, 22], false),
            session(3, "empty", &[], false),
            session(4, "just now", &[41], false),
        ];
        let used = [11, 41, 22, 21].map(Uuid::from_u128);
        let offered = session_options(&sessions, &used);
        let shown: Vec<_> = offered.iter().map(|option| option.label.as_str()).collect();
        assert_eq!(shown, ["just now", "long ago", "here", "New session…"]);
        assert_eq!(offered[1].detail.as_deref(), Some("1 workspace · 2 tabs"));
    }

    #[test]
    fn a_session_choice_goes_there_or_makes_one() {
        let id = Uuid::from_u128(7);
        let switch = format!("plugin:bmux.workspaces:switch-session {id}");
        assert_eq!(session_action(&id.to_string(), ""), Some(switch));
        let new = "plugin:bmux.workspaces:new-session";
        assert_eq!(session_action(NEW_SESSION, ""), Some(new.into()));
        let named = format!("{new} --name {}", quote_argument("my work"));
        assert_eq!(session_action(NEW_SESSION, "my work"), Some(named));
        assert_eq!(session_action("nothing", ""), None);
    }

    #[test]
    fn entries_include_workspace_and_tab_names() {
        let settings = FinderSettings {
            current_tab: CurrentTab::InOrder,
            ..FinderSettings::default()
        };
        let entries = build_entries(
            &[window(1, 2, "project", "editor", true)],
            &settings,
            Some(Uuid::from_u128(2)),
            None,
        );

        assert_eq!(entries[0].label, "project/editor");
        assert!(entries[0].detail.contains("project"));
        assert!(entries[0].search_text.contains("project"));
        assert!(entries[0].search_text.contains("editor"));
    }

    #[test]
    fn all_tabs_are_listed_and_marked_by_view_membership_view_first() {
        let settings = FinderSettings {
            current_tab: CurrentTab::Last,
            ..FinderSettings::default()
        };
        let tabs = vec![
            window(1, 10, "a", "current", true),
            window(2, 10, "a", "removed", false),
            window(3, 10, "a", "kept", false),
            // The view has not arranged workspace 20: its tabs join on the
            // first visit, so they count as in the view.
            window(4, 20, "b", "unvisited", false),
        ];
        let view = ViewMembership {
            arranged: [Uuid::from_u128(10)].into(),
            members: [Uuid::from_u128(1), Uuid::from_u128(3)].into(),
            labels: BTreeMap::new(),
        };
        let entries = build_entries(&tabs, &settings, None, Some(&view));
        assert_eq!(entries.len(), 4, "discovery lists every shared tab");
        let marks: Vec<_> = entries.iter().map(|entry| entry.in_view).collect();
        assert_eq!(marks, [Some(true), Some(false), Some(true), Some(true)]);
        assert!(entries[1].detail.ends_with("not in your view"));
        assert!(entries[2].detail.ends_with("· in your view"));
        let groups: Vec<_> = ordered_options(&entries, &tabs, &[], &settings)
            .iter()
            .map(|option| option.search_order.unwrap().group)
            .collect();
        assert_eq!(groups, [2, 1, 0, 0]);
        // Without a view nothing is marked and nothing is grouped apart.
        let plain = build_entries(&tabs, &settings, None, None);
        assert!(plain.iter().all(|entry| entry.in_view.is_none()));
        assert!(!plain[1].detail.contains("view"));
    }

    #[test]
    fn chosen_tabs_open_or_join_the_view_through_the_tabs_plugin() {
        let id = Uuid::from_u128(5);
        assert_eq!(
            finder_action(FinderMode::Open, true, id),
            format!("plugin:bmux.tabs:open-tab {id}")
        );
        assert_eq!(
            finder_action(FinderMode::Open, false, id),
            format!("plugin:bmux.workspaces:activate-tab {id}")
        );
        assert_eq!(
            finder_action(FinderMode::AddToView, true, id),
            format!("plugin:bmux.tabs:add-tab-to-view {id}")
        );
    }

    #[test]
    fn settings_default_to_all_workspaces_and_fuzzy_matching() {
        assert_eq!(
            FinderSettings::parse(None).unwrap(),
            FinderSettings::default()
        );
    }

    #[test]
    fn settings_parse_supported_values() {
        let settings = bmux_toml::from_str::<bmux_toml::Table>(
            r#"
            scope = "current_workspace"
            include_workspace_name = false
            match_mode = "substring"
            entry_format = "{tab} ({workspace})"
            "#,
        )
        .unwrap()
        .into();
        let parsed = FinderSettings::parse(Some(&settings)).unwrap();

        assert_eq!(parsed.scope, FinderScope::CurrentWorkspace);
        assert!(!parsed.include_workspace_name);
        assert_eq!(parsed.match_mode, MatchMode::Substring);
        assert_eq!(parsed.entry_format, "{tab} ({workspace})");
    }

    #[test]
    fn current_workspace_scope_filters_other_workspaces() {
        let settings = FinderSettings {
            scope: FinderScope::CurrentWorkspace,
            current_tab: CurrentTab::InOrder,
            ..FinderSettings::default()
        };
        let entries = build_entries(
            &[
                window(1, 10, "active", "editor", true),
                window(2, 20, "other", "shell", false),
            ],
            &settings,
            Some(Uuid::from_u128(10)),
            None,
        );

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].context_id, Uuid::from_u128(1));
    }

    #[test]
    fn workspace_name_can_be_excluded_from_search() {
        let settings = FinderSettings {
            include_workspace_name: false,
            current_tab: CurrentTab::InOrder,
            ..FinderSettings::default()
        };
        let entries = build_entries(
            &[window(1, 2, "project", "editor", true)],
            &settings,
            Some(Uuid::from_u128(2)),
            None,
        );

        assert_eq!(entries[0].search_text, "editor");
    }

    #[test]
    fn configured_match_modes_map_to_prompt_matching() {
        assert_eq!(
            PromptSearchMatchMode::from(MatchMode::Fuzzy),
            PromptSearchMatchMode::Fuzzy
        );
        assert_eq!(
            PromptSearchMatchMode::from(MatchMode::Prefix),
            PromptSearchMatchMode::Prefix
        );
        assert_eq!(
            PromptSearchMatchMode::from(MatchMode::Substring),
            PromptSearchMatchMode::Substring
        );
    }

    #[test]
    fn default_order_hides_current_and_ranks_visits_across_workspaces() {
        let settings = FinderSettings::default();
        assert_eq!(settings.sort_order, SortOrder::LastVisited);
        assert_eq!(settings.filtered_sort_order, FilteredSortOrder::Relevance);
        assert_eq!(settings.current_tab, CurrentTab::Hidden);
        let tabs = vec![
            window(1, 10, "a", "current", true),
            window(2, 10, "a", "old", false),
            window(3, 20, "b", "recent", false),
            window(4, 20, "b", "unvisited", false),
        ];
        let entries = build_entries(&tabs, &settings, None, None);
        let options = ordered_options(
            &entries,
            &tabs,
            &[Uuid::from_u128(1), Uuid::from_u128(3), Uuid::from_u128(2)],
            &settings,
        );
        assert_eq!(options.len(), 3);
        assert_eq!(
            options
                .iter()
                .map(|option| option.search_order.unwrap().initial)
                .collect::<Vec<_>>(),
            vec![1, 0, 2]
        );
        assert!(
            options
                .iter()
                .all(|option| option.search_order.unwrap().initial
                    == option.search_order.unwrap().filtered)
        );
    }

    #[test]
    fn current_placement_and_filtered_order_are_independent() {
        let settings = FinderSettings {
            sort_order: SortOrder::WorkspaceTab,
            filtered_sort_order: FilteredSortOrder::Order(SortOrder::Alphabetical),
            current_tab: CurrentTab::Last,
            ..FinderSettings::default()
        };
        let tabs = vec![
            window(1, 10, "w", "z", true),
            window(2, 10, "w", "b", false),
            window(3, 10, "w", "a", false),
        ];
        let entries = build_entries(&tabs, &settings, None, None);
        let options = ordered_options(&entries, &tabs, &[], &settings);
        assert_eq!(options[0].search_order.unwrap().group, 2);
        assert_eq!(options[1].search_order.unwrap().group, 0);
        assert_eq!(options[2].search_order.unwrap().initial, 2);
        assert_eq!(options[2].search_order.unwrap().filtered, 0);
        let settings = FinderSettings {
            current_tab: CurrentTab::InOrder,
            ..settings
        };
        assert_eq!(
            ordered_options(&entries, &tabs, &[], &settings)[0]
                .search_order
                .unwrap()
                .group,
            0
        );
    }

    #[test]
    fn ordering_settings_reject_unknown_values_and_wrong_types() {
        for key in ["sort_order", "filtered_sort_order", "current_tab"] {
            for value in [
                bmux_toml::Value::String("bogus".into()),
                bmux_toml::Value::Integer(1),
            ] {
                let settings =
                    bmux_toml::Value::Table(std::iter::once((key.to_string(), value)).collect());
                assert!(FinderSettings::parse(Some(&settings)).is_err());
            }
        }
    }

    #[test]
    fn wrapping_defaults_on_and_requires_a_boolean() {
        assert!(FinderSettings::parse(None).unwrap().wrap_selection);
        for enabled in [true, false] {
            let value = bmux_toml::Value::Table(
                std::iter::once(("wrap_selection".into(), bmux_toml::Value::Boolean(enabled)))
                    .collect(),
            );
            assert_eq!(
                FinderSettings::parse(Some(&value)).unwrap().wrap_selection,
                enabled
            );
        }
        let value: bmux_toml::Value =
            bmux_toml::from_str::<bmux_toml::Table>(r#"wrap_selection = "true""#)
                .unwrap()
                .into();
        assert!(FinderSettings::parse(Some(&value)).is_err());
    }

    #[test]
    fn unknown_settings_are_rejected() {
        let invalid_scope = bmux_toml::from_str::<bmux_toml::Table>(r#"scope = "nearby""#)
            .unwrap()
            .into();
        assert!(FinderSettings::parse(Some(&invalid_scope)).is_err());
        let invalid_format =
            bmux_toml::from_str::<bmux_toml::Table>(r#"entry_format = "{session}/{tab}""#)
                .unwrap()
                .into();
        assert!(FinderSettings::parse(Some(&invalid_format)).is_err());
    }
    #[test]
    fn labelled_tabs_show_their_label_and_match_both_names() {
        let tabs = vec![
            window(1, 10, "a", "server", false),
            window(2, 10, "a", "logs", false),
        ];
        let view = ViewMembership {
            arranged: [Uuid::from_u128(10)].into(),
            members: [Uuid::from_u128(1), Uuid::from_u128(2)].into(),
            labels: [(Uuid::from_u128(1), "api".to_string())].into(),
        };
        let settings = FinderSettings::default();
        let entries = build_entries(&tabs, &settings, None, Some(&view));
        assert_eq!(entries[0].label, "a/api");
        assert!(entries[0].detail.contains("tab api (shared name server)"));
        assert_eq!(entries[0].search_primary, "api");
        let options = ordered_options(&entries, &tabs, &[], &settings);
        for query in ["api", "server"] {
            let matched = options
                .iter()
                .filter(|option| {
                    option
                        .search_text
                        .as_deref()
                        .is_some_and(|text| text.contains(query))
                })
                .count();
            assert_eq!(matched, 1, "{query} matches the labelled tab");
        }
        assert_eq!(entries[1].label, "a/logs");
        assert!(!entries[1].detail.contains("shared name"));
    }

    #[test]
    fn the_view_picker_switches_or_creates_named_views() {
        use bmux_tabs_plugin_api::tabs_personal_views::PersonalViewSummary;
        let view = |n: u128, name: &str, is_default| PersonalViewSummary {
            view_id: Uuid::from_u128(n),
            owner: Uuid::from_u128(99),
            name: name.into(),
            revision: 1,
            is_default,
        };
        let options = view_options(
            &[view(1, "default", true), view(2, "work", false)],
            Some(Uuid::from_u128(2)),
        );
        let labels: Vec<_> = options.iter().map(|option| option.label.as_str()).collect();
        assert_eq!(
            labels,
            [
                "default",
                "work",
                "New empty view…",
                "New view from this one…"
            ]
        );
        assert_eq!(options[0].detail.as_deref(), Some("tab view · default"));
        assert_eq!(options[1].detail.as_deref(), Some("tab view · current"));
        assert_eq!(
            view_action(&Uuid::from_u128(2).to_string(), None),
            Some(format!(
                "plugin:bmux.tabs:switch-view {}",
                Uuid::from_u128(2)
            ))
        );
        assert_eq!(
            view_action(NEW_EMPTY_VIEW, None),
            None,
            "a new view needs a name"
        );
        assert_eq!(
            view_action(NEW_EMPTY_VIEW, Some("it's mine")).as_deref(),
            Some("plugin:bmux.tabs:create-view 'it'\\''s mine'")
        );
        assert_eq!(
            view_action(NEW_COPIED_VIEW, Some("copy")).as_deref(),
            Some("plugin:bmux.tabs:create-view 'copy' --copy")
        );
    }
}

#[cfg(test)]
mod embedded_declaration_identity_tests {
    #[test]
    fn definition_and_selected_manifest_have_one_identity() {
        let definition = super::plugin_definition();
        definition.validate().expect("definition validates");
        let embedded = definition
            .metadata
            .manifest_toml
            .as_deref()
            .expect("embedded declaration");
        let manifest =
            bmux_plugin::PluginManifest::from_toml_str(embedded).expect("valid manifest");
        assert_eq!(definition.metadata.plugin_id, manifest.id);
        assert_eq!(definition.metadata.version, manifest.version);
        assert_eq!(definition.metadata.roles, manifest.component_roles);
        assert_eq!(definition.metadata.contracts, manifest.contracts);
        assert_eq!(
            definition.metadata.required_capabilities,
            manifest
                .required_capabilities
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        );

        // Deterministic verifier fixtures, not claims about built executable bytes.
        // Real selected artifact hashing remains the loader's responsibility.
        let expected_digest = "a".repeat(64);
        let wrong_digest = "b".repeat(64);
        let pinned = format!("artifact_sha256 = \"{expected_digest}\"\n{embedded}");
        let mut inventory = bmux_plugin::PluginCandidateInventory::new();
        inventory
            .add_bundled_manifest(&pinned)
            .expect("inventory declaration");
        for role in &manifest.component_roles {
            let selected = inventory
                .select(&bmux_plugin::PluginSelectionRequest {
                    plugin_id: manifest.id.clone(),
                    role: *role,
                    preference: bmux_plugin::PluginCandidatePreference::Bundled,
                    plugin_api: bmux_plugin_sdk::ApiVersion::new(1, 1),
                    native_abi: bmux_plugin_sdk::ApiVersion::new(1, 1),
                    contracts: manifest.contracts.clone(),
                })
                .expect("select declared role and contracts");
            selected
                .validate_embedded_metadata(&definition.metadata, &expected_digest)
                .expect("selected declaration and embedded identity match");
            assert!(
                selected
                    .validate_embedded_metadata(&definition.metadata, &wrong_digest)
                    .is_err()
            );
            let mut conflicting = definition.metadata.clone();
            conflicting.version.push_str("-conflict");
            assert!(
                selected
                    .validate_embedded_metadata(&conflicting, &expected_digest)
                    .is_err()
            );
        }
    }
}
