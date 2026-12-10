//! Behaviour of the plane interaction controller, with bdag's graph-canvas interaction tests
//! ported (`graph_mouse_selection`, `clicking_empty_canvas_selects_nothing`,
//! `right_clicking_the_graph_offers_node_and_canvas_actions`,
//! `the_graph_canvas_grabs_and_its_nodes_point`, and the camera's zoom and pan tests).

#![cfg(feature = "plane")]

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use bmux_tui::buffer::Buffer;
use bmux_tui::event::{MouseButton, MouseEvent, MouseEventKind, MouseModifiers};
use bmux_tui::frame::Frame;
use bmux_tui::geometry::{Point, Rect};
use bmux_tui::paint::PaintCx;
use bmux_tui::style::Style;
use bmux_tui_components::plane::{
    ExpandedItem, Heading, ItemId, OverviewConfig, OverviewLayout, PlaneCamera, PlaneController,
    PlaneIndex, PlaneInputConfig, PlaneInputContext, PlaneOutcome, PlaneState, WorldRect,
};

const NONE: MouseModifiers = MouseModifiers::NONE;
const CTRL: MouseModifiers = MouseModifiers {
    shift: false,
    alt: false,
    ctrl: true,
};
const ALT: MouseModifiers = MouseModifiers {
    shift: false,
    alt: true,
    ctrl: false,
};
const SHIFT: MouseModifiers = MouseModifiers {
    shift: true,
    alt: false,
    ctrl: false,
};

/// A 6 × 4 grid of 30 × 4 items (`ItemId(row * 6 + column)`), 44 × 8 apart.
fn grid() -> PlaneIndex {
    PlaneIndex::from_items((0..24_u32).map(|i| {
        let (column, row) = (i % 6, i / 6);
        (
            ItemId(u64::from(i)),
            WorldRect::new(f64::from(column) * 44.0, f64::from(row) * 8.0, 30.0, 4.0),
        )
    }))
}

struct Fixture {
    index: PlaneIndex,
    state: PlaneState,
    controller: PlaneController,
    selected: Option<ItemId>,
    now: Instant,
}

impl Fixture {
    /// The grid in a 160 × 40 viewport at 1, 2, centered on item 8 at `zoom`.
    fn new(zoom: f64) -> Self {
        let index = grid();
        let mut state = PlaneState::default();
        state.set_viewport(Rect::new(1, 2, 160, 40));
        let (x, y) = index.rect(ItemId(8)).expect("item").center();
        state.set_camera(PlaneCamera::new(x, y, zoom));
        Self {
            index,
            state,
            controller: PlaneController::default(),
            selected: None,
            now: Instant::now(),
        }
    }

    fn overview(&self) -> Option<OverviewLayout> {
        OverviewLayout::compute(
            self.index.bounds(),
            self.state.visible_world(),
            self.state.viewport(),
            &OverviewConfig::DEFAULT,
        )
    }

    fn send(
        &mut self,
        kind: MouseEventKind,
        (x, y): (u16, u16),
        mods: MouseModifiers,
    ) -> PlaneOutcome {
        self.now += Duration::from_millis(10);
        let overview = self.overview();
        let context = PlaneInputContext::new(&self.index)
            .overview(overview.as_ref())
            .selected(self.selected);
        let mouse = MouseEvent::new(kind, Point::new(x, y)).with_modifiers(mods);
        self.controller
            .handle_mouse(&mouse, &mut self.state, &context, self.now)
            .outcome
    }

    /// Press and release at a cell.
    fn click(&mut self, at: (u16, u16), mods: MouseModifiers) -> PlaneOutcome {
        let pressed = self.send(MouseEventKind::Down(MouseButton::Left), at, mods);
        assert!(
            matches!(pressed, PlaneOutcome::Pressed { .. }),
            "{pressed:?}"
        );
        self.send(MouseEventKind::Up(MouseButton::Left), at, mods)
    }

    /// The cell at the middle of `id`.
    fn cell(&self, id: ItemId) -> (u16, u16) {
        let (x, y) = self.index.rect(id).expect("item").center();
        let (sx, sy) = self.state.to_screen(x, y);
        (as_cell(sx), as_cell(sy))
    }

    /// A viewport cell with no item and no overview.
    fn empty_cell(&self) -> (u16, u16) {
        let v = self.state.viewport();
        let overview = self.overview();
        (v.x..v.right())
            .flat_map(|x| (v.y..v.bottom()).map(move |y| (x, y)))
            .find(|&(x, y)| {
                self.state.item_at(&self.index, x, y).is_none()
                    && !overview.is_some_and(|o| o.contains(x, y))
            })
            .expect("an empty cell")
    }

    fn settle(&mut self) {
        while let Some(next) = {
            let now = self.now;
            self.controller.frame(&mut self.state, now)
        } {
            self.now = next;
        }
    }
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // test cells are on screen
fn as_cell(v: f64) -> u16 {
    v as u16
}

#[test]
fn graph_mouse_selection() {
    let mut f = Fixture::new(0.3);
    let a = f.cell(ItemId(8));
    // ctrl+click toggles, alt+click adds a range: the controller reports, the caller decides.
    assert_eq!(
        f.click(a, CTRL),
        PlaneOutcome::Click {
            item: ItemId(8),
            modifiers: CTRL
        }
    );
    let b = f.cell(ItemId(1));
    assert_eq!(
        f.click(b, ALT),
        PlaneOutcome::Click {
            item: ItemId(1),
            modifiers: ALT
        }
    );
    // A plain click selects; clicking the selection again opens it.
    assert_eq!(
        f.click(b, NONE),
        PlaneOutcome::Click {
            item: ItemId(1),
            modifiers: NONE
        }
    );
    f.selected = Some(ItemId(1));
    assert_eq!(f.click(b, NONE), PlaneOutcome::Activate(ItemId(1)));
    // ctrl+click on the selection still toggles it.
    assert!(matches!(f.click(b, CTRL), PlaneOutcome::Click { .. }));
    // ctrl+drag a box around one item selects it (and does not pan).
    let (x, y) = f.cell(ItemId(15));
    let camera = f.state.camera();
    f.send(
        MouseEventKind::Down(MouseButton::Left),
        (x - 2, y - 1),
        CTRL,
    );
    let drawing = f.send(
        MouseEventKind::Drag(MouseButton::Left),
        (x + 2, y + 1),
        CTRL,
    );
    assert_eq!(
        drawing,
        PlaneOutcome::BoxSelecting {
            rect: Rect::new(x - 2, y - 1, 5, 3)
        }
    );
    let mut buffer = Buffer::empty(Rect::new(0, 0, 170, 45));
    {
        let mut frame = Frame::new(&mut buffer);
        let mut cx = PaintCx::new(&mut frame);
        f.controller
            .paint_box(&mut cx, f.state.viewport(), Style::new());
    }
    assert_eq!(
        buffer.row_symbols(y - 1).expect("row").trim(),
        "┌┄┄┄┐",
        "the box is drawn"
    );
    assert_eq!(buffer.row_symbols(y).expect("row").trim(), "┆   ┆");
    let released = f.send(MouseEventKind::Up(MouseButton::Left), (x + 2, y + 1), CTRL);
    assert_eq!(
        released,
        PlaneOutcome::BoxSelect {
            items: vec![ItemId(15)],
            rect: Rect::new(x - 2, y - 1, 5, 3)
        }
    );
    assert_eq!(f.state.camera(), camera);
    assert_eq!(f.controller.box_rect(), None);
}

#[test]
fn clicking_empty_canvas_selects_nothing() {
    let mut f = Fixture::new(1.0);
    f.selected = Some(ItemId(8));
    let empty = f.empty_cell();
    assert_eq!(f.click(empty, NONE), PlaneOutcome::EmptyClick);
    // A key selects again: from nothing, the visible item nearest the center.
    let next =
        f.controller
            .move_selection(&f.state, &f.index, None, Heading::Down, &BTreeSet::new());
    assert_eq!(next, Some(ItemId(8)));
}

#[test]
fn right_clicking_offers_item_and_plane_actions() {
    let mut f = Fixture::new(1.0);
    let at = f.cell(ItemId(8));
    assert_eq!(
        f.send(MouseEventKind::Down(MouseButton::Right), at, NONE),
        PlaneOutcome::ContextAt {
            item: Some(ItemId(8)),
            point: Point::new(at.0, at.1)
        }
    );
    let empty = f.empty_cell();
    assert_eq!(
        f.send(MouseEventKind::Down(MouseButton::Right), empty, NONE),
        PlaneOutcome::ContextAt {
            item: None,
            point: Point::new(empty.0, empty.1)
        }
    );
    // Not the overview, not outside the viewport.
    let overview = f.overview().expect("the grid does not fit at zoom 1");
    let on = (overview.rect().x + 2, overview.rect().y + 1);
    assert_eq!(
        f.send(MouseEventKind::Down(MouseButton::Right), on, NONE),
        PlaneOutcome::Ignored
    );
    assert_eq!(
        f.send(MouseEventKind::Down(MouseButton::Right), (0, 0), NONE),
        PlaneOutcome::Ignored
    );
}

#[test]
fn a_press_is_held_until_released() {
    let mut f = Fixture::new(1.0);
    let corner = f.empty_cell();
    assert!(!f.controller.is_pressed());
    f.send(MouseEventKind::Down(MouseButton::Left), corner, NONE);
    assert!(f.controller.is_pressed(), "a closed hand while held");
    f.send(MouseEventKind::Up(MouseButton::Left), corner, NONE);
    assert!(!f.controller.is_pressed());
}

#[test]
fn dragging_pans_after_a_cell_and_is_captured_outside_the_viewport() {
    let mut f = Fixture::new(0.5);
    let start = f.cell(ItemId(8));
    let camera = f.state.camera();
    assert_eq!(
        f.send(MouseEventKind::Down(MouseButton::Middle), start, NONE),
        PlaneOutcome::Pressed {
            item: Some(ItemId(8))
        }
    );
    // Within the cell: still a click.
    assert_eq!(
        f.send(MouseEventKind::Drag(MouseButton::Middle), start, NONE),
        PlaneOutcome::Redraw
    );
    assert_eq!(f.state.camera(), camera);
    // Beyond the viewport's top-left corner, the drag still pans.
    assert_eq!(
        f.send(MouseEventKind::Drag(MouseButton::Middle), (0, 0), NONE),
        PlaneOutcome::CameraMoved
    );
    let (dx, dy) = (-f64::from(start.0), -f64::from(start.1));
    assert_eq!(
        f.state.camera(),
        PlaneCamera::new(camera.x - dx / 0.5, camera.y - dy / 0.5, 0.5)
    );
    assert!(!f.state.is_animating(), "dragging moves the camera at once");
    // Released: the end of a pan, not a click on the item pressed.
    assert_eq!(
        f.send(MouseEventKind::Up(MouseButton::Middle), (0, 0), NONE),
        PlaneOutcome::DragEnded
    );
    // Without a press, events outside the viewport are not the plane's.
    assert_eq!(
        f.send(MouseEventKind::Drag(MouseButton::Left), (0, 0), NONE),
        PlaneOutcome::Ignored
    );
    assert_eq!(
        f.send(MouseEventKind::Drag(MouseButton::Left), (40, 20), NONE),
        PlaneOutcome::Handled
    );
}

#[test]
fn the_wheel_zooms_around_the_pointer_and_pans_when_shifted() {
    let mut f = Fixture::new(1.0);
    let at = (40_u16, 12_u16);
    let point = (f64::from(at.0) + 0.5, f64::from(at.1) + 0.5);
    let before = f.state.to_world(point.0, point.1);
    assert_eq!(
        f.send(MouseEventKind::ScrollUp, at, NONE),
        PlaneOutcome::CameraMoved
    );
    assert!((f.state.target().zoom - 1.1).abs() < 1e-12);
    f.settle();
    let after = f.state.to_world(point.0, point.1);
    assert!((after.0 - before.0).abs() < 1e-9 && (after.1 - before.1).abs() < 1e-9);
    // Down zooms out by the same factor.
    f.send(MouseEventKind::ScrollDown, at, NONE);
    assert!((f.state.target().zoom - 1.0).abs() < 1e-12);
    f.settle();
    // Shifted vertical notches and horizontal ones pan.
    let x = f.state.target().x;
    f.send(MouseEventKind::ScrollUp, at, SHIFT);
    assert!((f.state.target().x - (x - 8.0)).abs() < 1e-12);
    f.send(MouseEventKind::ScrollRight, at, NONE);
    assert!((f.state.target().x - (x - 2.0)).abs() < 1e-12);
    // Many notches stop at the zoom limits.
    for _ in 0..200 {
        f.send(MouseEventKind::ScrollUp, at, NONE);
    }
    assert!((f.state.target().zoom - 3.0).abs() < 1e-12);
}

#[test]
fn frames_are_requested_once_per_motion() {
    let mut f = Fixture::new(1.0);
    let overview = f.overview();
    let context = PlaneInputContext::new(&f.index).overview(overview.as_ref());
    let notch = MouseEvent::new(MouseEventKind::ScrollUp, Point::new(40, 12));
    let now = f.now;
    let first = f
        .controller
        .handle_mouse(&notch, &mut f.state, &context, now);
    assert_eq!(first.next_frame, Some(now + Duration::from_millis(16)));
    // A second notch before the frame: no second timer.
    let second = f
        .controller
        .handle_mouse(&notch, &mut f.state, &context, now);
    assert_eq!(second.next_frame, None);
    assert!(f.controller.frame_scheduled());
    // Each frame asks for the next until the camera arrives.
    let mut at = now + Duration::from_millis(16);
    let mut frames = 0;
    while let Some(next) = f.controller.frame(&mut f.state, at) {
        assert_eq!(next, at + Duration::from_millis(16));
        at = next;
        frames += 1;
        assert!(frames < 100);
    }
    assert!(frames > 3);
    assert!(!f.state.is_animating());
    assert!(!f.controller.frame_scheduled());
    // A camera at rest needs no frame.
    assert_eq!(f.controller.kick(&f.state, at), None);
}

#[test]
fn the_overview_jumps_and_follows_a_drag() {
    let mut f = Fixture::new(1.0);
    let overview = f.overview().expect("an overview");
    let r = overview.rect();
    let at = (r.x + 3, r.y + 2);
    let zoom = f.state.target().zoom;
    assert_eq!(
        f.send(MouseEventKind::Down(MouseButton::Left), at, NONE),
        PlaneOutcome::OverviewJump
    );
    let (wx, wy) = overview.jump(at.0, at.1);
    assert_eq!(f.state.camera(), PlaneCamera::new(wx, wy, zoom));
    assert!(!f.state.is_animating(), "the jump is immediate");
    // Dragging keeps jumping, pinned to the plane's edge past the frame.
    assert_eq!(
        f.send(
            MouseEventKind::Drag(MouseButton::Left),
            (r.right() + 10, 0),
            NONE
        ),
        PlaneOutcome::OverviewJump
    );
    let bounds = f.index.bounds();
    assert_eq!(f.state.camera().x, bounds.max_x);
    assert_eq!(f.state.camera().y, bounds.min_y);
    // Released: no click, whatever was under the pointer.
    assert_eq!(
        f.send(
            MouseEventKind::Up(MouseButton::Left),
            (r.right() + 10, 0),
            NONE
        ),
        PlaneOutcome::DragEnded
    );
    // Hovering the overview hovers no item.
    assert_eq!(
        f.send(MouseEventKind::Move, at, NONE),
        PlaneOutcome::Handled
    );
}

#[test]
fn hover_reports_changes_only() {
    let mut f = Fixture::new(1.0);
    let a = f.cell(ItemId(8));
    assert_eq!(
        f.send(MouseEventKind::Move, a, NONE),
        PlaneOutcome::Hover(Some(ItemId(8)))
    );
    assert_eq!(f.send(MouseEventKind::Move, a, NONE), PlaneOutcome::Handled);
    let empty = f.empty_cell();
    assert_eq!(
        f.send(MouseEventKind::Move, empty, NONE),
        PlaneOutcome::Hover(None)
    );
    // Outside the viewport (without a press) the event is not the plane's.
    assert_eq!(
        f.send(MouseEventKind::Move, (0, 0), NONE),
        PlaneOutcome::Ignored
    );
    f.send(MouseEventKind::Move, a, NONE);
    assert!(f.controller.clear_hover());
    assert_eq!(f.controller.hover(), None);
}

#[test]
fn a_captured_pointer_outside_the_viewport_hovers_nothing() {
    let mut f = Fixture::new(1.0);
    // Pan so item 0 is drawn left of the viewport, under column 0.
    f.state.set_camera(PlaneCamera::new(81.0, 2.0, 1.0));
    assert_eq!(f.state.item_at(&f.index, 0, 22), Some(ItemId(0)));
    let empty = f.empty_cell();
    f.send(MouseEventKind::Down(MouseButton::Left), empty, NONE);
    assert_eq!(
        f.send(MouseEventKind::Move, (0, 22), NONE),
        PlaneOutcome::Handled
    );
    assert_eq!(f.controller.hover(), None);
}

#[test]
fn expanded_items_are_hit_where_they_are_drawn() {
    let mut f = Fixture::new(1.0);
    let (x, y) = f.cell(ItemId(8));
    // Item 8 drawn widened 20 cells past its right edge (bdag's hovered item showing its whole
    // name), over empty plane.
    let right = f
        .state
        .to_screen(f.index.rect(ItemId(8)).expect("item").right(), 0.0)
        .0;
    let beyond = (as_cell(right) + 5, y);
    assert_eq!(f.state.item_at(&f.index, beyond.0, beyond.1), None);
    let expanded = [ExpandedItem::new(ItemId(8), Rect::new(x - 15, y, 50, 1))];
    let context = PlaneInputContext::new(&f.index).expanded(&expanded);
    assert_eq!(
        f.controller.item_at(&f.state, &context, beyond.0, beyond.1),
        Some(ItemId(8))
    );
    let mouse = MouseEvent::new(MouseEventKind::Move, Point::new(beyond.0, beyond.1));
    let now = f.now;
    assert_eq!(
        f.controller
            .handle_mouse(&mouse, &mut f.state, &context, now)
            .outcome,
        PlaneOutcome::Hover(Some(ItemId(8)))
    );
    // Without it, bdag's rule: nothing there.
    assert_eq!(
        f.controller.item_at(
            &f.state,
            &PlaneInputContext::new(&f.index),
            beyond.0,
            beyond.1
        ),
        None
    );
}

#[test]
fn keyboard_pans_zooms_fits_and_focuses() {
    let mut f = Fixture::new(1.0);
    let now = f.now;
    let target = f.state.target();
    let r = f.controller.pan(&mut f.state, Heading::Right, now);
    assert_eq!(r.outcome, PlaneOutcome::CameraMoved);
    assert_eq!(r.next_frame, Some(now + Duration::from_millis(16)));
    assert!((f.state.target().x - (target.x + 160.0 / 3.0)).abs() < 1e-12);
    f.controller.pan(&mut f.state, Heading::Down, now);
    assert!((f.state.target().y - (target.y + 20.0)).abs() < 1e-12);
    f.settle();
    // Zoom around the selection when it is drawn in the viewport: it stays put.
    let selected = Some(ItemId(8));
    let (cx, cy) = f.index.rect(ItemId(8)).expect("item").center();
    let before = f.state.to_screen(cx, cy);
    f.controller.zoom_in(&mut f.state, &f.index, selected, now);
    assert!((f.state.target().zoom - 1.6).abs() < 1e-12);
    f.settle();
    let after = f.state.to_screen(cx, cy);
    assert!((after.0 - before.0).abs() < 1e-9 && (after.1 - before.1).abs() < 1e-9);
    f.controller.zoom_out(&mut f.state, &f.index, selected, now);
    f.settle();
    // Focus: reading zoom, then full detail, then reading zoom again.
    f.controller.zoom_out(&mut f.state, &f.index, selected, now);
    f.controller
        .focus(&mut f.state, &f.index, selected, std::iter::empty(), now);
    assert_eq!(f.state.target(), PlaneCamera::new(cx, cy, 1.0));
    f.controller
        .focus(&mut f.state, &f.index, selected, std::iter::empty(), now);
    assert_eq!(f.state.target(), PlaneCamera::new(cx, cy, 2.2));
    f.controller
        .focus(&mut f.state, &f.index, selected, std::iter::empty(), now);
    assert_eq!(f.state.target(), PlaneCamera::new(cx, cy, 1.0));
    // Nothing selected: the marked items, or everything.
    f.controller
        .focus(&mut f.state, &f.index, None, [ItemId(0), ItemId(7)], now);
    let marked = WorldRect::new(0.0, 0.0, 74.0, 12.0);
    assert_eq!(f.state.target().x, marked.center().0);
    f.controller
        .focus(&mut f.state, &f.index, None, std::iter::empty(), now);
    let mut fitted = f.state.clone();
    fitted.frame(f.index.bounds());
    assert_eq!(f.state.target(), fitted.target());
    f.controller.fit(&mut f.state, &f.index, now);
    assert_eq!(f.state.target(), fitted.target());
}

#[test]
fn moving_the_selection_prefers_linked_items() {
    let f = Fixture::new(1.0);
    let none = BTreeSet::new();
    let step = |from, heading, linked: &BTreeSet<ItemId>| {
        f.controller
            .move_selection(&f.state, &f.index, Some(from), heading, linked)
    };
    assert_eq!(step(ItemId(8), Heading::Right, &none), Some(ItemId(9)));
    assert_eq!(step(ItemId(8), Heading::Down, &none), Some(ItemId(14)));
    // A linked item a row down beats the nearest one straight ahead.
    let linked: BTreeSet<ItemId> = [ItemId(15)].into_iter().collect();
    assert_eq!(step(ItemId(8), Heading::Right, &linked), Some(ItemId(15)));
    assert_eq!(step(ItemId(0), Heading::Left, &none), None);
}

#[test]
fn only_the_configuration_is_serialized() {
    let mut f = Fixture::new(1.0);
    let at = f.cell(ItemId(8));
    f.send(MouseEventKind::Move, at, NONE);
    f.send(MouseEventKind::Down(MouseButton::Left), at, NONE);
    let config = PlaneInputConfig {
        wheel_zoom: 1.25,
        ..PlaneInputConfig::DEFAULT
    };
    f.controller.config = config;
    let text = serde_json::to_string(&f.controller).expect("serialize");
    let back: PlaneController = serde_json::from_str(&text).expect("deserialize");
    assert_eq!(back, PlaneController::new(config));
    assert_eq!(back.gesture(), None);
    assert_eq!(back.hover(), None);
    f.controller.reset();
    assert!(!f.controller.is_pressed());
}
