//! Full-frame snapshots of every painting component: cells and every metadata channel.
//!
//! Each test paints one scene and checks it against `tests/frame_snapshots/{name}.snap`; run
//! with `BMUX_UPDATE_FRAME_SNAPSHOTS=1` to rewrite the files after an intended change. The
//! scenes exercise focus, hover, selection, scrolling, wide graphemes and links where a
//! component supports them, so the snapshots cover metadata, not just text.
//!
//! Components that paint nothing themselves (`compact`, `completion`, `form`,
//! `resident-window`) are state or text helpers and have no scene; the row producers (`card`,
//! `source-viewer`, `diff-viewer`, `terminal-viewer`) are painted as their rows, with their
//! selection registration.
#![cfg(feature = "all")]

mod frame_snapshot_support;

use std::cell::{Cell, RefCell};
use std::time::Duration;

use bmux_tui::buffer::Buffer;
use bmux_tui::component::{Component, LogicalSize};
use bmux_tui::composition::TextBlock;
use bmux_tui::frame::Frame;
use bmux_tui::geometry::{Insets, Rect, Size};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::snapshot::{
    buffer_snapshot, frame_snapshot, track_paint_over, track_writes, tracking_snapshot,
};
use bmux_tui::style::{Color, Modifier, Style};
use bmux_tui::text::{Line, Span};

/// The header of the section a scene's repaint over its own committed cells adds.
const REPAINT_OVER: &str = "--- repaint over the committed cells";

/// Paint a `width`x`height` scene with `paint`, tracking the spans it writes, then paint it
/// again over the cells it committed, tracking the cells that change, as the runtime presents
/// a frame painted in place; check the first paint's snapshot followed by the repaint's cells
/// (when they differ) and tracking.
fn scene(name: &str, width: u16, height: u16, mut paint: impl FnMut(&mut PaintCx<'_, '_>)) {
    let mut buffer = Buffer::empty(Rect::new(0, 0, width, height));
    let mut snapshot = {
        let mut frame = Frame::new(&mut buffer);
        track_writes(&mut frame);
        paint(&mut PaintCx::new(&mut frame));
        frame_snapshot(&frame)
    };
    let first = buffer.clone();
    let mut frame = Frame::new(&mut buffer);
    track_paint_over(&mut frame);
    paint(&mut PaintCx::new(&mut frame));
    snapshot.push_str(REPAINT_OVER);
    snapshot.push('\n');
    if *frame.buffer() == first {
        snapshot.push_str("cells unchanged\n");
    } else {
        snapshot.push_str(&buffer_snapshot(frame.buffer()));
    }
    snapshot.push_str(&tracking_snapshot(&frame));
    frame_snapshot_support::check_text(name, &snapshot);
    drop(frame);
    frame_snapshot_support::check_replay(name, width, height, paint);
}

/// Lay `component` out tightly in `area` and paint it there (through the frame's picture cache,
/// when one is lent to it).
fn place(cx: &mut PaintCx<'_, '_>, component: &(impl Component + ?Sized), area: Rect) {
    cx.paint_component(component, area);
}

/// A scene holding only `component`, filling it.
fn component_scene(name: &str, width: u16, height: u16, component: &(impl Component + ?Sized)) {
    scene(name, width, height, |cx| {
        place(cx, component, Rect::new(0, 0, width, height));
    });
}

/// Paint `lines` one per row from the top of `area`.
fn write_rows(cx: &mut PaintCx<'_, '_>, area: Rect, lines: &[Line]) {
    for (row, line) in (0..area.height).zip(lines) {
        cx.write_line(
            LocalRect::new(i32::from(area.x), i64::from(area.y + row), area.width, 1),
            line,
        );
    }
}

#[test]
fn action_row() {
    use bmux_tui_components::action_row::{ActionButton, ActionRowComponent, ActionRowState};
    let actions = [
        ActionButton::new("cancel", "Cancel"),
        ActionButton::new("ok", "OK"),
    ];
    let state = Cell::new(ActionRowState::new());
    let component = ActionRowComponent::new("actions", &actions, &state);
    component_scene("action_row", 20, 1, &component);
}

#[test]
fn badge_wide() {
    use bmux_tui_components::badge::BadgeComponent;
    component_scene("badge_wide", 10, 1, &BadgeComponent::new("badge", "界面"));
}

#[test]
fn bar_chart() {
    use bmux_tui_components::bar_chart::{BarChartComponent, BarChartItem};
    let items = [
        BarChartItem::new("alpha", 5),
        BarChartItem::new("beta", 10),
        BarChartItem::new("gamma", 2),
    ];
    component_scene("bar_chart", 16, 3, &BarChartComponent::new("usage", &items));
}

#[test]
fn button_focused_and_hovered() {
    use bmux_tui_components::button::{ButtonComponent, ButtonState};
    let mut focused = ButtonState::new();
    focused.set_focused(true);
    let focused = Cell::new(focused);
    let plain = Cell::new(ButtonState::new());
    scene("button_focused_and_plain", 12, 2, |cx| {
        place(
            cx,
            &ButtonComponent::new("save", "Save", &focused),
            Rect::new(0, 0, 12, 1),
        );
        place(
            cx,
            &ButtonComponent::new("cancel", "Cancel", &plain),
            Rect::new(0, 1, 12, 1),
        );
    });
}

#[test]
fn canvas() {
    use bmux_tui_components::canvas::{Canvas, CanvasBounds, CanvasPoint};
    let points = [
        CanvasPoint::new(0.0, 0.0, "a"),
        CanvasPoint::new(1.0, 1.0, "b"),
        CanvasPoint::new(0.5, 0.5, "界"),
    ];
    component_scene(
        "canvas",
        8,
        4,
        &Canvas::new(&points, CanvasBounds::new(0.0, 1.0, 0.0, 1.0)),
    );
}

#[test]
fn card_rows() {
    use bmux_tui_components::card::{Card, CardButton, CardSection, CardSegment};
    let card: Card<u8> = Card::new()
        .title(vec![
            CardSegment::action(vec![Span::raw("▾")], 0),
            CardSegment::text(vec![Span::raw("ana · 2 comments")]),
        ])
        .right(CardSegment::action(vec![Span::raw("○ Viewed")], 1))
        .sections(vec![CardSection::lines(vec![
            Line::raw("first"),
            Line::raw("second"),
        ])])
        .buttons(vec![CardButton {
            label: "Reply".to_owned(),
            action: 2,
        }])
        .footer(vec![Span::raw("L12")]);
    let rows = card.rows(0, 30);
    scene("card_rows", 30, 8, |cx| {
        write_rows(cx, Rect::new(0, 0, 30, 8), &rows.lines);
    });
}

#[test]
fn checkbox_checked() {
    use bmux_tui_components::checkbox::{CheckboxComponent, CheckboxState};
    let checked = Cell::new(CheckboxState::new(true));
    let unchecked = Cell::new(CheckboxState::new(false));
    scene("checkbox", 12, 2, |cx| {
        place(
            cx,
            &CheckboxComponent::new("on", "Enable", &checked),
            Rect::new(0, 0, 12, 1),
        );
        place(
            cx,
            &CheckboxComponent::new("off", "Disable", &unchecked),
            Rect::new(0, 1, 12, 1),
        );
    });
}

#[test]
fn date_picker() {
    use bmux_tui_components::date_picker::{
        DatePicker, DatePickerComponent, DatePickerMode, DatePickerState,
    };
    let value = chrono::NaiveDate::from_ymd_opt(2026, 1, 31)
        .and_then(|date| date.and_hms_opt(9, 30, 0))
        .expect("valid date");
    let state = RefCell::new(DatePickerState::new(value));
    let component =
        DatePickerComponent::new("picker", DatePicker::new(DatePickerMode::Date), &state);
    component_scene("date_picker", 30, 12, &component);
}

#[test]
fn dialog() {
    use bmux_tui_components::action_row::{ActionButton, ActionRowState};
    use bmux_tui_components::dialog::{Dialog, DialogComponent};
    use bmux_tui_components::modal_frame::ModalTheme;
    let body = [Line::raw("Discard changes?")];
    let actions = [
        ActionButton::new("keep", "Keep"),
        ActionButton::new("discard", "Discard"),
    ];
    let state = Cell::new(ActionRowState::new());
    let component = DialogComponent::new(
        "dialog",
        Dialog::new(&body, &actions, ModalTheme::dark(Color::Cyan)),
        &state,
    );
    component_scene("dialog", 40, 12, &component);
}

#[test]
fn diff_viewer() {
    use bmux_tui_components::diff_viewer::{
        DiffViewerInput, DiffViewerLayout, diff_viewer_rows, register_diff_viewer_selection,
    };
    use bmux_tui_components::selection::{ComponentSelectionPolicy, ComponentSelectionState};
    let input = DiffViewerInput {
        label: "src/main.rs",
        old_text: "fn main() {\n    old();\n}\n",
        new_text: "fn main() {\n    new();\n}\n",
        old_start_line: 1,
        new_start_line: 1,
        line_numbers_known: true,
        title: "Edit",
        subtitle: Some("src/main.rs"),
        argument_bytes: None,
        truncated: false,
        layout: DiffViewerLayout::Unified,
    };
    let area = Rect::new(0, 0, 40, 10);
    let rows = diff_viewer_rows(input, area.width);
    let selection = ComponentSelectionState::new("diff");
    scene("diff_viewer", area.width, area.height, |cx| {
        write_rows(cx, area, &rows);
        register_diff_viewer_selection(
            input,
            area,
            &selection,
            &ComponentSelectionPolicy::content(),
            cx,
        );
    });
}

#[test]
fn disclosure_expanded() {
    use bmux_tui_components::disclosure::{Disclosure, DisclosureMode};
    let component = Disclosure::builder("tool.1", "read 界面.rs")
        .summary("120 lines")
        .body(TextBlock::new("fn main() {}"))
        .mode(DisclosureMode::Expanded)
        .build();
    component_scene("disclosure_expanded", 24, 3, &component);
}

#[test]
fn empty_state() {
    use bmux_tui_components::empty_state::EmptyStateComponent;
    component_scene(
        "empty_state",
        20,
        4,
        &EmptyStateComponent::new("empty", "Nothing here"),
    );
}

#[test]
fn form_field() {
    use bmux_tui_components::form_field::FormFieldComponent;
    let component = FormFieldComponent::new("name", "Name", TextBlock::new("input"))
        .required(true)
        .help("Your full name");
    component_scene("form_field", 20, 4, &component);
}

#[test]
fn key_hint_bar() {
    use bmux_tui_components::key_hint_bar::{KeyHint, KeyHintBarComponent};
    let hints = [KeyHint::new("Ctrl+O", "Open"), KeyHint::new("q", "Quit")];
    component_scene(
        "key_hint_bar",
        24,
        1,
        &KeyHintBarComponent::new("hints", &hints),
    );
}

#[test]
fn labeled_details() {
    use bmux_tui_components::labeled_details::{DetailItem, LabeledDetailsComponent};
    let items = [
        DetailItem::new("Key", "example/model"),
        DetailItem::new("Notes", "line one\nline two"),
    ];
    component_scene(
        "labeled_details",
        30,
        5,
        &LabeledDetailsComponent::new("details", &items),
    );
}

#[test]
fn menu_sections() {
    use bmux_tui_components::menu::{MenuComponent, MenuItem, MenuState};
    let items = [
        MenuItem::new("open", "Open"),
        MenuItem::new("recent", "Recent").section(true),
        MenuItem::new("close", "Close"),
    ];
    let state = Cell::new(MenuState::new(Some(0)));
    component_scene(
        "menu_sections",
        14,
        3,
        &MenuComponent::new("file-menu", &items, &state),
    );
}

#[test]
fn menu_shortcuts() {
    use bmux_tui_components::menu::{MenuComponent, MenuItem, MenuState};
    let items = [
        MenuItem::new("new", "New tab").shortcut("Ctrl+T"),
        MenuItem::new("find", "Find in page").shortcut("/"),
        MenuItem::new("about", "About"),
    ];
    let state = Cell::new(MenuState::new(Some(0)));
    component_scene(
        "menu_shortcuts",
        20,
        3,
        &MenuComponent::new("browser-menu", &items, &state),
    );
}

#[test]
fn message_bar() {
    use bmux_tui_components::status_bar::MessageBarComponent;
    component_scene(
        "message_bar",
        20,
        1,
        &MessageBarComponent::new("message", "Saved 3 files"),
    );
}

#[test]
fn modal_frame_wide_title() {
    use bmux_tui_components::modal_frame::{
        ModalFrame, ModalFrameComponent, ModalSizing, ModalTheme,
    };
    let component = ModalFrameComponent::new(
        "modal",
        ModalFrame::new(
            ModalSizing::fixed(Size::new(18, 7), Insets::all(0)),
            ModalTheme::dark(Color::Cyan),
        )
        .title("界面 Modal"),
        TextBlock::new("body"),
    );
    component_scene("modal_frame_wide_title", 20, 9, &component);
}

#[test]
fn pane_with_title() {
    use bmux_tui_components::pane::{Pane, PaneComponent, PaneState};
    let state = Cell::new(PaneState::new(Rect::new(0, 0, 16, 5)));
    let component = PaneComponent::new(
        "pane",
        Pane::new().title("Files".to_owned()),
        &state,
        TextBlock::new("one\ntwo"),
    );
    component_scene("pane_with_title", 16, 5, &component);
}

#[test]
fn panel_group() {
    use bmux_tui_components::panel_group::{
        PanelGroup, PanelGroupAxis, PanelGroupComponent, PanelGroupState, PanelSize,
    };
    let state = RefCell::new(PanelGroupState::new([
        PanelSize::fixed(6),
        PanelSize::flex(1),
    ]));
    let component =
        PanelGroupComponent::new("group", PanelGroup::new(PanelGroupAxis::Horizontal), &state)
            .child(TextBlock::new("left"))
            .child(TextBlock::new("right"));
    component_scene("panel_group", 20, 3, &component);
}

#[test]
fn panel_chrome() {
    use bmux_tui_components::pane::{Pane, PaneComponent, PaneState};
    use bmux_tui_components::panel_chrome::{PanelShape, WindowControls};
    use bmux_tui_components::panel_group::{
        PanelGroup, PanelGroupAxis, PanelGroupComponent, PanelGroupState, PanelSize,
    };
    let group = RefCell::new(PanelGroupState::new([
        PanelSize::fixed(10),
        PanelSize::flex(1),
    ]));
    let panes = [
        Cell::new(PaneState::new(Rect::default())),
        Cell::new(PaneState::new(Rect::default())),
    ];
    let pane = |panel: usize, title: &str| {
        PaneComponent::new(
            format!("panel.{panel}"),
            WindowControls::new(PanelShape::Normal).apply(Pane::new().title(title.to_owned())),
            &panes[panel],
            TextBlock::new("content"),
        )
    };
    let component = PanelGroupComponent::new(
        "windows",
        PanelGroup::new(PanelGroupAxis::Horizontal),
        &group,
    )
    .child(pane(0, "Files"))
    .child(pane(1, "文書"));
    component_scene("panel_chrome", 30, 5, &component);
}

#[test]
fn panel_layout() {
    use bmux_tui_components::panel_layout::{
        PanelContent, PanelLayout, PanelLayoutComponent, Size, column, panel, row, stack,
    };
    let layout = RefCell::new(PanelLayout::new(row([
        panel("files").size(Size::cells(12)),
        column([panel("文書"), stack(["log", "out"])]),
    ])));
    let component = PanelLayoutComponent::new("windows", &layout)
        .contents(|key| PanelContent::new(*key, TextBlock::new("content")));
    component_scene("panel_layout", 40, 9, &component);
}

#[test]
fn picker_frame() {
    use bmux_tui_components::picker_frame::{PickerFrame, PickerFrameComponent, PickerFramePolicy};
    let component = PickerFrameComponent::new(
        "picker",
        PickerFrame::new()
            .title("Picker")
            .policy(PickerFramePolicy::palette().max_size(Size::new(30, 12))),
        TextBlock::new("界e\u{301}🦀"),
    );
    component_scene("picker_frame", 36, 16, &component);
}

#[test]
fn plane_overview_and_zoom_control() {
    use bmux_tui_components::plane::{
        ItemId, OverviewConfig, OverviewEmphasis, OverviewItem, OverviewLayout, PlaneCamera,
        PlaneIndex, PlaneState, PlaneStyles, WorldRect, ZoomControl,
    };
    use bmux_tui_components::theme::ComponentTheme;
    // A 12 × 6 grid of 30 × 4 items, a reading-zoom view of its top-left corner.
    let index = PlaneIndex::from_items((0..72_u32).map(|i| {
        let (column, row) = (i % 12, i / 12);
        let rect = WorldRect::new(f64::from(column) * 44.0, f64::from(row) * 6.0, 30.0, 4.0);
        (ItemId(u64::from(i)), rect)
    }));
    let viewport = Rect::new(0, 0, 60, 18);
    let mut state = PlaneState::default();
    state.set_viewport(viewport);
    state.set_camera(PlaneCamera::new(40.0, 10.0, 0.8));
    let styles = PlaneStyles::from(ComponentTheme::opaque_dark());
    let emphasis = |id: ItemId| match id.0 {
        13 => OverviewEmphasis::Selected,
        12 | 14 => OverviewEmphasis::Related,
        40 => OverviewEmphasis::Marked,
        _ => OverviewEmphasis::Normal,
    };
    scene("plane_overview_and_zoom_control", 60, 18, |cx| {
        let visible = state.visible_world();
        let overview =
            OverviewLayout::compute(index.bounds(), visible, viewport, &OverviewConfig::DEFAULT)
                .expect("the grid does not fit");
        overview.paint(
            cx,
            index
                .iter()
                .map(|(id, rect)| OverviewItem::new(rect, emphasis(id))),
            visible,
            &styles.overview,
        );
        cx.push_hit(overview.hit_region("overview"));
        let zoom = ZoomControl::DEFAULT
            .paint(cx, viewport, state.camera().zoom, &styles.zoom_control)
            .expect("fits");
        cx.push_hit(zoom.hit_region("zoom"));
    });
}

#[test]
fn plane_composed_paint() {
    plane_composed_scene(
        "plane_composed_paint",
        bmux_tui_components::theme::ComponentTheme::opaque_dark(),
    );
}

/// The composed plane under the terminal-default theme, whose canvas and surface are the
/// terminal's default colours: fading, muted labels, borders, emphasis and zone bands fall
/// back to modifiers and a stipple.
#[test]
fn plane_composed_paint_terminal_default() {
    plane_composed_scene(
        "plane_composed_paint_terminal_default",
        bmux_tui_components::theme::ComponentTheme::terminal_default(),
    );
}

fn plane_composed_scene(name: &str, theme: bmux_tui_components::theme::ComponentTheme) {
    use std::collections::BTreeMap;

    use bmux_tui_components::plane::connectors::{Connector, ConnectorInk, ItemBounds};
    use bmux_tui_components::plane::{
        ItemEmphasis, ItemId, ItemRole, Plane, PlaneCamera, PlaneIndex, PlaneItem, PlaneState,
        PlaneStyles, WorldBounds, WorldRect, Zone,
    };
    // Two outer zones of three columns; cards, a pill-sized zoom-out and points, painted as one
    // frame each, stacked: zoom 1 (cards, hover expansion), 0.4 (pills) and 0.19 (points with
    // labels, the overview and outer zone labels).
    let styles = PlaneStyles::from(theme);
    let roles = [
        ItemRole::Other,
        ItemRole::Upstream,
        ItemRole::Selected,
        ItemRole::Downstream,
        ItemRole::Marked,
        ItemRole::Other,
    ];
    let mut items = BTreeMap::new();
    for i in 0..12_u32 {
        let (column, row) = (i % 3, i / 3);
        let rect = WorldRect::new(f64::from(column) * 44.0, f64::from(row) * 7.0, 30.0, 4.0);
        let id = ItemId(u64::from(i));
        let mut item = PlaneItem::new(id, rect, format!("item_{i}"));
        item.expanded_label = Some(format!("zone/item_{i}/with_a_long_name").into());
        item.tone = bmux_tui::style::Color::Green;
        item.degree = usize::try_from(i % 3).expect("small");
        item.emphasis = ItemEmphasis {
            role: roles[usize::try_from(i).expect("small") % roles.len()],
            hovered: i == 5,
            faded: i == 11,
            folded: i == 9,
            tone_border: i == 6,
        };
        items.insert(id, item);
    }
    let index = PlaneIndex::from_items(items.values().map(|item| (item.id, item.rect)));
    // (from, to, route)
    type Route = (u32, u32, Vec<(f64, f64)>);
    let routes: Vec<Route> = (0..12_u32)
        .filter(|i| i % 3 != 2)
        .map(|i| {
            let (a, b) = (
                index.rect(ItemId(u64::from(i))).expect("indexed"),
                index.rect(ItemId(u64::from(i + 1))).expect("indexed"),
            );
            (i, i + 1, vec![(a.right(), a.y + 2.0), (b.x, b.y + 2.0)])
        })
        .collect();
    let bounds = |id: u32| {
        let r = index.rect(ItemId(u64::from(id))).expect("indexed");
        ItemBounds::new(r.x, r.y, r.width, r.height)
    };
    let connectors: Vec<Connector<'_>> = routes
        .iter()
        .map(|(a, b, points)| {
            Connector::new(
                points,
                bounds(*a),
                bounds(*b),
                ConnectorInk::new(1, bmux_color::Rgb::new(90, 90, 110)),
            )
        })
        .collect();
    let span = |x: f64, y0: f64, y1: f64| WorldBounds::new(x, y0, x + 30.0, y1);
    let zones = vec![
        Zone::new(
            0,
            0,
            "north",
            vec![
                span(0.0, 0.0, 11.0),
                span(44.0, 0.0, 11.0),
                span(88.0, 0.0, 11.0),
            ],
            6,
        ),
        Zone::new(
            0,
            1,
            "south",
            vec![
                span(0.0, 14.0, 25.0),
                span(44.0, 14.0, 25.0),
                span(88.0, 14.0, 25.0),
            ],
            6,
        ),
        Zone::new(
            1,
            0,
            "inner",
            vec![span(0.0, 0.0, 4.0), span(44.0, 0.0, 4.0)],
            2,
        ),
    ];
    scene(name, 70, 54, |cx| {
        for (k, (zoom, x, y)) in [(1.0, 66.0, 9.0), (0.4, 60.0, 12.0), (0.19, 60.0, 12.0)]
            .into_iter()
            .enumerate()
        {
            let mut state = PlaneState::default();
            let viewport = Rect::new(0, u16::try_from(k).expect("small") * 18, 70, 18);
            state.set_viewport(viewport);
            state.set_camera(PlaneCamera::new(x, y, zoom));
            Plane::new(&items, &index, styles)
                .connectors(&connectors)
                .zones(&zones)
                .hit_prefix(["cards", "pills", "points"][k])
                .paint(cx, &mut state, viewport);
        }
    });
}

#[test]
fn plane_box_select() {
    use bmux_tui::event::{MouseButton, MouseEvent, MouseEventKind, MouseModifiers};
    use bmux_tui::geometry::Point;
    use bmux_tui_components::plane::{
        ItemId, PlaneCamera, PlaneController, PlaneIndex, PlaneInputContext, PlaneState,
        PlaneStyles, WorldRect,
    };
    use bmux_tui_components::theme::ComponentTheme;
    let index = PlaneIndex::from_items([(ItemId(1), WorldRect::new(0.0, 0.0, 30.0, 4.0))]);
    let viewport = Rect::new(2, 1, 36, 10);
    let mut state = PlaneState::default();
    state.set_viewport(viewport);
    state.set_camera(PlaneCamera::new(15.0, 2.0, 1.0));
    let mut controller = PlaneController::default();
    let context = PlaneInputContext::new(&index);
    let now = std::time::Instant::now();
    let ctrl = MouseModifiers {
        ctrl: true,
        ..MouseModifiers::NONE
    };
    // A ctrl-drag box from inside the viewport to past its bottom-right corner (clamped).
    for (kind, x, y) in [
        (MouseEventKind::Down(MouseButton::Left), 8, 3),
        (MouseEventKind::Drag(MouseButton::Left), 50, 20),
    ] {
        let mouse = MouseEvent::new(kind, Point::new(x, y)).with_modifiers(ctrl);
        let _ = controller.handle_mouse(&mouse, &mut state, &context, now);
    }
    let style = PlaneStyles::from(ComponentTheme::opaque_dark())
        .overview
        .marked;
    scene("plane_box_select", 40, 12, |cx| {
        controller.paint_box(cx, viewport, style);
    });
}

#[test]
fn progress_bar() {
    use bmux_tui_components::progress_bar::{ProgressBarComponent, ProgressBarValue};
    scene("progress_bar", 12, 2, |cx| {
        place(
            cx,
            &ProgressBarComponent::new("half", ProgressBarValue::ratio(1, 2)),
            Rect::new(0, 0, 12, 1),
        );
        place(
            cx,
            &ProgressBarComponent::new("pulse", ProgressBarValue::indeterminate(3)),
            Rect::new(0, 1, 12, 1),
        );
    });
}

#[test]
fn radio_group() {
    use bmux_tui_components::radio_group::{RadioGroupComponent, RadioGroupState, RadioOption};
    let options = [
        RadioOption::new("a", "Alpha"),
        RadioOption::new("b", "Beta"),
        RadioOption::new("c", "Gamma"),
    ];
    let state = Cell::new(RadioGroupState::new(Some(1)));
    component_scene(
        "radio_group",
        14,
        3,
        &RadioGroupComponent::new("choice", &options, &state),
    );
}

#[test]
fn scroll_view_offset() {
    use bmux_tui_components::scroll_view::{ScrollViewComponent, ScrollViewState};
    let mut state = ScrollViewState::new();
    state.set_vertical_offset(1);
    let component = ScrollViewComponent::new(
        "scroll",
        LogicalSize::new(8, 3),
        state,
        TextBlock::new("one\ntwo\nthree\nfour\nfive"),
    );
    component_scene("scroll_view_offset", 8, 3, &component);
}

/// A container's children are drawn from the picture cache on their own: a body that changes
/// every frame changes the modal frame's key, while its title's picture is drawn, and every
/// frame is exactly the plain paint.
/// A container's children are drawn from the picture cache on their own: a body that changes
/// every frame changes the modal frame's key, while its title's picture is drawn, and every
/// frame is exactly the plain paint.
#[test]
fn a_static_child_of_a_changing_container_is_drawn_from_the_picture_cache() {
    use bmux_tui::picture::cache::PictureCacheConfig;
    use bmux_tui::snapshot::cached_frame_snapshots;
    use bmux_tui_components::modal_frame::{
        ModalFrame, ModalFrameComponent, ModalSizing, ModalTheme,
    };
    let modal = |frame_number: usize| {
        ModalFrameComponent::new(
            "modal",
            ModalFrame::new(
                ModalSizing::fixed(Size::new(18, 7), Insets::all(0)),
                ModalTheme::dark(Color::Cyan),
            )
            .title("Modal"),
            TextBlock::new(format!("body\nframe {frame_number}")).id("body"),
        )
    };
    let area = Rect::new(0, 0, 20, 9);
    let config = PictureCacheConfig {
        verify: false,
        ..PictureCacheConfig::DEFAULT
    };
    let (cached, stats) = cached_frame_snapshots(area.size(), config, 12, |index, cx| {
        place(cx, &modal(index), area);
    });
    for (index, cached) in cached.iter().enumerate() {
        let mut buffer = Buffer::empty(area);
        let mut frame = Frame::new(&mut buffer);
        track_writes(&mut frame);
        place(&mut PaintCx::new(&mut frame), &modal(index), area);
        assert_eq!(*cached, frame_snapshot(&frame), "frame {index}");
    }
    assert!(stats.hits >= 6, "{stats:?}");
    assert_eq!(stats.revision_mismatches, 0, "{stats:?}");
}

#[test]
fn scrollbar() {
    use bmux_tui_components::scrollbar::{ScrollbarComponent, ScrollbarState};
    let state = Cell::new(ScrollbarState::new(100, 20).offset(20));
    component_scene(
        "scrollbar",
        1,
        8,
        &ScrollbarComponent::new("messages-scroll", &state),
    );
}

#[test]
fn select_dropdown() {
    use bmux_tui_components::select_dropdown::{
        SelectDropdownComponent, SelectDropdownState, SelectOption,
    };
    let options = [
        SelectOption::new("draft", "Draft"),
        SelectOption::new("published", "Published"),
    ];
    let state = Cell::new(SelectDropdownState::new(Some(1)));
    component_scene(
        "select_dropdown",
        14,
        1,
        &SelectDropdownComponent::new("status", &options, &state),
    );
}

#[test]
fn source_viewer() {
    use bmux_tui_components::selection::{ComponentSelectionPolicy, ComponentSelectionState};
    use bmux_tui_components::source_viewer::{
        SourceViewerInput, register_source_viewer_selection, source_viewer_rows,
    };
    let input = SourceViewerInput {
        label: "src/lib.rs",
        styled_lines: None,
        contents: "pub fn add(a: u8, b: u8) -> u8 {\n    a + b\n}\n// 界面",
        start_line: 10,
        max_lines: 10,
        truncated_message: "more lines",
        line_numbers: true,
    };
    let area = Rect::new(0, 0, 36, 7);
    let rows = source_viewer_rows(input, area.width);
    let selection = ComponentSelectionState::new("source");
    scene("source_viewer", area.width, area.height, |cx| {
        write_rows(cx, area, &rows);
        register_source_viewer_selection(
            input,
            area,
            &selection,
            &ComponentSelectionPolicy::content(),
            cx,
        );
    });
}

#[test]
fn sparkline() {
    use bmux_tui_components::sparkline::SparklineComponent;
    let samples = [0, 1, 2, 4, 8, 4, 2, 1];
    component_scene(
        "sparkline",
        8,
        1,
        &SparklineComponent::new("load", &samples),
    );
}

#[test]
fn spinner_frames() {
    use bmux_tui_components::spinner::Spinner;
    let spinner = Spinner::braille();
    scene("spinner_frames", 4, 1, |cx| {
        for (x, elapsed) in (0_u16..).zip([0, 80, 160, 240]) {
            let span = spinner.span(Duration::from_millis(elapsed), Style::new().fg(Color::Cyan));
            cx.write_line(
                LocalRect::new(i32::from(x), 0, 1, 1),
                &Line::from_spans([span]),
            );
        }
    });
}

#[test]
fn split_button_open() {
    use bmux_tui_components::menu::MenuItem;
    use bmux_tui_components::split_button::{SplitButton, SplitButtonState};
    let items = [
        MenuItem::new("plain", "Copy plain"),
        MenuItem::new("rich", "Copy rich"),
    ];
    let button = SplitButton::new("Copy", &items);
    let mut state = SplitButtonState::new();
    state.open = true;
    let bounds = Rect::new(0, 0, 24, 6);
    let area = Rect::new(2, 0, button.width(), 1);
    scene("split_button_open", bounds.width, bounds.height, |cx| {
        button.paint("copy", area, &state, cx);
        button.paint_menu("copy", area, bounds, &state, cx);
    });
}

#[test]
fn status_bar() {
    use bmux_tui_components::status_bar::{StatusBarComponent, StatusSegment, StatusSeverity};
    let left = [
        StatusSegment::new("ready"),
        StatusSegment::new("2 errors").severity(StatusSeverity::Error),
    ];
    let right = [StatusSegment::new("ln 4")];
    component_scene(
        "status_bar",
        30,
        1,
        &StatusBarComponent::new("status").left(&left).right(&right),
    );
}

#[test]
fn stepper() {
    use bmux_tui_components::stepper::{StepItem, StepperComponent};
    let steps = [
        StepItem::new("one", "One"),
        StepItem::new("two", "Two"),
        StepItem::new("three", "Three"),
    ];
    component_scene("stepper", 24, 2, &StepperComponent::new("steps", &steps));
}

#[test]
fn tab_bar() {
    use bmux_tui_components::tab_bar::{TabBarComponent, TabBarState, TabItem};
    let tabs = [
        TabItem::new("one", "One"),
        TabItem::new("two", "Two"),
        TabItem::new("three", "界面"),
    ];
    let state = RefCell::new(TabBarState::new(Some(1)));
    component_scene(
        "tab_bar",
        24,
        1,
        &TabBarComponent::new("tabs", &tabs, &state),
    );
}

#[test]
fn table_selected_row() {
    use bmux_tui_components::table::{TableColumn, TableComponent, TableRow, TableState};
    let columns = [
        TableColumn::new("Name").fixed(8),
        TableColumn::new("Size").fixed(6),
    ];
    let rows = [
        TableRow::new(["alpha", "1 KB"]),
        TableRow::new(["beta", "20 KB"]),
        TableRow::new(["界面", "3 B"]),
    ];
    let state = RefCell::new(TableState::new(Some(1)));
    component_scene(
        "table_selected_row",
        16,
        4,
        &TableComponent::new("table", &columns, &rows, &state),
    );
}

#[test]
fn terminal_view() {
    use bmux_tui_components::terminal_view::{TerminalState, TerminalViewComponent};
    let mut state = TerminalState::new(12, 3, 100);
    state.feed(b"hello\r\n\x1b[31mred\x1b[0m \x1b[1;4mbold\x1b[0m\r\n\xe7\x95\x8c");
    component_scene(
        "terminal_view",
        12,
        3,
        &TerminalViewComponent::new("terminal", &state),
    );
}

#[test]
fn terminal_viewer() {
    use bmux_tui_components::selection::{ComponentSelectionPolicy, ComponentSelectionState};
    use bmux_tui_components::terminal_viewer::{
        TerminalViewerInput, TerminalViewerSizing, register_terminal_viewer_selection,
        terminal_viewer_rows,
    };
    let input = TerminalViewerInput {
        output: "$ ls\r\n\x1b[32mCargo.toml\x1b[0m  src\r\n",
        columns: 30,
        rows: 4,
        exit_code: Some(0),
        timed_out: Some(false),
        elapsed: Some("12ms"),
        show_status: true,
        output_truncated: false,
        output_bytes: None,
        retained_output_bytes: None,
        sizing: TerminalViewerSizing::Compact,
    };
    let area = Rect::new(0, 0, 30, 6);
    let rows = terminal_viewer_rows(input, area.width);
    let selection = ComponentSelectionState::new("terminal");
    scene("terminal_viewer", area.width, area.height, |cx| {
        write_rows(cx, area, &rows);
        register_terminal_viewer_selection(
            input,
            area,
            &selection,
            &ComponentSelectionPolicy::content(),
            cx,
        );
    });
}

#[test]
fn text_input_focused() {
    use bmux_text_edit::TextEditBuffer;
    use bmux_tui_components::text_input::{TextInputComponent, TextInputPolicy, TextInputState};
    let policy = TextInputPolicy::chat_composer();
    let state = RefCell::new(TextInputState::new(TextEditBuffer::from_text("héllo 界")));
    let component = TextInputComponent::new("editor", &state, &policy).focused(true);
    component_scene("text_input_focused", 16, 1, &component);
}

#[test]
fn text_input_box_labeled() {
    use bmux_tui_components::text_input::{TextInputPolicy, TextInputState};
    use bmux_tui_components::text_input_box::{TextInputBoxComponent, TextInputBoxPolicy};
    let state = RefCell::new(TextInputState::default());
    let component =
        TextInputBoxComponent::new("composer", TextInputPolicy::chat_composer(), &state)
            .label("Message")
            .required(true)
            .help("Markdown supported")
            .placeholder("Type a message")
            .policy(
                TextInputBoxPolicy::labeled_field()
                    .focused(true)
                    .rows(2, Some(2)),
            );
    component_scene("text_input_box_labeled", 24, 6, &component);
}

#[test]
fn text_view_styled_link() {
    use bmux_tui_components::scroll_view::ScrollViewState;
    use bmux_tui_components::text_view::{TextViewComponent, TextViewPolicy};
    scene("text_view_styled_link", 20, 3, |cx| {
        let link = cx.link("https://example.com/docs", None);
        let mut linked = Style::new()
            .fg(Color::Blue)
            .add_modifier(Modifier::UNDERLINE);
        if let Some(link) = link {
            linked = linked.link(link);
        }
        let lines = [
            Line::from_spans([Span::raw("see "), Span::styled("docs", linked)]),
            Line::from_spans([Span::styled(
                "bold 界",
                Style::new().add_modifier(Modifier::BOLD),
            )]),
        ];
        let state = Cell::new(ScrollViewState::new());
        place(
            cx,
            &TextViewComponent::new("text", &lines, &state).policy(TextViewPolicy::bare()),
            Rect::new(0, 0, 20, 3),
        );
    });
}

#[test]
fn toast_stack() {
    use bmux_tui_components::toast_stack::{ToastItem, ToastStackComponent, ToastStackState};
    let toasts = [ToastItem::new("one", "Saved").body("Changes persisted")];
    let state = Cell::new(ToastStackState::default());
    component_scene(
        "toast_stack",
        30,
        6,
        &ToastStackComponent::new("toasts", &toasts, &state),
    );
}

#[test]
fn tree_view() {
    use bmux_tui_components::tree_view::{TreeViewComponent, TreeViewItem, TreeViewState};
    let items = [
        TreeViewItem::new("root", "Root", 0).expandable(true),
        TreeViewItem::new("nested", "Nested", 1).expandable(true),
        TreeViewItem::new("leaf", "葉🙂", 2),
        TreeViewItem::new("sibling", "Sibling", 0),
    ];
    let state = RefCell::new(TreeViewState::new(Some(1)));
    component_scene(
        "tree_view",
        20,
        4,
        &TreeViewComponent::new("tree", &items, &state),
    );
}

#[test]
fn uniform_list() {
    use bmux_tui_components::uniform_list::{UniformList, UniformListState};
    let list = UniformList::new("list", 20);
    let mut state = UniformListState::new();
    scene("uniform_list", 10, 4, |cx| {
        list.paint(
            Rect::new(0, 0, 10, 4),
            &mut state,
            cx,
            |index, area, selected, cx| {
                let style = if selected {
                    Style::new().add_modifier(Modifier::REVERSED)
                } else {
                    Style::new()
                };
                cx.write_line(
                    LocalRect::terminal(area),
                    &Line::from_spans([Span::styled(format!("row {index}"), style)]),
                );
            },
        );
    });
}

#[test]
fn virtual_list() {
    use bmux_tui_components::virtual_list::{VirtualList, VirtualListComponent, VirtualListState};
    let list = VirtualList::new("messages")
        .component(1_u64, TextBlock::new("first message"))
        .component(2, TextBlock::new("second\nmessage"))
        .component(3, TextBlock::new("third 界面"));
    let state = RefCell::new(VirtualListState::new(1));
    component_scene(
        "virtual_list",
        16,
        5,
        &VirtualListComponent::new("messages", &list, &state),
    );
}

#[test]
fn virtual_list_scrolled() {
    use bmux_tui_components::virtual_list::{VirtualList, VirtualListComponent, VirtualListState};
    let list = (0_u64..12).fold(VirtualList::new("log"), |list, key| {
        list.component(key, TextBlock::new(format!("line {key}")))
    });
    let state = RefCell::new(VirtualListState::new(0));
    let component = VirtualListComponent::new("log", &list, &state);
    let area = Rect::new(0, 0, 12, 5);
    // The first paint establishes where the rows were; the second, scrolled one reports the
    // move as a scroll hint.
    let mut first = Buffer::empty(area);
    place(
        &mut PaintCx::new(&mut Frame::new(&mut first)),
        &component,
        area,
    );
    state.borrow_mut().scroll_by(2, u64::from(area.height));
    component_scene("virtual_list_scrolled", area.width, area.height, &component);
}

#[test]
fn virtual_list_scrolled_over() {
    use bmux_tui_components::virtual_list::{VirtualList, VirtualListComponent, VirtualListState};
    let list = (0_u64..12).fold(VirtualList::new("log"), |list, key| {
        list.component(key, TextBlock::new(format!("line {key}")))
    });
    let state = RefCell::new(VirtualListState::new(0));
    let component = VirtualListComponent::new("log", &list, &state);
    let area = Rect::new(0, 0, 12, 5);
    // The scrolled paint lands on the first paint's committed cells, as the runtime paints a
    // frame in place. The list hints the scroll rather than moving cells, so every row it
    // repaints is reported changed.
    let mut buffer = Buffer::empty(area);
    place(
        &mut PaintCx::new(&mut Frame::new(&mut buffer)),
        &component,
        area,
    );
    state.borrow_mut().scroll_by(2, u64::from(area.height));
    let mut frame = Frame::new(&mut buffer);
    track_paint_over(&mut frame);
    place(&mut PaintCx::new(&mut frame), &component, area);
    assert!(frame_snapshot(&frame).contains("[scroll-hints]\n 0,0 12x5 rows=2\n"));
    frame_snapshot_support::check("virtual_list_scrolled_over", &frame);
    drop(frame);
    frame_snapshot_support::check_replay("virtual_list_scrolled_over", 12, 5, |cx| {
        place(cx, &component, area);
    });
}

#[test]
fn rows_moved_over() {
    // A scrolling presenter painting in place moves the rows it keeps and paints the ones the
    // move exposes: both tracking modes record the move, the painted cells it carries away, and
    // the cells that changed.
    let area = Rect::new(0, 0, 10, 4);
    let line = |row: u16| Line::raw(format!("row {row} 界"));
    let mut buffer = Buffer::empty(area);
    write_rows(
        &mut PaintCx::new(&mut Frame::new(&mut buffer)),
        area,
        &(0..4).map(line).collect::<Vec<_>>(),
    );
    let mut frame = Frame::new(&mut buffer);
    track_writes(&mut frame);
    track_paint_over(&mut frame);
    let moved = |cx: &mut PaintCx<'_, '_>| {
        cx.write_line(LocalRect::new(0, 0, 10, 1), &line(0));
        cx.move_cells(LocalRect::new(0, 0, 10, 4), 1);
        cx.write_line(LocalRect::new(0, 3, 10, 1), &line(4));
        cx.replace_ascii_run(0, 0, b"row 1", Style::new());
    };
    moved(&mut PaintCx::new(&mut frame));
    let snapshot = frame_snapshot(&frame);
    assert!(
        snapshot.contains(" move 0,0 10x4 rows=1 clean-edges="),
        "{snapshot}"
    );
    assert!(snapshot.contains("moved-painted"), "{snapshot}");
    frame_snapshot_support::check("rows_moved_over", &frame);
    drop(frame);
    frame_snapshot_support::check_replay("rows_moved_over", 10, 4, moved);
}

#[test]
fn overlay_modal_dialog() {
    use bmux_tui::composition::Overlay;
    use bmux_tui_components::action_row::{ActionButton, ActionRowState};
    use bmux_tui_components::button::{ButtonComponent, ButtonState};
    use bmux_tui_components::dialog::{Dialog, DialogComponent};
    use bmux_tui_components::modal_frame::ModalTheme;
    let background = Cell::new(ButtonState::new());
    let body = [Line::raw("Quit?")];
    let actions = [
        ActionButton::new("no", "No"),
        ActionButton::new("yes", "Yes"),
    ];
    let state = Cell::new(ActionRowState::new());
    let component = Overlay::new(
        ButtonComponent::new("behind", "Behind the modal", &background),
        DialogComponent::new(
            "confirm",
            Dialog::new(&body, &actions, ModalTheme::dark(Color::Cyan)),
            &state,
        ),
    )
    .modal("confirm".into());
    component_scene("overlay_modal_dialog", 40, 12, &component);
}
