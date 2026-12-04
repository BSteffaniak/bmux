//! Caller-owned rename state mounted through the neutral component viewport.
//!
//! Edits that depend on where the editor is drawn (pointer selection, keys
//! that scroll it) take the viewport it is drawn in now; the caller computes
//! it from the same state it paints from.
use bmux_plugin::component_viewport::ComponentViewport;
use bmux_text_edit::TextEditBuffer;
use bmux_tui::{
    component::{ChildLayout, LayoutNode, LogicalSize},
    event::{Event, MouseButton, MouseEvent, MouseEventKind},
    geometry::{Point, Rect},
    style::Modifier,
};
use bmux_tui_components::scroll_view::{ScrollView, ScrollViewState};
use bmux_tui_components::text_input::{TextInputComponent, TextInputPolicy, TextInputState};
use std::cell::RefCell;
use std::ops::{Deref, DerefMut};

#[derive(Debug, Clone, Default)]
pub struct RenameInput {
    state: TextInputState,
}
impl From<TextEditBuffer> for RenameInput {
    fn from(buffer: TextEditBuffer) -> Self {
        Self {
            state: TextInputState::new(buffer),
        }
    }
}
impl Deref for RenameInput {
    type Target = TextEditBuffer;
    fn deref(&self) -> &Self::Target {
        self.state.buffer()
    }
}
impl DerefMut for RenameInput {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.state.buffer_mut()
    }
}

const fn policy() -> TextInputPolicy {
    let mut policy = TextInputPolicy::chat_composer();
    policy.viewport.max_rows = Some(1);
    policy.viewport.auto_scroll_to_cursor = false;
    policy
}

impl RenameInput {
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// Run `event` through the editor drawn in `viewport`.
    pub fn dispatch(&mut self, viewport: Option<&ComponentViewport>, event: &Event) {
        let Some(viewport) = viewport else {
            return;
        };
        let state = RefCell::new(self.state.clone());
        let policy = policy();
        let component = TextInputComponent::new("rename", &state, &policy).focused(true);
        viewport.event(&component, event);
        let next = state.into_inner();
        // Permit navigation and repair of existing oversized names, but never
        // let an edit grow them beyond the normal input bound.
        if next.buffer().text().len() <= self.state.buffer().text().len().max(4096)
            && !next.buffer().text().contains(['\n', '\r'])
        {
            self.state = next;
        }
    }
}

/// A left-button press, drag or release in the editor drawn in `viewport`:
/// whether the editor took it.
pub fn pointer(
    input: &mut RenameInput,
    viewport: Option<&ComponentViewport>,
    pointer: &bmux_plugin_ui::Pointer,
) -> bool {
    use bmux_plugin::{AttachPointerButton, AttachPointerPhase};
    if viewport.is_none()
        || pointer
            .button
            .is_some_and(|button| button != AttachPointerButton::Left)
    {
        return false;
    }
    let kind = match pointer.phase {
        AttachPointerPhase::Down => MouseEventKind::Down(MouseButton::Left),
        AttachPointerPhase::Drag => MouseEventKind::Drag(MouseButton::Left),
        AttachPointerPhase::Up => MouseEventKind::Up(MouseButton::Left),
        _ => return false,
    };
    input.dispatch(
        viewport,
        &Event::Mouse(MouseEvent::new(kind, Point::new(pointer.col, pointer.row))),
    );
    true
}

/// Text pasted into the editor drawn in `viewport`.
pub fn paste(input: &mut RenameInput, viewport: Option<&ComponentViewport>, text: &str) {
    input.dispatch(viewport, &Event::Paste(text.to_string()));
}

pub fn key(
    input: &mut RenameInput,
    viewport: Option<&ComponentViewport>,
    key: &str,
    modifiers: bmux_plugin::AttachInputModifiers,
) {
    let stroke = if key.chars().count() == 1 {
        bmux_keyboard::KeyStroke::simple(bmux_keyboard::KeyCode::Char(
            key.chars().next().unwrap_or_default(),
        ))
    } else {
        let Ok(stroke) = bmux_keyboard::parse_key_stroke(key) else {
            return;
        };
        stroke
    };
    let mut stroke = stroke;
    stroke.modifiers = bmux_keyboard::Modifiers {
        ctrl: modifiers.control,
        alt: modifiers.alt,
        shift: modifiers.shift,
        super_key: modifiers.super_key,
        hyper: modifiers.hyper,
        meta: modifiers.meta,
    };
    input.dispatch(viewport, &Event::Key(stroke));
}

/// What the editor paints in a row: its cells, where its caret is (the
/// host draws the real terminal cursor there) and the viewport it is drawn in.
pub struct Painted {
    pub ops: Vec<bmux_plugin::RenderOp>,
    pub caret: Option<u16>,
    pub viewport: Option<ComponentViewport>,
}

pub fn paint(
    input: &RenameInput,
    width: u16,
    x: u16,
    y: u16,
    style: bmux_plugin::RenderStyle,
) -> Painted {
    let nothing = Painted {
        ops: Vec::new(),
        caret: None,
        viewport: None,
    };
    if width == 0 {
        return nothing;
    }
    let content_width =
        u64::try_from(bmux_cell_geometry::display_width(input.text()).saturating_add(1))
            .unwrap_or(u64::MAX)
            .max(u64::from(width));
    let selected_all = input
        .selection()
        .is_some_and(|range| range.start == 0 && range.end == input.text().len());
    let cursor_col = bmux_cell_geometry::display_width(&input.text()[..input.cursor_byte_index()]);
    let content = LayoutNode::leaf("rename".into(), LogicalSize::new(content_width, 1));
    let layout = LayoutNode::with_children(
        "rename.viewport".into(),
        LogicalSize::new(u64::from(width), 1),
        vec![ChildLayout::new(0, 0, content)],
    );
    let mut scroll = ScrollViewState::new();
    if !selected_all {
        ScrollView::ensure_horizontal_visible(&layout, &mut scroll, cursor_col as u64, 1);
    }
    let mut offset = usize::try_from(scroll.horizontal_offset()).unwrap_or(usize::MAX);
    let mut boundary = 0;
    for grapheme in bmux_unicode_segmentation::graphemes(input.text()) {
        let next = boundary + bmux_cell_geometry::grapheme_width(grapheme);
        if next > offset {
            offset = boundary;
            break;
        }
        boundary = next;
    }
    let viewport = ComponentViewport::with_logical_offset(
        LayoutNode::leaf("rename".into(), LogicalSize::new(content_width, 1)),
        Rect::new(x, y, width, 1),
        u64::try_from(offset).unwrap_or(u64::MAX),
        0,
    );
    let Some(viewport) = viewport else {
        return nothing;
    };
    let state = RefCell::new(input.state.clone());
    let policy = policy();
    let component = TextInputComponent::new("rename", &state, &policy).focused(true);
    let painted = viewport.paint(&component);
    let mut ops = Vec::new();
    for col in 0..width {
        let Some(cell) = painted.buffer.get(Point::new(col, 0)) else {
            continue;
        };
        if cell.is_wide_continuation()
            || usize::from(col) + bmux_cell_geometry::display_width(cell.symbol.as_str())
                > usize::from(width)
        {
            continue;
        }
        let reversed = cell.style.modifiers.contains(Modifier::REVERSED);
        ops.push(bmux_plugin::RenderOp::text_run(
            x.saturating_add(col),
            y,
            cell.symbol.clone(),
            if reversed { style.reverse() } else { style },
        ));
    }
    Painted {
        ops,
        caret: painted
            .cursor
            .filter(|cursor| cursor.visible)
            .map(|cursor| cursor.position.x),
        viewport: Some(viewport),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mounted(text: &str) -> (RenameInput, Option<ComponentViewport>) {
        let mut input: RenameInput = TextEditBuffer::from_text(text).into();
        input.select_all();
        let viewport = paint(&input, 20, 7, 0, bmux_plugin::RenderStyle::default()).viewport;
        (input, viewport)
    }
    fn mouse(
        input: &mut RenameInput,
        viewport: Option<&ComponentViewport>,
        kind: MouseEventKind,
        col: u16,
    ) {
        input.dispatch(
            viewport,
            &Event::Mouse(MouseEvent::new(kind, Point::new(col, 0))),
        );
    }

    #[test]
    fn rename_cursor_scrolls_to_the_painted_cell_after_lam_alef() {
        let input = TextEditBuffer::from_text("لا").into();
        let painted = paint(&input, 2, 7, 0, bmux_plugin::RenderStyle::default());
        assert!(painted.ops.iter().any(
            |op| matches!(op, bmux_plugin::RenderOp::TextRun { x: 7, text, .. } if text == "ا")
        ));
        // The host draws the real cursor in the cell after the text.
        assert_eq!(painted.caret, Some(8));
    }

    #[test]
    fn the_editor_paints_on_the_row_it_is_given() {
        let input: RenameInput = TextEditBuffer::from_text("name").into();
        let painted = paint(&input, 6, 3, 2, bmux_plugin::RenderStyle::default());
        assert_ne!(painted.ops, []);
        assert!(
            painted
                .ops
                .iter()
                .all(|op| matches!(op, bmux_plugin::RenderOp::TextRun { y: 2, .. })),
            "{:?}",
            painted.ops
        );
        assert_eq!(
            painted.viewport.unwrap().visible_rect(),
            Rect::new(3, 2, 6, 1)
        );
    }

    #[test]
    fn long_input_reveals_and_targets_its_suffix() {
        let mut input: RenameInput =
            TextEditBuffer::from_text(format!("{}end", "x".repeat(70_000))).into();
        let viewport = paint(&input, 4, 7, 0, bmux_plugin::RenderStyle::default())
            .viewport
            .unwrap();
        let state = RefCell::new(input.state.clone());
        let policy = policy();
        let component = TextInputComponent::new("rename", &state, &policy).focused(true);
        let painted = viewport.paint(&component);
        let row: String = painted
            .buffer
            .cells()
            .iter()
            .map(|cell| cell.symbol.as_str())
            .collect();
        assert_eq!(row, "end ");
        assert_eq!(painted.cursor.unwrap().position.x, 10);
        assert_eq!(painted.hits.len(), 1);
        mouse(
            &mut input,
            Some(&viewport),
            MouseEventKind::Down(MouseButton::Left),
            8,
        );
        assert_eq!(input.cursor_byte_index(), 70_001);
        mouse(
            &mut input,
            Some(&viewport),
            MouseEventKind::Drag(MouseButton::Left),
            10,
        );
        assert_eq!(input.selected_text().as_deref(), Some("nd"));
        mouse(
            &mut input,
            Some(&viewport),
            MouseEventKind::Up(MouseButton::Left),
            10,
        );
        assert!(!input.state.mouse_selection_active());
    }

    #[test]
    fn double_click_and_drag_use_persistent_component_state() {
        let (mut input, viewport) = mounted("hello world");
        let viewport = viewport.as_ref();
        mouse(
            &mut input,
            viewport,
            MouseEventKind::Down(MouseButton::Left),
            9,
        );
        mouse(
            &mut input,
            viewport,
            MouseEventKind::Up(MouseButton::Left),
            9,
        );
        assert_eq!(input.cursor_byte_index(), 2);
        mouse(
            &mut input,
            viewport,
            MouseEventKind::Down(MouseButton::Left),
            9,
        );
        assert_eq!(input.selected_text().as_deref(), Some("hello"));
        mouse(
            &mut input,
            viewport,
            MouseEventKind::Drag(MouseButton::Left),
            17,
        );
        assert_eq!(input.selected_text().as_deref(), Some("hello world"));
        mouse(
            &mut input,
            viewport,
            MouseEventKind::Up(MouseButton::Left),
            17,
        );
        assert!(!input.state.mouse_selection_active());
    }

    #[test]
    fn word_keys_paste_and_cancel_preserve_single_line_policy() {
        let (mut input, viewport) = mounted("hello world");
        let viewport = viewport.as_ref();
        key(
            &mut input,
            viewport,
            "right",
            bmux_plugin::AttachInputModifiers::default(),
        );
        key(
            &mut input,
            viewport,
            "backspace",
            bmux_plugin::AttachInputModifiers {
                alt: true,
                ..bmux_plugin::AttachInputModifiers::default()
            },
        );
        assert_eq!(input.text(), "hello ");
        paste(&mut input, viewport, "界");
        assert_eq!(input.text(), "hello 界");
        paste(&mut input, viewport, "bad\nline");
        assert_eq!(input.text(), "hello 界");
        input.clear();
        assert!(!input.state.mouse_selection_active());
    }
}
