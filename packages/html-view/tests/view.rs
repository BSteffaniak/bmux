//! Painting behavior, against the simulator backend so these tests do not
//! depend on a real engine.

use std::collections::BTreeMap;
use std::sync::Arc;

use bmux_html::HtmlEngine;
use bmux_html::models::{
    CellPixels, CellPoint, CellRect, ErrorKind, HtmlError, LayoutSnapshot, PagePolicy, PixelSize,
    RasterImage, ScrollGranularity, ScrollRequest, Viewport,
};
use bmux_html_view::{HtmlView, HtmlViewOptions, HtmlViewState, SelectionOptions, ViewHit};
use bmux_tui::buffer::Buffer;
use bmux_tui::component::{Component, Constraints, LayoutCx};
use bmux_tui::frame::Frame;
use bmux_tui::geometry::{Point, Rect, Size};
use bmux_tui::image::ImageContribution;
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::style::{Color, Modifier};

fn snapshot(source: &str, cols: u16) -> Arc<LayoutSnapshot> {
    HtmlEngine::simulator()
        .load(source, None, PagePolicy::default())
        .unwrap()
        .layout(Viewport::new(cols, 24))
}

struct Painted {
    buffer: Buffer,
    hits: Vec<bmux_tui::hit::HitRegion>,
    images: Vec<ImageContribution>,
    selection_scopes: usize,
    selection_text: Vec<(Rect, std::ops::Range<usize>)>,
}

impl Painted {
    fn rows(&self) -> Vec<String> {
        let area = self.buffer.area();
        (area.y..area.bottom())
            .map(|y| self.buffer.row_symbols(y).unwrap().trim_end().to_string())
            .collect()
    }

    fn cell(&self, x: u16, y: u16) -> bmux_tui::buffer::CellRef<'_> {
        self.buffer.get(Point::new(x, y)).unwrap()
    }
}

fn paint_in(view: &HtmlView<'_>, size: Size, clip: Option<LocalRect>) -> Painted {
    let mut buffer = Buffer::empty(Rect::new(0, 0, size.width, size.height));
    let (hits, images, selection_scopes, selection_text) = {
        let mut frame = Frame::new(&mut buffer);
        let layout = view.layout(Constraints::tight(size), &mut LayoutCx::new());
        let clip = clip.unwrap_or_else(|| LocalRect::new(0, 0, size.width, size.height));
        PaintCx::new(&mut frame).with_child(0, 0, clip, |cx| view.paint(&layout, cx));
        let fragments = frame
            .selection()
            .fragments()
            .iter()
            .map(|fragment| (fragment.area, fragment.source_range.clone()))
            .collect();
        (
            frame.hits().regions().to_vec(),
            frame.images().to_vec(),
            frame.selection().scopes().len(),
            fragments,
        )
    };
    Painted {
        buffer,
        hits,
        images,
        selection_scopes,
        selection_text,
    }
}

fn paint(view: &HtmlView<'_>, width: u16, height: u16) -> Painted {
    paint_in(view, Size::new(width, height), None)
}

const PAGE: &str = r#"<h1>Title</h1>
<p>Some <b>bold</b> text with a <a href="https://example.com/x">link here</a> and more words to wrap.</p>
<div style="border: 1px solid; background: #102030">boxed</div>
<p>中文 👍🏽 e&#x301;</p>"#;

#[test]
fn text_borders_and_wide_graphemes_paint_at_snapshot_cells() {
    let snapshot = snapshot(PAGE, 30);
    let state = HtmlViewState::default();
    let options = HtmlViewOptions::new("page");
    let painted = paint(&HtmlView::new(&snapshot, &state, &options), 30, 14);
    let rows = painted.rows();
    assert_eq!(rows[0], "Title");
    assert!(
        rows.iter()
            .any(|row| row.starts_with("┌") && row.ends_with("┐")),
        "{rows:#?}"
    );
    assert!(
        rows.iter()
            .any(|row| row == "│boxed                       │"),
        "{rows:#?}"
    );
    let wide_row = rows
        .iter()
        .position(|row| row.contains("中文"))
        .expect("CJK row");
    assert_eq!(rows[wide_row], "中文 👍🏽 e\u{301}");
    // A wide grapheme occupies its cell and a continuation cell.
    let y = u16::try_from(wide_row).unwrap();
    assert_eq!(painted.cell(0, y).symbol, "中");
    assert_eq!(painted.cell(1, y).symbol, "");
    // Combining marks stay with their base in one cell.
    assert_eq!(painted.cell(8, y).symbol, "e\u{301}");
}

#[test]
fn styled_spans_keep_their_attributes_and_links_carry_hyperlinks() {
    let snapshot = snapshot(PAGE, 30);
    let state = HtmlViewState::default();
    let options = HtmlViewOptions::new("page");
    let painted = paint(&HtmlView::new(&snapshot, &state, &options), 30, 14);
    let rows = painted.rows();
    let bold_row = rows.iter().position(|row| row.contains("bold")).unwrap();
    let bold_col = rows[bold_row].find("bold").unwrap();
    let cell = painted.cell(
        u16::try_from(bold_col).unwrap(),
        u16::try_from(bold_row).unwrap(),
    );
    assert!(cell.style.modifiers.contains(Modifier::BOLD));
    let link = &snapshot.links[0];
    let rect = link.rects[0];
    let cell = painted.cell(
        u16::try_from(rect.col).unwrap(),
        u16::try_from(rect.row).unwrap(),
    );
    assert!(cell.style.modifiers.contains(Modifier::UNDERLINE));
    assert!(cell.style.link.is_some());
    let boxed_row = rows.iter().position(|row| row.contains("boxed")).unwrap();
    let cell = painted.cell(3, u16::try_from(boxed_row).unwrap());
    assert_eq!(cell.style.bg, Some(Color::Rgb(0x10, 0x20, 0x30)));
}

#[test]
fn zero_and_tiny_areas_paint_safely_inside_their_bounds() {
    let options = HtmlViewOptions::new("page");
    let state = HtmlViewState::default();
    for cols in [0u16, 1, 2, 3, 5] {
        let snapshot = snapshot(PAGE, cols);
        for (width, height) in [(0, 0), (0, 5), (5, 0), (1, 1), (cols, 3)] {
            let painted = paint(&HtmlView::new(&snapshot, &state, &options), width, height);
            let area = Rect::new(0, 0, width, height);
            for hit in &painted.hits {
                assert_eq!(hit.area.intersection(area), hit.area, "{hit:?}");
            }
            if width == 0 || height == 0 {
                assert!(painted.hits.is_empty());
            }
        }
    }
}

#[test]
fn oversized_content_is_clipped_to_the_view() {
    let source = format!(
        "<pre>{}</pre><div style=\"border: 1px solid\">{}</div>",
        "x".repeat(200),
        "中".repeat(50)
    );
    let snapshot = snapshot(&source, 9);
    let state = HtmlViewState::default();
    let options = HtmlViewOptions::new("page");
    let painted = paint(&HtmlView::new(&snapshot, &state, &options), 9, 12);
    for row in painted.rows() {
        assert!(bmux_cell_geometry::display_width(&row) <= 9, "{row:?}");
    }
}

#[test]
fn scrolling_paints_only_visible_rows_and_registers_only_visible_interaction() {
    let mut source = String::new();
    for index in 0..300 {
        source.push_str(&format!(
            "<p><a href=\"#p{index}\">paragraph {index}</a></p>"
        ));
    }
    let snapshot = snapshot(&source, 30);
    assert!(snapshot.rows > 500);
    let mut state = HtmlViewState::default();
    state.scroll_by(&snapshot, 10, 400);
    let options = HtmlViewOptions {
        selection: Some(SelectionOptions {
            scope: "page-selection".into(),
            parent: None,
            revision: 1,
        }),
        ..HtmlViewOptions::new("page")
    };
    let view = HtmlView::new(&snapshot, &state, &options);
    let painted = paint(&view, 30, 10);
    let rows = painted.rows();
    assert_eq!(rows[0], "paragraph 200");
    assert_eq!(rows[2], "paragraph 201");
    // Interaction exists only for what is on screen, and resolves to the
    // links painted there.
    let links: Vec<_> = painted
        .hits
        .iter()
        .filter_map(|hit| match HtmlView::resolve_hit("page", &hit.id) {
            Some(ViewHit::Link(link)) => Some((hit.area, link)),
            _ => None,
        })
        .collect();
    let distinct: std::collections::BTreeSet<u32> = links.iter().map(|(_, link)| *link).collect();
    assert_eq!(distinct.len(), 5);
    for (area, link) in links {
        let href = &snapshot.links[link as usize].href;
        let label = painted.rows()[usize::from(area.y)].clone();
        assert!(href.ends_with(&format!("#p{}", label.trim_start_matches("paragraph "))));
    }
    assert_eq!(painted.selection_scopes, 1);
    assert_eq!(painted.selection_text.len(), "paragraph 200".len() * 5);
    // Scrolling clamps to the document.
    state.scroll_by(&snapshot, 10, i64::MAX / 2);
    assert_eq!(state.scroll_row, snapshot.rows - 10);
    state.scroll_by(&snapshot, 10, i64::MIN / 2);
    assert_eq!(state.scroll_row, 0);
    // Scroll requests the document leaves to the view.
    let request = |delta_rows, granularity| ScrollRequest {
        delta_cols: 0,
        delta_rows,
        granularity,
    };
    state.scroll_request(&snapshot, 10, request(3, ScrollGranularity::Line));
    assert_eq!(state.scroll_row, 3);
    state.scroll_request(&snapshot, 10, request(1, ScrollGranularity::Page));
    assert_eq!(state.scroll_row, 11);
    state.scroll_request(&snapshot, 10, request(1, ScrollGranularity::Document));
    assert_eq!(state.scroll_row, snapshot.rows - 10);
    state.scroll_request(&snapshot, 10, request(-1, ScrollGranularity::Document));
    assert_eq!(state.scroll_row, 0);
}

#[test]
fn clipping_selection_and_hit_regions_agree() {
    let snapshot = snapshot(PAGE, 30);
    let state = HtmlViewState::default();
    let options = HtmlViewOptions {
        selection: Some(SelectionOptions {
            scope: "s".into(),
            parent: None,
            revision: 0,
        }),
        ..HtmlViewOptions::new("page")
    };
    let view = HtmlView::new(&snapshot, &state, &options);
    let link = snapshot.links[0].rects[0];
    // Clip so the link's row is the last visible one and part of its width is cut.
    let clip = LocalRect::new(
        0,
        0,
        u16::try_from(link.col + 3).unwrap(),
        u16::try_from(link.row + 1).unwrap(),
    );
    let painted = paint_in(&view, Size::new(30, 14), Some(clip));
    let clip_rect = Rect::new(0, 0, clip.width, clip.height);
    let rows = painted.rows();
    for (y, row) in rows.iter().enumerate() {
        if y >= usize::from(clip.height) {
            assert!(row.is_empty(), "row {y} painted outside the clip: {row:?}");
        } else {
            assert!(bmux_cell_geometry::display_width(row) <= usize::from(clip.width));
        }
    }
    for hit in &painted.hits {
        assert_eq!(hit.area.intersection(clip_rect), hit.area, "{hit:?}");
        if let Some(ViewHit::Link(_)) = HtmlView::resolve_hit("page", &hit.id) {
            // Every cell under a link region shows link text.
            for x in hit.area.x..hit.area.right() {
                let cell = painted.cell(x, hit.area.y);
                assert!(cell.style.modifiers.contains(Modifier::UNDERLINE), "{x}");
            }
        }
    }
    for (area, _) in &painted.selection_text {
        assert_eq!(area.intersection(clip_rect), *area);
    }
}

#[test]
fn resizing_relayouts_without_painting_past_the_new_width() {
    let document = HtmlEngine::simulator()
        .load(PAGE, None, PagePolicy::default())
        .unwrap();
    let state = HtmlViewState::default();
    let options = HtmlViewOptions::new("page");
    let mut heights = Vec::new();
    for cols in [40u16, 16, 8] {
        let snapshot = document.layout(Viewport::new(cols, 10));
        let painted = paint(&HtmlView::new(&snapshot, &state, &options), cols, 30);
        for row in painted.rows() {
            assert!(
                bmux_cell_geometry::display_width(&row) <= usize::from(cols),
                "{cols}: {row:?}"
            );
        }
        heights.push(snapshot.rows);
    }
    assert!(
        heights[0] < heights[1] && heights[1] < heights[2],
        "{heights:?}"
    );
}

#[test]
fn islands_show_text_without_graphics_and_images_with_them() {
    let source = r#"<p>before</p><figure><img src="data:,x" alt="Architecture" height="64"><figcaption>Figure 1</figcaption></figure><p>after</p>"#;
    let snapshot = snapshot(source, 30);
    let island = &snapshot.islands[0];
    let state = HtmlViewState::default();
    let text_only = HtmlViewOptions {
        fallback_hint: Some("o: open".into()),
        ..HtmlViewOptions::new("page")
    };
    let painted = paint(&HtmlView::new(&snapshot, &state, &text_only), 30, 12);
    let rows = painted.rows();
    let top = island.rect.row as usize;
    assert!(rows[top].starts_with("┌┄┄"), "{rows:#?}");
    assert!(rows[top + 1].contains("[Architecture]"), "{rows:#?}");
    assert!(rows[top + 2].contains("o: open"), "{rows:#?}");
    assert!(painted.images.is_empty());

    let requests = HtmlView::visible_islands(&snapshot, &state, 12, CellPixels::new(10, 20));
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].pixels,
        PixelSize::new(island.rect.width * 10, island.rect.height * 20)
    );
    let mut rasters = BTreeMap::new();
    rasters.insert(
        island.id,
        RasterImage {
            size: PixelSize::new(1, 1),
            rgba: vec![255, 0, 0, 255].into(),
        },
    );
    let graphics = HtmlViewOptions {
        graphics: true,
        ..HtmlViewOptions::new("page")
    };
    // Scroll so the island is cut at the top: the destination is the visible
    // part and the allocation keeps its true origin above the view.
    let scrolled = HtmlViewState {
        scroll_row: island.rect.row + 1,
        focus: None,
    };
    let painted = paint(
        &HtmlView::new(&snapshot, &scrolled, &graphics).with_rasters(&rasters),
        30,
        12,
    );
    let [ImageContribution::Present(placement)] = painted.images.as_slice() else {
        panic!("{:?}", painted.images);
    };
    assert_eq!(
        placement.destination,
        Rect::new(
            0,
            0,
            u16::try_from(island.rect.width).unwrap(),
            u16::try_from(island.rect.height - 1).unwrap()
        )
    );
    assert_eq!(placement.allocation.unwrap().y, -1);
    assert_eq!(
        placement.key.as_str(),
        format!("page:island:{}", island.id.0)
    );
}

/// An island crossing a band boundary (the snapshot indexes rows in bands of 32) is placed
/// once over all of its visible rows, not once per band with only the last band's slice left.
#[test]
fn an_island_spanning_bands_is_one_whole_placement() {
    let filler = "<p>line</p>".repeat(14);
    let source = format!(
        r#"{filler}<img src="data:,x" alt="Diagram" width="160" height="320"><p>after</p>"#
    );
    let snapshot = snapshot(&source, 30);
    let island = &snapshot.islands[0];
    assert!(
        island.rect.row < 32 && island.rect.bottom() > 32,
        "the island straddles the first band boundary: {:?}",
        island.rect
    );
    let mut rasters = BTreeMap::new();
    rasters.insert(
        island.id,
        RasterImage {
            size: PixelSize::new(1, 2),
            rgba: vec![255; 8].into(),
        },
    );
    let graphics = HtmlViewOptions {
        graphics: true,
        ..HtmlViewOptions::new("page")
    };
    let height = u16::try_from(snapshot.rows).unwrap();
    for scroll_row in [0, island.rect.row + 3] {
        let state = HtmlViewState {
            scroll_row,
            focus: None,
        };
        let painted = paint(
            &HtmlView::new(&snapshot, &state, &graphics).with_rasters(&rasters),
            30,
            height,
        );
        let [ImageContribution::Present(placement)] = painted.images.as_slice() else {
            panic!("one placement per island: {:?}", painted.images);
        };
        let top = i32::try_from(island.rect.row).unwrap() - i32::try_from(scroll_row).unwrap();
        let allocation = placement.allocation.unwrap();
        assert_eq!(allocation.y, top);
        assert_eq!(u32::from(allocation.height), island.rect.height);
        let shown_top = u16::try_from(top.max(0)).unwrap();
        let shown_rows = island.rect.bottom() - island.rect.row.max(scroll_row);
        assert_eq!(
            placement.destination,
            Rect::new(
                u16::try_from(island.rect.col).unwrap(),
                shown_top,
                u16::try_from(island.rect.width).unwrap(),
                u16::try_from(shown_rows).unwrap()
            ),
            "the destination is every visible row of the island"
        );
        assert_eq!(placement.clip, placement.destination);
    }
}

#[test]
fn focus_moves_in_tab_order_scrolls_into_view_and_highlights() {
    let mut source = String::from("<p><a href=\"/a\">first</a></p>");
    for _ in 0..40 {
        source.push_str("<p>filler</p>");
    }
    source.push_str("<p><a href=\"/b\">second</a></p>");
    let snapshot = snapshot(&source, 20);
    let mut state = HtmlViewState::default();
    let first = state.focus_next(&snapshot, 10, false).unwrap();
    assert_eq!(state.scroll_row, 0);
    let second = state.focus_next(&snapshot, 10, false).unwrap();
    assert_ne!(first, second);
    assert!(state.scroll_row > 0);
    let options = HtmlViewOptions::new("page");
    let painted = paint(&HtmlView::new(&snapshot, &state, &options), 20, 10);
    let rows = painted.rows();
    let y = rows.iter().position(|row| row == "second").unwrap();
    assert!(
        painted
            .cell(0, u16::try_from(y).unwrap())
            .style
            .modifiers
            .contains(Modifier::REVERSED)
    );
    assert!(painted.hits.iter().any(|hit| hit.focusable
        && HtmlView::resolve_hit("page", &hit.id) == Some(ViewHit::Focus(second))));
    assert_eq!(state.focus_next(&snapshot, 10, false), Some(first));
    assert_eq!(state.focus_next(&snapshot, 10, true), Some(second));
    assert_eq!(
        state.document_point(Point::new(2, 3)).row,
        state.scroll_row + 3
    );
}

#[test]
fn error_snapshots_paint_their_message() {
    let snapshot = LayoutSnapshot::from_error(HtmlError::new(ErrorKind::Crashed, "boom"));
    let state = HtmlViewState::default();
    let options = HtmlViewOptions::new("page");
    let painted = paint(&HtmlView::new(&snapshot, &state, &options), 40, 3);
    assert_eq!(painted.rows()[0], "page failed: boom");
    let painted = paint(&HtmlView::new(&snapshot, &state, &options), 8, 3);
    assert_eq!(painted.rows()[0], "page fa…");
}

#[test]
fn author_colors_can_yield_to_the_theme() {
    let snapshot = snapshot(PAGE, 30);
    let state = HtmlViewState::default();
    let options = HtmlViewOptions {
        colors: bmux_html_view::PageColors::Theme,
        ..HtmlViewOptions::new("page")
    };
    let painted = paint(&HtmlView::new(&snapshot, &state, &options), 30, 14);
    let row = painted
        .rows()
        .iter()
        .position(|row| row.contains("boxed"))
        .unwrap();
    assert_ne!(
        painted.cell(3, u16::try_from(row).unwrap()).style.bg,
        Some(Color::Rgb(0x10, 0x20, 0x30))
    );
    let _ = CellRect::default();
}

#[test]
fn terminal_mouse_input_maps_to_document_pointer_input() {
    use bmux_html::models::{InputEvent, PointerAction, PointerButton};
    use bmux_tui::event::{MouseButton, MouseEvent, MouseEventKind};
    let point = CellPoint::new(4, 7);
    let of = |kind| bmux_html_view::pointer_input(&MouseEvent::new(kind, Point::new(9, 9)), point);
    let action = |event: Option<InputEvent>| match event {
        Some(InputEvent::Pointer {
            action,
            point: at,
            button,
            ..
        }) => {
            assert_eq!(at, point);
            Some((action, button))
        }
        _ => None,
    };
    assert_eq!(
        action(of(MouseEventKind::Down(MouseButton::Left))),
        Some((PointerAction::Down, PointerButton::Primary))
    );
    assert_eq!(
        action(of(MouseEventKind::Drag(MouseButton::Left))),
        Some((PointerAction::Move, PointerButton::Primary))
    );
    assert_eq!(
        action(of(MouseEventKind::Up(MouseButton::Right))),
        Some((PointerAction::Up, PointerButton::Secondary))
    );
    assert_eq!(
        action(of(MouseEventKind::Move)),
        Some((PointerAction::Move, PointerButton::Primary))
    );
    assert!(matches!(
        of(MouseEventKind::ScrollDown),
        Some(InputEvent::Wheel { delta_rows, delta_cols: 0, .. }) if delta_rows == bmux_html_view::WHEEL_ROWS
    ));
    assert!(matches!(
        of(MouseEventKind::ScrollUp),
        Some(InputEvent::Wheel { delta_rows, .. }) if delta_rows < 0
    ));
}

#[test]
fn translucent_page_colors_blend_with_the_base_background() {
    let mut snapshot = (*snapshot("<p>tinted</p>", 20)).clone();
    snapshot.boxes.push(bmux_html::models::LayoutBox {
        node: bmux_html::models::NodeId(1),
        rect: CellRect::new(10, 0, 4, 1),
        style: bmux_html::models::ComputedStyle {
            background: Some(bmux_html::models::Rgba::new(0xff, 0x00, 0x00, 0x33)),
            ..Default::default()
        },
        clip: None,
    });
    bmux_html::snapshot::index_bands(&mut snapshot, 32);
    let state = HtmlViewState::default();
    let mut options = HtmlViewOptions::new("page");
    options.base = bmux_tui::style::Style::new().bg(Color::Rgb(0x00, 0x00, 0x00));
    let painted = paint(&HtmlView::new(&snapshot, &state, &options), 20, 4);
    // A fifth of red over black.
    assert_eq!(
        painted.cell(11, 0).style.bg,
        Some(Color::Rgb(0x33, 0x00, 0x00))
    );
    // Over an unknown background a faint tint is left out.
    let options = HtmlViewOptions::new("page");
    let painted = paint(&HtmlView::new(&snapshot, &state, &options), 20, 4);
    assert_ne!(
        painted.cell(11, 0).style.bg,
        Some(Color::Rgb(0xff, 0x00, 0x00))
    );
}
