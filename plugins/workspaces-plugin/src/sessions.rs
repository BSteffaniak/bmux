//! Sessions: everything open together. Each workspace belongs to one, and a
//! session lasts as long as it has a workspace.
use super::{
    Host, WorkspaceCommandError, WorkspaceEvent, WorkspaceEvents, WorkspaceQueryError,
    WorkspaceRecord, WorkspaceSelector, client_id, context_workspace_id, default_workspace,
    effective_workspace, free_name, list_contexts, lock_poisoned, membership,
    persist_new_workspace, resolve_client_id, save_catalog, select_workspace_target_with_contexts,
    selected_tab, switch_workspace_for_client, validate_name,
};
use bmux_contexts_plugin_api::{contexts_commands, contexts_state};
use bmux_workspaces_plugin_api::whole_sessions_commands_v1::SessionAck;
use bmux_workspaces_plugin_api::whole_sessions_list_v1::{SessionEntry, SessionListSnapshot};
use bmux_workspaces_plugin_api::whole_sessions_state_v1::{SessionSelector, SessionSummary};
use serde::{Deserialize, Serialize};
use switchy_uuid::Uuid;

/// How often closing a session looks again for tabs opened in it meanwhile.
const CLOSE_PASSES: usize = 8;

/// The session a workspace belongs to. Each of its workspaces says so, name
/// included: a session is nothing but those.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Session {
    /// Nil for the main one, which workspaces of before there were several
    /// belong to.
    pub id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl Session {
    /// The main one without a name is what a stored workspace that says
    /// nothing belongs to.
    pub fn is_unsaid(&self) -> bool {
        *self == Self::default()
    }
}

/// Each session and its workspaces, in the order of their first ones.
fn grouped(records: &[WorkspaceRecord]) -> Vec<SessionEntry> {
    let mut sessions: Vec<SessionEntry> = Vec::new();
    for record in records {
        match sessions
            .iter_mut()
            .find(|entry| entry.id == record.session.id)
        {
            Some(entry) => entry.workspace_ids.push(record.id),
            None => sessions.push(SessionEntry {
                id: record.session.id,
                name: record.session.name.clone(),
                workspace_ids: vec![record.id],
            }),
        }
    }
    sessions
}

pub fn snapshot(records: &[WorkspaceRecord], revision: u64) -> SessionListSnapshot {
    SessionListSnapshot {
        sessions: grouped(records),
        revision,
    }
}

/// The session of the workspace `id`, or the main one.
pub fn of(records: &[WorkspaceRecord], id: Uuid) -> Session {
    records
        .iter()
        .find(|record| record.id == id)
        .map_or_else(Session::default, |record| record.session.clone())
}

fn resolve(
    records: &[WorkspaceRecord],
    selector: &SessionSelector,
) -> Result<SessionEntry, WorkspaceCommandError> {
    let sessions = grouped(records);
    let by_id = |entry: &&SessionEntry| Some(entry.id) == selector.id;
    let by_name = |entry: &&SessionEntry| {
        selector.name.is_some() && entry.name.as_deref() == selector.name.as_deref()
    };
    sessions
        .iter()
        .find(by_id)
        .or_else(|| sessions.iter().find(by_name))
        .cloned()
        .ok_or(WorkspaceCommandError::NotFound)
}

const fn failed(reason: String) -> WorkspaceCommandError {
    WorkspaceCommandError::Failed { reason }
}

fn records_of(events: &WorkspaceEvents) -> Result<Vec<WorkspaceRecord>, WorkspaceCommandError> {
    let state = events.state().map_err(failed)?;
    let guard = state.read().map_err(|_| lock_poisoned())?;
    Ok(guard.records.clone())
}

pub async fn list(
    events: &WorkspaceEvents,
    host: &impl Host,
) -> Result<Vec<SessionSummary>, WorkspaceQueryError> {
    let invalid = |reason| WorkspaceQueryError::InvalidSelector { reason };
    let contexts = list_contexts(host).await.map_err(invalid)?;
    let client = resolve_client_id(host).await;
    let selection = match client {
        Some(id) => selected_tab(host, id).await.map_err(invalid)?,
        None => None,
    };
    let (records, history) = {
        let state = events.state().map_err(invalid)?;
        let guard = state
            .read()
            .map_err(|_| invalid("workspace state lock poisoned".into()))?;
        let history = client.map(|id| guard.active_id(id));
        (guard.records.clone(), history)
    };
    // One whose tab closed is still where it was.
    let active = history.map(|history| {
        effective_workspace(selection, &contexts, &records, history).unwrap_or(history)
    });
    let tabs_of = |entry: &SessionEntry| {
        let inside = |context: &&contexts_state::ContextSummary| {
            entry.workspace_ids.contains(&membership(&records, context))
        };
        contexts
            .iter()
            .filter(inside)
            .map(|context| context.id)
            .collect()
    };
    Ok(grouped(&records)
        .into_iter()
        .map(|entry| SessionSummary {
            tab_ids: tabs_of(&entry),
            active: active.is_some_and(|id| entry.workspace_ids.contains(&id)),
            id: entry.id,
            name: entry.name,
            workspace_ids: entry.workspace_ids,
        })
        .collect())
}

/// No two sessions have one name: it is how people say which they mean.
fn free_session_name(
    records: &[WorkspaceRecord],
    name: &str,
    own: Option<Uuid>,
) -> Result<String, WorkspaceCommandError> {
    let name = validate_name(name)?;
    let taken = |record: &WorkspaceRecord| {
        Some(record.session.id) != own && record.session.name.as_ref() == Some(&name)
    };
    if records.iter().any(taken) {
        return Err(WorkspaceCommandError::InvalidName {
            reason: format!("there is a session named '{name}'"),
        });
    }
    Ok(name)
}

pub async fn create(
    events: &WorkspaceEvents,
    host: &impl Host,
    name: Option<String>,
) -> Result<SessionAck, WorkspaceCommandError> {
    let client = client_id(resolve_client_id(host).await)?;
    let state = events.state().map_err(failed)?;
    let record = {
        let _writes = events.writes.lock().await;
        let records = records_of(events)?;
        let name = name
            .map(|name| free_session_name(&records, &name, None))
            .transpose()?;
        // Its first workspace is called as it is, where that name is free.
        let free = name
            .as_ref()
            .filter(|name| records.iter().all(|record| record.name != **name));
        let record = WorkspaceRecord {
            id: Uuid::new_v4(),
            name: free.cloned().unwrap_or_else(|| free_name(&records)),
            session: Session {
                id: Uuid::new_v4(),
                name,
            },
        };
        persist_new_workspace(host, &state, record.clone()).await?;
        events.catalog_changed();
        record
    };
    events.emit(WorkspaceEvent::Created {
        workspace_id: record.id,
        name: record.name,
    });
    let to = WorkspaceSelector {
        id: Some(record.id),
        name: None,
    };
    let ack = switch_workspace_for_client(events, host, &to, client).await?;
    Ok(SessionAck {
        id: record.session.id,
        workspace_id: Some(ack.id),
        selected_context_id: ack.selected_context_id,
    })
}

pub async fn switch(
    events: &WorkspaceEvents,
    host: &impl Host,
    selector: &SessionSelector,
) -> Result<SessionAck, WorkspaceCommandError> {
    let client = client_id(resolve_client_id(host).await)?;
    let records = records_of(events)?;
    let entry = resolve(&records, selector)?;
    enter(events, host, client, &records, &entry).await
}

/// Take `client` to the tab used last in a session.
async fn enter(
    events: &WorkspaceEvents,
    host: &impl Host,
    client: Uuid,
    records: &[WorkspaceRecord],
    entry: &SessionEntry,
) -> Result<SessionAck, WorkspaceCommandError> {
    let contexts = list_contexts(host).await.map_err(failed)?;
    let latest = contexts.iter().find_map(|context| {
        let workspace = membership(records, context);
        entry
            .workspace_ids
            .contains(&workspace)
            .then_some((workspace, context.id))
    });
    let (workspace, tab) = match latest {
        Some((workspace, tab)) => (workspace, Some(tab)),
        None => (entry.workspace_ids[0], None),
    };
    let to = WorkspaceSelector {
        id: Some(workspace),
        name: None,
    };
    let ack =
        select_workspace_target_with_contexts(events, host, &to, client, tab, contexts).await?;
    Ok(SessionAck {
        id: entry.id,
        workspace_id: Some(ack.id),
        selected_context_id: ack.selected_context_id,
    })
}

pub async fn rename(
    events: &WorkspaceEvents,
    host: &impl Host,
    selector: &SessionSelector,
    name: &str,
) -> Result<SessionAck, WorkspaceCommandError> {
    let state = events.state().map_err(failed)?;
    let id = {
        let _writes = events.writes.lock().await;
        let mut records = records_of(events)?;
        let id = resolve(&records, selector)?.id;
        let name = free_session_name(&records, name, Some(id))?;
        for record in records.iter_mut().filter(|record| record.session.id == id) {
            record.session.name = Some(name.clone());
        }
        save_catalog(host, &records).await?;
        state.write().map_err(|_| lock_poisoned())?.records = records;
        id
    };
    events.catalog_changed();
    Ok(SessionAck {
        id,
        workspace_id: None,
        selected_context_id: None,
    })
}

async fn close_tab(host: &impl Host, id: Uuid) -> Result<(), WorkspaceCommandError> {
    use contexts_commands::CloseContextError;
    let selector = contexts_state::ContextSelector {
        id: Some(id),
        name: None,
    };
    let closed = contexts_commands::v1::Client::remote(host.clone())
        .close_context(selector, true)
        .await
        .map_err(|error| failed(format!("closing a tab: {error}")))?;
    match closed {
        // Closed meanwhile is closed.
        Ok(_) | Err(CloseContextError::NotFound) => Ok(()),
        Err(error) => Err(failed(format!("closing a tab: {error:?}"))),
    }
}

/// Close a session: whoever asks goes to another one first if it is theirs,
/// then its tabs close, then its workspaces go in one write. Until that write
/// it is a session that can be closed again.
pub async fn close(
    events: &WorkspaceEvents,
    host: &impl Host,
    selector: &SessionSelector,
) -> Result<SessionAck, WorkspaceCommandError> {
    let records = records_of(events)?;
    let entry = resolve(&records, selector)?;
    let sessions = grouped(&records);
    let other = sessions.iter().find(|other| other.id != entry.id);
    let here = list(events, host).await.unwrap_or_default();
    let inside = here
        .iter()
        .any(|session| session.active && session.id == entry.id);
    let mut ack = SessionAck {
        id: entry.id,
        workspace_id: None,
        selected_context_id: None,
    };
    if inside
        && let Some(other) = other
        && let Some(client) = resolve_client_id(host).await
    {
        let went = enter(events, host, client, &records, other).await?;
        ack.workspace_id = went.workspace_id;
        ack.selected_context_id = went.selected_context_id;
    }
    let gone = remove(events, host, entry.id).await?;
    events.catalog_changed();
    for workspace_id in gone {
        events.emit(WorkspaceEvent::Removed { workspace_id });
    }
    Ok(ack)
}

/// Close the tabs of the session `id` and drop its workspaces, which it returns.
async fn remove(
    events: &WorkspaceEvents,
    host: &impl Host,
    id: Uuid,
) -> Result<Vec<Uuid>, WorkspaceCommandError> {
    let state = events.state().map_err(failed)?;
    // Nothing joins it while it closes: that takes this lock, too.
    let _writes = events.writes.lock().await;
    let records = records_of(events)?;
    let (gone, mut left): (Vec<_>, Vec<_>) = records
        .iter()
        .cloned()
        .partition(|record| record.session.id == id);
    let gone: Vec<Uuid> = gone.into_iter().map(|record| record.id).collect();
    for pass in 0.. {
        let contexts = list_contexts(host).await.map_err(failed)?;
        let tabs: Vec<Uuid> = contexts
            .iter()
            .filter(|context| gone.contains(&membership(&records, context)))
            .map(|context| context.id)
            .collect();
        if tabs.is_empty() {
            break;
        }
        if pass == CLOSE_PASSES {
            return Err(failed(
                "tabs keep opening in the session while it closes; try again".into(),
            ));
        }
        for tab in tabs {
            close_tab(host, tab).await?;
        }
    }
    if left.is_empty() {
        left.push(default_workspace());
    }
    save_catalog(host, &left).await?;
    let fallback = super::home_workspace(&left);
    {
        let mut state = state.write().map_err(|_| lock_poisoned())?;
        for id in &gone {
            state.remove(*id, fallback, left.clone());
        }
    }
    events.persistence.mark_dirty();
    // The default workspace of the last session is there again.
    Ok(gone
        .into_iter()
        .filter(|id| left.iter().all(|record| record.id != *id))
        .collect())
}

/// Whether `workspace` holds no tab.
pub fn is_empty(contexts: &[contexts_state::ContextSummary], workspace: Uuid) -> bool {
    contexts
        .iter()
        .all(|context| context_workspace_id(context) != workspace)
}
