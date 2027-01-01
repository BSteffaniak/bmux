//! The Appearance panel in an attached client: themes and borders, tried in the window itself.
//!
//! The panel ([`screen`], drawn by [`view`]) never waits. What it asks for is carried out here,
//! in one task per attachment, through the route of the command that opened it. The task sleeps
//! until something is asked; only while a look is being tried does it renew the server's lease
//! on that preview. Whatever ends the preview without keeping it puts back what was there: Esc,
//! the plugin's end ([`PendingRestores`]), or the lease running out when the client is lost.
//!
//! A client that loses its connection comes back as another window to the server, which gives it
//! the look of all windows. If this one had kept a look of its own, the task keeps it again.

mod effects;
mod mini;
mod screen;
pub mod server;
#[cfg(test)]
mod tests;
mod view;

use std::pin::Pin;
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use bmux_attach_input_protocol::kept::{KeptPresentation, follow_state};
use bmux_marketplace_plugin_api::marketplace_installed_v1::{Installed, STATE_KIND as INSTALLED};
use bmux_plugin::EventBus;
use bmux_plugin::action_dispatch::ActionDispatchPort;
use bmux_plugin::layout::{PluginLayoutId, PluginLayoutRequest};
use bmux_plugin::prompt::PromptPort;
use bmux_plugin::surface::PluginSurfaceTarget;
use bmux_plugin_sdk::PluginHostServices;
use bmux_plugin_sdk::rt::time::sleep;
use bmux_plugin_ui::{Mount, MountedUi, UiHandle};
use bmux_plugin_ui_kit::Palette;
use bmux_shaders_plugin_api::shaders_chosen_v1::Chosen;
use bmux_shaders_plugin_api::shaders_late_types::{Late, SlowAnswer};
use bmux_shaders_plugin_api::shaders_samples_v1;
use bmux_shaders_plugin_api::shaders_types::Report;
use bmux_shaders_plugin_api::shaders_watch_v1::{self as shaders, Look as Effect};
use bmux_shaders_plugin_api::{shaders_late_state_v1 as late_state, shaders_late_v1 as late};
use switchy_async::sync::{Notify, mpsc};
use switchy_log::{debug, warn};
use switchy_thread::sync::Mutex;
use switchy_uuid::Uuid;

use crate::control_contract::appearance_v1::client as themes;
use crate::control_contract::appearance_v2::Gallery;
use crate::control_contract::appearance_v3;
use crate::control_contract::theme_control_v1::client as control;
use crate::{
    CONFIGURED_SELECTION, PendingRestores, PickerControl, PickerInputs, PickerPreviewGuard,
    PickerTransport,
};
use mini::Pictures;
pub use screen::Look;
pub use screen::Section;
use screen::{Ask, Screen};
use server::text;
pub use server::{Server, text_in_shell};

/// The window follows this long after the last change, so that passing by a look costs nothing.
const SETTLE: Duration = Duration::from_millis(70);
/// While changes keep coming, as from a slider being dragged, it follows this often.
const AT_LEAST: Duration = Duration::from_millis(250);
/// A slider of an effect is followed about as often as windows draw.
const SMOOTH: Duration = Duration::from_millis(16);
/// Well within the 30 seconds that the server waits for the next.
const RENEW: Duration = Duration::from_secs(5);
/// Colors announced later than this after a look was shown are not that look's.
const ANNOUNCED: Duration = Duration::from_millis(500);
/// A question about the window's effects that got no answer is asked again after this, so often.
const AGAIN: Duration = Duration::from_secs(1);
const MISSED: u8 = 3;
/// A fade between two themes: its steps, and how long each is shown.
const FADE_STEPS: u8 = 6;
const FADE_STEP: Duration = Duration::from_millis(27);

/// What the panel gets from the command that opens it.
pub struct Opened {
    pub transport: PickerTransport,
    pub inputs: Arc<PickerInputs>,
    pub prompt: PromptPort,
    pub actions: ActionDispatchPort,
}

#[allow(clippy::large_enum_variant)] // One at a time, handled as it comes and never stored.
enum Event {
    Open(Opened),
    /// The window's colors were announced: also the first thing a new connection does.
    Themed,
    /// Something was installed or removed, themes maybe.
    Installed,
    Ask(Ask),
    /// The window said what it draws, or that it draws no shaders.
    Drawn(Result<Drawn, String>),
    /// It said which shaders it has.
    Effects(Result<Vec<Effect>, String>),
}

/// What a window draws, and what it says about effects that run late; an older one says nothing
/// about them.
type Drawn = (Option<Report>, Option<Late>);

/// An answer that is waited for beside everything else. Never locked: the mutex only lets others
/// look at who waits for it.
type Answer<T> = Option<Mutex<Pin<Box<dyn Future<Output = Result<T, String>> + Send>>>>;

/// The answer waited for; never, when there is none.
async fn answered<T>(answer: &mut Answer<T>) -> Result<T, String> {
    match answer {
        Some(coming) => {
            let coming = coming.get_mut().unwrap_or_else(PoisonError::into_inner);
            let came = coming.as_mut().await;
            *answer = None;
            came
        }
        None => std::future::pending().await,
    }
}

/// The panel of one attachment, taken down when dropped.
pub struct Shown {
    screen: MountedUi<Screen>,
    opened: mpsc::UnboundedSender<Opened>,
    themed: Arc<Notify>,
    installed: Arc<Notify>,
}

impl Shown {
    /// Mount the panel, closed. A window that draws shaders hears on `events` which look goes
    /// over which card; any other has nobody there to hear it. The returned task does what it is asked.
    pub fn mount(
        presentation: &KeptPresentation,
        pending: PendingRestores,
        events: Option<Arc<EventBus>>,
    ) -> (Self, impl Future<Output = ()> + Send + 'static) {
        let (asks, asked) = mpsc::unbounded_channel();
        let (opened, openings) = mpsc::unbounded_channel();
        let id = presentation.plugin_id();
        let layout = PluginLayoutId::new(id, "panel");
        let target = PluginSurfaceTarget::Layout(layout.clone());
        let mut panel = Screen::new(asks);
        panel.pictures = Pictures::telling(move |samples| {
            if let Some(events) = &events {
                let _ = events.publish_state(&shaders_samples_v1::STATE_KIND, samples);
            }
        });
        let screen = MountedUi::mount(
            &presentation.scope(),
            panel,
            Mount::new(id, "appearance", target)
                .input(bmux_attach_input_protocol::endpoint("bmux.theme.panel")),
            Some(PluginLayoutRequest::overlay(layout, 0)),
        );
        let themed = Arc::new(Notify::new());
        let installed = Arc::new(Notify::new());
        let work = Work {
            screen: screen.handle(),
            opened: None,
            window: None,
            server: Server::default(),
            themed: Arc::clone(&themed),
            installed: Arc::clone(&installed),
            shown: switchy_time::Instant::now(),
            leased: switchy_time::Instant::now(),
            preview: None,
            last: None,
            drawn: None,
            missed: 0,
            effects: None,
            answers: Vec::new(),
            pending,
        };
        (
            Self {
                screen,
                opened,
                themed,
                installed,
            },
            work.run(openings, asked),
        )
    }

    /// Open the panel; when it is open already, bring it back into sight.
    pub fn open(&self, opened: Opened, section: Option<Section>) {
        let mut first = false;
        self.screen.update(|screen| {
            first = !screen.open;
            if first {
                screen.show();
            } else {
                screen.hidden = false;
            }
            if let Some(section) = section {
                screen.turn(section);
            }
        });
        if first {
            // Fails only once the task ended with its attachment.
            let _ = self.opened.send(opened);
        }
    }

    /// Show the themes of what is installed from now on, until the activation `host` belongs to
    /// ends.
    pub fn follow_installs(
        &self,
        host: &PluginHostServices,
    ) -> Result<impl Future<Output = ()> + Send + 'static + use<>, String> {
        let mut changes = follow_state(host, INSTALLED.as_str(), None::<Installed>)?;
        let installed = Arc::clone(&self.installed);
        Ok(async move {
            while changes.changed().await.is_ok() {
                installed.notify_one();
            }
        })
    }

    /// Take the window's colors, fading from one theme to the next while the panel is open,
    /// until the activation `host` belongs to ends.
    pub fn follow_theme(
        &self,
        host: &PluginHostServices,
    ) -> Result<impl Future<Output = ()> + Send + 'static + use<>, String> {
        let mut theme = follow_state(
            host,
            bmux_appearance::RUNTIME_APPEARANCE_STATE_KIND.as_str(),
            bmux_appearance::RuntimeAppearance::default(),
        )?;
        let screen = self.screen.handle();
        let themed = Arc::clone(&self.themed);
        let far = over_ssh(|name| switchy_env::var_os(name).is_some());
        Ok(async move {
            loop {
                let look = Palette::from_appearance(&theme.borrow_and_update());
                if !fade(&screen, look, far, &mut theme).await && theme.changed().await.is_err() {
                    return;
                }
                themed.notify_one();
            }
        })
    }
}

/// The section that a command's arguments name.
pub fn section_named(arguments: &[String]) -> Option<Section> {
    Section::ALL.into_iter().find(|section| {
        let name = section.key();
        arguments.iter().any(|argument| argument == name)
    })
}

/// Whether the terminal is at the other end of an ssh connection. Such a one takes everything at
/// once and shows it when it gets there: a fade over a slow link would only delay its end, and
/// nothing here could tell. A terminal that is slow itself is written to only when it is ready.
fn over_ssh(set: impl Fn(&str) -> bool) -> bool {
    ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
        .into_iter()
        .any(set)
}

/// Bring the panel to `look`, at once when the terminal is `far`. Returns whether another theme came meanwhile.
async fn fade(
    screen: &UiHandle<Screen>,
    look: Palette,
    far: bool,
    theme: &mut switchy_async::sync::watch::Receiver<Arc<bmux_appearance::RuntimeAppearance>>,
) -> bool {
    let Some((from, moves)) = screen.read(|screen| {
        let still = screen
            .gallery
            .as_ref()
            .is_none_or(|gallery| gallery.reduced_motion);
        (screen.look, screen.open && !screen.hidden && !still && !far)
    }) else {
        return false;
    };
    if from == look {
        return false;
    }
    let steps = if moves { FADE_STEPS } else { 1 };
    for step in 1..=steps {
        let left = 1.0 - f64::from(step) / f64::from(steps);
        // Fast at first, then slower.
        let part = left.mul_add(-left, 1.0);
        screen.update_if(|screen| {
            screen.look = from.toward(&look, part);
            screen.open
        });
        if step < steps {
            switchy_async::select! {
                () = sleep(FADE_STEP) => {}
                changed = theme.changed() => if changed.is_ok() { return true; },
            }
        }
    }
    false
}

/// A preview on the server: its number, and what restores it if this ends.
struct Preview {
    token: u64,
    guard: PickerPreviewGuard,
}

/// The window as the server knew it last.
struct Known {
    id: String,
    /// The look it kept for itself.
    own: Option<Look>,
    /// The way to the server, also while the panel is closed.
    transport: PickerTransport,
}

struct Work {
    screen: UiHandle<Screen>,
    opened: Option<Opened>,
    /// While the panel is open, and as long as the window has a look of its own.
    window: Option<Known>,
    /// What the server of that window can do.
    server: Server,
    themed: Arc<Notify>,
    installed: Arc<Notify>,
    /// When the window was last given a look: it is announced right after.
    shown: switchy_time::Instant,
    /// When the server last heard of the preview.
    leased: switchy_time::Instant,
    preview: Option<Preview>,
    /// The look the window was given last.
    last: Option<Look>,
    /// What the window draws, as soon as that changes, while its effects are on show.
    drawn: Answer<Drawn>,
    /// How often in a row there was no answer to that.
    missed: u8,
    effects: Answer<Vec<Effect>>,
    /// What to tell the window about effects that run late, once the look is kept.
    answers: Vec<(String, SlowAnswer)>,
    pending: PendingRestores,
}

impl Work {
    async fn run(
        mut self,
        mut openings: mpsc::UnboundedReceiver<Opened>,
        mut asked: mpsc::UnboundedReceiver<Ask>,
    ) {
        // The look the window does not show yet, and until when it may wait.
        let mut waiting: Option<Look> = None;
        let mut settled = switchy_time::Instant::now();
        let mut latest = settled;
        loop {
            let now = switchy_time::Instant::now();
            let left = settled.min(latest).saturating_duration_since(now);
            let event = switchy_async::select! {
                biased;
                opened = openings.recv() => match opened {
                    Some(opened) => Some(Event::Open(opened)),
                    None => return,
                },
                ask = asked.recv() => match ask {
                    Some(ask) => Some(Event::Ask(ask)),
                    None => return,
                },
                () = self.themed.notified(), if self.window.is_some() => Some(Event::Themed),
                () = self.installed.notified(), if self.opened.is_some() => Some(Event::Installed),
                () = sleep(left), if waiting.is_some() => None,
                drawn = answered(&mut self.drawn) => Some(Event::Drawn(drawn)),
                effects = answered(&mut self.effects) => Some(Event::Effects(effects)),
                () = sleep(RENEW.saturating_sub(self.leased.elapsed())), if self.preview.is_some() && waiting.is_none() => {
                    self.renew().await;
                    continue;
                }
            };
            match event {
                Some(Event::Open(opened)) => {
                    waiting = None;
                    self.open(opened).await;
                }
                Some(Event::Themed) => {
                    if self.preview.is_none() {
                        self.look_after_window().await;
                    } else if self.shown.elapsed() > ANNOUNCED {
                        self.renew().await;
                    }
                }
                Some(Event::Installed) => self.read().await,
                Some(Event::Ask(Ask::Show(look))) => {
                    let now = switchy_time::Instant::now();
                    // Only effects are drawn anew at once: the theme stays.
                    let quick = self.last.as_ref().is_some_and(|last| {
                        let same = Look {
                            effects: look.effects.clone(),
                            ..last.clone()
                        };
                        same == look && last.effects != look.effects
                    });
                    if waiting.is_none() {
                        latest = now + if quick { SMOOTH } else { AT_LEAST };
                    }
                    settled = now + SETTLE;
                    waiting = Some(look);
                }
                Some(Event::Ask(Ask::Effects)) => self.watch(None, Duration::ZERO),
                Some(Event::Drawn(drawn)) => self.drew(drawn),
                Some(Event::Effects(Ok(effects))) => self.screen.update(|screen| {
                    screen.effects.take_looks(effects);
                }),
                Some(Event::Effects(Err(error))) => self.fail(error),
                // It brings its own look, or ends the preview.
                Some(Event::Ask(ask @ (Ask::Keep(_) | Ask::Save { .. } | Ask::Restore))) => {
                    waiting = None;
                    self.carry_out(ask).await;
                }
                Some(Event::Ask(ask)) => {
                    if let Some(look) = waiting.take() {
                        self.show(&look).await;
                    }
                    self.carry_out(ask).await;
                }
                None => {
                    if let Some(look) = waiting.take() {
                        self.show(&look).await;
                    }
                }
            }
        }
    }

    fn control(&self) -> Result<PickerControl, String> {
        let opened = self.opened.as_ref().map(|opened| &opened.transport);
        opened
            .or_else(|| self.window.as_ref().map(|window| &window.transport))
            .map(|transport| PickerControl {
                transport: transport.clone(),
            })
            .ok_or_else(|| "the panel is closed".to_owned())
    }

    /// Have the window say what it draws once that is not `seen`; the first time, also which
    /// shaders it has.
    fn watch(&mut self, seen: Option<u64>, after: Duration) {
        let Ok(control) = self.control() else {
            return;
        };
        let mut own = PickerControl {
            transport: control.transport.clone(),
        };
        self.drawn = Some(Mutex::new(Box::pin(async move {
            if !after.is_zero() {
                sleep(after).await;
            }
            drawn_since(&mut own, seen).await
        })));
        if seen.is_none() {
            let mut own = control;
            self.effects = Some(Mutex::new(Box::pin(async move {
                shaders::client::looks(&mut own).await.map_err(text)
            })));
        }
    }

    /// Whether the panel shows the window's effects.
    fn shows_effects(&self) -> bool {
        self.screen
            .read(|screen| screen.open && screen.section == Section::Effects)
            .unwrap_or(false)
    }

    fn drew(&mut self, drawn: Result<Drawn, String>) {
        // An answer that is lost or late says nothing about the window: it is asked again, until
        // that has failed a few times.
        let known = self.screen.read(|screen| {
            let report = screen.effects.report();
            report.map(|report| report.revision)
        });
        if let (Err(error), Some(Some(seen))) = (&drawn, known)
            && self.missed < MISSED
        {
            warn!(%error, "the window did not say what it draws");
            self.missed += 1;
            if self.shows_effects() {
                self.watch(Some(seen), AGAIN);
            }
            return;
        }
        self.missed = 0;
        // Without the shaders plugin no window draws any.
        let (drawn, late) = drawn
            .inspect_err(|error| warn!(%error, "the window's shaders are not known"))
            .unwrap_or_default();
        let seen = drawn.as_ref().map(|report| report.revision);
        self.screen.update_if(|screen| {
            let answered = screen.effects.take_late(late);
            (screen.effects.take_report(drawn) || answered) && screen.open
        });
        // Nothing is asked while nobody looks, nor of a window that draws none.
        if seen.is_some() && self.shows_effects() {
            self.watch(seen, Duration::ZERO);
        }
    }

    /// Take note of what the window has kept. If its connection was lost since, put back what
    /// that window had; returns whether it was.
    async fn look_after_window(&mut self) -> bool {
        let Ok(mut control) = self.control() else {
            return false;
        };
        // Without an answer there is no connection; the next one announces the colors again.
        let Ok((now, server)) = server::window(&mut control).await else {
            return false;
        };
        self.server = server;
        let restart = if server.is_whole() {
            server::RESTART
        } else {
            server::restart(&mut control).await
        };
        self.screen.update_if(|screen| {
            let before = (screen.server, screen.restart);
            (screen.server, screen.restart) = (server, restart);
            before != (server, restart)
        });
        let before = self.window.replace(Known {
            own: now.window_only.then(|| {
                let look = now.look;
                Look::kept(&look.selection, look.changes, look.effects, true)
            }),
            id: now.id,
            transport: control.transport,
        });
        let lost = before
            .as_ref()
            .zip(self.window.as_ref())
            .is_some_and(|(before, now)| before.id != now.id);
        if lost {
            // The preview went with the connection, and its number may be used again.
            if let Some(mut preview) = self.preview.take() {
                preview.guard.token = None;
            }
            if let Some(own) = before.and_then(|before| before.own)
                && let Err(error) = self.keep(&own).await
            {
                self.fail(error);
            }
            if self.opened.is_some() {
                match self.gallery().await {
                    Ok((gallery, effects)) => self.screen.update(|screen| {
                        screen.take(gallery, effects, true);
                        // To be seen, if only the window is looked at.
                        screen.hidden = false;
                        screen.tell("Connected again, with the look from before", false);
                    }),
                    Err(error) => self.fail(error),
                }
                if self.shows_effects() {
                    self.watch(None, Duration::ZERO);
                }
            }
        }
        self.forget_window();
        lost
    }

    /// Nothing is left to look after once the panel is closed, unless the window has a look of
    /// its own.
    fn forget_window(&mut self) {
        if self.opened.is_none() {
            self.window.take_if(|window| window.own.is_none());
        }
    }

    /// A preview could not go on: because the connection was lost, or for `error`.
    async fn ended(&mut self, error: String) {
        if !self.look_after_window().await {
            // The server gives up a preview that fails; if not, the guard cancels it.
            self.preview = None;
            self.fail(error);
        }
    }

    fn fail(&self, error: String) {
        warn!(%error, "appearance panel");
        self.screen.update(|screen| screen.failed(error));
    }

    async fn open(&mut self, opened: Opened) {
        // One left by a panel that ended without a word.
        self.restore().await;
        self.opened = Some(opened);
        self.window = None;
        self.look_after_window().await;
        match self.gallery().await {
            Ok((gallery, effects)) => {
                self.screen
                    .update(|screen| screen.take(gallery, effects, true));
            }
            Err(error) => self.fail(error),
        }
        if self.shows_effects() {
            self.watch(None, Duration::ZERO);
        }
    }

    /// The gallery, and the shaders the window has kept.
    async fn gallery(&self) -> Result<(Gallery, Option<Chosen>), String> {
        let inputs = &self.opened.as_ref().ok_or("the panel is closed")?.inputs;
        let mut control = self.control()?;
        let gallery = server::gallery(&mut control, self.server, inputs).await?;
        let (window, _) = server::window(&mut control).await?;
        Ok((gallery, window.look.effects))
    }

    /// Read the gallery again, leaving the look on show.
    async fn read(&self) {
        match self.gallery().await {
            Ok((gallery, effects)) => {
                self.screen
                    .update(|screen| screen.take(gallery, effects, false));
            }
            Err(error) => self.fail(error),
        }
    }

    /// The preview in progress, or a new one.
    async fn token(&mut self) -> Result<u64, String> {
        if let Some(preview) = &self.preview {
            return Ok(preview.token);
        }
        let mut control = self.control()?;
        // Another window may choose a look between the two calls; then there is a new revision.
        let mut attempts = 0;
        let token = loop {
            attempts += 1;
            let now = control::current(&mut control).await.map_err(text)?;
            match control::begin_preview(&mut control, now.revision)
                .await
                .map_err(text)?
            {
                Ok(token) => break token,
                Err(_) if attempts < 3 => {}
                Err(error) => return Err(error),
            }
        };
        self.preview = Some(Preview {
            token,
            guard: PickerPreviewGuard {
                transport: control.transport,
                token: Some(token),
                pending: self.pending.clone(),
            },
        });
        Ok(token)
    }

    async fn show(&mut self, look: &Look) {
        let shown = async {
            let token = self.token().await?;
            server::show(&mut self.control()?, self.server, token, look).await
        };
        let shown = shown.await;
        self.shown = switchy_time::Instant::now();
        self.leased = self.shown;
        self.last = Some(look.clone());
        if let Err(error) = shown {
            self.ended(error).await;
        }
    }

    async fn renew(&mut self) {
        let Some(preview) = &self.preview else {
            return;
        };
        self.leased = switchy_time::Instant::now();
        let renewed = match self.control() {
            Ok(mut control) => control::renew_preview(&mut control, preview.token)
                .await
                .map_err(text)
                .and_then(|renewed| renewed),
            Err(error) => Err(error),
        };
        if let Err(error) = renewed {
            self.ended(format!("the preview ended: {error}")).await;
        }
    }

    /// Put back what was there. Returns whether something else was on show.
    async fn restore(&mut self) -> bool {
        let Some(mut preview) = self.preview.take() else {
            return false;
        };
        let Ok(mut control) = self.control() else {
            return false;
        };
        if crate::cancel_picker_preview(&mut control, preview.token).await {
            preview.guard.token = None;
        }
        true
    }

    async fn carry_out(&mut self, ask: Ask) {
        match ask {
            Ask::Show(look) => self.show(&look).await,
            Ask::Effects => self.watch(None, Duration::ZERO),
            Ask::Answer(answers) => self.answers = answers,
            Ask::Restore => {
                if self.restore().await {
                    self.report(Some("preview restored"));
                }
                self.close();
            }
            Ask::Keep(look) => match self.keep(&look).await {
                Ok(()) => {
                    self.screen.update(Screen::done);
                    self.report(kept_note(&look).as_deref());
                    self.settings_of(&look).await;
                    self.close();
                }
                Err(error) => {
                    self.answers.clear();
                    self.fail(error);
                }
            },
            Ask::Favorite(name, favorite) => {
                let done = match self.control() {
                    Ok(mut control) => themes::set_favorite(&mut control, name, favorite)
                        .await
                        .map_err(text)
                        .and_then(|done| done),
                    Err(error) => Err(error),
                };
                if let Err(error) = done {
                    self.fail(error);
                    self.read().await;
                }
            }
            Ask::Save {
                name,
                replace,
                look,
            } => match self.save(&name, replace, look).await {
                Ok(()) => {
                    self.read().await;
                    self.screen.update(|screen| {
                        screen.saved(name);
                        screen.tell("Saved, and in use", false);
                    });
                }
                Err(error) => {
                    self.fail(error);
                    self.read().await;
                }
            },
            Ask::Delete(name) => {
                let done = match self.control() {
                    Ok(mut control) => themes::delete_theme(&mut control, name)
                        .await
                        .map_err(text)
                        .and_then(|done| done),
                    Err(error) => Err(error),
                };
                match done {
                    Ok(()) => {
                        self.read().await;
                        self.screen.update(|screen| screen.tell("Deleted", false));
                    }
                    Err(error) => self.fail(error),
                }
            }
        }
    }

    async fn keep(&mut self, look: &Look) -> Result<(), String> {
        let token = self.token().await?;
        let answers = std::mem::take(&mut self.answers);
        let window = self.window.as_ref();
        let answers = window
            .and_then(|window| window.id.parse().ok())
            .map(|window| (window, answers));
        let kept = keep_and_tell(&mut self.control()?, self.server, token, look, answers).await;
        // The answer says that the preview ended, whether the look was kept or not. Without one,
        // the guard sees to it.
        if let Some(mut preview) = self.preview.take()
            && kept.is_ok()
        {
            preview.guard.token = None;
        }
        kept??;
        if let Some(window) = &mut self.window {
            window.own = look.window_only.then(|| look.clone());
        }
        Ok(())
    }

    fn close(&mut self) {
        self.opened = None;
        self.last = None;
        self.answers.clear();
        self.drawn = None;
        self.effects = None;
        self.forget_window();
    }

    async fn save(&mut self, name: &str, replace: bool, mut look: Look) -> Result<(), String> {
        let draft = look.draft.take().ok_or("there is nothing to save")?;
        themes::save_theme(&mut self.control()?, name.to_owned(), draft, replace)
            .await
            .map_err(text)??;
        name.clone_into(&mut look.theme);
        self.keep(&look).await
    }

    fn report(&self, note: Option<&str>) {
        if let Some(opened) = &self.opened {
            crate::report_theme_in_effect(&opened.actions, note);
        }
    }

    /// Ask for the settings of a theme that has some, such as the games.
    async fn settings_of(&self, look: &Look) {
        let value = look.selection().picker_value();
        let (Some(opened), Ok(mut control)) = (&self.opened, self.control()) else {
            return;
        };
        if value == CONFIGURED_SELECTION {
            return;
        }
        let inputs = &opened.inputs;
        // A theme made since the panel was opened has none that were asked for.
        if let Some(theme) = crate::resolve_picker_value(&inputs.catalog, &value, &inputs.settings)
        {
            crate::configure_theme_settings_providers(
                &opened.prompt,
                inputs,
                &theme,
                &inputs.settings,
                &mut control,
            )
            .await;
        }
    }
}

/// What the window draws once that is not `seen`, and what it does with effects that run late.
pub async fn drawn_since(control: &mut PickerControl, seen: Option<u64>) -> Result<Drawn, String> {
    let report = shaders::client::watch(control, seen).await.map_err(text)?;
    if report.is_none() {
        return Ok((None, None));
    }
    // A server from before there was an answer has nothing that says this; the effects are
    // there all the same.
    let late = late_state::client::mine(control)
        .await
        .inspect_err(|error| debug!(%error, "nothing is known about effects that run late"))
        .unwrap_or_default();
    Ok((report, late))
}

/// Keep a look, and only then tell its window what was said about effects that run late: `off`
/// lasts as long as the stack that the window has when it hears of it.
pub async fn keep_and_tell(
    control: &mut PickerControl,
    server: Server,
    token: u64,
    look: &Look,
    answers: Option<(Uuid, Vec<(String, SlowAnswer)>)>,
) -> Result<Result<(), String>, String> {
    let kept = server::keep(control, server, token, look).await?;
    if let Err(error) = kept {
        return Ok(Err(error));
    }
    let (window, answers) = answers.unwrap_or_default();
    for (shader, answer) in answers {
        let told = late::client::answer(control, Some(window), shader, None, answer)
            .await
            .map_err(text)
            .and_then(|told| told);
        // The look is kept all the same, and the window asks again about what it was not told.
        if let Err(error) = told {
            warn!(%error, "the window was not told about an effect that runs late");
        }
    }
    Ok(Ok(()))
}

fn wire(look: &Look) -> appearance_v3::Look {
    appearance_v3::Look {
        selection: look.selection(),
        changes: look.changes.clone(),
        draft: look.draft.clone(),
        effects: look.effects.clone(),
    }
}

/// What a kept look says beside its theme's name; nothing when that is all of it.
fn kept_note(look: &Look) -> Option<String> {
    let effects = look.effects.as_ref().map(|chosen| {
        let drawn = chosen.stack.iter().filter(|one| chosen.on && one.enabled);
        let names: Vec<_> = drawn.map(|one| effects::name(&one.shader.shader)).collect();
        if names.is_empty() {
            return "no effects".to_owned();
        }
        // It travels quoted, as an argument.
        format!("with {}", names.join(", ")).replace(['"', '\\'], "")
    });
    let window = look.window_only.then(|| "only this window".to_owned());
    let said: Vec<_> = effects.into_iter().chain(window).collect();
    (!said.is_empty()).then(|| said.join(", "))
}
