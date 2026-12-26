//! The notice about a startup restore that left something out. The server
//! usually starts before anyone is there to read it, so it waits for the
//! first client that attaches to a tab, and is shown by the tab bar. Someone
//! whose view has no tab reads it once they open one.

use bmux_pane_runtime_plugin_api::pane_runtime_events::{EVENT_KIND, PaneEvent};
use bmux_plugin_sdk::PluginCommandError;
use bmux_plugin_sdk::author::Activation;
use bmux_snapshot_runtime::SnapshotOrchestratorError;
use bmux_tab_bar_plugin_api::notifications;
use bmux_tab_bar_plugin_api::status_items_list::Severity;
use switchy_async::sync::broadcast::error::RecvError;
use switchy_async::sync::oneshot;
use switchy_log::debug;

/// How long the notice stays: as long as the tab bar allows.
const SHOWN_MS: u64 = 60_000;

struct Text {
    title: &'static str,
    body: String,
}

/// Shows one notice; dropped without one, it shows nothing.
pub(crate) struct Notice(oneshot::Sender<Text>);

impl Notice {
    /// Start the task that shows it, in an activation that has events, tasks
    /// and services.
    pub(crate) fn spawn(cx: &Activation) -> Result<Option<Self>, PluginCommandError> {
        let (Some(bus), Some(tasks), Ok(host)) = (
            bmux_plugin::activation_event_bus(&cx.native_with_capabilities()),
            cx.tasks(),
            cx.host(),
        ) else {
            return Ok(None);
        };
        let (sender, text) = oneshot::channel::<Text>();
        tasks
            .spawn_background(
                "snapshot-restore-notice",
                move |mut cancellation| async move {
                    let show = async move {
                        let Ok(text) = text.await else {
                            return;
                        };
                        let mut events = match bus
                            .subscribe_when_registered::<PaneEvent>(&EVENT_KIND)
                            .await
                        {
                            Ok(events) => events,
                            Err(error) => {
                                debug!(%error, "restore notice not shown");
                                return;
                            }
                        };
                        loop {
                            match events.recv().await {
                                Ok(event) if matches!(*event, PaneEvent::ClientAttached { .. }) => {
                                    break;
                                }
                                // Attaching may be among what was missed.
                                Err(RecvError::Lagged(_)) => break,
                                Ok(_) => {}
                                Err(RecvError::Closed) => return,
                            }
                        }
                        let shown = notifications::v1::Client::remote(host)
                            .notify(
                                text.title.to_owned(),
                                Some(text.body),
                                Severity::Warning,
                                Some(SHOWN_MS),
                            )
                            .await;
                        if !matches!(shown, Ok(Ok(_))) {
                            debug!(?shown, "restore notice not shown");
                        }
                    };
                    switchy_async::select! {
                        () = cancellation.cancelled() => {}
                        () = show => {}
                    }
                    Ok(())
                },
            )
            .map_err(PluginCommandError::failed)?;
        Ok(Some(Self(sender)))
    }

    /// Show `error` to whoever attaches first; `saving` tells whether changes
    /// are saved all the same.
    pub(crate) fn show(self, saving: bool, error: &SnapshotOrchestratorError) {
        let title = if saving {
            "Some sessions were not restored"
        } else {
            "Not restored, and nothing is saved now"
        };
        let error = match error {
            SnapshotOrchestratorError::Other(error) => error.clone(),
            error => error.to_string(),
        };
        // The card shows about three short lines: first where to read it all.
        let _ = self.0.send(Text {
            title,
            body: format!("See `bmux server status`: {error}"),
        });
    }
}
