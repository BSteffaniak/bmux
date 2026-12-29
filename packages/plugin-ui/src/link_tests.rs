//! Links and styled underlines on every way from a plugin's component to the terminal: what the
//! terminal shows is what it would show had the host drawn the component itself.

use bmux_plugin::surface::{
    PluginSurface, PluginSurfaceChange, PluginSurfacePublication, PluginSurfaceRegistry,
    PluginSurfaceSnapshot, PluginSurfaceTarget, PresentationFrame, PresentationFrameBody,
};
use bmux_plugin::{ExtensionRect, RenderLinks, RenderOp, RenderStyle, RenderUnderline};
use bmux_tui::ansi::write_ansi_frame_with_color_depth;
use bmux_tui::capabilities::{AnsiOutput, TerminalColorDepth, TerminalOutputFeatures};
use bmux_tui::component::{Component, Constraints, LayoutCx, LayoutNode, LogicalSize};
use bmux_tui::damage::Damage;
use bmux_tui::geometry::{Point, Rect};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::presentation::{PreparedPresentation, PresentationState};
use bmux_tui::style::{Color, Modifier, Style, UnderlineKind};

use crate::{Effects, Element, Length, LiveHandle, Mount, PluginUi, StreamedUi, UiRuntime, ViewCx};

const OWNER: &str = "test.links";
const AREA: Rect = Rect::new(0, 0, 10, 3);
const DOCS: &str = "https://example.com/docs";

/// A link over two rows, and a curly red underline.
struct Page {
    uri: String,
}

impl Component for Page {
    fn layout(&self, _: Constraints, _: &mut LayoutCx) -> LayoutNode {
        LayoutNode::leaf("page".into(), LogicalSize::new(10, 3))
    }

    fn paint(&self, _: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        cx.fill(LocalRect::terminal(AREA), " ", Style::new());
        let link = cx.link(&self.uri, Some("p"));
        let linked = Style {
            link,
            ..Style::new().add_modifier(Modifier::UNDERLINE)
        };
        cx.set_cell(8, 0, "a", linked);
        cx.set_cell(9, 0, "b", linked);
        cx.set_cell(0, 1, "c", linked);
        let mut typo = Style::new();
        typo.modifiers = typo.modifiers.with_underline(Some(UnderlineKind::Curly));
        typo.underline_color = Some(Color::Red);
        cx.set_cell(0, 2, "x", typo);
    }
}

impl PluginUi for Page {
    type Msg = String;

    fn view(&self, _: &ViewCx) -> Element<String> {
        crate::tui::component(self, AREA.width, 3, |_| None)
    }

    fn update(&mut self, uri: String, _: &mut Effects) {
        self.uri = uri;
    }
}

fn page() -> Page {
    Page {
        uri: DOCS.to_owned(),
    }
}

fn mount() -> Mount {
    Mount::new(
        OWNER,
        "page",
        PluginSurfaceTarget::Explicit(ExtensionRect::new(0, 0, AREA.width, 3)),
    )
}

fn painted(paint: impl FnOnce(&mut PaintCx<'_, '_>)) -> PreparedPresentation {
    PresentationState::new(AREA)
        .prepare(Damage::Full, paint)
        .unwrap()
}

fn direct(page: &Page) -> PreparedPresentation {
    painted(|cx| {
        let layout = Component::layout(page, Constraints::tight(AREA.size()), &mut LayoutCx::new());
        page.paint(&layout, cx);
    })
}

/// `surface` as the attach client paints it.
fn hosted(surface: &PluginSurface) -> PreparedPresentation {
    painted(|cx| {
        let mut items = surface.items.clone();
        items.sort_by(|a, b| (a.z, &a.key).cmp(&(b.z, &b.key)));
        let ops = items
            .iter()
            .filter_map(|item| item.item.as_op().cloned())
            .collect::<Vec<_>>();
        let area = ExtensionRect::new(0, 0, AREA.width, 3);
        let damage = bmux_plugin::RenderDamage::FullSurface;
        let refused =
            bmux_plugin::render_paint::register_links(cx, &surface.links, &ops, area, &damage);
        bmux_plugin::render_paint::paint_render_ops(
            cx,
            area,
            &damage,
            &bmux_plugin::render_paint::unlinked(&ops, &refused),
        );
    })
}

fn terminal(shown: &PreparedPresentation, features: TerminalOutputFeatures) -> String {
    let mut out = Vec::new();
    write_ansi_frame_with_color_depth(
        &mut out,
        shown.buffer(),
        None,
        AnsiOutput {
            color_depth: TerminalColorDepth::TrueColor,
            features,
            links: Some(shown.links()),
            defaults: None,
        },
    )
    .unwrap();
    String::from_utf8(out).unwrap()
}

fn decode(bytes: &[u8]) -> PresentationFrame {
    bmux_plugin_sdk::decode_service_message(bytes).expect("a frame")
}

/// Every cell as it shows: its text, its whole style (an unset color is the terminal's
/// default) and where it leads.
fn cells(shown: &PreparedPresentation) -> Vec<String> {
    let mut cells = Vec::new();
    for y in 0..AREA.height {
        for x in 0..AREA.width {
            let point = Point::new(x, y);
            let cell = shown.buffer().get(point).unwrap();
            let style = Style {
                fg: cell.style.fg.or(Some(Color::Default)),
                bg: cell.style.bg.or(Some(Color::Default)),
                ..cell.style
            };
            cells.push(format!(
                "{:?} {style:?} {:?}",
                cell.symbol,
                shown.link_at(point)
            ));
        }
    }
    cells
}

fn assert_shows(surface: &PluginSurface, page: &Page) {
    assert_eq!(cells(&hosted(surface)), cells(&direct(page)));
}

#[test]
fn a_plugin_component_shows_what_it_shows_drawn_directly() {
    let registry = PluginSurfaceRegistry::new(4);
    registry
        .apply(OWNER, UiRuntime::new(page(), mount()).render())
        .unwrap();
    let surface = registry.surface_arcs()[0].clone();
    assert_shows(&surface, &page());

    let shown = hosted(&surface);
    let capable = terminal(&shown, TerminalOutputFeatures::ALL);
    // One link holds the cells of both rows.
    assert!(
        capable.contains(
            "\x1b]8;id=p;https://example.com/docs\x1b\\\x1b[4mab\x1b[2;1Hc\x1b]8;;\x1b\\"
        ),
        "{capable:?}"
    );
    assert!(capable.contains("4:3"), "{capable:?}");
    let plain = terminal(&shown, TerminalOutputFeatures::default());
    assert!(!plain.contains("\x1b]8"), "{plain:?}");
    assert!(!plain.contains("4:3") && !plain.contains("58"), "{plain:?}");
    assert!(
        plain.contains("\x1b[0;4mx") || plain.contains("\x1b[4mx"),
        "{plain:?}"
    );

    // The published state another process reads as JSON.
    let json = serde_json::to_string(&*surface).unwrap();
    assert_eq!(
        serde_json::from_str::<PluginSurface>(&json).unwrap(),
        *surface
    );
}

#[test]
fn a_stream_carries_links_and_sends_only_new_ones() {
    let mut ui = StreamedUi::new(page(), mount(), None, 1);
    let registry = PluginSurfaceRegistry::new(4);
    let PresentationFrameBody::Snapshot(presentation) = decode(&ui.snapshot()).body else {
        panic!("a snapshot first");
    };
    registry
        .publish_advancing(
            OWNER,
            PluginSurfaceSnapshot {
                revision: presentation.revision,
                surfaces: presentation.surfaces,
            },
        )
        .unwrap();
    assert_shows(&registry.surface_arcs()[0], &page());
    assert!(
        ui.update(|_| {}).is_none(),
        "an unchanged frame is not sent"
    );

    // Only where the link leads changes: the cells that name it are sent, and the new link.
    let moved = Page {
        uri: "https://example.com/new".to_owned(),
    };
    let frame = ui
        .update(|page| page.uri.clone_from(&moved.uri))
        .expect("a change");
    let PresentationFrameBody::Changes { publication, .. } = decode(&frame).body else {
        panic!("changes after the snapshot");
    };
    let [PluginSurfaceChange::Patch(patch)] = &publication.changes[..] else {
        panic!("one patch: {publication:?}");
    };
    assert_eq!(
        patch
            .links
            .iter()
            .map(|(_, link)| link.uri())
            .collect::<Vec<_>>(),
        [moved.uri.as_str()]
    );
    registry.apply(OWNER, publication).unwrap();
    let surface = registry.surface_arcs()[0].clone();
    assert_eq!(surface.links.len(), 1, "the old link is dropped");
    assert_shows(&surface, &moved);
}

/// Shows a live handle.
struct Clock(LiveHandle);

impl PluginUi for Clock {
    type Msg = ();

    fn view(&self, _: &ViewCx) -> Element<()> {
        Element::live(&self.0)
            .width(Length::Fill)
            .height(Length::Cells(1))
    }

    fn update(&mut self, (): (), _: &mut Effects) {}
}

/// More links than a table holds pass through a live handle, a few at a time.
#[test]
fn live_content_brings_its_own_links() {
    let show = |live: &LiveHandle, first: usize| {
        let mut links = RenderLinks::new();
        let ops = (first..first + 600)
            .map(|index| {
                let link = links.insert(&format!("https://example.com/{index}"), None);
                RenderOp::text_run(0, 0, "x", RenderStyle::new().linked(link))
            })
            .collect();
        live.set_linked(ops, links);
    };
    let live = LiveHandle::new("clock");
    show(&live, 0);
    let mut ui = UiRuntime::new(Clock(live.clone()), mount());
    let registry = PluginSurfaceRegistry::new(4);
    registry.apply(OWNER, ui.resize(AREA.width, 3)).unwrap();
    for first in [600, 1200] {
        show(&live, first);
        registry.apply(OWNER, ui.flush_live()).unwrap();
        let surface = registry.surface_arcs()[0].clone();
        assert_eq!(surface.links.len(), 600);
        assert!(surface.items.iter().all(|item| {
            item.item.as_op().is_some_and(|op| {
                let mut linked = true;
                op.each_style(|style| linked &= style.link.is_some());
                linked
            })
        }));
    }
}

/// The links `registry`'s surface leads to.
fn targets(registry: &PluginSurfaceRegistry) -> Vec<String> {
    let shown = hosted(&registry.surface_arcs()[0]);
    let mut targets = (0..AREA.height)
        .flat_map(|y| (0..AREA.width).map(move |x| Point::new(x, y)))
        .filter_map(|point| shown.link_at(point).map(|link| link.uri.clone()))
        .collect::<Vec<_>>();
    targets.dedup();
    targets
}

/// A link replaced by another of its key (anyone can make such a pair) never goes on leading
/// to the old target under the new link's text, even when nothing but the target changed.
#[test]
fn a_link_swapped_for_one_of_its_key_does_not_keep_the_old_target() {
    // Both have one key with the page's id, "p".
    let swapped = ["https://example.com/412789", "https://example.com/649192"];
    let mut ui = UiRuntime::new(
        Page {
            uri: swapped[0].to_owned(),
        },
        mount(),
    );
    let registry = PluginSurfaceRegistry::new(4);
    registry.apply(OWNER, ui.render()).unwrap();
    assert_eq!(targets(&registry), [swapped[0]]);
    registry
        .apply(OWNER, ui.dispatch(Some(swapped[1].to_owned())).1)
        .unwrap();
    assert_eq!(targets(&registry), [""; 0]);
    // Another link shows again.
    registry
        .apply(OWNER, ui.dispatch(Some(DOCS.to_owned())).1)
        .unwrap();
    assert_eq!(targets(&registry), [DOCS]);
}

/// The same through a live handle.
#[test]
fn live_content_swapping_links_of_one_key_does_not_keep_the_old_target() {
    let show = |live: &LiveHandle, uri: &str| {
        let mut links = RenderLinks::new();
        let link = links.insert(uri, None);
        let op = RenderOp::text_run(0, 0, "x", RenderStyle::new().linked(link));
        live.set_linked(vec![op], links);
    };
    let live = LiveHandle::new("clock");
    show(&live, "https://example.com/1122789");
    let mut ui = UiRuntime::new(Clock(live.clone()), mount());
    let registry = PluginSurfaceRegistry::new(4);
    registry.apply(OWNER, ui.resize(AREA.width, 3)).unwrap();
    assert_eq!(targets(&registry), ["https://example.com/1122789"]);
    show(&live, "https://example.com/1339192");
    registry.apply(OWNER, ui.flush_live()).unwrap();
    assert_eq!(targets(&registry), [""; 0]);
    show(&live, DOCS);
    registry.apply(OWNER, ui.flush_live()).unwrap();
    assert_eq!(targets(&registry), [DOCS]);
}

/// A peer from before links: it reads new frames, showing a plain underline, and its own
/// frames read as ever. What sets none of the new fields is the same bytes as before.
#[test]
fn older_peers_and_unstyled_frames_are_unaffected() {
    #[derive(serde::Serialize, serde::Deserialize, Debug, Default, PartialEq)]
    #[allow(clippy::struct_excessive_bools)] // The fields `RenderStyle` had before links.
    struct OldStyle {
        fg: Option<bmux_plugin::RenderColor>,
        bg: Option<bmux_plugin::RenderColor>,
        bold: bool,
        underline: bool,
        italic: bool,
        reverse: bool,
        dim: bool,
        blink: bool,
        strikethrough: bool,
        hidden: bool,
    }
    let old = OldStyle {
        underline: true,
        ..OldStyle::default()
    };
    let mut links = RenderLinks::new();
    let plain = RenderStyle::new().underline();
    let styled = plain
        .underline_styled(RenderUnderline::Curly)
        .underline_colored(bmux_plugin::RenderColor::Indexed(1))
        .linked(links.insert(DOCS, None));

    let bytes = bmux_plugin_sdk::encode_service_message(&styled).unwrap();
    let read: OldStyle = bmux_plugin_sdk::decode_service_message(&bytes).unwrap();
    assert_eq!(read, old);
    assert_eq!(
        serde_json::from_str::<OldStyle>(&serde_json::to_string(&styled).unwrap()).unwrap(),
        old
    );

    let bytes = bmux_plugin_sdk::encode_service_message(&old).unwrap();
    assert_eq!(
        bmux_plugin_sdk::decode_service_message::<RenderStyle>(&bytes).unwrap(),
        plain
    );
    assert_eq!(
        bmux_plugin_sdk::encode_service_message(&plain).unwrap(),
        bytes
    );
    assert_eq!(
        serde_json::to_string(&plain).unwrap(),
        serde_json::to_string(&old).unwrap()
    );

    // A surface without links names none of the new fields either.
    let surface = PluginSurface {
        target: bmux_plugin::surface::PluginSurfaceTarget::Explicit(ExtensionRect::new(0, 0, 1, 1)),
        ..PluginSurface::layout(
            bmux_plugin::surface::PluginSurfaceId::new(OWNER, "a", switchy_uuid::Uuid::nil()),
            1,
            bmux_plugin::layout::PluginLayoutId::new("", ""),
            vec![RenderOp::text_run(0, 0, "a", plain)],
        )
    };
    let json = serde_json::to_string(&surface).unwrap();
    assert!(!json.contains("\"link"), "{json}");
    let patch = bmux_plugin::surface::PluginSurfacePatch::default();
    assert!(!serde_json::to_string(&patch).unwrap().contains("link"));
}

/// What a hostile plugin sends without this SDK reaches no terminal.
#[test]
fn a_hostile_link_shows_as_plain_text() {
    let evil = "https://a.example/\x1b\\\x1b]52;c;aGk=\x07";
    let registry = PluginSurfaceRegistry::new(4);
    registry
        .apply(OWNER, UiRuntime::new(page(), mount()).render())
        .unwrap();
    let mut json = serde_json::to_value(&*registry.surface_arcs()[0]).unwrap();
    json["links"][0]["uri"] = evil.into();
    let surface: PluginSurface = serde_json::from_value(json).unwrap();
    assert!(surface.links.is_empty());
    registry
        .apply(
            OWNER,
            PluginSurfacePublication::new(vec![PluginSurfaceChange::Upsert(PluginSurface {
                revision: surface.revision + 1,
                ..surface
            })]),
        )
        .unwrap();
    let shown = terminal(
        &hosted(&registry.surface_arcs()[0]),
        TerminalOutputFeatures::ALL,
    );
    assert!(
        !shown.contains("\x1b]52") && !shown.contains("a.example"),
        "{shown:?}"
    );
    assert!(shown.contains('a') && shown.contains('c'), "{shown:?}");
}

/// The Python SDK's links and underlines (its test writes the fixture): the key it computes
/// is this crate's, a link over two rows is one link, and links it may not show are dropped.
#[test]
fn python_links_reach_the_surface() {
    use crate::described::{DescribedUi, Description};
    let description: Description = bmux_plugin_sdk::decode_service_message(include_bytes!(
        "../../plugin-ui-python/tests/fixtures/links.bin"
    ))
    .expect("a description");
    let mut app = DescribedUi::with_sink(std::sync::Arc::new(|_| {}));
    assert!(app.describe(description.surfaces[0].clone()));
    let registry = PluginSurfaceRegistry::new(4);
    let target = PluginSurfaceTarget::Explicit(ExtensionRect::new(0, 0, 20, 6));
    registry
        .apply(
            OWNER,
            UiRuntime::new(app, Mount::new(OWNER, "main", target)).render(),
        )
        .unwrap();
    let surface = registry.surface_arcs()[0].clone();
    let mut shown = Vec::new();
    for op in surface.items.iter().filter_map(|item| item.item.as_op()) {
        let text = match op {
            RenderOp::TextRun { text, .. } => text.clone(),
            RenderOp::StyledText { spans, .. } => {
                spans.iter().map(|span| span.text.as_str()).collect()
            }
            _ => continue,
        };
        op.each_style(|style| {
            let link = style.link.and_then(|key| surface.links.get(key));
            shown.push((
                text.clone(),
                link.map(|link| (link.uri(), link.id())),
                style.underline_style,
            ));
        });
    }
    let rows = Some(("https://example.com/rows", Some("a")));
    for expected in [
        ("docs", Some((DOCS, None)), None),
        ("typo", None, Some(RenderUnderline::Curly)),
        ("two", rows, None),
        ("rows", rows, None),
        ("evil", None, None),
        ("script", None, None),
    ] {
        let expected = (expected.0.to_owned(), expected.1, expected.2);
        assert!(shown.contains(&expected), "{expected:?} in {shown:?}");
    }
}

/// An underline's color can be a theme role the host resolves, and a hovered element's
/// underline can change while its link stays.
#[test]
fn underline_colors_take_theme_roles_and_restyling_keeps_links() {
    use bmux_presentation_scene::{RenderStylePatch, ThemeColors, ThemeToken};
    let role = bmux_plugin::RenderColor::Token(ThemeToken::Accent);
    let link = RenderLinks::new().insert(DOCS, None);
    let mut op = RenderOp::text_run(0, 0, "a", RenderStyle::new().underline_colored(role));
    assert!(ThemeColors::uses_tokens(&op));
    ThemeColors::default().resolve(&mut op);
    assert!(!ThemeColors::uses_tokens(&op));

    let patch = RenderStylePatch {
        underline: Some(true),
        underline_style: Some(RenderUnderline::Dotted),
        ..RenderStylePatch::default()
    };
    let styled = patch.apply(RenderStyle::new().linked(link));
    assert_eq!(
        styled,
        RenderStyle::new()
            .underline_styled(RenderUnderline::Dotted)
            .linked(link)
    );
}
