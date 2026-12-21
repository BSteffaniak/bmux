//! Parsing, outlines, variations, shaping and rasterization against the bundled fonts and
//! the vendored OFL test fonts. Expected shaping results come from HarfBuzz 12.1
//! (`hb-shape --no-glyph-names --utf8-clusters`), used as an oracle; see the README.

use bmux_fonts::shape::{
    Direction, Feature, GlyphPosition, Language, Script, ShapeOptions, shape, shape_with,
};
use bmux_fonts::{Face, OutlineFormat, Tag};

const FONTS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fonts");

fn font(name: &str) -> Vec<u8> {
    std::fs::read(format!("{FONTS}/{name}")).unwrap()
}

fn format(glyphs: &[GlyphPosition], face: Option<&Face<'_>>) -> String {
    let parts: Vec<String> = glyphs
        .iter()
        .map(|g| {
            let mut s = format!("{}={}", g.glyph_id, g.cluster);
            if g.x_offset != 0 || g.y_offset != 0 {
                s.push_str(&format!("@{},{}", g.x_offset, g.y_offset));
            }
            s.push_str(&format!("+{}", g.x_advance));
            if g.y_advance != 0 {
                s.push_str(&format!(",{}", g.y_advance));
            }
            if let Some(face) = face
                && let Some(b) = face.glyph_path(g.glyph_id).and_then(|p| p.control_bounds())
            {
                s.push_str(&format!(
                    "<{},{},{},{}>",
                    b[0].round(),
                    b[3].round(),
                    (b[2] - b[0]).round(),
                    (b[1] - b[3]).round()
                ));
            }
            s
        })
        .collect();
    format!("[{}]", parts.join("|"))
}

#[test]
fn bundled_diagram_font_parses_with_metrics_and_names() {
    let face = Face::parse(bmux_fonts::DIAGRAM_FONT, 0).unwrap();
    assert_eq!(face.family_name().as_deref(), Some("BMUX Diagram"));
    assert_eq!(face.units_per_em(), 1000);
    assert_eq!(face.outline_format(), OutlineFormat::TrueType);
    let m = face.metrics();
    assert!((m.ascent - 1020.0).abs() < f32::EPSILON);
    assert!((m.descent + 300.0).abs() < f32::EPSILON);
    let a = face.glyph_index('A');
    assert_ne!(a, 0);
    assert!((face.advance(a) - 600.0).abs() < f32::EPSILON);
    assert!(face.glyph_path(a).is_some());
    assert_eq!(face.weight(), 400);
    assert!(!face.is_italic());
}

#[test]
fn every_glyph_of_every_test_font_outlines_without_panicking() {
    for name in [
        "FiraCode-VF.ttf",
        "FiraCode-Regular-Symbol.otf",
        "NotoSansArabic-Regular.ttf",
        "colr_1.ttf",
    ] {
        let data = font(name);
        let face = Face::parse(&data, 0).unwrap();
        let mut drawn = 0;
        for g in 0..face.glyph_count() {
            if face.glyph_path(g).is_some() {
                drawn += 1;
            }
        }
        assert!(drawn > 0, "{name}");
    }
}

#[test]
fn cff_outlines_match_reference_extents() {
    let data = font("FiraCode-Regular-Symbol.otf");
    let face = Face::parse(&data, 0).unwrap();
    assert_eq!(face.outline_format(), OutlineFormat::Cff);
    let glyphs = shape("\u{e100}\u{e101}\u{e120}", Script::LATIN, None, &[], &face);
    assert_eq!(
        format(&glyphs, Some(&face)),
        "[17=0+600<-1102,527,1604,-527>|18=3+657<-527,578,1054,-480>|49=6+600<-487,689,1037,-871>]"
    );
}

#[test]
fn variable_outlines_follow_gvar_and_avar() {
    let data = font("FiraCode-VF.ttf");
    let mut face = Face::parse(&data, 0).unwrap();
    assert_eq!(face.axes().len(), 1);
    assert_eq!(face.axes()[0].tag, Tag::new(b"wght"));
    let wght = Tag::new(b"wght");
    face.set_variations(&[(wght, 300.0)]);
    let glyphs = shape("Wag&", Script::LATIN, None, &[], &face);
    assert_eq!(
        format(&glyphs, Some(&face)),
        "[114=0+1200<14,1374,1172,-1374>|138=1+1200<157,1069,865,-1090>|172=2+1200<152,1145,943,-1563>|1318=3+1200<117,1391,1027,-1411>]"
    );
    face.set_variations(&[(wght, 700.0)]);
    let glyphs = shape("Wag&", Script::LATIN, None, &[], &face);
    assert_eq!(
        format(&glyphs, Some(&face)),
        "[114=0+1200<-6,1386,1212,-1386>|138=1+1200<70,1097,1034,-1131>|172=2+1200<62,1232,1095,-1675>|1318=3+1200<75,1419,1081,-1453>]"
    );
    assert!(face.named_instances().len() >= 2);
}

#[test]
fn shaping_matches_harfbuzz_on_the_corpus() {
    let corpus =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/shaping.tsv")).unwrap();
    let mut faces: Vec<(String, Vec<u8>)> = Vec::new();
    let mut total = 0;
    let mut failures = Vec::new();
    // Script -> (passed, total).
    let mut per_script: std::collections::BTreeMap<String, (usize, usize)> =
        std::collections::BTreeMap::new();
    for line in corpus.lines().filter(|l| !l.is_empty()) {
        let fields: Vec<&str> = line.split('\t').collect();
        let (name, script, lang, text, expected) =
            (fields[0], fields[1], fields[2], fields[3], fields[4]);
        let options = fields.get(5).copied().unwrap_or("");
        if !faces.iter().any(|(n, _)| n == name) {
            faces.push((name.to_owned(), font(name)));
        }
        let data = &faces.iter().find(|(n, _)| n == name).unwrap().1;
        let face = Face::parse(data, 0).unwrap();
        let language = if lang == "-" {
            None
        } else {
            Language::from_bcp47(lang)
        };
        let script_code = Script::from_code(script).unwrap();
        let direction = match options {
            "ttb" => Direction::Ttb,
            _ if script_code.is_rtl() => Direction::Rtl,
            _ => Direction::Ltr,
        };
        let shape_options = ShapeOptions {
            direction,
            language,
            ..ShapeOptions::default()
        };
        let glyphs = shape_with(text, script_code, &shape_options, &face);
        let got = format(&glyphs, None);
        total += 1;
        let entry = per_script.entry(script.to_owned()).or_default();
        entry.1 += 1;
        if got == expected {
            entry.0 += 1;
        } else {
            failures.push(format!(
                "{name} {script} {text:?}\n  expected {expected}\n  got      {got}"
            ));
        }
    }
    for (script, (passed, count)) in &per_script {
        println!("{script}: {passed}/{count}");
    }
    assert!(total >= 160);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn features_can_be_disabled_and_ranged() {
    let data = font("FiraCode-VF.ttf");
    let face = Face::parse(&data, 0).unwrap();
    let with = shape("->", Script::LATIN, None, &[], &face);
    let without = shape("->", Script::LATIN, None, &[Feature::off(*b"calt")], &face);
    assert_ne!(with[0].glyph_id, without[0].glyph_id);
    assert_eq!(without[0].glyph_id, face.glyph_index('-'));
    let mut ranged = Feature::off(*b"calt");
    ranged.start = 0;
    ranged.end = 2;
    let partial = shape("->->", Script::LATIN, None, &[ranged], &face);
    assert_eq!(partial[0].glyph_id, face.glyph_index('-'));
    assert_eq!(partial[2].glyph_id, with[0].glyph_id);
    assert_eq!(Feature::parse_css("\"ss01\" 2").unwrap().value, 2);
    assert_eq!(Feature::parse_css("'liga' off").unwrap().value, 0);
}

#[test]
fn arabic_takes_joined_forms_in_visual_order() {
    let data = font("NotoSansArabic-Regular.ttf");
    let face = Face::parse(&data, 0).unwrap();
    let glyphs = shape("بسم", Script::ARABIC, None, &[], &face);
    assert_eq!(
        format(&glyphs, Some(&face)),
        "[77=4+562<10,362,602,-755>|36=2+850<0,345,900,-350>|316=0@31,-3+0<26,-89,99,-99>|19=0+269<0,403,219,-408>]"
    );
    // Isolated beh differs from the initial form.
    let isolated = shape("ب", Script::ARABIC, None, &[], &face);
    assert_ne!(isolated.last().unwrap().glyph_id, glyphs[3].glyph_id);
}

#[test]
fn rasterized_glyph_matches_the_golden_mask() {
    let face = Face::parse(bmux_fonts::DIAGRAM_FONT, 0).unwrap();
    let golden_path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/golden/diagram-A-16px.txt"
    );
    let mut text = String::new();
    for (name, ch, x) in [
        ("A at 0.00", 'A', 0.0),
        ("A at 0.25", 'A', 0.25),
        ("g at 0.50", 'g', 0.5),
    ] {
        let mask = face.rasterize(face.glyph_index(ch), 16.0, x, 12.0);
        text.push_str(&format!(
            "{name}: {}x{} at ({}, {}) total {}\n",
            mask.width,
            mask.height,
            mask.left,
            mask.top,
            mask.total()
        ));
        for row in mask.data.chunks(mask.width.max(1)) {
            let line: String = row
                .iter()
                .map(|&v| char::from(b" .:-=+*#%@"[usize::from(v) * 9 / 255]))
                .collect();
            text.push_str(&format!("|{line}|\n"));
        }
    }
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::write(golden_path, &text).unwrap();
    }
    let golden = std::fs::read_to_string(golden_path).unwrap();
    assert_eq!(text, golden);
}

#[test]
fn cmap_variation_sequences_and_collections() {
    let face = Face::parse(bmux_fonts::DIAGRAM_FONT, 0).unwrap();
    // Text presentation selector falls back to the default glyph when unmapped.
    let g = face.glyph_index('A');
    assert_eq!(face.glyph_variant('A', '\u{fe0e}').unwrap_or(g), g);
    // A one-face collection built around the font resolves table offsets.
    let data = bmux_fonts::DIAGRAM_FONT;
    let mut ttc = b"ttcf\x00\x01\x00\x00\x00\x00\x00\x01\x00\x00\x00\x10".to_vec();
    ttc.extend_from_slice(data);
    let count = usize::from(u16::from_be_bytes([data[4], data[5]]));
    for i in 0..count {
        let at = 16 + 12 + i * 16 + 8;
        let v = u32::from_be_bytes(ttc[at..at + 4].try_into().unwrap()) + 16;
        ttc[at..at + 4].copy_from_slice(&v.to_be_bytes());
    }
    assert_eq!(bmux_fonts::face_count(&ttc), 1);
    let face = Face::parse(&ttc, 0).unwrap();
    assert_eq!(face.glyph_index('A'), g);
    assert!(face.glyph_path(g).is_some());
    assert!(Face::parse(&ttc, 1).is_err());
}

/// A deterministic xorshift generator for corruption tests.
struct Rng(u32);

impl Rng {
    fn next(&mut self) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        self.0
    }
}

fn exercise(data: &[u8]) {
    let Ok(mut face) = Face::parse(data, 0) else {
        return;
    };
    let _ = face.metrics();
    let _ = face.family_name();
    let wght = Tag::new(b"wght");
    face.set_variations(&[(wght, 650.0)]);
    for text in ["office ->", "بسم الله", "Ёж"] {
        let glyphs = shape(
            text,
            if text.starts_with('ب') {
                Script::ARABIC
            } else {
                Script::LATIN
            },
            None,
            &[],
            &face,
        );
        for g in glyphs.iter().take(8) {
            let _ = face.rasterize(g.glyph_id, 12.0, 0.3, 10.0);
        }
    }
    for g in 0..face.glyph_count().min(64) {
        let _ = face.glyph_path(g);
        let _ = face.advance(g);
    }
}

#[test]
fn corrupted_fonts_never_panic() {
    let mut rng = Rng(0x9e37_79b9);
    for name in [
        "FiraCode-VF.ttf",
        "FiraCode-Regular-Symbol.otf",
        "NotoSansArabic-Regular.ttf",
        "colr_1.ttf",
    ] {
        let original = font(name);
        // Truncations.
        for cut in [
            0,
            4,
            12,
            40,
            200,
            1000,
            original.len() / 3,
            original.len() / 2,
            original.len() - 1,
        ] {
            exercise(&original[..cut.min(original.len())]);
        }
        // Bit flips, concentrated in the first 64 KiB where directories and headers live.
        for _ in 0..40 {
            let mut data = original.clone();
            for _ in 0..1 + rng.next() % 16 {
                let span = data.len().min(65_536);
                let at = rng.next() as usize % span;
                data[at] ^= 1 << (rng.next() % 8);
            }
            exercise(&data);
        }
        // Random overwrites anywhere.
        for _ in 0..20 {
            let mut data = original.clone();
            for _ in 0..64 {
                let at = rng.next() as usize % data.len();
                data[at] = (rng.next() & 0xff) as u8;
            }
            exercise(&data);
        }
    }
    for len in 0..128 {
        let bytes: Vec<u8> = (0..len).map(|_| (rng.next() & 0xff) as u8).collect();
        exercise(&bytes);
        let mut otto = b"OTTO".to_vec();
        otto.extend_from_slice(&bytes);
        exercise(&otto);
    }
}
