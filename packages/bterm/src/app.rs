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
use bterm_native_renderer::{NativeRenderer, RendererOptions};
use std::path::PathBuf;

use crate::runtime_selection::RuntimeSelection;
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

fn native_pointer_icon(
    pointer: bmux_attach_pipeline::pointer_shape::ResolvedPointerShape,
) -> Option<bterm_native_platform::CursorIcon> {
    use bmux_attach_pipeline::pointer_shape::ResolvedPointerShape;
    use bmux_terminal_protocol::pointer_shape::PointerShape;
    use bterm_native_platform::CursorIcon;
    let ResolvedPointerShape::Shape(shape) = pointer else {
        return None;
    };
    Some(match shape {
        PointerShape::Alias => CursorIcon::Alias,
        PointerShape::Cell => CursorIcon::Cell,
        PointerShape::Copy => CursorIcon::Copy,
        PointerShape::Crosshair => CursorIcon::Crosshair,
        PointerShape::Default => CursorIcon::Default,
        PointerShape::EResize => CursorIcon::EResize,
        PointerShape::EwResize => CursorIcon::EwResize,
        PointerShape::Grab => CursorIcon::Grab,
        PointerShape::Grabbing => CursorIcon::Grabbing,
        PointerShape::Help => CursorIcon::Help,
        PointerShape::Move => CursorIcon::Move,
        PointerShape::NResize => CursorIcon::NResize,
        PointerShape::NeResize => CursorIcon::NeResize,
        PointerShape::NeswResize => CursorIcon::NeswResize,
        PointerShape::NoDrop => CursorIcon::NoDrop,
        PointerShape::NotAllowed => CursorIcon::NotAllowed,
        PointerShape::NsResize => CursorIcon::NsResize,
        PointerShape::NwResize => CursorIcon::NwResize,
        PointerShape::NwseResize => CursorIcon::NwseResize,
        PointerShape::Pointer => CursorIcon::Pointer,
        PointerShape::Progress => CursorIcon::Progress,
        PointerShape::SResize => CursorIcon::SResize,
        PointerShape::SeResize => CursorIcon::SeResize,
        PointerShape::SwResize => CursorIcon::SwResize,
        PointerShape::Text => CursorIcon::Text,
        PointerShape::VerticalText => CursorIcon::VerticalText,
        PointerShape::WResize => CursorIcon::WResize,
        PointerShape::Wait => CursorIcon::Wait,
        PointerShape::ZoomIn => CursorIcon::ZoomIn,
        PointerShape::ZoomOut => CursorIcon::ZoomOut,
    })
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
    fn start(&mut self, output: NativeOutput, viewport: PresentationViewport) -> Result<()>;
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

/// One display frame when the monitor does not report its refresh rate (60 Hz).
const FALLBACK_FRAME_INTERVAL: std::time::Duration = std::time::Duration::from_nanos(16_666_667);
/// Bounds on a reported frame interval: faster than 500 Hz or slower than 20 Hz is taken as
/// a misreport (some drivers report 0 or 1 Hz for virtual outputs).
const MIN_FRAME_INTERVAL: std::time::Duration = std::time::Duration::from_millis(2);
const MAX_FRAME_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);
/// How long a monitor's refresh rate is trusted before it is read again (the window may
/// have moved to another monitor).
const REFRESH_RECHECK: std::time::Duration = std::time::Duration::from_secs(1);

/// One frame at `refresh_millihertz`, bounded; 60 Hz when unknown or implausible.
fn frame_interval(refresh_millihertz: Option<u32>) -> std::time::Duration {
    refresh_millihertz
        .filter(|millihertz| *millihertz > 0)
        .map(|millihertz| {
            std::time::Duration::from_nanos(1_000_000_000_000 / u64::from(millihertz))
        })
        .filter(|interval| (MIN_FRAME_INTERVAL..=MAX_FRAME_INTERVAL).contains(interval))
        .unwrap_or(FALLBACK_FRAME_INTERVAL)
}

/// The window's animation and polling cadence: one frame of the monitor it is on, read
/// from the platform at most once per [`REFRESH_RECHECK`].
#[derive(Debug, Default)]
struct FrameCadence {
    interval: Option<std::time::Duration>,
    checked: Option<std::time::Instant>,
}

impl FrameCadence {
    fn interval(
        &mut self,
        now: std::time::Instant,
        refresh_millihertz: impl FnOnce() -> Option<u32>,
    ) -> std::time::Duration {
        if let (Some(interval), Some(checked)) = (self.interval, self.checked)
            && now.saturating_duration_since(checked) < REFRESH_RECHECK
        {
            return interval;
        }
        let interval = frame_interval(refresh_millihertz());
        self.interval = Some(interval);
        self.checked = Some(now);
        interval
    }

    /// Read the monitor again on next use (the window moved, resized or resumed).
    fn invalidate(&mut self) {
        self.checked = None;
    }
}

/// How soon events held back for a full attachment queue are offered again.
const INPUT_BACKLOG_RETRY: std::time::Duration = std::time::Duration::from_millis(2);

/// Most events held back for a full attachment queue. Pointer motion and scrolling coalesce,
/// so this fills only with keys and clicks typed faster than the attachment drains them.
const MAX_INPUT_BACKLOG: usize = 1024;

/// Events for the attachment held back while its bounded queue is full. A full queue is
/// backpressure, never a reason to close the window: events wait here in order and are offered
/// again on the next wake. Pointer motion coalesces (the latest position wins) and scrolling
/// sums, so a stalled attachment does not grow the backlog with them. Only a closed queue (the
/// attachment ended) is an error.
#[derive(Default)]
struct InputBacklog(std::collections::VecDeque<bmux_cli::attach::NativeAttachEvent>);

impl InputBacklog {
    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Offer `event` after everything held back, holding it too if the queue is full.
    fn deliver(
        &mut self,
        handle: &bmux_cli::attach::NativeAttachHandle,
        event: bmux_cli::attach::NativeAttachEvent,
    ) -> Result<()> {
        self.deliver_traced(handle, event, None)
    }

    /// [`Self::deliver`] with a key's latency trace, which rides with the event when it is
    /// offered at once (a held event's trace is dropped: its latency is the backlog's).
    fn deliver_traced(
        &mut self,
        handle: &bmux_cli::attach::NativeAttachHandle,
        event: bmux_cli::attach::NativeAttachEvent,
        trace: Option<bmux_plugin_sdk::perf_telemetry::trace::KeyTrace>,
    ) -> Result<()> {
        self.flush(handle)?;
        if !self.0.is_empty() {
            self.hold(event);
            return Ok(());
        }
        match handle.offer_traced(event, trace) {
            Ok(()) => Ok(()),
            Err(bmux_cli::attach::NativeOfferError::Full(event)) => {
                self.hold(*event);
                Ok(())
            }
            Err(bmux_cli::attach::NativeOfferError::Closed(_)) => {
                bail!("BMUX attachment input queue closed")
            }
        }
    }

    /// Offer held events in order until the queue is full again.
    fn flush(&mut self, handle: &bmux_cli::attach::NativeAttachHandle) -> Result<()> {
        while let Some(event) = self.0.pop_front() {
            match handle.offer(event) {
                Ok(()) => {}
                Err(bmux_cli::attach::NativeOfferError::Full(event)) => {
                    self.0.push_front(*event);
                    break;
                }
                Err(bmux_cli::attach::NativeOfferError::Closed(_)) => {
                    bail!("BMUX attachment input queue closed")
                }
            }
        }
        Ok(())
    }

    fn hold(&mut self, event: bmux_cli::attach::NativeAttachEvent) {
        if let Some(last) = self.0.back_mut()
            && coalesce_pointer(last, &event)
        {
            return;
        }
        if self.0.len() >= MAX_INPUT_BACKLOG {
            if let Some(motion) = self.0.iter().position(is_pointer_motion) {
                self.0.remove(motion);
            } else if is_pointer_motion(&event) {
                return;
            } else {
                eprintln!("bterm: attachment input backlog full; dropping {event:?}");
                return;
            }
        }
        self.0.push_back(event);
    }
}

fn is_pointer_motion(event: &bmux_cli::attach::NativeAttachEvent) -> bool {
    matches!(
        event,
        bmux_cli::attach::NativeAttachEvent::PointerAt {
            event: bmux_cli::attach::NativePanePointer::Motion { .. },
            ..
        }
    )
}

/// Merge `next` into `last` when both are pointer motion (the latest wins) or scrolling with
/// the same modifiers (the deltas add up) for the same presentation.
fn coalesce_pointer(
    last: &mut bmux_cli::attach::NativeAttachEvent,
    next: &bmux_cli::attach::NativeAttachEvent,
) -> bool {
    use bmux_cli::attach::{NativeAttachEvent::PointerAt, NativePanePointer};
    let (
        PointerAt {
            identity: last_identity,
            point: last_point,
            event: last_event,
        },
        PointerAt {
            identity,
            point,
            event,
        },
    ) = (last, next)
    else {
        return false;
    };
    if *last_identity != *identity {
        return false;
    }
    match (&mut *last_event, event) {
        (NativePanePointer::Motion { .. }, NativePanePointer::Motion { .. }) => {}
        (
            NativePanePointer::Scroll {
                delta_x: last_x,
                delta_y: last_y,
                modifiers: last_modifiers,
            },
            NativePanePointer::Scroll {
                delta_x,
                delta_y,
                modifiers,
            },
        ) if *last_modifiers == *modifiers => {
            *last_x = last_x.saturating_add(*delta_x);
            *last_y = last_y.saturating_add(*delta_y);
            *last_point = *point;
            return true;
        }
        _ => return false,
    }
    // Motion: the latest wins.
    *last_point = *point;
    *last_event = *event;
    true
}

/// The visual bell: white laid over the window, faintly.
const VISUAL_BELL_COLOR: [u8; 4] = [255, 255, 255, 48];

/// The window title while presentation is failing and the renderer is being rebuilt.
const RECOVERING_TITLE: &str = "Bterm (display error, recovering)";

/// How long to wait before rebuilding the renderer again after `attempts` failed rebuilds:
/// doubling from a quarter second, at most four seconds.
fn recovery_delay(attempts: u32) -> std::time::Duration {
    std::time::Duration::from_millis(250 << attempts.saturating_sub(1).min(4))
}

#[derive(Default)]
struct RetryBudget {
    attempts: u8,
    due: Option<std::time::Instant>,
}

impl RetryBudget {
    fn schedule(&mut self, now: std::time::Instant) -> Option<std::time::Duration> {
        if self.due.is_some() {
            return Some(std::time::Duration::ZERO);
        }
        if self.attempts >= 3 {
            return None;
        }
        let delay = std::time::Duration::from_millis(50 * (1_u64 << self.attempts));
        self.attempts += 1;
        self.due = Some(now + delay);
        Some(delay)
    }

    fn take_due(&mut self, now: std::time::Instant) -> bool {
        if self.due.is_some_and(|due| now >= due) {
            self.due = None;
            true
        } else {
            false
        }
    }
}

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
    /// When presentation keeps failing, the renderer is rebuilt rather than the window
    /// closed: the next attempt, while one is pending.
    recovery_due: Option<std::time::Instant>,
    /// Failed renderer rebuilds in a row, for backoff.
    recovery_attempts: u32,
    /// Whether the window title shows [`RECOVERING_TITLE`].
    recovering_title: bool,
    /// Animation and polling cadence, from the monitor's refresh rate.
    cadence: FrameCadence,
    clipboard: Result<
        bterm_native_platform::clipboard::Clipboard,
        bterm_native_platform::clipboard::ClipboardError,
    >,
    idle: IdleWindow,
    /// How the bell and notifications show.
    alerts: crate::alerts::AlertConfiguration,
    /// Posts notifications and runs the bell command off this thread.
    notifier: Option<crate::alerts::Notifier>,
    /// When the visual bell's flash ends, while it shows.
    flash_until: Option<std::time::Instant>,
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
}

/// Per-second activity of the window, for idle diagnostics: with `BTERM_RENDER_TELEMETRY=1`
/// the first event after each second prints one `bterm_idle` line of rates over the time
/// since the last (event-loop iterations, window events, wakes, redraws, dispatched
/// events, new presentations and retained-frame replays). A window showing an idle terminal
/// should report (close to) zero of each. Disabled, it costs one branch per event.
struct IdleWindow {
    enabled: bool,
    started: std::time::Instant,
    platform: bterm_native_platform::stats::LoopStats,
    dispatches: u64,
    presents: u64,
    replays: u64,
}

impl IdleWindow {
    fn new() -> Self {
        Self {
            enabled: std::env::var_os("BTERM_RENDER_TELEMETRY").is_some_and(|value| value == "1"),
            started: std::time::Instant::now(),
            platform: bterm_native_platform::stats::loop_stats(),
            dispatches: 0,
            presents: 0,
            replays: 0,
        }
    }

    /// Count one dispatched event, and report the window once a second has passed.
    fn dispatched(&mut self) {
        if !self.enabled {
            return;
        }
        self.dispatches += 1;
        let elapsed = self.started.elapsed();
        if elapsed < std::time::Duration::from_secs(1) {
            return;
        }
        let platform = bterm_native_platform::stats::loop_stats();
        let delta = platform.since(self.platform);
        let seconds = elapsed.as_secs_f64();
        #[allow(clippy::cast_precision_loss)] // Rates for people to read.
        let rate = |count: u64| count as f64 / seconds;
        eprintln!(
            "bterm_idle window_ms={} iterations_per_s={:.2} window_events_per_s={:.2} wakes_per_s={:.2} redraws_per_s={:.2} dispatches_per_s={:.2} presents_per_s={:.2} replays_per_s={:.2}",
            elapsed.as_millis(),
            rate(delta.iterations),
            rate(delta.window_events),
            rate(delta.wakes),
            rate(delta.redraws),
            rate(self.dispatches),
            rate(self.presents),
            rate(self.replays),
        );
        *self = Self {
            enabled: true,
            started: std::time::Instant::now(),
            platform,
            dispatches: 0,
            presents: 0,
            replays: 0,
        };
    }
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
            recovery_due: None,
            recovery_attempts: 0,
            recovering_title: false,
            cadence: FrameCadence::default(),
            clipboard: bterm_native_platform::clipboard::Clipboard::new(),
            idle: IdleWindow::new(),
            alerts: crate::alerts::AlertConfiguration::default(),
            notifier: None,
            flash_until: None,
            title: crate::window_title::DEFAULT_TITLE.to_string(),
            shortcuts: crate::window_shortcuts::WindowShortcuts::default(),
            size_file: None,
            palette: bterm_native_renderer::TerminalPalette::default(),
            cursor: crate::configuration::CursorConfiguration::default(),
            focused: true,
            link_hover: false,
            presented_pointer: Some(bterm_native_platform::CursorIcon::Default),
            blink: crate::cursor_blink::CursorBlink::default(),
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
        apply_window_typography(
            renderer,
            requested.clone(),
            metrics.scale_factor as f32,
            metrics.physical_size,
        )?;
        self.applied_typography = Some(requested);
        renderer.resize(metrics.physical_size);
        let [width, height] = renderer.cell_size();
        let columns = projection_cells(metrics.physical_size.width, width)?;
        let rows = projection_cells(metrics.physical_size.height, height)?;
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
            apply_window_typography(
                renderer,
                next.clone(),
                context.metrics().scale_factor as f32,
                context.metrics().physical_size,
            )?;
            self.applied_typography = Some(next);
            let cell = renderer.cell_size();
            let metrics = context.metrics();
            self.viewport.columns = projection_cells(metrics.physical_size.width, cell[0])?;
            self.viewport.rows = projection_cells(metrics.physical_size.height, cell[1])?;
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

    fn create_renderer(&self, context: &WindowContext<'_>) -> Result<NativeRenderer> {
        let metrics = context.metrics();
        let typography = self
            .typography
            .resolved(std::time::Instant::now(), metrics.scale_factor as f32);
        let mut renderer = self
            .runtime
            .block_on(NativeRenderer::with_typography(
                std::sync::Arc::new(context.surface_target()),
                RendererOptions {
                    size: metrics.physical_size,
                    scale_factor: metrics.scale_factor as f32,
                    font_size: typography.font_size,
                },
                typography,
                self.present_policy,
            ))
            .context("initialize native renderer")?;
        renderer.set_telemetry_enabled(
            std::env::var_os("BTERM_RENDER_TELEMETRY").is_some_and(|value| value == "1"),
        );
        renderer.set_palette(self.palette);
        renderer.set_cursor_options(self.cursor.options());
        renderer.set_focused(self.focused);
        let (mode, latency) = renderer.presentation_config();
        eprintln!(
            "bterm: surface present mode {} ({mode}), max frame latency {latency}",
            renderer.present_mode_name()
        );
        Ok(renderer)
    }

    /// Presentation failed past its retries: rebuild the renderer (a lost device or surface
    /// is the usual cause) instead of closing the window, keeping the attachment alive. The
    /// window title says so until a frame is shown again. A failed rebuild is tried again
    /// later, backing off to a few seconds.
    fn recover_renderer(&mut self, context: &mut WindowContext<'_>, reason: &str) -> Result<()> {
        let now = std::time::Instant::now();
        self.recovery_due = None;
        if !self.active || context.metrics().physical_size.is_empty() {
            return Ok(());
        }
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
                let delay = recovery_delay(self.recovery_attempts);
                eprintln!(
                    "bterm: renderer rebuild failed: {error:#}; trying again in {}ms",
                    delay.as_millis()
                );
                self.recovery_due = Some(now + delay);
                context.request_wake_at(now + delay);
                return Ok(());
            }
        };
        self.renderer = Some(renderer);
        let metrics = context.metrics();
        self.resize(metrics)?;
        self.worker
            .event(PlatformEvent::Resized(metrics), self.viewport)?;
        context.request_redraw();
        Ok(())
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
        if !matches!(event, PlatformEvent::CloseRequested)
            && let Some(output) = &self.output
        {
            output.service_clipboard(&mut self.clipboard);
        }
        let now = std::time::Instant::now();
        let physical_font = f64::from(
            self.typography
                .resolved(now, context.metrics().scale_factor as f32)
                .font_size,
        ) * context.metrics().scale_factor;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        // Finite resolved font metrics and the explicit milli-scale bounds fit u16.
        let pane_cap = (256_000.0 / physical_font).floor().clamp(125.0, 8000.0) as u16;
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
            context.request_redraw_at(now + std::time::Duration::from_millis(50));
        }
        if consumed {
            self.service_window(context);
            return Ok(());
        }
        match event {
            PlatformEvent::Resumed => {
                self.cadence.invalidate();
                context.set_ime_enabled(true);
                let metrics = context.metrics();
                self.renderer = Some(self.create_renderer(context)?);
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
                if metrics.physical_size.is_empty() || self.renderer.is_none() {
                    self.suspend_projection(context)?;
                } else {
                    self.active = true;
                    self.worker
                        .event(PlatformEvent::Resized(metrics), self.viewport)?;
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
                if self
                    .recovery_due
                    .is_some_and(|due| std::time::Instant::now() >= due)
                {
                    self.recover_renderer(context, "an earlier rebuild failed")?;
                }
                if self.retry.take_due(std::time::Instant::now()) {
                    self.worker.retry_presentation(self.viewport.generation)?;
                }
                let mut recover = None;
                let frame = self.frame_interval(context, std::time::Instant::now());
                if let Some(output) = &self.output {
                    if let Some(pending) = output.try_recv() {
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
                        let accepted = pending.present_with_telemetry(|delivery, frame_telemetry| {
                            if !active || metrics.physical_size.is_empty() {
                                Err("native surface is not drawable".into())
                            } else if delivery.identity.viewport_generation != viewport.generation {
                                Err(format!(
                                    "native presentation viewport is stale: received {}, current {}",
                                    delivery.identity.viewport_generation, viewport.generation,
                                ))
                            } else if !allocation_matches_viewport(
                                delivery.prepared.buffer().area().x,
                                delivery.prepared.buffer().area().y,
                                delivery.prepared.buffer().area().width,
                                delivery.prepared.buffer().area().height,
                                viewport,
                            ) {
                                Err("native presentation cell allocation does not match the viewport".into())
                            } else if last_output.is_some_and(|last| {
                                last.epoch != delivery.identity.epoch
                                    || last.revision >= delivery.identity.revision
                            }) {
                                Err(format!(
                                    "native presentation revision is stale: received {:?}, last displayed {:?}",
                                    delivery.identity, last_output,
                                ))
                            } else {
                                let renderer = renderer
                                    .as_mut()
                                    .ok_or_else(|| "native renderer unavailable".to_string())?;
                                // Output shows a cursor in its hidden phase.
                                renderer.set_cursor_blink_on(true);
                                let rendered = renderer.present_shared(std::sync::Arc::clone(&delivery.prepared));
                                *frame_telemetry = renderer.last_frame_telemetry();
                                rendered.map_err(|error| error.to_string())?;
                                bmux_plugin_sdk::perf_telemetry::trace::mark("bterm.presented", |fields| {
                                    fields.insert("revision".into(), delivery.identity.revision.into());
                                });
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
                        // Receipt has been delivered before optional diagnostic IO.
                        // Numeric values only: UUIDs are exact decimal u128 identities.
                        if let Some((attempts, sample)) = output.latest_telemetry()
                            && attempts.is_multiple_of(120)
                        {
                            let frame = sample.renderer.unwrap_or_default();
                            let (mode, latency) = self
                                .renderer
                                .as_ref()
                                .map_or((0, 0), NativeRenderer::presentation_config);
                            let refresh = context.nominal_refresh_millihertz();
                            if let Some(queue) = self
                                .worker
                                .input_queue_metrics()
                                .filter(|queue| queue.enabled)
                            {
                                eprintln!(
                                    "bterm_input_queue admitted={} dequeued={} full={} closed={} cancelled={} discarded={} pending={} high_water={} payload_bytes={} payload_high_water={} admission_p99_ns={} residence_p50_ns={} residence_p95_ns={} residence_p99_ns={}",
                                    queue.admitted,
                                    queue.dequeued,
                                    queue.rejected_full,
                                    queue.rejected_closed,
                                    queue.rejected_cancelled,
                                    queue.discarded,
                                    queue.pending,
                                    queue.pending_high_water,
                                    queue.payload_bytes,
                                    queue.payload_bytes_high_water,
                                    queue.admission_wait.p99_ns,
                                    queue.queue_residence.p50_ns,
                                    queue.queue_residence.p95_ns,
                                    queue.queue_residence.p99_ns
                                );
                            }
                            eprintln!(
                                "bterm_presentation attempts={} epoch={} revision={} attached={} viewport={} success={} superseded={} queue_ns={} output_ns={} renderer_sample={} renderer_ns={} text_ns={} image_ns={} acquire_ns={} encode_submit_ns={} gpu_wait_ns={} validation_ns={} present_call_ns={} present_mode={} max_frame_latency={} refresh_known={} nominal_refresh_millihertz={}",
                                attempts,
                                sample.identity.epoch.as_u128(),
                                sample.identity.revision,
                                sample.identity.attached_id.as_u128(),
                                sample.identity.viewport_generation,
                                u8::from(sample.succeeded),
                                output.superseded_count(),
                                sample.queue_ns,
                                sample.output_ns,
                                u8::from(sample.renderer.is_some()),
                                frame.total_ns,
                                frame.text_cpu_ns,
                                frame.image_cpu_ns,
                                frame.surface_acquire_ns,
                                frame.gpu_encode_submit_ns,
                                frame.gpu_wait_ns,
                                frame.gpu_validation_ns,
                                frame.present_call_ns,
                                mode,
                                latency,
                                u8::from(refresh.is_some()),
                                refresh.unwrap_or(0),
                            );
                        }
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
                                        "bterm: {error}; retry {}/3 in {}ms (viewport={}, surface={:?})",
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
                            self.retry = RetryBudget::default();
                            self.note_cursor_activity(std::time::Instant::now());
                            if self.recovery_attempts > 0 || self.recovery_due.is_some() {
                                self.recovery_attempts = 0;
                                self.recovery_due = None;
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
                    ) && let (Some(renderer), Some(retained)) =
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
                .map_err(|error| bmux_error::err!("native accessibility input: {error:?}"))?;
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
        if self.flash_until.is_some_and(|until| now >= until) {
            self.flash(context, false, now);
        }
        self.service_blink(context, now);
    }

    /// Output or a key: a blinking cursor shows now, and blinks a while longer. This pass
    /// paints it ([`Self::service_window`]).
    fn note_cursor_activity(&mut self, now: std::time::Instant) {
        self.blink.activity(
            now,
            std::time::Duration::from_secs(self.cursor.blink_timeout_seconds),
        );
    }

    /// Blink the cursor: show and hide it every interval while it blinks (its program or
    /// `[bterm.cursor].blink` asks, the window has focus, and there was a key or output
    /// lately). A cursor that stops blinking shows steadily; nothing then wakes the window.
    fn service_blink(&mut self, context: &mut WindowContext<'_>, now: std::time::Instant) {
        let Some(renderer) = &mut self.renderer else {
            return;
        };
        let blinks = self.active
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
        if !self.active || context.metrics().physical_size.is_empty() {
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
            self.flash_until = None;
            return;
        };
        renderer.set_flash(on.then_some(VISUAL_BELL_COLOR));
        self.flash_until = on.then(|| now + crate::alerts::VISUAL_BELL);
        if on {
            context.request_wake_at(now + crate::alerts::VISUAL_BELL);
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

/// Resolve intent, connect through the verified startup boundary, then run the
/// real native host on this process's main thread.
///
/// # Errors
/// Selection, compatibility, attach, and graphics failures remain visible.
pub fn run() -> Result<()> {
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
    // Without an explicit root, `--runtime` (else `[bterm.attach].runtime`) names a standard
    // runtime to attach to. Sandboxes and slots select their own.
    let standard_runtime = if arguments.runtime_root.is_none() {
        arguments
            .runtime
            .as_deref()
            .or(configuration.native.attach.runtime.as_deref())
    } else {
        None
    };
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
    } else if let Some(name) = standard_runtime {
        RuntimeSelection::External {
            roots: crate::runtime_paths::RuntimeRoots::standard(name)?,
        }
    } else {
        RuntimeSelection::resolve_configured(
            None,
            arguments.companion_path()?,
            configuration.inputs.paths.managed_roots()?,
            &configuration,
        )?
    };
    if matches!(arguments.command, Some(ConfigurationCommand::Config { .. })) {
        let roots = selection.roots();
        let mut output = configuration.effective_json();
        output["execution"] = serde_json::json!({
            "mode": if sandbox.is_some() { "sandbox-attach" } else if arguments.slot.is_some() { "slot-attach" } else if arguments.runtime_root.is_some() { "external" } else if standard_runtime.is_some() { "standard" } else { "managed" },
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
    let preference_target = match &selection {
        RuntimeSelection::Managed { identity, .. } => format!(
            "managed:{}:{}",
            identity.durable_roots.state_dir.display(),
            identity.scope_id,
        ),
        RuntimeSelection::External { roots } => format!("external:{}", roots.runtime_dir.display()),
    };
    let preferences = crate::zoom_preferences::PreferenceStore::for_configuration(
        &configuration,
        &preference_target,
    )?;
    // Complete compatibility/readiness admission before creating even a hidden
    // native surface. Keep the executor that owns the client's transport tasks.
    let runtime = switchy_async::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("create companion connection executor")?;
    let (client, preparation) = runtime.block_on(
        crate::runtime_launch::prepare_native_configured(&selection, &configuration),
    )?;
    run_window_prepared(
        event_loop,
        BmuxWorker {
            view_binding: arguments.view_binding,
            pane_zoom: Some(crate::pane_zoom::session::PaneZoomSession::new(
                native.zoom.clone(),
                Some(preferences.clone()),
            )?),
            preparation,
            prepared: Some(PreparedConnection { client, runtime }),
            selection,
            config: Some(configuration.bmux.clone()),
            configuration: Some(configuration),
            native_reload: Default::default(),
            frozen_configuration: sandbox.is_some(),
            target: arguments.session.unwrap_or_default(),
            handle: None,
            thread: None,
            result: None,
            positioned_sizing: Default::default(),
            committed_geometry: None,
            pointer: None,
            drag: None,
            scroll_remainder: [0.0; 2],
            modifiers: bmux_frontend_runtime::input::Modifiers::default(),
            delivered: None,
            backlog: InputBacklog::default(),
            alerts: crate::alerts::AlertInbox::default(),
            title: crate::window_title::TitleSlot::default(),
        },
        options,
        native,
        preferences,
        size_file,
        palette,
    )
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

/// The connection and its executor are one ownership unit. Dropping an
/// intermediate executor and reconnecting would lose transport tasks and reopen
/// admission against a potentially different runtime incarnation.
struct PreparedConnection<C> {
    client: C,
    runtime: switchy_async::runtime::Runtime,
}

fn live_pane_binding(
    event: &bmux_cli::attach::NativeAttachEvent,
) -> Result<crate::pane_zoom::PaneViewBinding> {
    let bmux_cli::attach::NativeAttachEvent::SetPaneZoom { target, .. } = event else {
        bmux_error::bail!("not a pane zoom target");
    };
    crate::pane_zoom::PaneViewBinding::new(
        &format!(
            "{}/{}/{}",
            target.identity.epoch, target.identity.attached_id, target.view_id
        ),
        &format!("{}/{}", target.pane_id, target.execution_id),
    )
}

fn same_live_pane(
    previous: &bmux_cli::attach::NativeAttachEvent,
    current: &bmux_cli::attach::NativeAttachEvent,
) -> bool {
    let (
        bmux_cli::attach::NativeAttachEvent::SetPaneZoom {
            target: previous, ..
        },
        bmux_cli::attach::NativeAttachEvent::SetPaneZoom {
            target: current, ..
        },
    ) = (previous, current)
    else {
        return false;
    };
    previous.identity.epoch == current.identity.epoch
        && previous.identity.attached_id == current.identity.attached_id
        && previous.pane_id == current.pane_id
        && previous.view_id == current.view_id
        && previous.execution_id == current.execution_id
}

struct BmuxWorker {
    view_binding: Option<String>,
    preparation: Option<crate::runtime_launch::NativePreparation>,
    prepared: Option<PreparedConnection<bmux_client::BmuxClient>>,
    selection: RuntimeSelection,
    configuration: Option<crate::configuration::ResolvedConfiguration>,
    native_reload:
        std::sync::Arc<std::sync::Mutex<Option<crate::configuration::NativeConfiguration>>>,
    frozen_configuration: bool,
    config: Option<bmux_config::BmuxConfig>,
    target: String,
    handle: Option<bmux_cli::attach::NativeAttachHandle>,
    thread: Option<std::thread::JoinHandle<()>>,
    result: Option<std::sync::mpsc::Receiver<Result<()>>>,
    pane_zoom:
        Option<crate::pane_zoom::session::PaneZoomSession<bmux_cli::attach::NativeAttachEvent>>,
    positioned_sizing: crate::positioned_zoom_sizing::PositionedZoomSizing,
    committed_geometry: Option<(PresentationIdentity, PresentationViewport, [f32; 2])>,
    pointer: Option<bmux_frontend_runtime::input::PhysicalPoint>,
    drag: Option<bmux_frontend_runtime::input::PointerButton>,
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
                let scale_millis = (scale * 1000.0).round().clamp(125.0, 8000.0) as u16;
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
        // The window's renderer draws projected pictures itself; the attachment prepares
        // its frames for that declaration.
        host.set_picture_capabilities(bterm_native_renderer::PICTURE_CAPABILITIES);
        host.set_config_paths(self.selection.roots().config_paths());
        let configuration = self.configuration.clone();
        if let Some(configuration) = &configuration {
            let captured = configuration.clone();
            let native_reload = std::sync::Arc::clone(&self.native_reload);
            let last_native = std::sync::Mutex::new(captured.native.clone());
            let frozen = self.frozen_configuration
                || matches!(self.selection, RuntimeSelection::External { .. });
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
        let prepared = self
            .prepared
            .take()
            .context("verified companion connection was already transferred")?;
        let mut preparation = self.preparation.take();
        if let Some(preparation) = &mut preparation {
            host.set_attach_committed(preparation.commit_callback());
        }
        let paths = self.selection.roots().config_paths();
        let target = self.target.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        let (admit_tx, admit_rx) = std::sync::mpsc::sync_channel(1);
        let (result_tx, result_rx) = std::sync::mpsc::sync_channel(1);
        self.result = Some(result_rx);
        self.thread = Some(
            std::thread::Builder::new()
                .name("bterm-attach".into())
                .spawn(move || {
                    let PreparedConnection { client, runtime } = prepared;
                    // The plugin instances the attachment keeps (its
                    // presentations among them) run on this runtime: own it
                    // for them, so it outlives them.
                    let driver = match bmux_cli::runtime_owner::RuntimeDriver::new(runtime) {
                        Ok(driver) => driver,
                        Err(error) => {
                            drop(client);
                            let _ =
                                ready_tx.send(Err(format!("own the attachment runtime: {error}")));
                            let _ = result_tx.send(Err(bmux_error::Error::from(error)));
                            let _ = output.wake();
                            return;
                        }
                    };
                    let owner = driver.owner();
                    let result = (|| -> Result<()> {
                        // This state is thread-local: initialize it on the same
                        // thread that polls attachment, and report failure while
                        // the window is still hidden.
                        if let Err(error) = bmux_cli::attach::initialize_native_runtime_state(
                            &config, &paths, &owner,
                        ) {
                            let _ = ready_tx.send(Err(format!("{error:#}")));
                            return Err(error);
                        }
                        ready_tx
                            .send(Ok(()))
                            .map_err(|_| bmux_error::err!("native startup was abandoned"))?;
                        // A late initialization result cannot admit attachment
                        // after the window thread's bounded wait has failed.
                        admit_rx
                            .recv_timeout(std::time::Duration::from_secs(10))
                            .context("native attachment admission was abandoned")?;
                        // Never retry this operation: default-target resolution
                        // and attach may already have admitted execution effects.
                        owner.handle().block_on(async {
                            let attach = async {
                                bmux_cli::attach::run_native_with_client(
                                    client, &target, config, host,
                                )
                                .await?;
                                Ok(())
                            };
                            if let Some(preparation) = preparation {
                                preparation.run(attach).await
                            } else {
                                attach.await
                            }
                        })
                    })();
                    drop(owner);
                    let result = result.and_then(|()| {
                        driver.shutdown().map_err(|error| {
                            bmux_error::err!("attachment runtime shutdown: {error}")
                        })
                    });
                    let _ = result_tx.send(result);
                    let _ = output.wake();
                })
                .context("start BMUX attachment worker")?,
        );
        ready_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .context("wait for native attachment initialization")?
            .map_err(bmux_error::Error::msg)?;
        admit_tx
            .send(())
            .context("admit initialized native attachment")?;
        Ok(())
    }

    fn event(&mut self, event: PlatformEvent, viewport: PresentationViewport) -> Result<()> {
        use bmux_cli::attach::NativeAttachEvent;
        let event = match event {
            PlatformEvent::Input(bmux_frontend_runtime::input::InputEvent::PointerMoved {
                position,
            }) => {
                self.pointer = Some(position);
                match self.committed_geometry {
                    Some((identity, committed, cell))
                        if committed.generation == viewport.generation =>
                    {
                        pointer_position(position, committed, cell).map(|point| {
                            NativeAttachEvent::PointerAt {
                                identity,
                                point,
                                event: bmux_cli::attach::NativePanePointer::Motion {
                                    drag: self.drag,
                                    modifiers: self.modifiers,
                                },
                            }
                        })
                    }
                    _ => None,
                }
            }
            PlatformEvent::Input(bmux_frontend_runtime::input::InputEvent::PointerLeft) => {
                self.pointer = None;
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
                    return Ok(());
                }
                self.drag = if phase == bmux_frontend_runtime::input::KeyPhase::Release {
                    None
                } else {
                    Some(button)
                };
                match (self.committed_geometry, self.pointer) {
                    (Some((identity, committed, cell)), Some(pointer))
                        if committed.generation == viewport.generation =>
                    {
                        pointer_position(pointer, committed, cell).map(|point| {
                            NativeAttachEvent::PointerAt {
                                identity,
                                point,
                                event: bmux_cli::attach::NativePanePointer::Mouse {
                                    button,
                                    phase,
                                    modifiers,
                                },
                            }
                        })
                    }
                    _ => None,
                }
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
                            let (x, y) = match delta {
                                bmux_frontend_runtime::input::ScrollDelta::Lines { x, y } => (x, y),
                                bmux_frontend_runtime::input::ScrollDelta::Pixels { x, y } => {
                                    (x / f64::from(cell[0]), y / f64::from(cell[1]))
                                }
                            };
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
            PlatformEvent::Focused(focused) => Some(NativeAttachEvent::Input(
                bmux_frontend_runtime::input::InputEvent::Focus(focused),
            )),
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
            _ => None,
        };
        if let (Some(handle), Some(event)) = (&self.handle, event) {
            // The platform's latency trace of this key, when tracing (none otherwise).
            let trace = matches!(
                event,
                NativeAttachEvent::Input(bmux_frontend_runtime::input::InputEvent::Key(_))
            )
            .then(bterm_native_platform::stats::take_key_trace)
            .flatten();
            self.backlog.deliver_traced(handle, event, trace)?;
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
            )?;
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
        self.committed_geometry = Some((identity, viewport, cell));
    }

    fn shown_at(&mut self, cell: [f32; 2]) {
        if let Some((_, _, shown)) = &mut self.committed_geometry {
            *shown = cell;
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
        self.drag = None;
        self.scroll_remainder = [0.0; 2];
    }

    fn retry_presentation(&mut self, viewport_generation: u64) -> Result<()> {
        if let Some(handle) = &self.handle {
            self.backlog.deliver(
                handle,
                bmux_cli::attach::NativeAttachEvent::RetryPresentation {
                    viewport_generation,
                },
            )?;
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
        // Dropping the join handle is deliberate: never block the native main
        // thread on a provider or stop a persistent runtime as a window side effect.
        self.thread.take();
    }

    fn check(&mut self) -> Result<bool> {
        if let Some(handle) = &self.handle {
            self.backlog.flush(handle)?;
        }
        if let Some(result) = &self.result {
            match result.try_recv() {
                Ok(result) => {
                    self.result = None;
                    result?;
                    return Ok(true);
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    bail!("BMUX attachment worker exited without a result")
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        Ok(false)
    }
}

/// Open the real platform host with an existing BMUX frontend integration.
pub fn run_window(worker: impl AttachWorker) -> Result<()> {
    run_window_with_options(worker, WindowOptions::default())
}

fn run_window_prepared(
    event_loop: bterm_native_platform::NativeEventLoop,
    worker: impl AttachWorker,
    options: WindowOptions,
    native: crate::configuration::NativeConfiguration,
    preferences: crate::zoom_preferences::PreferenceStore,
    size_file: Option<PathBuf>,
    palette: bterm_native_renderer::TerminalPalette,
) -> Result<()> {
    let mut application = Application::configured(worker, native, Some(preferences))?;
    application.size_file = size_file;
    application.palette = palette;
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

fn accumulate_scroll(remainder: &mut [f64; 2], x: f64, y: f64) -> (i16, i16) {
    let mut steps = [0_i16; 2];
    for (axis, delta) in [x, y].into_iter().enumerate() {
        if !delta.is_finite() {
            continue;
        }
        let total = remainder[axis] + delta;
        let whole = total
            .trunc()
            .clamp(f64::from(i16::MIN), f64::from(i16::MAX));
        steps[axis] = whole as i16;
        remainder[axis] = (total - whole).clamp(-1.0, 1.0);
    }
    (steps[0], steps[1])
}

impl BmuxWorker {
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

/// Whether a click's modifiers ask to open the link under it: cmd on macOS, ctrl elsewhere.
const fn link_modifier(modifiers: bmux_frontend_runtime::input::Modifiers) -> bool {
    if cfg!(target_os = "macos") {
        modifiers.super_key
    } else {
        modifiers.control
    }
}

/// Convert framebuffer pixels to fractional presentation coordinates. Content
/// cell mapping belongs to the committed CLI compositor, not this adapter.
fn pointer_position(
    point: bmux_frontend_runtime::input::PhysicalPoint,
    viewport: PresentationViewport,
    cell: [f32; 2],
) -> Option<[f64; 2]> {
    if !point.x.is_finite()
        || !point.y.is_finite()
        || point.x < 0.0
        || point.y < 0.0
        || !cell.iter().all(|value| value.is_finite() && *value > 0.0)
    {
        return None;
    }
    let position = [point.x / f64::from(cell[0]), point.y / f64::from(cell[1])];
    (position[0] < f64::from(viewport.columns) && position[1] < f64::from(viewport.rows))
        .then_some(position)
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

fn apply_window_typography(
    renderer: &mut NativeRenderer,
    mut typography: bterm_native_renderer::text::RendererTypography,
    dpi: f32,
    size: bterm_native_platform::PhysicalSize,
) -> Result<()> {
    // Reserve headroom beneath the renderer's cell/vertex budgets. Tiny valid
    // user targets must not publish millions of cells and fail every retry.
    let previous = renderer.typography().clone();
    let result = (|| -> Result<()> {
        for _ in 0..8 {
            renderer.set_typography_and_scale(typography.clone(), dpi)?;
            let cell = renderer.cell_size();
            let columns = projection_cells(size.width, cell[0])?;
            let rows = projection_cells(size.height, cell[1])?;
            let count = u64::from(columns) * u64::from(rows);
            if count <= 100_000 {
                return Ok(());
            }
            let factor = ((count as f64 / 100_000.0).sqrt() * 1.01) as f32;
            let next = (typography.font_size * factor).min(256.0_f32.min(256.0 / dpi));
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

fn allocation_matches_viewport(
    x: u16,
    y: u16,
    width: u16,
    height: u16,
    viewport: PresentationViewport,
) -> bool {
    x == 0 && y == 0 && width == viewport.columns && height == viewport.rows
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

    fn pointer(
        identity: PresentationIdentity,
        x: f64,
        event: bmux_cli::attach::NativePanePointer,
    ) -> bmux_cli::attach::NativeAttachEvent {
        bmux_cli::attach::NativeAttachEvent::PointerAt {
            identity,
            point: [x, 1.0],
            event,
        }
    }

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
    fn frame_interval_follows_the_monitor_refresh_rate() {
        use std::time::Duration;
        assert_eq!(
            frame_interval(Some(60_000)),
            Duration::from_nanos(16_666_666)
        );
        assert_eq!(
            frame_interval(Some(144_000)),
            Duration::from_nanos(6_944_444)
        );
        assert_eq!(
            frame_interval(Some(240_000)),
            Duration::from_nanos(4_166_666)
        );
        assert_eq!(
            frame_interval(Some(30_000)),
            Duration::from_nanos(33_333_333)
        );
        // Unknown or implausible rates fall back to 60 Hz.
        for misreport in [None, Some(0), Some(1_000), Some(10_000_000)] {
            assert_eq!(frame_interval(misreport), FALLBACK_FRAME_INTERVAL);
        }
    }

    #[test]
    fn frame_cadence_reads_the_monitor_at_most_once_per_recheck() {
        let start = std::time::Instant::now();
        let mut cadence = FrameCadence::default();
        let reads = std::cell::Cell::new(0);
        let read = |rate| {
            reads.set(reads.get() + 1);
            Some(rate)
        };
        assert_eq!(
            cadence.interval(start, || read(120_000)),
            frame_interval(Some(120_000))
        );
        // Within the recheck window the cached interval is used.
        assert_eq!(
            cadence.interval(start + REFRESH_RECHECK / 2, || read(60_000)),
            frame_interval(Some(120_000))
        );
        assert_eq!(reads.get(), 1);
        // After it, or once invalidated, the monitor is read again.
        assert_eq!(
            cadence.interval(start + REFRESH_RECHECK, || read(60_000)),
            frame_interval(Some(60_000))
        );
        cadence.invalidate();
        assert_eq!(
            cadence.interval(start + REFRESH_RECHECK, || read(144_000)),
            frame_interval(Some(144_000))
        );
        assert_eq!(reads.get(), 3);
    }

    /// A full attachment queue holds events back in order instead of failing; motion
    /// coalesces to the latest and scrolling sums; only a closed queue is an error.
    #[test]
    fn full_attach_queue_holds_input_back_and_coalesces_pointer_motion() {
        use bmux_cli::attach::{NativeAttachEvent, NativePanePointer};
        let (handle, host) =
            bmux_cli::attach::NativeAttachHost::channel(80, 24, 1, |_| Ok(())).unwrap();
        let mut filled = 0;
        while handle.offer(NativeAttachEvent::PasteFromClipboard).is_ok() {
            filled += 1;
        }
        assert!(filled > 0);
        let identity = PresentationIdentity {
            epoch: switchy_uuid::Uuid::nil(),
            revision: 1,
            attached_id: switchy_uuid::Uuid::nil(),
            viewport_generation: 1,
        };
        let motion = NativePanePointer::Motion {
            drag: None,
            modifiers: bmux_frontend_runtime::input::Modifiers::default(),
        };
        let scroll = |delta_y| NativePanePointer::Scroll {
            delta_x: 0,
            delta_y,
            modifiers: bmux_frontend_runtime::input::Modifiers::default(),
        };
        let mut backlog = InputBacklog::default();
        for x in 0..50 {
            backlog
                .deliver(&handle, pointer(identity, f64::from(x), motion))
                .unwrap();
        }
        assert_eq!(backlog.0.len(), 1, "motion coalesces");
        assert!(matches!(
            backlog.0.back(),
            Some(NativeAttachEvent::PointerAt { point, .. }) if point[0] == 49.0
        ));
        backlog.deliver(&handle, NativeAttachEvent::Close).unwrap();
        backlog
            .deliver(&handle, pointer(identity, 3.0, scroll(2)))
            .unwrap();
        backlog
            .deliver(&handle, pointer(identity, 4.0, scroll(-5)))
            .unwrap();
        assert_eq!(backlog.0.len(), 3, "a key between motions keeps its order");
        assert!(matches!(
            backlog.0.back(),
            Some(NativeAttachEvent::PointerAt {
                event: NativePanePointer::Scroll { delta_y: -3, .. },
                ..
            })
        ));
        // Still full: flushing keeps everything, in order.
        backlog.flush(&handle).unwrap();
        assert_eq!(backlog.0.len(), 3);
        drop(host);
        assert!(
            backlog.flush(&handle).is_err(),
            "a closed queue is an error"
        );
    }

    #[test]
    fn input_backlog_is_bounded_dropping_motion_first() {
        use bmux_cli::attach::{NativeAttachEvent, NativePanePointer};
        let identity = PresentationIdentity {
            epoch: switchy_uuid::Uuid::nil(),
            revision: 1,
            attached_id: switchy_uuid::Uuid::nil(),
            viewport_generation: 1,
        };
        let motion = NativePanePointer::Motion {
            drag: None,
            modifiers: bmux_frontend_runtime::input::Modifiers::default(),
        };
        let mut backlog = InputBacklog::default();
        backlog.hold(pointer(identity, 0.0, motion));
        for _ in 1..MAX_INPUT_BACKLOG {
            backlog.hold(NativeAttachEvent::PasteFromClipboard);
        }
        assert_eq!(backlog.0.len(), MAX_INPUT_BACKLOG);
        backlog.hold(NativeAttachEvent::Close);
        assert_eq!(backlog.0.len(), MAX_INPUT_BACKLOG);
        assert!(!backlog.0.iter().any(is_pointer_motion), "motion made room");
        assert!(matches!(backlog.0.back(), Some(NativeAttachEvent::Close)));
        backlog.hold(pointer(identity, 1.0, motion));
        assert!(
            !backlog.0.iter().any(is_pointer_motion),
            "new motion is dropped when full"
        );
    }

    #[test]
    fn renderer_rebuilds_back_off_to_a_few_seconds() {
        assert_eq!(recovery_delay(1), std::time::Duration::from_millis(250));
        assert_eq!(recovery_delay(2), std::time::Duration::from_millis(500));
        assert_eq!(recovery_delay(5), std::time::Duration::from_secs(4));
        assert_eq!(recovery_delay(50), std::time::Duration::from_secs(4));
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
    fn displayed_allocation_must_match_complete_native_grid() {
        let viewport = PresentationViewport {
            columns: 80,
            rows: 24,
            generation: 1,
        };
        assert!(allocation_matches_viewport(0, 0, 80, 24, viewport));
        assert!(!allocation_matches_viewport(0, 0, 1, 1, viewport));
        assert!(!allocation_matches_viewport(1, 0, 80, 24, viewport));
        assert!(!allocation_matches_viewport(0, 1, 80, 24, viewport));
        assert!(!allocation_matches_viewport(0, 0, 80, 25, viewport));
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
    fn native_pointer_mapping_covers_css_and_keeps_hidden_distinct() {
        use bmux_attach_pipeline::pointer_shape::ResolvedPointerShape;
        use bmux_terminal_protocol::pointer_shape::PointerShape;
        use bterm_native_platform::CursorIcon;
        for shape in PointerShape::ALL {
            assert!(native_pointer_icon(ResolvedPointerShape::Shape(shape)).is_some());
        }
        assert_eq!(native_pointer_icon(ResolvedPointerShape::Hidden), None);
        assert_eq!(
            native_pointer_icon(ResolvedPointerShape::Shape(PointerShape::Grabbing)),
            Some(CursorIcon::Grabbing)
        );
        assert_eq!(
            native_pointer_icon(ResolvedPointerShape::Shape(PointerShape::Default)),
            Some(CursorIcon::Default)
        );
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
            preparation: None,
            prepared: None,
            selection: RuntimeSelection::External {
                roots: crate::runtime_paths::RuntimeRoots::from_root(std::env::temp_dir()).unwrap(),
            },
            config: None,
            configuration: None,
            native_reload: Default::default(),
            frozen_configuration: false,
            target: String::new(),
            handle: None,
            thread: None,
            result: None,
            positioned_sizing: Default::default(),
            committed_geometry: None,
            pointer: None,
            drag: None,
            scroll_remainder: [0.0; 2],
            modifiers: bmux_frontend_runtime::input::Modifiers::default(),
            delivered: None,
            backlog: InputBacklog::default(),
            alerts: crate::alerts::AlertInbox::default(),
            title: crate::window_title::TitleSlot::default(),
        }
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
    fn prepared_connection_transfers_its_original_executor_and_client() {
        let runtime = switchy_async::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let client = std::sync::Arc::new(());
        let expected = client.clone();
        let (release, released) = switchy_async::sync::oneshot::channel();
        // Model a transport task created during connection preparation. It must
        // still be driven after the client moves to the attachment thread.
        let transport = runtime.spawn(async move {
            released.await.unwrap();
            switchy_async::time::sleep(std::time::Duration::from_millis(1)).await;
            42
        });
        let prepared = PreparedConnection { client, runtime };
        std::thread::spawn(move || {
            let PreparedConnection { client, runtime } = prepared;
            assert!(std::sync::Arc::ptr_eq(&client, &expected));
            release.send(()).unwrap();
            assert_eq!(
                runtime.block_on(async {
                    switchy_async::time::timeout(bmux_test_support::wait::HANG_GUARD, transport)
                        .await
                        .unwrap()
                        .unwrap()
                }),
                42
            );
        })
        .join()
        .unwrap();
    }

    #[test]
    fn abandoned_prepared_connection_drops_client_before_executor() {
        struct ClientDropProbe {
            runtime: switchy_async::runtime::Handle,
        }
        impl Drop for ClientDropProbe {
            fn drop(&mut self) {
                // The connection may release runtime-owned transport resources
                // during drop; its executor must still be available then.
                self.runtime.block_on(async {
                    switchy_async::time::sleep(std::time::Duration::from_millis(1)).await;
                });
            }
        }
        let runtime = switchy_async::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let client = ClientDropProbe {
            runtime: runtime.handle().clone(),
        };
        drop(PreparedConnection { client, runtime });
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
    fn retry_budget_is_backed_off_bounded_and_never_due_early() {
        let now = std::time::Instant::now();
        let mut budget = RetryBudget::default();
        for millis in [50, 100, 200] {
            let delay = std::time::Duration::from_millis(millis);
            assert_eq!(budget.schedule(now), Some(delay));
            assert!(!budget.take_due(now));
            assert!(budget.take_due(now + delay));
            assert!(!budget.take_due(now + delay));
        }
        assert_eq!(budget.schedule(now), None);
    }

    #[test]
    fn fractional_scroll_accumulates_and_rejects_nonfinite_input() {
        let mut remainder = [0.0; 2];
        assert_eq!(accumulate_scroll(&mut remainder, 0.4, -0.4), (0, 0));
        assert_eq!(accumulate_scroll(&mut remainder, 0.8, -0.8), (1, -1));
        assert_eq!(
            accumulate_scroll(&mut remainder, f64::NAN, f64::INFINITY),
            (0, 0)
        );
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
    fn projection_is_bounded_and_does_not_confuse_pixels_with_cells() {
        assert_eq!(projection_cells(960, 10.0).unwrap(), 96);
        assert_eq!(projection_cells(0, 10.0).unwrap(), 1);
        assert_eq!(projection_cells(u32::MAX, 1.0).unwrap(), u16::MAX);
        assert!(projection_cells(100, f32::NAN).is_err());
        assert!(projection_cells(100, 0.0).is_err());
    }
}
