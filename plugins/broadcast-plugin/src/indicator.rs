//! Public-safe retained indication; no publisher initialization on reads.
//!
//! Each [`FactIndicator`] owns its indication state and publishes it as a
//! presentation fact through the attach presentation port it was bound to
//! (the port of the instance an attachment keeps, for the attach mirror).
//! Nothing is process-wide.
use bmux_broadcast_plugin_api::broadcast_presentation_v1::Indicator;
use bmux_plugin::attach_presentation_port::AttachPresentationPort;
use bmux_presentation_state::{
    PresentationEntityRef, PresentationFact, PresentationFactRole, PresentationFactSnapshot,
};
use std::sync::{Mutex, RwLock};

/// One owner's indicator state plus the port it publishes through.
pub struct FactIndicator {
    current: Mutex<(&'static str, u64)>,
    port: RwLock<Option<AttachPresentationPort>>,
}

impl Default for FactIndicator {
    fn default() -> Self {
        Self {
            current: Mutex::new(("offline", 1)),
            port: RwLock::new(None),
        }
    }
}

impl FactIndicator {
    /// An indicator publishing through `port`.
    #[must_use]
    pub fn bound(port: AttachPresentationPort) -> Self {
        let indicator = Self::default();
        indicator.bind(Some(port));
        indicator
    }

    /// Select (or clear) the port future publications go through.
    pub fn bind(&self, port: Option<AttachPresentationPort>) {
        if let Ok(mut slot) = self.port.write() {
            *slot = port;
        }
    }

    fn port(&self) -> Option<AttachPresentationPort> {
        self.port.read().ok().and_then(|port| port.clone())
    }

    pub(crate) fn status(&self) -> Indicator {
        let current = self
            .current
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Indicator {
            state: current.0.into(),
            revision: current.1,
        }
    }

    pub(crate) fn update(&self, local: &str, remote: &str) {
        let state = match local {
            "stopped" => "offline",
            "paused" => "paused",
            "running" if remote == "live" => "live",
            _ => "unavailable",
        };
        let mut current = self
            .current
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if current.0 != state {
            current.0 = state;
            current.1 = current.1.saturating_add(1);
        }
        let revision = current.1;
        drop(current);
        let Some(port) = self.port() else {
            return;
        };
        let (text, role) = match state {
            "live" => ("LIVE", PresentationFactRole::Active),
            "paused" => ("PAUSED", PresentationFactRole::Warning),
            "offline" => ("OFFLINE", PresentationFactRole::Idle),
            _ => ("UNAVAILABLE", PresentationFactRole::Error),
        };
        if let Err(error) = port.publish_facts(PresentationFactSnapshot {
            revision,
            facts: vec![PresentationFact {
                entity: PresentationEntityRef::new("bmux.broadcast", "indicator"),
                key: "status".into(),
                role,
                short_text: text.into(),
                detail_text: None,
                icon_id: None,
                priority: 100,
            }],
        }) {
            switchy_log::debug!(%error, "broadcast indicator fact not published");
        }
    }

    pub(crate) fn remove(&self) {
        if let Some(port) = self.port()
            && let Err(error) = port.remove_facts()
        {
            switchy_log::debug!(%error, "broadcast indicator fact not removed");
        }
    }
}

impl crate::controller::IndicatorPort for FactIndicator {
    fn update(&self, local: &str, remote: &str) {
        Self::update(self, local, remote);
    }
    fn remove(&self) {
        Self::remove(self);
    }
    fn status(&self) -> Indicator {
        Self::status(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_plugin::attach_presentation_port::{
        AttachPresentationFacts, PRESENTATION_FACTS_KIND, PresentationFactsState,
    };
    use std::sync::Arc;

    /// An attachment's port for `bmux.broadcast`, and the facts it announces.
    fn attachment() -> (
        AttachPresentationPort,
        Arc<bmux_plugin::EventBus>,
        Arc<bmux_plugin::attach_presentation_port::RegistryPresentationHost>,
    ) {
        let resources = bmux_plugin::AttachPresentationResources::isolated(8);
        let facts = Arc::new(AttachPresentationFacts::new(Arc::clone(&resources.events)).unwrap());
        let (presentation, host) = bmux_attach_input_protocol::kept::in_process(
            "bmux.broadcast",
            &resources,
            Arc::default(),
            facts,
        );
        (presentation.port().clone(), resources.events, host)
    }

    fn facts(events: &bmux_plugin::EventBus) -> usize {
        let (state, _) = events
            .subscribe_state_json(&bmux_plugin::PluginEventKind::from(PRESENTATION_FACTS_KIND))
            .unwrap();
        let state: PresentationFactsState =
            serde_json::from_value(state.payload.clone()).unwrap_or_default();
        state
            .producers
            .get("bmux.broadcast")
            .map_or(0, |snapshot| snapshot.facts.len())
    }

    #[test]
    fn two_attachments_keep_independent_indicators() {
        let (first_port, first_events, _first_host) = attachment();
        let (second_port, second_events, _second_host) = attachment();
        let first = FactIndicator::bound(first_port);
        let second = FactIndicator::bound(second_port);
        first.update("running", "live");
        assert_eq!(first.status().state, "live");
        assert_eq!(second.status().state, "offline");
        assert_eq!(facts(&first_events), 1);
        assert_eq!(facts(&second_events), 0);
        first.remove();
        assert_eq!(facts(&first_events), 0);
    }
}
