//! Shape text and print glyphs in `hb-shape --no-glyph-names` format, for comparison
//! against HarfBuzz: `shape FONT TEXT [SCRIPT] [LANG] [FEATURES...]`.

use bmux_fonts::Face;
use bmux_fonts::shape::{Feature, Language, Script, shape};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: shape FONT TEXT [SCRIPT] [LANG] [FEATURE=VALUE...]");
        return;
    }
    let data = std::fs::read(&args[1]).expect("read font");
    let mut face = Face::parse(&data, 0).expect("parse font");
    if let Ok(vars) = std::env::var("FONT_VARIATIONS") {
        let settings: Vec<(bmux_fonts::Tag, f32)> = vars
            .split(',')
            .filter_map(|v| {
                let (tag, value) = v.split_once('=')?;
                Some((bmux_fonts::Tag::from_str_padded(tag), value.parse().ok()?))
            })
            .collect();
        face.set_variations(&settings);
    }
    let script = args
        .get(3)
        .and_then(|s| Script::from_code(s))
        .unwrap_or(Script::LATIN);
    let language = args
        .get(4)
        .filter(|s| *s != "-")
        .and_then(|s| Language::from_bcp47(s));
    let features: Vec<Feature> = args
        .iter()
        .skip(5)
        .filter_map(|f| {
            let (tag, value) = f.split_once('=').unwrap_or((f, "1"));
            Feature::parse_css(&format!("\"{tag}\" {value}"))
        })
        .collect();
    let glyphs = shape(&args[2], script, language, &features, &face);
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
            if std::env::var_os("SHOW_EXTENTS").is_some()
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
    println!("[{}]", parts.join("|"));
}
