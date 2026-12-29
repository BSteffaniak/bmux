//! Where the cursor is after an image: the rule of docs/images.md, for each protocol, and that
//! the pane's output says it as its grid has it.

use super::*;

/// 80 by 60 pixels, as `ImageMagick` 7.1.2 writes it (`magick -size 80x60 xc:red sixel:-`).
const MAGICK_SIXEL: &str = "\x1bP0;1;0q\"1;1;80;60#0;2;100;0;0#0!80~-!80~-!80~-!80~-!80~-!80~-\
                            !80~-!80~-!80~-!80~-\x1b\\";

/// 20 by 40 pixels, as kitty 0.49.2 writes it (`kitten icat --align=left`).
const KITTEN_ICAT: &str = "\r\x1b_Ga=T,q=2,f=100,s=20,v=40;iVBORw0KGgoAAAANSUhEUgAAABQAAAAoAQMA\
                           AADE/0iYAAAAA1BMVEX/AAAZ4gk3AAAADElEQVQI12NgGNwAAACgAAFhJX1HAAAAAElFTk\
                           SuQmCC\x1b\\";

/// The same picture for iTerm2.
fn iterm(params: &str) -> String {
    let png = KITTEN_ICAT
        .split_once(';')
        .unwrap()
        .1
        .trim_end_matches("\x1b\\");
    format!("\x1b]1337;File=inline=1{params}:{png}\x07")
}

/// The screen's rows without the blanks they end in.
fn text_lines(grid: &TerminalGrid) -> Vec<String> {
    bmux_terminal_grid::visible_text_lines(grid, 0, grid.height())
        .iter()
        .map(|line| line.trim_end().to_owned())
        .collect()
}

/// A pane's reader with its grid and images.
struct Pane {
    tracker: PaneCursorTracker,
    protocol: TerminalProtocolEngine,
    registry: bmux_image::ImageRegistry,
    collector: bmux_image::ImageCollector,
    cell_pixels: (u16, u16),
    /// The output, as raw readers and clients get it.
    visible: Vec<u8>,
    replies: Vec<u8>,
}

impl Pane {
    fn new(rows: u16, cols: u16, cell_pixels: (u16, u16)) -> Self {
        Self {
            tracker: PaneCursorTracker::new(rows, cols),
            protocol: TerminalProtocolEngine::new(ProtocolProfile::Xterm),
            registry: bmux_image::ImageRegistry::default().with_viewport_height(rows),
            collector: image_collector(),
            cell_pixels,
            visible: Vec::new(),
            replies: Vec::new(),
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
        let mut images = ChunkImages {
            registry: &mut self.registry,
            collector: &mut self.collector,
            cell_pixels: self.cell_pixels,
            events: Vec::new(),
        };
        follow_chunk(
            &mut self.tracker.reader,
            &mut self.tracker.terminal_grid,
            &mut self.protocol,
            &mut images,
            bytes,
            &mut self.replies,
        )
        .unwrap();
        self.visible.extend(&self.tracker.reader.visible);
    }

    fn grid(&self) -> &TerminalGrid {
        self.tracker.terminal_grid.grid()
    }

    fn cursor(&self) -> (u16, u16) {
        grid_cursor_position(self.grid())
    }

    /// The images' top left cells and sizes.
    fn images(&self) -> Vec<(u16, u16, u16, u16)> {
        self.registry
            .images()
            .iter()
            .map(|image| {
                let (at, size) = (image.position, image.cell_size);
                (at.row, at.col, size.rows, size.cols)
            })
            .collect()
    }

    fn lines(&self) -> Vec<String> {
        text_lines(self.grid())
    }

    /// The output alone, without images, leaves another grid the same.
    fn check_output(&self) {
        let (cols, rows) = (self.tracker.cols, self.tracker.rows);
        let mut other = TerminalGridStream::new(cols, rows, GridLimits::default()).unwrap();
        other.process(&self.visible);
        assert_eq!(grid_cursor_position(other.grid()), self.cursor());
        assert_eq!(text_lines(other.grid()), self.lines());
        assert_eq!(
            other.grid().total_scrolled_rows(),
            self.grid().total_scrolled_rows()
        );
    }
}

/// The cursor after `image`, begun at `start` (all zero-based), however the reads split it.
#[track_caller]
fn cursor_after(size: (u16, u16), cell: (u16, u16), start: (u16, u16), image: &str) -> (u16, u16) {
    let bytes = format!("\x1b[{};{}H{image}", start.0 + 1, start.1 + 1).into_bytes();
    let mut whole = Pane::new(size.0, size.1, cell);
    whole.feed(&bytes);
    whole.check_output();
    let mut split = Pane::new(size.0, size.1, cell);
    for byte in &bytes {
        split.feed(std::slice::from_ref(byte));
    }
    split.check_output();
    assert_eq!(split.cursor(), whole.cursor());
    assert_eq!(split.images(), whole.images());
    assert_eq!(split.visible, whole.visible);
    whole.cursor()
}

const SCREEN: (u16, u16) = (24, 80);

#[test]
fn a_sixel_leaves_the_cursor_in_its_last_row_and_first_column() {
    // 60 pixels: 3.75 rows of 16, 3.2 of 19, exactly 4 of 15, one of 60 or more.
    for (cell, rows) in [
        ((8, 16), 4),
        ((9, 19), 4),
        ((8, 15), 4),
        ((8, 20), 3),
        ((8, 59), 2),
        ((8, 60), 1),
        ((8, 100), 1),
    ] {
        assert_eq!(
            cursor_after(SCREEN, cell, (2, 4), MAGICK_SIXEL),
            (2 + rows - 1, 4),
            "cells of {cell:?}"
        );
    }
    // A size that is not declared is measured: the newline after the last band adds no row.
    assert_eq!(
        cursor_after(SCREEN, (8, 6), (2, 4), "\x1bPq#1~~-~~-\x1b\\"),
        (3, 4)
    );
}

#[test]
fn mode_8452_leaves_the_cursor_right_of_a_sixel() {
    let image = format!("\x1b[?8452h{MAGICK_SIXEL}");
    assert_eq!(cursor_after(SCREEN, (8, 16), (2, 4), &image), (5, 14));
    assert_eq!(cursor_after(SCREEN, (9, 16), (2, 4), &image), (5, 13));
    // Nothing is right of one that reaches the edge: the next line is next.
    assert_eq!(cursor_after((24, 14), (8, 16), (2, 4), &image), (6, 0));
    let off = format!("\x1b[?8452h\x1b[?8452l{MAGICK_SIXEL}");
    assert_eq!(cursor_after(SCREEN, (8, 16), (2, 4), &off), (5, 4));
    let reset = format!("\x1b[?8452h\x1bc\x1b[3;5H{MAGICK_SIXEL}");
    assert_eq!(cursor_after(SCREEN, (8, 16), (0, 0), &reset), (5, 4));
}

#[test]
fn mode_80_shows_a_sixel_at_the_top_left_and_leaves_the_cursor() {
    let mut pane = Pane::new(3, 80, (8, 16));
    pane.feed(format!("top\x1b[?80h\x1b[3;5H{MAGICK_SIXEL}").as_bytes());
    assert_eq!(pane.cursor(), (2, 4));
    assert_eq!(pane.images(), [(0, 0, 4, 10)]);
    assert_eq!(pane.lines()[0], "top", "nothing scrolled");
    pane.check_output();
    // Programs ask whether the terminal has it.
    pane.feed(b"\x1b[?80$p\x1b[?8452$p");
    assert_eq!(pane.replies, b"\x1b[?80;1$y\x1b[?8452;2$y");
}

#[test]
fn a_kitty_image_leaves_the_cursor_right_of_its_last_row() {
    let pixel = |keys: &str| format!("\x1b_Ga=T,q=2,f=32,s=1,v=1{keys};/wAA/w==\x1b\\");
    // As kitty 0.49.2's own screen has it.
    for (image, end) in [
        (KITTEN_ICAT.to_owned(), (4, 3)),
        (pixel(""), (2, 5)),
        (pixel(",c=6,r=2"), (3, 10)),
        // The cursor stays: asked for, or not made at it.
        (pixel(",c=6,r=2,C=1"), (2, 4)),
        (pixel(",c=6,r=2,U=1"), (2, 4)),
        // Shown by another command than sent it.
        (
            "\x1b_Ga=t,q=2,i=7,f=32,s=1,v=1;/wAA/w==\x1b\\\x1b_Ga=p,q=2,i=7,c=6,r=2\x1b\\".into(),
            (3, 10),
        ),
        // Only sent, asked about, deleted, or not there.
        (
            "\x1b_Ga=t,q=2,i=7,f=32,s=1,v=1;/wAA/w==\x1b\\".into(),
            (2, 4),
        ),
        (
            "\x1b_Ga=q,q=2,i=7,f=32,s=1,v=1;/wAA/w==\x1b\\".into(),
            (2, 4),
        ),
        ("\x1b_Ga=d\x1b\\".into(), (2, 4)),
        ("\x1b_Ga=p,q=2,i=9,c=6,r=2\x1b\\".into(), (2, 4)),
    ] {
        assert_eq!(
            cursor_after(SCREEN, (8, 16), (2, 4), &image),
            end,
            "{image:?}"
        );
    }
    // Reaching the edge or past it, it goes on at the start of the next line.
    for (cols, end) in [(11, (3, 10)), (10, (4, 0)), (8, (4, 0))] {
        let image = pixel(",c=6,r=2");
        assert_eq!(cursor_after((24, cols), (8, 16), (2, 4), &image), end);
    }
}

#[test]
fn an_iterm_image_leaves_the_cursor_right_of_its_last_row() {
    for (image, end) in [
        (iterm(""), (4, 7)),
        (iterm(";width=6;height=2"), (3, 10)),
        (iterm(";width=6;height=2;doNotMoveCursor=1"), (2, 4)),
        // Only a download.
        (iterm("").replace("inline=1", "inline=0"), (2, 4)),
    ] {
        assert_eq!(
            cursor_after(SCREEN, (8, 16), (2, 4), &image),
            end,
            "{image:?}"
        );
    }
    // It stays in the last column.
    assert_eq!(
        cursor_after((24, 8), (8, 16), (2, 4), &iterm(";width=6;height=2")),
        (3, 7)
    );
}

#[test]
fn text_after_an_image_is_under_it() {
    for (image, rows) in [(MAGICK_SIXEL, 4), (KITTEN_ICAT, 3), (&iterm(""), 3)] {
        let mut pane = Pane::new(12, 40, (8, 16));
        pane.feed(format!("before\r\n{image}\r\nafter").as_bytes());
        assert_eq!(pane.images()[0].0, 1);
        assert_eq!(pane.images()[0].2, rows);
        let lines = pane.lines();
        let after = lines.iter().position(|line| line == "after");
        assert_eq!(after, Some(1 + usize::from(rows)), "{image:?}");
    }
}

#[test]
fn an_image_at_the_bottom_scrolls_with_the_text() {
    for (image, rows) in [(MAGICK_SIXEL, 4), (KITTEN_ICAT, 3), (&iterm(""), 3)] {
        let mut pane = Pane::new(6, 40, (8, 16));
        pane.feed(format!("1\r\n2\r\n3\r\n4\r\n5\r\n{image}\r\nafter").as_bytes());
        pane.check_output();
        assert_eq!(pane.grid().total_scrolled_rows(), u64::from(rows));
        assert_eq!(pane.lines()[5], "after");
        assert_eq!(pane.images()[0].0, 5 - rows, "right above the text");
    }
}

#[test]
fn an_image_scrolls_only_the_scroll_region_it_is_in() {
    let mut pane = Pane::new(6, 40, (8, 16));
    pane.feed(b"title\x1b[6;1Hstatus\x1b[2;5r\x1b[5;1H");
    pane.feed(MAGICK_SIXEL.as_bytes());
    assert_eq!(pane.cursor(), (4, 0));
    let lines = pane.lines();
    assert_eq!((&*lines[0], &*lines[5]), ("title", "status"));
    pane.check_output();
}

#[test]
fn a_huge_image_moves_no_further_than_what_can_be_seen() {
    let mut pane = Pane::new(6, 40, (8, 16));
    pane.feed(b"\x1b_Ga=T,q=2,f=32,s=1,v=1,c=1,r=60000;/wAA/w==\x1b\\");
    assert_eq!(pane.cursor(), (5, 1));
    assert!(pane.grid().total_scrolled_rows() <= 12);
    assert!(pane.visible.len() < 64);
}

#[test]
fn a_cursor_report_after_an_image_is_of_the_moved_cursor() {
    let mut pane = Pane::new(24, 80, (8, 16));
    pane.feed(format!("\x1b[6n{MAGICK_SIXEL}\x1b[6n").as_bytes());
    assert_eq!(pane.replies, b"\x1b[1;1R\x1b[4;1R");
}
