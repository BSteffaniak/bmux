use super::*;
use bmux_tui::{
    damage::Damage,
    geometry::Point,
    image::{
        ImageContribution, ImageFit, ImageKey, ImageLifecycle, ImagePayload, ImagePixelFormat,
        ImagePlacement,
    },
    paint::{LocalRect, PaintCx},
    picture::{Picture, PictureRecording},
    presentation::PresentationState,
    projection::{Projection, Quad},
    style::{Color, Style},
    text::Line,
};

const AREA: Rect = Rect::new(0, 0, 40, 16);
const CARD: Rect = Rect::new(0, 0, 10, 4);
/// Fractional cell metrics, as a window at a fractional font size has.
const CELL: [f32; 2] = [8.5, 17.25];

fn card(cx: &mut PaintCx<'_, '_>) {
    cx.fill(
        LocalRect::new(0, 0, 10, 3),
        " ",
        Style::new().bg(Color::Blue),
    );
    cx.write_line(LocalRect::new(1, 1, 8, 1), &Line::from("native"));
    // The last row is transparent past column 6: the fallback does not own those cells.
    cx.fill(
        LocalRect::new(0, 3, 6, 1),
        "=",
        Style::new().fg(Color::Yellow).bg(Color::Green),
    );
}

fn card_picture() -> Picture {
    PictureRecording::new(CARD).record(card).unwrap()
}

fn rotated() -> Projection {
    Projection::rotate(0.3).unwrap().offset_by(12, 2)
}

fn perspective() -> Projection {
    Projection::quad_to_quad(
        Quad::from_cell_rect(CARD),
        Quad {
            corners: [[6.0, 1.0], [30.0, 2.5], [33.0, 13.0], [3.0, 11.0]],
        },
    )
    .unwrap()
}

fn scaled() -> Projection {
    Projection::scale(1.5).unwrap().offset_by(4, 3)
}

fn prepared(
    projection: &Projection,
    after: impl FnOnce(&mut PaintCx<'_, '_>),
) -> PreparedPresentation {
    let mut state = PresentationState::new(AREA);
    state.set_picture_capabilities(PICTURE_CAPABILITIES);
    state
        .prepare(Damage::Full, |cx| {
            cx.fill(LocalRect::terminal(AREA), ".", Style::new().fg(Color::Red));
            cx.draw_picture_projected(&card_picture(), projection)
                .unwrap();
            after(cx);
        })
        .unwrap()
}

fn only_draw(prepared: &PreparedPresentation) -> &NativePicture {
    let [draw] = prepared.native_pictures() else {
        panic!("one native draw, got {}", prepared.native_pictures().len());
    };
    draw
}

#[test]
fn bterm_declares_projective_without_a_pixel_fallback() {
    let declared = std::hint::black_box(PICTURE_CAPABILITIES);
    assert_eq!(declared.native, NativeProjections::Projective);
    assert!(!declared.pixel_fallback);
    assert!(declared.draws_pictures());
}

#[test]
fn texture_size_covers_fractional_cells_and_is_bounded() {
    assert_eq!(texture_size(CARD, CELL), Some([85, 69]));
    assert_eq!(texture_size(CARD, [8.0, 16.0]), Some([80, 64]));
    assert_eq!(texture_size(Rect::new(0, 0, 0, 4), CELL), None);
    assert_eq!(texture_size(Rect::new(0, 0, 500, 1), CELL), None);
    // Within each side but over the byte bound.
    assert_eq!(texture_size(Rect::new(0, 0, 400, 200), [10.0, 20.0]), None);
    assert!(texture_size(Rect::new(0, 0, 400, 50), [10.0, 20.0]).is_some());
    // The byte bound counts the mip chain: 2896 by 2896 pixels fit 32 MiB at level 0 alone.
    assert_eq!(texture_bytes([1, 1]), 4);
    assert_eq!(texture_bytes([4, 2]), (8 + 2 + 1) * 4);
    assert!(texture_bytes([2048, 2048]) > 2048 * 2048 * 4);
    assert!(texture_bytes([2048, 2048]) < 2048 * 2048 * 4 * 4 / 3 + 64);
    assert_eq!(texture_size(Rect::new(0, 0, 362, 181), [8.0, 16.0]), None);
    assert!(texture_size(Rect::new(0, 0, 300, 150), [8.0, 16.0]).is_some());
}

/// The quad's texture coordinates are the reference inverse (`PictureMapping::local_point`)
/// at every pixel centre, for every projection class bterm draws, including perspective.
#[test]
fn uv_map_inverts_the_draw_projection_at_pixel_centres() {
    for projection in [scaled(), rotated(), perspective()] {
        let prepared = prepared(&projection, |_| {});
        let draw = only_draw(&prepared);
        let bounds = draw.picture().bounds();
        let texture = texture_size(bounds, CELL).unwrap();
        let map = uv_map(
            draw.mapping().terminal_projection().matrix(),
            bounds,
            CELL,
            texture,
        )
        .unwrap();
        let mut checked = 0;
        for py in (0..(f32::from(AREA.height) * CELL[1]) as u32).step_by(7) {
            for px in (0..(f32::from(AREA.width) * CELL[0]) as u32).step_by(5) {
                let pixel = [px as f32 + 0.5, py as f32 + 0.5];
                let reference = draw
                    .mapping()
                    .local_point([f64::from(pixel[0] / CELL[0]), f64::from(pixel[1] / CELL[1])]);
                let actual = apply_uv_map(&map, pixel);
                match (reference, actual) {
                    (Some([lx, ly]), Some([u, v])) => {
                        let expected_u =
                            (lx - f64::from(bounds.x)) * f64::from(CELL[0]) / f64::from(texture[0]);
                        let expected_v =
                            (ly - f64::from(bounds.y)) * f64::from(CELL[1]) / f64::from(texture[1]);
                        // Within a hundredth of a texel.
                        assert!(
                            (f64::from(u) - expected_u).abs() * f64::from(texture[0]) < 0.01,
                            "{pixel:?}: u {u} vs {expected_u}"
                        );
                        assert!(
                            (f64::from(v) - expected_v).abs() * f64::from(texture[1]) < 0.01,
                            "{pixel:?}: v {v} vs {expected_v}"
                        );
                        checked += 1;
                    }
                    (None, None) => {}
                    other => panic!("{pixel:?}: horizon disagrees: {other:?}"),
                }
            }
        }
        assert!(checked > 1000);
    }
}

/// A homography whose horizon crosses the frame: pixels behind it get `q.z <= 0` exactly where
/// the reference inverse refuses them, so the shader draws nothing there.
#[test]
fn uv_map_keeps_the_horizon_side() {
    // w = 1 + 0.05 x: frame cells at x >= 20 have no preimage in front of the horizon.
    let matrix = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.05, 0.0, 1.0];
    let projection = Projection::from_matrix(matrix).unwrap();
    let map = uv_map(projection.matrix(), CARD, CELL, [85, 69]).unwrap();
    for x in [0.5_f32, 10.0, 19.5, 20.5, 30.0, 39.5] {
        let pixel = [x * CELL[0], 3.0 * CELL[1]];
        let reference = projection.unproject([f64::from(x), 3.0]);
        assert_eq!(
            apply_uv_map(&map, pixel).is_some(),
            reference.is_some(),
            "{x}"
        );
        assert_eq!(reference.is_some(), x < 20.0, "{x}");
    }
    // A mirrored projection (negative determinant) keeps the same side.
    let flipped = Projection::from_matrix([-1.0, 0.0, 20.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]).unwrap();
    let map = uv_map(flipped.matrix(), CARD, CELL, [85, 69]).unwrap();
    let [u, v] = apply_uv_map(&map, [19.5 * CELL[0], 0.5 * CELL[1]]).unwrap();
    assert!((u - 0.5 * CELL[0] / 85.0).abs() < 1e-5 && (v - 0.5 * CELL[1] / 69.0).abs() < 1e-5);
    assert_eq!(uv_map([0.0; 9], CARD, CELL, [85, 69]), None);
    assert_eq!(uv_map([f64::NAN; 9], CARD, CELL, [85, 69]), None);
}

/// Shown runs are exactly the cells `NativePicture::shows` accepts, in frame pixels.
#[test]
fn shown_runs_are_the_cells_the_draw_shows() {
    for projection in [scaled(), rotated(), perspective()] {
        // A later label hides a few cells of the draw.
        let prepared = prepared(&projection, |cx| {
            cx.write_line(LocalRect::new(10, 4, 6, 1), &Line::from("label!"));
        });
        let draw = only_draw(&prepared);
        let runs = shown_runs(draw, CELL, &[]);
        let visible = draw.visible();
        for y in visible.y..visible.bottom() {
            for x in visible.x..visible.right() {
                let centre = [
                    (f32::from(x) + 0.5) * CELL[0],
                    (f32::from(y) + 0.5) * CELL[1],
                ];
                let covered = runs.iter().any(|r| {
                    centre[0] > r[0]
                        && centre[0] < r[0] + r[2]
                        && centre[1] > r[1]
                        && centre[1] < r[1] + r[3]
                });
                assert_eq!(covered, draw.shows(Point::new(x, y)), "cell {x},{y}");
            }
        }
        for (i, a) in runs.iter().enumerate() {
            assert!(a[2] > 0.0 && a[3] == CELL[1]);
            for b in &runs[i + 1..] {
                let overlap_x = a[0] < b[0] + b[2] && b[0] < a[0] + a[2];
                let overlap_y = a[1] < b[1] + b[3] && b[1] < a[1] + a[3];
                assert!(!(overlap_x && overlap_y), "{a:?} overlaps {b:?}");
            }
        }
        // The label's cells are not shown.
        assert!(!draw.shows(Point::new(12, 4)) || !draw.visible().contains(Point::new(12, 4)));
    }
}

#[test]
fn excluded_rectangles_are_cut_out_of_the_runs() {
    let prepared = prepared(&scaled(), |_| {});
    let draw = only_draw(&prepared);
    let all = shown_runs(draw, CELL, &[]);
    let cut = [6.0 * CELL[0], 0.0, 4.0 * CELL[0], 100.0 * CELL[1]];
    let kept = shown_runs(draw, CELL, &[cut]);
    let area = |runs: &[[f32; 4]]| runs.iter().map(|r| r[2] * r[3]).sum::<f32>();
    assert!(area(&kept) < area(&all));
    for run in &kept {
        assert!(run[0] + run[2] <= cut[0] + 0.001 || run[0] >= cut[0] + cut[2] - 0.001);
    }
    assert_eq!(
        subtract([0.0, 0.0, 10.0, 10.0], [20.0, 0.0, 5.0, 5.0]).len(),
        1
    );
    let ring = subtract([0.0, 0.0, 10.0, 10.0], [2.0, 2.0, 2.0, 2.0]);
    assert_eq!(ring.len(), 4);
    assert_eq!(ring.iter().map(|r| r[2] * r[3]).sum::<f32>(), 96.0);
    assert!(subtract([0.0, 0.0, 10.0, 10.0], [0.0, 0.0, 10.0, 10.0]).is_empty());
}

#[test]
fn quad_draws_declared_paths_only() {
    let prepared = prepared(&perspective(), |_| {});
    let draw = only_draw(&prepared);
    let drawn = quad(draw, CELL, &[]).unwrap();
    // The perspective magnifies the card about three times near its right side: its texture
    // is rendered at four times the cell size, so the text stays sharp there.
    assert_eq!(drawn.scale, 4.0);
    assert_eq!(drawn.texture_cell, [CELL[0] * 4.0, CELL[1] * 4.0]);
    assert_eq!(drawn.texture, [340, 276]);
    assert_eq!(drawn.runs, shown_runs(draw, CELL, &[]));
    // A cell-only frame stages nothing, so there is nothing to draw.
    let cells = PresentationState::new(AREA)
        .prepare(Damage::Full, |cx| {
            cx.draw_picture_projected(&card_picture(), &perspective())
                .unwrap();
        })
        .unwrap();
    assert!(cells.native_pictures().is_empty());
    // An integer translation is never native: the exact cells path shows it.
    let translated = prepared_translation();
    assert!(translated.native_pictures().is_empty());
    // Everything excluded: nothing shows, so no quad.
    assert_eq!(quad(draw, CELL, &[[0.0, 0.0, 1e6, 1e6]]), None);
}

fn prepared_translation() -> PreparedPresentation {
    let mut state = PresentationState::new(AREA);
    state.set_picture_capabilities(PICTURE_CAPABILITIES);
    state
        .prepare(Damage::Full, |cx| {
            cx.draw_picture_projected(&card_picture(), &Projection::offset(3, 2))
                .unwrap();
        })
        .unwrap()
}

fn image(key: &'static str) -> ImageContribution {
    let destination = Rect::new(1, 1, 4, 2);
    ImageContribution::Present(ImagePlacement {
        key: ImageKey::new(key),
        payload: ImagePayload::Pixels {
            bytes: vec![255; 16].into(),
            width: 2,
            height: 2,
            format: ImagePixelFormat::Rgba8,
        },
        destination,
        allocation: None,
        clip: destination,
        fit: ImageFit::Contain,
        lifecycle: ImageLifecycle::Frame,
        z: 0,
    })
}

/// Images contributed before a draw are below it, later ones above.
#[test]
fn images_layer_around_the_draw_by_its_boundary() {
    let mut state = PresentationState::new(AREA);
    state.set_picture_capabilities(PICTURE_CAPABILITIES);
    let prepared = state
        .prepare(Damage::Full, |cx| {
            cx.push_image(image("before"));
            cx.draw_picture_projected(&card_picture(), &rotated())
                .unwrap();
            cx.push_image(image("after"));
        })
        .unwrap();
    let boundary = only_draw(&prepared).image_boundary();
    assert!(image_below(&prepared, &ImageKey::new("before"), boundary));
    assert!(!image_below(&prepared, &ImageKey::new("after"), boundary));
    assert!(image_below(&prepared, &ImageKey::new("unknown"), boundary));
}

/// A frame after native draws repaints what they covered: a moved, removed or added draw
/// damages the visible cells of both, an unchanged one damages nothing.
#[test]
fn damage_covers_changed_draws() {
    let a = prepared(&rotated(), |_| {});
    let a_again = prepared(&rotated(), |_| {});
    let b = prepared(&perspective(), |_| {});
    let none = PresentationState::new(AREA)
        .prepare(Damage::Full, |_| {})
        .unwrap();
    let (draw_a, draw_b) = (only_draw(&a), only_draw(&b));
    assert!(damage(a.native_pictures(), a_again.native_pictures(), CELL).is_empty());
    let pixels = |rect: Rect| {
        [
            f32::from(rect.x) * CELL[0],
            f32::from(rect.y) * CELL[1],
            f32::from(rect.width) * CELL[0],
            f32::from(rect.height) * CELL[1],
        ]
    };
    assert_eq!(
        damage(a.native_pictures(), b.native_pictures(), CELL),
        vec![pixels(draw_a.visible()), pixels(draw_b.visible())]
    );
    assert_eq!(
        damage(a.native_pictures(), none.native_pictures(), CELL),
        vec![pixels(draw_a.visible())]
    );
    assert_eq!(
        damage(none.native_pictures(), b.native_pictures(), CELL),
        vec![pixels(draw_b.visible())]
    );
    // A label painted over the draw changes its hidden cells: a different draw.
    let covered = prepared(&rotated(), |cx| {
        cx.write_line(LocalRect::new(14, 4, 4, 1), &Line::from("over"));
    });
    assert!(!damage(a.native_pictures(), covered.native_pictures(), CELL).is_empty());
}

/// Textures are reused while the picture is the same paint (a pan changes only the mapping),
/// a different paint or different cell metrics get their own, a failed frame's textures are
/// dropped, and count and bytes stay bounded without evicting the current frame's textures.
#[test]
fn texture_lru_reuses_same_paint_and_stays_bounded() {
    let mut lru = TextureLru::<u32>::default();
    let rotated_frame = prepared(&rotated(), |_| {});
    let panned_frame = prepared(&rotated().offset_by(2, 1), |_| {});
    let (draw, panned) = (only_draw(&rotated_frame), only_draw(&panned_frame));
    assert!(draw.same_picture(panned) && !draw.same_draw(panned));
    lru.begin_frame();
    let first = lru.texture(draw, CELL, [85, 69], || 1).unwrap();
    assert!(first.fresh);
    assert_eq!(lru.get(first.id), Some(&1));
    lru.commit();
    lru.begin_frame();
    let reused = lru.texture(panned, CELL, [85, 69], || 2).unwrap();
    assert_eq!(
        reused,
        TextureUse {
            id: first.id,
            fresh: false
        }
    );
    // Other cell metrics render the picture again.
    let resized = lru.texture(draw, [9.0, 18.0], [90, 72], || 3).unwrap();
    assert!(resized.fresh && resized.id != first.id);
    // Another paint gets its own texture.
    let other = PictureRecording::new(CARD)
        .record(|cx| cx.write_line(LocalRect::new(0, 0, 5, 1), &Line::from("other")))
        .unwrap();
    let mut state = PresentationState::new(AREA);
    state.set_picture_capabilities(PICTURE_CAPABILITIES);
    let other_frame = state
        .prepare(Damage::Full, |cx| {
            cx.fill(LocalRect::terminal(AREA), ".", Style::new());
            cx.draw_picture_projected(&other, &rotated()).unwrap();
        })
        .unwrap();
    let other_use = lru
        .texture(only_draw(&other_frame), CELL, [85, 69], || 4)
        .unwrap();
    assert!(other_use.fresh);
    assert_eq!(lru.usage().0, 3);
    // The frame fails: what it admitted is dropped, what was presented stays.
    lru.begin_frame();
    assert_eq!(lru.usage(), (1, texture_bytes([85, 69])));
    assert_eq!(lru.get(first.id), Some(&1));
    assert_eq!(lru.get(resized.id), None);
    // Bounded by count: older textures go first, never this frame's.
    lru.clear();
    lru.begin_frame();
    let frames: Vec<_> = (0..MAX_TEXTURES + 4)
        .map(|offset| prepared_with(&format!("{offset}")))
        .collect();
    let mut ids = Vec::new();
    for (index, frame) in frames.iter().enumerate() {
        if index == MAX_TEXTURES {
            lru.commit();
            lru.begin_frame();
        }
        let used = lru.texture(only_draw(frame), CELL, [85, 69], || 0);
        if index < MAX_TEXTURES {
            ids.push(used.unwrap().id);
        } else {
            // A full cache evicts the least recently used texture of an earlier frame.
            let used = used.unwrap();
            assert!(used.fresh);
            assert_eq!(lru.get(ids[index - MAX_TEXTURES]), None);
        }
    }
    assert_eq!(lru.usage().0, MAX_TEXTURES);
    // Every texture is used by this frame: nothing can be evicted, so the draw is refused.
    let mut busy = TextureLru::<()>::default();
    busy.begin_frame();
    for frame in frames.iter().take(MAX_TEXTURES) {
        assert!(
            busy.texture(only_draw(frame), CELL, [85, 69], || ())
                .is_some()
        );
    }
    assert!(
        busy.texture(only_draw(&frames[MAX_TEXTURES]), CELL, [85, 69], || ())
            .is_none()
    );
    // Bounded by bytes: one texture over the whole budget is refused outright.
    assert!(busy.texture(draw, CELL, [8192, 8192], || ()).is_none());
    assert!(busy.usage().1 <= MAX_TEXTURE_CACHE_BYTES);
}

fn prepared_with(text: &str) -> PreparedPresentation {
    let picture = PictureRecording::new(CARD)
        .record(|cx| cx.write_line(LocalRect::new(0, 0, 10, 1), &Line::from(text.to_owned())))
        .unwrap();
    let mut state = PresentationState::new(AREA);
    state.set_picture_capabilities(PICTURE_CAPABILITIES);
    state
        .prepare(Damage::Full, |cx| {
            cx.draw_picture_projected(&picture, &rotated()).unwrap();
        })
        .unwrap()
}

/// A texture is rendered at the smallest power of two over the cell size the draw magnifies
/// it by (with slack), up to four times, and less when that would exceed the texture bounds;
/// a draw at scale one or below keeps the cell size.
#[test]
fn textures_are_rendered_at_the_scale_the_draw_magnifies_them_by() {
    let scale_of = |projection: &Projection| {
        let prepared = prepared(projection, |_| {});
        let draw = only_draw(&prepared);
        (magnification(draw), texture_scale(draw, CELL))
    };
    let (magnification, scale) = scale_of(&rotated());
    assert!((magnification - 1.0).abs() < 1e-6, "{magnification}");
    assert_eq!(scale, 1.0);
    let (magnification, scale) = scale_of(&scaled());
    assert!((magnification - 1.5).abs() < 1e-6, "{magnification}");
    assert_eq!(scale, 2.0);
    let (_, scale) = scale_of(&Projection::scale(1.2).unwrap().offset_by(1, 1));
    assert_eq!(scale, 1.0, "within the slack");
    let (_, scale) = scale_of(&Projection::scale(0.5).unwrap().offset_by(1, 1));
    assert_eq!(
        scale, 1.0,
        "minified draws keep the cell size: mips filter them"
    );
    let (_, scale) = scale_of(&Projection::scale(3.5).unwrap().offset_by(1, 1));
    assert_eq!(scale, MAX_TEXTURE_SCALE);
    // A picture whose texture at twice the cell size would exceed the bounds stays at one.
    let wide = PictureRecording::new(Rect::new(0, 0, 300, 2))
        .record(|cx| {
            cx.fill(LocalRect::new(0, 0, 300, 2), "-", Style::new());
        })
        .unwrap();
    let mut state = PresentationState::new(AREA);
    state.set_picture_capabilities(PICTURE_CAPABILITIES);
    let prepared = state
        .prepare(Damage::Full, |cx| {
            cx.draw_picture_projected(&wide, &Projection::scale(2.0).unwrap())
                .unwrap();
        })
        .unwrap();
    let draw = only_draw(&prepared);
    assert!(texture_size(draw.picture().bounds(), [CELL[0] * 2.0, CELL[1] * 2.0]).is_none());
    assert_eq!(texture_scale(draw, CELL), 1.0);
    assert_eq!(mip_levels([85, 69]), 7);
    assert_eq!(mip_levels([1, 1]), 1);
    assert_eq!(mip_levels([4096, 16]), 13);
}
