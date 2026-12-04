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
        .find(|(key, _)| key == "/0/logs#0")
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
fn a_mounted_ui_follows_its_allocation_and_takes_its_input() {
    use bmux_plugin::layout::{LayoutEdge, LayoutExtent, PluginLayoutId, PluginLayoutRequest};
    let resources = bmux_plugin::AttachPresentationResources::isolated(8);
    let layout = PluginLayoutId::new(OWNER, "side");
    let (ui, _, _) = runtime();
    let app = UiRuntime::into_app(ui);
    let mount = Mount::new(OWNER, "tabs", PluginSurfaceTarget::Layout(layout.clone()));
    let endpoint = mount.endpoint();
    let mounted = crate::MountedUi::mount(
        &resources,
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
    let dispatched = resources.input.dispatch(&endpoint, &click("/0/logs", 1));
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
