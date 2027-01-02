//! Native application lifecycle. The main thread owns the surface; an attach
//! worker owns BMUX orchestration. Neither window closure nor output failure
//! sends a server shutdown or destroys a plugin-owned resource. Clipboard
//! ownership is application-lifetime; only reducer requests cross its bounded
//! UI broker. Rejected presentation retries at most three times with backoff,
//! without acknowledging output or advancing committed interaction state.

use bmux_error::{Context as _, Result};
use bterm_native_platform::accessibility::Projection;
use bterm_native_platform::{
    PlatformError, PlatformEvent, WindowApplication, WindowContext, WindowMetrics, WindowOptions,
};
use bterm_native_renderer::text::{CellLayout, MAX_SIDE_CELLS, projected_cells};
use bterm_native_renderer::{NativeRenderer, RenderError, RendererOptions};
use std::path::PathBuf;

mod arguments;
mod deadline;
mod frame_admission;
mod frame_cadence;
mod input_backlog;
mod launch;
mod output_pacer;
mod pane_binding;
mod pointer;
mod recovery;
mod shader_turn;
mod start;
mod start_view;
mod startup;
mod startup_screen;
mod telemetry;
mod worker;

pub use self::arguments::{Arguments, ConfigurationAction, ConfigurationCommand};
use self::deadline::Deadline;
use self::frame_admission::{FrameAdmission, PresentError};
use self::frame_cadence::FrameCadence;
use self::input_backlog::INPUT_BACKLOG_RETRY;
pub use self::launch::run;
pub(crate) use self::launch::window_gpu;
use self::output_pacer::{OutputPacer, Turn};
use self::pointer::native_pointer_icon;
use self::recovery::{
    NewSize, NextTry, OwnPictures, PRESENT_RETRIES, Rebuild, RetryBudget, after_resize,
    next_rebuild, recovery_delay,
};
use self::shader_turn::{ShaderTurn, shader_turn};
pub use self::startup::StartupPhase;
use self::startup_screen::StartupScreen;
use self::telemetry::IdleWindow;
use crate::startup_timing;
use crate::window::{NativeOutput, NativeOutputReceiver, Output, PendingOutput, output_channel};
use crate::window_shaders::{Shot, WindowShaders};
use crate::zoom::{ZoomAction, ZoomScope};
use crate::zoom_label::{Of, Turn as ZoomTurn, ZoomLabel, Zoomed};
use bmux_frontend_runtime::presentation::{PreparedDelivery, PresentationIdentity};
use bmux_shader_control::ShaderConfiguration;

/// Which pane a zoom is for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PaneAt {
    Focus,
    Pointer,
    /// The one around this point, in cells of the window.
    Cell([f64; 2]),
}

/// Existing BMUX attach integration, not a second resource manager. Implementors
/// must run publication off the window thread and route native input through
/// the canonical bindings and committed retained scene.
pub trait AttachWorker: 'static {
    /// Optional pane action hook. Implementations resolve targets only through
    /// the CLI's committed retained query; unhandled actions remain consumed.
    fn pane_zoom_action(
        &mut self,
        _action: crate::zoom::ZoomAction,
        _at: PaneAt,
        _base_size: f64,
        _now: std::time::Instant,
    ) -> Result<Option<Zoomed>> {
        Ok(None)
    }
    fn pane_zoom_range(
        &mut self,
        _range: std::ops::RangeInclusive<u16>,
        _now: std::time::Instant,
    ) -> Result<()> {
        Ok(())
    }
    fn tick_pane_zoom(&mut self, _now: std::time::Instant) -> Result<bool> {
        Ok(false)
    }
    fn reconfigure_pane_zoom(
        &mut self,
        _policy: crate::zoom::ZoomConfiguration,
        _now: std::time::Instant,
    ) -> Result<()> {
        Ok(())
    }
    fn flush_pane_zoom(&mut self) {}
    /// A coalesced native-only reload from the captured configuration path.
    fn take_native_configuration(&mut self) -> Option<crate::configuration::NativeConfiguration> {
        None
    }
    /// Optional diagnostics; never used for input/output authority.
    fn input_queue_metrics(&self) -> Option<bmux_cli::attach::QueueMetricsSnapshot> {
        None
    }
    /// Alerts the attachment admitted since the last call (the bell, notifications), for
    /// the window to show.
    fn take_alerts(&mut self) -> Vec<crate::alerts::Alert> {
        Vec::new()
    }
    /// The window's new title, when the tab it shows changed its title.
    fn take_title(&mut self) -> Option<String> {
        None
    }
    /// Whether the pointer is over a hyperlink of the shown frame (the window shows a hand).
    fn hovering_link(&self, _viewport: PresentationViewport) -> bool {
        false
    }
    /// What the window's renderer draws besides cells, told whenever there is a new renderer: the
    /// GPU context it shares is its own.
    fn set_picture_capabilities(
        &mut self,
        _capabilities: bmux_tui::native_picture::PictureCapabilities,
    ) {
    }
    fn start(&mut self, output: NativeOutput, viewport: PresentationViewport) -> Result<()>;
    /// What the window waits for until its first frame, to show meanwhile. A change wakes it.
    fn startup_phase(&self) -> Option<StartupPhase> {
        None
    }
    /// Sessions to choose from, whenever there is a new choice to make.
    fn start_offer(&mut self) -> Option<bmux_start_screen::StartScreen> {
        None
    }
    /// What was chosen of the last offer.
    #[allow(private_interfaces)] // only this module's window decides
    fn start_decided(&mut self, _decision: start::Decision) {}
    fn event(&mut self, event: PlatformEvent, viewport: PresentationViewport) -> Result<()>;
    fn retry_presentation(&mut self, viewport_generation: u64) -> Result<()>;
    /// Tell the attachment whether the window seems seen, where the window system says so only
    /// by asking for frames or not.
    fn seems_seen(&mut self, _seen: bool) {}
    fn detach(&mut self);
    fn check(&mut self) -> Result<bool>;
    /// Whether events are held back for the attachment (its queue was full): the window
    /// wakes soon to offer them again (from [`Self::check`]).
    fn input_backlogged(&self) -> bool {
        false
    }
    /// Pixel mapping becomes usable only after the corresponding full output.
    /// Mapped pointer events retain this complete identity until canonical dequeue;
    /// viewport and cell metrics alone cannot authorize queued interaction.
    fn presented(
        &mut self,
        identity: PresentationIdentity,
        viewport: PresentationViewport,
        cell: [f32; 2],
    );
    /// The output last presented is shown with cells of another size, as a zoom moves:
    /// pointers are to be read against it.
    fn shown_at(&mut self, _cell: [f32; 2]) {}
    /// Shaders bend what is shown: pointers are to be read through this from now on.
    fn seen_through(&mut self, _glass: &bmux_shader_control::Glass) {}
    /// Where the plugins say what the window's shaders are to do. Set before the start.
    fn set_shader_link(&mut self, _link: crate::window_shaders::Link) {}
    fn presented_output(
        &mut self,
        _delivery: &bmux_frontend_runtime::presentation::PreparedDelivery,
    ) {
    }
    fn invalidate_presentation(&mut self);
    fn accessibility(
        &mut self,
        identity: bmux_frontend_runtime::presentation::PresentationIdentity,
        action: bterm_native_platform::accessibility::AccessibilityAction,
    ) -> Result<()>;
}

/// Projection geometry only. This value never directly resizes an execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresentationViewport {
    pub columns: u16,
    pub rows: u16,
    pub generation: u64,
}

impl PresentationViewport {
    fn advance_generation(&mut self) -> Result<()> {
        self.generation = self
            .generation
            .checked_add(1)
            .context("presentation viewport generation exhausted")?;
        Ok(())
    }
}

/// How often a preference still being saved is looked at.
const SAVE_POLL: std::time::Duration = std::time::Duration::from_millis(50);

/// The visual bell: white laid over the window, faintly.
const VISUAL_BELL_COLOR: [u8; 4] = [255, 255, 255, 48];

/// The window title while presentation is failing and the renderer is being rebuilt.
const RECOVERING_TITLE: &str = "Bterm (display error, recovering)";

/// Window lifecycle driver. The worker can publish only while a live surface is
/// available; minimized and suspended windows reject output without a receipt.
pub struct Application<W: AttachWorker> {
    typography: crate::window_typography::WindowTypography,
    zoom_label: ZoomLabel,
    /// Where that shows, in pixels.
    zoom_label_area: Option<[f32; 4]>,
    applied_typography: Option<bterm_native_renderer::text::RendererTypography>,
    worker: W,
    runtime: switchy_async::runtime::Runtime,
    renderer: Option<NativeRenderer>,
    output: Option<NativeOutputReceiver>,
    viewport: PresentationViewport,
    active: bool,
    semantic_generation: u64,
    last_output: Option<bmux_frontend_runtime::presentation::PresentationIdentity>,
    retained_output: Option<bmux_frontend_runtime::presentation::PreparedDelivery>,
    metrics: Option<WindowMetrics>,
    retry: RetryBudget,
    /// How the window's surface paces presentation (`[bterm.window].present_mode`).
    present_policy: bterm_native_renderer::PresentPolicy,
    /// Which GPU draws the window (`[rendering]`, `[rendering.bterm]`, the environment).
    gpu: bmux_render_policy::AdapterRequest,
    /// Where its compiled pipelines are kept for the next start.
    pipeline_cache: Option<PathBuf>,
    /// When new output is shown, and whether anybody can see the window.
    pacer: OutputPacer,
    /// When presentation keeps failing, the renderer is rebuilt rather than the window
    /// closed: the next attempt, while one is pending.
    recovery_due: Deadline,
    /// Renderer rebuilds since a frame was last shown, for backoff.
    recovery_attempts: u32,
    /// The startup and start screens, and when one that failed is drawn again.
    own_pictures: OwnPictures,
    /// Whether the last zoom label could not be shown.
    zoom_label_failing: bool,
    /// Whether the window title shows [`RECOVERING_TITLE`].
    recovering_title: bool,
    /// Animation and polling cadence, from the monitor's refresh rate.
    cadence: FrameCadence,
    idle: IdleWindow,
    /// How the bell and notifications show.
    alerts: crate::alerts::AlertConfiguration,
    /// Posts notifications and runs the bell command off this thread.
    notifier: Option<crate::alerts::Notifier>,
    /// When the visual bell's flash ends, while it shows.
    flash_until: Deadline,
    /// The title the window shows (the shown tab's), restored after a recovery notice.
    title: String,
    /// Fullscreen and maximize shortcuts.
    shortcuts: crate::window_shortcuts::WindowShortcuts,
    /// Where the window's size is remembered on close, when it is.
    size_file: Option<PathBuf>,
    /// The text size asked for in every window at once.
    shared_zoom: Option<crate::shared_zoom::SharedZoom>,
    /// The colors cells are drawn in.
    palette: bterm_native_renderer::TerminalPalette,
    /// The cursor where programs leave it to the terminal, and its blinking.
    cursor: crate::configuration::CursorConfiguration,
    /// Whether the window has focus.
    focused: bool,
    /// Whether the pointer shows a hand over a hyperlink.
    link_hover: bool,
    /// The pointer the last presentation asked for, shown again off a hyperlink.
    presented_pointer: Option<bterm_native_platform::CursorIcon>,
    /// When a blinking cursor shows and hides.
    blink: crate::cursor_blink::CursorBlink,
    /// Shown until the attachment's first frame, then gone.
    startup_screen: Option<StartupScreen>,
    /// The start screen, until the chosen session shows.
    start: Option<start_view::StartView>,
    start_seen_before: bool,
    /// What another window is started with, where one may be.
    new_window: Option<Vec<std::ffi::OsString>>,
    /// What is drawn over the output.
    shaders: WindowShaders,
}

impl<W: AttachWorker> Application<W> {
    /// Construct without opening a window or starting a companion.
    pub fn new(worker: W) -> Result<Self> {
        Ok(Self {
            applied_typography: None,
            typography: crate::window_typography::WindowTypography::new(Default::default(), None)?,
            zoom_label: ZoomLabel::default(),
            zoom_label_area: None,
            worker,
            runtime: switchy_async::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .context("create native frontend executor")?,
            renderer: None,
            output: None,
            viewport: PresentationViewport {
                columns: 1,
                rows: 1,
                generation: 0,
            },
            active: false,
            semantic_generation: 0,
            last_output: None,
            retained_output: None,
            metrics: None,
            retry: RetryBudget::default(),
            present_policy: bterm_native_renderer::PresentPolicy::default(),
            gpu: RendererOptions::default().gpu,
            pipeline_cache: None,
            pacer: OutputPacer::default(),
            recovery_due: Deadline::default(),
            recovery_attempts: 0,
            own_pictures: OwnPictures::default(),
            zoom_label_failing: false,
            recovering_title: false,
            cadence: FrameCadence::default(),
            idle: IdleWindow::new(),
            alerts: crate::alerts::AlertConfiguration::default(),
            notifier: None,
            flash_until: Deadline::default(),
            title: crate::window_title::DEFAULT_TITLE.to_string(),
            shortcuts: crate::window_shortcuts::WindowShortcuts::default(),
            size_file: None,
            shared_zoom: None,
            palette: bterm_native_renderer::TerminalPalette::default(),
            cursor: crate::configuration::CursorConfiguration::default(),
            focused: true,
            link_hover: false,
            presented_pointer: Some(bterm_native_platform::CursorIcon::Default),
            blink: crate::cursor_blink::CursorBlink::default(),
            startup_screen: Some(StartupScreen::new(std::time::Instant::now())),
            start: None,
            start_seen_before: false,
            new_window: None,
            shaders: WindowShaders::new(
                ShaderConfiguration::default(),
                None,
                bmux_render_shaders::Catalog::default(),
            ),
        })
    }

    /// Construct with captured native policy. Does not open a window or write preferences.
    pub fn configured(
        worker: W,
        native: crate::configuration::NativeConfiguration,
        store: Option<crate::zoom_preferences::PreferenceStore>,
    ) -> Result<Self> {
        let mut application = Self::new(worker)?;
        application.present_policy = native.window.present_mode.policy();
        application.shortcuts = crate::window_shortcuts::WindowShortcuts::new(&native.keyboard)?;
        application.alerts = native.alerts.clone();
        application.cursor = native.cursor.clone();
        application.shaders = WindowShaders::new(
            native.shaders.clone(),
            None,
            bmux_render_shaders::Catalog::default(),
        );
        application.notifier = match crate::alerts::Notifier::start() {
            Ok(notifier) => Some(notifier),
            Err(error) => {
                eprintln!("bterm: notifications unavailable: {error}");
                None
            }
        };
        application.typography = crate::window_typography::WindowTypography::new(native, store)?;
        Ok(application)
    }

    fn resize(&mut self, metrics: WindowMetrics) -> Result<()> {
        if self.metrics == Some(metrics) {
            return Ok(());
        }
        self.follow_drawable_sizes(&metrics);
        self.worker.invalidate_presentation();
        self.retry = RetryBudget::default();
        let renderer = self
            .renderer
            .as_mut()
            .context("native renderer is unavailable")?;
        let requested = self
            .typography
            .resolved(std::time::Instant::now(), metrics.scale_factor as f32);
        if let Err(error) = apply_window_typography(
            renderer,
            requested.clone(),
            metrics.scale_factor as f32,
            metrics.physical_size,
        ) {
            // The font stays as it was, which is no reason to close the window.
            eprintln!("bterm: the font cannot follow the window's size: {error}");
        }
        self.applied_typography = Some(requested);
        renderer.resize(metrics.physical_size);
        let (columns, rows) = window_cells(metrics.physical_size, renderer.cell_size())?;
        self.metrics = Some(metrics);
        self.viewport.columns = columns;
        self.viewport.rows = rows;
        self.viewport.advance_generation()?;
        Ok(())
    }

    fn update_typography(
        &mut self,
        context: &mut WindowContext<'_>,
        now: std::time::Instant,
    ) -> Result<()> {
        let next = self
            .typography
            .resolved(now, context.metrics().scale_factor as f32);
        let animating = self.typography.animating(now);
        let step = self
            .renderer
            .as_ref()
            .zip(self.applied_typography.as_ref())
            .and_then(|(renderer, applied)| {
                let drawn = renderer.typography().font_size;
                // Drawn larger than asked for: text no smaller fits the cell budget.
                let least = if drawn > applied.font_size {
                    drawn
                } else {
                    0.0
                };
                zoom_step(
                    drawn,
                    renderer.output_scale(),
                    next.font_size.max(least),
                    *applied != next,
                    animating,
                )
            })
            .filter(|_| self.active && !context.metrics().physical_size.is_empty());
        if let Some(ZoomStep::Scale(scale)) = step
            && let Some(renderer) = &mut self.renderer
        {
            // The output shown, stretched: only the settled size is laid out and drawn, and
            // only then does the attachment resize.
            renderer.set_output_scale(scale);
            self.worker.shown_at(renderer.shown_cell_size());
            context.request_redraw();
        }
        if let Some(ZoomStep::Settle) = step
            && let Some(renderer) = &mut self.renderer
        {
            // Even a size change that leaves rows/columns unchanged supersedes
            // queued output and its interaction geometry.
            if let Err(error) = apply_window_typography(
                renderer,
                next.clone(),
                context.metrics().scale_factor as f32,
                context.metrics().physical_size,
            ) {
                eprintln!("bterm: the font size cannot change: {error}");
            }
            self.applied_typography = Some(next);
            let metrics = context.metrics();
            (self.viewport.columns, self.viewport.rows) =
                window_cells(metrics.physical_size, renderer.cell_size())?;
            self.viewport.advance_generation()?;
            self.worker.invalidate_presentation();
            context.invalidate_accessibility();
            self.last_output = None;
            self.retained_output = None;
            self.retry = RetryBudget::default();
            self.worker
                .event(PlatformEvent::Resized(metrics), self.viewport)?;
            context.request_redraw();
        }
        if self.active && animating {
            let frame = self.frame_interval(context, now);
            context.request_redraw_at(now + frame);
        }
        Ok(())
    }

    /// One frame of the window's monitor (see [`FrameCadence`]).
    fn frame_interval(
        &mut self,
        context: &WindowContext<'_>,
        now: std::time::Instant,
    ) -> std::time::Duration {
        let mut screen = None;
        let interval = self.cadence.interval(now, || {
            screen = context.monitor_size();
            context.nominal_refresh_millihertz()
        });
        if let Some(screen) = screen {
            self.shaders.set_screen(screen);
        }
        interval
    }

    fn create_renderer(
        &self,
        context: &WindowContext<'_>,
    ) -> std::result::Result<NativeRenderer, RenderError> {
        let metrics = context.metrics();
        let typography = self
            .typography
            .resolved(std::time::Instant::now(), metrics.scale_factor as f32);
        let mut renderer = self.runtime.block_on(NativeRenderer::with_typography(
            std::sync::Arc::new(context.surface_target()),
            RendererOptions {
                size: metrics.physical_size,
                scale_factor: metrics.scale_factor as f32,
                font_size: typography.font_size,
                gpu: self.gpu.clone(),
                pipeline_cache: self.pipeline_cache.clone(),
            },
            typography,
            self.present_policy,
        ))?;
        renderer.set_telemetry_enabled(telemetry::enabled());
        let notifier = context.present_notifier();
        renderer.set_before_present(move || notifier.notify());
        let proxy = context.proxy();
        renderer.decode_images_in_background(move || {
            // A window that cannot be woken is closing.
            let _ = proxy.wake();
        });
        renderer.set_palette(self.palette);
        renderer.set_cursor_options(self.cursor.options());
        renderer.set_focused(self.focused);
        let (mode, latency) = renderer.presentation_config();
        eprintln!(
            "bterm: surface present mode {} ({mode}), max frame latency {latency}",
            renderer.present_mode_name()
        );
        eprintln!("bterm: drawing with {}", renderer.adapter_summary());
        for warning in renderer.adapter_warnings() {
            eprintln!("bterm: {warning}");
        }
        Ok(renderer)
    }

    /// Whether the window has a surface to draw on.
    fn drawable(&self, context: &WindowContext<'_>) -> bool {
        self.active && !context.metrics().physical_size.is_empty()
    }

    /// Rebuild the renderer if an earlier rebuild did not help and its wait is over. A window that
    /// cannot be drawn on keeps the rebuild for the resize that changes that.
    fn rebuild_when_due(&mut self, context: &mut WindowContext<'_>) -> Result<()> {
        if self.drawable(context)
            && self
                .recovery_due
                .reached(std::time::Instant::now(), |at| context.request_wake_at(at))
        {
            self.recover_renderer(context, "an earlier rebuild did not help")?;
        }
        Ok(())
    }

    /// Presentation failed past its retries: rebuild the renderer, now or, where the last rebuild
    /// led to no frame, after a while.
    fn recover(&mut self, context: &mut WindowContext<'_>, reason: &str) -> Result<()> {
        match next_rebuild(self.recovery_attempts, self.recovery_due.is_set()) {
            Rebuild::Now => self.recover_renderer(context, reason),
            Rebuild::After(delay) => {
                eprintln!(
                    "bterm: still failing after a rebuild ({reason}); trying again in {}ms",
                    delay.as_millis()
                );
                let at = std::time::Instant::now() + delay;
                self.recovery_due.set(at);
                context.request_wake_at(at);
                Ok(())
            }
            Rebuild::Waiting => Ok(()),
        }
    }

    /// Presentation failed past its retries: rebuild the renderer (a lost device or surface
    /// is the usual cause) instead of closing the window, keeping the attachment alive. The
    /// window title says so until a frame is shown again. A failed rebuild is tried again
    /// later, backing off to a few seconds.
    fn recover_renderer(&mut self, context: &mut WindowContext<'_>, reason: &str) -> Result<()> {
        let now = std::time::Instant::now();
        if !self.drawable(context) {
            return Ok(());
        }
        self.recovery_due.clear();
        self.recovery_attempts = self.recovery_attempts.saturating_add(1);
        eprintln!("bterm: native presentation failing ({reason}); rebuilding the renderer");
        context.set_title(RECOVERING_TITLE);
        self.recovering_title = true;
        self.shaders.device_lost(reason, now);
        self.renderer = None;
        self.metrics = None;
        self.worker.invalidate_presentation();
        context.invalidate_accessibility();
        if let Some(start) = &mut self.start {
            start.tell_again();
        }
        self.last_output = None;
        self.retained_output = None;
        self.retry = RetryBudget::default();
        self.follow_drawable_sizes(&context.metrics());
        let renderer = match self.create_renderer(context) {
            Ok(renderer) => renderer,
            Err(error) => {
                // A lost GPU is given a while to come back, and says how long.
                let delay = match error {
                    RenderError::Unavailable(_, Some(wait)) => wait,
                    _ => recovery_delay(self.recovery_attempts),
                };
                eprintln!(
                    "bterm: renderer rebuild failed: {error}; trying again in {}ms",
                    delay.as_millis()
                );
                self.recovery_due.set(now + delay);
                context.request_wake_at(now + delay);
                return Ok(());
            }
        };
        self.worker
            .set_picture_capabilities(renderer.picture_capabilities());
        self.shaders.renderer_ready(&renderer);
        self.renderer = Some(renderer);
        let metrics = context.metrics();
        self.resize(metrics)?;
        self.worker
            .event(PlatformEvent::Resized(metrics), self.viewport)?;
        context.request_redraw();
        Ok(())
    }

    /// The startup or start screen is shown. That ends only its own failures: output may fail
    /// still, and its rebuilds go on backing off.
    fn own_picture_shown(&mut self, context: &WindowContext<'_>) {
        if self.own_pictures.failing() {
            self.recovered(context);
        }
    }

    /// Something is shown again: presentation works.
    fn recovered(&mut self, context: &WindowContext<'_>) {
        self.own_pictures.shown();
        self.recovery_attempts = 0;
        self.recovery_due.clear();
        if self.recovering_title {
            self.recovering_title = false;
            context.set_title(&self.title);
        }
    }

    /// Whether the startup or start screen may be drawn now: not while it waits for its next
    /// try, or its renderer to be rebuilt.
    fn own_picture_turn(&mut self, context: &WindowContext<'_>, now: std::time::Instant) -> bool {
        !self.recovery_due.is_set()
            && self
                .own_pictures
                .may_draw(now, |at| context.request_wake_at(at))
    }

    /// The `what` could not be shown. Why the renderer has to be rebuilt, if only that helps.
    fn own_picture_failed(
        &mut self,
        context: &WindowContext<'_>,
        what: &str,
        error: &RenderError,
        now: std::time::Instant,
    ) -> Option<String> {
        let say = |line| eprintln!("bterm: {line}");
        match self.own_pictures.failed((what, error), now, say) {
            NextTry::Rebuild => Some(error.to_string()),
            NextTry::At(at) => {
                context.request_wake_at(at);
                None
            }
        }
    }

    /// Whether output waiting now is to be shown now. If not, it is discarded (a window nobody
    /// can see) or left for later, when this window is woken for it.
    fn output_turn(
        &mut self,
        context: &WindowContext<'_>,
        now: std::time::Instant,
    ) -> Result<bool> {
        if let Some(due) = self.pacer.refresh_due() {
            if now >= due {
                self.refresh_outdated()?;
            } else {
                context.request_wake_at(due);
            }
        }
        let Some(output) = self.output.as_ref().filter(|output| output.waiting()) else {
            return Ok(true);
        };
        // A window that opens with its shaders does not show the plain picture first.
        if self.last_output.is_none() {
            startup_timing::mark("first_output");
            if let Some(until) = self.shaders.opening(now) {
                context.request_wake_at(until);
                return Ok(false);
            }
        }
        let limited = self
            .renderer
            .as_ref()
            .is_some_and(NativeRenderer::replaces_frames);
        match self.pacer.turn(now, limited) {
            Turn::Show => return Ok(true),
            Turn::Wait(until) => context.request_wake_at(until),
            Turn::Discard => {
                if output.discard() {
                    self.pacer.discarded(now);
                    if self.pacer.tell_hidden(now) {
                        self.worker.seems_seen(false);
                    }
                }
                if let Some(due) = self.pacer.refresh_due() {
                    context.request_wake_at(due);
                }
            }
        }
        Ok(false)
    }

    /// Ask for a fresh frame if one was discarded since the last shown.
    fn refresh_outdated(&mut self) -> Result<()> {
        if self.pacer.take_outdated() {
            self.worker.retry_presentation(self.viewport.generation)?;
        }
        Ok(())
    }

    /// The window system gave nothing to draw on: nobody can see the window. It is drawn again
    /// once it is seen, with a renderer that has nothing wrong with it.
    fn not_seen(&mut self, context: &WindowContext<'_>, now: std::time::Instant) {
        self.pacer.refused(now);
        if let Some(due) = self.pacer.refresh_due() {
            context.request_wake_at(due);
        }
    }

    /// Until the attachment's first frame, show what the window waits for. It is not a
    /// presentation: nothing in it takes input or settles a receipt. Why the renderer has to be
    /// rebuilt, if it cannot be shown otherwise.
    fn show_startup(
        &mut self,
        context: &mut WindowContext<'_>,
        event: &PlatformEvent,
    ) -> Option<String> {
        if self.start.is_some() {
            return self.show_start(context);
        }
        if self.last_output.is_some() {
            self.startup_screen = None;
        }
        let now = std::time::Instant::now();
        if !self.active || context.metrics().physical_size.is_empty() || self.pacer.hidden(now) {
            return None;
        }
        if self.startup_screen.is_none() || !self.own_picture_turn(context, now) {
            return None;
        }
        let (Some(screen), Some(phase), Some(renderer)) = (
            &mut self.startup_screen,
            self.worker.startup_phase(),
            &mut self.renderer,
        ) else {
            return None;
        };
        let changes = screen.changes_at(now);
        let redraw = matches!(event, PlatformEvent::RedrawRequested) || self.own_pictures.failing();
        if let Some(frame) = screen.next(phase, self.viewport, now, redraw) {
            match renderer.present_shared(frame) {
                Ok(_) => {
                    startup_timing::mark("startup_screen");
                    self.own_picture_shown(context);
                }
                Err(RenderError::Covered) => {
                    self.not_seen(context, now);
                    return None;
                }
                Err(error) => {
                    return self.own_picture_failed(context, "startup screen", &error, now);
                }
            }
        }
        if let Some(at) = changes {
            context.request_wake_at(at);
        }
        None
    }

    /// Begin the start screen when there is something to choose, and end it once the session it
    /// led into can show.
    fn advance_start(&mut self, now: std::time::Instant) {
        if let Some(screen) = self.worker.start_offer() {
            // A second offer comes when the first choice did not work.
            let seen = self.start_seen_before || self.start.is_some();
            self.start = Some(start_view::StartView::new(screen, seen, now));
        }
        let ready = self
            .output
            .as_ref()
            .is_some_and(NativeOutputReceiver::waiting);
        if self
            .start
            .as_ref()
            .is_some_and(|start| start.done(ready, now))
        {
            self.start = None;
            startup_timing::mark("start_screen_done");
        }
    }

    /// Draw the start screen's next picture. Returns as [`Self::show_startup`].
    fn show_start(&mut self, context: &mut WindowContext<'_>) -> Option<String> {
        let now = std::time::Instant::now();
        let metrics = context.metrics();
        if !self.active || metrics.physical_size.is_empty() || self.pacer.hidden(now) {
            return None;
        }
        if !self.own_picture_turn(context, now) {
            return None;
        }
        let (Some(start), Some(renderer)) = (&mut self.start, &mut self.renderer) else {
            return None;
        };
        let still = self.shaders.wants_no_motion(now);
        match start.draw(renderer, metrics, still, now) {
            Ok(None) => startup_timing::mark("start_screen"),
            Ok(Some(decision)) => self.worker.start_decided(decision),
            Err(RenderError::Covered) => {
                self.not_seen(context, now);
                return None;
            }
            Err(error) => {
                return self.own_picture_failed(context, "start screen", &error, now);
            }
        }
        self.own_picture_shown(context);
        let (Some(start), Some(renderer)) = (&mut self.start, &self.renderer) else {
            return None;
        };
        if start.moves(self.focused, now) {
            context.request_redraw();
        }
        let cell = renderer.cell_size();
        let size = metrics.physical_size;
        if let Some(scene) = start.news() {
            self.semantic_generation = self.semantic_generation.saturating_add(1);
            let covered = |pixels: u32, cell: f32| (pixels as f32 / cell).ceil() as u16;
            if let Err(error) = context.commit_accessibility(
                self.semantic_generation,
                scene,
                bterm_native_platform::accessibility::AccessibilityGeometry {
                    clip: bmux_tui::geometry::Rect::new(
                        0,
                        0,
                        covered(size.width, cell[0]),
                        covered(size.height, cell[1]),
                    ),
                    origin_x: 0.0,
                    origin_y: 0.0,
                    cell_width: f64::from(cell[0]),
                    cell_height: f64::from(cell[1]),
                },
            ) {
                context.invalidate_accessibility();
                eprintln!("bterm: accessibility of the start screen rejected: {error:?}");
            }
        }
        None
    }

    /// Whether `event` was for the start screen.
    fn start_input(&mut self, context: &WindowContext<'_>, event: &PlatformEvent) -> bool {
        let Some(start) = &mut self.start else {
            return false;
        };
        let now = std::time::Instant::now();
        match event {
            PlatformEvent::Input(input) => {
                if let Some(decision) = start.input(input, now) {
                    self.worker.start_decided(decision);
                }
                context.request_redraw();
                true
            }
            PlatformEvent::Focused(_) | PlatformEvent::Resized(_) => {
                start.stir(now);
                context.request_redraw();
                false
            }
            _ => false,
        }
    }

    fn suspend_projection(&mut self, context: &mut WindowContext<'_>) -> Result<()> {
        self.active = false;
        self.worker.invalidate_presentation();
        context.invalidate_accessibility();
        // A suspended surface no longer owns a visible pointer target. In
        // particular, do not leave an OSC 22 hidden cursor active on resume
        // while waiting for the next committed presentation.
        context.set_pointer_icon(native_pointer_icon(
            bmux_attach_pipeline::pointer_shape::ResolvedPointerShape::Shape(
                bmux_terminal_protocol::pointer_shape::PointerShape::Default,
            ),
        ));
        self.link_hover = false;
        self.retry = RetryBudget::default();
        self.viewport.advance_generation()?;
        self.worker.event(PlatformEvent::Suspended, self.viewport)?;
        self.reject_pending("native surface suspended");
        Ok(())
    }

    fn dispatch(&mut self, context: &mut WindowContext<'_>, event: PlatformEvent) -> Result<()> {
        self.idle.dispatched();
        let now = std::time::Instant::now();
        // A wake comes once everything that waited was taken.
        let caught_up = matches!(event, PlatformEvent::Wake | PlatformEvent::FrameShown);
        // Nothing need have woken the window while it was hidden.
        let was_hidden = self.pacer.surely_hidden(now);
        if self.pacer.note(&event, context.unanswered_frame(), now) {
            if was_hidden {
                self.shaders.unseen();
            }
            // Seen again: what it showed last, then what it missed.
            context.request_redraw();
            if self.pacer.take_told() {
                self.worker.seems_seen(true);
            }
            self.refresh_outdated()?;
        }
        let event = match event {
            // There may be output waiting for it.
            PlatformEvent::FrameShown => PlatformEvent::Wake,
            event => event,
        };
        self.limit_pane_zoom(context, now)?;
        // What the pointer is over changes as it moves, and as output replaces the frame.
        let pointer_target_changed = matches!(
            event,
            PlatformEvent::Input(bmux_frontend_runtime::input::InputEvent::PointerMoved { .. })
                | PlatformEvent::Wake
                | PlatformEvent::RedrawRequested
        );
        if let PlatformEvent::Input(input) = &event {
            self.shaders.input(input, now);
        }
        match &event {
            PlatformEvent::Focused(focused) => self.set_focused(context, *focused),
            PlatformEvent::Input(bmux_frontend_runtime::input::InputEvent::Key(_)) => {
                self.note_cursor_activity(now);
            }
            _ => {}
        }
        let consumed =
            self.window_action(context, &event, now)? || self.start_input(context, &event);
        self.typography.poll_save(now);
        if let Some(native) = self.worker.take_native_configuration() {
            self.reconfigure(context, native, now)?;
        }
        self.advance_zoom(context, &event, consumed, now)?;
        if consumed {
            self.service_window(context, false);
            return Ok(());
        }
        let after = match event {
            PlatformEvent::Resumed => self.resumed(context)?,
            PlatformEvent::Suspended => {
                self.suspend_projection(context)?;
                self.metrics = None;
                self.shaders.renderer_gone();
                self.renderer = None;
                After::Service
            }
            PlatformEvent::Resized(metrics) => self.resized(context, metrics)?,
            PlatformEvent::CloseRequested => {
                self.close(context);
                After::Service
            }
            event @ (PlatformEvent::Wake | PlatformEvent::RedrawRequested) => {
                self.show(context, &event)?
            }
            event => {
                self.worker.event(event, self.viewport)?;
                After::Service
            }
        };
        if after == After::Done {
            return Ok(());
        }
        if pointer_target_changed {
            self.follow_link(context);
        }
        self.service_window(context, caught_up && !self.shaders.drawn_since(now));
        if self.worker.input_backlogged() {
            context.request_wake_at(std::time::Instant::now() + INPUT_BACKLOG_RETRY);
        }
        self.forward_accessibility(context)
    }

    /// Learn which font sizes the window can be drawn in at its size: zooms end there.
    fn follow_drawable_sizes(&mut self, metrics: &WindowMetrics) {
        if metrics.physical_size.is_empty() {
            return;
        }
        let typography = self.typography.unzoomed();
        let scale = metrics.scale_factor as f32;
        let sizes = self
            .renderer
            .as_ref()
            .map_or_else(
                || CellLayout::new(typography.clone(), scale),
                |renderer| Ok(renderer.cell_layout()),
            )
            .and_then(|layout| {
                let cells = self.renderer.as_ref().map_or(MAX_CELLS, most_cells);
                layout.drawable_sizes(&typography, scale, metrics.physical_size, cells)
            });
        match sizes {
            Ok(sizes) => self.typography.set_drawable(sizes),
            Err(error) => eprintln!("bterm: the limits of zooming are unknown: {error}"),
        }
    }

    /// A pane's text gets as small and as large as the window's own.
    fn limit_pane_zoom(
        &mut self,
        context: &WindowContext<'_>,
        now: std::time::Instant,
    ) -> Result<()> {
        let Some(sizes) = self.typography.drawable() else {
            return Ok(());
        };
        let font = self
            .typography
            .resolved(now, context.metrics().scale_factor as f32)
            .font_size;
        let [smallest, largest] = sizes.map(|size| f64::from(size) * 1000.0 / f64::from(font));
        self.worker.pane_zoom_range(
            crate::pane_zoom::scale_millis(smallest.ceil())
                ..=crate::pane_zoom::scale_millis(largest.floor()),
            now,
        )
    }

    /// Do what `event` asks of the window itself: its shortcuts and zooms. Whether it was that,
    /// and so is not the attachment's.
    fn window_action(
        &mut self,
        context: &mut WindowContext<'_>,
        event: &PlatformEvent,
        now: std::time::Instant,
    ) -> Result<bool> {
        let input = match event {
            PlatformEvent::Input(input) => input,
            PlatformEvent::Focused(false) | PlatformEvent::Suspended => {
                self.typography.reset_input();
                self.zoom_label.close();
                return Ok(false);
            }
            _ => return Ok(false),
        };
        if let Some(shortcut) = self.shortcuts.input(input) {
            match shortcut {
                Some(crate::window_shortcuts::WindowAction::ToggleFullscreen) => {
                    context.toggle_fullscreen();
                }
                Some(crate::window_shortcuts::WindowAction::ToggleMaximized) => {
                    context.toggle_maximized();
                }
                Some(crate::window_shortcuts::WindowAction::NewWindow) => {
                    if let Some(arguments) = &self.new_window {
                        launch::open_window(arguments.clone());
                    }
                }
                None => {}
            }
            return Ok(true);
        }
        if let Some(action) = self.typography.scoped_input(input, now)? {
            let hovered = matches!(
                input,
                bmux_frontend_runtime::input::InputEvent::Scroll { .. }
            );
            let zoomed = match action.scope {
                ZoomScope::Window => Some(self.typography.zoomed()),
                ZoomScope::Pane if hovered => {
                    self.zoom_pane(context, action.action, PaneAt::Pointer, now)?
                }
                ZoomScope::Pane => self.zoom_pane(context, action.action, PaneAt::Focus, now)?,
            };
            match (action.action, zoomed) {
                (ZoomAction::Consume, _) | (_, None) => {}
                (ZoomAction::Edit, Some(zoomed)) => self.zoom_label.edit(zoomed, now),
                (_, Some(zoomed)) => self.zoom_label.show(zoomed, now),
            }
            return Ok(true);
        }
        match self.zoom_label.input(input, self.zoom_label_area, now) {
            ZoomTurn::Pass => return Ok(false),
            ZoomTurn::Taken => {}
            ZoomTurn::Zoom(Of::Window, action) => {
                self.typography.zoom(action, now)?;
                self.zoom_label.show(self.typography.zoomed(), now);
            }
            ZoomTurn::Everywhere(size) => {
                self.typography.zoom(ZoomAction::SetSize(size), now)?;
                self.zoom_label.show(self.typography.zoomed(), now);
                if let Some(Err(error)) = self.shared_zoom.as_ref().map(|shared| shared.ask(size)) {
                    eprintln!("bterm: other windows could not be told the text size: {error}");
                }
            }
            ZoomTurn::Zoom(Of::Pane(at), action) => {
                if let Some(zoomed) = self.zoom_pane(context, action, PaneAt::Cell(at), now)? {
                    self.zoom_label.show(zoomed, now);
                }
            }
        }
        Ok(true)
    }

    fn zoom_pane(
        &mut self,
        context: &WindowContext<'_>,
        action: ZoomAction,
        at: PaneAt,
        now: std::time::Instant,
    ) -> Result<Option<Zoomed>> {
        let base = self
            .typography
            .resolved(now, context.metrics().scale_factor as f32)
            .font_size;
        self.worker
            .pane_zoom_action(action, at, f64::from(base), now)
    }

    /// Show the zoom as a number while it changes or is typed.
    fn show_zoom(&mut self, context: &WindowContext<'_>, now: std::time::Instant) {
        let still = self.typography.still();
        let shows = self.active && (self.typography.show_scale || self.zoom_label.typing());
        let shown = self.zoom_label.opacity(still, now).filter(|_| shows);
        let (Some(renderer), size) = (&mut self.renderer, context.metrics().physical_size) else {
            return;
        };
        let label = shown
            .zip(self.zoom_label.lines())
            .map(|((opacity, _), lines)| {
                let (text, note, typed) = lines;
                let cell = renderer.cell_size();
                bterm_native_renderer::Label {
                    caret: typed.then_some(text.len()),
                    text,
                    note: note.map(Into::into),
                    middle: match self.zoom_label.of() {
                        Some(Of::Pane(at)) => [at[0] as f32 * cell[0], at[1] as f32 * cell[1]],
                        _ => [size.width as f32 / 2.0, size.height as f32 / 2.0],
                    },
                    opacity,
                }
            });
        match renderer.set_label(label.as_ref()) {
            Ok((area, changed)) => {
                self.zoom_label_failing = false;
                self.zoom_label_area = area;
                if changed {
                    context.request_redraw();
                }
            }
            // Asked for with every frame while it shows: said once.
            Err(error) => {
                if !std::mem::replace(&mut self.zoom_label_failing, true) {
                    eprintln!("bterm: cannot show the zoom: {error}");
                }
            }
        }
        if let Some((_, Some(due))) = shown {
            let frame = self.frame_interval(context, now);
            context.request_wake_at(due.max(now + frame));
        }
    }

    /// Take the window's changed settings while it is open.
    fn reconfigure(
        &mut self,
        context: &mut WindowContext<'_>,
        native: crate::configuration::NativeConfiguration,
        now: std::time::Instant,
    ) -> Result<()> {
        let pane_policy = native.zoom.clone();
        self.cursor = native.cursor.clone();
        self.palette.cursor = native
            .cursor
            .color
            .as_deref()
            .and_then(bmux_terminal_protocol::parse_hex_color);
        self.palette.cursor_text = native
            .cursor
            .text_color
            .as_deref()
            .and_then(bmux_terminal_protocol::parse_hex_color);
        self.shaders.set_palette(&self.palette);
        self.shaders.set_configuration(native.shaders.clone());
        if let Some(renderer) = &mut self.renderer {
            renderer.set_cursor_options(self.cursor.options());
            renderer.set_palette(self.palette);
        }
        let dpi = context.metrics().scale_factor as f32;
        let renderer = &mut self.renderer;
        if let Err(error) = self.typography.reconfigure(native, now, dpi, |typography| {
            if let Some(renderer) = renderer {
                apply_window_typography(
                    renderer,
                    typography.clone(),
                    dpi,
                    context.metrics().physical_size,
                )?;
            }
            Ok(())
        }) {
            eprintln!("bterm: native typography reload rejected: {error}");
        } else {
            self.worker.reconfigure_pane_zoom(pane_policy, now)?;
            if self.renderer.is_some() {
                // Renderer validation above is transactional. Force the same
                // generation transition even if the candidate has equal metrics.
                self.metrics = None;
                self.resize(context.metrics())?;
                self.worker.invalidate_presentation();
                context.invalidate_accessibility();
                self.last_output = None;
                self.retained_output = None;
                self.worker
                    .event(PlatformEvent::Resized(context.metrics()), self.viewport)?;
            }
        }
        context.request_redraw();
        Ok(())
    }

    /// Take the zooms of the window and its panes their next step, and ask for the one after.
    fn advance_zoom(
        &mut self,
        context: &mut WindowContext<'_>,
        event: &PlatformEvent,
        consumed: bool,
        now: std::time::Instant,
    ) -> Result<()> {
        if let Some(size) = self.shared_zoom.as_ref().and_then(|shared| shared.take()) {
            let before = self.typography.zoomed();
            self.typography.zoom(ZoomAction::SetSize(size), now)?;
            let after = self.typography.zoomed();
            // The window it was asked for in has it already.
            if before != after {
                self.zoom_label.show(after, now);
            }
        }
        if self.active && self.worker.tick_pane_zoom(now)? {
            let frame = self.frame_interval(context, now);
            context.request_redraw_at(now + frame);
        }
        let visual_pending = self.renderer.as_ref().is_some_and(|renderer| {
            // Output left stretched is unsettled too, even back at the size it was drawn at.
            renderer.output_scale() != 1.0
                || self.applied_typography.as_ref()
                    != Some(
                        &self
                            .typography
                            .resolved(now, context.metrics().scale_factor as f32),
                    )
        });
        let geometry_committed = self
            .last_output
            .is_some_and(|identity| identity.viewport_generation == self.viewport.generation);
        if (consumed || matches!(event, PlatformEvent::RedrawRequested)) && geometry_committed {
            self.update_typography(context, now)?;
        } else if self.active && (visual_pending || self.typography.animating(now)) {
            // Coalesce target changes while one generation is being prepared.
            // Do not continuously supersede a slow compositor's pending output.
            let frame = self.frame_interval(context, now);
            context.request_redraw_at(now + frame);
        }
        if self.typography.save_pending() {
            context.request_redraw_at(now + SAVE_POLL);
        }
        self.show_zoom(context, now);
        Ok(())
    }

    /// The window has a surface: draw on it, and start the attachment the first time.
    fn resumed(&mut self, context: &mut WindowContext<'_>) -> Result<After> {
        startup_timing::mark("window_opened");
        self.cadence.invalidate();
        context.set_ime_enabled(true);
        let metrics = context.metrics();
        let renderer = self
            .create_renderer(context)
            .context("initialize native renderer")?;
        self.worker
            .set_picture_capabilities(renderer.picture_capabilities());
        let proxy = context.proxy();
        let wake = move || {
            // A window that cannot be woken is closing.
            let _ = proxy.wake();
        };
        if let Some(shared) = &mut self.shared_zoom {
            shared.start(wake.clone());
        }
        self.shaders.set_wake(wake);
        self.shaders.set_palette(&self.palette);
        self.shaders.renderer_ready(&renderer);
        self.renderer = Some(renderer);
        self.recovery_due.clear();
        startup_timing::mark("renderer_ready");
        self.resize(metrics)?;
        self.active = true;
        if self.output.is_none() {
            let (output, receiver) = output_channel(context.proxy());
            self.output = Some(receiver);
            self.worker.set_shader_link(self.shaders.link());
            self.worker.start(output, self.viewport)?;
        } else {
            self.worker.event(PlatformEvent::Resumed, self.viewport)?;
        }
        if metrics.physical_size.is_empty() {
            self.suspend_projection(context)?;
        }
        context.request_redraw();
        Ok(After::Service)
    }

    fn resized(
        &mut self,
        context: &mut WindowContext<'_>,
        metrics: WindowMetrics,
    ) -> Result<After> {
        self.cadence.invalidate();
        // Resume already installed these metrics before starting the
        // attachment. Winit may repeat them immediately (and later).
        // Do not revoke a valid presentation or resend its generation.
        if !projection_resize_needed(self.metrics, metrics, self.active) {
            context.request_redraw();
            return Ok(After::Done);
        }
        self.worker.invalidate_presentation();
        context.invalidate_accessibility();
        if self.renderer.is_some() {
            self.resize(metrics)?;
        }
        match after_resize(
            metrics.physical_size.is_empty(),
            self.renderer.is_some(),
            self.recovery_due.is_set(),
        ) {
            NewSize::Suspend => self.suspend_projection(context)?,
            NewSize::Draw => {
                self.active = true;
                self.worker
                    .event(PlatformEvent::Resized(metrics), self.viewport)?;
            }
            NewSize::AwaitRebuild => {
                self.active = true;
                self.rebuild_when_due(context)?;
            }
        }
        context.request_redraw();
        Ok(After::Service)
    }

    fn close(&mut self, context: &mut WindowContext<'_>) {
        self.save_preferences(context);
        if let Some(output) = &self.output {
            output.close();
        }
        self.worker.detach();
        context.exit();
    }

    /// What the next window starts with.
    fn save_preferences(&mut self, context: &WindowContext<'_>) {
        self.remember_size(context);
        self.typography.flush();
        self.worker.flush_pane_zoom();
    }

    /// Show what there is to show: output that waits, or on a redraw what was shown last.
    fn show(&mut self, context: &mut WindowContext<'_>, event: &PlatformEvent) -> Result<After> {
        if self.worker.check()? {
            self.save_preferences(context);
            context.exit();
            return Ok(After::Done);
        }
        self.rebuild_when_due(context)?;
        if self.retry.take_due(std::time::Instant::now()) {
            self.worker.retry_presentation(self.viewport.generation)?;
        }
        let mut recover = None;
        let now = std::time::Instant::now();
        let frame = self.frame_interval(context, now);
        self.advance_start(now);
        // The session shows once the start screen is wholly inside it.
        let show = self.output_turn(context, now)? && self.start.is_none();
        if let Some(output) = &self.output {
            if let Some(pending) = show.then(|| output.try_recv()).flatten() {
                recover = self.show_output(context, pending, event, frame, now);
            } else if self.start.is_none() {
                self.show_again(context, event, now)?;
            }
        }
        // Images decoded since the output was shown: show it again with them. Not after
        // a redraw, which showed them unless other output is on its way.
        if matches!(event, PlatformEvent::Wake)
            && self
                .renderer
                .as_ref()
                .is_some_and(NativeRenderer::images_ready)
        {
            context.request_redraw();
        }
        let failed = self.show_startup(context, event);
        if let Some(reason) = recover.or(failed) {
            self.recover(context, &reason)?;
        }
        // Once output stops, no frame comes to give back what it needed.
        if let Some(renderer) = &mut self.renderer
            && let Some(due) = renderer.release_idle(std::time::Instant::now())
        {
            context.request_wake_at(due);
        }
        Ok(After::Service)
    }

    /// Show `pending` and settle its receipt. Why the renderer has to be rebuilt, if showing
    /// failed too often.
    fn show_output(
        &mut self,
        context: &mut WindowContext<'_>,
        pending: PendingOutput,
        event: &PlatformEvent,
        frame: std::time::Duration,
        now: std::time::Instant,
    ) -> Option<String> {
        bmux_plugin_sdk::perf_telemetry::trace::mark("bterm.output_received", |fields| {
            fields.insert("revision".into(), pending.identity().revision.into());
        });
        let superseded = pending.identity().viewport_generation < self.viewport.generation;
        // The window lost what it showed: shown again even if nothing changed.
        let exposed = matches!(event, PlatformEvent::RedrawRequested);
        let mut shown = Shown::default();
        let accepted = pending.present_with_telemetry(|delivery, telemetry| {
            match self.draw(context, delivery, telemetry, exposed, frame) {
                Ok(drawn) => {
                    shown = drawn;
                    Ok(Output::Shown)
                }
                Err(PresentError::Render(RenderError::Covered)) => Ok(Output::Covered),
                Err(error) => Err(error.to_string()),
            }
        });
        // The receipt was settled before this optional diagnostic output.
        if let Some(output) = &self.output {
            telemetry::report_presentations(
                output,
                self.renderer.as_ref(),
                || self.worker.input_queue_metrics(),
                || context.nominal_refresh_millihertz(),
            );
        }
        if accepted == Ok(Output::Covered) {
            self.not_seen(context, now);
            return None;
        }
        let Err(error) = accepted else {
            let beat = self.pacer.interval(frame);
            self.pacer.shown(now, beat, shown.drawn);
            self.retry = RetryBudget::default();
            if shown.cursor_changed {
                self.note_cursor_activity(std::time::Instant::now());
            }
            self.recovered(context);
            return None;
        };
        // A resize supersedes queued output without indicating a
        // renderer failure. Reject its receipt, but let the queued
        // geometry update converge without spending recovery retries.
        if superseded || !self.active || context.metrics().physical_size.is_empty() {
            return None;
        }
        let Some(delay) = self.retry.schedule(std::time::Instant::now()) else {
            return Some(error);
        };
        eprintln!(
            "bterm: {error}; retry {}/{PRESENT_RETRIES} in {}ms (viewport={}, surface={:?})",
            self.retry.attempts,
            delay.as_millis(),
            self.viewport.generation,
            context.metrics().physical_size,
        );
        let proxy = context.proxy();
        let _retry_wake = self.runtime.spawn(async move {
            switchy_async::time::sleep(delay).await;
            let _ = proxy.wake();
        });
        None
    }

    /// Draw `delivery` if the window can show it, and commit to it: what the pointer,
    /// accessibility and input methods refer to from now on.
    fn draw(
        &mut self,
        context: &mut WindowContext<'_>,
        delivery: &PreparedDelivery,
        telemetry: &mut Option<bterm_native_renderer::FrameTelemetry>,
        exposed: bool,
        frame: std::time::Duration,
    ) -> std::result::Result<Shown, PresentError> {
        FrameAdmission {
            drawable: self.active && !context.metrics().physical_size.is_empty(),
            viewport: self.viewport,
            displayed: self.last_output,
        }
        .check(delivery.identity, delivery.prepared.buffer().area())?;
        let renderer = self.renderer.as_mut().ok_or(PresentError::NoRenderer)?;
        // A cursor that moved shows at once. One that did not goes on
        // blinking, whatever else is drawn around it.
        let cursor_changed = self
            .retained_output
            .as_ref()
            .is_none_or(|shown| shown.prepared.cursor() != delivery.prepared.cursor());
        if cursor_changed {
            renderer.set_cursor_blink_on(true);
        }
        shade(
            &mut self.shaders,
            renderer,
            delivery,
            self.metrics,
            std::time::Instant::now(),
        );
        let prepared = std::sync::Arc::clone(&delivery.prepared);
        let rendered = if exposed {
            renderer.present_exposure(prepared)
        } else {
            renderer.present_shared(prepared)
        };
        *telemetry = renderer.last_frame_telemetry();
        let drawn = rendered?.drawn;
        bmux_plugin_sdk::perf_telemetry::trace::mark("bterm.presented", |fields| {
            fields.insert("revision".into(), delivery.identity.revision.into());
        });
        startup_timing::mark("first_frame");
        self.last_output = Some(delivery.identity);
        self.idle.presents += 1;
        if let Some(pointer) = delivery.pointer_shape {
            self.presented_pointer = native_pointer_icon(pointer);
            if !self.link_hover {
                context.set_pointer_icon(self.presented_pointer);
            }
        }
        self.retained_output = Some(delivery.clone());
        let glass = self.shaders.glass();
        self.worker.seen_through(glass);
        self.worker
            .presented(delivery.identity, self.viewport, renderer.shown_cell_size());
        // Accessibility and input methods get the settled geometry: a
        // zoom moves for a moment, and tells them nothing when it ends.
        let cell = renderer.cell_size();
        self.worker.presented_output(delivery);
        // The receipt lets CLI publish its committed target after
        // this callback returns. Poll restoration on a later turn.
        // A wake, not a redraw: a redraw would present this frame again.
        context.request_wake_at(std::time::Instant::now() + frame);
        self.semantic_generation = self.semantic_generation.saturating_add(1);
        let bent = (!glass.is_flat()).then(|| bent_semantics(delivery, glass));
        if let Err(error) = context.commit_projected_accessibility(
            self.semantic_generation,
            delivery.prepared.semantics(),
            bterm_native_platform::accessibility::AccessibilityGeometry {
                clip: delivery.prepared.buffer().area(),
                origin_x: 0.0,
                origin_y: 0.0,
                cell_width: f64::from(cell[0]),
                cell_height: f64::from(cell[1]),
            },
            bent.as_ref().map(Projection::Shown).or_else(|| {
                delivery
                    .prepared
                    .projected_metadata()
                    .map(|metadata| Projection::Cells(&metadata.semantics))
            }),
        ) {
            context.invalidate_accessibility();
            eprintln!("bterm: accessibility projection rejected: {error:?}");
        }
        if let Some(pixels) = delivery
            .prepared
            .ime_cursor_bounds()
            .map(|bounds| bent_bounds(bounds, glass))
            .and_then(|bounds| bounds.pixel_cover([f64::from(cell[0]), f64::from(cell[1])]))
        {
            // Native viewport bounds constrain these finite pixel covers.
            context.set_ime_cursor_area(bterm_native_platform::PhysicalRect {
                x: pixels[0] as i32,
                y: pixels[1] as i32,
                width: pixels[2] as u32,
                height: pixels[3] as u32,
            });
        }
        Ok(Shown {
            drawn,
            cursor_changed,
        })
    }

    /// Exposure redraws replay the actual retained output;
    /// they never acknowledge a new interaction revision.
    fn show_again(
        &mut self,
        context: &WindowContext<'_>,
        event: &PlatformEvent,
        now: std::time::Instant,
    ) -> Result<()> {
        if replay_retained(
            event,
            self.active,
            !context.metrics().physical_size.is_empty(),
            self.retained_output
                .as_ref()
                .map(|output| output.identity.viewport_generation),
            self.viewport.generation,
        ) && !self.pacer.hidden(now)
            && let (Some(renderer), Some(retained)) = (&mut self.renderer, &self.retained_output)
        {
            shade(&mut self.shaders, renderer, retained, self.metrics, now);
            self.worker.seen_through(self.shaders.glass());
            match renderer.present_exposure(std::sync::Arc::clone(&retained.prepared)) {
                Ok(_) => self.idle.replays += 1,
                Err(RenderError::Covered) => self.not_seen(context, now),
                Err(error) => {
                    // Not fatal: drop the retained frame and ask for a fresh one,
                    // whose failures go through the retry and recovery path.
                    eprintln!("bterm: exposure redraw failed: {error}");
                    self.retained_output = None;
                    self.worker.retry_presentation(self.viewport.generation)?;
                }
            }
        }
        Ok(())
    }

    /// The pointer looks like it can click while it is over a link.
    fn follow_link(&mut self, context: &mut WindowContext<'_>) {
        let hovering = self.worker.hovering_link(self.viewport);
        if hovering != self.link_hover {
            self.link_hover = hovering;
            context.set_pointer_icon(if hovering {
                Some(bterm_native_platform::CursorIcon::Pointer)
            } else {
                self.presented_pointer
            });
        }
    }

    /// Pass on what assistive technology asked of the output shown last.
    fn forward_accessibility(&mut self, context: &mut WindowContext<'_>) -> Result<()> {
        let last = self.last_output;
        if last.is_none() && self.start.is_none() {
            return Ok(());
        }
        let actions = context
            .take_accessibility_actions()
            .unwrap_or_else(|error| {
                // More than can be queued: all of them were dropped.
                eprintln!("bterm: accessibility actions dropped: {error:?}");
                Vec::new()
            });
        for action in actions {
            if action.generation != self.semantic_generation {
                continue;
            }
            if let Some(start) = &mut self.start {
                let now = std::time::Instant::now();
                if let Some(decision) = start.press(&action.semantic_id, now) {
                    self.worker.start_decided(decision);
                }
                context.request_redraw();
            } else if let Some(last) = last {
                self.worker.accessibility(last, action)?;
            }
        }
        Ok(())
    }

    /// Save the window's size for the next window (`[bterm.window].remember_size`), unless the
    /// screen chose it (maximized, fullscreen).
    fn remember_size(&self, context: &WindowContext<'_>) {
        self.shaders.save();
        let Some(file) = &self.size_file else {
            return;
        };
        if context.fills_screen() {
            return;
        }
        let size = context.logical_size();
        if let Err(error) = crate::window_size::save(
            file,
            crate::window_size::RememberedSize {
                width: size.width,
                height: size.height,
            },
        ) {
            eprintln!("bterm: window size not remembered: {error}");
        }
    }

    /// Take what the attachment has for the window itself: a new title, and alerts to ring.
    /// `free` is whether shaders that move may draw now (see [`Self::service_shaders`]).
    fn service_window(&mut self, context: &mut WindowContext<'_>, free: bool) {
        if let Some(title) = self.worker.take_title() {
            self.title = title;
            if !self.recovering_title {
                context.set_title(&self.title);
            }
        }
        let now = std::time::Instant::now();
        let alerts = self.worker.take_alerts();
        if !alerts.is_empty() {
            self.shaders.bell(now);
            let plan = self.alerts.plan(alerts, context.has_focus());
            if plan.attention {
                context.request_attention(Some(bterm_native_platform::Attention::Informational));
            }
            if let Some(notifier) = &self.notifier {
                if plan.bell_command {
                    notifier.run(&self.alerts.bell_command);
                }
                for (title, body) in plan.notifications {
                    notifier.notify(title, body);
                }
            }
            if plan.flash {
                self.flash(context, true, now);
            }
        }
        if self
            .flash_until
            .reached(now, |until| context.request_wake_at(until))
        {
            self.flash(context, false, now);
        }
        self.service_blink(context, now);
        self.service_shaders(context, now, free);
    }

    /// Give shaders that move their next frame, or ask to be woken for it. Unless `free`, they
    /// wait for the wake that follows the events waiting: a look whose frames take longer than
    /// they last is always due, and would otherwise draw one after every key.
    fn service_shaders(
        &mut self,
        context: &mut WindowContext<'_>,
        now: std::time::Instant,
        free: bool,
    ) {
        let frame = self.frame_interval(context, now);
        let drawable = self.drawable(context);
        let visible = drawable && !self.pacer.hidden(now);
        if !drawable || self.pacer.surely_hidden(now) {
            self.shaders.unseen();
        }
        // One frame at a time: the answer to the last one wakes the window.
        let answered = context.unanswered_frame().is_none();
        match shader_turn(
            self.shaders.service(now, frame, visible),
            now,
            answered,
            free,
        ) {
            ShaderTurn::Draw => {
                self.repaint_retained(context);
                // The one after it, unless showing it failed.
                if let Some(next) = self.shaders.service(now, frame, visible)
                    && next > now
                {
                    context.request_wake_at(next);
                }
            }
            ShaderTurn::Wake(at) => context.request_wake_at(at),
            ShaderTurn::Nothing => {}
        }
        let graph = self
            .renderer
            .as_ref()
            .and_then(NativeRenderer::shader_graph);
        if let Some(graph) = graph {
            self.shaders.measured(graph);
        }
        self.shaders.tell(graph, now);
    }

    /// A key, or output that moved the cursor: a blinking one shows now, and blinks a while longer. This pass
    /// paints it ([`Self::service_window`]).
    fn note_cursor_activity(&mut self, now: std::time::Instant) {
        self.blink.activity(
            now,
            std::time::Duration::from_secs(self.cursor.blink_timeout_seconds),
        );
    }

    /// Blink the cursor: show and hide it every interval while it blinks (its program or
    /// `[bterm.cursor].blink` asks, the window has focus, and there was a key or the
    /// cursor moved lately). A cursor that stops blinking shows steadily; nothing then wakes the window.
    fn service_blink(&mut self, context: &mut WindowContext<'_>, now: std::time::Instant) {
        let Some(renderer) = &mut self.renderer else {
            return;
        };
        let blinks = self.active
            && !self.pacer.hidden(now)
            && self
                .retained_output
                .as_ref()
                .is_some_and(|retained| renderer.cursor_blinks(&retained.prepared));
        let step = self.blink.step(
            now,
            std::time::Duration::from_millis(self.cursor.blink_interval_ms),
            blinks,
            renderer.cursor_blink_on(),
        );
        if let Some(shown) = step.shown {
            renderer.set_cursor_blink_on(shown);
            self.repaint_retained(context);
        }
        if let Some(wake) = step.wake_at {
            context.request_wake_at(wake);
        }
    }

    /// The window gained or lost focus: its cursor is solid or hollow.
    fn set_focused(&mut self, context: &mut WindowContext<'_>, focused: bool) {
        self.focused = focused;
        self.shaders.set_focused(focused, std::time::Instant::now());
        if let Some(renderer) = &mut self.renderer {
            renderer.set_focused(focused);
        }
        if focused {
            self.note_cursor_activity(std::time::Instant::now());
        }
        self.repaint_retained(context);
    }

    /// Show the retained output again, as it is drawn now (cursor, visual bell): no new
    /// interaction revision.
    fn repaint_retained(&mut self, context: &mut WindowContext<'_>) {
        // Drawn when the window is seen again, if not now.
        if !self.active
            || context.metrics().physical_size.is_empty()
            || self.pacer.hidden(std::time::Instant::now())
        {
            return;
        }
        if let (Some(renderer), Some(retained)) = (&mut self.renderer, &self.retained_output)
            && retained.identity.viewport_generation == self.viewport.generation
        {
            shade(
                &mut self.shaders,
                renderer,
                retained,
                self.metrics,
                std::time::Instant::now(),
            );
            let shown = renderer.present_exposure(std::sync::Arc::clone(&retained.prepared));
            // A shader that moves may move what is under the pointer.
            self.worker.seen_through(self.shaders.glass());
            let Err(error) = shown else {
                return;
            };
            if matches!(error, RenderError::Covered) {
                self.not_seen(context, std::time::Instant::now());
                return;
            }
            // Nothing else may ever repaint: ask for a fresh frame, whose failures are retried.
            eprintln!("bterm: repaint failed: {error}");
            self.retained_output = None;
            if let Err(error) = self.worker.retry_presentation(self.viewport.generation) {
                eprintln!("bterm: no fresh frame requested: {error}");
            }
        }
    }

    /// Show (`on`) or end the visual bell, repainting the retained output with it.
    fn flash(&mut self, context: &mut WindowContext<'_>, on: bool, now: std::time::Instant) {
        // A window that cannot draw now still ends its flash, or it would show when it can.
        let on = on && self.active && !context.metrics().physical_size.is_empty();
        let Some(renderer) = &mut self.renderer else {
            self.flash_until.clear();
            return;
        };
        renderer.set_flash(on.then_some(VISUAL_BELL_COLOR));
        if on {
            // The pass that starts it asks for the wake that ends it, as every later one does.
            self.flash_until.set(now + crate::alerts::VISUAL_BELL);
        } else {
            self.flash_until.clear();
        }
        self.repaint_retained(context);
    }

    fn reject_pending(&self, reason: &str) {
        if let Some(output) = &self.output {
            while let Some(pending) = output.try_recv() {
                let _ = pending.present(|_| Err(reason.into()));
            }
        }
    }
}

impl<W: AttachWorker> WindowApplication for Application<W> {
    fn ready_to_show(&self) -> bool {
        // A hidden Metal surface cannot acquire a drawable. Show after successful
        // native initialization, not after the first GPU presentation. Visibility
        // grants no interaction authority: only successful output sets last_output.
        self.active
    }

    fn event(
        &mut self,
        context: &mut WindowContext<'_>,
        event: PlatformEvent,
    ) -> Result<(), PlatformError> {
        self.dispatch(context, event)
            .map_err(|error| PlatformError::Application(format!("{error:#}")))
    }
}

impl<W: AttachWorker> Drop for Application<W> {
    fn drop(&mut self) {
        if let Some(output) = &self.output {
            output.close();
        }
        self.worker.detach();
    }
}

/// Open the real platform host with an existing BMUX frontend integration.
pub fn run_window(worker: impl AttachWorker) -> Result<()> {
    run_window_with_options(worker, WindowOptions::default())
}

fn run_window_with_options(worker: impl AttachWorker, options: WindowOptions) -> Result<()> {
    bterm_native_platform::run(options, Application::new(worker)?).context("run native window")
}

/// What is left to do once an event was handled.
#[derive(Clone, Copy, PartialEq, Eq)]
enum After {
    /// Nothing: the window closes, or nothing changed.
    Done,
    /// What every event ends with: titles, alerts, blinking, accessibility.
    Service,
}

/// What showing a frame did.
#[derive(Clone, Copy, Default)]
struct Shown {
    /// Whether anything was drawn: a frame that changes nothing is not.
    drawn: bool,
    cursor_changed: bool,
}

/// Give `renderer` what the window's shaders draw over `delivery`.
fn shade(
    shaders: &mut WindowShaders,
    renderer: &mut NativeRenderer,
    delivery: &PreparedDelivery,
    metrics: Option<WindowMetrics>,
    now: std::time::Instant,
) {
    let Some(metrics) = metrics else {
        return;
    };
    let scene = shaders.scene(
        &Shot {
            delivery,
            cell: renderer.cell_size(),
            size: [metrics.physical_size.width, metrics.physical_size.height],
            scale_factor: metrics.scale_factor as f32,
            cursor: renderer.cursor_shown(&delivery.prepared),
            blink_on: renderer.cursor_blink_on(),
        },
        now,
    );
    if scene.is_some() {
        startup_timing::mark("first_shaded_frame");
    }
    renderer.set_shaders(scene);
    if let Some(graph) = renderer.shader_graph_mut() {
        graph.set_budget(shaders.budget());
        // Also if this frame is refused: nothing is kept until one is drawn.
        if shaders.forget_before(delivery.identity, now) {
            graph.clear_feedback();
        }
    }
}

/// `bounds` in cells, as shaders show them.
fn bent_bounds(
    bounds: bmux_tui::semantic::ProjectedBounds,
    glass: &bmux_shader_control::Glass,
) -> bmux_tui::semantic::ProjectedBounds {
    if glass.is_flat() {
        return bounds;
    }
    let ([left, top], [right, bottom]) = (bounds.min, bounds.max);
    let [x, y, width, height] = glass
        .shown_bounds([left, top, right - left, bottom - top].map(|side| side as f32))
        .map(f64::from);
    bmux_tui::semantic::ProjectedBounds {
        min: [x.max(0.0), y.max(0.0)],
        max: [x + width, y + height],
    }
}

/// Where assistive technology finds the regions of `delivery`.
fn bent_semantics(
    delivery: &PreparedDelivery,
    glass: &bmux_shader_control::Glass,
) -> std::collections::BTreeMap<String, bmux_tui::semantic::ProjectedBounds> {
    let prepared = &delivery.prepared;
    let clip = prepared.buffer().area();
    let projected = prepared
        .projected_metadata()
        .map(|metadata| &metadata.semantics);
    prepared
        .semantics()
        .regions()
        .iter()
        .filter_map(|region| {
            let bounds = match projected {
                Some(projected) => projected.get(&region.id).copied(),
                None => bmux_tui::semantic::ProjectedBounds::new(
                    region.area,
                    bmux_tui::grid_fragment::GridTransform::new(
                        bmux_tui::geometry::Point::new(0, 0),
                        1000,
                    )?,
                ),
            };
            let shown = bent_bounds(bounds?.clipped(clip)?, glass);
            Some((region.id.clone(), shown))
        })
        .collect()
}

fn projection_resize_needed(
    previous: Option<WindowMetrics>,
    next: WindowMetrics,
    active: bool,
) -> bool {
    !active || previous != Some(next)
}

// A wake services queued work and retries, never an exposure. Resize/resume
// request an actual redraw after invalidating their viewport as before.
fn replay_retained(
    event: &PlatformEvent,
    active: bool,
    drawable: bool,
    retained_generation: Option<u64>,
    viewport_generation: u64,
) -> bool {
    matches!(event, PlatformEvent::RedrawRequested)
        && active
        && drawable
        && retained_generation == Some(viewport_generation)
}

/// What a frame of a window zoom does.
#[derive(Clone, Copy, Debug, PartialEq)]
enum ZoomStep {
    /// Show the output drawn at the last settled size at this scale.
    Scale(f32),
    /// Lay out and draw at the new size.
    Settle,
}

/// The next step from output drawn at `drawn` (font size) and shown at `shown` (scale) toward
/// the size `next`, which is `changed` when it is not the one last applied. `None` when the
/// window shows what it should.
fn zoom_step(
    drawn: f32,
    shown: f32,
    next: f32,
    changed: bool,
    animating: bool,
) -> Option<ZoomStep> {
    let scale = if animating {
        next / drawn
    } else if changed {
        return Some(ZoomStep::Settle);
    } else {
        1.0
    };
    (scale != shown).then_some(ZoomStep::Scale(scale))
}

/// The most cells a window shows. Headroom beneath the renderer's cell and vertex budgets:
/// tiny valid user targets must not publish millions of cells and fail every retry.
const MAX_CELLS: u32 = 750_000;
// Every part of bmux a whole screen passes through takes one of this size.
const _: () = assert!(
    MAX_CELLS as usize <= bmux_cli::attach::MAX_SCREEN_CELLS
        && bterm_native_renderer::text::MAX_SIDE_CELLS <= bmux_cli::attach::MAX_SCREEN_SIDE
);

/// The most cells a window drawn by `renderer` shows: its device may take fewer.
fn most_cells(renderer: &NativeRenderer) -> u32 {
    u32::try_from(renderer.most_cells()).map_or(MAX_CELLS, |cells| cells.min(MAX_CELLS))
}

/// The columns and rows of a window of `size`, at most [`MAX_SIDE_CELLS`] each and
/// [`MAX_CELLS`] together: if even the
/// largest font leaves more, the rows at the bottom stay empty.
fn window_cells(size: bterm_native_platform::PhysicalSize, cell: [f32; 2]) -> Result<(u16, u16)> {
    let columns = projected_cells(size.width, cell[0])?.min(MAX_SIDE_CELLS);
    let rows = projected_cells(size.height, cell[1])?.min(MAX_SIDE_CELLS);
    let most = u16::try_from(MAX_CELLS / u32::from(columns)).unwrap_or(u16::MAX);
    Ok((columns, rows.min(most)))
}

fn apply_window_typography(
    renderer: &mut NativeRenderer,
    typography: bterm_native_renderer::text::RendererTypography,
    dpi: f32,
    size: bterm_native_platform::PhysicalSize,
) -> Result<()> {
    let mut layout = renderer.cell_layout();
    let fitted = layout.set(typography, dpi, size, most_cells(renderer));
    // The font as it was when the one asked for was refused, never published as output or
    // interaction authority.
    renderer.set_typography_and_scale(layout.typography().clone(), dpi)?;
    Ok(fitted?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A zoom scales the output shown while it moves, and lays out once, when it settles; one
    /// that ends where it began only stops scaling.
    #[test]
    fn a_zoom_lays_out_once_when_it_settles() {
        assert_eq!(zoom_step(16.0, 1.0, 16.0, false, false), None);
        assert_eq!(
            zoom_step(16.0, 1.0, 16.0, false, true),
            None,
            "its first sample"
        );
        assert_eq!(
            zoom_step(16.0, 1.0, 20.0, true, true),
            Some(ZoomStep::Scale(1.25))
        );
        assert_eq!(zoom_step(16.0, 1.25, 20.0, true, true), None, "held");
        assert_eq!(
            zoom_step(16.0, 1.25, 24.0, true, false),
            Some(ZoomStep::Settle)
        );
        // Without animation there is nothing to scale.
        assert_eq!(
            zoom_step(16.0, 1.0, 24.0, true, false),
            Some(ZoomStep::Settle)
        );
        assert_eq!(
            zoom_step(16.0, 1.25, 16.0, false, false),
            Some(ZoomStep::Scale(1.0))
        );
    }

    #[test]
    fn wake_never_replays_but_exposure_requires_current_drawable_output() {
        let redraw = &PlatformEvent::RedrawRequested;
        let wake = &PlatformEvent::Wake;
        assert!(!replay_retained(wake, true, true, Some(4), 4));
        assert!(replay_retained(redraw, true, true, Some(4), 4));
        assert!(!replay_retained(redraw, false, true, Some(4), 4));
        assert!(!replay_retained(redraw, true, false, Some(4), 4));
        assert!(!replay_retained(redraw, true, true, None, 4));
        // Resize invalidates the old output; its requested redraw must wait for
        // queued new-viewport delivery rather than replay stale retained pixels.
        assert!(!replay_retained(redraw, true, true, Some(4), 5));
        assert!(replay_retained(redraw, true, true, Some(5), 5));
    }

    #[test]
    fn resumed_geometry_does_not_resend_the_initial_viewport_generation() {
        let metrics = WindowMetrics {
            physical_size: bterm_native_platform::PhysicalSize {
                width: 800,
                height: 600,
            },
            scale_factor: 1.0,
        };
        // Resume initializes the attachment at generation 1. Both the synthetic
        // post-resume resize and repeated compositor notifications are no-ops.
        assert!(!projection_resize_needed(Some(metrics), metrics, true));
        let mut resized = metrics;
        resized.physical_size.width = 900;
        assert!(projection_resize_needed(Some(metrics), resized, true));
        let mut scaled = metrics;
        scaled.scale_factor = 2.0;
        assert!(projection_resize_needed(Some(metrics), scaled, true));
        assert!(projection_resize_needed(None, metrics, true));
        assert!(projection_resize_needed(Some(metrics), metrics, false));
        let mut empty = metrics;
        empty.physical_size.width = 0;
        assert!(projection_resize_needed(Some(metrics), empty, true));
    }

    #[test]
    fn initialized_window_can_show_before_first_displayed_frame() {
        let mut application = Application::new(worker::worker_without_runtime()).unwrap();
        assert!(!application.ready_to_show());
        application.active = true;
        assert!(application.ready_to_show());
        assert!(application.last_output.is_none());
        assert!(application.retained_output.is_none());
        assert_eq!(application.semantic_generation, 0);
        application.active = false;
        assert!(!application.ready_to_show());
    }

    #[test]
    fn suspend_and_resume_generations_are_fresh_and_never_wrap() {
        let mut viewport = PresentationViewport {
            columns: 80,
            rows: 24,
            generation: 5,
        };
        let displayed_generation = viewport.generation;
        viewport.advance_generation().unwrap();
        let suspended_generation = viewport.generation;
        viewport.advance_generation().unwrap();
        assert!(suspended_generation > displayed_generation);
        assert!(viewport.generation > suspended_generation);
        viewport.generation = u64::MAX;
        assert!(viewport.advance_generation().is_err());
        assert_eq!(viewport.generation, u64::MAX);
    }

    #[test]
    fn a_window_never_has_more_cells_than_can_be_drawn() {
        let size = |width, height| bterm_native_platform::PhysicalSize { width, height };
        assert_eq!(
            window_cells(size(805, 490), [10.0, 20.0]).unwrap(),
            (80, 24)
        );
        let (columns, rows) = window_cells(size(16_384, 16_384), [8.0, 16.0]).unwrap();
        assert_eq!((columns, rows), (2048, 366));
        for width in [1, 1000, 100_000, u32::MAX] {
            let (columns, rows) = window_cells(size(width, u32::MAX), [1.0, 1.0]).unwrap();
            assert!(rows > 0 && u32::from(columns) * u32::from(rows) <= MAX_CELLS);
        }
    }
}
