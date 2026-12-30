//! What scenes have in common: words, pictures and the name as sprites, what the pointer is over,
//! and the touches a scene answers to.

use std::collections::HashMap;

use bmux_start_screen::{Input, Session, SessionState, StartScreen};

use crate::ink::{self, Face, Ink, Type};
use crate::stage::{Kind, Sprite, TOUCHES};
use crate::{Gesture, Space, Tools};

/// The colour of light at home, in every scene: the cursor's.
pub const WARM: [f32; 4] = [1.0, 0.46, 0.13, 1.0];
pub const WHITE: [f32; 3] = [0.90, 0.93, 0.95];

/// How long a touch is felt, in seconds.
const FELT: f32 = 4.0;

/// Something the pointer can press.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Spot {
    /// The card at this place in [`StartScreen::cards`].
    Card(usize),
    /// Goes on with the chosen card.
    Accept,
    /// Whether to always do this.
    Always,
}

impl Spot {
    /// What pressing it asks for.
    pub(crate) const fn input(self, screen: &StartScreen) -> Input {
        match self {
            Self::Card(at) if at != screen.selected() => Input::Choose(at),
            Self::Card(_) | Self::Accept => Input::Accept,
            Self::Always => Input::ToggleAlways,
        }
    }
}

/// How words are set: pixels, weight, tracking.
pub type Set = (f32, u16, f32);

/// The name with its cursor, on its way.
pub struct Mark {
    /// The middle of its top line, in pixels from the middle of the window.
    pub middle: f32,
    pub top: f32,
    /// How tall its letters are drawn, and by how much they are shrunk.
    pub tall: f32,
    pub shrink: f32,
    /// How much of it is written, from 0 to 1.
    pub written: f32,
    /// How hot the letters still are, and the cursor.
    pub heat: f32,
    pub cursor: f32,
    pub opacity: f32,
    /// How much of the cursor's light is on.
    pub lit: f32,
}

#[derive(Default)]
pub struct Kit {
    pub time: f32,
    pub space: [f32; 2],
    pub pointer: Option<[f32; 2]>,
    /// What was shown where, for the pointer: middle and size.
    pub spots: Vec<(Spot, [f32; 4])>,
    pub pressed: bool,
    words: HashMap<(String, u32, u16, Face), Ink>,
    pictures: HashMap<String, Ink>,
    pictured: [u32; 2],
    letters: Vec<(f32, f32, Ink)>,
    lettered: f32,
    /// Where, how long ago and how strongly it was touched; the newest first.
    touches: Vec<[f32; 4]>,
    trail: [f32; 2],
}

impl Kit {
    /// Begin the next picture, `seconds` after the last one.
    pub fn begin(&mut self, seconds: f32, space: Space) {
        self.time += seconds;
        self.space = space.pixels();
        self.spots.clear();
        if self.pictured != space.size {
            self.pictured = space.size;
            self.pictures.clear();
        }
        for touch in &mut self.touches {
            touch[2] += seconds;
        }
        self.touches.retain(|touch| touch[2] < FELT);
    }

    /// Something happened at `at`, in pixels from the window's top left corner.
    pub fn touch(&mut self, at: [f32; 2], strength: f32) {
        self.touches.truncate(TOUCHES - 1);
        self.touches.insert(0, [at[0], at[1], 0.0, strength]);
    }

    /// For the shaders; what is not there is long past.
    pub fn touches(&self) -> [[f32; 4]; TOUCHES] {
        let mut all = [[0.0, 0.0, FELT * 9.0, 0.0]; TOUCHES];
        for (to, touch) in all.iter_mut().zip(&self.touches) {
            *to = *touch;
        }
        all
    }

    pub fn spot(&self) -> Option<Spot> {
        let [x, y] = self.pointer?;
        let within = |[left, top, width, height]: [f32; 4]| {
            (x - left).abs() * 2.0 <= width && (y - top).abs() * 2.0 <= height
        };
        // The last drawn lies on top.
        let found = self.spots.iter().rev().find(|(_, area)| within(*area));
        found.map(|(spot, _)| *spot)
    }

    /// Whether the pointer is over `spot`, as a number.
    pub fn over(&self, spot: Spot) -> f32 {
        f32::from(u8::from(self.spot() == Some(spot)))
    }

    /// What a gesture asks for where a scene has no meaning of its own for it.
    pub fn input(&mut self, gesture: Gesture, screen: &StartScreen) -> Option<Input> {
        Some(match gesture {
            Gesture::Enter => Input::Accept,
            Gesture::Escape => Input::Cancel,
            Gesture::Tab => Input::NextScene,
            Gesture::Always => Input::ToggleAlways,
            Gesture::Move => Input::Move,
            Gesture::Backspace => Input::Erase,
            // Within a filter it is a letter like others.
            Gesture::Space(held) if screen.filter().is_empty() => Input::Peek(held),
            Gesture::Space(true) => Input::Type(" ".into()),
            Gesture::Text(text) => Input::Type(text),
            Gesture::Moved(to) => {
                self.pointer = Some(to);
                // It leaves a trail, a step at a time.
                let [x, y] = self.trail;
                if (to[0] - x).hypot(to[1] - y) > self.space[1] * 0.045 {
                    self.trail = to;
                    self.touch(to, 0.35);
                }
                return None;
            }
            Gesture::Pressed => {
                self.pressed = true;
                return None;
            }
            Gesture::Released => {
                self.pressed = false;
                if let Some(at) = self.pointer {
                    self.touch(at, 1.0);
                }
                self.spot()?.input(screen)
            }
            Gesture::Space(false)
            | Gesture::Left
            | Gesture::Right
            | Gesture::Up
            | Gesture::Down
            | Gesture::Scrolled(_) => return None,
        })
    }

    /// `text`, its baseline beginning at, centred on or ending at `x` for an `align` of 0 to 1.
    #[allow(clippy::too_many_arguments)] // what it says, how and where
    pub fn words(
        &mut self,
        tools: &Tools<'_>,
        text: &str,
        (pixels, weight, tracking): Set,
        at: [f32; 2],
        align: f32,
        color: [f32; 3],
        opacity: f32,
    ) -> Sprite {
        let set = Type {
            pixels,
            weight,
            tracking,
            face: Face::Words,
        };
        self.set(tools, text, set, at, align, color, opacity)
    }

    /// Like [`Kit::words`], in the letters of a terminal.
    #[allow(clippy::too_many_arguments)] // what it says, how and where
    pub fn code(
        &mut self,
        tools: &Tools<'_>,
        text: &str,
        (pixels, weight): (f32, u16),
        at: [f32; 2],
        align: f32,
        color: [f32; 3],
        opacity: f32,
    ) -> Sprite {
        let set = Type {
            pixels,
            weight,
            tracking: 0.0,
            face: Face::Code,
        };
        self.set(tools, text, set, at, align, color, opacity)
    }

    #[allow(clippy::too_many_arguments)] // what it says, how and where
    fn set(
        &mut self,
        tools: &Tools<'_>,
        text: &str,
        set: Type,
        [x, y]: [f32; 2],
        align: f32,
        color: [f32; 3],
        opacity: f32,
    ) -> Sprite {
        let pixels = set.pixels.max(8.0).round();
        let set = Type { pixels, ..set };
        let key = (text.to_owned(), pixels.to_bits(), set.weight, set.face);
        let kept = self.words.entry(key);
        let ink = kept.or_insert_with(|| tools.stage.ink(&tools.pen.words(text, set)));
        let size = sizes(ink);
        // The ink has a fifth of its size of room at each side, and the baseline three quarters
        // down.
        let left = x - (size[0] - pixels * 0.4) * align - pixels * 0.2;
        let top = y - (size[1] * 0.75).round();
        let middle = [
            left.round() + size[0] / 2.0,
            top.round() + size[1] / 2.0,
            0.0,
        ];
        let mut sprite = Sprite::new(Kind::Ink, middle, size);
        sprite.color = [color[0], color[1], color[2], 1.0];
        sprite.opacity = opacity;
        sprite.ink = Some(ink.clone());
        sprite
    }

    /// What `session` looks like, as large as the window.
    pub fn picture(&mut self, tools: &Tools<'_>, session: &Session) -> Ink {
        let size = self.pictured;
        let draw = || {
            let known = session.state == SessionState::Running;
            tools
                .stage
                .ink(&tools.pen.picture(&session.picture, size, known))
        };
        let kept = self.pictures.entry(session.id.clone());
        kept.or_insert_with(draw).clone()
    }

    /// The name and its cursor, and where the cursor is.
    pub fn mark(&mut self, tools: &Tools<'_>, mark: &Mark) -> (Vec<Sprite>, [f32; 2]) {
        if (self.lettered - mark.tall).abs() > 0.5 {
            self.lettered = mark.tall;
            let inked =
                |letter: ink::Letter| (letter.left, letter.width, tools.stage.ink(&letter.pixels));
            self.letters = ink::name(mark.tall).into_iter().map(inked).collect();
        }
        let small = mark.tall * mark.shrink;
        let cursor = 0.46;
        let whole = ink::NAME_WIDTH + 0.46 + cursor;
        // It is written from left to right; the cursor goes before.
        let front = mix(whole / 2.0 - cursor / 2.0, whole - cursor, mark.written);
        let mut sprites = Vec::new();
        for (left, wide, ink) in &self.letters {
            let there = smooth(left + 0.1, left + 0.9, front + 0.35);
            let mut sprite = Sprite::new(
                Kind::Ink,
                [
                    mark.middle + (left + wide / 2.0 - whole / 2.0 - (1.0 - there) * 0.25) * small,
                    mark.top + (0.5 - ink::LETTER_RISE / 2.0) * small,
                    0.0,
                ],
                sizes(ink).map(|side| side * mark.shrink),
            );
            sprite.ink = Some(ink.clone());
            // Hot as it is written, then cooling to white.
            let heat = mark.heat.max(1.0 - there);
            sprite.color = [1.0, mix(0.95, 0.62, heat), mix(0.92, 0.30, heat), 1.0];
            sprite.brightness = mix(0.92, 2.2, heat);
            sprite.opacity = there * mark.opacity;
            sprites.push(sprite);
        }
        let at = [
            mark.middle + (front + cursor / 2.0 - whole / 2.0) * small,
            mark.top + 0.36 * small,
        ];
        let mut sprite = Sprite::new(
            Kind::Pill,
            [at[0], at[1], 0.0],
            [cursor * small, 1.40 * small],
        );
        sprite.radius = 0.06 * small;
        sprite.color = [
            WARM[0] * mark.cursor,
            WARM[1] * mark.cursor,
            WARM[2] * mark.cursor,
            1.0,
        ];
        sprite.opacity = mark.opacity * mark.lit;
        sprites.push(sprite);
        (sprites, at)
    }
}

/// What stands at the bottom: a notice, or the keys there are.
pub fn foot(screen: &StartScreen, along: (&'static str, &'static str)) -> String {
    let hints = screen.hints(along);
    let hints = hints.iter().map(|(key, does)| format!("{key}  {does}"));
    let hints = hints.collect::<Vec<_>>().join("      ");
    screen.notice().map_or(hints, str::to_owned)
}

/// A cursor's light at `time`: on, off and on again, softly.
pub fn blink(time: f32) -> f32 {
    0.25 + 0.75 * smooth(-0.25, 0.25, (time * 3.6).sin())
}

#[allow(clippy::cast_precision_loss)] // sizes of textures
fn sizes(ink: &Ink) -> [f32; 2] {
    ink.size.map(|side| side as f32)
}

pub fn smooth(from: f32, to: f32, at: f32) -> f32 {
    let t = ((at - from) / (to - from)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

pub fn mix(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}
