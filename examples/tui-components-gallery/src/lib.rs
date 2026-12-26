use std::cell::{Cell, RefCell};
use std::time::Instant;

use bmux_text_edit::TextEditBuffer;
use bmux_tui::buffer::Buffer;
use bmux_tui::component::{Component, Constraints, EventCx, LayoutCx, LogicalSize};
use bmux_tui::composition::TextBlock;
use bmux_tui::event::Event;
use bmux_tui::frame::Frame;
use bmux_tui::geometry::{Insets, Rect, Size};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::prelude::{Line, Span, Text, TextWrap};
use bmux_tui::style::{Color, Style};
use bmux_tui_components::action_row::{ActionButton, ActionRowComponent, ActionRowState};
use bmux_tui_components::badge::{BadgeComponent, BadgePolicy, BadgeSeverity};
use bmux_tui_components::bar_chart::{
    BarChartComponent, BarChartItem, BarChartPolicy, BarChartValuePlacement,
};
use bmux_tui_components::button::{ButtonComponent, ButtonState};
use bmux_tui_components::canvas::{
    Canvas, CanvasBounds, CanvasCircle, CanvasLine, CanvasPoint, CanvasRect,
};
use bmux_tui_components::chart::{
    Chart, ChartAxes, ChartAxis, ChartAxisVisibility, ChartBounds, ChartDataset,
    ChartLegendPlacement, ChartPoint, ChartPolicy,
};
use bmux_tui_components::dialog::{Dialog, DialogComponent};
use bmux_tui_components::empty_state::{EmptyStateComponent, EmptyStatePolicy};
use bmux_tui_components::form_field::FormFieldComponent;
use bmux_tui_components::labeled_details::{DetailItem, LabeledDetailsComponent};
use bmux_tui_components::modal_frame::{
    ModalFrame, ModalFrameComponent, ModalPlacement, ModalSizing, ModalTheme,
};
use bmux_tui_components::pane::{Pane, PaneComponent, PaneState};
use bmux_tui_components::picker_frame::{PickerFrame, PickerFrameComponent, PickerFramePolicy};
use bmux_tui_components::progress_bar::{
    ProgressBarComponent, ProgressBarPolicy, ProgressBarValue, ProgressLabelPlacement,
};
use bmux_tui_components::scroll_view::{ScrollViewComponent, ScrollViewState};
use bmux_tui_components::select_dropdown::{
    SelectDropdownComponent, SelectDropdownOutcome, SelectDropdownState, SelectOption,
};
use bmux_tui_components::sparkline::{SparklineComponent, SparklinePolicy};
use bmux_tui_components::stepper::{StepItem, StepStatus, StepperComponent, StepperPolicy};
use bmux_tui_components::table::{TableColumn, TableComponent, TableRow, TableState};
use bmux_tui_components::text_input::{TextInputPolicy, TextInputState};
use bmux_tui_components::text_input_box::{TextInputBoxComponent, TextInputBoxPolicy};
use bmux_tui_components::toast_stack::{
    ToastItem, ToastSeverity, ToastStackComponent, ToastStackPolicy, ToastStackState,
};
use bmux_tui_components::type_to_find::TypeToFind;

pub const WIDTH: u16 = 72;
pub const HEIGHT: u16 = 30;

/// Hit-region and focus id of the gallery's select.
pub const SELECT_ID: &str = "gallery.select";

/// The select's closed row and, while it is open, up to six option rows. They overhang the
/// gallery's height, so a short screen shows the list scrolling in the rows that are left.
const SELECT_AREA: Rect = Rect::new(1, 28, 30, 7);

/// Thirty cities; the third of every ten is disabled.
const CITIES: [&str; 30] = [
    "Amsterdam",
    "Athens",
    "Auckland",
    "Bangkok",
    "Berlin",
    "Bogotá",
    "Cairo",
    "Chicago",
    "Copenhagen",
    "Dakar",
    "Delhi",
    "Dublin",
    "Helsinki",
    "Istanbul",
    "Jakarta",
    "Lagos",
    "Lima",
    "Lisbon",
    "Madrid",
    "Montréal",
    "Nairobi",
    "Oslo",
    "Paris",
    "Prague",
    "São Paulo",
    "Vienna",
    "Zürich",
    "上海",
    "東京",
    "東大阪",
];

/// The gallery's interactive select: more options than rows, with type-to-find.
pub struct GallerySelect {
    options: Vec<SelectOption>,
    state: Cell<SelectDropdownState>,
    finder: TypeToFind,
    /// The screen last painted on, which clips the list.
    screen: Cell<Rect>,
}

impl GallerySelect {
    /// A closed select with Vienna, the 26th option, chosen.
    #[must_use]
    pub fn new() -> Self {
        Self {
            options: CITIES
                .iter()
                .enumerate()
                .map(|(index, city)| SelectOption::new(*city, *city).disabled(index % 10 == 2))
                .collect(),
            state: Cell::new(SelectDropdownState::new(Some(25))),
            finder: TypeToFind::new(),
            screen: Cell::new(Rect::new(0, 0, 0, 0)),
        }
    }

    /// Set whether the select has the focus, closing it when it does not. Returns whether
    /// anything changed.
    pub fn set_focused(&mut self, focused: bool) -> bool {
        let before = self.state.get();
        let state = self.state.get_mut();
        state.interaction.focused = focused;
        if !focused && state.is_open() {
            state.set_open(false);
        }
        *state != before
    }

    fn component(&self) -> SelectDropdownComponent<'_, '_> {
        SelectDropdownComponent::new(SELECT_ID, &self.options, &self.state)
    }

    const fn constraints() -> Constraints {
        Constraints::new(
            SELECT_AREA.width as u64,
            SELECT_AREA.width as u64,
            0,
            Some(SELECT_AREA.height as u64),
        )
    }

    fn paint(&self, cx: &mut PaintCx<'_, '_>) {
        let screen = cx.area();
        self.screen
            .set(Rect::new(0, 0, screen.width, screen.height));
        let component = self.component();
        let layout = component.layout(Self::constraints(), &mut LayoutCx::new());
        cx.with_child(
            i32::from(SELECT_AREA.x),
            i64::from(SELECT_AREA.y),
            LocalRect::new(0, 0, SELECT_AREA.width, SELECT_AREA.height),
            |cx| component.paint(&layout, cx),
        );
    }

    /// Offer one event to type-to-find and then to the select itself.
    pub fn handle_event(&mut self, event: &Event, now: Instant) -> SelectDropdownOutcome {
        let mut finder = std::mem::take(&mut self.finder);
        let component = self.component();
        let layout = component.layout(Self::constraints(), &mut LayoutCx::new());
        let outcome = EventCx::new(&layout).with_transform(
            0,
            0,
            i32::from(SELECT_AREA.x),
            i64::from(SELECT_AREA.y),
            SELECT_AREA.intersection(self.screen.get()),
            |cx| match component.type_to_find(&mut finder, event, now, &layout, cx) {
                SelectDropdownOutcome::Ignored => component.handle_event(event, &layout, cx),
                found => found,
            },
        );
        self.finder = finder;
        outcome
    }
}

impl Default for GallerySelect {
    fn default() -> Self {
        Self::new()
    }
}

pub fn render_gallery() -> Buffer {
    let mut buffer = Buffer::empty(Rect::new(0, 0, WIDTH, HEIGHT));
    let mut frame = Frame::new(&mut buffer);
    render_gallery_into(&mut PaintCx::new(&mut frame));
    buffer
}

pub fn render_gallery_into(cx: &mut PaintCx<'_, '_>) {
    render_gallery_interactive(cx, None);
}

/// Render the gallery with focus styling driven by a committed semantic target.
///
/// `cx` is the root scoped paint context supplied by the presenter; every
/// section resolves its own component layout and paints into a translated
/// child of that context.
pub fn render_gallery_interactive(cx: &mut PaintCx<'_, '_>, focused: Option<&str>) {
    render_gallery_with(cx, focused, &GallerySelect::new());
}

/// Render the gallery with the caller's select, whose open list covers what is below it.
pub fn render_gallery_with(
    cx: &mut PaintCx<'_, '_>,
    focused: Option<&str>,
    select: &GallerySelect,
) {
    let theme = ModalTheme::dark(Color::Cyan);

    render_buttons(cx, focused);
    render_badges(cx);
    render_details(cx);
    render_field(cx);
    render_pane(cx);
    render_progress(cx);
    render_empty_state(cx);
    render_picker(cx);
    render_stepper(cx);
    render_bar_chart(cx);
    render_modal(cx, theme);
    render_dialog(cx, theme);
    render_toasts(cx);
    render_chart(cx);
    render_canvas(cx);
    render_recent_text_polish(cx);
    select.paint(cx);
}

fn render_buttons(cx: &mut PaintCx<'_, '_>, focused_id: Option<&str>) {
    let mut focused = ButtonState::new();
    focused.interaction.focused = focused_id == Some("gallery.save");
    let focused = Cell::new(focused);
    render_component(
        &ButtonComponent::new("gallery.save", "Save", &focused),
        Rect::new(1, 1, 10, 1),
        cx,
    );

    let mut disabled = ButtonState::new();
    disabled.interaction.disabled = true;
    let disabled = Cell::new(disabled);
    render_component(
        &ButtonComponent::new("gallery.disabled", "Disabled", &disabled),
        Rect::new(13, 1, 14, 1),
        cx,
    );

    let actions = [
        ActionButton::new("accept", "Accept"),
        ActionButton::new("cancel", "Cancel"),
    ];
    let mut state = ActionRowState::new();
    let action_focus = focused_id.and_then(|id| match id {
        "gallery.actions.accept" => Some(0),
        "gallery.actions.cancel" => Some(1),
        _ => None,
    });
    state.set_focused(action_focus);
    let state = Cell::new(state);
    render_component(
        &ActionRowComponent::new("gallery.actions", &actions, &state),
        Rect::new(1, 3, 30, 1),
        cx,
    );
}

fn render_component(component: &impl Component, area: Rect, cx: &mut PaintCx<'_, '_>) {
    let mut layout_cx = LayoutCx::new();
    let layout = component.layout(Constraints::tight(area.size()), &mut layout_cx);
    cx.with_child(
        i32::from(area.x),
        i64::from(area.y),
        LocalRect::new(0, 0, area.width, area.height),
        |cx| component.paint(&layout, cx),
    );
}

fn render_badges(cx: &mut PaintCx<'_, '_>) {
    render_badge_component(
        BadgeComponent::new("gallery.badge.info", "info")
            .severity(BadgeSeverity::Info)
            .policy(BadgePolicy::pill().uppercase(true)),
        Rect::new(1, 3, 10, 1),
        cx,
    );
    render_badge_component(
        BadgeComponent::new("gallery.badge.ok", "ok").severity(BadgeSeverity::Success),
        Rect::new(12, 3, 8, 1),
        cx,
    );
    render_badge_component(
        BadgeComponent::new("gallery.badge.warn", "warn").severity(BadgeSeverity::Warning),
        Rect::new(21, 3, 10, 1),
        cx,
    );
}

fn render_badge_component(component: BadgeComponent<'_>, area: Rect, cx: &mut PaintCx<'_, '_>) {
    render_component(&component, area, cx);
}

fn render_details(cx: &mut PaintCx<'_, '_>) {
    let items = [
        DetailItem::new("Component", "LabeledDetails"),
        DetailItem::new("Purpose", "Wrapped labels and values"),
    ];
    render_component(
        &LabeledDetailsComponent::new("gallery.details", &items),
        Rect::new(1, 5, 34, 5),
        cx,
    );
}

fn render_field(cx: &mut PaintCx<'_, '_>) {
    render_component(
        &FormFieldComponent::new(
            "gallery.form-field",
            "Project",
            TextBlock::new("bmux").id("gallery.form-field.control"),
        )
        .required(true)
        .help("Shown with a required marker")
        .error("Example error text"),
        Rect::new(38, 1, 30, 5),
        cx,
    );
}

fn render_pane(cx: &mut PaintCx<'_, '_>) {
    let area = Rect::new(1, 11, 28, 8);
    let state = Cell::new(PaneState::new(area));
    render_component(
        &PaneComponent::new(
            "gallery.pane",
            Pane::new().title("Pane").padding(Insets::all(1)),
            &state,
            TextBlock::new("Pane content area").id("gallery.pane.content"),
        ),
        area,
        cx,
    );
}

fn render_progress(cx: &mut PaintCx<'_, '_>) {
    render_component(
        &ProgressBarComponent::new(
            "gallery.progress.indexed",
            ProgressBarValue::determinate(7, 10),
        )
        .label("70% indexed")
        .policy(
            ProgressBarPolicy::compact()
                .background(true)
                .label(ProgressLabelPlacement::Right),
        ),
        Rect::new(1, 20, 28, 1),
        cx,
    );
    render_component(
        &ProgressBarComponent::new(
            "gallery.progress.ratio",
            ProgressBarValue::determinate(1, 3),
        )
        .policy(
            ProgressBarPolicy::compact()
                .line_gauge()
                .symbols("━", "─", "╸"),
        ),
        Rect::new(1, 21, 28, 1),
        cx,
    );
    render_component(
        &ProgressBarComponent::new(
            "gallery.progress.indeterminate",
            ProgressBarValue::indeterminate(4),
        )
        .policy(ProgressBarPolicy::bare()),
        Rect::new(1, 22, 28, 1),
        cx,
    );
    let samples = [1, 2, 3, 5, 8, 13, 8, 5, 3, 2, 1];
    render_component(
        &SparklineComponent::new("gallery.sparkline", &samples)
            .policy(SparklinePolicy::bare().max(Some(13))),
        Rect::new(1, 23, 28, 1),
        cx,
    );
}

fn render_empty_state(cx: &mut PaintCx<'_, '_>) {
    let body = [Line::from("No matches yet")];
    let actions = [Line::from("Press / to filter")];
    render_component(
        &EmptyStateComponent::new("gallery.empty-state", "Empty State")
            .icon("∅")
            .body(&body)
            .actions(&actions)
            .policy(EmptyStatePolicy::centered()),
        Rect::new(2, 14, 26, 4),
        cx,
    );
}

fn render_stepper(cx: &mut PaintCx<'_, '_>) {
    let steps = [
        StepItem::new("plan", "Plan").status(StepStatus::Complete),
        StepItem::new("build", "Build").status(StepStatus::Current),
        StepItem::new("ship", "Ship"),
    ];
    render_component(
        &StepperComponent::new("gallery.stepper", &steps).policy(StepperPolicy::horizontal()),
        Rect::new(35, 12, 33, 1),
        cx,
    );
}

fn render_bar_chart(cx: &mut PaintCx<'_, '_>) {
    let mem_group = [4, 6];
    let items = [
        BarChartItem::new("CPU", 7),
        BarChartItem::new("Mem", 4).group(&mem_group),
    ];
    render_component(
        &BarChartComponent::new("gallery.bar-chart", &items).policy(
            BarChartPolicy::with_values()
                .max(Some(10))
                .bar_width(Some(12))
                .bar_gap(1)
                .value_placement(BarChartValuePlacement::Right),
        ),
        Rect::new(35, 13, 32, 3),
        cx,
    );
}

fn render_chart(cx: &mut PaintCx<'_, '_>) {
    let trend = [
        ChartPoint::new(0.0, 1.0),
        ChartPoint::new(1.0, 2.0),
        ChartPoint::new(2.0, 1.5),
        ChartPoint::new(3.0, 3.0),
    ];
    let points = [ChartPoint::new(0.5, 2.5), ChartPoint::new(2.5, 2.0)];
    let datasets = [
        ChartDataset::line("trend", &trend).marker("·"),
        ChartDataset::scatter("events", &points).marker("◆"),
    ];
    let x_labels = ["0", "3"];
    let y_labels = ["3", "0"];
    render_component(
        &Chart::new(&datasets, ChartBounds::new(0.0, 3.0, 0.0, 3.0))
            .axes(
                ChartAxes::empty()
                    .x(ChartAxis::empty().title("x").labels(&x_labels))
                    .y(ChartAxis::empty().title("y").labels(&y_labels)),
            )
            .policy(
                ChartPolicy::compact()
                    .axes(ChartAxisVisibility::Visible)
                    .legend(ChartLegendPlacement::TopRight),
            ),
        Rect::new(35, 17, 32, 5),
        cx,
    );
}

fn render_canvas(cx: &mut PaintCx<'_, '_>) {
    let points = [CanvasPoint::new(1.0, 1.0, "●")];
    let lines = [CanvasLine::new(0.0, 0.0, 3.0, 2.0)];
    let rects = [
        CanvasRect::new(0.0, 0.0, 3.0, 2.0),
        CanvasRect::new(0.2, 0.2, 0.8, 0.8).fill(),
    ];
    let circles = [CanvasCircle::new(2.0, 1.0, 0.8)];

    render_component(
        &Canvas::new(&points, CanvasBounds::new(0.0, 3.0, 0.0, 2.0))
            .lines(&lines)
            .rects(&rects)
            .circles(&circles),
        Rect::new(35, 22, 18, 2),
        cx,
    );
}

fn render_recent_text_polish(cx: &mut PaintCx<'_, '_>) {
    let scroll_lines = [
        Line::from("horizontal scroll area"),
        Line::from("wide content with gutter"),
        Line::from("bottom row visible"),
    ];
    let mut scroll_state = ScrollViewState::new();
    scroll_state.set_vertical_offset(1);
    scroll_state.set_horizontal_offset(5);
    render_component(
        &ScrollViewComponent::new(
            "gallery.scroll",
            LogicalSize::new(21, 3),
            scroll_state,
            TextBlock::new(Text::from_lines(scroll_lines)).wrap(TextWrap::None),
        )
        .content_width(24),
        Rect::new(1, 24, 22, 3),
        cx,
    );

    let text_lines = [Line::from_spans([
        Span::styled("Styled ", Style::new().fg(Color::Yellow)),
        Span::styled("wrapping ", Style::new().fg(Color::Cyan)),
        Span::styled("demo", Style::new().fg(Color::Magenta)),
    ])];
    render_component(
        &TextBlock::new(Text::from_lines(text_lines))
            .id("gallery.styled-text")
            .wrap(TextWrap::Word),
        Rect::new(25, 24, 14, 3),
        cx,
    );

    let columns = [TableColumn::new("Rich").fixed(8)];
    let rows = [TableRow::rich([Line::from_spans([
        Span::styled("red", Style::new().fg(Color::Red)),
        Span::styled("blue", Style::new().fg(Color::Blue)),
    ])])];
    let table_state = std::cell::RefCell::new(TableState::new(Some(0)));
    render_component(
        &TableComponent::new("gallery.table", &columns, &rows, &table_state),
        Rect::new(41, 24, 10, 3),
        cx,
    );

    render_badge_component(
        BadgeComponent::new("gallery.badge.truncated", "truncated-style")
            .severity(BadgeSeverity::Info),
        Rect::new(53, 24, 12, 1),
        cx,
    );
}

fn render_toasts(cx: &mut PaintCx<'_, '_>) {
    let toasts = [
        ToastItem::new("saved", "Saved")
            .body("Changes persisted")
            .severity(ToastSeverity::Success),
        ToastItem::new("sync", "Syncing").severity(ToastSeverity::Info),
    ];
    let state = Cell::new(ToastStackState::default());
    render_component(
        // Stacked without a gap, so the stack keeps to rows 20-22 and the
        // sparkline below stays visible.
        &ToastStackComponent::new("gallery.toasts", &toasts, &state).policy(ToastStackPolicy {
            spacing: 0,
            ..ToastStackPolicy::default()
        }),
        Rect::new(1, 20, 30, 4),
        cx,
    );
}

fn render_picker(cx: &mut PaintCx<'_, '_>) {
    let picker = PickerFrame::new()
        .title("Command Palette")
        .header("Commands")
        .footer("enter select · esc close")
        .policy(PickerFramePolicy::palette().max_size(Size::new(30, 12)));
    let input_state = RefCell::new(TextInputState::new(TextEditBuffer::from_text("open")));
    let input = TextInputBoxComponent::new(
        "gallery.picker.input",
        TextInputPolicy::chat_composer(),
        &input_state,
    )
    .policy(TextInputBoxPolicy::bare().focused(true));
    let list = TextBlock::new("Open file\nClose window").id("gallery.picker.list");
    render_component(
        &PickerFrameComponent::new("gallery.picker", picker, list).input(input),
        Rect::new(34, 6, 34, 12),
        cx,
    );
}

fn render_modal(cx: &mut PaintCx<'_, '_>, theme: ModalTheme) {
    let modal = ModalFrame::new(
        ModalSizing::new(Size::new(24, 7), Size::new(24, 7), Insets::all(0)),
        theme,
    )
    .title("Anchored modal")
    .placement(ModalPlacement::Anchored(bmux_tui::geometry::Point::new(
        2, 0,
    )));
    render_component(
        &ModalFrameComponent::new(
            "gallery.modal",
            modal,
            TextBlock::new("Opaque modal frame").id("gallery.modal.body"),
        ),
        Rect::new(34, 18, 34, 6),
        cx,
    );
}

fn render_dialog(cx: &mut PaintCx<'_, '_>, theme: ModalTheme) {
    let body = [Line::from("Dialog body with actions")];
    let actions = [ActionButton::new("ok", "OK")];
    let mut action_state = ActionRowState::new();
    action_state.set_focused(Some(0));
    let state = Cell::new(action_state);
    let dialog = Dialog::new(&body, &actions, theme)
        .title("Dialog")
        .sizing(ModalSizing::new(
            Size::new(30, 7),
            Size::new(30, 7),
            Insets::all(0),
        ));
    render_component(
        &DialogComponent::new("gallery.dialog", dialog, &state),
        Rect::new(35, 13, 34, 9),
        cx,
    );
}

pub fn rows(buffer: &Buffer) -> Vec<String> {
    (0..buffer.area().height)
        .filter_map(|row| buffer.row_symbols(row))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use bmux_keyboard::{KeyCode, KeyStroke};
    use bmux_tui::buffer::Buffer;
    use bmux_tui::event::Event;
    use bmux_tui::frame::Frame;
    use bmux_tui::geometry::Rect;
    use bmux_tui::interaction::InteractionRouter;
    use bmux_tui::paint::PaintCx;

    use bmux_tui_components::select_dropdown::SelectDropdownOutcome;

    use super::{
        GallerySelect, HEIGHT, SELECT_ID, WIDTH, render_gallery, render_gallery_interactive,
        render_gallery_with, rows,
    };

    #[test]
    fn gallery_committed_scene_routes_exact_pointer_coordinates() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, WIDTH, HEIGHT));
        let scene = {
            let mut frame = Frame::new(&mut buffer);
            render_gallery_interactive(&mut PaintCx::new(&mut frame), None);
            frame.hits().clone()
        };
        let mut router = InteractionRouter::new();
        router.commit_scene(scene, None);

        let outside = router.route(bmux_tui::event::Event::Mouse(
            bmux_tui::event::MouseEvent::new(
                bmux_tui::event::MouseEventKind::Move,
                bmux_tui::geometry::Point::new(0, 1),
            ),
        ));
        assert!(outside.target.is_none());

        let inside = router.route(bmux_tui::event::Event::Mouse(
            bmux_tui::event::MouseEvent::new(
                bmux_tui::event::MouseEventKind::Move,
                bmux_tui::geometry::Point::new(3, 1),
            ),
        ));
        assert_eq!(
            inside.target.as_ref().map(bmux_tui::hit::HitId::as_str),
            Some("gallery.save")
        );
        assert_eq!(inside.bounds, Some(Rect::new(1, 1, 10, 1)));
        assert_eq!(
            inside.local_position,
            Some(bmux_tui::geometry::Point::new(2, 0))
        );
    }

    #[test]
    fn gallery_committed_scene_supports_forward_and_reverse_traversal() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, WIDTH, HEIGHT));
        let scene = {
            let mut frame = Frame::new(&mut buffer);
            render_gallery_interactive(&mut PaintCx::new(&mut frame), None);
            frame.hits().clone()
        };
        let targets = scene.focus_targets(None);
        assert!(targets.len() >= 4);
        assert_eq!(targets[0].as_str(), "gallery.save");
        assert_eq!(targets[1].as_str(), "gallery.actions.accept");
        assert_eq!(targets[2].as_str(), "gallery.actions.cancel");
        assert!(!targets.iter().any(|id| id.as_str() == "gallery.disabled"));

        let mut router = InteractionRouter::new();
        router.commit_scene(scene, None);
        assert_eq!(
            router.focused().map(bmux_tui::hit::HitId::as_str),
            Some("gallery.save")
        );
        let forward = router.route(bmux_tui::event::Event::Key(
            bmux_keyboard::KeyStroke::simple(bmux_keyboard::KeyCode::Tab),
        ));
        assert!(forward.traversal_consumed);
        assert_eq!(
            forward
                .focus_changed
                .as_ref()
                .map(bmux_tui::hit::HitId::as_str),
            Some("gallery.actions.accept")
        );
        let reverse = router.route(bmux_tui::event::Event::Key(bmux_keyboard::KeyStroke {
            key: bmux_keyboard::KeyCode::Tab,
            modifiers: bmux_keyboard::Modifiers {
                shift: true,
                ..bmux_keyboard::Modifiers::NONE
            },
        }));
        assert!(reverse.traversal_consumed);
        assert_eq!(
            reverse
                .focus_changed
                .as_ref()
                .map(bmux_tui::hit::HitId::as_str),
            Some("gallery.save")
        );
    }

    #[test]
    fn gallery_badges_publish_stable_canonical_semantics() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, WIDTH, HEIGHT));
        let semantics = {
            let mut frame = Frame::new(&mut buffer);
            render_gallery_interactive(&mut PaintCx::new(&mut frame), None);
            frame.semantics().regions().to_vec()
        };

        for (id, area) in [
            ("gallery.badge.info", Rect::new(1, 3, 10, 1)),
            ("gallery.badge.ok", Rect::new(12, 3, 8, 1)),
            ("gallery.badge.warn", Rect::new(21, 3, 10, 1)),
            ("gallery.badge.truncated", Rect::new(53, 24, 12, 1)),
        ] {
            let region = semantics.iter().find(|region| region.id == id).unwrap();
            assert_eq!(region.role, "status");
            assert_eq!(region.area, area);
        }
    }

    #[test]
    fn select_opens_on_its_choice_scrolls_and_finds_by_typing() {
        let key = |key| Event::Key(KeyStroke::simple(key));
        let now = Instant::now();
        let mut select = GallerySelect::new();
        select.set_focused(true);
        // Two rows are left for the list on the shorter screen, six on the taller.
        for height in [31, 40] {
            let paint = |select: &GallerySelect| {
                let mut buffer = Buffer::empty(Rect::new(0, 0, WIDTH, height));
                let mut frame = Frame::new(&mut buffer);
                render_gallery_with(&mut PaintCx::new(&mut frame), Some(SELECT_ID), select);
                rows(&buffer)
            };
            assert!(paint(&select)[28].contains("Vienna ▾"));
            assert_eq!(
                select.handle_event(&key(KeyCode::Down), now),
                SelectDropdownOutcome::Opened
            );
            let rendered = paint(&select);
            assert!(rendered[28].contains("Vienna ▴"));
            assert!(rendered[29..].iter().any(|row| row.contains("> Vienna")));
            assert_eq!(
                select.handle_event(&key(KeyCode::Down), now),
                SelectDropdownOutcome::Focused(26)
            );
            let rendered = paint(&select);
            assert!(
                rendered[29..].iter().any(|row| row.contains("Zürich")),
                "{height}: {rendered:#?}"
            );
            assert_eq!(
                select.handle_event(&key(KeyCode::Char('東')), now),
                SelectDropdownOutcome::Focused(28)
            );
            assert_eq!(
                select.handle_event(&key(KeyCode::Escape), now),
                SelectDropdownOutcome::Closed
            );
        }
        select.handle_event(&key(KeyCode::Down), now);
        assert!(select.set_focused(false), "losing the focus closes it");
        assert!(rows(&render_gallery())[28].contains("Vienna ▾"));
    }

    #[test]
    fn gallery_renders_representative_components() {
        let rendered = rows(&render_gallery()).join("\n");

        assert!(rendered.contains("[ Save ]"));
        assert!(rendered.contains("‹ INFO ›"));
        assert!(rendered.contains("[ ok ]"));
        assert!(rendered.contains("LabeledDetails"));
        assert!(rendered.contains("Pane content area"));
        assert!(rendered.contains("70% indexed"));
        assert!(rendered.contains("▁▂▂▃▅█"));
        assert!(rendered.contains("Empty State"));
        assert!(rendered.contains("No matches yet"));
        assert!(rendered.contains("✓ Plan ── ● Build"));
        assert!(rendered.contains("CPU"));
        assert!(rendered.contains("◆"));
        assert!(
            rendered
                .chars()
                .any(|ch| ('\u{2801}'..='\u{28ff}').contains(&ch))
        );
        // The toast's close button sits on its last column, after the title.
        assert!(rendered.lines().any(|line| {
            line.find("Saved")
                .is_some_and(|title| line[title..].contains('×'))
        }));
        assert!(rendered.contains("Changes persisted"));
        assert!(rendered.contains("Command Palette"));
        assert!(rendered.contains("Commands"));
        assert!(rendered.contains("Styled"));
        assert!(rendered.contains("Rich"));
        assert!(rendered.contains("truncated"));
        assert!(rendered.contains("Dialog body with actions"));
    }
}
