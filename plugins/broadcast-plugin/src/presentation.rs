//! The broadcast's live indicator on an attachment: the instance the
//! attachment keeps follows the indicator its server forwards
//! (`broadcast-indicator-state-v1`) and publishes it as a presentation fact
//! through its attach presentation port, bundled or as a dynamic library.
use bmux_attach_input_protocol::kept::{StateSource, follow_state};
use bmux_broadcast_plugin_api::broadcast_indicator_state_v1::STATE_KIND;
use bmux_broadcast_plugin_api::broadcast_presentation_v1::Indicator;
use bmux_plugin_sdk::rt;
use std::sync::Arc;
/// Owned by the instance an attachment keeps; dropping removes the
/// attachment's indicator.
pub struct BroadcastPresentation {
    task: rt::JoinHandle<()>,
    indicator: Arc<crate::indicator::FactIndicator>,
}
impl BroadcastPresentation {
    /// Follow the indicator the attachment's server forwards to `source`,
    /// publishing it through `port`, the attach presentation port of the
    /// instance the attachment keeps. A server that never published one (no
    /// broadcast plugin) shows none.
    ///
    /// # Errors
    /// Returns an error when no asynchronous runtime is available, or the
    /// state cannot be followed.
    pub fn install(
        source: &impl StateSource,
        port: bmux_plugin::attach_presentation_port::AttachPresentationPort,
    ) -> Result<Self, String> {
        if !rt::runtime_available() {
            return Err("broadcast mirror needs runtime".to_owned());
        }
        let mut states = follow_state(source, STATE_KIND.as_str(), None::<Indicator>)?;
        let indicator = Arc::new(crate::indicator::FactIndicator::bound(port));
        let task_indicator = Arc::clone(&indicator);
        let task = rt::spawn_named("broadcast-indicator-mirror", async move {
            loop {
                let current = Arc::clone(&states.borrow_and_update());
                if let Some(current) = current.as_ref() {
                    let (local, remote) = match current.state.as_str() {
                        "live" => ("running", "live"),
                        "paused" => ("paused", "paused"),
                        "offline" => ("stopped", "offline"),
                        _ => ("unavailable", "unknown"),
                    };
                    task_indicator.update(local, remote);
                }
                if states.changed().await.is_err() {
                    return;
                }
            }
        });
        Ok(Self { task, indicator })
    }
}
impl Drop for BroadcastPresentation {
    fn drop(&mut self) {
        self.task.abort();
        self.indicator.remove();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::indicator::FactIndicator;
    use crate::indicator::tests::{attachment, shown};
    use bmux_attach_input_protocol::kept::BusSource;

    /// The server's indicator reaches an attachment as forwarded state, the
    /// retained value first, and a new server's starts over.
    #[tokio::test]
    async fn an_attachment_shows_the_indicator_its_server_forwards() {
        let server = Arc::new(bmux_plugin::EventBus::new());
        let owner = FactIndicator::default();
        owner.publish_state(Some(Arc::clone(&server)));
        owner.update("stopped", "offline");
        let (port, attached, _host) = attachment();
        let mirror =
            BroadcastPresentation::install(&BusSource(Arc::clone(&attached)), port).unwrap();
        tokio::task::yield_now().await;
        assert!(shown(&attached).is_empty(), "nothing forwarded yet");
        // What the host's JSON state forwarder does with each value.
        let forward = |server: &bmux_plugin::EventBus| {
            let (state, _) = server
                .subscribe_state::<serde_json::Value>(&STATE_KIND)
                .unwrap();
            assert!(attached.emit_json(&STATE_KIND, &state).unwrap());
        };
        let shows = async |text: &str| {
            tokio::time::timeout(bmux_test_support::wait::HANG_GUARD, async {
                while shown(&attached) != [text] {
                    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("{text}: {:?}", shown(&attached)));
        };
        forward(&server);
        shows("OFFLINE").await;
        owner.update("running", "live");
        forward(&server);
        shows("LIVE").await;
        owner.update("paused", "paused");
        forward(&server);
        shows("PAUSED").await;

        // Another server's revisions start over.
        let next = Arc::new(bmux_plugin::EventBus::new());
        FactIndicator::default().publish_state(Some(Arc::clone(&next)));
        forward(&next);
        shows("OFFLINE").await;
        drop(mirror);
        assert!(shown(&attached).is_empty());
    }
}
