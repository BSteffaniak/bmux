//! A cold night sky with one warm light in it. The light begins as a cursor, writes the name,
//! rises over the sky and settles behind the session one was in last.
//!
//! The sessions stand in a row, the chosen one large and in front. Left and right glide along it,
//! and so does a scroll; the light follows. Warm is alive: a session where much goes on glows.

use std::collections::HashMap;

use bmux_start_screen::{Card, Input, Outcome, SessionState, Spring, StartScreen};

use crate::ink::{self, Ink, Type};
use crate::stage::{Frame, Kind, Sprite};
use crate::{Gesture, Scene, Space, Tools};

const NIGHT: [f32; 4] = [0.0042, 0.0078, 0.0135, 1.0];
const LOW: [f32; 4] = [0.045, 0.62, 0.44, 1.0];
const HIGH: [f32; 4] = [0.035, 0.16, 0.62, 1.0];
const WARM: [f32; 4] = [1.0, 0.46, 0.13, 1.0];
const COLD: [f32; 4] = [0.16, 0.42, 0.62, 1.0];

const WHITE: [f32; 3] = [0.90, 0.93, 0.95];
const QUIET: [f32; 3] = [0.36, 0.43, 0.49];
const FAINT: [f32; 3] = [0.27, 0.325, 0.37];

/// Words set once, by what they say and how.
type Words = HashMap<(String, u32, u16), Ink>;

/// A card on its way.
struct Place {
    /// Its place in the row, where the chosen one is.
    slot: Spring,
    /// Whether it is there at all.
    here: Spring,
}

/// Something the pointer can press.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Spot {
    Card(usize),
    Accept,
    Always,
}

pub struct LivingLight {
    time: f32,
    /// When the name rises and the sky begins to light up.
    dawn: f32,
    places: HashMap<String, Place>,
    pictures: HashMap<String, Ink>,
    pictured: [u32; 2],
    words: Words,
    letters: Vec<(f32, f32, Ink)>,
    lettered: f32,
    /// The name's way from the middle to its place at the top.
    risen: Spring,
    light: Spring,
    lean: [Spring; 2],
    peek: Spring,
    always: Spring,
    press: Spring,
    dive: Spring,
    pointer: Option<[f32; 2]>,
    /// What was shown where, for the pointer: middle and size.
    spots: Vec<(Spot, [f32; 4])>,
    scrolled: f32,
}

impl LivingLight {
    pub fn new(short: bool) -> Self {
        Self {
            time: 0.0,
            dawn: if short { 0.15 } else { 1.45 },
            places: HashMap::new(),
            pictures: HashMap::new(),
            pictured: [0; 2],
            words: Words::new(),
            letters: Vec::new(),
            lettered: 0.0,
            risen: Spring::new(0.0, 0.85, 0.0),
            light: Spring::new(0.0, 0.7, 0.0),
            lean: [Spring::new(0.0, 0.5, 0.0), Spring::new(0.0, 0.5, 0.0)],
            peek: Spring::new(0.0, 0.45, 0.1),
            always: Spring::new(0.0, 0.3, 0.2),
            press: Spring::new(0.0, 0.2, 0.0),
            dive: Spring::new(0.0, 0.62, 0.0),
            pointer: None,
            spots: Vec::new(),
            scrolled: 0.0,
        }
    }

    fn spot(&self) -> Option<Spot> {
        let [x, y] = self.pointer?;
        let within = |[left, top, width, height]: [f32; 4]| {
            (x - left).abs() * 2.0 <= width && (y - top).abs() * 2.0 <= height
        };
        // The last drawn lies on top.
        let found = self.spots.iter().rev().find(|(_, area)| within(*area));
        found.map(|(spot, _)| *spot)
    }

    /// `text`, as a sprite whose baseline starts, is centred on or ends at `x`.
    #[allow(clippy::too_many_arguments)] // what it says, how and where
    fn words(
        &mut self,
        tools: &Tools<'_>,
        text: &str,
        (pixels, weight, tracking): (f32, u16, f32),
        [x, y]: [f32; 2],
        align: f32,
        color: [f32; 3],
        opacity: f32,
    ) -> Sprite {
        let pixels = pixels.max(8.0).round();
        let key = (text.to_owned(), pixels.to_bits(), weight);
        let ink = self.words.entry(key).or_insert_with(|| {
            let set = Type {
                pixels,
                weight,
                tracking,
            };
            tools.stage.ink(&tools.pen.words(text, set))
        });
        let size = sizes(ink);
        // The ink has a fifth of its size of room at each side, and the baseline three quarters down.
        let left = x - (size[0] - pixels * 0.4) * align - pixels * 0.2;
        let top = y - (size[1] * 0.75).round();
        let mut sprite = Sprite::new(
            Kind::Ink,
            [
                left.round() + size[0] / 2.0,
                top.round() + size[1] / 2.0,
                0.0,
            ],
            size,
        );
        sprite.color = [color[0], color[1], color[2], 1.0];
        sprite.opacity = opacity;
        sprite.ink = Some(ink.clone());
        sprite
    }
}

#[allow(clippy::cast_precision_loss)] // sizes of textures
fn sizes(ink: &Ink) -> [f32; 2] {
    ink.size.map(|side| side as f32)
}

fn smooth(from: f32, to: f32, at: f32) -> f32 {
    let t = ((at - from) / (to - from)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn mix(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

/// Where a card stands in the row, `offset` places from the chosen one: right of the middle, before
/// it, turned, and how much of the light falls on it.
fn stand(offset: f32, size: [f32; 2]) -> ([f32; 2], f32, f32) {
    let far = offset.abs();
    let first = far.min(1.0);
    let first = first * first * (3.0 - 2.0 * first);
    let more = (far - 1.0).max(0.0);
    let side = offset.signum();
    let x = side * size[0] * (1.02 * first + 0.52 * more);
    let z = -size[0] * (1.10 * first + 0.70 * more);
    let turn = -side * (0.62 * first + 0.04 * more.min(2.0));
    let light = mix(1.0, 0.62, first) * (1.0 - 0.30 * more).max(0.12);
    ([x, z], turn, light)
}

impl Scene for LivingLight {
    fn gesture(&mut self, gesture: Gesture, screen: &mut StartScreen) -> Option<Outcome> {
        if self.dive.goal > 0.0 {
            return None;
        }
        let input = match gesture {
            Gesture::Left | Gesture::Up => Input::Previous,
            Gesture::Right | Gesture::Down => Input::Next,
            Gesture::Enter => Input::Accept,
            Gesture::Escape => Input::Cancel,
            Gesture::Tab => Input::NextScene,
            Gesture::Backspace => Input::Erase,
            // Within a filter it is a letter like others.
            Gesture::Space(held) if screen.filter().is_empty() => Input::Peek(held),
            Gesture::Space(true) => Input::Type(" ".into()),
            Gesture::Space(false) => return None,
            Gesture::Text(text) => Input::Type(text),
            Gesture::Moved(to) => {
                self.pointer = Some(to);
                return None;
            }
            Gesture::Pressed => {
                self.press.goal = 1.0;
                return None;
            }
            Gesture::Released => {
                self.press.goal = 0.0;
                match self.spot()? {
                    Spot::Card(at) if at != screen.selected() => Input::Choose(at),
                    Spot::Card(_) | Spot::Accept => Input::Accept,
                    Spot::Always => Input::ToggleAlways,
                }
            }
            Gesture::Scrolled([x, y]) => {
                self.scrolled += if x.abs() > y.abs() { x } else { y };
                if self.scrolled.abs() < 1.0 {
                    return None;
                }
                let forward = self.scrolled > 0.0;
                self.scrolled = 0.0;
                if forward {
                    Input::Next
                } else {
                    Input::Previous
                }
            }
        };
        screen.handle(input)
    }

    // One picture from back to front, which reads best in one piece.
    #[allow(clippy::too_many_lines)]
    fn arrange(
        &mut self,
        seconds: f32,
        screen: &StartScreen,
        space: Space,
        tools: Tools<'_>,
    ) -> (Frame, Vec<Sprite>) {
        self.time += seconds;
        let time = self.time;
        let [width, height] = space.pixels();
        // A length that fits any window; a point on one of the usual size.
        let unit = (height / 900.0).min(width / 1240.0);
        let after = time - self.dawn;

        if after > 0.0 {
            self.risen.goal = 1.0;
        }
        self.peek.goal = f32::from(u8::from(screen.peeks()));
        self.always.goal = f32::from(u8::from(screen.always()));
        let from_middle = self
            .pointer
            .map_or([0.0; 2], |[x, y]| [x / width - 0.5, y / height - 0.5]);
        for (spring, goal) in self.lean.iter_mut().zip(from_middle) {
            spring.goal = goal;
        }
        for spring in [
            &mut self.risen,
            &mut self.peek,
            &mut self.always,
            &mut self.press,
            &mut self.dive,
        ] {
            spring.advance(seconds);
        }
        for spring in &mut self.lean {
            spring.advance(seconds);
        }
        let dive = self.dive.value.clamp(0.0, 1.0);
        let peek = self.peek.value * (1.0 - dive);
        // Everything but the chosen session leaves early on the way in.
        let stays = 1.0 - smooth(0.0, 0.45, dive);
        let quiet = stays * (1.0 - smooth(0.0, 0.7, peek));
        let risen = self.risen.value;

        // Cards are the window made small, so that one can grow into it.
        let hero = [width * 0.46, height * 0.46];
        let middle = -height * 0.055;

        let mut sprites = Vec::new();
        self.spots.clear();

        // Cards, the furthest first.
        if self.pictured != space.size {
            self.pictured = space.size;
            self.pictures.clear();
        }
        let cards: Vec<Card<'_>> = screen.cards().collect();
        let mut row = Vec::new();
        for (at, card) in cards.iter().enumerate() {
            let id = match card {
                Card::Session(session) => session.id.clone(),
                Card::Fresh => String::new(),
            };
            #[allow(clippy::cast_precision_loss)] // a few cards
            let goal = at as f32 - screen.selected() as f32;
            let place = self.places.entry(id.clone()).or_insert_with(|| Place {
                slot: Spring::new(goal, 0.5, 0.12),
                here: Spring::new(0.0, 0.75, 0.12),
            });
            place.slot.goal = goal;
            place.slot.advance(seconds);
            if after > 0.12 + goal.abs() * 0.09 {
                place.here.goal = 1.0;
            }
            place.here.advance(seconds);
            row.push((at, *card, id, place.slot.value, place.here.value));
        }
        self.places
            .retain(|id, _| row.iter().any(|(_, _, shown, ..)| shown == id));
        row.sort_by(|a, b| b.3.abs().total_cmp(&a.3.abs()));

        let mut lamp = 0.0;
        for (at, card, id, offset, here) in row {
            let chosen = at == screen.selected();
            let ([x, z], turn, light) = stand(offset, hero);
            let near = 1.0 - offset.abs().min(1.0);
            if chosen {
                lamp = x;
            }
            let into = if chosen { dive } else { 0.0 };
            let look = if chosen { peek } else { 0.0 };
            let grown = mix(mix(1.0, 1.0 / 0.46, into), 1.0 / 0.46 * 0.84, look);
            let size = hero.map(|side| side * grown);
            let hover = self.spot() == Some(Spot::Card(at));
            let mut sprite = Sprite::new(
                Kind::Card,
                [
                    x * (1.0 - into) + x.signum() * width * 0.5 * (1.0 - stays) * (1.0 - near),
                    mix(middle + (1.0 - here) * hero[1] * 0.34, 0.0, into.max(look)),
                    mix(z - (1.0 - here) * hero[0] * 0.5, 0.0, into),
                ],
                size,
            );
            let still = (1.0 - into) * (1.0 - look);
            sprite.turn = [
                turn * (1.0 - into) + self.lean[0].value * 0.20 * near * still,
                -self.lean[1].value * 0.14 * near * still + (1.0 - here) * -0.35,
            ];
            if chosen {
                sprite.at[2] -= self.press.value * hero[0] * 0.02 * still;
            }
            sprite.radius = 16.0 * unit * (1.0 - into);
            sprite.opacity = here.clamp(0.0, 1.0)
                * if chosen {
                    1.0
                } else {
                    stays * (1.0 - peek) * (1.0 - smooth(2.4, 3.4, offset.abs()))
                };
            let (activity, running) = match card {
                Card::Session(session) => {
                    (session.activity, session.state == SessionState::Running)
                }
                Card::Fresh => (0.0, true),
            };
            // A session breathes as much as goes on in it.
            let breath = 0.5 + 0.5 * (time * (1.2 + activity) + offset).sin();
            let glow = if running {
                0.10 + activity * (0.34 + 0.20 * breath)
            } else {
                0.10
            };
            let tint = if running { WARM } else { COLD };
            sprite.color = [
                tint[0],
                tint[1],
                tint[2],
                glow * (0.05 + 0.33 * near) * still,
            ];
            sprite.spread = (110.0 + 90.0 * near) * unit * still;
            let lift = f32::from(u8::from(hover && !chosen)) * 0.25;
            sprite.brightness = mix(light + lift, 1.0, into.max(look));
            let sheen = -0.6 + 2.6 * smooth(0.5, 2.3, after - 0.2) + self.lean[0].value * 0.5;
            sprite.more = [
                if running { mix(0.25, 0.9, near) } else { 0.0 },
                match card {
                    Card::Session(_) => 1.0,
                    Card::Fresh => 0.0,
                },
                mix(0.35, 1.0, near) * (1.0 - into),
                if near > 0.5 { sheen } else { -5.0 },
            ];
            if let Card::Session(session) = card {
                let known = running;
                let picture = self.pictures.entry(id).or_insert_with(|| {
                    let pixels = tools.pen.picture(&session.picture, space.size, known);
                    tools.stage.ink(&pixels)
                });
                sprite.ink = Some(picture.clone());
            }
            // Its shadow on the sky behind it.
            let mut shade = Sprite::new(
                Kind::Shade,
                [sprite.at[0], sprite.at[1] + 26.0 * unit, sprite.at[2]],
                sprite.size,
            );
            shade.turn = sprite.turn;
            shade.radius = sprite.radius;
            shade.spread = 60.0 * unit;
            shade.color = [0.0, 0.0, 0.0, 0.55 * still];
            shade.opacity = sprite.opacity;
            sprites.push(shade);

            let depth = height * 1.7;
            let seen = depth / (depth - sprite.at[2]);
            self.spots.push((
                Spot::Card(at),
                [
                    width / 2.0 + sprite.at[0] * seen,
                    height / 2.0 + sprite.at[1] * seen,
                    sprite.size[0] * seen * sprite.turn[0].cos(),
                    sprite.size[1] * seen,
                ],
            ));
            let (center, faces) = (sprite.at, sprite.turn);
            let opacity = sprite.opacity * (1.0 - into);
            sprites.push(sprite);
            if matches!(card, Card::Fresh) {
                // An empty session is a cursor that waits.
                let on = 0.35 + 0.65 * smooth(-0.2, 0.2, (time * 3.6).sin());
                let mut cursor = Sprite::new(Kind::Pill, center, [22.0 * unit, 46.0 * unit]);
                cursor.turn = faces;
                cursor.radius = 4.0 * unit;
                cursor.color = [WARM[0] * 1.7, WARM[1] * 1.7, WARM[2] * 1.7, 1.0];
                cursor.opacity = opacity * light * on;
                sprites.push(cursor);
            }
        }
        self.light.goal = lamp;
        self.light.advance(seconds);

        // What the chosen one is.
        let told = quiet * smooth(0.35, 0.95, after);
        let under = middle + hero[1] / 2.0;
        let (name, details, accept) = match screen.chosen() {
            Card::Session(session) => {
                let running = session.state == SessionState::Running;
                let mut parts = vec![session.place.clone()];
                let programs = session.programs().join(", ");
                if !programs.is_empty() {
                    parts.push(programs);
                }
                parts.push(session.used.clone());
                (
                    session.name.clone(),
                    parts.join("   ·   "),
                    if running { "Continue" } else { "Bring back" },
                )
            }
            Card::Fresh => (
                "Something new".to_owned(),
                "An empty session, ready when you are".to_owned(),
                "Start fresh",
            ),
        };
        if told > 0.0 {
            let at = [0.0, under + 66.0 * unit];
            sprites.push(self.words(
                &tools,
                &name,
                (36.0 * unit, 600, -0.018),
                at,
                0.5,
                WHITE,
                told,
            ));
            let at = [0.0, under + 97.0 * unit];
            sprites.push(self.words(
                &tools,
                &details,
                (15.0 * unit, 400, 0.0),
                at,
                0.5,
                QUIET,
                told,
            ));

            // What Enter does.
            let center = [0.0, height * 0.5 - 118.0 * unit];
            let words = self.words(
                &tools,
                accept,
                (16.0 * unit, 600, 0.0),
                [0.0, center[1] + 5.5 * unit],
                0.5,
                [0.055, 0.018, 0.003],
                told,
            );
            let size = [words.size[0] + 52.0 * unit, 46.0 * unit];
            let over = f32::from(u8::from(self.spot() == Some(Spot::Accept)));
            let mut glow = Sprite::new(
                Kind::Glow,
                [0.0, center[1], 0.0],
                [size[0] * 1.1, size[1] * 1.6],
            );
            glow.color = WARM;
            glow.spread = 40.0 * unit;
            glow.opacity = told * (0.07 + 0.08 * over);
            sprites.push(glow);
            let mut pill = Sprite::new(Kind::Pill, [0.0, center[1], 0.0], size);
            pill.radius = size[1] / 2.0;
            let shine = 1.0 + 0.16 * over;
            pill.color = [0.92 * shine, 0.47 * shine, 0.17 * shine, 1.0];
            pill.more = [1.0 * unit, 0.22, 0.0, 0.0];
            pill.opacity = told;
            sprites.push(pill);
            sprites.push(words);
            self.spots.push((
                Spot::Accept,
                [width / 2.0, height / 2.0 + center[1], size[0], size[1]],
            ));

            // Whether to do so always.
            let y = height * 0.5 - 68.0 * unit;
            let on = self.always.value;
            let words = self.words(
                &tools,
                "Always do this",
                (13.5 * unit, 450, 0.0),
                [21.0 * unit, y + 4.7 * unit],
                0.5,
                [
                    mix(QUIET[0], WHITE[0], on),
                    mix(QUIET[1], WHITE[1], on),
                    mix(QUIET[2], WHITE[2], on),
                ],
                told,
            );
            let track = [30.0 * unit, 17.0 * unit];
            let left = words.at[0] - words.size[0] / 2.0 - 20.0 * unit;
            let mut slide = Sprite::new(Kind::Pill, [left, y, 0.0], track);
            slide.radius = track[1] / 2.0;
            slide.color = [
                mix(0.10, 1.0, on),
                mix(0.14, 0.50, on),
                mix(0.18, 0.16, on),
                mix(0.35, 0.9, on),
            ];
            slide.more = [0.75 * unit, 0.8, 0.0, 0.0];
            slide.opacity = told;
            sprites.push(slide);
            let knob = 11.5 * unit;
            let way = (track[0] - track[1]) / 2.0;
            let mut knob = Sprite::new(
                Kind::Pill,
                [left + mix(-way, way, on), y, 0.0],
                [knob, knob],
            );
            knob.radius = knob.size[0] / 2.0;
            knob.color = [WHITE[0], WHITE[1], WHITE[2], 1.0];
            knob.opacity = told * mix(0.7, 1.0, on);
            sprites.push(knob);
            self.spots.push((
                Spot::Always,
                [
                    width / 2.0 + (left + words.at[0]) / 2.0,
                    height / 2.0 + y,
                    words.size[0] + 70.0 * unit,
                    32.0 * unit,
                ],
            ));
            sprites.push(words);

            // What else there is, for who looks for it.
            let hints = if screen.filter().is_empty() {
                "← →  choose      type  to find      space  look closer      tab  another scene"
            } else {
                "esc  show all      enter  open"
            };
            let at = [0.0, height * 0.5 - 24.0 * unit];
            let hint = self.words(
                &tools,
                hints,
                (12.5 * unit, 400, 0.01),
                at,
                0.5,
                FAINT,
                told,
            );
            sprites.push(hint);
        }
        if !screen.filter().is_empty() {
            let text = screen.filter().to_owned();
            let at = [0.0, -height * 0.5 + 122.0 * unit];
            let found = self.words(
                &tools,
                &text,
                (22.0 * unit, 500, 0.0),
                at,
                0.5,
                WHITE,
                quiet,
            );
            let mut cursor = Sprite::new(
                Kind::Pill,
                [
                    found.at[0] + found.size[0] / 2.0 + 2.0 * unit,
                    at[1] - 7.0 * unit,
                    0.0,
                ],
                [2.5 * unit, 24.0 * unit],
            );
            cursor.radius = 1.0 * unit;
            cursor.color = [WARM[0] * 1.6, WARM[1] * 1.6, WARM[2] * 1.6, 1.0];
            cursor.opacity = quiet;
            sprites.push(found);
            sprites.push(cursor);
        }

        // The name, and the cursor it comes out of.
        let tall = (height * 0.085).min(width * 0.06);
        if (self.lettered - tall).abs() > 0.5 {
            self.lettered = tall;
            self.letters = ink::name(tall)
                .into_iter()
                .map(|letter| (letter.left, letter.width, tools.stage.ink(&letter.pixels)))
                .collect();
        }
        let shrink = mix(1.0, 0.27, risen);
        let small = tall * shrink;
        let cursor_width = 0.46;
        let whole = ink::NAME_WIDTH + 0.46 + cursor_width;
        let top = mix(-small * 0.5, -height * 0.5 + 52.0 * unit, risen);
        // It is written from left to right; the cursor goes before.
        let written = smooth(0.42, 1.18, time / (self.dawn / 1.45).max(0.4));
        let front = mix(
            whole / 2.0 - cursor_width / 2.0,
            whole - cursor_width,
            written,
        );
        let mut letters = Vec::new();
        for (left, wide, ink) in &self.letters {
            let there = smooth(left + 0.1, left + 0.9, front + 0.35);
            let size = sizes(ink).map(|side| side * shrink);
            let mut sprite = Sprite::new(
                Kind::Ink,
                [
                    (left + wide / 2.0 - whole / 2.0 - (1.0 - there) * 0.25) * small,
                    top + (0.5 - ink::LETTER_RISE / 2.0) * small,
                    0.0,
                ],
                size,
            );
            sprite.ink = Some(ink.clone());
            // Hot as it is written, then cooling to white.
            let heat = (1.0 - smooth(0.0, 0.9, (after + 0.35).max(0.0))).max(1.0 - there);
            sprite.color = [1.0, mix(0.95, 0.62, heat), mix(0.92, 0.30, heat), 1.0];
            sprite.brightness = mix(0.92, 2.2, heat);
            sprite.opacity = there * quiet;
            letters.push(sprite);
        }
        let mut cursor = Sprite::new(
            Kind::Pill,
            [
                (front + cursor_width / 2.0 - whole / 2.0) * small,
                top + 0.36 * small,
                0.0,
            ],
            [cursor_width * small, 1.40 * small],
        );
        let blink = if after > 1.5 {
            0.25 + 0.75 * smooth(-0.25, 0.25, (time * 3.6).sin())
        } else {
            1.0
        };
        let born = smooth(0.0, 0.32, time);
        cursor.radius = 0.06 * small;
        let hot = mix(4.5, 1.7, risen);
        cursor.color = [WARM[0] * hot, WARM[1] * hot, WARM[2] * hot, 1.0];
        cursor.opacity = born * quiet * blink;
        let mut halo = Sprite::new(Kind::Glow, cursor.at, [small * 1.0, small * 1.6]);
        halo.spread = small * 4.0;
        halo.color = WARM;
        halo.opacity = 0.34 * born * stays * (1.0 - risen);
        let written_at = cursor.at;
        sprites.push(halo);
        sprites.extend(letters);
        sprites.push(cursor);

        // The lamp is the cursor first, then stands behind the chosen session.
        let behind = [self.light.value * 0.8, middle + hero[1] * 0.12];
        let lamp = [
            mix(written_at[0], behind[0], risen),
            mix(written_at[1], behind[1], risen),
        ];
        let activity = match screen.chosen() {
            Card::Session(session) if session.state == SessionState::Running => {
                0.75 + 0.45 * session.activity
            }
            Card::Session(_) => 0.34,
            Card::Fresh => 0.7,
        };
        let frame = Frame {
            size: [width, height],
            pointer: self.pointer.unwrap_or([-width, -height]),
            light: [width / 2.0 + lamp[0], height / 2.0 + lamp[1]],
            time,
            dawn: smooth(-0.25, 2.1, after),
            warmth: born * mix(0.22, activity, risen) * (1.0 - peek * 0.5) * stays,
            dive,
            perspective: height * 1.7,
            seed: 0.0,
            night: NIGHT,
            low: LOW,
            high: HIGH,
            warm: WARM,
        };
        (frame, sprites)
    }

    fn enter(&mut self) {
        self.dive.goal = 1.0;
    }

    fn entered(&self) -> f32 {
        if self.dive.goal > 0.0 && !self.dive.moves() {
            1.0
        } else {
            self.dive.value.clamp(0.0, 0.999)
        }
    }
}
