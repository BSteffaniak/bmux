//! Coding agents on a paired host, for the app's notifications.

use bmux_mobile_core::{AgentAlert, AgentAlertKind};

use crate::{MobileApiFfi, MobileFfiError};

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum AgentAlertKindFfi {
    /// It needs the user to answer or approve something.
    NeedsYou,
    /// Its work is done; it waits for the user.
    Finished,
}

/// Something about one pane's agent worth telling the user.
#[derive(Clone, Debug, uniffi::Record)]
pub struct AgentAlertFfi {
    pub kind: AgentAlertKindFfi,
    /// Open this session (`open_native_terminal(host, session_id, ..)`) to see it.
    pub session_id: String,
    pub pane_id: String,
    /// The agent's name (`claude`, `codex`, ...).
    pub agent: String,
    /// What the agent last said, when it said anything.
    pub message: Option<String>,
}

fn map_alert(alert: AgentAlert) -> AgentAlertFfi {
    AgentAlertFfi {
        kind: match alert.kind {
            AgentAlertKind::NeedsYou => AgentAlertKindFfi::NeedsYou,
            AgentAlertKind::Finished => AgentAlertKindFfi::Finished,
        },
        session_id: alert.session_id.to_string(),
        pane_id: alert.pane_id.to_string(),
        agent: alert.agent,
        message: alert.message,
    }
}

#[uniffi::export]
// UniFFI generated bindings pass owned values for Rust String/Record inputs.
#[allow(clippy::needless_pass_by_value)]
impl MobileApiFfi {
    /// What changed for saved host `host`'s agents since the last call: agents
    /// that now need the user, and ones that finished. The first call per host
    /// only takes a baseline. Blocks on the network: call it off the main thread.
    ///
    /// # Errors
    ///
    /// Returns an error when the host is unreachable.
    pub fn poll_agent_alerts(&self, host: String) -> Result<Vec<AgentAlertFfi>, MobileFfiError> {
        self.inner
            .poll_agent_alerts(&host)
            .map(|alerts| alerts.into_iter().map(map_alert).collect())
            .map_err(MobileFfiError::from)
    }
}
