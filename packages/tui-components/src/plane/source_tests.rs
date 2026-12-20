//! Unit tests of painting connectors from a [`ConnectorSource`] with a reused [`PlaneScratch`]:
//! what the source is asked for, and that every frame matches the slice path and a fresh
//! scratch whatever frames came before.

use std::cell::Cell;
use std::collections::BTreeMap;

use bmux_color::Rgb;
use bmux_tui::buffer::Buffer;
use bmux_tui::frame::Frame;
use bmux_tui::geometry::{Point, Rect};
use bmux_tui::paint::PaintCx;

use super::{
    Connector, ConnectorFlow, ConnectorInk, ConnectorRoute, ConnectorSource, ItemBounds, ItemId,
    Plane, PlaneCamera, PlaneIndex, PlaneItem, PlaneOptions, PlaneScratch, PlaneState, PlaneStyles,
    WorldBounds, WorldRect,
};
use crate::theme::ComponentTheme;

/// The buffer every frame is painted into; viewports lie inside it.
const SCREEN: Rect = Rect::new(0, 0, 140, 50);

/// A connector's points, source, target and ink.
type Route = (Vec<(f64, f64)>, ItemBounds, ItemBounds, ConnectorInk);

/// A plane of `layers × rows` items of 30 × 4 laid out along `flow`, each item linked to one
/// item of the next layer (some through four-point routes), with varied inks.
struct Scene {
    items: BTreeMap<ItemId, PlaneItem<'static>>,
    index: PlaneIndex,
    routes: Vec<Route>,
    options: PlaneOptions,
}

impl Scene {
    fn new(flow: ConnectorFlow, layers: u32, rows: u32) -> Self {
        // Against the axis, layers advance toward smaller coordinates.
        let sense = if flow.is_reversed() { -1.0 } else { 1.0 };
        let rect = |layer: u32, row: u32| {
            if flow.is_horizontal() {
                WorldRect::new(
                    sense * f64::from(layer) * 50.0,
                    f64::from(row) * 8.0,
                    30.0,
                    4.0,
                )
            } else {
                WorldRect::new(
                    f64::from(row) * 40.0,
                    sense * f64::from(layer) * 14.0,
                    30.0,
                    4.0,
                )
            }
        };
        let id = |layer: u32, row: u32| ItemId(u64::from(layer * rows + row));
        let mut items = BTreeMap::new();
        for layer in 0..layers {
            for row in 0..rows {
                let id = id(layer, row);
                items.insert(
                    id,
                    PlaneItem::new(id, rect(layer, row), format!("item_{}", id.0)),
                );
            }
        }
        let index = PlaneIndex::from_items(items.values().map(|item| (item.id, item.rect)));
        let bounds = |r: WorldRect| ItemBounds::new(r.x, r.y, r.width, r.height);
        let mut routes = Vec::new();
        for layer in 0..layers.saturating_sub(1) {
            for row in 0..rows {
                let (s, t) = (rect(layer, row), rect(layer + 1, (row * 3 + layer) % rows));
                let k = routes.len();
                let points = match flow {
                    ConnectorFlow::LeftToRight | ConnectorFlow::RightToLeft => {
                        let (from, to) = if flow.is_reversed() {
                            ((s.x, s.y + 2.0), (t.x + t.width, t.y + 2.0))
                        } else {
                            ((s.x + s.width, s.y + 2.0), (t.x, t.y + 2.0))
                        };
                        if k % 3 == 0 {
                            let mid = f64::midpoint(from.0, to.0);
                            vec![from, (mid, from.1), (mid, to.1), to]
                        } else {
                            vec![from, to]
                        }
                    }
                    ConnectorFlow::TopToBottom | ConnectorFlow::BottomToTop => {
                        let (from, to) = if flow.is_reversed() {
                            ((s.x + 15.0, s.y), (t.x + 15.0, t.y + t.height))
                        } else {
                            ((s.x + 15.0, s.y + s.height), (t.x + 15.0, t.y))
                        };
                        if k % 3 == 0 {
                            let mid = f64::midpoint(from.1, to.1);
                            vec![from, (from.0, mid), (to.0, mid), to]
                        } else {
                            vec![from, to]
                        }
                    }
                };
                let shade = u8::try_from(k % 200).unwrap_or(0);
                // Small and exact.
                #[allow(clippy::cast_precision_loss)]
                let fade = (k % 3) as f64 * 0.3;
                let ink = ConnectorInk::new(
                    u8::try_from(k % 5).unwrap_or(0),
                    Rgb::new(40 + shade, 200 - shade / 2, 90),
                )
                .faded(fade);
                routes.push((points, bounds(s), bounds(t), ink));
            }
        }
        Self {
            items,
            index,
            routes,
            options: PlaneOptions {
                flow,
                ..PlaneOptions::DEFAULT
            },
        }
    }

    fn connectors(&self) -> Vec<Connector<'_>> {
        self.routes
            .iter()
            .map(|(points, source, target, ink)| Connector::new(points, *source, *target, *ink))
            .collect()
    }

    /// The camera on fraction `at` of the plane's extent at `zoom`.
    fn camera(&self, at: (f64, f64), zoom: f64) -> PlaneCamera {
        let b = self.index.bounds();
        PlaneCamera::new(
            b.width().mul_add(at.0, b.min_x),
            b.height().mul_add(at.1, b.min_y),
            zoom,
        )
    }
}

/// How a frame is given its connectors.
#[derive(Clone, Copy)]
enum Path<'a> {
    Slice(&'a [Connector<'a>]),
    Source(&'a dyn ConnectorSource),
}

/// Paint one frame of `scene` into [`SCREEN`] through `state` and `scratch`; its snapshot.
fn frame(
    scene: &Scene,
    options: PlaneOptions,
    path: Path<'_>,
    state: &mut PlaneState,
    viewport: Rect,
    scratch: &mut PlaneScratch,
) -> String {
    let mut buffer = Buffer::empty(SCREEN);
    let mut frame = Frame::new(&mut buffer);
    let plane = Plane::new(
        &scene.items,
        &scene.index,
        PlaneStyles::from(ComponentTheme::opaque_dark()),
    )
    .options(options);
    let plane = match path {
        Path::Slice(connectors) => plane.connectors(connectors),
        Path::Source(source) => plane.connector_source(source),
    };
    plane.paint_with_scratch(&mut PaintCx::new(&mut frame), state, viewport, scratch);
    bmux_tui::snapshot::frame_snapshot(&frame)
}

/// A frame painted with a fresh state and scratch.
fn fresh(
    scene: &Scene,
    options: PlaneOptions,
    path: Path<'_>,
    camera: PlaneCamera,
    viewport: Rect,
) -> String {
    let mut state = PlaneState::default();
    state.set_camera(camera);
    frame(
        scene,
        options,
        path,
        &mut state,
        viewport,
        &mut PlaneScratch::default(),
    )
}

/// A slice of connectors as a source that counts what it is asked for, keeping bounds.
struct Counting<'a> {
    connectors: &'a [Connector<'a>],
    bounds: Vec<WorldBounds>,
    routes: Vec<Cell<u32>>,
    inks: Vec<Cell<u32>>,
    targets: Cell<usize>,
    /// What it offers as [`ConnectorSource::target_extent`].
    extent: Option<(f64, f64)>,
}

impl<'a> Counting<'a> {
    fn new(connectors: &'a [Connector<'a>]) -> Self {
        Self {
            connectors,
            bounds: (0..connectors.len())
                .map(|index| connectors.route(index).bounds())
                .collect(),
            routes: connectors.iter().map(|_| Cell::new(0)).collect(),
            inks: connectors.iter().map(|_| Cell::new(0)).collect(),
            targets: Cell::new(0),
            extent: None,
        }
    }

    fn reset(&self) {
        for count in self.routes.iter().chain(&self.inks) {
            count.set(0);
        }
        self.targets.set(0);
    }
}

impl ConnectorSource for Counting<'_> {
    fn connector_count(&self) -> usize {
        self.connectors.len()
    }

    fn bounds(&self, index: usize) -> WorldBounds {
        self.bounds[index]
    }

    fn route(&self, index: usize) -> ConnectorRoute<'_> {
        self.routes[index].set(self.routes[index].get() + 1);
        self.connectors.route(index)
    }

    fn target(&self, index: usize) -> ItemBounds {
        self.targets.set(self.targets.get() + 1);
        self.connectors[index].target
    }

    fn target_extent(&self) -> Option<(f64, f64)> {
        self.extent
    }

    fn ink(&self, index: usize) -> ConnectorInk {
        self.inks[index].set(self.inks[index].get() + 1);
        self.connectors[index].ink
    }
}

/// A source with only the required methods: bounds and targets come from its routes.
struct RoutesOnly<'a>(&'a [Connector<'a>]);

impl ConnectorSource for RoutesOnly<'_> {
    fn connector_count(&self) -> usize {
        self.0.len()
    }

    fn route(&self, index: usize) -> ConnectorRoute<'_> {
        self.0.route(index)
    }

    fn ink(&self, index: usize) -> ConnectorInk {
        self.0[index].ink
    }
}

#[test]
fn a_source_is_asked_for_routes_and_inks_only_of_selected_connectors_once_a_frame() {
    let scene = Scene::new(ConnectorFlow::LeftToRight, 40, 30);
    let connectors = scene.connectors();
    let source = Counting::new(&connectors);
    let viewport = Rect::new(0, 0, 60, 20);
    let mut state = PlaneState::default();
    let mut scratch = PlaneScratch::default();
    // Far out every item is a point (no arrowheads: every target is looked at); close in the
    // items are cards (arrowheads: the first target decides).
    for (zoom, every_target) in [(0.05, true), (1.0, false)] {
        state.set_camera(scene.camera((0.5, 0.5), zoom));
        for _ in 0..2 {
            source.reset();
            frame(
                &scene,
                scene.options,
                Path::Source(&source),
                &mut state,
                viewport,
                &mut scratch,
            );
            let inked = source.inks.iter().filter(|count| count.get() > 0).count();
            assert!(
                inked > 0 && inked < connectors.len(),
                "zoom {zoom}: {inked} of {} selected",
                connectors.len()
            );
            for (index, (routes, inks)) in source.routes.iter().zip(&source.inks).enumerate() {
                assert!(inks.get() <= 1, "zoom {zoom}: ink {index} asked {inks:?}");
                assert_eq!(
                    routes.get(),
                    inks.get(),
                    "zoom {zoom}: route {index} asked {routes:?} (selected: {inks:?})"
                );
            }
            if every_target {
                assert_eq!(source.targets.get(), connectors.len(), "zoom {zoom}");
            } else {
                assert!(
                    (1..=connectors.len()).contains(&source.targets.get()),
                    "zoom {zoom}"
                );
            }
        }
    }
}

#[test]
fn a_source_offering_its_target_extent_is_asked_for_no_target_when_every_item_is_a_point() {
    let scene = Scene::new(ConnectorFlow::LeftToRight, 40, 30);
    let connectors = scene.connectors();
    let plain = Counting::new(&connectors);
    let mut hinted = Counting::new(&connectors);
    hinted.extent = Some(
        connectors
            .iter()
            .fold((0.0, 0.0), |(width, height), connector| {
                (
                    f64::max(width, connector.target.width),
                    f64::max(height, connector.target.height),
                )
            }),
    );
    let viewport = Rect::new(0, 0, 60, 20);
    // Far out every item is a point: the extent decides there are no arrowheads. Close in it
    // does not decide, and the targets are looked at until one gets an arrowhead.
    for (zoom, asked) in [(0.02, false), (0.05, false), (0.3, true), (1.0, true)] {
        let camera = scene.camera((0.5, 0.5), zoom);
        let expected = fresh(
            &scene,
            scene.options,
            Path::Source(&plain),
            camera,
            viewport,
        );
        hinted.reset();
        let drawn = fresh(
            &scene,
            scene.options,
            Path::Source(&hinted),
            camera,
            viewport,
        );
        assert_eq!(drawn, expected, "zoom {zoom}: the extent changes no cell");
        assert_eq!(hinted.targets.get() > 0, asked, "zoom {zoom}");
    }
}

#[test]
fn one_scratch_through_differing_frames_paints_what_a_fresh_one_and_the_slice_paint() {
    // (zoom, camera position, viewport): shrinking, growing and moving viewports.
    let frames = [
        (0.02, (0.5, 0.5), Rect::new(0, 0, 120, 40)),
        (0.3, (0.3, 0.4), Rect::new(2, 1, 60, 20)),
        (1.0, (0.6, 0.5), SCREEN),
        (0.6, (0.9, 0.1), Rect::new(10, 5, 30, 10)),
        (0.15, (0.1, 0.9), SCREEN),
        (2.0, (0.5, 0.5), Rect::new(5, 3, 80, 30)),
        (0.05, (0.5, 0.5), Rect::new(0, 0, 20, 6)),
        (0.8, (0.2, 0.7), SCREEN),
        (0.4, (0.5, 0.5), Rect::new(1, 1, 1, 1)),
        (0.4, (0.5, 0.5), Rect::new(3, 2, 100, 44)),
    ];
    for (flow, arrowhead) in [
        (ConnectorFlow::LeftToRight, '⠗'),
        (ConnectorFlow::TopToBottom, '⡤'),
        (ConnectorFlow::RightToLeft, '⠺'),
        (ConnectorFlow::BottomToTop, '⠓'),
    ] {
        let scene = Scene::new(flow, 10, 8);
        let connectors = scene.connectors();
        let source = Counting::new(&connectors);
        let routes_only = RoutesOnly(&connectors);
        let mut state = PlaneState::default();
        let mut scratch = PlaneScratch::default();
        let mut arrowheads = 0;
        for (zoom, at, viewport) in frames {
            let camera = scene.camera(at, zoom);
            state.set_camera(camera);
            let reused = frame(
                &scene,
                scene.options,
                Path::Source(&source),
                &mut state,
                viewport,
                &mut scratch,
            );
            let context = format!("{flow:?} zoom {zoom} at {at:?} in {viewport:?}");
            assert!(
                reused
                    == fresh(
                        &scene,
                        scene.options,
                        Path::Source(&source),
                        camera,
                        viewport
                    ),
                "{context}: reused scratch"
            );
            assert!(
                reused
                    == fresh(
                        &scene,
                        scene.options,
                        Path::Slice(&connectors),
                        camera,
                        viewport
                    ),
                "{context}: slice"
            );
            assert!(
                reused
                    == fresh(
                        &scene,
                        scene.options,
                        Path::Source(&routes_only),
                        camera,
                        viewport
                    ),
                "{context}: default bounds"
            );
            arrowheads += reused.matches(arrowhead).count();
        }
        assert!(arrowheads > 0, "{flow:?}: no frame drew an arrowhead");
    }
}

#[test]
fn a_target_just_off_the_viewport_keeps_its_arrowhead() {
    let viewport = Rect::new(0, 0, 60, 20);
    // Zoom 1 on the world origin: world x maps to screen x + 30, world y to y + 10. The target's
    // left edge falls 0.4 cells right of the viewport, its middle on row 10, so its arrowhead
    // sits in the last column.
    let target = WorldRect::new(30.4, -1.5, 30.0, 4.0);
    let options = PlaneOptions {
        overview: None,
        zoom_control: None,
        ..PlaneOptions::DEFAULT
    };
    // Entering from a visible item, and from an item beyond the target (a route lying wholly
    // off the viewport, within the margin).
    for source in [
        WorldRect::new(-10.0, -1.5, 30.0, 4.0),
        WorldRect::new(70.0, -1.5, 30.0, 4.0),
    ] {
        let items: BTreeMap<ItemId, PlaneItem<'static>> =
            [(ItemId(1), source), (ItemId(2), target)]
                .into_iter()
                .map(|(id, rect)| (id, PlaneItem::new(id, rect, format!("item_{}", id.0))))
                .collect();
        let scene = Scene {
            index: PlaneIndex::from_items(items.values().map(|item| (item.id, item.rect))),
            items,
            routes: vec![(
                vec![
                    (source.x + source.width, source.y + 2.0),
                    (target.x, target.y + 2.0),
                ],
                ItemBounds::new(source.x, source.y, source.width, source.height),
                ItemBounds::new(target.x, target.y, target.width, target.height),
                ConnectorInk::new(1, Rgb::new(200, 100, 50)),
            )],
            options,
        };
        let connectors = scene.connectors();
        let camera = PlaneCamera::new(0.0, 0.0, 1.0);
        let mut state = PlaneState::default();
        state.set_camera(camera);
        state.set_viewport(viewport);
        let visible = state.visible_world();
        assert!(visible.max_x < target.x, "{visible:?}");
        let mut buffer = Buffer::empty(SCREEN);
        let mut f = Frame::new(&mut buffer);
        Plane::new(
            &scene.items,
            &scene.index,
            PlaneStyles::from(ComponentTheme::opaque_dark()),
        )
        .options(options)
        .connector_source(&Counting::new(&connectors))
        .paint_with_scratch(
            &mut PaintCx::new(&mut f),
            &mut state,
            viewport,
            &mut PlaneScratch::default(),
        );
        let snapshot = bmux_tui::snapshot::frame_snapshot(&f);
        drop(f);
        assert_eq!(
            buffer.get(Point::new(59, 10)).map(|c| c.symbol.as_str()),
            Some("⠗"),
            "source {source:?}"
        );
        assert!(
            snapshot == fresh(&scene, options, Path::Slice(&connectors), camera, viewport),
            "source {source:?}"
        );
    }
}
