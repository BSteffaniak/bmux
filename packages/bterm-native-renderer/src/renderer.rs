//! Retained presentation projection into physical quads, not a second layout engine.
use crate::SurfaceTarget;
use crate::{
    TerminalPalette,
    damage::DamageTracker,
    gpu::{Bitmap, Gpu},
    grid::Grid,
    images::{self, Alpha, Pixels},
    layers::LayerDraw,
    text::{
        BitmapFormat, CellLayout, RendererGeometry, RendererTypography, TextRasterizer, TextStyle,
    },
};
use bmux_frontend_runtime::geometry::PhysicalSize;
use bmux_render_policy::AdapterRequest;
use bmux_render_shaders::Layer;
use bmux_tui::{
    image::ImagePayload,
    presentation::PreparedPresentation,
    style::{Color, Modifier, Style, UnderlineKind},
};

#[path = "raster_cache.rs"]
pub(crate) mod raster_cache;

#[path = "telemetry.rs"]
pub(crate) mod telemetry;
pub use telemetry::{FrameTelemetry, TelemetrySummary};
use telemetry::{Measurement, Stage, Telemetry};

/// Window-local raster and framebuffer configuration. Sizes are physical except font_size.
#[derive(Clone, Debug)]
pub struct RendererOptions {
    pub size: PhysicalSize,
    /// Font size in logical pixels.
    pub font_size: f32,
    pub scale_factor: f32,
    /// Which GPU to draw with. By default what the environment asks for
    /// (`WGPU_ADAPTER_NAME`, `BMUX_RENDER_ADAPTER`, ...); a program with settings passes
    /// `bmux_render_policy::gpu_request` of them.
    pub gpu: AdapterRequest,
    /// Where compiled pipelines are kept for the next start. With it, those that only pictures
    /// and images need are compiled on another thread after the first frame; without it, by
    /// default, within the first frame that needs them.
    pub pipeline_cache: Option<std::path::PathBuf>,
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
            gpu: crate::device::environment_request(),
            pipeline_cache: None,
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
    /// Whether the window got a new picture: not where the output looks as the last one did.
    pub drawn: bool,
    /// Successful attempt diagnostics only; not scene-commit authority.
    pub telemetry: Option<FrameTelemetry>,
}
/// Explicit failures never produce a successful output report.
#[derive(Debug, switchy_error_derive::Error)]
pub enum RenderError {
    #[error("native device: {0}")]
    Device(String),
    /// No GPU can be had now. After the wait, when there is one, asking again may give one.
    #[error("no GPU: {0}")]
    Unavailable(String, Option<std::time::Duration>),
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
    /// The window system gives nothing to draw on while nobody can see the window. Nothing is
    /// wrong with the renderer: draw again once the window is seen.
    #[error("window cannot be seen")]
    Covered,
}
/// What an image that cannot be drawn (malformed, beyond the size limits, or with no room
/// left in this frame's atlas) shows instead: a dim translucent box, so the frame still draws.
const IMAGE_PLACEHOLDER: [f32; 4] = [0.25, 0.25, 0.25, 0.6];

/// Window-owned GPU resources and reconstructible raster caches. Drop releases both.
pub struct NativeRenderer {
    gpu: Gpu,
    text: TextRasterizer,
    images: images::ImageStore,
    options: RendererOptions,
    typography: RendererTypography,
    cell: [f32; 2],
    ascent: f32,
    damage: DamageTracker,
    telemetry: Option<Box<Telemetry>>,
    /// A translucent color laid over everything drawn while set: the visual bell.
    flash: Option<[f32; 4]>,
    /// The colors cells name by palette index or leave as the default: `own_palette` with the
    /// frame's colors in place of it.
    palette: TerminalPalette,
    /// The palette the window was given.
    own_palette: TerminalPalette,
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
    /// A renderer for a program's own winit window, telling the window of each frame that
    /// really goes to it. The program must not call `pre_present_notify` itself: see
    /// [`Self::set_before_present`], which this has done already.
    ///
    /// # Errors
    /// As [`Self::new`].
    #[cfg(feature = "winit")]
    pub async fn for_window(
        window: std::sync::Arc<winit::window::Window>,
        options: RendererOptions,
    ) -> Result<Self, RenderError> {
        let mut renderer = Self::new(window.clone(), options).await?;
        renderer.set_before_present(move || window.pre_present_notify());
        Ok(renderer)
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
        Self::with_typography(target, options, typography, policy).await
    }
    /// As [`Self::with_present_policy`], drawing text as `typography` says from the start (its
    /// font size counts, not that of `options`), so its fonts are found once.
    ///
    /// # Errors
    /// No usable adapter, device, surface format or font, or an invalid typography.
    pub async fn with_typography(
        target: SurfaceTarget,
        mut options: RendererOptions,
        typography: RendererTypography,
        policy: PresentPolicy,
    ) -> Result<Self, RenderError> {
        options.font_size = typography.font_size;
        let text = TextRasterizer::with_typography(&typography)?;
        let geometry = RendererGeometry::resolve(&text, &typography, options.scale_factor)?;
        let gpu = Gpu::new(
            target,
            options.size,
            (&options.gpu, options.pipeline_cache.as_deref()),
            policy,
        )?;
        Ok(Self::assemble(gpu, text, options, typography, geometry))
    }

    fn assemble(
        gpu: Gpu,
        text: TextRasterizer,
        options: RendererOptions,
        typography: RendererTypography,
        geometry: RendererGeometry,
    ) -> Self {
        let mut renderer = Self {
            gpu,
            text,
            images: images::ImageStore::default(),
            options,
            typography,
            cell: geometry.cell_size,
            ascent: geometry.baseline,
            damage: DamageTracker::default(),
            telemetry: None,
            flash: None,
            palette: TerminalPalette::default(),
            own_palette: TerminalPalette::default(),
            cursor_options: crate::palette::CursorOptions::default(),
            focused: true,
            blink_on: true,
        };
        renderer.fit_text();
        renderer
    }

    /// Size the glyph cache for what the window shows at its cell size.
    fn fit_text(&mut self) {
        let pixels = f64::from(self.options.size.width) * f64::from(self.options.size.height);
        let cells = pixels / (f64::from(self.cell[0]) * f64::from(self.cell[1]));
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Bounded inside.
        self.text.fit_window(cells as usize, pixels as usize);
    }
    /// What this renderer draws besides cells: every projected picture, perspective
    /// included ([`crate::PICTURE_CAPABILITIES`]), and layers of its own GPU context
    /// ([`bmux_tui::gpu_layer`]), which another renderer does not have: ask again after making
    /// one. Whoever prepares this renderer's frames
    /// hands it to the frame authority
    /// (`PresentationState::set_picture_capabilities`, or the attachment's
    /// `NativeAttachHost::set_picture_capabilities`).
    #[must_use]
    pub fn picture_capabilities(&self) -> bmux_tui::native_picture::PictureCapabilities {
        use bmux_tui::capabilities::{DisplayCapabilities, TerminalGraphics};
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // A cell is small.
        let cell = self.cell.map(|side| (side.round() as u16).max(1));
        let graphics = TerminalGraphics {
            presenter: true,
            cell: Some(cell),
            ..TerminalGraphics::default()
        };
        crate::PICTURE_CAPABILITIES
            .with_shared_gpu(crate::layers::token(self.gpu.context()))
            .with_display(Some(DisplayCapabilities::TRUE_COLOR.graphics(graphics)))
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
        let gpu = Gpu::offscreen(
            options.size,
            (&options.gpu, options.pipeline_cache.as_deref()),
        )?;
        Ok(Self::assemble(gpu, text, options, typography, geometry))
    }

    /// Frames submitted for output so far, for tests.
    #[cfg(test)]
    pub(crate) const fn presented_frames(&self) -> u64 {
        self.gpu.presented
    }

    /// The GPU context it draws with, which whoever makes layers for it draws with too.
    #[must_use]
    pub const fn context(&self) -> &bmux_gpu::GpuContext {
        self.gpu.context()
    }

    /// Whether the GPU is being asked for its times, for tests.
    #[cfg(test)]
    pub(crate) const fn times_the_gpu(&self) -> bool {
        self.gpu.times_itself()
    }

    /// How many quad runs the last frame split into, for tests.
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
    /// The layout of this renderer's cells, to work out another without the renderer.
    #[must_use]
    pub fn cell_layout(&self) -> CellLayout {
        CellLayout::of(&self.text, self.typography.clone(), self.geometry())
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
            self.set_output_scale(1.0);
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
        self.gpu.clear_glyphs();
        self.set_output_scale(1.0);
        self.fit_text();
        Ok(())
    }
    /// Show the drawn output at `scale` times its size, about the window's top left corner and
    /// filtered, from the next [`Self::present_exposure`] or [`Self::present_shared`] on: how
    /// a zoom moves until it settles, at the cost of one copy a frame, without drawing or
    /// laying anything out. New typography returns it to one, shown with the next output.
    pub fn set_output_scale(&mut self, scale: f32) {
        if scale.is_finite() && scale > 0.0 {
            self.gpu
                .set_output_scale(scale, linear(self.palette.background));
        }
    }
    /// See [`Self::set_output_scale`].
    pub const fn output_scale(&self) -> f32 {
        self.gpu.output_scale()
    }
    /// The size cells are shown at: [`Self::cell_size`] at the output scale.
    pub fn shown_cell_size(&self) -> [f32; 2] {
        self.cell.map(|side| side * self.gpu.output_scale())
    }
    /// Lay `label` over what the window shows, or nothing, from the next
    /// [`Self::present_exposure`] or [`Self::present_shared`] on. Its letters have a size of
    /// their own, whatever the zoom. Returns where it lies (left, top, width and height in
    /// pixels) and whether that has yet to be presented.
    ///
    /// # Errors
    /// The font has no letters of that size.
    pub fn set_label(
        &mut self,
        label: Option<&crate::Label>,
    ) -> Result<(Option<[f32; 4]>, bool), RenderError> {
        const LETTERS: f32 = 15.0;
        // The colors of the program shown, the other way around: seen on any of them.
        let colors = [self.palette.foreground, self.palette.background];
        let look = (LETTERS * self.options.scale_factor, colors);
        Ok(self.gpu.set_label(&mut self.text, label, look)?)
    }
    /// The most cells one frame of this device can draw.
    pub fn most_cells(&self) -> usize {
        self.gpu.most_cells()
    }
    /// Give back GPU memory only recent frames needed (textures of images no longer
    /// shown, and the one scrolled rows pass through) once unused for some seconds. Returns
    /// when to call again, if anything is still held: no frame may come to do it.
    pub fn release_idle(&mut self, now: std::time::Instant) -> Option<std::time::Instant> {
        self.gpu.release_idle(now)
    }
    /// Decode and upload images that take a while (PNGs, and raw pixels of more than 16 MiB as
    /// RGBA) on other threads from now on instead of within
    /// the frame. Until one is there, its place shows what it showed before, or a placeholder.
    /// `wake` then runs on another thread. It should only cause [`Self::present_exposure`] or
    /// [`Self::present_shared`] to be called soon, which shows the image. It may run once more
    /// after the renderer is dropped, which cancels all decoding and does not wait for it.
    pub fn decode_images_in_background(&mut self, wake: impl Fn() + Send + Sync + 'static) {
        self.images
            .decode_in_background(self.gpu.uploads(), std::sync::Arc::new(wake));
    }
    /// Whether presenting the output last shown again would show images it lacked.
    #[must_use]
    pub fn images_ready(&self) -> bool {
        self.images.is_ready()
    }
    pub fn resize(&mut self, size: PhysicalSize) {
        self.options.size = size;
        self.gpu.resize(size);
        self.damage.invalidate();
        self.fit_text();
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
    /// Whether the surface replaces frames that are presented faster than the display shows
    /// them, so that drawing more than one per refresh is wasted. Otherwise presenting waits
    /// for the display, or tears as asked ([`PresentPolicy::Immediate`]).
    #[must_use]
    pub fn replaces_frames(&self) -> bool {
        self.gpu.replaces_frames()
    }
    /// Have `notify` run right before each frame goes to the window, on the presenting thread:
    /// the window system may want to know (winit's `pre_present_notify`).
    ///
    /// Do not call winit's `pre_present_notify` around [`Self::present_shared`] instead. A frame
    /// that changes nothing is not presented, and on Wayland winit then waits for an answer the
    /// compositor never gives: it asks for no further redraw, and the window stands still.
    pub fn set_before_present(&mut self, notify: impl Fn() + Send + Sync + 'static) {
        self.gpu.set_before_present(Box::new(notify));
    }
    /// Bytes of compiled pipelines this start had from an earlier one: 0 for a cold start, or on
    /// a GPU that keeps none ([`RendererOptions::pipeline_cache`]).
    #[must_use]
    pub fn cached_pipeline_bytes(&self) -> usize {
        self.gpu.cached_pipeline_bytes()
    }
    /// What it draws with, as `key=value` fields for logs and telemetry: the adapter, its kind,
    /// API and driver, and the CPU's SIMD level.
    #[must_use]
    pub fn adapter_summary(&self) -> String {
        crate::device::summary(self.gpu.context())
    }
    /// How many surfaces' layers the window holds, for tests: one, this renderer's.
    #[cfg(target_os = "macos")]
    #[doc(hidden)]
    #[must_use]
    pub fn layers_in_window(&self) -> Option<usize> {
        self.gpu.layers_in_window()
    }
    /// Whether the processor does the GPU's work.
    #[must_use]
    pub fn draws_on_processor(&self) -> bool {
        self.gpu.context().kind() == bmux_render_policy::AdapterKind::Software
    }
    /// What went wrong choosing the adapter: ones that failed before it, and software
    /// rendering nobody asked for.
    #[must_use]
    pub fn adapter_warnings(&self) -> &[String] {
        self.gpu.context().warnings()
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
        self.draw_in(self.own_palette.with_defaults(prepared.default_colors()));
        let arrivals = self.images.begin(&prepared);
        let images = &self.images;
        self.gpu
            .note_images_on_screen(|payload| images.on_screen(payload));
        for cells in arrivals.cells {
            self.damage.force_cells(cells, self.cell);
        }
        if arrivals.in_grid {
            self.damage.invalidate();
        }
        let mut result = self.present_watched(&prepared, &mut measurement, exposure);
        // A frame that found an atlas full of other frames' bitmaps has scheduled its reset:
        // draw the same changes again at once against the empty atlas, rather than failing.
        if result.is_err() && self.gpu.atlas_evictable() {
            measurement = Measurement::new(enabled);
            measurement.sample.atlas_resets = u64::from(enabled);
            self.gpu.begin_telemetry(enabled);
            result = self.present_watched(&prepared, &mut measurement, exposure);
        }
        if result.is_err() {
            self.damage.invalidate();
            // What was recorded may never have been submitted.
            if let Some(graph) = self.shader_graph_mut() {
                graph.invalidate();
            }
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
        if !self.images.finish(result.is_ok()) {
            self.damage.invalidate();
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

    /// Draw these shaders over the output from the next present on, or none. A device that
    /// cannot draw shaders leaves them out.
    pub fn set_shaders(&mut self, scene: Option<crate::ShaderScene>) {
        if self.gpu.set_shaders(scene) {
            self.damage.invalidate();
        }
    }

    /// What draws the shaders, for what they cost. `None` while there are none.
    #[must_use]
    pub fn shader_graph(&self) -> Option<&bmux_shader_graph::Graph> {
        self.gpu.shaders().map(|shaders| &shaders.graph)
    }

    pub fn shader_graph_mut(&mut self) -> Option<&mut bmux_shader_graph::Graph> {
        self.gpu.shaders_mut().map(|shaders| &mut shaders.graph)
    }

    /// Start the thread that builds shaders for this renderer. It calls `built` after each.
    ///
    /// # Errors
    /// The system gives no thread.
    pub fn shader_compiler(
        &self,
        built: impl Fn() + Send + 'static,
    ) -> std::io::Result<bmux_shader_graph::Compiler> {
        self.gpu.shader_compiler(built)
    }

    /// The window's picture as shown, shaders included, for diagnosis and tests.
    ///
    /// # Errors
    /// The device failed.
    pub fn shown_readback(&self) -> Result<Vec<u8>, RenderError> {
        self.gpu.shown_readback()
    }

    /// Whether the visual bell's color is laid over the window.
    #[must_use]
    pub const fn flashing(&self) -> bool {
        self.flash.is_some()
    }

    /// Draw cells in `palette`, where a frame brings no colors in place of it. Repaints
    /// everything on the next present when it changes.
    pub fn set_palette(&mut self, palette: TerminalPalette) {
        self.own_palette = palette;
        self.draw_in(palette);
    }

    fn draw_in(&mut self, palette: TerminalPalette) {
        if palette != self.palette {
            self.palette = palette;
            self.damage.invalidate();
            // Picture textures and the space beside a shrunk output hold the old colors.
            self.gpu.clear_pictures();
            self.set_output_scale(self.gpu.output_scale());
        }
    }

    /// The palette cells are drawn in.
    #[must_use]
    pub const fn palette(&self) -> &TerminalPalette {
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
        self.cursor_options.blinks(prepared, self.focused)
    }

    /// Where the cursor of `prepared` is drawn and how, in pixels of the composition; `None`
    /// while its program hides it. Whether it is blinked off does not matter.
    #[must_use]
    #[allow(clippy::cast_possible_truncation)] // A zoom is a small factor.
    pub fn cursor_shown(&self, prepared: &PreparedPresentation) -> Option<CursorShown> {
        let root = prepared
            .cursor()
            .filter(|cursor| cursor.visible)
            .map(|cursor| (cursor, prepared.buffer(), Grid::window(self.cell), 1.0));
        let (cursor, buffer, grid, scale) = root.or_else(|| {
            prepared.grid_fragments().iter().find_map(|fragment| {
                let cursor = fragment.cursor().filter(|cursor| cursor.visible)?;
                let transform = fragment.transform();
                let (origin, scale) = (transform.origin(), transform.scale() as f32);
                let grid = Grid {
                    origin: [
                        f32::from(origin.x) * self.cell[0],
                        f32::from(origin.y) * self.cell[1],
                    ],
                    cell: self.cell.map(|side| side * scale),
                };
                Some((cursor, fragment.buffer(), grid, scale))
            })
        })?;
        let at = cursor.position;
        let width = buffer.get(at).map_or(1, |cell| cell.width().max(1));
        let [x, y, width, height] =
            CellBox::new(grid, [f32::from(at.x), f32::from(at.y)], width).rect();
        let thickness = self.text_scale(scale).cursor;
        let (area, look) = match self.cursor_look(cursor.style).0 {
            _ if !self.focused => ([x, y, width, height], CursorLook::Hollow),
            DrawnCursor::Block => ([x, y, width, height], CursorLook::Block),
            DrawnCursor::Underline => (
                [x, y + height - thickness, width, thickness],
                CursorLook::Underline,
            ),
            DrawnCursor::Bar => ([x, y, thickness, height], CursorLook::Bar),
        };
        let color = cursor
            .style
            .color
            .or(self.palette.cursor)
            .unwrap_or(self.palette.foreground);
        Some(CursorShown { area, look, color })
    }

    /// The shape and blinking `style` draws with, the configured default filling in.
    fn cursor_look(&self, style: bmux_tui::frame::CursorStyle) -> (DrawnCursor, bool) {
        use crate::palette::DefaultCursorShape;
        use bmux_tui::frame::CursorShape;
        let shape = match style.shape {
            CursorShape::Block => DrawnCursor::Block,
            CursorShape::Underline => DrawnCursor::Underline,
            CursorShape::Bar => DrawnCursor::Bar,
            CursorShape::Default => match self.cursor_options.shape {
                DefaultCursorShape::Block => DrawnCursor::Block,
                DefaultCursorShape::Underline => DrawnCursor::Underline,
                DefaultCursorShape::Bar => DrawnCursor::Bar,
            },
        };
        (shape, self.cursor_options.style_blinks(style))
    }

    /// Repaint the cursor's cells on the next present.
    fn damage_cursor(&mut self) {
        self.damage.force_cursor(self.cell);
    }

    /// Draw `cursor` on `cell` of `grid`, inside `clips`: a block (with its cell's text, sized
    /// `text`, drawn over it in the cursor text color), an underline or a bar, hollow in an
    /// unfocused window, not at all in a blink's off phase.
    fn draw_cursor(
        &mut self,
        cursor: bmux_tui::frame::Cursor,
        cell: Option<bmux_tui::buffer::CellRef<'_>>,
        grid: Grid,
        text: TextScale,
        clips: &[[f32; 4]],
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
        let at = cursor.position;
        let place = CellBox::new(
            grid,
            [f32::from(at.x), f32::from(at.y)],
            cell.map_or(1, |cell| cell.width().max(1)),
        );
        let rect = place.rect();
        let [x, y, width, height] = rect;
        let (thin, thickness) = (text.line, text.cursor);
        let rects: &[[f32; 4]] = if !self.focused {
            &[
                [x, y, width, thin],
                [x, y + height - thin, width, thin],
                [x, y, thin, height],
                [x + width - thin, y, thin, height],
            ]
        } else {
            match shape {
                DrawnCursor::Block => &[rect],
                DrawnCursor::Underline => &[[x, y + height - thickness, width, thickness]],
                DrawnCursor::Bar => &[[x, y, thickness, height]],
            }
        };
        let covered = cell
            .filter(|cell| {
                self.focused && shape == DrawnCursor::Block && !cell.is_wide_continuation()
            })
            .map(|cell| {
                let text = linear(palette.cursor_text.unwrap_or(palette.background));
                (
                    cell,
                    CellPaint::new(cell.style, &palette).in_color(text, cell.style),
                )
            });
        self.gpu.set_part(Some(Layer::Cursor));
        for clip in clips {
            for quad in rects {
                self.gpu.quad(*quad, color, *clip)?;
            }
            if let Some((cell, paint)) = &covered {
                self.draw_cell_foreground(
                    cell.symbol.as_str(),
                    cell.width(),
                    paint,
                    place,
                    text,
                    *clip,
                    measurement,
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

    /// Draw an image of the retained local grid `grid`.
    fn draw_grid_image(
        &mut self,
        grid: &str,
        placement: &bmux_tui::image::ImagePlacement,
        origin: [f32; 2],
        cell: [f32; 2],
        winning_clip: [f32; 4],
        measurement: &mut Measurement,
    ) -> Result<(), RenderError> {
        let Some(geometry) = image_geometry(placement, origin, cell, winning_clip) else {
            return Ok(());
        };
        let place = (grid.to_owned(), placement.key.clone());
        self.draw_image(place, &placement.payload, geometry, measurement)
    }

    /// Draw `payload` at `place`. While it is being decoded, what the place showed before is
    /// drawn; without that, or if it cannot be drawn, a placeholder.
    fn draw_image(
        &mut self,
        place: images::Place,
        payload: &ImagePayload,
        geometry: ([f32; 4], [f32; 4]),
        measurement: &mut Measurement,
    ) -> Result<(), RenderError> {
        if self.images.left_out(payload) {
            return Ok(());
        }
        match self.draw_payload(Some(&place), payload, geometry, measurement)? {
            Pixels::Ready(()) => {
                self.images.drawn(&place, payload);
                return Ok(());
            }
            Pixels::Pending => {
                if let Some(last) = self.images.last_shown(&place)
                    && self.draw_payload(None, &last, geometry, measurement)? == Pixels::Ready(())
                {
                    return Ok(());
                }
            }
            Pixels::Failed => {}
        }
        let (rect, clip) = geometry;
        self.gpu.quad(rect, IMAGE_PLACEHOLDER, clip)
    }

    /// Draw `payload` if its pixels are at hand; for `place` they are decoded or asked for.
    fn draw_payload(
        &mut self,
        place: Option<&images::Place>,
        payload: &ImagePayload,
        geometry: ([f32; 4], [f32; 4]),
        measurement: &mut Measurement,
    ) -> Result<Pixels<()>, RenderError> {
        if let Some(drawn) = self.draw_own_texture(place, payload, geometry, measurement)? {
            return Ok(drawn);
        }
        self.draw_from_atlas(place, payload, geometry, measurement)
    }

    /// Draw an image from the colour atlas, unfiltered.
    fn draw_from_atlas(
        &mut self,
        place: Option<&images::Place>,
        payload: &ImagePayload,
        (rect, clip): ([f32; 4], [f32; 4]),
        measurement: &mut Measurement,
    ) -> Result<Pixels<()>, RenderError> {
        let (image, held) = match self.images.atlas_image(place, payload) {
            Pixels::Ready(image) => image,
            Pixels::Pending => {
                measurement.sample.image_cache_misses += u64::from(place.is_some());
                return Ok(Pixels::Pending);
            }
            Pixels::Failed => return Ok(Pixels::Failed),
        };
        if held {
            measurement.sample.image_cache_hits += 1;
        } else {
            measurement.sample.image_cache_misses += 1;
            measurement.sample.image_decode_count += 1;
        }
        let size = [image.width, image.height];
        match self
            .gpu
            .admit(Bitmap::Rgba, &mut image.slot, size, &image.rgba)
        {
            Ok(()) => {}
            // No room however the atlas is emptied: the frame draws without it.
            Err(RenderError::Capacity(_)) if !self.gpu.atlas_evictable() => {
                return Ok(Pixels::Failed);
            }
            Err(error) => return Err(error),
        }
        let texels = [0.0, 0.0, size[0] as f32, size[1] as f32];
        self.gpu
            .bitmap(rect, (Bitmap::Rgba, image.slot), texels, [1.0; 4], clip)?;
        Ok(Pixels::Ready(()))
    }

    /// [`Self::present_inner`] with everything the device rejects from its first upload on
    /// failing the frame, and the renderer with it.
    fn present_watched(
        &mut self,
        prepared: &PreparedPresentation,
        measurement: &mut Measurement,
        exposure: bool,
    ) -> Result<PresentReport, RenderError> {
        let mut errors = Some(self.gpu.watch_errors());
        let result = self.present_inner(prepared, measurement, exposure, &mut errors);
        // Still there if the frame ended before it was submitted.
        let settled = errors.map_or(Ok(()), |errors| self.gpu.settle(errors));
        result.and_then(|report| settled.map(|()| report))
    }

    fn present_inner(
        &mut self,
        prepared: &PreparedPresentation,
        measurement: &mut Measurement,
        exposure: bool,
        errors: &mut Option<crate::device::ErrorScopes>,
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
        let crate::damage::Plan { shifts, regions } =
            self.damage
                .plan(prepared, self.cell, screen, !self.gpu.draws_layers());
        measurement.sample.damage_regions = regions.len() as u64;
        let natives = if prepared.native_pictures().is_empty() || regions.is_empty() {
            Vec::new()
        } else {
            self.prepare_native_pictures(prepared, measurement)?
        };
        let layers = if regions.is_empty() {
            Vec::new()
        } else {
            crate::layers::prepare(&mut self.gpu, prepared, self.cell)?
        };
        // Nothing changed and the surface still shows the retained composition: presenting
        // would only copy the same pixels again (and wait for a surface image to do it).
        if regions.is_empty()
            && shifts.is_empty()
            && !exposure
            && !self.gpu.shaders_moved()
            && self.gpu.output_current()
        {
            return Ok(PresentReport {
                generation: 0,
                drawn: false,
                telemetry: None,
            });
        }
        self.gpu.shift_retained(shifts);
        for region in regions {
            self.gpu.set_damage_clip(region);
            self.gpu.begin_region(region);
            self.gpu.set_part(Some(Layer::Background));
            // Cells of this background, most of most screens, draw none of their own.
            self.gpu
                .quad(region, linear(self.palette.background), region)?;
            measurement.sample.repaint_pixels += (region[2] * region[3]) as u64;
            self.draw_region(prepared, (&natives, &layers), measurement, region)?;
            self.gpu.set_part(None);
            self.gpu.end_region();
            if let Some(flash) = self.flash {
                self.gpu.quad(region, flash, region)?;
            }
        }
        self.gpu.present(errors)?;
        Ok(PresentReport {
            generation: 0,
            drawn: true,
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
                bind: self.gpu.picture_draw(texture.id, quad.uv_map)?,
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
        let clip = [0.0, 0.0, texture[0] as f32, texture[1] as f32];
        let bounds = picture.bounds();
        let grid = Grid {
            origin: [0.0; 2],
            cell: self.cell.map(|side| side * scale),
        };
        let text = self.text_scale(scale);
        let buffer = picture.buffer();
        let palette = self.palette;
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
                let paint = CellPaint::new(cell.style, &palette);
                let place = CellBox::new(
                    grid,
                    [f32::from(x - bounds.x), f32::from(y - bounds.y)],
                    cell.width(),
                );
                if background {
                    let place =
                        CellBox::new(grid, [f32::from(x - bounds.x), f32::from(y - bounds.y)], 1);
                    self.gpu.quad(place.rect(), paint.background, clip)?;
                }
                if cell.is_wide_continuation() {
                    continue;
                }
                self.draw_cell_foreground(
                    cell.symbol.as_str(),
                    cell.width(),
                    &paint,
                    place,
                    text,
                    clip,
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
        let grid = Grid::window(self.cell);
        let text = self.text_scale(1.0);
        let palette = self.palette;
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
                    let place = CellBox::new(grid, [f32::from(x), f32::from(run.y)], 1);
                    let paint = CellPaint::new(cell.style, &palette);
                    self.gpu.set_part(Some(Layer::Background));
                    self.gpu.quad(place.rect(), paint.background, clip)?;
                    self.gpu.set_part(Some(Layer::Text));
                    self.draw_cell_foreground(
                        cell.symbol.as_str(),
                        cell.width(),
                        &paint,
                        place,
                        text,
                        clip,
                        measurement,
                    )?;
                }
            }
        }
        Ok(())
    }

    /// Sizes of text drawn at `scale` times the window's, in physical pixels.
    fn text_scale(&self, scale: f32) -> TextScale {
        TextScale {
            size: self.options.font_size * self.options.scale_factor * scale,
            ascent: (self.ascent * scale).round(),
            line: (scale * self.options.scale_factor).round().max(1.0),
            cursor: (2.0 * scale * self.options.scale_factor).round().max(1.0),
        }
    }

    /// One cell's glyphs, underline and strike-through at `place`, clipped to it and `clip`.
    /// A blank cell draws nothing and looks nothing up.
    #[allow(clippy::too_many_arguments)] // What a cell shows, where, and how large.
    fn draw_cell_foreground(
        &mut self,
        symbol: &str,
        width: u8,
        paint: &CellPaint,
        place: CellBox,
        text: TextScale,
        clip: [f32; 4],
        measurement: &mut Measurement,
    ) -> Result<(), RenderError> {
        if paint.hidden {
            return Ok(());
        }
        let Some(clip) = intersect_clip(place.rect(), clip) else {
            return Ok(());
        };
        if let Some((blocks, alpha)) = block_rects(symbol) {
            // Block elements are parts of the cell itself, whatever the font's idea of it.
            let mut color = paint.foreground;
            color[3] *= alpha;
            for [x, y, w, h] in blocks.into_iter().flatten() {
                let across = |part: u8| {
                    place.left + ((place.right - place.left) * f32::from(part) / 8.0).round()
                };
                let down = |part: u8| {
                    place.top + ((place.bottom - place.top) * f32::from(part) / 8.0).round()
                };
                let (left, top) = (across(x), down(y));
                let rect = [left, top, across(x + w) - left, down(y + h) - top];
                self.gpu.quad(rect, color, clip)?;
            }
        } else if !matches!(symbol, " " | "") {
            self.draw_glyphs(symbol, width, paint, place, text, clip, measurement)?;
        }
        if let Some((kind, color)) = paint.underline {
            for rect in underline_rects(kind, place.rect(), text.line) {
                self.gpu.quad(rect, color, clip)?;
            }
        }
        if paint.crossed_out {
            let middle = place.top + ((place.bottom - place.top) * 0.5).floor();
            let rect = [place.left, middle, place.right - place.left, text.line];
            self.gpu.quad(rect, paint.foreground, clip)?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)] // As `draw_cell_foreground`, which it is part of.
    fn draw_glyphs(
        &mut self,
        symbol: &str,
        width: u8,
        paint: &CellPaint,
        place: CellBox,
        text: TextScale,
        clip: [f32; 4],
        measurement: &mut Measurement,
    ) -> Result<(), RenderError> {
        measurement.sample.text_cell_visits += 1;
        if measurement.sample.text_cell_visits > 2_000_000 {
            return Err(RenderError::Capacity("regional text work budget exhausted"));
        }
        let (origin, phase) = crate::text::raster_origin(place.x);
        let baseline = place.top + text.ascent;
        let cached =
            self.text
                .cached_cell(symbol, u16::from(width), paint.text, text.size, phase)?;
        for (glyph, slot) in cached.cell.glyphs.iter().zip(&mut cached.slots) {
            if glyph.width == 0 || glyph.height == 0 {
                continue;
            }
            let (kind, tint) = match glyph.format {
                BitmapFormat::Rgba => (Bitmap::Rgba, [1.0; 4]),
                BitmapFormat::Mask => (Bitmap::Mask, paint.foreground),
            };
            self.gpu
                .admit(kind, slot, [glyph.width, glyph.height], &glyph.pixels)?;
            let (w, h) = (glyph.width as f32, glyph.height as f32);
            let rect = [
                origin + glyph.x + glyph.left as f32,
                baseline + glyph.y - glyph.top as f32,
                w,
                h,
            ];
            let mut inner = clip;
            if h > 2.0 && fills_cell(symbol) {
                // The row is up to a pixel taller than the glyph, or the glyph's own edge is
                // half covered: its outermost whole row of pixels reaches the cell's edge.
                let (above, below) = (rect[1] - place.top, place.bottom - rect[1] - h);
                if (0.0..=2.0).contains(&above) {
                    let edge = [rect[0], place.top, w, above + 1.0];
                    self.gpu
                        .bitmap(edge, (kind, *slot), [0.0, 1.0, w, 0.0], tint, clip)?;
                    inner = trimmed(inner, rect[1] + 1.0, f32::INFINITY);
                }
                if (0.0..=2.0).contains(&below) {
                    let edge = [rect[0], rect[1] + h - 1.0, w, below + 1.0];
                    self.gpu
                        .bitmap(edge, (kind, *slot), [0.0, h - 2.0, w, 0.0], tint, clip)?;
                    inner = trimmed(inner, f32::NEG_INFINITY, rect[1] + h - 1.0);
                }
            }
            self.gpu
                .bitmap(rect, (kind, *slot), [0.0, 0.0, w, h], tint, inner)?;
        }
        Ok(())
    }

    /// The backgrounds of `buffer`'s cells at `grid` inside `clip`, neighbours of one colour
    /// together. Cells of the colour `under`, which is there already, are left out.
    fn draw_backgrounds(
        &mut self,
        buffer: &bmux_tui::buffer::Buffer,
        grid: Grid,
        clip: [f32; 4],
        under: Option<[f32; 4]>,
    ) -> Result<(), RenderError> {
        let area = buffer.area();
        let cells = buffer.cells();
        let raw = cells.raw();
        let palette = self.palette;
        let (rows, columns) = visible_cells(area, grid, clip);
        let mut styled = None;
        let mut color = [0.0; 4];
        for row in rows {
            let y = f32::from(area.y) + row as f32;
            let (top, bottom) = (grid.top(y), grid.top(y + 1.0));
            let left = |column: usize| grid.left(f32::from(area.x) + column as f32);
            let mut run = (columns.start, None);
            for column in columns.clone() {
                let index = row * usize::from(area.width) + column;
                if styled.is_none_or(|last: usize| !raw[last].same_style(raw[index])) {
                    color = CellPaint::new(cells.at(index).style, &palette).background;
                }
                styled = Some(index);
                if run.1 != Some(color) {
                    if let (start, Some(shown)) = run
                        && under != Some(shown)
                    {
                        let rect = [left(start), top, left(column) - left(start), bottom - top];
                        self.gpu.quad(rect, shown, clip)?;
                    }
                    run = (column, Some(color));
                }
            }
            if let (start, Some(shown)) = run
                && under != Some(shown)
            {
                let rect = [
                    left(start),
                    top,
                    left(columns.end) - left(start),
                    bottom - top,
                ];
                self.gpu.quad(rect, shown, clip)?;
            }
        }
        Ok(())
    }

    /// One root image placement, from a texture of its own when it is large.
    fn draw_root_image(
        &mut self,
        placement: &bmux_tui::image::ImagePlacement,
        cell: [f32; 2],
        screen: [f32; 4],
        measurement: &mut Measurement,
    ) -> Result<(), RenderError> {
        let Some(geometry) = image_geometry(placement, [0.0; 2], cell, screen) else {
            return Ok(());
        };
        let place = (String::new(), placement.key.clone());
        self.draw_image(place, &placement.payload, geometry, measurement)
    }

    /// Draw an image from a texture of its own: at its own resolution, filtered, and without
    /// passing through the atlas, so one that changes every frame (an animation, a 3D view)
    /// costs one upload a frame and nothing else its place. `None` when no texture is free this
    /// frame, and it goes through the atlas.
    fn draw_own_texture(
        &mut self,
        place: Option<&images::Place>,
        payload: &ImagePayload,
        (rect, clip): ([f32; 4], [f32; 4]),
        measurement: &mut Measurement,
    ) -> Result<Option<Pixels<()>>, RenderError> {
        let size = images::dimensions(payload);
        // What became of the pixels, if no texture held them.
        let mut decoded = None;
        let images = &mut self.images;
        let bind = self.gpu.image_draw(payload, size, rect, |mips| {
            if !images.waits_for(payload)
                && let Some(texels) = images::raw_texels(payload)
            {
                decoded = Some(if texels.is_ok() {
                    Pixels::Ready(())
                } else {
                    Pixels::Failed
                });
                return texels;
            }
            let (outcome, texels) = match images.pixels(place, payload, Alpha::Premultiplied, mips)
            {
                Pixels::Ready(loaded) => (
                    Pixels::Ready(()),
                    Ok(match loaded {
                        images::Loaded::Pixels(pixels) => images::Texels::Rgba(pixels.rgba.into()),
                        images::Loaded::Texture(texture) => images::Texels::Texture(texture),
                    }),
                ),
                missing => (
                    if missing == Pixels::Pending {
                        Pixels::Pending
                    } else {
                        Pixels::Failed
                    },
                    // No texture claims the payload then.
                    Err(RenderError::Image("no pixels".into())),
                ),
            };
            decoded = Some(outcome);
            texels
        });
        let bind = match (bind, &decoded) {
            (Err(RenderError::Image(_)), Some(Pixels::Pending)) => {
                measurement.sample.image_cache_misses += u64::from(place.is_some());
                return Ok(Some(Pixels::Pending));
            }
            // A malformed or oversized image is shown as missing, not a failed frame.
            (Err(RenderError::Image(_) | RenderError::Capacity(_)), Some(_)) => {
                return Ok(Some(Pixels::Failed));
            }
            (bind, _) => bind?,
        };
        let Some(bind) = bind else {
            return Ok(None);
        };
        if decoded.is_some() {
            measurement.sample.image_cache_misses += 1;
            measurement.sample.image_decode_count += 1;
        } else {
            measurement.sample.image_cache_hits += 1;
        }
        self.gpu.use_picture(bind)?;
        self.gpu.quad(rect, [1.0; 4], clip)?;
        self.gpu.use_scene()?;
        Ok(Some(Pixels::Ready(())))
    }

    /// Images, native pictures and GPU layers over the root's cells, when there is more than
    /// images: each native picture and layer above the images contributed before it and below the
    /// rest, images in their own order. A layer that is drawn stands for the image of its key.
    fn draw_stack(
        &mut self,
        prepared: &PreparedPresentation,
        natives: &[NativeDraw],
        layers: &[LayerDraw],
        screen: [f32; 4],
        measurement: &mut Measurement,
    ) -> Result<(), RenderError> {
        let placements: Vec<_> = prepared.image_scene().placements().collect();
        let mut drawn: Vec<_> = placements
            .iter()
            .map(|placement| {
                let key = prepared
                    .image_source(&placement.key)
                    .unwrap_or(&placement.key);
                layers.iter().any(|layer| layer.key == *key)
            })
            .collect();
        let mut layers = layers.iter().peekable();
        for native in natives.iter().map(Some).chain([None]) {
            // In drawing order, those that lie below this picture first.
            while let Some(layer) = layers
                .next_if(|layer| native.is_none_or(|native| layer.native_boundary <= native.index))
            {
                let below = layer.image_boundary;
                self.draw_images_below(
                    prepared,
                    &placements,
                    &mut drawn,
                    below,
                    screen,
                    measurement,
                )?;
                self.gpu.use_picture(layer.bind)?;
                for run in &layer.runs {
                    if let Some(clip) = intersect_clip(*run, screen) {
                        self.gpu.quad(layer.rect, [1.0; 4], clip)?;
                    }
                }
                self.gpu.use_scene()?;
            }
            let Some(native) = native else {
                continue;
            };
            let below = native.image_boundary;
            self.draw_images_below(
                prepared,
                &placements,
                &mut drawn,
                below,
                screen,
                measurement,
            )?;
            self.gpu.use_picture(native.bind)?;
            for run in &native.runs {
                self.gpu.quad(*run, [1.0; 4], screen)?;
            }
            self.gpu.use_scene()?;
        }
        self.draw_images_below(
            prepared,
            &placements,
            &mut drawn,
            usize::MAX,
            screen,
            measurement,
        )
    }

    /// Those of `placements` not yet `drawn` that lie below `boundary`.
    fn draw_images_below(
        &mut self,
        prepared: &PreparedPresentation,
        placements: &[&bmux_tui::image::ImagePlacement],
        drawn: &mut [bool],
        boundary: usize,
        screen: [f32; 4],
        measurement: &mut Measurement,
    ) -> Result<(), RenderError> {
        for (placement, drawn) in placements.iter().zip(drawn) {
            if !*drawn && crate::native::image_below(prepared, &placement.key, boundary) {
                *drawn = true;
                self.draw_root_image(placement, self.cell, screen, measurement)?;
            }
        }
        Ok(())
    }

    fn draw_region(
        &mut self,
        prepared: &PreparedPresentation,
        (natives, layers): (&[NativeDraw], &[LayerDraw]),
        measurement: &mut Measurement,
        screen: [f32; 4],
    ) -> Result<(), RenderError> {
        let mut overlay_clip_budget = 1_000_000_usize;
        let window = self.cell;
        let palette = self.palette;
        let [cw, ch] = window;
        // Final compositor-winning clips exclude higher root chrome/overlays.
        // This iterator is output only, never an independent scene authority.
        let root = std::iter::once((
            prepared.buffer(),
            [0.0, 0.0],
            1.0_f32,
            screen,
            None,
            ("", &[][..]),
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
                    (fragment.id(), fragment.images()),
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
                            ("", &[][..]),
                            Some(overlay.paint_background()),
                            &fragment.overlays()[index + 1..],
                        ))
                    },
                ))
            })
        });
        for (
            layer,
            (
                buffer,
                origin,
                scale,
                visible_clip,
                cursor,
                (id, local_images),
                sparse_background,
                later,
            ),
        ) in root.chain(fragments).enumerate()
        {
            let Some(visible_clip) = intersect_clip(visible_clip, screen) else {
                continue;
            };
            let [cw, ch] = [cw * scale, ch * scale];
            let grid = Grid {
                origin,
                cell: [cw, ch],
            };
            let text = self.text_scale(scale);
            if sparse_background != Some(false) {
                // The region was cleared to the default background; only the root lies on it.
                let under = (layer == 0).then(|| linear(palette.background));
                self.gpu.set_part(Some(Layer::Background));
                self.draw_backgrounds(buffer, grid, visible_clip, under)?;
            }
            self.gpu.set_part(Some(Layer::Text));
            measurement.stage(Some(Stage::Text));
            let area = buffer.area();
            let cells = buffer.cells();
            let raw = cells.raw();
            let (rows, columns) = visible_cells(area, grid, visible_clip);
            let mut styled = None;
            let mut paint = CellPaint::new(Style::default(), &palette);
            for row in rows {
                for column in columns.clone() {
                    let index = row * usize::from(area.width) + column;
                    let cell = raw[index];
                    if cell.is_wide_continuation() {
                        continue;
                    }
                    if styled.is_none_or(|last: usize| !raw[last].same_style(cell)) {
                        paint = CellPaint::new(cells.at(index).style, &palette);
                    }
                    styled = Some(index);
                    let symbol = cells.symbol(index);
                    if paint.hidden || (matches!(symbol, " " | "") && !paint.strokes()) {
                        continue;
                    }
                    let at = [
                        f32::from(area.x) + column as f32,
                        f32::from(area.y) + row as f32,
                    ];
                    let place = CellBox::new(grid, at, cell.width());
                    let mut draw = |clip| {
                        self.draw_cell_foreground(
                            symbol,
                            cell.width(),
                            &paint,
                            place,
                            text,
                            clip,
                            measurement,
                        )
                    };
                    // Without overlays (the root always) a cell is drawn once.
                    if later.is_empty() {
                        draw(visible_clip)?;
                    } else if let Some(clip) = intersect_clip(place.rect(), visible_clip) {
                        let uncovered =
                            uncovered_overlay_clips(clip, later, window, &mut overlay_clip_budget)?;
                        uncovered.into_iter().try_for_each(&mut draw)?;
                    }
                }
            }
            if layer == 0 && !natives.is_empty() {
                // The root's cells, before any retained local grid is drawn over them.
                self.draw_underlays(prepared, natives, visible_clip, measurement)?;
            }
            measurement.stage(Some(Stage::Image));
            self.gpu.set_part(Some(Layer::Images));
            for placement in local_images {
                self.draw_grid_image(id, placement, origin, [cw, ch], visible_clip, measurement)?;
            }
            if let Some(cursor) = cursor.filter(|cursor| cursor.visible) {
                let clips = uncovered_overlay_clips(
                    visible_clip,
                    later,
                    self.cell,
                    &mut overlay_clip_budget,
                )?;
                let cell = buffer.get(cursor.position);
                self.draw_cursor(cursor, cell, grid, text, &clips, measurement)?;
            }
        }
        measurement.stage(Some(Stage::Image));
        self.gpu.set_part(Some(Layer::Images));
        if natives.is_empty() && layers.is_empty() {
            for placement in prepared.image_scene().placements() {
                self.draw_root_image(placement, [cw, ch], screen, measurement)?;
            }
        } else {
            self.draw_stack(prepared, natives, layers, screen, measurement)?;
        }
        measurement.stage(None);
        if let Some(cursor) = prepared.cursor().filter(|cursor| cursor.visible) {
            let cell = prepared.buffer().get(cursor.position);
            let (grid, text) = (Grid::window(window), self.text_scale(1.0));
            self.draw_cursor(cursor, cell, grid, text, &[screen], measurement)?;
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

/// Sizes of text at one scale, in physical pixels.
#[derive(Clone, Copy)]
struct TextScale {
    size: f32,
    /// A row's top to its baseline, whole pixels.
    ascent: f32,
    /// How thick underlines and strike-throughs are, whole pixels.
    line: f32,
    /// How thick an underline or bar cursor is, whole pixels.
    cursor: f32,
}

/// Where a cell lies: whole pixels, and its unrounded left edge, which its glyphs start from.
#[derive(Clone, Copy)]
struct CellBox {
    x: f32,
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
}

impl CellBox {
    fn new(grid: Grid, [column, row]: [f32; 2], width: u8) -> Self {
        Self {
            x: grid.x(column),
            left: grid.left(column),
            top: grid.top(row),
            right: grid.left(column + f32::from(width)),
            bottom: grid.top(row + 1.0),
        }
    }

    const fn rect(self) -> [f32; 4] {
        [
            self.left,
            self.top,
            self.right - self.left,
            self.bottom - self.top,
        ]
    }
}

/// A style as it is drawn, worked out once for a run of cells sharing it.
struct CellPaint {
    foreground: [f32; 4],
    background: [f32; 4],
    text: TextStyle,
    hidden: bool,
    underline: Option<(UnderlineKind, [f32; 4])>,
    crossed_out: bool,
}

impl CellPaint {
    fn new(style: Style, palette: &TerminalPalette) -> Self {
        let (foreground, background) = colors(style.fg, style.bg, style.modifiers, palette);
        Self {
            foreground,
            background,
            text: TextStyle {
                bold: style.modifiers.contains(Modifier::BOLD),
                italic: style.modifiers.contains(Modifier::ITALIC),
            },
            hidden: style.modifiers.contains(Modifier::HIDDEN),
            underline: style.modifiers.underline_kind().map(|kind| {
                let color = style
                    .underline_color
                    .map_or(foreground, |color| underline_color(color, style, palette));
                (kind, color)
            }),
            crossed_out: style.modifiers.contains(Modifier::CROSSED_OUT),
        }
    }

    /// The paint of `style` with `color` for its foreground: the text under a block cursor.
    fn in_color(mut self, color: [f32; 4], style: Style) -> Self {
        self.foreground = color;
        if let (Some((_, line)), None) = (&mut self.underline, style.underline_color) {
            *line = color;
        }
        self
    }

    /// Whether even a blank cell shows something over its background.
    const fn strokes(&self) -> bool {
        self.underline.is_some() || self.crossed_out
    }
}

/// Whether cells of these modifiers draw lines placed from the row's bottom or middle.
pub(crate) fn strokes(modifiers: Modifier) -> bool {
    modifiers.underline_kind().is_some() || modifiers.contains(Modifier::CROSSED_OUT)
}

/// Whether a glyph is meant to reach its cell's edges and join its neighbours: box drawing,
/// block elements and powerline separators.
pub(crate) fn fills_cell(symbol: &str) -> bool {
    // All of them three bytes long; most text is one.
    symbol.len() == 3
        && symbol
            .chars()
            .next()
            .is_some_and(|ch| matches!(ch, '\u{2500}'..='\u{259f}' | '\u{e0b0}'..='\u{e0d7}'))
}

/// The parts of its cell a block element (U+2580 to U+259F) fills, in eighths (x, y, width
/// and height), and how opaquely. `None` for any other symbol.
#[allow(clippy::type_complexity)] // At most three rectangles.
fn block_rects(symbol: &str) -> Option<([Option<[u8; 4]>; 3], f32)> {
    let [0xe2, 0x96, last] = *symbol.as_bytes() else {
        return None;
    };
    const UPPER_LEFT: [u8; 4] = [0, 0, 4, 4];
    const UPPER_RIGHT: [u8; 4] = [4, 0, 4, 4];
    const LOWER_LEFT: [u8; 4] = [0, 4, 4, 4];
    const LOWER_RIGHT: [u8; 4] = [4, 4, 4, 4];
    const UPPER: [u8; 4] = [0, 0, 8, 4];
    const LOWER: [u8; 4] = [0, 4, 8, 4];
    let one = |rect| [Some(rect), None, None];
    let two = |a, b| [Some(a), Some(b), None];
    let whole = one([0, 0, 8, 8]);
    Some(match last {
        0x80 => (one(UPPER), 1.0),
        0x81..=0x88 => {
            let eighths = last - 0x80;
            (one([0, 8 - eighths, 8, eighths]), 1.0)
        }
        0x89..=0x8f => (one([0, 0, 0x90 - last, 8]), 1.0),
        0x90 => (one([4, 0, 4, 8]), 1.0),
        0x91 => (whole, 0.25),
        0x92 => (whole, 0.5),
        0x93 => (whole, 0.75),
        0x94 => (one([0, 0, 8, 1]), 1.0),
        0x95 => (one([7, 0, 1, 8]), 1.0),
        0x96 => (one(LOWER_LEFT), 1.0),
        0x97 => (one(LOWER_RIGHT), 1.0),
        0x98 => (one(UPPER_LEFT), 1.0),
        0x99 => (two(UPPER_LEFT, LOWER), 1.0),
        0x9a => (two(UPPER_LEFT, LOWER_RIGHT), 1.0),
        0x9b => (two(UPPER, LOWER_LEFT), 1.0),
        0x9c => (two(UPPER, LOWER_RIGHT), 1.0),
        0x9d => (one(UPPER_RIGHT), 1.0),
        0x9e => (two(UPPER_RIGHT, LOWER_LEFT), 1.0),
        0x9f => (two(UPPER_RIGHT, LOWER), 1.0),
        _ => return None,
    })
}

/// `clip` with its rows limited to `top..bottom`.
fn trimmed(clip: [f32; 4], top: f32, bottom: f32) -> [f32; 4] {
    let start = clip[1].max(top);
    [
        clip[0],
        start,
        clip[2],
        ((clip[1] + clip[3]).min(bottom) - start).max(0.0),
    ]
}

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

/// The rows and columns of `area` at `grid` that `clip` shows, with one column more on the left
/// for a wide cell reaching into it.
fn visible_cells(
    area: bmux_tui::geometry::Rect,
    grid: Grid,
    clip: [f32; 4],
) -> (std::ops::Range<usize>, std::ops::Range<usize>) {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Clamped to the area.
    let span = |axis: usize, first: u16, count: u16| {
        let at = |edge: f32| (edge - grid.origin[axis]) / grid.cell[axis];
        let start = (at(clip[axis]).floor() - f32::from(first)).clamp(0.0, f32::from(count));
        let end = (at(clip[axis] + clip[axis + 2]).ceil() - f32::from(first))
            .clamp(start, f32::from(count));
        (start as usize, end as usize)
    };
    let (left, right) = span(0, area.x, area.width);
    let (top, bottom) = span(1, area.y, area.height);
    (top..bottom, left.saturating_sub(1)..right)
}

fn intersect_clip(a: [f32; 4], b: [f32; 4]) -> Option<[f32; 4]> {
    let x = a[0].max(b[0]);
    let y = a[1].max(b[1]);
    let right = (a[0] + a[2]).min(b[0] + b[2]);
    let bottom = (a[1] + a[3]).min(b[1] + b[3]);
    (right > x && bottom > y).then_some([x, y, right - x, bottom - y])
}

/// The quads drawing an underline of `kind` under the cell at `[x, y, width, height]`, lines
/// `thickness` whole pixels thick. Dots, dashes and waves are laid out from the screen's left edge, so they run
/// on unbroken from cell to cell.
fn underline_rects(kind: UnderlineKind, cell: [f32; 4], thickness: f32) -> Vec<[f32; 4]> {
    let [x, y, width, height] = cell;
    let base = y + height - 2.0 * thickness;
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

/// How a cursor looks on the screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorLook {
    Block,
    /// In a window without focus.
    Hollow,
    Bar,
    Underline,
}

/// A cursor on the screen.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CursorShown {
    /// Left, top, width and height in pixels.
    pub area: [f32; 4],
    pub look: CursorLook,
    pub color: [u8; 3],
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
    palette: &TerminalPalette,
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
    palette: &TerminalPalette,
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
fn color(color: Color, default: [u8; 3], palette: &TerminalPalette) -> [f32; 4] {
    linear(palette.rgb(color, default))
}

/// An sRGB color as the linear values colours enter an sRGB framebuffer as.
pub(crate) fn linear(rgb: [u8; 3]) -> [f32; 4] {
    static LINEAR: std::sync::LazyLock<[f32; 256]> = std::sync::LazyLock::new(|| {
        std::array::from_fn(|value| {
            let value = value as f32 / 255.0;
            if value <= 0.04045 {
                value / 12.92
            } else {
                ((value + 0.055) / 1.055).powf(2.4)
            }
        })
    });
    let [red, green, blue] = rgb.map(|value| LINEAR[usize::from(value)]);
    [red, green, blue, 1.0]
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
        assert_eq!(validate_fragment_raster_size(1024.0, 2.0).unwrap(), 2048.0);
        assert!(validate_fragment_raster_size(1024.0, 2.001).is_err());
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
        let palette = TerminalPalette::default();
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
#[path = "image_decode_tests.rs"]
mod image_decode_tests;
#[cfg(test)]
#[path = "native_render_tests.rs"]
pub(crate) mod native_render_tests;

#[cfg(test)]
#[path = "image_texture_tests.rs"]
mod image_texture_tests;
#[cfg(test)]
#[path = "layer_tests.rs"]
mod layer_tests;
#[cfg(test)]
#[path = "shader_tests.rs"]
mod shader_tests;
