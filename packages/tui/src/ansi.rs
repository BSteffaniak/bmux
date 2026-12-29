//! ANSI terminal backend helpers.

mod log;
pub use log::AnsiLog;

use std::io::{self, Write};

use crate::buffer::Buffer;
use crate::capabilities::{AnsiOutput, TerminalColorDepth};
use crate::frame::Cursor;
use crate::geometry::Point;
use crate::style::{Color, Modifier, Style, UnderlineKind};
use crate::text::{Line, Span};
use crate::text_width::display_width;

/// Write a full buffer frame using ANSI escape sequences.
///
/// This renderer is intentionally simple: it paints every row in the buffer and
/// leaves damage-aware flushing for a later backend layer. Colors are emitted
/// exactly as stored; see [`write_ansi_frame_with_color_depth`] to reduce them.
///
/// # Errors
///
/// Returns any I/O error reported by `writer`.
pub fn write_ansi_frame(
    writer: &mut impl Write,
    buffer: &Buffer,
    cursor: Option<Cursor>,
) -> io::Result<()> {
    write_ansi_frame_with_color_depth(writer, buffer, cursor, TerminalColorDepth::TrueColor)
}

/// Write a full buffer frame, reducing colors to `depth`.
///
/// See [`Style::quantized`] for the reduction rules.
///
/// # Errors
///
/// Returns any I/O error reported by `writer`.
pub fn write_ansi_frame_with_color_depth<'links>(
    writer: &mut impl Write,
    buffer: &Buffer,
    cursor: Option<Cursor>,
    depth: impl Into<AnsiOutput<'links>>,
) -> io::Result<()> {
    let depth: AnsiOutput<'links> = depth.into();
    let area = buffer.area();
    let mut active_style = Style::new();
    write!(writer, "\x1b[?25l")?;
    begin_styles(writer, depth)?;
    for y in area.y..area.bottom() {
        emit_row_span(
            writer,
            buffer,
            y,
            area.x,
            area.right(),
            &mut active_style,
            depth,
        )?;
    }
    end_styles(writer, depth)?;
    write_ansi_cursor(writer, cursor)
}

/// Paint a buffer at the current cursor row without absolute positioning.
///
/// Each row is cleared before painting and ends at column zero of the next row.
/// The caller owns row reservation and must leave a spare terminal column to
/// avoid automatic wrapping. Uses the same style and wide-cell encoder as frames.
///
/// # Errors
/// Returns any writer error.
pub fn write_ansi_inline_frame(writer: &mut impl Write, buffer: &Buffer) -> io::Result<()> {
    write_ansi_inline_frame_with_color_depth(writer, buffer, TerminalColorDepth::TrueColor)
}

/// Paint an inline buffer like [`write_ansi_inline_frame`], reducing colors to `depth`.
///
/// # Errors
/// Returns any writer error.
pub fn write_ansi_inline_frame_with_color_depth<'links>(
    writer: &mut impl Write,
    buffer: &Buffer,
    depth: impl Into<AnsiOutput<'links>>,
) -> io::Result<()> {
    let depth: AnsiOutput<'links> = depth.into();
    let area = buffer.area();
    let mut style = Style::new();
    write_ansi_style(writer, style, depth)?;
    for y in area.y..area.bottom() {
        writer.write_all(b"\r\x1b[2K")?;
        emit_row_cells(
            writer,
            buffer,
            y,
            area.x,
            area.right(),
            &mut style,
            depth,
            false,
        )?;
        writer.write_all(b"\r\n")?;
    }
    write_ansi_style(writer, Style::new(), depth)
}

/// Update a same-sized inline buffer from the cursor row immediately below it.
///
/// Only changed cell spans are emitted; unchanged frames emit no bytes. The
/// cursor returns below the buffer without newlines or clearing visible rows.
///
/// # Errors
/// Returns a writer error or invalid input for differently sized buffers.
pub fn write_ansi_inline_frame_diff(
    writer: &mut impl Write,
    previous: &Buffer,
    current: &Buffer,
) -> io::Result<()> {
    write_ansi_inline_frame_diff_with_color_depth(
        writer,
        previous,
        current,
        TerminalColorDepth::TrueColor,
    )
}

/// Update an inline buffer like [`write_ansi_inline_frame_diff`], reducing colors to `depth`.
///
/// # Errors
/// Returns a writer error or invalid input for differently sized buffers.
pub fn write_ansi_inline_frame_diff_with_color_depth<'links>(
    writer: &mut impl Write,
    previous: &Buffer,
    current: &Buffer,
    depth: impl Into<AnsiOutput<'links>>,
) -> io::Result<()> {
    let depth: AnsiOutput<'links> = depth.into();
    if previous.area() != current.area() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "inline diff requires matching frame areas",
        ));
    }
    let area = current.area();
    let mut style = Style::new();
    let mut started = false;
    for y in area.y..area.bottom() {
        if let Some((start, end)) = changed_row_suffix(previous, current, y, area.x..area.right()) {
            if !started {
                write_ansi_style(writer, style, depth)?;
                started = true;
            }
            let distance = area.bottom() - y;
            write!(writer, "\r\x1b[{distance}A")?;
            let column = start - area.x;
            if column > 0 {
                write!(writer, "\x1b[{column}C")?;
            }
            emit_row_cells(writer, current, y, start, end, &mut style, depth, false)?;
            write!(writer, "\r\x1b[{distance}B")?;
        }
    }
    if started {
        write_ansi_style(writer, Style::new(), depth)?;
    }
    Ok(())
}

/// Statistics from a damage-aware ANSI frame write.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AnsiFrameDiffStats {
    /// Number of changed cells written.
    pub changed_cells: usize,
    /// Whether the renderer fell back to a full frame repaint.
    pub full_repaint: bool,
}

/// Write only changed cells between two buffers using ANSI escape sequences.
///
/// If buffer areas differ, this falls back to [`write_ansi_frame`] and reports
/// `full_repaint = true`.
///
/// # Errors
///
/// Returns any I/O error reported by `writer`.
pub fn write_ansi_frame_diff(
    writer: &mut impl Write,
    previous: &Buffer,
    current: &Buffer,
    cursor: Option<Cursor>,
) -> io::Result<AnsiFrameDiffStats> {
    write_ansi_frame_diff_with_color_depth(
        writer,
        previous,
        current,
        cursor,
        TerminalColorDepth::TrueColor,
    )
}

/// Write only changed cells like [`write_ansi_frame_diff`], reducing colors to `depth`.
///
/// # Errors
///
/// Returns any I/O error reported by `writer`.
pub fn write_ansi_frame_diff_with_color_depth<'links>(
    writer: &mut impl Write,
    previous: &Buffer,
    current: &Buffer,
    cursor: Option<Cursor>,
    depth: impl Into<AnsiOutput<'links>>,
) -> io::Result<AnsiFrameDiffStats> {
    let depth: AnsiOutput<'links> = depth.into();
    if previous.area() != current.area() {
        write_ansi_frame_with_color_depth(writer, current, cursor, depth)?;
        return Ok(AnsiFrameDiffStats {
            changed_cells: current.cells().len(),
            full_repaint: true,
        });
    }

    write_ansi_cells_diff(writer, previous, current, cursor, depth, None)
}

/// Write only changed cells like [`write_ansi_frame_diff_with_color_depth`], comparing only the
/// cells of `scope`: every cell outside it must be equal in `previous` and `current`.
pub(crate) fn write_ansi_frame_diff_within(
    writer: &mut impl Write,
    previous: &Buffer,
    current: &Buffer,
    cursor: Option<Cursor>,
    depth: AnsiOutput<'_>,
    scope: Option<&[crate::geometry::Rect]>,
) -> io::Result<AnsiFrameDiffStats> {
    if previous.area() != current.area() {
        return write_ansi_frame_diff_with_color_depth(writer, previous, current, cursor, depth);
    }
    write_ansi_cells_diff(writer, previous, current, cursor, depth, scope)
}

/// The columns of each row of `area` inside any of `regions`, widened by `widen` columns each
/// side, as one `start..end` span per row (empty when `start >= end`).
fn row_spans(
    area: crate::geometry::Rect,
    regions: &[crate::geometry::Rect],
    widen: u16,
) -> Vec<(u16, u16)> {
    let mut rows = vec![(u16::MAX, 0); usize::from(area.height)];
    for region in regions {
        let region = region.intersection(area);
        if region.is_empty() {
            continue;
        }
        let start = region.x.saturating_sub(widen).max(area.x);
        let end = region.right().saturating_add(widen).min(area.right());
        for y in region.y..region.bottom() {
            let row = &mut rows[usize::from(y - area.y)];
            row.0 = row.0.min(start);
            row.1 = row.1.max(end);
        }
    }
    rows
}

/// Outcome of [`write_ansi_frame_scroll_diff_with_color_depth`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnsiScrollDiffStats {
    /// Cell diff written after any terminal scroll.
    pub diff: AnsiFrameDiffStats,
    /// Whether a terminal scroll region moved the rows before the diff.
    pub scrolled: bool,
}

/// Write the changes from `previous` to `current` after moving the terminal's
/// rows of `region` by `rows` with a scroll region (DECSTBM plus SU/SD).
///
/// Positive `rows` move content toward row 0. The cells are then diffed
/// against a model of the scrolled screen, so the visible result is exactly
/// `current`, the same as [`write_ansi_frame_diff_with_color_depth`]; only
/// the rows that did not merely move are written.
///
/// The scroll is emitted only when it is expressible: equal buffer areas,
/// `region` inside the area and spanning its full width, and
/// `0 < |rows| < region.height`. Otherwise this falls back to the plain diff
/// and reports `scrolled = false`. Callers must only request this when the
/// buffer area spans the terminal's full width (terminal scroll regions move
/// complete screen rows) and no out-of-band content, such as graphics
/// protocol placements, occupies the region.
///
/// # Errors
///
/// Returns any I/O error reported by `writer`.
pub fn write_ansi_frame_scroll_diff_with_color_depth<'links>(
    writer: &mut impl Write,
    previous: &Buffer,
    current: &Buffer,
    cursor: Option<Cursor>,
    depth: impl Into<AnsiOutput<'links>>,
    region: crate::geometry::Rect,
    rows: i64,
) -> io::Result<AnsiScrollDiffStats> {
    let depth: AnsiOutput<'links> = depth.into();
    let mut model = Buffer::empty(crate::geometry::Rect::new(0, 0, 0, 0));
    scroll_diff(
        writer,
        ScrollFrames {
            previous,
            current,
            cursor,
            depth,
            scope: None,
        },
        region,
        rows,
        false,
        &mut model,
    )
}

/// Write the changes from `previous` to `current` after moving the cells of
/// `region` by `rows` inside left/right margins.
///
/// The scroll uses DECLRMM with DECSLRM, DECSTBM, and SU/SD, leaving the
/// columns outside `region` untouched. Like [`write_ansi_frame_scroll_diff_with_color_depth`], the cells are then
/// diffed against a model of the scrolled screen, so the visible result is
/// exactly `current`. Only terminals that implement left/right margin mode
/// (DEC private mode 69) may receive this: elsewhere the margin sequence is
/// misread and the scroll moves whole rows, which the model does not expect.
///
/// The scroll is emitted only when it is expressible: equal buffer areas,
/// `region` inside the area, `0 < |rows| < region.height`, and no wide
/// grapheme of `previous` straddling either margin within the region's rows.
/// Otherwise this falls back to the plain diff and reports
/// `scrolled = false`.
///
/// # Errors
///
/// Returns any I/O error reported by `writer`.
pub fn write_ansi_frame_margin_scroll_diff_with_color_depth<'links>(
    writer: &mut impl Write,
    previous: &Buffer,
    current: &Buffer,
    cursor: Option<Cursor>,
    depth: impl Into<AnsiOutput<'links>>,
    region: crate::geometry::Rect,
    rows: i64,
) -> io::Result<AnsiScrollDiffStats> {
    let depth: AnsiOutput<'links> = depth.into();
    let mut model = Buffer::empty(crate::geometry::Rect::new(0, 0, 0, 0));
    scroll_diff(
        writer,
        ScrollFrames {
            previous,
            current,
            cursor,
            depth,
            scope: None,
        },
        region,
        rows,
        true,
        &mut model,
    )
}

/// The frames one scroll diff compares, and the cursor it ends with.
#[derive(Clone, Copy)]
pub(crate) struct ScrollFrames<'a> {
    pub(crate) previous: &'a Buffer,
    pub(crate) current: &'a Buffer,
    pub(crate) cursor: Option<Cursor>,
    pub(crate) depth: AnsiOutput<'a>,
    /// The only cells that may differ between `previous` and `current` (`None`: any), so the
    /// only ones compared, with the scrolled region.
    pub(crate) scope: Option<&'a [crate::geometry::Rect]>,
}

/// Move the terminal's cells of `region` by `rows` (full rows, or inside left/right margins
/// when `margins`), then diff `current` against that model of the scrolled screen, built in
/// the caller's reusable `model` (overwritten in place, so a retained model costs no
/// allocation). Falls back to the plain diff, reporting `scrolled = false`, when the scroll is
/// not expressible (see the public scroll diff functions).
pub(crate) fn scroll_diff(
    writer: &mut impl Write,
    frames: ScrollFrames<'_>,
    region: crate::geometry::Rect,
    rows: i64,
    margins: bool,
    model: &mut Buffer,
) -> io::Result<AnsiScrollDiffStats> {
    let (diff, moved) = scroll_moves_diff(writer, frames, &[(region, rows)], margins, model, None)?;
    Ok(AnsiScrollDiffStats {
        diff,
        scrolled: moved.first().copied().unwrap_or(false),
    })
}

/// Cells a frame painted while its other cells only moved (see
/// [`crate::presentation::PreparedPresentation::painted`]).
#[derive(Clone, Copy)]
pub(crate) struct PaintedOver<'a> {
    /// The regions painted.
    pub(crate) painted: &'a [crate::geometry::Rect],
    /// The moves the frame made, in order.
    pub(crate) moves: &'a [(crate::geometry::Rect, i64)],
}

/// [`scroll_diff`] for several moves, each of a region none of the others overlaps: the
/// expressible ones are emitted in order, then `current` is diffed once against the model with
/// all of them applied. Reports which moves were emitted.
///
/// With `painted_over`, when every move the frame made is emitted, the cells it only moved
/// already match the model, so only the painted ones are compared.
pub(crate) fn scroll_moves_diff(
    writer: &mut impl Write,
    frames: ScrollFrames<'_>,
    moves: &[(crate::geometry::Rect, i64)],
    margins: bool,
    model: &mut Buffer,
    painted_over: Option<PaintedOver<'_>>,
) -> io::Result<(AnsiFrameDiffStats, Vec<bool>)> {
    let ScrollFrames {
        previous,
        current,
        cursor,
        depth,
        scope,
    } = frames;
    let area = current.area();
    let full_width =
        |region: crate::geometry::Rect| region.x == area.x && region.width == area.width;
    let emitted: Vec<bool> = moves
        .iter()
        .map(|(region, rows)| {
            previous.area() == area
                && area.intersection(*region) == *region
                && !region.is_empty()
                && *rows != 0
                && rows.unsigned_abs() < u64::from(region.height)
                && (full_width(*region) || (margins && previous.band_has_clean_margins(*region)))
        })
        .collect();
    if !emitted.contains(&true) {
        let diff = write_ansi_frame_diff_within(writer, previous, current, cursor, depth, scope)?;
        return Ok((diff, emitted));
    }
    let applied: Vec<(crate::geometry::Rect, i64)> = moves
        .iter()
        .zip(&emitted)
        .filter(|(_, emitted)| **emitted)
        .map(|(scroll, _)| *scroll)
        .collect();
    for (region, rows) in &applied {
        write_scroll(writer, *region, *rows, full_width(*region), depth)?;
    }
    // The diff reads the model only in its scope (and a wide grapheme's other half beside it),
    // so only those cells of the scrolled screen are built when the scope is known.
    let scope = match painted_over {
        Some(painted_over)
            if painted_over
                .moves
                .iter()
                .all(|scroll| applied.contains(scroll)) =>
        {
            Some(painted_over.painted.to_vec())
        }
        _ => scope.map(|scope| {
            let mut scope = scope.to_vec();
            scope.extend(applied.iter().map(|(region, _)| *region));
            scope
        }),
    };
    match scope.as_deref() {
        Some(scope) if model.area() == area => {
            for ((start, end), y) in row_spans(area, scope, 2).into_iter().zip(area.y..) {
                if start < end {
                    scrolled_model_span(model, previous, &applied, y, start..end);
                }
            }
        }
        _ => {
            model.clone_from(previous);
            for (region, rows) in &applied {
                model.shift_band(*region, *rows);
            }
        }
    }
    let diff = write_ansi_cells_diff(writer, model, current, cursor, depth, scope.as_deref())?;
    Ok((diff, emitted))
}

/// Move the terminal's cells of `region` by `rows` (positive up) with a scroll region: full rows
/// when `full_width`, otherwise inside left/right margins (DECLRMM with DECSLRM).
pub(crate) fn write_scroll(
    writer: &mut impl Write,
    region: crate::geometry::Rect,
    rows: i64,
    full_width: bool,
    depth: AnsiOutput<'_>,
) -> io::Result<()> {
    let command = if rows > 0 { 'S' } else { 'T' };
    // Reset attributes first so the cells the terminal exposes are erased with
    // the default background, which is what the screen model assumes.
    writer.write_all(b"\x1b[?25l\x1b[0m")?;
    begin_styles(writer, depth)?;
    if full_width {
        write!(
            writer,
            "\x1b[{};{}r\x1b[{}{command}\x1b[r",
            u32::from(region.y) + 1,
            u32::from(region.bottom()),
            rows.unsigned_abs(),
        )
    } else {
        write!(
            writer,
            "\x1b[?69h\x1b[{};{}s\x1b[{};{}r\x1b[{}{command}\x1b[r\x1b[s\x1b[?69l",
            u32::from(region.x) + 1,
            u32::from(region.right()),
            u32::from(region.y) + 1,
            u32::from(region.bottom()),
            rows.unsigned_abs(),
        )
    }
}

/// Set row `y`, `columns`, of `model` to what the terminal shows there after `moves` (regions
/// none of which overlap, each moved by its rows, positive up) scroll `previous`.
fn scrolled_model_span(
    model: &mut Buffer,
    previous: &Buffer,
    moves: &[(crate::geometry::Rect, i64)],
    y: u16,
    columns: std::ops::Range<u16>,
) {
    let mut x = columns.start;
    while x < columns.end {
        let on_row =
            |(region, _): &&(crate::geometry::Rect, i64)| region.y <= y && y < region.bottom();
        if let Some((region, rows)) = moves
            .iter()
            .filter(on_row)
            .find(|(region, _)| region.x <= x && x < region.right())
        {
            let end = columns.end.min(region.right());
            let source = i64::from(y) + rows;
            if source >= i64::from(region.y) && source < i64::from(region.bottom()) {
                let source = u16::try_from(source).unwrap_or(y);
                model.copy_row_span_from(previous, source, y, x..end);
            } else {
                model.reset_span(y, x..end);
            }
            x = end;
        } else {
            let end = moves
                .iter()
                .filter(on_row)
                .map(|(region, _)| region.x)
                .filter(|start| *start > x)
                .min()
                .unwrap_or(columns.end)
                .min(columns.end);
            model.copy_row_span_from(previous, y, y, x..end);
            x = end;
        }
    }
}

fn write_ansi_cells_diff(
    writer: &mut impl Write,
    previous: &Buffer,
    current: &Buffer,
    cursor: Option<Cursor>,
    depth: AnsiOutput<'_>,
    scope: Option<&[crate::geometry::Rect]>,
) -> io::Result<AnsiFrameDiffStats> {
    let area = current.area();
    let mut active_style = Style::new();
    let mut changed_cells = 0usize;
    let spans = scope.map(|scope| row_spans(area, scope, 0));
    write!(writer, "\x1b[?25l")?;
    begin_styles(writer, depth)?;
    for y in area.y..area.bottom() {
        let columns = spans.as_ref().map_or_else(
            || area.x..area.right(),
            |spans| {
                let (start, end) = spans[usize::from(y - area.y)];
                start..end.max(start)
            },
        );
        if let Some((start, end)) = changed_row_suffix(previous, current, y, columns) {
            changed_cells = changed_cells.saturating_add(emit_sparse_row_span(
                writer,
                previous,
                current,
                y,
                start..end,
                &mut active_style,
                depth,
            )?);
        }
    }
    end_styles(writer, depth)?;
    write_ansi_cursor(writer, cursor)?;
    Ok(AnsiFrameDiffStats {
        changed_cells,
        full_repaint: false,
    })
}

pub(crate) fn write_ansi_cursor(writer: &mut impl Write, cursor: Option<Cursor>) -> io::Result<()> {
    if let Some(cursor) = cursor {
        write_ansi_move_to(writer, cursor.position)?;
        if cursor.visible {
            write!(writer, "\x1b[?25h")?;
        } else {
            write!(writer, "\x1b[?25l")?;
        }
    }
    Ok(())
}

// Only split at simple, self-contained cells. Leave wide, combining, disputed
// and malformed symbols to the normal emitter, including its cursor repairs.
fn gap_cell(buffer: &Buffer, point: Point) -> Option<(Style, usize)> {
    let cell = buffer.raw(point)?;
    if cell.width() != 1 || cell.is_wide_continuation() {
        return None;
    }
    let tables = buffer.tables();
    let len = match cell.single_byte() {
        Some(b' '..=b'~') => 1,
        None if tables.text(&cell) == "▀" => 3,
        _ => return None,
    };
    let style = tables.style(cell);
    style.link.is_none().then_some((style, len))
}

// Count with the real encoder so defaults, reverse, color reduction and reset
// selection cost exactly what would be sent. Never buffer the gap itself.
#[derive(Default)]
struct WireLength(usize);

impl Write for WireLength {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 += bytes.len();
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn gap_saves_bytes(
    buffer: &Buffer,
    y: u16,
    gap: std::ops::Range<u16>,
    depth: AnsiOutput<'_>,
) -> io::Result<bool> {
    let Some((left, _)) = gap_cell(buffer, Point::new(gap.start - 1, y)) else {
        return Ok(false);
    };
    let resume = Point::new(gap.end, y);
    let Some((right, _)) = gap_cell(buffer, resume) else {
        return Ok(false);
    };
    let mut jump = WireLength::default();
    write_ansi_move_to(&mut jump, resume)?;
    if left != right {
        write_ansi_style_change(&mut jump, left, right, depth)?;
    }
    let mut repaint = WireLength::default();
    let mut style = left;
    for x in gap {
        let Some((next, len)) = gap_cell(buffer, Point::new(x, y)) else {
            return Ok(false);
        };
        if style != next {
            write_ansi_style_change(&mut repaint, style, next, depth)?;
            style = next;
        }
        repaint.0 += len;
        if repaint.0 > jump.0 {
            return Ok(true);
        }
    }
    if style != right {
        write_ansi_style_change(&mut repaint, style, right, depth)?;
    }
    Ok(repaint.0 > jump.0)
}

// First split long plain runs, including links and complex neighbors. These gaps
// cost exactly one byte per cell and cannot
// affect the active style. A CUP is at most 14 bytes for u16 coordinates (plus
// one), so 16 cells conservatively pays for it without buffering or costing SGR.
fn emit_sparse_row_span(
    writer: &mut impl Write,
    previous: &Buffer,
    current: &Buffer,
    y: u16,
    span: std::ops::Range<u16>,
    active_style: &mut Style,
    depth: AnsiOutput<'_>,
) -> io::Result<usize> {
    let mut start = span.start;
    let mut x = start;
    let mut written = 0;
    while x < span.end {
        let gap_start = x;
        // Cells of one buffer share a style exactly when their style words are equal.
        let style = current
            .raw(Point::new(x, y))
            .map(crate::buffer::Cell::style_bits);
        while x < span.end {
            let point = Point::new(x, y);
            let Some(cell) = current.raw(point) else {
                break;
            };
            if !previous.same_cell_at(current, point)
                || Some(cell.style_bits()) != style
                || cell.width() != 1
                || cell.is_wide_continuation()
                || !cell
                    .single_byte()
                    .is_some_and(|byte| byte.is_ascii_graphic() || byte == b' ')
            {
                break;
            }
            x += 1;
        }
        if x - gap_start >= 16
            && gap_start > start
            && x < span.end
            && current
                .raw(Point::new(gap_start - 1, y))
                .is_some_and(|cell| Some(cell.style_bits()) == style)
            && current.raw(Point::new(x, y)).is_some_and(|cell| {
                Some(cell.style_bits()) == style && !cell.is_wide_continuation()
            })
        {
            written += emit_costed_span(
                writer,
                previous,
                current,
                y,
                start..gap_start,
                active_style,
                depth,
            )?;
            start = x;
        }
        // Advance past a changed/ineligible cell; an eligible run was already scanned.
        if x < span.end {
            x += 1;
        }
    }
    Ok(written
        + emit_costed_span(
            writer,
            previous,
            current,
            y,
            start..span.end,
            active_style,
            depth,
        )?)
}

fn emit_costed_span(
    writer: &mut impl Write,
    previous: &Buffer,
    current: &Buffer,
    y: u16,
    span: std::ops::Range<u16>,
    active_style: &mut Style,
    depth: AnsiOutput<'_>,
) -> io::Result<usize> {
    let mut start = span.start;
    let mut x = start;
    let mut written = 0;
    while x < span.end {
        let gap_start = x;
        while x < span.end {
            let point = Point::new(x, y);
            if !previous.same_cell_at(current, point) || gap_cell(current, point).is_none() {
                break;
            }
            x += 1;
        }
        if gap_start > start
            && gap_start < x
            && x < span.end
            && gap_saves_bytes(current, y, gap_start..x, depth)?
        {
            emit_row_span(writer, current, y, start, gap_start, active_style, depth)?;
            written += usize::from(gap_start - start);
            start = x;
        }
        // Advance past a changed/ineligible cell; an eligible run was already scanned.
        if x < span.end {
            x += 1;
        }
    }
    emit_row_span(writer, current, y, start, span.end, active_style, depth)?;
    Ok(written + usize::from(span.end - start))
}

fn changed_row_suffix(
    previous: &Buffer,
    current: &Buffer,
    y: u16,
    columns: std::ops::Range<u16>,
) -> Option<(u16, u16)> {
    let area = current.area();
    if columns.is_empty() {
        return None;
    }
    let row = usize::from(y - area.y) * usize::from(area.width);
    let start = row + usize::from(columns.start - area.x);
    let end = row + usize::from(columns.end - area.x);
    let (first, last) = previous.changed_run(current, start..end)?;
    let column = |offset: usize| columns.start + u16::try_from(offset).unwrap_or(u16::MAX);
    let first_changed = column(first);
    let last_changed = column(last);
    let mut start = first_changed;
    let mut end = last_changed.saturating_add(1).min(area.right());
    for buffer in [previous, current] {
        let first = Point::new(first_changed, y);
        if buffer
            .raw(first)
            .is_some_and(crate::buffer::Cell::is_wide_continuation)
            && first_changed > area.x
        {
            start = first_changed - 1;
        }
        if first_changed > area.x
            && buffer
                .raw(Point::new(first_changed - 1, y))
                .is_some_and(crate::buffer::Cell::is_wide_leader)
        {
            start = first_changed - 1;
        }
        let last = Point::new(last_changed, y);
        if buffer
            .raw(last)
            .is_some_and(crate::buffer::Cell::is_wide_leader)
        {
            end = last_changed.saturating_add(2).min(area.right());
        }
    }
    Some((start, end))
}

pub(crate) fn emit_row_span(
    writer: &mut impl Write,
    buffer: &Buffer,
    y: u16,
    start: u16,
    end: u16,
    active_style: &mut Style,
    depth: AnsiOutput<'_>,
) -> io::Result<()> {
    if start >= end {
        return Ok(());
    }
    write_ansi_move_to(writer, Point::new(start, y))?;
    emit_row_cells(writer, buffer, y, start, end, active_style, depth, true)
}

/// Whether an outer terminal may advance the cursor by a different width than
/// `bmux_cell_geometry` expects for `symbol`, requiring an explicit CUP
/// re-anchor before continuing the row.
///
/// A grapheme needs one when any of its scalars is one terminals disagree on
/// ([`width_disputed_scalar`]): symbols with emoji presentation, presentation
/// selectors, joiners, flags, keycaps and tag sequences. So does a cluster
/// whose later scalars have width of their own (spacing marks such as
/// Devanagari `ि`): terminals that measure scalar by scalar advance past them,
/// terminals that measure clusters do not. ASCII, Box Drawing
/// (`U+2500..=U+257F`), Block Elements (`U+2580..=U+259F`), Braille
/// (`U+2800..=U+28FF`), ordinary alphabetic scripts and their nonspacing marks
/// (accents, Thai vowels above and below) return `false` so borders, spinners
/// and prose incur zero extra bytes.
fn needs_cursor_reanchor(symbol: &str) -> bool {
    symbol.chars().any(width_disputed_scalar)
        || symbol.chars().skip(1).any(|scalar| {
            bmux_cell_geometry::unicode_scalar_width(scalar).is_some_and(|width| width > 0)
        })
}

/// Whether terminals disagree on the width of a grapheme holding `scalar`.
const fn width_disputed_scalar(scalar: char) -> bool {
    matches!(
        scalar,
        // Arrows, Miscellaneous Technical, Geometric Shapes through Dingbats,
        // Supplemental Arrows through Miscellaneous Symbols and Arrows.
        '\u{2190}'..='\u{21FF}'
            | '\u{2300}'..='\u{23FF}'
            | '\u{25A0}'..='\u{27BF}'
            | '\u{2900}'..='\u{2BFF}'
            // Private use (Nerd Font icons).
            | '\u{E000}'..='\u{F8FF}'
            | '\u{F0000}'..='\u{10FFFF}'
            // Emoji, regional indicators (flags) and skin tone modifiers.
            | '\u{1F000}'..='\u{1FFFF}'
            // Zero width joiner, keycap, text/emoji presentation selectors, tags.
            | '\u{200D}'
            | '\u{20E3}'
            | '\u{FE0E}'
            | '\u{FE0F}'
            | '\u{E0020}'..='\u{E007F}'
    )
}

#[allow(clippy::too_many_arguments)]
fn emit_row_cells(
    writer: &mut impl Write,
    buffer: &Buffer,
    y: u16,
    start: u16,
    end: u16,
    active_style: &mut Style,
    depth: AnsiOutput<'_>,
    reanchor_absolute: bool,
) -> io::Result<()> {
    let area = buffer.area();
    if y < area.y || y >= area.bottom() || start >= end {
        return Ok(());
    }
    let row = usize::from(y - area.y) * usize::from(area.width);
    let end = end.min(area.right());
    let cells = &buffer.raw_cells()[row..row + usize::from(area.width)];
    let tables = buffer.tables();
    // The active style's word in this buffer: cells of one buffer share a style exactly when
    // their words are equal, and a style the buffer cannot name is no cell's.
    let mut active_bits = buffer.known_style_bits(active_style);
    let mut run = [0_u8; 128];
    let mut x = start.max(area.x);
    while x < end {
        let cell = cells[usize::from(x - area.x)];
        if cell.is_wide_continuation() {
            // A valid span never starts on a continuation. If malformed input reaches here, clear
            // the physical column rather than emitting an empty symbol without cursor progress.
            writer.write_all(b" ")?;
            x = x.saturating_add(1);
            continue;
        }
        let bits = cell.style_bits();
        if active_bits != Some(bits) {
            let style = tables.style_of_bits(bits);
            write_ansi_style_change(writer, *active_style, style, depth)?;
            *active_style = style;
            active_bits = Some(bits);
        }
        // Most cells: one ASCII byte, one column, in runs sharing a style. Write the run at once.
        // Cells installed verbatim are not sanitized, so defend even against callers bypassing
        // buffer setters. Never let cell text inject terminal protocol or shift the cursor.
        let len = crate::buffer::ascii_run(
            &cells[usize::from(x - area.x)..usize::from(end - area.x)],
            bits,
            &mut run,
        );
        if len > 0 {
            writer.write_all(&run[..len])?;
            x = x.saturating_add(u16::try_from(len).unwrap_or(u16::MAX));
            continue;
        }
        let symbol = tables.text(&cell);
        if symbol.is_empty() {
            writer.write_all(b" ")?;
            x = x.saturating_add(1);
            continue;
        }
        if symbol.chars().any(char::is_control) {
            let width = u16::from(cell.width()).max(1).min(end - x);
            for _ in 0..width {
                writer.write_all(b" ")?;
            }
            x = x.saturating_add(width);
            continue;
        }
        writer.write_all(symbol.as_bytes())?;
        let width = u16::from(cell.width()).max(
            u16::try_from(display_width(symbol))
                .unwrap_or(u16::MAX)
                .min(2),
        );
        x = x.saturating_add(width.max(1));
        if reanchor_absolute && x < end && needs_cursor_reanchor(symbol) {
            write_ansi_move_to(writer, Point::new(x, y))?;
        }
    }
    Ok(())
}

/// Convert ANSI-styled terminal output into BMUX styled text lines.
///
/// Unsupported control sequences are stripped. SGR styling is preserved for the common ANSI
/// color/modifier forms, including 8-color, bright-color, 256-color, and RGB colors.
#[must_use]
pub fn ansi_to_lines(input: &str) -> Vec<Line> {
    let mut parser = AnsiTextParser::default();
    parser.push_str(input);
    parser.finish()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AnsiTextParser {
    lines: Vec<Line>,
    current: Line,
    style: Style,
}

impl Default for AnsiTextParser {
    fn default() -> Self {
        Self {
            lines: Vec::new(),
            current: Line::new(),
            style: Style::new(),
        }
    }
}

impl AnsiTextParser {
    fn push_str(&mut self, input: &str) {
        let mut chars = input.chars().peekable();
        while let Some(ch) = chars.next() {
            match ch {
                '\x1b' => self.consume_escape(&mut chars),
                '\n' => self.push_newline(),
                '\r' => {}
                '\t' => self.push_text("    "),
                ch if ch.is_control() => {}
                ch => self.push_text(&ch.to_string()),
            }
        }
    }

    fn finish(mut self) -> Vec<Line> {
        self.lines.push(self.current);
        self.lines
    }

    fn push_newline(&mut self) {
        self.lines.push(std::mem::take(&mut self.current));
    }

    fn push_text(&mut self, text: &str) {
        if let Some(last) = self.current.spans.last_mut()
            && last.style == self.style
        {
            last.content.push_str(text);
            return;
        }
        self.current
            .push_span(Span::styled(text.to_owned(), self.style));
    }

    fn consume_escape(&mut self, chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
        match chars.next() {
            Some('[') => self.consume_csi(chars),
            Some(']') => consume_until_bel_or_st(chars),
            Some(_) | None => {}
        }
    }

    fn consume_csi(&mut self, chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
        // Retain only bounded, ordinary SGR parameters. Private prefixes and
        // intermediates (for example modifyOtherKeys) are not text styling.
        const MAX_SGR_BYTES: usize = 4096;
        let mut sequence = String::new();
        let mut valid = true;
        for ch in chars.by_ref() {
            if ('@'..='~').contains(&ch) {
                if ch == 'm' && valid {
                    apply_sgr(&mut self.style, &sequence);
                }
                return;
            }
            if valid
                && (ch.is_ascii_digit() || matches!(ch, ';' | ':'))
                && sequence.len() < MAX_SGR_BYTES
            {
                sequence.push(ch);
            } else {
                valid = false;
            }
        }
    }
}

fn consume_until_bel_or_st(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    let mut previous_was_escape = false;
    for ch in chars.by_ref() {
        if ch == '\x07' || previous_was_escape && ch == '\\' {
            return;
        }
        previous_was_escape = ch == '\x1b';
    }
}

fn apply_sgr(style: &mut Style, sequence: &str) {
    // Semicolons separate commands; colons group subparameters belonging to
    // one command. Never reinterpret malformed operands as independent SGRs.
    let mut params = sequence.split(';');
    while let Some(parameter) = params.next() {
        if parameter.contains(':') {
            apply_sgr_subparameters(style, parameter);
            continue;
        }
        let Some(code) = sgr_number(parameter, true) else {
            continue;
        };
        match code {
            0 => *style = Style::new(),
            1 => style.modifiers |= Modifier::BOLD,
            2 => style.modifiers |= Modifier::DIM,
            3 => style.modifiers |= Modifier::ITALIC,
            4 => style.modifiers = style.modifiers.with_underline(Some(UnderlineKind::Single)),
            5 => style.modifiers |= Modifier::SLOW_BLINK,
            7 => style.modifiers |= Modifier::REVERSED,
            8 => style.modifiers |= Modifier::HIDDEN,
            9 => style.modifiers |= Modifier::CROSSED_OUT,
            22 => style.modifiers = style.modifiers.difference(Modifier::BOLD | Modifier::DIM),
            23 => style.modifiers = style.modifiers.difference(Modifier::ITALIC),
            21 => style.modifiers = style.modifiers.with_underline(Some(UnderlineKind::Double)),
            24 => style.modifiers = style.modifiers.with_underline(None),
            59 => style.underline_color = None,
            25 => style.modifiers = style.modifiers.difference(Modifier::SLOW_BLINK),
            27 => style.modifiers = style.modifiers.difference(Modifier::REVERSED),
            28 => style.modifiers = style.modifiers.difference(Modifier::HIDDEN),
            29 => style.modifiers = style.modifiers.difference(Modifier::CROSSED_OUT),
            30..=37 => style.fg = Some(standard_color(code - 30, false)),
            39 => style.fg = None,
            40..=47 => style.bg = Some(standard_color(code - 40, false)),
            49 => style.bg = None,
            90..=97 => style.fg = Some(standard_color(code - 90, true)),
            100..=107 => style.bg = Some(standard_color(code - 100, true)),
            38 | 48 | 58 => {
                let color = parse_sgr_color(&mut params, false);
                apply_sgr_color(style, code, color);
            }
            _ => {}
        }
    }
}

fn sgr_number(parameter: &str, empty_is_zero: bool) -> Option<u16> {
    if parameter.is_empty() && empty_is_zero {
        Some(0)
    } else if parameter.bytes().all(|byte| byte.is_ascii_digit()) {
        parameter.parse().ok()
    } else {
        None
    }
}

fn apply_sgr_subparameters(style: &mut Style, parameter: &str) {
    let mut parts = parameter.split(':');
    match parts.next().and_then(|part| sgr_number(part, false)) {
        Some(4) => {
            let kind = parts.next().and_then(|part| sgr_number(part, false));
            if parts.next().is_none() {
                let kind = match kind {
                    Some(0) => None,
                    Some(1) => Some(UnderlineKind::Single),
                    Some(2) => Some(UnderlineKind::Double),
                    Some(3) => Some(UnderlineKind::Curly),
                    Some(4) => Some(UnderlineKind::Dotted),
                    Some(5) => Some(UnderlineKind::Dashed),
                    _ => return,
                };
                style.modifiers = style.modifiers.with_underline(kind);
            }
        }
        Some(code @ (38 | 48 | 58)) => {
            let color = parse_sgr_color(&mut parts, true);
            if parts.next().is_none() {
                apply_sgr_color(style, code, color);
            }
        }
        _ => {}
    }
}

fn parse_sgr_color(params: &mut std::str::Split<'_, char>, colon: bool) -> Option<Color> {
    match params.next().and_then(|part| sgr_number(part, false)) {
        Some(5) => params.next()?.parse::<u8>().ok().map(Color::Indexed),
        Some(2) => {
            // ISO colon RGB may include an omitted/default color-space slot.
            // Semicolon legacy RGB has exactly three operands, even if invalid.
            let valid_space = if colon && params.clone().count() == 4 {
                matches!(params.next(), Some("" | "0"))
            } else {
                true
            };
            let red = params.next().and_then(|part| part.parse::<u8>().ok());
            let green = params.next().and_then(|part| part.parse::<u8>().ok());
            let blue = params.next().and_then(|part| part.parse::<u8>().ok());
            if valid_space {
                Some(Color::Rgb(red?, green?, blue?))
            } else {
                None
            }
        }
        _ => {
            // Unknown color modes have unknown arity. Do not turn their
            // remaining operands into resets or unrelated style changes.
            for _ in params.by_ref() {}
            None
        }
    }
}

const fn apply_sgr_color(style: &mut Style, code: u16, color: Option<Color>) {
    if let Some(color) = color {
        match code {
            38 => set_style_color(style, ColorRole::Foreground, color),
            48 => set_style_color(style, ColorRole::Background, color),
            _ => style.underline_color = Some(color),
        }
    }
}

const fn set_style_color(style: &mut Style, role: ColorRole, color: Color) {
    match role {
        ColorRole::Foreground => style.fg = Some(color),
        ColorRole::Background => style.bg = Some(color),
    }
}

const fn standard_color(offset: u16, bright: bool) -> Color {
    match (offset, bright) {
        (0, false) => Color::Black,
        (1, false) => Color::Red,
        (2, false) => Color::Green,
        (3, false) => Color::Yellow,
        (4, false) => Color::Blue,
        (5, false) => Color::Magenta,
        (6, false) => Color::Cyan,
        (7, false) => Color::White,
        (0, true) => Color::BrightBlack,
        (1, true) => Color::BrightRed,
        (2, true) => Color::BrightGreen,
        (3, true) => Color::BrightYellow,
        (4, true) => Color::BrightBlue,
        (5, true) => Color::BrightMagenta,
        (6, true) => Color::BrightCyan,
        (7, true) => Color::BrightWhite,
        (_, _) => Color::Default,
    }
}

fn write_ansi_move_to(writer: &mut impl Write, point: Point) -> io::Result<()> {
    writer.write_all(b"\x1b[")?;
    write_decimal_u32(writer, u32::from(point.y) + 1)?;
    writer.write_all(b";")?;
    write_decimal_u32(writer, u32::from(point.x) + 1)?;
    writer.write_all(b"H")
}

/// Write `value` in decimal without the formatting machinery.
fn write_decimal_u32(writer: &mut impl Write, mut value: u32) -> io::Result<()> {
    let mut digits = [0_u8; 10];
    let mut start = digits.len();
    loop {
        start -= 1;
        digits[start] = b'0' + u8::try_from(value % 10).unwrap_or(0);
        value /= 10;
        if value == 0 {
            break;
        }
    }
    writer.write_all(&digits[start..])
}

/// Change the terminal's style from `from` to `to`, writing whichever is shorter: the
/// attributes that differ, or a reset with all of `to`. A change from the default style always
/// resets, so attributes something else left on the terminal never reach a cell.
fn write_ansi_style_change(
    writer: &mut impl Write,
    from: Style,
    to: Style,
    depth: AnsiOutput<'_>,
) -> io::Result<()> {
    let (mut from, to) = (depth.reduce(from), depth.reduce(to));
    // A hyperlink is not rendition: it opens and closes on its own.
    if from.link != to.link {
        match to.link.and_then(|key| depth.link(key)) {
            Some(link) => link.write_open(writer)?,
            None => writer.write_all(crate::link::Hyperlink::CLOSE)?,
        }
        from.link = to.link;
    }
    // Styles that differ only in what this output drops (an unknown link) look the same; a
    // change from the default still resets, as below.
    if from == to && from != Style::new() {
        return Ok(());
    }
    // Most changes between runs are of colors alone, to colors shown. The difference's codes are
    // then the reset's less its `0`: always the shorter, so written directly.
    let shown = |color: Option<Color>| color.filter(|color| *color != Color::Default);
    let set =
        |from: Option<Color>, to: Option<Color>| (shown(from) != shown(to)).then(|| shown(to));
    if from != Style::new()
        && from.modifiers == to.modifiers
        && from.underline_color == to.underline_color
        && set(from.fg, to.fg).is_none_or(|color| color.is_some())
        && set(from.bg, to.bg).is_none_or(|color| color.is_some())
    {
        let (fg, bg) = (set(from.fg, to.fg).flatten(), set(from.bg, to.bg).flatten());
        if fg.is_none() && bg.is_none() {
            return Ok(());
        }
        writer.write_all(b"\x1b[")?;
        if let Some(fg) = fg {
            write_color_code(writer, fg, ColorRole::Foreground, false)?;
        }
        if let Some(bg) = bg {
            write_color_code(writer, bg, ColorRole::Background, fg.is_some())?;
        }
        return writer.write_all(b"m");
    }
    write_shorter_style_change(writer, from, to)
}

/// Of the reset to quantized `to` and the difference from quantized `from`, write the shorter.
fn write_shorter_style_change(writer: &mut impl Write, from: Style, to: Style) -> io::Result<()> {
    let mut reset = io::Cursor::new([0_u8; 96]);
    write_quantized_style(&mut reset, to)?;
    let reset_len = usize::try_from(reset.position()).unwrap_or(usize::MAX);
    if from == Style::new() {
        return writer.write_all(&reset.get_ref()[..reset_len]);
    }
    let mut change = io::Cursor::new([0_u8; 96]);
    write_style_difference(&mut change, from, to)?;
    let change_len = usize::try_from(change.position()).unwrap_or(usize::MAX);
    if change_len < reset_len {
        writer.write_all(&change.get_ref()[..change_len])
    } else {
        writer.write_all(&reset.get_ref()[..reset_len])
    }
}

/// The SGR sequence that changes quantized `from` to quantized `to` without a reset, or nothing
/// when they look the same.
fn write_style_difference(writer: &mut impl Write, from: Style, to: Style) -> io::Result<()> {
    let shown = |color: Option<Color>| color.filter(|color| *color != Color::Default);
    let mut codes = io::Cursor::new([0_u8; 96]);
    // Most changes between cells are of color alone.
    if from.modifiers != to.modifiers {
        write_modifier_difference(&mut codes, from.modifiers, to.modifiers)?;
    }
    if shown(from.fg) != shown(to.fg) {
        match shown(to.fg) {
            Some(fg) => write_ansi_color(&mut codes, fg, ColorRole::Foreground)?,
            None => codes.write_all(b";39")?,
        }
    }
    if shown(from.bg) != shown(to.bg) {
        match shown(to.bg) {
            Some(bg) => write_ansi_color(&mut codes, bg, ColorRole::Background)?,
            None => codes.write_all(b";49")?,
        }
    }
    if shown(from.underline_color) != shown(to.underline_color) {
        match shown(to.underline_color) {
            Some(color) => write_underline_color(&mut codes, color)?,
            None => codes.write_all(b";59")?,
        }
    }
    let len = usize::try_from(codes.position()).unwrap_or(0);
    if len == 0 {
        return Ok(());
    }
    // Drop the leading separator.
    writer.write_all(b"\x1b[")?;
    writer.write_all(&codes.get_ref()[1..len])?;
    writer.write_all(b"m")
}

/// Write the codes taking modifiers `from` to `to`.
fn write_modifier_difference(
    codes: &mut io::Cursor<[u8; 96]>,
    from: Modifier,
    to: Modifier,
) -> io::Result<()> {
    let removed = from.difference(to);
    let mut added = to.difference(from);
    // A changed underline style is written whole (`4:x` replaces any underline).
    if to.contains(Modifier::UNDERLINE)
        && from.intersection(Modifier::UNDERLINE_STYLES)
            != to.intersection(Modifier::UNDERLINE_STYLES)
    {
        added = added.union(Modifier::UNDERLINE);
    }
    // One code turns off both bold and dim; whichever stays is turned back on.
    if removed.contains(Modifier::BOLD) || removed.contains(Modifier::DIM) {
        codes.write_all(b";22")?;
        added = added.union(
            to.difference(Modifier::ITALIC)
                .difference(Modifier::UNDERLINE)
                .difference(Modifier::UNDERLINE_STYLES)
                .difference(Modifier::SLOW_BLINK)
                .difference(Modifier::REVERSED)
                .difference(Modifier::HIDDEN)
                .difference(Modifier::CROSSED_OUT),
        );
    }
    for (modifier, off) in [
        (Modifier::ITALIC, &b";23"[..]),
        (Modifier::UNDERLINE, b";24"),
        (Modifier::SLOW_BLINK, b";25"),
        (Modifier::REVERSED, b";27"),
        (Modifier::HIDDEN, b";28"),
        (Modifier::CROSSED_OUT, b";29"),
    ] {
        if removed.contains(modifier) {
            codes.write_all(off)?;
        }
    }
    write_ansi_modifier(codes, added)
}

/// Have what follows start in the frame's default style: after a reset, the terminal's own colors
/// are active, which is not what [`Style::new`] looks like when others stand in for them.
pub(crate) fn begin_styles(writer: &mut impl Write, depth: AnsiOutput<'_>) -> io::Result<()> {
    if depth.defaults.is_none() {
        return Ok(());
    }
    write_quantized_style(writer, depth.reduce(Style::new()))
}

/// Leave the terminal in its own default style.
pub(crate) fn end_styles(writer: &mut impl Write, depth: AnsiOutput<'_>) -> io::Result<()> {
    let own = AnsiOutput {
        defaults: None,
        ..depth
    };
    write_ansi_style(writer, Style::new(), own)
}

pub(crate) fn write_ansi_style(
    writer: &mut impl Write,
    style: Style,
    depth: AnsiOutput<'_>,
) -> io::Result<()> {
    let style = depth.reduce(style);
    // The link a writer left open is unknown here: close it, and open this style's.
    if depth.features.hyperlinks {
        match style.link.and_then(|key| depth.link(key)) {
            Some(link) => link.write_open(writer)?,
            None => writer.write_all(crate::link::Hyperlink::CLOSE)?,
        }
    }
    write_quantized_style(writer, style)
}

fn write_quantized_style(writer: &mut impl Write, style: Style) -> io::Result<()> {
    writer.write_all(b"\x1b[0")?;
    write_ansi_modifier(writer, style.modifiers)?;
    if let Some(fg) = style.fg {
        write_ansi_color(writer, fg, ColorRole::Foreground)?;
    }
    if let Some(bg) = style.bg {
        write_ansi_color(writer, bg, ColorRole::Background)?;
    }
    if let Some(color) = style.underline_color {
        write_underline_color(writer, color)?;
    }
    writer.write_all(b"m")
}

/// The `SGR 58` code for underline color `color`, after a `;`, in the colon form terminals
/// with styled underlines read (`58:5:n`, `58:2::r:g:b`); named colors as their palette index.
fn write_underline_color(writer: &mut impl Write, color: Color) -> io::Result<()> {
    match color {
        Color::Default => Ok(()),
        Color::Rgb(red, green, blue) => {
            writer.write_all(b";58:2::")?;
            write_decimal(writer, red)?;
            writer.write_all(b":")?;
            write_decimal(writer, green)?;
            writer.write_all(b":")?;
            write_decimal(writer, blue)
        }
        Color::Indexed(index) => {
            writer.write_all(b";58:5:")?;
            write_decimal(writer, index)
        }
        named => {
            let index = Color::ANSI_16
                .iter()
                .position(|ansi| *ansi == named)
                .and_then(|index| u8::try_from(index).ok())
                .unwrap_or(0);
            writer.write_all(b";58:5:")?;
            write_decimal(writer, index)
        }
    }
}

fn write_ansi_modifier(writer: &mut impl Write, modifiers: Modifier) -> io::Result<()> {
    if modifiers.contains(Modifier::BOLD) {
        writer.write_all(b";1")?;
    }
    if modifiers.contains(Modifier::DIM) {
        writer.write_all(b";2")?;
    }
    if modifiers.contains(Modifier::ITALIC) {
        writer.write_all(b";3")?;
    }
    match modifiers.underline_kind() {
        None => {}
        Some(UnderlineKind::Single) => writer.write_all(b";4")?,
        Some(kind) => {
            writer.write_all(b";4:")?;
            write_decimal(writer, kind.sgr())?;
        }
    }
    if modifiers.contains(Modifier::SLOW_BLINK) {
        writer.write_all(b";5")?;
    }
    if modifiers.contains(Modifier::REVERSED) {
        writer.write_all(b";7")?;
    }
    if modifiers.contains(Modifier::HIDDEN) {
        writer.write_all(b";8")?;
    }
    if modifiers.contains(Modifier::CROSSED_OUT) {
        writer.write_all(b";9")?;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ColorRole {
    Foreground,
    Background,
}

fn write_ansi_color(writer: &mut impl Write, color: Color, role: ColorRole) -> io::Result<()> {
    write_color_code(writer, color, role, true)
}

/// The SGR code for `color` in `role`, after a `;` when `separated`.
fn write_color_code(
    writer: &mut impl Write,
    color: Color,
    role: ColorRole,
    separated: bool,
) -> io::Result<()> {
    let separator: &[u8] = if separated { b";" } else { b"" };
    let named = |offset: u8| (color_base(role) + offset, false);
    let bright = |offset: u8| (bright_color_base(role) + offset, false);
    let (code, _) = match color {
        Color::Default => return Ok(()),
        Color::Black => named(0),
        Color::Red => named(1),
        Color::Green => named(2),
        Color::Yellow => named(3),
        Color::Blue => named(4),
        Color::Magenta => named(5),
        Color::Cyan => named(6),
        Color::White => named(7),
        Color::BrightBlack => bright(0),
        Color::BrightRed => bright(1),
        Color::BrightGreen => bright(2),
        Color::BrightYellow => bright(3),
        Color::BrightBlue => bright(4),
        Color::BrightMagenta => bright(5),
        Color::BrightCyan => bright(6),
        Color::BrightWhite => bright(7),
        Color::Indexed(index) => {
            writer.write_all(separator)?;
            writer.write_all(match role {
                ColorRole::Foreground => b"38;5;",
                ColorRole::Background => b"48;5;",
            })?;
            return write_decimal(writer, index);
        }
        Color::Rgb(red, green, blue) => {
            writer.write_all(separator)?;
            writer.write_all(match role {
                ColorRole::Foreground => b"38;2;",
                ColorRole::Background => b"48;2;",
            })?;
            write_decimal(writer, red)?;
            writer.write_all(b";")?;
            write_decimal(writer, green)?;
            writer.write_all(b";")?;
            return write_decimal(writer, blue);
        }
    };
    writer.write_all(separator)?;
    write_decimal(writer, code)
}

/// Write `value` in decimal without the formatting machinery (styles are written per cell run).
fn write_decimal(writer: &mut impl Write, value: u8) -> io::Result<()> {
    let digits = [
        b'0' + value / 100,
        b'0' + value / 10 % 10,
        b'0' + value % 10,
    ];
    let start = if value >= 100 {
        0
    } else if value >= 10 {
        1
    } else {
        2
    };
    writer.write_all(&digits[start..])
}

const fn color_base(role: ColorRole) -> u8 {
    match role {
        ColorRole::Foreground => 30,
        ColorRole::Background => 40,
    }
}

const fn bright_color_base(role: ColorRole) -> u8 {
    match role {
        ColorRole::Foreground => 90,
        ColorRole::Background => 100,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AnsiOutput, TerminalColorDepth, ansi_to_lines, write_ansi_frame, write_ansi_frame_diff,
        write_ansi_frame_with_color_depth,
    };
    use crate::buffer::Buffer;
    use crate::frame::Cursor;
    use crate::geometry::{Point, Rect};
    use crate::style::{Color, Modifier, Style, UnderlineKind};
    use crate::text::Line;

    /// A style change writes exactly what choosing the shorter of a reset and a difference
    /// writes, for every pair of a spread of styles at every color depth.
    #[test]
    fn style_changes_write_the_shorter_form() {
        use super::{TerminalColorDepth, write_ansi_style_change, write_shorter_style_change};
        let colors = [
            None,
            Some(Color::Default),
            Some(Color::Red),
            Some(Color::BrightCyan),
            Some(Color::Indexed(7)),
            Some(Color::Indexed(200)),
            Some(Color::Rgb(1, 2, 3)),
            Some(Color::Rgb(250, 128, 0)),
        ];
        let modifiers = [
            Modifier::EMPTY,
            Modifier::BOLD,
            Modifier::BOLD.union(Modifier::ITALIC),
        ];
        let mut styles = Vec::new();
        for fg in colors {
            for bg in colors {
                for modifiers in modifiers {
                    styles.push(Style {
                        fg,
                        bg,
                        modifiers,
                        underline_color: None,
                        link: None,
                    });
                }
            }
        }
        for depth in [
            TerminalColorDepth::TrueColor,
            TerminalColorDepth::Ansi256,
            TerminalColorDepth::Ansi16,
            TerminalColorDepth::Monochrome,
        ] {
            for &from in &styles {
                for &to in &styles {
                    let mut written = Vec::new();
                    write_ansi_style_change(&mut written, from, to, depth.into()).unwrap();
                    let mut shorter = Vec::new();
                    write_shorter_style_change(
                        &mut shorter,
                        from.quantized(depth),
                        to.quantized(depth),
                    )
                    .unwrap();
                    assert_eq!(written, shorter, "{from:?} -> {to:?} at {depth:?}");
                }
            }
        }
    }

    #[test]
    fn color_depth_reduces_emitted_colors_without_changing_defaults() {
        use crate::capabilities::TerminalColorDepth;

        let mut buffer = Buffer::empty(Rect::new(0, 0, 1, 1));
        buffer.set_cell(
            Point::new(0, 0),
            "x",
            Style::new()
                .fg(Color::Rgb(0xff, 0, 0))
                .bg(Color::Rgb(0, 0, 0xff)),
        );
        let encode = |depth| {
            let mut bytes = Vec::new();
            super::write_ansi_frame_with_color_depth(&mut bytes, &buffer, None, depth).unwrap();
            String::from_utf8(bytes).unwrap()
        };
        let mut unchanged = Vec::new();
        write_ansi_frame(&mut unchanged, &buffer, None).unwrap();
        assert_eq!(
            String::from_utf8(unchanged).unwrap(),
            encode(TerminalColorDepth::TrueColor)
        );
        assert!(encode(TerminalColorDepth::TrueColor).contains("38;2;255;0;0"));
        let indexed = encode(TerminalColorDepth::Ansi256);
        assert!(
            indexed.contains(";38;5;196") && indexed.contains(";48;5;21"),
            "{indexed}"
        );
        let named = encode(TerminalColorDepth::Ansi16);
        assert!(named.contains(";91") && !named.contains("38;"), "{named}");
        let mono = encode(TerminalColorDepth::Monochrome);
        assert!(
            !mono.contains(";38") && !mono.contains(";48") && !mono.contains(";9"),
            "{mono}"
        );
    }

    #[test]
    fn distant_changes_bound_gap_bytes() {
        for width in [80, 800, 8_000] {
            let previous = Buffer::empty(Rect::new(0, 0, width, 1));
            let mut current = previous.clone();
            current.set_cell(Point::new(0, 0), "A", Style::new());
            current.set_cell(Point::new(width - 1, 0), "Z", Style::new());
            let mut reference = b"\x1b[?25l".to_vec();
            reference.extend(reference_row_diff(&previous, &current));
            let mut output = Vec::new();
            let stats = write_ansi_frame_diff(&mut output, &previous, &current, None).unwrap();
            eprintln!(
                "sparse width={width}: reference_bytes={} new_bytes={}",
                reference.len(),
                output.len()
            );
            assert!(reference.len() > 40, "reference must fail the same budget");
            assert_eq!(replay_frame(previous.clone(), &reference), current);
            assert_eq!(replay_frame(previous, &output), current);
            assert!(output.len() <= 40, "width {width}: {} bytes", output.len());
            assert_eq!(stats.changed_cells, 2);
            assert!(!output.windows(16).any(|bytes| bytes == b"                "));
        }
    }

    // Replay just the frame encoder's wire vocabulary, independently of its span selection.
    fn replay_frame(mut buffer: Buffer, wire: &[u8]) -> Buffer {
        let wire = std::str::from_utf8(wire).unwrap();
        let mut remaining = wire;
        let mut point = Point::new(0, 0);
        let mut style = Style::new();
        while !remaining.is_empty() {
            if let Some(csi) = remaining.strip_prefix("\x1b[") {
                let end = csi.find(|ch: char| ch.is_ascii_alphabetic()).unwrap();
                let parameters = &csi[..end];
                match csi.as_bytes()[end] {
                    b'H' => {
                        let (row, col) = parameters.split_once(';').unwrap();
                        point = Point::new(
                            col.parse::<u16>().unwrap() - 1,
                            row.parse::<u16>().unwrap() - 1,
                        );
                    }
                    b'm' => super::apply_sgr(&mut style, parameters),
                    b'h' | b'l' => {}
                    command => panic!("unexpected CSI {command}"),
                }
                remaining = &csi[end + 1..];
            } else {
                let end = remaining.find('\x1b').unwrap_or(remaining.len());
                for grapheme in bmux_unicode_segmentation::graphemes(&remaining[..end]) {
                    buffer.set_cell(point, grapheme, style);
                    point.x += u16::try_from(super::display_width(grapheme)).unwrap();
                }
                remaining = &remaining[end..];
            }
        }
        buffer
    }

    fn reference_row_diff(previous: &Buffer, current: &Buffer) -> Vec<u8> {
        let mut wire = Vec::new();
        let mut style = Style::new();
        for y in current.area().y..current.area().bottom() {
            if let Some((start, end)) = super::changed_row_suffix(
                previous,
                current,
                y,
                current.area().x..current.area().right(),
            ) {
                super::emit_row_span(
                    &mut wire,
                    current,
                    y,
                    start,
                    end,
                    &mut style,
                    super::TerminalColorDepth::TrueColor.into(),
                )
                .unwrap();
            }
        }
        super::write_ansi_style(
            &mut wire,
            Style::new(),
            super::TerminalColorDepth::TrueColor.into(),
        )
        .unwrap();
        wire
    }

    #[test]
    fn sparse_long_ascii_keeps_links_and_complex_boundaries() {
        use crate::capabilities::TerminalOutputFeatures;
        use crate::link::LinkTable;
        let mut links = LinkTable::new();
        let linked = Style::new().link(links.insert("https://a", None).unwrap());
        let area = Rect::new(0, 0, 40, 1);
        for (symbol, style, width) in [
            ("X", linked, 1),
            ("界", Style::new(), 2),
            ("e\u{301}", Style::new(), 1),
        ] {
            let mut previous = Buffer::empty(area);
            previous.fill(area, ".", style);
            let mut current = previous.clone();
            for x in [0, 38] {
                current.set_cell(Point::new(x, 0), symbol, style);
            }
            let mut wire = Vec::new();
            let stats = super::write_ansi_frame_diff_within(
                &mut wire,
                &previous,
                &current,
                None,
                AnsiOutput {
                    color_depth: TerminalColorDepth::TrueColor,
                    features: if style == linked {
                        TerminalOutputFeatures::ALL
                    } else {
                        TerminalOutputFeatures::default()
                    },
                    links: Some(&links),
                    defaults: None,
                },
                None,
            )
            .unwrap();
            assert_eq!(stats.changed_cells, 2 * width);
            if style == linked {
                let text = String::from_utf8(wire).unwrap();
                assert_eq!(text.matches("https://a").count(), 1);
                assert!(text.contains("X\x1b[1;39HX"));
            } else {
                assert_eq!(replay_frame(previous, &wire), current);
            }
        }
    }

    #[test]
    fn sparse_scoped_origin_costs_reduced_colors() {
        let area = Rect::new(30, 12, 15, 2);
        let mut previous = Buffer::empty(area);
        let ink = Style::new().fg(Color::Rgb(254, 0, 0));
        previous.fill(area, ".", ink);
        previous.set_cell(
            Point::new(34, 13),
            " ",
            Style::new().fg(Color::Rgb(255, 0, 0)),
        );
        let mut current = previous.clone();
        for x in [30, 33, 35, 44] {
            current.set_cell(Point::new(x, 13), "X", ink);
        }
        for (depth, count) in [
            (TerminalColorDepth::TrueColor, 2),
            (TerminalColorDepth::Ansi16, 3),
            (TerminalColorDepth::Ansi256, 3),
        ] {
            let mut wire = Vec::new();
            let stats = super::write_ansi_frame_diff_within(
                &mut wire,
                &previous,
                &current,
                None,
                depth.into(),
                Some(&[Rect::new(33, 13, 3, 1)]),
            )
            .unwrap();
            assert_eq!(stats.changed_cells, count);
            let mut expected = previous.clone();
            for x in [33, 35] {
                expected.set_cell(Point::new(x, 13), "X", AnsiOutput::from(depth).reduce(ink));
            }
            if count == 3 {
                expected.set_cell(Point::new(34, 13), " ", AnsiOutput::from(depth).reduce(ink));
            }
            assert_eq!(replay_frame(previous.clone(), &wire), expected);
        }
    }

    #[test]
    fn sparse_color_gaps_preserve_reverse_spaces_and_clipped_edges() {
        let ink = Style::new()
            .fg(Color::Rgb(120, 140, 160))
            .bg(Color::Rgb(201, 202, 203));
        for n in [1, 4, 32] {
            let mut previous = Buffer::empty(Rect::new(0, 0, n + 4, 1));
            for x in 2..2 + n {
                let style = Style::new()
                    .fg(Color::Rgb(44, 55, 66))
                    .bg(Color::Rgb(77, 88, 99));
                let (symbol, style) = if x % 2 == 0 {
                    (" ", style.add_modifier(Modifier::REVERSED))
                } else {
                    ("▀", style)
                };
                previous.set_cell(Point::new(x, 0), symbol, style);
            }
            let mut current = previous.clone();
            for x in [1, n + 2] {
                current.set_cell(Point::new(x, 0), "▀", ink);
            }
            let reference = reference_row_diff(&previous, &current);
            let mut wire = Vec::new();
            let stats = write_ansi_frame_diff(&mut wire, &previous, &current, None).unwrap();
            assert_eq!(stats.changed_cells, 2);
            assert_eq!(replay_frame(previous.clone(), &wire), current);
            assert_eq!(replay_frame(previous, &reference), current);
            let full = reference.len() + b"\x1b[?25l".len();
            eprintln!("gap {n}: {full} -> {} bytes", wire.len());
            assert!(wire.len() < full);
        }
    }

    #[test]
    fn sparse_diff_matches_reference_wire_semantics_without_byte_growth() {
        let red = Style::new().fg(Color::Red);
        for gap in [0, 1, 8, 15, 16, 17, 40, 80] {
            for symbol in ["x", "界", "👩‍💻", "e\u{301}"] {
                for gap_style in [Style::new(), red] {
                    let mut previous = Buffer::empty(Rect::new(0, 0, 100, 2));
                    previous.fill(Rect::new(0, 0, 100, 2), ".", gap_style);
                    previous.set_cell(Point::new(0, 0), "界", red);
                    let mut current = previous.clone();
                    current.set_cell(Point::new(0, 0), symbol, Style::new());
                    current.set_cell(Point::new(3 + gap, 0), symbol, Style::new());
                    current.set_cell(Point::new(1, 1), "👩‍💻", red);
                    current.set_cell(Point::new(90, 1), "e\u{301}", red);
                    let reference = reference_row_diff(&previous, &current);
                    let mut wire = Vec::new();
                    write_ansi_frame_diff(&mut wire, &previous, &current, None).unwrap();
                    // The reference omits the common cursor-hide prefix.
                    assert!(wire.len() <= reference.len() + b"\x1b[?25l".len());
                    assert_eq!(replay_frame(previous.clone(), &reference), current);
                    assert_eq!(replay_frame(previous, &wire), current);
                }
            }
        }
    }

    #[test]
    fn raw_cell_controls_cannot_escape_full_or_diff_output() {
        for payload in ["\x1b[2J", "\x1b]0;injected\x07", "\r\n", "\t", "\u{9b}2J"] {
            let previous = Buffer::empty(Rect::new(0, 0, 8, 1));
            let mut current = previous.clone();
            current.set_cell_verbatim(Point::new(0, 0), payload, Style::new(), 1, false);
            current.set_cell(Point::new(1, 0), "X", Style::new());
            let mut output = Vec::new();
            let mut style = Style::new();
            super::emit_row_cells(
                &mut output,
                &current,
                0,
                0,
                8,
                &mut style,
                super::TerminalColorDepth::TrueColor.into(),
                true,
            )
            .unwrap();
            assert_eq!(output, b" X      ");
            let mut expected = current.clone();
            expected.set_cell(Point::new(0, 0), " ", Style::new());
            let mut actual = Vec::new();
            let mut safe = Vec::new();
            write_ansi_frame(&mut actual, &current, None).unwrap();
            write_ansi_frame(&mut safe, &expected, None).unwrap();
            assert_eq!(actual, safe);
            // A changed first cell may widen the diff span, but never emits its payload.
            actual.clear();
            write_ansi_frame_diff(&mut actual, &previous, &current, None).unwrap();
            assert!(
                !actual
                    .windows(payload.len())
                    .any(|bytes| bytes == payload.as_bytes())
            );
        }
    }

    #[test]
    fn ansi_to_lines_preserves_sgr_styles() {
        let lines = ansi_to_lines("normal \x1b[31;1mred\x1b[0m\n\x1b[38;5;42midx\x1b[0m");

        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].plain_text(), "normal red");
        assert_eq!(lines[1].plain_text(), "idx");
        assert_eq!(lines[0].spans[1].style.fg, Some(Color::Red));
        assert!(lines[0].spans[1].style.modifiers.contains(Modifier::BOLD));
        assert_eq!(lines[1].spans[0].style.fg, Some(Color::Indexed(42)));
    }

    #[test]
    fn ansi_sgr_underline_subparameters_preserve_other_styles() {
        let kinds = [
            UnderlineKind::Single,
            UnderlineKind::Double,
            UnderlineKind::Curly,
            UnderlineKind::Dotted,
            UnderlineKind::Dashed,
        ];
        for (kind, expected) in (1..=5).zip(kinds) {
            let lines = ansi_to_lines(&format!("\x1b[1;31;44m\x1b[4:{kind}mX"));
            let style = lines[0].spans[0].style;
            assert_eq!(style.modifiers.underline_kind(), Some(expected));
            assert_eq!(
                style,
                Style::new()
                    .fg(Color::Red)
                    .bg(Color::Blue)
                    .add_modifier(Modifier::BOLD.with_underline(Some(expected)))
            );
        }
        let lines = ansi_to_lines("\x1b[4:3m\x1b[21mX");
        assert_eq!(
            lines[0].spans[0].style.modifiers.underline_kind(),
            Some(UnderlineKind::Double)
        );
        let lines = ansi_to_lines("\x1b[4:3m\x1b[4mX");
        assert_eq!(
            lines[0].spans[0].style.modifiers,
            Modifier::UNDERLINE,
            "a plain underline replaces a styled one"
        );
        for off in ["4:0", "24"] {
            let lines = ansi_to_lines(&format!("\x1b[1;3;4;31;44m\x1b[{off}mX"));
            assert_eq!(
                lines[0].spans[0].style,
                Style::new()
                    .fg(Color::Red)
                    .bg(Color::Blue)
                    .add_modifier(Modifier::BOLD | Modifier::ITALIC)
            );
        }
    }

    #[test]
    fn ansi_sgr_extended_colors_accept_supported_encodings() {
        for role in [38, 48] {
            for operands in ["2::12:34:56", "2:12:34:56", "2:0:12:34:56", "2;12;34;56"] {
                let separator = if operands.contains(':') { ':' } else { ';' };
                let lines = ansi_to_lines(&format!("\x1b[{role}{separator}{operands};1mX"));
                let style = lines[0].spans[0].style;
                assert_eq!(
                    if role == 38 { style.fg } else { style.bg },
                    Some(Color::Rgb(12, 34, 56))
                );
                assert_eq!(style.modifiers, Modifier::BOLD);
            }
            for operands in ["5:42", "5;42"] {
                let separator = if operands.contains(':') { ':' } else { ';' };
                let lines = ansi_to_lines(&format!("\x1b[{role}{separator}{operands}mX"));
                let style = lines[0].spans[0].style;
                assert_eq!(
                    if role == 38 { style.fg } else { style.bg },
                    Some(Color::Indexed(42))
                );
            }
        }
    }

    #[test]
    fn ansi_sgr_underline_color_consumes_operands() {
        for (color, expected) in [
            ("58;2;0;3;4", Color::Rgb(0, 3, 4)),
            ("58:2::0:3:4", Color::Rgb(0, 3, 4)),
            ("58:2:0:3:4", Color::Rgb(0, 3, 4)),
            ("58;5;0", Color::Indexed(0)),
            ("58:5:3", Color::Indexed(3)),
        ] {
            let lines = ansi_to_lines(&format!("\x1b[1;31;44m\x1b[{color};4mX"));
            assert_eq!(
                lines[0].spans[0].style,
                Style::new()
                    .fg(Color::Red)
                    .bg(Color::Blue)
                    .underline_color(expected)
                    .add_modifier(Modifier::BOLD | Modifier::UNDERLINE),
                "{color}"
            );
        }
        let lines = ansi_to_lines("\x1b[4;58:5:3m\x1b[59mX");
        assert_eq!(lines[0].spans[0].style.underline_color, None);
    }

    /// A styled, colored underline reaches a host that shows them as `4:x` and `58`, and one
    /// that does not as a plain `4`; both read back as what they show.
    #[test]
    fn styled_underlines_are_written_only_for_hosts_that_show_them() {
        use crate::capabilities::TerminalOutputFeatures;
        let mut buffer = Buffer::empty(Rect::new(0, 0, 4, 1));
        let curly = Style::new()
            .add_modifier(Modifier::EMPTY.with_underline(Some(UnderlineKind::Curly)))
            .underline_color(Color::Rgb(255, 0, 0));
        let double = Style::new()
            .add_modifier(Modifier::EMPTY.with_underline(Some(UnderlineKind::Double)))
            .underline_color(Color::Indexed(4));
        buffer.set_cell(Point::new(0, 0), "A", curly);
        buffer.set_cell(Point::new(1, 0), "B", double);
        buffer.set_cell(
            Point::new(2, 0),
            "C",
            Style::new().add_modifier(Modifier::UNDERLINE),
        );
        let encode = |features| {
            let mut out = Vec::new();
            write_ansi_frame_with_color_depth(
                &mut out,
                &buffer,
                None,
                AnsiOutput {
                    color_depth: TerminalColorDepth::TrueColor,
                    features,
                    links: None,
                    defaults: None,
                },
            )
            .unwrap();
            String::from_utf8(out).unwrap()
        };
        let capable = encode(TerminalOutputFeatures::ALL);
        assert!(
            capable.contains("\x1b[0;4:3;58:2::255:0:0mA"),
            "{capable:?}"
        );
        assert!(capable.contains("\x1b[4:2;58:5:4mB"), "{capable:?}");
        assert!(capable.contains("\x1b[0;4mC"), "{capable:?}");
        let lines = ansi_to_lines(&capable);
        let styles: Vec<_> = lines[0].spans.iter().map(|span| span.style).collect();
        assert_eq!(
            &styles[..3],
            &[
                curly,
                double,
                Style::new().add_modifier(Modifier::UNDERLINE)
            ]
        );

        let plain = encode(TerminalOutputFeatures::default());
        assert!(!plain.contains("4:") && !plain.contains("58"), "{plain:?}");
        assert!(plain.contains("\x1b[0;4mABC"), "{plain:?}");
        // Color depth reduces underline colors as it does the others.
        let mut out = Vec::new();
        write_ansi_frame_with_color_depth(
            &mut out,
            &buffer,
            None,
            AnsiOutput {
                color_depth: TerminalColorDepth::Ansi256,
                features: TerminalOutputFeatures::ALL,
                links: None,
                defaults: None,
            },
        )
        .unwrap();
        assert!(String::from_utf8(out).unwrap().contains("58:5:196"));
    }

    /// Linked cells reach a host that shows hyperlinks as OSC 8 around them, closed before the
    /// frame ends, and one that does not as plain cells; a key the table lacks links nothing.
    #[test]
    fn hyperlinks_are_written_only_for_hosts_that_show_them() {
        use crate::capabilities::TerminalOutputFeatures;
        use crate::link::{LinkKey, LinkTable};
        let mut links = LinkTable::new();
        let a = links.insert("https://a", Some("x")).unwrap();
        let mut buffer = Buffer::empty(Rect::new(0, 0, 5, 1));
        buffer.set_cell(Point::new(0, 0), "A", Style::new().link(a));
        buffer.set_cell(
            Point::new(1, 0),
            "B",
            Style::new().link(a).add_modifier(Modifier::BOLD),
        );
        buffer.set_cell(Point::new(2, 0), "C", Style::new());
        buffer.set_cell(
            Point::new(3, 0),
            "D",
            Style::new().link(LinkKey::of("https://b", None)),
        );
        let encode = |features, links| {
            let mut out = Vec::new();
            write_ansi_frame_with_color_depth(
                &mut out,
                &buffer,
                None,
                AnsiOutput {
                    color_depth: TerminalColorDepth::TrueColor,
                    features,
                    links,
                    defaults: None,
                },
            )
            .unwrap();
            String::from_utf8(out).unwrap()
        };
        let capable = encode(TerminalOutputFeatures::ALL, Some(&links));
        assert!(
            capable.contains("\x1b]8;id=x;https://a\x1b\\A\x1b[1mB\x1b]8;;\x1b\\\x1b[0mC\x1b[0mD"),
            "{capable:?}"
        );
        assert_eq!(capable.matches("\x1b]8;").count(), 3, "{capable:?}");
        assert!(capable.ends_with("\x1b]8;;\x1b\\\x1b[0m"), "{capable:?}");
        let plain = encode(TerminalOutputFeatures::default(), Some(&links));
        assert!(!plain.contains("\x1b]8"), "{plain:?}");
        let unlisted = encode(TerminalOutputFeatures::ALL, None);
        assert!(!unlisted.contains("https://"), "{unlisted:?}");
    }

    #[test]
    fn host_features_are_detected_conservatively() {
        use crate::capabilities::TerminalOutputFeatures;
        let detect = |vars: &[(&str, &str)]| {
            TerminalOutputFeatures::detect_with(|name| {
                vars.iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).to_owned())
            })
            .styled_underlines
        };
        assert!(detect(&[("TERM", "xterm-kitty")]));
        assert!(detect(&[("TERM_PROGRAM", "WezTerm")]));
        assert!(detect(&[
            ("TERM", "xterm-256color"),
            ("VTE_VERSION", "7600")
        ]));
        assert!(!detect(&[("TERM", "xterm-256color")]));
        assert!(!detect(&[("TERM", "xterm-kitty"), ("TMUX", "/tmp/tmux")]));
        assert!(!detect(&[("TERM", "xterm-kitty"), ("STY", "1.pts")]));
        // A bmux pane keeps them, and its own client degrades them for its host.
        assert!(detect(&[("TERM", "xterm-256color"), ("BMUX_PANE", "1")]));
        assert!(!detect(&[("BMUX_PANE", "1"), ("TMUX", "/tmp/tmux")]));
    }

    #[test]
    fn ansi_sgr_invalid_color_operands_never_become_styles() {
        for color in [
            "38;2;999;0;3",
            "48;2;;0;4",
            "58;2;999;0;3",
            "38;2;0;3",
            "48;2;0",
            "58;2;0;4",
            "38;5;999",
            "38;2;999999999999999999999999;0;3",
            "38;9;0;3;4",
            "38:2::999:0:3",
            "48:2:0:3",
            "58:5:999",
            "38:2:1:12:34:56",
            "38:2::12:34:56:0",
            "38:5:42:0",
            "38:2::12::56",
            "48:2:12:34:999",
            "38:2:12:34:56:0:0",
        ] {
            let lines = ansi_to_lines(&format!("\x1b[1;31;44m\x1b[{color}mX"));
            assert_eq!(
                lines[0].spans[0].style,
                Style::new()
                    .fg(Color::Red)
                    .bg(Color::Blue)
                    .add_modifier(Modifier::BOLD),
                "{color}"
            );
        }
        // A malformed but fully consumed operand group does not swallow the
        // next independent command.
        let lines = ansi_to_lines("\x1b[1;31m\x1b[38;2;999;0;3;4mX");
        assert_eq!(
            lines[0].spans[0].style.modifiers,
            Modifier::BOLD | Modifier::UNDERLINE
        );
    }

    #[test]
    fn ansi_sgr_rejects_private_intermediate_and_malformed_sequences() {
        for parameters in [
            ">4;2",
            "?0",
            "=0",
            "0 ",
            "4:99",
            "4:",
            "4:0:3",
            "1:0",
            "999999999999999999999",
        ] {
            let lines = ansi_to_lines(&format!("\x1b[1;31m\x1b[{parameters}mX"));
            assert_eq!(lines[0].plain_text(), "X");
            assert_eq!(
                lines[0].spans[0].style,
                Style::new().fg(Color::Red).add_modifier(Modifier::BOLD),
                "{parameters}"
            );
        }
        let oversized = format!("\x1b[1;31m\x1b[{}0mX\x1b[mY", "0;".repeat(4096));
        let lines = ansi_to_lines(&oversized);
        assert_eq!(lines[0].plain_text(), "XY");
        assert_eq!(
            lines[0].spans[0].style,
            Style::new().fg(Color::Red).add_modifier(Modifier::BOLD)
        );
        assert_eq!(lines[0].spans[1].style, Style::new());
    }

    #[test]
    fn ansi_sgr_color_resets_preserve_other_state() {
        for (code, fg, bg) in [(39, None, Some(Color::Blue)), (49, Some(Color::Red), None)] {
            let lines = ansi_to_lines(&format!("\x1b[1;3;31;44m\x1b[{code}mX"));
            let style = lines[0].spans[0].style;
            assert_eq!(style.fg, fg);
            assert_eq!(style.bg, bg);
            assert_eq!(style.modifiers, Modifier::BOLD | Modifier::ITALIC);
        }
        let lines = ansi_to_lines("\x1b[1;3m\x1b[38:2::0:3:4;48;2;4;0;3mX");
        assert_eq!(
            lines[0].spans[0].style,
            Style::new()
                .fg(Color::Rgb(0, 3, 4))
                .bg(Color::Rgb(4, 0, 3))
                .add_modifier(Modifier::BOLD | Modifier::ITALIC)
        );
    }

    #[test]
    fn ansi_sgr_style_off_preserves_unrelated_state() {
        let initial = Modifier::BOLD
            | Modifier::DIM
            | Modifier::ITALIC
            | Modifier::UNDERLINE
            | Modifier::SLOW_BLINK
            | Modifier::REVERSED
            | Modifier::HIDDEN
            | Modifier::CROSSED_OUT;
        for (code, removed) in [
            (22, Modifier::BOLD | Modifier::DIM),
            (23, Modifier::ITALIC),
            (24, Modifier::UNDERLINE),
            (25, Modifier::SLOW_BLINK),
            (27, Modifier::REVERSED),
            (28, Modifier::HIDDEN),
            (29, Modifier::CROSSED_OUT),
        ] {
            let lines = ansi_to_lines(&format!("\x1b[1;2;3;4;5;7;8;9;31;44m\x1b[{code}mX"));
            assert_eq!(
                lines[0].spans[0].style,
                Style::new()
                    .fg(Color::Red)
                    .bg(Color::Blue)
                    .add_modifier(initial.difference(removed))
            );
        }
    }

    #[test]
    fn ansi_to_lines_strips_unsupported_control_sequences() {
        let lines = ansi_to_lines("before\x1b]0;title\x07after\x1b[2K");

        assert_eq!(lines[0].plain_text(), "beforeafter");
    }

    fn wide_buffer(text: &str, width: u16) -> Buffer {
        let mut buffer = Buffer::empty(Rect::new(0, 0, width, 1));
        buffer.write_line(Rect::new(0, 0, width, 1), &Line::raw(text));
        buffer
    }

    #[test]
    fn ansi_diff_emits_wide_graphemes_atomically_without_targeting_continuations() {
        let previous = wide_buffer(" A👩🏽‍💻B ", 7);
        let current = wide_buffer(" 👩🏽‍💻AB ", 7);
        let mut out = Vec::new();

        let stats = write_ansi_frame_diff(&mut out, &previous, &current, None).unwrap();
        let output = String::from_utf8(out).unwrap();

        assert!(!stats.full_repaint);
        assert!(output.contains("👩🏽‍💻"));
        assert!(!output.contains("\x1b[1;3H "));
    }

    #[test]
    fn ansi_diff_clears_complete_old_wide_span_before_border() {
        let previous = wide_buffer("A👩🏽‍💻│", 4);
        let current = wide_buffer("AB │", 4);
        let mut out = Vec::new();

        let stats = write_ansi_frame_diff(&mut out, &previous, &current, None).unwrap();
        let output = String::from_utf8(out).unwrap();

        assert_eq!(stats.changed_cells, 2);
        assert!(output.contains("B "), "{output:?}");
    }

    #[test]
    fn ansi_diff_repaints_row_suffix_after_first_changed_cell() {
        let previous = wide_buffer("prefix old stale", 20);
        let current = wide_buffer("prefix new", 20);
        let mut out = Vec::new();

        let stats = write_ansi_frame_diff(&mut out, &previous, &current, None).unwrap();
        let output = String::from_utf8(out).unwrap();

        assert!(!stats.full_repaint);
        assert_eq!(stats.changed_cells, 9);
        assert!(output.contains("\x1b[1;8Hnew"), "{output:?}");
        assert!(output.ends_with("      \x1b[0m"), "{output:?}");
    }

    #[test]
    fn ansi_diff_row_suffix_avoids_disjoint_cursor_drift_after_emoji() {
        let previous = wide_buffer("👩🏽‍💻 A stale tail", 18);
        let current = wide_buffer("👩🏽‍💻 B", 18);
        let mut out = Vec::new();

        write_ansi_frame_diff(&mut out, &previous, &current, None).unwrap();
        let output = String::from_utf8(out).unwrap();

        // One absolute move begins the changed suffix; no later cursor move can
        // accumulate a terminal/unicode-width disagreement.
        assert_eq!(output.matches('H').count(), 1, "{output:?}");
        assert!(output.contains('B'));
        assert!(output.contains("          "), "{output:?}");
    }

    #[test]
    fn ansi_frame_diff_writes_changed_row_suffix() {
        let mut previous = Buffer::empty(Rect::new(0, 0, 3, 1));
        previous.set_cell(Point::new(0, 0), "A", Style::new());
        previous.set_cell(Point::new(1, 0), "B", Style::new());
        previous.set_cell(Point::new(2, 0), "C", Style::new());
        let mut current = previous.clone();
        current.set_cell(Point::new(1, 0), "X", Style::new().fg(Color::Red));
        let mut out = Vec::new();

        let stats = write_ansi_frame_diff(&mut out, &previous, &current, None).unwrap();
        let output = String::from_utf8(out).unwrap();

        assert_eq!(stats.changed_cells, 1);
        assert!(!stats.full_repaint);
        assert!(output.contains("\x1b[1;2H\x1b[0;31mX"));
        assert!(!output.contains('A'));
        assert!(!output.contains('C'));
    }

    #[test]
    fn ansi_frame_diff_falls_back_when_areas_differ() {
        let previous = Buffer::empty(Rect::new(0, 0, 1, 1));
        let mut current = Buffer::empty(Rect::new(0, 0, 2, 1));
        current.set_cell(Point::new(0, 0), "A", Style::new());
        current.set_cell(Point::new(1, 0), "B", Style::new());
        let mut out = Vec::new();

        let stats = write_ansi_frame_diff(&mut out, &previous, &current, None).unwrap();

        assert_eq!(stats.changed_cells, 2);
        assert!(stats.full_repaint);
        assert!(String::from_utf8(out).unwrap().contains("AB"));
    }

    #[test]
    fn ansi_frame_writes_rows_and_cursor() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 2, 1));
        buffer.set_cell(Point::new(0, 0), "A", Style::new());
        buffer.set_cell(Point::new(1, 0), "B", Style::new());
        let mut out = Vec::new();

        write_ansi_frame(&mut out, &buffer, Some(Cursor::visible(Point::new(1, 0)))).unwrap();

        assert_eq!(
            String::from_utf8(out).unwrap(),
            "\x1b[?25l\x1b[1;1HAB\x1b[0m\x1b[1;2H\x1b[?25h"
        );
    }

    #[test]
    fn ansi_frame_writes_style_changes() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 2, 1));
        buffer.set_cell(
            Point::new(0, 0),
            "A",
            Style::new().fg(Color::Red).add_modifier(Modifier::BOLD),
        );
        buffer.set_cell(Point::new(1, 0), "B", Style::new().bg(Color::Rgb(1, 2, 3)));
        let mut out = Vec::new();

        write_ansi_frame(&mut out, &buffer, None).unwrap();
        let output = String::from_utf8(out).unwrap();

        assert!(output.contains("\x1b[0;1;31mA"));
        assert!(output.contains("\x1b[0;48;2;1;2;3mB"));
        assert!(output.ends_with("\x1b[0m"));
    }

    #[test]
    fn cursor_reanchors_after_disputed_graphemes_only() {
        // Emoji presentation, presentation selectors, joiners, flags and keycaps.
        for symbol in [
            "\u{2764}\u{FE0F}",
            "\u{263A}\u{FE0F}",
            "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}",
            "\u{1F1FA}\u{1F1F8}",
            "1\u{FE0F}\u{20E3}",
            "\u{1F44D}\u{1F3FD}",
            // Spacing marks: as wide as a letter when measured scalar by scalar.
            "\u{0915}\u{093F}",
        ] {
            assert!(super::needs_cursor_reanchor(symbol), "{symbol:?}");
        }
        // Letters with nonspacing marks are as wide everywhere.
        for symbol in [
            "e\u{301}",
            "\u{0E01}\u{0E34}",
            "a\u{0308}\u{0323}",
            "a",
            "\u{2500}",
        ] {
            assert!(!super::needs_cursor_reanchor(symbol), "{symbol:?}");
        }
    }

    #[test]
    fn ansi_frame_does_not_reanchor_after_combining_marks() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 4, 1));
        buffer.set_cell(Point::new(0, 0), "e\u{301}", Style::new());
        buffer.set_cell(Point::new(1, 0), "\u{0E01}\u{0E34}", Style::new());
        buffer.set_cell(Point::new(2, 0), "o", Style::new());
        let mut out = Vec::new();
        write_ansi_frame(&mut out, &buffer, None).unwrap();
        let output = String::from_utf8(out).unwrap();
        assert_eq!(
            output.matches("\x1b[1;").count(),
            1,
            "combining marks should not emit per-cell CUPs: {output:?}"
        );
    }

    #[test]
    fn ansi_frame_reanchors_cursor_after_ambiguous_symbols_but_not_borders() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 6, 1));
        buffer.set_cell(Point::new(0, 0), "⚡", Style::new());
        buffer.set_cell(Point::new(2, 0), "ok", Style::new());
        let mut out = Vec::new();
        write_ansi_frame(&mut out, &buffer, None).unwrap();
        let output = String::from_utf8(out).unwrap();
        assert!(
            output.contains("⚡\x1b[1;3Ho"),
            "expected CUP re-anchor after emoji/symbol: {output:?}"
        );

        let mut border = Buffer::empty(Rect::new(0, 0, 4, 1));
        for x in 0..4 {
            border.set_cell(Point::new(x, 0), "─", Style::new());
        }
        let mut border_out = Vec::new();
        write_ansi_frame(&mut border_out, &border, None).unwrap();
        let border_str = String::from_utf8(border_out).unwrap();
        assert_eq!(
            border_str.matches("\x1b[1;").count(),
            1,
            "box-drawing border should not emit per-cell CUPs: {border_str:?}"
        );
    }
}
