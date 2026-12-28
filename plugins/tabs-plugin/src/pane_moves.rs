//! Moving running panes: to another place in their tab, to a new tab, or to another one.
//!
//! The pane runtime moves the pane, in one step; what is left here is the tab around it: a
//! break makes one, and a join leaves the workspace of a tab that closed.

use super::subject::{self, Subject, pane_session, pane_viewer};
use super::{
    BoundView, ContextSummary, Host, TabRuntimeStateHandle, TabsPlugin, command_session,
    context_workspace_id, dispatch_client, filter_contexts_for_workspace, has_flag, kill_workspace,
    list_contexts, navigation_contexts, new_tab_identity, on_last_tab_closed_setting, option_value,
    place_created_tab, positional_skipping, positional_value, publish_tab_list_snapshot,
    resolve_session_id, selector_matches_context, session_scope, typed_service_error,
};
use bmux_pane_runtime_plugin_api::pane_runtime_commands::PaneCommandError;
use bmux_pane_runtime_plugin_api::pane_runtime_layout_v1::{
    self as layout, PaneArrangement, PaneSide, PaneStep,
};
use bmux_pane_runtime_plugin_api::{
    pane_runtime_moves_state_v1 as moves_state, pane_runtime_moves_v1 as moves,
};
use bmux_plugin_sdk::NativeCommandContext;
use bmux_tabs_plugin_api::tabs_pane_moves_v1::{self, JoinSide, PaneMoved, ShellMove};
use switchy_uuid::Uuid;

/// What the pane runtime refused, as its own words where it gives any.
fn refused(command: &str, error: PaneCommandError) -> String {
    match error {
        PaneCommandError::Denied { reason } | PaneCommandError::Failed { reason } => {
            format!("{command}: {reason}")
        }
        PaneCommandError::SessionNotFound => format!("{command}: session not found"),
        PaneCommandError::PaneNotFound => format!("{command}: pane not found"),
    }
}

/// The pane the option `name` names, if it was given.
fn pane_argument(arguments: &[String], name: &str) -> Result<Option<Uuid>, String> {
    option_value(arguments, name)
        .map(|value| {
            Uuid::parse_str(&value).map_err(|error| format!("invalid pane id '{value}': {error}"))
        })
        .transpose()
}

fn parse_side(value: &str) -> Result<PaneSide, String> {
    match value {
        "left" => Ok(PaneSide::Left),
        "right" => Ok(PaneSide::Right),
        "up" => Ok(PaneSide::Up),
        "down" => Ok(PaneSide::Down),
        "next" => Ok(PaneSide::Next),
        "prev" | "previous" => Ok(PaneSide::Previous),
        other => Err(format!(
            "unknown direction '{other}' (expected next/prev/left/right/up/down)"
        )),
    }
}

fn parse_step(value: &str) -> Result<PaneStep, String> {
    match value {
        "next" => Ok(PaneStep::Next),
        "prev" | "previous" => Ok(PaneStep::Previous),
        other => Err(format!("unknown direction '{other}' (expected next/prev)")),
    }
}

fn parse_arrangement(value: &str) -> Result<PaneArrangement, String> {
    match value {
        "equal" => Ok(PaneArrangement::Equal),
        "columns" => Ok(PaneArrangement::Columns),
        "rows" => Ok(PaneArrangement::Rows),
        "main-left" => Ok(PaneArrangement::MainLeft),
        "main-top" => Ok(PaneArrangement::MainTop),
        "grid" => Ok(PaneArrangement::Grid),
        "next" => Ok(PaneArrangement::Next),
        "prev" | "previous" => Ok(PaneArrangement::Previous),
        other => Err(format!(
            "unknown layout '{other}' (expected equal/columns/rows/main-left/main-top/grid/next/prev)"
        )),
    }
}

/// Run `swap-pane`, `rotate-panes` or `select-layout`. A pane already at the edge, or panes that
/// already are so, are no failure.
pub async fn arrange_command(
    caller: &impl Host,
    context: &NativeCommandContext,
) -> Result<(), String> {
    let command = context.command.as_str();
    let (_, arguments) = session_scope::split_argument(&context.arguments)?;
    let direction = option_value(&arguments, "direction");
    let mut pane = pane_argument(&arguments, "pane-id")?;
    let mut session = command_session(caller, context).await?;
    if session.is_none() && of_shell(context) {
        // Its connection shows no session: the panes around the shell's own are meant.
        let source = source_of(caller, None, pane, subject::shell_pane()).await?;
        if let Some((of, own)) = source {
            (session, pane) = (session_scope::selector(Some(of)), own);
        }
    }
    let mut client = dispatch_client(caller);
    let arranged = match command {
        "swap-pane" => {
            let direction = direction.ok_or_else(|| "--direction is required".to_string())?;
            let side = parse_side(&direction)?;
            let session = resolve_session_id(caller, session.as_ref()).await?;
            layout::client::swap_pane(&mut client, session, pane, side).await
        }
        "rotate-panes" => {
            let step = direction
                .as_deref()
                .map_or(Ok(PaneStep::Next), parse_step)?;
            let session = resolve_session_id(caller, session.as_ref()).await?;
            layout::client::rotate_panes(&mut client, session, step).await
        }
        _ => {
            let layout = positional_value(&arguments)
                .ok_or_else(|| "missing required LAYOUT argument".to_string())?;
            let arrangement = parse_arrangement(&layout)?;
            let session = resolve_session_id(caller, session.as_ref()).await?;
            layout::client::arrange_panes(&mut client, session, arrangement).await
        }
    };
    arranged
        .map_err(|error| typed_service_error("pane-runtime-layout-v1", error))?
        .map_err(|error| refused(command, error))?;
    Ok(())
}

/// The session a pane is moved from: `session`, or the caller's.
pub async fn source_session(caller: &impl Host, session: Option<Uuid>) -> Result<Uuid, String> {
    resolve_session_id(caller, session_scope::selector(session).as_ref()).await
}

/// The pane that a move of `pane` out of `session` takes: without `pane` the one that `client`,
/// or else the caller, has in focus there. A floating pane of every session may be in another.
pub async fn pane_to_move(
    caller: &impl Host,
    session: Uuid,
    pane: Option<Uuid>,
    client: Option<Uuid>,
) -> Result<moves_state::PanePlace, String> {
    moves_state::client::pane_to_move(&mut dispatch_client(caller), session, pane, client)
        .await
        .map_err(|error| typed_service_error("pane-runtime-moves-state-v1/pane-to-move", error))?
        .map_err(|error| refused("pane-to-move", error))
}

/// What a move command asks for.
struct Request {
    /// `--client`.
    client: Option<Uuid>,
    /// `--session`, as given.
    session: Option<String>,
    pane: Option<Uuid>,
    /// Whether the client goes along.
    follow: bool,
    kind: Kind,
}

enum Kind {
    Break {
        name: Option<String>,
    },
    Join {
        target: String,
        beside: Option<Uuid>,
        side: JoinSide,
    },
}

impl Request {
    fn parse(command: &str, arguments: &[String]) -> Result<Self, String> {
        let (client, arguments) = subject::client_option(arguments)?;
        let (session, arguments) = session_scope::split_argument(&arguments)?;
        let kind = if command == "break-pane" {
            Kind::Break {
                name: option_value(&arguments, "name"),
            }
        } else {
            let options = ["beside", "direction", "pane-id"];
            Kind::Join {
                target: positional_skipping(&arguments, &options, 0)
                    .ok_or_else(|| "missing required TAB argument".to_string())?,
                beside: pane_argument(&arguments, "beside")?,
                side: match option_value(&arguments, "direction").as_deref() {
                    None | Some("right") => JoinSide::Right,
                    Some("left") => JoinSide::Left,
                    Some("up") => JoinSide::Up,
                    Some("down") => JoinSide::Down,
                    Some(other) => {
                        return Err(format!(
                            "unknown direction '{other}' (expected right/left/up/down)"
                        ));
                    }
                },
            }
        };
        Ok(Self {
            client,
            session,
            pane: pane_argument(&arguments, "pane-id")?,
            follow: !has_flag(&arguments, "stay"),
            kind,
        })
    }
}

/// A command line, whose own connection shows nothing.
const fn of_shell(context: &NativeCommandContext) -> bool {
    context.invocation_source.is_cli() && context.caller_client_id.is_none()
}

/// Run `break-pane` or `join-pane`. What moved, and whether the client that ran the command
/// shows it now.
pub async fn command(
    plugin: &TabsPlugin,
    caller: &impl Host,
    context: &NativeCommandContext,
) -> Result<(PaneMoved, bool), String> {
    let request = Request::parse(&context.command, &context.arguments)?;
    if of_shell(context) {
        // A shell's process holds none of the server's state, so the server acts.
        let shell = ShellMove {
            client_id: request.client,
            shell_pane_id: subject::shell_pane(),
            session: request.session,
            pane_id: request.pane,
            follow: request.follow,
        };
        let mut client = dispatch_client(caller);
        let moved = match request.kind {
            Kind::Break { name } => {
                tabs_pane_moves_v1::client::break_pane_from_shell(&mut client, shell, name).await
            }
            Kind::Join {
                target,
                beside,
                side,
            } => {
                tabs_pane_moves_v1::client::join_pane_from_shell(
                    &mut client,
                    shell,
                    target,
                    beside,
                    side,
                )
                .await
            }
        };
        return moved
            .map_err(|error| subject::command_failed("tabs-pane-moves-v1", &error))?
            .map(|moved| (moved, false));
    }
    if request.client.is_some() {
        let moved = for_client(plugin, caller, None, request).await?;
        return Ok((moved, false));
    }
    let session = command_session(caller, context).await?;
    let session = resolve_session_id(caller, session.as_ref()).await?;
    let subject = Subject::Caller;
    let follow = request.follow;
    run(
        plugin,
        caller,
        Some(subject),
        session,
        context.caller_client_id,
        request,
    )
    .await
    .map(|moved| (moved, follow))
}

/// The session and pane a command from a shell in `shell_pane` moves: those it names, or the
/// shell's own. `None` when it names none and runs in no pane of this server.
async fn source_of(
    caller: &impl Host,
    session: Option<Uuid>,
    pane: Option<Uuid>,
    shell_pane: Option<Uuid>,
) -> Result<Option<(Uuid, Option<Uuid>)>, String> {
    if let Some(session) = session {
        return Ok(Some((session, pane)));
    }
    if let Some(pane) = pane {
        let session = pane_session(caller, pane).await?;
        let session = session.ok_or_else(|| format!("no pane has the id {pane}"))?;
        return Ok(Some((session, Some(pane))));
    }
    let Some(pane) = shell_pane else {
        return Ok(None);
    };
    let session = pane_session(caller, pane).await?;
    Ok(session.map(|session| (session, Some(pane))))
}

/// `break-pane` or `join-pane` for an attached client: the one it names, else the one that shows
/// the pane its shell runs in, else the person's only one. With `--stay` nobody has to go along,
/// so none has to be found, unless it says what is meant.
async fn for_client(
    plugin: &TabsPlugin,
    caller: &impl Host,
    shell_pane: Option<Uuid>,
    request: Request,
) -> Result<PaneMoved, String> {
    // Before the client: an unknown session or pane is wrong for any of them.
    let session = match &request.session {
        Some(session) => Some(session_scope::named(caller, session).await?),
        None => None,
    };
    let source = source_of(caller, session, request.pane, shell_pane).await?;
    let relative = matches!(&request.kind, Kind::Join { target, .. }
        if ["next", "prev", "active"].contains(&target.as_str()));
    let client = if request.follow || request.client.is_some() || source.is_none() || relative {
        let (named, shown) = match shell_pane {
            Some(pane) if request.client.is_none() => pane_viewer(caller, pane).await?,
            _ => (request.client, None),
        };
        let found = subject::target(caller, named, shown).await;
        Some(found.map_err(|error| {
            if source.is_some() && !relative && request.client.is_none() {
                format!("{error}; or move the pane alone with --stay")
            } else {
                error
            }
        })?)
    } else {
        None
    };
    let (session, pane) = source
        .or_else(|| Some((client.as_ref()?.session_id?, None)))
        .ok_or_else(|| "that client shows no tab to move a pane from".to_string())?;
    let client = client.map(|client| client.client_id);
    let request = Request { pane, ..request };
    let subject = client.map(Subject::Client);
    run(plugin, caller, subject, session, client, request).await
}

/// `break-pane` or `join-pane` of a command line (`tabs-pane-moves-v1`).
pub async fn break_from_shell(
    plugin: &TabsPlugin,
    caller: &impl Host,
    shell: ShellMove,
    name: Option<String>,
) -> Result<PaneMoved, String> {
    from_shell(plugin, caller, shell, Kind::Break { name }).await
}

/// See [`break_from_shell`].
pub async fn join_from_shell(
    plugin: &TabsPlugin,
    caller: &impl Host,
    shell: ShellMove,
    target: String,
    beside: Option<Uuid>,
    side: JoinSide,
) -> Result<PaneMoved, String> {
    let kind = Kind::Join {
        target,
        beside,
        side,
    };
    from_shell(plugin, caller, shell, kind).await
}

async fn from_shell(
    plugin: &TabsPlugin,
    caller: &impl Host,
    shell: ShellMove,
    kind: Kind,
) -> Result<PaneMoved, String> {
    let request = Request {
        client: shell.client_id,
        session: shell.session,
        pane: shell.pane_id,
        follow: shell.follow,
        kind,
    };
    for_client(plugin, caller, shell.shell_pane_id, request).await
}

/// Move the pane `request` names out of `session`. `subject` is whom the command acts for, and
/// `client` that client, whose own order of tabs counts.
async fn run(
    plugin: &TabsPlugin,
    caller: &impl Host,
    subject: Option<Subject>,
    session: Uuid,
    client: Option<Uuid>,
    request: Request,
) -> Result<PaneMoved, String> {
    let state = &plugin.runtime_state;
    let follow = subject.filter(|_| request.follow);
    // Before that client goes anywhere: what it has in focus changes with it.
    let focused_by = match subject {
        Some(Subject::Client(client)) => Some(client),
        _ => None,
    };
    let from = pane_to_move(caller, session, request.pane, focused_by).await?;
    match request.kind {
        Kind::Break { name } => {
            let bound = plugin.attachments.bound_view(client);
            let pane = Some(from.pane_id);
            break_pane(caller, state, session, pane, name, follow, bound).await
        }
        Kind::Join {
            target,
            beside,
            side,
        } => {
            let tab = match (target.as_str(), subject) {
                (direction @ ("next" | "prev"), Some(subject)) => {
                    let navigation = plugin.personal_navigation(client);
                    let order =
                        navigation_contexts(caller, subject, state, Some(&navigation)).await?;
                    let current = session_scope::active_tab(caller, session).await?.id;
                    tab_beside(&order, current, direction == "next")?
                }
                _ => named_tab(caller, subject, session, &target).await?,
            };
            let join = Join {
                from,
                tab,
                beside,
                side,
                follow,
            };
            join_pane(caller, state, join, plugin.settings().as_ref()).await
        }
    }
}

/// The tab after `current` in `order`, or before it, around the ends.
fn tab_beside(order: &[ContextSummary], current: Uuid, forward: bool) -> Result<Uuid, String> {
    let step = if forward { 1 } else { order.len().max(1) - 1 };
    let beside = match order.iter().position(|tab| tab.id == current) {
        Some(index) => order.get((index + step) % order.len()),
        // Not in the caller's view: next and previous enter it at its ends.
        None if forward => order.first(),
        None => order.last(),
    };
    beside
        .map(|tab| tab.id)
        .filter(|tab| *tab != current)
        .ok_or_else(|| "there is no other tab to join".to_string())
}

/// The one tab `target` names, in the workspace of `session` if one there has that name.
async fn named_tab(
    caller: &impl Host,
    subject: Option<Subject>,
    session: Uuid,
    target: &str,
) -> Result<Uuid, String> {
    let subject = subject.unwrap_or(Subject::Caller);
    let selector = session_scope::target(caller, subject, None, target).await?;
    let all = list_contexts(caller).await?;
    let source = session_scope::tabs(caller, Some(session)).await?;
    let around = source.first().map_or_else(Vec::new, |tab| {
        filter_contexts_for_workspace(all.clone(), context_workspace_id(tab))
    });
    for contexts in [around, all] {
        let named = contexts
            .iter()
            .filter(|tab| selector_matches_context(&selector, tab))
            .map(|tab| tab.id)
            .collect::<Vec<_>>();
        match named[..] {
            [] => {}
            [tab] => return Ok(tab),
            _ => {
                let ids = named.iter().map(Uuid::to_string).collect::<Vec<_>>();
                return Err(format!(
                    "tab name '{target}' is ambiguous; use one of these ids: {}",
                    ids.join(", ")
                ));
            }
        }
    }
    Err(format!("no tab '{target}'"))
}

/// Move a pane of `session` (its active one without `pane`) into a new tab, which `follow`
/// shows then.
pub async fn break_pane(
    caller: &impl Host,
    runtime_state: &TabRuntimeStateHandle,
    session: Uuid,
    pane: Option<Uuid>,
    name: Option<String>,
    follow: Option<Subject>,
    bound: BoundView,
) -> Result<PaneMoved, String> {
    // The contexts plugin selects the tab for the caller; another client gets it below.
    let caller_follows = matches!(follow, Some(Subject::Caller));
    let (name, attributes) = new_tab_identity(caller, runtime_state, name, Some(session)).await?;
    let mut client = dispatch_client(caller);
    let moved = moves::client::break_pane(
        &mut client,
        session,
        pane,
        Some(name.clone()),
        caller_follows,
    )
    .await
    .map_err(|error| typed_service_error("pane-runtime-moves-v1/break-pane", error))?
    .map_err(|error| refused("break-pane", error))?;
    let created =
        bmux_contexts_plugin_api::contexts_adoption_v1::client::create_context_for_session(
            &mut client,
            moved.session_id,
            Some(name.clone()),
            attributes.clone(),
            caller_follows,
        )
        .await
        .map_err(|error| typed_service_error("contexts-adoption-v1", error))
        .and_then(|created| created.map_err(|error| format!("{error:?}")));
    let created = match created {
        Ok(created) => created,
        Err(error) => {
            // A pane without a tab cannot be reached: put it back.
            let back = moves::client::join_pane(
                &mut client,
                moved.session_id,
                Some(moved.pane_id),
                moved.source_session_id,
                None,
                moves::JoinSide::Right,
                caller_follows,
            )
            .await;
            if matches!(back, Ok(Ok(_))) {
                return Err(format!(
                    "break-pane: creating the tab failed: {error}; the pane is back in its tab, \
                     to the right of the active one"
                ));
            }
            let tab = session_scope::tabs(caller, Some(moved.source_session_id)).await;
            let tab = tab.ok().and_then(|tabs| Some(tabs.first()?.id));
            return Err(stranded(&error, moved.session_id, tab));
        }
    };
    let tab = ContextSummary {
        id: created.id,
        name: Some(name),
        attributes,
    };
    // The tab exists and has the pane, wherever the order puts it.
    if let Err(error) = place_created_tab(caller, runtime_state, &tab, bound).await {
        super::log_tab_rename_error(caller, format!("tab {} created; {error}", tab.id)).await;
    }
    if let Some(subject @ Subject::Client(_)) = follow {
        let shown = show(caller, subject, tab.id).await;
        shown.map_err(|error| format!("the pane moved to tab {}, but {error}", tab.id))?;
    }
    Ok(PaneMoved {
        pane_id: moved.pane_id,
        tab_id: tab.id,
        session_id: moved.session_id,
        source_closed: moved.source_ended,
    })
}

/// What to do about a pane that is in no tab: its session, which has none, still takes it.
fn stranded(error: &str, session: Uuid, tab: Option<Uuid>) -> String {
    let tab = tab.map_or_else(|| "TAB".to_string(), |tab| tab.to_string());
    format!(
        "break-pane: creating the tab failed: {error}; the pane runs on without a tab, and \
         `bmux join-pane {tab} --session {session} --stay` brings it into one"
    )
}

/// Select `tab` for `subject`, and wait until it is shown.
async fn show(caller: &impl Host, subject: Subject, tab: Uuid) -> Result<(), String> {
    subject.select_anywhere(caller, tab).await?;
    subject.must_show(caller, tab).await
}

/// A pane to move, and where to.
pub struct Join {
    pub from: moves_state::PanePlace,
    pub tab: Uuid,
    /// The pane of that tab to go beside: its active one if none is given.
    pub beside: Option<Uuid>,
    pub side: JoinSide,
    /// Who shows that tab from then on, if anyone.
    pub follow: Option<Subject>,
}

/// Move a pane into another tab. `on_last_tab_closed` applies when that closed the last tab of
/// the workspace it left.
pub async fn join_pane(
    caller: &impl Host,
    runtime_state: &TabRuntimeStateHandle,
    join: Join,
    settings: Option<&bmux_toml::Value>,
) -> Result<PaneMoved, String> {
    let delete_empty = on_last_tab_closed_setting(settings)? == "delete";
    let tabs = list_contexts(caller).await?;
    let target_workspace = tabs
        .iter()
        .find(|tab| tab.id == join.tab)
        .map(context_workspace_id)
        .ok_or_else(|| format!("no tab '{}'", join.tab))?;
    let target = session_scope::of_tab(caller, join.tab)
        .await?
        .ok_or_else(|| format!("tab {} runs no session", join.tab))?;
    let source = session_scope::tabs(caller, Some(join.from.session_id)).await?;
    // Another client goes there before the pane does: the tab the pane leaves may close with
    // it, and a client cannot leave a tab that is closing.
    let went = match join.follow {
        Some(subject @ Subject::Client(_)) => {
            let from = subject.current_tab(caller).await?.map(|tab| tab.id);
            let went = (subject, from);
            if let Err(error) = show(caller, subject, join.tab).await {
                come_back(caller, went).await;
                return Err(format!("{error}; the pane was not moved"));
            }
            Some(went)
        }
        _ => None,
    };
    let mut client = dispatch_client(caller);
    let moved = moves::client::join_pane(
        &mut client,
        join.from.session_id,
        Some(join.from.pane_id),
        target,
        join.beside,
        match join.side {
            JoinSide::Left => moves::JoinSide::Left,
            JoinSide::Right => moves::JoinSide::Right,
            JoinSide::Up => moves::JoinSide::Up,
            JoinSide::Down => moves::JoinSide::Down,
        },
        join.follow.is_some(),
    )
    .await
    .map_err(|error| typed_service_error("pane-runtime-moves-v1/join-pane", error))
    .and_then(|moved| moved.map_err(|error| refused("join-pane", error)));
    let moved = match moved {
        Ok(moved) => moved,
        Err(error) => {
            if let Some(went) = went {
                come_back(caller, went).await;
            }
            return Err(error);
        }
    };
    // The pane has moved: what fails from here on does not undo that.
    if matches!(join.follow, Some(Subject::Caller))
        && super::active_workspace_id(caller).await != target_workspace
        && let Err(error) = super::activate_tab_anywhere(caller, join.tab).await
    {
        super::log_tab_rename_error(caller, format!("joined tab not shown: {error}")).await;
    }
    if let Some(workspace) = source.first().map(context_workspace_id)
        && moved.source_ended
        && delete_empty
        && filter_contexts_for_workspace(list_contexts(caller).await?, workspace).is_empty()
        && let Err(error) = kill_workspace(caller, workspace).await
    {
        super::log_tab_rename_error(caller, format!("emptied workspace not closed: {error}")).await;
    }
    publish_tab_list_snapshot(caller, runtime_state).await;
    Ok(PaneMoved {
        pane_id: moved.pane_id,
        tab_id: join.tab,
        session_id: target,
        source_closed: moved.source_ended,
    })
}

/// Show a client the tab it was in before a move that was refused.
async fn come_back(caller: &impl Host, (subject, from): (Subject, Option<Uuid>)) {
    if let Some(tab) = from
        && let Err(error) = subject.select_anywhere(caller, tab).await
    {
        super::log_tab_rename_error(caller, format!("client did not go back: {error}")).await;
    }
}
