//! The audit's scenes: each paints a representative composition of components into the area it
//! is given, styled by the look's theme (or the components' own defaults).

use std::cell::{Cell, RefCell};

use bmux_tui::component::{Component, Constraints, LayoutCx};
use bmux_tui::geometry::{Rect, Size};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::style::Style;
use bmux_tui::text::{Line, Span};
use bmux_tui_components::theme::ComponentTheme;

use crate::{Look, Paint, ShowcasePaint};

/// Every component scene, by name.
pub fn component_scenes() -> Vec<(&'static str, Paint)> {
    vec![
        ("controls", controls),
        ("table", table),
        ("lists", lists),
        ("panes", panes),
        ("dialog", dialog),
        ("picker", picker),
        ("form", form),
        ("feedback", feedback),
        ("details", details),
        ("charts", charts),
        ("code", code),
        ("text", text),
        ("plane", plane),
    ]
}

/// Every showcase example's scene, by name.
pub fn showcase_scenes() -> Vec<(&'static str, ShowcasePaint)> {
    vec![
        ("showcase-plane", |cx, area| {
            crate::plane_showcase_scene::Showcase::new().render(cx, area);
        }),
        ("showcase-plane-large", |cx, area| {
            crate::plane_large_scene::LargePlane::new().render(cx, area);
        }),
        ("showcase-world", |cx, area| {
            crate::world_scene::Showcase::new().render(cx, area);
        }),
        ("showcase-cache", |cx, area| {
            crate::cache_scene::Dashboard::new().render(cx, area);
        }),
        ("showcase-resample", |cx, area| {
            crate::resample_scene::Resample::new().render(cx, area);
        }),
        ("showcase-picture-stamp", |cx, area| {
            crate::picture_stamp_scene::Stamps::new().render(cx, area);
        }),
    ]
}

/// Apply the look's theme to a component through `styled`, or keep its defaults.
fn themed<C>(component: C, look: &Look, styled: impl FnOnce(C, ComponentTheme) -> C) -> C {
    match look.theme {
        Some(theme) => styled(component, theme),
        None => component,
    }
}

/// Fill `area` with the look's canvas.
fn canvas(cx: &mut PaintCx<'_, '_>, area: Rect, look: &Look) {
    if let Some(theme) = look.theme {
        cx.fill(
            LocalRect::terminal(area),
            " ",
            theme.text.patch(theme.canvas),
        );
    }
}

fn muted(look: &Look) -> Style {
    look.theme_or_default().muted
}

fn text_style(look: &Look) -> Style {
    look.theme.map_or_else(Style::new, |theme| theme.text)
}

/// The size `component` asks for inside `max`.
fn natural(component: &(impl Component + ?Sized), max: Size) -> Size {
    let layout = component.layout(Constraints::loose(max), &mut LayoutCx::new());
    Size::new(
        u16::try_from(layout.size.width)
            .unwrap_or(max.width)
            .min(max.width),
        u16::try_from(layout.size.height)
            .unwrap_or(max.height)
            .min(max.height),
    )
}

/// Paint `component` at its natural size at `(x, y)`, inside `bounds`; return its size.
fn place(
    cx: &mut PaintCx<'_, '_>,
    component: &(impl Component + ?Sized),
    x: u16,
    y: u16,
    bounds: Rect,
) -> Size {
    let max = Size::new(
        bounds.right().saturating_sub(x),
        bounds.bottom().saturating_sub(y),
    );
    if max.width == 0 || max.height == 0 {
        return Size::new(0, 0);
    }
    let size = natural(component, max);
    cx.paint_component(component, Rect::new(x, y, size.width, size.height.max(1)));
    size
}

/// Paint `component` filling `area`.
fn fill(cx: &mut PaintCx<'_, '_>, component: &(impl Component + ?Sized), area: Rect) {
    if area.width > 0 && area.height > 0 {
        cx.paint_component(component, area);
    }
}

fn write(cx: &mut PaintCx<'_, '_>, x: u16, y: u16, width: u16, text: &str, style: Style) {
    cx.write_line(
        LocalRect::terminal(Rect::new(x, y, width, 1)),
        &Line::from_spans([Span::styled(text.to_owned(), style)]),
    );
}

/// A labelled sheet: one row per entry, the label muted in a left column, the control after.
struct Sheet {
    area: Rect,
    label_width: u16,
    y: u16,
}

impl Sheet {
    const fn new(area: Rect, label_width: u16) -> Self {
        Self {
            area,
            label_width,
            y: area.y,
        }
    }

    fn control_x(&self) -> u16 {
        self.area.x + 1 + self.label_width + 1
    }

    fn bounds(&self) -> Rect {
        let x = self.control_x();
        Rect::new(
            x,
            self.y,
            self.area.right().saturating_sub(x + 1),
            self.area.bottom().saturating_sub(self.y),
        )
    }

    /// Label the next row; paint the control with `paint`, which returns the rows it used.
    fn row(
        &mut self,
        cx: &mut PaintCx<'_, '_>,
        look: &Look,
        label: &str,
        paint: impl FnOnce(&mut PaintCx<'_, '_>, Rect) -> u16,
    ) {
        if self.y >= self.area.bottom() {
            return;
        }
        write(
            cx,
            self.area.x + 1,
            self.y,
            self.label_width,
            label,
            muted(look),
        );
        let bounds = self.bounds();
        let rows = paint(cx, bounds).max(1);
        self.y = self.y.saturating_add(rows + 1);
    }
}

#[allow(clippy::too_many_lines)] // One labelled row per control.
fn controls(cx: &mut PaintCx<'_, '_>, area: Rect, look: &Look) {
    use bmux_tui_components::action_row::{ActionButton, ActionRowComponent, ActionRowState};
    use bmux_tui_components::badge::{BadgeComponent, BadgeSeverity};
    use bmux_tui_components::breadcrumbs::{
        BreadcrumbItem, BreadcrumbsComponent, BreadcrumbsState,
    };
    use bmux_tui_components::button::{ButtonComponent, ButtonState};
    use bmux_tui_components::checkbox::{CheckboxComponent, CheckboxState};
    use bmux_tui_components::common::InteractionState;
    use bmux_tui_components::key_hint_bar::{KeyHint, KeyHintBarComponent};
    use bmux_tui_components::progress_bar::{ProgressBarComponent, ProgressBarValue};
    use bmux_tui_components::radio_group::{RadioGroupComponent, RadioGroupState, RadioOption};
    use bmux_tui_components::select_dropdown::{
        SelectDropdownComponent, SelectDropdownState, SelectOption,
    };
    use bmux_tui_components::sparkline::SparklineComponent;
    use bmux_tui_components::spinner::Spinner;
    use bmux_tui_components::split_button::{SplitButton, SplitButtonState};
    use bmux_tui_components::status_bar::{
        MessageBarComponent, StatusBarComponent, StatusSegment, StatusSeverity,
    };
    use bmux_tui_components::stepper::{StepItem, StepStatus, StepperComponent};
    use bmux_tui_components::tab_bar::{TabBarComponent, TabBarState, TabItem};

    canvas(cx, area, look);
    let mut sheet = Sheet::new(area, 12);

    let button = |interaction: InteractionState| Cell::new(ButtonState { interaction });
    let plain = button(InteractionState::new());
    let focused = button(InteractionState {
        focused: true,
        ..InteractionState::new()
    });
    let hovered = button(InteractionState {
        hovered: true,
        ..InteractionState::new()
    });
    let disabled = button(InteractionState {
        disabled: true,
        ..InteractionState::new()
    });
    sheet.row(cx, look, "buttons", |cx, bounds| {
        let mut x = bounds.x;
        for (id, label, state) in [
            ("plain", "Save", &plain),
            ("focused", "Focused", &focused),
            ("hovered", "Hovered", &hovered),
            ("disabled", "Disabled", &disabled),
        ] {
            let component = themed(ButtonComponent::new(id, label, state), look, |c, t| {
                c.styles(t.button_styles())
            });
            let size = place(cx, &component, x, bounds.y, bounds);
            x = x.saturating_add(size.width + 2);
        }
        1
    });

    let actions = [
        ActionButton::new("cancel", "Cancel"),
        ActionButton::new("apply", "Apply"),
        ActionButton::new("ok", "OK"),
    ];
    let mut action_state = ActionRowState::new();
    action_state.set_focused(Some(2));
    let action_state = Cell::new(action_state);
    sheet.row(cx, look, "action row", |cx, bounds| {
        let component = themed(
            ActionRowComponent::new("actions", &actions, &action_state),
            look,
            |c, t| c.styles(t.action_row_styles()),
        );
        place(cx, &component, bounds.x, bounds.y, bounds).height
    });

    let split = [
        bmux_tui_components::menu::MenuItem::new("plain", "Copy plain"),
        bmux_tui_components::menu::MenuItem::new("rich", "Copy rich"),
    ];
    let split_state = SplitButtonState::new();
    sheet.row(cx, look, "split button", |cx, bounds| {
        let button = themed(SplitButton::new("Copy", &split), look, |c, t| {
            c.styles(t.split_button_styles())
        });
        let width = button.width().min(bounds.width);
        button.paint(
            "copy",
            Rect::new(bounds.x, bounds.y, width, 1),
            &split_state,
            cx,
        );
        1
    });

    let on = Cell::new(CheckboxState::new(true));
    let off = Cell::new(CheckboxState::new(false));
    sheet.row(cx, look, "checkboxes", |cx, bounds| {
        let a = themed(
            CheckboxComponent::new("on", "Enabled", &on),
            look,
            |c, t| c.styles(t.checkbox_styles()),
        );
        let size = place(cx, &a, bounds.x, bounds.y, bounds);
        let b = themed(
            CheckboxComponent::new("off", "Disabled", &off),
            look,
            |c, t| c.styles(t.checkbox_styles()),
        );
        place(cx, &b, bounds.x + size.width + 3, bounds.y, bounds);
        1
    });

    let options = [
        RadioOption::new("a", "Alpha"),
        RadioOption::new("b", "Beta"),
        RadioOption::new("c", "Gamma"),
    ];
    let radio = Cell::new(RadioGroupState::new(Some(1)));
    sheet.row(cx, look, "radio group", |cx, bounds| {
        let component = themed(
            RadioGroupComponent::new("choice", &options, &radio),
            look,
            |c, t| c.styles(t.radio_group_styles()),
        );
        place(cx, &component, bounds.x, bounds.y, bounds).height
    });

    let select = [
        SelectOption::new("draft", "Draft"),
        SelectOption::new("published", "Published"),
    ];
    let select_state = Cell::new(SelectDropdownState::new(Some(1)));
    sheet.row(cx, look, "select", |cx, bounds| {
        let component = themed(
            SelectDropdownComponent::new("status", &select, &select_state),
            look,
            |c, t| c.styles(t.select_dropdown_styles()),
        );
        place(cx, &component, bounds.x, bounds.y, bounds).height
    });

    sheet.row(cx, look, "badges", |cx, bounds| {
        let mut x = bounds.x;
        for (label, severity) in [
            ("default", BadgeSeverity::Default),
            ("info", BadgeSeverity::Info),
            ("success", BadgeSeverity::Success),
            ("warning", BadgeSeverity::Warning),
            ("error", BadgeSeverity::Error),
            ("muted", BadgeSeverity::Muted),
        ] {
            let component = themed(
                BadgeComponent::new(label, label).severity(severity),
                look,
                |c, t| c.styles(t.badge_styles()),
            );
            let size = place(cx, &component, x, bounds.y, bounds);
            x = x.saturating_add(size.width + 1);
        }
        1
    });

    let crumbs = [
        BreadcrumbItem::new("home", "Home"),
        BreadcrumbItem::new("projects", "Projects"),
        BreadcrumbItem::new("bmux", "bmux"),
    ];
    let crumb_state = Cell::new(BreadcrumbsState::new(Some(2)));
    sheet.row(cx, look, "breadcrumbs", |cx, bounds| {
        let component = themed(
            BreadcrumbsComponent::new("crumbs", &crumbs, &crumb_state),
            look,
            |c, t| c.styles(t.breadcrumbs_styles()),
        );
        place(cx, &component, bounds.x, bounds.y, bounds).height
    });

    let steps = [
        StepItem::new("plan", "Plan").status(StepStatus::Complete),
        StepItem::new("build", "Build").status(StepStatus::Current),
        StepItem::new("test", "Test"),
        StepItem::new("ship", "Ship").status(StepStatus::Disabled),
    ];
    sheet.row(cx, look, "stepper", |cx, bounds| {
        let component = themed(StepperComponent::new("steps", &steps), look, |c, t| {
            c.styles(t.stepper_styles())
        });
        place(cx, &component, bounds.x, bounds.y, bounds).height
    });

    sheet.row(cx, look, "progress", |cx, bounds| {
        let width = bounds.width.min(40);
        for (row, value) in [
            ProgressBarValue::ratio(1, 3),
            ProgressBarValue::ratio(3, 4),
            ProgressBarValue::indeterminate(3),
        ]
        .into_iter()
        .enumerate()
        {
            let component = themed(
                ProgressBarComponent::new(format!("progress.{row}"), value),
                look,
                |c, t| c.styles(t.progress_bar_styles()),
            );
            let y = bounds.y + u16::try_from(row).unwrap_or(0);
            fill(cx, &component, Rect::new(bounds.x, y, width, 1));
        }
        3
    });

    sheet.row(cx, look, "spinner", |cx, bounds| {
        let spinner = Spinner::braille();
        let span = spinner.span(
            std::time::Duration::from_millis(80),
            look.theme_or_default().accent,
        );
        cx.write_line(
            LocalRect::terminal(Rect::new(bounds.x, bounds.y, bounds.width, 1)),
            &Line::from_spans([span, Span::styled(" Loading…", text_style(look))]),
        );
        1
    });

    let samples = [
        1, 3, 2, 5, 8, 6, 9, 12, 7, 5, 4, 6, 10, 14, 11, 9, 6, 3, 2, 4,
    ];
    sheet.row(cx, look, "sparkline", |cx, bounds| {
        let component = themed(SparklineComponent::new("load", &samples), look, |c, t| {
            c.styles(t.sparkline_styles())
        });
        fill(
            cx,
            &component,
            Rect::new(bounds.x, bounds.y, bounds.width.min(20), 1),
        );
        1
    });

    let tabs = [
        TabItem::new("overview", "Overview"),
        TabItem::new("logs", "Logs"),
        TabItem::new("settings", "Settings"),
    ];
    let tab_state = RefCell::new(TabBarState::new(Some(1)));
    sheet.row(cx, look, "tab bar", |cx, bounds| {
        let component = themed(
            TabBarComponent::new("tabs", &tabs, &tab_state),
            look,
            |c, t| c.styles(t.tab_bar_styles()),
        );
        fill(
            cx,
            &component,
            Rect::new(bounds.x, bounds.y, bounds.width, 1),
        );
        1
    });

    let hints = [
        KeyHint::new("↑↓", "Move"),
        KeyHint::new("Enter", "Open"),
        KeyHint::new("Ctrl+F", "Find"),
        KeyHint::new("q", "Quit"),
    ];
    sheet.row(cx, look, "key hints", |cx, bounds| {
        let component = themed(KeyHintBarComponent::new("hints", &hints), look, |c, t| {
            c.styles(t.key_hint_bar_styles())
        });
        fill(
            cx,
            &component,
            Rect::new(bounds.x, bounds.y, bounds.width, 1),
        );
        1
    });

    let left = [
        StatusSegment::new("NORMAL"),
        StatusSegment::new("main"),
        StatusSegment::new("2 errors").severity(StatusSeverity::Error),
        StatusSegment::new("1 warning").severity(StatusSeverity::Warning),
    ];
    let right = [
        StatusSegment::new("utf-8").severity(StatusSeverity::Muted),
        StatusSegment::new("Ln 42, Col 7"),
    ];
    sheet.row(cx, look, "status bar", |cx, bounds| {
        let component = themed(
            StatusBarComponent::new("status").left(&left).right(&right),
            look,
            |c, t| c.styles(t.status_bar_styles()),
        );
        fill(
            cx,
            &component,
            Rect::new(bounds.x, bounds.y, bounds.width, 1),
        );
        1
    });

    sheet.row(cx, look, "message bar", |cx, bounds| {
        let component = themed(
            MessageBarComponent::new("message", "Saved 3 files"),
            look,
            |c, t| c.styles(t.status_bar_styles()),
        );
        fill(
            cx,
            &component,
            Rect::new(bounds.x, bounds.y, bounds.width, 1),
        );
        1
    });
}

/// Rows of a sample orders table, with numbers to align.
const ORDERS: [[&str; 5]; 16] = [
    ["1001", "ada", "London", "42.00", "paid"],
    ["1002", "grace", "Arlington", "17.50", "paid"],
    ["1003", "linus", "Portland", "8.25", "pending"],
    ["1004", "barbara", "Boston", "1,120.00", "paid"],
    ["1005", "ken", "Murray Hill", "3.10", "refunded"],
    ["1006", "dennis", "Bronxville", "64.40", "paid"],
    ["1007", "margaret", "Boston", "12.00", "paid"],
    ["1008", "edsger", "Austin", "99.99", "pending"],
    ["1009", "alan", "Wilmslow", "5.00", "paid"],
    ["1010", "frances", "Brooklyn", "31.75", "paid"],
    ["1011", "john", "Princeton", "77.20", "failed"],
    ["1012", "donald", "Stanford", "250.00", "paid"],
    ["1013", "barbara liskov", "Los Angeles", "18.00", "paid"],
    ["1014", "tony", "Oxford", "6.66", "paid"],
    ["1015", "niklaus", "Winterthur", "88.10", "pending"],
    ["1016", "leslie", "Brooklyn", "0.99", "paid"],
];

fn table(cx: &mut PaintCx<'_, '_>, area: Rect, look: &Look) {
    use bmux_tui_components::table::{
        TableAlign, TableColumn, TableComponent, TablePolicy, TableRow, TableSortDirection,
        TableState,
    };
    canvas(cx, area, look);
    let columns = [
        TableColumn::new("Order").fixed(7),
        TableColumn::new("Customer").min(10),
        TableColumn::new("City").min(10),
        TableColumn::new("Total")
            .fixed(10)
            .align(TableAlign::Right)
            .sort(Some(TableSortDirection::Descending)),
        TableColumn::new("Status").fixed(9),
    ];
    let rows: Vec<TableRow> = ORDERS
        .iter()
        .map(|row| TableRow::new(row.to_vec()))
        .collect();
    let mut state = TableState::new(Some(3));
    state.set_focused(true);
    let state = RefCell::new(state);
    let component = themed(
        TableComponent::new("orders", &columns, &rows, &state).policy(TablePolicy::interactive()),
        look,
        |c, t| c.styles(t.table_styles()),
    );
    let half = Rect::new(area.x, area.y, area.width, area.height / 2);
    fill(cx, &component, half);

    // An empty table below.
    let empty_rows: [TableRow; 0] = [];
    let empty_state = RefCell::new(TableState::new(None));
    let empty = themed(
        TableComponent::new("empty", &columns, &empty_rows, &empty_state),
        look,
        |c, t| c.styles(t.table_styles()),
    );
    let below = Rect::new(
        area.x,
        half.bottom() + 1,
        area.width,
        area.height.saturating_sub(half.height + 1),
    );
    fill(cx, &empty, below);
}

fn lists(cx: &mut PaintCx<'_, '_>, area: Rect, look: &Look) {
    use bmux_tui_components::menu::{MenuComponent, MenuItem, MenuState};
    use bmux_tui_components::selectable_list::{
        SelectableListComponent, SelectableListItem, SelectableListPolicy, SelectableListState,
    };
    use bmux_tui_components::tree_view::{TreeViewComponent, TreeViewItem, TreeViewState};
    canvas(cx, area, look);
    let column = area.width / 3;
    let items: Vec<SelectableListItem> = [
        "README.md",
        "Cargo.toml",
        "src/lib.rs",
        "src/main.rs",
        "src/very/deeply/nested/module/with/a/long/path.rs",
        "tests/frames.rs",
        "docs/guide.md",
        "examples/demo.rs",
        "benches/paint.rs",
        "scripts/check.sh",
        ".gitignore",
        "LICENSE",
        "CHANGELOG.md",
        "flake.nix",
        "flake.lock",
        "taplo.toml",
        "clippy.toml",
        "deny.toml",
        "rustfmt.toml",
        "build.rs",
        "target/",
        "packages/",
        "plugins/",
        "apps/",
        "tools/",
    ]
    .iter()
    .map(|name| SelectableListItem::new(*name, *name))
    .collect();
    let mut list_state = SelectableListState::new(Some(2));
    list_state.set_focused(Some(2));
    let list_state = Cell::new(list_state);
    let list = themed(
        SelectableListComponent::new("files", &items, &list_state)
            .policy(SelectableListPolicy::interactive()),
        look,
        |c, t| c.styles(t.selectable_list_styles()),
    );
    fill(
        cx,
        &list,
        Rect::new(area.x, area.y, column.saturating_sub(1), area.height),
    );

    let tree_items = [
        TreeViewItem::new("src", "src", 0).expandable(true),
        TreeViewItem::new("components", "components", 1).expandable(true),
        TreeViewItem::new("button", "button.rs", 2),
        TreeViewItem::new("table", "table.rs", 2),
        TreeViewItem::new("theme", "theme.rs", 1),
        TreeViewItem::new("tests", "tests", 0).expandable(true),
        TreeViewItem::new("frames", "frames.rs", 1),
        TreeViewItem::new("readme", "README.md", 0),
    ];
    let mut tree_state = TreeViewState::new(Some(2));
    tree_state.set_focused(false);
    tree_state.set_expanded_ids(["src", "components", "tests"].map(str::to_owned));
    let tree_state = RefCell::new(tree_state);
    let tree = themed(
        TreeViewComponent::new("tree", &tree_items, &tree_state),
        look,
        |c, t| c.styles(t.tree_view_styles()),
    );
    fill(
        cx,
        &tree,
        Rect::new(
            area.x + column,
            area.y,
            column.saturating_sub(1),
            area.height,
        ),
    );

    let menu_items = [
        MenuItem::new("new", "New file"),
        MenuItem::new("open", "Open…"),
        MenuItem::new("recent", "Recent").section(true),
        MenuItem::new("a", "notes.md"),
        MenuItem::new("b", "todo.txt"),
        MenuItem::new("sep", "Danger").section(true),
        MenuItem::new("delete", "Delete").disabled(true),
        MenuItem::new("quit", "Quit"),
    ];
    let menu_state = Cell::new(MenuState::new(Some(1)));
    let menu = themed(
        MenuComponent::new("menu", &menu_items, &menu_state),
        look,
        |c, t| c.styles(t.selectable_list_styles()),
    );
    place(
        cx,
        &menu,
        area.x + 2 * column,
        area.y,
        Rect::new(
            area.x + 2 * column,
            area.y,
            area.width - 2 * column,
            area.height,
        ),
    );
}

fn panes(cx: &mut PaintCx<'_, '_>, area: Rect, look: &Look) {
    use bmux_tui::composition::TextBlock;
    use bmux_tui_components::common::InteractionState;
    use bmux_tui_components::pane::{Pane, PaneComponent, PaneState};
    use bmux_tui_components::panel_group::{
        PanelGroup, PanelGroupAxis, PanelGroupComponent, PanelGroupState, PanelSize,
    };
    canvas(cx, area, look);
    let body = "fn main() {\n    println!(\"hello\");\n}\n";
    let mut focused = PaneState::new(Rect::default());
    focused.interaction = InteractionState {
        focused: true,
        ..InteractionState::new()
    };
    let focused = Cell::new(focused);
    let plain = Cell::new(PaneState::new(Rect::default()));
    let third = Cell::new(PaneState::new(Rect::default()));
    fn styled<'a>(pane: Pane<'a>, look: &Look) -> Pane<'a> {
        match look.theme {
            Some(theme) => pane.styles(theme.pane_styles()),
            None => pane,
        }
    }
    let left = PaneComponent::new(
        "files",
        styled(
            Pane::new()
                .title("Files".to_owned())
                .right_title("3 items".to_owned()),
            look,
        ),
        &focused,
        TextBlock::new("README.md\nCargo.toml\nsrc/"),
    );
    let middle = PaneComponent::new(
        "editor",
        styled(
            Pane::new().title("src/main.rs — a rather long title that will not fit".to_owned()),
            look,
        ),
        &plain,
        TextBlock::new(body),
    );
    let right = PaneComponent::new(
        "log",
        styled(Pane::new().title("Log".to_owned()), look),
        &third,
        TextBlock::new("ready"),
    );
    let group_state = RefCell::new(PanelGroupState::new([
        PanelSize::flex(1),
        PanelSize::flex(2),
        PanelSize::flex(1),
    ]));
    let panel_group = PanelGroup::new(PanelGroupAxis::Horizontal);
    let panel_group = match look.theme {
        Some(theme) => panel_group.styles(theme.panel_group_styles()),
        None => panel_group,
    };
    let group = PanelGroupComponent::new("group", panel_group, &group_state)
        .child(left)
        .child(middle)
        .child(right);
    fill(
        cx,
        &group,
        Rect::new(area.x, area.y, area.width, area.height),
    );
}

fn dialog(cx: &mut PaintCx<'_, '_>, area: Rect, look: &Look) {
    use bmux_tui::composition::Overlay;
    use bmux_tui_components::action_row::{ActionButton, ActionRowState};
    use bmux_tui_components::dialog::{Dialog, DialogComponent};
    use bmux_tui_components::modal_frame::ModalTheme;
    canvas(cx, area, look);
    // Content behind the modal.
    let behind: String = (0..area.height)
        .map(|row| format!("{row:>3}  background content that the modal covers\n"))
        .collect();
    let body = [
        Line::raw("Discard unsaved changes to 3 files?"),
        Line::raw(""),
        Line::raw("This cannot be undone."),
    ];
    let actions = [
        ActionButton::new("keep", "Keep editing"),
        ActionButton::new("discard", "Discard"),
    ];
    let mut action_state = ActionRowState::new();
    action_state.set_focused(Some(1));
    let state = Cell::new(action_state);
    let theme = look.theme.map_or_else(
        || ModalTheme::dark(bmux_tui::style::Color::Cyan),
        |t| t.modal_theme(),
    );
    let modal = DialogComponent::new(
        "confirm",
        Dialog::new(&body, &actions, theme).title("Discard changes"),
        &state,
    );
    let background = bmux_tui::composition::TextBlock::new(behind);
    let overlay = Overlay::new(background, modal).modal("confirm".into());
    fill(cx, &overlay, area);
}

fn picker(cx: &mut PaintCx<'_, '_>, area: Rect, look: &Look) {
    use bmux_tui_components::picker_frame::{PickerFrame, PickerFrameComponent, PickerFramePolicy};
    use bmux_tui_components::selectable_list::{
        SelectableListComponent, SelectableListItem, SelectableListPolicy, SelectableListState,
    };
    canvas(cx, area, look);
    for row in 0..area.height {
        write(
            cx,
            area.x,
            area.y + row,
            area.width,
            &format!("{row:>3}  editor text behind the palette"),
            muted(look),
        );
    }
    let items: Vec<SelectableListItem> = [
        "Open file",
        "Open recent",
        "Save all",
        "Split right",
        "Split down",
        "Toggle sidebar",
        "Reload window",
        "Change theme",
        "Keyboard shortcuts",
        "Quit",
    ]
    .iter()
    .map(|name| SelectableListItem::new(*name, *name))
    .collect();
    let mut state = SelectableListState::new(Some(1));
    state.set_focused(Some(1));
    let state = Cell::new(state);
    // The list sits on the picker's raised surface.
    let list = themed(
        SelectableListComponent::new("commands", &items, &state)
            .policy(SelectableListPolicy::interactive()),
        look,
        |c, t| {
            c.styles(
                t.for_surface(bmux_tui_components::theme::ComponentSurfaceDepth::Raised)
                    .selectable_list_styles(),
            )
        },
    );
    let frame = PickerFrame::new()
        .title("Command palette")
        .footer("↑↓ move · Enter run · Esc close")
        .policy(PickerFramePolicy::palette());
    let frame = match look.theme {
        Some(theme) => frame.styles(theme.picker_frame_styles()),
        None => frame,
    };
    let component = PickerFrameComponent::new("palette", frame, list);
    fill(cx, &component, area);
}

fn form(cx: &mut PaintCx<'_, '_>, area: Rect, look: &Look) {
    use bmux_tui_components::date_picker::{
        DatePicker, DatePickerComponent, DatePickerMode, DatePickerState,
    };
    use bmux_tui_components::text_input::{TextInputPolicy, TextInputState};
    use bmux_tui_components::text_input_box::{TextInputBoxComponent, TextInputBoxPolicy};
    canvas(cx, area, look);
    let column = (area.width / 2).min(48);
    let name = RefCell::new(TextInputState::new(
        bmux_text_edit::TextEditBuffer::from_text("Ada Lovelace"),
    ));
    let email = RefCell::new(TextInputState::default());
    let notes = RefCell::new(TextInputState::default());
    let mut y = area.y + 1;
    for (id, label, state, focused, error, help, placeholder) in [
        (
            "name",
            "Name",
            &name,
            true,
            None,
            Some("Your full name"),
            "",
        ),
        (
            "email",
            "Email",
            &email,
            false,
            Some("Email is required"),
            None,
            "you@example.com",
        ),
        (
            "notes",
            "Notes",
            &notes,
            false,
            None,
            Some("Markdown supported"),
            "Anything else?",
        ),
    ] {
        let mut component = TextInputBoxComponent::new(id, TextInputPolicy::chat_composer(), state)
            .label(label)
            .required(id != "notes")
            .placeholder(placeholder)
            .policy(TextInputBoxPolicy::labeled_field().focused(focused));
        if let Some(help) = help {
            component = component.help(help);
        }
        if let Some(error) = error {
            component = component.error(error);
        }
        let component = themed(component, look, |c, t| {
            c.styles(t.text_input_box_styles())
                .field_styles(t.form_field_styles())
        });
        let size = place(
            cx,
            &component,
            area.x + 2,
            y,
            Rect::new(area.x + 2, y, column, area.bottom().saturating_sub(y)),
        );
        y = y.saturating_add(size.height + 1);
    }

    let value = chrono::NaiveDate::from_ymd_opt(2026, 1, 31)
        .and_then(|date| date.and_hms_opt(9, 30, 0))
        .expect("valid date");
    let date = RefCell::new(DatePickerState::new(value));
    let picker = DatePickerComponent::new("date", DatePicker::new(DatePickerMode::Date), &date);
    let picker = match look.theme {
        Some(theme) => DatePickerComponent::new(
            "date",
            DatePicker::new(DatePickerMode::Date).styles(theme.date_picker_styles()),
            &date,
        ),
        None => picker,
    };
    let x = area.x + 2 + column + 2;
    place(
        cx,
        &picker,
        x,
        area.y + 1,
        Rect::new(x, area.y + 1, area.right().saturating_sub(x), area.height),
    );
}

fn feedback(cx: &mut PaintCx<'_, '_>, area: Rect, look: &Look) {
    use bmux_tui_components::empty_state::EmptyStateComponent;
    use bmux_tui_components::toast_stack::{
        ToastItem, ToastSeverity, ToastStackComponent, ToastStackState,
    };
    canvas(cx, area, look);
    let half = area.width / 2;
    let body = [Line::raw("Create a file or open a folder to get started.")];
    let actions = [
        Line::raw("Ctrl+N  New file"),
        Line::raw("Ctrl+O  Open folder"),
    ];
    let empty = themed(
        EmptyStateComponent::new("empty", "No files open")
            .icon("◇")
            .body(&body)
            .actions(&actions),
        look,
        |c, t| c.styles(t.empty_state_styles()),
    );
    fill(cx, &empty, Rect::new(area.x, area.y, half, area.height));

    let toasts = [
        ToastItem::new("saved", "Saved")
            .body("Changes persisted to disk")
            .severity(ToastSeverity::Success),
        ToastItem::new("sync", "Syncing")
            .body("Uploading 3 of 12 files")
            .severity(ToastSeverity::Info),
        ToastItem::new("quota", "Disk almost full")
            .body("Only 1.2 GB left on the volume that holds the cache")
            .severity(ToastSeverity::Warning),
        ToastItem::new("failed", "Build failed").severity(ToastSeverity::Error),
        ToastItem::new("plain", "Heads up").body("A plain notification"),
    ];
    let state = Cell::new(ToastStackState::default());
    let stack = themed(
        ToastStackComponent::new("toasts", &toasts, &state),
        look,
        |c, t| c.styles(t.toast_stack_styles()),
    );
    fill(
        cx,
        &stack,
        Rect::new(area.x + half, area.y, area.width - half, area.height),
    );
}

fn details(cx: &mut PaintCx<'_, '_>, area: Rect, look: &Look) {
    use bmux_tui::composition::TextBlock;
    use bmux_tui_components::card::{Card, CardButton, CardSection, CardSegment};
    use bmux_tui_components::disclosure::{Disclosure, DisclosureMode};
    use bmux_tui_components::labeled_details::{DetailItem, LabeledDetailsComponent};
    canvas(cx, area, look);
    let column = area.width / 2;
    let items = [
        DetailItem::new("Name", "silver/sales/orders"),
        DetailItem::new("Owner", "data-platform"),
        DetailItem::new("Updated", "2026-01-31 09:30"),
        DetailItem::new(
            "Description",
            "Daily orders rolled up by region.\nRefreshed hourly.",
        ),
        DetailItem::new("Rows", "1,204,331"),
    ];
    let details = themed(
        LabeledDetailsComponent::new("details", &items),
        look,
        |c, t| c.styles(t.labeled_details_styles()),
    );
    let size = place(
        cx,
        &details,
        area.x + 1,
        area.y,
        Rect::new(area.x + 1, area.y, column.saturating_sub(2), area.height),
    );

    let mut y = area.y + size.height + 1;
    for (id, mode) in [
        ("expanded", DisclosureMode::Expanded),
        ("collapsed", DisclosureMode::Collapsed),
    ] {
        let builder = Disclosure::builder(id, "read src/main.rs")
            .summary("120 lines")
            .body(TextBlock::new("fn main() {\n    run();\n}"))
            .mode(mode);
        let builder = match look.theme {
            Some(theme) => builder.styles(theme.disclosure_styles()),
            None => builder,
        };
        let disclosure = builder.build();
        let size = place(
            cx,
            &disclosure,
            area.x + 1,
            y,
            Rect::new(
                area.x + 1,
                y,
                column.saturating_sub(2),
                area.bottom().saturating_sub(y),
            ),
        );
        y = y.saturating_add(size.height + 1);
    }

    let card: Card<u8> = Card::new()
        .title(vec![
            CardSegment::action(vec![Span::raw("▾")], 0),
            CardSegment::text(vec![Span::raw("ana · 2 comments")]),
        ])
        .right(CardSegment::action(vec![Span::raw("○ Viewed")], 1))
        .sections(vec![CardSection::lines(vec![
            Line::raw("This looks good to me."),
            Line::raw("One nit about the naming below."),
        ])])
        .buttons(vec![
            CardButton {
                label: "Reply".to_owned(),
                action: 2,
            },
            CardButton {
                label: "Resolve".to_owned(),
                action: 3,
            },
        ])
        .footer(vec![Span::raw("src/lib.rs:12")]);
    let width = (area.width - column).saturating_sub(2).min(50);
    let rows = card.rows(0, usize::from(width));
    for (row, line) in (0..area.height).zip(&rows.lines) {
        cx.write_line(
            LocalRect::terminal(Rect::new(area.x + column + 1, area.y + row, width, 1)),
            line,
        );
    }
}

fn charts(cx: &mut PaintCx<'_, '_>, area: Rect, look: &Look) {
    use bmux_tui_components::bar_chart::{BarChartComponent, BarChartItem, BarChartPolicy};
    use bmux_tui_components::canvas::{Canvas, CanvasBounds, CanvasPoint};
    use bmux_tui_components::chart::{
        Chart, ChartAxes, ChartAxis, ChartAxisVisibility, ChartBounds, ChartDataset,
        ChartLegendPlacement, ChartPoint, ChartPolicy,
    };
    canvas(cx, area, look);
    let half_w = area.width / 2;
    let half_h = area.height / 2;
    let a: Vec<ChartPoint> = (0..40)
        .map(|i| ChartPoint::new(f64::from(i), 20.0 + 15.0 * (f64::from(i) / 5.0).sin()))
        .collect();
    let b: Vec<ChartPoint> = (0..40)
        .map(|i| ChartPoint::new(f64::from(i), 10.0 + f64::from(i) * 0.6))
        .collect();
    let datasets = [
        ChartDataset::line("latency", &a),
        ChartDataset::line("load", &b),
    ];
    let x_labels = ["0", "10", "20", "30", "40"];
    let y_labels = ["0", "20", "40"];
    let chart = Chart::new(&datasets, ChartBounds::new(0.0, 40.0, 0.0, 40.0))
        .axes(ChartAxes {
            x: ChartAxis::empty().title("minutes").labels(&x_labels),
            y: ChartAxis::empty().title("ms").labels(&y_labels),
            legend: true,
        })
        .policy(
            ChartPolicy::compact()
                .axes(ChartAxisVisibility::Visible)
                .legend(ChartLegendPlacement::TopRight),
        );
    let chart = themed(chart, look, |c, t| c.styles(t.chart_styles()));
    fill(cx, &chart, Rect::new(area.x, area.y, half_w, half_h));

    let items = [
        BarChartItem::new("alpha", 5),
        BarChartItem::new("beta", 12),
        BarChartItem::new("gamma", 2),
        BarChartItem::new("delta", 9),
        BarChartItem::new("epsilon-long-label", 7),
    ];
    let bars = themed(
        BarChartComponent::new("usage", &items).policy(BarChartPolicy::with_values()),
        look,
        |c, t| c.styles(t.bar_chart_styles()),
    );
    fill(
        cx,
        &bars,
        Rect::new(area.x + half_w + 1, area.y, area.width - half_w - 1, half_h),
    );

    let points: Vec<CanvasPoint> = (0..24)
        .map(|i| {
            let t = f64::from(i) / 24.0 * std::f64::consts::TAU;
            CanvasPoint::new(t.cos(), t.sin(), "•")
        })
        .collect();
    let canvas_component = Canvas::new(&points, CanvasBounds::new(-1.2, 1.2, -1.2, 1.2));
    fill(
        cx,
        &canvas_component,
        Rect::new(
            area.x,
            area.y + half_h + 1,
            half_w,
            area.height - half_h - 1,
        ),
    );
}

fn code(cx: &mut PaintCx<'_, '_>, area: Rect, look: &Look) {
    use bmux_tui_components::diff_viewer::{DiffViewerInput, DiffViewerLayout, diff_viewer_rows};
    use bmux_tui_components::source_viewer::{SourceViewerInput, source_viewer_rows};
    use bmux_tui_components::terminal_viewer::{
        TerminalViewerInput, TerminalViewerSizing, terminal_viewer_rows,
    };
    canvas(cx, area, look);
    let half_w = area.width / 2;
    let third_h = area.height / 3;
    let source = SourceViewerInput {
        label: "src/lib.rs",
        styled_lines: None,
        contents: "pub fn add(a: u8, b: u8) -> u8 {\n    a + b\n}\n\n/// Subtract.\npub fn sub(a: u8, b: u8) -> u8 {\n    a - b\n}\n// 界面",
        start_line: 98,
        max_lines: 30,
        truncated_message: "more lines",
        line_numbers: true,
    };
    let rows = source_viewer_rows(source, half_w);
    write_lines(cx, Rect::new(area.x, area.y, half_w, third_h * 2), &rows);

    let diff = DiffViewerInput {
        label: "src/main.rs",
        old_text: "fn main() {\n    let x = 1;\n    old();\n    done();\n}\n",
        new_text: "fn main() {\n    let x = 1;\n    new();\n    also_new();\n    done();\n}\n",
        old_start_line: 1,
        new_start_line: 1,
        line_numbers_known: true,
        title: "Edit",
        subtitle: Some("src/main.rs"),
        argument_bytes: None,
        truncated: false,
        layout: DiffViewerLayout::Auto { breakpoint: 100 },
    };
    let width = area.width - half_w - 1;
    let rows = match look.theme {
        Some(theme) => bmux_tui_components::diff_viewer::diff_viewer_rows_with_style(
            diff,
            width,
            bmux_tui_components::diff_viewer::DiffViewerStyle::from(theme),
        ),
        None => diff_viewer_rows(diff, width),
    };
    write_lines(
        cx,
        Rect::new(area.x + half_w + 1, area.y, width, third_h * 2),
        &rows,
    );

    let terminal = TerminalViewerInput {
        output: "$ cargo test\r\n   Compiling demo v0.1.0\r\n\x1b[32m    Finished\x1b[0m test profile in 1.2s\r\n\x1b[1;31merror\x1b[0m: 1 test failed\r\n",
        columns: 60,
        rows: 6,
        exit_code: Some(101),
        timed_out: Some(false),
        elapsed: Some("1.4s"),
        show_status: true,
        output_truncated: false,
        output_bytes: None,
        retained_output_bytes: None,
        sizing: TerminalViewerSizing::Compact,
    };
    let rows = terminal_viewer_rows(terminal, half_w);
    write_lines(
        cx,
        Rect::new(
            area.x,
            area.y + third_h * 2 + 1,
            half_w,
            area.height - third_h * 2 - 1,
        ),
        &rows,
    );

    use bmux_tui_components::terminal_view::{TerminalState, TerminalViewComponent};
    let mut state = TerminalState::new(40, 6, 100);
    state.feed(b"$ ls\r\nCargo.toml  \x1b[34msrc\x1b[0m  \x1b[1;32mtarget\x1b[0m\r\n$ ");
    let view = TerminalViewComponent::new("term", &state);
    fill(
        cx,
        &view,
        Rect::new(
            area.x + half_w + 1,
            area.y + third_h * 2 + 1,
            width.min(40),
            (area.height - third_h * 2 - 1).min(6),
        ),
    );
}

fn write_lines(cx: &mut PaintCx<'_, '_>, area: Rect, lines: &[Line]) {
    for (row, line) in (0..area.height).zip(lines) {
        cx.write_line(
            LocalRect::terminal(Rect::new(area.x, area.y + row, area.width, 1)),
            line,
        );
    }
}

fn text(cx: &mut PaintCx<'_, '_>, area: Rect, look: &Look) {
    use bmux_tui::composition::TextBlock;
    use bmux_tui_components::scroll_view::ScrollViewState;
    use bmux_tui_components::text_view::{TextViewComponent, TextViewPolicy};
    use bmux_tui_components::virtual_list::{VirtualList, VirtualListComponent, VirtualListState};
    canvas(cx, area, look);
    let half_w = area.width / 2;
    let theme = look.theme_or_default();
    let mut lines = Vec::new();
    for i in 0..80 {
        lines.push(Line::from_spans([
            Span::styled(format!("{i:>3} "), theme.muted),
            Span::styled(
                "The quick brown fox jumps over the lazy dog; ",
                text_style(look),
            ),
            Span::styled("link", theme.link),
            Span::styled(" and ", text_style(look)),
            Span::styled("warning", theme.warning),
        ]));
    }
    let mut scroll = ScrollViewState::new();
    scroll.set_vertical_offset(10);
    let state = Cell::new(scroll);
    let view = themed(
        TextViewComponent::new("text", &lines, &state).policy(TextViewPolicy::scrollable()),
        look,
        |c, t| c.styles(t.text_view_styles()),
    );
    fill(cx, &view, Rect::new(area.x, area.y, half_w, area.height));

    let list = (0_u64..40).fold(VirtualList::new("log"), |list, key| {
        list.component(
            key,
            TextBlock::new(format!("message {key}\n  a second line for message {key}")),
        )
    });
    let list_state = RefCell::new(VirtualListState::new(0));
    let component = VirtualListComponent::new("log", &list, &list_state);
    fill(
        cx,
        &component,
        Rect::new(
            area.x + half_w + 1,
            area.y,
            area.width - half_w - 1,
            area.height,
        ),
    );
}

fn plane(cx: &mut PaintCx<'_, '_>, area: Rect, look: &Look) {
    use std::collections::BTreeMap;

    use bmux_tui_components::plane::{
        ItemEmphasis, ItemId, ItemRole, Plane, PlaneCamera, PlaneIndex, PlaneItem, PlaneState,
        PlaneStyles, WorldRect,
    };
    canvas(cx, area, look);
    let styles = PlaneStyles::from(look.theme_or_default());
    let roles = [
        ItemRole::Other,
        ItemRole::Upstream,
        ItemRole::Selected,
        ItemRole::Downstream,
        ItemRole::Marked,
        ItemRole::Other,
    ];
    let mut items = BTreeMap::new();
    for i in 0..24_u32 {
        let (column, row) = (i % 4, i / 4);
        let rect = WorldRect::new(f64::from(column) * 44.0, f64::from(row) * 7.0, 30.0, 4.0);
        let id = ItemId(u64::from(i));
        let mut item = PlaneItem::new(id, rect, format!("item_{i}"));
        item.emphasis = ItemEmphasis {
            role: roles[usize::try_from(i).unwrap_or(0) % roles.len()],
            hovered: i == 5,
            faded: i == 11,
            folded: false,
            tone_border: false,
        };
        items.insert(id, item);
    }
    let index = PlaneIndex::from_items(items.values().map(|item| (item.id, item.rect)));
    let mut state = PlaneState::default();
    state.set_viewport(area);
    state.set_camera(PlaneCamera::new(80.0, 20.0, 1.0));
    Plane::new(&items, &index, styles).paint(cx, &mut state, area);
}
