//! Pixel parity with resvg (the renderer this crate replaces) on the SVG BMUX draws:
//! `bmux_mermaid`'s SVG snapshots, rendered the way `bmux_html`'s resvg rasterizer does
//! (every family mapped to the bundled diagram font).
//!
//! Both renderers draw each snapshot at its natural size (capped at 600 px wide); a pixel
//! differs when no pixel in the other image's 3x3 neighbourhood is within
//! [`CHANNEL_TOLERANCE`] on every premultiplied channel. Text is shaped by different
//! engines, so the per-document budget is [`PIXEL_TOLERANCE`].

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use bmux_svg::{FontDb, Options, Pixmap, Transform, Tree, render};
use resvg::usvg::{self, fontdb};

const CHANNEL_TOLERANCE: u8 = 40;
const PIXEL_TOLERANCE: f64 = 0.005;
const MAX_WIDTH: f32 = 600.0;

fn resvg_fonts() -> Arc<fontdb::Database> {
    static FONTS: OnceLock<Arc<fontdb::Database>> = OnceLock::new();
    Arc::clone(FONTS.get_or_init(|| {
        let mut db = fontdb::Database::new();
        db.load_font_data(bmux_fonts::DIAGRAM_FONT.to_vec());
        let family = bmux_fonts::DIAGRAM_FONT_FAMILY;
        db.set_serif_family(family);
        db.set_sans_serif_family(family);
        db.set_monospace_family(family);
        db.set_cursive_family(family);
        db.set_fantasy_family(family);
        Arc::new(db)
    }))
}

fn collect(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            collect(&p, out);
        } else if p.extension().is_some_and(|e| e == "svg") {
            out.push(p);
        }
    }
}

/// Render with resvg; `None` when resvg rejects the document.
fn reference(svg: &str) -> Option<(usize, usize, Vec<u8>, f32)> {
    let options = usvg::Options {
        fontdb: resvg_fonts(),
        font_family: bmux_fonts::DIAGRAM_FONT_FAMILY.to_string(),
        ..usvg::Options::default()
    };
    let tree = usvg::Tree::from_str(svg, &options).ok()?;
    let size = tree.size();
    let scale = (MAX_WIDTH / size.width()).min(1.0);
    let w = (size.width() * scale).ceil().max(1.0) as u32;
    let h = (size.height() * scale).ceil().max(1.0) as u32;
    let mut pixmap = resvg::tiny_skia::Pixmap::new(w, h)?;
    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    Some((w as usize, h as usize, pixmap.take(), scale))
}

fn differing(a: &[u8], b: &[u8], w: usize, h: usize) -> f64 {
    let mut count = 0usize;
    for y in 0..h {
        for x in 0..w {
            let i = (y * w + x) * 4;
            let p = &a[i..i + 4];
            let mut ok = false;
            'n: for dy in -1i64..=1 {
                for dx in -1i64..=1 {
                    let (nx, ny) = (x as i64 + dx, y as i64 + dy);
                    if nx < 0 || ny < 0 || nx >= w as i64 || ny >= h as i64 {
                        continue;
                    }
                    let j = (ny as usize * w + nx as usize) * 4;
                    if p.iter()
                        .zip(&b[j..j + 4])
                        .all(|(u, v)| u.abs_diff(*v) <= CHANNEL_TOLERANCE)
                    {
                        ok = true;
                        break 'n;
                    }
                }
            }
            if !ok {
                count += 1;
            }
        }
    }
    count as f64 / (w * h) as f64
}

#[test]
fn mermaid_snapshots_match_resvg() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../mermaid/tests/snapshots");
    let mut files = Vec::new();
    collect(&dir, &mut files);
    assert!(
        !files.is_empty(),
        "no mermaid snapshots under {}",
        dir.display()
    );
    let options = Options {
        fonts: Some(Arc::new(FontDb::diagram())),
        font_family: bmux_fonts::DIAGRAM_FONT_FAMILY.to_owned(),
        ..Options::default()
    };
    // Debug builds sample the snapshots to keep the suite quick.
    let step = if cfg!(debug_assertions) { 10 } else { 1 };
    let mut failures = Vec::new();
    let mut compared = 0usize;
    for f in files.iter().step_by(step) {
        let svg = std::fs::read_to_string(f).expect("read snapshot");
        let Some((w, h, expected, scale)) = reference(&svg) else {
            continue;
        };
        let tree = Tree::from_str(&svg, &options).expect("bmux_svg parses what resvg parses");
        let mut pixmap = Pixmap::new(w, h);
        render(&tree, Transform::scale(scale, scale), &mut pixmap);
        let d =
            differing(&pixmap.data, &expected, w, h).max(differing(&expected, &pixmap.data, w, h));
        compared += 1;
        let name = f.strip_prefix(&dir).unwrap_or(f).display().to_string();
        println!("{name:60} {:.3}%", d * 100.0);
        if d > PIXEL_TOLERANCE {
            failures.push((name, d));
        }
    }
    println!(
        "{} / {compared} snapshots within tolerance",
        compared - failures.len()
    );
    assert!(
        failures.is_empty(),
        "snapshots differing from resvg: {failures:#?}"
    );
}
