//! What the Canvas backend's native layer shows for a frame, decided without a DOM so it is
//! tested natively: one element per drawable native draw (its texture, CSS `matrix3d`,
//! `clip-path` and z-index), the images stacked above draws, which element changes from one
//! frame to the next, which cached textures to evict to stay within a byte budget, and when
//! the committed Canvas may be repainted incrementally.
//!
//! Z-order interleaves draws and images by paint order: draw `i` sits at `2 i + 2`, and an
//! image with `n` draws below it at `2 n + 1`, so it lies over those draws and under the
//! next. Images with no draw below stay on the Canvas, under every draw.
use bmux_tui::{
    geometry::{Point, Rect},
    image::ImagePlacement,
    native_picture::PictureCapabilities,
};

use crate::BrowserFrame;

/// Bytes (RGBA) of picture textures kept for reuse by identity across frames.
pub const TEXTURE_BUDGET: u64 = 128 << 20;
/// Bytes (RGBA) the per-draw elements of one frame may hold; draws beyond it show their
/// fallback cells, which the Canvas always paints.
pub const ELEMENT_BUDGET: u64 = 256 << 20;

/// The pixel size of a Canvas surface `columns` by `rows` cells, or `None` when it is empty or
/// exceeds the browser's Canvas allocation limit.
#[must_use]
pub fn surface(columns: u16, rows: u16, cell_width: f64, cell_height: f64) -> Option<(u32, u32)> {
    let width = (f64::from(columns) * cell_width).ceil();
    let height = (f64::from(rows) * cell_height).ceil();
    if !(1.0..=16_384.0).contains(&width)
        || !(1.0..=16_384.0).contains(&height)
        || width * height > 16_777_216.0
    {
        return None;
    }
    // Bounded finite values above make these integer conversions exact.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // range checked above
    Some((width as u32, height as u32))
}

/// The RGBA bytes of a surface.
#[must_use]
pub fn surface_bytes((width, height): (u32, u32)) -> u64 {
    u64::from(width) * u64::from(height) * 4
}

/// One native draw's element: the picture texture it shows and how it is placed.
#[derive(Clone, Debug, PartialEq)]
pub struct DrawElement {
    /// Its index in the frame's native draws.
    pub draw: usize,
    /// The picture's identity.
    pub picture: String,
    /// The texture's pixel size.
    pub size: (u32, u32),
    /// The CSS `transform` value.
    pub transform: String,
    /// The CSS `clip-path` value.
    pub clip: String,
    pub z: usize,
    /// The cells drawn under the picture along its edges, when it has any.
    pub underlay: Option<UnderlayElement>,
}

/// The cells under a draw's picture along its edges: a canvas over its visible cells, drawn
/// in the draw's element under the picture (and clipped with it).
#[derive(Clone, Debug, PartialEq)]
pub struct UnderlayElement {
    /// The visible cells it covers, in frame cells relative to the frame's origin.
    pub cells: Rect,
    /// Its top left in Canvas pixels.
    pub origin: (f64, f64),
    /// Its pixel size.
    pub size: (u32, u32),
    /// The cells to paint (the visible cells' buffer) and which of them.
    pub under: std::sync::Arc<bmux_tui::buffer::Buffer>,
    pub runs: Vec<Rect>,
    /// What it shows, to repaint only when that changes.
    pub key: String,
}

/// One image shown above native draws, in the native layer.
#[derive(Clone, Debug, PartialEq)]
pub struct ImageElement {
    /// The placement (and its index in the frame's image scene).
    pub placement: ImagePlacement,
    pub index: usize,
    pub z: usize,
}

/// What the native layer shows for one frame.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LayerPlan {
    pub draws: Vec<DrawElement>,
    pub images: Vec<ImageElement>,
    /// The cursor, in Canvas pixels (left, top, width, height) with its `z-index`, when it
    /// lies where a shown draw covers the Canvas: drawn above the layer there, since the
    /// Canvas's own cursor is under the draw.
    pub cursor: Option<([f64; 4], usize)>,
}

impl LayerPlan {
    /// Lay out `frame`'s native draws for a presenter declaring `capabilities` at the given
    /// cell metrics. Draws it cannot show (not drawable, behind the horizon, nowhere visible,
    /// too large a texture, beyond [`ELEMENT_BUDGET`]) are left to their fallback cells; the
    /// budget counts each draw's texture and its underlay canvas, and an underlay beyond it
    /// is left out (the draw's edge cells then show over their fallback).
    #[must_use]
    pub fn new(
        frame: &BrowserFrame,
        capabilities: PictureCapabilities,
        cell_width: f64,
        cell_height: f64,
    ) -> Self {
        let area = frame.buffer().area();
        let origin = Point::new(area.x, area.y);
        let mut bytes = 0;
        let mut draws = Vec::new();
        for (index, draw) in frame.native_pictures().iter().enumerate() {
            if !draw.drawable(capabilities) {
                continue;
            }
            let bounds = draw.picture().bounds();
            let (Some(matrix), Some(clip), Some(size)) = (
                draw.css_matrix3d(origin, cell_width, cell_height),
                draw.clip_path_data(origin, cell_width, cell_height),
                surface(bounds.width, bounds.height, cell_width, cell_height),
            ) else {
                continue;
            };
            if bytes + surface_bytes(size) > ELEMENT_BUDGET {
                continue;
            }
            bytes += surface_bytes(size);
            let matrix = matrix.map(|value| value.to_string()).join(",");
            let underlay = draw
                .under()
                .zip(Some(draw.underlays()))
                .and_then(|(under, runs)| {
                    let visible = draw.visible();
                    let size = surface(visible.width, visible.height, cell_width, cell_height)?;
                    let mut key = format!("{visible:?}");
                    for run in runs {
                        for x in run.x..run.right() {
                            if let Some(cell) = under.get(Point::new(x, run.y)) {
                                key.push_str(&format!(
                                    "|{x},{}:{}:{:?}",
                                    run.y,
                                    cell.symbol.as_str(),
                                    cell.style
                                ));
                            }
                        }
                    }
                    Some(UnderlayElement {
                        cells: visible,
                        origin: (
                            f64::from(visible.x - origin.x) * cell_width,
                            f64::from(visible.y - origin.y) * cell_height,
                        ),
                        size,
                        under: std::sync::Arc::new(under.clone()),
                        runs: runs.to_vec(),
                        key,
                    })
                })
                // Its canvas counts toward the budget too; without room the draw is still
                // shown, its edge cells over their fallback.
                .filter(|underlay| bytes + surface_bytes(underlay.size) <= ELEMENT_BUDGET);
            if let Some(underlay) = &underlay {
                bytes += surface_bytes(underlay.size);
            }
            draws.push(DrawElement {
                draw: index,
                picture: draw.picture().id().to_owned(),
                size,
                transform: format!("matrix3d({matrix})"),
                clip: format!("path(\"{clip}\")"),
                z: 2 * index + 2,
                underlay,
            });
        }
        let images = if frame.native_pictures().is_empty() {
            Vec::new()
        } else {
            frame
                .image_scene()
                .placements()
                .enumerate()
                .filter_map(|(index, placement)| {
                    let below = frame.image_layers().get(index).copied().unwrap_or(0);
                    (below > 0 && !placement.clip.intersection(area).is_empty()).then(|| {
                        ImageElement {
                            placement: placement.clone(),
                            index,
                            z: 2 * usize::from(below) + 1,
                        }
                    })
                })
                .collect()
        };
        let cursor = frame
            .cursor()
            .filter(|cursor| cursor.visible && area.contains(cursor.position))
            .filter(|cursor| {
                draws
                    .iter()
                    .any(|element| frame.native_pictures()[element.draw].shows(cursor.position))
            })
            .map(|cursor| {
                let z = draws
                    .iter()
                    .map(|element| element.z)
                    .chain(images.iter().map(|image| image.z))
                    .max()
                    .unwrap_or(0)
                    + 1;
                (
                    cursor_rect(cursor.position, origin, cell_width, cell_height),
                    z,
                )
            });
        Self {
            draws,
            images,
            cursor,
        }
    }
}

/// The cursor bar the Canvas draws at cell `position`: the cell's bottom two pixels, in
/// Canvas pixels relative to `origin` (the frame's top left cell).
#[must_use]
pub fn cursor_rect(position: Point, origin: Point, cell_width: f64, cell_height: f64) -> [f64; 4] {
    [
        f64::from(position.x - origin.x) * cell_width,
        f64::from(position.y - origin.y + 1) * cell_height - 2.0,
        cell_width,
        2.0,
    ]
}

/// What a retained draw element shows, to update only what changed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ElementState {
    /// The picture and cell metrics its canvas holds the texture of.
    pub source: Option<(String, [u64; 2])>,
    pub size: (u32, u32),
    /// The frame's pixel size (the wrapper's size).
    pub bounds: (u32, u32),
    pub transform: String,
    pub clip: String,
    pub z: usize,
    /// The underlay it shows ([`UnderlayElement::key`]) and where.
    pub underlay: Option<(String, (u32, u32))>,
}

/// Which parts of a retained element a frame changes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ElementUpdate {
    /// Copy the texture into its canvas (a different picture or metrics).
    pub repaint: bool,
    /// Resize its canvas (which clears it) before the copy.
    pub resize: bool,
    pub bounds: bool,
    pub transform: bool,
    pub clip: bool,
    pub z: bool,
    /// Repaint (or remove) its underlay.
    pub underlay: bool,
}

impl ElementUpdate {
    /// What changes from `old` to show `element` in a frame `bounds` pixels large, at
    /// `metrics` (the cell size's bits).
    #[must_use]
    pub fn between(
        old: &ElementState,
        element: &DrawElement,
        bounds: (u32, u32),
        metrics: [u64; 2],
    ) -> Self {
        let source_changed = old.source.as_ref().map(|(id, at)| (id.as_str(), *at))
            != Some((&element.picture, metrics));
        Self {
            repaint: source_changed || old.size != element.size,
            resize: old.size != element.size,
            bounds: old.bounds != bounds,
            transform: old.transform != element.transform,
            clip: old.clip != element.clip,
            z: old.z != element.z,
            underlay: old.underlay != underlay_state(element),
        }
    }
}

fn underlay_state(element: &DrawElement) -> Option<(String, (u32, u32))> {
    element
        .underlay
        .as_ref()
        .map(|underlay| (underlay.key.clone(), underlay.size))
}

impl ElementState {
    /// The state after showing `element`.
    #[must_use]
    pub fn of(element: &DrawElement, bounds: (u32, u32), metrics: [u64; 2]) -> Self {
        Self {
            source: Some((element.picture.clone(), metrics)),
            size: element.size,
            bounds,
            transform: element.transform.clone(),
            clip: element.clip.clone(),
            z: element.z,
            underlay: underlay_state(element),
        }
    }
}

/// The textures to evict, least recently used first, so `incoming` more bytes fit within
/// `budget` beside what `cached` (identity, bytes, last use) holds.
#[must_use]
pub fn evictions<'a>(
    cached: impl IntoIterator<Item = (&'a str, u64, u64)>,
    incoming: u64,
    budget: u64,
) -> Vec<String> {
    let mut cached: Vec<_> = cached.into_iter().collect();
    let mut total: u64 = cached.iter().map(|(_, bytes, _)| bytes).sum::<u64>() + incoming;
    cached.sort_by_key(|(_, _, used)| *used);
    let mut evicted = Vec::new();
    for (id, bytes, _) in cached {
        if total <= budget {
            break;
        }
        total -= bytes;
        evicted.push(id.to_owned());
    }
    evicted
}

/// Whether the Canvas showing `base` may be repainted incrementally (only changed cells) to
/// show `frame`: the same grid and the same images on the Canvas. Images or their stacking
/// against native draws changing need a full repaint, since images move between the Canvas
/// and the native layer.
#[must_use]
pub fn incremental(base: &BrowserFrame, frame: &BrowserFrame) -> bool {
    base.buffer().area() == frame.buffer().area()
        && base.image_scene() == frame.image_scene()
        && base.image_layers() == frame.image_layers()
}

#[cfg(test)]
mod tests {
    use bmux_tui::{
        damage::Damage,
        geometry::Rect,
        image::{
            ImageContribution, ImageFit, ImageKey, ImageLifecycle, ImagePayload, ImagePixelFormat,
        },
        native_picture::NativeProjections,
        paint::{LocalRect, PaintCx},
        picture::{Picture, PictureRecording},
        presentation::PresentationState,
        projection::Projection,
        style::{Color, Style},
    };

    use super::*;

    const AREA: Rect = Rect::new(0, 0, 40, 14);
    const PROJECTIVE: PictureCapabilities =
        PictureCapabilities::native(NativeProjections::Projective);
    const METRICS: [u64; 2] = [8_f64.to_bits(), 16_f64.to_bits()];

    fn card(fill: &str) -> Picture {
        PictureRecording::new(Rect::new(0, 0, 10, 4))
            .record(|cx| {
                cx.fill(
                    LocalRect::new(0, 0, 10, 4),
                    fill,
                    Style::new().bg(Color::Blue),
                );
            })
            .expect("the card records")
    }

    fn image(key: &str, x: u16) -> ImagePlacement {
        ImagePlacement {
            key: ImageKey::new(key),
            payload: ImagePayload::Pixels {
                bytes: vec![9, 9, 9, 255].into(),
                width: 1,
                height: 1,
                format: ImagePixelFormat::Rgba8,
            },
            destination: Rect::new(x, 12, 2, 1),
            fit: ImageFit::default(),
            allocation: None,
            clip: AREA,
            lifecycle: ImageLifecycle::Frame,
            z: 0,
        }
    }

    /// The card scaled and moved right by `shift` cells, an image below it and one above it
    /// (when `above`), prepared for `capabilities`.
    fn frame(
        capabilities: PictureCapabilities,
        picture: &Picture,
        shift: i64,
        above: bool,
        revision: u64,
    ) -> BrowserFrame {
        let mut state = PresentationState::new(AREA);
        state.set_picture_capabilities(capabilities);
        let picture = picture.clone();
        let prepared = state
            .prepare(Damage::Full, move |cx: &mut PaintCx<'_, '_>| {
                cx.fill(LocalRect::terminal(AREA), ".", Style::new());
                cx.push_image(ImageContribution::Present(image("below", 0)));
                let projection = Projection::scale(1.5).unwrap().offset_by(shift, 1);
                cx.draw_picture_projected(&picture, &projection).unwrap();
                if above {
                    cx.push_image(ImageContribution::Present(image("above", 30)));
                }
            })
            .expect("prepared");
        BrowserFrame::from_prepared_in_generation("layer", revision, &prepared).expect("frame")
    }

    /// The card rotated over a field of cells, with the cursor at `cursor` when given.
    fn rotated(cursor: Option<Point>) -> BrowserFrame {
        let mut state = PresentationState::new(AREA);
        state.set_picture_capabilities(PROJECTIVE);
        let picture = card("#");
        let prepared = state
            .prepare(Damage::Full, move |cx: &mut PaintCx<'_, '_>| {
                cx.fill(LocalRect::terminal(AREA), ".", Style::new().fg(Color::Red));
                let projection = Projection::rotate(0.3).unwrap().offset_by(12, 2);
                cx.draw_picture_projected(&picture, &projection).unwrap();
                if let Some(cursor) = cursor {
                    cx.set_cursor(cursor, true);
                }
            })
            .expect("prepared");
        BrowserFrame::from_prepared_in_generation("layer", 1, &prepared).expect("frame")
    }

    /// A rotated draw's element carries the cells under its picture along its edges, placed
    /// over its visible cells; the cursor is drawn above the layer exactly where a shown draw
    /// covers it.
    #[test]
    fn edges_carry_their_underlays_and_the_cursor_shows_above_draws() {
        let frame = rotated(None);
        let [draw] = frame.native_pictures() else {
            panic!("one draw");
        };
        assert!(
            !draw.underlays().is_empty(),
            "a rotated draw has edge underlays"
        );
        let plan = LayerPlan::new(&frame, PROJECTIVE, 8.0, 16.0);
        let underlay = plan.draws[0]
            .underlay
            .as_ref()
            .expect("an underlay element");
        let visible = draw.visible();
        assert_eq!(underlay.cells, visible);
        assert_eq!(
            underlay.origin,
            (f64::from(visible.x) * 8.0, f64::from(visible.y) * 16.0)
        );
        assert_eq!(underlay.runs, draw.underlays());
        for run in &underlay.runs {
            for x in run.x..run.right() {
                let cell = underlay.under.get(Point::new(x, run.y)).expect("a cell");
                assert_eq!(cell.symbol.as_str(), ".", "the field lies under the card");
            }
        }
        assert_eq!(plan.cursor, None, "no cursor");
        // The same frame again changes nothing about the underlay.
        let state = ElementState::of(&plan.draws[0], (320, 224), METRICS);
        assert!(!ElementUpdate::between(&state, &plan.draws[0], (320, 224), METRICS).underlay);
        assert!(
            ElementUpdate::between(
                &ElementState::default(),
                &plan.draws[0],
                (320, 224),
                METRICS
            )
            .underlay
        );
        // A cursor where the draw shows is drawn above every element; elsewhere the Canvas's
        // own cursor shows.
        let shown = (visible.y..visible.bottom())
            .flat_map(|y| (visible.x..visible.right()).map(move |x| Point::new(x, y)))
            .find(|cell| draw.shows(*cell))
            .expect("a shown cell");
        let plan = LayerPlan::new(&rotated(Some(shown)), PROJECTIVE, 8.0, 16.0);
        let (rect, z) = plan.cursor.expect("the cursor above the draw");
        assert_eq!(rect, cursor_rect(shown, Point::new(0, 0), 8.0, 16.0));
        assert!(plan.draws.iter().all(|element| element.z < z));
        let plan = LayerPlan::new(&rotated(Some(Point::new(0, 0))), PROJECTIVE, 8.0, 16.0);
        assert_eq!(plan.cursor, None);
    }

    #[test]
    fn draws_and_images_interleave_by_paint_order() {
        let frame = frame(PROJECTIVE, &card("#"), 2, true, 1);
        let plan = LayerPlan::new(&frame, PROJECTIVE, 8.0, 16.0);
        assert_eq!(plan.draws.len(), 1);
        let draw = &plan.draws[0];
        assert_eq!((draw.draw, draw.z), (0, 2));
        assert_eq!(draw.size, (80, 64));
        assert!(draw.transform.starts_with("matrix3d("));
        assert!(draw.clip.starts_with("path(\"M"));
        // Only the image above the draw joins the layer, over it; the one below stays on the
        // Canvas.
        let images: Vec<_> = plan
            .images
            .iter()
            .map(|image| (image.placement.key.as_str(), image.z))
            .collect();
        assert_eq!(images, [("above", 3)]);
    }

    #[test]
    fn nothing_shows_without_draws_or_capabilities() {
        // Cells-only frames carry no draws: a layer that showed some is emptied.
        let cells = frame(PictureCapabilities::CELLS_ONLY, &card("#"), 2, true, 1);
        assert_eq!(
            LayerPlan::new(&cells, PROJECTIVE, 8.0, 16.0),
            LayerPlan::default()
        );
        // A presenter that cannot draw them leaves draws to their fallback cells.
        let native = frame(PROJECTIVE, &card("#"), 2, true, 1);
        assert!(
            LayerPlan::new(&native, PictureCapabilities::CELLS_ONLY, 8.0, 16.0)
                .draws
                .is_empty()
        );
    }

    #[test]
    fn panning_updates_only_the_placement_and_a_new_picture_repaints() {
        let picture = card("#");
        let bounds = (320, 224);
        let first = LayerPlan::new(
            &frame(PROJECTIVE, &picture, 2, false, 1),
            PROJECTIVE,
            8.0,
            16.0,
        );
        let state = ElementState::of(&first.draws[0], bounds, METRICS);
        assert_eq!(
            ElementUpdate::between(&state, &first.draws[0], bounds, METRICS),
            ElementUpdate::default()
        );
        let panned = LayerPlan::new(
            &frame(PROJECTIVE, &picture, 5, false, 2),
            PROJECTIVE,
            8.0,
            16.0,
        );
        let update = ElementUpdate::between(&state, &panned.draws[0], bounds, METRICS);
        assert!(update.transform && update.clip);
        assert!(!update.repaint && !update.resize && !update.z && !update.bounds);
        let other = LayerPlan::new(
            &frame(PROJECTIVE, &card("*"), 2, false, 3),
            PROJECTIVE,
            8.0,
            16.0,
        );
        let update = ElementUpdate::between(&state, &other.draws[0], bounds, METRICS);
        assert!(update.repaint && !update.resize && !update.transform);
        // New metrics need the texture again, and resized frames resize the wrapper.
        let update = ElementUpdate::between(&state, &first.draws[0], (330, 224), [1, 2]);
        assert!(update.repaint && update.bounds);
        // A fresh element shows everything.
        let update =
            ElementUpdate::between(&ElementState::default(), &first.draws[0], bounds, METRICS);
        assert!(update.repaint && update.resize && update.transform && update.clip && update.z);
    }

    #[test]
    fn textures_are_evicted_least_recently_used_within_the_budget() {
        let cached = [("a", 40, 3), ("b", 40, 1), ("c", 40, 2)];
        assert!(evictions(cached, 0, 120).is_empty());
        assert_eq!(evictions(cached, 10, 120), ["b"]);
        assert_eq!(evictions(cached, 70, 120), ["b", "c"]);
        // An incoming texture larger than the budget evicts everything.
        assert_eq!(evictions(cached, 200, 120), ["b", "c", "a"]);
    }

    #[test]
    fn surfaces_respect_the_canvas_allocation_limit() {
        assert_eq!(surface(10, 4, 8.0, 16.0), Some((80, 64)));
        assert_eq!(surface(10, 4, 7.5, 16.5), Some((75, 66)));
        assert_eq!(surface(0, 4, 8.0, 16.0), None);
        assert_eq!(surface(2_100, 10, 8.0, 16.0), None);
        assert_eq!(surface(2_000, 1_000, 8.0, 16.0), None);
        assert_eq!(surface_bytes((80, 64)), 80 * 64 * 4);
        // The worst-case textures stay within the budgets.
        assert!(surface_bytes((4_096, 4_096)) <= TEXTURE_BUDGET);
        assert!(surface_bytes((4_096, 4_096)) <= ELEMENT_BUDGET);
    }

    #[test]
    fn image_changes_force_a_full_repaint_but_draws_do_not() {
        let picture = card("#");
        let base = frame(PROJECTIVE, &picture, 2, true, 1);
        // Draws live in the native layer: moving one repaints only changed cells.
        assert!(incremental(&base, &frame(PROJECTIVE, &picture, 5, true, 2)));
        // An image moving from the native layer to the Canvas (or back) repaints it all.
        let fewer = frame(PROJECTIVE, &picture, 2, false, 2);
        assert!(!incremental(&base, &fewer));
        let cells = frame(PictureCapabilities::CELLS_ONLY, &picture, 2, true, 2);
        assert_eq!(cells.image_scene(), base.image_scene());
        assert_ne!(cells.image_layers(), base.image_layers());
        assert!(!incremental(&base, &cells));
    }
}
