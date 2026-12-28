//! Presentation streams of plugins that do not run inside the attach client.
//!
//! A plugin that publishes a presentation stream (`<plugin id>/presentation-stream`,
//! declared with `stream` delivery) sends ordered [`PresentationFrame`]s: a
//! whole presentation, then only what changed. This companion applies them to
//! the attach view's registries under the plugin's own id. It starts from a
//! snapshot: when it joins, and whenever a frame does not follow the last one
//! it applied (the publisher restarted, or frames were lost), it asks the
//! plugin for one (on `<stream>/resync`) and ignores changes until it arrives.
//!
//! The request carries this client's hello (version 2, and what its presenter draws besides
//! cells; the attach loop fills it in when it sends the request). A stream may then carry
//! picture draws beside their fallback cells, each picture's cells once: [`StreamPictures`]
//! keeps them by identity between snapshots and hands every draw its picture before it is
//! applied.

use std::collections::{BTreeMap, BTreeSet};
use switchy_thread::sync::{Arc, Mutex};

use bmux_plugin::AttachPresentationResources;
use bmux_plugin::surface::{
    MAX_STREAM_PICTURE_CELLS, MAX_STREAM_PICTURES, PluginSurfacePublication, PresentationFrame,
    PresentationFrameBody, PresentationStreamHello, is_presentation_resync_kind,
    presentation_resync_kind, presentation_stream_kind, publication_picture_draws,
    surface_picture_draws,
};
use bmux_presentation_scene::picture::{PictureDraw, PictureId, ScenePicture};
use bmux_tui::native_picture::PictureCapabilities;

use super::published_presentations::{Endpoints, Registries, apply, apply_changes};

/// Resync requests waiting for the attach loop to send them to the server: the event kinds to
/// publish on (with the view's hello for a presentation stream, see [`StreamHellos`]; empty
/// for any other).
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

/// The pictures one stream sent since its last snapshot, by identity: a draw that names its
/// picture only gets it from here. Bounded by [`MAX_STREAM_PICTURES`] and
/// [`MAX_STREAM_PICTURE_CELLS`], which a producer never passes.
#[derive(Debug, Default)]
pub struct StreamPictures {
    pictures: BTreeMap<PictureId, Arc<ScenePicture>>,
    cells: usize,
}

impl StreamPictures {
    /// Start again from `surfaces`, a snapshot's, which carry every picture they draw.
    ///
    /// # Errors
    /// A draw that does not carry its picture, or too many pictures.
    pub fn snapshot(
        &mut self,
        surfaces: &mut [bmux_plugin::surface::PluginSurface],
    ) -> Result<(), &'static str> {
        self.pictures.clear();
        self.cells = 0;
        self.resolve(surface_picture_draws(surfaces))
    }

    /// Take in the pictures `publication` carries and hand its other draws theirs.
    ///
    /// # Errors
    /// A draw naming a picture this stream never sent, or too many pictures.
    pub fn changes(
        &mut self,
        publication: &mut PluginSurfacePublication,
    ) -> Result<(), &'static str> {
        self.resolve(publication_picture_draws(publication))
    }

    fn resolve<'a>(
        &mut self,
        draws: impl Iterator<Item = &'a mut PictureDraw>,
    ) -> Result<(), &'static str> {
        for draw in draws {
            match &draw.picture {
                Some(picture) => {
                    if let Some(previous) = self.pictures.insert(draw.id, Arc::clone(picture)) {
                        self.cells = self.cells.saturating_sub(previous.cells.len());
                    }
                    self.cells = self.cells.saturating_add(picture.cells.len());
                }
                None => {
                    draw.picture = Some(Arc::clone(
                        self.pictures
                            .get(&draw.id)
                            .ok_or("a picture draw names an unknown picture")?,
                    ));
                }
            }
            if self.pictures.len() > MAX_STREAM_PICTURES || self.cells > MAX_STREAM_PICTURE_CELLS {
                return Err("too many pictures outstanding");
            }
        }
        Ok(())
    }
}

/// Follows the presentation streams of every installed plugin that has one.
pub struct PublishedStreams {
    owners: Vec<String>,
    /// The resync request kinds of the streams followed.
    resyncs: Vec<String>,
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
        let mut resync_kinds = Vec::new();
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
            let registries = registries.clone();
            let endpoints = endpoints.clone();
            let resyncs = resyncs.clone();
            resync_kinds.push(resync.clone());
            let mut follower = StreamFollower::new(owner.clone());
            tasks.push(switchy_async::task::spawn(async move {
                loop {
                    let outcome = match frames.recv().await {
                        Ok(bytes) => follower.receive(&bytes.0, &registries, &endpoints),
                        // Frames were lost: start again from a snapshot.
                        Err(switchy_async::sync::broadcast::error::RecvError::Lagged(_)) => {
                            follower.lost()
                        }
                        Err(switchy_async::sync::broadcast::error::RecvError::Closed) => return,
                    };
                    if outcome == Followed::Resync {
                        request(&resyncs, &resync);
                    }
                }
            }));
        }
        Self {
            owners: plugin_ids.to_vec(),
            resyncs: resync_kinds,
            tasks,
            registries: registries.clone(),
            endpoints,
        }
    }
}

impl PublishedStreams {
    /// The resync request kinds of the streams it follows, for [`StreamHellos::follow`].
    #[must_use]
    pub fn resync_kinds(&self) -> &[String] {
        &self.resyncs
    }
}

/// What a follower does after a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Followed {
    /// Applied, or ignored while waiting for a snapshot.
    Kept,
    /// It must start again: ask the plugin for a snapshot.
    Resync,
}

/// One presentation stream, followed: where it is and the pictures it sent.
pub struct StreamFollower {
    owner: String,
    position: Position,
    pictures: StreamPictures,
}

impl StreamFollower {
    #[must_use]
    pub fn new(owner: String) -> Self {
        Self {
            owner,
            position: Position::default(),
            pictures: StreamPictures::default(),
        }
    }

    /// Frames were lost.
    pub fn lost(&mut self) -> Followed {
        self.position = Position::default();
        Followed::Resync
    }

    /// Apply the frame `bytes` (its pictures resolved first) to `registries`.
    pub fn receive(
        &mut self,
        bytes: &[u8],
        registries: &Registries,
        endpoints: &Endpoints,
    ) -> Followed {
        let owner = self.owner.as_str();
        let frame = match bmux_plugin_sdk::decode_service_message::<PresentationFrame>(bytes) {
            Ok(frame) => frame,
            Err(error) => {
                switchy_log::warn!(%owner, %error, "malformed presentation frame");
                return Followed::Kept;
            }
        };
        if !self.position.accepts(&frame) {
            if self.position.applied.is_some() {
                return self.lost();
            }
            return Followed::Kept;
        }
        let pictures = &mut self.pictures;
        let result = match frame.body {
            PresentationFrameBody::Snapshot(mut presentation) => pictures
                .snapshot(&mut presentation.surfaces)
                .map_err(str::to_owned)
                .and_then(|()| apply(owner, presentation, registries, endpoints)),
            PresentationFrameBody::Changes {
                layouts,
                mut publication,
            } => pictures
                .changes(&mut publication)
                .map_err(str::to_owned)
                .and_then(|()| apply_changes(owner, layouts, publication, registries, endpoints)),
        };
        match result {
            Ok(()) => {
                self.position.applied = Some((frame.epoch, frame.sequence));
                Followed::Kept
            }
            Err(error) => {
                switchy_log::warn!(%owner, %error, "rejected presentation frame; resyncing");
                self.lost()
            }
        }
    }
}

/// The hello a view's presentation streams were last asked with: when what its presenter draws
/// changes (a browser viewer joined an attach that had none), every stream is asked again, so
/// it publishes for the new hello.
#[derive(Debug, Default)]
pub struct StreamHellos {
    /// The resync request kinds of the presentation streams followed.
    streams: Vec<String>,
    /// What the hello last sent declared.
    said: Option<PictureCapabilities>,
}

impl StreamHellos {
    /// Ask these streams again when the declaration changes.
    pub fn follow(&mut self, resync_kinds: &[String]) {
        self.streams = resync_kinds.to_vec();
    }

    /// The requests to send now, each with its payload: `pending`'s, and every followed
    /// stream's when `capabilities` differ from what the last hello said. A presentation
    /// stream's request carries the hello for `capabilities`; any other request is empty.
    pub fn requests(
        &mut self,
        mut pending: BTreeSet<String>,
        capabilities: PictureCapabilities,
    ) -> Vec<(String, Vec<u8>)> {
        if self.said != Some(capabilities) {
            if self.said.is_some() {
                pending.extend(self.streams.iter().cloned());
            }
            self.said = Some(capabilities);
        }
        let hello = PresentationStreamHello::new(capabilities).encode();
        pending
            .into_iter()
            .map(|kind| {
                let payload = if is_presentation_resync_kind(&kind) {
                    hello.clone()
                } else {
                    Vec::new()
                };
                (kind, payload)
            })
            .collect()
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
