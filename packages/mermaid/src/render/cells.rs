//! Cell-grid output: a 2D grid of characters plus style ids, drawn with box-drawing
//! characters, for terminals.
//!
//! The scene should be laid out in [`Units::Cells`]; a pixel scene is scaled down (8 px per
//! column, 16 px per row). Lines merge at junctions (`┼ ├ ┬ ...`); node borders merge with
//! edges that touch them, so an edge leaving a box shows `┬` on its border.

use std::collections::BTreeMap;

use super::theme::Theme;
use crate::scene::{
    Anchor, EdgeItem, Item, LineKind, Marker, NodeItem, NodeShape, Point, Rect, Role, Scene, Units,
};
use crate::style::Rgb;
use crate::text::{Label, char_cells};

/// Marks the second cell of a double-width character.
pub const WIDE_CONTINUATION: char = '\0';

/// Style of a cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct CellStyle {
    /// Semantic role.
    pub role: Role,
    /// Foreground colour.
    pub fg: Option<Rgb>,
    /// Background colour (only where the diagram sets a fill explicitly).
    pub bg: Option<Rgb>,
    /// Bold.
    pub bold: bool,
    /// Italic.
    pub italic: bool,
}

/// One cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Cell {
    /// Character ([`WIDE_CONTINUATION`] after a wide character).
    pub ch: char,
    /// Index into [`CellGrid::styles`].
    pub style: u16,
}

/// A rendered grid.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CellGrid {
    /// Columns.
    pub width: usize,
    /// Rows.
    pub height: usize,
    /// Row-major cells.
    pub cells: Vec<Cell>,
    /// Style table; index 0 is the default style.
    pub styles: Vec<CellStyle>,
}

impl CellGrid {
    /// The cell at (`x`, `y`).
    #[must_use]
    pub fn get(&self, x: usize, y: usize) -> Option<&Cell> {
        (x < self.width && y < self.height).then(|| &self.cells[y * self.width + x])
    }

    /// Rows as strings (wide continuations skipped, trailing spaces trimmed).
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        (0..self.height)
            .map(|y| {
                let row: String = self.cells[y * self.width..(y + 1) * self.width]
                    .iter()
                    .filter(|cell| cell.ch != WIDE_CONTINUATION)
                    .map(|cell| cell.ch)
                    .collect();
                row.trim_end().to_string()
            })
            .collect()
    }

    /// The grid as text, one line per row.
    #[must_use]
    pub fn to_text(&self) -> String {
        let mut text = self.lines().join("\n");
        text.push('\n');
        text
    }
}

/// Cell rendering options.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CellOptions {
    /// Use only ASCII (`+ - | > < ^ v`).
    pub ascii: bool,
}

const UP: u8 = 1;
const DOWN: u8 = 2;
const LEFT: u8 = 4;
const RIGHT: u8 = 8;

#[derive(Clone, Copy, Default)]
#[allow(clippy::struct_excessive_bools)] // Independent per-cell line attributes.
struct Slot {
    mask: u8,
    heavy: bool,
    double: bool,
    dashed: bool,
    rounded: bool,
    mask_style: (u8, CellStyle),
    explicit: Option<(char, CellStyle, u8)>,
}

struct Canvas<'a> {
    width: usize,
    height: usize,
    slots: Vec<Slot>,
    theme: &'a Theme,
    options: CellOptions,
}

#[allow(clippy::cast_possible_truncation)] // Coordinates are bounded by the grid size.
fn cell(value: f64) -> i64 {
    if value.is_finite() {
        (value + 1e-6).floor().clamp(-1.0e6, 1.0e6) as i64
    } else {
        0
    }
}

impl Canvas<'_> {
    fn slot(&mut self, x: i64, y: i64) -> Option<&mut Slot> {
        let (Ok(x), Ok(y)) = (usize::try_from(x), usize::try_from(y)) else {
            return None;
        };
        if x < self.width && y < self.height {
            Some(&mut self.slots[y * self.width + x])
        } else {
            None
        }
    }

    fn put(&mut self, x: i64, y: i64, ch: char, style: CellStyle, z: u8) {
        let width = char_cells(ch);
        if let Some(slot) = self.slot(x, y)
            && slot.explicit.is_none_or(|(_, _, old)| z >= old)
        {
            slot.explicit = Some((ch, style, z));
        }
        if width == 2
            && let Some(slot) = self.slot(x + 1, y)
            && slot.explicit.is_none_or(|(_, _, old)| z >= old)
        {
            slot.explicit = Some((WIDE_CONTINUATION, style, z));
        }
    }

    fn connect(
        &mut self,
        x: i64,
        y: i64,
        bits: u8,
        kind: LineKind,
        style: CellStyle,
        priority: u8,
    ) {
        if let Some(slot) = self.slot(x, y) {
            slot.mask |= bits;
            match kind {
                LineKind::Thick => slot.heavy = true,
                LineKind::Dotted => slot.dashed = true,
                _ => {}
            }
            if priority >= slot.mask_style.0 {
                slot.mask_style = (priority, style);
            }
        }
    }

    fn link(
        &mut self,
        a: (i64, i64),
        b: (i64, i64),
        kind: LineKind,
        style: CellStyle,
        priority: u8,
    ) {
        let (ba, bb) = if b.0 > a.0 {
            (RIGHT, LEFT)
        } else if b.0 < a.0 {
            (LEFT, RIGHT)
        } else if b.1 > a.1 {
            (DOWN, UP)
        } else {
            (UP, DOWN)
        };
        self.connect(a.0, a.1, ba, kind, style, priority);
        self.connect(b.0, b.1, bb, kind, style, priority);
    }

    fn hline(&mut self, x0: i64, x1: i64, y: i64, kind: LineKind, style: CellStyle, priority: u8) {
        let (lo, hi) = (x0.min(x1), x0.max(x1));
        for x in lo..hi {
            self.link((x, y), (x + 1, y), kind, style, priority);
        }
    }

    fn vline(&mut self, x: i64, y0: i64, y1: i64, kind: LineKind, style: CellStyle, priority: u8) {
        let (lo, hi) = (y0.min(y1), y0.max(y1));
        for y in lo..hi {
            self.link((x, y), (x, y + 1), kind, style, priority);
        }
    }

    const fn style(
        &self,
        role: Role,
        fg: Option<Rgb>,
        bg: Option<Rgb>,
        bold: bool,
        italic: bool,
    ) -> CellStyle {
        let _ = self.theme;
        CellStyle {
            role,
            fg,
            bg,
            bold,
            italic,
        }
    }

    fn text(
        &mut self,
        label: &Label,
        center_x: f64,
        center_y: f64,
        anchor: Anchor,
        style: CellStyle,
        z: u8,
    ) {
        let lines = label.lines.len().max(1);
        #[allow(clippy::cast_precision_loss)] // Line counts are small.
        let top = cell(center_y - lines as f64 / 2.0);
        for (index, line) in label.lines.iter().enumerate() {
            let width: usize = line
                .iter()
                .map(|run| crate::text::str_cells(&run.text))
                .sum();
            #[allow(clippy::cast_precision_loss)] // Widths are small.
            let width_f = width as f64;
            let start = match anchor {
                Anchor::Start => cell(center_x),
                Anchor::Middle => cell(center_x - width_f / 2.0),
                Anchor::End => cell(center_x) - i64::try_from(width).unwrap_or(0),
            };
            let mut x = start;
            #[allow(clippy::cast_possible_wrap)] // Line counts are small.
            let y = top + index as i64;
            for run in line {
                let run_style = CellStyle {
                    bold: style.bold || run.bold,
                    italic: style.italic || run.italic,
                    ..style
                };
                for ch in run.text.chars() {
                    let w = char_cells(ch);
                    if w == 0 {
                        continue;
                    }
                    self.put(x, y, ch, run_style, z);
                    x += i64::try_from(w).unwrap_or(1);
                }
            }
        }
    }

    fn finish(self) -> CellGrid {
        let mut styles: BTreeMap<CellStyle, u16> = BTreeMap::new();
        let mut table = vec![CellStyle::default()];
        styles.insert(CellStyle::default(), 0);
        let mut cells = Vec::with_capacity(self.slots.len());
        for slot in &self.slots {
            let (ch, style) = if let Some((ch, style, _)) = slot.explicit {
                (ch, style)
            } else if slot.mask != 0 {
                (box_char(slot, self.options.ascii), slot.mask_style.1)
            } else {
                (' ', CellStyle::default())
            };
            let id = *styles.entry(style).or_insert_with(|| {
                table.push(style);
                u16::try_from(table.len() - 1).unwrap_or(0)
            });
            cells.push(Cell { ch, style: id });
        }
        CellGrid {
            width: self.width,
            height: self.height,
            cells,
            styles: table,
        }
    }
}

const fn box_char(slot: &Slot, ascii: bool) -> char {
    let m = slot.mask;
    if ascii {
        return match m {
            x if x == UP | DOWN || x == UP || x == DOWN => {
                if slot.dashed {
                    ':'
                } else {
                    '|'
                }
            }
            x if x == LEFT | RIGHT || x == LEFT || x == RIGHT => {
                if slot.heavy {
                    '='
                } else if slot.dashed {
                    '.'
                } else {
                    '-'
                }
            }
            _ => '+',
        };
    }
    let straight_v = m == UP | DOWN || m == UP || m == DOWN;
    let straight_h = m == LEFT | RIGHT || m == LEFT || m == RIGHT;
    if slot.dashed && !slot.heavy {
        if straight_v {
            return '┆';
        }
        if straight_h {
            return '┄';
        }
    }
    let set: [char; 11] = if slot.double {
        ['║', '═', '╔', '╗', '╚', '╝', '╠', '╣', '╦', '╩', '╬']
    } else if slot.heavy {
        if slot.dashed {
            if straight_v {
                return '┇';
            }
            if straight_h {
                return '┅';
            }
        }
        ['┃', '━', '┏', '┓', '┗', '┛', '┣', '┫', '┳', '┻', '╋']
    } else if slot.rounded {
        ['│', '─', '╭', '╮', '╰', '╯', '├', '┤', '┬', '┴', '┼']
    } else {
        ['│', '─', '┌', '┐', '└', '┘', '├', '┤', '┬', '┴', '┼']
    };
    match m {
        _ if straight_v => set[0],
        _ if straight_h => set[1],
        x if x == DOWN | RIGHT => set[2],
        x if x == DOWN | LEFT => set[3],
        x if x == UP | RIGHT => set[4],
        x if x == UP | LEFT => set[5],
        x if x == UP | DOWN | RIGHT => set[6],
        x if x == UP | DOWN | LEFT => set[7],
        x if x == DOWN | LEFT | RIGHT => set[8],
        x if x == UP | LEFT | RIGHT => set[9],
        _ => set[10],
    }
}

/// Render a scene to a cell grid.
#[must_use]
#[allow(clippy::too_many_lines)] // One arm per scene item kind.
pub fn render_cells(scene: &Scene, theme: &Theme, options: &CellOptions) -> CellGrid {
    let mut scene = scene.clone();
    if scene.units == Units::Pixels {
        scale_scene(&mut scene, 1.0 / 8.0, 1.0 / 16.0);
    }
    let width = usize::try_from(cell(scene.width.ceil()) + 1)
        .unwrap_or(1)
        .clamp(1, 4000);
    let height = usize::try_from(cell(scene.height.ceil()) + 1)
        .unwrap_or(1)
        .clamp(1, 4000);
    let mut canvas = Canvas {
        width,
        height,
        slots: vec![Slot::default(); width * height],
        theme,
        options: *options,
    };
    for item in &scene.items {
        match item {
            Item::Cluster(cluster) => {
                let colors = theme.role(cluster.role);
                let stroke = cluster.style.stroke().unwrap_or(colors.stroke);
                let style = canvas.style(Role::Cluster, Some(stroke), None, false, false);
                let r = snap(cluster.rect);
                draw_box(&mut canvas, r, LineKind::Solid, style, 1, false);
                let text_style = canvas.style(
                    Role::Cluster,
                    Some(cluster.style.color().unwrap_or(colors.text)),
                    None,
                    true,
                    false,
                );
                let (x0, y0, w, _) = r;
                #[allow(clippy::cast_precision_loss)] // Grid coordinates are small.
                let center_x = x0 as f64 + w as f64 / 2.0;
                if cluster.title_height >= 1.0 {
                    #[allow(clippy::cast_precision_loss)] // Grid coordinates are small.
                    let title_y = y0 as f64 + 1.0 + cluster.label.lines.len().max(1) as f64 / 2.0;
                    canvas.text(
                        &cluster.label,
                        center_x,
                        title_y,
                        Anchor::Middle,
                        text_style,
                        4,
                    );
                } else if !cluster.label.is_empty() {
                    let mut title = Label::plain(&format!(
                        " {} ",
                        cluster.label.to_plain().replace('\n', " ")
                    ));
                    title.lines.truncate(1);
                    #[allow(clippy::cast_precision_loss)] // Grid coordinates are small.
                    canvas.text(
                        &title,
                        x0 as f64 + 1.0,
                        y0 as f64 + 0.5,
                        Anchor::Start,
                        text_style,
                        4,
                    );
                }
            }
            Item::Node(node) => draw_node(&mut canvas, node),
            Item::Edge(edge) => draw_edge(&mut canvas, edge),
            Item::Text(text) => {
                let colors = theme.role(text.role);
                let style = canvas.style(
                    text.role,
                    Some(text.style.color().unwrap_or(colors.text)),
                    None,
                    text.bold || text.role == Role::Title,
                    false,
                );
                canvas.text(&text.label, text.pos.x, text.pos.y, text.anchor, style, 5);
            }
            Item::Rect(rect) => {
                let colors = theme.role(rect.role);
                let r = snap(rect.rect);
                let fill = rect.style.fill().or(colors.fill);
                if rect.rect.height <= 1.0 + 1e-9 && !rect.outline_only {
                    let style =
                        canvas.style(rect.role, fill.or(Some(colors.stroke)), None, false, false);
                    let ch = if options.ascii { '#' } else { '█' };
                    for x in r.0..r.0 + r.2.max(1) {
                        canvas.put(x, r.1, ch, style, 2);
                    }
                } else {
                    let stroke = rect.style.stroke().unwrap_or(colors.stroke);
                    let style = canvas.style(rect.role, Some(stroke), None, false, false);
                    draw_box(&mut canvas, r, rect.line, style, 2, rect.radius > 0.0);
                    if !rect.outline_only && matches!(rect.role, Role::Activation | Role::Note) {
                        let bg = canvas.style(rect.role, None, rect.style.fill(), false, false);
                        fill_interior(&mut canvas, r, bg, 2);
                    }
                }
            }
            Item::Line(line) => {
                if line.line == LineKind::Invisible {
                    continue;
                }
                let colors = theme.role(line.role);
                let style = canvas.style(
                    line.role,
                    Some(line.style.stroke().unwrap_or(colors.stroke)),
                    None,
                    false,
                    false,
                );
                draw_segment(&mut canvas, line.from, line.to, line.line, style, 1);
            }
            Item::Polyline(poly) => {
                let colors = theme.role(poly.role);
                let style = canvas.style(
                    poly.role,
                    colors.fill.or(Some(colors.stroke)),
                    None,
                    false,
                    false,
                );
                for pair in poly.points.windows(2) {
                    plot_line(
                        &mut canvas,
                        pair[0],
                        pair[1],
                        if options.ascii { '.' } else { '·' },
                        style,
                        2,
                    );
                }
                for p in &poly.points {
                    canvas.put(
                        cell(p.x),
                        cell(p.y),
                        if options.ascii { '*' } else { '●' },
                        style,
                        3,
                    );
                }
            }
            Item::Polygon(poly) => {
                let colors = theme.role(poly.role);
                let style = canvas.style(poly.role, Some(colors.stroke), None, false, false);
                for i in 0..poly.points.len() {
                    let a = poly.points[i];
                    let b = poly.points[(i + 1) % poly.points.len()];
                    plot_line(&mut canvas, a, b, '·', style, 2);
                }
            }
            Item::Circle(circle) => {
                let colors = theme.role(circle.role);
                let fill = circle.style.fill().or(colors.fill).or(Some(colors.stroke));
                let style = canvas.style(circle.role, fill, None, false, false);
                canvas.put(
                    cell(circle.center.x),
                    cell(circle.center.y),
                    if options.ascii { 'o' } else { '●' },
                    style,
                    3,
                );
                if let Some(label) = &circle.label {
                    let text = canvas.style(circle.role, Some(colors.text), None, false, false);
                    canvas.text(
                        label,
                        circle.center.x + 2.0,
                        circle.center.y,
                        Anchor::Start,
                        text,
                        5,
                    );
                }
            }
            Item::Wedge(_) => {}
        }
    }
    canvas.finish()
}

fn scale_scene(scene: &mut Scene, sx: f64, sy: f64) {
    let p = |point: &mut Point| {
        point.x *= sx;
        point.y *= sy;
    };
    let r = |rect: &mut Rect| {
        rect.x *= sx;
        rect.y *= sy;
        rect.width *= sx;
        rect.height *= sy;
    };
    scene.width *= sx;
    scene.height *= sy;
    for item in &mut scene.items {
        match item {
            Item::Cluster(c) => r(&mut c.rect),
            Item::Node(n) => r(&mut n.rect),
            Item::Edge(e) => {
                e.points.iter_mut().for_each(p);
                for label in [&mut e.label, &mut e.start_label, &mut e.end_label]
                    .into_iter()
                    .flatten()
                {
                    p(&mut label.center);
                }
            }
            Item::Text(t) => p(&mut t.pos),
            Item::Rect(x) => r(&mut x.rect),
            Item::Line(l) => {
                p(&mut l.from);
                p(&mut l.to);
            }
            Item::Polyline(x) => x.points.iter_mut().for_each(p),
            Item::Polygon(x) => x.points.iter_mut().for_each(p),
            Item::Circle(c) => p(&mut c.center),
            Item::Wedge(w) => p(&mut w.center),
        }
    }
}

/// Integer (x, y, width, height) of a rectangle.
fn snap(r: Rect) -> (i64, i64, i64, i64) {
    let x = cell(r.x);
    let y = cell(r.y);
    (
        x,
        y,
        (cell(r.x + r.width) - x).max(1),
        (cell(r.y + r.height) - y).max(1),
    )
}

#[allow(clippy::many_single_char_names)] // Box geometry as x, y, w, h.
fn draw_box(
    canvas: &mut Canvas<'_>,
    (x, y, w, h): (i64, i64, i64, i64),
    kind: LineKind,
    style: CellStyle,
    priority: u8,
    rounded: bool,
) {
    let (right, bottom) = (x + w - 1, y + h - 1);
    if w < 2 || h < 2 {
        canvas.hline(x, right, y, kind, style, priority);
        return;
    }
    canvas.hline(x, right, y, kind, style, priority);
    canvas.hline(x, right, bottom, kind, style, priority);
    canvas.vline(x, y, bottom, kind, style, priority);
    canvas.vline(right, y, bottom, kind, style, priority);
    if rounded {
        for (cx, cy) in [(x, y), (right, y), (x, bottom), (right, bottom)] {
            if let Some(slot) = canvas.slot(cx, cy) {
                slot.rounded = true;
            }
        }
    }
}

#[allow(clippy::many_single_char_names)] // Box geometry as x, y, w, h.
fn fill_interior(
    canvas: &mut Canvas<'_>,
    (x, y, w, h): (i64, i64, i64, i64),
    style: CellStyle,
    z: u8,
) {
    for yy in (y + 1)..(y + h - 1) {
        for xx in (x + 1)..(x + w - 1) {
            canvas.put(xx, yy, ' ', style, z);
        }
    }
}

#[allow(
    clippy::too_many_lines,
    clippy::many_single_char_names,
    clippy::match_same_arms
)] // One arm per shape family, in x, y, w, h geometry.
fn draw_node(canvas: &mut Canvas<'_>, node: &NodeItem) {
    let theme = canvas.theme;
    let colors = theme.role(node.role);
    let stroke = node.style.stroke().unwrap_or(colors.stroke);
    let fill = node.style.fill();
    let border = canvas.style(node.role, Some(stroke), None, false, false);
    let inner = canvas.style(node.role, None, fill, false, false);
    let bold = node.style.get("font-weight").is_some_and(|w| w == "bold");
    let text_style = canvas.style(
        node.role,
        Some(node.style.color().unwrap_or(colors.text)),
        fill,
        bold,
        false,
    );
    let r = snap(node.rect);
    let (x, y, w, h) = r;
    let (right, bottom) = (x + w - 1, y + h - 1);
    let ascii = canvas.options.ascii;
    let center = node.rect.center();
    // Single-cell symbols.
    let symbol = match node.shape {
        NodeShape::SmallCircle | NodeShape::FilledCircle => Some(if ascii { '*' } else { '●' }),
        NodeShape::FramedCircle => Some(if ascii { '@' } else { '◉' }),
        NodeShape::CrossCircle => Some(if ascii { 'X' } else { '⊗' }),
        _ => None,
    };
    if let Some(symbol) = symbol
        && w <= 3
        && h <= 1
    {
        canvas.put(cell(center.x), cell(center.y), symbol, border, 5);
        return;
    }
    if node.shape == NodeShape::ForkBar {
        let ch = if ascii { '=' } else { '━' };
        if w >= h {
            for xx in x..=right {
                canvas.put(xx, cell(center.y), ch, border, 3);
            }
        } else {
            for yy in y..=bottom {
                canvas.put(cell(center.x), yy, if ascii { '|' } else { '┃' }, border, 3);
            }
        }
        return;
    }
    if node.shape != NodeShape::Text && w >= 2 && h >= 2 {
        fill_interior(canvas, r, inner, 2);
    }
    let put_column = |canvas: &mut Canvas<'_>, col: i64, top: char, mid: char, bot: char| {
        for yy in y..=bottom {
            let ch = if yy == y {
                top
            } else if yy == bottom {
                bot
            } else {
                mid
            };
            canvas.put(col, yy, ch, border, 3);
        }
    };
    match node.shape {
        NodeShape::Text => {}
        NodeShape::BraceLeft | NodeShape::BraceRight | NodeShape::Braces => {
            if matches!(node.shape, NodeShape::BraceLeft | NodeShape::Braces) {
                put_column(canvas, x, '⎧', '⎨', '⎩');
                if h <= 1 {
                    canvas.put(x, y, '{', border, 3);
                }
            }
            if matches!(node.shape, NodeShape::BraceRight | NodeShape::Braces) {
                put_column(canvas, right, '⎫', '⎬', '⎭');
                if h <= 1 {
                    canvas.put(right, y, '}', border, 3);
                }
            }
        }
        NodeShape::DoubleCircle => {
            draw_box(canvas, r, LineKind::Solid, border, 3, false);
            for yy in y..=bottom {
                for xx in x..=right {
                    if let Some(slot) = canvas.slot(xx, yy)
                        && slot.mask != 0
                    {
                        slot.double = true;
                    }
                }
            }
        }
        _ => {
            let rounded = matches!(
                node.shape,
                NodeShape::RoundRect
                    | NodeShape::Stadium
                    | NodeShape::Circle
                    | NodeShape::Cloud
                    | NodeShape::Bang
                    | NodeShape::SmallCircle
                    | NodeShape::FilledCircle
                    | NodeShape::FramedCircle
                    | NodeShape::CrossCircle
                    | NodeShape::Delay
                    | NodeShape::Display
                    | NodeShape::BowTieRect
                    | NodeShape::HorizontalCylinder
            );
            let line = node
                .style
                .get("stroke-dasharray")
                .map_or(LineKind::Solid, |_| LineKind::Dotted);
            let thick = node
                .style
                .get("stroke-width")
                .and_then(|v| v.trim_end_matches("px").parse::<f64>().ok())
                .is_some_and(|v| v >= 3.0);
            draw_box(
                canvas,
                r,
                if thick { LineKind::Thick } else { line },
                border,
                3,
                rounded,
            );
            if h < 2 || w < 2 {
                // Too small for an outline; the label alone remains.
            } else {
                let (sl, sr) = if ascii { ('/', '\\') } else { ('╱', '╲') };
                match node.shape {
                    NodeShape::Stadium | NodeShape::Circle | NodeShape::Cloud | NodeShape::Bang => {
                        for yy in (y + 1)..bottom {
                            canvas.put(x, yy, '(', border, 3);
                            canvas.put(right, yy, ')', border, 3);
                        }
                    }
                    NodeShape::Diamond | NodeShape::Hexagon | NodeShape::LoopLimit => {
                        canvas.put(x, y, sl, border, 3);
                        canvas.put(right, y, sr, border, 3);
                        if node.shape != NodeShape::LoopLimit {
                            canvas.put(x, bottom, sr, border, 3);
                            canvas.put(right, bottom, sl, border, 3);
                        }
                        if node.shape == NodeShape::Hexagon {
                            for yy in (y + 1)..bottom {
                                canvas.put(x, yy, '<', border, 3);
                                canvas.put(right, yy, '>', border, 3);
                            }
                        }
                    }
                    NodeShape::LeanRight => {
                        put_column(canvas, x, sl, sl, sl);
                        put_column(canvas, right, sl, sl, sl);
                    }
                    NodeShape::LeanLeft => {
                        put_column(canvas, x, sr, sr, sr);
                        put_column(canvas, right, sr, sr, sr);
                    }
                    NodeShape::Trapezoid | NodeShape::Triangle => {
                        put_column(canvas, x, sl, sl, sl);
                        put_column(canvas, right, sr, sr, sr);
                    }
                    NodeShape::TrapezoidTop | NodeShape::FlippedTriangle => {
                        put_column(canvas, x, sr, sr, sr);
                        put_column(canvas, right, sl, sl, sl);
                    }
                    NodeShape::Hourglass => {
                        put_column(canvas, x, sr, sr, sl);
                        put_column(canvas, right, sl, sl, sr);
                    }
                    NodeShape::Asymmetric | NodeShape::Display => {
                        for yy in (y + 1)..bottom {
                            canvas.put(x, yy, '>', border, 3);
                        }
                    }
                    NodeShape::Flag => {
                        canvas.put(x, y, '~', border, 3);
                        canvas.put(right, bottom, '~', border, 3);
                    }
                    NodeShape::Subroutine | NodeShape::LinedRect | NodeShape::LinedDocument => {
                        if w >= 4 && node.shape == NodeShape::Subroutine {
                            canvas.vline(x + 1, y, bottom, LineKind::Solid, border, 3);
                            canvas.vline(right - 1, y, bottom, LineKind::Solid, border, 3);
                            for col in [x + 1, right - 1] {
                                if let Some(slot) = canvas.slot(col, y) {
                                    slot.explicit = None;
                                }
                            }
                        } else if w >= 3 {
                            canvas.vline(x + 1, y, bottom, LineKind::Solid, border, 3);
                        }
                    }
                    NodeShape::WindowPane => {
                        if w >= 3 && h >= 3 {
                            canvas.vline(x + 1, y, bottom, LineKind::Solid, border, 3);
                            canvas.hline(x, right, y + 1, LineKind::Solid, border, 3);
                        }
                    }
                    NodeShape::DividedRect => {
                        if h >= 4 {
                            canvas.hline(x, right, y + 1, LineKind::Solid, border, 3);
                        }
                    }
                    NodeShape::Cylinder | NodeShape::LinedCylinder => {
                        if h >= 4 {
                            canvas.hline(x, right, y + 1, LineKind::Solid, border, 3);
                        }
                        for (cx, cy) in [(x, y), (right, y), (x, bottom), (right, bottom)] {
                            if let Some(slot) = canvas.slot(cx, cy) {
                                slot.rounded = true;
                            }
                        }
                    }
                    NodeShape::Document | NodeShape::MultiDocument | NodeShape::TaggedDocument => {
                        canvas.put(right, bottom, if ascii { '~' } else { '╯' }, border, 3);
                        if w >= 4 {
                            canvas.put(x + w / 2, bottom, '~', border, 3);
                        }
                    }
                    NodeShape::Card => canvas.put(x, y, sl, border, 3),
                    NodeShape::Note | NodeShape::TaggedRect => {
                        canvas.put(right, y, if ascii { '+' } else { '◹' }, border, 3);
                    }
                    NodeShape::SlopedRect => canvas.put(x, y, sl, border, 3),
                    NodeShape::StackedRect | NodeShape::BowTieRect => {
                        canvas.put(right, y, if ascii { '+' } else { '╗' }, border, 3);
                    }
                    NodeShape::Bolt => {
                        canvas.put(cell(center.x), y, if ascii { 'z' } else { 'ϟ' }, border, 3);
                    }
                    _ => {}
                }
            }
        }
    }
    let mut label_center = center;
    if matches!(node.shape, NodeShape::Cylinder | NodeShape::LinedCylinder) && h >= 4 {
        label_center.y += 0.5;
    }
    canvas.text(
        &node.label,
        label_center.x,
        label_center.y,
        Anchor::Middle,
        text_style,
        5,
    );
}

fn draw_segment(
    canvas: &mut Canvas<'_>,
    a: Point,
    b: Point,
    kind: LineKind,
    style: CellStyle,
    priority: u8,
) {
    let (x0, y0, x1, y1) = (cell(a.x), cell(a.y), cell(b.x), cell(b.y));
    if y0 == y1 {
        canvas.hline(x0, x1, y0, kind, style, priority);
    } else if x0 == x1 {
        canvas.vline(x0, y0, y1, kind, style, priority);
    } else {
        plot_line(canvas, a, b, '·', style, 1);
    }
}

fn plot_line(canvas: &mut Canvas<'_>, a: Point, b: Point, ch: char, style: CellStyle, z: u8) {
    let (mut x0, mut y0, x1, y1) = (cell(a.x), cell(a.y), cell(b.x), cell(b.y));
    let dx = (x1 - x0).abs();
    let dy = -(y1 - y0).abs();
    let sx = if x0 < x1 { 1 } else { -1 };
    let sy = if y0 < y1 { 1 } else { -1 };
    let mut err = dx + dy;
    for _ in 0..10_000 {
        canvas.put(x0, y0, ch, style, z);
        if x0 == x1 && y0 == y1 {
            break;
        }
        let e2 = 2 * err;
        if e2 >= dy {
            err += dy;
            x0 += sx;
        }
        if e2 <= dx {
            err += dx;
            y0 += sy;
        }
    }
}

/// Where an orthogonal route from `a` to `b` (along one axis) bends: midway, but at least
/// `lead` cells after `a` and `reserve` cells before `b`, relaxing both when the gap is short.
fn jog_at(a: i64, b: i64, lead: i64, reserve: i64) -> i64 {
    let dir = (b - a).signum();
    let mid = (a + b).div_euclid(2);
    let feasible = |lo: i64, hi: i64| (dir > 0 && lo <= hi) || (dir < 0 && lo >= hi);
    // Keep the end reservation (the arrow cell) over the lead; relax the lead first, and
    // bend at `a` itself when even a one-cell lead does not fit.
    for r in (reserve.min(2)..=reserve).rev() {
        for l in (1..=lead).rev() {
            let (lo, hi) = (a + dir * l, b - dir * r);
            if feasible(lo, hi) {
                return mid.clamp(lo.min(hi), lo.max(hi));
            }
        }
    }
    if lead > 1 && feasible(a + dir, b - dir) {
        return (a + dir).clamp((a + dir).min(b - dir), (a + dir).max(b - dir));
    }
    a
}

/// Expand a route into adjacent cells, bending orthogonally.
fn route_cells(
    points: &[(i64, i64)],
    vertical: bool,
    start_cells: i64,
    end_cells: i64,
) -> Vec<(i64, i64)> {
    let mut path: Vec<(i64, i64)> = Vec::new();
    let push = |path: &mut Vec<(i64, i64)>, p: (i64, i64)| {
        if path.last() != Some(&p) {
            path.push(p);
        }
    };
    let walk = |path: &mut Vec<(i64, i64)>, from: (i64, i64), to: (i64, i64)| {
        let (mut x, mut y) = from;
        let mut guard = 0;
        while (x, y) != to && guard < 20_000 {
            if x != to.0 && (y == to.1) {
                x += (to.0 - x).signum();
            } else {
                y += (to.1 - y).signum();
            }
            push(path, (x, y));
            guard += 1;
        }
    };
    let Some(&first) = points.first() else {
        return path;
    };
    push(&mut path, first);
    let last_index = points.len() - 1;
    for (k, &b) in points.iter().enumerate().skip(1) {
        let a = *path.last().unwrap_or(&first);
        if a.0 == b.0 || a.1 == b.1 {
            walk(&mut path, a, b);
            continue;
        }
        // End markers occupy the cells next to the border; bend before / after them.
        let reserve = if k == last_index {
            1 + end_cells.max(1)
        } else {
            1
        };
        let lead = if k == 1 { 1 + start_cells } else { 1 };
        if vertical {
            let jog = jog_at(a.1, b.1, lead, reserve);
            walk(&mut path, a, (a.0, jog));
            walk(&mut path, (a.0, jog), (b.0, jog));
            walk(&mut path, (b.0, jog), b);
        } else {
            let jog = jog_at(a.0, b.0, lead, reserve);
            walk(&mut path, a, (jog, a.1));
            walk(&mut path, (jog, a.1), (jog, b.1));
            walk(&mut path, (jog, b.1), b);
        }
    }
    path
}

fn arrow_char(marker: Marker, from: (i64, i64), to: (i64, i64), ascii: bool) -> char {
    let dir = (to.0 - from.0, to.1 - from.1);
    let pick = |right: char, left: char, down: char, up: char| match dir {
        (dx, _) if dx > 0 => right,
        (dx, _) if dx < 0 => left,
        (_, dy) if dy > 0 => down,
        _ => up,
    };
    if ascii {
        return match marker {
            Marker::Circle | Marker::ZeroOrOne => 'o',
            Marker::Cross => 'x',
            Marker::Diamond | Marker::DiamondOpen => '*',
            Marker::OneOrMore | Marker::ZeroOrMore => pick('{', '}', 'A', 'V'),
            Marker::ExactlyOne => pick('|', '|', '-', '-'),
            _ => pick('>', '<', 'v', '^'),
        };
    }
    match marker {
        Marker::Triangle => pick('▷', '◁', '▽', '△'),
        Marker::Circle => '●',
        Marker::Lollipop => '○',
        Marker::Cross => '×',
        Marker::Diamond => '◆',
        Marker::DiamondOpen => '◇',
        Marker::ZeroOrOne => 'o',
        Marker::ExactlyOne => pick('╫', '╫', '╪', '╪'),
        Marker::OneOrMore | Marker::ZeroOrMore => pick('{', '}', 'Λ', 'V'),
        _ => pick('▶', '◀', '▼', '▲'),
    }
}

fn draw_edge(canvas: &mut Canvas<'_>, edge: &EdgeItem) {
    let theme = canvas.theme;
    let colors = theme.role(edge.role);
    let stroke = edge.style.stroke().unwrap_or(colors.stroke);
    let style = canvas.style(edge.role, Some(stroke), None, false, false);
    let label_style = canvas.style(
        Role::EdgeLabel,
        Some(edge.style.color().unwrap_or(colors.text)),
        None,
        false,
        false,
    );
    if edge.line != LineKind::Invisible && edge.points.len() >= 2 {
        let points: Vec<(i64, i64)> = edge.points.iter().map(|p| (cell(p.x), cell(p.y))).collect();
        let marker_cells = |marker: Marker| match marker {
            Marker::None => 0,
            Marker::OneOrMore | Marker::ZeroOrMore => 2,
            _ => 1,
        };
        let path = route_cells(
            &points,
            edge.vertical,
            marker_cells(edge.start),
            marker_cells(edge.end),
        );
        let n = path.len();
        if n >= 2 {
            let has_end = edge.end != Marker::None && n >= 3;
            let has_start = edge.start != Marker::None && n >= 3 + usize::from(has_end);
            let first = usize::from(has_start);
            let last = if has_end { n - 2 } else { n - 1 };
            for i in first..last {
                canvas.link(path[i], path[i + 1], edge.line, style, 2);
            }
            let ascii = canvas.options.ascii;
            if has_end {
                let (from, at) = (path[n - 2], path[n - 1]);
                canvas.put(
                    from.0,
                    from.1,
                    arrow_char(edge.end, from, at, ascii),
                    style,
                    3,
                );
                if matches!(edge.end, Marker::OneOrMore | Marker::ZeroOrMore) && n >= 5 {
                    let extra = if edge.end == Marker::ZeroOrMore {
                        'o'
                    } else {
                        arrow_char(Marker::ExactlyOne, path[n - 3], from, ascii)
                    };
                    canvas.put(path[n - 3].0, path[n - 3].1, extra, style, 3);
                }
            }
            if has_start {
                let (from, at) = (path[1], path[0]);
                canvas.put(
                    from.0,
                    from.1,
                    arrow_char(edge.start, from, at, ascii),
                    style,
                    3,
                );
                if matches!(edge.start, Marker::OneOrMore | Marker::ZeroOrMore) && n >= 5 {
                    let extra = if edge.start == Marker::ZeroOrMore {
                        'o'
                    } else {
                        arrow_char(Marker::ExactlyOne, path[2], from, ascii)
                    };
                    canvas.put(path[2].0, path[2].1, extra, style, 3);
                }
            }
        }
    }
    for label in [&edge.label, &edge.start_label, &edge.end_label]
        .into_iter()
        .flatten()
    {
        canvas.text(
            &label.label,
            label.center.x,
            label.center.y,
            Anchor::Middle,
            label_style,
            4,
        );
    }
}
