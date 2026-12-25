//! Recording pictures from a painting context and drawing them into one.

use std::collections::BTreeMap;

use super::{LocalRect, PaintCx, SizedCell, translate_and_clip};
use crate::component::Component;
use crate::geometry::{Point, Rect, Size};
use crate::link::LinkKey;
use crate::picture::{
    CoverRun, Coverage, Effect, Op, OpContext, Picture, PictureError, PictureRecording,
    PictureReplay, PictureReplayError, ReplayPath,
};
use crate::projection::Projection;
use crate::style::Style;
use crate::text::Line;

/// Which replay paths a draw may take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Cells when exact, operations otherwise.
    Auto,
    /// Operations.
    Operations,
    /// Cells when exact, nothing otherwise.
    CellsOnly,
}

/// Link keys a frame's table refused, mapped to what it gave instead (nothing).
type LinkRemap = BTreeMap<LinkKey, Option<LinkKey>>;

impl<'buffer> PaintCx<'_, 'buffer> {
    /// A recording of a paint clipped to the local rectangle `bounds`, carrying this context's
    /// presentation clock, inherited style and picture capabilities, so the picture paints as it
    /// would here.
    #[must_use]
    pub const fn picture_recording(&self, bounds: Rect) -> PictureRecording {
        PictureRecording::new(bounds)
            .clock(self.frame.clock())
            .inherited_style(self.inherited_style)
            .picture_capabilities(self.frame.picture_capabilities())
    }

    /// Record `paint` (in local coordinates, clipped to `bounds`) into a picture, with this
    /// context's clock and inherited style and the default budget. Nothing is painted here; draw
    /// the picture with [`Self::draw_picture`].
    ///
    /// # Errors
    /// Returns a [`PictureError`] when the recording does not fit the default budget.
    pub fn record_picture(
        &self,
        bounds: Rect,
        paint: impl FnOnce(&mut PaintCx<'_, '_>),
    ) -> Result<Picture, PictureError> {
        self.picture_recording(bounds).record(paint)
    }

    /// Record `component`, laid out to exactly `size`, into a picture, as
    /// [`Self::paint_component`] would paint it at the origin.
    ///
    /// # Errors
    /// Returns a [`PictureError`] when the recording does not fit the default budget.
    pub fn record_component(
        &self,
        component: &(impl Component + ?Sized),
        size: Size,
    ) -> Result<Picture, PictureError> {
        self.picture_recording(Rect::new(0, 0, size.width, size.height))
            .record_component(component)
    }

    /// Draw `picture` with its local origin at local `(x, y)`, clipped by this context's clip:
    /// exactly what painting it there with [`Self::with_child`] (clipped to its bounds) would
    /// have produced. See [`crate::picture`] for the two replay paths.
    pub fn draw_picture(&mut self, picture: &Picture, x: i32, y: i64) -> ReplayPath {
        self.draw_picture_with(picture, x, y, PictureReplay::Auto)
    }

    /// Draw `picture` through `projection`, which maps its local coordinates to this context's:
    /// [`Self::draw_picture_resampled`] with the default [`crate::resample::ResampleOptions`].
    /// Integer translations replay exactly; every other projection resamples the picture's cells
    /// ([`ReplayPath::Resampled`]).
    ///
    /// # Errors
    /// [`PictureReplayError::OutOfRange`] for an integer translation outside this context's
    /// coordinates.
    pub fn draw_picture_projected(
        &mut self,
        picture: &Picture,
        projection: &Projection,
    ) -> Result<ReplayPath, PictureReplayError> {
        self.draw_picture_resampled(
            picture,
            projection,
            crate::resample::ResampleOptions::DEFAULT,
        )
        .map(|draw| draw.path)
    }

    /// [`Self::draw_picture`], choosing the replay path with `replay`.
    pub fn draw_picture_with(
        &mut self,
        picture: &Picture,
        x: i32,
        y: i64,
        replay: PictureReplay,
    ) -> ReplayPath {
        let mode = match replay {
            PictureReplay::Auto => Mode::Auto,
            PictureReplay::Operations => Mode::Operations,
        };
        self.draw_picture_in(picture, x, y, mode)
            .unwrap_or(ReplayPath::Clipped)
    }

    /// Draw a picture through its cells only (one recorded with
    /// [`PictureRecording::cells_only`]), exactly as [`Self::draw_picture`] would: `None`, with
    /// nothing drawn, when the cells path would not be exact here or this frame records a
    /// picture (which would record this one as itself, operations and all); the caller then
    /// paints the subtree itself.
    pub(crate) fn draw_picture_cells(
        &mut self,
        picture: &Picture,
        x: i32,
        y: i64,
    ) -> Option<ReplayPath> {
        if self.frame.is_recording() {
            if !self.records_cells_only() {
                return None;
            }
            return self.draw_picture_flattened(picture, x, y);
        }
        self.draw_picture_in(picture, x, y, Mode::CellsOnly)
    }

    /// [`Self::draw_picture_cells`] inside a cells-only recording (a picture cache recording a
    /// component through the frame, one of whose children is drawn from its own picture): the
    /// child's cells and coverage become the recording's, and its metadata operations (with its
    /// link registrations and occlusions) are recorded as the recording's own as they are
    /// replayed, so the recording holds no nested picture and stays replayable through its
    /// cells.
    fn draw_picture_flattened(&mut self, picture: &Picture, x: i32, y: i64) -> Option<ReplayPath> {
        let origin_x = self.origin_x.saturating_add(x);
        let origin_y = self.origin_y.saturating_add(y);
        let requested = translate_and_clip(
            origin_x,
            origin_y,
            LocalRect::terminal(picture.bounds()),
            self.frame.area(),
        );
        let clip = self.clip.intersection(requested);
        if clip.is_empty() {
            return Some(ReplayPath::Clipped);
        }
        let mut cx = PaintCx {
            frame: self.frame,
            origin_x,
            origin_y,
            clip,
            inherited_style: self.inherited_style,
        };
        if !cx.cells_replayable(picture) {
            return None;
        }
        cx.note_flattened_native_unders(picture);
        cx.replay_cells(picture);
        if picture.inner().reads_clip {
            // The child's paint read its clip; the recording holding it now depends on it too.
            self.frame.note_read(crate::frame::READ_CLIP);
        }
        if let Some(recorder) = self.frame.recorder_mut() {
            recorder.cover_flattened(picture, (i64::from(origin_x), origin_y), clip);
        }
        Some(ReplayPath::Cells)
    }

    fn draw_picture_in(
        &mut self,
        picture: &Picture,
        x: i32,
        y: i64,
        mode: Mode,
    ) -> Option<ReplayPath> {
        let origin_x = self.origin_x.saturating_add(x);
        let origin_y = self.origin_y.saturating_add(y);
        let requested = translate_and_clip(
            origin_x,
            origin_y,
            LocalRect::terminal(picture.bounds()),
            self.frame.area(),
        );
        let clip = self.clip.intersection(requested);
        if clip.is_empty() {
            return Some(ReplayPath::Clipped);
        }
        let mut cx = PaintCx {
            frame: self.frame,
            origin_x,
            origin_y,
            clip,
            inherited_style: self.inherited_style,
        };
        let cells = mode != Mode::Operations && cx.cells_replayable(picture);
        if !cells && (mode == Mode::CellsOnly || picture.inner().cells_only) {
            debug_assert!(
                mode == Mode::CellsOnly,
                "a cells-only picture is drawn only with draw_picture_cells"
            );
            return None;
        }
        // Recorded as itself: what the replay paints is part of this one operation.
        let recording = self.frame.is_recording();
        let context = self.op_context();
        if recording && let Some(recorder) = self.frame.recorder_mut() {
            recorder.begin();
            recorder.suppress();
        }
        let mut cx = PaintCx {
            frame: self.frame,
            origin_x,
            origin_y,
            clip,
            inherited_style: self.inherited_style,
        };
        let path = if cells {
            cx.replay_cells(picture);
            ReplayPath::Cells
        } else {
            cx.replay_operations(picture, false);
            ReplayPath::Operations
        };
        if recording && let Some(recorder) = self.frame.recorder_mut() {
            recorder.resume();
            recorder.end();
            recorder.cover_picture(picture, (i64::from(origin_x), origin_y), clip);
            let mark = recorder.text_len();
            recorder.push(
                context,
                Op::DrawPicture {
                    picture: picture.clone(),
                    x,
                    y,
                },
                Effect::None,
                mark,
            );
        }
        Some(path)
    }

    /// The context `context` (an operation's, relative to the picture) is in a picture drawn by
    /// this one, or `None` when it is clipped away (its operations never ran there).
    fn operation_cx(&mut self, context: &OpContext) -> Option<PaintCx<'_, 'buffer>> {
        let requested = translate_and_clip(
            self.origin_x,
            self.origin_y,
            LocalRect::terminal(context.clip),
            self.frame.area(),
        );
        let clip = self.clip.intersection(requested);
        if clip.is_empty() {
            return None;
        }
        Some(PaintCx {
            frame: self.frame,
            origin_x: self.origin_x.saturating_add(context.origin_x),
            origin_y: self.origin_y.saturating_add(context.origin_y),
            clip,
            inherited_style: context.inherited,
        })
    }

    /// Whether copying `picture`'s cells into this context (its origin and clip are the
    /// picture's) is exactly what its operations would paint. Registers its links when it is.
    fn cells_replayable(&mut self, picture: &Picture) -> bool {
        let inner = picture.inner();
        if inner.blocker.is_some() || self.frame.reports_changes_only() {
            return false;
        }
        if let Some(underlay) = &inner.underlay {
            // Its drawn-over and restyled cells are what it painted over these cells only.
            let buffer = self.frame.buffer();
            let (origin_x, origin_y) = (i64::from(self.origin_x), self.origin_y);
            for (y, run) in visible_runs(picture, self.clip, self.origin_x, self.origin_y) {
                if !matches!(run.coverage, Coverage::Overlay | Coverage::Restyle) {
                    continue;
                }
                let local = Point::new(
                    u16::try_from(i64::from(run.start) - origin_x).unwrap_or(0),
                    u16::try_from(i64::from(y) - origin_y).unwrap_or(0),
                );
                if !buffer.same_run_at(
                    Point::new(run.start, y),
                    underlay,
                    local,
                    run.end - run.start,
                ) {
                    return false;
                }
            }
        } else if inner.has_overlay {
            // Cells drawn over take the style under them: a wide grapheme there would be
            // repaired in an order only the operations know.
            let buffer = self.frame.buffer();
            for (y, run) in visible_runs(picture, self.clip, self.origin_x, self.origin_y) {
                if matches!(run.coverage, Coverage::Overlay | Coverage::Restyle)
                    && (run.start..run.end).any(|x| {
                        buffer
                            .raw(Point::new(x, y))
                            .is_some_and(|cell| !cell.is_narrow())
                    })
                {
                    return false;
                }
            }
        }
        if self.frame.picture_capabilities()
            != crate::native_picture::PictureCapabilities::CELLS_ONLY
            && (inner.native_over_own || self.native_unders_overlap(picture))
        {
            // The cells path captures every native draw's underlay before copying the cells;
            // a draw over the picture's own cells (a backdrop it filled, or an earlier draw's
            // fallback) needs the operations' order.
            return false;
        }
        if inner.has_links {
            // The cells name the keys the recording frame gave; this frame must give the same.
            let mut same = true;
            for &index in &inner.metadata_ops {
                let recorded = &inner.ops[index as usize];
                let Op::Link { uri, id, key } = &recorded.op else {
                    continue;
                };
                let context = &inner.contexts[recorded.context as usize];
                if let Some(mut cx) = self.operation_cx(context) {
                    let (uri, id) = (uri.get(&inner.text), id.map(|id| id.get(&inner.text)));
                    let given = cx.frame.link(uri, id);
                    same &= given == *key;
                    if cx.frame.is_recording() {
                        // Drawn into a recording: the registration is the recording's own.
                        cx.record_op(
                            Effect::None,
                            None,
                            |recorder| Op::Link {
                                uri: recorder.intern(uri),
                                id: id.map(|id| recorder.intern(id)),
                                key: given,
                            },
                            |_| {},
                        );
                    }
                }
            }
            if !same {
                return false;
            }
        }
        true
    }

    /// Before `picture` is flattened into this cells-only recording: its native draws capture
    /// cells here that the recording may have written already (see
    /// `Recorder::native_under`).
    fn note_flattened_native_unders(&mut self, picture: &Picture) {
        let inner = picture.inner();
        let mut areas = Vec::new();
        for &index in &inner.metadata_ops {
            let recorded = &inner.ops[index as usize];
            let Op::NativeUnder(at) = recorded.op else {
                continue;
            };
            let context = &inner.contexts[recorded.context as usize];
            if let Some(cx) = self.operation_cx(context) {
                areas.push(
                    translate_and_clip(cx.origin_x, cx.origin_y, at, cx.frame.area())
                        .intersection(cx.clip),
                );
            }
        }
        if let Some(recorder) = self.frame.recorder_mut() {
            if inner.native_over_own {
                recorder.native_over_own();
            }
            for area in areas {
                recorder.native_under(area);
            }
        }
    }

    /// Whether two of `picture`'s native draws capture overlapping cells here.
    fn native_unders_overlap(&self, picture: &Picture) -> bool {
        let inner = picture.inner();
        let mut areas: Vec<Rect> = Vec::new();
        for &index in &inner.metadata_ops {
            let recorded = &inner.ops[index as usize];
            let Op::NativeUnder(at) = recorded.op else {
                continue;
            };
            let context = &inner.contexts[recorded.context as usize];
            let area = translate_and_clip(
                self.origin_x.saturating_add(context.origin_x),
                self.origin_y.saturating_add(context.origin_y),
                at,
                self.frame.area(),
            );
            if area.is_empty() {
                continue;
            }
            if areas
                .iter()
                .any(|other| !other.intersection(area).is_empty())
            {
                return true;
            }
            areas.push(area);
        }
        false
    }

    /// Copy `picture`'s cells in (see [`Self::cells_replayable`]), report its writes, and replay
    /// its metadata operations.
    fn replay_cells(&mut self, picture: &Picture) {
        let inner = picture.inner();
        let clip = self.clip;
        let (origin_x, origin_y) = (i64::from(self.origin_x), self.origin_y);
        let local = |x: u16, y: u16| {
            Point::new(
                u16::try_from(i64::from(x) - origin_x).unwrap_or(0),
                u16::try_from(i64::from(y) - origin_y).unwrap_or(0),
            )
        };
        if self.frame.picture_capabilities()
            != crate::native_picture::PictureCapabilities::CELLS_ONLY
        {
            // Native draws capture the cells under them before their fallback replaces them:
            // the copy writes every cell at once, so capture first, in order.
            for &index in &inner.metadata_ops {
                let recorded = &inner.ops[index as usize];
                if let Op::NativeUnder(at) = recorded.op {
                    let context = &inner.contexts[recorded.context as usize];
                    if let Some(mut cx) = self.operation_cx(context) {
                        cx.capture_native_under(at);
                    }
                }
            }
        }
        let buffer = self.frame.buffer_for_write();
        for (y, run) in visible_runs(picture, clip, self.origin_x, self.origin_y) {
            let from = local(run.start, y);
            match run.coverage {
                Coverage::Opaque => {
                    buffer.paste_run(
                        &inner.raster,
                        from,
                        Point::new(run.start, y),
                        run.end - run.start,
                    );
                }
                // Recorded over cells that were not blank (and checked to be the same cells
                // here): the cells it painted there, copied.
                Coverage::Overlay | Coverage::Restyle if inner.underlay.is_some() => {
                    buffer.paste_run(
                        &inner.raster,
                        from,
                        Point::new(run.start, y),
                        run.end - run.start,
                    );
                }
                Coverage::Overlay => {
                    for x in run.start..run.end {
                        if let Some(cell) = inner.raster.get(local(x, y)) {
                            buffer.overlay_cell(Point::new(x, y), cell.symbol.as_str(), cell.style);
                        }
                    }
                }
                Coverage::Restyle => {
                    for x in run.start..run.end {
                        if let Some(cell) = inner.raster.get(local(x, y)) {
                            let patch = cell.style;
                            buffer.restyle(Rect::new(x, y, 1, 1), |style| style.patch(patch));
                        }
                    }
                }
                Coverage::Transparent | Coverage::Dependent => {}
            }
        }
        // The writes, as the operations reported them.
        for y in clip.y..clip.bottom() {
            let row = usize::try_from(i64::from(y) - origin_y - i64::from(inner.bounds.y))
                .unwrap_or(usize::MAX);
            let Some(range) = inner.noted_rows.get(row).zip(inner.noted_rows.get(row + 1)) else {
                continue;
            };
            for &(start, end) in &inner.noted_runs[*range.0 as usize..*range.1 as usize] {
                let start = (origin_x + i64::from(start)).max(i64::from(clip.x));
                let end = (origin_x + i64::from(end)).min(i64::from(clip.right()));
                if start < end {
                    let start = u16::try_from(start).unwrap_or(0);
                    let end = u16::try_from(end).unwrap_or(0);
                    self.frame.wrote(Rect::new(start, y, end - start, 1));
                }
            }
        }
        self.replay_operations(picture, true);
    }

    /// Issue `picture`'s operations again, in order, each in its context; with `metadata_only`,
    /// only those the cells path does not cover (its links are registered already).
    fn replay_operations(&mut self, picture: &Picture, metadata_only: bool) {
        let inner = picture.inner();
        let mut remap = LinkRemap::new();
        let mut issue = |cx: &mut Self, index: usize| {
            let recorded = &inner.ops[index];
            if metadata_only && matches!(recorded.op, Op::Link { .. }) {
                return;
            }
            let context = &inner.contexts[recorded.context as usize];
            if let Some(mut cx) = cx.operation_cx(context) {
                cx.issue(&recorded.op, &inner.text, &mut remap, metadata_only);
            }
        };
        if metadata_only {
            for &index in &inner.metadata_ops {
                issue(self, index as usize);
            }
        } else {
            for index in 0..inner.ops.len() {
                issue(self, index);
            }
        }
    }

    /// Issue one recorded operation in this context.
    #[allow(clippy::too_many_lines)] // One arm per recorded operation, each a call.
    fn issue(&mut self, op: &Op, text: &str, remap: &mut LinkRemap, metadata_only: bool) {
        let style = |style: &Style| remap_link(*style, remap);
        match op {
            Op::SetCell {
                x,
                y,
                symbol,
                style: cell,
            } => self.set_cell(*x, *y, symbol.get(text), style(cell)),
            Op::ReplaceCell {
                x,
                y,
                symbol,
                style: cell,
            } => self.replace_cell(*x, *y, symbol.get(text), style(cell)),
            Op::ReplaceCells { x, y, cells } => self.replace_cells(
                *x,
                *y,
                cells.iter().map(|cell| SizedCell {
                    symbol: cell.symbol.get(text),
                    width: cell.width,
                    style: style(&cell.style),
                }),
            ),
            Op::ReplaceAsciiRun {
                x,
                y,
                bytes,
                style: run,
            } => self.replace_ascii_run(*x, *y, bytes.get(text).as_bytes(), style(run)),
            Op::ReplaceBlanks {
                x,
                y,
                width,
                style: blanks,
            } => self.replace_blanks(*x, *y, *width, style(blanks)),
            Op::Restyle { area, style: patch } => self.restyle(*area, style(patch)),
            Op::Blend { area, blend } => self.blend(*area, *blend),
            Op::WriteSymbols {
                x,
                y,
                text: symbols,
            } => {
                self.write_symbols(*x, *y, symbols.get(text));
            }
            Op::Fill {
                area,
                symbol,
                style: fill,
            } => self.fill(*area, symbol.get(text), style(fill)),
            Op::WriteLine { area, line } => {
                if remap.is_empty() {
                    self.write_line(*area, line);
                } else {
                    self.write_line(*area, &remap_line(line, remap));
                }
            }
            Op::WriteLineWithFallback {
                area,
                line,
                style: fallback,
            } => {
                if remap.is_empty() {
                    self.write_line_with_fallback_style(*area, line, style(fallback));
                } else {
                    self.write_line_with_fallback_style(
                        *area,
                        &remap_line(line, remap),
                        style(fallback),
                    );
                }
            }
            Op::SetCursor { position, visible } => self.set_cursor(*position, *visible),
            Op::SetCursorLogical { x, y, visible } => self.set_cursor_logical(*x, *y, *visible),
            Op::HideCursor => self.hide_cursor(),
            Op::SetCursorStyle(style) => self.set_cursor_style(*style),
            Op::SetFocusScope(scope) => self.set_focus_scope(scope.clone()),
            Op::DeclareMetadataAvailability {
                area,
                selection,
                semantics,
            } => self.declare_metadata_availability(*area, *selection, *semantics),
            Op::Occlude(area) => {
                if metadata_only {
                    let occlude = |cx: &mut Self| {
                        if let Some(projected) = cx.project_rect(*area) {
                            cx.frame.occlude_metadata(projected);
                        }
                    };
                    if self.frame.is_recording() {
                        // Its cells are in the copy; the recording keeps its metadata half.
                        self.record_op(Effect::None, None, |_| Op::Occlude(*area), occlude);
                    } else {
                        occlude(self);
                    }
                } else {
                    self.occlude(*area);
                }
            }
            Op::OccludeImages(area) => self.occlude_images(*area),
            Op::DeclareImages => self.declare_images(),
            Op::PushDamage(area) => self.push_damage(*area),
            Op::HintScroll { area, rows } => self.hint_scroll(*area, *rows),
            Op::MoveCells { area, rows } => self.move_cells(*area, *rows),
            Op::CopyCells { source, y, columns } => self.copy_cells(source, *y, columns.clone()),
            Op::PaintSelectionHighlights {
                highlights,
                style: highlight,
            } => self.paint_selection_highlights(highlights, style(highlight)),
            Op::PushHit(region) => self.push_hit(region.as_ref().clone()),
            Op::PushFocus { id, area } => self.push_focus(id.clone(), *area),
            Op::Link { uri, id, key } => {
                let given = self.link(uri.get(text), id.map(|id| id.get(text)));
                if let Some(key) = key
                    && given != Some(*key)
                {
                    remap.insert(*key, given);
                }
            }
            Op::PushSemanticIn { area, region } => {
                self.push_semantic_in(*area, region.as_ref().clone());
            }
            Op::PushSelectionScope(scope) => self.push_selection_scope(scope.as_ref().clone()),
            Op::PushSelectionFragment(fragment) => {
                self.push_selection_fragment(fragment.as_ref().clone());
            }
            Op::PushSelectionTextRun(run) => self.push_selection_text_run(run.as_ref().clone()),
            Op::PushImage(image) => self.push_image(image.as_ref().clone()),
            Op::PushGpuLayer(layer) => self.push_gpu_layer(layer.as_ref().clone()),
            Op::DrawPicture { picture, x, y } => {
                self.draw_picture(picture, *x, *y);
            }
            Op::NativePicture(native) => self.native_picture(native.as_ref().clone()),
            Op::NativeUnder(at) => {
                if !metadata_only {
                    self.native_under(*at);
                } else if self.frame.is_recording() {
                    // Captured before the copied cells (`replay_cells`); the recording keeps
                    // the operation.
                    self.record_op(Effect::None, None, |_| Op::NativeUnder(*at), |_| {});
                }
            }
        }
    }
}

/// The coverage runs of `picture`, drawn with its local origin at `(origin_x, origin_y)`, inside
/// `clip` (which lies inside its bounds there), in frame columns.
fn visible_runs(
    picture: &Picture,
    clip: Rect,
    origin_x: i32,
    origin_y: i64,
) -> impl Iterator<Item = (u16, CoverRun)> + '_ {
    let inner = picture.inner();
    let origin_x = i64::from(origin_x);
    (clip.y..clip.bottom()).flat_map(move |y| {
        let row = usize::try_from(i64::from(y) - origin_y - i64::from(inner.bounds.y)).unwrap_or(0);
        let runs = inner
            .cover_rows
            .get(row)
            .zip(inner.cover_rows.get(row + 1))
            .map_or(&[][..], |(start, end)| {
                &inner.cover_runs[*start as usize..*end as usize]
            });
        runs.iter().filter_map(move |run| {
            let start = (origin_x + i64::from(run.start)).max(i64::from(clip.x));
            let end = (origin_x + i64::from(run.end)).min(i64::from(clip.right()));
            (start < end).then(|| {
                (
                    y,
                    CoverRun {
                        start: u16::try_from(start).unwrap_or(0),
                        end: u16::try_from(end).unwrap_or(0),
                        coverage: run.coverage,
                    },
                )
            })
        })
    })
}

/// `style` naming the link the frame gave for the key it names.
fn remap_link(mut style: Style, remap: &LinkRemap) -> Style {
    if let Some(key) = style.link
        && let Some(given) = remap.get(&key)
    {
        style.link = *given;
    }
    style
}

fn remap_line(line: &Line, remap: &LinkRemap) -> Line {
    let mut line = line.clone();
    for span in &mut line.spans {
        span.style = remap_link(span.style, remap);
    }
    line
}
