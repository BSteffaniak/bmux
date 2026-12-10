//! Parity of [`Canvas`] with the raster it used before [`SubcellRaster`]: the old private
//! `CanvasRaster`, kept here verbatim as an oracle, must paint exactly what the canvas paints
//! now for any scene, policy and area.
//!
//! [`SubcellRaster`]: bmux_tui::subcell::SubcellRaster

use super::{
    Canvas, CanvasBounds, CanvasCircle, CanvasClipping, CanvasExplicitMarkers,
    CanvasGlyphPreference, CanvasLine, CanvasPoint, CanvasPolicy, CanvasRect, CanvasRectMode,
    style_or,
};
use bmux_tui::geometry::Rect;
use bmux_tui::style::{Color, Modifier, Style};

/// What the old raster painted for `canvas` over `area`, cell by cell, row by row.
fn legacy_cells(canvas: &Canvas<'_>, area: Rect) -> Vec<Option<(String, Style)>> {
    let Some(mut raster) = LegacyRaster::new(area, canvas.bounds, canvas.policy) else {
        return Vec::new();
    };
    for line in canvas.lines {
        if let (Some(start), Some(end)) = (
            raster.map_point(line.x0, line.y0),
            raster.map_point(line.x1, line.y1),
        ) {
            raster.draw_line(start, end, style_or(line.style, canvas.style));
        }
    }
    for rect in canvas.rects {
        raster.draw_rect(*rect, style_or(rect.style, canvas.style));
    }
    for circle in canvas.circles {
        raster.draw_circle(*circle, style_or(circle.style, canvas.style));
    }
    for point in canvas.points {
        let style = style_or(point.style, canvas.style);
        match canvas.policy.explicit_markers {
            CanvasExplicitMarkers::Preserve => {
                if let Some((dot_x, dot_y)) = raster.map_point(point.x, point.y) {
                    raster.set_symbol(dot_x / 2, dot_y / 4, point.marker, style);
                }
            }
            CanvasExplicitMarkers::Rasterize => {
                if let Some((dot_x, dot_y)) = raster.map_point(point.x, point.y) {
                    raster.set_dot(dot_x, dot_y, style);
                }
            }
        }
    }
    cells(area, |x, y| raster.output_cell(x, y))
}

/// What the canvas paints now over `area`.
fn current_cells(canvas: &Canvas<'_>, area: Rect) -> Vec<Option<(String, Style)>> {
    canvas.raster(area).map_or_else(Vec::new, |raster| {
        cells(area, |x, y| raster.output_cell(x, y))
    })
}

fn cells(
    area: Rect,
    cell: impl Fn(u16, u16) -> Option<(String, Style)>,
) -> Vec<Option<(String, Style)>> {
    (0..area.height)
        .flat_map(|y| (0..area.width).map(move |x| (x, y)))
        .map(|(x, y)| cell(x, y))
        .collect()
}

/// A small deterministic generator (64-bit LCG, high bits).
struct Scenes(u64);

impl Scenes {
    fn next(&mut self) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        // The high half of the state.
        #[allow(clippy::cast_possible_truncation)]
        let high = (self.0 >> 32) as u32;
        high
    }

    fn below(&mut self, n: u32) -> u32 {
        self.next() % n
    }

    fn small(&mut self, n: u16) -> u16 {
        u16::try_from(self.below(u32::from(n))).unwrap_or(0)
    }

    /// A coordinate in `[min - margin, max + margin]`, sometimes exactly on a bound.
    fn coordinate(&mut self, min: f64, max: f64) -> f64 {
        match self.below(8) {
            0 => min,
            1 => max,
            _ => {
                let margin = (max - min) * 0.25;
                let unit = f64::from(self.next()) / f64::from(u32::MAX);
                unit.mul_add(margin.mul_add(2.0, max - min), min - margin)
            }
        }
    }

    fn style(&mut self) -> Style {
        match self.below(5) {
            0 => Style::new(),
            1 => Style::new().fg(Color::Red),
            2 => Style::new().fg(Color::Blue).bg(Color::Black),
            3 => Style::new().add_modifier(Modifier::BOLD),
            _ => Style::new().fg(Color::Rgb(10, 200, 30)),
        }
    }
}

const MARKERS: [&str; 3] = ["●", "x", "◆"];
const PREFERENCES: [CanvasGlyphPreference; 4] = [
    CanvasGlyphPreference::Auto,
    CanvasGlyphPreference::PreferHalfBlock,
    CanvasGlyphPreference::PreferQuadrant,
    CanvasGlyphPreference::PreferBraille,
];

/// One generated canvas: its shapes, fallback style, policy and painted area.
struct Scene {
    area: Rect,
    bounds: CanvasBounds,
    lines: Vec<CanvasLine>,
    rects: Vec<CanvasRect>,
    circles: Vec<CanvasCircle>,
    points: Vec<CanvasPoint<'static>>,
    style: Style,
    policy: CanvasPolicy,
}

impl Scene {
    fn generate(scenes: &mut Scenes) -> Self {
        let area = Rect::new(0, 0, 1 + scenes.small(14), 1 + scenes.small(9));
        let x_min = f64::from(scenes.below(20)) - 10.0;
        let y_min = f64::from(scenes.below(20)) - 10.0;
        let bounds = CanvasBounds::new(
            x_min,
            x_min + 0.5 + f64::from(scenes.below(40)),
            y_min,
            y_min + 0.5 + f64::from(scenes.below(40)),
        );
        let (x0, x1, y0, y1) = (bounds.x_min, bounds.x_max, bounds.y_min, bounds.y_max);
        let lines = (0..scenes.below(6))
            .map(|_| {
                CanvasLine::new(
                    scenes.coordinate(x0, x1),
                    scenes.coordinate(y0, y1),
                    scenes.coordinate(x0, x1),
                    scenes.coordinate(y0, y1),
                )
                .style(scenes.style())
            })
            .collect();
        let rects = (0..scenes.below(4))
            .map(|_| {
                let rect = CanvasRect::new(
                    scenes.coordinate(x0, x1),
                    scenes.coordinate(y0, y1),
                    scenes.coordinate(x0, x1),
                    scenes.coordinate(y0, y1),
                )
                .style(scenes.style());
                if scenes.below(2) == 0 {
                    rect.fill()
                } else {
                    rect
                }
            })
            .collect();
        let circles = (0..scenes.below(3))
            .map(|_| {
                let radius = (x1 - x0).max(y1 - y0) * f64::from(scenes.below(60)) / 100.0;
                let circle =
                    CanvasCircle::new(scenes.coordinate(x0, x1), scenes.coordinate(y0, y1), radius)
                        .style(scenes.style());
                if scenes.below(2) == 0 {
                    circle.fill()
                } else {
                    circle
                }
            })
            .collect();
        let points = (0..scenes.below(5))
            .map(|_| {
                CanvasPoint::new(
                    scenes.coordinate(x0, x1),
                    scenes.coordinate(y0, y1),
                    MARKERS[usize::from(scenes.small(3))],
                )
                .style(scenes.style())
            })
            .collect();
        let policy = CanvasPolicy {
            explicit_markers: if scenes.below(2) == 0 {
                CanvasExplicitMarkers::Preserve
            } else {
                CanvasExplicitMarkers::Rasterize
            },
            glyph_preference: PREFERENCES[usize::from(scenes.small(4))],
            ..CanvasPolicy::auto()
        };
        Self {
            area,
            bounds,
            lines,
            rects,
            circles,
            points,
            style: scenes.style(),
            policy,
        }
    }

    fn canvas(&self) -> Canvas<'_> {
        Canvas::new(&self.points, self.bounds)
            .lines(&self.lines)
            .rects(&self.rects)
            .circles(&self.circles)
            .style(self.style)
            .policy(self.policy)
    }

    /// Whether every line and rectangle corner lies inside the bounds.
    fn inside_bounds(&self) -> bool {
        let b = self.bounds;
        let inside =
            |x: f64, y: f64| (b.x_min..=b.x_max).contains(&x) && (b.y_min..=b.y_max).contains(&y);
        self.lines
            .iter()
            .all(|l| inside(l.x0, l.y0) && inside(l.x1, l.y1))
            && self
                .rects
                .iter()
                .all(|r| inside(r.x0, r.y0) && inside(r.x1, r.y1))
    }
}

#[test]
fn canvas_paints_exactly_what_the_old_raster_painted() {
    let mut scenes = Scenes(0x5eed);
    let mut painted = 0;
    let mut clipped_checked = 0;
    for index in 0..1500 {
        let scene = Scene::generate(&mut scenes);
        let (canvas, area) = (scene.canvas(), scene.area);
        let legacy = legacy_cells(&canvas, area);
        painted += legacy.iter().filter(|cell| cell.is_some()).count();
        assert_eq!(
            current_cells(&canvas, area),
            legacy,
            "scene {index}: {canvas:?} over {area:?}"
        );
        // Clipping changes nothing for shapes wholly inside the bounds.
        if scene.inside_bounds() {
            clipped_checked += 1;
            let clipped = canvas.policy(CanvasPolicy {
                clipping: CanvasClipping::Clip,
                ..scene.policy
            });
            assert_eq!(
                current_cells(&clipped, area),
                legacy,
                "scene {index} clipped"
            );
        }
    }
    assert!(
        painted > 10_000,
        "only {painted} cells painted across all scenes"
    );
    assert!(
        clipped_checked > 50,
        "only {clipped_checked} clipped scenes compared"
    );
}

#[test]
fn glyph_composition_matches_the_old_raster_for_every_mask() {
    use bmux_tui::subcell::{BlockSubstitution, compose_braille};
    for preference in PREFERENCES {
        let substitution = match preference {
            CanvasGlyphPreference::Auto | CanvasGlyphPreference::PreferHalfBlock => {
                BlockSubstitution::HalfBlockFirst
            }
            CanvasGlyphPreference::PreferQuadrant => BlockSubstitution::QuadrantFirst,
            CanvasGlyphPreference::PreferBraille => BlockSubstitution::None,
        };
        for mask in 1..=u8::MAX {
            assert_eq!(
                compose_braille(mask, substitution),
                compose_mask(mask, preference),
                "mask {mask:#04x} with {preference:?}"
            );
        }
    }
}

#[test]
fn default_policy_still_drops_shapes_reaching_outside_the_bounds() {
    let lines = [CanvasLine::new(-1.0, 0.5, 2.0, 0.5)];
    let rects = [CanvasRect::new(-1.0, 0.0, 0.5, 1.0).fill()];
    let area = Rect::new(0, 0, 4, 2);
    let canvas = Canvas::new(&[], CanvasBounds::new(0.0, 1.0, 0.0, 1.0))
        .lines(&lines)
        .rects(&rects);
    assert!(current_cells(&canvas, area).iter().all(Option::is_none));
    assert_eq!(current_cells(&canvas, area), legacy_cells(&canvas, area));
}

/// The old raster, verbatim apart from its name.
#[derive(Debug, Clone, Copy, PartialEq)]
struct RasterCell<'a> {
    mask: u8,
    style: Style,
    symbol: Option<(&'a str, Style)>,
}

#[derive(Debug, Clone, PartialEq)]
struct LegacyRaster<'a> {
    area: Rect,
    bounds: CanvasBounds,
    policy: CanvasPolicy,
    dot_width: u16,
    dot_height: u16,
    cells: Vec<RasterCell<'a>>,
}

impl<'a> LegacyRaster<'a> {
    fn new(area: Rect, bounds: CanvasBounds, policy: CanvasPolicy) -> Option<Self> {
        if area.is_empty() || bounds.x_min >= bounds.x_max || bounds.y_min >= bounds.y_max {
            return None;
        }
        let cell_count = usize::from(area.width).checked_mul(usize::from(area.height))?;
        Some(Self {
            area,
            bounds,
            policy,
            dot_width: area.width.saturating_mul(2),
            dot_height: area.height.saturating_mul(4),
            cells: vec![
                RasterCell {
                    mask: 0,
                    style: Style::new(),
                    symbol: None,
                };
                cell_count
            ],
        })
    }

    fn map_point(&self, x: f64, y: f64) -> Option<(u16, u16)> {
        if x < self.bounds.x_min
            || x > self.bounds.x_max
            || y < self.bounds.y_min
            || y > self.bounds.y_max
        {
            return None;
        }
        let x_span = self.bounds.x_max - self.bounds.x_min;
        let y_span = self.bounds.y_max - self.bounds.y_min;
        let x_scaled =
            (x - self.bounds.x_min) / x_span * f64::from(self.dot_width.saturating_sub(1));
        let y_scaled =
            (self.bounds.y_max - y) / y_span * f64::from(self.dot_height.saturating_sub(1));
        Some((
            rounded_u16(x_scaled).min(self.dot_width.saturating_sub(1)),
            rounded_u16(y_scaled).min(self.dot_height.saturating_sub(1)),
        ))
    }

    fn dot_center(&self, x: u16, y: u16) -> (f64, f64) {
        let x_ratio = if self.dot_width <= 1 {
            0.5
        } else {
            f64::from(x) / f64::from(self.dot_width.saturating_sub(1))
        };
        let y_ratio = if self.dot_height <= 1 {
            0.5
        } else {
            f64::from(y) / f64::from(self.dot_height.saturating_sub(1))
        };
        (
            x_ratio.mul_add(self.bounds.x_max - self.bounds.x_min, self.bounds.x_min),
            y_ratio.mul_add(-(self.bounds.y_max - self.bounds.y_min), self.bounds.y_max),
        )
    }

    fn cell_index(&self, cell_x: u16, cell_y: u16) -> Option<usize> {
        if cell_x >= self.area.width || cell_y >= self.area.height {
            return None;
        }
        Some(
            usize::from(cell_y)
                .saturating_mul(usize::from(self.area.width))
                .saturating_add(usize::from(cell_x)),
        )
    }

    fn set_symbol(&mut self, cell_x: u16, cell_y: u16, symbol: &'a str, style: Style) {
        let Some(index) = self.cell_index(cell_x, cell_y) else {
            return;
        };
        if let Some(cell) = self.cells.get_mut(index) {
            cell.symbol = Some((symbol, style));
        }
    }

    fn set_dot(&mut self, x: u16, y: u16, style: Style) {
        if x >= self.dot_width || y >= self.dot_height {
            return;
        }
        let cell_x = x / 2;
        let cell_y = y / 4;
        let Some(index) = self.cell_index(cell_x, cell_y) else {
            return;
        };
        if let Some(cell) = self.cells.get_mut(index) {
            cell.mask |= braille_dot_mask(x % 2, y % 4);
            cell.style = style;
        }
    }

    fn draw_line(&mut self, start: (u16, u16), end: (u16, u16), style: Style) {
        let x0 = i32::from(start.0);
        let y0 = i32::from(start.1);
        let x1 = i32::from(end.0);
        let y1 = i32::from(end.1);
        let dx = (x1 - x0).abs();
        let dy = -(y1 - y0).abs();
        let sx = if x0 < x1 { 1 } else { -1 };
        let sy = if y0 < y1 { 1 } else { -1 };
        let mut error = dx + dy;
        let mut x = x0;
        let mut y = y0;
        loop {
            if let (Ok(x), Ok(y)) = (u16::try_from(x), u16::try_from(y)) {
                self.set_dot(x, y, style);
            }
            if x == x1 && y == y1 {
                break;
            }
            let double_error = error.saturating_mul(2);
            if double_error >= dy {
                error += dy;
                x += sx;
            }
            if double_error <= dx {
                error += dx;
                y += sy;
            }
        }
    }

    fn draw_rect(&mut self, rect: CanvasRect, style: Style) {
        let (Some(a), Some(b)) = (
            self.map_point(rect.x0, rect.y0),
            self.map_point(rect.x1, rect.y1),
        ) else {
            return;
        };
        let x_min = a.0.min(b.0);
        let x_max = a.0.max(b.0);
        let y_min = a.1.min(b.1);
        let y_max = a.1.max(b.1);
        if matches!(rect.mode, CanvasRectMode::Fill) {
            for y in y_min..=y_max {
                for x in x_min..=x_max {
                    self.set_dot(x, y, style);
                }
            }
        } else {
            self.draw_line((x_min, y_min), (x_max, y_min), style);
            self.draw_line((x_max, y_min), (x_max, y_max), style);
            self.draw_line((x_max, y_max), (x_min, y_max), style);
            self.draw_line((x_min, y_max), (x_min, y_min), style);
        }
    }

    fn draw_circle(&mut self, circle: CanvasCircle, style: Style) {
        if circle.radius <= 0.0 {
            return;
        }
        let x_step = (self.bounds.x_max - self.bounds.x_min) / f64::from(self.dot_width.max(1));
        let y_step = (self.bounds.y_max - self.bounds.y_min) / f64::from(self.dot_height.max(1));
        let tolerance = x_step.max(y_step).max(f64::EPSILON);
        for y in 0..self.dot_height {
            for x in 0..self.dot_width {
                let (canvas_x, canvas_y) = self.dot_center(x, y);
                let distance = (canvas_x - circle.x).hypot(canvas_y - circle.y);
                let should_draw = if circle.filled {
                    distance <= circle.radius
                } else {
                    (distance - circle.radius).abs() <= tolerance
                };
                if should_draw {
                    self.set_dot(x, y, style);
                }
            }
        }
    }

    fn output_cell(&self, cell_x: u16, cell_y: u16) -> Option<(String, Style)> {
        let cell = self.cells.get(self.cell_index(cell_x, cell_y)?)?;
        if let Some((symbol, style)) = cell.symbol {
            Some((symbol.to_owned(), style))
        } else if cell.mask == 0 {
            None
        } else {
            Some((
                compose_mask(cell.mask, self.policy.glyph_preference).to_string(),
                cell.style,
            ))
        }
    }
}

// Clamped to 0..=u16::MAX before the cast.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn rounded_u16(value: f64) -> u16 {
    if !value.is_finite() || value <= 0.0 {
        0
    } else if value >= f64::from(u16::MAX) {
        u16::MAX
    } else {
        value.round() as u16
    }
}

fn compose_mask(mask: u8, preference: CanvasGlyphPreference) -> char {
    let half = half_block_from_braille(mask);
    let quadrant = quadrant_from_braille(mask);
    match preference {
        CanvasGlyphPreference::PreferBraille => braille_char(mask),
        CanvasGlyphPreference::PreferHalfBlock | CanvasGlyphPreference::Auto => {
            half.or(quadrant).unwrap_or_else(|| braille_char(mask))
        }
        CanvasGlyphPreference::PreferQuadrant => {
            quadrant.or(half).unwrap_or_else(|| braille_char(mask))
        }
    }
}

const fn half_block_from_braille(mask: u8) -> Option<char> {
    let top = mask & 0x3f;
    let bottom = mask & 0xc0;
    match (top, bottom) {
        (0x3f, 0x00) => Some('▀'),
        (0x00, 0xc0) => Some('▄'),
        (0x3f, 0xc0) => Some('█'),
        _ => None,
    }
}

const fn quadrant_from_braille(mask: u8) -> Option<char> {
    let tl = mask & 0x07;
    let tr = mask & 0x38;
    let bl = mask & 0x40;
    let br = mask & 0x80;
    let mut q = 0u8;
    if tl == 0x07 {
        q |= 0x01;
    } else if tl != 0 {
        return None;
    }
    if tr == 0x38 {
        q |= 0x02;
    } else if tr != 0 {
        return None;
    }
    if bl == 0x40 {
        q |= 0x04;
    }
    if br == 0x80 {
        q |= 0x08;
    }
    Some(quadrant_char(q))
}

const fn quadrant_char(mask: u8) -> char {
    match mask & 0x0f {
        0x01 => '▘',
        0x02 => '▝',
        0x03 => '▀',
        0x04 => '▖',
        0x05 => '▌',
        0x06 => '▞',
        0x07 => '▛',
        0x08 => '▗',
        0x09 => '▚',
        0x0a => '▐',
        0x0b => '▜',
        0x0c => '▄',
        0x0d => '▙',
        0x0e => '▟',
        0x0f => '█',
        _ => ' ',
    }
}

const fn braille_dot_mask(x: u16, y: u16) -> u8 {
    match (x, y) {
        (0, 0) => 0x01,
        (0, 1) => 0x02,
        (0, 2) => 0x04,
        (0, 3) => 0x40,
        (1, 0) => 0x08,
        (1, 1) => 0x10,
        (1, 2) => 0x20,
        (1, 3) => 0x80,
        _ => 0,
    }
}

fn braille_char(mask: u8) -> char {
    char::from_u32(0x2800 + u32::from(mask)).unwrap_or('\u{2800}')
}
