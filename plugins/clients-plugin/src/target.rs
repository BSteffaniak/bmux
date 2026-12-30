//! Which attached client a person's shell command acts on (`clients-target-v1`).

use super::{ClientEvents, FollowState, client_principal};
use bmux_clients_plugin_api::clients_target_v1::Target;
use bmux_session_models::{ClientId, SessionId};
use switchy_uuid::Uuid;

pub const NO_ATTACHMENT: &str = "no attached terminal of yours to act on: attach first, \
     or name one with --client <id> (see `bmux list-clients`)";

/// Acting on another terminal than the one the person looks at would surprise them.
pub const SHOWN_BY_ANOTHER: &str = "this pane is shown by a client of another identity \
     (a paired device); detach there, or name one of yours with --client";

pub fn ambiguous(candidates: &[Uuid]) -> String {
    let ids: Vec<_> = candidates.iter().map(ToString::to_string).collect();
    format!(
        "several attached terminals of yours ({}): name one with --client <id> \
         (see `bmux list-clients`)",
        ids.join(", ")
    )
}

pub fn not_yours(client: Uuid) -> String {
    format!("client {client} is not an attached client of yours")
}

fn read<T>(events: &ClientEvents, view: impl FnOnce(&FollowState) -> T) -> Result<T, String> {
    let state = events
        .state
        .as_ref()
        .ok_or_else(|| "clients plugin state not registered".to_string())?;
    let state = state
        .read()
        .map_err(|_| "follow state lock poisoned".to_string())?;
    Ok(view(&state))
}

/// The attached clients of `caller`'s principal with the session each shows,
/// the caller among them when it is attached. Never another principal's: a
/// person may act on their own terminals, never on someone else's.
pub fn attachments(events: &ClientEvents, caller: Uuid) -> Result<Vec<(Uuid, SessionId)>, String> {
    Ok(by_owner(events, caller)?.0)
}

/// [`attachments`], and those of everyone else.
#[allow(clippy::type_complexity)] // Two lists of the same pairs.
fn by_owner(
    events: &ClientEvents,
    caller: Uuid,
) -> Result<(Vec<(Uuid, SessionId)>, Vec<(Uuid, SessionId)>), String> {
    let principal = client_principal(events, ClientId(caller))
        .ok_or_else(|| "the calling client has no principal".to_string())?;
    let attached: Vec<_> = read(events, |state| {
        let clients = state.connected_clients.iter();
        clients
            .filter_map(|client| Some((client.0, state.attached_stream_session(*client)?)))
            .collect()
    })?;
    Ok(attached
        .into_iter()
        .partition(|(client, _)| client_principal(events, ClientId(*client)) == Some(principal)))
}

/// Whether `client` has begun to select another target and not finished.
fn is_moving(events: &ClientEvents, client: Uuid) -> Result<bool, String> {
    read(events, |state| {
        let selection = state.selection(ClientId(client));
        selection.is_ok_and(|selection| selection.suspended)
    })
}

/// Those of `clients` whose terminals have focus.
fn with_focus(
    events: &ClientEvents,
    clients: &[(Uuid, SessionId)],
) -> Result<Vec<(Uuid, SessionId)>, String> {
    read(events, |state| {
        let focused = |client: Uuid| !state.unfocused_terminals.contains(&ClientId(client));
        clients
            .iter()
            .filter(|(client, _)| focused(*client))
            .copied()
            .collect()
    })
}

/// What to do when several terminals could be meant, and focus does not say
/// which.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Several {
    /// Refuse: the command would change or close something of the wrong one.
    Refuse,
    /// Take the one last used: a panel opened in the wrong one harms nothing.
    LastUsed,
}

/// The client a command acts on; see `clients-target-v1.resolve`.
pub fn resolve(
    events: &ClientEvents,
    caller: Option<Uuid>,
    requested: Option<Uuid>,
    shown: Option<SessionId>,
    several: Several,
) -> Result<Target, String> {
    let caller = caller.ok_or_else(|| "no current client identity".to_string())?;
    let (attached, foreign) = by_owner(events, caller)?;
    let shown_by = |client: Uuid| attached.iter().find(|(id, _)| *id == client).copied();
    let (client_id, session) = if let Some(requested) = requested {
        shown_by(requested).ok_or_else(|| not_yours(requested))?
    } else if let Some(itself) = shown_by(caller) {
        itself
    } else {
        let showing: Vec<_> = attached
            .iter()
            .filter(|(_, session)| Some(*session) == shown)
            .copied()
            .collect();
        if showing.is_empty() && foreign.iter().any(|(_, session)| Some(*session) == shown) {
            return Err(SHOWN_BY_ANOTHER.to_string());
        }
        let candidates = if showing.is_empty() {
            &attached
        } else {
            &showing
        };
        let focused = with_focus(events, candidates)?;
        match (&candidates[..], &focused[..]) {
            ([], _) => return Err(NO_ATTACHMENT.to_string()),
            ([only], _) | (_, [only]) => *only,
            _ => {
                let likely = if focused.is_empty() {
                    &candidates[..]
                } else {
                    &focused[..]
                };
                if several == Several::LastUsed
                    && let Some(last) = last_used(events, likely)?
                {
                    return target(events, last, attached);
                }
                let clients: Vec<_> = candidates.iter().map(|(client, _)| *client).collect();
                return Err(ambiguous(&clients));
            }
        }
    };
    target(events, (client_id, session), attached)
}

/// The one of `clients` the person turned to last.
fn last_used(
    events: &ClientEvents,
    clients: &[(Uuid, SessionId)],
) -> Result<Option<(Uuid, SessionId)>, String> {
    read(events, |state| {
        let turned_to = |client: Uuid| state.last_turned_to(ClientId(client));
        clients
            .iter()
            .filter(|(client, _)| turned_to(*client).is_some())
            .max_by_key(|(client, _)| turned_to(*client))
            .copied()
    })
}

/// `client`, which shows `session`, and the rest of `attached` beside it.
fn target(
    events: &ClientEvents,
    (client_id, session): (Uuid, SessionId),
    attached: Vec<(Uuid, SessionId)>,
) -> Result<Target, String> {
    Ok(Target {
        client_id,
        session_id: (!is_moving(events, client_id)?).then_some(session.0),
        others: attached
            .into_iter()
            .map(|(client, _)| client)
            .filter(|client| *client != client_id)
            .collect(),
    })
}
