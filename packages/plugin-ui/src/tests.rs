use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use bmux_plugin::surface::{PluginSurfaceChange, PluginSurfaceRegistry, PluginSurfaceTarget};
use bmux_plugin::{AttachInputEvent, AttachInputTarget, ExtensionRect, RenderOp, RenderStyle};
use bmux_presentation_scene::{RenderColor, StateStyle, ThemeToken};

use crate::{Effects, Element, Length, LiveHandle, Mount, PluginUi, UiRuntime, ViewCx};

const OWNER: &str = "test.ui";

/// A list with a selected row, a counter and a lazily built footer.
struct Tabs {
    names: Vec<String>,
    selected: usize,
    footer_builds: Arc<AtomicUsize>,
    live: LiveHandle,
}

#[derive(Clone, Debug)]
enum Msg {
    Select(usize),
    Close(usize),
    Scroll(i16),
}

impl PluginUi for Tabs {
    type Msg = Msg;

    fn view(&self, cx: &ViewCx) -> Element<Msg> {
        let rows = self
            .names
            .iter()
            .enumerate()
            .map(|(index, name)| {
                let style = if index == self.selected {
                    RenderStyle::new().foreground(RenderColor::Token(ThemeToken::Accent))
                } else {
                    RenderStyle::new()
                };
                Element::text(format!(" {name}"), style)
                    .key(name.clone())
                    .width(Length::Fill)
                    .on_click(Msg::Select(index))
                    .on_double_click(Msg::Close(index))
                    .hover(StateStyle::all(bmux_presentation_scene::RenderStylePatch {
                        underline: Some(true),
                        ..bmux_presentation_scene::RenderStylePatch::default()
                    }))
                    .tooltip(format!("open {name}"))
            })
            .collect::<Vec<_>>();
        let builds = self.footer_builds.clone();
        let count = self.names.len();
        Element::column(vec![
            Element::column(rows).on_scroll(Msg::Scroll),
            Element::lazy("footer", &count, move || {
                builds.fetch_add(1, Ordering::Relaxed);
                Element::text(format!("{count} tabs"), RenderStyle::new().dim())
            }),
            Element::live(&self.live).height(Length::Cells(1)),
        ])
        .width(Length::Cells(cx.width))
    }

    fn update(&mut self, msg: Msg, fx: &mut Effects) {
        match msg {
            Msg::Select(index) => self.selected = index,
            Msg::Close(index) => {
                self.names.remove(index);
                fx.status("closed");
            }
            // Scrolling the list changes nothing this view shows.
            Msg::Scroll(delta) => {
                if delta != 0 {
                    fx.unchanged();
                }
            }
        }
    }
}

fn runtime() -> (UiRuntime<Tabs>, Arc<AtomicUsize>, LiveHandle) {
    let builds = Arc::new(AtomicUsize::new(0));
    let live = LiveHandle::new("clock");
    let app = Tabs {
        names: vec!["main".to_owned(), "logs".to_owned(), "build".to_owned()],
        selected: 0,
        footer_builds: builds.clone(),
        live: live.clone(),
    };
    let mount = Mount::new(
        OWNER,
        "tabs",
        PluginSurfaceTarget::Explicit(ExtensionRect::new(0, 0, 20, 6)),
    );
    (UiRuntime::new(app, mount), builds, live)
}

fn click(region: &str, clicks: u8) -> AttachInputEvent {
    AttachInputEvent {
        event_kind: "pointer".to_owned(),
        phase: "down".to_owned(),
        button: Some("left".to_owned()),
        click_count: clicks,
        target: Some(AttachInputTarget {
            surface: "tabs".to_owned(),
            region: region.to_owned(),
            revision: 1,
            key: None,
        }),
        ..AttachInputEvent::default()
    }
}

fn items(registry: &PluginSurfaceRegistry) -> Vec<(String, RenderOp)> {
    registry.surface_arcs()[0]
        .items
        .iter()
        .map(|item| {
            let bmux_plugin::RenderLayerItem::Op(op) = &item.item else {
                panic!("ops only");
            };
            (item.key.0.clone(), op.clone())
        })
        .collect()
}

#[test]
fn a_view_publishes_once_then_only_what_changed() {
    let (mut ui, _, _) = runtime();
    let registry = PluginSurfaceRegistry::new(4);
    let first = ui.resize(20, 6);
    assert!(matches!(
        first.changes[..],
        [PluginSurfaceChange::Upsert(_)]
    ));
    registry
        .apply(OWNER, first)
        .expect("first publication is valid");
    // Rendering again with nothing changed publishes nothing.
    assert!(ui.render().is_empty());
    // Selecting a row changes the two rows' styles and nothing else.
    let (result, publication) = ui.input(&click("/0/logs", 1));
    assert!(result.consumed);
    let [PluginSurfaceChange::Patch(patch)] = &publication.changes[..] else {
        panic!("a patch: {publication:?}");
    };
    assert_eq!(patch.items.len(), 2, "{patch:?}");
    assert!(patch.interactive_regions.is_none());
    registry.apply(OWNER, publication).expect("patch is valid");
    let published = items(&registry);
    let logs = published
        .iter()
        .find(|(key, _)| key.ends_with("/0/logs#0"))
        .expect("logs row");
    assert!(matches!(
        &logs.1,
        RenderOp::TextRun { text, style, y: 1, .. }
            if text == " logs" && style.fg == Some(RenderColor::Token(ThemeToken::Accent))
    ));
}

#[test]
fn input_reaches_the_element_it_lands_on() {
    let (mut ui, _, _) = runtime();
    let _ = ui.resize(20, 6);
    // A double click closes the row; the status reaches the host.
    let (result, _) = ui.input(&click("/0/main", 2));
    assert_eq!(result.status_message.as_deref(), Some("closed"));
    assert_eq!(ui.app().names, ["logs", "build"]);
    // A message whose update changes nothing publishes nothing.
    let wheel = AttachInputEvent {
        event_kind: "pointer".to_owned(),
        phase: "wheel".to_owned(),
        wheel_delta: 1,
        target: click("/0", 0).target,
        ..AttachInputEvent::default()
    };
    let (result, publication) = ui.input(&wheel);
    assert!(result.consumed && publication.is_empty());
    // Hover belongs to the host: it is no message.
    let hover = AttachInputEvent {
        phase: "move".to_owned(),
        ..click("/0/logs", 0)
    };
    assert!(!ui.input(&hover).0.consumed);
}

#[test]
fn regions_carry_host_painted_states_and_text_is_copyable() {
    let (mut ui, _, _) = runtime();
    let registry = PluginSurfaceRegistry::new(4);
    registry.apply(OWNER, ui.resize(20, 6)).unwrap();
    let surface = registry.surface_arcs()[0].clone();
    let row = surface
        .interactive_regions
        .iter()
        .find(|region| region.local_id == "/0/build")
        .expect("build row region");
    assert_eq!(row.rect, ExtensionRect::new(0, 2, 20, 1));
    assert!(row.states.paints() && !row.states.delivers_hover());
    assert_eq!(row.states.tooltip.as_deref(), Some("open build"));
    let metadata = surface.metadata.as_ref().expect("selection metadata");
    assert_eq!(
        metadata.text.get(&"/0/build".into()).map(String::as_str),
        Some(" build")
    );
}

#[test]
fn lazy_subtrees_build_only_when_their_inputs_change() {
    let (mut ui, builds, _) = runtime();
    let _ = ui.resize(20, 6);
    let after_first = builds.load(Ordering::Relaxed);
    let _ = ui.input(&click("/0/build", 1));
    assert_eq!(
        builds.load(Ordering::Relaxed),
        after_first,
        "same tab count"
    );
    let _ = ui.input(&click("/0/build", 2));
    assert_eq!(builds.load(Ordering::Relaxed), after_first + 1);
}

#[test]
fn live_handles_publish_without_the_view() {
    let (mut ui, builds, live) = runtime();
    let registry = PluginSurfaceRegistry::new(4);
    registry.apply(OWNER, ui.resize(20, 6)).unwrap();
    let before = builds.load(Ordering::Relaxed);
    live.set(vec![RenderOp::text_run(0, 0, "12:00", RenderStyle::new())]);
    let publication = ui.flush_live();
    let [PluginSurfaceChange::Patch(patch)] = &publication.changes[..] else {
        panic!("a patch");
    };
    assert_eq!(patch.items.len(), 1);
    registry.apply(OWNER, publication).unwrap();
    assert!(items(&registry).iter().any(|(key, op)| {
        key == "live:clock#0"
            && matches!(op, RenderOp::TextRun { text, y: 4, .. } if text == "12:00")
    }));
    assert_eq!(builds.load(Ordering::Relaxed), before);
    assert!(ui.flush_live().is_empty());
}

#[test]
fn rows_and_columns_share_what_is_left_among_fills() {
    struct Split;
    impl PluginUi for Split {
        type Msg = ();
        fn view(&self, _cx: &ViewCx) -> Element<()> {
            Element::row(vec![
                Element::text("ab", RenderStyle::new()),
                Element::canvas(vec![RenderOp::FillRect {
                    rect: ExtensionRect::new(0, 0, 9, 1),
                    ch: 'x',
                    style: RenderStyle::new(),
                }])
                .width(Length::Fill),
                Element::text("cd", RenderStyle::new()).width(Length::Cells(3)),
            ])
        }
        fn update(&mut self, (): (), _fx: &mut Effects) {}
    }
    let mut ui = UiRuntime::new(
        Split,
        Mount::new(
            OWNER,
            "split",
            PluginSurfaceTarget::Explicit(ExtensionRect::new(0, 0, 10, 1)),
        ),
    );
    let publication = ui.resize(10, 1);
    let registry = PluginSurfaceRegistry::new(4);
    registry.apply(OWNER, publication).unwrap();
    let published = items(&registry);
    // The fill gets the 5 cells between "ab" and the 3-cell "cd", clipped there.
    assert!(published.iter().any(|(_, op)| matches!(
        op,
        RenderOp::FillRect { rect, .. } if *rect == ExtensionRect::new(2, 0, 5, 1)
    )));
    assert!(published.iter().any(|(_, op)| matches!(
        op,
        RenderOp::TextRun { x: 7, text, .. } if text == "cd"
    )));
}

#[test]
fn an_unchanged_allocation_reaches_only_a_ui_awaiting_one() {
    /// Counts the allocations it is told of, and awaits one while `waiting`.
    struct Sized {
        resized: usize,
        waiting: bool,
    }
    impl PluginUi for Sized {
        type Msg = ();
        fn view(&self, _cx: &ViewCx) -> Element<()> {
            Element::text(format!("{}", self.resized), RenderStyle::new())
        }
        fn update(&mut self, (): (), _fx: &mut Effects) {}
        fn resized(&mut self, _cx: ViewCx) {
            self.resized += 1;
            self.waiting = false;
        }
        fn awaits_allocation(&self) -> bool {
            self.waiting
        }
    }
    let mut ui = UiRuntime::new(
        Sized {
            resized: 0,
            waiting: false,
        },
        Mount::new(
            OWNER,
            "sized",
            PluginSurfaceTarget::Explicit(ExtensionRect::new(0, 0, 4, 1)),
        ),
    );
    let rect = ExtensionRect::new(0, 0, 4, 1);
    assert!(!ui.allocate(rect).is_empty());
    assert!(
        ui.allocate(rect).is_empty(),
        "an unchanged allocation is skipped"
    );
    assert_eq!(ui.app().resized, 1);
    // The UI asked for space and waits for the host's answer: the same
    // allocation reaches it, once.
    ui.with_app(|app| app.waiting = true);
    assert!(!ui.allocate(rect).is_empty());
    assert_eq!(ui.app().resized, 2);
    assert!(ui.allocate(rect).is_empty());
    assert_eq!(ui.app().resized, 2);
}

/// The value of a future answered without waiting (an in-process handler's).
fn ready<T>(future: impl std::future::Future<Output = T>) -> T {
    let context = &mut std::task::Context::from_waker(std::task::Waker::noop());
    match std::pin::pin!(future).poll(context) {
        std::task::Poll::Ready(value) => value,
        std::task::Poll::Pending => panic!("an in-process handler answers at once"),
    }
}

#[test]
fn a_mounted_ui_follows_its_allocation_and_takes_its_input() {
    use bmux_plugin::layout::{LayoutEdge, LayoutExtent, PluginLayoutId, PluginLayoutRequest};
    let resources = bmux_plugin::AttachPresentationResources::isolated(8);
    let layout = PluginLayoutId::new(OWNER, "side");
    let (ui, _, _) = runtime();
    let app = UiRuntime::into_app(ui);
    let mount = Mount::new(OWNER, "tabs", PluginSurfaceTarget::Layout(layout.clone()));
    let endpoint = mount.endpoint();
    let mounted = crate::MountedUi::mount(
        &resources.scope(),
        app,
        mount,
        Some(PluginLayoutRequest::split(
            layout.clone(),
            0,
            LayoutEdge::Left,
            LayoutExtent::Cells(20),
        )),
    );
    assert_eq!(resources.layouts.requests().len(), 1);
    // The host resolves the layout and tells the UI its size: it draws at it.
    resources
        .allocations
        .notify(&layout, ExtensionRect::new(0, 0, 20, 6));
    let surface = resources.surfaces.surface_arcs()[0].clone();
    assert!(
        surface
            .interactive_regions
            .iter()
            .any(|region| region.local_id == "/0/logs" && region.rect.w == 20)
    );
    // A click arrives through the presentation's input registry.
    let dispatched = ready(resources.input.dispatch(&endpoint, &click("/0/logs", 1)));
    assert!(matches!(
        dispatched,
        bmux_plugin::AttachPresentationInputDispatch::Handled(result) if result.consumed
    ));
    assert_eq!(mounted.read(|app| app.selected), Some(1));
    // External changes publish too.
    mounted.update(|app| app.names.push("new".to_owned()));
    assert!(
        resources.surfaces.surface_arcs()[0]
            .interactive_regions
            .iter()
            .any(|region| region.local_id == "/0/new")
    );
    drop(mounted);
    assert_eq!(resources.surfaces.surface_arcs().len(), 0);
    assert_eq!(resources.layouts.requests().len(), 0);
}

/// A strip of rows, a menu attached to the row it was opened on, an editor
/// with a caret, and a long virtual list.
#[derive(Default)]
struct Editor {
    menu: Option<usize>,
    text: String,
    dragged_to: Option<(i32, i32)>,
    scrolled: usize,
    blurred: bool,
}

#[derive(Clone, Debug)]
enum EditMsg {
    OpenMenu(usize),
    CloseMenu,
    Typed(String),
    Pasted(String),
    Drag(i32, i32),
    Blur,
}

impl PluginUi for Editor {
    type Msg = EditMsg;

    fn view(&self, _cx: &ViewCx) -> Element<EditMsg> {
        use bmux_presentation_scene::scene::Side;
        let menu = self.menu.map(|row| {
            Element::layer(
                crate::Layer::attached("menu", format!("row{row}"), Side::Below),
                Element::column(vec![
                    Element::text("Rename", RenderStyle::new()),
                    Element::text("Close", RenderStyle::new()).on_click(EditMsg::CloseMenu),
                ])
                .id("menu"),
            )
        });
        let rows = (0..2).map(|row| {
            Element::text(format!("row {row}"), RenderStyle::new())
                .id(format!("row{row}"))
                .on_right_click(EditMsg::OpenMenu(row))
                .on_pointer(|pointer| {
                    (pointer.phase == bmux_plugin::AttachPointerPhase::Drag)
                        .then_some(EditMsg::Drag(pointer.x, pointer.y))
                })
        });
        let width = u16::try_from(self.text.len()).unwrap_or(0);
        let editor = Element::text(self.text.clone(), RenderStyle::new())
            .id("editor")
            .width(Length::Cells(10))
            .on_key(|key| Some(EditMsg::Typed(key.to_owned())))
            .on_paste(|text| EditMsg::Pasted(text.to_owned()))
            .on_focus_lost(EditMsg::Blur)
            .caret(width, 0);
        let list = Element::virtual_list(10_000, 1, self.scrolled, |index| {
            Element::text(format!("item {index}"), RenderStyle::new())
        })
        .height(Length::Fill);
        Element::column(rows.chain([editor, list]).chain(menu).collect())
    }

    fn update(&mut self, msg: EditMsg, _fx: &mut Effects) {
        match msg {
            EditMsg::OpenMenu(row) => self.menu = Some(row),
            EditMsg::CloseMenu => self.menu = None,
            EditMsg::Typed(key) => self.text.push_str(&key),
            EditMsg::Pasted(text) => self.text.push_str(&text),
            EditMsg::Drag(x, y) => self.dragged_to = Some((x, y)),
            EditMsg::Blur => self.blurred = true,
        }
    }
}

fn pointer(phase: &str, button: &str, region: &str, col: u16, row: u16) -> AttachInputEvent {
    AttachInputEvent {
        event_kind: "pointer".to_owned(),
        phase: phase.to_owned(),
        button: Some(button.to_owned()),
        col: Some(col),
        row: Some(row),
        click_count: u8::from(phase == "down"),
        target: Some(AttachInputTarget {
            surface: "editor".to_owned(),
            region: region.to_owned(),
            revision: 1,
            key: None,
        }),
        ..AttachInputEvent::default()
    }
}

fn editor() -> (UiRuntime<Editor>, PluginSurfaceRegistry) {
    let mut ui = UiRuntime::new(
        Editor::default(),
        Mount::new(
            OWNER,
            "editor",
            PluginSurfaceTarget::Explicit(ExtensionRect::new(0, 0, 20, 8)),
        ),
    );
    let registry = PluginSurfaceRegistry::new(8);
    registry.apply(OWNER, ui.resize(20, 8)).unwrap();
    (ui, registry)
}

#[test]
fn layers_are_surfaces_of_their_own_attached_where_the_view_says() {
    let (mut ui, registry) = editor();
    assert_eq!(registry.surface_arcs().len(), 1);
    // A left click opens nothing; a right click opens the menu on that row.
    assert!(!ui.input(&pointer("down", "left", "row1", 0, 1)).0.consumed);
    let (result, publication) = ui.input(&pointer("down", "right", "row1", 0, 1));
    assert!(result.consumed);
    registry
        .apply(OWNER, publication)
        .expect("the menu attaches");
    let surfaces = registry.surface_arcs();
    let menu = surfaces
        .iter()
        .find(|surface| surface.id.local_id == "menu")
        .expect("the menu is its own surface");
    let PluginSurfaceTarget::Overlay(bmux_presentation_scene::scene::OverlayPlacement::Attached {
        surface,
        region,
        size,
        ..
    }) = &menu.target
    else {
        panic!("attached: {:?}", menu.target);
    };
    assert_eq!((surface.as_str(), region.as_str()), ("editor", "row1"));
    assert_eq!(*size, bmux_presentation_scene::scene::Size::cells(6, 2));
    // Its own items start at its own origin, and its input reaches the app.
    assert!(
        menu.interactive_regions.iter().any(
            |region| region.local_id == "/4/1" && region.rect == ExtensionRect::new(0, 1, 6, 1)
        )
    );
    let (_, publication) = ui.input(&click("/4/1", 1));
    assert!(matches!(
        &publication.changes[..],
        [PluginSurfaceChange::Remove { local_id }] if local_id == "menu"
    ));
    registry.apply(OWNER, publication).unwrap();
    assert_eq!(registry.surface_arcs().len(), 1);
}

#[test]
fn a_press_captures_its_drags_in_element_cells() {
    let (mut ui, _) = editor();
    let _ = ui.input(&pointer("down", "left", "row1", 3, 1));
    // The drag leaves the row (the host still names whatever is under it):
    // it reaches the row it began on, in that row's cells.
    let _ = ui.input(&pointer("drag", "left", "editor", 7, 4));
    assert_eq!(ui.app().dragged_to, Some((7, 3)));
}

#[test]
fn an_editor_takes_keys_and_pastes_and_shows_a_real_cursor() {
    let (mut ui, registry) = editor();
    assert_eq!(
        registry.surface_arcs()[0].text_cursor,
        Some(bmux_plugin::surface::PluginSurfaceTextCursor { x: 0, y: 2 })
    );
    let _ = ui.input(&pointer("down", "left", "editor", 0, 2));
    let key = AttachInputEvent {
        event_kind: "key".to_owned(),
        phase: "press".to_owned(),
        key: Some("a".to_owned()),
        ..AttachInputEvent::default()
    };
    registry.apply(OWNER, ui.input(&key).1).unwrap();
    let (result, publication) = ui.paste("bc");
    assert!(result.consumed);
    let [PluginSurfaceChange::Patch(patch)] = &publication.changes[..] else {
        panic!("a patch");
    };
    assert_eq!(
        patch.text_cursor,
        Some(Some(bmux_plugin::surface::PluginSurfaceTextCursor {
            x: 3,
            y: 2
        }))
    );
    registry.apply(OWNER, publication).unwrap();
    assert_eq!(ui.app().text, "abc");
    let _ = ui.focus_lost();
    assert!(ui.app().blurred);
}

#[test]
fn a_virtual_list_builds_only_the_rows_in_view() {
    let (ui, registry) = editor();
    drop(ui);
    let surface = registry.surface_arcs()[0].clone();
    // Rows 3 to 7 of the 8-row surface show the list: five of ten thousand.
    let shown = surface
        .items
        .iter()
        .filter(|item| item.key.0.contains("/3/"))
        .count();
    assert_eq!(shown, 5);
}

/// The host paints a surface's items in key order: what a view paints later
/// (a row's text over its background, a placed child over the ones before
/// it) must still show on top, whatever the elements' keys are.
#[test]
fn items_are_keyed_in_paint_order() {
    struct Layered;
    impl PluginUi for Layered {
        type Msg = ();
        fn view(&self, _cx: &ViewCx) -> Element<()> {
            let fill = RenderStyle::new().reverse();
            Element::place(vec![
                (
                    ExtensionRect::new(0, 0, 6, 1),
                    Element::text("under", RenderStyle::new())
                        .background(fill)
                        .key("z"),
                ),
                (
                    ExtensionRect::new(0, 0, 6, 1),
                    Element::text("over", RenderStyle::new()).key("a"),
                ),
            ])
        }
        fn update(&mut self, (): (), _fx: &mut Effects) {}
    }
    let mut ui = UiRuntime::new(
        Layered,
        Mount::new(
            OWNER,
            "layered",
            PluginSurfaceTarget::Explicit(ExtensionRect::new(0, 0, 6, 1)),
        ),
    );
    let registry = PluginSurfaceRegistry::new(4);
    registry.apply(OWNER, ui.resize(6, 1)).unwrap();
    let mut published = items(&registry);
    published.sort_by(|left, right| left.0.cmp(&right.0));
    let painted = published
        .iter()
        .map(|(_, op)| match op {
            RenderOp::ClearRect { .. } => "background",
            RenderOp::TextRun { text, .. } => text.as_str(),
            _ => "other",
        })
        .collect::<Vec<_>>();
    assert_eq!(painted, ["background", "under", "over"]);
}

/// Out of the attach client the same UI is published whole on a retained
/// channel, and input forwarded to it republishes it.
#[test]
fn a_published_ui_carries_the_whole_ui_and_takes_forwarded_input() {
    use bmux_plugin::layout::{LayoutEdge, LayoutExtent, PluginLayoutId, PluginLayoutRequest};
    let (ui, _, _) = runtime();
    let layout = PluginLayoutId::new(OWNER, "side");
    let mut published = crate::PublishedUi::new(
        ui.into_app(),
        Mount::new(OWNER, "tabs", PluginSurfaceTarget::Layout(layout.clone())),
        Some(PluginLayoutRequest::split(
            layout,
            0,
            LayoutEdge::Left,
            LayoutExtent::Cells(20),
        )),
    );
    // A split of a fixed width: the plugin knows its size.
    let _ = published.resize(20, 6);
    let first = published.presentation();
    assert_eq!(first.revision, 1);
    assert_eq!(first.layouts.len(), 1);
    // What crosses the channel is JSON; attach clients read it back.
    let json = serde_json::to_string(&first).unwrap();
    let read: bmux_plugin::surface::PublishedPresentation = serde_json::from_str(&json).unwrap();
    let direct = PluginSurfaceRegistry::new(4);
    direct
        .publish(
            OWNER,
            bmux_plugin::surface::PluginSurfaceSnapshot {
                revision: first.revision,
                surfaces: first.surfaces.clone(),
            },
        )
        .expect("the whole UI is a valid snapshot");
    let registry = PluginSurfaceRegistry::new(4);
    registry
        .publish(
            OWNER,
            bmux_plugin::surface::PluginSurfaceSnapshot {
                revision: read.revision,
                surfaces: read.surfaces,
            },
        )
        .expect("and still is after crossing as JSON");
    // Unchanged, nothing is republished; a click on a row is.
    assert!(published.update(|_| {}).is_none());
    let (result, next) = published.input(&click("/0/logs", 1));
    assert!(result.consumed);
    let next = next.expect("the selection changed what is shown");
    assert_eq!(next.revision, first.revision + 1);
    assert_ne!(next.surfaces, first.surfaces);
}

/// A client that applies a streamed UI's snapshot and then its change sets,
/// in order, holds what the UI shows; frames follow each other in one epoch.
#[test]
fn a_streamed_ui_sends_a_snapshot_then_only_what_changed() {
    use bmux_plugin::surface::{PresentationFrame, PresentationFrameBody};
    let decode = |bytes: &[u8]| -> PresentationFrame {
        bmux_plugin_sdk::decode_service_message(bytes).expect("a frame")
    };
    let (ui, _, _) = runtime();
    let mut streamed = crate::StreamedUi::new(
        ui.into_app(),
        Mount::new(
            OWNER,
            "tabs",
            PluginSurfaceTarget::Explicit(ExtensionRect::new(0, 0, 20, 6)),
        ),
        None,
        42,
    );
    let _ = streamed.resize(20, 6);
    let registry = PluginSurfaceRegistry::new(4);
    let snapshot = decode(&streamed.snapshot());
    let PresentationFrameBody::Snapshot(presentation) = snapshot.body else {
        panic!("a snapshot first");
    };
    assert_eq!(snapshot.epoch, 42);
    registry
        .publish_advancing(
            OWNER,
            bmux_plugin::surface::PluginSurfaceSnapshot {
                revision: presentation.revision,
                surfaces: presentation.surfaces,
            },
        )
        .expect("the snapshot is valid");
    // Nothing changed: nothing to send.
    assert!(streamed.update(|_| {}).is_none());
    let (_, frame) = streamed.input(&click("/0/logs", 1));
    let changes = decode(&frame.expect("the selection changed"));
    assert_eq!(changes.sequence, snapshot.sequence + 1);
    let PresentationFrameBody::Changes {
        layouts,
        publication,
    } = changes.body
    else {
        panic!("changes after the snapshot");
    };
    assert!(layouts.is_none());
    assert!(matches!(
        &publication.changes[..],
        [PluginSurfaceChange::Patch(patch)] if patch.items.len() == 2
    ));
    registry
        .apply(OWNER, publication)
        .expect("the changes apply");
    // The client now shows what the UI does.
    let shown = items(&registry);
    assert!(shown.iter().any(|(_, op)| matches!(
        op,
        RenderOp::TextRun { text, style, .. }
            if text == " logs" && style.fg == Some(RenderColor::Token(ThemeToken::Accent))
    )));
}

/// A panel showing a terminal under a title.
struct Terminal {
    content: switchy_uuid::Uuid,
    rows: u16,
}

impl PluginUi for Terminal {
    type Msg = ();

    fn view(&self, cx: &ViewCx) -> Element<()> {
        Element::column(vec![
            Element::text(" logs", RenderStyle::new()),
            Element::embed(self.content).height(Length::Cells(self.rows)),
        ])
        .width(Length::Cells(cx.width))
    }

    fn update(&mut self, (): (), _fx: &mut Effects) {
        self.rows -= 1;
    }
}

#[test]
fn an_embed_publishes_where_it_is_laid_out_and_moves_by_patch() {
    let content = switchy_uuid::Uuid::from_u128(42);
    let mut ui = UiRuntime::new(
        Terminal { content, rows: 4 },
        Mount::new(
            OWNER,
            "terminal",
            PluginSurfaceTarget::Explicit(ExtensionRect::new(0, 0, 20, 6)),
        ),
    );
    let registry = PluginSurfaceRegistry::new(4);
    registry.apply(OWNER, ui.resize(20, 6)).unwrap();
    let embeds = || {
        registry.surface_arcs()[0]
            .items
            .iter()
            .filter_map(|item| match &item.item {
                bmux_plugin::RenderLayerItem::Embed(embed) => Some(*embed),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        embeds(),
        [bmux_plugin::ContentEmbed {
            rect: ExtensionRect::new(0, 1, 20, 4),
            content,
            interactive: false,
            source: bmux_plugin::EmbedSource::Pane,
        }]
    );
    let publication = ui.send(());
    let [PluginSurfaceChange::Patch(patch)] = &publication.changes[..] else {
        panic!("a patch: {publication:?}");
    };
    assert_eq!(patch.items.len(), 1, "only the embed changed: {patch:?}");
    registry.apply(OWNER, publication).unwrap();
    assert_eq!(embeds()[0].rect, ExtensionRect::new(0, 1, 20, 3));
}

/// A terminal panel that resizes its terminal with its embed.
struct Resizing {
    content: switchy_uuid::Uuid,
    rows: u16,
    terminal: Vec<(u16, u16)>,
}

#[derive(Clone)]
enum ResizingMsg {
    Shrink,
    Resized(u16, u16),
}

impl PluginUi for Resizing {
    type Msg = ResizingMsg;

    fn view(&self, cx: &ViewCx) -> Element<ResizingMsg> {
        Element::column(vec![
            Element::text(" logs", RenderStyle::new()),
            Element::embed(self.content).height(Length::Cells(self.rows)),
        ])
        .width(Length::Cells(cx.width))
    }

    fn update(&mut self, msg: ResizingMsg, fx: &mut Effects) {
        match msg {
            ResizingMsg::Shrink => self.rows -= 1,
            ResizingMsg::Resized(width, height) => {
                self.terminal.push((width, height));
                fx.unchanged();
            }
        }
    }

    fn embed_resized(
        &self,
        content: switchy_uuid::Uuid,
        width: u16,
        height: u16,
    ) -> Option<ResizingMsg> {
        (content == self.content).then_some(ResizingMsg::Resized(width, height))
    }
}

#[test]
fn an_embed_laid_out_at_a_new_size_tells_the_app() {
    let mut ui = UiRuntime::new(
        Resizing {
            content: switchy_uuid::Uuid::from_u128(7),
            rows: 4,
            terminal: Vec::new(),
        },
        Mount::new(
            OWNER,
            "terminal",
            PluginSurfaceTarget::Explicit(ExtensionRect::new(0, 0, 20, 6)),
        ),
    );
    let _ = ui.resize(20, 6);
    assert_eq!(ui.app().terminal, [(20, 4)], "first shown");
    let _ = ui.send(ResizingMsg::Shrink);
    assert_eq!(ui.app().terminal, [(20, 4), (20, 3)]);
    assert!(ui.render().is_empty());
    assert_eq!(ui.app().terminal.len(), 2, "an unchanged size says nothing");
}

#[test]
fn an_allocation_event_draws_the_ui_at_the_space_it_was_given() {
    let (mut ui, _, _) = runtime();
    let _ = ui.resize(20, 6);
    let event = AttachInputEvent {
        event_kind: "allocation".to_owned(),
        phase: "set".to_owned(),
        allocation: Some(ExtensionRect::new(60, 0, 30, 6)),
        ..AttachInputEvent::default()
    };
    let (result, publication) = ui.input(&event);
    assert!(result.consumed);
    assert!(!publication.is_empty(), "the wider rows are published");
    assert!(
        ui.input(&event).1.is_empty(),
        "the same space changes nothing"
    );
}

/// The description the Python SDK publishes (its test writes the fixture)
/// runs as Rust UIs, one per surface: every kind of element lays out and
/// paints here, a surface with no layout shows only its modal layer, and a
/// click fires the handler the Python app named, framed as the Python SDK
/// reads it.
#[test]
#[allow(clippy::too_many_lines)] // One walk through every element kind of one fixture.
fn a_python_description_runs_as_a_rust_ui() {
    use crate::described::{DescribedInput, DescribedUi, Description, Fired};
    let description: Description = bmux_plugin_sdk::decode_service_message(include_bytes!(
        "../../plugin-ui-python/tests/fixtures/description.bin"
    ))
    .expect("a description");
    let [main, popups] = &description.surfaces[..] else {
        panic!("two surfaces: {description:?}");
    };
    assert_eq!(
        main.layout
            .as_ref()
            .map(|layout| layout.id.local_id.as_str()),
        Some("main")
    );
    assert!(popups.layout.is_none() && popups.keys);

    let fired = Arc::new(std::sync::Mutex::new(Vec::new()));
    let run = |surface: &crate::described::SurfaceDescription, rect| {
        let sink = fired.clone();
        let mut app =
            DescribedUi::with_sink(Arc::new(move |input| sink.lock().unwrap().push(input)));
        assert!(app.describe(surface.clone()));
        assert!(
            !app.describe(surface.clone()),
            "an unchanged surface is no change"
        );
        let mut ui = UiRuntime::new(
            app,
            Mount::new(
                "example.python-ui",
                surface.name.clone(),
                PluginSurfaceTarget::Explicit(rect),
            ),
        );
        let registry = PluginSurfaceRegistry::new(8);
        registry.apply("example.python-ui", ui.render()).unwrap();
        (ui, registry)
    };

    let (mut ui, registry) = run(main, ExtensionRect::new(0, 0, 20, 12));
    let surface = registry.surface_arcs()[0].clone();
    let text_at = |want: &str, at_y: u16, at_x: u16| {
        surface.items.iter().any(|item| match &item.item {
            bmux_plugin::RenderLayerItem::Op(RenderOp::TextRun { text, x, y, .. }) => {
                text == want && *y == at_y && *x == at_x
            }
            _ => false,
        })
    };
    assert!(text_at(" clicked 0 ", 0, 0));
    assert!(surface.items.iter().any(|item| matches!(
        &item.item,
        bmux_plugin::RenderLayerItem::Embed(embed)
            if embed.content == switchy_uuid::Uuid::from_u128(42)
                && embed.rect == ExtensionRect::new(0, 2, 20, 3)
    )));
    assert!(text_at("drawn", 5, 0), "the canvas draws in its own cells");
    assert!(
        text_at("placed", 6, 2),
        "placed children sit at their cells"
    );
    for (row, y) in [("row 10", 7), ("row 11", 8), ("row 12", 9)] {
        assert!(text_at(row, y, 0), "{row} shows at {y}");
    }
    let plus = surface
        .interactive_regions
        .iter()
        .find(|region| region.local_id == "/1")
        .expect("the button's region");
    assert!(!plus.states.hover.is_empty(), "the host paints its hover");
    assert_eq!(plus.states.tooltip.as_deref(), Some("add one"));

    let click = AttachInputEvent {
        target: Some(AttachInputTarget {
            surface: "main".to_owned(),
            region: "/1".to_owned(),
            revision: 1,
            key: None,
        }),
        ..click("/1", 1)
    };
    assert!(ui.input(&click).0.consumed);
    let input = fired.lock().unwrap().pop().expect("the click fired");
    assert_eq!(
        input,
        DescribedInput::Click {
            id: "/1".to_owned()
        }
    );
    // The host frames it with its surface, as the Python SDK reads it.
    let framed = Fired {
        surface: "main".to_owned(),
        input,
    };
    assert_eq!(
        bmux_plugin_sdk::encode_service_message(&framed).unwrap(),
        include_bytes!("../../plugin-ui-python/tests/fixtures/click.bin"),
        "the Python SDK reads what fired"
    );

    // The popup surface takes no space; its modal menu is a surface of its own.
    let (_popups, registry) = run(popups, ExtensionRect::new(0, 0, 0, 0));
    let surfaces = registry.surface_arcs();
    let menu = surfaces
        .iter()
        .find(|surface| surface.id.local_id == "menu")
        .expect("the menu layer is its own surface");
    assert!(menu.modal);
    assert!(
        menu.interactive_regions
            .iter()
            .any(|region| region.local_id == "pick")
    );
    assert!(
        surfaces
            .iter()
            .filter(|surface| surface.id.local_id == "popups")
            .all(|surface| !surface.visible),
        "a surface without a layout shows only its layers"
    );
}
