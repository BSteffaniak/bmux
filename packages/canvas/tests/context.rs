//! Behaviour the WPT pixel subset does not reach: filters, blend modes, patterns, image
//! smoothing, `ImageData` round trips, encoding, hit testing and text metrics.

use std::sync::Arc;

use bmux_canvas::{
    Canvas2d, CanvasError, FillRule, Image, ImageData, LineCap, Matrix, Path2D, SmoothingQuality,
    Style, TextAlign, TextBaseline,
};

fn green_square() -> Canvas2d {
    let mut c = Canvas2d::new(40, 40);
    c.set_fill_color("#0f0");
    c.fill_rect(10.0, 10.0, 20.0, 20.0);
    c
}

#[test]
fn blur_and_drop_shadow_filters_spread_content() {
    let mut c = Canvas2d::new(40, 40);
    c.set_filter("blur(3px)");
    assert_eq!(c.filter(), "blur(3px)");
    c.set_fill_color("#0f0");
    c.fill_rect(10.0, 10.0, 20.0, 20.0);
    // Blurred edges: alpha ramps around the square's edge, centre stays opaque.
    assert!(c.pixel(20, 20)[3] > 250);
    let edge = c.pixel(10, 20)[3];
    assert!((90..170).contains(&edge), "edge alpha {edge}");
    assert!(c.pixel(6, 20)[3] > 0);

    let mut c = Canvas2d::new(40, 40);
    c.set_filter("drop-shadow(5px 5px 0px red)");
    c.set_fill_color("#0f0");
    c.fill_rect(5.0, 5.0, 20.0, 20.0);
    assert_eq!(c.pixel(15, 15), [0, 255, 0, 255]);
    assert_eq!(c.pixel(27, 27), [255, 0, 0, 255]);
    // Invalid filters are ignored.
    c.set_filter("blur(-1px)");
    assert_eq!(c.filter(), "drop-shadow(5px 5px 0px red)");
}

#[test]
fn colour_filters_apply_to_unpremultiplied_colour() {
    let mut c = Canvas2d::new(4, 4);
    c.set_filter("grayscale(100%)");
    c.set_fill_color("#f00");
    c.fill_rect(0.0, 0.0, 4.0, 4.0);
    let [r, g, b, a] = c.pixel(1, 1);
    assert_eq!(a, 255);
    assert!(r.abs_diff(g) <= 1 && g.abs_diff(b) <= 1, "{r} {g} {b}");
    let mut c = Canvas2d::new(4, 4);
    c.set_filter("invert(1) opacity(50%)");
    c.set_fill_color("#000");
    c.fill_rect(0.0, 0.0, 4.0, 4.0);
    let [r, _, _, a] = c.pixel(1, 1);
    assert!(r >= 254 && a.abs_diff(128) <= 1, "{r} {a}");
}

#[test]
fn blur_shadows_and_shadow_colour() {
    let mut c = Canvas2d::new(60, 60);
    c.set_shadow_color("rgba(0, 0, 255, 1)");
    assert_eq!(c.shadow_color(), "#0000ff");
    c.set_shadow_blur(8.0);
    c.set_shadow_offset_x(20.0);
    c.set_fill_color("#0f0");
    c.fill_rect(10.0, 20.0, 20.0, 20.0);
    assert_eq!(c.pixel(20, 30), [0, 255, 0, 255]);
    let shadow = c.pixel(45, 30);
    assert!(shadow[2] > 200 && shadow[3] > 200, "{shadow:?}");
    let fringe = c.pixel(53, 30)[3];
    assert!(fringe > 0 && fringe < 200, "fringe {fringe}");
}

#[test]
fn blend_modes_follow_compositing_level_1() {
    let mut c = Canvas2d::new(4, 4);
    c.set_fill_color("rgb(255, 128, 0)");
    c.fill_rect(0.0, 0.0, 4.0, 4.0);
    c.set_global_composite_operation("multiply");
    assert_eq!(c.global_composite_operation(), "multiply");
    c.set_fill_color("rgb(128, 255, 255)");
    c.fill_rect(0.0, 0.0, 4.0, 4.0);
    assert_eq!(c.pixel(1, 1), [128, 128, 0, 255]);
    c.set_global_composite_operation("difference");
    c.set_fill_color("#fff");
    c.fill_rect(0.0, 0.0, 4.0, 4.0);
    assert_eq!(c.pixel(1, 1), [127, 127, 255, 255]);
    c.set_global_composite_operation("luminosity");
    c.set_fill_color("#000");
    c.fill_rect(0.0, 0.0, 4.0, 4.0);
    assert_eq!(c.pixel(1, 1), [0, 0, 0, 255]);
    c.set_global_composite_operation("nonsense");
    assert_eq!(c.global_composite_operation(), "luminosity");
}

#[test]
fn patterns_repeat_and_transform() {
    let tile = Image::from_straight(2, 1, &[255, 0, 0, 255, 0, 0, 255, 255]).unwrap();
    let mut c = Canvas2d::new(8, 4);
    let mut pattern = c.create_pattern(&tile, "repeat-x").unwrap();
    assert_eq!(
        c.create_pattern(&tile, "diagonal"),
        Err(CanvasError::Syntax)
    );
    c.set_fill_style(Style::Pattern(Arc::new(pattern.clone())));
    c.fill_rect(0.0, 0.0, 8.0, 4.0);
    assert_eq!(c.pixel(0, 0), [255, 0, 0, 255]);
    assert_eq!(c.pixel(5, 0), [0, 0, 255, 255]);
    // repeat-x leaves rows below the tile transparent.
    assert_eq!(c.pixel(0, 2), [0, 0, 0, 0]);
    pattern.set_transform(Matrix::translation(1.0, 0.0));
    c.clear_rect(0.0, 0.0, 8.0, 4.0);
    c.set_fill_style(Style::Pattern(Arc::new(pattern)));
    c.fill_rect(0.0, 0.0, 8.0, 1.0);
    assert_eq!(c.pixel(0, 0), [0, 0, 255, 255]);
}

#[test]
fn conic_gradients_sweep_clockwise_from_the_start_angle() {
    let mut c = Canvas2d::new(20, 20);
    let mut g = c.create_conic_gradient(0.0, 10.0, 10.0).unwrap();
    g.add_color_stop(0.0, "#f00").unwrap();
    g.add_color_stop(0.5, "#00f").unwrap();
    g.add_color_stop(1.0, "#f00").unwrap();
    c.set_fill_style(Style::Gradient(Arc::new(g)));
    c.fill_rect(0.0, 0.0, 20.0, 20.0);
    // Left of the centre is half way round: blue.
    let left = c.pixel(1, 10);
    assert!(left[2] > 230 && left[0] < 25, "{left:?}");
    // Just below the +x axis (clockwise from 0) is still red.
    let right = c.pixel(18, 11);
    assert!(right[0] > 200, "{right:?}");
}

#[test]
fn image_smoothing_controls_sampling() {
    let checker = Image::from_straight(2, 1, &[0, 0, 0, 255, 255, 255, 255, 255]).unwrap();
    let mut c = Canvas2d::new(20, 10);
    c.set_image_smoothing_enabled(false);
    c.draw_image_scaled(&checker, 0.0, 0.0, 20.0, 10.0).unwrap();
    assert_eq!(c.pixel(9, 5), [0, 0, 0, 255]);
    assert_eq!(c.pixel(10, 5), [255, 255, 255, 255]);
    c.set_image_smoothing_enabled(true);
    c.draw_image_scaled(&checker, 0.0, 0.0, 20.0, 10.0).unwrap();
    let mid = c.pixel(10, 5)[0];
    assert!(mid > 20 && mid < 235, "{mid}");
    // Minifying at high quality averages: a fine checkerboard turns grey.
    let fine: Vec<u8> = (0..64 * 64)
        .flat_map(|i| {
            let v = if (i % 64 + i / 64) % 2 == 0 { 0 } else { 255 };
            [v, v, v, 255]
        })
        .collect();
    let fine = Image::from_straight(64, 64, &fine).unwrap();
    let mut c = Canvas2d::new(8, 8);
    c.set_image_smoothing_quality(SmoothingQuality::High);
    c.draw_image_scaled(&fine, 0.0, 0.0, 8.0, 8.0).unwrap();
    let grey = c.pixel(4, 4)[0];
    assert!((110..146).contains(&grey), "{grey}");
    assert_eq!(
        c.draw_image(
            &Image::from_premultiplied(0, 0, Vec::new()).unwrap(),
            0.0,
            0.0
        ),
        Err(CanvasError::InvalidState)
    );
}

#[test]
fn image_data_round_trips_through_premultiplied_storage() {
    let mut c = Canvas2d::new(4, 1);
    let mut data = ImageData::new(4, 1).unwrap();
    data.data_mut().copy_from_slice(&[
        10, 20, 30, 255, 200, 100, 50, 128, 9, 9, 9, 0, 255, 255, 255, 1,
    ]);
    c.put_image_data(&data, 0, 0);
    let back = c.get_image_data(0, 0, 4, 1).unwrap();
    let d = back.data();
    assert_eq!(&d[0..4], &[10, 20, 30, 255]);
    assert!(
        d[4..8]
            .iter()
            .zip([200u8, 100, 50, 128])
            .all(|(a, b)| a.abs_diff(b) <= 2)
    );
    // Fully transparent pixels read back as transparent black.
    assert_eq!(&d[8..12], &[0, 0, 0, 0]);
    assert_eq!(d[15], 1);
    // Out-of-bounds reads are transparent; dirty rectangles limit writes.
    let outside = c.get_image_data(-2, 0, 3, 1).unwrap();
    assert_eq!(&outside.data()[0..8], &[0; 8]);
    let mut c = Canvas2d::new(2, 2);
    let mut red = ImageData::new(2, 2).unwrap();
    for px in red.data_mut().chunks_mut(4) {
        px.copy_from_slice(&[255, 0, 0, 255]);
    }
    c.put_image_data_dirty(&red, 0, 0, [1, 1, 5, 5]);
    assert_eq!(c.pixel(0, 0), [0, 0, 0, 0]);
    assert_eq!(c.pixel(1, 1), [255, 0, 0, 255]);
    assert_eq!(c.get_image_data(0, 0, 0, 1), Err(CanvasError::IndexSize));
}

#[test]
fn to_data_url_encodes_png() {
    let c = green_square();
    let url = c.to_data_url(Some("image/jpeg"));
    assert!(
        url.starts_with("data:image/png;base64,iVBORw0KGgo"),
        "{}",
        &url[..40]
    );
    let blob = c.to_blob(None).unwrap();
    let decoded = Image::decode(&blob.bytes).unwrap();
    assert_eq!((decoded.width(), decoded.height()), (40, 40));
    assert_eq!(
        decoded.to_straight()[(20 * 40 + 20) * 4..(20 * 40 + 20) * 4 + 4],
        [0, 255, 0, 255]
    );
    assert_eq!(Canvas2d::new(0, 10).to_data_url(None), "data:,");
}

#[test]
fn hit_testing_paths_and_strokes() {
    let mut c = Canvas2d::new(100, 100);
    c.translate(10.0, 10.0);
    c.rect(0.0, 0.0, 20.0, 20.0);
    // Points are in canvas pixels, unaffected by the transform.
    assert!(c.is_point_in_path(15.0, 15.0, FillRule::NonZero));
    assert!(c.is_point_in_path(10.0, 10.0, FillRule::NonZero));
    assert!(!c.is_point_in_path(5.0, 5.0, FillRule::NonZero));
    c.set_line_width(4.0);
    assert!(c.is_point_in_stroke(11.0, 20.0));
    assert!(!c.is_point_in_stroke(20.0, 20.0));
    let mut ring = Path2D::new();
    ring.rect(0.0, 0.0, 50.0, 50.0);
    ring.rect(10.0, 10.0, 30.0, 30.0);
    c.reset_transform();
    assert!(c.is_point_in_path2d(&ring, 25.0, 25.0, FillRule::NonZero));
    assert!(!c.is_point_in_path2d(&ring, 25.0, 25.0, FillRule::EvenOdd));
    assert!(!c.is_point_in_path(f64::NAN, 1.0, FillRule::NonZero));
}

#[test]
fn path2d_svg_data_and_add_path() {
    let triangle = Path2D::from_svg("M0 0 L10 0 L0 10 Z");
    let mut combined = Path2D::new();
    combined.add_path(
        &triangle,
        Some(&Matrix::translation(20.0, 0.0).multiply(&Matrix::scaling(2.0, 2.0))),
    );
    let mut c = Canvas2d::new(50, 30);
    c.set_fill_color("#00f");
    c.fill_path(&combined, FillRule::NonZero);
    assert_eq!(c.pixel(22, 2), [0, 0, 255, 255]);
    assert_eq!(c.pixel(2, 2), [0, 0, 0, 0]);
    // SVG arcs: a half disc.
    let arc = Path2D::from_svg("M 5 25 A 10 10 0 0 1 25 25 Z");
    c.clear_rect(0.0, 0.0, 50.0, 30.0);
    c.fill_path(&arc, FillRule::NonZero);
    assert_eq!(c.pixel(15, 20), [0, 0, 255, 255]);
    assert_eq!(c.pixel(15, 28), [0, 0, 0, 0]);
}

#[test]
fn text_metrics_alignment_and_max_width() {
    let mut c = Canvas2d::new(200, 60);
    c.set_font("20px sans-serif");
    assert_eq!(c.font(), "20px sans-serif");
    let m = c.measure_text("Hello");
    assert!(m.width > 40.0 && m.width < 80.0, "{}", m.width);
    assert!(m.actual_bounding_box_ascent > 10.0 && m.actual_bounding_box_descent >= 0.0);
    assert!(m.font_bounding_box_ascent >= m.actual_bounding_box_ascent - 0.5);
    assert!((m.em_height_ascent + m.em_height_descent - 20.0).abs() < 1e-6);
    assert!(m.alphabetic_baseline.abs() < 1e-9);
    c.set_text_align(TextAlign::Center);
    let centred = c.measure_text("Hello");
    assert!((centred.actual_bounding_box_left - centred.actual_bounding_box_right).abs() < 3.0);
    c.set_text_baseline(TextBaseline::Top);
    let top = c.measure_text("Hello");
    assert!((top.em_height_ascent).abs() < 1e-6);
    // letterSpacing widens the advance by the spacing per character.
    c.set_letter_spacing("2px");
    assert_eq!(c.letter_spacing(), "2px");
    assert!((c.measure_text("Hello").width - m.width - 10.0).abs() < 1e-6);
    // maxWidth squeezes the drawn text.
    let mut wide = Canvas2d::new(200, 40);
    wide.set_font("30px sans-serif");
    wide.fill_text("MMMMMMMM", 0.0, 30.0, Some(50.0));
    assert_eq!(wide.pixel(120, 20)[3], 0);
    let mut ink = 0;
    for x in 0..50 {
        ink += u32::from(wide.pixel(x, 20)[3] > 0);
    }
    assert!(ink > 10);
    // A non-positive maxWidth draws nothing.
    let mut none = Canvas2d::new(50, 40);
    none.fill_text("M", 0.0, 30.0, Some(0.0));
    assert!(none.surface().data.iter().all(|&v| v == 0));
}

#[test]
fn state_save_restore_and_reset() {
    let mut c = Canvas2d::new(10, 10);
    c.set_line_width(5.0);
    c.set_line_cap(LineCap::Round);
    c.save();
    c.set_line_width(9.0);
    c.translate(3.0, 3.0);
    c.restore();
    assert_eq!(c.line_width(), 5.0);
    assert!(c.get_transform().is_identity());
    c.set_line_width(-1.0);
    assert_eq!(c.line_width(), 5.0);
    c.set_line_dash(&[1.0, 2.0, 3.0]);
    assert_eq!(c.line_dash(), &[1.0, 2.0, 3.0, 1.0, 2.0, 3.0]);
    c.fill_rect(0.0, 0.0, 10.0, 10.0);
    c.reset();
    assert_eq!(c.line_width(), 1.0);
    assert_eq!(c.pixel(5, 5), [0, 0, 0, 0]);
    c.restore();
    assert_eq!(c.line_cap(), LineCap::Butt);
}
