//! Documents nested far deeper than `boxtree::MAX_DEPTH`: they lay out in a bounded stack,
//! and what is too deep for boxes of its own still shows.

use std::sync::Arc;
use std::time::{Duration, Instant};

use bmux_layout::geom::{AvailableSpace, Point, Size};
use bmux_layout::input::NodeKey;
use bmux_layout::simple::{SimpleTree, style_from_css};
use bmux_layout::text::MonospaceMeasurer;
use bmux_layout::tree::FragmentTree;
use bmux_layout::{LayoutPool, LayoutTree, Parallel};

/// Levels of the documents.
const DEPTH: usize = 3_000;

/// The stack a layout may use. Pages lay out on threads with 32 MiB, of which their scripts
/// (which can ask for a layout) take up to 8 MiB.
const STACK_LIMIT: usize = 20 << 20;

/// Styles each level takes in turn: every formatting context, inside itself and others.
const KINDS: &[(&str, &[&str])] = &[
    ("block", &["display:block"]),
    ("padded", &["display:block;padding:1px;overflow:hidden"]),
    ("inline", &["display:inline"]),
    ("inline-block", &["display:inline-block"]),
    ("flex", &["display:flex"]),
    ("column", &["display:flex;flex-direction:column"]),
    ("inline-flex", &["display:inline-flex;flex-wrap:wrap"]),
    ("grid", &["display:grid"]),
    ("cell", &["display:table-cell"]),
    ("table", &["display:table"]),
    ("row", &["display:table-row"]),
    (
        "tables",
        &["display:table", "display:table-row", "display:table-cell"],
    ),
    ("list", &["display:list-item"]),
    ("float", &["float:left"]),
    ("absolute", &["position:absolute"]),
    ("columns", &["column-count:2;display:block"]),
    (
        "vertical",
        &[
            "display:block;writing-mode:vertical-rl",
            "display:block;writing-mode:horizontal-tb",
        ],
    ),
    ("split", &["display:inline", "display:block"]),
    (
        "mixed",
        &[
            "display:flex",
            "display:table-cell",
            "display:inline-block",
            "display:grid",
        ],
    ),
];

struct Document {
    tree: SimpleTree,
    outer: NodeKey,
    text: NodeKey,
}

fn nested(styles: &[&str], depth: usize) -> Document {
    let mut tree = SimpleTree::new();
    let root_style = style_from_css(None, "display:block");
    let outer = tree.element(None, root_style.clone());
    let mut at = outer;
    for level in 1..depth {
        let style = style_from_css(Some(&root_style), styles[level % styles.len()]);
        at = tree.element(Some(at), style);
    }
    let text = tree.text(at, "deep");
    Document { tree, outer, text }
}

fn viewport() -> Size<AvailableSpace> {
    Size::new(
        AvailableSpace::Definite(800.0),
        AvailableSpace::Definite(600.0),
    )
}

/// How much of its stack `run` touches (0 where the system does not say).
fn stack_used(run: impl FnOnce() + Send + 'static) -> usize {
    std::thread::Builder::new()
        .stack_size(512 << 20)
        .spawn(|| {
            run();
            let local = 0_u8;
            let here = std::ptr::from_ref(std::hint::black_box(&local)).addr();
            let maps = std::fs::read_to_string("/proc/self/smaps").unwrap_or_default();
            let mut inside = false;
            for line in maps.lines() {
                let range = line.split(' ').next().and_then(|r| r.split_once('-'));
                let range = range.and_then(|(from, to)| {
                    let hex = |s| usize::from_str_radix(s, 16).ok();
                    hex(from).zip(hex(to))
                });
                if let Some((from, to)) = range {
                    inside = (from..to).contains(&here);
                } else if inside && let Some(size) = line.strip_prefix("Rss:") {
                    let kib = size.trim().trim_end_matches(" kB").parse::<usize>();
                    return kib.unwrap_or(0) << 10;
                }
            }
            0
        })
        .unwrap()
        .join()
        .unwrap()
}

/// Every use of a layout: a build, a relayout, positions, paint order, hits, pages, a drop.
fn exercise(document: &mut Document) {
    let Document { tree, outer, text } = document;
    let mut layout = LayoutTree::new(tree);
    let fragments = layout.layout(viewport(), &MonospaceMeasurer::default());
    let shown = fragments.fragments_of(*text).len();
    assert!(shown > 0, "the text shows");
    let _ = fragments.bounding_client_rect(*text);
    let _ = fragments.document_size();
    assert!(!fragments.paint_order().is_empty());
    let _ = fragments.hit_test(Point { x: 1.0, y: 1.0 });
    tree.set_text(*text, "other");
    layout.update_text(*text, "other");
    let extra = tree.text(*outer, "more");
    assert!(layout.rebuild_subtrees(tree, &[extra]) || !layout.needs_rebuild());
    layout.rebuild(tree);
    let again: FragmentTree = layout.layout(viewport(), &MonospaceMeasurer::default());
    assert!(!again.fragments_of(*text).is_empty());
    let pages = layout.paginate(Size::new(400.0, 300.0), &MonospaceMeasurer::default());
    assert!(!pages.is_empty());
}

#[test]
fn every_kind_of_nesting_lays_out_in_a_bounded_stack() {
    let only = std::env::var("BMUX_LAYOUT_DEEP_KIND").ok();
    for &(name, styles) in KINDS {
        if only.as_ref().is_some_and(|only| only != name) {
            continue;
        }
        let started = Instant::now();
        let used = stack_used(move || exercise(&mut nested(styles, DEPTH)));
        let took = started.elapsed();
        println!("{name}: {} KiB of stack, {took:?}", used >> 10);
        assert!(used < STACK_LIMIT, "{name}: {used} bytes of stack");
        assert!(took < Duration::from_secs(60), "{name}: {took:?}");
    }
}

/// Runs jobs on scoped threads with the default stack, as hosts do.
struct Pool;

impl LayoutPool for Pool {
    fn threads(&self) -> usize {
        4
    }

    fn run<'a>(&self, jobs: Vec<Box<dyn FnOnce() + Send + 'a>>) {
        std::thread::scope(|scope| {
            for job in jobs {
                scope.spawn(job);
            }
        });
    }
}

/// The lines of deeply nested inline boxes fit a pool thread's stack (a quarter of what
/// hosts' pool threads have).
#[test]
fn deep_inline_content_breaks_on_pool_threads() {
    let mut tree = SimpleTree::new();
    let root_style = style_from_css(None, "display:block");
    let inline = style_from_css(Some(&root_style), "display:inline;padding:1px");
    let root = tree.element(None, root_style.clone());
    let mut last = root;
    for _ in 0..40 {
        let mut at = tree.element(Some(root), root_style.clone());
        for _ in 0..DEPTH / 4 {
            at = tree.element(Some(at), inline.clone());
        }
        last = tree.text(at, "deep");
    }
    let used = stack_used(move || {
        let mut layout = LayoutTree::new(&tree);
        layout.set_parallel(Some(Parallel {
            pool: Arc::new(Pool),
            min_jobs: 4,
            min_text: 0,
        }));
        let fragments = layout.layout(viewport(), &MonospaceMeasurer::default());
        assert!(!fragments.fragments_of(last).is_empty());
    });
    assert!(used < STACK_LIMIT, "{used} bytes of stack");
}
