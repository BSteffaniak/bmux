//! Coding agents on a paired host, and the moments a phone should tell its user
//! about: an agent that needs them (blocked on a question or an approval), and one
//! that finished its work.

use std::collections::BTreeMap;

use bmux_agents_plugin_api::agent_states::{AgentSnapshot, AgentState, PaneAgent};
use switchy_uuid::Uuid;

use crate::{MobileCoreError, PairedHostStore, Result, paired_host::runtime};

/// Something about one pane's agent worth telling the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentAlert {
    pub kind: AgentAlertKind,
    pub session_id: Uuid,
    pub pane_id: Uuid,
    /// The agent's name (`claude`, `codex`, ...).
    pub agent: String,
    /// What the agent last said, when it said anything.
    pub message: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentAlertKind {
    /// It needs the user to answer or approve something.
    NeedsYou,
    /// It went from working to waiting for the user: its work is done.
    Finished,
}

/// Turns a host's successive agent snapshots into alerts. The first snapshot
/// only sets the baseline: agents that were already blocked when watching began
/// are not news.
#[derive(Debug, Default)]
pub struct AgentWatcher {
    last: Option<BTreeMap<Uuid, AgentState>>,
}

impl AgentWatcher {
    /// The alerts `snapshot` brings since the previous one.
    pub fn observe(&mut self, snapshot: &AgentSnapshot) -> Vec<AgentAlert> {
        let current: BTreeMap<Uuid, AgentState> = snapshot
            .panes
            .iter()
            .map(|pane| (pane.pane_id, pane.state))
            .collect();
        let alerts = self.last.as_ref().map_or_else(Vec::new, |last| {
            snapshot
                .panes
                .iter()
                .filter_map(|pane| alert_for(pane, last.get(&pane.pane_id).copied()))
                .collect()
        });
        self.last = Some(current);
        alerts
    }
}

fn alert_for(pane: &PaneAgent, before: Option<AgentState>) -> Option<AgentAlert> {
    let kind = match (before, pane.state) {
        (Some(AgentState::Blocked), AgentState::Blocked) => return None,
        (_, AgentState::Blocked) => AgentAlertKind::NeedsYou,
        (Some(AgentState::Working), AgentState::Idle) => AgentAlertKind::Finished,
        _ => return None,
    };
    Some(AgentAlert {
        kind,
        session_id: pane.session_id,
        pane_id: pane.pane_id,
        agent: pane.agent.clone(),
        message: pane.message.clone(),
    })
}

/// The agents on saved host `alias` right now.
///
/// # Errors
/// Returns an error when the host is unreachable or does not run the agents
/// plugin.
pub fn list_agents(hosts: &PairedHostStore, alias: &str) -> Result<AgentSnapshot> {
    runtime().block_on(async {
        let (mut client, _host_use) = hosts.open_client(alias).await?;
        bmux_agents_plugin_api::agents_state::client::list_agents(&mut client)
            .await
            .map_err(|error| MobileCoreError::ConnectionFailed(error.to_string()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_agents_plugin_api::agent_states::AgentSource;

    fn pane(n: u128, state: AgentState) -> PaneAgent {
        PaneAgent {
            session_id: Uuid::from_u128(1),
            pane_id: Uuid::from_u128(n),
            agent: "claude".into(),
            state,
            source: AgentSource::Report,
            rule: None,
            message: Some("Allow edit?".into()),
            changed_at_ms: 0,
            finished_at_ms: None,
            background_shell_count: None,
            background_shell_since_ms: None,
        }
    }

    fn snapshot(panes: Vec<PaneAgent>) -> AgentSnapshot {
        AgentSnapshot { panes, revision: 1 }
    }

    #[test]
    fn the_first_snapshot_is_only_a_baseline() {
        let mut watcher = AgentWatcher::default();
        assert_eq!(
            watcher.observe(&snapshot(vec![pane(2, AgentState::Blocked)])),
            Vec::<AgentAlert>::new()
        );
    }

    #[test]
    fn becoming_blocked_needs_the_user_once() {
        let mut watcher = AgentWatcher::default();
        watcher.observe(&snapshot(vec![pane(2, AgentState::Working)]));
        let alerts = watcher.observe(&snapshot(vec![pane(2, AgentState::Blocked)]));
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].kind, AgentAlertKind::NeedsYou);
        assert_eq!(alerts[0].message.as_deref(), Some("Allow edit?"));
        // Still blocked: not news again.
        assert_eq!(
            watcher.observe(&snapshot(vec![pane(2, AgentState::Blocked)])),
            Vec::<AgentAlert>::new()
        );
    }

    #[test]
    fn finishing_work_is_reported_but_idling_is_not() {
        let mut watcher = AgentWatcher::default();
        watcher.observe(&snapshot(vec![
            pane(2, AgentState::Working),
            pane(3, AgentState::Blocked),
        ]));
        let alerts = watcher.observe(&snapshot(vec![
            pane(2, AgentState::Idle),
            pane(3, AgentState::Idle),
        ]));
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].kind, AgentAlertKind::Finished);
        assert_eq!(alerts[0].pane_id, Uuid::from_u128(2));
    }

    #[test]
    fn a_new_agent_that_starts_blocked_needs_the_user() {
        let mut watcher = AgentWatcher::default();
        watcher.observe(&snapshot(vec![]));
        let alerts = watcher.observe(&snapshot(vec![pane(4, AgentState::Blocked)]));
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].kind, AgentAlertKind::NeedsYou);
    }
}
