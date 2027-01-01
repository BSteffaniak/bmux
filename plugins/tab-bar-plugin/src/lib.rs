#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

/// Plugin declaration generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::plugin_manifest! {
        package: {
            schema: ::bmux_tab_bar_plugin_api::export_schema,
            crate_path: ::bmux_tab_bar_plugin_api,
        },
        imports: {
            attach_input: {
                schema: ::bmux_attach_input_protocol::export_schema,
                crate_path: ::bmux_attach_input_protocol,
            },
        },
    }
}

use bmux_attach_input_protocol::extension_points::presentation_v1;
use bmux_attach_input_protocol::kept::{
    KeptPresentation, KeptSlot, PresentationContributor, StateSource, follow_facts, follow_state,
};
use bmux_tab_bar_plugin_api as contract;

/// Generated versioned contract for server-side presentation workflows.
pub use contract::presentation_actions;

mod external;
mod group_actions;
mod live_indicator;
mod menu;
mod personal_tabs;
mod projection;
mod question_card;
mod questions;
mod rename_input;
mod settings;
mod toasts;
mod ui;
mod workspace_rename;

use bmux_attach_view_protocol::AttachLocalPresentationSnapshot;
use bmux_plugin::RenderNamedColor;
use bmux_plugin::layout::{LayoutEdge, LayoutExtent, PluginLayoutId, PluginLayoutRequest};
use bmux_plugin::wire_events::WireEventPort;
#[cfg(test)]
use bmux_plugin::{AttachInputEvent, ExtensionRect, RenderOp};
use bmux_plugin::{AttachInputResult, AttachInputServiceInvocation, RenderStyle};
use bmux_plugin_sdk::author::{self, Activation, Call, Deactivation, Declarations, Plugin};
use bmux_plugin_sdk::rt;
use bmux_plugin_sdk::{TypedServiceEndpoint, prelude::*};
use bmux_presentation_state::visibility::{
    PresentationVisibility, VisibilityCommand, VisibilitySettings,
};
#[cfg(test)]
use bmux_presentation_state::{
    PresentationEntityRef, PresentationFact, PresentationFactRegistry, PresentationFactRole,
};
use bmux_tab_bar_plugin_api::{notifications_list, questions_list, status_items_list};
use bmux_tabs_plugin_api::{
    personal_view, tabs_commands, tabs_list, tabs_personal_actions, tabs_personal_labels,
};
use bmux_workspaces_plugin_api::{
    whole_sessions_list_v1, whole_sessions_state_v1, workspaces_commands, workspaces_state,
};
use std::time::Duration;
use switchy_uuid::Uuid;

const OWNER: &str = "bmux.tab_bar";
const LAYOUT_ID: &str = "strip";
const SURFACE_ID: &str = "strip";
const ATTACH_LOCAL_PRESENTATION_STATE_KIND: bmux_plugin_sdk::PluginEventKind =
    bmux_plugin_sdk::PluginEventKind::from_static("bmux.attach/local-presentation");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Placement {
    Top,
    Bottom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Preset {
    TabRail,
    Minimal,
    Classic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Density {
    Compact,
    Cozy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OverflowStyle {
    Count,
    Arrows,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveAlignment {
    KeepVisible,
    FocusBias,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SeparatorSet {
    AngledSegments,
    Plain,
    Ascii,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HintPolicy {
    Always,
    ScrollOnly,
    Never,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct ColorSettings {
    bar_bg: Option<String>,
    bar_fg: Option<String>,
    tab_active_bg: Option<String>,
    tab_active_fg: Option<String>,
    tab_inactive_bg: Option<String>,
    tab_inactive_fg: Option<String>,
    tab_hover_bg: Option<String>,
    tab_hover_fg: Option<String>,
    tab_active_hover_bg: Option<String>,
    tab_active_hover_fg: Option<String>,
    module_bg: Option<String>,
    module_fg: Option<String>,
    overflow_bg: Option<String>,
    overflow_fg: Option<String>,
}

/// Rendering policy for plugin-contributed status items.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StatusItemSettings {
    /// Render items contributed through the `status-items` service.
    show_external: bool,
    /// Most contributed items shown at once (highest priority first).
    max_items: usize,
    /// Per-item text limit in terminal cells.
    max_item_width: usize,
}

impl Default for StatusItemSettings {
    fn default() -> Self {
        Self {
            show_external: true,
            max_items: 6,
            max_item_width: 32,
        }
    }
}

/// Rendering policy for plugin-raised toast notifications.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct NotificationSettings {
    enabled: bool,
    max_visible: usize,
    width: u16,
}

impl Default for NotificationSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            max_visible: 3,
            width: 44,
        }
    }
}

#[allow(clippy::struct_excessive_bools)] // Independent legacy-compatible visibility and emphasis settings.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Settings {
    placement: Placement,
    height: u16,
    wrap: bool,
    min_rows: u16,
    max_rows: u16,
    order: i32,
    preset: Preset,
    density: Density,
    left_padding: usize,
    right_padding: usize,
    tab_gap: usize,
    module_gap: usize,
    overflow_style: OverflowStyle,
    align_active: ActiveAlignment,
    separator_set: SeparatorSet,
    prefer_unicode: bool,
    force_ascii: bool,
    dim_inactive: bool,
    bold_active: bool,
    underline_active: bool,
    maximum_visible_tabs: Option<usize>,
    maximum_label_width: Option<u16>,
    label_template: String,
    show_session_name: bool,
    show_tab_name: bool,
    show_mode: bool,
    show_role: bool,
    show_follow: bool,
    show_hint: bool,
    hover_highlight: bool,
    hint_policy: HintPolicy,
    show_compact_facts: bool,
    colors: ColorSettings,
    status_items: StatusItemSettings,
    notifications: NotificationSettings,
    visibility: VisibilitySettings,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            placement: Placement::Bottom,
            height: 1,
            wrap: true,
            min_rows: 1,
            max_rows: 3,
            order: 100,
            preset: Preset::TabRail,
            density: Density::Cozy,
            left_padding: 1,
            right_padding: 1,
            tab_gap: 1,
            module_gap: 1,
            overflow_style: OverflowStyle::Arrows,
            align_active: ActiveAlignment::KeepVisible,
            separator_set: SeparatorSet::AngledSegments,
            prefer_unicode: true,
            force_ascii: false,
            dim_inactive: true,
            bold_active: true,
            underline_active: false,
            maximum_visible_tabs: None,
            maximum_label_width: None,
            label_template: "{name}".to_string(),
            show_session_name: false,
            show_tab_name: false,
            show_mode: true,
            show_role: true,
            show_follow: true,
            show_hint: true,
            hover_highlight: true,
            hint_policy: HintPolicy::ScrollOnly,
            show_compact_facts: false,
            colors: ColorSettings::default(),
            status_items: StatusItemSettings::default(),
            notifications: NotificationSettings::default(),
            visibility: VisibilitySettings::default(),
        }
    }
}

impl Settings {
    fn parse(value: Option<&bmux_toml::Value>) -> Result<Self, PluginCommandError> {
        settings::parse_settings(value)
    }
}

/// What the bar shows and the gestures in progress on it: the state of the
/// tab bar's plugin UI (see `ui.rs` for its view and messages).
#[derive(Clone)]
struct CompanionState {
    settings: Settings,
    snapshot: tabs_list::TabListSnapshot,
    scroll_anchor: Option<Uuid>,
    measurements: projection::ProjectionMeasurements,
    pointer_source: Option<Uuid>,
    pointer_started_col: u16,
    pointer_started_row: u16,
    pointer_moved: bool,
    drag_target: Option<projection::ResolvedInsertion>,
    editing_tab_id: Option<Uuid>,
    /// The editor sets this view's personal label of the tab instead of
    /// renaming it for everyone.
    editing_label: bool,
    edit_buffer: rename_input::RenameInput,
    multi_selection: std::collections::BTreeSet<Uuid>,
    workspace_choices: Vec<workspaces_state::WorkspaceSummary>,
    menu_tab_id: Option<Uuid>,
    menu: menu::MenuInput,
    local_presentation: AttachLocalPresentationSnapshot,
    /// The server's sessions, for the name of the one its tabs are in.
    sessions: Vec<whole_sessions_list_v1::SessionEntry>,
    live_indicator: Option<live_indicator::LiveIndicator>,
    catalog: tabs_list::TabListSnapshot,
    /// This attachment's projection of its personal view, when it has one;
    /// preferred over `catalog` for the tabs shown and their order.
    personal: Option<personal_view::PersonalViewProjection>,
    selected_context_id: Option<Uuid>,
    workspace_label: Option<String>,
    workspace_id: Option<Uuid>,
    editing_workspace_id: Option<Uuid>,
    /// Plugin-contributed status items, in provider render order.
    status_items: Vec<status_items_list::StatusItem>,
    /// Plugin-raised toasts retained by the provider, oldest first.
    notifications: Vec<notifications_list::Notification>,
    /// What this attachment is asked.
    question: question_card::Card,
    /// Whether this runtime shows the bar. Toasts stay visible either way.
    visibility: PresentationVisibility,
}

impl CompanionState {
    fn new(settings: Settings) -> Self {
        // Installations that remember visibility replace this with one bound
        // to their runtime's local state directory.
        let visibility = PresentationVisibility::new(
            VisibilitySettings {
                remember: false,
                ..settings.visibility
            },
            None,
        );
        Self {
            settings,
            snapshot: tabs_list::TabListSnapshot {
                tabs: Vec::new(),
                revision: 0,
            },
            scroll_anchor: None,
            measurements: projection::ProjectionMeasurements::default(),
            pointer_source: None,
            pointer_started_col: 0,
            pointer_started_row: 0,
            pointer_moved: false,
            drag_target: None,
            editing_tab_id: None,
            editing_label: false,
            edit_buffer: rename_input::RenameInput::default(),
            multi_selection: std::collections::BTreeSet::new(),
            workspace_choices: Vec::new(),
            menu_tab_id: None,
            menu: menu::MenuInput::default(),
            local_presentation: AttachLocalPresentationSnapshot::initial(),
            sessions: Vec::new(),
            live_indicator: None,
            catalog: tabs_list::TabListSnapshot {
                tabs: Vec::new(),
                revision: 0,
            },
            personal: None,
            selected_context_id: None,
            workspace_label: None,
            workspace_id: None,
            editing_workspace_id: None,
            status_items: Vec::new(),
            notifications: Vec::new(),
            question: question_card::Card::default(),
            visibility,
        }
    }

    /// A companion for one attachment, remembering visibility in
    /// `local_state_dir` when its settings ask to.
    fn for_runtime(settings: Settings, local_state_dir: Option<std::path::PathBuf>) -> Self {
        let visibility = PresentationVisibility::new(settings.visibility, local_state_dir);
        Self {
            visibility,
            ..Self::new(settings)
        }
    }

    const fn visible(&self) -> bool {
        self.visibility.visible()
    }

    fn replace_status_items(&mut self, snapshot: &status_items_list::StatusItemSnapshot) -> bool {
        if self.status_items == snapshot.items {
            return false;
        }
        self.status_items.clone_from(&snapshot.items);
        true
    }

    fn replace_notifications(
        &mut self,
        snapshot: &notifications_list::NotificationSnapshot,
    ) -> bool {
        if self.notifications == snapshot.notifications {
            return false;
        }
        self.notifications.clone_from(&snapshot.notifications);
        true
    }

    fn replace_tabs(&mut self, snapshot: tabs_list::TabListSnapshot) {
        self.catalog = snapshot;
        self.reproject_tabs();
    }

    /// Adopt this attachment's personal view projection; the nil view means
    /// it has none, and the shared catalog is shown instead.
    fn replace_personal(&mut self, projection: personal_view::PersonalViewProjection) {
        let projection = (!projection.view_id.is_nil()).then_some(projection);
        if self.personal != projection {
            self.personal = projection;
            self.reproject_tabs();
        }
    }

    /// Recompute the shown tabs from their source: the personal view when
    /// this attachment has one, otherwise the shared catalog.
    fn reproject_tabs(&mut self) {
        let previous_workspace = self.workspace_id;
        let selected = self.selected_context_id;
        let projected =
            personal_tabs::from_projection(self.personal.as_ref(), &self.catalog, selected)
                .unwrap_or_else(|| personal_tabs::from_catalog(&self.catalog, selected));
        let snapshot = projected.tabs;
        self.workspace_id = projected.workspace_id;
        if previous_workspace != self.workspace_id {
            self.multi_selection.clear();
        }
        self.multi_selection.retain(|id| {
            snapshot
                .tabs
                .iter()
                .any(|tab| tab.id == *id && Some(tab.workspace_id) == self.workspace_id)
        });
        if self.menu.workspace && self.menu_tab_id != self.workspace_id {
            self.menu_tab_id = None;
        }
        if self.editing_workspace_id.is_some() && self.editing_workspace_id != self.workspace_id {
            self.editing_workspace_id = None;
            self.edit_buffer.clear();
        }
        if let Some(label) = projected.workspace_label {
            self.workspace_label = Some(label);
        }
        if self.snapshot != snapshot {
            let active_id = |tabs: &[tabs_list::TabListEntry]| {
                tabs.iter().find(|tab| tab.active).map(|tab| tab.id)
            };
            self.scroll_anchor = self.scroll_anchor.filter(|id| {
                active_id(&self.snapshot.tabs) == active_id(&snapshot.tabs)
                    && snapshot.tabs.iter().any(|window| window.id == *id)
            });
            self.snapshot = snapshot;
            if self.menu_tab_id.is_some_and(|id| {
                if self.menu.workspace {
                    self.workspace_id != Some(id)
                } else {
                    !self.snapshot.tabs.iter().any(|tab| tab.id == id)
                }
            }) {
                self.menu_tab_id = None;
            }
            if self
                .editing_tab_id
                .is_some_and(|id| !self.snapshot.tabs.iter().any(|tab| tab.id == id))
            {
                self.editing_tab_id = None;
                self.edit_buffer.clear();
            }
            // A press in progress on a tab that left the strip (closed for
            // everyone, removed from the view) is dropped too.
            let shown = |id: &Uuid| self.snapshot.tabs.iter().any(|tab| tab.id == *id);
            if !self.pointer_source.as_ref().is_none_or(shown) {
                self.pointer_source = None;
                self.drag_target = None;
            }
        }
    }

    /// What the terminal tells, with the session its tabs are in.
    fn shown_presentation(&self) -> AttachLocalPresentationSnapshot {
        let mut shown = self.local_presentation.clone();
        let holds = |session: &&whole_sessions_list_v1::SessionEntry| {
            let own = self.workspace_id;
            own.is_some_and(|id| session.workspace_ids.contains(&id))
        };
        if let Some(session) = self.sessions.iter().find(holds) {
            shown.session_label = Some(session.label.clone());
            shown.session_count = self.sessions.len().try_into().unwrap_or(u32::MAX);
        }
        shown
    }

    fn replace_local_presentation(&mut self, snapshot: AttachLocalPresentationSnapshot) {
        if self.local_presentation != snapshot {
            self.local_presentation = snapshot;
            if snapshot_has_no_viewport(&self.local_presentation) {
                self.menu_tab_id = None;
            }
        }
    }
}

/// No terminal to draw a menu in yet.
const fn snapshot_has_no_viewport(local: &AttachLocalPresentationSnapshot) -> bool {
    local.viewport_cols == 0 || local.viewport_rows == 0
}

#[derive(Default)]
pub struct TabBarPlugin {
    external: std::sync::Arc<external::ExternalPresentation>,
    questions: questions::Questions,
    /// The bar of the attachment that keeps this activation.
    presentation: KeptSlot<TabBarPresentation>,
}

impl TabBarPlugin {
    /// Changed settings are for the bars the attachments show, which start
    /// again with them. Here they are only checked.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)] // As handlers are written.
    async fn settings_changed(&self, settings: Option<bmux_toml::Value>) -> author::Result<()> {
        Settings::parse(settings.as_ref())?;
        Ok(())
    }
}

impl PresentationContributor for TabBarPlugin {
    fn kept_presentation(&self) -> Option<std::sync::Arc<KeptPresentation>> {
        self.presentation.presentation()
    }
}

impl Plugin for TabBarPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn presentation_actions::v2::PresentationActions>()
            .provide::<dyn contract::status_items::v1::StatusItems>()
            .provide::<dyn contract::status_items_state::v1::StatusItemsState>()
            .provide::<dyn contract::notifications::v1::Notifications>()
            .provide::<dyn contract::questions::v1::Questions>()
            .provide::<dyn contract::question_actions::v1::QuestionActions>()
            .commands::<dyn declaration::Commands>()
            // Each attachment keeps an instance that shows its tab bar.
            .extend::<presentation_v1::Point>()
            .on_settings(Self::settings_changed);
    }

    // Lifecycle hooks are `async fn` by signature; activation validates
    // settings and binds the activation's bus, with nothing to await.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn activate(&self, cx: &mut Activation) -> author::Result<()> {
        // Validate configuration up front.
        Settings::parse(cx.settings())?;
        // The instance an attachment keeps shows that attachment's bar, and
        // nothing else: the server's instance serves status items and toasts.
        if let Some(presentation) =
            KeptPresentation::for_activation(cx.plugin_id(), cx.capabilities())
        {
            let local_state = local_state_dir(cx);
            let bar =
                TabBarPresentation::install(cx.settings(), &presentation, &cx.host()?, local_state)
                    .map_err(author::Error::failed)?;
            self.presentation.set(presentation, bar);
            return Ok(());
        }
        // Retained channels for plugin-contributed status items and toasts;
        // the server forwards them to attach clients (see `publish` in the BPDL world).
        let context = cx.native_with_capabilities();
        let events = bmux_plugin::activation_event_bus(&context);
        self.external.activate(events.clone());
        self.questions.activate(
            WireEventPort::for_activation(&context.capabilities).map(WireEventPort::into_sink),
            events,
        );
        Ok(())
    }

    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn deactivate(&self, _cx: &mut Deactivation) -> author::Result<()> {
        self.presentation.clear();
        self.external.activate(None);
        self.questions.deactivate();
        Ok(())
    }
}

/// Where the bar remembers what one machine's attachments showed:
/// `<state dir>/plugins/<plugin id>`.
fn local_state_dir(cx: &Activation) -> Option<std::path::PathBuf> {
    let state_dir = &cx.native().connection.state_dir;
    (!state_dir.is_empty()).then(|| {
        std::path::Path::new(state_dir)
            .join("plugins")
            .join(cx.plugin_id())
    })
}

/// Every tab-bar command is answered by the presentation inside the attach
/// client; reaching the plugin means none did.
impl declaration::Commands for TabBarPlugin {
    // Command handlers are `async fn` by signature; these only refuse.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn toggle(&self, _cx: &Call, _context: NativeCommandContext) -> author::Result<i32> {
        Err(presentation_only_command())
    }

    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn show(&self, _cx: &Call, _context: NativeCommandContext) -> author::Result<i32> {
        Err(presentation_only_command())
    }

    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn answer(&self, _cx: &Call, _context: NativeCommandContext) -> author::Result<i32> {
        Err(presentation_only_command())
    }

    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn hide(&self, _cx: &Call, _context: NativeCommandContext) -> author::Result<i32> {
        Err(presentation_only_command())
    }
}

// Provider bodies run on the invocation that admitted them; onward calls use
// the invocation's own host services, and contributions are namespaced by
// the caller the host attributed to the call. Failures keep their messages
// (the generic `provider_failed` code replaces the hand-picked codes, which
// no caller inspects).

impl presentation_actions::v2::PresentationActions for TabBarPlugin {
    async fn move_selection(
        &self,
        cx: &Call,
        action: String,
        tabs: Vec<Uuid>,
        workspace: Uuid,
    ) -> author::Result<()> {
        let host = cx.require_host("move-selection")?;
        group_actions::execute(
            menu::MoveSelectionRequest {
                action,
                tabs,
                workspace,
            },
            host,
        )
        .await
        .map_err(author::Error::failed)
    }

    async fn list_destinations(
        &self,
        cx: &Call,
    ) -> author::Result<Vec<workspaces_state::WorkspaceSummary>> {
        let host = cx.require_host("list-destinations")?;
        let mut workspaces = workspaces_state::v1::Client::remote(host.clone())
            .list_workspaces()
            .await?;
        // Those of the session the tabs are in.
        if let Ok(Ok(sessions)) = whole_sessions_state_v1::v1::Client::remote(host.clone())
            .list_sessions()
            .await
            && let Some(own) = sessions.into_iter().find(|session| session.active)
        {
            workspaces.retain(|workspace| own.workspace_ids.contains(&workspace.id));
        }
        Ok(workspaces)
    }
}

// The store operations are synchronous; provider methods are `async fn` by
// signature, with nothing to await.
impl contract::status_items::v1::StatusItems for TabBarPlugin {
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn set_status_item(
        &self,
        cx: &Call,
        id: String,
        text: String,
        severity: status_items_list::Severity,
        priority: i32,
        tooltip: Option<String>,
    ) -> author::Result<Result<(), contract::status_items::StatusItemError>> {
        self.external.set_status_item(
            contract::status_items::client::SetStatusItemRequest {
                id,
                text,
                severity,
                priority,
                tooltip,
            },
            cx,
        )
    }

    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn clear_status_item(&self, cx: &Call, id: String) -> author::Result<bool> {
        self.external.clear_status_item(&id, cx)
    }

    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn clear_status_items(&self, cx: &Call) -> author::Result<u32> {
        self.external.clear_status_items(cx)
    }
}

impl contract::status_items_state::v1::StatusItemsState for TabBarPlugin {
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn list_status_items(
        &self,
        _cx: &Call,
        owner: Option<String>,
    ) -> author::Result<Vec<status_items_list::StatusItem>> {
        self.external.list_status_items(owner.as_deref())
    }
}

impl contract::notifications::v1::Notifications for TabBarPlugin {
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn notify(
        &self,
        cx: &Call,
        title: String,
        body: Option<String>,
        severity: status_items_list::Severity,
        ttl_ms: Option<u64>,
    ) -> author::Result<Result<Uuid, contract::notifications::NotificationError>> {
        self.external.notify(
            contract::notifications::client::NotifyRequest {
                title,
                body,
                severity,
                ttl_ms,
            },
            cx,
        )
    }

    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn dismiss(&self, cx: &Call, id: Uuid) -> author::Result<bool> {
        self.external.dismiss(id, cx)
    }
}

impl contract::questions::v1::Questions for TabBarPlugin {
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn ask(
        &self,
        cx: &Call,
        target_client: Uuid,
        title: String,
        body: Option<String>,
        severity: status_items_list::Severity,
        choices: Vec<questions_list::Choice>,
    ) -> author::Result<Result<Uuid, contract::questions::QuestionError>> {
        let request = contract::questions::client::AskRequest {
            target_client,
            title,
            body,
            severity,
            choices,
        };
        Ok(self.questions.ask(cx, request))
    }

    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn withdraw(&self, cx: &Call, id: Uuid) -> author::Result<bool> {
        Ok(self.questions.withdraw(cx, id))
    }
}

impl contract::question_actions::v1::QuestionActions for TabBarPlugin {
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn answer(
        &self,
        cx: &Call,
        question: Uuid,
        choice: Option<String>,
    ) -> author::Result<bool> {
        self.questions.answer(cx, question, choice)
    }
}

/// Reached only when no tab-bar presentation answered a visibility command,
/// for example from a shell or in a client without the bar installed.
fn presentation_only_command() -> PluginCommandError {
    PluginCommandError::unavailable(
        "tab bar visibility commands only apply inside an attach client showing the tab bar",
    )
}

bmux_plugin_sdk::plugin!(TabBarPlugin);

fn input_endpoint() -> bmux_plugin::AttachInputEndpoint {
    bmux_plugin::AttachInputEndpoint {
        capability: "bmux.tab_bar.input".to_string(),
        interface_id: "presentation-input".to_string(),
        operation: "handle-input".to_string(),
    }
}

/// Where the runtime hands the answer to a tab action this bar requested,
/// so a refusal reaches the user: `close` (close for everyone) or `remove`
/// (remove from view).
fn outcome_endpoint(action: &str) -> bmux_plugin::AttachInputEndpoint {
    bmux_plugin::AttachInputEndpoint {
        operation: format!("{action}-outcome"),
        ..input_endpoint()
    }
}

/// The status line for the answer to close for everyone: nothing on
/// success (the deletion reaches every attachment through the tabs plugin's
/// own feeds), the reason on refusal or failure.
fn close_outcome_status(payload: &[u8]) -> Option<String> {
    match bmux_plugin_sdk::decode_service_message::<
        Result<tabs_commands::TabAck, tabs_commands::TabError>,
    >(payload)
    {
        Ok(Ok(_)) => None,
        Ok(Err(tabs_commands::TabError::NotFound)) => {
            Some("Close for everyone: the tab no longer exists".into())
        }
        Ok(Err(tabs_commands::TabError::Denied { reason })) => {
            Some(format!("Close for everyone was not allowed: {reason}"))
        }
        Ok(Err(tabs_commands::TabError::Failed { reason })) => {
            Some(format!("Close for everyone failed: {reason}"))
        }
        Err(error) => Some(format!("Close for everyone: unreadable answer ({error})")),
    }
}

/// The status line for the answer to remove from view.
fn remove_outcome_status(payload: &[u8]) -> Option<String> {
    match bmux_plugin_sdk::decode_service_message::<
        Result<
            bmux_tabs_plugin_api::tabs_personal_commands::PersonalAck,
            bmux_tabs_plugin_api::tabs_personal_attachment::PersonalAttachmentError,
        >,
    >(payload)
    {
        Ok(Ok(_)) => None,
        Ok(Err(error)) => Some(format!("Remove from view failed: {error:?}")),
        Err(error) => Some(format!("Remove from view: unreadable answer ({error})")),
    }
}

/// A test-owned companion installed into its own presentation resources,
/// standing in for an attach runtime.
#[cfg(test)]
struct Fixture {
    resources: bmux_plugin::AttachPresentationResources,
    ui: bmux_plugin_ui::MountedUi<CompanionState>,
    _presentation: std::sync::Arc<KeptPresentation>,
    _host: std::sync::Arc<bmux_plugin::attach_presentation_port::RegistryPresentationHost>,
}

#[cfg(test)]
impl Fixture {
    fn install(settings: Option<&bmux_toml::Value>) -> Result<Self, String> {
        let settings = Settings::parse(settings).map_err(|error| error.to_string())?;
        let resources = bmux_plugin::AttachPresentationResources::isolated(64);
        let (presentation, host) = in_process(&resources);
        let ui = mount(&presentation, CompanionState::new(settings));
        register_presentation_input(presentation.input(), &ui.handle());
        let fixture = Self {
            resources,
            ui,
            _presentation: presentation,
            _host: host,
        };
        fixture.allocate();
        Ok(fixture)
    }

    /// Resolve the bar's layout in the terminal the local presentation
    /// describes and tell the UI its allocation, as an attach runtime does
    /// when it composes a frame.
    fn allocate(&self) {
        allocate(&self.resources, &self.ui.handle());
    }

    fn publish(&self, snapshot: tabs_list::TabListSnapshot) {
        self.ui.update(|companion| companion.replace_tabs(snapshot));
        self.allocate();
    }

    fn publish_local_presentation(&self, snapshot: AttachLocalPresentationSnapshot) {
        self.ui
            .update(|companion| companion.replace_local_presentation(snapshot));
        self.allocate();
    }
}

/// Tell a test-mounted bar its allocation in an attach view of the local
/// presentation's size (80 by 24 before one is known).
#[cfg(test)]
fn allocate(resources: &bmux_plugin::AttachPresentationResources, ui: &UiHandle) {
    let (cols, rows) = ui
        .read(|companion| {
            let local = &companion.local_presentation;
            (local.viewport_cols, local.viewport_rows)
        })
        .unwrap_or_default();
    let viewport = ExtensionRect::new(
        0,
        0,
        if cols == 0 { 80 } else { cols },
        if rows == 0 { 24 } else { rows },
    );
    // Allocations change the layout the bar asks for (wrapped rows); settle.
    for _ in 0..3 {
        let Ok(layout) = bmux_plugin::layout::resolve_plugin_layout(
            viewport,
            (1, 1),
            &resources.layouts.requests(),
        ) else {
            return;
        };
        for allocation in &layout.allocations {
            resources
                .allocations
                .notify(&allocation.id, allocation.rect);
        }
    }
}

/// Answers and commands the host routes to the bar's endpoint besides input:
/// the destinations a selection can move to, the outcome of an action, a
/// shortcut, and the visibility commands.
fn register_presentation_input(
    registry: &bmux_plugin::AttachPresentationInputRegistry,
    ui: &UiHandle,
) {
    register_visibility_commands(registry, ui);
    register_answer_command(registry, ui);
    registry.register_shortcut(input_endpoint(), {
        let ui = ui.clone();
        std::sync::Arc::new(move |event| Some(ui.event(event)).filter(|result| result.consumed))
    });
    registry.register_response(input_endpoint(), {
        let ui = ui.clone();
        std::sync::Arc::new(move |payload| {
            let Ok(workspaces) = bmux_plugin_sdk::decode_service_message::<
                Vec<workspaces_state::WorkspaceSummary>,
            >(payload) else {
                return AttachInputResult {
                    status_message: Some("Invalid workspace list response".into()),
                    ..Default::default()
                };
            };
            let current = ui.read(|companion| companion.workspace_id).flatten();
            ui.input(ui::Msg::Destinations(
                workspaces
                    .into_iter()
                    .filter(|workspace| Some(workspace.id) != current)
                    .map(|workspace| (workspace.id, workspace.name))
                    .collect(),
            ))
        })
    });
    registry.register_response(
        outcome_endpoint("close"),
        std::sync::Arc::new(|payload| AttachInputResult {
            status_message: close_outcome_status(payload),
            ..Default::default()
        }),
    );
    registry.register_response(
        outcome_endpoint("remove"),
        std::sync::Arc::new(|payload| AttachInputResult {
            status_message: remove_outcome_status(payload),
            ..Default::default()
        }),
    );
}

/// Answer `toggle`, `show` and `hide` in this runtime: what one attach client
/// shows is presentation state, not plugin state.
fn register_visibility_commands(
    registry: &bmux_plugin::AttachPresentationInputRegistry,
    ui: &UiHandle,
) {
    for name in VisibilityCommand::NAMES {
        let Some(command) = VisibilityCommand::from_name(name) else {
            continue;
        };
        let ui = ui.clone();
        registry.register_command(
            OWNER,
            name,
            std::sync::Arc::new(move |_| {
                let mut result = ui.input(ui::Msg::Visibility(command));
                result.consumed = true;
                result
            }),
        );
    }
}

/// Answer `answer` in this runtime: the question is shown here.
fn register_answer_command(registry: &bmux_plugin::AttachPresentationInputRegistry, ui: &UiHandle) {
    let ui = ui.clone();
    registry.register_command(
        OWNER,
        "answer",
        std::sync::Arc::new(move |_| {
            let mut result = ui.input(ui::Msg::FocusQuestion);
            result.consumed = true;
            result
        }),
    );
}

/// The tab bar's mounted UI.
type UiHandle = bmux_plugin_ui::UiHandle<CompanionState>;

/// The tab bar one attachment shows, and its subscriptions.
pub struct TabBarPresentation {
    // Held for its drop, which takes the bar's surfaces, layout and input down.
    #[cfg_attr(not(test), allow(dead_code))]
    ui: bmux_plugin_ui::MountedUi<CompanionState>,
    input: std::sync::Arc<bmux_plugin::AttachPresentationInputRegistry>,
    task: rt::JoinHandle<()>,
}

impl TabBarPresentation {
    /// Show the bar on the attachment that keeps `presentation`, following
    /// its state and presentation facts through `source`, and remembering
    /// visibility in `local_state_dir`.
    ///
    /// # Errors
    /// Returns configuration, subscription, publication or runtime errors.
    pub fn install(
        settings: Option<&bmux_toml::Value>,
        presentation: &KeptPresentation,
        source: &impl StateSource,
        local_state_dir: Option<std::path::PathBuf>,
    ) -> Result<Self, String> {
        let facts = follow_facts(source)?;
        Self::install_with_facts(settings, presentation, source, facts, local_state_dir)
    }

    fn install_with_facts(
        settings: Option<&bmux_toml::Value>,
        presentation: &KeptPresentation,
        source: &impl StateSource,
        fact_registry: std::sync::Arc<bmux_presentation_state::PresentationFactRegistry>,
        local_state_dir: Option<std::path::PathBuf>,
    ) -> Result<Self, String> {
        let settings = Settings::parse(settings).map_err(|error| error.to_string())?;
        require_runtime()?;
        let mut tabs_rx = follow_state(
            source,
            tabs_list::STATE_KIND.as_str(),
            tabs_list::TabListSnapshot {
                tabs: Vec::new(),
                revision: 0,
            },
        )?;
        let mut local_rx = follow_state(
            source,
            ATTACH_LOCAL_PRESENTATION_STATE_KIND.as_str(),
            AttachLocalPresentationSnapshot::initial(),
        )?;
        let mut selection_rx = follow_state(
            source,
            bmux_tabs_plugin_api::tabs_local_view::STATE_KIND.as_str(),
            bmux_tabs_plugin_api::tabs_local_view::TabSelection { context_id: None },
        )?;
        let mut workspaces_rx = follow_state(
            source,
            bmux_workspaces_plugin_api::workspaces_list::STATE_KIND.as_str(),
            bmux_workspaces_plugin_api::workspaces_list::WorkspaceListSnapshot {
                workspaces: Vec::new(),
                revision: 0,
            },
        )?;
        let mut sessions_rx = follow_state(
            source,
            whole_sessions_list_v1::STATE_KIND.as_str(),
            whole_sessions_list_v1::SessionListSnapshot {
                sessions: Vec::new(),
                revision: 0,
            },
        )?;
        let mut facts_rx = fact_registry.subscribe_changes();
        let mut companion = CompanionState::for_runtime(settings, local_state_dir);
        let mut external_feeds = ExternalFeeds::subscribe(source, &mut companion)?;
        companion.live_indicator = live_indicator::read(&fact_registry);
        companion
            .workspace_choices
            .clone_from(&workspaces_rx.borrow_and_update().workspaces);
        companion
            .sessions
            .clone_from(&sessions_rx.borrow_and_update().sessions);
        companion.selected_context_id = selection_rx.borrow_and_update().context_id;
        companion.replace_tabs(tabs_rx.borrow_and_update().as_ref().clone());
        companion.replace_local_presentation(local_rx.borrow_and_update().as_ref().clone());
        let ui = mount(presentation, companion);
        register_presentation_input(presentation.input(), &ui.handle());
        let task_owner = ui.handle();
        let task = rt::spawn_named("tab-bar-presentation", async move {
            loop {
                let update = switchy_async::select! {
                    update = external_feeds.next(&task_owner) => match update { Some(update) => update, None => break },
                    result = facts_rx.changed() => {
                        if result.is_err() { break; }
                        facts_rx.borrow_and_update();
                        PresentationUpdate::Indicator(live_indicator::read(&fact_registry))
                    }
                    result = workspaces_rx.changed() => {
                        if result.is_err() { break; }
                        PresentationUpdate::Workspaces(workspaces_rx.borrow_and_update().workspaces.clone())
                    }
                    result = sessions_rx.changed() => {
                        if result.is_err() { break; }
                        PresentationUpdate::Sessions(sessions_rx.borrow_and_update().sessions.clone())
                    }
                    result = tabs_rx.changed() => {
                        if result.is_err() { break; }
                        PresentationUpdate::Tabs(tabs_rx.borrow_and_update().as_ref().clone())
                    }
                    result = local_rx.changed() => {
                        if result.is_err() { break; }
                        PresentationUpdate::Local(Box::new(local_rx.borrow_and_update().as_ref().clone()))
                    }
                    result = selection_rx.changed() => {
                        if result.is_err() { break; }
                        PresentationUpdate::Selection(selection_rx.borrow_and_update().context_id)
                    }
                };
                apply_presentation_update(&task_owner, update);
            }
        });
        Ok(Self {
            ui,
            input: std::sync::Arc::clone(presentation.input()),
            task,
        })
    }
}

#[cfg(test)]
impl TabBarPresentation {
    /// Read the bar's state.
    fn read<T>(&self, read: impl FnOnce(&CompanionState) -> T) -> T {
        self.ui.read(read).expect("tab-bar state")
    }

    fn handle(&self) -> UiHandle {
        self.ui.handle()
    }
}

/// A bar shown on test-owned presentation resources, standing in for an
/// attachment: it publishes straight to them, and their input registry
/// reaches its own.
#[cfg(test)]
struct Installed {
    bar: TabBarPresentation,
    _presentation: std::sync::Arc<KeptPresentation>,
    _host: std::sync::Arc<bmux_plugin::attach_presentation_port::RegistryPresentationHost>,
}

#[cfg(test)]
impl std::ops::Deref for Installed {
    type Target = TabBarPresentation;
    fn deref(&self) -> &TabBarPresentation {
        &self.bar
    }
}

/// The in-process presentation of `resources`' attachment, with facts it
/// keeps on their bus.
#[cfg(test)]
fn in_process(
    resources: &bmux_plugin::AttachPresentationResources,
) -> (
    std::sync::Arc<KeptPresentation>,
    std::sync::Arc<bmux_plugin::attach_presentation_port::RegistryPresentationHost>,
) {
    let facts = std::sync::Arc::new(
        bmux_plugin::attach_presentation_port::AttachPresentationFacts::new(std::sync::Arc::clone(
            &resources.events,
        ))
        .expect("presentation facts"),
    );
    bmux_attach_input_protocol::kept::in_process(OWNER, resources, std::sync::Arc::default(), facts)
}

/// Show the bar on `resources`, following their bus.
#[cfg(test)]
async fn install_on(
    settings: Option<&bmux_toml::Value>,
    resources: &bmux_plugin::AttachPresentationResources,
) -> Result<Installed, String> {
    install_on_in(settings, resources, None).await
}

/// Show the bar on `resources`, remembering visibility in `local_state_dir`,
/// once it shows the tab list and terminal their bus hold now.
#[cfg(test)]
async fn install_on_in(
    settings: Option<&bmux_toml::Value>,
    resources: &bmux_plugin::AttachPresentationResources,
    local_state_dir: Option<std::path::PathBuf>,
) -> Result<Installed, String> {
    let (presentation, host) = in_process(resources);
    let source =
        bmux_attach_input_protocol::kept::BusSource(std::sync::Arc::clone(&resources.events));
    let bar = TabBarPresentation::install(settings, &presentation, &source, local_state_dir)?;
    settle(&bar, resources).await;
    Ok(Installed {
        bar,
        _presentation: presentation,
        _host: host,
    })
}

/// Wait until `bar` follows the tab list and terminal `resources`' bus holds.
#[cfg(test)]
async fn settle(bar: &TabBarPresentation, resources: &bmux_plugin::AttachPresentationResources) {
    let tabs = resources
        .events
        .subscribe_state::<tabs_list::TabListSnapshot>(&tabs_list::STATE_KIND)
        .ok()
        .map(|(tabs, _)| tabs.as_ref().clone());
    let local = resources
        .events
        .subscribe_state::<AttachLocalPresentationSnapshot>(&ATTACH_LOCAL_PRESENTATION_STATE_KIND)
        .ok()
        .map(|(local, _)| local.as_ref().clone());
    bmux_test_support::wait::until_async(
        "the bar follows its attachment",
        || {
            bar.read(|companion| {
                tabs.as_ref().is_none_or(|tabs| companion.catalog == *tabs)
                    && local
                        .as_ref()
                        .is_none_or(|local| companion.local_presentation == *local)
            })
        },
        switchy_async::task::yield_now,
    )
    .await;
}

/// Show the bar on `resources`, reading facts from `facts`.
#[cfg(test)]
async fn install_on_with_facts(
    settings: Option<&bmux_toml::Value>,
    resources: &bmux_plugin::AttachPresentationResources,
    facts: std::sync::Arc<PresentationFactRegistry>,
) -> Result<Installed, String> {
    let (presentation, host) = in_process(resources);
    let source =
        bmux_attach_input_protocol::kept::BusSource(std::sync::Arc::clone(&resources.events));
    let bar =
        TabBarPresentation::install_with_facts(settings, &presentation, &source, facts, None)?;
    settle(&bar, resources).await;
    Ok(Installed {
        bar,
        _presentation: presentation,
        _host: host,
    })
}

/// The presentation's task runs on the host runtime through plug-rt; refuse
/// to install where there is none instead of never updating.
fn require_runtime() -> Result<(), String> {
    if rt::runtime_available() {
        Ok(())
    } else {
        Err("tab-bar presentation requires an async runtime".to_string())
    }
}

impl Drop for TabBarPresentation {
    fn drop(&mut self) {
        self.task.abort();
        // The mounted UI takes its surfaces, layout and input down with it.
        self.input.remove_commands(OWNER);
    }
}

/// Mount `companion` as the bar's UI on `presentation`: the strip in its
/// layout split, input at the bar's endpoint.
fn mount(
    presentation: &KeptPresentation,
    companion: CompanionState,
) -> bmux_plugin_ui::MountedUi<CompanionState> {
    bmux_plugin_ui::MountedUi::mount(&presentation.scope(), companion, ui_mount(), None)
}

/// Where the bar's UI is shown: the strip in its layout split, taking input
/// at the bar's endpoint.
fn ui_mount() -> bmux_plugin_ui::Mount {
    bmux_plugin_ui::Mount::new(
        OWNER,
        SURFACE_ID,
        bmux_plugin::surface::PluginSurfaceTarget::Layout(PluginLayoutId::new(OWNER, LAYOUT_ID)),
    )
    .input(input_endpoint())
}

/// Forwarded server state feeds: plugin-contributed status items and toasts,
/// and this attachment's personal tab view projection.
struct ExternalFeeds {
    status_items:
        switchy_async::sync::watch::Receiver<std::sync::Arc<status_items_list::StatusItemSnapshot>>,
    notifications: switchy_async::sync::watch::Receiver<
        std::sync::Arc<notifications_list::NotificationSnapshot>,
    >,
    /// Delivered only to this attachment by the server's instance.
    questions:
        switchy_async::sync::watch::Receiver<std::sync::Arc<questions_list::QuestionSnapshot>>,
    /// Delivered only to this attachment by the tabs plugin; the runtime's
    /// generic forwarded-event path decodes it into this channel.
    personal:
        switchy_async::sync::watch::Receiver<std::sync::Arc<personal_view::PersonalViewProjection>>,
}

impl ExternalFeeds {
    /// Follow the feeds and seed `companion` with their first values.
    fn subscribe(
        source: &impl StateSource,
        companion: &mut CompanionState,
    ) -> Result<Self, String> {
        let mut status_items = follow_state(
            source,
            status_items_list::STATE_KIND.as_str(),
            status_items_list::StatusItemSnapshot {
                items: Vec::new(),
                revision: 0,
            },
        )?;
        let mut notifications = follow_state(
            source,
            notifications_list::STATE_KIND.as_str(),
            notifications_list::NotificationSnapshot {
                notifications: Vec::new(),
                revision: 0,
            },
        )?;
        let mut questions = follow_state(
            source,
            questions_list::STATE_KIND.as_str(),
            questions_list::QuestionSnapshot {
                questions: Vec::new(),
            },
        )?;
        let mut personal = follow_state(
            source,
            personal_view::STATE_KIND.as_str(),
            personal_tabs::no_projection(),
        )?;
        companion.replace_status_items(&status_items.borrow_and_update());
        companion.replace_notifications(&notifications.borrow_and_update());
        companion.question.replace(&questions.borrow_and_update());
        companion.replace_personal(personal.borrow_and_update().as_ref().clone());
        Ok(Self {
            status_items,
            notifications,
            questions,
            personal,
        })
    }

    /// Next feed update, or a tick when the owner's next toast expires.
    /// `None` means a feed closed and the presentation task should stop.
    async fn next(&mut self, ui: &UiHandle) -> Option<PresentationUpdate> {
        let toast_wake = next_toast_wake(ui);
        switchy_async::select! {
            () = async {
                match toast_wake {
                    Some(delay) => rt::time::sleep(delay).await,
                    None => std::future::pending().await,
                }
            } => Some(PresentationUpdate::ToastExpiry),
            result = self.status_items.changed() => result.ok().map(|()| {
                PresentationUpdate::StatusItems(self.status_items.borrow_and_update().as_ref().clone())
            }),
            result = self.notifications.changed() => result.ok().map(|()| {
                PresentationUpdate::Notifications(self.notifications.borrow_and_update().as_ref().clone())
            }),
            result = self.questions.changed() => result.ok().map(|()| {
                PresentationUpdate::Questions(self.questions.borrow_and_update().as_ref().clone())
            }),
            result = self.personal.changed() => result.ok().map(|()| {
                PresentationUpdate::Personal(Box::new(self.personal.borrow_and_update().as_ref().clone()))
            }),
        }
    }
}

/// Delay until the next visible toast or undo hint expires, if any.
fn next_toast_wake(ui: &UiHandle) -> Option<Duration> {
    let now = external::now_unix_ms();
    let expiry = ui.read(|companion| {
        let toast = companion
            .settings
            .notifications
            .enabled
            .then(|| toasts::next_expiry_ms(&companion.notifications, now))
            .flatten();
        let hint = personal_tabs::undo_hint_expiry_ms(companion.personal.as_ref(), now);
        toast.into_iter().chain(hint).min()
    })??;
    Some(Duration::from_millis(expiry.saturating_sub(now).max(1)))
}

enum PresentationUpdate {
    ToastExpiry,
    StatusItems(status_items_list::StatusItemSnapshot),
    Notifications(notifications_list::NotificationSnapshot),
    Questions(questions_list::QuestionSnapshot),
    Indicator(Option<live_indicator::LiveIndicator>),
    Sessions(Vec<whole_sessions_list_v1::SessionEntry>),
    Workspaces(Vec<workspaces_state::WorkspaceSummary>),
    Tabs(tabs_list::TabListSnapshot),
    Personal(Box<personal_view::PersonalViewProjection>),
    Local(Box<AttachLocalPresentationSnapshot>),
    Selection(Option<Uuid>),
}

fn apply_presentation_update(ui: &UiHandle, update: PresentationUpdate) {
    ui.update(|companion| match update {
        // The view drops expired toasts and hints by the clock.
        PresentationUpdate::ToastExpiry => {}
        PresentationUpdate::StatusItems(snapshot) => {
            companion.replace_status_items(&snapshot);
        }
        PresentationUpdate::Notifications(snapshot) => {
            companion.replace_notifications(&snapshot);
        }
        PresentationUpdate::Questions(snapshot) => companion.question.replace(&snapshot),
        PresentationUpdate::Indicator(indicator) => companion.live_indicator = indicator,
        PresentationUpdate::Sessions(sessions) => companion.sessions = sessions,
        PresentationUpdate::Workspaces(workspaces) => companion.workspace_choices = workspaces,
        PresentationUpdate::Tabs(snapshot) => companion.replace_tabs(snapshot),
        PresentationUpdate::Personal(projection) => companion.replace_personal(*projection),
        PresentationUpdate::Local(snapshot) => companion.replace_local_presentation(*snapshot),
        PresentationUpdate::Selection(context_id) => {
            if companion.selected_context_id == context_id {
                return;
            }
            companion.selected_context_id = context_id;
            companion.editing_tab_id = None;
            companion.menu_tab_id = None;
            companion.pointer_source = None;
            companion.drag_target = None;
            companion.scroll_anchor = None;
            companion.reproject_tabs();
        }
    });
}

fn layout_request(settings: &Settings) -> PluginLayoutRequest {
    PluginLayoutRequest::split(
        PluginLayoutId::new(OWNER, LAYOUT_ID),
        settings.order,
        match settings.placement {
            Placement::Top => LayoutEdge::Top,
            Placement::Bottom => LayoutEdge::Bottom,
        },
        LayoutExtent::Cells(settings.height),
    )
}

/// The layout request for the bar's visibility: a hidden bar keeps its
/// identity and order but allocates no rows.
fn companion_layout_request(settings: &Settings, visible: bool) -> PluginLayoutRequest {
    if visible {
        layout_request(settings)
    } else {
        PluginLayoutRequest::hidden(PluginLayoutId::new(OWNER, LAYOUT_ID), settings.order)
    }
}

#[cfg(test)]
fn compact_fact(
    facts: &PresentationFactRegistry,
    tab: &tabs_list::TabListEntry,
) -> Option<PresentationFact> {
    let entity = PresentationEntityRef::new("bmux.tabs", tab.id.to_string());
    facts
        .facts_for_entity(&entity)
        .into_iter()
        .map(|(_, fact)| fact)
        .max_by(|left, right| {
            (left.priority, compact_role_rank(left.role), &left.key).cmp(&(
                right.priority,
                compact_role_rank(right.role),
                &right.key,
            ))
        })
}

#[cfg(test)]
const fn compact_role_rank(role: PresentationFactRole) -> u8 {
    match role {
        PresentationFactRole::Neutral => 0,
        PresentationFactRole::Idle => 1,
        PresentationFactRole::Active => 2,
        PresentationFactRole::Success => 3,
        PresentationFactRole::Warning => 4,
        PresentationFactRole::Attention => 5,
        PresentationFactRole::Error => 6,
    }
}

#[cfg(test)]
const fn compact_fact_style(role: PresentationFactRole, fallback: RenderStyle) -> RenderStyle {
    match role {
        PresentationFactRole::Neutral => fallback,
        PresentationFactRole::Idle => fallback.dim(),
        PresentationFactRole::Active => fallback.named_foreground(RenderNamedColor::BrightCyan),
        PresentationFactRole::Success => fallback.named_foreground(RenderNamedColor::BrightGreen),
        PresentationFactRole::Warning => fallback.named_foreground(RenderNamedColor::BrightYellow),
        PresentationFactRole::Attention => {
            fallback.named_foreground(RenderNamedColor::BrightMagenta)
        }
        PresentationFactRole::Error => fallback.named_foreground(RenderNamedColor::BrightRed),
    }
}

#[cfg(test)]
fn truncate_to_width(value: &str, maximum: usize) -> String {
    let mut result = String::new();
    let mut width = 0_usize;
    for grapheme in bmux_unicode_segmentation::graphemes(value) {
        let cell_width = bmux_cell_geometry::grapheme_width(grapheme);
        if width.saturating_add(cell_width) > maximum {
            break;
        }
        result.push_str(grapheme);
        width = width.saturating_add(cell_width);
    }
    result
}

#[cfg(test)]
fn tab_label(
    facts: &PresentationFactRegistry,
    settings: &Settings,
    tab: &tabs_list::TabListEntry,
    index: usize,
) -> String {
    const INDEX_TOKEN: &str = concat!("{", "index}");
    const INDEX0_TOKEN: &str = concat!("{", "index0}");
    const SESSION_TOKEN: &str = concat!("{", "session}");
    const MARKER_TOKEN: &str = concat!("{", "marker}");
    const FACT_TOKEN: &str = concat!("{", "fact}");
    let display_index = index.saturating_add(1).to_string();
    let zero_index = index.to_string();
    let marker = if tab.active { "*" } else { "" };
    let session = "";
    let fact = settings
        .show_compact_facts
        .then(|| compact_fact(facts, tab))
        .flatten();
    let label = settings
        .label_template
        .replace("{{", "\u{0}")
        .replace("}}", "\u{1}")
        .replace(INDEX_TOKEN, &display_index)
        .replace(INDEX0_TOKEN, &zero_index)
        .replace("{name}", &tab.name)
        .replace(SESSION_TOKEN, session)
        .replace(MARKER_TOKEN, marker)
        .replace("{id}", &tab.id.to_string())
        .replace("{active}", if tab.active { "active" } else { "idle" })
        .replace(
            FACT_TOKEN,
            fact.as_ref().map_or("", |fact| fact.short_text.as_str()),
        )
        .replace('\u{0}', "{")
        .replace('\u{1}', "}");
    truncate_to_width(
        &label,
        settings.maximum_label_width.map_or(usize::MAX, usize::from),
    )
}

#[derive(Clone, Copy)]
struct BarStyles {
    base: RenderStyle,
    active: RenderStyle,
    inactive: RenderStyle,
    hovered_active: RenderStyle,
    hovered_inactive: RenderStyle,
    editing: RenderStyle,
    mode: RenderStyle,
    module: RenderStyle,
    overflow: RenderStyle,
}

impl BarStyles {
    #[allow(clippy::similar_names)] // Foreground/background pairs intentionally mirror legacy color roles.
    fn resolve(settings: &Settings, local: &AttachLocalPresentationSnapshot) -> Self {
        let color = |value: Option<&str>, fallback: (u8, u8, u8)| {
            value.and_then(parse_hex_color).unwrap_or(fallback)
        };
        let bar_bg = color(
            settings.colors.bar_bg.as_deref(),
            parse_hex_color(&local.status_background).unwrap_or((30, 30, 30)),
        );
        let bar_fg = color(
            settings.colors.bar_fg.as_deref(),
            parse_hex_color(&local.status_foreground).unwrap_or((220, 220, 220)),
        );
        let active_bg = color(
            settings.colors.tab_active_bg.as_deref(),
            parse_hex_color(&local.status_active).unwrap_or((110, 170, 240)),
        );
        let active_fg = color(
            settings.colors.tab_active_fg.as_deref(),
            parse_hex_color(&local.background).unwrap_or((20, 20, 20)),
        );
        let inactive_bg = color(settings.colors.tab_inactive_bg.as_deref(), (48, 48, 48));
        let inactive_fg = color(settings.colors.tab_inactive_fg.as_deref(), bar_fg);
        let hovered_active_bg = color(
            settings.colors.tab_active_hover_bg.as_deref(),
            adjust_rgb(active_bg, 12),
        );
        let hovered_active_fg = color(settings.colors.tab_active_hover_fg.as_deref(), active_fg);
        let hovered_inactive_bg = color(
            settings.colors.tab_hover_bg.as_deref(),
            adjust_rgb(inactive_bg, 18),
        );
        let hovered_inactive_fg = color(settings.colors.tab_hover_fg.as_deref(), inactive_fg);
        let module_bg = color(settings.colors.module_bg.as_deref(), bar_bg);
        let module_fg = color(settings.colors.module_fg.as_deref(), bar_fg);
        let overflow_bg = color(
            settings.colors.overflow_bg.as_deref(),
            adjust_rgb(bar_bg, 26),
        );
        let overflow_fg = color(settings.colors.overflow_fg.as_deref(), bar_fg);
        let style = |foreground: (u8, u8, u8), background: (u8, u8, u8)| {
            RenderStyle::new()
                .rgb_foreground(foreground.0, foreground.1, foreground.2)
                .rgb_background(background.0, background.1, background.2)
        };
        let mut active = style(active_fg, active_bg);
        active.bold = settings.bold_active;
        active.underline = settings.underline_active;
        let mut inactive = style(inactive_fg, inactive_bg);
        inactive.dim = settings.dim_inactive;
        let mut hovered_active = style(hovered_active_fg, hovered_active_bg);
        hovered_active.bold = settings.bold_active;
        hovered_active.underline = settings.underline_active;
        let mut hovered_inactive = style(hovered_inactive_fg, hovered_inactive_bg);
        // Inactive tabs are dimmed by default; undimming on hover is part of
        // the legacy visual contract and keeps hover visible on low-contrast themes.
        hovered_inactive.dim = false;
        let mode_bg = parse_hex_color(&local.status_mode).unwrap_or(active_bg);
        let mode_fg = parse_hex_color(&local.background).unwrap_or(active_fg);
        Self {
            base: style(bar_fg, bar_bg),
            active,
            inactive,
            hovered_active,
            hovered_inactive,
            editing: style(active_bg, active_fg),
            mode: style(mode_fg, mode_bg).bold(),
            module: style(module_fg, module_bg),
            overflow: style(overflow_fg, overflow_bg),
        }
    }

    const fn for_kind(self, kind: projection::SegmentKind) -> RenderStyle {
        match kind {
            projection::SegmentKind::Base | projection::SegmentKind::Workspace => self.base,
            projection::SegmentKind::EditingWorkspace | projection::SegmentKind::EditingTab => {
                self.editing
            }
            projection::SegmentKind::ActiveTab => self.active,
            projection::SegmentKind::InactiveTab => self.inactive,
            projection::SegmentKind::HoveredActiveTab => self.hovered_active,
            projection::SegmentKind::HoveredInactiveTab => self.hovered_inactive,
            projection::SegmentKind::Mode => self.mode,
            projection::SegmentKind::Module => self.module,
            projection::SegmentKind::StatusModule(tone) => match tone {
                projection::StatusTone::Info => {
                    self.module.named_foreground(RenderNamedColor::BrightCyan)
                }
                projection::StatusTone::Success => {
                    self.module.named_foreground(RenderNamedColor::BrightGreen)
                }
                projection::StatusTone::Warning => {
                    self.module.named_foreground(RenderNamedColor::BrightYellow)
                }
                projection::StatusTone::Critical => self
                    .module
                    .named_foreground(RenderNamedColor::BrightRed)
                    .bold(),
            },
            projection::SegmentKind::Overflow => self.overflow,
        }
    }
}

fn parse_hex_color(value: &str) -> Option<(u8, u8, u8)> {
    let hex = value.strip_prefix('#').unwrap_or(value);
    if hex.len() != 6 {
        return None;
    }
    Some((
        u8::from_str_radix(&hex[0..2], 16).ok()?,
        u8::from_str_radix(&hex[2..4], 16).ok()?,
        u8::from_str_radix(&hex[4..6], 16).ok()?,
    ))
}

fn adjust_rgb(value: (u8, u8, u8), delta: i16) -> (u8, u8, u8) {
    let adjust =
        |channel: u8| u8::try_from((i16::from(channel) + delta).clamp(0, 255)).unwrap_or(channel);
    (adjust(value.0), adjust(value.1), adjust(value.2))
}

fn projection_interaction<'a>(
    state: &'a CompanionState,
    status_items: &'a [status_items_list::StatusItem],
) -> projection::ProjectionInteraction<'a> {
    projection::ProjectionInteraction {
        live_indicator: state
            .live_indicator
            .map(live_indicator::LiveIndicator::label),
        measurements: Some(&state.measurements),
        scroll_anchor: state.scroll_anchor,
        editing_tab_id: state.editing_tab_id,
        edit_text: Some(state.edit_buffer.text()),
        edit_selection: state
            .edit_buffer
            .selection()
            .map(|selection| (selection.start, selection.end)),
        menu_tab_id: state.menu_tab_id.filter(|_| !state.menu.workspace),
        menu_selected: state.menu.focused,
        workspace_label: state.workspace_label.as_deref(),
        editing_workspace: state.editing_workspace_id.is_some(),
        status_items,
    }
}

/// How a hovered tab looks, painted by the host: the tab's own style becomes its
/// hovered style (a multi-selected tab keeps its underline and bold), with no
/// round trip through this producer.
fn hover_states(
    settings: &Settings,
    styles: &BarStyles,
) -> bmux_plugin::surface::PluginSurfaceRegionStates {
    use bmux_presentation_scene::StateStyle;
    if !settings.hover_highlight {
        return bmux_plugin::surface::PluginSurfaceRegionStates::default();
    }
    let selected = |style: RenderStyle| style.underline().bold();
    bmux_plugin::surface::PluginSurfaceRegionStates {
        hover: vec![
            StateStyle::swap(styles.active, styles.hovered_active),
            StateStyle::swap(styles.inactive, styles.hovered_inactive),
            StateStyle::swap(selected(styles.active), selected(styles.hovered_active)),
            StateStyle::swap(selected(styles.inactive), selected(styles.hovered_inactive)),
        ],
        ..bmux_plugin::surface::PluginSurfaceRegionStates::default()
    }
}

fn command_invocation<Endpoint: TypedServiceEndpoint>(
    request: &Endpoint::Request,
) -> Option<AttachInputServiceInvocation> {
    let payload = bmux_plugin_sdk::encode_service_message(request).ok()?;
    let payload = bmux_plugin_sdk::service_contract::encode(
        Endpoint::INTERFACE_ID.as_str(),
        Endpoint::SERVICE_CONTRACT,
        &payload,
    )
    .ok()?;
    Some(AttachInputServiceInvocation {
        response_endpoint: None,
        endpoint: bmux_plugin::AttachInputEndpoint {
            capability: Endpoint::CAPABILITY.to_string(),
            interface_id: Endpoint::INTERFACE_ID.to_string(),
            operation: Endpoint::OPERATION.to_string(),
        },
        payload,
    })
}

/// The personal `move-tab` position for dropping `source` beside `target`
/// in the strip's order: the tab it ends up before, or `None` for the end.
fn personal_drop_before(
    tabs: &[tabs_list::TabListEntry],
    source: Uuid,
    target: Uuid,
    side: projection::DropSide,
) -> Option<Uuid> {
    match side {
        projection::DropSide::Before => Some(target),
        projection::DropSide::After => tabs
            .iter()
            .skip_while(|tab| tab.id != target)
            .skip(1)
            .find(|tab| tab.id != source)
            .map(|tab| tab.id),
    }
}

/// Open the inline editor on `target`: for its shared name (a rename for
/// everyone), or, with `personal`, for this view's personal label of it.
/// Returns whether the tab is shown.
fn start_tab_editor(companion: &mut CompanionState, target: Uuid, personal: bool) -> bool {
    let Some(shown) = companion.snapshot.tabs.iter().find(|tab| tab.id == target) else {
        return false;
    };
    // The strip shows labels; a rename for everyone edits the shared name.
    let text = if personal {
        shown.name.clone()
    } else {
        companion
            .catalog
            .tabs
            .iter()
            .find(|tab| tab.id == target)
            .map_or_else(|| shown.name.clone(), |tab| tab.name.clone())
    };
    companion.editing_tab_id = Some(target);
    companion.editing_label = personal;
    companion.edit_buffer = bmux_text_edit::TextEditBuffer::from_text(text).into();
    companion.edit_buffer.select_all();
    true
}

fn rename_tab_invocation(tab_id: Uuid, name: String) -> Option<AttachInputServiceInvocation> {
    command_invocation::<tabs_commands::client::RenameTabByIdEndpoint>(
        &tabs_commands::client::RenameTabByIdRequest { id: tab_id, name },
    )
}

/// Set (or, with `None`, clear) this view's personal label of `tab`.
fn label_invocation(tab: Uuid, label: Option<String>) -> Option<AttachInputServiceInvocation> {
    command_invocation::<tabs_personal_labels::client::SetLabelEndpoint>(
        &tabs_personal_labels::client::SetLabelRequest {
            context_id: tab,
            label,
        },
    )
}

fn cancel_rename(companion: &mut CompanionState) -> bool {
    companion.editing_label = false;
    let editing =
        companion.editing_tab_id.take().is_some() | companion.editing_workspace_id.take().is_some();
    if editing {
        companion.edit_buffer.clear();
    }
    editing
}

#[cfg(test)]
fn decode_action_payload<T: serde::de::DeserializeOwned>(
    invocation: &AttachInputServiceInvocation,
) -> Result<T, Box<bmux_plugin_sdk::PluginError>> {
    let contract = match invocation.endpoint.interface_id.as_str() {
        id if id == tabs_commands::INTERFACE_ID.as_str() => tabs_commands::SERVICE_CONTRACT,
        id if id == workspaces_commands::INTERFACE_ID.as_str() => {
            workspaces_commands::SERVICE_CONTRACT
        }
        id if id == tabs_personal_actions::INTERFACE_ID.as_str() => {
            tabs_personal_actions::SERVICE_CONTRACT
        }
        id if id == tabs_personal_labels::INTERFACE_ID.as_str() => {
            tabs_personal_labels::SERVICE_CONTRACT
        }
        id if id == contract::presentation_actions::INTERFACE_ID.as_str() => {
            contract::presentation_actions::SERVICE_CONTRACT
        }
        _ => panic!("unexpected test action interface"),
    };
    let payload = bmux_plugin_sdk::service_contract::decode_for(
        &invocation.endpoint.interface_id,
        contract,
        &invocation.payload,
    )?;
    bmux_plugin_sdk::decode_service_message(payload).map_err(Box::new)
}

#[cfg(test)]
mod tests {
    use bmux_plugin::surface::{PluginSurface, PluginSurfaceSnapshot};

    /// Everything a surface paints: its plain ops, then its keyed items.
    pub fn surface_ops(surface: &PluginSurface) -> Vec<RenderOp> {
        surface
            .ops
            .iter()
            .cloned()
            .chain(surface.items.iter().filter_map(|item| match &item.item {
                bmux_plugin::RenderLayerItem::Op(op) => Some(op.clone()),
                bmux_plugin::RenderLayerItem::Graphic(_)
                | bmux_plugin::RenderLayerItem::Embed(_)
                | bmux_plugin::RenderLayerItem::Picture(_) => None,
            }))
            .collect()
    }

    /// The surfaces the bar publishes for `state`, drawn `cx` big (zero
    /// sizes: as big as it needs, as before the host allocates it).
    pub fn rendered(state: &CompanionState, cx: bmux_plugin_ui::ViewCx) -> Vec<PluginSurface> {
        let mut ui = bmux_plugin_ui::UiRuntime::new(state.clone(), ui_mount());
        let registry = bmux_plugin::surface::PluginSurfaceRegistry::new(16);
        registry
            .apply(OWNER, ui.resize(cx.width, cx.height))
            .expect("the bar's publication is valid");
        registry
            .surface_arcs()
            .into_iter()
            .map(|surface| surface.as_ref().clone())
            .collect()
    }

    /// The strip the bar publishes for `state`, drawn `cx` big.
    pub fn rendered_strip(state: &CompanionState, cx: bmux_plugin_ui::ViewCx) -> PluginSurface {
        rendered(state, cx)
            .into_iter()
            .find(|surface| surface.id.local_id == SURFACE_ID)
            .expect("the strip")
    }

    /// The bar's surface with owner-local id `local_id`.
    pub fn owner_surface(
        resources: &bmux_plugin::AttachPresentationResources,
        local_id: &str,
    ) -> Option<PluginSurface> {
        resources
            .surfaces
            .owner_snapshot(OWNER)?
            .surfaces
            .into_iter()
            .find(|surface| surface.id.local_id == local_id)
    }

    /// The target the host would address a hook string's region with, for
    /// tests that build events by hand. Without a typed key, producers resolve
    /// the owner-local region id.
    pub fn hook_target(hook: &str) -> Option<bmux_plugin::AttachInputTarget> {
        let rest = hook.strip_prefix("bmux.tab_bar:")?;
        let (surface, region) = rest.split_once(':')?;
        Some(bmux_plugin::AttachInputTarget {
            surface: surface.to_string(),
            region: region.to_string(),
            revision: 0,
            key: None,
        })
    }

    #[test]
    fn close_and_remove_answers_report_only_refusals() {
        let ok = bmux_plugin_sdk::encode_service_message(&Ok::<_, tabs_commands::TabError>(
            tabs_commands::TabAck { ok: true, id: None },
        ))
        .unwrap();
        assert_eq!(close_outcome_status(&ok), None);
        let denied = bmux_plugin_sdk::encode_service_message(&Err::<tabs_commands::TabAck, _>(
            tabs_commands::TabError::Denied {
                reason: "not yours".into(),
            },
        ))
        .unwrap();
        assert_eq!(
            close_outcome_status(&denied).as_deref(),
            Some("Close for everyone was not allowed: not yours")
        );
        let failed = bmux_plugin_sdk::encode_service_message(&Err::<tabs_commands::TabAck, _>(
            tabs_commands::TabError::Failed {
                reason: "session refused to stop".into(),
            },
        ))
        .unwrap();
        assert_eq!(
            close_outcome_status(&failed).as_deref(),
            Some("Close for everyone failed: session refused to stop")
        );
        let refused = bmux_plugin_sdk::encode_service_message(&Err::<
            bmux_tabs_plugin_api::tabs_personal_commands::PersonalAck,
            _,
        >(
            bmux_tabs_plugin_api::tabs_personal_attachment::PersonalAttachmentError::NoAttachment,
        ))
        .unwrap();
        assert_eq!(
            remove_outcome_status(&refused).as_deref(),
            Some("Remove from view failed: NoAttachment")
        );
    }

    #[test]
    fn shared_definition_preserves_contract_and_capability_requirements() {
        let definition = plugin_definition();
        let manifest =
            bmux_plugin::PluginManifest::from_toml_str(crate::declaration::PLUGIN_MANIFEST)
                .unwrap();
        assert_eq!(definition.metadata.plugin_id, manifest.id);
        assert_eq!(
            definition.metadata.required_capabilities,
            manifest
                .required_capabilities
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            definition.metadata.contracts[0].interface_id,
            "presentation-actions/v2"
        );
        assert_eq!(definition.metadata.contracts[0].major, 2);
        // The embedded manifest is the generated one plus the generated
        // contract evidence hosts need to route checked frames.
        let modeled = definition
            .declarations()
            .unwrap()
            .modeled_service_contracts
            .into_iter()
            .map(|contract| contract.interface_id)
            .collect::<Vec<_>>();
        let generated = crate::declaration::SERVICE_CONTRACTS
            .iter()
            .map(|descriptor| descriptor.interface_id.as_str().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(modeled, generated);
    }

    #[test]
    fn retained_actions_bind_generated_request_and_interface_before_effects() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let request = tabs_commands::client::SwitchTabRequest {
            target: "target".into(),
        };
        let invocation =
            command_invocation::<tabs_commands::client::SwitchTabEndpoint>(&request).unwrap();
        assert_eq!(
            invocation.endpoint.interface_id,
            tabs_commands::INTERFACE_ID.as_str()
        );
        let effects = AtomicUsize::new(0);
        let dispatch = |payload: &[u8]| -> Result<(), Box<bmux_plugin_sdk::PluginError>> {
            let payload = bmux_plugin_sdk::service_contract::decode_for(
                tabs_commands::INTERFACE_ID.as_str(),
                tabs_commands::SERVICE_CONTRACT,
                payload,
            )?;
            let decoded: tabs_commands::client::SwitchTabRequest =
                bmux_plugin_sdk::decode_service_message(payload)?;
            assert_eq!(decoded.target, "target");
            effects.fetch_add(1, Ordering::SeqCst);
            Ok(())
        };
        let raw = bmux_plugin_sdk::encode_service_message(&request).unwrap();
        assert!(dispatch(&raw).is_err());
        let mismatched = bmux_plugin_sdk::service_contract::encode(
            tabs_commands::INTERFACE_ID.as_str(),
            &[0; 32],
            &raw,
        )
        .unwrap();
        assert!(dispatch(&mismatched).is_err());
        let wrong_interface = bmux_plugin_sdk::service_contract::encode(
            "old-actions/v1",
            tabs_commands::SERVICE_CONTRACT,
            &raw,
        )
        .unwrap();
        assert!(dispatch(&wrong_interface).is_err());
        assert_eq!(effects.load(Ordering::SeqCst), 0);
        dispatch(&invocation.payload).unwrap();
        assert_eq!(effects.load(Ordering::SeqCst), 1);
        let rename = workspace_rename::invocation(Uuid::nil(), "new name".into()).unwrap();
        assert_eq!(
            rename.endpoint.interface_id,
            workspaces_commands::INTERFACE_ID.as_str()
        );
        let decoded: workspaces_commands::client::RenameWorkspaceRequest =
            decode_action_payload(&rename).unwrap();
        assert_eq!(decoded.name, "new name");
        assert!(
            <crate::contract::Contract as bmux_plugin_sdk::PluginContract>::service_contract_for(
                "presentation-actions/v2",
            )
            .is_some()
        );
        assert!(
            <crate::contract::Contract as bmux_plugin_sdk::PluginContract>::service_contract_for(
                "presentation-input",
            )
            .is_none()
        );
    }

    #[switchy_async::test]
    async fn attach_companion_republishes_indicator_without_local_input() {
        use bmux_presentation_state::{PresentationFactRegistry, PresentationFactSnapshot};

        // Isolated retained facts exercise the real attach companion subscription,
        // not a global publisher that could interfere with parallel UI tests.
        let facts = std::sync::Arc::new(PresentationFactRegistry::new());
        let resources = populated_resources(900);
        let presentation = install_on_with_facts(None, &resources, facts.clone())
            .await
            .unwrap();
        let baseline = resources.surfaces.owner_snapshot(OWNER).unwrap();
        let text = |snapshot: &PluginSurfaceSnapshot| {
            snapshot
                .surfaces
                .iter()
                .flat_map(surface_ops)
                .filter_map(|op| {
                    if let RenderOp::TextRun { text, .. } = op {
                        Some(text)
                    } else {
                        None
                    }
                })
                .collect::<String>()
        };
        assert!(!text(&baseline).contains("OFFLINE"));
        let mut previous_revision = baseline.revision;
        for (revision, label) in [
            (1, "LIVE"),
            (2, "PAUSED"),
            (3, "OFFLINE"),
            (4, "UNAVAILABLE"),
        ] {
            facts
                .publish_authorized(
                    "bmux.broadcast",
                    "bmux.broadcast",
                    PresentationFactSnapshot {
                        revision,
                        facts: vec![PresentationFact {
                            entity: PresentationEntityRef::new("bmux.broadcast", "indicator"),
                            key: "status".into(),
                            role: PresentationFactRole::Neutral,
                            short_text: label.into(),
                            detail_text: None,
                            icon_id: None,
                            priority: 0,
                        }],
                    },
                )
                .unwrap();
            switchy_async::time::timeout(bmux_test_support::wait::HANG_GUARD, async {
                loop {
                    let snapshot = resources.surfaces.owner_snapshot(OWNER).unwrap();
                    if snapshot.revision > previous_revision && text(&snapshot).contains(label) {
                        previous_revision = snapshot.revision;
                        break;
                    }
                    switchy_async::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        }
        facts.remove_producer("bmux.broadcast");
        switchy_async::time::timeout(bmux_test_support::wait::HANG_GUARD, async {
            loop {
                let snapshot = resources.surfaces.owner_snapshot(OWNER).unwrap();
                if snapshot.revision > previous_revision {
                    assert_eq!(text(&snapshot), text(&baseline));
                    break;
                }
                switchy_async::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        drop(presentation);
        assert!(resources.surfaces.owner_snapshot(OWNER).is_none());
    }

    #[test]
    fn manifest_declares_workspace_query_and_mutation_capabilities() {
        let manifest: bmux_toml::Value =
            bmux_toml::from_str(crate::declaration::PLUGIN_MANIFEST).unwrap();
        let required = manifest["required_capabilities"].as_array().unwrap();
        for capability in [
            workspaces_state::client::ListWorkspacesEndpoint::CAPABILITY,
            workspaces_state::client::GetWorkspaceEndpoint::CAPABILITY,
            workspaces_commands::client::MoveTabToWorkspaceEndpoint::CAPABILITY,
        ] {
            assert!(
                required
                    .iter()
                    .any(|value| value.as_str() == Some(capability.as_str())),
                "missing required capability {capability}"
            );
        }
    }

    fn scoped_resources() -> bmux_plugin::AttachPresentationResources {
        bmux_plugin_test::clock_in_milliseconds();
        let events = std::sync::Arc::new(bmux_plugin::EventBus::new());
        events.register_state_channel(
            tabs_list::STATE_KIND,
            tabs_list::TabListSnapshot {
                tabs: Vec::new(),
                revision: 0,
            },
        );
        events.register_state_channel(
            ATTACH_LOCAL_PRESENTATION_STATE_KIND,
            AttachLocalPresentationSnapshot::initial(),
        );
        events.register_state_channel(
            bmux_tabs_plugin_api::tabs_local_view::STATE_KIND,
            bmux_tabs_plugin_api::tabs_local_view::TabSelection { context_id: None },
        );
        bmux_plugin::AttachPresentationResources {
            layouts: std::sync::Arc::new(bmux_plugin::layout::PluginLayoutRegistry::new(64)),
            allocations: std::sync::Arc::new(bmux_plugin::layout::AllocationRegistry::default()),
            surfaces: std::sync::Arc::new(bmux_plugin::surface::PluginSurfaceRegistry::new(64)),
            input: std::sync::Arc::new(bmux_plugin::AttachPresentationInputRegistry::new()),
            events,
        }
    }

    fn bar_layout_shown(resources: &bmux_plugin::AttachPresentationResources) -> bool {
        let requests = resources.layouts.requests();
        assert_eq!(requests.len(), 1);
        match requests[0].operation {
            bmux_plugin::layout::LayoutOperation::Split { .. } => true,
            bmux_plugin::layout::LayoutOperation::Hidden => false,
            bmux_plugin::layout::LayoutOperation::Overlay => panic!("unexpected overlay"),
        }
    }

    fn bar_surface_ids(resources: &bmux_plugin::AttachPresentationResources) -> Vec<String> {
        resources
            .surfaces
            .owner_snapshot(OWNER)
            .map_or_default(|snapshot| {
                snapshot
                    .surfaces
                    .into_iter()
                    .filter(|surface| surface.visible)
                    .map(|surface| surface.id.local_id)
                    .collect()
            })
    }

    #[switchy_async::test]
    async fn visibility_commands_hide_the_bar_but_keep_toasts() {
        let fixture = Fixture::install(None).expect("install tab bar");
        let tab = Uuid::from_u128(0x600);
        seed_input_owner(&fixture.ui.handle(), tab);
        fixture.ui.update(|companion| {
            companion.replace_notifications(&notifications_list::NotificationSnapshot {
                notifications: vec![notifications_list::Notification {
                    id: Uuid::from_u128(0x601),
                    owner: "example.native".into(),
                    title: "built".into(),
                    body: None,
                    severity: status_items_list::Severity::Info,
                    created_at_ms: external::now_unix_ms(),
                    ttl_ms: 60_000,
                }],
                revision: 1,
            });
            companion.menu_tab_id = Some(tab);
        });
        assert!(bar_layout_shown(&fixture.resources));
        assert!(bar_surface_ids(&fixture.resources).contains(&"toasts".to_string()));

        let hidden = fixture
            .resources
            .input
            .command(OWNER, "hide", &[])
            .await
            .unwrap();
        assert!(hidden.consumed && hidden.dirty);
        assert!(!bar_layout_shown(&fixture.resources));
        assert_eq!(bar_surface_ids(&fixture.resources), ["toasts"]);
        let (menu, visible) = fixture
            .ui
            .read(|companion| (companion.menu_tab_id, companion.visible()))
            .unwrap();
        assert_eq!(menu, None);
        assert!(!visible);
        // Updates while hidden keep the bar hidden.
        fixture.publish(tabs_list::TabListSnapshot {
            tabs: Vec::new(),
            revision: 2,
        });
        assert!(!bar_layout_shown(&fixture.resources));
        assert_eq!(bar_surface_ids(&fixture.resources), ["toasts"]);

        let shown = fixture
            .resources
            .input
            .command(OWNER, "toggle", &[])
            .await
            .unwrap();
        assert!(shown.dirty);
        assert!(bar_layout_shown(&fixture.resources));
        assert!(bar_surface_ids(&fixture.resources).len() >= 2);
    }

    #[switchy_async::test]
    async fn runtime_install_remembers_visibility_unless_turned_off() {
        let directory =
            std::env::temp_dir().join(format!("bmux-tab-bar-visibility-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        let remember = bmux_toml::Value::Table(
            bmux_toml::from_str::<bmux_toml::Table>("remember_visibility = true").unwrap(),
        );
        let resources = scoped_resources;
        let install = async |settings, resources: &bmux_plugin::AttachPresentationResources| {
            install_on_in(settings, resources, Some(directory.clone()))
                .await
                .unwrap()
        };
        let first = resources();
        let installation = install(Some(&remember), &first).await;
        assert!(bar_layout_shown(&first));
        first.input.command(OWNER, "hide", &[]).await.unwrap();
        drop(installation);
        assert!(first.input.command(OWNER, "show", &[]).await.is_none());

        let restored = resources();
        let _restored = install(Some(&remember), &restored).await;
        assert!(!bar_layout_shown(&restored));

        // Remembering is the default.
        let by_default = resources();
        let _by_default = install(None, &by_default).await;
        assert!(!bar_layout_shown(&by_default));

        // Turned off, the configured default applies.
        let forgetful = bmux_toml::Value::Table(
            bmux_toml::from_str::<bmux_toml::Table>("remember_visibility = false").unwrap(),
        );
        let configured = resources();
        let _configured = install(Some(&forgetful), &configured).await;
        assert!(bar_layout_shown(&configured));

        let starts_hidden = bmux_toml::Value::Table(
            bmux_toml::from_str::<bmux_toml::Table>("visible = false").unwrap(),
        );
        let hidden = scoped_resources();
        let _hidden = install_on(Some(&starts_hidden), &hidden).await.unwrap();
        assert!(!bar_layout_shown(&hidden));
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn visibility_settings_must_be_booleans() {
        let invalid = bmux_toml::Value::Table(
            bmux_toml::from_str::<bmux_toml::Table>(r#"visible = "no""#).unwrap(),
        );
        assert!(Settings::parse(Some(&invalid)).is_err());
    }

    fn seed_input_owner(ui: &UiHandle, id: Uuid) {
        ui.update(|companion| seed_companion(companion, id));
    }

    fn seed_companion(companion: &mut CompanionState, id: Uuid) {
        companion.local_presentation.viewport_cols = 80;
        companion.local_presentation.viewport_rows = 24;
        companion.replace_tabs(tabs_list::TabListSnapshot {
            revision: 1,
            tabs: vec![tabs_list::TabListEntry {
                id,
                name: "original".to_string(),
                active: true,
                workspace: "default".to_string(),
                workspace_id: Uuid::nil(),
            }],
        });
    }

    /// A tab's region keeps its id while the strip republishes, so a drag
    /// that captured it keeps reaching it.
    #[switchy_async::test]
    async fn tab_regions_keep_their_ids_across_republications() {
        let resources = scoped_resources();
        let presentation = install_on(None, &resources).await.unwrap();
        let id = Uuid::from_u128(7);
        seed_input_owner(&presentation.handle(), id);
        let region = |resources: &bmux_plugin::AttachPresentationResources| {
            owner_surface(resources, SURFACE_ID)
                .unwrap()
                .interactive_regions
                .into_iter()
                .find(|region| region.local_id == format!("tab:{id}"))
                .map(|region| (region.rect, region.endpoint))
        };
        let first = region(&resources).expect("the tab takes input");
        assert_eq!(first.1, Some(input_endpoint()));
        presentation.handle().update(|companion| {
            companion.local_presentation.mode_label = "CHANGED".into();
        });
        assert_eq!(region(&resources), Some(first));
    }

    fn seed_rename_owner(presentation: &TabBarPresentation, id: Uuid) {
        presentation.handle().update(|companion| {
            companion.menu_tab_id = None;
            companion.editing_tab_id = Some(id);
            companion.edit_buffer = bmux_text_edit::TextEditBuffer::from_text("original").into();
            companion.edit_buffer.select_all();
        });
    }

    #[switchy_async::test]
    async fn ignored_pointer_events_remain_registered_local_declines() {
        let resources = scoped_resources();
        let presentation = install_on(None, &resources).await.unwrap();
        let id = Uuid::from_u128(7);
        seed_input_owner(&presentation.handle(), id);
        let mut event = AttachInputEvent {
            click_count: 0,
            target: crate::tests::hook_target(&format!("bmux.tab_bar:strip:tab:{id}")),
            hook_id: format!("bmux.tab_bar:strip:tab:{id}"),
            event_kind: "pointer".to_string(),
            phase: "up".to_string(),
            button: Some("middle".to_string()),
            key: None,
            col: Some(3),
            row: Some(0),
            wheel_delta: 0,
            modifiers: bmux_plugin::AttachInputModifiers::default(),
            focused_pane: None,
            hovered_pane: None,
            screen_col: None,
            screen_row: None,
            allocation: None,
        };
        let revision = resources.surfaces.owner_revision(OWNER);
        for phase in ["up", "leave", "wheel"] {
            event.phase = phase.to_string();
            let outcome = resources.input.dispatch(&input_endpoint(), &event).await;
            // A local decline must not be mistaken for an absent route and
            // retried as a remote presentation service invocation.
            assert!(outcome.is_registered(), "{phase}");
            assert!(outcome.into_result().is_none(), "{phase}");
        }
        event.hook_id = "bmux.tab_bar:strip:padding".to_string();
        event.target = crate::tests::hook_target(&event.hook_id);
        for phase in ["move", "down"] {
            event.phase = phase.to_string();
            let outcome = resources.input.dispatch(&input_endpoint(), &event).await;
            assert!(outcome.is_registered(), "padding {phase}");
            assert!(outcome.into_result().is_none(), "padding {phase}");
        }
        assert_eq!(resources.surfaces.owner_revision(OWNER), revision);
        event.hook_id = format!("bmux.tab_bar:strip:tab:{id}");
        event.target = crate::tests::hook_target(&event.hook_id);
        event.phase = "down".to_string();
        event.button = Some("right".to_string());
        let outcome = resources.input.dispatch(&input_endpoint(), &event).await;
        assert!(outcome.is_registered());
        let handled = outcome.into_result().unwrap();
        assert!(handled.consumed);
        assert!(handled.service_invocation.is_none());
    }

    #[switchy_async::test]
    async fn scoped_input_keeps_menu_paste_and_focus_on_the_owner() {
        let first_resources = scoped_resources();
        let second_resources = scoped_resources();
        let first = install_on(None, &first_resources).await.unwrap();
        let second = install_on(None, &second_resources).await.unwrap();
        let id = Uuid::from_u128(7);
        for presentation in [&first, &second] {
            seed_input_owner(&presentation.handle(), id);
        }
        let event = AttachInputEvent {
            target: crate::tests::hook_target(&format!("bmux.tab_bar:strip:tab:{id}")),
            hook_id: format!("bmux.tab_bar:strip:tab:{id}"),
            event_kind: "pointer".to_string(),
            phase: "down".to_string(),
            button: Some("right".to_string()),
            col: Some(3),
            row: Some(0),
            ..AttachInputEvent::default()
        };
        assert!(
            first_resources
                .input
                .invoke(&input_endpoint(), &event)
                .await
                .unwrap()
                .consumed
        );
        assert_eq!(first.read(|companion| companion.menu_tab_id), Some(id));
        assert!(second.read(|companion| companion.menu_tab_id).is_none());
        for presentation in [&first, &second] {
            seed_rename_owner(presentation, id);
        }
        assert!(
            first_resources
                .input
                .paste(&input_endpoint(), &event.hook_id, "first")
                .await
                .unwrap()
                .consumed
        );
        assert_eq!(
            first.read(|companion| companion.edit_buffer.clone()).text(),
            "first"
        );
        assert_eq!(
            second
                .read(|companion| companion.edit_buffer.clone())
                .text(),
            "original"
        );
        assert!(
            first_resources
                .input
                .notify_focus_lost(&input_endpoint(), &event.hook_id)
                .await
        );
        assert!(first.read(|companion| companion.editing_tab_id).is_none());
        assert_eq!(second.read(|companion| companion.editing_tab_id), Some(id));
    }

    async fn remove_open_menu_target(
        first_resources: &bmux_plugin::AttachPresentationResources,
        first: &TabBarPresentation,
        event: &mut AttachInputEvent,
    ) {
        event.event_kind = "pointer".into();
        event.phase = "down".into();
        assert!(
            first_resources
                .input
                .invoke(&input_endpoint(), event)
                .await
                .unwrap()
                .consumed
        );
        first_resources
            .events
            .publish_state(
                &tabs_list::STATE_KIND,
                tabs_list::TabListSnapshot {
                    tabs: Vec::new(),
                    revision: 2,
                },
            )
            .unwrap();
        switchy_async::time::timeout(bmux_test_support::wait::HANG_GUARD, async {
            loop {
                if first
                    .read(|companion| companion.snapshot.clone())
                    .tabs
                    .is_empty()
                {
                    break;
                }
                switchy_async::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        event.event_kind = "key".into();
        event.phase = "press".into();
        event.key = Some("enter".into());
        assert!(first.read(|companion| companion.menu_tab_id).is_none());
        assert!(
            !first_resources
                .surfaces
                .owner_snapshot(OWNER)
                .unwrap()
                .surfaces
                .iter()
                .any(|surface| surface.id.local_id == "menu")
        );
        let cancelled = first_resources.input.invoke(&input_endpoint(), event).await;
        assert!(cancelled.is_none_or(|result| result.service_invocation.is_none()));
    }

    fn populated_resources(base: u128) -> bmux_plugin::AttachPresentationResources {
        let resources = scoped_resources();
        resources
            .events
            .publish_state(
                &tabs_list::STATE_KIND,
                tabs_list::TabListSnapshot {
                    tabs: (0..20)
                        .map(|index| tabs_list::TabListEntry {
                            id: Uuid::from_u128(base + index),
                            name: format!("long-tab-{index}"),
                            active: index == 0,
                            workspace: "default".into(),
                            workspace_id: Uuid::nil(),
                        })
                        .collect(),
                    revision: 1,
                },
            )
            .unwrap();
        resources
            .events
            .publish_state(
                &ATTACH_LOCAL_PRESENTATION_STATE_KIND,
                AttachLocalPresentationSnapshot {
                    viewport_cols: 80,
                    viewport_rows: 24,
                    ..AttachLocalPresentationSnapshot::initial()
                },
            )
            .unwrap();
        resources
    }

    #[switchy_async::test]
    async fn populated_registries_isolate_scrolling_and_switch_requests() {
        let first_resources = populated_resources(100);
        let second_resources = populated_resources(200);
        let first = install_on(None, &first_resources).await.unwrap();
        let second = install_on(None, &second_resources).await.unwrap();
        let mut event = AttachInputEvent {
            click_count: 0,
            target: crate::tests::hook_target("bmux.tab_bar:strip:strip"),
            hook_id: String::new(),
            event_kind: "pointer".into(),
            phase: "wheel".into(),
            button: None,
            key: None,
            col: None,
            row: None,
            wheel_delta: -1,
            modifiers: bmux_plugin::AttachInputModifiers::default(),
            focused_pane: None,
            hovered_pane: None,
            screen_col: None,
            screen_row: None,
            allocation: None,
        };
        for resources in [&first_resources, &second_resources, &first_resources] {
            resources.input.committed(
                &input_endpoint(),
                resources.surfaces.owner_snapshot(OWNER).unwrap().revision,
            );
            assert!(
                resources
                    .input
                    .invoke(&input_endpoint(), &event)
                    .await
                    .unwrap()
                    .consumed
            );
        }
        assert_eq!(
            first.read(|companion| companion.scroll_anchor),
            Some(Uuid::from_u128(102))
        );
        assert_eq!(
            second.read(|companion| companion.scroll_anchor),
            Some(Uuid::from_u128(201))
        );
        for (resources, target) in [(&first_resources, 102), (&second_resources, 201)] {
            event.event_kind = "pointer".into();
            event.phase = "down".into();
            event.button = Some("right".into());
            event.wheel_delta = 0;
            event.hook_id = format!("bmux.tab_bar:strip:tab:{}", Uuid::from_u128(target));
            event.target = crate::tests::hook_target(&event.hook_id);
            assert!(
                resources
                    .input
                    .invoke(&input_endpoint(), &event)
                    .await
                    .unwrap()
                    .consumed
            );
            let revision = resources.surfaces.owner_snapshot(OWNER).unwrap().revision;
            resources.input.committed(&input_endpoint(), revision);
            event.event_kind = "key".into();
            event.phase = "press".into();
            event.key = Some("enter".into());
            let result = resources
                .input
                .invoke(&input_endpoint(), &event)
                .await
                .unwrap();
            assert!(result.release_capture);
            let invocation = result.service_invocation.unwrap();
            assert_eq!(
                invocation.endpoint.operation,
                tabs_commands::client::SwitchTabEndpoint::OPERATION.to_string()
            );
            let request: tabs_commands::client::SwitchTabRequest =
                decode_action_payload(&invocation).unwrap();
            assert_eq!(request.target, Uuid::from_u128(target).to_string());
        }
        assert!(first.read(|companion| companion.menu_tab_id).is_none());
        assert!(second.read(|companion| companion.menu_tab_id).is_none());
    }

    #[switchy_async::test]
    async fn scoped_registry_menu_routing_rejects_stale_targets() {
        let first_resources = scoped_resources();
        let second_resources = scoped_resources();
        for resources in [&first_resources, &second_resources] {
            resources
                .events
                .publish_state(
                    &ATTACH_LOCAL_PRESENTATION_STATE_KIND,
                    AttachLocalPresentationSnapshot {
                        viewport_cols: 80,
                        viewport_rows: 24,
                        ..AttachLocalPresentationSnapshot::initial()
                    },
                )
                .unwrap();
        }
        let target = Uuid::from_u128(42);
        first_resources
            .events
            .publish_state(
                &tabs_list::STATE_KIND,
                tabs_list::TabListSnapshot {
                    tabs: vec![tabs_list::TabListEntry {
                        id: target,
                        name: "tab".into(),
                        active: true,
                        workspace: "default".into(),
                        workspace_id: Uuid::nil(),
                    }],
                    revision: 1,
                },
            )
            .unwrap();
        let first = install_on(None, &first_resources).await.unwrap();
        let second = install_on(None, &second_resources).await.unwrap();
        let mut event = AttachInputEvent {
            target: crate::tests::hook_target(&format!("bmux.tab_bar:strip:tab:{target}")),
            hook_id: format!("bmux.tab_bar:strip:tab:{target}"),
            event_kind: "pointer".into(),
            phase: "down".into(),
            button: Some("right".into()),
            ..AttachInputEvent::default()
        };
        let opened = first_resources
            .input
            .invoke(&input_endpoint(), &event)
            .await
            .unwrap();
        assert!(opened.consumed);
        assert_eq!(opened.capture_keyboard, vec!["*"]);
        let revision = first_resources
            .surfaces
            .owner_snapshot(OWNER)
            .unwrap()
            .revision;
        first_resources.input.committed(&input_endpoint(), revision);
        let rejected = second_resources
            .input
            .invoke(&input_endpoint(), &event)
            .await;
        assert!(!rejected.is_some_and(|result| result.consumed));
        assert!(second.read(|companion| companion.menu_tab_id).is_none());
        event.event_kind = "key".into();
        event.phase = "press".into();
        event.key = Some("esc".into());
        let closed = first_resources
            .input
            .invoke(&input_endpoint(), &event)
            .await
            .unwrap();
        assert!(closed.release_capture);
        assert!(first.read(|companion| companion.menu_tab_id).is_none());
        remove_open_menu_target(&first_resources, &first, &mut event).await;
        drop(first);
        assert!(
            first_resources
                .input
                .invoke(&input_endpoint(), &event)
                .await
                .is_none()
        );
        assert!(second_resources.surfaces.owner_snapshot(OWNER).is_some());
    }

    #[switchy_async::test]
    async fn scoped_installations_deliver_updates_and_stop_independently() {
        let first_resources = scoped_resources();
        let second_resources = scoped_resources();
        let first = install_on(None, &first_resources).await.unwrap();
        let second = install_on(None, &second_resources).await.unwrap();
        let update = |resources: &bmux_plugin::AttachPresentationResources, label: &str| {
            resources
                .events
                .publish_state(
                    &ATTACH_LOCAL_PRESENTATION_STATE_KIND,
                    AttachLocalPresentationSnapshot {
                        revision: 1,
                        mode_label: label.to_string(),
                        ..AttachLocalPresentationSnapshot::initial()
                    },
                )
                .unwrap();
        };
        update(&first_resources, "FIRST");
        update(&second_resources, "SECOND");
        switchy_async::time::timeout(bmux_test_support::wait::HANG_GUARD, async {
            loop {
                let first_ready = first
                    .read(|companion| companion.local_presentation.clone())
                    .mode_label
                    == "FIRST";
                let second_ready = second
                    .read(|companion| companion.local_presentation.clone())
                    .mode_label
                    == "SECOND";
                if first_ready && second_ready {
                    break;
                }
                switchy_async::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let stopped = first.handle();
        drop(first);
        update(&first_resources, "STOPPED");
        update(&second_resources, "SURVIVOR");
        switchy_async::time::timeout(bmux_test_support::wait::HANG_GUARD, async {
            loop {
                if second
                    .read(|companion| companion.local_presentation.clone())
                    .mode_label
                    == "SURVIVOR"
                {
                    break;
                }
                switchy_async::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        // The stopped installation took its surfaces down and stopped following.
        assert_eq!(
            stopped.read(|companion| companion.local_presentation.mode_label.clone()),
            Some("FIRST".to_string())
        );
        let restarted = install_on(None, &first_resources).await.unwrap();
        assert_eq!(
            restarted
                .read(|companion| companion.local_presentation.clone())
                .mode_label,
            "STOPPED"
        );
        assert_eq!(
            second
                .read(|companion| companion.local_presentation.clone())
                .mode_label,
            "SURVIVOR"
        );
    }
    fn owner_text_runs(
        resources: &bmux_plugin::AttachPresentationResources,
        local_id: &str,
    ) -> Vec<String> {
        resources
            .surfaces
            .owner_snapshot(OWNER)
            .map_or_default(|snapshot| {
                // Text in screen order: rows, then columns.
                let mut runs = snapshot
                    .surfaces
                    .iter()
                    .filter(|surface| surface.id.local_id == local_id)
                    .flat_map(surface_ops)
                    .filter_map(|op| match op {
                        RenderOp::TextRun { x, y, text, .. } => Some((y, x, text)),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                runs.sort_by_key(|(y, x, _)| (*y, *x));
                runs.into_iter().map(|(_, _, text)| text).collect()
            })
    }

    async fn wait_for(mut ready: impl FnMut() -> bool) {
        switchy_async::time::timeout(bmux_test_support::wait::HANG_GUARD, async {
            while !ready() {
                switchy_async::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("condition not reached in time");
    }

    fn asked(id: u128, title: &str) -> questions_list::Question {
        let choice = |id: &str, label: &str| questions_list::Choice {
            id: id.into(),
            label: label.into(),
        };
        questions_list::Question {
            id: Uuid::from_u128(id),
            owner: "example.native".into(),
            title: title.into(),
            body: Some("It takes longer than the display shows a frame.".into()),
            severity: status_items_list::Severity::Warning,
            choices: vec![choice("less", "Make it lighter"), choice("keep", "Keep it")],
        }
    }

    fn answered(result: &AttachInputResult) -> contract::question_actions::client::AnswerRequest {
        use contract::question_actions::client::AnswerEndpoint;
        let invocation = result
            .service_invocation
            .as_ref()
            .expect("an answer is sent");
        assert_eq!(
            invocation.endpoint.operation,
            AnswerEndpoint::OPERATION.as_str()
        );
        let payload = bmux_plugin_sdk::service_contract::decode_for(
            AnswerEndpoint::INTERFACE_ID.as_str(),
            AnswerEndpoint::SERVICE_CONTRACT,
            &invocation.payload,
        )
        .unwrap();
        bmux_plugin_sdk::decode_service_message(payload).unwrap()
    }

    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_question_shows_one_at_a_time_and_is_answered_by_mouse_or_key() {
        let resources = populated_resources(1);
        let presentation = install_on(None, &resources).await.unwrap();
        let ui = presentation.handle();
        ui.update(|companion| {
            companion
                .question
                .replace(&questions_list::QuestionSnapshot {
                    questions: vec![asked(1, "Too slow?"), asked(2, "And now?")],
                });
        });
        let shown = || owner_text_runs(&resources, "question").concat();
        assert!(shown().contains("Too slow?"), "{}", shown());
        assert!(shown().contains("Make it lighter") && shown().contains("Keep it"));
        assert!(!shown().contains("And now?"));

        // It takes no keys until it is given the keyboard.
        let key = |name: &str| {
            ui.input(ui::Msg::Key {
                key: name.into(),
                modifiers: bmux_plugin::AttachInputModifiers::default(),
                shortcut: false,
            })
        };
        assert!(key("enter").service_invocation.is_none());
        // Clicking a choice answers, and the next question shows at once.
        let clicked = ui.input(ui::Msg::Answer(Uuid::from_u128(1), Some("keep".into())));
        let answer = answered(&clicked);
        assert_eq!(answer.question.as_u128(), 1);
        assert_eq!(answer.choice.as_deref(), Some("keep"));
        assert!(shown().contains("And now?"), "{}", shown());

        let holds_keyboard = || {
            let snapshot = resources.surfaces.owner_snapshot(OWNER);
            snapshot.is_some_and(|owner| {
                owner.surfaces.iter().any(|surface| {
                    surface.modal
                        && surface
                            .interactive_regions
                            .iter()
                            .any(|region| region.focusable)
                })
            })
        };
        assert!(!holds_keyboard(), "a question does not take the keyboard");
        let _ = ui.input(ui::Msg::FocusQuestion);
        assert!(holds_keyboard());
        assert!(key("x").service_invocation.is_none());
        assert!(key("esc").service_invocation.is_none());
        assert!(!holds_keyboard());
        assert!(
            shown().contains("And now?"),
            "esc gives the keyboard back only"
        );
        let _ = ui.input(ui::Msg::FocusQuestion);
        let _ = key("down");
        assert_eq!(answered(&key("enter")).choice.as_deref(), Some("keep"));
        assert_eq!(shown(), "");
    }

    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_question_of_any_length_shows() {
        let resources = populated_resources(1);
        let presentation = install_on(None, &resources).await.unwrap();
        let ui = presentation.handle();
        let mut failed = Vec::new();
        for (id, (title, body)) in (1..).zip([
            ("Too slow?", Some("It gets 11 of 30 frames a second.")),
            ("crt (off-axis) runs slowly on this screen", None),
            (
                "crt (off-axis) runs slowly on this screen",
                Some("It gets 11 of 30 frames a second."),
            ),
            ("One\ntwo", Some("three\n\nfour")),
        ]) {
            let mut question = asked(id, title);
            question.body = body.map(Into::into);
            ui.update(|companion| {
                companion
                    .question
                    .replace(&questions_list::QuestionSnapshot {
                        questions: vec![question],
                    });
            });
            let shown = owner_text_runs(&resources, "question").concat();
            let last = title.split_whitespace().last().unwrap();
            // Without its metadata the card was refused at first.
            let selectable = resources
                .surfaces
                .owner_snapshot(OWNER)
                .is_some_and(|owner| {
                    owner.surfaces.iter().any(|surface| {
                        surface.id.local_id == "question" && surface.metadata.is_some()
                    })
                });
            if !selectable || !shown.contains(last) || !shown.contains("Make it lighter") {
                failed.push((title, body));
            }
        }
        assert!(failed.is_empty(), "{failed:?}");
    }

    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn toasts_start_below_a_question() {
        let resources = populated_resources(1);
        let presentation = install_on(None, &resources).await.unwrap();
        presentation.handle().update(|companion| {
            companion
                .question
                .replace(&questions_list::QuestionSnapshot {
                    questions: vec![asked(1, "Too slow?")],
                });
            companion.replace_notifications(&notifications_list::NotificationSnapshot {
                notifications: vec![notifications_list::Notification {
                    id: Uuid::from_u128(9),
                    owner: "example.native".into(),
                    title: "Saved".into(),
                    body: None,
                    severity: status_items_list::Severity::Info,
                    created_at_ms: external::now_unix_ms(),
                    ttl_ms: 60_000,
                }],
                revision: 1,
            });
        });
        let (card, rows) = presentation
            .read(|companion| {
                question_card::layer(companion).map(|(_, rows)| (companion.visible(), rows))
            })
            .expect("a card");
        assert!(card && rows >= 5);
        let snapshot = resources.surfaces.owner_snapshot(OWNER).unwrap();
        let toasts = snapshot
            .surfaces
            .iter()
            .find(|surface| surface.id.local_id == "toasts")
            .expect("toasts");
        assert!(
            format!("{toasts:?}").contains(&format!("top: {rows}")),
            "{toasts:?}"
        );
    }

    #[switchy_async::test]
    async fn forwarded_status_items_and_toasts_render_then_toasts_expire() {
        use bmux_tab_bar_plugin_api::status_items_list::Severity;
        let resources = scoped_resources();
        resources
            .events
            .publish_state(
                &ATTACH_LOCAL_PRESENTATION_STATE_KIND,
                AttachLocalPresentationSnapshot {
                    revision: 1,
                    viewport_cols: 120,
                    viewport_rows: 30,
                    ..AttachLocalPresentationSnapshot::initial()
                },
            )
            .unwrap();
        let installation = install_on(None, &resources).await.unwrap();

        // The server forwards retained snapshots as JSON bytes; the companion
        // registered decoders so the attach runtime's generic path applies them.
        let items = status_items_list::StatusItemSnapshot {
            items: vec![status_items_list::StatusItem {
                owner: "example.native".into(),
                id: "build".into(),
                text: "build ok".into(),
                severity: Severity::Success,
                priority: 5,
                tooltip: None,
            }],
            revision: 1,
        };
        assert!(
            resources
                .events
                .emit_from_bytes(
                    &status_items_list::STATE_KIND,
                    &serde_json::to_vec(&items).unwrap(),
                )
                .unwrap()
        );
        wait_for(|| {
            owner_text_runs(&resources, SURFACE_ID)
                .iter()
                .any(|text| text.contains("build ok"))
        })
        .await;

        let now = external::now_unix_ms();
        let toasts = notifications_list::NotificationSnapshot {
            notifications: vec![
                notifications_list::Notification {
                    id: Uuid::from_u128(1),
                    owner: "example.native".into(),
                    title: "Deploy finished".into(),
                    body: Some("all green".into()),
                    severity: Severity::Info,
                    created_at_ms: now,
                    ttl_ms: 400,
                },
                notifications_list::Notification {
                    id: Uuid::from_u128(2),
                    owner: "example.native".into(),
                    title: "Long lived".into(),
                    body: None,
                    severity: Severity::Warning,
                    created_at_ms: now,
                    ttl_ms: 60_000,
                },
                notifications_list::Notification {
                    id: Uuid::from_u128(3),
                    owner: "example.native".into(),
                    title: "Already expired".into(),
                    body: None,
                    severity: Severity::Normal,
                    created_at_ms: now.saturating_sub(10_000),
                    ttl_ms: 1_000,
                },
            ],
            revision: 1,
        };
        assert!(
            resources
                .events
                .emit_from_bytes(
                    &notifications_list::STATE_KIND,
                    &serde_json::to_vec(&toasts).unwrap(),
                )
                .unwrap()
        );
        wait_for(|| {
            let text = owner_text_runs(&resources, "toasts").concat();
            text.contains("Deploy finished") && text.contains("Long lived")
        })
        .await;
        assert!(
            !owner_text_runs(&resources, "toasts")
                .concat()
                .contains("Already expired")
        );
        // The companion wakes itself at the TTL boundary and republishes.
        wait_for(|| {
            let text = owner_text_runs(&resources, "toasts").concat();
            !text.contains("Deploy finished") && text.contains("Long lived")
        })
        .await;
        drop(installation);
        assert!(resources.surfaces.owner_snapshot(OWNER).is_none());
    }

    #[test]
    fn status_item_and_notification_settings_parse_and_validate() {
        let value: bmux_toml::Value = bmux_toml::from_str(
            r"
[status_items]
show_external = false
max_items = 2
max_item_width = 12

[notifications]
enabled = false
max_visible = 5
width = 60
",
        )
        .unwrap();
        let settings = Settings::parse(Some(&value)).unwrap();
        assert!(!settings.status_items.show_external);
        assert_eq!(settings.status_items.max_items, 2);
        assert_eq!(settings.status_items.max_item_width, 12);
        assert!(!settings.notifications.enabled);
        assert_eq!(settings.notifications.max_visible, 5);
        assert_eq!(settings.notifications.width, 60);
        let defaults = Settings::default();
        assert!(defaults.status_items.show_external);
        assert!(defaults.notifications.enabled);
        for invalid in [
            "[status_items]\nmax_items = 99",
            "[status_items]\nshow_external = 'yes'",
            "[notifications]\nwidth = 4",
            "[notifications]\nmax_visible = 0",
            "status_items = 3",
        ] {
            let value: bmux_toml::Value = bmux_toml::from_str(invalid).unwrap();
            assert!(Settings::parse(Some(&value)).is_err(), "{invalid}");
        }
    }

    #[test]
    fn manifest_declares_external_services_and_forwarded_state() {
        use bmux_tab_bar_plugin_api::capabilities;
        let manifest: bmux_toml::Value =
            bmux_toml::from_str(crate::declaration::PLUGIN_MANIFEST).unwrap();
        let provided = manifest["provided_capabilities"].as_array().unwrap();
        for capability in [
            capabilities::STATUS_READ,
            capabilities::STATUS_WRITE,
            capabilities::NOTIFY,
        ] {
            assert!(
                provided
                    .iter()
                    .any(|value| value.as_str() == Some(capability.as_str())),
                "missing provided capability {capability}"
            );
        }
        let publications = manifest["event_publications"].as_array().unwrap();
        for kind in [
            status_items_list::STATE_KIND.as_str(),
            notifications_list::STATE_KIND.as_str(),
        ] {
            assert!(
                publications
                    .iter()
                    .any(|publication| publication["kind"].as_str() == Some(kind)
                        && publication["forward_to_streaming_clients"].as_bool() == Some(true)),
                "missing forwarded publication {kind}"
            );
        }
        for interface in ["status-items", "status-items-state", "notifications"] {
            assert!(
                <crate::contract::Contract as bmux_plugin_sdk::PluginContract>::service_contract_for(interface).is_some(),
                "contract missing {interface}"
            );
        }
    }
    use super::*;

    #[test]
    fn cancel_discards_both_editor_kinds() {
        for workspace in [false, true] {
            let mut companion = CompanionState::new(Settings::default());
            let id = Uuid::from_u128(7);
            if workspace {
                companion.editing_workspace_id = Some(id);
            } else {
                companion.editing_tab_id = Some(id);
            }
            companion.edit_buffer =
                bmux_text_edit::TextEditBuffer::from_text("uncommitted draft").into();
            companion.edit_buffer.select_all();
            assert!(cancel_rename(&mut companion));
            assert!(companion.editing_tab_id.is_none());
            assert!(companion.editing_workspace_id.is_none());
            assert_eq!(companion.edit_buffer.text(), "");
            assert!(companion.edit_buffer.selection().is_none());
            assert!(!cancel_rename(&mut companion));
        }
    }

    /// The editor grows and shrinks with its draft, wherever it is drawn.
    #[test]
    fn editor_drafts_resize_with_the_draft() {
        let cx = bmux_plugin_ui::ViewCx::sized(120, 1);
        for workspace in [false, true] {
            let mut companion = CompanionState::new(Settings::default());
            companion.local_presentation.viewport_cols = 120;
            companion.workspace_label = Some("saved".to_string());
            companion.editing_workspace_id = workspace.then_some(Uuid::nil());
            if !workspace {
                // The normal fixture supplies a stable authoritative tab identity.
                companion.snapshot.tabs = vec![tabs_list::TabListEntry {
                    id: Uuid::nil(),
                    name: "saved".to_string(),
                    active: true,
                    workspace: "default".to_string(),
                    workspace_id: Uuid::nil(),
                }];
                companion.editing_tab_id = Some(Uuid::nil());
            }
            companion.edit_buffer = bmux_text_edit::TextEditBuffer::from_text("x").into();
            let initial = companion.editor_viewport(cx).unwrap().visible_rect();
            companion.edit_buffer.select_all();
            let viewport = companion.editor_viewport(cx);
            rename_input::paste(&mut companion.edit_buffer, viewport.as_ref(), "界界long");
            assert!(companion.editor_viewport(cx).unwrap().visible_rect().width > initial.width);
            companion.edit_buffer.select_all();
            let viewport = companion.editor_viewport(cx);
            rename_input::key(
                &mut companion.edit_buffer,
                viewport.as_ref(),
                "backspace",
                bmux_plugin::AttachInputModifiers::default(),
            );
            assert_eq!(
                companion.editor_viewport(cx).unwrap().visible_rect().width,
                1
            );
            assert!(cancel_rename(&mut companion));
            assert_eq!(companion.workspace_label.as_deref(), Some("saved"));
        }
    }

    /// Input as the attach runtime delivers it to the bar's endpoint: `None`
    /// when the bar declines it.
    fn handle_local_input(ui: &UiHandle, event: &AttachInputEvent) -> Option<AttachInputResult> {
        Some(ui.event(event)).filter(|result| *result != AttachInputResult::default())
    }

    #[switchy_async::test]
    #[allow(clippy::too_many_lines)] // One retained-revision scenario: republish, foreign owner, replacement.
    async fn republish_advances_past_retained_owner_revision() {
        let fixture = Fixture::install(None).expect("install tab bar");
        fixture.publish(tabs_list::TabListSnapshot {
            tabs: Vec::new(),
            revision: 0,
        });
        fixture
            .resources
            .surfaces
            .publish(
                OWNER,
                PluginSurfaceSnapshot {
                    revision: 9,
                    surfaces: Vec::new(),
                },
            )
            .expect("seed higher owner revision");

        // Another publisher replaced the bar's surfaces: its next change cannot
        // patch them, so it publishes them whole, above the retained revision.
        let id = Uuid::from_u128(7);
        fixture.publish(tabs_list::TabListSnapshot {
            revision: 1,
            tabs: vec![tabs_list::TabListEntry {
                id,
                name: "original".to_string(),
                active: true,
                workspace: "default".to_string(),
                workspace_id: Uuid::nil(),
            }],
        });
        assert_eq!(
            fixture
                .resources
                .surfaces
                .owner_snapshot(OWNER)
                .expect("owner snapshot")
                .revision,
            10
        );
        // Exercise the registered local route, not just projection helpers.
        fixture.publish(tabs_list::TabListSnapshot {
            revision: 2,
            tabs: vec![tabs_list::TabListEntry {
                id,
                name: "original".to_string(),
                active: true,
                workspace: "default".to_string(),
                workspace_id: Uuid::nil(),
            }],
        });
        fixture.publish_local_presentation(AttachLocalPresentationSnapshot {
            viewport_cols: 80,
            viewport_rows: 24,
            ..AttachLocalPresentationSnapshot::initial()
        });
        let mut event = AttachInputEvent {
            click_count: 0,
            target: crate::tests::hook_target(&format!("bmux.tab_bar:strip:tab:{id}")),
            hook_id: format!("bmux.tab_bar:strip:tab:{id}"),
            event_kind: "pointer".to_string(),
            phase: "down".to_string(),
            button: Some("right".to_string()),
            key: None,
            col: Some(12),
            row: Some(0),
            wheel_delta: 0,
            modifiers: bmux_plugin::AttachInputModifiers::default(),
            focused_pane: None,
            hovered_pane: None,
            screen_col: None,
            screen_row: None,
            allocation: None,
        };
        let opened = fixture
            .resources
            .input
            .invoke(&input_endpoint(), &event)
            .await
            .unwrap();
        assert!(opened.consumed && opened.dirty && opened.service_invocation.is_none());
        assert_eq!(
            fixture
                .resources
                .surfaces
                .owner_snapshot(OWNER)
                .unwrap()
                .surfaces
                .len(),
            3
        );
        point_at_rename(&fixture, &mut event);
        assert!(
            handle_local_input(&fixture.ui.handle(), &event)
                .unwrap()
                .service_invocation
                .is_none()
        );
        event.phase = "up".to_string();
        let rename = handle_local_input(&fixture.ui.handle(), &event).unwrap();
        assert!(!rename.release_capture);
        event.event_kind = "key".to_string();
        event.phase = "press".to_string();
        event.key = Some("enter".to_string());
        let submitted = handle_local_input(&fixture.ui.handle(), &event).unwrap();
        assert!(submitted.release_capture);
        assert!(submitted.service_invocation.is_some());
        event.key = Some("ctrl-a".to_string());
        assert!(handle_local_input(&fixture.ui.handle(), &event).is_none());
        event.key = Some("x".to_string());
        assert!(handle_local_input(&fixture.ui.handle(), &event).is_none());
        exercise_workspace_editor(&fixture, event);
    }

    fn point_at_rename(fixture: &Fixture, event: &mut AttachInputEvent) {
        let snapshot = fixture.resources.surfaces.owner_snapshot(OWNER).unwrap();
        fixture
            .resources
            .input
            .committed(&input_endpoint(), snapshot.revision);
        let popup = snapshot
            .surfaces
            .iter()
            .find(|s| s.id.local_id == "menu")
            .unwrap();
        let region = popup
            .interactive_regions
            .iter()
            .find(|r| r.local_id == "item.1")
            .unwrap();
        event.col = Some(region.rect.x);
        event.row = Some(region.rect.y);
        event.button = Some("left".to_string());
        event.hook_id = "bmux.tab_bar:menu:item.1".to_string();
        event.target = crate::tests::hook_target(&event.hook_id);
    }

    fn exercise_workspace_editor(fixture: &Fixture, mut event: AttachInputEvent) {
        event.event_kind = "pointer".to_string();
        event.phase = "down".to_string();
        event.button = Some("left".to_string());
        event.hook_id = format!("bmux.tab_bar:strip:workspace:{}", Uuid::nil());
        event.target = crate::tests::hook_target(&event.hook_id);
        // The host counts the presses: a single click, then a double click.
        event.click_count = 1;
        assert_eq!(
            handle_local_input(&fixture.ui.handle(), &event)
                .unwrap()
                .capture_keyboard,
            [] as [std::string::String; 0]
        );
        event.click_count = 2;
        assert_eq!(
            handle_local_input(&fixture.ui.handle(), &event)
                .unwrap()
                .capture_keyboard,
            vec!["*"]
        );
        let revision = fixture
            .resources
            .surfaces
            .owner_snapshot(OWNER)
            .unwrap()
            .revision;
        fixture
            .resources
            .input
            .committed(&input_endpoint(), revision);
        event.event_kind = "key".to_string();
        event.phase = "press".to_string();
        event.key = Some("backspace".to_string());
        assert!(
            handle_local_input(&fixture.ui.handle(), &event)
                .unwrap()
                .consumed
        );
        event.key = Some("enter".to_string());
        let empty = handle_local_input(&fixture.ui.handle(), &event).unwrap();
        assert_eq!(
            empty.status_message.as_deref(),
            Some("workspace name must not be empty")
        );
        assert!(!empty.release_capture);
        event.key = Some("界".to_string());
        assert!(
            handle_local_input(&fixture.ui.handle(), &event)
                .unwrap()
                .consumed
        );
        event.key = Some("enter".to_string());
        let submitted = handle_local_input(&fixture.ui.handle(), &event).unwrap();
        assert!(submitted.release_capture);
        let request: workspaces_commands::client::RenameWorkspaceRequest =
            decode_action_payload(&submitted.service_invocation.unwrap()).unwrap();
        assert_eq!(request.selector.id, Some(Uuid::nil()));
        assert_eq!(request.name, "界");
        // The catalog, not the submitted edit, remains label authority.
        assert_eq!(
            fixture
                .ui
                .read(|companion| companion.workspace_label.clone())
                .unwrap()
                .as_deref(),
            Some("default")
        );
        event.event_kind = "pointer".to_string();
        event.phase = "down".to_string();
        event.click_count = 2;
        handle_local_input(&fixture.ui.handle(), &event).unwrap();
        event.event_kind = "key".to_string();
        event.phase = "press".to_string();
        event.key = Some("esc".to_string());
        let canceled = handle_local_input(&fixture.ui.handle(), &event).unwrap();
        assert!(canceled.release_capture && canceled.service_invocation.is_none());
    }

    #[test]
    fn layout_request_places_strip_on_configured_edge() {
        let bottom = layout_request(&Settings::default());
        let top = layout_request(&Settings {
            placement: Placement::Top,
            ..Settings::default()
        });
        assert!(matches!(
            bottom.operation,
            bmux_plugin::layout::LayoutOperation::Split {
                edge: LayoutEdge::Bottom,
                ..
            }
        ));
        assert!(matches!(
            top.operation,
            bmux_plugin::layout::LayoutOperation::Split {
                edge: LayoutEdge::Top,
                ..
            }
        ));
    }

    #[test]
    fn settings_validate_canonical_defaults_and_nested_values() {
        let value: bmux_toml::Value = bmux_toml::from_str(
            r##"
placement = "bottom"
height = 2
show_tab_index = true
max_tabs = 8
show_mode = false
hint_policy = "always"

[layout]
density = "compact"
overflow_style = "count"
align_active = "focus_bias"

[style]
separator_set = "ascii"
force_ascii = true

[colors]
bar_bg = "#112233"
"##,
        )
        .unwrap();
        let settings = Settings::parse(Some(&value)).unwrap();
        assert_eq!(settings.placement, Placement::Bottom);
        assert_eq!(settings.height, 2);
        assert_eq!(settings.label_template, "{index}:{name}");
        assert_eq!(settings.maximum_visible_tabs, Some(8));
        assert_eq!(settings.maximum_label_width, None);
        assert!(!settings.show_mode);
        assert_eq!(settings.hint_policy, HintPolicy::Always);
        assert_eq!(settings.density, Density::Compact);
        assert_eq!(settings.overflow_style, OverflowStyle::Count);
        assert_eq!(settings.align_active, ActiveAlignment::FocusBias);
        assert_eq!(settings.separator_set, SeparatorSet::Ascii);
        assert!(settings.force_ascii);
        assert_eq!(settings.colors.bar_bg.as_deref(), Some("#112233"));

        let invalid: bmux_toml::Value = bmux_toml::from_str("height = 0").unwrap();
        assert!(Settings::parse(Some(&invalid)).is_err());
        let invalid_color: bmux_toml::Value =
            bmux_toml::from_str("[colors]\nbar_bg = 'not-a-color'").unwrap();
        assert!(Settings::parse(Some(&invalid_color)).is_err());
    }

    #[test]
    fn tab_labels_expand_templates_and_truncate_by_display_width() {
        let tab = tabs_list::TabListEntry {
            id: Uuid::from_u128(8),
            name: "界界界".to_string(),
            active: true,
            workspace: "default".to_string(),
            workspace_id: switchy_uuid::Uuid::nil(),
        };
        let settings = Settings {
            label_template: "{index}:{name}".to_string(),
            maximum_label_width: Some(5),
            ..Settings::default()
        };
        assert_eq!(
            tab_label(&PresentationFactRegistry::new(), &settings, &tab, 0),
            "1:界"
        );
    }

    #[test]
    fn wrapped_surface_editor_and_committed_targets_follow_rows() {
        let mut state = CompanionState::new(Settings::default());
        state.local_presentation.viewport_cols = 45;
        state.local_presentation.viewport_rows = 24;
        state.snapshot.tabs = (1..=8)
            .map(|id| tabs_list::TabListEntry {
                id: Uuid::from_u128(id),
                name: "a-long-tab-name".into(),
                active: id == 1,
                workspace: "default".into(),
                workspace_id: Uuid::nil(),
            })
            .collect();
        let cx = bmux_plugin_ui::ViewCx::sized(45, 0);
        let target = state
            .project(cx)
            .tab_ranges()
            .into_iter()
            .find(|range| range.row > 0)
            .unwrap();
        state.editing_tab_id = Some(target.tab_id);
        state.edit_buffer = bmux_text_edit::TextEditBuffer::from_text("a-long-renamed-tab").into();
        assert!(state.editor_viewport(cx).unwrap().visible_rect().y > 0);
        assert!(
            rendered_strip(&state, cx)
                .interactive_regions
                .iter()
                .any(|region| region.rect.y > 0)
        );
        // Drops and scrolls resolve against the rows the strip shows.
        assert!(
            state
                .project(cx)
                .tab_ranges()
                .iter()
                .any(|range| range.row > 0)
        );
    }

    #[test]
    fn adaptive_row_settings_validate_and_preserve_legacy_height() {
        let defaults = Settings::parse(None).unwrap();
        assert!(defaults.wrap);
        assert_eq!((defaults.min_rows, defaults.max_rows), (1, 3));
        for (config, wrap, height) in [
            ("height = 3", false, 3),
            ("[layout]\nwrap = false", false, 1),
            ("[layout]\nmin_rows = 2\nmax_rows = 5", true, 1),
        ] {
            let value = bmux_toml::from_str(config).unwrap();
            let settings = Settings::parse(Some(&value)).unwrap();
            assert_eq!(settings.wrap, wrap);
            assert_eq!(settings.height, height);
        }
        for config in [
            "height = 2\n[layout]\nwrap = true",
            "height = 2\n[layout]\nmax_rows = 3",
            "[layout]\nmin_rows = 4\nmax_rows = 3",
            "[layout]\nmax_rows = 17",
            "[layout]\nmin_rows = 0",
            "[layout]\nwrap = 1",
        ] {
            let value = bmux_toml::from_str(config).unwrap();
            assert!(Settings::parse(Some(&value)).is_err(), "{config}");
        }
    }

    #[test]
    fn label_width_accepts_unlimited_and_preserves_numeric_limits() {
        assert_eq!(Settings::parse(None).unwrap().maximum_label_width, None);
        for (value, expected) in [
            ("\"unlimited\"", None),
            ("300", Some(300)),
            ("1", Some(1)),
            ("65535", Some(u16::MAX)),
        ] {
            let config = bmux_toml::from_str(&format!("tab_label_max_width = {value}")).unwrap();
            assert_eq!(
                Settings::parse(Some(&config)).unwrap().maximum_label_width,
                expected
            );
        }
        for value in ["0", "-1", "65536", "true", "1.5", "\"auto\""] {
            let config = bmux_toml::from_str(&format!("tab_label_max_width = {value}")).unwrap();
            assert!(Settings::parse(Some(&config)).is_err(), "{value}");
        }
    }

    #[test]
    fn runtime_appearance_fallback_and_explicit_colors_resolve_in_order() {
        let local = AttachLocalPresentationSnapshot {
            background: "#010203".to_string(),
            status_background: "#112233".to_string(),
            status_foreground: "#ddeeff".to_string(),
            status_active: "#224466".to_string(),
            status_mode: "#778899".to_string(),
            ..AttachLocalPresentationSnapshot::initial()
        };
        let fallback = BarStyles::resolve(&Settings::default(), &local);
        assert_eq!(
            fallback.base.bg,
            Some(bmux_plugin::RenderColor::Rgb {
                r: 0x11,
                g: 0x22,
                b: 0x33,
            })
        );
        assert_eq!(
            fallback.mode.bg,
            Some(bmux_plugin::RenderColor::Rgb {
                r: 0x77,
                g: 0x88,
                b: 0x99,
            })
        );

        let settings = Settings {
            colors: ColorSettings {
                bar_bg: Some("#abcdef".to_string()),
                ..ColorSettings::default()
            },
            ..Settings::default()
        };
        let overridden = BarStyles::resolve(&settings, &local);
        assert_eq!(
            overridden.base.bg,
            Some(bmux_plugin::RenderColor::Rgb {
                r: 0xab,
                g: 0xcd,
                b: 0xef,
            })
        );
    }

    #[test]
    fn local_presentation_updates_advance_retained_projection() {
        let mut state = CompanionState::new(Settings::default());
        state.replace_local_presentation(AttachLocalPresentationSnapshot {
            revision: 1,
            mode_id: "scroll".to_string(),
            mode_label: "SCROLL".to_string(),
            role_label: "read-only".to_string(),
            follow_label: Some("following abcdef12".to_string()),
            mode_modifier: Some("FROZEN".to_string()),
            hint: "scroll hint".to_string(),
            session_label: Some("session".to_string()),
            session_count: 2,
            context_label: Some("context".to_string()),
            viewport_cols: 80,
            ..AttachLocalPresentationSnapshot::initial()
        });
        assert_eq!(state.local_presentation.mode_label, "SCROLL");
        assert_eq!(state.local_presentation.role_label, "read-only");
    }

    #[test]
    fn local_selection_scopes_catalog_and_ignores_other_clients_active_marker() {
        let mut state = CompanionState::new(Settings::default());
        let first = Uuid::from_u128(11);
        let second = Uuid::from_u128(12);
        let catalog = tabs_list::TabListSnapshot {
            tabs: vec![
                tabs_list::TabListEntry {
                    id: first,
                    name: "old-tab".to_string(),
                    active: true,
                    workspace: "old-workspace".to_string(),
                    workspace_id: Uuid::nil(),
                },
                tabs_list::TabListEntry {
                    id: second,
                    name: "new-tab".to_string(),
                    active: false,
                    workspace: "new-workspace".to_string(),
                    workspace_id: Uuid::from_u128(2),
                },
            ],
            revision: 1,
        };
        state.selected_context_id = Some(second);
        state.replace_tabs(catalog.clone());
        assert_eq!(state.snapshot.tabs.len(), 1);
        assert_eq!(state.snapshot.tabs[0].id, second);
        assert!(state.snapshot.tabs[0].active);
        state.selected_context_id = Some(first);
        state.replace_tabs(catalog);
        assert_eq!(state.snapshot.tabs.len(), 1);
        assert_eq!(state.snapshot.tabs[0].id, first);
    }

    fn projection(
        workspace: Uuid,
        members: &[(Uuid, &str, bool)],
    ) -> personal_view::PersonalViewProjection {
        personal_view::PersonalViewProjection {
            last_removed: None,
            following: None,
            view_id: Uuid::from_u128(0xF1),
            name: "default".into(),
            is_default: true,
            view_revision: 3,
            binding_revision: 1,
            active_workspace_id: workspace,
            workspaces: vec![personal_view::PersonalViewWorkspace {
                workspace_id: workspace,
                members: members
                    .iter()
                    .enumerate()
                    .map(
                        |(index, (id, name, active))| personal_view::PersonalViewMember {
                            member_id: Uuid::from_u128(0xE0 + index as u128),
                            context_id: *id,
                            name: (*name).to_string(),
                            label: None,
                            active: *active,
                        },
                    )
                    .collect(),
            }],
        }
    }

    #[test]
    fn personal_view_projection_decides_tabs_order_and_names_over_the_catalog() {
        let mut state = CompanionState::new(Settings::default());
        let (first, second, third) = (
            Uuid::from_u128(11),
            Uuid::from_u128(12),
            Uuid::from_u128(13),
        );
        let entry = |id, name: &str| tabs_list::TabListEntry {
            id,
            name: name.to_string(),
            active: false,
            workspace: "main".to_string(),
            workspace_id: Uuid::nil(),
        };
        state.selected_context_id = Some(first);
        state.replace_tabs(tabs_list::TabListSnapshot {
            tabs: vec![
                entry(first, "one"),
                entry(second, "two"),
                entry(third, "three"),
            ],
            revision: 1,
        });
        let shown = |state: &CompanionState| {
            state
                .snapshot
                .tabs
                .iter()
                .map(|tab| (tab.name.clone(), tab.active))
                .collect::<Vec<_>>()
        };
        assert_eq!(shown(&state).len(), 3, "the catalog without a projection");

        // The view's own order, membership and labels; the attachment's
        // local selection marks the active tab.
        state.replace_personal(projection(
            Uuid::nil(),
            &[(third, "mine", false), (first, "one", true)],
        ));
        assert_eq!(
            shown(&state),
            [("mine".to_string(), false), ("one".to_string(), true)]
        );
        assert_eq!(state.snapshot.tabs[0].workspace, "main");
        assert_eq!(state.workspace_id, Some(Uuid::nil()));
        // Catalog changes no longer reorder or add tabs.
        state.replace_tabs(tabs_list::TabListSnapshot {
            tabs: vec![
                entry(second, "two"),
                entry(first, "one"),
                entry(third, "three"),
            ],
            revision: 2,
        });
        assert_eq!(shown(&state).len(), 2);
        state.selected_context_id = Some(third);
        state.reproject_tabs();
        assert_eq!(
            shown(&state),
            [("mine".to_string(), true), ("one".to_string(), false)]
        );

        // The nil view withdraws the projection: back to the catalog.
        state.replace_personal(personal_tabs::no_projection());
        assert_eq!(shown(&state).len(), 3);
    }

    #[test]
    fn dropping_in_a_personal_strip_names_the_tab_it_lands_before() {
        let tabs: Vec<_> = (1..=3)
            .map(|n| tabs_list::TabListEntry {
                id: Uuid::from_u128(n),
                name: format!("t{n}"),
                active: false,
                workspace: "main".into(),
                workspace_id: Uuid::nil(),
            })
            .collect();
        let [one, two, three] = [1, 2, 3].map(Uuid::from_u128);
        let before = projection::DropSide::Before;
        let after = projection::DropSide::After;
        assert_eq!(personal_drop_before(&tabs, three, one, before), Some(one));
        assert_eq!(personal_drop_before(&tabs, one, two, after), Some(three));
        // After the tab just before the source: past the source itself.
        assert_eq!(personal_drop_before(&tabs, three, two, after), None);
        assert_eq!(personal_drop_before(&tabs, one, three, after), None);
    }

    #[switchy_async::test]
    async fn forwarded_personal_view_bytes_reach_the_installed_strip() {
        let resources = populated_resources(0x100);
        let presentation = install_on(None, &resources).await.unwrap();
        // The attach runtime's generic fallback for forwarded plugin-bus
        // payloads: decode into whatever channel registered a decoder.
        let payload = serde_json::to_vec(&projection(
            Uuid::nil(),
            &[(Uuid::from_u128(0x101), "only-mine", true)],
        ))
        .unwrap();
        assert!(
            resources
                .events
                .emit_from_bytes(&personal_view::STATE_KIND, &payload)
                .unwrap()
        );
        wait_for(|| {
            owner_text_runs(&resources, SURFACE_ID)
                .iter()
                .any(|text| text.contains("only-mine"))
        })
        .await;
        let texts = owner_text_runs(&resources, SURFACE_ID);
        assert!(
            !texts.iter().any(|text| text.contains("long-tab-0")),
            "catalog tabs outside the view are hidden: {texts:?}"
        );
        drop(presentation);
    }

    #[test]
    fn hover_style_changes_only_the_target_tab_operation() {
        let mut state = CompanionState::new(Settings::default());
        let first = Uuid::from_u128(11);
        let second = Uuid::from_u128(12);
        state.replace_tabs(tabs_list::TabListSnapshot {
            tabs: vec![
                tabs_list::TabListEntry {
                    id: first,
                    name: "one".to_string(),
                    active: false,
                    workspace: "default".to_string(),
                    workspace_id: switchy_uuid::Uuid::nil(),
                },
                tabs_list::TabListEntry {
                    id: second,
                    name: "two".to_string(),
                    active: false,
                    workspace: "default".to_string(),
                    workspace_id: switchy_uuid::Uuid::nil(),
                },
            ],
            revision: 1,
        });
        state.local_presentation.viewport_cols = 80;
        let strip = rendered_strip(&state, bmux_plugin_ui::ViewCx::default());
        let shown = surface_ops(&strip)
            .into_iter()
            .find_map(|op| match op {
                RenderOp::TextRun { text, style, .. } if text.contains("two") => Some(style),
                _ => None,
            })
            .expect("second tab operation");
        // The host paints hover from the region's states: the tab's own style
        // becomes its hovered style, which is not dimmed.
        let region = strip
            .interactive_regions
            .iter()
            .find(|region| region.local_id == format!("tab:{second}"))
            .expect("second tab region");
        let hovered = region
            .states
            .hover
            .iter()
            .find(|rule| rule.only == Some(shown))
            .expect("a hover rule for the tab's style")
            .patch
            .apply(shown);
        assert_ne!(hovered, shown);
        assert!(!hovered.dim, "hover must remove inactive dimming");
    }

    #[test]
    fn wheel_scrolls_width_overflow_with_no_count_cap() {
        let fixture = Fixture::install(None).unwrap();
        let ui = fixture.ui.handle();
        ui.update(|state| {
            state.local_presentation.viewport_cols = 80;
            state.replace_tabs(tabs_list::TabListSnapshot {
                tabs: (0..20)
                    .map(|index| tabs_list::TabListEntry {
                        id: Uuid::from_u128(index),
                        name: format!("long-tab-{index}"),
                        active: index == 0,
                        workspace: "default".to_string(),
                        workspace_id: Uuid::nil(),
                    })
                    .collect(),
                revision: 1,
            });
        });
        let mut event = AttachInputEvent {
            target: crate::tests::hook_target("bmux.tab_bar:strip:strip"),
            event_kind: "pointer".to_string(),
            phase: "wheel".to_string(),
            wheel_delta: -1,
            ..AttachInputEvent::default()
        };
        let first_shown = |ui: &UiHandle| {
            ui.read(|state| {
                state
                    .project(bmux_plugin_ui::ViewCx::default())
                    .tab_ranges()
            })
            .unwrap()
        };
        assert!(handle_local_input(&ui, &event).unwrap().consumed);
        assert_eq!(
            ui.read(|state| state.scroll_anchor).unwrap(),
            Some(Uuid::from_u128(1))
        );
        assert_eq!(first_shown(&ui)[0].tab_id, Uuid::from_u128(1));
        event.wheel_delta = 1;
        assert!(handle_local_input(&ui, &event).unwrap().consumed);
        assert_eq!(
            ui.read(|state| state.scroll_anchor).unwrap(),
            Some(Uuid::from_u128(0))
        );
        assert_eq!(first_shown(&ui)[0].tab_id, Uuid::from_u128(0));
        event.wheel_delta = -1;
        for _ in 0..40 {
            assert!(handle_local_input(&ui, &event).unwrap().consumed);
        }
        assert_eq!(first_shown(&ui).last().unwrap().tab_id, Uuid::from_u128(19));
        let stopped_at = ui.read(|state| state.scroll_anchor).unwrap();
        ui.update(|state| {
            state.replace_local_presentation(AttachLocalPresentationSnapshot {
                viewport_cols: 100,
                revision: 2,
                ..state.local_presentation.clone()
            });
        });
        assert_eq!(ui.read(|state| state.scroll_anchor).unwrap(), stopped_at);
        assert!(stopped_at.is_some());
        assert!(handle_local_input(&ui, &event).unwrap().consumed);
        assert_eq!(ui.read(|state| state.scroll_anchor).unwrap(), stopped_at);
    }

    #[test]
    fn overflow_tab_keeps_active_tab_visible_and_bounded() {
        let settings = Settings {
            maximum_visible_tabs: Some(2),
            ..Settings::default()
        };
        let mut state = CompanionState::new(settings);
        state.replace_tabs(tabs_list::TabListSnapshot {
            tabs: (0..5)
                .map(|index| tabs_list::TabListEntry {
                    id: Uuid::from_u128(index),
                    name: format!("tab-{index}"),
                    active: index == 4,
                    workspace: "default".to_string(),
                    workspace_id: switchy_uuid::Uuid::nil(),
                })
                .collect(),
            revision: 1,
        });
        assert!(state.scroll_anchor.is_none());
        assert_eq!(
            state
                .project(bmux_plugin_ui::ViewCx::default())
                .tab_ranges()
                .last()
                .unwrap()
                .tab_id,
            Uuid::from_u128(4)
        );
        state.scroll_anchor = Some(Uuid::from_u128(1));
        let mut updated = state.snapshot.clone();
        updated.revision += 1;
        state.replace_tabs(updated.clone());
        assert!(state.scroll_anchor.is_some());
        assert_eq!(state.scroll_anchor, Some(Uuid::from_u128(1)));
        updated.tabs.swap(0, 1);
        updated.revision += 1;
        state.replace_tabs(updated.clone());
        assert!(state.scroll_anchor.is_some());
        assert_eq!(
            state.scroll_anchor,
            Some(Uuid::from_u128(1)),
            "anchor follows stable tab identity"
        );
        updated.tabs.swap(0, 1);
        updated.tabs[4].active = false;
        updated.tabs[0].active = true;
        updated.revision += 1;
        state.replace_tabs(updated.clone());
        assert!(
            state.scroll_anchor.is_none(),
            "selection changes restore active reveal"
        );
        updated.tabs[0].active = false;
        updated.tabs[4].active = true;
        updated.revision += 1;
        state.replace_tabs(updated);
        state.scroll_anchor = Some(Uuid::from_u128(0));
        let scrolled = rendered_strip(&state, bmux_plugin_ui::ViewCx::default());
        let scrolled_tabs: Vec<_> = scrolled
            .interactive_regions
            .iter()
            .filter(|region| region.local_id.starts_with("tab:"))
            .map(|region| region.local_id.as_str())
            .collect();
        assert_eq!(
            scrolled_tabs,
            vec![
                format!("tab:{}", Uuid::from_u128(0)),
                format!("tab:{}", Uuid::from_u128(1)),
            ]
        );
        state.scroll_anchor = None;
        let surface = rendered_strip(&state, bmux_plugin_ui::ViewCx::default());
        let tabs: Vec<_> = surface
            .interactive_regions
            .iter()
            .filter(|region| region.local_id.starts_with("tab:"))
            .map(|region| region.local_id.as_str())
            .collect();
        assert_eq!(tabs.len(), 2);
        assert_eq!(tabs[1], format!("tab:{}", Uuid::from_u128(4)));
        assert!(
            surface_ops(&surface)
                .iter()
                .any(|op| matches!(op, RenderOp::TextRun { text, .. } if text.contains('◀')))
        );
    }

    #[test]
    fn visible_tab_lookup_accounts_for_overflow_marker() {
        let settings = Settings {
            maximum_visible_tabs: Some(2),
            ..Settings::default()
        };
        let mut state = CompanionState::new(settings);
        state.scroll_anchor = Some(Uuid::from_u128(1));
        state.snapshot.tabs = (0..4)
            .map(|index| tabs_list::TabListEntry {
                id: Uuid::from_u128(index),
                name: format!("w{index}"),
                active: index == 2,
                workspace: "default".to_string(),
                workspace_id: switchy_uuid::Uuid::nil(),
            })
            .collect();
        let surface = rendered_strip(&state, bmux_plugin_ui::ViewCx::default());
        let metadata = surface
            .metadata
            .as_ref()
            .expect("real tab-label producer metadata");
        assert!(metadata.selection.as_ref().unwrap().validate().is_ok());
        assert_ne!(metadata.selection.as_ref().unwrap().fragments(), []);
        assert!(metadata.text.values().any(|text| text.contains("w2")));
        assert_ne!(metadata.semantics.as_ref().unwrap().regions(), []);
        // Registry admission checks fragment containment/source bounds, not just
        // the selection scene's hierarchy. Exercise the actual producer output.
        let registry = bmux_plugin::surface::PluginSurfaceRegistry::new(2);
        registry
            .publish(
                OWNER,
                PluginSurfaceSnapshot {
                    revision: 1,
                    surfaces: vec![surface.clone()],
                },
            )
            .unwrap();
        let second_region = surface
            .interactive_regions
            .iter()
            .find(|region| region.local_id == format!("tab:{}", Uuid::from_u128(2)))
            .expect("active tab region");
        assert_eq!(
            state
                .project(bmux_plugin_ui::ViewCx::default())
                .tab_at_col(second_region.rect.x),
            Some(Uuid::from_u128(2))
        );
    }

    #[test]
    fn tab_label_truncation_preserves_combining_graphemes() {
        assert_eq!(truncate_to_width("e\u{301}x", 1), "e\u{301}");
    }

    #[test]
    fn compact_fact_style_maps_warning_role() {
        assert_eq!(
            compact_fact_style(PresentationFactRole::Warning, RenderStyle::new(),).fg,
            Some(bmux_plugin::RenderColor::Named(
                RenderNamedColor::BrightYellow
            ))
        );
    }

    #[test]
    fn surface_uses_stable_tab_regions() {
        let mut state = CompanionState::new(Settings::default());
        let id = Uuid::from_u128(7);
        state.replace_tabs(tabs_list::TabListSnapshot {
            tabs: vec![tabs_list::TabListEntry {
                id,
                name: "main".to_string(),
                active: true,
                workspace: "default".to_string(),
                workspace_id: switchy_uuid::Uuid::nil(),
            }],
            revision: 1,
        });
        let surface = rendered_strip(&state, bmux_plugin_ui::ViewCx::default());
        let regions = surface
            .interactive_regions
            .iter()
            .map(|region| region.local_id.as_str())
            .filter(|id| *id != "strip")
            .collect::<Vec<_>>();
        assert_eq!(
            regions,
            [format!("workspace:{}", Uuid::nil()), format!("tab:{id}")]
        );
        assert!(surface.accepts_input);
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
