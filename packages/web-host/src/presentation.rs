//! Optional neutral prepared-TUI to browser publication bridge.
use std::collections::BTreeMap;
use std::sync::Arc;

use bmux_error::{Context, Result};
use bmux_tui::presentation::PreparedPresentation;
use bmux_web_renderer::BrowserFrame;

use crate::{BinaryPresentation, Resource, SnapshotPublisher, ViewControl};

#[cfg(test)]
#[path = "presentation_tests.rs"]
mod tests;

/// Publishes complete browser representations, retaining only the last accepted frame.
/// Caller metadata lives in `BrowserFrame`; host authentication and sizing are separate.
/// Use one publisher per feed: transport revisions are local, monotonic commit identities.
pub struct BrowserPublisher {
    feed: SnapshotPublisher,
    control: ViewControl,
    revision: u64,
    previous: Option<BrowserFrame>,
}

impl BrowserPublisher {
    #[must_use]
    pub fn new(feed: SnapshotPublisher, control: ViewControl) -> Self {
        Self {
            feed,
            control,
            revision: 0,
            previous: None,
        }
    }

    /// What the viewers subscribed to this feed declared they draw besides cells (see
    /// [`crate::pictures`]). The frame authority applies it to the presentation state it
    /// prepares this feed's frames with, before preparing each frame:
    /// `state.set_picture_capabilities(publisher.picture_capabilities())`. Projected pictures
    /// are then published as native draws beside the fallback cells, for the viewers that
    /// subscribed to presentation version 2; everyone else receives the cells.
    #[must_use]
    pub fn picture_capabilities(&self) -> bmux_tui::native_picture::PictureCapabilities {
        self.control.picture_capabilities()
    }

    /// Projects a prepared frame with explicit caller-owned source identity.
    /// # Errors
    /// Rejects unsupported or over-budget output without advancing committed authority.
    pub fn publish_prepared(
        &mut self,
        generation: &str,
        source_revision: u64,
        prepared: &PreparedPresentation,
    ) -> Result<u64> {
        let frame =
            BrowserFrame::from_prepared_in_generation(generation, source_revision, prepared)
                .context("browser prepared projection rejected");
        match frame {
            Ok(frame) => self.publish_frame(frame),
            Err(error) => {
                self.report_error(Some(&error));
                Err(error)
            }
        }
    }

    /// Commits full bytes, optional exact-predecessor delta and all resources together.
    /// Diagnostic JSON and delta encoding are optional and cannot veto a full frame.
    /// # Errors
    /// Rejection preserves the last complete output and reports bounded stage/details.
    /// A subsequent successful publication clears the status and repairs delivery.
    pub fn publish_frame(&mut self, frame: BrowserFrame) -> Result<u64> {
        let result = self.commit_frame(frame);
        self.report_error(result.as_ref().err());
        result
    }

    fn report_error(&self, error: Option<&bmux_error::Error>) {
        // Both construction and retained status are bounded; no frame data is retained here.
        // Renderer/host errors describe rejection stages, budget counts and contract failures.
        struct BoundedStatus(String);
        impl std::fmt::Write for BoundedStatus {
            fn write_str(&mut self, value: &str) -> std::fmt::Result {
                let remaining = 1024_usize.saturating_sub(self.0.len());
                let end = value
                    .char_indices()
                    .map(|(index, _)| index)
                    .chain(std::iter::once(value.len()))
                    .take_while(|index| *index <= remaining)
                    .last()
                    .unwrap_or(0);
                self.0.push_str(&value[..end]);
                Ok(())
            }
        }
        let status = error.map(|error| {
            let mut status = BoundedStatus(String::new());
            let _ = std::fmt::write(&mut status, format_args!("{error:#}"));
            status.0
        });
        self.control.set_presentation_status(status.as_deref());
    }

    fn commit_frame(&mut self, frame: BrowserFrame) -> Result<u64> {
        bmux_error::ensure!(
            !self.previous.as_ref().is_some_and(|previous| {
                previous.generation() == frame.generation()
                    && frame.revision() <= previous.revision()
            }),
            "browser source revision rejected: revision must advance within its generation"
        );
        let next_revision = self
            .revision
            .checked_add(1)
            .context("browser transport revision exhausted")?;
        let binary = bmux_web_renderer::wire::encode_binary_with_resources(&frame)
            .context("browser full encoding rejected")?;
        let delta = self
            .previous
            .as_ref()
            .filter(|base| {
                base.generation() == frame.generation()
                    && base.buffer().area() == frame.buffer().area()
            })
            .and_then(|base| {
                bmux_web_renderer::wire::encode_delta_with_resources(&frame, base).ok()
            })
            .filter(|bytes| bytes.len() < binary.len())
            .map(|bytes| (self.revision, Arc::<[u8]>::from(bytes)));
        // Versions 2 and 3 for viewers that negotiated native pictures (and their edge cells),
        // only when there are draws: without them their viewers receive the version-1 bytes,
        // which carry none.
        let (pictures, edges) = if frame.native_pictures().is_empty() {
            (None, None)
        } else {
            (
                Some(self.native_representation(
                    &frame,
                    bmux_web_renderer::wire::encode_picture_binary_with_resources,
                    bmux_web_renderer::wire::encode_picture_delta_with_resources,
                )?),
                Some(self.native_representation(
                    &frame,
                    bmux_web_renderer::wire::encode_edge_binary_with_resources,
                    bmux_web_renderer::wire::encode_edge_delta_with_resources,
                )?),
            )
        };
        let resources = bmux_web_renderer::wire::extract_resources(&frame)
            .context("browser resource extraction rejected")?
            .into_iter()
            .map(|resource| {
                let (bytes, mime_type) = match resource.payload {
                    bmux_tui::image::ImagePayload::Png { bytes, .. } => (bytes, "image/png"),
                    bmux_tui::image::ImagePayload::Pixels { bytes, .. } => {
                        (bytes, "application/octet-stream")
                    }
                };
                (
                    resource.id,
                    Resource {
                        bytes,
                        mime_type: mime_type.to_owned(),
                    },
                )
            })
            .collect();
        let json = bmux_web_renderer::encode_json(&frame)
            .ok()
            .map(|json| Arc::<[u8]>::from(json.into_bytes()))
            .filter(|json| !json.is_empty() && json.len() <= self.feed.max_bytes);
        self.publish_encoded(
            frame.generation(),
            next_revision,
            json,
            BinaryPresentation {
                snapshot: binary.into(),
                delta,
            },
            (pictures, edges),
            resources,
        )?;
        self.revision = next_revision;
        self.previous = Some(frame);
        Ok(next_revision)
    }

    /// A native representation of `frame` (a full snapshot, and a delta over the previous
    /// frame when it is smaller) through one wire version's encoders.
    fn native_representation(
        &self,
        frame: &BrowserFrame,
        full: fn(&BrowserFrame) -> Result<Vec<u8>, bmux_web_renderer::DecodeError>,
        delta: fn(&BrowserFrame, &BrowserFrame) -> Result<Vec<u8>, bmux_web_renderer::DecodeError>,
    ) -> Result<BinaryPresentation> {
        let snapshot = full(frame).context("browser picture encoding rejected")?;
        let delta = self
            .previous
            .as_ref()
            .filter(|base| {
                base.generation() == frame.generation()
                    && base.buffer().area() == frame.buffer().area()
            })
            .and_then(|base| delta(frame, base).ok())
            .filter(|bytes| bytes.len() < snapshot.len())
            .map(|bytes| (self.revision, Arc::<[u8]>::from(bytes)));
        Ok(BinaryPresentation {
            snapshot: snapshot.into(),
            delta,
        })
    }

    fn publish_encoded(
        &self,
        generation: &str,
        revision: u64,
        json: Option<Arc<[u8]>>,
        mut binary: BinaryPresentation,
        (mut pictures, mut edges): (Option<BinaryPresentation>, Option<BinaryPresentation>),
        resources: BTreeMap<String, Resource>,
    ) -> Result<()> {
        self.control
            .publish_generation(generation, || {
                let deltas = binary.delta.is_some()
                    || [&pictures, &edges]
                        .iter()
                        .any(|value| value.as_ref().is_some_and(|value| value.delta.is_some()));
                if deltas {
                    if self
                        .feed
                        .publish_edge_representations(
                            revision,
                            json.clone(),
                            binary.clone(),
                            (pictures.clone(), edges.clone()),
                            resources.clone(),
                        )
                        .is_ok()
                    {
                        return Ok(());
                    }
                    // Admission of the optional deltas must not veto the full representations.
                    binary.delta = None;
                    for value in [&mut pictures, &mut edges].into_iter().flatten() {
                        value.delta = None;
                    }
                }
                self.feed.publish_edge_representations(
                    revision,
                    json,
                    binary,
                    (pictures, edges),
                    resources,
                )
            })
            .context("browser atomic publication rejected (generation/full/resources)")
    }
}

#[cfg(test)]
mod retained_delivery_tests {
    use super::*;
    use crate::viewport::Viewport;
    use crate::{ViewportMode, snapshot_feed};
    use bmux_tui::{damage::Damage, geometry::Rect, presentation::PresentationState};

    #[test]
    fn slow_reader_gets_latest_complete_frame_without_advancing_on_stale_source() {
        let (writer, feed) = snapshot_feed(crate::Limits::default().max_snapshot_bytes).unwrap();
        let (viewport, _requests) = Viewport::new(ViewportMode::Observer);
        let control = ViewControl::new(Arc::new(viewport));
        let mut publisher = BrowserPublisher::new(writer, control);
        let state = PresentationState::new(Rect::new(0, 0, 8, 2));
        let prepared = state.prepare(Damage::Full, |_| {}).unwrap();
        for revision in 1..=32 {
            assert_eq!(
                publisher
                    .publish_prepared("owner", revision, &prepared)
                    .unwrap(),
                revision,
            );
        }
        // No receiver reads occurred during the burst. The feed is latest-value,
        // not an output log, and the full bytes remain available for gap repair.
        let latest = feed.receiver.borrow();
        let latest = latest.as_ref().unwrap();
        assert_eq!(latest.revision, 32);
        let decoded = bmux_web_renderer::wire::decode_binary_with_resources(
            &latest.binary.as_ref().unwrap().snapshot,
            None,
            &[],
        )
        .unwrap();
        assert_eq!(decoded.generation(), "owner");
        assert_eq!(decoded.revision(), 32);
        assert_eq!(
            decoded.buffer(),
            publisher.previous.as_ref().unwrap().buffer()
        );
        assert!(publisher.publish_prepared("owner", 31, &prepared).is_err());
        assert_eq!(publisher.revision, 32);
        assert_eq!(feed.receiver.borrow().as_ref().unwrap().revision, 32);
    }
}
