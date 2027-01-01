//! A small bmux in a look's own colors: its bar, a pane with the focus and one without, a
//! prompt and code.

use std::cell::RefCell;

use bmux_color::{Rgb, mix};
use bmux_plugin::picture_draw::shown_as;
use bmux_plugin::{ExtensionRect as Rect, RenderStyle};
use bmux_plugin_ui_kit::{Paint, Palette, on, text::width};
use bmux_presentation_scene::picture::PictureDraw;
use bmux_scene_protocol::glyphs::{BorderGlyphSet, border_glyphs_corners};
use bmux_scene_protocol::scene_protocol::BorderGlyphs;
use bmux_shaders_plugin_api::shaders_samples_v1::{Cell, Sample, Samples};
use bmux_shaders_plugin_api::shaders_theme_v1::ThemeShader;

use crate::control_contract::appearance_v1::{Borders, Colors, Line, LineChange};
use crate::control_contract::appearance_v2::{Changes, Entry};

/// The border styles to choose from, with their names in a theme file.
pub const STYLES: [(&str, &str, BorderGlyphs); 10] = [
    ("rounded", "Rounded", BorderGlyphs::Rounded),
    ("single-line", "Single", BorderGlyphs::SingleLine),
    ("thick", "Thick", BorderGlyphs::Thick),
    ("double", "Double", BorderGlyphs::DoubleLine),
    ("heavy-double", "Heavy", BorderGlyphs::HeavyDouble),
    ("dashed", "Dashed", BorderGlyphs::Dashed),
    ("dotted", "Dotted", BorderGlyphs::Dotted),
    ("nerd-powerline", "Powerline", BorderGlyphs::NerdPowerline),
    ("ascii", "ASCII", BorderGlyphs::Ascii),
    ("none", "None", BorderGlyphs::None),
];

fn plain(style: &str) -> String {
    style.trim().to_ascii_lowercase().replace('_', "-")
}

/// The place of `style` among [`STYLES`]. Themes may name a double line in full.
pub fn style_index(style: &str) -> Option<usize> {
    let style = plain(style);
    let style = if style == "double-line" {
        "double"
    } else {
        style.as_str()
    };
    STYLES.iter().position(|(name, ..)| *name == style)
}

fn glyphs(style: &str) -> BorderGlyphs {
    match plain(style).as_str() {
        "ascii-focused" => BorderGlyphs::AsciiFocused,
        "ascii-zoomed" => BorderGlyphs::AsciiZoomed,
        // As the decoration plugin does with a name it does not know.
        style => style_index(style).map_or(BorderGlyphs::SingleLine, |at| STYLES[at].2.clone()),
    }
}

fn color(text: &str) -> Option<Rgb> {
    Rgb::from_hex(text).ok()
}

/// The colors of a border, or of its gradient.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ink {
    from: Rgb,
    to: Rgb,
    axis: Axis,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Axis {
    Across,
    Down,
    Diagonal,
}

impl Ink {
    pub fn of(line: &Line) -> Self {
        let own = color(&line.color).unwrap_or(Rgb::WHITE);
        let (from, to) = match (color(&line.gradient_from), color(&line.gradient_to)) {
            (Some(from), Some(to)) => (from, to),
            _ => (own, own),
        };
        let axis = match plain(&line.gradient_axis).as_str() {
            "vertical" => Axis::Down,
            "diagonal" => Axis::Diagonal,
            _ => Axis::Across,
        };
        Self { from, to, axis }
    }

    /// The color at a cell of a border of `w` by `h` cells.
    fn at(self, (x, y): (u16, u16), (w, h): (u16, u16)) -> Rgb {
        let part = |at: u16, all: u16| f64::from(at) / f64::from(all.saturating_sub(1).max(1));
        let part = match self.axis {
            Axis::Across => part(x, w),
            Axis::Down => part(y, h),
            Axis::Diagonal => part(x + y, w + h - 1),
        };
        mix(self.to, self.from, part)
    }
}

/// Black or white, whichever is easier to see on `color`.
pub fn readable(color: Rgb) -> Rgb {
    if Rgb::WHITE.contrast_ratio(color) >= Rgb::BLACK.contrast_ratio(color) {
        Rgb::WHITE
    } else {
        Rgb::BLACK
    }
}

/// Draw the border `line` around `rect`, over `under`.
pub fn frame(out: &mut Paint, rect: Rect, line: &Line, under: Rgb) {
    let glyphs = glyphs(&line.style);
    if rect.w < 2 || rect.h < 2 {
        return;
    }
    let Some(BorderGlyphSet {
        top_left,
        top_right,
        bottom_left,
        bottom_right,
        horizontal,
        vertical,
    }) = border_glyphs_corners(&glyphs)
    else {
        return;
    };
    let ink = Ink::of(line);
    let style = |x, y| on(ink.at((x, y), (rect.w, rect.h)), under);
    let first = |text: &str| text.chars().next().unwrap_or(' ');
    let (right, bottom) = (rect.w - 1, rect.h - 1);
    for (y, left_corner, right_corner) in [
        (0, top_left, top_right),
        (bottom, bottom_left, bottom_right),
    ] {
        out.text(rect.x, rect.y + y, left_corner, style(0, y));
        out.colored(
            rect.x + 1,
            rect.y + y,
            first(horizontal),
            (1..right).map(|x| style(x, y)),
        );
        out.text(rect.x + right, rect.y + y, right_corner, style(right, y));
    }
    for y in 1..bottom {
        out.text(rect.x, rect.y + y, vertical, style(0, y));
        out.text(rect.x + right, rect.y + y, vertical, style(right, y));
    }
}

/// `line` with `change`.
fn changed(line: &Line, change: &LineChange) -> Line {
    let pick = |change: &Option<String>, line: &String| change.as_ref().unwrap_or(line).clone();
    Line {
        style: pick(&change.style, &line.style),
        color: pick(&change.color, &line.color),
        gradient_from: pick(&change.gradient_from, &line.gradient_from),
        gradient_to: pick(&change.gradient_to, &line.gradient_to),
        gradient_axis: pick(&change.gradient_axis, &line.gradient_axis),
    }
}

/// The borders of a look: the theme's with the changes to them.
pub fn borders(theme: &Borders, changes: &Changes) -> Borders {
    Borders {
        focused: changed(&theme.focused, &changes.focused),
        unfocused: changed(&theme.unfocused, &changes.unfocused),
        zoomed: changed(&theme.zoomed, &changes.zoomed),
    }
}

type Text<'a> = Vec<(&'a str, RenderStyle)>;

/// What a small bmux is painted with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mini {
    fg: Rgb,
    bg: Rgb,
    cursor: Rgb,
    selection: Rgb,
    bar: Rgb,
    bar_text: Rgb,
    tab: Rgb,
    mode: Rgb,
    good: Rgb,
    bad: Rgb,
    borders: Borders,
    /// What its first tab is called.
    pub name: String,
    /// The pane with the focus fills the window.
    pub zoomed: bool,
}

impl Mini {
    pub fn new(colors: &Colors, mode: &str, borders: Borders) -> Self {
        let fg = color(&colors.foreground).unwrap_or(Rgb::WHITE);
        let bg = color(&colors.background).unwrap_or(Rgb::BLACK);
        let or = |text: &str, other| color(text).unwrap_or(other);
        let readable = Palette::from_colors(fg, bg, fg);
        Self {
            fg,
            bg,
            cursor: or(&colors.cursor, fg),
            selection: or(&colors.selection, mix(fg, bg, 0.2)),
            bar: or(&colors.status_background, bg),
            bar_text: or(&colors.status_foreground, fg),
            tab: or(&colors.tab, fg),
            mode: or(mode, fg),
            good: readable.good,
            bad: readable.bad,
            borders,
            name: "code".to_owned(),
            zoomed: false,
        }
    }

    pub fn of(entry: &Entry, changes: &Changes) -> Self {
        let mini = Self::new(&entry.colors, &entry.mode, borders(&entry.borders, changes));
        // Red and green as programs get them.
        let ansi = |at: usize| entry.palette.get(at).and_then(|text| color(text));
        Self {
            bad: ansi(1).unwrap_or(mini.bad),
            good: ansi(2).unwrap_or(mini.good),
            ..mini
        }
    }

    pub const fn is_light(&self) -> bool {
        // Of the ground; a middle gray counts as dark, as text on it is light.
        let Rgb { r, g, b } = self.bg;
        r as u32 * 299 + g as u32 * 587 + b as u32 * 114 > 140_000
    }

    /// As a screen that has one color for everything shows it.
    pub fn tinted(mut self, tint: Rgb) -> Self {
        let glow = |color: Rgb| {
            let [red, green, blue] = color.to_unit();
            let light = 0.299f64.mul_add(red, 0.587f64.mul_add(green, 0.114 * blue));
            // Dark is not quite black there.
            mix(tint, Rgb::BLACK, light.mul_add(0.93, 0.07))
        };
        for color in [
            &mut self.fg,
            &mut self.bg,
            &mut self.cursor,
            &mut self.selection,
            &mut self.bar,
            &mut self.bar_text,
            &mut self.tab,
            &mut self.mode,
            &mut self.good,
            &mut self.bad,
        ] {
            *color = glow(*color);
        }
        for line in [
            &mut self.borders.focused,
            &mut self.borders.unfocused,
            &mut self.borders.zoomed,
        ] {
            for text in [
                &mut line.color,
                &mut line.gradient_from,
                &mut line.gradient_to,
            ] {
                if let Some(own) = color(text) {
                    *text = glow(own).to_hex();
                }
            }
        }
        self
    }

    /// Paint it over `rect`.
    pub fn draw(&self, out: &mut Paint, rect: Rect) {
        if rect.w < 4 || rect.h < 2 {
            return;
        }
        out.fill(rect, self.bg);
        out.fill(Rect::new(rect.x, rect.y, rect.w, 1), self.bar);
        let end = rect.x + rect.w;
        let bar = |color| on(color, self.bar);
        // As the bar names the tab on show and the input mode: on their colors.
        let on_color = |color| on(readable(color), color).bold();
        let tab = format!(" {} ", self.name);
        let x = out.text_to(rect.x + 1, rect.y, end, &tab, on_color(self.tab));
        let x = out.text_to(x + 1, rect.y, end, "logs", bar(self.bar_text));
        if rect.w >= 38 {
            out.text_to(x + 2, rect.y, end, "notes", bar(self.bar_text));
            out.text_before(end - 1, rect.y, " INSERT ", on_color(self.mode));
        }
        let body = Rect::new(rect.x, rect.y + 1, rect.w, rect.h - 1);
        if self.zoomed || body.w < 22 || body.h < 4 {
            let line = if self.zoomed {
                &self.borders.zoomed
            } else {
                &self.borders.focused
            };
            self.pane(out, body, line, true);
            return;
        }
        let left = body.w * 3 / 5;
        self.pane(
            out,
            Rect::new(body.x, body.y, left, body.h),
            &self.borders.focused,
            true,
        );
        self.pane(
            out,
            Rect::new(body.x + left, body.y, body.w - left, body.h),
            &self.borders.unfocused,
            false,
        );
    }

    fn pane(&self, out: &mut Paint, rect: Rect, line: &Line, focused: bool) {
        frame(out, rect, line, self.bg);
        let inside = Rect::new(
            rect.x + 2,
            rect.y + 1,
            rect.w.saturating_sub(3),
            rect.h.saturating_sub(2),
        );
        let quiet = self.quiet();
        let fg = |color| on(color, self.bg);
        // As wide as what it prints, but for its first lines.
        let wide = if focused { 25 } else { 16 };
        if inside.h > 10 && inside.w >= wide {
            return self.full(out, inside, focused);
        }
        let accent = Ink::of(&self.borders.focused).from;
        let picked = on(self.fg, self.selection);
        // Words that fit: a cut one looks broken.
        let or = |long: &'static str, short: &'static str| {
            if width(long) <= inside.w { long } else { short }
        };
        let (greeting, end) = if inside.w >= 16 {
            ("\"bmux\"", ");")
        } else {
            ("\"b\"", ")")
        };
        let lines: Vec<Text<'_>> = if focused {
            vec![
                vec![
                    ("❯ ", fg(self.cursor).bold()),
                    (
                        if inside.w >= 14 {
                            "bat hello.rs"
                        } else {
                            "bat a.rs"
                        },
                        fg(self.fg),
                    ),
                ],
                vec![
                    ("fn ", fg(accent)),
                    ("main", fg(self.fg).bold()),
                    ("() {", fg(quiet)),
                ],
                vec![
                    ("  ", fg(self.fg)),
                    ("greet", picked),
                    ("(", fg(quiet)),
                    (greeting, fg(self.tab)),
                    (end, fg(quiet)),
                ],
                vec![("}", fg(quiet))],
                vec![("❯ ", fg(self.cursor).bold()), ("git diff", fg(self.fg))],
                vec![("- print(\"hello\");", fg(self.bad))],
                vec![("+ greet(\"bmux\");", fg(self.good))],
                vec![("❯ ", fg(self.cursor).bold()), ("cargo test", fg(self.fg))],
                vec![("greets ", fg(quiet)), ("ok", fg(self.good).bold())],
                vec![
                    ("❯ ", fg(self.cursor).bold()),
                    (" ", on(self.bg, self.cursor)),
                ],
            ]
        } else {
            vec![
                vec![(or("build ok", "build"), fg(self.fg))],
                vec![(or("42 passed", "42 ok"), fg(self.good))],
                vec![(or("0 failed", "0 bad"), fg(quiet))],
                vec![(or("watching", "ready"), fg(quiet))],
            ]
        };
        // The prompt with the cursor is always the last one shown.
        let rows = usize::from(inside.h);
        let skipped = if focused && lines.len() > rows {
            // A command goes with what it printed.
            let whole = [10, 8, 4, 1, 0].into_iter().find(|end| *end < rows);
            whole.unwrap_or(0)..lines.len() - 1
        } else {
            0..0
        };
        let shown = lines
            .iter()
            .enumerate()
            // One row short of the code with its command: the code alone.
            .filter(|(at, _)| !skipped.contains(at) || (rows == 4 && matches!(at, 1..=3)))
            .filter(|(at, _)| !(focused && rows == 4 && *at == 0))
            .map(|(_, line)| line);
        for (y, line) in (inside.y..inside.y + inside.h).zip(shown) {
            write(out, inside, y, line);
        }
    }

    fn quiet(&self) -> Rgb {
        mix(self.fg, self.bg, 0.62)
    }

    /// What a pane as large as a real one shows: a picture of it is shrunk to a card.
    fn full(&self, out: &mut Paint, inside: Rect, focused: bool) {
        let fg = |color| on(color, self.bg);
        let (text, quiet) = (fg(self.fg), fg(self.quiet()));
        let (good, bad, word) = (fg(self.good), fg(self.bad), fg(self.tab));
        let accent = fg(Ink::of(&self.borders.focused).from);
        let prompt = ("❯ ", fg(self.cursor).bold());
        // A command with what it printed stays whole.
        let parts: Vec<Vec<Text<'_>>> = if focused {
            vec![
                vec![
                    vec![prompt, ("git log --oneline -3", text)],
                    vec![("a1f3c9e ", word), ("Say hello to everyone", text)],
                    vec![("77b02d4 ", word), ("Count the greetings", text)],
                    vec![("0c9e11a ", word), ("First steps", text)],
                ],
                vec![
                    vec![prompt, ("bat hello.rs", text)],
                    vec![("fn ", accent), ("main", text.bold()), ("() {", quiet)],
                    vec![
                        ("    let ", accent),
                        ("name", text),
                        (" = ", quiet),
                        ("\"bmux\"", word),
                        (";", quiet),
                    ],
                    vec![
                        ("    ", text),
                        ("greet", on(self.fg, self.selection)),
                        ("(", quiet),
                        ("name", text),
                        (");", quiet),
                    ],
                    vec![("}", quiet)],
                ],
                vec![
                    vec![prompt, ("git diff", text)],
                    vec![("- print(\"hello\");", bad)],
                    vec![("+ greet(\"bmux\");", good)],
                ],
                vec![
                    vec![prompt, ("cargo test", text)],
                    vec![("   Compiling ", good.bold()), ("hello v0.1.0", text)],
                    vec![("test greets ... ", text), ("ok", good)],
                    vec![("test counts ... ", text), ("ok", good)],
                ],
                vec![vec![prompt, (" ", on(self.bg, self.cursor))]],
            ]
        } else {
            vec![
                vec![
                    vec![("cpu ", quiet), ("▆▆▆▆▆▆", accent), ("▆▆▆", quiet)],
                    vec![("mem ", quiet), ("▆▆▆▆", word), ("▆▆▆▆▆", quiet)],
                    vec![],
                ],
                vec![
                    vec![("build ", text), ("ok", good.bold())],
                    vec![("42 passed", good)],
                    vec![("1 failed", bad)],
                    vec![],
                    vec![("watching src", quiet)],
                ],
            ]
        };
        let mut rows: usize = parts.iter().map(Vec::len).sum();
        let mut first = 0;
        while rows > usize::from(inside.h) && first + 1 < parts.len() {
            rows -= parts[first].len();
            first += 1;
        }
        for (y, line) in (inside.y..inside.y + inside.h).zip(parts[first..].iter().flatten()) {
            write(out, inside, y, line);
        }
    }
}

/// Write `line` at row `y`, as much of it as fits into `inside`.
fn write(out: &mut Paint, inside: Rect, y: u16, line: &Text<'_>) {
    let mut x = inside.x;
    let end = inside.x + inside.w;
    for (text, style) in line {
        if x + width(text) > end {
            out.text_to(x, y, end, text, *style);
            break;
        }
        x = out.text(x, y, *text, *style);
    }
}

/// How many cells of the small window one cell of the panel shows, each way, where the window
/// around it draws pictures itself.
const FINER: u16 = 2;
/// Pictures kept, more than one screen of cards has.
const KEPT: usize = 48;

/// Shaders over a small window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Over<'a> {
    pub stack: &'a [ThemeShader],
    /// It is a window's look, not one shader to be seen.
    pub whole: bool,
}

#[derive(Debug)]
struct Picture {
    mini: Mini,
    size: (u16, u16),
    draw: PictureDraw,
    /// The look a window that draws shaders gives it.
    look: Option<Sample>,
}

impl Picture {
    fn new(mini: &Mini, (w, h): (u16, u16), look: Option<Over<'_>>) -> Option<Self> {
        let whole = Rect::new(0, 0, w * FINER, h * FINER);
        let mut out = Paint::new();
        mini.draw(&mut out, whole);
        let draw = out.shrunk((whole.w, whole.h), Rect::new(0, 0, w, h))?;
        let look = look.map(|look| {
            let cursor = on(mini.bg, mini.cursor);
            let place = out.find(whole, |cell| cell.style == cursor);
            Sample {
                picture: shown_as(&draw.id).id.as_str().to_owned(),
                stack: look.stack.to_vec(),
                whole: look.whole,
                cursor: place.map(|(x, y)| Cell { x, y }),
            }
        });
        Some(Self {
            mini: mini.clone(),
            size: (w, h),
            draw,
            look,
        })
    }

    fn has(&self, look: Option<Over<'_>>) -> bool {
        self.look.as_ref().map(|own| Over {
            stack: &own.stack,
            whole: own.whole,
        }) == look
    }
}

type Tell = Box<dyn Fn(Samples) + Send>;

/// The pictures drawn last: they are made once, not for each frame.
#[derive(Default)]
pub struct Pictures {
    kept: RefCell<Vec<Picture>>,
    /// Hears which looks go over which pictures, before the first of them is shown.
    tell: Option<Tell>,
}

impl Pictures {
    pub fn telling(tell: impl Fn(Samples) + Send + 'static) -> Self {
        Self {
            tell: Some(Box::new(tell)),
            ..Self::default()
        }
    }

    /// `mini` over an element of `w` by `h` cells, in pixels, and `look` over it. Two looks
    /// need two pictures: a look goes wherever its picture is.
    pub fn of(&self, mini: &Mini, size: (u16, u16), look: Option<Over<'_>>) -> Option<PictureDraw> {
        let mut kept = self.kept.borrow_mut();
        let found = kept
            .iter()
            .position(|one| one.size == size && one.has(look) && one.mini == *mini);
        let known = found.is_some();
        let picture = if let Some(at) = found {
            kept.remove(at)
        } else {
            Picture::new(mini, size, look)?
        };
        let draw = picture.draw.clone();
        if kept.len() == KEPT {
            kept.remove(0);
        }
        kept.push(picture);
        if !known && look.is_some() {
            self.told(&kept);
        }
        Some(draw)
    }

    fn told(&self, kept: &[Picture]) {
        if let Some(tell) = &self.tell {
            let samples = kept.iter().filter_map(|one| one.look.clone()).collect();
            tell(Samples { samples });
        }
    }

    /// The panel is closed: nothing is kept for it.
    pub fn clear(&self) {
        let kept = self.kept.take();
        if kept.iter().any(|one| one.look.is_some()) {
            self.told(&[]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::theme;
    use super::*;

    #[test]
    fn styles_are_found_by_any_of_their_names() {
        assert_eq!(style_index("double-line"), style_index("Double"));
        assert_eq!(style_index("heavy_double"), Some(4));
        assert_eq!(style_index("custom"), None);
        assert!(matches!(glyphs("nothing"), BorderGlyphs::SingleLine));
        assert!(matches!(glyphs("none"), BorderGlyphs::None));
    }

    #[test]
    fn no_word_is_cut() {
        let mini = Mini::of(&theme("one", false), &Changes::default());
        for (w, h) in [(26, 8), (40, 17), (43, 19), (52, 16), (60, 34), (80, 34)] {
            let mut out = Paint::new();
            let whole = Rect::new(0, 0, w, h);
            mini.draw(&mut out, whole);
            let cut = out.find(whole, |cell| cell.ch == Some('…'));
            assert_eq!(cut, None, "{w}x{h}");
        }
    }

    #[test]
    fn a_picture_is_made_once_and_its_look_told_before_it_shows() {
        let said = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let window = std::sync::Arc::clone(&said);
        let news = || std::mem::take(&mut *said.lock().expect("said"));
        let pictures = Pictures::telling(move |samples| {
            window.lock().expect("said").push(samples.samples);
        });
        let mini = |tab: &str| Mini {
            name: tab.to_owned(),
            ..Mini::of(&theme("one", false), &Changes::default())
        };
        let cells = |draw: &PictureDraw| draw.picture.clone().expect("cells");

        let plain = pictures.of(&mini("code"), (26, 8), None).expect("one");
        plain.validate().expect("a host takes it");
        assert_eq!((plain.shown.len(), cells(&plain).cells.len()), (8, 52 * 16));
        assert_eq!(news(), Vec::<Vec<Sample>>::new(), "it has no look");

        let stack = [ThemeShader {
            shader: "crt".to_owned(),
            ..ThemeShader::default()
        }];
        let crt = Over {
            stack: &stack,
            whole: false,
        };
        let one = pictures.of(&mini("crt"), (26, 8), Some(crt)).expect("one");
        let same = pictures.of(&mini("crt"), (26, 8), Some(crt)).expect("one");
        assert!(std::sync::Arc::ptr_eq(&cells(&one), &cells(&same)));
        assert_ne!(one.id, plain.id);
        let first = news();
        let [samples] = first.as_slice() else {
            panic!("once, not {first:?}");
        };
        assert_eq!(samples[0].picture, shown_as(&one.id).id.as_str());
        assert!(samples[0].cursor.is_some(), "for shaders that follow it");

        for at in 0..KEPT {
            pictures.of(&mini(&at.to_string()), (26, 8), None);
        }
        assert_eq!(pictures.kept.borrow().len(), KEPT);
        pictures.of(&mini("crt"), (26, 8), Some(crt));
        news();
        pictures.clear();
        assert_eq!(news(), [Vec::new()], "closed: none");
        pictures.clear();
        assert_eq!(news(), Vec::<Vec<Sample>>::new());
    }

    #[test]
    fn a_gradient_goes_from_corner_to_corner() {
        let line = Line {
            style: "thick".to_owned(),
            color: "#ffffff".to_owned(),
            gradient_from: "#ff0000".to_owned(),
            gradient_to: "#0000ff".to_owned(),
            gradient_axis: "diagonal".to_owned(),
        };
        let ink = Ink::of(&line);
        assert_eq!(ink.at((0, 0), (9, 5)), Rgb::new(255, 0, 0));
        assert_eq!(ink.at((8, 4), (9, 5)), Rgb::new(0, 0, 255));
        let plain = Ink::of(&Line {
            gradient_to: String::new(),
            ..line
        });
        assert_eq!(plain.at((3, 0), (9, 5)), Rgb::WHITE);
    }
}
