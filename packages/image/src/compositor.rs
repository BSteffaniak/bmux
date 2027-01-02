//! Image compositor — renders images as a post-render overlay.
//!
//! Called after the cell-based `render_attach_scene` and before cursor
//! state application.  Translates pane-local image coordinates to host
//! terminal coordinates, clips to pane boundaries, and emits the
//! appropriate protocol-specific escape sequences.

mod cache;
pub(crate) mod clipping;
#[cfg(feature = "sixel")]
mod palettes;
#[cfg(feature = "kitty")]
pub(crate) mod residency;
mod sorted;
#[cfg(all(test, any(feature = "kitty", feature = "sixel")))]
mod tests;
#[cfg(feature = "kitty")]
pub(crate) mod transfer;
use std::io::Write;

use crate::host_caps::HostImageCapabilities;
use crate::model::PaneImage;

/// Rectangle describing a pane's position on the host terminal.
#[derive(Clone, Copy, Debug)]
pub struct PaneRect {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

/// Most contents a Kitty host is given to hold at once.
#[cfg(feature = "kitty")]
const MAX_CONTENTS: usize = 128;
/// Most bytes kept here of the images a Kitty host holds. A host whose storage is not known gets
/// no more than that either, decoded and counted together with these.
#[cfg(feature = "kitty")]
const OWN_BYTES: usize = 64 * 1024 * 1024;

/// What one image on a Kitty host takes.
#[cfg(feature = "kitty")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Cost {
    /// On the host: four bytes a pixel, the most Kitty counts, however it was sent.
    host: usize,
    /// Here: the bytes sent, kept to recognize the same image.
    own: usize,
}

#[cfg(feature = "kitty")]
impl Cost {
    const fn plus(self, other: Self) -> Self {
        Self {
            host: self.host.saturating_add(other.host),
            own: self.own.saturating_add(other.own),
        }
    }
}

/// An image has no room on the host beside the others of its frame, though it has alone.
#[cfg(feature = "kitty")]
#[derive(Debug)]
pub(crate) struct NoRoom {
    /// The host bytes missing, as far as it is bytes that are.
    pub bytes: usize,
}

#[cfg(feature = "kitty")]
impl std::fmt::Display for NoRoom {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("no room on the terminal beside the frame's other images")
    }
}

#[cfg(feature = "kitty")]
impl std::error::Error for NoRoom {}

#[cfg(feature = "kitty")]
impl NoRoom {
    pub(crate) fn error(bytes: usize) -> std::io::Error {
        std::io::Error::other(Self { bytes })
    }

    /// The reason of `error`, if it is this one.
    pub(crate) fn of(error: &std::io::Error) -> Option<&Self> {
        error.get_ref()?.downcast_ref()
    }
}

/// One image the host holds. A single record: every frame copies what is known of the host.
// Without kitty, only what repairs the host is left of the users.
#[cfg_attr(not(feature = "kitty"), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Resource {
    /// Its ID there.
    host: u32,
    /// The frame that showed it last.
    shown: u64,
}

/// Tracks kitty images already transmitted to the host terminal.
/// This enables transmit-once-place-many: only new images are transmitted,
/// previously transmitted images are re-placed without re-sending data.
#[derive(Clone, Debug, Default)]
pub(crate) struct KittyHostState {
    /// Maps bmux-internal image ID → host-side kitty image ID.
    /// Retained owner hints are bounded independently from content residency.
    #[cfg(feature = "kitty")]
    pub transmitted: sorted::SortedMap<u64, u32>,
    // Canonical resources have their own accounting; public owner hints must
    // never determine content identity or cause duplicate resource deletion.
    pub(super) resources: sorted::SortedMap<u64, Resource>,
    /// Next host-side kitty image ID to allocate.
    cancelled: Option<std::sync::Arc<switchy_thread::sync::atomic::AtomicBool>>,
    #[cfg(feature = "kitty")]
    shared_memory: crate::codec::kitty::shared_memory::Transport,
    #[cfg(feature = "kitty")]
    shared_memory_generation: u64,
    #[cfg(feature = "kitty")]
    next_host_id: u32,
    cache: cache::Cache,
    #[cfg(feature = "sixel")]
    sixel: palettes::Palettes,
    protocol: Option<crate::model::ImageProtocol>,
    #[cfg(feature = "kitty")]
    content_bytes: sorted::SortedMap<u64, Cost>,
    #[cfg(feature = "kitty")]
    frame: u64,
    /// See [`KittyHostState::set_storage`].
    #[cfg(feature = "kitty")]
    storage: Option<usize>,
    #[cfg(feature = "kitty")]
    residency: residency::Residency,
    #[cfg(feature = "kitty")]
    frozen_upload: Option<std::sync::Arc<crate::frozen::FrozenImage>>,
    frame_seen: std::collections::BTreeSet<u64>,
    /// Layer Kitty places the next images at: negative below the cells' text. Zero by default;
    /// set for one image with [`KittyHostState::set_placement_layer`].
    placement_z: i16,
    // Retained resources needed later in this frame, before their paint turn.
    frame_protected: std::collections::BTreeSet<u64>,
    repair_ids: std::collections::BTreeSet<u32>,
    allocated_ids: std::collections::BTreeSet<u32>,
    #[cfg(feature = "kitty")]
    placements: std::collections::BTreeMap<(u32, u16, u16, u64), u32>,
    #[cfg(feature = "kitty")]
    seen_placements: std::collections::BTreeSet<(u32, u16, u16, u64)>,
    #[cfg(feature = "kitty")]
    next_placement_id: u32,
    /// Host images placed below the cells' text. Some Kitty-compatible hosts (Ghostty) keep a
    /// negative-z placement visible after a placement-scoped delete, so once such an image has no
    /// placement left its source is deleted too.
    #[cfg(feature = "kitty")]
    below_text: std::collections::BTreeSet<u32>,
    /// Large images are not sent within a frame but in parts between frames.
    #[cfg(feature = "kitty")]
    paced: bool,
    /// What this frame may still send of images within itself, when paced.
    #[cfg(feature = "kitty")]
    inline_left: usize,
    #[cfg(feature = "kitty")]
    transfer: Option<transfer::Transfer>,
    /// A transfer that may be unfinished on the host after a failed write.
    #[cfg(feature = "kitty")]
    unfinished: Option<u32>,
    /// Where this frame wants an image that is not on the host yet: what is shown there stays.
    #[cfg(feature = "kitty")]
    awaited: Vec<bmux_tui::geometry::Rect>,
}

impl KittyHostState {
    /// Place the images rendered next at Kitty layer `z` (negative below the cells' text).
    pub(crate) const fn set_placement_layer(&mut self, z: i16) {
        self.placement_z = z;
    }

    /// How sixel images get their colours. Images encoded another way are encoded again.
    #[cfg(feature = "sixel")]
    pub(crate) fn set_sixel_options(&mut self, options: crate::config::SixelOptions) {
        if self.sixel.set_options(options) {
            self.cache.clear();
        }
    }

    /// Take the colours of the images rendered next from `source`, which `identity` names among
    /// this frame's, rather than from each: they are its parts. `None` ends that.
    #[cfg(feature = "sixel")]
    pub(crate) fn set_sixel_source(
        &mut self,
        source: Option<(palettes::Identity, &std::sync::Arc<PaneImage>)>,
    ) {
        self.sixel.set_source(source);
    }

    /// Give the images rendered next at most `colors` colours where they have a palette, or as
    /// many as the options say.
    #[cfg(feature = "sixel")]
    pub(crate) const fn set_colors(&mut self, colors: Option<u16>) {
        self.sixel.set_colors(colors);
    }

    /// The most registers of an image rendered next, if `caps` has it encoded with some.
    #[cfg(feature = "sixel")]
    fn colors(&self, caps: &HostImageCapabilities) -> Option<u16> {
        (caps.preferred_protocol() == Some(crate::model::ImageProtocol::Sixel))
            .then(|| self.sixel.current().approximated)
    }

    /// Without sixel, no image is encoded with a palette.
    #[cfg(not(feature = "sixel"))]
    #[allow(clippy::unused_self)] // As with sixel.
    const fn colors(&self, _: &HostImageCapabilities) -> Option<u16> {
        None
    }

    pub(crate) fn set_cancellation(
        &mut self,
        cancelled: Option<std::sync::Arc<switchy_thread::sync::atomic::AtomicBool>>,
    ) {
        self.cancelled = cancelled;
    }

    pub(crate) fn cancellation(
        &self,
    ) -> Option<std::sync::Arc<switchy_thread::sync::atomic::AtomicBool>> {
        self.cancelled.clone()
    }

    pub(crate) fn check_cancelled(&self) -> std::io::Result<()> {
        if self
            .cancelled
            .as_ref()
            .is_some_and(|flag| flag.load(switchy_thread::sync::atomic::Ordering::Acquire))
        {
            Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "image encoding cancelled",
            ))
        } else {
            Ok(())
        }
    }
    /// Explicitly opt in to a host-local SHM probe. Only a matching successful
    /// terminal reply enables uploads. Call once per physical connection, never
    /// because TERM, SSH variables or a loopback socket suggest locality.
    ///
    /// # Errors
    /// * Identifier exhaustion or output failure. After partial output the host
    ///   must repair its stream; never append direct fallback to the failed APC.
    #[cfg(feature = "kitty")]
    pub fn begin_shared_memory_probe(
        &mut self,
        out: &mut impl Write,
        // simulation-safe: a time the caller gives
        now: std::time::Instant,
    ) -> std::io::Result<bool> {
        self.next_host_id = self.shared_memory.allocate_id(self.next_host_id)?;
        self.shared_memory.begin_probe(out, self.next_host_id, now)
    }

    /// Claim only complete replies matching this connection's pending SHM IDs.
    /// The runtime must preserve all other input and expire leases on a timer.
    #[cfg(feature = "kitty")]
    #[must_use]
    // simulation-safe: a time the caller gives
    pub fn handle_shared_memory_reply(&mut self, frame: &[u8], now: std::time::Instant) -> bool {
        self.shared_memory.handle_reply(frame, now)
    }

    /// Release expired leases and invalidate uncertain host residency on the
    /// next output. Deadlines are two seconds; pending bounds are 16 / 16 MiB.
    #[cfg(feature = "kitty")]
    // simulation-safe: a time the caller gives
    pub fn expire_shared_memory(&mut self, now: std::time::Instant) {
        self.shared_memory.expire(now);
    }

    /// Release pending leases on physical connection teardown only. Candidate
    /// output/flush failure must use `invalidate_after_failed_output` instead.
    /// SIGKILL before
    /// terminal consumption can leave objects; no foreign orphan cleanup occurs.
    #[cfg(feature = "kitty")]
    pub fn abort_shared_memory(&mut self) {
        self.shared_memory.abort();
    }
    /// Place an already-validated PNG with protocol-native aspect-preserving scaling.
    /// One cell dimension is deliberately omitted so Kitty derives it from source
    /// aspect ratio. No CPU resize, letterbox raster, or decoded upload is needed.
    #[cfg(feature = "kitty")]
    pub(crate) fn contain_frozen_png(
        &mut self,
        out: &mut impl Write,
        image: &std::sync::Arc<crate::frozen::FrozenImage>,
        placement: &bmux_tui::image::ImagePlacement,
        caps: &HostImageCapabilities,
        clip: bmux_tui::geometry::Rect,
    ) -> std::io::Result<bool> {
        self.frozen_upload = Some(std::sync::Arc::clone(image));
        let result = self.contain_png(out, image, placement, caps, clip);
        self.frozen_upload = None;
        result
    }

    #[cfg(feature = "kitty")]
    pub(crate) fn contain_png(
        &mut self,
        out: &mut impl Write,
        image: &PaneImage,
        placement: &bmux_tui::image::ImagePlacement,
        caps: &HostImageCapabilities,
        clip: bmux_tui::geometry::Rect,
    ) -> std::io::Result<bool> {
        use bmux_tui::geometry::Rect;
        let bounds = placement
            .allocation
            .unwrap_or_else(|| placement.destination.into());
        if contain_needs_raster(placement, caps) {
            return Ok(false);
        }
        if bounds.x < 0 || bounds.y < 0 {
            return self.contain_png_cropped(out, image, placement, caps, clip);
        }
        let (Ok(x), Ok(y)) = (u16::try_from(bounds.x), u16::try_from(bounds.y)) else {
            return Ok(false);
        };
        let allocation = Rect::new(x, y, bounds.width, bounds.height);
        if allocation.intersection(clip) != allocation {
            return self.contain_png_cropped(out, image, placement, caps, clip);
        }
        let Some(pixels) = image
            .payload
            .pixels
            .as_ref()
            .filter(|p| p.format == crate::model::PixelFormat::Png)
        else {
            return Ok(false);
        };
        let (cw, ch) = caps.fitting_cell_size();
        let width_limited = u64::from(allocation.width) * u64::from(cw) * u64::from(pixels.height)
            <= u64::from(allocation.height) * u64::from(ch) * u64::from(pixels.width);
        let (cols, rows, footprint_width, footprint_height) = if width_limited {
            let height = (u64::from(allocation.width) * u64::from(cw) * u64::from(pixels.height))
                .div_ceil(u64::from(pixels.width) * u64::from(ch));
            (
                allocation.width,
                0,
                allocation.width,
                u16::try_from(height).unwrap_or(allocation.height),
            )
        } else {
            let width = (u64::from(allocation.height) * u64::from(ch) * u64::from(pixels.width))
                .div_ceil(u64::from(pixels.height) * u64::from(cw));
            (
                0,
                allocation.height,
                u16::try_from(width).unwrap_or(allocation.width),
                allocation.height,
            )
        };
        let x = x + allocation.width.saturating_sub(footprint_width) / 2;
        let y = y + allocation.height.saturating_sub(footprint_height) / 2;
        write!(out, "\x1b[{};{}H", y + 1, x + 1)?;
        // Only placement dimensions differ. Borrow the original image for
        // content identity instead of cloning its owned PNG/raw payload.
        let host = upload_kitty_data(
            out,
            image,
            crate::model::KittyFormat::Png,
            &pixels.data,
            pixels.width,
            pixels.height,
            self,
        )?;
        self.place(out, (host, image.id), x, y, cols, rows)?;
        Ok(true)
    }

    #[cfg(feature = "kitty")]
    fn contain_png_cropped(
        &mut self,
        out: &mut impl Write,
        image: &PaneImage,
        placement: &bmux_tui::image::ImagePlacement,
        caps: &HostImageCapabilities,
        clip: bmux_tui::geometry::Rect,
    ) -> std::io::Result<bool> {
        let Some(pixels) = image
            .payload
            .pixels
            .as_ref()
            .filter(|p| p.format == crate::model::PixelFormat::Png)
        else {
            return Ok(false);
        };
        let (cw, ch) = caps.fitting_cell_size();
        let fit = placement.pixel_rect(f64::from(cw), f64::from(ch));
        let visible = placement.destination.intersection(clip);
        let left = fit.x.max(f64::from(visible.x) * f64::from(cw));
        let top = fit.y.max(f64::from(visible.y) * f64::from(ch));
        let right = (fit.x + fit.width).min(f64::from(visible.right()) * f64::from(cw));
        let bottom = (fit.y + fit.height).min(f64::from(visible.bottom()) * f64::from(ch));
        if right <= left || bottom <= top {
            return Ok(true);
        }
        // Kitty's source crop and cell extent are integral. Only take this path
        // when all boundaries are exactly representable, never stretch a rounded crop.
        let values = [
            left / f64::from(cw),
            top / f64::from(ch),
            (right - left) / f64::from(cw),
            (bottom - top) / f64::from(ch),
            (left - fit.x) * f64::from(pixels.width) / fit.width,
            (top - fit.y) * f64::from(pixels.height) / fit.height,
            (right - left) * f64::from(pixels.width) / fit.width,
            (bottom - top) * f64::from(pixels.height) / fit.height,
        ];
        let mut geometry = Vec::with_capacity(8);
        for value in values {
            if !value.is_finite()
                || value < 0.0
                || value > f64::from(u32::MAX)
                || (value - value.round()).abs() > 0.000001
            {
                return Ok(false);
            }
            // Parsing avoids lossy float casts; the exact-integral check above is
            // also the correctness gate for terminal-side aspect-preserving fitting.
            geometry.push(
                format!("{value:.0}")
                    .parse::<u32>()
                    .expect("bounded integer"),
            );
        }
        let (Ok(x), Ok(y), Ok(cols), Ok(rows)) = (
            u16::try_from(geometry[0]),
            u16::try_from(geometry[1]),
            u16::try_from(geometry[2]),
            u16::try_from(geometry[3]),
        ) else {
            return Ok(false);
        };
        let host = upload_kitty_data(
            out,
            image,
            crate::model::KittyFormat::Png,
            &pixels.data,
            pixels.width,
            pixels.height,
            self,
        )?;
        write!(out, "\x1b[{};{}H", y + 1, x + 1)?;
        let crop = crate::model::KittySourceRect {
            x: geometry[4],
            y: geometry[5],
            width: geometry[6],
            height: geometry[7],
        };
        self.place_cropped(out, (host, image.id), (x, y), (cols, rows), Some(crop))?;
        Ok(true)
    }

    /// Place a retained, allocation-sized raster with an exact output-pixel crop.
    /// No resampling is needed: every cell boundary maps to an integer raster pixel.
    #[cfg(feature = "kitty")]
    pub(crate) fn contained_raster(
        &mut self,
        out: &mut impl Write,
        image: &std::sync::Arc<crate::frozen::FrozenImage>,
        placement: &bmux_tui::image::ImagePlacement,
        caps: &HostImageCapabilities,
        clip: bmux_tui::geometry::Rect,
    ) -> std::io::Result<()> {
        self.frozen_upload = Some(std::sync::Arc::clone(image));
        let result = self.contained_raster_impl(out, image, placement, caps, clip);
        self.frozen_upload = None;
        result
    }

    #[cfg(feature = "kitty")]
    fn contained_raster_impl(
        &mut self,
        out: &mut impl Write,
        image: &PaneImage,
        placement: &bmux_tui::image::ImagePlacement,
        caps: &HostImageCapabilities,
        clip: bmux_tui::geometry::Rect,
    ) -> std::io::Result<()> {
        let visible = placement.destination.intersection(clip);
        if visible.is_empty() {
            return Ok(());
        }
        let bounds = placement
            .allocation
            .unwrap_or_else(|| placement.destination.into());
        let (cw, ch) = caps.fitting_cell_size();
        let pixels = image.payload.pixels.as_ref().expect("contained raster");
        let source_x = u32::try_from(i64::from(visible.x) - i64::from(bounds.x))
            .expect("validated allocation")
            * u32::from(cw);
        let source_y = u32::try_from(i64::from(visible.y) - i64::from(bounds.y))
            .expect("validated allocation")
            * u32::from(ch);
        let crop = crate::model::KittySourceRect {
            x: source_x,
            y: source_y,
            width: u32::from(visible.width) * u32::from(cw),
            height: u32::from(visible.height) * u32::from(ch),
        };
        // Adapter-owned fitted images retain optional lossless PNG wire bytes
        // alongside RGBA pixels so cropping and non-Kitty fallback stay identical.
        let (format, data) = image.payload.raw.as_ref().map_or(
            (crate::model::KittyFormat::Rgba, pixels.data.as_slice()),
            |png| (crate::model::KittyFormat::Png, &**png),
        );
        let host = upload_kitty_data(out, image, format, data, pixels.width, pixels.height, self)?;
        write!(out, "\x1b[{};{}H", visible.y + 1, visible.x + 1)?;
        self.place_cropped(
            out,
            (host, image.id),
            (visible.x, visible.y),
            (visible.width, visible.height),
            Some(crop),
        )
    }

    /// Start one complete host frame (all panes), on a cloned candidate state.
    pub fn begin_frame(&mut self) {
        self.frame_seen.clear();
        self.frame_protected.clear();
        self.allocated_ids.clear();
        #[cfg(feature = "kitty")]
        {
            self.frame += 1;
            self.seen_placements.clear();
            self.inline_left = transfer::INLINE_BYTES;
            self.awaited.clear();
        }
    }

    /// Protect an already resident resource before ordered painting begins.
    /// This does not count as a placement or allocate host content.
    pub(crate) fn protect_retained(&mut self, id: u64) {
        #[cfg(feature = "kitty")]
        let id = self.residency.resolve(id);
        if self.resources.contains_key(&id) {
            self.frame_protected.insert(id);
        }
    }

    /// Invalidate uncertain host output without advancing committed scene state.
    /// Supply the candidate that may have partially reached the terminal.
    pub fn invalidate_after_failed_output(&mut self, candidate: &Self) {
        #[cfg(feature = "kitty")]
        {
            self.shared_memory.invalidate();
            self.unfinished = self
                .transfer
                .take()
                .or_else(|| candidate.transfer.clone())
                .map(|transfer| transfer.host_id)
                .or(self.unfinished);
        }
        self.repair_ids
            .extend(self.resources.values().map(|held| held.host));
        self.repair_ids
            .extend(candidate.resources.values().map(|held| held.host));
        self.repair_ids
            .extend(candidate.allocated_ids.iter().copied());
        self.repair_ids.extend(candidate.repair_ids.iter().copied());
        #[cfg(feature = "kitty")]
        {
            self.next_host_id = self.next_host_id.max(candidate.next_host_id);
        }
    }

    /// Remove stale placements and release inactive content beyond the host budget.
    /// Commit this candidate only after the enclosing output flush succeeds.
    pub fn finish_frame(&mut self, out: &mut impl Write) -> std::io::Result<()> {
        #[cfg(feature = "sixel")]
        self.sixel.finish_frame();
        self.emit_repair(out)?;
        #[cfg(feature = "kitty")]
        {
            let stale: Vec<_> =
                self.placements
                    .iter()
                    .filter(|(key, _)| {
                        !self.seen_placements.contains(key)
                            && !self.awaited.iter().any(|area| {
                                area.contains(bmux_tui::geometry::Point::new(key.1, key.2))
                            })
                    })
                    .map(|(key, id)| (*key, *id))
                    .collect();
            for (key, id) in stale {
                out.write_all(b"\x1b_")?;
                out.write_all(&crate::codec::kitty::encode_delete_placement(key.0, id))?;
                out.write_all(b"\x1b\\")?;
                self.placements.remove(&key);
                let host = key.0;
                if self.below_text.contains(&host)
                    && !self.placements.keys().any(|placed| placed.0 == host)
                {
                    write!(out, "\x1b_Ga=d,d=I,i={host},q=2\x1b\\")?;
                    self.below_text.remove(&host);
                    let retired: Vec<u64> = self
                        .resources
                        .iter()
                        .filter(|(_, held)| held.host == host)
                        .map(|(id, _)| *id)
                        .collect();
                    for id in retired {
                        self.forget_content(id);
                    }
                    self.transmitted.retain(|_, value| *value != host);
                }
            }
            // Nearly every frame ends here: what goes first is only asked when something must.
            if !self.fits() {
                for id in self.oldest_first(self.evictable(None)) {
                    self.evict(out, id)?;
                    if self.fits() {
                        break;
                    }
                }
            }
        }
        self.cache.trim();
        Ok(())
    }

    fn emit_repair(&mut self, out: &mut impl Write) -> std::io::Result<()> {
        self.check_cancelled()?;
        #[cfg(feature = "kitty")]
        {
            self.shared_memory.repair_stream(out)?;
            self.shared_memory.expire(switchy_time::instant_now());
            let generation = self.shared_memory.generation();
            if self.shared_memory_generation != generation {
                self.repair_ids
                    .extend(self.resources.values().map(|held| held.host));
                self.shared_memory_generation = generation;
            }
        }
        #[cfg(feature = "kitty")]
        if let Some(host_id) = self.unfinished.take() {
            transfer::end(out, host_id)?;
        }
        #[cfg(feature = "kitty")]
        if !self.repair_ids.is_empty() {
            self.end_transfer(out)?;
            for id in &self.repair_ids {
                write!(out, "\x1b_Ga=d,d=I,i={id},q=2\x1b\\")?;
            }
            self.transmitted.clear();
            self.resources.clear();
            self.content_bytes.clear();
            self.residency.clear();
            self.placements.clear();
            self.seen_placements.clear();
            self.below_text.clear();
            self.frame_seen.clear();
            self.frame_protected.clear();
        }
        #[cfg(not(feature = "kitty"))]
        let _ = out;
        self.repair_ids.clear();
        Ok(())
    }

    /// Release every owned host resource, including retained invisible content.
    /// Perform on a candidate and commit only after flush succeeds.
    pub fn reset(&mut self, out: &mut impl Write) -> std::io::Result<()> {
        // Scene reset is speculative. Connection leases survive until their
        // ACK/deadline or an explicit physical-connection abort.
        self.repair_ids
            .extend(self.resources.values().map(|held| held.host));
        self.emit_repair(out)?;
        // The cache holds content only (decoded sources, prepared and encoded fragments, keyed by
        // host protocol and cell size), never host resources: it outlives a reset, so a raster
        // image repaired after the screen is cleared is written again without re-encoding.
        Ok(())
    }

    /// Release retained resources when host protocol selection changes.
    /// Call once per candidate frame even when there are no image placements.
    /// Commit the candidate only after output and flush succeed.
    pub fn select_protocol(
        &mut self,
        out: &mut impl Write,
        protocol: Option<crate::model::ImageProtocol>,
    ) -> std::io::Result<()> {
        if self.protocol != protocol {
            // Protocol selection belongs to a speculative scene candidate,
            // not physical connection lifetime. Never revoke pending leases.
            self.repair_ids
                .extend(self.resources.values().map(|held| held.host));
            self.emit_repair(out)?;
            self.cache.clear();
            self.protocol = protocol;
        }
        self.emit_repair(out)
    }

    /// Deterministic cache work counters: source decodes and fragment preparations.
    #[must_use]
    pub fn work_counts(&self) -> (usize, usize) {
        (self.cache.decodes, self.cache.preparations)
    }

    #[cfg(feature = "kitty")]
    fn place(
        &mut self,
        out: &mut impl Write,
        host: (u32, u64),
        x: u16,
        y: u16,
        cols: u16,
        rows: u16,
    ) -> std::io::Result<()> {
        self.place_cropped(out, host, (x, y), (cols, rows), None)
    }

    #[cfg(feature = "kitty")]
    fn place_cropped(
        &mut self,
        out: &mut impl Write,
        host: (u32, u64),
        position: (u16, u16),
        size: (u16, u16),
        crop: Option<crate::model::KittySourceRect>,
    ) -> std::io::Result<()> {
        let (x, y) = position;
        let (cols, rows) = size;
        let (host, owner) = host;
        let key = (host, x, y, owner);
        if self.seen_placements.len() >= 1024 && !self.seen_placements.contains(&key) {
            return Err(std::io::Error::other(
                "kitty frame placement budget exceeded",
            ));
        }
        let id = if let Some(id) = self.placements.get(&key) {
            *id
        } else {
            let index = self
                .placements
                .iter()
                .find(|(existing, _)| {
                    existing.0 == host
                        && existing.3 == owner
                        && !self.seen_placements.contains(existing)
                })
                .map(|(key, id)| (*key, *id));
            if let Some((old_key, old_id)) = index {
                out.write_all(b"\x1b_")?;
                out.write_all(&crate::codec::kitty::encode_delete_placement(host, old_id))?;
                out.write_all(b"\x1b\\")?;
                self.placements.remove(&old_key);
            }
            self.next_placement_id = self
                .next_placement_id
                .checked_add(1)
                .ok_or_else(|| std::io::Error::other("kitty placement ID space exhausted"))?;
            self.placements.insert(key, self.next_placement_id);
            self.next_placement_id
        };
        self.seen_placements.insert(key);
        if self.placement_z < 0 {
            self.below_text.insert(host);
        }
        // Kitty places relative to the current terminal cursor; the cache key
        // alone does not position output. Apply this for cached and cropped
        // placements too, after any upload/deletion commands.
        write!(out, "\x1b[{};{}H", u32::from(y) + 1, u32::from(x) + 1)?;
        out.write_all(b"\x1b_")?;
        let z = self.placement_z;
        let command = if let Some(crop) = crop {
            crate::codec::kitty::encode_place_with_crop(host, id, z, cols, rows, crop)
        } else {
            crate::codec::kitty::encode_place_with_z_and_cells(host, id, z, cols, rows)
        };
        out.write_all(&command)?;
        out.write_all(b"\x1b\\")
    }

    /// Make room for content `id` of `cost`, removing content no frame needs now from the host.
    ///
    /// # Errors
    /// Returns why there is no room for it beside what this frame shows. Nothing is removed then.
    #[cfg(feature = "kitty")]
    fn reserve_content(
        &mut self,
        out: &mut impl Write,
        id: u64,
        cost: Cost,
    ) -> std::io::Result<()> {
        // Nearly always: what goes first is only asked when something must.
        if self.fits_with(id, cost) {
            self.content_bytes.insert(id, cost);
            return Ok(());
        }
        let evictable = self.evictable(Some(id));
        let kept = self
            .content_bytes
            .iter()
            .filter(|(held, _)| **held != id && evictable.binary_search(held).is_err())
            .fold(cost, |sum, (_, held)| sum.plus(*held));
        if !self.room_for(cost) {
            return Err(std::io::Error::other("kitty content byte budget exceeded"));
        }
        if !self.room_for(kept) {
            return Err(NoRoom::error(self.storage.map_or_else(
                || kept.host.saturating_add(kept.own) - OWN_BYTES,
                |storage| kept.host.saturating_sub(storage),
            )));
        }
        let entries = self.resources.len() - evictable.len();
        if !self.resources.contains_key(&id) && entries >= MAX_CONTENTS {
            return Err(NoRoom::error(0));
        }
        for stale in self.oldest_first(evictable) {
            self.evict(out, stale)?;
            if self.fits_with(id, cost) {
                break;
            }
        }
        self.content_bytes.insert(id, cost);
        Ok(())
    }

    /// Whether the host may keep all it holds.
    #[cfg(feature = "kitty")]
    fn fits(&self) -> bool {
        let total = self
            .content_bytes
            .values()
            .fold(Cost::default(), |sum, held| sum.plus(*held));
        self.resources.len() <= MAX_CONTENTS && self.room_for(total)
    }

    /// Whether the host may hold content `id` of `cost` beside all it holds.
    #[cfg(feature = "kitty")]
    fn fits_with(&self, id: u64, cost: Cost) -> bool {
        let total = self
            .content_bytes
            .iter()
            .filter(|(held, _)| **held != id)
            .fold(cost, |sum, (_, held)| sum.plus(*held));
        self.room_for(total)
            && (self.resources.contains_key(&id) || self.resources.len() < MAX_CONTENTS)
    }

    /// Whether the host and this process may hold content of `total`.
    #[cfg(feature = "kitty")]
    fn room_for(&self, total: Cost) -> bool {
        self.storage.map_or_else(
            || total.host.saturating_add(total.own) <= OWN_BYTES,
            |storage| total.host <= storage && total.own <= OWN_BYTES,
        )
    }

    /// The contents this frame neither shows nor will, except `id`, sorted.
    #[cfg(feature = "kitty")]
    fn evictable(&self, id: Option<u64>) -> Vec<u64> {
        let mut contents: Vec<_> = self
            .resources
            .keys()
            .filter(|key| {
                Some(**key) != id
                    && !self.frame_seen.contains(key)
                    && !self.frame_protected.contains(key)
            })
            .copied()
            .collect();
        contents.sort_unstable();
        contents
    }

    /// `contents` in the order Kitty itself gives them up: those without a placement first, then
    /// those not shown for longest.
    #[cfg(feature = "kitty")]
    fn oldest_first(&self, mut contents: Vec<u64>) -> Vec<u64> {
        let placed: std::collections::BTreeSet<u32> = self
            .placements
            .keys()
            .map(|placement| placement.0)
            .collect();
        contents.sort_by_cached_key(|id| {
            let held = self.resources[id];
            (placed.contains(&held.host), held.shown, *id)
        });
        contents
    }

    /// Remove a content and its placements from the host.
    #[cfg(feature = "kitty")]
    fn evict(&mut self, out: &mut impl Write, id: u64) -> std::io::Result<()> {
        let host = self.resources[&id].host;
        write!(out, "\x1b_Ga=d,d=I,i={host},q=2\x1b\\")?;
        self.forget_content(id);
        self.transmitted.retain(|_, value| *value != host);
        self.placements.retain(|key, _| key.0 != host);
        self.seen_placements.retain(|key| key.0 != host);
        self.below_text.remove(&host);
        Ok(())
    }

    /// Drop what is known of content `id`, which the host no longer has.
    #[cfg(feature = "kitty")]
    fn forget_content(&mut self, id: u64) {
        self.resources.remove(&id);
        self.content_bytes.remove(&id);
        self.residency.remove(id);
    }

    /// What the host keeps of Kitty images on one screen, decoded, if that is known.
    #[cfg(feature = "kitty")]
    pub(crate) const fn set_storage(&mut self, storage: Option<usize>) {
        self.storage = storage;
    }

    /// Get or allocate a host-side kitty image ID for a bmux image.
    #[cfg(feature = "kitty")]
    fn get_or_allocate(&mut self, bmux_image_id: u64) -> std::io::Result<(u32, bool)> {
        if self.frame_seen.len() >= MAX_CONTENTS && !self.frame_seen.contains(&bmux_image_id) {
            return Err(NoRoom::error(0));
        }
        self.frame_seen.insert(bmux_image_id);
        let shown = self.frame;
        if let Some(&Resource { host, .. }) = self.resources.get(&bmux_image_id) {
            self.resources
                .insert(bmux_image_id, Resource { host, shown });
            Ok((host, false)) // Already transmitted.
        } else {
            self.next_host_id = self.shared_memory.allocate_id(self.next_host_id)?;
            let host_id = self.next_host_id;
            self.allocated_ids.insert(host_id);
            let host = host_id;
            self.resources
                .insert(bmux_image_id, Resource { host, shown });
            self.transmitted.insert(bmux_image_id, host_id);
            Ok((host_id, true)) // Newly allocated, needs transmission.
        }
    }
}

/// Shared source entry point used by the TUI adapter; geometry is not content.
#[allow(clippy::too_many_arguments)] // Placement and borrowed source remain separate from wire models.
pub(crate) fn render_image_clipped(
    out: &mut impl Write,
    image: &PaneImage,
    destination: bmux_tui::geometry::Rect,
    clip: bmux_tui::geometry::Rect,
    covers: &[bmux_tui::geometry::Rect],
    caps: &HostImageCapabilities,
    state: &mut KittyHostState,
    shared: Option<&std::sync::Arc<PaneImage>>,
) -> std::io::Result<()> {
    use bmux_tui::geometry::Rect;
    #[cfg(feature = "kitty")]
    state.set_storage(caps.kitty_storage);
    state.select_protocol(out, caps.preferred_protocol())?;
    let mut fragments = vec![destination.intersection(clip)];
    for cover in covers {
        fragments = fragments
            .into_iter()
            .flat_map(|rect| clipping::subtract(rect, *cover))
            .collect();
        if fragments.len() > 256 {
            return Err(std::io::Error::other(
                "image occlusion fragment budget exceeded",
            ));
        }
    }
    // Kitty decodes and scales a PNG shown whole itself: nothing to prepare.
    #[cfg(feature = "kitty")]
    if caps.preferred_protocol() == Some(crate::model::ImageProtocol::KittyGraphics)
        && fragments == [destination]
        && let Some(png) = image
            .payload
            .pixels
            .as_ref()
            .filter(|pixels| pixels.format == crate::model::PixelFormat::Png)
    {
        write!(out, "\x1b[{};{}H", destination.y + 1, destination.x + 1)?;
        let host = upload_kitty_data(
            out,
            image,
            crate::model::KittyFormat::Png,
            &png.data,
            png.width,
            png.height,
            state,
        )?;
        return state.place(
            out,
            (host, image.id),
            destination.x,
            destination.y,
            destination.width,
            destination.height,
        );
    }
    for visible in fragments.into_iter().filter(|rect| !rect.is_empty()) {
        let crop = Rect::new(
            visible.x - destination.x,
            visible.y - destination.y,
            visible.width,
            visible.height,
        );
        let size = (destination.width, destination.height);
        let host = (
            caps.preferred_protocol(),
            caps.cell_pixel_width,
            caps.cell_pixel_height,
            state.colors(caps),
        );
        let prepared = if let Some(fragment) = state.cache.find(image, shared, crop, size, host) {
            fragment
        } else {
            let token = state.cancellation();
            let decoded = state.cache.decoded(image, shared, token.as_deref())?;
            #[cfg(feature = "sixel")]
            let whole = std::sync::Arc::clone(&decoded);
            let (prepared_pixels, pixel_size) = if visible != destination {
                let mut payload = crate::model::ImagePayload {
                    raw: None,
                    pixels: Some((*decoded).clone()),
                };
                let pixel_size = crate::compositor::clipping::crop_to_visible(
                    &mut payload,
                    destination,
                    visible,
                );
                (
                    std::sync::Arc::new(payload.pixels.take().expect("cropped pixels")),
                    pixel_size,
                )
            } else {
                (decoded, image.pixel_size)
            };
            let fragment = PaneImage {
                id: image.id,
                protocol: image.protocol,
                payload: crate::model::ImagePayload::default(),
                position: image.position,
                cell_size: crate::model::ImageCellSize {
                    cols: visible.width,
                    rows: visible.height,
                },
                pixel_size,
            };
            let mut encoded = Vec::new();
            if caps.preferred_protocol() != Some(crate::model::ImageProtocol::KittyGraphics) {
                let mut raster = KittyHostState::default();
                #[cfg(feature = "sixel")]
                if caps.preferred_protocol() == Some(crate::model::ImageProtocol::Sixel) {
                    raster.sixel = state.sixel.for_image(&whole, || {
                        token.as_deref().is_some_and(|token| {
                            token.load(switchy_thread::sync::atomic::Ordering::Acquire)
                        })
                    })?;
                    raster.set_cancellation(token);
                }
                emit_pixels(
                    &mut encoded,
                    &fragment,
                    &prepared_pixels,
                    0,
                    0,
                    caps,
                    &mut raster,
                )?;
                // Position is placement state, never part of cached content.
                if encoded.starts_with(b"\x1b[1;1H") {
                    encoded.drain(..6);
                }
            }
            state
                .cache
                .insert(image, shared, crop, size, host, prepared_pixels, encoded)
        };
        if caps.preferred_protocol() == Some(crate::model::ImageProtocol::KittyGraphics) {
            let fragment = PaneImage {
                // Preparation may be shared across equal payloads. Placement
                // ownership must still come from the caller, not the cache entry.
                id: image.id,
                payload: crate::model::ImagePayload::default(),
                cell_size: crate::model::ImageCellSize {
                    cols: visible.width,
                    rows: visible.height,
                },
                protocol: image.protocol,
                position: image.position,
                pixel_size: image.pixel_size,
            };
            #[cfg(feature = "kitty")]
            if visible == destination {
                let png = image
                    .payload
                    .pixels
                    .as_ref()
                    .filter(|pixels| pixels.format == crate::model::PixelFormat::Png)
                    .map(|pixels| pixels.data.as_slice())
                    .or_else(|| {
                        (image.protocol == crate::model::ImageProtocol::KittyGraphics)
                            .then_some(image.payload.raw.as_deref())
                            .flatten()
                    });
                if let Some(png) = png {
                    write!(out, "\x1b[{};{}H", visible.y + 1, visible.x + 1)?;
                    emit_kitty_data(
                        out,
                        &fragment,
                        crate::model::KittyFormat::Png,
                        png,
                        prepared.pixels.width,
                        prepared.pixels.height,
                        visible.x,
                        visible.y,
                        state,
                    )?;
                    continue;
                }
            }
            emit_pixels(
                out,
                &fragment,
                &prepared.pixels,
                visible.x,
                visible.y,
                caps,
                state,
            )?;
        } else {
            write!(out, "\x1b[{};{}H", visible.y + 1, visible.x + 1)?;
            out.write_all(&prepared.encoded)?;
        }
    }
    Ok(())
}

#[allow(unused_variables)]
fn emit_pixels(
    out: &mut impl Write,
    image: &PaneImage,
    pixels: &crate::model::PixelBuffer,
    host_x: u16,
    host_y: u16,
    host_caps: &HostImageCapabilities,
    kitty_state: &mut KittyHostState,
) -> std::io::Result<()> {
    write!(out, "\x1b[{};{}H", host_y + 1, host_x + 1)?;

    match host_caps.preferred_protocol() {
        #[cfg(feature = "sixel")]
        Some(crate::model::ImageProtocol::Sixel) => {
            let target_width =
                u32::from(image.cell_size.cols) * u32::from(host_caps.cell_pixel_width);
            let target_height =
                u32::from(image.cell_size.rows) * u32::from(host_caps.cell_pixel_height);
            let scaled;
            let pixels = if image.protocol != crate::model::ImageProtocol::Sixel
                && target_width > 0
                && target_height > 0
                && (target_width != pixels.width || target_height != pixels.height)
            {
                if u64::from(target_width) * u64::from(target_height) > 16 * 1024 * 1024 {
                    return Err(std::io::Error::other(
                        "sixel placement exceeds pixel budget",
                    ));
                }
                let decoded = if pixels.format == crate::model::PixelFormat::Png
                    && kitty_state.cancellation().is_some()
                {
                    clipping::decode_png_cancellable(&pixels.data, 64 * 1024 * 1024, || {
                        kitty_state.check_cancelled().is_err()
                    })?
                } else if pixels.format == crate::model::PixelFormat::Png {
                    clipping::pixels(&crate::model::ImagePayload {
                        raw: None,
                        pixels: Some(pixels.clone()),
                    })?
                } else {
                    pixels.clone()
                };
                let channels = if decoded.format == crate::model::PixelFormat::Rgb8 {
                    3
                } else {
                    4
                };
                let rgba = bmux_raster::transforms::from_pixels(
                    decoded.width,
                    decoded.height,
                    channels,
                    decoded.data,
                )?;
                scaled = crate::model::PixelBuffer {
                    data: bmux_raster::transforms::nearest(
                        &rgba,
                        target_width,
                        target_height,
                        kitty_state.cancellation().is_some(),
                        || kitty_state.check_cancelled(),
                    )?
                    .rgba,
                    width: target_width,
                    height: target_height,
                    format: crate::model::PixelFormat::Rgba8,
                };
                &scaled
            } else {
                pixels
            };
            if let Some(sixel_data) = kitty_state
                .sixel
                .encode(pixels, || kitty_state.check_cancelled().is_err())?
            {
                out.write_all(b"\x1bPq")?;
                out.write_all(&sixel_data)?;
                out.write_all(b"\x1b\\")?;
            }
        }
        #[cfg(feature = "kitty")]
        Some(crate::model::ImageProtocol::KittyGraphics) => {
            let (kitty_format, data) = match pixels.format {
                crate::model::PixelFormat::Rgb8 => {
                    (crate::model::KittyFormat::Rgb, pixels.data.as_slice())
                }
                crate::model::PixelFormat::Rgba8 => {
                    (crate::model::KittyFormat::Rgba, pixels.data.as_slice())
                }
                crate::model::PixelFormat::Png => {
                    (crate::model::KittyFormat::Png, pixels.data.as_slice())
                }
            };
            emit_kitty_data(
                out,
                image,
                kitty_format,
                data,
                pixels.width,
                pixels.height,
                host_x,
                host_y,
                kitty_state,
            )?;
        }
        #[cfg(feature = "iterm2")]
        Some(crate::model::ImageProtocol::ITerm2) => {
            let png = if kitty_state.cancellation().is_some()
                && pixels.format != crate::model::PixelFormat::Png
            {
                let converted;
                let rgba = if pixels.format == crate::model::PixelFormat::Rgb8 {
                    let mut data = Vec::with_capacity(pixels.data.len() / 3 * 4);
                    for row in pixels.data.chunks(pixels.width as usize * 3) {
                        kitty_state.check_cancelled()?;
                        for pixel in row.as_chunks::<3>().0 {
                            data.extend_from_slice(&[pixel[0], pixel[1], pixel[2], 255]);
                        }
                    }
                    converted = crate::model::PixelBuffer {
                        width: pixels.width,
                        height: pixels.height,
                        format: crate::model::PixelFormat::Rgba8,
                        data,
                    };
                    &converted
                } else {
                    pixels
                };
                clipping::encode_rgba_png_cancellable(rgba, || {
                    kitty_state.check_cancelled().is_err()
                })?
            } else {
                pixels_as_png(pixels)?
            };
            out.write_all(b"\x1b]1337;File=")?;
            out.write_all(&crate::codec::iterm2::encode_body_with_cells_cancellable(
                &png,
                image.cell_size.cols,
                image.cell_size.rows,
                || kitty_state.check_cancelled().is_err(),
            )?)?;
            out.write_all(b"\x07")?;
        }
        _ => {}
    }

    Ok(())
}

#[cfg(feature = "kitty")]
#[allow(clippy::too_many_arguments)] // Protocol metadata and caller-owned placement are separate inputs.
fn emit_kitty_data(
    out: &mut impl Write,
    image: &PaneImage,
    format: crate::model::KittyFormat,
    data: &[u8],
    width: u32,
    height: u32,
    x: u16,
    y: u16,
    state: &mut KittyHostState,
) -> std::io::Result<()> {
    let host_id = upload_kitty_data(out, image, format, data, width, height, state)?;
    state.place(
        out,
        (host_id, image.id),
        x,
        y,
        image.cell_size.cols,
        image.cell_size.rows,
    )
}

/// Native PNG placement centers at cell boundaries, whereas the fitted raster
/// centers in pixels. A fit that is not cell-exact always uses the raster for
/// sub-cell letterboxing, even before clipping, so an overlay cannot move it.
#[cfg(feature = "kitty")]
pub(crate) fn contain_needs_raster(
    placement: &bmux_tui::image::ImagePlacement,
    caps: &HostImageCapabilities,
) -> bool {
    let (cw, ch) = caps.fitting_cell_size();
    let fit = placement.pixel_rect(f64::from(cw), f64::from(ch));
    [
        fit.x / f64::from(cw),
        fit.y / f64::from(ch),
        fit.width / f64::from(cw),
        fit.height / f64::from(ch),
    ]
    .into_iter()
    .any(|value| !value.is_finite() || (value - value.round()).abs() > 0.000001)
}

#[cfg(feature = "kitty")]
fn upload_kitty_data(
    out: &mut impl Write,
    image: &PaneImage,
    format: crate::model::KittyFormat,
    data: &[u8],
    width: u32,
    height: u32,
    state: &mut KittyHostState,
) -> std::io::Result<u32> {
    state.emit_repair(out)?;
    // Content identity never supplies placement identity. In particular two
    // owners at the same cell still need two independent host placements.
    // A frozen hint is applicable only to the exact wire slice borrowed from
    // its privately owned image, never to arbitrary caller-owned Arc storage.
    let frozen = state.frozen_upload.clone().filter(|frozen| {
        let (f, bytes, w, h) = frozen.wire();
        f == format && w == width && h == height && std::ptr::eq(bytes, data)
    });
    let warm = frozen
        .as_ref()
        .and_then(|frozen| state.residency.find_frozen(frozen));
    let hash = frozen.as_ref().map_or_else(
        || residency::Residency::fingerprint(format, width, height, data),
        |frozen| frozen.fingerprint(),
    );
    let existing = warm.or_else(|| state.residency.find(hash, format, width, height, data));
    let start_transfer = state.admit(existing, data.len())?;
    let content_id = if let Some(id) = existing {
        id
    } else if state.resources.contains_key(&image.id) {
        // An owner may replace its bytes while the old resource is still live.
        // At most 128 resident contents: one of these 129 IDs is free,
        // regardless of the caller's identifier range or replacement history.
        (0..=128)
            .find(|id| !state.resources.contains_key(id))
            .expect("bounded residency has a free content ID")
    } else {
        image.id
    };
    let decoded = u64::from(width)
        .saturating_mul(u64::from(height))
        .saturating_mul(4);
    let cost = Cost {
        host: usize::try_from(decoded).unwrap_or(usize::MAX),
        own: data.len(),
    };
    state.reserve_content(out, content_id, cost)?;
    let (host_id, transmit) = state.get_or_allocate(content_id)?;
    if transmit
        && !start_transfer
        && !state.shared_memory.upload(
            out,
            host_id,
            format,
            data,
            (width, height),
            switchy_time::instant_now(),
        )?
    {
        for chunk in crate::codec::kitty::encode_transmit_chunks_cancellable(
            host_id,
            format,
            data,
            width,
            height,
            || state.check_cancelled().is_err(),
        )? {
            out.write_all(b"\x1b_")?;
            out.write_all(&chunk)?;
            out.write_all(b"\x1b\\")?;
        }
    }
    if existing.is_none() {
        if let Some(frozen) = &frozen {
            state.residency.insert_frozen(content_id, hash, frozen);
        } else {
            state
                .residency
                .insert(content_id, hash, format, width, height, data);
        }
    }
    if let Some(frozen) = &frozen {
        state.residency.bind(content_id, frozen);
    }
    state.residency.alias(image.id, content_id);
    state
        .transmitted
        .retain(|owner, _| state.residency.has_owner(*owner));
    state.transmitted.insert(image.id, host_id);
    if start_transfer && let Some(bytes) = state.residency.bytes(content_id) {
        state.transfer = Some(transfer::Transfer {
            content_id,
            host_id,
            format,
            size: (width, height),
            bytes,
            next: 0,
        });
        return Err(transfer::awaited());
    }
    Ok(host_id)
}

#[cfg(feature = "iterm2")]
fn pixels_as_png(pixels: &crate::model::PixelBuffer) -> std::io::Result<Vec<u8>> {
    if pixels.format == crate::model::PixelFormat::Png {
        return Ok(pixels.data.clone());
    }
    let color = match pixels.format {
        crate::model::PixelFormat::Rgb8 => 3,
        crate::model::PixelFormat::Rgba8 => 4,
        crate::model::PixelFormat::Png => unreachable!(),
    };
    bmux_raster::encode_png(pixels.width, pixels.height, color, &pixels.data)
        .map_err(std::io::Error::other)
}
