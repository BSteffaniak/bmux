//! The minimap: a `bmux_tui_components` plane of the city. Blocks are zones (their hues tell
//! parks from buildings), roads are connectors between the intersections, the race route is a
//! brighter connector over them, and cars and the next gate are items: points at this zoom, the
//! player selected (highlighted and labelled), rivals in their paint, the next gate marked.
//!
//! The plane's units are metres east and half-metres south (a cell is twice as tall as it is
//! wide, so the city keeps its shape): the 3D world seen from above with north up, through the
//! same mapping ([`ground`]), so a turn to the left on screen is a turn to the left on the map.
//! The large map shows more of the city and the plane's shaded overview of the whole of it.

use std::borrow::Cow;

use bmux_color::Rgb;
use bmux_tui::geometry::Rect;
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::style::{Color, Style};
use bmux_tui::text::Line;
use bmux_tui_components::plane::{
    CardInterior, Connector, ConnectorInk, ItemBounds, ItemEmphasis, ItemId, ItemRole, LabelPolicy,
    OverviewConfig, OverviewShading, Plane, PlaneCamera, PlaneIndex, PlaneItem, PlaneItems,
    PlaneOptions, PlaneScratch, PlaneState, PlaneStyles, WorldBounds, WorldRect, Zone, ZoneConfig,
};
use bmux_tui_components::theme::ComponentTheme;

use super::camera::ground;
use super::scene3d::{CarDraw, paint_of};
use crate::game::car::Role;
use crate::game::city::{BlockKind, City, Route};
use crate::game::math::Vec2;

/// The first item id of cars (car `n` is `CAR_ITEMS + n`).
const CAR_ITEMS: u64 = 1_000;
/// The id of the next gate's item.
const GATE_ITEM: u64 = 1;

/// A ground point on the plane: its world point seen from above, the world's `+x` (east) to
/// the right and `+z` (south) down.
pub fn on_plane(point: Vec2) -> (f64, f64) {
    let world = ground(point, 0.0);
    (world.x, world.z * 0.5)
}

/// A straight connector's route and the two points it joins.
type Segment = ([(f64, f64); 4], ItemBounds, ItemBounds);

/// What one frame of the map shows.
#[derive(Debug, Clone, Copy)]
pub struct MapFrame<'a> {
    /// Where the map goes.
    pub rect: Rect,
    /// The ground point at its centre.
    pub center: Vec2,
    /// How many metres its width spans.
    pub across: f64,
    /// The cars (the player first).
    pub cars: &'a [CarDraw],
    /// The race's next gate.
    pub next_gate: Option<Vec2>,
    /// Whether to show the shaded overview of the whole city.
    pub overview: bool,
}

/// The minimap's fixed parts (built once per city) and its camera.
pub struct Minimap {
    roads: Vec<Segment>,
    route: Vec<Segment>,
    zones: Vec<Zone<'static>>,
    bounds: WorldBounds,
    state: PlaneState,
    scratch: PlaneScratch,
    items: Vec<PlaneItem<'static>>,
}

impl Minimap {
    /// The map of `city`, with `route` drawn over its roads.
    #[must_use]
    pub fn new(city: &City, route: Option<&Route>) -> Self {
        // Roads join intersections drawn as points (no item), so the plane draws them as plain
        // lines, without arrowheads or ports.
        let box_of = |center: Vec2| {
            let (x, y) = on_plane(center);
            ItemBounds::new(x - 0.05, y - 0.05, 0.1, 0.1)
        };
        let segment = |a: Vec2, b: Vec2| {
            let (a, b) = (on_plane(a), on_plane(b));
            [a, a, b, b]
        };
        let roads = city
            .roads
            .iter()
            .map(|road| {
                let a = city.intersections[usize::try_from(road.a).unwrap_or(0)].center;
                let b = city.intersections[usize::try_from(road.b).unwrap_or(0)].center;
                (segment(a, b), box_of(a), box_of(b))
            })
            .collect();
        let route = route.map_or_else(Vec::new, |route| {
            let gates = &route.checkpoints;
            (0..gates.len())
                .map(|k| {
                    let (a, b) = (gates[k].pos, gates[(k + 1) % gates.len()].pos);
                    (segment(a, b), box_of(a), box_of(b))
                })
                .collect()
        });
        let zones = city
            .blocks
            .iter()
            .map(|block| {
                let (x0, y0) = on_plane(Vec2::new(block.area.min.x, block.area.max.z));
                let (x1, y1) = on_plane(Vec2::new(block.area.max.x, block.area.min.z));
                let outer = match block.kind {
                    BlockKind::Buildings => 0,
                    BlockKind::Park => 1,
                };
                Zone::new(0, outer, "", vec![WorldBounds::new(x0, y0, x1, y1)], 1)
            })
            .collect();
        let (x0, y0) = on_plane(Vec2::new(city.bounds.min.x, city.bounds.max.z));
        let (x1, y1) = on_plane(Vec2::new(city.bounds.max.x, city.bounds.min.z));
        Self {
            roads,
            route,
            zones,
            bounds: WorldBounds::new(x0, y0, x1, y1),
            state: PlaneState::default(),
            scratch: PlaneScratch::default(),
            items: Vec::new(),
        }
    }

    /// Paint `frame`: the city around its centre, its cars as points (the player selected) and
    /// the next gate marked, and the shaded overview when asked.
    pub fn paint(&mut self, cx: &mut PaintCx<'_, '_>, frame: &MapFrame<'_>) {
        let MapFrame {
            rect,
            center,
            across,
            cars,
            next_gate,
            overview,
        } = *frame;
        if rect.is_empty() {
            return;
        }
        // The plane paints its zones, lines and items, not its ground: the map is opaque.
        cx.fill(
            LocalRect::terminal(rect),
            " ",
            Style::new().bg(Color::Rgb(24, 26, 32)),
        );
        self.collect_items(cars, next_gate);
        let index = PlaneIndex::from_items(self.items.iter().map(|item| (item.id, item.rect)));
        let zoom = f64::from(rect.width) / across.max(1.0);
        let (x, y) = on_plane(center);
        self.state.set_viewport(rect);
        self.state.set_camera(PlaneCamera::new(x, y, zoom));

        let road_ink = ConnectorInk::new(1, Rgb::new(150, 152, 160));
        let route_ink = ConnectorInk::new(4, Rgb::new(255, 190, 40));
        let connectors: Vec<Connector<'_>> = self
            .roads
            .iter()
            .map(|(points, a, b)| Connector::new(points, *a, *b, road_ink))
            .chain(
                self.route
                    .iter()
                    .map(|(points, a, b)| Connector::new(points, *a, *b, route_ink)),
            )
            .collect();
        let options = PlaneOptions {
            zones: ZoneConfig {
                bridge_gap: 0.0,
                ..ZoneConfig::DEFAULT
            },
            labels: LabelPolicy {
                other_min_zoom: f64::INFINITY,
                max_other: 0,
                ..LabelPolicy::DEFAULT
            },
            overview: overview.then_some(OverviewConfig {
                min_viewport: (30, 10),
                ..OverviewConfig::DEFAULT
            }),
            zoom_control: None,
            ..PlaneOptions::DEFAULT
        };
        let styles = PlaneStyles::from(ComponentTheme::opaque_dark());
        let view = MapView { items: &self.items };
        let mut plane = Plane::new(&view, &index, styles)
            .connectors(&connectors)
            .zones(&self.zones)
            .options(options)
            .bounds(self.bounds)
            .hit_prefix("minimap");
        if overview {
            plane = plane.overview_shading(OverviewShading::DEFAULT);
        }
        let _ = plane.paint_with_scratch(cx, &mut self.state, rect, &mut self.scratch);
    }

    /// The frame's items: the next gate, then traffic, rivals and the player (later items are
    /// drawn on top).
    fn collect_items(&mut self, cars: &[CarDraw], next_gate: Option<Vec2>) {
        self.items.clear();
        if let Some(gate) = next_gate {
            let (x, y) = on_plane(gate);
            let mut item = PlaneItem::new(
                ItemId(GATE_ITEM),
                WorldRect::new(x - 4.0, y - 2.0, 8.0, 4.0),
                "next",
            );
            item.tone = Color::Rgb(255, 190, 40);
            item.emphasis = ItemEmphasis::new(ItemRole::Marked);
            self.items.push(item);
        }
        for pass in 0..3 {
            for car in cars {
                let rank = match car.role {
                    Role::Traffic => 0,
                    Role::Rival(_) => 1,
                    Role::Player => 2,
                };
                if rank != pass {
                    continue;
                }
                let (x, y) = on_plane(car.pose.pos);
                let label = match car.role {
                    Role::Player => Cow::Borrowed("you"),
                    Role::Rival(n) => Cow::Owned(format!("R{}", n + 1)),
                    Role::Traffic => Cow::Borrowed(""),
                };
                let mut item = PlaneItem::new(
                    ItemId(CAR_ITEMS + u64::from(car.id.0)),
                    WorldRect::new(x - 2.5, y - 1.25, 5.0, 2.5),
                    label,
                );
                let paint = paint_of(car.role, car.paint);
                item.tone = match car.role {
                    Role::Traffic => Color::Rgb(150, 150, 156),
                    _ => Color::Rgb(paint.r, paint.g, paint.b),
                };
                item.layer = pass;
                if car.role == Role::Player {
                    item.emphasis = ItemEmphasis::new(ItemRole::Selected);
                }
                self.items.push(item);
            }
        }
    }
}

/// The frame's items (gates, then traffic, rivals and the player; looked up by a linear
/// search, so in no particular id order).
struct MapView<'a> {
    items: &'a [PlaneItem<'static>],
}

impl PlaneItems for MapView<'_> {
    fn item(&self, id: ItemId) -> Option<PlaneItem<'_>> {
        self.items.iter().find(|item| item.id == id).cloned()
    }

    fn card_lines(&self, id: ItemId, interior: &CardInterior) -> Vec<Line> {
        let _ = (id, interior);
        Vec::new()
    }
}
