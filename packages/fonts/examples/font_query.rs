//! Query system fonts: `font_query FAMILY[,FAMILY...] [WEIGHT] [STYLE] [CHAR]`.

use bmux_fonts::system::{Family, FontDatabase, FontQuery, Style};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut db = FontDatabase::new();
    let start = std::time::Instant::now();
    db.load_system_fonts();
    let faces = db.faces().count();
    println!("{faces} faces indexed in {:?}", start.elapsed());
    let families = args.get(1).map_or_else(
        || vec![Family::SansSerif],
        |f| f.split(',').map(Family::parse).collect(),
    );
    let query = FontQuery {
        families,
        weight: args.get(2).and_then(|w| w.parse().ok()).unwrap_or(400.0),
        style: match args.get(3).map(String::as_str) {
            Some("italic") => Style::Italic,
            Some("oblique") => Style::Oblique,
            _ => Style::Normal,
        },
        ..FontQuery::default()
    };
    if let Some(id) = db.query(&query) {
        println!("match: {:?}", db.face(id));
    } else {
        println!("no match");
    }
    if let Some(ch) = args.get(4).and_then(|s| s.chars().next()) {
        let id = db.fallback(ch, &query);
        println!(
            "fallback for {ch:?}: {:?}",
            id.and_then(|id| db.face(id))
                .map(|f| (&f.families, &f.source))
        );
    }
}
