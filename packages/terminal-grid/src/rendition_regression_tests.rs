use crate::{Color, GridLimits, Style, TerminalGridStream, UnderlineStyle};

fn style_at(stream: &TerminalGridStream, col: usize) -> Style {
    let rows = stream.grid().viewport_rows();
    stream.grid().palette().get(rows[0].cells()[col].style())
}

#[test]
fn rendition_operations_are_atomic_across_every_chunk_boundary() {
    let cases: &[(&[u8], Style)] = &[
        (
            b"\x1b[1;31m\x1b[4:0mX",
            Style {
                bold: true,
                fg: Some(Color::Indexed(1)),
                ..Style::default()
            },
        ),
        (
            b"\x1b[4:3mX",
            Style {
                underline: true,
                underline_style: UnderlineStyle::Curly,
                ..Style::default()
            },
        ),
        (
            b"\x1b[58;2;1;4;9mX",
            Style {
                underline_color: Some(Color::Rgb { r: 1, g: 4, b: 9 }),
                ..Style::default()
            },
        ),
        (
            b"\x1b[58:2::1:4:9mX",
            Style {
                underline_color: Some(Color::Rgb { r: 1, g: 4, b: 9 }),
                ..Style::default()
            },
        ),
        (
            b"\x1b[38:2::255:0:0mX",
            Style {
                fg: Some(Color::Rgb { r: 255, g: 0, b: 0 }),
                ..Style::default()
            },
        ),
        (
            b"\x1b[48:2:1:4:9mX",
            Style {
                bg: Some(Color::Rgb { r: 1, g: 4, b: 9 }),
                ..Style::default()
            },
        ),
        (b"\x1b[38;2;999;4;9mX", Style::default()),
        (
            b"\x1b[31m\x1b[38:2:3:4mX",
            Style {
                fg: Some(Color::Indexed(1)),
                ..Style::default()
            },
        ),
        (b"\x1b[38;2;1;4mX", Style::default()),
        (b"\x1b[>4;2mX", Style::default()),
        (b"\x1b[?4mX", Style::default()),
        (b"\x1b[1 qX", Style::default()),
        (
            b"\x1b[8mX",
            Style {
                hidden: true,
                ..Style::default()
            },
        ),
        (b"\x1b[8m\x1b[28mX", Style::default()),
        (b"\x1b[1m\x1b[mX", Style::default()),
        (
            b"\x1b[58;5;4;31mX",
            Style {
                fg: Some(Color::Indexed(1)),
                underline_color: Some(Color::Indexed(4)),
                ..Style::default()
            },
        ),
    ];
    for &(bytes, expected) in cases {
        for split in 0..=bytes.len() {
            let mut stream = TerminalGridStream::new(20, 2, GridLimits::default()).unwrap();
            stream.process(&bytes[..split]);
            let snapshot = stream.snapshot(0, 2);
            let mut hydrated =
                TerminalGridStream::from_snapshot(&snapshot, GridLimits::default()).unwrap();
            stream.process(&bytes[split..]);
            hydrated.process(&bytes[split..]);
            assert_eq!(
                style_at(&stream, 0),
                expected,
                "bytes={bytes:?}, split={split}"
            );
            assert_eq!(
                style_at(&hydrated, 0),
                expected,
                "hydrated bytes={bytes:?}, split={split}"
            );
        }
    }
}

#[test]
fn omitted_scroll_region_bottom_defaults_to_last_row() {
    for reset in [b"\x1b[r".as_slice(), b"\x1b[0;0r", b"\x1b[1r", b"\x1b[1;0r"] {
        let mut stream = TerminalGridStream::new(12, 4, GridLimits::default()).unwrap();
        stream.process(b"\x1b[2;3r");
        stream.process(reset);
        assert_eq!(stream.grid().scroll_region(), Some((0, 3)), "{reset:?}");
    }
}

/// A new size resets the scroll margins to the whole screen, as xterm and tmux do, whether the
/// terminal shrinks or grows.
#[test]
fn resize_resets_scroll_margins_to_the_whole_screen() {
    for (cols, rows) in [(12, 6), (12, 3), (20, 4)] {
        let mut stream = TerminalGridStream::new(12, 4, GridLimits::default()).unwrap();
        stream.process(b"\x1b[2;3r");
        stream.resize(cols, rows).unwrap();
        assert_eq!(stream.grid().scroll_region(), None, "{cols}x{rows}");
    }
}

/// fb-22: Claude Code sets a full-screen region (`CSI r`) and repaints with cursor-down moves.
/// After the terminal shrank and grew back, the region still ended at the small size's last
/// row, so every row below it was written onto that row and the rest of the screen stayed
/// blank.
#[test]
fn cursor_down_repaint_after_a_shrink_and_grow_reaches_the_last_row() {
    for alternate in [false, true] {
        let mut stream = TerminalGridStream::new(20, 10, GridLimits::default()).unwrap();
        if alternate {
            stream.process(b"\x1b[?1049h");
        }
        stream.process(b"\x1b[r");
        stream.resize(20, 5).unwrap();
        stream.resize(20, 10).unwrap();
        stream.process(b"\x1b[H");
        for _ in 1..10 {
            stream.process(b"\x1b[2K\r\x1b[1B");
        }
        stream.process(b"\x1b[2KFOOTER");
        let snapshot = stream.grid().snapshot(0, 10);
        let row = |index: usize| -> String {
            snapshot.rows[index]
                .runs
                .iter()
                .map(|run| run.text.as_str())
                .collect()
        };
        assert_eq!(
            row(9).trim_end(),
            "FOOTER",
            "alternate={alternate}: the repaint reaches the last row"
        );
        assert_eq!(row(4).trim_end(), "", "alternate={alternate}");
    }
}

#[test]
fn private_and_subparameter_cursor_commands_do_not_mutate_the_screen() {
    let mut stream = TerminalGridStream::new(20, 2, GridLimits::default()).unwrap();
    stream.process(b"abc\x1b[?2J\x1b[>2J\x1b[1:2HX");
    assert!(crate::visible_text_trimmed(stream.grid(), 0, 2).starts_with("abcX"));
}

/// Legacy (semicolon) extended colors take exactly their operands: what follows is an operation
/// of its own, and an out-of-range or unknown color is ignored.
#[test]
fn legacy_extended_colors_take_exactly_their_operands() {
    let cases: &[(&[u8], Style)] = &[
        (
            b"\x1b[1;38;5;200;48;5;17;3mX",
            Style {
                bold: true,
                italic: true,
                fg: Some(Color::Indexed(200)),
                bg: Some(Color::Indexed(17)),
                ..Style::default()
            },
        ),
        (
            b"\x1b[38;2;0;10;20;30mX",
            Style {
                fg: Some(Color::Indexed(0)),
                ..Style::default()
            },
        ),
        (b"\x1b[48;5;300mX", Style::default()),
        (b"\x1b[38;9;1;2mX", Style::default()),
    ];
    for &(bytes, expected) in cases {
        let mut stream = TerminalGridStream::new(20, 2, GridLimits::default()).unwrap();
        stream.process(bytes);
        assert_eq!(
            style_at(&stream, 0),
            expected,
            "{}",
            String::from_utf8_lossy(bytes)
        );
    }
}

/// Every underline form: `SGR 4` and `4:0`..`4:5` (colon), `21` (double), `24` (none), and the
/// underline color in each encoding, `58:5:n`, `58:2::r:g:b`, `58:2:r:g:b`, `58;5;n`,
/// `58;2;r;g;b`, reset by `59` and by `0`.
#[test]
fn underline_styles_and_colors_parse_in_every_form() {
    let underline = |underline_style| Style {
        underline: true,
        underline_style,
        ..Style::default()
    };
    let colored = |color| Style {
        underline_color: Some(color),
        ..Style::default()
    };
    let cases: &[(&[u8], Style)] = &[
        (b"\x1b[4mX", underline(UnderlineStyle::Single)),
        (b"\x1b[4:1mX", underline(UnderlineStyle::Single)),
        (b"\x1b[4:2mX", underline(UnderlineStyle::Double)),
        (b"\x1b[4:3mX", underline(UnderlineStyle::Curly)),
        (b"\x1b[4:4mX", underline(UnderlineStyle::Dotted)),
        (b"\x1b[4:5mX", underline(UnderlineStyle::Dashed)),
        (b"\x1b[21mX", underline(UnderlineStyle::Double)),
        // A later underline replaces the style; `4:0` and `24` remove it whole.
        (b"\x1b[4:3;4mX", underline(UnderlineStyle::Single)),
        (b"\x1b[4:3m\x1b[4:0mX", Style::default()),
        (b"\x1b[21;24mX", Style::default()),
        // Unknown underline styles change nothing.
        (b"\x1b[4:3m\x1b[4:6mX", underline(UnderlineStyle::Curly)),
        (b"\x1b[58:5:9mX", colored(Color::Indexed(9))),
        (b"\x1b[58;5;9mX", colored(Color::Indexed(9))),
        (
            b"\x1b[58:2::255:0:0mX",
            colored(Color::Rgb { r: 255, g: 0, b: 0 }),
        ),
        (
            b"\x1b[58:2:255:0:0mX",
            colored(Color::Rgb { r: 255, g: 0, b: 0 }),
        ),
        (
            b"\x1b[58;2;255;0;0mX",
            colored(Color::Rgb { r: 255, g: 0, b: 0 }),
        ),
        // The color's operands are never read as attributes of their own.
        (
            b"\x1b[58;5;1;3mX",
            Style {
                italic: true,
                ..colored(Color::Indexed(1))
            },
        ),
        (b"\x1b[58;5;9;59mX", Style::default()),
        (b"\x1b[58:5:9m\x1b[mX", Style::default()),
        (
            b"\x1b[4:3;58:2::255:0:0mX",
            Style {
                underline_color: Some(Color::Rgb { r: 255, g: 0, b: 0 }),
                ..underline(UnderlineStyle::Curly)
            },
        ),
    ];
    for (bytes, expected) in cases {
        let mut stream = TerminalGridStream::new(8, 2, GridLimits::default()).unwrap();
        stream.process(bytes);
        assert_eq!(
            style_at(&stream, 0),
            *expected,
            "{}",
            String::from_utf8_lossy(bytes).escape_debug()
        );
    }
}

/// Underline styles and colors survive a soft reset's absence, are cleared by DECSTR and RIS,
/// and are not carried into erased cells (BCE keeps only the background).
#[test]
fn underline_styles_and_colors_reset_and_do_not_erase_fill() {
    let mut stream = TerminalGridStream::new(8, 2, GridLimits::default()).unwrap();
    stream.process(b"\x1b[4:3;58:5:1;41m\x1b[K");
    let erased = style_at(&stream, 3);
    assert_eq!(
        erased,
        Style {
            bg: Some(Color::Indexed(1)),
            ..Style::default()
        }
    );
    stream.process(b"\x1b[!pX");
    assert_eq!(style_at(&stream, 0), Style::default());
    stream.process(b"\x1b[4:2;58:5:1m\x1bcX");
    assert_eq!(style_at(&stream, 0), Style::default());
}
