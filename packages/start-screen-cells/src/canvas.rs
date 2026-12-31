//! A picture of character cells: two coloured halves in each, with letters before them.

use bmux_tui::paint::PaintCx;
use bmux_tui::style::{Color, Modifier, Style};
use bmux_tui::text_width::display_width;

/// A colour from 0 to 1 each, as it is written (sRGB).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Ink(pub f32, pub f32, pub f32);

impl Ink {
    pub const fn of(rgb: u32) -> Self {
        #[allow(clippy::cast_precision_loss)] // a byte
        const fn part(rgb: u32, at: u32) -> f32 {
            ((rgb >> at) & 0xff) as f32 / 255.0
        }
        Self(part(rgb, 16), part(rgb, 8), part(rgb, 0))
    }

    /// Some of the way to `other`.
    pub fn to(self, other: Self, way: f32) -> Self {
        let way = way.clamp(0.0, 1.0);
        let part = |from: f32, to: f32| (to - from).mul_add(way, from);
        Self(
            part(self.0, other.0),
            part(self.1, other.1),
            part(self.2, other.2),
        )
    }

    /// With `light` on it.
    pub fn lit(self, light: Self, much: f32) -> Self {
        Self(
            light.0.mul_add(much, self.0),
            light.1.mul_add(much, self.1),
            light.2.mul_add(much, self.2),
        )
    }

    /// Steps this small are not seen, and a cell that does not change is not written again.
    fn color(self) -> Color {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // 0 to 255
        let part = |part: f32| ((part.clamp(0.0, 1.0) * 255.0 / 3.0).round() * 3.0) as u8;
        Color::Rgb(part(self.0), part(self.1), part(self.2))
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Letter {
    /// Empty for the second half of a wide one.
    text: String,
    ink: Ink,
    bold: bool,
}

/// Places are in cells, from the left and from the top; outside there is nothing.
pub struct Canvas {
    pub columns: i32,
    pub rows: i32,
    halves: Vec<[Ink; 2]>,
    /// What everything stands before.
    sky: Vec<[Ink; 2]>,
    letters: Vec<Option<Letter>>,
}

/// An area in cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Area {
    pub x: i32,
    pub y: i32,
    pub columns: i32,
    pub rows: i32,
}

impl Area {
    pub const fn has(self, x: i32, y: i32) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.columns && y < self.y + self.rows
    }

    pub const fn within(self, edge: i32) -> Self {
        Self {
            x: self.x + edge,
            y: self.y + edge,
            columns: self.columns - 2 * edge,
            rows: self.rows - 2 * edge,
        }
    }
}

impl Canvas {
    /// Filled by `sky`, which is asked for each half cell: its column, and its row counted in
    /// halves.
    pub fn new(columns: i32, rows: i32, mut sky: impl FnMut(i32, i32) -> Ink) -> Self {
        let mut halves = Vec::new();
        for y in 0..rows {
            for x in 0..columns {
                halves.push([sky(x, 2 * y), sky(x, 2 * y + 1)]);
            }
        }
        Self {
            columns,
            rows,
            letters: vec![None; halves.len()],
            sky: halves.clone(),
            halves,
        }
    }

    fn at(&self, x: i32, y: i32) -> Option<usize> {
        let inside = (0..self.columns).contains(&x) && (0..self.rows).contains(&y);
        inside.then(|| usize::try_from(y * self.columns + x).unwrap_or(0))
    }

    pub fn behind(&self, x: i32, y: i32) -> Ink {
        self.at(x, y).map_or_else(Ink::default, |at| {
            self.halves[at][0].to(self.halves[at][1], 0.5)
        })
    }

    /// Cover `area` with `ink`, through which `clear` of the sky is seen, and nothing else that
    /// was there: two on top of each other would be a muddle.
    pub fn cover(&mut self, area: Area, ink: Ink, clear: f32) {
        for y in area.y..area.y + area.rows {
            for x in area.x..area.x + area.columns {
                if let Some(at) = self.at(x, y) {
                    self.halves[at] = self.sky[at].map(|half| ink.to(half, clear));
                    self.letters[at] = None;
                }
            }
        }
    }

    /// Light on `area`'s cells and `reach` around it, less the farther away.
    pub fn glow(&mut self, area: Area, reach: i32, light: Ink, much: f32) {
        #[allow(clippy::cast_precision_loss)] // cells
        for y in area.y - reach / 2..area.y + area.rows + reach / 2 {
            for x in area.x - reach..area.x + area.columns + reach {
                let across = (area.x - x).max(x - (area.x + area.columns - 1)).max(0);
                let down = (area.y - y).max(y - (area.y + area.rows - 1)).max(0) * 2;
                let away = libm::hypotf(across as f32, down as f32) / reach as f32;
                if let Some(at) = self.at(x, y)
                    && away < 1.0
                {
                    let much = much * (1.0 - away) * (1.0 - away);
                    self.halves[at] = self.halves[at].map(|half| half.lit(light, much));
                }
            }
        }
    }

    /// Write `text` in one row, at most `room` cells of it. Where it ended.
    pub fn write(&mut self, x: i32, y: i32, room: i32, text: &str, ink: Ink, bold: bool) -> i32 {
        let mut column = x;
        for character in text.chars() {
            let text = character.to_string();
            let wide = i32::try_from(display_width(&text)).unwrap_or(0);
            if wide == 0 || character.is_control() {
                continue;
            }
            if column + wide > x + room {
                break;
            }
            for part in 0..wide {
                if let Some(at) = self.at(column + part, y) {
                    self.letters[at] = Some(Letter {
                        text: if part == 0 {
                            text.clone()
                        } else {
                            String::new()
                        },
                        ink,
                        bold,
                    });
                }
            }
            column += wide;
        }
        column
    }

    /// Write `text` in the middle of `area`'s row `y`, shortened to fit.
    pub fn center(&mut self, area: Area, y: i32, text: &str, ink: Ink, bold: bool) {
        let text = fit(text, area.columns);
        let x = area.x + (area.columns - width(&text)) / 2;
        self.write(x, y, area.columns, &text, ink, bold);
    }

    /// A thin line around `area`, with `ink` told for each of its cells.
    pub fn frame(&mut self, area: Area, ink: impl Fn(i32, i32) -> Ink) {
        let (right, bottom) = (area.x + area.columns - 1, area.y + area.rows - 1);
        for x in area.x..=right {
            for y in [area.y, bottom] {
                let line = match (x == area.x, x == right, y == area.y) {
                    (true, _, true) => "╭",
                    (_, true, true) => "╮",
                    (true, _, false) => "╰",
                    (_, true, false) => "╯",
                    _ => "─",
                };
                self.write(x, y, 1, line, ink(x, y), false);
            }
        }
        for y in area.y + 1..bottom {
            for x in [area.x, right] {
                self.write(x, y, 1, "│", ink(x, y), false);
            }
        }
    }

    pub fn paint(&self, cx: &mut PaintCx<'_, '_>) {
        for y in 0..self.rows {
            for x in 0..self.columns {
                let Some(at) = self.at(x, y) else { continue };
                let [upper, lower] = self.halves[at];
                let (text, style) = match &self.letters[at] {
                    Some(letter) if letter.text.is_empty() => continue,
                    Some(letter) => {
                        let style = Style::new()
                            .fg(letter.ink.color())
                            .bg(upper.to(lower, 0.5).color());
                        let bold = if letter.bold {
                            style.add_modifier(Modifier::BOLD)
                        } else {
                            style
                        };
                        (letter.text.as_str(), bold)
                    }
                    None if upper.color() == lower.color() => (" ", Style::new().bg(upper.color())),
                    None => ("▀", Style::new().fg(upper.color()).bg(lower.color())),
                };
                cx.set_cell(x, i64::from(y), text, style);
            }
        }
    }

    /// The letters, row by row, without colours.
    #[cfg(test)]
    pub fn text(&self) -> String {
        let row = |y: i32| -> String {
            let cells = (0..self.columns).filter_map(|x| {
                self.letters[self.at(x, y)?]
                    .as_ref()
                    .map_or(Some(" "), |letter| Some(&letter.text))
            });
            cells.collect::<String>().trim_end().to_owned()
        };
        (0..self.rows).map(row).collect::<Vec<_>>().join("\n")
    }
}

pub fn width(text: &str) -> i32 {
    i32::try_from(display_width(text)).unwrap_or(i32::MAX)
}

/// `text`, shortened to `room` cells.
pub fn fit(text: &str, room: i32) -> String {
    if width(text) <= room {
        return text.to_owned();
    }
    let mut kept = String::new();
    for character in text.chars() {
        if width(&kept) + width(&character.to_string()) >= room {
            break;
        }
        kept.push(character);
    }
    kept.push('…');
    kept
}
