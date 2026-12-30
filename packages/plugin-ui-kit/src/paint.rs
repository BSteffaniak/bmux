//! Drawing into one element, in its own cells.

use bmux_color::Rgb;
use bmux_plugin::{
    BorderGlyphs, ExtensionRect as Rect, RenderCell, RenderColor, RenderOp, RenderStyle,
    RenderTextSpan,
};
use bmux_plugin_ui::Element;
use bmux_presentation_scene::{RenderStylePatch, StateStyle};

use crate::text::{fit, width};

/// Elements at their cells, for [`Element::place`].
pub type Placed<Msg> = Vec<(Rect, Element<Msg>)>;

#[must_use]
pub const fn paint(color: Rgb) -> RenderColor {
    RenderColor::Rgb {
        r: color.r,
        g: color.g,
        b: color.b,
    }
}

#[must_use]
pub const fn on(fg: Rgb, bg: Rgb) -> RenderStyle {
    RenderStyle::new()
        .foreground(paint(fg))
        .background(paint(bg))
}

/// What is painted at the cells of one element.
#[derive(Debug, Default)]
pub struct Paint(Vec<RenderOp>);

impl Paint {
    #[must_use]
    pub const fn new() -> Self {
        Self(Vec::new())
    }

    pub fn fill(&mut self, rect: Rect, color: Rgb) {
        if rect.w > 0 && rect.h > 0 {
            self.0.push(RenderOp::clear_rect(rect, on(color, color)));
        }
    }

    /// Returns the column after the text.
    pub fn text(&mut self, x: u16, y: u16, text: impl Into<String>, style: RenderStyle) -> u16 {
        let text = text.into();
        let end = x.saturating_add(width(&text));
        if !text.is_empty() {
            self.0.push(RenderOp::text_run(x, y, text, style));
        }
        end
    }

    /// `text` cut to end before column `end`.
    pub fn text_to(&mut self, x: u16, y: u16, end: u16, text: &str, style: RenderStyle) -> u16 {
        self.text(x, y, fit(text, end.saturating_sub(x)), style)
    }

    /// `text` that ends before column `end`.
    pub fn text_before(&mut self, end: u16, y: u16, text: &str, style: RenderStyle) -> u16 {
        let x = end.saturating_sub(width(text));
        self.text(x, y, text, style);
        x
    }

    /// `glyph` in one color for each column.
    pub fn colored(
        &mut self,
        x: u16,
        y: u16,
        glyph: char,
        styles: impl IntoIterator<Item = RenderStyle>,
    ) {
        let mut spans: Vec<RenderTextSpan> = Vec::new();
        for style in styles {
            match spans.last_mut() {
                Some(last) if last.style == style => last.text.push(glyph),
                _ => spans.push(RenderTextSpan::new(glyph, style)),
            }
        }
        if !spans.is_empty() {
            self.0.push(RenderOp::styled_text(x, y, spans));
        }
    }

    pub fn border(&mut self, rect: Rect, glyphs: BorderGlyphs, style: RenderStyle) {
        if rect.w > 1 && rect.h > 1 {
            self.0.push(RenderOp::border(rect, glyphs, style));
        }
    }

    /// Give every cell of `rect` to `change`, with its place in `rect`, and paint what it makes of
    /// them. Knows what [`Self::fill`], [`Self::text`], [`Self::colored`] and this painted
    /// there, in glyphs of one column.
    pub fn repaint(&mut self, rect: Rect, mut change: impl FnMut(u16, u16, &mut RenderCell)) {
        let blank = RenderCell::sparse(RenderStyle::default());
        let mut rows = vec![vec![blank; usize::from(rect.w)]; usize::from(rect.h)];
        let mut put = |x: u16, y: u16, cell: RenderCell| {
            let place = x.checked_sub(rect.x).zip(y.checked_sub(rect.y));
            if let Some((x, y)) = place
                && let Some(row) = rows.get_mut(usize::from(y))
                && let Some(old) = row.get_mut(usize::from(x))
            {
                *old = cell;
            }
        };
        for op in &self.0 {
            match op {
                RenderOp::ClearRect { rect, style } => {
                    for y in rect.y..rect.y.saturating_add(rect.h) {
                        for x in rect.x..rect.x.saturating_add(rect.w) {
                            put(x, y, RenderCell::new(' ', *style));
                        }
                    }
                }
                RenderOp::TextRun { x, y, text, style } => {
                    for (x, glyph) in (*x..).zip(text.chars()) {
                        put(x, *y, RenderCell::new(glyph, *style));
                    }
                }
                RenderOp::StyledText { x, y, spans } => {
                    let glyphs = spans
                        .iter()
                        .flat_map(|span| span.text.chars().map(|glyph| (glyph, span.style)));
                    for (x, (glyph, style)) in (*x..).zip(glyphs) {
                        put(x, *y, RenderCell::new(glyph, style));
                    }
                }
                RenderOp::CellGrid { x, y, rows } => {
                    for (y, row) in (*y..).zip(rows) {
                        for (x, cell) in (*x..).zip(row) {
                            put(x, y, cell.clone());
                        }
                    }
                }
                _ => {}
            }
        }
        for (y, row) in (0..).zip(&mut rows) {
            for (x, cell) in (0..).zip(row) {
                change(x, y, cell);
            }
        }
        self.0.push(RenderOp::CellGrid {
            x: rect.x,
            y: rect.y,
            rows,
        });
    }

    pub fn push(&mut self, op: RenderOp) {
        self.0.push(op);
    }

    #[must_use]
    pub fn done<Msg>(self) -> Element<Msg> {
        Element::canvas(self.0).fill()
    }
}

/// Everything under the pointer turns to `color`.
#[must_use]
pub fn hover<Msg>(element: Element<Msg>, color: Rgb) -> Element<Msg> {
    kept_hover(element, color, &[])
}

/// [`hover`], except for what is painted in the styles `kept`.
#[must_use]
pub fn kept_hover<Msg>(
    mut element: Element<Msg>,
    color: Rgb,
    kept: &[RenderStyle],
) -> Element<Msg> {
    for style in kept {
        element = element.hover(StateStyle::swap(*style, *style));
    }
    element.hover(StateStyle::all(RenderStylePatch {
        bg: Some(paint(color)),
        ..RenderStylePatch::default()
    }))
}
