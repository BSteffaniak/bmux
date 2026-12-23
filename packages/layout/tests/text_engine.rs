//! Inline layout through the bmux_text measurer: UAX #14 breaks and UAX #9 reordering.

#![cfg(feature = "text")]

use bmux_layout::fragment::FragmentKind;
use bmux_layout::geom::{AvailableSpace, Size};
use bmux_layout::text_engine::TextEngineMeasurer;
use bmux_layout::tree::FragmentTree;
use bmux_layout::{LayoutTree, markup};
use bmux_text::font::MonospaceFont;

fn layout(markup_text: &str, width: f32) -> FragmentTree {
    let (source, _) = markup::parse(markup_text);
    let mut layout = LayoutTree::new(&source);
    let font = MonospaceFont {
        advance: 1.0,
        ascent: 0.8,
        descent: 0.2,
        fixed: false,
    };
    let measurer = TextEngineMeasurer::new(&font);
    layout.layout(
        Size::new(
            AvailableSpace::Definite(width),
            AvailableSpace::Definite(600.0),
        ),
        &measurer,
    )
}

/// `(text, x, y)` of every text fragment.
fn texts(tree: &FragmentTree) -> Vec<(String, f32, f32)> {
    tree.fragments()
        .filter_map(|(index, f)| match &f.fragment.kind {
            FragmentKind::Text(t) => {
                let rect = tree.rect(index);
                Some((t.as_str().to_string(), rect.x, rect.y))
            }
            _ => None,
        })
        .collect()
}

#[test]
fn uax14_breaks_after_hyphens_and_before_ideographs() {
    let tree = layout(
        r#"<div style="width:60px;font-size:10px;line-height:10px">well-known 漢字漢字</div>"#,
        300.0,
    );
    let lines: Vec<f32> = texts(&tree).iter().map(|t| t.2).collect();
    // "well-" / "known " / ideographs wrap one or two per line: more than one line.
    assert!(lines.iter().any(|&y| y > 0.0), "{:?}", texts(&tree));
    let first = &texts(&tree)[0];
    assert_eq!(first.0, "well-");
}

#[test]
fn rtl_runs_are_reordered_within_a_line() {
    // Two Hebrew words inside left-to-right text: the run is displayed right to left, so the
    // second word comes first visually, between the Latin words.
    let tree = layout(
        r#"<div style="font-size:10px;line-height:10px">ab אבג דהו cd</div>"#,
        300.0,
    );
    let fragments = texts(&tree);
    let first = fragments
        .iter()
        .find(|t| t.0.starts_with('א'))
        .expect("first hebrew word");
    let second = fragments
        .iter()
        .find(|t| t.0.starts_with('ד'))
        .expect("second hebrew word");
    let latin_start = fragments.iter().find(|t| t.0.starts_with("ab")).unwrap();
    let latin_end = fragments.iter().find(|t| t.0.contains("cd")).unwrap();
    assert!(
        latin_start.1 < second.1 && second.1 < first.1 && first.1 < latin_end.1,
        "{fragments:?}"
    );
}

#[test]
fn rtl_paragraph_puts_first_word_on_the_right() {
    let tree = layout(
        r#"<div style="direction:rtl;width:200px;font-size:10px;line-height:10px">אבג דהו</div>"#,
        300.0,
    );
    let fragments = texts(&tree);
    let first = fragments.iter().find(|t| t.0.starts_with('א')).unwrap();
    let second = fragments.iter().find(|t| t.0.starts_with('ד')).unwrap();
    assert!(first.1 > second.1, "{fragments:?}");
    // Right aligned (start is the right edge).
    assert!(first.1 + 30.0 > 199.0, "{fragments:?}");
}

/// `(x, width)` of every inline box fragment.
fn inline_boxes(tree: &FragmentTree) -> Vec<(f32, f32)> {
    tree.fragments()
        .filter(|(_, f)| matches!(f.fragment.kind, FragmentKind::InlineBox { .. }))
        .map(|(index, _)| {
            let rect = tree.rect(index);
            (rect.x, rect.width)
        })
        .collect()
}

#[test]
fn rtl_run_reorders_across_inline_box_boundaries() {
    // The Hebrew run spans the end of the span: its words reorder across the boundary, so
    // the word outside the span ("דהו") comes before the one inside it ("אבג").
    let tree = layout(
        r#"<div style="font-size:10px;line-height:10px">ab <span>אבג</span> דהו cd</div>"#,
        300.0,
    );
    let fragments = texts(&tree);
    let inside = fragments.iter().find(|t| t.0.starts_with('א')).unwrap();
    let outside = fragments.iter().find(|t| t.0.starts_with('ד')).unwrap();
    assert!(outside.1 < inside.1, "{fragments:?}");
    // The span's box follows its (moved) text.
    let boxes = inline_boxes(&tree);
    assert!(
        boxes
            .iter()
            .any(|&(x, w)| (x - inside.1).abs() < 0.5 && w >= 29.0),
        "{boxes:?} {fragments:?}"
    );
}

#[test]
fn inline_box_splits_around_reordered_runs() {
    // The span holds Latin then Hebrew text whose rtl run continues after the span: the
    // Hebrew word outside the span lands between the span's two parts, so the span is
    // split into two fragments.
    let tree = layout(
        r#"<div style="font-size:10px;line-height:10px">ab <span>cd אבג</span> דהו</div>"#,
        300.0,
    );
    let fragments = texts(&tree);
    let inside = fragments.iter().find(|t| t.0.starts_with('א')).unwrap();
    let outside = fragments.iter().find(|t| t.0.starts_with('ד')).unwrap();
    assert!(outside.1 < inside.1, "{fragments:?}");
    assert_eq!(
        inline_boxes(&tree).len(),
        2,
        "{:?} {fragments:?}",
        inline_boxes(&tree)
    );
}

#[test]
fn cached_shaping_matches_uncached_and_is_reused() {
    use bmux_css::properties::ComputedValues;
    use bmux_layout::text::{TextMeasurer, TextSegment};
    use bmux_layout::text_engine::ShapeCache;

    let font = MonospaceFont {
        advance: 1.0,
        ascent: 0.8,
        descent: 0.2,
        fixed: false,
    };
    let style = ComputedValues::initial(10.0);
    let cache = ShapeCache::new();
    let plain = TextEngineMeasurer::new(&font);
    let cached = TextEngineMeasurer::with_cache(&font, &cache);
    for text in [
        "the quick  brown fox",
        "  leading and trailing  ",
        "the quick brown fox again",
        "a-very-long-word-without-any-spaces-that-exceeds-the-cached-word-length-limit x",
        "e\u{301}t\u{e9} 漢字 ab",
    ] {
        let (mut a, mut b) = (Vec::<TextSegment>::new(), Vec::<TextSegment>::new());
        plain.segments(text, &style, &mut a);
        cached.segments(text, &style, &mut b);
        assert_eq!(a, b, "{text:?}");
        let (mut a, mut b) = (Vec::new(), Vec::new());
        plain.clusters(text, &style, &mut a);
        cached.clusters(text, &style, &mut b);
        assert_eq!(a, b, "{text:?}");
    }
    // "the " / "quick " / "brown " ... are shaped once.
    let words = cache.len();
    cached.segments("the quick brown fox", &style, &mut Vec::new());
    assert_eq!(cache.len(), words);
    cache.clear();
    assert!(cache.is_empty());
}

#[test]
fn forks_read_the_shared_words_and_their_origin_keeps_what_they_shape() {
    use bmux_css::properties::ComputedValues;
    use bmux_layout::text::TextMeasurer;
    use bmux_layout::text_engine::ShapeCache;

    let font = MonospaceFont {
        advance: 1.0,
        ascent: 0.8,
        descent: 0.2,
        fixed: false,
    };
    let style = ComputedValues::initial(10.0);
    let cache = ShapeCache::new();
    let origin = TextEngineMeasurer::shared(&font, &cache);
    origin.clusters("warm words here", &style, &mut Vec::new());
    let warmed = cache.len();
    assert_eq!(warmed, 3);
    let forks: Vec<_> = (0..2).map(|_| origin.fork().expect("forks")).collect();
    let mut answers = Vec::new();
    for (index, fork) in forks.iter().enumerate() {
        let text = format!("warm words here and new{index} ones");
        let (mut a, mut b) = (Vec::new(), Vec::new());
        fork.clusters(&text, &style, &mut a);
        TextEngineMeasurer::new(&font).clusters(&text, &style, &mut b);
        assert_eq!(a, b, "a fork measures as its origin does");
        answers.push(text);
    }
    // The origin's cache is untouched while forks work.
    assert_eq!(cache.len(), warmed);
    for fork in forks {
        if let Some(learned) = fork.learned() {
            origin.adopt(learned);
        }
    }
    // "here " (with its space: another word than the warmed "here"), "and ", "new0 ",
    // "new1 " and "ones" come back; the warmed words were not shaped again.
    assert_eq!(cache.len(), warmed + 5);
    let before = cache.len();
    for text in &answers {
        origin.clusters(text, &style, &mut Vec::new());
    }
    assert_eq!(cache.len(), before, "nothing left to shape");
}

/// `(text, width, height)` of every text fragment.
fn text_sizes(tree: &FragmentTree) -> Vec<(String, f32, f32)> {
    tree.fragments()
        .filter_map(|(index, f)| match &f.fragment.kind {
            FragmentKind::Text(t) => {
                let rect = tree.rect(index);
                Some((t.as_str().to_string(), rect.width, rect.height))
            }
            _ => None,
        })
        .collect()
}

/// A measurer of half-em Latin and one-em wide characters (terminal-like), laying out.
fn layout_with(markup_text: &str, upright: bool) -> FragmentTree {
    let (source, _) = markup::parse(markup_text);
    let mut layout = LayoutTree::new(&source);
    let font = MonospaceFont {
        advance: 0.5,
        ascent: 0.8,
        descent: 0.2,
        fixed: false,
    };
    let cache = bmux_layout::text_engine::ShapeCache::new();
    let mut measurer = TextEngineMeasurer::with_cache(&font, &cache);
    if upright {
        measurer = measurer.all_upright();
    }
    let viewport = Size::new(
        AvailableSpace::Definite(400.0),
        AvailableSpace::Definite(600.0),
    );
    // Twice: the second layout reads the shaped words back from the cache.
    layout.layout(viewport, &measurer);
    LayoutTree::new(&source).layout(viewport, &measurer)
}

/// In a vertical line, characters set upright (CJK in `mixed` lines, everything in
/// `upright` ones) advance down the line by the em box's height, the others by their
/// horizontal advance (turned with the line); `sideways` lines turn everything.
#[test]
fn vertical_lines_advance_upright_clusters_by_their_vertical_advance() {
    let page = |orientation: &str| {
        format!(
            r#"<div style="writing-mode:vertical-rl;text-orientation:{orientation};font-size:10px;line-height:10px;height:300px">ab日本</div>"#
        )
    };
    // a, b: 5px each; 日, 本: an em each (10px).
    assert_eq!(text_sizes(&layout_with(&page("mixed"), false))[0].2, 30.0);
    assert_eq!(text_sizes(&layout_with(&page("upright"), false))[0].2, 40.0);
    assert_eq!(
        text_sizes(&layout_with(&page("sideways"), false))[0].2,
        30.0
    );
    // A medium that cannot turn glyphs sets every one upright, a row each.
    assert_eq!(text_sizes(&layout_with(&page("sideways"), true))[0].2, 40.0);
    // Horizontal text is unchanged.
    let horizontal = r#"<div style="font-size:10px;line-height:10px">ab日本</div>"#;
    assert_eq!(text_sizes(&layout_with(horizontal, true))[0].1, 30.0);
}
