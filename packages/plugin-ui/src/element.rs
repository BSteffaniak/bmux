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
use std::sync::{Arc, Mutex};

use bmux_plugin::surface::{PluginSurfaceCursor, PluginSurfaceRegion, PluginSurfaceRegionStates};
use bmux_plugin::{ExtensionRect, RenderOp, RenderStyle, RenderTextSpan};
use bmux_presentation_scene::{StateStyle, clip_render_text_run_to_rect, render_text_width_u16};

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

/// What an interactive element does with input, and how the host paints its
/// interaction states.
pub struct Interaction<Msg> {
    pub id: Option<String>,
    pub on_click: Option<Msg>,
    pub on_double_click: Option<Msg>,
    pub on_scroll: Option<ScrollHandler<Msg>>,
    pub on_key: Option<KeyHandler<Msg>>,
    pub states: PluginSurfaceRegionStates,
    pub focusable: bool,
    pub cursor: PluginSurfaceCursor,
}

impl<Msg> Default for Interaction<Msg> {
    fn default() -> Self {
        Self {
            id: None,
            on_click: None,
            on_double_click: None,
            on_scroll: None,
            on_key: None,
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
        if let Ok(mut state) = self.inner.lock() {
            state.ops = ops;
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

    /// Send `msg` on a double click (the host counts clicks).
    #[must_use]
    pub fn on_double_click(mut self, msg: Msg) -> Self {
        self.interaction().on_double_click = Some(msg);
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
    pub double_click: Option<Msg>,
    pub scroll: Option<ScrollHandler<Msg>>,
    pub key: Option<KeyHandler<Msg>>,
}

/// What painting a view produced.
#[derive(Clone)]
pub struct Painted<Msg> {
    /// Keyed ops, surface-local.
    pub items: BTreeMap<String, RenderOp>,
    pub regions: Vec<PluginSurfaceRegion>,
    pub handlers: BTreeMap<String, Handlers<Msg>>,
    /// Text by selection id, with the area it is shown in.
    pub text: Vec<(String, ExtensionRect, String)>,
    pub live: Vec<LiveHandle>,
}

impl<Msg> Painted<Msg> {
    pub fn extend(&mut self, other: Self) {
        self.items.extend(other.items);
        self.regions.extend(other.regions);
        self.handlers.extend(other.handlers);
        self.text.extend(other.text);
        self.live.extend(other.live);
    }
}

impl<Msg> Default for Painted<Msg> {
    fn default() -> Self {
        Self {
            items: BTreeMap::new(),
            regions: Vec::new(),
            handlers: BTreeMap::new(),
            text: Vec::new(),
            live: Vec::new(),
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
            Kind::Built { child, .. } => child.expand(cache, path),
            Kind::Empty | Kind::Text(_) | Kind::Canvas(_) | Kind::Live(_) => {}
        }
    }

    fn natural(&self, cache: &LazyCache<Msg>, path: &str) -> (u16, u16) {
        let content = match &self.kind {
            Kind::Empty | Kind::Canvas(_) | Kind::Live(_) => (0, 0),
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
        self,
        rect: ExtensionRect,
        path: &str,
        cache: &mut LazyCache<Msg>,
        out: &mut Painted<Msg>,
    ) {
        if rect.w == 0 || rect.h == 0 {
            return;
        }
        if let Some(style) = self.background {
            out.items
                .insert(format!("{path}#bg"), RenderOp::ClearRect { rect, style });
        }
        if let Some(interaction) = self.interaction {
            let id = interaction.id.clone().unwrap_or_else(|| path.to_owned());
            let mut region = PluginSurfaceRegion::new(id.clone(), rect).states(interaction.states);
            if interaction.focusable {
                region = region.focusable(interaction.cursor);
            } else {
                region.cursor = interaction.cursor;
            }
            out.regions.push(region);
            out.handlers.insert(
                id,
                Handlers {
                    click: interaction.on_click,
                    double_click: interaction.on_double_click,
                    scroll: interaction.on_scroll,
                    key: interaction.on_key,
                },
            );
        }
        let inner = shrink(rect, self.padding);
        match self.kind {
            Kind::Empty => {}
            Kind::Text(spans) => paint_text(&spans, inner, path, out),
            Kind::Canvas(ops) => {
                for (index, op) in ops.into_iter().enumerate() {
                    if let Some(op) = offset_clipped(op, inner) {
                        out.items.insert(format!("{path}#{index}"), op);
                    }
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
            out.items.insert(
                format!("{path}#{index}"),
                RenderOp::text_run(x, rect.y, text, span.style),
            );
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
