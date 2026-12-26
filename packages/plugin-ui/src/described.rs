//! UIs described as data.
//!
//! A plugin that does not link this crate (one written in Python, say)
//! describes its view as [`Node`] trees, and an attach client runs each as a
//! [`DescribedUi`]: laid out, painted, diffed and hit-tested by the same
//! runtime as every Rust UI. The element set is this crate's; a description
//! only names elements, so a language's SDK builds nodes and handles the
//! [`DescribedInput`] that comes back, nothing more.
//!
//! The plugin publishes [`Description`]s on its `<plugin id>/ui` stream
//! ([`ui_description_kind`]): every surface it shows, each with its own
//! layout and view. Handlers fire as [`Fired`] frames on
//! `<plugin id>/ui/input`, and a client that starts following asks for the
//! description on `<plugin id>/ui/resync`.

use std::sync::Arc;

use bmux_plugin::layout::PluginLayoutRequest;
use bmux_plugin::surface::PluginSurfaceCursor;
use bmux_plugin::{
    AttachInputModifiers, EmbedSource, ExtensionRect, RenderLinks, RenderOp, RenderStyle,
    RenderTextSpan,
};
use bmux_presentation_scene::StateStyle;
use serde::{Deserialize, Serialize};

use crate::element::{Element, Insets, Layer, Length};
use crate::runtime::{Effects, PluginUi, ViewCx};

/// The stream a plugin publishes its described UI on.
#[must_use]
pub fn ui_description_kind(plugin_id: &str) -> String {
    format!("{plugin_id}/ui")
}

/// A plugin's whole described UI: every surface it shows. A surface missing
/// from a later description is taken down.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Description {
    pub surfaces: Vec<SurfaceDescription>,
}

/// One surface: where it goes and what it shows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SurfaceDescription {
    /// The surface's name among the plugin's surfaces.
    pub name: String,
    /// The space the surface asks for, which places and sizes it. Without
    /// one the surface itself is not shown, only its [`NodeKind::Layer`]s
    /// (a plugin showing just a popup or toasts).
    #[serde(default)]
    pub layout: Option<PluginLayoutRequest>,
    pub root: Node,
    /// Keys no focused element takes are sent as [`DescribedInput::Key`]
    /// without an element.
    #[serde(default)]
    pub keys: bool,
    /// Text pasted while no focused element takes it is sent as
    /// [`DescribedInput::Paste`] without an element.
    #[serde(default)]
    pub paste: bool,
}

/// One element of a described view: [`Element`]'s constructors and builders
/// as data. `id` names it to its handlers and to layers attached to it; an
/// element with handlers needs one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Node {
    pub kind: NodeKind,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub width: Option<Size>,
    #[serde(default)]
    pub height: Option<Size>,
    #[serde(default)]
    pub padding: Option<Padding>,
    #[serde(default)]
    pub background: Option<RenderStyle>,
    /// The input the element sends back ([`DescribedInput`]).
    #[serde(default)]
    pub handlers: Vec<Handler>,
    /// Take keyboard focus on a click, so keys reach the surface's keys.
    #[serde(default)]
    pub focusable: bool,
    /// With focus-on-hover configured, the pointer resting on it focuses it.
    #[serde(default)]
    pub focus_on_hover: bool,
    /// How the host paints it while hovered, pressed or focused.
    #[serde(default)]
    pub hover: Vec<StateStyle>,
    #[serde(default)]
    pub pressed: Vec<StateStyle>,
    #[serde(default)]
    pub focused: Vec<StateStyle>,
    #[serde(default)]
    pub tooltip: Option<String>,
    /// The pointer shape over it.
    #[serde(default)]
    pub cursor: Option<PluginSurfaceCursor>,
    /// What it is ("tab", "button"), for assistive tools and automation.
    #[serde(default)]
    pub role: Option<String>,
    /// The terminal cursor, at this cell of the element, while it has focus.
    #[serde(default)]
    pub caret: Option<(u16, u16)>,
    /// The links styles in it (and in the nodes within it) name ([`Element::links`]).
    #[serde(default, skip_serializing_if = "RenderLinks::is_empty")]
    pub links: RenderLinks,
}

impl Node {
    /// A node of `kind` with no options.
    #[must_use]
    pub const fn new(kind: NodeKind) -> Self {
        Self {
            kind,
            id: None,
            width: None,
            height: None,
            padding: None,
            background: None,
            handlers: Vec::new(),
            focusable: false,
            focus_on_hover: false,
            hover: Vec::new(),
            pressed: Vec::new(),
            focused: Vec::new(),
            tooltip: None,
            cursor: None,
            role: None,
            caret: None,
            links: RenderLinks::new(),
        }
    }
}

/// What an element is ([`Element`]'s constructors).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum NodeKind {
    Empty,
    Text {
        text: String,
        style: RenderStyle,
    },
    Spans(Vec<RenderTextSpan>),
    Row(Vec<Node>),
    Column(Vec<Node>),
    Stack(Vec<Node>),
    /// Drawing in the element's own cells ([`Element::canvas`]).
    Canvas(Vec<RenderOp>),
    /// Children at fixed cells of the element ([`Element::place`]).
    Place(Vec<Placed>),
    /// `child` shown as its own surface, placed by `layer` ([`Element::layer`]):
    /// a menu, a popover, a modal dialog.
    Layer {
        layer: Layer,
        child: Box<Node>,
    },
    /// A list of `count` rows of `row_height` cells scrolled down `offset`
    /// rows; `rows` are the rows from `offset` on, as many as the plugin sent
    /// (enough to fill the space shown). Rows beyond them show empty.
    VirtualList {
        count: u64,
        row_height: u16,
        offset: u64,
        rows: Vec<Node>,
    },
    /// Live content: [`Element::embed`] or [`Element::terminal`].
    Embed {
        content: switchy_uuid::Uuid,
        #[serde(default)]
        interactive: bool,
        #[serde(default)]
        source: EmbedSource,
    },
}

/// A child of [`NodeKind::Place`] and its cells.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Placed {
    pub rect: ExtensionRect,
    pub node: Node,
}

/// A size along one axis ([`Length`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Size {
    Cells(u16),
    Fill,
}

/// Space inside an element's edges ([`Insets`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Padding {
    pub top: u16,
    pub right: u16,
    pub bottom: u16,
    pub left: u16,
}

/// Input an element sends back: [`Element`]'s handlers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Handler {
    Click,
    /// A left press released over the element, as a button takes it.
    Activate,
    DoubleClick,
    RightClick,
    /// Keys while it has focus (it takes focus on a click).
    Key,
    Scroll,
    /// Text pasted while it has focus.
    Paste,
    FocusLost,
    /// Every pointer event on it, drags included.
    Pointer,
}

/// A handler of a described surface firing, sent back to its plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fired {
    /// The surface whose element fired.
    pub surface: String,
    pub input: DescribedInput,
}

/// What fired.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DescribedInput {
    Click {
        id: String,
    },
    Activate {
        id: String,
    },
    DoubleClick {
        id: String,
    },
    RightClick {
        id: String,
    },
    /// `id` is the focused element's, or none for a surface-wide key
    /// ([`SurfaceDescription::keys`]).
    Key {
        id: Option<String>,
        key: String,
    },
    Scroll {
        id: String,
        delta: i16,
    },
    /// `id` is the focused element's, or none for surface-wide paste.
    Paste {
        id: Option<String>,
        text: String,
    },
    FocusLost {
        id: String,
    },
    /// A pointer event, in the element's cells (`phase` and `button` are the
    /// input wire's names: "down", "drag", "left", ...).
    Pointer {
        id: String,
        phase: String,
        button: Option<String>,
        x: i32,
        y: i32,
        clicks: u8,
    },
    /// Embedded content was laid out at a new size: whoever runs it sizes it
    /// to match.
    EmbedResized {
        content: switchy_uuid::Uuid,
        width: u16,
        height: u16,
    },
}

/// Where a [`DescribedUi`] sends its handler firings.
pub type FiredSink = Arc<dyn Fn(DescribedInput) + Send + Sync>;

/// One described surface, run as any [`PluginUi`]: its messages are the
/// handler firings, sent to its sink (or kept until taken) for the host to
/// send to the plugin.
#[derive(Default)]
pub struct DescribedUi {
    surface: Option<SurfaceDescription>,
    sink: Option<FiredSink>,
    fired: Vec<DescribedInput>,
}

impl std::fmt::Debug for DescribedUi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DescribedUi")
            .field("surface", &self.surface)
            .field("fired", &self.fired)
            .finish_non_exhaustive()
    }
}

impl DescribedUi {
    /// A UI whose handler firings go to `sink`.
    #[must_use]
    pub fn with_sink(sink: FiredSink) -> Self {
        Self {
            sink: Some(sink),
            ..Self::default()
        }
    }

    /// Show `surface` from now on; whether it differs from the last.
    pub fn describe(&mut self, surface: SurfaceDescription) -> bool {
        if self.surface.as_ref() == Some(&surface) {
            return false;
        }
        self.surface = Some(surface);
        true
    }

    /// The handler firings since the last take, in order (a UI without a
    /// sink keeps them).
    pub fn take_fired(&mut self) -> Vec<DescribedInput> {
        std::mem::take(&mut self.fired)
    }
}

impl PluginUi for DescribedUi {
    type Msg = DescribedInput;

    fn view(&self, _cx: &ViewCx) -> Element<DescribedInput> {
        self.surface
            .as_ref()
            .map_or_else(Element::empty, |surface| element(&surface.root))
    }

    fn update(&mut self, msg: DescribedInput, _fx: &mut Effects) {
        match &self.sink {
            Some(sink) => sink(msg),
            None => self.fired.push(msg),
        }
    }

    fn key(&self, key: &str, _: AttachInputModifiers, _: bool) -> Option<DescribedInput> {
        self.surface
            .as_ref()
            .filter(|surface| surface.keys)
            .map(|_| DescribedInput::Key {
                id: None,
                key: key.to_owned(),
            })
    }

    fn paste(&self, text: &str) -> Option<DescribedInput> {
        self.surface
            .as_ref()
            .filter(|surface| surface.paste)
            .map(|_| DescribedInput::Paste {
                id: None,
                text: text.to_owned(),
            })
    }

    fn embed_resized(
        &self,
        content: switchy_uuid::Uuid,
        width: u16,
        height: u16,
    ) -> Option<DescribedInput> {
        Some(DescribedInput::EmbedResized {
            content,
            width,
            height,
        })
    }

    fn visible(&self) -> bool {
        self.surface
            .as_ref()
            .is_some_and(|surface| surface.layout.is_some())
    }

    fn layout(&self, _cx: &ViewCx) -> Option<PluginLayoutRequest> {
        self.surface
            .as_ref()
            .and_then(|surface| surface.layout.clone())
    }
}

/// The element `node` describes.
#[must_use]
pub fn element(node: &Node) -> Element<DescribedInput> {
    let element = match &node.kind {
        NodeKind::Empty => Element::empty(),
        NodeKind::Text { text, style } => Element::text(text.clone(), *style),
        NodeKind::Spans(spans) => Element::spans(spans.clone()),
        NodeKind::Row(nodes) => Element::row(nodes.iter().map(element).collect()),
        NodeKind::Column(nodes) => Element::column(nodes.iter().map(element).collect()),
        NodeKind::Stack(nodes) => Element::stack(nodes.iter().map(element).collect()),
        NodeKind::Canvas(ops) => Element::canvas(ops.clone()),
        NodeKind::Place(children) => Element::place(
            children
                .iter()
                .map(|placed| (placed.rect, element(&placed.node)))
                .collect(),
        ),
        NodeKind::Layer { layer, child } => Element::layer(layer.clone(), element(child)),
        NodeKind::VirtualList {
            count,
            row_height,
            offset,
            rows,
        } => {
            let rows: Arc<[Node]> = rows.clone().into();
            let first = usize::try_from(*offset).unwrap_or(usize::MAX);
            Element::virtual_list(
                usize::try_from(*count).unwrap_or(usize::MAX),
                *row_height,
                first,
                move |index| {
                    index
                        .checked_sub(first)
                        .and_then(|at| rows.get(at))
                        .map_or_else(Element::empty, element)
                },
            )
        }
        NodeKind::Embed {
            content,
            interactive,
            source,
        } => {
            let embed = match source {
                EmbedSource::Pane => Element::embed(*content),
                EmbedSource::Output => Element::terminal(*content),
            };
            if *interactive {
                embed.interactive()
            } else {
                embed
            }
        }
    };
    decorate(element, node)
}

/// `element` with `node`'s sizes, styles and handlers.
fn decorate(mut element: Element<DescribedInput>, node: &Node) -> Element<DescribedInput> {
    let length = |size: Option<Size>| match size {
        None => Length::Auto,
        Some(Size::Cells(cells)) => Length::Cells(cells),
        Some(Size::Fill) => Length::Fill,
    };
    element = element
        .width(length(node.width))
        .height(length(node.height));
    if let Some(padding) = node.padding {
        element = element.padding(Insets {
            top: padding.top,
            right: padding.right,
            bottom: padding.bottom,
            left: padding.left,
        });
    }
    if let Some(background) = node.background {
        element = element.background(background);
    }
    if let Some((x, y)) = node.caret {
        element = element.caret(x, y);
    }
    if let Some(role) = &node.role {
        element = element.role(role.clone());
    }
    if !node.links.is_empty() {
        element = element.links(node.links.clone());
    }
    let Some(id) = node.id.clone() else {
        return element;
    };
    element = element.id(id.clone()).key(id.clone());
    for style in &node.hover {
        element = element.hover(*style);
    }
    for style in &node.pressed {
        element = element.pressed(*style);
    }
    for style in &node.focused {
        element = element.focused(*style);
    }
    if let Some(tooltip) = &node.tooltip {
        element = element.tooltip(tooltip.clone());
    }
    if let Some(cursor) = node.cursor {
        element = element.cursor(cursor);
    }
    if node.focusable {
        element = element.focusable();
    }
    if node.focus_on_hover {
        element = element.focus_on_hover();
    }
    for handler in &node.handlers {
        element = handle(element, *handler, &id);
    }
    element
}

/// `element` sending `handler`'s input for the element `id`.
fn handle(element: Element<DescribedInput>, handler: Handler, id: &str) -> Element<DescribedInput> {
    let id = id.to_owned();
    match handler {
        Handler::Click => element.on_click(DescribedInput::Click { id }),
        Handler::Activate => element.on_activate(DescribedInput::Activate { id }),
        Handler::DoubleClick => element.on_double_click(DescribedInput::DoubleClick { id }),
        Handler::RightClick => element.on_right_click(DescribedInput::RightClick { id }),
        Handler::FocusLost => element.on_focus_lost(DescribedInput::FocusLost { id }),
        Handler::Key => element.on_key(move |key| {
            Some(DescribedInput::Key {
                id: Some(id.clone()),
                key: key.to_owned(),
            })
        }),
        Handler::Scroll => element.on_scroll(move |delta| DescribedInput::Scroll {
            id: id.clone(),
            delta,
        }),
        Handler::Paste => element.on_paste(move |text| DescribedInput::Paste {
            id: Some(id.clone()),
            text: text.to_owned(),
        }),
        Handler::Pointer => element.on_pointer(move |pointer| {
            Some(DescribedInput::Pointer {
                id: id.clone(),
                phase: pointer.phase.name().to_owned(),
                button: pointer.button.map(|button| button.name().to_owned()),
                x: pointer.x,
                y: pointer.y,
                clicks: pointer.clicks,
            })
        }),
    }
}
