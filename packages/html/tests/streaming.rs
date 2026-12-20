//! Streaming documents: every update re-parses the source and reconciles the document with
//! it. Whatever prefixes came first, the full source lays out exactly as a fresh load.

#![cfg(any(feature = "blitz", feature = "native"))]

use std::sync::Arc;

use bmux_html::HtmlEngine;
use bmux_html::models::{CellPoint, LayoutSnapshot, PagePolicy, ScriptPolicy, Viewport};

const CORPUS: [(&str, &str); 4] = [
    ("guide", include_str!("fixtures/streaming/guide.html")),
    (
        "dashboard",
        include_str!("fixtures/streaming/dashboard.html"),
    ),
    ("report", include_str!("fixtures/streaming/report.html")),
    (
        "long-article",
        include_str!("fixtures/streaming/long-article.html"),
    ),
];

macro_rules! streaming {
    ($name:ident, $engine:expr) => {
        mod $name {
            use super::*;

            fn engine() -> HtmlEngine {
                $engine
            }

fn viewport() -> Viewport {
    Viewport::new(72, 24)
}

fn fresh(source: &str) -> Arc<LayoutSnapshot> {
    engine()
        .load(source, None, PagePolicy::default())
        .unwrap()
        .layout(viewport())
}

/// The snapshot with node and island identities (and the band signatures over them) removed (a fresh load numbers nodes in
/// parse order; a reconciled document keeps the numbers of the nodes it kept) and the
/// streaming mark cleared.
fn comparable(snapshot: &LayoutSnapshot) -> String {
    let mut snapshot = snapshot.clone();
    snapshot.streaming = false;
    // Signatures hash node ids too.
    for band in &mut snapshot.bands {
        band.signature = 0;
    }
    let text = format!("{snapshot:#?}");
    let mut out = String::with_capacity(text.len());
    let mut rest = text.as_str();
    while let Some(at) = ["NodeId(", "IslandId("]
        .iter()
        .filter_map(|marker| rest.find(marker).map(|at| (at, marker.len())))
        .min()
    {
        let (start, len) = at;
        out.push_str(&rest[..start + len]);
        rest = rest[start + len..]
            .trim_start()
            .trim_start_matches(|c: char| c.is_ascii_digit());
    }
    out.push_str(rest);
    out
}

/// Deterministic cut points: every char boundary near `count` evenly spread offsets, plus
/// pseudo-random ones.
fn cut_points(source: &str, count: usize, seed: u64) -> Vec<usize> {
    let mut state = seed;
    let mut cuts = (1..count)
        .map(|index| source.len() * index / count)
        .chain((0..count).map(|_| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            usize::try_from(state >> 33).unwrap_or(0) % source.len().max(1)
        }))
        .map(|mut cut| {
            while !source.is_char_boundary(cut) {
                cut -= 1;
            }
            cut
        })
        .collect::<Vec<_>>();
    cuts.sort_unstable();
    cuts.dedup();
    cuts
}

#[test]
fn every_prefix_sequence_converges_on_a_fresh_load() {
    for (name, source) in CORPUS {
        let expected = comparable(&fresh(source));
        let document = engine()
            .load_streaming(None, PagePolicy::default())
            .unwrap();
        for cut in cut_points(source, 24, name.len() as u64) {
            document.update(&source[..cut]).unwrap();
            let snapshot = document.layout(viewport());
            assert!(snapshot.streaming, "{name}");
            assert!(
                snapshot.error.is_none(),
                "{name} at {cut}: {:?}",
                snapshot.error
            );
        }
        document.update(source).unwrap();
        assert_eq!(comparable(&document.layout(viewport())), expected, "{name}");
    }
}

#[test]
fn going_back_to_a_shorter_source_converges_too() {
    let (_, source) = CORPUS[2];
    let document = engine()
        .load_streaming(None, PagePolicy::default())
        .unwrap();
    document.update(source).unwrap();
    let _ = document.layout(viewport());
    let half = &source[..source.len() / 2];
    document.update(half).unwrap();
    assert_eq!(
        comparable(&document.layout(viewport())),
        comparable(&fresh(half))
    );
}

/// The node id of the first box whose text run contains `text`.
fn node_of(snapshot: &LayoutSnapshot, text: &str) -> bmux_html::models::NodeId {
    snapshot
        .runs
        .iter()
        .find(|run| run.text.contains(text))
        .unwrap_or_else(|| panic!("no run {text:?}"))
        .node
}

#[test]
fn unchanged_nodes_are_kept_and_growing_text_is_updated_in_place() {
    let document = engine()
        .load_streaming(None, PagePolicy::default())
        .unwrap();
    document
        .update("<h1>Title</h1><p>First paragraph.</p><p>Gro")
        .unwrap();
    let before = document.layout(viewport());
    document
        .update("<h1>Title</h1><p>First paragraph.</p><p>Growing text")
        .unwrap();
    let after = document.layout(viewport());
    assert_eq!(node_of(&before, "Title"), node_of(&after, "Title"));
    assert_eq!(node_of(&before, "First"), node_of(&after, "First"));
    assert_eq!(node_of(&before, "Gro"), node_of(&after, "Growing text"));
}

#[test]
fn restructuring_parses_reconcile_to_the_final_tree() {
    for (prefix, full) in [
        // An implied tbody appears with the first row.
        (
            "<table><caption>c</caption>",
            "<table><caption>c</caption><tr><td>a</td></tr></table>",
        ),
        // Misnested formatting: the adoption agency rebuilds the earlier run.
        (
            "<p><b>bold <i>both",
            "<p><b>bold <i>both</b> italic</i> plain</p>",
        ),
        // Foster parenting moves stray text before the table.
        (
            "<table><tr><td>x</td></tr>stray",
            "<table><tr><td>x</td></tr>stray<tr><td>y</td></tr></table>",
        ),
        // A late style restyles everything before it.
        (
            "<p class=a>styled</p>",
            "<p class=a>styled</p><style>.a{font-weight:bold;padding-left:2ch}</style>",
        ),
        // Attributes complete after the element was first seen.
        ("<p class=\"wa", "<p class=\"wide\" title=\"t\">text</p>"),
    ] {
        let document = engine()
            .load_streaming(None, PagePolicy::default())
            .unwrap();
        document.update(prefix).unwrap();
        let _ = document.layout(viewport());
        document.update(full).unwrap();
        assert_eq!(
            comparable(&document.layout(viewport())),
            comparable(&fresh(full)),
            "{full}"
        );
    }
}

#[test]
fn streaming_documents_never_run_scripts_and_report_links() {
    let policy = PagePolicy {
        script: ScriptPolicy::On,
        ..PagePolicy::default()
    };
    let document = engine().load_streaming(None, policy).unwrap();
    document
        .update(
            "<p><a href=\"https://example.com/\">link text</a></p>\
             <script>document.body.textContent = 'scripted';</script>",
        )
        .unwrap();
    let snapshot = document.layout(viewport());
    assert!(
        snapshot
            .runs
            .iter()
            .all(|run| !run.text.contains("scripted"))
    );
    let link = snapshot.links.first().expect("a link");
    let target = document
        .hit_test(CellPoint::new(link.rects[0].col, link.rects[0].row))
        .unwrap();
    let index = usize::try_from(target.link.expect("the link is hit")).unwrap();
    assert_eq!(snapshot.links[index].href, "https://example.com/");
}

#[test]
fn an_empty_streaming_document_lays_out_empty() {
    let document = engine()
        .load_streaming(None, PagePolicy::default())
        .unwrap();
    let snapshot = document.layout(viewport());
    assert!(snapshot.streaming);
    assert!(snapshot.runs.is_empty());
}

/// Per-update cost of a 100 KB page written in 200-byte steps: tail appends through the
/// streaming document against a full reload per step. Run with
/// `cargo test --release -p bmux_html --features blitz --test blitz_streaming -- --ignored --nocapture`.
#[test]
#[ignore = "benchmark"]
fn bench_tail_appends_against_full_reloads() {
    // One stylesheet first, then article bodies, as authors write long pages.
    let article = include_str!("fixtures/streaming/long-article.html");
    let (style, body) = article.split_at(article.find("</style>").unwrap() + "</style>".len());
    let mut source = style.to_owned();
    while source.len() < 100 * 1024 {
        source.push_str(body);
    }
    let steps = (1..=source.len() / 200)
        .map(|step| {
            let mut cut = step * 200;
            while !source.is_char_boundary(cut) {
                cut -= 1;
            }
            cut
        })
        .collect::<Vec<_>>();
    let tail = &steps[steps.len() - 50..];

    let document = engine()
        .load_streaming(None, PagePolicy::default())
        .unwrap();
    for &cut in &steps[..steps.len() - 50] {
        document.update(&source[..cut]).unwrap();
        let _ = document.layout(viewport());
    }
    let mut updating = std::time::Duration::ZERO;
    let mut laying_out = std::time::Duration::ZERO;
    for &cut in tail {
        let started = std::time::Instant::now();
        document.update(&source[..cut]).unwrap();
        updating += started.elapsed();
        let started = std::time::Instant::now();
        let _ = document.layout(viewport());
        laying_out += started.elapsed();
    }
    let count = u32::try_from(tail.len()).unwrap();
    let streaming = (updating + laying_out) / count;
    println!(
        "update {:?}, layout {:?}",
        updating / count,
        laying_out / count
    );

    let started = std::time::Instant::now();
    for &cut in &tail[..10] {
        let _ = fresh(&source[..cut]);
    }
    let reload = started.elapsed() / 10;
    println!(
        "100 KB page, 200-byte tail appends: streaming update+layout {streaming:?}, full reload+layout {reload:?}"
    );
}

#[test]
fn a_tail_append_changes_only_the_trailing_bands() {
    let paragraphs = (0..60)
        .map(|index| format!("<p>Paragraph {index} of a long page.</p>"))
        .collect::<String>();
    let document = engine()
        .load_streaming(None, PagePolicy::default())
        .unwrap();
    document.update(&paragraphs).unwrap();
    let before = document.layout(viewport());
    assert!(before.bands.len() > 2, "{} rows", before.rows);
    document
        .update(&format!("{paragraphs}<p>One more"))
        .unwrap();
    let after = document.layout(viewport());
    let changed = after.changed_bands(&before);
    assert!(!changed.is_empty());
    assert!(
        changed
            .iter()
            .all(|rows| rows.end > before.rows.saturating_sub(2)),
        "only the end changes: {changed:?} of {} rows",
        before.rows
    );
    assert!(after.changed_bands(&after).is_empty());
}

        }
    };
}

#[cfg(feature = "blitz")]
streaming!(blitz, HtmlEngine::blitz());

#[cfg(feature = "native")]
streaming!(native, HtmlEngine::native());
