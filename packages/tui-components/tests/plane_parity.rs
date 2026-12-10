//! Parity of the plane camera, overview and zoom control with bdag's asset graph canvas.
//!
//! The fixtures in `tests/plane_fixtures/` were recorded by a throwaway program that runs bdag's
//! own code, copied verbatim from bdag commit `b93547ebc6c7252857d9c7910065fa67a8e35fdd`
//! (`packages/app/src/graph_view.rs`, the camera parts of `graph_input.rs`, and `draw_minimap`
//! and `draw_zoom` with the `Braille` canvas of `view/graph.rs`), on scripted and random
//! sessions: zooms around points, pans, drags, eased steps with jittered, zero and late frame
//! times, framing, focus, reveal, overview jumps, hit tests, visibility, navigation, and painted
//! overviews and zoom sliders over existing content in all four bdag themes. Detail levels are
//! checked against bdag's card/pill/dot choice, including at zoom exactly 1 for item sizes on
//! both sides of each threshold.
//!
//! bdag calls the platform's `exp` and `ln`; BMUX uses `libm` (the platform's last bits differ
//! between systems). The program therefore ran each session twice:
//!
//! - `camera_libm.json` and `overview_libm.json`: bdag's code with `libm`'s `exp` and `log`.
//!   Every camera value must match bit for bit, every discrete result exactly, and every painted
//!   cell (symbol and style).
//! - `camera_std.json` and `overview_std.json`: bdag's code verbatim (macOS's `exp`/`ln`).
//!   Camera values must match to 1e-12 (relative); hit tests, visibility, navigation and the
//!   painted cells must match exactly.
//!
//! Values are `f64` bit patterns in hex, so nothing is lost to decimal formatting.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use bmux_tui::buffer::Buffer;
use bmux_tui::chrome::BorderSet;
use bmux_tui::frame::Frame;
use bmux_tui::geometry::Rect;
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::snapshot::buffer_snapshot;
use bmux_tui::style::{Color, Style};
use bmux_tui_components::plane::{
    DetailLevel, Heading, ItemId, OverviewConfig, OverviewEmphasis, OverviewItem, OverviewLayout,
    OverviewStyles, PlaneCamera, PlaneIndex, PlaneState, WorldBounds, WorldRect, ZoomControl,
    ZoomControlStyles,
};
use serde_json::Value;

fn fixture(name: &str) -> Value {
    let path = format!("{}/tests/plane_fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    serde_json::from_str(&text).expect("fixture JSON")
}

fn float(v: &Value) -> f64 {
    f64::from_bits(u64::from_str_radix(v.as_str().expect("hex float"), 16).expect("hex float"))
}

fn pair(v: &Value) -> (f64, f64) {
    (float(&v[0]), float(&v[1]))
}

fn uint(v: &Value) -> u64 {
    v.as_u64().expect("unsigned")
}

fn small(v: &Value) -> u16 {
    u16::try_from(uint(v)).expect("u16")
}

fn index_of(v: &Value) -> usize {
    usize::try_from(uint(v)).expect("usize")
}

fn rect(v: &Value) -> Rect {
    Rect::new(small(&v[0]), small(&v[1]), small(&v[2]), small(&v[3]))
}

fn camera(v: &Value) -> PlaneCamera {
    PlaneCamera::new(float(&v[0]), float(&v[1]), float(&v[2]))
}

fn id(v: &Value) -> ItemId {
    ItemId(uint(v))
}

fn heading(v: &Value) -> Heading {
    match v.as_str().expect("heading") {
        "left" => Heading::Left,
        "right" => Heading::Right,
        "up" => Heading::Up,
        _ => Heading::Down,
    }
}

/// A bdag layout as plane items: node `i` is `ItemId(i)`, in layout order.
struct Plane {
    index: PlaneIndex,
    parents: Vec<BTreeSet<ItemId>>,
    children: Vec<BTreeSet<ItemId>>,
}

impl Plane {
    fn new(layout: &Value) -> Self {
        let (w, h) = pair(&layout["node_size"]);
        let items = layout["nodes"]
            .as_array()
            .expect("nodes")
            .iter()
            .enumerate()
            .map(|(i, n)| {
                let (x, y) = pair(n);
                (
                    ItemId(u64::try_from(i).expect("u64")),
                    WorldRect::new(x, y, w, h),
                )
            });
        let index = PlaneIndex::from_items(items);
        let links = |key: &str| -> Vec<BTreeSet<ItemId>> {
            layout[key]
                .as_array()
                .expect("links")
                .iter()
                .map(|list| list.as_array().expect("list").iter().map(id).collect())
                .collect()
        };
        let plane = Self {
            index,
            parents: links("parents"),
            children: links("children"),
        };
        // bdag's layout bounds are the union of the node boxes in layout order.
        let b = plane.index.bounds();
        let expected = &layout["bounds"];
        assert_eq!(
            [b.min_x, b.min_y, b.max_x, b.max_y].map(f64::to_bits),
            [0, 1, 2, 3].map(|k| float(&expected[k]).to_bits()),
        );
        plane
    }

    fn rect(&self, v: &Value) -> WorldRect {
        self.index.rect(id(v)).expect("indexed node")
    }
}

/// How camera values are compared.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Exactness {
    Bits,
    Tolerance,
}

fn same(a: f64, b: f64, exactness: Exactness) -> bool {
    match exactness {
        Exactness::Bits => a.to_bits() == b.to_bits(),
        Exactness::Tolerance => {
            a.to_bits() == b.to_bits() || (a - b).abs() <= 1e-12 * a.abs().max(b.abs()).max(1.0)
        }
    }
}

fn check_camera(actual: PlaneCamera, expected: &Value, exactness: Exactness, what: &str) {
    let e = camera(expected);
    assert!(
        same(actual.x, e.x, exactness)
            && same(actual.y, e.y, exactness)
            && same(actual.zoom, e.zoom, exactness),
        "{what}: {actual:?} != {e:?}"
    );
}

fn ids(list: &[ItemId]) -> Value {
    Value::from(list.iter().map(|i| i.0).collect::<Vec<_>>())
}

fn optional_id(item: Option<ItemId>) -> Value {
    item.map_or(Value::Null, |i| Value::from(i.0))
}

/// Replay one scenario, comparing each op's expectation (from `expects`, op by op).
#[allow(clippy::too_many_lines)] // one arm per recorded operation
fn replay(scenario: &Value, expects: &[Value], exactness: Exactness) {
    let name = scenario["name"].as_str().expect("name");
    let plane = Plane::new(&scenario["layout"]);
    let viewport = rect(&scenario["viewport"]);
    let mut state = PlaneState::default();
    state.set_viewport(viewport);
    state.set_camera(camera(&scenario["camera"]));
    let base = Instant::now();
    let mut elapsed = 0_u64;
    let ops = scenario["ops"].as_array().expect("ops");
    assert_eq!(ops.len(), expects.len());
    for (step, (op, expect)) in ops.iter().zip(expects).enumerate() {
        let kind = op["op"].as_str().expect("op");
        let what = format!("{name} op {step} ({kind})");
        let mut result = Value::Null;
        // Floating results, compared like camera values.
        let mut floats: Option<Vec<f64>> = None;
        match kind {
            "zoom_by" => {
                let at = (!op["at"].is_null()).then(|| pair(&op["at"]));
                state.zoom_by(float(&op["factor"]), at);
            }
            "pan_by" => state.pan_by(float(&op["dx"]), float(&op["dy"])),
            "pan_step" => state.pan_step(heading(&op["heading"])),
            "drag_to" => state.drag_to(state.camera(), float(&op["dx"]), float(&op["dy"])),
            "place" => state.place(pair(&op["world"]), pair(&op["screen"])),
            "settle" => state.settle(),
            "step" => {
                elapsed += uint(&op["dt_ns"]);
                result = Value::from(state.step(base + Duration::from_nanos(elapsed)));
            }
            "frame_all" => state.frame(plane.index.bounds()),
            "frame_positions" => {
                let positions = op["positions"].as_array().expect("positions");
                state.frame_items(&plane.index, positions.iter().map(id));
            }
            "focus" => {
                let zoom = (!op["zoom"].is_null()).then(|| float(&op["zoom"]));
                state.focus(&plane.rect(&op["node"]), zoom);
            }
            "reveal" => state.reveal(&plane.rect(&op["node"])),
            "zoom_key" => {
                let around =
                    (!op["selected"].is_null()).then(|| plane.rect(&op["selected"]).center());
                state.zoom_toward(float(&op["factor"]), around);
            }
            "jump" => {
                let layout = OverviewLayout::compute(
                    plane.index.bounds(),
                    state.visible_world(),
                    viewport,
                    &OverviewConfig::DEFAULT,
                );
                let expected = (!op["minimap"].is_null()).then(|| rect(&op["minimap"]));
                assert_eq!(
                    layout.map(|l| l.rect()),
                    expected,
                    "{what}: overview rectangle"
                );
                if let Some(layout) = layout {
                    state.jump_to(layout.jump(small(&op["px"]), small(&op["py"])));
                }
            }
            "to_screen" => {
                let (x, y) = state.to_screen(float(&op["x"]), float(&op["y"]));
                floats = Some(vec![x, y]);
            }
            "to_world" => {
                let (x, y) = state.to_world(float(&op["x"]), float(&op["y"]));
                floats = Some(vec![x, y]);
            }
            "fit_zoom" => {
                let b = &op["bounds"];
                let bounds =
                    WorldBounds::new(float(&b[0]), float(&b[1]), float(&b[2]), float(&b[3]));
                floats = Some(vec![state.fit_zoom(bounds)]);
            }
            "node_at" => {
                result = optional_id(state.item_at(&plane.index, small(&op["x"]), small(&op["y"])));
            }
            "visible" => result = ids(&state.visible(&plane.index)),
            "status_order" => result = ids(&state.visible_by_distance(&plane.index)),
            "move_start" => result = optional_id(state.nearest_visible(&plane.index)),
            "neighbor" => {
                let heading = heading(&op["heading"]);
                let node = index_of(&op["from"]);
                let none = BTreeSet::new();
                let linked = match heading {
                    Heading::Left => &plane.parents[node],
                    Heading::Right => &plane.children[node],
                    _ => &none,
                };
                result =
                    optional_id(state.neighbor(&plane.index, id(&op["from"]), heading, linked));
            }
            "detail" => {
                // bdag draws cards for live and reflowed items, pills for labels, dots for
                // points.
                let rect = plane.index.rect(ItemId(0)).expect("a node");
                result = Value::from(match state.detail_level(&rect) {
                    DetailLevel::Live | DetailLevel::Reflowed => "card",
                    DetailLevel::Label => "pill",
                    DetailLevel::Thumbnail | DetailLevel::Point => "dot",
                });
            }
            other => panic!("{what}: unknown op {other}"),
        }
        check_camera(
            state.camera(),
            &expect["camera"],
            exactness,
            &format!("{what}: camera"),
        );
        check_camera(
            state.target(),
            &expect["target"],
            exactness,
            &format!("{what}: target"),
        );
        if exactness == Exactness::Bits {
            assert_eq!(
                Value::from(state.is_anchored()),
                expect["anchored"],
                "{what}: anchored"
            );
        }
        if let Some(values) = floats {
            let expected: Vec<f64> = match &expect["result"] {
                Value::Array(list) => list.iter().map(float).collect(),
                single => vec![float(single)],
            };
            assert_eq!(values.len(), expected.len(), "{what}");
            for (a, e) in values.iter().zip(&expected) {
                assert!(same(*a, *e, exactness), "{what}: {a} != {e}");
            }
        } else {
            assert_eq!(result, expect["result"], "{what}: result");
        }
    }
}

#[test]
fn camera_matches_bdag_bit_for_bit() {
    let doc = fixture("camera_libm.json");
    let scenarios = doc["scenarios"].as_array().expect("scenarios");
    assert!(scenarios.len() >= 50);
    for scenario in scenarios {
        let expects: Vec<Value> = scenario["ops"]
            .as_array()
            .expect("ops")
            .iter()
            .map(|op| op["expect"].clone())
            .collect();
        replay(scenario, &expects, Exactness::Bits);
    }
}

/// The default detail thresholds are checked where bdag's renderer and BMUX's levels could
/// disagree: at zoom exactly 1 (where `focus` lands), with items that are cards, pills and
/// dots there. bdag draws a card only from 3 rows and 10 columns, whatever the zoom, so an item
/// too small to reflow must not be `Live` at zoom 1.
#[test]
fn camera_fixtures_check_detail_levels_at_zoom_one() {
    let doc = fixture("camera_libm.json");
    let mut seen = BTreeSet::new();
    for scenario in doc["scenarios"].as_array().expect("scenarios") {
        for op in scenario["ops"].as_array().expect("ops") {
            if op["op"] == "detail"
                && camera(&op["expect"]["camera"]).zoom.to_bits() == 1.0f64.to_bits()
            {
                seen.insert(op["expect"]["result"].as_str().expect("a level").to_owned());
            }
        }
    }
    let all: BTreeSet<String> = ["card", "dot", "pill"].map(str::to_owned).into();
    assert_eq!(seen, all);
}

#[test]
fn camera_matches_bdag_with_platform_math_to_rounding() {
    let libm = fixture("camera_libm.json");
    let platform = fixture("camera_std.json");
    let scenarios = libm["scenarios"].as_array().expect("scenarios");
    let expects = platform["scenarios"].as_array().expect("scenarios");
    assert_eq!(scenarios.len(), expects.len());
    for (scenario, expects) in scenarios.iter().zip(expects) {
        replay(
            scenario,
            expects.as_array().expect("expects"),
            Exactness::Tolerance,
        );
    }
}

fn rgb(v: &Value) -> Color {
    let hex = v.as_str().expect("color").trim_start_matches('#');
    let channel = |k: usize| u8::from_str_radix(&hex[k..k + 2], 16).expect("hex color");
    Color::Rgb(channel(0), channel(2), channel(4))
}

/// The content under the overlays (the same as the recording program's).
fn prefill(cx: &mut PaintCx<'_, '_>, size: (u16, u16)) {
    for y in 0..size.1 {
        for x in 0..size.0 {
            let k = (x / 3 + y) % 3;
            let symbol = ["·", "x", " "][usize::from(k)];
            let k = u8::try_from(k).expect("small");
            let style = Style::new()
                .fg(Color::Rgb(200, 10 * k, 7))
                .bg(Color::Rgb(9, 20, 30 * k));
            cx.set_cell(i32::from(x), i64::from(y), symbol, style);
        }
    }
}

/// The styles bdag's minimap and zoom slider use, as a caller supplies them.
fn styles(s: &Value) -> (OverviewStyles, ZoomControlStyles) {
    let bg = rgb(&s["overview_background"]);
    let zoom_bg = rgb(&s["zoom_background"]);
    let fg = |key: &str| Style::new().fg(rgb(&s[key]));
    let on_zoom = |key: &str| Style::new().fg(rgb(&s[key])).bg(zoom_bg);
    (
        OverviewStyles {
            background: Style::new().bg(bg),
            border: Style::new().fg(rgb(&s["overview_border"])).bg(bg),
            border_set: BorderSet::ROUNDED,
            item: fg("item"),
            related: fg("related"),
            marked: fg("marked"),
            selected: fg("selected"),
            viewport: fg("viewport"),
        },
        ZoomControlStyles {
            buttons: on_zoom("buttons"),
            filled: on_zoom("filled"),
            knob: on_zoom("knob"),
            marker: on_zoom("marker"),
            track: on_zoom("track"),
            label: on_zoom("label"),
        },
    )
}

fn emphasis(v: &Value) -> OverviewEmphasis {
    match v.as_str().expect("emphasis") {
        "selected" => OverviewEmphasis::Selected,
        "marked" => OverviewEmphasis::Marked,
        "related" => OverviewEmphasis::Related,
        _ => OverviewEmphasis::Normal,
    }
}

/// FNV-1a, 64-bit, of a string's bytes.
fn fnv1a64(text: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in text.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

#[test]
fn overview_and_zoom_control_paint_bdags_cells() {
    let doc = fixture("overview_libm.json");
    let platform = fixture("overview_std.json");
    let scenes = doc["scenes"].as_array().expect("scenes");
    let platform = platform["scenes"].as_array().expect("scenes");
    assert_eq!(scenes.len(), platform.len());
    let mut shown = 0;
    for (scene, platform) in scenes.iter().zip(platform) {
        let name = scene["name"].as_str().expect("name");
        let plane = Plane::new(&scene["layout"]);
        let canvas = rect(&scene["canvas"]);
        let size = (small(&scene["buffer"][0]), small(&scene["buffer"][1]));
        let mut state = PlaneState::default();
        state.set_viewport(canvas);
        state.set_camera(camera(&scene["camera"]));
        let (overview_styles, zoom_styles) = styles(&scene["styles"]);
        let items: Vec<OverviewItem> = plane
            .index
            .iter()
            .zip(scene["emphasis"].as_array().expect("emphasis"))
            .map(|((_, rect), e)| OverviewItem::new(rect, emphasis(e)))
            .collect();
        let mut buffer = Buffer::empty(Rect::new(0, 0, size.0, size.1));
        let mut overview = None;
        {
            let mut frame = Frame::new(&mut buffer);
            let mut cx = PaintCx::new(&mut frame);
            prefill(&mut cx, size);
            let zoom = state.camera().zoom;
            cx.with_child(0, 0, LocalRect::terminal(canvas), |cx| {
                let visible = state.visible_world();
                overview = OverviewLayout::compute(
                    plane.index.bounds(),
                    visible,
                    canvas,
                    &OverviewConfig::DEFAULT,
                );
                if let Some(layout) = overview {
                    layout.paint(cx, items.iter().copied(), visible, &overview_styles);
                }
                ZoomControl::DEFAULT.paint(cx, canvas, zoom, &zoom_styles);
            });
        }
        let expected = (!scene["expect_minimap"].is_null()).then(|| rect(&scene["expect_minimap"]));
        assert_eq!(
            overview.map(|o| o.rect()),
            expected,
            "{name}: overview rectangle"
        );
        shown += usize::from(overview.is_some());
        let cells = buffer_snapshot(&buffer);
        assert_eq!(
            cells,
            scene["expect_cells"].as_str().expect("cells"),
            "{name}: painted cells"
        );
        assert_eq!(
            platform["expect_minimap"], scene["expect_minimap"],
            "{name}"
        );
        assert_eq!(
            format!("{:016x}", fnv1a64(&cells)),
            platform["expect_cells_fnv1a64"].as_str().expect("digest"),
            "{name}: cells of bdag with platform math"
        );
    }
    assert!(shown >= 20, "the scenes exercise the overview ({shown})");
}
