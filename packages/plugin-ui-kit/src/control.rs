//! Buttons, choices, fields and scrollbars.

use bmux_color::{Rgb, lighten, mix};
use bmux_plugin::{AttachInputModifiers, BorderGlyphs, ExtensionRect as Rect};
use bmux_plugin_ui::Element;
use bmux_text_edit::{TextDelete, TextEditBuffer, TextMotion};

use crate::paint::{Paint, Placed, hover, on};
use crate::palette::Palette;
use crate::text::{fit, width};

/// Something to press.
#[derive(Debug, Clone)]
pub struct Button<Msg> {
    pub label: String,
    /// The key that does the same; empty for none.
    pub key: &'static str,
    /// Whether it is what Enter does now.
    pub primary: bool,
    pub msg: Msg,
}

impl<Msg: Clone> Button<Msg> {
    pub fn new(label: impl Into<String>, key: &'static str, msg: Msg) -> Self {
        Self {
            label: label.into(),
            key,
            primary: false,
            msg,
        }
    }

    #[must_use]
    pub const fn primary(mut self) -> Self {
        self.primary = true;
        self
    }

    #[must_use]
    pub fn width(&self) -> u16 {
        let key = if self.key.is_empty() {
            0
        } else {
            width(self.key) + 1
        };
        width(&self.label) + key + 4
    }

    /// As wide as `cells`, with the label in its middle.
    #[must_use]
    pub fn draw(&self, look: &Palette, cells: u16) -> Element<Msg> {
        let (fg, bg, key) = if self.primary {
            (
                look.on_accent,
                look.accent,
                mix(look.on_accent, look.accent, 0.75),
            )
        } else {
            (look.fg, look.line, look.muted)
        };
        let mut out = Paint::new();
        out.fill(Rect::new(0, 0, cells, 1), bg);
        let start = 2 + cells.saturating_sub(self.width()) / 2;
        let end = out.text(start, 0, self.label.as_str(), on(fg, bg).bold());
        out.text(end + 1, 0, self.key, on(key, bg));
        hover(out.done(), lighten(bg, 0.14))
            .on_activate(self.msg.clone())
            .role("button")
    }
}

/// Where each of `buttons` goes in `cells` columns: its column, its row (every other one is
/// free) and its width.
#[must_use]
pub fn arrange<Msg: Clone>(buttons: &[Button<Msg>], cells: u16) -> Vec<(u16, u16, u16)> {
    let (mut x, mut y) = (0, 0);
    buttons
        .iter()
        .map(|button| {
            let wide = button.width().min(cells);
            if x > 0 && x + wide > cells {
                x = 0;
                y += 2;
            }
            let at = (x, y, wide);
            x += wide + 1;
            at
        })
        .collect()
}

/// As [`arrange`], filling `cells`: the first button alone, the others beside each other below
/// it, or below each other where they don't fit.
#[must_use]
pub fn arrange_block<Msg: Clone>(buttons: &[Button<Msg>], cells: u16) -> Vec<(u16, u16, u16)> {
    let others = u16::try_from(buttons.len().saturating_sub(1)).unwrap_or(u16::MAX);
    let least = buttons
        .iter()
        .skip(1)
        .map(|button| button.width() + 1)
        .sum::<u16>();
    let beside = others > 0 && least <= cells + 1;
    let (mut x, mut y) = (0, 2);
    let mut free = (cells + 1).saturating_sub(least);
    let mut left = others;
    buttons
        .iter()
        .enumerate()
        .map(|(index, button)| {
            if index == 0 {
                return (0, 0, cells);
            }
            if !beside {
                y += 2;
                return (0, y - 2, cells);
            }
            let more = free / left.max(1);
            free -= more;
            left -= 1;
            let wide = button.width() + more;
            x += wide + 1;
            (x - wide - 1, y, wide)
        })
        .collect()
}

/// Draw `buttons` from the top of `at` as [`arrange`] has them; returns the rows they take.
pub fn buttons<Msg: Clone>(
    buttons: &[Button<Msg>],
    look: &Palette,
    at: Rect,
    parts: &mut Placed<Msg>,
) -> u16 {
    place_buttons(buttons, &arrange(buttons, at.w), look, at, parts)
}

/// Draw `buttons` at `places` in `at`; returns the rows they take.
pub fn place_buttons<Msg: Clone>(
    buttons: &[Button<Msg>],
    places: &[(u16, u16, u16)],
    look: &Palette,
    at: Rect,
    parts: &mut Placed<Msg>,
) -> u16 {
    for (button, (x, y, wide)) in buttons.iter().zip(places) {
        if *y < at.h {
            // Its place is in its name: a dialog may have the same button as what is under it.
            let at = Rect::new(at.x + x, at.y + y, *wide, 1);
            let key = format!("button-{}-{}-{}", at.x, at.y, button.label);
            parts.push((at, button.draw(look, *wide).key(key)));
        }
    }
    places.last().map_or(0, |(_, y, _)| y + 1)
}

/// A few words to choose one of, beside each other. `focused` marks the chosen one as what
/// the arrow keys change.
pub fn choice<Msg: Clone>(
    options: &[(&str, Msg)],
    chosen: usize,
    focused: bool,
    look: &Palette,
    (at, under): (Rect, Rgb),
    parts: &mut Placed<Msg>,
) -> u16 {
    let mut x = 0;
    for (index, (label, msg)) in options.iter().enumerate() {
        let wide = width(label) + 2;
        if x + wide > at.w {
            break;
        }
        let (fg, bg) = match (index == chosen, focused) {
            (true, true) => (look.on_accent, look.accent),
            (true, false) => (look.fg, look.line),
            (false, _) => (look.muted, under),
        };
        let style = if index == chosen {
            on(fg, bg).bold()
        } else {
            on(fg, bg)
        };
        let mut out = Paint::new();
        out.text(0, 0, format!(" {label} "), style);
        parts.push((
            Rect::new(at.x + x, at.y, wide, 1),
            hover(out.done(), if index == chosen { bg } else { look.hover })
                .key(format!("choice-{}-{label}", at.y))
                .on_click(msg.clone())
                .role("radio"),
        ));
        x += wide;
    }
    x
}

/// Something that is on or off, with its name beside it.
pub fn switch(out: &mut Paint, x: u16, y: u16, is_on: bool, look: &Palette, under: Rgb) -> u16 {
    if is_on {
        let end = out.text(x, y, "━", on(look.accent, under));
        out.text(end, y, "●", on(look.accent, under))
    } else {
        let end = out.text(x, y, "○", on(look.faint, under));
        out.text(end, y, "─", on(look.faint, under))
    }
}

/// A one-line field over `under`: in a box of three rows when `at` has them, or one.
/// Returns the caret's cell.
pub fn field<Msg: Clone>(
    text: &TextEditBuffer,
    hint: &str,
    icon: &str,
    look: &Palette,
    (at, bg, under): (Rect, Rgb, Rgb),
    parts: &mut Placed<Msg>,
) -> (u16, u16) {
    let mut out = Paint::new();
    let (y, bg) = if at.h >= 3 { (1, under) } else { (0, bg) };
    if at.h >= 3 {
        out.border(
            Rect::new(0, 0, at.w, 3),
            BorderGlyphs::rounded(),
            on(look.line, under),
        );
    } else {
        out.fill(Rect::new(0, 0, at.w, 1), bg);
    }
    let start = out.text(2.min(at.w), y, icon, on(look.accent, bg));
    let cells = at.w.saturating_sub(start + 1);
    let shown = text.line_viewport(usize::from(cells));
    if text.is_empty() {
        out.text(start, y, fit(hint, cells), on(look.faint, bg));
    } else {
        out.text(start, y, shown.text, on(look.fg, bg));
    }
    parts.push((at, out.done()));
    let column = u16::try_from(shown.cursor_col).unwrap_or(cells).min(cells);
    (at.x + start + column, at.y + y)
}

/// Change the text of a field as `key` does.
pub fn edit(text: &mut TextEditBuffer, key: &str, modifiers: AttachInputModifiers) {
    let word = modifiers.alt || modifiers.control;
    match key {
        "backspace" if word => text.delete(TextDelete::WordBackward),
        "w" if modifiers.control => text.delete(TextDelete::WordBackward),
        "u" if modifiers.control => text.clear(),
        "backspace" => text.delete_backward(),
        "delete" => text.delete_forward(),
        "left" => text.move_cursor(TextMotion::Left),
        "right" => text.move_cursor(TextMotion::Right),
        "home" => text.move_cursor(TextMotion::Start),
        "end" => text.move_cursor(TextMotion::End),
        "space" if !word => text.insert_str(" "),
        key if !word && key.chars().count() == 1 => {
            text.insert_str(key.trim_matches(char::is_control));
        }
        _ => {}
    }
}

/// The part of `pasted` text that goes into a one-line field.
#[must_use]
pub fn one_line(pasted: &str) -> String {
    let line = pasted.trim().lines().next().unwrap_or_default();
    line.chars().filter(|letter| !letter.is_control()).collect()
}

/// Where the shown part of `all` lines, starting at `before`, is along `at`. Nothing when all
/// of them are shown.
pub fn scrollbar<Msg>(
    all: usize,
    before: usize,
    view: usize,
    (thumb, under): (Rgb, Rgb),
    at: Rect,
    parts: &mut Placed<Msg>,
) {
    let height = usize::from(at.h);
    if all <= view || height == 0 {
        return;
    }
    let size = (height * view / all).max(1);
    let last = all - view;
    let start = (before.min(last) * (height - size)).div_ceil(last);
    let mut out = Paint::new();
    for y in start..(start + size).min(height) {
        out.text(0, u16::try_from(y).unwrap_or(0), "▐", on(thumb, under));
    }
    parts.push((at, out.done()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_block_of_buttons_fills_its_width() {
        let some = ["Use this look", "Favorite", "Edit"].map(|label| Button::new(label, "", ()));
        let places = arrange_block(&some, 40);
        assert_eq!(places[0], (0, 0, 40));
        assert_eq!((places[1].1, places[2].1), (2, 2));
        assert_eq!(places[1].0 + places[1].2 + 1, places[2].0);
        assert_eq!(places[2].0 + places[2].2, 40);
        assert_eq!(
            arrange_block(&some, 18),
            [(0, 0, 18), (0, 2, 18), (0, 4, 18)]
        );
        assert_eq!(arrange_block(&some[..1], 40), [(0, 0, 40)]);
    }

    #[test]
    fn buttons_wrap_to_the_next_row() {
        let some = [
            Button::new("Use theme", "⏎", 0),
            Button::new("Favorite", "", 1),
            Button::new("Edit", "", 2),
        ];
        assert_eq!(arrange(&some, 40), [(0, 0, 15), (16, 0, 12), (29, 0, 8)]);
        assert_eq!(arrange(&some, 30), [(0, 0, 15), (16, 0, 12), (0, 2, 8)]);
        assert_eq!(arrange(&some, 6), [(0, 0, 6), (0, 2, 6), (0, 4, 6)]);
    }

    #[test]
    fn a_field_takes_letters_but_no_shortcuts() {
        let none = AttachInputModifiers::default();
        let control = AttachInputModifiers {
            control: true,
            ..none
        };
        let mut text = TextEditBuffer::new();
        for key in ["a", "space", "b", "f5", "enter"] {
            edit(&mut text, key, none);
        }
        edit(&mut text, "k", control);
        assert_eq!(text.text(), "a b");
        edit(&mut text, "u", control);
        assert_eq!(text.text(), "");
        assert_eq!(one_line("  one\u{7}\n two"), "one");
    }
}
