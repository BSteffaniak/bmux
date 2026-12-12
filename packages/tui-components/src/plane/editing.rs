//! Opt-in authoring gestures on a plane: dragging items to new places and connecting items by
//! dragging from a port to another item.
//!
//! A [`PlaneEditor`] sits in front of a [`PlaneController`]: give every mouse event to
//! [`PlaneEditor::handle_mouse`] instead of the controller. It answers with an
//! [`EditResponse`]: either the editor's own [`EditOutcome`] or the controller's
//! [`PlaneResponse`] for an event the editor passed on, so the controller's outcomes (and
//! applications matching them) are unchanged. Nothing here changes application state either:
//! the caller applies a move (pin the item where it was dropped, for example with
//! `bmux_arrange`'s hints, so the position survives relayout) or a new link.
//!
//! # Gestures
//!
//! | Event | Effect | Outcome |
//! | --- | --- | --- |
//! | Left press on a port of the hovered item | start connecting from it | [`EditOutcome::Connecting`] |
//! | Drag while connecting | follow the pointer; the item under it is the candidate | [`EditOutcome::Connecting`] |
//! | Release while connecting, over another item | | [`EditOutcome::Connected`] (else [`EditOutcome::Cancelled`]) |
//! | Left press on an item | passed on (the controller reports the press) | the controller's |
//! | Drag of that press past the controller's drag threshold | take the gesture from the controller and move the item with the pointer | [`EditOutcome::Moving`] |
//! | Release while moving | | [`EditOutcome::Moved`] |
//! | Release of a press that did not move | passed on (a click) | the controller's |
//! | Anything else | passed on | the controller's |
//!
//! Presses with ctrl, alt or shift held are passed on (ctrl + drag still draws the
//! controller's box). [`PlaneEditorConfig`] turns moving and connecting on separately.
//!
//! # Ports
//!
//! Each item drawn as a card or a pill has an input and an output port, one cell each, on the
//! line connectors' arrowheads point at ([`ConnectorLayer::port_line`]): flowing left to
//! right, on the card's left and right border columns of its port row (a pill's first and last
//! cells); flowing top to bottom, on its top and bottom border rows of its port column (a
//! pill, one row tall, keeps its left and right cells). Items drawn as points have no ports.
//! [`ItemPorts`] works the cells out from the same rounding the card and pill paint uses (and
//! the cells a widened item is drawn over, from the paint's write-back), and
//! [`PlaneEditor::paint`] draws and registers exactly those cells, so what is hit is what is
//! drawn. Dragging from an output port connects to the item dropped on; from an input port,
//! the item dropped on connects to it.
//!
//! [`ConnectorLayer::port_line`]: super::ConnectorLayer::port_line

#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;
#[cfg(target_arch = "wasm32")]
use web_time::Instant;

use bmux_color::Rgb;
use bmux_tui::event::{MouseButton, MouseEvent, MouseEventKind};
use bmux_tui::geometry::{Point, Rect};
use bmux_tui::hit::{HitRegion, HitRole};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::pointer::{PointerIntent, PointerShape};
use bmux_tui::style::Style;

use super::camera::{DetailLevel, PlaneState};
use super::connectors::{Connector, ConnectorFlow, ConnectorInk, ConnectorLayer, ItemBounds};
use super::geometry::{ItemId, WorldRect};
use super::input::{ExpandedItem, PlaneController, PlaneInputContext, PlaneResponse};
use super::items::{ScreenRect, card_cells, floor_cell, is_card, pill_cells};
use super::styles::PlanePalette;

/// Which authoring gestures a [`PlaneEditor`] offers, and which way links flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaneEditorConfig {
    /// Drag items to new places.
    pub move_items: bool,
    /// Drag from an item's port to another item to connect them.
    pub connect: bool,
    /// Which way links flow (where ports sit).
    pub flow: ConnectorFlow,
}

impl PlaneEditorConfig {
    /// Moving and connecting, flowing left to right.
    pub const DEFAULT: Self = Self {
        move_items: true,
        connect: true,
        flow: ConnectorFlow::LeftToRight,
    };
}

impl Default for PlaneEditorConfig {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// One of an item's two ports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Port {
    /// Where links into the item arrive.
    In,
    /// Where links out of the item leave.
    Out,
}

/// The cells of an item's ports on screen. See the [module docs](self#ports).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ItemPorts {
    /// The item.
    pub item: ItemId,
    /// Its input port's cell, when inside the viewport.
    pub input: Option<Rect>,
    /// Its output port's cell, when inside the viewport.
    pub output: Option<Rect>,
}

impl ItemPorts {
    /// The ports of `item` at world rectangle `rect` as `state` draws it, flowing `flow`;
    /// `expanded` (the paint's write-back) gives the cells of an item drawn wider than its
    /// rectangle. `None` for an item drawn as a point.
    #[must_use]
    pub fn of(
        state: &PlaneState,
        item: ItemId,
        rect: &WorldRect,
        flow: ConnectorFlow,
        expanded: &[ExpandedItem],
    ) -> Option<Self> {
        let level = state.detail_level(rect);
        if level == DetailLevel::Point {
            return None;
        }
        let card = is_card(level);
        let mut cells = if card {
            card_cells(state, rect)
        } else {
            pill_cells(state, rect)
        };
        if card && (cells.width < 4 || cells.height < 3) {
            return None;
        }
        if let Some(wide) = expanded.iter().find(|e| e.id == item) {
            cells.x = i64::from(wide.rect.x);
            cells.width = i64::from(wide.rect.width);
        }
        let (input, output) = match (flow, card) {
            (ConnectorFlow::LeftToRight, _) | (ConnectorFlow::TopToBottom, false) => {
                let row = if card {
                    floor_cell(state.to_screen(rect.x, rect.y + rect.height / 2.0).1)
                        .clamp(cells.y, cells.y + cells.height - 1)
                } else {
                    cells.y
                };
                ((cells.x, row), (cells.x + cells.width - 1, row))
            }
            (ConnectorFlow::TopToBottom, true) => {
                let column = floor_cell(state.to_screen(rect.x + rect.width / 2.0, rect.y).0)
                    .clamp(cells.x, cells.x + cells.width - 1);
                ((column, cells.y), (column, cells.y + cells.height - 1))
            }
        };
        let viewport = state.viewport();
        let cell = |(x, y): (i64, i64)| {
            let r = ScreenRect {
                x,
                y,
                width: 1,
                height: 1,
            }
            .visible(viewport);
            (!r.is_empty()).then_some(r)
        };
        Some(Self {
            item,
            input: cell(input),
            output: cell(output),
        })
    }

    /// The port at `point`, if any.
    #[must_use]
    pub fn port_at(&self, point: Point) -> Option<Port> {
        if self.output.is_some_and(|r| r.contains(point)) {
            Some(Port::Out)
        } else if self.input.is_some_and(|r| r.contains(point)) {
            Some(Port::In)
        } else {
            None
        }
    }
}

/// What an authoring gesture did.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum EditOutcome {
    /// An item is being dragged: its top-left corner would be at world `(x, y)`.
    Moving {
        /// The item.
        item: ItemId,
        /// World x of its top-left corner.
        x: f64,
        /// World y of its top-left corner.
        y: f64,
    },
    /// An item was dropped with its top-left corner at world `(x, y)`.
    Moved {
        /// The item.
        item: ItemId,
        /// World x of its top-left corner.
        x: f64,
        /// World y of its top-left corner.
        y: f64,
    },
    /// A connection is being dragged from `item`'s `port`; `candidate` is the item under the
    /// pointer (other than `item`), and `at` the pointer in world coordinates.
    Connecting {
        /// The item dragged from.
        item: ItemId,
        /// The port dragged from.
        port: Port,
        /// The item it would connect to.
        candidate: Option<ItemId>,
        /// The pointer, in world coordinates.
        at: (f64, f64),
    },
    /// A connection was dropped on another item: a link from `from` to `to`.
    Connected {
        /// The upstream item.
        from: ItemId,
        /// The downstream item.
        to: ItemId,
    },
    /// A gesture ended without effect (a connection dropped on nothing, or
    /// [`PlaneEditor::cancel`]).
    Cancelled,
}

/// What an event meant to a [`PlaneEditor`]: its own outcome, or the controller's response to
/// an event passed on.
#[derive(Debug, Clone, PartialEq)]
pub enum EditResponse {
    /// An authoring gesture.
    Edit(EditOutcome),
    /// The event was passed on to the controller.
    Plane(PlaneResponse),
}

impl EditResponse {
    /// Whether the plane should be drawn again.
    #[must_use]
    pub const fn needs_redraw(&self) -> bool {
        match self {
            Self::Edit(_) => true,
            Self::Plane(response) => response.outcome.needs_redraw(),
        }
    }
}

/// The gesture in progress.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Gesture {
    /// A press on an item the controller also has; it becomes a move once it travels.
    Pending {
        item: ItemId,
        start: Point,
        rect: WorldRect,
    },
    Move {
        item: ItemId,
        start: Point,
        rect: WorldRect,
        zoom: f64,
        at: (f64, f64),
    },
    Connect {
        item: ItemId,
        port: Port,
        pointer: Point,
        candidate: Option<ItemId>,
    },
}

/// Styles of [`PlaneEditor::paint`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlaneEditorStyles {
    /// Ports.
    pub port: Style,
    /// The port a connection is dragged from, and the candidate's port.
    pub active_port: Style,
    /// The connection being dragged.
    pub band: ConnectorInk,
}

impl PlaneEditorStyles {
    /// Ports in the palette's text colour, active ones and the connection in its selection
    /// colour (approximated to RGB, or white when it has none).
    #[must_use]
    pub fn from_palette(palette: &PlanePalette) -> Self {
        let band = palette
            .selected
            .approximate_rgb()
            .unwrap_or(Rgb::new(255, 255, 255));
        Self {
            port: Style::new().fg(palette.text),
            active_port: Style::new().fg(palette.selected),
            band: ConnectorInk::new(u8::MAX, band),
        }
    }
}

/// Caller-owned authoring state in front of a [`PlaneController`]. See the
/// [module docs](self).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PlaneEditor {
    /// Which gestures are on, and the flow.
    pub config: PlaneEditorConfig,
    gesture: Option<Gesture>,
}

impl PlaneEditor {
    /// An idle editor with `config`.
    #[must_use]
    pub const fn new(config: PlaneEditorConfig) -> Self {
        Self {
            config,
            gesture: None,
        }
    }

    /// Whether the editor holds the pointer (moving an item or connecting).
    #[must_use]
    pub const fn is_editing(&self) -> bool {
        matches!(
            self.gesture,
            Some(Gesture::Move { .. } | Gesture::Connect { .. })
        )
    }

    /// The item being moved and the world rectangle it would be dropped at.
    #[must_use]
    pub const fn moving(&self) -> Option<(ItemId, WorldRect)> {
        match self.gesture {
            Some(Gesture::Move { item, rect, at, .. }) => {
                Some((item, WorldRect::new(at.0, at.1, rect.width, rect.height)))
            }
            _ => None,
        }
    }

    /// The connection being dragged: the item and port it starts at, and the candidate under
    /// the pointer.
    #[must_use]
    pub const fn connecting(&self) -> Option<(ItemId, Port, Option<ItemId>)> {
        match self.gesture {
            Some(Gesture::Connect {
                item,
                port,
                candidate,
                ..
            }) => Some((item, port, candidate)),
            _ => None,
        }
    }

    /// Abandon the gesture in progress (Escape); returns [`EditOutcome::Cancelled`] when one
    /// was.
    pub fn cancel(&mut self) -> Option<EditOutcome> {
        self.gesture
            .take()
            .filter(|g| !matches!(g, Gesture::Pending { .. }))
            .map(|_| EditOutcome::Cancelled)
    }

    /// The ports of `item` as drawn (see [`ItemPorts::of`]).
    #[must_use]
    pub fn ports(
        &self,
        state: &PlaneState,
        context: &PlaneInputContext<'_>,
        item: ItemId,
    ) -> Option<ItemPorts> {
        let rect = context.index.rect(item)?;
        ItemPorts::of(state, item, &rect, self.config.flow, context.expanded)
    }

    /// Handle a mouse event at `now`: an authoring gesture, or the event passed on to
    /// `controller`. See the [module docs](self#gestures).
    // One match over the gesture in progress and the event reads as the gesture table.
    #[allow(clippy::too_many_lines)]
    pub fn handle_mouse(
        &mut self,
        mouse: &MouseEvent,
        state: &mut PlaneState,
        controller: &mut PlaneController,
        context: &PlaneInputContext<'_>,
        now: Instant,
    ) -> EditResponse {
        let position = mouse.position;
        match (self.gesture, mouse.kind) {
            (
                Some(Gesture::Connect { item, port, .. }),
                MouseEventKind::Drag(MouseButton::Left),
            ) => {
                let candidate = controller
                    .item_at(state, context, position.x, position.y)
                    .filter(|c| *c != item);
                self.gesture = Some(Gesture::Connect {
                    item,
                    port,
                    pointer: position,
                    candidate,
                });
                EditResponse::Edit(EditOutcome::Connecting {
                    item,
                    port,
                    candidate,
                    at: pointer_world(state, position),
                })
            }
            (Some(Gesture::Connect { item, port, .. }), MouseEventKind::Up(_)) => {
                self.gesture = None;
                let candidate = controller
                    .item_at(state, context, position.x, position.y)
                    .filter(|c| *c != item);
                EditResponse::Edit(candidate.map_or(EditOutcome::Cancelled, |other| {
                    let (from, to) = match port {
                        Port::Out => (item, other),
                        Port::In => (other, item),
                    };
                    EditOutcome::Connected { from, to }
                }))
            }
            (
                Some(Gesture::Move {
                    item,
                    start,
                    rect,
                    zoom,
                    ..
                }),
                MouseEventKind::Drag(MouseButton::Left),
            ) => {
                let at = moved_to(rect, start, position, zoom);
                self.gesture = Some(Gesture::Move {
                    item,
                    start,
                    rect,
                    zoom,
                    at,
                });
                EditResponse::Edit(EditOutcome::Moving {
                    item,
                    x: at.0,
                    y: at.1,
                })
            }
            (Some(Gesture::Move { item, at, .. }), MouseEventKind::Up(_)) => {
                self.gesture = None;
                EditResponse::Edit(EditOutcome::Moved {
                    item,
                    x: at.0,
                    y: at.1,
                })
            }
            (
                Some(Gesture::Pending { item, start, rect }),
                MouseEventKind::Drag(MouseButton::Left),
            ) => {
                let threshold = controller.config.drag_threshold;
                let dx = f64::from(position.x) - f64::from(start.x);
                let dy = f64::from(position.y) - f64::from(start.y);
                if dx.abs() < threshold && dy.abs() < threshold {
                    return Self::pass(mouse, state, controller, context, now);
                }
                // The press becomes a move: the controller forgets it (no pan, no click).
                controller.reset();
                let zoom = state.camera().zoom;
                let at = moved_to(rect, start, position, zoom);
                self.gesture = Some(Gesture::Move {
                    item,
                    start,
                    rect,
                    zoom,
                    at,
                });
                EditResponse::Edit(EditOutcome::Moving {
                    item,
                    x: at.0,
                    y: at.1,
                })
            }
            (Some(Gesture::Pending { .. }), MouseEventKind::Up(_)) => {
                self.gesture = None;
                Self::pass(mouse, state, controller, context, now)
            }
            (None, MouseEventKind::Down(MouseButton::Left)) => {
                let m = mouse.modifiers;
                let on_overview = context
                    .overview
                    .is_some_and(|o| o.contains(position.x, position.y));
                if m.ctrl || m.alt || m.shift || on_overview {
                    return Self::pass(mouse, state, controller, context, now);
                }
                let item = controller.item_at(state, context, position.x, position.y);
                if let Some(item) = item {
                    if self.config.connect
                        && controller.hover() == Some(item)
                        && let Some(port) = self
                            .ports(state, context, item)
                            .and_then(|p| p.port_at(position))
                    {
                        self.gesture = Some(Gesture::Connect {
                            item,
                            port,
                            pointer: position,
                            candidate: None,
                        });
                        return EditResponse::Edit(EditOutcome::Connecting {
                            item,
                            port,
                            candidate: None,
                            at: pointer_world(state, position),
                        });
                    }
                    if self.config.move_items
                        && let Some(rect) = context.index.rect(item)
                    {
                        self.gesture = Some(Gesture::Pending {
                            item,
                            start: position,
                            rect,
                        });
                    }
                }
                Self::pass(mouse, state, controller, context, now)
            }
            _ => Self::pass(mouse, state, controller, context, now),
        }
    }

    fn pass(
        mouse: &MouseEvent,
        state: &mut PlaneState,
        controller: &mut PlaneController,
        context: &PlaneInputContext<'_>,
        now: Instant,
    ) -> EditResponse {
        EditResponse::Plane(controller.handle_mouse(mouse, state, context, now))
    }

    /// Draw the editor over a painted plane in `viewport` (with `state` as painted): the
    /// ports of `hovered` (the controller's hovered item), and while connecting, the ports of
    /// the item dragged from and of the candidate, and the connection itself from the port to
    /// the pointer (or to the candidate) through a [`ConnectorLayer`] with `styles.band`.
    /// Every drawn port registers `{prefix}.port.in.{id}` or `{prefix}.port.out.{id}` over its
    /// cell, above the items, with a crosshair pointer.
    pub fn paint(
        &self,
        cx: &mut PaintCx<'_, '_>,
        state: &PlaneState,
        context: &PlaneInputContext<'_>,
        hovered: Option<ItemId>,
        styles: &PlaneEditorStyles,
        prefix: &str,
    ) {
        let viewport = state.viewport();
        if viewport.width == 0 || viewport.height == 0 {
            return;
        }
        let (dragged, candidate) = match self.gesture {
            Some(Gesture::Connect {
                item, candidate, ..
            }) => (Some(item), candidate),
            _ => (None, None),
        };
        cx.with_child(0, 0, LocalRect::terminal(viewport), |cx| {
            if let Some(Gesture::Connect {
                item,
                port,
                pointer,
                candidate,
            }) = self.gesture
            {
                self.paint_band(cx, state, context, (item, port, candidate), pointer, styles);
            }
            let mut shown: Vec<ItemId> = Vec::with_capacity(3);
            for id in [hovered, dragged, candidate].into_iter().flatten() {
                if shown.contains(&id) {
                    continue;
                }
                shown.push(id);
                let active = Some(id) == dragged || Some(id) == candidate;
                if self.config.connect
                    && let Some(ports) = self.ports(state, context, id)
                {
                    paint_ports(
                        cx,
                        &ports,
                        if active {
                            styles.active_port
                        } else {
                            styles.port
                        },
                        prefix,
                    );
                }
            }
        });
    }

    fn paint_band(
        &self,
        cx: &mut PaintCx<'_, '_>,
        state: &PlaneState,
        context: &PlaneInputContext<'_>,
        (item, port, candidate): (ItemId, Port, Option<ItemId>),
        pointer: Point,
        styles: &PlaneEditorStyles,
    ) {
        let Some(rect) = context.index.rect(item) else {
            return;
        };
        let flow = self.config.flow;
        let bounds = |r: WorldRect| ItemBounds::new(r.x, r.y, r.width, r.height);
        let at = pointer_world(state, pointer);
        let loose = ItemBounds::new(at.0, at.1, 0.0, 0.0);
        let other = candidate.and_then(|c| context.index.rect(c)).map(bounds);
        let (source, target) = match port {
            Port::Out => (bounds(rect), other.unwrap_or(loose)),
            Port::In => (other.unwrap_or(loose), bounds(rect)),
        };
        let far = |b: ItemBounds| match flow {
            ConnectorFlow::LeftToRight => (b.x + b.width, b.y + b.height / 2.0),
            ConnectorFlow::TopToBottom => (b.x + b.width / 2.0, b.y + b.height),
        };
        let near = |b: ItemBounds| match flow {
            ConnectorFlow::LeftToRight => (b.x, b.y + b.height / 2.0),
            ConnectorFlow::TopToBottom => (b.x + b.width / 2.0, b.y),
        };
        let points = [far(source), near(target)];
        let arrowheads = port == Port::In || other.is_some();
        ConnectorLayer::new(state, state.viewport())
            .flow(flow)
            .arrowheads(arrowheads)
            .paint(cx, &[Connector::new(&points, source, target, styles.band)]);
    }
}

/// Draw `ports`' cells and register their hit regions.
fn paint_ports(cx: &mut PaintCx<'_, '_>, ports: &ItemPorts, style: Style, prefix: &str) {
    for (port, cell) in [(Port::In, ports.input), (Port::Out, ports.output)] {
        let Some(cell) = cell else {
            continue;
        };
        let (glyph, name) = match port {
            Port::In => ("○", "in"),
            Port::Out => ("●", "out"),
        };
        cx.set_cell(i32::from(cell.x), i64::from(cell.y), glyph, style);
        cx.push_hit(
            HitRegion::new(format!("{prefix}.port.{name}.{}", ports.item.0), cell)
                .role(HitRole::DragHandle)
                .layer(1)
                .pointer_intent(PointerIntent::Shape(PointerShape::Crosshair)),
        );
    }
}

/// The world point at the center of screen cell `point`.
fn pointer_world(state: &PlaneState, point: Point) -> (f64, f64) {
    state.to_world(f64::from(point.x) + 0.5, f64::from(point.y) + 0.5)
}

/// Where an item at `rect` dragged from `start` to `now` (cells, at `zoom`) puts its top-left.
fn moved_to(rect: WorldRect, start: Point, now: Point, zoom: f64) -> (f64, f64) {
    let dx = (f64::from(now.x) - f64::from(start.x)) / zoom;
    let dy = (f64::from(now.y) - f64::from(start.y)) / zoom;
    (rect.x + dx, rect.y + dy)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Instant;

    use bmux_tui::buffer::Buffer;
    use bmux_tui::event::{MouseButton, MouseEvent, MouseEventKind, MouseModifiers};
    use bmux_tui::frame::Frame;
    use bmux_tui::geometry::{Point, Rect};
    use bmux_tui::paint::PaintCx;

    use super::{EditOutcome, EditResponse, PlaneEditor, PlaneEditorStyles, Port};
    use crate::plane::{
        ConnectorFlow, ItemId, Plane, PlaneCamera, PlaneController, PlaneIndex, PlaneInputContext,
        PlaneItem, PlaneOptions, PlaneOutcome, PlaneState, PlaneStyles, WorldRect,
    };
    use crate::theme::ComponentTheme;

    struct Scene {
        index: PlaneIndex,
        state: PlaneState,
        controller: PlaneController,
        editor: PlaneEditor,
        now: Instant,
    }

    fn scene(flow: ConnectorFlow) -> Scene {
        let index = PlaneIndex::from_items([
            (ItemId(1), WorldRect::new(0.0, 0.0, 20.0, 5.0)),
            (ItemId(2), WorldRect::new(40.0, 0.0, 20.0, 5.0)),
        ]);
        let mut state = PlaneState::default();
        state.set_viewport(Rect::new(0, 0, 80, 20));
        // World (0, 0) at screen (10, 4).
        state.set_camera(PlaneCamera::new(30.0, 6.0, 1.0));
        let mut editor = PlaneEditor::default();
        editor.config.flow = flow;
        Scene {
            index,
            state,
            controller: PlaneController::default(),
            editor,
            now: Instant::now(),
        }
    }

    impl Scene {
        fn send(&mut self, kind: MouseEventKind, x: u16, y: u16) -> EditResponse {
            self.send_with(kind, x, y, MouseModifiers::NONE)
        }

        fn send_with(
            &mut self,
            kind: MouseEventKind,
            x: u16,
            y: u16,
            modifiers: MouseModifiers,
        ) -> EditResponse {
            let mut mouse = MouseEvent::new(kind, Point::new(x, y));
            mouse.modifiers = modifiers;
            let context = PlaneInputContext::new(&self.index);
            self.editor.handle_mouse(
                &mouse,
                &mut self.state,
                &mut self.controller,
                &context,
                self.now,
            )
        }
    }

    const DOWN: MouseEventKind = MouseEventKind::Down(MouseButton::Left);
    const DRAG: MouseEventKind = MouseEventKind::Drag(MouseButton::Left);
    const UP: MouseEventKind = MouseEventKind::Up(MouseButton::Left);

    #[test]
    fn ports_sit_on_the_port_line_at_the_border() {
        let s = scene(ConnectorFlow::LeftToRight);
        let context = PlaneInputContext::new(&s.index);
        let ports = s.editor.ports(&s.state, &context, ItemId(1)).unwrap();
        // The card spans columns 10..30, rows 4..9; its port row holds y = 2.5 (row 6).
        assert_eq!(ports.input, Some(Rect::new(10, 6, 1, 1)));
        assert_eq!(ports.output, Some(Rect::new(29, 6, 1, 1)));
        assert_eq!(ports.port_at(Point::new(29, 6)), Some(Port::Out));
        assert_eq!(ports.port_at(Point::new(15, 6)), None);
        let down = scene(ConnectorFlow::TopToBottom);
        let ports = down.editor.ports(&down.state, &context, ItemId(1)).unwrap();
        assert_eq!(ports.input, Some(Rect::new(20, 4, 1, 1)));
        assert_eq!(ports.output, Some(Rect::new(20, 8, 1, 1)));
        // Far out, items are points: no ports.
        let mut far = scene(ConnectorFlow::LeftToRight);
        far.state.set_camera(PlaneCamera::new(30.0, 6.0, 0.05));
        assert_eq!(far.editor.ports(&far.state, &context, ItemId(1)), None);
    }

    #[test]
    fn painted_ports_are_where_they_are_hit() {
        let mut s = scene(ConnectorFlow::LeftToRight);
        let mut items: BTreeMap<ItemId, PlaneItem<'_>> = BTreeMap::new();
        for (id, rect) in s.index.iter() {
            items.insert(id, PlaneItem::new(id, rect, "task"));
        }
        let styles = PlaneStyles::from(ComponentTheme::opaque_dark());
        let viewport = s.state.viewport();
        let mut buffer = Buffer::empty(viewport);
        let hits: Vec<(String, Rect)> = {
            let mut frame = Frame::new(&mut buffer);
            {
                let mut cx = PaintCx::new(&mut frame);
                Plane::new(&items, &s.index, styles)
                    .options(PlaneOptions {
                        overview: None,
                        zoom_control: None,
                        ..PlaneOptions::DEFAULT
                    })
                    .paint(&mut cx, &mut s.state, viewport);
                let context = PlaneInputContext::new(&s.index);
                s.editor.paint(
                    &mut cx,
                    &s.state,
                    &context,
                    Some(ItemId(1)),
                    &PlaneEditorStyles::from_palette(&styles.palette),
                    "plane",
                );
            }
            frame
                .hits()
                .regions()
                .iter()
                .map(|r| (r.id.as_str().to_owned(), r.area))
                .collect()
        };
        let context = PlaneInputContext::new(&s.index);
        let ports = s.editor.ports(&s.state, &context, ItemId(1)).unwrap();
        let region = |name: &str| hits.iter().find(|(id, _)| id == name).map(|(_, r)| *r);
        assert_eq!(region("plane.port.out.1"), ports.output);
        assert_eq!(region("plane.port.in.1"), ports.input);
        assert_eq!(
            region("plane.port.out.2"),
            None,
            "only the hovered item's ports"
        );
        let out = ports.output.unwrap();
        let cell = buffer.get(Point::new(out.x, out.y)).unwrap();
        assert_eq!(cell.symbol.as_str(), "●");
    }

    #[test]
    fn dragging_an_item_moves_it_and_a_still_press_clicks() {
        let mut s = scene(ConnectorFlow::LeftToRight);
        let camera = s.state.camera();
        assert!(matches!(
            s.send(DOWN, 15, 5),
            EditResponse::Plane(r) if r.outcome == PlaneOutcome::Pressed { item: Some(ItemId(1)) }
        ));
        assert_eq!(
            s.send(DRAG, 18, 7),
            EditResponse::Edit(EditOutcome::Moving {
                item: ItemId(1),
                x: 3.0,
                y: 2.0
            })
        );
        assert!(s.editor.is_editing());
        assert_eq!(
            s.editor.moving(),
            Some((ItemId(1), WorldRect::new(3.0, 2.0, 20.0, 5.0)))
        );
        assert_eq!(
            s.send(UP, 20, 7),
            EditResponse::Edit(EditOutcome::Moved {
                item: ItemId(1),
                x: 3.0,
                y: 2.0
            })
        );
        assert_eq!(s.state.camera(), camera, "moving an item does not pan");
        assert!(!s.controller.is_pressed());
        // A press without travel is the controller's click.
        s.send(DOWN, 15, 5);
        assert!(matches!(
            s.send(UP, 15, 5),
            EditResponse::Plane(r) if matches!(r.outcome, PlaneOutcome::Click { item: ItemId(1), .. })
        ));
        // Ctrl presses are the controller's (a box select).
        let ctrl = MouseModifiers {
            ctrl: true,
            ..MouseModifiers::NONE
        };
        s.send_with(DOWN, 15, 5, ctrl);
        assert!(matches!(
            s.send_with(DRAG, 18, 7, ctrl),
            EditResponse::Plane(r) if matches!(r.outcome, PlaneOutcome::BoxSelecting { .. })
        ));
    }

    #[test]
    fn dragging_from_a_port_connects_items() {
        let mut s = scene(ConnectorFlow::LeftToRight);
        // Hover item 1, then press its output port.
        s.send(MouseEventKind::Move, 15, 5);
        assert!(matches!(
            s.send(DOWN, 29, 6),
            EditResponse::Edit(EditOutcome::Connecting {
                item: ItemId(1),
                port: Port::Out,
                candidate: None,
                ..
            })
        ));
        assert!(matches!(
            s.send(DRAG, 55, 6),
            EditResponse::Edit(EditOutcome::Connecting {
                candidate: Some(ItemId(2)),
                ..
            })
        ));
        assert_eq!(
            s.editor.connecting(),
            Some((ItemId(1), Port::Out, Some(ItemId(2))))
        );
        assert_eq!(
            s.send(UP, 55, 6),
            EditResponse::Edit(EditOutcome::Connected {
                from: ItemId(1),
                to: ItemId(2)
            })
        );
        // From item 2's input port back onto item 1: still 1 → 2.
        s.send(MouseEventKind::Move, 55, 5);
        s.send(DOWN, 50, 6);
        s.send(DRAG, 15, 6);
        assert_eq!(
            s.send(UP, 15, 6),
            EditResponse::Edit(EditOutcome::Connected {
                from: ItemId(1),
                to: ItemId(2)
            })
        );
        // Dropped on nothing: cancelled.
        s.send(MouseEventKind::Move, 15, 5);
        s.send(DOWN, 29, 6);
        assert_eq!(
            s.send(UP, 35, 15),
            EditResponse::Edit(EditOutcome::Cancelled)
        );
        // A port press without hovering first is an ordinary press.
        let mut cold = scene(ConnectorFlow::LeftToRight);
        assert!(matches!(cold.send(DOWN, 29, 6), EditResponse::Plane(_)));
    }

    #[test]
    fn the_connection_being_dragged_is_drawn() {
        let mut s = scene(ConnectorFlow::LeftToRight);
        s.send(MouseEventKind::Move, 15, 5);
        s.send(DOWN, 29, 6);
        s.send(DRAG, 36, 12);
        let viewport = s.state.viewport();
        let mut buffer = Buffer::empty(viewport);
        {
            let mut frame = Frame::new(&mut buffer);
            let mut cx = PaintCx::new(&mut frame);
            let context = PlaneInputContext::new(&s.index);
            s.editor.paint(
                &mut cx,
                &s.state,
                &context,
                None,
                &PlaneEditorStyles::from_palette(&PlaneStyles::default().palette),
                "plane",
            );
        }
        let braille = (0..viewport.height)
            .flat_map(|y| (30..viewport.width).map(move |x| (x, y)))
            .filter_map(|(x, y)| buffer.get(Point::new(x, y)))
            .filter(|c| {
                c.symbol
                    .as_str()
                    .chars()
                    .any(|ch| ('\u{2801}'..='\u{28ff}').contains(&ch))
            })
            .count();
        assert!(braille > 3, "the rubber band is stroked");
        assert_eq!(s.editor.cancel(), Some(EditOutcome::Cancelled));
        assert!(!s.editor.is_editing());
    }

    #[cfg(feature = "plane-arrange")]
    #[test]
    fn a_dropped_item_pinned_by_the_caller_survives_relayout() {
        use bmux_arrange::{Arranger, Input, Item};

        let mut input: Input<u64, ()> = Input::default();
        input
            .items
            .extend([Item::new(1, 20.0, 5.0), Item::new(2, 20.0, 5.0)]);
        input.links.push((1, 2));
        let mut arranger = Arranger::new();
        arranger.arrange(&input);
        let moved = EditOutcome::Moved {
            item: ItemId(2),
            x: 70.0,
            y: 30.0,
        };
        if let EditOutcome::Moved { item, x, y } = moved {
            arranger.pin(item.0, x, y);
        }
        input.items.push(Item::new(3, 20.0, 5.0));
        input.links.push((2, 3));
        let placed = arranger.arrange(&input).placement(&2).cloned().unwrap();
        assert_eq!((placed.x, placed.y), (70.0, 30.0));
    }
}
