//! Pictures drawn by the presenter across a process boundary.
//!
//! A producer that paints a projected picture (a plane's thumbnail, a card in perspective) into
//! a frame prepared for native pictures gets a [`NativePicture`] beside the fallback cells. Its
//! cells go out as they always did; [`picture_draw`] turns the native draw into a
//! [`PictureDraw`] scene item that rides beside them. A receiver paints the cells, then
//! [`stage_picture_draw`] stages the draw over them: under a frame prepared for a native
//! presenter it is drawn natively, under any other it costs one capability test. See
//! "Pictures across process boundaries" in `docs/development/plane-foundation-plan.md`.

use switchy_thread::sync::Arc;

use bmux_presentation_scene::picture::{
    MAX_PICTURE_CELLS, MAX_SHOWN_RUNS, PictureCell, PictureCover, PictureDraw, PictureId,
    ScenePicture,
};
use bmux_presentation_scene::scene::SceneSymbol;
use bmux_tui::geometry::{Point, Rect};
use bmux_tui::native_picture::NativePicture;
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::picture::{Picture, PictureCellCoverage, PictureIdentity, PictureRecording};
use bmux_tui::projection::Projection;

use crate::ExtensionRect;
use crate::component_render::render_style;
use crate::render_paint::tui_style;

/// `picture`'s cells as a scene picture, or `None` over [`MAX_PICTURE_CELLS`] cells.
///
/// A blended cell is sent as opaque, as the resampler draws it; a cell the picture never wrote
/// is transparent.
#[must_use]
pub fn scene_picture(picture: &Picture) -> Option<ScenePicture> {
    let bounds = picture.bounds();
    if usize::from(bounds.width) * usize::from(bounds.height) > MAX_PICTURE_CELLS {
        return None;
    }
    let buffer = picture.buffer();
    let mut cells = Vec::with_capacity(usize::from(bounds.width) * usize::from(bounds.height));
    for y in bounds.y..bounds.bottom() {
        for x in bounds.x..bounds.right() {
            let point = Point::new(x, y);
            let cover = match picture.coverage_at(point) {
                PictureCellCoverage::Transparent => {
                    cells.push(PictureCell::transparent());
                    continue;
                }
                PictureCellCoverage::Opaque | PictureCellCoverage::Dependent => {
                    PictureCover::Opaque
                }
                PictureCellCoverage::DrawnOver => PictureCover::DrawnOver,
                PictureCellCoverage::Restyled => PictureCover::Restyled,
            };
            let Some(cell) = buffer.get(point) else {
                cells.push(PictureCell::transparent());
                continue;
            };
            let symbol =
                (cover != PictureCover::Restyled && !cell.is_wide_continuation()).then(|| {
                    let text = cell.symbol.as_str();
                    let mut chars = text.chars();
                    match (chars.next(), chars.next()) {
                        (Some(ch), None) => SceneSymbol::Char(ch),
                        _ => SceneSymbol::Cluster(text.into()),
                    }
                });
            cells.push(PictureCell {
                symbol,
                // A picture carries no links; its fallback cells do.
                style: render_style(cell.style).linked(None),
                cover,
            });
        }
    }
    Some(ScenePicture::new(
        ExtensionRect::new(bounds.x, bounds.y, bounds.width, bounds.height),
        cells,
    ))
}

/// The content identity of `picture`: the SHA-256 of its encoding.
#[must_use]
pub fn picture_id(picture: &ScenePicture) -> PictureId {
    // Plain data: encoding it cannot fail.
    let bytes = bmux_plugin_sdk::encode_service_message(picture).unwrap_or_default();
    PictureId(switchy_digest::sha256(bytes))
}

/// `native` as a scene item, its frame cells `from` moved to `to` in surface cells.
///
/// `from` is a region of the frame it was staged in. `None` when it does not fit the bounds a
/// receiver accepts (its fallback cells still show it), or shows nowhere in `from`.
#[must_use]
pub fn picture_draw(native: &NativePicture, from: Rect, to: (u16, u16)) -> Option<PictureDraw> {
    let picture = scene_picture(native.picture())?;
    let dx = f64::from(to.0) - f64::from(from.x);
    let dy = f64::from(to.1) - f64::from(from.y);
    let projection = native
        .mapping()
        .terminal_projection()
        .then(&Projection::translate(dx, dy).ok()?)
        .ok()?;
    let visible = native.visible().intersection(from);
    let mut shown = Vec::new();
    for y in visible.y..visible.bottom() {
        let mut start = None;
        for x in visible.x..=visible.right() {
            let showing = x < visible.right() && native.shows(Point::new(x, y));
            match (showing, start) {
                (true, None) => start = Some(x),
                (false, Some(first)) => {
                    shown.push(ExtensionRect::new(
                        to.0.checked_add(first - from.x)?,
                        to.1.checked_add(y - from.y)?,
                        x - first,
                        1,
                    ));
                    start = None;
                }
                _ => {}
            }
        }
    }
    if shown.is_empty() || shown.len() > MAX_SHOWN_RUNS {
        return None;
    }
    let id = picture_id(&picture);
    Some(PictureDraw {
        id,
        picture: Some(Arc::new(picture)),
        matrix: PictureDraw::matrix_bits(projection.matrix()),
        shown,
    })
}

/// The picture `scene` holds, recorded as a paint of its cells (replaced, drawn over or
/// restyled as each covers), or `None` when it is malformed.
#[must_use]
pub fn tui_picture(scene: &ScenePicture) -> Option<Picture> {
    recorded(scene, None)
}

/// What the picture `id` is called once it is staged ([`Picture::identity`]), so that whoever
/// presents a frame finds it there: its content identity in hexadecimal.
#[must_use]
pub fn shown_as(id: &PictureId) -> PictureIdentity {
    use std::fmt::Write as _;
    let mut name = String::with_capacity(2 * id.0.len());
    for byte in id.0 {
        // Writing to a string cannot fail.
        let _ = write!(name, "{byte:02x}");
    }
    PictureIdentity {
        id: name.into(),
        paint_revision: 0,
    }
}

fn recorded(scene: &ScenePicture, identity: Option<PictureIdentity>) -> Option<Picture> {
    scene.validate().ok()?;
    let bounds = Rect::new(
        scene.bounds.x,
        scene.bounds.y,
        scene.bounds.w,
        scene.bounds.h,
    );
    let recording = PictureRecording::new(bounds);
    identity
        .into_iter()
        .fold(recording, PictureRecording::identity)
        .record(|cx| {
            let mut buffer = [0; 4];
            for y in bounds.y..bounds.bottom() {
                for x in bounds.x..bounds.right() {
                    let Some(cell) = scene.get(x, y) else {
                        continue;
                    };
                    let style = tui_style(cell.style.linked(None));
                    let (column, row) = (i32::from(x), i64::from(y));
                    match (cell.cover, &cell.symbol) {
                        (PictureCover::Restyled, _) => {
                            cx.restyle(LocalRect::new(column, row, 1, 1), style);
                        }
                        (PictureCover::Opaque, Some(symbol)) => {
                            cx.replace_cell(column, row, symbol.as_str(&mut buffer), style);
                        }
                        (PictureCover::DrawnOver, Some(symbol)) => {
                            cx.set_cell(column, row, symbol.as_str(&mut buffer), style);
                        }
                        // Transparent, or the rest of a wide symbol.
                        _ => {}
                    }
                }
            }
        })
        .ok()
}

/// Stage `draw` over the cells `cx` already holds, which hold its fallback.
///
/// `draw` is in `cx`'s coordinates, clipped to `surface_rect`. Nothing happens under a frame
/// that draws its projection through cells, or when the draw does not carry its picture (a
/// receiver resolves a draw naming its picture by identity before painting it).
pub fn stage_picture_draw(
    cx: &mut PaintCx<'_, '_>,
    surface_rect: ExtensionRect,
    draw: &PictureDraw,
) {
    if !cx.picture_capabilities().draws_pictures() {
        return;
    }
    let Some(scene) = draw.picture.as_deref() else {
        return;
    };
    let Ok(projection) = Projection::from_matrix(draw.matrix()) else {
        return;
    };
    let decode = || recorded(scene, Some(shown_as(&draw.id)));
    let Some(Some(picture)) = scene.decoded.get_or_init(decode) else {
        return;
    };
    let shown: Vec<LocalRect> = draw
        .shown
        .iter()
        .filter_map(|run| crate::render_paint::clip_extension_rect(*run, surface_rect))
        .map(|run| LocalRect::new(i32::from(run.x), i64::from(run.y), run.w, run.h))
        .collect();
    if shown.is_empty() {
        return;
    }
    cx.stage_picture_over_cells(picture, &projection, &shown);
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_tui::buffer::Buffer;
    use bmux_tui::frame::Frame;
    use bmux_tui::native_picture::{NativeProjections, PictureCapabilities};
    use bmux_tui::style::{Color, Style};
    use bmux_tui::text::Line;

    const AREA: Rect = Rect::new(0, 0, 30, 10);
    const PROJECTIVE: PictureCapabilities =
        PictureCapabilities::native(NativeProjections::Projective);

    fn card() -> Picture {
        PictureRecording::new(Rect::new(0, 0, 8, 3))
            .record(|cx| {
                cx.fill(
                    LocalRect::new(0, 0, 8, 2),
                    " ",
                    Style::new().bg(Color::Blue),
                );
                cx.write_line(LocalRect::new(1, 0, 6, 1), &Line::from("card 界"));
                cx.set_cell(2, 2, "~", Style::new().fg(Color::Red));
                cx.restyle(LocalRect::new(3, 2, 1, 1), Style::new().fg(Color::Green));
            })
            .unwrap()
    }

    fn painted(capabilities: PictureCapabilities) -> (Buffer, Vec<NativePicture>) {
        let mut buffer = Buffer::empty(AREA);
        let draws = {
            let mut frame = Frame::new(&mut buffer);
            frame.set_picture_capabilities(capabilities);
            let mut cx = PaintCx::new(&mut frame);
            cx.fill(LocalRect::new(0, 0, 30, 10), ".", Style::new());
            cx.draw_picture_projected(&card(), &Projection::scale(1.5).unwrap().offset_by(3, 1))
                .unwrap();
            frame.native_pictures()
        };
        (buffer, draws)
    }

    #[test]
    fn scene_pictures_keep_cells_and_cover_and_decode_to_the_same_cells() {
        let card = card();
        let scene = scene_picture(&card).unwrap();
        assert_eq!(scene.validate(), Ok(()));
        let rebuilt = tui_picture(&scene).unwrap();
        assert_eq!(rebuilt.bounds(), card.bounds());
        for y in 0..3 {
            for x in 0..8 {
                let point = Point::new(x, y);
                assert_eq!(
                    rebuilt.coverage_at(point),
                    match card.coverage_at(point) {
                        PictureCellCoverage::Dependent => PictureCellCoverage::Opaque,
                        cover => cover,
                    },
                    "{point:?}"
                );
            }
        }
        assert_eq!(scene_picture(&rebuilt), Some(scene.clone()));
        assert_eq!(
            picture_id(&scene),
            picture_id(&scene_picture(&rebuilt).unwrap())
        );
    }

    #[test]
    fn a_transported_draw_stages_the_painted_draw_over_the_received_cells() {
        let (cells, draws) = painted(PROJECTIVE);
        assert_eq!(draws.len(), 1);
        // Moved by (2, 1) into a surface, as a viewport places a component's raster.
        let draw = picture_draw(&draws[0], AREA, (2, 1)).unwrap();
        assert_eq!(draw.validate(), Ok(()));
        let target = Rect::new(0, 0, 40, 12);
        for capabilities in [PictureCapabilities::CELLS_ONLY, PROJECTIVE] {
            let mut buffer = Buffer::empty(target);
            let mut frame = Frame::new(&mut buffer);
            frame.set_picture_capabilities(capabilities);
            let mut cx = PaintCx::new(&mut frame);
            cx.with_child(2, 1, LocalRect::new(0, 0, 30, 10), |cx| {
                for y in AREA.y..AREA.bottom() {
                    cx.copy_cells(&cells, y, AREA.x..AREA.right());
                }
            });
            stage_picture_draw(&mut cx, ExtensionRect::new(0, 0, 40, 12), &draw);
            let staged = frame.native_pictures();
            if capabilities == PictureCapabilities::CELLS_ONLY {
                assert_eq!(staged.len(), 0);
                // A cell frame does not even decode the picture.
                assert!(!draw.picture.as_ref().unwrap().decoded.is_decoded());
                continue;
            }
            assert_eq!(staged.len(), 1);
            for y in 0..AREA.height {
                for x in 0..AREA.width {
                    assert_eq!(
                        staged[0].shows(Point::new(x + 2, y + 1)),
                        draws[0].shows(Point::new(x, y)),
                        "({x}, {y})"
                    );
                }
            }
            let moved = Projection::scale(1.5).unwrap().offset_by(5, 2);
            assert_eq!(staged[0].mapping().terminal_projection(), &moved);
        }
    }

    #[test]
    fn oversized_pictures_stay_with_their_fallback_cells() {
        let wide = PictureRecording::new(Rect::new(0, 0, 300, 300))
            .record(|cx| cx.fill(LocalRect::new(0, 0, 300, 300), "#", Style::new()))
            .unwrap();
        assert!(scene_picture(&wide).is_none());
    }
}
