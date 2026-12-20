//! A curated subset of the resvg test suite (`tests/resvg/`, MIT / Apache-2.0), compared
//! with a perceptual tolerance.
//!
//! Each test renders at 300 px wide (as resvg's harness does) and is compared with its
//! reference PNG: a pixel counts as different when no pixel in the reference's 3x3
//! neighbourhood is within [`CHANNEL_TOLERANCE`] on every premultiplied channel, and a test
//! passes when at most [`PIXEL_TOLERANCE`] of its pixels differ.
//!
//! `tests/resvg/passing.txt` lists the tests known to pass; the test fails if any of them
//! regresses and prints pass rates per category. Set `BMUX_SVG_UPDATE_PASSING=1` to
//! rewrite the list, and `BMUX_SVG_RESVG_DIR=<resvg>/crates/resvg/tests` to run against a
//! full resvg checkout instead of the vendored subset.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bmux_svg::fonts::{Family, FontDatabase};
use bmux_svg::{FontDb, Options, Pixmap, Transform, Tree, render};

const CHANNEL_TOLERANCE: u8 = 40;
const PIXEL_TOLERANCE: f64 = 0.002;
const IMAGE_WIDTH: f32 = 300.0;

fn suite_dir() -> PathBuf {
    std::env::var_os("BMUX_SVG_RESVG_DIR").map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/resvg"),
        PathBuf::from,
    )
}

fn fonts(dir: &Path) -> Arc<FontDb> {
    let mut db = FontDatabase::new();
    let mut paths: Vec<PathBuf> = std::fs::read_dir(dir.join("fonts"))
        .map(|r| r.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    paths.sort();
    for p in paths {
        if p.extension().is_some_and(|e| e == "ttf" || e == "otf") {
            db.load_font_file(p);
        }
    }
    db.set_generic_families(&Family::Serif, vec!["Noto Serif".into()]);
    db.set_generic_families(&Family::SansSerif, vec!["Noto Sans".into()]);
    db.set_generic_families(&Family::Cursive, vec!["Yellowtail".into()]);
    db.set_generic_families(&Family::Fantasy, vec!["Sedgwick Ave Display".into()]);
    db.set_generic_families(&Family::Monospace, vec!["Noto Mono".into()]);
    Arc::new(FontDb::new(db))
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
        } else if p.extension().is_some_and(|e| e == "svg") && p.with_extension("png").exists() {
            out.push(p);
        }
    }
}

/// Fraction of differing pixels, or `None` when the test could not render.
fn compare(svg: &Path, options: &Options) -> Option<f64> {
    let data = std::fs::read(svg).ok()?;
    let reference = bmux_raster::decode(
        &std::fs::read(svg.with_extension("png")).ok()?,
        4096,
        4096,
        1 << 28,
    )
    .ok()?;
    let mut options = options.clone();
    let base = svg.parent()?.to_path_buf();
    options.image_loader = Some(Arc::new(move |href: &str| {
        let p = base.join(href);
        std::fs::read(p).ok()
    }));
    let tree = match Tree::from_data(&data, &options) {
        Ok(t) => t,
        // A document resvg rejects has no reference to compare with; an error matches an
        // empty reference.
        Err(_) => {
            return Some(if reference.rgba.chunks(4).all(|p| p[3] == 0) {
                0.0
            } else {
                1.0
            });
        }
    };
    let size = tree.size();
    let w = IMAGE_WIDTH;
    let h = (size.height() * w / size.width().ceil()).ceil();
    // Matches resvg's `to_int_size().scale_to_width()`.
    let (pw, ph) = (reference.width as usize, reference.height as usize);
    let _ = h;
    let mut pixmap = Pixmap::new(pw, ph);
    #[allow(clippy::cast_precision_loss)]
    let ts = Transform::scale(pw as f32 / size.width(), ph as f32 / size.height());
    render(&tree, ts, &mut pixmap);
    let expected: Vec<[u8; 4]> = reference
        .rgba
        .chunks(4)
        .map(|p| bmux_raster::path::composite::premultiply([p[0], p[1], p[2], p[3]]))
        .collect();
    let actual = &pixmap.data;
    let mut differing = 0usize;
    for y in 0..ph {
        for x in 0..pw {
            let i = (y * pw + x) * 4;
            let a = [actual[i], actual[i + 1], actual[i + 2], actual[i + 3]];
            let close = |e: [u8; 4]| {
                a.iter()
                    .zip(e)
                    .all(|(&p, q)| p.abs_diff(q) <= CHANNEL_TOLERANCE)
            };
            let mut ok = false;
            'n: for dy in -1i64..=1 {
                for dx in -1i64..=1 {
                    let (nx, ny) = (x as i64 + dx, y as i64 + dy);
                    if nx < 0 || ny < 0 || nx >= pw as i64 || ny >= ph as i64 {
                        continue;
                    }
                    if close(expected[ny as usize * pw + nx as usize]) {
                        ok = true;
                        break 'n;
                    }
                }
            }
            if !ok {
                differing += 1;
            }
        }
    }
    if let Some(dir) = std::env::var_os("BMUX_SVG_DUMP_DIR") {
        // Reference on the left, ours on the right.
        let mut out = vec![0u8; pw * 2 * ph * 4];
        let ours = pixmap.to_straight();
        for y in 0..ph {
            let row = y * pw * 2 * 4;
            out[row..row + pw * 4].copy_from_slice(&reference.rgba[y * pw * 4..(y + 1) * pw * 4]);
            out[row + pw * 4..row + pw * 8].copy_from_slice(&ours[y * pw * 4..(y + 1) * pw * 4]);
        }
        let name = svg.to_string_lossy().replace('/', "_");
        if let Ok(png) = bmux_raster::encode_png(
            u32::try_from(pw * 2).ok()?,
            u32::try_from(ph).ok()?,
            4,
            &out,
        ) {
            let _ = std::fs::write(
                Path::new(&dir).join(format!("{}.png", name.trim_end_matches(".svg"))),
                png,
            );
        }
    }
    Some(differing as f64 / (pw * ph) as f64)
}

#[test]
fn resvg_suite() {
    let dir = suite_dir();
    let mut files = Vec::new();
    collect(&dir.join("tests"), &mut files);
    assert!(
        !files.is_empty(),
        "no resvg tests found under {}",
        dir.display()
    );
    let options = Options {
        fonts: Some(fonts(&dir)),
        ..Options::default()
    };
    let mut per_category: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    let mut passing = BTreeSet::new();
    let mut failing = Vec::new();
    let only = std::env::var("BMUX_SVG_ONLY").unwrap_or_default();
    // Unoptimized builds check every eighth test; release builds check them all.
    let sampled = cfg!(debug_assertions) && only.is_empty();
    let step = if sampled { 8 } else { 1 };
    for f in files.iter().step_by(step) {
        if !only.is_empty() && !f.to_string_lossy().contains(&only) {
            continue;
        }
        let rel = f
            .strip_prefix(dir.join("tests"))
            .unwrap_or(f)
            .with_extension("");
        let name = rel.to_string_lossy().replace('\\', "/");
        let category = name.split('/').take(2).collect::<Vec<_>>().join("/");
        let result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| compare(f, &options)));
        let ok = matches!(result, Ok(Some(d)) if d <= PIXEL_TOLERANCE);
        let entry = per_category.entry(category).or_default();
        entry.1 += 1;
        if ok {
            entry.0 += 1;
            passing.insert(name);
        } else {
            failing.push((name, result.ok().flatten()));
        }
    }
    let mut top: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    for (cat, (p, t)) in &per_category {
        println!("{cat:48} {p:4}/{t:<4}");
        let e = top
            .entry(cat.split('/').next().unwrap_or("").to_owned())
            .or_default();
        e.0 += p;
        e.1 += t;
    }
    let (mut tp, mut tt) = (0, 0);
    for (cat, (p, t)) in &top {
        println!(
            "TOTAL {cat:42} {p:4}/{t:<4} ({:.1}%)",
            100.0 * *p as f64 / *t as f64
        );
        tp += p;
        tt += t;
    }
    println!(
        "TOTAL {:42} {tp:4}/{tt:<4} ({:.1}%)",
        "all",
        100.0 * tp as f64 / tt as f64
    );
    if std::env::var_os("BMUX_SVG_SHOW_FAILING").is_some() {
        for (name, d) in &failing {
            println!("FAIL {name} {d:?}");
        }
    }
    let list = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/resvg/passing.txt");
    if std::env::var_os("BMUX_SVG_UPDATE_PASSING").is_some() && !sampled {
        let text: String = passing.iter().map(|n| format!("{n}\n")).collect();
        std::fs::write(&list, text).expect("write passing.txt");
        return;
    }
    if std::env::var_os("BMUX_SVG_RESVG_DIR").is_some() {
        return;
    }
    let expected = std::fs::read_to_string(&list).unwrap_or_default();
    let ran: BTreeSet<String> = files
        .iter()
        .step_by(step)
        .map(|f| {
            f.strip_prefix(dir.join("tests"))
                .unwrap_or(f)
                .with_extension("")
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect();
    let regressed: Vec<&str> = expected
        .lines()
        .filter(|l| !l.is_empty() && ran.contains(*l) && !passing.contains(*l))
        .collect();
    assert!(
        regressed.is_empty(),
        "regressed resvg tests: {regressed:#?}"
    );
}
