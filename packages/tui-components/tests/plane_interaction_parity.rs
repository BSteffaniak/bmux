//! Parity of the plane interaction controller with bdag's asset graph canvas input.
//!
//! `tests/plane_fixtures/interaction_libm.json` was recorded by a throwaway program that runs
//! bdag's own input code, assembled verbatim from bdag commit
//! `b93547ebc6c7252857d9c7910065fa67a8e35fdd` (`graph_view.rs`'s camera, `graph_input.rs`'s
//! `on_graph_mouse`, `graph_select_at`, `graph_action`, `graph_move`, `kick`, `on_graph_frame`
//! and `minimap_jump`, `selection.rs`'s `toggle_region`, and `view/graph.rs`'s `draw_region`
//! and the minimap's rectangle), around a harness standing in for bdag's application policy
//! (select and reveal, toggle a mark, add a range, open details, clear the selection). It
//! replays scripted sessions after bdag's interaction tests and random sessions (wheel zooms
//! and pans, presses, drags below and beyond a cell, ctrl-drag boxes, releases of every button,
//! hover moves, right presses, overview jumps and drags, keyboard actions and animation frames
//! at jittered times, in viewports with and without an overview) and records, after every
//! input: the drawn and target cameras (bit patterns), the anchor, hover, the gesture, the
//! box, the box as painted, frame timers, the application calls bdag made, and the selection.
//!
//! This test drives a [`PlaneController`] through the same inputs, applies the same policy to
//! its [`PlaneOutcome`]s, and requires every recorded value to match: cameras bit for bit
//! (bdag's code with `libm`'s `exp`/`log`), everything else exactly. `interaction_std.json`
//! holds the cameras of bdag's code verbatim (the platform's `exp`/`ln`), matched to 1e-12;
//! every discrete result of that run equals the libm run's (the recorder checks it).
//!
//! One deliberate difference: a pointer outside the viewport (while a drag is captured) hovers
//! nothing in BMUX, where bdag could hover an item drawn off screen. The expected hover follows
//! BMUX's rule for those moves, and the test counts them.

#![cfg(feature = "plane")]

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use bmux_tui::buffer::Buffer;
use bmux_tui::event::{MouseButton, MouseEvent, MouseEventKind, MouseModifiers};
use bmux_tui::frame::Frame;
use bmux_tui::geometry::{Point, Rect};
use bmux_tui::paint::PaintCx;
use bmux_tui::snapshot::buffer_snapshot;
use bmux_tui::style::{Color, Style};
use bmux_tui_components::plane::{
    Heading, ItemId, OverviewConfig, OverviewLayout, PlaneCamera, PlaneController, PlaneIndex,
    PlaneInputContext, PlaneOutcome, PlaneState, WorldRect,
};
use serde_json::{Value, json};

fn fixture(name: &str) -> Value {
    let path = format!("{}/tests/plane_fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    serde_json::from_str(&text).expect("fixture JSON")
}

fn float(v: &Value) -> f64 {
    f64::from_bits(u64::from_str_radix(v.as_str().expect("hex float"), 16).expect("hex float"))
}

fn hex(x: f64) -> Value {
    Value::String(format!("{:016x}", x.to_bits()))
}

fn camera_json(c: PlaneCamera) -> Value {
    json!([hex(c.x), hex(c.y), hex(c.zoom)])
}

fn uint(v: &Value) -> u64 {
    v.as_u64().expect("unsigned")
}

fn small(v: &Value) -> u16 {
    u16::try_from(uint(v)).expect("u16")
}

fn rect(v: &Value) -> Rect {
    Rect::new(small(&v[0]), small(&v[1]), small(&v[2]), small(&v[3]))
}

fn id_json(id: Option<ItemId>) -> Value {
    id.map_or(Value::Null, |id| json!(id.0))
}

fn fnv1a64(text: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in text.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// bdag's region color (`theme.special`); the same in all its themes' fixture.
const REGION_STYLE: Style = Style::new().fg(Color::Rgb(0xc0, 0x84, 0xfc));

/// A bdag layout as plane items: node `i` is `ItemId(i)`.
struct Items {
    index: PlaneIndex,
    parents: Vec<BTreeSet<ItemId>>,
    children: Vec<BTreeSet<ItemId>>,
}

impl Items {
    fn new(layout: &Value) -> Self {
        let size = &layout["node_size"];
        let (w, h) = (float(&size[0]), float(&size[1]));
        let index = PlaneIndex::from_items(
            layout["nodes"]
                .as_array()
                .expect("nodes")
                .iter()
                .enumerate()
                .map(|(i, n)| {
                    (
                        ItemId(u64::try_from(i).expect("u64")),
                        WorldRect::new(float(&n[0]), float(&n[1]), w, h),
                    )
                }),
        );
        let links = |key: &str| -> Vec<BTreeSet<ItemId>> {
            layout[key]
                .as_array()
                .expect("links")
                .iter()
                .map(|l| {
                    l.as_array()
                        .expect("list")
                        .iter()
                        .map(|v| ItemId(uint(v)))
                        .collect()
                })
                .collect()
        };
        Self {
            index,
            parents: links("parents"),
            children: links("children"),
        }
    }

    fn position(id: ItemId) -> usize {
        usize::try_from(id.0).expect("usize")
    }

    /// bdag_graph's `Layout::reachable`.
    fn reachable(&self, from: ItemId, upstream: bool) -> BTreeSet<ItemId> {
        let mut seen = BTreeSet::new();
        let mut stack = vec![from];
        while let Some(n) = stack.pop() {
            let next = if upstream {
                &self.parents[Self::position(n)]
            } else {
                &self.children[Self::position(n)]
            };
            for &m in next {
                if m != from && seen.insert(m) {
                    stack.push(m);
                }
            }
        }
        seen
    }
}

/// The application side of a session: bdag's selection policy over the controller's outcomes.
struct Session {
    items: Items,
    state: PlaneState,
    controller: PlaneController,
    selected: Option<ItemId>,
    marked: BTreeSet<ItemId>,
    anchor: Option<ItemId>,
    base: Instant,
    events: Vec<Value>,
    scheduled: Vec<u64>,
    now: Instant,
}

impl Session {
    fn new(spec: &Value) -> Self {
        let items = Items::new(&spec["layout"]);
        let mut state = PlaneState::default();
        state.set_viewport(rect(&spec["viewport"]));
        let c = &spec["camera"];
        state.set_camera(PlaneCamera::new(float(&c[0]), float(&c[1]), float(&c[2])));
        let ids = |v: &Value| -> BTreeSet<ItemId> {
            v.as_array()
                .expect("ids")
                .iter()
                .map(|v| ItemId(uint(v)))
                .collect()
        };
        let base = Instant::now();
        Self {
            items,
            state,
            controller: PlaneController::default(),
            selected: spec["selected"].as_u64().map(ItemId),
            marked: ids(&spec["marked"]),
            anchor: None,
            base,
            events: Vec::new(),
            scheduled: Vec::new(),
            now: base,
        }
    }

    fn schedule(&mut self, next: Option<Instant>) {
        if let Some(at) = next {
            let after = at.duration_since(self.now);
            self.scheduled
                .push(u64::try_from(after.as_millis()).expect("ms"));
        }
    }

    /// bdag's `graph_select`: select, reveal, record, kick.
    fn select(&mut self, id: ItemId) {
        self.events.push(json!(["select", id.0]));
        self.selected = Some(id);
        let next = self
            .controller
            .reveal(&mut self.state, &self.items.index, id, self.now);
        self.events.push(json!(["selection", id.0]));
        self.schedule(next);
    }

    fn toggle(&mut self, id: ItemId) {
        if !self.marked.remove(&id) {
            self.marked.insert(id);
        }
    }

    /// bdag's reaction to each outcome (`on_graph_mouse`'s release arms, `graph_select_at`).
    fn apply(&mut self, outcome: &PlaneOutcome) -> Value {
        match outcome {
            PlaneOutcome::Click { item, modifiers } => {
                if modifiers.ctrl {
                    self.events.push(json!(["toggle", item.0]));
                    self.toggle(*item);
                    self.anchor = Some(*item);
                } else if modifiers.alt {
                    self.events.push(json!(["range", item.0]));
                    self.marked.insert(*item);
                } else {
                    self.marked.clear();
                    self.anchor = Some(*item);
                    self.select(*item);
                }
            }
            PlaneOutcome::Activate(item) => {
                assert_eq!(Some(*item), self.selected);
                self.marked.clear();
                self.events.push(json!(["activate", item.0]));
            }
            PlaneOutcome::EmptyClick => {
                self.marked.clear();
                self.anchor = None;
                self.selected = None;
                self.events.push(json!(["selection", null]));
            }
            PlaneOutcome::BoxSelect { items, .. } => {
                self.events.push(json!([
                    "region",
                    items.iter().map(|i| i.0).collect::<Vec<_>>()
                ]));
                for &id in items {
                    self.toggle(id);
                }
            }
            PlaneOutcome::ContextAt { item, .. } => {
                let Some(item) = *item else {
                    return json!("canvas");
                };
                if !self.marked.contains(&item) {
                    self.marked.clear();
                    self.anchor = Some(item);
                }
                if self.selected != Some(item) {
                    self.select(item);
                }
                return json!("node");
            }
            _ => {}
        }
        Value::Null
    }

    fn overview(&self) -> Option<OverviewLayout> {
        OverviewLayout::compute(
            self.items.index.bounds(),
            self.state.visible_world(),
            self.state.viewport(),
            &OverviewConfig::DEFAULT,
        )
    }

    fn key(&mut self, name: &str) -> bool {
        let (index, now) = (&self.items.index, self.now);
        let response = match name {
            "pan_left" => self.controller.pan(&mut self.state, Heading::Left, now),
            "pan_right" => self.controller.pan(&mut self.state, Heading::Right, now),
            "pan_up" => self.controller.pan(&mut self.state, Heading::Up, now),
            "pan_down" => self.controller.pan(&mut self.state, Heading::Down, now),
            "zoom_in" => self
                .controller
                .zoom_in(&mut self.state, index, self.selected, now),
            "zoom_out" => self
                .controller
                .zoom_out(&mut self.state, index, self.selected, now),
            "fit" => self.controller.fit(&mut self.state, index, now),
            "focus" => self.controller.focus(
                &mut self.state,
                index,
                self.selected,
                self.marked.iter().copied(),
                now,
            ),
            "lineage" => {
                let Some(s) = self.selected else {
                    return false;
                };
                let mut members = self.items.reachable(s, true);
                members.extend(self.items.reachable(s, false));
                members.insert(s);
                self.controller
                    .frame_items(&mut self.state, index, members, now)
            }
            other => panic!("key {other}"),
        };
        self.schedule(response.next_frame);
        response.outcome.needs_redraw()
    }

    fn move_selection(&mut self, name: &str) -> bool {
        let heading = match name {
            "left" => Heading::Left,
            "right" => Heading::Right,
            "up" => Heading::Up,
            _ => Heading::Down,
        };
        let empty = BTreeSet::new();
        let linked = match (heading, self.selected) {
            (Heading::Left, Some(s)) => &self.items.parents[Items::position(s)],
            (Heading::Right, Some(s)) => &self.items.children[Items::position(s)],
            _ => &empty,
        };
        let next = self.controller.move_selection(
            &self.state,
            &self.items.index,
            self.selected,
            heading,
            linked,
        );
        next.is_some_and(|n| {
            self.select(n);
            true
        })
    }

    /// The box as painted over a blank canvas, as the recorder serialized bdag's.
    fn box_cells(&self, with_rows: bool) -> Value {
        if self.controller.box_rect().is_none() {
            return Value::Null;
        }
        let v = self.state.viewport();
        let area = Rect::new(0, 0, v.right(), v.bottom());
        let mut buffer = Buffer::empty(area);
        {
            let mut frame = Frame::new(&mut buffer);
            let mut cx = PaintCx::new(&mut frame);
            self.controller.paint_box(&mut cx, v, REGION_STYLE);
        }
        let snapshot = buffer_snapshot(&buffer);
        let digest = format!("{:016x}", fnv1a64(&snapshot));
        if !with_rows {
            return json!({ "snapshot_fnv": digest });
        }
        let rows: Vec<String> = (area.y..area.bottom())
            .filter_map(|y| {
                let row = buffer.row_symbols(y)?;
                (!row.trim().is_empty()).then(|| format!("{y}:{}", row.trim_end()))
            })
            .collect();
        json!({ "rows": rows, "snapshot_fnv": digest })
    }
}

fn mouse_event(input: &Value) -> MouseEvent {
    let button = || match input["button"].as_str().expect("button") {
        "left" => MouseButton::Left,
        "right" => MouseButton::Right,
        "middle" => MouseButton::Middle,
        _ => MouseButton::Other(9),
    };
    let kind = match input["mouse"].as_str().expect("mouse") {
        "down" => MouseEventKind::Down(button()),
        "up" => MouseEventKind::Up(button()),
        "drag" => MouseEventKind::Drag(button()),
        "move" => MouseEventKind::Move,
        "scroll_up" => MouseEventKind::ScrollUp,
        "scroll_down" => MouseEventKind::ScrollDown,
        "scroll_left" => MouseEventKind::ScrollLeft,
        _ => MouseEventKind::ScrollRight,
    };
    let flag = |k: &str| input[k].as_bool().expect("flag");
    MouseEvent::new(kind, Point::new(small(&input["x"]), small(&input["y"]))).with_modifiers(
        MouseModifiers {
            shift: flag("shift"),
            alt: flag("alt"),
            ctrl: flag("ctrl"),
        },
    )
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-12 * a.abs().max(b.abs()).max(1.0)
}

#[test]
fn interaction_matches_bdag() {
    let doc = fixture("interaction_libm.json");
    let platform = fixture("interaction_std.json");
    assert_eq!(
        doc["bdag"].as_str(),
        Some("b93547ebc6c7252857d9c7910065fa67a8e35fdd")
    );
    let sessions = doc["sessions"].as_array().expect("sessions");
    let platform = platform["sessions"].as_array().expect("sessions");
    assert_eq!(sessions.len(), platform.len());
    let mut steps = 0;
    let mut offscreen_moves = 0;
    let mut outcomes = BTreeSet::new();
    for (session, platform) in sessions.iter().zip(platform) {
        let spec = &session["spec"];
        let name = spec["name"].as_str().expect("name");
        assert_eq!(platform["name"].as_str(), Some(name));
        let scripted = !name.starts_with("random_");
        let mut s = Session::new(spec);
        let mut hover: Option<ItemId> = None;
        let mut diverged = false;
        let mut bdag_hover: Option<ItemId> = None;
        let inputs = session["inputs"].as_array().expect("inputs");
        let results = session["results"].as_array().expect("results");
        let cameras = platform["cameras"].as_array().expect("cameras");
        for (step, ((input, want), cams)) in inputs.iter().zip(results).zip(cameras).enumerate() {
            let at = format!("{name} step {step}: {input}");
            s.now = s.base + Duration::from_millis(uint(&input["t"]));
            s.events.clear();
            s.scheduled.clear();
            let overview = s.overview();
            assert_eq!(
                overview.map(|o| json!([o.rect().x, o.rect().y, o.rect().width, o.rect().height])),
                want["minimap"].as_array().map(|_| want["minimap"].clone()),
                "{at}: overview"
            );
            let mut redraw_differs = false;
            let (consumed, redraw, context) = if input.get("mouse").is_some() {
                let mouse = mouse_event(input);
                let context = PlaneInputContext::new(&s.items.index)
                    .overview(overview.as_ref())
                    .selected(s.selected);
                let response = s
                    .controller
                    .handle_mouse(&mouse, &mut s.state, &context, s.now);
                s.schedule(response.next_frame);
                outcomes.insert(
                    format!("{:?}", response.outcome)
                        .split([' ', '('])
                        .next()
                        .map(str::to_owned),
                );
                // Hover: bdag's, except that a pointer outside the viewport hovers nothing.
                let mut expected = response.outcome.clone();
                if mouse.kind == MouseEventKind::Move && want["consumed"] == json!(true) {
                    let bdag = want["hover"].as_u64().map(ItemId);
                    let now_hover = if s.state.viewport().contains(mouse.position) {
                        diverged = false;
                        bdag
                    } else {
                        offscreen_moves += 1;
                        diverged = bdag.is_some();
                        None
                    };
                    // bdag redraws when its own hover changes.
                    redraw_differs = (bdag != bdag_hover) != (now_hover != hover);
                    bdag_hover = bdag;
                    expected = if now_hover == hover {
                        PlaneOutcome::Handled
                    } else {
                        PlaneOutcome::Hover(now_hover)
                    };
                    hover = now_hover;
                    assert_eq!(response.outcome, expected, "{at}: hover outcome");
                }
                let context = s.apply(&response.outcome);
                (expected.consumed(), expected.needs_redraw(), context)
            } else if input.get("frame").is_some() {
                let next = s.controller.frame(&mut s.state, s.now);
                s.schedule(next);
                (true, true, Value::Null)
            } else if let Some(key) = input["key"].as_str() {
                (true, s.key(key), Value::Null)
            } else {
                let name = input["move"].as_str().expect("move");
                (true, s.move_selection(name), Value::Null)
            };
            assert_eq!(json!(consumed), want["consumed"], "{at}: consumed");
            // A move outside the viewport follows BMUX's hover rule (checked above).
            if !redraw_differs {
                assert_eq!(json!(redraw), want["redraw"], "{at}: redraw");
            }
            assert_eq!(context, want["context"], "{at}: context");
            assert_eq!(json!(s.events), want["events"], "{at}: application calls");
            assert_eq!(
                camera_json(s.state.camera()),
                want["camera"],
                "{at}: camera"
            );
            assert_eq!(
                camera_json(s.state.target()),
                want["target"],
                "{at}: target"
            );
            assert_eq!(
                json!(s.state.is_anchored()),
                want["anchored"],
                "{at}: anchor"
            );
            assert_eq!(s.controller.hover(), hover, "{at}: hover");
            if !diverged {
                assert_eq!(id_json(hover), want["hover"], "{at}: bdag's hover");
            }
            let gesture = s.controller.gesture().map(|g| {
                json!({
                    "start": [g.start.x, g.start.y],
                    "camera": camera_json(g.camera),
                    "moved": g.moved,
                    "node": id_json(g.item),
                    "ctrl": g.modifiers.ctrl,
                    "alt": g.modifiers.alt,
                    "minimap": g.on_overview,
                })
            });
            assert_eq!(
                gesture.unwrap_or(Value::Null),
                want["drag"],
                "{at}: gesture"
            );
            let region = s.controller.gesture().and_then(|g| {
                g.box_corner
                    .map(|c| json!([[g.start.x, g.start.y], [c.x, c.y]]))
            });
            assert_eq!(region.unwrap_or(Value::Null), want["region"], "{at}: box");
            assert_eq!(
                s.box_cells(scripted),
                want["region_cells"],
                "{at}: painted box"
            );
            assert_eq!(json!(s.scheduled), want["scheduled"], "{at}: frame timers");
            assert_eq!(
                json!(s.controller.frame_scheduled()),
                want["frame_scheduled"],
                "{at}: frame scheduled"
            );
            assert_eq!(id_json(s.selected), want["selected"], "{at}: selected");
            assert_eq!(
                json!(s.marked.iter().map(|i| i.0).collect::<Vec<_>>()),
                want["marked"],
                "{at}: marked"
            );
            assert_eq!(id_json(s.anchor), want["anchor"], "{at}: anchor item");
            // bdag's code verbatim (the platform's exp/ln): the cameras to 1e-12.
            for (got, want) in [s.state.camera(), s.state.target()]
                .iter()
                .zip(cams.as_array().expect("cameras"))
            {
                let want = PlaneCamera::new(float(&want[0]), float(&want[1]), float(&want[2]));
                assert!(
                    close(got.x, want.x) && close(got.y, want.y) && close(got.zoom, want.zoom),
                    "{at}: platform camera {got:?} vs {want:?}"
                );
            }
            steps += 1;
        }
    }
    assert!(steps > 8000, "{steps} steps");
    // Every outcome the controller produces appears in the fixture.
    for kind in [
        "Ignored",
        "Handled",
        "Redraw",
        "Pressed",
        "CameraMoved",
        "Hover",
        "Click",
        "Activate",
        "EmptyClick",
        "BoxSelecting",
        "BoxSelect",
        "ContextAt",
        "OverviewJump",
        "DragEnded",
    ] {
        assert!(
            outcomes.contains(&Some(kind.to_owned())),
            "{kind} not exercised: {outcomes:?}"
        );
    }
    eprintln!("{steps} steps, {offscreen_moves} moves outside the viewport during a drag");
}
