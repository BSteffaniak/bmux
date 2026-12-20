//! Unit tests of the plane's drawing: blends, label occupancy, zones, framing, write-back and
//! hit regions. Parity with bdag is checked by `tests/plane_drawing_parity.rs`.

use std::collections::BTreeMap;

use bmux_tui::buffer::Buffer;
use bmux_tui::frame::Frame;
use bmux_tui::geometry::Rect;
use bmux_tui::hit::HitRole;
use bmux_tui::paint::PaintCx;
use bmux_tui::style::{Color, Modifier, Style};
use bmux_tui::text::{Line, Span};

use super::{
    CardInterior, Claim, Connector, ConnectorFlow, ConnectorInk, ExpandedItem, ItemBounds,
    ItemEmphasis, ItemId, ItemRole, LiftedItem, Occupancy, Plane, PlaneCamera, PlaneController,
    PlaneCues, PlaneIndex, PlaneInputContext, PlaneItem, PlaneItems, PlaneOptions, PlaneState,
    PlaneStyles, WorldBounds, WorldRect, Zone, blend, tint,
};
use crate::theme::ComponentTheme;

fn grid(n: u32) -> BTreeMap<ItemId, PlaneItem<'static>> {
    (0..n)
        .map(|i| {
            let id = ItemId(u64::from(i));
            let rect = WorldRect::new(f64::from(i % 4) * 44.0, f64::from(i / 4) * 7.0, 30.0, 4.0);
            (id, PlaneItem::new(id, rect, format!("item_{i}")))
        })
        .collect()
}

fn index_of(items: &BTreeMap<ItemId, PlaneItem<'_>>) -> PlaneIndex {
    PlaneIndex::from_items(items.values().map(|item| (item.id, item.rect)))
}

/// Paint `plane` into a fresh buffer of `area`; returns the buffer and the hit regions.
fn paint<S: PlaneItems + ?Sized>(
    plane: &Plane<'_, S>,
    state: &mut PlaneState,
    area: Rect,
) -> (Buffer, Vec<(String, Rect, HitRole)>) {
    let mut buffer = Buffer::empty(area);
    let hits = {
        let mut frame = Frame::new(&mut buffer);
        plane.paint(&mut PaintCx::new(&mut frame), state, area);
        frame
            .hits()
            .regions()
            .iter()
            .map(|r| (r.id.as_str().to_owned(), r.area, r.role))
            .collect()
    };
    (buffer, hits)
}

fn row(buffer: &Buffer, y: u16) -> String {
    let area = buffer.area();
    (area.x..area.right())
        .filter_map(|x| buffer.get(bmux_tui::geometry::Point::new(x, y)))
        .map(|cell| cell.symbol.as_str().to_owned())
        .collect()
}

#[test]
fn blends_are_exact_for_rgb_and_keep_the_first_colour_otherwise() {
    assert_eq!(
        blend(Color::Rgb(0, 0, 0), Color::Rgb(255, 100, 10), 0.5),
        Color::Rgb(128, 50, 5)
    );
    assert_eq!(blend(Color::Cyan, Color::Rgb(0, 0, 0), 0.0), Color::Cyan);
    assert_eq!(
        blend(Color::Default, Color::Rgb(9, 9, 9), 0.5),
        Color::Default
    );
    assert_eq!(
        blend(Color::Rgb(9, 9, 9), Color::Default, 0.5),
        Color::Rgb(9, 9, 9)
    );
    // Palette colours blend through their approximate values.
    assert!(matches!(
        blend(Color::Black, Color::White, 0.5),
        Color::Rgb(..)
    ));
}

#[test]
fn occupancy_claims_respect_what_they_may_cover_and_keep_a_margin() {
    let mut grid = Occupancy::new(Rect::new(10, 5, 20, 3));
    grid.block(12.5, 5.0, 14.2, 6.0);
    // Cells 2..5 of row 0 hold an item.
    assert!(!grid.is_free(2, 0) || !grid.is_free(4, 0));
    assert!(!grid.claim(0, 0, 3, Claim::Free));
    assert!(grid.claim(0, 0, 3, Claim::OverItems));
    // The label and its margin are taken; another label may not overlap them.
    assert!(!grid.claim(3, 0, 2, Claim::OverItems));
    assert!(grid.claim(3, 0, 2, Claim::Force));
    // Off the area.
    assert!(!grid.claim(18, 1, 3, Claim::Force));
    assert!(!grid.claim(-1, 1, 1, Claim::Force));
    assert!(!grid.claim(0, 3, 1, Claim::Force));
    assert!(grid.claim(17, 1, 3, Claim::Free));
}

#[test]
fn a_zones_main_span_is_the_last_longest_across_the_flow() {
    let zone = Zone::new(
        0,
        0,
        "z",
        vec![
            WorldBounds::new(0.0, 0.0, 10.0, 8.0),
            WorldBounds::new(20.0, 0.0, 40.0, 8.0),
            WorldBounds::new(50.0, 0.0, 55.0, 3.0),
        ],
        3,
    );
    assert_eq!(zone.main_span(ConnectorFlow::LeftToRight).min_x, 20.0);
    assert_eq!(zone.main_span(ConnectorFlow::TopToBottom).min_x, 20.0);
    assert_eq!(
        Zone::new(0, 0, "", Vec::new(), 0).main_span(ConnectorFlow::LeftToRight),
        WorldBounds::default()
    );
}

#[test]
fn zone_bands_bridge_neighbouring_spans_along_either_flow() {
    let items = BTreeMap::new();
    let index = PlaneIndex::default();
    let styles = PlaneStyles::from(ComponentTheme::opaque_dark());
    let area = Rect::new(0, 0, 30, 30);
    for flow in [
        ConnectorFlow::LeftToRight,
        ConnectorFlow::TopToBottom,
        ConnectorFlow::RightToLeft,
        ConnectorFlow::BottomToTop,
    ] {
        let (a, b) = if flow.is_horizontal() {
            (
                WorldBounds::new(2.0, 10.0, 8.0, 20.0),
                WorldBounds::new(20.0, 12.0, 26.0, 18.0),
            )
        } else {
            (
                WorldBounds::new(10.0, 2.0, 20.0, 8.0),
                WorldBounds::new(12.0, 20.0, 18.0, 26.0),
            )
        };
        // Spans are in flow order: against the axis, the far one first.
        let spans = if flow.is_reversed() {
            vec![b, a]
        } else {
            vec![a, b]
        };
        let zones = [
            Zone::new(0, 0, "a", spans, 2),
            Zone::new(0, 1, "b", vec![WorldBounds::new(0.0, 0.0, 1.0, 1.0)], 1),
        ];
        let mut state = PlaneState::default();
        state.set_viewport(area);
        state.set_camera(PlaneCamera::new(15.0, 15.0, 1.0));
        let options = PlaneOptions {
            flow,
            overview: None,
            zoom_control: None,
            ..PlaneOptions::DEFAULT
        };
        let plane = Plane::new(&items, &index, styles)
            .zones(&zones)
            .options(options);
        let (buffer, _) = paint(&plane, &mut state, area);
        // The gap between the spans is filled at the middle of their common extent.
        let at = |x: u16, y: u16| {
            buffer
                .get(bmux_tui::geometry::Point::new(x, y))
                .and_then(|cell| cell.style.bg)
        };
        assert!(at(14, 15).is_some(), "{flow:?}: the bridge is drawn");
        assert_eq!(at(28, 28), None, "{flow:?}: outside every band");
    }
}

#[test]
fn a_zone_with_its_own_flow_bridges_along_it() {
    // A plane flowing left to right, with a zone whose spans are rows (top to bottom): it
    // bridges between its rows only when it says it flows that way.
    let items = BTreeMap::new();
    let index = PlaneIndex::default();
    let styles = PlaneStyles::from(ComponentTheme::opaque_dark());
    let area = Rect::new(0, 0, 30, 30);
    let spans = vec![
        WorldBounds::new(10.0, 2.0, 20.0, 8.0),
        WorldBounds::new(12.0, 20.0, 18.0, 26.0),
    ];
    for (flow, bridged) in [
        (None, false),
        (Some(ConnectorFlow::TopToBottom), true),
        (Some(ConnectorFlow::BottomToTop), false),
    ] {
        let zones = [
            Zone::new(0, 0, "a", spans.clone(), 2).flowing(flow),
            Zone::new(0, 1, "b", vec![WorldBounds::new(0.0, 0.0, 1.0, 1.0)], 1),
        ];
        let mut state = PlaneState::default();
        state.set_viewport(area);
        state.set_camera(PlaneCamera::new(15.0, 15.0, 1.0));
        let options = PlaneOptions {
            overview: None,
            zoom_control: None,
            ..PlaneOptions::DEFAULT
        };
        let plane = Plane::new(&items, &index, styles)
            .zones(&zones)
            .options(options);
        let (buffer, _) = paint(&plane, &mut state, area);
        let bridge = buffer
            .get(bmux_tui::geometry::Point::new(15, 14))
            .and_then(|cell| cell.style.bg);
        // Bottom to top, these spans are listed against their flow order: no bridge.
        assert_eq!(bridge.is_some(), bridged, "{flow:?}");
    }
}
#[test]
fn frame_initial_frames_the_bounds_then_glides_to_a_focus_when_far_out() {
    let bounds = WorldBounds::new(0.0, 0.0, 4000.0, 400.0);
    let focus = WorldRect::new(1000.0, 100.0, 30.0, 4.0);
    let mut state = PlaneState::default();
    state.set_viewport(Rect::new(0, 0, 100, 40));
    state.frame_initial(bounds, Some(&focus), &super::InitialFraming::DEFAULT);
    let mut expected = PlaneState::default();
    expected.set_viewport(Rect::new(0, 0, 100, 40));
    expected.frame(bounds);
    expected.settle();
    assert_eq!(state.camera(), expected.camera());
    expected.focus(&focus, Some(0.9));
    assert_eq!(state.target(), expected.target());
    // A plane that reads at its fitting zoom stays framed.
    let mut near = PlaneState::default();
    near.set_viewport(Rect::new(0, 0, 100, 40));
    near.frame_initial(
        WorldBounds::new(0.0, 0.0, 60.0, 20.0),
        Some(&focus),
        &super::InitialFraming::DEFAULT,
    );
    assert_eq!(near.camera(), near.target());
}

#[test]
fn paint_writes_back_the_viewport_and_frames_or_keeps_items_in_view() {
    let items = grid(40);
    let index = index_of(&items);
    let styles = PlaneStyles::from(ComponentTheme::opaque_dark());
    let mut state = PlaneState::default();
    let area = Rect::new(2, 1, 60, 20);
    let first = Plane::new(&items, &index, styles).frame_initially(None);
    let (_, _) = paint(&first, &mut state, Rect::new(0, 0, 62, 21));
    assert_eq!(state.viewport(), Rect::new(0, 0, 62, 21));
    // Keep item 0 in view when the viewport shrinks: it was visible, so the camera reveals it.
    state.set_camera(PlaneCamera::new(15.0, 2.0, 1.0));
    let plane = Plane::new(&items, &index, styles).keep_in_view(Some(ItemId(0)));
    let mut buffer = Buffer::empty(Rect::new(0, 0, 62, 21));
    let painted = {
        let mut frame = Frame::new(&mut buffer);
        plane.paint(&mut PaintCx::new(&mut frame), &mut state, area)
    };
    assert!(!painted.framed);
    assert_eq!(state.viewport(), area);
    assert!(state.visible(&index).contains(&ItemId(0)));
}

#[test]
fn items_register_action_hits_except_while_dragging() {
    let mut items = grid(4);
    if let Some(item) = items.get_mut(&ItemId(1)) {
        item.emphasis = ItemEmphasis::new(ItemRole::Selected);
    }
    let index = index_of(&items);
    let styles = PlaneStyles::from(ComponentTheme::opaque_dark());
    let area = Rect::new(0, 0, 200, 12);
    let mut state = PlaneState::default();
    state.set_viewport(area);
    state.set_camera(PlaneCamera::new(80.0, 2.0, 1.0));
    let plane = Plane::new(&items, &index, styles).hit_prefix("p");
    let (_, hits) = paint(&plane, &mut state, area);
    assert_eq!(hits[0].0, "p.canvas");
    assert_eq!(hits[0].2, HitRole::DragHandle);
    let actions: Vec<&str> = hits
        .iter()
        .filter(|h| h.2 == HitRole::Action)
        .map(|h| h.0.as_str())
        .collect();
    // Painted least important first: the selection last.
    assert_eq!(actions, ["p.item.0", "p.item.2", "p.item.3", "p.item.1"]);
    let dragged = Plane::new(&items, &index, styles)
        .dragging(true)
        .grabbing(true);
    let (_, hits) = paint(&dragged, &mut state, area);
    assert_eq!(hits.len(), 1);
}

/// Items with card interiors, one of them unknown to the caller.
struct Cards(BTreeMap<ItemId, PlaneItem<'static>>);

impl PlaneItems for Cards {
    fn item(&self, id: ItemId) -> Option<PlaneItem<'_>> {
        (id != ItemId(3))
            .then(|| self.0.get(&id).cloned())
            .flatten()
    }

    fn card_lines(&self, id: ItemId, interior: &CardInterior) -> Vec<Line> {
        (0..10)
            .map(|r| {
                Line::from_spans(vec![Span::raw(format!(
                    "{}:{r} w{} rows{}",
                    id.0, interior.width, interior.rows
                ))])
            })
            .collect()
    }
}

#[test]
fn cards_draw_as_many_interior_lines_as_fit_and_unknown_items_are_skipped() {
    let cards = Cards(grid(4));
    let index = index_of(&cards.0);
    let styles = PlaneStyles::from(ComponentTheme::opaque_dark());
    let area = Rect::new(0, 0, 200, 8);
    let mut state = PlaneState::default();
    state.set_viewport(area);
    state.set_camera(PlaneCamera::new(80.0, 2.0, 1.0));
    let options = PlaneOptions {
        overview: None,
        zoom_control: None,
        ..PlaneOptions::DEFAULT
    };
    let plane = Plane::new(&cards, &index, styles).options(options);
    let (buffer, hits) = paint(&plane, &mut state, area);
    // A 30 × 4 card: two interior rows of 25 columns.
    // The card's top border is on row 2.
    let top = row(&buffer, 3);
    assert!(top.contains("0:0 w25 rows2"), "{top}");
    assert!(row(&buffer, 4).contains("0:1 w25"));
    assert!(!row(&buffer, 5).contains("0:2"));
    // Item 3 is indexed but unknown: not drawn, no hit region.
    assert!(!hits.iter().any(|h| h.0 == "plane.item.3"));
    assert!(!top.contains("3:0"));
}

#[test]
fn styles_from_a_theme_fill_the_palette() {
    let styles = PlaneStyles::from(ComponentTheme::opaque_dark());
    let palette = styles.palette;
    assert_eq!(palette.canvas, Color::Black);
    assert_eq!(palette.surface, Color::Rgb(24, 24, 27));
    assert_eq!(palette.zone_hue(0), palette.zone_hue(6));
    assert_eq!(palette.fade(Color::Cyan, false), Color::Cyan);
    assert!(matches!(palette.fade(Color::Cyan, true), Color::Rgb(..)));
}

#[test]
fn tints_report_blends_that_cannot_happen() {
    assert_eq!(tint(Color::Default, Color::Cyan, 0.5), None);
    assert_eq!(tint(Color::Cyan, Color::Default, 0.5), None);
    assert_eq!(tint(Color::Default, Color::Cyan, 0.0), Some(Color::Default));
    assert_eq!(
        tint(Color::Rgb(0, 0, 0), Color::Rgb(255, 100, 10), 0.5),
        Some(Color::Rgb(128, 50, 5))
    );
}

#[test]
fn styles_from_a_terminal_default_theme_keep_its_modifiers_as_cues() {
    let palette = PlaneStyles::from(ComponentTheme::terminal_default()).palette;
    assert_eq!(palette.canvas, Color::Default);
    assert_eq!(palette.cues.muted, Modifier::DIM);
    assert_eq!(palette.cues.border, Modifier::DIM);
    assert_eq!(palette.cues.faded, PlaneCues::DEFAULT.faded);
    // Fading cannot blend toward a default canvas: the faded cue shows it instead.
    let style = Style::new().fg(Color::Cyan).bg(Color::Default);
    assert_eq!(palette.fade_style(style, false), style);
    assert_eq!(
        palette.fade_style(style, true),
        style.add_modifier(Modifier::DIM)
    );
    // An opaque theme blends and adds nothing, and has no muted or border cues.
    let opaque = PlaneStyles::from(ComponentTheme::opaque_dark()).palette;
    assert_eq!(opaque.cues.muted, Modifier::EMPTY);
    assert_eq!(opaque.cues.border, Modifier::EMPTY);
    let faded = opaque.fade_style(Style::new().fg(Color::Cyan).bg(Color::Black), true);
    assert_eq!(faded.modifiers, Modifier::EMPTY);
    assert_eq!(faded.fg, Some(opaque.fade(Color::Cyan, true)));
    assert_eq!(faded.bg, Some(opaque.fade(Color::Black, true)));
}

/// The style of the cell at screen `(x, y)`.
fn style_at(buffer: &Buffer, x: f64, y: f64) -> Style {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    // Test coordinates are small and on the buffer.
    let point = bmux_tui::geometry::Point::new(x.floor() as u16, y.floor() as u16);
    buffer.get(point).map(|cell| cell.style).unwrap_or_default()
}

/// Items 0..4 in a row: other, selected, faded other, hovered.
fn emphasised_row() -> BTreeMap<ItemId, PlaneItem<'static>> {
    let mut items = grid(8);
    let set = |items: &mut BTreeMap<ItemId, PlaneItem<'static>>, id: u64, e: ItemEmphasis| {
        if let Some(item) = items.get_mut(&ItemId(id)) {
            item.emphasis = e;
            item.tone = Color::Green;
        }
    };
    set(&mut items, 0, ItemEmphasis::new(ItemRole::Other));
    set(&mut items, 1, ItemEmphasis::new(ItemRole::Selected));
    set(
        &mut items,
        2,
        ItemEmphasis {
            faded: true,
            ..ItemEmphasis::new(ItemRole::Other)
        },
    );
    set(&mut items, 3, ItemEmphasis::new(ItemRole::Hovered));
    set(&mut items, 4, ItemEmphasis::new(ItemRole::Marked));
    set(&mut items, 5, ItemEmphasis::new(ItemRole::Upstream));
    set(&mut items, 6, ItemEmphasis::new(ItemRole::Downstream));
    items
}

/// Paint `items` at `zoom` centred on the grid under `theme`, without controls.
fn paint_themed(
    items: &BTreeMap<ItemId, PlaneItem<'static>>,
    theme: &ComponentTheme,
    zoom: f64,
) -> (Buffer, PlaneState) {
    let index = index_of(items);
    let area = Rect::new(0, 0, 200, 20);
    let mut state = PlaneState::default();
    state.set_viewport(area);
    state.set_camera(PlaneCamera::new(80.0, 5.0, zoom));
    let options = PlaneOptions {
        overview: None,
        zoom_control: None,
        ..PlaneOptions::DEFAULT
    };
    let plane = Plane::new(items, &index, PlaneStyles::from(*theme)).options(options);
    let (buffer, _) = paint(&plane, &mut state, area);
    (buffer, state)
}

#[test]
fn cards_keep_their_cues_on_a_terminal_default_canvas() {
    let items = emphasised_row();
    let (buffer, state) = paint_themed(&items, &ComponentTheme::terminal_default(), 1.0);
    // The top-left corner and the stripe of item `i`'s card.
    let corner = |i: u64| {
        let r = items[&ItemId(i)].rect;
        let (x, y) = state.to_screen(r.x, r.y);
        style_at(&buffer, x + 0.5, y + 0.5)
    };
    let stripe = |i: u64| {
        let r = items[&ItemId(i)].rect;
        let (x, y) = state.to_screen(r.x, r.y);
        style_at(&buffer, x + 1.5, y + 1.5)
    };
    // An ordinary border is dim, like the theme's border.
    assert_eq!(corner(0).modifiers, Modifier::DIM);
    assert!(stripe(0).modifiers.is_empty());
    // The selection's background cannot be tinted: its border is bold.
    assert!(corner(1).modifiers.contains(Modifier::BOLD));
    // Hovered emphasis is bold too.
    assert!(corner(3).modifiers.contains(Modifier::BOLD));
    // A faded card's stripe is dim, unlike an ordinary one.
    assert_eq!(stripe(2).fg, Some(Color::Green));
    assert!(stripe(2).modifiers.contains(Modifier::DIM));
    // Under an opaque theme the same scene uses colours alone.
    let (opaque, state) = paint_themed(&items, &ComponentTheme::opaque_dark(), 1.0);
    for i in 0..4 {
        let r = items[&ItemId(i)].rect;
        let (x, y) = state.to_screen(r.x, r.y);
        assert!(
            style_at(&opaque, x + 0.5, y + 0.5).modifiers.is_empty(),
            "item {i}"
        );
        assert!(
            style_at(&opaque, x + 1.5, y + 1.5).modifiers.is_empty(),
            "item {i}"
        );
    }
}

#[test]
fn pills_keep_their_cues_on_a_terminal_default_canvas() {
    let items = emphasised_row();
    let palette = PlaneStyles::from(ComponentTheme::terminal_default()).palette;
    let (buffer, state) = paint_themed(&items, &ComponentTheme::terminal_default(), 0.4);
    // The first cell of item `i`'s name.
    let name = |i: u64| {
        let r = items[&ItemId(i)].rect;
        let (x, y) = state.to_screen(r.x, r.y + r.height / 2.0);
        style_at(&buffer, x + 0.5 + 1.0, y)
    };
    assert!(name(0).modifiers.is_empty());
    assert_eq!(name(0).fg, Some(palette.text));
    // A faded name is dim.
    assert!(name(2).modifiers.contains(Modifier::DIM));
    // Untinted emphasis: bold names, upstream and downstream in their colours.
    assert!(name(3).modifiers.contains(Modifier::BOLD));
    assert!(name(4).modifiers.contains(Modifier::BOLD));
    assert_eq!(name(5).fg, Some(palette.upstream));
    assert_eq!(name(6).fg, Some(palette.downstream));
    assert_ne!(palette.upstream, palette.downstream);
    // The selected pill is drawn on the selection colour.
    assert_eq!(name(1).bg, Some(palette.selected));
}

#[test]
fn ordinary_point_labels_are_muted_with_the_themes_modifier() {
    let mut items = grid(4);
    for item in items.values_mut() {
        item.label = format!("p{}", item.id.0).into();
    }
    let (buffer, _) = paint_themed(&items, &ComponentTheme::terminal_default(), 0.1);
    let (x, y) = (0..20)
        .find_map(|y| {
            let text = row(&buffer, y);
            let at = text
                .chars()
                .collect::<Vec<_>>()
                .windows(2)
                .position(|w| w == ['p', '3'])?;
            Some((u16::try_from(at).ok()?, y))
        })
        .expect("the last item has room for its label");
    let label = style_at(&buffer, f64::from(x), f64::from(y));
    assert!(label.modifiers.contains(Modifier::DIM), "{label:?}");
    // Under an opaque theme the muted colour alone marks it.
    let (opaque, _) = paint_themed(&items, &ComponentTheme::opaque_dark(), 0.1);
    assert!(
        style_at(&opaque, f64::from(x), f64::from(y))
            .modifiers
            .is_empty()
    );
}

#[test]
fn zone_bands_are_a_stipple_where_the_canvas_cannot_be_tinted() {
    let items = BTreeMap::new();
    let index = PlaneIndex::default();
    let area = Rect::new(0, 0, 40, 30);
    let zones = [
        Zone::new(0, 0, "a", vec![WorldBounds::new(2.0, 2.0, 18.0, 28.0)], 2),
        Zone::new(0, 1, "b", vec![WorldBounds::new(22.0, 2.0, 38.0, 28.0)], 2),
        Zone::new(1, 0, "c", vec![WorldBounds::new(4.0, 4.0, 16.0, 12.0)], 1),
    ];
    let options = PlaneOptions {
        overview: None,
        zoom_control: None,
        ..PlaneOptions::DEFAULT
    };
    let dots = |theme: ComponentTheme| {
        let styles = PlaneStyles::from(theme);
        let mut state = PlaneState::default();
        state.set_viewport(area);
        state.set_camera(PlaneCamera::new(20.0, 15.0, 1.0));
        let plane = Plane::new(&items, &index, styles)
            .zones(&zones)
            .options(options);
        let (buffer, _) = paint(&plane, &mut state, area);
        let mut found: Vec<(u16, u16, Style)> = Vec::new();
        for y in 0..area.height {
            for x in 0..area.width {
                if let Some(cell) = buffer.get(bmux_tui::geometry::Point::new(x, y))
                    && cell.symbol.as_str() == "·"
                {
                    found.push((x, y, cell.style));
                }
            }
        }
        (found, styles.palette)
    };
    let (found, palette) = dots(ComponentTheme::terminal_default());
    // Both outer zones show, in their hues, with only a foreground (nothing drawn over a dot
    // inherits a modifier).
    for (outer, side) in [(0, 0..20), (1, 20..40)] {
        assert!(
            found
                .iter()
                .any(|(x, _, s)| side.contains(x) && s.fg == Some(palette.zone_hue(outer))),
            "outer zone {outer}"
        );
    }
    assert!(
        found
            .iter()
            .all(|(_, _, s)| s.modifiers.is_empty() && s.bg.is_none())
    );
    // The inner zone is denser than its outer zone.
    let density = |x: std::ops::Range<u16>, y: std::ops::Range<u16>| {
        found
            .iter()
            .filter(|(fx, fy, _)| x.contains(fx) && y.contains(fy))
            .count()
    };
    assert!(density(8..14, 8..14) > density(8..14, 20..26));
    // A tinted canvas fills bands with colour and draws no dots.
    let (found, _) = dots(ComponentTheme::opaque_dark());
    assert_eq!(found, []);
}

#[test]
fn a_lifted_item_is_drawn_over_everything_and_hit_where_it_is_drawn() {
    let items = grid(2);
    let index = index_of(&items);
    let styles = PlaneStyles::from(ComponentTheme::opaque_dark());
    let area = Rect::new(0, 0, 80, 20);
    let mut state = PlaneState::default();
    state.set_viewport(area);
    // World (0, 0) at screen (0, 5): item 0 at columns 0..30, item 1 at 44..74, rows 5..9.
    state.set_camera(PlaneCamera::new(40.0, 5.0, 1.0));
    let points = [(30.0, 2.0), (44.0, 2.0)];
    let bounds = |r: WorldRect| ItemBounds::new(r.x, r.y, r.width, r.height);
    let connectors = [Connector::new(
        &points,
        bounds(items[&ItemId(0)].rect),
        bounds(items[&ItemId(1)].rect),
        ConnectorInk::new(1, bmux_color::Rgb::new(200, 200, 200)),
    )];
    // Item 1 lifted over item 0's right end and the connector: screen columns 20..40, rows
    // 6..12.
    let lifted = LiftedItem::new(ItemId(1), WorldRect::new(20.0, 1.0, 20.0, 6.0));
    let plane = Plane::new(&items, &index, styles)
        .connectors(&connectors)
        .options(PlaneOptions {
            overview: None,
            zoom_control: None,
            ..PlaneOptions::DEFAULT
        })
        .lifted(Some(lifted));
    let mut buffer = Buffer::empty(area);
    let (hits, painted) = {
        let mut frame = Frame::new(&mut buffer);
        let painted = plane.paint(&mut PaintCx::new(&mut frame), &mut state, area);
        let hits: Vec<(String, Rect)> = frame
            .hits()
            .regions()
            .iter()
            .map(|r| (r.id.as_str().to_owned(), r.area))
            .collect();
        (hits, painted)
    };
    let braille = |s: &str| s.chars().any(|c| ('\u{2801}'..='\u{28ff}').contains(&c));
    // The connector shows between item 0 and the lifted card, not under the card.
    assert!(braille(&row(&buffer, 7)), "the connector is drawn");
    let row7: Vec<String> = (20..40)
        .filter_map(|x| buffer.get(bmux_tui::geometry::Point::new(x, 7)))
        .map(|c| c.symbol.as_str().to_owned())
        .collect();
    assert!(!braille(&row7.concat()), "the lifted card covers it");
    let card: Vec<String> = (6..12)
        .map(|y| {
            (20..40)
                .filter_map(|x| buffer.get(bmux_tui::geometry::Point::new(x, y)))
                .map(|c| c.symbol.as_str().to_owned())
                .collect()
        })
        .collect();
    assert!(
        card[0].starts_with('╭') && card[5].starts_with('╰'),
        "{card:#?}"
    );
    // Nothing is drawn in its slot.
    for y in 5..10 {
        let slot: String = (46..72)
            .filter_map(|x| buffer.get(bmux_tui::geometry::Point::new(x, y)))
            .map(|c| c.symbol.as_str().to_owned())
            .collect();
        assert_eq!(slot.trim(), "", "row {y} of the slot");
    }
    // Its region is registered once, over its drawn cells, after every other item's.
    let item_hits: Vec<&(String, Rect)> = hits
        .iter()
        .filter(|(id, _)| id.starts_with("plane.item."))
        .collect();
    assert_eq!(
        item_hits.last().map(|(id, r)| (id.as_str(), *r)),
        Some(("plane.item.1", Rect::new(20, 6, 20, 6)))
    );
    assert_eq!(
        item_hits
            .iter()
            .filter(|(id, _)| id == "plane.item.1")
            .count(),
        1
    );
    assert_eq!(
        painted.expanded.last(),
        Some(&ExpandedItem::new(ItemId(1), Rect::new(20, 6, 20, 6)))
    );
    // The controller agrees: the lifted card over item 0, item 0 beside it, nothing in the
    // slot.
    let context = PlaneInputContext::new(&index)
        .expanded(&painted.expanded)
        .lifted(Some(ItemId(1)));
    let controller = PlaneController::default();
    assert_eq!(controller.item_at(&state, &context, 25, 7), Some(ItemId(1)));
    assert_eq!(controller.item_at(&state, &context, 10, 7), Some(ItemId(0)));
    assert_eq!(controller.item_at(&state, &context, 50, 7), None);
}

#[test]
fn a_lifted_point_is_hit_at_its_centre_cell() {
    let items = grid(2);
    let index = index_of(&items);
    let styles = PlaneStyles::from(ComponentTheme::opaque_dark());
    let area = Rect::new(0, 0, 80, 20);
    let mut state = PlaneState::default();
    state.set_viewport(area);
    state.set_camera(PlaneCamera::new(40.0, 5.0, 0.05));
    let lifted = LiftedItem::new(ItemId(1), WorldRect::new(0.0, 0.0, 20.0, 20.0));
    let plane = Plane::new(&items, &index, styles)
        .options(PlaneOptions {
            overview: None,
            zoom_control: None,
            ..PlaneOptions::DEFAULT
        })
        .lifted(Some(lifted));
    let mut buffer = Buffer::empty(area);
    let painted = {
        let mut frame = Frame::new(&mut buffer);
        plane.paint(&mut PaintCx::new(&mut frame), &mut state, area)
    };
    let (cx, cy) = state.to_screen(10.0, 10.0);
    // Screen coordinates here are small and positive.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let cell = Rect::new(cx.floor() as u16, cy.floor() as u16, 1, 1);
    assert_eq!(painted.expanded, vec![ExpandedItem::new(ItemId(1), cell)]);
    let cell_text = buffer
        .get(bmux_tui::geometry::Point::new(cell.x, cell.y))
        .unwrap();
    assert_ne!(cell_text.symbol.as_str(), " ", "the point is drawn");
}

/// An item sink that keeps nothing.
struct Ignore;

impl super::ItemSink for Ignore {
    fn drawn(&mut self, _cx: &mut PaintCx<'_, '_>, _id: ItemId, _rect: Rect) {}
    fn expanded(&mut self, _item: ExpandedItem) {}
}

/// Paint operations recorded while drawing `item` as a card and as a framed item through a
/// projection magnifying the world `zoom` times, into an 80 x 24 viewport.
fn operations_at(zoom: f64) -> (usize, usize) {
    let viewport = Rect::new(0, 0, 80, 24);
    let styles = PlaneStyles::default();
    let projection = move |x: f64, y: f64| ((x - 10.0) * zoom, (y - 2.0) * zoom);
    let painter = super::ItemPainter::new(&projection, &styles.palette, viewport);
    let item = PlaneItem::new(ItemId(1), WorldRect::new(0.0, 0.0, 30.0, 8.0), "huge");
    let record = |paint: &dyn Fn(&mut PaintCx<'_, '_>)| {
        bmux_tui::picture::PictureRecording::new(viewport)
            .record(|cx| paint(cx))
            .expect("fits the budget")
            .operations()
    };
    let card = record(&|cx| painter.card(cx, &mut Ignore, &item, |_| Vec::new()));
    let framed = record(&|cx| {
        let _ = painter.frame(cx, &mut Ignore, &item, true, false);
    });
    (card, framed)
}

/// An item magnified far past the viewport costs what is visible of it: the paint operations
/// drawing it stay bounded by the viewport, however large it is on screen.
#[test]
fn magnified_items_cost_their_visible_cells() {
    let visible_cells = 80 * 24;
    let (card, framed) = operations_at(4.0);
    assert!(card > 0 && framed > 0);
    for zoom in [1e3, 1e5, 1e7] {
        let (card, framed) = operations_at(zoom);
        assert!(card <= visible_cells, "card at {zoom}x: {card} operations");
        assert!(
            framed <= visible_cells,
            "frame at {zoom}x: {framed} operations"
        );
    }
}
