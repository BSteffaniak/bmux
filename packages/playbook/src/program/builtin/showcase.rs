//! `showcase`: what terminals differ in, on one screen: colours, attributes,
//! wide text, the mouse and an image.
//!
//! Data: `image`: `kitty` (as it starts), `sixel` or `none`.

use std::fmt::Write as _;

use crate::drive::keys::Key;
use crate::program::canvas::{Canvas, Color, Style};
use crate::program::input::{Event, MouseKind};
use crate::program::model::{Cx, Modes, View};

const BUTTON: &str = "[ Click me ]";
const BUTTON_ROW: usize = 9;
const BUTTON_COL: usize = 2;
/// Where the image goes, and how many cells it covers.
const IMAGE_ROW: usize = 13;
const IMAGE_COLS: usize = 8;
const IMAGE_ROWS: usize = 4;
/// The image's width and height in pixels.
const PIXELS: usize = 24;

#[derive(Debug, Default)]
pub struct Showcase {
    clicks: u64,
    event: String,
}

const fn pixel(x: usize, y: usize) -> [u8; 3] {
    // Four coloured quarters, so that a picture turned around shows.
    match (x < PIXELS / 2, y < PIXELS / 2) {
        (true, true) => [255, 0, 0],
        (false, true) => [0, 255, 0],
        (true, false) => [0, 0, 255],
        (false, false) => [255, 255, 0],
    }
}

fn kitty() -> String {
    let pixels = (0..PIXELS)
        .flat_map(|y| (0..PIXELS).flat_map(move |x| pixel(x, y)))
        .collect::<Vec<_>>();
    let encoded = base64(&pixels);
    let mut out = String::new();
    let count = encoded.len().div_ceil(4096);
    for (index, chunk) in encoded.as_bytes().chunks(4096).enumerate() {
        let more = u8::from(index + 1 < count);
        out.push_str("\x1b_G");
        if index == 0 {
            // Writing to a string cannot fail.
            let _ = write!(
                out,
                "a=T,f=24,s={PIXELS},v={PIXELS},c={IMAGE_COLS},r={IMAGE_ROWS},i=1,p=1,q=2,C=1,"
            );
        }
        let _ = write!(out, "m={more};{}\x1b\\", String::from_utf8_lossy(chunk));
    }
    out
}

fn base64(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for group in bytes.chunks(3) {
        let bits = (0..3).fold(0_usize, |bits, index| {
            bits << 8 | usize::from(group.get(index).copied().unwrap_or(0))
        });
        for digit in 0..4 {
            out.push(if digit <= group.len() {
                char::from(DIGITS[bits >> (18 - 6 * digit) & 63])
            } else {
                '='
            });
        }
    }
    out
}

fn sixel() -> String {
    let colors = [[100, 0, 0], [0, 100, 0], [0, 0, 100], [100, 100, 0]];
    let mut out = format!("\x1bP0;1q\"1;1;{PIXELS};{PIXELS}");
    for (index, [r, g, b]) in colors.iter().enumerate() {
        let _ = write!(out, "#{index};2;{r};{g};{b}");
    }
    for band in 0..PIXELS / 6 {
        // Both colours of a band fill their half of it.
        let left = if band * 6 < PIXELS / 2 { 0 } else { 2 };
        let half = PIXELS / 2;
        let _ = write!(out, "#{left}!{half}~$#{}!{half}?!{half}~-", left + 1);
    }
    out.push_str("\x1b\\");
    out
}

impl View for Showcase {
    fn modes(&self) -> Modes {
        Modes {
            mouse: true,
            paste: true,
        }
    }

    fn input(&mut self, event: Event, cx: &mut Cx) {
        match event {
            Event::Key(press) if press.key == Key::Char('q') => cx.exit(0),
            Event::Key(press) if press.key == Key::Char('c') && press.mods.ctrl => cx.exit(0),
            Event::Key(press) => self.event = format!("key {press}"),
            Event::Paste(text) => self.event = format!("paste {text:?}"),
            Event::Mouse(mouse) => {
                let kind = match mouse.kind {
                    MouseKind::Down(button) => {
                        let on_button = mouse.row == BUTTON_ROW
                            && (BUTTON_COL..BUTTON_COL + BUTTON.len()).contains(&mouse.col);
                        self.clicks += u64::from(on_button);
                        format!("{} down", button.name())
                    }
                    MouseKind::Up(button) => format!("{} up", button.name()),
                    MouseKind::Drag(button) => format!("{} drag", button.name()),
                    MouseKind::Move => "move".to_owned(),
                    MouseKind::WheelUp => "wheel up".to_owned(),
                    MouseKind::WheelDown => "wheel down".to_owned(),
                };
                self.event = format!("mouse {kind} at {},{}", mouse.row, mouse.col);
            }
        }
    }

    fn draw(&mut self, _cx: &Cx, canvas: &mut Canvas) {
        let title = Style::PLAIN.bold();
        canvas.put(0, 0, "Showcase", title);
        for color in 0..16_u8 {
            let col = usize::from(color) * 3;
            let style = Style::PLAIN.fg(15 - color).bg(color);
            canvas.put(1, col, &format!("{color:>2} "), style);
        }
        for step in 0..48_u8 {
            let col = usize::from(step);
            // The 256-colour cube and greys, then a fade in true colour.
            canvas.put(2, col, " ", Style::PLAIN.bg(16 + step * 5));
            let fade = Style {
                bg: Color::Rgb(step * 5, 80, 255 - step * 5),
                ..Style::PLAIN
            };
            canvas.put(3, col, " ", fade);
        }
        let plain = Style::PLAIN;
        let mut col = 0;
        for (text, style) in [
            ("bold", plain.bold()),
            ("dim", Style { dim: true, ..plain }),
            (
                "italic",
                Style {
                    italic: true,
                    ..plain
                },
            ),
            (
                "underline",
                Style {
                    underline: true,
                    ..plain
                },
            ),
            ("inverse", plain.inverse()),
            (
                "strike",
                Style {
                    strike: true,
                    ..plain
                },
            ),
        ] {
            col = canvas.put(4, col, text, style) + 1;
        }
        // Wide, combining, joined and flag characters, each before a bar.
        canvas.put(6, 0, "漢字|かな|한글|e\u{301}|👩‍👩‍👧|🇩🇪|→|", plain);
        canvas.put(BUTTON_ROW, BUTTON_COL, BUTTON, plain.fg(15).bg(4));
        canvas.put(
            BUTTON_ROW,
            BUTTON_COL + BUTTON.len() + 2,
            &format!("clicked {} times", self.clicks),
            plain,
        );
        canvas.put(BUTTON_ROW + 1, BUTTON_COL, &self.event, plain.fg(6));
        canvas.put(IMAGE_ROW - 1, 0, "Image:", title);
    }

    fn picture(&self, cx: &Cx) -> Option<String> {
        if IMAGE_ROW + IMAGE_ROWS > cx.rows || IMAGE_COLS > cx.cols {
            return None;
        }
        let image = match cx.text("image").unwrap_or("kitty") {
            "kitty" => kitty(),
            "sixel" => sixel(),
            _ => return None,
        };
        Some(format!("\x1b[{};1H{image}", IMAGE_ROW + 1))
    }
}

#[cfg(test)]
mod tests {
    use super::super::Bench;
    use super::*;

    #[test]
    fn the_mouse_is_told_where_it_is_and_the_image_is_sent_once() {
        let mut bench = Bench::new("showcase", (60, 20), &[]);
        assert!(bench.text().contains("漢字|かな|한글|e\u{301}|"));
        bench.send("\x1b[<0;5;10M");
        assert!(bench.text().contains("clicked 1 times"), "{}", bench.text());
        assert!(bench.text().contains("mouse left down at 9,4"));
        bench.send("\x1b[<0;5;10m\x1b[<64;1;1M");
        assert!(bench.text().contains("mouse wheel up at 0,0"));
        bench.send("\x1b[1;5C");
        assert!(bench.text().contains("key C-Right"), "{}", bench.text());
        let images = |bench: &Bench, start: &str| {
            String::from_utf8_lossy(&bench.written)
                .matches(start)
                .count()
        };
        assert_eq!(images(&bench, "\x1b_Ga=T"), 1);
        let clears = images(&bench, "\x1b[2J");
        bench.data(&[("image", "sixel")]);
        assert_eq!(images(&bench, "\x1bP"), 1);
        assert_eq!(images(&bench, "\x1b[2J"), clears + 1);
        bench.data(&[("image", "none")]);
        assert_eq!(images(&bench, "\x1b[2J"), clears + 2);
        assert_eq!(images(&bench, "\x1bP"), 1);
        assert!(bench.text().contains("Click me"));
    }

    #[test]
    fn base64_is_the_usual_one() {
        assert_eq!(base64(b"Man"), "TWFu");
        assert_eq!(base64(b"Ma"), "TWE=");
        assert_eq!(base64(b"M"), "TQ==");
    }
}
