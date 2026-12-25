//! Canonical text snapshots of everything a paint produces, for tests.
//!
//! [`frame_snapshot`] serializes a painted [`Frame`]: every cell (symbol, width, wide
//! continuation, and complete style), and every metadata channel the frame staged — cursor,
//! focus scope, hit regions, semantics, selection scopes, fragments and text runs, image
//! contributions and occlusions, the link table, damage, scroll hints, cell moves, and
//! metadata-availability declarations. The output is deterministic (paint order where order is
//! meaningful, key order for keyed tables) and line oriented, so a change shows as a readable
//! diff. Two paints with equal snapshots produced the same buffer and the same metadata.
//!
//! Wall-clock data (the presentation clock's instant) is reported only as present or absent.
//!
//! Write tracking is paint output too: the runtime presents incrementally from the spans a
//! paint wrote and, painting over the committed cells, from the cells it changed. Tracking is
//! off in a plain [`Frame::new`]; turn it on before painting with [`track_writes`] (the
//! `[written]` and `[painted]` sections) or [`track_paint_over`] (the `[over]` section, for a
//! frame whose buffer starts as the last frame's cells), and the snapshot records it.
//!
//! [`check_snapshot`] compares a snapshot with a committed file, or rewrites the file when
//! [`UPDATE_ENV`] is set.
//!
//! Available in this crate's tests and, for other crates' tests, behind the `testing` feature.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use crate::buffer::{Buffer, CellRef};
use crate::frame::Frame;
use crate::geometry::{Point, Rect};
use crate::hit::{HitRegion, HitRole};
use crate::image::{ImageContribution, ImageFit, ImageLifecycle, ImagePayload, ImagePixelFormat};
use crate::pointer::PointerIntent;
use crate::selection::{SelectionCapture, SelectionFragment, SelectionScope, SelectionTextRun};
use crate::semantic::SemanticRegion;
use crate::style::{Color, Modifier, Style};

/// Environment variable that makes [`check_snapshot`] write snapshots instead of comparing.
pub const UPDATE_ENV: &str = "BMUX_UPDATE_FRAME_SNAPSHOTS";

/// Serialize everything `frame` holds: its cells, every staged metadata channel, and the write
/// tracking turned on with [`track_writes`] or [`track_paint_over`].
#[must_use]
pub fn frame_snapshot(frame: &Frame<'_>) -> String {
    let mut out = String::new();
    write_cells(&mut out, frame.buffer());
    write_metadata(&mut out, frame);
    write_tracking(&mut out, frame);
    out
}

/// Serialize only the write tracking of `frame` (the tracking sections of [`frame_snapshot`]),
/// or nothing when tracking is off.
#[must_use]
pub fn tracking_snapshot(frame: &Frame<'_>) -> String {
    let mut out = String::new();
    write_tracking(&mut out, frame);
    out
}

/// Record the spans painting `frame` writes and paints, as the runtime does for every frame it
/// presents. Call before painting.
pub fn track_writes(frame: &mut Frame<'_>) {
    frame.track_writes();
}

/// Record the cells painting `frame` changes, as the runtime does for a frame painted in place.
///
/// `frame`'s buffer must start as the last frame's committed cells; writes then report only the
/// cells they change. Call before painting.
pub fn track_paint_over(frame: &mut Frame<'_>) {
    frame.track_over(None);
}

/// Serialize the cells of `buffer` alone (the `cells` section of [`frame_snapshot`]).
#[must_use]
pub fn buffer_snapshot(buffer: &Buffer) -> String {
    let mut out = String::new();
    write_cells(&mut out, buffer);
    out
}

/// Compare `actual` with the snapshot file at `path`, or write it there when [`UPDATE_ENV`] is
/// set.
///
/// # Panics
/// Panics when the file is missing or differs (naming the first differing line), or when the
/// file cannot be written in update mode.
pub fn check_snapshot(path: &Path, actual: &str) {
    if std::env::var_os(UPDATE_ENV).is_some() {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .unwrap_or_else(|error| panic!("create {}: {error}", parent.display()));
        }
        let unchanged = std::fs::read_to_string(path).is_ok_and(|expected| expected == actual);
        if !unchanged {
            std::fs::write(path, actual)
                .unwrap_or_else(|error| panic!("write {}: {error}", path.display()));
        }
        return;
    }
    let expected = std::fs::read_to_string(path).unwrap_or_else(|error| {
        panic!(
            "missing frame snapshot {} ({error}); run with {UPDATE_ENV}=1",
            path.display()
        )
    });
    if expected != actual {
        let first = expected
            .lines()
            .zip(actual.lines())
            .position(|(expected, actual)| expected != actual)
            .unwrap_or_else(|| expected.lines().count().min(actual.lines().count()));
        panic!(
            "frame snapshot {} changed at line {}: expected {:?}, got {:?}\n\
             (run with {UPDATE_ENV}=1 to accept)\n--- expected\n{expected}\n--- actual\n{actual}",
            path.display(),
            first + 1,
            expected.lines().nth(first).unwrap_or("<end>"),
            actual.lines().nth(first).unwrap_or("<end>"),
        );
    }
}

/// Check that recording `paint` into a picture of `size` and drawing it equals painting it
/// directly, snapshot for snapshot ([`frame_snapshot`], write tracking included).
///
/// The picture is recorded once and drawn, through both replay paths
/// ([`crate::picture::PictureReplay`]), at several offsets in a larger frame: fully inside,
/// cut by the frame's top left and bottom right sides, and cut by an enclosing clip through its
/// middle; over a blank frame, over a frame already painted with styled cells and every kind of
/// metadata, and over one holding wide graphemes; with the written spans tracked, and again
/// painted over committed cells (paint-over tracking, as an attaching presenter paints). Each
/// draw is compared with [`crate::paint::PaintCx::with_child`] painting `paint` clipped to the
/// same rectangle. Returns how many draws took the cells path.
///
/// # Panics
/// Panics when the picture cannot be recorded or any draw differs from the paint, showing both
/// snapshots.
pub fn check_picture_replay(
    name: &str,
    size: crate::geometry::Size,
    paint: impl FnMut(&mut crate::paint::PaintCx<'_, '_>),
) -> usize {
    check_picture_replay_counts(name, size, paint).cells
}

/// Snapshot `frames` frames of `size` painted with one picture cache.
///
/// Each frame tracks its written spans and is lent the same cache, configured by `config`, as a
/// frame driver keeps one; `paint` gets the frame's index. Returns each frame's
/// [`frame_snapshot`] and the cache's counters after the last frame.
pub fn cached_frame_snapshots(
    size: crate::geometry::Size,
    config: crate::picture::cache::PictureCacheConfig,
    frames: usize,
    mut paint: impl FnMut(usize, &mut crate::paint::PaintCx<'_, '_>),
) -> (Vec<String>, crate::picture::cache::PictureCacheStats) {
    let area = Rect::new(0, 0, size.width, size.height);
    let mut cache = Box::new(crate::picture::cache::PictureCache::with_config(config));
    let snapshots = (0..frames)
        .map(|index| {
            let mut buffer = Buffer::empty(area);
            let mut frame = Frame::new(&mut buffer);
            track_writes(&mut frame);
            frame.lend_picture_cache(std::mem::take(&mut cache));
            paint(index, &mut crate::paint::PaintCx::new(&mut frame));
            cache = frame.take_picture_cache().unwrap_or_default();
            frame_snapshot(&frame)
        })
        .collect();
    (snapshots, cache.stats())
}

/// Check that a picture cache never changes what `paint` paints.
///
/// Six frames of `size` are painted with a cache drawing from it, and six with one verifying
/// instead ([`crate::picture::cache`]): each must snapshot exactly (cells, metadata and write
/// tracking) as a frame painted without a cache, and no component's revision may be caught
/// incomplete.
///
/// # Panics
/// Panics when a frame differs, showing both snapshots, or a revision mismatch is counted.
pub fn check_picture_cache(
    name: &str,
    size: crate::geometry::Size,
    mut paint: impl FnMut(&mut crate::paint::PaintCx<'_, '_>),
) {
    let mut buffer = Buffer::empty(Rect::new(0, 0, size.width, size.height));
    let expected = {
        let mut frame = Frame::new(&mut buffer);
        track_writes(&mut frame);
        paint(&mut crate::paint::PaintCx::new(&mut frame));
        frame_snapshot(&frame)
    };
    for verify in [false, true] {
        let config = crate::picture::cache::PictureCacheConfig {
            verify,
            ..crate::picture::cache::PictureCacheConfig::DEFAULT
        };
        let (snapshots, stats) = cached_frame_snapshots(size, config, 6, |_, cx| paint(cx));
        for (index, cached) in snapshots.iter().enumerate() {
            assert!(
                *cached == expected,
                "{name}: frame {index} painted with a picture cache (verify {verify}) \
                 differs:\n{cached}\n--- expected\n{expected}"
            );
        }
        assert_eq!(
            stats.revision_mismatches, 0,
            "{name} (verify {verify}): {stats:?}"
        );
    }
}

/// How many draws of [`check_picture_replay_counts`] took the cells path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplayCounts {
    /// Draws of the scratch recording through the cells path.
    pub cells: usize,
    /// Draws of pictures recorded through a real frame (the picture cache's recordings), all
    /// through the cells path.
    pub through: usize,
}

/// [`check_picture_replay`], also checking pictures recorded while painting into a real frame.
///
/// The picture cache records that way ([`crate::picture::cache`]): over each background and with each kind of
/// tracking, the frame must be exactly the plain paint's; a picture recorded over blank cells
/// must be the one a scratch frame records (cells only) whenever that one replays through its
/// cells; and each picture kept is drawn through the cells path at every placement, over every
/// background, with both kinds of tracking, and compared with the paint wherever it draws.
///
/// # Panics
/// As [`check_picture_replay`].
pub fn check_picture_replay_counts(
    name: &str,
    size: crate::geometry::Size,
    mut paint: impl FnMut(&mut crate::paint::PaintCx<'_, '_>),
) -> ReplayCounts {
    use crate::paint::LocalRect;
    use crate::picture::{PictureRecording, PictureReplay, ReplayPath};

    let picture = PictureRecording::new(Rect::new(0, 0, size.width, size.height))
        .record(&mut paint)
        .unwrap_or_else(|error| panic!("{name}: recording failed: {error}"));
    let area = Rect::new(
        0,
        0,
        size.width.saturating_add(7),
        size.height.saturating_add(4),
    );
    let width = i32::from(size.width);
    let height = i64::from(size.height);
    // (offset, enclosing clip in the frame's coordinates)
    let placements = [
        ((3, 2), area),
        ((-2, -1), area),
        ((width / 2 + 5, height / 2 + 3), area),
        (
            (2, 1),
            Rect::new(
                3 + size.width / 3,
                1,
                (size.width / 3).max(1),
                size.height.div_ceil(2).max(1) + 1,
            ),
        ),
    ];
    let mut cells = 0;
    for background in [Background::Blank, Background::Busy, Background::Wide] {
        for ((x, y), clip) in placements {
            let enclosing = LocalRect::terminal(clip);
            for over in [false, true] {
                for replay in [PictureReplay::Auto, PictureReplay::Operations] {
                    let scene = ReplayScene {
                        area,
                        background,
                        over,
                        offset: (x, y),
                        enclosing,
                        bounds: picture.bounds(),
                    };
                    let painted = scene.frame(&mut paint, &mut |cx, paint| {
                        cx.with_child(x, y, LocalRect::terminal(picture.bounds()), paint);
                    });
                    let mut path = ReplayPath::Clipped;
                    let replayed = scene.frame(&mut paint, &mut |cx, _| {
                        path = cx.draw_picture_with(&picture, x, y, replay);
                    });
                    if path == ReplayPath::Cells {
                        cells += 1;
                    }
                    assert!(
                        painted == replayed,
                        "{name}: replay ({path:?}, {replay:?}) differs from paint at offset \
                         {x},{y} clip {} over {background:?} (paint-over={over})\n{}\
                         --- painted\n{painted}\n--- replayed\n{replayed}",
                        rect(clip),
                        first_difference(&painted, &replayed),
                    );
                }
            }
        }
    }
    let through = check_through_replay(name, size, area, &placements, &picture, &mut paint);
    ReplayCounts { cells, through }
}

/// The paint-through half of [`check_picture_replay`]: record `paint` while it paints into a
/// real frame (over each background, with each kind of tracking), check that the frame is
/// exactly the plain paint's, that a picture recorded over blank cells is the one a scratch
/// frame records whenever that one replays through its cells, and draw each picture kept at
/// every placement through the cells path, comparing with the paint wherever it draws.
fn check_through_replay(
    name: &str,
    size: crate::geometry::Size,
    area: Rect,
    placements: &[((i32, i64), Rect)],
    scratch: &crate::picture::Picture,
    paint: &mut ScenePaint<'_>,
) -> usize {
    use crate::paint::LocalRect;
    use crate::picture::{PictureBudget, PictureRecording};

    let bounds = Rect::new(0, 0, size.width, size.height);
    let cells_only = PictureRecording::new(bounds)
        .cells_only()
        .record(&mut *paint)
        .unwrap_or_else(|error| panic!("{name}: cells-only recording failed: {error}"));
    let mut drawn = 0;
    for background in [Background::Blank, Background::Busy, Background::Wide] {
        for over in [false, true] {
            let scene = ReplayScene {
                area,
                background,
                over,
                offset: (3, 2),
                enclosing: LocalRect::terminal(area),
                bounds,
            };
            let plain = scene.frame(paint, &mut |cx, paint| {
                cx.with_child(3, 2, LocalRect::terminal(bounds), paint);
            });
            let mut outcome = None;
            let through = scene.frame(paint, &mut |cx, paint| {
                outcome = Some(cx.paint_through(3, 2, bounds, PictureBudget::DEFAULT, paint));
            });
            assert!(
                plain == through,
                "{name}: painting while recording differs from painting over {background:?} \
                 (paint-over={over})\n{}--- painted\n{plain}\n--- recorded\n{through}",
                first_difference(&plain, &through),
            );
            let Some(Ok(result)) = outcome else {
                assert!(over, "{name}: a whole child in a plain frame records");
                continue;
            };
            let picture = match result {
                Ok(picture) => picture,
                Err(decline) => {
                    assert!(
                        background != Background::Blank
                            || scratch.cell_replay_blocker().is_some()
                            || decline == crate::picture::ThroughDecline::ReadsFrameState,
                        "{name}: recording over blank cells kept no picture ({decline:?}) \
                         where a scratch recording replays through its cells"
                    );
                    continue;
                }
            };
            // A picture recorded over cells it drew over that were not blank holds what it
            // painted over them (drawn only over the same cells), not a scratch recording's patch.
            assert!(
                (picture.draws_over_underlay() && background != Background::Blank)
                    || picture.same_paint(&cells_only),
                "{name}: the picture recorded through the frame over {background:?} differs from \
                 the scratch recording"
            );
            drawn += draw_through(name, area, placements, &picture, paint);
        }
    }
    drawn
}

/// Draw `picture` (recorded through a frame) through the cells path at every placement, over
/// every background, with both kinds of tracking, comparing with the paint wherever it draws.
fn draw_through(
    name: &str,
    area: Rect,
    placements: &[((i32, i64), Rect)],
    picture: &crate::picture::Picture,
    paint: &mut ScenePaint<'_>,
) -> usize {
    use crate::paint::LocalRect;

    let mut drawn = 0;
    for background in [Background::Blank, Background::Busy, Background::Wide] {
        for &((x, y), clip) in placements {
            for over in [false, true] {
                let scene = ReplayScene {
                    area,
                    background,
                    over,
                    offset: (x, y),
                    enclosing: LocalRect::terminal(clip),
                    bounds: picture.bounds(),
                };
                let mut path = None;
                let replayed = scene.frame(paint, &mut |cx, paint| {
                    path = cx.draw_picture_cells(picture, x, y);
                    if path.is_none() {
                        cx.with_child(x, y, LocalRect::terminal(picture.bounds()), paint);
                    }
                });
                if path.is_none() {
                    continue;
                }
                drawn += 1;
                let painted = scene.frame(paint, &mut |cx, paint| {
                    cx.with_child(x, y, LocalRect::terminal(picture.bounds()), paint);
                });
                assert!(
                    painted == replayed,
                    "{name}: a picture recorded through a frame replays ({path:?}) differently \
                     from the paint at offset {x},{y} clip {} over {background:?} \
                     (paint-over={over})\n{}--- painted\n{painted}\n--- replayed\n{replayed}",
                    rect(clip),
                    first_difference(&painted, &replayed),
                );
            }
        }
    }
    drawn
}

/// One frame of [`check_picture_replay`].
struct ReplayScene {
    area: Rect,
    background: Background,
    over: bool,
    offset: (i32, i64),
    enclosing: crate::paint::LocalRect,
    bounds: Rect,
}

/// A scene's paint, as [`check_picture_replay`] takes it.
type ScenePaint<'a> = dyn FnMut(&mut crate::paint::PaintCx<'_, '_>) + 'a;

impl ReplayScene {
    /// The snapshot of this frame with `draw` drawing the scene (`paint`) in it.
    fn frame(
        &self,
        paint: &mut ScenePaint<'_>,
        draw: &mut dyn FnMut(&mut crate::paint::PaintCx<'_, '_>, &mut ScenePaint<'_>),
    ) -> String {
        use crate::paint::{LocalRect, PaintCx};
        let mut buffer = Buffer::empty(self.area);
        if self.over {
            // The committed cells: this background with the scene a cell away.
            let mut frame = Frame::new(&mut buffer);
            let mut cx = PaintCx::new(&mut frame);
            self.background.paint(&mut cx);
            cx.with_child(
                self.offset.0 + 1,
                self.offset.1 + 1,
                LocalRect::terminal(self.bounds),
                &mut *paint,
            );
        }
        let mut frame = Frame::new(&mut buffer);
        if self.over {
            track_paint_over(&mut frame);
        } else {
            track_writes(&mut frame);
        }
        {
            let mut cx = PaintCx::new(&mut frame);
            self.background.paint(&mut cx);
            cx.with_child(0, 0, self.enclosing, |cx| draw(cx, paint));
        }
        frame_snapshot(&frame)
    }
}

fn first_difference(expected: &str, actual: &str) -> String {
    let line = expected
        .lines()
        .zip(actual.lines())
        .position(|(expected, actual)| expected != actual)
        .unwrap_or_else(|| expected.lines().count().min(actual.lines().count()));
    format!(
        "first difference at line {}: painted {:?}, replayed {:?}\n",
        line + 1,
        expected.lines().nth(line).unwrap_or("<end>"),
        actual.lines().nth(line).unwrap_or("<end>"),
    )
}

/// What a frame holds before a picture is drawn into it ([`check_picture_replay`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Background {
    Blank,
    /// Styled cells, a link, and every kind of metadata, including a focus scope.
    Busy,
    /// [`Self::Busy`] with wide graphemes across it.
    Wide,
}

impl Background {
    fn paint(self, cx: &mut crate::paint::PaintCx<'_, '_>) {
        use crate::hit::HitRegion;
        use crate::image::{ImageContribution, ImageFit, ImageKey, ImageLifecycle, ImagePayload};
        use crate::paint::LocalRect;
        use crate::selection::{SelectionFragment, SelectionScope};
        if self == Self::Blank {
            return;
        }
        let area = cx.area();
        let (width, height) = (area.width, area.height);
        cx.fill(
            area,
            "·",
            Style::new()
                .fg(Color::Indexed(8))
                .bg(Color::Rgb(10, 20, 30))
                .add_modifier(Modifier::ITALIC),
        );
        let link = cx.link("https://example.com/background", None);
        let mut linked = Style::new()
            .fg(Color::Yellow)
            .add_modifier(Modifier::UNDERLINE);
        linked.link = link;
        cx.write_line(
            LocalRect::new(1, 0, width, 1),
            &crate::text::Line::from_spans([crate::text::Span::styled("under", linked)]),
        );
        if self == Self::Wide {
            for y in 0..height {
                for x in (i32::from(y % 3)..i32::from(width)).step_by(4) {
                    cx.set_cell(x, i64::from(y), "界", Style::new().fg(Color::Red));
                }
            }
        }
        cx.push_hit(HitRegion::new("background", Rect::new(0, 0, width, height)).focusable(true));
        cx.push_selection_scope(SelectionScope::new(
            "background",
            Rect::new(0, 0, width, height),
        ));
        cx.push_selection_fragment(SelectionFragment::new(
            "background",
            "under",
            Rect::new(1, 0, 5, 1),
            0,
            0..5,
        ));
        cx.push_semantic(crate::semantic::SemanticRegion::new(
            "background",
            Rect::new(0, 0, width, height),
            "canvas",
        ));
        cx.push_image(ImageContribution::Present(crate::image::ImagePlacement {
            key: ImageKey::new("background"),
            payload: ImagePayload::Png {
                bytes: vec![1, 2, 3].into(),
                width: 4,
                height: 2,
            },
            destination: Rect::new(0, 1, width, 2),
            fit: ImageFit::Stretch,
            allocation: None,
            clip: Rect::new(0, 1, width, 2),
            lifecycle: ImageLifecycle::Frame,
            z: -1,
        }));
        cx.declare_metadata_availability(LocalRect::new(0, 0, width, height), true, true);
        cx.set_cursor(Point::new(width / 2, height / 2), true);
        cx.set_focus_scope(Some("background".into()));
    }
}

fn rect(area: Rect) -> String {
    format!("{},{} {}x{}", area.x, area.y, area.width, area.height)
}

fn point(at: Point) -> String {
    format!("{},{}", at.x, at.y)
}

fn color(color: Color) -> String {
    match color {
        Color::Default => "default".to_owned(),
        Color::Black => "black".to_owned(),
        Color::Red => "red".to_owned(),
        Color::Green => "green".to_owned(),
        Color::Yellow => "yellow".to_owned(),
        Color::Blue => "blue".to_owned(),
        Color::Magenta => "magenta".to_owned(),
        Color::Cyan => "cyan".to_owned(),
        Color::White => "white".to_owned(),
        Color::BrightBlack => "bright-black".to_owned(),
        Color::BrightRed => "bright-red".to_owned(),
        Color::BrightGreen => "bright-green".to_owned(),
        Color::BrightYellow => "bright-yellow".to_owned(),
        Color::BrightBlue => "bright-blue".to_owned(),
        Color::BrightMagenta => "bright-magenta".to_owned(),
        Color::BrightCyan => "bright-cyan".to_owned(),
        Color::BrightWhite => "bright-white".to_owned(),
        Color::Indexed(index) => format!("i{index}"),
        Color::Rgb(r, g, b) => format!("#{r:02x}{g:02x}{b:02x}"),
    }
}

const MODIFIER_NAMES: [(Modifier, &str); 12] = [
    (Modifier::BOLD, "bold"),
    (Modifier::DIM, "dim"),
    (Modifier::ITALIC, "italic"),
    (Modifier::UNDERLINE, "underline"),
    (Modifier::SLOW_BLINK, "blink"),
    (Modifier::REVERSED, "reversed"),
    (Modifier::HIDDEN, "hidden"),
    (Modifier::CROSSED_OUT, "crossed-out"),
    (Modifier::UNDERLINE_DOUBLE, "ul-double"),
    (Modifier::UNDERLINE_CURLY, "ul-curly"),
    (Modifier::UNDERLINE_DOTTED, "ul-dotted"),
    (Modifier::UNDERLINE_DASHED, "ul-dashed"),
];

fn modifiers(modifiers: Modifier) -> String {
    let mut names: Vec<String> = MODIFIER_NAMES
        .iter()
        .filter(|(bit, _)| modifiers.contains(*bit))
        .map(|(_, name)| (*name).to_owned())
        .collect();
    let unknown = modifiers.difference(Modifier::ALL);
    if !unknown.is_empty() {
        names.push(format!("0x{:x}", unknown.bits()));
    }
    names.join("+")
}

fn style(style: Style) -> String {
    let mut parts = Vec::new();
    if let Some(fg) = style.fg {
        parts.push(format!("fg={}", color(fg)));
    }
    if let Some(bg) = style.bg {
        parts.push(format!("bg={}", color(bg)));
    }
    if !style.modifiers.is_empty() {
        parts.push(format!("mod={}", modifiers(style.modifiers)));
    }
    if let Some(underline) = style.underline_color {
        parts.push(format!("ul={}", color(underline)));
    }
    if let Some(link) = style.link {
        parts.push(format!("link={:08x}", link.get()));
    }
    if parts.is_empty() {
        "plain".to_owned()
    } else {
        parts.join(" ")
    }
}

/// A cell's symbol as shown in a text row: control characters escaped.
fn shown_symbol(symbol: &str) -> String {
    symbol
        .chars()
        .map(|ch| {
            if ch.is_control() || ch == '\\' {
                ch.escape_default().to_string()
            } else {
                ch.to_string()
            }
        })
        .collect()
}

/// Whether a cell is fully described by its character in the text row.
fn plain_cell(cell: CellRef<'_>) -> bool {
    let mut chars = cell.symbol.chars();
    !cell.is_wide_continuation()
        && cell.width() == 1
        && chars.next().is_some()
        && chars.next().is_none()
}

/// The cells section: text rows, then per-row exceptions (cells not one plain one-cell char),
/// then a style palette and per-row style runs over physical cells.
fn write_cells(out: &mut String, buffer: &Buffer) {
    let area = buffer.area();
    let _ = writeln!(out, "area {}", rect(area));
    let _ = writeln!(out, "[text]");
    let mut exceptions = Vec::new();
    // Styles are numbered in first-appearance order, keyed by their canonical text.
    let mut palette: BTreeMap<String, usize> = BTreeMap::new();
    let mut ordered: Vec<String> = Vec::new();
    let mut runs = Vec::new();
    for y in area.y..area.bottom() {
        let mut text = String::new();
        let mut row_exceptions = Vec::new();
        let mut row_runs: Vec<(usize, usize)> = Vec::new();
        for x in area.x..area.right() {
            let Some(cell) = buffer.get(Point::new(x, y)) else {
                continue;
            };
            if !cell.is_wide_continuation() {
                text.push_str(&shown_symbol(cell.symbol.as_str()));
            }
            if !plain_cell(cell) {
                row_exceptions.push(if cell.is_wide_continuation() {
                    if cell.symbol.is_empty() && cell.width() == 0 {
                        format!("{x}:cont")
                    } else {
                        format!("{x}:cont{}{:?}", cell.width(), cell.symbol)
                    }
                } else {
                    format!("{x}:w{}{:?}", cell.width(), cell.symbol)
                });
            }
            let next = palette.len();
            let index = *palette.entry(style(cell.style)).or_insert_with_key(|text| {
                ordered.push(text.clone());
                next
            });
            match row_runs.last_mut() {
                Some((last, count)) if *last == index => *count += 1,
                _ => row_runs.push((index, 1)),
            }
        }
        let _ = writeln!(out, "{y:>3}|{text}|");
        if !row_exceptions.is_empty() {
            exceptions.push(format!("{y:>3} {}", row_exceptions.join(" ")));
        }
        runs.push(format!(
            "{y:>3} {}",
            row_runs
                .iter()
                .map(|(index, count)| format!("s{index}*{count}"))
                .collect::<Vec<_>>()
                .join(" ")
        ));
    }
    if !exceptions.is_empty() {
        let _ = writeln!(out, "[cells]");
        for line in exceptions {
            let _ = writeln!(out, "{line}");
        }
    }
    let _ = writeln!(out, "[styles]");
    for (index, entry) in ordered.iter().enumerate() {
        let _ = writeln!(out, " s{index} {entry}");
    }
    let _ = writeln!(out, "[style-runs]");
    for line in runs {
        let _ = writeln!(out, "{line}");
    }
}

fn role(role: HitRole) -> String {
    match role {
        HitRole::Action => "action".to_owned(),
        HitRole::TextInput => "text-input".to_owned(),
        HitRole::ListItem => "list-item".to_owned(),
        HitRole::Scroll => "scroll".to_owned(),
        HitRole::ResizeHandle => "resize-handle".to_owned(),
        HitRole::DragHandle => "drag-handle".to_owned(),
        HitRole::Background => "background".to_owned(),
        HitRole::Custom(code) => format!("custom({code})"),
    }
}

fn pointer(intent: PointerIntent) -> String {
    match intent {
        PointerIntent::Auto => "auto".to_owned(),
        PointerIntent::Shape(shape) => format!("{shape:?}"),
        PointerIntent::Hidden => "hidden".to_owned(),
    }
}

fn hit(region: &HitRegion) -> String {
    let flag = |set: bool, ch: char| if set { ch } else { '-' };
    let flags: String = [
        flag(region.visible, 'v'),
        flag(region.pointer_events, 'p'),
        flag(region.hoverable, 'h'),
        flag(region.focusable, 'f'),
        flag(region.enabled, 'e'),
    ]
    .into_iter()
    .collect();
    let mut line = format!(
        " {:?} {} layer={} role={} pointer={} flags={flags} tab={}",
        region.id.as_str(),
        rect(region.area),
        region.layer,
        role(region.role),
        pointer(region.pointer_intent),
        region.tab_order,
    );
    if let Some(scope) = &region.focus_scope {
        let _ = write!(line, " scope={:?}", scope.as_str());
    }
    line
}

fn semantic(region: &SemanticRegion) -> String {
    let mut line = format!(
        " {:?} {} role={:?}",
        region.id,
        rect(region.area),
        region.role
    );
    if let Some(access) = &region.accessibility {
        let text = |name: &str, value: &Option<String>| {
            value
                .as_ref()
                .map(|value| format!(" {name}={value:?}"))
                .unwrap_or_default()
        };
        line.push_str(&text("label", &access.label));
        line.push_str(&text("description", &access.description));
        line.push_str(&text("text", &access.text));
        for (set, name) in [
            (access.sensitive, "sensitive"),
            (access.disabled, "disabled"),
            (access.focused, "focused"),
        ] {
            if set {
                let _ = write!(line, " {name}");
            }
        }
        if let Some(selected) = access.selected {
            let _ = write!(line, " selected={selected}");
        }
        if !access.actions.is_empty() {
            let _ = write!(line, " actions={:?}", access.actions);
        }
    }
    line
}

const fn capture(capture: SelectionCapture) -> &'static str {
    match capture {
        SelectionCapture::Capture => "capture",
        SelectionCapture::Delegate => "delegate",
        SelectionCapture::Disabled => "disabled",
    }
}

fn scope(scope: &SelectionScope) -> String {
    let mut line = format!(" {:?}", scope.id.as_str());
    if let Some(parent) = &scope.parent {
        let _ = write!(line, " parent={:?}", parent.as_str());
    }
    let _ = write!(
        line,
        " area={} init={} capture={} order={} rev={} autoscroll={}",
        rect(scope.area),
        rect(scope.initiation_area),
        capture(scope.capture),
        scope.order,
        scope.revision,
        if scope.auto_scroll.enabled {
            format!("edge{}", scope.auto_scroll.edge_threshold)
        } else {
            format!("off{}", scope.auto_scroll.edge_threshold)
        },
    );
    line
}

fn range(range: &std::ops::Range<usize>) -> String {
    format!("{}..{}", range.start, range.end)
}

fn fragment(fragment: &SelectionFragment) -> String {
    let mut line = format!(
        " frag {:?} scope={:?} content={:?} {} order={} src={}",
        fragment.id.as_str(),
        fragment.scope_id.as_str(),
        fragment.content_id.as_str(),
        rect(fragment.area),
        fragment.order,
        range(&fragment.source_range),
    );
    if let Some(word) = &fragment.word_range {
        let _ = write!(line, " word={}", range(word));
    }
    if let Some(row) = &fragment.line_range {
        let _ = write!(line, " line={}", range(row));
    }
    let _ = write!(line, " rev={}", fragment.revision);
    line
}

fn text_run(run: &SelectionTextRun) -> String {
    let (x, y) = run.origin();
    let visible = run.visible_offsets();
    let cells = run
        .cells()
        .iter()
        .map(|cell| format!("{}+{}:{}..{}", cell.x, cell.width, cell.start, cell.end))
        .collect::<Vec<_>>()
        .join(",");
    format!(
        " run scope={:?} content={:?} origin={x},{y} visible={}..{} order={} rev={} cells=[{cells}]",
        run.scope_id.as_str(),
        run.content_id.as_str(),
        visible.start,
        visible.end,
        run.order,
        run.revision,
    )
}

/// A stable 64-bit FNV-1a digest of image bytes.
fn digest(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

fn image(contribution: &ImageContribution) -> String {
    match contribution {
        ImageContribution::Remove(key) => format!(" remove {:?}", key.as_str()),
        ImageContribution::Present(placement) => {
            let payload = match &placement.payload {
                ImagePayload::Png {
                    bytes,
                    width,
                    height,
                } => format!(
                    "png {width}x{height} {}B {:016x}",
                    bytes.len(),
                    digest(bytes)
                ),
                ImagePayload::Pixels {
                    bytes,
                    width,
                    height,
                    format,
                } => format!(
                    "{} {width}x{height} {}B {:016x}",
                    match format {
                        ImagePixelFormat::Rgb8 => "rgb8",
                        ImagePixelFormat::Rgba8 => "rgba8",
                        ImagePixelFormat::Rgba8Opaque => "rgba8-opaque",
                    },
                    bytes.len(),
                    digest(bytes)
                ),
            };
            let mut line = format!(
                " present {:?} {payload} dest={} fit={}",
                placement.key.as_str(),
                rect(placement.destination),
                match placement.fit {
                    ImageFit::Stretch => "stretch",
                    ImageFit::Contain => "contain",
                },
            );
            if let Some(allocation) = placement.allocation {
                let _ = write!(
                    line,
                    " alloc={},{} {}x{}",
                    allocation.x, allocation.y, allocation.width, allocation.height
                );
            }
            let _ = write!(
                line,
                " clip={} lifecycle={} z={}",
                rect(placement.clip),
                match placement.lifecycle {
                    ImageLifecycle::Frame => "frame",
                    ImageLifecycle::Persistent => "persistent",
                },
                placement.z,
            );
            line
        }
    }
}

/// One GPU layer: identity, contents, place and layering. The source is not readable here.
fn gpu_layer(layer: &crate::gpu_layer::PreparedLayer) -> String {
    let bounds = layer.bounds();
    format!(
        " {:?} generation={} bounds={},{} {}x{} visible=[{}] images-before={} natives-before={}",
        layer.key().as_str(),
        layer.generation(),
        bounds.x,
        bounds.y,
        bounds.width,
        bounds.height,
        layer
            .visible()
            .iter()
            .map(|area| rect(*area))
            .collect::<Vec<_>>()
            .join(" "),
        layer.image_boundary(),
        layer.native_boundary(),
    )
}

/// One native draw: its path, projection, picture, layering and hidden cells.
fn native_picture(draw: &crate::native_picture::NativePicture) -> String {
    let projection = draw.mapping().terminal_projection();
    let matrix = projection
        .matrix()
        .iter()
        .map(|value| format!("{value}"))
        .collect::<Vec<_>>()
        .join(",");
    let picture = draw.picture();
    let mut cells = String::new();
    let bounds = picture.bounds();
    for y in bounds.y..bounds.bottom() {
        for x in bounds.x..bounds.right() {
            if let Some(cell) = picture.buffer().get(Point::new(x, y)) {
                let _ = write!(
                    cells,
                    "{}:{:?}:{:?};",
                    cell.symbol.as_str(),
                    cell.style,
                    picture.coverage_at(Point::new(x, y))
                );
            }
        }
    }
    let mut under = String::new();
    for run in draw.underlays() {
        for x in run.x..run.right() {
            if let Some(cell) = draw.under_cell(Point::new(x, run.y)) {
                let _ = write!(under, "{}:{:?};", cell.symbol.as_str(), cell.style);
            }
        }
    }
    let underlays = if draw.underlays().is_empty() {
        String::new()
    } else {
        format!(
            " underlays=[{}] under={:016x}",
            draw.underlays()
                .iter()
                .map(|run| rect(*run))
                .collect::<Vec<_>>()
                .join(" "),
            digest(under.as_bytes())
        )
    };
    format!(
        " path={} class={:?} matrix=[{matrix}] picture={} cells={:016x} visible={} images-before={} hidden=[{}]{underlays}",
        match draw.path() {
            crate::native_picture::PicturePath::Cells => "cells",
            crate::native_picture::PicturePath::Native => "native",
            crate::native_picture::PicturePath::Pixels => "pixels",
        },
        projection.class(),
        rect(picture.bounds()),
        digest(cells.as_bytes()),
        rect(draw.visible()),
        draw.image_boundary(),
        draw.hidden()
            .iter()
            .map(|run| rect(*run))
            .collect::<Vec<_>>()
            .join(" "),
    )
}

/// Serialize `prepared` as a native presenter sees it.
///
/// It is presented by the [`crate::native_picture::ReferencePresenter`] with `capabilities` at
/// `metrics`. The snapshot holds the cells (as
/// [`buffer_snapshot`]), every native draw, which source shows at each cell's centre (`.` the
/// cells, `N` a native draw, `P` the pixel fallback) and a digest of the pixels.
#[must_use]
pub fn native_presentation_snapshot(
    prepared: &crate::presentation::PreparedPresentation,
    capabilities: crate::native_picture::PictureCapabilities,
    metrics: crate::native_picture::PixelMetrics,
) -> String {
    use crate::native_picture::{Provenance, ReferencePresenter};
    let mut out = buffer_snapshot(prepared.buffer());
    section(
        &mut out,
        "native-pictures",
        prepared.native_pictures().iter().map(native_picture),
    );
    let presented = ReferencePresenter::new(metrics, capabilities).present(prepared);
    let area = presented.area();
    let _ = writeln!(
        out,
        "[reference] capabilities={:?} pixel-fallback={} cell={}x{} pixels={}x{} digest={:016x}",
        capabilities.native,
        capabilities.pixel_fallback,
        metrics.cell_width,
        metrics.cell_height,
        presented.image().width(),
        presented.image().height(),
        digest(presented.image().rgba()),
    );
    for y in area.y..area.bottom() {
        let row: String = (area.x..area.right())
            .map(|x| match presented.provenance(Point::new(x, y)) {
                Some(Provenance::Native) => 'N',
                Some(Provenance::Pixels) => 'P',
                Some(Provenance::Cell) | None => '.',
            })
            .collect();
        let _ = writeln!(out, " {row}");
    }
    out
}

/// Write `[name]` and its lines, or nothing when there are none.
fn section(out: &mut String, name: &str, lines: impl IntoIterator<Item = String>) {
    let mut lines = lines.into_iter().peekable();
    if lines.peek().is_none() {
        return;
    }
    let _ = writeln!(out, "[{name}]");
    for line in lines {
        let _ = writeln!(out, "{line}");
    }
}

fn write_metadata(out: &mut String, frame: &Frame<'_>) {
    let _ = writeln!(out, "[frame]");
    let _ = writeln!(
        out,
        " cursor={}",
        frame.cursor().map_or_else(
            || "none".to_owned(),
            |cursor| format!(
                "{} {}",
                point(cursor.position),
                if cursor.visible { "visible" } else { "hidden" }
            )
        )
    );
    let _ = writeln!(
        out,
        " focus-scope={}",
        frame.focus_scope().map_or_else(
            || "none".to_owned(),
            |scope| format!("{:?}", scope.as_str())
        )
    );
    let _ = writeln!(out, " images-declared={}", frame.images_declared());
    let _ = writeln!(
        out,
        " clock={}",
        if frame.clock().is_some() {
            "present"
        } else {
            "none"
        }
    );
    section(out, "hits", frame.hits().regions().iter().map(hit));
    section(
        out,
        "semantics",
        frame.semantics().regions().iter().map(semantic),
    );
    write_selection(out, frame.selection());
    write_presentation(out, frame);
}

fn write_selection(out: &mut String, selection: &crate::selection::SelectionScene) {
    section(
        out,
        "selection-scopes",
        selection.scopes().iter().map(scope),
    );
    // Content in registration order: eager fragments interleaved with text runs, as registered.
    let mut content = Vec::new();
    let eager = selection.eager_fragments();
    let mut next = 0;
    for (position, run) in selection.text_runs() {
        content.extend(eager[next..*position].iter().map(fragment));
        next = *position;
        content.push(text_run(run));
    }
    content.extend(eager[next..].iter().map(fragment));
    if !content.is_empty() {
        content.insert(
            0,
            format!(" materialized-fragments={}", selection.fragments().len()),
        );
    }
    section(out, "selection-content", content);
}

/// Images, occlusions, links, damage, scroll hints, moves, and availability declarations.
fn write_presentation(out: &mut String, frame: &Frame<'_>) {
    section(out, "images", frame.images().iter().map(image));
    section(
        out,
        "native-pictures",
        frame.native_pictures().iter().map(native_picture),
    );
    section(out, "gpu-layers", frame.gpu_layers().iter().map(gpu_layer));
    section(
        out,
        "occlusions",
        frame
            .occlusions()
            .iter()
            .map(|(before, area)| format!(" before-image={before} {}", rect(*area))),
    );
    section(
        out,
        "links",
        frame.links().iter().map(|(key, link)| {
            let mut line = format!(" {:08x} {:?}", key.get(), link.uri);
            if let Some(id) = &link.id {
                let _ = write!(line, " id={id:?}");
            }
            line
        }),
    );
    section(
        out,
        "damage",
        frame
            .damage_regions()
            .iter()
            .map(|area| format!(" {}", rect(*area))),
    );
    section(
        out,
        "scroll-hints",
        frame
            .scroll_hints()
            .iter()
            .map(|(area, rows)| format!(" {} rows={rows}", rect(*area))),
    );
    section(
        out,
        "moves",
        frame
            .moves()
            .iter()
            .map(|(area, rows)| format!(" {} rows={rows}", rect(*area))),
    );
    section(
        out,
        "metadata-availability",
        frame.metadata_availability().iter().map(|declaration| {
            format!(
                " {} selection={} semantics={}",
                rect(declaration.area),
                declaration.selection,
                declaration.semantics
            )
        }),
    );
}

fn spans(spans: &crate::frame::WrittenSpans) -> Vec<String> {
    spans
        .spans()
        .map(|(y, columns)| format!("{y:>3} {}", range_u16(&columns)))
        .collect()
}

fn range_u16(range: &std::ops::Range<u16>) -> String {
    format!("{}..{}", range.start, range.end)
}

/// The tracking sections: `[written]`, `[painted]` and `[over]`, each only when tracked.
fn write_tracking(out: &mut String, frame: &Frame<'_>) {
    let tracking = frame.tracking();
    if let Some(written) = tracking.written {
        let mut lines = vec![" tracked".to_owned()];
        lines.extend(spans(written));
        section(out, "written", lines);
    }
    if let Some(painted) = tracking.painted {
        let mut lines = vec![if tracking.moved_painted {
            " tracked moved-painted (not reported)".to_owned()
        } else {
            " tracked".to_owned()
        }];
        lines.extend(spans(painted));
        section(out, "painted", lines);
    }
    if let Some(over) = tracking.over {
        let area = over.area();
        let mut lines = vec![format!(
            " area={} changes-only={}",
            rect(area),
            tracking.changes_only
        )];
        let mut marked = 0_usize;
        for y in area.y..area.bottom() {
            // The marks, with the spill the changes take in when they are taken.
            let mut row = vec![false; usize::from(area.width)];
            for run in over.runs(y) {
                for x in run {
                    row[usize::from(x - area.x)] = true;
                }
            }
            for point in tracking.pending_spill {
                if point.y == y && area.x <= point.x && point.x < area.right() {
                    row[usize::from(point.x - area.x)] = true;
                }
            }
            let mut runs = Vec::new();
            let mut column = 0;
            while let Some(start) = row[column..].iter().position(|dirty| *dirty) {
                let start = column + start;
                let end = row[start..]
                    .iter()
                    .position(|dirty| !*dirty)
                    .map_or(row.len(), |length| start + length);
                marked += end - start;
                let to = |offset: usize| area.x + u16::try_from(offset).unwrap_or(u16::MAX);
                runs.push(range_u16(&(to(start)..to(end))));
                column = end;
            }
            if !runs.is_empty() {
                lines.push(format!("{y:>3} {}", runs.join(" ")));
            }
        }
        lines.insert(1, format!(" marked={marked}"));
        for moved in &over.moves {
            lines.push(format!(
                " move {} rows={} clean-edges={}",
                rect(moved.area),
                moved.rows,
                moved.clean_edges
            ));
        }
        section(out, "over", lines);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        buffer_snapshot, frame_snapshot, track_paint_over, track_writes, tracking_snapshot,
    };
    use crate::buffer::Buffer;
    use crate::frame::Frame;
    use crate::geometry::{Point, Rect};
    use crate::hit::{HitRegion, HitRole};
    use crate::image::{
        ImageContribution, ImageFit, ImageKey, ImageLifecycle, ImagePayload, ImagePlacement,
    };
    use crate::paint::{LocalRect, PaintCx};
    use crate::pointer::{PointerIntent, PointerShape};
    use crate::selection::{SelectionCell, SelectionFragment, SelectionScope, SelectionTextRun};
    use crate::semantic::{SemanticAccessibility, SemanticAction, SemanticRegion};
    use crate::style::{Color, Modifier, Style};

    fn paint_everything(cx: &mut PaintCx<'_, '_>) {
        let link = cx.link("https://example.com/a", Some("a"));
        let mut linked = Style::new().fg(Color::Rgb(1, 2, 3)).bg(Color::Indexed(7));
        if let Some(link) = link {
            linked = linked.link(link);
        }
        cx.set_cell(0, 0, "a", linked);
        cx.set_cell(1, 0, "界", Style::new().add_modifier(Modifier::BOLD));
        cx.set_cell(
            3,
            0,
            "e\u{301}",
            Style::new()
                .add_modifier(Modifier::UNDERLINE | Modifier::UNDERLINE_CURLY)
                .underline_color(Color::BrightCyan),
        );
        cx.set_cursor_local(2, 1, true);
        cx.set_focus_scope(Some("dialog".into()));
        cx.push_hit(
            HitRegion::new("button", Rect::new(0, 1, 3, 1))
                .layer(2)
                .role(HitRole::Custom(9))
                .pointer_intent(PointerIntent::Shape(PointerShape::Pointer))
                .hoverable(true)
                .focusable(true)
                .tab_order(-1),
        );
        let mut label = SemanticRegion::new("label", Rect::new(0, 0, 4, 1), "text");
        label.accessibility = Some(SemanticAccessibility {
            label: Some("Label".to_owned()),
            selected: Some(true),
            actions: vec![SemanticAction::Activate],
            ..SemanticAccessibility::default()
        });
        cx.push_semantic(label);
        cx.push_selection_scope(SelectionScope::new("doc", Rect::new(0, 0, 6, 3)));
        cx.push_selection_fragment(SelectionFragment::new(
            "doc",
            "body",
            Rect::new(0, 2, 1, 1),
            0,
            0..1,
        ));
        cx.push_selection_text_run(SelectionTextRun::new(
            "doc",
            "body",
            Point::new(1, 2),
            1,
            vec![
                SelectionCell::new(0, 1, 1..2),
                SelectionCell::new(1, 2, 2..5),
            ]
            .into(),
        ));
        cx.push_image(ImageContribution::Present(ImagePlacement {
            key: ImageKey::new("img"),
            payload: ImagePayload::Png {
                bytes: vec![1, 2, 3].into(),
                width: 4,
                height: 2,
            },
            destination: Rect::new(4, 1, 2, 1),
            fit: ImageFit::Stretch,
            allocation: None,
            clip: Rect::new(4, 1, 2, 1),
            lifecycle: ImageLifecycle::Frame,
            z: -1,
        }));
        cx.occlude_images(LocalRect::new(5, 1, 1, 1));
        cx.push_damage(LocalRect::new(0, 0, 2, 1));
        cx.hint_scroll(LocalRect::new(0, 0, 6, 3), 1);
    }

    #[test]
    fn snapshot_covers_cells_and_every_metadata_channel() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 6, 3));
        let mut frame = Frame::new(&mut buffer);
        paint_everything(&mut PaintCx::new(&mut frame));
        let snapshot = frame_snapshot(&frame);
        let expected = [
            "area 0,0 6x3",
            "[text]",
            "  0|a界e\u{301}  |",
            "  1|      |",
            "  2|      |",
            "[cells]",
            "  0 1:w2\"界\" 2:cont 3:w1\"e\\u{301}\"",
            "[styles]",
            " s0 fg=#010203 bg=i7 link=",
        ];
        for (line, want) in snapshot.lines().zip(expected) {
            assert!(line.starts_with(want), "{line:?} vs {want:?}\n{snapshot}");
        }
        for needle in [
            "s1 mod=bold",
            "s2 mod=underline+ul-curly ul=bright-cyan",
            "s3 plain",
            "  0 s0*1 s1*2 s2*1 s3*2",
            " cursor=2,1 visible",
            " focus-scope=\"dialog\"",
            " \"button\" 0,1 3x1 layer=2 role=custom(9) pointer=Pointer flags=vphfe tab=-1 scope=\"dialog\"",
            " \"label\" 0,0 4x1 role=\"text\" label=\"Label\" selected=true actions=[Activate]",
            " \"doc\" area=0,0 6x3 init=0,0 6x3 capture=capture order=0 rev=0 autoscroll=edge1",
            " materialized-fragments=3",
            " frag \"body:0:0:1\" scope=\"doc\" content=\"body\" 0,2 1x1 order=0 src=0..1 rev=0",
            " run scope=\"doc\" content=\"body\" origin=1,2 visible=0..5 order=1 rev=0 cells=[0+1:1..2,1+2:2..5]",
            " present \"img\" png 4x2 3B ",
            " dest=4,1 2x1 fit=stretch clip=4,1 2x1 lifecycle=frame z=-1",
            "[occlusions]\n before-image=1 5,1 1x1",
            "\"https://example.com/a\" id=\"a\"",
            "[damage]\n 0,0 2x1",
            "[scroll-hints]\n 0,0 6x3 rows=1",
        ] {
            assert!(
                snapshot.contains(needle),
                "missing {needle:?} in\n{snapshot}"
            );
        }
    }

    #[test]
    fn snapshots_are_deterministic_and_distinguish_every_cell_field() {
        let paint = |style: Style, symbol: &str| {
            let mut buffer = Buffer::empty(Rect::new(0, 0, 3, 1));
            let mut frame = Frame::new(&mut buffer);
            PaintCx::new(&mut frame).set_cell(0, 0, symbol, style);
            frame_snapshot(&frame)
        };
        let base = paint(Style::new(), "x");
        assert_eq!(base, paint(Style::new(), "x"));
        for (style, symbol) in [
            (Style::new().fg(Color::Default), "x"),
            (Style::new().bg(Color::Black), "x"),
            (Style::new().add_modifier(Modifier::DIM), "x"),
            (Style::new().underline_color(Color::Red), "x"),
            (Style::new(), "y"),
            (Style::new(), "xy"),
            (Style::new(), "界"),
        ] {
            assert_ne!(base, paint(style, symbol), "{style:?} {symbol:?}");
        }
    }

    #[test]
    fn moves_and_availability_are_recorded() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 4, 4));
        let mut frame = Frame::new(&mut buffer);
        {
            let mut cx = PaintCx::new(&mut frame);
            cx.write_symbols(0, 3, "zz");
            cx.move_cells(LocalRect::new(0, 0, 4, 4), 1);
            cx.declare_metadata_availability(LocalRect::new(0, 0, 2, 2), true, false);
            cx.declare_images();
        }
        let snapshot = frame_snapshot(&frame);
        assert!(snapshot.contains("[moves]\n 0,0 4x4 rows=1"), "{snapshot}");
        assert!(
            snapshot.contains("[metadata-availability]\n 0,0 2x2 selection=true semantics=false"),
            "{snapshot}"
        );
        assert!(snapshot.contains(" images-declared=true"), "{snapshot}");
        assert!(buffer_snapshot(frame.buffer()).contains("  2|zz  |"));
    }

    #[test]
    fn tracking_is_absent_unless_turned_on() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 4, 2));
        let mut frame = Frame::new(&mut buffer);
        PaintCx::new(&mut frame).write_symbols(0, 0, "ab");
        let snapshot = frame_snapshot(&frame);
        for section in ["[written]", "[painted]", "[over]"] {
            assert!(!snapshot.contains(section), "{snapshot}");
        }
        assert_eq!(tracking_snapshot(&frame), "");
    }

    #[test]
    fn written_and_painted_spans_are_recorded() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 8, 4));
        let mut frame = Frame::new(&mut buffer);
        track_writes(&mut frame);
        PaintCx::new(&mut frame).write_symbols(2, 1, "ab");
        let snapshot = frame_snapshot(&frame);
        // A write's span widens by the wide-grapheme repair it may do beside it.
        assert!(
            snapshot.contains("[written]\n tracked\n  1 1..6\n"),
            "{snapshot}"
        );
        assert!(
            snapshot.contains("[painted]\n tracked\n  1 1..6\n"),
            "{snapshot}"
        );
        assert_eq!(
            tracking_snapshot(&frame),
            snapshot[snapshot.find("[written]").unwrap()..]
        );

        // A move over painted cells leaves the painted spans unreported, and is written.
        PaintCx::new(&mut frame).move_cells(LocalRect::new(0, 0, 8, 4), 1);
        let snapshot = frame_snapshot(&frame);
        assert!(
            snapshot.contains("[written]\n tracked\n  0 0..8\n  1 0..8\n  2 0..8\n  3 0..8\n"),
            "{snapshot}"
        );
        assert!(
            snapshot.contains("[painted]\n tracked moved-painted (not reported)\n"),
            "{snapshot}"
        );
    }

    #[test]
    fn a_write_the_frame_is_not_told_about_changes_the_snapshot() {
        // A replay that writes cells without reporting them must not match a paint.
        let paint = |report: bool| {
            let mut buffer = Buffer::empty(Rect::new(0, 0, 4, 1));
            let mut frame = Frame::new(&mut buffer);
            track_writes(&mut frame);
            frame
                .buffer_for_write()
                .set_cell(Point::new(1, 0), "x", Style::new());
            if report {
                frame.wrote(Rect::new(1, 0, 1, 1));
            }
            frame_snapshot(&frame)
        };
        let (reported, silent) = (paint(true), paint(false));
        assert_eq!(buffer_snapshot_of(&reported), buffer_snapshot_of(&silent));
        assert_ne!(reported, silent);
    }

    /// The cells part of a frame snapshot.
    fn buffer_snapshot_of(snapshot: &str) -> &str {
        &snapshot[..snapshot.find("[frame]").unwrap()]
    }

    #[test]
    fn paint_over_records_only_the_cells_that_change() {
        let area = Rect::new(0, 0, 6, 3);
        let mut buffer = Buffer::empty(area);
        let paint = |cx: &mut PaintCx<'_, '_>, text: &str| {
            cx.replace_ascii_run(0, 0, text.as_bytes(), Style::new());
            cx.fill(LocalRect::new(0, 1, 6, 1), "-", Style::new());
        };
        paint(&mut PaintCx::new(&mut Frame::new(&mut buffer)), "abcd");
        let mut frame = Frame::new(&mut buffer);
        track_paint_over(&mut frame);
        paint(&mut PaintCx::new(&mut frame), "abXd");
        let snapshot = frame_snapshot(&frame);
        assert!(
            snapshot.contains("[over]\n area=0,0 6x3 changes-only=true\n marked=1\n  0 2..3\n"),
            "{snapshot}"
        );

        // A move is recorded with its edges, and carries the marks with the cells.
        PaintCx::new(&mut frame).move_cells(LocalRect::new(0, 0, 6, 3), -1);
        let snapshot = tracking_snapshot(&frame);
        assert!(
            snapshot.contains(" marked=1\n  1 2..3\n move 0,0 6x3 rows=-1 clean-edges=true\n"),
            "{snapshot}"
        );
    }

    #[test]
    fn paint_over_records_the_wide_grapheme_spill() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 4, 1));
        PaintCx::new(&mut Frame::new(&mut buffer)).set_cell(1, 0, "界", Style::new());
        let mut frame = Frame::new(&mut buffer);
        track_paint_over(&mut frame);
        // Writing over the continuation blanks the leader beside it: spilled, not asked for.
        PaintCx::new(&mut frame).set_cell(2, 0, "x", Style::new());
        let snapshot = tracking_snapshot(&frame);
        assert!(snapshot.contains("  0 1..3\n"), "{snapshot}");
    }

    #[test]
    fn control_and_backslash_symbols_stay_on_one_line() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 2, 1));
        buffer.set_cell(Point::new(0, 0), "\\", Style::new());
        let snapshot = buffer_snapshot(&buffer);
        assert!(snapshot.contains("  0|\\\\ |"), "{snapshot}");
    }
}
