//! Native application lifecycle. The main thread owns the surface; an attach
//! worker owns BMUX orchestration. Neither window closure nor output failure
//! sends a server shutdown or destroys a plugin-owned resource. Clipboard
//! ownership is application-lifetime; only reducer requests cross its bounded
//! UI broker. Rejected presentation retries at most three times with backoff,
//! without acknowledging output or advancing committed interaction state.

use bmux_cli_args::Parser;
use bmux_error::{Context, Result, bail};
use bterm_native_platform::{
    PlatformError, PlatformEvent, WindowApplication, WindowContext, WindowMetrics, WindowOptions,
};
use bterm_native_renderer::{NativeRenderer, RenderError, RendererOptions};
use std::path::PathBuf;

mod deadline;
mod frame_admission;
mod frame_cadence;
mod input_backlog;
mod output_pacer;
mod pane_binding;
mod pointer;
mod recovery;
mod startup;
mod startup_screen;
mod telemetry;

use self::deadline::Deadline;
use self::frame_admission::FrameAdmission;
use self::frame_cadence::FrameCadence;
use self::input_backlog::{INPUT_BACKLOG_RETRY, InputBacklog};
use self::output_pacer::{OutputPacer, Turn};
use self::pane_binding::{live_pane_binding, same_live_pane};
use self::pointer::{
    accumulate_scroll, held_position, link_modifier, native_pointer_icon, pointer_position,
};
use self::recovery::{NewSize, PRESENT_RETRIES, RetryBudget, after_resize, recovery_delay};
use self::startup::AttachThread;
pub use self::startup::StartupPhase;
use self::startup_screen::StartupScreen;
use self::telemetry::IdleWindow;
use crate::runtime_selection::{RuntimeRequest, RuntimeSelection};
use crate::startup_timing;
use crate::window::{NativeOutput, NativeOutputReceiver, output_channel};
use bmux_frontend_runtime::presentation::PresentationIdentity;

impl Arguments {
    /// Capture complete runtime intent once. An external root bypasses bundle
    /// discovery entirely and never reads the user's default BMUX roots.
    pub fn resolve(&self) -> Result<RuntimeSelection> {
        if let Some(root) = &self.runtime_root {
            return RuntimeSelection::resolve(Some(root.clone()), PathBuf::new(), PathBuf::new());
        }
        let companion = self.companion_path()?;
        let root = match &self.managed_root {
            Some(root) => root.clone(),
            None => default_managed_root()?,
        };
        RuntimeSelection::resolve(None, companion, root)
    }

    /// The standard runtime to attach to, named by `--runtime`, else by
    /// `[bterm.attach].runtime`. An explicit root needs none; sandboxes and slots, which select
    /// their own, are looked at first.
    fn standard_runtime<'a>(
        &'a self,
        configuration: &'a crate::configuration::ResolvedConfiguration,
    ) -> Option<&'a str> {
        if self.runtime_root.is_some() {
            return None;
        }
        self.runtime
            .as_deref()
            .or(configuration.native.attach.runtime.as_deref())
    }

    fn companion_path(&self) -> Result<PathBuf> {
        match &self.companion {
            Some(path) => Ok(path.clone()),
            None => Ok(std::env::current_exe()
                .context("locate Bterm bundle")?
                .parent()
                .context("Bterm executable has no bundle directory")?
                .join(if cfg!(windows) { "bmux.exe" } else { "bmux" })),
        }
    }
}

fn default_managed_root() -> Result<PathBuf> {
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .context("set --managed-root or LOCALAPPDATA")?
    } else if let Some(path) = std::env::var_os("XDG_STATE_HOME") {
        PathBuf::from(path)
    } else {
        PathBuf::from(std::env::var_os("HOME").context("set --managed-root or HOME")?)
            .join(".local/state")
    };
    if !base.is_absolute() {
        bail!("managed state base must be absolute; set --managed-root");
    }
    Ok(base.join("bterm/bmux"))
}

bmux_cli_args::args! {
/// Explicit process intent. External roots are attach-only and never fall back.
#[derive(Debug)]
pub struct Arguments {
    /// Attach only to this complete runtime root (config/runtime/data/state).
    pub runtime_root: Option<PathBuf> [.long().conflicts_with_all(["companion", "managed_root"])],
    /// Attach to the standard BMUX runtime NAME, the one `bmux attach` (`bmux --runtime NAME
    /// attach`) uses, at its usual (XDG) paths: `default` is the server you already run.
    /// Attach only; never starts one. Overrides `[bterm.attach].runtime`.
    pub runtime: Option<String> [.long().check(validate_runtime_name).conflicts_with_all(["runtime_root", "companion", "managed_root"])],
    /// Verified BMUX executable accompanied by bterm-bundle.json.
    pub companion: Option<PathBuf> [.long()],
    /// Complete persistent root for the managed companion.
    pub managed_root: Option<PathBuf> [.long()],
    /// Validated sandbox execution descriptor; never an implicit host fallback.
    pub execution_context: Option<PathBuf> [.long().conflicts_with_all(["runtime_root", "managed_root", "companion"])],
    /// Explicit named slot; attach only, never launch or replace its companion.
    pub slot: Option<String> [.long().requires("slots_manifest").conflicts_with_all(["runtime_root", "managed_root", "companion", "execution_context"])],
    /// Explicit absolute slot manifest used only with --slot.
    pub slots_manifest: Option<PathBuf> [.long().requires("slot")],
    /// Bterm configuration overlay (below all selected BMUX sources).
    pub config: Option<PathBuf> [.long()],
    /// BMUX configuration overlay (highest BMUX file priority).
    pub bmux_config: Option<PathBuf> [.long()],
    /// Do not discover the host BMUX configuration family.
    pub no_bmux_config: bool [.long()],
    /// Resolve scoped/project configuration for this target kind. Project files rank
    /// below environment and --config overlays and cannot set the shell, plugins,
    /// network services or theme scripts.
    pub config_scope: Option<String> [.long()],
    /// Select a composition profile using the existing BMUX resolver.
    pub config_profile: Option<String> [.long()],
    pub command: Option<ConfigurationCommand> [subcommand],
    /// Select an active local Linux graphical login when display settings are absent.
    pub desktop_session: Option<String> [.long()],
    /// Reuse local pane zoom preferences in this explicit presentation namespace.
    /// Not server identity or permission. Duplicate names share saved preferences,
    /// not live state. Without this option each window's pane zoom is ephemeral.
    pub view_binding: Option<String> [.long().check(validate_view_binding)],
    /// Existing BMUX attachment target; omission uses BMUX's normal selection.
    pub session: Option<String> [.long()],
}
}

impl Parser for Arguments {
    fn command() -> bmux_cli_args::Command {
        <Self as bmux_cli_args::Args>::augment_args(
            bmux_cli_args::Command::new("bterm")
                .version(env!("CARGO_PKG_VERSION"))
                .about("Native BMUX window"),
        )
    }
}

fn validate_runtime_name(value: &str) -> std::result::Result<(), bmux_cli_args::Rejection> {
    crate::runtime_paths::validate_runtime_name(value)
        .map_err(|error| bmux_cli_args::Rejection::Reason(error.to_string()))
}

fn validate_view_binding(value: &str) -> std::result::Result<(), bmux_cli_args::Rejection> {
    crate::pane_zoom::PaneViewBinding::new(value, "validation")
        .map(drop)
        .map_err(|error| bmux_cli_args::Rejection::Reason(error.to_string()))
}

bmux_cli_args::subcommands! {
#[derive(Debug)]
pub enum ConfigurationCommand {
    /// Start or reuse the exact managed companion without opening a window.
    ManagedConnect [.hide(true)],
    /// Read-only configuration inspection; never opens a companion or window.
    Config {
        command: ConfigurationAction [subcommand],
    } [],
}
}

bmux_cli_args::subcommands! {
#[derive(Debug)]
pub enum ConfigurationAction {
    /// Explain selected configuration sources, safe settings, and execution paths.
    Explain [],
}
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
        _hovered: bool,
        _base_size: f64,
        _now: std::time::Instant,
    ) -> Result<()> {
        Ok(())
    }
    fn pane_zoom_raster_cap(&mut self, _cap: u16, _now: std::time::Instant) -> Result<()> {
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
    fn event(&mut self, event: PlatformEvent, viewport: PresentationViewport) -> Result<()>;
    fn retry_presentation(&mut self, viewport_generation: u64) -> Result<()>;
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
    /// Failed renderer rebuilds in a row, for backoff.
    recovery_attempts: u32,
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
}

impl<W: AttachWorker> Application<W> {
    /// Construct without opening a window or starting a companion.
    pub fn new(worker: W) -> Result<Self> {
        Ok(Self {
            applied_typography: None,
            typography: crate::window_typography::WindowTypography::new(Default::default(), None)?,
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
            recovering_title: false,
            cadence: FrameCadence::default(),
            idle: IdleWindow::new(),
            alerts: crate::alerts::AlertConfiguration::default(),
            notifier: None,
            flash_until: Deadline::default(),
            title: crate::window_title::DEFAULT_TITLE.to_string(),
            shortcuts: crate::window_shortcuts::WindowShortcuts::default(),
            size_file: None,
            palette: bterm_native_renderer::TerminalPalette::default(),
            cursor: crate::configuration::CursorConfiguration::default(),
            focused: true,
            link_hover: false,
            presented_pointer: Some(bterm_native_platform::CursorIcon::Default),
            blink: crate::cursor_blink::CursorBlink::default(),
            startup_screen: Some(StartupScreen::new(std::time::Instant::now())),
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
        application.shortcuts = crate::window_shortcuts::WindowShortcuts::new(
            &native.keyboard.toggle_fullscreen,
            &native.keyboard.toggle_maximized,
        )?;
        application.alerts = native.alerts.clone();
        application.cursor = native.cursor.clone();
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
        self.cadence
            .interval(now, || context.nominal_refresh_millihertz())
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

    /// Rebuild the renderer if an earlier rebuild failed and its wait is over. A window that
    /// cannot be drawn on keeps the rebuild for the resize that changes that.
    fn rebuild_when_due(&mut self, context: &mut WindowContext<'_>) -> Result<()> {
        if self.drawable(context)
            && self
                .recovery_due
                .reached(std::time::Instant::now(), |at| context.request_wake_at(at))
        {
            self.recover_renderer(context, "an earlier rebuild failed")?;
        }
        Ok(())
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
        eprintln!("bterm: native presentation failing ({reason}); rebuilding the renderer");
        context.set_title(RECOVERING_TITLE);
        self.recovering_title = true;
        self.renderer = None;
        self.metrics = None;
        self.worker.invalidate_presentation();
        context.invalidate_accessibility();
        self.last_output = None;
        self.retained_output = None;
        self.retry = RetryBudget::default();
        let renderer = match self.create_renderer(context) {
            Ok(renderer) => renderer,
            Err(error) => {
                self.recovery_attempts = self.recovery_attempts.saturating_add(1);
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
        self.renderer = Some(renderer);
        let metrics = context.metrics();
        self.resize(metrics)?;
        self.worker
            .event(PlatformEvent::Resized(metrics), self.viewport)?;
        context.request_redraw();
        Ok(())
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

    /// Until the attachment's first frame, show what the window waits for. It is not a
    /// presentation: nothing in it takes input or settles a receipt.
    fn show_startup(&mut self, context: &WindowContext<'_>, event: &PlatformEvent) {
        if self.last_output.is_some() {
            self.startup_screen = None;
        }
        let now = std::time::Instant::now();
        if !self.active || context.metrics().physical_size.is_empty() || self.pacer.hidden(now) {
            return;
        }
        let (Some(screen), Some(phase), Some(renderer)) = (
            &mut self.startup_screen,
            self.worker.startup_phase(),
            &mut self.renderer,
        ) else {
            return;
        };
        let redraw = matches!(event, PlatformEvent::RedrawRequested);
        if let Some(frame) = screen.next(phase, self.viewport, now, redraw) {
            match renderer.present_shared(frame) {
                Ok(_) => startup_timing::mark("startup_screen"),
                // The attachment's frames meet the same failure and recover from it.
                Err(error) => eprintln!("bterm: cannot show the startup screen: {error}"),
            }
        }
        if let Some(at) = screen.changes_at(now) {
            context.request_wake_at(at);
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
        if self.pacer.note(&event, context.unanswered_frame(), now) {
            // Seen again: what it showed last, then what it missed.
            context.request_redraw();
            self.refresh_outdated()?;
        }
        let event = match event {
            // There may be output waiting for it.
            PlatformEvent::FrameShown => PlatformEvent::Wake,
            event => event,
        };
        let physical_font = f64::from(
            self.typography
                .resolved(now, context.metrics().scale_factor as f32)
                .font_size,
        ) * context.metrics().scale_factor;
        // A pane cannot grow past the largest glyphs the renderer rasterizes.
        let largest = f64::from(bterm_native_renderer::text::MAX_RASTER_PIXEL_SIZE);
        let pane_cap = crate::pane_zoom::scale_millis((largest * 1000.0 / physical_font).floor());
        self.worker.pane_zoom_raster_cap(pane_cap, now)?;
        // What the pointer is over changes as it moves, and as output replaces the frame.
        let pointer_target_changed = matches!(
            event,
            PlatformEvent::Input(bmux_frontend_runtime::input::InputEvent::PointerMoved { .. })
                | PlatformEvent::Wake
                | PlatformEvent::RedrawRequested
        );
        match &event {
            PlatformEvent::Focused(focused) => self.set_focused(context, *focused),
            PlatformEvent::Input(bmux_frontend_runtime::input::InputEvent::Key(_)) => {
                self.note_cursor_activity(now);
            }
            _ => {}
        }
        let shortcut = match &event {
            PlatformEvent::Input(input) => self.shortcuts.input(input),
            _ => None,
        };
        let consumed = match &event {
            _ if shortcut.is_some() => {
                match shortcut.flatten() {
                    Some(crate::window_shortcuts::WindowAction::ToggleFullscreen) => {
                        context.toggle_fullscreen();
                    }
                    Some(crate::window_shortcuts::WindowAction::ToggleMaximized) => {
                        context.toggle_maximized();
                    }
                    None => {}
                }
                true
            }
            PlatformEvent::Input(input) => {
                if let Some(action) = self.typography.scoped_input(input, now)? {
                    if action.scope == crate::zoom::ZoomScope::Pane {
                        let hovered = matches!(
                            input,
                            bmux_frontend_runtime::input::InputEvent::Scroll { .. }
                        );
                        let base = self
                            .typography
                            .resolved(now, context.metrics().scale_factor as f32)
                            .font_size;
                        self.worker.pane_zoom_action(
                            action.action,
                            hovered,
                            f64::from(base),
                            now,
                        )?;
                    }
                    true
                } else {
                    false
                }
            }
            PlatformEvent::Focused(false) | PlatformEvent::Suspended => {
                self.typography.reset_input();
                false
            }
            _ => false,
        };
        self.typography.poll_save(now);
        if let Some(native) = self.worker.take_native_configuration() {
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
        if consumed {
            self.service_window(context);
            return Ok(());
        }
        match event {
            PlatformEvent::Resumed => {
                startup_timing::mark("window_opened");
                self.cadence.invalidate();
                context.set_ime_enabled(true);
                let metrics = context.metrics();
                let renderer = self
                    .create_renderer(context)
                    .context("initialize native renderer")?;
                self.worker
                    .set_picture_capabilities(renderer.picture_capabilities());
                self.renderer = Some(renderer);
                self.recovery_due.clear();
                startup_timing::mark("renderer_ready");
                self.resize(metrics)?;
                self.active = true;
                if self.output.is_none() {
                    let (output, receiver) = output_channel(context.proxy());
                    self.output = Some(receiver);
                    self.worker.start(output, self.viewport)?;
                } else {
                    self.worker.event(PlatformEvent::Resumed, self.viewport)?;
                }
                if metrics.physical_size.is_empty() {
                    self.suspend_projection(context)?;
                }
                context.request_redraw();
            }
            PlatformEvent::Suspended => {
                self.suspend_projection(context)?;
                self.metrics = None;
                self.renderer = None;
            }
            PlatformEvent::Resized(metrics) => {
                self.cadence.invalidate();
                // Resume already installed these metrics before starting the
                // attachment. Winit may repeat them immediately (and later).
                // Do not revoke a valid presentation or resend its generation.
                if !projection_resize_needed(self.metrics, metrics, self.active) {
                    context.request_redraw();
                    return Ok(());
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
            }
            PlatformEvent::CloseRequested => {
                self.remember_size(context);
                self.typography.flush();
                self.worker.flush_pane_zoom();
                if let Some(output) = &self.output {
                    output.close();
                }
                self.worker.detach();
                context.exit();
            }
            event @ (PlatformEvent::Wake | PlatformEvent::RedrawRequested) => {
                if self.worker.check()? {
                    self.remember_size(context);
                    self.typography.flush();
                    self.worker.flush_pane_zoom();
                    context.exit();
                    return Ok(());
                }
                self.rebuild_when_due(context)?;
                if self.retry.take_due(std::time::Instant::now()) {
                    self.worker.retry_presentation(self.viewport.generation)?;
                }
                let mut recover = None;
                let now = std::time::Instant::now();
                let frame = self.frame_interval(context, now);
                let show = self.output_turn(context, now)?;
                if let Some(output) = &self.output {
                    if let Some(pending) = show.then(|| output.try_recv()).flatten() {
                        bmux_plugin_sdk::perf_telemetry::trace::mark(
                            "bterm.output_received",
                            |fields| {
                                fields
                                    .insert("revision".into(), pending.identity().revision.into());
                            },
                        );
                        let superseded =
                            pending.identity().viewport_generation < self.viewport.generation;
                        let active = self.active;
                        let metrics = context.metrics();
                        let viewport = self.viewport;
                        let renderer = &mut self.renderer;
                        let worker = &mut self.worker;
                        let semantic_generation = &mut self.semantic_generation;
                        let last_output = &mut self.last_output;
                        let retained_output = &mut self.retained_output;
                        let presents = &mut self.idle.presents;
                        let presented_pointer = &mut self.presented_pointer;
                        let link_hover = self.link_hover;
                        // The window lost what it showed: shown again even if nothing changed.
                        let exposed = matches!(event, PlatformEvent::RedrawRequested);
                        let mut cursor_changed = false;
                        let accepted = pending.present_with_telemetry(|delivery, frame_telemetry| {
                            let admission = FrameAdmission {
                                drawable: active && !metrics.physical_size.is_empty(),
                                viewport,
                                displayed: *last_output,
                            };
                            if let Err(rejection) =
                                admission.check(delivery.identity, delivery.prepared.buffer().area())
                            {
                                Err(rejection.to_string())
                            } else {
                                let renderer = renderer
                                    .as_mut()
                                    .ok_or_else(|| "native renderer unavailable".to_string())?;
                                // A cursor that moved shows at once. One that did not goes on
                                // blinking, whatever else is drawn around it.
                                cursor_changed = retained_output.as_ref().is_none_or(|shown| {
                                    shown.prepared.cursor() != delivery.prepared.cursor()
                                });
                                if cursor_changed {
                                    renderer.set_cursor_blink_on(true);
                                }
                                let prepared = std::sync::Arc::clone(&delivery.prepared);
                                let rendered = if exposed {
                                    renderer.present_exposure(prepared)
                                } else {
                                    renderer.present_shared(prepared)
                                };
                                *frame_telemetry = renderer.last_frame_telemetry();
                                rendered.map_err(|error| error.to_string())?;
                                bmux_plugin_sdk::perf_telemetry::trace::mark("bterm.presented", |fields| {
                                    fields.insert("revision".into(), delivery.identity.revision.into());
                                });
                                startup_timing::mark("first_frame");
                                *last_output = Some(delivery.identity);
                                *presents += 1;
                                if let Some(pointer) = delivery.pointer_shape {
                                    *presented_pointer = native_pointer_icon(pointer);
                                    if !link_hover {
                                        context.set_pointer_icon(*presented_pointer);
                                    }
                                }
                                *retained_output = Some(delivery.clone());
                                worker.presented(
                                    delivery.identity,
                                    viewport,
                                    renderer.shown_cell_size(),
                                );
                                // Accessibility and input methods get the settled geometry: a
                                // zoom moves for a moment, and tells them nothing when it ends.
                                let cell = renderer.cell_size();
                                worker.presented_output(delivery);
                                // The receipt lets CLI publish its committed target after
                                // this callback returns. Poll restoration on a later turn.
                                // A wake, not a redraw: a redraw would present this frame again.
                                context.request_wake_at(std::time::Instant::now() + frame);
                                *semantic_generation = semantic_generation.saturating_add(1);
                                if let Err(error) = context.commit_projected_accessibility(
                                    *semantic_generation,
                                    delivery.prepared.semantics(),
                                    bterm_native_platform::accessibility::AccessibilityGeometry {
                                        clip: delivery.prepared.buffer().area(),
                                        origin_x: 0.0,
                                        origin_y: 0.0,
                                        cell_width: f64::from(cell[0]),
                                        cell_height: f64::from(cell[1]),
                                    },
                                    delivery.prepared.projected_metadata().map(|metadata| &metadata.semantics),
                                ) {
                                    context.invalidate_accessibility();
                                    eprintln!(
                                        "bterm: accessibility projection rejected: {error:?}"
                                    );
                                }
                                if let Some(pixels) = delivery.prepared.ime_cursor_bounds()
                                    .and_then(|bounds| bounds.pixel_cover([f64::from(cell[0]), f64::from(cell[1])]))
                                {
                                    // Native viewport bounds constrain these finite pixel covers.
                                    context.set_ime_cursor_area(
                                        bterm_native_platform::PhysicalRect {
                                            x: pixels[0] as i32,
                                            y: pixels[1] as i32,
                                            width: pixels[2] as u32,
                                            height: pixels[3] as u32,
                                        },
                                    );
                                }
                                Ok(())
                            }
                        });
                        // The receipt was settled before this optional diagnostic output.
                        telemetry::report_presentations(
                            output,
                            self.renderer.as_ref(),
                            || self.worker.input_queue_metrics(),
                            || context.nominal_refresh_millihertz(),
                        );
                        if let Err(error) = accepted {
                            // A resize supersedes queued output without indicating a
                            // renderer failure. Reject its receipt, but let the queued
                            // geometry update converge without spending recovery retries.
                            if !superseded
                                && self.active
                                && !context.metrics().physical_size.is_empty()
                            {
                                if let Some(delay) = self.retry.schedule(std::time::Instant::now())
                                {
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
                                } else {
                                    recover = Some(error);
                                }
                            }
                        } else {
                            self.pacer.shown(now, frame);
                            self.retry = RetryBudget::default();
                            if cursor_changed {
                                self.note_cursor_activity(std::time::Instant::now());
                            }
                            if self.recovery_attempts > 0 || self.recovery_due.is_set() {
                                self.recovery_attempts = 0;
                                self.recovery_due.clear();
                            }
                            if self.recovering_title {
                                self.recovering_title = false;
                                context.set_title(&self.title);
                            }
                        }
                    } else if replay_retained(
                        &event,
                        self.active,
                        !context.metrics().physical_size.is_empty(),
                        self.retained_output
                            .as_ref()
                            .map(|output| output.identity.viewport_generation),
                        self.viewport.generation,
                    ) && !self.pacer.hidden(now)
                        && let (Some(renderer), Some(retained)) =
                            (&mut self.renderer, &self.retained_output)
                    {
                        // Exposure redraws replay the actual retained output;
                        // they never acknowledge a new interaction revision.
                        if let Err(error) =
                            renderer.present_exposure(std::sync::Arc::clone(&retained.prepared))
                        {
                            // Not fatal: drop the retained frame and ask for a fresh one,
                            // whose failures go through the retry and recovery path.
                            eprintln!("bterm: exposure redraw failed: {error}");
                            self.retained_output = None;
                            self.worker.retry_presentation(self.viewport.generation)?;
                        } else {
                            self.idle.replays += 1;
                        }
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
                self.show_startup(context, &event);
                if let Some(reason) = recover {
                    self.recover_renderer(context, &reason)?;
                }
                // Once output stops, no frame comes to give back what it needed.
                if let Some(renderer) = &mut self.renderer
                    && let Some(due) = renderer.release_idle(std::time::Instant::now())
                {
                    context.request_wake_at(due);
                }
            }
            event => self.worker.event(event, self.viewport)?,
        }
        if pointer_target_changed {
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
        self.service_window(context);
        if self.worker.input_backlogged() {
            context.request_wake_at(std::time::Instant::now() + INPUT_BACKLOG_RETRY);
        }
        if let Some(last) = self.last_output {
            let actions = context
                .take_accessibility_actions()
                .unwrap_or_else(|error| {
                    // More than can be queued: all of them were dropped.
                    eprintln!("bterm: accessibility actions dropped: {error:?}");
                    Vec::new()
                });
            for action in actions {
                if action.generation == self.semantic_generation {
                    self.worker.accessibility(last, action)?;
                }
            }
        }
        Ok(())
    }

    /// Save the window's size for the next window (`[bterm.window].remember_size`), unless the
    /// screen chose it (maximized, fullscreen).
    fn remember_size(&self, context: &WindowContext<'_>) {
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
    fn service_window(&mut self, context: &mut WindowContext<'_>) {
        if let Some(title) = self.worker.take_title() {
            self.title = title;
            if !self.recovering_title {
                context.set_title(&self.title);
            }
        }
        let now = std::time::Instant::now();
        let alerts = self.worker.take_alerts();
        if !alerts.is_empty() {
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
            && let Err(error) = renderer.present_exposure(std::sync::Arc::clone(&retained.prepared))
        {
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

/// Resolve intent, then run the real native host on this process's main thread while
/// another connects through the verified startup boundary.
///
/// # Errors
/// Selection, compatibility, attach, and graphics failures remain visible.
pub fn run() -> Result<()> {
    startup_timing::begin();
    let arguments = Arguments::parse();
    let (configuration, sandbox, slot) = arguments.capture_configuration()?;
    if arguments.command.is_none()
        && let Some(context) = &sandbox
    {
        let current: std::collections::BTreeMap<_, _> = std::env::vars_os().collect();
        if current != context.environment.0 {
            let mut command = std::process::Command::new(std::env::current_exe()?);
            command.args(std::env::args_os().skip(1));
            command.env_clear().envs(context.environment.0.iter());
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt as _;
                return Err(command.exec()).context("enter selected sandbox environment");
            }
            #[cfg(not(unix))]
            {
                let status = command
                    .status()
                    .context("enter selected sandbox environment")?;
                bmux_error::ensure!(status.success(), "sandbox application exited: {status}");
                return Ok(());
            }
        }
    }
    #[cfg(target_os = "linux")]
    if arguments.command.is_none() {
        crate::desktop::prepare(arguments.desktop_session.as_deref(), sandbox.is_some())?;
    }
    start(arguments, configuration, sandbox, slot)
}

/// Which runtime the arguments select. A managed one is only named here: verifying its bundle
/// reads every file of it.
fn request_runtime(
    arguments: &Arguments,
    configuration: &crate::configuration::ResolvedConfiguration,
    sandbox: Option<&bmux_cli::application_execution::ValidatedExecutionContext>,
    slot: Option<&bmux_cli::application_execution::ValidatedSlotContext>,
) -> Result<RuntimeRequest> {
    let selection = if let Some(context) = &sandbox {
        RuntimeSelection::External {
            roots: sandbox_roots(context),
        }
    } else if let Some(slot) = &slot {
        RuntimeSelection::External {
            roots: crate::runtime_paths::RuntimeRoots {
                config_dir: slot.config_paths.config_dir.clone(),
                runtime_dir: slot.config_paths.runtime_dir.clone(),
                data_dir: slot.config_paths.data_dir.clone(),
                state_dir: slot.config_paths.state_dir.clone(),
            },
        }
    } else if let Some(root) = &arguments.runtime_root {
        RuntimeSelection::External {
            roots: crate::runtime_paths::RuntimeRoots::from_root(root.clone())?,
        }
    } else if let Some(name) = arguments.standard_runtime(configuration) {
        RuntimeSelection::External {
            roots: crate::runtime_paths::RuntimeRoots::standard(name)?,
        }
    } else {
        return Ok(RuntimeRequest::Managed {
            companion: arguments.companion_path()?,
            roots: configuration.inputs.paths.managed_roots()?,
        });
    };
    Ok(RuntimeRequest::Selected(selection))
}

/// Do what the arguments ask for: report the configuration, connect once, or open the window.
fn start(
    arguments: Arguments,
    configuration: crate::configuration::ResolvedConfiguration,
    sandbox: Option<bmux_cli::application_execution::ValidatedExecutionContext>,
    slot: Option<bmux_cli::application_execution::ValidatedSlotContext>,
) -> Result<()> {
    let request = request_runtime(&arguments, &configuration, sandbox.as_ref(), slot.as_ref())?;
    if matches!(arguments.command, Some(ConfigurationCommand::Config { .. })) {
        let selection = request.resolve(&configuration)?;
        let roots = selection.roots();
        let mut output = configuration.effective_json();
        output["execution"] = serde_json::json!({
            "mode": if sandbox.is_some() { "sandbox-attach" } else if arguments.slot.is_some() { "slot-attach" } else if arguments.runtime_root.is_some() { "external" } else if arguments.standard_runtime(&configuration).is_some() { "standard" } else { "managed" },
            "config_dir": roots.config_dir,
            "runtime_dir": roots.runtime_dir,
            "data_dir": roots.data_dir,
            "state_dir": roots.state_dir,
            "sandbox_id": sandbox.as_ref().map(|context| &context.sandbox_id),
            "managed_identity": selection.managed_identity(),
        });
        println!("{}", serde_json::to_string_pretty(&output)?);
        return Ok(());
    }
    if matches!(
        arguments.command,
        Some(ConfigurationCommand::ManagedConnect)
    ) {
        bmux_error::ensure!(
            sandbox.is_none() && slot.is_none(),
            "managed-connect requires managed runtime selection"
        );
        let runtime = switchy_async::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;
        let selection = request.resolve(&configuration)?;
        let report = runtime.block_on(crate::headless::run(&selection, &configuration))?;
        println!("{}", serde_json::to_string(&report)?);
        return Ok(());
    }
    let event_loop = bterm_native_platform::NativeEventLoop::prepare()
        .context("connect native desktop before companion startup")?;
    let native = configuration.native.clone();
    let size_file = native
        .window
        .remember_size
        .then(|| crate::window_size::path(&configuration.inputs.paths.state_dir));
    let options = window_options(
        &native,
        size_file.as_deref().and_then(crate::window_size::load),
    );
    let palette = crate::configuration::terminal_palette(&configuration.bmux, &native.cursor);
    let gpu = window_gpu(&configuration.bmux);
    let pipeline_cache = configuration.inputs.paths.cache_dir.join("pipelines");
    let preference_target = request.preference_target(&configuration)?;
    let preferences = crate::zoom_preferences::PreferenceStore::for_configuration(
        &configuration,
        &preference_target,
    )?;
    let managed = request.is_managed();
    // The window opens while this goes on, and shows how far it is.
    let captured = configuration.clone();
    let connecting = AttachThread::start(move |status| {
        let selection = request.resolve(&captured)?;
        startup_timing::mark("companion_verified");
        status.enter(StartupPhase::Connecting);
        // Keep the executor that owns the client's transport tasks.
        let runtime = switchy_async::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .context("create companion connection executor")?;
        let (client, preparation) = runtime.block_on(
            crate::runtime_launch::prepare_native_configured(&selection, &captured),
        )?;
        startup_timing::mark("companion_connected");
        Ok(startup::Connected {
            connection: startup::PreparedConnection { client, runtime },
            preparation,
            selection,
        })
    })?;
    run_window_prepared(
        event_loop,
        BmuxWorker {
            view_binding: arguments.view_binding,
            pane_zoom: Some(crate::pane_zoom::session::PaneZoomSession::new(
                native.zoom.clone(),
                Some(preferences.clone()),
            )?),
            connecting: Some(connecting),
            managed,
            config: Some(configuration.bmux.clone()),
            configuration: Some(configuration),
            native_reload: Default::default(),
            frozen_configuration: sandbox.is_some(),
            target: arguments.session.unwrap_or_default(),
            handle: None,
            positioned_sizing: Default::default(),
            committed_geometry: None,
            last_geometry: None,
            pointer: None,
            pointer_left: false,
            held: Vec::new(),
            scroll_remainder: [0.0; 2],
            modifiers: bmux_frontend_runtime::input::Modifiers::default(),
            delivered: None,
            backlog: InputBacklog::default(),
            alerts: crate::alerts::AlertInbox::default(),
            title: crate::window_title::TitleSlot::default(),
            pictures: std::sync::Arc::new(std::sync::Mutex::new(
                bterm_native_renderer::PICTURE_CAPABILITIES,
            )),
        },
        options,
        native,
        preferences,
        size_file,
        Drawing {
            palette,
            gpu,
            pipeline_cache,
        },
    )
}

/// Which GPU `[rendering]`, `[rendering.bterm]` and the environment choose for the window.
fn window_gpu(config: &bmux_config::BmuxConfig) -> bmux_render_policy::AdapterRequest {
    use bmux_render_policy::{Consumer, gpu_request};
    let settings = config.rendering.settings(Consumer::Bterm);
    for invalid in &settings.invalid {
        eprintln!("bterm: {invalid}");
    }
    gpu_request(Consumer::Bterm, &settings).unwrap_or_default()
}

/// The native window's creation options from `[bterm.window]` and `[bterm.keyboard]`, opening
/// at the `remembered` size when there is one.
fn window_options(
    native: &crate::configuration::NativeConfiguration,
    remembered: Option<crate::window_size::RememberedSize>,
) -> WindowOptions {
    let window = &native.window;
    let (width, height) = remembered.map_or((window.width, window.height), |size| {
        (size.width, size.height)
    });
    WindowOptions {
        decorations: window.decorations,
        initial_size: bterm_native_platform::LogicalSize { width, height },
        app_id: window.app_id.clone(),
        maximized: window.maximized,
        fullscreen: window.fullscreen,
        option_as_alt: native.keyboard.option_as_alt.platform(),
        ..WindowOptions::default()
    }
}

fn sandbox_roots(
    context: &bmux_cli::application_execution::ValidatedExecutionContext,
) -> crate::runtime_paths::RuntimeRoots {
    let paths = &context.config_paths;
    crate::runtime_paths::RuntimeRoots {
        config_dir: paths.config_dir.clone(),
        runtime_dir: paths.runtime_dir.clone(),
        data_dir: paths.data_dir.clone(),
        state_dir: paths.state_dir.clone(),
    }
}

impl Arguments {
    fn capture_configuration(
        &self,
    ) -> Result<(
        crate::configuration::ResolvedConfiguration,
        Option<bmux_cli::application_execution::ValidatedExecutionContext>,
        Option<bmux_cli::application_execution::ValidatedSlotContext>,
    )> {
        use crate::configuration::{ConfigOptions, SourcePaths, SourcePolicy};
        use bmux_cli::application_execution::{CapturedEnvironment, ConfigurationInheritance};
        let environment = CapturedEnvironment::capture();
        let sandbox = bmux_cli::application_execution::recognize(
            &environment,
            self.execution_context.as_deref(),
        )?;
        let slot = self
            .slot
            .as_ref()
            .map(|name| {
                bmux_cli::application_execution::capture_slot(
                    name,
                    self.slots_manifest
                        .as_deref()
                        .context("slot requires explicit manifest")?,
                    &environment,
                )
            })
            .transpose()?;
        bmux_error::ensure!(
            sandbox.is_none() || slot.is_none(),
            "slot selection conflicts with sandbox execution context"
        );
        if sandbox.is_some() {
            bmux_error::ensure!(
                self.runtime_root.is_none()
                    && self.managed_root.is_none()
                    && self.companion.is_none(),
                "sandbox execution context conflicts with explicit runtime or companion selection"
            );
        }
        let mut options = ConfigOptions {
            policy: if self.no_bmux_config {
                SourcePolicy::BtermOnly
            } else {
                SourcePolicy::Inherit
            },
            bterm: SourcePaths {
                cli: self.config.clone(),
                ..SourcePaths::default()
            },
            bmux: SourcePaths {
                cli: self.bmux_config.clone(),
                ..SourcePaths::default()
            },
            forced_profile: self.config_profile.clone(),
            ..ConfigOptions::default()
        };
        let cwd = std::env::current_dir()?;
        options.scope = self
            .config_scope
            .as_ref()
            .map(|name| bmux_config::ConfigScopeTarget::with_cwd(name.clone(), cwd.clone()));
        let mut inputs = if let Some(context) = &sandbox {
            bmux_error::ensure!(
                self.config.is_none() && self.bmux_config.is_none(),
                "sandbox configuration is selected by its descriptor; overlays require a new sandbox snapshot"
            );
            options.policy = SourcePolicy::Explicit;
            options.bterm.primary = Some(context.root.join("config/bterm/bterm.toml"));
            options.bmux.primary = Some(match &context.configuration {
                ConfigurationInheritance::Clean => context.config_paths.config_file(),
                ConfigurationInheritance::Snapshot { path, .. } => path.clone(),
            });
            let selected_environment = context
                .environment
                .0
                .iter()
                .filter_map(|(key, value)| {
                    key.clone()
                        .into_string()
                        .ok()
                        .map(|key| (key, value.clone()))
                })
                .collect();
            options.capture_selected_with_environment(
                crate::runtime_paths::BtermPaths::from_root(context.root.clone())?,
                cwd,
                selected_environment,
            )?
        } else if let Some(slot) = &slot {
            options.policy = SourcePolicy::Explicit;
            let paths = crate::runtime_paths::BtermPaths {
                config_dir: slot.config_paths.config_dir.clone(),
                cache_dir: slot.config_paths.state_dir.join("cache"),
                data_dir: slot.config_paths.data_dir.clone(),
                state_dir: slot.config_paths.state_dir.clone(),
                log_dir: slot.log_dir.clone(),
            };
            options.bterm.primary = Some(paths.config_file());
            options.bterm.state = Some(paths.state_config_file());
            options.bmux.base = slot.base_config_path.clone();
            options.bmux.primary = Some(slot.config_paths.config_file());
            options.bmux.state = Some(slot.config_paths.state_config_file());
            let selected = environment
                .0
                .iter()
                .filter_map(|(key, value)| {
                    key.clone()
                        .into_string()
                        .ok()
                        .map(|key| (key, value.clone()))
                })
                .collect();
            options.capture_selected_with_environment(paths, cwd, selected)?
        } else {
            let environment = environment
                .0
                .into_iter()
                .filter_map(|(key, value)| key.into_string().ok().map(|key| (key, value)))
                .collect();
            options.capture_with_environment(cwd, environment, self.managed_root.as_deref())?
        };
        if let Some(context) = &sandbox
            && let Some(frozen) = &context.bterm_configuration
        {
            inputs.bterm = frozen.clone();
        }
        Ok((inputs.resolve()?, sandbox, slot))
    }
}

struct BmuxWorker {
    /// What the window's renderer declared it draws besides cells, read before each frame.
    pictures: std::sync::Arc<std::sync::Mutex<bmux_tui::native_picture::PictureCapabilities>>,
    view_binding: Option<String>,
    /// Connects from before the window opens, then runs the attachment.
    connecting: Option<AttachThread>,
    /// Whether the companion is this bundle's own, which follows configuration changes.
    managed: bool,
    configuration: Option<crate::configuration::ResolvedConfiguration>,
    native_reload:
        std::sync::Arc<std::sync::Mutex<Option<crate::configuration::NativeConfiguration>>>,
    frozen_configuration: bool,
    config: Option<bmux_config::BmuxConfig>,
    target: String,
    handle: Option<bmux_cli::attach::NativeAttachHandle>,
    pane_zoom:
        Option<crate::pane_zoom::session::PaneZoomSession<bmux_cli::attach::NativeAttachEvent>>,
    positioned_sizing: crate::positioned_zoom_sizing::PositionedZoomSizing,
    committed_geometry: Option<(PresentationIdentity, PresentationViewport, [f32; 2])>,
    /// The geometry committed last, also while none is: where a held button moves and is
    /// released during a resize.
    last_geometry: Option<(PresentationIdentity, PresentationViewport, [f32; 2])>,
    /// Where the pointer is, or was when it left with a button held.
    pointer: Option<bmux_frontend_runtime::input::PhysicalPoint>,
    /// Whether it left the window with a button held.
    pointer_left: bool,
    /// The buttons held whose press the attachment got, the latest last: it gets their
    /// releases, and no others.
    held: Vec<bmux_frontend_runtime::input::PointerButton>,
    scroll_remainder: [f64; 2],
    modifiers: bmux_frontend_runtime::input::Modifiers,
    /// The last frame delivered, for the hyperlink under a ctrl-click (cmd-click on macOS).
    delivered: Option<(
        PresentationIdentity,
        std::sync::Arc<bmux_tui::presentation::PreparedPresentation>,
    )>,
    /// Events held back while the attachment's queue is full (see [`InputBacklog`]).
    backlog: InputBacklog,
    /// Alerts the attachment admitted, for the window.
    alerts: crate::alerts::AlertInbox,
    /// The shown tab's title, followed on the attach thread.
    title: crate::window_title::TitleSlot,
}

impl AttachWorker for BmuxWorker {
    fn set_picture_capabilities(
        &mut self,
        capabilities: bmux_tui::native_picture::PictureCapabilities,
    ) {
        *self
            .pictures
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = capabilities;
    }

    fn pane_zoom_action(
        &mut self,
        action: crate::zoom::ZoomAction,
        hovered: bool,
        base_size: f64,
        now: std::time::Instant,
    ) -> Result<()> {
        if action == crate::zoom::ZoomAction::Consume {
            return Ok(());
        }
        let Some((identity, viewport, cell)) = self.committed_geometry else {
            return Ok(());
        };
        let point = if hovered {
            let Some(point) = self
                .pointer
                .and_then(|point| pointer_position(point, viewport, cell))
            else {
                return Ok(());
            };
            Some(point)
        } else {
            None
        };
        let Some(target) = self
            .handle
            .as_ref()
            .and_then(|handle| handle.pane_zoom_target(point))
        else {
            return Ok(());
        };
        if target.identity != identity {
            return Ok(());
        }
        // Attach-local identity only: not eligible for durable restore. Include
        // execution incarnation so a replacement source never inherits local intent.
        let binding = crate::pane_zoom::PaneViewBinding::new(
            &format!(
                "{}/{}/{}",
                target.identity.epoch, target.identity.attached_id, target.view_id
            ),
            &format!("{}/{}", target.pane_id, target.execution_id),
        )?;
        if let Some(session) = &mut self.pane_zoom {
            let scale = f64::from(target.scale_millis) / 1000.0;
            session.action(
                crate::pane_zoom::session::PaneZoomRequest {
                    binding,
                    target: bmux_cli::attach::NativeAttachEvent::SetPaneZoom {
                        target,
                        scale_millis: target.scale_millis,
                    },
                    current_scale: scale,
                    restore: self
                        .view_binding
                        .as_deref()
                        .map(|namespace| {
                            crate::pane_zoom::PaneViewRestoreToken::for_committed_pane(
                                namespace,
                                &target.pane_id.to_string(),
                            )
                        })
                        .transpose()?,
                    action,
                    base_size,
                },
                now,
            )?;
        }
        Ok(())
    }

    fn pane_zoom_raster_cap(&mut self, cap: u16, now: std::time::Instant) -> Result<()> {
        if let Some(handle) = &self.handle {
            // Contention is retryable; do not enqueue intent against an unpublished cap.
            if handle.set_pane_zoom_max_scale(cap).is_err() {
                return Ok(());
            }
        }
        if let Some(session) = &mut self.pane_zoom {
            session.set_raster_cap(cap, now)?;
        }
        Ok(())
    }

    fn tick_pane_zoom(&mut self, now: std::time::Instant) -> Result<bool> {
        if self.committed_geometry.is_none() {
            return Ok(false);
        }
        let (Some(session), Some(handle)) = (&mut self.pane_zoom, &self.handle) else {
            return Ok(false);
        };
        let sizing_pending = self.positioned_sizing.tick(
            now,
            |point| handle.pane_zoom_target(Some(point)),
            |target| handle.try_set_pane_zoom(target, target.scale_millis),
        );
        if let Some(namespace) = &self.view_binding {
            if let Some(target) = handle.pane_zoom_target(None)
                && self
                    .committed_geometry
                    .is_some_and(|(identity, _, _)| identity == target.identity)
            {
                let event = bmux_cli::attach::NativeAttachEvent::SetPaneZoom {
                    target,
                    scale_millis: target.scale_millis,
                };
                let binding = live_pane_binding(&event)?;
                let token = crate::pane_zoom::PaneViewRestoreToken::for_committed_pane(
                    namespace,
                    &target.pane_id.to_string(),
                )?;
                session.observe(
                    binding,
                    event,
                    f64::from(target.scale_millis) / 1000.0,
                    token,
                )?;
            }
            session.poll_restore(|previous| {
                use crate::pane_zoom::session::TargetRefresh;
                use bmux_cli::attach::NativePaneZoomRefresh;
                let bmux_cli::attach::NativeAttachEvent::SetPaneZoom {
                    target: previous_target,
                    ..
                } = previous
                else {
                    return TargetRefresh::Gone;
                };
                let target = match handle.refresh_pane_zoom_status(previous_target) {
                    NativePaneZoomRefresh::Pending => return TargetRefresh::Pending,
                    NativePaneZoomRefresh::Gone => return TargetRefresh::Gone,
                    NativePaneZoomRefresh::Ready { target, .. } => target,
                };
                if !self
                    .committed_geometry
                    .is_some_and(|(identity, _, _)| identity == target.identity)
                {
                    return TargetRefresh::Pending;
                }
                let current = bmux_cli::attach::NativeAttachEvent::SetPaneZoom {
                    target,
                    scale_millis: target.scale_millis,
                };
                if !same_live_pane(previous, &current) {
                    return TargetRefresh::Gone;
                }
                TargetRefresh::Ready {
                    target: current,
                    scale: f64::from(target.scale_millis) / 1000.0,
                }
            })?;
        }
        // The CLI token is retained, never re-resolved from focus or hover.
        // Its reducer is the final source/commit validation authority.
        if let Err(error) = session.tick_bound(
            now,
            |event| {
                use crate::pane_zoom::session::TargetRefresh;
                let bmux_cli::attach::NativeAttachEvent::SetPaneZoom { target, .. } = event else {
                    return TargetRefresh::Gone;
                };
                use bmux_cli::attach::NativePaneZoomRefresh;
                let current = match handle.refresh_pane_zoom_status(target) {
                    NativePaneZoomRefresh::Pending => return TargetRefresh::Pending,
                    NativePaneZoomRefresh::Gone => return TargetRefresh::Gone,
                    NativePaneZoomRefresh::Ready { target, .. } => target,
                };
                if !self
                    .committed_geometry
                    .is_some_and(|(identity, _, _)| identity == current.identity)
                {
                    return TargetRefresh::Pending;
                }
                TargetRefresh::Ready {
                    scale: f64::from(current.scale_millis) / 1000.0,
                    target: bmux_cli::attach::NativeAttachEvent::SetPaneZoom {
                        target: current,
                        scale_millis: current.scale_millis,
                    },
                }
            },
            |event, scale| {
                let bmux_cli::attach::NativeAttachEvent::SetPaneZoom { target, .. } = event else {
                    bmux_error::bail!("not a pane zoom request");
                };
                let scale_millis = crate::pane_zoom::scale_millis((scale * 1000.0).round());
                let receipt = handle.try_set_pane_zoom(*target, scale_millis)?;
                let observe: crate::pane_zoom::session::RequestReceipt = Box::new(move || {
                    use crate::pane_zoom::session::RequestStatus;
                    use bmux_cli::attach::NativePaneZoomRequestStatus as Native;
                    match receipt.status() {
                        Native::Pending => RequestStatus::Pending,
                        Native::Applied => RequestStatus::Applied,
                        Native::Rejected => RequestStatus::Rejected,
                    }
                });
                Ok(observe)
            },
        ) {
            // A full queue is not a presentation commit or a reason to lose the
            // final sample. Retain local intent and retry on the next wake.
            eprintln!("bterm: pane zoom publication deferred: {error}");
        }
        Ok(sizing_pending || session.needs_tick(now) || session.save_pending())
    }

    fn reconfigure_pane_zoom(
        &mut self,
        policy: crate::zoom::ZoomConfiguration,
        now: std::time::Instant,
    ) -> Result<()> {
        if let Some(session) = &mut self.pane_zoom {
            session.reconfigure(policy, now)?;
        }
        Ok(())
    }

    fn flush_pane_zoom(&mut self) {
        if let Some(session) = &mut self.pane_zoom {
            session.flush();
        }
    }

    fn take_native_configuration(&mut self) -> Option<crate::configuration::NativeConfiguration> {
        self.native_reload.lock().ok()?.take()
    }

    fn input_queue_metrics(&self) -> Option<bmux_cli::attach::QueueMetricsSnapshot> {
        self.handle
            .as_ref()
            .map(bmux_cli::attach::NativeAttachHandle::input_queue_metrics)
    }

    fn take_alerts(&mut self) -> Vec<crate::alerts::Alert> {
        self.alerts.take()
    }

    fn take_title(&mut self) -> Option<String> {
        self.title.take()
    }

    fn hovering_link(&self, viewport: PresentationViewport) -> bool {
        BmuxWorker::hovering_link(self, viewport)
    }

    fn start(&mut self, output: NativeOutput, viewport: PresentationViewport) -> Result<()> {
        let delivery = output.clone();
        // Frames go into the window's latest-wins mailbox and the attachment goes on
        // forwarding input; the window settles each receipt after actual output.
        let (handle, mut host) = bmux_cli::attach::NativeAttachHost::channel_with_receipts(
            viewport.columns,
            viewport.rows,
            viewport.generation,
            move |prepared, receipt| delivery.present(prepared, receipt),
        )?;
        let clipboard = output.clone();
        // The window's renderer draws projected pictures itself, and textures of its GPU
        // context; the attachment prepares each frame for what the renderer now there declared.
        let pictures = std::sync::Arc::clone(&self.pictures);
        host.set_picture_capabilities_source(move || {
            *pictures
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        });
        let configuration = self.configuration.clone();
        if let Some(configuration) = &configuration {
            let captured = configuration.clone();
            let native_reload = std::sync::Arc::clone(&self.native_reload);
            let last_native = std::sync::Mutex::new(captured.native.clone());
            let frozen = self.frozen_configuration || !self.managed;
            host.set_config_loader(move || {
                if frozen {
                    return Ok(captured.bmux.clone());
                }
                let next = captured.reload().map_err(|error| bmux_config::ConfigError::ReadError { error: error.to_string() })?;
                if next.bmux_toml != captured.bmux_toml
                    || next.native.window != captured.native.window
                    || next.native.companion != captured.native.companion {
                    return Err(bmux_config::ConfigError::ReadError { error: "BMUX/runtime or window creation policy changed; reopen with the newly selected configuration generation".into() });
                }
                let mut previous = last_native.lock().map_err(|_| bmux_config::ConfigError::ReadError { error: "native configuration history unavailable".into() })?;
                if *previous != next.native {
                    *native_reload.lock().map_err(|_| bmux_config::ConfigError::ReadError { error: "native reload handoff unavailable".into() })? = Some(next.native.clone());
                    *previous = next.native;
                }
                Ok(next.bmux)
            });
        }
        host.set_clipboard(move |request| clipboard.clipboard_request(request));
        let inbox = self.alerts.clone();
        let alert_wake = output.clone();
        host.set_alert_handler(move |admitted| {
            inbox.post(admitted);
            alert_wake.wake()
        });
        let title = self.title.clone();
        let title_wake = output.clone();
        host.set_presentation_events_tap(move |events| {
            crate::window_title::follow(&events, title, move || {
                let _ = title_wake.wake();
            });
        });
        self.handle = Some(handle);
        let config = self
            .config
            .take()
            .context("BMUX frontend was already started")?;
        let window = output.clone();
        self.connecting
            .as_ref()
            .context("BMUX frontend has no companion to attach to")?
            .open(
                startup::Attachment {
                    host,
                    output,
                    config,
                    target: self.target.clone(),
                },
                window,
            );
        Ok(())
    }

    fn startup_phase(&self) -> Option<StartupPhase> {
        self.connecting.as_ref().map(AttachThread::phase)
    }

    fn event(&mut self, event: PlatformEvent, viewport: PresentationViewport) -> Result<()> {
        use bmux_cli::attach::NativeAttachEvent;
        let event = self.attach_event(event, viewport);
        if let (Some(handle), Some(event)) = (&self.handle, event) {
            // The platform's latency trace of this key, when tracing (none otherwise).
            let trace = matches!(
                event,
                NativeAttachEvent::Input(bmux_frontend_runtime::input::InputEvent::Key(_))
            )
            .then(bterm_native_platform::stats::take_key_trace)
            .flatten();
            self.backlog.deliver_traced(handle, event, trace);
        }
        Ok(())
    }

    fn input_backlogged(&self) -> bool {
        !self.backlog.is_empty()
    }

    fn accessibility(
        &mut self,
        identity: bmux_frontend_runtime::presentation::PresentationIdentity,
        action: bterm_native_platform::accessibility::AccessibilityAction,
    ) -> Result<()> {
        if let Some(handle) = &self.handle {
            self.backlog.deliver(
                handle,
                bmux_cli::attach::NativeAttachEvent::Accessibility {
                    epoch: identity.epoch,
                    attached_id: identity.attached_id,
                    viewport_generation: identity.viewport_generation,
                    revision: identity.revision,
                    semantic_id: action.semantic_id,
                    action: action.action,
                },
            );
        }
        Ok(())
    }

    fn presented(
        &mut self,
        identity: PresentationIdentity,
        viewport: PresentationViewport,
        cell: [f32; 2],
    ) {
        if identity.viewport_generation != viewport.generation {
            self.invalidate_presentation();
            return;
        }
        if self.committed_geometry.is_some_and(|(previous, _, _)| {
            previous.epoch != identity.epoch || previous.attached_id != identity.attached_id
        }) && let Some(session) = &mut self.pane_zoom
        {
            session.clear();
        }
        if self.last_geometry.is_some_and(|(previous, _, _)| {
            previous.epoch != identity.epoch || previous.attached_id != identity.attached_id
        }) {
            // The presses went to another attachment.
            self.held.clear();
        }
        self.committed_geometry = Some((identity, viewport, cell));
        self.last_geometry = self.committed_geometry;
    }

    fn shown_at(&mut self, cell: [f32; 2]) {
        if let Some((_, _, shown)) = &mut self.committed_geometry {
            *shown = cell;
            self.last_geometry = self.committed_geometry;
        }
    }

    fn presented_output(
        &mut self,
        delivery: &bmux_frontend_runtime::presentation::PreparedDelivery,
    ) {
        self.positioned_sizing
            .observe(delivery.identity, &delivery.prepared);
        self.delivered = Some((delivery.identity, std::sync::Arc::clone(&delivery.prepared)));
    }

    fn invalidate_presentation(&mut self) {
        self.committed_geometry = None;
        self.delivered = None;
        self.scroll_remainder = [0.0; 2];
    }

    fn retry_presentation(&mut self, viewport_generation: u64) -> Result<()> {
        if let Some(handle) = &self.handle {
            self.backlog.deliver(
                handle,
                bmux_cli::attach::NativeAttachEvent::RetryPresentation {
                    viewport_generation,
                },
            );
        }
        Ok(())
    }

    fn detach(&mut self) {
        if let Some(session) = &mut self.pane_zoom {
            session.clear();
        }
        self.committed_geometry = None;
        if let Some(handle) = self.handle.take() {
            let _ = handle.try_send(bmux_cli::attach::NativeAttachEvent::Close);
        }
        self.connecting = None;
    }

    fn check(&mut self) -> Result<bool> {
        if let Some(handle) = &self.handle {
            self.backlog.flush(handle);
        }
        if let Some(connecting) = &self.connecting
            && let Some(result) = connecting.ended()?
        {
            self.connecting = None;
            result?;
            return Ok(true);
        }
        Ok(false)
    }
}

/// Open the real platform host with an existing BMUX frontend integration.
pub fn run_window(worker: impl AttachWorker) -> Result<()> {
    run_window_with_options(worker, WindowOptions::default())
}

/// How the window is drawn, as its configuration has it.
struct Drawing {
    palette: bterm_native_renderer::TerminalPalette,
    gpu: bmux_render_policy::AdapterRequest,
    pipeline_cache: PathBuf,
}

fn run_window_prepared(
    event_loop: bterm_native_platform::NativeEventLoop,
    worker: impl AttachWorker,
    options: WindowOptions,
    native: crate::configuration::NativeConfiguration,
    preferences: crate::zoom_preferences::PreferenceStore,
    size_file: Option<PathBuf>,
    drawing: Drawing,
) -> Result<()> {
    let mut application = Application::configured(worker, native, Some(preferences))?;
    application.size_file = size_file;
    application.palette = drawing.palette;
    application.gpu = drawing.gpu;
    application.pipeline_cache = Some(drawing.pipeline_cache);
    event_loop
        .run(options, application)
        .context("run native window")
}

fn run_window_with_options(worker: impl AttachWorker, options: WindowOptions) -> Result<()> {
    bterm_native_platform::run(options, Application::new(worker)?).context("run native window")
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

impl BmuxWorker {
    /// What the attachment is told of `event`, if anything.
    fn attach_event(
        &mut self,
        event: PlatformEvent,
        viewport: PresentationViewport,
    ) -> Option<bmux_cli::attach::NativeAttachEvent> {
        use bmux_cli::attach::NativeAttachEvent;
        match event {
            PlatformEvent::Input(bmux_frontend_runtime::input::InputEvent::PointerMoved {
                position,
            }) => {
                self.pointer = Some(position);
                self.pointer_left = false;
                let (identity, point) = self.pointer_target(viewport, !self.held.is_empty())?;
                Some(NativeAttachEvent::PointerAt {
                    identity,
                    point,
                    event: bmux_cli::attach::NativePanePointer::Motion {
                        drag: self.held.last().copied(),
                        modifiers: self.modifiers,
                    },
                })
            }
            PlatformEvent::Input(bmux_frontend_runtime::input::InputEvent::PointerLeft) => {
                self.pointer_left = !self.held.is_empty();
                if !self.pointer_left {
                    self.pointer = None;
                }
                None
            }
            PlatformEvent::Input(bmux_frontend_runtime::input::InputEvent::PointerButton {
                button,
                phase,
                modifiers,
            }) => {
                self.modifiers = modifiers;
                if button == bmux_frontend_runtime::input::PointerButton::Left
                    && phase == bmux_frontend_runtime::input::KeyPhase::Press
                    && link_modifier(modifiers)
                    && let Some(uri) = self.link_under_pointer(viewport)
                {
                    // The click opens the link; the pane never sees it.
                    crate::links::open_link(&uri);
                    return None;
                }
                let release = phase == bmux_frontend_runtime::input::KeyPhase::Release;
                let held = self.held.contains(&button);
                self.held.retain(|other| *other != button);
                // A release ends what its press began, wherever the pointer is by now.
                let target = if release && !held {
                    None
                } else {
                    self.pointer_target(viewport, release)
                };
                if release && self.pointer_left && self.held.is_empty() {
                    self.pointer_left = false;
                    self.pointer = None;
                }
                let (identity, point) = target?;
                if !release {
                    self.held.push(button);
                }
                Some(NativeAttachEvent::PointerAt {
                    identity,
                    point,
                    event: bmux_cli::attach::NativePanePointer::Mouse {
                        button,
                        phase,
                        modifiers,
                    },
                })
            }
            PlatformEvent::Input(bmux_frontend_runtime::input::InputEvent::Scroll {
                delta,
                modifiers,
            }) => {
                self.modifiers = modifiers;
                match (self.committed_geometry, self.pointer) {
                    (Some((identity, committed, cell)), Some(pointer))
                        if committed.generation == viewport.generation =>
                    {
                        pointer_position(pointer, committed, cell).and_then(|point| {
                            let [x, y] = bterm_native_platform::input::scroll_lines(
                                delta,
                                cell.map(f64::from),
                            );
                            let (delta_x, delta_y) =
                                accumulate_scroll(&mut self.scroll_remainder, x, y);
                            (delta_x != 0 || delta_y != 0).then_some(NativeAttachEvent::PointerAt {
                                identity,
                                point,
                                event: bmux_cli::attach::NativePanePointer::Scroll {
                                    delta_x,
                                    delta_y,
                                    modifiers,
                                },
                            })
                        })
                    }
                    _ => None,
                }
            }
            PlatformEvent::Input(bmux_frontend_runtime::input::InputEvent::Key(key)) => {
                self.modifiers = key.modifiers;
                Some(NativeAttachEvent::Input(
                    bmux_frontend_runtime::input::InputEvent::Key(key),
                ))
            }
            PlatformEvent::PasteRequested => Some(NativeAttachEvent::PasteFromClipboard),
            PlatformEvent::CopyRequested => Some(NativeAttachEvent::CopySelection),
            PlatformEvent::Input(input) => Some(NativeAttachEvent::Input(input)),
            PlatformEvent::Occluded(occluded) => {
                Some(NativeAttachEvent::Visibility { visible: !occluded })
            }
            PlatformEvent::Suspended => Some(NativeAttachEvent::Suspend {
                viewport_generation: viewport.generation,
            }),
            PlatformEvent::Resized(_) | PlatformEvent::Resumed => Some(NativeAttachEvent::Resize {
                columns: viewport.columns,
                rows: viewport.rows,
                viewport_generation: viewport.generation,
            }),
            // `Focused` too: the input event of the same change says it.
            _ => None,
        }
    }

    /// The presentation the pointer is over, and where in it. While a button is held, also from
    /// outside it (the nearest place), and in the one shown last while the next is awaited:
    /// the attachment follows the button it was told of through a resize.
    fn pointer_target(
        &self,
        viewport: PresentationViewport,
        held: bool,
    ) -> Option<(PresentationIdentity, [f64; 2])> {
        let committed = self
            .committed_geometry
            .filter(|(_, committed, _)| committed.generation == viewport.generation);
        let (identity, point) = if held {
            let (identity, shown, cell) = committed.or(self.last_geometry)?;
            (identity, held_position(self.pointer?, shown, cell)?)
        } else {
            let (identity, shown, cell) = committed?;
            (identity, pointer_position(self.pointer?, shown, cell)?)
        };
        Some((identity, point))
    }

    /// The URI of the hyperlink under the pointer in the committed frame, if any.
    fn link_under_pointer(&self, viewport: PresentationViewport) -> Option<String> {
        let (identity, committed, cell) = self.committed_geometry?;
        let (delivered, prepared) = self.delivered.as_ref()?;
        if committed.generation != viewport.generation || *delivered != identity {
            return None;
        }
        let [column, row] = pointer_position(self.pointer?, committed, cell)?;
        // Within the viewport, so both fit a cell coordinate.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let point = bmux_tui::geometry::Point::new(column.floor() as u16, row.floor() as u16);
        if let Some(link) = prepared.link_at(point) {
            return Some(link.uri.clone());
        }
        // A URL the program printed as plain text.
        let buffer = prepared.buffer();
        let area = buffer.area();
        let text: Vec<char> = (area.x..area.right())
            .map(|x| {
                buffer
                    .get(bmux_tui::geometry::Point::new(x, point.y))
                    .filter(|cell| !cell.is_wide_continuation())
                    .and_then(|cell| cell.symbol.as_str().chars().next())
                    .unwrap_or('\0')
            })
            .collect();
        crate::links::plain_url_at(&text, usize::from(point.x.saturating_sub(area.x)))
    }

    /// Whether the pointer is over a link (OSC 8) in the committed frame.
    fn hovering_link(&self, viewport: PresentationViewport) -> bool {
        let Some((identity, committed, cell)) = self.committed_geometry else {
            return false;
        };
        let Some((delivered, prepared)) = self.delivered.as_ref() else {
            return false;
        };
        if committed.generation != viewport.generation || *delivered != identity {
            return false;
        }
        let Some(pointer) = self.pointer else {
            return false;
        };
        let Some([column, row]) = pointer_position(pointer, committed, cell) else {
            return false;
        };
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let point = bmux_tui::geometry::Point::new(column.floor() as u16, row.floor() as u16);
        prepared.link_at(point).is_some()
    }
}

#[cfg(test)]
fn pointer_cell(
    point: bmux_frontend_runtime::input::PhysicalPoint,
    viewport: PresentationViewport,
    cell: [f32; 2],
) -> Option<(u16, u16)> {
    let [column, row] = pointer_position(point, viewport, cell)?;
    Some((column.floor() as u16, row.floor() as u16))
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
const MAX_CELLS: u32 = 100_000;

/// The columns and rows of a window of `size`, at most [`MAX_CELLS`] together: if even the
/// largest font leaves more, the rows at the bottom stay empty.
fn window_cells(size: bterm_native_platform::PhysicalSize, cell: [f32; 2]) -> Result<(u16, u16)> {
    let columns = projection_cells(size.width, cell[0])?;
    let rows = projection_cells(size.height, cell[1])?;
    let most = u16::try_from(MAX_CELLS / u32::from(columns)).unwrap_or(u16::MAX);
    Ok((columns, rows.min(most)))
}

fn apply_window_typography(
    renderer: &mut NativeRenderer,
    mut typography: bterm_native_renderer::text::RendererTypography,
    dpi: f32,
    size: bterm_native_platform::PhysicalSize,
) -> Result<()> {
    use bterm_native_renderer::text::{MAX_LOGICAL_FONT_SIZE, MAX_RASTER_PIXEL_SIZE};
    let previous = renderer.typography().clone();
    let result = (|| -> Result<()> {
        for _ in 0..8 {
            renderer.set_typography_and_scale(typography.clone(), dpi)?;
            let cell = renderer.cell_size();
            let columns = projection_cells(size.width, cell[0])?;
            let rows = projection_cells(size.height, cell[1])?;
            let count = u64::from(columns) * u64::from(rows);
            if count <= u64::from(MAX_CELLS) {
                return Ok(());
            }
            let factor = ((count as f64 / f64::from(MAX_CELLS)).sqrt() * 1.01) as f32;
            let next = (typography.font_size * factor)
                .min(MAX_LOGICAL_FONT_SIZE.min(MAX_RASTER_PIXEL_SIZE / dpi));
            bmux_error::ensure!(
                next > typography.font_size,
                "native surface exceeds bounded typography capacity"
            );
            typography.letter_spacing =
                (typography.letter_spacing * (next / typography.font_size)).min(128.0);
            typography.font_size = next;
        }
        bail!("native surface exceeds bounded typography capacity")
    })();
    if result.is_err() {
        // Restore last validated font policy; the failed candidate was never
        // published as output or interaction authority.
        renderer.set_typography_and_scale(previous, dpi)?;
    }
    result
}

fn projection_cells(pixels: u32, cell: f32) -> Result<u16> {
    if !cell.is_finite() || cell <= 0.0 {
        bail!("invalid native font cell metrics");
    }
    let count = (f64::from(pixels) / f64::from(cell))
        .floor()
        .clamp(1.0, f64::from(u16::MAX));
    Ok(count as u16)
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
    fn external_selection_conflicts_with_launch_authority() {
        assert!(
            Arguments::try_parse_from(["bterm", "--runtime-root", "/a", "--companion", "/bmux"])
                .is_err()
        );
        assert!(
            Arguments::try_parse_from(["bterm", "--runtime-root", "/a", "--managed-root", "/b"])
                .is_err()
        );
        assert!(Arguments::try_parse_from(["bterm", "--runtime-root", "/a"]).is_ok());
    }

    fn worker_without_runtime() -> BmuxWorker {
        BmuxWorker {
            view_binding: None,
            pane_zoom: None,
            connecting: None,
            managed: false,
            config: None,
            configuration: None,
            native_reload: Default::default(),
            frozen_configuration: false,
            target: String::new(),
            handle: None,
            positioned_sizing: Default::default(),
            committed_geometry: None,
            last_geometry: None,
            pointer: None,
            pointer_left: false,
            held: Vec::new(),
            scroll_remainder: [0.0; 2],
            modifiers: bmux_frontend_runtime::input::Modifiers::default(),
            delivered: None,
            backlog: InputBacklog::default(),
            alerts: crate::alerts::AlertInbox::default(),
            title: crate::window_title::TitleSlot::default(),
            pictures: Default::default(),
        }
    }

    /// The platform reports a change of focus as input and as a window event; the attachment
    /// is told once.
    #[test]
    fn a_change_of_focus_reaches_the_attachment_once() {
        use bmux_frontend_runtime::input::InputEvent;
        let mut worker = worker_without_runtime();
        let viewport = PresentationViewport {
            columns: 80,
            rows: 24,
            generation: 7,
        };
        let told = [
            PlatformEvent::Input(InputEvent::Focus(true)),
            PlatformEvent::Focused(true),
        ]
        .into_iter()
        .filter_map(|event| worker.attach_event(event, viewport))
        .count();
        assert_eq!(told, 1);
    }

    fn button(
        button: bmux_frontend_runtime::input::PointerButton,
        phase: bmux_frontend_runtime::input::KeyPhase,
    ) -> PlatformEvent {
        PlatformEvent::Input(bmux_frontend_runtime::input::InputEvent::PointerButton {
            button,
            phase,
            modifiers: bmux_frontend_runtime::input::Modifiers::default(),
        })
    }

    fn pointer_at(x: f64, y: f64) -> PlatformEvent {
        PlatformEvent::Input(bmux_frontend_runtime::input::InputEvent::PointerMoved {
            position: bmux_frontend_runtime::input::PhysicalPoint { x, y },
        })
    }

    /// A worker that showed a frame of 80x24 cells of 10x20 pixels, with that viewport.
    fn worker_showing_a_frame() -> (BmuxWorker, PresentationViewport) {
        let mut worker = worker_without_runtime();
        let viewport = PresentationViewport {
            columns: 80,
            rows: 24,
            generation: 7,
        };
        let identity = PresentationIdentity {
            epoch: "11111111-1111-1111-1111-111111111111".parse().unwrap(),
            attached_id: "22222222-2222-2222-2222-222222222222".parse().unwrap(),
            revision: 19,
            viewport_generation: 7,
        };
        worker.presented(identity, viewport, [10.0, 20.0]);
        (worker, viewport)
    }

    /// The release of a press the attachment never got (it opened a link) is not sent; those
    /// of buttons held together all are.
    #[test]
    fn only_releases_of_presses_that_were_sent_are_sent() {
        use bmux_frontend_runtime::input::{KeyPhase, PointerButton};
        let (mut worker, viewport) = worker_showing_a_frame();
        let mut sent = |event| worker.attach_event(event, viewport).is_some();
        assert!(sent(pointer_at(15.0, 30.0)));
        assert!(!sent(button(PointerButton::Left, KeyPhase::Release)));
        assert!(sent(button(PointerButton::Left, KeyPhase::Press)));
        assert!(sent(button(PointerButton::Right, KeyPhase::Press)));
        assert!(sent(button(PointerButton::Right, KeyPhase::Release)));
        assert!(sent(button(PointerButton::Left, KeyPhase::Release)));
        assert!(!sent(button(PointerButton::Left, KeyPhase::Release)));
    }

    /// A drag that leaves the grid or the window goes on at the nearest cell, and its release
    /// is always sent, also between a resize and the first frame of the new size.
    #[test]
    fn a_drag_goes_on_and_ends_outside_the_grid() {
        use bmux_cli::attach::NativeAttachEvent::PointerAt;
        use bmux_frontend_runtime::input::{InputEvent, KeyPhase, PointerButton};
        let (mut worker, viewport) = worker_showing_a_frame();
        let resized = PresentationViewport {
            generation: 8,
            ..viewport
        };
        let left = |phase| button(PointerButton::Left, phase);
        let cell = |event| match event {
            Some(PointerAt {
                identity, point, ..
            }) => Some((
                point.map(|at: f64| at.floor() as u16),
                identity.viewport_generation,
            )),
            _ => None,
        };
        // Outside with nothing held: not the attachment's business.
        assert!(cell(worker.attach_event(pointer_at(-5.0, 30.0), viewport)).is_none());
        assert!(cell(worker.attach_event(left(KeyPhase::Press), viewport)).is_none());
        assert!(cell(worker.attach_event(left(KeyPhase::Release), viewport)).is_none());

        let _ = worker.attach_event(pointer_at(15.0, 30.0), viewport);
        let press = worker.attach_event(left(KeyPhase::Press), viewport);
        assert_eq!(cell(press), Some(([1, 1], 7)));
        let motion = worker.attach_event(pointer_at(-5.0, 9000.0), viewport);
        assert_eq!(cell(motion), Some(([0, 23], 7)));
        let motion = worker.attach_event(pointer_at(803.0, 30.0), viewport);
        assert_eq!(cell(motion), Some(([79, 1], 7)));
        let gone = PlatformEvent::Input(InputEvent::PointerLeft);
        assert!(worker.attach_event(gone, viewport).is_none());
        worker.invalidate_presentation();
        let motion = worker.attach_event(pointer_at(25.0, 50.0), resized);
        assert_eq!(cell(motion), Some(([2, 2], 7)));
        let _ = worker.attach_event(PlatformEvent::Input(InputEvent::PointerLeft), resized);
        let release = worker.attach_event(left(KeyPhase::Release), resized);
        assert_eq!(cell(release), Some(([2, 2], 7)));
        assert!(worker.pointer.is_none() && worker.held.is_empty());
        // Nothing held any more: only the new presentation counts.
        assert!(cell(worker.attach_event(pointer_at(25.0, 50.0), resized)).is_none());
    }

    /// A button is let go of even where no position can be told.
    #[test]
    fn a_release_without_a_position_still_ends_the_drag() {
        use bmux_frontend_runtime::input::{KeyPhase, PointerButton};
        let (mut worker, viewport) = worker_showing_a_frame();
        let _ = worker.attach_event(pointer_at(15.0, 30.0), viewport);
        let press = worker.attach_event(button(PointerButton::Left, KeyPhase::Press), viewport);
        assert!(press.is_some());
        let (identity, _, cell) = worker.committed_geometry.unwrap();
        let empty = PresentationViewport {
            rows: 0,
            ..viewport
        };
        worker.presented(identity, empty, cell);
        let release = worker.attach_event(button(PointerButton::Left, KeyPhase::Release), empty);
        assert!(release.is_none() && worker.held.is_empty());
    }

    /// The window opens at the remembered size when there is one, else the configured one,
    /// with the configured identity and states.
    #[test]
    fn window_options_follow_configuration_and_the_remembered_size() {
        let mut native = crate::configuration::NativeConfiguration::default();
        native.window.width = 1200.0;
        native.window.height = 700.0;
        native.window.app_id = "bterm-work".into();
        native.window.maximized = true;
        native.keyboard.option_as_alt = crate::configuration::OptionAsAlt::Left;
        let options = window_options(&native, None);
        assert_eq!(
            (options.initial_size.width, options.initial_size.height),
            (1200.0, 700.0)
        );
        assert_eq!(options.app_id, "bterm-work");
        assert!(options.maximized && !options.fullscreen);
        assert_eq!(
            options.option_as_alt,
            bterm_native_platform::input::OptionAsAlt::Left
        );
        let remembered = window_options(
            &native,
            Some(crate::window_size::RememberedSize {
                width: 800.5,
                height: 600.0,
            }),
        );
        assert_eq!(
            (
                remembered.initial_size.width,
                remembered.initial_size.height
            ),
            (800.5, 600.0)
        );
    }

    /// `--runtime NAME` names a standard runtime, never a path, and excludes explicit roots.
    #[test]
    fn standard_runtime_selection_takes_a_name() {
        assert!(Arguments::try_parse_from(["bterm", "--runtime", "default"]).is_ok());
        assert!(Arguments::try_parse_from(["bterm", "--runtime", "../x"]).is_err());
        assert!(
            Arguments::try_parse_from(["bterm", "--runtime", "default", "--runtime-root", "/a"])
                .is_err()
        );
        let roots = crate::runtime_paths::RuntimeRoots::standard("work").unwrap();
        assert!(roots.runtime_dir.ends_with("runtimes/work"));
    }

    /// Whatever the window sends an attachment that already failed, the failure is what ends it.
    #[test]
    fn a_failed_connection_is_reported_and_not_its_closed_queue() {
        let mut worker = worker_without_runtime();
        worker.config = Some(bmux_config::BmuxConfig::default());
        worker.connecting =
            Some(AttachThread::start(|_| bail!("the companion does not answer")).unwrap());
        let (output, _receiver) =
            crate::window::output_channel_with_wake(std::sync::Arc::new(|| Ok(())));
        let viewport = PresentationViewport {
            columns: 80,
            rows: 24,
            generation: 1,
        };
        worker.start(output, viewport).unwrap();
        let mut error = None;
        bmux_test_support::wait::until("the connection to fail", || {
            worker
                .event(PlatformEvent::Focused(true), viewport)
                .unwrap();
            error = worker.check().err();
            error.is_some()
        });
        assert_eq!(error.unwrap().to_string(), "the companion does not answer");
        // The window may still send something before it closes.
        worker.event(PlatformEvent::Resumed, viewport).unwrap();
    }

    #[test]
    fn initialized_window_can_show_before_first_displayed_frame() {
        let mut application = Application::new(worker_without_runtime()).unwrap();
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
    fn pointer_geometry_retains_complete_accepted_identity_and_invalidates_on_resize() {
        let mut worker = worker_without_runtime();
        let viewport = PresentationViewport {
            columns: 80,
            rows: 24,
            generation: 7,
        };
        let identity = PresentationIdentity {
            epoch: "11111111-1111-1111-1111-111111111111".parse().unwrap(),
            attached_id: "22222222-2222-2222-2222-222222222222".parse().unwrap(),
            revision: 19,
            viewport_generation: 7,
        };
        worker.presented(identity, viewport, [10.0, 20.0]);
        assert_eq!(
            worker.committed_geometry,
            Some((identity, viewport, [10.0, 20.0]))
        );
        // Scaled as a zoom moves: the same output, its cells another size.
        worker.shown_at([15.0, 30.0]);
        assert_eq!(
            worker.committed_geometry,
            Some((identity, viewport, [15.0, 30.0]))
        );
        worker.invalidate_presentation();
        assert!(worker.committed_geometry.is_none());
        worker.shown_at([15.0, 30.0]);
        assert!(worker.committed_geometry.is_none());
        worker.presented(
            PresentationIdentity {
                viewport_generation: 6,
                ..identity
            },
            viewport,
            [10.0, 20.0],
        );
        assert!(worker.committed_geometry.is_none());
    }

    #[test]
    fn explicit_view_binding_is_optional_and_not_an_attachment_target() {
        let default = Arguments::try_parse_from(["bterm"]).unwrap();
        assert!(default.view_binding.is_none());
        let named = Arguments::try_parse_from([
            "bterm",
            "--view-binding",
            "work-left",
            "--session",
            "actual-session",
        ])
        .unwrap();
        assert_eq!(named.view_binding.as_deref(), Some("work-left"));
        assert_eq!(named.session.as_deref(), Some("actual-session"));
        assert!(Arguments::try_parse_from(["bterm", "--view-binding", ""]).is_err());
        assert!(Arguments::try_parse_from(["bterm", "--view-binding", "bad\nlabel"]).is_err());
    }

    #[test]
    fn native_pointer_projection_preserves_fractional_positions() {
        use bmux_frontend_runtime::input::PhysicalPoint;
        let viewport = PresentationViewport {
            columns: 80,
            rows: 24,
            generation: 1,
        };
        assert_eq!(
            pointer_position(PhysicalPoint { x: 15.0, y: 31.0 }, viewport, [10.0, 20.0]),
            Some([1.5, 1.55])
        );
        assert_eq!(
            pointer_position(PhysicalPoint { x: 800.0, y: 1.0 }, viewport, [10.0, 20.0]),
            None
        );
        assert_eq!(
            pointer_position(
                PhysicalPoint {
                    x: f64::NAN,
                    y: 1.0
                },
                viewport,
                [10.0, 20.0]
            ),
            None
        );
    }

    #[test]
    fn pointer_projection_requires_visible_committed_cell_bounds() {
        use bmux_frontend_runtime::input::PhysicalPoint;
        let viewport = PresentationViewport {
            columns: 80,
            rows: 24,
            generation: 2,
        };
        assert_eq!(
            pointer_cell(PhysicalPoint { x: 15.0, y: 31.0 }, viewport, [10.0, 20.0]),
            Some((1, 1))
        );
        assert_eq!(
            pointer_cell(PhysicalPoint { x: 800.0, y: 1.0 }, viewport, [10.0, 20.0]),
            None
        );
        assert_eq!(
            pointer_cell(PhysicalPoint { x: -1.0, y: 1.0 }, viewport, [10.0, 20.0]),
            None
        );
        assert_eq!(
            pointer_cell(
                PhysicalPoint {
                    x: f64::NAN,
                    y: 1.0
                },
                viewport,
                [10.0, 20.0]
            ),
            None
        );
    }

    #[test]
    fn a_window_never_has_more_cells_than_can_be_drawn() {
        let size = |width, height| bterm_native_platform::PhysicalSize { width, height };
        assert_eq!(
            window_cells(size(805, 490), [10.0, 20.0]).unwrap(),
            (80, 24)
        );
        let (columns, rows) = window_cells(size(16_384, 16_384), [8.0, 16.0]).unwrap();
        assert_eq!((columns, rows), (2048, 48));
        for width in [1, 1000, 100_000, u32::MAX] {
            let (columns, rows) = window_cells(size(width, u32::MAX), [1.0, 1.0]).unwrap();
            assert!(rows > 0 && u32::from(columns) * u32::from(rows) <= MAX_CELLS);
        }
    }

    #[test]
    fn projection_is_bounded_and_does_not_confuse_pixels_with_cells() {
        assert_eq!(projection_cells(960, 10.0).unwrap(), 96);
        assert_eq!(projection_cells(0, 10.0).unwrap(), 1);
        assert_eq!(projection_cells(u32::MAX, 1.0).unwrap(), u16::MAX);
        assert!(projection_cells(100, f32::NAN).is_err());
        assert!(projection_cells(100, 0.0).is_err());
    }
}
