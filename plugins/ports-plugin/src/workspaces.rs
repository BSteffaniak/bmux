//! Which workspace each session is in, so apps are named within their
//! workspace (see [`crate::registry`]).
//!
//! A workspace (the workspaces plugin) holds tabs; a tab is a context whose
//! session is in its `bmux.session_id` attribute (the contexts plugin). Each
//! workspace is named by a label made from its name, unique among the
//! workspaces (`-2` for a second `Work`). Without the workspaces or contexts
//! plugin there are no workspaces, and apps are named as one set.
use crate::declaration::requires::{contexts_state, workspaces_state};
use bmux_plugin_sdk::PluginHostServices;
use bmux_ports_model::{Label, names};
use std::collections::{BTreeMap, HashMap};
use switchy_uuid::Uuid;

/// The context attribute holding a tab's session.
const SESSION_ATTRIBUTE: &str = "bmux.session_id";

/// One workspace: its name and tabs.
pub struct Workspace {
    pub name: String,
    pub tabs: Vec<Uuid>,
}

/// Each session's workspace label, as the workspaces and contexts plugins
/// say now; `None` when either can't be asked (not installed, say).
pub async fn read(host: &PluginHostServices) -> Option<HashMap<Uuid, Label>> {
    let workspaces = workspaces_state::v1::Client::remote(host.clone())
        .list_workspaces()
        .await
        .ok()?;
    let contexts = contexts_state::v1::Client::remote(host.clone())
        .list_contexts()
        .await
        .ok()?;
    let sessions: HashMap<Uuid, Uuid> = contexts
        .iter()
        .filter_map(|context| {
            let session = context.attributes.get(SESSION_ATTRIBUTE)?.parse().ok()?;
            Some((context.id, session))
        })
        .collect();
    let workspaces: Vec<Workspace> = workspaces
        .into_iter()
        .map(|workspace| Workspace {
            name: workspace.name,
            tabs: workspace.tab_ids,
        })
        .collect();
    Some(session_labels(&workspaces, &sessions))
}

/// Each session's workspace label: the label of the workspace holding a tab
/// on it (the first such workspace, when several do).
pub fn session_labels(
    workspaces: &[Workspace],
    sessions: &HashMap<Uuid, Uuid>,
) -> HashMap<Uuid, Label> {
    let requests: Vec<(usize, Label)> = workspaces
        .iter()
        .enumerate()
        .map(|(at, workspace)| {
            let label = Label::derive(&workspace.name)
                .unwrap_or_else(|| Label::new("workspace").expect("`workspace` is a label"));
            (at, label)
        })
        .collect();
    let labels = names::assign(&requests, &BTreeMap::new());
    let mut by_session = HashMap::new();
    for (at, workspace) in workspaces.iter().enumerate() {
        for tab in &workspace.tabs {
            if let Some(session) = sessions.get(tab) {
                by_session
                    .entry(*session)
                    .or_insert_with(|| labels[&at].clone());
            }
        }
    }
    by_session
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    #[test]
    fn sessions_are_labelled_by_their_tabs_workspace() {
        let workspaces = [
            Workspace {
                name: "Work".into(),
                tabs: vec![id(10), id(11)],
            },
            Workspace {
                name: "Side Project".into(),
                tabs: vec![id(12)],
            },
            // Same name: a different label.
            Workspace {
                name: "work".into(),
                tabs: vec![id(13), id(99)],
            },
        ];
        let sessions = HashMap::from([
            (id(10), id(100)),
            (id(11), id(101)),
            (id(12), id(102)),
            (id(13), id(103)),
        ]);
        let labels = session_labels(&workspaces, &sessions);
        let label = |session: u128| labels.get(&id(session)).map(Label::as_str);
        assert_eq!(label(100), Some("work"));
        assert_eq!(label(101), Some("work"));
        assert_eq!(label(102), Some("side-project"));
        assert_eq!(label(103), Some("work-2"));
        // A tab with no session (99) labels nothing.
        assert_eq!(labels.len(), 4);
    }
}
