//! Adapter from protocol-neutral TUI image scenes into BMUX image compositing.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::Write;

use bmux_tui::image::{ImageKey, ImagePayload as TuiImagePayload, ImagePixelFormat};
use bmux_tui::image_scene::{ImageScene, ImageSceneDelta};

use crate::compositor::{KittyHostState, PaneRect, render_image_clipped};
use crate::config::ImageConfig;
use crate::frozen::FrozenImage;
use crate::host_caps::HostImageCapabilities;
use crate::model::{
    ImageCellSize, ImagePayload, ImagePixelSize, ImagePosition, ImageProtocol, PaneImage,
    PixelBuffer, PixelFormat,
};
use std::sync::Arc;

type RetainedImage = Arc<FrozenImage>;

/// Failure while adapting a TUI image scene into BMUX's image pipeline.
#[derive(Debug)]
pub enum TuiImageError {
    /// An image payload could not be decoded or failed validation.
    InvalidPayload {
        /// Stable key of the rejected image.
        key: ImageKey,
        /// Human-readable validation failure.
        reason: String,
    },
    /// Cooperative image encoding cancellation.
    Cancelled,
    /// Image output failed.
    Io(std::io::Error),
}

impl std::fmt::Display for TuiImageError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidPayload { key, reason } => {
                write!(formatter, "invalid TUI image '{}': {reason}", key.as_str())
            }
            Self::Cancelled => formatter.write_str("image encoding cancelled"),
            Self::Io(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for TuiImageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidPayload { .. } | Self::Cancelled => None,
            Self::Io(error) => Some(error),
        }
    }
}

impl From<std::io::Error> for TuiImageError {
    fn from(value: std::io::Error) -> Self {
        if value.kind() == std::io::ErrorKind::Interrupted {
            Self::Cancelled
        } else {
            Self::Io(value)
        }
    }
}

type RetainedSource = (Arc<TuiImagePayload>, usize, RetainedImage);
type ContainSignature = (
    u64,
    bmux_tui::geometry::Rect,
    (u16, u16),
    u16,
    u16,
    bmux_tui::image::ImageFit,
);
type RasterSignature = (u64, u16, u16, u16, u16, bmux_tui::image::ImageFit);
/// Exact caller payload allocation plus its declared shape and validation limit.
/// Retained entries hold the allocation, so its address cannot be reused while
/// an identity is indexed.
pub(crate) type ContentIdentity = (bool, usize, usize, u32, u32, u8, usize);
type SharedRaster = (ContentIdentity, u16, u16, u16, u16, u8);
type SharedFit = (
    ContentIdentity,
    bmux_tui::geometry::Rect,
    (u16, u16),
    u16,
    u16,
    u8,
    bool,
);

const fn fit_key(fit: bmux_tui::image::ImageFit) -> u8 {
    match fit {
        bmux_tui::image::ImageFit::Stretch => 0,
        bmux_tui::image::ImageFit::Contain => 1,
    }
}
const RETAINED_BYTE_LIMIT: usize = 64 * 1024 * 1024;

fn content_identity(payload: &TuiImagePayload, limit: usize) -> ContentIdentity {
    match payload {
        TuiImagePayload::Png {
            bytes,
            width,
            height,
        } => (
            true,
            // simulation-safe: only compared for being the same
            bytes.as_ptr() as usize,
            bytes.len(),
            *width,
            *height,
            0,
            limit,
        ),
        TuiImagePayload::Pixels {
            bytes,
            width,
            height,
            format,
        } => (
            false,
            // simulation-safe: only compared for being the same
            bytes.as_ptr() as usize,
            bytes.len(),
            *width,
            *height,
            match format {
                ImagePixelFormat::Rgb8 => 1,
                ImagePixelFormat::Rgba8 | ImagePixelFormat::Rgba8Opaque => 2,
            },
            limit,
        ),
    }
}

/// Fit geometry shared by cache lookup and preparation.
#[derive(Clone, Copy)]
struct FitGeometry {
    bounds: bmux_tui::image::ImageBounds,
    relative: bmux_tui::geometry::Rect,
    cell: (u16, u16),
    kitty: bool,
}

impl FitGeometry {
    fn new(placement: &bmux_tui::image::ImagePlacement, caps: &HostImageCapabilities) -> Self {
        #[cfg(feature = "kitty")]
        let kitty = caps.preferred_protocol() == Some(ImageProtocol::KittyGraphics);
        #[cfg(not(feature = "kitty"))]
        let kitty = false;
        Self {
            bounds: placement
                .allocation
                .unwrap_or_else(|| placement.destination.into()),
            relative: relative_destination(placement),
            cell: caps.fitting_cell_size(),
            kitty,
        }
    }
}

struct FitPlan {
    geometry: FitGeometry,
    signature: ContainSignature,
    shared_fit: Option<SharedFit>,
    shared_payload: Option<ImagePayload>,
    raster_signature: RasterSignature,
    shared_raster: Option<SharedRaster>,
    raster: Option<Arc<ImagePayload>>,
    // The raster is already retained under this owner's key and signature.
    raster_retained: bool,
}

enum FitLookup {
    Ready(RetainedImage),
    Missing(Box<FitPlan>),
}

struct PreparedFit {
    raster: Option<Arc<ImagePayload>>,
    payload: ImagePayload,
}

/// Rasterize (unless cached), crop and, for Kitty, encode one owner's fit.
/// Pure: no compositor state, so frames may prepare several owners at once.
#[allow(clippy::too_many_arguments)]
fn prepare_fit(
    geometry: &FitGeometry,
    placement: &bmux_tui::image::ImagePlacement,
    source: &ImagePayload,
    caps: &HostImageCapabilities,
    config: &ImageConfig,
    cancellation: Option<&switchy_thread::sync::atomic::AtomicBool>,
    raster: Option<Arc<ImagePayload>>,
    shared_payload: Option<&ImagePayload>,
) -> Result<PreparedFit, TuiImageError> {
    if let Some(payload) = shared_payload {
        return Ok(PreparedFit {
            raster: None,
            payload: payload.clone(),
        });
    }
    let bounds = geometry.bounds;
    let raster = if let Some(raster) = raster {
        raster
    } else {
        let mut allocation = placement.clone();
        allocation.destination = bmux_tui::geometry::Rect::new(0, 0, bounds.width, bounds.height);
        allocation.allocation = None;
        Arc::new(contain_payload_cancellable(
            &allocation,
            source,
            caps,
            config,
            cancellation,
        )?)
    };
    let mut payload = (*raster).clone();
    crate::compositor::clipping::crop_to_visible(
        &mut payload,
        bmux_tui::geometry::Rect::new(0, 0, bounds.width, bounds.height),
        geometry.relative,
    );
    #[cfg(feature = "kitty")]
    if geometry.kitty {
        if let Some(token) = cancellation {
            let pixels = payload.pixels.as_ref().expect("fitted pixels");
            let png = crate::compositor::clipping::encode_rgba_png_cancellable(pixels, || {
                token.load(switchy_thread::sync::atomic::Ordering::Acquire)
            })?;
            if png.len() < pixels.data.len() {
                payload.raw = Some(png.into());
            }
        } else {
            encode_fitted_png(&mut payload);
        }
    }
    Ok(PreparedFit {
        raster: Some(raster),
        payload,
    })
}

/// Map items on scoped worker threads, preserving order. Falls back to the
/// calling thread when parallelism is unavailable (for example on wasm).
/// Workers are joined before returning and share no locks, so output is independent of
/// scheduling.
#[cfg(feature = "kitty")]
fn parallel_map<T: Sync, R: Send>(items: &[T], map: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let threads = switchy_thread::thread::available_parallelism()
        .map_or(1, std::num::NonZeroUsize::get)
        .min(items.len())
        .min(8);
    if threads <= 1 {
        return items.iter().map(map).collect();
    }
    let chunk = items.len().div_ceil(threads);
    switchy_thread::thread::scope(|scope| {
        let workers: Vec<_> = items
            .chunks(chunk)
            .map(|chunk| scope.spawn(|| chunk.iter().map(&map).collect::<Vec<_>>()))
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| {
                worker
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })
            .collect()
    })
}

fn payload_bytes(payload: &ImagePayload) -> usize {
    payload
        .pixels
        .as_ref()
        .map_or(0, |pixels| pixels.data.len())
        + payload.raw.as_deref().map_or(0, <[u8]>::len)
}

/// The payload a pane image shows as: its decoded pixels when it carries them, otherwise its
/// protocol bytes decoded (a completed Kitty transfer is PNG, an iTerm2 body carries its image
/// file, Sixel is decoded to pixels).
///
/// # Errors
/// Returns why the image cannot be shown: no bytes, malformed bytes, or a protocol this build
/// does not decode.
pub fn pane_image_payload(image: &PaneImage) -> Result<TuiImagePayload, &'static str> {
    let png = |bytes: Vec<u8>| TuiImagePayload::Png {
        bytes: bytes.into(),
        width: image.pixel_size.width,
        height: image.pixel_size.height,
    };
    if let Some(pixels) = &image.payload.pixels {
        return Ok(match pixels.format {
            PixelFormat::Rgb8 | PixelFormat::Rgba8 => pixel_payload(pixels.clone()),
            PixelFormat::Png => png(pixels.data.clone()),
        });
    }
    let raw = image.payload.raw.as_deref().ok_or("image has no bytes")?;
    match image.protocol {
        ImageProtocol::KittyGraphics => Ok(png(raw.to_vec())),
        ImageProtocol::ITerm2 => {
            #[cfg(feature = "iterm2")]
            {
                let (_, bytes) =
                    crate::codec::iterm2::parse_body(raw).ok_or("invalid iTerm2 image")?;
                Ok(png(bytes))
            }
            #[cfg(not(feature = "iterm2"))]
            {
                Err("iTerm2 decoding disabled")
            }
        }
        ImageProtocol::Sixel => {
            #[cfg(feature = "sixel")]
            {
                let pixels = crate::codec::sixel::decode(raw).ok_or("invalid Sixel image")?;
                if pixels.format == PixelFormat::Png {
                    return Err("unexpected Sixel PNG");
                }
                Ok(pixel_payload(pixels))
            }
            #[cfg(not(feature = "sixel"))]
            {
                Err("Sixel decoding disabled")
            }
        }
    }
}

fn pixel_payload(pixels: PixelBuffer) -> TuiImagePayload {
    TuiImagePayload::Pixels {
        format: if pixels.format == PixelFormat::Rgb8 {
            ImagePixelFormat::Rgb8
        } else {
            ImagePixelFormat::Rgba8
        },
        width: pixels.width,
        height: pixels.height,
        bytes: pixels.data.into(),
    }
}

/// BMUX-owned adapter that assigns image IDs, validates payloads, clips
/// placements, and delegates host protocol selection to the compositor.
#[derive(Default, Clone)]
pub struct TuiImageCompositor {
    next_id: u64,
    sources: BTreeMap<ImageKey, RetainedSource>,
    // Access order, not caller key order: shared hot images survive page changes.
    source_order: VecDeque<ImageKey>,
    fitted: BTreeMap<ImageKey, (ContainSignature, RetainedImage)>,
    // Full allocation pixels survive changes to screen position and visible crop.
    rasters: BTreeMap<ImageKey, (RasterSignature, Arc<ImagePayload>)>,
    // Content-addressed preparation shared by every owner of one caller payload
    // allocation (for example a placeholder repeated across a page). Owners keep
    // distinct image IDs; only validated, fitted and encoded bytes are reused.
    // Entries live only while a retained source still shows that content.
    content: BTreeMap<u64, ContentIdentity>,
    shared_sources: BTreeMap<ContentIdentity, RetainedSource>,
    shared_rasters: BTreeMap<SharedRaster, Arc<ImagePayload>>,
    shared_fitted: BTreeMap<SharedFit, RetainedImage>,
    kitty_state: KittyHostState,
    reset_pending: bool,
    validations: usize,
    // PNG payloads of the current scene the caller has decoded once already.
    checked: Vec<TuiImagePayload>,
    // The payload and destination of the image being sent in parts, when paced.
    #[cfg(feature = "kitty")]
    transferring: Option<(TuiImagePayload, bmux_tui::geometry::Rect)>,
    // Where an image was replaced before all of it was sent. The next one there is sent whole:
    // otherwise images replaced faster than they are sent would never show.
    #[cfg(feature = "kitty")]
    superseded: Option<bmux_tui::geometry::Rect>,
    // Raster protocols have no reusable placement deletion. A prior footprint
    // requires its cells repainted before the next overlay.
    raster_pending: bool,
    // The cells raster images were written over since they were last repaired, by image.
    raster_footprints: Vec<RasterFootprint>,
    // The cells the frame under way repairs.
    raster_repaired: Vec<bmux_tui::geometry::Rect>,
    // The raster images the next render leaves as the host shows them.
    raster_kept: std::collections::BTreeSet<ImageKey>,
    // A write failed, so what reached the host is unknown: only ED2 and a full repaint repair it.
    raster_footprints_uncertain: bool,
    // Retained bytes only grow on insertion. Unset after a trim leaves every
    // budget satisfied, so warm frames skip recounting all caches per placement.
    retention_grew: bool,
    // Images of the scene that could not be written; see `render_showable`.
    left_out: BTreeSet<ImageKey>,
    // The scene index of the placement being written, for whoever hears of its failure.
    placing: Option<usize>,
    // Read only by the Kitty preparation test.
    #[cfg(all(test, feature = "kitty"))]
    prefetched: usize,
}

impl TuiImageCompositor {
    /// Create an empty compositor adapter.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Explicitly opt in to a physical-host-local Kitty SHM probe. Append to
    /// the host's serialized output queue, never a concurrent stdout writer.
    /// Returns false without output when unsupported/setup is unavailable.
    /// Call once per connection; TERM/SSH/loopback are not locality evidence.
    ///
    /// # Errors
    /// * Identifier exhaustion or output failure. Use
    ///   `invalidate_after_failed_output` after failed candidate delivery/flush;
    ///   abort is reserved for physical connection teardown.
    #[cfg(feature = "kitty")]
    pub fn begin_shared_memory_probe(
        &mut self,
        out: &mut impl Write,
        // simulation-safe: a time the caller gives
        now: std::time::Instant,
    ) -> std::io::Result<bool> {
        self.kitty_state.begin_shared_memory_probe(out, now)
    }

    /// Route a complete APC frame from this physical connection. Returns true
    /// only for a matching pending reply. Runtime owns framing and must preserve
    /// unmatched input. Candidate clones share ACK/lease state, not scene commits;
    /// independent connections must use independently constructed compositors.
    #[cfg(feature = "kitty")]
    #[must_use]
    // simulation-safe: a time the caller gives
    pub fn handle_shared_memory_reply(&mut self, frame: &[u8], now: std::time::Instant) -> bool {
        self.kitty_state.handle_shared_memory_reply(frame, now)
    }

    /// Run on the host timer even without image output. Releases expired pending
    /// leases (16 objects / 16 MiB / two seconds) and schedules residency repair.
    #[cfg(feature = "kitty")]
    // simulation-safe: a time the caller gives
    pub fn expire_shared_memory(&mut self, now: std::time::Instant) {
        self.kitty_state.expire_shared_memory(now);
    }

    /// Release leases and disable SHM on physical connection teardown only.
    /// For failed candidate output/flush, use `invalidate_after_failed_output`:
    /// older uploads may still be read by the terminal and retain their leases.
    /// SIGKILL before terminal consumption can leave objects behind; there is no
    /// orphan scavenger and no foreign objects are deliberately reclaimed.
    #[cfg(feature = "kitty")]
    pub fn abort_shared_memory(&mut self) {
        self.kitty_state.abort_shared_memory();
    }

    /// Observe lifecycle removals without discarding bounded content preparation.
    /// Visibility is owned by the complete scene passed to render; finish_frame
    /// removes absent host placements. Inactive sources remain reusable until
    /// the entry/byte budgets evict them, or clear resets the adapter.
    pub fn apply_delta(&mut self, _delta: &ImageSceneDelta) {}

    /// Render the current TUI image scene as a terminal overlay.
    /// Raster callers must first call [`Self::prepare_output`] on the same
    /// candidate before painting cells, and repaint all cells when it returns
    /// `true`. Commit the candidate only after the enclosing output flush.
    ///
    /// Host capability detection and protocol selection remain entirely inside
    /// BMUX. Unsupported hosts produce no image escape sequences.
    ///
    /// # Errors
    ///
    /// Returns [`TuiImageError::InvalidPayload`] for malformed or oversized
    /// payloads and [`TuiImageError::Io`] when the output writer fails.
    pub fn render(
        &mut self,
        out: &mut impl Write,
        scene: &ImageScene,
        terminal: PaneRect,
        host_caps: &HostImageCapabilities,
        config: &ImageConfig,
    ) -> Result<(), TuiImageError> {
        self.render_cancellable(out, scene, terminal, host_caps, config, None)
    }

    /// Render with an optional live worker cancellation token. Cancellation
    /// discards candidate image state. PNG/resampling checkpoint coverage remains
    /// incomplete; this API alone does not guarantee bounded worker shutdown.
    ///
    /// # Errors
    /// * `Cancelled` when encoding observes the cancellation token.
    /// * The same payload/output errors as `render`.
    pub fn render_cancellable(
        &mut self,
        out: &mut impl Write,
        scene: &ImageScene,
        terminal: PaneRect,
        host_caps: &HostImageCapabilities,
        config: &ImageConfig,
        cancelled: Option<Arc<switchy_thread::sync::atomic::AtomicBool>>,
    ) -> Result<(), TuiImageError> {
        if cancelled
            .as_ref()
            .is_some_and(|flag| flag.load(switchy_thread::sync::atomic::Ordering::Acquire))
        {
            return Err(TuiImageError::Cancelled);
        }
        let mut candidate = self.clone();
        candidate.kitty_state.set_cancellation(cancelled);
        let result = candidate.render_candidate(out, scene, terminal, host_caps, config);
        let result = result.and_then(|()| {
            candidate
                .kitty_state
                .check_cancelled()
                .map_err(TuiImageError::from)
        });
        let result = if candidate.kitty_state.check_cancelled().is_err() {
            Err(TuiImageError::Cancelled)
        } else {
            result
        };
        candidate.kitty_state.set_cancellation(None);
        match result {
            Ok(()) => {
                *self = candidate;
                Ok(())
            }
            Err(error) => {
                self.invalidate_after_failed_output(&candidate);
                Err(error)
            }
        }
    }

    /// Render as [`Self::render`] does, but leave out each image that cannot be shown (too large,
    /// unreadable, more than the host is given at once) and write the others: `out` holds a
    /// whole overlay whatever is wrong with an image. Where a Kitty terminal has no room for all
    /// of them, the lowest go first.
    ///
    /// Returns what was newly left out, with the image unless none is to blame. An image stays
    /// left out until [`Self::retry_left_out`] or [`Self::clear`].
    pub fn render_showable(
        &mut self,
        out: &mut Vec<u8>,
        scene: &ImageScene,
        terminal: PaneRect,
        host_caps: &HostImageCapabilities,
        config: &ImageConfig,
    ) -> Vec<(Option<ImageKey>, TuiImageError)> {
        /// Images left out one by one. After as many, a limit of the whole scene was reached:
        /// the rest go together rather than writing the scene again for each.
        const ONE_BY_ONE: usize = 16;
        let start = out.len();
        let mut failures = Vec::new();
        let mut one_by_one = 0;
        loop {
            // Each attempt starts from what the host shows, not from a failed attempt.
            let mut candidate = self.clone();
            let Err(error) = candidate.render_candidate(out, scene, terminal, host_caps, config)
            else {
                *self = candidate;
                return failures;
            };
            out.truncate(start);
            let known = self.left_out.len();
            let failed = candidate.placing;
            #[cfg(feature = "kitty")]
            if let TuiImageError::Io(error) = &error
                && let Some(lacking) = crate::compositor::NoRoom::of(error)
            {
                let lowest = self.lowest_for(scene, terminal, failed, lacking.bytes, &failures);
                if !lowest.is_empty() {
                    self.left_out.extend(lowest.iter().cloned());
                    failures.extend(lowest.into_iter().map(|key| {
                        let error = crate::compositor::NoRoom::error(0);
                        (Some(key), TuiImageError::Io(error))
                    }));
                    continue;
                }
            }
            let together = one_by_one >= ONE_BY_ONE;
            one_by_one += 1;
            self.left_out.extend(
                scene
                    .placements()
                    .enumerate()
                    .filter(|(index, _)| {
                        failed
                            .is_none_or(|failed| *index == failed || (together && *index > failed))
                    })
                    .map(|(_, placement)| placement.key.clone()),
            );
            let image = failed.and_then(|failed| scene.placements().nth(failed));
            failures.push((image.map(|placement| placement.key.clone()), error));
            if self.left_out.len() == known {
                // Not even the scene without its images can be written.
                self.invalidate_after_failed_output(&candidate);
                return failures;
            }
        }
    }

    /// The lowest images of `scene` still shown that lie below image `failed`, as many as take
    /// `bytes` on a Kitty terminal: at least one, and more the more `failures` there were, as the
    /// scene is written again after each time.
    #[cfg(feature = "kitty")]
    fn lowest_for(
        &self,
        scene: &ImageScene,
        terminal: PaneRect,
        failed: Option<usize>,
        bytes: usize,
        failures: &[(Option<ImageKey>, TuiImageError)],
    ) -> Vec<ImageKey> {
        let terminal =
            bmux_tui::geometry::Rect::new(terminal.x, terminal.y, terminal.w, terminal.h);
        let at_least = (failures.len() / 4).max(1);
        let mut freed = 0_usize;
        let mut lowest = Vec::new();
        for placement in scene.placements().take(failed.unwrap_or(0)) {
            if lowest.len() >= at_least && freed >= bytes {
                break;
            }
            if self.left_out.contains(&placement.key)
                || clipped_destination(placement.destination, placement.clip, terminal).is_none()
            {
                continue;
            }
            let (TuiImagePayload::Png { width, height, .. }
            | TuiImagePayload::Pixels { width, height, .. }) = &placement.payload;
            let pixels = u64::from(*width).saturating_mul(u64::from(*height));
            freed = freed
                .saturating_add(usize::try_from(pixels.saturating_mul(4)).unwrap_or(usize::MAX));
            lowest.push(placement.key.clone());
        }
        lowest
    }

    /// Try the images left out by [`Self::render_showable`] again: the scene, the host or the
    /// limits changed.
    pub fn retry_left_out(&mut self) {
        self.left_out.clear();
    }

    /// The PNG payloads among the next scene's that the caller has decoded once already: they are
    /// not decoded again to check them. A payload counts by its allocation.
    pub fn set_checked(&mut self, checked: Vec<TuiImagePayload>) {
        self.checked = checked;
    }

    /// Send large images to a Kitty host in parts between frames, with [`Self::write_part`],
    /// instead of within the frame that first shows them.
    #[cfg(feature = "kitty")]
    pub const fn set_paced(&mut self, paced: bool) {
        self.kitty_state.set_paced(paced);
    }

    /// Whether an image is being sent in parts. Until its last one, only text may be written.
    #[cfg(feature = "kitty")]
    #[must_use]
    pub const fn transferring(&self) -> bool {
        self.kitty_state.transferring()
    }

    /// Whether `scene` still shows the image being sent in parts, within `terminal`.
    #[cfg(feature = "kitty")]
    #[must_use]
    pub fn transfer_wanted(&self, scene: &ImageScene, terminal: PaneRect) -> bool {
        let terminal =
            bmux_tui::geometry::Rect::new(terminal.x, terminal.y, terminal.w, terminal.h);
        self.kitty_state.transferring()
            && !self.reset_pending
            && self.transferring.as_ref().is_some_and(|(payload, _)| {
                scene.placements().any(|placement| {
                    placement.payload == *payload
                        && clipped_destination(placement.destination, placement.clip, terminal)
                            .is_some()
                })
            })
    }

    /// Write the next part of the image being sent, about `length` bytes. Whether it was the
    /// last one: the scene must then be rendered again, to place the image.
    ///
    /// # Errors
    /// Returns what writing to `out` returns.
    #[cfg(feature = "kitty")]
    pub fn write_part(&mut self, out: &mut impl Write, length: usize) -> std::io::Result<bool> {
        let complete = self.kitty_state.write_part(out, length)?;
        if complete {
            self.transferring = None;
        }
        Ok(complete)
    }

    /// Mark all potentially emitted host IDs for repair after write or flush failure.
    /// Call on committed state with the failed candidate; do not commit the candidate.
    pub fn invalidate_after_failed_output(&mut self, candidate: &Self) {
        if candidate.raster_pending {
            // What reached the host is unknown: only a cleared screen is certain to repair it.
            self.raster_footprints_uncertain = true;
        }
        self.raster_pending |= candidate.raster_pending;
        #[cfg(feature = "kitty")]
        {
            self.transferring = None;
        }
        self.kitty_state
            .invalidate_after_failed_output(&candidate.kitty_state);
    }

    /// Clear uncertain/prior raster footprints before painting cells.
    /// Returns whether the caller must repaint its complete retained cell buffer.
    /// Use a candidate and commit only after the enclosing frame flush succeeds.
    ///
    /// # Errors
    /// Returns an output error; pending repair remains set on failure.
    pub fn prepare_output(&mut self, out: &mut impl Write) -> std::io::Result<bool> {
        if !self.raster_pending {
            return Ok(false);
        }
        out.write_all(b"\x1b[2J")?;
        self.raster_pending = false;
        self.raster_footprints.clear();
        self.raster_repaired.clear();
        self.raster_kept.clear();
        self.raster_footprints_uncertain = false;
        // ED2 may discard Kitty resources too, notably after a protocol switch.
        self.kitty_state.reset(out)?;
        Ok(true)
    }

    /// Repair what raster images left on the host before painting cells, as
    /// [`Self::prepare_output`] does, but by repainting only the cells they were written over
    /// when those are known exactly: writing a cell replaces the image pixels under it, so a
    /// moved or removed raster image costs its footprint, not the screen. Otherwise (after a
    /// failed write) it clears the screen and asks for every cell.
    ///
    /// Given what `changed` in the scene since it was last rendered, it repairs only what the
    /// changed images left; [`Self::keep_rasters`] then finds which others can stay.
    ///
    /// # Errors
    /// Returns an output error; pending repair remains set on failure.
    pub fn prepare_output_regions(
        &mut self,
        out: &mut impl Write,
        changed: Option<&bmux_tui::image_scene::ImageSceneDelta>,
    ) -> std::io::Result<bmux_tui::terminal::Repaint> {
        self.raster_repaired.clear();
        if !self.raster_pending {
            return Ok(bmux_tui::terminal::Repaint::Changes);
        }
        if self.raster_footprints_uncertain {
            return self
                .prepare_output(out)
                .map(bmux_tui::terminal::Repaint::from);
        }
        let repaired = &mut self.raster_repaired;
        self.raster_footprints
            .retain(|RasterFootprint { key, area, shown }| {
                let kept = *shown
                    && changed.is_some_and(|changed| {
                        !changed.removed.contains(key)
                            && !changed.upserted.iter().any(|image| image.key == *key)
                    });
                if !kept && !repaired.contains(area) {
                    repaired.push(*area);
                }
                kept
            });
        self.raster_pending = !self.raster_footprints.is_empty();
        Ok(bmux_tui::terminal::Repaint::Regions(repaired.clone()))
    }

    /// Have the next render leave the raster images the host still shows as they are: those
    /// neither changed, nor under cells the frame wrote (which `written` tells of an area), nor
    /// over an image that is written again. For a frame that did not write every cell, on a host
    /// that is the same as for the last one.
    pub fn keep_rasters(
        &mut self,
        scene: &ImageScene,
        terminal: PaneRect,
        written: impl Fn(bmux_tui::geometry::Rect) -> bool,
    ) {
        let terminal =
            bmux_tui::geometry::Rect::new(terminal.x, terminal.y, terminal.w, terminal.h);
        let mut rewritten = std::mem::take(&mut self.raster_repaired);
        self.raster_kept.clear();
        // Lowest first: what is over an image written again follows it.
        for image in scene.placements() {
            if self.left_out.contains(&image.key) {
                continue;
            }
            let footprint = raster_footprint(image, terminal);
            let shown = self
                .raster_footprints
                .iter()
                .any(|it| it.shown && it.key == image.key && it.area == footprint);
            if shown
                && !written(footprint)
                && !rewritten
                    .iter()
                    .any(|area| !area.intersection(footprint).is_empty())
            {
                self.raster_kept.insert(image.key.clone());
            } else {
                rewritten.push(footprint);
            }
        }
    }

    fn render_candidate(
        &mut self,
        out: &mut impl Write,
        scene: &ImageScene,
        terminal: PaneRect,
        host_caps: &HostImageCapabilities,
        config: &ImageConfig,
    ) -> Result<(), TuiImageError> {
        #[cfg(feature = "sixel")]
        self.kitty_state.set_sixel_options(config.sixel);
        self.kitty_state.begin_frame();
        self.raster_repaired.clear();
        let kept = std::mem::take(&mut self.raster_kept);
        // The caller renders during a transfer only when its image is not wanted any more.
        #[cfg(feature = "kitty")]
        if self.kitty_state.transferring() {
            self.kitty_state.end_transfer(out)?;
            self.superseded = self.transferring.take().and_then(|(payload, area)| {
                scene
                    .placements()
                    .any(|other| other.destination == area && other.payload != payload)
                    .then_some(area)
            });
        }
        if self.reset_pending {
            self.kitty_state.reset(out)?;
            self.reset_pending = false;
        }
        #[cfg(feature = "kitty")]
        self.kitty_state.set_storage(host_caps.kitty_storage);
        self.kitty_state.select_protocol(
            out,
            if config.enabled {
                host_caps.preferred_protocol()
            } else {
                None
            },
        )?;
        if !config.enabled || !host_caps.any_supported() {
            self.kitty_state.finish_frame(out)?;
            return Ok(());
        }

        self.kitty_state
            .select_protocol(out, host_caps.preferred_protocol())?;
        let terminal_clip =
            bmux_tui::geometry::Rect::new(terminal.x, terminal.y, terminal.w, terminal.h);
        // Scene order is not residency priority. Protect warm sources and fitted
        // representations before an early new upload can evict a later image.
        for placement in scene.placements() {
            if self.left_out.contains(&placement.key)
                || clipped_destination(placement.destination, placement.clip, terminal_clip)
                    .is_none()
            {
                continue;
            }
            if let Some((payload, limit, source)) = self.sources.get(&placement.key)
                && **payload == placement.payload
                && *limit == config.max_image_bytes
            {
                self.kitty_state.protect_retained(source.id);
                if let Some((_, fitted)) = self.fitted.get(&placement.key) {
                    self.kitty_state.protect_retained(fitted.id);
                }
                self.source_order.retain(|key| key != &placement.key);
                self.source_order.push_back(placement.key.clone());
            }
        }
        #[cfg(feature = "kitty")]
        if host_caps.preferred_protocol() == Some(ImageProtocol::KittyGraphics) {
            self.prefetch_rasters(scene, terminal_clip, host_caps, config)?;
        }
        // Hosts stack the images of one Kitty layer their own way, by when they were first sent:
        // each gets the layer of its place in the scene, below the text as many as belong there.
        let below = scene.placements().filter(|image| image.z < 0).count();
        for (index, placement) in scene.placements().enumerate() {
            if self.left_out.contains(&placement.key) {
                // What it wrote before, if anything, is not it any more.
                for footprint in &mut self.raster_footprints {
                    footprint.shown &= footprint.key != placement.key;
                }
                continue;
            }
            self.placing = Some(index);
            let layer =
                i64::try_from(index).unwrap_or(i64::MAX) - i64::try_from(below).unwrap_or(i64::MAX);
            self.kitty_state
                .set_placement_layer(i16::try_from(layer).unwrap_or(if layer < 0 {
                    i16::MIN
                } else {
                    i16::MAX
                }));
            if placement
                .allocation
                .is_some_and(|bounds| !bounds.covers(placement.destination))
            {
                return Err(invalid(
                    &placement.key,
                    "allocation does not cover destination",
                ));
            }
            let mut output_caps = host_caps.clone();
            if placement.fit == bmux_tui::image::ImageFit::Contain {
                let (width, height) = host_caps.fitting_cell_size();
                output_caps.cell_pixel_width = width;
                output_caps.cell_pixel_height = height;
            }
            let host_caps = &output_caps;
            let Some(_) = clipped_destination(placement.destination, placement.clip, terminal_clip)
            else {
                continue;
            };
            let unchanged = self
                .sources
                .get(&placement.key)
                .is_some_and(|(payload, limit, _)| {
                    **payload == placement.payload && *limit == config.max_image_bytes
                });
            if !unchanged {
                let identity = content_identity(&placement.payload, config.max_image_bytes);
                // Another owner already validated this exact caller allocation:
                // reuse its bytes under a fresh owner identity, without decoding.
                let shared = self
                    .shared_sources
                    .get(&identity)
                    .filter(|(payload, _, _)| **payload == placement.payload)
                    .map(|(_, _, image)| image.payload.clone());
                let payload = if let Some(payload) = shared {
                    payload
                } else {
                    let payload = decode_payload_cancellable(
                        &placement.key,
                        &placement.payload,
                        config,
                        &self.checked,
                        self.kitty_state.cancellation().as_deref(),
                    )?;
                    self.validations += 1;
                    payload
                };
                self.install_source(placement, payload, config);
            }
            self.source_order.retain(|key| key != &placement.key);
            self.source_order.push_back(placement.key.clone());
            let source = Arc::clone(&self.sources.get(&placement.key).expect("retained source").2);
            #[cfg(feature = "kitty")]
            if self
                .superseded
                .take_if(|area| *area == placement.destination)
                .is_some()
            {
                self.kitty_state.send_next_whole();
            }
            #[cfg(feature = "kitty")]
            if placement.fit == bmux_tui::image::ImageFit::Contain
                && host_caps.preferred_protocol() == Some(ImageProtocol::KittyGraphics)
            {
                let placed = self.kitty_state.contain_frozen_png(
                    out,
                    &source,
                    placement,
                    host_caps,
                    placement.clip.intersection(terminal_clip),
                );
                if self.placed_now(placed, placement)?.unwrap_or(true) {
                    self.trim_sources();
                    continue;
                }
            }
            #[cfg(feature = "kitty")]
            if host_caps.preferred_protocol() == Some(ImageProtocol::KittyGraphics)
                && (placement.fit == bmux_tui::image::ImageFit::Contain
                    || placement.allocation.is_some())
            {
                let bounds = placement
                    .allocation
                    .unwrap_or_else(|| placement.destination.into());
                let mut allocation = placement.clone();
                allocation.destination =
                    bmux_tui::geometry::Rect::new(0, 0, bounds.width, bounds.height);
                allocation.allocation = None;
                let image = self.contained_image(&allocation, &source, host_caps, config)?;
                let placed = self.kitty_state.contained_raster(
                    out,
                    &image,
                    placement,
                    host_caps,
                    placement.clip.intersection(terminal_clip),
                );
                self.placed_now(placed, placement)?;
                self.trim_sources();
                continue;
            }
            if kept.contains(&placement.key) && unchanged {
                self.trim_sources();
                continue;
            }
            #[cfg(feature = "sixel")]
            let whole = Arc::clone(&source);
            let image = if placement.fit == bmux_tui::image::ImageFit::Contain
                || placement.allocation.is_some()
            {
                self.contained_image(placement, &source, host_caps, config)?
            } else {
                self.fitted.remove(&placement.key);
                source
            };
            if host_caps.preferred_protocol() != Some(ImageProtocol::KittyGraphics) {
                // Set before writes: even a partial raster sequence needs repair.
                self.raster_pending = true;
                let area = raster_footprint(placement, terminal_clip);
                self.raster_footprints
                    .retain(|it| it.key != placement.key || it.area != area);
                if !area.is_empty() {
                    self.raster_footprints.push(RasterFootprint {
                        key: placement.key.clone(),
                        area,
                        shown: true,
                    });
                }
            }
            // Parts of one picture share its colours, so no edge shows between them.
            #[cfg(feature = "sixel")]
            if whole
                .payload
                .pixels
                .as_ref()
                .is_some_and(|pixels| pixels.format != PixelFormat::Png)
            {
                let identity = content_identity(&placement.payload, config.max_image_bytes);
                self.kitty_state
                    .set_sixel_source(Some((identity, whole.shared())));
            }
            #[cfg(feature = "sixel")]
            self.kitty_state.set_colors(placement.key.colors());
            let rendered = render_image_clipped(
                out,
                &image,
                placement.destination,
                placement.clip.intersection(terminal_clip),
                &[],
                host_caps,
                &mut self.kitty_state,
                Some(image.shared()),
            );
            #[cfg(feature = "sixel")]
            {
                self.kitty_state.set_colors(None);
                self.kitty_state.set_sixel_source(None);
            }
            #[cfg(feature = "kitty")]
            self.placed_now(rendered, placement)?;
            #[cfg(not(feature = "kitty"))]
            rendered?;
            self.trim_sources();
        }
        self.placing = None;
        self.kitty_state.finish_frame(out)?;
        // Keep inactive preparation within trim_sources' entry/byte budgets so
        // navigating away and back does not decode or resize the same resource.
        self.fitted.retain(|key, _| self.sources.contains_key(key));
        self.prune_shared();
        self.trim_sources();
        Ok(())
    }

    /// What placing an image returned, or `None` if the image must reach the host first: its
    /// transfer then begins with this frame, or waits for the one under way.
    #[cfg(feature = "kitty")]
    fn placed_now<T>(
        &mut self,
        placed: std::io::Result<T>,
        placement: &bmux_tui::image::ImagePlacement,
    ) -> std::io::Result<Option<T>> {
        match placed {
            Ok(placed) => Ok(Some(placed)),
            Err(error) if crate::compositor::transfer::is_awaited(&error) => {
                self.kitty_state.await_image(placement.destination);
                if self.transferring.is_none() {
                    self.transferring = Some((placement.payload.clone(), placement.destination));
                }
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// Retain a validated source under a fresh owner identity.
    fn install_source(
        &mut self,
        placement: &bmux_tui::image::ImagePlacement,
        payload: ImagePayload,
        config: &ImageConfig,
    ) -> RetainedImage {
        let identity = content_identity(&placement.payload, config.max_image_bytes);
        self.next_id = self
            .next_id
            .checked_add(1)
            .expect("TUI image ID space exhausted");
        let pixels = payload.pixels.as_ref().expect("validated pixels");
        let image = FrozenImage::new(PaneImage {
            id: self.next_id,
            protocol: ImageProtocol::KittyGraphics,
            position: ImagePosition { row: 0, col: 0 },
            cell_size: ImageCellSize::default(),
            pixel_size: ImagePixelSize {
                width: pixels.width,
                height: pixels.height,
            },
            payload,
        });
        let retained = (
            Arc::new(placement.payload.clone()),
            config.max_image_bytes,
            Arc::clone(&image),
        );
        self.content.insert(image.id, identity);
        self.shared_sources
            .entry(identity)
            .or_insert_with(|| retained.clone());
        self.sources.insert(placement.key.clone(), retained);
        self.retention_grew = true;
        image
    }

    fn contained_image(
        &mut self,
        placement: &bmux_tui::image::ImagePlacement,
        source: &RetainedImage,
        caps: &HostImageCapabilities,
        config: &ImageConfig,
    ) -> Result<RetainedImage, TuiImageError> {
        let plan = match self.fit_plan(placement, source, caps) {
            FitLookup::Ready(image) => return Ok(image),
            FitLookup::Missing(plan) => plan,
        };
        let cancellation = self.kitty_state.cancellation();
        let prepared = prepare_fit(
            &plan.geometry,
            placement,
            &source.payload,
            caps,
            config,
            cancellation.as_deref(),
            plan.raster.clone(),
            plan.shared_payload.as_ref(),
        )?;
        Ok(self.install_fit(placement, source, plan, prepared))
    }

    /// Resolve cached preparation for one owner, or describe what is missing.
    fn fit_plan(
        &self,
        placement: &bmux_tui::image::ImagePlacement,
        source: &RetainedImage,
        caps: &HostImageCapabilities,
    ) -> FitLookup {
        let geometry = FitGeometry::new(placement, caps);
        let FitGeometry {
            bounds,
            relative,
            cell,
            kitty,
        } = geometry;
        let signature = (
            source.id,
            relative,
            (bounds.width, bounds.height),
            cell.0,
            cell.1,
            placement.fit,
        );
        if let Some((previous, fitted)) = self.fitted.get(&placement.key)
            && *previous == signature
        {
            return FitLookup::Ready(Arc::clone(fitted));
        }
        let identity = self.content.get(&source.id).copied();
        let shared_fit = identity.map(|content| {
            (
                content,
                relative,
                (bounds.width, bounds.height),
                cell.0,
                cell.1,
                fit_key(placement.fit),
                kitty,
            )
        });
        // Identical content, geometry and metrics: the fitted, cropped and
        // encoded bytes are equal; only the owner identity differs.
        let shared_payload = shared_fit
            .as_ref()
            .and_then(|key| self.shared_fitted.get(key))
            .map(|fitted| fitted.payload.clone());
        let raster_signature = (
            source.id,
            bounds.width,
            bounds.height,
            cell.0,
            cell.1,
            placement.fit,
        );
        let shared_raster = identity.map(|content| {
            (
                content,
                bounds.width,
                bounds.height,
                cell.0,
                cell.1,
                fit_key(placement.fit),
            )
        });
        let (raster, raster_retained) = match self.rasters.get(&placement.key) {
            Some((previous, raster)) if *previous == raster_signature => {
                (Some(Arc::clone(raster)), true)
            }
            _ => (
                shared_raster
                    .as_ref()
                    .and_then(|key| self.shared_rasters.get(key))
                    .map(Arc::clone),
                false,
            ),
        };
        FitLookup::Missing(Box::new(FitPlan {
            geometry,
            signature,
            shared_fit,
            shared_payload,
            raster_signature,
            shared_raster,
            raster,
            raster_retained,
        }))
    }

    /// Retain prepared bytes for one owner under a fresh fitted identity.
    fn install_fit(
        &mut self,
        placement: &bmux_tui::image::ImagePlacement,
        source: &RetainedImage,
        plan: Box<FitPlan>,
        prepared: PreparedFit,
    ) -> RetainedImage {
        if let Some(raster) = prepared.raster
            && !plan.raster_retained
        {
            if let Some(key) = plan.shared_raster {
                self.shared_rasters
                    .entry(key)
                    .or_insert_with(|| Arc::clone(&raster));
            }
            self.rasters
                .insert(placement.key.clone(), (plan.raster_signature, raster));
            self.retention_grew = true;
        }
        self.next_id = self
            .next_id
            .checked_add(1)
            .expect("TUI image ID space exhausted");
        let pixels = prepared.payload.pixels.as_ref().expect("contained pixels");
        let fitted = FrozenImage::new(PaneImage {
            id: self.next_id,
            pixel_size: ImagePixelSize {
                width: pixels.width,
                height: pixels.height,
            },
            payload: prepared.payload,
            ..(***source).clone()
        });
        if let Some(key) = plan.shared_fit {
            self.shared_fitted
                .entry(key)
                .or_insert_with(|| Arc::clone(&fitted));
        }
        self.fitted
            .insert(placement.key.clone(), (plan.signature, Arc::clone(&fitted)));
        self.retention_grew = true;
        fitted
    }

    /// Prepare this frame's missing Kitty rasters concurrently before output.
    ///
    /// Only owners certain to need an allocation raster are prepared: Contain
    /// whose fit is not cell-exact (or whose source is raw pixels), and Stretch
    /// with an allocation. Results install in scene order exactly as the serial
    /// path would produce them; any failure is left for the serial path to
    /// reproduce, so errors and their ordering are unchanged.
    #[cfg(feature = "kitty")]
    fn prefetch_rasters(
        &mut self,
        scene: &ImageScene,
        terminal_clip: bmux_tui::geometry::Rect,
        host_caps: &HostImageCapabilities,
        config: &ImageConfig,
    ) -> Result<(), TuiImageError> {
        struct Job {
            placement: bmux_tui::image::ImagePlacement,
            allocation: bmux_tui::image::ImagePlacement,
            caps: HostImageCapabilities,
            source: Option<RetainedImage>,
            plan: Option<Box<FitPlan>>,
        }
        let mut jobs = Vec::new();
        let mut claimed = BTreeSet::new();
        for placement in scene.placements() {
            if self.left_out.contains(&placement.key)
                || clipped_destination(placement.destination, placement.clip, terminal_clip)
                    .is_none()
                || placement
                    .allocation
                    .is_some_and(|bounds| !bounds.covers(placement.destination))
            {
                continue;
            }
            let mut caps = host_caps.clone();
            let raster_certain = match placement.fit {
                bmux_tui::image::ImageFit::Contain => {
                    let (width, height) = host_caps.fitting_cell_size();
                    caps.cell_pixel_width = width;
                    caps.cell_pixel_height = height;
                    matches!(placement.payload, TuiImagePayload::Pixels { .. })
                        || crate::compositor::contain_needs_raster(placement, &caps)
                }
                bmux_tui::image::ImageFit::Stretch => placement.allocation.is_some(),
            };
            if !raster_certain {
                continue;
            }
            let bounds = placement
                .allocation
                .unwrap_or_else(|| placement.destination.into());
            let identity = content_identity(&placement.payload, config.max_image_bytes);
            let (cw, ch) = caps.fitting_cell_size();
            if !claimed.insert((
                identity,
                bounds.width,
                bounds.height,
                cw,
                ch,
                fit_key(placement.fit),
            )) {
                // Another owner in this frame prepares the same bytes; the serial
                // path then reuses them through the content-addressed caches.
                continue;
            }
            let validated = self
                .sources
                .get(&placement.key)
                .filter(|(payload, limit, _)| {
                    **payload == placement.payload && *limit == config.max_image_bytes
                })
                .map(|(_, _, image)| Arc::clone(image));
            if validated.is_none()
                && self
                    .shared_sources
                    .get(&identity)
                    .is_some_and(|(payload, _, _)| **payload == placement.payload)
            {
                continue;
            }
            let mut allocation = placement.clone();
            allocation.destination =
                bmux_tui::geometry::Rect::new(0, 0, bounds.width, bounds.height);
            allocation.allocation = None;
            let plan = match &validated {
                Some(source) => match self.fit_plan(&allocation, source, &caps) {
                    FitLookup::Missing(plan) if plan.shared_payload.is_none() => Some(plan),
                    _ => continue,
                },
                None => None,
            };
            jobs.push(Job {
                placement: placement.clone(),
                allocation,
                caps,
                source: validated,
                plan,
            });
        }
        if jobs.len() < 2 {
            return Ok(());
        }
        let cancellation = self.kitty_state.cancellation();
        let checked = &self.checked;
        let results = parallel_map(&jobs, |job| {
            let decoded = match &job.source {
                Some(_) => None,
                None => Some(decode_payload_cancellable(
                    &job.placement.key,
                    &job.placement.payload,
                    config,
                    checked,
                    cancellation.as_deref(),
                )?),
            };
            let source_payload = job
                .source
                .as_ref()
                .map_or_else(|| decoded.as_ref().expect("decoded source"), |s| &s.payload);
            // A newly validated source has no retained or shared preparation.
            let raster = job.plan.as_ref().and_then(|plan| plan.raster.clone());
            let prepared = prepare_fit(
                &FitGeometry::new(&job.allocation, &job.caps),
                &job.allocation,
                source_payload,
                &job.caps,
                config,
                cancellation.as_deref(),
                raster,
                None,
            )?;
            Ok::<_, TuiImageError>((decoded, prepared))
        });
        for (job, result) in jobs.into_iter().zip(results) {
            let (decoded, prepared) = match result {
                Ok(result) => result,
                Err(TuiImageError::Cancelled) => return Err(TuiImageError::Cancelled),
                Err(_) => continue,
            };
            let source = match job.source {
                Some(source) => source,
                None => {
                    self.validations += 1;
                    self.install_source(&job.placement, decoded.expect("decoded source"), config)
                }
            };
            let plan = match job.plan {
                Some(plan) => plan,
                None => match self.fit_plan(&job.allocation, &source, &job.caps) {
                    FitLookup::Missing(plan) => plan,
                    FitLookup::Ready(_) => continue,
                },
            };
            self.install_fit(&job.allocation, &source, plan, prepared);
            #[cfg(all(test, feature = "kitty"))]
            {
                self.prefetched += 1;
            }
        }
        Ok(())
    }

    /// Drop content-addressed preparation that no retained source still uses.
    fn prune_shared(&mut self) {
        let live_ids: BTreeSet<u64> = self
            .sources
            .values()
            .map(|(_, _, image)| image.id)
            .collect();
        self.content.retain(|id, _| live_ids.contains(id));
        let live: BTreeSet<ContentIdentity> = self.content.values().copied().collect();
        self.shared_sources
            .retain(|identity, _| live.contains(identity));
        self.shared_rasters.retain(|key, _| live.contains(&key.0));
        self.shared_fitted.retain(|key, _| live.contains(&key.0));
    }

    fn retained_bytes(&self) -> usize {
        let sources: usize =
            self.sources
                .values()
                .map(|(source, _, image)| {
                    let source_bytes = match &**source {
                        TuiImagePayload::Pixels { bytes, .. }
                        | TuiImagePayload::Png { bytes, .. } => bytes.len(),
                    };
                    source_bytes + payload_bytes(&image.payload)
                })
                .sum();
        let fitted: usize = self
            .fitted
            .values()
            .map(|(_, image)| payload_bytes(&image.payload))
            .sum();
        let rasters: usize = self
            .rasters
            .values()
            .map(|(_, payload)| payload.pixels.as_ref().map_or(0, |p| p.data.len()))
            .sum();
        let shared: usize = self
            .shared_rasters
            .values()
            .map(|payload| payload.pixels.as_ref().map_or(0, |p| p.data.len()))
            .chain(
                self.shared_fitted
                    .values()
                    .map(|image| payload_bytes(&image.payload)),
            )
            .sum();
        sources + fitted + rasters + shared
    }

    fn trim_sources(&mut self) {
        if !std::mem::take(&mut self.retention_grew) && self.sources.len() <= 128 {
            return;
        }
        // Source retention is derived and bounded; oversized scenes remain correct
        // but are revalidated on their next frame rather than retained unboundedly.
        while self.sources.len() > 128 || self.retained_bytes() > RETAINED_BYTE_LIMIT {
            let Some(key) = self.source_order.pop_front() else {
                // Only shared preparation remains; rebuild it rather than exceed the budget.
                self.shared_rasters.clear();
                self.shared_fitted.clear();
                break;
            };
            self.sources.remove(&key);
            self.rasters.retain(|key, _| self.sources.contains_key(key));
            self.fitted.retain(|key, _| self.sources.contains_key(key));
            self.prune_shared();
        }
    }

    /// Deterministic adapter validations, source decodes and fragment preparations.
    #[must_use]
    pub fn work_counts(&self) -> (usize, usize, usize) {
        let (decodes, preparations) = self.kitty_state.work_counts();
        (self.validations, decodes, preparations)
    }

    /// Queue every active image for protocol-specific removal.
    pub fn clear(&mut self) {
        self.reset_pending = true;
        self.left_out.clear();
        self.sources.clear();
        self.source_order.clear();
        self.fitted.clear();
        self.rasters.clear();
        self.content.clear();
        self.shared_sources.clear();
        self.shared_rasters.clear();
        self.shared_fitted.clear();
    }

    /// Emit queued removals and clear all compositor-owned host resources.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when protocol cleanup cannot be written.
    pub fn cleanup(
        &mut self,
        out: &mut impl Write,
        host_caps: &HostImageCapabilities,
    ) -> std::io::Result<()> {
        let _ = host_caps;
        let mut candidate = self.clone();
        candidate.clear();
        match candidate
            .prepare_output(out)
            .and_then(|_| candidate.kitty_state.reset(out))
        {
            Ok(()) => {
                candidate.reset_pending = false;
                #[cfg(feature = "kitty")]
                {
                    candidate.transferring = None;
                }
                *self = candidate;
                Ok(())
            }
            Err(error) => {
                self.invalidate_after_failed_output(&candidate);
                Err(error)
            }
        }
    }
}

// Retain a lossless wire representation only when smaller than RGBA.
#[cfg(feature = "kitty")]
fn encode_fitted_png(payload: &mut ImagePayload) {
    encode_fitted_png_with_compression(payload, bmux_raster::png::Compression::Balanced);
}

#[cfg(feature = "kitty")]
fn encode_fitted_png_with_compression(
    payload: &mut ImagePayload,
    compression: bmux_raster::png::Compression,
) {
    let pixels = payload.pixels.as_ref().expect("fitted pixels");
    if let Some(png) = crate::compositor::clipping::encode_rgba_png_smaller(pixels, compression) {
        payload.raw = Some(png.into());
    }
}

// Rasterize the allocated fit once per source/geometry/metric revision. Letterbox
// pixels keep fractional-cell sizing exact; protocol emitters retain one geometry.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Values are bounded by the allocation and byte limit below.
#[cfg(test)]
fn contain_payload(
    placement: &bmux_tui::image::ImagePlacement,
    source: &ImagePayload,
    caps: &HostImageCapabilities,
    config: &ImageConfig,
) -> Result<ImagePayload, TuiImageError> {
    contain_payload_cancellable(placement, source, caps, config, None)
}

// Synchronous PNG intake historically had a 512 MiB native decoder limit,
// independent of the configured encoded and expanded RGBA8 byte limits.
const NATIVE_PNG_LIMIT: usize = 512 * 1024 * 1024;

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Bounded allocation coordinates.
fn contain_payload_cancellable(
    placement: &bmux_tui::image::ImagePlacement,
    source: &ImagePayload,
    caps: &HostImageCapabilities,
    config: &ImageConfig,
    cancelled: Option<&switchy_thread::sync::atomic::AtomicBool>,
) -> Result<ImagePayload, TuiImageError> {
    let (cw, ch) = caps.fitting_cell_size();
    let cw = u32::from(cw);
    let ch = u32::from(ch);
    let width = u32::from(placement.destination.width) * cw;
    let height = u32::from(placement.destination.height) * ch;
    let count = (u64::from(width) * u64::from(height)).saturating_mul(4);
    if count > u64::try_from(config.max_image_bytes).unwrap_or(u64::MAX) {
        return Err(invalid(
            &placement.key,
            "contained output exceeds configured byte limit",
        ));
    }
    let fit = placement.pixel_rect(f64::from(cw), f64::from(ch));
    let fit_width = fit.width.round().max(1.0) as u32;
    let fit_height = fit.height.round().max(1.0) as u32;
    if (u64::from(fit_width) * u64::from(fit_height)).saturating_mul(4)
        > u64::try_from(config.max_image_bytes).unwrap_or(u64::MAX)
    {
        return Err(invalid(
            &placement.key,
            "fitted image exceeds configured byte limit",
        ));
    }
    let pixels = source.pixels.as_ref().expect("validated pixels");
    // The synchronous path historically filtered native PNG samples before converting
    // to RGBA8. IHDR bit depth is at byte 24; the PNG reader validates the header.
    let fitted = if cancelled.is_none()
        && pixels.format == PixelFormat::Png
        && pixels.data.get(24) == Some(&16)
        && (pixels.width, pixels.height) != (fit_width, fit_height)
    {
        bmux_raster::transforms::lanczos3_png16(
            &pixels.data,
            (pixels.width, pixels.height),
            (fit_width, fit_height),
            NATIVE_PNG_LIMIT,
        )?
    } else {
        let decoded = match pixels.format {
            PixelFormat::Rgb8 | PixelFormat::Rgba8 => bmux_raster::transforms::from_pixels(
                pixels.width,
                pixels.height,
                if pixels.format == PixelFormat::Rgb8 {
                    3
                } else {
                    4
                },
                pixels.data.clone(),
            )?,
            PixelFormat::Png if cancelled.is_some() => {
                let token = cancelled.expect("checked token");
                let rgba = crate::compositor::clipping::decode_png_cancellable(
                    &pixels.data,
                    config.max_image_bytes,
                    || token.load(switchy_thread::sync::atomic::Ordering::Acquire),
                )?;
                bmux_raster::Raster {
                    width: rgba.width,
                    height: rgba.height,
                    rgba: rgba.data,
                }
            }
            PixelFormat::Png => bmux_raster::decode(
                &pixels.data,
                pixels.width,
                pixels.height,
                NATIVE_PNG_LIMIT as u64,
            )
            .map_err(|error| invalid(&placement.key, format!("PNG decode failed: {error}")))?,
        };
        if cancelled.is_some()
            && [decoded.width, decoded.height, fit_width, fit_height]
                .into_iter()
                .any(|n| n > 4096)
        {
            return Err(std::io::Error::other("invalid resize dimensions").into());
        }
        bmux_raster::transforms::lanczos3(&decoded, fit_width, fit_height, || {
            cancelled
                .is_some_and(|token| token.load(switchy_thread::sync::atomic::Ordering::Acquire))
        })?
    };
    let mut canvas = bmux_raster::transforms::blank(width, height)?;
    bmux_raster::transforms::overlay(
        &mut canvas,
        &fitted,
        (fit.x - f64::from(placement.destination.x) * f64::from(cw)).round() as i64,
        (fit.y - f64::from(placement.destination.y) * f64::from(ch)).round() as i64,
    )?;
    Ok(ImagePayload {
        raw: None,
        pixels: Some(PixelBuffer {
            width,
            height,
            format: PixelFormat::Rgba8,
            data: canvas.rgba,
        }),
    })
}

// Callers validate allocation coverage before rendering, so relative coordinates
// are nonnegative and bounded by the allocation's u16 dimensions.
fn relative_destination(placement: &bmux_tui::image::ImagePlacement) -> bmux_tui::geometry::Rect {
    let bounds = placement
        .allocation
        .unwrap_or_else(|| placement.destination.into());
    bmux_tui::geometry::Rect::new(
        u16::try_from(i64::from(placement.destination.x) - i64::from(bounds.x))
            .expect("validated allocation x"),
        u16::try_from(i64::from(placement.destination.y) - i64::from(bounds.y))
            .expect("validated allocation y"),
        placement.destination.width,
        placement.destination.height,
    )
}

/// Cells a raster image was written over.
#[derive(Clone, Debug)]
struct RasterFootprint {
    key: ImageKey,
    area: bmux_tui::geometry::Rect,
    /// Whether the image is there; if not, what is left of it wants repair.
    shown: bool,
}

/// The cells a raster image is written over.
fn raster_footprint(
    image: &bmux_tui::image::ImagePlacement,
    terminal: bmux_tui::geometry::Rect,
) -> bmux_tui::geometry::Rect {
    image
        .destination
        .intersection(image.clip)
        .intersection(terminal)
}

fn clipped_destination(
    destination: bmux_tui::geometry::Rect,
    clip: bmux_tui::geometry::Rect,
    terminal: bmux_tui::geometry::Rect,
) -> Option<bmux_tui::geometry::Rect> {
    let visible = destination.intersection(clip).intersection(terminal);
    if visible.is_empty() {
        return None;
    }
    Some(visible)
}

#[cfg(test)]
fn decode_payload(
    key: &ImageKey,
    payload: &TuiImagePayload,
    config: &ImageConfig,
) -> Result<ImagePayload, TuiImageError> {
    decode_payload_cancellable(key, payload, config, &[], None)
}

fn decode_payload_cancellable(
    key: &ImageKey,
    payload: &TuiImagePayload,
    config: &ImageConfig,
    checked: &[TuiImagePayload],
    cancelled: Option<&switchy_thread::sync::atomic::AtomicBool>,
) -> Result<ImagePayload, TuiImageError> {
    let (bytes, width, height, format) = match payload {
        TuiImagePayload::Pixels {
            bytes,
            width,
            height,
            format,
        } => {
            validate_pixels(key, bytes, *width, *height, *format, config.max_image_bytes)?;
            let format = match format {
                ImagePixelFormat::Rgb8 => PixelFormat::Rgb8,
                ImagePixelFormat::Rgba8 | ImagePixelFormat::Rgba8Opaque => PixelFormat::Rgba8,
            };
            (bytes.clone(), *width, *height, format)
        }
        TuiImagePayload::Png {
            bytes,
            width,
            height,
        } => {
            if bytes.len() > config.max_image_bytes {
                return Err(invalid(
                    key,
                    "encoded payload exceeds configured byte limit",
                ));
            }
            if (u64::from(*width) * u64::from(*height))
                .checked_mul(4)
                .is_none_or(|n| n > config.max_image_bytes as u64)
            {
                return Err(invalid(key, "decoded pixels exceed configured byte limit"));
            }
            let checked = checked.iter().any(|checked| {
                matches!(checked, TuiImagePayload::Png { bytes: known, width: w, height: h }
                    if Arc::ptr_eq(known, bytes) && (w, h) == (width, height))
            });
            if checked {
                // Decoded once when it arrived.
            } else if let Some(token) = cancelled {
                let rgba = crate::compositor::clipping::decode_png_cancellable(
                    bytes,
                    config.max_image_bytes,
                    || token.load(switchy_thread::sync::atomic::Ordering::Acquire),
                )?;
                if rgba.width != *width || rgba.height != *height {
                    return Err(invalid(
                        key,
                        "declared dimensions do not match decoded PNG dimensions",
                    ));
                }
            } else {
                bmux_raster::validate_png(bytes, *width, *height, NATIVE_PNG_LIMIT as u64)
                    .map_err(|error| invalid(key, format!("PNG decode failed: {error}")))?;
            }
            (bytes.clone(), *width, *height, PixelFormat::Png)
        }
    };

    Ok(ImagePayload {
        raw: None,
        pixels: Some(PixelBuffer {
            width,
            height,
            format,
            data: bytes.to_vec(),
        }),
    })
}

fn validate_pixels(
    key: &ImageKey,
    bytes: &[u8],
    width: u32,
    height: u32,
    format: ImagePixelFormat,
    max_bytes: usize,
) -> Result<(), TuiImageError> {
    let bytes_per_pixel = match format {
        ImagePixelFormat::Rgb8 => 3_u64,
        ImagePixelFormat::Rgba8 | ImagePixelFormat::Rgba8Opaque => 4_u64,
    };
    let expected = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|pixels| pixels.checked_mul(bytes_per_pixel))
        .and_then(|bytes| usize::try_from(bytes).ok())
        .ok_or_else(|| invalid(key, "pixel dimensions overflow"))?;
    if expected != bytes.len() {
        return Err(invalid(key, "pixel byte length does not match dimensions"));
    }
    if expected > max_bytes {
        return Err(invalid(key, "pixel payload exceeds configured byte limit"));
    }
    Ok(())
}

fn invalid(key: &ImageKey, reason: impl Into<String>) -> TuiImageError {
    TuiImageError::InvalidPayload {
        key: key.clone(),
        reason: reason.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::TuiImageCompositor;
    use crate::compositor::clipping::crop_to_visible;
    use bmux_tui::geometry::Rect;
    use bmux_tui::image::{
        ImageContribution, ImageKey, ImageLifecycle, ImagePayload, ImagePixelFormat, ImagePlacement,
    };
    use bmux_tui::image_scene::ImageScene;
    #[cfg(feature = "sixel")]
    use std::sync::Arc;

    use crate::compositor::PaneRect;
    use crate::config::ImageConfig;
    use crate::host_caps::HostImageCapabilities;

    #[cfg(all(feature = "kitty", target_os = "linux"))]
    #[test]
    fn shared_memory_public_hooks_share_candidate_ack_not_connection_eligibility() {
        let now = std::time::Instant::now();
        let caps = kitty_caps();
        let terminal = PaneRect {
            x: 0,
            y: 0,
            w: 40,
            h: 20,
        };
        let config = ImageConfig::default();
        let mut scene = ImageScene::default();
        scene.reconcile(&[ImageContribution::Present(placement(
            "cover",
            Rect::new(0, 0, 8, 4),
            Rect::new(0, 0, 40, 20),
            91,
        ))]);
        let mut committed = TuiImageCompositor::new();
        let mut direct_candidate = committed.clone();
        let mut direct = Vec::new();
        direct_candidate
            .render(&mut direct, &scene, terminal, &caps, &config)
            .unwrap();
        assert!(String::from_utf8_lossy(&direct).contains("a=t"));
        assert!(!String::from_utf8_lossy(&direct).contains("t=s"));
        drop(direct_candidate);

        // Build probe bytes in the same output queue as ordinary frames. This
        // test never opens stdout or a TTY and never runs a concurrent writer.
        let mut ordered = b"previous-output".to_vec();
        assert!(
            committed
                .begin_shared_memory_probe(&mut ordered, now)
                .unwrap()
        );
        assert!(ordered.starts_with(b"previous-output\x1b\\\x1b_Ga=q,t=s"));
        let command = String::from_utf8_lossy(&ordered);
        let probe_id = command
            .split_once(",i=")
            .unwrap()
            .1
            .split(',')
            .next()
            .unwrap();
        let encoded = command
            .split_once(';')
            .unwrap()
            .1
            .strip_suffix("\x1b\\")
            .unwrap();
        let name =
            String::from_utf8(crate::codec::kitty::base64_decode(encoded.as_bytes())).unwrap();
        let path = std::path::Path::new("/dev/shm").join(&name[1..]);
        let mut candidate = committed.clone();
        let other = TuiImageCompositor::new();
        let mut other_candidate = other.clone();
        let ack = format!("\x1b_Gi={probe_id};OK\x1b\\");
        assert!(!other_candidate.handle_shared_memory_reply(ack.as_bytes(), now));
        assert!(!candidate.handle_shared_memory_reply(b"user input", now));
        assert!(path.exists());
        // ACK reaches the committed owner while a presentation clone exists.
        assert!(committed.handle_shared_memory_reply(ack.as_bytes(), now));
        assert!(!path.exists());
        let mut shm = Vec::new();
        candidate
            .render(&mut shm, &scene, terminal, &caps, &config)
            .unwrap();
        let shm = String::from_utf8(shm).unwrap();
        assert!(shm.contains("a=t,t=s"));
        assert!(shm.contains("a=p"));
        // Same 8x4 RGBA fixture and placement. This compares emitted bytes,
        // not latency, terminal rendering or system-wide memory traffic.
        assert!(shm.len() < direct.len());
        eprintln!(
            "same-image wire bytes: direct={} shm={} probe={}",
            direct.len(),
            shm.len(),
            ordered.len() - b"previous-output".len()
        );
        let upload = shm.split_once("a=t,t=s").unwrap().1;
        let encoded = upload
            .split_once(';')
            .unwrap()
            .1
            .split_once("\x1b\\")
            .unwrap()
            .0;
        let name =
            String::from_utf8(crate::codec::kitty::base64_decode(encoded.as_bytes())).unwrap();
        let upload_path = std::path::Path::new("/dev/shm").join(&name[1..]);
        assert_eq!(std::fs::read(&upload_path).unwrap(), vec![91; 8 * 4 * 4]);
        let mut isolated = Vec::new();
        other_candidate
            .render(&mut isolated, &scene, terminal, &caps, &config)
            .unwrap();
        assert!(!String::from_utf8_lossy(&isolated).contains("t=s"));
        drop(candidate); // Pending upload lease remains owned by committed.
        assert!(upload_path.exists());
        committed.expire_shared_memory(now + std::time::Duration::from_secs(3));
        assert!(!upload_path.exists());
        committed.abort_shared_memory();
    }

    #[cfg(feature = "kitty")]
    #[test]
    fn render_cancellable_precancel_does_not_advance_actual_image_state() {
        use switchy_thread::sync::atomic::AtomicBool;
        let mut compositor = TuiImageCompositor::new();
        let mut scene = ImageScene::default();
        scene.reconcile(&[ImageContribution::Present(placement(
            "cancelled-cover",
            Rect::new(0, 0, 8, 4),
            Rect::new(0, 0, 40, 20),
            91,
        ))]);
        let cancelled = std::sync::Arc::new(AtomicBool::new(true));
        let mut bytes = b"existing-output".to_vec();
        let error = compositor
            .render_cancellable(
                &mut bytes,
                &scene,
                PaneRect {
                    x: 0,
                    y: 0,
                    w: 40,
                    h: 20,
                },
                &kitty_caps(),
                &ImageConfig::default(),
                Some(cancelled),
            )
            .unwrap_err();
        assert!(matches!(error, super::TuiImageError::Cancelled));
        assert_eq!(bytes, b"existing-output");
        assert!(compositor.sources.is_empty());
        assert!(compositor.fitted.is_empty());
        assert!(compositor.rasters.is_empty());
        assert!(compositor.kitty_state.resources.is_empty());
    }

    #[cfg(feature = "kitty")]
    #[test]
    fn actual_render_cancellation_after_output_begins_does_not_commit_sources() {
        use switchy_thread::sync::atomic::{AtomicBool, Ordering};
        struct CancelOnWrite(std::sync::Arc<AtomicBool>);
        impl std::io::Write for CancelOnWrite {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.store(true, Ordering::Release);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let flag = std::sync::Arc::new(AtomicBool::new(false));
        let mut compositor = TuiImageCompositor::new();
        let mut scene = ImageScene::default();
        scene.reconcile(&[ImageContribution::Present(placement(
            "cancel-cover",
            Rect::new(0, 0, 8, 4),
            Rect::new(0, 0, 40, 20),
            91,
        ))]);
        let error = compositor
            .render_cancellable(
                &mut CancelOnWrite(flag.clone()),
                &scene,
                PaneRect {
                    x: 0,
                    y: 0,
                    w: 40,
                    h: 20,
                },
                &kitty_caps(),
                &ImageConfig::default(),
                Some(flag),
            )
            .unwrap_err();
        assert!(matches!(error, super::TuiImageError::Cancelled));
        assert!(compositor.sources.is_empty());
        assert!(compositor.kitty_state.resources.is_empty());
    }

    #[cfg(feature = "kitty")]
    #[test]
    fn placement_keys_share_content_not_geometry_or_lifetime() {
        let caps = HostImageCapabilities {
            kitty_graphics: true,
            cell_pixel_width: 1,
            cell_pixel_height: 1,
            ..Default::default()
        };
        let terminal = PaneRect {
            x: 0,
            y: 0,
            w: 40,
            h: 20,
        };
        let config = ImageConfig::default();
        let mut compositor = TuiImageCompositor::new();
        let mut scene = ImageScene::default();
        let mut first = placement("first", Rect::new(3, 2, 8, 4), Rect::new(0, 0, 40, 20), 37);
        first.allocation = Some(first.destination.into());
        let mut second = first.clone();
        second.key = ImageKey::new("second");
        second.clip = Rect::new(3, 2, 4, 2);
        scene.reconcile(&[
            ImageContribution::Present(first.clone()),
            ImageContribution::Present(second.clone()),
        ]);
        let mut output = Vec::new();
        compositor
            .render(&mut output, &scene, terminal, &caps, &config)
            .unwrap();
        let output = String::from_utf8(output).unwrap();
        assert_eq!(output.matches("a=t").count(), 1);
        assert_eq!(output.matches("a=p").count(), 2);
        assert_eq!(output.matches("\x1b[3;4H").count(), 4);
        assert!(output.contains("x=0,y=0,w=8,h=4"));
        assert!(output.contains("x=0,y=0,w=4,h=2"));
        assert_eq!(compositor.kitty_state.resources.len(), 1);

        scene.reconcile(&[ImageContribution::Present(second)]);
        let mut output = Vec::new();
        compositor
            .render(&mut output, &scene, terminal, &caps, &config)
            .unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(!output.contains("a=t"));
        assert_eq!(output.matches("a=p").count(), 1);
        assert_eq!(output.matches("a=d,d=i").count(), 1);
        assert!(!output.contains("a=d,d=I"));
        assert!(output.contains("x=0,y=0,w=4,h=2"));
    }

    #[cfg(feature = "kitty")]
    #[test]
    fn deduplicated_candidate_write_and_flush_failures_do_not_commit() {
        struct FailAfter(usize);
        impl std::io::Write for FailAfter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                if self.0 == 0 {
                    return Err(std::io::Error::other("injected partial output"));
                }
                let written = self.0.min(bytes.len());
                self.0 -= written;
                Ok(written)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::Error::other("injected flush failure"))
            }
        }
        let caps = kitty_caps();
        let terminal = PaneRect {
            x: 0,
            y: 0,
            w: 40,
            h: 20,
        };
        let config = ImageConfig::default();
        let mut committed = TuiImageCompositor::new();
        let mut scene = ImageScene::default();
        scene.reconcile(&[
            ImageContribution::Present(placement(
                "first",
                Rect::new(0, 0, 8, 4),
                Rect::new(0, 0, 40, 20),
                91,
            )),
            ImageContribution::Present(placement(
                "second",
                Rect::new(0, 0, 8, 4),
                Rect::new(0, 0, 40, 20),
                91,
            )),
        ]);
        assert!(
            committed
                .render(&mut FailAfter(20), &scene, terminal, &caps, &config)
                .is_err()
        );
        assert!(committed.sources.is_empty());
        assert!(committed.kitty_state.resources.is_empty());
        // Outer presentation owners stage successful writes until flush succeeds.
        let mut candidate = committed.clone();
        let mut bytes = Vec::new();
        candidate
            .render(&mut bytes, &scene, terminal, &caps, &config)
            .unwrap();
        assert!(std::io::Write::flush(&mut FailAfter(0)).is_err());
        committed.invalidate_after_failed_output(&candidate);
        assert!(committed.kitty_state.resources.is_empty());
        assert!(committed.sources.is_empty());
        let mut retry = Vec::new();
        committed
            .render(&mut retry, &scene, terminal, &caps, &config)
            .unwrap();
        let retry = String::from_utf8(retry).unwrap();
        assert!(retry.find("d=I").unwrap() < retry.find("a=t").unwrap());
        assert_eq!(retry.matches("a=t").count(), 1);
        assert_eq!(retry.matches("a=p").count(), 2);
        assert_eq!(committed.kitty_state.resources.len(), 1);
    }

    #[cfg(feature = "kitty")]
    #[test]
    fn frozen_warm_candidate_forks_repair_and_retry_without_stale_binding() {
        let caps = kitty_caps();
        let terminal = PaneRect {
            x: 0,
            y: 0,
            w: 40,
            h: 20,
        };
        let config = ImageConfig::default();
        let mut placed = placement(
            "frozen-fork",
            Rect::new(0, 0, 8, 4),
            Rect::new(0, 0, 40, 20),
            0,
        );
        placed.payload = transition_png();
        placed.fit = bmux_tui::image::ImageFit::Contain;
        let mut scene = ImageScene::default();
        scene.reconcile(&[ImageContribution::Present(placed.clone())]);
        let mut committed = TuiImageCompositor::new();
        committed
            .render(&mut Vec::new(), &scene, terminal, &caps, &config)
            .unwrap();
        // Both forks share immutable preparation but not committed residency.
        let mut success = committed.clone();
        let mut discarded = committed.clone();
        placed.destination.x = 1;
        scene.reconcile(&[ImageContribution::Present(placed)]);
        let mut success_bytes = Vec::new();
        success
            .render(&mut success_bytes, &scene, terminal, &caps, &config)
            .unwrap();
        discarded
            .render(&mut Vec::new(), &scene, terminal, &caps, &config)
            .unwrap();
        // Model enclosing flush failure: its bytes may have reached the host.
        committed.invalidate_after_failed_output(&discarded);
        let mut retry_bytes = Vec::new();
        committed
            .render(&mut retry_bytes, &scene, terminal, &caps, &config)
            .unwrap();
        let retry = String::from_utf8_lossy(&retry_bytes);
        assert!(retry.find("d=I").unwrap() < retry.find("a=t").unwrap());
        // The retry rebound the shared hint to its new generation. The success
        // fork must reject that hint, revalidate exactly, then remain reusable.
        let mut fork_bytes = Vec::new();
        success
            .render(&mut fork_bytes, &scene, terminal, &caps, &config)
            .unwrap();
        assert!(String::from_utf8_lossy(&fork_bytes).contains("a=p"));
        assert!(!String::from_utf8_lossy(&fork_bytes).contains("a=t"));
        crate::model::test_work::take();
        success
            .render(&mut Vec::new(), &scene, terminal, &caps, &config)
            .unwrap();
        let work = crate::model::test_work::take();
        assert_eq!(work.hash_bytes, 0);
        assert_eq!(work.equality_bytes, 0);
    }

    #[cfg(feature = "kitty")]
    fn distinct_pressure_png(value: u8) -> ImagePayload {
        let mut pixels = vec![value; 8 * 4 * 4];
        for alpha in pixels.iter_mut().skip(3).step_by(4) {
            *alpha = 255;
        }
        let bytes = bmux_raster::encode_png(8, 4, 4, &pixels).unwrap();
        ImagePayload::Png {
            bytes: bytes.into(),
            width: 8,
            height: 4,
        }
    }

    #[cfg(feature = "kitty")]
    #[test]
    fn contain_predeclares_late_sources_and_fitted_rasters_before_upload() {
        for fitted in [false, true] {
            let caps = HostImageCapabilities {
                kitty_graphics: true,
                cell_pixel_width: 1,
                cell_pixel_height: 1,
                ..Default::default()
            };
            let terminal = PaneRect {
                x: 0,
                y: 0,
                w: 80,
                h: 40,
            };
            let config = ImageConfig::default();
            let mut compositor = TuiImageCompositor::new();
            let mut scene = ImageScene::default();
            let mut hot = placement(
                "z-hot",
                Rect::new(0, 0, if fitted { 9 } else { 8 }, 4),
                Rect::new(0, 0, 80, 40),
                0,
            );
            hot.fit = bmux_tui::image::ImageFit::Contain;
            hot.payload = transition_png();
            // Make the hot image the oldest host ID, despite its late scene key.
            scene.reconcile(&[ImageContribution::Present(hot.clone())]);
            compositor
                .render(&mut Vec::new(), &scene, terminal, &caps, &config)
                .unwrap();
            let hot_id = if fitted {
                compositor.fitted[&hot.key].1.id
            } else {
                compositor.sources[&hot.key].2.id
            };
            let hot_host = compositor.kitty_state.transmitted[&hot_id];
            let mut all = vec![ImageContribution::Present(hot.clone())];
            for index in 0..127 {
                let mut cold = hot.clone();
                cold.key = ImageKey::new(format!("b-cold-{index:03}"));
                // Residency pressure requires distinct content, not aliases of
                // the hot PNG (equal payloads now deliberately share a resource).
                cold.payload = distinct_pressure_png(u8::try_from(index).unwrap());
                all.push(ImageContribution::Present(cold));
            }
            scene.reconcile(&all);
            compositor
                .render(&mut Vec::new(), &scene, terminal, &caps, &config)
                .unwrap();
            assert_eq!(compositor.kitty_state.transmitted.len(), 128);
            let before = compositor.work_counts();
            let mut new = hot.clone();
            new.key = ImageKey::new("a-new");
            new.payload = distinct_pressure_png(200);
            scene.reconcile(&[
                ImageContribution::Present(new),
                ImageContribution::Present(hot),
            ]);
            let mut output = Vec::new();
            compositor
                .render(&mut output, &scene, terminal, &caps, &config)
                .unwrap();
            assert_eq!(compositor.kitty_state.transmitted[&hot_id], hot_host);
            assert_eq!(compositor.work_counts().0, before.0 + 1);
            assert_eq!(String::from_utf8_lossy(&output).matches("a=t").count(), 1);
            assert_eq!(compositor.kitty_state.transmitted.len(), 128);
        }
    }

    #[cfg(feature = "kitty")]
    #[test]
    fn contain_hot_sources_survive_page_cache_pressure() {
        let caps = kitty_caps();
        let terminal = PaneRect {
            x: 0,
            y: 0,
            w: 80,
            h: 40,
        };
        let config = ImageConfig::default();
        let mut compositor = TuiImageCompositor::new();
        let mut scene = ImageScene::default();
        let mut hot = placement("a-hot", Rect::new(0, 0, 8, 4), Rect::new(0, 0, 80, 40), 7);
        hot.fit = bmux_tui::image::ImageFit::Contain;
        hot.payload = transition_png();
        for page in 0..140 {
            let mut cold = hot.clone();
            cold.key = ImageKey::new(format!("z-page-{page:03}"));
            cold.destination.y = 8;
            scene.reconcile(&[
                ImageContribution::Present(hot.clone()),
                ImageContribution::Present(cold),
            ]);
            compositor
                .render(&mut Vec::new(), &scene, terminal, &caps, &config)
                .unwrap();
        }
        let before = compositor.work_counts();
        let mut output = Vec::new();
        compositor
            .render(&mut output, &scene, terminal, &caps, &config)
            .unwrap();
        eprintln!(
            "warm cache pressure validations: {} -> {}; output bytes: {}",
            before.0,
            compositor.work_counts().0,
            output.len()
        );
        assert_eq!(
            compositor.work_counts(),
            before,
            "warm sources must not be revalidated after visiting >128 resources"
        );
        assert!(!String::from_utf8_lossy(&output).contains("a=t"));
        assert!(compositor.sources.len() <= 128);
    }

    #[cfg(feature = "kitty")]
    #[test]
    fn retained_allocation_scroll_preserves_fit_pixels_and_upload() {
        // Cover is represented by the adapter's pre-cropped payload + Stretch.
        for fit in [
            bmux_tui::image::ImageFit::Contain,
            bmux_tui::image::ImageFit::Stretch,
        ] {
            let caps = HostImageCapabilities {
                kitty_graphics: true,
                cell_pixel_width: 1,
                cell_pixel_height: 1,
                ..Default::default()
            };
            let terminal = PaneRect {
                x: 0,
                y: 0,
                w: 20,
                h: 20,
            };
            let config = ImageConfig::default();
            let mut compositor = TuiImageCompositor::new();
            let mut scene = ImageScene::default();
            let mut placed = placement(
                "retained",
                Rect::new(0, 0, 7, 5),
                Rect::new(0, 0, 20, 20),
                0,
            );
            placed.payload = transition_png();
            placed.fit = fit;
            let mut uploaded = std::collections::BTreeMap::new();
            let mut source_id = None;
            for offset in [0, 1, 2, 1, 0] {
                placed.allocation = Some(bmux_tui::image::ImageBounds {
                    x: 0,
                    y: -offset,
                    width: 7,
                    height: 5,
                });
                placed.destination.height = 5 - u16::try_from(offset).unwrap();
                scene.reconcile(&[ImageContribution::Present(placed.clone())]);
                let mut output = Vec::new();
                compositor
                    .render(&mut output, &scene, terminal, &caps, &config)
                    .unwrap();
                let commands = String::from_utf8(output).unwrap();
                let placements = displayable_kitty_placements(&commands, &mut uploaded);
                assert_eq!(placements.len(), 1);
                let full = &compositor.fitted[&placed.key].1;
                if let Some(id) = source_id {
                    assert_eq!(full.id, id);
                    assert!(!commands.contains("a=t"));
                }
                source_id = Some(full.id);
                let crop = placements[0].source_rect.unwrap();
                let pixels = full.payload.pixels.as_ref().unwrap();
                let full = bmux_raster::transforms::from_pixels(
                    pixels.width,
                    pixels.height,
                    4,
                    pixels.data.clone(),
                )
                .unwrap();
                let actual = cropped_rgba(&full, crop.x, crop.y, crop.width, crop.height);
                let source = &compositor.sources[&placed.key].2;
                let expected =
                    super::contain_payload(&placed, &source.payload, &caps, &config).unwrap();
                assert_eq!(
                    &actual,
                    &expected.pixels.unwrap().data,
                    "fit={fit:?}, offset={offset}"
                );
            }
            assert_eq!(uploaded.len(), 1);
        }
    }

    #[cfg(feature = "kitty")]
    fn shared_test_caps() -> (HostImageCapabilities, PaneRect, ImageConfig) {
        (
            HostImageCapabilities {
                kitty_graphics: true,
                cell_pixel_width: 1,
                cell_pixel_height: 1,
                ..Default::default()
            },
            PaneRect {
                x: 0,
                y: 0,
                w: 40,
                h: 20,
            },
            ImageConfig::default(),
        )
    }

    #[cfg(feature = "kitty")]
    fn contained_owner(key: &str, column: u16, payload: ImagePayload) -> ImagePlacement {
        let mut placed = placement(key, Rect::new(column, 2, 5, 3), Rect::new(0, 0, 40, 20), 0);
        placed.fit = bmux_tui::image::ImageFit::Contain;
        placed.allocation = Some(bmux_tui::image::ImageBounds {
            x: i32::from(column),
            y: 1,
            width: 5,
            height: 4,
        });
        placed.payload = payload;
        placed
    }

    #[cfg(feature = "kitty")]
    #[test]
    fn owners_of_one_payload_allocation_share_preparation_not_identity() {
        let (caps, terminal, config) = shared_test_caps();
        let shared = transition_png();
        let render = |shared_allocation: bool| {
            let mut compositor = TuiImageCompositor::new();
            let mut scene = ImageScene::default();
            let placements: Vec<_> = (0..6_u16)
                .map(|index| {
                    let payload = if shared_allocation {
                        shared.clone()
                    } else {
                        transition_png()
                    };
                    ImageContribution::Present(contained_owner(
                        &format!("owner-{index}"),
                        index * 6,
                        payload,
                    ))
                })
                .collect();
            scene.reconcile(&placements);
            let mut output = Vec::new();
            compositor
                .render(&mut output, &scene, terminal, &caps, &config)
                .unwrap();
            let mut uploaded = std::collections::BTreeMap::new();
            let commands = String::from_utf8(output).unwrap();
            let placed = displayable_kitty_placements(&commands, &mut uploaded).len();
            (compositor, placed, uploaded.len())
        };
        let (shared_compositor, shared_placed, shared_uploads) = render(true);
        let (separate, separate_placed, separate_uploads) = render(false);
        // Identical bytes: the host already deduplicates uploads by content.
        assert_eq!((shared_placed, shared_uploads), (6, 1));
        assert_eq!((separate_placed, separate_uploads), (6, 1));
        assert_eq!(shared_compositor.work_counts().0, 1, "one validation");
        assert_eq!(separate.work_counts().0, 6, "distinct allocations validate");
        let ids: std::collections::BTreeSet<_> = shared_compositor
            .sources
            .values()
            .map(|(_, _, image)| image.id)
            .chain(shared_compositor.fitted.values().map(|(_, image)| image.id))
            .collect();
        assert_eq!(ids.len(), 12, "every owner keeps distinct identities");
        assert_eq!(shared_compositor.fitted.len(), 6);
        for (key, (_, fitted)) in &shared_compositor.fitted {
            assert_eq!(fitted.payload, separate.fitted[key].1.payload);
            assert_eq!(
                shared_compositor.sources[key].2.payload,
                separate.sources[key].2.payload
            );
        }
        assert_eq!(shared_compositor.shared_sources.len(), 1);
        assert_eq!(shared_compositor.shared_fitted.len(), 1);
        let mut cleared = shared_compositor;
        cleared.clear();
        assert!(cleared.content.is_empty());
        assert!(cleared.shared_sources.is_empty());
        assert!(cleared.shared_rasters.is_empty());
        assert!(cleared.shared_fitted.is_empty());
    }

    #[cfg(feature = "kitty")]
    #[test]
    fn shared_preparation_is_released_with_its_last_retained_source() {
        let (caps, terminal, config) = shared_test_caps();
        let mut compositor = TuiImageCompositor::new();
        let mut scene = ImageScene::default();
        let first = transition_png();
        scene.reconcile(&[ImageContribution::Present(contained_owner(
            "owner",
            0,
            first.clone(),
        ))]);
        compositor
            .render(&mut Vec::new(), &scene, terminal, &caps, &config)
            .unwrap();
        let identity = super::content_identity(&first, config.max_image_bytes);
        assert!(compositor.shared_sources.contains_key(&identity));
        assert!(compositor.shared_fitted.keys().any(|key| key.0 == identity));
        // The only owner replaces its content: the old allocation is unindexed.
        // (Equal bytes in a new allocation are deliberately an unchanged source.)
        let replacement =
            bmux_raster::encode_png(8, 4, 4, &[200, 20, 20, 255].repeat(8 * 4)).unwrap();
        scene.reconcile(&[ImageContribution::Present(contained_owner(
            "owner",
            0,
            ImagePayload::Png {
                bytes: replacement.into(),
                width: 8,
                height: 4,
            },
        ))]);
        compositor
            .render(&mut Vec::new(), &scene, terminal, &caps, &config)
            .unwrap();
        assert!(!compositor.shared_sources.contains_key(&identity));
        assert_eq!(compositor.shared_sources.len(), 1);
        assert_eq!(compositor.content.len(), 1);
        assert!(compositor.shared_fitted.keys().all(|key| key.0 != identity));
        assert!(
            compositor
                .shared_rasters
                .keys()
                .all(|key| key.0 != identity)
        );
    }

    #[cfg(feature = "kitty")]
    #[test]
    fn concurrent_raster_preparation_matches_serial_preparation() {
        // Non-integral cell metrics force allocation rasters (sub-cell letterboxing).
        let caps = HostImageCapabilities {
            kitty_graphics: true,
            cell_pixel_width: 7,
            cell_pixel_height: 13,
            ..Default::default()
        };
        let terminal = PaneRect {
            x: 0,
            y: 0,
            w: 40,
            h: 20,
        };
        let config = ImageConfig::default();
        let owners: Vec<_> = (0..5_u8)
            .map(|index| {
                // Distinct content per owner; the left half carries the marker
                // colour the placement decoder checks for.
                let mut rgba = Vec::with_capacity(8 * 4 * 4);
                for _row in 0..4 {
                    rgba.extend([20, 120, 220, 255].repeat(4));
                    rgba.extend([index * 40, 255 - index * 40, 90, 255].repeat(4));
                }
                let png = bmux_raster::encode_png(8, 4, 4, &rgba).unwrap();
                contained_owner(
                    &format!("owner-{index}"),
                    u16::from(index) * 6,
                    ImagePayload::Png {
                        bytes: png.into(),
                        width: 8,
                        height: 4,
                    },
                )
            })
            .collect();
        assert!(
            owners
                .iter()
                .all(|owner| crate::compositor::contain_needs_raster(owner, &caps)),
            "fixture must take the allocation raster path"
        );
        let render = |owners: &[ImagePlacement], compositor: &mut TuiImageCompositor| {
            let mut scene = ImageScene::default();
            scene.reconcile(
                &owners
                    .iter()
                    .cloned()
                    .map(ImageContribution::Present)
                    .collect::<Vec<_>>(),
            );
            let mut output = Vec::new();
            compositor
                .render(&mut output, &scene, terminal, &caps, &config)
                .unwrap();
            String::from_utf8(output).unwrap()
        };
        // One frame with every owner: prepared concurrently.
        let mut concurrent = TuiImageCompositor::new();
        let commands = render(&owners, &mut concurrent);
        let mut uploaded = std::collections::BTreeMap::new();
        assert_eq!(
            displayable_kitty_placements(&commands, &mut uploaded).len(),
            5
        );
        assert_eq!(uploaded.len(), 5);
        assert_eq!(concurrent.work_counts().0, 5);
        assert_eq!(concurrent.fitted.len(), 5);
        assert_eq!(
            concurrent.prefetched, 5,
            "all owners prepared before output"
        );
        // Each owner alone: one job per frame, so the serial path prepares it.
        for owner in &owners {
            let mut serial = TuiImageCompositor::new();
            render(std::slice::from_ref(owner), &mut serial);
            assert_eq!(serial.prefetched, 0, "a lone owner uses the serial path");
            let (signature, expected) = &serial.fitted[&owner.key];
            let (actual_signature, actual) = &concurrent.fitted[&owner.key];
            assert_eq!(actual.payload, expected.payload, "{:?}", owner.key);
            assert_eq!(
                (actual_signature.1, actual_signature.2, actual_signature.3),
                (signature.1, signature.2, signature.3)
            );
            assert_eq!(
                concurrent.rasters[&owner.key].1, serial.rasters[&owner.key].1,
                "retained allocation rasters match"
            );
        }
        // A warm frame prepares nothing new.
        let before = concurrent.work_counts();
        let ids: Vec<_> = concurrent
            .fitted
            .values()
            .map(|(_, image)| image.id)
            .collect();
        render(&owners, &mut concurrent);
        assert_eq!(concurrent.work_counts(), before);
        assert_eq!(
            concurrent
                .fitted
                .values()
                .map(|(_, image)| image.id)
                .collect::<Vec<_>>(),
            ids
        );
    }

    /// Adapter-owned, unchanged representations must not rescan wire bytes on
    /// warm frames. Keep this separate from the generic mutable PaneImage path,
    /// which must continue checking content rather than trusting owner IDs.
    #[cfg(feature = "kitty")]
    #[test]
    fn warm_owned_png_placement_does_not_hash_or_compare_payload_bytes() {
        let caps = HostImageCapabilities {
            kitty_graphics: true,
            cell_pixel_width: 1,
            cell_pixel_height: 1,
            ..Default::default()
        };
        let terminal = PaneRect {
            x: 0,
            y: 0,
            w: 40,
            h: 20,
        };
        let config = ImageConfig::default();
        let mut scene = ImageScene::default();
        let mut placed = placement(
            "frozen-warm",
            Rect::new(0, 0, 8, 4),
            Rect::new(0, 0, 40, 20),
            0,
        );
        placed.payload = transition_png();
        placed.fit = bmux_tui::image::ImageFit::Contain;
        scene.reconcile(&[ImageContribution::Present(placed.clone())]);
        let mut committed = TuiImageCompositor::new();
        committed
            .render(&mut Vec::new(), &scene, terminal, &caps, &config)
            .unwrap();
        let preparation = committed.work_counts();
        for x in [1, 2, 1, 0] {
            placed.destination.x = x;
            scene.reconcile(&[ImageContribution::Present(placed.clone())]);
            crate::model::test_work::take();
            let mut candidate = committed.clone();
            let mut output = Vec::new();
            candidate
                .render(&mut output, &scene, terminal, &caps, &config)
                .unwrap();
            let work = crate::model::test_work::take();
            assert_eq!(candidate.work_counts(), preparation);
            assert!(!String::from_utf8_lossy(&output).contains("a=t"));
            assert_eq!(work.clone_bytes, 0);
            assert_eq!(work.hash_bytes, 0, "warm owned PNG must not be rehashed");
            assert_eq!(
                work.equality_bytes, 0,
                "warm owned PNG must not repeat canonical byte equality"
            );
            committed = candidate;
        }
    }

    #[cfg(feature = "kitty")]
    #[test]
    fn contain_stable_fragment_keys_reuse_sources_across_scroll() {
        let caps = kitty_caps();
        let terminal = PaneRect {
            x: 0,
            y: 0,
            w: 80,
            h: 40,
        };
        let mut compositor = TuiImageCompositor::new();
        let mut scene = ImageScene::default();
        let mut before = None;
        for y in [10, 9, 8, 9, 10] {
            let mut parts = Vec::new();
            for (ordinal, x) in [0, 4].into_iter().enumerate() {
                let mut part = placement(
                    &format!("image/fragment-{ordinal}"),
                    Rect::new(x, y, 3, 3),
                    Rect::new(0, 0, 80, 40),
                    0,
                );
                part.payload = transition_png();
                part.fit = bmux_tui::image::ImageFit::Contain;
                part.allocation = Some(bmux_tui::image::ImageBounds {
                    x: 0,
                    y: i32::from(y),
                    width: 8,
                    height: 4,
                });
                parts.push(ImageContribution::Present(part));
            }
            scene.reconcile(&parts);
            let mut output = Vec::new();
            compositor
                .render(
                    &mut output,
                    &scene,
                    terminal,
                    &caps,
                    &ImageConfig::default(),
                )
                .unwrap();
            if let Some(counts) = before {
                assert_eq!(compositor.work_counts(), counts);
                assert!(!String::from_utf8_lossy(&output).contains("a=t"));
            }
            before = Some(compositor.work_counts());
        }
    }

    #[cfg(feature = "kitty")]
    #[test]
    fn contain_native_raster_alignment_transition_reuses_both_resources() {
        let caps = HostImageCapabilities {
            kitty_graphics: true,
            cell_pixel_width: 1,
            cell_pixel_height: 1,
            ..Default::default()
        };
        let terminal = PaneRect {
            x: 0,
            y: 0,
            w: 20,
            h: 20,
        };
        let mut compositor = TuiImageCompositor::new();
        let mut scene = ImageScene::default();
        let mut uploaded = std::collections::BTreeMap::new();
        let mut placed = placement(
            "alignment",
            Rect::new(0, 0, 8, 4),
            Rect::new(0, 0, 20, 20),
            0,
        );
        placed.fit = bmux_tui::image::ImageFit::Contain;
        placed.payload = transition_png();
        // 8x4 is native; 9x4 has a half-cell letterbox and needs a raster.
        for (index, width) in [8, 9, 8, 9, 8].into_iter().enumerate() {
            placed.destination.width = width;
            scene.reconcile(&[ImageContribution::Present(placed.clone())]);
            let mut output = Vec::new();
            compositor
                .render(
                    &mut output,
                    &scene,
                    terminal,
                    &caps,
                    &ImageConfig::default(),
                )
                .unwrap();
            let commands = String::from_utf8(output).unwrap();
            assert_eq!(
                displayable_kitty_placements(&commands, &mut uploaded).len(),
                1
            );
            if index > 1 {
                assert!(!commands.contains("a=t"));
            }
        }
        assert_eq!(
            uploaded.len(),
            2,
            "alignment transition uploads at most one source and one fitted raster"
        );
    }

    #[test]
    fn contain_letterboxes_and_crops_without_refitting() {
        let mut placed = placement(
            "contain",
            Rect::new(0, 0, 10, 6),
            Rect::new(0, 0, 10, 6),
            255,
        );
        placed.fit = bmux_tui::image::ImageFit::Contain;
        let config = ImageConfig::default();
        let mut caps = HostImageCapabilities {
            cell_pixel_width: 4,
            cell_pixel_height: 8,
            ..HostImageCapabilities::default()
        };
        let source = super::decode_payload(&placed.key, &placed.payload, &config).unwrap();
        let first = super::contain_payload(&placed, &source, &caps, &config).unwrap();
        let pixels = first.pixels.unwrap();
        assert_eq!((pixels.width, pixels.height), (40, 48));
        // The 2:1 source fits at 40x20, centered with 14px letterboxes.
        assert!(pixels.data[..40 * 14 * 4].iter().all(|byte| *byte == 0));
        assert!(
            pixels.data[40 * 14 * 4..40 * 34 * 4]
                .iter()
                .all(|byte| *byte == 255)
        );
        placed.allocation = Some(bmux_tui::image::ImageBounds {
            x: 0,
            y: -2,
            width: 10,
            height: 6,
        });
        placed.destination = Rect::new(0, 0, 10, 4);
        let clipped = super::contain_payload(&placed, &source, &caps, &config)
            .unwrap()
            .pixels
            .unwrap();
        assert_eq!(clipped.data, pixels.data[40 * 16 * 4..]);
        caps.cell_pixel_height = 4;
        assert_eq!(
            super::contain_payload(&placed, &source, &caps, &config)
                .unwrap()
                .pixels
                .unwrap()
                .height,
            16
        );
    }

    #[cfg(feature = "kitty")]
    #[test]
    fn fractional_letterbox_keeps_identical_raster_when_overlay_clips() {
        let bytes = bmux_raster::encode_png(20, 20, 4, &[90, 120, 150, 255].repeat(400)).unwrap();
        let mut placed = placement(
            "fractional",
            Rect::new(2, 2, 12, 7),
            Rect::new(0, 0, 80, 24),
            0,
        );
        placed.fit = bmux_tui::image::ImageFit::Contain;
        placed.payload = ImagePayload::Png {
            bytes: bytes.into(),
            width: 20,
            height: 20,
        };
        let caps = HostImageCapabilities {
            kitty_graphics: true,
            cell_pixel_width: 9,
            cell_pixel_height: 19,
            ..Default::default()
        };
        let mut compositor = TuiImageCompositor::new();
        let config = ImageConfig::default();
        let mut baseline = None;
        for clip in [
            Rect::new(0, 0, 80, 24),
            Rect::new(2, 2, 6, 7),
            Rect::new(0, 0, 80, 24),
        ] {
            placed.clip = clip;
            let mut scene = ImageScene::default();
            scene.reconcile(&[ImageContribution::Present(placed.clone())]);
            compositor
                .render(
                    &mut Vec::new(),
                    &scene,
                    PaneRect {
                        x: 0,
                        y: 0,
                        w: 80,
                        h: 24,
                    },
                    &caps,
                    &config,
                )
                .unwrap();
            let fitted = compositor
                .fitted
                .get(&placed.key)
                .expect("sub-cell fit must always use the pixel-centered raster");
            let data = &fitted.1.payload.pixels.as_ref().unwrap().data;
            if let Some(expected) = &baseline {
                assert_eq!(
                    data, expected,
                    "clipping must reuse identical positioned pixels"
                );
            } else {
                baseline = Some(data.clone());
            }
        }
    }

    #[cfg(all(feature = "kitty", feature = "sixel", feature = "iterm2"))]
    #[test]
    fn contain_renders_real_deck_pngs_across_protocols() {
        for bytes in [
            include_bytes!("../../../presentations/bmux-tour/assets/system.png").as_slice(),
            include_bytes!("../../../presentations/bmux-tour/assets/frame.png").as_slice(),
            include_bytes!("../../../presentations/bmux-tour/assets/ownership.png").as_slice(),
        ] {
            let decoded = bmux_raster::decode(bytes, 4096, 4096, 64 * 1024 * 1024).unwrap();
            let mut placed = placement(
                "deck-png",
                Rect::new(0, 0, 40, 12),
                Rect::new(0, 0, 40, 12),
                0,
            );
            placed.fit = bmux_tui::image::ImageFit::default();
            placed.payload = ImagePayload::Png {
                bytes: bytes.to_vec().into(),
                width: decoded.width,
                height: decoded.height,
            };
            let config = ImageConfig::default();
            let source = super::decode_payload(&placed.key, &placed.payload, &config).unwrap();
            assert_eq!(
                source.pixels.as_ref().unwrap().format,
                crate::model::PixelFormat::Png
            );
            let mut scene = ImageScene::default();
            scene.reconcile(&[ImageContribution::Present(placed)]);
            for (kitty_graphics, sixel, iterm2_inline) in [
                (true, false, false),
                (false, true, false),
                (false, false, true),
            ] {
                let caps = HostImageCapabilities {
                    kitty_graphics,
                    sixel,
                    iterm2_inline,
                    cell_pixel_width: 8,
                    cell_pixel_height: 16,
                    ..Default::default()
                };
                let mut compositor = TuiImageCompositor::new();
                let mut output = Vec::new();
                compositor
                    .render(
                        &mut output,
                        &scene,
                        PaneRect {
                            x: 0,
                            y: 0,
                            w: 40,
                            h: 12,
                        },
                        &caps,
                        &config,
                    )
                    .unwrap();
                assert!(!output.is_empty());
                let native = kitty_graphics && compositor.fitted.is_empty();
                let id = if native {
                    assert!(String::from_utf8_lossy(&output).contains("f=100"));
                    assert!(
                        output.len() < bytes.len() * 2 + 4096,
                        "compact upload budget"
                    );
                    compositor.sources.values().next().unwrap().2.id
                } else {
                    let fitted = &compositor.fitted.values().next().unwrap().1;
                    assert_eq!(
                        fitted.payload.pixels.as_ref().unwrap().format,
                        crate::model::PixelFormat::Rgba8
                    );
                    fitted.id
                };
                compositor
                    .render(
                        &mut Vec::new(),
                        &scene,
                        PaneRect {
                            x: 0,
                            y: 0,
                            w: 40,
                            h: 12,
                        },
                        &caps,
                        &config,
                    )
                    .unwrap();
                let hidden = ImageScene::default();
                let delta = bmux_tui::image_scene::ImageSceneDelta {
                    removed: vec![ImageKey::new("deck-png")],
                    ..Default::default()
                };
                compositor.apply_delta(&delta);
                compositor
                    .render(
                        &mut Vec::new(),
                        &hidden,
                        PaneRect {
                            x: 0,
                            y: 0,
                            w: 40,
                            h: 12,
                        },
                        &caps,
                        &config,
                    )
                    .unwrap();
                let hidden = scene.clone();
                let mut returned = Vec::new();
                compositor
                    .render(
                        &mut returned,
                        &hidden,
                        PaneRect {
                            x: 0,
                            y: 0,
                            w: 40,
                            h: 12,
                        },
                        &caps,
                        &config,
                    )
                    .unwrap();
                if kitty_graphics {
                    if native {
                        assert_eq!(compositor.sources.values().next().unwrap().2.id, id);
                    }
                    assert!(
                        !String::from_utf8_lossy(&returned).contains("a=t"),
                        "return must only place retained upload"
                    );
                    if native {
                        assert_eq!(compositor.work_counts(), (1, 0, 0));
                    } else {
                        assert_eq!(compositor.fitted.values().next().unwrap().1.id, id);
                    }
                } else {
                    assert_eq!(compositor.fitted.values().next().unwrap().1.id, id);
                }
            }
        }
    }

    #[cfg(all(feature = "kitty", feature = "sixel", feature = "iterm2"))]
    #[test]
    fn contain_protocols_use_the_same_fitted_pixels() {
        let mut scene = ImageScene::default();
        let mut placed = placement(
            "protocol-fit",
            Rect::new(0, 0, 10, 6),
            Rect::new(0, 0, 10, 6),
            255,
        );
        placed.fit = bmux_tui::image::ImageFit::Contain;
        scene.reconcile(&[ImageContribution::Present(placed)]);
        let mut expected = None;
        for (kitty_graphics, sixel, iterm2_inline, marker) in [
            (true, false, false, "a=t"),
            (false, true, false, "\u{1b}P"),
            (false, false, true, "1337;File="),
        ] {
            let caps = HostImageCapabilities {
                kitty_graphics,
                sixel,
                iterm2_inline,
                cell_pixel_width: 4,
                cell_pixel_height: 8,
                ..Default::default()
            };
            let mut compositor = TuiImageCompositor::new();
            let mut output = Vec::new();
            compositor
                .render(
                    &mut output,
                    &scene,
                    PaneRect {
                        x: 0,
                        y: 0,
                        w: 10,
                        h: 6,
                    },
                    &caps,
                    &ImageConfig::default(),
                )
                .unwrap();
            assert!(String::from_utf8_lossy(&output).contains(marker));
            let pixels = compositor
                .fitted
                .values()
                .next()
                .unwrap()
                .1
                .payload
                .pixels
                .as_ref()
                .unwrap();
            assert_eq!((pixels.width, pixels.height), (40, 48));
            if let Some(previous) = &expected {
                assert_eq!(pixels, previous);
            }
            expected = Some(pixels.clone());
        }
    }

    #[test]
    fn contain_reuses_geometry_until_metrics_change() {
        let mut scene = ImageScene::default();
        let mut placed = placement("fit", Rect::new(0, 0, 10, 6), Rect::new(0, 0, 10, 6), 255);
        placed.fit = bmux_tui::image::ImageFit::Contain;
        scene.reconcile(&[ImageContribution::Present(placed)]);
        let mut compositor = TuiImageCompositor::new();
        let mut caps = HostImageCapabilities {
            kitty_graphics: true,
            cell_pixel_width: 4,
            cell_pixel_height: 8,
            ..HostImageCapabilities::default()
        };
        let config = ImageConfig::default();
        let terminal = PaneRect {
            x: 0,
            y: 0,
            w: 10,
            h: 6,
        };
        compositor
            .render(&mut Vec::new(), &scene, terminal, &caps, &config)
            .unwrap();
        let id = compositor.fitted.values().next().unwrap().1.id;
        compositor
            .render(&mut Vec::new(), &scene, terminal, &caps, &config)
            .unwrap();
        assert_eq!(id, compositor.fitted.values().next().unwrap().1.id);
        caps.cell_pixel_height = 10;
        compositor
            .render(&mut Vec::new(), &scene, terminal, &caps, &config)
            .unwrap();
        assert_ne!(id, compositor.fitted.values().next().unwrap().1.id);
    }

    #[test]
    fn contain_retains_allocation_pixels_across_scroll_and_clip() {
        let mut placed = placement(
            "scroll",
            Rect::new(0, 0, 10, 6),
            Rect::new(0, 0, 20, 20),
            255,
        );
        placed.fit = bmux_tui::image::ImageFit::Contain;
        let config = ImageConfig::default();
        let caps = HostImageCapabilities {
            cell_pixel_width: 4,
            cell_pixel_height: 8,
            ..HostImageCapabilities::default()
        };
        let mut compositor = TuiImageCompositor::new();
        let payload = super::decode_payload(&placed.key, &placed.payload, &config).unwrap();
        let source = crate::frozen::FrozenImage::new(crate::model::PaneImage {
            id: 100,
            protocol: crate::model::ImageProtocol::KittyGraphics,
            position: crate::model::ImagePosition { row: 0, col: 0 },
            cell_size: crate::model::ImageCellSize::default(),
            pixel_size: crate::model::ImagePixelSize {
                width: 8,
                height: 4,
            },
            payload,
        });
        let first = compositor
            .contained_image(&placed, &source, &caps, &config)
            .unwrap();
        let raster = std::sync::Arc::clone(&compositor.rasters[&placed.key].1);
        // Translation changes neither the fitted raster nor the transmitted image.
        placed.destination.y = 3;
        let moved = compositor
            .contained_image(&placed, &source, &caps, &config)
            .unwrap();
        assert!(std::sync::Arc::ptr_eq(&first, &moved));
        // The allocation can extend above the terminal: crop it without refitting.
        placed.allocation = Some(bmux_tui::image::ImageBounds {
            x: 0,
            y: -2,
            width: 10,
            height: 6,
        });
        placed.destination = Rect::new(0, 0, 10, 4);
        let clipped = compositor
            .contained_image(&placed, &source, &caps, &config)
            .unwrap();
        assert!(std::sync::Arc::ptr_eq(
            &raster,
            &compositor.rasters[&placed.key].1
        ));
        let expected = super::contain_payload(&placed, &source.payload, &caps, &config).unwrap();
        assert_eq!(clipped.payload, expected);
        // Equal relative crops reuse the protocol resource even after translation.
        placed.allocation.as_mut().unwrap().y += 2;
        placed.destination.y += 2;
        let translated = compositor
            .contained_image(&placed, &source, &caps, &config)
            .unwrap();
        assert!(std::sync::Arc::ptr_eq(&clipped, &translated));
        let mut revised = (**source).clone();
        revised.id += 1;
        revised.payload.pixels.as_mut().unwrap().data.fill(0);
        let revised = crate::frozen::FrozenImage::new(revised);
        compositor
            .contained_image(&placed, &revised, &caps, &config)
            .unwrap();
        assert!(!std::sync::Arc::ptr_eq(
            &raster,
            &compositor.rasters[&placed.key].1
        ));
        let updated = std::sync::Arc::clone(&compositor.rasters[&placed.key].1);
        let changed_caps = HostImageCapabilities {
            cell_pixel_height: 10,
            ..caps
        };
        compositor
            .contained_image(&placed, &revised, &changed_caps, &config)
            .unwrap();
        assert!(!std::sync::Arc::ptr_eq(
            &updated,
            &compositor.rasters[&placed.key].1
        ));
        compositor.clear();
        assert!(compositor.rasters.is_empty());
    }

    #[cfg(all(feature = "kitty", feature = "sixel", feature = "iterm2"))]
    #[test]
    fn contain_scroll_reuses_raster_for_every_protocol() {
        for caps in [
            HostImageCapabilities {
                kitty_graphics: true,
                ..Default::default()
            },
            HostImageCapabilities {
                sixel: true,
                ..Default::default()
            },
            HostImageCapabilities {
                iterm2_inline: true,
                ..Default::default()
            },
        ] {
            let caps = HostImageCapabilities {
                cell_pixel_width: 4,
                cell_pixel_height: 8,
                ..caps
            };
            let mut placed = placement(
                "scroll",
                Rect::new(0, 0, 10, 4),
                Rect::new(0, 0, 20, 20),
                255,
            );
            placed.fit = bmux_tui::image::ImageFit::Contain;
            let png = bmux_raster::encode_png(8, 4, 4, &[255; 4].repeat(8 * 4)).unwrap();
            placed.payload = ImagePayload::Png {
                bytes: png.into(),
                width: 8,
                height: 4,
            };
            placed.allocation = Some(bmux_tui::image::ImageBounds {
                x: 0,
                y: -2,
                width: 10,
                height: 6,
            });
            let config = ImageConfig::default();
            let terminal = PaneRect {
                x: 0,
                y: 0,
                w: 20,
                h: 20,
            };
            let mut compositor = TuiImageCompositor::new();
            let mut scene = ImageScene::default();
            scene.reconcile(&[ImageContribution::Present(placed.clone())]);
            let mut output = Vec::new();
            compositor
                .render(&mut output, &scene, terminal, &caps, &config)
                .unwrap();
            assert!(!output.is_empty());
            let raster = std::sync::Arc::clone(&compositor.rasters[&placed.key].1);
            placed.allocation.as_mut().unwrap().y = -1;
            placed.destination.height = 5;
            scene.reconcile(&[ImageContribution::Present(placed.clone())]);
            output.clear();
            compositor
                .render(&mut output, &scene, terminal, &caps, &config)
                .unwrap();
            assert!(!output.is_empty());
            assert!(std::sync::Arc::ptr_eq(
                &raster,
                &compositor.rasters[&placed.key].1
            ));
            let source = &compositor.sources[&placed.key].2;
            let expected =
                super::contain_payload(&placed, &source.payload, &caps, &config).unwrap();
            let mut actual = compositor.fitted[&placed.key].1.payload.clone();
            if caps.kitty_graphics {
                let bounds = placed.allocation.unwrap();
                crop_to_visible(
                    &mut actual,
                    Rect::new(0, 0, bounds.width, bounds.height),
                    super::relative_destination(&placed),
                );
            }
            actual.raw = None;
            assert_eq!(actual, expected);
            assert_eq!(compositor.validations, 1);
        }
    }

    #[test]
    fn contain_raster_eviction_follows_source_budget() {
        let mut compositor = TuiImageCompositor::new();
        let config = ImageConfig::default();
        let caps = HostImageCapabilities::default();
        for i in 0..129 {
            let mut placed = placement(
                &format!("image-{i:03}"),
                Rect::new(0, 0, 2, 2),
                Rect::new(0, 0, 2, 2),
                255,
            );
            placed.fit = bmux_tui::image::ImageFit::Contain;
            let payload = super::decode_payload(&placed.key, &placed.payload, &config).unwrap();
            let source = crate::frozen::FrozenImage::new(crate::model::PaneImage {
                id: i,
                protocol: crate::model::ImageProtocol::KittyGraphics,
                position: crate::model::ImagePosition { row: 0, col: 0 },
                cell_size: crate::model::ImageCellSize::default(),
                pixel_size: crate::model::ImagePixelSize {
                    width: 8,
                    height: 4,
                },
                payload,
            });
            compositor.sources.insert(
                placed.key.clone(),
                (
                    std::sync::Arc::new(placed.payload.clone()),
                    config.max_image_bytes,
                    std::sync::Arc::clone(&source),
                ),
            );
            compositor.source_order.push_back(placed.key.clone());
            compositor
                .contained_image(&placed, &source, &caps, &config)
                .unwrap();
        }
        compositor.trim_sources();
        assert_eq!(compositor.sources.len(), 128);
        assert_eq!(compositor.rasters.len(), 128);
        assert_eq!(compositor.fitted.len(), 128);
        assert!(!compositor.rasters.contains_key(&ImageKey::new("image-000")));
    }

    #[cfg(feature = "kitty")]
    #[test]
    fn native_png_clip_transition_emits_displayable_resources() {
        let mut placed = placement(
            "native-transition",
            Rect::new(0, 2, 10, 6),
            Rect::new(0, 0, 20, 20),
            0,
        );
        placed.fit = bmux_tui::image::ImageFit::Contain;
        placed.payload = transition_png();
        let caps = HostImageCapabilities {
            kitty_graphics: true,
            cell_pixel_width: 2,
            cell_pixel_height: 4,
            ..Default::default()
        };
        let terminal = PaneRect {
            x: 0,
            y: 0,
            w: 20,
            h: 20,
        };
        let mut compositor = TuiImageCompositor::new();
        let mut scene = ImageScene::default();
        let mut uploads = std::collections::BTreeMap::new();
        let mut native_id = None;
        for step in 0..4 {
            match step {
                1 => {
                    placed.allocation = Some(bmux_tui::image::ImageBounds {
                        x: 0,
                        y: -2,
                        width: 10,
                        height: 6,
                    });
                    placed.destination = Rect::new(0, 0, 10, 4);
                }
                2 => {
                    placed.allocation.as_mut().unwrap().y = -1;
                    placed.destination.height = 5;
                }
                3 => {
                    placed.allocation = None;
                    placed.destination = Rect::new(0, 2, 10, 6);
                }
                _ => {}
            }
            scene.reconcile(&[ImageContribution::Present(placed.clone())]);
            let mut output = Vec::new();
            compositor
                .render(
                    &mut output,
                    &scene,
                    terminal,
                    &caps,
                    &ImageConfig::default(),
                )
                .unwrap();
            let output = String::from_utf8(output).unwrap();
            let placements = displayable_kitty_placements(&output, &mut uploads);
            for placement in &placements {
                let pixels = &uploads[&placement.image_id];
                if step == 0 {
                    native_id = Some(placement.image_id);
                }
                if step == 3 {
                    assert_eq!(Some(placement.image_id), native_id);
                }
                if step == 1 || step == 2 {
                    let source = &compositor.sources[&placed.key].2;
                    let expected = super::contain_payload(
                        &placed,
                        &source.payload,
                        &caps,
                        &ImageConfig::default(),
                    )
                    .unwrap();
                    let crop = placement.source_rect.unwrap();
                    let actual = cropped_rgba(pixels, crop.x, crop.y, crop.width, crop.height);
                    assert_eq!(&actual, &expected.pixels.unwrap().data);
                    assert_eq!(placement.cell_size.cols, 10);
                    assert_eq!(placement.cell_size.rows, placed.destination.height);
                }
            }
            assert_eq!(
                placements.len(),
                1,
                "each clip transition must actually place an image"
            );
            if step == 3 {
                assert!(
                    !output.contains("a=t"),
                    "return must reuse native PNG upload"
                );
            }
        }
    }

    #[cfg(feature = "kitty")]
    #[test]
    fn native_clipped_png_scroll_places_source_crop_without_upload() {
        let mut placed = placement("crop", Rect::new(0, 0, 8, 4), Rect::new(0, 0, 20, 20), 0);
        placed.fit = bmux_tui::image::ImageFit::Contain;
        placed.payload = transition_png();
        let caps = HostImageCapabilities {
            kitty_graphics: true,
            cell_pixel_width: 1,
            cell_pixel_height: 1,
            ..Default::default()
        };
        let terminal = PaneRect {
            x: 0,
            y: 0,
            w: 20,
            h: 20,
        };
        let mut compositor = TuiImageCompositor::new();
        let mut scene = ImageScene::default();
        let mut uploads = std::collections::BTreeMap::new();
        let mut host_id = None;
        for (allocation_y, height, source_y) in [(0, 4, 0), (-1, 3, 1), (-2, 2, 2), (0, 4, 0)] {
            placed.allocation = Some(bmux_tui::image::ImageBounds {
                x: 0,
                y: allocation_y,
                width: 8,
                height: 4,
            });
            placed.destination = Rect::new(0, 0, 8, height);
            scene.reconcile(&[ImageContribution::Present(placed.clone())]);
            let mut output = Vec::new();
            compositor
                .render(
                    &mut output,
                    &scene,
                    terminal,
                    &caps,
                    &ImageConfig::default(),
                )
                .unwrap();
            let output = String::from_utf8(output).unwrap();
            let placements = displayable_kitty_placements(&output, &mut uploads);
            assert_eq!(placements.len(), 1);
            let placement = &placements[0];
            if let Some(id) = host_id {
                assert_eq!(placement.image_id, id);
                assert!(!output.contains("a=t"));
                assert!(
                    output.len() < 1024,
                    "warm clipping must only emit placement commands"
                );
            } else {
                host_id = Some(placement.image_id);
            }
            if source_y != 0 {
                let crop = placement.source_rect.unwrap();
                assert_eq!(
                    (crop.x, crop.y, crop.width, crop.height),
                    (0, source_y, 8, u32::from(height))
                );
                assert_eq!(
                    (placement.cell_size.cols, placement.cell_size.rows),
                    (8, height)
                );
            }
            assert!(
                compositor.rasters.is_empty(),
                "native crop must not CPU-fit pixels"
            );
        }
        assert_eq!(uploads.len(), 1);
    }

    #[cfg(feature = "kitty")]
    #[test]
    fn album_sized_fallback_scroll_retains_full_raster_upload() {
        let mut placed = placement(
            "album-400",
            Rect::new(0, 0, 33, 14),
            Rect::new(0, 0, 80, 40),
            0,
        );
        placed.fit = bmux_tui::image::ImageFit::Contain;
        placed.allocation = Some(bmux_tui::image::ImageBounds {
            x: 0,
            y: -3,
            width: 33,
            height: 17,
        });
        let png =
            bmux_raster::encode_png(400, 400, 4, &[20, 120, 220, 255].repeat(400 * 400)).unwrap();
        placed.payload = ImagePayload::Png {
            bytes: png.into(),
            width: 400,
            height: 400,
        };
        let caps = HostImageCapabilities {
            kitty_graphics: true,
            cell_pixel_width: 8,
            cell_pixel_height: 16,
            ..Default::default()
        };
        let terminal = PaneRect {
            x: 0,
            y: 0,
            w: 80,
            h: 40,
        };
        let config = ImageConfig::default();
        let mut compositor = TuiImageCompositor::new();
        let mut scene = ImageScene::default();
        let mut first_id = None;
        for rows in [3_u16, 6, 9, 6, 3] {
            placed.allocation.as_mut().unwrap().y = -i32::from(rows);
            placed.destination.height = 17 - rows;
            scene.reconcile(&[ImageContribution::Present(placed.clone())]);
            let mut output = Vec::new();
            compositor
                .render(&mut output, &scene, terminal, &caps, &config)
                .unwrap();
            let fitted = &compositor.fitted[&placed.key].1;
            if let Some(id) = first_id {
                assert_eq!(id, fitted.id);
                assert!(
                    output.len() < 1024,
                    "warm album clipping must emit <1KiB, got {}",
                    output.len()
                );
                assert!(!String::from_utf8_lossy(&output).contains("a=t"));
            } else {
                first_id = Some(fitted.id);
            }
            let text = String::from_utf8(output).unwrap();
            let crop = text
                .split("\x1b_")
                .filter_map(|body| body.split_once("\x1b\\"))
                .filter_map(|(body, _)| {
                    crate::codec::kitty::parse_command(
                        body.as_bytes(),
                        crate::model::ImagePosition { row: 0, col: 0 },
                    )
                })
                .find_map(|command| {
                    if let crate::model::KittyCommand::Place(p) = command {
                        p.source_rect
                    } else {
                        None
                    }
                })
                .unwrap();
            let full = fitted.payload.pixels.as_ref().unwrap();
            let full =
                bmux_raster::transforms::from_pixels(full.width, full.height, 4, full.data.clone())
                    .unwrap();
            let actual = cropped_rgba(&full, crop.x, crop.y, crop.width, crop.height);
            let source = &compositor.sources[&placed.key].2;
            let expected =
                super::contain_payload(&placed, &source.payload, &caps, &config).unwrap();
            assert_eq!(&actual, &expected.pixels.unwrap().data);
        }
    }

    #[cfg(feature = "kitty")]
    #[test]
    fn fitted_png_is_lossless_bounded_and_reused() {
        let mut payload = crate::model::ImagePayload {
            raw: None,
            pixels: Some(crate::model::PixelBuffer {
                width: 264,
                height: 272,
                format: crate::model::PixelFormat::Rgba8,
                data: vec![127; 264 * 272 * 4],
            }),
        };
        super::encode_fitted_png(&mut payload);
        let encoded = payload.raw.as_ref().unwrap();
        let pixels = payload.pixels.as_ref().unwrap();
        assert!(encoded.len() < pixels.data.len());
        assert_eq!(
            &bmux_raster::decode(encoded, 4096, 4096, 64 * 1024 * 1024)
                .unwrap()
                .rgba,
            &pixels.data
        );
        let mut tiny = crate::model::ImagePayload {
            raw: None,
            pixels: Some(crate::model::PixelBuffer {
                width: 1,
                height: 1,
                format: crate::model::PixelFormat::Rgba8,
                data: vec![1, 2, 3, 4],
            }),
        };
        super::encode_fitted_png(&mut tiny);
        assert!(
            tiny.raw.is_none(),
            "oversized wire format must retain RGBA fallback"
        );
    }

    /// Run explicitly with BMUX_COVER_BENCH pointing to a captured decoded cover.
    #[cfg(feature = "kitty")]
    #[test]
    #[ignore = "explicit representative-cover microbenchmark"]
    fn benchmark_real_cover_fitted_png() {
        let path = std::env::var("BMUX_COVER_BENCH").expect("captured decoded cover path");
        let image = bmux_raster::transforms::lanczos3(
            &bmux_raster::decode(&std::fs::read(path).unwrap(), 4096, 4096, 64 * 1024 * 1024)
                .unwrap(),
            264,
            272,
            || false,
        )
        .unwrap();
        let mut payload = crate::model::ImagePayload {
            raw: None,
            pixels: Some(crate::model::PixelBuffer {
                width: 264,
                height: 272,
                format: crate::model::PixelFormat::Rgba8,
                data: image.rgba,
            }),
        };
        for compression in [
            bmux_raster::png::Compression::Fast,
            bmux_raster::png::Compression::Balanced,
        ] {
            let mut times = Vec::new();
            let mut bytes = 0;
            for _ in 0..10 {
                payload.raw = None;
                let started = std::time::Instant::now();
                super::encode_fitted_png_with_compression(&mut payload, compression);
                times.push(started.elapsed().as_micros());
                let encoded = payload
                    .raw
                    .as_ref()
                    .expect("representative cover should compress");
                bytes = encoded.len();
                let decoded = bmux_raster::decode(encoded, 4096, 4096, 64 * 1024 * 1024).unwrap();
                assert_eq!(&decoded.rgba, &payload.pixels.as_ref().unwrap().data);
            }
            times.sort_unstable();
            eprintln!(
                "fitted PNG compression={compression:?} encode_median_us={} encode_max_us={} rgba_bytes={} png_bytes={bytes} wire_base64_bytes={}",
                times[5],
                times[9],
                payload.pixels.as_ref().unwrap().data.len(),
                bytes.div_ceil(3) * 4
            );
        }
    }

    #[cfg(feature = "kitty")]
    fn transition_png() -> ImagePayload {
        let png = bmux_raster::encode_png(8, 4, 4, &[20, 120, 220, 255].repeat(8 * 4)).unwrap();
        ImagePayload::Png {
            bytes: png.into(),
            width: 8,
            height: 4,
        }
    }

    #[cfg(feature = "kitty")]
    fn cropped_rgba(src: &bmux_raster::Raster, x: u32, y: u32, w: u32, h: u32) -> Vec<u8> {
        let mut bytes = vec![];
        for row in y..y + h {
            let at = ((row * src.width + x) * 4) as usize;
            bytes.extend_from_slice(&src.rgba[at..at + w as usize * 4]);
        }
        bytes
    }
    #[cfg(feature = "kitty")]
    fn displayable_kitty_placements(
        output: &str,
        uploads: &mut std::collections::BTreeMap<u32, bmux_raster::Raster>,
    ) -> Vec<crate::model::KittyPlacement> {
        use crate::model::{KittyCommand, KittyFormat};
        let mut placements = Vec::new();
        for body in output.split("\x1b_").skip(1) {
            let body = body.split_once("\x1b\\").unwrap().0;
            match crate::codec::kitty::parse_command(
                body.as_bytes(),
                crate::model::ImagePosition { row: 0, col: 0 },
            )
            .unwrap()
            {
                KittyCommand::Transmit {
                    image_id,
                    format,
                    data,
                    width,
                    height,
                    more_chunks,
                    ..
                } => {
                    assert!(!more_chunks, "small regression images must fit one chunk");
                    let pixels = match format {
                        KittyFormat::Png => {
                            bmux_raster::decode(&data, 4096, 4096, 64 * 1024 * 1024).unwrap()
                        }
                        KittyFormat::Rgba => {
                            bmux_raster::transforms::from_pixels(width, height, 4, data).unwrap()
                        }
                        KittyFormat::Rgb => panic!("expected PNG or RGBA"),
                    };
                    uploads.insert(image_id, pixels);
                }
                KittyCommand::Place(placement) => {
                    assert!(
                        uploads[&placement.image_id]
                            .rgba
                            .as_chunks::<4>()
                            .0
                            .contains(&[20, 120, 220, 255]),
                        "placed resource must contain real image pixels"
                    );
                    placements.push(placement);
                }
                KittyCommand::Delete { .. } => {}
                KittyCommand::Query { .. } => panic!("unexpected query"),
            }
        }
        placements
    }

    fn placement(key: &str, destination: Rect, clip: Rect, value: u8) -> ImagePlacement {
        ImagePlacement {
            fit: bmux_tui::image::ImageFit::Stretch,
            allocation: None,
            key: ImageKey::new(key),
            payload: ImagePayload::Pixels {
                bytes: vec![value; 8 * 4 * 4].into(),
                width: 8,
                height: 4,
                format: ImagePixelFormat::Rgba8,
            },
            destination,
            clip,
            lifecycle: ImageLifecycle::Frame,
            z: 0,
        }
    }

    #[cfg(all(feature = "sixel", feature = "iterm2", feature = "kitty"))]
    #[test]
    fn raster_repair_survives_failed_output_and_protocol_switch() {
        let mut scene = ImageScene::default();
        scene.reconcile(&[ImageContribution::Present(placement(
            "raster",
            Rect::new(0, 0, 4, 2),
            Rect::new(0, 0, 8, 4),
            255,
        ))]);
        let pane = PaneRect {
            x: 0,
            y: 0,
            w: 8,
            h: 4,
        };
        for caps in [
            HostImageCapabilities {
                sixel: true,
                ..Default::default()
            },
            HostImageCapabilities {
                iterm2_inline: true,
                ..Default::default()
            },
        ] {
            let mut committed = super::TuiImageCompositor::new();
            let mut failed = committed.clone();
            failed
                .render(
                    &mut Vec::new(),
                    &scene,
                    pane,
                    &caps,
                    &ImageConfig::default(),
                )
                .unwrap();
            // Model a failed enclosing flush after a complete raster write.
            committed.invalidate_after_failed_output(&failed);
            let mut retry = committed.clone();
            let mut output = Vec::new();
            assert!(retry.prepare_output(&mut output).unwrap());
            retry
                .render(
                    &mut output,
                    &scene,
                    pane,
                    &kitty_caps(),
                    &ImageConfig::default(),
                )
                .unwrap();
            assert!(output.starts_with(b"\x1b[2J"));
            assert!(String::from_utf8_lossy(&output).contains("Ga=t"));
            assert!(!retry.prepare_output(&mut Vec::new()).unwrap());
            // A failed cleanup flush cannot discard committed raster repair.
            let mut raster = super::TuiImageCompositor::new();
            raster
                .render(
                    &mut Vec::new(),
                    &scene,
                    pane,
                    &caps,
                    &ImageConfig::default(),
                )
                .unwrap();
            let mut cleanup = raster.clone();
            cleanup.cleanup(&mut Vec::new(), &caps).unwrap();
            raster.invalidate_after_failed_output(&cleanup);
            assert!(raster.prepare_output(&mut Vec::new()).unwrap());
        }
    }

    fn kitty_caps() -> HostImageCapabilities {
        HostImageCapabilities {
            kitty_graphics: true,
            ..HostImageCapabilities::default()
        }
    }

    #[cfg(feature = "kitty")]
    #[test]
    fn renders_placement_with_host_selected_protocol() {
        let mut scene = ImageScene::default();
        scene.reconcile(&[ImageContribution::Present(placement(
            "diagram",
            Rect::new(3, 2, 4, 2),
            Rect::new(0, 0, 20, 10),
            1,
        ))]);
        let mut compositor = TuiImageCompositor::new();
        let mut output = Vec::new();

        compositor
            .render(
                &mut output,
                &scene,
                PaneRect {
                    x: 1,
                    y: 1,
                    w: 10,
                    h: 5,
                },
                &kitty_caps(),
                &ImageConfig::default(),
            )
            .unwrap();

        let output = String::from_utf8(output).unwrap();
        assert!(output.starts_with("\u{1b}[3;4H"));
        assert!(output.contains("a=t"));
        assert!(output.contains("a=p"));
        assert!(output.contains("c=4,r=2"));
    }

    /// A removed image placed below the text loses its source with its placement (hosts keep
    /// such placements visible otherwise); a removed image over the text keeps its source for
    /// reuse.
    #[cfg(feature = "kitty")]
    #[test]
    fn removing_an_image_below_text_deletes_its_source() {
        let terminal = PaneRect {
            x: 0,
            y: 0,
            w: 20,
            h: 10,
        };
        let render = |compositor: &mut TuiImageCompositor, images: Vec<ImagePlacement>| {
            let mut scene = ImageScene::default();
            scene.reconcile(
                &images
                    .into_iter()
                    .map(ImageContribution::Present)
                    .collect::<Vec<_>>(),
            );
            let mut output = Vec::new();
            compositor
                .render(
                    &mut output,
                    &scene,
                    terminal,
                    &kitty_caps(),
                    &ImageConfig::default(),
                )
                .unwrap();
            String::from_utf8(output).unwrap()
        };
        for (z, deletes_source) in [(-1, true), (0, false)] {
            let mut compositor = TuiImageCompositor::new();
            let image = ImagePlacement {
                z,
                ..placement("border", Rect::new(0, 0, 4, 2), Rect::new(0, 0, 20, 10), 1)
            };
            render(&mut compositor, vec![image]);
            let removed = render(&mut compositor, Vec::new());
            assert!(removed.contains("a=d,d=i"), "{removed:?}");
            assert_eq!(
                removed.contains("a=d,d=I"),
                deletes_source,
                "z={z}: {removed:?}"
            );
        }
    }

    /// A raster image's footprint is repaired by repainting the cells it was written over, not
    /// by clearing the screen; after a failed write, when what reached the host is unknown, the
    /// screen is cleared and every cell repainted.
    #[cfg(feature = "sixel")]
    #[test]
    fn raster_footprints_are_repainted_instead_of_clearing_the_screen() {
        use bmux_tui::terminal::Repaint;
        let terminal = PaneRect {
            x: 0,
            y: 0,
            w: 40,
            h: 10,
        };
        let caps = HostImageCapabilities {
            sixel: true,
            cell_pixel_width: 8,
            cell_pixel_height: 16,
            ..HostImageCapabilities::default()
        };
        let render = |compositor: &mut TuiImageCompositor, x: u16| {
            let mut scene = ImageScene::default();
            scene.reconcile(&[ImageContribution::Present(placement(
                "moving",
                Rect::new(x, 1, 4, 2),
                Rect::new(0, 0, 40, 10),
                1,
            ))]);
            let mut output = Vec::new();
            compositor
                .render(
                    &mut output,
                    &scene,
                    terminal,
                    &caps,
                    &ImageConfig::default(),
                )
                .unwrap();
        };
        let mut compositor = TuiImageCompositor::new();
        let mut output = Vec::new();
        assert_eq!(
            compositor
                .prepare_output_regions(&mut output, None)
                .unwrap(),
            Repaint::Changes
        );
        render(&mut compositor, 2);
        assert_eq!(
            compositor
                .prepare_output_regions(&mut output, None)
                .unwrap(),
            Repaint::Regions(vec![Rect::new(2, 1, 4, 2)])
        );
        assert!(output.is_empty(), "no screen clear: {output:?}");
        render(&mut compositor, 9);
        let mut failed = compositor.clone();
        render(&mut failed, 20);
        compositor.invalidate_after_failed_output(&failed);
        assert_eq!(
            compositor
                .prepare_output_regions(&mut output, None)
                .unwrap(),
            Repaint::All
        );
        assert!(String::from_utf8_lossy(&output).contains("\x1b[2J"));
    }

    /// Of pictures that do not fit on the terminal together, the lowest are left out, whichever
    /// were there before. One that is too large alone takes no other with it.
    #[cfg(feature = "kitty")]
    #[test]
    fn the_lowest_images_go_first_where_a_kitty_terminal_has_no_room_for_all() {
        let screen = Rect::new(0, 0, 40, 10);
        let terminal = PaneRect {
            x: 0,
            y: 0,
            w: 40,
            h: 10,
        };
        let picture = |name: &str, side: u32, value: u8| {
            let mut placement = placement(name, Rect::new(2, 1, 4, 2), screen, 1);
            placement.payload = bmux_tui::image::ImagePayload::Pixels {
                bytes: vec![value; (side * side * 4) as usize].into(),
                width: side,
                height: side,
                format: bmux_tui::image::ImagePixelFormat::Rgba8,
            };
            placement
        };
        let small: Vec<_> = (0_u8..5)
            .map(|value| picture(&format!("{value}"), 8, value))
            .collect();
        // Three of them, 256 bytes each.
        let caps = HostImageCapabilities {
            kitty_graphics: true,
            kitty_storage: Some(800),
            cell_pixel_width: 8,
            cell_pixel_height: 16,
            ..HostImageCapabilities::default()
        };
        let mut compositor = TuiImageCompositor::new();
        let mut left_out = |placements: &[bmux_tui::image::ImagePlacement]| {
            let mut scene = ImageScene::default();
            let shown: Vec<_> = placements
                .iter()
                .cloned()
                .map(ImageContribution::Present)
                .collect();
            scene.reconcile(&shown);
            compositor.retry_left_out();
            compositor
                .render_showable(
                    &mut Vec::new(),
                    &scene,
                    terminal,
                    &caps,
                    &ImageConfig::default(),
                )
                .into_iter()
                .map(|(key, _)| key.unwrap().as_str().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(left_out(&small[..3]), [] as [&str; 0]);
        assert_eq!(left_out(&small), ["0", "1"]);
        let mut large = small[..3].to_vec();
        large.push(picture("large", 20, 9));
        assert_eq!(left_out(&large), ["large"]);
    }

    /// An image that was written and then could not be is not taken for shown: once it can be
    /// written, it is, though nothing else changed.
    #[cfg(feature = "sixel")]
    #[test]
    fn a_raster_image_left_out_after_it_showed_is_written_again() {
        let terminal = PaneRect {
            x: 0,
            y: 0,
            w: 40,
            h: 10,
        };
        let caps = HostImageCapabilities {
            sixel: true,
            cell_pixel_width: 8,
            cell_pixel_height: 16,
            ..HostImageCapabilities::default()
        };
        let mut scene = ImageScene::default();
        let area = Rect::new(2, 1, 4, 2);
        scene.reconcile(&[ImageContribution::Present(placement(
            "picture",
            area,
            Rect::new(0, 0, 40, 10),
            1,
        ))]);
        let mut compositor = TuiImageCompositor::new();
        let render = |compositor: &mut TuiImageCompositor| {
            compositor.keep_rasters(&scene, terminal, |_| false);
            let mut output = Vec::new();
            let config = ImageConfig::default();
            let failures =
                compositor.render_showable(&mut output, &scene, terminal, &caps, &config);
            assert!(failures.is_empty());
            String::from_utf8_lossy(&output).contains("\u{1b}Pq")
        };
        assert!(render(&mut compositor), "first");
        assert!(!render(&mut compositor), "shown");
        compositor.left_out.insert(ImageKey::new("picture"));
        assert!(!render(&mut compositor), "left out");
        compositor.retry_left_out();
        assert!(render(&mut compositor), "again");
        // What is left of it is repaired even if it did not change.
        compositor.left_out.insert(ImageKey::new("picture"));
        assert!(!render(&mut compositor));
        let changed = bmux_tui::image_scene::ImageSceneDelta::default();
        assert_eq!(
            compositor
                .prepare_output_regions(&mut Vec::new(), Some(&changed))
                .unwrap(),
            bmux_tui::terminal::Repaint::Regions(vec![area])
        );
    }

    /// A raster image that moves, staying whole inside its clip, is written again from the
    /// encoding it already has, after the screen is cleared to repair its old footprint: neither
    /// decoded nor prepared again.
    #[cfg(feature = "sixel")]
    #[test]
    fn a_moved_raster_image_reuses_its_encoding() {
        let terminal = PaneRect {
            x: 0,
            y: 0,
            w: 40,
            h: 10,
        };
        let caps = HostImageCapabilities {
            sixel: true,
            cell_pixel_width: 8,
            cell_pixel_height: 16,
            ..HostImageCapabilities::default()
        };
        let mut compositor = TuiImageCompositor::new();
        for x in [2, 3, 4, 3] {
            let mut scene = ImageScene::default();
            scene.reconcile(&[ImageContribution::Present(placement(
                "moving",
                Rect::new(x, 1, 4, 2),
                Rect::new(0, 0, 40, 10),
                1,
            ))]);
            let mut output = Vec::new();
            compositor.prepare_output(&mut output).unwrap();
            compositor
                .render(
                    &mut output,
                    &scene,
                    terminal,
                    &caps,
                    &ImageConfig::default(),
                )
                .unwrap();
            assert!(String::from_utf8_lossy(&output).contains("\u{1b}Pq"));
        }
        let (_, decodes, preparations) = compositor.work_counts();
        assert_eq!((decodes, preparations), (1, 1));
    }

    #[cfg(feature = "kitty")]
    #[test]
    fn places_each_image_at_its_layer() {
        let terminal = PaneRect {
            x: 0,
            y: 0,
            w: 20,
            h: 10,
        };
        let under = ImagePlacement {
            z: -1,
            ..placement("under", Rect::new(0, 0, 4, 2), Rect::new(0, 0, 20, 10), 1)
        };
        let over = placement("over", Rect::new(8, 0, 4, 2), Rect::new(0, 0, 20, 10), 2);
        let mut scene = ImageScene::default();
        scene.reconcile(&[
            ImageContribution::Present(under),
            ImageContribution::Present(over),
        ]);
        let mut output = Vec::new();
        TuiImageCompositor::new()
            .render(
                &mut output,
                &scene,
                terminal,
                &kitty_caps(),
                &ImageConfig::default(),
            )
            .unwrap();

        let output = String::from_utf8(output).unwrap();
        // Each placement follows the cursor move to its cell.
        let place_at = |cell: &str| {
            output
                .split("\u{1b}[")
                .find(|command| command.starts_with(&format!("{cell}H\u{1b}_Ga=p")))
                .unwrap_or_else(|| panic!("no placement at {cell}: {output:?}"))
        };
        assert!(place_at("1;1").contains(",z=-1,"), "{output:?}");
        assert!(place_at("1;9").contains(",z=0,"), "{output:?}");
    }

    #[cfg(feature = "kitty")]
    #[test]
    fn clips_right_and_bottom_edges_before_transmission() {
        let mut scene = ImageScene::default();
        scene.reconcile(&[ImageContribution::Present(placement(
            "diagram",
            Rect::new(2, 1, 4, 2),
            Rect::new(0, 0, 4, 2),
            1,
        ))]);
        let mut compositor = TuiImageCompositor::new();
        let mut output = Vec::new();

        compositor
            .render(
                &mut output,
                &scene,
                PaneRect {
                    x: 0,
                    y: 0,
                    w: 10,
                    h: 5,
                },
                &kitty_caps(),
                &ImageConfig::default(),
            )
            .unwrap();

        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("s=4,v=2"));
        assert!(output.contains("c=2,r=1"));
    }

    #[test]
    fn left_and_top_crop_selects_matching_pixel_rows_and_columns() {
        let mut payload = crate::model::ImagePayload {
            raw: None,
            pixels: Some(crate::model::PixelBuffer {
                width: 4,
                height: 2,
                format: crate::model::PixelFormat::Rgba8,
                data: (0_u8..32).collect(),
            }),
        };

        let size = crop_to_visible(&mut payload, Rect::new(0, 0, 4, 2), Rect::new(2, 1, 2, 1));

        assert_eq!(size.width, 2);
        assert_eq!(size.height, 1);
        let pixels = payload.pixels.expect("cropped pixels");
        assert_eq!(pixels.data, (24_u8..32).collect::<Vec<_>>());
    }

    #[cfg(feature = "kitty")]
    #[test]
    fn clips_left_and_top_edges_to_the_matching_source_pixels() {
        let mut scene = ImageScene::default();
        let bytes = (0_u8..32).collect::<Vec<_>>();
        scene.reconcile(&[ImageContribution::Present(ImagePlacement {
            fit: bmux_tui::image::ImageFit::Stretch,
            allocation: None,
            key: ImageKey::new("diagram"),
            payload: ImagePayload::Pixels {
                bytes: bytes.into(),
                width: 4,
                height: 2,
                format: ImagePixelFormat::Rgba8,
            },
            destination: Rect::new(0, 0, 4, 2),
            clip: Rect::new(2, 1, 2, 1),
            lifecycle: ImageLifecycle::Frame,
            z: 0,
        })]);
        let mut compositor = TuiImageCompositor::new();
        let mut output = Vec::new();

        compositor
            .render(
                &mut output,
                &scene,
                PaneRect {
                    x: 0,
                    y: 0,
                    w: 10,
                    h: 5,
                },
                &kitty_caps(),
                &ImageConfig::default(),
            )
            .unwrap();

        let output = String::from_utf8(output).unwrap();
        assert!(output.starts_with("\u{1b}[2;3H"));
        assert!(output.contains("s=2,v=1"));
        assert!(output.contains("c=2,r=1"));
    }

    #[cfg(feature = "kitty")]
    #[test]
    fn vertical_reposition_reuses_transmission_and_updates_cursor() {
        let mut scene = ImageScene::default();
        let mut compositor = TuiImageCompositor::new();
        let terminal = PaneRect {
            x: 0,
            y: 0,
            w: 10,
            h: 5,
        };
        scene.reconcile(&[ImageContribution::Present(placement(
            "diagram",
            Rect::new(1, 3, 4, 2),
            Rect::new(0, 0, 10, 5),
            1,
        ))]);
        compositor
            .render(
                &mut Vec::new(),
                &scene,
                terminal,
                &kitty_caps(),
                &ImageConfig::default(),
            )
            .unwrap();

        scene.reconcile(&[ImageContribution::Present(placement(
            "diagram",
            Rect::new(1, 1, 4, 2),
            Rect::new(0, 0, 10, 5),
            1,
        ))]);
        let mut upward = Vec::new();
        compositor
            .render(
                &mut upward,
                &scene,
                terminal,
                &kitty_caps(),
                &ImageConfig::default(),
            )
            .unwrap();
        let upward = String::from_utf8(upward).unwrap();
        assert!(upward.starts_with("\u{1b}[2;2H"));
        assert!(!upward.contains("a=t"));
        assert!(upward.contains("a=p"));

        scene.reconcile(&[ImageContribution::Present(placement(
            "diagram",
            Rect::new(1, 2, 4, 2),
            Rect::new(0, 0, 10, 5),
            1,
        ))]);
        let mut downward = Vec::new();
        compositor
            .render(
                &mut downward,
                &scene,
                terminal,
                &kitty_caps(),
                &ImageConfig::default(),
            )
            .unwrap();
        assert!(
            String::from_utf8(downward)
                .unwrap()
                .starts_with("\u{1b}[3;2H")
        );
    }

    #[cfg(feature = "kitty")]
    #[test]
    fn replacement_and_removal_reconcile_stable_keys() {
        let mut scene = ImageScene::default();
        let mut compositor = TuiImageCompositor::new();
        let terminal = PaneRect {
            x: 0,
            y: 0,
            w: 10,
            h: 5,
        };
        let first = scene.reconcile(&[ImageContribution::Present(placement(
            "diagram",
            Rect::new(0, 0, 4, 2),
            Rect::new(0, 0, 10, 5),
            1,
        ))]);
        compositor.apply_delta(&first);
        compositor
            .render(
                &mut Vec::new(),
                &scene,
                terminal,
                &kitty_caps(),
                &ImageConfig::default(),
            )
            .unwrap();

        scene.reconcile(&[ImageContribution::Present(placement(
            "diagram",
            Rect::new(0, 0, 4, 2),
            Rect::new(0, 0, 10, 5),
            2,
        ))]);
        let mut replaced = Vec::new();
        compositor
            .render(
                &mut replaced,
                &scene,
                terminal,
                &kitty_caps(),
                &ImageConfig::default(),
            )
            .unwrap();
        let replaced = String::from_utf8(replaced).unwrap();
        assert!(replaced.contains("a=d"));
        assert!(replaced.contains("a=t"));

        let removed = scene.reconcile(&[]);
        compositor.apply_delta(&removed);
        let mut stale_removed = Vec::new();
        compositor
            .render(
                &mut stale_removed,
                &scene,
                terminal,
                &kitty_caps(),
                &ImageConfig::default(),
            )
            .unwrap();
        assert!(String::from_utf8(stale_removed).unwrap().contains("a=d"));
        scene.reconcile(&[ImageContribution::Present(placement(
            "diagram",
            Rect::new(0, 0, 4, 2),
            Rect::new(0, 0, 10, 5),
            2,
        ))]);
        let mut readded = Vec::new();
        compositor
            .render(
                &mut readded,
                &scene,
                terminal,
                &kitty_caps(),
                &ImageConfig::default(),
            )
            .unwrap();
        assert!(!String::from_utf8(readded).unwrap().contains("a=t"));
    }

    #[cfg(feature = "sixel")]
    #[test]
    fn warm_tui_scene_and_clip_changes_do_not_repeat_source_work() {
        let mut scene = ImageScene::default();
        let mut placed = placement("diagram", Rect::new(0, 0, 4, 2), Rect::new(0, 0, 3, 2), 1);
        scene.reconcile(&[ImageContribution::Present(placed.clone())]);
        let caps = HostImageCapabilities {
            sixel: true,
            cell_pixel_width: 2,
            cell_pixel_height: 2,
            ..HostImageCapabilities::default()
        };
        let terminal = PaneRect {
            x: 0,
            y: 0,
            w: 10,
            h: 5,
        };
        let config = ImageConfig::default();
        let mut compositor = TuiImageCompositor::new();
        compositor
            .render(&mut Vec::new(), &scene, terminal, &caps, &config)
            .unwrap();
        assert_eq!(compositor.work_counts(), (1, 1, 1));
        let source = Arc::clone(&compositor.sources.get(&placed.key).unwrap().2);
        let mut candidate = compositor.clone();
        candidate
            .render(&mut Vec::new(), &scene, terminal, &caps, &config)
            .unwrap();
        assert_eq!(candidate.work_counts(), (1, 1, 1));
        assert!(Arc::ptr_eq(
            &source,
            &candidate.sources.get(&placed.key).unwrap().2
        ));
        placed.clip.width = 2;
        scene.reconcile(&[ImageContribution::Present(placed.clone())]);
        candidate
            .render(&mut Vec::new(), &scene, terminal, &caps, &config)
            .unwrap();
        assert_eq!(candidate.work_counts(), (1, 1, 2));
        placed.clip.width = 3;
        scene.reconcile(&[ImageContribution::Present(placed)]);
        candidate
            .render(&mut Vec::new(), &scene, terminal, &caps, &config)
            .unwrap();
        assert_eq!(candidate.work_counts(), (1, 1, 2));
    }

    /// The colours of the sixel images in `output`, by the cell each starts at.
    #[cfg(feature = "sixel")]
    fn sixel_images(output: &[u8]) -> std::collections::BTreeMap<String, crate::PixelBuffer> {
        let output = String::from_utf8(output.to_vec()).unwrap();
        output
            .split("\u{1b}[")
            .filter_map(|part| {
                let (cell, body) = part.split_once("H\u{1b}Pq")?;
                let pixels = crate::codec::sixel::decode(body.as_bytes()).unwrap();
                Some((cell.to_owned(), pixels))
            })
            .collect()
    }

    /// Each view has the colours its key asks for: in one frame, of one picture, and when only
    /// the number changes.
    #[cfg(feature = "sixel")]
    #[test]
    fn sixel_views_of_one_frame_take_the_colours_each_asks_for() {
        let caps = HostImageCapabilities {
            sixel: true,
            cell_pixel_width: 8,
            cell_pixel_height: 16,
            ..HostImageCapabilities::default()
        };
        let terminal = PaneRect {
            x: 0,
            y: 0,
            w: 60,
            h: 8,
        };
        let picture = |blue: u8| ImagePayload::Pixels {
            bytes: (0..160 * 128_u32)
                .flat_map(|at| {
                    let (x, y) = (at % 160, at / 160);
                    [
                        (x + y / 2).to_le_bytes()[0],
                        (60 + y).to_le_bytes()[0],
                        blue,
                    ]
                })
                .collect::<Vec<_>>()
                .into(),
            width: 160,
            height: 128,
            format: ImagePixelFormat::Rgb8,
        };
        let mut compositor = TuiImageCompositor::new();
        // The registers of each view, left to right.
        let mut render = |views: [(&ImagePayload, Option<u16>); 3]| {
            let mut scene = ImageScene::default();
            let views: Vec<_> = (0..)
                .step_by(20)
                .zip(views)
                .map(|(x, (payload, colors))| {
                    let area = Rect::new(x, 0, 20, 8);
                    ImageContribution::Present(ImagePlacement {
                        fit: bmux_tui::image::ImageFit::Stretch,
                        allocation: None,
                        key: ImageKey::new(format!("view-{x}")).with_colors(colors),
                        payload: payload.clone(),
                        destination: area,
                        clip: area,
                        lifecycle: ImageLifecycle::Frame,
                        z: 0,
                    })
                })
                .collect();
            scene.reconcile(&views);
            let mut out = Vec::new();
            compositor
                .render(&mut out, &scene, terminal, &caps, &ImageConfig::default())
                .unwrap();
            let out = String::from_utf8(out).unwrap();
            [1, 21, 41].map(|column| {
                let (_, image) = out
                    .split_once(&format!("\u{1b}[1;{column}H\u{1b}Pq"))
                    .expect("a sixel image");
                let (image, _) = image.split_once('\u{1b}').unwrap();
                image
                    .split('#')
                    .filter(|command| {
                        command
                            .split_once(';')
                            .is_some_and(|(register, _)| register.parse::<u8>().is_ok())
                    })
                    .count()
            })
        };
        let (one, other) = (picture(200), picture(90));
        let near = |registers: usize, most: usize| registers <= most && registers * 2 > most;
        // The same picture twice, and a like one as the presenter is set.
        let shown = render([(&one, Some(16)), (&one, Some(256)), (&other, None)]);
        assert!(near(shown[0], 16), "{shown:?}");
        assert!(near(shown[1], 256), "{shown:?}");
        assert!(near(shown[2], 128), "{shown:?}");
        // The next frame: neither view continues the other's palette.
        let next = render([(&other, Some(16)), (&other, Some(256)), (&one, None)]);
        assert!(near(next[0], 16), "{next:?}");
        assert!(near(next[1], 256), "{next:?}");
        assert!(near(next[2], 128), "{next:?}");
        // Only the numbers change.
        let turned = render([(&other, Some(256)), (&other, None), (&one, Some(16))]);
        assert!(near(turned[0], 256), "{turned:?}");
        assert!(near(turned[1], 128), "{turned:?}");
        assert!(near(turned[2], 16), "{turned:?}");
    }

    /// Parts of one picture have the whole's colours, and the next frame keeps them where
    /// nothing changed.
    #[cfg(feature = "sixel")]
    #[test]
    fn sixel_parts_share_colours_and_animations_keep_them() {
        let caps = HostImageCapabilities {
            sixel: true,
            cell_pixel_width: 8,
            cell_pixel_height: 16,
            ..HostImageCapabilities::default()
        };
        let terminal = PaneRect {
            x: 0,
            y: 0,
            w: 20,
            h: 8,
        };
        // A smooth picture of 160 x 128, with a red square in it.
        let payload = |square: usize| {
            let level = |value: usize| u8::try_from(value.min(255)).unwrap();
            let bytes: Vec<u8> = (0..160 * 128)
                .flat_map(|at| {
                    let (x, y) = (at % 160, at / 160);
                    if (square..square + 10).contains(&x) && (90..100).contains(&y) {
                        return [250, 10, 20, 255];
                    }
                    [
                        level(x + y / 2),
                        level(60 + y),
                        level(250 - x / 2 - y / 4),
                        255,
                    ]
                })
                .collect();
            ImagePayload::Pixels {
                bytes: bytes.into(),
                width: 160,
                height: 128,
                format: ImagePixelFormat::Rgba8,
            }
        };
        let mut compositor = TuiImageCompositor::new();
        let mut render = |payload: &ImagePayload, clips: &[Rect]| {
            let mut scene = ImageScene::default();
            let parts: Vec<_> = clips
                .iter()
                .enumerate()
                .map(|(at, &clip)| {
                    ImageContribution::Present(ImagePlacement {
                        payload: payload.clone(),
                        ..placement(&format!("part-{at}"), Rect::new(0, 0, 20, 8), clip, 1)
                    })
                })
                .collect();
            scene.reconcile(&parts);
            let mut output = Vec::new();
            compositor
                .render(
                    &mut output,
                    &scene,
                    terminal,
                    &caps,
                    &ImageConfig::default(),
                )
                .unwrap();
            sixel_images(&output)
        };
        let first = payload(20);
        let whole = render(&first, &[Rect::new(0, 0, 20, 8)])
            .remove("1;1")
            .unwrap();
        let row = |image: &crate::PixelBuffer, x: usize, y: usize, len: usize| {
            let from = (y * image.width as usize + x) * 4;
            image.data[from..from + len * 4].to_vec()
        };
        let clips = [Rect::new(0, 0, 12, 8), Rect::new(12, 2, 8, 6)];
        let parts = render(&first, &clips);
        assert_eq!(row(&parts["1;1"], 0, 40, 96), row(&whole, 0, 40, 96));
        assert_eq!(row(&parts["3;13"], 0, 8, 64), row(&whole, 96, 40, 64));
        // The square moves; the rest stays.
        let moved = render(&payload(60), &clips);
        assert_eq!(row(&moved["1;1"], 0, 40, 96), row(&whole, 0, 40, 96));
        assert_eq!(row(&moved["3;13"], 0, 60, 64), row(&whole, 96, 92, 64));
    }

    #[cfg(feature = "kitty")]
    #[test]
    fn explicit_clear_releases_retained_content_before_same_payload_retransmission() {
        let mut scene = ImageScene::default();
        scene.reconcile(&[ImageContribution::Present(placement(
            "diagram",
            Rect::new(0, 0, 4, 2),
            Rect::new(0, 0, 10, 5),
            1,
        ))]);
        let mut compositor = TuiImageCompositor::new();
        let terminal = PaneRect {
            x: 0,
            y: 0,
            w: 10,
            h: 5,
        };
        compositor
            .render(
                &mut Vec::new(),
                &scene,
                terminal,
                &kitty_caps(),
                &ImageConfig::default(),
            )
            .unwrap();
        compositor.clear();
        let mut output = Vec::new();
        compositor
            .render(
                &mut output,
                &scene,
                terminal,
                &kitty_caps(),
                &ImageConfig::default(),
            )
            .unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.find("a=d,d=I").unwrap() < output.find("a=t").unwrap());
    }

    #[cfg(feature = "kitty")]
    #[test]
    fn cleanup_removes_all_transmitted_images() {
        let mut scene = ImageScene::default();
        scene.reconcile(&[ImageContribution::Present(placement(
            "diagram",
            Rect::new(0, 0, 4, 2),
            Rect::new(0, 0, 10, 5),
            1,
        ))]);
        let mut compositor = TuiImageCompositor::new();
        compositor
            .render(
                &mut Vec::new(),
                &scene,
                PaneRect {
                    x: 0,
                    y: 0,
                    w: 10,
                    h: 5,
                },
                &kitty_caps(),
                &ImageConfig::default(),
            )
            .unwrap();

        let mut output = Vec::new();
        compositor.cleanup(&mut output, &kitty_caps()).unwrap();

        assert!(String::from_utf8(output).unwrap().contains("a=d"));
    }

    #[cfg(feature = "kitty")]
    #[test]
    fn hidden_and_revealed_image_reuses_retained_content() {
        let mut scene = ImageScene::default();
        scene.reconcile(&[ImageContribution::Present(placement(
            "diagram",
            Rect::new(1, 1, 4, 2),
            Rect::new(0, 0, 10, 5),
            1,
        ))]);
        let mut compositor = TuiImageCompositor::new();
        let terminal = PaneRect {
            x: 0,
            y: 0,
            w: 10,
            h: 5,
        };
        compositor
            .render(
                &mut Vec::new(),
                &scene,
                terminal,
                &kitty_caps(),
                &ImageConfig::default(),
            )
            .unwrap();

        scene.reconcile(&[ImageContribution::Present(placement(
            "diagram",
            Rect::new(1, 1, 4, 2),
            Rect::new(8, 4, 2, 1),
            1,
        ))]);
        let mut hidden = Vec::new();
        compositor
            .render(
                &mut hidden,
                &scene,
                terminal,
                &kitty_caps(),
                &ImageConfig::default(),
            )
            .unwrap();
        assert!(String::from_utf8(hidden).unwrap().contains("a=d"));

        scene.reconcile(&[ImageContribution::Present(placement(
            "diagram",
            Rect::new(1, 1, 4, 2),
            Rect::new(0, 0, 10, 5),
            1,
        ))]);
        let mut revealed = Vec::new();
        compositor
            .render(
                &mut revealed,
                &scene,
                terminal,
                &kitty_caps(),
                &ImageConfig::default(),
            )
            .unwrap();
        assert!(!String::from_utf8(revealed).unwrap().contains("a=t"));
    }

    #[test]
    fn malformed_and_oversized_payloads_fail_without_emitting_output() {
        let cases = [
            (
                ImagePayload::Png {
                    bytes: vec![0, 1, 2, 3].into(),
                    width: 1,
                    height: 1,
                },
                ImageConfig::default(),
            ),
            (
                ImagePayload::Pixels {
                    bytes: vec![0; 16].into(),
                    width: 2,
                    height: 2,
                    format: ImagePixelFormat::Rgba8,
                },
                ImageConfig {
                    max_image_bytes: 8,
                    ..ImageConfig::default()
                },
            ),
        ];
        for (payload, config) in cases {
            let mut scene = ImageScene::default();
            scene.reconcile(&[ImageContribution::Present(ImagePlacement {
                fit: bmux_tui::image::ImageFit::Stretch,
                allocation: None,
                key: ImageKey::new("invalid"),
                payload,
                destination: Rect::new(0, 0, 1, 1),
                clip: Rect::new(0, 0, 10, 5),
                lifecycle: ImageLifecycle::Frame,
                z: 0,
            })]);
            let mut output = Vec::new();
            let result = TuiImageCompositor::new().render(
                &mut output,
                &scene,
                PaneRect {
                    x: 0,
                    y: 0,
                    w: 10,
                    h: 5,
                },
                &kitty_caps(),
                &config,
            );
            assert!(matches!(
                result,
                Err(super::TuiImageError::InvalidPayload { .. })
            ));
            assert!(output.is_empty());
        }
    }

    #[test]
    fn resize_and_unsupported_hosts_are_bounded_and_silent() {
        let mut scene = ImageScene::default();
        scene.reconcile(&[ImageContribution::Present(placement(
            "diagram",
            Rect::new(8, 3, 4, 2),
            Rect::new(0, 0, 20, 10),
            1,
        ))]);
        let mut compositor = TuiImageCompositor::new();
        let mut output = Vec::new();
        compositor
            .render(
                &mut output,
                &scene,
                PaneRect {
                    x: 0,
                    y: 0,
                    w: 5,
                    h: 2,
                },
                &kitty_caps(),
                &ImageConfig::default(),
            )
            .unwrap();
        assert!(output.is_empty());

        compositor
            .render(
                &mut output,
                &scene,
                PaneRect {
                    x: 0,
                    y: 0,
                    w: 20,
                    h: 10,
                },
                &HostImageCapabilities::default(),
                &ImageConfig::default(),
            )
            .unwrap();
        assert!(output.is_empty());
    }
}
