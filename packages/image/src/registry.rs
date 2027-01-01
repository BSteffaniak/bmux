//! Per-pane image registry.
//!
//! Stores active images, tracks scroll-based position shifts, evicts
//! images that scroll past the scrollback limit, and provides delta
//! queries for efficient IPC transport.

use crate::model::{
    ImageCellSize, ImageDelta, ImageEvent, ImagePayload, ImagePixelSize, ImagePosition,
    ImageProtocol, PaneImage,
};

/// A change log entry for delta tracking.
#[derive(Clone, Debug)]
#[allow(dead_code)] // Used when multiple image features are enabled; dead in single-feature combos
enum ChangeLogEntry {
    /// The image with this id was placed or changed; its content is the live one (a delta
    /// reads it from the images, so the log keeps no copy of its payload).
    Added {
        sequence: u64,
        image_id: u64,
    },
    Removed {
        sequence: u64,
        image_id: u64,
    },
}

/// Accumulator for kitty chunked transmissions.
#[cfg(feature = "kitty")]
#[derive(Clone)]
struct KittyChunkAccumulator {
    data: Vec<u8>,
    format: crate::model::KittyFormat,
    width: u32,
    height: u32,
    /// The first chunk's medium, compression, quietness and placement: later chunks carry only
    /// their data.
    details: crate::model::KittyTransmitDetails,
    /// How many bytes were announced (see [`announced_bytes`]).
    announced: usize,
}

/// The share of an announced transfer (one part in this many) that arrives before the rest gets
/// its room: announcing alone takes no memory.
#[cfg(feature = "kitty")]
const ARRIVED_SHARE: usize = 8;

#[cfg(feature = "kitty")]
impl KittyChunkAccumulator {
    /// Take in the next chunk.
    fn receive(&mut self, chunk: &[u8]) {
        let arrived = self.data.len();
        if self.data.capacity() < self.announced
            && arrived.saturating_add(chunk.len()) >= self.announced / ARRIVED_SHARE
        {
            // Not grown step by step from here, each a copy under the pane's locks. When there
            // is no such room, it grows as far as it can.
            let rest = self.announced.saturating_sub(arrived);
            let _ = self.data.try_reserve_exact(rest);
        }
        self.data.extend_from_slice(chunk);
    }
}

/// How many bytes a chunked transmission says it will have: raw pixels sent as they are, at most
/// `limit`. 0 when it does not say.
#[cfg(feature = "kitty")]
fn announced_bytes(
    format: crate::model::KittyFormat,
    width: u32,
    height: u32,
    details: &crate::model::KittyTransmitDetails,
    limit: usize,
) -> usize {
    let channels = match format {
        crate::model::KittyFormat::Rgb => 3,
        crate::model::KittyFormat::Rgba => 4,
        crate::model::KittyFormat::Png => return 0,
    };
    if details.compressed || details.medium != crate::model::KittyMedium::Direct {
        return 0;
    }
    // Sizes come from the pane's output: never let their product overflow.
    u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|pixels| pixels.checked_mul(channels))
        .and_then(|bytes| usize::try_from(bytes).ok())
        .filter(|bytes| *bytes <= limit)
        .unwrap_or(0)
}

/// Image bytes shared by every registry of one budget (all of a server's panes), and the most
/// they may hold together. Clones share the same count.
#[derive(Clone, Debug)]
pub struct ImageBudget {
    limit: usize,
    used: std::sync::Arc<switchy_thread::sync::atomic::AtomicUsize>,
}

impl ImageBudget {
    /// A budget of at most `limit` bytes (0: unlimited, only counted).
    #[must_use]
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            used: std::sync::Arc::default(),
        }
    }

    /// The bytes the registries of this budget hold now.
    #[must_use]
    pub fn used(&self) -> usize {
        self.used
            .load(switchy_thread::sync::atomic::Ordering::Relaxed)
    }

    /// The most bytes they may hold (0: unlimited).
    #[must_use]
    pub const fn limit(&self) -> usize {
        self.limit
    }
}

/// What one registry has charged to its budget. A copy of a registry (a capture) is charged
/// nothing; dropping the registry returns its charge.
#[derive(Debug, Default)]
struct BudgetCharge {
    budget: Option<ImageBudget>,
    charged: usize,
}

impl Clone for BudgetCharge {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl Drop for BudgetCharge {
    fn drop(&mut self) {
        self.set(0);
    }
}

impl BudgetCharge {
    /// A charge of nothing to the same budget.
    fn sibling(&self) -> Self {
        Self {
            budget: self.budget.clone(),
            charged: 0,
        }
    }

    /// Charge `bytes` in place of what was charged.
    fn set(&mut self, bytes: usize) {
        if let Some(budget) = &self.budget {
            use switchy_thread::sync::atomic::Ordering;
            if bytes > self.charged {
                budget
                    .used
                    .fetch_add(bytes - self.charged, Ordering::Relaxed);
            } else {
                budget
                    .used
                    .fetch_sub(self.charged - bytes, Ordering::Relaxed);
            }
        }
        self.charged = bytes;
    }

    /// The most bytes this registry may hold, with what the others of its budget hold.
    fn allowance(&self) -> Option<usize> {
        let budget = self.budget.as_ref().filter(|budget| budget.limit > 0)?;
        let others = budget.used().saturating_sub(self.charged);
        Some(budget.limit.saturating_sub(others))
    }
}

/// The limits one registry keeps.
#[derive(Clone, Debug)]
pub struct ImageLimits {
    /// Images kept (placed or retained in history).
    pub max_images: usize,
    /// Bytes one image may hold (0: unlimited); a larger one is dropped.
    pub max_image_bytes: usize,
    /// Bytes the registry's images may hold together (0: unlimited); the oldest go first.
    pub max_pane_bytes: usize,
    /// The budget shared with other registries, if any; the oldest of this registry's images go
    /// first when it is exceeded.
    pub budget: Option<ImageBudget>,
}

/// Most bytes one Kitty image may hold when the registry sets no byte limit.
#[cfg(feature = "kitty")]
const KITTY_IMAGE_BYTE_LIMIT: usize = 64 * 1024 * 1024;

/// Kitty's answer about an image over a limit.
#[cfg(feature = "kitty")]
const TOO_LARGE: &str = "EFBIG: image data too large";

/// Most pixels a PNG may say it has for a part of it to be shown: Kitty's own largest image,
/// 10,000 by 10,000. Reading a part takes memory for the part and a few rows, but time for all
/// rows down to it.
#[cfg(feature = "kitty")]
const KITTY_CUT_PNG_PIXELS: u64 = 10_000 * 10_000;

/// Which of a Kitty image's placements one is.
#[cfg(feature = "kitty")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum KittyPlacementKey {
    /// The one with this id; 0 is the last one made without an id.
    Id(u32),
    /// One made without an id before that, by its id among the retained images.
    Earlier(u64),
}

/// Where an image lies among those it overlaps, lowest first: Kitty's rule for its images. Others
/// have no layer and are created as they are placed, so they lie in the order of placement.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct StackPlace {
    /// Kitty's `z`.
    layer: i32,
    /// When the image was created: data sent again under an id does not create it again.
    created: u64,
    /// When the placement was created: placing it again does not either.
    placed: u64,
}

/// Per-pane image storage with scroll tracking and delta queries.
#[derive(Clone)]
#[allow(dead_code)] // Fields used when image features are enabled; dead in minimal feature combos
pub struct ImageRegistry {
    images: Vec<PaneImage>,
    /// Original placements retained independently of the live projection.
    history: std::collections::BTreeMap<u64, (PaneImage, i64)>,
    /// Hidden normal-screen state while an alternate screen is active.
    normal_screen: Option<Box<ImageRegistry>>,
    /// Height used for subsequent live scroll projections.
    viewport_height: u16,
    next_id: u64,
    /// Where each image lies among the others.
    stack: std::collections::BTreeMap<u64, StackPlace>,
    /// Counts what [`StackPlace`] calls created.
    created: u64,
    /// Monotonic sequence counter; incremented on every change of the live images.
    sequence: u64,
    /// Maximum number of images kept per pane.
    max_images: usize,
    /// Maximum bytes of image payload per pane (0 = unlimited).
    max_bytes: usize,
    /// Maximum bytes of one image (0 = unlimited).
    max_image_bytes: usize,
    /// What this registry holds, charged to the budget it shares.
    charge: BudgetCharge,
    /// Change log for delta tracking: (sequence, event).
    change_log: Vec<ChangeLogEntry>,
    /// Maximum change log entries before compaction.
    max_change_log: usize,
    /// Whether decoding and encoding are left to the owner (see [`ImageWork`]).
    deferred: bool,
    /// Images shown until the one placed over them can be: the new id to the old one.
    replaced: std::collections::BTreeMap<u64, u64>,
    /// Images that cannot be shown as they lie, for a limit or for want of memory: kept off the
    /// screen until all of their rows are on it. The first to go when the registry is full.
    left_out: std::collections::BTreeSet<u64>,
    /// Images that lie wholly under an opaque one: not sent to clients, nor made ready for them,
    /// until they no longer do.
    covered: std::collections::BTreeSet<u64>,
    /// Whether images that lie over others are opaque, as far as that is known.
    opaque: std::collections::BTreeMap<u64, bool>,
    /// Images that would cover another one if they are opaque: [`Self::work`] finds out.
    unjudged: std::collections::BTreeSet<u64>,

    // Kitty-specific state
    #[cfg(feature = "kitty")]
    kitty_transmitted: std::collections::BTreeMap<u32, crate::model::KittyTransmittedImage>,
    #[cfg(feature = "kitty")]
    kitty_placements: std::collections::BTreeMap<(u32, KittyPlacementKey), u64>,
    /// Kitty images whose data was sent since their last placement without an id: the next such
    /// placement replaces those of the old data.
    #[cfg(feature = "kitty")]
    kitty_sent: std::collections::BTreeSet<u32>,
    /// When the Kitty images that are transmitted or placed were created.
    #[cfg(feature = "kitty")]
    kitty_created: std::collections::BTreeMap<u32, u64>,
    /// Accumulator for kitty chunked transmissions.
    #[cfg(feature = "kitty")]
    kitty_pending_chunks: std::collections::BTreeMap<u32, KittyChunkAccumulator>,
    /// The image whose chunks are arriving: a chunk without an image id continues it.
    #[cfg(feature = "kitty")]
    kitty_chunking: Option<u32>,
    /// Kitty replies owed to the pane's program, in order (see [`Self::take_replies`]).
    #[cfg(feature = "kitty")]
    kitty_replies: Vec<u8>,
    /// See [`Self::with_shown`].
    shown: Option<Shown>,
}

/// Whether anyone may see the pane's images now.
#[derive(Clone)]
struct Shown(
    // Only Kitty has queries to answer.
    #[cfg_attr(not(feature = "kitty"), allow(dead_code))]
    std::sync::Arc<dyn Fn() -> bool + Send + Sync>,
);

impl std::fmt::Debug for Shown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Shown")
    }
}

/// Immutable retained placements for a text capture. No live delta log or
/// in-progress protocol transfers are copied into a history pin.
#[derive(Clone)]
pub struct ImageHistorySnapshot {
    registry: ImageRegistry,
}

impl ImageHistorySnapshot {
    /// Project captured placements through a caller-owned content mapping.
    /// Mapping returns a viewport-relative row and column; source geometry stays
    /// unchanged. The caller supplies the same captured text mapping for every
    /// placement and charges its work independently of this allocation budget.
    ///
    /// Images that cannot be cut to the window are left out.
    ///
    /// # Errors
    /// When `map` fails or the budget is too small.
    pub fn project_mapped(
        &self,
        width: u16,
        height: u16,
        budget: &mut usize,
        mut map: impl FnMut(i64, u16) -> std::io::Result<(i64, u16)>,
    ) -> std::io::Result<Vec<PaneImage>> {
        if width == 0 || height == 0 {
            return Ok(Vec::new());
        }
        let mut projected = self.registry.capture_history(budget)?;
        for (image, row) in projected.registry.history.values_mut() {
            let (mapped_row, column) = map(*row, image.position.col)?;
            *row = mapped_row;
            image.position.col = column;
        }
        projected.registry.covered = projected.registry.find_covered(|_, row, col| (row, col));
        // Exclude horizontally invisible placements before vertical cropping,
        // which may decode payloads.
        projected
            .registry
            .history
            .retain(|_, (image, _)| image.position.col < width);
        let mut images = projected.registry.project_showable(0, height);
        images.retain_mut(|image| cut_to_width(image, width).is_ok());
        Ok(images)
    }

    /// The images in a window of `width` by `height` cells, whole, each with how many of its
    /// rows are above the window; one that starts there is placed at row 0. `map` is that of
    /// [`Self::project_mapped`]. Nothing is decoded, and the images' bytes are shared, not copied.
    ///
    /// # Errors
    /// When `map` fails.
    pub fn placed_in_window(
        &self,
        width: u16,
        height: u16,
        mut map: impl FnMut(i64, u16) -> std::io::Result<(i64, u16)>,
    ) -> std::io::Result<Vec<(PaneImage, u16)>> {
        let mut placed = Vec::new();
        let mut mapped = std::collections::BTreeMap::new();
        for (id, (image, row)) in &self.registry.history {
            mapped.insert(*id, map(*row, image.position.col)?);
        }
        let covered = self.registry.find_covered(|id, _, _| mapped[&id]);
        for (image, _) in self.registry.stacked() {
            if covered.contains(&image.id) {
                continue;
            }
            let (row, col) = mapped[&image.id];
            let end = row.saturating_add(i64::from(image.cell_size.rows));
            if col >= width || row >= i64::from(height) || end <= 0 {
                continue;
            }
            let hidden = u16::try_from(row.saturating_neg().max(0)).unwrap_or(u16::MAX);
            placed.push((
                PaneImage {
                    id: image.id,
                    protocol: image.protocol,
                    payload: ImagePayload {
                        raw: image.payload.raw.clone(),
                        pixels: None,
                    },
                    position: ImagePosition {
                        row: u16::try_from(row.max(0)).unwrap_or(u16::MAX),
                        col,
                    },
                    cell_size: image.cell_size,
                    pixel_size: image.pixel_size,
                },
                hidden,
            ));
        }
        Ok(placed)
    }

    /// Make the bytes of images that still waited for them when captured (see [`ImageWork`]):
    /// nothing else makes them for a capture. Encodes them, so not under a registry's lock.
    /// Images that cannot be encoded are dropped, as a registry drops them; returns why.
    pub fn finish(&mut self) -> Vec<std::io::Error> {
        let mut errors = Vec::new();
        self.registry.history.retain(|_, (image, _)| {
            let payload = &mut image.payload;
            if payload.raw.is_none()
                && let Some(pixels) = &payload.pixels
            {
                match encode_whole(pixels) {
                    Ok(bytes) => payload.raw = Some(bytes.into()),
                    Err(error) => {
                        errors.push(error);
                        return false;
                    }
                }
            }
            true
        });
        self.registry.covered = self.registry.find_covered(|_, row, col| (row, col));
        errors
    }

    /// What the capture holds, counted as [`ImageRegistry::history_capture_bytes`] does.
    ///
    /// # Errors
    /// When the sizes overflow.
    pub fn bytes(&self) -> std::io::Result<usize> {
        self.registry.history_capture_bytes()
    }

    /// The bytes of the captured images.
    pub fn contents(&self) -> impl Iterator<Item = &crate::ImageBytes> {
        let images = self.registry.history.values();
        images.filter_map(|(image, _)| image.payload.raw.as_ref())
    }

    /// Project this capture without observing subsequent output or deletion. Images that cannot
    /// be cut to the viewport are left out.
    #[must_use]
    pub fn project_viewport(&self, offset: usize, height: u16) -> Vec<PaneImage> {
        self.registry.project_showable(offset, height)
    }
}

impl ImageRegistry {
    /// Whether the registry holds no image anywhere: live, in history, or on a hidden normal
    /// screen. Screen changes then only flip state, so a caller may apply a run of them at once.
    #[must_use]
    pub fn holds_nothing(&self) -> bool {
        self.images.is_empty()
            && self.history.is_empty()
            && self
                .normal_screen
                .as_deref()
                .is_none_or(Self::holds_nothing)
    }

    /// Whether normal-screen placements need remapping, including hidden history.
    #[must_use]
    pub fn has_main_images(&self) -> bool {
        !self
            .normal_screen
            .as_deref()
            .unwrap_or(self)
            .history
            .is_empty()
    }

    /// Bytes [`Self::capture_history`] charges for a capture made now.
    pub fn history_capture_bytes(&self) -> std::io::Result<usize> {
        let source = self.normal_screen.as_deref().unwrap_or(self);
        source
            .history
            .values()
            .try_fold(std::mem::size_of::<ImageRegistry>(), |total, (image, _)| {
                total
                    .checked_add(std::mem::size_of::<PaneImage>() + 128)
                    .and_then(|total| {
                        total.checked_add(image.payload.raw.as_deref().map_or(0, <[u8]>::len))
                    })
                    .and_then(|total| {
                        total.checked_add(
                            image
                                .payload
                                .pixels
                                .as_ref()
                                .map_or(0, |pixels| pixels.data.len()),
                        )
                    })
            })
            .ok_or_else(|| std::io::Error::other("image capture size overflow"))
    }

    /// Copy retained placements only after charging their complete allocation.
    /// The caller must capture text under the same execution-state lock boundary.
    pub fn capture_history(&self, budget: &mut usize) -> std::io::Result<ImageHistorySnapshot> {
        let source = self.normal_screen.as_deref().unwrap_or(self);
        let bytes = self.history_capture_bytes()?;
        let remaining = budget
            .checked_sub(bytes)
            .ok_or_else(|| std::io::Error::other("image capture budget exhausted"))?;
        let mut registry = Self::with_limits(source.unbudgeted_limits());
        registry.history = source.history.clone();
        for old in source.replaced.values() {
            registry.history.remove(old);
        }
        registry.sequence = source.sequence;
        registry.next_id = source.next_id;
        registry.stack.clone_from(&source.stack);
        registry.created = source.created;
        registry.opaque.clone_from(&source.opaque);
        registry.covered = registry.find_covered(|_, row, col| (row, col));
        *budget = remaining;
        Ok(ImageHistorySnapshot { registry })
    }

    /// Create a new empty registry keeping at most `max_images` images of `max_bytes` bytes
    /// together, any one of them as large.
    pub fn new(max_images: usize, max_bytes: usize) -> Self {
        Self::with_limits(ImageLimits {
            max_images,
            max_image_bytes: max_bytes,
            max_pane_bytes: max_bytes,
            budget: None,
        })
    }

    /// Create a new empty registry keeping `limits`.
    pub fn with_limits(limits: ImageLimits) -> Self {
        let ImageLimits {
            max_images,
            max_image_bytes,
            max_pane_bytes: max_bytes,
            budget,
        } = limits;
        Self {
            images: Vec::new(),
            history: std::collections::BTreeMap::new(),
            normal_screen: None,
            viewport_height: u16::MAX,
            next_id: 1,
            stack: std::collections::BTreeMap::new(),
            created: 0,
            sequence: 0,
            max_images,
            max_bytes,
            max_image_bytes,
            charge: BudgetCharge { budget, charged: 0 },
            change_log: Vec::new(),
            max_change_log: 1000,
            deferred: false,
            replaced: std::collections::BTreeMap::new(),
            left_out: std::collections::BTreeSet::new(),
            covered: std::collections::BTreeSet::new(),
            opaque: std::collections::BTreeMap::new(),
            unjudged: std::collections::BTreeSet::new(),
            #[cfg(feature = "kitty")]
            kitty_transmitted: std::collections::BTreeMap::new(),
            #[cfg(feature = "kitty")]
            kitty_placements: std::collections::BTreeMap::new(),
            #[cfg(feature = "kitty")]
            kitty_sent: std::collections::BTreeSet::new(),
            #[cfg(feature = "kitty")]
            kitty_created: std::collections::BTreeMap::new(),
            #[cfg(feature = "kitty")]
            kitty_pending_chunks: std::collections::BTreeMap::new(),
            #[cfg(feature = "kitty")]
            kitty_chunking: None,
            #[cfg(feature = "kitty")]
            kitty_replies: Vec::new(),
            shown: None,
        }
    }

    /// Take the protocol replies owed to the pane's program for the events handled so far (Kitty
    /// graphics answers), to write back to it.
    pub fn take_replies(&mut self) -> Vec<u8> {
        #[cfg(feature = "kitty")]
        {
            std::mem::take(&mut self.kitty_replies)
        }
        #[cfg(not(feature = "kitty"))]
        {
            Vec::new()
        }
    }

    /// Set the initial viewport while constructing an empty registry.
    #[must_use]
    pub fn with_viewport_height(mut self, height: u16) -> Self {
        self.viewport_height = height;
        self
    }

    /// Ask `shown` whether anyone may see the pane's images when a program queries for Kitty
    /// graphics. While it says no, a query is not answered, as by a terminal without them; without
    /// it, queries always are. It is called with the registry locked, and only for a query.
    #[must_use]
    pub fn with_shown(mut self, shown: std::sync::Arc<dyn Fn() -> bool + Send + Sync>) -> Self {
        self.shown = Some(Shown(shown));
        self
    }

    /// Leave the decoding and encoding that showing images takes to the owner: [`Self::work`]
    /// gives it, to run without the registry's lock, and [`Self::finish`] takes the results. An
    /// image is not in a delta until then; what it replaces stays.
    #[must_use]
    pub const fn with_deferred_work(mut self) -> Self {
        self.deferred = true;
        self
    }

    /// Switch screen-local image state, preserving the hidden normal screen.
    /// Placement IDs and change sequence remain monotonic across switches.
    pub fn set_alternate_screen(&mut self, alternate: bool) {
        if alternate == self.normal_screen.is_some() {
            return;
        }
        let old_ids = self.images.iter().map(|image| image.id).collect::<Vec<_>>();
        let sequence = self.sequence;
        let next_id = self.next_id;
        let created = self.created;
        let log = std::mem::take(&mut self.change_log);
        if alternate {
            let mut empty = Self::with_limits(self.unbudgeted_limits());
            empty.charge = self.charge.sibling();
            empty.viewport_height = self.viewport_height;
            empty.deferred = self.deferred;
            empty.shown.clone_from(&self.shown);
            let normal = std::mem::replace(self, empty);
            self.normal_screen = Some(Box::new(normal));
        } else if let Some(normal) = self.normal_screen.take() {
            *self = *normal;
        }
        self.next_id = next_id;
        self.created = created;
        // Without images on either screen clients see no change ([`Self::note_live_change`]).
        self.sequence = sequence + u64::from(!old_ids.is_empty() || !self.images.is_empty());
        self.change_log = log;
        for image_id in old_ids {
            self.change_log.push(ChangeLogEntry::Removed {
                sequence: self.sequence,
                image_id,
            });
        }
        for image in &self.images {
            self.change_log.push(ChangeLogEntry::Added {
                sequence: self.sequence,
                image_id: image.id,
            });
        }
        self.compact_change_log();
        self.settle();
    }

    /// Handle an image event produced by the interceptor.
    ///
    /// `cell_width` and `cell_height` are the pane's cell dimensions in
    /// pixels, used to compute `cell_size` from pixel dimensions.
    ///
    /// Returns how an image shown by the event moves the cursor it was shown at: to its last
    /// row, past its last column. `None` when none was shown, or the program wants the cursor
    /// left where it is.
    pub fn handle_event(
        &mut self,
        event: ImageEvent,
        cell_pixel_width: u16,
        cell_pixel_height: u16,
    ) -> Option<crate::model::CursorMove> {
        let moved = self.apply_event(event, cell_pixel_width, cell_pixel_height);
        self.settle();
        moved
    }

    #[allow(unused_variables)]
    fn apply_event(
        &mut self,
        event: ImageEvent,
        cell_pixel_width: u16,
        cell_pixel_height: u16,
    ) -> Option<crate::model::CursorMove> {
        match event {
            #[cfg(feature = "sixel")]
            ImageEvent::SixelImage {
                data,
                position,
                pixel_size,
                ..
            } => {
                // Scrolling part of an image off the screen decodes it, so one that cannot be
                // decoded is not kept.
                if !crate::codec::sixel::decodable(pixel_size) {
                    return None;
                }
                let cell_size =
                    pixel_size_to_cells(pixel_size, cell_pixel_width, cell_pixel_height);
                self.add_image(
                    ImageProtocol::Sixel,
                    ImagePayload {
                        raw: Some(data.into()),
                        pixels: None,
                    },
                    position,
                    cell_size,
                    pixel_size,
                );
                Some(cursor_move(cell_size, true))
            }

            #[cfg(feature = "kitty")]
            ImageEvent::KittyCommand { command: cmd, .. } => {
                self.handle_kitty_command(cmd, cell_pixel_width, cell_pixel_height)
            }

            #[cfg(feature = "iterm2")]
            ImageEvent::ITerm2Image { data, position, .. } => {
                let (params, bytes) = crate::codec::iterm2::parse_body(&data)?;
                if !params.inline {
                    return None;
                }
                let pixel_size = crate::codec::iterm2::estimate_pixel_size(&bytes)?;
                let mut cell_size =
                    pixel_size_to_cells(pixel_size, cell_pixel_width, cell_pixel_height);
                // Bare numeric dimensions in OSC 1337 are terminal cells.
                if let Some(cols) = params
                    .width
                    .as_deref()
                    .and_then(|value| value.parse::<u16>().ok())
                    .filter(|value| *value > 0)
                {
                    cell_size.cols = cols;
                }
                if let Some(rows) = params
                    .height
                    .as_deref()
                    .and_then(|value| value.parse::<u16>().ok())
                    .filter(|value| *value > 0)
                {
                    cell_size.rows = rows;
                }
                self.add_image(
                    ImageProtocol::ITerm2,
                    ImagePayload {
                        raw: Some(data.into()),
                        pixels: None,
                    },
                    position,
                    cell_size,
                    pixel_size,
                );
                (!params.keeps_cursor).then(|| cursor_move(cell_size, false))
            }
        }
    }

    /// Insert a new image into the registry.
    #[allow(dead_code)] // Called from feature-gated image processing paths
    fn add_image(
        &mut self,
        protocol: ImageProtocol,
        payload: ImagePayload,
        position: ImagePosition,
        cell_size: ImageCellSize,
        pixel_size: ImagePixelSize,
    ) {
        let now = self.create();
        let place = StackPlace {
            layer: 0,
            created: now,
            placed: now,
        };
        self.add_image_at(place, protocol, payload, position, cell_size, pixel_size);
    }

    const fn create(&mut self) -> u64 {
        self.created += 1;
        self.created
    }

    #[allow(dead_code)] // Called from add_image which is feature-gated
    fn add_image_at(
        &mut self,
        place: StackPlace,
        protocol: ImageProtocol,
        payload: ImagePayload,
        position: ImagePosition,
        cell_size: ImageCellSize,
        pixel_size: ImagePixelSize,
    ) -> bool {
        // The image as the program sent it or as it is passed on, whichever is larger: not both
        // together, or a screenful of raw pixels would be over a limit it is well within.
        let largest = payload.raw.as_deref().map_or(0, <[u8]>::len).max(
            payload
                .pixels
                .as_ref()
                .map_or(0, |pixels| pixels.data.len()),
        );
        if self.max_image_bytes > 0 && largest > self.max_image_bytes {
            return false;
        }
        let id = self.next_id;
        self.next_id += 1;
        self.sequence += 1;

        let image = PaneImage {
            id,
            protocol,
            payload,
            position,
            cell_size,
            pixel_size,
        };

        if position.row < self.viewport_height {
            self.change_log.push(ChangeLogEntry::Added {
                sequence: self.sequence,
                image_id: image.id,
            });
            self.images.push(PaneImage {
                payload: self.live_payload(&image.payload),
                ..image
            });
        }
        self.history.insert(id, (image, i64::from(position.row)));
        self.stack.insert(id, place);
        self.judge_overlaps(id);
        // Before a limit picks what goes: what this image covers goes first.
        self.settle_covered();
        self.compact_change_log();
        self.enforce_limits();
        self.history.contains_key(&id)
    }

    /// Remove images exceeding the per-pane limits (oldest first).
    #[allow(dead_code)] // Called from add_image which is feature-gated
    fn enforce_limits(&mut self) {
        while self.images.len() > self.max_images
            || (self.max_bytes > 0 && self.total_bytes() > self.max_bytes)
        {
            let live = self.images.iter().map(|image| image.id);
            let Some(id) = live.min_by_key(|id| (!self.covered.contains(id), *id)) else {
                break;
            };
            self.images.retain(|image| image.id != id);
            self.sequence += 1;
            self.change_log.push(ChangeLogEntry::Removed {
                sequence: self.sequence,
                image_id: id,
            });
        }
        let allowance = self.charge.allowance();
        while self.history.len() > self.max_images
            || (self.max_bytes > 0 && self.history_bytes() > self.max_bytes)
            || allowance.is_some_and(|allowance| self.retained_bytes() > allowance)
        {
            let Some(id) = self.first_to_go() else {
                break;
            };
            self.history.remove(&id);
            self.left_out.remove(&id);
            self.images.retain(|image| image.id != id);
            self.sequence += 1;
            self.change_log.push(ChangeLogEntry::Removed {
                sequence: self.sequence,
                image_id: id,
            });
        }
        #[cfg(feature = "kitty")]
        self.kitty_placements
            .retain(|_, id| self.history.contains_key(id));
        self.compact_change_log();
    }

    /// The image limits remove next: those nobody sees before those on screen, the oldest first.
    fn first_to_go(&self) -> Option<u64> {
        let images = self.history.iter();
        images
            .min_by_key(|(id, (image, row))| {
                let seen = if self.left_out.contains(id) {
                    0
                } else if self.covered.contains(id) {
                    1
                } else if row.saturating_add(i64::from(image.cell_size.rows)) <= 0 {
                    2
                } else {
                    3
                };
                (seen, **id)
            })
            .map(|(id, _)| *id)
    }

    /// Of the images that would cover the new image `id`, or that it would cover, find out
    /// whether they are opaque: here, or as [`Self::work`]. Others are never decoded for it.
    fn judge_overlaps(&mut self, id: u64) {
        let Some((image, row)) = self.history.get(&id) else {
            return;
        };
        let (new, place) = (Placed::new(image, *row), self.place_of(id));
        let over = self
            .history
            .iter()
            .filter(|(other, _)| **other != id)
            .filter_map(|(&other, (image, row))| {
                let lies = Placed::new(image, *row);
                if self.place_of(other) > place {
                    lies.covers(&new).then_some(other)
                } else {
                    new.covers(&lies).then_some(id)
                }
            })
            .filter(|upper| !self.opaque.contains_key(upper))
            .collect::<std::collections::BTreeSet<_>>();
        for upper in over {
            let (image, _) = &self.history[&upper];
            let pixels = image.payload.pixels.as_ref();
            if pixels.is_some_and(|pixels| pixels.format == crate::model::PixelFormat::Rgb8) {
                self.opaque.insert(upper, true);
            } else if self.deferred {
                self.unjudged.insert(upper);
            } else {
                self.opaque.insert(upper, is_opaque(image));
            }
        }
    }

    /// The images that lie wholly under an opaque one which can be shown, when each lies where
    /// `at` puts it, given its row and column.
    fn find_covered(
        &self,
        at: impl Fn(u64, i64, u16) -> (i64, u16),
    ) -> std::collections::BTreeSet<u64> {
        let placed = |id: u64, image, row| {
            let mut placed = Placed::new(image, row);
            (placed.row, placed.col) = at(id, placed.row, placed.col);
            (self.place_of(id), placed)
        };
        let covers = self
            .opaque
            .iter()
            .filter(|(id, opaque)| **opaque && !self.left_out.contains(id))
            .filter_map(|(id, _)| self.history.get(id))
            .filter(|(image, _)| image.payload.raw.is_some())
            .map(|(image, row)| placed(image.id, image, *row))
            .collect::<Vec<_>>();
        if covers.is_empty() {
            return std::collections::BTreeSet::new();
        }
        self.history
            .iter()
            .filter(|(id, (image, row))| {
                let (place, lower) = placed(**id, image, *row);
                covers
                    .iter()
                    .any(|(above, upper)| *above > place && upper.covers(&lower))
            })
            .map(|(id, _)| *id)
            .collect()
    }

    /// Have clients drop the images that came to lie under an opaque one, and get back those that
    /// no longer do.
    fn settle_covered(&mut self) {
        let covered = self.find_covered(|_, row, col| (row, col));
        if covered == self.covered {
            return;
        }
        for &image_id in covered.symmetric_difference(&self.covered) {
            if !self.images.iter().any(|image| image.id == image_id) {
                continue;
            }
            self.sequence += 1;
            let sequence = self.sequence;
            self.change_log.push(if covered.contains(&image_id) {
                ChangeLogEntry::Removed { sequence, image_id }
            } else {
                ChangeLogEntry::Added { sequence, image_id }
            });
        }
        self.covered = covered;
        self.compact_change_log();
    }

    /// Remove images whose replacement is gone or can be shown.
    fn drop_replaced(&mut self) {
        let done = self
            .replaced
            .iter()
            .filter(|(new, _)| {
                // Neither is made ready, so nothing else would end the wait.
                if self.left_out.contains(new) || self.covered.contains(new) {
                    return true;
                }
                let waits = |image: &PaneImage| image.id == **new && self.waits(image);
                self.history
                    .get(new)
                    .is_none_or(|(image, _)| image.payload.raw.is_some())
                    && !self.images.iter().any(waits)
            })
            .map(|(&new, &old)| (new, old))
            .collect::<Vec<_>>();
        for (new, old) in done {
            self.replaced.remove(&new);
            self.remove_image(old);
        }
    }

    /// Compact the change log if it exceeds the maximum size.
    fn compact_change_log(&mut self) {
        if self.change_log.len() > self.max_change_log {
            // Drop the oldest half.
            let keep = self.max_change_log / 2;
            self.change_log.drain(..self.change_log.len() - keep);
        }
    }

    /// Bytes the placements retained in history hold.
    fn history_bytes(&self) -> usize {
        self.history
            .values()
            .map(|(image, _)| payload_bytes(&image.payload))
            .sum()
    }

    /// Bytes this registry holds: history, the live projection, and Kitty uploads (a hidden
    /// normal screen is charged by its own registry).
    fn retained_bytes(&self) -> usize {
        let held = self.history_bytes().saturating_add(self.total_bytes());
        #[cfg(feature = "kitty")]
        let held = held
            .saturating_add(
                self.kitty_transmitted
                    .values()
                    .map(|image| image.data.len())
                    .sum::<usize>(),
            )
            .saturating_add(
                self.kitty_pending_chunks
                    .values()
                    .map(|image| image.data.len())
                    .sum::<usize>(),
            );
        held
    }

    /// Charge what this registry (and a hidden normal screen) holds to its budget.
    fn settle(&mut self) {
        // One that came to be covered is not made ready, so what it replaces goes now; without
        // that, others may show again.
        self.settle_covered();
        self.drop_replaced();
        self.stack.retain(|id, _| self.history.contains_key(id));
        self.left_out.retain(|id| self.history.contains_key(id));
        self.opaque.retain(|id, _| self.history.contains_key(id));
        self.unjudged.retain(|id| self.history.contains_key(id));
        self.settle_covered();
        #[cfg(feature = "kitty")]
        self.kitty_created.retain(|id, _| {
            self.kitty_transmitted.contains_key(id)
                || self.kitty_pending_chunks.contains_key(id)
                || self.kitty_placements.keys().any(|(placed, _)| placed == id)
        });
        #[cfg(feature = "kitty")]
        self.kitty_sent
            .retain(|id| self.kitty_created.contains_key(id));
        let held = self.retained_bytes();
        self.charge.set(held);
        if let Some(normal) = self.normal_screen.as_mut() {
            normal.settle();
        }
    }

    /// The bytes this registry and a hidden normal screen hold.
    #[must_use]
    pub fn held_bytes(&self) -> usize {
        self.retained_bytes()
            .saturating_add(self.normal_screen.as_deref().map_or(0, Self::held_bytes))
    }

    /// This registry's limits, without its budget.
    fn unbudgeted_limits(&self) -> ImageLimits {
        ImageLimits {
            max_images: self.max_images,
            max_image_bytes: self.max_image_bytes,
            max_pane_bytes: self.max_bytes,
            budget: None,
        }
    }

    #[allow(dead_code)] // Called from enforce_limits which is feature-gated
    fn total_bytes(&self) -> usize {
        self.images
            .iter()
            .map(|img| {
                img.payload.raw.as_ref().map_or(0, |r| r.len())
                    + img.payload.pixels.as_ref().map_or(0, |p| p.data.len())
            })
            .sum()
    }

    /// Advance retained anchors and rebuild the live crop from original pixels.
    /// Fully offscreen originals remain available for history projection.
    pub fn scroll_up(&mut self, lines: u16) -> std::io::Result<()> {
        self.scroll_anchors_up(i64::MAX, lines)
    }

    /// [`Self::scroll_up`] for a scroll of the rows down to `bottom` only, whose top rows went
    /// into history. An image moves with the row its top is on: one starting below `bottom`
    /// stays, one already in history moves on with it.
    pub fn scroll_region_up(&mut self, bottom: u16, lines: u16) -> std::io::Result<()> {
        self.scroll_anchors_up(i64::from(bottom), lines)
    }

    /// Move the images anchored at row `last` or above up by `lines`.
    fn scroll_anchors_up(&mut self, last: i64, lines: u16) -> std::io::Result<()> {
        if lines == 0 || !self.history.values().any(|(_, row)| *row <= last) {
            return Ok(());
        }
        let lines = i64::from(lines);
        // For undoing it: the rows that cannot move all the way, in practice none, so a scroll
        // copies nothing.
        let mut saturated = Vec::new();
        for (&id, (_, row)) in &mut self.history {
            if *row <= last {
                if row.checked_sub(lines).is_none() {
                    saturated.push((id, *row));
                }
                *row = row.saturating_sub(lines);
            }
        }
        let height = self.viewport_height;
        self.left_out.retain(|id| {
            self.history.get(id).is_some_and(|(image, row)| {
                ShownRows::of(image, *row, height).is_none_or(|shown| shown.clipped)
            })
        });
        let projected = match self.project_live(height, self.deferred) {
            Ok(projected) => projected,
            Err(error) => {
                // Those that stayed are below `last`, those that moved `lines` above it.
                for (_, row) in self.history.values_mut() {
                    if *row <= last.saturating_sub(lines) {
                        *row = row.saturating_add(lines);
                    }
                }
                for (id, row) in saturated {
                    if let Some((_, moved)) = self.history.get_mut(&id) {
                        *moved = row;
                    }
                }
                return Err(error);
            }
        };
        if self.images.is_empty() && projected.is_empty() {
            // Only images above the screen moved: no change to tell clients of.
            return Ok(());
        }
        self.sequence += 1;
        for old in &self.images {
            if !projected.iter().any(|image| image.id == old.id) {
                self.change_log.push(ChangeLogEntry::Removed {
                    sequence: self.sequence,
                    image_id: old.id,
                });
            }
        }
        for image in &projected {
            self.change_log.push(ChangeLogEntry::Added {
                sequence: self.sequence,
                image_id: image.id,
            });
        }
        self.images = projected;
        self.compact_change_log();
        self.settle();
        Ok(())
    }

    /// Reproject the active alternate screen after a height change without
    /// moving its placements or touching hidden normal-screen history.
    ///
    /// Images that cannot be shown at the new height are left out; returns why.
    pub fn resize_alternate_viewport(&mut self, height: u16) -> Vec<std::io::Error> {
        if self.normal_screen.is_none() {
            if self.history.is_empty() {
                self.viewport_height = height;
            }
            return Vec::new();
        }
        let (projected, errors) = self.project_resized(height);
        // An empty hidden screen still needs the new geometry. Otherwise
        // leaving alternate mode restores a stale height for future images.
        if let Some(normal) = self.normal_screen.as_mut()
            && normal.history.is_empty()
        {
            normal.viewport_height = height;
        }
        self.commit_alternate_projection(projected);
        self.viewport_height = height;
        self.settle();
        errors
    }

    fn commit_alternate_projection(&mut self, projected: Vec<PaneImage>) {
        if projected == self.images {
            return;
        }
        self.sequence += 1;
        for old in &self.images {
            if !projected.iter().any(|image| image.id == old.id) {
                self.change_log.push(ChangeLogEntry::Removed {
                    sequence: self.sequence,
                    image_id: old.id,
                });
            }
        }
        for image in &projected {
            self.change_log.push(ChangeLogEntry::Added {
                sequence: self.sequence,
                image_id: image.id,
            });
        }
        self.images = projected;
        self.compact_change_log();
    }

    /// Atomically remap retained normal-screen anchors during a geometry change.
    /// The caller maps against the pre-resize text capture. A failed mapping
    /// leaves all placement state and revisions unchanged. Images that cannot be
    /// shown at the new height are left out; returns why. None keeps a screen
    /// from taking its size.
    pub fn remap_positions(
        &mut self,
        height: u16,
        mut map: impl FnMut(i64, u16) -> std::io::Result<(i64, u16)>,
    ) -> std::io::Result<Vec<std::io::Error>> {
        if let Some(normal) = self.normal_screen.as_mut() {
            let mut errors = normal.remap_positions(height, map)?;
            let (projected, more) = self.project_resized(height);
            errors.extend(more);
            self.commit_alternate_projection(projected);
            self.viewport_height = height;
            self.settle();
            return Ok(errors);
        }
        let positions = self
            .history
            .iter()
            .map(|(&id, (image, row))| map(*row, image.position.col).map(|position| (id, position)))
            .collect::<std::io::Result<std::collections::BTreeMap<_, _>>>()?;
        for (id, (image, row)) in &mut self.history {
            let (mapped_row, column) = positions[id];
            *row = mapped_row;
            image.position.col = column;
        }
        let (projected, errors) = self.project_resized(height);
        self.sequence += 1;
        for old in &self.images {
            if !projected.iter().any(|image| image.id == old.id) {
                self.change_log.push(ChangeLogEntry::Removed {
                    sequence: self.sequence,
                    image_id: old.id,
                });
            }
        }
        for image in &projected {
            self.change_log.push(ChangeLogEntry::Added {
                sequence: self.sequence,
                image_id: image.id,
            });
        }
        self.images = projected;
        self.viewport_height = height;
        self.compact_change_log();
        self.settle();
        Ok(errors)
    }

    /// Replace the registry contents with a caller-projected image scene.
    ///
    /// Images are matched by ID. New and changed images are recorded as
    /// additions, absent IDs as removals, and byte/count limits are enforced.
    pub fn replace_images(&mut self, images: Vec<PaneImage>) {
        let previous = self
            .images
            .iter()
            .map(|image| (image.id, image.clone()))
            .collect::<std::collections::BTreeMap<_, _>>();
        let next_ids = images
            .iter()
            .map(|image| image.id)
            .collect::<std::collections::BTreeSet<_>>();
        let mut changed = false;

        for image in &self.images {
            if !next_ids.contains(&image.id) {
                self.sequence = self.sequence.saturating_add(1);
                self.change_log.push(ChangeLogEntry::Removed {
                    sequence: self.sequence,
                    image_id: image.id,
                });
                changed = true;
            }
        }
        for image in &images {
            if previous.get(&image.id) != Some(image) {
                self.sequence = self.sequence.saturating_add(1);
                self.change_log.push(ChangeLogEntry::Added {
                    sequence: self.sequence,
                    image_id: image.id,
                });
                changed = true;
            }
        }
        self.history = images
            .iter()
            .map(|image| (image.id, (image.clone(), i64::from(image.position.row))))
            .collect();
        self.images = images;
        self.opaque.clear();
        self.unjudged.clear();
        if changed {
            self.compact_change_log();
            self.enforce_limits();
        }
        self.settle();
    }

    /// Where the image lies; one nobody said it of, by its id.
    fn place_of(&self, id: u64) -> StackPlace {
        self.stack.get(&id).copied().unwrap_or(StackPlace {
            layer: 0,
            created: id,
            placed: id,
        })
    }

    /// The retained images and their rows, lowest first.
    fn stacked(&self) -> Vec<&(PaneImage, i64)> {
        let mut images = self.history.values().collect::<Vec<_>>();
        images.sort_by_key(|(image, _)| self.place_of(image.id));
        images
    }

    /// The live images, lowest first.
    fn stacked_live(&self) -> Vec<&PaneImage> {
        let mut images = self.images.iter().collect::<Vec<_>>();
        images.sort_by_key(|image| self.place_of(image.id));
        images
    }

    /// Have `images`, given lowest first, lie in that order.
    fn stack_as_given(&mut self, images: impl Iterator<Item = u64>) {
        for id in images {
            let now = self.create();
            let place = StackPlace {
                layer: 0,
                created: now,
                placed: now,
            };
            self.stack.insert(id, place);
        }
    }

    /// Get all images currently in the registry.
    pub fn images(&self) -> &[PaneImage] {
        &self.images
    }

    /// Get images visible within a viewport of `height` rows starting at
    /// scrollback `offset` (0 = bottom/live).
    pub fn images_in_viewport(&self, offset: usize, height: u16) -> Vec<&PaneImage> {
        let offset = i64::try_from(offset).unwrap_or(i64::MAX);
        self.history
            .values()
            .filter_map(|(image, row)| {
                let top = row.saturating_add(offset);
                (top < i64::from(height) && top.saturating_add(i64::from(image.cell_size.rows)) > 0)
                    .then_some(image)
            })
            .collect()
    }

    /// Cut what [`ImageHistorySnapshot::placed_in_window`] gave to that window, in the order given.
    /// Images that cannot be cut are left out.
    #[must_use]
    pub fn cut_to_window(images: Vec<(PaneImage, u16)>, width: u16, height: u16) -> Vec<PaneImage> {
        let mut registry = Self::default();
        registry.stack_as_given(images.iter().map(|(image, _)| image.id));
        for (image, hidden) in images {
            let row = i64::from(image.position.row) - i64::from(hidden);
            registry.history.insert(image.id, (image, row));
        }
        ImageHistorySnapshot { registry }
            .project_mapped(width, height, &mut { usize::MAX }, |row, col| {
                Ok((row, col))
            })
            .unwrap_or_default() // Neither the mapping nor the budget can fail.
    }

    /// Crop an immutable image region to a local row slice. Always crop from
    /// the retained source, never from a previously projected viewport.
    /// Images that cannot be cropped are left out.
    #[must_use]
    pub fn project_row_slice(images: &[PaneImage], start: u16, height: u16) -> Vec<PaneImage> {
        let mut registry = Self::default();
        registry.stack_as_given(images.iter().map(|image| image.id));
        for image in images {
            registry.history.insert(
                image.id,
                (
                    image.clone(),
                    i64::from(image.position.row) - i64::from(start),
                ),
            );
        }
        registry.project_showable(0, height)
    }

    /// Build a cropped viewport without modifying original pixels or placement size.
    /// Decode failures are explicit rather than presenting a healthy empty image.
    pub fn project_viewport(&self, offset: usize, height: u16) -> std::io::Result<Vec<PaneImage>> {
        self.project_each(offset, height).collect()
    }

    /// As [`Self::project_viewport`], without the images that cannot be cut.
    fn project_showable(&self, offset: usize, height: u16) -> Vec<PaneImage> {
        self.project_each(offset, height)
            .filter_map(Result::ok)
            .collect()
    }

    fn project_each(
        &self,
        offset: usize,
        height: u16,
    ) -> impl Iterator<Item = std::io::Result<PaneImage>> {
        let offset = i64::try_from(offset).unwrap_or(i64::MAX);
        let replaced = self
            .replaced
            .values()
            .collect::<std::collections::BTreeSet<_>>();
        self.stacked()
            .into_iter()
            .filter(move |(image, _)| {
                height > 0 && !replaced.contains(&image.id) && !self.covered.contains(&image.id)
            })
            .filter_map(move |(image, row)| {
                project_image(image, row.saturating_add(offset), height)
            })
    }

    /// The images on screen, made again from what programs sent (to check what clients show).
    pub fn projected(&self) -> std::io::Result<Vec<PaneImage>> {
        let replaced = self
            .replaced
            .values()
            .collect::<std::collections::BTreeSet<_>>();
        self.stacked_live()
            .into_iter()
            .filter(|live| !replaced.contains(&live.id) && !self.covered.contains(&live.id))
            .filter_map(|live| self.history.get(&live.id).map(|source| (live, source)))
            .filter_map(|(live, (image, row))| {
                if live.cell_size == image.cell_size {
                    // Whole, also where it hangs over the last row until the next change.
                    project_image(image, 0, u16::MAX).map(|whole| {
                        whole.map(|whole| PaneImage {
                            position: live.position,
                            ..whole
                        })
                    })
                } else {
                    project_image(image, *row, self.viewport_height)
                }
            })
            .collect()
    }

    /// The live projection at `height` rows. With `later`, images only partly on screen wait for
    /// [`Self::work`]; whole ones without their bytes do in any deferred registry.
    fn project_live(&self, height: u16, later: bool) -> std::io::Result<Vec<PaneImage>> {
        if !self.deferred {
            if height == 0 {
                return Ok(Vec::new());
            }
            // Oldest first, as below: that is the order limits remove them in.
            return self
                .history
                .values()
                .filter_map(|(image, row)| project_image(image, *row, height))
                .collect();
        }
        self.history
            .values()
            .filter_map(|(image, row)| {
                let shown = ShownRows::of(image, *row, height)?;
                if later && self.left_out.contains(&image.id) {
                    return None;
                }
                let payload = if !shown.clipped {
                    self.live_payload(&image.payload)
                } else if later {
                    ImagePayload::default()
                } else {
                    return project_image(image, *row, height).map(|projected| {
                        projected.map(|image| PaneImage {
                            payload: self.live_payload(&image.payload),
                            ..image
                        })
                    });
                };
                Some(Ok(PaneImage {
                    payload,
                    position: ImagePosition {
                        row: shown.top,
                        col: image.position.col,
                    },
                    cell_size: ImageCellSize {
                        rows: shown.rows,
                        ..image.cell_size
                    },
                    ..*image
                }))
            })
            .collect()
    }

    /// The live projection at a new `height`, without the images that cannot be cut to it; also
    /// why they cannot. They are kept: a cut that is too large, or lacks memory, says nothing
    /// about the image, which may be shown again at another height.
    fn project_resized(&mut self, height: u16) -> (Vec<PaneImage>, Vec<std::io::Error>) {
        self.left_out.clear();
        if let Ok(projected) = self.project_live(height, false) {
            return (projected, Vec::new());
        }
        let mut errors = Vec::new();
        let mut left_out = Vec::new();
        for (&id, (image, row)) in &self.history {
            if let Some(Err(error)) = project_image(image, *row, height) {
                errors.push(error);
                left_out.push(id);
            }
        }
        let left_out = left_out
            .into_iter()
            .filter_map(|id| Some((id, self.history.remove(&id)?)))
            .collect::<Vec<_>>();
        let projected = self.project_live(height, false).unwrap_or_else(|error| {
            errors.push(error);
            Vec::new()
        });
        self.left_out = left_out.iter().map(|(id, _)| *id).collect();
        self.history.extend(left_out);
        (projected, errors)
    }

    /// The payload of an image in the live projection: only its bytes in a deferred registry,
    /// and nothing before it has them.
    fn live_payload(&self, payload: &ImagePayload) -> ImagePayload {
        if self.deferred {
            ImagePayload {
                raw: payload.raw.clone(),
                pixels: None,
            }
        } else {
            payload.clone()
        }
    }

    /// Whether a live image waits for [`Self::work`] to be run.
    const fn waits(&self, image: &PaneImage) -> bool {
        self.deferred && image.payload.raw.is_none()
    }

    /// The decoding and encoding images wait for (see [`Self::with_deferred_work`]).
    #[must_use]
    pub fn work(&self) -> Vec<ImageWork> {
        if !self.deferred {
            return Vec::new();
        }
        let replaced = self
            .replaced
            .values()
            .collect::<std::collections::BTreeSet<_>>();
        let waiting = self
            .images
            .iter()
            .filter(|image| self.waits(image))
            .map(|image| (image.id, image.cell_size))
            .collect::<std::collections::BTreeMap<_, _>>();
        self.history
            .iter()
            .filter(|(id, (image, _))| {
                !replaced.contains(id)
                    && !self.left_out.contains(id)
                    && !self.covered.contains(id)
                    && (waiting.contains_key(id)
                        || image.payload.raw.is_none()
                        || self.unjudged.contains(id))
            })
            .map(|(id, (image, row))| ImageWork {
                image: image.clone(),
                row: *row,
                height: self.viewport_height,
                cut: waiting.get(id).is_some_and(|size| *size != image.cell_size),
                judge: self.unjudged.contains(id),
            })
            .collect()
    }

    /// Take what running [`Self::work`] made. The registry may have changed meanwhile: an image
    /// that is gone stays gone, and one that moved is work again. Returns why images could not be
    /// shown. Damaged ones are removed; one that is too large to be cut, or for which there was no
    /// memory, is kept off the screen until all of it is on it.
    pub fn finish(&mut self, finished: Vec<FinishedImage>) -> Vec<std::io::Error> {
        let mut errors = Vec::new();
        for FinishedImage {
            work,
            result,
            opaque,
        } in finished
        {
            let id = work.image.id;
            let Some((image, row)) = self.history.get_mut(&id) else {
                continue;
            };
            let too_large = |raw: Option<&crate::ImageBytes>| {
                self.max_image_bytes > 0 && raw.is_some_and(|raw| raw.len() > self.max_image_bytes)
            };
            let (whole, shown) = match result {
                Ok((whole, _)) if too_large(whole.as_ref()) => {
                    self.remove_image(id);
                    continue;
                }
                Ok(made) => made,
                Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
                    errors.push(error);
                    self.remove_image(id);
                    continue;
                }
                Err(_) if *row != work.row || self.viewport_height != work.height => continue,
                Err(error) => {
                    errors.push(error);
                    self.leave_out(id);
                    continue;
                }
            };
            if image.payload.raw.is_none() {
                image.payload.raw = whole;
            }
            if let Some(opaque) = opaque {
                self.opaque.insert(id, opaque);
                self.unjudged.remove(&id);
            }
            let current = *row == work.row
                && image.position.col == work.image.position.col
                && self.viewport_height == work.height;
            if let Some(live) = self.images.iter_mut().find(|live| live.id == id)
                && live.payload.raw.is_none()
            {
                if live.cell_size == image.cell_size {
                    live.payload.raw = image.payload.raw.clone();
                } else if let Some(shown) = shown.filter(|_| current) {
                    *live = shown;
                    live.payload.pixels = None;
                } else {
                    continue;
                }
                self.sequence += 1;
                self.change_log.push(ChangeLogEntry::Added {
                    sequence: self.sequence,
                    image_id: id,
                });
            }
        }
        self.settle_covered();
        self.enforce_limits();
        self.settle();
        errors
    }

    /// Remove placements whose final row is older than retained terminal history.
    /// Apply main-screen retention after a geometry change, including while
    /// the main screen is hidden. Alternate-screen placements are unaffected.
    pub fn evict_main_history(&mut self, retained_rows: usize) {
        if let Some(normal) = self.normal_screen.as_mut() {
            normal.evict_history(retained_rows);
        } else {
            self.evict_history(retained_rows);
        }
    }

    pub fn evict_history(&mut self, retained_rows: usize) {
        let oldest = i64::try_from(retained_rows)
            .unwrap_or(i64::MAX)
            .saturating_neg();
        let before = self.history.len();
        self.history
            .retain(|_, (image, row)| row.saturating_add(i64::from(image.cell_size.rows)) > oldest);
        if self.history.len() != before {
            self.sequence += 1;
        }
        #[cfg(feature = "kitty")]
        self.kitty_placements
            .retain(|_, id| self.history.contains_key(id));
        self.settle();
    }

    /// The live images that wait for nothing, lowest first.
    fn ready(&self) -> impl Iterator<Item = &PaneImage> {
        let images = self.stacked_live().into_iter();
        images.filter(|image| !self.waits(image) && !self.covered.contains(&image.id))
    }

    /// Compute a delta since the given sequence number, for a client that drops the images removed
    /// and puts those added on top, in their order. Images that lie over a changed one are among
    /// both, though they are what they were, so that they are over it again; those that overlap
    /// none of them are not.
    pub fn delta_since(&self, since_sequence: u64) -> ImageDelta {
        self.delta(since_sequence, true)
    }

    /// [`Self::delta_since`] with the changed images alone, for clients that are sent the bytes of
    /// all that is added and order the images by themselves.
    pub fn changes_since(&self, since_sequence: u64) -> ImageDelta {
        self.delta(since_sequence, false)
    }

    fn delta(&self, since_sequence: u64, in_order: bool) -> ImageDelta {
        if since_sequence == 0 || since_sequence >= self.sequence {
            // Either first request (full snapshot) or already up to date.
            if since_sequence == 0 {
                return ImageDelta {
                    added: self.ready().map(sent).collect(),
                    removed: Vec::new(),
                    sequence: self.sequence,
                };
            }
            return ImageDelta {
                added: Vec::new(),
                removed: Vec::new(),
                sequence: self.sequence,
            };
        }

        // Check if the change log covers the requested range.
        let oldest_log_seq = self
            .change_log
            .first()
            .map(|e| match e {
                ChangeLogEntry::Added { sequence, .. }
                | ChangeLogEntry::Removed { sequence, .. } => *sequence,
            })
            .unwrap_or(0);

        if since_sequence < oldest_log_seq {
            // Change log was compacted past the client's sequence.
            // Fall back to full snapshot, in place of whatever the client has.
            return ImageDelta {
                added: self.ready().map(sent).collect(),
                removed: vec![bmux_attach_image_protocol::ALL_IMAGES],
                sequence: self.sequence,
            };
        }

        // A client may miss several updates, including placement and deletion
        // in the same PTY read. Return only the final state of each touched ID;
        // applying removals before additions must never resurrect an old image.
        let touched = self
            .change_log
            .iter()
            .filter_map(|entry| match entry {
                ChangeLogEntry::Added { sequence, image_id } if *sequence > since_sequence => {
                    Some(*image_id)
                }
                ChangeLogEntry::Removed { sequence, image_id } if *sequence > since_sequence => {
                    Some(*image_id)
                }
                _ => None,
            })
            .collect::<std::collections::BTreeSet<_>>();
        let gone = |id: &u64| {
            self.covered.contains(id) || !self.images.iter().any(|image| image.id == *id)
        };
        let mut removed = touched.iter().copied().filter(gone).collect::<Vec<_>>();
        let mut added = Vec::new();
        let mut areas = Vec::new();
        // One that waits is left out: what the client has of it stays until the rest is made.
        for image in self.ready() {
            let area = bmux_tui::geometry::Rect::new(
                image.position.col,
                image.position.row,
                image.cell_size.cols,
                image.cell_size.rows,
            );
            let over = |lower: &bmux_tui::geometry::Rect| !lower.intersection(area).is_empty();
            if touched.contains(&image.id) || in_order && areas.iter().any(over) {
                areas.push(area);
                // Consumers apply removals before additions. Include the ID
                // even when it survives so a moved/cropped placement replaces
                // its previous projection rather than accumulating duplicates.
                removed.push(image.id);
                added.push(sent(image));
            }
        }

        ImageDelta {
            added,
            removed,
            sequence: self.sequence,
        }
    }

    /// Current sequence number.
    pub fn sequence(&self) -> u64 {
        self.sequence
    }

    /// The live images are about to go. Without any, clients see no change, so the sequence stays:
    /// a new one has every client ask what changed, and wait for the answer before it draws.
    const fn note_live_change(&mut self) {
        if !self.images.is_empty() {
            self.sequence += 1;
        }
    }

    /// Clear the active display while preserving placements entirely in history.
    pub fn clear_display(&mut self) {
        let retained = self
            .history
            .iter()
            .filter(|(_, (image, row))| row.saturating_add(i64::from(image.cell_size.rows)) <= 0)
            .map(|(id, value)| (*id, value.clone()))
            .collect();
        self.note_live_change();
        for image in &self.images {
            self.change_log.push(ChangeLogEntry::Removed {
                sequence: self.sequence,
                image_id: image.id,
            });
        }
        self.images.clear();
        self.history = retained;
        #[cfg(feature = "kitty")]
        self.kitty_placements
            .retain(|_, id| self.history.contains_key(id));
        self.compact_change_log();
        self.settle();
    }

    /// Reset both screen namespaces without allowing hidden images to return.
    pub fn reset(&mut self) {
        self.clear();
        self.normal_screen = None;
    }

    /// Remove all images (e.g., on screen clear).
    pub fn clear(&mut self) {
        self.note_live_change();
        for img in &self.images {
            self.change_log.push(ChangeLogEntry::Removed {
                sequence: self.sequence,
                image_id: img.id,
            });
        }
        self.images.clear();
        self.history.clear();
        self.replaced.clear();
        self.compact_change_log();
        #[cfg(feature = "kitty")]
        {
            self.kitty_transmitted.clear();
            self.kitty_placements.clear();
            self.kitty_pending_chunks.clear();
        }
        self.settle();
    }

    /// Remove an image, and the one it was to replace.
    /// Take an image off the screen that cannot be shown there, but keep it.
    fn leave_out(&mut self, id: u64) {
        self.left_out.insert(id);
        let before = self.images.len();
        self.images.retain(|image| image.id != id);
        if self.images.len() != before {
            self.sequence += 1;
            self.change_log.push(ChangeLogEntry::Removed {
                sequence: self.sequence,
                image_id: id,
            });
            self.compact_change_log();
        }
    }

    fn remove_image(&mut self, id: u64) {
        if let Some(old) = self.replaced.remove(&id) {
            self.remove_image(old);
        }
        let removed_history = self.history.remove(&id).is_some();
        #[cfg(feature = "kitty")]
        self.kitty_placements
            .retain(|_, retained_id| *retained_id != id);
        let before = self.images.len();
        self.images.retain(|image| image.id != id);
        if self.images.len() != before || removed_history {
            self.sequence += 1;
            self.change_log.push(ChangeLogEntry::Removed {
                sequence: self.sequence,
                image_id: id,
            });
            self.compact_change_log();
        }
    }

    /// Most bytes one Kitty image may hold.
    #[cfg(feature = "kitty")]
    const fn kitty_byte_limit(&self) -> usize {
        if self.max_image_bytes > 0 {
            self.max_image_bytes
        } else {
            KITTY_IMAGE_BYTE_LIMIT
        }
    }

    /// A transmission's image data, loaded from its medium and checked against its format, with
    /// its width and height; the Kitty error reply when it cannot be.
    ///
    /// A PNG's size is the one in its header, as in Kitty, Ghostty and `WezTerm`: programs need
    /// not give one, and one that differs is ignored.
    #[cfg(feature = "kitty")]
    fn load_kitty(
        format: crate::model::KittyFormat,
        data: Vec<u8>,
        width: u32,
        height: u32,
        details: &crate::model::KittyTransmitDetails,
        limit: usize,
    ) -> Result<(Vec<u8>, u32, u32), &'static str> {
        use crate::model::KittyFormat;
        // Sizes come from the pane's output: never let their product overflow. One that does is
        // no size.
        let size = |channels| {
            u64::from(width)
                .checked_mul(u64::from(height))
                .and_then(|pixels| pixels.checked_mul(channels))
                .unwrap_or(0)
        };
        let expected = match format {
            KittyFormat::Rgb => Some(size(3)),
            KittyFormat::Rgba => Some(size(4)),
            KittyFormat::Png => None,
        };
        let data = crate::codec::kitty::medium::load(data, details, limit, expected)?;
        match expected {
            Some(expected) => {
                if expected == 0 || data.len() as u64 != expected {
                    return Err(crate::codec::kitty::medium::SIZE_MISMATCH);
                }
                Ok((data, width, height))
            }
            None => {
                if !data.starts_with(b"\x89PNG\r\n\x1a\n") {
                    return Err("EINVAL: not PNG data");
                }
                let options = bmux_raster::png::Options {
                    max_width: u32::MAX,
                    max_height: u32::MAX,
                    budget: limit as u64,
                    text: false,
                    icc_profile: false,
                };
                let (width, height) = bmux_raster::png::Decoder::new(&data, &options)
                    .map(|png| (png.header().width, png.header().height))
                    .map_err(|_| "EBADPNG: PNG data cannot be read")?;
                Ok((data, width, height))
            }
        }
    }

    /// Owe the pane's program Kitty's answer to a command about `image_id`: none for a command
    /// without an image id, or when `quiet` suppresses it (1: successes, 2: everything).
    #[cfg(feature = "kitty")]
    fn kitty_reply(
        &mut self,
        image_id: u32,
        placement_id: u32,
        quiet: u8,
        result: Result<(), &'static str>,
    ) {
        use std::io::Write;
        let suppressed = match result {
            Ok(()) => quiet >= 1,
            Err(_) => quiet >= 2,
        };
        if image_id == 0 || suppressed {
            return;
        }
        let reply = &mut self.kitty_replies;
        let _ = write!(reply, "\x1b_Gi={image_id}");
        if placement_id > 0 {
            let _ = write!(reply, ",p={placement_id}");
        }
        let _ = write!(reply, ";{}\x1b\\", result.err().unwrap_or("OK"));
    }

    /// Show a transmitted Kitty image at a placement; the Kitty error reply when it cannot be.
    #[cfg(feature = "kitty")]
    fn place_kitty(
        &mut self,
        placement: &crate::model::KittyPlacement,
        cell_pixel_width: u16,
        cell_pixel_height: u16,
    ) -> Result<ImageCellSize, &'static str> {
        let Some(transmitted) = self.kitty_transmitted.get(&placement.image_id) else {
            return Err("ENOENT: no such image");
        };
        // A placement with a source rectangle shows only that part of the image; the
        // retained image is that part, so it fills the placement's cells unstretched.
        // Clients leave out one over the limit: say so rather than keep what nobody sees.
        let limit = self.max_image_bytes.max(crate::DECODED_IMAGE_BYTE_LIMIT) as u64;
        let transmitted = kitty_source_pixels(transmitted, placement.source_rect, limit)?;
        let pixel_size = ImagePixelSize {
            width: transmitted.width,
            height: transmitted.height,
        };
        let mut cell_size = pixel_size_to_cells(pixel_size, cell_pixel_width, cell_pixel_height);
        if placement.cell_size.cols > 0 && placement.cell_size.rows == 0 {
            cell_size.rows = u16::try_from(
                (u64::from(placement.cell_size.cols)
                    * u64::from(cell_pixel_width.max(1))
                    * u64::from(pixel_size.height))
                .div_ceil(u64::from(pixel_size.width.max(1)) * u64::from(cell_pixel_height.max(1))),
            )
            .unwrap_or(u16::MAX);
        } else if placement.cell_size.rows > 0 && placement.cell_size.cols == 0 {
            cell_size.cols = u16::try_from(
                (u64::from(placement.cell_size.rows)
                    * u64::from(cell_pixel_height.max(1))
                    * u64::from(pixel_size.width))
                .div_ceil(u64::from(pixel_size.height.max(1)) * u64::from(cell_pixel_width.max(1))),
            )
            .unwrap_or(u16::MAX);
        }
        if placement.cell_size.cols > 0 {
            cell_size.cols = placement.cell_size.cols;
        }
        if placement.cell_size.rows > 0 {
            cell_size.rows = placement.cell_size.rows;
        }
        // Preserve the transmitted format rather than treating raw
        // RGB/RGBA bytes as an encoded PNG during host rendering.
        let format = match transmitted.format {
            crate::model::KittyFormat::Rgb => crate::model::PixelFormat::Rgb8,
            crate::model::KittyFormat::Rgba => crate::model::PixelFormat::Rgba8,
            crate::model::KittyFormat::Png => crate::model::PixelFormat::Png,
        };
        let pixels = crate::model::PixelBuffer {
            data: transmitted.data.clone(),
            width: transmitted.width,
            height: transmitted.height,
            format,
        };
        // The existing attach representation carries Kitty PNG
        // payloads. Normalize here without changing the wire format.
        let raw = if format == crate::model::PixelFormat::Png {
            Some(pixels.data.clone())
        } else if self.deferred {
            // Loading checked that the data has the image's size.
            None
        } else {
            let color = if format == crate::model::PixelFormat::Rgb8 {
                3u8
            } else {
                4u8
            };
            let expected = u64::from(pixels.width)
                .checked_mul(u64::from(pixels.height))
                .and_then(|size| size.checked_mul(u64::from(color)));
            if expected != Some(pixels.data.len() as u64) {
                return Err("EINVAL: image data does not match its size");
            }
            Some(encode_whole(&pixels).map_err(|_| "EINVAL: image cannot be encoded")?)
        };
        let key = (
            placement.image_id,
            KittyPlacementKey::Id(placement.placement_id),
        );
        if placement.placement_id == 0 {
            // It stays beside the ones before it that have no id either, unless they show the
            // image as it was before its data was sent again.
            if self.kitty_sent.remove(&placement.image_id) {
                let earlier = self
                    .kitty_placements
                    .iter()
                    .filter(|((image, key), _)| {
                        *image == placement.image_id && matches!(key, KittyPlacementKey::Earlier(_))
                    })
                    .map(|(_, id)| *id)
                    .collect::<Vec<_>>();
                for id in earlier {
                    self.remove_image(id);
                }
            } else if let Some(earlier) = self.kitty_placements.remove(&key) {
                let kept = (placement.image_id, KittyPlacementKey::Earlier(earlier));
                self.kitty_placements.insert(kept, earlier);
            }
        }
        let retained_id = self.next_id;
        let now = self.create();
        let mut place = StackPlace {
            layer: placement.z_index,
            created: *self.kitty_created.entry(placement.image_id).or_insert(now),
            placed: now,
        };
        if let Some(old_id) = self.kitty_placements.remove(&key) {
            place.placed = self.place_of(old_id).placed;
            // Clients keep the image they have until this one can be sent.
            let kept = if raw.is_some() {
                None
            } else if self.has_bytes(old_id) {
                Some(old_id)
            } else {
                self.replaced.remove(&old_id)
            };
            if kept != Some(old_id) {
                self.remove_image(old_id);
            }
            if let Some(kept) = kept {
                self.replaced.insert(retained_id, kept);
            }
        }
        let kept = self.add_image_at(
            place,
            ImageProtocol::KittyGraphics,
            ImagePayload {
                raw: raw.map(Into::into),
                pixels: Some(pixels),
            },
            placement.position,
            cell_size,
            pixel_size,
        );
        if self.images.iter().any(|image| image.id == retained_id) {
            self.kitty_placements.insert(key, retained_id);
        }
        // The oldest go first, so one that did not stay is over a limit by itself.
        if kept { Ok(cell_size) } else { Err(TOO_LARGE) }
    }

    #[cfg(feature = "kitty")]
    fn has_bytes(&self, id: u64) -> bool {
        self.history
            .get(&id)
            .is_some_and(|(image, _)| image.payload.raw.is_some())
    }

    /// Handle a kitty graphics command. Returns how the cursor moves past an image it showed.
    #[cfg(feature = "kitty")]
    fn handle_kitty_command(
        &mut self,
        cmd: crate::model::KittyCommand,
        cell_pixel_width: u16,
        cell_pixel_height: u16,
    ) -> Option<crate::model::CursorMove> {
        use crate::model::{KittyCommand, KittyDeleteSpecifier, KittyTransmittedImage};

        let mut moved = None;

        match cmd {
            KittyCommand::Transmit {
                image_id,
                format,
                data,
                width,
                height,
                more_chunks,
                details,
            } => {
                // Every path reaches the upload trim below.
                'transmit: {
                    // A chunk without an image id continues the transmission in flight.
                    let image_id = if image_id == 0 {
                        self.kitty_chunking.unwrap_or(0)
                    } else {
                        image_id
                    };
                    let limit = self.kitty_byte_limit();
                    if more_chunks {
                        let acc = self
                            .kitty_pending_chunks
                            .entry(image_id)
                            .or_insert_with(|| KittyChunkAccumulator {
                                data: Vec::new(),
                                format,
                                width,
                                height,
                                announced: announced_bytes(format, width, height, &details, limit),
                                details,
                            });
                        if acc.data.len().saturating_add(data.len()) > limit {
                            let quiet = acc.details.quiet;
                            self.kitty_pending_chunks.remove(&image_id);
                            self.kitty_chunking = None;
                            self.kitty_reply(image_id, 0, quiet, Err(TOO_LARGE));
                        } else {
                            acc.receive(&data);
                            self.kitty_chunking = Some(image_id);
                        }
                        break 'transmit;
                    }
                    self.kitty_chunking = None;
                    let (data, format, width, height, details) =
                        match self.kitty_pending_chunks.remove(&image_id) {
                            Some(mut acc) => {
                                acc.receive(&data);
                                (acc.data, acc.format, acc.width, acc.height, acc.details)
                            }
                            None => (data, format, width, height, details),
                        };
                    let quiet = details.quiet;
                    let display = details.display.clone();
                    let loaded = Self::load_kitty(format, data, width, height, &details, limit);
                    let (data, width, height) = match loaded {
                        Ok(loaded) => loaded,
                        Err(error) => {
                            let placement_id = display.as_ref().map_or(0, |p| p.placement_id);
                            self.kitty_reply(image_id, placement_id, quiet, Err(error));
                            break 'transmit;
                        }
                    };
                    let now = self.create();
                    if image_id == 0 {
                        // Each is an image of its own.
                        self.kitty_created.insert(image_id, now);
                    } else {
                        self.kitty_created.entry(image_id).or_insert(now);
                        self.kitty_sent.insert(image_id);
                    }
                    self.kitty_transmitted.insert(
                        image_id,
                        KittyTransmittedImage {
                            image_id,
                            format,
                            data,
                            width,
                            height,
                        },
                    );
                    self.sequence += 1;
                    // Transmit and display (a=T) places the image at the cursor, answering once.
                    if let Some(mut placement) = display {
                        placement.image_id = image_id;
                        let placed =
                            self.place_kitty(&placement, cell_pixel_width, cell_pixel_height);
                        moved = placed
                            .ok()
                            .filter(|_| !placement.keeps_cursor)
                            .map(|size| cursor_move(size, true));
                        self.kitty_reply(
                            image_id,
                            placement.placement_id,
                            quiet,
                            placed.map(|_| ()),
                        );
                    } else {
                        self.kitty_reply(image_id, 0, quiet, Ok(()));
                    }
                }
            }
            KittyCommand::Place(placement) => {
                let placed = self.place_kitty(&placement, cell_pixel_width, cell_pixel_height);
                moved = placed
                    .ok()
                    .filter(|_| !placement.keeps_cursor)
                    .map(|size| cursor_move(size, true));
                self.kitty_reply(
                    placement.image_id,
                    placement.placement_id,
                    placement.quiet,
                    placed.map(|_| ()),
                );
            }
            KittyCommand::Delete { specifier } => match specifier {
                KittyDeleteSpecifier::All | KittyDeleteSpecifier::AllAndData => {
                    let release = matches!(specifier, KittyDeleteSpecifier::AllAndData);
                    let targets = self
                        .kitty_placements
                        .keys()
                        .map(|(id, _)| *id)
                        .collect::<Vec<_>>();
                    let ids = self.kitty_placements.values().copied().collect::<Vec<_>>();
                    for id in ids {
                        self.remove_image(id);
                    }
                    if release {
                        for id in targets {
                            self.kitty_transmitted.remove(&id);
                            self.kitty_pending_chunks.remove(&id);
                        }
                    }
                }
                KittyDeleteSpecifier::ByImageId(id)
                | KittyDeleteSpecifier::ByImageIdAndData(id) => {
                    if matches!(specifier, KittyDeleteSpecifier::ByImageIdAndData(_)) {
                        self.kitty_transmitted.remove(&id);
                        self.kitty_pending_chunks.remove(&id);
                    }
                    let ids = self
                        .kitty_placements
                        .iter()
                        .filter_map(|(&(image_id, _), &retained_id)| {
                            (image_id == id).then_some(retained_id)
                        })
                        .collect::<Vec<_>>();
                    for retained_id in ids {
                        self.remove_image(retained_id);
                    }
                }
                KittyDeleteSpecifier::ByPlacementId {
                    image_id,
                    placement_id,
                }
                | KittyDeleteSpecifier::ByPlacementIdAndData {
                    image_id,
                    placement_id,
                } => {
                    let release =
                        matches!(specifier, KittyDeleteSpecifier::ByPlacementIdAndData { .. });
                    if let Some(retained_id) = self
                        .kitty_placements
                        .remove(&(image_id, KittyPlacementKey::Id(placement_id)))
                    {
                        self.remove_image(retained_id);
                    }
                    // Placement-specific deletion cannot release content still used
                    // by another placement of the same image.
                    if release && !self.kitty_placements.keys().any(|(id, _)| *id == image_id) {
                        self.kitty_transmitted.remove(&image_id);
                        self.kitty_pending_chunks.remove(&image_id);
                    }
                }
            },
            KittyCommand::Query {
                image_id,
                format,
                data,
                width,
                height,
                details,
            } => {
                // A query answers whether the image could be loaded; nothing is kept.
                if self.shown.as_ref().is_none_or(|shown| (shown.0)()) {
                    let limit = self.kitty_byte_limit();
                    let loaded = Self::load_kitty(format, data, width, height, &details, limit);
                    self.kitty_reply(image_id, 0, details.quiet, loaded.map(|_| ()));
                }
            }
        }
        self.trim_kitty_uploads();
        moved
    }

    /// Hidden uploads and incomplete transfers share a bounded retention budget.
    #[cfg(feature = "kitty")]
    fn trim_kitty_uploads(&mut self) {
        let limit = if self.max_bytes == 0 {
            64 * 1024 * 1024
        } else {
            self.max_bytes
        };
        loop {
            let bytes = self
                .kitty_transmitted
                .values()
                .map(|image| image.data.len())
                .sum::<usize>()
                .saturating_add(
                    self.kitty_pending_chunks
                        .values()
                        .map(|image| image.data.len())
                        .sum::<usize>(),
                );
            if bytes <= limit
                && self.kitty_transmitted.len() + self.kitty_pending_chunks.len()
                    <= self.max_images.max(1)
            {
                break;
            }
            let placed = |id: u32| {
                let mut placements = self.kitty_placements.keys();
                placements.any(|(placed, _)| *placed == id)
            };
            // Transfers begun and left go whatever is placed under their id. The one under way
            // goes last, and stays when it replaces what is placed.
            let (under_way, left): (Vec<_>, Vec<_>) = self
                .kitty_pending_chunks
                .keys()
                .copied()
                .partition(|id| Some(*id) == self.kitty_chunking);
            let uploads = self.kitty_transmitted.keys().copied();
            let victim = uploads
                .filter(|id| !placed(*id))
                .chain(left)
                .min()
                .or_else(|| under_way.into_iter().find(|id| !placed(*id)));
            let Some(id) = victim else {
                break;
            };
            let shown = placed(id);
            self.kitty_pending_chunks.remove(&id);
            if !shown {
                self.kitty_transmitted.remove(&id);
            }
        }
    }
}

/// Decoding and encoding one image waits for: taken from a registry under its lock, run without
/// it, and given back to [`ImageRegistry::finish`].
pub struct ImageWork {
    image: PaneImage,
    row: i64,
    height: u16,
    /// Whether only some of its rows are on screen.
    cut: bool,
    /// Whether to find out if it is opaque.
    judge: bool,
}

/// What an [`ImageWork`] made.
pub struct FinishedImage {
    work: ImageWork,
    /// The whole image's bytes, and the image as shown when only some of its rows are.
    result: std::io::Result<(Option<crate::ImageBytes>, Option<PaneImage>)>,
    /// Whether it is opaque, if that was asked.
    opaque: Option<bool>,
}

impl ImageWork {
    #[must_use]
    pub fn run(mut self) -> FinishedImage {
        let result = self.make();
        let opaque = (self.judge && result.is_ok()).then(|| is_opaque(&self.image));
        FinishedImage {
            work: self,
            result,
            opaque,
        }
    }

    fn make(&mut self) -> std::io::Result<(Option<crate::ImageBytes>, Option<PaneImage>)> {
        let payload = &mut self.image.payload;
        if payload.raw.is_none()
            && let Some(pixels) = &payload.pixels
        {
            payload.raw = Some(encode_whole(pixels)?.into());
        }
        let whole = payload.raw.clone();
        let shown = if self.cut {
            project_image(&self.image, self.row, self.height).transpose()?
        } else {
            None
        };
        Ok((whole, shown))
    }
}

/// The PNG of an image's own pixels.
fn encode_whole(pixels: &crate::model::PixelBuffer) -> std::io::Result<Vec<u8>> {
    let (width, height) = (pixels.width, pixels.height);
    match pixels.format {
        crate::model::PixelFormat::Rgb8 => bmux_raster::encode_png(width, height, 3, &pixels.data),
        crate::model::PixelFormat::Rgba8 => {
            bmux_raster::encode_rgba_png(width, height, &pixels.data)
        }
        crate::model::PixelFormat::Png => return Ok(pixels.data.clone()),
    }
    .map_err(std::io::Error::other)
}

/// Whether every pixel of `image` is opaque. One that cannot be decoded is not.
fn is_opaque(image: &PaneImage) -> bool {
    use crate::model::{PixelBuffer, PixelFormat};
    let judge = |pixels: &PixelBuffer| match pixels.format {
        PixelFormat::Rgb8 => true,
        PixelFormat::Rgba8 => bmux_raster::png::opaque_rgba(&pixels.data),
        PixelFormat::Png => {
            bmux_raster::png::is_opaque_png(&pixels.data, crate::DECODED_IMAGE_BYTE_LIMIT as u64)
        }
    };
    match &image.payload.pixels {
        Some(pixels) => judge(pixels),
        None => crate::compositor::clipping::decoded(image).is_ok_and(|pixels| judge(&pixels)),
    }
}

/// Where an image lies, for whether it covers another.
struct Placed {
    row: i64,
    col: u16,
    cells: ImageCellSize,
    pixels: ImagePixelSize,
    protocol: ImageProtocol,
}

impl Placed {
    const fn new(image: &PaneImage, row: i64) -> Self {
        Self {
            row,
            col: image.position.col,
            cells: image.cell_size,
            pixels: image.pixel_size,
            protocol: image.protocol,
        }
    }

    /// Whether nothing of `lower` shows beside this image, on any terminal. Kitty images fill
    /// their cells. Others may leave a strip of the last ones free, so they only cover their like.
    fn covers(&self, lower: &Self) -> bool {
        #[cfg(feature = "kitty")]
        if self.protocol == ImageProtocol::KittyGraphics {
            let right = |placed: &Self| u32::from(placed.col) + u32::from(placed.cells.cols);
            let bottom = |placed: &Self| placed.row + i64::from(placed.cells.rows);
            return self.row <= lower.row
                && self.col <= lower.col
                && right(self) >= right(lower)
                && bottom(self) >= bottom(lower);
        }
        (self.row, self.col, self.protocol) == (lower.row, lower.col, lower.protocol)
            && self.cells == lower.cells
            && self.pixels == lower.pixels
    }
}

/// The rows of an image inside a viewport.
struct ShownRows {
    top: u16,
    skipped: u16,
    rows: u16,
    clipped: bool,
}

impl ShownRows {
    /// Of `image` with its first row at `top`, in a viewport of `height` rows; none when it is
    /// outside.
    fn of(image: &PaneImage, top: i64, height: u16) -> Option<Self> {
        let bottom = top.saturating_add(i64::from(image.cell_size.rows));
        if top >= i64::from(height) || bottom <= 0 {
            return None;
        }
        let skipped = u16::try_from(top.saturating_neg().max(0)).unwrap_or(u16::MAX);
        let rows = u16::try_from(bottom.min(i64::from(height)) - top.max(0)).unwrap_or(0);
        Some(Self {
            top: u16::try_from(top.max(0)).unwrap_or(u16::MAX),
            skipped,
            rows,
            clipped: skipped > 0 || rows != image.cell_size.rows,
        })
    }
}

/// `image` with its first row at `top` as a viewport of `height` rows shows it, cut to its
/// visible rows; none when it is outside.
fn project_image(image: &PaneImage, top: i64, height: u16) -> Option<std::io::Result<PaneImage>> {
    let shown = ShownRows::of(image, top, height)?;
    let mut projected = PaneImage {
        id: image.id,
        protocol: image.protocol,
        payload: if shown.clipped {
            match crate::compositor::clipping::decoded(image) {
                Ok(pixels) => ImagePayload {
                    raw: None,
                    pixels: Some(pixels),
                },
                Err(error) => return Some(Err(error)),
            }
        } else {
            image.payload.clone()
        },
        position: ImagePosition {
            row: shown.top,
            col: image.position.col,
        },
        cell_size: image.cell_size,
        pixel_size: image.pixel_size,
    };
    if shown.clipped {
        projected.pixel_size = crate::compositor::clipping::crop_to_visible(
            &mut projected.payload,
            bmux_tui::geometry::Rect::new(0, 0, image.cell_size.cols, image.cell_size.rows),
            bmux_tui::geometry::Rect::new(0, shown.skipped, image.cell_size.cols, shown.rows),
        );
    }
    projected.cell_size.rows = shown.rows;
    if projected.payload.raw.is_none() && projected.payload.pixels.is_some() {
        match encode_projected_payload(&projected) {
            Ok(raw) => projected.payload.raw = Some(raw.into()),
            Err(error) => return Some(Err(error)),
        }
    }
    Some(Ok(projected))
}

/// An image as clients are sent it: without the decoded pixels its bytes were made from.
fn sent(image: &PaneImage) -> PaneImage {
    let pixels = match image.payload.raw {
        Some(_) => None,
        None => image.payload.pixels.clone(),
    };
    PaneImage {
        payload: ImagePayload {
            raw: image.payload.raw.clone(),
            pixels,
        },
        ..*image
    }
}

/// Bytes an image's payload holds.
fn payload_bytes(payload: &ImagePayload) -> usize {
    payload
        .raw
        .as_deref()
        .map_or(0, <[u8]>::len)
        .saturating_add(
            payload
                .pixels
                .as_ref()
                .map_or(0, |pixels| pixels.data.len()),
        )
}

/// Preserve the existing protocol payload representation for a cropped view.
/// Cut an image at the right edge of a window of `width` columns.
fn cut_to_width(image: &mut PaneImage, width: u16) -> std::io::Result<()> {
    let columns = image.cell_size.cols.min(width - image.position.col);
    if columns == image.cell_size.cols {
        return Ok(());
    }
    image.payload.pixels = Some(crate::compositor::clipping::decoded(image)?);
    image.payload.raw = None;
    image.pixel_size = crate::compositor::clipping::crop_to_visible(
        &mut image.payload,
        bmux_tui::geometry::Rect::new(0, 0, image.cell_size.cols, image.cell_size.rows),
        bmux_tui::geometry::Rect::new(0, 0, columns, image.cell_size.rows),
    );
    image.cell_size.cols = columns;
    image.payload.raw = Some(encode_projected_payload(image)?.into());
    Ok(())
}

fn encode_projected_payload(image: &PaneImage) -> std::io::Result<Vec<u8>> {
    let pixels = image
        .payload
        .pixels
        .as_ref()
        .ok_or_else(|| std::io::Error::other("projected image has no pixels"))?;
    #[cfg(feature = "sixel")]
    if image.protocol == ImageProtocol::Sixel {
        // With a register for each colour of the image it is cut from, so none changes.
        return crate::codec::sixel::encode_adaptive(
            pixels,
            &crate::config::SixelOptions::default(),
            || false,
        )?
        .ok_or_else(|| std::io::Error::other("could not encode projected Sixel image"));
    }
    let color = match pixels.format {
        crate::model::PixelFormat::Rgb8 => 3u8,
        crate::model::PixelFormat::Rgba8 => 4u8,
        crate::model::PixelFormat::Png => {
            return Err(std::io::Error::other("projection requires decoded pixels"));
        }
    };
    let png = bmux_raster::encode_png(pixels.width, pixels.height, color, &pixels.data)
        .map_err(std::io::Error::other)?;
    match image.protocol {
        ImageProtocol::KittyGraphics => Ok(png),
        #[cfg(feature = "iterm2")]
        ImageProtocol::ITerm2 => Ok(crate::codec::iterm2::encode_body_with_cells(
            &png,
            image.cell_size.cols,
            image.cell_size.rows,
        )),
        _ => Err(std::io::Error::other(
            "projected image protocol is not enabled",
        )),
    }
}

impl Default for ImageRegistry {
    fn default() -> Self {
        Self::new(100, 10 * 1024 * 1024) // 100 images, 10 MiB
    }
}

/// The pixels a Kitty placement shows: the whole transmitted image, or the part its source
/// rectangle (`x`, `y`, `w`, `h`; a zero size reaches the image edge) selects, as RGBA.
///
/// Nothing is allocated for a size the program only claims: what is shown is checked against
/// `limit` first, in bytes as RGBA, and a part of a PNG is decoded without the rest.
///
/// # Errors
///
/// * What is shown is over `limit`, or part of a PNG of more than [`KITTY_CUT_PNG_PIXELS`].
/// * The rectangle starts outside the image or selects no pixels.
/// * The image data does not match its size or cannot be decoded.
#[cfg(feature = "kitty")]
fn kitty_source_pixels(
    transmitted: &crate::model::KittyTransmittedImage,
    crop: Option<crate::model::KittySourceRect>,
    limit: u64,
) -> Result<std::borrow::Cow<'_, crate::model::KittyTransmittedImage>, &'static str> {
    use crate::model::KittyFormat;
    let (width, height) = (transmitted.width, transmitted.height);
    let within = |width: u32, height: u32| {
        let bytes = u64::from(width) * u64::from(height);
        if bytes.saturating_mul(4) > limit {
            return Err(TOO_LARGE);
        }
        Ok(())
    };
    let Some(crop) = crop else {
        within(width, height)?;
        return Ok(std::borrow::Cow::Borrowed(transmitted));
    };
    if crop.x >= width || crop.y >= height {
        return Err("EINVAL: source rectangle outside the image");
    }
    let crop_width = match crop.width {
        0 => width - crop.x,
        w => w.min(width - crop.x),
    };
    let crop_height = match crop.height {
        0 => height - crop.y,
        h => h.min(height - crop.y),
    };
    within(crop_width, crop_height)?;
    if (crop.x, crop.y, crop_width, crop_height) == (0, 0, width, height) {
        return Ok(std::borrow::Cow::Borrowed(transmitted));
    }
    let shown = |format, data| {
        std::borrow::Cow::Owned(crate::model::KittyTransmittedImage {
            image_id: transmitted.image_id,
            format,
            data,
            width: crop_width,
            height: crop_height,
        })
    };
    let channels = match transmitted.format {
        KittyFormat::Rgb => 3_usize,
        KittyFormat::Rgba => 4,
        KittyFormat::Png => {
            if u64::from(width) * u64::from(height) > KITTY_CUT_PNG_PIXELS {
                return Err(TOO_LARGE);
            }
            let region = bmux_raster::png::Region {
                x: crop.x,
                y: crop.y,
                width: crop_width,
                height: crop_height,
            };
            return bmux_raster::decode_png_region(&transmitted.data, region, limit)
                .map(|rgba| shown(KittyFormat::Rgba, rgba))
                .map_err(|_| "EINVAL: image cannot be decoded");
        }
    };
    const MISMATCH: &str = crate::codec::kitty::medium::SIZE_MISMATCH;
    let source = &transmitted.data;
    let stride = (width as usize).checked_mul(channels).ok_or(MISMATCH)?;
    if stride.checked_mul(height as usize) != Some(source.len()) {
        return Err(MISMATCH);
    }
    // Within the image now: the crop is inside it, so its rows are too.
    let row_bytes = crop_width as usize * channels;
    let mut data = Vec::with_capacity(row_bytes * crop_height as usize);
    for row in crop.y..crop.y + crop_height {
        let start = row as usize * stride + crop.x as usize * channels;
        data.extend_from_slice(source.get(start..start + row_bytes).ok_or(MISMATCH)?);
    }
    Ok(shown(transmitted.format, data))
}

/// From an image's top left cell to its last row, past its last column.
#[allow(dead_code)] // Called from feature-gated image processing paths
const fn cursor_move(size: ImageCellSize, wraps: bool) -> crate::model::CursorMove {
    crate::model::CursorMove {
        down: size.rows.saturating_sub(1),
        right: size.cols,
        wraps,
    }
}

/// Convert pixel dimensions to cell dimensions.
#[allow(dead_code)] // Called from feature-gated image processing paths
fn pixel_size_to_cells(
    pixel_size: ImagePixelSize,
    cell_pixel_width: u16,
    cell_pixel_height: u16,
) -> ImageCellSize {
    if cell_pixel_width == 0 || cell_pixel_height == 0 {
        return ImageCellSize { rows: 1, cols: 1 };
    }
    ImageCellSize {
        rows: u16::try_from(pixel_size.height.div_ceil(cell_pixel_height.into()))
            .unwrap_or(u16::MAX),
        cols: u16::try_from(pixel_size.width.div_ceil(cell_pixel_width.into())).unwrap_or(u16::MAX),
    }
}

#[cfg(all(test, feature = "kitty"))]
mod covered_tests;
#[cfg(all(test, feature = "kitty"))]
mod deferred_tests;
#[cfg(all(test, feature = "kitty"))]
mod order_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_row_slices_crop_pixels_without_mutating_retained_source() {
        let mut registry = ImageRegistry::default();
        registry.add_image(
            ImageProtocol::KittyGraphics,
            ImagePayload {
                pixels: Some(crate::model::PixelBuffer {
                    width: 1,
                    height: 4,
                    format: crate::model::PixelFormat::Rgba8,
                    data: vec![
                        255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
                    ],
                }),
                ..ImagePayload::default()
            },
            ImagePosition { row: 1, col: 0 },
            ImageCellSize { rows: 4, cols: 1 },
            ImagePixelSize {
                width: 1,
                height: 4,
            },
        );
        let source = registry.images().to_vec();
        for (start, expected) in [
            (2, vec![0, 255, 0, 255, 0, 0, 255, 255]),
            (1, vec![255, 0, 0, 255, 0, 255, 0, 255]),
        ] {
            let projected = ImageRegistry::project_row_slice(&source, start, 2);
            assert_eq!(projected[0].position.row, 0);
            assert_eq!(projected[0].cell_size.rows, 2);
            assert_eq!(projected[0].payload.pixels.as_ref().unwrap().data, expected);
        }
        assert!(ImageRegistry::project_row_slice(&source, 5, 2).is_empty());
        assert_eq!(source[0].payload.pixels.as_ref().unwrap().height, 4);
    }

    #[test]
    fn alternate_resize_updates_empty_hidden_screen_geometry() {
        for (initial, resized) in [(3, 6), (6, 3)] {
            let mut registry = ImageRegistry::default().with_viewport_height(initial);
            registry.set_alternate_screen(true);
            assert!(registry.resize_alternate_viewport(resized).is_empty());
            registry.set_alternate_screen(false);
            assert_eq!(registry.viewport_height, resized);
            registry.add_image(
                ImageProtocol::Sixel,
                ImagePayload::default(),
                ImagePosition { row: 4, col: 0 },
                ImageCellSize { rows: 1, cols: 1 },
                ImagePixelSize {
                    width: 8,
                    height: 16,
                },
            );
            assert_eq!(registry.images().len(), usize::from(resized > 4));
        }
    }

    #[test]
    fn mapped_projection_skips_invisible_payload_before_cropping() {
        let mut registry = ImageRegistry::default();
        registry.add_image(
            ImageProtocol::Sixel,
            ImagePayload::default(),
            ImagePosition { row: 0, col: 10 },
            ImageCellSize { rows: 2, cols: 2 },
            ImagePixelSize {
                width: 16,
                height: 32,
            },
        );
        let snapshot = registry.capture_history(&mut 100_000).unwrap();
        let projected = snapshot
            .project_mapped(5, 1, &mut 100_000, |row, col| Ok((row, col)))
            .unwrap();
        assert!(projected.is_empty());
        // The same payload is left out if it is visible and needs cropping.
        let projected = snapshot
            .project_mapped(20, 1, &mut 100_000, |row, col| Ok((row, col)))
            .unwrap();
        assert!(projected.is_empty());
    }

    /// Placed whole and cut where it is shown, an image is what it is when cut where it is kept.
    #[cfg(feature = "kitty")]
    #[test]
    fn images_placed_whole_and_cut_later_are_those_projected() {
        let pixels: Vec<u8> = (0..32_u32 * 64 * 4).map(|n| (n % 251) as u8).collect();
        let png = bmux_raster::encode_png(32, 64, 4, &pixels).unwrap();
        let mut registry = ImageRegistry::default();
        registry.add_image(
            ImageProtocol::KittyGraphics,
            ImagePayload {
                raw: Some(png.into()),
                pixels: None,
            },
            ImagePosition { row: 0, col: 2 },
            ImageCellSize { rows: 4, cols: 4 },
            ImagePixelSize {
                width: 32,
                height: 64,
            },
        );
        let snapshot = registry.capture_history(&mut 1_000_000).unwrap();
        for (width, height) in [(80, 24), (80, 3), (4, 24), (4, 2)] {
            for top in -1..=5 {
                let map = |row: i64, col| Ok((row - top, col));
                let expected = snapshot
                    .project_mapped(width, height, &mut 1_000_000, map)
                    .unwrap();
                let placed = snapshot.placed_in_window(width, height, map).unwrap();
                if let [(image, hidden)] = placed.as_slice() {
                    assert_eq!(i64::from(*hidden), top.max(0));
                    assert_eq!(image.cell_size.rows, 4, "the image is whole");
                }
                let cut = ImageRegistry::cut_to_window(placed, width, height);
                assert_eq!(cut.len(), expected.len());
                for (cut, expected) in cut.iter().zip(&expected) {
                    assert_eq!(cut.position, expected.position);
                    assert_eq!(cut.cell_size, expected.cell_size);
                    assert_eq!(cut.pixel_size, expected.pixel_size);
                    assert_eq!(cut.payload.raw.as_deref(), expected.payload.raw.as_deref());
                }
            }
        }
    }

    #[test]
    fn empty_viewport_does_not_decode_a_straddling_image() {
        let mut registry = ImageRegistry::default();
        registry.add_image(
            ImageProtocol::Sixel,
            ImagePayload::default(),
            ImagePosition { row: 0, col: 0 },
            ImageCellSize { rows: 2, cols: 1 },
            ImagePixelSize {
                width: 8,
                height: 32,
            },
        );
        // Retain an undecodable placement crossing the top edge. Any nonempty
        // viewport would need to crop it and must report its invalid payload.
        registry.history.values_mut().next().unwrap().1 = -1;
        assert!(registry.project_viewport(0, 0).unwrap().is_empty());
        assert!(registry.project_viewport(0, 1).is_err());
    }

    #[test]
    fn empty_mapped_viewport_neither_allocates_nor_maps_anchors() {
        let mut registry = ImageRegistry::default();
        registry.add_image(
            ImageProtocol::Sixel,
            ImagePayload::default(),
            ImagePosition { row: 0, col: 0 },
            ImageCellSize { rows: 1, cols: 1 },
            ImagePixelSize {
                width: 8,
                height: 16,
            },
        );
        let snapshot = registry.capture_history(&mut 100_000).unwrap();
        for (width, height) in [(0, 1), (1, 0), (0, 0)] {
            let mut budget = 0;
            let images = snapshot
                .project_mapped(width, height, &mut budget, |_, _| {
                    panic!("empty window must not map anchors")
                })
                .unwrap();
            assert!(images.is_empty());
            assert_eq!(budget, 0);
        }
    }

    /// Raw pixels sent in chunks get their room at the first one; what a size only claims stays
    /// within the registry's limits.
    #[cfg(feature = "kitty")]
    #[test]
    fn chunked_pixels_are_collected_in_a_buffer_of_their_size() {
        use crate::model::{KittyCommand, KittyFormat, KittyTransmitDetails};
        let chunk = |registry: &mut ImageRegistry, image_id, side, format, compressed| {
            registry.handle_kitty_command(
                KittyCommand::Transmit {
                    image_id,
                    format,
                    data: vec![7; 16],
                    width: side,
                    height: side,
                    more_chunks: true,
                    details: KittyTransmitDetails {
                        compressed,
                        ..KittyTransmitDetails::default()
                    },
                },
                8,
                16,
            );
        };
        let mut registry = ImageRegistry::new(100, 10_000);
        let room =
            |registry: &ImageRegistry, id| registry.kitty_pending_chunks[&id].data.capacity();
        chunk(&mut registry, 1, 20, KittyFormat::Rgba, false);
        // Announced alone, it gets no room; once an eighth has arrived, all of it at once.
        assert!(room(&registry, 1) < 200);
        for _ in 1..13 {
            chunk(&mut registry, 1, 20, KittyFormat::Rgba, false);
        }
        assert_eq!(room(&registry, 1), 1_600);
        assert_eq!(registry.kitty_pending_chunks[&1].data, [7; 13 * 16]);
        // Compressed or encoded bytes and sizes over the limit say nothing about what will come.
        let mut other = ImageRegistry::new(100, 10_000);
        chunk(&mut other, 1, 20, KittyFormat::Rgba, true);
        chunk(&mut other, 2, 20, KittyFormat::Png, false);
        chunk(&mut other, 3, u32::MAX, KittyFormat::Rgba, false);
        for id in 1..=3 {
            assert_eq!(other.kitty_pending_chunks[&id].announced, 0, "image {id}");
        }
        // Transfers begun and never finished hold no more together than finished ones.
        for id in 2..50 {
            chunk(&mut registry, id, 20, KittyFormat::Rgba, false);
        }
        let held = |registry: &ImageRegistry| {
            let pending = registry.kitty_pending_chunks.values();
            pending.map(|chunks| chunks.data.capacity()).sum::<usize>()
        };
        assert!(held(&registry) <= 10_000, "{}", held(&registry));
        assert!(registry.kitty_pending_chunks.contains_key(&49));
    }

    #[test]
    fn pixel_size_to_cells_rounds_up() {
        let size = pixel_size_to_cells(
            ImagePixelSize {
                width: 100,
                height: 50,
            },
            8,
            16,
        );
        // 100/8 = 12.5 -> 13 cols, 50/16 = 3.125 -> 4 rows
        assert_eq!(size.cols, 13);
        assert_eq!(size.rows, 4);
    }

    #[cfg(feature = "kitty")]
    #[test]
    fn kitty_single_axis_placement_derives_other_axis_from_aspect() {
        use crate::codec::kitty::parse_command;
        let mut registry = ImageRegistry::default();
        registry.handle_kitty_command(
            crate::model::KittyCommand::Transmit {
                image_id: 42,
                format: crate::model::KittyFormat::Rgba,
                data: vec![255; 100 * 50 * 4],
                width: 100,
                height: 50,
                more_chunks: false,
                details: crate::model::KittyTransmitDetails::default(),
            },
            8,
            16,
        );
        for (body, cols, rows) in [
            ("Ga=p,i=42,p=1,c=20", 20, 5),
            ("Ga=p,i=42,p=2,r=10", 40, 10),
        ] {
            let command = parse_command(body.as_bytes(), ImagePosition { row: 0, col: 0 }).unwrap();
            registry.handle_kitty_command(command, 8, 16);
            let image = registry.images().last().unwrap();
            assert_eq!(image.cell_size, ImageCellSize { cols, rows });
        }
    }

    /// A program's RGBA pixels cross connections as PNG, without an alpha channel that says nothing.
    #[cfg(feature = "kitty")]
    #[test]
    fn kitty_opaque_pixels_are_sent_as_rgb_and_look_the_same() {
        use crate::codec::kitty::parse_command;
        for alpha in [255, 128] {
            let pixels = [200, 100, 50, alpha].repeat(40 * 32);
            let text = crate::codec::base64::base64_encode(&pixels);
            let body = format!("Ga=T,f=32,i=3,s=40,v=32;{text}");
            let at = ImagePosition { row: 0, col: 0 };
            let mut registry = ImageRegistry::default();
            registry.handle_kitty_command(parse_command(body.as_bytes(), at).unwrap(), 8, 16);
            let png = registry.images()[0].payload.raw.clone().unwrap();
            let options = bmux_raster::png::Options {
                max_width: 40,
                max_height: 32,
                budget: 1 << 20,
                text: false,
                icc_profile: false,
            };
            let header = *bmux_raster::png::Decoder::new(&png, &options)
                .unwrap()
                .header();
            let opaque = alpha == 255;
            assert_eq!(header.color == bmux_raster::png::ColorType::Rgb, opaque);
            assert_eq!(
                bmux_raster::decode(&png, 40, 32, 1 << 20).unwrap().rgba,
                pixels
            );
        }
    }

    /// A PNG has the size in its header, whether or not the program gives one, sent whole or in
    /// parts; what is not a readable PNG is refused.
    #[cfg(feature = "kitty")]
    #[test]
    fn kitty_png_sizes_come_from_the_png() {
        use crate::codec::kitty::parse_command;
        let png = bmux_raster::encode_png(40, 32, 4, &[9; 40 * 32 * 4]).unwrap();
        let text = crate::codec::base64::base64_encode(&png);
        let half = text.len() / 8 * 4;
        let send = |registry: &mut ImageRegistry, body: &str| {
            let at = ImagePosition { row: 0, col: 0 };
            registry.handle_kitty_command(parse_command(body.as_bytes(), at).unwrap(), 8, 16);
        };
        for size in ["", ",s=40,v=32", ",s=7,v=900"] {
            for parts in [
                vec![format!("Ga=T,f=100,i=3{size};{text}")],
                vec![
                    format!("Ga=T,f=100,i=3{size},m=1;{}", &text[..half]),
                    format!("Gm=0;{}", &text[half..]),
                ],
                vec![
                    format!("Ga=t,f=100,i=3{size};{text}"),
                    "Ga=p,i=3".to_owned(),
                ],
            ] {
                let mut registry = ImageRegistry::default();
                for part in &parts {
                    send(&mut registry, part);
                }
                let [image] = registry.images() else {
                    panic!("{parts:?} shows {} images", registry.images().len());
                };
                assert_eq!(
                    (image.pixel_size.width, image.pixel_size.height),
                    (40, 32),
                    "{parts:?}"
                );
                assert_eq!(image.cell_size, ImageCellSize { cols: 5, rows: 2 });
                let pixels = image.payload.pixels.as_ref().unwrap();
                assert_eq!((pixels.width, pixels.height), (40, 32));
            }
        }
        let mut registry = ImageRegistry::default();
        let cut = crate::codec::base64::base64_encode(&png[..20]);
        send(&mut registry, &format!("Ga=T,f=100,i=3,s=40,v=32;{cut}"));
        assert!(registry.images().is_empty());
        assert_eq!(
            registry.take_replies(),
            b"\x1b_Gi=3;EBADPNG: PNG data cannot be read\x1b\\"
        );
    }

    /// A placement with a source rectangle shows that part of the image in its cells: the
    /// retained image is the cropped part (RGBA or PNG transmissions alike), so the host does
    /// not squeeze the whole image into the cropped placement's cells.
    #[cfg(feature = "kitty")]
    #[test]
    fn kitty_source_rectangles_retain_only_the_selected_pixels() {
        use crate::codec::kitty::parse_command;
        // Rows of 4x4 pixels: row y has red = y * 10.
        let mut rgba = Vec::new();
        for y in 0..4_u8 {
            for x in 0..4_u8 {
                rgba.extend_from_slice(&[y * 10, x * 10, 0, 255]);
            }
        }
        let png = bmux_raster::encode_png(4, 4, 4, &rgba).unwrap();
        for (format, data) in [
            (crate::model::KittyFormat::Rgba, rgba.clone()),
            (crate::model::KittyFormat::Png, png),
        ] {
            let mut registry = ImageRegistry::default();
            registry.handle_kitty_command(
                crate::model::KittyCommand::Transmit {
                    image_id: 7,
                    format,
                    data,
                    width: 4,
                    height: 4,
                    more_chunks: false,
                    details: crate::model::KittyTransmitDetails::default(),
                },
                8,
                16,
            );
            let body = "Ga=p,i=7,p=1,c=2,r=1,x=1,y=2,w=2,h=2";
            let command = parse_command(body.as_bytes(), ImagePosition { row: 0, col: 0 }).unwrap();
            registry.handle_kitty_command(command, 8, 16);
            let image = registry.images().last().unwrap();
            assert_eq!(image.cell_size, ImageCellSize { cols: 2, rows: 1 });
            assert_eq!(
                (image.pixel_size.width, image.pixel_size.height),
                (2, 2),
                "{format:?}"
            );
            let pixels = image.payload.pixels.as_ref().unwrap();
            assert_eq!((pixels.width, pixels.height), (2, 2));
            assert_eq!(pixels.format, crate::model::PixelFormat::Rgba8);
            let first: Vec<_> = pixels.data.chunks(4).map(|p| (p[0], p[1])).collect();
            assert_eq!(
                first,
                vec![(20, 10), (20, 20), (30, 10), (30, 20)],
                "{format:?}"
            );
            // A zero size reaches the image edge; a whole-image rectangle keeps the payload.
            let command =
                parse_command(b"Ga=p,i=7,p=2,x=0,y=3", ImagePosition { row: 0, col: 0 }).unwrap();
            registry.handle_kitty_command(command, 8, 16);
            let image = registry.images().last().unwrap();
            assert_eq!((image.pixel_size.width, image.pixel_size.height), (4, 1));
            let outside =
                parse_command(b"Ga=p,i=7,p=3,x=4", ImagePosition { row: 0, col: 0 }).unwrap();
            let before = registry.images().len();
            registry.handle_kitty_command(outside, 8, 16);
            assert_eq!(
                registry.images().len(),
                before,
                "an empty rectangle shows nothing"
            );
        }
    }

    /// Place an image of `bytes` raw bytes at `row`, as an event would.
    fn place(registry: &mut ImageRegistry, row: u16, bytes: usize) {
        registry.add_image(
            ImageProtocol::Sixel,
            ImagePayload {
                raw: Some(vec![0; bytes].into()),
                pixels: None,
            },
            ImagePosition { row, col: 0 },
            ImageCellSize { rows: 1, cols: 1 },
            ImagePixelSize {
                width: 10,
                height: 10,
            },
        );
        registry.settle();
    }

    fn limits(max_image_bytes: usize, max_pane_bytes: usize, budget: &ImageBudget) -> ImageLimits {
        ImageLimits {
            max_images: 100,
            max_image_bytes,
            max_pane_bytes,
            budget: Some(budget.clone()),
        }
    }

    /// The per-image limit drops one image too large; the per-pane limit evicts a pane's oldest
    /// images; neither is the other.
    #[test]
    fn per_image_and_per_pane_limits_are_separate() {
        let budget = ImageBudget::new(0);
        let mut registry = ImageRegistry::with_limits(limits(1_000, 2_500, &budget));
        place(&mut registry, 0, 1_001);
        assert!(
            registry.images().is_empty(),
            "an image over the per-image limit is dropped"
        );
        for row in 1..=3 {
            place(&mut registry, row, 1_000);
        }
        let rows: Vec<_> = registry
            .images()
            .iter()
            .map(|image| image.position.row)
            .collect();
        assert_eq!(
            rows,
            vec![2, 3],
            "the oldest goes when the pane's images exceed its limit"
        );
        assert_eq!(budget.used(), registry.held_bytes());
    }

    /// Registries sharing a budget hold at most its bytes together: a pane over the shared
    /// budget gives up its own oldest images, and a dropped registry returns its charge.
    /// Raw pixels are kept beside the PNG made of them; only the larger counts as the image.
    #[cfg(feature = "kitty")]
    #[test]
    fn an_image_is_not_measured_with_both_its_forms_added_up() {
        let mut registry = ImageRegistry::with_limits(ImageLimits {
            max_images: 10,
            max_image_bytes: 1000,
            max_pane_bytes: 0,
            budget: None,
        });
        let payload = |raw: usize, pixels: usize| ImagePayload {
            raw: Some(vec![0; raw].into()),
            pixels: Some(crate::model::PixelBuffer {
                width: 1,
                height: 1,
                format: crate::model::PixelFormat::Rgba8,
                data: vec![0; pixels],
            }),
        };
        let mut add = |payload| {
            registry.add_image(
                ImageProtocol::KittyGraphics,
                payload,
                ImagePosition { row: 0, col: 0 },
                ImageCellSize { rows: 1, cols: 1 },
                ImagePixelSize {
                    width: 1,
                    height: 1,
                },
            );
            registry.images().len()
        };
        assert_eq!(add(payload(600, 1000)), 1);
        assert_eq!(add(payload(1001, 10)), 1);
        assert_eq!(add(payload(10, 1001)), 1);
        // Clients are sent the bytes, not the pixels.
        let delta = registry.delta_since(0);
        assert_eq!(delta.added[0].payload.pixels, None);
        assert_eq!(
            delta.added[0].payload.raw.as_deref().map(<[u8]>::len),
            Some(600)
        );
    }

    #[test]
    fn a_shared_budget_bounds_every_registry_together() {
        // Each live image is held twice (history and projection): 2_000 bytes per image.
        let budget = ImageBudget::new(5_000);
        let mut first = ImageRegistry::with_limits(limits(0, 0, &budget));
        let mut second = ImageRegistry::with_limits(limits(0, 0, &budget));
        place(&mut first, 0, 1_000);
        place(&mut first, 1, 1_000);
        assert_eq!(budget.used(), 4_000);
        place(&mut second, 0, 1_000);
        assert!(budget.used() <= budget.limit(), "used {}", budget.used());
        assert_eq!(
            second.images().len(),
            0,
            "no room beside the first pane's images"
        );
        place(&mut first, 2, 1_000);
        assert_eq!(
            first.images().len(),
            2,
            "the first pane gives up its own oldest"
        );
        assert!(budget.used() <= budget.limit());
        drop(first);
        assert_eq!(budget.used(), second.held_bytes());
        place(&mut second, 1, 1_000);
        assert_eq!(
            second.images().len(),
            1,
            "room returned with the dropped registry"
        );
        // A copy (a capture) is not charged, and dropping it returns nothing.
        let copy = second.clone();
        drop(copy);
        assert_eq!(budget.used(), second.held_bytes());
        second.clear();
        assert_eq!(budget.used(), 0);
    }

    /// Images cut by the viewport are decoded, cropped and encoded again on a scroll. What the
    /// registries then keep is what the shared budget was charged, and no buffer keeps much
    /// more memory than the bytes it was charged for.
    #[cfg(all(feature = "kitty", feature = "sixel"))]
    #[test]
    fn clipped_images_are_charged_for_what_they_keep() {
        // Noise: neither encoder can make it small.
        let mut state = 1_u32;
        let pixels = crate::model::PixelBuffer {
            width: 160,
            height: 160,
            format: crate::model::PixelFormat::Rgba8,
            data: (0..160 * 160 * 4)
                .map(|at| {
                    state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    if at % 4 == 3 {
                        255
                    } else {
                        (state >> 24) as u8
                    }
                })
                .collect(),
        };
        let budget = ImageBudget::new(0);
        let mut panes = [ImageProtocol::KittyGraphics, ImageProtocol::Sixel].map(|protocol| {
            let mut registry = ImageRegistry::with_limits(limits(0, 0, &budget));
            registry.add_image(
                protocol,
                ImagePayload {
                    raw: None,
                    pixels: Some(pixels.clone()),
                },
                ImagePosition { row: 2, col: 0 },
                ImageCellSize { rows: 10, cols: 20 },
                ImagePixelSize {
                    width: 160,
                    height: 160,
                },
            );
            registry.settle();
            registry
        });
        for rows in [1, 1, 1, 4, 3, 2] {
            for registry in &mut panes {
                registry.scroll_up(rows).unwrap();
            }
            let payloads = || {
                panes.iter().flat_map(|registry| {
                    let history = registry.history.values().map(|(image, _)| &image.payload);
                    history.chain(registry.images.iter().map(|image| &image.payload))
                })
            };
            assert_eq!(budget.used(), payloads().map(payload_bytes).sum::<usize>());
            let kept: usize = payloads()
                .map(|payload| {
                    payload.raw.as_ref().map_or(0, crate::ImageBytes::capacity)
                        + payload
                            .pixels
                            .as_ref()
                            .map_or(0, |pixels| pixels.data.capacity())
                })
                .sum();
            assert!(
                kept <= budget.used() + budget.used() / 16,
                "{kept} for {}",
                budget.used()
            );
        }
        // Scrolled out of view, only the history's originals are left.
        assert_eq!(budget.used(), 2 * pixels.data.len());
        drop(panes);
        assert_eq!(budget.used(), 0);
    }

    /// The change log keeps ids, not copies of payloads.
    #[test]
    fn the_change_log_keeps_no_payload_copies() {
        let mut registry = ImageRegistry::new(100, 0);
        for row in 0..20 {
            place(&mut registry, row, 10_000);
        }
        let delta = registry.delta_since(1);
        assert_eq!(delta.added.len(), 19);
        assert!(
            delta
                .added
                .iter()
                .all(|image| image.payload.raw.as_ref().unwrap().len() == 10_000)
        );
    }

    #[test]
    fn registry_enforces_max_images() {
        let mut reg = ImageRegistry::new(2, 0);
        for i in 0..5 {
            reg.add_image(
                ImageProtocol::Sixel,
                ImagePayload::default(),
                ImagePosition { row: i, col: 0 },
                ImageCellSize { rows: 1, cols: 1 },
                ImagePixelSize {
                    width: 10,
                    height: 10,
                },
            );
        }
        assert_eq!(reg.images().len(), 2);
        // Oldest images were evicted; newest two remain.
        assert_eq!(reg.images()[0].position.row, 3);
        assert_eq!(reg.images()[1].position.row, 4);
    }

    /// Placed images of one pixel, and a transfer of `side` by `side` pixels begun for each with
    /// `sent` bytes.
    #[cfg(feature = "kitty")]
    fn begin_replacing(registry: &mut ImageRegistry, ids: u32, side: u32, sent: usize) {
        let kitty = |registry: &mut ImageRegistry, body: String| {
            let at = ImagePosition { row: 0, col: 0 };
            let command = crate::codec::kitty::parse_command(body.as_bytes(), at).unwrap();
            registry.handle_event(
                ImageEvent::KittyCommand {
                    command,
                    filtered_byte_offset: 0,
                },
                8,
                16,
            );
        };
        for id in 1..=ids {
            kitty(registry, format!("Ga=T,i={id},f=32,s=1,v=1;AQIDBA=="));
        }
        let text = crate::codec::base64::base64_encode(&vec![7; sent]);
        for id in 1..=ids {
            kitty(
                registry,
                format!("Ga=T,i={id},f=32,s={side},v={side},m=1;{text}"),
            );
        }
    }

    #[cfg(feature = "kitty")]
    #[test]
    fn transfers_only_begun_take_no_room_from_other_panes() {
        let budget = ImageBudget::new(200_000);
        let mut other = ImageRegistry::with_limits(limits(0, 0, &budget));
        // Charged twice: in history and on screen.
        place(&mut other, 0, 40_000);
        let mut registry = ImageRegistry::with_limits(limits(0, 0, &budget));
        // 40,000 bytes announced each, 30 sent.
        begin_replacing(&mut registry, 20, 100, 30);
        assert!(budget.used() < 90_000, "{} bytes charged", budget.used());
        place(&mut other, 1, 40_000);
        assert_eq!(other.images().len(), 2);
        assert_eq!(registry.images().len(), 20);
    }

    #[cfg(feature = "kitty")]
    #[test]
    fn transfers_begun_for_placed_images_are_bounded_too() {
        let mut registry = ImageRegistry::new(100, 10_000);
        begin_replacing(&mut registry, 30, 20, 1_000);
        let pending = &registry.kitty_pending_chunks;
        let held = pending
            .values()
            .map(|chunks| chunks.data.len())
            .sum::<usize>();
        assert!(held <= 10_000, "{held} bytes");
        assert!(pending.contains_key(&30), "the one under way goes on");
        assert_eq!(registry.images().len(), 30);
        assert_eq!(registry.kitty_transmitted.len(), 30, "what is shown stays");
    }

    #[cfg(feature = "kitty")]
    #[test]
    fn deleting_image_discards_pending_transmission() {
        use crate::model::{KittyCommand, KittyDeleteSpecifier, KittyFormat};

        let mut reg = ImageRegistry::default();
        reg.handle_kitty_command(
            KittyCommand::Transmit {
                image_id: 42,
                format: KittyFormat::Rgba,
                data: vec![1, 2],
                width: 1,
                height: 1,
                more_chunks: true,
                details: crate::model::KittyTransmitDetails::default(),
            },
            8,
            16,
        );
        reg.handle_kitty_command(
            KittyCommand::Delete {
                specifier: KittyDeleteSpecifier::ByImageIdAndData(42),
            },
            8,
            16,
        );
        assert!(!reg.kitty_pending_chunks.contains_key(&42));
        reg.handle_kitty_command(
            KittyCommand::Transmit {
                image_id: 42,
                format: KittyFormat::Rgba,
                data: vec![3, 4, 5, 6],
                width: 1,
                height: 1,
                more_chunks: false,
                details: crate::model::KittyTransmitDetails::default(),
            },
            8,
            16,
        );
        assert_eq!(reg.kitty_transmitted[&42].data, vec![3, 4, 5, 6]);
    }

    #[cfg(feature = "kitty")]
    #[test]
    fn hidden_kitty_upload_bytes_and_partial_transfers_are_bounded() {
        use crate::codec::kitty::parse_command;
        let mut reg = ImageRegistry::new(100, 8);
        for id in 1..=20 {
            let body = format!("Ga=t,i={id},f=32,s=1,v=1,m=0;AQIDBA==");
            reg.handle_kitty_command(
                parse_command(body.as_bytes(), ImagePosition { row: 0, col: 0 }).unwrap(),
                8,
                16,
            );
            assert!(
                reg.kitty_transmitted
                    .values()
                    .map(|image| image.data.len())
                    .sum::<usize>()
                    <= 8
            );
        }
        for id in 21..=40 {
            let body = format!("Ga=t,i={id},f=32,s=1,v=1,m=1;AQI=");
            reg.handle_kitty_command(
                parse_command(body.as_bytes(), ImagePosition { row: 0, col: 0 }).unwrap(),
                8,
                16,
            );
            let bytes = reg
                .kitty_transmitted
                .values()
                .map(|image| image.data.len())
                .sum::<usize>()
                + reg
                    .kitty_pending_chunks
                    .values()
                    .map(|image| image.data.len())
                    .sum::<usize>();
            assert!(bytes <= 8);
        }
    }

    #[test]
    fn failed_scroll_restores_saturated_history_positions() {
        let mut reg = ImageRegistry::new(10, 0);
        for row in [0, 1] {
            reg.add_image(
                ImageProtocol::Sixel,
                ImagePayload::default(),
                ImagePosition { row, col: 0 },
                ImageCellSize { rows: 3, cols: 1 },
                ImagePixelSize {
                    width: 8,
                    height: 48,
                },
            );
        }
        reg.history.values_mut().next().unwrap().1 = i64::MIN;
        let rows = reg
            .history
            .values()
            .map(|(_, row)| *row)
            .collect::<Vec<_>>();
        let images = reg.images().to_vec();
        let revision = reg.sequence();

        // The second image needs cropping, but has no decodable payload.
        assert!(reg.scroll_up(2).is_err());
        assert_eq!(
            reg.history
                .values()
                .map(|(_, row)| *row)
                .collect::<Vec<_>>(),
            rows
        );
        assert_eq!(reg.images(), images);
        assert_eq!(reg.sequence(), revision);
    }

    /// A registry of 24 rows that was sent a Sixel image with this body.
    #[cfg(feature = "sixel")]
    fn with_sixel(body: &str) -> ImageRegistry {
        let mut registry = ImageRegistry::default().with_viewport_height(24);
        registry.handle_event(
            ImageEvent::SixelImage {
                pixel_size: crate::codec::sixel::estimate_pixel_size(body.as_bytes()),
                data: body.as_bytes().to_vec(),
                position: ImagePosition { row: 0, col: 0 },
                filtered_byte_offset: 0,
            },
            8,
            16,
        );
        registry
    }

    #[cfg(feature = "sixel")]
    #[test]
    fn scrolling_part_of_a_sixel_with_huge_repeats_off_the_screen_shows_the_rest() {
        let mut registry = with_sixel(&format!("\"1;1;8;64{}", "!4294967295~-".repeat(11)));

        registry.scroll_up(1).unwrap();

        let [image] = registry.images() else {
            panic!("the image is still partly visible");
        };
        assert_eq!((image.pixel_size.width, image.pixel_size.height), (8, 48));
    }

    #[cfg(feature = "sixel")]
    #[test]
    fn a_sixel_too_large_to_decode_does_not_stop_scrolling() {
        for body in ["\"1;1;65535;65535~", "!4294967295~-~-~-~", ""] {
            let mut registry = with_sixel(body);
            assert!(registry.images().is_empty());
            registry.scroll_up(1).unwrap();
        }
    }

    #[test]
    fn scroll_up_shifts_and_evicts() {
        let mut reg = ImageRegistry::new(10, 0);
        reg.add_image(
            ImageProtocol::Sixel,
            ImagePayload::default(),
            ImagePosition { row: 0, col: 0 },
            ImageCellSize { rows: 2, cols: 5 },
            ImagePixelSize {
                width: 40,
                height: 32,
            },
        );
        reg.add_image(
            ImageProtocol::Sixel,
            ImagePayload::default(),
            ImagePosition { row: 5, col: 0 },
            ImageCellSize { rows: 1, cols: 5 },
            ImagePixelSize {
                width: 40,
                height: 16,
            },
        );

        reg.scroll_up(3).unwrap();

        // First image (row 0, height 2) scrolled above row 3 entirely -> removed.
        // Second image (row 5) -> row 2.
        assert_eq!(reg.images().len(), 1);
        assert_eq!(reg.images()[0].position.row, 2);
    }

    /// A region scroll moves the images on its rows and in history, not those below it.
    #[test]
    fn scroll_region_up_leaves_images_below_the_region() {
        let mut reg = ImageRegistry::new(10, 0).with_viewport_height(6);
        for row in [1, 4, 5] {
            reg.add_image(
                ImageProtocol::Sixel,
                ImagePayload::default(),
                ImagePosition { row, col: 0 },
                ImageCellSize { rows: 1, cols: 5 },
                ImagePixelSize {
                    width: 40,
                    height: 16,
                },
            );
        }
        let anchors = |reg: &ImageRegistry| {
            reg.history
                .values()
                .map(|(_, row)| *row)
                .collect::<Vec<_>>()
        };
        reg.scroll_region_up(4, 2).unwrap();
        assert_eq!(anchors(&reg), [-1, 2, 5]);
        reg.scroll_region_up(4, 1).unwrap();
        assert_eq!(anchors(&reg), [-2, 1, 5]);
        let visible: Vec<_> = reg
            .images()
            .iter()
            .map(|image| image.position.row)
            .collect();
        assert_eq!(visible, [1, 5]);
    }

    /// Text without images scrolls, erases and switches screens all the time: none of it is an
    /// image change, or every client would ask for images with every frame it draws.
    #[test]
    fn screen_changes_without_live_images_keep_the_sequence() {
        let mut registry = ImageRegistry::new(10, 0);
        let screen_changes = |registry: &mut ImageRegistry| {
            registry.scroll_up(3).unwrap();
            registry.clear_display();
            registry.set_alternate_screen(true);
            registry.scroll_up(1).unwrap();
            registry.scroll_region_up(5, 1).unwrap();
            registry.clear_display();
            registry.set_alternate_screen(false);
        };
        let before = registry.sequence();
        screen_changes(&mut registry);
        registry.clear();
        registry.reset();
        assert_eq!(registry.sequence(), before);

        // An image wholly in history moves on without clients being told; leaving the screen,
        // each change of it is told.
        registry.add_image(
            ImageProtocol::Sixel,
            ImagePayload::default(),
            ImagePosition { row: 0, col: 0 },
            ImageCellSize { rows: 2, cols: 5 },
            ImagePixelSize {
                width: 40,
                height: 32,
            },
        );
        let shown = registry.sequence();
        assert_ne!(shown, before);
        registry.set_alternate_screen(true);
        assert_eq!(registry.delta_since(shown).removed.len(), 1);
        let hidden = registry.sequence();
        registry.set_alternate_screen(false);
        assert_eq!(registry.delta_since(hidden).added.len(), 1);
        let shown = registry.sequence();
        registry.scroll_up(2).unwrap();
        let gone = registry.sequence();
        assert_eq!(registry.delta_since(shown).removed.len(), 1);
        assert!(gone > shown);
        screen_changes(&mut registry);
        assert_eq!(registry.sequence(), gone);
        assert!(!registry.holds_nothing(), "its history is kept");
    }

    #[test]
    fn scroll_up_partial_clip_preserves_visible_rows() {
        let mut reg = ImageRegistry::new(10, 0);
        // Image at row 2, spanning 5 rows (rows 2..7).
        reg.add_image(
            ImageProtocol::KittyGraphics,
            ImagePayload {
                raw: None,
                pixels: Some(crate::model::PixelBuffer {
                    width: 40,
                    height: 80,
                    format: crate::model::PixelFormat::Rgba8,
                    data: vec![255; 40 * 80 * 4],
                }),
            },
            ImagePosition { row: 2, col: 0 },
            ImageCellSize { rows: 5, cols: 5 },
            ImagePixelSize {
                width: 40,
                height: 80,
            },
        );

        // Scroll up by 4: rows 0..4 disappear. The image originally at rows
        // 2..7 loses its top 2 rows (rows 2..4) and keeps the bottom 3 (rows
        // 4..7, now shifted to 0..3).
        reg.scroll_up(4).unwrap();

        assert_eq!(reg.images().len(), 1);
        let img = &reg.images()[0];
        assert_eq!(
            img.position.row, 0,
            "partially clipped image should be at row 0"
        );
        assert_eq!(
            img.cell_size.rows, 3,
            "image should keep 3 visible rows (original 5 minus 2 clipped)"
        );
    }

    /// A scroll moves every visible image, so it is the one operation a busy pane repeats.
    #[cfg(feature = "kitty")]
    #[test]
    fn scrolling_copies_a_payload_once_and_the_change_log_never() {
        let payload = ImagePayload {
            raw: Some(vec![1; 100].into()),
            pixels: Some(crate::model::PixelBuffer {
                width: 40,
                height: 80,
                format: crate::model::PixelFormat::Rgba8,
                data: vec![255; 40 * 80 * 4],
            }),
        };
        let bytes = 40 * 80 * 4;
        let mut reg = ImageRegistry::new(10, 0);
        reg.add_image(
            ImageProtocol::KittyGraphics,
            payload,
            ImagePosition { row: 9, col: 0 },
            ImageCellSize { rows: 5, cols: 5 },
            ImagePixelSize {
                width: 40,
                height: 80,
            },
        );
        let added = reg.sequence();
        for row in (0..9).rev() {
            crate::model::test_work::take();
            reg.scroll_up(1).unwrap();
            // The projection's own copy of the pixels; the encoded bytes are shared.
            assert_eq!(crate::model::test_work::take().clone_bytes, bytes);
            assert_eq!(reg.images()[0].position.row, row);
        }
        // Clients still learn of the move, with the image as it is now.
        let delta = reg.delta_since(added);
        assert_eq!(delta.removed, [reg.images()[0].id]);
        assert_eq!(delta.added.len(), 1);
        assert_eq!(delta.added[0], sent(&reg.images()[0]));

        // Clipped at the top, the image is cropped from its pixels alone.
        crate::model::test_work::take();
        reg.scroll_up(1).unwrap();
        assert!(crate::model::test_work::take().clone_bytes <= bytes);
        assert_eq!(reg.images()[0].cell_size.rows, 4);
        reg.scroll_up(4).unwrap();
        let delta = reg.delta_since(added);
        assert!(delta.added.is_empty());
        assert_eq!(delta.removed.len(), 1);
    }
}
