//! Pane bells and notifications on this client's terminal, bells by
//! `behavior.bell_action`.
//!
//! Runs in the instance each attachment keeps of this plugin, bundled or as
//! a dynamic library. It follows how many bells (`tabs-bells`) and
//! notifications (`tabs-notifications-v1`) each tab's panes have sent and which
//! tab this client shows (`tabs-local-view`), and alerts the terminal through
//! the attach presentation port: one bell for the new bells the attachment's
//! bell policy admits (from any tab, only the one shown, or only the others),
//! and the latest notification of each tab that sent new ones, unless the
//! person is looking at that tab (it is shown and the terminal has focus).
//! Counts published before it started are history.

use std::collections::BTreeMap;

use bmux_attach_input_protocol::kept::{KeptPresentation, StateSource, follow_state};
use bmux_plugin::{AttachAlert, AttachBellPolicy};
use bmux_tabs_plugin_api::{tabs_bells, tabs_local_view, tabs_notifications_v1};
use switchy_uuid::Uuid;

/// Each tab's count when last seen; `None` until the first snapshot.
#[derive(Debug, Default)]
struct Counts(Option<BTreeMap<Uuid, u64>>);

impl Counts {
    /// Take each tab's `current` count; returns the tabs that counted more
    /// since the last snapshot, with how many. The first snapshot is history.
    fn grown(&mut self, current: impl IntoIterator<Item = (Uuid, u64)>) -> Vec<(Uuid, u64)> {
        let current = current.into_iter().collect::<Vec<_>>();
        let Some(seen) = self.0.replace(current.iter().copied().collect()) else {
            return Vec::new();
        };
        current
            .into_iter()
            .filter_map(|(tab, count)| {
                // A tab first seen now started counting after we did; a count
                // that went down belongs to a restarted program.
                let before = seen.get(&tab).copied().unwrap_or(0);
                (count > before).then(|| (tab, count - before))
            })
            .collect()
    }
}

/// What bells and notifications have been seen, and which are new. Snapshots
/// nobody published (revision 0, what a channel starts from) are not taken:
/// the history that follows them would look new.
#[derive(Debug, Default)]
pub struct BellWatch {
    bells: Counts,
    notifications: Counts,
}

impl BellWatch {
    /// Take `snapshot` while this client shows `viewing`; returns how many
    /// new bells `policy` admits.
    pub fn new_bells(
        &mut self,
        snapshot: &tabs_bells::TabBellsSnapshot,
        viewing: Option<Uuid>,
        policy: AttachBellPolicy,
    ) -> u64 {
        if snapshot.revision == 0 {
            return 0;
        }
        self.bells
            .grown(snapshot.tabs.iter().map(|tab| (tab.tab_id, tab.bells)))
            .into_iter()
            .filter(|(tab, _)| policy.admits(viewing == Some(*tab)))
            .map(|(_, bells)| bells)
            .sum()
    }

    /// Take `snapshot` while the person is looking at tab `looking_at`; returns
    /// the latest notification of each other tab that sent new ones.
    pub fn new_notifications(
        &mut self,
        snapshot: &tabs_notifications_v1::TabNotificationsSnapshot,
        looking_at: Option<Uuid>,
    ) -> Vec<String> {
        if snapshot.revision == 0 {
            return Vec::new();
        }
        let tabs = &snapshot.tabs;
        self.notifications
            .grown(tabs.iter().map(|tab| (tab.tab_id, tab.notifications)))
            .into_iter()
            .filter(|(tab, _)| looking_at != Some(*tab))
            .filter_map(|(id, _)| tabs.iter().find(|tab| tab.tab_id == id))
            .filter_map(|tab| tab.last_notification.clone())
            .collect()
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
        let mut notifications = follow_state(
            source,
            tabs_notifications_v1::STATE_KIND.as_str(),
            tabs_notifications_v1::TabNotificationsSnapshot {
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
            watch.new_bells(&snapshot, viewing, policy(&port));
            let snapshot = notifications.borrow_and_update().clone();
            watch.new_notifications(&snapshot, viewing);
            loop {
                switchy_async::select! {
                    changed = bells.changed() => {
                        if changed.is_err() {
                            return;
                        }
                        let snapshot = bells.borrow_and_update().clone();
                        if watch.new_bells(&snapshot, viewing, policy(&port)) > 0
                            && let Err(error) = port.post_alert(AttachAlert::bell())
                        {
                            switchy_log::debug!(%error, "bell not posted");
                        }
                    }
                    changed = notifications.changed() => {
                        if changed.is_err() {
                            return;
                        }
                        let snapshot = notifications.borrow_and_update().clone();
                        let looking_at = viewing.filter(|_| focused(&port));
                        for text in watch.new_notifications(&snapshot, looking_at) {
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

    fn bells(tabs: &[(u128, u64)]) -> tabs_bells::TabBellsSnapshot {
        tabs_bells::TabBellsSnapshot {
            tabs: tabs
                .iter()
                .map(|(tab, bells)| tabs_bells::TabBells {
                    tab_id: Uuid::from_u128(*tab),
                    bells: *bells,
                })
                .collect(),
            revision: 1,
        }
    }

    fn notifications(tabs: &[(u128, u64)]) -> tabs_notifications_v1::TabNotificationsSnapshot {
        tabs_notifications_v1::TabNotificationsSnapshot {
            tabs: tabs
                .iter()
                .map(|(tab, count)| tabs_notifications_v1::TabNotifications {
                    tab_id: Uuid::from_u128(*tab),
                    notifications: *count,
                    last_notification: (*count > 0)
                        .then(|| format!("tab {tab} notification {count}")),
                })
                .collect(),
            revision: 1,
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
            let mut new = |tabs: &[(u128, u64)]| watch.new_bells(&bells(tabs), shown, policy);
            assert_eq!(new(&[(1, 5), (2, 9)]), 0);
            assert_eq!(new(&[(1, 6), (2, 9)]), from_shown, "{policy:?} shown");
            assert_eq!(new(&[(1, 6), (2, 11)]), from_other, "{policy:?} other");
            // Nothing new: nothing rings.
            assert_eq!(new(&[(1, 6), (2, 11)]), 0);
        }
    }

    #[test]
    fn restarted_counts_and_new_tabs_ring_only_for_new_bells() {
        let mut watch = BellWatch::default();
        let mut new =
            |tabs: &[(u128, u64)]| watch.new_bells(&bells(tabs), None, AttachBellPolicy::Any);
        new(&[(1, 5)]);
        // The program restarted: its count went down, which is no bell.
        assert_eq!(new(&[(1, 0)]), 0);
        assert_eq!(new(&[(1, 1)]), 1);
        // A tab that appears with a bell rang it after the watch started.
        assert_eq!(new(&[(1, 1), (2, 1)]), 1);
    }

    /// A tab's new notifications show its latest one, unless the person is
    /// looking at that tab.
    #[test]
    fn notifications_show_unless_their_tab_is_being_looked_at() {
        let first = Some(Uuid::from_u128(1));
        let mut watch = BellWatch::default();
        let mut new = |tabs: &[(u128, u64)], looking_at| {
            watch.new_notifications(&notifications(tabs), looking_at)
        };
        assert!(new(&[(1, 1), (2, 0)], None).is_empty(), "history");
        assert_eq!(new(&[(1, 2), (2, 3)], first), ["tab 2 notification 3"]);
        assert_eq!(new(&[(1, 3), (2, 3)], None), ["tab 1 notification 3"]);
        assert!(new(&[(1, 3), (2, 3)], None).is_empty(), "nothing new");
    }

    /// A client that attaches follows an empty channel until the server sends
    /// what it retains: that is history, not news.
    #[test]
    fn what_a_channel_starts_from_does_not_make_history_new() {
        let mut watch = BellWatch::default();
        let mut unpublished = bells(&[]);
        unpublished.revision = 0;
        let policy = AttachBellPolicy::Any;
        assert_eq!(watch.new_bells(&unpublished, None, policy), 0);
        assert_eq!(watch.new_bells(&bells(&[(1, 5)]), None, policy), 0);
        assert_eq!(watch.new_bells(&bells(&[(1, 6)]), None, policy), 1);
        let mut unpublished = notifications(&[]);
        unpublished.revision = 0;
        let none = Vec::<String>::new();
        assert_eq!(watch.new_notifications(&unpublished, None), none);
        let history = notifications(&[(1, 5)]);
        assert_eq!(watch.new_notifications(&history, None), none);
        let news = watch.new_notifications(&notifications(&[(1, 6)]), None);
        assert_eq!(news, ["tab 1 notification 6"]);
    }
}
