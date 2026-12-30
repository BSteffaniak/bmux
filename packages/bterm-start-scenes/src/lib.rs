//! The scenes bterm's start screen is drawn in, on the window's GPU.
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]

mod deep_space;
mod ink;
mod kit;
mod living_light;
mod night_city;
mod overview;
mod painter;
mod retro_glass;
mod stage;
mod studio;

use std::cell::RefCell;
use std::sync::Arc;

use bmux_frontend_runtime::input::{
    InputEvent, KeyPhase, LogicalKey, NamedKey, PointerButton, ScrollDelta,
};
use bmux_gpu::{GpuContext, SharedTexture};
use bmux_start_screen::{Outcome, StartScreen};

use deep_space::DeepSpace;
pub use kit::Spot;
use living_light::LivingLight;
use night_city::NightCity;
use retro_glass::RetroGlass;
use stage::{Frame, Sky, Sprite, Stage};
use studio::Studio;

/// The window a scene is drawn in.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Space {
    /// Pixels.
    pub size: [u32; 2],
    /// Pixels in a point.
    pub scale: f32,
}

impl Space {
    #[allow(clippy::cast_precision_loss)] // sizes of windows
    fn pixels(self) -> [f32; 2] {
        self.size.map(|side| side.max(1) as f32)
    }
}

/// A key or the pointer, before a scene gave it a meaning.
#[derive(Clone, Debug, PartialEq)]
pub enum Gesture {
    Left,
    Right,
    Up,
    Down,
    Enter,
    Escape,
    Tab,
    Backspace,
    /// The space bar, held or let go.
    Space(bool),
    Text(String),
    /// Whether to always do this: control and A.
    Always,
    /// Move the session to this version: control and R.
    Move,
    /// Pixels from the window's top left corner.
    Moved([f32; 2]),
    Pressed,
    Released,
    /// Lines, to the right and down.
    Scrolled([f32; 2]),
}

impl Gesture {
    /// What `input` is here, if anything.
    #[must_use]
    #[allow(clippy::cast_possible_truncation)] // places in a window
    pub fn of(input: &InputEvent) -> Option<Self> {
        Some(match input {
            InputEvent::Key(key) => {
                let held = key.phase != KeyPhase::Release;
                match &key.logical {
                    LogicalKey::Named(NamedKey::Space) => Self::Space(held),
                    _ if !held => return None,
                    LogicalKey::Named(NamedKey::Left) => Self::Left,
                    LogicalKey::Named(NamedKey::Right) => Self::Right,
                    LogicalKey::Named(NamedKey::Up) => Self::Up,
                    LogicalKey::Named(NamedKey::Down) => Self::Down,
                    LogicalKey::Named(NamedKey::Enter) => Self::Enter,
                    LogicalKey::Named(NamedKey::Escape) => Self::Escape,
                    LogicalKey::Named(NamedKey::Tab) => Self::Tab,
                    LogicalKey::Named(NamedKey::Backspace) => Self::Backspace,
                    LogicalKey::Character(text) if key.modifiers.control => {
                        match text.to_ascii_lowercase().as_str() {
                            "a" => Self::Always,
                            "r" => Self::Move,
                            _ => return None,
                        }
                    }
                    LogicalKey::Character(text) if !key.modifiers.super_key => {
                        Self::Text(text.to_string())
                    }
                    _ => return None,
                }
            }
            InputEvent::PointerMoved { position } => {
                Self::Moved([position.x as f32, position.y as f32])
            }
            InputEvent::PointerButton {
                button: PointerButton::Left,
                phase,
                ..
            } => match phase {
                KeyPhase::Press => Self::Pressed,
                _ => Self::Released,
            },
            InputEvent::Scroll { delta, .. } => Self::Scrolled(match delta {
                ScrollDelta::Lines { x, y } => [-*x as f32, -*y as f32],
                ScrollDelta::Pixels { x, y } => [-*x as f32 / 90.0, -*y as f32 / 90.0],
            }),
            _ => return None,
        })
    }
}

/// One look, with its own arrangement and its own way through the sessions.
trait Scene {
    fn gesture(&mut self, gesture: Gesture, screen: &mut StartScreen) -> Option<Outcome>;

    /// Go on for `seconds` and arrange everything, what is furthest back first.
    fn arrange(
        &mut self,
        seconds: f32,
        screen: &StartScreen,
        space: Space,
        draw: Tools<'_>,
    ) -> (Frame, Vec<Sprite>);

    /// What can be pressed in the last picture: its middle and size in pixels.
    fn spots(&self) -> &[(Spot, [f32; 4])];

    /// What is behind everything.
    fn sky(&self) -> Sky;

    /// Begin to go into the chosen session.
    fn enter(&mut self);

    /// How far into it the window is, from 0 to 1.
    fn entered(&self) -> f32;
}

/// By then everything has arrived, in seconds.
const STILL: f32 = 2.0;

/// What a scene makes its letters and pictures with.
#[derive(Clone, Copy)]
struct Tools<'a> {
    studio: &'a RefCell<Studio>,
}

/// The start screen on a window's GPU.
pub struct Scenes {
    stage: Stage,
    studio: RefCell<Studio>,
    scene: Box<dyn Scene>,
    /// Which one it is, as [`StartScreen::scene`] counts them.
    shown: Option<usize>,
    short: bool,
    still: bool,
}

/// Makes a scene, which arrives in brief when told so.
type Begin = fn(bool) -> Box<dyn Scene>;

/// Every scene by name, in the order one comes to them.
const SCENES: [(&str, Begin); 4] = [
    ("living-light", |short| Box::new(LivingLight::new(short))),
    ("deep-space", |short| Box::new(DeepSpace::new(short))),
    ("retro-glass", |short| Box::new(RetroGlass::new(short))),
    ("night-city", |short| Box::new(NightCity::new(short))),
];

/// How many scenes there are.
pub const SCENE_COUNT: usize = SCENES.len();

/// What the scenes are called in settings, in order.
pub fn names() -> impl ExactSizeIterator<Item = &'static str> {
    SCENES.iter().map(|(name, _)| *name)
}

impl Scenes {
    /// Draw on `context`. `short` shows the arrival in brief, for people who saw it before.
    #[must_use]
    pub fn new(context: &GpuContext, short: bool) -> Self {
        let stage = Stage::new(context);
        Self {
            studio: RefCell::new(Studio::new(stage.inker())),
            stage,
            scene: SCENES[0].1(short),
            shown: None,
            short,
            still: false,
        }
    }

    /// Whether everything is where it goes at once, for people who want no motion.
    pub const fn hold_still(&mut self, still: bool) {
        self.still = still;
    }

    pub fn gesture(&mut self, gesture: Gesture, screen: &mut StartScreen) -> Option<Outcome> {
        let outcome = self.scene.gesture(gesture, screen);
        if outcome.is_some() {
            self.scene.enter();
        }
        outcome
    }

    /// What can be pressed in the last picture, and where: its middle and size in pixels.
    #[must_use]
    pub fn spots(&self) -> &[(Spot, [f32; 4])] {
        self.scene.spots()
    }

    /// Press `spot`, without a pointer.
    pub fn press(&mut self, spot: Spot, screen: &mut StartScreen) -> Option<Outcome> {
        let outcome = screen.handle(spot.input(screen));
        if outcome.is_some() {
            self.scene.enter();
        }
        outcome
    }

    /// The picture `seconds` after the last one.
    pub fn draw(&mut self, seconds: f32, screen: &StartScreen, space: Space) -> Arc<SharedTexture> {
        let wanted = screen.scene() % SCENES.len();
        if self.shown != Some(wanted) {
            // One arrives once; other scenes just appear.
            self.scene = SCENES[wanted].1(self.short || self.shown.is_some());
            self.shown = Some(wanted);
        }
        self.studio
            .get_mut()
            .begin(if self.still { STILL } else { seconds }, screen, space.size);
        let tools = Tools {
            studio: &self.studio,
        };
        let mut arranged = self.scene.arrange(seconds, screen, space, tools);
        if self.still {
            // Some things set out only when others have arrived.
            for _ in 0..4 {
                arranged = self.scene.arrange(STILL, screen, space, tools);
            }
        }
        let (frame, sprites) = arranged;
        self.stage
            .draw(self.scene.sky(), &frame, &sprites, space.size)
    }

    /// Whether words or pictures of the last picture are still to come: the next one shows more.
    #[must_use]
    pub fn pending(&self) -> bool {
        self.studio.borrow().pending()
    }

    /// Wait for them.
    pub fn finish(&self) {
        self.studio.borrow().finish();
    }

    /// Whether the window is wholly inside the chosen session.
    #[must_use]
    pub fn arrived(&self) -> bool {
        self.scene.entered() >= 1.0
    }

    /// The GPU context it draws on.
    #[must_use]
    pub const fn context(&self) -> &GpuContext {
        self.stage.context()
    }
}
