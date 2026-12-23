//! Painting a buffer's cells in few drawing calls, decided without a DOM so it is tested
//! natively.
//!
//! Every call a WASM module makes on a Canvas context crosses into JavaScript, so cells are
//! merged: one rectangle per run of one background, one text per row and style. The result
//! must look like cells painted one by one, each glyph at its cell's left edge and clipped to
//! its cell. So a glyph joins a run only when it is a plain character, measured in this font
//! to advance like the others and to keep its ink inside the cell; ligatures and kerning are
//! turned off for runs. Every other cluster (wide, combining, emoji, overhanging) is drawn
//! alone under its own clip.
use std::collections::BTreeMap;

use bmux_tui::{
    buffer::Buffer,
    style::{Color, Modifier, UnderlineKind},
};

/// How one cell is painted.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CellPaint {
    Skip,
    Full,
    Glyph,
}

/// The pixel size of a cell and where its text sits.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CellMetrics {
    pub width: f64,
    pub height: f64,
    pub baseline: f64,
}

/// The variant of the renderer's font a glyph uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Face {
    pub bold: bool,
    pub italic: bool,
}

/// A symbol as the font draws it at the origin, in pixels: its advance and how far its ink
/// reaches from the origin on each side.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Glyph {
    pub advance: f64,
    pub left: f64,
    pub right: f64,
    pub ascent: f64,
    pub descent: f64,
}

/// How the following text is shaped.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Shaping {
    /// One cluster, with everything the font does for it.
    Cluster,
    /// Independent characters, each `spacing` pixels further on than its advance.
    Run { spacing: f64 },
}

/// The drawing calls painting cells takes. Setters keep their value until set again.
pub trait Surface {
    type Error;
    /// Whether [`Shaping::Run`] is supported; without it every glyph is drawn alone.
    fn draws_runs(&self) -> bool;
    /// Measure `symbol` as [`Shaping::Cluster`] text, leaving the drawing state alone.
    fn measure(&mut self, face: Face, symbol: &str) -> Result<Glyph, Self::Error>;
    fn set_fill(&mut self, css: &str);
    fn set_face(&mut self, face: Face);
    fn set_shaping(&mut self, shaping: Shaping) -> Result<(), Self::Error>;
    fn set_alpha(&mut self, alpha: f64);
    fn fill_rect(&mut self, x: f64, y: f64, width: f64, height: f64);
    fn fill_text(&mut self, text: &str, x: f64, y: f64) -> Result<(), Self::Error>;
    /// Clip to a rectangle until [`Self::unclip`], which also restores what was set since.
    fn clip(&mut self, x: f64, y: f64, width: f64, height: f64);
    fn unclip(&mut self);
}

/// Text further than this from its cell, in pixels, is not merged.
const DRIFT: f64 = 1.0 / 16.0;

/// Whether a character may join a run at all: printable, one column, left to right, never
/// joined or reordered with its neighbours, and never an emoji.
const fn plain(character: char) -> bool {
    matches!(character,
        ' '..='~' | '\u{a1}'..='\u{ac}' | '\u{ae}'..='\u{2af}' | '\u{370}'..='\u{482}'
        | '\u{48a}'..='\u{52f}' | '\u{2010}'..='\u{2027}' | '\u{2500}'..='\u{259f}'
        | '\u{2800}'..='\u{28ff}')
        // Emoji when the font says so.
        && !matches!(character, '\u{a9}' | '\u{ae}')
        // Spacing accents, which fonts fit to the letter before them whatever is turned off.
        && !matches!(character, '`' | '\u{a8}' | '\u{af}' | '\u{b4}' | '\u{b8}')
}

/// Where a glyph can be drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fit {
    /// In a run without a clip: its ink stays in its cell.
    Inside,
    /// In a run clipped to its row: its ink stays in its column.
    Row,
    /// Only alone, clipped to its cell.
    Cell,
}

/// What is known of one face at the current font and cell size.
struct FaceMetrics {
    /// The measurements every merged glyph must advance like.
    reference: Glyph,
    /// Added to each advance so glyphs land on their cells.
    spacing: f64,
    fits: BTreeMap<char, Fit>,
    /// Whether `reference` was measured for the current paint.
    current: bool,
}

/// Which glyphs fit in runs, measured once per font and cell size.
#[derive(Default)]
pub struct Faces {
    key: Option<(String, CellMetrics)>,
    known: BTreeMap<Face, FaceMetrics>,
}

impl Faces {
    /// Start a paint with `font` and `metrics`, forgetting measurements made with others.
    fn begin(&mut self, font: &str, metrics: CellMetrics) {
        if !self
            .key
            .as_ref()
            .is_some_and(|(known, at)| known == font && *at == metrics)
        {
            self.known.clear();
            self.key = Some((font.to_owned(), metrics));
        }
        for face in self.known.values_mut() {
            face.current = false;
        }
    }

    /// `face`, measured again on each paint: a web font may have replaced it.
    fn face<S: Surface>(
        &mut self,
        surface: &mut S,
        face: Face,
        metrics: CellMetrics,
        columns: f64,
    ) -> Result<&mut FaceMetrics, S::Error> {
        if !self.known.get(&face).is_some_and(|known| known.current) {
            let reference = surface.measure(face, "M")?;
            match self.known.get_mut(&face) {
                Some(known) if known.reference == reference => known.current = true,
                _ => {
                    let spacing = metrics.width - reference.advance;
                    let spacing = if spacing.abs() * columns > DRIFT {
                        spacing
                    } else {
                        0.0
                    };
                    self.known.insert(
                        face,
                        FaceMetrics {
                            reference,
                            spacing,
                            fits: BTreeMap::new(),
                            current: true,
                        },
                    );
                }
            }
        }
        // Present: found current or inserted above.
        Ok(self.known.get_mut(&face).expect("measured face"))
    }

    /// Where `character` in `face` can be drawn, and its face's spacing.
    fn fit<S: Surface>(
        &mut self,
        surface: &mut S,
        face: Face,
        character: char,
        metrics: CellMetrics,
        columns: f64,
    ) -> Result<(Fit, f64), S::Error> {
        let known = self.face(surface, face, metrics, columns)?;
        if let Some(fit) = known.fits.get(&character) {
            return Ok((*fit, known.spacing));
        }
        let glyph = surface.measure(face, character.encode_utf8(&mut [0; 4]))?;
        // Columns are compared in whole pixels: browsers round ink bounds out, and a glyph
        // reaching into a pixel its cell shares with the next one stays there.
        let fit = if (glyph.advance - known.reference.advance).abs() * columns > DRIFT
            || glyph.left > 0.0
            || glyph.right > metrics.width.ceil()
        {
            Fit::Cell
        } else if glyph.ascent > metrics.baseline
            || glyph.descent > metrics.height - metrics.baseline
        {
            Fit::Row
        } else {
            Fit::Inside
        };
        known.fits.insert(character, fit);
        Ok((fit, known.spacing))
    }
}

/// A surface with the state set on it, so nothing is set twice.
struct Pen<'surface, S> {
    surface: &'surface mut S,
    fill: Option<u32>,
    face: Option<Face>,
    dim: Option<bool>,
    shaping: Option<Shaping>,
}

impl<S: Surface> Pen<'_, S> {
    fn fill(&mut self, color: u32) {
        if self.fill != Some(color) {
            self.surface.set_fill(&format!("#{color:06x}"));
            self.fill = Some(color);
        }
    }
    fn dim(&mut self, dim: bool) {
        if self.dim != Some(dim) {
            self.surface.set_alpha(if dim { 0.5 } else { 1.0 });
            self.dim = Some(dim);
        }
    }
    fn text(&mut self, style: TextStyle) {
        if self.face != Some(style.face) {
            self.surface.set_face(style.face);
            self.face = Some(style.face);
        }
        self.fill(style.color);
        self.dim(style.dim);
    }
    fn shaping(&mut self, shaping: Shaping) -> Result<(), S::Error> {
        if self.shaping != Some(shaping) {
            self.surface.set_shaping(shaping)?;
            self.shaping = Some(shaping);
        }
        Ok(())
    }
    fn clipped_text(&mut self, text: &str, at: [f64; 4], baseline: f64) -> Result<(), S::Error> {
        let [x, y, width, height] = at;
        self.surface.clip(x, y, width, height);
        let drawn = self.surface.fill_text(text, x, y + baseline);
        self.surface.unclip();
        drawn
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct TextStyle {
    face: Face,
    color: u32,
    dim: bool,
}

/// One row's text of one style, with a space in every other column up to its last glyph.
struct TextRun {
    style: TextStyle,
    spacing: f64,
    start: u16,
    columns: u16,
    text: String,
    clip: bool,
}

/// A horizontal run of cells filled with one color.
#[derive(Clone, Copy)]
struct Bar {
    color: u32,
    dim: bool,
    start: u16,
    end: u16,
    top: f64,
    height: f64,
}

impl Bar {
    /// Extend `open` with `next` when they are one bar, or fill `open` and start over.
    fn push<S: Surface>(open: &mut Option<Self>, next: Self, pen: &mut Pen<'_, S>, width: f64) {
        if let Some(bar) = open
            && bar.end == next.start
            && bar.color == next.color
            && bar.dim == next.dim
        {
            bar.end = next.end;
            return;
        }
        Self::flush(open, pen, width);
        *open = Some(next);
    }
    fn flush<S: Surface>(open: &mut Option<Self>, pen: &mut Pen<'_, S>, width: f64) {
        if let Some(bar) = open.take()
            && bar.height > 0.0
        {
            pen.fill(bar.color);
            pen.dim(bar.dim);
            pen.surface.fill_rect(
                f64::from(bar.start) * width,
                bar.top,
                f64::from(bar.end - bar.start) * width,
                bar.height,
            );
        }
    }
}

/// The color cells without a background of their own are painted.
pub const DEFAULT_BACKGROUND: u32 = 0x10_10_10;

/// Paint `buffer`'s cells with their area's top left at 0, 0: backgrounds and glyphs of
/// `Full` cells, glyphs alone of `Glyph` cells. `base` says the surface already shows
/// [`DEFAULT_BACKGROUND`] under every `Full` cell. `font` identifies what `surface` draws
/// text with. What was set on `surface` is left as the last call set it.
pub fn paint_cells<S: Surface>(
    surface: &mut S,
    faces: &mut Faces,
    font: &str,
    metrics: CellMetrics,
    buffer: &Buffer,
    base: bool,
    mode: impl Fn(usize) -> CellPaint,
) -> Result<(), S::Error> {
    let area = buffer.area();
    if area.width == 0 {
        return Ok(());
    }
    faces.begin(font, metrics);
    let mut pen = Pen {
        surface,
        fill: None,
        face: None,
        dim: None,
        shaping: None,
    };
    let columns = usize::from(area.width);
    // All physical backgrounds are complete before drawing wide glyphs.
    for (row, cells) in (0..area.height).zip(buffer.cells().chunks_exact(columns)) {
        let mut open = None;
        for (column, cell) in (0..area.width).zip(cells) {
            if mode(usize::from(row) * columns + usize::from(column)) != CellPaint::Full {
                continue;
            }
            let color = if cell.style.modifiers.contains(Modifier::REVERSED) {
                rgb(cell.style.fg.unwrap_or(Color::Default), true)
            } else {
                rgb(cell.style.bg.unwrap_or(Color::Default), false)
            };
            if base && color == DEFAULT_BACKGROUND {
                continue;
            }
            let bar = Bar {
                color,
                dim: false,
                start: column,
                end: column + 1,
                top: f64::from(row) * metrics.height,
                height: metrics.height,
            };
            Bar::push(&mut open, bar, &mut pen, metrics.width);
        }
        Bar::flush(&mut open, &mut pen, metrics.width);
    }
    let mut runs = Vec::new();
    for (row, cells) in (0..area.height).zip(buffer.cells().chunks_exact(columns)) {
        let y = f64::from(row) * metrics.height;
        let shown =
            |column: u16| mode(usize::from(row) * columns + usize::from(column)) != CellPaint::Skip;
        for (column, cell) in (0..area.width).zip(cells) {
            if !shown(column)
                || cell.is_wide_continuation()
                || cell.style.modifiers.contains(Modifier::HIDDEN)
                || matches!(cell.symbol.as_str(), "" | " ")
            {
                continue;
            }
            let symbol = cell.symbol.as_str();
            let style = text_style(&cell.style);
            let character = single(symbol).filter(|_| cell.width() == 1);
            if let Some(character) = character.filter(|character| plain(*character))
                && pen.surface.draws_runs()
            {
                let across = f64::from(area.width);
                let (fit, spacing) =
                    faces.fit(pen.surface, style.face, character, metrics, across)?;
                if fit != Fit::Cell {
                    let gaps = faces.fit(pen.surface, style.face, ' ', metrics, across)?;
                    let open = runs.iter_mut().find(|run: &&mut TextRun| {
                        run.style == style
                            && (run.start + run.columns == column || gaps.0 != Fit::Cell)
                    });
                    let run = if let Some(run) = open {
                        run
                    } else {
                        runs.push(TextRun {
                            style,
                            spacing,
                            start: column,
                            columns: 0,
                            text: String::new(),
                            clip: false,
                        });
                        let last = runs.len() - 1;
                        &mut runs[last]
                    };
                    while run.start + run.columns < column {
                        run.text.push(' ');
                        run.columns += 1;
                    }
                    run.text.push(character);
                    run.columns += 1;
                    run.clip |= fit == Fit::Row;
                    continue;
                }
            }
            pen.text(style);
            // One character is shaped the same either way.
            if character.is_none() || pen.shaping.is_none() {
                pen.shaping(Shaping::Cluster)?;
            }
            let width = f64::from(cell.width()) * metrics.width;
            let at = [f64::from(column) * metrics.width, y, width, metrics.height];
            pen.clipped_text(symbol, at, metrics.baseline)?;
        }
        for run in runs.drain(..) {
            pen.text(run.style);
            pen.shaping(Shaping::Run {
                spacing: run.spacing,
            })?;
            let x = f64::from(run.start) * metrics.width;
            if run.clip {
                let width = f64::from(run.columns) * metrics.width;
                let at = [x, y, width, metrics.height];
                pen.clipped_text(&run.text, at, metrics.baseline)?;
            } else {
                pen.surface.fill_text(&run.text, x, y + metrics.baseline)?;
            }
        }
        // Each cell's lines cross its own glyph only, which is drawn by now.
        paint_lines(
            &mut pen,
            metrics,
            y,
            (0..area.width)
                .zip(cells)
                .filter(|(column, cell)| shown(*column) && !cell.is_wide_continuation())
                .map(|(column, cell)| (column, cell.width(), cell.style)),
        );
    }
    Ok(())
}

/// Paint one row's underlines and strikethroughs, `y` pixels down.
fn paint_lines<S: Surface>(
    pen: &mut Pen<'_, S>,
    metrics: CellMetrics,
    y: f64,
    cells: impl Iterator<Item = (u16, u8, bmux_tui::style::Style)>,
) {
    // One open bar per kind of line, kept inside the cell when it is very low.
    let line = |down: f64| {
        let top = down.max(0.0);
        (y + top, (down + 1.0).min(metrics.height) - top)
    };
    let places = [
        line(metrics.height - 2.0),
        line(metrics.height - 4.0),
        line(metrics.height * 0.5),
    ];
    let mut open = [None; 3];
    for (column, width, style) in cells {
        let modifiers = style.modifiers;
        if modifiers.contains(Modifier::HIDDEN) {
            continue;
        }
        let text = text_style(&style);
        let underline = modifiers.underline_kind().map(|kind| {
            // Styled underlines are drawn as single ones (double as two), in the underline
            // color when one is set.
            let color = style
                .underline_color
                .map_or(text.color, |color| rgb(color, true));
            (kind == UnderlineKind::Double, color)
        });
        let colors = [
            underline.map(|(_, color)| color),
            underline.and_then(|(double, color)| double.then_some(color)),
            modifiers
                .contains(Modifier::CROSSED_OUT)
                .then_some(text.color),
        ];
        for ((open, color), (top, height)) in open.iter_mut().zip(colors).zip(places) {
            if let Some(color) = color {
                let bar = Bar {
                    color,
                    dim: text.dim,
                    start: column,
                    end: column + u16::from(width),
                    top,
                    height,
                };
                Bar::push(open, bar, pen, metrics.width);
            }
        }
    }
    for open in &mut open {
        Bar::flush(open, pen, metrics.width);
    }
}

fn text_style(style: &bmux_tui::style::Style) -> TextStyle {
    let modifiers = style.modifiers;
    TextStyle {
        face: Face {
            bold: modifiers.contains(Modifier::BOLD),
            italic: modifiers.contains(Modifier::ITALIC),
        },
        color: if modifiers.contains(Modifier::REVERSED) {
            rgb(style.bg.unwrap_or(Color::Default), false)
        } else {
            rgb(style.fg.unwrap_or(Color::Default), true)
        },
        dim: modifiers.contains(Modifier::DIM),
    }
}

/// `symbol`'s only character, if it has just one.
fn single(symbol: &str) -> Option<char> {
    let mut characters = symbol.chars();
    characters.next().filter(|_| characters.next().is_none())
}

/// The `0xrrggbb` value of `color`.
fn rgb(color: Color, foreground: bool) -> u32 {
    const ANSI: [u32; 16] = [
        0x00_00_00, 0xcd_00_00, 0x00_cd_00, 0xcd_cd_00, 0x00_00_ee, 0xcd_00_cd, 0x00_cd_cd,
        0xe5_e5_e5, 0x7f_7f_7f, 0xff_00_00, 0x00_ff_00, 0xff_ff_00, 0x5c_5c_ff, 0xff_00_ff,
        0x00_ff_ff, 0xff_ff_ff,
    ];
    let pack = |r: u8, g: u8, b: u8| u32::from_be_bytes([0, r, g, b]);
    let index = match color {
        Color::Default if foreground => return 0xe5_e5_e5,
        Color::Default => return DEFAULT_BACKGROUND,
        Color::Rgb(r, g, b) => return pack(r, g, b),
        Color::Indexed(index) => index,
        Color::Black => 0,
        Color::Red => 1,
        Color::Green => 2,
        Color::Yellow => 3,
        Color::Blue => 4,
        Color::Magenta => 5,
        Color::Cyan => 6,
        Color::White => 7,
        Color::BrightBlack => 8,
        Color::BrightRed => 9,
        Color::BrightGreen => 10,
        Color::BrightYellow => 11,
        Color::BrightBlue => 12,
        Color::BrightMagenta => 13,
        Color::BrightCyan => 14,
        Color::BrightWhite => 15,
    };
    if index < 16 {
        return ANSI[usize::from(index)];
    }
    if index >= 232 {
        let gray = 8 + (index - 232) * 10;
        return pack(gray, gray, gray);
    }
    let index = index - 16;
    let levels = [0, 95, 135, 175, 215, 255];
    pack(
        levels[usize::from(index / 36)],
        levels[usize::from(index / 6 % 6)],
        levels[usize::from(index % 6)],
    )
}
