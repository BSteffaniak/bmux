//! Winit is an implementation detail of this module. Window lifetime is main-thread owned.

use std::cell::Cell;
use std::sync::{
    Arc, Mutex, PoisonError,
    atomic::{AtomicBool, Ordering},
};
use std::time::Instant;
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::window::{Window, WindowId};

use crate::{LogicalSize, PhysicalRect, PhysicalSize, WindowMetrics};

/// Native window creation parameters. Sizes are logical pixels, never terminal cells.
#[derive(Clone, Debug)]
pub struct WindowOptions {
    pub title: String,
    pub initial_size: LogicalSize,
    /// Whether to request native titlebar/chrome (default: `true`).
    /// Applied only when creating the window; changing configuration does not
    /// update an existing window. This does not disable resizing or focus.
    pub decorations: bool,
    /// The application's identity to the window system: the Wayland `app_id` and the X11
    /// `WM_CLASS`, which docks, task switchers and window rules match (and desktop files name
    /// in `StartupWMClass`).
    pub app_id: String,
    /// Open maximized.
    pub maximized: bool,
    /// Open fullscreen (borderless, on the current monitor).
    pub fullscreen: bool,
    /// Which Option keys act as Alt on macOS.
    pub option_as_alt: crate::input::OptionAsAlt,
}

impl Default for WindowOptions {
    fn default() -> Self {
        Self {
            title: "Bterm".into(),
            decorations: true,
            initial_size: LogicalSize {
                width: 960.0,
                height: 640.0,
            },
            app_id: "bterm".into(),
            maximized: false,
            fullscreen: false,
            option_as_alt: crate::input::OptionAsAlt::default(),
        }
    }
}

impl WindowOptions {
    fn attributes(&self) -> winit::window::WindowAttributes {
        let attributes = Window::default_attributes()
            // AccessKit must attach before the native window becomes visible.
            .with_visible(false)
            .with_title(&self.title)
            .with_decorations(self.decorations)
            .with_maximized(self.maximized)
            .with_fullscreen(
                self.fullscreen
                    .then_some(winit::window::Fullscreen::Borderless(None)),
            )
            .with_inner_size(winit::dpi::LogicalSize::new(
                self.initial_size.width,
                self.initial_size.height,
            ));
        #[cfg(target_os = "linux")]
        let attributes = {
            use winit::platform::{
                wayland::WindowAttributesExtWayland, x11::WindowAttributesExtX11,
            };
            let attributes =
                WindowAttributesExtWayland::with_name(attributes, &self.app_id, &self.app_id);
            WindowAttributesExtX11::with_name(attributes, &self.app_id, &self.app_id)
        };
        // The window composes no characters with an Option key that acts as Alt, dead keys
        // (Option+E) included.
        #[cfg(target_os = "macos")]
        let attributes = winit::platform::macos::WindowAttributesExtMacOS::with_option_as_alt(
            attributes,
            self.option_as_alt.into(),
        );
        attributes
    }
}

/// How urgently the window asks for the person's attention (a bell or notification while
/// another window has focus).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Attention {
    /// Mark the window (a flashing task bar entry, an urgency hint).
    Informational,
    /// Ask more insistently where the platform distinguishes it (a bouncing dock icon).
    Critical,
}

/// Owned lifecycle notifications. None acknowledge successful presentation.
#[derive(Clone, Debug, PartialEq)]
pub enum PlatformEvent {
    Resumed,
    Suspended,
    Resized(WindowMetrics),
    RedrawRequested,
    Focused(bool),
    /// The window was covered or minimized (`true`), or shows again, where the platform says
    /// (macOS, X11, Web, iOS; not Wayland or Windows).
    Occluded(bool),
    /// The compositor took a frame ([`WindowContext::present_notifier`]) and asks for the next
    /// one: the window can be seen. Only on Wayland, where nothing else says so.
    FrameShown,
    CloseRequested,
    /// A native clipboard paste command (OS action or platform shortcut).
    PasteRequested,
    /// A native clipboard copy command (OS action or platform shortcut): copy the selection.
    CopyRequested,
    Wake,
    Input(crate::input::InputEvent),
}

/// Host/consumer errors stop the loop rather than pretending a frame was displayed.
#[derive(Debug, switchy_error_derive::Error)]
pub enum PlatformError {
    /// Windows, so far.
    #[error("bterm does not support this operating system yet: it runs on Linux and macOS")]
    Unsupported,
    #[error("invalid initial logical window size")]
    InvalidSize,
    #[error("native event loop: {0}")]
    EventLoop(String),
    #[error("native window creation: {0}")]
    Window(String),
    #[error("native application: {0}")]
    Application(String),
}

#[derive(Default)]
struct WakeGate(AtomicBool);

impl WakeGate {
    fn try_queue(&self) -> bool {
        !self.0.swap(true, Ordering::AcqRel)
    }
    fn clear(&self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Thread-safe wake-only handle; carries no unbounded application payload queue.
#[derive(Clone)]
pub struct PlatformProxy {
    proxy: EventLoopProxy<()>,
    pending: Arc<WakeGate>,
}

impl PlatformProxy {
    pub fn wake(&self) -> Result<(), PlatformError> {
        if !self.pending.try_queue() {
            return Ok(());
        }
        self.proxy.send_event(()).map_err(|err| {
            self.pending.clear();
            PlatformError::EventLoop(err.to_string())
        })
    }
}

/// Opaque window lifetime token for the renderer's native surface adapter.
/// A token keeps its window alive, but does not authorize presentation after suspend.
#[derive(Clone)]
pub struct SurfaceTarget {
    // Retain the native window even when the renderer adapter feature is disabled.
    _window: Arc<Window>,
}

#[cfg(feature = "renderer-adapter")]
impl raw_window_handle::HasWindowHandle for SurfaceTarget {
    fn window_handle(
        &self,
    ) -> Result<raw_window_handle::WindowHandle<'_>, raw_window_handle::HandleError> {
        self._window.window_handle()
    }
}

#[cfg(feature = "renderer-adapter")]
impl raw_window_handle::HasDisplayHandle for SurfaceTarget {
    fn display_handle(
        &self,
    ) -> Result<raw_window_handle::DisplayHandle<'_>, raw_window_handle::HandleError> {
        self._window.display_handle()
    }
}

/// Tells the window system of each frame just before it is presented. Send with the
/// renderer: presenting may happen on another thread.
#[derive(Clone)]
pub struct PresentNotifier {
    window: Arc<Window>,
    /// Since when the compositor owes an answer to a frame; `None` for window systems that
    /// give none.
    unanswered: Option<UnansweredFrame>,
}

type UnansweredFrame = Arc<Mutex<Option<Instant>>>;

impl PresentNotifier {
    /// Call right before presenting. On Wayland the compositor then answers once it wants
    /// another frame ([`PlatformEvent::FrameShown`]), which it does not while the window
    /// cannot be seen.
    pub fn notify(&self) {
        self.window.pre_present_notify();
        if let Some(unanswered) = &self.unanswered {
            // The compositor answers once for all frames since: the first counts, or a window
            // drawing without pause would never be found out as covered.
            lock(unanswered).get_or_insert_with(Instant::now);
            // winit passes the answer on as a redraw, if one was asked for.
            self.window.request_redraw();
        }
    }
}

fn lock(unanswered: &UnansweredFrame) -> std::sync::MutexGuard<'_, Option<Instant>> {
    unanswered.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a redraw request from winit means: whether the compositor `answered` a frame, and
/// whether anything is to be drawn, which is not so if only the answer was `wanted`.
const fn redraw_meaning(answered: bool, wanted: bool) -> (bool, bool) {
    (answered, wanted || !answered)
}

/// Application callbacks execute serially on the event-loop thread. Consumers own
/// retained presentation, redraw scheduling, and successful-output acknowledgement.
pub trait WindowApplication {
    /// Keep the main window hidden until native initialization is ready.
    /// Do not require successful presentation: hidden surfaces may not acquire
    /// drawables. Visibility does not acknowledge output or grant scene authority.
    /// The default preserves immediate visibility for other native consumers.
    fn ready_to_show(&self) -> bool {
        true
    }

    fn event(
        &mut self,
        context: &mut WindowContext<'_>,
        event: PlatformEvent,
    ) -> Result<(), PlatformError>;
}

/// Borrowed access to the current live window. No layout or resource management APIs.
pub struct WindowContext<'a> {
    window: &'a Arc<Window>,
    event_loop: &'a ActiveEventLoop,
    proxy: &'a PlatformProxy,
    accessibility: &'a mut crate::accessibility::AccessibilityAdapter,
    redraw_deadline: &'a Cell<Option<Instant>>,
    wake_deadline: &'a Cell<Option<Instant>>,
    redraw_wanted: &'a Cell<bool>,
    unanswered: &'a UnansweredFrame,
    /// Its size once something asked for it.
    metrics: Cell<Option<WindowMetrics>>,
}

impl WindowContext<'_> {
    /// Publish semantics only for the retained frame that successfully reached output.
    pub fn commit_accessibility(
        &mut self,
        generation: u64,
        scene: &bmux_tui::semantic::SemanticScene,
        geometry: crate::accessibility::AccessibilityGeometry,
    ) -> Result<(), crate::accessibility::AccessibilityError> {
        self.accessibility.commit(generation, scene, geometry)
    }

    /// Publish exact projected semantic geometry from the successfully displayed
    /// snapshot, without reconstructing fractional bounds from root cell covers.
    pub fn commit_projected_accessibility(
        &mut self,
        generation: u64,
        scene: &bmux_tui::semantic::SemanticScene,
        geometry: crate::accessibility::AccessibilityGeometry,
        projected: Option<crate::accessibility::Projection<'_>>,
    ) -> Result<(), crate::accessibility::AccessibilityError> {
        self.accessibility
            .commit_projected(generation, scene, geometry, projected)
    }

    pub fn invalidate_accessibility(&mut self) {
        self.accessibility.invalidate();
    }

    pub fn take_accessibility_actions(
        &mut self,
    ) -> Result<
        Vec<crate::accessibility::AccessibilityAction>,
        crate::accessibility::AccessibilityError,
    > {
        self.accessibility.take_actions()
    }

    /// Current monitor's nominal refresh in millihertz, if the platform reports it.
    /// This is not measured presentation feedback and may differ under variable refresh.
    #[must_use]
    pub fn nominal_refresh_millihertz(&self) -> Option<u32> {
        self.window.current_monitor()?.refresh_rate_millihertz()
    }

    /// Pixels of the monitor the window is on, if the system says.
    #[must_use]
    pub fn monitor_size(&self) -> Option<[u32; 2]> {
        let size = self.window.current_monitor()?.size();
        Some([size.width, size.height])
    }

    /// The window's size and scale. It is read once for each event: on X11 every reading waits
    /// for the server to answer.
    #[must_use]
    pub fn metrics(&self) -> WindowMetrics {
        let read = self.metrics.get().unwrap_or_else(|| metrics(self.window));
        self.metrics.set(Some(read));
        read
    }

    #[must_use]
    pub fn surface_target(&self) -> SurfaceTarget {
        SurfaceTarget {
            _window: Arc::clone(self.window),
        }
    }

    #[must_use]
    pub fn proxy(&self) -> PlatformProxy {
        self.proxy.clone()
    }

    /// What the renderer calls right before it presents each frame.
    #[must_use]
    pub fn present_notifier(&self) -> PresentNotifier {
        #[cfg(target_os = "linux")]
        let answers =
            winit::platform::wayland::ActiveEventLoopExtWayland::is_wayland(self.event_loop);
        #[cfg(not(target_os = "linux"))]
        let answers = false;
        PresentNotifier {
            window: Arc::clone(self.window),
            unanswered: answers.then(|| Arc::clone(self.unanswered)),
        }
    }

    /// Since when the compositor owes an answer to a frame presented: long, when the window
    /// cannot be seen. Always `None` where compositors do not answer.
    #[must_use]
    pub fn unanswered_frame(&self) -> Option<Instant> {
        *lock(self.unanswered)
    }

    /// Schedule at most one future redraw, retaining the earliest outstanding
    /// deadline so animation cannot postpone surface-retry work. This does not
    /// acknowledge output; an immediate redraw does not cancel the deadline.
    pub fn request_redraw_at(&self, deadline: Instant) {
        schedule_redraw(self.redraw_deadline, deadline);
    }

    pub fn request_redraw(&self) {
        self.redraw_wanted.set(true);
        self.window.request_redraw();
    }

    /// Schedule at most one future [`PlatformEvent::Wake`], retaining the earliest
    /// outstanding deadline. For work that must be serviced later but draws nothing by
    /// itself (polling queued output, retries): unlike [`Self::request_redraw_at`], it never
    /// makes the window system ask for a redraw.
    pub fn request_wake_at(&self, deadline: Instant) {
        schedule_redraw(self.wake_deadline, deadline);
    }
    pub fn exit(&self) {
        self.event_loop.exit();
    }
    /// Apply pointer intent only after the corresponding presentation succeeds.
    /// None hides the pointer; Some restores visibility and sets its shape.
    pub fn set_pointer_icon(&self, icon: Option<winit::window::CursorIcon>) {
        self.window.set_cursor_visible(icon.is_some());
        if let Some(icon) = icon {
            self.window.set_cursor(icon);
        }
    }

    pub fn set_title(&self, title: &str) {
        self.window.set_title(title);
    }

    /// Ask for the person's attention while another window has focus; `None` withdraws a
    /// request not yet answered. The window system clears it once the window is focused.
    pub fn request_attention(&self, attention: Option<Attention>) {
        self.window
            .request_user_attention(attention.map(|attention| match attention {
                Attention::Informational => winit::window::UserAttentionType::Informational,
                Attention::Critical => winit::window::UserAttentionType::Critical,
            }));
    }

    /// Whether the window has keyboard focus.
    #[must_use]
    pub fn has_focus(&self) -> bool {
        self.window.has_focus()
    }

    /// Switch between fullscreen (borderless, on the window's monitor) and windowed.
    pub fn toggle_fullscreen(&self) {
        let fullscreen = self.window.fullscreen().is_none();
        self.window.set_fullscreen(
            fullscreen
                .then(|| winit::window::Fullscreen::Borderless(self.window.current_monitor())),
        );
        self.metrics.set(None);
    }

    /// Switch between maximized and its previous size.
    pub fn toggle_maximized(&self) {
        self.window.set_maximized(!self.window.is_maximized());
        self.metrics.set(None);
    }

    /// Whether the window is fullscreen or maximized: its size then is the screen's, not one
    /// to remember for the next window.
    #[must_use]
    pub fn fills_screen(&self) -> bool {
        self.window.fullscreen().is_some() || self.window.is_maximized()
    }

    /// The window's inner size in logical pixels.
    #[must_use]
    pub fn logical_size(&self) -> LogicalSize {
        let size = self
            .window
            .inner_size()
            .to_logical::<f64>(self.window.scale_factor());
        LogicalSize {
            width: size.width,
            height: size.height,
        }
    }
    pub fn set_ime_enabled(&self, enabled: bool) {
        self.window.set_ime_allowed(enabled);
    }
    pub fn set_ime_cursor_area(&self, rect: PhysicalRect) {
        self.window.set_ime_cursor_area(
            winit::dpi::PhysicalPosition::new(rect.x, rect.y),
            winit::dpi::PhysicalSize::new(rect.width, rect.height),
        );
    }
}

fn metrics(window: &Window) -> WindowMetrics {
    let size = window.inner_size();
    WindowMetrics {
        physical_size: PhysicalSize {
            width: size.width,
            height: size.height,
        },
        scale_factor: window.scale_factor(),
    }
}

struct Host<A> {
    options: WindowOptions,
    application: A,
    // The accessibility adapter must be destroyed before its native window.
    accessibility: Option<crate::accessibility::AccessibilityAdapter>,
    window: Option<Arc<Window>>,
    proxy: PlatformProxy,
    active: bool,
    shown: bool,
    input: crate::input::InputAdapter,
    redraw_deadline: Cell<Option<Instant>>,
    wake_deadline: Cell<Option<Instant>>,
    /// Whether the application asked for the redraw winit is to deliver.
    redraw_wanted: Cell<bool>,
    unanswered: UnansweredFrame,
    error: Option<PlatformError>,
}

impl<A: WindowApplication> Host<A> {
    fn dispatch(&mut self, event_loop: &ActiveEventLoop, event: PlatformEvent) {
        if self.error.is_some() || event_loop.exiting() {
            return;
        }
        let Some(window) = self.window.as_ref() else {
            return;
        };
        let Some(accessibility) = self.accessibility.as_mut() else {
            return;
        };
        let mut context = WindowContext {
            window,
            event_loop,
            proxy: &self.proxy,
            accessibility,
            redraw_deadline: &self.redraw_deadline,
            wake_deadline: &self.wake_deadline,
            redraw_wanted: &self.redraw_wanted,
            unanswered: &self.unanswered,
            metrics: Cell::new(None),
        };
        if let Err(err) = self.application.event(&mut context, event) {
            self.error = Some(err);
            event_loop.exit();
        } else if self.active
            && !self.shown
            && !event_loop.exiting()
            && self.application.ready_to_show()
        {
            window.set_visible(true);
            self.shown = true;
        }
    }
}

impl<A: WindowApplication> ApplicationHandler<()> for Host<A> {
    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        crate::stats::count_iteration();
        if !self.active || self.error.is_some() {
            event_loop.set_control_flow(ControlFlow::Wait);
            return;
        }
        let now = Instant::now();
        if self
            .wake_deadline
            .get()
            .is_some_and(|deadline| deadline <= now)
        {
            self.wake_deadline.set(None);
            crate::stats::count_wake();
            // May schedule further deadlines, read below.
            self.dispatch(event_loop, PlatformEvent::Wake);
        }
        if let Some(deadline) = self.redraw_deadline.get()
            && deadline <= now
        {
            self.redraw_deadline.set(None);
            self.redraw_wanted.set(true);
            if let Some(window) = &self.window {
                window.request_redraw();
            }
        }
        let next = [self.redraw_deadline.get(), self.wake_deadline.get()]
            .into_iter()
            .flatten()
            .min();
        event_loop.set_control_flow(next.map_or(ControlFlow::Wait, ControlFlow::WaitUntil));
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.active {
            return;
        }
        if self.window.is_none() {
            #[cfg(target_os = "macos")]
            if let Err(error) = crate::low_memory::keep_running() {
                eprintln!("bterm: macOS may suspend this window when memory runs out: {error}");
            }
            match event_loop.create_window(self.options.attributes()) {
                Ok(window) => self.window = Some(Arc::new(window)),
                Err(err) => {
                    self.error = Some(PlatformError::Window(err.to_string()));
                    event_loop.exit();
                    return;
                }
            }
        }
        if self.accessibility.is_none()
            && let Some(window) = self.window.as_ref()
        {
            let proxy = self.proxy.clone();
            self.accessibility = Some(crate::accessibility::AccessibilityAdapter::new(
                event_loop,
                window,
                Arc::new(move || {
                    let _ = proxy.wake();
                }),
            ));
        }
        self.active = true;
        self.dispatch(event_loop, PlatformEvent::Resumed);
        if self.error.is_none()
            && let Some(window) = &self.window
        {
            let size = metrics(window);
            self.dispatch(event_loop, PlatformEvent::Resized(size));
        }
    }

    fn suspended(&mut self, event_loop: &ActiveEventLoop) {
        if self.active {
            self.active = false;
            self.redraw_deadline.set(None);
            self.wake_deadline.set(None);
            self.input = crate::input::InputAdapter::default();
            if let Some(adapter) = self.accessibility.as_mut() {
                adapter.invalidate();
            }
            self.dispatch(event_loop, PlatformEvent::Suspended);
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, (): ()) {
        crate::stats::count_wake();
        self.proxy.pending.clear();
        if self.active {
            self.dispatch(event_loop, PlatformEvent::Wake);
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        let Some(window) = &self.window else {
            return;
        };
        if window.id() != window_id || !self.active || self.error.is_some() {
            return;
        }
        crate::stats::count_window_event(matches!(event, WindowEvent::RedrawRequested));
        // A key press's latency trace starts at its arrival, before translation. Releases
        // and repeats are not traced: a press is what a person waits to see answered.
        let key_trace = matches!(
            &event,
            WindowEvent::KeyboardInput { event, .. }
                if event.state == winit::event::ElementState::Pressed && !event.repeat
        )
        .then(|| bmux_perf_telemetry::trace::begin_key(|_| {}))
        .flatten();
        if let Some(adapter) = self.accessibility.as_mut() {
            adapter.process_event(window, &event);
            if matches!(
                event,
                WindowEvent::Resized(_)
                    | WindowEvent::ScaleFactorChanged { .. }
                    | WindowEvent::Focused(false)
                    | WindowEvent::CloseRequested
            ) {
                adapter.invalidate();
            }
        }
        if let WindowEvent::KeyboardInput {
            event,
            is_synthetic,
            ..
        } = &event
            && let Some((shortcut, invoke)) = self.input.clipboard_action(
                event.physical_key,
                &event.logical_key,
                event.state,
                event.repeat,
                *is_synthetic,
            )
        {
            if invoke {
                self.dispatch(
                    event_loop,
                    match shortcut {
                        crate::input::ClipboardShortcut::Paste => PlatformEvent::PasteRequested,
                        crate::input::ClipboardShortcut::Copy => PlatformEvent::CopyRequested,
                    },
                );
            }
            // Consume the OS action including repeats/releases: it must not
            // also reach the terminal as a second keyboard input.
            return;
        }
        if let Some(input) = self.input.window_event(&event) {
            crate::stats::set_key_trace(key_trace);
            self.dispatch(event_loop, PlatformEvent::Input(input));
            if self.error.is_some() {
                return;
            }
        }
        let Some(window) = &self.window else {
            return;
        };
        let event = match event {
            WindowEvent::CloseRequested => PlatformEvent::CloseRequested,
            WindowEvent::Focused(focused) => PlatformEvent::Focused(focused),
            WindowEvent::Occluded(occluded) => PlatformEvent::Occluded(occluded),
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                PlatformEvent::Resized(metrics(window))
            }
            WindowEvent::RedrawRequested => {
                if metrics(window).physical_size.is_empty() {
                    return;
                }
                let answered = lock(&self.unanswered).take().is_some();
                let (shown, redraw) = redraw_meaning(answered, self.redraw_wanted.take());
                if shown {
                    self.dispatch(event_loop, PlatformEvent::FrameShown);
                }
                if !redraw {
                    return;
                }
                PlatformEvent::RedrawRequested
            }
            _ => return,
        };
        self.dispatch(event_loop, event);
    }
}

/// Whether windows open on this operating system. Windows builds, so its branches stay
/// compiled and checked, but it has not been made to work.
const SUPPORTED: bool = cfg!(any(target_os = "linux", target_os = "macos"));

/// A verified native display connection, prepared before runtime side effects.
pub struct NativeEventLoop(EventLoop<()>);

impl NativeEventLoop {
    /// Connect to the window system.
    ///
    /// # Errors
    /// The operating system is not supported yet (checked before anything else is done), or
    /// it has no window system to connect to.
    pub fn prepare() -> Result<Self, PlatformError> {
        if !SUPPORTED {
            return Err(PlatformError::Unsupported);
        }
        EventLoop::<()>::with_user_event()
            .build()
            .map(Self)
            .map_err(|err| PlatformError::EventLoop(err.to_string()))
    }

    pub fn run(
        self,
        options: WindowOptions,
        application: impl WindowApplication,
    ) -> Result<(), PlatformError> {
        run_prepared(self.0, options, application)
    }
}

/// Run one native window on the calling (main) thread. Window close is delivered
/// to the consumer; it must call `context.exit()` after its shutdown bookkeeping.
///
/// # Errors
/// See [`NativeEventLoop::prepare`]; also when the window cannot be created, and with what
/// the application failed with.
pub fn run(
    options: WindowOptions,
    application: impl WindowApplication,
) -> Result<(), PlatformError> {
    NativeEventLoop::prepare()?.run(options, application)
}

fn run_prepared(
    event_loop: EventLoop<()>,
    options: WindowOptions,
    application: impl WindowApplication,
) -> Result<(), PlatformError> {
    if !valid_initial_size(options.initial_size) {
        return Err(PlatformError::InvalidSize);
    }
    event_loop.set_control_flow(ControlFlow::Wait);
    let proxy = PlatformProxy {
        proxy: event_loop.create_proxy(),
        pending: Arc::new(WakeGate::default()),
    };
    let mut host = Host {
        options,
        application,
        window: None,
        proxy,
        active: false,
        shown: false,
        input: crate::input::InputAdapter::default(),
        redraw_deadline: Cell::new(None),
        wake_deadline: Cell::new(None),
        redraw_wanted: Cell::new(false),
        unanswered: UnansweredFrame::default(),
        accessibility: None,
        error: None,
    };
    event_loop
        .run_app(&mut host)
        .map_err(|err| PlatformError::EventLoop(err.to_string()))?;
    host.error.map_or(Ok(()), Err)
}

fn schedule_redraw(deadline: &Cell<Option<Instant>>, requested: Instant) {
    deadline.set(Some(
        deadline
            .get()
            .map_or(requested, |existing| existing.min(requested)),
    ));
}

fn valid_initial_size(size: LogicalSize) -> bool {
    size.width.is_finite() && size.height.is_finite() && size.width > 0.0 && size.height > 0.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scheduled_redraw_retains_earliest_deadline() {
        let deadline = Cell::new(None);
        let now = Instant::now();
        schedule_redraw(&deadline, now);
        schedule_redraw(&deadline, now + std::time::Duration::from_millis(120));
        assert_eq!(deadline.get(), Some(now));
        let earlier = now - std::time::Duration::from_millis(1);
        schedule_redraw(&deadline, earlier);
        assert_eq!(deadline.get(), Some(earlier));
        deadline.set(None);
        assert_eq!(deadline.get(), None);
    }

    #[test]
    fn native_decorations_are_enabled_by_default() {
        let options = WindowOptions::default();
        assert!(options.decorations);
        assert!(options.attributes().decorations);
    }

    #[test]
    fn decoration_choice_reaches_native_creation_without_changing_interaction_options() {
        let native_defaults = Window::default_attributes();
        for decorations in [false, true] {
            let options = WindowOptions {
                title: "Decoration test".into(),
                initial_size: LogicalSize {
                    width: 800.0,
                    height: 600.0,
                },
                decorations,
                ..WindowOptions::default()
            };
            let attributes = options.attributes();
            assert_eq!(attributes.decorations, decorations);
            assert_eq!(attributes.title, options.title);
            assert_eq!(
                attributes.inner_size,
                Some(winit::dpi::Size::Logical(winit::dpi::LogicalSize::new(
                    800.0, 600.0,
                )))
            );
            assert_eq!(attributes.resizable, native_defaults.resizable);
            assert_eq!(attributes.active, native_defaults.active);
            assert_eq!(attributes.enabled_buttons, native_defaults.enabled_buttons);
            assert!(!attributes.maximized);
            assert!(attributes.fullscreen.is_none());
            // Keep the AccessKit-before-show lifecycle for both choices.
            assert!(!attributes.visible);
        }
    }

    #[test]
    fn application_visibility_default_remains_opt_out() {
        struct ImmediateApplication;
        impl WindowApplication for ImmediateApplication {
            fn event(
                &mut self,
                _context: &mut WindowContext<'_>,
                _event: PlatformEvent,
            ) -> Result<(), PlatformError> {
                Ok(())
            }
        }
        assert!(ImmediateApplication.ready_to_show());
    }

    #[test]
    fn a_compositors_answer_draws_nothing_unless_a_redraw_was_wanted_too() {
        assert_eq!(redraw_meaning(true, false), (true, false));
        assert_eq!(redraw_meaning(true, true), (true, true));
        // An exposure nobody here asked for is a redraw.
        assert_eq!(redraw_meaning(false, false), (false, true));
        assert_eq!(redraw_meaning(false, true), (false, true));
    }

    #[test]
    fn wake_storm_retains_only_one_pending_notification() {
        let gate = WakeGate::default();
        assert!(gate.try_queue());
        for _ in 0..1000 {
            assert!(!gate.try_queue());
        }
        gate.clear();
        assert!(gate.try_queue());
        assert!(!gate.try_queue());
    }

    #[test]
    fn native_paste_actions_are_consumed_once() {
        use winit::event::ElementState::{Pressed, Released};
        use winit::keyboard::{Key, KeyCode, NamedKey, PhysicalKey};
        let mut input = crate::input::InputAdapter::default();
        let key = PhysicalKey::Code(KeyCode::Paste);
        assert_eq!(
            input.paste_action(key, &Key::Named(NamedKey::Paste), Pressed, false, false),
            Some(true)
        );
        assert_eq!(
            input.paste_action(key, &Key::Named(NamedKey::Paste), Pressed, true, false),
            Some(false)
        );
        assert_eq!(
            input.paste_action(key, &Key::Named(NamedKey::Paste), Released, false, false),
            Some(false)
        );
        assert_eq!(
            input.paste_action(key, &Key::Named(NamedKey::Paste), Pressed, false, true),
            Some(false)
        );
        assert_eq!(
            input.paste_action(
                PhysicalKey::Code(KeyCode::KeyV),
                &Key::Character("v".into()),
                Pressed,
                false,
                false
            ),
            None
        );
    }

    #[test]
    fn invalid_sizes_are_rejected_before_event_loop_creation() {
        for size in [
            LogicalSize {
                width: 0.0,
                height: 10.0,
            },
            LogicalSize {
                width: f64::NAN,
                height: 1.0,
            },
            LogicalSize {
                width: 1.0,
                height: f64::INFINITY,
            },
        ] {
            assert!(!valid_initial_size(size));
        }
        assert!(valid_initial_size(WindowOptions::default().initial_size));
    }
}
