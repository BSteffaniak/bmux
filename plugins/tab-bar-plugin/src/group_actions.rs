//! Sequential group effects with explicit partial-failure reporting.
//!
//! `left`, `right`, `close`, `move` and `new` act on shared tabs and the
//! shared order. `view-left`, `view-right` and `remove` act on this
//! attachment's personal view (the order the strip shows when it has one):
//! the tabs plugin resolves the view from the invoking attachment.
use super::{
    menu::MoveSelectionRequest, tabs_commands, tabs_personal_actions, workspaces_commands,
    workspaces_state,
};
use bmux_plugin_sdk::PluginHostServices;
use bmux_tabs_plugin_api::{tabs_personal_attachment, tabs_personal_views};

/// Run one group action through generated clients over the invocation's
/// host services. Failures are reported as text, with how many tabs the
/// action completed before it stopped.
pub async fn execute(req: MoveSelectionRequest, host: &PluginHostServices) -> Result<(), String> {
    if req.tabs.is_empty() || req.tabs.len() > 4096 {
        return Err("expected 1–4096 tabs".into());
    }
    let tabs = tabs_commands::v1::Client::remote(host.clone());
    let workspaces = workspaces_commands::v1::Client::remote(host.clone());
    let destination = if req.action == "new" {
        let ack = workspaces
            .new_workspace(None)
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("{e:?}"))?;
        ack.id
    } else {
        req.workspace
    };
    if matches!(req.action.as_str(), "view-left" | "view-right" | "remove") {
        return personal(&req, host).await;
    }
    let moves = if matches!(req.action.as_str(), "left" | "right") {
        let snapshot = workspaces_state::v1::Client::remote(host.clone())
            .get_workspace(workspaces_state::WorkspaceSelector {
                id: Some(req.workspace),
                name: None,
            })
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("{e:?}"))?;
        if req.tabs.iter().any(|id| !snapshot.tab_ids.contains(id)) {
            return Err("Selection no longer belongs to this workspace".into());
        }
        reorder_plan(snapshot.tab_ids, &req.tabs, req.action == "left")
    } else {
        Vec::new()
    };
    let mut completed = 0;
    let mut errors = Vec::new();
    if matches!(req.action.as_str(), "left" | "right") {
        for (source, target) in moves {
            let placement = if req.action == "left" {
                tabs_commands::TabMovePlacement::Before
            } else {
                tabs_commands::TabMovePlacement::After
            };
            match tabs.move_tab(source, target, placement).await {
                Ok(Ok(_)) => completed += 1,
                error => {
                    errors.push(format!("{source}: {error:?}"));
                    break;
                }
            }
        }
    } else {
        for id in req.tabs {
            let outcome = match req.action.as_str() {
                "close" => tabs
                    .kill_tab(id.to_string(), false)
                    .await
                    .map(|r| r.map(|_| ()).map_err(|e| format!("{e:?}"))),
                "move" | "new" => workspaces
                    .move_tab_to_workspace(
                        id,
                        workspaces_state::WorkspaceSelector {
                            id: Some(destination),
                            name: None,
                        },
                    )
                    .await
                    .map(|r| r.map(|_| ()).map_err(|e| format!("{e:?}"))),
                _ => return Err("Unknown group action".into()),
            };
            match outcome {
                Ok(Ok(())) => completed += 1,
                error => errors.push(format!("{error:?} (tab {id})")),
            }
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "{}; completed {completed}; destination {destination}",
            errors.join("; ")
        ))
    }
}

fn reorder_plan(
    order: Vec<switchy_uuid::Uuid>,
    selected: &[switchy_uuid::Uuid],
    left: bool,
) -> Vec<(switchy_uuid::Uuid, switchy_uuid::Uuid)> {
    let mut order = order;
    let mut moves = Vec::new();
    let indices: Vec<usize> = if left {
        (1..order.len()).collect()
    } else {
        (0..order.len().saturating_sub(1)).rev().collect()
    };
    for index in indices {
        let neighbor = if left { index - 1 } else { index + 1 };
        if selected.contains(&order[index]) && !selected.contains(&order[neighbor]) {
            moves.push((order[index], order[neighbor]));
            order.swap(index, neighbor);
        }
    }
    moves
}

/// Group effects on the invoking attachment's personal view.
async fn personal(req: &MoveSelectionRequest, host: &PluginHostServices) -> Result<(), String> {
    let actions = tabs_personal_actions::v1::Client::remote(host.clone());
    let moves = if req.action == "remove" {
        Vec::new()
    } else {
        let binding = tabs_personal_attachment::v1::Client::remote(host.clone())
            .current_binding()
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("{e:?}"))?;
        let view = tabs_personal_views::v1::Client::remote(host.clone())
            .get_view(binding.view_id)
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("{e:?}"))?;
        let live = workspaces_state::v1::Client::remote(host.clone())
            .get_workspace(workspaces_state::WorkspaceSelector {
                id: Some(req.workspace),
                name: None,
            })
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("{e:?}"))?
            .tab_ids;
        let order: Vec<switchy_uuid::Uuid> = view
            .workspaces
            .iter()
            .find(|arrangement| arrangement.workspace_id == req.workspace)
            .map(|arrangement| {
                arrangement
                    .members
                    .iter()
                    .map(|member| member.context_id)
                    .filter(|id| live.contains(id))
                    .collect()
            })
            .unwrap_or_default();
        if req.tabs.iter().any(|id| !order.contains(id)) {
            return Err("Selection is no longer in this view".into());
        }
        view_reorder_plan(order, &req.tabs, req.action == "view-left")
    };
    let mut completed = 0;
    let outcome = |result: Result<Result<_, _>, bmux_plugin_sdk::PluginCommandError>| match result {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(error)) => Err(format!("{error:?}")),
        Err(error) => Err(format!("{error}")),
    };
    if req.action == "remove" {
        let mut errors = Vec::new();
        for id in &req.tabs {
            match outcome(actions.remove_tab(*id).await) {
                Ok(()) => completed += 1,
                Err(error) => errors.push(format!("{error} (tab {id})")),
            }
        }
        return if errors.is_empty() {
            Ok(())
        } else {
            Err(format!("{}; completed {completed}", errors.join("; ")))
        };
    }
    for (source, before) in moves {
        if let Err(error) = outcome(actions.move_tab(source, before).await) {
            return Err(format!("{source}: {error}; completed {completed}"));
        }
        completed += 1;
    }
    Ok(())
}

/// The personal moves that shift every selected tab one place left (or
/// right) past its unselected neighbour, keeping the selection's relative
/// order: each is `(tab, the tab it then sits before, or none for the end)`.
fn view_reorder_plan(
    order: Vec<switchy_uuid::Uuid>,
    selected: &[switchy_uuid::Uuid],
    left: bool,
) -> Vec<(switchy_uuid::Uuid, Option<switchy_uuid::Uuid>)> {
    let mut order = order;
    let mut moves = Vec::new();
    let indices: Vec<usize> = if left {
        (1..order.len()).collect()
    } else {
        (0..order.len().saturating_sub(1)).rev().collect()
    };
    for index in indices {
        let neighbor = if left { index - 1 } else { index + 1 };
        if selected.contains(&order[index]) && !selected.contains(&order[neighbor]) {
            order.swap(index, neighbor);
            moves.push((order[neighbor], order.get(neighbor + 1).copied()));
        }
    }
    moves
}

#[cfg(test)]
mod tests {
    use super::view_reorder_plan;
    use switchy_uuid::Uuid;

    fn apply(mut order: Vec<Uuid>, moves: &[(Uuid, Option<Uuid>)]) -> Vec<Uuid> {
        for (tab, before) in moves {
            order.retain(|id| id != tab);
            let at = before
                .and_then(|before| order.iter().position(|id| *id == before))
                .unwrap_or(order.len());
            order.insert(at, *tab);
        }
        order
    }

    #[test]
    fn view_moves_shift_the_selection_one_place_and_replay_in_order() {
        let [a, b, c, d] = [1, 2, 3, 4].map(Uuid::from_u128);
        let order = vec![a, b, c, d];
        let left = view_reorder_plan(order.clone(), &[b, d], true);
        assert_eq!(left, [(b, Some(a)), (d, Some(c))]);
        assert_eq!(apply(order.clone(), &left), [b, a, d, c]);
        let right = view_reorder_plan(order.clone(), &[a, c], false);
        assert_eq!(apply(order.clone(), &right), [b, a, d, c]);
        assert_eq!(right.last(), Some(&(a, Some(d))));
        // Already at the edge: nothing moves.
        assert_eq!(view_reorder_plan(order.clone(), &[a], true), []);
        assert_eq!(view_reorder_plan(order, &[c], false), [(c, None)]);
    }
}
