//! A street on a wet night. The sessions are lit signs over it, left and right by turns, and one
//! goes down the street from sign to sign; the road holds them all upside down.
//!
//! Up, right and a scroll lead onwards, down and left back. On the way in the chosen sign becomes
//! the window.

use std::collections::HashMap;

use bmux_start_screen::{Card, Input, Outcome, SessionState, Spring, StartScreen};

use crate::kit::{Kit, Mark, Spot, WHITE, blink, mix, smooth};
use crate::stage::{Frame, Kind, Sky, Sprite};
use crate::{Gesture, Scene, Space, Tools};

const NIGHT: [f32; 4] = [0.0052, 0.0042, 0.0140, 1.0];
const HAZE: [f32; 4] = [0.13, 0.085, 0.36, 1.0];
const PINK: [f32; 3] = [1.0, 0.13, 0.46];
const NEON: [[f32; 3]; 4] = [
    PINK,
    [0.06, 0.74, 0.92],
    [1.0, 0.46, 0.13],
    [0.46, 0.24, 1.0],
];
/// A saved session's sign is off.
const OFF: [f32; 3] = [0.22, 0.27, 0.38];
const QUIET: [f32; 3] = [0.56, 0.59, 0.70];
const FAINT: [f32; 3] = [0.40, 0.42, 0.54];

/// How far the road lies below the eye, and one sign before the next, in heights of the window;
/// `night_city.wgsl` has the same road.
const ROAD: f32 = 0.47;
const APART: f32 = 1.45;

/// A sign on its way.
struct Sign {
    slot: Spring,
    here: f32,
}

pub struct NightCity {
    kit: Kit,
    dawn: f32,
    signs: HashMap<String, Sign>,
    /// How far down the street the eye is, in signs.
    way: Spring,
    /// On which side of the street the chosen one hangs.
    side: Spring,
    lean: [Spring; 2],
    peek: Spring,
    always: Spring,
    dive: Spring,
    scrolled: f32,
}

impl NightCity {
    pub fn new(short: bool) -> Self {
        Self {
            kit: Kit::default(),
            dawn: if short { 0.1 } else { 1.2 },
            signs: HashMap::new(),
            way: Spring::new(if short { -0.35 } else { -1.6 }, 0.75, 0.0),
            side: Spring::new(-1.0, 0.75, 0.0),
            lean: [Spring::new(0.0, 0.6, 0.0), Spring::new(0.0, 0.6, 0.0)],
            peek: Spring::new(0.0, 0.5, 0.05),
            always: Spring::new(0.0, 0.3, 0.2),
            dive: Spring::new(0.0, 0.62, 0.0),
            scrolled: 0.0,
        }
    }
}

/// Which side of the street sign `at` hangs on.
const fn side(at: usize) -> f32 {
    if at.is_multiple_of(2) { -1.0 } else { 1.0 }
}

/// How a tube comes on, `after` seconds from its first spark.
fn sparks(after: f32) -> f32 {
    let steady = smooth(0.42, 0.60, after);
    let spark = smooth(0.0, 0.03, after) * (1.0 - smooth(0.07, 0.12, after))
        + 0.6 * smooth(0.20, 0.23, after) * (1.0 - smooth(0.27, 0.34, after));
    steady.max(spark)
}

impl Scene for NightCity {
    fn gesture(&mut self, gesture: Gesture, screen: &mut StartScreen) -> Option<Outcome> {
        if self.dive.goal > 0.0 {
            return None;
        }
        let [width, height] = self.kit.space;
        let input = match gesture {
            Gesture::Up | Gesture::Right => Input::Next,
            Gesture::Down | Gesture::Left => Input::Previous,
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
            other => {
                if matches!(other, Gesture::Text(_) | Gesture::Backspace) {
                    // Every letter falls on the road as a drop.
                    #[allow(clippy::cast_precision_loss)] // a few letters
                    let along = screen.filter().chars().count() as f32 * 0.03;
                    self.kit.touch([width * (0.35 + along), height * 0.80], 1.4);
                }
                self.kit.input(other, screen)?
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
        self.kit.begin(seconds, space);
        let time = self.kit.time;
        let [width, height] = space.pixels();
        let unit = (height / 900.0).min(width / 900.0);
        let after = time - self.dawn;
        let aspect = width / height;
        // Beside each other where there is room, over each other where there is not.
        let roomy = smooth(0.9, 1.5, aspect);

        #[allow(clippy::cast_precision_loss)] // a few signs
        let goal = screen.selected() as f32;
        self.way.goal = goal;
        self.side.goal = side(screen.selected());
        self.peek.goal = f32::from(u8::from(screen.peeks()));
        self.always.goal = f32::from(u8::from(screen.always()));
        let from_middle = self
            .kit
            .pointer
            .map_or([0.0; 2], |[x, y]| [x / width - 0.5, y / height - 0.5]);
        for (spring, goal) in self.lean.iter_mut().zip(from_middle) {
            spring.goal = goal;
            spring.advance(seconds);
        }
        for spring in [
            &mut self.way,
            &mut self.side,
            &mut self.peek,
            &mut self.always,
            &mut self.dive,
        ] {
            spring.advance(seconds);
        }
        let dive = self.dive.value.clamp(0.0, 1.0);
        let peek = self.peek.value * (1.0 - dive);
        let stays = 1.0 - smooth(0.0, 0.45, dive);
        let quiet = stays * (1.0 - smooth(0.0, 0.7, peek));
        // The eye moves with the hand; what is near moves more.
        let eye = [self.lean[0].value * 0.10, self.lean[1].value * 0.045];

        let part = mix(0.62, 0.47, roomy);
        let hero = [width * part, height * part];
        let middle = -height * mix(0.10, 0.075, roomy);
        // The chosen one hangs a little to its side, so that one sees on down the street.
        let aside = width * 0.135 * roomy;

        let mut sprites = Vec::new();
        let cards: Vec<Card<'_>> = screen.cards().collect();
        let mut row = Vec::new();
        for (at, card) in cards.iter().enumerate() {
            let id = match card {
                Card::Session(session) => session.id.clone(),
                Card::Fresh => String::new(),
            };
            #[allow(clippy::cast_precision_loss)] // a few signs
            let place = at as f32;
            let sign = self.signs.entry(id.clone()).or_insert_with(|| Sign {
                slot: Spring::new(place, 0.6, 0.0),
                here: 0.0,
            });
            sign.slot.goal = place;
            sign.slot.advance(seconds);
            if after > 0.1 + place * 0.16 {
                sign.here += seconds;
            }
            row.push((at, *card, id, sign.slot.value - self.way.value, sign.here));
        }
        self.signs
            .retain(|id, _| row.iter().any(|(_, _, shown, ..)| shown == id));
        row.sort_by(|a, b| b.3.total_cmp(&a.3));

        for (at, card, _, offset, here) in row {
            // Signs one went past are behind the eye.
            let gone = smooth(-0.36, -0.10, offset);
            let seen = 1.0 - smooth(4.2, 5.4, offset);
            if gone * seen <= 0.0 {
                continue;
            }
            let chosen = at == screen.selected();
            let near = 1.0 - offset.abs().min(1.0);
            let near = near * near * (3.0 - 2.0 * near);
            let into = if chosen { dive } else { 0.0 };
            let look = if chosen { peek } else { 0.0 };
            let hangs = side(at);
            // Down the street signs hang at the towers, over one another's heads.
            #[allow(clippy::cast_precision_loss)] // a few signs
            let high = 0.045 * ((at * 7) % 3) as f32;
            let far_x = hangs * (height * 0.60).min(width * 0.48);
            let x = mix(far_x, hangs * aside, near);
            let y = mix(-height * (0.20 + high), middle, near);
            let z = -offset * APART * height;
            let smaller = mix(0.92, 1.0, near);
            let size = hero
                .map(|side| side * smaller * mix(mix(1.0, 1.0 / part, into), 0.86 / part, look));
            let still = (1.0 - into) * (1.0 - look);
            let mut sprite = Sprite::new(
                Kind::Card,
                [
                    (x - eye[0] * height) * still,
                    (y - eye[1] * height) * still,
                    z * still,
                ],
                size,
            );
            sprite.turn = [
                -hangs * mix(0.50, 0.10 * roomy, near) * still + self.lean[0].value * 0.08 * near,
                0.0,
            ];
            sprite.radius = 9.0 * unit * (1.0 - into);
            let (activity, running) = match card {
                Card::Session(session) => {
                    (session.activity, session.state == SessionState::Running)
                }
                Card::Fresh => (0.35, true),
            };
            let tone = if running { NEON[at % NEON.len()] } else { OFF };
            let power = sparks(here);
            // A busy one flickers now and then.
            let hum = 1.0 - 0.10 * activity * smooth(0.96, 1.0, (time * 2.1 + offset * 4.0).sin());
            let light = power * hum;
            let hover = if chosen {
                0.0
            } else {
                self.kit.over(Spot::Card(at)) * 0.35
            };
            sprite.opacity = gone * seen * if chosen { 1.0 } else { stays * (1.0 - peek) };
            sprite.brightness =
                mix(mix(0.72, 1.0, near) + hover, 1.0, into.max(look)) * mix(0.12, 1.0, light);
            sprite.color = [
                tone[0],
                tone[1],
                tone[2],
                (if running { 0.17 } else { 0.05 }) * light * still,
            ];
            sprite.spread = 130.0 * unit * still;
            sprite.more = [
                0.0,
                match card {
                    Card::Session(_) => 1.0,
                    Card::Fresh => 0.0,
                },
                0.35 * still,
                -5.0,
            ];
            if let Card::Session(session) = card {
                sprite.ink = Some(self.kit.picture(&tools, session));
            }

            // The road holds it upside down.
            let mut mirror = Sprite::new(
                Kind::Mirror,
                [
                    sprite.at[0],
                    2.0 * (ROAD - eye[1]) * height - sprite.at[1],
                    sprite.at[2],
                ],
                size,
            );
            mirror.turn = sprite.turn;
            mirror.spread = size[1] * 0.30;
            mirror.ink.clone_from(&sprite.ink);
            mirror.color = [tone[0], tone[1], tone[2], light];
            mirror.opacity = sprite.opacity * still * if running { 0.85 } else { 0.35 };
            sprites.push(mirror);

            // Its tube, a little before it.
            let frame = 15.0 * unit;
            let mut tube = Sprite::new(Kind::Pill, sprite.at, size.map(|side| side + frame * 2.0));
            tube.turn = sprite.turn;
            tube.radius = 18.0 * unit;
            tube.color = [tone[0], tone[1], tone[2], 0.0];
            let shine = if running { 2.6 } else { 0.55 };
            tube.more = [1.6 * unit, (shine + hover * 2.0) * light, 0.0, 0.0];
            tube.opacity = sprite.opacity * still;

            let depth = height * 1.7;
            let scale = depth / (depth - sprite.at[2]);
            self.kit.spots.push((
                Spot::Card(at),
                [
                    width / 2.0 + sprite.at[0] * scale,
                    height / 2.0 + sprite.at[1] * scale,
                    size[0] * scale * sprite.turn[0].cos(),
                    size[1] * scale,
                ],
            ));
            let (center, faces) = (sprite.at, sprite.turn);
            let opacity = sprite.opacity * (1.0 - into);
            sprites.extend([sprite, tube]);
            if matches!(card, Card::Fresh) {
                let mut cursor = Sprite::new(Kind::Pill, center, [24.0 * unit, 50.0 * unit]);
                cursor.turn = faces;
                cursor.radius = 3.0 * unit;
                cursor.color = [tone[0] * 2.4, tone[1] * 2.4, tone[2] * 2.4, 1.0];
                cursor.opacity = opacity * light * blink(time);
                sprites.push(cursor);
            }
        }

        // What the chosen one is, under its sign.
        let told = quiet * smooth(0.5, 1.0, after);
        let under = middle + hero[1] / 2.0 + 15.0 * unit;
        let center = self.side.value * aside;
        let tone = match screen.chosen() {
            Card::Session(session) if session.state == SessionState::Saved => [0.62, 0.72, 0.95],
            _ => NEON[screen.selected() % NEON.len()],
        };
        let (name, details, accept) = match screen.chosen() {
            Card::Session(session) => {
                let programs = session.programs().join(", ");
                let parts = [session.place.as_str(), &programs, &session.used];
                let parts: Vec<_> = parts.into_iter().filter(|part| !part.is_empty()).collect();
                (
                    session.name.clone(),
                    parts.join("   ·   "),
                    if session.state == SessionState::Running {
                        "Continue"
                    } else {
                        "Bring back"
                    },
                )
            }
            Card::Fresh => (
                "Something new".to_owned(),
                "An empty session, ready when you are".to_owned(),
                "Start fresh",
            ),
        };
        // It is dark enough there to read.
        let mut shade = Sprite::new(
            Kind::Shade,
            [center, under + 112.0 * unit, 0.0],
            [hero[0] * 0.62, 96.0 * unit],
        );
        shade.radius = 40.0 * unit;
        shade.spread = 150.0 * unit;
        shade.color = [0.0, 0.0, 0.0, 0.78];
        shade.opacity = told;
        sprites.push(shade);

        let title = (40.0 * unit, 500, 0.0);
        let at = [center, under + 62.0 * unit];
        let lit = tone.map(|part| mix(part, 1.0, 0.62) * 1.35);
        sprites.push(self.kit.words(&tools, &name, title, at, 0.5, lit, told));
        let at = [center, under + 95.0 * unit];
        let set = (15.0 * unit, 400, 0.0);
        sprites.push(self.kit.words(&tools, &details, set, at, 0.5, QUIET, told));

        // What Enter does: a small sign of its own.
        let low = under + 146.0 * unit;
        let over = self.kit.over(Spot::Accept);
        let words = self.kit.words(
            &tools,
            accept,
            (16.5 * unit, 600, 0.01),
            [center, low + 5.8 * unit],
            0.5,
            lit,
            told,
        );
        let size = [words.size[0] + 56.0 * unit, 46.0 * unit];
        let mut pill = Sprite::new(Kind::Pill, [center, low, 0.0], size);
        pill.radius = 10.0 * unit;
        pill.color = [
            tone[0] * (0.18 + 0.22 * over),
            tone[1] * (0.18 + 0.22 * over),
            tone[2] * (0.18 + 0.22 * over),
            0.85,
        ];
        pill.more = [1.3 * unit, 13.0, 0.0, 0.0];
        pill.opacity = told;
        let mut glow = Sprite::new(Kind::Glow, pill.at, [size[0], size[1] * 1.4]);
        glow.color = [tone[0], tone[1], tone[2], 1.0];
        glow.spread = 50.0 * unit;
        glow.opacity = told * (0.10 + 0.10 * over);
        sprites.extend([glow, pill, words]);
        self.kit.spots.push((
            Spot::Accept,
            [width / 2.0 + center, height / 2.0 + low, size[0], size[1]],
        ));

        // Whether to do so always.
        let y = low + 47.0 * unit;
        let on = self.always.value;
        let words = self.kit.words(
            &tools,
            "Always do this",
            (13.5 * unit, 400, 0.0),
            [center + 14.0 * unit, y + 4.7 * unit],
            0.5,
            [
                mix(QUIET[0], WHITE[0], on),
                mix(QUIET[1], WHITE[1], on),
                mix(QUIET[2], WHITE[2], on),
            ],
            told,
        );
        let left = words.at[0] - words.size[0] / 2.0 - 10.0 * unit;
        let square = 15.0 * unit;
        let mut frame = Sprite::new(Kind::Pill, [left, y, 0.0], [square; 2]);
        frame.radius = 4.0 * unit;
        frame.color = [
            mix(QUIET[0] * 0.5, tone[0], on),
            mix(QUIET[1] * 0.5, tone[1], on),
            mix(QUIET[2] * 0.5, tone[2], on),
            0.06,
        ];
        frame.more = [1.0 * unit, mix(1.6, 3.0, on), 0.0, 0.0];
        frame.opacity = told;
        let mut light = Sprite::new(Kind::Pill, frame.at, [square * 0.5 * on; 2]);
        light.radius = 2.0 * unit;
        light.color = [tone[0] * 2.4, tone[1] * 2.4, tone[2] * 2.4, 1.0];
        light.opacity = told * on.clamp(0.0, 1.0);
        self.kit.spots.push((
            Spot::Always,
            [
                width / 2.0 + f32::midpoint(left, words.at[0]),
                height / 2.0 + y,
                words.size[0] + 50.0 * unit,
                32.0 * unit,
            ],
        ));
        sprites.extend([frame, light, words]);

        // What else there is.
        let hints = if let Some(notice) = screen.notice() {
            notice
        } else if screen.filter().is_empty() {
            "↑ ↓  along the street      type  to find      space  look closer      tab  another scene"
        } else {
            "esc  show all      enter  open"
        };
        let at = [0.0, height * 0.5 - 22.0 * unit];
        let color = if screen.notice().is_some() {
            NEON[2]
        } else {
            FAINT
        };
        let set = (12.5 * unit, 400, 0.01);
        sprites.push(self.kit.words(&tools, hints, set, at, 0.5, color, told));

        if !screen.filter().is_empty() {
            let text = screen.filter().to_owned();
            let at = [0.0, -height * 0.5 + 104.0 * unit];
            let set = (24.0 * unit, 500, 0.0);
            let words = self.kit.words(&tools, &text, set, at, 0.5, WHITE, quiet);
            let mut cursor = Sprite::new(
                Kind::Pill,
                [
                    words.at[0] + words.size[0] / 2.0 + 2.0 * unit,
                    at[1] - 8.0 * unit,
                    0.0,
                ],
                [2.5 * unit, 26.0 * unit],
            );
            cursor.color = [PINK[0] * 2.4, PINK[1] * 2.4, PINK[2] * 2.4, 1.0];
            cursor.opacity = quiet;
            sprites.extend([words, cursor]);
        }

        // The name, a sign of its own over the street.
        let tall = 29.0 * unit;
        let power = sparks(after - 0.15);
        let (name, _) = self.kit.mark(
            &tools,
            &Mark {
                middle: 0.0,
                top: -height * 0.5 + 40.0 * unit,
                tall,
                shrink: 1.0,
                written: 1.0,
                heat: 0.0,
                cursor: 0.0,
                opacity: quiet * power,
                lit: blink(time),
            },
        );
        let mut halo = Sprite::new(
            Kind::Glow,
            [0.0, -height * 0.5 + 54.0 * unit, 0.0],
            [190.0 * unit, 40.0 * unit],
        );
        halo.color = [PINK[0], PINK[1], PINK[2], 1.0];
        halo.spread = 60.0 * unit;
        halo.opacity = 0.16 * quiet * power;
        sprites.push(halo);
        let cursor = name.len() - 1;
        for (at, mut sprite) in name.into_iter().enumerate() {
            let hue = if at == cursor { NEON[1] } else { PINK };
            let white = if at == cursor { 0.1 } else { 0.35 };
            let [r, g, b] = hue.map(|part| mix(part, 1.0, white) * 2.0);
            sprite.color = [r, g, b, 1.0];
            sprite.brightness = 1.0;
            sprites.push(sprite);
        }

        let mut rain = Sprite::new(Kind::Rain, [0.0; 3], [width, height]);
        rain.opacity = stays * smooth(0.0, 1.0, after) * 0.8;
        sprites.push(rain);

        let frame = Frame {
            size: [width, height],
            pointer: self.kit.pointer.unwrap_or([-width, -height]),
            light: [width / 2.0 + center, height / 2.0 + middle],
            time,
            dawn: smooth(-0.1, 1.3, after),
            warmth: 0.0,
            dive,
            perspective: height * 1.7,
            seed: 0.0,
            night: NIGHT,
            low: HAZE,
            high: HAZE,
            warm: [0.55, 0.70, 0.95, 1.0],
            view: [
                eye[0],
                eye[1],
                // Never at the street's beginning.
                (self.way.value + 6.0) * APART,
                (0.5 * aspect * 1.12).clamp(0.62, 0.98),
            ],
            push: [0.0; 2],
            tube: [0.0; 2],
            touches: self.kit.touches(),
        };
        (frame, sprites)
    }

    fn spots(&self) -> &[(Spot, [f32; 4])] {
        &self.kit.spots
    }

    fn sky(&self) -> Sky {
        Sky::NightCity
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
