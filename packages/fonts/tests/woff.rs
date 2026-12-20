//! WOFF 1.0 and WOFF 2.0 decoding. The WOFF2 fixture is the upstream Source Code Pro WOFF2
//! (transformed `glyf` / `loca`) with its Brotli stream re-encoded as uncompressed
//! meta-blocks, so it decodes with the small stored-block decoder below until the owned
//! Brotli decoder is wired in.

use bmux_fonts::{Face, FontError, Path};

const FONTS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fonts");

/// Decode a Brotli stream made only of uncompressed meta-blocks.
fn stored_brotli(input: &[u8], expected: usize) -> Option<Vec<u8>> {
    let mut bit = 0usize;
    let read = |bit: &mut usize, n: usize| -> Option<u32> {
        let mut v = 0u32;
        for i in 0..n {
            let byte = *input.get(*bit / 8)?;
            v |= u32::from((byte >> (*bit % 8)) & 1) << i;
            *bit += 1;
        }
        Some(v)
    };
    if read(&mut bit, 1)? != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(expected);
    loop {
        if read(&mut bit, 1)? == 1 {
            return (read(&mut bit, 1)? == 1).then_some(out);
        }
        if read(&mut bit, 2)? != 0 {
            return None;
        }
        let len = read(&mut bit, 16)? as usize + 1;
        if read(&mut bit, 1)? != 1 {
            return None;
        }
        bit = bit.next_multiple_of(8);
        let start = bit / 8;
        out.extend_from_slice(input.get(start..start + len)?);
        bit += len * 8;
    }
}

fn woff1() -> Vec<u8> {
    let data = std::fs::read(format!("{FONTS}/SourceCodePro-Regular.ttf.woff")).unwrap();
    bmux_fonts::woff::decode(&data, 1 << 24).unwrap()
}

fn woff2() -> Vec<u8> {
    let data = std::fs::read(format!("{FONTS}/SourceCodePro-Regular.stored-brotli.woff2")).unwrap();
    bmux_fonts::woff2::decode_with(&data, 0, 1 << 24, &stored_brotli).unwrap()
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
fn woff2_without_a_decoder_is_unsupported() {
    let data = std::fs::read(format!("{FONTS}/SourceCodePro-Regular.stored-brotli.woff2")).unwrap();
    assert!(matches!(
        bmux_fonts::woff2::decode(&data, 1 << 24),
        Err(FontError::Unsupported(_))
    ));
}

#[test]
fn corrupted_woff_data_is_an_error_not_a_panic() {
    let w1 = std::fs::read(format!("{FONTS}/SourceCodePro-Regular.ttf.woff")).unwrap();
    let w2 = std::fs::read(format!("{FONTS}/SourceCodePro-Regular.stored-brotli.woff2")).unwrap();
    let mut state = 0x1234_5678u32;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        state
    };
    for cut in [0, 10, 44, 48, 100, 1000, w1.len() / 2] {
        let _ = bmux_fonts::woff::decode(&w1[..cut.min(w1.len())], 1 << 24);
        let _ =
            bmux_fonts::woff2::decode_with(&w2[..cut.min(w2.len())], 0, 1 << 24, &stored_brotli);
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
        if let Ok(sfnt) = bmux_fonts::woff2::decode_with(&b, 0, 1 << 24, &stored_brotli)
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
