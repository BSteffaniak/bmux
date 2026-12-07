//! Presentation streams of plugins that do not run inside the attach client.
//!
//! A plugin that publishes a presentation stream (`<plugin id>/presentation-stream`,
//! declared with `stream` delivery) sends ordered [`PresentationFrame`]s: a
//! whole presentation, then only what changed. This companion applies them to
//! the attach view's registries under the plugin's own id. It starts from a
//! snapshot: when it joins, and whenever a frame does not follow the last one
//! it applied (the publisher restarted, or frames were lost), it asks the
//! plugin for one (on `<stream>/resync`) and ignores changes until it arrives.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use bmux_plugin::AttachPresentationResources;
use bmux_plugin::surface::{
    PresentationFrame, PresentationFrameBody, presentation_resync_kind, presentation_stream_kind,
};

use super::published_presentations::{Endpoints, Registries, apply, apply_changes};

/// Resync requests waiting for the attach loop to send them to the server:
/// the event kinds to publish an empty payload on.
pub type ResyncRequests = Arc<Mutex<BTreeSet<String>>>;

/// Where a stream is: the frame it applied last, or waiting for a snapshot.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Position {
    /// `(epoch, sequence)` of the last frame applied, once a snapshot was.
    applied: Option<(u64, u64)>,
}

impl Position {
    /// Whether `frame` can be applied: a snapshot always, changes only right
    /// after the frame applied last.
    fn accepts(self, frame: &PresentationFrame) -> bool {
        match frame.body {
            PresentationFrameBody::Snapshot(_) => true,
            PresentationFrameBody::Changes { .. } => {
                self.applied == Some((frame.epoch, frame.sequence.saturating_sub(1)))
                    && frame.sequence > 0
            }
        }
    }
}

/// Follows the presentation streams of every installed plugin that has one.
pub struct PublishedStreams {
    owners: Vec<String>,
    tasks: Vec<switchy_async::task::JoinHandle<()>>,
    registries: Registries,
    endpoints: Endpoints,
}

impl PublishedStreams {
    /// Follow the presentation stream of each of `plugin_ids`, asking for
    /// snapshots through `resyncs`.
    #[must_use]
    pub fn install(
        plugin_ids: &[String],
        resources: &AttachPresentationResources,
        registries: &Registries,
        resyncs: &ResyncRequests,
    ) -> Self {
        let endpoints: Endpoints = Arc::default();
        let mut tasks = Vec::new();
        for owner in plugin_ids {
            let kind = bmux_plugin::PluginEventKind::from(presentation_stream_kind(owner));
            if let Err(error) = resources.events.register_bytes_channel(kind.clone()) {
                switchy_log::warn!(%owner, %error, "cannot follow presentation stream");
                continue;
            }
            let Ok(mut frames) = resources
                .events
                .subscribe::<bmux_plugin_sdk::EventBytes>(&kind)
            else {
                continue;
            };
            let resync = presentation_resync_kind(owner);
            request(resyncs, &resync);
            let owner = owner.clone();
            let registries = registries.clone();
            let endpoints = endpoints.clone();
            let resyncs = resyncs.clone();
            tasks.push(switchy_async::task::spawn(async move {
                let mut position = Position::default();
                loop {
                    let bytes = match frames.recv().await {
                        Ok(bytes) => bytes,
                        // Frames were lost: start again from a snapshot.
                        Err(switchy_async::sync::broadcast::error::RecvError::Lagged(_)) => {
                            position = Position::default();
                            request(&resyncs, &resync);
                            continue;
                        }
                        Err(switchy_async::sync::broadcast::error::RecvError::Closed) => return,
                    };
                    let frame = match bmux_plugin_sdk::decode_service_message::<PresentationFrame>(
                        &bytes.0,
                    ) {
                        Ok(frame) => frame,
                        Err(error) => {
                            switchy_log::warn!(%owner, %error, "malformed presentation frame");
                            continue;
                        }
                    };
                    if !position.accepts(&frame) {
                        if position.applied.is_some() {
                            position = Position::default();
                            request(&resyncs, &resync);
                        }
                        continue;
                    }
                    let result = match frame.body {
                        PresentationFrameBody::Snapshot(presentation) => {
                            apply(&owner, presentation, &registries, &endpoints)
                        }
                        PresentationFrameBody::Changes {
                            layouts,
                            publication,
                        } => apply_changes(&owner, layouts, publication, &registries, &endpoints),
                    };
                    match result {
                        Ok(()) => position.applied = Some((frame.epoch, frame.sequence)),
                        Err(error) => {
                            switchy_log::warn!(%owner, %error, "rejected presentation frame; resyncing");
                            position = Position::default();
                            request(&resyncs, &resync);
                        }
                    }
                }
            }));
        }
        Self {
            owners: plugin_ids.to_vec(),
            tasks,
            registries: registries.clone(),
            endpoints,
        }
    }
}

fn request(resyncs: &ResyncRequests, kind: &str) {
    if let Ok(mut pending) = resyncs.lock() {
        pending.insert(kind.to_owned());
    }
}

impl Drop for PublishedStreams {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
        for owner in &self.owners {
            self.registries.layouts.remove_owner(owner);
            self.registries.surfaces.remove_owner(owner);
        }
        super::published_presentations::forget_allocations(&self.owners, &self.registries);
        if let Ok(endpoints) = self.endpoints.lock() {
            for endpoint in endpoints.values().flatten() {
                self.registries.input.remove(endpoint);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_plugin::surface::{PluginSurfacePublication, PublishedPresentation};

    fn frame(epoch: u64, sequence: u64, snapshot: bool) -> PresentationFrame {
        PresentationFrame {
            epoch,
            sequence,
            body: if snapshot {
                PresentationFrameBody::Snapshot(PublishedPresentation::default())
            } else {
                PresentationFrameBody::Changes {
                    layouts: None,
                    publication: PluginSurfacePublication::default(),
                }
            },
        }
    }

    #[test]
    fn changes_apply_only_right_after_the_frame_applied_last() {
        let waiting = Position::default();
        assert!(!waiting.accepts(&frame(1, 2, false)));
        assert!(waiting.accepts(&frame(1, 5, true)));
        let at = Position {
            applied: Some((1, 5)),
        };
        assert!(at.accepts(&frame(1, 6, false)));
        assert!(!at.accepts(&frame(1, 7, false)), "a lost frame");
        assert!(!at.accepts(&frame(2, 6, false)), "a restarted publisher");
        assert!(at.accepts(&frame(2, 1, true)));
    }
}
