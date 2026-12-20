//! Dump GSUB / GPOS scripts, features and lookups of a font.

use bmux_fonts::Face;
use bmux_fonts::Tag;
use bmux_fonts::tables::layout::LayoutTable;

fn main() {
    let path = std::env::args().nth(1).expect("font path");
    let data = std::fs::read(path).expect("read");
    let face = Face::parse(&data, 0).expect("parse");
    for (name, ext) in [(b"GSUB", 7), (b"GPOS", 9)] {
        let Some(t) = face
            .table(Tag::new(name))
            .and_then(|d| LayoutTable::parse(d, ext))
        else {
            continue;
        };
        println!(
            "{}: scripts {:?}",
            String::from_utf8_lossy(name),
            t.script_tags()
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        );
        let (req, feats) = t.language_features(&[Tag::new(b"latn")], None);
        println!("  required {req:?}");
        for f in feats {
            let tag = t.feature_tag(f).map(|t| t.to_string());
            println!(
                "  feature {f} {tag:?} lookups {:?}",
                t.feature_lookups(f, &[])
            );
        }
        for l in 0..t.lookup_count().min(400) {
            let lk = t.lookup(l);
            println!(
                "  lookup {l}: {:?}",
                lk.map(|l| (l.kind, l.flags, l.subtables.len()))
            );
        }
    }
}
