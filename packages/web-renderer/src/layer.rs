//! What the Canvas backend's native layer shows for a frame, decided without a DOM so it is
//! tested natively: one element per drawable native draw (its texture, CSS `matrix3d`,
//! `clip-path` and z-index), the images stacked above draws, which element changes from one
//! frame to the next, which cached textures to evict to stay within a byte budget, and when
//! the committed Canvas may be repainted incrementally.
//!
//! Z-order interleaves draws and images by paint order: draw `i` sits at `2 i + 2`, and an
//! image with `n` draws below it at `2 n + 1`, so it lies over those draws and under the
//! next. Images with no draw below stay on the Canvas, under every draw.
use bmux_tui::{geometry::Point, image::ImagePlacement, native_picture::PictureCapabilities};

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
}

impl LayerPlan {
    /// Lay out `frame`'s native draws for a presenter declaring `capabilities` at the given
    /// cell metrics. Draws it cannot show (not drawable, behind the horizon, nowhere visible,
    /// too large a texture, beyond [`ELEMENT_BUDGET`]) are left to their fallback cells.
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
            draws.push(DrawElement {
                draw: index,
                picture: draw.picture().id().to_owned(),
                size,
                transform: format!("matrix3d({matrix})"),
                clip: format!("path(\"{clip}\")"),
                z: 2 * index + 2,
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
        Self { draws, images }
    }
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
        }
    }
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
