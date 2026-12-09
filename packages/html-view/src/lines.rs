//! Junction-aware line drawing.
//!
//! Box borders and rules contribute edges to cells, and each cell's glyph is
//! chosen from the edges that meet there, so nested and adjoining boxes share
//! corners cleanly. Rules (such as table grid lines) also join rules that end
//! in an adjacent cell, so a grid drawn from per-cell segments reads as one.

use std::collections::BTreeMap;

use bmux_html_models::{BorderEdge, Borders, CellRect, LineStyle, Rgba, Rule, RuleAxis};

const UP: u8 = 1;
const RIGHT: u8 = 2;
const DOWN: u8 = 4;
const LEFT: u8 = 8;

#[derive(Debug, Clone, Copy, Default)]
struct Junction {
    arms: u8,
    /// The arms drawn heavy (a subset of `arms`).
    heavy: u8,
    line: LineStyle,
    color: Option<Rgba>,
    rounded: bool,
    rule: bool,
}

/// Edges accumulated per cell, in document coordinates.
#[derive(Debug, Default)]
pub struct LineCanvas {
    cells: BTreeMap<(u32, u32), Junction>,
}

/// One cell's line glyph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineCell {
    /// Column.
    pub col: u32,
    /// Row.
    pub row: u32,
    /// The box-drawing glyph.
    pub glyph: char,
    /// Line color.
    pub color: Option<Rgba>,
}

impl LineCanvas {
    fn arm(
        &mut self,
        col: u32,
        row: u32,
        arms: u8,
        edge: BorderEdge,
        clip: Option<&CellRect>,
        rule: bool,
    ) {
        if !edge.is_visible() {
            return;
        }
        if clip.is_some_and(|clip| !clip.contains(bmux_html_models::CellPoint::new(col, row))) {
            return;
        }
        let cell = self.cells.entry((col, row)).or_default();
        cell.arms |= arms;
        cell.rule |= rule;
        // Heavy and light solid arms meet in one mixed-weight glyph.
        let line = if edge.line == LineStyle::Heavy {
            cell.heavy |= arms;
            LineStyle::Solid
        } else {
            edge.line
        };
        cell.line = merge_line(cell.line, line);
        if edge.color.is_some() {
            cell.color = edge.color;
        }
    }

    fn horizontal(
        &mut self,
        col: u32,
        row: u32,
        length: u32,
        edge: BorderEdge,
        clip: Option<&CellRect>,
        rule: bool,
    ) {
        if length == 0 {
            return;
        }
        let last = col + length - 1;
        for at in col..=last {
            let mut arms = 0;
            if at > col || length == 1 {
                arms |= LEFT;
            }
            if at < last || length == 1 {
                arms |= RIGHT;
            }
            self.arm(at, row, arms, edge, clip, rule);
        }
    }

    fn vertical(
        &mut self,
        col: u32,
        row: u32,
        length: u32,
        edge: BorderEdge,
        clip: Option<&CellRect>,
        rule: bool,
    ) {
        if length == 0 {
            return;
        }
        let last = row + length - 1;
        for at in row..=last {
            let mut arms = 0;
            if at > row || length == 1 {
                arms |= UP;
            }
            if at < last || length == 1 {
                arms |= DOWN;
            }
            self.arm(col, at, arms, edge, clip, rule);
        }
    }

    /// Add a box's border edges.
    pub fn add_box(&mut self, rect: CellRect, borders: &Borders, clip: Option<&CellRect>) {
        if rect.is_empty() {
            return;
        }
        let right = rect.right() - 1;
        let bottom = rect.bottom() - 1;
        self.horizontal(rect.col, rect.row, rect.width, borders.top, clip, false);
        self.horizontal(rect.col, bottom, rect.width, borders.bottom, clip, false);
        self.vertical(rect.col, rect.row, rect.height, borders.left, clip, false);
        self.vertical(right, rect.row, rect.height, borders.right, clip, false);
        let corners = [
            (rect.col, rect.row, borders.rounded[0]),
            (right, rect.row, borders.rounded[1]),
            (right, bottom, borders.rounded[2]),
            (rect.col, bottom, borders.rounded[3]),
        ];
        for (col, row, rounded) in corners {
            if rounded && let Some(cell) = self.cells.get_mut(&(col, row)) {
                cell.rounded = true;
            }
        }
    }

    /// Add a rule.
    pub fn add_rule(&mut self, rule: &Rule) {
        let clip = rule.clip.as_ref();
        match rule.axis {
            RuleAxis::Horizontal => {
                self.horizontal(
                    rule.start.col,
                    rule.start.row,
                    rule.length,
                    rule.edge,
                    clip,
                    true,
                );
            }
            RuleAxis::Vertical => {
                self.vertical(
                    rule.start.col,
                    rule.start.row,
                    rule.length,
                    rule.edge,
                    clip,
                    true,
                );
            }
        }
    }

    /// Join rule ends to rules in the adjacent cell they point at.
    fn joined(&self) -> BTreeMap<(u32, u32), Junction> {
        let mut cells = self.cells.clone();
        for (&(col, row), junction) in &self.cells {
            if !junction.rule {
                continue;
            }
            let horizontal = junction.arms & (LEFT | RIGHT) != 0;
            let vertical = junction.arms & (UP | DOWN) != 0;
            let neighbours = [
                (
                    horizontal && junction.arms & LEFT == 0 && col > 0,
                    (col.wrapping_sub(1), row),
                    LEFT,
                    RIGHT,
                ),
                (
                    horizontal && junction.arms & RIGHT == 0,
                    (col + 1, row),
                    RIGHT,
                    LEFT,
                ),
                (
                    vertical && junction.arms & UP == 0 && row > 0,
                    (col, row.wrapping_sub(1)),
                    UP,
                    DOWN,
                ),
                (
                    vertical && junction.arms & DOWN == 0,
                    (col, row + 1),
                    DOWN,
                    UP,
                ),
            ];
            for (applies, at, own, theirs) in neighbours {
                if applies && self.cells.get(&at).is_some_and(|other| other.rule) {
                    if let Some(cell) = cells.get_mut(&(col, row)) {
                        cell.arms |= own;
                    }
                    if let Some(cell) = cells.get_mut(&at) {
                        cell.arms |= theirs;
                    }
                }
            }
        }
        cells
    }

    /// The glyph for every cell with edges, in row-major order.
    pub fn cells(&self) -> impl Iterator<Item = LineCell> {
        self.joined()
            .into_iter()
            .map(|((col, row), junction)| LineCell {
                col,
                row,
                glyph: glyph(junction),
                color: junction.color,
            })
    }
}

const fn merge_line(current: LineStyle, next: LineStyle) -> LineStyle {
    match (current, next) {
        (LineStyle::None, next) => next,
        (current, LineStyle::None) => current,
        (LineStyle::Double, LineStyle::Double) => LineStyle::Double,
        (LineStyle::Dashed, LineStyle::Dashed) => LineStyle::Dashed,
        (LineStyle::Dotted, LineStyle::Dotted) => LineStyle::Dotted,
        _ => LineStyle::Solid,
    }
}

const fn glyph(junction: Junction) -> char {
    let arms = junction.arms;
    let straight_h = arms == LEFT | RIGHT || arms == LEFT || arms == RIGHT;
    let straight_v = arms == UP | DOWN || arms == UP || arms == DOWN;
    match junction.line {
        LineStyle::Dashed if straight_h => return '┄',
        LineStyle::Dashed if straight_v => return '┆',
        LineStyle::Dotted if straight_h => return '┈',
        LineStyle::Dotted if straight_v => return '┊',
        _ => {}
    }
    if matches!(junction.line, LineStyle::Solid) && junction.heavy != 0 {
        let heavy = junction.heavy & arms;
        if heavy == arms {
            return heavy_glyph(arms);
        }
        let light = arms & !heavy;
        let mut index = 0;
        while index < MIXED.len() {
            let (l, h, glyph) = MIXED[index];
            if l == light && h == heavy {
                return glyph;
            }
            index += 1;
        }
    }
    if junction.rounded
        && junction.heavy == 0
        && matches!(
            junction.line,
            LineStyle::Solid | LineStyle::Dashed | LineStyle::Dotted
        )
    {
        match arms {
            a if a == RIGHT | DOWN => return '╭',
            a if a == LEFT | DOWN => return '╮',
            a if a == RIGHT | UP => return '╰',
            a if a == LEFT | UP => return '╯',
            _ => {}
        }
    }
    let set: &[char; 11] = match junction.line {
        LineStyle::Double => &['═', '║', '╔', '╗', '╚', '╝', '╠', '╣', '╦', '╩', '╬'],
        LineStyle::Heavy => &HEAVY,
        _ => &['─', '│', '┌', '┐', '└', '┘', '├', '┤', '┬', '┴', '┼'],
    };
    pick(set, arms)
}

const HEAVY: [char; 11] = ['━', '┃', '┏', '┓', '┗', '┛', '┣', '┫', '┳', '┻', '╋'];

const fn heavy_glyph(arms: u8) -> char {
    pick(&HEAVY, arms)
}

/// Glyphs whose arms mix light and heavy lines: (light arms, heavy arms,
/// glyph).
const MIXED: [(u8, u8, char); 50] = [
    (4, 2, '┍'),
    (2, 4, '┎'),
    (4, 8, '┑'),
    (8, 4, '┒'),
    (1, 2, '┕'),
    (2, 1, '┖'),
    (1, 8, '┙'),
    (8, 1, '┚'),
    (5, 2, '┝'),
    (6, 1, '┞'),
    (3, 4, '┟'),
    (2, 5, '┠'),
    (4, 3, '┡'),
    (1, 6, '┢'),
    (5, 8, '┥'),
    (12, 1, '┦'),
    (9, 4, '┧'),
    (8, 5, '┨'),
    (4, 9, '┩'),
    (1, 12, '┪'),
    (6, 8, '┭'),
    (12, 2, '┮'),
    (4, 10, '┯'),
    (10, 4, '┰'),
    (2, 12, '┱'),
    (8, 6, '┲'),
    (3, 8, '┵'),
    (9, 2, '┶'),
    (1, 10, '┷'),
    (10, 1, '┸'),
    (2, 9, '┹'),
    (8, 3, '┺'),
    (7, 8, '┽'),
    (13, 2, '┾'),
    (5, 10, '┿'),
    (14, 1, '╀'),
    (11, 4, '╁'),
    (10, 5, '╂'),
    (6, 9, '╃'),
    (12, 3, '╄'),
    (3, 12, '╅'),
    (9, 6, '╆'),
    (4, 11, '╇'),
    (1, 14, '╈'),
    (2, 13, '╉'),
    (8, 7, '╊'),
    (8, 2, '╼'),
    (1, 4, '╽'),
    (2, 8, '╾'),
    (4, 1, '╿'),
];

const fn pick(set: &[char; 11], arms: u8) -> char {
    match arms {
        a if a == LEFT | RIGHT || a == LEFT || a == RIGHT => set[0],
        a if a == UP | DOWN || a == UP || a == DOWN => set[1],
        a if a == RIGHT | DOWN => set[2],
        a if a == LEFT | DOWN => set[3],
        a if a == RIGHT | UP => set[4],
        a if a == LEFT | UP => set[5],
        a if a == UP | DOWN | RIGHT => set[6],
        a if a == UP | DOWN | LEFT => set[7],
        a if a == LEFT | RIGHT | DOWN => set[8],
        a if a == LEFT | RIGHT | UP => set[9],
        _ => set[10],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_html_models::CellPoint;

    fn solid() -> BorderEdge {
        BorderEdge {
            line: LineStyle::Solid,
            color: None,
        }
    }

    fn render(canvas: &LineCanvas, cols: usize, rows: usize) -> String {
        let mut grid = vec![vec![' '; cols]; rows];
        for cell in canvas.cells() {
            grid[cell.row as usize][cell.col as usize] = cell.glyph;
        }
        grid.into_iter()
            .map(|row| row.into_iter().collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn adjoining_boxes_and_rules_share_junctions() {
        let mut canvas = LineCanvas::default();
        let borders = Borders {
            top: solid(),
            right: solid(),
            bottom: solid(),
            left: solid(),
            rounded: [false; 4],
        };
        canvas.add_box(CellRect::new(0, 0, 4, 3), &borders, None);
        canvas.add_box(CellRect::new(3, 0, 4, 3), &borders, None);
        canvas.add_rule(&Rule {
            axis: RuleAxis::Horizontal,
            start: CellPoint::new(0, 1),
            length: 7,
            edge: solid(),
            clip: None,
        });
        assert_eq!(render(&canvas, 7, 3), "┌──┬──┐\n├──┼──┤\n└──┴──┘");
    }

    #[test]
    fn per_cell_rules_join_into_one_grid() {
        let mut canvas = LineCanvas::default();
        let rule = |axis, col, row, length| Rule {
            axis,
            start: CellPoint::new(col, row),
            length,
            edge: solid(),
            clip: None,
        };
        // First cell: all four edges; second cell: no left edge (shared).
        for item in [
            rule(RuleAxis::Horizontal, 0, 0, 4),
            rule(RuleAxis::Horizontal, 0, 2, 4),
            rule(RuleAxis::Vertical, 0, 0, 3),
            rule(RuleAxis::Vertical, 3, 0, 3),
            rule(RuleAxis::Horizontal, 4, 0, 3),
            rule(RuleAxis::Horizontal, 4, 2, 3),
            rule(RuleAxis::Vertical, 6, 0, 3),
        ] {
            canvas.add_rule(&item);
        }
        assert_eq!(render(&canvas, 7, 3), "┌──┬──┐\n│  │  │\n└──┴──┘");
    }

    #[test]
    fn rounded_corners_apply_only_to_plain_corners() {
        let mut canvas = LineCanvas::default();
        let borders = Borders {
            top: solid(),
            right: solid(),
            bottom: solid(),
            left: solid(),
            rounded: [true; 4],
        };
        canvas.add_box(CellRect::new(0, 0, 3, 3), &borders, None);
        assert_eq!(render(&canvas, 3, 3), "╭─╮\n│ │\n╰─╯");
    }

    #[test]
    fn heavy_edges_join_light_ones_with_mixed_weight_corners() {
        let mut canvas = LineCanvas::default();
        let heavy = BorderEdge {
            line: LineStyle::Heavy,
            color: None,
        };
        let borders = Borders {
            top: heavy,
            right: solid(),
            bottom: solid(),
            left: solid(),
            rounded: [true; 4],
        };
        canvas.add_box(CellRect::new(0, 0, 4, 3), &borders, None);
        assert_eq!(render(&canvas, 4, 3), "┍━━┑\n│  │\n╰──╯");
        let mut canvas = LineCanvas::default();
        let borders = Borders {
            top: heavy,
            right: heavy,
            bottom: heavy,
            left: heavy,
            rounded: [false; 4],
        };
        canvas.add_box(CellRect::new(0, 0, 3, 3), &borders, None);
        assert_eq!(render(&canvas, 3, 3), "┏━┓\n┃ ┃\n┗━┛");
    }

    #[test]
    fn clipped_edges_are_not_drawn() {
        let mut canvas = LineCanvas::default();
        let borders = Borders {
            top: solid(),
            right: solid(),
            bottom: solid(),
            left: solid(),
            rounded: [false; 4],
        };
        canvas.add_box(
            CellRect::new(0, 0, 6, 3),
            &borders,
            Some(&CellRect::new(0, 0, 3, 3)),
        );
        assert_eq!(render(&canvas, 6, 3), "┌──   \n│     \n└──   ");
    }
}
