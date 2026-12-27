//! What `--session` means to a tab command: which session it names, and
//! which tabs run in it.
//!
//! A command that takes a session either acts within exactly that session or
//! fails before it changes anything. An unknown name or id, or a name several
//! sessions share, is never treated as "no session given": without a session
//! some commands act on every tab.

use super::{
    Host, Selector, Subject, context_selector_by_id, dispatch_client, list_contexts,
    parse_selector, resolve_session_id, selector_by_id, selector_matches_context,
    typed_service_error,
};
use bmux_contexts_plugin_api::contexts_bindings_v1;
use bmux_contexts_plugin_api::contexts_state::{ContextSelector, ContextSummary};
use bmux_sessions_plugin_api::sessions_state;
use std::collections::BTreeSet;
use switchy_uuid::Uuid;

/// The target word for the active tab of the session a command acts in.
const ACTIVE: &str = "active";

/// Split `--session VALUE` (or `-s VALUE`) off a command's arguments.
pub fn split_argument(arguments: &[String]) -> Result<(Option<String>, Vec<String>), String> {
    split_option(arguments, &["--session", "-s"])
        .map_err(|error| format!("{error} (a session name or id)"))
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

/// The session a command's `--session` names, if it was given.
pub async fn of_arguments(
    caller: &impl Host,
    arguments: &[String],
) -> Result<Option<Uuid>, String> {
    match split_argument(arguments)?.0 {
        Some(value) => named(caller, &value).await.map(Some),
        None => Ok(None),
    }
}

/// The session `value` names, by id or by name.
pub async fn named(caller: &impl Host, value: &str) -> Result<Uuid, String> {
    let ContextSelector { id, name } =
        parse_selector(value).map_err(|_| "the session must not be empty".to_string())?;
    let selector = Selector {
        id,
        name,
        index: None,
    };
    resolve(caller, &selector).await
}

/// The one existing session `selector` names.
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
            .ok_or_else(|| format!("no session has the id {id}"));
    }
    let name = selector
        .name
        .as_deref()
        .ok_or_else(|| "a session must be given by name or id".to_string())?;
    let matches: Vec<_> = sessions
        .iter()
        .filter(|session| session.name.as_deref() == Some(name))
        .map(|session| session.id)
        .collect();
    match matches[..] {
        [] => Err(format!("no session is named '{name}'")),
        [id] => Ok(id),
        _ => {
            let ids: Vec<_> = matches.iter().map(ToString::to_string).collect();
            Err(format!(
                "session name '{name}' is ambiguous; use one of these ids: {}",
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

/// The session `tab` runs in.
pub async fn of_tab(caller: &impl Host, tab: Uuid) -> Result<Option<Uuid>, String> {
    let bindings = bindings(caller).await?;
    Ok(bindings
        .iter()
        .find(|binding| binding.context_id == tab)
        .map(|binding| binding.session_id))
}

/// Every session a tab runs in.
pub async fn with_tabs(caller: &impl Host) -> Result<BTreeSet<Uuid>, String> {
    let bindings = bindings(caller).await?;
    Ok(bindings.iter().map(|bound| bound.session_id).collect())
}

/// Those of `contexts` that run in `session`, in their order.
pub async fn retain(
    caller: &impl Host,
    mut contexts: Vec<ContextSummary>,
    session: Uuid,
) -> Result<Vec<ContextSummary>, String> {
    let bound: BTreeSet<_> = bindings(caller)
        .await?
        .into_iter()
        .filter(|binding| binding.session_id == session)
        .map(|binding| binding.context_id)
        .collect();
    contexts.retain(|context| bound.contains(&context.id));
    Ok(contexts)
}

/// The tabs of `session`, or every tab when there is none.
pub async fn tabs(
    caller: &impl Host,
    session: Option<Uuid>,
) -> Result<Vec<ContextSummary>, String> {
    let contexts = list_contexts(caller).await?;
    match session {
        Some(session) => retain(caller, contexts, session).await,
        None => Ok(contexts),
    }
}

/// The active tab of `session`. A session runs one tab today, so it is that
/// tab; were there several, guessing one could close the wrong one.
pub async fn active_tab(caller: &impl Host, session: Uuid) -> Result<ContextSummary, String> {
    let mut tabs = tabs(caller, Some(session)).await?;
    match tabs.len() {
        0 => Err(format!("session {session} has no tab")),
        1 => Ok(tabs.remove(0)),
        _ => Err(format!(
            "session {session} has several tabs; name one of them"
        )),
    }
}

/// The tab a command's TARGET (a name, an id or `active`) means.
///
/// With a session only its tabs can match. Without one, `active` is the tab
/// the subject has selected; one that selected none (a caller that is a
/// command run from a shell) has no active tab, and gets an error rather than
/// some other client's tab.
pub async fn target(
    caller: &impl Host,
    subject: Subject,
    session: Option<Uuid>,
    target: &str,
) -> Result<ContextSelector, String> {
    if target == ACTIVE {
        if let (None, Subject::Client(client)) = (session, subject) {
            let tab = subject.current_tab(caller).await?;
            return tab
                .map(|tab| context_selector_by_id(tab.id))
                .ok_or_else(|| format!("client {client} has no tab selected"));
        }
        let session = match session {
            Some(session) => session,
            None => resolve_session_id(caller, None)
                .await
                .map_err(|error| format!("no active tab: {error}; pass --session SESSION"))?,
        };
        let tab = active_tab(caller, session).await?;
        return Ok(context_selector_by_id(tab.id));
    }
    let selector = parse_selector(target)?;
    let Some(session) = session else {
        return Ok(selector);
    };
    let mut matches = tabs(caller, Some(session)).await?;
    matches.retain(|tab| selector_matches_context(&selector, tab));
    match &matches[..] {
        [] => Err(format!("session {session} has no tab '{target}'")),
        [tab] => Ok(context_selector_by_id(tab.id)),
        _ => Err(format!(
            "tab name '{target}' is ambiguous in session {session}; use an id"
        )),
    }
}

/// `session` as the selector pane operations take.
pub fn selector(session: Option<Uuid>) -> Option<Selector> {
    session.map(selector_by_id)
}

#[cfg(test)]
mod tests {
    use super::split_argument;

    fn split(arguments: &[&str]) -> Result<(Option<String>, Vec<String>), String> {
        let arguments: Vec<_> = arguments.iter().map(ToString::to_string).collect();
        split_argument(&arguments)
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
        // `--source-session` is another option.
        assert_eq!(
            split(&["--source-session", "dev"]),
            Ok((None, vec!["--source-session".into(), "dev".into()]))
        );
    }

    #[test]
    fn a_session_option_without_one_value_is_refused() {
        split(&["--session"]).unwrap_err();
        split(&["--session", "dev", "-s", "other"]).unwrap_err();
    }
}
