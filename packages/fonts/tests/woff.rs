//! WOFF 1.0 and WOFF 2.0 decoding. Both fixtures are the same upstream Source Code Pro
//! release: the WOFF2 one has transformed `glyf` / `loca` and a real Brotli stream, so it
//! goes through `switchy_brotli`, the `glyf` / `hmtx` reconstruction and `decode_font`.

use bmux_fonts::{Face, FontError, Path};

const FONTS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fonts");
const WOFF2: &str = "SourceCodePro-Regular.ttf.woff2";

fn read(name: &str) -> Vec<u8> {
    std::fs::read(format!("{FONTS}/{name}")).unwrap()
}

/// The built-in decoder through the callback entry point, to exercise `decode_with`.
fn brotli(input: &[u8], expected: usize) -> Option<Vec<u8>> {
    switchy_brotli::decompress(input, expected).ok()
}

fn woff1() -> Vec<u8> {
    bmux_fonts::woff::decode(&read("SourceCodePro-Regular.ttf.woff"), 1 << 24).unwrap()
}

fn woff2() -> Vec<u8> {
    bmux_fonts::woff2::decode(&read(WOFF2), 1 << 24).unwrap()
}

#[test]
fn woff1_decodes_to_a_usable_face() {
    let sfnt = woff1();
    let face = Face::parse(&sfnt, 0).unwrap();
    assert_eq!(face.family_name().as_deref(), Some("Source Code Pro"));
    assert!(face.glyph_path(face.glyph_index('g')).is_some());
}

#[test]
fn woff2_glyf_transform_matches_the_woff1_font() {
    let a = woff1();
    let b = woff2();
    let fa = Face::parse(&a, 0).unwrap();
    let fb = Face::parse(&b, 0).unwrap();
    assert_eq!(fa.glyph_count(), fb.glyph_count());
    assert_eq!(fa.family_name(), fb.family_name());
    let mut outlined = 0;
    for g in 0..fa.glyph_count() {
        let pa: Option<Path> = fa.glyph_path(g);
        let pb: Option<Path> = fb.glyph_path(g);
        assert_eq!(pa, pb, "glyph {g}");
        assert!(
            (fa.advance(g) - fb.advance(g)).abs() < f32::EPSILON,
            "glyph {g}"
        );
        assert_eq!(fa.h_metrics(g), fb.h_metrics(g), "glyph {g}");
        outlined += usize::from(pa.is_some());
    }
    assert!(outlined > 500);
    for ch in ['A', 'g', 'Ж', '→'] {
        assert_eq!(fa.glyph_index(ch), fb.glyph_index(ch));
    }
}

#[test]
fn woff2_decodes_through_decode_font_and_every_entry_point() {
    let data = read(WOFF2);
    let sfnt = woff2();
    assert_eq!(
        bmux_fonts::decode_font(&data, 1 << 24).unwrap().as_ref(),
        sfnt.as_slice()
    );
    assert_eq!(
        bmux_fonts::woff2::decode_face(&data, 0, 1 << 24).unwrap(),
        sfnt
    );
    assert_eq!(
        bmux_fonts::woff2::decode_with(&data, 0, 1 << 24, &brotli).unwrap(),
        sfnt
    );
    let face = Face::parse(&sfnt, 0).unwrap();
    assert_eq!(face.family_name().as_deref(), Some("Source Code Pro"));
    let mask = face.rasterize(face.glyph_index('g'), 32.0, 0.0, 24.0);
    assert!(mask.total() > 0, "the decoded glyph renders");
}

#[test]
fn woff2_limits_and_bad_input_are_errors() {
    let data = read(WOFF2);
    assert_eq!(
        bmux_fonts::woff2::decode(&data, 1000),
        Err(FontError::LimitExceeded)
    );
    assert_eq!(
        bmux_fonts::woff2::decode_face(&data, 1, 1 << 24),
        Err(FontError::FaceIndexOutOfRange)
    );
    assert_eq!(
        bmux_fonts::woff2::decode(b"not a font", 1 << 24),
        Err(FontError::UnknownFormat)
    );
    // A Brotli stream cut short does not decompress to the declared size.
    let mut cut = data.clone();
    cut.truncate(data.len() - 64);
    assert!(matches!(
        bmux_fonts::woff2::decode(&cut, 1 << 24),
        Err(FontError::Malformed(_))
    ));
}

#[test]
fn corrupted_woff_data_is_an_error_not_a_panic() {
    let w1 = std::fs::read(format!("{FONTS}/SourceCodePro-Regular.ttf.woff")).unwrap();
    let w2 = read(WOFF2);
    let mut state = 0x1234_5678u32;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        state
    };
    for cut in [0, 10, 44, 48, 100, 1000, w1.len() / 2] {
        let _ = bmux_fonts::woff::decode(&w1[..cut.min(w1.len())], 1 << 24);
        let _ = bmux_fonts::woff2::decode(&w2[..cut.min(w2.len())], 1 << 24);
    }
    for _ in 0..60 {
        let mut a = w1.clone();
        let mut b = w2.clone();
        for _ in 0..8 {
            let i = next() as usize % 2048.min(a.len());
            a[i] ^= 1 << (next() % 8);
            let j = next() as usize % b.len();
            b[j] ^= 1 << (next() % 8);
        }
        if let Ok(sfnt) = bmux_fonts::woff::decode(&a, 1 << 24)
            && let Ok(face) = Face::parse(&sfnt, 0)
        {
            let _ = face.glyph_path(face.glyph_index('a'));
        }
        if let Ok(sfnt) = bmux_fonts::woff2::decode(&b, 1 << 24)
            && let Ok(face) = Face::parse(&sfnt, 0)
        {
            for g in 0..face.glyph_count().min(50) {
                let _ = face.glyph_path(g);
            }
        }
    }
    assert_eq!(
        bmux_fonts::woff::decode(&w1, 1000),
        Err(FontError::LimitExceeded)
    );
}
