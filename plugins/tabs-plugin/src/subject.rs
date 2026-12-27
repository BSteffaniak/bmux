//! Whose tab a navigation command reads and changes.
//!
//! A key binding acts on the client that pressed it, the caller. A command run
//! in a shell acts on an attached client of the same principal
//! (`tabs-client-commands/v1`): its own connection shows nothing.

use super::{
    Host, TabCycleDirection, TabsPlugin, activate_tab_anywhere, active_workspace_id, caller_visits,
    close_current_tab_in_order, context_selector_by_id, context_workspace_id, current_context,
    cycle_tab_in_order, dispatch_client, goto_tab_in_order, list_contexts, select_context,
    session_scope, switch_tab_in, typed_service_error,
};
use bmux_clients_plugin_api::clients_target_v1::{self, Target};
use bmux_contexts_plugin_api::contexts_client_view_v1::{self, ClientView};
use bmux_contexts_plugin_api::contexts_state::ContextSummary;
use bmux_pane_runtime_plugin_api::pane_runtime_state;
use bmux_plugin_sdk::NativeCommandContext;
use bmux_plugin_sdk::rt::time;
use bmux_tabs_plugin_api::tabs_client_commands::{self, ClientTabAck, ClientTabAction};
use std::time::Duration;
use switchy_uuid::Uuid;

#[derive(Clone, Copy, Debug)]
pub enum Subject {
    /// The client that issued this invocation.
    Caller,
    /// Another attached client, already checked to be the caller's principal's.
    Client(Uuid),
}

impl Subject {
    async fn view(client: Uuid, caller: &impl Host) -> Result<ClientView, String> {
        contexts_client_view_v1::client::view_of(&mut dispatch_client(caller), client)
            .await
            .map_err(|error| typed_service_error("contexts-client-view-v1/view-of", error))
    }

    /// The tab it has selected. Another client that selected none has none,
    /// and does not get the tab the server used last.
    pub async fn current_tab(self, caller: &impl Host) -> Result<Option<ContextSummary>, String> {
        let client = match self {
            Self::Caller => return current_context(caller).await,
            Self::Client(client) => client,
        };
        let Some(selected) = Self::view(client, caller).await?.selected else {
            return Ok(None);
        };
        Ok(list_contexts(caller)
            .await?
            .into_iter()
            .find(|tab| tab.id == selected))
    }

    /// The workspace it is in.
    pub async fn workspace(self, caller: &impl Host) -> Result<Uuid, String> {
        match self {
            Self::Caller => Ok(active_workspace_id(caller).await),
            Self::Client(client) => self
                .current_tab(caller)
                .await?
                .as_ref()
                .map(context_workspace_id)
                .ok_or_else(|| format!("client {client} has no tab selected")),
        }
    }

    /// The tabs it visited, newest first.
    pub async fn visits(self, caller: &impl Host) -> Result<Vec<Uuid>, String> {
        match self {
            Self::Caller => caller_visits(caller).await,
            Self::Client(client) => Ok(Self::view(client, caller).await?.visits),
        }
    }

    /// Select a tab of its workspace for it.
    pub async fn select(self, caller: &impl Host, tab: Uuid) -> Result<(), String> {
        match self {
            Self::Caller => select_context(caller, context_selector_by_id(tab))
                .await
                .map(|_| ()),
            Self::Client(client) => select_for(caller, client, tab).await,
        }
    }

    /// Wait until it shows `tab`, which is selected for it, and fail when it does not:
    /// its attachment moves by itself, and one bound to its tab (a kiosk) never does.
    pub async fn must_show(self, caller: &impl Host, tab: Uuid) -> Result<(), String> {
        // Closing waits twice, and a command line gives a request 5 seconds.
        const LONGEST: Duration = Duration::from_secs(2);
        let Self::Client(client) = self else {
            return Ok(());
        };
        let session = session_scope::of_tab(caller, tab).await?;
        let shows = async {
            loop {
                let target = target(caller, Some(client), None).await?;
                if session.is_some() && session == target.session_id {
                    return Ok(());
                }
                time::sleep(Duration::from_millis(10)).await;
            }
        };
        time::timeout(LONGEST, shows).await.unwrap_or_else(|_| {
            Err(format!(
                "client {client} does not show tab {tab}: it may not leave its tab, or does not answer"
            ))
        })
    }

    /// Select a tab of any workspace for it.
    pub async fn select_anywhere(self, caller: &impl Host, tab: Uuid) -> Result<(), String> {
        match self {
            Self::Caller => activate_tab_anywhere(caller, tab).await,
            Self::Client(client) => select_for(caller, client, tab).await,
        }
    }
}

pub async fn target(
    caller: &impl Host,
    client: Option<Uuid>,
    shown: Option<Uuid>,
) -> Result<Target, String> {
    clients_target_v1::client::resolve(&mut dispatch_client(caller), client, shown)
        .await
        .map_err(|error| typed_service_error("clients-target-v1/resolve", error))?
}

async fn select_for(caller: &impl Host, client: Uuid, tab: Uuid) -> Result<(), String> {
    use super::personal_views::attachments::ClientSelection as _;
    super::ContextsClientSelection(caller.clone())
        .select_for(client, tab)
        .await
}

/// The session `pane` runs in; `None` when this server has no such pane.
pub async fn pane_session(caller: &impl Host, pane: Uuid) -> Result<Option<Uuid>, String> {
    let listed = pane_runtime_state::client::list_pane_processes(&mut dispatch_client(caller))
        .await
        .map_err(|error| typed_service_error("pane-runtime-state/list-pane-processes", error))?
        .map_err(|error| format!("list-pane-processes failed: {error:?}"))?;
    Ok(listed
        .panes
        .into_iter()
        .find(|process| process.pane_id == pane)
        .map(|process| process.session_id))
}

/// Who looks at `pane`: the client whose own it is, or the session it shows in.
/// Neither for a pane of every session, or one this server does not have.
pub async fn pane_viewer(
    caller: &impl Host,
    pane: Uuid,
) -> Result<(Option<Uuid>, Option<Uuid>), String> {
    let Some(session) = pane_session(caller, pane).await? else {
        return Ok((None, None));
    };
    let floating =
        pane_runtime_state::client::list_floating_panes(&mut dispatch_client(caller), session)
            .await
            .map_err(|error| typed_service_error("pane-runtime-state/list-floating-panes", error))?
            .map_err(|error| format!("list-floating-panes failed: {error:?}"))?;
    Ok(floating
        .panes
        .into_iter()
        .find(|surface| surface.pane_id == pane)
        .map_or((None, Some(session)), |surface| {
            match (surface.scope.as_str(), surface.client_id) {
                ("server_global", _) => (None, None),
                ("client_global", Some(client)) => (Some(client), None),
                // One without a client shows in its own session only.
                _ => (None, Some(session)),
            }
        }))
}

/// `tabs-client-commands/v1.act`.
pub async fn act(
    plugin: &TabsPlugin,
    caller: &impl Host,
    client: Option<Uuid>,
    pane: Option<Uuid>,
    action: ClientTabAction,
) -> Result<ClientTabAck, String> {
    // Before the client: an unknown session is wrong for any of them.
    let session = match &action {
        ClientTabAction::Switch {
            session: Some(session),
            ..
        } => Some(session_scope::named(caller, session).await?),
        _ => None,
    };
    let (client, shown) = match pane {
        Some(pane) if client.is_none() => pane_viewer(caller, pane).await?,
        _ => (client, None),
    };
    let client = target(caller, client, shown).await?.client_id;
    let subject = Subject::Client(client);
    let state = &plugin.runtime_state;
    let navigation = plugin.personal_navigation(Some(client));
    let order = Some(&navigation);
    let cycle =
        |direction| cycle_tab_in_order(caller, subject, state, direction, Some(client), order);
    let closes = matches!(action, ClientTabAction::CloseCurrent);
    let ack = match action {
        ClientTabAction::Next => cycle(TabCycleDirection::Next).await?,
        ClientTabAction::Previous => cycle(TabCycleDirection::Previous).await?,
        ClientTabAction::Last => cycle(TabCycleDirection::Last).await?,
        ClientTabAction::Goto { index } => {
            let index = usize::try_from(index).map_err(|error| error.to_string())?;
            goto_tab_in_order(caller, subject, state, index, order).await?
        }
        ClientTabAction::Switch { target, .. } => {
            switch_tab_in(caller, subject, state, session, &target).await?
        }
        ClientTabAction::CloseCurrent => {
            let settings = plugin.settings();
            close_current_tab_in_order(caller, subject, state, settings.as_ref(), order).await?
        }
    };
    let tab_id = ack
        .id
        .and_then(|id| Uuid::parse_str(&id).ok())
        .ok_or_else(|| "the tab command named no tab".to_string())?;
    if !closes {
        subject.must_show(caller, tab_id).await?;
    }
    Ok(ClientTabAck {
        client_id: client,
        tab_id,
    })
}

/// Run a navigation command for an attached client, when that is whom it is
/// for: a shell command, or one that names a client. `None` leaves it to act
/// on the caller, as a key binding does.
pub async fn command(
    plugin: &TabsPlugin,
    caller: &impl Host,
    context: &NativeCommandContext,
) -> Result<Option<ClientTabAck>, String> {
    let (client, arguments) = client_option(&context.arguments)?;
    if client.is_none() && !context.invocation_source.is_cli() {
        return Ok(None);
    }
    let action = match context.command.as_str() {
        "next-tab" => ClientTabAction::Next,
        "prev-tab" => ClientTabAction::Previous,
        "last-tab" => ClientTabAction::Last,
        "goto-tab" => ClientTabAction::Goto {
            index: u32::try_from(super::tab_index(&arguments)?)
                .map_err(|_| "no tab has so high an index".to_string())?,
        },
        "switch-tab" => {
            let (session, arguments) = session_scope::split_argument(&arguments)?;
            ClientTabAction::Switch {
                target: super::positional_value(&arguments)
                    .ok_or_else(|| "missing required TARGET argument".to_string())?,
                session,
            }
        }
        "close-current-tab" => ClientTabAction::CloseCurrent,
        _ => return Ok(None),
    };
    // A shell's process holds none of the server's state, so the server acts.
    // An invocation for a client runs on the server's own instance, which a
    // call back into this plugin would re-enter.
    if context.caller_client_id.is_some() {
        return act(plugin, caller, client, None, action).await.map(Some);
    }
    let pane = shell_pane();
    tabs_client_commands::client::act(&mut dispatch_client(caller), client, pane, action)
        .await
        .map_err(|error| command_failed("tabs-client-commands/act", &error))?
        .map(Some)
}

/// Split `--client CLIENT_ID` off a command's arguments.
pub fn client_option(arguments: &[String]) -> Result<(Option<Uuid>, Vec<String>), String> {
    let (client, arguments) = session_scope::split_option(arguments, &["--client"])?;
    let client = client
        .map(|id| Uuid::parse_str(&id).map_err(|_| format!("--client must be a UUID, got '{id}'")))
        .transpose()?;
    Ok((client, arguments))
}

/// The pane whose shell runs this command line.
pub fn shell_pane() -> Option<Uuid> {
    // simulation-safe: only a command line reads its own shell's environment
    let pane = std::env::var("BMUX_PANE_ID").ok()?;
    Uuid::parse_str(&pane).ok()
}

/// Why a command line's request to `service` failed.
pub fn command_failed(
    service: &'static str,
    error: &bmux_plugin_sdk::TypedServiceClientError,
) -> String {
    let failed = typed_service_error(service, error);
    if error.is_service_absent() || failed.contains(NO_PROVIDER) {
        "the running server is older than this command; restart it".to_string()
    } else {
        failed
    }
}

/// How a server says that it lacks a checked service. A command line's own route
/// passes on only the text of that error, not its code.
const NO_PROVIDER: &str = "no checked BPDL provider registered for service route";
