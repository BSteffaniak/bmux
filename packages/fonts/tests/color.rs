//! Colour glyphs: `COLR` v1 / `CPAL` rendering on the vendored test font, and `sbix` /
//! `CBLC` + `CBDT` lookups on synthetic fonts.

use bmux_fonts::color::{Paint, colr_v1_paint, palette_color};
use bmux_fonts::sfnt::build_sfnt;
use bmux_fonts::tables::bitmap::ImageFormat;
use bmux_fonts::{Face, Tag};

fn colr_font() -> Vec<u8> {
    std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fonts/colr_1.ttf"
    ))
    .unwrap()
}

#[test]
fn palettes_and_paint_graphs_parse() {
    let data = colr_font();
    let face = Face::parse(&data, 0).unwrap();
    assert!(face.has_color_glyphs());
    let cpal = face.table(Tag::new(b"CPAL")).unwrap();
    assert!(palette_color(cpal, 0, 0).is_some());
    let mut kinds = std::collections::BTreeSet::new();
    fn visit(p: &Paint, kinds: &mut std::collections::BTreeSet<&'static str>) {
        match p {
            Paint::Layers(l) => {
                kinds.insert("layers");
                l.iter().for_each(|p| visit(p, kinds));
            }
            Paint::Solid { .. } => {
                kinds.insert("solid");
            }
            Paint::Linear { .. } => {
                kinds.insert("linear");
            }
            Paint::Radial { .. } => {
                kinds.insert("radial");
            }
            Paint::Sweep { .. } => {
                kinds.insert("sweep");
            }
            Paint::Glyph { paint, .. } => {
                kinds.insert("glyph");
                visit(paint, kinds);
            }
            Paint::Transform { paint, .. } => {
                kinds.insert("transform");
                visit(paint, kinds);
            }
            Paint::Composite {
                source, backdrop, ..
            } => {
                kinds.insert("composite");
                visit(source, kinds);
                visit(backdrop, kinds);
            }
        }
    }
    for g in 0..face.glyph_count() {
        if let Some(p) = colr_v1_paint(&face, g) {
            visit(&p, &mut kinds);
        }
    }
    for k in [
        "layers",
        "solid",
        "linear",
        "radial",
        "sweep",
        "glyph",
        "transform",
        "composite",
    ] {
        assert!(kinds.contains(k), "{k} missing from {kinds:?}");
    }
}

#[test]
fn colr_glyphs_render_stable_images() {
    let data = colr_font();
    let face = Face::parse(&data, 0).unwrap();
    let mut rendered = 0;
    let mut checksum = 0u64;
    for g in 0..face.glyph_count() {
        if let Some(img) = face.render_color_glyph(g, 0, [0, 0, 0, 255], 24.0, 0.0, 20.0) {
            assert_eq!(img.rgba.len(), img.width * img.height * 4);
            rendered += 1;
            checksum = checksum
                .wrapping_mul(31)
                .wrapping_add(img.rgba.iter().map(|&v| u64::from(v)).sum::<u64>());
        }
    }
    assert!(rendered > 100, "{rendered}");
    // Pinned output; update deliberately when rendering changes.
    let golden = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/golden/colr_1-checksum.txt"
    ));
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::write(
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/golden/colr_1-checksum.txt"
            ),
            format!("{rendered} {checksum}\n"),
        )
        .unwrap();
    } else {
        assert_eq!(golden.unwrap(), format!("{rendered} {checksum}\n"));
    }
}

fn minimal_tables(glyphs: u16) -> Vec<(Tag, Vec<u8>)> {
    let mut head = vec![0u8; 54];
    head[18..20].copy_from_slice(&1000u16.to_be_bytes());
    let mut maxp = vec![0u8; 6];
    maxp[0..4].copy_from_slice(&0x0000_5000u32.to_be_bytes());
    maxp[4..6].copy_from_slice(&glyphs.to_be_bytes());
    vec![(Tag::new(b"head"), head), (Tag::new(b"maxp"), maxp)]
}

#[test]
fn sbix_strikes_and_dupes_resolve() {
    // Two glyphs; strikes at 20 and 40 ppem; glyph 1 is a `dupe` of glyph 0.
    let strike = |ppem: u16, payload: &[u8]| {
        let mut s = Vec::new();
        s.extend_from_slice(&ppem.to_be_bytes());
        s.extend_from_slice(&72u16.to_be_bytes());
        let header = 4 + 3 * 4;
        let g0 = [&[0, 1, 0, 2][..], b"png ", payload].concat();
        let g1 = [&[0, 0, 0, 0][..], b"dupe", &[0, 0]].concat();
        let o0 = header;
        let o1 = o0 + g0.len();
        let o2 = o1 + g1.len();
        for o in [o0, o1, o2] {
            s.extend_from_slice(&u32::try_from(o).unwrap().to_be_bytes());
        }
        s.extend_from_slice(&g0);
        s.extend_from_slice(&g1);
        s
    };
    let a = strike(20, b"small");
    let b = strike(40, b"large");
    let mut sbix = vec![0, 1, 0, 0];
    sbix.extend_from_slice(&2u32.to_be_bytes());
    let first = 16u32;
    sbix.extend_from_slice(&first.to_be_bytes());
    sbix.extend_from_slice(&(first + u32::try_from(a.len()).unwrap()).to_be_bytes());
    sbix.extend_from_slice(&a);
    sbix.extend_from_slice(&b);
    let mut tables = minimal_tables(2);
    tables.push((Tag::new(b"sbix"), sbix));
    let font = build_sfnt(0x0001_0000, &tables);
    let face = Face::parse(&font, 0).unwrap();
    let g = face.bitmap_glyph(0, 16).unwrap();
    assert_eq!(
        (g.ppem, g.format, g.data, g.x, g.y),
        (20, ImageFormat::Png, &b"small"[..], 1, 2)
    );
    assert_eq!(face.bitmap_glyph(0, 30).unwrap().data, b"large");
    assert_eq!(face.bitmap_glyph(0, 99).unwrap().data, b"large");
    assert_eq!(face.bitmap_glyph(1, 16).unwrap().data, b"small");
}

#[test]
fn cbdt_index_formats_resolve_png_glyphs() {
    // CBDT: header then one format-17 image for glyph 3.
    let png = b"\x89PNG-data";
    let mut cbdt = vec![0, 3, 0, 0];
    let image_offset = cbdt.len();
    cbdt.extend_from_slice(&[12, 10, 1, 11, 12]); // height, width, bearingX, bearingY, advance
    cbdt.extend_from_slice(&u32::try_from(png.len()).unwrap().to_be_bytes());
    cbdt.extend_from_slice(png);
    let image_end = cbdt.len();
    // CBLC: header, one BitmapSize, one IndexSubTableArray entry, an index format 1 table.
    let mut cblc = vec![0, 3, 0, 0];
    cblc.extend_from_slice(&1u32.to_be_bytes());
    let array_offset = 8 + 48;
    let mut size = vec![0u8; 48];
    size[0..4].copy_from_slice(&u32::try_from(array_offset).unwrap().to_be_bytes());
    size[8..12].copy_from_slice(&1u32.to_be_bytes());
    size[40..42].copy_from_slice(&3u16.to_be_bytes());
    size[42..44].copy_from_slice(&3u16.to_be_bytes());
    size[44] = 109;
    size[45] = 109;
    size[46] = 32;
    cblc.extend_from_slice(&size);
    cblc.extend_from_slice(&3u16.to_be_bytes());
    cblc.extend_from_slice(&3u16.to_be_bytes());
    cblc.extend_from_slice(&8u32.to_be_bytes());
    cblc.extend_from_slice(&1u16.to_be_bytes()); // index format 1
    cblc.extend_from_slice(&17u16.to_be_bytes()); // image format 17
    cblc.extend_from_slice(&u32::try_from(image_offset).unwrap().to_be_bytes());
    cblc.extend_from_slice(&0u32.to_be_bytes());
    cblc.extend_from_slice(
        &u32::try_from(image_end - image_offset)
            .unwrap()
            .to_be_bytes(),
    );
    let mut tables = minimal_tables(4);
    tables.push((Tag::new(b"CBLC"), cblc));
    tables.push((Tag::new(b"CBDT"), cbdt));
    let font = build_sfnt(0x0001_0000, &tables);
    let face = Face::parse(&font, 0).unwrap();
    let g = face.bitmap_glyph(3, 20).unwrap();
    assert_eq!(g.format, ImageFormat::Png);
    assert_eq!(g.data, png);
    assert_eq!((g.ppem, g.width, g.height, g.x, g.y), (109, 10, 12, 1, 11));
    assert!(face.bitmap_glyph(2, 20).is_none());
}
