//! Out between the stars, every session is a world with a face of its own, always the same one.
//! Where much goes on its night side is full of lights; a saved one sleeps in the dark. A new
//! session is a star being born.
//!
//! One flies from world to world: ahead with right, down or a scroll, back with left or up. The
//! words stand to the left, as large and quiet as the place.

use std::collections::HashMap;

use bmux_start_screen::{Card, Input, Outcome, SessionState, Spring, StartScreen};

use crate::kit::{Kit, Mark, Spot, WARM, WHITE, blink, foot, mix, smooth};
use crate::overview::front;
use crate::stage::{Frame, Kind, Sky, Sprite};
use crate::{Gesture, Scene, Space, Tools};

const NIGHT: [f32; 4] = [0.0016, 0.0020, 0.0046, 1.0];
const LOW: [f32; 4] = [0.26, 0.050, 0.17, 1.0];
const HIGH: [f32; 4] = [0.035, 0.085, 0.30, 1.0];
const QUIET: [f32; 3] = [0.42, 0.48, 0.56];
const FAINT: [f32; 3] = [0.24, 0.28, 0.34];
/// What somebody has to be told.
const NOTICE: [f32; 3] = [WARM[0], WARM[1], WARM[2]];

/// A world on its way.
struct Place {
    slot: Spring,
    here: Spring,
}

pub struct DeepSpace {
    kit: Kit,
    /// When the name is written and the flight begins.
    dawn: f32,
    places: HashMap<String, Place>,
    risen: Spring,
    /// Where along the worlds one is, and how fast one flies.
    flight: Spring,
    rush: Spring,
    lean: [Spring; 2],
    peek: Spring,
    always: Spring,
    dive: Spring,
    /// Words come in anew at every world.
    told: f32,
    told_of: String,
    scrolled: f32,
}

impl DeepSpace {
    pub fn new(short: bool) -> Self {
        Self {
            kit: Kit::default(),
            dawn: if short { 0.0 } else { 1.45 },
            places: HashMap::new(),
            risen: Spring::new(0.0, 0.9, 0.0),
            flight: Spring::new(-1.0, 1.15, 0.0),
            rush: Spring::new(0.0, 0.35, 0.0),
            lean: [Spring::new(0.0, 0.7, 0.0), Spring::new(0.0, 0.7, 0.0)],
            peek: Spring::new(0.0, 0.5, 0.08),
            always: Spring::new(0.0, 0.3, 0.2),
            dive: Spring::new(0.0, 0.8, 0.0),
            told: 0.0,
            told_of: String::new(),
            scrolled: 0.0,
        }
    }
}

/// A number from 0 to 1 that is always the same for `name`.
fn face(name: &str) -> f32 {
    // FNV-1a, which spreads short names well enough.
    let hash = name.bytes().fold(0x811c_9dc5_u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    });
    #[allow(clippy::cast_precision_loss)] // only its upper bits matter
    let part = (hash >> 12) as f32 / (1_u32 << 20) as f32;
    part
}

/// Where a world is, `offset` places ahead: right of, below and before the eye.
fn stand(offset: f32, face: f32) -> [f32; 3] {
    let far = offset.abs();
    let first = smooth(0.0, 1.0, far);
    let more = (far - 1.0).max(0.0);
    let aside = face * 2.0 - 1.0;
    if offset >= 0.0 {
        // Ahead: small, up in the distance.
        [
            0.86 - first * (2.7 - aside * 0.3) + more * 3.6,
            0.02 - first * (2.75 + aside * 0.2) + more * 0.1,
            -2.55 - first * 7.2 - more * 7.0,
        ]
    } else {
        // Behind: it goes by, close, to the lower left.
        [
            0.86 - first * 4.6 - more * 5.0,
            0.02 + first * 2.9 + more * 3.0,
            -2.55 - first * 2.6 - more * 2.0,
        ]
    }
}

impl Scene for DeepSpace {
    fn gesture(&mut self, gesture: Gesture, screen: &mut StartScreen) -> Option<Outcome> {
        if self.dive.goal > 0.0 {
            return None;
        }
        let [width, height] = self.kit.space;
        let input = match gesture {
            Gesture::Left | Gesture::Up => Input::Previous,
            Gesture::Right | Gesture::Down => Input::Next,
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
                    self.kit.touch([width * 0.12, height * 0.30], 0.8);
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
        let [width, height] = self.kit.space;
        let unit = (height / 900.0).min(width / 860.0);
        // In a tall window the worlds are above and the words below them.
        let tall = 1.0 - smooth(0.95, 1.35, width / height);
        let after = time - self.dawn;
        #[allow(clippy::cast_precision_loss)] // a few worlds
        let selected = screen.selected() as f32;

        if after > 0.0 {
            self.risen.goal = 1.0;
            self.flight.goal = selected;
        }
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
        let was = self.flight.value;
        for spring in [
            &mut self.risen,
            &mut self.flight,
            &mut self.peek,
            &mut self.always,
            &mut self.dive,
        ] {
            spring.advance(seconds);
        }
        if seconds > 0.0 {
            self.rush.goal = ((self.flight.value - was) / seconds).clamp(-3.0, 3.0);
        }
        self.rush.advance(seconds);
        let dive = self.dive.value.clamp(0.0, 1.0);
        let peek = self.peek.value * (1.0 - dive);
        let stays = 1.0 - smooth(0.0, 0.4, dive);
        let quiet = stays * (1.0 - smooth(0.0, 0.7, peek));
        let risen = self.risen.value;
        let [aside, down] = [self.lean[0].value, self.lean[1].value];

        let mut sprites = Vec::new();

        // Worlds, the furthest first.
        let zoom = mix(height * 1.22, width * 1.25, tall);
        let origin = [-width * 0.12 * tall, -height * 0.17 * tall];
        let mut seen = Vec::new();
        for (at, card) in screen.cards().enumerate() {
            let id = match card {
                Card::Session(session) => session.id.clone(),
                Card::Fresh => String::new(),
            };
            #[allow(clippy::cast_precision_loss)] // a few worlds
            let slot = at as f32;
            let place = self.places.entry(id.clone()).or_insert_with(|| Place {
                slot: Spring::new(slot, 0.9, 0.0),
                here: Spring::new(0.0, 0.6, 0.0),
            });
            place.slot.goal = slot;
            place.here.goal = 1.0;
            place.slot.advance(seconds);
            place.here.advance(seconds);
            seen.push((
                at,
                card,
                place.slot.value - self.flight.value,
                place.here.value,
                id,
            ));
        }
        self.places
            .retain(|id, _| seen.iter().any(|(.., shown)| shown == id));
        seen.sort_by(|a, b| b.2.abs().total_cmp(&a.2.abs()));
        let mut lamp = [0.0; 2];
        for (at, card, offset, here, id) in seen {
            let which = face(&id);
            let [x, y, z] = stand(offset, which);
            // The nearer, the more it moves as one leans over.
            let z = z + dive * 2.0;
            let x = x - aside * 0.16 - dive * 0.5;
            let y = y - down * 0.10;
            let away = (-z).max(0.2);
            let middle = [
                origin[0] * (1.0 - dive) + x / away * zoom,
                origin[1] * (1.0 - dive)
                    + y / away * zoom
                    + height * 0.10 * tall * offset.clamp(0.0, 1.0),
                0.0,
            ];
            let radius = zoom / away;
            let near = 1.0 - offset.abs().min(1.0);
            if at == screen.selected() {
                lamp = [middle[0], middle[1]];
            }
            let mut world = match card {
                Card::Session(session) => {
                    let awake = session.state == SessionState::Running;
                    let mut world = Sprite::new(Kind::World, middle, [radius * 2.0; 2]);
                    world.spread = radius * 1.45;
                    world.more = [
                        which,
                        session.activity,
                        f32::from(u8::from(awake)),
                        time * 0.022 + which * 6.0 + offset * 0.25,
                    ];
                    world
                }
                Card::Fresh => {
                    let mut star = Sprite::new(Kind::Newborn, middle, [radius * 1.5; 2]);
                    star.spread = radius * 1.0;
                    star
                }
            };
            let over = self.kit.over(Spot::Card(at)) * (1.0 - near);
            world.brightness = mix(0.62, 1.0, near) + over * 0.5;
            world.opacity = here * smooth(0.0, 0.5, after) * (1.0 - smooth(3.2, 4.2, offset.abs()));
            world.opacity *= 1.0 - smooth(0.55, 0.95, dive);
            sprites.push(world);
            let area = [
                width / 2.0 + middle[0],
                height / 2.0 + middle[1],
                radius * 2.2,
                radius * 2.2,
            ];
            self.kit.spots.push((Spot::Card(at), area));
            // The names of those one could fly to.
            let told = quiet * (1.0 - near) * smooth(0.6, 1.4, after) * mix(0.55, 1.0, over);
            if offset > 0.0 && offset < 3.5 && told > 0.01 {
                let name = match card {
                    Card::Session(session) => session.name.as_str(),
                    Card::Fresh => "Start fresh",
                };
                let under = [middle[0], middle[1] + radius * 1.25 + 22.0 * unit];
                let set = (14.0 * unit, 500, 0.02);
                let fade = told * (1.0 - smooth(1.5, 3.5, offset));
                sprites.push(self.kit.words(&tools, name, set, under, 0.5, QUIET, fade));
            }
        }

        // The window onto the chosen session, before its world.
        if let Card::Session(session) = screen.chosen() {
            let settled = 1.0 - smooth(0.05, 0.45, (self.flight.value - selected).abs());
            let there = (settled * smooth(0.5, 1.2, after)).max(dive).max(peek);
            let part = mix(0.31, 0.36, tall);
            let rest = [
                width * mix(0.300, 0.23, tall),
                height * mix(0.235, -0.03, tall),
            ];
            let grown = mix(mix(part, 1.0, dive), 0.82, peek);
            let at = [
                mix(mix(rest[0], 0.0, dive), 0.0, peek) - aside * 26.0 * unit * (1.0 - dive),
                mix(mix(rest[1], 0.0, dive), 0.0, peek) - down * 18.0 * unit * (1.0 - dive),
                (1.0 - there) * -height * 0.3,
            ];
            let mut pane = Sprite::new(Kind::Card, at, [width * grown, height * grown]);
            let still = (1.0 - dive) * (1.0 - peek);
            pane.turn = [(-0.30 + aside * 0.25) * still, (0.05 - down * 0.18) * still];
            pane.radius = 14.0 * unit * (1.0 - dive);
            pane.opacity = there;
            let running = session.state == SessionState::Running;
            pane.color = if running {
                [WARM[0], WARM[1], WARM[2], 0.10 * still]
            } else {
                [0.2, 0.4, 0.7, 0.08 * still]
            };
            pane.spread = 70.0 * unit;
            pane.more = [f32::from(u8::from(running)) * 0.7, 1.0, 1.0 - dive, -5.0];
            let shown = tools.studio.borrow_mut().picture(session);
            pane.more[1] = shown.as_ref().map_or(0.0, |(_, there)| *there);
            pane.ink = shown.map(|(ink, _)| ink);
            pane.seen = mix(1.0, front(session), dive);
            let mut shade =
                Sprite::new(Kind::Shade, [at[0], at[1] + 18.0 * unit, at[2]], pane.size);
            shade.turn = pane.turn;
            shade.radius = pane.radius;
            shade.spread = 60.0 * unit;
            shade.color = [0.0, 0.0, 0.0, 0.5 * still];
            shade.opacity = there;
            sprites.push(shade);
            if still > 0.5 {
                let area = [
                    width / 2.0 + at[0],
                    height / 2.0 + at[1],
                    pane.size[0] * 0.95,
                    pane.size[1],
                ];
                self.kit.spots.push((Spot::Card(screen.selected()), area));
            }
            sprites.push(pane);
        }

        // What it is. The words of a new place come one line after another.
        let words = screen.told();
        let (state, id) = match screen.chosen() {
            Card::Session(session) if session.state == SessionState::Running => {
                ("RUNNING", session.id.as_str())
            }
            Card::Session(session) => ("ASLEEP", session.id.as_str()),
            Card::Fresh => ("NOT YET NAMED", ""),
        };
        if self.told_of == id {
            self.told += seconds * f32::from(u8::from(after > 0.55));
        } else {
            id.clone_into(&mut self.told_of);
            self.told = 0.0;
        }
        let used = if words.used.is_empty() {
            state.to_owned()
        } else {
            format!("{state}   ·   {}", words.used.to_uppercase())
        };
        // They keep clear of the world beside them.
        let room = width * mix(0.36, 0.84, tall);
        let details = lines(&words.details, room / (16.5 * unit * LETTER));
        let title = 76.0 * unit;
        let title = title.min(room / (count(&words.title) * LETTER));
        let told = self.told;
        let line = |after: f32| smooth(after, after + 0.45, told) * quiet;
        let left = -width * 0.5 + width * 0.075;
        let slide = |after: f32| left - (1.0 - smooth(after, after + 0.6, told)) * 26.0 * unit;
        let top = height * mix(-0.075, 0.24, tall);
        let tint = match screen.chosen() {
            Card::Session(session) if session.state == SessionState::Saved => [0.34, 0.52, 0.78],
            _ => [0.95, 0.52, 0.22],
        };
        sprites.push(self.kit.words(
            &tools,
            &used,
            (13.0 * unit, 600, 0.16),
            [slide(0.0), top],
            0.0,
            tint,
            line(0.0),
        ));
        sprites.push(self.kit.words(
            &tools,
            &words.title,
            (title, 300, -0.02),
            [slide(0.06) - 4.0 * unit, top + 78.0 * unit],
            0.0,
            WHITE,
            line(0.06),
        ));
        let row = 25.0 * unit;
        let mut under = top + 118.0 * unit;
        for details in &details {
            sprites.push(self.kit.words(
                &tools,
                details,
                (16.5 * unit, 400, 0.0),
                [slide(0.12), under],
                0.0,
                QUIET,
                line(0.12),
            ));
            under += row;
        }

        // What Enter does: a line that fills with light as the pointer comes.
        let y = under.max(top + 118.0 * unit + row) + 45.0 * unit;
        let over = self.kit.over(Spot::Accept);
        let words = self.kit.words(
            &tools,
            words.accept,
            (16.0 * unit, 600, 0.01),
            [slide(0.18) + 28.0 * unit, y + 5.5 * unit],
            0.0,
            [
                mix(0.98, 0.06, over),
                mix(0.66, 0.02, over),
                mix(0.36, 0.004, over),
            ],
            line(0.18),
        );
        let size = [words.size[0] + 44.0 * unit, 48.0 * unit];
        let middle = [slide(0.18) + size[0] / 2.0, y];
        let mut pill = Sprite::new(Kind::Pill, [middle[0], y, 0.0], size);
        pill.radius = size[1] / 2.0;
        pill.color = [0.95, 0.48, 0.17, mix(0.10, 1.0, over)];
        pill.more = [1.0 * unit, 0.75, 0.0, 0.0];
        pill.opacity = line(0.18);
        sprites.push(pill);
        sprites.push(words);
        let area = [width / 2.0 + middle[0], height / 2.0 + y, size[0], size[1]];
        self.kit.spots.push((Spot::Accept, area));

        // Whether to do so always: a moon in its orbit, dark or lit.
        let on = self.always.value;
        let from = slide(0.24) + size[0] + 30.0 * unit;
        let mut orbit = Sprite::new(Kind::Pill, [from, y, 0.0], [18.0 * unit; 2]);
        orbit.radius = 9.0 * unit;
        orbit.color = [0.95, 0.50, 0.18, mix(0.0, 0.25, on)];
        orbit.more = [0.75 * unit, mix(0.45, 1.0, on), 0.0, 0.0];
        orbit.opacity = line(0.24);
        sprites.push(orbit);
        let mut moon = Sprite::new(Kind::Pill, [from, y, 0.0], [mix(5.0, 9.0, on) * unit; 2]);
        moon.radius = moon.size[0] / 2.0;
        let shine = mix(1.0, 2.2, on);
        moon.color = [
            mix(QUIET[0], 1.0 * shine, on),
            mix(QUIET[1], 0.50 * shine, on),
            mix(QUIET[2], 0.17 * shine, on),
            1.0,
        ];
        moon.opacity = line(0.24);
        sprites.push(moon);
        let color = [0, 1, 2].map(|at| mix(QUIET[at], WHITE[at], on));
        let words = self.kit.words(
            &tools,
            "Always do this",
            (14.0 * unit, 500, 0.0),
            [from + 20.0 * unit, y + 5.0 * unit],
            0.0,
            color,
            line(0.24),
        );
        let wide = words.size[0] + 50.0 * unit;
        let area = [
            width / 2.0 + from + wide / 2.0 - 20.0 * unit,
            height / 2.0 + y,
            wide,
            36.0 * unit,
        ];
        self.kit.spots.push((Spot::Always, area));
        sprites.push(words);

        let hints = foot(screen, ("← →", "fly"));
        let at = [left, height * 0.5 - 40.0 * unit];
        let set = (12.5 * unit, 500, 0.01);
        let shown = quiet * smooth(0.9, 1.6, after);
        let color = if screen.notice().is_some() {
            NOTICE
        } else {
            FAINT
        };
        let hint = self.kit.words(&tools, &hints, set, at, 0.0, color, shown);
        sprites.push(hint);
        if !screen.filter().is_empty() {
            let at = [left, -height * 0.5 + 150.0 * unit];
            let set = (26.0 * unit, 500, 0.0);
            let found = self
                .kit
                .words(&tools, screen.filter(), set, at, 0.0, WHITE, quiet);
            let end = [
                found.at[0] + found.size[0] / 2.0 + 1.0 * unit,
                at[1] - 8.0 * unit,
                0.0,
            ];
            let mut cursor = Sprite::new(Kind::Pill, end, [2.5 * unit, 28.0 * unit]);
            cursor.radius = unit;
            cursor.color = [WARM[0] * 1.6, WARM[1] * 1.6, WARM[2] * 1.6, 1.0];
            cursor.opacity = quiet;
            sprites.push(found);
            sprites.push(cursor);
        }

        // The name, and the cursor it comes out of: the first star.
        let letters = (height * 0.085).min(width * 0.06);
        let shrink = mix(1.0, 0.24, risen);
        let small = letters * shrink;
        let born = smooth(0.0, 0.32, time);
        let half = small * 3.74;
        let (name, cursor) = self.kit.mark(
            &tools,
            &Mark {
                middle: mix(0.0, left + half, risen),
                top: mix(-small * 0.5, -height * 0.5 + 54.0 * unit, risen),
                tall: letters,
                shrink,
                written: smooth(0.42, 1.18, time / (self.dawn / 1.45).max(0.4)),
                heat: 1.0 - smooth(0.0, 0.9, (after + 0.35).max(0.0)),
                cursor: mix(4.5, 1.7, risen),
                opacity: quiet,
                lit: born * if after > 1.5 { blink(time) } else { 1.0 },
            },
        );
        let mut halo = Sprite::new(Kind::Glow, [cursor[0], cursor[1], 0.0], [small; 2]);
        halo.spread = small * 3.0;
        halo.color = [0.85, 0.62, 0.52, 1.0];
        halo.opacity = 0.30 * born * stays * (1.0 - risen);
        sprites.push(halo);
        sprites.extend(name);

        let from = [
            mix(cursor[0], lamp[0], risen),
            mix(cursor[1], lamp[1], risen),
        ];
        let frame = Frame {
            size: [width, height],
            pointer: self.kit.pointer.unwrap_or([-width * 4.0, -height * 4.0]),
            light: [width / 2.0 + from[0], height / 2.0 + from[1]],
            time,
            dawn: smooth(-0.2, 1.8, after),
            warmth: born,
            dive,
            perspective: height * 1.7,
            seed: 0.0,
            night: NIGHT,
            low: LOW,
            high: HIGH,
            warm: WARM,
            view: [
                self.flight.value * 1.4 + aside * 0.35,
                -self.flight.value * 0.55 + down * 0.25,
                0.0,
                quiet,
            ],
            push: [self.rush.value * 0.9, -self.rush.value * 0.35],
            tube: [0.0; 2],
            touches: self.kit.touches(),
        };
        (frame, sprites)
    }

    fn sky(&self) -> Sky {
        Sky::DeepSpace
    }

    fn spots(&self) -> &[(Spot, [f32; 4])] {
        &self.kit.spots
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

/// How wide a letter is on average, in parts of its size.
const LETTER: f32 = 0.52;

#[allow(clippy::cast_precision_loss)] // a line of text
fn count(text: &str) -> f32 {
    text.chars().count().max(1) as f32
}

/// `parts` in as many lines as they need, each of about `room` letters.
fn lines(parts: &[String], room: f32) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for part in parts {
        match lines.last_mut() {
            Some(line) if count(line) + count(part) + 7.0 <= room => {
                line.push_str("   ·   ");
                line.push_str(part);
            }
            _ => lines.push(part.clone()),
        }
    }
    lines
}
