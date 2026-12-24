//! Retained presentation projection into physical quads, not a second layout engine.
use crate::SurfaceTarget;
use crate::{
    damage::DamageTracker,
    gpu::Gpu,
    images,
    text::{BitmapFormat, RendererGeometry, RendererTypography, TextRasterizer, TextStyle},
};
use bmux_frontend_runtime::geometry::PhysicalSize;
use bmux_tui::{
    presentation::PreparedPresentation,
    style::{Color, Modifier, UnderlineKind},
};
use std::collections::HashMap;

#[path = "raster_cache.rs"]
pub(crate) mod raster_cache;

#[path = "telemetry.rs"]
pub(crate) mod telemetry;
pub use telemetry::{FrameTelemetry, TelemetrySummary};
use telemetry::{Measurement, Stage, Telemetry};

/// Window-local raster and framebuffer configuration. Sizes are physical except font_size.
#[derive(Clone, Copy, Debug)]
pub struct RendererOptions {
    pub size: PhysicalSize,
    /// Font size in logical pixels.
    pub font_size: f32,
    pub scale_factor: f32,
}
impl Default for RendererOptions {
    fn default() -> Self {
        Self {
            size: PhysicalSize {
                width: 800,
                height: 600,
            },
            font_size: 16.0,
            scale_factor: 1.0,
        }
    }
}
/// How a window's surface paces presentation (see `gpu::choose_present_mode`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PresentPolicy {
    /// The lowest-latency mode that never tears: Mailbox where the surface supports it, else
    /// Fifo with one frame queued.
    #[default]
    LowLatency,
    /// Present without waiting for vertical blank (may tear), where the surface supports it;
    /// otherwise as [`Self::LowLatency`].
    Immediate,
}

/// Output has been submitted and the acquired surface image presented. Not a scene commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PresentReport {
    pub generation: u64,
    /// Successful attempt diagnostics only; not scene-commit authority.
    pub telemetry: Option<FrameTelemetry>,
}
/// Explicit failures never produce a successful output report.
#[derive(Debug, switchy_error_derive::Error)]
pub enum RenderError {
    #[error("native device: {0}")]
    Device(String),
    #[error("native surface: {0}")]
    Surface(String),
    #[error("native image: {0}")]
    Image(String),
    #[error("native output unsupported: {0}")]
    Unsupported(&'static str),
    #[error("native capacity: {0}")]
    Capacity(&'static str),
    #[error("native text: {0}")]
    Text(#[from] crate::text::TextError),
    #[error("window is minimized")]
    Suspended,
}
/// What an image that cannot be drawn (malformed, beyond the size limits, or with no room
/// left in this frame's atlas) shows instead: a dim translucent box, so the frame still draws.
const IMAGE_PLACEHOLDER: [f32; 4] = [0.25, 0.25, 0.25, 0.6];

/// Window-owned GPU resources and reconstructible raster caches. Drop releases both.
pub struct NativeRenderer {
    gpu: Gpu,
    text: TextRasterizer,
    images: images::ImageCache,
    masks: raster_cache::MaskCache,
    options: RendererOptions,
    typography: RendererTypography,
    cell: [f32; 2],
    ascent: f32,
    damage: DamageTracker,
    telemetry: Option<Box<Telemetry>>,
    /// A translucent color laid over everything drawn while set: the visual bell.
    flash: Option<[f32; 4]>,
    /// The colors cells name by palette index or leave as the default.
    palette: crate::palette::TerminalPalette,
    /// The cursor where the program leaves its shape to the terminal.
    cursor_options: crate::palette::CursorOptions,
    /// Whether the window has focus: an unfocused window's cursor is hollow and steady.
    focused: bool,
    /// The blink phase of a blinking cursor: shown or not.
    blink_on: bool,
}
impl NativeRenderer {
    pub async fn new(target: SurfaceTarget, options: RendererOptions) -> Result<Self, RenderError> {
        Self::with_present_policy(target, options, PresentPolicy::default()).await
    }
    /// As [`Self::new`], with the surface paced by `policy`.
    pub async fn with_present_policy(
        target: SurfaceTarget,
        options: RendererOptions,
        policy: PresentPolicy,
    ) -> Result<Self, RenderError> {
        let typography = RendererTypography {
            font_size: options.font_size,
            ..Default::default()
        };
        let text = TextRasterizer::with_typography(&typography)?;
        let geometry = RendererGeometry::resolve(&text, &typography, options.scale_factor)?;
        let cell = geometry.cell_size;
        let ascent = geometry.baseline;
        let gpu = Gpu::new(target, options.size, policy).await?;
        Ok(Self {
            gpu,
            text,
            images: images::ImageCache::default(),
            masks: raster_cache::MaskCache::default(),
            options,
            typography,
            cell,
            ascent,
            damage: DamageTracker::default(),
            telemetry: None,
            flash: None,
            palette: crate::palette::TerminalPalette::default(),
            cursor_options: crate::palette::CursorOptions::default(),
            focused: true,
            blink_on: true,
        })
    }
    /// What this renderer draws besides cells: every projected picture, perspective
    /// included ([`crate::PICTURE_CAPABILITIES`]). Whoever prepares this renderer's frames
    /// hands it to the frame authority
    /// (`PresentationState::set_picture_capabilities`, or the attachment's
    /// `NativeAttachHost::set_picture_capabilities`).
    pub const fn picture_capabilities(&self) -> bmux_tui::native_picture::PictureCapabilities {
        crate::PICTURE_CAPABILITIES
    }
    /// A renderer without a window, rendering into its retained composition only: for
    /// tests and headless benchmarks (`examples/headless_render_bench.rs`) on any machine
    /// with an adapter, a software one included (lavapipe, WARP) when no other is found.
    ///
    /// # Errors
    /// No adapter, or no device on it.
    pub async fn offscreen(options: RendererOptions) -> Result<Self, RenderError> {
        let typography = RendererTypography {
            font_size: options.font_size,
            ..Default::default()
        };
        let text = TextRasterizer::with_typography(&typography)?;
        let geometry = RendererGeometry::resolve(&text, &typography, options.scale_factor)?;
        Ok(Self {
            gpu: Gpu::offscreen(options.size).await?,
            text,
            images: images::ImageCache::default(),
            masks: raster_cache::MaskCache::default(),
            options,
            typography,
            cell: geometry.cell_size,
            ascent: geometry.baseline,
            damage: DamageTracker::default(),
            telemetry: None,
            flash: None,
            palette: crate::palette::TerminalPalette::default(),
            cursor_options: crate::palette::CursorOptions::default(),
            focused: true,
            blink_on: true,
        })
    }

    /// Frames submitted for output so far, for tests.
    #[cfg(test)]
    pub(crate) const fn presented_frames(&self) -> u64 {
        self.gpu.presented
    }

    /// How many vertex runs the last frame split into, for tests.
    #[cfg(test)]
    pub(crate) fn segment_count(&self) -> usize {
        self.gpu.segment_count()
    }

    /// The retained composition's pixels (RGBA, sRGB), for tests.
    #[cfg(test)]
    pub(crate) fn readback(&self) -> Result<Vec<u8>, RenderError> {
        self.gpu.readback()
    }

    /// Fixed physical cell metrics; execution dimensions are caller-owned.
    pub const fn cell_size(&self) -> [f32; 2] {
        self.cell
    }
    /// Pending geometry, not interaction authority. Snapshot alongside committed output.
    pub const fn geometry(&self) -> RendererGeometry {
        RendererGeometry {
            cell_size: self.cell,
            baseline: self.ascent,
        }
    }
    pub const fn typography(&self) -> &RendererTypography {
        &self.typography
    }
    /// Transactional font/metric replacement. Size animation reuses faces and bounded caches.
    pub fn set_typography(&mut self, typography: RendererTypography) -> Result<(), RenderError> {
        self.set_typography_and_scale(typography, self.options.scale_factor)
    }
    /// Atomically resolve typography and DPI against the requested pair, never an
    /// intermediate combination. On error, faces, options, geometry, caches and
    /// damage remain unchanged. Success updates pending rendering geometry only;
    /// interaction authority still follows successfully committed output.
    pub fn set_typography_and_scale(
        &mut self,
        typography: RendererTypography,
        scale: f32,
    ) -> Result<(), RenderError> {
        typography.validate()?;
        if !scale.is_finite() || scale <= 0.0 {
            return Err(crate::text::TextError::InvalidPixelSize.into());
        }
        if typography == self.typography && scale == self.options.scale_factor {
            return Ok(());
        }
        let replacement = if typography.family != self.typography.family
            || typography.fallback != self.typography.fallback
        {
            Some(TextRasterizer::with_typography(&typography)?)
        } else {
            None
        };
        let text = replacement.as_ref().unwrap_or(&self.text);
        let geometry = RendererGeometry::resolve(text, &typography, scale)?;
        if let Some(text) = replacement {
            self.text = text;
        }
        self.options.font_size = typography.font_size;
        self.options.scale_factor = scale;
        self.typography = typography;
        self.cell = geometry.cell_size;
        self.ascent = geometry.baseline;
        self.damage.invalidate();
        self.gpu.clear_pictures();
        Ok(())
    }
    pub fn resize(&mut self, size: PhysicalSize) {
        self.options.size = size;
        self.gpu.resize(size);
        self.damage.invalidate();
    }
    pub fn set_scale_factor(&mut self, scale: f32) -> Result<(), RenderError> {
        self.set_typography_and_scale(self.typography.clone(), scale)
    }
    /// Enable bounded diagnostics explicitly. Disabled by default; disabling drops
    /// all samples. Re-enabling starts a fresh window. Nothing is logged automatically.
    pub fn set_telemetry_enabled(&mut self, enabled: bool) {
        if enabled && self.telemetry.is_none() {
            self.telemetry = Some(Box::default());
        } else if !enabled {
            self.telemetry = None;
        }
    }
    /// Last renderer attempt, including failures; absent when diagnostics are disabled
    /// or no attempt has run. This is CPU wall-time evidence, never display feedback.
    pub fn last_frame_telemetry(&self) -> Option<FrameTelemetry> {
        self.telemetry
            .as_ref()
            .and_then(|telemetry| telemetry.latest())
    }
    /// Configured `(wgpu PresentMode discriminant, desired maximum frame latency)`.
    /// This reports selected configuration, not measured display refresh or scanout.
    pub fn presentation_config(&self) -> (u32, u32) {
        self.gpu.presentation_config()
    }
    /// The surface's present mode, by name ("mailbox", "fifo", "immediate", ...).
    #[must_use]
    pub fn present_mode_name(&self) -> &'static str {
        self.gpu.present_mode_name()
    }
    /// Poll lifetime counters and last-128-attempt percentiles, including failures.
    /// Summary calculation is bounded and happens only when requested by the caller.
    pub fn telemetry_summary(&self) -> Option<TelemetrySummary> {
        self.telemetry.as_ref().map(|telemetry| telemetry.summary())
    }
    /// Render complete retained output. Caller must reject stale provenance before entry
    /// and commit interaction metadata only if this method succeeds.
    pub fn present(
        &mut self,
        prepared: &PreparedPresentation,
    ) -> Result<PresentReport, RenderError> {
        self.present_shared(std::sync::Arc::new(prepared.clone()))
    }

    /// Retain the admitted snapshot without copying cell/image payloads. The baseline
    /// advances only after successful native output, never when queueing a frame.
    pub fn present_shared(
        &mut self,
        prepared: std::sync::Arc<PreparedPresentation>,
    ) -> Result<PresentReport, RenderError> {
        self.present_output(prepared, false)
    }

    /// Show the retained output again after the window system lost what it showed (an
    /// exposure). `prepared` is the output last presented: unchanged cells are not drawn
    /// again, only the retained composition is copied to the surface.
    ///
    /// # Errors
    /// As [`Self::present_shared`].
    pub fn present_exposure(
        &mut self,
        prepared: std::sync::Arc<PreparedPresentation>,
    ) -> Result<PresentReport, RenderError> {
        self.present_output(prepared, true)
    }

    fn present_output(
        &mut self,
        prepared: std::sync::Arc<PreparedPresentation>,
        exposure: bool,
    ) -> Result<PresentReport, RenderError> {
        let enabled = self.telemetry.is_some();
        let mut measurement = Measurement::new(enabled);
        self.gpu.begin_telemetry(enabled);
        let [hits, misses] = self.text.cache_lookups();
        let mut result = self.present_inner(&prepared, &mut measurement, exposure);
        // A frame that overflowed a full atlas has scheduled the atlas's reset: draw it
        // again at once against the empty atlas, rather than failing the frame.
        if result.is_err() && self.gpu.atlas_evictable() {
            self.damage.invalidate();
            measurement = Measurement::new(enabled);
            self.gpu.begin_telemetry(enabled);
            result = self.present_inner(&prepared, &mut measurement, exposure);
        }
        if result.is_err() {
            self.damage.invalidate();
        }
        if let Some(telemetry) = &mut self.telemetry {
            let [hits_now, misses_now] = self.text.cache_lookups();
            measurement.sample.text_cache_hits = hits_now - hits;
            measurement.sample.text_cache_misses = misses_now - misses;
            let sample = measurement.finish(self.gpu.frame_telemetry());
            telemetry.record(sample, result.is_err());
            if let Ok(report) = &mut result {
                report.telemetry = Some(sample);
            }
        }
        if result.is_ok() {
            let generation = self.damage.committed(prepared);
            if let Ok(report) = &mut result {
                report.generation = generation;
            }
        }
        result
    }
    /// Lay `color` (straight sRGB with alpha) over the whole window until called again with
    /// `None`: the visual bell. Either way the next present repaints every cell, so present
    /// (an exposure of the retained output will do) to show the change.
    pub fn set_flash(&mut self, color: Option<[u8; 4]>) {
        let flash = color.map(|[r, g, b, a]| {
            let [r, g, b, _] = linear([r, g, b]);
            [r, g, b, f32::from(a) / 255.0]
        });
        if flash != self.flash {
            self.flash = flash;
            self.damage.invalidate();
        }
    }

    /// Whether the visual bell's color is laid over the window.
    #[must_use]
    pub const fn flashing(&self) -> bool {
        self.flash.is_some()
    }

    /// Draw cells in `palette`. Repaints everything on the next present when it changes.
    pub fn set_palette(&mut self, palette: crate::palette::TerminalPalette) {
        if palette != self.palette {
            self.palette = palette;
            self.damage.invalidate();
        }
    }

    /// The palette cells are drawn in.
    #[must_use]
    pub const fn palette(&self) -> &crate::palette::TerminalPalette {
        &self.palette
    }

    /// Draw the cursor this way where its program leaves the shape to the terminal.
    pub fn set_cursor_options(&mut self, options: crate::palette::CursorOptions) {
        if options != self.cursor_options {
            self.cursor_options = options;
            self.damage.invalidate();
        }
    }

    /// Whether the window has focus: an unfocused window draws a hollow, steady cursor. The
    /// cursor's cell repaints on the next present when it changes.
    pub fn set_focused(&mut self, focused: bool) {
        if focused != self.focused {
            self.focused = focused;
            self.damage_cursor();
        }
    }

    /// Show or hide a blinking cursor (its blink phase); the cursor's cell repaints on the
    /// next present when it changes.
    pub fn set_cursor_blink_on(&mut self, on: bool) {
        if on != self.blink_on {
            self.blink_on = on;
            self.damage_cursor();
        }
    }

    /// Whether a blinking cursor is in its shown phase.
    #[must_use]
    pub const fn cursor_blink_on(&self) -> bool {
        self.blink_on
    }

    /// Whether the cursor of `prepared` blinks as drawn now: visible, in a focused window,
    /// and blinking by its program's request or the configured default.
    #[must_use]
    pub fn cursor_blinks(&self, prepared: &PreparedPresentation) -> bool {
        self.focused
            && prepared
                .cursor()
                .filter(|cursor| cursor.visible)
                .is_some_and(|cursor| self.cursor_look(cursor.style).1)
    }

    /// The shape and blinking `style` draws with, the configured default filling in.
    fn cursor_look(&self, style: bmux_tui::frame::CursorStyle) -> (DrawnCursor, bool) {
        use crate::palette::DefaultCursorShape;
        use bmux_tui::frame::CursorShape;
        match style.shape {
            CursorShape::Block => (DrawnCursor::Block, style.blinking),
            CursorShape::Underline => (DrawnCursor::Underline, style.blinking),
            CursorShape::Bar => (DrawnCursor::Bar, style.blinking),
            CursorShape::Default => (
                match self.cursor_options.shape {
                    DefaultCursorShape::Block => DrawnCursor::Block,
                    DefaultCursorShape::Underline => DrawnCursor::Underline,
                    DefaultCursorShape::Bar => DrawnCursor::Bar,
                },
                self.cursor_options.blinking,
            ),
        }
    }

    /// Repaint the cursor's cells on the next present.
    fn damage_cursor(&mut self) {
        self.damage.force_cursor(self.cell);
    }

    /// Draw `cursor` in the cell rectangle `rect` (`width` cells wide) of `buffer`, inside
    /// `clips`: a block (with its cell's text drawn over it in the cursor text color), an
    /// underline or a bar, hollow in an unfocused window, not at all in a blink's off phase.
    #[allow(clippy::too_many_arguments)] // The cell, its rectangle and its scale, as drawn.
    fn draw_cursor<'a>(
        &mut self,
        cursor: bmux_tui::frame::Cursor,
        cell: Option<bmux_tui::buffer::CellRef<'a>>,
        rect: [f32; 4],
        scale: f32,
        clips: &[[f32; 4]],
        uploaded: &mut HashMap<GlyphKey<'a>, [f32; 4]>,
        measurement: &mut Measurement,
    ) -> Result<(), RenderError> {
        let (shape, blinking) = self.cursor_look(cursor.style);
        if blinking && self.focused && !self.blink_on {
            return Ok(());
        }
        let palette = self.palette;
        let color = linear(
            cursor
                .style
                .color
                .or(palette.cursor)
                .unwrap_or(palette.foreground),
        );
        let [x, y, width, height] = rect;
        // At least one physical pixel, about two at 1x, thicker on denser screens.
        let thickness = (2.0 * scale * self.options.scale_factor).round().max(1.0);
        let thin = (scale * self.options.scale_factor).round().max(1.0);
        let rects: Vec<[f32; 4]> = if !self.focused {
            vec![
                [x, y, width, thin],
                [x, y + height - thin, width, thin],
                [x, y, thin, height],
                [x + width - thin, y, thin, height],
            ]
        } else {
            match shape {
                DrawnCursor::Block => vec![rect],
                DrawnCursor::Underline => vec![[x, y + height - thickness, width, thickness]],
                DrawnCursor::Bar => vec![[x, y, thickness, height]],
            }
        };
        for clip in clips {
            for quad in &rects {
                self.gpu.quad(*quad, None, color, *clip)?;
            }
            if self.focused
                && shape == DrawnCursor::Block
                && let Some(cell) = cell.filter(|cell| {
                    !cell.is_wide_continuation() && !cell.style.modifiers.contains(Modifier::HIDDEN)
                })
            {
                let text = linear(palette.cursor_text.unwrap_or(palette.background));
                let Some(cell_clip) = intersect_clip(rect, *clip) else {
                    continue;
                };
                self.draw_cell_foreground_in(
                    cell,
                    rect,
                    scale,
                    cell_clip,
                    uploaded,
                    measurement,
                    Some(text),
                )?;
            }
        }
        Ok(())
    }

    /// Explicit diagnostic: compare current retained pixels with a forced complete
    /// reconstruction. Intended for isolated workloads, not interactive rendering.
    /// The complete rebuild becomes the new successful renderer baseline.
    pub fn verify_retained_output(
        &mut self,
        prepared: &PreparedPresentation,
    ) -> Result<(), RenderError> {
        let incremental = self.gpu.readback()?;
        self.damage.invalidate();
        self.present(prepared)?;
        let complete = self.gpu.readback()?;
        if incremental != complete {
            return Err(RenderError::Device(
                "incremental output differs from full reconstruction".into(),
            ));
        }
        Ok(())
    }

    fn draw_image(
        &mut self,
        placement: &bmux_tui::image::ImagePlacement,
        origin: [f32; 2],
        cell: [f32; 2],
        winning_clip: [f32; 4],
        measurement: &mut Measurement,
    ) -> Result<(), RenderError> {
        let Some((rect, clip)) = image_geometry(placement, origin, cell, winning_clip) else {
            return Ok(());
        };
        let decoded =
            images::cache_key(&placement.payload).and_then(|key| self.images.get_with_status(key));
        let Ok((image, cache_hit)) = decoded else {
            return self.gpu.quad(rect, None, IMAGE_PLACEHOLDER, clip);
        };
        if cache_hit {
            measurement.sample.image_cache_hits += 1;
        } else {
            measurement.sample.image_cache_misses += 1;
            measurement.sample.image_decode_count += 1;
        }
        if self
            .gpu
            .atlas_cannot_fit(image.width, image.height, &image.rgba)
        {
            return self.gpu.quad(rect, None, IMAGE_PLACEHOLDER, clip);
        }
        let uv = self
            .gpu
            .upload_cached(image.width, image.height, &image.rgba)?;
        self.gpu.quad(rect, Some(uv), [1.0; 4], clip)
    }

    fn present_inner(
        &mut self,
        prepared: &PreparedPresentation,
        measurement: &mut Measurement,
        exposure: bool,
    ) -> Result<PresentReport, RenderError> {
        if self.options.size.is_empty() {
            return Err(RenderError::Suspended);
        }
        if prepared.buffer().cells().len() > 1_000_000
            || prepared.image_scene().placements().len() > 4096
        {
            return Err(RenderError::Capacity("presentation item budget exhausted"));
        }
        let base_size = self.options.font_size * self.options.scale_factor;
        for fragment in prepared.grid_fragments() {
            validate_fragment_raster_size(base_size, fragment.transform().scale() as f32)?;
        }
        let image_count = prepared
            .grid_fragments()
            .iter()
            .try_fold(
                prepared.image_scene().placements().len(),
                |count, fragment| count.checked_add(fragment.images().len()),
            )
            .ok_or(RenderError::Capacity("fragment image count overflow"))?;
        let image_work = prepared
            .grid_fragments()
            .iter()
            .try_fold(0_usize, |count, fragment| {
                count.checked_add(
                    fragment
                        .images()
                        .len()
                        .saturating_mul(fragment.visible_clips().len()),
                )
            })
            .ok_or(RenderError::Capacity("fragment image work overflow"))?;
        if image_count > 4096 || image_work > 1_000_000 {
            return Err(RenderError::Capacity("fragment image budget exhausted"));
        }
        let clip_count: usize = prepared
            .grid_fragments()
            .iter()
            .map(|fragment| fragment.visible_clips().len())
            .sum();
        if clip_count.saturating_mul(prepared.image_scene().placements().len()) > 1_000_000 {
            return Err(RenderError::Capacity(
                "fragment image visibility budget exhausted",
            ));
        }
        if prepared.grid_fragments().iter().any(|fragment| {
            fragment.visible_clips().iter().any(|clip| {
                prepared
                    .image_scene()
                    .placements()
                    .any(|image| !image.destination.intersection(*clip).is_empty())
                    || prepared
                        .cursor()
                        .is_some_and(|cursor| cursor.visible && clip.contains(cursor.position))
            })
        }) {
            return Err(RenderError::Unsupported(
                "root images/cursor overlap a retained local grid",
            ));
        }
        let fragment_cells = prepared
            .grid_fragments()
            .iter()
            .try_fold(0_usize, |total, fragment| {
                total.checked_add(
                    fragment
                        .buffer()
                        .cells()
                        .len()
                        .saturating_mul(fragment.visible_clips().len()),
                )
            })
            .ok_or(RenderError::Capacity("fragment work budget exhausted"))?;
        if fragment_cells > 1_000_000 {
            return Err(RenderError::Capacity("fragment work budget exhausted"));
        }
        let overlay_work = prepared
            .grid_fragments()
            .iter()
            .try_fold(0_usize, |total, fragment| {
                let count = fragment.overlays().len();
                let cells = fragment
                    .overlays()
                    .iter()
                    .fold(fragment.buffer().cells().len(), |n, overlay| {
                        n.saturating_add(overlay.buffer().cells().len())
                    });
                total.checked_add(
                    cells
                        .saturating_mul(fragment.visible_clips().len())
                        .saturating_mul(count.saturating_add(1).saturating_pow(2)),
                )
            })
            .ok_or(RenderError::Capacity("overlay work overflow"))?;
        if overlay_work > 1_000_000 {
            return Err(RenderError::Capacity("overlay work budget exhausted"));
        }
        self.gpu.begin();
        let screen = [
            0.0,
            0.0,
            self.options.size.width as f32,
            self.options.size.height as f32,
        ];
        let regions = self.damage.regions(prepared, self.cell, screen);
        measurement.sample.damage_regions = regions.len() as u64;
        let natives = if prepared.native_pictures().is_empty() || regions.is_empty() {
            Vec::new()
        } else {
            self.prepare_native_pictures(prepared, measurement)?
        };
        // Nothing changed and the surface still shows the retained composition: presenting
        // would only copy the same pixels again (and wait for a surface image to do it).
        if regions.is_empty() && !exposure && self.gpu.retained_valid() {
            return Ok(PresentReport {
                generation: 0,
                telemetry: None,
            });
        }
        for region in regions {
            self.gpu.set_damage_clip(region);
            self.gpu
                .quad(region, None, linear(self.palette.background), region)?;
            measurement.sample.repaint_pixels += (region[2] * region[3]) as u64;
            self.draw_region(prepared, &natives, measurement, region)?;
            if let Some(flash) = self.flash {
                self.gpu.quad(region, None, flash, region)?;
            }
        }
        self.gpu.present()?;
        Ok(PresentReport {
            generation: 0,
            telemetry: None,
        })
    }

    /// Render each new picture texture this frame's native draws need and make their bind
    /// groups. A draw that cannot be drawn (budget, singular projection, nothing shown, a
    /// path this renderer did not declare) keeps its fallback cells.
    fn prepare_native_pictures(
        &mut self,
        prepared: &PreparedPresentation,
        measurement: &mut Measurement,
    ) -> Result<Vec<NativeDraw>, RenderError> {
        let [cw, ch] = self.cell;
        // Retained local grids are drawn over the root cells; a native draw never shows there.
        let excluded: Vec<[f32; 4]> = prepared
            .grid_fragments()
            .iter()
            .flat_map(|fragment| fragment.visible_clips())
            .map(|clip| {
                [
                    f32::from(clip.x) * cw,
                    f32::from(clip.y) * ch,
                    f32::from(clip.width) * cw,
                    f32::from(clip.height) * ch,
                ]
            })
            .collect();
        let mut draws = Vec::new();
        let mut runs = 0_usize;
        for (index, draw) in prepared
            .native_pictures()
            .iter()
            .take(crate::native::MAX_DRAWS)
            .enumerate()
        {
            let Some(quad) = crate::native::quad(draw, self.cell, &excluded) else {
                continue;
            };
            runs = runs.saturating_add(quad.runs.len());
            if runs > crate::native::MAX_RUNS {
                break;
            }
            let Some(texture) = self
                .gpu
                .picture_texture(draw, quad.texture_cell, quad.texture)
            else {
                continue;
            };
            if texture.fresh {
                self.gpu.begin_offscreen(texture.id)?;
                let drawn =
                    self.draw_picture_cells(draw.picture(), quad.texture, quad.scale, measurement);
                self.gpu.end_offscreen()?;
                drawn?;
            }
            draws.push(NativeDraw {
                index,
                image_boundary: draw.image_boundary(),
                bind: self.gpu.picture_bind(texture.id, quad.uv_map)?,
                runs: quad.runs,
            });
        }
        Ok(draws)
    }

    /// The picture's cells at `scale` times their natural size, into the picture texture
    /// being rendered (`texture` pixels): the same glyph rasters, atlas and quads as the cell
    /// grid, with glyphs rasterized at the scaled font size. Cells the picture replaces
    /// outright draw their background and glyph, cells it draws over only their glyph;
    /// transparent, restyled and blended cells stay transparent (the draw never shows there:
    /// they are hidden).
    fn draw_picture_cells(
        &mut self,
        picture: &bmux_tui::picture::Picture,
        texture: [u32; 2],
        scale: f32,
        measurement: &mut Measurement,
    ) -> Result<(), RenderError> {
        use bmux_tui::{geometry::Point, picture::PictureCellCoverage};
        let [cw, ch] = [self.cell[0] * scale, self.cell[1] * scale];
        let clip = [0.0, 0.0, texture[0] as f32, texture[1] as f32];
        let bounds = picture.bounds();
        let buffer = picture.buffer();
        let mut uploaded = HashMap::new();
        measurement.stage(Some(Stage::Text));
        for y in bounds.y..bounds.bottom() {
            for x in bounds.x..bounds.right() {
                let point = Point::new(x, y);
                let background = match picture.coverage_at(point) {
                    PictureCellCoverage::Opaque => true,
                    PictureCellCoverage::DrawnOver => false,
                    PictureCellCoverage::Transparent
                    | PictureCellCoverage::Restyled
                    | PictureCellCoverage::Dependent => continue,
                };
                let Some(cell) = buffer.get(point) else {
                    continue;
                };
                let px = f32::from(x - bounds.x) * cw;
                let py = f32::from(y - bounds.y) * ch;
                if background {
                    let (_, bg) = colors(
                        cell.style.fg,
                        cell.style.bg,
                        cell.style.modifiers,
                        &self.palette,
                    );
                    self.gpu.quad([px, py, cw, ch], None, bg, clip)?;
                }
                if cell.is_wide_continuation() || cell.style.modifiers.contains(Modifier::HIDDEN) {
                    continue;
                }
                let cell_width = cw * f32::from(cell.width());
                let Some(cell_clip) = intersect_clip([px, py, cell_width, ch], clip) else {
                    continue;
                };
                self.draw_cell_foreground(
                    cell,
                    [px, py, cell_width, ch],
                    scale,
                    cell_clip,
                    &mut uploaded,
                    measurement,
                )?;
            }
        }
        measurement.stage(None);
        Ok(())
    }

    /// The cells under the picture of each native draw along its edges, where its fallback
    /// replaced them (`NativePicture::underlays`), drawn over the root cells inside `clip`:
    /// the picture is drawn over them, so its edges show what lies under it.
    fn draw_underlays(
        &mut self,
        prepared: &PreparedPresentation,
        natives: &[NativeDraw],
        clip: [f32; 4],
        measurement: &mut Measurement,
    ) -> Result<(), RenderError> {
        let [cw, ch] = self.cell;
        let mut uploaded = HashMap::new();
        for native in natives {
            let Some(draw) = prepared.native_pictures().get(native.index) else {
                continue;
            };
            for run in draw.underlays() {
                for x in run.x..run.right() {
                    let Some(cell) = draw.under_cell(bmux_tui::geometry::Point::new(x, run.y))
                    else {
                        continue;
                    };
                    let rect = [f32::from(x) * cw, f32::from(run.y) * ch, cw, ch];
                    let Some(cell_clip) = intersect_clip(rect, clip) else {
                        continue;
                    };
                    let (_, bg) = colors(
                        cell.style.fg,
                        cell.style.bg,
                        cell.style.modifiers,
                        &self.palette,
                    );
                    self.gpu.quad(rect, None, bg, cell_clip)?;
                    if cell.style.modifiers.contains(Modifier::HIDDEN) {
                        continue;
                    }
                    self.draw_cell_foreground(
                        cell,
                        rect,
                        1.0,
                        cell_clip,
                        &mut uploaded,
                        measurement,
                    )?;
                }
            }
        }
        Ok(())
    }

    /// One cell's glyphs, underline and strike-through at `rect` (its pixel origin, width
    /// and height), `scale` times the window's font size, clipped to `clip`.
    fn draw_cell_foreground<'a>(
        &mut self,
        cell: bmux_tui::buffer::CellRef<'a>,
        rect: [f32; 4],
        scale: f32,
        clip: [f32; 4],
        uploaded: &mut HashMap<GlyphKey<'a>, [f32; 4]>,
        measurement: &mut Measurement,
    ) -> Result<(), RenderError> {
        self.draw_cell_foreground_in(cell, rect, scale, clip, uploaded, measurement, None)
    }

    /// [`Self::draw_cell_foreground`] in `color` instead of the cell's foreground when given
    /// (the text under a block cursor).
    #[allow(clippy::too_many_arguments)] // The drawing call's parameters and its color.
    fn draw_cell_foreground_in<'a>(
        &mut self,
        cell: bmux_tui::buffer::CellRef<'a>,
        rect: [f32; 4],
        scale: f32,
        clip: [f32; 4],
        uploaded: &mut HashMap<GlyphKey<'a>, [f32; 4]>,
        measurement: &mut Measurement,
        color: Option<[f32; 4]>,
    ) -> Result<(), RenderError> {
        let [x, y, cell_width, ch] = rect;
        let fg = color.unwrap_or_else(|| {
            colors(
                cell.style.fg,
                cell.style.bg,
                cell.style.modifiers,
                &self.palette,
            )
            .0
        });
        let style = TextStyle {
            bold: cell.style.modifiers.contains(Modifier::BOLD),
            italic: cell.style.modifiers.contains(Modifier::ITALIC),
        };
        let (baseline, phase) = crate::text::raster_origin([x, y + self.ascent * scale]);
        measurement.sample.text_cell_visits += 1;
        if measurement.sample.text_cell_visits > 1_000_000 {
            return Err(RenderError::Capacity("regional text work budget exhausted"));
        }
        let raster = self.text.rasterize_cell_phased(
            &cell.symbol,
            u16::from(cell.width()),
            style,
            self.options.font_size * self.options.scale_factor * scale,
            phase,
        )?;
        for (glyph_index, glyph) in raster.glyphs.iter().enumerate() {
            if glyph.width == 0 || glyph.height == 0 {
                continue;
            }
            let key = (
                cell.symbol.as_str(),
                cell.width(),
                style.bold,
                style.italic,
                phase,
                glyph_index,
            );
            let uv = if let Some(uv) = uploaded.get(&key) {
                *uv
            } else {
                let uv = match glyph.format {
                    BitmapFormat::Rgba => {
                        self.gpu
                            .upload_cached(glyph.width, glyph.height, &glyph.pixels)?
                    }
                    BitmapFormat::Mask => {
                        let (rgba, cache_hit) =
                            self.masks
                                .get_with_status(glyph.width, glyph.height, &glyph.pixels)?;
                        if cache_hit {
                            measurement.sample.glyph_rgba_cache_hits += 1;
                        } else {
                            measurement.sample.glyph_rgba_cache_misses += 1;
                        }
                        self.gpu.upload_cached(glyph.width, glyph.height, &rgba)?
                    }
                };
                uploaded.insert(key, uv);
                uv
            };
            let tint = if glyph.format == BitmapFormat::Rgba {
                [1.0; 4]
            } else {
                fg
            };
            self.gpu.quad(
                [
                    baseline[0] + glyph.x + glyph.left as f32,
                    baseline[1] + glyph.y - glyph.top as f32,
                    glyph.width as f32,
                    glyph.height as f32,
                ],
                Some(uv),
                tint,
                clip,
            )?;
        }
        if let Some(kind) = cell.style.modifiers.underline_kind() {
            let line = cell.style.underline_color.map_or(fg, |underline| {
                underline_color(underline, cell.style, &self.palette)
            });
            for rect in underline_rects(kind, [x, y, cell_width, ch], scale) {
                self.gpu.quad(rect, None, line, clip)?;
            }
        }
        if cell.style.modifiers.contains(Modifier::CROSSED_OUT) {
            self.gpu
                .quad([x, y + ch * 0.5, cell_width, scale], None, fg, clip)?;
        }
        Ok(())
    }

    /// One root image placement, deduplicating uploads by content within the frame.
    fn draw_root_image<'a>(
        &mut self,
        placement: &'a bmux_tui::image::ImagePlacement,
        cell: [f32; 2],
        screen: [f32; 4],
        uploaded: &mut HashMap<images::ContentKey<'a>, [f32; 4]>,
        measurement: &mut Measurement,
    ) -> Result<(), RenderError> {
        let Some((rect, clip)) = image_geometry(placement, [0.0; 2], cell, screen) else {
            return Ok(());
        };
        if self.draw_large_image(placement, rect, clip, measurement)? {
            return Ok(());
        }
        let Ok(key) = images::cache_key(&placement.payload) else {
            return self.gpu.quad(rect, None, IMAGE_PLACEHOLDER, clip);
        };
        let uv = match uploaded.entry(key) {
            std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let Ok((image, cache_hit)) = self.images.get_with_status(key) else {
                    return self.gpu.quad(rect, None, IMAGE_PLACEHOLDER, clip);
                };
                if cache_hit {
                    measurement.sample.image_cache_hits += 1;
                } else {
                    measurement.sample.image_cache_misses += 1;
                    measurement.sample.image_decode_count += 1;
                }
                if self
                    .gpu
                    .atlas_cannot_fit(image.width, image.height, &image.rgba)
                {
                    return self.gpu.quad(rect, None, IMAGE_PLACEHOLDER, clip);
                }
                let uv = self
                    .gpu
                    .upload_cached(image.width, image.height, &image.rgba)?;
                entry.insert(uv);
                uv
            }
        };
        self.gpu.quad(rect, Some(uv), [1.0; 4], clip)
    }

    /// Draw a large image from a texture of its own (see `gpu::streams_image`): at its own
    /// resolution, filtered, without passing through the atlas or the decoded-image cache, so
    /// a large image that changes every frame (a 3D view) costs one upload a frame. `false`
    /// when the image is small, or no texture is free this frame, and goes through the atlas.
    fn draw_large_image(
        &mut self,
        placement: &bmux_tui::image::ImagePlacement,
        rect: [f32; 4],
        clip: [f32; 4],
        measurement: &mut Measurement,
    ) -> Result<bool, RenderError> {
        let (bmux_tui::image::ImagePayload::Png { width, height, .. }
        | bmux_tui::image::ImagePayload::Pixels { width, height, .. }) = placement.payload;
        if !crate::gpu::streams_image(width, height) {
            return Ok(false);
        }
        let mut decoded = false;
        let bind = self
            .gpu
            .image_bind(&placement.payload, [width, height], rect, || {
                decoded = true;
                let (_, _, mut rgba) = images::decode(&placement.payload)?;
                images::premultiply(&mut rgba);
                Ok(rgba)
            });
        let bind = match bind {
            // A malformed or oversized image is shown as missing, not a failed frame. (A
            // failed decode leaves no texture claiming the payload.)
            Err(RenderError::Image(_) | RenderError::Capacity(_)) if decoded => {
                self.gpu.quad(rect, None, IMAGE_PLACEHOLDER, clip)?;
                return Ok(true);
            }
            bind => bind?,
        };
        let Some(bind) = bind else {
            return Ok(false);
        };
        if decoded {
            measurement.sample.image_cache_misses += 1;
            measurement.sample.image_decode_count += 1;
        } else {
            measurement.sample.image_cache_hits += 1;
        }
        self.gpu.use_picture(bind)?;
        self.gpu.quad(rect, None, [1.0; 4], clip)?;
        self.gpu.use_scene()?;
        Ok(true)
    }

    fn draw_region(
        &mut self,
        prepared: &PreparedPresentation,
        natives: &[NativeDraw],
        measurement: &mut Measurement,
        screen: [f32; 4],
    ) -> Result<(), RenderError> {
        let mut overlay_clip_budget = 1_000_000_usize;
        let [cw, ch] = self.cell;
        // Final compositor-winning clips exclude higher root chrome/overlays.
        // This iterator is output only, never an independent scene authority.
        let root = std::iter::once((
            prepared.buffer(),
            [0.0, 0.0],
            1.0_f32,
            screen,
            None,
            &[][..],
            None,
            &[][..],
        ));
        let fragments = prepared.grid_fragments().iter().flat_map(|fragment| {
            let transform = fragment.transform();
            let origin = transform.origin();
            fragment.visible_clips().iter().flat_map(move |clip| {
                let visible = [
                    f32::from(clip.x) * cw,
                    f32::from(clip.y) * ch,
                    f32::from(clip.width) * cw,
                    f32::from(clip.height) * ch,
                ];
                std::iter::once((
                    fragment.buffer(),
                    [f32::from(origin.x) * cw, f32::from(origin.y) * ch],
                    transform.scale() as f32,
                    visible,
                    fragment.cursor(),
                    fragment.images(),
                    None,
                    fragment.overlays(),
                ))
                .chain(fragment.overlays().iter().enumerate().filter_map(
                    move |(index, overlay)| {
                        let rect = overlay.clip();
                        let clip = intersect_clip(
                            visible,
                            [
                                f32::from(rect.x) * cw,
                                f32::from(rect.y) * ch,
                                f32::from(rect.width) * cw,
                                f32::from(rect.height) * ch,
                            ],
                        )?;
                        Some((
                            overlay.buffer(),
                            [0.0, 0.0],
                            1.0,
                            clip,
                            None,
                            &[][..],
                            Some(overlay.paint_background()),
                            &fragment.overlays()[index + 1..],
                        ))
                    },
                ))
            })
        });
        for (
            layer,
            (buffer, origin, scale, visible_clip, cursor, local_images, sparse_background, later),
        ) in root.chain(fragments).enumerate()
        {
            let Some(visible_clip) = intersect_clip(visible_clip, screen) else {
                continue;
            };
            let area = buffer.area();
            let [cw, ch] = [cw * scale, ch * scale];
            for index in visible_cell_indices(area, origin, [cw, ch], visible_clip) {
                let cell = &buffer.cells().at(index);
                let x = f32::from(area.x) + (index % usize::from(area.width)) as f32;
                let y = f32::from(area.y) + (index / usize::from(area.width)) as f32;
                if sparse_background == Some(false) {
                    continue;
                }
                let (_, bg) = colors(
                    cell.style.fg,
                    cell.style.bg,
                    cell.style.modifiers,
                    &self.palette,
                );
                self.gpu.quad(
                    [origin[0] + x * cw, origin[1] + y * ch, cw, ch],
                    None,
                    bg,
                    visible_clip,
                )?;
            }
            // Deduplicate repeated cells within the frame; GPU retention owns atlas lifetime.
            measurement.stage(Some(Stage::Text));
            let mut uploaded = HashMap::new();
            for index in visible_cell_indices(area, origin, [cw, ch], visible_clip) {
                let cell = &buffer.cells().at(index);
                if cell.is_wide_continuation() || cell.style.modifiers.contains(Modifier::HIDDEN) {
                    continue;
                }
                let x =
                    origin[0] + (f32::from(area.x) + (index % usize::from(area.width)) as f32) * cw;
                let y =
                    origin[1] + (f32::from(area.y) + (index / usize::from(area.width)) as f32) * ch;
                let cell_width = cw * f32::from(cell.width());
                let Some(clip) = intersect_clip([x, y, cell_width, ch], visible_clip) else {
                    continue;
                };
                // The empty-overlay (including uniform-root) path allocates no
                // clip vector and keeps its original single raster pass.
                let uncovered = if later.is_empty() {
                    Vec::new()
                } else {
                    uncovered_overlay_clips(clip, later, self.cell, &mut overlay_clip_budget)?
                };
                for clip in later
                    .is_empty()
                    .then_some(clip)
                    .into_iter()
                    .chain(uncovered)
                {
                    self.draw_cell_foreground(
                        *cell,
                        [x, y, cell_width, ch],
                        scale,
                        clip,
                        &mut uploaded,
                        measurement,
                    )?;
                }
            }
            if layer == 0 && !natives.is_empty() {
                // The root's cells, before any retained local grid is drawn over them.
                self.draw_underlays(prepared, natives, visible_clip, measurement)?;
            }
            measurement.stage(Some(Stage::Image));
            for placement in local_images {
                self.draw_image(placement, origin, [cw, ch], visible_clip, measurement)?;
            }
            if let Some(cursor) = cursor.filter(|cursor| cursor.visible) {
                let clips = uncovered_overlay_clips(
                    visible_clip,
                    later,
                    self.cell,
                    &mut overlay_clip_budget,
                )?;
                let cell = buffer.get(cursor.position);
                let width = cell.map_or(1, |cell| cell.width().max(1));
                let rect = [
                    origin[0] + f32::from(cursor.position.x) * cw,
                    origin[1] + f32::from(cursor.position.y) * ch,
                    cw * f32::from(width),
                    ch,
                ];
                let mut uploaded = HashMap::new();
                self.draw_cursor(
                    cursor,
                    cell,
                    rect,
                    scale,
                    &clips,
                    &mut uploaded,
                    measurement,
                )?;
            }
        }
        measurement.stage(Some(Stage::Image));
        // Borrowed full-content keys deduplicate placements even when a decoded image
        // exceeds the retention budget. No payload or decoded pixels are retained here.
        let mut uploaded_images = HashMap::new();
        if natives.is_empty() {
            for placement in prepared.image_scene().placements() {
                self.draw_root_image(
                    placement,
                    [cw, ch],
                    screen,
                    &mut uploaded_images,
                    measurement,
                )?;
            }
        } else {
            // Each native draw sits above the images contributed before it and below the rest;
            // images keep their order among themselves.
            let placements: Vec<_> = prepared.image_scene().placements().collect();
            let mut drawn = vec![false; placements.len()];
            for native in natives {
                for (placement, drawn) in placements.iter().zip(drawn.iter_mut()) {
                    if !*drawn
                        && crate::native::image_below(
                            prepared,
                            &placement.key,
                            native.image_boundary,
                        )
                    {
                        *drawn = true;
                        self.draw_root_image(
                            placement,
                            [cw, ch],
                            screen,
                            &mut uploaded_images,
                            measurement,
                        )?;
                    }
                }
                self.gpu.use_picture(native.bind)?;
                for run in &native.runs {
                    self.gpu.quad(*run, None, [1.0; 4], screen)?;
                }
                self.gpu.use_scene()?;
            }
            for (placement, drawn) in placements.iter().zip(&drawn) {
                if !*drawn {
                    self.draw_root_image(
                        placement,
                        [cw, ch],
                        screen,
                        &mut uploaded_images,
                        measurement,
                    )?;
                }
            }
        }
        measurement.stage(None);
        if let Some(cursor) = prepared.cursor().filter(|cursor| cursor.visible) {
            let cell = prepared.buffer().get(cursor.position);
            let width = cell.map_or(1, |cell| cell.width().max(1));
            let rect = [
                f32::from(cursor.position.x) * cw,
                f32::from(cursor.position.y) * ch,
                cw * f32::from(width),
                ch,
            ];
            let mut uploaded = HashMap::new();
            self.draw_cursor(
                cursor,
                cell,
                rect,
                1.0,
                &[screen],
                &mut uploaded,
                measurement,
            )?;
        }
        Ok(())
    }
}
/// One native draw of the frame: its shown pixel runs, the bind group drawing its picture,
/// its image boundary, and its index in the prepared frame's native pictures.
struct NativeDraw {
    index: usize,
    image_boundary: usize,
    bind: usize,
    runs: Vec<[f32; 4]>,
}

/// Glyph upload deduplication within one buffer: symbol, width, bold, italic, phase, glyph.
type GlyphKey<'a> = (&'a str, u8, bool, bool, [u8; 2], usize);

/// Subtract later original replacement spans from foreground/cursor paint only.
/// Backgrounds and images remain underneath transparent foregrounds.
fn uncovered_overlay_clips(
    clip: [f32; 4],
    overlays: &[bmux_tui::presentation::PreparedGridOverlay],
    cell: [f32; 2],
    budget: &mut usize,
) -> Result<Vec<[f32; 4]>, RenderError> {
    let mut clips = vec![clip];
    for overlay in overlays {
        let rect = overlay.clip();
        let cut = [
            f32::from(rect.x) * cell[0],
            f32::from(rect.y) * cell[1],
            f32::from(rect.width) * cell[0],
            f32::from(rect.height) * cell[1],
        ];
        let mut next = Vec::new();
        for rect in clips {
            *budget = budget
                .checked_sub(1)
                .ok_or(RenderError::Capacity("overlay clip work exhausted"))?;
            if let Some(hit) = intersect_clip(rect, cut) {
                for piece in [
                    [rect[0], rect[1], rect[2], hit[1] - rect[1]],
                    [
                        rect[0],
                        hit[1] + hit[3],
                        rect[2],
                        rect[1] + rect[3] - hit[1] - hit[3],
                    ],
                    [rect[0], hit[1], hit[0] - rect[0], hit[3]],
                    [
                        hit[0] + hit[2],
                        hit[1],
                        rect[0] + rect[2] - hit[0] - hit[2],
                        hit[3],
                    ],
                ] {
                    if piece[2] > 0.0 && piece[3] > 0.0 {
                        next.push(piece);
                    }
                }
            } else {
                next.push(rect);
            }
            if next.len() > 4096 {
                return Err(RenderError::Capacity("overlay clip count exhausted"));
            }
        }
        clips = next;
    }
    Ok(clips)
}

fn validate_fragment_raster_size(base: f32, scale: f32) -> Result<f32, RenderError> {
    let effective = base * scale;
    if !effective.is_finite()
        || !(crate::text::MIN_RASTER_PIXEL_SIZE..=crate::text::MAX_RASTER_PIXEL_SIZE)
            .contains(&effective)
    {
        return Err(RenderError::Text(crate::text::TextError::InvalidPixelSize));
    }
    Ok(effective)
}

fn image_geometry(
    placement: &bmux_tui::image::ImagePlacement,
    origin: [f32; 2],
    cell: [f32; 2],
    winning_clip: [f32; 4],
) -> Option<([f32; 4], [f32; 4])> {
    let fitted = placement.pixel_rect(f64::from(cell[0]), f64::from(cell[1]));
    let rect = [
        origin[0] + fitted.x as f32,
        origin[1] + fitted.y as f32,
        fitted.width as f32,
        fitted.height as f32,
    ];
    let local_clip = placement.clip.intersection(placement.destination);
    let clip = intersect_clip(
        [
            origin[0] + f32::from(local_clip.x) * cell[0],
            origin[1] + f32::from(local_clip.y) * cell[1],
            f32::from(local_clip.width) * cell[0],
            f32::from(local_clip.height) * cell[1],
        ],
        winning_clip,
    )?;
    intersect_clip(rect, clip)?;
    Some((rect, clip))
}

// Include a possible wide leader immediately left of the pixel cover.
fn visible_cell_indices(
    area: bmux_tui::geometry::Rect,
    origin: [f32; 2],
    cell: [f32; 2],
    clip: [f32; 4],
) -> impl Iterator<Item = usize> {
    let left = (((clip[0] - origin[0]) / cell[0]).floor() - f32::from(area.x)).max(0.0) as usize;
    let right =
        (((clip[0] + clip[2] - origin[0]) / cell[0]).ceil() - f32::from(area.x)).max(0.0) as usize;
    let top = (((clip[1] - origin[1]) / cell[1]).floor() - f32::from(area.y)).max(0.0) as usize;
    let bottom =
        (((clip[1] + clip[3] - origin[1]) / cell[1]).ceil() - f32::from(area.y)).max(0.0) as usize;
    let width = usize::from(area.width);
    (top.min(usize::from(area.height))..bottom.min(usize::from(area.height))).flat_map(move |row| {
        (left.saturating_sub(1).min(width)..right.min(width)).map(move |col| row * width + col)
    })
}

fn intersect_clip(a: [f32; 4], b: [f32; 4]) -> Option<[f32; 4]> {
    let x = a[0].max(b[0]);
    let y = a[1].max(b[1]);
    let right = (a[0] + a[2]).min(b[0] + b[2]);
    let bottom = (a[1] + a[3]).min(b[1] + b[3]);
    (right > x && bottom > y).then_some([x, y, right - x, bottom - y])
}

/// The quads drawing an underline of `kind` under the cell at `[x, y, width, height]`, lines
/// `scale` thick. Dots, dashes and waves are laid out from the screen's left edge, so they run
/// on unbroken from cell to cell.
fn underline_rects(kind: UnderlineKind, cell: [f32; 4], scale: f32) -> Vec<[f32; 4]> {
    let [x, y, width, height] = cell;
    let thickness = scale.max(1.0);
    let base = y + height - 2.0 * scale;
    // Repeating patterns: each piece `on` wide, every `period`, from the screen's left edge.
    let pattern = |on: f32, period: f32, top: f32| -> Vec<[f32; 4]> {
        let mut rects = Vec::new();
        let mut start = (x / period).floor() * period;
        while start < x + width {
            let left = start.max(x);
            let right = (start + on).min(x + width);
            if right > left {
                rects.push([left, top, right - left, thickness]);
            }
            start += period;
        }
        rects
    };
    match kind {
        UnderlineKind::Single => vec![[x, base, width, thickness]],
        UnderlineKind::Double => vec![
            [x, base, width, thickness],
            [x, base - 2.0 * thickness, width, thickness],
        ],
        UnderlineKind::Dotted => pattern(thickness, 2.0 * thickness, base),
        UnderlineKind::Dashed => pattern(3.0 * thickness, 5.0 * thickness, base),
        UnderlineKind::Curly => {
            // A zigzag (a triangle wave, no platform math) one thickness wide per step, two
            // thicknesses high, rising and falling over eight thicknesses.
            let amplitude = thickness;
            let period = 8.0 * thickness;
            let mut rects = Vec::new();
            let mut step = (x / thickness).floor() * thickness;
            while step < x + width {
                let phase = (step / period).fract().abs();
                let wave = if phase < 0.5 {
                    phase * 4.0 - 1.0
                } else {
                    3.0 - phase * 4.0
                };
                let left = step.max(x);
                let right = (step + thickness).min(x + width);
                if right > left {
                    rects.push([left, base - amplitude * wave, right - left, thickness]);
                }
                step += thickness;
            }
            rects
        }
    }
}

/// A cursor shape as drawn, the configured default resolved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DrawnCursor {
    Block,
    Underline,
    Bar,
}

/// An underline color as drawn: as the foreground would be, dimmed with it.
fn underline_color(
    color: Color,
    style: bmux_tui::style::Style,
    palette: &crate::palette::TerminalPalette,
) -> [f32; 4] {
    let mut rgba = self::color(color, palette.foreground, palette);
    if style.modifiers.contains(Modifier::DIM) {
        for value in &mut rgba[..3] {
            *value *= 0.5;
        }
    }
    rgba
}

fn colors(
    fg: Option<Color>,
    bg: Option<Color>,
    modifiers: Modifier,
    palette: &crate::palette::TerminalPalette,
) -> ([f32; 4], [f32; 4]) {
    let mut fg = color(fg.unwrap_or_default(), palette.foreground, palette);
    let mut bg = color(bg.unwrap_or_default(), palette.background, palette);
    if modifiers.contains(Modifier::REVERSED) {
        std::mem::swap(&mut fg, &mut bg);
    }
    if modifiers.contains(Modifier::DIM) {
        for value in &mut fg[..3] {
            *value *= 0.5;
        }
    }
    (fg, bg)
}
fn color(color: Color, default: [u8; 3], palette: &crate::palette::TerminalPalette) -> [f32; 4] {
    linear(palette.rgb(color, default))
}

/// An sRGB color as the vertex color an sRGB framebuffer takes: linear.
fn linear(rgb: [u8; 3]) -> [f32; 4] {
    let linear = |v: u8| {
        let v = f32::from(v) / 255.0;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    [linear(rgb[0]), linear(rgb[1]), linear(rgb[2]), 1.0]
}
#[cfg(test)]
mod tests {
    use super::*;

    /// Every underline style stays inside its cell, and styled ones are broken up as drawn: two
    /// lines, a dot every two pixels, dashes, a wave across rows.
    #[test]
    fn underline_styles_lay_out_inside_the_cell() {
        let cell = [16.0, 20.0, 8.0, 16.0];
        let inside = |rects: &[[f32; 4]]| {
            rects.iter().all(|[x, y, w, h]| {
                *x >= 16.0 && x + w <= 24.0 + f32::EPSILON && *y >= 20.0 && y + h <= 36.0
            })
        };
        let single = underline_rects(UnderlineKind::Single, cell, 1.0);
        assert_eq!(single, [[16.0, 34.0, 8.0, 1.0]]);
        let double = underline_rects(UnderlineKind::Double, cell, 1.0);
        assert_eq!(double.len(), 2);
        let dotted = underline_rects(UnderlineKind::Dotted, cell, 1.0);
        assert_eq!(dotted.len(), 4);
        let dashed = underline_rects(UnderlineKind::Dashed, cell, 1.0);
        assert!(dashed.len() >= 2 && dashed.iter().any(|rect| rect[2] > 1.0));
        let curly = underline_rects(UnderlineKind::Curly, cell, 1.0);
        assert_eq!(curly.len(), 8);
        let rows: std::collections::BTreeSet<_> =
            curly.iter().map(|rect| rect[1].to_bits()).collect();
        assert!(rows.len() > 2, "{curly:?}");
        for rects in [single, double, dotted, dashed, curly] {
            assert!(inside(&rects), "{rects:?}");
        }
    }
    #[test]
    fn local_image_fit_and_fractional_overlay_clipping_share_metrics() {
        use bmux_tui::image::{
            ImageFit, ImageKey, ImageLifecycle, ImagePayload, ImagePixelFormat, ImagePlacement,
        };
        let placement = ImagePlacement {
            key: ImageKey::new("local"),
            payload: ImagePayload::Pixels {
                bytes: vec![255; 16].into(),
                width: 2,
                height: 2,
                format: ImagePixelFormat::Rgba8,
            },
            destination: bmux_tui::geometry::Rect::new(0, 0, 4, 2),
            allocation: None,
            clip: bmux_tui::geometry::Rect::new(0, 0, 4, 2),
            fit: ImageFit::Contain,
            lifecycle: ImageLifecycle::Frame,
            z: 0,
        };
        for scale in [0.875_f32, 1.375] {
            let cell = [8.0 * scale, 16.0 * scale];
            let (rect, clip) =
                image_geometry(&placement, [16.0, 32.0], cell, [16.0, 32.0, 100.0, 10.0]).unwrap();
            assert_eq!(rect, [16.0, 32.0, 32.0 * scale, 32.0 * scale]);
            assert_eq!(clip[3], 10.0);
            assert_eq!(clip[0], rect[0]);
            assert!(image_geometry(&placement, [16.0, 32.0], cell, [0.0, 0.0, 1.0, 1.0]).is_none());
        }
        assert_eq!(validate_fragment_raster_size(128.0, 2.0).unwrap(), 256.0);
        assert!(validate_fragment_raster_size(128.0, 2.001).is_err());
        assert!(validate_fragment_raster_size(16.0, f32::NAN).is_err());
    }

    #[test]
    fn transparent_replacement_removes_lower_glyph_not_background_or_image() {
        use bmux_tui::{buffer::Buffer, geometry::Rect, presentation::PreparedGridOverlay};
        use std::sync::Arc;
        let overlay = PreparedGridOverlay::new(
            Arc::new(Buffer::empty(Rect::new(1, 0, 1, 1))),
            Rect::new(1, 0, 1, 1),
            false,
        )
        .unwrap();
        assert!(!overlay.paint_background());
        assert!(
            uncovered_overlay_clips(
                [0.0, 0.0, 30.0, 20.0],
                std::slice::from_ref(&overlay),
                [10.0, 20.0],
                &mut 0
            )
            .is_err()
        );
        let clips = uncovered_overlay_clips(
            [0.0, 0.0, 30.0, 20.0],
            &[overlay],
            [10.0, 20.0],
            &mut 1_000_000,
        )
        .unwrap();
        // The same subtraction is used for the local cursor; local images are
        // deliberately not subtracted, so their pixels show behind sparse text.
        assert_eq!(clips, vec![[0.0, 0.0, 10.0, 20.0], [20.0, 0.0, 10.0, 20.0]]);
    }

    #[test]
    fn original_spans_obey_canonical_later_wins_and_fractional_wide_clip() {
        use bmux_tui::{buffer::Buffer, geometry::Rect, presentation::PreparedGridOverlay};
        use std::sync::Arc;
        let overlays = [Rect::new(1, 0, 1, 1), Rect::new(2, 0, 1, 1)].map(|rect| {
            PreparedGridOverlay::new(Arc::new(Buffer::empty(rect)), rect, false).unwrap()
        });
        let clips = uncovered_overlay_clips(
            [5.0, 0.0, 30.0, 20.0],
            &overlays,
            [10.0, 20.0],
            &mut 1_000_000,
        )
        .unwrap();
        assert_eq!(clips, vec![[5.0, 0.0, 5.0, 20.0], [30.0, 0.0, 5.0, 20.0]]);
        assert!(
            uncovered_overlay_clips(
                [10.0, 0.0, 10.0, 20.0],
                &overlays,
                [10.0, 20.0],
                &mut 1_000_000
            )
            .unwrap()
            .is_empty()
        );
    }

    #[test]
    fn fragment_clip_excludes_overlay_and_bounds_wide_cells() {
        assert_eq!(
            intersect_clip([0.0, 0.0, 20.0, 10.0], [5.0, 0.0, 5.0, 10.0]),
            Some([5.0, 0.0, 5.0, 10.0])
        );
        assert_eq!(
            intersect_clip([0.0, 0.0, 5.0, 10.0], [5.0, 0.0, 5.0, 10.0]),
            None
        );
    }
    #[test]
    fn indexed_endpoints_and_reverse_are_exact() {
        let palette = crate::palette::TerminalPalette::default();
        assert_eq!(
            color(Color::Indexed(16), [1; 3], &palette),
            [0.0, 0.0, 0.0, 1.0]
        );
        assert_eq!(color(Color::Indexed(231), [1; 3], &palette), [1.0; 4]);
        let normal = colors(
            Some(Color::Red),
            Some(Color::Blue),
            Modifier::EMPTY,
            &palette,
        );
        let reverse = colors(
            Some(Color::Red),
            Some(Color::Blue),
            Modifier::REVERSED,
            &palette,
        );
        assert_eq!(normal, (reverse.1, reverse.0));
    }
}

#[cfg(test)]
#[path = "native_render_tests.rs"]
pub(crate) mod native_render_tests;
