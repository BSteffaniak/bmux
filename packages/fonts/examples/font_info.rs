//! Print a summary of a font file: tables, names, metrics and a few glyphs.

use bmux_fonts::{Face, face_count};

fn main() {
    let Some(path) = std::env::args().nth(1) else {
        eprintln!("usage: font_info FILE");
        return;
    };
    let data = std::fs::read(&path).expect("read font");
    for index in 0..face_count(&data).max(1) {
        let face = match Face::parse(&data, index) {
            Ok(face) => face,
            Err(error) => {
                println!("face {index}: {error}");
                continue;
            }
        };
        let tables: Vec<String> = face
            .font_ref()
            .records()
            .map(|r| r.tag.to_string())
            .collect();
        println!(
            "face {index}: {:?} {:?}",
            face.family_name(),
            face.postscript_name()
        );
        println!("  tables: {}", tables.join(" "));
        println!(
            "  upem {} glyphs {} format {:?} weight {} stretch {} italic {} mono {}",
            face.units_per_em(),
            face.glyph_count(),
            face.outline_format(),
            face.weight(),
            face.stretch(),
            face.is_italic(),
            face.is_monospace()
        );
        println!("  metrics {:?}", face.metrics());
        println!("  axes {:?}", face.axes());
        for ch in ['A', 'g', 'ب', 'Ж', '中', '😀'] {
            let g = face.glyph_index(ch);
            let path = face.glyph_path(g);
            println!(
                "  {ch:?} -> {g} adv {} cmds {}",
                face.advance(g),
                path.map_or(0, |p| p.commands.len())
            );
        }
    }
}
