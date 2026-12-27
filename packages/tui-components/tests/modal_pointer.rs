//! A modal gets the pointer where it is painted, wherever it lies: every cell of the screen is
//! compared with what was painted there, with the hit regions and with the local coordinates.

use std::cell::Cell;

use bmux_tui::buffer::Buffer;
use bmux_tui::component::{
    Component, Constraints, EventCx, LayoutCx, LayoutId, LayoutNode, LogicalRect, LogicalSize,
};
use bmux_tui::composition::{Overlay, SizeBox, TextBlock};
use bmux_tui::event::{Event, EventOutcome, MouseButton, MouseEvent, MouseEventKind};
use bmux_tui::frame::Frame;
use bmux_tui::geometry::{Insets, Point, Rect, Size};
use bmux_tui::hit::HitRegion;
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::style::{Color, Style};
use bmux_tui::text::Line;
use bmux_tui_components::action_row::{ActionButton, ActionRowState};
use bmux_tui_components::dialog::{Dialog, DialogComponent};
use bmux_tui_components::modal_frame::{
    ModalFrame, ModalFrameComponent, ModalPlacement, ModalSizing, ModalTheme,
};

const COLUMNS: u16 = 16;
const ROWS: u16 = 6;

/// The pointer kinds a component is given: a click, a drag and the wheel.
const KINDS: [MouseEventKind; 4] = [
    MouseEventKind::Down(MouseButton::Left),
    MouseEventKind::Drag(MouseButton::Left),
    MouseEventKind::Up(MouseButton::Left),
    MouseEventKind::ScrollDown,
];

/// Paints a symbol of its own in each cell, and keeps where the pointer was in its coordinates.
struct Probe<'a>(&'a Cell<Option<(i64, i64)>>);

fn symbol(x: i64, y: i64) -> String {
    let index = y * i64::from(COLUMNS) + x;
    char::from_u32(0x100 + u32::try_from(index).expect("a cell of the probe"))
        .expect("a letter")
        .to_string()
}

impl Component for Probe<'_> {
    fn layout(&self, constraints: Constraints, _cx: &mut LayoutCx) -> LayoutNode {
        LayoutNode::leaf(
            LayoutId::new("probe"),
            constraints.constrain(LogicalSize::new(COLUMNS.into(), ROWS.into())),
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        for y in 0..i64::try_from(layout.size.height).expect("height") {
            for x in 0..i32::try_from(layout.size.width).expect("width") {
                cx.fill(
                    LocalRect::new(x, y, 1, 1),
                    &symbol(x.into(), y),
                    Style::new(),
                );
            }
        }
        cx.push_hit(HitRegion::new("probe", layout.terminal_rect(0, 0)));
    }

    fn event(&self, event: &Event, layout: &LayoutNode, cx: &mut EventCx<'_>) -> EventOutcome {
        let Event::Mouse(mouse) = event else {
            return EventOutcome::Ignored;
        };
        let area = LogicalRect::new(0, 0, layout.size.width, layout.size.height);
        if !cx.visible_rect(area).contains(mouse.position) {
            return EventOutcome::Ignored;
        }
        self.0.set(Some(cx.local_point(mouse.position)));
        EventOutcome::Handled
    }
}

fn modal<'a>(content: impl Component + 'a, placement: ModalPlacement) -> ModalFrameComponent<'a> {
    let exact = Size::new(COLUMNS + 4, ROWS + 4);
    ModalFrameComponent::new(
        "modal",
        ModalFrame::new(
            ModalSizing::fixed(exact, Insets::all(0)),
            ModalTheme::dark(Color::Cyan),
        )
        .placement(placement)
        .padding(Insets::all(1)),
        content,
    )
}

/// The modal as an overlay centers it: its own size, not that of the screen.
fn centered<'a>(content: impl Component + 'a) -> Overlay<'a> {
    Overlay::new(
        TextBlock::new("behind"),
        SizeBox::new(modal(content, ModalPlacement::Centered))
            .width(u64::from(COLUMNS + 4))
            .height(u64::from(ROWS + 4)),
    )
}

/// Compare every cell of `screen`, with `component` laid out in `size` and its corner at `origin`.
/// Returns how many cells of the probe are shown.
fn assert_pointer_matches_paint(
    component: &dyn Component,
    received: &Cell<Option<(i64, i64)>>,
    size: Size,
    origin: (i32, i64),
    screen: Rect,
) -> usize {
    let layout = component.layout(Constraints::tight(size), &mut LayoutCx::new());
    let mut buffer = Buffer::empty(screen);
    let mut frame = Frame::new(&mut buffer);
    PaintCx::new(&mut frame).with_child(
        origin.0,
        origin.1,
        LocalRect::new(0, 0, size.width, size.height),
        |cx| component.paint(&layout, cx),
    );
    let mut shown = 0;
    for y in 0..screen.height {
        for x in 0..screen.width {
            let point = Point::new(x, y);
            let painted = frame.buffer().get(point).expect("cell").symbol.to_string();
            let hit = frame.hits().regions().iter().any(|hit| hit.contains(point));
            for kind in KINDS {
                received.set(None);
                EventCx::new(&layout).with_transform(0, 0, origin.0, origin.1, screen, |cx| {
                    component.event(&Event::Mouse(MouseEvent::new(kind, point)), &layout, cx)
                });
                let local = received.get();
                assert_eq!(local.is_some(), hit, "{kind:?} at {point:?} in {size:?}");
                if let Some((x, y)) = local {
                    assert_eq!(symbol(x, y), painted, "{kind:?} at {point:?} in {size:?}");
                }
            }
            shown += usize::from(hit);
        }
    }
    shown
}

fn assert_on_screen(component: &dyn Component, received: &Cell<Option<(i64, i64)>>, size: Size) {
    let screen = Rect::new(0, 0, size.width, size.height);
    let shown = assert_pointer_matches_paint(component, received, size, (0, 0), screen);
    assert!(shown > 0, "nothing of the dialog is shown in {size:?}");
}

#[test]
fn centered_dialog_gets_the_pointer_where_it_is_painted_after_each_resize() {
    let received = Cell::new(None);
    let dialog = centered(Probe(&received));
    // Larger than the dialog, exactly its size, and smaller in one or both directions.
    for (width, height) in [(80, 24), (61, 17), (20, 10), (12, 24), (60, 7), (12, 7)] {
        assert_on_screen(&dialog, &received, Size::new(width, height));
    }
}

#[test]
fn placed_dialog_gets_the_pointer_where_it_is_painted() {
    let received = Cell::new(None);
    for placement in [
        ModalPlacement::Centered,
        ModalPlacement::UpperThird,
        ModalPlacement::LowerThird,
        ModalPlacement::Anchored(Point::new(31, 9)),
    ] {
        let dialog = modal(Probe(&received), placement);
        for (width, height) in [(80, 24), (12, 7)] {
            assert_on_screen(&dialog, &received, Size::new(width, height));
        }
    }
}

#[test]
fn nested_dialog_gets_the_pointer_where_it_is_painted() {
    let received = Cell::new(None);
    let outer = Overlay::new(
        TextBlock::new("behind"),
        SizeBox::new(ModalFrameComponent::new(
            "outer",
            ModalFrame::new(
                ModalSizing::fixed(Size::new(40, 16), Insets::all(0)),
                ModalTheme::dark(Color::Green),
            ),
            centered(Probe(&received)),
        ))
        .width(40)
        .height(16),
    );
    for (width, height) in [(80, 24), (40, 16), (30, 12), (14, 9)] {
        assert_on_screen(&outer, &received, Size::new(width, height));
    }
}

#[test]
fn dialog_cut_by_the_edges_gets_the_pointer_where_it_is_painted() {
    let received = Cell::new(None);
    let dialog = centered(Probe(&received));
    let size = Size::new(60, 20);
    let screen = Rect::new(0, 0, 30, 12);
    for origin in [(-25, -8), (-12, 3), (5, -7), (4, 2)] {
        let shown = assert_pointer_matches_paint(&dialog, &received, size, origin, screen);
        assert!(
            (1..usize::from(COLUMNS * ROWS)).contains(&shown),
            "the edges do not cut the dialog at {origin:?}: {shown}"
        );
    }
}

#[test]
fn buttons_of_a_centered_dialog_are_pressed_where_they_are_painted() {
    let body = [Line::from("Proceed?")];
    let actions = [ActionButton::new("ok", "OK")];
    let state = Cell::new(ActionRowState::new());
    let size = Size::new(80, 24);
    let dialog = Dialog::new(&body, &actions, ModalTheme::dark(Color::Cyan))
        .sizing(ModalSizing::fixed(Size::new(20, 7), Insets::all(0)));
    let screen = Overlay::new(
        TextBlock::new("behind"),
        SizeBox::new(DialogComponent::new("dialog", dialog, &state))
            .width(20)
            .height(7),
    );
    let layout = screen.layout(Constraints::tight(size), &mut LayoutCx::new());
    let mut buffer = Buffer::empty(Rect::new(0, 0, size.width, size.height));
    let mut frame = Frame::new(&mut buffer);
    screen.paint(&layout, &mut PaintCx::new(&mut frame));
    let button = frame.hits().regions()[0].area;
    let inside = Point::new(button.x + 1, button.y);
    let [press, _, release, _] = KINDS.map(|kind| {
        screen.event(
            &Event::Mouse(MouseEvent::new(kind, inside)),
            &layout,
            &mut EventCx::new(&layout),
        )
    });
    assert!(press.is_handled(), "{button:?}: {press:?}");
    assert!(release.is_handled(), "{button:?}: {release:?}");
}
