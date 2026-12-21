//! Visible text-input box composition around [`TextInputState`].

use std::cell::RefCell;

use bmux_tui::chrome::BorderSet;
use bmux_tui::component::{
    Component, ComponentRevision, Constraints, EventCx, LayoutCx, LayoutId, LayoutNode,
};
use bmux_tui::composition::{SizeBox, Surface};
use bmux_tui::event::{Event, EventOutcome};
use bmux_tui::geometry::Insets;
use bmux_tui::paint::PaintCx;
use bmux_tui::style::{Color, Modifier, Style};

use crate::form_field::FormFieldComponent;
use crate::text_input::{TextInputComponent, TextInputPolicy, TextInputState};

/// Behavior policy for [`TextInputBoxComponent`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct TextInputBoxPolicy {
    /// Render label/help/error field chrome when configured.
    pub field_chrome: bool,
    /// Render a panel around the text content.
    pub panel_chrome: bool,
    /// Fill the control background before rendering text.
    pub background: bool,
    /// Render terminal cursor via the underlying text widget when focused.
    pub cursor: bool,
    /// Whether this input is focused.
    pub focused: bool,
    /// Whether input handling is disabled at this box layer.
    pub disabled: bool,
    /// Minimum content rows to reserve.
    pub min_rows: u16,
    /// Maximum content rows to reserve.
    pub max_rows: Option<u16>,
}

impl TextInputBoxPolicy {
    /// Bare text input: no field chrome, no panel, no background.
    #[must_use]
    pub const fn bare() -> Self {
        Self {
            field_chrome: false,
            panel_chrome: false,
            background: false,
            cursor: true,
            focused: false,
            disabled: false,
            min_rows: 1,
            max_rows: None,
        }
    }

    /// Visible text field with background and border chrome.
    #[must_use]
    pub const fn field() -> Self {
        Self {
            field_chrome: false,
            panel_chrome: true,
            background: true,
            cursor: true,
            focused: false,
            disabled: false,
            min_rows: 1,
            max_rows: None,
        }
    }

    /// Labeled field with visible text field chrome.
    #[must_use]
    pub const fn labeled_field() -> Self {
        Self {
            field_chrome: true,
            panel_chrome: true,
            background: true,
            cursor: true,
            focused: false,
            disabled: false,
            min_rows: 1,
            max_rows: None,
        }
    }

    /// Return this policy with focus updated.
    #[must_use]
    pub const fn focused(mut self, focused: bool) -> Self {
        self.focused = focused;
        self
    }

    /// Return this policy with disabled state updated.
    #[must_use]
    pub const fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// Return this policy with content row bounds updated.
    #[must_use]
    pub const fn rows(mut self, min_rows: u16, max_rows: Option<u16>) -> Self {
        self.min_rows = min_rows;
        self.max_rows = max_rows;
        self
    }
}

impl Default for TextInputBoxPolicy {
    fn default() -> Self {
        Self::field()
    }
}

/// Visual styles for [`TextInputBoxComponent`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextInputBoxStyles {
    /// Text style when enabled and unfocused.
    pub text: Style,
    /// Text style when focused.
    pub focused_text: Style,
    /// Text style when disabled.
    pub disabled_text: Style,
    /// Placeholder style.
    pub placeholder: Style,
    /// Selection style.
    pub selection: Style,
    /// Panel border style when enabled and unfocused.
    pub border: Style,
    /// Panel border style when focused.
    pub focused_border: Style,
    /// Background style when enabled and unfocused.
    pub background: Style,
    /// Background style when focused.
    pub focused_background: Style,
    /// Background style when disabled.
    pub disabled_background: Style,
}

impl Default for TextInputBoxStyles {
    fn default() -> Self {
        Self {
            text: Style::new().fg(Color::BrightWhite),
            focused_text: Style::new().fg(Color::White).add_modifier(Modifier::BOLD),
            disabled_text: Style::new().fg(Color::BrightBlack),
            placeholder: Style::new().fg(Color::BrightBlack),
            selection: Style::new().fg(Color::Black).bg(Color::Yellow),
            border: Style::new().fg(Color::BrightBlack),
            focused_border: Style::new().fg(Color::Cyan),
            background: Style::new(),
            // The terminal's own background: a forced black box reads as a hole on any
            // other terminal background.
            focused_background: Style::new(),
            disabled_background: Style::new(),
        }
    }
}

/// Private configuration assembled by [`TextInputBoxComponent`].
#[derive(Debug, Clone, PartialEq, Eq)]
struct TextInputBoxConfig<'a> {
    label: Option<&'a str>,
    required: bool,
    help: Option<&'a str>,
    error: Option<&'a str>,
    placeholder: Option<&'a str>,
    policy: TextInputBoxPolicy,
    text_policy: TextInputPolicy,
    styles: TextInputBoxStyles,
    field_styles: crate::form_field::FormFieldStyles,
    chrome: crate::theme::ComponentChrome,
    single_line: bool,
    scroll_margin: Option<u16>,
}

/// Canonical component-lifecycle text input box.
pub struct TextInputBoxComponent<'a, 'state> {
    pointer_intent: bmux_tui::pointer::PointerIntent,
    id: LayoutId,
    box_control: TextInputBoxConfig<'a>,
    state: &'state RefCell<TextInputState>,
}

impl<'a, 'state> TextInputBoxComponent<'a, 'state> {
    /// Override pointer presentation without changing input routing or mouse policy.
    #[must_use]
    pub const fn pointer_intent(mut self, intent: bmux_tui::pointer::PointerIntent) -> Self {
        self.pointer_intent = intent;
        self
    }

    /// Create a text input box with stable identity and caller-owned state.
    #[must_use]
    pub fn new(
        id: impl Into<LayoutId>,
        text_policy: TextInputPolicy,
        state: &'state RefCell<TextInputState>,
    ) -> Self {
        Self {
            id: id.into(),
            pointer_intent: bmux_tui::pointer::PointerIntent::Auto,
            box_control: TextInputBoxConfig::new(text_policy),
            state,
        }
    }

    /// Set optional label.
    #[must_use]
    pub const fn label(mut self, label: &'a str) -> Self {
        self.box_control.label = Some(label);
        self
    }

    /// Set panel border glyphs and focus effects.
    #[must_use]
    pub const fn chrome(mut self, chrome: crate::theme::ComponentChrome) -> Self {
        self.box_control.chrome = chrome;
        self
    }

    /// Set required marker visibility.
    #[must_use]
    pub const fn required(mut self, required: bool) -> Self {
        self.box_control.required = required;
        self
    }

    /// Set optional help text.
    #[must_use]
    pub const fn help(mut self, help: &'a str) -> Self {
        self.box_control.help = Some(help);
        self
    }

    /// Set optional error text.
    #[must_use]
    pub const fn error(mut self, error: &'a str) -> Self {
        self.box_control.error = Some(error);
        self
    }

    /// Set placeholder text.
    #[must_use]
    pub const fn placeholder(mut self, placeholder: &'a str) -> Self {
        self.box_control.placeholder = Some(placeholder);
        self
    }

    /// Show the text on one row that scrolls horizontally to keep the cursor
    /// in view instead of wrapping, as in an address bar or search field. The
    /// box reserves exactly one content row, ignoring the policy's row bounds.
    /// See [`TextInputComponent::single_line`].
    #[must_use]
    pub const fn single_line(mut self, single_line: bool) -> Self {
        self.box_control.single_line = single_line;
        self
    }

    /// Cells of context kept between the cursor and the edges of a
    /// [single-line](Self::single_line) row as it scrolls.
    #[must_use]
    pub const fn scroll_margin(mut self, cells: u16) -> Self {
        self.box_control.scroll_margin = Some(cells);
        self
    }

    /// Set behavior policy.
    #[must_use]
    pub const fn policy(mut self, policy: TextInputBoxPolicy) -> Self {
        self.box_control.policy = policy;
        self
    }

    /// Set visual styles.
    #[must_use]
    pub const fn styles(mut self, styles: TextInputBoxStyles) -> Self {
        self.box_control.styles = styles;
        self
    }

    /// Set the label, required marker, help and error styles of the field
    /// chrome ([`crate::theme::ComponentTheme::form_field_styles`] for a theme).
    /// An error also draws the panel border in the error style's color.
    #[must_use]
    pub const fn field_styles(mut self, styles: crate::form_field::FormFieldStyles) -> Self {
        self.box_control.field_styles = styles;
        self
    }

    fn tree(&self) -> bmux_tui::component::Element<'_> {
        let input = TextInputComponent::new(
            format!("{}.input", self.id.as_str()),
            self.state,
            &self.box_control.text_policy,
        )
        .pointer_intent(self.pointer_intent)
        .style(self.box_control.text_style())
        .selection_style(self.box_control.styles.selection)
        .focused(self.box_control.policy.cursor && self.box_control.policy.focused)
        .disabled(self.box_control.policy.disabled)
        .single_line(self.box_control.single_line);
        let input = match self.box_control.scroll_margin {
            Some(cells) => input.scroll_margin(cells),
            None => input,
        };
        let input = if let Some(placeholder) = self.box_control.placeholder {
            input.placeholder(placeholder, self.box_control.styles.placeholder)
        } else {
            input
        };
        let (min_rows, max_rows) = if self.box_control.single_line {
            (1, 1)
        } else {
            (
                self.box_control.policy.min_rows,
                self.box_control.policy.max_rows.unwrap_or(u16::MAX),
            )
        };
        let bounded = SizeBox::new(input)
            .id(format!("{}.rows", self.id.as_str()))
            .min_height(u64::from(min_rows))
            .max_height(u64::from(max_rows));
        let control = if self.box_control.policy.panel_chrome {
            let mut surface = Surface::new(bounded)
                .id(format!("{}.surface", self.id.as_str()))
                .padding(Insets::new(0, 1, 0, 1));
            if self.box_control.policy.background {
                surface = surface.background(self.box_control.background_style());
            }
            let focused = self.box_control.policy.focused;
            let mut border = if focused {
                self.box_control.styles.focused_border
            } else {
                self.box_control.styles.border
            };
            // An invalid field says so with its border too, beside the message below it.
            if self.box_control.error.is_some()
                && let Some(error) = self.box_control.field_styles.error.fg
            {
                border.fg = Some(error);
            }
            surface = surface.border(self.box_control.chrome.border(
                BorderSet::SINGLE,
                border,
                focused,
            ));
            bmux_tui::component::Element::new(surface)
        } else {
            bmux_tui::component::Element::new(bounded)
        };
        if self.box_control.policy.field_chrome {
            let mut field = FormFieldComponent::new(
                self.id.clone(),
                self.box_control.label.unwrap_or_default(),
                control,
            )
            .required(self.box_control.required)
            .styles(self.box_control.field_styles);
            if let Some(help) = self.box_control.help {
                field = field.help(help);
            }
            if let Some(error) = self.box_control.error {
                field = field.error(error);
            }
            bmux_tui::component::Element::new(field)
        } else {
            control
        }
    }
}

impl Component for TextInputBoxComponent<'_, '_> {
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

impl TextInputBoxConfig<'_> {
    /// Create a text input box using the supplied text-edit policy.
    #[must_use]
    pub fn new(text_policy: TextInputPolicy) -> Self {
        Self {
            label: None,
            required: false,
            help: None,
            error: None,
            placeholder: None,
            policy: TextInputBoxPolicy::default(),
            text_policy,
            styles: TextInputBoxStyles::default(),
            field_styles: crate::form_field::FormFieldStyles::DEFAULT,
            chrome: crate::theme::ComponentChrome::DEFAULT,
            single_line: false,
            scroll_margin: None,
        }
    }

    const fn background_style(&self) -> Style {
        if self.policy.disabled {
            self.styles.disabled_background
        } else if self.policy.focused {
            self.styles.focused_background
        } else {
            self.styles.background
        }
    }

    const fn text_style(&self) -> Style {
        if self.policy.disabled {
            self.styles.disabled_text
        } else if self.policy.focused {
            self.styles.focused_text
        } else {
            self.styles.text
        }
    }
}

impl crate::theme::ComponentTheme {
    /// Convert this semantic component theme into [`TextInputBoxStyles`].
    #[must_use]
    pub fn text_input_box_styles(self) -> TextInputBoxStyles {
        TextInputBoxStyles::from(self)
    }
}

impl From<crate::theme::ComponentTheme> for TextInputBoxStyles {
    fn from(theme: crate::theme::ComponentTheme) -> Self {
        let theme = theme.for_surface(crate::theme::ComponentSurfaceDepth::Normal);
        Self {
            text: theme.text,
            focused_text: theme.text.add_modifier(bmux_tui::style::Modifier::BOLD),
            disabled_text: theme.disabled,
            placeholder: theme.muted,
            selection: theme.selected,
            border: theme.border,
            focused_border: theme.border_focused,
            background: theme.surfaces.normal,
            focused_background: theme.surfaces.normal,
            disabled_background: theme.surfaces.normal,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use bmux_text_edit::{SelectionMode, TextEditBuffer, TextMotion};
    use bmux_tui::buffer::Buffer;
    use bmux_tui::component::{Component, Constraints, EventCx, LayoutCx};
    use bmux_tui::event::{Event, EventOutcome};
    use bmux_tui::frame::Frame;
    use bmux_tui::geometry::Rect;
    use bmux_tui::paint::PaintCx;

    use super::{TextInputBoxComponent, TextInputBoxPolicy, TextInputBoxStyles};
    use crate::text_input::{TextInputPolicy, TextInputState};

    fn paint(
        component: &impl Component,
        width: u16,
        height: u16,
    ) -> (
        Buffer,
        bmux_tui::component::LayoutNode,
        Option<bmux_tui::frame::Cursor>,
        Vec<bmux_tui::hit::HitRegion>,
        Vec<bmux_tui::semantic::SemanticRegion>,
    ) {
        let layout = component.layout(
            Constraints::tight(bmux_tui::geometry::Size::new(width, height)),
            &mut LayoutCx::new(),
        );
        let mut buffer = Buffer::empty(Rect::new(0, 0, width, height));
        let mut frame = Frame::new(&mut buffer);
        component.paint(&layout, &mut PaintCx::new(&mut frame));
        let cursor = frame.cursor();
        let hits = frame.hits().regions().to_vec();
        let semantics = frame.semantics().regions().to_vec();
        drop(frame);
        (buffer, layout, cursor, hits, semantics)
    }

    #[test]
    fn pointer_override_invalidates_paint_without_remeasuring_layout() {
        use bmux_tui::pointer::{PointerIntent, PointerShape};

        let state = RefCell::new(TextInputState::default());
        let policy = TextInputPolicy::chat_composer();
        let component = TextInputBoxComponent::new("composer", policy, &state)
            .label("Message")
            .required(true)
            .help("Markdown supported")
            .placeholder("Type a message")
            .policy(
                TextInputBoxPolicy::labeled_field()
                    .focused(true)
                    .rows(2, Some(2)),
            );
        let original = component.revision();
        let component = component.pointer_intent(PointerIntent::Hidden);
        assert_eq!(component.pointer_intent, PointerIntent::Hidden);
        let hidden = component.revision();
        assert_eq!(original.layout, hidden.layout);
        assert_ne!(original.paint, hidden.paint);
        let component = component.pointer_intent(PointerIntent::Shape(PointerShape::Crosshair));
        assert_eq!(
            component.pointer_intent,
            PointerIntent::Shape(PointerShape::Crosshair)
        );
        assert_ne!(hidden.paint, component.revision().paint);
    }

    #[test]
    fn component_renders_bare_text_input() {
        let state = RefCell::new(TextInputState::new(TextEditBuffer::from_text("Ada")));
        let component =
            TextInputBoxComponent::new("name", TextInputPolicy::chat_composer(), &state)
                .policy(TextInputBoxPolicy::bare().focused(true));

        let (buffer, _, _, _, _) = paint(&component, 8, 1);

        assert_eq!(buffer.row_symbols(0).as_deref(), Some("Ada     "));
        assert_eq!(state.borrow().content_area(), Rect::new(0, 0, 8, 1));
    }

    #[test]
    fn component_renders_visible_focused_field() {
        let state = RefCell::new(TextInputState::new(TextEditBuffer::from_text("Ada")));
        let component =
            TextInputBoxComponent::new("name", TextInputPolicy::chat_composer(), &state)
                .policy(TextInputBoxPolicy::field().focused(true));

        let (buffer, _, _, _, _) = paint(&component, 12, 3);

        assert_eq!(buffer.row_symbols(0).as_deref(), Some("┌──────────┐"));
        assert_eq!(buffer.row_symbols(1).as_deref(), Some("│ Ada      │"));
        assert_eq!(state.borrow().content_area(), Rect::new(0, 0, 8, 1));
    }

    #[test]
    fn component_composes_field_surface_and_input_through_runtime() {
        let state = RefCell::new(TextInputState::default());
        let policy = TextInputPolicy::chat_composer();
        let component = TextInputBoxComponent::new("composer", policy, &state)
            .label("Message")
            .required(true)
            .help("Markdown supported")
            .placeholder("Type a message")
            .policy(
                TextInputBoxPolicy::labeled_field()
                    .focused(true)
                    .rows(2, Some(2)),
            );
        let (_, layout, _, _, _) = paint(&component, 24, 8);
        assert!(layout.find(&"composer".into()).is_some());
        assert!(layout.find(&"composer.surface".into()).is_some());
        assert!(layout.find(&"composer.input".into()).is_some());
        assert_eq!(
            component.event(
                &Event::Paste("hello".to_owned()),
                &layout,
                &mut EventCx::new(&layout),
            ),
            EventOutcome::Redraw
        );
        assert_eq!(state.borrow().buffer().text(), "hello");
    }

    #[test]
    fn focused_box_projects_cursor_hit_and_semantics_from_the_input_layout() {
        let state = RefCell::new(TextInputState::new(TextEditBuffer::from_text("Ada")));
        let component =
            TextInputBoxComponent::new("name", TextInputPolicy::chat_composer(), &state)
                .policy(TextInputBoxPolicy::field().focused(true));

        let (_, layout, cursor, hits, semantics) = paint(&component, 12, 3);
        let input = layout.find(&"name.input".into()).expect("input layout");

        assert_eq!(input.size.height, 1);
        assert_eq!(
            cursor,
            Some(bmux_tui::frame::Cursor::visible(
                bmux_tui::geometry::Point::new(5, 1)
            ))
        );
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id.as_str(), "name.input");
        assert_eq!(hits[0].area, Rect::new(2, 1, 8, 1));
        assert_eq!(semantics.len(), 1);
        assert_eq!(semantics[0].id, "name.input");
        assert_eq!(semantics[0].role, "text-input");
        assert_eq!(semantics[0].area, hits[0].area);
    }

    #[test]
    fn box_projects_selection_style_through_nested_wrapped_geometry() {
        let selection_style = bmux_tui::style::Style::new()
            .fg(bmux_tui::style::Color::Black)
            .bg(bmux_tui::style::Color::Yellow);
        let mut buffer = TextEditBuffer::from_text("ab🙂cd");
        buffer.move_cursor(TextMotion::Start);
        buffer.move_cursor_with_selection(TextMotion::Right, SelectionMode::Extend);
        buffer.move_cursor_with_selection(TextMotion::Right, SelectionMode::Extend);
        let state = RefCell::new(TextInputState::new(buffer));
        let component =
            TextInputBoxComponent::new("message", TextInputPolicy::chat_composer(), &state)
                .policy(TextInputBoxPolicy::field().focused(true).rows(2, Some(2)))
                .styles(TextInputBoxStyles {
                    selection: selection_style,
                    ..TextInputBoxStyles::default()
                });

        let (buffer, layout, cursor, _, _) = paint(&component, 8, 4);
        let input = layout.find(&"message.input".into()).expect("input layout");

        assert_eq!(input.size.height, 2);
        assert_eq!(buffer.row_symbols(1).as_deref(), Some("│ ab🙂 │"));
        assert_eq!(buffer.row_symbols(2).as_deref(), Some("│ cd   │"));
        let selected_a = buffer
            .get(bmux_tui::geometry::Point::new(2, 1))
            .map(|cell| cell.style)
            .expect("selected a cell");
        let selected_b = buffer
            .get(bmux_tui::geometry::Point::new(3, 1))
            .map(|cell| cell.style)
            .expect("selected b cell");
        assert_eq!(selected_a.fg, selection_style.fg);
        assert_eq!(selected_a.bg, selection_style.bg);
        assert_eq!(selected_b.fg, selection_style.fg);
        assert_eq!(selected_b.bg, selection_style.bg);
        assert_eq!(
            cursor,
            Some(bmux_tui::frame::Cursor::visible(
                bmux_tui::geometry::Point::new(4, 1)
            ))
        );
    }

    #[test]
    fn masked_state_renders_glyphs_through_labeled_field_chrome() {
        use crate::text_input::TextInputMask;

        let state = RefCell::new(
            TextInputState::new(TextEditBuffer::from_text("sk-123"))
                .with_mask(TextInputMask::bullets()),
        );
        let component =
            TextInputBoxComponent::new("api-key", TextInputPolicy::secret_field(), &state)
                .label("API key")
                .placeholder("paste key")
                .policy(TextInputBoxPolicy::labeled_field().focused(true));
        let (buffer, layout, cursor, _, _) = paint(&component, 14, 5);
        let rows: Vec<String> = (0..5)
            .map(|row| buffer.row_symbols(row).unwrap_or_default())
            .collect();
        assert!(rows.iter().any(|row| row.contains("API key")), "{rows:?}");
        assert!(
            rows.iter().any(|row| row.contains("│ ••••••     │")),
            "{rows:?}"
        );
        assert!(!rows.iter().any(|row| row.contains("sk-")), "{rows:?}");

        assert_eq!(
            component.event(
                &Event::Paste("456".to_owned()),
                &layout,
                &mut EventCx::new(&layout),
            ),
            EventOutcome::Redraw
        );
        assert_eq!(state.borrow().buffer().text(), "sk-123456");
        let (buffer, _, _, _, _) = paint(&component, 14, 5);
        assert!((0..5).any(|row| {
            buffer
                .row_symbols(row)
                .is_some_and(|row| row.contains("│ •••••••••  │"))
        }));
        assert!(cursor.is_some());
    }

    #[test]
    fn disabled_component_ignores_events() {
        let state = RefCell::new(TextInputState::default());
        let component =
            TextInputBoxComponent::new("disabled", TextInputPolicy::chat_composer(), &state)
                .policy(TextInputBoxPolicy::field().disabled(true));
        let (_, layout, _, _, _) = paint(&component, 12, 3);

        assert_eq!(
            component.event(
                &Event::Paste("ignored".to_owned()),
                &layout,
                &mut EventCx::new(&layout),
            ),
            EventOutcome::Ignored
        );
        assert!(state.borrow().buffer().is_empty());
    }

    fn single_line_box(
        state: &RefCell<TextInputState>,
        policy: TextInputBoxPolicy,
    ) -> TextInputBoxComponent<'_, '_> {
        TextInputBoxComponent::new("url", TextInputPolicy::chat_composer(), state)
            .placeholder("Search or enter address")
            .single_line(true)
            .policy(policy.focused(true))
    }

    fn event(component: &impl Component, width: u16, height: u16, event: &Event) -> EventOutcome {
        let (_, layout, _, _, _) = paint(component, width, height);
        component.event(event, &layout, &mut EventCx::new(&layout))
    }

    fn key(code: bmux_keyboard::KeyCode) -> Event {
        Event::Key(bmux_keyboard::KeyStroke::simple(code))
    }

    fn mouse(kind: bmux_tui::event::MouseEventKind, x: u16) -> Event {
        Event::Mouse(bmux_tui::event::MouseEvent::new(
            kind,
            bmux_tui::geometry::Point::new(x, 0),
        ))
    }

    fn cursor_x(cursor: Option<&bmux_tui::frame::Cursor>) -> Option<u16> {
        Some(cursor?.position.x)
    }

    #[test]
    fn single_line_box_scrolls_a_long_line_to_keep_the_cursor_at_its_end() {
        let state = RefCell::new(TextInputState::new(TextEditBuffer::from_text(
            "https://example.com/a/very/long/path",
        )));
        let component = single_line_box(&state, TextInputBoxPolicy::bare());

        let (buffer, layout, cursor, _, _) = paint(&component, 10, 1);

        assert_eq!(
            layout.find(&"url.input".into()).map(|n| n.size.height),
            Some(1)
        );
        // The cursor sits on the cell after the text, the row's last cell.
        assert_eq!(buffer.row_symbols(0).as_deref(), Some("long/path "));
        assert_eq!(cursor_x(cursor.as_ref()), Some(9));
        assert_eq!(state.borrow().horizontal_scroll(), 27);
    }

    #[test]
    fn single_line_box_ignores_row_bounds_and_never_wraps() {
        let state = RefCell::new(TextInputState::new(TextEditBuffer::from_text(
            "abcdefghijklmnop",
        )));
        let component = single_line_box(&state, TextInputBoxPolicy::field().rows(2, Some(4)));

        let (buffer, layout, _, _, _) = paint(&component, 12, 6);

        assert_eq!(
            layout.find(&"url.input".into()).map(|n| n.size.height),
            Some(1)
        );
        assert_eq!(buffer.row_symbols(1).as_deref(), Some("│ jklmnop  │"));
        assert_eq!(buffer.row_symbols(2).as_deref(), Some("│          │"));
    }

    #[test]
    fn single_line_scroll_moves_only_when_the_cursor_nears_an_edge() {
        let state = RefCell::new(TextInputState::new(TextEditBuffer::from_text(
            "0123456789abcdefghij",
        )));
        let component = single_line_box(&state, TextInputBoxPolicy::bare()).scroll_margin(2);
        let _ = paint(&component, 8, 1);
        assert_eq!(state.borrow().horizontal_scroll(), 13);

        // Moving left inside the view keeps the scroll until the margin.
        for _ in 0..5 {
            event(&component, 8, 1, &key(bmux_keyboard::KeyCode::Left));
        }
        assert_eq!(state.borrow().horizontal_scroll(), 13);
        let (buffer, _, cursor, _, _) = paint(&component, 8, 1);
        assert_eq!(buffer.row_symbols(0).as_deref(), Some("defghij "));
        assert_eq!(cursor_x(cursor.as_ref()), Some(2));

        event(&component, 8, 1, &key(bmux_keyboard::KeyCode::Left));
        assert_eq!(state.borrow().horizontal_scroll(), 12);
        let (buffer, _, cursor, _, _) = paint(&component, 8, 1);
        assert_eq!(buffer.row_symbols(0).as_deref(), Some("cdefghij"));
        assert_eq!(cursor_x(cursor.as_ref()), Some(2));

        event(&component, 8, 1, &key(bmux_keyboard::KeyCode::Home));
        let (buffer, _, cursor, _, _) = paint(&component, 8, 1);
        assert_eq!(state.borrow().horizontal_scroll(), 0);
        assert_eq!(buffer.row_symbols(0).as_deref(), Some("01234567"));
        assert_eq!(cursor_x(cursor.as_ref()), Some(0));

        // Deleting from the end pulls the view back so no empty space trails.
        event(&component, 8, 1, &key(bmux_keyboard::KeyCode::End));
        for _ in 0..15 {
            event(&component, 8, 1, &key(bmux_keyboard::KeyCode::Backspace));
        }
        let (buffer, _, cursor, _, _) = paint(&component, 8, 1);
        assert_eq!(state.borrow().horizontal_scroll(), 0);
        assert_eq!(buffer.row_symbols(0).as_deref(), Some("01234   "));
        assert_eq!(cursor_x(cursor.as_ref()), Some(5));
    }

    #[test]
    fn single_line_scroll_never_cuts_a_wide_grapheme_at_the_left_edge() {
        let state = RefCell::new(TextInputState::new(TextEditBuffer::from_text(
            "a界界界界界b",
        )));
        let component = single_line_box(&state, TextInputBoxPolicy::bare()).scroll_margin(0);

        let (buffer, _, cursor, _, _) = paint(&component, 5, 1);

        // Width 12 plus the cursor cell is 13: a raw offset of 8 falls inside
        // the wide grapheme at 7, so the view starts at the next one, column 9.
        assert_eq!(state.borrow().horizontal_scroll(), 9);
        assert_eq!(buffer.row_symbols(0).as_deref(), Some("界b  "));
        assert_eq!(cursor_x(cursor.as_ref()), Some(3));

        for _ in 0..3 {
            event(&component, 5, 1, &key(bmux_keyboard::KeyCode::Left));
        }
        let (buffer, _, cursor, _, _) = paint(&component, 5, 1);
        assert_eq!(state.borrow().horizontal_scroll(), 7);
        assert_eq!(buffer.row_symbols(0).as_deref(), Some("界界b"));
        assert_eq!(cursor_x(cursor.as_ref()), Some(0));
    }

    #[test]
    fn single_line_click_maps_through_the_scrolled_view() {
        use bmux_tui::event::{MouseButton, MouseEventKind};

        let state = RefCell::new(TextInputState::new(TextEditBuffer::from_text(
            "0123456789abcdefghij",
        )));
        let component = single_line_box(&state, TextInputBoxPolicy::bare()).scroll_margin(0);
        let _ = paint(&component, 8, 1);
        assert_eq!(state.borrow().horizontal_scroll(), 13);

        // Cell 2 shows column 15, "f".
        event(
            &component,
            8,
            1,
            &mouse(MouseEventKind::Down(MouseButton::Left), 2),
        );
        event(
            &component,
            8,
            1,
            &mouse(MouseEventKind::Up(MouseButton::Left), 2),
        );
        assert_eq!(state.borrow().buffer().cursor_byte_index(), 15);
        assert_eq!(state.borrow().horizontal_scroll(), 13);
    }

    #[test]
    fn single_line_drag_past_the_right_edge_selects_and_scrolls() {
        use bmux_tui::event::{MouseButton, MouseEventKind};

        let mut text = TextEditBuffer::from_text("0123456789abcdefghij");
        text.move_cursor(TextMotion::Start);
        let state = RefCell::new(TextInputState::new(text));
        let component = single_line_box(&state, TextInputBoxPolicy::bare()).scroll_margin(0);
        event(
            &component,
            8,
            1,
            &mouse(MouseEventKind::Down(MouseButton::Left), 2),
        );
        // Each drag step past the edge reaches one column beyond the view.
        for _ in 0..3 {
            event(
                &component,
                8,
                1,
                &mouse(MouseEventKind::Drag(MouseButton::Left), 9),
            );
        }

        assert_eq!(state.borrow().horizontal_scroll(), 3);
        assert_eq!(
            state.borrow().buffer().selected_text().as_deref(),
            Some("23456789")
        );
        let (buffer, _, cursor, _, _) = paint(&component, 8, 1);
        assert_eq!(buffer.row_symbols(0).as_deref(), Some("3456789a"));
        assert_eq!(cursor_x(cursor.as_ref()), Some(7));
    }

    #[test]
    fn single_line_selection_is_highlighted_in_the_scrolled_view() {
        let selection_style = bmux_tui::style::Style::new()
            .fg(bmux_tui::style::Color::Black)
            .bg(bmux_tui::style::Color::Yellow);
        let mut buffer = TextEditBuffer::from_text("0123456789abcdefghij");
        buffer.move_cursor_with_selection(TextMotion::Left, SelectionMode::Extend);
        buffer.move_cursor_with_selection(TextMotion::Left, SelectionMode::Extend);
        let state = RefCell::new(TextInputState::new(buffer));
        let component = single_line_box(&state, TextInputBoxPolicy::bare())
            .scroll_margin(0)
            .styles(TextInputBoxStyles {
                selection: selection_style,
                ..TextInputBoxStyles::default()
            });

        let (buffer, _, _, _, _) = paint(&component, 8, 1);

        assert_eq!(buffer.row_symbols(0).as_deref(), Some("defghij "));
        let style_at = |x: u16| {
            buffer
                .get(bmux_tui::geometry::Point::new(x, 0))
                .map(|cell| cell.style.bg)
                .expect("cell")
        };
        assert_eq!(style_at(4), None);
        assert_eq!(style_at(5), selection_style.bg);
        assert_eq!(style_at(6), selection_style.bg);
        assert_eq!(style_at(7), None);
    }

    #[test]
    fn single_line_box_shows_its_placeholder_when_empty() {
        let state = RefCell::new(TextInputState::default());
        let component = single_line_box(&state, TextInputBoxPolicy::bare());

        let (buffer, _, cursor, _, _) = paint(&component, 10, 1);

        assert_eq!(buffer.row_symbols(0).as_deref(), Some("Search or "));
        assert_eq!(cursor_x(cursor.as_ref()), Some(0));
        assert_eq!(state.borrow().horizontal_scroll(), 0);
    }

    #[test]
    fn masked_single_line_box_scrolls_its_glyphs() {
        use crate::text_input::TextInputMask;

        let state = RefCell::new(
            TextInputState::new(TextEditBuffer::from_text("sk-0123456789"))
                .with_mask(TextInputMask::bullets()),
        );
        let component = TextInputBoxComponent::new("key", TextInputPolicy::secret_field(), &state)
            .single_line(true)
            .policy(TextInputBoxPolicy::bare().focused(true));

        let (buffer, _, cursor, _, _) = paint(&component, 6, 1);

        assert_eq!(buffer.row_symbols(0).as_deref(), Some("••••• "));
        assert_eq!(cursor_x(cursor.as_ref()), Some(5));
    }

    #[test]
    fn component_respects_max_content_rows() {
        let state = RefCell::new(TextInputState::new(TextEditBuffer::from_text(
            "one\ntwo\nthree",
        )));
        let component =
            TextInputBoxComponent::new("bounded", TextInputPolicy::chat_composer(), &state)
                .policy(TextInputBoxPolicy::field().rows(1, Some(2)));

        let (_, layout, _, _, _) = paint(&component, 16, 8);
        let input = layout.find(&"bounded.input".into()).expect("input layout");

        assert_eq!(input.size.height, 2);
        assert_eq!(state.borrow().content_area().height, 2);
    }
}
