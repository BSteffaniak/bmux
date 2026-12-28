//! Reconstructible native damage relative to the last successfully displayed snapshot.
use crate::{gpu::Shift, grid::Grid};
use bmux_tui::{buffer::Buffer, geometry::Rect, presentation::PreparedPresentation};

const MAX_REGIONS: usize = 4096;

/// What turns the retained composition into the next frame: bands of it moved first, then the
/// regions drawn.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Plan {
    pub shifts: Vec<Shift>,
    pub regions: Vec<[f32; 4]>,
}

impl Plan {
    fn repaint(screen: [f32; 4]) -> Self {
        Self {
            shifts: Vec::new(),
            regions: vec![screen],
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct DamageTracker {
    generation: u64,
    previous: Option<std::sync::Arc<PreparedPresentation>>,
    /// Pixels to repaint next time whatever changed (the cursor, drawn differently,
    /// and images that came in).
    forced: Vec<[f32; 4]>,
}
impl DamageTracker {
    pub fn invalidate(&mut self) {
        self.previous = None;
        self.forced.clear();
    }
    pub fn committed(&mut self, prepared: std::sync::Arc<PreparedPresentation>) -> u64 {
        self.generation = self.generation.saturating_add(1);
        self.previous = Some(prepared);
        self.forced.clear();
        self.generation
    }

    /// Repaint `cells` of the window on the next present: what they show came in late.
    pub fn force_cells(&mut self, cells: Rect, cell: [f32; 2]) {
        self.forced.push(pixels(cells, cell));
    }

    /// Repaint the cursor of the output last shown on the next present: it is drawn
    /// differently now (blinking, focus). A cursor inside a retained local grid repaints
    /// everything.
    pub fn force_cursor(&mut self, cell: [f32; 2]) {
        let Some(previous) = &self.previous else {
            return;
        };
        if !previous.grid_fragments().is_empty() {
            self.invalidate();
            return;
        }
        if let Some(cursor) = previous.cursor() {
            // Two cells: a cursor on a wide character covers both.
            self.forced.push([
                f32::from(cursor.position.x) * cell[0],
                f32::from(cursor.position.y) * cell[1],
                cell[0] * 2.0,
                cell[1],
            ]);
        }
    }

    /// Complete snapshots may skip producer revisions. Never apply their deltas to an
    /// unrelated baseline: compare with actual successful output, including fragments. What
    /// the producer reports as moved is only where to look: a row is moved when moving it
    /// leaves less to draw than drawing over it, and what still differs is drawn.
    /// `moves` is whether bands can be moved at all.
    pub fn plan(
        &self,
        next: &PreparedPresentation,
        cell: [f32; 2],
        screen: [f32; 4],
        moves: bool,
    ) -> Plan {
        let Some(old) = &self.previous else {
            return Plan::repaint(screen);
        };
        if old.buffer().area() != next.buffer().area()
            || old.grid_fragments().len() != next.grid_fragments().len()
        {
            return Plan::repaint(screen);
        }
        let mut regions = Vec::new();
        let bands = if moves {
            moved_bands(old, next, cell, screen)
        } else {
            Vec::new()
        };
        buffer_damage(
            old.buffer(),
            next.buffer(),
            Grid::window(cell),
            screen,
            &bands,
            &mut regions,
        );
        for (old, next) in old.grid_fragments().iter().zip(next.grid_fragments()) {
            if old.id() != next.id()
                || old.transform() != next.transform()
                || old.visible_clips() != next.visible_clips()
                || old.buffer().area() != next.buffer().area()
                || old.overlays().len() != next.overlays().len()
            {
                return Plan::repaint(screen);
            }
            let origin = next.transform().origin();
            let origin = [f32::from(origin.x) * cell[0], f32::from(origin.y) * cell[1]];
            let scaled = cell.map(|v| v * next.transform().scale() as f32);
            for clip in next.visible_clips() {
                let clip = pixels(*clip, cell);
                buffer_damage(
                    old.buffer(),
                    next.buffer(),
                    Grid {
                        origin,
                        cell: scaled,
                    },
                    clip,
                    &[],
                    &mut regions,
                );
                for (a, b) in old.overlays().iter().zip(next.overlays()) {
                    if a.clip() != b.clip()
                        || a.paint_background() != b.paint_background()
                        || a.buffer().area() != b.buffer().area()
                    {
                        return Plan::repaint(screen);
                    }
                    if let Some(clip) = intersection(clip, pixels(b.clip(), cell)) {
                        buffer_damage(
                            a.buffer(),
                            b.buffer(),
                            Grid::window(cell),
                            clip,
                            &[],
                            &mut regions,
                        );
                    }
                }
                if old.images() != next.images() {
                    // Images both show, but with others on top.
                    let both = |shown: &[std::sync::Arc<bmux_tui::image::ImagePlacement>],
                                other: &[std::sync::Arc<bmux_tui::image::ImagePlacement>]| {
                        let mut keys = shown.iter().map(|image| image.key.clone()).collect::<Vec<_>>();
                        keys.retain(|key| other.iter().any(|image| image.key == *key));
                        keys
                    };
                    let restacked = both(old.images(), next.images())
                        .into_iter()
                        .zip(both(next.images(), old.images()))
                        .filter_map(|(old, next)| (old != next).then_some(next))
                        .collect::<Vec<_>>();
                    for image in old.images().iter().chain(next.images()) {
                        let a = old.images().iter().find(|a| a.key == image.key);
                        let b = next.images().iter().find(|b| b.key == image.key);
                        if a != b || restacked.contains(&image.key) {
                            let rect = image.clip.intersection(image.destination);
                            let mut rect = pixels(rect, scaled);
                            rect[0] += origin[0];
                            rect[1] += origin[1];
                            if let Some(rect) = intersection(rect, clip) {
                                regions.push(rect);
                            }
                        }
                    }
                }
                if old.cursor() != next.cursor() {
                    for cursor in [old.cursor(), next.cursor()]
                        .into_iter()
                        .flatten()
                        .filter(|c| c.visible)
                    {
                        let rect = [
                            origin[0] + f32::from(cursor.position.x) * scaled[0],
                            origin[1] + f32::from(cursor.position.y) * scaled[1],
                            // Two cells: a cursor on a wide character covers both.
                            scaled[0] * 2.0,
                            scaled[1],
                        ];
                        if let Some(rect) = intersection(rect, clip) {
                            regions.push(rect);
                        }
                    }
                }
            }
        }
        if old.image_scene() != next.image_scene() {
            for image in old
                .image_scene()
                .placements()
                .chain(next.image_scene().placements())
            {
                if old.image_scene().get(&image.key) != next.image_scene().get(&image.key) {
                    regions.push(pixels(image.clip.intersection(image.destination), cell));
                }
            }
            // The same images, but others on top.
            for image in next.image_scene().restacked(old.image_scene()) {
                regions.push(pixels(image.clip.intersection(image.destination), cell));
            }
        }
        if old.cursor() != next.cursor() {
            for cursor in [old.cursor(), next.cursor()]
                .into_iter()
                .flatten()
                .filter(|c| c.visible)
            {
                regions.push([
                    f32::from(cursor.position.x) * cell[0],
                    f32::from(cursor.position.y) * cell[1],
                    // Two cells: a cursor on a wide character covers both.
                    cell[0] * 2.0,
                    cell[1],
                ]);
            }
        }
        // A band took the cursor drawn in it along, and may cover the next one's cell.
        let area = next.buffer().area();
        for band in &bands {
            for (cursor, moved) in [(old.cursor(), true), (next.cursor(), false)] {
                let Some(at) = cursor.filter(|c| c.visible).map(|c| c.position) else {
                    continue;
                };
                for (row, &from) in band.sources.iter().enumerate() {
                    let shown = usize::from(area.y) + if moved { from } else { row };
                    if from != row
                        && shown == usize::from(at.y)
                        && at.x >= area.x
                        && band.columns.contains(&usize::from(at.x - area.x))
                    {
                        regions.push([
                            f32::from(at.x) * cell[0],
                            (f32::from(area.y) + row as f32) * cell[1],
                            // Two cells: a cursor on a wide character covers both.
                            cell[0] * 2.0,
                            cell[1],
                        ]);
                    }
                }
            }
        }
        // A frame after native draws repaints what changed draws covered (moved, removed,
        // added, newly hidden); an unchanged draw is redrawn only inside other damage.
        regions.extend(crate::native::damage(
            old.native_pictures(),
            next.native_pictures(),
            cell,
        ));
        regions.extend(crate::layers::damage(
            old.gpu_layers(),
            next.gpu_layers(),
            cell,
        ));
        regions.extend_from_slice(&self.forced);
        if regions.len() > MAX_REGIONS {
            return Plan::repaint(screen);
        }
        Plan {
            shifts: shifts(&bands, area, Grid::window(cell), screen),
            regions: disjoint_regions(&regions, screen),
        }
    }
}

/// Columns of the root cells whose rows moved: which old row each next row shows.
#[derive(Debug)]
struct Band {
    /// Within the buffer's area.
    columns: std::ops::Range<usize>,
    /// By row of the buffer's area; a row's own index where it did not move.
    sources: Vec<usize>,
}

/// The bands the producer says moved, with each row's source where moving it is exact and
/// worth it.
fn moved_bands(
    old: &PreparedPresentation,
    next: &PreparedPresentation,
    cell: [f32; 2],
    screen: [f32; 4],
) -> Vec<Band> {
    let area = next.buffer().area();
    // Several moves of one rectangle add up; of overlapping ones, the first counts.
    let mut moves: Vec<(Rect, i64)> = Vec::new();
    for &(rect, rows) in next.moves() {
        let rect = rect.intersection(area);
        if let Some(known) = moves.iter_mut().find(|(known, _)| *known == rect) {
            known.1 = known.1.saturating_add(rows);
        } else if !rect.is_empty()
            && moves
                .iter()
                .all(|(known, _)| known.intersection(rect).is_empty())
        {
            moves.push((rect, rows));
        }
    }
    moves.retain(|(_, rows)| *rows != 0);
    if moves.is_empty() {
        return Vec::new();
    }
    // Rows showing anything but cells: images, native pictures, GPU layers and retained local
    // grids.
    let covers: Vec<Rect> = [old, next]
        .into_iter()
        .flat_map(|frame| {
            let images = frame
                .image_scene()
                .placements()
                .map(|image| image.clip.intersection(image.destination));
            let pictures = frame.native_pictures().iter().map(|draw| draw.visible());
            let layers = frame
                .gpu_layers()
                .iter()
                .flat_map(|layer| layer.visible().iter().copied());
            let grids = frame
                .grid_fragments()
                .iter()
                .flat_map(|fragment| fragment.visible_clips().iter().copied());
            images
                .chain(pictures)
                .chain(layers)
                .chain(grids)
                .collect::<Vec<_>>()
        })
        .collect();
    let grid = Grid::window(cell);
    let mut bands: Vec<Band> = moves
        .into_iter()
        .map(|(rect, rows)| {
            let columns = usize::from(rect.x - area.x)
                ..usize::from(rect.x - area.x) + usize::from(rect.width);
            let top = usize::from(rect.y - area.y);
            let bottom = top + usize::from(rect.height);
            let bare = |row: usize| {
                let row = Rect::new(rect.x, area.y + row as u16, rect.width, 1);
                covers
                    .iter()
                    .all(|cover| cover.intersection(row).is_empty())
            };
            let sources = (0..usize::from(area.height))
                .map(|row| {
                    let from = i64::try_from(row).unwrap_or(i64::MAX).saturating_add(rows);
                    usize::try_from(from)
                        .ok()
                        .filter(|from| {
                            (top..bottom).contains(&row)
                                && (top..bottom).contains(from)
                                && moves_row(
                                    [old.buffer(), next.buffer()],
                                    [*from, row],
                                    &columns,
                                    grid,
                                    screen,
                                )
                                && bare(row)
                                && bare(*from)
                        })
                        .unwrap_or(row)
                })
                .collect();
            Band { columns, sources }
        })
        .collect();
    bands.sort_by_key(|band| band.columns.start);
    bands
}

/// Whether showing `columns` of old row `from` at next row `row` is exact, once what differs
/// is drawn, and leaves less to draw than the old row `row` does.
fn moves_row(
    [old, next]: [&Buffer; 2],
    [from, row]: [usize; 2],
    columns: &std::ops::Range<usize>,
    grid: Grid,
    screen: [f32; 4],
) -> bool {
    let area = next.area();
    let extent = |row: usize| {
        let row = f32::from(area.y) + row as f32;
        (grid.top(row), grid.top(row + 1.0))
    };
    let ((from_top, from_bottom), (top, bottom)) = (extent(from), extent(row));
    if from_bottom.max(bottom) > screen[1] + screen[3] {
        return false;
    }
    let width = usize::from(area.width);
    let (old_cells, next_cells) = (old.cells(), next.cells());
    let (old_raw, next_raw) = (old_cells.raw(), next_cells.raw());
    // A wide cell across the band's edge would be cut in half.
    if [columns.start, columns.end]
        .into_iter()
        .filter(|edge| *edge < width)
        .any(|edge| {
            old_raw[from * width + edge].is_wide_continuation()
                || next_raw[row * width + edge].is_wide_continuation()
        })
    {
        return false;
    }
    let shown = row * width + columns.start..row * width + columns.end;
    match (from_bottom - from_top).total_cmp(&(bottom - top)) {
        // Taller now: pixels the old row does not have.
        std::cmp::Ordering::Less => return false,
        std::cmp::Ordering::Equal => {}
        // A pixel shorter: fine for what is laid out from the row's top.
        std::cmp::Ordering::Greater => {
            let mut styled = None;
            for index in shown.clone() {
                if !styled.is_some_and(|last: usize| next_raw[last].same_style(next_raw[index])) {
                    if crate::renderer::strokes(next_cells.at(index).style.modifiers) {
                        return false;
                    }
                    styled = Some(index);
                }
                if crate::renderer::fills_cell(next_cells.symbol(index)) {
                    return false;
                }
            }
        }
    }
    let mut matcher = old_cells.matcher(next_cells);
    let mut changes = |from: usize| {
        let old = &old_raw[from * width + columns.start..from * width + columns.end];
        old.iter()
            .zip(&next_raw[shown.clone()])
            .filter(|(old, next)| !matcher.same(**old, **next))
            .count()
    };
    changes(from) < changes(row)
}

/// The pixels of each moved row, neighbours together.
fn shifts(bands: &[Band], area: Rect, grid: Grid, screen: [f32; 4]) -> Vec<Shift> {
    let mut shifts: Vec<Shift> = Vec::new();
    for band in bands {
        let column = |column: usize| grid.left(f32::from(area.x) + column as f32).min(screen[2]);
        let (left, right) = (column(band.columns.start), column(band.columns.end));
        for (row, &from) in band.sources.iter().enumerate() {
            if from == row {
                continue;
            }
            let top = |row: usize| grid.top(f32::from(area.y) + row as f32);
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Whole, on screen.
            let shift = Shift {
                x: left as u32,
                width: (right - left) as u32,
                from: top(from) as u32,
                to: top(row) as u32,
                height: (top(row + 1) - top(row)) as u32,
            };
            match shifts.last_mut() {
                Some(last)
                    if last.x == shift.x
                        && last.width == shift.width
                        && last.from + last.height == shift.from
                        && last.to + last.height == shift.to =>
                {
                    last.height += shift.height;
                }
                _ => shifts.push(shift),
            }
        }
    }
    shifts
}

fn pixels(rect: Rect, cell: [f32; 2]) -> [f32; 4] {
    [
        f32::from(rect.x) * cell[0],
        f32::from(rect.y) * cell[1],
        f32::from(rect.width) * cell[0],
        f32::from(rect.height) * cell[1],
    ]
}

/// Where `next` differs from `old` with its moved rows in place, inside `clip`.
fn buffer_damage(
    old: &Buffer,
    next: &Buffer,
    grid: Grid,
    clip: [f32; 4],
    bands: &[Band],
    regions: &mut Vec<[f32; 4]>,
) {
    if std::ptr::eq(old, next) {
        return;
    }
    let area = next.area();
    let width = usize::from(area.width);
    let (old_raw, next_raw) = (old.cells().raw(), next.cells().raw());
    let mut matcher = old.cells().matcher(next.cells());
    for row in 0..usize::from(area.height) {
        // The row in runs of columns, each with the old row it is compared with.
        let mut start = 0;
        let moved = bands.iter().filter(|band| band.sources[row] != row);
        let runs = moved
            .flat_map(|band| {
                let before = start..band.columns.start;
                start = band.columns.end;
                [(before, row), (band.columns.clone(), band.sources[row])]
            })
            .collect::<Vec<_>>();
        for (columns, from) in runs.into_iter().chain([(start..width, row)]) {
            let mut x = columns.start;
            while x < columns.end {
                // Same cells first, a whole run at a time: most of most frames.
                let same = old_raw[from * width + x..from * width + columns.end]
                    .iter()
                    .zip(&next_raw[row * width + x..row * width + columns.end])
                    .take_while(|(old, next)| matcher.same(**old, **next))
                    .count();
                x += same;
                if x >= columns.end {
                    break;
                }
                // Include both old/new wide leaders before clipping the replacement.
                let first = x.saturating_sub(usize::from(
                    old_raw[from * width + x].is_wide_continuation()
                        || next_raw[row * width + x].is_wide_continuation(),
                ));
                x += 1;
                while x < columns.end
                    && !matcher.same(old_raw[from * width + x], next_raw[row * width + x])
                {
                    x += 1;
                }
                let end = (x + 1).min(width);
                let rect = [
                    grid.origin[0] + (f32::from(area.x) + first as f32) * grid.cell[0],
                    grid.origin[1] + (f32::from(area.y) + row as f32) * grid.cell[1],
                    (end - first) as f32 * grid.cell[0],
                    grid.cell[1],
                ];
                if let Some(rect) = intersection(rect, clip) {
                    regions.push(rect);
                }
                if regions.len() > MAX_REGIONS {
                    return;
                }
            }
        }
    }
}

fn intersection(a: [f32; 4], b: [f32; 4]) -> Option<[f32; 4]> {
    let x = a[0].max(b[0]);
    let y = a[1].max(b[1]);
    let right = (a[0] + a[2]).min(b[0] + b[2]);
    let bottom = (a[1] + a[3]).min(b[1] + b[3]);
    (right > x && bottom > y).then_some([x, y, right - x, bottom - y])
}

/// Pixel-cover first, then disjoint scan bands: never blend the same translucent
/// pixel twice, and never merge a sparse border into its interior bounding box.
fn disjoint_regions(regions: &[[f32; 4]], screen: [f32; 4]) -> Vec<[f32; 4]> {
    let regions = regions
        .iter()
        .filter_map(|r| {
            intersection(
                [
                    r[0].floor(),
                    r[1].floor(),
                    (r[0] + r[2]).ceil() - r[0].floor(),
                    (r[1] + r[3]).ceil() - r[1].floor(),
                ],
                screen,
            )
        })
        .collect::<Vec<_>>();
    let mut edges = regions
        .iter()
        .flat_map(|r| [r[1], r[1] + r[3]])
        .collect::<Vec<_>>();
    edges.sort_by(f32::total_cmp);
    edges.dedup();
    let mut result: Vec<[f32; 4]> = Vec::new();
    let mut work = 0_usize;
    for band in edges.windows(2) {
        work = work
            .saturating_add(regions.len())
            .saturating_add(result.len());
        if work > 1_000_000 {
            return vec![screen];
        }
        let mut spans = regions
            .iter()
            .filter(|r| r[1] <= band[0] && r[1] + r[3] >= band[1])
            .map(|r| (r[0], r[0] + r[2]))
            .collect::<Vec<_>>();
        spans.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut merged: Vec<(f32, f32)> = Vec::new();
        for (left, right) in spans {
            if let Some(last) = merged.last_mut()
                && left <= last.1
            {
                last.1 = last.1.max(right);
            } else {
                merged.push((left, right));
            }
        }
        for (left, right) in merged {
            if let Some(last) = result
                .iter_mut()
                .rev()
                .find(|r| r[0] == left && r[2] == right - left && r[1] + r[3] == band[0])
            {
                last[3] += band[1] - band[0];
            } else {
                result.push([left, band[0], right - left, band[1] - band[0]]);
            }
        }
        if result.len() > MAX_REGIONS {
            return vec![screen];
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn border_preserves_interior_and_disjoint_pixel_coverage() {
        let regions = disjoint_regions(
            &[
                [0.0, 0.0, 100.0, 1.0],
                [0.0, 49.0, 100.0, 1.0],
                [0.0, 0.0, 1.0, 50.0],
                [99.0, 0.0, 1.0, 50.0],
            ],
            [0.0, 0.0, 100.0, 50.0],
        );
        assert_eq!(regions.iter().map(|r| r[2] * r[3]).sum::<f32>(), 296.0);
        for (i, a) in regions.iter().enumerate() {
            for b in &regions[i + 1..] {
                assert!(intersection(*a, *b).is_none());
            }
        }
    }
    fn snapshot(text: &str) -> std::sync::Arc<PreparedPresentation> {
        let state = bmux_tui::presentation::PresentationState::new(bmux_tui::geometry::Rect::new(
            0, 0, 8, 4,
        ));
        std::sync::Arc::new(
            state
                .prepare(bmux_tui::damage::Damage::Full, |cx| {
                    cx.write_line(
                        bmux_tui::paint::LocalRect::new(0, 0, 8, 1),
                        &bmux_tui::text::Line::raw(text),
                    );
                })
                .unwrap(),
        )
    }

    #[test]
    fn damage_uses_successful_baseline_not_skipped_or_failed_producer_frame() {
        let mut tracker = DamageTracker::default();
        let a = snapshot("A");
        let b = snapshot("B");
        let c = snapshot("C");
        let cell = [8.25, 16.5];
        let screen = [0.0, 0.0, 66.0, 66.0];
        tracker.committed(a.clone());
        assert_eq!(tracker.plan(&a, cell, screen, true), Plan::default());
        let before = tracker.plan(&c, cell, screen, true);
        let _failed = tracker.plan(&b, cell, screen, true);
        assert_eq!(tracker.plan(&c, cell, screen, true), before);
        assert!(before.regions.iter().map(|r| r[2] * r[3]).sum::<f32>() < screen[2] * screen[3]);
        tracker.committed(c.clone());
        assert_eq!(tracker.plan(&c, cell, screen, true), Plan::default());
        tracker.invalidate();
        assert_eq!(tracker.plan(&c, cell, screen, true), Plan::repaint(screen));
    }

    /// A block cursor covers both cells of a wide character, so both repaint when it leaves.
    #[test]
    fn a_cursor_leaving_a_wide_character_repaints_both_its_cells() {
        let state = bmux_tui::presentation::PresentationState::new(bmux_tui::geometry::Rect::new(
            0, 0, 8, 2,
        ));
        let frame = |x| {
            std::sync::Arc::new(
                state
                    .prepare(bmux_tui::damage::Damage::Full, |cx| {
                        cx.write_line(
                            bmux_tui::paint::LocalRect::new(0, 0, 8, 1),
                            &bmux_tui::text::Line::raw("\u{4f60}ab"),
                        );
                        cx.set_cursor(bmux_tui::geometry::Point::new(x, 0), true);
                    })
                    .unwrap(),
            )
        };
        let (on_wide, moved) = (frame(0), frame(5));
        let mut tracker = DamageTracker::default();
        tracker.committed(on_wide);
        let regions = tracker
            .plan(&moved, [8.0, 16.0], [0.0, 0.0, 64.0, 32.0], true)
            .regions;
        assert!(regions.contains(&[0.0, 0.0, 16.0, 16.0]), "{regions:?}");
    }

    /// The same images in another order show another picture where they overlap.
    #[test]
    fn images_that_change_places_are_repainted() {
        use bmux_tui::{geometry::Rect, image};
        let state = bmux_tui::presentation::PresentationState::new(Rect::new(0, 0, 8, 4));
        let frame = |keys: [&str; 2]| {
            std::sync::Arc::new(
                state
                    .prepare(bmux_tui::damage::Damage::Full, |cx| {
                        for key in keys {
                            let place = Rect::new(if key == "a" { 1 } else { 2 }, 1, 2, 1);
                            cx.push_image(bmux_tui::image::ImageContribution::Present(
                                image::ImagePlacement {
                                    key: image::ImageKey::new(key),
                                    payload: image::ImagePayload::Png {
                                        bytes: vec![1].into(),
                                        width: 1,
                                        height: 1,
                                    },
                                    destination: place,
                                    fit: image::ImageFit::Stretch,
                                    allocation: None,
                                    clip: place,
                                    lifecycle: image::ImageLifecycle::Frame,
                                    z: 0,
                                },
                            ));
                        }
                    })
                    .unwrap(),
            )
        };
        let mut tracker = DamageTracker::default();
        tracker.committed(frame(["a", "b"]));
        let screen = [0.0, 0.0, 64.0, 64.0];
        let plan = |next: std::sync::Arc<PreparedPresentation>| {
            tracker.plan(&next, [8.0, 16.0], screen, true).regions
        };
        assert!(plan(frame(["a", "b"])).is_empty());
        let regions = plan(frame(["b", "a"]));
        let painted = |x: f32| regions.iter().any(|it| it[0] <= x && x < it[0] + it[2]);
        assert!(painted(20.0), "where they overlap: {regions:?}");
        assert!(!painted(40.0), "{regions:?}");
    }

    #[test]
    fn failed_output_does_not_advance_baseline() {
        let mut damage = DamageTracker::default();
        damage.invalidate();
        assert_eq!(damage.generation, 0);
        assert!(damage.previous.is_none());
    }
}
