//! Which tabs a command is about: `--session` names a whole session, whose
//! tabs are many, and `--tab` one tab, by whose runtime pane operations know
//! it.
//!
//! A command given either acts within exactly that or fails before it changes
//! anything. An unknown name or id, or a name several share, is never treated
//! as "none given": without one some commands act on every tab.

use super::{
    Host, Selector, Subject, context_selector_by_id, dispatch_client, list_contexts,
    parse_selector, resolve_session_id, selector_by_id, selector_matches_context,
    typed_service_error,
};
use bmux_contexts_plugin_api::contexts_bindings_v1;
use bmux_contexts_plugin_api::contexts_state::{ContextSelector, ContextSummary};
use bmux_sessions_plugin_api::sessions_state;
use bmux_workspaces_plugin_api::whole_sessions_state_v1::{self, SessionSummary};
use std::collections::BTreeSet;
use switchy_uuid::Uuid;

/// The target word for the active tab of the session a command acts in.
const ACTIVE: &str = "active";

/// The tabs a command may act on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Within {
    Everywhere,
    /// Those a runtime runs: one today.
    Runtime(Uuid),
    /// Those of a whole session, the one used last first.
    Session {
        name: String,
        tabs: Vec<Uuid>,
        /// Its first workspace, for a tab when it has none.
        workspace: Option<Uuid>,
    },
}

impl Within {
    pub const fn is_everywhere(&self) -> bool {
        matches!(self, Self::Everywhere)
    }

    /// The tab used last in it, when it says that.
    pub fn latest(&self) -> Option<Uuid> {
        match self {
            Self::Session { tabs, .. } => tabs.first().copied(),
            Self::Everywhere | Self::Runtime(_) => None,
        }
    }

    /// The workspace for a first tab in it, when it says that.
    pub const fn first_workspace(&self) -> Option<Uuid> {
        match self {
            Self::Session { workspace, .. } => *workspace,
            Self::Everywhere | Self::Runtime(_) => None,
        }
    }
}

impl std::fmt::Display for Within {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Everywhere => f.write_str("this server"),
            Self::Runtime(id) => write!(f, "tab {id}"),
            Self::Session { name, .. } => write!(f, "session '{name}'"),
        }
    }
}

/// Split `--session VALUE` (or `-s VALUE`) off a command's arguments.
pub fn split_session(arguments: &[String]) -> Result<(Option<String>, Vec<String>), String> {
    split_option(arguments, &["--session", "-s"])
        .map_err(|error| format!("{error} (a session name or id)"))
}

/// Split `--tab VALUE` (or `-t VALUE`) off a command's arguments.
pub fn split_tab(arguments: &[String]) -> Result<(Option<String>, Vec<String>), String> {
    split_option(arguments, &["--tab", "-t"]).map_err(|error| format!("{error} (a tab name or id)"))
}

/// Split an option (by its spellings, the long one first) and its value off a
/// command's arguments, so its value is never read as a positional argument.
/// The host separates inline `--session=VALUE` forms before a command runs.
pub fn split_option(
    arguments: &[String],
    spellings: &[&str],
) -> Result<(Option<String>, Vec<String>), String> {
    let name = spellings[0];
    let mut value = None;
    let mut rest = Vec::with_capacity(arguments.len());
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        if !spellings.contains(&argument.as_str()) {
            rest.push(argument.clone());
            continue;
        }
        let given = arguments
            .next()
            .ok_or_else(|| format!("{name} requires a value"))?;
        if value.replace(given.clone()).is_some() {
            return Err(format!("{name} was given more than once"));
        }
    }
    Ok((value, rest))
}

/// The tabs a command's `--session` limits it to.
pub async fn of_arguments(caller: &impl Host, arguments: &[String]) -> Result<Within, String> {
    match split_session(arguments)?.0 {
        Some(value) => whole_session(caller, &value).await,
        None => Ok(Within::Everywhere),
    }
}

/// The runtime of the tab a command's `--tab` names, if it was given.
pub async fn tab_of_arguments(
    caller: &impl Host,
    arguments: &[String],
) -> Result<Option<Uuid>, String> {
    match split_tab(arguments)?.0 {
        Some(value) => named(caller, &value).await.map(Some),
        None => Ok(None),
    }
}

/// The tabs of the session `value` names, by id or by name.
pub async fn whole_session(caller: &impl Host, value: &str) -> Result<Within, String> {
    let ContextSelector { id, name } =
        parse_selector(value).map_err(|_| "the session must not be empty".to_string())?;
    let sessions = whole_sessions_state_v1::client::list_sessions(&mut dispatch_client(caller))
        .await
        .map_err(|error| typed_service_error("whole-sessions-state-v1/list-sessions", error))?
        .map_err(|error| format!("listing sessions failed: {error:?}"))?;
    let named = |session: &&SessionSummary| {
        Some(session.id) == id || (name.is_some() && session.name == name)
    };
    let labelled = |session: &&SessionSummary| Some(&session.label) == name.as_ref();
    sessions
        .iter()
        .find(named)
        .or_else(|| sessions.iter().find(labelled))
        .cloned()
        .map(|session| Within::Session {
            name: value.to_string(),
            tabs: session.tab_ids,
            workspace: session.workspace_ids.first().copied(),
        })
        .ok_or_else(|| format!("there is no session '{value}'"))
}

/// The runtime of the tab `value` names, by its id or by name.
pub async fn named(caller: &impl Host, value: &str) -> Result<Uuid, String> {
    let ContextSelector { id, name } =
        parse_selector(value).map_err(|_| "the tab must not be empty".to_string())?;
    if let Some(id) = id
        && let Some(runtime) = of_tab(caller, id).await?
    {
        return Ok(runtime);
    }
    let selector = Selector {
        id,
        name,
        index: None,
    };
    resolve(caller, &selector).await
}

/// The one existing runtime `selector` names.
pub async fn resolve(caller: &impl Host, selector: &Selector) -> Result<Uuid, String> {
    let mut client = dispatch_client(caller);
    let sessions = sessions_state::client::list_sessions(&mut client)
        .await
        .map_err(|error| typed_service_error("sessions-state/list-sessions", error))?;
    if let Some(id) = selector.id {
        return sessions
            .iter()
            .any(|session| session.id == id)
            .then_some(id)
            .ok_or_else(|| format!("no tab has the id {id}"));
    }
    let name = selector
        .name
        .as_deref()
        .ok_or_else(|| "a tab must be given by name or id".to_string())?;
    let matches: Vec<_> = sessions
        .iter()
        .filter(|session| session.name.as_deref() == Some(name))
        .map(|session| session.id)
        .collect();
    match matches[..] {
        [] => Err(format!("no tab is named '{name}'")),
        [id] => Ok(id),
        _ => {
            let ids: Vec<_> = matches.iter().map(ToString::to_string).collect();
            Err(format!(
                "tab name '{name}' is ambiguous; use one of these ids: {}",
                ids.join(", ")
            ))
        }
    }
}

async fn bindings(
    caller: &impl Host,
) -> Result<Vec<contexts_bindings_v1::ContextSessionBinding>, String> {
    let mut client = dispatch_client(caller);
    contexts_bindings_v1::client::list_session_bindings(&mut client)
        .await
        .map_err(|error| typed_service_error("contexts-bindings-v1/list-session-bindings", error))
}

/// The runtime of `tab`.
pub async fn of_tab(caller: &impl Host, tab: Uuid) -> Result<Option<Uuid>, String> {
    let bindings = bindings(caller).await?;
    Ok(bindings
        .iter()
        .find(|binding| binding.context_id == tab)
        .map(|binding| binding.session_id))
}

/// Every runtime of a tab.
pub async fn with_tabs(caller: &impl Host) -> Result<BTreeSet<Uuid>, String> {
    let bindings = bindings(caller).await?;
    Ok(bindings.iter().map(|bound| bound.session_id).collect())
}

/// Those of `contexts` that are `within`, in their order.
pub async fn retain(
    caller: &impl Host,
    mut contexts: Vec<ContextSummary>,
    within: &Within,
) -> Result<Vec<ContextSummary>, String> {
    match within {
        Within::Everywhere => {}
        Within::Runtime(runtime) => {
            let bound: BTreeSet<_> = bindings(caller)
                .await?
                .into_iter()
                .filter(|binding| binding.session_id == *runtime)
                .map(|binding| binding.context_id)
                .collect();
            contexts.retain(|context| bound.contains(&context.id));
        }
        Within::Session { tabs, .. } => contexts.retain(|context| tabs.contains(&context.id)),
    }
    Ok(contexts)
}

/// The tabs `within`.
pub async fn tabs(caller: &impl Host, within: &Within) -> Result<Vec<ContextSummary>, String> {
    retain(caller, list_contexts(caller).await?, within).await
}

/// The tab of `runtime`. It runs one today, so it is that one; were there
/// several, guessing one could close the wrong one.
pub async fn active_tab(caller: &impl Host, runtime: Uuid) -> Result<ContextSummary, String> {
    let mut tabs = tabs(caller, &Within::Runtime(runtime)).await?;
    match tabs.len() {
        0 => Err(format!("there is no tab {runtime}")),
        1 => Ok(tabs.remove(0)),
        _ => Err(format!("{runtime} has several tabs; name one of them")),
    }
}

/// The tab a command's TARGET (a name, an id or `active`) means.
///
/// Only a tab `within` can match. Everywhere, `active` is the tab the subject
/// has selected; one that selected none (a caller that is a command run from a
/// shell) has no active tab, and gets an error rather than some other client's
/// tab. In a whole session it is the one used last.
pub async fn target(
    caller: &impl Host,
    subject: Subject,
    within: &Within,
    target: &str,
) -> Result<ContextSelector, String> {
    if target == ACTIVE {
        if let (Within::Everywhere, Subject::Client(client)) = (within, subject) {
            let tab = subject.current_tab(caller).await?;
            return tab
                .map(|tab| context_selector_by_id(tab.id))
                .ok_or_else(|| format!("client {client} has no tab selected"));
        }
        let runtime = match within {
            Within::Session { .. } => {
                return within
                    .latest()
                    .map(context_selector_by_id)
                    .ok_or_else(|| format!("{within} has no tab"));
            }
            Within::Runtime(runtime) => *runtime,
            Within::Everywhere => resolve_session_id(caller, None)
                .await
                .map_err(|error| format!("no active tab: {error}; name a tab or a session"))?,
        };
        let tab = active_tab(caller, runtime).await?;
        return Ok(context_selector_by_id(tab.id));
    }
    let selector = parse_selector(target)?;
    if within.is_everywhere() {
        return Ok(selector);
    }
    let mut matches = tabs(caller, within).await?;
    matches.retain(|tab| selector_matches_context(&selector, tab));
    match &matches[..] {
        [] => Err(format!("{within} has no tab '{target}'")),
        [tab] => Ok(context_selector_by_id(tab.id)),
        _ => Err(format!(
            "tab name '{target}' is ambiguous in {within}; use an id"
        )),
    }
}

/// `session` (a runtime) as the selector pane operations take.
pub fn selector(session: Option<Uuid>) -> Option<Selector> {
    session.map(selector_by_id)
}

#[cfg(test)]
mod tests {
    use super::split_session;

    fn split(arguments: &[&str]) -> Result<(Option<String>, Vec<String>), String> {
        let arguments: Vec<_> = arguments.iter().map(ToString::to_string).collect();
        split_session(&arguments)
    }

    #[test]
    fn the_session_is_never_a_positional_argument() {
        for arguments in [
            ["beta", "--session", "dev", "--force-local"],
            ["--session", "dev", "beta", "--force-local"],
            ["-s", "dev", "beta", "--force-local"],
        ] {
            assert_eq!(
                split(&arguments),
                Ok((
                    Some("dev".into()),
                    vec!["beta".into(), "--force-local".into()]
                ))
            );
        }
    }

    #[test]
    fn a_session_option_without_one_value_is_refused() {
        split(&["--session"]).unwrap_err();
        split(&["--session", "dev", "-s", "other"]).unwrap_err();
    }
}
