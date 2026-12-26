//! Configurable dialog composition built from modal frame, action row, and text primitives.

use std::cell::Cell;

use bmux_tui::component::{
    ChildLayout, Component, ComponentRevision, Constraints, Element, EventCx, LayoutCx, LayoutId,
    LayoutNode, LogicalSize,
};
use bmux_tui::composition::TextBlock;
use bmux_tui::event::{Event, EventOutcome};
use bmux_tui::geometry::{Insets, Size};
use bmux_tui::paint::PaintCx;
use bmux_tui::prelude::{Line, Text};

use crate::action_row::{ActionButton, ActionRowComponent, ActionRowState};
use crate::modal_frame::{
    ModalFrame, ModalFrameComponent, ModalPlacement, ModalSizing, ModalTheme,
};

/// Canonical child-owning dialog component.
pub struct DialogComponent<'a, 'state> {
    id: LayoutId,
    dialog: Dialog<'a>,
    state: &'state Cell<ActionRowState>,
}

impl<'a, 'state> DialogComponent<'a, 'state> {
    /// Create a dialog component with stable identity and caller-owned state.
    #[must_use]
    pub fn new(
        id: impl Into<LayoutId>,
        dialog: Dialog<'a>,
        state: &'state Cell<ActionRowState>,
    ) -> Self {
        Self {
            id: id.into(),
            dialog,
            state,
        }
    }
}

struct DialogContent<'a, 'state> {
    id: LayoutId,
    body: Element<'a>,
    actions: Option<Element<'a>>,
    _state: std::marker::PhantomData<&'state ()>,
}

impl<'a, 'state: 'a> DialogContent<'a, 'state> {
    fn new(id: &LayoutId, dialog: &Dialog<'a>, state: &'state Cell<ActionRowState>) -> Self {
        let body = TextBlock::new(Text::from_lines(dialog.body.to_vec()))
            .id(format!("{}.body", id.as_str()))
            .style(dialog.theme.background.patch(dialog.theme.text));
        let actions = (!dialog.actions.is_empty()).then(|| {
            Element::new(
                ActionRowComponent::new(format!("{}.actions", id.as_str()), dialog.actions, state)
                    .spacing(dialog.action_spacing)
                    .styles(crate::button::ButtonStyles {
                        normal: dialog.theme.background.patch(dialog.theme.text),
                        focused: dialog.theme.background.patch(dialog.theme.focused),
                        hovered: dialog.theme.background.patch(dialog.theme.focused),
                        pressed: dialog.theme.background.patch(dialog.theme.focused),
                        disabled: dialog.theme.background.patch(dialog.theme.muted),
                    }),
            )
        });
        Self {
            id: LayoutId::new(format!("{}.content", id.as_str())),
            body: Element::new(body),
            actions,
            _state: std::marker::PhantomData,
        }
    }
}

impl Component for DialogContent<'_, '_> {
    fn revision(&self) -> ComponentRevision {
        self.body.revision().combine(
            self.actions
                .as_ref()
                .map_or_else(ComponentRevision::default, Element::revision),
        )
    }

    /// The body above a blank row and the actions, right-aligned (where dialogs put them) on
    /// the content's last row. Without room for the blank row, the actions follow the body.
    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        cx.record_measurement();
        let max_height = constraints.max_height().unwrap_or(u64::MAX);
        let action_height = u64::from(self.actions.is_some()).min(max_height);
        let body = self.body.layout(
            Constraints::new(
                constraints.min_width(),
                constraints.max_width(),
                constraints.min_height().saturating_sub(action_height),
                constraints
                    .max_height()
                    .map(|height| height.saturating_sub(action_height)),
            ),
            cx,
        );
        let actions = self.actions.as_ref().map(|actions| {
            actions.layout(
                Constraints::new(
                    0,
                    constraints.max_width(),
                    action_height,
                    Some(action_height),
                ),
                cx,
            )
        });
        let width = body
            .size
            .width
            .max(constraints.min_width())
            .max(actions.as_ref().map_or(0, |node| node.size.width));
        let body_height = body.size.height;
        let mut children = vec![ChildLayout::new(0, 0, body)];
        if let Some(actions) = actions {
            let gap = u64::from(
                body_height > 0 && body_height.saturating_add(1 + action_height) <= max_height,
            );
            let y = body_height
                .saturating_add(gap)
                .max(constraints.min_height().saturating_sub(action_height));
            let x = width.saturating_sub(actions.size.width);
            children.push(ChildLayout::new(x, y, actions));
        }
        let height = children
            .iter()
            .map(|child| child.y.saturating_add(child.node.size.height))
            .max()
            .unwrap_or(0);
        LayoutNode::with_children(
            self.id.clone(),
            constraints.constrain(LogicalSize::new(width, height)),
            children,
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        cx.with_child_size(0, 0, layout.size, |cx| {
            for (index, child) in layout.children.iter().enumerate() {
                let component = if index == 0 {
                    &self.body
                } else if let Some(actions) = &self.actions {
                    actions
                } else {
                    continue;
                };
                cx.paint_retained(component, child);
            }
        });
    }

    fn event(&self, event: &Event, layout: &LayoutNode, cx: &mut EventCx<'_>) -> EventOutcome {
        let Some(actions) = &self.actions else {
            return EventOutcome::Ignored;
        };
        let Some(child) = layout.children.get(1) else {
            return EventOutcome::Ignored;
        };
        cx.with_bounds(layout.size, |cx| {
            cx.with_child(child, |cx| actions.event(event, &child.node, cx))
        })
    }
}

impl Component for DialogComponent<'_, '_> {
    fn revision(&self) -> ComponentRevision {
        self.tree().revision()
    }

    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        self.tree().layout(constraints, cx)
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        self.tree().paint(layout, cx);
    }

    fn event(&self, event: &Event, layout: &LayoutNode, cx: &mut EventCx<'_>) -> EventOutcome {
        self.tree().event(event, layout, cx)
    }
}

impl<'a, 'state: 'a> DialogComponent<'a, 'state> {
    fn tree(&self) -> ModalFrameComponent<'_> {
        ModalFrameComponent::new(
            self.id.clone(),
            self.dialog.modal(),
            DialogContent::new(&self.id, &self.dialog, self.state),
        )
    }
}

/// Modal dialog with body text and optional action row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dialog<'a> {
    title: Option<Line>,
    body: &'a [Line],
    actions: &'a [ActionButton],
    sizing: ModalSizing,
    theme: ModalTheme,
    placement: ModalPlacement,
    padding: Insets,
    action_spacing: u16,
}

impl<'a> Dialog<'a> {
    /// Create a dialog over caller-owned body lines and actions.
    #[must_use]
    pub const fn new(body: &'a [Line], actions: &'a [ActionButton], theme: ModalTheme) -> Self {
        Self {
            title: None,
            body,
            actions,
            sizing: ModalSizing::new(Size::new(20, 5), Size::new(80, 24), Insets::all(2)),
            theme,
            placement: ModalPlacement::Centered,
            padding: Insets::all(1),
            action_spacing: 1,
        }
    }

    /// Set dialog title.
    #[must_use]
    pub fn title(mut self, title: impl Into<Line>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// Set modal sizing.
    #[must_use]
    pub const fn sizing(mut self, sizing: ModalSizing) -> Self {
        self.sizing = sizing;
        self
    }

    /// Set modal placement.
    #[must_use]
    pub const fn placement(mut self, placement: ModalPlacement) -> Self {
        self.placement = placement;
        self
    }

    /// Set modal content padding.
    #[must_use]
    pub const fn padding(mut self, padding: Insets) -> Self {
        self.padding = padding;
        self
    }

    /// Set action spacing.
    #[must_use]
    pub const fn action_spacing(mut self, spacing: u16) -> Self {
        self.action_spacing = spacing;
        self
    }

    fn modal(&self) -> ModalFrame {
        let mut modal = ModalFrame::new(self.sizing, self.theme)
            .placement(self.placement)
            .padding(self.padding);
        if let Some(title) = self.title.clone() {
            modal = modal.title(title);
        }
        modal
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use bmux_keyboard::{KeyCode, KeyStroke};
    use bmux_tui::buffer::Buffer;
    use bmux_tui::component::{Component, Constraints, EventCx, LayoutCx};
    use bmux_tui::event::Event;
    use bmux_tui::frame::Frame;
    use bmux_tui::geometry::{Insets, Rect, Size};
    use bmux_tui::paint::PaintCx;
    use bmux_tui::prelude::Line;
    use bmux_tui::style::Color;

    use crate::action_row::{ActionButton, ActionRowState};
    use crate::modal_frame::{ModalSizing, ModalTheme};

    use super::{Dialog, DialogComponent};

    #[test]
    fn content_intrinsic_width_includes_actions() {
        let body = [Line::from("?")];
        let actions = [ActionButton::new("confirm", "Confirm")];
        let state = Cell::new(ActionRowState::new());
        let dialog = Dialog::new(&body, &actions, ModalTheme::dark(Color::Cyan));
        let content = super::DialogContent::new(&"dialog".into(), &dialog, &state);
        for (maximum, expected) in [(20, 11), (5, 5)] {
            let layout =
                content.layout(Constraints::new(0, maximum, 0, None), &mut LayoutCx::new());
            assert_eq!(layout.size.width, expected);
            assert_eq!(layout.children[1].node.size.width, expected);
        }
        let layout = content.layout(Constraints::new(0, 20, 0, None), &mut LayoutCx::new());
        let mut buffer = Buffer::empty(Rect::new(0, 0, 11, 3));
        let mut frame = Frame::new(&mut buffer);
        content.paint(&layout, &mut PaintCx::new(&mut frame));
        // A blank row separates the body from the actions.
        assert_eq!(
            frame.buffer().row_symbols(1).as_deref(),
            Some("           ")
        );
        assert_eq!(
            frame.buffer().row_symbols(2).as_deref(),
            Some("[ Confirm ]")
        );
    }

    #[test]
    fn content_respects_tiny_height_constraints() {
        let body = [Line::from("Proceed?")];
        let actions = [ActionButton::new("ok", "OK")];
        let state = Cell::new(ActionRowState::new());
        let dialog = Dialog::new(&body, &actions, ModalTheme::dark(Color::Cyan));
        let content = super::DialogContent::new(&"dialog".into(), &dialog, &state);
        for height in 0..=2 {
            let layout = content.layout(
                Constraints::new(12, 12, 0, Some(height)),
                &mut LayoutCx::new(),
            );
            assert_eq!(layout.size.height, height);
            for child in &layout.children {
                assert!(child.y + child.node.size.height <= height);
            }
            assert_eq!(layout.children[1].node.size.height, height.min(1));
            let mut buffer = Buffer::empty(Rect::new(0, 0, 12, 3));
            let mut frame = Frame::new(&mut buffer);
            content.paint(&layout, &mut PaintCx::new(&mut frame));
            if height == 0 {
                assert_eq!(frame.hits().regions(), []);
                assert_eq!(
                    frame.buffer().row_symbols(0).as_deref(),
                    Some("            ")
                );
            } else {
                assert!(
                    frame
                        .buffer()
                        .row_symbols(u16::try_from(height - 1).unwrap())
                        .is_some_and(|row| row.contains("[ OK ]"))
                );
            }
        }
    }

    #[test]
    fn content_paints_body_beyond_terminal_coordinate_height() {
        let body = vec![Line::from("visible"); 70_001];
        let state = Cell::new(ActionRowState::new());
        let dialog = Dialog::new(&body, &[], ModalTheme::dark(Color::Cyan));
        let content = super::DialogContent::new(&"dialog".into(), &dialog, &state);
        let layout = content.layout(Constraints::new(7, 7, 0, None), &mut LayoutCx::new());
        assert_eq!(layout.size.height, 70_001);
        let mut buffer = Buffer::empty(Rect::new(0, 0, 7, 1));
        let mut frame = Frame::new(&mut buffer);
        PaintCx::new(&mut frame)
            .with_child_size(0, -70_000, layout.size, |cx| content.paint(&layout, cx));
        assert_eq!(frame.buffer().row_symbols(0).as_deref(), Some("visible"));
    }

    #[test]
    fn translated_content_routes_only_visible_action_clicks() {
        use bmux_tui::event::{MouseButton, MouseEvent, MouseEventKind};
        use bmux_tui::geometry::Point;

        let body = [Line::from("Proceed?")];
        let actions = [ActionButton::new("ok", "OK")];
        let state = Cell::new(ActionRowState::new());
        let dialog = Dialog::new(&body, &actions, ModalTheme::dark(Color::Cyan));
        let content = super::DialogContent::new(&"dialog".into(), &dialog, &state);
        let layout = content.layout(Constraints::new(12, 12, 0, None), &mut LayoutCx::new());
        let mut cx = EventCx::new(&layout);
        // The body's row, a blank row, then "[ OK ]" right-aligned at local columns 6..12.
        for (point, handled) in [
            (Point::new(12, 5), true),
            (Point::new(12, 4), false),
            (Point::new(6, 5), false),
        ] {
            let event = Event::Mouse(MouseEvent::new(
                MouseEventKind::Down(MouseButton::Left),
                point,
            ));
            let outcome = cx.with_transform(0, 0, 5, 3, Rect::new(5, 3, 12, 3), |cx| {
                content.event(&event, &layout, cx)
            });
            assert_eq!(outcome.is_handled(), handled);
        }
    }

    #[test]
    fn component_composes_modal_body_actions_and_routes_events() {
        let body = vec![Line::from("Proceed?")];
        let actions = vec![ActionButton::new("ok", "OK")];
        let state = Cell::new(ActionRowState::new());
        let dialog = Dialog::new(&body, &actions, ModalTheme::dark(Color::Cyan))
            .title("Confirm")
            .sizing(ModalSizing::fixed(Size::new(20, 7), Insets::all(0)));
        let component = DialogComponent::new("confirm", dialog, &state);
        let layout = component.layout(Constraints::new(30, 30, 10, Some(10)), &mut LayoutCx::new());
        assert!(layout.find(&"confirm.surface".into()).is_some());
        assert!(layout.find(&"confirm.body".into()).is_some());
        assert!(layout.find(&"confirm.actions".into()).is_some());

        let mut buffer = Buffer::empty(Rect::new(0, 0, 30, 10));
        let mut frame = Frame::new(&mut buffer);
        component.paint(&layout, &mut PaintCx::new(&mut frame));
        assert!((0..10).any(|row| {
            frame
                .buffer()
                .row_symbols(row)
                .is_some_and(|symbols| symbols.contains("Proceed?"))
        }));
        assert!((0..10).any(|row| {
            frame
                .buffer()
                .row_symbols(row)
                .is_some_and(|symbols| symbols.contains("[ OK ]"))
        }));

        assert!(
            component
                .event(
                    &Event::Key(KeyStroke::simple(KeyCode::Enter)),
                    &layout,
                    &mut EventCx::new(&layout),
                )
                .is_handled()
        );
    }
}
