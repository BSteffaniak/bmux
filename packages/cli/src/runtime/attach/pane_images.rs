//! Pane images as image placements of the attach frame.
//!
//! Each image a pane shows (its live images, or its scrollback window's) becomes placements of
//! the frame the client presents: decoded once into a shared payload, placed at its cells in the
//! pane's content, and split into the strips that stay visible around surfaces drawn over it.
//! The frame's image scene is then the one source of what images show: the presenter's image
//! compositor writes it for the host, and observers mirror it.

#[cfg(any(
    feature = "image-sixel",
    feature = "image-kitty",
    feature = "image-iterm2"
))]
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

#[cfg(any(
    feature = "image-sixel",
    feature = "image-kitty",
    feature = "image-iterm2"
))]
use bmux_attach_image_protocol::{AttachImageProtocol, AttachPaneImage, CompressionId};
#[cfg(any(
    feature = "image-sixel",
    feature = "image-kitty",
    feature = "image-iterm2"
))]
use bmux_attach_pipeline::projection_images::CheckedPayload;
#[cfg(any(
    feature = "image-sixel",
    feature = "image-kitty",
    feature = "image-iterm2"
))]
use bmux_tui::geometry::Rect;
#[cfg(any(
    feature = "image-sixel",
    feature = "image-kitty",
    feature = "image-iterm2"
))]
use bmux_tui::image::{ImagePayload, ImagePlacement};
#[cfg(any(
    feature = "image-sixel",
    feature = "image-kitty",
    feature = "image-iterm2"
))]
use switchy_async::sync::Notify;
use switchy_uuid::Uuid;

/// The prefix of every pane image's key: `pane:<surface id>:`, so a surface's pane images can be
/// told apart from other images in the scene.
pub(super) fn surface_key_prefix(surface: Uuid) -> String {
    format!("pane:{surface}:")
}

/// Most bytes of pane image payloads one frame places.
#[cfg(any(
    feature = "image-sixel",
    feature = "image-kitty",
    feature = "image-iterm2"
))]
const MAX_FRAME_PAYLOAD_BYTES: usize = 8 * 1024 * 1024;
/// Most pane image placements one frame holds.
#[cfg(any(
    feature = "image-sixel",
    feature = "image-kitty",
    feature = "image-iterm2"
))]
const MAX_FRAME_PLACEMENTS: usize = 4096;

#[cfg(any(
    feature = "image-sixel",
    feature = "image-kitty",
    feature = "image-iterm2"
))]
/// Larger images are decoded by a background task: on the task that draws frames and forwards keys
/// they would hold both up.
const MAX_BYTES_AT_ONCE: usize = 64 * 1024;
#[cfg(any(
    feature = "image-sixel",
    feature = "image-kitty",
    feature = "image-iterm2"
))]
const MAX_PIXELS_AT_ONCE: u64 = 512 * 512;
#[cfg(any(
    feature = "image-sixel",
    feature = "image-kitty",
    feature = "image-iterm2"
))]
/// Most images decoded at the same time in the background.
const MAX_DECODING: usize = 4;
#[cfg(any(
    feature = "image-sixel",
    feature = "image-kitty",
    feature = "image-iterm2"
))]
/// Most pixels decoded at the same time in the background, 64 MiB of them; one image alone may
/// have more.
const MAX_DECODING_PIXELS: u64 = 16 * 1024 * 1024;
#[cfg(any(
    feature = "image-sixel",
    feature = "image-kitty",
    feature = "image-iterm2"
))]
/// Most bytes kept for images no frame places at the moment.
const MAX_IDLE_BYTES: usize = 32 * 1024 * 1024;

#[cfg(any(
    feature = "image-sixel",
    feature = "image-kitty",
    feature = "image-iterm2"
))]
/// A pane image's bytes and what they were decoded to.
struct Payload {
    id: u64,
    protocol: AttachImageProtocol,
    compression: CompressionId,
    pixels: (u32, u32),
    /// The protocol bytes decoded. The same allocation is the same image; other bytes are matched
    /// by their content.
    raw: Arc<[u8]>,
    /// `None` while a task decodes it, or it waits for one.
    checked: Option<Result<CheckedPayload, String>>,
    /// The image, while it waits for others to be decoded first.
    waiting: Option<AttachPaneImage>,
    /// The panes a frame left it out of while it was being decoded.
    awaited_by: Vec<Uuid>,
    /// The frame that last looked for it.
    frame: u64,
}

#[cfg(any(
    feature = "image-sixel",
    feature = "image-kitty",
    feature = "image-iterm2"
))]
impl Payload {
    fn is_of(&self, image: &AttachPaneImage) -> bool {
        self.protocol == image.protocol
            && self.compression == image.compression
            && self.pixels == (image.pixel_width, image.pixel_height)
            && (Arc::ptr_eq(&self.raw, &image.raw_data) || *self.raw == *image.raw_data)
    }

    fn size(&self) -> usize {
        let checked = self.checked.as_ref().and_then(|it| it.as_ref().ok());
        // A Kitty image's payload is its protocol bytes.
        self.raw.len()
            + checked
                .filter(|_| self.protocol != AttachImageProtocol::KittyGraphics)
                .map_or(0, CheckedPayload::len)
    }
}

#[cfg(any(
    feature = "image-sixel",
    feature = "image-kitty",
    feature = "image-iterm2"
))]
/// An image a pane shows whose content is not here yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AwaitedImage {
    pub id: u64,
    cells: Cells,
}

#[cfg(any(
    feature = "image-sixel",
    feature = "image-kitty",
    feature = "image-iterm2"
))]
/// Row, column, rows and columns of an image in its pane.
type Cells = [u16; 4];

#[cfg(any(
    feature = "image-sixel",
    feature = "image-kitty",
    feature = "image-iterm2"
))]
impl AwaitedImage {
    pub(super) const fn of(
        image: &bmux_pane_runtime_plugin_api::attach_image_contents_v1::PaneImage,
    ) -> Self {
        Self {
            id: image.id,
            cells: [
                image.position_row,
                image.position_col,
                image.cell_rows,
                image.cell_cols,
            ],
        }
    }
}

#[cfg(any(
    feature = "image-sixel",
    feature = "image-kitty",
    feature = "image-iterm2"
))]
const fn cells(image: &AttachPaneImage) -> Cells {
    [
        image.position_row,
        image.position_col,
        image.cell_rows,
        image.cell_cols,
    ]
}

#[cfg(any(
    feature = "image-sixel",
    feature = "image-kitty",
    feature = "image-iterm2"
))]
/// The [`Payload::id`] a background task decoded, and what it is.
type Decoded = (u64, Result<CheckedPayload, String>);

#[cfg(any(
    feature = "image-sixel",
    feature = "image-kitty",
    feature = "image-iterm2"
))]
/// One background task's report, made whether or not decoding ends well.
struct Report {
    id: u64,
    checked: Option<Result<CheckedPayload, String>>,
    decoded: Arc<switchy_thread::sync::Mutex<Vec<Decoded>>>,
    ready: Arc<Notify>,
}

#[cfg(any(
    feature = "image-sixel",
    feature = "image-kitty",
    feature = "image-iterm2"
))]
impl Report {
    /// Hand over what decoding came to; dropping it unfinished says that it ended early.
    fn finish(mut self, checked: Result<CheckedPayload, String>) {
        self.checked = Some(checked);
    }
}

#[cfg(any(
    feature = "image-sixel",
    feature = "image-kitty",
    feature = "image-iterm2"
))]
impl Drop for Report {
    fn drop(&mut self) {
        let checked = self.checked.take();
        self.decoded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((
                self.id,
                checked.unwrap_or_else(|| Err("image decoding ended early".into())),
            ));
        self.ready.notify_one();
    }
}

#[cfg(any(
    feature = "image-sixel",
    feature = "image-kitty",
    feature = "image-iterm2"
))]
/// The payloads of pane images, each decoded once however many frames place it, and kept for a
/// while after the last one.
#[derive(Default)]
pub struct PaneImagePayloads {
    payloads: Vec<Payload>,
    /// The images the last frame placed for each surface, lowest first, and of which run of the
    /// pane's program.
    placed: BTreeMap<Uuid, (Uuid, Vec<AttachPaneImage>)>,
    /// The panes in which it placed one for another that could not be placed yet.
    stood_in: BTreeSet<Uuid>,
    frame: u64,
    next_id: u64,
    /// The payloads being decoded, and their pixels.
    decoding: Vec<(u64, u64)>,
    decoded: Arc<switchy_thread::sync::Mutex<Vec<Decoded>>>,
    ready: Arc<Notify>,
}

#[cfg(any(
    feature = "image-sixel",
    feature = "image-kitty",
    feature = "image-iterm2"
))]
impl PaneImagePayloads {
    /// The placements of every pane image the frame shows, in surface order.
    ///
    /// An image still being fetched or decoded is left out, and what the last frame placed in
    /// its cells is placed again if the pane no longer has it: [`Self::ready`] is notified once
    /// a decoded one can be placed. Left out is also one that cannot be decoded, or that would
    /// take the frame past its image budget (which is logged); the frame shows the rest.
    pub(super) fn placements(
        &mut self,
        view: &super::state::AttachViewState,
        layout: &bmux_client::AttachLayoutState,
        area: Rect,
    ) -> Vec<ImagePlacement> {
        self.take_decoded();
        self.frame += 1;
        let mut placements = Vec::new();
        let mut bytes = 0_usize;
        let mut last_placed = std::mem::take(&mut self.placed);
        self.stood_in.clear();
        for surface in &layout.scene.surfaces {
            let Some(pane) = surface.pane_id else {
                continue;
            };
            if !surface.visible {
                continue;
            }
            let content = Rect::new(
                surface.content_rect.x,
                surface.content_rect.y,
                surface.content_rect.w,
                surface.content_rect.h,
            );
            let incarnation = view
                .image_execution_incarnations
                .get(&pane)
                .copied()
                .unwrap_or(Uuid::nil());
            let last = last_placed
                .remove(&surface.id)
                .filter(|(of, _)| *of == incarnation)
                .map_or_else(Vec::new, |(_, images)| images);
            for image in &self.at_hand(view, pane, last) {
                let Some(payload) = self.payload(pane, image) else {
                    continue;
                };
                let destination = Rect::new(
                    content.x.saturating_add(image.position_col),
                    content.y.saturating_add(image.position_row),
                    image.cell_cols,
                    image.cell_rows,
                );
                let key = format!(
                    "{}{pane}:{incarnation}:{}",
                    surface_key_prefix(surface.id),
                    image.id
                );
                let strips = bmux_attach_pipeline::projection_images::visible_image_strips(
                    &key,
                    payload,
                    destination,
                    content.intersection(area),
                    |x, y| {
                        view.retained_compositor
                            .point_visible_from(surface.id, x, y)
                    },
                );
                let strips = match strips {
                    Ok(strips) => strips,
                    Err(error) => {
                        switchy_log::warn!(%pane, image = image.id, %error, "pane image not shown");
                        continue;
                    }
                };
                let size = payload.len().saturating_mul(strips.len());
                if bytes.saturating_add(size) > MAX_FRAME_PAYLOAD_BYTES
                    || placements.len() + strips.len() > MAX_FRAME_PLACEMENTS
                {
                    switchy_log::warn!(%pane, image = image.id, "pane image budget exceeded");
                    continue;
                }
                bytes += size;
                placements.extend(strips);
                let placed = self.placed.entry(surface.id);
                let (_, placed) = placed.or_insert_with(|| (incarnation, Vec::new()));
                placed.push(image.clone());
            }
        }
        self.drop_idle();
        placements
    }

    /// The images of `pane` that can be placed, lowest first. For each that cannot be yet, one of
    /// `last` in the same cells that the pane no longer has stands in.
    fn at_hand(
        &mut self,
        view: &super::state::AttachViewState,
        pane: Uuid,
        mut last: Vec<AttachPaneImage>,
    ) -> Vec<AttachPaneImage> {
        let images = view.presented_images(pane);
        let order: Vec<_> = last.iter().map(|image| image.id).collect();
        let order = |image: &AttachPaneImage| order.iter().position(|id| *id == image.id);
        last.retain(|shown| {
            !(images.iter())
                .any(|image| image.id == shown.id && Arc::ptr_eq(&image.raw_data, &shown.raw_data))
        });
        let mut at_hand = Vec::with_capacity(images.len());
        for image in images {
            if !self.is_pending(pane, image) {
                at_hand.push(image.clone());
            } else if let Some(stand_in) = take_topmost(&mut last, cells(image)) {
                at_hand.push(stand_in);
                self.stood_in.insert(pane);
            }
        }
        if !view.scrollback_active_for(pane) {
            for image in view.awaited_images.get(&pane).into_iter().flatten() {
                if let Some(stand_in) = take_topmost(&mut last, image.cells) {
                    // Below what was above it.
                    let above = at_hand.iter().position(|it| order(it) > order(&stand_in));
                    at_hand.insert(above.unwrap_or(at_hand.len()), stand_in);
                    self.stood_in.insert(pane);
                }
            }
        }
        at_hand
    }

    /// Whether the last frame placed an image in `pane` for one it could not place yet.
    pub(super) fn stood_in(&self, pane: Uuid) -> bool {
        self.stood_in.contains(&pane)
    }

    /// Whether `image`, shown in `pane`, is still being decoded.
    fn is_pending(&mut self, pane: Uuid, image: &AttachPaneImage) -> bool {
        self.payload(pane, image).is_none()
            && self
                .payloads
                .iter()
                .any(|payload| payload.checked.is_none() && payload.is_of(image))
    }

    /// Notified when an image that a frame left out can be placed.
    pub(super) fn ready(&self) -> Arc<Notify> {
        Arc::clone(&self.ready)
    }

    /// Take in what the background tasks decoded, and return the panes frames left it out of.
    pub(super) fn take_decoded(&mut self) -> Vec<Uuid> {
        let decoded = std::mem::take(
            &mut *self
                .decoded
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let mut panes = Vec::new();
        for (id, checked) in decoded {
            self.decoding.retain(|(decoding, _)| *decoding != id);
            let payload = self.payloads.iter_mut().find(|payload| payload.id == id);
            if let Some(payload) = payload {
                log_failure(&checked);
                payload.checked = Some(checked);
                panes.append(&mut payload.awaited_by);
            }
        }
        self.decode_waiting();
        panes
    }

    /// Start decoding images that wait, as many as may be decoded at the same time.
    fn decode_waiting(&mut self) {
        for payload in &mut self.payloads {
            let Some(image) = payload.waiting.take() else {
                continue;
            };
            let pixels = u64::from(image.pixel_width) * u64::from(image.pixel_height);
            let sum: u64 = self.decoding.iter().map(|(_, pixels)| pixels).sum();
            if self.decoding.len() >= MAX_DECODING
                || (sum > 0 && sum.saturating_add(pixels) > MAX_DECODING_PIXELS)
            {
                payload.waiting = Some(image);
                break;
            }
            self.decoding.push((payload.id, pixels));
            let report = Report {
                id: payload.id,
                checked: None,
                decoded: Arc::clone(&self.decoded),
                ready: Arc::clone(&self.ready),
            };
            switchy_async::task::spawn_blocking(move || {
                report.finish(checked_payload(&image));
            });
        }
    }

    /// The payload of `image`, shown in `pane`, unless it is still being decoded or cannot be.
    fn payload(&mut self, pane: Uuid, image: &AttachPaneImage) -> Option<&CheckedPayload> {
        let known = self
            .payloads
            .iter()
            .position(|payload| Arc::ptr_eq(&payload.raw, &image.raw_data) && payload.is_of(image))
            .or_else(|| {
                self.payloads
                    .iter()
                    .position(|payload| payload.is_of(image))
            });
        let index = known.unwrap_or_else(|| {
            let id = self.next_id;
            self.next_id += 1;
            let pixels = u64::from(image.pixel_width) * u64::from(image.pixel_height);
            let at_once = image.raw_data.len() <= MAX_BYTES_AT_ONCE && pixels <= MAX_PIXELS_AT_ONCE;
            let checked = at_once.then(|| checked_payload(image));
            if let Some(checked) = &checked {
                log_failure(checked);
            }
            self.payloads.push(Payload {
                id,
                protocol: image.protocol,
                compression: image.compression,
                pixels: (image.pixel_width, image.pixel_height),
                raw: Arc::clone(&image.raw_data),
                checked,
                waiting: (!at_once).then(|| image.clone()),
                awaited_by: Vec::new(),
                frame: self.frame,
            });
            if !at_once {
                self.decode_waiting();
            }
            self.payloads.len() - 1
        });
        let payload = &mut self.payloads[index];
        payload.frame = self.frame;
        if payload.checked.is_none() && !payload.awaited_by.contains(&pane) {
            payload.awaited_by.push(pane);
        }
        payload.checked.as_ref()?.as_ref().ok()
    }

    /// Forget images no frame placed for longest, past [`MAX_IDLE_BYTES`] of them, and those this
    /// frame did not look for that still wait to be decoded, such as an animation's picture before
    /// the present one.
    fn drop_idle(&mut self) {
        let frame = self.frame;
        self.payloads
            .retain(|payload| payload.waiting.is_none() || payload.frame == frame);
        let mut idle: Vec<_> = self
            .payloads
            .iter()
            .filter(|payload| payload.frame != self.frame)
            .map(|payload| (payload.frame, payload.size()))
            .collect();
        idle.sort_unstable_by(|a, b| b.cmp(a));
        let mut kept = 0_usize;
        let dropped = idle.into_iter().find_map(|(frame, size)| {
            kept = kept.saturating_add(size);
            (kept > MAX_IDLE_BYTES).then_some(frame)
        });
        if let Some(dropped) = dropped {
            self.payloads.retain(|payload| payload.frame > dropped);
        }
    }
}

#[cfg(any(
    feature = "image-sixel",
    feature = "image-kitty",
    feature = "image-iterm2"
))]
/// Take the topmost of `images` that is in `at`.
fn take_topmost(images: &mut Vec<AttachPaneImage>, at: Cells) -> Option<AttachPaneImage> {
    let index = images.iter().rposition(|image| cells(image) == at)?;
    Some(images.remove(index))
}

#[cfg(any(
    feature = "image-sixel",
    feature = "image-kitty",
    feature = "image-iterm2"
))]
fn log_failure(checked: &Result<CheckedPayload, String>) {
    if let Err(error) = checked {
        switchy_log::warn!(%error, "pane image not shown");
    }
}

#[cfg(any(
    feature = "image-sixel",
    feature = "image-kitty",
    feature = "image-iterm2"
))]
fn checked_payload(image: &AttachPaneImage) -> Result<CheckedPayload, String> {
    CheckedPayload::new(image_payload(image)?)
}

/// Decode a pane image's protocol bytes into a payload any host or observer can show, within
/// the attach client's budgets.
///
/// # Errors
/// Returns why the image cannot be decoded: over budget, malformed, or of a protocol this build
/// does not decode.
#[cfg(any(
    feature = "image-sixel",
    feature = "image-kitty",
    feature = "image-iterm2"
))]
pub(super) fn image_payload(image: &AttachPaneImage) -> Result<ImagePayload, String> {
    if image.raw_data.len() > 16 * 1024 * 1024 {
        return Err("encoded image budget exceeded".into());
    }
    if image.protocol == AttachImageProtocol::Sixel
        && u64::from(image.pixel_width) * u64::from(image.pixel_height)
            > bmux_attach_pipeline::projection_images::MAX_IMAGE_PIXELS
    {
        return Err("sixel pixel budget exceeded".into());
    }
    if image.protocol == AttachImageProtocol::KittyGraphics
        && image.compression == CompressionId::None
        && !image.raw_data.is_empty()
    {
        // The image file itself, shared rather than copied.
        return Ok(ImagePayload::Png {
            bytes: Arc::clone(&image.raw_data),
            width: image.pixel_width,
            height: image.pixel_height,
        });
    }
    bmux_image::tui::pane_image_payload(&bmux_image::PaneImage::from(image)).map_err(Into::into)
}

#[cfg(all(
    test,
    any(
        feature = "image-sixel",
        feature = "image-kitty",
        feature = "image-iterm2"
    )
))]
mod tests {
    use super::{MAX_BYTES_AT_ONCE, MAX_DECODING, MAX_DECODING_PIXELS, PaneImagePayloads};
    use bmux_attach_image_protocol::{AttachImageProtocol, AttachPaneImage, CompressionId};
    use bmux_tui::image::ImagePayload;
    use std::sync::Arc;
    use switchy_uuid::Uuid;

    /// A Kitty image of noise, which PNG cannot make smaller.
    fn image(side: u32, seed: u32) -> AttachPaneImage {
        let mut value = seed;
        let pixels: Vec<u8> = (0..side * side * 4)
            .map(|_| {
                value = value.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                value.to_be_bytes()[0]
            })
            .collect();
        AttachPaneImage {
            id: 1,
            protocol: AttachImageProtocol::KittyGraphics,
            raw_data: bmux_raster::encode_png(side, side, 4, &pixels)
                .unwrap()
                .into(),
            compression: CompressionId::None,
            position_row: 0,
            position_col: 0,
            cell_rows: 1,
            cell_cols: 1,
            pixel_width: side,
            pixel_height: side,
        }
    }

    /// An image is decoded once however many frames place it: they share its bytes.
    #[test]
    fn a_small_image_is_decoded_once_and_shared() {
        let mut payloads = PaneImagePayloads::default();
        let first = image(4, 1);
        for _ in 0..3 {
            let payload = payloads.payload(Uuid::nil(), &first).unwrap().payload();
            let ImagePayload::Png { bytes, .. } = payload else {
                panic!("Kitty images are PNG payloads");
            };
            assert!(Arc::ptr_eq(bytes, &first.raw_data));
        }
        assert_eq!(payloads.payloads.len(), 1);
        // The same bytes fetched again, and other bytes under the same id.
        let again = AttachPaneImage {
            raw_data: first.raw_data.to_vec().into(),
            ..first
        };
        assert!(payloads.payload(Uuid::nil(), &again).is_some());
        assert_eq!(payloads.payloads.len(), 1);
        let other = image(4, 2);
        let payload = payloads.payload(Uuid::nil(), &other).unwrap().payload();
        assert!(
            matches!(payload, ImagePayload::Png { bytes, .. } if Arc::ptr_eq(bytes, &other.raw_data))
        );
    }

    /// A large image is left out until a background task has decoded it, and a broken one is
    /// tried once.
    #[switchy_async::test]
    async fn a_large_image_is_decoded_in_the_background_once() {
        let mut payloads = PaneImagePayloads::default();
        let pane = Uuid::from_u128(7);
        let mut broken = image(256, 1);
        broken.pixel_width = 255;
        for (image, shows) in [(image(256, 2), true), (broken, false)] {
            assert!(image.raw_data.len() > MAX_BYTES_AT_ONCE);
            for _ in 0..3 {
                assert!(payloads.payload(pane, &image).is_none());
            }
            payloads.ready().notified().await;
            assert_eq!(payloads.take_decoded(), [pane]);
            for _ in 0..3 {
                assert_eq!(payloads.payload(pane, &image).is_some(), shows);
            }
            // Nothing was started again.
            assert_eq!(payloads.take_decoded(), [] as [Uuid; 0]);
        }
        assert_eq!(payloads.payloads.len(), 2);
    }

    /// Only a few images are decoded at the same time. Of those that wait, one no frame shows any
    /// more is never decoded, and the others are without another frame having to ask.
    #[switchy_async::test]
    async fn few_images_are_decoded_at_once_and_only_those_still_shown() {
        let mut payloads = PaneImagePayloads::default();
        let pane = Uuid::from_u128(7);
        let images: Vec<_> = (0..10).map(|seed| image(256, seed)).collect();
        for image in &images {
            assert!(payloads.payload(pane, image).is_none());
        }
        assert_eq!(payloads.decoding.len(), MAX_DECODING);
        // The next frame shows all but the last three.
        payloads.frame += 1;
        for image in &images[..7] {
            assert!(payloads.payload(pane, image).is_none());
        }
        payloads.drop_idle();
        while payloads.payloads.iter().any(|it| it.checked.is_none()) {
            payloads.ready().notified().await;
            payloads.take_decoded();
            assert!(payloads.decoding.len() <= MAX_DECODING);
        }
        assert_eq!(payloads.payloads.len(), 7);
        for image in &images[..7] {
            assert!(payloads.payload(pane, image).is_some());
        }
    }

    /// A very large image is decoded, but nothing beside it.
    #[test]
    fn pixels_decoded_at_once_are_bounded() {
        let mut payloads = PaneImagePayloads::default();
        payloads.decoding.push((99, MAX_DECODING_PIXELS));
        assert!(payloads.payload(Uuid::nil(), &image(256, 1)).is_none());
        assert_eq!(payloads.decoding.len(), 1);
        assert!(payloads.payloads[0].waiting.is_some());
    }
}
