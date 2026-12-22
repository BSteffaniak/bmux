//! Randomized guards for the line cache (`engine::inline`): a block container's lines are
//! reused at the same width wherever the container now starts, so relaying out after
//! random changes (text, the height of content above, widths, floats) must give exactly
//! what a fresh layout gives. Seeds are fixed, so failures reproduce.

use std::fmt::Write as _;

use bmux_layout::geom::{AvailableSpace, Size};
use bmux_layout::input::NodeKey;
use bmux_layout::simple::{SimpleTree, style_from_css};
use bmux_layout::text::MonospaceMeasurer;
use bmux_layout::tree::FragmentTree;
use bmux_layout::{LayoutTree, markup};

/// A small deterministic generator (xorshift64*).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % (n as u64)).unwrap_or(0)
    }

    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
}

fn words(rng: &mut Rng, most: usize) -> String {
    let count = rng.below(most) + 1;
    const WORDS: [&str; 8] = ["a", "bb", "ccc", "dddd", "eeeee", "ffffffffffff", "g", "hh"];
    (0..count)
        .map(|_| WORDS[rng.below(WORDS.len())])
        .collect::<Vec<_>>()
        .join(" ")
}

/// One paragraph's markup: text with inline boxes, atomics and breaks.
fn paragraph(rng: &mut Rng) -> String {
    let mut out = String::new();
    let style = match rng.below(6) {
        0 => "margin:4px 0",
        1 => "text-indent:13px",
        2 => "text-align:center;line-height:14px",
        3 => "padding-top:3px;margin-top:-2px",
        4 => "text-align:right",
        _ => "",
    };
    let _ = write!(out, r#"<p style="{style}">"#);
    for _ in 0..rng.below(4) + 1 {
        match rng.below(5) {
            0 => {
                let _ = write!(
                    out,
                    r#"<span style="padding:0 2px;border-left:1px solid">{}</span> "#,
                    words(rng, 5)
                );
            }
            1 => {
                let _ = write!(
                    out,
                    r#"<span style="display:inline-block;width:{}px;height:{}px"></span> "#,
                    rng.below(40) + 1,
                    rng.below(25) + 1
                );
            }
            2 => out.push_str("<br>"),
            _ => {
                let _ = write!(out, "{} ", words(rng, 12));
            }
        }
    }
    out.push_str("</p>");
    out
}

fn float(rng: &mut Rng) -> String {
    let side = if rng.chance(50) { "left" } else { "right" };
    let clear = match rng.below(4) {
        0 => ";clear:both",
        1 => ";clear:left",
        _ => "",
    };
    format!(
        r#"<div class="float" style="float:{side};width:{}px;height:{}px{clear}"></div>"#,
        rng.below(60) + 5,
        rng.below(50) + 5
    )
}

/// A document: a spacer, then blocks of paragraphs (some nested, some floats).
fn document(rng: &mut Rng, blocks: usize, floats: usize) -> String {
    let mut out = String::from(
        r#"<div style="font-size:10px;line-height:10px"><div class="spacer" style="height:5px"></div>"#,
    );
    for _ in 0..blocks {
        if rng.chance(floats) {
            out.push_str(&float(rng));
        }
        if rng.chance(25) {
            out.push_str(r#"<div style="margin:3px 0;padding-left:4px">"#);
            for _ in 0..rng.below(3) + 1 {
                out.push_str(&paragraph(rng));
            }
            out.push_str("</div>");
        } else {
            out.push_str(&paragraph(rng));
        }
    }
    out.push_str("</div>");
    out
}

/// Every element's border box and every text fragment's text and rectangle.
fn geometry(tree: &FragmentTree, nodes: &[NodeKey]) -> Vec<String> {
    let mut out: Vec<String> = nodes
        .iter()
        .map(|&node| format!("{node:?} {:?}", tree.bounding_client_rect(node)))
        .collect();
    let mut texts: Vec<String> = tree
        .fragments()
        .filter_map(|(index, flat)| match &flat.fragment.kind {
            bmux_layout::fragment::FragmentKind::Text(text) => {
                Some(format!("{:?} {:?}", text.as_str(), tree.rect(index)))
            }
            _ => None,
        })
        .collect();
    texts.sort();
    out.extend(texts);
    out
}

fn viewport(width: f32) -> Size<AvailableSpace> {
    Size::new(
        AvailableSpace::Definite(width),
        AvailableSpace::Definite(400.0),
    )
}

/// The text nodes of the tree, and the elements whose class is `class` (from the markup's
/// order: `nodes` lists elements in document order).
fn text_nodes(source: &SimpleTree, nodes: &[NodeKey]) -> Vec<NodeKey> {
    nodes
        .iter()
        .flat_map(|&node| source.child_keys(node).to_vec())
        .filter(|&child| source.style(child).is_none())
        .collect()
}

/// Lay a random document out, then apply random changes, comparing each incremental
/// layout with a fresh one.
fn fuzz(seed: u64, (blocks, floats): (usize, usize), steps: usize) {
    let mut rng = Rng(seed);
    let markup_text = document(&mut rng, blocks, floats);
    let classed = |class: &str| -> Vec<usize> {
        // Element indices (document order) of the elements with `class`.
        let mut out = Vec::new();
        let mut index = 0;
        let mut rest = markup_text.as_str();
        while let Some(at) = rest.find('<') {
            rest = &rest[at + 1..];
            if rest.starts_with('/') {
                continue;
            }
            let end = rest.find('>').unwrap_or(rest.len());
            if rest[..end].contains(&format!(r#"class="{class}""#)) {
                out.push(index);
            }
            index += 1;
        }
        out
    };
    let (mut source, nodes) = markup::parse(&markup_text);
    let spacers = classed("spacer");
    let floats_at = classed("float");
    let measurer = MonospaceMeasurer::ahem();
    let mut layout = LayoutTree::new(&source);
    let widths = [180.0, 123.0, 260.0];
    let mut width = widths[0];
    layout.layout(viewport(width), &measurer);
    let texts = text_nodes(&source, &nodes);
    let mut reused = 0;
    for step in 0..steps {
        let change = rng.below(4);
        match change {
            // Content above moves everything below it.
            0 => {
                let spacer = nodes[spacers[0]];
                let parent = source.style(nodes[0]).cloned();
                let style = style_from_css(
                    parent.as_ref(),
                    &format!("display:block;height:{}px", rng.below(40)),
                );
                source.set_style(spacer, style.clone());
                layout.update_style(spacer, &style);
            }
            1 if !texts.is_empty() => {
                let text = texts[rng.below(texts.len())];
                let replacement = words(&mut rng, 10);
                source.set_text(text, &replacement);
                layout.update_text(text, &replacement);
            }
            2 if !floats_at.is_empty() => {
                let float = nodes[floats_at[rng.below(floats_at.len())]];
                let parent = source.style(nodes[0]).cloned();
                let side = if rng.chance(50) { "left" } else { "right" };
                let style = style_from_css(
                    parent.as_ref(),
                    &format!(
                        "display:block;float:{side};width:{}px;height:{}px",
                        rng.below(60) + 5,
                        rng.below(50) + 5
                    ),
                );
                source.set_style(float, style.clone());
                layout.update_style(float, &style);
            }
            _ => width = widths[rng.below(widths.len())],
        }
        if layout.needs_rebuild() {
            layout.rebuild(&source);
        }
        layout.reset_stats();
        let incremental = layout.layout(viewport(width), &measurer);
        reused += layout.stats().cache_hits;
        let fresh = LayoutTree::new(&source).layout(viewport(width), &measurer);
        let (got, want) = (geometry(&incremental, &nodes), geometry(&fresh, &nodes));
        let differ: Vec<(&String, &String)> = got
            .iter()
            .zip(&want)
            .filter(|(a, b)| a != b)
            .take(6)
            .collect();
        assert!(
            got == want,
            "seed {seed}, step {step} (change {change}) at width {width}: {differ:#?}\n{markup_text}"
        );
    }
    assert!(reused > 0, "seed {seed}: the cache was used");
}

#[test]
fn cached_lines_match_a_fresh_layout_after_random_changes() {
    for seed in 1..=24 {
        fuzz(0x9e37_79b9_7f4a_7c15 ^ seed, (30, 0), 30);
    }
}

#[test]
fn cached_lines_match_a_fresh_layout_among_many_floats() {
    for seed in 1..=24 {
        fuzz(0xd1b5_4a32_d192_ed03 ^ seed, (30, 60), 30);
    }
}

#[test]
fn cached_lines_match_a_fresh_layout_in_grouped_wide_containers() {
    // Past `FlowGroups::min_children` children the container flows them in replayed runs.
    for seed in 1..=4 {
        fuzz(0x94d0_49bb_1331_11eb ^ seed, (320, 10), 16);
    }
}

/// A short context, often one line: start, end, centred or justified, left to right or
/// right to left, with a percentage indent or inline padding sometimes.
fn short_context(rng: &mut Rng) -> String {
    let align = ["left", "start", "right", "center", "justify", "end"][rng.below(6)];
    let mut style = format!("text-align:{align}");
    if rng.chance(15) {
        style.push_str(";direction:rtl");
    }
    if rng.chance(15) {
        style.push_str(&format!(";text-indent:{}%", rng.below(20)));
    } else if rng.chance(15) {
        style.push_str(&format!(";text-indent:{}px", rng.below(20)));
    }
    if rng.chance(10) {
        style.push_str(";white-space:nowrap");
    }
    let mut out = format!(r#"<p style="{style}">"#);
    out.push_str(&words(rng, 6));
    if rng.chance(30) {
        let padding = if rng.chance(50) {
            format!("{}%", rng.below(10))
        } else {
            format!("{}px", rng.below(10))
        };
        let _ = write!(
            out,
            r#" <span style="padding:0 {padding}">{}</span>"#,
            words(rng, 3)
        );
    }
    out.push_str("</p>");
    out
}

/// Every line box's rectangle, in order.
fn lines(tree: &FragmentTree) -> Vec<String> {
    tree.fragments()
        .filter(|(_, flat)| {
            matches!(
                flat.fragment.kind,
                bmux_layout::fragment::FragmentKind::Line { .. }
            )
        })
        .map(|(index, _)| format!("{:?}", tree.rect(index)))
        .collect()
}

/// One-line contexts laid out at one width are reused at others they fit: every width,
/// wider or narrower, must give what a fresh layout gives, line boxes included.
#[test]
fn lines_reused_at_other_widths_match_a_fresh_layout() {
    let measurer = MonospaceMeasurer::ahem();
    let mut reused = 0;
    for seed in 1..=24 {
        let mut rng = Rng(0x2545_f491_4f6c_dd1d ^ seed);
        let mut markup_text = String::from(r#"<div style="font-size:10px;line-height:10px">"#);
        for _ in 0..40 {
            markup_text.push_str(&short_context(&mut rng));
        }
        markup_text.push_str("</div>");
        let (source, nodes) = markup::parse(&markup_text);
        let mut layout = LayoutTree::new(&source);
        for step in 0..12 {
            #[allow(clippy::cast_precision_loss)]
            // Small widths.
            let width = (20 + rng.below(300)) as f32;
            layout.reset_stats();
            let incremental = layout.layout(viewport(width), &measurer);
            if step > 0 {
                reused += layout.stats().cache_hits;
            }
            let fresh = LayoutTree::new(&source).layout(viewport(width), &measurer);
            let got = (geometry(&incremental, &nodes), lines(&incremental));
            let want = (geometry(&fresh, &nodes), lines(&fresh));
            assert!(
                got == want,
                "seed {seed}, step {step} at width {width}:\n{markup_text}"
            );
        }
    }
    assert!(reused > 0, "lines were reused at other widths");
}
