//! Pane bells and notifications on this client's terminal, bells by
//! `behavior.bell_action`.
//!
//! Runs in the instance each attachment keeps of this plugin, bundled or as
//! a dynamic library. It follows how many bells and notifications each tab's
//! panes have sent (`tabs-bells`) and which tab this client shows
//! (`tabs-local-view`), and alerts the terminal through the attach
//! presentation port: one bell for the new bells the attachment's bell policy
//! admits (from any tab, only the one shown, or only the others), and the
//! latest notification of each tab that sent new ones, unless the person is
//! looking at that tab (it is shown and the terminal has focus). Counts it saw
//! before it started are history.

use std::collections::HashMap;

use bmux_attach_input_protocol::kept::{KeptPresentation, StateSource, follow_state};
use bmux_plugin::{AttachAlert, AttachBellPolicy};
use bmux_tabs_plugin_api::{tabs_bells, tabs_local_view};
use switchy_uuid::Uuid;

/// What bells and notifications have been seen, and which are new.
#[derive(Debug, Default)]
pub struct BellWatch {
    /// Each tab's bell and notification counts when last seen; `None` until the
    /// first snapshot.
    seen: Option<HashMap<Uuid, (u64, u64)>>,
}

/// What a snapshot brought that the watch alerts for.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Rings {
    /// New bells the policy admits.
    pub bells: u64,
    /// The latest notification of each tab that sent new ones and is not
    /// being looked at.
    pub notifications: Vec<String>,
}

impl BellWatch {
    /// Take `snapshot` while this client shows `viewing` in a terminal that has
    /// focus or not (`focused`): the bells `policy` admits, and the
    /// notifications of tabs not being looked at.
    pub fn observe(
        &mut self,
        snapshot: &tabs_bells::TabBellsSnapshot,
        viewing: Option<Uuid>,
        focused: bool,
        policy: AttachBellPolicy,
    ) -> Rings {
        let current = snapshot
            .tabs
            .iter()
            .map(|tab| (tab.tab_id, (tab.bells, tab.notifications)))
            .collect::<HashMap<_, _>>();
        let Some(seen) = self.seen.replace(current) else {
            return Rings::default();
        };
        let mut rings = Rings::default();
        for tab in &snapshot.tabs {
            // A tab first seen now started counting after we did; a count
            // that went down belongs to a restarted program.
            let (bells_before, notifications_before) =
                seen.get(&tab.tab_id).copied().unwrap_or((0, 0));
            let shown = viewing == Some(tab.tab_id);
            if policy.admits(shown) {
                rings.bells += tab.bells.saturating_sub(bells_before);
            }
            if tab.notifications > notifications_before
                && !(shown && focused)
                && let Some(text) = &tab.last_notification
            {
                rings.notifications.push(text.clone());
            }
        }
        rings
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
            let focused = |port: &bmux_plugin::attach_presentation_port::AttachPresentationPort| {
                port.alert_state().is_ok_and(|state| state.terminal_focused)
            };
            let snapshot = bells.borrow_and_update().clone();
            watch.observe(&snapshot, viewing, focused(&port), policy(&port));
            loop {
                switchy_async::select! {
                    changed = bells.changed() => {
                        if changed.is_err() {
                            return;
                        }
                        let snapshot = bells.borrow_and_update().clone();
                        let rings =
                            watch.observe(&snapshot, viewing, focused(&port), policy(&port));
                        if rings.bells > 0
                            && let Err(error) = port.post_alert(AttachAlert::bell())
                        {
                            switchy_log::debug!(%error, "bell not posted");
                        }
                        for text in rings.notifications {
                            if let Err(error) =
                                port.post_alert(AttachAlert::notification("bmux", text))
                            {
                                switchy_log::debug!(%error, "notification not posted");
                            }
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
        notifying(
            &tabs
                .iter()
                .map(|(tab, bells)| (*tab, *bells, 0))
                .collect::<Vec<_>>(),
        )
    }

    fn notifying(tabs: &[(u128, u64, u64)]) -> tabs_bells::TabBellsSnapshot {
        tabs_bells::TabBellsSnapshot {
            tabs: tabs
                .iter()
                .map(|(tab, bells, notifications)| tabs_bells::TabBells {
                    tab_id: Uuid::from_u128(*tab),
                    bells: *bells,
                    notifications: *notifications,
                    last_notification: (*notifications > 0)
                        .then(|| format!("tab {tab} notification {notifications}")),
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
            let mut observe =
                |tabs: &[(u128, u64)]| watch.observe(&snapshot(tabs), shown, true, policy).bells;
            assert_eq!(observe(&[(1, 5), (2, 9)]), 0);
            assert_eq!(observe(&[(1, 6), (2, 9)]), from_shown, "{policy:?} shown");
            assert_eq!(observe(&[(1, 6), (2, 11)]), from_other, "{policy:?} other");
            // Nothing new: nothing rings.
            assert_eq!(observe(&[(1, 6), (2, 11)]), 0);
        }
    }

    #[test]
    fn restarted_counts_and_new_tabs_ring_only_for_new_bells() {
        let mut watch = BellWatch::default();
        let policy = AttachBellPolicy::Any;
        let mut observe =
            |tabs: &[(u128, u64)]| watch.observe(&snapshot(tabs), None, true, policy).bells;
        observe(&[(1, 5)]);
        // The program restarted: its count went down, which is no bell.
        assert_eq!(observe(&[(1, 0)]), 0);
        assert_eq!(observe(&[(1, 1)]), 1);
        // A tab that appears with a bell rang it after the watch started.
        assert_eq!(observe(&[(1, 1), (2, 1)]), 1);
    }

    /// A tab's new notifications show its latest one, unless the person is
    /// looking at it: shown in a terminal that has focus.
    #[test]
    fn notifications_show_unless_their_tab_is_being_looked_at() {
        let shown = Some(Uuid::from_u128(1));
        let policy = AttachBellPolicy::None;
        let mut watch = BellWatch::default();
        assert!(
            watch
                .observe(&notifying(&[(1, 0, 1), (2, 0, 0)]), shown, true, policy)
                .notifications
                .is_empty(),
            "history"
        );
        let rings = watch.observe(&notifying(&[(1, 0, 2), (2, 0, 3)]), shown, true, policy);
        assert_eq!(rings.notifications, ["tab 2 notification 3"]);
        assert_eq!(rings.bells, 0);
        let rings = watch.observe(&notifying(&[(1, 0, 3), (2, 0, 3)]), shown, false, policy);
        assert_eq!(rings.notifications, ["tab 1 notification 3"], "unfocused");
    }
}
