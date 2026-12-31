//! Table layout (CSS 2.1 §17 with the CSS Tables 3 draft where practical): the slot grid
//! with `colspan` / `rowspan`, automatic and fixed column widths, row heights with
//! baseline alignment, `border-spacing`, collapsing borders and captions.

use std::sync::Arc;

use bmux_css::properties::ComputedValues;
use bmux_css::properties::keywords::{BorderCollapse, BorderStyle, CaptionSide, TableLayout};
use bmux_css::properties::values::{Size as CssSize, VerticalAlign};

use super::{Constraint, Engine, Input, Mode, Needs, Output, Sizing, positioned};
use crate::boxtree::{BoxId, BoxKind, RowGroupKind};
use crate::fragment::{Child, Fragment, FragmentKind};
use crate::geom::{AvailableSpace, Point, Sides, Size, clamp_opt};
use crate::style::StyleExt;

#[derive(Debug, Clone)]
struct Cell {
    id: BoxId,
    row: usize,
    col: usize,
    colspan: usize,
    rowspan: usize,
    /// Used border widths (halved collapsed borders in the collapsing model).
    border: Sides,
    min: f32,
    max: f32,
    height: f32,
    baseline: f32,
}

#[derive(Debug, Clone, Copy, Default)]
struct Column {
    min: f32,
    max: f32,
    fixed: Option<f32>,
    percent: Option<f32>,
    width: f32,
}

struct Structure {
    captions: Vec<BoxId>,
    /// Row groups in display order with their rows.
    groups: Vec<(BoxId, Vec<BoxId>)>,
    /// Column widths from `<col>` / `<colgroup>`.
    column_specs: Vec<(Option<BoxId>, usize)>,
}

fn structure(e: &Engine<'_>, table: BoxId) -> Structure {
    let tree = e.tree;
    let mut captions = Vec::new();
    let mut header = None;
    let mut footer = None;
    let mut bodies = Vec::new();
    let mut column_specs = Vec::new();
    for &child in &tree.get(table).children {
        let b = tree.get(child);
        match b.kind {
            BoxKind::Caption => captions.push(child),
            BoxKind::RowGroup(kind) => {
                let rows: Vec<BoxId> = b
                    .children
                    .iter()
                    .copied()
                    .filter(|&r| tree.get(r).kind == BoxKind::Row)
                    .collect();
                match kind {
                    RowGroupKind::Header if header.is_none() => header = Some((child, rows)),
                    RowGroupKind::Footer if footer.is_none() => footer = Some((child, rows)),
                    _ => bodies.push((child, rows)),
                }
            }
            BoxKind::Column => column_specs.push((Some(child), b.spans.colspan.max(1) as usize)),
            BoxKind::ColumnGroup => {
                if b.children.is_empty() {
                    column_specs.push((Some(child), b.spans.colspan.max(1) as usize));
                } else {
                    for &col in &b.children {
                        column_specs.push((Some(col), tree.get(col).spans.colspan.max(1) as usize));
                    }
                }
            }
            _ => {}
        }
    }
    let mut groups = Vec::new();
    groups.extend(header);
    groups.extend(bodies);
    groups.extend(footer);
    Structure {
        captions,
        groups,
        column_specs,
    }
}

const fn style_rank(style: BorderStyle) -> u8 {
    match style {
        BorderStyle::Hidden => 10,
        BorderStyle::Double => 9,
        BorderStyle::Solid => 8,
        BorderStyle::Dashed => 7,
        BorderStyle::Dotted => 6,
        BorderStyle::Ridge => 5,
        BorderStyle::Outset => 4,
        BorderStyle::Groove => 3,
        BorderStyle::Inset => 2,
        BorderStyle::None => 0,
    }
}

/// One border candidate: (style, width).
fn side(style: &ComputedValues, index: usize) -> (BorderStyle, f32) {
    let r = &style.reset;
    match index {
        0 => (r.border_top_style, r.border_top_width),
        1 => (r.border_right_style, r.border_right_width),
        2 => (r.border_bottom_style, r.border_bottom_width),
        _ => (r.border_left_style, r.border_left_width),
    }
}

/// Collapsed border conflict resolution (CSS 2.1 §17.6.2.1): the width of the winner.
fn resolve_collapsed(candidates: &[(BorderStyle, f32)]) -> f32 {
    if candidates.iter().any(|(s, _)| *s == BorderStyle::Hidden) {
        return 0.0;
    }
    let mut best: Option<(BorderStyle, f32)> = None;
    for &(style, width) in candidates {
        if style == BorderStyle::None {
            continue;
        }
        best = match best {
            None => Some((style, width)),
            Some((bs, bw)) => {
                if width > bw
                    || ((width - bw).abs() < f32::EPSILON && style_rank(style) > style_rank(bs))
                {
                    Some((style, width))
                } else {
                    Some((bs, bw))
                }
            }
        };
    }
    best.map_or(0.0, |(_, w)| w)
}

/// Takes the cells of row `row` off the front of `left`, which are in row order and hold no
/// earlier row's.
fn take_row<'c>(left: &mut &'c [Cell], row: usize) -> &'c [Cell] {
    let count = left
        .iter()
        .take_while(|cell| {
            #[cfg(test)]
            tests::VISITED.set(tests::VISITED.get() + 1);
            cell.row == row
        })
        .count();
    let (cells, rest) = left.split_at(count);
    *left = rest;
    cells
}

/// Lays out a table.
#[allow(clippy::too_many_lines, clippy::many_single_char_names)]
// The table algorithm's phases share the slot grid; short names index rows and columns.
pub fn layout_table(e: &mut Engine<'_>, id: BoxId, input: Input) -> Output {
    let tree = e.tree;
    let table = tree.get(id);
    let style = &table.style;
    let collapse = style.inherited.border_collapse == BorderCollapse::Collapse;
    let (hs, vs) = if collapse {
        (0.0, 0.0)
    } else {
        style.inherited.border_spacing
    };
    let s = structure(e, id);

    // Slot grid.
    let mut cells: Vec<Cell> = Vec::new();
    let mut rows: Vec<(BoxId, usize)> = Vec::new(); // (row box, group index)
    let mut occupied: Vec<Vec<bool>> = Vec::new();
    for (group_index, (_, group_rows)) in s.groups.iter().enumerate() {
        let group_start = rows.len();
        let group_end = group_start + group_rows.len();
        for &row in group_rows {
            let r = rows.len();
            rows.push((row, group_index));
            if occupied.len() <= r {
                occupied.resize(r + 1, Vec::new());
            }
            let mut col = 0;
            for &cell in &tree.get(row).children {
                let cb = tree.get(cell);
                if cb.kind != BoxKind::Cell {
                    continue;
                }
                while occupied[r].get(col).copied().unwrap_or(false) {
                    col += 1;
                }
                let colspan = (cb.spans.colspan.max(1) as usize).min(1000);
                let rowspan = if cb.spans.rowspan == 0 {
                    group_end - r
                } else {
                    (cb.spans.rowspan as usize).min(group_end - r).max(1)
                };
                for rr in r..r + rowspan {
                    if occupied.len() <= rr {
                        occupied.resize(rr + 1, Vec::new());
                    }
                    if occupied[rr].len() < col + colspan {
                        occupied[rr].resize(col + colspan, false);
                    }
                    for slot in &mut occupied[rr][col..col + colspan] {
                        *slot = true;
                    }
                }
                cells.push(Cell {
                    id: cell,
                    row: r,
                    col,
                    colspan,
                    rowspan,
                    border: cb.style.border(),
                    min: 0.0,
                    max: 0.0,
                    height: 0.0,
                    baseline: 0.0,
                });
                col += colspan;
            }
        }
    }
    let spec_cols: usize = s.column_specs.iter().map(|(_, n)| n).sum();
    let ncols = cells
        .iter()
        .map(|c| c.col + c.colspan)
        .max()
        .unwrap_or(0)
        .max(spec_cols);
    let nrows = rows.len();

    // Collapsed borders.
    let mut table_border = style.border();
    let mut padding = style.padding(input.parent.width);
    if collapse {
        padding = Sides::ZERO;
        let cell_at = |r: usize, c: usize, cells: &[Cell]| {
            cells.iter().position(|x| {
                r >= x.row && r < x.row + x.rowspan && c >= x.col && c < x.col + x.colspan
            })
        };
        let snapshot = cells.clone();
        for cell in &mut cells {
            let own = &tree.get(cell.id).style;
            let row_style = &tree.get(rows[cell.row].0).style;
            let mut used = [0.0f32; 4];
            for (index, value) in used.iter_mut().enumerate() {
                let mut candidates = vec![side(own, index)];
                let neighbor = match index {
                    0 => cell
                        .row
                        .checked_sub(1)
                        .and_then(|r| cell_at(r, cell.col, &snapshot)),
                    1 => cell_at(cell.row, cell.col + cell.colspan, &snapshot),
                    2 => cell_at(cell.row + cell.rowspan, cell.col, &snapshot),
                    _ => cell
                        .col
                        .checked_sub(1)
                        .and_then(|c| cell_at(cell.row, c, &snapshot)),
                };
                if let Some(n) = neighbor {
                    candidates.push(side(&tree.get(snapshot[n].id).style, (index + 2) % 4));
                } else {
                    candidates.push(side(style, index));
                }
                if index == 0 || index == 2 {
                    candidates.push(side(row_style, index));
                }
                *value = resolve_collapsed(&candidates) / 2.0;
            }
            cell.border = Sides::new(used[0], used[1], used[2], used[3]);
        }
        // The table's border is half of the outer collapsed borders.
        let edge = |index: usize, cells: &[Cell]| -> f32 {
            cells
                .iter()
                .filter(|c| match index {
                    0 => c.row == 0,
                    1 => c.col + c.colspan == ncols,
                    2 => c.row + c.rowspan == nrows,
                    _ => c.col == 0,
                })
                .map(|c| match index {
                    0 => c.border.top,
                    1 => c.border.right,
                    2 => c.border.bottom,
                    _ => c.border.left,
                })
                .fold(0.0f32, f32::max)
        };
        if !cells.is_empty() {
            table_border = Sides::new(
                edge(0, &cells),
                edge(1, &cells),
                edge(2, &cells),
                edge(3, &cells),
            );
        }
    }
    let pb = padding + table_border;

    // Cell intrinsic widths.
    for cell in &mut cells {
        let cs = &tree.get(cell.id).style;
        let border_delta = cell.border.horizontal() - cs.border().horizontal();
        let min = e.intrinsic(cell.id, Constraint::Min) + border_delta;
        let max = e.intrinsic(cell.id, Constraint::Max) + border_delta;
        let pb_cell = cs.padding(None).horizontal() + cell.border.horizontal();
        let specified = match &cs.reset.width {
            CssSize::LengthPercentage(lp) => lp
                .as_length()
                .map(|w| if cs.is_border_box() { w } else { w + pb_cell }),
            _ => None,
        };
        cell.min = min.max(pb_cell);
        cell.max = specified.map_or(max, |w| w.max(min)).max(cell.min);
    }

    // Column constraints.
    let mut columns = vec![Column::default(); ncols];
    let mut index = 0;
    for &(col_box, span) in &s.column_specs {
        if let Some(col_box) = col_box {
            let cs = &tree.get(col_box).style;
            if let CssSize::LengthPercentage(lp) = &cs.reset.width {
                for column in &mut columns[index.min(ncols)..(index + span).min(ncols)] {
                    if let Some(w) = lp.as_length() {
                        column.fixed = Some(w);
                    } else if let bmux_css::values::length::ComputedLengthPercentage::Percentage(
                        p,
                    ) = lp
                    {
                        column.percent = Some(*p);
                    }
                }
            }
        }
        index += span;
    }
    for cell in cells.iter().filter(|c| c.colspan == 1) {
        let col = &mut columns[cell.col];
        col.min = col.min.max(cell.min);
        col.max = col.max.max(cell.max);
        let cs = &tree.get(cell.id).style;
        if let CssSize::LengthPercentage(lp) = &cs.reset.width {
            if let bmux_css::values::length::ComputedLengthPercentage::Percentage(p) = lp {
                col.percent = Some(col.percent.unwrap_or(0.0).max(*p));
            } else if lp.as_length().is_some() {
                col.fixed = Some(col.fixed.unwrap_or(0.0).max(cell.max));
            }
        }
    }
    for col in &mut columns {
        if let Some(f) = col.fixed {
            col.max = col.max.max(f).max(col.min);
            col.min = col.min.max(if col.max > col.min {
                col.min
            } else {
                f.min(col.max)
            });
        }
        col.max = col.max.max(col.min);
    }
    let mut spanning: Vec<&Cell> = cells.iter().filter(|c| c.colspan > 1).collect();
    spanning.sort_by_key(|c| c.colspan);
    for cell in spanning {
        let range = cell.col..cell.col + cell.colspan;
        #[allow(clippy::cast_precision_loss)]
        // Spans are small.
        let spacing = hs * (cell.colspan - 1) as f32;
        let current_min: f32 = columns[range.clone()].iter().map(|c| c.min).sum::<f32>() + spacing;
        let current_max: f32 = columns[range.clone()].iter().map(|c| c.max).sum::<f32>() + spacing;
        if cell.min > current_min {
            let extra = cell.min - current_min;
            let weight: f32 = columns[range.clone()].iter().map(|c| c.max).sum();
            #[allow(clippy::cast_precision_loss)]
            let n = cell.colspan as f32;
            for col in &mut columns[range.clone()] {
                col.min += if weight > 0.0 {
                    extra * col.max / weight
                } else {
                    extra / n
                };
                col.max = col.max.max(col.min);
            }
        }
        let current_max =
            current_max.max(columns[range.clone()].iter().map(|c| c.max).sum::<f32>() + spacing);
        if cell.max > current_max {
            let extra = cell.max - current_max;
            let weight: f32 = columns[range.clone()].iter().map(|c| c.max).sum();
            #[allow(clippy::cast_precision_loss)]
            let n = cell.colspan as f32;
            for col in &mut columns[range] {
                col.max += if weight > 0.0 {
                    extra * col.max / weight
                } else {
                    extra / n
                };
            }
        }
    }

    #[allow(clippy::cast_precision_loss)]
    // Column counts are small.
    let spacing_total = if ncols > 0 {
        hs * (ncols + 1) as f32
    } else {
        0.0
    };
    let min_cols: f32 = columns.iter().map(|c| c.min).sum();
    let max_cols: f32 = columns.iter().map(|c| c.max).sum();
    let min_width = min_cols + spacing_total + pb.horizontal();
    let max_width = max_cols + spacing_total + pb.horizontal();

    // Table width.
    let own = e.own_sizes(id, &input);
    let margin = style.margin_or_zero(input.parent.width);
    let fixed_layout =
        style.reset.table_layout == TableLayout::Fixed && own.preferred.width.is_some();
    let width = match (input.known.width, own.preferred.width) {
        (Some(w), _) => w.max(if fixed_layout { 0.0 } else { min_width }),
        (None, Some(w)) => {
            if fixed_layout {
                w
            } else {
                w.max(min_width)
            }
        }
        (None, None) => match input.available.width {
            AvailableSpace::MinContent => min_width,
            AvailableSpace::MaxContent => max_width,
            AvailableSpace::Definite(available) => max_width
                .min(available - margin.horizontal())
                .max(min_width),
        },
    };
    let width = if input.sizing == Sizing::Content {
        match input.available.width {
            AvailableSpace::MinContent => min_width,
            _ => max_width,
        }
    } else {
        clamp_opt(width, own.min.width, own.max.width).max(if fixed_layout {
            pb.horizontal()
        } else {
            min_width
        })
    };
    let available_cols = (width - pb.horizontal() - spacing_total).max(0.0);

    // Column widths.
    if fixed_layout {
        let first_row: Vec<&Cell> = cells.iter().filter(|c| c.row == 0).collect();
        for cell in first_row {
            let cs = &tree.get(cell.id).style;
            if let CssSize::LengthPercentage(lp) = &cs.reset.width {
                let w = crate::style::resolve_lp(lp, Some(available_cols)).unwrap_or(0.0);
                let w = if cs.is_border_box() {
                    w
                } else {
                    w + cs.padding(None).horizontal() + cell.border.horizontal()
                };
                #[allow(clippy::cast_precision_loss)]
                let each = w / cell.colspan as f32;
                for col in &mut columns[cell.col..cell.col + cell.colspan] {
                    if col.fixed.is_none() {
                        col.fixed = Some(each);
                    }
                }
            }
        }
        let fixed_sum: f32 = columns.iter().filter_map(|c| c.fixed).sum();
        let auto_count = columns.iter().filter(|c| c.fixed.is_none()).count();
        #[allow(clippy::cast_precision_loss)]
        let share = if auto_count > 0 {
            (available_cols - fixed_sum).max(0.0) / auto_count as f32
        } else {
            0.0
        };
        for col in &mut columns {
            col.width = col.fixed.unwrap_or(share);
        }
        let total: f32 = columns.iter().map(|c| c.width).sum();
        if auto_count == 0 && total < available_cols && total > 0.0 {
            let scale = available_cols / total;
            for col in &mut columns {
                col.width *= scale;
            }
        }
    } else {
        for col in &mut columns {
            if let Some(p) = col.percent {
                col.width = (p * available_cols).max(col.min);
            }
        }
        let percent_sum: f32 = columns
            .iter()
            .filter(|c| c.percent.is_some())
            .map(|c| c.width)
            .sum();
        let rest = (available_cols - percent_sum).max(0.0);
        let others: Vec<usize> = (0..ncols)
            .filter(|&i| columns[i].percent.is_none())
            .collect();
        let min_sum: f32 = others.iter().map(|&i| columns[i].min).sum();
        let max_sum: f32 = others.iter().map(|&i| columns[i].max).sum();
        if rest >= max_sum {
            let extra = rest - max_sum;
            let auto: Vec<usize> = others
                .iter()
                .copied()
                .filter(|&i| columns[i].fixed.is_none())
                .collect();
            let targets = if auto.is_empty() {
                others.clone()
            } else {
                auto
            };
            let weight: f32 = targets.iter().map(|&i| columns[i].max).sum();
            for &i in &others {
                columns[i].width = columns[i].max;
            }
            #[allow(clippy::cast_precision_loss)]
            let n = targets.len().max(1) as f32;
            for &i in &targets {
                columns[i].width += if weight > 0.0 {
                    extra * columns[i].max / weight
                } else {
                    extra / n
                };
            }
        } else if rest > min_sum && max_sum > min_sum {
            let ratio = (rest - min_sum) / (max_sum - min_sum);
            for &i in &others {
                columns[i].width =
                    f32::mul_add(columns[i].max - columns[i].min, ratio, columns[i].min);
            }
        } else {
            for &i in &others {
                columns[i].width = columns[i].min;
            }
        }
    }

    // Column positions.
    let mut col_x = Vec::with_capacity(ncols + 1);
    let mut x = hs;
    for col in &columns {
        col_x.push(x);
        x += col.width + hs;
    }
    col_x.push(x);
    let grid_width = width - pb.horizontal();
    let rtl = style.is_rtl();
    let cell_width = |cell: &Cell| -> f32 {
        #[allow(clippy::cast_precision_loss)]
        let spacing = hs * (cell.colspan - 1) as f32;
        columns[cell.col..cell.col + cell.colspan]
            .iter()
            .map(|c| c.width)
            .sum::<f32>()
            + spacing
    };

    // Row heights.
    let mut row_heights = vec![0.0f32; nrows];
    let mut row_baselines = vec![0.0f32; nrows];
    let mut row_descent = vec![0.0f32; nrows];
    let cb = Size::new(Some(grid_width), None);
    for cell in &mut cells {
        let w = cell_width(cell);
        let out = e.layout_box(
            cell.id,
            Input {
                known: Size::new(Some(w), None),
                parent: cb,
                available: Size::new(AvailableSpace::Definite(w), AvailableSpace::MaxContent),
                mode: Mode::Size,
                needs: Needs::All,
                sizing: Sizing::Inherent,
                definite: crate::geom::Size::new(true, true),
            },
        );
        let cs = &tree.get(cell.id).style;
        let border_delta = cell.border.vertical() - cs.border().vertical();
        cell.height = out.size.height + border_delta;
        let content_top = cell.border.top + cs.padding(Some(grid_width)).top;
        cell.baseline = out.first_baseline.map_or_else(
            || cell.height - cell.border.bottom - cs.padding(Some(grid_width)).bottom,
            |b| b + cell.border.top - cs.border().top,
        );
        let _ = content_top;
        if cell.rowspan == 1 {
            if matches!(cs.reset.vertical_align, VerticalAlign::Baseline) {
                row_baselines[cell.row] = row_baselines[cell.row].max(cell.baseline);
                row_descent[cell.row] = row_descent[cell.row].max(cell.height - cell.baseline);
            }
            row_heights[cell.row] = row_heights[cell.row].max(cell.height);
        }
    }
    for r in 0..nrows {
        row_heights[r] = row_heights[r].max(row_baselines[r] + row_descent[r]);
        let row_style = &tree.get(rows[r].0).style;
        if let Some(h) = row_style.preferred_size(Size::NONE).height {
            row_heights[r] = row_heights[r].max(h);
        }
    }
    for cell in cells.iter().filter(|c| c.rowspan > 1) {
        #[allow(clippy::cast_precision_loss)]
        let spacing = vs * (cell.rowspan - 1) as f32;
        let current: f32 = row_heights[cell.row..cell.row + cell.rowspan]
            .iter()
            .sum::<f32>()
            + spacing;
        if cell.height > current {
            row_heights[cell.row + cell.rowspan - 1] += cell.height - current;
        }
    }
    #[allow(clippy::cast_precision_loss)]
    let v_spacing_total = if nrows > 0 {
        vs * (nrows + 1) as f32
    } else {
        0.0
    };
    let rows_total: f32 = row_heights.iter().sum::<f32>() + v_spacing_total;
    let grid_height_content = own
        .preferred
        .height
        .map_or(rows_total, |h| (h - pb.vertical()).max(rows_total));
    let grid_height_content = input.known.height.map_or(grid_height_content, |h| {
        let captions_h = 0.0;
        (h - pb.vertical() - captions_h).max(rows_total)
    });
    if grid_height_content > rows_total + 0.001 && nrows > 0 {
        let extra = grid_height_content - rows_total;
        let total: f32 = row_heights.iter().sum();
        #[allow(clippy::cast_precision_loss)]
        let n = nrows as f32;
        for h in &mut row_heights {
            *h += if total > 0.0 {
                extra * *h / total
            } else {
                extra / n
            };
        }
    }
    let mut row_y = Vec::with_capacity(nrows + 1);
    let mut y = vs;
    for h in &row_heights {
        row_y.push(y);
        y += h + vs;
    }
    row_y.push(y);
    let grid_height = grid_height_content + pb.vertical();

    // Captions.
    let mut caption_layouts = Vec::new();
    let mut top_captions = 0.0;
    let mut bottom_captions = 0.0;
    for &caption in &s.captions {
        let cs = &tree.get(caption).style;
        let m = cs.margin_or_zero(Some(width));
        let w = (width - m.horizontal()).max(0.0);
        let out = e.layout_box(
            caption,
            Input {
                known: Size::new(Some(w), None),
                parent: Size::new(Some(width), None),
                available: Size::new(AvailableSpace::Definite(w), AvailableSpace::MaxContent),
                mode: input.mode,
                needs: Needs::All,
                sizing: Sizing::Inherent,
                definite: crate::geom::Size::new(true, true),
            },
        );
        let outer = out.size.height + m.vertical();
        let top = cs.inherited.caption_side == CaptionSide::Top;
        if top {
            top_captions += outer;
        } else {
            bottom_captions += outer;
        }
        caption_layouts.push((top, m, out));
    }
    let size = Size::new(width, top_captions + grid_height + bottom_captions);
    let grid_origin = Point::new(pb.left, top_captions + pb.top);
    let first_baseline = if nrows > 0 {
        Some(
            grid_origin.y
                + row_y[0]
                + if row_baselines[0] > 0.0 {
                    row_baselines[0]
                } else {
                    row_heights[0]
                },
        )
    } else {
        None
    };
    if input.mode == Mode::Size {
        return Output {
            size,
            first_baseline,
            last_baseline: first_baseline,
            fragment: None,
            hoisted: Vec::new(),
        };
    }

    // Fragments.
    let mut children: Vec<Child> = Vec::new();
    let mut hoisted = Vec::new();
    let mut top_y = 0.0;
    let mut bottom_y = top_captions + grid_height;
    for (top, m, out) in caption_layouts {
        let Some(fragment) = out.fragment else {
            continue;
        };
        let y = if top { top_y } else { bottom_y };
        let offset = Point::new(m.left, y + m.top);
        hoisted.extend(out.hoisted.iter().map(|h| h.translated(offset)));
        children.push(Child { offset, fragment });
        if top {
            top_y += out.size.height + m.vertical();
        } else {
            bottom_y += out.size.height + m.vertical();
        }
    }
    let mirror = |x: f32, w: f32| if rtl { grid_width - x - w } else { x };
    let mut row_index = 0;
    // The cells of the rows not done yet (they come row by row).
    let mut cells_left = cells.as_slice();
    for (group, group_rows) in &s.groups {
        if group_rows.is_empty() {
            continue;
        }
        let first = row_index;
        let last = row_index + group_rows.len() - 1;
        let group_y = row_y[first];
        let group_h = row_y[last] + row_heights[last] - group_y;
        let group_x = hs;
        let group_w = 2.0f32.mul_add(-hs, grid_width).max(0.0);
        let mut row_fragments = Vec::new();
        for r in first..=last {
            let row_box = rows[r].0;
            let mut cell_fragments = Vec::new();
            for cell in take_row(&mut cells_left, r) {
                let w = cell_width(cell);
                #[allow(clippy::cast_precision_loss)]
                let h = f32::mul_add(
                    vs,
                    (cell.rowspan - 1) as f32,
                    row_heights[cell.row..cell.row + cell.rowspan]
                        .iter()
                        .sum::<f32>(),
                );
                let out = e.layout_box(
                    cell.id,
                    Input {
                        known: Size::new(Some(w), None),
                        parent: cb,
                        available: Size::new(
                            AvailableSpace::Definite(w),
                            AvailableSpace::MaxContent,
                        ),
                        mode: Mode::Layout,
                        needs: Needs::All,
                        sizing: Sizing::Inherent,
                        definite: crate::geom::Size::new(true, true),
                    },
                );
                let Some(fragment) = out.fragment else {
                    continue;
                };
                let cs = &tree.get(cell.id).style;
                let delta = match cs.reset.vertical_align {
                    VerticalAlign::Top => 0.0,
                    VerticalAlign::Middle => (h - cell.height) / 2.0,
                    VerticalAlign::Bottom => h - cell.height,
                    _ if cell.rowspan == 1 => row_baselines[r] - cell.baseline,
                    _ => 0.0,
                };
                let mut fragment = (*fragment).clone();
                let border_shift = Point::new(
                    cell.border.left - fragment.border.left,
                    cell.border.top - fragment.border.top,
                );
                for child in &mut fragment.children {
                    child.offset =
                        child.offset + Point::new(border_shift.x, border_shift.y + delta.max(0.0));
                }
                fragment.size = Size::new(w, h);
                fragment.border = cell.border;
                fragment.compute_overflow();
                let x = mirror(col_x[cell.col], w);
                // Cells are positioned relative to the row.
                let offset = Point::new(x - group_x, 0.0);
                hoisted.extend(
                    out.hoisted
                        .iter()
                        .map(|hh| hh.translated(grid_origin + Point::new(x, row_y[r]))),
                );
                cell_fragments.push(Child {
                    offset,
                    fragment: Arc::new(fragment),
                });
            }
            let mut row_fragment =
                Fragment::new(FragmentKind::Box, Size::new(group_w, row_heights[r]));
            row_fragment.box_id = Some(row_box);
            row_fragment.node = tree.get(row_box).node;
            row_fragment.children = cell_fragments;
            row_fragment.compute_overflow();
            row_fragments.push(Child {
                offset: Point::new(0.0, row_y[r] - group_y),
                fragment: Arc::new(row_fragment),
            });
        }
        let mut group_fragment = Fragment::new(FragmentKind::Box, Size::new(group_w, group_h));
        group_fragment.box_id = Some(*group);
        group_fragment.node = tree.get(*group).node;
        group_fragment.children = row_fragments;
        group_fragment.compute_overflow();
        children.push(Child {
            offset: grid_origin + Point::new(group_x, group_y),
            fragment: Arc::new(group_fragment),
        });
        row_index = last + 1;
    }
    let mut fragment = Fragment::new(FragmentKind::Box, size);
    fragment.box_id = Some(id);
    fragment.node = table.node;
    fragment.border = table_border;
    fragment.padding = padding;
    fragment.margin = margin;
    fragment.children = children;
    fragment.baseline = first_baseline;
    let remaining = positioned::layout_hoisted(e, id, &mut fragment, hoisted);
    fragment.compute_overflow();
    Output {
        size,
        first_baseline,
        last_baseline: first_baseline,
        fragment: Some(Arc::new(fragment)),
        hoisted: remaining,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        /// Cells looked at while collecting the rows' fragments.
        pub static VISITED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[test]
    fn rows_find_their_cells_without_reading_the_table_again() {
        const ROWS: usize = 300;
        let markup = format!(
            "<table>{}</table>",
            "<tr><td>a</td><td>b</td></tr>".repeat(ROWS)
        );
        let (source, _) = crate::markup::parse(&markup);
        VISITED.set(0);
        crate::LayoutTree::new(&source).layout(
            Size::new(
                AvailableSpace::Definite(100.0),
                AvailableSpace::Definite(100.0),
            ),
            &crate::text::MonospaceMeasurer::ahem(),
        );
        let visited = VISITED.get();
        assert!(visited >= 2 * ROWS, "{visited} cells");
        assert!(visited <= 3 * ROWS + 1, "{visited} cells");
    }

    #[test]
    fn collapsed_border_conflicts() {
        assert!(
            (resolve_collapsed(&[(BorderStyle::Solid, 2.0), (BorderStyle::Solid, 4.0)]) - 4.0)
                .abs()
                < 0.01
        );
        assert!(
            resolve_collapsed(&[(BorderStyle::Hidden, 1.0), (BorderStyle::Solid, 4.0)]).abs()
                < 0.01
        );
        assert!(
            (resolve_collapsed(&[(BorderStyle::None, 9.0), (BorderStyle::Dotted, 1.0)]) - 1.0)
                .abs()
                < 0.01
        );
    }
}
