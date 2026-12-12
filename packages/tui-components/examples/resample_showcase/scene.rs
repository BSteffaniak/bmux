//! The resample showcase's scene: a live component recorded into a picture each frame and drawn
//! through a projection the user controls, with clicks inverse-mapped into the picture.

use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};

use bmux_keyboard::KeyCode;
use bmux_tui::component::{Component, Constraints, EventCx, LayoutCx};
use bmux_tui::event::{Event, MouseButton, MouseEvent, MouseEventKind};
use bmux_tui::geometry::{Point, Rect, Size};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::picture::{Picture, ReplayPath};
use bmux_tui::projection::{Projection, ProjectionClass, ProjectionError};
use bmux_tui::resample::{
    ColorSummary, GlyphSummary, PictureMapping, ResampleOptions, SubcellGlyphs,
};
use bmux_tui::style::{Color, Modifier, Style};
use bmux_tui_components::chart::ChartPoint;
use bmux_tui_components::scroll_view::ScrollViewState;
use bmux_tui_components::table::{TableRow, TableState};

use crate::support::samples::{self, Body, Panel};
use crate::support::{self, Handled};

/// The recorded component's size.
pub const SOURCE: Size = Size::new(46, 14);

/// How long one spin step lasts.
const SPIN_STEP: Duration = Duration::from_millis(50);

/// The HUD's entries at their widest.
pub const HUD: &support::Hud<'static> = &[
    ("", "IntegerTranslate"),
    ("scale", "10.00"),
    ("angle", "359°"),
    ("skew", "-1.0/-1.0"),
    ("tilt", "off"),
    ("glyphs", "representative"),
    ("colours", "dominant"),
    ("sample", "release notes"),
    ("path", "operations"),
    ("pointer -> picture cell", "199,59 -> 99,29"),
    ("selected row", "12"),
];

/// The help, most important first.
pub const KEYS: &support::Keys<'static> = &[
    ("q/Esc", "quit"),
    ("Tab", "sample"),
    ("+/- wheel", "scale"),
    ("r/R", "rotate"),
    ("k/K j/J", "skew"),
    ("p", "tilt"),
    ("space", "spin"),
    ("g", "glyphs"),
    ("c", "colours"),
    ("0", "reset"),
    ("drag", "pan"),
    ("click", "select"),
];

/// What the picture shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sample {
    /// The orders table (clicks select rows).
    Table,
    /// Source code.
    Code,
    /// A line chart.
    Chart,
    /// Styled text.
    Text,
}

impl Sample {
    const ALL: [Self; 4] = [Self::Table, Self::Code, Self::Chart, Self::Text];

    const fn title(self) -> &'static str {
        match self {
            Self::Table => "orders",
            Self::Code => "pipeline.rs",
            Self::Chart => "revenue",
            Self::Text => "release notes",
        }
    }

    const fn tone(self) -> Color {
        match self {
            Self::Table => Color::Rgb(110, 210, 140),
            Self::Code => Color::Rgb(230, 180, 90),
            Self::Chart => Color::Rgb(240, 120, 150),
            Self::Text => Color::Rgb(180, 140, 250),
        }
    }

    fn next(self, step: isize) -> Self {
        let at = Self::ALL.iter().position(|s| *s == self).unwrap_or(0);
        let len = Self::ALL.len().cast_signed();
        Self::ALL[usize::try_from((at.cast_signed() + step).rem_euclid(len)).unwrap_or(0)]
    }
}

/// The glyph summaries `g` cycles through.
pub const GLYPHS: [(GlyphSummary, &str); 7] = [
    (GlyphSummary::Auto, "auto"),
    (GlyphSummary::Representative, "representative"),
    (GlyphSummary::Density, "density"),
    (GlyphSummary::Subcell(SubcellGlyphs::Braille), "braille"),
    (GlyphSummary::Subcell(SubcellGlyphs::Quadrant), "quadrants"),
    (GlyphSummary::Subcell(SubcellGlyphs::Sextant), "sextants"),
    (
        GlyphSummary::Subcell(SubcellGlyphs::HalfBlock),
        "half blocks",
    ),
];

/// A drag in progress: where it started and the pan then.
#[derive(Debug, Clone, Copy)]
struct Drag {
    start: Point,
    pan: (i32, i32),
    moved: bool,
}

/// What the last paint drew, for routing the next events through the same mapping.
#[derive(Debug, Clone, Copy)]
pub struct Painted {
    /// The mapping the picture was drawn with.
    pub mapping: PictureMapping,
    /// How it was drawn.
    pub path: ReplayPath,
}

/// The showcase: the sample components' caller-owned state and the projection's controls.
pub struct Resample {
    /// What the picture shows.
    pub sample: Sample,
    rows: Vec<TableRow>,
    table: RefCell<TableState>,
    lines: Vec<bmux_tui::text::Line>,
    scroll: Cell<ScrollViewState>,
    series: Vec<ChartPoint>,
    /// Uniform scale.
    pub scale: f64,
    /// Rotation, in degrees clockwise.
    pub degrees: f64,
    /// Shear along x, in tenths.
    pub skew_x: i32,
    /// Shear along y, in tenths.
    pub skew_y: i32,
    /// Perspective tilt.
    pub tilt: bool,
    /// The slow spin is running.
    pub spinning: bool,
    /// Whole-cell pan of the picture's centre.
    pub pan: (i32, i32),
    /// Index into [`GLYPHS`].
    pub glyphs: usize,
    /// Average 24-bit colours of minified cells instead of the dominant one.
    pub average: bool,
    /// The picture cell last clicked (highlighted in the picture).
    pub highlight: Option<Point>,
    /// The terminal cell under the pointer and the picture cell it shows.
    pub hover: Option<(Point, Option<Point>)>,
    /// The last paint's mapping.
    pub painted: Option<Painted>,
    /// Why the projection was refused, if it was.
    pub error: Option<ProjectionError>,
    drag: Option<Drag>,
}

impl Resample {
    /// The showcase at the identity projection, showing the table.
    #[must_use]
    pub fn new() -> Self {
        Self {
            sample: Sample::Table,
            rows: samples::order_rows(),
            table: RefCell::new(TableState::new(Some(0))),
            lines: samples::styled_text(),
            scroll: Cell::new(ScrollViewState::new()),
            series: samples::series(3, 0, 32),
            scale: 1.0,
            degrees: 0.0,
            skew_x: 0,
            skew_y: 0,
            tilt: false,
            spinning: false,
            pan: (0, 0),
            glyphs: 0,
            average: false,
            highlight: None,
            hover: None,
            painted: None,
            error: None,
            drag: None,
        }
    }

    /// The selected table row.
    #[must_use]
    pub fn selected_row(&self) -> Option<usize> {
        self.table.borrow().selected()
    }

    fn panel(&self) -> Panel<'_> {
        let body = match self.sample {
            Sample::Table => Body::Table {
                rows: &self.rows,
                state: &self.table,
            },
            Sample::Code => Body::Code {
                source: samples::CODE,
            },
            Sample::Chart => Body::Chart {
                series: &self.series,
            },
            Sample::Text => Body::Text {
                lines: &self.lines,
                scroll: &self.scroll,
            },
        };
        Panel::new("sample", self.sample.title(), self.sample.tone(), body)
    }

    /// The resampling options.
    #[must_use]
    pub const fn options(&self) -> ResampleOptions {
        ResampleOptions::new()
            .glyphs(GLYPHS[self.glyphs].0)
            .colors(if self.average {
                ColorSummary::Average
            } else {
                ColorSummary::Dominant
            })
    }

    /// The projection from the picture's cells to the screen, centred in `viewport`.
    ///
    /// Rotation, skew and tilt happen in square units (a cell is about twice as tall as it is
    /// wide), so a rotation looks like one.
    ///
    /// # Errors
    ///
    /// A projection outside the default budgets.
    pub fn projection(&self, viewport: Rect) -> Result<Projection, ProjectionError> {
        let (w, h) = (f64::from(SOURCE.width), f64::from(SOURCE.height));
        let linear = Projection::translate(-w / 2.0, -h / 2.0)?
            .then(&Projection::scale_xy(1.0, 2.0)?)?
            .then(&Projection::skew(
                f64::from(self.skew_x) / 10.0,
                f64::from(self.skew_y) / 10.0,
            )?)?
            .then(&Projection::rotate(self.degrees.to_radians())?)?
            .then(&Projection::scale(self.scale)?)?;
        let tilted = if self.tilt {
            // The farthest corner from the centre line, so the tilt is the same at any scale.
            let extent = [[0.0, 0.0], [w, 0.0], [w, h], [0.0, h]]
                .iter()
                .filter_map(|corner| linear.project(*corner))
                .fold(1.0_f64, |m, [_, y]| m.max(y.abs()));
            // The top edge recedes (w > 1 shrinks it), the bottom edge comes closer.
            let t = 0.45 / extent;
            linear.then(&Projection::from_matrix([
                1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, -t, 1.0,
            ])?)?
        } else {
            linear
        };
        // The picture's top-left lands on a whole cell at the identity.
        let left =
            i32::from(viewport.x) + (i32::from(viewport.width) - i32::from(SOURCE.width)) / 2;
        let top =
            i32::from(viewport.y) + (i32::from(viewport.height) - i32::from(SOURCE.height)) / 2;
        tilted
            .then(&Projection::scale_xy(1.0, 0.5)?)?
            .then(&Projection::translate(
                f64::from(left + self.pan.0) + w / 2.0,
                f64::from(top + self.pan.1) + h / 2.0,
            )?)
    }

    /// Record the component (with the clicked cell highlighted) into a picture.
    fn record(&self, cx: &PaintCx<'_, '_>) -> Option<Picture> {
        let panel = self.panel();
        let bounds = Rect::new(0, 0, SOURCE.width, SOURCE.height);
        cx.record_picture(bounds, |cx| {
            cx.paint_component(&panel, bounds);
            if let Some(cell) = self.highlight {
                cx.restyle(
                    LocalRect::new(i32::from(cell.x), i64::from(cell.y), 1, 1),
                    Style::new()
                        .fg(Color::Rgb(20, 20, 20))
                        .bg(Color::Rgb(250, 210, 80))
                        .add_modifier(Modifier::BOLD),
                );
            }
        })
        .ok()
    }

    /// Paint the showcase into `area`.
    pub fn render(&mut self, cx: &mut PaintCx<'_, '_>, area: Rect) {
        support::clear(cx, area);
        let hud = support::hud_rows(area.width, HUD);
        let keys = support::key_rows(area.width, KEYS);
        let (viewport, footer) = support::split_footer(area, hud + keys);
        self.painted = None;
        match self.projection(viewport) {
            Ok(projection) => {
                self.error = None;
                if let Some(picture) = self.record(cx) {
                    let options = self.options();
                    let mut drawn = None;
                    cx.with_child(0, 0, LocalRect::terminal(viewport), |cx| {
                        drawn = cx
                            .draw_picture_resampled(&picture, &projection, options)
                            .ok();
                    });
                    self.painted = drawn.map(|draw| Painted {
                        mapping: draw.mapping,
                        path: draw.path,
                    });
                }
            }
            Err(error) => self.error = Some(error),
        }
        self.paint_hud(cx, footer);
    }

    /// The projection's class, as the HUD names it.
    #[must_use]
    pub fn class(&self) -> Option<ProjectionClass> {
        self.painted.map(|p| p.mapping.projection().class())
    }

    fn paint_hud(&self, cx: &mut PaintCx<'_, '_>, footer: Rect) {
        let class = self.error.map_or_else(
            || {
                self.class()
                    .map_or_else(|| "-".to_owned(), |class| format!("{class:?}"))
            },
            |error| format!("refused: {error}"),
        );
        let path = self.painted.map_or_else(
            || "-".to_owned(),
            |p| format!("{:?}", p.path).to_lowercase(),
        );
        let cell = self.hover.map_or_else(
            || "-".to_owned(),
            |(terminal, local)| {
                local.map_or_else(
                    || format!("{},{} -> outside", terminal.x, terminal.y),
                    |local| format!("{},{} -> {},{}", terminal.x, terminal.y, local.x, local.y),
                )
            },
        );
        let row = self
            .selected_row()
            .map_or_else(|| "-".to_owned(), |row| row.to_string());
        let hud = support::hud_rows(footer.width, HUD);
        support::hud(
            cx,
            support::rows(footer, 0, hud),
            HUD,
            &[
                class,
                format!("{:.2}", self.scale),
                format!("{:.0}°", self.degrees),
                format!(
                    "{:.1}/{:.1}",
                    f64::from(self.skew_x) / 10.0,
                    f64::from(self.skew_y) / 10.0
                ),
                if self.tilt { "on" } else { "off" }.to_owned(),
                GLYPHS[self.glyphs].1.to_owned(),
                if self.average { "average" } else { "dominant" }.to_owned(),
                self.sample.title().to_owned(),
                path,
                cell,
                row,
            ],
        );
        let keys = Rect::new(
            footer.x,
            footer.y + hud,
            footer.width,
            footer.height.saturating_sub(hud),
        );
        support::keys(cx, keys, KEYS);
    }

    /// Handle one terminal event at `now`.
    pub fn handle(&mut self, event: &Event, now: Instant) -> Handled {
        match event {
            Event::Key(key) if key.key == KeyCode::Tab && key.modifiers.shift => {
                self.switch(-1);
                Handled::REDRAW
            }
            Event::Key(key) => self.key(crate::support::typed(*key), now),
            Event::Mouse(mouse) => self.mouse(*mouse),
            Event::Resize(_) => Handled::REDRAW,
            _ => Handled::NONE,
        }
    }

    fn key(&mut self, key: KeyCode, now: Instant) -> Handled {
        match key {
            KeyCode::Char('q') | KeyCode::Escape => return Handled::QUIT,
            KeyCode::Tab => self.switch(1),
            KeyCode::Char('+' | '=') => self.zoom(1),
            KeyCode::Char('-' | '_') => self.zoom(-1),
            KeyCode::Char('r') => self.degrees = (self.degrees + 15.0).rem_euclid(360.0),
            KeyCode::Char('R') => self.degrees = (self.degrees - 15.0).rem_euclid(360.0),
            KeyCode::Char('k') => self.skew_x = (self.skew_x + 1).min(8),
            KeyCode::Char('K') => self.skew_x = (self.skew_x - 1).max(-8),
            KeyCode::Char('j') => self.skew_y = (self.skew_y + 1).min(8),
            KeyCode::Char('J') => self.skew_y = (self.skew_y - 1).max(-8),
            KeyCode::Char('p') => self.tilt = !self.tilt,
            KeyCode::Char('g') => self.glyphs = (self.glyphs + 1) % GLYPHS.len(),
            KeyCode::Char('c') => self.average = !self.average,
            KeyCode::Char('0') => self.reset(),
            KeyCode::Left => self.pan.0 -= 2,
            KeyCode::Right => self.pan.0 += 2,
            KeyCode::Up => self.pan.1 -= 1,
            KeyCode::Down => self.pan.1 += 1,
            KeyCode::Char(' ') => {
                self.spinning = !self.spinning;
                return Handled::animate(self.spinning.then(|| now + SPIN_STEP));
            }
            _ => return Handled::NONE,
        }
        Handled::REDRAW
    }

    fn switch(&mut self, step: isize) {
        self.sample = self.sample.next(step);
        self.highlight = None;
    }

    fn zoom(&mut self, step: i32) {
        self.scale = (self.scale * 1.25_f64.powi(step)).clamp(0.125, 4.0);
        // Snap near-identity scales back to exactly 1 so the exact path comes back.
        if (self.scale - 1.0).abs() < 1e-9 {
            self.scale = 1.0;
        }
    }

    /// Back to the identity projection.
    pub const fn reset(&mut self) {
        self.scale = 1.0;
        self.degrees = 0.0;
        self.skew_x = 0;
        self.skew_y = 0;
        self.tilt = false;
        self.spinning = false;
        self.pan = (0, 0);
    }

    fn mouse(&mut self, mouse: MouseEvent) -> Handled {
        match mouse.kind {
            MouseEventKind::ScrollUp => {
                self.zoom(1);
                Handled::REDRAW
            }
            MouseEventKind::ScrollDown => {
                self.zoom(-1);
                Handled::REDRAW
            }
            MouseEventKind::Down(MouseButton::Left) => {
                self.drag = Some(Drag {
                    start: mouse.position,
                    pan: self.pan,
                    moved: false,
                });
                Handled::NONE
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                let Some(drag) = self.drag.as_mut() else {
                    return Handled::NONE;
                };
                let dx = i32::from(mouse.position.x) - i32::from(drag.start.x);
                let dy = i32::from(mouse.position.y) - i32::from(drag.start.y);
                drag.moved |= dx != 0 || dy != 0;
                self.pan = (drag.pan.0 + dx, drag.pan.1 + dy);
                Handled::REDRAW
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let clicked = self.drag.take().is_some_and(|drag| !drag.moved);
                if clicked {
                    self.click(mouse);
                }
                Handled::REDRAW
            }
            MouseEventKind::Move => {
                let local = self
                    .painted
                    .and_then(|painted| painted.mapping.to_local(mouse.position));
                self.hover = Some((mouse.position, local));
                Handled::REDRAW
            }
            _ => Handled::NONE,
        }
    }

    /// A click at a terminal cell: find the picture cell it shows through the last paint's
    /// mapping, highlight it, and hand the component the click there.
    pub fn click(&mut self, mouse: MouseEvent) {
        let Some(painted) = self.painted else {
            return;
        };
        self.highlight = painted.mapping.to_local(mouse.position);
        self.hover = Some((mouse.position, self.highlight));
        let panel = self.panel();
        let layout = panel.layout(Constraints::tight(SOURCE), &mut LayoutCx::new());
        let mapping = painted.mapping;
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            // The projection that drew the panel routes the click to the cell it drew.
            let event = Event::Mouse(MouseEvent { kind, ..mouse });
            let mut cx = EventCx::new(&layout);
            let _ = cx.with_projection(
                mapping.terminal_projection(),
                mapping.visible(),
                &event,
                |cx, event| panel.event(event, &layout, cx),
            );
        }
    }

    /// An animation frame at `now`: one spin step.
    pub fn frame(&mut self, now: Instant) -> Option<Instant> {
        if !self.spinning {
            return None;
        }
        self.degrees = (self.degrees + 3.0).rem_euclid(360.0);
        Some(now + SPIN_STEP)
    }
}

impl Default for Resample {
    fn default() -> Self {
        Self::new()
    }
}
