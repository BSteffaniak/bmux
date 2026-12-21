//! Text takes the background of the box it is painted in, laid out by the
//! native backend and painted over a host base style with its own background.

use std::sync::Arc;

use bmux_html::HtmlEngine;
use bmux_html::models::{LayoutSnapshot, PagePolicy, Viewport};
use bmux_html_view::{HtmlView, HtmlViewOptions, HtmlViewState};
use bmux_tui::buffer::Buffer;
use bmux_tui::frame::Frame;
use bmux_tui::geometry::{Point, Rect};
use bmux_tui::paint::PaintCx;
use bmux_tui::style::{Color, Style};

const BASE_BG: Color = Color::Rgb(0x0b, 0x0e, 0x14);
const BASE_FG: Color = Color::Rgb(0xbf, 0xbd, 0xb6);

fn layout(source: &str, cols: u16) -> Arc<LayoutSnapshot> {
    HtmlEngine::native()
        .load(source, None, PagePolicy::default())
        .unwrap()
        .layout(Viewport::new(cols, 24))
}

/// Paints the page over a host that has already filled its area with the
/// base background and, as transcript hosts do, also passes that background
/// down as the inherited style.
fn paint(source: &str, cols: u16) -> Buffer {
    let snapshot = layout(source, cols);
    assert!(snapshot.error.is_none(), "{:?}", snapshot.error);
    let rows = u16::try_from(snapshot.rows).unwrap().max(1);
    let area = Rect::new(0, 0, cols, rows);
    let mut buffer = Buffer::empty(area);
    buffer.fill(area, " ", Style::new().bg(BASE_BG));
    {
        let mut frame = Frame::new(&mut buffer);
        let state = HtmlViewState::default();
        let mut options = HtmlViewOptions::new("backgrounds");
        options.base = Style::new().fg(BASE_FG).bg(BASE_BG);
        let view = HtmlView::new(&snapshot, &state, &options);
        PaintCx::new(&mut frame).with_style(Style::new().bg(BASE_BG), |cx| {
            cx.paint_component(&view, area);
        });
    }
    buffer
}

/// The cells showing `word`, with their foreground and background.
fn cells_of(buffer: &Buffer, word: &str) -> Vec<(Option<Color>, Option<Color>)> {
    let area = buffer.area();
    for y in area.y..area.bottom() {
        let row = buffer.row_symbols(y).unwrap();
        if let Some(byte) = row.find(word) {
            let start = u16::try_from(row[..byte].chars().count()).unwrap();
            return (0..u16::try_from(word.chars().count()).unwrap())
                .map(|offset| {
                    let cell = buffer.get(Point::new(start + offset, y)).unwrap();
                    (cell.style.fg, cell.style.bg)
                })
                .collect();
        }
    }
    panic!("{word:?} not painted:\n{}", dump(buffer));
}

fn dump(buffer: &Buffer) -> String {
    let area = buffer.area();
    (area.y..area.bottom())
        .map(|y| buffer.row_symbols(y).unwrap().trim_end().to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

fn assert_cells(buffer: &Buffer, word: &str, fg: Color, bg: Color) {
    for (index, (cell_fg, cell_bg)) in cells_of(buffer, word).into_iter().enumerate() {
        assert_eq!(cell_bg, Some(bg), "{word:?} cell {index} background");
        assert_eq!(cell_fg, Some(fg), "{word:?} cell {index} foreground");
    }
}

const MINT: Color = Color::Rgb(0xb7, 0xe5, 0xd8);
const PINE: Color = Color::Rgb(0x15, 0x36, 0x2e);

#[test]
fn text_in_flex_item_pills_takes_the_pill_background() {
    let buffer = paint(
        "<style>.rows{display:flex;gap:.5em;flex-wrap:wrap}\
         .rows b{padding:.8em;background:#b7e5d8;color:#15362e;border-radius:.5em}</style>\
         <div class=rows><b>Legislative replaced</b><b>Executive retained</b></div>",
        60,
    );
    assert_cells(&buffer, "Legislative", PINE, MINT);
    assert_cells(&buffer, "retained", PINE, MINT);
}

#[test]
fn text_in_inline_block_pills_takes_the_pill_background() {
    let buffer = paint(
        "<p>before <span style=\"display:inline-block;padding:.5em 1em;border-radius:1em;\
         background:#b7e5d8;color:#15362e\">pill</span> after</p>",
        60,
    );
    assert_cells(&buffer, "pill", PINE, MINT);
    assert_cells(&buffer, "after", BASE_FG, BASE_BG);
}

#[test]
fn bordered_pills_keep_their_background_under_text_and_edges() {
    let buffer = paint(
        "<div style=\"display:flex\"><div style=\"border:1px solid #15362e;border-radius:.5em;\
         padding:1em;background:#b7e5d8;color:#15362e\">edged</div></div>",
        40,
    );
    assert_cells(&buffer, "edged", PINE, MINT);
    // The rounded edge characters sit on the pill's background too.
    let area = buffer.area();
    let corner = (area.y..area.bottom())
        .flat_map(|y| (area.x..area.right()).map(move |x| (x, y)))
        .map(|(x, y)| buffer.get(Point::new(x, y)).unwrap())
        .find(|cell| cell.symbol == "╭")
        .expect("rounded corner painted");
    assert_eq!(corner.style.bg, Some(MINT));
}

#[test]
fn nested_backgrounds_take_the_nearest_painted_ancestor() {
    let buffer = paint(
        "<div style=\"background:#203040;color:#ffffff;padding:1em\">outer \
         <div style=\"background:#b7e5d8;color:#15362e;padding:1em\">inner \
         <span style=\"background:#ffd700;color:#000000\">mark</span> tail</div></div>",
        40,
    );
    assert_cells(
        &buffer,
        "outer",
        Color::Rgb(0xff, 0xff, 0xff),
        Color::Rgb(0x20, 0x30, 0x40),
    );
    assert_cells(&buffer, "inner", PINE, MINT);
    assert_cells(&buffer, "tail", PINE, MINT);
    assert_cells(
        &buffer,
        "mark",
        Color::Rgb(0, 0, 0),
        Color::Rgb(0xff, 0xd7, 0x00),
    );
}

#[test]
fn translucent_boxes_over_colored_boxes_carry_the_blend_under_text() {
    let buffer = paint(
        "<div style=\"background:#000080;padding:1em\">\
         <div style=\"background:rgba(255,255,255,0.5);color:#000000;padding:1em\">veil</div></div>",
        40,
    );
    let (_, bg) = cells_of(&buffer, "veil")[0];
    let Some(Color::Rgb(r, g, b)) = bg else {
        panic!("veil background {bg:?}");
    };
    // Half white over navy: never the host's dark background.
    assert!(
        (126..=129).contains(&r) && (126..=129).contains(&g),
        "{bg:?}"
    );
    assert!(b >= 190, "{bg:?}");
}

#[test]
fn text_outside_any_box_keeps_the_host_background() {
    let buffer = paint("<p>plain words</p>", 40);
    assert_cells(&buffer, "plain", BASE_FG, BASE_BG);
}

/// An agent page whose flex-item pills put dark text on a light fill.
const SCOPE_PILLS: &str = include_str!("pages/scope-pills.html");

#[test]
fn agent_page_pills_show_their_text_on_the_pill_fill() {
    let buffer = paint(SCOPE_PILLS, 100);
    assert_cells(&buffer, "Legislative", PINE, MINT);
    assert_cells(&buffer, "retained", PINE, MINT);
}

/// WCAG relative luminance of an sRGB color.
fn luminance(color: Color) -> Option<f64> {
    let Color::Rgb(r, g, b) = color else {
        return None;
    };
    let channel = |value: u8| {
        let value = f64::from(value) / 255.0;
        if value <= 0.039_28 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    };
    Some(0.0722_f64.mul_add(
        channel(b),
        0.2126_f64.mul_add(channel(r), 0.7152 * channel(g)),
    ))
}

fn contrast(fg: Color, bg: Color) -> Option<f64> {
    let (a, b) = (luminance(fg)?, luminance(bg)?);
    Some((a.max(b) + 0.05) / (a.min(b) + 0.05))
}

/// A page whose authored text colors all contrast strongly with the boxes
/// they sit in. Whatever the terminal approximation (cell rounding of boxes,
/// blending of translucent fills), every painted glyph must keep readable
/// contrast; a failure here means the painting lost the authored pairing.
#[test]
fn painted_text_keeps_the_contrast_of_its_authored_colors() {
    let page = "<style>body{background:#0b0e14;color:#bfbdb6}\
        .rows{display:flex;gap:.5em;flex-wrap:wrap}\
        .pill{padding:.8em;background:#b7e5d8;color:#15362e;border-radius:.5em}\
        .chip{display:inline-block;padding:.2em .6em;border-radius:1em;\
        background:#ffd173;color:#1f1300}\
        .card{border:1px solid #444;border-radius:.6em;padding:1em;background:#f4f1e8;color:#222}\
        .veil{background:rgba(255,255,255,.6);color:#101010;padding:.5em}\
        .navy{background:#0a1a4a;color:#f0f0f0;padding:1em}</style>\
        <p class=rows><b class=pill>first pill</b><b class=pill>second pill</b></p>\
        <p>inline <span class=chip>chip text</span> after</p>\
        <div class=card>card body <code>code</code> <span class=chip>nested chip</span></div>\
        <div class=navy>navy <div class=veil>veiled words</div></div>";
    let buffer = paint(page, 60);
    let area = buffer.area();
    let mut low = Vec::new();
    for y in area.y..area.bottom() {
        for x in area.x..area.right() {
            let cell = buffer.get(Point::new(x, y)).unwrap();
            if cell.symbol.trim().is_empty() {
                continue;
            }
            let (Some(fg), Some(bg)) = (cell.style.fg, cell.style.bg) else {
                continue;
            };
            if let Some(ratio) = contrast(fg, bg)
                && ratio < 4.5
            {
                low.push(format!(
                    "({x},{y}) {:?} {fg:?} on {bg:?}: {ratio:.2}",
                    cell.symbol
                ));
            }
        }
    }
    assert!(
        low.is_empty(),
        "low contrast:\n{}\n{}",
        low.join("\n"),
        dump(&buffer)
    );
}
