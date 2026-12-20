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

mod dom;
mod images;
mod paint;
mod parse;
mod reconcile;
mod source;
mod style;

use std::collections::BTreeMap;
use std::time::Duration;

use bmux_css::properties::ComputedValues;
use bmux_dom::NodeId as Id;
use bmux_layout::LayoutTree;
use bmux_layout::geom::{AvailableSpace, Point, Size};
use bmux_layout::input::{NodeKey, ReplacedContent};
use bmux_layout::snap::CellSize;
use bmux_layout::text::{FontMetrics, TextMeasurer, TextSegment};
use bmux_layout::text_engine::TextEngineMeasurer;
use bmux_layout::tree::FragmentTree;
use bmux_text::font::MonospaceFont;

pub use self::dom::NativeDom;
use self::dom::ext;
use self::images::{Images, Loaded};
use self::parse::PausingParser;
use self::style::Styles;
use crate::assets::AssetLoader;
use crate::models::{
    CellPoint, CellRect, ComputedStyle, Dirty, ErrorKind, HtmlError, IslandId, LayoutSnapshot,
    NodeId, PixelSize, RasterImage, Rgba, Viewport,
};
use crate::seams::{Dom, IslandContent, LayoutEngine, NodeKind, Page, StyleEngine};
use crate::snapshot::{DEFAULT_BAND_ROWS, index_bands};

/// The page laid out with its own (not cell-normalized) values and proportional font
/// metrics, for script geometry: what a browser would report, in CSS px.
struct Geometry {
    key: (u64, u64, u64, Viewport),
    tree: FragmentTree,
}

/// The latest layout.
struct Laid {
    tree: FragmentTree,
    /// The display list painted from `tree`.
    list: bmux_paint::DisplayList,
    rects: Vec<(NodeId, CellRect)>,
    islands: Vec<IslandId>,
    cell: CellSize,
}

/// A document in the native backend.
pub struct NativePage {
    native: NativeDom,
    parser: Option<PausingParser>,
    pending_script: Option<Id>,
    assets: AssetLoader,
    styles: Styles,
    images: Images,
    replaced: BTreeMap<u64, ReplacedContent>,
    hidden: ComputedValues,
    boxes: Option<LayoutTree>,
    /// The DOM version and style generation the box tree was built from.
    built: Option<(u64, u64)>,
    laid: Option<Laid>,
    /// What the latest layout showed: DOM version, style generation, image loads, viewport.
    laid_key: Option<(u64, u64, u64, Viewport)>,
    viewport: Viewport,
    geometry: std::cell::RefCell<Option<Geometry>>,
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

impl NativePage {
    /// Parse `source`. With `scripting`, the parse stops at the first parser-inserted
    /// script; [`Page::next_parser_script`] drives it on (any other use finishes it).
    #[must_use]
    pub fn load(source: &str, assets: AssetLoader, scripting: bool) -> Self {
        let mut native = NativeDom::default();
        let document = native.dom.document();
        native.dom.set_document_url(document, assets.base());
        let (parser, pause) = PausingParser::new(source, scripting, &mut native.dom);
        let mut page = Self {
            native,
            parser: Some(parser),
            pending_script: pause,
            assets,
            styles: Styles::new(),
            images: Images::default(),
            replaced: BTreeMap::new(),
            hidden: hidden_style(),
            boxes: None,
            built: None,
            laid: None,
            laid_key: None,
            viewport: Viewport::new(80, 24),
            geometry: std::cell::RefCell::new(None),
        };
        if !scripting {
            page.finish_parsing();
        }
        page
    }

    const fn dom(&self) -> &bmux_dom::Dom {
        &self.native.dom
    }

    /// Parse to the end without running scripts.
    fn finish_parsing(&mut self) {
        self.pending_script = None;
        if let Some(mut parser) = self.parser.take() {
            while parser.resume(&mut self.native.dom).is_some() {}
        }
    }

    fn id(&self, node: NodeId) -> Option<Id> {
        self.native.id(node)
    }

    /// Bring styles up to date for `viewport`.
    fn restyle(&mut self, viewport: Viewport) {
        self.finish_parsing();
        self.styles
            .update(&mut self.native.dom, &self.assets, viewport);
    }

    /// Natural sizes of replaced elements (loading images on first use).
    fn prepare_replaced(&mut self, cell: CellSize) {
        let mut replaced = BTreeMap::new();
        let (cw, ch) = (cell.width, cell.height);
        let ids: Vec<u64> = self.styles.nodes.keys().copied().collect();
        for bits in ids {
            let Some(id) = Id::from_bits(bits) else {
                continue;
            };
            let dom = &self.native.dom;
            let Some(tag) = dom.local_name(id) else {
                continue;
            };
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
                    let loaded = attr("src")
                        .filter(|src| !src.trim().is_empty())
                        .map(|src| self.images.get(&self.assets, &src).clone());
                    #[allow(clippy::cast_precision_loss)]
                    // Image sizes are far below f32 precision limits.
                    let natural = loaded
                        .as_ref()
                        .and_then(Loaded::size)
                        .map(|size| ReplacedContent::sized(size.width as f32, size.height as f32));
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
                        "hidden" => continue,
                        "checkbox" | "radio" => ReplacedContent::sized(3.0 * cw, ch),
                        "range" => ReplacedContent::sized(12.0 * cw, ch),
                        "submit" | "reset" | "button" => {
                            let label = crate::controls::display_text(&self.native, ext(id))
                                .map(|(text, _)| text)
                                .unwrap_or_default();
                            ReplacedContent::sized(text_cells(&label).max(1.0) * cw, ch)
                        }
                        _ => ReplacedContent::sized(number("size", 20.0).round() * cw, ch),
                    }
                }
                (true, "textarea") => ReplacedContent::sized(
                    number("cols", 20.0).round() * cw,
                    number("rows", 2.0).round() * ch,
                ),
                (true, "select") => {
                    let label = crate::controls::display_text(&self.native, ext(id))
                        .map(|(text, _)| text)
                        .unwrap_or_default();
                    ReplacedContent::sized(text_cells(&label).max(1.0) * cw, ch)
                }
                (true, "meter" | "progress") => ReplacedContent::sized(10.0 * cw, ch),
                _ => continue,
            };
            replaced.insert(bits, content);
        }
        self.replaced = replaced;
    }

    const fn version(&self) -> u64 {
        self.native.dom.version()
    }

    /// Lay out (when anything changed) for `viewport`.
    fn relayout(&mut self, viewport: Viewport) -> Result<LayoutSnapshot, HtmlError> {
        self.viewport = viewport;
        self.restyle(viewport);
        let cell = CellSize {
            width: f32::from(viewport.cell_px.width.max(1)),
            height: f32::from(viewport.cell_px.height.max(1)),
        };
        let key = (self.version(), self.styles.generation);
        if self.built != Some(key) || self.boxes.is_none() {
            self.prepare_replaced(cell);
            let source = source::Source {
                dom: &self.native.dom,
                styles: &self.styles,
                replaced: &self.replaced,
                hidden: &self.hidden,
                geometry: false,
            };
            self.boxes = Some(LayoutTree::new(&source));
            self.built = Some(key);
        }
        let Some(boxes) = self.boxes.as_mut() else {
            return Err(HtmlError::new(ErrorKind::Layout, "no box tree"));
        };
        let font = MonospaceFont::cells(cell.width, cell.height);
        let measurer = Measurer {
            inner: TextEngineMeasurer::new(&font),
        };
        let size = Size::new(
            AvailableSpace::Definite(f32::from(viewport.cols) * cell.width),
            AvailableSpace::Definite(f32::from(viewport.rows.max(1)) * cell.height),
        );
        let tree = boxes.layout(size, &measurer);
        let list = bmux_paint::build(
            &tree,
            &paint::PageSource {
                page: &self.native,
                styles: &self.styles,
                assets: &self.assets,
                images: &self.images,
            },
        );
        let painted = bmux_paint::cells::project(&list, &tree, cell);
        let mut snapshot = painted.snapshot;
        snapshot.viewport = Some(viewport);
        snapshot.title = self.title();
        let extent = |rect: &CellRect| (rect.right(), rect.bottom());
        let (cols, rows) = painted
            .rects
            .iter()
            .map(|(_, rect)| extent(rect))
            .chain(snapshot.runs.iter().map(|run| extent(&run.rect())))
            .chain(snapshot.islands.iter().map(|island| extent(&island.rect)))
            .chain(snapshot.boxes.iter().map(|item| extent(&item.rect)))
            .fold(
                (u32::from(viewport.cols), 0),
                |(cols, rows), (right, bottom)| (cols.max(right), rows.max(bottom)),
            );
        snapshot.cols = cols;
        snapshot.rows = rows;
        snapshot.focusables.sort_by_key(|focusable| {
            (
                focusable.tab_index <= 0,
                focusable.tab_index,
                focusable.rect.row,
                focusable.rect.col,
            )
        });
        index_bands(&mut snapshot, DEFAULT_BAND_ROWS);
        let document = self.native.dom.document();
        self.native.dom.clear_layout_dirty(document);
        self.laid = Some(Laid {
            tree,
            list,
            rects: painted.rects,
            islands: snapshot.islands.iter().map(|island| island.id).collect(),
            cell,
        });
        self.laid_key = Some((
            self.version(),
            self.styles.generation,
            self.images.completions,
            viewport,
        ));
        Ok(snapshot)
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

    /// Lay out again if the document changed since the latest layout.
    fn ensure_layout(&mut self) {
        if self.needs_layout() {
            let _ = self.relayout(self.viewport);
        }
    }

    /// Run `query` on the script geometry layout of the latest layout's state, laying it
    /// out first when the document changed.
    fn with_geometry<R>(&self, query: impl FnOnce(&FragmentTree) -> R) -> Option<R> {
        let (version, generation, images, viewport) = self.laid_key?;
        let key = (version, generation, images, viewport);
        let mut geometry = self.geometry.borrow_mut();
        if geometry.as_ref().is_none_or(|g| g.key != key) {
            let source = source::Source {
                dom: &self.native.dom,
                styles: &self.styles,
                replaced: &self.replaced,
                hidden: &self.hidden,
                geometry: true,
            };
            let mut boxes = LayoutTree::new(&source);
            // Proportional metrics: half-em advances and a one-em content area, scaled by
            // each font size, as a typical text face lays out.
            let font = MonospaceFont::default();
            let font = MonospaceFont {
                advance: 0.5,
                ..font
            };
            let measurer = Measurer {
                inner: TextEngineMeasurer::new(&font),
            };
            let cell = viewport.cell_px;
            let size = Size::new(
                AvailableSpace::Definite(f32::from(viewport.cols) * f32::from(cell.width)),
                AvailableSpace::Definite(f32::from(viewport.rows.max(1)) * f32::from(cell.height)),
            );
            let tree = boxes.layout(size, &measurer);
            *geometry = Some(Geometry { key, tree });
        }
        geometry.as_ref().map(|g| query(&g.tree))
    }

    /// A node's border box in CSS px from the script geometry layout.
    fn rect_px(&self, node: NodeId) -> Option<bmux_layout::geom::Rect> {
        let id = self.id(node)?;
        self.with_geometry(|tree| tree.bounding_client_rect(NodeKey(id.to_bits())))
            .flatten()
    }
}

/// A text measurer that skips bidi analysis for text with no right-to-left characters
/// (almost all text), which then lays out at the base level anyway.
struct Measurer<'f> {
    inner: TextEngineMeasurer<'f>,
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

impl TextMeasurer for Measurer<'_> {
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
}

impl StyleEngine for NativePage {
    fn computed_style(&mut self, node: NodeId) -> Option<ComputedStyle> {
        let id = self.id(node)?;
        self.restyle(self.viewport);
        self.styles
            .cascaded(id)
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

    fn computed_property(&mut self, node: NodeId, property: &str) -> Option<String> {
        let id = self.id(node)?;
        let property_lower = property.trim().to_ascii_lowercase();
        let used = if matches!(property_lower.as_str(), "width" | "height") {
            self.ensure_layout();
            let border_box = self.styles.cascaded(id).is_some_and(|style| {
                style.reset.box_sizing == bmux_css::properties::keywords::BoxSizing::BorderBox
            });
            self.with_geometry(|tree| {
                let index = *tree.fragments_of(NodeKey(id.to_bits())).first()?;
                let flat = tree.get(index)?;
                let rect = if border_box {
                    flat.rect
                } else {
                    flat.content_rect()
                };
                Some((rect.width, rect.height))
            })
            .flatten()
        } else {
            self.restyle(self.viewport);
            None
        };
        let style = self.styles.cascaded(id)?;
        style::serialize_property(style, property, used)
    }
}

impl LayoutEngine for NativePage {
    fn layout(&mut self, viewport: Viewport) -> Result<LayoutSnapshot, HtmlError> {
        self.relayout(viewport)
    }

    fn node_rect(&self, node: NodeId) -> Option<CellRect> {
        // An element's box, or the union of its text runs for inline elements.
        self.laid
            .as_ref()?
            .rects
            .iter()
            .filter(|(id, _)| *id == node)
            .map(|(_, rect)| *rect)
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
        let rect = self.rect_px(node)?;
        Some([
            f64::from(rect.x),
            f64::from(rect.y),
            f64::from(rect.width),
            f64::from(rect.height),
        ])
    }

    fn hit_test(&self, point: CellPoint) -> Option<NodeId> {
        let laid = self.laid.as_ref()?;
        #[allow(clippy::cast_precision_loss)]
        // Cell coordinates are far below f32 precision limits.
        let at = Point::new(
            (point.col as f32 + 0.5) * laid.cell.width,
            (point.row as f32 + 0.5) * laid.cell.height,
        );
        let hit = laid.tree.hit_test(at)?;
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

    fn needs_layout(&self) -> bool {
        self.parser.is_some()
            || self.native.dom.has_pending_invalidations()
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
    fn base_url(&self) -> &str {
        self.assets.base()
    }

    fn island_content(&self, island: IslandId) -> Result<IslandContent, HtmlError> {
        let missing = || HtmlError::new(ErrorKind::NotFound, format!("no island {island}"));
        if !self
            .laid
            .as_ref()
            .is_some_and(|laid| laid.islands.contains(&island))
        {
            return Err(missing());
        }
        let id = Id::from_bits(island.0)
            .filter(|&id| self.dom().is_alive(id))
            .ok_or_else(missing)?;
        let dom = self.dom();
        if dom.local_name(id) == Some("svg") {
            return Ok(IslandContent::Svg {
                source: crate::svg_markup::serialize(&self.native, ext(id)).into(),
            });
        }
        let src = dom.get_attribute(id, "src").ok_or_else(missing)?;
        match self.images.peek(&self.assets, &src) {
            Some(Loaded::Raster(image)) => Ok(IslandContent::Pixels(image.clone())),
            Some(Loaded::Svg(source, _)) => Ok(IslandContent::Svg {
                source: source.clone(),
            }),
            _ => Err(HtmlError::new(
                ErrorKind::Raster,
                format!("island {island} has no content"),
            )),
        }
    }

    fn tick(&mut self, _now: Duration) -> Dirty {
        if self.needs_layout() {
            Dirty::LAYOUT
        } else {
            Dirty::CLEAN
        }
    }

    fn replace_source(&mut self, source: &str) -> Result<(), HtmlError> {
        self.finish_parsing();
        reconcile::replace(&mut self.native.dom, source);
        Ok(())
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

    fn screenshot_islands(&self, scale: f32) -> Vec<(IslandId, PixelSize)> {
        let Some(laid) = self.laid.as_ref() else {
            return Vec::new();
        };
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        // Clamped to a positive pixel count first.
        let pixels = |px: f32| (px * scale).round().clamp(1.0, 16_384.0) as u32;
        laid.list
            .items
            .iter()
            .filter_map(|item| match item {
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
        let pixmap = bmux_paint::raster::rasterize(&laid.list, &options, &IslandMap(islands));
        let width = u32::try_from(pixmap.width).unwrap_or(u32::MAX);
        let height = u32::try_from(pixmap.height).unwrap_or(u32::MAX);
        Ok(RasterImage {
            size: PixelSize::new(width, height),
            rgba: pixmap.to_straight().into(),
        })
    }
}

/// Island pixels the document drew ahead of a screenshot.
struct IslandMap<'a>(&'a BTreeMap<IslandId, RasterImage>);

impl bmux_paint::raster::IslandPixels for IslandMap<'_> {
    fn pixels(&self, island: IslandId, _: u32, _: u32) -> Option<RasterImage> {
        self.0.get(&island).cloned()
    }
}
