//! The Canvas cell painter's drawing calls, on a surface that records them. The painter needs
//! no browser, but its module is part of the browser-only Canvas backend, so it is included
//! here by path. Its pixels are compared in a real browser by
//! `canvas-runs-browser.test.mjs`.
#[path = "../src/canvas/runs.rs"]
mod runs;

use std::collections::BTreeMap;
use std::convert::Infallible;

use bmux_tui::{
    buffer::Buffer,
    geometry::{Point, Rect},
    style::{Color, Modifier, Style},
};
use runs::{
    CellMetrics, CellPaint, DEFAULT_BACKGROUND, Face, Faces, Glyph, Shaping, Surface, paint_cells,
};

const METRICS: CellMetrics = CellMetrics {
    width: 10.0,
    height: 20.0,
    baseline: 15.0,
};

#[derive(Clone, Debug, PartialEq)]
enum Call {
    Fill(String),
    Face(Face),
    Shaping(Shaping),
    Alpha(f64),
    Rect(f64, f64, f64, f64),
    Text(String, f64, f64),
    Clip(f64, f64, f64, f64),
    Unclip,
}

/// Records calls; glyphs measure as `advance` wide with ink inside a cell unless in `odd`.
struct Recorder {
    runs: bool,
    advance: f64,
    odd: BTreeMap<&'static str, Glyph>,
    measured: usize,
    calls: Vec<Call>,
}

impl Recorder {
    fn new() -> Self {
        Self {
            runs: true,
            advance: 10.0,
            odd: BTreeMap::new(),
            measured: 0,
            calls: Vec::new(),
        }
    }
    fn glyph(&self) -> Glyph {
        Glyph {
            advance: self.advance,
            left: 0.0,
            right: 9.0,
            ascent: 12.0,
            descent: 4.0,
        }
    }
    fn paint(&mut self, faces: &mut Faces, buffer: &Buffer, base: bool) -> Vec<Call> {
        let Ok(()) = paint_cells(self, faces, "16px mono", METRICS, buffer, base, |_| {
            CellPaint::Full
        });
        std::mem::take(&mut self.calls)
    }
}

impl Surface for Recorder {
    type Error = Infallible;
    fn draws_runs(&self) -> bool {
        self.runs
    }
    fn measure(&mut self, _: Face, symbol: &str) -> Result<Glyph, Infallible> {
        self.measured += 1;
        Ok(self
            .odd
            .get(symbol)
            .copied()
            .unwrap_or_else(|| self.glyph()))
    }
    fn set_fill(&mut self, css: &str) {
        self.calls.push(Call::Fill(css.to_owned()));
    }
    fn set_face(&mut self, face: Face) {
        self.calls.push(Call::Face(face));
    }
    fn set_shaping(&mut self, shaping: Shaping) -> Result<(), Infallible> {
        self.calls.push(Call::Shaping(shaping));
        Ok(())
    }
    fn set_alpha(&mut self, alpha: f64) {
        self.calls.push(Call::Alpha(alpha));
    }
    fn fill_rect(&mut self, x: f64, y: f64, width: f64, height: f64) {
        self.calls.push(Call::Rect(x, y, width, height));
    }
    fn fill_text(&mut self, text: &str, x: f64, y: f64) -> Result<(), Infallible> {
        self.calls.push(Call::Text(text.to_owned(), x, y));
        Ok(())
    }
    fn clip(&mut self, x: f64, y: f64, width: f64, height: f64) {
        self.calls.push(Call::Clip(x, y, width, height));
    }
    fn unclip(&mut self) {
        self.calls.push(Call::Unclip);
    }
}

/// A buffer with each `(text, style)` following the last on its row.
fn buffer(width: u16, rows: &[&[(&str, Style)]]) -> Buffer {
    let mut buffer = Buffer::empty(Rect::new(0, 0, width, u16::try_from(rows.len()).unwrap()));
    for (y, row) in (0..).zip(rows) {
        let mut x = 0;
        for (symbol, style) in *row {
            buffer.set_cell(Point::new(x, y), symbol, *style);
            x += u16::from(buffer.cells().at(usize::from(y * width + x)).width());
        }
    }
    buffer
}

fn letters(text: &'static str, style: Style) -> Vec<(&'static str, Style)> {
    (0..text.len()).map(|at| (&text[at..=at], style)).collect()
}

fn texts(calls: &[Call]) -> Vec<(String, f64, f64)> {
    calls
        .iter()
        .filter_map(|call| match call {
            Call::Text(text, x, y) => Some((text.clone(), *x, *y)),
            _ => None,
        })
        .collect()
}

fn clips(calls: &[Call]) -> usize {
    calls
        .iter()
        .filter(|call| matches!(call, Call::Clip(..)))
        .count()
}

#[test]
fn a_row_of_one_style_is_one_text_across_its_gaps() {
    let red = Style::new().fg(Color::Red);
    let green = Style::new().fg(Color::Green);
    let row = [
        letters("ab ", red),
        letters("cd", green),
        letters(" ef ", red),
    ]
    .concat();
    let mut surface = Recorder::new();
    let calls = surface.paint(&mut Faces::default(), &buffer(12, &[&row]), true);
    assert_eq!(
        texts(&calls),
        [("ab    ef".into(), 0.0, 15.0), ("cd".into(), 30.0, 15.0)]
    );
    assert_eq!(clips(&calls), 0);
    assert!(
        !calls.iter().any(|call| matches!(call, Call::Rect(..))),
        "blank cells on the painted default background take no call"
    );
}

#[test]
fn backgrounds_merge_by_color_and_defaults_are_painted_without_a_base() {
    let blue = Style::new().bg(Color::Blue);
    let reversed = Style::new()
        .fg(Color::Blue)
        .add_modifier(Modifier::REVERSED);
    let row = [
        letters("  ", blue),
        letters(" ", reversed),
        letters(" ", Style::new()),
        letters(" ", blue),
    ]
    .concat();
    let buffer = buffer(5, &[&row]);
    let rects = |base| {
        Recorder::new()
            .paint(&mut Faces::default(), &buffer, base)
            .into_iter()
            .filter(|call| matches!(call, Call::Rect(..) | Call::Fill(_)))
            .collect::<Vec<_>>()
    };
    let blue = Call::Fill("#0000ee".into());
    assert_eq!(
        rects(true),
        [
            blue.clone(),
            Call::Rect(0.0, 0.0, 30.0, 20.0),
            Call::Rect(40.0, 0.0, 10.0, 20.0),
        ]
    );
    assert_eq!(
        rects(false),
        [
            blue.clone(),
            Call::Rect(0.0, 0.0, 30.0, 20.0),
            Call::Fill(format!("#{DEFAULT_BACKGROUND:06x}")),
            Call::Rect(30.0, 0.0, 10.0, 20.0),
            blue,
            Call::Rect(40.0, 0.0, 10.0, 20.0),
        ]
    );
}

#[test]
fn wide_combining_emoji_and_overhanging_clusters_keep_their_own_clip() {
    let mut surface = Recorder::new();
    let inside = surface.glyph();
    surface.odd = BTreeMap::from([
        (
            "W",
            Glyph {
                right: 11.0,
                ..inside
            },
        ),
        (
            "f",
            Glyph {
                left: 1.0,
                ..inside
            },
        ),
        (
            "\u{2500}",
            Glyph {
                advance: 9.0,
                ..inside
            },
        ),
    ]);
    let style = Style::new();
    let row = [
        "a",
        "界",
        "e\u{301}",
        "\u{1f980}",
        "\u{26a0}\u{fe0f}",
        "`",
        "W",
        "f",
        "\u{2500}",
        "א",
        "b",
    ]
    .map(|symbol| (symbol, style));
    let calls = surface.paint(&mut Faces::default(), &buffer(20, &[&row]), true);
    let alone = calls
        .windows(3)
        .filter_map(|calls| match calls {
            [
                Call::Clip(x, _, width, 20.0),
                Call::Text(text, at, _),
                Call::Unclip,
            ] => {
                assert_eq!(x, at);
                Some((text.as_str(), *width))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        alone,
        [
            ("界", 20.0),
            ("e\u{301}", 10.0),
            ("\u{1f980}", 20.0),
            ("\u{26a0}\u{fe0f}", 20.0),
            ("`", 10.0),
            ("W", 10.0),
            ("f", 10.0),
            ("\u{2500}", 10.0),
            ("א", 10.0),
        ]
    );
    // The plain letters around them are still one text.
    assert_eq!(
        texts(&calls).last().unwrap().0,
        format!("a{}b", " ".repeat(12))
    );
}

#[test]
fn a_glyph_taller_than_its_row_clips_its_run_once() {
    let mut surface = Recorder::new();
    let inside = surface.glyph();
    surface.odd = BTreeMap::from([(
        "g",
        Glyph {
            descent: 6.0,
            ..inside
        },
    )]);
    let row = letters("xgx", Style::new());
    let calls = surface.paint(&mut Faces::default(), &buffer(3, &[&row]), true);
    assert_eq!(clips(&calls), 1);
    assert!(calls.contains(&Call::Clip(0.0, 0.0, 30.0, 20.0)));
    assert_eq!(texts(&calls).len(), 1);
}

#[test]
fn runs_are_spaced_to_the_cells_and_need_the_browser_to_support_it() {
    let row = letters("abc", Style::new());
    let buffer = buffer(3, &[&row]);
    let mut surface = Recorder::new();
    surface.advance = 9.5;
    let calls = surface.paint(&mut Faces::default(), &buffer, true);
    assert!(calls.contains(&Call::Shaping(Shaping::Run { spacing: 0.5 })));
    surface.runs = false;
    let calls = surface.paint(&mut Faces::default(), &buffer, true);
    assert_eq!((clips(&calls), texts(&calls).len()), (3, 3));
}

#[test]
fn glyphs_are_measured_once_until_the_font_changes() {
    let row = letters("abcabc", Style::new());
    let buffer = buffer(6, &[&row]);
    let mut surface = Recorder::new();
    let mut faces = Faces::default();
    surface.paint(&mut faces, &buffer, true);
    let first = std::mem::take(&mut surface.measured);
    assert_eq!(first, 5, "the reference, three letters and a space");
    surface.paint(&mut faces, &buffer, true);
    assert_eq!(std::mem::take(&mut surface.measured), 1, "the reference");
    // A web font arrives under the same name.
    surface.advance = 9.0;
    surface.paint(&mut faces, &buffer, true);
    assert_eq!(surface.measured, first);
}

#[test]
fn lines_merge_and_keep_their_color_and_dimness() {
    let underlined = Style::new().add_modifier(Modifier::UNDERLINE);
    let red = underlined.underline_color(Color::Red);
    let struck = Style::new().add_modifier(Modifier::CROSSED_OUT | Modifier::DIM);
    let hidden = underlined.add_modifier(Modifier::HIDDEN);
    let row = [
        letters("a b", underlined),
        letters("cd", red),
        letters("e ", struck),
        letters("h", hidden),
    ]
    .concat();
    let calls = Recorder::new().paint(&mut Faces::default(), &buffer(8, &[&row]), true);
    let after_text = calls
        .iter()
        .rposition(|call| matches!(call, Call::Text(..)))
        .unwrap();
    assert_eq!(
        calls[after_text + 1..],
        [
            Call::Alpha(1.0),
            Call::Rect(0.0, 18.0, 30.0, 1.0),
            Call::Fill("#cd0000".into()),
            Call::Rect(30.0, 18.0, 20.0, 1.0),
            Call::Fill("#e5e5e5".into()),
            Call::Alpha(0.5),
            Call::Rect(50.0, 10.0, 20.0, 1.0),
        ]
    );
}

#[test]
fn only_the_asked_cells_are_painted() {
    let row = letters("abcdef", Style::new().bg(Color::Blue));
    let mut surface = Recorder::new();
    let Ok(()) = paint_cells(
        &mut surface,
        &mut Faces::default(),
        "16px mono",
        METRICS,
        &buffer(6, &[&row]),
        false,
        |index| match index {
            1 | 2 => CellPaint::Full,
            4 => CellPaint::Glyph,
            _ => CellPaint::Skip,
        },
    );
    assert_eq!(texts(&surface.calls), [("bc e".into(), 10.0, 15.0)]);
    assert!(surface.calls.contains(&Call::Rect(10.0, 0.0, 20.0, 20.0)));
}

#[test]
fn a_dense_full_screen_takes_few_calls() {
    let colors = [Color::Red, Color::Green, Color::Yellow, Color::Default];
    let row = (0..160)
        .map(|x| {
            let word = x / 8;
            let symbol = if x % 8 == 7 { " " } else { "x" };
            (symbol, Style::new().fg(colors[word % 4]))
        })
        .collect::<Vec<_>>();
    let rows = vec![row.as_slice(); 45];
    let calls = Recorder::new().paint(&mut Faces::default(), &buffer(160, &rows), true);
    // Painted one by one, each of the 7200 cells takes two calls and each glyph nine.
    assert!(calls.len() <= 45 * 2 * 4 + 4, "{} calls", calls.len());
}
