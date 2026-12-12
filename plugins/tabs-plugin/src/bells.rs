//! Pane bells on this client's terminal, by `behavior.bell_action`.
//!
//! Runs in the instance each attachment keeps of this plugin, bundled or as
//! a dynamic library. It follows how many bells each tab's panes have rung
//! (`tabs-bells`) and which tab this client shows (`tabs-local-view`), and
//! rings the terminal once, through the attach presentation port, for each
//! new bell the attachment's bell policy admits: from any tab, only the one
//! shown, or only the others. Counts it saw before it started are history.

use std::collections::HashMap;

use bmux_attach_input_protocol::kept::{KeptPresentation, StateSource, follow_state};
use bmux_plugin::{AttachAlert, AttachBellPolicy};
use bmux_tabs_plugin_api::{tabs_bells, tabs_local_view};
use switchy_uuid::Uuid;

/// What bells have been seen, and which are new.
#[derive(Debug, Default)]
pub struct BellWatch {
    /// Each tab's count when last seen; `None` until the first snapshot.
    seen: Option<HashMap<Uuid, u64>>,
}

impl BellWatch {
    /// Take `snapshot` while this client shows `viewing`; returns how many
    /// new bells `policy` admits.
    pub fn observe(
        &mut self,
        snapshot: &tabs_bells::TabBellsSnapshot,
        viewing: Option<Uuid>,
        policy: AttachBellPolicy,
    ) -> u64 {
        let current = snapshot
            .tabs
            .iter()
            .map(|tab| (tab.tab_id, tab.bells))
            .collect::<HashMap<_, _>>();
        let Some(seen) = self.seen.replace(current.clone()) else {
            return 0;
        };
        current
            .iter()
            .filter(|(tab, _)| policy.admits(viewing == Some(**tab)))
            .map(|(tab, bells)| {
                // A tab first seen now started counting after we did; a count
                // that went down belongs to a restarted program.
                let before = seen.get(tab).copied().unwrap_or(0);
                bells.saturating_sub(before)
            })
            .sum()
    }
}

/// The running bell watch of one attachment; dropping it stops it.
pub struct BellAlerts {
    task: bmux_plugin_sdk::rt::JoinHandle<()>,
}

impl Drop for BellAlerts {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl BellAlerts {
    /// Start watching bells for the attachment that keeps `presentation`,
    /// following its state through `source`.
    ///
    /// # Errors
    /// Returns when there is no async runtime to run in or a channel cannot be
    /// followed.
    pub fn install(
        presentation: &KeptPresentation,
        source: &impl StateSource,
    ) -> Result<Self, String> {
        if !bmux_plugin_sdk::rt::runtime_available() {
            return Err("tab bells need an async runtime".to_string());
        }
        let mut bells = follow_state(
            source,
            tabs_bells::STATE_KIND.as_str(),
            tabs_bells::TabBellsSnapshot {
                tabs: Vec::new(),
                revision: 0,
            },
        )?;
        let mut selection = follow_state(
            source,
            tabs_local_view::STATE_KIND.as_str(),
            tabs_local_view::TabSelection { context_id: None },
        )?;
        let port = presentation.port().clone();
        let task = bmux_plugin_sdk::rt::spawn_named("tabs-bells", async move {
            let mut watch = BellWatch::default();
            let mut viewing = selection.borrow_and_update().context_id;
            let policy = |port: &bmux_plugin::attach_presentation_port::AttachPresentationPort| {
                port.alert_state()
                    .map_or(AttachBellPolicy::None, |state| state.bell_policy)
            };
            let snapshot = bells.borrow_and_update().clone();
            watch.observe(&snapshot, viewing, policy(&port));
            loop {
                switchy_async::select! {
                    changed = bells.changed() => {
                        if changed.is_err() {
                            return;
                        }
                        let snapshot = bells.borrow_and_update().clone();
                        let rings = watch.observe(&snapshot, viewing, policy(&port));
                        if rings > 0
                            && let Err(error) = port.post_alert(AttachAlert::bell())
                        {
                            switchy_log::debug!(%error, "bell not posted");
                        }
                    }
                    changed = selection.changed() => {
                        if changed.is_err() {
                            return;
                        }
                        viewing = selection.borrow_and_update().context_id;
                    }
                }
            }
        });
        Ok(Self { task })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(tabs: &[(u128, u64)]) -> tabs_bells::TabBellsSnapshot {
        tabs_bells::TabBellsSnapshot {
            tabs: tabs
                .iter()
                .map(|(tab, bells)| tabs_bells::TabBells {
                    tab_id: Uuid::from_u128(*tab),
                    bells: *bells,
                })
                .collect(),
            revision: 0,
        }
    }

    /// Each policy rings for new bells from the tabs it covers, once per bell,
    /// never for what was counted before the watch started.
    #[test]
    fn bells_ring_by_policy_and_whether_their_tab_is_shown() {
        let shown = Some(Uuid::from_u128(1));
        for (policy, from_shown, from_other) in [
            (AttachBellPolicy::None, 0, 0),
            (AttachBellPolicy::Any, 1, 2),
            (AttachBellPolicy::Current, 1, 0),
            (AttachBellPolicy::Other, 0, 2),
        ] {
            let mut watch = BellWatch::default();
            assert_eq!(
                watch.observe(&snapshot(&[(1, 5), (2, 9)]), shown, policy),
                0
            );
            assert_eq!(
                watch.observe(&snapshot(&[(1, 6), (2, 9)]), shown, policy),
                from_shown,
                "{policy:?} shown"
            );
            assert_eq!(
                watch.observe(&snapshot(&[(1, 6), (2, 11)]), shown, policy),
                from_other,
                "{policy:?} other"
            );
            // Nothing new: nothing rings.
            assert_eq!(
                watch.observe(&snapshot(&[(1, 6), (2, 11)]), shown, policy),
                0
            );
        }
    }

    #[test]
    fn restarted_counts_and_new_tabs_ring_only_for_new_bells() {
        let mut watch = BellWatch::default();
        let policy = AttachBellPolicy::Any;
        watch.observe(&snapshot(&[(1, 5)]), None, policy);
        // The program restarted: its count went down, which is no bell.
        assert_eq!(watch.observe(&snapshot(&[(1, 0)]), None, policy), 0);
        assert_eq!(watch.observe(&snapshot(&[(1, 1)]), None, policy), 1);
        // A tab that appears with a bell rang it after the watch started.
        assert_eq!(watch.observe(&snapshot(&[(1, 1), (2, 1)]), None, policy), 1);
    }
}
