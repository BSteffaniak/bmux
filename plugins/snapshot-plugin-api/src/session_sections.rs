//! What the saved sections say about sessions: which they agree on, and how
//! to take one out of all of them.
//!
//! A session is saved in parts by the plugins that own them: its record
//! (sessions), its panes (pane runtime), the contexts bound to it (contexts)
//! and the clients that selected it (clients). The parts are captured one
//! after the other, so a session that ends or starts meanwhile can be in one
//! section and not in another.

use std::collections::{BTreeMap, BTreeSet};

use bmux_client_state::FollowStateSnapshot;
use bmux_context_state::ContextStateSnapshot;
use bmux_session_models::SessionId;
use bmux_session_state::SessionManagerSnapshot;
use serde::Deserialize;
use switchy_uuid::Uuid;

use crate::envelope::SectionV1;

/// Section id for the sessions plugin's snapshot payload. Must match
/// `plugins/sessions-plugin`'s `SESSIONS_STATEFUL_ID`.
pub const SESSIONS_SECTION_ID: &str = "bmux.sessions/session-manager";
/// Section id for the contexts plugin's snapshot payload.
pub const CONTEXTS_SECTION_ID: &str = "bmux.contexts/context-state";
/// Section id for the clients plugin's snapshot payload.
pub const CLIENTS_SECTION_ID: &str = "bmux.clients/follow-state";
/// Section id for the pane-runtime plugin's snapshot payload. Matches
/// `plugins/pane-runtime-plugin/src/snapshot.rs`.
pub const PANE_RUNTIME_SECTION_ID: &str = "bmux.pane_runtime/pane-runtime";

/// Where the sections disagree about which sessions there are.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Torn {
    /// Sessions with a record and no panes, or panes and no record.
    pub unpaired: BTreeSet<Uuid>,
    /// Sessions a context is bound to that have neither.
    pub unknown: BTreeSet<Uuid>,
}

impl Torn {
    /// Compare the sections. One that is missing or does not decode is not
    /// compared.
    #[must_use]
    pub fn between(sections: &[SectionV1]) -> Self {
        let Some(recorded) = saved_sessions(sections) else {
            return Self::default();
        };
        let recorded: BTreeSet<Uuid> = recorded.into_iter().map(|(id, _)| id).collect();
        let panes = decode_section::<serde_json::Value>(sections, PANE_RUNTIME_SECTION_ID)
            .ok()
            .flatten()
            .and_then(|value| {
                value
                    .get("sessions")?
                    .as_array()?
                    .iter()
                    .map(entry_session)
                    .collect::<Option<BTreeSet<_>>>()
            });
        let unpaired: BTreeSet<Uuid> =
            panes.map_or_default(|panes| recorded.symmetric_difference(&panes).copied().collect());
        let unknown = decode_section::<ContextStateSnapshot>(sections, CONTEXTS_SECTION_ID)
            .ok()
            .flatten()
            .map_or_default(|contexts| {
                contexts
                    .session_by_context
                    .values()
                    .map(|session| session.0)
                    .filter(|id| !recorded.contains(id) && !unpaired.contains(id))
                    .collect()
            });
        Self { unpaired, unknown }
    }

    /// Whether the sections agree.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.unpaired.is_empty() && self.unknown.is_empty()
    }
}

/// The recorded sessions with their names, when there is a readable sessions
/// section.
#[must_use]
pub fn saved_sessions(sections: &[SectionV1]) -> Option<Vec<(Uuid, Option<String>)>> {
    let sessions =
        decode_section::<SessionManagerSnapshot>(sections, SESSIONS_SECTION_ID).ok()??;
    Some(
        sessions
            .0
            .into_iter()
            .map(|session| (session.id.0, session.name))
            .collect(),
    )
}

/// Take `removed` out of every section: their records, panes, contexts, and
/// the clients' selections of them. Returns the contexts that went.
///
/// # Errors
///
/// * If one of those sections does not decode
pub fn remove_sessions(
    sections: &mut [SectionV1],
    removed: &BTreeSet<Uuid>,
) -> bmux_error::Result<Vec<Uuid>> {
    if let Some(mut sessions) =
        decode_section::<SessionManagerSnapshot>(sections, SESSIONS_SECTION_ID)?
    {
        sessions
            .0
            .retain(|session| !removed.contains(&session.id.0));
        let version = section_version(sections, SESSIONS_SECTION_ID).unwrap_or(1);
        replace_section(sections, SESSIONS_SECTION_ID, &sessions, version)?;
    }
    prune_pane_runtime_for_removed_sessions(sections, removed)?;
    let removed_contexts = prune_contexts_for_removed_sessions(sections, removed)?;
    prune_follow_state_for_removed(sections, removed, &removed_contexts)?;
    Ok(removed_contexts)
}

/// The session a pane-runtime entry is about.
fn entry_session(entry: &serde_json::Value) -> Option<Uuid> {
    Uuid::parse_str(entry.get("session_id")?.as_str()?).ok()
}

/// The section `id`, decoded; `None` when it is not there.
///
/// # Errors
///
/// * If it is there and does not decode as `T`
pub fn decode_section<T: for<'de> Deserialize<'de>>(
    sections: &[SectionV1],
    id: &str,
) -> bmux_error::Result<Option<T>> {
    let Some(section) = sections.iter().find(|s| s.id == id) else {
        return Ok(None);
    };
    let decoded: T = serde_json::from_slice(&section.bytes)
        .map_err(|e| bmux_error::err!("decoding section '{id}': {e}"))?;
    Ok(Some(decoded))
}

fn section_version(sections: &[SectionV1], id: &str) -> Option<u32> {
    sections.iter().find(|s| s.id == id).map(|s| s.version)
}

fn replace_section<T: serde::Serialize>(
    sections: &mut [SectionV1],
    id: &str,
    payload: &T,
    version: u32,
) -> bmux_error::Result<()> {
    let bytes = serde_json::to_vec(payload)
        .map_err(|e| bmux_error::err!("encoding section '{id}': {e}"))?;
    if let Some(section) = sections.iter_mut().find(|s| s.id == id) {
        section.bytes = bytes;
        section.version = version;
    }
    Ok(())
}

fn prune_pane_runtime_for_removed_sessions(
    sections: &mut [SectionV1],
    removed_sessions: &BTreeSet<Uuid>,
) -> bmux_error::Result<()> {
    let Some(section) = sections
        .iter_mut()
        .find(|s| s.id == PANE_RUNTIME_SECTION_ID)
    else {
        return Ok(());
    };
    let mut value: serde_json::Value = serde_json::from_slice(&section.bytes)
        .map_err(|e| bmux_error::err!("decoding pane-runtime section: {e}"))?;
    if let Some(entries) = value.get_mut("sessions").and_then(|v| v.as_array_mut()) {
        // Keep anything we can't parse.
        entries
            .retain(|entry| entry_session(entry).is_none_or(|id| !removed_sessions.contains(&id)));
    }
    section.bytes = serde_json::to_vec(&value)
        .map_err(|e| bmux_error::err!("re-encoding pane-runtime section: {e}"))?;
    Ok(())
}

// ── Contexts section mutation ───────────────────────────────────────

fn prune_contexts_for_removed_sessions(
    sections: &mut [SectionV1],
    removed_sessions: &BTreeSet<Uuid>,
) -> bmux_error::Result<Vec<Uuid>> {
    let Some(mut contexts) = decode_section::<ContextStateSnapshot>(sections, CONTEXTS_SECTION_ID)?
    else {
        return Ok(Vec::new());
    };

    let removed_contexts: Vec<Uuid> = contexts
        .session_by_context
        .iter()
        .filter_map(|(context_id, session_id)| {
            removed_sessions
                .contains(&session_id.0)
                .then_some(*context_id)
        })
        .collect();
    let removed_context_set: BTreeSet<Uuid> = removed_contexts.iter().copied().collect();

    contexts
        .session_by_context
        .retain(|context_id, _| !removed_context_set.contains(context_id));
    contexts
        .contexts
        .retain(|context_id, _| !removed_context_set.contains(context_id));
    contexts
        .mru_contexts
        .retain(|context_id| !removed_context_set.contains(context_id));

    let mut new_selected: BTreeMap<_, _> = BTreeMap::new();
    for (client_id, context_id) in &contexts.selected_by_client {
        if !removed_context_set.contains(context_id) {
            new_selected.insert(*client_id, *context_id);
        }
    }
    contexts.selected_by_client = new_selected;

    let contexts_version = section_version(sections, CONTEXTS_SECTION_ID).unwrap_or(1);
    replace_section(sections, CONTEXTS_SECTION_ID, &contexts, contexts_version)?;

    Ok(removed_contexts)
}

// ── Follow-state section mutation ───────────────────────────────────

fn prune_follow_state_for_removed(
    sections: &mut [SectionV1],
    removed_sessions: &BTreeSet<Uuid>,
    removed_contexts: &[Uuid],
) -> bmux_error::Result<()> {
    let Some(mut follow) = decode_section::<FollowStateSnapshot>(sections, CLIENTS_SECTION_ID)?
    else {
        return Ok(());
    };

    let removed_context_set: BTreeSet<Uuid> = removed_contexts.iter().copied().collect();

    for selected_session in follow.selected_sessions.values_mut() {
        if let Some(SessionId(session_id)) = *selected_session
            && removed_sessions.contains(&session_id)
        {
            *selected_session = None;
        }
    }
    for selected_context in follow.selected_contexts.values_mut() {
        if let Some(context_id) = *selected_context
            && removed_context_set.contains(&context_id)
        {
            *selected_context = None;
        }
    }

    let follow_version = section_version(sections, CLIENTS_SECTION_ID).unwrap_or(1);
    replace_section(sections, CLIENTS_SECTION_ID, &follow, follow_version)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_context_state::RuntimeContext;
    use bmux_session_models::Session;

    fn sections(recorded: &[u128], panes: &[u128], bound: &[u128]) -> Vec<SectionV1> {
        let id = Uuid::from_u128;
        let contexts = ContextStateSnapshot {
            contexts: bound
                .iter()
                .map(|n| {
                    let context = RuntimeContext {
                        id: id(n + 100),
                        name: None,
                        attributes: BTreeMap::new(),
                        creation_order: None,
                    };
                    (context.id, context)
                })
                .collect(),
            session_by_context: bound
                .iter()
                .map(|n| (id(n + 100), SessionId(id(*n))))
                .collect(),
            ..ContextStateSnapshot::default()
        };
        let sessions = SessionManagerSnapshot(
            recorded
                .iter()
                .map(|n| Session::with_id(SessionId(id(*n)), Some(format!("s{n}"))))
                .collect(),
        );
        let panes = serde_json::json!({
            "sessions": panes
                .iter()
                .map(|n| serde_json::json!({ "session_id": id(*n), "panes": [] }))
                .collect::<Vec<_>>()
        });
        [
            (CONTEXTS_SECTION_ID, serde_json::to_vec(&contexts)),
            (PANE_RUNTIME_SECTION_ID, serde_json::to_vec(&panes)),
            (SESSIONS_SECTION_ID, serde_json::to_vec(&sessions)),
        ]
        .into_iter()
        .map(|(id, bytes)| SectionV1 {
            id: id.into(),
            version: 1,
            bytes: bytes.unwrap(),
        })
        .collect()
    }

    fn ids(ids: &[u128]) -> BTreeSet<Uuid> {
        ids.iter().copied().map(Uuid::from_u128).collect()
    }

    #[test]
    fn sections_that_disagree_are_found_and_mended() {
        assert!(Torn::between(&sections(&[1, 2], &[1, 2], &[1])).is_empty());
        // 2 has no panes, 3 no record, and 4 only a context.
        let mut torn = sections(&[1, 2], &[1, 3], &[1, 2, 3, 4]);
        let found = Torn::between(&torn);
        assert_eq!(
            (&found.unpaired, &found.unknown),
            (&ids(&[2, 3]), &ids(&[4]))
        );
        let contexts = remove_sessions(&mut torn, &found.unpaired).unwrap();
        assert_eq!(
            contexts.into_iter().collect::<BTreeSet<_>>(),
            ids(&[102, 103])
        );
        assert!(Torn::between(&torn).unpaired.is_empty());
        assert_eq!(
            saved_sessions(&torn).unwrap(),
            [(Uuid::from_u128(1), Some("s1".to_owned()))]
        );
    }

    #[test]
    fn a_missing_or_unreadable_section_is_not_compared() {
        let mut sections = sections(&[1], &[2], &[]);
        sections[1].bytes = b"?".to_vec();
        assert!(Torn::between(&sections).is_empty());
        sections.remove(1);
        assert!(Torn::between(&sections).is_empty());
        sections.pop();
        assert!(Torn::between(&sections).is_empty());
    }
}
