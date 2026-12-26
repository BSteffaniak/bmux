//! Which pointer input of a native window still means what the user saw.
//!
//! A window addresses pointer input to the frame it shows. By the time the attach loop takes
//! the event, newer frames may have been prepared (a program printing, a spinner turning), and
//! the reducer resolves the event against the newest one. A press, a wheel step or a hover
//! therefore counts only if the point it names has the same target in both frames: otherwise
//! it would act on something the user never saw there. A drag or release of a button whose
//! press was let through always counts: its target was settled by the press, and whoever took
//! the press must not be left with the button held.
use super::{prompt_ui::PromptPointerScene, runtime::NativeAttachEvent, state::AttachViewState};
use bmux_attach_layout_protocol::{AttachLayer, AttachRect, AttachScene, AttachSurfaceKind};
use bmux_attach_pipeline::{
    DamageRect, RetainedCompositor, RetainedSurface, compositor::RetainedInteractiveRegion,
    compositor::RetainedSurfacePayload,
};
use bmux_client::AttachLayoutState;
use bmux_frontend_runtime::{
    input::{KeyPhase, PointerButton},
    presentation::PresentationIdentity,
};
use bmux_plugin::RenderOp;
use bmux_tui::geometry::Point;
use std::collections::VecDeque;
use switchy_uuid::Uuid;

/// How many scenes that differ are remembered. Frames that change nothing a pointer could hit
/// are not counted, so this covers far more than the few frames a window is behind.
const REMEMBERED_SCENES: usize = 64;

/// What a pointer could hit in the frames from `from` until the next remembered scene.
struct ShownScene {
    from: PresentationIdentity,
    graph: RetainedCompositor,
    layout: Vec<LayoutSurface>,
    prompt: Option<PromptPointerScene>,
}

/// A surface of the attach layout as pointer input sees it (pane focus, borders to drag).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LayoutSurface {
    id: Uuid,
    pane: Option<Uuid>,
    kind: AttachSurfaceKind,
    layer: AttachLayer,
    z: i32,
    rect: AttachRect,
    content: AttachRect,
}

/// A press that was let through.
#[derive(Clone, Copy)]
struct HeldPress {
    button: PointerButton,
    /// The plugin surface and the pane under it.
    under: (Option<Uuid>, Option<Uuid>),
}

/// The frames a window may still address, and the buttons it holds.
#[derive(Default)]
pub struct PointerAdmission {
    scenes: VecDeque<ShownScene>,
    held: Vec<HeldPress>,
}

/// The host's side of admission: its viewport and the last frame it says it showed.
#[derive(Clone, Copy)]
pub(super) struct HostView {
    pub viewport_generation: Option<u64>,
    pub accepted_revision: u64,
    pub columns: u16,
    pub rows: u16,
}

/// How much of the target has to be the same.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Precision {
    /// The control or cell itself.
    Exact,
    /// The surface or pane: a wheel step scrolls it, and the steps after it still mean it
    /// although their own effect already moved its rows.
    Surface,
}

#[derive(PartialEq, Eq)]
enum Target<'a> {
    Prompt(u64, Option<String>),
    Scene {
        blocked: bool,
        surface: Option<Uuid>,
        control: Option<Control<'a>>,
        pane: Option<Uuid>,
        cell: Option<[u64; 2]>,
        layout: Vec<LayoutSurface>,
    },
}

#[derive(PartialEq, Eq)]
struct Control<'a> {
    id: Option<&'a bmux_plugin::surface::PluginSurfaceRegionId>,
    key: Option<bmux_presentation_scene::scene::HitKey>,
    rect: DamageRect,
    endpoint: Option<&'a bmux_plugin::AttachInputEndpoint>,
    label: String,
}

impl PointerAdmission {
    /// Remember what the frame just handed to the presenter lets a pointer hit.
    pub(super) fn record(view: &mut AttachViewState, layout: &AttachLayoutState) {
        let Some(from) = view
            .observer
            .as_ref()
            .and_then(super::observer::AttachObserverPublisher::latest_prepared_identity)
        else {
            return;
        };
        let scenes = &mut view.pointer_admission.scenes;
        if let Some(last) = scenes.back() {
            if !same_presentation(last.from, from) {
                scenes.clear();
            } else if last.from.revision >= from.revision {
                return;
            }
        }
        let layout = layout_surfaces(&layout.scene);
        let prompt = view.prompt.pointer_scene();
        if scenes.back().is_some_and(|last| {
            last.graph == view.retained_compositor && last.layout == layout && last.prompt == prompt
        }) {
            return;
        }
        if scenes.len() == REMEMBERED_SCENES {
            scenes.pop_front();
        }
        scenes.push_back(ShownScene {
            from,
            graph: view.retained_compositor.clone(),
            layout,
            prompt,
        });
    }

    fn shown(&self, identity: PresentationIdentity) -> Option<&ShownScene> {
        self.scenes.iter().rev().find(|scene| {
            same_presentation(scene.from, identity) && scene.from.revision <= identity.revision
        })
    }

    /// `button` was released where no event of it was let through.
    pub(super) fn released(&mut self, button: bmux_terminal::event::MouseButton) {
        self.held
            .retain(|held| super::runtime::native_mouse_button(held.button) != Some(button));
    }

    /// Whether `event` drags or releases a button whose press was let through.
    pub(super) fn holds(&self, event: &NativeAttachEvent) -> bool {
        use super::runtime::NativePanePointer;
        let button = match event {
            NativeAttachEvent::Mouse { button, phase, .. }
            | NativeAttachEvent::PointerAt {
                event: NativePanePointer::Mouse { button, phase, .. },
                ..
            } if *phase != KeyPhase::Press => Some(*button),
            NativeAttachEvent::Motion { drag, .. }
            | NativeAttachEvent::PointerAt {
                event: NativePanePointer::Motion { drag, .. },
                ..
            } => *drag,
            _ => None,
        };
        button.is_some_and(|button| self.held.iter().any(|held| held.button == button))
    }
}

fn same_presentation(a: PresentationIdentity, b: PresentationIdentity) -> bool {
    a.epoch == b.epoch
        && a.attached_id == b.attached_id
        && a.viewport_generation == b.viewport_generation
}

fn layout_surfaces(scene: &AttachScene) -> Vec<LayoutSurface> {
    scene
        .surfaces
        .iter()
        .filter(|surface| surface.visible && surface.accepts_input)
        .map(|surface| LayoutSurface {
            id: surface.id,
            pane: surface.pane_id,
            kind: surface.kind,
            layer: surface.layer,
            z: surface.z,
            rect: surface.rect,
            content: surface.content_rect,
        })
        .collect()
}

/// The event to handle, or `None` if it no longer means what the user saw. Events that are not
/// pointer input pass. The cell of a drag or release is brought inside the present grid.
pub(super) fn admit(
    event: NativeAttachEvent,
    view: &mut AttachViewState,
    host: HostView,
) -> Option<NativeAttachEvent> {
    match event {
        NativeAttachEvent::Mouse {
            identity,
            column,
            row,
            button,
            phase: KeyPhase::Press,
            modifiers,
        } => unchanged(view, host, identity, column, row, Precision::Exact).then(|| {
            pressed(view, button, column, row);
            NativeAttachEvent::Mouse {
                identity,
                column,
                row,
                button,
                phase: KeyPhase::Press,
                modifiers,
            }
        }),
        NativeAttachEvent::Mouse {
            identity,
            column,
            row,
            button,
            phase,
            modifiers,
        } => {
            let index = view
                .pointer_admission
                .held
                .iter()
                .position(|held| held.button == button)?;
            let press = view.pointer_admission.held[index];
            if phase == KeyPhase::Release {
                view.pointer_admission.held.remove(index);
            }
            let (column, row) = inside(view, host, column, row);
            continues(view, press, column, row).then_some(NativeAttachEvent::Mouse {
                identity,
                column,
                row,
                button,
                phase,
                modifiers,
            })
        }
        NativeAttachEvent::Motion {
            identity,
            column,
            row,
            drag,
            modifiers,
        } => {
            let (column, row) = if let Some(button) = drag {
                let press = *view
                    .pointer_admission
                    .held
                    .iter()
                    .find(|held| held.button == button)?;
                let (column, row) = inside(view, host, column, row);
                if !continues(view, press, column, row) {
                    return None;
                }
                (column, row)
            } else if unchanged(view, host, identity, column, row, Precision::Exact) {
                (column, row)
            } else {
                return None;
            };
            Some(NativeAttachEvent::Motion {
                identity,
                column,
                row,
                drag,
                modifiers,
            })
        }
        NativeAttachEvent::Scroll {
            identity,
            column,
            row,
            ..
        } => unchanged(view, host, identity, column, row, Precision::Surface).then_some(event),
        event => Some(event),
    }
}

/// Note that a press of `button` was let through: its drags and release will be too.
pub(super) fn pressed(view: &mut AttachViewState, button: PointerButton, column: u16, row: u16) {
    let under = under(view, column, row);
    let held = &mut view.pointer_admission.held;
    held.retain(|held| held.button != button);
    held.push(HeldPress { button, under });
}

fn under(view: &AttachViewState, column: u16, row: u16) -> (Option<Uuid>, Option<Uuid>) {
    (
        view.retained_compositor
            .hit_test(column, row)
            .map(|hit| hit.surface_id),
        super::runtime::attach_scene_pane_at(view, column, row),
    )
}

/// Whether a drag or release at a cell still belongs to `press`. With no gesture left (what was
/// pressed closed at once, say), it must not reach something else: a program there would hear
/// of a button it was never told is down.
fn continues(view: &AttachViewState, press: HeldPress, column: u16, row: u16) -> bool {
    owned(view, press.button) || under(view, column, row) == press.under
}

/// Whether a drag, a capture or a pane still owns the gesture of `button`.
fn owned(view: &AttachViewState, button: PointerButton) -> bool {
    view.mouse.pointer_owner().is_some()
        || view.plugin_pointer_router.captured().is_some()
        || super::runtime::native_mouse_button(button)
            .is_some_and(|button| view.mouse.pane_press_of(button).is_some())
}

/// The nearest cell of the present grid: the window may have shrunk since the press.
fn inside(view: &mut AttachViewState, host: HostView, column: u16, row: u16) -> (u16, u16) {
    let cell = (
        column.min(host.columns.saturating_sub(1)),
        row.min(host.rows.saturating_sub(1)),
    );
    if cell != (column, row) && view.pane_zoom.shared_pointer_root.is_some() {
        view.pane_zoom.shared_pointer_root = Some([f64::from(cell.0), f64::from(cell.1)]);
    }
    cell
}

/// Whether the frame `identity` names was shown, and what it had at the point is still there.
fn unchanged(
    view: &AttachViewState,
    host: HostView,
    identity: PresentationIdentity,
    column: u16,
    row: u16,
    precision: Precision,
) -> bool {
    if identity.revision == 0
        || identity.revision > host.accepted_revision
        || identity.attached_id != view.attached_id
        || host.viewport_generation != Some(identity.viewport_generation)
        || view
            .observer
            .as_ref()
            .and_then(super::observer::AttachObserverPublisher::latest_prepared_identity)
            .is_none_or(|latest| !same_presentation(latest, identity))
    {
        return false;
    }
    let Some(shown) = view.pointer_admission.shown(identity) else {
        return false;
    };
    let Some(layout) = &view.cached_layout_state else {
        return false;
    };
    let point = super::pane_zoom_native::root_point(view, column, row);
    let now = view.prompt.pointer_scene();
    target(
        &shown.graph,
        &shown.layout,
        shown.prompt.as_ref(),
        (column, row),
        point,
        precision,
    ) == target(
        &view.retained_compositor,
        &layout_surfaces(&layout.scene),
        now.as_ref(),
        (column, row),
        point,
        precision,
    )
}

fn target<'a>(
    graph: &'a RetainedCompositor,
    layout: &[LayoutSurface],
    prompt: Option<&PromptPointerScene>,
    (column, row): (u16, u16),
    point: [f64; 2],
    precision: Precision,
) -> Target<'a> {
    let exact = precision == Precision::Exact;
    if let Some(prompt) = prompt {
        let hit = prompt.hit(Point::new(column, row)).filter(|_| exact);
        return Target::Prompt(prompt.serial, hit);
    }
    let hit = graph.hit_test(column, row);
    let content = graph.content_cell_at(point);
    let surface = hit.as_ref().map(|hit| hit.surface_id);
    Target::Scene {
        blocked: graph.blocks_background_input(column, row),
        surface,
        control: hit.filter(|_| exact).and_then(|hit| {
            let surface = graph.surfaces().get(&hit.surface_id)?;
            let region = surface.interactive_regions.get(hit.region_index)?;
            Some(control(surface, region))
        }),
        pane: content.map(|(pane, _)| pane),
        cell: content
            .filter(|_| exact)
            .map(|(_, cell)| cell.map(f64::to_bits)),
        layout: layout
            .iter()
            .filter(|surface| exact && near(surface.rect, column, row))
            .copied()
            .collect(),
    }
}

/// Within the rect or a cell from it: a border is dragged from either side.
const fn near(rect: AttachRect, column: u16, row: u16) -> bool {
    column.saturating_add(1) >= rect.x
        && row.saturating_add(1) >= rect.y
        && column <= rect.x.saturating_add(rect.w)
        && row <= rect.y.saturating_add(rect.h)
}

fn control<'a>(surface: &RetainedSurface, region: &'a RetainedInteractiveRegion) -> Control<'a> {
    Control {
        id: region.id.as_ref(),
        key: region.key,
        rect: region.rect,
        endpoint: region.endpoint.as_ref(),
        label: label(surface, region.rect),
    }
}

/// The letters and digits `surface` paints in `area`. A producer may name its regions by
/// position ("row 3"), so the name alone does not say the row is still the one the user saw;
/// a spinner or a color that changed in it does not make it another one.
fn label(surface: &RetainedSurface, area: DamageRect) -> String {
    let mut cells = std::collections::BTreeMap::<(u16, u16), String>::new();
    let RetainedSurfacePayload::RenderOps(ops) = &surface.payload else {
        return String::new();
    };
    let mut paint = |x: u16, y: u16, symbol: &str| {
        if x >= area.x && y >= area.y && x - area.x < area.w && y - area.y < area.h {
            cells.insert((y, x), symbol.to_owned());
        }
    };
    let overlap = |rect: bmux_plugin::ExtensionRect| {
        let area = AttachRect {
            x: rect.x.max(area.x),
            y: rect.y.max(area.y),
            w: rect
                .x
                .saturating_add(rect.w)
                .min(area.x.saturating_add(area.w)),
            h: rect
                .y
                .saturating_add(rect.h)
                .min(area.y.saturating_add(area.h)),
        };
        (area.y..area.h).flat_map(move |y| (area.x..area.w).map(move |x| (x, y)))
    };
    for op in ops {
        match op {
            RenderOp::TextRun { x, y, text, .. } => {
                paint_text(&mut paint, *x, *y, text);
            }
            RenderOp::StyledText { x, y, spans } => {
                let mut column = *x;
                for span in spans {
                    column = paint_text(&mut paint, column, *y, &span.text);
                }
            }
            RenderOp::ClearRect { rect, .. } => {
                for (x, y) in overlap(*rect) {
                    paint(x, y, " ");
                }
            }
            RenderOp::EraseRowSegment { x, y, width, .. } => {
                for (x, y) in overlap(bmux_plugin::ExtensionRect::new(*x, *y, *width, 1)) {
                    paint(x, y, " ");
                }
            }
            RenderOp::FillRect { rect, ch, .. } => {
                let mut buffer = [0; 4];
                let symbol = ch.encode_utf8(&mut buffer);
                for (x, y) in overlap(*rect) {
                    paint(x, y, symbol);
                }
            }
            // A border paints no letters.
            RenderOp::Border { .. } => {}
            RenderOp::CellGrid { x, y, rows } => {
                for (row, cells) in (*y..).zip(rows) {
                    for (column, cell) in (*x..).zip(cells) {
                        if let Some(ch) = cell.ch {
                            paint(column, row, ch.encode_utf8(&mut [0; 4]));
                        }
                    }
                }
            }
            RenderOp::Cells(block) => {
                for (x, y) in overlap(bmux_plugin::ExtensionRect::new(
                    block.x,
                    block.y,
                    block.width,
                    block.height,
                )) {
                    if let Some(symbol) = block
                        .get(x - block.x, y - block.y)
                        .and_then(|cell| cell.symbol.as_ref())
                    {
                        paint(x, y, symbol.as_str(&mut [0; 4]));
                    }
                }
            }
        }
    }
    cells
        .values()
        .flat_map(|symbol| symbol.chars())
        .filter(|ch| ch.is_alphanumeric())
        .collect()
}

/// Paint `text` from column `x`; returns the column after it.
fn paint_text(paint: &mut impl FnMut(u16, u16, &str), x: u16, y: u16, text: &str) -> u16 {
    let mut column = x;
    for grapheme in bmux_unicode_segmentation::graphemes(text) {
        paint(column, y, grapheme);
        column = column.saturating_add(bmux_plugin::render_text_width_u16(grapheme));
    }
    column
}
