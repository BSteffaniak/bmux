//! Scoped local-coordinate painting for composable components.
//!
//! # Painting model
//!
//! * [`PaintCx::fill`] sets the style of every cell in an area. It is how a
//!   background is painted, and how one is cleared (fill with an explicit
//!   [`Color::Default`](crate::style::Color) background).
//! * [`PaintCx::write_line`] and [`PaintCx::set_cell`] draw *over* what is
//!   already there: colors a style leaves unset (`None`) keep the cell's
//!   existing values, so foreground-only text keeps the background beneath
//!   it, and cells past the end of the text are untouched.
//! * [`PaintCx::write_line_with_fallback_style`] fills its area first, then
//!   writes; [`PaintCx::replace_cell`] replaces one cell's whole style.

use crate::buffer::Buffer;
use crate::component::{Component, Constraints, LayoutCx};
use crate::focus::FocusScopeId;
use crate::frame::{Cursor, CursorStyle, Frame};
use crate::geometry::{Point, Rect};
use crate::hit::HitRegion;
use crate::image::ImageContribution;
use crate::picture::{CellReplayBlocker, Effect, Op, OpContext};
use crate::selection::{SelectionFragment, SelectionScope, SelectionSnapshot, SelectionTextRun};
use crate::semantic::SemanticRegion;
use crate::style::Style;
use crate::text::Line;

/// Whether `$cx`'s frame records its paint operations now ([`Frame::is_recording`]). A macro
/// rather than a method, so a frame that records nothing (every frame but a picture's scratch
/// frame) pays each paint call one field test: no call, and no counted unit of work.
macro_rules! recording {
    ($cx:expr) => {
        $cx.frame.recorder.is_some() && $cx.frame.is_recording()
    };
}

/// Signed local-coordinate rectangle used before clipping to terminal space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalRect {
    /// Local x coordinate.
    pub x: i32,
    /// Local y coordinate.
    pub y: i64,
    /// Width in terminal cells.
    pub width: u16,
    /// Height in terminal rows.
    pub height: u16,
}

impl LocalRect {
    /// Create a local rectangle.
    #[must_use]
    pub const fn new(x: i32, y: i64, width: u16, height: u16) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// Create a local rectangle from terminal-space geometry.
    #[must_use]
    pub const fn terminal(rect: Rect) -> Self {
        Self::new(rect.x as i32, rect.y as i64, rect.width, rect.height)
    }
}

/// A grapheme to paint with [`PaintCx::replace_cells`], the columns it occupies
/// and its style.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SizedCell<'symbol> {
    /// One grapheme cluster.
    pub symbol: &'symbol str,
    /// Columns it occupies: 2 for a wide grapheme, otherwise 1.
    pub width: u8,
    /// Its whole style.
    pub style: Style,
}

/// Mutable paint context carrying the effective origin, clip, and inherited style.
pub struct PaintCx<'frame, 'buffer> {
    frame: &'frame mut Frame<'buffer>,
    origin_x: i32,
    origin_y: i64,
    clip: Rect,
    inherited_style: Style,
}

impl<'frame, 'buffer> PaintCx<'frame, 'buffer> {
    /// Create a root paint context over the complete frame.
    pub const fn new(frame: &'frame mut Frame<'buffer>) -> Self {
        let clip = frame.area();
        Self {
            frame,
            origin_x: 0,
            origin_y: 0,
            clip,
            inherited_style: Style::new(),
        }
    }

    /// The presentation clock of the frame being painted, when its driver
    /// supplied one.
    ///
    /// Every context of one frame returns the same value, so time-derived
    /// cells, hit regions, and selection fragments agree. Components must read
    /// this instead of a wall clock.
    #[must_use]
    pub fn clock(&self) -> Option<crate::clock::PresentationClock> {
        self.frame.note_read(crate::frame::READ_CLOCK);
        self.frame.clock()
    }

    /// A fresh layout context carrying this frame's presentation clock.
    ///
    /// Use it to resolve layout inside a render callback so layout and paint
    /// observe the same instant.
    #[must_use]
    pub fn layout_cx(&self) -> LayoutCx {
        self.frame.note_read(crate::frame::READ_CLOCK);
        self.frame_layout_cx()
    }

    /// [`Self::layout_cx`] for the framework's own layout, which is not the paint reading the
    /// clock.
    const fn frame_layout_cx(&self) -> LayoutCx {
        match self.frame.clock() {
            Some(clock) => LayoutCx::with_clock(clock),
            None => LayoutCx::new(),
        }
    }

    /// Effective terminal-space clip.
    #[must_use]
    pub fn clip(&self) -> Rect {
        self.frame.note_read(crate::frame::READ_CLIP);
        self.clip
    }

    /// The local rectangle covering this context's effective clip.
    ///
    /// For a root context this is the complete frame area; nested contexts
    /// see the region their parent assigned to them, expressed in their own
    /// local coordinates.
    #[must_use]
    pub fn area(&self) -> LocalRect {
        self.frame.note_read(crate::frame::READ_CLIP);
        self.visible_area()
    }

    /// [`Self::area`] for the framework's own clipping, which is not the paint reading its clip.
    fn visible_area(&self) -> LocalRect {
        let x = i64::from(self.clip.x)
            .saturating_sub(i64::from(self.origin_x))
            .clamp(i64::from(i32::MIN), i64::from(i32::MAX));
        let y = i64::from(self.clip.y).saturating_sub(self.origin_y);
        LocalRect::new(
            i32::try_from(x).unwrap_or(i32::MAX),
            y,
            self.clip.width,
            self.clip.height,
        )
    }

    /// The cursor requested so far in this frame, in terminal coordinates.
    #[must_use]
    pub fn cursor(&self) -> Option<Cursor> {
        self.frame.note_read(crate::frame::READ_STATE);
        self.frame.cursor()
    }

    /// Return the visible cursor in this context's local logical coordinates.
    ///
    /// Read this after painting a child to anchor geometry in the enclosing
    /// scope. The inverse uses the actual scoped origin, not the clipped edge,
    /// so sliced documents retain their source row (including rows beyond
    /// `u16::MAX`). No cursor, a hidden cursor, or a cursor outside this scope's
    /// effective clip returns `None`. As with [`Self::set_cursor_logical`], the
    /// right insertion edge is included and the bottom edge is excluded.
    /// Negative or unrepresentable local coordinates also return `None`.
    ///
    /// This reads the current frame request, not a committed presentation or
    /// proof that the cursor belongs to a particular child. Callers retain
    /// ownership and commit geometry only after successful presentation.
    #[must_use]
    pub fn logical_cursor(&self) -> Option<(u64, u64)> {
        self.frame.note_read(crate::frame::READ_STATE);
        let cursor = self.frame.cursor()?;
        let position = cursor.position;
        if !cursor.visible
            || self.clip.is_empty()
            || position.x < self.clip.x
            || position.x > self.clip.right()
            || position.y < self.clip.y
            || position.y >= self.clip.bottom()
        {
            return None;
        }
        let x = i64::from(position.x).checked_sub(i64::from(self.origin_x))?;
        let y = i64::from(position.y).checked_sub(self.origin_y)?;
        Some((u64::try_from(x).ok()?, u64::try_from(y).ok()?))
    }

    /// Paint one logical selection snapshot over content already rendered.
    ///
    /// This is the deterministic overlay stage a root presenter callback runs
    /// after composing its tree; highlights are already terminal-space
    /// rectangles produced from committed selection geometry, so they are
    /// intersected with the effective clip rather than translated.
    pub fn paint_selection(&mut self, snapshot: &SelectionSnapshot, style: Style) {
        self.paint_selection_highlights(&snapshot.visible_highlights, style);
    }

    /// Paint terminal-space selection highlight rectangles over content
    /// already rendered, clipped to the effective clip.
    ///
    /// Use it for highlights derived from a selection scene by other means
    /// than a [`SelectionSnapshot`], for example logical selections spanning
    /// virtualized items whose endpoints are not in the scene.
    pub fn paint_selection_highlights(&mut self, highlights: &[Rect], style: Style) {
        if recording!(self) {
            let op = Op::PaintSelectionHighlights {
                highlights: highlights.into(),
                style,
            };
            self.record_op(
                Effect::None,
                Some(CellReplayBlocker::FrameDependent),
                |_| op,
                |cx| cx.paint_selection_highlights(highlights, style),
            );
            return;
        }
        for highlight in highlights {
            let clipped = highlight.intersection(self.clip);
            if !clipped.is_empty() {
                self.frame
                    .paint_selection(std::slice::from_ref(&clipped), style);
            }
        }
    }

    /// Current inherited style.
    #[must_use]
    pub const fn inherited_style(&self) -> Style {
        self.inherited_style
    }

    /// Read-only view of the selection metadata registered so far in this frame.
    #[must_use]
    pub fn selection(&self) -> &crate::selection::SelectionScene {
        self.frame.note_read(crate::frame::READ_STATE);
        self.frame.selection()
    }

    /// Paint in a translated child coordinate system with an additional local clip.
    pub fn with_child(
        &mut self,
        offset_x: i32,
        offset_y: i64,
        local_clip: LocalRect,
        paint: impl FnOnce(&mut PaintCx<'_, 'buffer>),
    ) {
        let child_origin_x = self.origin_x.saturating_add(offset_x);
        let child_origin_y = self.origin_y.saturating_add(offset_y);
        let requested_clip = translate_and_clip(
            child_origin_x,
            child_origin_y,
            local_clip,
            self.frame.area(),
        );
        let clip = self.clip.intersection(requested_clip);
        if clip.is_empty() {
            return;
        }
        let mut child = PaintCx {
            frame: self.frame,
            origin_x: child_origin_x,
            origin_y: child_origin_y,
            clip,
            inherited_style: self.inherited_style,
        };
        paint(&mut child);
    }

    /// Paint a child with logical dimensions, clipping before terminal conversion.
    /// Unlike a terminal-sized clip, this preserves visible rows deep inside a
    /// document taller than `u16::MAX`.
    pub fn with_child_size(
        &mut self,
        offset_x: i32,
        offset_y: i64,
        size: crate::component::LogicalSize,
        paint: impl FnOnce(&mut PaintCx<'_, 'buffer>),
    ) {
        let area = self.visible_area();
        let left = area.x.saturating_sub(offset_x).max(0);
        let right = area
            .x
            .saturating_sub(offset_x)
            .saturating_add(i32::from(area.width))
            .min(i32::try_from(size.width).unwrap_or(i32::MAX));
        let width = u16::try_from(right.saturating_sub(left)).unwrap_or(0);
        let top = area.y.saturating_sub(offset_y).max(0);
        let bottom = area
            .y
            .saturating_sub(offset_y)
            .saturating_add(i64::from(area.height))
            .min(i64::try_from(size.height).unwrap_or(i64::MAX));
        let height = u16::try_from(bottom.saturating_sub(top)).unwrap_or(0);
        self.with_child(
            offset_x,
            offset_y,
            LocalRect::new(left, top, width, height),
            paint,
        );
    }

    /// Lay out `component` to exactly fill `area` and paint it there.
    ///
    /// `area` is in this context's local coordinates; the component paints in
    /// its own local coordinates and is clipped to `area`. The layout is
    /// computed fresh on every call, so components that need retained layout
    /// caching should go through a [`crate::component::LayoutCache`] and
    /// [`Self::with_child`] instead. When the layout is exactly `area`'s size
    /// the paint goes through [`Self::paint_retained_at`], so a frame with a
    /// picture cache may draw a recording of it; a layout of any other size
    /// is painted directly, clipped to `area`.
    pub fn paint_component(&mut self, component: &(impl Component + ?Sized), area: Rect) {
        if area.is_empty() {
            return;
        }
        let layout = component.layout(Constraints::tight(area.size()), &mut self.frame_layout_cx());
        let x = i32::from(area.x);
        let y = i64::from(area.y);
        if layout.size == crate::component::LogicalSize::terminal(area.size()) {
            self.paint_retained_at(component, x, y, &layout);
        } else {
            // A layout that ignored the tight constraints still paints clipped to `area`, as
            // it always has; only a layout of exactly `area` is painted from its size.
            self.with_child(x, y, LocalRect::new(0, 0, area.width, area.height), |cx| {
                component.paint(&layout, cx);
            });
        }
    }

    /// Paint with an additional inherited style.
    pub fn with_style(&mut self, style: Style, paint: impl FnOnce(&mut PaintCx<'_, 'buffer>)) {
        let mut child = PaintCx {
            frame: self.frame,
            origin_x: self.origin_x,
            origin_y: self.origin_y,
            clip: self.clip,
            inherited_style: self.inherited_style.patch(style),
        };
        paint(&mut child);
    }

    /// Paint with `style` as the whole inherited style, replacing what
    /// enclosing [`Self::with_style`] calls set. A content component that
    /// paints its own backgrounds uses this to drop an inherited background,
    /// so cells it paints with unset colors keep the cell beneath (its own
    /// fills) rather than the inherited color.
    pub fn with_inherited_style(
        &mut self,
        style: Style,
        paint: impl FnOnce(&mut PaintCx<'_, 'buffer>),
    ) {
        let mut child = PaintCx {
            frame: self.frame,
            origin_x: self.origin_x,
            origin_y: self.origin_y,
            clip: self.clip,
            inherited_style: style,
        };
        paint(&mut child);
    }

    /// Paint one symbol at a local coordinate after translation and clipping,
    /// layering `style` over the cell beneath: colors `style` leaves unset
    /// keep the existing cell's (so a foreground-only border keeps the
    /// background under it). Use an explicit color, such as
    /// [`Color::Default`](crate::style::Color), to change the background, or
    /// [`Self::replace_cell`] to replace the whole style.
    pub fn set_cell(&mut self, x: i32, y: i64, symbol: &str, style: Style) {
        if recording!(self) {
            let wide = self.wide_symbol(symbol);
            if self.records_cells_only() {
                self.cells_only_cell(x, y, symbol, style, Effect::Overlay, wide);
                return;
            }
            self.record_cells_op(
                Effect::Overlay,
                wide,
                |recorder| Op::SetCell {
                    x,
                    y,
                    symbol: recorder.intern(symbol),
                    style,
                },
                |cx| cx.set_cell(x, y, symbol, style),
            );
            return;
        }
        let Some(area) = self.project_rect(LocalRect::new(x, y, 1, 1)) else {
            return;
        };
        self.frame.buffer_mut(area).overlay_cell(
            Point::new(area.x, area.y),
            symbol,
            self.inherited_style.patch(style),
        );
    }

    /// Paint one symbol at a local coordinate, replacing the cell's whole
    /// style (unset colors become the terminal default).
    pub fn replace_cell(&mut self, x: i32, y: i64, symbol: &str, style: Style) {
        if recording!(self) {
            let wide = self.wide_symbol(symbol);
            if self.records_cells_only() {
                self.cells_only_cell(x, y, symbol, style, Effect::Replace, wide);
                return;
            }
            self.record_cells_op(
                Effect::Replace,
                wide,
                |recorder| Op::ReplaceCell {
                    x,
                    y,
                    symbol: recorder.intern(symbol),
                    style,
                },
                |cx| cx.replace_cell(x, y, symbol, style),
            );
            return;
        }
        let Some(area) = self.project_rect(LocalRect::new(x, y, 1, 1)) else {
            return;
        };
        self.frame.buffer_mut(area).set_cell(
            Point::new(area.x, area.y),
            symbol,
            self.inherited_style.patch(style),
        );
    }

    /// Paint a row of cells from a local coordinate, each a grapheme with the
    /// number of columns it occupies, replacing each cell's whole style as
    /// [`Self::replace_cell`] does.
    ///
    /// The widths are the caller's, not recomputed: a terminal emulator's grid
    /// already measured each grapheme, and the screen must agree with it (an
    /// emoji with a variation selector, for example). A width of 2 makes the
    /// next column the grapheme's continuation, so the row skips it; any other
    /// width counts as 1. A wide grapheme cut by the clip leaves its visible
    /// column blank in its style.
    pub fn replace_cells<'symbol>(
        &mut self,
        x: i32,
        y: i64,
        cells: impl IntoIterator<Item = SizedCell<'symbol>>,
    ) {
        if recording!(self) && self.records_cells_only() {
            // Nothing is kept of the cells but their coverage: paint them as they come, noting
            // whether one is wide.
            let mut wide = false;
            let cells = cells.into_iter().inspect(|cell| wide |= cell.width == 2);
            if let Some(recorder) = self.frame.recorder_mut() {
                recorder.begin();
            }
            self.put_cells(x, y, cells);
            if let Some(recorder) = self.frame.recorder_mut() {
                recorder.end();
                if wide {
                    recorder.block(CellReplayBlocker::WideGrapheme);
                }
                recorder.push_cells(Effect::Replace);
            }
            return;
        }
        if recording!(self) {
            let cells: Vec<SizedCell<'symbol>> = cells.into_iter().collect();
            let wide = cells
                .iter()
                .any(|cell| cell.width == 2)
                .then_some(CellReplayBlocker::WideGrapheme);
            self.record_cells_op(
                Effect::Replace,
                wide,
                |recorder| Op::ReplaceCells {
                    x,
                    y,
                    cells: cells
                        .iter()
                        .map(|cell| crate::picture::RecordedCell {
                            symbol: recorder.intern(cell.symbol),
                            width: cell.width,
                            style: cell.style,
                        })
                        .collect(),
                },
                |cx| cx.replace_cells(x, y, cells.iter().copied()),
            );
            return;
        }
        self.put_cells(x, y, cells);
    }

    /// [`Self::replace_cells`] without recording.
    fn put_cells<'symbol>(
        &mut self,
        x: i32,
        y: i64,
        cells: impl IntoIterator<Item = SizedCell<'symbol>>,
    ) {
        let Some(row) = self.project_rect(LocalRect::new(x, y, u16::MAX, 1)) else {
            return;
        };
        let style = self.inherited_style;
        // Painted in place over the last frame, a cell written as it was is not a change.
        let mut changed = self
            .frame
            .reports_changes_only()
            .then(|| self.frame.take_changed_columns());
        let buffer = self.frame.buffer_for_write();
        let mut cells = cells
            .into_iter()
            .map(|cell| {
                (
                    crate::buffer::safe_symbol(cell.symbol),
                    if cell.width == 2 { 2 } else { 1 },
                    style.patch(cell.style),
                )
            })
            .peekable();
        let mut column = projected_unclipped_x(self.origin_x, x);
        while let Some(&(symbol, width, cell_style)) = cells.peek() {
            let end = column + i64::from(width);
            if column >= i64::from(row.right()) {
                break;
            }
            if column >= i64::from(row.x) && end <= i64::from(row.right()) {
                let point = Point::new(u16::try_from(column).unwrap_or(u16::MAX), row.y);
                // Narrow cells over narrow cells, the bulk of a terminal grid, go straight in.
                let set = buffer.put_narrow_run(
                    point.x,
                    row.right(),
                    point.y,
                    &mut cells,
                    changed.as_mut(),
                );
                if set > 0 {
                    column += i64::from(set);
                    continue;
                }
                if let Some(changed) = changed.as_mut()
                    && !buffer.holds_symbol(point, symbol, width, cell_style)
                {
                    let span = width.min(row.right() - point.x);
                    changed.note(point.x, point.x + span);
                }
                buffer.put_symbol(point, symbol, width, cell_style);
            } else if end > i64::from(row.x) {
                // A wide grapheme with one column clipped: blank the visible one.
                let visible = column.max(i64::from(row.x));
                let point = Point::new(u16::try_from(visible).unwrap_or(u16::MAX), row.y);
                if let Some(changed) = changed.as_mut()
                    && !buffer.holds_symbol(point, " ", 1, cell_style)
                {
                    changed.note(point.x, point.x + 1);
                }
                buffer.put_symbol(point, " ", 1, cell_style);
            }
            cells.next();
            column = end;
        }
        if let Some(changed) = changed {
            for run in changed.runs() {
                self.frame
                    .wrote(Rect::new(run.start, row.y, run.end - run.start, 1));
            }
            self.frame.return_changed_columns(changed);
            return;
        }
        // Report only the columns written: callers paint runs much shorter than the row.
        let start = projected_unclipped_x(self.origin_x, x).max(i64::from(row.x));
        let end = column.min(i64::from(row.right()));
        if end > start {
            let start = u16::try_from(start).unwrap_or(row.x);
            let end = u16::try_from(end).unwrap_or_else(|_| row.right());
            self.frame.wrote(Rect::new(start, row.y, end - start, 1));
        }
    }

    /// Paint printable ASCII `bytes` in `style` from a local coordinate, one narrow cell each,
    /// exactly as [`Self::replace_cells`] paints them (each cell's whole style replaced, only the
    /// cells that change reported when painting over the last frame), without building cells
    /// one at a time: the bulk of a terminal row is runs of this kind.
    pub fn replace_ascii_run(&mut self, x: i32, y: i64, bytes: &[u8], style: Style) {
        if recording!(self) {
            self.record_cells_op(
                Effect::Replace,
                None,
                |recorder| Op::ReplaceAsciiRun {
                    x,
                    y,
                    bytes: recorder.intern(std::str::from_utf8(bytes).unwrap_or_default()),
                    style,
                },
                |cx| cx.replace_ascii_run(x, y, bytes, style),
            );
            return;
        }
        debug_assert!(bytes.iter().all(|byte| matches!(byte, 0x20..=0x7e)));
        let width = u16::try_from(bytes.len()).unwrap_or(u16::MAX);
        let Some(row) = self.project_rect(LocalRect::new(x, y, width, 1)) else {
            return;
        };
        // Columns of the run clipped off at the left.
        let skipped = usize::try_from(i64::from(row.x) - projected_unclipped_x(self.origin_x, x))
            .unwrap_or(0);
        let style = self.inherited_style.patch(style);
        let mut changed = self
            .frame
            .reports_changes_only()
            .then(|| self.frame.take_changed_columns());
        let buffer = self.frame.buffer_for_write();
        let mut column = row.x;
        let mut rest = bytes.get(skipped..).unwrap_or_default();
        while column < row.right() && !rest.is_empty() {
            let set =
                buffer.put_ascii_run(column, row.right(), row.y, rest, style, changed.as_mut());
            column += set;
            rest = &rest[usize::from(set)..];
            if set == 0 {
                // A wide cell, or the continuation of one, under this column: put this byte as
                // a cell put alone would be, clearing the wide cell.
                let point = Point::new(column, row.y);
                let symbol = [rest[0]];
                let symbol = std::str::from_utf8(&symbol).unwrap_or(" ");
                if let Some(changed) = changed.as_mut()
                    && !buffer.holds_symbol(point, symbol, 1, style)
                {
                    changed.note(column, column + 1);
                }
                buffer.put_symbol(point, symbol, 1, style);
                column += 1;
                rest = &rest[1..];
            }
        }
        if let Some(changed) = changed {
            for run in changed.runs() {
                self.frame
                    .wrote(Rect::new(run.start, row.y, run.end - run.start, 1));
            }
            self.frame.return_changed_columns(changed);
        } else if column > row.x {
            self.frame.wrote(Rect::new(row.x, row.y, column - row.x, 1));
        }
    }

    /// Paint `width` blanks in `style` from a local coordinate, exactly as [`Self::replace_cells`]
    /// paints narrow blank cells (each cell's whole style replaced, only the cells that change
    /// reported when painting over the last frame), without building them one at a time: the
    /// blank tail of a terminal row is most of it.
    pub fn replace_blanks(&mut self, x: i32, y: i64, width: u16, style: Style) {
        if recording!(self) {
            self.record_cells_op(
                Effect::Replace,
                None,
                |_| Op::ReplaceBlanks { x, y, width, style },
                |cx| cx.replace_blanks(x, y, width, style),
            );
            return;
        }
        let Some(row) = self.project_rect(LocalRect::new(x, y, width, 1)) else {
            return;
        };
        let style = self.inherited_style.patch(style);
        let mut changed = self
            .frame
            .reports_changes_only()
            .then(|| self.frame.take_changed_columns());
        let buffer = self.frame.buffer_for_write();
        let set = buffer.put_blank_run(row.x, row.right(), row.y, style, changed.as_mut());
        if let Some(changed) = changed {
            for run in changed.runs() {
                self.frame
                    .wrote(Rect::new(run.start, row.y, run.end - run.start, 1));
            }
            self.frame.return_changed_columns(changed);
        } else if set > 0 {
            self.frame.wrote(Rect::new(row.x, row.y, set, 1));
        }
    }

    /// Layer `style` over the cells of a local rectangle after translation and
    /// clipping, keeping their symbols. Colors and modifiers `style` leaves unset
    /// keep each cell's own, so already painted chrome (a border, a title) can be
    /// highlighted in place without knowing what was drawn there.
    pub fn restyle(&mut self, area: LocalRect, style: Style) {
        if recording!(self) {
            self.record_cells_op(
                Effect::Restyle,
                None,
                |_| Op::Restyle { area, style },
                |cx| cx.restyle(area, style),
            );
            return;
        }
        let Some(area) = self.project_rect(area) else {
            return;
        };
        self.frame
            .buffer_mut(area)
            .restyle(area, |cell| cell.patch(style));
    }

    /// Shift the colors of the cells of a local rectangle by `blend` after translation and
    /// clipping, keeping their symbols: a tint of their backgrounds, then a fade of their
    /// foregrounds toward them (see [`CellBlend`](crate::blend::CellBlend)).
    pub fn blend(&mut self, area: LocalRect, blend: crate::blend::CellBlend) {
        if blend.is_identity() {
            return;
        }
        if recording!(self) {
            self.record_cells_op(
                Effect::Blend,
                None,
                |_| Op::Blend { area, blend },
                |cx| cx.blend(area, blend),
            );
            return;
        }
        let Some(area) = self.project_rect(area) else {
            return;
        };
        self.frame
            .buffer_mut(area)
            .restyle(area, |cell| blend.apply(cell));
    }

    /// Write `text` from a local coordinate after translation and clipping,
    /// keeping each cell's style: only the symbols change. Glyphs that join
    /// already painted chrome (a tee interrupting a border line) take its
    /// colours this way, whatever style is inherited. Graphemes are placed by
    /// their painted width; a wide one that does not fit the clip is skipped.
    pub fn write_symbols(&mut self, x: i32, y: i64, text: &str) {
        if recording!(self) {
            let wide = bmux_unicode_segmentation::graphemes(text)
                .any(|grapheme| crate::text_width::painted_grapheme_width(grapheme) > 1)
                .then_some(CellReplayBlocker::WideGrapheme);
            self.record_cells_op(
                Effect::Overlay,
                wide,
                |recorder| Op::WriteSymbols {
                    x,
                    y,
                    text: recorder.intern(text),
                },
                |cx| cx.write_symbols(x, y, text),
            );
            return;
        }
        let mut column = x;
        for grapheme in bmux_unicode_segmentation::graphemes(text) {
            let width = crate::text_width::painted_grapheme_width(grapheme);
            if width == 0 {
                continue;
            }
            if let Some(area) = self.project_rect(LocalRect::new(column, y, width, 1))
                && area.width == width
            {
                let buffer = self.frame.buffer_mut(area);
                let point = Point::new(area.x, area.y);
                if let Some(style) = buffer.get(point).map(|cell| cell.style) {
                    buffer.set_cell(point, grapheme, style);
                }
            }
            column = column.saturating_add(i32::from(width));
        }
    }

    /// Fill a local rectangle after translation and clipping, replacing each
    /// cell's style. Filling is how a background is set or cleared.
    pub fn fill(&mut self, area: LocalRect, symbol: &str, style: Style) {
        if recording!(self) {
            let wide = self.wide_symbol(symbol);
            self.record_cells_op(
                Effect::Replace,
                wide,
                |recorder| Op::Fill {
                    area,
                    symbol: recorder.intern(symbol),
                    style,
                },
                |cx| cx.fill(area, symbol, style),
            );
            return;
        }
        let Some(area) = self.project_rect(area) else {
            return;
        };
        self.frame
            .fill(area, symbol, self.inherited_style.patch(style));
    }

    /// Write a styled line after translation and clipping, layering each
    /// span over the cells beneath: colors a span leaves unset keep the
    /// existing background/foreground, and cells past the end of the text are
    /// untouched. To clear or set the row's background first, use
    /// [`Self::write_line_with_fallback_style`] (which fills `area`) or
    /// [`Self::fill`].
    pub fn write_line(&mut self, area: LocalRect, line: &Line) {
        if recording!(self) {
            // The text covers the columns of its graphemes from the left of the visible area.
            let columns = self.project_rect(area).map_or_else(
                || Rect::new(0, 0, 0, 0),
                |projected| {
                    let left_clip = usize::try_from(
                        i64::from(projected.x)
                            .saturating_sub(projected_unclipped_x(self.origin_x, area.x))
                            .max(0),
                    )
                    .unwrap_or(usize::MAX);
                    let visible = visible_line(line, left_clip, usize::from(projected.width));
                    let width = painted_columns(&visible).min(usize::from(projected.width));
                    Rect::new(
                        projected.x,
                        projected.y,
                        u16::try_from(width).unwrap_or(projected.width),
                        1,
                    )
                },
            );
            self.record_cells_op(
                Effect::Text { columns },
                wide_line(line),
                |_| Op::WriteLine {
                    area,
                    line: Box::new(line.clone()),
                },
                |cx| cx.write_line(area, line),
            );
            return;
        }
        let Some(projected) = self.project_rect(area) else {
            return;
        };
        let left_clip = usize::try_from(
            i64::from(projected.x)
                .saturating_sub(projected_unclipped_x(self.origin_x, area.x))
                .max(0),
        )
        .unwrap_or(usize::MAX);
        let line = visible_line(line, left_clip, usize::from(projected.width));
        self.frame.buffer_mut(projected).overlay_line_with_fallback(
            projected,
            &line,
            self.inherited_style,
        );
    }

    /// Fill `area` with the supplied style (replacing what was there), then
    /// write a line whose spans inherit it.
    pub fn write_line_with_fallback_style(&mut self, area: LocalRect, line: &Line, style: Style) {
        if recording!(self) {
            self.record_cells_op(
                Effect::Replace,
                wide_line(line),
                |_| Op::WriteLineWithFallback {
                    area,
                    line: Box::new(line.clone()),
                    style,
                },
                |cx| cx.write_line_with_fallback_style(area, line, style),
            );
            return;
        }
        let Some(projected) = self.project_rect(area) else {
            return;
        };
        let left_clip = usize::try_from(
            i64::from(projected.x)
                .saturating_sub(projected_unclipped_x(self.origin_x, area.x))
                .max(0),
        )
        .unwrap_or(usize::MAX);
        let line = visible_line(line, left_clip, usize::from(projected.width));
        self.frame.write_line_with_fallback_style(
            projected,
            &line,
            self.inherited_style.patch(style),
        );
    }

    /// Request a cursor at a local point when it lies inside the effective clip.
    pub fn set_cursor(&mut self, position: Point, visible: bool) {
        if recording!(self) {
            self.record_op(
                Effect::None,
                None,
                |_| Op::SetCursor { position, visible },
                |cx| cx.set_cursor(position, visible),
            );
            return;
        }
        let Some(position) = self.project_point(position) else {
            return;
        };
        self.frame.set_cursor(if visible {
            Cursor::visible(position)
        } else {
            Cursor::hidden(position)
        });
    }

    /// Draw the frame's cursor with `style` (its shape, blinking and color), wherever it is
    /// set from: a pane shows the cursor its program asked for this way.
    pub fn set_cursor_style(&mut self, style: CursorStyle) {
        if recording!(self) {
            self.record_op(
                Effect::None,
                None,
                |_| Op::SetCursorStyle(style),
                |cx| cx.set_cursor_style(style),
            );
            return;
        }
        self.frame.set_cursor_style(style);
    }

    /// Request a hidden cursor at the top left of this context's visible area, wherever its clip
    /// puts that: a modal hides the cursor behind it this way. Recorded in a picture as itself,
    /// so a replay hides the cursor at the corner of the area it is drawn in.
    pub fn hide_cursor(&mut self) {
        if recording!(self) {
            self.record_op(Effect::None, None, |_| Op::HideCursor, Self::hide_cursor);
            return;
        }
        let area = self.visible_area();
        self.set_cursor_logical(
            u64::try_from(area.x).unwrap_or(0),
            u64::try_from(area.y).unwrap_or(0),
            false,
        );
    }

    /// Request a cursor at a local coordinate. A cursor at the right edge is
    /// allowed because terminal cursors may occupy the insertion position just
    /// beyond the final painted cell.
    pub fn set_cursor_local(&mut self, x: u16, y: u16, visible: bool) {
        self.set_cursor_logical(u64::from(x), u64::from(y), visible);
    }

    /// Request a logical cursor, clipping before conversion to terminal coordinates.
    pub fn set_cursor_logical(&mut self, x: u64, y: u64, visible: bool) {
        if recording!(self) {
            self.record_op(
                Effect::None,
                None,
                |_| Op::SetCursorLogical { x, y, visible },
                |cx| cx.set_cursor_logical(x, y, visible),
            );
            return;
        }
        let Ok(x) = i64::try_from(x) else { return };
        let Ok(y) = i64::try_from(y) else { return };
        let x = i64::from(self.origin_x).saturating_add(x);
        let y = self.origin_y.saturating_add(y);
        if x < i64::from(self.clip.x)
            || x > i64::from(self.clip.right())
            || y < i64::from(self.clip.y)
            || y >= i64::from(self.clip.bottom())
        {
            return;
        }
        let position = Point::new(
            u16::try_from(x).unwrap_or(u16::MAX),
            u16::try_from(y).unwrap_or(u16::MAX),
        );
        self.frame.set_cursor(if visible {
            Cursor::visible(position)
        } else {
            Cursor::hidden(position)
        });
    }

    /// Select the focus scope active after this frame commits.
    ///
    /// Focusable hit regions registered afterwards without an explicit scope
    /// inherit it, so a modal paints its scope before painting its controls.
    pub fn set_focus_scope(&mut self, scope: Option<FocusScopeId>) {
        if recording!(self) {
            let op = Op::SetFocusScope(scope.clone());
            self.record_op(Effect::None, None, |_| op, |cx| cx.set_focus_scope(scope));
            return;
        }
        self.frame.set_focus_scope(scope);
    }

    /// Return the focus scope requested so far in this frame.
    #[must_use]
    pub fn focus_scope(&self) -> Option<&FocusScopeId> {
        self.frame.note_read(crate::frame::READ_STATE);
        self.frame.focus_scope()
    }

    /// Declare whether a producer supplies logical metadata for a local region.
    /// This is an availability statement, never metadata reconstructed from cells.
    pub fn declare_metadata_availability(
        &mut self,
        area: LocalRect,
        selection: bool,
        semantics: bool,
    ) {
        if recording!(self) {
            self.record_op(
                Effect::None,
                None,
                |_| Op::DeclareMetadataAvailability {
                    area,
                    selection,
                    semantics,
                },
                |cx| cx.declare_metadata_availability(area, selection, semantics),
            );
            return;
        }
        if let Some(area) = self.project_rect(area) {
            self.frame
                .declare_metadata_availability(crate::frame::SurfaceMetadataAvailability {
                    area,
                    selection,
                    semantics,
                });
        }
    }

    /// Occlude earlier staged output using this context's translation and clip.
    /// Source image lifetime remains owned by the retained scene and caller.
    pub fn occlude(&mut self, area: LocalRect) {
        if recording!(self) {
            self.record_op(
                Effect::Replace,
                None,
                |_| Op::Occlude(area),
                |cx| cx.occlude(area),
            );
            return;
        }
        if let Some(area) = self.project_rect(area) {
            self.frame.occlude(area);
        }
    }

    /// Occlude earlier image contributions by a local rectangle (after translation and
    /// clipping), as an opaque surface painted over them does, without touching cells: their
    /// visible parts are what the image scene keeps.
    pub fn occlude_images(&mut self, area: LocalRect) {
        if recording!(self) {
            self.record_op(
                Effect::None,
                None,
                |_| Op::OccludeImages(area),
                |cx| cx.occlude_images(area),
            );
            return;
        }
        if let Some(area) = self.project_rect(area) {
            self.frame.occlude_images(area);
        }
    }

    /// Declare this frame's image contributions its complete image set: a frame painted over the
    /// last one replaces the image scene with them (images it no longer contributes are removed).
    /// A frame painted over the last one that does not declare its images keeps the scene.
    pub fn declare_images(&mut self) {
        if recording!(self) {
            self.record_op(
                Effect::None,
                None,
                |_| Op::DeclareImages,
                Self::declare_images,
            );
            return;
        }
        self.frame.declare_images();
    }

    /// Register local damage after translation and clipping.
    pub fn push_damage(&mut self, area: LocalRect) {
        if recording!(self) {
            self.record_op(
                Effect::None,
                None,
                |_| Op::PushDamage(area),
                |cx| cx.push_damage(area),
            );
            return;
        }
        if let Some(area) = self.project_rect(area) {
            self.frame.push_damage(area);
        }
    }

    /// Report that the content of local rows `area` moved by `rows` relative
    /// to the previous frame (positive: toward the top, as when scrolling
    /// down), for example a list whose viewport scrolled.
    ///
    /// The hint is translated and clipped like other contributions. It only
    /// lets a presenter that enables scroll-region acceleration move the
    /// terminal's existing rows instead of rewriting them; the result on
    /// screen is the same with or without it, so an inaccurate hint costs
    /// bytes, never correctness. Several hints in one frame each scroll their
    /// own area (one per pane, for example); of hints that overlap, the one
    /// covering the most cells is kept.
    pub fn hint_scroll(&mut self, area: LocalRect, rows: i64) {
        if recording!(self) {
            self.record_op(
                Effect::None,
                None,
                |_| Op::HintScroll { area, rows },
                |cx| cx.hint_scroll(area, rows),
            );
            return;
        }
        if let Some(area) = self.project_rect(area) {
            self.frame.hint_scroll(area, rows);
        }
    }

    /// Move the cells of a local rectangle (after translation and clipping) by `rows`, positive
    /// toward its top, as a terminal scroll inside it would: the rows it exposes become blank in
    /// the default style, and cells outside it do not move. A wide grapheme its edges cut is
    /// blanked first.
    ///
    /// Unlike [`Self::hint_scroll`], this changes the frame: it is for output that describes
    /// changes to what was shown (a terminal's own scroll, for example), so a presenter can move
    /// the terminal's rows as well.
    pub fn move_cells(&mut self, area: LocalRect, rows: i64) {
        if recording!(self) {
            self.record_op(
                Effect::None,
                Some(CellReplayBlocker::FrameDependent),
                |_| Op::MoveCells { area, rows },
                |cx| cx.move_cells(area, rows),
            );
            return;
        }
        if let Some(area) = self.project_rect(area) {
            self.frame.move_cells(area, rows);
        }
    }

    /// Set the cells of row `y`, columns `columns`, to `source`'s cells there: the frame's own
    /// cells copied, not painted, for keeping a copy of a frame shown elsewhere (`source` covers
    /// the frame's area). The run is widened to whole graphemes of both, so none is cut.
    ///
    /// The row and columns are local to this context and are copied at the cells it paints;
    /// cells outside `source` or the clip are left as they are.
    pub fn copy_cells(&mut self, source: &Buffer, y: u16, columns: std::ops::Range<u16>) {
        if recording!(self) {
            let op = Op::CopyCells {
                source: std::sync::Arc::new(source.clone()),
                y,
                columns: columns.clone(),
            };
            self.record_op(
                Effect::None,
                Some(CellReplayBlocker::FrameDependent),
                |_| op,
                |cx| cx.copy_cells(source, y, columns),
            );
            return;
        }
        let Some(area) = self.project_rect(LocalRect::new(
            i32::from(columns.start),
            i64::from(y),
            columns.end.saturating_sub(columns.start),
            1,
        )) else {
            return;
        };
        let buffer = self.frame.buffer_for_write();
        if source.area() != buffer.area() {
            return;
        }
        let continuation = |buffer: &Buffer, x: u16| {
            buffer
                .raw(Point::new(x, area.y))
                .is_some_and(crate::buffer::Cell::is_wide_continuation)
        };
        let (mut start, mut end) = (area.x, area.right());
        while start > buffer.area().x
            && (continuation(buffer, start) || continuation(source, start))
        {
            start -= 1;
        }
        while end < buffer.area().right()
            && (continuation(buffer, end) || continuation(source, end))
        {
            end += 1;
        }
        buffer.copy_span_from(source, area.y, start..end);
        self.frame.wrote(Rect::new(start, area.y, end - start, 1));
    }

    /// Register a local interaction region after translation and clipping.
    pub fn push_hit(&mut self, mut region: HitRegion) {
        if recording!(self) {
            let op = Op::PushHit(Box::new(region.clone()));
            self.record_op(Effect::None, None, |_| op, |cx| cx.push_hit(region));
            return;
        }
        let Some(area) = self.project_rect(LocalRect::terminal(region.area)) else {
            return;
        };
        region.area = area;
        self.frame.push_hit(region);
    }

    /// Register local focus geometry without enabling pointer handling.
    pub fn push_focus(&mut self, id: impl Into<crate::hit::HitId>, area: LocalRect) {
        let id = id.into();
        if recording!(self) {
            let op = Op::PushFocus {
                id: id.clone(),
                area,
            };
            self.record_op(Effect::None, None, |_| op, |cx| cx.push_focus(id, area));
            return;
        }
        let Some(area) = self.project_rect(area) else {
            return;
        };
        self.frame.push_hit(
            HitRegion::new(id, area)
                .pointer_events(false)
                .focusable(true),
        );
    }

    /// Register the OSC 8 hyperlink to `uri` with `id` for cells painted in this frame,
    /// returning the key their style names it by ([`crate::style::Style::link`]), or `None`
    /// when it cannot be linked (see [`crate::link::LinkTable::insert`]).
    pub fn link(&mut self, uri: &str, id: Option<&str>) -> Option<crate::link::LinkKey> {
        let key = self.frame.link(uri, id);
        if recording!(self) {
            self.record_op(
                Effect::None,
                None,
                |recorder| Op::Link {
                    uri: recorder.intern(uri),
                    id: id.map(|id| recorder.intern(id)),
                    key,
                },
                |_| {},
            );
        }
        key
    }

    /// Register a local semantic region after translation and clipping.
    pub fn push_semantic(&mut self, region: SemanticRegion) {
        let area = LocalRect::terminal(region.area);
        self.push_semantic_in(area, region);
    }

    /// Register semantic metadata for a local rectangle with a logical row offset.
    pub fn push_semantic_in(&mut self, area: LocalRect, mut region: SemanticRegion) {
        if recording!(self) {
            let op = Op::PushSemanticIn {
                area,
                region: Box::new(region.clone()),
            };
            self.record_op(
                Effect::None,
                None,
                |_| op,
                |cx| cx.push_semantic_in(area, region),
            );
            return;
        }
        let Some(area) = self.project_rect(area) else {
            return;
        };
        region.area = area;
        self.frame.push_semantic(region);
    }

    /// Register a local selection scope after translating and clipping both areas.
    pub fn push_selection_scope(&mut self, mut scope: SelectionScope) {
        if recording!(self) {
            let op = Op::PushSelectionScope(Box::new(scope.clone()));
            self.record_op(
                Effect::None,
                None,
                |_| op,
                |cx| cx.push_selection_scope(scope),
            );
            return;
        }
        let Some(area) = self.project_rect(LocalRect::terminal(scope.area)) else {
            return;
        };
        let initiation_area = self
            .project_rect(LocalRect::terminal(scope.initiation_area))
            .unwrap_or_else(|| Rect::new(area.x, area.y, 0, 0));
        scope.area = area;
        scope.initiation_area = initiation_area;
        self.frame.push_selection_scope(scope);
    }

    /// Register a local selection fragment after translation and clipping.
    /// Partially clipped fragments are omitted so their complete logical unit is
    /// never mapped to incomplete terminal geometry.
    pub fn push_selection_fragment(&mut self, mut fragment: SelectionFragment) {
        if recording!(self) {
            let op = Op::PushSelectionFragment(Box::new(fragment.clone()));
            self.record_op(
                Effect::None,
                None,
                |_| op,
                |cx| cx.push_selection_fragment(fragment),
            );
            return;
        }
        let local = LocalRect::terminal(fragment.area);
        let translated = translate_and_clip(self.origin_x, self.origin_y, local, self.frame.area());
        if translated.width != local.width || translated.height != local.height {
            return;
        }
        let Some(area) = self.project_rect(local) else {
            return;
        };
        if area != translated {
            return;
        }
        fragment.area = area;
        self.frame.push_selection_fragment(fragment);
    }

    /// Register a local text run after translation and clipping. Its units
    /// are materialized as fragments only when the frame's selection scene is
    /// queried, and, like [`Self::push_selection_fragment`], units partially
    /// outside this context's clip are omitted. A run whose row is clipped
    /// away registers nothing.
    pub fn push_selection_text_run(&mut self, run: SelectionTextRun) {
        if recording!(self) {
            let op = Op::PushSelectionTextRun(Box::new(run.clone()));
            self.record_op(
                Effect::None,
                None,
                |_| op,
                |cx| cx.push_selection_text_run(run),
            );
            return;
        }
        if let Some(run) = run.translate_and_clip(self.origin_x, self.origin_y, self.clip) {
            self.frame.push_selection_text_run(run);
        }
    }

    /// Register an image contribution, translating its destination and
    /// intersecting its explicit clip with the effective component clip.
    pub fn push_image(&mut self, contribution: ImageContribution) {
        if recording!(self) {
            let op = Op::PushImage(Box::new(contribution.clone()));
            self.record_op(Effect::None, None, |_| op, |cx| cx.push_image(contribution));
            return;
        }
        let contribution = match contribution {
            ImageContribution::Present(mut placement) => {
                let destination = translate_and_clip(
                    self.origin_x,
                    self.origin_y,
                    LocalRect::terminal(placement.destination),
                    self.frame.area(),
                );
                if destination.is_empty() {
                    return;
                }
                let Some(clip) = self.project_rect(LocalRect::terminal(placement.clip)) else {
                    return;
                };
                if placement.fit == crate::image::ImageFit::Contain {
                    let local = placement
                        .allocation
                        .unwrap_or_else(|| placement.destination.into());
                    placement.allocation = Some(self.translate_bounds(local));
                }
                placement.destination = destination;
                placement.clip = clip;
                ImageContribution::Present(placement)
            }
            ImageContribution::Remove(key) => ImageContribution::Remove(key),
        };
        self.frame.push_image(contribution);
    }

    /// `local` in terminal cells, unclipped.
    fn translate_bounds(&self, local: crate::image::ImageBounds) -> crate::image::ImageBounds {
        crate::image::ImageBounds {
            x: self.origin_x.saturating_add(local.x),
            y: i32::try_from(self.origin_y.saturating_add(i64::from(local.y))).unwrap_or(
                if self.origin_y < 0 {
                    i32::MIN
                } else {
                    i32::MAX
                },
            ),
            ..local
        }
    }

    /// What the display this is painted for shows, if its presenter's owner declared it.
    #[must_use]
    pub const fn display(&self) -> Option<crate::capabilities::DisplayCapabilities> {
        self.frame.picture_capabilities().display
    }

    /// The GPU context whose textures the presenter samples itself, for
    /// [`Self::push_gpu_layer`].
    #[must_use]
    pub const fn shared_gpu(&self) -> Option<crate::gpu_layer::GpuContextToken> {
        self.frame.picture_capabilities().shared_gpu
    }

    /// Show a finished texture of the presenter's own GPU ([`crate::gpu_layer`]), translated
    /// and clipped as an image is.
    ///
    /// Its fallback is contributed as an image under the same key whoever presents, so that
    /// whatever copies this frame (a recording, an embedded surface, a remote viewer) has it.
    /// The layer itself is staged only when the frame's presenter declared the layer's context
    /// ([`crate::native_picture::PictureCapabilities::shared_gpu`]).
    pub fn push_gpu_layer(&mut self, layer: crate::gpu_layer::GpuLayer) {
        use crate::image::{ImageBounds, ImageFit, ImageLifecycle, ImagePlacement};
        if recording!(self) {
            let op = Op::PushGpuLayer(Box::new(layer.clone()));
            self.record_op(Effect::None, None, |_| op, |cx| cx.push_gpu_layer(layer));
            return;
        }
        let destination = translate_and_clip(
            self.origin_x,
            self.origin_y,
            LocalRect::terminal(layer.destination),
            self.frame.area(),
        );
        let Some(clip) = self.project_rect(LocalRect::terminal(layer.clip)) else {
            return;
        };
        let shown = clip.intersection(destination);
        if shown.is_empty() {
            return;
        }
        let bounds = self.translate_bounds(ImageBounds::from(layer.destination));
        let fallback = layer.fallback.clone().map(|payload| ImagePlacement {
            key: layer.key.clone(),
            payload,
            destination,
            fit: ImageFit::Stretch,
            allocation: Some(bounds),
            clip,
            lifecycle: ImageLifecycle::Frame,
            z: layer.z,
        });
        if self.frame.picture_capabilities().shared_gpu == Some(layer.context) {
            self.frame.stage_gpu_layer(layer, bounds, shown);
        }
        if let Some(fallback) = fallback {
            self.frame.push_image(ImageContribution::Present(fallback));
        }
    }

    /// Project a local rectangle into the effective terminal-space clip.
    ///
    /// This is the bounded geometry bridge for low-level raster producers.
    /// Callers receive only the visible terminal rectangle and never mutable
    /// access to the backing frame or buffer.
    #[must_use]
    pub fn project_raster_rect(&self, area: LocalRect) -> Option<Rect> {
        self.frame.note_read(crate::frame::READ_CLIP);
        self.project_rect(area)
    }

    /// Visit each visible terminal cell corresponding to a local raster area.
    ///
    /// The callback receives coordinates relative to `area` (its top-left is
    /// `(0, 0)`) and writes through scoped [`PaintCx::set_cell`], preserving
    /// translation and clipping. Returning `None` leaves that cell unchanged.
    pub fn rasterize(
        &mut self,
        area: LocalRect,
        mut cell: impl FnMut(i32, i64) -> Option<(String, Style)>,
    ) {
        let Some(visible) = self.project_rect(area) else {
            return;
        };
        let translated_x = i64::from(self.origin_x).saturating_add(i64::from(area.x));
        let translated_y = self.origin_y.saturating_add(area.y);
        for terminal_y in visible.y..visible.bottom() {
            for terminal_x in visible.x..visible.right() {
                let local_x = i64::from(terminal_x).saturating_sub(translated_x);
                let local_y = i64::from(terminal_y).saturating_sub(translated_y);
                let Ok(local_x) = i32::try_from(local_x) else {
                    continue;
                };
                if let Some((symbol, style)) = cell(local_x, local_y) {
                    self.set_cell(
                        area.x.saturating_add(local_x),
                        area.y.saturating_add(local_y),
                        &symbol,
                        style,
                    );
                }
            }
        }
    }

    /// [`Self::rasterize`] for cells of one character each: the same cells written in the same
    /// order through scoped [`PaintCx::set_cell`], without building a string per cell.
    pub fn rasterize_chars(
        &mut self,
        area: LocalRect,
        mut cell: impl FnMut(i32, i64) -> Option<(char, Style)>,
    ) {
        let Some(visible) = self.project_rect(area) else {
            return;
        };
        let translated_x = i64::from(self.origin_x).saturating_add(i64::from(area.x));
        let translated_y = self.origin_y.saturating_add(area.y);
        let mut symbol = [0_u8; 4];
        for terminal_y in visible.y..visible.bottom() {
            for terminal_x in visible.x..visible.right() {
                let local_x = i64::from(terminal_x).saturating_sub(translated_x);
                let local_y = i64::from(terminal_y).saturating_sub(translated_y);
                let Ok(local_x) = i32::try_from(local_x) else {
                    continue;
                };
                if let Some((glyph, style)) = cell(local_x, local_y) {
                    self.set_cell(
                        area.x.saturating_add(local_x),
                        area.y.saturating_add(local_y),
                        glyph.encode_utf8(&mut symbol),
                        style,
                    );
                }
            }
        }
    }

    /// This context relative to the picture being recorded (the recording frame's root context
    /// is the picture's origin).
    fn op_context(&self) -> OpContext {
        let (dx, dy) = self
            .frame
            .recorder
            .as_deref()
            .map_or((0, 0), crate::picture::Recorder::offset);
        let clip = Rect::new(
            u16::try_from(i64::from(self.clip.x) - i64::from(dx)).unwrap_or(0),
            u16::try_from(i64::from(self.clip.y) - dy).unwrap_or(0),
            self.clip.width,
            self.clip.height,
        );
        OpContext {
            origin_x: self.origin_x.saturating_sub(dx),
            origin_y: self.origin_y.saturating_sub(dy),
            clip,
            inherited: self.inherited_style,
        }
    }

    /// Record one operation in the picture the frame records: run `paint` (the operation itself,
    /// which this makes unrecorded), then keep the operation `op` builds, with the cells the
    /// paint reported writing covered as `effect` says.
    fn record_op(
        &mut self,
        effect: Effect,
        blocker: Option<CellReplayBlocker>,
        op: impl FnOnce(&mut crate::picture::Recorder) -> Op,
        paint: impl FnOnce(&mut Self),
    ) {
        if let Some(recorder) = self.frame.recorder_mut() {
            recorder.begin();
        }
        paint(self);
        let context = self.op_context();
        if let Some(recorder) = self.frame.recorder_mut() {
            recorder.end();
            if let Some(blocker) = blocker {
                recorder.block(blocker);
            }
            let mark = recorder.text_len();
            let op = op(recorder);
            recorder.push(context, op, effect, mark);
        }
    }

    /// [`Self::record_op`] for an operation that only writes cells: a cells-only recording
    /// (every paint recorded through a real frame) folds the cells it wrote into the coverage
    /// without building the operation at all.
    fn record_cells_op(
        &mut self,
        effect: Effect,
        blocker: Option<CellReplayBlocker>,
        op: impl FnOnce(&mut crate::picture::Recorder) -> Op,
        paint: impl FnOnce(&mut Self),
    ) {
        if self
            .frame
            .recorder
            .as_deref()
            .is_some_and(|recorder| !recorder.keeps_cell_ops())
        {
            if let Some(recorder) = self.frame.recorder_mut() {
                recorder.begin();
            }
            paint(self);
            if let Some(recorder) = self.frame.recorder_mut() {
                recorder.end();
                if let Some(blocker) = blocker {
                    recorder.block(blocker);
                }
                recorder.push_cells(effect);
            }
            return;
        }
        self.record_op(effect, blocker, op, paint);
    }

    /// [`Self::set_cell`] (`Effect::Overlay`) or [`Self::replace_cell`] (`Effect::Replace`) in a
    /// cells-only recording: the write itself, then its cell folded into the coverage, without
    /// the general recording path (a border is drawn a cell at a time).
    fn cells_only_cell(
        &mut self,
        x: i32,
        y: i64,
        symbol: &str,
        style: Style,
        effect: Effect,
        wide: Option<CellReplayBlocker>,
    ) {
        if let Some(area) = self.project_rect(LocalRect::new(x, y, 1, 1)) {
            let style = self.inherited_style.patch(style);
            let buffer = self.frame.buffer_mut(area);
            let point = Point::new(area.x, area.y);
            if effect == Effect::Replace {
                buffer.set_cell(point, symbol, style);
            } else {
                buffer.overlay_cell(point, symbol, style);
            }
        }
        if let Some(recorder) = self.frame.recorder_mut() {
            if let Some(blocker) = wide {
                recorder.block(blocker);
            }
            recorder.push_cells(effect);
        }
    }

    /// Whether painting `symbol` places a wide grapheme, remembering the last symbol found
    /// narrow (a border drawn cell by cell asks about one symbol many times).
    fn wide_symbol(&mut self, symbol: &str) -> Option<CellReplayBlocker> {
        self.frame.recorder.as_deref_mut().map_or_else(
            || wide_symbol(symbol),
            |recorder| recorder.wide_symbol(symbol),
        )
    }

    /// Whether the frame records a cells-only picture (operations that only write cells are not
    /// kept, so they need not be built).
    fn records_cells_only(&self) -> bool {
        self.frame
            .recorder
            .as_deref()
            .is_some_and(|recorder| !recorder.keeps_cell_ops())
    }

    fn project_rect(&self, area: LocalRect) -> Option<Rect> {
        let projected = translate_and_clip(self.origin_x, self.origin_y, area, self.clip);
        (!projected.is_empty()).then_some(projected)
    }

    fn project_point(&self, point: Point) -> Option<Point> {
        let x = self.origin_x.saturating_add(i32::from(point.x));
        let y = self.origin_y.saturating_add(i64::from(point.y));
        let x = u16::try_from(x).ok()?;
        let y = u16::try_from(y).ok()?;
        let point = Point::new(x, y);
        self.clip.contains(point).then_some(point)
    }
}

/// The part of `line` visible `left_clip` cells in and `width` cells wide,
/// borrowed when that is the whole line (the common case: no copy).
fn visible_line(line: &Line, left_clip: usize, width: usize) -> std::borrow::Cow<'_, Line> {
    if left_clip == 0 && width > 0 && crate::text::line_fits(line, width) {
        std::borrow::Cow::Borrowed(line)
    } else {
        std::borrow::Cow::Owned(line.viewport(left_clip, width))
    }
}

/// Whether painting `symbol` places a wide grapheme.
pub(crate) fn wide_symbol(symbol: &str) -> Option<CellReplayBlocker> {
    (crate::buffer::grapheme_width(crate::buffer::safe_symbol(symbol)) > 1)
        .then_some(CellReplayBlocker::WideGrapheme)
}

/// Whether writing `line` places a wide grapheme.
fn wide_line(line: &Line) -> Option<CellReplayBlocker> {
    line.spans
        .iter()
        .filter(|span| !span.content.is_ascii())
        .flat_map(|span| bmux_unicode_segmentation::graphemes(&span.content))
        .any(|grapheme| crate::buffer::grapheme_width(grapheme) > 1)
        .then_some(CellReplayBlocker::WideGrapheme)
}

/// The columns a buffer write of `line` covers: one per printable ASCII byte, otherwise each
/// grapheme's width (zero-width graphemes are skipped), as [`Buffer`] writes lines.
fn painted_columns(line: &Line) -> usize {
    line.spans
        .iter()
        .map(|span| {
            let content = span.content.as_str();
            if content
                .bytes()
                .all(|byte| byte.is_ascii() && !byte.is_ascii_control())
            {
                content.len()
            } else {
                bmux_unicode_segmentation::graphemes(content)
                    .map(|grapheme| usize::from(crate::buffer::grapheme_width(grapheme)))
                    .sum()
            }
        })
        .sum()
}

fn projected_unclipped_x(origin_x: i32, local_x: i32) -> i64 {
    i64::from(origin_x.saturating_add(local_x))
}

fn translate_and_clip(origin_x: i32, origin_y: i64, area: LocalRect, clip: Rect) -> Rect {
    let left = i64::from(origin_x.saturating_add(area.x));
    let top = origin_y.saturating_add(area.y);
    let right = left.saturating_add(i64::from(area.width));
    let bottom = top.saturating_add(i64::from(area.height));
    let clip_left = i64::from(clip.x);
    let clip_top = i64::from(clip.y);
    let clip_right = i64::from(clip.right());
    let clip_bottom = i64::from(clip.bottom());
    let left = left.max(clip_left);
    let top = top.max(clip_top);
    let right = right.min(clip_right);
    let bottom = bottom.min(clip_bottom);
    if right <= left || bottom <= top {
        return Rect::new(clip.x, clip.y, 0, 0);
    }
    Rect::new(
        u16::try_from(left).unwrap_or(clip.x),
        u16::try_from(top).unwrap_or(clip.y),
        u16::try_from(right.saturating_sub(left)).unwrap_or(u16::MAX),
        u16::try_from(bottom.saturating_sub(top)).unwrap_or(u16::MAX),
    )
}

mod replay;
mod resample;
mod retained;

#[cfg(test)]
mod tests {
    use super::{LocalRect, PaintCx};
    use crate::buffer::Buffer;
    use crate::component::{Component, Constraints, LayoutCx, LayoutId, LayoutNode, LogicalSize};
    use crate::frame::Frame;
    use crate::geometry::{Point, Rect};
    use crate::hit::HitRegion;
    use crate::image::{ImageContribution, ImageKey, ImageLifecycle, ImagePayload, ImagePlacement};
    use crate::selection::{SelectionFragment, SelectionScope};
    use crate::semantic::SemanticRegion;
    use crate::style::{Color, Modifier, Style};
    use crate::text::Line;

    fn filled(width: u16) -> Buffer {
        let mut buffer = Buffer::empty(Rect::new(0, 0, width, 1));
        buffer.fill(
            Rect::new(0, 0, width, 1),
            " ",
            Style::new().fg(Color::White).bg(Color::Blue),
        );
        buffer
    }

    fn style_at(buffer: &Buffer, x: u16) -> Style {
        buffer.get(Point::new(x, 0)).unwrap().style
    }

    #[test]
    fn text_keeps_the_background_beneath_it() {
        let mut buffer = filled(6);
        let mut frame = Frame::new(&mut buffer);
        let mut paint = PaintCx::new(&mut frame);
        paint.write_line(
            LocalRect::new(0, 0, 6, 1),
            &Line::from_spans(vec![crate::text::Span::styled(
                "ab",
                Style::new().fg(Color::Red),
            )]),
        );
        paint.set_cell(4, 0, "│", Style::new().fg(Color::Green));
        assert_eq!(
            style_at(&buffer, 0),
            Style::new().fg(Color::Red).bg(Color::Blue)
        );
        assert_eq!(
            style_at(&buffer, 2),
            Style::new().fg(Color::White).bg(Color::Blue),
            "cells past the text are untouched"
        );
        assert_eq!(
            style_at(&buffer, 4),
            Style::new().fg(Color::Green).bg(Color::Blue)
        );
        assert_eq!(buffer.get(Point::new(1, 0)).unwrap().symbol, "b");
    }

    #[test]
    fn a_replaced_inherited_style_lets_unset_colors_keep_the_cell_beneath() {
        let mut buffer = filled(4);
        {
            let mut frame = Frame::new(&mut buffer);
            let mut paint = PaintCx::new(&mut frame);
            paint.with_style(Style::new().bg(Color::Black), |paint| {
                paint.fill(LocalRect::new(1, 0, 2, 1), " ", Style::new().bg(Color::Red));
                // An inherited background repaints the filled cell.
                paint.set_cell(1, 0, "a", Style::new().fg(Color::Green));
                let inherited = Style {
                    bg: None,
                    ..paint.inherited_style()
                };
                paint.with_inherited_style(inherited, |paint| {
                    paint.set_cell(2, 0, "b", Style::new().fg(Color::Green));
                });
            });
        }
        assert_eq!(style_at(&buffer, 1).bg, Some(Color::Black));
        assert_eq!(
            style_at(&buffer, 2),
            Style::new().fg(Color::Green).bg(Color::Red)
        );
    }

    #[test]
    fn write_symbols_keeps_each_cells_style_under_any_inherited_style() {
        let mut buffer = filled(8);
        buffer.set_cell(Point::new(2, 0), "─", Style::new().fg(Color::Cyan));
        {
            let mut frame = Frame::new(&mut buffer);
            let mut paint = PaintCx::new(&mut frame);
            paint.with_style(Style::new().fg(Color::Default), |paint| {
                paint.with_child(1, 0, LocalRect::new(0, 0, 5, 1), |paint| {
                    // Clipped after five cells; the wide grapheme at the clip edge is skipped.
                    paint.write_symbols(1, 0, "┤e\u{301} 中");
                });
            });
        }
        assert_eq!(buffer.row_symbols(0).as_deref(), Some("  ┤e\u{301}    "));
        assert_eq!(style_at(&buffer, 2).fg, Some(Color::Cyan));
        assert_eq!(
            style_at(&buffer, 3),
            Style::new().fg(Color::White).bg(Color::Blue)
        );
    }

    #[test]
    fn restyle_keeps_symbols_and_unset_colors_and_clips() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 4, 2));
        buffer.fill(
            Rect::new(0, 0, 4, 2),
            "│",
            Style::new().fg(Color::Blue).bg(Color::Black),
        );
        {
            let mut frame = Frame::new(&mut buffer);
            let mut paint = PaintCx::new(&mut frame);
            paint.with_child(1, 0, LocalRect::new(0, 0, 2, 2), |paint| {
                // Wider than the clip: only the two clipped columns change.
                paint.restyle(
                    LocalRect::new(0, 0, 5, 1),
                    Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
                );
            });
        }
        for x in 0..4 {
            let cell = buffer.get(Point::new(x, 0)).unwrap();
            assert_eq!(cell.symbol, "│");
            assert_eq!(cell.style.bg, Some(Color::Black));
            let highlighted = (1..3).contains(&x);
            assert_eq!(cell.style.fg == Some(Color::Cyan), highlighted, "x = {x}");
            assert_eq!(cell.style.modifiers.contains(Modifier::BOLD), highlighted);
        }
        assert_eq!(
            buffer.get(Point::new(1, 1)).unwrap().style.fg,
            Some(Color::Blue)
        );
    }

    #[test]
    fn backgrounds_can_still_be_changed_or_cleared() {
        let mut buffer = filled(6);
        let mut frame = Frame::new(&mut buffer);
        let mut paint = PaintCx::new(&mut frame);
        // An explicit color (including Default) replaces the background.
        paint.write_line(
            LocalRect::new(0, 0, 2, 1),
            &Line::from_spans(vec![crate::text::Span::styled(
                "ab",
                Style::new().bg(Color::Default),
            )]),
        );
        // replace_cell replaces the whole style.
        paint.replace_cell(2, 0, "x", Style::new().fg(Color::Red));
        // write_line_with_fallback_style fills its area first.
        paint.write_line_with_fallback_style(
            LocalRect::new(3, 0, 3, 1),
            &Line::raw("z"),
            Style::new(),
        );
        assert_eq!(style_at(&buffer, 0).bg, Some(Color::Default));
        assert_eq!(style_at(&buffer, 2), Style::new().fg(Color::Red));
        assert_eq!(style_at(&buffer, 3), Style::new());
        assert_eq!(style_at(&buffer, 5), Style::new());
    }

    #[test]
    fn selection_overlay_clips_terminal_coordinates_without_mutating_snapshot() {
        use crate::selection::{SelectionAffinity, SelectionEndpoint, SelectionSnapshot};
        let endpoint = SelectionEndpoint {
            scope_id: "scope".into(),
            content_id: "content".into(),
            offset: 0,
            order: 0,
            affinity: SelectionAffinity::Before,
            revision: 0,
        };
        let snapshot = SelectionSnapshot {
            scope_id: "scope".into(),
            anchor: endpoint.clone(),
            focus: endpoint,
            reversed: false,
            slices: Vec::new(),
            visible_highlights: vec![Rect::new(0, 1, 8, 1), Rect::new(0, 0, 2, 1)],
        };
        let original = snapshot.clone();
        let mut buffer = Buffer::empty(Rect::new(0, 0, 8, 3));
        let content_style = Style::new()
            .fg(Color::Blue)
            .add_modifier(crate::style::Modifier::BOLD);
        buffer.fill(Rect::new(0, 0, 8, 3), "x", content_style);
        let mut frame = Frame::new(&mut buffer);
        PaintCx::new(&mut frame).with_child(2, 1, LocalRect::new(1, 0, 3, 1), |paint| {
            paint.paint_selection(&snapshot, Style::new().bg(Color::Red));
        });
        for y in 0..3 {
            assert_eq!(frame.buffer().row_symbols(y).as_deref(), Some("xxxxxxxx"));
            for x in 0..8 {
                let expected = if y == 1 && (3..6).contains(&x) {
                    content_style.bg(Color::Red)
                } else {
                    content_style
                };
                assert_eq!(
                    frame.buffer().get(Point::new(x, y)).unwrap().style,
                    expected
                );
            }
        }
        assert_eq!(snapshot, original);
    }

    #[test]
    fn focus_scope_set_through_context_is_inherited_by_later_hits() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 8, 3));
        let mut frame = Frame::new(&mut buffer);
        {
            let mut paint = PaintCx::new(&mut frame);
            paint.push_hit(HitRegion::new("background", Rect::new(0, 0, 8, 1)).focusable(true));
            assert!(paint.focus_scope().is_none());
            paint.set_focus_scope(Some(crate::hit::HitId::new("modal")));
            paint.with_child(2, 1, LocalRect::new(0, 0, 4, 1), |paint| {
                paint.push_hit(HitRegion::new("modal.ok", Rect::new(0, 0, 4, 1)).focusable(true));
            });
            assert_eq!(
                paint.focus_scope().map(crate::hit::HitId::as_str),
                Some("modal")
            );
        }

        let regions = frame.hits().regions();
        assert_eq!(regions.len(), 2);
        assert!(regions[0].focus_scope.is_none());
        assert_eq!(
            regions[1]
                .focus_scope
                .as_ref()
                .map(crate::hit::HitId::as_str),
            Some("modal")
        );
        assert_eq!(regions[1].area, Rect::new(2, 1, 4, 1));
        assert_eq!(
            frame.focus_scope().map(crate::hit::HitId::as_str),
            Some("modal")
        );
    }

    #[test]
    fn logical_cursor_round_trips_nested_sliced_source_coordinates() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 12, 6));
        let mut frame = Frame::new(&mut buffer);
        let mut paint = PaintCx::new(&mut frame);
        assert_eq!(paint.logical_cursor(), None);
        paint.with_child(3, 1, LocalRect::new(0, 0, 6, 4), |owner| {
            owner.with_child(-2, -70_000, LocalRect::new(2, 70_000, 6, 4), |source| {
                source.with_child(4, 70_002, LocalRect::new(0, 0, 2, 1), |leaf| {
                    leaf.set_cursor_logical(1, 0, true);
                    assert_eq!(leaf.logical_cursor(), Some((1, 0)));
                });
                assert_eq!(source.logical_cursor(), Some((5, 70_002)));
                assert_eq!(
                    source.cursor().map(|cursor| cursor.position),
                    Some(Point::new(6, 3))
                );
            });
            assert_eq!(owner.logical_cursor(), Some((3, 2)));
        });
        assert_eq!(paint.logical_cursor(), Some((6, 3)));
    }

    #[test]
    fn logical_cursor_obeys_visibility_and_insertion_edge_clipping() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 10, 4));
        let mut frame = Frame::new(&mut buffer);
        let mut paint = PaintCx::new(&mut frame);
        paint.with_child(2, 1, LocalRect::new(0, 0, 3, 2), |cx| {
            cx.set_cursor_logical(3, 1, true);
            assert_eq!(cx.logical_cursor(), Some((3, 1)));
            cx.set_cursor_logical(1, 1, false);
            assert!(cx.cursor().is_some());
            assert_eq!(cx.logical_cursor(), None);
        });
        for position in [
            Point::new(1, 1),
            Point::new(6, 1),
            Point::new(2, 0),
            Point::new(2, 3),
        ] {
            paint.set_cursor(position, true);
            paint.with_child(2, 1, LocalRect::new(0, 0, 3, 2), |cx| {
                assert_eq!(cx.logical_cursor(), None);
            });
        }
    }

    #[test]
    fn logical_cursor_checked_inverse_rejects_negative_overflow_and_empty_clip() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 10, 4));
        let mut frame = Frame::new(&mut buffer);
        let mut paint = PaintCx::new(&mut frame);
        paint.set_cursor(Point::new(1, 1), true);
        // Signed local paint regions can extend left/up of their origin. They
        // remain paintable, but are not unsigned logical cursor positions.
        paint.with_child(2, 2, LocalRect::new(-2, -2, 10, 4), |cx| {
            assert_eq!(cx.logical_cursor(), None);
        });
        paint.origin_y = i64::MIN;
        assert_eq!(paint.logical_cursor(), None);
        paint.origin_y = 0;
        paint.clip.width = 0;
        assert_eq!(paint.logical_cursor(), None);
    }

    #[test]
    fn logical_cursor_retains_nonzero_frame_origin_and_tiny_right_edge() {
        let mut buffer = Buffer::empty(Rect::new(5, 7, 1, 1));
        let mut frame = Frame::new(&mut buffer);
        let mut paint = PaintCx::new(&mut frame);
        paint.with_child(5, 7, LocalRect::new(0, 0, 1, 1), |cx| {
            cx.set_cursor_logical(1, 0, true);
            assert_eq!(cx.logical_cursor(), Some((1, 0)));
        });
        assert_eq!(paint.logical_cursor(), Some((6, 7)));
    }

    #[test]
    fn nested_translation_and_clipping_bound_cells() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 8, 3));
        let mut frame = Frame::new(&mut buffer);
        let mut paint = PaintCx::new(&mut frame);

        paint.with_child(-2, 1, LocalRect::new(0, 0, 6, 2), |paint| {
            paint.fill(
                LocalRect::new(0, 0, 6, 2),
                "x",
                Style::new().bg(Color::Blue),
            );
        });

        assert_eq!(frame.buffer().row_symbols(0).as_deref(), Some("        "));
        assert_eq!(frame.buffer().row_symbols(1).as_deref(), Some("xxxx    "));
        assert_eq!(frame.buffer().row_symbols(2).as_deref(), Some("xxxx    "));
    }

    #[test]
    fn logical_semantics_follow_nested_clips_and_omit_offscreen_regions() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 10, 5));
        let mut frame = Frame::new(&mut buffer);
        PaintCx::new(&mut frame).with_child(3, 1, LocalRect::new(0, 0, 4, 3), |cx| {
            cx.with_child(0, -70_000, LocalRect::new(0, 70_000, 4, 3), |cx| {
                cx.push_semantic_in(
                    LocalRect::new(-1, 69_999, 8, 3),
                    SemanticRegion::new("visible", Rect::default(), "status"),
                );
                cx.push_semantic_in(
                    LocalRect::new(0, 70_003, 4, 1),
                    SemanticRegion::new("hidden", Rect::default(), "status"),
                );
            });
        });
        let regions = frame.semantics().regions();
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].id, "visible");
        assert_eq!(regions[0].role, "status");
        assert_eq!(regions[0].area, Rect::new(3, 1, 4, 2));
    }

    #[test]
    fn line_is_viewported_at_left_clip() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 4, 1));
        let mut frame = Frame::new(&mut buffer);
        let mut paint = PaintCx::new(&mut frame);

        paint.with_child(-2, 0, LocalRect::new(0, 0, 6, 1), |paint| {
            paint.write_line(LocalRect::new(0, 0, 6, 1), &Line::from("abcdef"));
        });

        assert_eq!(frame.buffer().row_symbols(0).as_deref(), Some("cdef"));
    }

    #[test]
    fn focus_geometry_translates_and_clips_without_pointer_behavior() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 3, 1));
        let mut frame = Frame::new(&mut buffer);
        let mut paint = PaintCx::new(&mut frame);

        paint.with_child(-1, 0, LocalRect::new(0, 0, 4, 1), |paint| {
            paint.push_focus("focus", LocalRect::new(0, 0, 4, 1));
            paint.push_damage(LocalRect::new(0, 0, 4, 1));
        });

        let focus = &frame.hits().regions()[0];
        assert_eq!(focus.area, Rect::new(0, 0, 3, 1));
        assert!(focus.focusable);
        assert!(!focus.pointer_events);
        assert_eq!(
            frame.damage(crate::damage::DamagePolicy {
                max_regions: 64,
                max_area_percent: 101,
            }),
            crate::damage::Damage::Regions(vec![Rect::new(0, 0, 3, 1)])
        );
    }

    #[test]
    fn nested_negative_clips_bound_cursor_hits_and_wide_text() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 3, 1));
        let mut frame = Frame::new(&mut buffer);
        let mut paint = PaintCx::new(&mut frame);

        paint.with_child(-1, 0, LocalRect::new(0, 0, 5, 1), |paint| {
            paint.with_child(0, 0, LocalRect::new(1, 0, 3, 1), |paint| {
                paint.write_line(LocalRect::new(0, 0, 5, 1), &Line::from("界abc"));
                paint.set_cursor(Point::new(0, 0), true);
                paint.push_hit(HitRegion::new("part", Rect::new(0, 0, 5, 1)));
            });
        });

        assert_eq!(frame.buffer().row_symbols(0).as_deref(), Some("ab "));
        assert!(frame.cursor().is_none());
        assert_eq!(frame.hits().regions()[0].area, Rect::new(0, 0, 3, 1));
    }

    #[test]
    fn completely_offscreen_child_contributes_no_metadata() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 3, 1));
        let mut frame = Frame::new(&mut buffer);
        let mut paint = PaintCx::new(&mut frame);
        let placement = ImagePlacement {
            fit: crate::image::ImageFit::Stretch,
            allocation: None,
            key: ImageKey::new("offscreen"),
            payload: ImagePayload::Png {
                bytes: vec![].into(),
                width: 1,
                height: 1,
            },
            destination: Rect::new(0, 0, 1, 1),
            clip: Rect::new(0, 0, 1, 1),
            lifecycle: ImageLifecycle::Frame,
            z: 0,
        };

        paint.with_child(5, 0, LocalRect::new(0, 0, 1, 1), |paint| {
            paint.set_cursor(Point::new(0, 0), true);
            paint.push_focus("offscreen-focus", LocalRect::new(0, 0, 1, 1));
            paint.push_damage(LocalRect::new(0, 0, 1, 1));
            paint.push_hit(HitRegion::new("offscreen", Rect::new(0, 0, 1, 1)));
            paint.push_selection_scope(SelectionScope::new("offscreen", Rect::new(0, 0, 1, 1)));
            paint.push_semantic(SemanticRegion::new(
                "offscreen",
                Rect::new(0, 0, 1, 1),
                "button",
            ));
            paint.push_image(ImageContribution::Present(placement));
        });

        assert!(frame.cursor().is_none());
        assert_eq!(frame.hits().regions(), []);
        assert!(
            frame
                .damage(crate::damage::DamagePolicy::default())
                .is_none()
        );
        assert_eq!(frame.selection().scopes(), []);
        assert_eq!(frame.semantics().regions(), []);
        assert_eq!(frame.images(), []);
    }

    #[test]
    fn raster_coordinates_are_relative_to_area_and_none_preserves_cells() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 6, 2));
        let mut frame = Frame::new(&mut buffer);
        let mut visited = Vec::new();
        PaintCx::new(&mut frame).with_child(-2, 0, LocalRect::new(0, 0, 8, 2), |paint| {
            paint.rasterize(LocalRect::new(3, 1, 3, 1), |x, y| {
                visited.push((x, y));
                (x != 1).then(|| (x.to_string(), Style::new()))
            });
        });
        assert_eq!(visited, [(0, 0), (1, 0), (2, 0)]);
        assert_eq!(frame.buffer().row_symbols(0).as_deref(), Some("      "));
        assert_eq!(frame.buffer().row_symbols(1).as_deref(), Some(" 0 2  "));
    }

    /// Rasterizing characters writes exactly what rasterizing their strings writes, write
    /// tracking included.
    #[test]
    fn rasterized_chars_equal_rasterized_strings() {
        let glyph = |x: i32, y: i64| {
            let style = Style::new().fg(crate::style::Color::Indexed(u8::try_from(x).ok()?));
            let glyph = char::from_u32(0x2800 + u32::try_from(x * 7).ok()?)?;
            ((x + i32::try_from(y).ok()?) % 3 != 0).then_some((glyph, style))
        };
        let paint = |chars: bool| {
            let mut buffer = Buffer::empty(Rect::new(0, 0, 8, 3));
            let mut frame = Frame::new(&mut buffer);
            frame.track_writes();
            PaintCx::new(&mut frame).with_child(-1, 0, LocalRect::new(0, 0, 9, 3), |paint| {
                let area = LocalRect::new(2, 1, 6, 4);
                if chars {
                    paint.rasterize_chars(area, glyph);
                } else {
                    paint.rasterize(area, |x, y| {
                        glyph(x, y).map(|(glyph, style)| (glyph.to_string(), style))
                    });
                }
            });
            crate::snapshot::frame_snapshot(&frame)
        };
        assert_eq!(paint(true), paint(false));
    }

    #[test]
    fn child_size_clips_both_axes_before_painting() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 3, 2));
        let mut frame = Frame::new(&mut buffer);
        PaintCx::new(&mut frame).with_child_size(
            -40_000,
            -70_000,
            crate::component::LogicalSize::new(40_002, 70_001),
            |paint| {
                assert_eq!(paint.area(), LocalRect::new(40_000, 70_000, 2, 1));
                paint.rasterize(paint.area(), |_, _| Some(("x".into(), Style::new())));
            },
        );
        assert_eq!(frame.buffer().row_symbols(0).as_deref(), Some("xx "));
        assert_eq!(frame.buffer().row_symbols(1).as_deref(), Some("   "));
        PaintCx::new(&mut frame).with_child_size(
            -40_003,
            0,
            crate::component::LogicalSize::new(40_002, 1),
            |_| panic!("offscreen child painted"),
        );
    }

    #[test]
    fn bounded_rasterization_visits_only_visible_local_cells() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 3, 2));
        let mut frame = Frame::new(&mut buffer);
        let mut paint = PaintCx::new(&mut frame);
        let mut visited = Vec::new();

        paint.with_child(-1, 0, LocalRect::new(0, 0, 4, 2), |paint| {
            assert_eq!(
                paint.project_raster_rect(LocalRect::new(0, 0, 4, 2)),
                Some(Rect::new(0, 0, 3, 2))
            );
            paint.rasterize(LocalRect::new(0, 0, 4, 2), |x, y| {
                visited.push((x, y));
                Some((x.to_string(), Style::new()))
            });
        });

        assert_eq!(visited, [(1, 0), (2, 0), (3, 0), (1, 1), (2, 1), (3, 1)]);
        assert_eq!(frame.buffer().row_symbols(0).as_deref(), Some("123"));
        assert_eq!(frame.buffer().row_symbols(1).as_deref(), Some("123"));
    }

    #[test]
    fn selection_scope_is_clipped_but_partial_logical_fragments_are_omitted() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 4, 2));
        let mut frame = Frame::new(&mut buffer);
        let mut paint = PaintCx::new(&mut frame);

        paint.with_child(-1, 0, LocalRect::new(0, 0, 5, 2), |paint| {
            paint.push_selection_scope(SelectionScope::new("scope", Rect::new(0, 0, 5, 2)));
            paint.push_selection_fragment(SelectionFragment::new(
                "scope",
                "content",
                Rect::new(0, 0, 2, 1),
                0,
                0..2,
            ));
            paint.push_selection_fragment(SelectionFragment::new(
                "scope",
                "content",
                Rect::new(2, 0, 1, 1),
                1,
                2..3,
            ));
        });

        assert_eq!(frame.selection().scopes()[0].area, Rect::new(0, 0, 4, 2));
        assert_eq!(frame.selection().fragments().len(), 1);
        assert_eq!(frame.selection().fragments()[0].area, Rect::new(1, 0, 1, 1));
    }

    #[test]
    fn image_destination_translates_without_cropping_payload_geometry() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 4, 2));
        let mut frame = Frame::new(&mut buffer);
        let mut paint = PaintCx::new(&mut frame);

        paint.with_child(-1, 0, LocalRect::new(0, 0, 5, 2), |paint| {
            paint.push_image(ImageContribution::Present(ImagePlacement {
                fit: crate::image::ImageFit::Contain,
                allocation: None,
                key: ImageKey::new("image"),
                payload: ImagePayload::Png {
                    bytes: vec![1].into(),
                    width: 10,
                    height: 10,
                },
                destination: Rect::new(0, 0, 5, 2),
                clip: Rect::new(0, 0, 5, 2),
                lifecycle: ImageLifecycle::Frame,
                z: 0,
            }));
        });

        let ImageContribution::Present(placement) = &frame.images()[0] else {
            panic!("expected image placement");
        };
        assert_eq!(placement.destination, Rect::new(0, 0, 4, 2));
        assert_eq!(placement.clip, Rect::new(0, 0, 4, 2));
        assert_eq!(
            placement.allocation,
            Some(crate::image::ImageBounds {
                x: -1,
                y: 0,
                width: 5,
                height: 2
            })
        );
    }

    #[test]
    fn hit_regions_share_visual_translation_and_clip() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 5, 2));
        let mut frame = Frame::new(&mut buffer);
        let mut paint = PaintCx::new(&mut frame);

        paint.with_child(-1, 1, LocalRect::new(0, 0, 4, 1), |paint| {
            paint.push_hit(HitRegion::new("child", Rect::new(0, 0, 4, 1)));
        });

        assert_eq!(frame.hits().regions()[0].area, Rect::new(0, 1, 3, 1));
        assert!(frame.hits().regions()[0].contains(Point::new(2, 1)));
        assert!(!frame.hits().regions()[0].contains(Point::new(3, 1)));
    }

    /// Fills its whole layout with `#` and records the size it was given.
    struct Fill;

    impl Component for Fill {
        fn layout(&self, constraints: Constraints, _cx: &mut LayoutCx) -> LayoutNode {
            LayoutNode::leaf(
                LayoutId::new("fill"),
                constraints.constrain(LogicalSize::new(u64::MAX, u64::MAX)),
            )
        }

        fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
            let width = u16::try_from(layout.size.width).unwrap_or(u16::MAX);
            for row in 0..i64::try_from(layout.size.height).unwrap_or(0) {
                cx.write_line(
                    LocalRect::new(0, row, width, 1),
                    &Line::from("#".repeat(usize::from(width))),
                );
            }
        }
    }

    #[test]
    fn paint_component_fills_exactly_the_requested_local_area() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 6, 4));
        let mut frame = Frame::new(&mut buffer);
        let mut cx = PaintCx::new(&mut frame);
        cx.with_child(1, 1, LocalRect::new(0, 0, 5, 3), |cx| {
            cx.paint_component(&Fill, Rect::new(1, 0, 2, 2));
        });
        let rows: Vec<_> = (0..4)
            .map(|y| frame.buffer().row_symbols(y).unwrap_or_default())
            .collect();
        assert_eq!(rows, ["      ", "  ##  ", "  ##  ", "      "]);
    }

    #[test]
    fn paint_component_skips_empty_areas() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 3, 1));
        let mut frame = Frame::new(&mut buffer);
        PaintCx::new(&mut frame).paint_component(&Fill, Rect::new(0, 0, 0, 1));
        assert_eq!(frame.buffer().row_symbols(0).as_deref(), Some("   "));
    }

    fn sized(symbol: &str, width: u8) -> super::SizedCell<'_> {
        super::SizedCell {
            symbol,
            width,
            style: crate::style::Style::new().fg(crate::style::Color::Indexed(7)),
        }
    }

    #[test]
    fn replaced_cells_match_replacing_each_cell() {
        let area = Rect::new(0, 0, 8, 1);
        let mut rows = Buffer::empty(area);
        let mut each = Buffer::empty(area);
        let cells = [
            sized("a", 1),
            sized("\u{754c}", 2),
            sized("b", 1),
            sized("c", 1),
        ];
        {
            let mut frame = Frame::new(&mut rows);
            PaintCx::new(&mut frame).replace_cells(1, 0, cells);
        }
        {
            let mut frame = Frame::new(&mut each);
            let mut cx = PaintCx::new(&mut frame);
            let mut x = 1;
            for cell in cells {
                cx.replace_cell(x, 0, cell.symbol, cell.style);
                x += i32::from(cell.width);
            }
        }
        assert_eq!(rows, each);
    }

    #[test]
    fn replaced_cells_keep_the_callers_width() {
        // A grapheme measured wide by an emulator stays wide, even where Unicode width says one.
        let mut buffer = Buffer::empty(Rect::new(0, 0, 4, 1));
        {
            let mut frame = Frame::new(&mut buffer);
            PaintCx::new(&mut frame).replace_cells(
                0,
                0,
                [sized("\u{2764}\u{fe0f}", 2), sized("x", 1)],
            );
        }
        let cells = buffer.cells();
        assert_eq!(
            (cells.at(0).symbol.as_str(), cells.at(0).width()),
            ("\u{2764}\u{fe0f}", 2)
        );
        assert!(cells.at(1).is_wide_continuation());
        assert_eq!(cells.at(2).symbol, "x");
    }

    #[test]
    fn replaced_cells_blank_the_visible_half_of_a_clipped_wide_grapheme() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 6, 1));
        {
            let mut frame = Frame::new(&mut buffer);
            let mut cx = PaintCx::new(&mut frame);
            cx.with_child(1, 0, LocalRect::new(0, 0, 3, 1), |cx| {
                cx.replace_cells(
                    -1,
                    0,
                    [sized("\u{754c}", 2), sized("a", 1), sized("\u{754c}", 2)],
                );
            });
        }
        let symbols: Vec<&str> = buffer
            .cells()
            .iter()
            .map(|cell| cell.symbol.as_str())
            .collect();
        assert_eq!(symbols, [" ", " ", "a", " ", " ", " "]);
        assert_eq!(
            buffer.cells().at(1).style.fg,
            Some(crate::style::Color::Indexed(7))
        );
        assert_eq!(
            buffer.cells().at(3).style.fg,
            Some(crate::style::Color::Indexed(7))
        );
    }

    #[test]
    fn replaced_cells_stop_at_the_clip() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 6, 1));
        {
            let mut frame = Frame::new(&mut buffer);
            let mut cx = PaintCx::new(&mut frame);
            cx.with_child(0, 0, LocalRect::new(1, 0, 3, 1), |cx| {
                cx.replace_cells(
                    0,
                    0,
                    "abcdef"
                        .split("")
                        .filter(|s| !s.is_empty())
                        .map(|s| sized(s, 1)),
                );
            });
        }
        let symbols: Vec<&str> = buffer
            .cells()
            .iter()
            .map(|cell| cell.symbol.as_str())
            .collect();
        assert_eq!(symbols, [" ", "b", "c", "d", " ", " "]);
    }
}
