//! The native backend: the owned engine crates behind every seam.
//!
//! * **DOM.** `bmux_html_parser` builds a `bmux_dom` arena ([`dom::NativeDom`] is the `Dom`
//!   seam). When scripts run, the parse pauses at each parser-inserted `</script>` so the
//!   script engine can run it (and `document.write` into the parser) before parsing goes on.
//! * **Style.** A `bmux_css` `Stylist` over the user-agent sheet, the cell sheet, `<style>`,
//!   `<link rel=stylesheet>` (through the [`AssetLoader`]) and `style` attributes, restyled
//!   incrementally from `bmux_dom` invalidations ([`style`]).
//! * **Layout.** `bmux_layout` over the DOM and styles ([`source`]), measured by `bmux_text`
//!   with a cell font, in CSS px with the viewport's cell size, then snapped to cells.
//! * **Paint.** The snapped fragment tree projected into a [`LayoutSnapshot`] ([`paint`]).
//!
//! Script geometry (`getBoundingClientRect` and friends) reads the unsnapped fragment tree,
//! so scripts see real pixel geometry.

mod counters;
mod dom;
mod fonts;
mod image_source;
mod images;
mod paint;
mod parse;
mod pool;
pub mod preload;
mod print;
mod reconcile;
mod scroll;
pub mod sheets;
mod source;
mod style;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use bmux_css::properties::ComputedValues;
use bmux_css::properties::keywords::PointerEvents;
use bmux_css::properties::values::Display;
use bmux_dom::NodeId as Id;
use bmux_layout::geom::{AvailableSpace, Point, Size};
use bmux_layout::input::{NodeKey, ReplacedContent};
use bmux_layout::snap::CellSize;
use bmux_layout::text::{FontMetrics, TextMeasurer, TextSegment};
use bmux_layout::text_engine::{ShapeCache, TextEngineMeasurer};
use bmux_layout::tree::{FragmentTree, ScrollState};
use bmux_layout::{LayoutTree, StyleChange};
use bmux_text::font::MonospaceFont;

pub use self::dom::NativeDom;
use self::dom::ext;
use self::image_source::{ImageSource, image_source};
pub use self::images::Image;
use self::images::{Images, Wish};
use self::parse::PausingParser;
use self::style::{Generated, Styles, generated_key};
use crate::assets::AssetLoader;
use crate::early::Source;
use crate::models::{
    CellPoint, CellRect, ComputedStyle, Dirty, DispatchFlags, DispatchInit, DispatchStep,
    ErrorKind, EventTargetId, HtmlError, IslandId, LayoutSnapshot, ListenOptions, NodeId, NodeInit,
    PixelSize, QualifiedAttribute, RasterImage, Rgba, SnapshotOffsets, SnapshotRequest,
    SnapshotText, TopLayerKind, Viewport,
};
use crate::seams::{
    Boundary, Dom, IslandContent, LayoutEngine, NodeKind, Page, Picture, StyleEngine,
};
use crate::snapshot::{DEFAULT_BAND_ROWS, index_bands};

/// The page laid out with its own (not cell-normalized) values and proportional font
/// metrics, for script geometry: what a browser would report, in CSS px.
///
/// Its boxes follow the document's changes as the cells' own do, and are laid out when somebody
/// asks: a second box tree, for as long as scripts or hosts measure.
struct Geometry {
    key: (u64, u64, u64, Viewport),
    boxes: LayoutTree,
    /// Updates of the boxes since somebody asked.
    unasked: u32,
    /// Flattened with the page's scroll offsets as they are (not rounded to cells).
    tree: FragmentTree,
}

/// So many updates of the boxes go by before a geometry nobody asks for is dropped.
const MAX_UNASKED: u32 = 64;

/// The latest layout.
struct Laid {
    tree: FragmentTree,
    /// The display list painted from `tree`.
    list: bmux_paint::DisplayList,
    /// The cell projection of `list`, kept across scroll-only repaints.
    painter: bmux_paint::cells::CellPainter,
    /// The document's extent in cells (columns, rows), which scrolling does not change.
    extent: (u32, u32),
    /// The focused element the list was painted with.
    focused: Option<Id>,
    cell: CellSize,
    /// Every node's cell rectangles, gathered on the first [`LayoutEngine::node_rect`]
    /// query (a host walking the document asks for many).
    rects: std::cell::OnceCell<BTreeMap<NodeId, Vec<CellRect>>>,
    /// The viewport width it was laid out for.
    cols: u16,
    /// What it shows: DOM version, style generation, image loads and
    /// [`NativePage::paint_epoch`] at its paint.
    shows: (u64, u64, u64, u64),
    /// The whole document's metadata at each scroll offsets mode asked for (see
    /// [`NativePage::whole_snapshot`]), until the next layout or scroll.
    whole_metadata: Vec<(SnapshotOffsets, Arc<LayoutSnapshot>)>,
    /// The laid-out texts of `tree`, indexed on the first whole-document text query.
    texts: std::cell::OnceCell<bmux_paint::query::TextIndex>,
}

/// The tree and display list a relayout paints, with the document extent when nothing
/// that could change it changed.
struct Kept {
    tree: FragmentTree,
    list: bmux_paint::DisplayList,
    painter: bmux_paint::cells::CellPainter,
    extent: Option<(u32, u32)>,
}

/// The document's title at a DOM version.
struct Facts {
    version: u64,
    title: Option<String>,
}

/// A focus order: the DOM order version it holds at, the focus targets (node, tab index)
/// in the order the snapshot lists them, their sorted order, and the flat-tree rank of
/// every focus target seen at this order version. Inserting and removing nodes keep the
/// order of the others (see [`bmux_dom::Dom::order_version`]), so the ranks hold while
/// the order version does, and the same targets keep their sorted order.
struct FocusOrder {
    version: u64,
    key: Vec<(NodeId, i32)>,
    permutation: Vec<usize>,
    ranks: BTreeMap<u64, usize>,
}

/// Progressive layout's state.
#[derive(Debug, Clone, Copy, Default)]
struct Progress {
    /// The latest layout stopped below the root window: the next one goes on.
    pending: bool,
    /// Lay the next layout out whole (a whole-document query needs it).
    whole: bool,
    /// The skipped contents changed since the latest layout: lay out again even when
    /// nothing else changed.
    stale: bool,
}

/// A selection end: its node (id bits) and offset.
type SelectionEnd = Option<(u64, usize)>;

/// What [`NativePage::content_skips`] reads.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SkipsKey {
    /// The layout it reads (tree serial, epoch, cell height).
    tree: Option<(u64, u32, u32)>,
    window: Option<std::ops::Range<u32>>,
    /// Style generation and DOM version.
    styles: (u64, u64),
    focus: Option<u64>,
    selection: (SelectionEnd, SelectionEnd),
    /// Top-layer and targeted elements.
    flagged: Vec<u64>,
    revealed: Option<u64>,
    /// Bumped whenever the skipped contents set or the remembered sizes' sources change.
    inputs: u64,
}

/// A target the host reveals ([`LayoutEngine::keep_relevant`]).
#[derive(Debug)]
struct Revealed {
    target: Id,
    /// Whether a layout showed it, and the root window it had.
    shown: bool,
    window: Option<std::ops::Range<u32>>,
}

/// The elements taking part in `content-visibility` at a style generation.
#[derive(Debug, Default)]
struct Visibility {
    generation: u64,
    /// `content-visibility: auto` elements (id bits).
    auto: Vec<u64>,
    /// Elements with `contain-intrinsic-size: auto …` in either axis (id bits), with
    /// their `content-visibility`.
    intrinsic: BTreeMap<u64, bmux_css::properties::keywords::ContentVisibility>,
}

/// How many times [`NativePage::relayout`] lays out again for contents that came into the
/// root window or left it.
const SKIP_PASSES: usize = 3;

/// How far from what the host shows an image with `loading=lazy` loads, as in browsers.
const NEAR_PX: f32 = 1250.0;

/// A document in the native backend.
pub struct NativePage {
    native: NativeDom,
    parser: Option<PausingParser>,
    pending_script: Option<Id>,
    /// The parser waits for a script that is not there yet: what is parsed is laid out.
    is_held: bool,
    assets: AssetLoader,
    styles: Styles,
    images: Images,
    replaced: BTreeMap<u64, ReplacedContent>,
    /// The cell size and image loads `replaced` was prepared for.
    replaced_cell: Option<CellSize>,
    replaced_loads: u64,
    /// Elements (id bits) whose painted items may have changed without new fragments since
    /// the latest paint: restyled, attributes or generated content changed.
    paint_dirty: Vec<u64>,
    /// Every painted item may have changed (a full restyle).
    paint_all: bool,
    hidden: ComputedValues,
    boxes: Option<LayoutTree>,
    /// The DOM version and style generation the box tree was built from.
    built: Option<(u64, u64)>,
    /// The DOM structure version and cell size the box tree's shape was built from.
    built_structure: Option<(u64, CellSize)>,
    /// The top layer `boxes` was last brought up to date with.
    built_top_layer: u64,
    /// How many times the box tree was built from scratch.
    rebuilds: u64,
    /// Script event dispatches in progress, by handle.
    dispatches: BTreeMap<u64, (bmux_dom::Dispatcher, bmux_dom::Event)>,
    next_dispatch: u64,
    laid: Option<Laid>,
    /// The most stylesheets that the document waited for at a time, before it was laid out.
    most_awaited: usize,
    /// What the latest layout showed: DOM version, style generation, image loads, viewport.
    laid_key: Option<(u64, u64, u64, Viewport)>,
    /// What the boxes show that script geometry is laid out from: newer than `laid_key` when
    /// a script asked since the latest layout ([`LayoutEngine::prepare_geometry`]).
    geometry_key: Option<(u64, u64, u64, Viewport)>,
    /// The latest print's pages kept for drawing them in pixels (until the next print or
    /// [`DocumentPage::release_print`]).
    printed: Vec<print::PrintedPaint>,
    viewport: Viewport,
    geometry: std::cell::RefCell<Option<Geometry>>,
    /// The script geometry layout's measurer (its faces and shaped words persist).
    geometry_fonts: fonts::SystemFontMeasurer,
    /// Words shaped with the cell font, and the cell size they were shaped for.
    cell_shapes: (CellSize, ShapeCache),
    /// The pool layouts run on, if any ([`LayoutEngine::set_layout_threads`]).
    parallel: Option<bmux_layout::Parallel>,
    /// Scroll container offsets in CSS px ([`scroll`]).
    scroll: ScrollState,
    /// Whether offsets changed since the latest layout painted them.
    scroll_dirty: bool,
    /// Scroll containers whose offsets changed since [`Page::take_scrolled`].
    scrolled: Vec<NodeId>,
    /// The flat-tree order and title of the document at a DOM version.
    facts: Option<Facts>,
    /// The latest focus order: DOM version, focus targets (node, tab index) as painted, and
    /// their sorted order.
    focus_order: Option<FocusOrder>,
    /// Frame documents shown in `<iframe>`s, by element ([`LayoutEngine::attach_frame`]).
    frames: BTreeMap<NodeId, crate::frames::FrameSlot>,
    /// The latest layout at another viewport width, kept while nothing changes so that
    /// going back to that width (a terminal resized and back) reuses its tree and display
    /// list instead of moving every fragment.
    retained: Option<Laid>,
    /// The root content rows the host shows ([`LayoutEngine::set_root_window`]).
    root_window: Option<std::ops::Range<u32>>,
    /// Progressive layout ([`Self::progressive_stop`]).
    progress: Progress,
    /// The elements taking part in `content-visibility` at a style generation.
    auto_visibility: Option<Visibility>,
    /// The elements with `contain-intrinsic-size: auto …` (id bits) whose contents the
    /// latest layout laid out: their sizes in it are remembered.
    shown_contents: Vec<u64>,
    /// Whether each `content-visibility: auto` element (id bits) skipped its contents in
    /// the latest layout.
    skip_states: BTreeMap<u64, bool>,
    /// The skipping of `content-visibility: auto` elements (id bits) as last reported
    /// ([`LayoutEngine::take_skip_changes`]); one not here was never reported.
    skip_reported: BTreeMap<u64, bool>,
    /// The target the host reveals ([`LayoutEngine::keep_relevant`]), relevant to the user
    /// until the root window moves after the layout that showed it (the window then).
    revealed: Option<Revealed>,
    /// The latest [`Self::content_skips`] answers and what they read.
    skips_memo: Vec<(SkipsKey, bmux_layout::ContentSkips)>,
    /// Bumped by every change of the set of elements whose contents skip.
    skips_set: u64,
    /// Bumped whenever what remembered sizes come from may have changed.
    skips_inputs: u64,
    /// The style generation and skipped-contents version [`Self::note_contents`] last
    /// noted.
    noted: Option<(u64, u64)>,
    /// Layouts no longer kept, dropped at the next [`Page::tick`] (dropping one takes about
    /// as long as a tenth of a layout of it, better spent once the page is idle).
    trash: Vec<Laid>,
    /// Bumped whenever a paint applies element paint changes ([`Self::paint_dirty`],
    /// [`Self::paint_all`]): a retained layout painted at an older epoch missed them.
    paint_epoch: u64,
}

impl std::fmt::Debug for NativePage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativePage")
            .field("parsing", &self.parser.is_some())
            .finish_non_exhaustive()
    }
}

fn not_found(node: NodeId) -> HtmlError {
    HtmlError::new(ErrorKind::NotFound, format!("no node {node}"))
}

const fn shown_kind(kind: bmux_dom::top_layer::TopLayerKind) -> TopLayerKind {
    match kind {
        bmux_dom::top_layer::TopLayerKind::Modal => TopLayerKind::Modal,
        bmux_dom::top_layer::TopLayerKind::Auto => TopLayerKind::Auto,
        bmux_dom::top_layer::TopLayerKind::Hint => TopLayerKind::Hint,
        bmux_dom::top_layer::TopLayerKind::Manual => TopLayerKind::Manual,
    }
}

impl NativePage {
    /// Parse `source`. With `scripting`, the parse stops at the first parser-inserted
    /// script; [`Page::next_parser_script`] drives it on (any other use finishes it).
    #[must_use]
    pub fn load(source: &str, assets: AssetLoader, scripting: bool) -> Self {
        let memory = assets.policy().limits.page_memory_bytes;
        Self::load_within(source, assets, scripting, memory)
    }

    /// [`Self::load`] with at most `memory` bytes for the document.
    #[must_use]
    pub fn load_within(source: &str, assets: AssetLoader, scripting: bool, memory: u64) -> Self {
        Self::parse(assets, scripting, memory, |dom| {
            PausingParser::new(source, scripting, dom)
        })
    }

    /// [`Self::load`] for a `source` that still comes.
    #[must_use]
    pub(crate) fn load_coming(source: Arc<Source>, assets: AssetLoader, scripting: bool) -> Self {
        let memory = assets.policy().limits.page_memory_bytes;
        Self::parse(assets, scripting, memory, |dom| {
            PausingParser::coming(source, scripting, dom)
        })
    }

    fn parse(
        assets: AssetLoader,
        scripting: bool,
        memory: u64,
        start: impl FnOnce(&mut bmux_dom::Dom) -> (PausingParser, Option<Id>),
    ) -> Self {
        let mut native = NativeDom::default();
        native.set_memory_limit(memory);
        let document = native.dom.document();
        native.dom.set_document_url(document, assets.base());
        let (parser, pause) = start(&mut native.dom);
        let mut page = Self {
            native,
            parser: Some(parser),
            is_held: false,
            pending_script: pause,
            assets,
            styles: Styles::new(),
            images: Images::default(),
            replaced: BTreeMap::new(),
            replaced_cell: None,
            replaced_loads: 0,
            paint_dirty: Vec::new(),
            paint_all: false,
            hidden: hidden_style(),
            boxes: None,
            built: None,
            built_structure: None,
            built_top_layer: 0,
            rebuilds: 0,
            dispatches: BTreeMap::new(),
            next_dispatch: 1,
            laid: None,
            most_awaited: 0,
            laid_key: None,
            geometry_key: None,
            printed: Vec::new(),
            viewport: Viewport::new(80, 24),
            geometry: std::cell::RefCell::new(None),
            geometry_fonts: fonts::SystemFontMeasurer::default(),
            cell_shapes: (
                CellSize {
                    width: 0.0,
                    height: 0.0,
                },
                ShapeCache::new(),
            ),
            parallel: pool::parallel(None),
            scroll: ScrollState::default(),
            scroll_dirty: false,
            scrolled: Vec::new(),
            facts: None,
            focus_order: None,
            frames: BTreeMap::new(),
            retained: None,
            trash: Vec::new(),
            root_window: None,
            progress: Progress::default(),
            auto_visibility: None,
            shown_contents: Vec::new(),
            skip_states: BTreeMap::new(),
            skip_reported: BTreeMap::new(),
            revealed: None,
            skips_memo: Vec::new(),
            skips_set: 0,
            skips_inputs: 0,
            noted: None,
            paint_epoch: 0,
        };
        if !scripting {
            page.finish_parsing();
        }
        page
    }

    const fn dom(&self) -> &bmux_dom::Dom {
        &self.native.dom
    }

    /// Parse to the end of what came without running scripts.
    fn finish_parsing(&mut self) {
        self.pending_script = None;
        if let Some(mut parser) = self.parser.take() {
            while parser.resume(&mut self.native.dom).is_some() {}
            self.parser = (!parser.done()).then_some(parser);
        }
    }

    /// Parse to the end of the document without running scripts, waiting for its source.
    fn parse_all(&mut self) {
        if let Some(parser) = &self.parser {
            parser.wait_for_source();
        }
        self.finish_parsing();
    }

    fn id(&self, node: NodeId) -> Option<Id> {
        self.native.id(node)
    }

    /// The title, computed once per DOM version.
    fn cached_title(&mut self) -> Option<String> {
        let version = self.version();
        if let Some(facts) = &self.facts
            && facts.version == version
        {
            return facts.title.clone();
        }
        let title = self.title();
        self.facts = Some(Facts {
            version,
            title: title.clone(),
        });
        title
    }

    /// The order to list focus targets `key` (node, tab index) in: positive tab indices
    /// first, ascending, then the rest in flat-tree order. Flat-tree ranks are computed
    /// (by a walk of the document) only when a target has none at the DOM's order version.
    fn focus_permutation(
        &mut self,
        key: Vec<(NodeId, i32)>,
        (tree, list): (&FragmentTree, &bmux_paint::DisplayList),
    ) -> Vec<usize> {
        let version = self.native.dom.order_version();
        let mut cached = self
            .focus_order
            .take()
            .filter(|cached| cached.version == version)
            .unwrap_or_else(|| FocusOrder {
                version,
                key: Vec::new(),
                permutation: Vec::new(),
                ranks: BTreeMap::new(),
            });
        if cached.key != key {
            // The `<iframe>` showing a frame node: its frame's, or (a frame of a frame) the
            // one whose page shows that frame.
            let iframe_of = |node: NodeId| {
                let frame = node.frame();
                self.frames
                    .iter()
                    .find(|(_, slot)| slot.sub.id == frame)
                    .or_else(|| {
                        self.frames.iter().find(|(_, slot)| {
                            slot.sub.page.try_borrow().is_ok_and(|page| {
                                page.frames().iter().any(|(_, sub)| sub.id == frame)
                            })
                        })
                    })
                    .map(|(&element, _)| element)
            };
            if key
                .iter()
                .filter(|(node, _)| node.frame().is_top())
                .map(|(node, _)| node)
                .chain(self.frames.keys())
                .any(|node| !cached.ranks.contains_key(&node.0))
            {
                // Rank every focus target the display list holds at once (the ranks hold
                // for whichever of them clips show later).
                let order = self.flat_tree_order();
                let rank =
                    |node: NodeId| (node.0, order.get(&node.0).copied().unwrap_or(usize::MAX));
                cached.ranks.extend(key.iter().map(|&(node, _)| rank(node)));
                cached.ranks.extend(focus_targets(list, tree).map(rank));
                cached
                    .ranks
                    .extend(self.frames.keys().map(|&node| rank(node)));
            }
            let mut permutation: Vec<usize> = (0..key.len()).collect();
            // A frame's targets (in its own order: the sort is stable) go where its
            // `<iframe>` is, as if it were a target with `tabindex` 0.
            permutation.sort_by_cached_key(|&index| {
                let (node, tab_index) = key[index];
                let rank = |node: NodeId| cached.ranks.get(&node.0).copied().unwrap_or(usize::MAX);
                match iframe_of(node).filter(|_| !node.frame().is_top()) {
                    Some(element) => (crate::models::tab_order_class(0), rank(element), true),
                    None if !node.frame().is_top() => {
                        (crate::models::tab_order_class(0), usize::MAX, true)
                    }
                    None => (crate::models::tab_order_class(tab_index), rank(node), false),
                }
            });
            cached.permutation = permutation;
            cached.key = key;
        }
        let permutation = cached.permutation.clone();
        self.focus_order = Some(cached);
        permutation
    }

    /// Each node's position in a preorder walk of the flat tree from the document
    /// (shadow trees in place of their hosts' children, slots replaced by their assigned
    /// nodes), by node id.
    fn flat_tree_order(&self) -> BTreeMap<u64, usize> {
        let dom = &self.native.dom;
        let mut order = BTreeMap::new();
        let mut stack = vec![dom.document()];
        while let Some(node) = stack.pop() {
            let index = order.len();
            order.insert(node.to_bits(), index);
            stack.extend(dom.flat_tree_children(node).into_iter().rev());
        }
        order
    }

    /// Bring styles up to date for `viewport`.
    fn restyle(&mut self, viewport: Viewport) {
        if !self.is_held {
            self.finish_parsing();
        }
        if self.images.note_arrivals(&self.assets) {
            // Their boxes take their sizes.
            self.built = None;
        }
        self.styles.update(
            &mut self.native.dom,
            (&self.native.adopted, self.native.adopted_generation),
            &self.assets,
            viewport,
        );
    }

    /// Natural sizes of replaced elements (loading images on first use): of every styled
    /// element when `changed` is `None`, else of the elements it lists (id bits; image
    /// elements too when image loads completed since `loads`).
    fn prepare_replaced(&mut self, cell: CellSize, changed: Option<&[u64]>) -> Vec<u64> {
        let ids: Vec<u64> = match changed {
            None => {
                self.replaced.clear();
                self.styles.nodes.keys().copied().collect()
            }
            Some(changed) => {
                let mut ids = changed.to_vec();
                if self.replaced_loads != self.images.completions {
                    let dom = &self.native.dom;
                    ids.extend(self.replaced.keys().copied().filter(|&bits| {
                        Id::from_bits(bits)
                            .is_some_and(|id| dom.is_alive(id) && dom.is_html_element(id, "img"))
                    }));
                }
                ids.sort_unstable();
                ids.dedup();
                ids
            }
        };
        self.replaced_loads = self.images.completions;
        let mut moved = Vec::new();
        for bits in ids {
            let content = if self.styles.nodes.contains_key(bits) {
                self.replaced_content(bits, cell)
            } else {
                None
            };
            let changed = match content {
                Some(content) => self.replaced.insert(bits, content).as_ref() != Some(&content),
                None => self.replaced.remove(&bits).is_some(),
            };
            if changed {
                moved.push(bits);
            }
        }
        moved
    }

    /// The image of the `<img>` element `id`, if it names one (see [`Images::get`]).
    fn image_of(&mut self, id: Id) -> Option<(Image, f64)> {
        let attr = |name: &str| self.native.dom.get_attribute(id, name);
        let ImageSource { url: src, density } =
            image_source(&self.native.dom, id, &self.styles.device())?;
        let crossorigin = attr("crossorigin");
        let is_lazy =
            attr("loading").is_some_and(|value| value.trim().eq_ignore_ascii_case("lazy"));
        let wish = Wish {
            element: id.to_bits(),
            crossorigin: crossorigin.as_deref(),
            is_lazy,
            priority: crate::assets::image_priority(attr("fetchpriority").as_deref(), is_lazy),
        };
        Some((self.images.get(&self.assets, &src, wish).clone(), density))
    }

    /// One element's replaced content, if it is a replaced element.
    fn replaced_content(&mut self, bits: u64, cell: CellSize) -> Option<ReplacedContent> {
        let id = Id::from_bits(bits)?;
        let (cw, ch) = (cell.width, cell.height);
        if !self.native.dom.is_alive(id) {
            return None;
        }
        let dom = &self.native.dom;
        let tag = dom.local_name(id)?;
        let html = dom.is_html_namespace(id);
        let attr = |name: &str| dom.get_attribute(id, name);
        let number = |name: &str, default: f32| {
            attr(name)
                .and_then(|v| v.trim().parse::<f32>().ok())
                .filter(|v| *v > 0.0)
                .unwrap_or(default)
        };
        let text_cells = |text: &str| {
            #[allow(clippy::cast_precision_loss)]
            // A short label's width in cells.
            let cells = bmux_cell_geometry::display_width(text) as f32;
            cells
        };
        let content = match (html, tag) {
            (true, "img") => {
                let loaded = self.image_of(id);
                #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
                // Image sizes are far below f32 precision limits.
                let natural = loaded.as_ref().and_then(|(image, density)| {
                    let css = |pixels: u32| (f64::from(pixels) / density) as f32;
                    let size = image.size()?;
                    Some(ReplacedContent::sized(css(size.width), css(size.height)))
                });
                natural.unwrap_or_else(|| {
                    let alt = self.native.dom.get_attribute(id, "alt").unwrap_or_default();
                    if alt.trim().is_empty() {
                        ReplacedContent::sized(0.0, 0.0)
                    } else {
                        ReplacedContent::sized(text_cells(alt.trim()) * cw, ch)
                    }
                })
            }
            (false, "svg")
                if dom
                    .parent(id)
                    .is_none_or(|parent| dom.local_name(parent) != Some("svg")) =>
            {
                let size = images::size_from_attributes(
                    attr("width").as_deref(),
                    attr("height").as_deref(),
                    attr("viewBox").as_deref(),
                );
                #[allow(clippy::cast_precision_loss)]
                // SVG sizes are far below f32 precision limits.
                size.map_or_else(
                    || ReplacedContent::sized(300.0, 150.0),
                    |size| ReplacedContent::sized(size.width as f32, size.height as f32),
                )
            }
            (true, "canvas" | "video" | "iframe" | "embed" | "object") => {
                ReplacedContent::sized(number("width", 300.0), number("height", 150.0))
            }
            (true, "input") => {
                let kind = crate::controls::input_type(&self.native, ext(id));
                match kind.as_str() {
                    "hidden" => return None,
                    "checkbox" | "radio" => ReplacedContent::sized(3.0 * cw, ch),
                    "range" => ReplacedContent::sized(12.0 * cw, ch),
                    "submit" | "reset" | "button" => {
                        let label = crate::controls::display_text(&self.native, ext(id))
                            .map_or_default(|(text, _)| text);
                        ReplacedContent::sized(text_cells(&label).max(1.0) * cw, ch)
                            .with_text_baseline()
                    }
                    _ => ReplacedContent::sized(number("size", 20.0).round() * cw, ch)
                        .with_text_baseline(),
                }
            }
            (true, "textarea") => ReplacedContent::sized(
                number("cols", 20.0).round() * cw,
                number("rows", 2.0).round() * ch,
            ),
            (true, "select") => {
                let label = crate::controls::display_text(&self.native, ext(id))
                    .map_or_default(|(text, _)| text);
                ReplacedContent::sized(text_cells(&label).max(1.0) * cw, ch).with_text_baseline()
            }
            (true, "meter" | "progress") => ReplacedContent::sized(10.0 * cw, ch),
            _ => return None,
        };
        Some(content)
    }

    const fn version(&self) -> u64 {
        self.native.dom.version()
    }

    /// Bring the box tree up to date: style, text and attribute changes update the boxes in
    /// place (relayout then redoes only the invalidated boxes and their ancestors); changes
    /// to the tree's shape (inserted or removed nodes, `display` changes, generated content
    /// or replaced sizes) rebuild the boxes of the subtrees they touch, or the whole tree
    /// when a subtree cannot be rebuilt alone.
    fn update_boxes(&mut self, cell: CellSize) {
        let changes = self.styles.take_changes();
        let child_lists = self.native.dom.take_child_list_changes();
        // Elements whose replaced content or painted items may have changed without new
        // boxes: restyled, attributes changed, generated content changed.
        let dom = &self.native.dom;
        let attributes: Vec<u64> = dom
            .layout_dirty_nodes(dom.document())
            .into_iter()
            .filter(|&node| {
                dom.dirty_flags(node)
                    .contains(bmux_dom::NodeFlags::ATTRIBUTES_DIRTY)
            })
            .map(Id::to_bits)
            .collect();
        let mut touched: Vec<u64> = changes
            .restyled
            .iter()
            .chain(&changes.styled)
            .chain(&changes.removed)
            .chain(&attributes)
            .copied()
            .collect();
        touched.sort_unstable();
        touched.dedup();
        self.paint_dirty.extend(
            changes
                .restyled
                .iter()
                .chain(&changes.generated)
                .chain(&attributes)
                .copied(),
        );
        let full = changes.full || self.replaced_cell != Some(cell);
        self.paint_all |= full;
        self.replaced_cell = Some(cell);
        let moved = self.prepare_replaced(cell, (!full).then_some(touched.as_slice()));
        let structure = (self.native.dom.structure_version(), cell);
        let top_layer = self.native.dom.top_layer_version();
        let reusable = self.boxes.is_some() && self.built_structure.is_some_and(|(_, built)| built == cell)
            // (Its boxes are the root's, not their parents'.)
            && self.built_top_layer == top_layer;
        let mut reshaped = Vec::new();
        if self.built_structure != Some(structure) || changes.structural {
            self.structural_starts(&changes, &mut reshaped);
        }
        // A replaced element's own box changes: rebuild it in its parent.
        for &bits in &moved {
            reshaped.extend([self.box_parent(bits), Some(NodeKey(bits))]);
        }
        let mut boxes = self.boxes.take();
        let geometry = self.geometry.take();
        let update = |boxes: &mut LayoutTree, geometry: bool| {
            let mut reshaped = reshaped.clone();
            self.apply_changes(boxes, geometry, &changes, &mut reshaped)
                && self.rebuild_reshaped(boxes, geometry, &reshaped, child_lists.as_deref())
        };
        let updated = reusable && boxes.as_mut().is_some_and(|boxes| update(boxes, false));
        let geometry = geometry.and_then(|mut geometry| {
            geometry.unasked += 1;
            let is_kept =
                reusable && geometry.unasked <= MAX_UNASKED && update(&mut geometry.boxes, true);
            is_kept.then_some(geometry)
        });
        if !updated {
            let source = self.source(false);
            match boxes.as_mut() {
                Some(boxes) => boxes.rebuild(&source),
                None => boxes = Some(LayoutTree::new(&source)),
            }
            self.rebuilds += 1;
        }
        self.boxes = boxes;
        self.geometry.replace(geometry);
        self.built_structure = Some(structure);
        self.built_top_layer = top_layer;
    }

    /// The page as layouts see it: with values normalized to cells, or with its own for
    /// `geometry`.
    const fn source(&self, geometry: bool) -> source::Source<'_> {
        source::Source {
            dom: &self.native.dom,
            styles: &self.styles,
            replaced: &self.replaced,
            hidden: &self.hidden,
            geometry,
        }
    }

    /// The flat-tree parent element of a node (id bits), as a layout key; `None` (a full
    /// rebuild) at the document.
    fn box_parent(&self, bits: u64) -> Option<NodeKey> {
        let dom = &self.native.dom;
        let id = Id::from_bits(bits).filter(|&id| dom.is_alive(id))?;
        let parent = dom.flat_tree_parent(id)?;
        dom.node(parent)
            .is_element()
            .then_some(NodeKey(parent.to_bits()))
    }

    /// Where the box tree's shape may have changed after a structural change: elements
    /// whose children changed, the parents of newly styled elements, and elements whose
    /// generated content appeared or went.
    fn structural_starts(&self, changes: &style::StyleChanges, out: &mut Vec<Option<NodeKey>>) {
        let dom = &self.native.dom;
        for node in dom.layout_dirty_nodes(dom.document()) {
            if !dom
                .dirty_flags(node)
                .contains(bmux_dom::NodeFlags::CHILDREN_DIRTY)
            {
                continue;
            }
            if dom.node(node).is_element() {
                out.push(Some(NodeKey(node.to_bits())));
            } else {
                // A document or shadow root: its element children (or its host) change.
                out.push(
                    dom.flat_tree_parent(node)
                        .filter(|&host| dom.node(host).is_element())
                        .map(|host| NodeKey(host.to_bits())),
                );
            }
        }
        out.extend(changes.styled.iter().map(|&bits| self.box_parent(bits)));
        out.extend(changes.generated.iter().map(|&bits| Some(NodeKey(bits))));
    }

    /// Rebuild the subtrees holding `reshaped` nodes (`None` asks for a full rebuild).
    /// Returns `false` when the whole tree must be rebuilt.
    fn rebuild_reshaped(
        &self,
        boxes: &mut LayoutTree,
        geometry: bool,
        reshaped: &[Option<NodeKey>],
        child_lists: Option<&[(Id, Id, bool)]>,
    ) -> bool {
        if reshaped.is_empty() {
            return !boxes.needs_rebuild();
        }
        let Some(mut changed) = reshaped.iter().copied().collect::<Option<Vec<NodeKey>>>() else {
            return false;
        };
        changed.sort_unstable();
        changed.dedup();
        let source = self.source(geometry);
        if let Some(lists) = child_lists {
            splice(boxes, &source, lists, &mut changed);
            if changed.is_empty() {
                return !boxes.needs_rebuild();
            }
        }
        boxes.rebuild_subtrees(&source, &changed)
    }

    /// Apply style, generated text and DOM text / attribute changes to the box tree in
    /// place, adding to `reshaped` the nodes whose subtrees need new boxes instead.
    /// Returns `false` when the change needs a full rebuild.
    fn apply_changes(
        &self,
        boxes: &mut LayoutTree,
        geometry: bool,
        changes: &style::StyleChanges,
        reshaped: &mut Vec<Option<NodeKey>>,
    ) -> bool {
        let dom = &self.native.dom;
        let parent = |bits: u64| {
            let id = Id::from_bits(bits).filter(|&id| dom.is_alive(id))?;
            let parent = dom.flat_tree_parent(id)?;
            dom.node(parent)
                .is_element()
                .then_some(NodeKey(parent.to_bits()))
        };
        let has_boxes =
            |boxes: &LayoutTree, key: u64| !boxes.box_tree().boxes_of(NodeKey(key)).is_empty();
        let mut known = BTreeMap::new();
        for &bits in &changes.restyled {
            let Some(entry) = self.styles.nodes.get(bits) else {
                return false;
            };
            let Some(id) = Id::from_bits(bits) else {
                return false;
            };
            if !has_boxes(boxes, bits) {
                // Inside a `display: none` subtree (no boxes before or after) nothing
                // changes; an element that starts generating boxes changes shape.
                if entry.layout.is_display_none() || !renders(dom, &self.styles, id, &mut known) {
                    continue;
                }
                reshaped.extend([parent(bits), Some(NodeKey(bits))]);
                continue;
            }
            let style = if geometry {
                &*entry.source
            } else {
                &entry.layout
            };
            if boxes.update_style(NodeKey(bits), style) == StyleChange::Rebuild {
                // The element's own boxes change: rebuild it in its parent.
                reshaped.extend([parent(bits), Some(NodeKey(bits))]);
                continue;
            }
            for (kind, style) in [
                (Generated::Before, entry.before.as_ref()),
                (Generated::After, entry.after.as_ref()),
                (Generated::Marker, entry.marker.as_ref()),
            ] {
                let generated = generated_key(id, kind);
                let present = has_boxes(boxes, generated);
                let reshape = match style {
                    Some(style) if present => {
                        boxes.update_style(NodeKey(generated), style) == StyleChange::Rebuild
                    }
                    Some(style) => !style.is_display_none(),
                    None => present,
                };
                if reshape {
                    reshaped.push(Some(NodeKey(bits)));
                }
            }
        }
        for &key in &changes.texts {
            let text = self.styles.generated.get(&key).map_or("", String::as_str);
            if has_boxes(boxes, key) {
                boxes.update_text(NodeKey(key), text);
            }
        }
        let document = dom.document();
        for node in dom.layout_dirty_nodes(document) {
            match &dom.node(node).data {
                bmux_dom::NodeData::Text(text) | bmux_dom::NodeData::CData(text) => {
                    if has_boxes(boxes, node.to_bits()) {
                        boxes.update_text(NodeKey(node.to_bits()), text);
                    }
                }
                bmux_dom::NodeData::Element(_) => {
                    let attributes = dom
                        .dirty_flags(node)
                        .contains(bmux_dom::NodeFlags::ATTRIBUTES_DIRTY);
                    if attributes && box_shaping_element(dom, node) {
                        // The element's own boxes may change (a table cell's span, an
                        // image's size, a closed `<details>`).
                        reshaped.extend([parent(node.to_bits()), Some(NodeKey(node.to_bits()))]);
                    }
                    boxes.mark_dirty(NodeKey(node.to_bits()));
                }
                _ => {}
            }
        }
        true
    }

    /// Layout counters (boxes laid out, cache hits) since the last reset, and how many
    /// times the box tree was built from scratch.
    #[cfg(test)]
    fn layout_stats(&self) -> (bmux_layout::LayoutStats, u64) {
        (
            self.boxes.as_ref().map_or_default(LayoutTree::stats),
            self.rebuilds,
        )
    }

    /// Reset the layout counters.
    #[cfg(test)]
    const fn reset_layout_stats(&mut self) {
        if let Some(boxes) = self.boxes.as_mut() {
            boxes.reset_stats();
        }
    }

    /// The tree and display list to paint for `viewport`: the latest ones moved to the
    /// current scroll offsets when only they changed, else the latest ones brought up to
    /// date with a new layout (touching only what it changed), or new ones.
    fn place_tree(
        &mut self,
        viewport: Viewport,
        cell: CellSize,
        focused: Option<Id>,
    ) -> Result<Kept, HtmlError> {
        let mut previous = self.laid.take().filter(|laid| laid.cell == cell);
        if let Some(mut current) = previous.take_if(|laid| laid.cols != viewport.cols) {
            // Another width: go back to the layout kept at this one if it shows what the
            // document shows now, else lay out afresh; keep this one either way (every
            // fragment moves at a new width, so syncing into it saves nothing).
            let now = self.shows();
            let kept = self.retained.take();
            let (fits, stale): (Option<Laid>, Option<Laid>) = match kept {
                Some(laid)
                    if laid.cols == viewport.cols && laid.cell == cell && laid.shows == now =>
                {
                    (Some(laid), None)
                }
                other => (None, other),
            };
            previous = fits;
            if let Some(back) = previous.as_mut() {
                // What the latest builds derived from the document goes back with it.
                back.list.reclaim(&mut current.list);
            }
            // Dropping a whole layout takes a while: done when the page is next idle.
            if let Some(stale) = stale {
                if self.trash.len() >= 2 {
                    self.trash.remove(0);
                }
                self.trash.push(stale);
            }
            self.retained = (current.shows == now).then_some(current);
        }
        let mut kept = if let Some(previous) = previous {
            self.relaid(previous, viewport, cell, focused)?
        } else {
            self.laid_fresh(viewport, cell)?
        };
        // Content may have shrunk (or stopped scrolling): keep offsets in range.
        if scroll::clamp(&mut self.scroll, &kept.tree) {
            kept.tree.set_scroll(&scroll::painted(&self.scroll, cell));
        }
        Ok(kept)
    }

    /// The space a layout for `viewport` gets, with the shape cache for `cell` ready.
    fn layout_space(&mut self, viewport: Viewport, cell: CellSize) -> Size<AvailableSpace> {
        if self.cell_shapes.0 != cell {
            self.cell_shapes = (cell, ShapeCache::new());
        }
        Size::new(
            AvailableSpace::Definite(f32::from(viewport.cols) * cell.width),
            AvailableSpace::Definite(f32::from(viewport.rows.max(1)) * cell.height),
        )
    }

    /// The latest tree and display list brought up to date: moved to the current scroll
    /// offsets when only they changed, else laid out again and repainted where the layout
    /// or the paint changed.
    fn relaid(
        &mut self,
        previous: Laid,
        viewport: Viewport,
        cell: CellSize,
        focused: Option<Id>,
    ) -> Result<Kept, HtmlError> {
        let unchanged = self.laid_key == Some(self.layout_key(viewport))
            && !self.progress.pending
            && !self.progress.stale;
        let loads_changed = self
            .laid_key
            .is_some_and(|(_, _, loads, _)| loads != self.images.completions);
        let shown = scroll::painted(&self.scroll, cell);
        let mut tree = previous.tree;
        let mut changes = bmux_layout::tree::TreeChanges::default();
        if unchanged {
            tree.set_scroll(&shown);
        } else {
            let size = self.layout_space(viewport, cell);
            let font = MonospaceFont::cells(cell.width, cell.height);
            // Cells cannot turn glyphs: vertical text stacks upright, a row per glyph.
            let measurer = Measurer {
                inner: TextEngineMeasurer::shared(&font, &self.cell_shapes.1).all_upright(),
            };
            let stop = self.progressive_stop(cell);
            let Some(boxes) = self.boxes.as_mut() else {
                return Err(HtmlError::new(ErrorKind::Layout, "no box tree"));
            };
            boxes.set_progressive_stop(stop);
            boxes.set_parallel(self.parallel.clone());
            boxes.set_progressive_panes(stop.map(|_| shown.clone()));
            boxes.layout_into(size, &measurer, &shown, &mut tree);
            self.progress.pending = boxes.partial();
            changes = tree.take_changes();
        }
        let mut dirty: Vec<u64> = std::mem::take(&mut self.paint_dirty);
        if !dirty.is_empty() || self.paint_all {
            self.paint_epoch += 1;
        }
        if previous.focused != focused {
            dirty.extend(
                previous
                    .focused
                    .iter()
                    .chain(focused.iter())
                    .map(|id| id.to_bits()),
            );
        }
        let all = std::mem::take(&mut self.paint_all) || loads_changed;
        let extent =
            (changes.changed.is_empty() && changes.freed.is_empty() && dirty.is_empty() && !all)
                .then_some(previous.extent);
        let mut list = previous.list;
        let mut painter = previous.painter;
        if all {
            list = bmux_paint::DisplayList::default();
            painter = bmux_paint::cells::CellPainter::new();
            changes.changed = tree.fragments().map(|(index, _)| index).collect();
        }
        let dirty = self.paint_fragments(&tree, &dirty);
        // Items are built for what the paint shows ([`Self::relayout`] realizes them).
        bmux_paint::update_deferred(&mut list, &tree, &changes, &dirty);
        Ok(Kept {
            tree,
            list,
            painter,
            extent,
        })
    }

    /// A new tree and display list for `viewport`.
    fn laid_fresh(&mut self, viewport: Viewport, cell: CellSize) -> Result<Kept, HtmlError> {
        let shown = scroll::painted(&self.scroll, cell);
        let size = self.layout_space(viewport, cell);
        let font = MonospaceFont::cells(cell.width, cell.height);
        // Cells cannot turn glyphs: vertical text stacks upright, a row per glyph.
        let measurer = Measurer {
            inner: TextEngineMeasurer::shared(&font, &self.cell_shapes.1).all_upright(),
        };
        let stop = self.progressive_stop(cell);
        let Some(boxes) = self.boxes.as_mut() else {
            return Err(HtmlError::new(ErrorKind::Layout, "no box tree"));
        };
        boxes.set_progressive_stop(stop);
        boxes.set_parallel(self.parallel.clone());
        boxes.set_progressive_panes(stop.map(|_| shown.clone()));
        let mut tree = boxes.layout_with_scroll(size, &measurer, &shown);
        self.progress.pending = boxes.partial();
        let _ = tree.take_changes();
        let clean = self.paint_dirty.is_empty() && !self.paint_all;
        if !clean {
            self.paint_epoch += 1;
        }
        self.paint_dirty.clear();
        self.paint_all = false;
        let mut list = bmux_paint::build_deferred(&tree);
        // The layout kept at the width before (a new width: `place_tree`) painted the same
        // document: what its list derived from it still holds.
        if clean && let Some(retained) = self.retained.as_mut() {
            list.inherit(&mut retained.list);
        }
        Ok(Kept {
            tree,
            list,
            painter: bmux_paint::cells::CellPainter::new(),
            extent: None,
        })
    }

    /// The fragments whose painted items may have changed with `elements` (id bits): their
    /// own and their flat-tree descendants' (decorations, backgrounds, links and opacity
    /// pass down), generated content included.
    fn paint_fragments(&self, tree: &FragmentTree, elements: &[u64]) -> Vec<usize> {
        let dom = &self.native.dom;
        let mut out = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for &bits in elements {
            let Some(root) = Id::from_bits(bits).filter(|&id| dom.is_alive(id)) else {
                continue;
            };
            let mut stack = vec![root];
            while let Some(node) = stack.pop() {
                if !seen.insert(node.to_bits()) {
                    continue;
                }
                out.extend_from_slice(tree.fragments_of(NodeKey(node.to_bits())));
                for kind in [
                    Generated::Before,
                    Generated::After,
                    Generated::Marker,
                    Generated::Backdrop,
                    Generated::BeforeText,
                    Generated::AfterText,
                    Generated::MarkerText,
                ] {
                    out.extend_from_slice(tree.fragments_of(NodeKey(generated_key(node, kind))));
                }
                stack.extend(dom.flat_tree_children(node));
            }
        }
        out
    }

    /// The elements that take part in `content-visibility` at the current style
    /// generation (see [`Visibility`]).
    fn visibility(&mut self) -> &Visibility {
        use bmux_css::properties::keywords::ContentVisibility;
        let generation = self.styles.generation;
        if self
            .auto_visibility
            .as_ref()
            .is_none_or(|visibility| visibility.generation != generation)
        {
            let mut visibility = Visibility {
                generation,
                ..Visibility::default()
            };
            for (&bits, style) in &self.styles.nodes {
                let reset = &style.layout.reset;
                if reset.content_visibility == ContentVisibility::Auto {
                    visibility.auto.push(bits);
                }
                if reset.contain_intrinsic_width.auto || reset.contain_intrinsic_height.auto {
                    visibility.intrinsic.insert(bits, reset.content_visibility);
                }
            }
            self.auto_visibility = Some(visibility);
        }
        self.auto_visibility.get_or_insert_with(Visibility::default)
    }

    /// The flat-tree inclusive ancestors (id bits) of what makes `content-visibility:
    /// auto` contents relevant to the user wherever they are (CSS Contain 2 §4.1): the
    /// focused element, the selection's ends, top-layer and `:target` elements, and the
    /// target the host is revealing ([`LayoutEngine::keep_relevant`]).
    fn relevant_paths(&mut self) -> std::collections::BTreeSet<u64> {
        let dom = &mut self.native.dom;
        let document = dom.document();
        let mut starts: Vec<Id> = dom.top_layer_and_targets();
        starts.extend(dom.focused_element(document));
        starts.extend(dom.selection_anchor(document).map(|point| point.node));
        starts.extend(dom.selection_focus(document).map(|point| point.node));
        starts.extend(self.revealed.as_ref().map(|revealed| revealed.target));
        let mut out = std::collections::BTreeSet::new();
        for start in starts {
            let mut node = Some(start);
            while let Some(at) = node.filter(|&at| dom.is_alive(at)) {
                if !out.insert(at.to_bits()) {
                    break;
                }
                node = dom.flat_tree_parent(at);
            }
        }
        out
    }

    /// The `content-visibility: auto` elements whose contents skip layout: those not
    /// relevant to the user, which is when their box in `laid` (the latest layout) is off
    /// the root window and its margin (or was not laid out yet), and nothing in them is
    /// focused, selected, in the top layer, targeted or being revealed. Without a root
    /// window, or for whole-document needs, none (the host shows the whole document).
    ///
    /// With the last remembered sizes (CSS Sizing 4 §6.4) of the elements with
    /// `contain-intrinsic-size: auto …`: the content-box size `laid` gave each that laid its
    /// contents out, kept while its contents skip, and forgotten once it no longer says
    /// `auto` (or is gone).
    fn content_skips(
        &mut self,
        laid: Option<(&FragmentTree, CellSize)>,
    ) -> bmux_layout::ContentSkips {
        self.visibility();
        // The same inputs as last time: the same answer (a layout and the check after it,
        // and a page laid out again at a width it has a layout for, ask twice).
        let key = self.skips_key(laid);
        if let Some((_, skips)) = self.skips_memo.iter().find(|(memo, _)| *memo == key) {
            return skips.clone();
        }
        let skips = self.compute_skips(laid);
        // A few: the layouts kept at other widths ask too.
        if self.skips_memo.len() >= 4 {
            self.skips_memo.remove(0);
        }
        self.skips_memo.push((key, skips.clone()));
        skips
    }

    /// What [`Self::content_skips`] reads, as a value to compare.
    fn skips_key(&mut self, laid: Option<(&FragmentTree, CellSize)>) -> SkipsKey {
        let dom = &mut self.native.dom;
        let document = dom.document();
        let point = |p: Option<bmux_dom::BoundaryPoint>| p.map(|p| (p.node.to_bits(), p.offset));
        SkipsKey {
            tree: laid.map(|(tree, cell)| (tree.serial(), tree.epoch(), cell.height.to_bits())),
            window: self.root_window.clone().filter(|_| !self.progress.whole),
            styles: (self.styles.generation, dom.version()),
            focus: dom.focused_element(document).map(Id::to_bits),
            selection: (
                point(dom.selection_anchor(document)),
                point(dom.selection_focus(document)),
            ),
            flagged: dom
                .top_layer_and_targets()
                .iter()
                .map(|id| id.to_bits())
                .collect(),
            revealed: self
                .revealed
                .as_ref()
                .map(|revealed| revealed.target.to_bits()),
            inputs: self.skips_inputs,
        }
    }

    /// [`Self::content_skips`] worked out.
    fn compute_skips(
        &mut self,
        laid: Option<(&FragmentTree, CellSize)>,
    ) -> bmux_layout::ContentSkips {
        let mut skips = bmux_layout::ContentSkips::default();
        let Some(visibility) = self.auto_visibility.take() else {
            return skips;
        };
        if let Some(boxes) = self.boxes.as_ref() {
            skips.remembered = boxes
                .skipped_contents()
                .remembered
                .iter()
                .filter(|(key, _)| visibility.intrinsic.contains_key(&key.0))
                .map(|(&key, &size)| (key, size))
                .collect();
        }
        if let Some((tree, _)) = laid {
            for &bits in &self.shown_contents {
                if !visibility.intrinsic.contains_key(&bits) {
                    continue;
                }
                let key = NodeKey(bits);
                if let Some(&index) = tree.fragments_of(key).first() {
                    skips
                        .remembered
                        .insert(key, tree.content_rect(index).size());
                }
            }
        }
        let window = self.root_window.clone().filter(|_| !self.progress.whole);
        if let Some(rows) = window
            && !visibility.auto.is_empty()
        {
            let forced = self.relevant_paths();
            let margin = rows.end.saturating_sub(rows.start).max(1);
            let cell_h = laid.map_or(1.0, |(_, cell)| cell.height);
            #[allow(clippy::cast_precision_loss)]
            // Rows are far below f32 precision limits.
            let (top, bottom) = (
                rows.start.saturating_sub(margin) as f32 * cell_h,
                rows.end.saturating_add(margin) as f32 * cell_h,
            );
            for &bits in &visibility.auto {
                let key = NodeKey(bits);
                let near = laid.is_some_and(|(tree, _)| {
                    tree.fragments_of(key).first().is_some_and(|&index| {
                        let rect = tree.rect(index);
                        rect.y < bottom && rect.bottom() > top
                    })
                });
                if !near && !forced.contains(&bits) {
                    skips.skipped.insert(key);
                }
            }
        }
        self.auto_visibility = Some(visibility);
        skips
    }

    /// Note which elements with `contain-intrinsic-size: auto …` the layout just made laid
    /// their contents out (their sizes are remembered from it), and which
    /// `content-visibility: auto` elements started or stopped skipping their contents
    /// since the previous layout (`contentvisibilityautostatechange`).
    fn note_contents(&mut self) {
        use bmux_css::properties::keywords::ContentVisibility;
        self.visibility();
        let (Some(visibility), Some(boxes)) = (self.auto_visibility.as_ref(), self.boxes.as_ref())
        else {
            return;
        };
        let noted = (visibility.generation, self.skips_set);
        if self.noted == Some(noted) {
            return;
        }
        self.noted = Some(noted);
        let skipped = &boxes.skipped_contents().skipped;
        let shown: Vec<u64> = visibility
            .intrinsic
            .iter()
            .filter(|&(&bits, &cv)| match cv {
                ContentVisibility::Visible => true,
                ContentVisibility::Hidden => false,
                ContentVisibility::Auto => !skipped.contains(&NodeKey(bits)),
            })
            .map(|(&bits, _)| bits)
            .collect();
        // Other elements' sizes are remembered from layouts now: what reads them is
        // computed again.
        if shown != self.shown_contents {
            self.shown_contents = shown;
            self.skips_inputs += 1;
        }
        if self.skip_states.len() > visibility.auto.len() {
            self.skip_states.clear();
        }
        for &bits in &visibility.auto {
            self.skip_states
                .insert(bits, skipped.contains(&NodeKey(bits)));
        }
    }

    /// Where the root's flow may stop (progressive layout): below the root window and its
    /// margin, when the host shows a window and nothing needs the whole document.
    fn progressive_stop(&self, cell: CellSize) -> Option<f32> {
        // The layout after a stopped one lays out the rest.
        if self.progress.whole || self.progress.pending {
            return None;
        }
        let rows = self.root_window.as_ref()?;
        let margin = rows.end.saturating_sub(rows.start).max(1);
        #[allow(clippy::cast_precision_loss)]
        // Rows are far below f32 precision limits.
        let stop = rows.end.saturating_add(margin) as f32 * cell.height;
        Some(stop)
    }

    /// What a layout painted now shows (see [`Laid::shows`]).
    const fn shows(&self) -> (u64, u64, u64, u64) {
        (
            self.version(),
            self.styles.generation,
            self.images.completions,
            self.paint_epoch,
        )
    }

    const fn layout_key(&self, viewport: Viewport) -> (u64, u64, u64, Viewport) {
        (
            self.version(),
            self.styles.generation,
            self.images.completions,
            viewport,
        )
    }

    /// Fill in what a projected snapshot of `tree` lacks: viewport, title, extent (the
    /// document's `cols` and `rows` before the viewport's overflow), scroll containers,
    /// focus order and row bands.
    fn dress(
        &mut self,
        snapshot: &mut LayoutSnapshot,
        (tree, list): (&FragmentTree, &bmux_paint::DisplayList),
        viewport: Viewport,
        (cols, rows): (u32, u32),
    ) {
        let cell = CellSize {
            width: f32::from(viewport.cell_px.width.max(1)),
            height: f32::from(viewport.cell_px.height.max(1)),
        };
        snapshot.viewport = Some(viewport);
        snapshot.title = self.cached_title();
        let (clip_x, clip_y) = self.boxes.as_ref().map_or((false, false), |boxes| {
            boxes.box_tree().viewport_overflow().clips()
        });
        snapshot.cols = if clip_x {
            u32::from(viewport.cols)
        } else {
            cols.max(u32::from(viewport.cols))
        };
        snapshot.rows = if clip_y {
            rows.min(u32::from(viewport.rows))
        } else {
            rows
        };
        // The page's panes, then those composed frames brought (theirs and their roots').
        let framed = std::mem::take(&mut snapshot.scroll_containers);
        snapshot.scroll_containers = self.scroll_containers(tree, cell);
        snapshot.scroll_containers.extend(framed);
        // Sequential focus order (HTML 6.6.3): positive `tabindex` ascending, then
        // `tabindex` 0 in shadow-including flat-tree order (slotted content where its
        // slot is), then negative (click-focusable only), never by geometry.
        // Scroll steps and most changes list the same focus targets in the same order:
        // reuse the order.
        let key: Vec<(NodeId, i32)> = snapshot
            .focusables
            .iter()
            .map(|focusable| (focusable.node, focusable.tab_index))
            .collect();
        let permutation = self.focus_permutation(key, (tree, list));
        let mut unsorted: Vec<Option<crate::models::Focusable>> =
            std::mem::take(&mut snapshot.focusables)
                .into_iter()
                .map(Some)
                .collect();
        snapshot.focusables = permutation
            .into_iter()
            .filter_map(|index| unsorted.get_mut(index).and_then(Option::take))
            .collect();
        index_bands(snapshot, DEFAULT_BAND_ROWS);
    }

    /// What the latest layout paints of the whole document as `request` asks, hidden items
    /// included (see [`LayoutEngine::snapshot`]): only the fragments the request needs are
    /// built and projected, and the whole document's metadata is kept for the layout.
    fn whole_snapshot(&mut self, request: &SnapshotRequest) -> Option<Arc<LayoutSnapshot>> {
        let mut laid = self.laid.take()?;
        // The metadata alone does not change until the next layout or scroll.
        let cacheable = request.text == SnapshotText::Nothing
            && request.metadata
            && self.frames.is_empty()
            && !self.scroll_dirty;
        if cacheable
            && let Some((_, kept)) = laid
                .whole_metadata
                .iter()
                .find(|(offsets, _)| *offsets == request.offsets)
        {
            let kept = Arc::clone(kept);
            self.laid = Some(laid);
            return Some(kept);
        }
        let origin = request.offsets == SnapshotOffsets::Origin;
        if origin {
            laid.tree.set_scroll(&ScrollState::default());
        }
        let fragments = self.requested_fragments(&laid, request);
        let source = self.paint_source();
        if request.metadata {
            bmux_paint::realize_metadata(&mut laid.list, &laid.tree, &source);
        }
        bmux_paint::realize(&mut laid.list, &laid.tree, &source, &fragments);
        let mut snapshot = bmux_paint::cells::project_fragments(
            &laid.list,
            &laid.tree,
            laid.cell,
            &fragments,
            request.metadata,
        )
        .snapshot;
        // Frames go where the projected tree has their `<iframe>`s.
        if !self.frames.is_empty() {
            let keys = self.frame_keys();
            compose_frames(
                &mut self.frames,
                &keys,
                (&laid.tree, laid.cell),
                (&mut snapshot, self.viewport, Some(request)),
                &BTreeMap::new(),
            );
        }
        if origin {
            laid.tree
                .set_scroll(&scroll::painted(&self.scroll, laid.cell));
            // Gathered at the offsets the tree had.
            laid.rects = std::cell::OnceCell::new();
        }
        self.dress(
            &mut snapshot,
            (&laid.tree, &laid.list),
            self.viewport,
            laid.extent,
        );
        let snapshot = Arc::new(snapshot);
        if cacheable {
            laid.whole_metadata
                .push((request.offsets, Arc::clone(&snapshot)));
        }
        self.laid = Some(laid);
        Some(snapshot)
    }

    /// The fragments of the latest layout whose items `request` paints, in paint order
    /// (see [`SnapshotRequest`]).
    fn requested_fragments(&self, laid: &Laid, request: &SnapshotRequest) -> Vec<usize> {
        let tree = &laid.tree;
        let source = self.paint_source();
        let texts = || {
            laid.texts
                .get_or_init(|| bmux_paint::query::TextIndex::new(tree, &source))
        };
        let picked = match &request.text {
            SnapshotText::Nothing => return Vec::new(),
            SnapshotText::Containing(query) => Some(texts().containing(tree, &source, query)),
            SnapshotText::Markers => Some(texts().markers(tree, &source)),
            _ => None,
        };
        #[allow(clippy::cast_precision_loss)]
        // Rows are far below f32 precision limits.
        let rows = request.rows.as_ref().map(|rows| {
            let px = |row: u32| row as f32 * laid.cell.height;
            bmux_paint::cells::fragments_on_rows(tree, (px(rows.start), px(rows.end)))
        });
        match (picked, rows) {
            (None, None) => tree.paint_order(),
            (None, Some(rows)) => rows,
            (Some(picked), rows) => {
                let picked = bmux_paint::cells::in_paint_order(tree, &picked);
                match rows {
                    None => picked,
                    Some(rows) => {
                        let on: std::collections::BTreeSet<usize> = rows.into_iter().collect();
                        picked
                            .into_iter()
                            .filter(|index| on.contains(index))
                            .collect()
                    }
                }
            }
        }
    }

    /// The document laid out on pages with `@media print` styles (see
    /// [`LayoutEngine::paginate`]), each page painted to cells; screen styles return for the
    /// next layout.
    fn print(&mut self, setup: &crate::seams::PrintSetup) -> Vec<crate::seams::PrintedPage> {
        let cell = CellSize {
            width: f32::from(setup.cell.width.max(1)),
            height: f32::from(setup.cell.height.max(1)),
        };
        // Styles for print, with the default page area as the viewport media queries see.
        let [top, right, bottom, left] = setup.margins;
        let cells = |px: f32, size: f32| {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            // Page areas are a few thousand px at most.
            let n = (px / size).floor().clamp(1.0, f32::from(u16::MAX)) as u16;
            n
        };
        let viewport = Viewport {
            cols: cells(setup.page.0 - left - right, cell.width),
            rows: cells(setup.page.1 - top - bottom, cell.height),
            cell_px: setup.cell,
            color_scheme: setup.color_scheme,
        };
        self.parse_all();
        self.styles.set_media(bmux_css::media::MediaType::Print);
        // A printed page is whole: it waits for what is still loading.
        self.assets.wait_for_loads(true);
        self.restyle(viewport);
        // The sizes of images and the like are those of the print styles, whether or not the
        // document was laid out for a screen before.
        self.prepare_replaced(cell, None);
        // (It has the sizes of before.)
        self.geometry.take();
        self.assets.wait_for_loads(false);
        let source = source::Source {
            dom: &self.native.dom,
            styles: &self.styles,
            replaced: &self.replaced,
            hidden: &self.hidden,
            geometry: false,
        };
        let mut boxes = LayoutTree::new(&source);
        let shapes = ShapeCache::new();
        let font = MonospaceFont::cells(cell.width, cell.height);
        let measurer = Measurer {
            inner: TextEngineMeasurer::shared(&font, &shapes).all_upright(),
        };
        let styles = &self.styles;
        // Each page's resolved box, by index, for its page-margin boxes.
        let mut boxes_by_page: BTreeMap<usize, bmux_css::page::PageBox> = BTreeMap::new();
        let pages = boxes.paginate_with(&measurer, &mut |request| {
            let page = styles.page_box(
                &bmux_css::page::PageContext {
                    index: request.index,
                    name: request.name,
                    left: request.left,
                    blank: request.blank,
                },
                setup.page,
                setup.margins,
            );
            let [top, right, bottom, left] = page.margins;
            let spec = bmux_layout::PageSpec {
                size: Size::new(page.size.0, page.size.1),
                margins: bmux_layout::geom::Sides::new(top, right, bottom, left),
            };
            boxes_by_page.insert(request.index, page);
            spec
        });
        let count = pages.len();
        self.printed.clear();
        let printed = pages
            .iter()
            .map(|page| {
                let page_box = boxes_by_page.get(&page.index);
                self.print_page(
                    page,
                    boxes.box_tree(),
                    (page_box, count),
                    cell,
                    setup.raster.is_some(),
                )
            })
            .collect();
        // Back to screen styles: everything restyles, and the boxes and layout are rebuilt.
        self.styles.set_media(bmux_css::media::MediaType::Screen);
        self.restyle(self.viewport);
        self.replaced_cell = None;
        self.built = None;
        self.laid = None;
        self.laid_key = None;
        self.geometry_key = None;
        printed
    }

    /// Lay out (when anything changed) for `viewport`. Contents that came into the root
    /// window or left it (`content-visibility: auto`) change what the layout skips: it
    /// lays out again with them a bounded number of times, so a frame never shows
    /// contents skipped that the window shows (and the rest goes on as pending).
    fn relayout(&mut self, viewport: Viewport) -> Result<LayoutSnapshot, HtmlError> {
        let mut snapshot = self.relayout_once(viewport)?;
        for _ in 0..SKIP_PASSES {
            if !self.skips_moved() {
                self.load_images_in_view();
                return Ok(snapshot);
            }
            self.progress.stale = true;
            snapshot = self.relayout_once(viewport)?;
        }
        if self.skips_moved() {
            self.progress.pending = true;
            snapshot.pending = true;
        }
        self.load_images_in_view();
        Ok(snapshot)
    }

    /// Loads the images that waited until they are near what the host shows, as far as it says
    /// what that is.
    fn load_images_in_view(&mut self) {
        let Some(laid) = self.laid.as_ref().filter(|_| self.images.has_later()) else {
            return;
        };
        let rows = (self.root_window.clone()).unwrap_or_else(|| 0..u32::from(self.viewport.rows));
        #[allow(clippy::cast_precision_loss)]
        // Rows are far below f32 precision limits.
        let px = |row: u32| row as f32 * laid.cell.height;
        let (top, bottom) = (px(rows.start) - NEAR_PX, px(rows.end) + NEAR_PX);
        self.images.load_later(&self.assets, |bits| {
            (laid.tree.bounding_client_rect(NodeKey(bits)))
                .is_some_and(|rect| rect.y < bottom && rect.y + rect.height > top)
        });
    }

    /// Hand the box tree the contents to skip ([`Self::content_skips`]).
    fn update_skips(&mut self) {
        // `content-visibility: auto` contents off the root window skip layout and paint.
        let laid = self.laid.take();
        let skips = self.content_skips(laid.as_ref().map(|laid| (&laid.tree, laid.cell)));
        self.laid = laid;
        if let Some(boxes) = self.boxes.as_mut()
            && *boxes.skipped_contents() != skips
        {
            let moved = boxes.skipped_contents().skipped != skips.skipped;
            self.progress.stale |= moved;
            boxes.set_skipped_contents(skips);
            if moved {
                self.skips_set += 1;
            }
            self.skips_inputs += 1;
        }
    }

    /// Whether what the latest layout skips differs from what it shows calls for.
    fn skips_moved(&mut self) -> bool {
        if self.progress.whole {
            return false;
        }
        let laid = self.laid.take();
        let next = self.content_skips(laid.as_ref().map(|laid| (&laid.tree, laid.cell)));
        self.laid = laid;
        self.boxes
            .as_ref()
            .is_some_and(|boxes| boxes.skipped_contents().skipped != next.skipped)
    }

    /// Bring the boxes up to date with the document and its styles, if they are not.
    fn build(&mut self, cell: CellSize) {
        let key = (self.version(), self.styles.generation);
        if self.built != Some(key) || self.boxes.is_none() {
            self.update_boxes(cell);
            self.built = Some(key);
        }
    }

    /// One layout pass of [`Self::relayout`].
    fn relayout_once(&mut self, viewport: Viewport) -> Result<LayoutSnapshot, HtmlError> {
        self.viewport = viewport;
        self.restyle(viewport);
        let cell = cell_size(viewport);
        self.build(cell);
        let laid_key = self.layout_key(viewport);
        // The revealed target stays relevant until the window moves on after showing it.
        if let Some(revealed) = self.revealed.as_mut() {
            if !revealed.shown {
                revealed.shown = true;
                revealed.window.clone_from(&self.root_window);
            } else if revealed.window != self.root_window {
                self.revealed = None;
            }
        }
        self.update_skips();
        let focused = self.native.dom.focused_element(self.native.dom.document());
        let Kept {
            tree,
            mut list,
            mut painter,
            extent,
        } = self.place_tree(viewport, cell, focused)?;
        self.progress.stale = false;
        self.note_contents();
        // Only the root content rows the host shows, with as many again above and below.
        let root_rows = self.root_window.clone().map(|rows| {
            let margin = rows.end.saturating_sub(rows.start).max(1);
            rows.start.saturating_sub(margin)..rows.end.saturating_add(margin)
        });
        painter.set_window(root_rows.as_ref().map(|rows| {
            #[allow(clippy::cast_precision_loss)]
            // Rows are far below f32 precision limits.
            let px = |row: u32| row as f32 * cell.height;
            (px(rows.start), px(rows.end))
        }));
        // Build the items of what this paint shows (the rest wait until they show).
        let shown = painter.painted_fragments(&list, &tree, cell);
        bmux_paint::realize(&mut list, &tree, &self.paint_source(), &shown);
        // Where each frame's `<iframe>` paints: its frame goes there.
        let framed: Vec<(usize, NodeId)> = self
            .frames
            .keys()
            .filter_map(|&element| {
                let key = self.key(element)?;
                Some((*tree.fragments_of(key).first()?, element))
            })
            .collect();
        let marked: Vec<usize> = framed.iter().map(|&(index, _)| index).collect();
        let projected = painter.paint_marking(&list, &tree, cell, &marked);
        let marks: BTreeMap<NodeId, [usize; 4]> = projected
            .marks
            .iter()
            .filter_map(|&(index, at)| {
                framed
                    .iter()
                    .find(|&&(i, _)| i == index)
                    .map(|&(_, element)| (element, at))
            })
            .collect();
        let mut snapshot = projected.snapshot;
        snapshot.root_rows = root_rows;
        snapshot.pending = self.progress.pending;
        // The root scroller's scrollable overflow: what scroll containers clip does not
        // extend the document, so scrolling them does not change it.
        let (cols, rows) = extent.unwrap_or_else(|| document_extent(&tree, &snapshot, cell));
        if !self.frames.is_empty() {
            let keys = self.frame_keys();
            compose_frames(
                &mut self.frames,
                &keys,
                (&tree, cell),
                (&mut snapshot, viewport, None),
                &marks,
            );
        }
        self.dress(&mut snapshot, (&tree, &list), viewport, (cols, rows));
        let document = self.native.dom.document();
        self.native.dom.clear_layout_dirty(document);
        self.laid = Some(Laid {
            tree,
            list,
            painter,
            extent: (cols, rows),
            focused,
            cell,
            rects: std::cell::OnceCell::new(),
            cols: viewport.cols,
            shows: self.shows(),
            whole_metadata: Vec::new(),
            texts: std::cell::OnceCell::new(),
        });
        self.laid_key = Some(laid_key);
        self.geometry_key = Some(laid_key);
        self.scroll_dirty = false;
        Ok(snapshot)
    }

    /// Whether a frame's page says `need` (it changed since the latest composition).
    fn frames_need(&self, need: impl Fn(&dyn Page) -> bool) -> bool {
        self.frames
            .values()
            .any(|slot| slot.sub.page.try_borrow().is_ok_and(|page| need(&*page)))
    }

    /// Ask the frame page holding `node` (a namespaced frame node) with the id its page
    /// knows it by; returns the answer and the frame's `<iframe>`.
    fn in_frame_of<T>(
        &self,
        node: NodeId,
        ask: impl FnOnce(&dyn Page, NodeId) -> T,
    ) -> Option<(T, NodeId)> {
        let frame = node.frame();
        // A direct frame's node, or a frame of a frame (its page namespaces it).
        let (&element, slot) = self
            .frames
            .iter()
            .find(|(_, slot)| slot.sub.id == frame)
            .or_else(|| {
                self.frames.iter().find(|(_, slot)| {
                    slot.sub
                        .page
                        .try_borrow()
                        .is_ok_and(|page| page.frames().iter().any(|(_, sub)| sub.id == frame))
                })
            })?;
        let local = if slot.sub.id == frame {
            node.local()
        } else {
            node
        };
        let page = slot.sub.page.try_borrow().ok()?;
        Some((ask(&*page, local), element))
    }

    /// [`Self::in_frame_of`] with the frame page borrowed mutably.
    fn in_frame_of_mut<T>(
        &self,
        node: NodeId,
        ask: impl FnOnce(&mut dyn Page, NodeId) -> T,
    ) -> Option<T> {
        let frame = node.frame();
        let slot = self.frames.values().find(|slot| slot.sub.id == frame)?;
        let mut page = slot.sub.page.try_borrow_mut().ok()?;
        Some(ask(&mut *page, node.local()))
    }

    /// The root scroller of the frame shown in `element`, as a scroll port of this page.
    fn frame_port(&self, element: NodeId) -> Option<crate::seams::ScrollPort> {
        let slot = self.frames.get(&element)?;
        let (content, visible) = slot.place?;
        let cell = self.laid.as_ref()?.cell;
        let (cw, ch) = (f64::from(cell.width), f64::from(cell.height));
        let max = slot.max_scroll(content);
        Some(crate::seams::ScrollPort {
            node: element,
            offset: (
                f64::from(slot.scroll.col) * cw,
                f64::from(slot.scroll.row) * ch,
            ),
            max: (f64::from(max.col) * cw, f64::from(max.row) * ch),
            rect: [
                f64::from(content.col) * cw,
                f64::from(content.row) * ch,
                f64::from(content.width) * cw,
                f64::from(content.height) * ch,
            ],
            user: (true, true),
            visible: !visible.is_empty(),
        })
    }

    /// A frame document's scroll port as one of this page's: namespaced and moved to
    /// where the frame shows (`place`: the frame's content box, root scroll).
    fn port_from_frame(
        &self,
        mut port: crate::seams::ScrollPort,
        (content, scroll, frame): (CellRect, CellPoint, crate::models::FrameId),
    ) -> crate::seams::ScrollPort {
        let cell = self.laid.as_ref().map_or(
            CellSize {
                width: 1.0,
                height: 1.0,
            },
            |laid| laid.cell,
        );
        let (cw, ch) = (f64::from(cell.width), f64::from(cell.height));
        port.node = port.node.in_frame(frame);
        port.rect[0] = (f64::from(content.col) - f64::from(scroll.col)).mul_add(cw, port.rect[0]);
        port.rect[1] = (f64::from(content.row) - f64::from(scroll.row)).mul_add(ch, port.rect[1]);
        port
    }

    /// The page as display lists see it.
    const fn paint_source(&self) -> paint::PageSource<'_> {
        paint::PageSource {
            page: &self.native,
            styles: &self.styles,
            assets: &self.assets,
            images: &self.images,
            frames: Some(&self.frames),
        }
    }

    /// The attached frames' elements with their layout keys.
    fn frame_keys(&self) -> Vec<(NodeId, Option<NodeKey>)> {
        self.frames
            .keys()
            .map(|&node| (node, self.key(node)))
            .collect()
    }

    fn event_target(&self, target: EventTargetId) -> Option<bmux_dom::EventTarget> {
        match target {
            EventTargetId::Window => Some(bmux_dom::EventTarget::Window),
            EventTargetId::Node(node) => self.id(node).map(bmux_dom::EventTarget::Node),
        }
    }

    fn title(&self) -> Option<String> {
        let dom = self.dom();
        dom.descendants(dom.document())
            .find(|&node| dom.is_html_element(node, "title"))
            .map(|title| {
                dom.descendant_text_content(title)
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .filter(|title| !title.is_empty())
    }

    /// Whether anything came in, or changed, that the styles do not show yet.
    fn has_news(&self) -> bool {
        (!self.is_held && self.parser.as_ref().is_some_and(PausingParser::has_news))
            || self.styles.has_arrivals(&self.assets)
            || self.images.has_arrivals(&self.assets)
            || self.native.dom.has_pending_invalidations()
    }

    /// Lay out again if the document changed since the latest layout.
    fn ensure_layout(&mut self) {
        // Skipped contents are relevant to whole-document queries (find in page, focus
        // navigation, fragments: CSS Contain 2 §4.1): lay them out.
        let skipping = self
            .boxes
            .as_ref()
            .is_some_and(|boxes| !boxes.skipped_contents().skipped.is_empty());
        if skipping {
            self.progress.stale = true;
        }
        if self.needs_layout() || skipping {
            // Whole-document queries: no progressive stop.
            self.progress.whole = true;
            let _ = self.relayout(self.viewport);
            self.progress.whole = false;
        }
    }

    /// Run `query` on the script geometry layout of the latest layout's state, laying it
    /// out first when the document changed.
    fn with_geometry<R>(&self, query: impl FnOnce(&FragmentTree) -> R) -> Option<R> {
        let key = self.geometry_key?;
        let viewport = key.3;
        let mut geometry = self.geometry.borrow_mut();
        if let Some(g) = geometry.as_mut()
            && g.key == key
            && g.tree.scroll_state() != &self.scroll
        {
            g.tree.set_scroll(&self.scroll);
        }
        if geometry.as_ref().is_none_or(|g| g.key != key) {
            // Real font metrics: each style's system font, as a browser here would use.
            let measurer = &self.geometry_fonts;
            let cell = viewport.cell_px;
            let size = Size::new(
                AvailableSpace::Definite(f32::from(viewport.cols) * f32::from(cell.width)),
                AvailableSpace::Definite(f32::from(viewport.rows.max(1)) * f32::from(cell.height)),
            );
            if let Some(g) = geometry.as_mut() {
                (g.boxes).layout_into(size, measurer, &self.scroll, &mut g.tree);
                // (Nothing is painted from it.)
                g.tree.take_changes();
                g.key = key;
            } else {
                let mut boxes = LayoutTree::new(&self.source(true));
                let tree = boxes.layout_with_scroll(size, measurer, &self.scroll);
                *geometry = Some(Geometry {
                    key,
                    boxes,
                    unasked: 0,
                    tree,
                });
            }
        }
        if let Some(g) = geometry.as_mut() {
            g.unasked = 0;
        }
        geometry.as_ref().map(|g| query(&g.tree))
    }

    /// A node's border box in CSS px from the script geometry layout.
    fn rect_px(&self, node: NodeId) -> Option<bmux_layout::geom::Rect> {
        let id = self.id(node)?;
        self.with_geometry(|tree| tree.bounding_client_rect(NodeKey(id.to_bits())))
            .flatten()
    }

    /// The box of `node` in the document laid out as `from` and as `to`, if it has a height in both.
    fn in_both(
        node: Id,
        from: &FragmentTree,
        to: &FragmentTree,
    ) -> Option<[bmux_layout::geom::Rect; 2]> {
        let key = NodeKey(node.to_bits());
        let boxes = [
            from.bounding_client_rect(key)?,
            to.bounding_client_rect(key)?,
        ];
        boxes.iter().all(|rect| rect.height > 0.0).then_some(boxes)
    }

    /// Where height `y` of the document laid out as `from` is in the one laid out as `to`: as far
    /// down the innermost element there, or between the two it is between.
    fn map_height(&self, y: f32, from: &FragmentTree, to: &FragmentTree) -> f32 {
        let dom = self.dom();
        let mut above = (0.0, 0.0);
        let mut below = (from.document_size().height, to.document_size().height);
        let mut pending = dom.flat_tree_children(dom.document());
        while !pending.is_empty() {
            // The largest of those there: the content, not what is beside it.
            let mut inner: Option<(Id, [bmux_layout::geom::Rect; 2])> = None;
            while let Some(node) = pending.pop() {
                if !dom.node(node).is_element() {
                    continue;
                }
                let Some([a, b]) = Self::in_both(node, from, to) else {
                    // (`display: contents` has no box, but what is in it may.)
                    if from.fragments_of(NodeKey(node.to_bits())).is_empty() {
                        pending.extend(dom.flat_tree_children(node));
                    }
                    continue;
                };
                let (start, end) = ((a.y, b.y), (a.bottom(), b.bottom()));
                if end.0 <= y {
                    if end.0 > above.0 {
                        above = end;
                    }
                } else if start.0 > y {
                    if start.0 < below.0 {
                        below = start;
                    }
                } else if inner
                    .is_none_or(|(_, [inner, _])| a.width * a.height > inner.width * inner.height)
                {
                    inner = Some((node, [a, b]));
                }
            }
            if let Some((node, [a, b])) = inner {
                above = (a.y, b.y);
                below = (a.bottom(), b.bottom());
                pending = dom.flat_tree_children(node);
            }
        }
        let (from, to) = (below.0 - above.0, (below.1 - above.1).max(0.0));
        if from <= 0.0 {
            return above.1;
        }
        ((y - above.0) / from).clamp(0.0, 1.0).mul_add(to, above.1)
    }
}

/// Apply the child list changes of the `changed` elements that the box tree can take in
/// place ([`LayoutTree::splice_children`]: an element inserted into or removed from a
/// container of blocks touches that child, not its siblings), and drop from `changed`
/// those elements and the new subtrees' elements (built with their boxes).
fn splice(
    boxes: &mut LayoutTree,
    source: &source::Source<'_>,
    lists: &[(Id, Id, bool)],
    changed: &mut Vec<NodeKey>,
) {
    let dom = source.dom;
    // Only block containers of blocks take changes in place: gather the changes of those.
    let eligible: std::collections::BTreeSet<Id> = changed
        .iter()
        .filter(|&&key| boxes.can_splice(key))
        .filter_map(|key| Id::from_bits(key.0))
        .collect();
    if eligible.is_empty() {
        return;
    }
    let mut by_parent: BTreeMap<Id, Vec<(Id, bool)>> = BTreeMap::new();
    for &(node, parent, inserted) in lists {
        if eligible.contains(&parent) {
            by_parent.entry(parent).or_default().push((node, inserted));
        }
    }
    let mut spliced = std::collections::BTreeSet::new();
    let mut new = std::collections::BTreeSet::new();
    for &key in changed.iter() {
        let Some(parent) = Id::from_bits(key.0).filter(|&id| dom.is_alive(id)) else {
            continue;
        };
        let Some(events) = by_parent.get(&parent) else {
            continue;
        };
        // A node's first change says whether it was a child before, its last whether it
        // is one now.
        let mut first: BTreeMap<Id, bool> = BTreeMap::new();
        let mut last: BTreeMap<Id, bool> = BTreeMap::new();
        for &(node, inserted) in events {
            first.entry(node).or_insert(inserted);
            last.insert(node, inserted);
        }
        let removed: Vec<NodeKey> = first
            .iter()
            .filter(|&(_, &inserted)| !inserted)
            .map(|(node, _)| NodeKey(node.to_bits()))
            .collect();
        let inserted: Vec<Id> = last
            .iter()
            .filter(|&(&node, &inserted)| {
                inserted && dom.is_alive(node) && dom.parent(node) == Some(parent)
            })
            .map(|(&node, _)| node)
            .collect();
        let keys: Vec<NodeKey> = inserted
            .iter()
            .map(|node| NodeKey(node.to_bits()))
            .collect();
        if boxes.splice_children(source, key, &keys, &removed) {
            spliced.insert(key);
            new.extend(inserted);
        }
    }
    if spliced.is_empty() {
        return;
    }
    changed.retain(|key| {
        if spliced.contains(key) {
            return false;
        }
        let mut at = Id::from_bits(key.0).filter(|&id| dom.is_alive(id));
        while let Some(node) = at {
            if new.contains(&node) {
                return false;
            }
            at = dom.parent(node);
        }
        true
    });
}

/// The document's extent in cells (columns, rows): every fragment and painted item, each
/// cut to its clip, so content scroll containers clip does not extend it.
fn document_extent(tree: &FragmentTree, snapshot: &LayoutSnapshot, cell: CellSize) -> (u32, u32) {
    let items = snapshot
        .runs
        .iter()
        .filter_map(|run| clipped(run.rect(), run.clip))
        .chain(
            snapshot
                .islands
                .iter()
                .filter_map(|island| clipped(island.rect, island.clip)),
        )
        .chain(
            snapshot
                .boxes
                .iter()
                .filter_map(|item| clipped(item.rect, item.clip)),
        )
        .fold((0, 0), |(cols, rows), rect| {
            (cols.max(rect.right()), rows.max(rect.bottom()))
        });
    (
        items.0.max(fragments_extent(tree, cell, Edge::Right)),
        items.1.max(fragments_extent(tree, cell, Edge::Bottom)),
    )
}

/// The nodes of the focus targets `list` paints, hidden or not.
fn focus_targets<'a>(
    list: &'a bmux_paint::DisplayList,
    tree: &FragmentTree,
) -> impl Iterator<Item = NodeId> + 'a {
    list.meta_order(tree).iter().flat_map(move |&index| {
        list.items_of(index).iter().filter_map(|item| match item {
            bmux_paint::DisplayItem::Box(item) if item.focus.is_some() && !item.generated => {
                Some(item.node)
            }
            _ => None,
        })
    })
}

/// An item a clip cuts away entirely does not count (an empty one counts where it shows).
fn clipped(rect: CellRect, clip: Option<CellRect>) -> Option<CellRect> {
    clip.map_or(Some(rect), |clip| {
        let cut = rect.intersection(&clip);
        (!cut.is_empty() || (rect.is_empty() && clip.contains(CellPoint::new(rect.col, rect.row))))
            .then_some(cut)
    })
}

/// Which extent of the document to find.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Edge {
    Right,
    Bottom,
}

/// The largest right or bottom edge, in cells, of any fragment's box cut to its clip
/// (except the document's own and line boxes; off-canvas boxes do not count), found by a
/// best-first search over the subtrees' bounds instead of every fragment: the content of
/// scroll containers (inside their boxes) is never visited, and a subtree whose bounds end
/// before the best edge so far is skipped.
fn fragments_extent(tree: &FragmentTree, cell: CellSize, edge: Edge) -> u32 {
    use bmux_layout::snap::snap_rect;
    let size = match edge {
        Edge::Right => cell.width,
        Edge::Bottom => cell.height,
    };
    let far = |rect: bmux_layout::snap::CellRect| match edge {
        Edge::Right => rect.col_end(),
        Edge::Bottom => rect.row_end(),
    };
    // An upper bound of the edge any fragment of a subtree reaches.
    let bound = |index: usize| -> i64 {
        let Some(flat) = tree.get(index) else {
            return i64::MIN;
        };
        let bounds = tree
            .bounds(index)
            .translate(tree.layer_offset(flat.layer).total());
        let mut reach = i64::from(far(snap_rect(bounds, cell)));
        if let Some(clip) = tree.clip_rect(index) {
            reach = reach.min(i64::from(far(snap_rect(clip, cell))).max(0));
        }
        reach
    };
    let mut best: i64 = 0;
    let mut heap = std::collections::BinaryHeap::new();
    heap.push((bound(0), 0usize));
    while let Some((reach, index)) = heap.pop() {
        if reach <= best {
            break;
        }
        let Some(flat) = tree.get(index) else {
            continue;
        };
        if index != 0
            && !matches!(
                flat.fragment.kind,
                bmux_layout::fragment::FragmentKind::Line { .. }
            )
        {
            let snapped = snap_rect(tree.rect(index), cell);
            if snapped.col_end() > 0 && snapped.row_end() > 0 {
                let rect = scroll::to_cells(snapped);
                let clip = tree
                    .clip_rect(index)
                    .map(|clip| scroll::to_cells(snap_rect(clip, cell)));
                if let Some(cut) = clipped(rect, clip) {
                    let value = match edge {
                        Edge::Right => cut.right(),
                        Edge::Bottom => cut.bottom(),
                    };
                    best = best.max(i64::from(value));
                }
            }
        }
        // A scroll container's content lies inside its box.
        if tree.child_layer(index) != flat.layer {
            continue;
        }
        #[allow(clippy::cast_precision_loss)]
        // Cell counts are far below f32 precision limits.
        let threshold = (best as f32 - 1.0) * size;
        let offset = tree.layer_offset(flat.layer).total();
        let positions: Option<Vec<usize>> = match edge {
            Edge::Bottom => tree.children_reaching(index, threshold - offset.y, f32::INFINITY),
            Edge::Right => tree.children_right(index).map(|right| {
                if right + offset.x <= threshold {
                    Vec::new()
                } else {
                    (0..flat.children.len()).collect()
                }
            }),
        };
        let mut push = |child: usize| {
            let reach = bound(child);
            if reach > best {
                heap.push((reach, child));
            }
        };
        match positions {
            Some(positions) => {
                for position in positions {
                    if let Some(&child) = flat.children.get(position) {
                        push(child);
                    }
                }
            }
            None => {
                for &child in &flat.children {
                    push(child);
                }
            }
        }
    }
    u32::try_from(best.max(0)).unwrap_or(u32::MAX)
}

/// Whether an element sits in the rendered tree (no `display: none` ancestor, not
/// hidden by a closed `<details>` or a `<select>`). `known` holds the answers so far, so
/// that every element of a deep tree does not climb it all.
fn renders(
    dom: &bmux_dom::Dom,
    styles: &Styles,
    element: Id,
    known: &mut BTreeMap<Id, bool>,
) -> bool {
    let mut climbed = Vec::new();
    let mut at = element;
    let answer = loop {
        if let Some(&answer) = known.get(&at) {
            break answer;
        }
        climbed.push(at);
        let Some(parent) = dom.flat_tree_parent(at).or_else(|| dom.parent(at)) else {
            break true;
        };
        if !dom.node(parent).is_element() {
            break true;
        }
        if !source::is_box_child(dom, parent, at)
            || styles
                .get(parent)
                .is_none_or(|entry| entry.layout.is_display_none())
        {
            break false;
        }
        at = parent;
    };
    known.extend(climbed.into_iter().map(|id| (id, answer)));
    answer
}

/// Whether an attribute change of `element` can change the boxes it generates (table
/// spans, disclosure state, replaced content and form controls, line breaks).
fn box_shaping_element(dom: &bmux_dom::Dom, element: Id) -> bool {
    dom.is_html_namespace(element)
        && matches!(
            dom.local_name(element),
            Some(
                "td" | "th"
                    | "col"
                    | "colgroup"
                    | "details"
                    | "select"
                    | "option"
                    | "optgroup"
                    | "img"
                    | "input"
                    | "textarea"
                    | "canvas"
                    | "video"
                    | "iframe"
                    | "embed"
                    | "object"
                    | "meter"
                    | "progress"
                    | "br"
            )
        )
        || dom.local_name(element) == Some("svg")
}

/// Whole cells `px` covers at `size` px per cell.
fn cells_of(px: f32, size: f32) -> u32 {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    // Page extents are far below u32 cells.
    let cells = (px / size.max(1.0)).ceil().max(0.0) as u32;
    cells
}

/// A text measurer that skips bidi analysis for text with no right-to-left characters
/// (almost all text), which then lays out at the base level anyway.
struct Measurer<M> {
    inner: M,
}

const fn maybe_rtl(c: char) -> bool {
    matches!(c,
        '\u{0590}'..='\u{08FF}'
        | '\u{FB1D}'..='\u{FDFF}'
        | '\u{FE70}'..='\u{FEFF}'
        | '\u{10800}'..='\u{10FFF}'
        | '\u{1E800}'..='\u{1EFFF}'
        | '\u{200F}' | '\u{202B}' | '\u{202E}' | '\u{2067}')
}

impl<M: TextMeasurer> TextMeasurer for Measurer<M> {
    fn fork(&self) -> Option<Box<dyn TextMeasurer + Send + '_>> {
        let inner = self.inner.fork()?;
        Some(Box::new(Measurer { inner }))
    }

    fn learned(self: Box<Self>) -> Option<Box<dyn std::any::Any + Send>> {
        Box::new(self.inner).learned()
    }

    fn adopt(&self, learned: Box<dyn std::any::Any + Send>) {
        self.inner.adopt(learned);
    }

    fn metrics(&self, style: &ComputedValues) -> FontMetrics {
        self.inner.metrics(style)
    }

    fn segments(&self, text: &str, style: &ComputedValues, out: &mut Vec<TextSegment>) {
        self.inner.segments(text, style, out);
    }

    fn clusters(&self, text: &str, style: &ComputedValues, out: &mut Vec<(usize, f32)>) {
        self.inner.clusters(text, style, out);
    }

    fn bidi_levels(&self, text: &str, rtl: bool) -> Option<Vec<u8>> {
        if !rtl && !text.chars().any(maybe_rtl) {
            return None;
        }
        self.inner.bidi_levels(text, rtl)
    }

    fn width(&self, text: &str, style: &ComputedValues) -> f32 {
        self.inner.width(text, style)
    }
}

/// The style of nodes without one: generates no box.
fn hidden_style() -> ComputedValues {
    let mut style = ComputedValues::initial(16.0);
    std::sync::Arc::make_mut(&mut style.reset).display =
        bmux_css::properties::values::Display::None;
    style
}

impl Dom for NativePage {
    fn document(&self) -> NodeId {
        self.native.document()
    }

    fn parent(&self, node: NodeId) -> Option<NodeId> {
        self.native.parent(node)
    }

    fn children(&self, node: NodeId) -> Vec<NodeId> {
        self.native.children(node)
    }

    fn hyphenated(&self, root: NodeId) -> Vec<NodeId> {
        self.native.hyphenated(root)
    }

    fn kind(&self, node: NodeId) -> Option<NodeKind> {
        self.native.kind(node)
    }

    fn tag_name(&self, node: NodeId) -> Option<String> {
        self.native.tag_name(node)
    }

    fn attribute(&self, node: NodeId, name: &str) -> Option<String> {
        self.native.attribute(node, name)
    }

    fn attribute_names(&self, node: NodeId) -> Vec<String> {
        self.native.attribute_names(node)
    }

    fn text_content(&self, node: NodeId) -> String {
        self.native.text_content(node)
    }

    fn element_by_id(&self, id: &str) -> Option<NodeId> {
        self.native.element_by_id(id)
    }

    fn named_elements(&self, name: &str) -> Vec<NodeId> {
        self.native.named_elements(name)
    }

    fn query_selector_all(&self, selector: &str) -> Result<Vec<NodeId>, HtmlError> {
        self.native.query_selector_all(selector)
    }

    fn create_element(&mut self, tag: &str) -> NodeId {
        self.native.create_element(tag)
    }

    fn create_text(&mut self, text: &str) -> NodeId {
        self.native.create_text(text)
    }

    fn insert_before(
        &mut self,
        parent: NodeId,
        child: NodeId,
        before: Option<NodeId>,
    ) -> Result<(), HtmlError> {
        self.native.insert_before(parent, child, before)
    }

    fn remove(&mut self, node: NodeId) -> Result<(), HtmlError> {
        self.native.remove(node)
    }

    fn set_attribute(&mut self, node: NodeId, name: &str, value: &str) -> Result<(), HtmlError> {
        self.native.set_attribute(node, name, value)
    }

    fn remove_attribute(&mut self, node: NodeId, name: &str) -> Result<(), HtmlError> {
        self.native.remove_attribute(node, name)
    }

    fn set_text_content(&mut self, node: NodeId, text: &str) -> Result<(), HtmlError> {
        self.native.set_text_content(node, text)
    }

    fn release(&mut self, node: NodeId) {
        self.native.release(node);
    }

    fn namespace(&self, node: NodeId) -> Option<String> {
        self.native.namespace(node)
    }

    fn create_element_ns(&mut self, namespace: &str, tag: &str) -> NodeId {
        self.native.create_element_ns(namespace, tag)
    }

    fn create_comment(&mut self, text: &str) -> NodeId {
        self.native.create_comment(text)
    }

    fn set_inner_html(&mut self, node: NodeId, html: &str) -> Result<(), HtmlError> {
        self.native.set_inner_html(node, html)
    }

    fn set_html_unsafe(&mut self, node: NodeId, html: &str) -> Result<(), HtmlError> {
        self.native.set_html_unsafe(node, html)
    }

    fn first_child(&self, node: NodeId) -> Option<NodeId> {
        self.native.first_child(node)
    }

    fn last_child(&self, node: NodeId) -> Option<NodeId> {
        self.native.last_child(node)
    }

    fn next_sibling(&self, node: NodeId) -> Option<NodeId> {
        self.native.next_sibling(node)
    }

    fn previous_sibling(&self, node: NodeId) -> Option<NodeId> {
        self.native.previous_sibling(node)
    }

    fn node_iterator_at(&self, iterator: u64) -> Option<(NodeId, bool)> {
        self.native.node_iterator_at(iterator)
    }

    fn node_iterator(&mut self, root: NodeId) -> u64 {
        self.native.node_iterator(root)
    }

    fn move_node_iterator(&mut self, iterator: u64, node: NodeId, before: bool) {
        self.native.move_node_iterator(iterator, node, before);
    }

    fn drop_node_iterator(&mut self, iterator: u64) {
        self.native.drop_node_iterator(iterator);
    }

    fn node_document(&self, node: NodeId) -> Option<NodeId> {
        self.native.node_document(node)
    }

    fn is_in_document(&self, node: NodeId) -> bool {
        self.native.is_in_document(node)
    }

    fn create_document(&mut self, html: bool) -> NodeId {
        self.native.create_document(html)
    }

    fn parse_document(&mut self, html: &str, shadow_roots: bool) -> NodeId {
        self.native.parse_document(html, shadow_roots)
    }

    fn adopt(&mut self, node: NodeId, document: NodeId) {
        self.native.adopt(node, document);
    }

    fn create_node(&mut self, document: NodeId, init: NodeInit<'_>) -> Option<NodeId> {
        self.native.create_node(document, init)
    }

    fn names(&self, node: NodeId) -> Vec<String> {
        self.native.names(node)
    }

    fn attributes(&self, node: NodeId) -> Vec<QualifiedAttribute> {
        self.native.attributes(node)
    }

    fn set_attribute_ns(
        &mut self,
        node: NodeId,
        namespace: &str,
        name: &str,
        value: &str,
    ) -> Result<(), HtmlError> {
        self.native.set_attribute_ns(node, namespace, name, value)
    }

    fn create_range(&mut self, node: NodeId) -> u64 {
        self.native.create_range(node)
    }

    fn range(&self, range: u64) -> Option<(Boundary, Boundary)> {
        self.native.range(range)
    }

    fn set_range(&mut self, range: u64, start: Boundary, end: Boundary) {
        self.native.set_range(range, start, end);
    }

    fn drop_range(&mut self, range: u64) {
        self.native.drop_range(range);
    }

    fn replace_data(&mut self, node: NodeId, offset: usize, count: usize, data: &str) {
        self.native.replace_data(node, offset, count, data);
    }

    fn split_text(&mut self, node: NodeId, offset: usize) -> Option<NodeId> {
        self.native.split_text(node, offset)
    }

    fn normalize(&mut self, node: NodeId) {
        self.native.normalize(node);
    }

    fn template_contents(&self, node: NodeId) -> Option<NodeId> {
        self.native.template_contents(node)
    }

    fn template_host(&self, node: NodeId) -> Option<NodeId> {
        self.native.template_host(node)
    }

    fn take_inserted_frames(&mut self) -> Vec<NodeId> {
        self.native.take_inserted_frames()
    }

    fn is_connected(&self, node: NodeId) -> bool {
        self.native.is_connected(node)
    }

    fn query_selector_all_in(
        &self,
        root: NodeId,
        selector: &str,
    ) -> Result<Vec<NodeId>, HtmlError> {
        self.native.query_selector_all_in(root, selector)
    }

    fn matches(&self, node: NodeId, selector: &str) -> Result<bool, HtmlError> {
        self.native.matches(node, selector)
    }

    fn attach_shadow(
        &mut self,
        host: NodeId,
        open: bool,
        manual: bool,
    ) -> Result<NodeId, HtmlError> {
        self.native.attach_shadow(host, open, manual)
    }

    fn assign_slot(&mut self, slot: NodeId, nodes: &[NodeId]) {
        self.native.assign_slot(slot, nodes);
    }

    fn shadow_root(&self, host: NodeId) -> Option<NodeId> {
        self.native.shadow_root(host)
    }

    fn assigned_nodes(&self, slot: NodeId, flatten: bool) -> Vec<NodeId> {
        self.native.assigned_nodes(slot, flatten)
    }

    fn assigned_slot(&self, node: NodeId) -> Option<NodeId> {
        self.native.assigned_slot(node)
    }

    fn take_slot_changes(&mut self) -> Vec<NodeId> {
        self.native.take_slot_changes()
    }

    fn set_adopted_style_sheets(&mut self, root: NodeId, sheets: Vec<String>) {
        self.native.set_adopted_style_sheets(root, sheets);
    }

    fn memory_bytes(&self) -> u64 {
        self.native.memory_bytes()
    }

    fn set_memory_limit(&mut self, bytes: u64) {
        self.native.set_memory_limit(bytes);
    }

    fn memory_full(&self) -> bool {
        self.native.memory_full()
    }
}

impl StyleEngine for NativePage {
    fn computed_style(&mut self, node: NodeId) -> Option<ComputedStyle> {
        let id = self.id(node)?;
        self.restyle(self.viewport);
        self.styles
            .cascaded(&self.native.dom, id)
            .map(|style| bmux_paint::style::computed(style))
    }

    fn set_style_property(
        &mut self,
        node: NodeId,
        property: &str,
        value: &str,
    ) -> Result<(), HtmlError> {
        let id = self.id(node).ok_or_else(|| not_found(node))?;
        let property = property.trim().to_ascii_lowercase();
        let existing = self
            .native
            .dom
            .get_attribute(id, "style")
            .unwrap_or_default();
        let mut declarations: Vec<String> = existing
            .split(';')
            .map(str::trim)
            .filter(|declaration| {
                !declaration.is_empty()
                    && declaration
                        .split_once(':')
                        .is_none_or(|(name, _)| name.trim().to_ascii_lowercase() != property)
            })
            .map(|declaration| format!("{declaration};"))
            .collect();
        if !value.trim().is_empty() {
            declarations.push(format!("{property}: {};", value.trim()));
        }
        self.native
            .set_attribute(node, "style", &declarations.join(" "))
    }

    fn property_before_layout(&mut self, node: NodeId, property: &str) -> Option<String> {
        let id = self.id(node)?;
        self.restyle(self.viewport);
        let style = Arc::clone(self.styles.cascaded(&self.native.dom, id)?);
        self.styles.property(&style, property, None)
    }

    fn properties_before_layout(&mut self, node: NodeId, properties: &[&str]) -> Vec<String> {
        let id = self.id(node);
        self.restyle(self.viewport);
        let style = id.and_then(|id| self.styles.cascaded(&self.native.dom, id).cloned());
        let value = |property: &&str| {
            let style = style.as_ref()?;
            self.styles.property(style, property, None)
        };
        properties
            .iter()
            .map(|property| value(property).unwrap_or_default())
            .collect()
    }

    fn matches_media(&self, query: &str, viewport: Viewport) -> Option<bool> {
        Some(self.styles.matches_media(query, viewport))
    }

    fn supports_css(&self, property: Option<&str>, value: &str) -> bool {
        property.map_or_else(
            || bmux_css::supports::supports_condition(value),
            |property| bmux_css::supports::supports_declaration(property, value),
        )
    }

    fn style_identity(&mut self, node: NodeId) -> Option<u64> {
        let id = self.id(node)?;
        self.restyle(self.viewport);
        let style = self.styles.cascaded(&self.native.dom, id)?;
        // (The styles are kept until the next restyle: no other is at the address.)
        u64::try_from(Arc::as_ptr(style).addr()).ok()
    }

    fn computed_property(&mut self, node: NodeId, property: &str) -> Option<String> {
        self.resolved_property(node, property, Layout::ForScripts)
    }

    fn property_as_laid_out(&mut self, node: NodeId, property: &str) -> Option<String> {
        self.resolved_property(node, property, Layout::Shown)
    }
}

/// A layout to take used sizes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layout {
    /// The one for the geometry that scripts see; it is made if need be.
    ForScripts,
    /// The latest one that was made to be shown.
    Shown,
}

/// CSSOM resolved values.
impl NativePage {
    /// A property with used sizes of elements with boxes, and used margins where the computed
    /// margin is `auto` or a percentage (as browsers report them; an over-constrained margin
    /// keeps its computed length).
    fn resolved_property(
        &mut self,
        node: NodeId,
        property: &str,
        layout: Layout,
    ) -> Option<String> {
        use bmux_css::properties::values::ComputedLengthPercentageOrAuto as Margin;
        use bmux_css::values::length::ComputedLengthPercentage;

        let id = self.id(node)?;
        let lower = property.trim().to_ascii_lowercase();
        self.restyle(self.viewport);
        let style = Arc::clone(self.styles.cascaded(&self.native.dom, id)?);
        let is_laid = |margin: &Margin| {
            !matches!(
                margin,
                Margin::LengthPercentage(ComputedLengthPercentage::Length(_))
            )
        };
        let r = &style.reset;
        let is_size = matches!(lower.as_str(), "width" | "height");
        let is_used = !style.is_display_none()
            && match lower.as_str() {
                "margin-top" => is_laid(&r.margin_top),
                "margin-right" => is_laid(&r.margin_right),
                "margin-bottom" => is_laid(&r.margin_bottom),
                "margin-left" => is_laid(&r.margin_left),
                _ => is_size,
            };
        let used = if is_used {
            let is_replaced = self.replaced.contains_key(&id.to_bits());
            if is_size && r.display == Display::INLINE && !is_replaced {
                return Some("auto".into());
            }
            let border_box = r.box_sizing == bmux_css::properties::keywords::BoxSizing::BorderBox;
            let length = |tree: &FragmentTree| used_length(tree, id, &lower, border_box);
            match layout {
                Layout::ForScripts => {
                    if self.prepare_geometry(self.viewport).is_err() {
                        return None;
                    }
                    self.with_geometry(length).flatten()
                }
                Layout::Shown => self.laid.as_ref().and_then(|laid| length(&laid.tree)),
            }
        } else {
            None
        };
        self.styles.property(&style, property, used)
    }
}

/// The size of a cell of `viewport` in CSS px.
fn cell_size(viewport: Viewport) -> CellSize {
    CellSize {
        width: f32::from(viewport.cell_px.width.max(1)),
        height: f32::from(viewport.cell_px.height.max(1)),
    }
}

/// `[x, y, width, height]`.
fn sides(rect: bmux_layout::geom::Rect) -> [f64; 4] {
    [rect.x, rect.y, rect.width, rect.height].map(f64::from)
}

/// The used size (of the border box, or of what is in it) or margin of an element in `tree`.
fn used_length(
    tree: &FragmentTree,
    id: bmux_dom::NodeId,
    property: &str,
    border_box: bool,
) -> Option<f32> {
    let index = *tree.fragments_of(NodeKey(id.to_bits())).first()?;
    let flat = tree.get(index)?;
    let margin = &flat.fragment.margin;
    let size = || {
        let rect = tree.local(index);
        if border_box {
            rect
        } else {
            rect.deflate(&flat.fragment.border)
                .deflate(&flat.fragment.padding)
        }
    };
    Some(match property {
        "width" => size().width,
        "height" => size().height,
        "margin-top" => margin.top,
        "margin-right" => margin.right,
        "margin-bottom" => margin.bottom,
        _ => margin.left,
    })
}

impl LayoutEngine for NativePage {
    fn layout(&mut self, viewport: Viewport) -> Result<LayoutSnapshot, HtmlError> {
        self.relayout(viewport)
    }

    fn prepare_geometry(&mut self, viewport: Viewport) -> Result<bool, HtmlError> {
        if !self.needs_layout() {
            return Ok(false);
        }
        // Frames get their sizes from the layout that is shown, and offsets of scroll
        // containers their bounds.
        if !self.frames.is_empty() || !self.scroll.containers.is_empty() {
            self.relayout(viewport)?;
            return Ok(true);
        }
        if self.has_news() || self.geometry_key != Some(self.layout_key(viewport)) {
            self.viewport = viewport;
            self.restyle(viewport);
            self.build(cell_size(viewport));
            let document = self.native.dom.document();
            self.native.dom.clear_layout_dirty(document);
            self.geometry_key = Some(self.layout_key(viewport));
            // The layout that is shown is made when the page is next shown.
            self.progress.stale = true;
        }
        Ok(false)
    }

    fn node_rect(&self, node: NodeId) -> Option<CellRect> {
        // An element's box, or the union of its text runs for inline elements.
        let laid = self.laid.as_ref()?;
        laid.rects
            .get_or_init(|| {
                if bmux_paint::has_stale(&laid.list) {
                    // Every node's rectangles: the items not built yet are built aside.
                    let mut list = laid.list.clone();
                    bmux_paint::realize_all(&mut list, &laid.tree, &self.paint_source());
                    bmux_paint::cells::all_node_rects(&list, &laid.tree, laid.cell)
                } else {
                    bmux_paint::cells::all_node_rects(&laid.list, &laid.tree, laid.cell)
                }
            })
            .get(&node)?
            .iter()
            .copied()
            .reduce(|a, b| {
                let (col, row) = (a.col.min(b.col), a.row.min(b.row));
                CellRect::new(
                    col,
                    row,
                    a.right().max(b.right()) - col,
                    a.bottom().max(b.bottom()) - row,
                )
            })
    }

    fn node_rect_px(&self, node: NodeId) -> Option<[f64; 4]> {
        self.rect_px(node).map(sides)
    }

    fn map_y(&self, y: f64, to_script: bool) -> f64 {
        #[allow(clippy::cast_possible_truncation)] // (Layout is in f32.)
        let at = y as f32;
        let Some(laid) = self.laid.as_ref() else {
            return y;
        };
        self.with_geometry(|measured| {
            let (from, to) = if to_script {
                (&laid.tree, measured)
            } else {
                (measured, &laid.tree)
            };
            f64::from(self.map_height(at, from, to))
        })
        .unwrap_or(y)
    }

    fn document_heights(&self) -> Option<(f64, f64)> {
        let shown = self.laid.as_ref()?.tree.document_size().height;
        let measured = self.with_geometry(|tree| tree.document_size().height)?;
        Some((f64::from(shown), f64::from(measured)))
    }

    fn node_rect_px_as_laid_out(&self, node: NodeId) -> Option<[f64; 4]> {
        let key = NodeKey(self.id(node)?.to_bits());
        self.laid
            .as_ref()?
            .tree
            .bounding_client_rect(key)
            .map(sides)
    }

    fn hit_test(&self, point: CellPoint) -> Option<NodeId> {
        if let Some(hit) = self.frame_at(point)
            && let Some(slot) = self.frames.values().find(|slot| slot.sub.id == hit.frame)
            && let Ok(page) = slot.sub.page.try_borrow()
        {
            return page
                .hit_test(hit.point)
                .map(|node| node.in_frame(hit.frame));
        }
        let laid = self.laid.as_ref()?;
        #[allow(clippy::cast_precision_loss)]
        // Cell coordinates are far below f32 precision limits.
        let at = Point::new(
            (point.col as f32 + 0.5) * laid.cell.width,
            (point.row as f32 + 0.5) * laid.cell.height,
        );
        let hit = (laid.tree).hit_test_among(at, &|key| {
            let (id, generated) = style::split_key(key.0);
            id.is_none_or(|id| {
                let style = (self.styles.get(id)).and_then(|entry| match generated {
                    Some(Generated::Backdrop) => entry.backdrop.as_deref(),
                    _ => None,
                });
                style.is_none_or(|s| s.inherited.pointer_events != PointerEvents::None)
                    && self.takes_pointer(ext(id))
            })
        })?;
        let dom = self.dom();
        let mut key = hit.node?;
        loop {
            let (id, generated) = style::split_key(key.0);
            let id = id?;
            if generated.is_none() && dom.is_alive(id) && dom.node(id).is_element() {
                return Some(ext(id));
            }
            if generated.is_some() {
                return Some(ext(id));
            }
            key = NodeKey(dom.parent(id)?.to_bits());
        }
    }

    fn set_layout_threads(&mut self, threads: usize) {
        self.parallel = pool::parallel(Some(threads));
        self.styles.pool = pool::scoped(Some(threads));
    }

    fn set_root_window(&mut self, rows: Option<std::ops::Range<u32>>) {
        if self.root_window != rows {
            self.root_window = rows;
            // Repainted (not laid out) by the next layout.
            self.scroll_dirty = true;
        }
    }

    fn scroll_port(&self, node: NodeId) -> Option<crate::seams::ScrollPort> {
        if let Some(port) = self.frame_port(node) {
            return Some(port);
        }
        if !node.frame().is_top() {
            let (port, element) = self.in_frame_of(node, |page, local| page.scroll_port(local))?;
            let slot = self.frames.get(&element)?;
            let (content, _) = slot.place?;
            return port
                .map(|port| self.port_from_frame(port, (content, slot.scroll, slot.sub.id)));
        }
        self.port_of(self.key(node)?)
    }

    fn scroll_ports(&self) -> Vec<crate::seams::ScrollPort> {
        let mut ports = self.all_scroll_ports();
        ports.extend(
            self.frames
                .keys()
                .filter_map(|&element| self.frame_port(element)),
        );
        ports
    }

    fn scroll_ancestors(&self, node: NodeId) -> Option<Vec<NodeId>> {
        if !node.frame().is_top() {
            // The frame document's own panes, then its root (the `<iframe>`), then the
            // page's around the `<iframe>`.
            let (inner, element) =
                self.in_frame_of(node, |page, local| page.scroll_ancestors(local))?;
            let mut chain = inner?;
            let frame = self.frames.get(&element)?.sub.id;
            for id in &mut chain {
                *id = id.in_frame(frame);
            }
            chain.push(element);
            chain.extend(self.scroll_ancestors_of(element).unwrap_or_default());
            return Some(chain);
        }
        let mut chain = self.scroll_ancestors_of(node)?;
        if self.frames.contains_key(&node) {
            chain.insert(0, node);
        }
        Some(chain)
    }

    fn set_scroll_offset(&mut self, node: NodeId, x: f64, y: f64) -> bool {
        let cell = self.laid.as_ref().map(|laid| laid.cell);
        if let (Some(slot), Some(cell)) = (self.frames.get_mut(&node), cell) {
            let cells = |px: f64, size: f32| {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                // Offsets in cells are far below u32::MAX.
                let cells = (px / f64::from(size)).round().max(0.0) as u32;
                cells
            };
            let Some((content, _)) = slot.place else {
                return false;
            };
            let max = slot.max_scroll(content);
            let next = CellPoint::new(
                cells(x, cell.width).min(max.col),
                cells(y, cell.height).min(max.row),
            );
            let moved = next != slot.scroll;
            slot.scroll = next;
            self.scroll_dirty |= moved;
            return moved;
        }
        if !node.frame().is_top() {
            let moved = self
                .in_frame_of_mut(node, |page, local| page.set_scroll_offset(local, x, y))
                .unwrap_or(false);
            self.scroll_dirty |= moved;
            return moved;
        }
        self.set_offset(node, x, y)
    }

    fn scroll_into_view(
        &mut self,
        node: NodeId,
        block: crate::seams::ScrollAlign,
        inline: crate::seams::ScrollAlign,
    ) -> bool {
        let moved = self.reveal(node, block, inline);
        self.keep_relevant(node);
        moved
    }

    fn take_scrolled(&mut self) -> Vec<NodeId> {
        self.take_scrolled_nodes()
    }

    fn keep_relevant(&mut self, node: NodeId) {
        if let Some(id) = self.id(node) {
            self.revealed = Some(Revealed {
                target: id,
                shown: false,
                window: None,
            });
            self.progress.stale = true;
        }
    }

    fn take_skip_changes(&mut self) -> Vec<(NodeId, bool)> {
        // Net changes since the last report: a state that flipped and back is not one.
        let mut out = Vec::new();
        for (&bits, &skipped) in &self.skip_states {
            if self.skip_reported.insert(bits, skipped) != Some(skipped)
                && let Some(id) = Id::from_bits(bits).filter(|&id| self.native.dom.is_alive(id))
            {
                out.push((ext(id), skipped));
            }
        }
        if self.skip_reported.len() > self.skip_states.len() {
            let states = &self.skip_states;
            self.skip_reported
                .retain(|bits, _| states.contains_key(bits));
        }
        out
    }

    fn snapshot(&mut self, request: &SnapshotRequest) -> Option<Arc<LayoutSnapshot>> {
        self.ensure_layout();
        self.whole_snapshot(request)
    }

    fn paginate(
        &mut self,
        setup: &crate::seams::PrintSetup,
    ) -> Option<Vec<crate::seams::PrintedPage>> {
        Some(self.print(setup))
    }

    fn printed_islands(&self, index: usize, scale: f32) -> Vec<(IslandId, PixelSize)> {
        self.kept_islands(index, scale)
    }

    fn printed_raster(
        &self,
        index: usize,
        scale: f32,
        islands: &BTreeMap<IslandId, RasterImage>,
    ) -> Option<RasterImage> {
        self.print_raster(index, scale, islands)
    }

    fn release_print(&mut self) {
        self.printed = Vec::new();
    }

    fn needs_paint(&self) -> bool {
        self.scroll_dirty || self.frames_need(|page| page.needs_paint())
    }

    fn attach_frame(&mut self, element: NodeId, frame: crate::frames::Subdocument) {
        self.frames
            .insert(element, crate::frames::FrameSlot::new(frame));
        // The `<iframe>` paints its frame instead of a placeholder.
        if let Some(id) = self.id(element) {
            self.paint_dirty.push(id.to_bits());
        }
        self.scroll_dirty = true;
    }

    fn detach_frame(&mut self, element: NodeId) {
        if self.frames.remove(&element).is_some() {
            if let Some(id) = self.id(element) {
                self.paint_dirty.push(id.to_bits());
            }
            self.scroll_dirty = true;
        }
    }

    fn frames(&self) -> Vec<(NodeId, crate::frames::Subdocument)> {
        self.frames
            .iter()
            .map(|(&element, slot)| (element, slot.sub.clone()))
            .collect()
    }

    fn frame_at(&self, point: CellPoint) -> Option<crate::frames::FrameHit> {
        self.frames.iter().rev().find_map(|(&element, slot)| {
            slot.local_point(point)
                .map(|point| crate::frames::FrameHit {
                    frame: slot.sub.id,
                    element,
                    point,
                })
        })
    }

    fn scroll_frame(&mut self, element: NodeId, cols: i32, rows: i32) -> bool {
        let moved = self
            .frames
            .get_mut(&element)
            .is_some_and(|slot| slot.scroll_by(cols, rows));
        self.scroll_dirty |= moved;
        moved
    }

    fn scroll_metrics_px(&self, node: NodeId) -> Option<[f64; 4]> {
        let key = self.key(node)?;
        self.with_geometry(|tree| {
            tree.scroll_metrics(key).map(|m| {
                [
                    f64::from(m.left),
                    f64::from(m.top),
                    f64::from(m.width),
                    f64::from(m.height),
                ]
            })
        })
        .flatten()
    }

    fn client_metrics_px(&self, node: NodeId) -> Option<[f64; 4]> {
        let key = self.key(node)?;
        self.with_geometry(|tree| {
            tree.client_metrics(key).map(|m| {
                [
                    f64::from(m.left),
                    f64::from(m.top),
                    f64::from(m.width),
                    f64::from(m.height),
                ]
            })
        })
        .flatten()
    }

    fn needs_layout(&self) -> bool {
        self.progress.pending
            || self.progress.stale
            || self.has_news()
            || self.frames_need(|page| page.needs_layout())
            || self
                .laid_key
                .is_none_or(|(version, generation, images, _)| {
                    version != self.version()
                        || generation != self.styles.generation
                        || images != self.images.completions
                })
    }
}

impl Page for NativePage {
    fn image_source(&self, node: NodeId) -> Option<(String, f64)> {
        let source = image_source(&self.native.dom, self.id(node)?, &self.styles.device())?;
        Some((source.url, source.density))
    }

    fn has_picture(&self, url: &str) -> bool {
        self.images.peek(&self.assets, url).is_some()
    }

    fn picture(&mut self, url: &str) -> Option<Picture> {
        let image = self.images.load(&self.assets, url);
        Some(match image {
            Image::Raster(image) => Picture::Pixels(image.clone()),
            Image::Svg(_, size) => {
                Picture::Drawing(size.unwrap_or_else(|| PixelSize::new(300, 150)))
            }
            Image::Failed => Picture::Failed,
        })
    }

    fn tree_version(&self, structure: bool) -> Option<u64> {
        let dom = &self.native.dom;
        Some(if structure {
            dom.structure_version()
        } else {
            dom.version()
        })
    }

    fn metadata_version(&self) -> Option<u64> {
        Some(self.native.dom.sheet_version())
    }

    fn base_url(&self) -> &str {
        self.assets.base()
    }

    fn island_content(&self, island: IslandId) -> Result<IslandContent, HtmlError> {
        let missing = || HtmlError::new(ErrorKind::NotFound, format!("no island {island}"));
        if !island.frame().is_top() {
            // A frame's island: its page has it (a frame of a frame: its frame page's).
            return self
                .frames
                .values()
                .find_map(|slot| {
                    let page = slot.sub.page.try_borrow().ok()?;
                    let local = if slot.sub.id == island.frame() {
                        island.local()
                    } else {
                        island
                    };
                    page.island_content(local).ok()
                })
                .ok_or_else(missing);
        }
        if !self.laid.as_ref().is_some_and(|laid| {
            laid.list.all_items().any(|item| {
                    matches!(item, bmux_paint::DisplayItem::Island(found) if found.island == island)
                })
        }) && !self.printed_shows(island)
        {
            return Err(missing());
        }
        let id = Id::from_bits(island.0)
            .filter(|&id| self.dom().is_alive(id))
            .ok_or_else(missing)?;
        let dom = self.dom();
        if dom.local_name(id) == Some("svg") {
            return Ok(self.svg_content(ext(id)));
        }
        let source = image_source(dom, id, &self.styles.device()).ok_or_else(missing)?;
        match self.images.peek(&self.assets, &source.url) {
            Some(Image::Raster(image)) => Ok(IslandContent::Pixels(image.clone())),
            #[cfg(feature = "svg-raster")]
            Some(Image::Svg(svg, _)) => Ok(IslandContent::PreparedSvg(svg.clone())),
            #[cfg(not(feature = "svg-raster"))]
            Some(Image::Svg(source, _)) => Ok(IslandContent::Svg {
                source: source.clone(),
            }),
            _ => Err(HtmlError::new(
                ErrorKind::Raster,
                format!("island {island} has no content"),
            )),
        }
    }

    /// Inline SVG is lowered straight from the arena (`bmux_svg`'s `Tree::from_dom`), except
    /// subtrees with a `<foreignObject>`, whose HTML only the markup path turns into SVG
    /// text.
    fn svg_content(&self, svg: NodeId) -> IslandContent {
        #[cfg(feature = "svg-raster")]
        if let Some(id) = self.id(svg) {
            let dom = self.dom();
            let foreign = dom
                .descendants(id)
                .any(|node| dom.local_name(node) == Some("foreignObject"));
            if !foreign && let Ok(prepared) = crate::svg_raster::prepare_dom(dom, id) {
                return IslandContent::PreparedSvg(prepared);
            }
        }
        IslandContent::Svg {
            source: crate::svg_markup::serialize(&self.native, svg).into(),
        }
    }

    fn prepare_styles(&mut self, viewport: Viewport) {
        self.styles.prepare_sheets(
            &mut self.native.dom,
            (&self.native.adopted, self.native.adopted_generation),
            &self.assets,
            viewport,
        );
        // What is styled with half of the stylesheets is mostly right: those that follow
        // only change the elements that their rules are for.
        let awaited = self.assets.outstanding(bmux_web_fetch::Destination::Style);
        self.most_awaited = self.most_awaited.max(awaited);
        if awaited * 2 <= self.most_awaited && !self.is_held {
            self.restyle(viewport);
        }
    }

    fn has_later_images(&self) -> bool {
        self.images.has_later()
    }

    fn load_later_images(&mut self) {
        let dom = &self.native.dom;
        self.images.load_later(&self.assets, |bits| {
            Id::from_bits(bits).is_some_and(|id| dom.is_alive(id) && dom.is_connected(id))
        });
    }

    fn load_new_links(&mut self) {
        self.styles.load_new_links(&self.native.dom, &self.assets);
    }

    fn tick(&mut self, _now: Duration) -> Dirty {
        self.trash.clear();
        if let Some(boxes) = self.boxes.as_mut() {
            boxes.collect_garbage();
        }
        if let Some(geometry) = self.geometry.get_mut() {
            geometry.boxes.collect_garbage();
        }
        if self.needs_layout() {
            Dirty::LAYOUT
        } else if self.scroll_dirty {
            Dirty::PAINT
        } else {
            Dirty::CLEAN
        }
    }

    fn replace_source(&mut self, source: &str) -> Result<(), HtmlError> {
        self.parse_all();
        reconcile::replace(&mut self.native.dom, source);
        Ok(())
    }

    fn hold_parser(&mut self, is_held: bool) {
        self.is_held = is_held;
    }

    fn parser_line(&mut self) -> Option<u32> {
        self.parser.as_mut()?.line()
    }

    fn next_parser_script(&mut self) -> Option<NodeId> {
        if let Some(script) = self.pending_script.take() {
            return Some(ext(script));
        }
        let parser = self.parser.as_mut()?;
        let next = parser.resume(&mut self.native.dom);
        if parser.done() {
            self.parser = None;
        }
        next.map(ext)
    }

    fn awaits_source(&self) -> bool {
        self.parser.as_ref().is_some_and(PausingParser::is_starved)
    }

    fn parser_write(&mut self, markup: &str) {
        if let Some(parser) = self.parser.as_mut() {
            parser.write(markup);
        }
    }

    fn focus_changed(&mut self, node: Option<NodeId>) {
        let document = self.native.dom.document();
        let id = node.and_then(|node| self.id(node));
        self.native.dom.set_focused_element(document, id, true);
    }

    fn hover_changed(&mut self, node: Option<NodeId>) {
        let document = self.native.dom.document();
        let id = node.and_then(|node| self.id(node));
        self.native.dom.set_hovered(document, id);
    }

    fn popover_kind(&self, node: NodeId) -> Option<TopLayerKind> {
        self.dom().popover_kind(self.id(node)?).map(shown_kind)
    }

    fn top_layer(&self) -> Vec<(NodeId, TopLayerKind)> {
        (self.dom().top_layer().iter())
            .map(|entry| (ext(entry.element), shown_kind(entry.kind)))
            .collect()
    }

    fn enter_top_layer(
        &mut self,
        node: NodeId,
        kind: TopLayerKind,
        from: Option<NodeId>,
        focused: Option<NodeId>,
    ) {
        let Some(element) = self.id(node) else {
            return;
        };
        let entry = bmux_dom::top_layer::TopLayerEntry {
            element,
            kind: match kind {
                TopLayerKind::Modal => bmux_dom::top_layer::TopLayerKind::Modal,
                TopLayerKind::Auto => bmux_dom::top_layer::TopLayerKind::Auto,
                TopLayerKind::Hint => bmux_dom::top_layer::TopLayerKind::Hint,
                TopLayerKind::Manual => bmux_dom::top_layer::TopLayerKind::Manual,
            },
            invoker: from.and_then(|from| self.id(from)),
            focused_before: focused.and_then(|focused| self.id(focused)),
        };
        self.native.dom.enter_top_layer(entry);
    }

    fn leave_top_layer(&mut self, node: NodeId) -> Option<Option<NodeId>> {
        let id = self.id(node)?;
        let entry = self.native.dom.leave_top_layer(id)?;
        let dom = self.dom();
        Some(
            (entry.focused_before)
                .filter(|&focused| dom.is_alive(focused) && dom.is_connected(focused))
                .map(ext),
        )
    }

    fn popovers_to_close(&self, opening: Option<NodeId>, from: Option<NodeId>) -> Vec<NodeId> {
        let id = |node: Option<NodeId>| node.and_then(|node| self.id(node));
        let found = self.dom().popovers_to_close(id(opening), id(from));
        found.into_iter().map(ext).collect()
    }

    fn popovers_over(&self, node: NodeId) -> Vec<NodeId> {
        let found = self.id(node).map(|id| self.dom().popovers_over(id));
        found.into_iter().flatten().map(ext).collect()
    }

    fn top_layer_focus(&self, node: NodeId) -> Option<NodeId> {
        self.dom().top_layer_focus(self.id(node)?).map(ext)
    }

    fn dialog_value(&self, dialog: NodeId) -> String {
        self.id(dialog)
            .map_or_default(|id| self.dom().dialog_value(id).to_string())
    }

    fn set_dialog_value(&mut self, dialog: NodeId, value: &str) {
        if let Some(id) = self.id(dialog) {
            self.native.dom.set_dialog_value(id, value);
        }
    }

    fn is_inert(&self, node: NodeId) -> bool {
        self.id(node).is_some_and(|id| self.dom().is_inert(id))
    }

    fn takes_pointer(&self, node: NodeId) -> bool {
        let Some(id) = self.id(node) else {
            return true;
        };
        let element = std::iter::successors(Some(id), |&at| self.dom().flat_tree_parent(at))
            .find(|&at| self.dom().node(at).is_element());
        element.is_none_or(|element| {
            self.styles
                .get(element)
                .is_none_or(|entry| entry.source.inherited.pointer_events != PointerEvents::None)
                && !self.dom().is_inert(element)
        })
    }

    fn hosts_events(&self) -> bool {
        true
    }

    fn listen(
        &mut self,
        target: EventTargetId,
        event_type: &str,
        callback: u64,
        options: ListenOptions,
    ) -> bool {
        let Some(target) = self.event_target(target) else {
            return false;
        };
        self.native
            .dom
            .add_event_listener(
                target,
                event_type,
                bmux_dom::ListenerCallback(callback),
                bmux_dom::ListenerOptions {
                    capture: options.capture,
                    passive: options.passive,
                    once: options.once,
                },
            )
            .is_some()
    }

    fn unlisten(&mut self, target: EventTargetId, event_type: &str, callback: u64, capture: bool) {
        if let Some(target) = self.event_target(target) {
            self.native.dom.remove_event_listener(
                target,
                event_type,
                bmux_dom::ListenerCallback(callback),
                capture,
            );
        }
    }

    fn dispatch_begin(
        &mut self,
        target: EventTargetId,
        init: &DispatchInit,
    ) -> Option<(u64, Vec<EventTargetId>)> {
        let target = self.event_target(target)?;
        let mut event = bmux_dom::Event::new(
            &init.event_type,
            bmux_dom::EventInit {
                bubbles: init.bubbles,
                cancelable: init.cancelable,
                composed: init.composed,
            },
        );
        event.is_trusted = init.trusted;
        event.set_related_target(init.related.and_then(|related| self.event_target(related)));
        let dispatcher = bmux_dom::Dispatcher::begin(
            &mut self.native.dom,
            &mut ScriptEvents,
            target,
            &mut event,
        );
        let path = event
            .path()
            .iter()
            .map(|entry| ext_target(entry.invocation_target))
            .collect();
        let handle = self.next_dispatch;
        self.next_dispatch += 1;
        self.dispatches.insert(handle, (dispatcher, event));
        Some((handle, path))
    }

    fn dispatch_next(&mut self, handle: u64, flags: DispatchFlags) -> Option<DispatchStep> {
        let (dispatcher, event) = self.dispatches.get_mut(&handle)?;
        apply_flags(event, flags);
        let callback = dispatcher.next_listener(&mut self.native.dom, event)?;
        Some(DispatchStep {
            current: event
                .current_target()
                .map_or(EventTargetId::Window, ext_target),
            target: event.target().map(ext_target),
            related: event.related_target().map(ext_target),
            phase: event.event_phase() as u8,
            callback: callback.0,
            passive: event.in_passive_listener(),
        })
    }

    fn dispatch_finish(&mut self, handle: u64, flags: DispatchFlags) -> bool {
        let Some((dispatcher, mut event)) = self.dispatches.remove(&handle) else {
            return !flags.canceled;
        };
        apply_flags(&mut event, flags);
        dispatcher.finish(&mut self.native.dom, &mut ScriptEvents, &mut event)
    }

    fn screenshot_islands(&self, scale: f32) -> Vec<(IslandId, PixelSize)> {
        let Some(laid) = self.laid.as_ref() else {
            return Vec::new();
        };
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        // Clamped to a positive pixel count first.
        let pixels = |px: f32| (px * scale).round().clamp(1.0, 16_384.0) as u32;
        laid.list
            .items(&laid.tree)
            .filter_map(|(_, item)| match item {
                bmux_paint::DisplayItem::Island(island) => Some((
                    island.island,
                    PixelSize::new(pixels(island.rect.width), pixels(island.rect.height)),
                )),
                _ => None,
            })
            .collect()
    }

    fn screenshot(
        &mut self,
        scale: f32,
        islands: &BTreeMap<IslandId, RasterImage>,
    ) -> Result<RasterImage, HtmlError> {
        let laid = self
            .laid
            .as_ref()
            .ok_or_else(|| HtmlError::new(ErrorKind::Raster, "nothing was laid out yet"))?;
        let dark = self.viewport.color_scheme == crate::models::ColorScheme::Dark;
        let (background, foreground) = if dark {
            (Rgba::new(0, 0, 0, 255), Rgba::new(255, 255, 255, 255))
        } else {
            (Rgba::new(255, 255, 255, 255), Rgba::new(0, 0, 0, 255))
        };
        let options = bmux_paint::raster::RasterOptions {
            scale,
            background,
            foreground,
            ..bmux_paint::raster::RasterOptions::default()
        };
        let pixmap =
            bmux_paint::raster::rasterize(&laid.list, &laid.tree, &options, &IslandMap(islands));
        let width = u32::try_from(pixmap.width).unwrap_or(u32::MAX);
        let height = u32::try_from(pixmap.height).unwrap_or(u32::MAX);
        Ok(RasterImage {
            size: PixelSize::new(width, height),
            rgba: pixmap.to_straight().into(),
        })
    }
}

/// The event host of script dispatches: the script engine calls the listeners between
/// `Dispatcher` steps, and the document runs default actions itself afterwards.
struct ScriptEvents;

impl bmux_dom::EventHost for ScriptEvents {
    fn call_listener(
        &mut self,
        _: &mut bmux_dom::Dom,
        _: bmux_dom::ListenerCallback,
        _: &mut bmux_dom::Event,
    ) {
    }

    fn has_activation_behavior(&self, _: &bmux_dom::Dom, _: Id) -> bool {
        false
    }
}

/// The propagation state a script engine reported, applied to the dispatch's event.
const fn apply_flags(event: &mut bmux_dom::Event, flags: DispatchFlags) {
    if flags.stop {
        event.stop_propagation();
    }
    if flags.stop_immediate {
        event.stop_immediate_propagation();
    }
    if flags.canceled {
        event.set_canceled();
    }
}

const fn ext_target(target: bmux_dom::EventTarget) -> EventTargetId {
    match target {
        bmux_dom::EventTarget::Node(id) => EventTargetId::Node(ext(id)),
        _ => EventTargetId::Window,
    }
}

/// Island pixels the document drew ahead of a screenshot.
struct IslandMap<'a>(&'a BTreeMap<IslandId, RasterImage>);

impl bmux_paint::raster::IslandPixels for IslandMap<'_> {
    fn pixels(&self, island: IslandId, _: u32, _: u32) -> Option<RasterImage> {
        self.0.get(&island).cloned()
    }
}

/// Compose the attached frames into `snapshot` of the latest layout: each frame lays
/// itself out for its `<iframe>`'s content box and its snapshot is merged in, moved,
/// scrolled and clipped there (see [`crate::frames`]). With `whole`, the frames' whole
/// documents go in (their full snapshots at those offsets, or metadata only), unclipped.
fn compose_frames(
    frames: &mut BTreeMap<NodeId, crate::frames::FrameSlot>,
    keys: &[(NodeId, Option<NodeKey>)],
    (tree, cell): (&FragmentTree, CellSize),
    (snapshot, viewport, whole): (&mut LayoutSnapshot, Viewport, Option<&SnapshotRequest>),
    marks: &BTreeMap<NodeId, [usize; 4]>,
) {
    // Frames go in at their `<iframe>`s' places in paint order, the latest first so the
    // places of the others still hold; frames that did not paint go last.
    let mut keys = keys.to_vec();
    keys.sort_by_key(|(element, _)| {
        std::cmp::Reverse(marks.get(element).map_or(usize::MAX, |at| at[0]))
    });
    for &(element, key) in &keys {
        let place = key.and_then(|key| {
            let &index = tree.fragments_of(key).first()?;
            let cells = |rect| {
                let snapped = bmux_layout::snap::snap_rect(rect, cell);
                let at = |v: i32| u32::try_from(v.max(0)).unwrap_or(0);
                let col = at(snapped.col);
                let row = at(snapped.row);
                CellRect::new(
                    col,
                    row,
                    at(snapped.col + snapped.cols).saturating_sub(col),
                    at(snapped.row + snapped.rows).saturating_sub(row),
                )
            };
            let content = cells(tree.content_rect(index));
            let visible = tree
                .clip_rect(index)
                .map_or(content, |clip| cells(clip).intersection(&content));
            (!content.is_empty()).then_some((content, visible))
        });
        let Some(slot) = frames.get_mut(&element) else {
            continue;
        };
        slot.place = place;
        let Some((content, visible)) = place else {
            continue;
        };
        let Ok(mut page) = slot.sub.page.try_borrow_mut() else {
            // The frame's page is busy (a frame script asked for its parent's layout).
            continue;
        };
        let frame_viewport = Viewport {
            cols: u16::try_from(content.width).unwrap_or(u16::MAX),
            rows: u16::try_from(content.height).unwrap_or(u16::MAX),
            ..viewport
        };
        let Ok(child) = page.layout(frame_viewport) else {
            continue;
        };
        slot.extent = CellPoint::new(child.cols, child.rows);
        let max = slot.max_scroll(content);
        slot.scroll = CellPoint::new(slot.scroll.col.min(max.col), slot.scroll.row.min(max.row));
        let offset = (
            i64::from(content.col) - i64::from(slot.scroll.col),
            i64::from(content.row) - i64::from(slot.scroll.row),
        );
        let child = match whole {
            Some(request) => {
                // The frame's whole document (its rows are its own).
                let mut request = request.clone();
                request.rows = None;
                let Some(whole_child) = page.snapshot(&request) else {
                    continue;
                };
                whole_child
            }
            None => Arc::new(child),
        };
        drop(page);
        let offset = match whole {
            Some(request) if request.offsets == SnapshotOffsets::Origin => {
                (i64::from(content.col), i64::from(content.row))
            }
            _ => offset,
        };
        // Focus targets go in order with the page's when the snapshot is dressed.
        let focusables = crate::frames::merge(
            snapshot,
            &child,
            crate::frames::Placement {
                frame: slot.sub.id,
                offset,
                visible: whole.is_none().then_some(visible),
                at: marks.get(&element).copied(),
            },
        );
        snapshot.focusables.extend(focusables);
        if let Some(pane) = crate::frames::frame_pane(element, slot) {
            snapshot.scroll_containers.push(pane);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;
    use std::sync::Arc;

    use super::*;
    use crate::models::PagePolicy;

    fn page(source: &str) -> NativePage {
        let assets = AssetLoader::new(None, PagePolicy::default(), Arc::new(crate::NoAssets))
            .expect("loader");
        NativePage::load(source, assets, false)
    }

    /// A page with an `<iframe>` (content box at column 2, row 2, 20 x 4 cells) showing a
    /// frame document of ten lines.
    fn framed() -> (NativePage, NodeId, crate::seams::SharedPage) {
        let mut parent = page(
            "<body style='margin:0'><p style='margin:0'>Top</p>\
             <p style='margin:0'><iframe id=f style='display:block;margin-left:2ch;width:20ch;\
             height:4em;border:0'></iframe></p><p style='margin:0'>After</p></body>",
        );
        let mut body = String::from("<body style='margin:0'>");
        for i in 0..10 {
            let _ = write!(
                body,
                "<p style='margin:0'><a href='#l{i}' id=l{i}>Line {i}</a></p>"
            );
        }
        let child: crate::seams::SharedPage =
            std::rc::Rc::new(std::cell::RefCell::new(page(&body)));
        let element = parent.element_by_id("f").expect("iframe");
        parent.attach_frame(
            element,
            crate::frames::Subdocument {
                id: crate::models::FrameId(3),
                page: std::rc::Rc::clone(&child),
                held: None,
            },
        );
        (parent, element, child)
    }

    #[test]
    fn restyled_siblings_without_boxes_do_not_list_each_other() {
        const RECTS: usize = 300;
        let mut page = page(&format!(
            "<style>rect {{ color: red }} .on rect {{ color: blue }}</style>\
             <body><svg id=s>{}</svg></body>",
            "<rect/>".repeat(RECTS)
        ));
        page.relayout(Viewport::new(60, 20)).expect("layout");
        let svg = page.element_by_id("s").expect("svg");
        page.set_attribute(svg, "class", "on").expect("class");
        source::LISTED.set(0);
        page.relayout(Viewport::new(60, 20)).expect("layout");
        let listed = source::LISTED.get();
        assert!(listed <= 10 * RECTS, "{listed} children listed");
    }

    /// What changes only a custom property changes those that inherit and use it.
    #[test]
    fn a_changed_custom_property_reaches_descendants() {
        let mut page = page(
            "<style>#a { --c: red } #a.on { --c: blue } b { color: var(--c) }</style>\
             <div id=a><p><b id=b>text</b></p></div>",
        );
        let color = |page: &mut NativePage| {
            page.relayout(Viewport::new(60, 20)).expect("layout");
            let b = page.element_by_id("b").expect("b");
            page.computed_property(b, "color").expect("color")
        };
        assert_eq!(color(&mut page), "rgb(255, 0, 0)");
        let a = page.element_by_id("a").expect("a");
        page.set_attribute(a, "class", "on").expect("class");
        assert_eq!(color(&mut page), "rgb(0, 0, 255)");
        page.set_attribute(a, "style", "--c: lime").expect("style");
        assert_eq!(color(&mut page), "rgb(0, 255, 0)");
    }

    /// Computed values are of the page as it is, however often they were read before.
    #[test]
    fn computed_values_follow_changes_further_down() {
        let mut page = page(
            "<style>.on { color: blue } .on + i { color: lime } .in i { color: red }</style>\
             <div id=top><p><b id=b>text</b><i id=i>text</i></p></div><div id=other></div>",
        );
        let color = |page: &mut NativePage, id: &str| {
            let element = page.element_by_id(id).expect("element");
            page.computed_property(element, "color").expect("color")
        };
        page.relayout(Viewport::new(60, 20)).expect("layout");
        assert_eq!(color(&mut page, "b"), "rgb(0, 0, 0)");
        let b = page.element_by_id("b").expect("b");
        page.set_attribute(b, "class", "on").expect("class");
        assert_eq!(color(&mut page, "b"), "rgb(0, 0, 255)");
        assert_eq!(color(&mut page, "i"), "rgb(0, 255, 0)");
        // Restyled twice for the layout before the value is read; moved in between.
        page.set_attribute(b, "class", "").expect("class");
        page.relayout(Viewport::new(60, 20)).expect("layout");
        let (i, other) = (page.element_by_id("i"), page.element_by_id("other"));
        let (i, other) = (i.expect("i"), other.expect("other"));
        page.set_attribute(other, "class", "in").expect("class");
        page.insert_before(other, i, None).expect("append");
        page.relayout(Viewport::new(60, 20)).expect("layout");
        assert_eq!(color(&mut page, "b"), "rgb(0, 0, 0)");
        assert_eq!(color(&mut page, "i"), "rgb(255, 0, 0)");
        page.set_inner_html(other, "<p><u class=on id=u>new</u></p>")
            .expect("html");
        assert_eq!(color(&mut page, "u"), "rgb(0, 0, 255)");
    }

    #[test]
    fn one_child_generates_boxes_when_the_list_has_it() {
        let page = page(
            "<details><i></i><summary></summary><!-- c --><summary></summary></details>\
             <details open><i></i><summary></summary></details><select><option>a</select>\
             <div><template shadowrootmode=open><p></p><slot name=a><b></b></slot>\
             <slot name=none><b></b>text</slot></template><i slot=a></i><i></i></div>\
             <slot><b></b></slot><details><i></i></details>",
        );
        let dom = page.dom();
        let nodes: Vec<Id> = dom.flat_tree_descendants(dom.document());
        let all: Vec<Id> = nodes
            .iter()
            .flat_map(|&node| {
                dom.inclusive_descendants(node).chain(
                    dom.shadow_root(node)
                        .into_iter()
                        .flat_map(|root| dom.descendants(root)),
                )
            })
            .collect();
        let mut held = 0;
        for &parent in all.iter().filter(|&&node| dom.node(node).is_element()) {
            let mut children = Vec::new();
            source::box_children(dom, parent, &mut children);
            held += children.len();
            for &child in &all {
                assert_eq!(
                    source::is_box_child(dom, parent, child),
                    children.contains(&child),
                    "{:?} in {:?}",
                    dom.local_name(child),
                    dom.local_name(parent)
                );
            }
        }
        assert!(held > 20, "{held}");
    }

    #[test]
    fn content_visibility_skips_what_the_window_does_not_show() {
        let sections = |style: &str| {
            let mut body = format!(
                "<!DOCTYPE html><style>section {{ {style} }}</style><body style='margin:0'>"
            );
            for index in 0..200 {
                let _ = write!(
                    body,
                    "<section><h2 style='margin:0'>Heading {index}</h2><p style='margin:0'>Text \
                     {index} that wraps over two lines at sixty columns of width, more or less.</p>\
                     </section>"
                );
            }
            body
        };
        // Shown `auto` contents are contained (layout, style, paint): as `contain: content`.
        let plain = page(&sections("contain: content"))
            .relayout(Viewport::new(60, 20))
            .expect("layout");
        let auto = sections("content-visibility: auto; contain-intrinsic-size: auto 2em");
        // Without a window the host shows everything: nothing is skipped.
        let whole = page(&auto).relayout(Viewport::new(60, 20)).expect("layout");
        assert_eq!(whole.runs, plain.runs);
        let mut windowed = page(&auto);
        windowed.set_root_window(Some(0..20));
        let mut snapshot = windowed.relayout(Viewport::new(60, 20)).expect("layout");
        for _ in 0..4 {
            if !snapshot.pending {
                break;
            }
            snapshot = windowed.relayout(Viewport::new(60, 20)).expect("layout");
        }
        assert!(!snapshot.pending);
        let top = |snapshot: &LayoutSnapshot| -> Vec<crate::models::TextRun> {
            snapshot
                .runs
                .iter()
                .filter(|run| run.origin.row < 20)
                .cloned()
                .collect()
        };
        assert_eq!(
            top(&snapshot),
            top(&plain),
            "what the window shows is laid out"
        );
        assert!(
            snapshot.runs.len() * 4 < plain.runs.len(),
            "the rest is skipped"
        );
        // Skipped sections take their intrinsic size: the document is that long.
        assert!(snapshot.rows < plain.rows);
        // Whole-document queries see everything.
        let anchors = windowed
            .snapshot(&SnapshotRequest::metadata(SnapshotOffsets::Origin))
            .expect("metadata");
        let reference = page(&sections(""))
            .snapshot(&SnapshotRequest::metadata(SnapshotOffsets::Origin))
            .expect("metadata");
        assert_eq!(anchors.links.len(), reference.links.len());
        // `hidden` skips always, at its contain-intrinsic size.
        let hidden = page(&sections(
            "content-visibility: hidden; contain-intrinsic-size: 2em",
        ))
        .relayout(Viewport::new(60, 20))
        .expect("layout");
        assert_eq!(hidden.runs.len(), 0);
        assert_eq!(hidden.rows, 400);
    }

    /// 200 sections with ids `s0`.. and a link each, styled `style`.
    fn cv_sections(style: &str) -> String {
        let mut body =
            format!("<!DOCTYPE html><style>section {{ {style} }}</style><body style='margin:0'>");
        for index in 0..200 {
            let _ = write!(
                body,
                "<section id=s{index}><h2 style='margin:0'>Heading {index}</h2><p style='margin:0'>\
                 Text {index} that wraps over two lines at sixty columns of width, more or less \
                 <a id=a{index} href='#s{index}'>link{index}</a>.</p></section>"
            );
        }
        body
    }

    /// Lay out until nothing is pending.
    fn settle(page: &mut NativePage, viewport: Viewport) -> LayoutSnapshot {
        let mut snapshot = page.relayout(viewport).expect("layout");
        for _ in 0..6 {
            if !snapshot.pending {
                break;
            }
            snapshot = page.relayout(viewport).expect("layout");
        }
        assert!(!snapshot.pending);
        snapshot
    }

    fn shows(snapshot: &LayoutSnapshot, text: &str) -> bool {
        snapshot.runs.iter().any(|run| run.text.contains(text))
    }

    /// Whether the element with id `id` skips its contents in the latest layout.
    fn skips(page: &NativePage, id: &str) -> bool {
        let element = page.id(element_of(page, id)).expect("element");
        page.boxes
            .as_ref()
            .expect("boxes")
            .skipped_contents()
            .skipped
            .contains(&NodeKey(element.to_bits()))
    }

    #[test]
    fn relevant_content_visibility_contents_lay_out_wherever_they_are() {
        let viewport = Viewport::new(60, 20);
        let auto = cv_sections("content-visibility: auto; contain-intrinsic-size: auto 2em");
        let plain = page(&cv_sections("")).relayout(viewport).expect("layout");
        let mut windowed = page(&auto);
        windowed.set_root_window(Some(0..20));
        let _ = settle(&mut windowed, viewport);
        assert!(skips(&windowed, "s150"));
        assert!(!skips(&windowed, "s0"));
        // Every `auto` element reports its first state.
        let changes = windowed.take_skip_changes();
        assert_eq!(changes.len(), 200);
        assert!(changes.iter().filter(|(_, skipped)| *skipped).count() > 180);
        // Focus inside a far section makes it relevant (CSS Contain 2 §4.1).
        let link = element_of(&windowed, "a150");
        windowed.native.dom.set_focused_element(
            windowed.native.dom.document(),
            windowed.id(link),
            false,
        );
        let _ = settle(&mut windowed, viewport);
        assert!(!skips(&windowed, "s150"), "the focused section lays out");
        let section = element_of(&windowed, "s150");
        assert_eq!(windowed.take_skip_changes(), vec![(section, false)]);
        windowed
            .native
            .dom
            .set_focused_element(windowed.native.dom.document(), None, false);
        let _ = settle(&mut windowed, viewport);
        assert!(skips(&windowed, "s150"));
        assert_eq!(windowed.take_skip_changes(), vec![(section, true)]);
        // A target the host reveals stays relevant until its window moves on.
        windowed.keep_relevant(element_of(&windowed, "s120"));
        assert!(windowed.needs_layout());
        windowed.set_root_window(Some(500..520));
        let _ = settle(&mut windowed, viewport);
        assert!(!skips(&windowed, "s120"));
        windowed.set_root_window(Some(0..20));
        let moved = settle(&mut windowed, viewport);
        assert!(skips(&windowed, "s120"));
        // A whole-document query lays every `auto` section out (they are remembered at
        // their real sizes from then on), so the document's length is exact after it.
        assert!(moved.rows < plain.rows);
        let found = windowed
            .snapshot(&SnapshotRequest::whole(SnapshotOffsets::Origin))
            .expect("snapshot");
        assert!(
            shows(&found, "Text 199 "),
            "find in page sees skipped contents"
        );
        let after = settle(&mut windowed, viewport);
        assert_eq!(after.rows, plain.rows, "remembered sizes keep the extent");
        assert!(skips(&windowed, "s150"), "and they skip again");
        // A section that no longer says `auto` forgets its remembered size.
        let s199 = element_of(&windowed, "s199");
        windowed
            .set_attribute(s199, "style", "contain-intrinsic-size: 7em")
            .expect("style");
        let forgot = settle(&mut windowed, viewport);
        assert_eq!(forgot.rows, plain.rows - 3 + 7);
    }

    #[test]
    fn counters_and_quotes_number_in_order_and_containment_scopes_them() {
        let source = "<!DOCTYPE html><style>body { counter-reset: h; margin: 0 } \
            h2 { counter-increment: h; margin: 0 } h2::before { content: counter(h) '. ' } \
            section { counter-reset: s } h3 { counter-increment: s; margin: 0 } \
            h3::before { content: counters(s, '.') ' ' } q::before { content: open-quote } \
            q::after { content: close-quote } .contained { contain: style } \
            .cv { content-visibility: auto }</style>\
            <h2>One</h2><section><h3>A</h3><h3>B</h3></section><h2>Two</h2>\
            <div class=contained><h2>Inside</h2><p><q>a <q>b</q> c</q></p></div>\
            <h2>Three</h2><div class=cv><h2>Auto</h2></div><h2>Four</h2>";
        let mut page = page(source);
        let snapshot = page.relayout(Viewport::new(60, 20)).expect("layout");
        let text: String = snapshot
            .runs
            .iter()
            .map(|run| run.text.as_str())
            .collect::<Vec<_>>()
            .join("|");
        for expected in [
            "1. ", "One", "1 ", "A", "2 ", "B", "2. ", "Two", "3. ", "Inside", "\u{201c}",
            "\u{2018}", "\u{2019}", "\u{201d}",
        ] {
            assert!(text.contains(expected), "{expected:?} in {text}");
        }
        // The contained increments stay inside: the next heading is 3, not 4, and so for
        // `content-visibility` (style containment) too.
        assert!(
            text.contains("3. |Three") || text.contains("3. Three"),
            "{text}"
        );
        assert!(
            text.contains("4. |Four") || text.contains("4. Four"),
            "{text}"
        );
        // A heading inserted before the others renumbers them.
        let first = page.query_selector_all("h2").expect("query")[0];
        let heading = page.create_element("h2");
        let label = page.create_text("Zero");
        page.insert_before(heading, label, None).expect("text");
        let body = page.parent(first).expect("body");
        page.insert_before(body, heading, Some(first))
            .expect("insert");
        let snapshot = page.relayout(Viewport::new(60, 20)).expect("layout");
        let text: String = snapshot
            .runs
            .iter()
            .map(|run| run.text.as_str())
            .collect::<Vec<_>>()
            .join("|");
        assert!(
            text.contains("5. |Four") || text.contains("5. Four"),
            "{text}"
        );
    }

    #[test]
    fn hidden_contents_are_not_found_focused_or_listed() {
        let viewport = Viewport::new(60, 20);
        let mut hidden = page(&cv_sections(
            "content-visibility: hidden; contain-intrinsic-size: 2em",
        ));
        let _ = hidden.relayout(viewport).expect("layout");
        let whole = hidden
            .snapshot(&SnapshotRequest::whole(SnapshotOffsets::Origin))
            .expect("snapshot");
        assert_eq!(crate::snapshot::find(&whole, "Text").len(), 0);
        assert_eq!(whole.links.len(), 0);
        let metadata = hidden
            .snapshot(&SnapshotRequest::metadata(SnapshotOffsets::Origin))
            .expect("metadata");
        assert_eq!(metadata.focusables.len(), 0);
        assert!(
            metadata
                .anchors
                .iter()
                .all(|anchor| !anchor.name.starts_with('a'))
        );
        // `hidden` never fires the `auto` state event.
        assert_eq!(hidden.take_skip_changes().len(), 0);
    }

    #[test]
    fn a_pane_of_known_height_lays_out_what_it_shows_first() {
        let mut body = String::from(
            "<body style='margin:0;height:100%'><div style='display:flex;flex-direction:column;\
             height:100%'><header style='height:2em'>Head</header><main id=m style='flex:1;\
             overflow-y:auto;min-height:0'>",
        );
        for index in 0..400 {
            let _ = write!(body, "<p style='margin:0'>Pane line {index}</p>");
        }
        body.push_str("</main></div></body>");
        let source = format!("<!DOCTYPE html><html style='height:100%'>{body}</html>");
        let all = page(&source)
            .relayout(Viewport::new(60, 20))
            .expect("layout");
        let mut progressive = page(&source);
        progressive.set_root_window(Some(0..20));
        let first = progressive.relayout(Viewport::new(60, 20)).expect("layout");
        assert!(first.pending, "the pane stops below what it shows");
        assert_eq!(first.runs, all.runs, "what shows is exact");
        let pane = |snapshot: &LayoutSnapshot| {
            snapshot
                .scroll_containers
                .iter()
                .map(|pane| pane.extent)
                .max()
        };
        assert!(pane(&first) < pane(&all), "its extent grows once done");
        let done = progressive.relayout(Viewport::new(60, 20)).expect("layout");
        assert!(!done.pending);
        assert_eq!(pane(&done), pane(&all));
        assert_eq!(done.runs, all.runs);
    }

    #[test]
    fn progressive_layout_shows_the_window_exactly_and_finishes_later() {
        let source = long(300);
        let mut whole = page(&source);
        let all = whole.relayout(Viewport::new(60, 20)).expect("layout");
        let mut progressive = page(&source);
        progressive.set_root_window(Some(0..20));
        let first = progressive.relayout(Viewport::new(60, 20)).expect("layout");
        assert!(first.pending, "stops below the window");
        assert!(first.rows < all.rows);
        let shown = |snapshot: &LayoutSnapshot| -> Vec<crate::models::TextRun> {
            snapshot
                .runs
                .iter()
                .filter(|run| run.origin.row < 30)
                .cloned()
                .collect()
        };
        assert_eq!(shown(&first), shown(&all));
        assert!(progressive.needs_layout());
        let done = progressive.relayout(Viewport::new(60, 20)).expect("layout");
        assert!(!done.pending);
        assert_eq!(done.rows, all.rows);
        assert_eq!(shown(&done), shown(&all));
        // Whole-document queries finish it at once.
        let mut queried = page(&source);
        queried.set_root_window(Some(0..20));
        let _ = queried.relayout(Viewport::new(60, 20)).expect("layout");
        let metadata = queried
            .snapshot(&SnapshotRequest::metadata(SnapshotOffsets::Origin))
            .expect("metadata");
        let reference = whole
            .snapshot(&SnapshotRequest::metadata(SnapshotOffsets::Origin))
            .expect("metadata");
        assert_eq!(metadata.anchors, reference.anchors);
        // At a new width it stops again, and the window still matches.
        let wide = progressive.relayout(Viewport::new(90, 20)).expect("layout");
        let reference = page(&source)
            .relayout(Viewport::new(90, 20))
            .expect("layout");
        assert_eq!(shown(&wide), shown(&reference));
    }

    #[test]
    fn content_placed_against_the_document_extent_is_never_painted_misplaced() {
        // An element placed from the bottom of the whole document shows in the window: the
        // first, progressive layout cannot know where, so it does not paint it (rather than
        // paint it in the wrong place); the next one (the host lays out again while a
        // layout is pending, with no input) places it.
        let source = long(300).replace(
            "<body>",
            "<body style=\"position:relative;margin:0\">\
             <div id=anchored style=\"position:absolute;left:0;bottom:calc(100% - 5em)\">\
             ANCHORED</div>",
        );
        let all = page(&source)
            .relayout(Viewport::new(60, 20))
            .expect("layout");
        let found = |snapshot: &LayoutSnapshot| {
            snapshot
                .runs
                .iter()
                .find(|run| run.text.contains("ANCHORED"))
                .map(|run| run.origin)
        };
        let expected = found(&all).expect("shown");
        assert!(expected.row < 20, "in the window: {expected:?}");
        let mut progressive = page(&source);
        progressive.set_root_window(Some(0..20));
        let first = progressive.relayout(Viewport::new(60, 20)).expect("layout");
        assert!(first.pending);
        assert_eq!(found(&first), None, "not painted at a provisional place");
        assert!(
            progressive
                .hit_test(CellPoint::new(1, expected.row))
                .is_none_or(|node| {
                    progressive.attribute(node, "id").as_deref() != Some("anchored")
                }),
            "nor hit"
        );
        let next = progressive.relayout(Viewport::new(60, 20)).expect("layout");
        assert!(!next.pending);
        assert_eq!(found(&next), Some(expected));
        // Boxes placed against the viewport, or by a flex container (laid out whole) are
        // right on the first frame.
        for (extra, text) in [
            (
                "<div style=\"position:fixed;bottom:0;left:0\">FIXED</div>",
                "FIXED",
            ),
            (
                "<div style=\"position:absolute;top:2em;left:0\">TOPPED</div>",
                "TOPPED",
            ),
        ] {
            let source = long(300).replace(
                "<body>",
                &format!("<body style=\"position:relative;margin:0\">{extra}"),
            );
            let all = page(&source)
                .relayout(Viewport::new(60, 20))
                .expect("layout");
            let mut progressive = page(&source);
            progressive.set_root_window(Some(0..20));
            let first = progressive.relayout(Viewport::new(60, 20)).expect("layout");
            assert!(first.pending);
            let at = |snapshot: &LayoutSnapshot| {
                snapshot
                    .runs
                    .iter()
                    .find(|run| run.text.contains(text))
                    .map(|run| run.origin)
            };
            assert!(at(&all).is_some(), "{text}");
            assert_eq!(at(&first), at(&all), "{text}");
        }
        let footer = format!(
            "<!DOCTYPE html><body style=\"margin:0;display:flex;flex-direction:column;\
             min-height:100vh\">{}<footer style=\"margin-top:auto\">FOOTER</footer></body>",
            "<p style=\"margin:0\">Line</p>".repeat(5)
        );
        let all = page(&footer)
            .relayout(Viewport::new(60, 20))
            .expect("layout");
        let mut progressive = page(&footer);
        progressive.set_root_window(Some(0..20));
        let first = progressive.relayout(Viewport::new(60, 20)).expect("layout");
        let at = |snapshot: &LayoutSnapshot| {
            snapshot
                .runs
                .iter()
                .find(|run| run.text.contains("FOOTER"))
                .map(|run| run.origin)
        };
        assert_eq!(at(&first), at(&all));
        assert_eq!(at(&all).map(|at| at.row), Some(19));
    }

    #[test]
    fn a_root_window_lists_only_its_rows_and_matches_the_whole_snapshot_there() {
        let source = long(300);
        let mut whole = page(&source);
        let all = whole.relayout(Viewport::new(60, 20)).expect("layout");
        let mut windowed = page(&source);
        windowed.set_root_window(Some(200..220));
        // Progressive: the first layout stops below the window, the next finishes.
        let first = windowed.relayout(Viewport::new(60, 20)).expect("layout");
        assert!(first.pending);
        let part = windowed.relayout(Viewport::new(60, 20)).expect("layout");
        assert!(!part.pending);
        assert_eq!(part.root_rows, Some(180..240));
        assert_eq!((part.rows, part.cols), (all.rows, all.cols));
        let inside = |snapshot: &LayoutSnapshot| -> Vec<crate::models::TextRun> {
            snapshot
                .runs
                .iter()
                .filter(|run| (185..235).contains(&run.origin.row))
                .cloned()
                .collect()
        };
        assert_eq!(inside(&part), inside(&all));
        assert!(
            part.runs.len() * 3 < all.runs.len(),
            "{} of {}",
            part.runs.len(),
            all.runs.len()
        );
        assert!(
            part.runs
                .iter()
                .all(|run| (170..250).contains(&run.origin.row))
        );
        // Moving the window repaints there; no window lists everything again.
        windowed.set_root_window(Some(0..20));
        let top = windowed.relayout(Viewport::new(60, 20)).expect("layout");
        assert_eq!(inside(&top), Vec::new());
        assert!(top.runs.iter().any(|run| run.origin.row < 5));
        windowed.set_root_window(None);
        let again = windowed.relayout(Viewport::new(60, 20)).expect("layout");
        assert_eq!(again.runs, all.runs);
    }

    #[test]
    fn going_back_to_a_width_reuses_its_layout_and_matches_a_fresh_one() {
        let source = long(40);
        let fresh = |cols| {
            page(&source)
                .relayout(Viewport::new(cols, 20))
                .expect("layout")
        };
        let mut page = page(&source);
        let wide = page.relayout(Viewport::new(80, 20)).expect("layout");
        let _ = page.relayout(Viewport::new(50, 20)).expect("layout");
        assert!(page.retained.is_some(), "the other width is kept");
        assert_eq!(page.relayout(Viewport::new(80, 20)).expect("layout"), wide);
        assert_eq!(wide, fresh(80));
        // A change while at another width: the kept layout no longer shows the document.
        let _ = page.relayout(Viewport::new(50, 20)).expect("layout");
        let section = page.element_by_id("p3").expect("paragraph");
        page.set_attribute(section, "class", "on").expect("class");
        let _ = page.relayout(Viewport::new(50, 20)).expect("layout");
        let changed = page.relayout(Viewport::new(80, 20)).expect("layout");
        let mut reference = page_with(&source, |p| {
            let section = p.element_by_id("p3").expect("paragraph");
            p.set_attribute(section, "class", "on").expect("class");
        });
        assert_eq!(
            changed,
            reference.relayout(Viewport::new(80, 20)).expect("layout")
        );
    }

    /// A page of `source` changed by `change` before its first layout.
    fn page_with(source: &str, change: impl FnOnce(&mut NativePage)) -> NativePage {
        let mut p = page(source);
        change(&mut p);
        p
    }

    #[test]
    fn frames_paint_and_focus_at_their_iframes_place_and_scroll_in_chains() {
        let mut parent = page(
            "<body style='margin:0'><a href='#a' id=before>Before</a>\
             <iframe id=f style='display:block;width:20ch;height:4em;border:0'></iframe>\
             <a href='#b' id=after>After</a>\
             <div style='position:absolute;top:1em;left:0;width:6ch;background:white'>Over</div>\
             </body>",
        );
        let lines: String = (0..10)
            .map(|i| format!("<p style='margin:0'><a href='#l{i}'>Line {i}</a></p>"))
            .fold(String::from("<body style='margin:0'>"), |mut out, line| {
                out.push_str(&line);
                out
            });
        let child: crate::seams::SharedPage =
            std::rc::Rc::new(std::cell::RefCell::new(page(&lines)));
        let element = parent.element_by_id("f").expect("iframe");
        let frame = crate::models::FrameId(5);
        parent.attach_frame(
            element,
            crate::frames::Subdocument {
                id: frame,
                page: std::rc::Rc::clone(&child),
                held: None,
            },
        );
        let snapshot = parent.relayout(Viewport::new(40, 12)).expect("layout");
        let at = |text: &str| snapshot.runs.iter().position(|run| run.text == text);
        // The frame paints where its iframe does: before the overlay positioned over it.
        let (line, over) = (
            at("Line 0").expect("frame text"),
            at("Over").expect("overlay"),
        );
        assert!(line < over, "the overlay paints over the frame");
        // Inline content paints after block-level replaced content (CSS 2.1 E.2).
        assert!(at("Before").expect("before") > line);
        // Its focus targets sit between the page's around the iframe.
        let order: Vec<bool> = snapshot
            .focusables
            .iter()
            .map(|target| target.node.frame() == frame)
            .collect();
        let first = order
            .iter()
            .position(|&framed| framed)
            .expect("frame targets");
        let last = order
            .iter()
            .rposition(|&framed| framed)
            .expect("frame targets");
        assert!(first > 0 && last + 1 < order.len(), "{order:?}");
        assert!(
            order[first..=last].iter().all(|&framed| framed),
            "{order:?}"
        );
        let whole = parent
            .snapshot(&SnapshotRequest::metadata(SnapshotOffsets::Origin))
            .expect("metadata");
        let names: Vec<NodeId> = whole.focusables.iter().map(|t| t.node).collect();
        let before = element_of(&parent, "before");
        let after = element_of(&parent, "after");
        let (b, a) = (
            names.iter().position(|&n| n == before).expect("before"),
            names.iter().position(|&n| n == after).expect("after"),
        );
        assert_eq!(a - b - 1, 10, "every frame target between: {names:?}");
        // Scroll chains: a frame node's run through the frame root (the iframe).
        let node = snapshot.runs[line].node;
        let chain = parent.scroll_ancestors(node).expect("chain");
        assert_eq!(chain.first(), Some(&element));
        let port = parent.scroll_port(element).expect("the frame's root port");
        assert!(port.max.1 > 0.0 && port.user == (true, true));
        let row_px = f64::from(Viewport::new(40, 12).cell_px.height);
        assert!(parent.set_scroll_offset(element, 0.0, 3.0 * row_px));
        let scrolled = parent.relayout(Viewport::new(40, 12)).expect("layout");
        let top = scrolled
            .runs
            .iter()
            .find(|run| run.node.frame() == frame)
            .expect("frame text");
        assert_eq!(top.text, "Line 3");
    }

    fn element_of(page: &NativePage, id: &str) -> NodeId {
        page.element_by_id(id).expect(id)
    }

    #[test]
    fn frames_show_in_their_iframes_namespaced_clipped_and_scrolled() {
        let (mut parent, element, child) = framed();
        let frame = crate::models::FrameId(3);
        let snapshot = parent.relayout(Viewport::new(40, 12)).expect("layout");
        let text = |snapshot: &LayoutSnapshot, text: &str| {
            snapshot.runs.iter().find(|run| run.text == text).cloned()
        };
        let first = text(&snapshot, "Line 0").expect("the frame shows");
        assert_eq!(first.node.frame(), frame);
        assert!(first.node.local().frame().is_top());
        // In the content box, under the paragraph before it.
        assert_eq!((first.origin.col, first.origin.row), (2, 1));
        assert_eq!(first.clip, Some(CellRect::new(2, 1, 20, 4)));
        // Only what the box shows.
        assert!(text(&snapshot, "Line 3").is_some());
        assert!(text(&snapshot, "Line 4").is_none(), "clipped below the box");
        assert!(
            snapshot
                .runs
                .iter()
                .all(|run| !run.text.contains("[frame]"))
        );
        assert!(text(&snapshot, "After").is_some_and(|run| run.origin.row == 5));
        // Links and focus targets come along, namespaced; the link index follows.
        let link = first.link.expect("a link run");
        assert_eq!(snapshot.links[link as usize].node, first.node);
        assert!(snapshot.focusables.iter().any(|f| f.node == first.node));
        // The iframe is a scroll container of the page: its root offset and extent.
        let pane = snapshot
            .scroll_containers
            .iter()
            .find(|pane| pane.node == element)
            .expect("the frame's pane");
        assert_eq!(pane.rect, CellRect::new(2, 1, 20, 4));
        assert_eq!(pane.extent.row, 10);
        // Hit testing descends into the frame.
        let hit = parent.frame_at(CellPoint::new(3, 2)).expect("in the frame");
        assert_eq!((hit.frame, hit.element), (frame, element));
        assert_eq!(hit.point, CellPoint::new(1, 1));
        let node = parent.hit_test(CellPoint::new(3, 2)).expect("a node");
        assert_eq!(node.frame(), frame);
        assert_eq!(child.borrow().hit_test(hit.point), Some(node.local()));
        assert!(parent.frame_at(CellPoint::new(3, 0)).is_none());
        // Scrolling the frame's root moves its content in the box, within its extent.
        assert!(parent.scroll_frame(element, 0, 3));
        let scrolled = parent.relayout(Viewport::new(40, 12)).expect("layout");
        assert!(text(&scrolled, "Line 2").is_none());
        assert!(text(&scrolled, "Line 3").is_some_and(|run| run.origin.row == 1));
        assert!(text(&scrolled, "Line 6").is_some_and(|run| run.origin.row == 4));
        assert!(parent.scroll_frame(element, 0, 100));
        assert!(!parent.scroll_frame(element, 0, 1), "at the end");
        let end = parent.relayout(Viewport::new(40, 12)).expect("layout");
        assert!(text(&end, "Line 9").is_some_and(|run| run.origin.row == 4));
        // Whole-document snapshots hold every line of the frame.
        let whole = parent
            .snapshot(&SnapshotRequest::metadata(SnapshotOffsets::Origin))
            .expect("metadata");
        let frame_links = whole
            .links
            .iter()
            .filter(|link| link.node.frame() == frame)
            .count();
        assert_eq!(frame_links, 10);
        // A frame that changes shows on the parent's next layout.
        let changed = child.borrow().element_by_id("l9").expect("line");
        child
            .borrow_mut()
            .set_attribute(changed, "style", "color: red")
            .expect("style");
        assert!(parent.needs_layout());
        parent.detach_frame(element);
        let plain = parent.relayout(Viewport::new(40, 12)).expect("layout");
        assert!(plain.runs.iter().all(|run| run.node.frame().is_top()));
    }

    /// A long document: `count` sections of a heading and a paragraph, each section its own
    /// block formatting context (`bmux_layout` caches formatting context roots; in-flow
    /// blocks relay out with their formatting context).
    fn long(count: usize) -> String {
        let mut body = String::from(
            "<style>section { display: flow-root } .on { font-weight: bold } \
             .wide { padding-left: 4em }</style>",
        );
        for index in 0..count {
            let _ = write!(
                body,
                "<section><h2 id=h{index}>Heading {index}</h2><p id=p{index}>Paragraph {index} \
                 with <b>some</b> text that wraps across the line.</p></section>"
            );
        }
        format!("<!DOCTYPE html><body>{body}</body>")
    }

    fn element(page: &NativePage, id: &str) -> NodeId {
        page.element_by_id(id).expect(id)
    }

    fn text_child(page: &NativePage, node: NodeId) -> NodeId {
        page.children(node)
            .into_iter()
            .find(|&child| page.kind(child) == Some(NodeKind::Text))
            .expect("text")
    }

    /// A deterministic generator (xorshift) for the randomized reuse tests.
    struct Rng(u64);

    impl Rng {
        fn below(&mut self, bound: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            usize::try_from(self.0 % (bound.max(1) as u64)).unwrap_or(0)
        }
    }

    /// The display list (every item built) and cell projection the latest layout reused
    /// across widths, scrolls and changes are what a fresh build and a fresh painter give:
    /// items keep what the document derived while it holds, and the painter's cached
    /// projections (replayed, recorded again in place, packed) paint what a new one does.
    #[test]
    fn reused_items_and_projections_match_fresh_ones() {
        let mut body = String::from(
            "<style>.on { font-weight: bold } .wide { padding-left: 4em } \
             .hidden { display: none } .dark p { color: blue }</style><div id=pane style='height:6em;overflow:auto'>",
        );
        for index in 0..24 {
            let _ = write!(
                body,
                "<p id=q{index}>Pane {index} <a href='#p{index}'>to {index}</a></p>"
            );
        }
        body.push_str(
            "</div><table><tr><td>a</td><td style='border:1px solid'>b</td></tr></table>",
        );
        for index in 0..60 {
            let _ = write!(
                body,
                "<h2 id=h{index}>Heading {index}</h2><p id=p{index}>Paragraph {index} with \
                 <a href='#h{index}'>a link</a> and <b id=b{index}>bold</b> text that wraps \
                 across the line.</p>"
            );
        }
        let source = format!("<!DOCTYPE html><html id=root><body>{body}</body></html>");
        for seed in [
            0x9e37_79b9_7f4a_7c15_u64,
            0x2545_f491_4f6c_dd1d,
            0x1234_5678_9abc_def1,
        ] {
            let mut page = page(&source);
            let mut rng = Rng(seed);
            let mut cols = 80;
            let mut log = Vec::new();
            for step in 0..60 {
                match rng.below(9) {
                    0..=2 => {
                        cols = [44, 60, 80, 100][rng.below(4)];
                        log.push(format!("width {cols}"));
                    }
                    3 | 4 => {
                        let (id, y) = (["root", "pane"][rng.below(2)], rng.below(40) * 16);
                        let node = element(&page, id);
                        page.set_scroll_offset(node, 0.0, f64::from(u32::try_from(y).unwrap_or(0)));
                        log.push(format!("scroll {id} to {y}"));
                    }
                    5 => {
                        let id = format!("p{}", rng.below(60));
                        let class = ["", "on", "wide", "hidden"][rng.below(4)];
                        let node = element(&page, &id);
                        page.set_attribute(node, "class", class).expect("class");
                        log.push(format!("class {class} on {id}"));
                    }
                    6 => {
                        let id = format!("b{}", rng.below(60));
                        let node = element(&page, &id);
                        let text = text_child(&page, node);
                        page.set_text_content(text, "much longer bold text")
                            .expect("text");
                        log.push(format!("text of {id}"));
                    }
                    7 => {
                        // Every paragraph repaints: most cached items and projections go.
                        let class = ["", "dark"][rng.below(2)];
                        let node = element(&page, "root");
                        page.set_attribute(node, "class", class).expect("class");
                        log.push(format!("class {class} on the root"));
                    }
                    _ => {
                        let id = format!("h{}", rng.below(60));
                        let node = element(&page, &id);
                        page.set_attribute(node, "href", "#x").expect("attribute");
                        log.push(format!("attribute on {id}"));
                    }
                }
                let _ = page.relayout(Viewport::new(cols, 20)).expect("layout");
                let laid = page.laid.take().expect("laid out");
                let source = page.paint_source();
                let mut list = laid.list.clone();
                bmux_paint::realize_all(&mut list, &laid.tree, &source);
                let fresh = bmux_paint::build(&laid.tree, &source);
                let cell = laid.cell;
                let what = || format!("seed {seed:#x} step {step}:\n{}", log.join("\n"));
                assert_eq!(
                    bmux_paint::cells::project(&list, &laid.tree, cell).snapshot,
                    bmux_paint::cells::project(&fresh, &laid.tree, cell).snapshot,
                    "items: {}",
                    what()
                );
                let expected = bmux_paint::cells::CellPainter::new()
                    .paint(&laid.list, &laid.tree, cell)
                    .snapshot;
                let mut painter = laid.painter.clone();
                for paint in 0..2 {
                    assert_eq!(
                        painter.paint(&laid.list, &laid.tree, cell).snapshot,
                        expected,
                        "paint {paint}: {}",
                        what()
                    );
                }
                page.laid = Some(laid);
            }
        }
    }

    #[test]
    fn small_changes_relayout_a_bounded_part_of_the_document() {
        let viewport = Viewport::new(80, 24);
        let mut page = page(&long(300));
        let first = page.layout(viewport).expect("layout");
        let (full, rebuilds) = page.layout_stats();
        assert_eq!(rebuilds, 1);
        assert!(full.layouts >= 300, "{full:?}");

        // Changing a paragraph's text relays out that paragraph and its ancestors only.
        let p = element(&page, "p150");
        let text = text_child(&page, p);
        page.reset_layout_stats();
        page.set_text_content(text, "Changed text").unwrap();
        let snapshot = page.layout(viewport).expect("layout");
        let (stats, rebuilds) = page.layout_stats();
        assert_eq!(rebuilds, 1, "a text change keeps the box tree");
        assert!(stats.layouts < full.layouts / 20, "{stats:?} of {full:?}");
        assert!(snapshot.runs.iter().any(|run| run.text.contains("Changed")));

        // A class change that restyles one element.
        let h = element(&page, "h20");
        page.reset_layout_stats();
        page.set_attribute(h, "class", "on").unwrap();
        let snapshot = page.layout(viewport).expect("layout");
        let (stats, rebuilds) = page.layout_stats();
        assert_eq!(rebuilds, 1, "a restyle keeps the box tree");
        assert!(stats.layouts < full.layouts / 20, "{stats:?} of {full:?}");
        assert!(
            snapshot
                .runs
                .iter()
                .any(|run| run.text.contains("Heading 20") && run.style.bold)
        );

        // A layout-affecting class change moves the paragraph's text.
        page.reset_layout_stats();
        page.set_attribute(p, "class", "wide").unwrap();
        let snapshot = page.layout(viewport).expect("layout");
        let (stats, rebuilds) = page.layout_stats();
        assert_eq!(rebuilds, 1);
        assert!(stats.layouts < full.layouts / 20, "{stats:?} of {full:?}");
        let moved = snapshot
            .runs
            .iter()
            .find(|run| run.text.contains("Changed"))
            .expect("run");
        assert_eq!(moved.origin.col, 4 * 2, "4em of 2-cell ems");

        // Inserting an element rebuilds the boxes of its section only.
        let section = page.parent(p).unwrap();
        let extra = page.create_element("p");
        let text = page.create_text("Inserted paragraph");
        page.insert_before(extra, text, None).unwrap();
        page.reset_layout_stats();
        page.insert_before(section, extra, None).unwrap();
        let snapshot = page.layout(viewport).expect("layout");
        let (stats, rebuilds) = page.layout_stats();
        assert_eq!(rebuilds, 1, "an insertion keeps the rest of the box tree");
        assert!(stats.layouts < full.layouts / 20, "{stats:?} of {full:?}");
        assert!(
            snapshot
                .runs
                .iter()
                .any(|run| run.text.contains("Inserted"))
        );

        // Removing it, and inserting one at the document element, too (the latter rebuilds
        // everything: nothing above the body can be rebuilt alone).
        page.remove(extra).unwrap();
        let snapshot = page.layout(viewport).expect("layout");
        assert_eq!(page.layout_stats().1, 1);
        assert!(
            !snapshot
                .runs
                .iter()
                .any(|run| run.text.contains("Inserted"))
        );
        let document = page.document();
        let html = page
            .children(document)
            .into_iter()
            .find(|&child| page.kind(child) == Some(NodeKind::Element))
            .unwrap();
        let comment = page.create_comment("x");
        page.insert_before(html, comment, None).unwrap();
        let _ = page.layout(viewport).expect("layout");
        assert_eq!(page.layout_stats().1, 2);
        assert_eq!(first.cols, 80);
    }

    #[test]
    fn layouts_without_changes_do_not_restyle() {
        let viewport = Viewport::new(80, 24);
        let mut page = page(&long(20));
        let _ = page.layout(viewport).expect("layout");
        assert!(!page.styles.restyle_pending());
        // Replacing the document element's children invalidates the document node, which
        // the element-only restyle traversal never visits.
        let document = page.document();
        let root = page
            .children(document)
            .into_iter()
            .find(|&child| page.kind(child) == Some(NodeKind::Element))
            .expect("documentElement");
        page.set_inner_html(root, "<body><p class=on>Swapped</p></body>")
            .unwrap();
        let snapshot = page.layout(viewport).expect("layout");
        assert!(snapshot.runs.iter().any(|run| run.text.contains("Swapped")));
        assert!(
            !page.styles.restyle_pending(),
            "an invalidation stayed pending"
        );
        page.styles.restyle_stats = bmux_css::stylist::RestyleStats::default();
        let _ = page.layout(viewport).expect("layout");
        assert_eq!(
            page.styles.restyle_stats,
            bmux_css::stylist::RestyleStats::default()
        );
    }

    /// A page that keeps adding and removing elements holds styles for the ones it has, not
    /// for every one it had.
    #[test]
    fn styles_of_freed_elements_are_dropped() {
        let viewport = Viewport::new(80, 24);
        let mut page = page("<body><ul id=list></ul></body>");
        let list = element(&page, "list");
        let mut most = 0;
        for round in 0..400 {
            let old_rows = page.children(list);
            for &old in &old_rows {
                page.remove(old).unwrap();
                // Half go before the next layout sees them removed, half after one.
                if round % 2 == 0 {
                    page.release(old);
                }
            }
            for _ in 0..20 {
                let item = page.create_element("li");
                page.set_text_content(item, "row").unwrap();
                page.insert_before(list, item, None).unwrap();
                if round % 2 == 1 {
                    let gone = page.create_element("li");
                    page.insert_before(list, gone, None).unwrap();
                    let _ = page.layout(viewport).expect("layout");
                    page.remove(gone).unwrap();
                    let _ = page.layout(viewport).expect("layout");
                    page.release(gone);
                }
            }
            let _ = page.layout(viewport).expect("layout");
            if round % 2 == 1 {
                for old in old_rows {
                    page.release(old);
                }
            }
            most = most.max(page.styles.held());
        }
        assert!(most < 4096, "{most} styles held at once");
        let snapshot = page.layout(viewport).expect("layout");
        assert_eq!(
            snapshot
                .runs
                .iter()
                .filter(|run| run.text.contains("row"))
                .count(),
            20
        );
    }

    /// Structural changes, made after a first layout (rebuilding subtrees) and before one
    /// (a fresh box tree), lay out the same.
    #[test]
    fn subtree_rebuilds_match_a_fresh_layout() {
        let source = r#"<!DOCTYPE html><body>
            <style>.hidden { display: none } li::before { content: "> " }</style>
            <section id=a style="display:flow-root"><p id=a1>First paragraph</p></section>
            <div id=flex style="display:flex;gap:1em"><div id=f1>one</div><span id=f2>two</span></div>
            <ol id=list><li id=l1>a</li><li id=l2 class=hidden>b</li><li id=l3>c</li></ol>
            <table><tr id=row><td id=c1>x</td><td id=c2>y</td></tr></table>
            <div id=grid style="display:grid;grid-template-columns:auto 1fr"><b>k</b><i id=g2>v</i></div>
            <details id=d><summary>More</summary><p>Hidden detail</p></details>
            </body>"#;
        let mutate = |page: &mut NativePage| {
            let a = element(page, "a");
            let p = page.create_element("p");
            let text = page.create_text("Inserted into the section");
            page.insert_before(p, text, None).unwrap();
            page.insert_before(a, p, None).unwrap();
            let f2 = element(page, "f2");
            page.remove(f2).unwrap();
            let flex = element(page, "flex");
            let item = page.create_element("div");
            let text = page.create_text("three");
            page.insert_before(item, text, None).unwrap();
            page.insert_before(flex, item, None).unwrap();
            let l2 = element(page, "l2");
            page.remove_attribute(l2, "class").unwrap();
            let list = element(page, "list");
            let l1 = element(page, "l1");
            let li = page.create_element("li");
            let text = page.create_text("first");
            page.insert_before(li, text, None).unwrap();
            page.insert_before(list, li, Some(l1)).unwrap();
            let c2 = element(page, "c2");
            page.set_attribute(c2, "colspan", "2").unwrap();
            let g2 = element(page, "g2");
            page.set_attribute(g2, "style", "display:block").unwrap();
            let d = element(page, "d");
            page.set_attribute(d, "open", "").unwrap();
        };
        let viewport = Viewport::new(60, 30);
        let mut changed = page(source);
        let _ = changed.layout(viewport).expect("layout");
        mutate(&mut changed);
        let incremental = changed.layout(viewport).expect("layout");
        assert_eq!(
            changed.layout_stats().1,
            1,
            "subtrees rebuilt, not the tree"
        );
        let mut fresh = page(source);
        mutate(&mut fresh);
        let expected = fresh.layout(viewport).expect("layout");
        assert_eq!(incremental.runs, expected.runs);
        assert_eq!(incremental.boxes, expected.boxes);
        assert_eq!(incremental.rows, expected.rows);
        for text in ["Inserted", "three", "> ", "Hidden detail", "first"] {
            assert!(
                incremental.runs.iter().any(|run| run.text.contains(text)),
                "{text}"
            );
        }
    }

    #[test]
    fn incremental_layout_matches_a_fresh_layout() {
        let viewport = Viewport::new(60, 20);
        let source = long(20);
        let mut changed = page(&source);
        let _ = changed.layout(viewport).expect("layout");
        let p = element(&changed, "p5");
        let text = text_child(&changed, p);
        changed
            .set_text_content(
                text,
                "A much longer replacement text that wraps over several lines of the viewport",
            )
            .unwrap();
        let h = element(&changed, "h7");
        changed.set_attribute(h, "class", "wide on").unwrap();
        let incremental = changed.layout(viewport).expect("layout");
        assert_eq!(changed.layout_stats().1, 1);

        let mut fresh = page(&source);
        let p = element(&fresh, "p5");
        let text = text_child(&fresh, p);
        fresh
            .set_text_content(
                text,
                "A much longer replacement text that wraps over several lines of the viewport",
            )
            .unwrap();
        let h = element(&fresh, "h7");
        fresh.set_attribute(h, "class", "wide on").unwrap();
        let expected = fresh.layout(viewport).expect("layout");
        assert_eq!(incremental.runs, expected.runs);
        assert_eq!(incremental.boxes, expected.boxes);
        assert_eq!(incremental.rows, expected.rows);
    }

    /// Times each stage of loading the benchmark's large document (release builds):
    /// `cargo test --release -p bmux_html --features native --lib -- --ignored --nocapture
    /// profile_large_document`.
    #[test]
    #[ignore = "profiling aid"]
    fn profile_large_document() {
        use std::time::Instant;
        const PAGES: [&str; 4] = [
            include_str!("../../tests/fixtures/streaming/guide.html"),
            include_str!("../../tests/fixtures/streaming/dashboard.html"),
            include_str!("../../tests/fixtures/streaming/long-article.html"),
            include_str!("../../tests/fixtures/streaming/report.html"),
        ];
        let mut body = String::new();
        for _ in 0..100 {
            for page in PAGES {
                let start = page
                    .find("<body")
                    .map_or(0, |at| page[at..].find('>').map_or(0, |end| at + end + 1));
                let end = page.rfind("</body>").unwrap_or(page.len());
                body.push_str(&page[start..end]);
            }
        }
        let source = format!("<!doctype html><html><body>{body}</body></html>");
        let viewport = Viewport::new(100, 40);
        let mut best = [std::time::Duration::MAX; 3];
        let mut stats = None;
        for _ in 0..12 {
            let started = Instant::now();
            let mut page = page(&source);
            let parsed = started.elapsed();
            let at = Instant::now();
            page.restyle(viewport);
            let restyled = at.elapsed();
            let at = Instant::now();
            let _ = page.relayout(viewport).expect("layout");
            let laid = at.elapsed();
            for (best, time) in best.iter_mut().zip([parsed, restyled, laid]) {
                *best = (*best).min(time);
            }
            stats = Some(page.styles.restyle_stats);
        }
        println!(
            "best of 12: parse {:?} restyle {:?} boxes+layout+paint {:?}; {stats:?}",
            best[0], best[1], best[2]
        );
    }

    /// Scripts are told the same sizes, and the page shows the same afterwards, whether
    /// the whole page is laid out for each question or only what scripts ask about.
    #[test]
    fn geometry_for_scripts_needs_no_layout_of_the_page() {
        const SOURCE: &str = "<style>.a{width:50%;float:left}.b{display:none}\
            .c{display:flex;gap:4px}.d::before{content:'made '}.e{overflow:auto;height:20px}\
            </style><div id=root><p>one</p><div><span>two</span> and more</div></div>";
        let mut seed = 7_u32;
        let mut random = |below: usize| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (seed >> 16) as usize % below
        };
        let viewport = Viewport::new(80, 24);
        let mut pages: Vec<NativePage> = (0..2).map(|_| page(SOURCE)).collect();
        let root = pages[0].element_by_id("root").expect("root");
        let mut nodes = vec![root];
        for step in 0..400 {
            let at = nodes[random(nodes.len())];
            let (kind, value) = (random(7), random(6));
            let class = ["a", "b", "c", "d", "e", "a c"][value];
            let mut made = None;
            for page in &mut pages {
                match kind {
                    0 => page.set_attribute(at, "class", class).expect("class"),
                    1 => {
                        let style = format!("width:{}px;font-size:{}px", value * 30, 10 + value);
                        page.set_attribute(at, "style", &style).expect("style");
                    }
                    2 if at != root && nodes.len() > 8 => {
                        page.remove(at).expect("removed");
                    }
                    3 => {
                        let style = page.create_element("style");
                        let rule = format!("div{{padding:{value}px}}");
                        page.set_text_content(style, &rule).expect("rule");
                        page.insert_before(root, style, None).expect("inserted");
                    }
                    _ => {
                        let new = page.create_element(["div", "p", "span"][value % 3]);
                        let text = page.create_text("some words that wrap");
                        page.insert_before(new, text, None).expect("text");
                        page.insert_before(at, new, None).expect("inserted");
                        made = Some(new);
                    }
                }
            }
            nodes.extend(made);
            nodes.retain(|&node| pages[0].is_connected(node));
            let [only_asked, laid_out] = pages.as_mut_slice() else {
                panic!("two pages");
            };
            assert!(!only_asked.prepare_geometry(viewport).expect("prepared"));
            laid_out.layout(viewport).expect("laid out");
            for &node in &nodes {
                let what = |page: &NativePage| {
                    (
                        page.node_rect_px(node),
                        page.scroll_metrics_px(node),
                        page.client_metrics_px(node),
                    )
                };
                assert_eq!(what(only_asked), what(laid_out), "step {step}, {node:?}");
            }
            if random(5) == 0 {
                assert!(only_asked.needs_layout(), "step {step}");
                let show = |page: &mut NativePage| {
                    let shown = page.layout(viewport).expect("laid out");
                    assert!(!page.needs_layout());
                    format!("{shown:?}")
                };
                assert!(show(only_asked) == show(laid_out), "step {step}");
            }
        }
    }
}
