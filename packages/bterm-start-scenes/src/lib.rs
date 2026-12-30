//! The scenes bterm's start screen is drawn in, on the window's GPU.
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]

mod ink;
mod living_light;
mod stage;

use std::sync::Arc;

use bmux_gpu::{GpuContext, SharedTexture};
use bmux_start_screen::{Outcome, StartScreen};

use ink::Pen;
use living_light::LivingLight;
use stage::{Frame, Sprite, Stage};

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
    /// Pixels from the window's top left corner.
    Moved([f32; 2]),
    Pressed,
    Released,
    /// Lines, to the right and down.
    Scrolled([f32; 2]),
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

    /// Begin to go into the chosen session.
    fn enter(&mut self);

    /// How far into it the window is, from 0 to 1.
    fn entered(&self) -> f32;
}

/// What a scene makes its letters and pictures with.
struct Tools<'a> {
    pen: &'a Pen,
    stage: &'a Stage,
}

/// The start screen on a window's GPU.
pub struct Scenes {
    stage: Stage,
    pen: Pen,
    scene: Box<dyn Scene>,
}

impl Scenes {
    /// Draw on `context`. `short` shows the arrival in brief, for people who saw it before.
    #[must_use]
    pub fn new(context: &GpuContext, short: bool) -> Self {
        Self {
            stage: Stage::new(context),
            pen: Pen::new(),
            scene: Box::new(LivingLight::new(short)),
        }
    }

    pub fn gesture(&mut self, gesture: Gesture, screen: &mut StartScreen) -> Option<Outcome> {
        let outcome = self.scene.gesture(gesture, screen);
        if outcome.is_some() {
            self.scene.enter();
        }
        outcome
    }

    /// The picture `seconds` after the last one.
    pub fn draw(&mut self, seconds: f32, screen: &StartScreen, space: Space) -> Arc<SharedTexture> {
        let tools = Tools {
            pen: &self.pen,
            stage: &self.stage,
        };
        let (frame, sprites) = self.scene.arrange(seconds, screen, space, tools);
        self.stage.draw(&frame, &sprites, space.size)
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
