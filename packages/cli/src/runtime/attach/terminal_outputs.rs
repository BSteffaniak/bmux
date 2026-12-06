//! Terminals plugins drive themselves ([`bmux_plugin::EmbedSource::Output`]
//! embeds): this attach client follows each owner's
//! `<plugin id>/terminal-output` stream and feeds every [`TerminalBytes`]
//! frame into a local terminal grid, emulated as a pane's output is.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use bmux_plugin::surface::{TerminalBytes, terminal_output_kind};

use super::published_streams::ResyncRequests;

/// The terminal outputs this client follows, and what arrived of them.
#[derive(Default)]
pub struct TerminalOutputs {
    followed: BTreeMap<String, switchy_async::task::JoinHandle<()>>,
    pending: Arc<Mutex<Vec<TerminalBytes>>>,
    wake: Arc<switchy_async::sync::Notify>,
}

impl TerminalOutputs {
    /// Follow the terminal output of exactly `owners` on `events`. A newly
    /// followed owner is asked for its terminals' screens through `resyncs`,
    /// since output it wrote before was not seen here.
    pub fn follow(
        &mut self,
        owners: &BTreeSet<String>,
        events: &bmux_plugin::EventBus,
        resyncs: &ResyncRequests,
    ) {
        self.followed.retain(|owner, task| {
            let keep = owners.contains(owner);
            if !keep {
                task.abort();
            }
            keep
        });
        for owner in owners {
            if self.followed.contains_key(owner) {
                continue;
            }
            let kind = bmux_plugin::PluginEventKind::from(terminal_output_kind(owner));
            if let Err(error) = events.register_bytes_channel(kind.clone()) {
                switchy_log::warn!(%owner, %error, "cannot follow terminal output");
                continue;
            }
            let Ok(mut frames) = events.subscribe::<bmux_plugin_sdk::EventBytes>(&kind) else {
                continue;
            };
            let resync = format!("{kind}/resync");
            if let Ok(mut pending) = resyncs.lock() {
                pending.insert(resync.clone());
            }
            let resyncs = resyncs.clone();
            let pending = self.pending.clone();
            let wake = self.wake.clone();
            let owner_name = owner.clone();
            let task = switchy_async::task::spawn(async move {
                loop {
                    let bytes = match frames.recv().await {
                        Ok(bytes) => bytes,
                        // Output was lost: the plugin redraws its screens whole.
                        Err(switchy_async::sync::broadcast::error::RecvError::Lagged(_)) => {
                            if let Ok(mut requests) = resyncs.lock() {
                                requests.insert(resync.clone());
                            }
                            wake.notify_one();
                            continue;
                        }
                        Err(switchy_async::sync::broadcast::error::RecvError::Closed) => return,
                    };
                    match bmux_plugin_sdk::decode_service_message::<TerminalBytes>(&bytes.0) {
                        Ok(frame) => {
                            if let Ok(mut pending) = pending.lock() {
                                pending.push(frame);
                            }
                            wake.notify_one();
                        }
                        Err(error) => {
                            switchy_log::warn!(owner = %owner_name, %error, "malformed terminal output");
                        }
                    }
                }
            });
            self.followed.insert(owner.clone(), task);
        }
    }

    /// What arrived since the last take, in order.
    pub fn take(&self) -> Vec<TerminalBytes> {
        self.pending
            .lock()
            .map(|mut pending| std::mem::take(&mut *pending))
            .unwrap_or_default()
    }

    /// What the attach loop waits on to feed what arrived.
    #[must_use]
    pub fn wake(&self) -> Arc<switchy_async::sync::Notify> {
        self.wake.clone()
    }
}

impl Drop for TerminalOutputs {
    fn drop(&mut self) {
        for task in self.followed.values() {
            task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A follower that falls behind its plugin's output asks the plugin to
    /// redraw its screens, and wakes the attach loop to send the request.
    #[switchy_async::test]
    async fn lost_output_asks_the_plugin_to_redraw() {
        let events = bmux_plugin::EventBus::new();
        let resyncs = ResyncRequests::default();
        let mut outputs = TerminalOutputs::default();
        let owner = "test.terminals".to_owned();
        outputs.follow(&BTreeSet::from([owner.clone()]), &events, &resyncs);
        let resync = format!("{}/resync", terminal_output_kind(&owner));
        assert!(
            resyncs.lock().unwrap().remove(&resync),
            "joining asks for the screens"
        );

        // More output than the stream holds, before the follower reads any.
        let kind = bmux_plugin::PluginEventKind::from(terminal_output_kind(&owner));
        let content = switchy_uuid::Uuid::from_u128(7);
        for _ in 0..bmux_plugin::DEFAULT_EVENT_BUS_CAPACITY * 2 {
            let frame = TerminalBytes {
                content,
                data: b"x".to_vec(),
            };
            let bytes = bmux_plugin_sdk::encode_service_message(&frame).unwrap();
            events.emit_from_bytes(&kind, &bytes).unwrap();
        }
        let wake = outputs.wake();
        switchy_async::time::timeout(std::time::Duration::from_secs(10), async {
            while !resyncs.lock().unwrap().contains(&resync) {
                wake.notified().await;
            }
        })
        .await
        .expect("the follower asks for a redraw");
    }
}
