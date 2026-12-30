//! Which tabs the sidebar lists, and in what order.
//!
//! The tabs plugin publishes this attachment's projection of its personal tab
//! view (`bmux.tabs/personal-view`) to this attachment alone, as it does for
//! the tab bar. When the sidebar holds one, every workspace the view arranges
//! lists that arrangement: its members in the view's order, with their
//! personal names. A workspace the view has not arranged yet lists its tabs in
//! the shared canonical order, which is exactly what the view will be seeded
//! with when this attachment first visits it. Without a projection (no
//! principal, or a tabs plugin without personal views) the shared catalog is
//! listed as it is.
use bmux_tabs_plugin_api::personal_view::PersonalViewProjection;
use bmux_tabs_plugin_api::tabs_list::{TabListEntry, TabListSnapshot};
use bmux_workspaces_plugin_api::whole_sessions_list_v1::SessionEntry;
use switchy_uuid::Uuid;

/// The tabs to list: `catalog` arranged by `personal` when it is present,
/// with `selected` (this attachment's own selection) marked active when
/// known.
pub fn arrange(
    catalog: &TabListSnapshot,
    personal: Option<&PersonalViewProjection>,
    selected: Option<Uuid>,
) -> TabListSnapshot {
    let mut snapshot = personal.map_or_else(|| catalog.clone(), |view| by_view(catalog, view));
    if let Some(selected) = selected {
        for tab in &mut snapshot.tabs {
            tab.active = tab.id == selected;
        }
    }
    snapshot
}

/// Keep the tabs of the session the shown tab is in: another one is other work, which one
/// goes to as a whole. Without a shown tab all stay.
pub fn of_one_session(tabs: &mut TabListSnapshot, sessions: &[SessionEntry]) {
    let Some(shown) = tabs.tabs.iter().find(|tab| tab.active) else {
        return;
    };
    let holds = |session: &&SessionEntry| session.workspace_ids.contains(&shown.workspace_id);
    if let Some(session) = sessions.iter().find(holds) {
        tabs.tabs
            .retain(|tab| session.workspace_ids.contains(&tab.workspace_id));
    }
}

fn by_view(catalog: &TabListSnapshot, view: &PersonalViewProjection) -> TabListSnapshot {
    // Workspaces in the catalog's order, then any only the view knows.
    let mut workspaces: Vec<Uuid> = Vec::new();
    for workspace in catalog.tabs.iter().map(|tab| tab.workspace_id).chain(
        view.workspaces
            .iter()
            .map(|arrangement| arrangement.workspace_id),
    ) {
        if !workspaces.contains(&workspace) {
            workspaces.push(workspace);
        }
    }
    let label = |workspace: Uuid| {
        catalog
            .tabs
            .iter()
            .find(|tab| tab.workspace_id == workspace)
            .map_or_default(|tab| tab.workspace.clone())
    };
    let mut tabs = Vec::new();
    for workspace in workspaces {
        match view
            .workspaces
            .iter()
            .find(|arrangement| arrangement.workspace_id == workspace)
        {
            Some(arrangement) => {
                let name = label(workspace);
                tabs.extend(arrangement.members.iter().map(|member| TabListEntry {
                    id: member.context_id,
                    name: member.name.clone(),
                    active: member.active,
                    workspace: name.clone(),
                    workspace_id: workspace,
                }));
            }
            None => tabs.extend(
                catalog
                    .tabs
                    .iter()
                    .filter(|tab| tab.workspace_id == workspace)
                    .cloned(),
            ),
        }
    }
    TabListSnapshot {
        tabs,
        // Either source changing must read as a change.
        revision: catalog.revision.wrapping_add(view.view_revision),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_tabs_plugin_api::personal_view::{PersonalViewMember, PersonalViewWorkspace};

    #[test]
    fn only_the_session_of_the_shown_tab_is_listed() {
        let session = |id: u128, workspaces: &[u128]| SessionEntry {
            id: Uuid::from_u128(id),
            name: None,
            label: String::new(),
            workspace_ids: workspaces.iter().map(|id| Uuid::from_u128(*id)).collect(),
        };
        let sessions = [session(0, &[1, 3]), session(9, &[2])];
        let mut tabs = TabListSnapshot {
            tabs: vec![entry(10, "a", 1), entry(20, "b", 2), entry(30, "c", 3)],
            revision: 1,
        };
        of_one_session(&mut tabs, &sessions);
        assert_eq!(tabs.tabs.len(), 3);
        tabs.tabs[2].active = true;
        of_one_session(&mut tabs, &[]);
        assert_eq!(tabs.tabs.len(), 3);
        of_one_session(&mut tabs, &sessions);
        let ids: Vec<_> = tabs.tabs.iter().map(|tab| tab.id.as_u128()).collect();
        assert_eq!(ids, [10, 30]);
    }

    fn entry(id: u128, name: &str, workspace: u128) -> TabListEntry {
        TabListEntry {
            id: Uuid::from_u128(id),
            name: name.into(),
            active: false,
            workspace: format!("ws{workspace}"),
            workspace_id: Uuid::from_u128(workspace),
        }
    }

    fn listed(snapshot: &TabListSnapshot) -> Vec<(String, String, bool)> {
        snapshot
            .tabs
            .iter()
            .map(|tab| (tab.workspace.clone(), tab.name.clone(), tab.active))
            .collect()
    }

    #[test]
    fn arranged_workspaces_follow_the_view_and_the_rest_preview_their_seed() {
        let catalog = TabListSnapshot {
            tabs: vec![
                entry(1, "one", 10),
                entry(2, "two", 10),
                entry(3, "three", 10),
                entry(4, "four", 20),
                entry(5, "five", 20),
            ],
            revision: 4,
        };
        let member = |id: u128, name: &str| PersonalViewMember {
            member_id: Uuid::from_u128(0xE00 + id),
            context_id: Uuid::from_u128(id),
            name: name.into(),
            label: None,
            active: false,
        };
        let view = PersonalViewProjection {
            last_removed: None,
            following: None,
            is_default: true,
            view_id: Uuid::from_u128(0xF1),
            name: "default".into(),
            view_revision: 7,
            binding_revision: 1,
            active_workspace_id: Uuid::from_u128(10),
            // Workspace 10: three first, two left out, one relabelled.
            workspaces: vec![PersonalViewWorkspace {
                workspace_id: Uuid::from_u128(10),
                members: vec![member(3, "three"), member(1, "mine")],
            }],
        };
        let shown = arrange(&catalog, Some(&view), Some(Uuid::from_u128(1)));
        assert_eq!(
            listed(&shown),
            [
                ("ws10".into(), "three".into(), false),
                ("ws10".into(), "mine".into(), true),
                ("ws20".into(), "four".into(), false),
                ("ws20".into(), "five".into(), false),
            ]
        );
        // Without a view the catalog stands, with the local selection.
        let shared = arrange(&catalog, None, Some(Uuid::from_u128(2)));
        assert_eq!(shared.tabs.len(), 5);
        assert!(shared.tabs[1].active);
        // A newer view revision is a different listing even with the same
        // catalog.
        let mut newer = view;
        newer.view_revision = 8;
        assert_ne!(
            arrange(&catalog, Some(&newer), None).revision,
            shown.revision
        );
    }

    /// An explicitly emptied arrangement lists nothing for its workspace,
    /// even though the shared catalog still has its tabs.
    #[test]
    fn an_emptied_arrangement_never_falls_back_to_the_catalog() {
        let catalog = TabListSnapshot {
            tabs: vec![
                entry(1, "one", 10),
                entry(2, "two", 10),
                entry(4, "four", 20),
            ],
            revision: 2,
        };
        let view = PersonalViewProjection {
            last_removed: None,
            following: None,
            is_default: true,
            view_id: Uuid::from_u128(0xF1),
            name: "default".into(),
            view_revision: 3,
            binding_revision: 1,
            active_workspace_id: Uuid::from_u128(10),
            workspaces: vec![PersonalViewWorkspace {
                workspace_id: Uuid::from_u128(10),
                members: Vec::new(),
            }],
        };
        assert_eq!(
            listed(&arrange(&catalog, Some(&view), None)),
            [("ws20".into(), "four".into(), false)]
        );
    }
}
