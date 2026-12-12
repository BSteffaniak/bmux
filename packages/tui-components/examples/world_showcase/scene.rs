//! The world showcase's scene: a gallery of live panels over a floor holding a small plane, a
//! caller-owned orbit camera, and input routed through each panel's perspective.

use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};

use bmux_keyboard::{KeyCode, KeyStroke};
use bmux_tui::event::{Event, MouseButton, MouseEvent, MouseEventKind};
use bmux_tui::geometry::{Point, Rect, Size};
use bmux_tui::paint::PaintCx;
use bmux_tui::projection::ProjectionClass;
use bmux_tui::resample::{GlyphSummary, ResampleOptions};
use bmux_tui::style::{Color, Style};
use bmux_tui::text::Line;
use bmux_tui_components::chart::ChartPoint;
use bmux_tui_components::plane::{
    CardInterior, ItemEmphasis, ItemId, ItemRole, Plane, PlaneCamera, PlaneIndex, PlaneItem,
    PlaneItems, PlaneOptions, PlaneState, PlaneStyles, WorldRect,
};
use bmux_tui_components::scroll_view::ScrollViewState;
use bmux_tui_components::table::{TableRow, TableState};
use bmux_tui_components::theme::ComponentTheme;
use bmux_tui_components::world::{
    CameraController, OrbitCamera, Placement, Surface, SurfaceFrame, SurfaceId, Vec3, World,
    WorldInput, WorldLayout,
};

use crate::support::samples::{self, Body, Panel};
use crate::support::{self, Handled};

/// A panel's size in cells.
pub const PANEL: Size = Size::new(40, 13);
/// The world width of a panel's column.
pub const COLUMN: f64 = 0.1;
/// The radius of the gallery's arc: the panels face its centre, in front of them.
pub const RADIUS: f64 = 10.0;
/// The angle between neighbouring panels on the arc, in degrees.
pub const STEP: f64 = 27.0;
/// The floor's size in cells.
pub const FLOOR: Size = Size::new(64, 32);
/// The floor's identity.
pub const FLOOR_ID: SurfaceId = SurfaceId(100);

/// How long one spin step lasts.
const SPIN_STEP: Duration = Duration::from_millis(50);

/// The HUD's entries at their widest.
pub const HUD: &support::Hud<'static> = &[
    ("yaw", "-180°"),
    ("pitch", "-90°"),
    ("distance", "99.9"),
    ("fov", "120°"),
    ("drawn", "5 of 5"),
    ("focus", "release notes"),
    ("pointer -> surface cell", "199,59 -> release notes 99,29"),
    ("selected row", "12"),
    ("floor stage", "12"),
];

/// The help, most important first.
pub const KEYS: &support::Keys<'static> = &[
    ("q", "quit"),
    ("Esc", "leave panel"),
    ("arrows drag", "orbit"),
    ("shift+arrows", "pan"),
    ("+/- wheel", "dolly"),
    ("[ ]", "fov"),
    ("Tab", "face panel"),
    ("f", "fit"),
    ("space", "spin"),
    ("click", "focus / select"),
];

/// The gallery's panels: what each shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Content {
    /// The orders table (clicks select rows).
    Table,
    /// Source code.
    Code,
    /// A line chart.
    Revenue,
    /// Styled text (the wheel scrolls it while focused).
    Notes,
}

impl Content {
    /// The panels, in gallery order.
    pub const ALL: [Self; 4] = [Self::Table, Self::Revenue, Self::Code, Self::Notes];

    const fn title(self) -> &'static str {
        match self {
            Self::Table => "orders",
            Self::Code => "pipeline.rs",
            Self::Revenue => "revenue",
            Self::Notes => "release notes",
        }
    }

    const fn tone(self) -> Color {
        match self {
            Self::Table => Color::Rgb(110, 210, 140),
            Self::Code => Color::Rgb(230, 180, 90),
            Self::Revenue => Color::Rgb(240, 120, 150),
            Self::Notes => Color::Rgb(180, 140, 250),
        }
    }

    /// The panel's surface identity.
    #[must_use]
    pub fn id(self) -> SurfaceId {
        let index = Self::ALL.iter().position(|c| *c == self).unwrap_or(0);
        SurfaceId(u64::try_from(index).unwrap_or(0))
    }
}

/// Where panel `index` of the gallery sits: on an arc around a point `RADIUS` in front of the
/// middle (`+z`), facing it, left to right.
#[must_use]
pub fn placement(index: usize) -> Placement {
    let count = f64::from(u32::try_from(Content::ALL.len()).unwrap_or(1));
    let at = f64::from(u32::try_from(index).unwrap_or(0));
    let angle = ((at - (count - 1.0) / 2.0) * STEP).to_radians();
    let center = Vec3::new(
        RADIUS * libm::sin(angle),
        0.0,
        RADIUS.mul_add(-libm::cos(angle), RADIUS),
    );
    Placement::turned(center, -angle, 0.0, 0.0, COLUMN)
}

/// The floor: a horizontal surface in front of the gallery, its top row away from the default
/// camera.
#[must_use]
pub fn floor() -> Placement {
    Placement::new(
        Vec3::new(0.0, -1.6, 2.0),
        Vec3::X,
        Vec3::new(0.0, 0.0, -1.0),
        0.15,
    )
    .unwrap_or(Placement::facing_viewer(Vec3::ZERO, 0.15))
}

/// The floor's plane: a grid of cards.
pub struct FloorItems {
    items: Vec<PlaneItem<'static>>,
    /// The index of the items.
    pub index: PlaneIndex,
}

impl FloorItems {
    fn new() -> Self {
        let tones = [
            Color::Rgb(110, 210, 140),
            Color::Rgb(120, 180, 255),
            Color::Rgb(240, 120, 150),
            Color::Rgb(230, 180, 90),
        ];
        let mut items = Vec::new();
        for row in 0..5_u32 {
            for column in 0..3_u32 {
                let k = row * 3 + column;
                let id = ItemId(u64::from(k));
                let rect = WorldRect::new(
                    f64::from(column).mul_add(21.0, 3.0),
                    f64::from(row).mul_add(6.2, 1.0),
                    16.0,
                    4.0,
                );
                let mut item = PlaneItem::new(id, rect, format!("stage {k:02}"));
                item.tone = tones[usize::try_from(k % 4).unwrap_or(0)];
                items.push(item);
            }
        }
        let index = PlaneIndex::from_items(items.iter().map(|item| (item.id, item.rect)));
        Self { items, index }
    }
}

/// The floor's items, with the selected one emphasised.
struct FloorView<'a> {
    floor: &'a FloorItems,
    selected: Option<ItemId>,
}

impl PlaneItems for FloorView<'_> {
    fn item(&self, id: ItemId) -> Option<PlaneItem<'_>> {
        let mut item = self.floor.items.iter().find(|item| item.id == id)?.clone();
        if self.selected == Some(id) {
            item.emphasis = ItemEmphasis::new(ItemRole::Selected);
        }
        Some(item)
    }

    fn card_lines(&self, id: ItemId, interior: &CardInterior) -> Vec<Line> {
        let _ = interior;
        vec![Line::raw(format!("{} jobs", id.0 * 7 % 23 + 2))]
    }
}

/// What the surfaces show: the panels' and the floor's caller-owned state.
pub struct Data {
    rows: Vec<TableRow>,
    table: RefCell<TableState>,
    lines: Vec<Line>,
    scroll: Cell<ScrollViewState>,
    revenue: Vec<ChartPoint>,
    floor: FloorItems,
    plane: RefCell<PlaneState>,
    /// The selected item of the floor's plane.
    pub floor_selected: Option<ItemId>,
}

/// The showcase: what the surfaces show, the camera and the input state.
pub struct Showcase {
    /// What the surfaces show.
    pub data: Data,
    /// The camera (caller-owned).
    pub camera: OrbitCamera,
    controller: CameraController,
    /// Focus and pointer capture.
    pub input: WorldInput,
    /// The layout the last frame was painted with.
    pub layout: Option<WorldLayout>,
    /// The viewport the last frame was painted in.
    pub viewport: Rect,
    /// The panel Tab faces next.
    pub facing: usize,
    /// The slow orbit is running.
    pub spinning: bool,
    /// The cell under the pointer: the surface and local cell it shows.
    pub hover: Option<(Point, Option<(SurfaceId, Point)>)>,
    fitted: bool,
}

impl Showcase {
    /// The showcase, fitted on its first frame.
    #[must_use]
    pub fn new() -> Self {
        let mut plane = PlaneState::default();
        plane.set_camera(PlaneCamera::new(
            f64::from(FLOOR.width) / 2.0,
            f64::from(FLOOR.height) / 2.0,
            1.0,
        ));
        Self {
            data: Data {
                rows: samples::order_rows(),
                table: RefCell::new(TableState::new(Some(0))),
                lines: samples::styled_text(),
                scroll: Cell::new(ScrollViewState::new()),
                revenue: samples::series(3, 0, 32),
                floor: FloorItems::new(),
                plane: RefCell::new(plane),
                floor_selected: None,
            },
            camera: OrbitCamera {
                pitch: 0.3,
                ..OrbitCamera::DEFAULT
            },
            controller: CameraController::default(),
            input: WorldInput::default(),
            layout: None,
            viewport: Rect::default(),
            facing: 0,
            spinning: false,
            hover: None,
            fitted: false,
        }
    }

    /// The selected table row.
    #[must_use]
    pub fn selected_row(&self) -> Option<usize> {
        self.data.table.borrow().selected()
    }

    /// The selected item of the floor's plane.
    #[must_use]
    pub const fn floor_selected(&self) -> Option<ItemId> {
        self.data.floor_selected
    }
}

impl Data {
    fn panel(&self, content: Content) -> Panel<'_> {
        let body = match content {
            Content::Table => Body::Table {
                rows: &self.rows,
                state: &self.table,
            },
            Content::Code => Body::Code {
                source: samples::CODE,
            },
            Content::Revenue => Body::Chart {
                series: &self.revenue,
            },
            Content::Notes => Body::Text {
                lines: &self.lines,
                scroll: &self.scroll,
            },
        };
        Panel::new(content.title(), content.title(), content.tone(), body)
    }

    /// The world of this frame, built from the caller state.
    #[must_use]
    pub fn world(&self) -> World<'_> {
        let mut world = World::new("showcase")
            .resample(ResampleOptions::new().glyphs(GlyphSummary::Representative));
        for (index, content) in Content::ALL.into_iter().enumerate() {
            world.push(Surface::component(
                content.id(),
                placement(index),
                PANEL,
                self.panel(content),
            ));
        }
        let items = &self.floor;
        let plane = &self.plane;
        let selected = self.floor_selected;
        world.push(
            Surface::paint(FLOOR_ID, floor(), FLOOR, move |cx, frame| {
                paint_floor(cx, frame, items, plane, selected);
            })
            .layer(-1)
            .fill(Style::new().bg(Color::Rgb(22, 24, 30))),
        );
        world
    }
}

impl Showcase {
    /// Paint the showcase into `area`.
    pub fn render(&mut self, cx: &mut PaintCx<'_, '_>, area: Rect) {
        support::clear(cx, area);
        let hud = support::hud_rows(area.width, HUD);
        let keys = support::key_rows(area.width, KEYS);
        let (viewport, footer) = support::split_footer(area, hud + keys);
        let world = self.data.world();
        if !self.fitted {
            self.camera.fit(&world, viewport);
            self.fitted = true;
        }
        let layout = world.layout(&self.camera.camera(), viewport);
        world.paint(cx, &layout);
        drop(world);
        self.viewport = viewport;
        self.paint_hud(cx, footer, &layout);
        self.layout = Some(layout);
    }

    /// The class of the projection a surface is drawn through.
    // For the frame tests; the example itself does not ask.
    #[allow(dead_code)]
    #[must_use]
    pub fn class(&self, id: SurfaceId) -> Option<ProjectionClass> {
        let layout = self.layout.as_ref()?;
        Some(layout.surface(id)?.view.projection().class())
    }

    fn paint_hud(&self, cx: &mut PaintCx<'_, '_>, footer: Rect, layout: &WorldLayout) {
        let degrees = f64::to_degrees;
        let focused = self
            .input
            .focused()
            .map_or_else(|| "-".to_owned(), |id| name(id).to_owned());
        let pointer = self.hover.map_or_else(
            || "-".to_owned(),
            |(terminal, shown)| {
                shown.map_or_else(
                    || format!("{},{} -> nothing", terminal.x, terminal.y),
                    |(id, local)| {
                        format!(
                            "{},{} -> {} {},{}",
                            terminal.x,
                            terminal.y,
                            name(id),
                            local.x,
                            local.y
                        )
                    },
                )
            },
        );
        let row = self
            .selected_row()
            .map_or_else(|| "-".to_owned(), |row| row.to_string());
        let stage = self
            .floor_selected()
            .map_or_else(|| "-".to_owned(), |id| format!("{:02}", id.0));
        let hud = support::hud_rows(footer.width, HUD);
        support::hud(
            cx,
            support::rows(footer, 0, hud),
            HUD,
            &[
                format!("{:.0}°", degrees(self.camera.yaw)),
                format!("{:.0}°", degrees(self.camera.pitch)),
                format!("{:.1}", self.camera.distance),
                format!("{:.0}°", degrees(self.camera.fov_y)),
                format!(
                    "{} of {}",
                    layout.placed().len(),
                    layout.placed().len() + layout.culled().len()
                ),
                focused,
                pointer,
                row,
                stage,
            ],
        );
        let keys = Rect::new(
            footer.x,
            footer.y + hud,
            footer.width,
            footer.height.saturating_sub(hud),
        );
        support::keys(cx, keys, KEYS);
    }

    /// Handle one terminal event at `now`.
    pub fn handle(&mut self, event: &Event, now: Instant) -> Handled {
        match event {
            Event::Key(key) => self.key(*key, now),
            Event::Mouse(mouse) => self.mouse(*mouse),
            Event::Resize(_) => Handled::REDRAW,
            _ => Handled::NONE,
        }
    }

    fn key(&mut self, stroke: KeyStroke, now: Instant) -> Handled {
        let mut focus_lost = false;
        if self.input.focused().is_some() {
            if stroke.key == KeyCode::Escape {
                self.blur();
                return Handled::REDRAW;
            }
            if let Some(layout) = self.layout.take() {
                let world = self.data.world();
                let routed = self.input.route(&Event::Key(stroke), &world, &layout);
                drop(world);
                self.layout = Some(layout);
                if routed.focus_changed {
                    // The focused panel is no longer drawn: it lost the focus.
                    self.sync_table_focus();
                    focus_lost = true;
                }
                if routed.consumed() {
                    return Handled::REDRAW;
                }
            }
        }
        match stroke.key {
            KeyCode::Char('q') | KeyCode::Escape => return Handled::QUIT,
            KeyCode::Tab => {
                let content = Content::ALL[self.facing % Content::ALL.len()];
                let world = self.data.world();
                let viewport = self.viewport;
                self.camera.face(&world, content.id(), viewport);
                drop(world);
                self.facing = (self.facing + 1) % Content::ALL.len();
                self.spinning = false;
            }
            KeyCode::Char('f') => {
                let world = self.data.world();
                let viewport = self.viewport;
                self.camera.fit(&world, viewport);
            }
            KeyCode::Char(' ') => {
                self.spinning = !self.spinning;
                return Handled::animate(self.spinning.then(|| now + SPIN_STEP));
            }
            _ => {
                if !self.controller.key(stroke, &mut self.camera) {
                    return if focus_lost {
                        Handled::REDRAW
                    } else {
                        Handled::NONE
                    };
                }
            }
        }
        Handled::REDRAW
    }

    /// Show the table as focused exactly while its surface has the world's focus.
    fn sync_table_focus(&self) {
        let table = self.input.focused() == Some(Content::Table.id());
        self.data.table.borrow_mut().set_focused(table);
    }

    /// Leave the focused panel.
    fn blur(&mut self) {
        self.input.blur();
        self.data.table.borrow_mut().set_focused(false);
    }

    fn mouse(&mut self, mouse: MouseEvent) -> Handled {
        let Some(layout) = self.layout.take() else {
            return Handled::NONE;
        };
        let handled = self.mouse_with(mouse, &layout);
        self.layout = Some(layout);
        handled
    }

    fn mouse_with(&mut self, mouse: MouseEvent, layout: &WorldLayout) -> Handled {
        if mouse.kind == MouseEventKind::Move {
            self.hover = Some((
                mouse.position,
                layout
                    .surface_at(mouse.position)
                    .map(|(placed, local)| (placed.id, local)),
            ));
        }
        // A camera drag keeps the pointer until it ends.
        if self.controller.is_dragging() {
            return if self.controller.mouse(mouse, &mut self.camera) {
                Handled::REDRAW
            } else {
                Handled::NONE
            };
        }
        let world = self.data.world();
        let routed = self.input.route(&Event::Mouse(mouse), &world, layout);
        drop(world);
        if routed.focus_changed {
            self.sync_table_focus();
        }
        if routed.consumed() {
            return Handled::REDRAW;
        }
        // A click on the floor selects the plane's item there.
        if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left))
            && routed.surface == Some(FLOOR_ID)
            && let Some(local) = routed.local
        {
            let selected =
                self.data
                    .plane
                    .borrow()
                    .item_at(&self.data.floor.index, local.x, local.y);
            self.data.floor_selected = selected;
        }
        let moved = self.controller.mouse(mouse, &mut self.camera);
        if moved || routed.needs_redraw() || mouse.kind == MouseEventKind::Move {
            Handled::REDRAW
        } else {
            Handled::NONE
        }
    }

    /// An animation frame at `now`: one spin step.
    // Shared with the example's animation timer only; the frame tests do not call it.
    #[allow(dead_code)]
    pub fn frame(&mut self, now: Instant) -> Option<Instant> {
        if !self.spinning {
            return None;
        }
        self.camera.orbit(0.02, 0.0);
        Some(now + SPIN_STEP)
    }
}

impl Default for Showcase {
    fn default() -> Self {
        Self::new()
    }
}

/// A surface's name, for the HUD.
fn name(id: SurfaceId) -> &'static str {
    if id == FLOOR_ID {
        return "floor";
    }
    Content::ALL
        .into_iter()
        .find(|content| content.id() == id)
        .map_or("?", Content::title)
}

/// Paint the floor's plane, choosing each item's detail by how large the floor draws it: near
/// cards are cards, farther ones pills, the farthest points.
fn paint_floor(
    cx: &mut PaintCx<'_, '_>,
    frame: &SurfaceFrame<'_>,
    floor: &FloorItems,
    plane: &RefCell<PlaneState>,
    selected: Option<ItemId>,
) {
    let viewport = Rect::new(0, 0, frame.size.width, frame.size.height);
    let mut state = plane.borrow_mut();
    state.set_viewport(viewport);
    let probe = state.clone();
    let view = frame.view;
    let scale = move |rect: &WorldRect| {
        let centre = probe.to_screen(rect.x + rect.width / 2.0, rect.y + rect.height / 2.0);
        view.scale_at(centre.into()).unwrap_or(0.0)
    };
    let items = FloorView { floor, selected };
    let styles = PlaneStyles::from(ComponentTheme::opaque_dark());
    let _ = Plane::new(&items, &floor.index, styles)
        .options(PlaneOptions {
            overview: None,
            zoom_control: None,
            ..PlaneOptions::DEFAULT
        })
        .hit_prefix("floor")
        .detail_scale(&scale)
        .paint(cx, &mut state, viewport);
}
