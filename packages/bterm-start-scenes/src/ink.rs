//! Letters, the bterm name and the pictures of sessions, drawn once and kept.

use std::sync::Arc;

use bmux_canvas::{Canvas2d, FontData, FontSet, LineCap, LineJoin, SystemFonts};
use bmux_fonts::{FontPreset, FontStyle, bundled_fonts_for_preset};
use bmux_gpu::wgpu;
use bmux_start_screen::{Color, Pane, Picture};

/// The letters of the panes, which bterm brings along.
const CODE: &str = "bterm code";
/// The letters of everything else: Outfit, in the weights that are used (see `README.md`). What
/// it has no letters for comes from the system's fonts.
const WORDS: &str = "bterm words";
const OUTFIT: [(f32, &[u8]); 4] = [
    (300.0, include_bytes!("../assets/Outfit-200.ttf")),
    (400.0, include_bytes!("../assets/Outfit-400.ttf")),
    (500.0, include_bytes!("../assets/Outfit-500.ttf")),
    (600.0, include_bytes!("../assets/Outfit-600.ttf")),
];

/// Pixels on the GPU to draw with.
#[derive(Clone, Debug)]
pub struct Ink {
    pub size: [u32; 2],
    pub bind: wgpu::BindGroup,
}

/// Premultiplied pixels.
pub struct Pixels {
    pub size: [u32; 2],
    pub rgba: Vec<u8>,
    /// Colours as a screen has them; without, white of the pixel's opacity.
    pub colored: bool,
}

impl Pixels {
    fn of(canvas: &Canvas2d, colored: bool) -> Self {
        let mut rgba = canvas.surface().data.clone();
        if !colored {
            for pixel in rgba.as_chunks_mut::<4>().0 {
                let opacity = pixel[3];
                pixel[..3].fill(opacity);
            }
        }
        Self {
            size: [canvas.width(), canvas.height()],
            rgba,
            colored,
        }
    }
}

/// Which letters words are set in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Face {
    /// Those of everything around sessions.
    Words,
    /// Those of a terminal, each as wide as the others.
    Code,
}

/// How words are set.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Type {
    pub pixels: f32,
    pub weight: u16,
    /// Between letters, in parts of the size.
    pub tracking: f32,
    pub face: Face,
}

/// Draws letters and pictures.
pub struct Pen {
    fonts: Arc<FontSet>,
}

impl Pen {
    pub fn new() -> Self {
        let mut fonts = FontSet::new(Arc::new(SystemFonts::load()));
        for font in bundled_fonts_for_preset(FontPreset::GhosttyNerd) {
            let weight = match font.style {
                FontStyle::Bold | FontStyle::BoldItalic => 700.0,
                FontStyle::Regular | FontStyle::Italic => 400.0,
            };
            let italic = matches!(font.style, FontStyle::Italic | FontStyle::BoldItalic);
            let data = FontData {
                data: Arc::from(font.data),
                index: 0,
            };
            fonts.register(CODE, data, weight, italic);
        }
        for (weight, font) in OUTFIT {
            let data = FontData {
                data: Arc::from(font),
                index: 0,
            };
            fonts.register(WORDS, data, weight, false);
        }
        Self {
            fonts: Arc::new(fonts),
        }
    }

    fn canvas(&self, width: u32, height: u32) -> Canvas2d {
        let mut canvas = Canvas2d::new(width.max(1), height.max(1));
        canvas.set_font_provider(self.fonts.clone());
        canvas
    }

    /// `text` in white, its baseline three quarters down.
    pub fn words(&self, text: &str, set: Type) -> Pixels {
        let family = match set.face {
            Face::Words => WORDS,
            Face::Code => CODE,
        };
        let font = format!("{} {}px \"{family}\", system-ui", set.weight, set.pixels);
        let tracking = format!("{}px", set.pixels * set.tracking);
        let dress = |canvas: &mut Canvas2d| {
            canvas.set_font(&font);
            canvas.set_letter_spacing(&tracking);
            canvas.set_fill_color("white");
        };
        let mut canvas = self.canvas(1, 1);
        dress(&mut canvas);
        let width = canvas.measure_text(text).width + f64::from(set.pixels) * 0.4;
        let height = f64::from(set.pixels) * 1.6;
        let mut canvas = self.canvas(whole(width), whole(height));
        dress(&mut canvas);
        let left = f64::from(set.pixels) * 0.2;
        canvas.fill_text(text, left, (height * 0.75).round(), None);
        Pixels::of(&canvas, false)
    }

    /// What a session looks like, `width` pixels wide.
    pub fn picture(&self, picture: &Picture, size: [u32; 2], known: bool) -> Pixels {
        let mut canvas = self.canvas(size[0], size[1]);
        let [width, height] = size.map(f64::from);
        canvas.set_fill_color(if known { "#090d12" } else { "#0a0f15" });
        canvas.fill_rect(0.0, 0.0, width, height);
        let cell = [
            width / f64::from(picture.columns.max(1)),
            height / f64::from(picture.rows.max(1)),
        ];
        for pane in &picture.panes {
            self.pane(&mut canvas, picture, pane, cell, known);
        }
        Pixels::of(&canvas, true)
    }

    fn pane(
        &self,
        canvas: &mut Canvas2d,
        picture: &Picture,
        pane: &Pane,
        [cw, ch]: [f64; 2],
        known: bool,
    ) {
        let left = f64::from(pane.column) * cw;
        let top = f64::from(pane.row) * ch;
        let width = f64::from(pane.columns) * cw;
        let height = f64::from(pane.rows) * ch;
        // The rules between panes; the picture's own edge is the card's.
        canvas.set_fill_color("#1d2731");
        let rule = (cw * 0.16).max(1.0);
        if pane.column + pane.columns < picture.columns {
            canvas.fill_rect(left + width - rule, top, rule, height);
        }
        if pane.row + pane.rows < picture.rows {
            canvas.fill_rect(left, top + height - rule, width, rule);
        }
        // JetBrains Mono's letters are three fifths of their size wide.
        let pixels = (cw / 0.6).min(ch / 1.2);
        canvas.set_font(&format!("400 {pixels}px \"{CODE}\""));
        let baseline = ch * 0.76;
        if !known {
            let size = pixels * 1.5;
            canvas.set_font(&format!("400 {size}px \"{CODE}\""));
            canvas.set_fill_color("#5b7384");
            let text = canvas.measure_text(&pane.program).width;
            canvas.fill_text(
                &pane.program,
                left + (width - text) / 2.0,
                top + height / 2.0 + size * 0.35,
                None,
            );
            return;
        }
        // Letters keep to their columns where cells are wider than they are.
        canvas.set_letter_spacing(&format!("{}px", pixels.mul_add(-0.6, cw)));
        for text in &pane.text {
            let Color(r, g, b) = text.color;
            canvas.set_fill_color(&format!("rgb({r}, {g}, {b})"));
            let x = left + f64::from(text.column) * cw;
            let y = top + f64::from(text.row) * ch + baseline;
            canvas.fill_text(&text.text, x, y, None);
        }
        if let Some((column, row)) = pane.cursor {
            canvas.set_fill_color("#ffb870");
            let x = left + f64::from(column) * cw;
            canvas.fill_rect(x, top + f64::from(row) * ch, cw, ch);
        }
    }
}

/// One letter of the bterm name: where it stands, in heights of a small letter from the name's
/// left edge, and its pixels, with room around them.
pub struct Letter {
    pub left: f32,
    pub width: f32,
    pub pixels: Pixels,
}

/// Room around a letter, and from the top of tall ones to that of small ones.
pub const LETTER_ROOM: f32 = 0.2;
pub const LETTER_RISE: f32 = 0.62;
/// The width of the name without its cursor.
pub const NAME_WIDTH: f32 = 6.56;

/// The letters of bterm's name, a small one `height` pixels tall: circles and straight lines of
/// one width, as a compass and a ruler make them.
pub fn name(height: f32) -> Vec<Letter> {
    use std::f64::consts::{FRAC_PI_2, PI};
    type Drawing = fn(&mut Canvas2d) -> Result<(), bmux_canvas::CanvasError>;
    let b: Drawing = |c| {
        c.move_to(0.0, -0.52);
        c.line_to(0.0, 0.5);
        c.arc(0.5, 0.5, 0.5, PI, PI * 3.0, false)
    };
    let t: Drawing = |c| {
        c.move_to(0.3, -0.36);
        c.line_to(0.3, 0.68);
        c.arc(0.62, 0.68, 0.32, PI, FRAC_PI_2, true)?;
        c.line_to(0.72, 1.0);
        c.move_to(0.0, 0.0);
        c.line_to(0.72, 0.0);
        Ok(())
    };
    let e: Drawing = |c| {
        c.move_to(0.0, 0.5);
        c.line_to(1.0, 0.5);
        c.arc(0.5, 0.5, 0.5, 0.0, PI * 0.27, true)
    };
    let r: Drawing = |c| {
        c.move_to(0.0, 0.0);
        c.line_to(0.0, 1.0);
        c.move_to(0.0, 0.5);
        c.arc(0.5, 0.5, 0.5, PI, PI * 1.56, false)
    };
    let m: Drawing = |c| {
        c.move_to(0.0, 1.0);
        c.line_to(0.0, 0.0);
        c.move_to(0.0, 0.37);
        c.arc(0.37, 0.37, 0.37, PI, PI * 2.0, false)?;
        c.line_to(0.74, 1.0);
        c.move_to(0.74, 0.37);
        c.arc(1.11, 0.37, 0.37, PI, PI * 2.0, false)?;
        c.line_to(1.48, 1.0);
        Ok(())
    };
    let gap = 0.44;
    let mut left = 0.0_f32;
    let mut letters = Vec::new();
    for (width, draw) in [(1.0, b), (0.72, t), (1.0, e), (0.6, r), (1.48, m)] {
        let [wide, tall] = [
            width + 2.0 * LETTER_ROOM,
            1.0 + LETTER_RISE + 2.0 * LETTER_ROOM,
        ];
        let mut canvas = Canvas2d::new(
            whole(f64::from(wide * height)),
            whole(f64::from(tall * height)),
        );
        canvas.scale(f64::from(height), f64::from(height));
        canvas.translate(f64::from(LETTER_ROOM), f64::from(LETTER_ROOM + LETTER_RISE));
        canvas.set_stroke_color("white");
        canvas.set_line_width(0.135);
        canvas.set_line_cap(LineCap::Round);
        canvas.set_line_join(LineJoin::Round);
        canvas.begin_path();
        // The arcs are of fixed, positive radii.
        draw(&mut canvas).expect("a circle has a radius");
        canvas.stroke();
        letters.push(Letter {
            left,
            width,
            pixels: Pixels::of(&canvas, false),
        });
        left += width + gap;
    }
    letters
}

/// A size in whole pixels.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // clamped to what fits
fn whole(size: f64) -> u32 {
    size.ceil().clamp(1.0, 8192.0) as u32
}
