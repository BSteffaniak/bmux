//! A modal gets the pointer where it is painted, wherever it lies: every cell of the screen is
//! compared with what was painted there, with the hit regions and with the local coordinates.

use std::cell::Cell;

use bmux_keyboard::{KeyCode, KeyStroke};
use bmux_tui::buffer::Buffer;
use bmux_tui::component::{
    Component, Constraints, EventCx, LayoutCx, LayoutId, LayoutNode, LogicalRect, LogicalSize,
};
use bmux_tui::composition::{Overlay, SizeBox, TextBlock};
use bmux_tui::event::{Event, EventOutcome, MouseButton, MouseEvent, MouseEventKind};
use bmux_tui::focus::FocusScopeId;
use bmux_tui::frame::Frame;
use bmux_tui::geometry::{Insets, Point, Rect, Size};
use bmux_tui::hit::HitRegion;
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::style::{Color, Style};
use bmux_tui::text::Line;
use bmux_tui_components::action_row::{
    ActionButton, ActionRow, ActionRowOutcome, ActionRowPolicy, ActionRowState,
};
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

const SCREEN: Rect = Rect::new(0, 0, 80, 24);
const BODY: &str = "Proceed?";

fn two_buttons() -> [ActionButton; 2] {
    [
        ActionButton::new("yes", "Yes"),
        ActionButton::new("no", "No"),
    ]
}

/// A dialog with buttons, centered over `background`.
fn dialog_over<'a>(
    background: impl Component + 'a,
    body: &'a [Line],
    actions: &'a [ActionButton],
    state: &'a Cell<ActionRowState>,
) -> Overlay<'a> {
    let dialog = Dialog::new(body, actions, ModalTheme::dark(Color::Cyan))
        .sizing(ModalSizing::fixed(Size::new(20, 7), Insets::all(0)));
    Overlay::new(
        background,
        SizeBox::new(DialogComponent::new("dialog", dialog, state))
            .width(20)
            .height(7),
    )
}

/// The layout of `screen`, and where its buttons are painted.
fn painted(screen: &Overlay<'_>) -> (LayoutNode, Vec<Rect>) {
    let size = Size::new(SCREEN.width, SCREEN.height);
    let layout = screen.layout(Constraints::tight(size), &mut LayoutCx::new());
    let mut buffer = Buffer::empty(SCREEN);
    let mut frame = Frame::new(&mut buffer);
    screen.paint(&layout, &mut PaintCx::new(&mut frame));
    let regions = frame.hits().regions().iter();
    let buttons = regions
        .filter(|hit| hit.id.as_str() != "probe")
        .map(|hit| hit.area)
        .collect();
    (layout, buttons)
}

fn mouse(kind: MouseEventKind, x: u16, y: u16) -> Event {
    Event::Mouse(MouseEvent::new(kind, Point::new(x, y)))
}

/// Each button of a centered dialog is activated by a click where it is painted, and then by
/// Enter, which goes to the button clicked last.
///
/// The component says only that something changed, so a plain row, given the same events at the
/// place the buttons are painted, names the button; both must end in the same state.
#[test]
fn clicks_and_enter_activate_the_painted_button_of_a_centered_dialog() {
    let (body, actions) = ([Line::from(BODY)], two_buttons());
    let state = Cell::new(ActionRowState::new());
    let screen = dialog_over(TextBlock::new("behind"), &body, &actions, &state);
    let (layout, buttons) = painted(&screen);
    assert_eq!(buttons.len(), 2);
    let row = ActionRow::new(&actions).policy(ActionRowPolicy::global());
    let row_area = Rect::new(buttons[0].x, buttons[0].y, 20, 1);
    for (index, button) in buttons.iter().enumerate() {
        let activated = ActionRowOutcome::Activated {
            index,
            id: actions[index].id.clone(),
        };
        let (x, y) = (button.x + 1, button.y);
        for (event, expected) in [
            (
                mouse(MouseEventKind::Down(MouseButton::Left), x, y),
                ActionRowOutcome::FocusRequested { index },
            ),
            (
                mouse(MouseEventKind::Up(MouseButton::Left), x, y),
                activated.clone(),
            ),
            (Event::Key(KeyStroke::simple(KeyCode::Enter)), activated),
        ] {
            let mut alone = state.get();
            let outcome = row.handle_event(row_area, &mut alone, &event);
            assert_eq!(outcome, expected, "{event:?}");
            let outcome = screen.event(&event, &layout, &mut EventCx::new(&layout));
            assert_eq!(outcome, EventOutcome::Redraw, "{event:?}");
            assert_eq!(state.get(), alone, "{event:?}");
        }
    }
}

/// A press on a button ends wherever the pointer is released, and a drag that belongs to the
/// background goes on beside the dialog.
#[test]
fn drags_and_releases_beside_a_centered_dialog_reach_it() {
    let (body, actions) = ([Line::from(BODY)], two_buttons());
    let state = Cell::new(ActionRowState::new());
    let behind = Cell::new(None);
    for modal in [false, true] {
        let mut screen = dialog_over(Probe(&behind), &body, &actions, &state);
        if modal {
            screen = screen.modal(FocusScopeId::new("dialog"));
        }
        let (layout, buttons) = painted(&screen);
        let send = |event| screen.event(&event, &layout, &mut EventCx::new(&layout));
        let (x, y) = (buttons[0].x + 1, buttons[0].y);
        send(mouse(MouseEventKind::Down(MouseButton::Left), x, y));
        assert_eq!(state.get().pressed(), Some(0));
        assert_eq!(state.get().hovered(), Some(0));

        behind.set(None);
        let drag = send(mouse(MouseEventKind::Drag(MouseButton::Left), 2, 1));
        assert_eq!(drag, EventOutcome::Redraw);
        assert_eq!(state.get().pressed(), Some(0));
        assert_eq!(state.get().hovered(), None);
        assert_eq!(behind.take(), (!modal).then_some((2, 1)));

        let release = send(mouse(MouseEventKind::Up(MouseButton::Left), 3, 2));
        assert_eq!(release, EventOutcome::Redraw);
        assert_eq!(state.get().pressed(), None);
        assert_eq!(behind.take(), (!modal).then_some((3, 2)));

        // A press or the wheel beside the dialog is none of its business.
        let before = state.get();
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::ScrollDown,
        ] {
            assert_eq!(send(mouse(kind, 2, 1)).is_handled(), !modal);
        }
        assert_eq!(state.get(), before);
    }
}
