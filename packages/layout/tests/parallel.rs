//! Parallel layout ([`bmux_layout::Parallel`]) lays out exactly what one thread does.

use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use bmux_layout::fragment::FragmentKind;
use bmux_layout::geom::{AvailableSpace, Size};
use bmux_layout::markup;
use bmux_layout::text::MonospaceMeasurer;
use bmux_layout::tree::FragmentTree;
use bmux_layout::{LayoutPool, LayoutTree, Parallel};

/// Runs jobs on scoped threads, counting them.
struct Pool {
    threads: usize,
    jobs: AtomicUsize,
}

impl LayoutPool for Pool {
    fn threads(&self) -> usize {
        self.threads
    }

    fn run<'a>(&self, jobs: Vec<Box<dyn FnOnce() + Send + 'a>>) {
        self.jobs.fetch_add(jobs.len(), Ordering::Relaxed);
        std::thread::scope(|scope| {
            for job in jobs {
                scope.spawn(job);
            }
        });
    }
}

fn viewport(width: f32) -> Size<AvailableSpace> {
    Size::new(
        AvailableSpace::Definite(width),
        AvailableSpace::Definite(300.0),
    )
}

/// A wide container (flowed in groups) of paragraphs of every kind the flow reaches: plain, nested in blocks with margins,
/// padding and percentage widths, beside floats, with inline boxes, atomic inlines,
/// percentage text indents, right-to-left text, list items and scroll containers, and
/// some the parallel pass cannot reach (flex items, a fixed-width float's content).
fn page() -> String {
    let mut body = String::new();
    for index in 0..300 {
        let words = "word ".repeat(3 + index % 17);
        let block = match index % 10 {
            0 => format!("<p>{index} {words}</p>"),
            1 => format!(
                r#"<div style="margin:0 7px;padding:3px 5%"><p style="text-indent:10%">{index} {words}</p></div>"#
            ),
            2 => format!(
                r#"<div style="width:60%;border-left:4px solid"><p>{index} <b style="padding:0 2%">bold</b> {words}</p></div>"#
            ),
            3 => format!(
                r#"<div style="display:flow-root"><div style="float:left;width:80px">{index} float {words}</div><p>{index} beside {words}</p></div>"#
            ),
            4 => format!(
                r#"<p>{index} <span style="display:inline-block;width:30px">atomic</span> {words}</p>"#
            ),
            5 => format!(r#"<p dir="rtl" style="direction:rtl">{index} {words} שלום עולם</p>"#),
            6 => format!(r#"<ul><li>{index} {words}</li><li>{words}</li></ul>"#),
            7 => format!(
                r#"<div style="overflow:scroll;height:40px;max-width:250px"><p>{index} {words}</p></div>"#
            ),
            8 => format!(
                r#"<div style="display:flex"><p style="flex:1">{index} {words}</p><p>{words}</p></div>"#
            ),
            _ => format!(
                r#"<div style="margin:5px auto;width:70%"><div><p>{index} {words}</p></div></div>"#
            ),
        };
        body.push_str(&block);
    }
    format!("<div style=\"padding:0 2%\">{body}</div>")
}

/// Every fragment but groups, in paint order: kind, node and rectangle.
fn dump(tree: &FragmentTree) -> Vec<String> {
    tree.paint_order()
        .into_iter()
        .filter_map(|index| {
            let flat = tree.get(index)?;
            if matches!(flat.fragment.kind, FragmentKind::Group) {
                return None;
            }
            let rect = tree.rect(index);
            let mut line = match &flat.fragment.kind {
                FragmentKind::Text(text) => format!("text {:?}", text.as_str()),
                FragmentKind::Line { .. } => "line".to_string(),
                FragmentKind::InlineBox { .. } => "inline".to_string(),
                _ => "box".to_string(),
            };
            let _ = write!(
                line,
                " {:?} {:?} {:?} {:?} {:?}",
                flat.fragment.node, rect.x, rect.y, rect.width, rect.height
            );
            Some(line)
        })
        .collect()
}

#[test]
fn parallel_layout_matches_one_thread_at_every_width() {
    let (source, _) = markup::parse(&page());
    let measurer = MonospaceMeasurer::default();
    let pool = Arc::new(Pool {
        threads: 4,
        jobs: AtomicUsize::new(0),
    });
    let mut parallel = LayoutTree::new(&source);
    parallel.set_parallel(Some(Parallel {
        pool: pool.clone(),
        min_jobs: 1,
        min_text: 0,
    }));
    let mut sequential = LayoutTree::new(&source);
    for width in [400.0, 333.0, 250.0, 400.0, 517.5, 333.0] {
        let before = pool.jobs.load(Ordering::Relaxed);
        let a = parallel.layout(viewport(width), &measurer);
        let b = sequential.layout(viewport(width), &measurer);
        assert_eq!(dump(&a), dump(&b), "at {width}px");
        let ran = pool.jobs.load(Ordering::Relaxed) - before;
        // A width laid out before finds its lines cached: nothing to do ahead.
        if ![400.0, 333.0].contains(&width) || before == 0 {
            assert_eq!(ran, 4, "at {width}px the pool ran");
        }
    }
    // Fresh trees agree too (no cached lines from earlier widths).
    let mut fresh = LayoutTree::new(&source);
    fresh.set_parallel(Some(Parallel {
        pool,
        min_jobs: 1,
        min_text: 0,
    }));
    let mut alone = LayoutTree::new(&source);
    assert_eq!(
        dump(&fresh.layout(viewport(290.0), &measurer)),
        dump(&alone.layout(viewport(290.0), &measurer))
    );
    // The flow found most lines laid out ahead.
    let (ahead, own) = (fresh.stats().cache_hits, alone.stats().cache_hits);
    assert!(
        ahead > own + 200,
        "{ahead} hits with lines laid out ahead, {own} without"
    );
}

/// Vertical documents lay out on one thread and whole: a host's window of rows bounds the
/// inline axis there, not the block axis, so neither progressive stops nor lines broken
/// ahead (laid out in the horizontal frame) apply; panes in vertical frames lay out whole.
#[test]
fn vertical_documents_lay_out_whole_on_one_thread() {
    let vertical = page().replacen(
        "<div style=\"padding:0 2%\">",
        "<div style=\"padding:0 2%;writing-mode:vertical-rl\">",
        1,
    );
    let (source, _) = markup::parse(&vertical);
    let measurer = MonospaceMeasurer::default();
    let pool = Arc::new(Pool {
        threads: 4,
        jobs: AtomicUsize::new(0),
    });
    let mut parallel = LayoutTree::new(&source);
    parallel.set_parallel(Some(Parallel {
        pool: pool.clone(),
        min_jobs: 1,
        min_text: 0,
    }));
    parallel.set_progressive_stop(Some(50.0));
    parallel.set_progressive_panes(Some(bmux_layout::tree::ScrollState::default()));
    let mut whole = LayoutTree::new(&source);
    for width in [400.0, 250.0] {
        let a = parallel.layout(viewport(width), &measurer);
        assert!(
            !parallel.partial(),
            "no progressive stop in a vertical document"
        );
        let b = whole.layout(viewport(width), &measurer);
        assert_eq!(dump(&a), dump(&b), "at {width}px");
    }
    assert_eq!(pool.jobs.load(Ordering::Relaxed), 0, "nothing ran ahead");
    // A horizontal document with a vertical pane (an orthogonal flow): the root stops,
    // the pane's own flow does not, and what the stop keeps matches the whole layout.
    let mut lines = String::new();
    for index in 0..200 {
        let _ = write!(lines, "<p>{index} word word word</p>");
    }
    let mixed = format!(
        r#"<div><div style="writing-mode:vertical-rl;height:120px"><div style="overflow:auto;width:80px;height:100px">{lines}</div></div>{lines}</div>"#
    );
    let (source, nodes) = markup::parse(&mixed);
    let mut stopped = LayoutTree::new(&source);
    stopped.set_progressive_stop(Some(150.0));
    stopped.set_progressive_panes(Some(bmux_layout::tree::ScrollState::default()));
    let a = stopped.layout(viewport(400.0), &measurer);
    assert!(stopped.partial(), "the horizontal root stops");
    let b = LayoutTree::new(&source).layout(viewport(400.0), &measurer);
    let pane = nodes[2];
    assert_eq!(
        a.scroll_range(pane),
        b.scroll_range(pane),
        "the pane lays out whole"
    );
}

/// A column as wide as its content asks for what all of its text takes: that is measured on the
/// pool, and comes to the same.
#[test]
fn columns_sized_by_their_content_match_one_thread() {
    let columns = [
        "display:grid;grid-template-columns:auto 100px",
        "display:grid;grid-template-columns:min-content 1fr",
        "display:flex",
    ];
    for style in columns {
        let text = format!(
            "<div style=\"{style}\"><div>{}</div><p>beside it</p></div>",
            page()
        );
        let (source, _) = markup::parse(&text);
        let measurer = MonospaceMeasurer::default();
        let pool = Arc::new(Pool {
            threads: 4,
            jobs: AtomicUsize::new(0),
        });
        let mut parallel = LayoutTree::new(&source);
        parallel.set_parallel(Some(Parallel {
            pool: pool.clone(),
            min_jobs: 12,
            min_text: 0,
        }));
        let mut alone = LayoutTree::new(&source);
        for width in [400.0, 250.0] {
            let a = parallel.layout(viewport(width), &measurer);
            let b = alone.layout(viewport(width), &measurer);
            assert_eq!(dump(&a), dump(&b), "{style} at {width}px");
        }
        assert!(pool.jobs.load(Ordering::Relaxed) > 0, "{style}");
    }
}
