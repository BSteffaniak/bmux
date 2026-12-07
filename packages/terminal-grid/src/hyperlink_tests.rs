//! OSC 8 hyperlinks: opened and closed by the program, kept per cell through erasure, scrollback,
//! reflow, snapshots and frames, and closed by resets.

use crate::{
    GridLimits, GridSnapshot, Hyperlink, ReplicaCursor, Style, TerminalGrid, TerminalGridStream,
};

fn stream(width: u16, height: u16) -> TerminalGridStream {
    TerminalGridStream::new(width, height, GridLimits::default()).unwrap()
}

/// The URI of the cell at `col` of viewport row `row`.
fn link_at(grid: &TerminalGrid, row: usize, col: usize) -> Option<String> {
    let rows = grid.viewport_rows();
    let cell = rows[row].cells().get(col)?;
    grid.palette()
        .style_link(cell.style())
        .map(|link| link.uri.clone())
}

fn style_at(grid: &TerminalGrid, row: usize, col: usize) -> Style {
    let rows = grid.viewport_rows();
    grid.palette().get(rows[row].cells()[col].style())
}

const A: &str = "https://example.com/a";

#[test]
fn links_open_and_close_in_both_terminators() {
    let mut stream = stream(16, 2);
    stream.process(b"x\x1b]8;;https://example.com/a\x1b\\ab\x1b]8;;\x1b\\c");
    stream.process(b"\x1b]8;id=7;https://example.com/b;q=1\x07d\x1b]8;;\x07e");
    let grid = stream.grid();
    let links: Vec<_> = (0..6).map(|col| link_at(grid, 0, col)).collect();
    assert_eq!(
        links,
        [
            None,
            Some(A.to_owned()),
            Some(A.to_owned()),
            None,
            // A URI keeps the `;` it holds.
            Some("https://example.com/b;q=1".to_owned()),
            None,
        ]
    );
    let rows = grid.viewport_rows();
    let with_id = grid
        .palette()
        .style_link(rows[0].cells()[4].style())
        .unwrap();
    assert_eq!(with_id.id.as_deref(), Some("7"));
    // Cells of one link share a style; the link is not a rendition.
    assert_eq!(style_at(grid, 0, 1), style_at(grid, 0, 2));
    assert_eq!(
        Style {
            link: None,
            ..style_at(grid, 0, 1)
        },
        Style::default()
    );
}

#[test]
fn rendition_changes_keep_the_link_and_erasure_drops_it() {
    let mut stream = stream(16, 2);
    stream.process(b"\x1b]8;;https://example.com/a\x1b\\\x1b[1ma\x1b[0mb\x1b[4:3mc\x1b[41m\x1b[K");
    let grid = stream.grid();
    assert_eq!(link_at(grid, 0, 0).as_deref(), Some(A));
    assert!(style_at(grid, 0, 0).bold);
    // `SGR 0` resets rendition, not the open link.
    assert_eq!(link_at(grid, 0, 1).as_deref(), Some(A));
    assert_eq!(link_at(grid, 0, 2).as_deref(), Some(A));
    // Erased cells take the background, never the link.
    assert_eq!(link_at(grid, 0, 5), None);
    assert!(style_at(grid, 0, 5).bg.is_some());
}

#[test]
fn resets_close_the_open_link() {
    for reset in [&b"\x1bc"[..], b"\x1b[!p"] {
        let mut stream = stream(16, 2);
        stream.process(b"\x1b]8;;https://example.com/a\x1b\\a");
        stream.process(reset);
        stream.process(b"b");
        let grid = stream.grid();
        assert_eq!(grid.open_hyperlink(), None);
        let col = usize::from(reset == b"\x1b[!p");
        assert_eq!(link_at(grid, 0, col), None, "{reset:?}");
    }
}

#[test]
fn malformed_and_oversized_links_open_nothing() {
    let mut stream = stream(16, 2);
    let mut long = b"\x1b]8;;https://".to_vec();
    long.extend(std::iter::repeat_n(b'a', crate::MAX_LINK_URI_BYTES));
    long.extend_from_slice(b"\x1b\\x");
    stream.process(&long);
    stream.process(b"\x1b]8\x1b\\y");
    assert_eq!(link_at(stream.grid(), 0, 0), None);
    assert_eq!(link_at(stream.grid(), 0, 1), None);
}

/// Linked cells keep their link as they scroll into history and as the screen reflows, and
/// snapshots carry the links (and the link still open) so a restored grid resolves them.
#[test]
fn links_survive_scrollback_reflow_and_snapshots() {
    let mut stream = stream(10, 3);
    stream.process(b"\x1b]8;;https://example.com/a\x1b\\0123456789wrap\x1b]8;;\x1b\\\r\n");
    stream.process(b"1\r\n2\r\n3\r\n4\r\n");
    // In history: the linked line is above the screen.
    let snapshot = stream.grid().snapshot(4, 3);
    let run = &snapshot.rows[0].runs[0];
    let style = snapshot.styles[run.style.0 as usize];
    let link = style.link.unwrap();
    assert!(
        snapshot
            .links
            .iter()
            .any(|held| held.link_id() == link && held.uri == A)
    );

    // Reflow: a wider screen joins the wrapped line; every cell keeps the link.
    stream.resize(20, 3).unwrap();
    let reflowed = stream
        .grid()
        .snapshot(stream.grid().max_scrollback_offset(), 3);
    let joined = reflowed
        .rows
        .iter()
        .find(|row| row.runs.iter().any(|run| run.text.contains("wrap")))
        .unwrap();
    assert!(
        joined
            .runs
            .iter()
            .all(|run| reflowed.styles[run.style.0 as usize].link == Some(link))
    );

    // A snapshot restores the links and the open one.
    let mut open = self::stream(10, 3);
    open.process(b"\x1b]8;id=x;https://example.com/a\x1b\\ab");
    let saved: GridSnapshot =
        serde_json::from_str(&serde_json::to_string(&open.grid().snapshot(0, 3)).unwrap()).unwrap();
    let mut restored = TerminalGridStream::from_snapshot(&saved, GridLimits::default()).unwrap();
    assert_eq!(link_at(restored.grid(), 0, 0).as_deref(), Some(A));
    restored.process(b"c");
    assert_eq!(link_at(restored.grid(), 0, 2).as_deref(), Some(A));
    // Snapshots from before hyperlinks hydrate with none.
    let mut legacy = serde_json::to_value(&saved).unwrap();
    legacy.as_object_mut().unwrap().remove("links");
    legacy.as_object_mut().unwrap().remove("open_link");
    let legacy: GridSnapshot = serde_json::from_value(legacy).unwrap();
    assert!(legacy.links.is_empty() && legacy.open_link.is_none());
}

/// A link sequence cut by a snapshot (a pane resumed mid-sequence) resumes exactly: its open
/// and its close both still apply.
#[test]
fn links_split_across_snapshots_resume() {
    let mut first = stream(16, 2);
    first.process(b"\x1b]8;;https://exa");
    let saved = first.snapshot(0, 2);
    let mut second = TerminalGridStream::from_snapshot(&saved, GridLimits::default()).unwrap();
    second.process(b"mple.com/a\x1b\\a\x1b]8;");
    let saved = second.snapshot(0, 2);
    let mut third = TerminalGridStream::from_snapshot(&saved, GridLimits::default()).unwrap();
    third.process(b";\x1b\\b");
    assert_eq!(link_at(third.grid(), 0, 0).as_deref(), Some(A));
    assert_eq!(link_at(third.grid(), 0, 1), None);
}

/// A replica holds every link its styles name, from reset and delta frames alike.
#[test]
fn frames_carry_links_to_replicas() {
    let mut source = stream(12, 3);
    let mut replica = TerminalGrid::new(12, 3, GridLimits::default()).unwrap();
    let mut cursor = ReplicaCursor::default();
    let mut frame = Vec::new();
    source.process(b"\x1b]8;;https://example.com/a\x1b\\a\x1b]8;;\x1b\\");
    let summary = source.grid_mut().write_frame_since(cursor, 0, &mut frame);
    assert!(summary.reset);
    replica.apply_frame(&frame, &mut cursor).unwrap();
    assert_eq!(link_at(&replica, 0, 0).as_deref(), Some(A));
    source.process(b"\x1b]8;;https://example.com/b\x1b\\b");
    let summary = source.grid_mut().write_frame_since(cursor, 0, &mut frame);
    assert!(!summary.reset);
    replica.apply_frame(&frame, &mut cursor).unwrap();
    assert_eq!(
        link_at(&replica, 0, 1).as_deref(),
        Some("https://example.com/b")
    );
    assert_eq!(replica.palette().link_count(), 2);
}

/// Compaction keeps the links of live cells and drops the rest; a link printed nowhere is never
/// kept at all.
#[test]
fn palette_compaction_keeps_live_links_only() {
    let mut stream = stream(12, 3);
    stream.process(b"\x1b]8;;https://example.com/unused\x1b\\\x1b]8;;\x1b\\");
    assert_eq!(stream.grid().palette().link_count(), 0);
    stream.process(b"\x1b]8;;https://example.com/a\x1b\\a\x1b]8;;https://example.com/b\x1b\\b");
    assert_eq!(stream.grid().palette().link_count(), 2);
    // Overwrite the `b` cell: its style and link die.
    stream.process(b"\x1b]8;;\x1b\\\x1b[1;2Hx");
    stream.grid_mut().compact_palette();
    let links: Vec<&Hyperlink> = stream.grid().palette().links().collect();
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].uri, A);
    assert_eq!(link_at(stream.grid(), 0, 0).as_deref(), Some(A));
}
