//! Root plugin surface benchmark: what a plugin's retained UI costs the attach client per
//! frame, ignored by default and built only with the `surface-bench` feature:
//!
//! ```text
//! cargo test --release -p bmux_cli --features surface-bench --lib \
//!     runtime::attach::runtime::surface_bench::surface_metrics -- --ignored --nocapture
//! ```
//!
//! Each scenario attaches one pane at 160x48 beside the root surfaces real producers publish: a
//! sidebar split on the left (a list of cards painted as text runs, a hit region per card and
//! the selection metadata copy needs) and a tab strip split on top (a hit region per tab). Per
//! frame, a producer changes what the scenario says and the attach client renders the frame
//! with the real renderer into memory. Phases per frame:
//!
//! - `publish`: the producer's publication reaching the surface registry (validation and
//!   storage), as an in-process producer publishes.
//! - `wire`: the same publication as an out-of-process producer sends it: encoded to JSON,
//!   decoded by the client and lowered into the registries (`published_presentations::apply`).
//! - `render`: the attach frame, from the registry change to the bytes written.
//!
//! Scenarios: `surfaces/idle` (the pane streams, no producer changes), `surfaces/sidebar-card`
//! (one card's status changes each frame), `surfaces/hover-sweep` (the hovered tab moves each
//! frame, republished with its hover style and marked dirty, as producers show hover today),
//! `surfaces/menu` (a menu opens and closes over the panes) and `surfaces/toasts` (a toast
//! stack grows and shrinks). See docs/development/render-performance.md.

use super::*;
use crate::runtime::attach::state::{AttachViewState, PaneRenderBuffer};
use bmux_attach_layout_protocol::{
    AttachFocusTarget, AttachRect, AttachScene, AttachSurface, AttachSurfaceKind, PaneLayoutNode,
};
use bmux_attach_pipeline::render::append_pane_output;
use bmux_bench::metrics::{PhaseRecorder, Probe, Report, Scenario};
use bmux_client::{AttachLayoutState, AttachOpenInfo};
use bmux_plugin::layout::{LayoutEdge, LayoutExtent, PluginLayoutId, PluginLayoutSnapshot};
use bmux_plugin::surface::{
    PluginSurface, PluginSurfaceCursor, PluginSurfaceId, PluginSurfaceMetadata,
    PluginSurfaceRegion, PluginSurfaceSnapshot, PublishedPresentation,
};
use bmux_plugin::{RenderNamedColor, RenderOp, RenderStyle};
use bmux_presentation_scene::scene::{Anchor, Insets, OverlayArea, OverlayPlacement, Size};
use bmux_tui::geometry::Rect;
use bmux_tui::selection::{SelectionFragment, SelectionScene, SelectionScope};

// Allocations are counted in this test binary: the metrics below report them per frame.
#[global_allocator]
static ALLOCATOR: bmux_bench::allocations::CountingAllocator =
    bmux_bench::allocations::CountingAllocator;

const COLS: u16 = 160;
const ROWS: u16 = 48;
const SIDEBAR_WIDTH: u16 = 32;
const STRIP_HEIGHT: u16 = 1;
/// Cards the sidebar lists; rows past the sidebar's height are not painted.
const CARDS: usize = 40;
/// Rows a card takes: its title, its status, and a gap.
const CARD_ROWS: u16 = 3;
const TABS: usize = 12;
const TAB_WIDTH: u16 = 12;
const TOASTS: usize = 4;
const FRAMES: usize = 300;
/// Frames before a scenario's metrics are taken: buffers grow and caches fill while the
/// scenario warms up, which steady frames do not repeat.
const WARMUP: usize = 30;

const SIDEBAR: &str = "bench.sidebar";
const STRIP: &str = "bench.strip";
const MENU: &str = "bench.menu";
const TOASTS_OWNER: &str = "bench.toasts";

/// What a scenario's producer changes each frame.
#[derive(Clone, Copy)]
enum Change {
    /// Nothing: the pane streams beside the surfaces.
    Idle,
    /// One sidebar card's status text.
    SidebarCard,
    /// The hovered tab, shown by republishing and marking the frame dirty.
    HoverSweep,
    /// The hovered tab, painted by the host from the strip's declared hover
    /// styles: the producer does nothing.
    HostHover,
    /// A menu over the panes, open on even frames and closed on odd ones.
    Menu,
    /// A toast stack, one toast more each frame until full, then empty again.
    Toasts,
}

const SCENARIOS: [(&str, Change); 6] = [
    ("surfaces/idle", Change::Idle),
    ("surfaces/sidebar-card", Change::SidebarCard),
    ("surfaces/hover-sweep", Change::HoverSweep),
    ("surfaces/hover-sweep/host", Change::HostHover),
    ("surfaces/menu", Change::Menu),
    ("surfaces/toasts", Change::Toasts),
];

const STRIP_RETAINED: Uuid = Uuid::from_u128(0x57a1);

const fn sidebar_retained() -> Uuid {
    Uuid::from_u128(0x51de)
}

const fn style(fg: RenderNamedColor, bg: RenderNamedColor) -> RenderStyle {
    RenderStyle::new().named_foreground(fg).named_background(bg)
}

/// Text padded or cut to `width` columns (the bench writes ASCII only).
fn fit(text: &str, width: u16) -> String {
    let width = usize::from(width);
    let mut fitted: String = text.chars().take(width).collect();
    while fitted.len() < width {
        fitted.push(' ');
    }
    fitted
}

/// The sidebar as producers publish it: a painted buffer's text runs (a bar, the text, the
/// padding), a hit region per visible card, and the selection metadata and text that copying
/// from the cards needs.
fn sidebar_surface(revision: u64, statuses: &[u64]) -> PluginSurface {
    let id = PluginSurfaceId::new(SIDEBAR, "side", sidebar_retained());
    let base = style(RenderNamedColor::White, RenderNamedColor::Black);
    let active = style(RenderNamedColor::Black, RenderNamedColor::Cyan);
    let mut ops = vec![RenderOp::text_run(
        0,
        0,
        fit(" TABS", SIDEBAR_WIDTH),
        RenderStyle::new().bold(),
    )];
    let mut selection = SelectionScene::new();
    let mut text = BTreeMap::new();
    let mut regions = Vec::new();
    let visible = usize::from((ROWS - STRIP_HEIGHT - 1) / CARD_ROWS).min(CARDS);
    for (card, status) in statuses.iter().enumerate().take(visible) {
        let y = 1 + u16::try_from(card).expect("cards fit") * CARD_ROWS;
        let card_style = if card == 0 { active } else { base };
        let title = format!("{card:>2} workspace-{card}");
        let detail = format!("status {status} · ~/src/project-{card}");
        ops.push(RenderOp::text_run(0, y, "▍", card_style));
        ops.push(RenderOp::text_run(
            1,
            y,
            fit(&title, SIDEBAR_WIDTH - 1),
            card_style,
        ));
        ops.push(RenderOp::text_run(0, y + 1, " ", base));
        ops.push(RenderOp::text_run(
            1,
            y + 1,
            fit(&detail, SIDEBAR_WIDTH - 1),
            RenderStyle::new().dim(),
        ));
        ops.push(RenderOp::text_run(0, y + 2, fit("", SIDEBAR_WIDTH), base));
        let area = Rect::new(0, y, SIDEBAR_WIDTH, CARD_ROWS - 1);
        let mut scope = SelectionScope::new(format!("card.{card}"), area);
        scope.revision = revision;
        selection.push_scope(scope);
        for (row, (field, value)) in [("title", &title), ("detail", &detail)]
            .into_iter()
            .enumerate()
        {
            let content = format!("card.{card}.{field}");
            let mut fragment = SelectionFragment::new(
                format!("card.{card}"),
                content.as_str(),
                Rect::new(
                    1,
                    y + u16::try_from(row).expect("two rows"),
                    SIDEBAR_WIDTH - 1,
                    1,
                ),
                u64::try_from(card * 2 + row).expect("order fits"),
                0..value.len(),
            );
            fragment.revision = revision;
            selection.push_fragment(fragment);
            text.insert(content.into(), value.clone());
        }
        regions.push(
            PluginSurfaceRegion::new(
                format!("card.{card}"),
                ExtensionRect::new(0, y, SIDEBAR_WIDTH, CARD_ROWS - 1),
            )
            .focusable(PluginSurfaceCursor::Pointer)
            .focus_on_hover(),
        );
    }
    let mut surface =
        PluginSurface::layout(id, revision, PluginLayoutId::new(SIDEBAR, "side"), ops).opaque(true);
    for region in regions {
        surface = surface.interactive_region(region);
    }
    surface.metadata = Some(PluginSurfaceMetadata {
        selection: Some(selection),
        semantics: None,
        text,
    });
    surface
}

const TAB_STYLE: RenderStyle = style(RenderNamedColor::White, RenderNamedColor::Black);
const HOVERED_TAB_STYLE: RenderStyle =
    style(RenderNamedColor::White, RenderNamedColor::Blue).underline();

/// The tab strip: a text run and a hit region per tab, the hovered one restyled.
fn strip_surface(revision: u64, hovered: Option<usize>) -> PluginSurface {
    let id = PluginSurfaceId::new(STRIP, "strip", STRIP_RETAINED);
    let mut surface = PluginSurface::layout(
        id,
        revision,
        PluginLayoutId::new(STRIP, "strip"),
        Vec::new(),
    )
    .opaque(true);
    for tab in 0..TABS {
        let x = u16::try_from(tab).expect("tabs fit") * TAB_WIDTH;
        let tab_style = match (tab, hovered) {
            (0, _) => style(RenderNamedColor::Black, RenderNamedColor::Green),
            (tab, Some(hovered)) if tab == hovered => HOVERED_TAB_STYLE,
            _ => TAB_STYLE,
        };
        surface.ops.push(RenderOp::text_run(
            x,
            0,
            fit(&format!(" {tab} shell"), TAB_WIDTH),
            tab_style,
        ));
        surface = surface.interactive_region(
            PluginSurfaceRegion::new(format!("tab.{tab}"), ExtensionRect::new(x, 0, TAB_WIDTH, 1))
                .focusable(PluginSurfaceCursor::Pointer)
                .states(bmux_plugin::surface::PluginSurfaceRegionStates {
                    hover: vec![bmux_presentation_scene::StateStyle::swap(
                        TAB_STYLE,
                        HOVERED_TAB_STYLE,
                    )],
                    ..bmux_plugin::surface::PluginSurfaceRegionStates::default()
                }),
        );
    }
    surface
}

/// A menu over the panes: a bordered list of items, each a hit region.
fn menu_surface(revision: u64) -> PluginSurface {
    let id = PluginSurfaceId::new(MENU, "menu", Uuid::from_u128(0x3e40));
    let width = 24;
    let items = ["New tab", "Rename", "Split right", "Split down", "Close"];
    let height = u16::try_from(items.len()).expect("items fit") + 2;
    let mut surface = PluginSurface::layout(
        id,
        revision,
        PluginLayoutId::new(MENU, "unused"),
        vec![RenderOp::border(
            ExtensionRect::new(0, 0, width, height),
            bmux_plugin::BorderGlyphs::square(),
            RenderStyle::new().named_foreground(RenderNamedColor::Cyan),
        )],
    )
    .target_overlay(OverlayPlacement::Anchored {
        area: OverlayArea::Viewport,
        anchor: Anchor::Center,
        size: Size::cells(width, height),
        margin: Insets::default(),
    })
    .order(10, 0)
    .opaque(true);
    for (index, item) in items.iter().enumerate() {
        let y = 1 + u16::try_from(index).expect("items fit");
        surface.ops.push(RenderOp::text_run(
            1,
            y,
            fit(item, width - 2),
            RenderStyle::new(),
        ));
        surface = surface.interactive_region(
            PluginSurfaceRegion::new(
                format!("item.{index}"),
                ExtensionRect::new(1, y, width - 2, 1),
            )
            .focusable(PluginSurfaceCursor::Pointer),
        );
    }
    surface
}

/// The toast stack, `count` toasts tall in the bottom right corner.
fn toasts_surface(revision: u64, count: usize) -> Option<PluginSurface> {
    if count == 0 {
        return None;
    }
    let width = 36;
    let height = u16::try_from(count).expect("toasts fit") * 2;
    let id = PluginSurfaceId::new(TOASTS_OWNER, "toasts", Uuid::from_u128(0x7057));
    let mut ops = Vec::new();
    for toast in 0..count {
        let y = u16::try_from(toast).expect("toasts fit") * 2;
        ops.push(RenderOp::text_run(
            0,
            y,
            fit(&format!(" Build {toast} finished"), width),
            style(RenderNamedColor::Black, RenderNamedColor::Yellow),
        ));
        ops.push(RenderOp::text_run(
            0,
            y + 1,
            fit("", width),
            RenderStyle::new(),
        ));
    }
    Some(
        PluginSurface::layout(
            id,
            revision,
            PluginLayoutId::new(TOASTS_OWNER, "unused"),
            ops,
        )
        .target_overlay(OverlayPlacement::Anchored {
            area: OverlayArea::Viewport,
            anchor: Anchor::BottomRight,
            size: Size::cells(width, height),
            margin: Insets::default(),
        })
        .order(20, 0)
        .opaque(true),
    )
}

/// One attach view: a pane beside the sidebar and under the tab strip, and the producers'
/// state.
struct Bench {
    view: AttachViewState,
    layout: AttachLayoutState,
    pane_id: Uuid,
    revisions: BTreeMap<&'static str, u64>,
    statuses: Vec<u64>,
    output: Vec<u8>,
}

impl Bench {
    fn new() -> Self {
        let session_id = Uuid::from_u128(0x5e55);
        let pane_id = Uuid::from_u128(0x9a1e);
        let pane_rect = AttachRect {
            x: SIDEBAR_WIDTH,
            y: STRIP_HEIGHT,
            w: COLS - SIDEBAR_WIDTH,
            h: ROWS - STRIP_HEIGHT,
        };
        let layout = AttachLayoutState {
            context_id: None,
            session_id,
            focused_pane_id: pane_id,
            panes: Vec::new(),
            layout_root: PaneLayoutNode::Leaf { pane_id },
            scene: AttachScene {
                session_id,
                focus: AttachFocusTarget::Pane { pane_id },
                surfaces: vec![AttachSurface {
                    id: Uuid::from_u128(0x5aff),
                    kind: AttachSurfaceKind::Pane,
                    layer: SurfaceLayer::Pane,
                    z: 0,
                    rect: pane_rect,
                    content_rect: pane_rect,
                    interactive_regions: Vec::new(),
                    opaque: true,
                    visible: true,
                    accepts_input: true,
                    cursor_owner: false,
                    pane_id: Some(pane_id),
                }],
            },
            zoomed: false,
        };
        let mut view = AttachViewState::new(AttachOpenInfo {
            context_id: None,
            session_id,
            can_write: true,
        });
        view.presentation_layouts =
            std::sync::Arc::new(bmux_plugin::layout::PluginLayoutRegistry::new(64));
        view.presentation_surfaces =
            std::sync::Arc::new(bmux_plugin::surface::PluginSurfaceRegistry::new(64));
        view.presentation_extensions =
            std::sync::Arc::new(bmux_plugin::RenderExtensionRegistry::new());
        view.pane_buffers.insert(
            pane_id,
            PaneRenderBuffer {
                terminal_grid: bmux_terminal_grid::TerminalGridStream::new(
                    pane_rect.w,
                    pane_rect.h,
                    bmux_terminal_grid::GridLimits::default(),
                )
                .expect("bench grid dimensions are valid"),
                ..PaneRenderBuffer::default()
            },
        );
        for (owner, edge, extent) in [
            (
                SIDEBAR,
                LayoutEdge::Left,
                LayoutExtent::Cells(SIDEBAR_WIDTH),
            ),
            (STRIP, LayoutEdge::Top, LayoutExtent::Cells(STRIP_HEIGHT)),
        ] {
            let local = if owner == SIDEBAR { "side" } else { "strip" };
            view.presentation_layouts
                .publish(
                    owner,
                    PluginLayoutSnapshot {
                        revision: 1,
                        requests: vec![PluginLayoutRequest::split(
                            PluginLayoutId::new(owner, local),
                            0,
                            edge,
                            extent,
                        )],
                    },
                )
                .expect("publish bench layouts");
        }
        let mut bench = Self {
            view,
            layout,
            pane_id,
            revisions: BTreeMap::new(),
            statuses: vec![0; CARDS],
            output: Vec::new(),
        };
        bench.publish_sidebar();
        let revision = bench.next_revision(STRIP);
        bench.publish(STRIP, vec![strip_surface(revision, None)]);
        bench
    }

    fn next_revision(&mut self, owner: &'static str) -> u64 {
        let revision = self.revisions.entry(owner).or_insert(0);
        *revision += 1;
        *revision
    }

    fn publish(&self, owner: &str, surfaces: Vec<PluginSurface>) {
        let revision = surfaces.first().map_or(0, |surface| surface.revision);
        let outcome = self
            .view
            .presentation_surfaces
            .publish(owner, PluginSurfaceSnapshot { revision, surfaces })
            .expect("bench publications are valid");
        assert_eq!(
            outcome,
            bmux_plugin::surface::PluginSurfacePublishOutcome::Applied
        );
    }

    fn publish_sidebar(&mut self) {
        let revision = self.next_revision(SIDEBAR);
        self.publish(SIDEBAR, vec![sidebar_surface(revision, &self.statuses)]);
    }

    /// The producer's change for `frame`, published as an in-process producer does, and marked
    /// as the attach loop marks it.
    fn change(&mut self, change: Change, frame: usize) {
        match change {
            Change::Idle => return,
            Change::SidebarCard => {
                self.statuses[frame % 8] += 1;
                self.publish_sidebar();
            }
            Change::HoverSweep => {
                let revision = self.next_revision(STRIP);
                self.publish(
                    STRIP,
                    vec![strip_surface(revision, Some(1 + frame % (TABS - 1)))],
                );
                // Producers mark a hover change dirty (`AttachInputResult::dirty`), which
                // the host takes as the input path does.
                super::mark_surface_input_dirty(&mut self.view, Some(STRIP_RETAINED));
            }
            Change::HostHover => {
                // What the attach loop does with a pointer move: route it, and
                // re-lower only if a host-painted state changed.
                let tab = 1 + frame % (TABS - 1);
                let strip = self
                    .view
                    .retained_compositor
                    .surfaces()
                    .get(&STRIP_RETAINED)
                    .map_or(DamageRect::new(0, 0, 0, 0), |surface| surface.rect);
                let x = strip.x + u16::try_from(tab).expect("tabs fit") * TAB_WIDTH + 1;
                let before = super::painted_pointer_states(&self.view);
                let _ = self.view.plugin_pointer_router.route_move(
                    &self.view.retained_compositor,
                    x,
                    strip.y,
                );
                if super::painted_pointer_states(&self.view) == before {
                    return;
                }
            }
            Change::Menu => {
                if frame.is_multiple_of(2) {
                    let revision = self.next_revision(MENU);
                    self.publish(MENU, vec![menu_surface(revision)]);
                } else {
                    self.view.presentation_surfaces.remove_owner(MENU);
                }
            }
            Change::Toasts => {
                let count = frame % (TOASTS + 1);
                let revision = self.next_revision(TOASTS_OWNER);
                match toasts_surface(revision, count) {
                    Some(surface) => self.publish(TOASTS_OWNER, vec![surface]),
                    None => {
                        self.view.presentation_surfaces.remove_owner(TOASTS_OWNER);
                    }
                }
            }
        }
        self.view
            .dirty
            .mark_retained_surfaces_dirty(AttachDirtySource::SceneChanged);
    }

    /// The sidebar's publication as an out-of-process producer sends it: JSON to the server,
    /// forwarded to the client, decoded and lowered into the registries.
    fn publish_over_the_wire(
        &mut self,
        registries: &super::super::published_presentations::Registries,
    ) {
        self.statuses[0] += 1;
        let revision = self.next_revision("wire");
        let presentation = PublishedPresentation {
            revision,
            layouts: vec![PluginLayoutRequest::split(
                PluginLayoutId::new("bench.wire", "side"),
                0,
                LayoutEdge::Right,
                LayoutExtent::Cells(SIDEBAR_WIDTH),
            )],
            surfaces: vec![{
                let mut surface = sidebar_surface(revision, &self.statuses);
                surface.id = PluginSurfaceId::new("bench.wire", "side", Uuid::from_u128(0x3173));
                surface.target = bmux_plugin::surface::PluginSurfaceTarget::Layout(
                    PluginLayoutId::new("bench.wire", "side"),
                );
                surface
            }],
            input: None,
        };
        let sent =
            serde_json::to_vec(&serde_json::to_value(&presentation).expect("encode presentation"))
                .expect("encode presentation");
        let received: serde_json::Value = serde_json::from_slice(&sent).expect("decode");
        let presentation: PublishedPresentation =
            serde_json::from_value(received).expect("decode presentation");
        super::super::published_presentations::apply(
            "bench.wire",
            presentation,
            registries,
            &std::sync::Arc::default(),
        )
        .expect("lower published presentation");
    }

    /// The pane's output for `frame`: a line of a streaming log.
    fn stream(&mut self, frame: usize) {
        let buffer = self
            .view
            .pane_buffers
            .get_mut(&self.pane_id)
            .expect("bench pane");
        let line = format!(
            "{frame:>6} compiling crate-{} v0.1.{}\r\n",
            frame % 97,
            frame % 13
        );
        append_pane_output(buffer, line.as_bytes());
        self.view
            .dirty
            .mark_pane_dirty(self.pane_id, AttachDirtySource::PaneOutput);
    }

    fn render(&mut self) -> usize {
        self.output.clear();
        render_attach_frame_to_writer(
            &mut self.output,
            &mut self.view,
            &self.layout,
            &RuntimeAppearance::default(),
            &[],
            &bmux_config::DamageBehaviorConfig::default(),
            u64::MAX,
            &mut DisplayCaptureFanout::default(),
            TerminalGeometry {
                cols: COLS,
                rows: ROWS,
            },
            None,
        )
        .expect("render bench frame");
        self.output.len()
    }
}

struct Run {
    publish: PhaseRecorder,
    wire: PhaseRecorder,
    render: PhaseRecorder,
    bytes_out: usize,
    measured: u64,
    live_growth: i64,
}

fn run_once(change: Change) -> Run {
    let probe = Probe::new();
    let mut bench = Bench::new();
    let wire_registries = super::super::published_presentations::Registries {
        layouts: std::sync::Arc::new(bmux_plugin::layout::PluginLayoutRegistry::new(64)),
        surfaces: std::sync::Arc::new(bmux_plugin::surface::PluginSurfaceRegistry::new(64)),
        input: std::sync::Arc::new(bmux_plugin::AttachPresentationInputRegistry::default()),
        allocations: std::sync::Arc::default(),
        feedback: std::sync::Arc::default(),
    };
    // The first frame paints everything.
    bench.render();
    let (mut publish, mut wire, mut render) = (
        PhaseRecorder::default(),
        PhaseRecorder::default(),
        PhaseRecorder::default(),
    );
    let (mut bytes_out, mut measured) = (0_usize, 0_u64);
    let mut live_after_warmup = 0;
    for frame in 0..FRAMES {
        if frame == WARMUP {
            live_after_warmup = bmux_bench::allocations::live_bytes();
        }
        bench.stream(frame);
        let ((), publish_cost) = probe.measure(|| bench.change(change, frame));
        let wire_cost = matches!(change, Change::SidebarCard).then(|| {
            probe
                .measure(|| bench.publish_over_the_wire(&wire_registries))
                .1
        });
        let (written, render_cost) = probe.measure(|| bench.render());
        if frame < WARMUP {
            continue;
        }
        measured += 1;
        bytes_out += written;
        publish.record(publish_cost);
        if let Some(cost) = wire_cost {
            wire.record(cost);
        }
        render.record(render_cost);
    }
    let live_growth = i64::try_from(bmux_bench::allocations::live_bytes()).unwrap_or(i64::MAX)
        - i64::try_from(live_after_warmup).unwrap_or(i64::MAX);
    Run {
        publish,
        wire,
        render,
        bytes_out,
        measured,
        live_growth,
    }
}

fn measure(name: &str, change: Change) -> Option<Scenario> {
    if !bmux_bench::metrics::selected(name) {
        return None;
    }
    let mut run = run_once(change);
    for _ in 1..bmux_bench::metrics::repeats() {
        let repeat = run_once(change);
        assert_eq!(
            run.bytes_out, repeat.bytes_out,
            "{name}: bytes written differ between repeats"
        );
        for (phase, other, label) in [
            (&mut run.publish, &repeat.publish, "publish"),
            (&mut run.wire, &repeat.wire, "wire"),
            (&mut run.render, &repeat.render, "render"),
        ] {
            phase
                .fold_repeat(other)
                .unwrap_or_else(|error| panic!("{name} {label}: {error}"));
        }
    }
    let mut phases = BTreeMap::from([
        ("publish".to_owned(), run.publish.finish()),
        ("render".to_owned(), run.render.finish()),
    ]);
    if matches!(change, Change::SidebarCard) {
        phases.insert("wire".to_owned(), run.wire.finish());
    }
    Some(Scenario {
        name: name.to_owned(),
        frames: run.measured,
        phases,
        output_bytes_per_frame: u64::try_from(run.bytes_out).unwrap_or(u64::MAX)
            / run.measured.max(1),
        live_growth_bytes: run.live_growth,
    })
}

fn metrics_report() -> Report {
    Report {
        scenarios: SCENARIOS
            .iter()
            .filter_map(|(name, change)| measure(name, *change))
            .collect(),
    }
}

#[test]
#[ignore = "benchmark; run with --ignored --nocapture"]
#[serial_test::serial]
fn surface_metrics() {
    let report = metrics_report();
    for scenario in &report.scenarios {
        let phases = scenario
            .phases
            .iter()
            .map(|(phase, metrics)| {
                format!(
                    "{phase}: {:.1} allocs {} B {} instr",
                    metrics.allocations_per_frame,
                    metrics.allocated_bytes_per_frame,
                    metrics
                        .instructions_per_frame
                        .map_or_else(|| "-".to_owned(), |count| count.to_string()),
                )
            })
            .collect::<Vec<_>>()
            .join(" | ");
        switchy_process::println!(
            "{}: {phases} | {} B out/frame",
            scenario.name,
            scenario.output_bytes_per_frame
        );
    }
    report.write_and_check();
}

/// The bench's publications are what producers publish: valid, and drawn where they belong.
#[test]
#[serial_test::serial]
fn surface_bench_scenarios_render_their_surfaces() {
    for (_, change) in SCENARIOS {
        let mut bench = Bench::new();
        bench.render();
        for frame in 0..4 {
            bench.stream(frame);
            bench.change(change, frame);
            bench.render();
        }
    }
}

/// Hover the host paints costs its producer nothing: no publication, and the
/// hovered tab shows its declared hover style.
#[test]
#[serial_test::serial]
fn host_painted_hover_needs_no_publication() {
    let mut bench = Bench::new();
    bench.render();
    let revision = bench.view.presentation_surfaces.owner_revision(STRIP);
    bench.change(Change::HostHover, 2);
    bench.render();
    assert_eq!(
        bench.view.presentation_surfaces.owner_revision(STRIP),
        revision
    );
    let strip = bench
        .view
        .retained_compositor
        .surfaces()
        .get(&STRIP_RETAINED)
        .expect("strip retained");
    let bmux_attach_pipeline::RetainedSurfacePayload::RenderOps(ops) = &strip.payload else {
        panic!("strip paints ops");
    };
    assert!(ops.iter().any(|op| matches!(
        op,
        RenderOp::TextRun { style, .. } if *style == HOVERED_TAB_STYLE
    )));
}
