//! The window is an old amber monitor. It warms up, and the sessions stand in a list on its glass,
//! with the chosen one received beside it.
//!
//! Up and down go through the list, and a scroll does. The picture is tuned to another channel
//! then: it slips, snows and catches itself. On the way in the housing leaves, the lines fade, and
//! the picture gets its colours.

use bmux_start_screen::{Card, Input, Outcome, SessionState, Spring, StartScreen};

use crate::kit::{Kit, Mark, Spot, blink, mix, smooth};
use crate::stage::{Frame, Kind, Sky, Sprite};
use crate::{Gesture, Scene, Space, Tools};

/// The glass, the beam and what glows most.
const DARK: [f32; 4] = [0.0105, 0.0052, 0.0016, 1.0];
const BEAM: [f32; 4] = [1.0, 0.43, 0.075, 1.0];
const BRIGHT: [f32; 3] = [1.25, 0.60, 0.15];
const PLAIN: [f32; 3] = [0.74, 0.315, 0.058];
const FAINT: [f32; 3] = [0.40, 0.165, 0.030];
/// Letters in a lit bar.
const CUT: [f32; 3] = [0.030, 0.011, 0.002];

/// How wide a letter of a terminal is, in parts of its size.
const LETTER: f32 = 0.6;

pub struct RetroGlass {
    kit: Kit,
    /// How long it takes to warm up.
    warms: f32,
    /// Which row is lit, and which one is the first in sight.
    bar: Spring,
    first: Spring,
    /// How badly the picture is received.
    bad: Spring,
    peek: Spring,
    dive: Spring,
    /// Seconds since another session was chosen, and which one that is.
    since: f32,
    chosen: Option<String>,
    scrolled: f32,
}

impl RetroGlass {
    pub fn new(short: bool) -> Self {
        let mut bad = Spring::new(1.0, 0.42, 0.0);
        bad.goal = 0.0;
        Self {
            kit: Kit::default(),
            warms: if short { 0.55 } else { 1.5 },
            bar: Spring::new(0.0, 0.26, 0.0),
            first: Spring::new(0.0, 0.35, 0.0),
            bad,
            peek: Spring::new(0.0, 0.45, 0.05),
            dive: Spring::new(0.0, 0.62, 0.0),
            since: 0.0,
            chosen: None,
            scrolled: 0.0,
        }
    }
}

/// Where the glass shows what is at `at` in the window; `monitor` in `finish.wgsl` bends it so.
fn on_glass(at: [f32; 2], [width, height]: [f32; 2]) -> [f32; 2] {
    let border = width.min(height) * 0.040;
    let [x, y] = [
        (at[0] - width / 2.0) / (width / 2.0 - border),
        (at[1] - height / 2.0) / (height / 2.0 - border),
    ];
    [
        (0.030 * y * y + 1.0) * x * width / 2.0 + width / 2.0,
        (0.042 * x * x + 1.0) * y * height / 2.0 + height / 2.0,
    ]
}

/// `text`, no longer than `letters`.
fn cut(text: &str, letters: usize) -> String {
    if text.chars().count() <= letters {
        return text.to_owned();
    }
    let mut short: String = text.chars().take(letters.saturating_sub(1)).collect();
    short.push('…');
    short
}

/// How many letters of `pixels` fit into `width`.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // a line of letters
fn letters(width: f32, pixels: f32) -> usize {
    // Letters are never smaller than eight pixels, and set in whole ones.
    (width / (pixels.max(8.0).round() * LETTER)).max(1.0) as usize
}

impl Scene for RetroGlass {
    fn gesture(&mut self, gesture: Gesture, screen: &mut StartScreen) -> Option<Outcome> {
        if self.dive.goal > 0.0 {
            return None;
        }
        let input = match gesture {
            Gesture::Up | Gesture::Left => Input::Previous,
            Gesture::Down | Gesture::Right => Input::Next,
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
            Gesture::Moved(to) => {
                let to = on_glass(to, self.kit.space);
                return self
                    .kit
                    .input(Gesture::Moved(to), screen)
                    .and_then(|input| screen.handle(input));
            }
            other => {
                if matches!(other, Gesture::Text(_) | Gesture::Backspace) {
                    // Every letter shakes the signal a little.
                    self.bad.value = self.bad.value.max(0.12);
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
        // The list stands beside the picture, or below it where there is no room.
        let beside = width > height * 1.12;
        let unit = (height / if beside { 800.0 } else { 1050.0 })
            .min(width / if beside { 1180.0 } else { 700.0 });
        let warm = (time / self.warms).min(1.0);
        let shown = smooth(0.62, 1.0, warm);

        let chosen = match screen.chosen() {
            Card::Session(session) => session.id.clone(),
            Card::Fresh => String::new(),
        };
        if self.chosen.as_ref() != Some(&chosen) {
            if self.chosen.is_some() {
                self.bad.value = 1.0;
            }
            self.chosen = Some(chosen);
            self.since = 0.0;
        }
        self.since += seconds;
        self.peek.goal = f32::from(u8::from(screen.peeks()));
        for spring in [&mut self.peek, &mut self.dive] {
            spring.advance(seconds);
        }
        if warm > 0.6 {
            self.bad.advance(seconds);
        }
        let dive = self.dive.value.clamp(0.0, 1.0);
        let peek = self.peek.value * (1.0 - dive);
        let stays = 1.0 - smooth(0.0, 0.4, dive);
        let told = shown * stays * (1.0 - smooth(0.0, 0.7, peek));
        let bad = self.bad.value.clamp(0.0, 1.0);

        // The parts of the glass, from its middle.
        let margin = width.min(height) * 0.052 + 26.0 * unit;
        let (left, right) = (margin - width / 2.0, width / 2.0 - margin);
        let (top, bottom) = (margin - height / 2.0, height / 2.0 - margin);
        let aspect = height / width;
        let name_at = top + 34.0 * unit;
        let (list, picture, picture_top) = if beside {
            let wide = ((right - left) * 0.60).min((bottom - top - 196.0 * unit) / aspect);
            let list = [left, name_at + 62.0 * unit, right - wide - 54.0 * unit];
            (list, [wide, wide * aspect], top)
        } else {
            let above = name_at + 48.0 * unit;
            let wide = (right - left).min((bottom - above) * 0.46 / aspect);
            let size = [wide, wide * aspect];
            ([left, above + size[1] + 176.0 * unit, right], size, above)
        };
        let picture_left = if beside {
            right - picture[0]
        } else {
            -picture[0] / 2.0
        };

        let mut sprites = Vec::new();

        // The name, with its cursor.
        let tall = 27.0 * unit;
        let (name, _) = self.kit.mark(
            &tools,
            &Mark {
                middle: left + 3.5 * tall,
                top: name_at - tall,
                tall,
                shrink: 1.0,
                written: smooth(0.75, 1.0, warm),
                heat: 0.0,
                cursor: 1.5,
                opacity: told,
                lit: blink(time),
            },
        );
        for mut sprite in name {
            sprite.color = [BRIGHT[0], BRIGHT[1], BRIGHT[2], 1.0];
            sprites.push(sprite);
        }

        // The list.
        let cards: Vec<Card<'_>> = screen.cards().collect();
        let size = 17.0 * unit;
        let step = 34.0 * unit;
        let foot = bottom - 46.0 * unit;
        #[allow(clippy::cast_precision_loss)] // a few cards
        let (count, selected) = (cards.len() as f32, screen.selected() as f32);
        let fit = ((foot - list[1]) / step).floor().max(1.0);
        // Only as far as it must, so that rows mostly stay where they are.
        let last = (count - fit).max(0.0);
        self.first.goal = self
            .first
            .goal
            .clamp(selected + 1.0 - fit, selected)
            .clamp(0.0, last);
        self.first.advance(seconds);
        if self.kit.time <= seconds {
            self.bar.value = selected;
        }
        self.bar.goal = selected;
        self.bar.advance(seconds);
        let row = |at: f32| (at - self.first.value).mul_add(step, list[1]) + step / 2.0;
        let wide = list[2] - list[0];
        let lit = Sprite {
            color: [BEAM[0], BEAM[1], BEAM[2], 1.0],
            radius: 3.0 * unit,
            opacity: told * 0.93,
            ..Sprite::new(
                Kind::Pill,
                [f32::midpoint(list[0], list[2]), row(self.bar.value), 0.0],
                [wide, step * 0.90],
            )
        };
        let mut glow = Sprite::new(Kind::Glow, lit.at, [wide, step]);
        glow.color = BEAM;
        glow.spread = step * 1.2;
        glow.opacity = told * 0.07;
        sprites.extend([glow, lit]);
        let pad = 12.0 * unit;
        for (at, card) in cards.iter().enumerate() {
            #[allow(clippy::cast_precision_loss)] // a few cards
            let place = at as f32;
            let y = row(place);
            // Rows come in one after the other, and go at the ends of the list.
            let from_end = (place - self.first.value + 1.0).min(self.first.value + fit - place);
            let here = told
                * smooth(0.0, 1.0, from_end)
                * smooth(0.0, 0.12, time - self.warms * 0.8 - place * 0.045);
            if here <= 0.0 {
                continue;
            }
            let on_bar = 1.0 - (self.bar.value - place).abs().min(1.0);
            let hover = self.kit.over(Spot::Card(at));
            let ink = |plain: [f32; 3]| {
                if on_bar > 0.5 {
                    CUT
                } else {
                    plain.map(|part| part * (1.0 + 0.55 * hover))
                }
            };
            let baseline = y + size * 0.35;
            let (title, more, running) = match card {
                Card::Session(session) => (
                    session.name.as_str(),
                    session.used.as_str(),
                    session.state == SessionState::Running,
                ),
                Card::Fresh => ("new session", "", false),
            };
            let small = size * 0.82;
            let title_left = list[0] + pad + size * 1.7;
            // What is told last goes first where it is narrow.
            #[allow(clippy::cast_precision_loss)] // a few letters
            let more_wide = more.chars().count() as f32 * small.max(8.0).round() * LETTER;
            let room = list[2] - pad - title_left;
            let with_more = room - more_wide > size * LETTER * 12.0;
            let free = if with_more {
                room - more_wide - size
            } else {
                room
            };
            let title = cut(title, letters(free, size));
            let mark = match card {
                Card::Fresh => "+",
                Card::Session(_) if running => "●",
                Card::Session(_) => "○",
            };
            let breath = if running {
                0.72 + 0.28 * (time * 2.4 + place).sin()
            } else {
                1.0
            };
            sprites.push(self.kit.code(
                &tools,
                mark,
                (size, 400),
                [list[0] + pad, baseline],
                0.0,
                ink(if running { BRIGHT } else { PLAIN }),
                here * breath,
            ));
            let color = ink(if running { BRIGHT } else { PLAIN });
            sprites.push(self.kit.code(
                &tools,
                &title,
                (size, 700),
                [title_left, baseline],
                0.0,
                color,
                here,
            ));
            if with_more && !more.is_empty() {
                let color = ink(FAINT);
                let at = [list[2] - pad, baseline];
                sprites.push(
                    self.kit
                        .code(&tools, more, (small, 400), at, 1.0, color, here),
                );
            }
            self.kit.spots.push((
                Spot::Card(at),
                [
                    width / 2.0 + f32::midpoint(list[0], list[2]),
                    height / 2.0 + y,
                    wide,
                    step,
                ],
            ));
        }
        if count > fit {
            // How far through the list this is.
            let track = fit * step;
            let part = fit / count;
            let mut thumb = Sprite::new(
                Kind::Pill,
                [
                    list[2] + 9.0 * unit,
                    (self.first.value / count + part / 2.0).mul_add(track, list[1]),
                    0.0,
                ],
                [3.0 * unit, track * part],
            );
            thumb.radius = 1.5 * unit;
            thumb.color = [FAINT[0], FAINT[1], FAINT[2], 1.0];
            thumb.opacity = told;
            sprites.push(thumb);
        }

        // What the chosen one is, written as if it came down a line.
        let under = picture_top + picture[1];
        let (title, details, accept) = match screen.chosen() {
            Card::Session(session) => {
                let running = session.state == SessionState::Running;
                let programs = session.programs().join(" ");
                let state = if running { "running" } else { "saved" };
                let parts = [state, &session.place, &programs];
                let parts: Vec<_> = parts.into_iter().filter(|part| !part.is_empty()).collect();
                (
                    session.name.clone(),
                    parts.join(" · "),
                    if running { "CONTINUE" } else { "BRING BACK" },
                )
            }
            Card::Fresh => (
                "new session".to_owned(),
                "an empty session, ready when you are".to_owned(),
                "START",
            ),
        };
        let from = self.since.min(time - self.warms * 0.8);
        let title_size = 27.0 * unit;
        let detail_size = 15.0 * unit;
        for (text, set, down, color, late) in [
            (&title, (title_size, 700), 48.0_f32, BRIGHT, 0.0_f32),
            (&details, (detail_size, 400), 78.0, PLAIN, 0.10),
        ] {
            let text = cut(text, letters(right - picture_left, set.0));
            let at = [picture_left, down.mul_add(unit, under)];
            let mut line = self.kit.code(&tools, &text, set, at, 0.0, color, told);
            line.more[0] = 1.0 - smooth(0.0, 0.32, from - late);
            sprites.push(line);
        }

        // What Enter does, and whether to do so always.
        let y = under + 124.0 * unit;
        let over = self.kit.over(Spot::Accept);
        let size = 16.0 * unit;
        let words = self.kit.code(
            &tools,
            &format!("ENTER  {accept}"),
            (size, 700),
            [picture_left + 16.0 * unit, y + size * 0.35],
            0.0,
            CUT,
            told,
        );
        let key = [words.size[0] - size * 0.4 + 32.0 * unit, 40.0 * unit];
        let middle = picture_left + key[0] / 2.0;
        let mut button = Sprite::new(Kind::Pill, [middle, y, 0.0], key);
        button.radius = 3.0 * unit;
        let shine = 0.12f32.mul_add((time * 3.2).sin(), 0.98) + 0.25 * over;
        button.color = [BEAM[0] * shine, BEAM[1] * shine, BEAM[2] * shine, 1.0];
        button.opacity = told;
        sprites.extend([button, words]);
        self.kit.spots.push((
            Spot::Accept,
            [width / 2.0 + middle, height / 2.0 + y, key[0], key[1]],
        ));
        let mark = if screen.always() { "[×]" } else { "[ ]" };
        let over = self.kit.over(Spot::Always);
        let color = if screen.always() || over > 0.0 {
            BRIGHT
        } else {
            PLAIN
        };
        let always_left = picture_left + key[0] + 22.0 * unit;
        let words = self.kit.code(
            &tools,
            &format!("{mark} always do this"),
            (detail_size, 400),
            [always_left, y + detail_size * 0.35],
            0.0,
            color,
            told,
        );
        self.kit.spots.push((
            Spot::Always,
            [
                width / 2.0 + words.at[0],
                height / 2.0 + y,
                words.size[0] + 12.0 * unit,
                36.0 * unit,
            ],
        ));
        sprites.push(words);

        // What is looked for, on a line that waits for it, and what else there is.
        let small = 13.5 * unit;
        let line = bottom - 4.0 * unit;
        let filter = screen.filter();
        let prompt = if filter.is_empty() { "find" } else { filter };
        let color = if filter.is_empty() { FAINT } else { BRIGHT };
        let asked = format!("> {prompt}");
        let words = self.kit.code(
            &tools,
            &asked,
            (small * 1.15, 400),
            [left, line],
            0.0,
            color,
            told,
        );
        let end = words.at[0] + words.size[0] / 2.0 - small * 0.10;
        let mut cursor = Sprite::new(
            Kind::Pill,
            [end + small * 0.35, line - small * 0.38, 0.0],
            [small * 0.66, small * 1.3],
        );
        cursor.color = [BRIGHT[0], BRIGHT[1], BRIGHT[2], 1.0];
        cursor.opacity = told * blink(time);
        sprites.extend([words, cursor]);
        let hints = match screen.notice() {
            Some(notice) => notice,
            None if filter.is_empty() => {
                "↑↓ choose   type to find   space look closer   ctrl+a always   tab another scene"
            }
            None => "esc show all   enter open",
        };
        let room = letters(right - end - small * 3.0, small);
        // Whole hints only.
        let mut fitting = hints;
        while screen.notice().is_none() && fitting.chars().count() > room {
            fitting = fitting.rsplit_once("   ").map_or("", |(before, _)| before);
        }
        let color = if screen.notice().is_some() {
            BRIGHT
        } else {
            FAINT
        };
        let text = cut(fitting, room);
        sprites.push(
            self.kit
                .code(&tools, &text, (small, 400), [right, line], 1.0, color, told),
        );

        // The picture, last: it grows over everything on the way in.
        let grown = dive.max(peek * 0.86);
        let full = [width, height].map(|side| side * if dive > 0.0 { 1.0 } else { 0.86 });
        let size = [
            mix(
                picture[0],
                full[0],
                grown.min(1.0) / if dive > 0.0 { 1.0 } else { 0.86 },
            ),
            mix(
                picture[1],
                full[1],
                grown.min(1.0) / if dive > 0.0 { 1.0 } else { 0.86 },
            ),
        ];
        let still = 1.0 - (grown / if dive > 0.0 { 1.0 } else { 0.86 }).min(1.0);
        let center = [
            (picture_left + picture[0] / 2.0) * still,
            (picture_top + picture[1] / 2.0) * still,
            0.0,
        ];
        let mut channel = Sprite::new(Kind::Channel, center, size);
        channel.radius = 7.0 * unit * (1.0 - dive);
        channel.spread = 90.0 * unit * (1.0 - dive);
        channel.color = BEAM;
        channel.opacity = shown;
        let known = match screen.chosen() {
            Card::Session(session) => {
                channel.ink = Some(self.kit.picture(&tools, session));
                session.state == SessionState::Running
            }
            Card::Fresh => true,
        };
        // What is saved comes from far away.
        let bad = bad.max(if known { 0.0 } else { 0.05 }) * (1.0 - dive);
        channel.more = [
            bad,
            smooth(0.1, 0.8, dive).max(0.85 * peek),
            1.0 - dive,
            0.0,
        ];
        let waits = matches!(screen.chosen(), Card::Fresh);
        sprites.push(channel);
        if waits {
            let mut cursor = Sprite::new(Kind::Pill, center, [20.0 * unit, 40.0 * unit]);
            cursor.color = [BRIGHT[0] * 1.3, BRIGHT[1] * 1.3, BRIGHT[2] * 1.3, 1.0];
            cursor.opacity = shown * stays * blink(time) * (1.0 - bad);
            sprites.push(cursor);
        }

        let busy = match screen.chosen() {
            Card::Session(session) if known => 0.35 + 0.65 * session.activity,
            _ => 0.15,
        };
        let frame = Frame {
            size: [width, height],
            pointer: self.kit.pointer.unwrap_or([width * 0.5, -height]),
            light: [width / 2.0; 2],
            time,
            dawn: told,
            warmth: 0.0,
            dive,
            perspective: height * 1.7,
            seed: 0.0,
            night: DARK,
            low: BEAM,
            high: BEAM,
            warm: BEAM,
            view: [
                busy,
                count.min(fit).mul_add(step, list[1]) / height,
                // It keeps clear of what is written beside and below it.
                if beside { list[2] / height } else { 9.0 },
                (line - small * 2.4) / height,
            ],
            push: [0.0; 2],
            tube: [1.0 - smooth(0.05, 0.85, dive), warm],
            touches: self.kit.touches(),
        };
        (frame, sprites)
    }

    fn spots(&self) -> &[(Spot, [f32; 4])] {
        &self.kit.spots
    }

    fn sky(&self) -> Sky {
        Sky::RetroGlass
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_middle_of_the_glass_is_the_middle_of_the_window() {
        assert_eq!(on_glass([400.0, 300.0], [800.0, 600.0]), [400.0, 300.0]);
        // Beside the glass nothing is hit.
        assert!(on_glass([2.0, 300.0], [800.0, 600.0])[0] < 0.0);
    }

    #[test]
    fn long_names_end_in_dots() {
        assert_eq!(cut("work", 4), "work");
        assert_eq!(cut("workshop", 4), "wor…");
    }
}
