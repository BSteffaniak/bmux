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
        .iter()
        .filter_map(|f| match &f.fragment.kind {
            FragmentKind::Text(t) => Some((t.as_str().to_string(), f.rect.x, f.rect.y)),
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
