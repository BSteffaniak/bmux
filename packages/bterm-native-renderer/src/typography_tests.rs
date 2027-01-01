//! CPU-only quality/regression tests; no GPU or host-font assumptions except explicit resolution.
use super::*;

#[test]
fn physical_raster_limit_remains_explicit_for_large_zoom_and_dpi() {
    let raster = TextRasterizer::bundled().unwrap();
    let dpi = 2.0;
    let requested = MAX_RASTER_PIXEL_SIZE;
    let upper = MAX_LOGICAL_FONT_SIZE.min(MAX_RASTER_PIXEL_SIZE / dpi);
    let effective = f32::min(requested, upper);
    assert_eq!(effective, MAX_RASTER_PIXEL_SIZE / 2.0);
    assert!(raster.metrics(effective * dpi).is_ok());
    assert_eq!(
        raster.metrics(requested * dpi).unwrap_err(),
        TextError::InvalidPixelSize
    );
    assert!(raster.metrics(MAX_RASTER_PIXEL_SIZE + 0.01).is_err());
    assert!(raster.metrics(MIN_RASTER_PIXEL_SIZE - 0.01).is_err());
}

#[test]
fn fractional_sizes_quantize_cache_identity_without_bitmap_scaling() {
    let mut raster = TextRasterizer::bundled().unwrap();
    let a = raster
        .rasterize_cell("M", 1, TextStyle::default(), 16.251)
        .unwrap();
    let b = raster
        .rasterize_cell("M", 1, TextStyle::default(), 16.252)
        .unwrap();
    let c = raster
        .rasterize_cell("M", 1, TextStyle::default(), 16.75)
        .unwrap();
    assert!(Arc::ptr_eq(&a, &b));
    assert!(!Arc::ptr_eq(&a, &c));
    assert_ne!(a.glyphs[0].pixels, c.glyphs[0].pixels);
    assert!(
        a.glyphs[0]
            .pixels
            .iter()
            .any(|coverage| (1..255).contains(coverage))
    );
}

/// Cells start at one of four positions in a pixel (always the first when cells are whole
/// pixels wide), and their bitmaps, drawn on whole pixels, move with it.
#[test]
fn fractional_columns_bake_coverage_into_integer_bitmap_quads() {
    let mut raster = TextRasterizer::bundled().unwrap();
    for column in 0..100_u8 {
        assert_eq!(raster_origin(f32::from(column) * 9.0).1, 0);
    }
    let mut phases = std::collections::BTreeSet::new();
    let mut centers = Vec::new();
    for step in 0..8 {
        let x = 10.0 + step as f32 / 8.0;
        let (pixel, phase) = raster_origin(x);
        assert!(pixel.fract() == 0.0 && phase < 4);
        assert!((pixel + f32::from(phase) / 4.0 - x).abs() <= 0.125);
        phases.insert(phase);
        let cached = raster
            .cached_cell("e\u{301}", 1, TextStyle::default(), 17.25, phase)
            .unwrap();
        for glyph in &cached.cell.glyphs {
            assert!(glyph.x.fract() == 0.0 && glyph.y.fract() == 0.0);
        }
        // The coverage's centre of mass, on the screen.
        let glyph = &cached.cell.glyphs[0];
        let (mut mass, mut moment) = (0.0, 0.0);
        for (index, coverage) in glyph.pixels.iter().enumerate() {
            let weight = f64::from(*coverage);
            mass += weight;
            moment += weight
                * (f64::from(pixel + glyph.x + glyph.left as f32)
                    + (index % glyph.width as usize) as f64);
        }
        centers.push(moment / mass);
    }
    assert_eq!(phases.len(), 4);
    assert!((centers[4] - centers[0] - 0.5).abs() < 0.05, "{centers:?}");
}

#[test]
fn animated_sizes_and_phases_remain_bounded() {
    let mut raster = TextRasterizer::bundled().unwrap();
    for step in 0..6000 {
        let size = 10.0 + (step / 4) as f32 / 64.0;
        raster
            .cached_cell("M", 1, TextStyle::default(), size, (step % 4) as u8)
            .unwrap();
        let (entries, bytes) = raster.cache_usage();
        assert!(entries <= 4096);
        assert!(bytes <= 8 * 1024 * 1024);
    }
}

#[test]
fn unavailable_family_uses_bundled_metrics_and_style_faces() {
    let typography = RendererTypography {
        family: Some("BMUX nonexistent font 0123456789".into()),
        fallback: vec!["BMUX nonexistent fallback 0123456789".into()],
        ..Default::default()
    };
    let mut configured = TextRasterizer::with_typography(&typography).unwrap();
    let mut bundled = TextRasterizer::bundled().unwrap();
    assert_eq!(
        configured.metrics(16.25).unwrap().advance,
        bundled.metrics(16.25).unwrap().advance
    );
    for style in [
        TextStyle::default(),
        TextStyle {
            bold: true,
            italic: false,
        },
        TextStyle {
            bold: false,
            italic: true,
        },
        TextStyle {
            bold: true,
            italic: true,
        },
    ] {
        let index = configured.fonts.select("ABC", style, 1);
        assert_ne!(configured.fonts.get(index).font().charmap().map('A'), 0);
        let expected = bundled.fonts.select("ABC", style, 1);
        assert_eq!(
            configured.fonts.get(index).font().data,
            bundled.fonts.get(expected).font().data
        );
    }
}
