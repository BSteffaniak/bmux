//! The element tree a view returns, its layout and its painting.
//!
//! Elements are laid out in cells: a row places its children left to right, a
//! column top to bottom, a stack over each other. A child takes its natural
//! size (`Length::Auto`), a fixed size (`Length::Cells`) or a share of what is
//! left (`Length::Fill`). Painting produces keyed items (so the runtime can
//! send only the items that changed), interactive regions, and the selection
//! metadata that lets users copy any text a view shows.

use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use switchy_thread::sync::Mutex;

use bmux_plugin::surface::{PluginSurfaceCursor, PluginSurfaceRegion, PluginSurfaceRegionStates};
use bmux_plugin::{
    AttachPointerButton, AttachPointerPhase, ContentEmbed, EmbedSource, ExtensionRect,
    RenderLayerItem, RenderLinks, RenderOp, RenderStyle, RenderTextSpan,
};
use bmux_presentation_scene::picture::PictureDraw;
use bmux_presentation_scene::scene::{Align, Anchor, OverlayArea, Side};
use bmux_presentation_scene::{StateStyle, clip_render_text_run_to_rect, render_text_width_u16};
use bmux_tui::selection::{SelectionContentId, SelectionScene};
use bmux_tui::semantic::SemanticScene;

/// A size along one axis.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Length {
    /// What the content needs.
    #[default]
    Auto,
    /// A fixed number of cells.
    Cells(u16),
    /// A share of the space the parent has left (shares split it evenly).
    Fill,
}

/// Space inside an element's edges.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Insets {
    pub top: u16,
    pub right: u16,
    pub bottom: u16,
    pub left: u16,
}

impl Insets {
    #[must_use]
    pub const fn uniform(cells: u16) -> Self {
        Self {
            top: cells,
            right: cells,
            bottom: cells,
            left: cells,
        }
    }

    #[must_use]
    pub const fn horizontal(cells: u16) -> Self {
        Self {
            top: 0,
            right: cells,
            bottom: 0,
            left: cells,
        }
    }
}

/// A message produced by a scroll of `delta` (positive up).
type ScrollHandler<Msg> = Arc<dyn Fn(i16) -> Msg + Send + Sync>;
/// A message produced by a key press, when the element takes the key.
type KeyHandler<Msg> = Arc<dyn Fn(&str) -> Option<Msg> + Send + Sync>;
/// A message produced by any pointer event on the element.
type PointerHandler<Msg> = Arc<dyn Fn(&Pointer) -> Option<Msg> + Send + Sync>;
/// A message produced by text pasted into the focused element.
type PasteHandler<Msg> = Arc<dyn Fn(&str) -> Msg + Send + Sync>;
/// One row of a virtual list, built on demand.
type RowBuilder<Msg> = Box<dyn Fn(usize) -> Element<Msg> + Send>;

/// A pointer event on an element, in the element's own cells.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pointer {
    pub phase: AttachPointerPhase,
    pub button: Option<AttachPointerButton>,
    /// Cell within the element (a drag may leave it: then it is clamped to
    /// the surface, and can lie outside).
    pub x: i32,
    pub y: i32,
    /// Cell within the surface.
    pub col: u16,
    pub row: u16,
    /// Cell within the whole terminal.
    pub screen_x: u16,
    pub screen_y: u16,
    /// For a press, its place in a run of quick presses.
    pub clicks: u8,
    pub modifiers: bmux_plugin::AttachInputModifiers,
}

/// Where a [`Layer`] is shown. The host resolves the position, so it follows
/// what it is attached to as that moves.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Placement {
    /// Beside the element with this `id` (in any of this UI's surfaces).
    Attached {
        region: String,
        side: Side,
        align: Align,
        /// Use the opposite side when the preferred one does not fit.
        flip: bool,
    },
    /// Anchored inside an area of the terminal.
    Anchored {
        area: OverlayArea,
        anchor: Anchor,
        margin: bmux_presentation_scene::scene::Insets,
    },
}

/// A part of a view shown as its own surface over the others: a menu, a
/// popover, a toast stack. It is sized by its content.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Layer {
    /// The layer surface's owner-local id: unique among the owner's surfaces.
    pub key: String,
    /// Its size in cells, instead of its content's.
    pub size: Option<(u16, u16)>,
    pub placement: Placement,
    pub layer: i16,
    pub z: i32,
    pub opaque: bool,
    /// Input outside it closes nothing by itself, but the host routes it here.
    pub modal: bool,
    /// Holding the keyboard, it leaves the panes looking focused: for a layer that shows what
    /// the session will look like.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub passive_focus: bool,
}

impl Layer {
    /// A layer beside the element whose `id` is `region`.
    #[must_use]
    pub fn attached(key: impl Into<String>, region: impl Into<String>, side: Side) -> Self {
        Self {
            key: key.into(),
            placement: Placement::Attached {
                region: region.into(),
                side,
                align: Align::Start,
                flip: true,
            },
            size: None,
            layer: 0,
            z: 100,
            opaque: true,
            modal: false,
            passive_focus: false,
        }
    }

    /// A layer anchored in the space layout leaves.
    #[must_use]
    pub fn anchored(key: impl Into<String>, anchor: Anchor) -> Self {
        Self {
            key: key.into(),
            placement: Placement::Anchored {
                area: OverlayArea::Remaining,
                anchor,
                margin: bmux_presentation_scene::scene::Insets::default(),
            },
            size: None,
            layer: 0,
            z: 100,
            opaque: true,
            modal: false,
            passive_focus: false,
        }
    }

    /// A layer over the whole terminal (`cols` by `rows`): a backdrop that
    /// takes the clicks outside a menu, say.
    #[must_use]
    pub fn cover(key: impl Into<String>, cols: u16, rows: u16) -> Self {
        Self {
            size: Some((cols, rows)),
            ..Self::anchored(key, Anchor::Center).area(OverlayArea::Viewport)
        }
    }

    #[must_use]
    pub const fn area(mut self, to: OverlayArea) -> Self {
        if let Placement::Anchored { area, .. } = &mut self.placement {
            *area = to;
        }
        self
    }

    /// Size it `width` by `height` cells, whatever its content measures.
    #[must_use]
    pub const fn size(mut self, width: u16, height: u16) -> Self {
        self.size = Some((width, height));
        self
    }

    #[must_use]
    pub const fn align(mut self, to: Align) -> Self {
        if let Placement::Attached { align, .. } = &mut self.placement {
            *align = to;
        }
        self
    }

    #[must_use]
    pub const fn margin(mut self, insets: bmux_presentation_scene::scene::Insets) -> Self {
        if let Placement::Anchored { margin, .. } = &mut self.placement {
            *margin = insets;
        }
        self
    }

    #[must_use]
    pub const fn z(mut self, z: i32) -> Self {
        self.z = z;
        self
    }

    #[must_use]
    pub const fn layer(mut self, layer: i16) -> Self {
        self.layer = layer;
        self
    }

    #[must_use]
    pub const fn modal(mut self, modal: bool) -> Self {
        self.modal = modal;
        self
    }

    #[must_use]
    pub const fn passive_focus(mut self, passive: bool) -> Self {
        self.passive_focus = passive;
        self
    }

    #[must_use]
    pub const fn opaque(mut self, opaque: bool) -> Self {
        self.opaque = opaque;
        self
    }
}

/// What an interactive element does with input, and how the host paints its
/// interaction states.
pub struct Interaction<Msg> {
    pub id: Option<String>,
    pub on_click: Option<Msg>,
    pub on_activate: Option<Msg>,
    pub on_double_click: Option<Msg>,
    pub on_right_click: Option<Msg>,
    pub on_scroll: Option<ScrollHandler<Msg>>,
    pub on_key: Option<KeyHandler<Msg>>,
    pub on_pointer: Option<PointerHandler<Msg>>,
    pub on_paste: Option<PasteHandler<Msg>>,
    pub on_focus_lost: Option<Msg>,
    pub focus_on_hover: bool,
    pub states: PluginSurfaceRegionStates,
    pub focusable: bool,
    pub cursor: PluginSurfaceCursor,
}

impl<Msg> Default for Interaction<Msg> {
    fn default() -> Self {
        Self {
            id: None,
            on_click: None,
            on_activate: None,
            on_double_click: None,
            on_right_click: None,
            on_scroll: None,
            on_key: None,
            on_pointer: None,
            on_paste: None,
            on_focus_lost: None,
            focus_on_hover: false,
            states: PluginSurfaceRegionStates::default(),
            focusable: false,
            cursor: PluginSurfaceCursor::Pointer,
        }
    }
}

/// Content updated without re-running the view: a [`LiveHandle`] patches it
/// straight into the published surface.
#[derive(Clone, Default)]
pub struct LiveHandle {
    pub inner: Arc<Mutex<LiveState>>,
}

#[derive(Default)]
pub struct LiveState {
    pub key: String,
    /// Where the view last placed it (surface-local).
    pub origin: Option<(u16, u16)>,
    /// Its items, in its own coordinates.
    pub ops: Vec<RenderOp>,
    /// The links its ops name.
    pub links: RenderLinks,
    /// Patches waiting to be published.
    pub dirty: bool,
}

impl LiveHandle {
    /// A handle whose items are keyed under `key` (unique within the view).
    #[must_use]
    pub fn new(key: impl Into<String>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(LiveState {
                key: key.into(),
                ..LiveState::default()
            })),
        }
    }

    /// Replace what the handle shows (ops in its own coordinates). The runtime
    /// publishes it on its next flush without running the view.
    pub fn set(&self, ops: Vec<RenderOp>) {
        self.set_linked(ops, RenderLinks::new());
    }

    /// [`Self::set`], with the links the ops' styles name.
    pub fn set_linked(&self, ops: Vec<RenderOp>, links: RenderLinks) {
        if let Ok(mut state) = self.inner.lock() {
            state.ops = ops;
            state.links = links;
            state.dirty = true;
        }
    }
}

enum Kind<Msg> {
    Empty,
    Text(Vec<RenderTextSpan>),
    Row(Vec<Element<Msg>>),
    Column(Vec<Element<Msg>>),
    Stack(Vec<Element<Msg>>),
    Canvas(Vec<RenderOp>),
    /// A picture a native presenter draws over the cells painted before it.
    Picture(PictureDraw),
    /// Live content the host composes in the element's cells.
    Embed {
        content: switchy_uuid::Uuid,
        interactive: bool,
        source: EmbedSource,
    },
    Lazy {
        deps: u64,
        build: Box<dyn FnOnce() -> Element<Msg> + Send>,
    },
    /// A lazy subtree built this frame (its memo was stale).
    Built {
        deps: u64,
        child: Box<Element<Msg>>,
    },
    Live(LiveHandle),
    Layer {
        layer: Layer,
        child: Box<Element<Msg>>,
    },
    /// Children at fixed cells of the element (relative to its content area).
    Place(Vec<(ExtensionRect, Element<Msg>)>),
    /// `count` rows of `row_height`, scrolled down `offset` rows; only the
    /// rows in view are built.
    Virtual {
        count: usize,
        row_height: u16,
        offset: usize,
        build: RowBuilder<Msg>,
    },
}

/// One node of a view.
pub struct Element<Msg> {
    kind: Kind<Msg>,
    key: Option<String>,
    width: Length,
    height: Length,
    padding: Insets,
    background: Option<RenderStyle>,
    interaction: Option<Interaction<Msg>>,
    /// Where the terminal cursor shows, in the element's cells.
    caret: Option<(u16, u16)>,
    /// What the element is, for assistive tools and automation ("tab", "button").
    role: Option<String>,
    /// Selection and semantics a painted component produced (surface cells).
    metadata: Option<Box<PaintedMetadata>>,
    /// The links the element's styles name.
    links: RenderLinks,
}

impl<Msg> Element<Msg> {
    fn of(kind: Kind<Msg>) -> Self {
        Self {
            kind,
            key: None,
            width: Length::Auto,
            height: Length::Auto,
            padding: Insets::default(),
            background: None,
            interaction: None,
            caret: None,
            role: None,
            metadata: None,
            links: RenderLinks::new(),
        }
    }

    /// Nothing (it still takes the size it is given).
    #[must_use]
    pub fn empty() -> Self {
        Self::of(Kind::Empty)
    }

    /// One line of text in one style.
    #[must_use]
    pub fn text(text: impl Into<String>, style: RenderStyle) -> Self {
        Self::of(Kind::Text(vec![RenderTextSpan::new(text, style)]))
    }

    /// One line of differently styled spans.
    #[must_use]
    pub fn spans(spans: Vec<RenderTextSpan>) -> Self {
        Self::of(Kind::Text(spans))
    }

    #[must_use]
    pub fn row(children: Vec<Self>) -> Self {
        Self::of(Kind::Row(children))
    }

    #[must_use]
    pub fn column(children: Vec<Self>) -> Self {
        Self::of(Kind::Column(children))
    }

    /// Children painted over each other, each over the whole area.
    #[must_use]
    pub fn stack(children: Vec<Self>) -> Self {
        Self::of(Kind::Stack(children))
    }

    /// Custom drawing: `ops` in the element's own coordinates, clipped to it.
    #[must_use]
    pub fn canvas(ops: Vec<RenderOp>) -> Self {
        Self::of(Kind::Canvas(ops))
    }

    /// A projected picture a presenter that draws pictures itself (a GPU window) draws over
    /// the cells painted before it, which hold its fallback; every other presenter shows those
    /// cells. `draw` is in the element's own coordinates and shows only inside it. It paints no
    /// cells and takes no input: hit regions, focus and selection stay those of the cells.
    ///
    /// [`crate::tui::component_for`] produces these for a component's projected pictures; a
    /// UI publishes them only to hosts that negotiated pictures (see
    /// [`crate::UiRuntime::set_picture_capabilities`]).
    #[must_use]
    pub fn picture(draw: PictureDraw) -> Self {
        Self::of(Kind::Picture(draw))
    }

    /// Live terminal content shown in the element's cells.
    ///
    /// It is the grid of `content` (a pane, or a terminal the plugin runs),
    /// composed by the host as it composes panes, so it costs what a pane
    /// costs and keeps its cursor, colors and graphics. It takes the space it
    /// is given (give it a size); the content keeps its own size, so whoever
    /// runs it sizes it to the element. Content the layout already shows is
    /// not shown again.
    #[must_use]
    pub fn embed(content: switchy_uuid::Uuid) -> Self {
        Self::of(Kind::Embed {
            content,
            interactive: false,
            source: EmbedSource::Pane,
        })
    }

    /// A terminal this plugin drives itself, shown in the element's cells:
    /// the plugin publishes the terminal's output as it would write it to a
    /// tty ([`crate::terminal_output`] frames on its
    /// `<plugin id>/terminal-output` stream) and the host emulates it, with
    /// colors, cursor and scrollback, as it emulates panes. `content` names
    /// it among the plugin's terminals. With [`Self::interactive`], the keys
    /// typed into it come back on `<plugin id>/terminal-output/input`.
    #[must_use]
    pub fn terminal(content: switchy_uuid::Uuid) -> Self {
        Self::of(Kind::Embed {
            content,
            interactive: false,
            source: EmbedSource::Output,
        })
    }

    /// An embed that takes input: a click focuses it, and keys, paste and the
    /// pointer then reach the content as they reach a pane. Its owner must
    /// share the content's input (`pane-runtime-shared-input-v1`). Has no
    /// effect on other elements.
    #[must_use]
    pub const fn interactive(mut self) -> Self {
        if let Kind::Embed { interactive, .. } = &mut self.kind {
            *interactive = true;
        }
        self
    }

    /// A subtree rebuilt only when `deps` change: while they are the same, the
    /// runtime reuses what it painted last time without calling `build`.
    #[must_use]
    pub fn lazy<D: Hash>(
        key: impl Into<String>,
        deps: &D,
        build: impl FnOnce() -> Self + Send + 'static,
    ) -> Self {
        let mut hasher = std::hash::DefaultHasher::new();
        deps.hash(&mut hasher);
        Self::of(Kind::Lazy {
            deps: hasher.finish(),
            build: Box::new(build),
        })
        .key(key)
    }

    /// `child` shown as its own surface, placed by `layer` and sized by its
    /// content. It takes no space where it appears in the view.
    #[must_use]
    pub fn layer(layer: Layer, child: Self) -> Self {
        Self::of(Kind::Layer {
            layer,
            child: Box::new(child),
        })
    }

    /// Children placed at fixed cells: for UIs whose layout is computed
    /// elsewhere (a projection that already measured everything).
    #[must_use]
    pub fn place(children: Vec<(ExtensionRect, Self)>) -> Self {
        Self::of(Kind::Place(children))
    }

    /// A list of `count` rows, each `row_height` cells tall, scrolled down
    /// `offset` rows: `build` runs only for the rows in view, so a list of
    /// any length costs what the visible rows cost.
    #[must_use]
    pub fn virtual_list(
        count: usize,
        row_height: u16,
        offset: usize,
        build: impl Fn(usize) -> Self + Send + 'static,
    ) -> Self {
        Self::of(Kind::Virtual {
            count,
            row_height: row_height.max(1),
            offset,
            build: Box::new(build),
        })
    }

    /// Content a [`LiveHandle`] updates directly, many times a second if need be.
    #[must_use]
    pub fn live(handle: &LiveHandle) -> Self {
        Self::of(Kind::Live(handle.clone()))
    }

    /// A stable identity for this element's items and region (unique among
    /// its siblings); without one, its position names it.
    #[must_use]
    pub fn key(mut self, key: impl Into<String>) -> Self {
        self.key = Some(key.into());
        self
    }

    #[must_use]
    pub const fn width(mut self, width: Length) -> Self {
        self.width = width;
        self
    }

    #[must_use]
    pub const fn height(mut self, height: Length) -> Self {
        self.height = height;
        self
    }

    /// `Length::Fill` both ways.
    #[must_use]
    pub const fn fill(self) -> Self {
        self.width(Length::Fill).height(Length::Fill)
    }

    #[must_use]
    pub const fn padding(mut self, padding: Insets) -> Self {
        self.padding = padding;
        self
    }

    /// Paint the element's whole area in `style` under its content.
    #[must_use]
    pub const fn background(mut self, style: RenderStyle) -> Self {
        self.background = Some(style);
        self
    }

    fn interaction(&mut self) -> &mut Interaction<Msg> {
        self.interaction.get_or_insert_with(Interaction::default)
    }

    /// Send `msg` when the element is clicked.
    #[must_use]
    pub fn on_click(mut self, msg: Msg) -> Self {
        self.interaction().on_click = Some(msg);
        self
    }

    /// Send `msg` when a left press on the element is released over it, as a
    /// button does: a press that moves off before release does nothing. The
    /// press and release are taken either way.
    #[must_use]
    pub fn on_activate(mut self, msg: Msg) -> Self {
        self.interaction().on_activate = Some(msg);
        self
    }

    /// Send `msg` on a double click (the host counts clicks).
    #[must_use]
    pub fn on_double_click(mut self, msg: Msg) -> Self {
        self.interaction().on_double_click = Some(msg);
        self
    }

    /// Send `msg` on a right click (typically to open a menu).
    #[must_use]
    pub fn on_right_click(mut self, msg: Msg) -> Self {
        self.interaction().on_right_click = Some(msg);
        self
    }

    /// Send a message for any pointer event on the element: presses, drags
    /// (which keep coming here while the button is held, wherever the pointer
    /// goes), releases and moves the host delivers. Clicks and scrolls still
    /// reach their own handlers when this returns `None`.
    #[must_use]
    pub fn on_pointer(
        mut self,
        handler: impl Fn(&Pointer) -> Option<Msg> + Send + Sync + 'static,
    ) -> Self {
        let interaction = self.interaction();
        interaction.on_pointer = Some(Arc::new(handler));
        interaction.states.notify_hover = true;
        self
    }

    /// Send a message with text pasted while the element has focus.
    #[must_use]
    pub fn on_paste(mut self, handler: impl Fn(&str) -> Msg + Send + Sync + 'static) -> Self {
        let interaction = self.interaction();
        interaction.on_paste = Some(Arc::new(handler));
        interaction.focusable = true;
        self
    }

    /// Take keyboard focus when clicked, so keys come to this UI (its
    /// [`PluginUi::key`](crate::PluginUi::key)) even when the element has no
    /// key handler of its own.
    #[must_use]
    pub fn focusable(mut self) -> Self {
        self.interaction().focusable = true;
        self
    }

    /// Send `msg` when the element loses keyboard focus (the user clicked
    /// elsewhere, or focus moved to a pane).
    #[must_use]
    pub fn on_focus_lost(mut self, msg: Msg) -> Self {
        let interaction = self.interaction();
        interaction.on_focus_lost = Some(msg);
        interaction.focusable = true;
        self
    }

    /// Show the terminal cursor at cell (`x`, `y`) of the element: an editor's
    /// caret. The host draws the real cursor, so it blinks and is reported
    /// to accessibility tools like any other.
    #[must_use]
    pub const fn caret(mut self, x: u16, y: u16) -> Self {
        self.caret = Some((x, y));
        self
    }

    /// Send a message for each wheel step over the element.
    #[must_use]
    pub fn on_scroll(mut self, handler: impl Fn(i16) -> Msg + Send + Sync + 'static) -> Self {
        self.interaction().on_scroll = Some(Arc::new(handler));
        self
    }

    /// Take keyboard focus on click, and send a message for each key it takes.
    #[must_use]
    pub fn on_key(mut self, handler: impl Fn(&str) -> Option<Msg> + Send + Sync + 'static) -> Self {
        let interaction = self.interaction();
        interaction.on_key = Some(Arc::new(handler));
        interaction.focusable = true;
        self
    }

    /// How the host paints the element while hovered: no message, no republish.
    #[must_use]
    pub fn hover(mut self, style: StateStyle) -> Self {
        self.interaction().states.hover.push(style);
        self
    }

    /// How the host paints the element while pressed.
    #[must_use]
    pub fn pressed(mut self, style: StateStyle) -> Self {
        self.interaction().states.pressed.push(style);
        self
    }

    /// How the host paints the element while it has keyboard focus.
    #[must_use]
    pub fn focused(mut self, style: StateStyle) -> Self {
        self.interaction().states.focused.push(style);
        self
    }

    /// Text the host shows beside the element while it is hovered.
    #[must_use]
    pub fn tooltip(mut self, text: impl Into<String>) -> Self {
        self.interaction().states.tooltip = Some(text.into());
        self
    }

    /// The pointer shape over the element.
    #[must_use]
    pub fn cursor(mut self, cursor: PluginSurfaceCursor) -> Self {
        self.interaction().cursor = cursor;
        self
    }

    /// What the element is ("tab", "button", "heading"), published as semantic
    /// metadata for assistive tools and automation.
    #[must_use]
    pub fn role(mut self, role: impl Into<String>) -> Self {
        self.role = Some(role.into());
        self
    }

    /// Selection and semantic metadata painted some other way (a `bmux_tui`
    /// component, see [`crate::tui::component`]), in surface cells. It is
    /// published with what the view's own text generates.
    #[must_use]
    pub fn metadata(mut self, selection: SelectionScene, semantics: SemanticScene) -> Self {
        let metadata = self.metadata.get_or_insert_with(Box::default);
        metadata.selection = selection;
        metadata.semantics = semantics;
        self
    }

    /// The links styles in the element (and in the elements within it) name:
    ///
    /// ```
    /// # use bmux_plugin::{RenderLinks, RenderStyle};
    /// # use bmux_plugin_ui::Element;
    /// let mut links = RenderLinks::new();
    /// let docs = links.insert("https://example.com/docs", None);
    /// let element: Element<()> =
    ///     Element::text("docs", RenderStyle::new().underline().linked(docs)).links(links);
    /// ```
    #[must_use]
    pub fn links(mut self, links: RenderLinks) -> Self {
        self.links = links;
        self
    }

    /// The text the fragments of [`Self::metadata`] index into, by content id.
    #[must_use]
    pub fn selection_text(mut self, text: BTreeMap<SelectionContentId, String>) -> Self {
        self.metadata.get_or_insert_with(Box::default).text = text;
        self
    }

    /// With focus-on-hover configured, the pointer resting on the element
    /// gives it keyboard focus, as it does a pane.
    #[must_use]
    pub fn focus_on_hover(mut self) -> Self {
        let interaction = self.interaction();
        interaction.focusable = true;
        interaction.focus_on_hover = true;
        self
    }

    /// Name the element's region (by default its key path).
    #[must_use]
    pub fn id(mut self, id: impl Into<String>) -> Self {
        self.interaction().id = Some(id.into());
        self
    }
}

/// Typed handlers of one painted region.
#[derive(Clone)]
pub struct Handlers<Msg> {
    pub click: Option<Msg>,
    pub activate: Option<Msg>,
    pub double_click: Option<Msg>,
    pub right_click: Option<Msg>,
    pub scroll: Option<ScrollHandler<Msg>>,
    pub key: Option<KeyHandler<Msg>>,
    pub pointer: Option<PointerHandler<Msg>>,
    pub paste: Option<PasteHandler<Msg>>,
    pub focus_lost: Option<Msg>,
    /// The region's area, surface-local, for element-local coordinates.
    pub rect: ExtensionRect,
}

/// Selection and semantic metadata painted outside the element tree (by a
/// `bmux_tui` component), in surface cells, with the text it indexes.
#[derive(Clone, Default)]
pub struct PaintedMetadata {
    pub selection: SelectionScene,
    pub semantics: SemanticScene,
    pub text: BTreeMap<SelectionContentId, String>,
}

/// A layer painted for a view: its own surface's content.
#[derive(Clone)]
pub struct PaintedLayer<Msg> {
    pub layer: Layer,
    pub size: (u16, u16),
    pub painted: Painted<Msg>,
}

/// What painting a view produced.
#[derive(Clone)]
pub struct Painted<Msg> {
    /// Keyed ops, surface-local.
    /// Ops in paint order, each with the key path of the element that painted
    /// it. The runtime orders their published keys the same way, since the
    /// host paints a surface's items in key order.
    pub items: Vec<(String, RenderLayerItem)>,
    pub regions: Vec<PluginSurfaceRegion>,
    pub handlers: BTreeMap<String, Handlers<Msg>>,
    /// Text by selection id, with the area it is shown in.
    pub text: Vec<(String, ExtensionRect, String)>,
    pub live: Vec<LiveHandle>,
    /// Layers, each its own surface.
    pub layers: Vec<PaintedLayer<Msg>>,
    /// Where the terminal cursor shows, surface-local.
    pub caret: Option<(u16, u16)>,
    /// Semantic regions: id, area and role.
    pub roles: Vec<(String, ExtensionRect, String)>,
    /// Metadata painted components produced.
    pub metadata: Vec<PaintedMetadata>,
    /// The links the items' styles name.
    pub links: RenderLinks,
}

impl<Msg> Painted<Msg> {
    pub fn extend(&mut self, other: Self) {
        let painted = self.items.len();
        self.items.extend(other.items);
        self.join_links(&other.links, painted);
        self.regions.extend(other.regions);
        self.handlers.extend(other.handlers);
        self.text.extend(other.text);
        self.live.extend(other.live);
        self.layers.extend(other.layers);
        self.roles.extend(other.roles);
        self.metadata.extend(other.metadata);
        if other.caret.is_some() {
            self.caret = other.caret;
        }
    }

    /// Hold `links`, which the items from `painted` on came with. One that cannot be held
    /// leaves them unlinked.
    fn join_links(&mut self, links: &RenderLinks, painted: usize) {
        let refused = self.links.join(links);
        if refused.is_empty() {
            return;
        }
        for op in self.items[painted..]
            .iter_mut()
            .filter_map(|(_, item)| item.as_op_mut())
        {
            op.unlink(|key| refused.contains(&key));
        }
    }
}

impl<Msg> Default for Painted<Msg> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            regions: Vec::new(),
            handlers: BTreeMap::new(),
            text: Vec::new(),
            live: Vec::new(),
            layers: Vec::new(),
            caret: None,
            roles: Vec::new(),
            metadata: Vec::new(),
            links: RenderLinks::new(),
        }
    }
}

/// What a lazy subtree painted, reused while its deps and area are the same.
pub struct LazyMemo<Msg> {
    pub deps: u64,
    pub rect: ExtensionRect,
    pub size: (u16, u16),
    pub painted: Painted<Msg>,
}

/// Lazy subtrees' memos, by key path. Kept by the runtime between frames;
/// memos not used in a frame are dropped.
pub struct LazyCache<Msg> {
    pub memos: BTreeMap<String, LazyMemo<Msg>>,
    pub used: std::collections::BTreeSet<String>,
}

impl<Msg> Default for LazyCache<Msg> {
    fn default() -> Self {
        Self {
            memos: BTreeMap::new(),
            used: std::collections::BTreeSet::new(),
        }
    }
}

const fn shrink(rect: ExtensionRect, insets: Insets) -> ExtensionRect {
    let horizontal = insets.left.saturating_add(insets.right);
    let vertical = insets.top.saturating_add(insets.bottom);
    ExtensionRect::new(
        rect.x.saturating_add(insets.left),
        rect.y.saturating_add(insets.top),
        rect.w.saturating_sub(horizontal),
        rect.h.saturating_sub(vertical),
    )
}

fn spans_width(spans: &[RenderTextSpan]) -> u16 {
    spans.iter().fold(0, |width, span| {
        width.saturating_add(render_text_width_u16(&span.text))
    })
}

impl<Msg: Clone> Element<Msg> {
    /// Build every lazy subtree whose memo cannot be reused (its deps changed,
    /// or it has none), so it can be measured; the others stay unbuilt.
    pub fn expand(&mut self, cache: &LazyCache<Msg>, path: &str) {
        match &mut self.kind {
            Kind::Row(children) | Kind::Column(children) | Kind::Stack(children) => {
                for (index, child) in children.iter_mut().enumerate() {
                    let child_path = child_path(path, child, index);
                    child.expand(cache, &child_path);
                }
            }
            Kind::Lazy { deps, .. } => {
                let deps = *deps;
                if cache.memos.get(path).is_some_and(|memo| memo.deps == deps) {
                    return;
                }
                let Kind::Lazy { build, .. } = std::mem::replace(&mut self.kind, Kind::Empty)
                else {
                    return;
                };
                let mut child = build();
                child.expand(cache, path);
                self.kind = Kind::Built {
                    deps,
                    child: Box::new(child),
                };
            }
            Kind::Built { child, .. } | Kind::Layer { child, .. } => child.expand(cache, path),
            Kind::Place(children) => {
                for (index, (_, child)) in children.iter_mut().enumerate() {
                    let child_path = child_path(path, child, index);
                    child.expand(cache, &child_path);
                }
            }
            Kind::Empty
            | Kind::Text(_)
            | Kind::Canvas(_)
            | Kind::Picture(_)
            | Kind::Embed { .. }
            | Kind::Live(_)
            | Kind::Virtual { .. } => {}
        }
    }

    /// The size the element needs (its fixed sizes, else its content's).
    pub fn measure(&self, cache: &LazyCache<Msg>) -> (u16, u16) {
        self.natural(cache, "")
    }

    fn natural(&self, cache: &LazyCache<Msg>, path: &str) -> (u16, u16) {
        let content = match &self.kind {
            Kind::Empty
            | Kind::Canvas(_)
            | Kind::Picture(_)
            | Kind::Embed { .. }
            | Kind::Live(_)
            | Kind::Layer { .. } => (0, 0),
            Kind::Virtual {
                count, row_height, ..
            } => (
                0,
                u16::try_from(*count)
                    .unwrap_or(u16::MAX)
                    .saturating_mul(*row_height),
            ),
            Kind::Text(spans) => (spans_width(spans), 1),
            Kind::Row(children) => {
                children
                    .iter()
                    .enumerate()
                    .fold((0_u16, 0_u16), |(w, h), (index, child)| {
                        let (cw, ch) = child.natural(cache, &child_path(path, child, index));
                        (w.saturating_add(cw), h.max(ch))
                    })
            }
            Kind::Column(children) => {
                children
                    .iter()
                    .enumerate()
                    .fold((0_u16, 0_u16), |(w, h), (index, child)| {
                        let (cw, ch) = child.natural(cache, &child_path(path, child, index));
                        (w.max(cw), h.saturating_add(ch))
                    })
            }
            Kind::Stack(children) => {
                children
                    .iter()
                    .enumerate()
                    .fold((0_u16, 0_u16), |(w, h), (index, child)| {
                        let (cw, ch) = child.natural(cache, &child_path(path, child, index));
                        (w.max(cw), h.max(ch))
                    })
            }
            Kind::Place(children) => children.iter().fold((0, 0), |(w, h), (rect, _)| {
                (w.max(rect.right()), h.max(rect.bottom()))
            }),
            Kind::Lazy { deps, .. } => cache
                .memos
                .get(path)
                .filter(|memo| memo.deps == *deps)
                .map_or((0, 0), |memo| memo.size),
            Kind::Built { child, .. } => child.natural(cache, path),
        };
        let pad = (
            self.padding.left.saturating_add(self.padding.right),
            self.padding.top.saturating_add(self.padding.bottom),
        );
        let axis = |length: Length, content: u16, pad: u16| match length {
            Length::Cells(cells) => cells,
            Length::Auto | Length::Fill => content.saturating_add(pad),
        };
        (
            axis(self.width, content.0, pad.0),
            axis(self.height, content.1, pad.1),
        )
    }

    /// Paint into `rect` (surface-local), naming items under `path`.
    pub fn paint(
        mut self,
        rect: ExtensionRect,
        path: &str,
        cache: &mut LazyCache<Msg>,
        out: &mut Painted<Msg>,
    ) {
        let links = std::mem::take(&mut self.links);
        if links.is_empty() {
            self.paint_content(rect, path, cache, out);
            return;
        }
        // A layer inside is a surface of its own, which carries the links it names itself.
        let (painted, layers) = (out.items.len(), out.layers.len());
        self.paint_content(rect, path, cache, out);
        out.join_links(&links, painted);
        for layer in &mut out.layers[layers..] {
            layer.painted.join_links(&links, 0);
        }
    }

    fn paint_content(
        self,
        rect: ExtensionRect,
        path: &str,
        cache: &mut LazyCache<Msg>,
        out: &mut Painted<Msg>,
    ) {
        // A layer takes no space in its parent: it paints at its own size.
        if let Kind::Layer { layer, child } = self.kind {
            paint_layer(layer, *child, path, cache, out);
            return;
        }
        if rect.w == 0 || rect.h == 0 {
            // Nothing of it shows, but layers inside it are surfaces of their own.
            self.paint_layers(path, cache, out);
            return;
        }
        if let Some(style) = self.background {
            out.items.push((
                format!("{path}#bg"),
                RenderLayerItem::Op(RenderOp::ClearRect { rect, style }),
            ));
        }
        if let Some(interaction) = self.interaction {
            paint_interaction(interaction, rect, path, out);
        }
        if let Some(role) = self.role {
            out.roles.push((path.to_owned(), rect, role));
        }
        if let Some(metadata) = self.metadata {
            out.metadata.push(*metadata);
        }
        if let Some((x, y)) = self.caret
            && x < rect.w
            && y < rect.h
        {
            out.caret = Some((rect.x.saturating_add(x), rect.y.saturating_add(y)));
        }
        let inner = shrink(rect, self.padding);
        match self.kind {
            Kind::Empty => {}
            Kind::Text(spans) => paint_text(&spans, inner, path, out),
            Kind::Embed {
                content,
                interactive,
                source,
            } => out.items.push((
                format!("{path}#embed"),
                RenderLayerItem::Embed(ContentEmbed {
                    rect: inner,
                    content,
                    interactive,
                    source,
                }),
            )),
            Kind::Canvas(ops) => {
                for (index, op) in ops.into_iter().enumerate() {
                    if let Some(op) = offset_clipped(op, inner) {
                        out.items
                            .push((format!("{path}#{index}"), RenderLayerItem::Op(op)));
                    }
                }
            }
            Kind::Picture(draw) => {
                if let Some(draw) = picture_within(&draw, inner) {
                    let item = RenderLayerItem::Picture(Box::new(draw));
                    out.items.push((format!("{path}#picture"), item));
                }
            }
            Kind::Live(handle) => {
                if let Ok(mut state) = handle.inner.lock() {
                    state.origin = Some((inner.x, inner.y));
                    state.dirty = true;
                }
                out.live.push(handle);
            }
            Kind::Row(children) => layout_line(children, inner, path, true, cache, out),
            Kind::Column(children) => layout_line(children, inner, path, false, cache, out),
            Kind::Stack(children) => {
                for (index, child) in children.into_iter().enumerate() {
                    let child_path = child_path(path, &child, index);
                    child.paint(inner, &child_path, cache, out);
                }
            }
            Kind::Lazy { deps, build } => {
                cache.used.insert(path.to_owned());
                if let Some(memo) = cache
                    .memos
                    .get(path)
                    .filter(|memo| memo.deps == deps && memo.rect == inner)
                {
                    out.extend(memo.painted.clone());
                    return;
                }
                let mut child = build();
                child.expand(cache, path);
                paint_built(deps, child, inner, path, cache, out);
            }
            Kind::Built { deps, child } => paint_built(deps, *child, inner, path, cache, out),
            Kind::Layer { .. } => unreachable!("layers are painted before layout"),
            Kind::Place(children) => paint_placed(children, inner, path, cache, out),
            Kind::Virtual {
                count,
                row_height,
                offset,
                build,
            } => paint_rows(count, row_height, offset, &*build, inner, path, cache, out),
        }
    }
}

/// The region `interaction` declares over `rect`, and its handlers.
fn paint_interaction<Msg>(
    interaction: Interaction<Msg>,
    rect: ExtensionRect,
    path: &str,
    out: &mut Painted<Msg>,
) {
    let id = interaction.id.clone().unwrap_or_else(|| path.to_owned());
    let mut region = PluginSurfaceRegion::new(id.clone(), rect).states(interaction.states);
    if interaction.focusable {
        region = region.focusable(interaction.cursor);
    } else {
        region.cursor = interaction.cursor;
    }
    if interaction.focus_on_hover {
        region = region.focus_on_hover();
    }
    out.regions.push(region);
    out.handlers.insert(
        id,
        Handlers {
            click: interaction.on_click,
            activate: interaction.on_activate,
            double_click: interaction.on_double_click,
            right_click: interaction.on_right_click,
            scroll: interaction.on_scroll,
            key: interaction.on_key,
            pointer: interaction.on_pointer,
            paste: interaction.on_paste,
            focus_lost: interaction.on_focus_lost,
            rect,
        },
    );
}

/// Paint children at their cells of `inner`, clipped to it.
fn paint_placed<Msg: Clone>(
    children: Vec<(ExtensionRect, Element<Msg>)>,
    inner: ExtensionRect,
    path: &str,
    cache: &mut LazyCache<Msg>,
    out: &mut Painted<Msg>,
) {
    for (index, (at, child)) in children.into_iter().enumerate() {
        let child_path = child_path(path, &child, index);
        let x = inner.x.saturating_add(at.x);
        let y = inner.y.saturating_add(at.y);
        let w = at.w.min(inner.right().saturating_sub(x));
        let h = at.h.min(inner.bottom().saturating_sub(y));
        child.paint(ExtensionRect::new(x, y, w, h), &child_path, cache, out);
    }
}

/// Paint `child` as a layer: its own surface, sized by its content.
fn paint_layer<Msg: Clone>(
    layer: Layer,
    child: Element<Msg>,
    path: &str,
    cache: &mut LazyCache<Msg>,
    out: &mut Painted<Msg>,
) {
    let size = layer.size.unwrap_or_else(|| child.natural(cache, path));
    let mut painted = Painted::default();
    child.paint(
        ExtensionRect::new(0, 0, size.0, size.1),
        path,
        cache,
        &mut painted,
    );
    // Layers inside a layer are surfaces of their own too.
    let nested = std::mem::take(&mut painted.layers);
    out.layers.push(PaintedLayer {
        layer,
        size,
        painted,
    });
    out.layers.extend(nested);
}

/// Paint the rows of a virtual list that fall inside `inner`.
#[allow(clippy::too_many_arguments)] // A virtual list's fields plus the paint context.
fn paint_rows<Msg: Clone>(
    count: usize,
    row_height: u16,
    offset: usize,
    build: &(dyn Fn(usize) -> Element<Msg> + Send),
    inner: ExtensionRect,
    path: &str,
    cache: &mut LazyCache<Msg>,
    out: &mut Painted<Msg>,
) {
    let shown = usize::from(inner.h / row_height + u16::from(!inner.h.is_multiple_of(row_height)));
    for index in offset..count.min(offset.saturating_add(shown)) {
        let row = u16::try_from(index - offset).unwrap_or(u16::MAX);
        let y = inner.y.saturating_add(row.saturating_mul(row_height));
        let height = row_height.min(inner.bottom().saturating_sub(y));
        let child = build(index);
        let child_path = child
            .key
            .as_ref()
            .map_or_else(|| format!("{path}/{index}"), |key| format!("{path}/{key}"));
        child.paint(
            ExtensionRect::new(inner.x, y, inner.w, height),
            &child_path,
            cache,
            out,
        );
    }
}

impl<Msg: Clone> Element<Msg> {
    /// Paint only the layers inside this element (which itself takes no space).
    fn paint_layers(self, path: &str, cache: &mut LazyCache<Msg>, out: &mut Painted<Msg>) {
        let children: Vec<Self> = match self.kind {
            Kind::Layer { layer, child } => {
                paint_layer(layer, *child, path, cache, out);
                return;
            }
            Kind::Row(children) | Kind::Column(children) | Kind::Stack(children) => children,
            Kind::Place(children) => children.into_iter().map(|(_, child)| child).collect(),
            Kind::Built { child, .. } => vec![*child],
            Kind::Empty
            | Kind::Text(_)
            | Kind::Canvas(_)
            | Kind::Picture(_)
            | Kind::Embed { .. }
            | Kind::Live(_)
            | Kind::Lazy { .. }
            | Kind::Virtual { .. } => return,
        };
        for (index, child) in children.into_iter().enumerate() {
            let child_path = child_path(path, &child, index);
            child.paint_layers(&child_path, cache, out);
        }
    }
}

/// Paint a freshly built lazy subtree and remember what it painted.
fn paint_built<Msg: Clone>(
    deps: u64,
    child: Element<Msg>,
    inner: ExtensionRect,
    path: &str,
    cache: &mut LazyCache<Msg>,
    out: &mut Painted<Msg>,
) {
    cache.used.insert(path.to_owned());
    let size = child.natural(cache, path);
    let mut painted = Painted::default();
    child.paint(inner, path, cache, &mut painted);
    out.extend(painted.clone());
    cache.memos.insert(
        path.to_owned(),
        LazyMemo {
            deps,
            rect: inner,
            size,
            painted,
        },
    );
}

fn child_path<Msg>(path: &str, child: &Element<Msg>, index: usize) -> String {
    child
        .key
        .as_ref()
        .map_or_else(|| format!("{path}/{index}"), |key| format!("{path}/{key}"))
}

/// Place `children` along a row (`horizontal`) or a column inside `rect`.
fn layout_line<Msg: Clone>(
    children: Vec<Element<Msg>>,
    rect: ExtensionRect,
    path: &str,
    horizontal: bool,
    cache: &mut LazyCache<Msg>,
    out: &mut Painted<Msg>,
) {
    let along = |size: (u16, u16)| if horizontal { size.0 } else { size.1 };
    let main = if horizontal { rect.w } else { rect.h };
    let paths = children
        .iter()
        .enumerate()
        .map(|(index, child)| child_path(path, child, index))
        .collect::<Vec<_>>();
    let fixed = children
        .iter()
        .zip(&paths)
        .map(|(child, path)| {
            let length = if horizontal {
                child.width
            } else {
                child.height
            };
            (length != Length::Fill).then(|| along(child.natural(cache, path)))
        })
        .collect::<Vec<_>>();
    let used = fixed
        .iter()
        .flatten()
        .fold(0_u16, |sum, size| sum.saturating_add(*size));
    let fills =
        u16::try_from(fixed.iter().filter(|size| size.is_none()).count()).unwrap_or(u16::MAX);
    let left = main.saturating_sub(used);
    let mut fill_index = 0;
    let mut offset = 0_u16;
    for ((child, path), fixed) in children.into_iter().zip(paths).zip(fixed) {
        let size = fixed.unwrap_or_else(|| {
            // Fill shares split what is left; the first ones take the remainder.
            let share = left / fills.max(1) + u16::from(fill_index < left % fills.max(1));
            fill_index += 1;
            share
        });
        let size = size.min(main.saturating_sub(offset));
        let child_rect = if horizontal {
            ExtensionRect::new(rect.x.saturating_add(offset), rect.y, size, rect.h)
        } else {
            ExtensionRect::new(rect.x, rect.y.saturating_add(offset), rect.w, size)
        };
        child.paint(child_rect, &path, cache, out);
        offset = offset.saturating_add(size);
    }
}

fn paint_text<Msg>(
    spans: &[RenderTextSpan],
    rect: ExtensionRect,
    path: &str,
    out: &mut Painted<Msg>,
) {
    let mut column = rect.x;
    let clip = ExtensionRect::new(rect.x, rect.y, rect.w, 1);
    let mut shown = String::new();
    for (index, span) in spans.iter().enumerate() {
        if let Some((x, text)) = clip_render_text_run_to_rect(column, &span.text, clip) {
            shown.push_str(&text);
            out.items.push((
                format!("{path}#{index}"),
                RenderLayerItem::Op(RenderOp::text_run(x, rect.y, text, span.style)),
            ));
        }
        column = column.saturating_add(render_text_width_u16(&span.text));
    }
    if !shown.trim().is_empty() {
        let width = render_text_width_u16(&shown).min(rect.w);
        out.text.push((
            path.to_owned(),
            ExtensionRect::new(rect.x, rect.y, width, 1),
            shown,
        ));
    }
}

/// `draw` (in `area`'s own coordinates) moved into `area`, showing only inside it; `None`
/// when it shows nowhere there.
fn picture_within(draw: &PictureDraw, area: ExtensionRect) -> Option<PictureDraw> {
    let mut moved = draw.offset(i32::from(area.x), i32::from(area.y))?;
    moved.shown.retain_mut(|run| {
        let x = run.x.max(area.x);
        let right = run.right().min(area.right());
        if run.y < area.y || run.y >= area.bottom() || x >= right {
            return false;
        }
        *run = ExtensionRect::new(x, run.y, right - x, 1);
        true
    });
    (!moved.shown.is_empty()).then_some(moved)
}

/// `op` (in `area`'s coordinates) moved to surface coordinates, if any of it
/// falls inside `area`.
pub fn offset_clipped(op: RenderOp, area: ExtensionRect) -> Option<RenderOp> {
    let at = |x: u16, y: u16| (area.x.saturating_add(x), area.y.saturating_add(y));
    let inside = |rect: ExtensionRect| {
        let (x, y) = at(rect.x, rect.y);
        let right = x.saturating_add(rect.w).min(area.right());
        let bottom = y.saturating_add(rect.h).min(area.bottom());
        (x < right && y < bottom).then(|| ExtensionRect::new(x, y, right - x, bottom - y))
    };
    match op {
        RenderOp::TextRun { x, y, text, style } => {
            let (x, y) = at(x, y);
            if y >= area.bottom() {
                return None;
            }
            let (x, text) = clip_render_text_run_to_rect(x, &text, area)?;
            Some(RenderOp::TextRun { x, y, text, style })
        }
        RenderOp::ClearRect { rect, style } => Some(RenderOp::ClearRect {
            rect: inside(rect)?,
            style,
        }),
        RenderOp::FillRect { rect, ch, style } => Some(RenderOp::FillRect {
            rect: inside(rect)?,
            ch,
            style,
        }),
        RenderOp::EraseRowSegment { x, y, width, style } => {
            let rect = inside(ExtensionRect::new(x, y, width, 1))?;
            Some(RenderOp::EraseRowSegment {
                x: rect.x,
                y: rect.y,
                width: rect.w,
                style,
            })
        }
        RenderOp::Border {
            rect,
            glyphs,
            style,
        } => Some(RenderOp::Border {
            rect: inside(rect)?,
            glyphs,
            style,
        }),
        RenderOp::StyledText { x, y, spans } => {
            let (x, y) = at(x, y);
            (y < area.bottom()).then_some(RenderOp::StyledText { x, y, spans })
        }
        RenderOp::CellGrid { x, y, rows } => {
            let (x, y) = at(x, y);
            Some(RenderOp::CellGrid { x, y, rows })
        }
        RenderOp::Cells(mut block) => {
            let (x, y) = at(block.x, block.y);
            block.x = x;
            block.y = y;
            Some(RenderOp::Cells(block))
        }
    }
}
