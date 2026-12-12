//! Plane paint benchmark: what one frame of a large composed [`Plane`] costs, in time and in
//! heap allocations. Ignored by default:
//!
//! ```text
//! cargo test --release -p bmux_tui_components --features all --lib \
//!     plane_bench::plane_metrics -- --ignored --nocapture
//! ```
//!
//! The scene is the size of a large asset graph: 3000 items of 30 x 4 world units in four outer
//! zones of five inner zones each (24 zones: an item's group shares its location's parity), the
//! first tenth of them sources and every other item linked to one to three earlier items
//! anywhere in the plane (about 5,400 S-curve connectors, with arrowheads once items are drawn
//! larger than points), arranged by `bmux_arrange`. One item is selected, so its lineage is
//! emphasised and its connectors win the cells they share.
//!
//! Each zoom (0.01, 0.1, 0.3 and 1.0, the camera on the plane's centre) paints 200 x 60 frames
//! into a reused buffer. A frame is what a caller does every frame: describe the connectors
//! (computing every ink, through the slice API, or only those of connectors near the viewport,
//! through a [`ConnectorSource`](crate::plane::ConnectorSource)) and paint the plane. The report
//! gives, per zoom, the median and fastest frame time and the allocations and bytes allocated per
//! frame on this thread (counted by the test binary's counting allocator), and a digest of the
//! frame snapshot, which must not change with an optimisation.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use bmux_color::Rgb;
use bmux_tui::buffer::Buffer;
use bmux_tui::frame::Frame;
use bmux_tui::geometry::Rect;
use bmux_tui::paint::PaintCx;
use bmux_tui::style::Color;

use crate::plane::{
    ArrangedConnector, ArrangedPlane, ConnectorInk, ItemId, ItemRole, OverviewEmphasis, Plane,
    PlaneCamera, PlaneItem, PlaneItems, PlaneOptions, PlaneScratch, PlaneState, PlaneStyles, Zone,
};
use crate::theme::ComponentTheme;

const COLS: u16 = 200;
const ROWS: u16 = 60;
const ITEMS: u32 = 3000;
const ZOOMS: [f64; 4] = [0.01, 0.1, 0.3, 1.0];
const WARMUP: usize = 10;
const FRAMES: usize = 60;

const LOCATIONS: [&str; 4] = ["loc0", "loc1", "loc2", "loc3"];
const GROUPS: [&str; 10] = [
    "grp0", "grp1", "grp2", "grp3", "grp4", "grp5", "grp6", "grp7", "grp8", "grp9",
];
const TONES: [Color; 4] = [
    Color::Rgb(110, 210, 140),
    Color::Rgb(120, 180, 255),
    Color::Rgb(240, 120, 150),
    Color::Rgb(230, 180, 90),
];

/// The arranged scene and the caller state its items borrow.
struct Scene {
    plane: ArrangedPlane<u32, &'static str>,
    labels: Vec<String>,
    zones: Vec<Zone<'static>>,
    styles: PlaneStyles,
    options: PlaneOptions,
    selected: ItemId,
    upstream: BTreeSet<ItemId>,
    downstream: BTreeSet<ItemId>,
}

/// A seeded linear congruential generator (the graph's shape must not vary between runs).
struct Lcg(u64);

impl Lcg {
    fn below(&mut self, n: u32) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        u32::try_from((self.0 >> 33) % u64::from(n.max(1))).unwrap_or(0)
    }
}

impl Scene {
    fn new() -> Self {
        let mut lcg = Lcg(7);
        let mut input: bmux_arrange::Input<u32, &'static str> = bmux_arrange::Input::default();
        for id in 0..ITEMS {
            let zones = vec![LOCATIONS[(id % 4) as usize], GROUPS[(id % 10) as usize]];
            input
                .items
                .push(bmux_arrange::Item::new(id, 30.0, 4.0).in_zones(zones));
            if id >= ITEMS / 10 {
                for _ in 0..=lcg.below(3) {
                    input.links.push((lcg.below(id), id));
                }
            }
        }
        let plane = ArrangedPlane::arrange(&input, |id| ItemId(u64::from(*id)));
        let labels = plane
            .placed
            .iter()
            .map(|p| format!("g{}/a{}", p.id % 40, p.id))
            .collect();
        let zones = plane
            .regions
            .iter()
            .map(|r| {
                Zone::new(
                    r.depth,
                    r.outer,
                    Cow::Owned(r.path.join(" / ")),
                    r.spans.clone(),
                    r.count,
                )
            })
            .collect();
        // The item nearest the plane's centre is selected.
        let (cx, cy) = plane.bounds.center();
        let selected = plane
            .placed
            .iter()
            .min_by(|a, b| {
                let d = |p: &crate::plane::ArrangedItem<u32>| {
                    let (x, y) = p.rect.center();
                    (x - cx).hypot(y - cy)
                };
                d(a).total_cmp(&d(b))
            })
            .map_or(ItemId(0), |p| p.item);
        let walk = |forward: bool| {
            let mut seen = BTreeSet::new();
            let mut stack = vec![selected];
            while let Some(at) = stack.pop() {
                for route in plane.routes() {
                    let (from, to) = if forward {
                        (route.from, route.to)
                    } else {
                        (route.to, route.from)
                    };
                    if from == at && seen.insert(to) {
                        stack.push(to);
                    }
                }
            }
            seen
        };
        let (downstream, upstream) = (walk(true), walk(false));
        let options = plane.options();
        Self {
            labels,
            zones,
            styles: PlaneStyles::from(ComponentTheme::opaque_dark()),
            options,
            selected,
            upstream,
            downstream,
            plane,
        }
    }

    /// A connector's ink, as an application computes it from its own state.
    fn ink(&self, route: &ArrangedConnector) -> ConnectorInk {
        let (from, to) = (route.from, route.to);
        if to == self.selected || (self.upstream.contains(&from) && self.upstream.contains(&to)) {
            let priority = if to == self.selected { 9 } else { 6 };
            return ConnectorInk::new(priority, Rgb::new(130, 170, 250));
        }
        if from == self.selected
            || (self.downstream.contains(&from) && self.downstream.contains(&to))
        {
            let priority = if from == self.selected { 9 } else { 6 };
            return ConnectorInk::new(priority, Rgb::new(200, 150, 250));
        }
        let base = Rgb::new(86, 90, 110);
        if to.0 % 17 == 0 {
            return ConnectorInk::new(4, Rgb::new(90, 160, 230));
        }
        if from.0 % 13 == 0 {
            return ConnectorInk::new(3, Rgb::new(220, 90, 90)).faded(0.3);
        }
        ConnectorInk::new(1, base)
    }

    fn role(&self, id: ItemId) -> ItemRole {
        if id == self.selected {
            ItemRole::Selected
        } else if self.upstream.contains(&id) {
            ItemRole::Upstream
        } else if self.downstream.contains(&id) {
            ItemRole::Downstream
        } else {
            ItemRole::Other
        }
    }
}

impl PlaneItems for Scene {
    fn item(&self, id: ItemId) -> Option<PlaneItem<'_>> {
        let placed = self.plane.placement(id)?;
        let position = usize::try_from(placed.id).ok()?;
        let mut item = PlaneItem::new(
            id,
            placed.rect,
            Cow::Borrowed(self.labels.get(position)?.as_str()),
        );
        item.degree = placed.degree;
        item.tone = TONES[(placed.id % 4) as usize];
        item.emphasis.role = self.role(id);
        Some(item)
    }

    fn overview_emphasis(&self, id: ItemId) -> OverviewEmphasis {
        self.role(id).overview_emphasis()
    }
}

/// How a frame describes its connectors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Path {
    /// Every connector built, with its ink, into a slice, painted without a scratch.
    Slice,
    /// The arrangement's routes as a connector source, inked on demand, painted with a scratch
    /// kept between frames.
    Source,
}

/// A reused frame buffer and the plane's camera at one zoom.
struct Bench {
    buffer: Buffer,
    state: PlaneState,
    scratch: PlaneScratch,
    path: Path,
}

const AREA: Rect = Rect::new(0, 0, COLS, ROWS);

impl Bench {
    fn new(scene: &Scene, zoom: f64, path: Path) -> Self {
        Self::at(scene, (0.5, 0.5), zoom, path)
    }

    /// The camera at fraction `at` of the plane's extent.
    fn at(scene: &Scene, at: (f64, f64), zoom: f64, path: Path) -> Self {
        let mut state = PlaneState::default();
        let b = scene.plane.bounds;
        let (x, y) = (
            b.width().mul_add(at.0, b.min_x),
            b.height().mul_add(at.1, b.min_y),
        );
        state.set_camera(PlaneCamera::new(x, y, zoom));
        state.set_viewport(AREA);
        Self {
            buffer: Buffer::empty(AREA),
            state,
            scratch: PlaneScratch::default(),
            path,
        }
    }

    /// Paint one frame; `inspect` sees the finished frame.
    fn frame<T>(&mut self, scene: &Scene, inspect: impl FnOnce(&Frame<'_>) -> T) -> T {
        self.buffer.reset(AREA);
        let mut frame = Frame::new(&mut self.buffer);
        {
            let mut cx = PaintCx::new(&mut frame);
            match self.path {
                Path::Slice => {
                    let connectors = scene.plane.connectors(|route| scene.ink(route));
                    Plane::new(scene, &scene.plane.index, scene.styles)
                        .connectors(&connectors)
                        .zones(&scene.zones)
                        .options(scene.options)
                        .paint(&mut cx, &mut self.state, AREA);
                }
                Path::Source => {
                    let connectors = scene.plane.connector_source(|route| scene.ink(route));
                    Plane::new(scene, &scene.plane.index, scene.styles)
                        .connector_source(&connectors)
                        .zones(&scene.zones)
                        .options(scene.options)
                        .paint_with_scratch(&mut cx, &mut self.state, AREA, &mut self.scratch);
                }
            }
        }
        inspect(&frame)
    }
}

/// FNV-1a of `text`.
fn digest(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

struct Measured {
    median: Duration,
    best: Duration,
    allocations: u64,
    bytes: u64,
    snapshot: u64,
}

fn measure(scene: &Scene, zoom: f64, path: Path) -> Measured {
    let mut bench = Bench::new(scene, zoom, path);
    let snapshot = bench.frame(scene, |frame| {
        digest(&bmux_tui::snapshot::frame_snapshot(frame))
    });
    for _ in 0..WARMUP {
        bench.frame(scene, |_| ());
    }
    let mut times = Vec::with_capacity(FRAMES);
    let mut allocated = bmux_bench::allocations::Allocations::default();
    for _ in 0..FRAMES {
        let started = Instant::now();
        let ((), cost) = bmux_bench::allocations::measure(|| bench.frame(scene, |_| ()));
        times.push(started.elapsed());
        allocated += cost;
    }
    times.sort_unstable();
    let frames = u64::try_from(FRAMES).unwrap_or(1);
    Measured {
        median: times[FRAMES / 2],
        best: times[0],
        allocations: allocated.count / frames,
        bytes: allocated.bytes / frames,
        snapshot,
    }
}

#[test]
#[ignore = "benchmark; run with --release -- --ignored --nocapture"]
fn plane_metrics() {
    let started = Instant::now();
    let scene = Scene::new();
    println!(
        "plane bench: {} items, {} connectors, {} zones, arranged in {:?}",
        scene.plane.placed.len(),
        scene.plane.routes().len(),
        scene.zones.len(),
        started.elapsed()
    );
    let paths = [Path::Slice, Path::Source];
    for path in paths {
        for zoom in ZOOMS {
            let m = measure(&scene, zoom, path);
            println!(
                "plane/{path:?}/zoom {zoom}: median {:.3} ms, best {:.3} ms, {} allocations, \
                 {} bytes per frame, snapshot {:016x}",
                m.median.as_secs_f64() * 1e3,
                m.best.as_secs_f64() * 1e3,
                m.allocations,
                m.bytes,
                m.snapshot,
            );
        }
    }
}

/// Every zoom of the scene paints something, and a connector source painted with a reused
/// scratch paints exactly the frames the slice paints without one (cells and every metadata
/// channel), frame after frame.
#[test]
fn every_path_paints_the_same_frames() {
    let scene = Scene::new();
    assert_eq!(
        scene.plane.placed.len(),
        usize::try_from(ITEMS).unwrap_or(0)
    );
    assert!(
        scene.plane.routes().len() > 5000,
        "{}",
        scene.plane.routes().len()
    );
    for (zoom, at) in ZOOMS
        .into_iter()
        .flat_map(|zoom| [(0.5, 0.5), (0.05, 0.3), (0.8, 0.9), (0.97, 0.02)].map(|at| (zoom, at)))
    {
        let mut slice = Bench::at(&scene, at, zoom, Path::Slice);
        let mut source = Bench::at(&scene, at, zoom, Path::Source);
        let painted = slice.frame(&scene, |frame| {
            frame
                .buffer()
                .cells()
                .iter()
                .filter(|c| c.symbol != " ")
                .count()
        });
        assert!(painted > 0, "zoom {zoom} at {at:?}");
        for _ in 0..2 {
            let expected = slice.frame(&scene, bmux_tui::snapshot::frame_snapshot);
            let actual = source.frame(&scene, bmux_tui::snapshot::frame_snapshot);
            assert!(expected == actual, "zoom {zoom} at {at:?}");
        }
    }
}
