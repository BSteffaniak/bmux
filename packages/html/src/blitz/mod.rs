//! The Blitz backend: html5ever parsing, the Stylo cascade, and Taffy layout,
//! measured on the terminal cell grid.
//!
//! * **Cell font.** Text is shaped with a synthetic font built from BMUX cell
//!   widths ([`cellfont`]), so every grapheme measures 0, 1, or 2 cells.
//! * **Forced metrics.** A user-agent stylesheet with `!important` forces font
//!   size and line height; user-agent `!important` beats page `!important`.
//!   Every font size occupies one row, so headings and emphasis become styling
//!   rather than glyph size. Every border edge takes one cell; edges the page
//!   draws thick become heavy lines (see `BlitzPage::normalize_lengths`).
//! * **Snapping.** Edges round to the nearest cell (see [`walk`]).
//! * **Threading.** Blitz documents are not `Send`; the facade hosts each page
//!   on its own worker thread.

mod cellfont;
mod net;
mod reconcile;
mod style;
mod walk;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use blitz_dom::{
    DocumentConfig, FontContext, LocalName, Namespace, NodeData, QualName, UserAgentStylesheet, ns,
};
use blitz_html::HtmlDocument;
use blitz_traits::shell::{ColorScheme, Viewport as BlitzViewport};

use crate::assets::AssetLoader;
use crate::models::{
    CellPixels, CellPoint, CellRect, ComputedStyle, Dirty, ErrorKind, HtmlError, IslandId,
    LayoutSnapshot, NodeId, PixelSize, RasterImage, Viewport,
};
use crate::seams::{Dom, IslandContent, LayoutEngine, NodeKind, Page, StyleEngine};
use crate::snapshot::{DEFAULT_BAND_ROWS, index_bands};

use self::net::PolicyNetProvider;
use self::walk::facade_id;

/// The user-agent stylesheet that puts layout on the cell grid.
fn cell_stylesheet(cell: CellPixels) -> String {
    let (width, height) = (cell.width, cell.height);
    format!(
        "*, *::before, *::after, *::marker {{
  font-family: {family} !important;
  font-size: {font}px !important;
  line-height: {height}px !important;
  letter-spacing: 0 !important;
  word-spacing: 0 !important;
  font-variant-ligatures: none !important;
  outline-width: 0 !important;
}}
/* Element borders are normalized to one cell after the cascade, which keeps
   the page's widths visible long enough to tell thick edges from thin ones;
   generated boxes take one cell directly. */
*::before, *::after, *::marker {{
  border-top-width: {height}px !important;
  border-bottom-width: {height}px !important;
  border-left-width: {width}px !important;
  border-right-width: {width}px !important;
}}
/* Unstyled text keeps the host's foreground: this sentinel stands for it
   (see `style::rgba`). */
:root {{ color: rgb(1, 2, 3); }}
/* Tables draw one grid: cells keep their own borders without spacing and
   drop the border shared with a previous cell or row. The table's own border
   takes no space; it is drawn on the cells' outer edges (see `walk`). */
table {{
  border-collapse: separate !important;
  border-spacing: 0 !important;
  border-top-width: 0 !important;
  border-right-width: 0 !important;
  border-bottom-width: 0 !important;
  border-left-width: 0 !important;
}}
table[border]:not([border=\"0\"]) {{ border-style: solid; }}
table[border]:not([border=\"0\"]) td, table[border]:not([border=\"0\"]) th {{
  border-style: solid;
}}
td + td, td + th, th + td, th + th {{ border-left-style: none !important; }}
tr + tr > td, tr + tr > th,
thead + tbody > tr:first-child > td, thead + tbody > tr:first-child > th,
tbody + tbody > tr:first-child > td, tbody + tbody > tr:first-child > th,
thead + tfoot > tr:first-child > td, thead + tfoot > tr:first-child > th,
tbody + tfoot > tr:first-child > td, tbody + tfoot > tr:first-child > th {{
  border-top-style: none !important;
}}
/* A closed <details> shows only its summary. The default sheet hides the
   other elements; bare text has no selector, so its anonymous lines take no
   height here and are not painted (see `walk`). */
details:not([open]) {{ line-height: 0 !important; }}
/* A rule is one line: its top edge. */
hr {{
  border-right-style: none;
  border-bottom-style: none;
  border-left-style: none;
}}
/* List types given as attributes (presentational hints the default sheet
   leaves out). */
ol[type=\"1\"], li[type=\"1\"] {{ list-style-type: decimal; }}
ol[type=\"a\" s], li[type=\"a\" s] {{ list-style-type: lower-alpha; }}
ol[type=\"A\" s], li[type=\"A\" s] {{ list-style-type: upper-alpha; }}
ol[type=\"i\" s], li[type=\"i\" s] {{ list-style-type: lower-roman; }}
ol[type=\"I\" s], li[type=\"I\" s] {{ list-style-type: upper-roman; }}
ul[type=\"disc\" i], li[type=\"disc\" i] {{ list-style-type: disc; }}
ul[type=\"circle\" i], li[type=\"circle\" i] {{ list-style-type: circle; }}
ul[type=\"square\" i], li[type=\"square\" i] {{ list-style-type: square; }}
/* A legend is as wide as its text, as in browsers (it interrupts the
   fieldset's top edge; see `walk`). */
legend {{ width: fit-content; max-width: 100%; }}
body {{ margin: 0; }}
img, svg, canvas, video {{ max-width: 100%; }}
/* Form controls paint their state as text (see `controls`): boxes and
   radios take three cells, selects show their choice in a box. */
input[type=checkbox i], input[type=radio i] {{
  box-sizing: content-box !important;
  width: {control}px !important;
  height: {height}px !important;
  padding: 0 !important;
  margin: 0 {width}px 0 0 !important;
  border-style: none !important;
}}
select {{
  display: inline-block !important;
  box-sizing: content-box !important;
  min-width: {select}px;
  height: {height}px !important;
  border-style: solid !important;
}}
select > * {{ display: none !important; }}
/* A range input paints its track and thumb as text (see `controls`). */
input[type=range i] {{
  box-sizing: content-box !important;
  width: {range}px;
  height: {height}px !important;
  padding: 0 !important;
  margin: 0 {width}px 0 0 !important;
  border-style: none !important;
}}
/* Controls the page leaves unstyled take the host's colors, like unstyled
   text, instead of a light browser look (same selectors as the default
   sheet, so these win by order). */
input,
textarea {{
  background-color: transparent;
  color: inherit;
}}
button,
input[type=\"submit\"],
input[type=\"reset\"],
input[type=\"button\"] {{
  background-color: transparent;
  color: inherit;
}}
select {{ background-color: transparent; color: inherit; }}
",
        family = cellfont::FAMILY,
        font = u32::from(width) * 2,
        control = u32::from(width) * 3,
        select = u32::from(width) * 12,
        range = u32::from(width) * 12,
    )
}

const BORDER_WIDTHS: [&str; 4] = [
    "border-top-width",
    "border-right-width",
    "border-bottom-width",
    "border-left-width",
];

fn blitz_viewport(viewport: Viewport) -> BlitzViewport {
    BlitzViewport::new(
        u32::from(viewport.cols) * u32::from(viewport.cell_px.width),
        u32::from(viewport.rows.max(1)) * u32::from(viewport.cell_px.height),
        1.0,
        match viewport.color_scheme {
            crate::models::ColorScheme::Light => ColorScheme::Light,
            crate::models::ColorScheme::Dark => ColorScheme::Dark,
        },
    )
}

fn not_found(node: NodeId) -> HtmlError {
    HtmlError::new(ErrorKind::NotFound, format!("no node {node}"))
}

fn qual(name: &str) -> QualName {
    QualName::new(None, ns!(html), LocalName::from(name.to_ascii_lowercase()))
}

/// An attribute name: lower case on HTML elements, as given on foreign (SVG,
/// `MathML`) elements, whose attribute names are case-sensitive.
fn attr_name(name: &str, html: bool) -> QualName {
    let local = if html {
        LocalName::from(name.to_ascii_lowercase())
    } else {
        LocalName::from(name)
    };
    QualName::new(None, Namespace::from(""), local)
}

/// A document in the Blitz backend.
pub struct BlitzPage {
    doc: HtmlDocument,
    assets: AssetLoader,
    net: Arc<PolicyNetProvider>,
    cell: CellPixels,
    cell_sheet: UserAgentStylesheet,
    rects: Vec<(NodeId, CellRect)>,
    islands: Vec<IslandId>,
    completions: u64,
    dirty: bool,
    /// Per element, each border edge normalized to one cell: the width set
    /// and whether the page drew the edge thick.
    border_weights: BTreeMap<blitz_dom::NodeId, [Option<EdgeWeight>; 4]>,
    /// Filled boxes thinner than half a row (dividers, bars), given one row
    /// and drawn as a line in their color: the height set and whether the
    /// line is heavy.
    bars: BTreeMap<blitz_dom::NodeId, EdgeWeight>,
    /// The document a new source is parsed into before it is reconciled with
    /// this one ([`Page::replace_source`]), kept between updates.
    scratch: Option<blitz_dom::BaseDocument>,
}

/// A border edge normalized to one cell.
#[derive(Debug, Clone, Copy, PartialEq)]
struct EdgeWeight {
    /// The width the normalization set, in pixels.
    set_px: f32,
    /// Whether the page's width was thick enough for a heavy line.
    heavy: bool,
}

/// Page border widths from this many pixels draw heavy lines (`thick` is
/// 5px, `medium` 3px).
const HEAVY_BORDER_PX: f32 = 4.0;

/// Bars from this many pixels thick draw heavy lines.
const HEAVY_BAR_PX: f32 = 3.0;

impl BlitzPage {
    /// Parse `source`.
    ///
    /// # Errors
    ///
    /// * The cell font cannot be registered.
    pub fn load(source: &str, assets: AssetLoader) -> Result<Self, HtmlError> {
        let mut font_ctx = FontContext::default();
        let registered = font_ctx
            .collection
            .register_fonts(cellfont::font().to_vec().into(), None);
        if registered.is_empty() {
            return Err(HtmlError::new(
                ErrorKind::Load,
                "the cell font did not register",
            ));
        }
        // Blitz shapes list markers (bullets, disclosure triangles) in a
        // dedicated "Bullet" family. Serving that family from the cell font
        // keeps markers measured in whole cells like all other text.
        font_ctx.collection.register_fonts(
            cellfont::font().to_vec().into(),
            Some(parley::fontique::FontInfoOverride {
                family_name: Some("Bullet"),
                ..Default::default()
            }),
        );
        let net = Arc::new(PolicyNetProvider::new(assets.clone()));
        let cell = CellPixels::DEFAULT;
        let cell_sheet = UserAgentStylesheet::parse(&cell_stylesheet(cell));
        let config = DocumentConfig {
            viewport: Some(blitz_viewport(Viewport::new(80, 24))),
            base_url: Some(assets.base().to_string()),
            ua_stylesheets: vec![UserAgentStylesheet::default_sheet(), cell_sheet.clone()],
            net_provider: Some(Arc::clone(&net) as _),
            font_ctx: Some(font_ctx),
            html_parser_provider: Some(Arc::new(blitz_html::HtmlProvider)),
            ..DocumentConfig::default()
        };
        let doc = HtmlDocument::from_html(source, config);
        Ok(Self {
            doc,
            assets,
            net,
            cell,
            cell_sheet,
            rects: Vec::new(),
            islands: Vec::new(),
            completions: 0,
            dirty: true,
            border_weights: BTreeMap::new(),
            bars: BTreeMap::new(),
            scratch: None,
        })
    }

    fn blitz(&self, node: NodeId) -> Option<blitz_dom::NodeId> {
        let id = blitz_dom::NodeId::from_u64(node.0);
        self.doc.get_node(id).map(|_| id)
    }

    /// Whether an element is in the HTML namespace (`None` when it is not an
    /// element).
    fn is_html(&self, node: NodeId) -> Option<bool> {
        let node = self.doc.get_node(self.blitz(node)?)?;
        node.element_data().map(|data| data.name.ns == ns!(html))
    }

    fn set_cell(&mut self, cell: CellPixels) {
        if cell == self.cell {
            return;
        }
        let sheet = UserAgentStylesheet::parse(&cell_stylesheet(cell));
        self.doc.remove_user_agent_stylesheet(&self.cell_sheet);
        self.doc.add_user_agent_stylesheet(sheet.clone());
        self.cell_sheet = sheet;
        self.cell = cell;
        self.dirty = true;
    }

    fn resolve(&mut self) {
        self.doc.resolve(0.0);
        if self.normalize_lengths() {
            self.doc.resolve(0.0);
        }
        self.completions = self.net.completions();
        self.dirty = false;
    }
}

/// Whole cells for an author length: horizontally any non-zero length is at
/// least one cell; vertically lengths round to the nearest row (half up). The
/// same length always maps to the same cells, wherever its box sits.
fn cells(px: f32, cell: f32, horizontal: bool) -> f32 {
    let cells = px.abs() / cell;
    let whole = if horizontal && cells > 0.0 && cells < 1.0 {
        1.0
    } else {
        (cells + 0.5).floor()
    };
    whole.copysign(px)
}

impl BlitzPage {
    /// Replace padding, margin, and gap lengths that are not whole cells with
    /// their cell-normalized values, so layout itself happens on the grid and
    /// identical boxes snap identically. Border edges become exactly one cell,
    /// remembering which the page drew thick (`border_weights`). The overrides live in each element's
    /// parsed inline declarations (its `style` attribute text is unchanged).
    /// Returns whether anything changed.
    fn normalize_lengths(&mut self) -> bool {
        let (width, height) = (f32::from(self.cell.width), f32::from(self.cell.height));
        let mut changes: Vec<(blitz_dom::NodeId, &'static str, f32)> = Vec::new();
        let mut stack = vec![self.doc.root_node().id];
        while let Some(id) = stack.pop() {
            let Some(node) = self.doc.get_node(id) else {
                continue;
            };
            stack.extend(node.children.iter().copied());
            if !matches!(node.data, NodeData::Element(_)) {
                continue;
            }
            let Some(styles) = node.primary_styles() else {
                continue;
            };
            for (property, px, horizontal) in style::author_lengths(&styles) {
                let cell = if horizontal { width } else { height };
                let normalized = cells(px, cell, horizontal) * cell;
                if (normalized - px).abs() > 0.01 {
                    changes.push((id, property, normalized));
                }
            }
            let widths = style::border_widths(&styles);
            let previous = self.border_weights.get(&id).copied().unwrap_or_default();
            let mut weights = [None; 4];
            for (index, px) in widths.into_iter().enumerate() {
                let Some(px) = px else {
                    continue;
                };
                let cell = if index % 2 == 0 { height } else { width };
                // A width this normalization set keeps its weight (the cell
                // size may have changed since); any other width is the page's.
                let heavy = match previous[index] {
                    Some(weight) if (weight.set_px - px).abs() <= 0.01 => weight.heavy,
                    _ => px >= HEAVY_BORDER_PX,
                };
                weights[index] = Some(EdgeWeight {
                    set_px: cell,
                    heavy,
                });
                if (cell - px).abs() > 0.01 {
                    changes.push((id, BORDER_WIDTHS[index], cell));
                }
            }
            if weights.iter().any(Option::is_some) {
                self.border_weights.insert(id, weights);
            } else {
                self.border_weights.remove(&id);
            }
            let bar = style::bar_height(&styles).and_then(|px| match self.bars.get(&id) {
                Some(bar) if (bar.set_px - px).abs() <= 0.01 => Some(EdgeWeight {
                    set_px: height,
                    heavy: bar.heavy,
                }),
                _ => (px < height / 2.0).then_some(EdgeWeight {
                    set_px: height,
                    heavy: px >= HEAVY_BAR_PX,
                }),
            });
            if let Some(bar) = bar {
                if (bar.set_px - style::bar_height(&styles).unwrap_or(0.0)).abs() > 0.01 {
                    changes.push((id, "height", bar.set_px));
                }
                self.bars.insert(id, bar);
            } else {
                self.bars.remove(&id);
            }
        }
        let any = !changes.is_empty();
        let mut mutator = self.doc.mutate();
        for (id, property, px) in changes {
            mutator.set_style_property(id, property, &format!("{px}px"));
        }
        drop(mutator);
        any
    }
}

impl Dom for BlitzPage {
    fn document(&self) -> NodeId {
        facade_id(self.doc.root_node().id)
    }

    fn parent(&self, node: NodeId) -> Option<NodeId> {
        let id = self.blitz(node)?;
        self.doc.get_node(id)?.parent.map(facade_id)
    }

    fn children(&self, node: NodeId) -> Vec<NodeId> {
        self.blitz(node)
            .and_then(|id| self.doc.get_node(id))
            .map(|node| node.children.iter().copied().map(facade_id).collect())
            .unwrap_or_default()
    }

    fn kind(&self, node: NodeId) -> Option<NodeKind> {
        let node = self.doc.get_node(self.blitz(node)?)?;
        Some(match node.data {
            NodeData::Document(_) => NodeKind::Document,
            NodeData::Element(_) => NodeKind::Element,
            NodeData::Text(_) => NodeKind::Text,
            NodeData::Comment { .. } => NodeKind::Comment,
            NodeData::AnonymousBlock(_) => NodeKind::Other,
        })
    }

    fn tag_name(&self, node: NodeId) -> Option<String> {
        let node = self.doc.get_node(self.blitz(node)?)?;
        node.element_data().map(|data| data.name.local.to_string())
    }

    fn attribute(&self, node: NodeId, name: &str) -> Option<String> {
        let html = self.is_html(node)?;
        let node = self.doc.get_node(self.blitz(node)?)?;
        node.attr(attr_name(name, html).local)
            .map(ToString::to_string)
    }

    fn attribute_names(&self, node: NodeId) -> Vec<String> {
        self.blitz(node)
            .and_then(|id| self.doc.get_node(id))
            .and_then(|node| node.attrs())
            .map(|attrs| {
                attrs
                    .iter()
                    .map(|attr| attr.name.local.to_string())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn text_content(&self, node: NodeId) -> String {
        self.blitz(node)
            .and_then(|id| self.doc.get_node(id))
            .map(blitz_dom::Node::text_content)
            .unwrap_or_default()
    }

    fn element_by_id(&self, id: &str) -> Option<NodeId> {
        self.doc.get_element_by_id(id).map(facade_id)
    }

    fn query_selector_all(&self, selector: &str) -> Result<Vec<NodeId>, HtmlError> {
        self.doc
            .query_selector_all(selector)
            .map(|ids| ids.into_iter().map(facade_id).collect())
            .map_err(|_| {
                HtmlError::new(
                    ErrorKind::NotFound,
                    format!("invalid selector {selector:?}"),
                )
            })
    }

    fn create_element(&mut self, tag: &str) -> NodeId {
        facade_id(self.doc.mutate().create_element(qual(tag), Vec::new()))
    }

    fn create_text(&mut self, text: &str) -> NodeId {
        facade_id(self.doc.mutate().create_text_node(text))
    }

    fn insert_before(
        &mut self,
        parent: NodeId,
        child: NodeId,
        before: Option<NodeId>,
    ) -> Result<(), HtmlError> {
        let parent_id = self.blitz(parent).ok_or_else(|| not_found(parent))?;
        let child_id = self.blitz(child).ok_or_else(|| not_found(child))?;
        let before_id = match before {
            Some(before) => {
                let id = self.blitz(before).ok_or_else(|| not_found(before))?;
                if self.doc.get_node(id).and_then(|node| node.parent) != Some(parent_id) {
                    return Err(HtmlError::new(
                        ErrorKind::NotFound,
                        format!("{before} is not a child of {parent}"),
                    ));
                }
                Some(id)
            }
            None => None,
        };
        let mut mutator = self.doc.mutate();
        if mutator.node_has_parent(child_id) {
            mutator.remove_node(child_id);
        }
        match before_id {
            Some(anchor) => mutator.insert_nodes_before(anchor, &[child_id]),
            None => mutator.append_children(parent_id, &[child_id]),
        }
        drop(mutator);
        self.dirty = true;
        Ok(())
    }

    fn remove(&mut self, node: NodeId) -> Result<(), HtmlError> {
        let id = self.blitz(node).ok_or_else(|| not_found(node))?;
        self.doc.mutate().remove_node(id);
        self.dirty = true;
        Ok(())
    }

    fn set_attribute(&mut self, node: NodeId, name: &str, value: &str) -> Result<(), HtmlError> {
        let id = self.blitz(node).ok_or_else(|| not_found(node))?;
        let html = self.is_html(node).ok_or_else(|| not_found(node))?;
        let qual = attr_name(name, html);
        if html && qual.local == blitz_dom::local_name!("checked") && value != "true" {
            // `checked` is a boolean attribute: present means checked, whatever
            // its value. Blitz reads the value as a bool to update the state
            // `:checked` matches, so the state is set with "true" and the
            // page's value restored after.
            self.doc.mutate().set_attribute(id, qual.clone(), "true");
            if let Some(element) = self
                .doc
                .get_node_mut(id)
                .and_then(|node| node.element_data_mut())
            {
                element.attrs.set(qual, value);
            }
        } else {
            self.doc.mutate().set_attribute(id, qual, value);
        }
        self.dirty = true;
        Ok(())
    }

    fn remove_attribute(&mut self, node: NodeId, name: &str) -> Result<(), HtmlError> {
        let id = self.blitz(node).ok_or_else(|| not_found(node))?;
        let html = self.is_html(node).ok_or_else(|| not_found(node))?;
        self.doc.mutate().clear_attribute(id, attr_name(name, html));
        self.dirty = true;
        Ok(())
    }

    fn set_text_content(&mut self, node: NodeId, text: &str) -> Result<(), HtmlError> {
        let id = self.blitz(node).ok_or_else(|| not_found(node))?;
        let element = self.tag_name(node).is_some();
        let mut mutator = self.doc.mutate();
        if element {
            mutator.remove_and_drop_all_children(id);
            let text_node = mutator.create_text_node(text);
            mutator.append_children(id, &[text_node]);
        } else {
            mutator.set_node_text(id, text);
        }
        drop(mutator);
        self.dirty = true;
        Ok(())
    }

    fn release(&mut self, node: NodeId) {
        let Some(id) = self.blitz(node) else {
            return;
        };
        let detached_root = self
            .doc
            .get_node(id)
            .is_some_and(|node| node.parent.is_none() && !node.flags.is_in_document());
        if detached_root && id != self.doc.root_node().id {
            self.doc.mutate().remove_and_drop_node(id);
        }
    }

    fn namespace(&self, node: NodeId) -> Option<String> {
        let node = self.doc.get_node(self.blitz(node)?)?;
        node.element_data().map(|data| data.name.ns.to_string())
    }

    fn create_element_ns(&mut self, namespace: &str, tag: &str) -> NodeId {
        if namespace.is_empty() || namespace == crate::seams::HTML_NAMESPACE {
            return self.create_element(tag);
        }
        let name = QualName::new(None, Namespace::from(namespace), LocalName::from(tag));
        facade_id(self.doc.mutate().create_element(name, Vec::new()))
    }

    fn create_comment(&mut self, text: &str) -> NodeId {
        facade_id(self.doc.mutate().create_comment_node(text))
    }

    fn set_inner_html(&mut self, node: NodeId, html: &str) -> Result<(), HtmlError> {
        let id = self.blitz(node).ok_or_else(|| not_found(node))?;
        if self.tag_name(node).is_none() {
            return Err(not_found(node));
        }
        self.doc.mutate().set_inner_html(id, html);
        self.dirty = true;
        Ok(())
    }

    fn is_connected(&self, node: NodeId) -> bool {
        self.blitz(node)
            .and_then(|id| self.doc.get_node(id))
            .is_some_and(|node| node.flags.is_in_document())
    }

    fn query_selector_all_in(
        &self,
        root: NodeId,
        selector: &str,
    ) -> Result<Vec<NodeId>, HtmlError> {
        let root = self.blitz(root).ok_or_else(|| not_found(root))?;
        self.doc
            .query_selector_all_in(root, selector)
            .map(|ids| {
                ids.into_iter()
                    .filter(|&id| id != root)
                    .map(facade_id)
                    .collect()
            })
            .map_err(|_| {
                HtmlError::new(
                    ErrorKind::NotFound,
                    format!("invalid selector {selector:?}"),
                )
            })
    }
}

impl StyleEngine for BlitzPage {
    fn computed_property(&mut self, node: NodeId, property: &str) -> Option<String> {
        if self.dirty {
            self.resolve();
        }
        let node = self.doc.get_node(self.blitz(node)?)?;
        let styles = node.primary_styles()?;
        style::serialize_property(&styles, property)
    }

    fn computed_style(&mut self, node: NodeId) -> Option<ComputedStyle> {
        if self.dirty {
            self.resolve();
        }
        let node = self.doc.get_node(self.blitz(node)?)?;
        node.primary_styles().map(|styles| style::computed(&styles))
    }

    fn set_style_property(
        &mut self,
        node: NodeId,
        property: &str,
        value: &str,
    ) -> Result<(), HtmlError> {
        let id = self.blitz(node).ok_or_else(|| not_found(node))?;
        self.doc.mutate().set_style_property(id, property, value);
        self.dirty = true;
        Ok(())
    }
}

impl LayoutEngine for BlitzPage {
    fn needs_layout(&self) -> bool {
        self.dirty
    }

    fn layout(&mut self, viewport: Viewport) -> Result<LayoutSnapshot, HtmlError> {
        self.set_cell(viewport.cell_px);
        self.doc.set_viewport(blitz_viewport(viewport));
        self.resolve();
        let cell_width = f32::from(self.cell.width);
        let cell_height = f32::from(self.cell.height);
        let page: &Self = self;
        let heavy = |id: blitz_dom::NodeId| {
            page.border_weights
                .get(&id)
                .map(|weights| weights.map(|weight| weight.is_some_and(|weight| weight.heavy)))
                .unwrap_or_default()
        };
        let bar = |id: blitz_dom::NodeId| page.bars.get(&id).map(|bar| bar.heavy);
        let walk = walk::Walk::new(
            &page.doc,
            page,
            &page.assets,
            &page.net,
            cell_width,
            cell_height,
        )
        .with_heavy_edges(&heavy)
        .with_bars(&bar)
        .run();
        let mut snapshot = walk.snapshot;
        snapshot.viewport = Some(viewport);
        snapshot.title = self
            .doc
            .query_selector("title")
            .ok()
            .flatten()
            .and_then(|id| self.doc.get_node(id))
            .map(|node| {
                node.text_content()
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .filter(|title| !title.is_empty());
        let extent = |rect: &CellRect| (rect.right(), rect.bottom());
        let (cols, rows) = walk
            .rects
            .iter()
            .map(|(_, rect)| extent(rect))
            .chain(snapshot.runs.iter().map(|run| extent(&run.rect())))
            .chain(snapshot.islands.iter().map(|island| extent(&island.rect)))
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
        self.rects = walk.rects;
        self.islands = snapshot.islands.iter().map(|island| island.id).collect();
        Ok(snapshot)
    }

    fn node_rect(&self, node: NodeId) -> Option<CellRect> {
        // An element's box, or the union of its text runs for inline elements.
        self.rects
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

    fn hit_test(&self, point: CellPoint) -> Option<NodeId> {
        self.rects
            .iter()
            .rev()
            .find(|(_, rect)| rect.contains(point))
            .map(|(node, _)| *node)
    }
}

impl Page for BlitzPage {
    fn base_url(&self) -> &str {
        self.assets.base()
    }

    /// Parse `source` into a scratch document (no network, no fonts) and
    /// reconcile this document with it (see [`reconcile`]).
    fn replace_source(&mut self, source: &str) -> Result<(), HtmlError> {
        let scratch = self.scratch.get_or_insert_with(|| {
            blitz_dom::BaseDocument::new(DocumentConfig {
                html_parser_provider: Some(Arc::new(blitz_html::HtmlProvider)),
                ..DocumentConfig::default()
            })
        });
        let scratch_root = scratch.root_node().id;
        {
            let mut mutator = scratch.mutate();
            mutator.remove_and_drop_all_children(scratch_root);
            blitz_html::DocumentHtmlParser::parse_into_mutator(&mut mutator, source);
        }
        let live_root = self.doc.root_node().id;
        let mut ops = Vec::new();
        reconcile::plan(&self.doc, live_root, scratch, scratch_root, &mut ops);
        if ops.is_empty() {
            return Ok(());
        }
        let mut dropped = Vec::new();
        for op in &ops {
            if let reconcile::Op::Replace(id, _) | reconcile::Op::Remove(id) = op {
                reconcile::subtree(&self.doc, *id, &mut dropped);
            }
        }
        let mut mutator = self.doc.mutate();
        reconcile::apply(&mut mutator, scratch, ops);
        drop(mutator);
        // Removed node ids are reused by later nodes: forget what was
        // recorded for them.
        for id in dropped {
            self.border_weights.remove(&id);
            self.bars.remove(&id);
        }
        self.dirty = true;
        Ok(())
    }

    fn island_content(&self, island: IslandId) -> Result<IslandContent, HtmlError> {
        let missing = || HtmlError::new(ErrorKind::NotFound, format!("no island {island}"));
        if !self.islands.contains(&island) {
            return Err(missing());
        }
        let id = blitz_dom::NodeId::from_u64(island.0);
        let node = self.doc.get_node(id).ok_or_else(missing)?;
        let data = node.element_data().ok_or_else(missing)?;
        match data.image_data() {
            Some(blitz_dom::node::ImageData::Raster(raster)) => {
                Ok(IslandContent::Pixels(RasterImage {
                    size: PixelSize::new(raster.width, raster.height),
                    rgba: raster.data.data().into(),
                }))
            }
            #[cfg(feature = "resvg")]
            Some(blitz_dom::node::ImageData::Svg(_)) => {
                if &*data.name.local == "svg" {
                    return Ok(IslandContent::Svg {
                        source: node.svg_source().into(),
                    });
                }
                let src = node
                    .attr(blitz_dom::local_name!("src"))
                    .ok_or_else(missing)?;
                let url = self.assets.resolve_href(src);
                if let Some(image) = self.net.decoded(&url) {
                    return Ok(IslandContent::Pixels(image));
                }
                let bytes = self.net.bytes(&url).ok_or_else(missing)?;
                Ok(IslandContent::Svg {
                    source: String::from_utf8_lossy(&bytes).into_owned().into(),
                })
            }
            _ => Err(HtmlError::new(
                ErrorKind::Raster,
                format!("island {island} has no content"),
            )),
        }
    }

    fn tick(&mut self, _now: Duration) -> Dirty {
        self.doc.handle_messages();
        if self.dirty || self.net.completions() != self.completions {
            Dirty::LAYOUT
        } else {
            Dirty::CLEAN
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assets::NoAssets;
    use crate::models::PagePolicy;

    const TEXT: &str = "<body><p>ASCII words, café, naïve, e\u{301}, 中文字符测试, 日本語のテキスト, \
        한국어, 👍🏽, 👨\u{200d}👩\u{200d}👧, 🇺🇸, ❤\u{fe0f}, ☺\u{fe0f}, 1\u{fe0f}\u{20e3}, \u{3000}, \u{ff21}\u{ff22}</p>\
        <div style=\"display:flex\"><span>中文</span><b>bold 👍🏽</b></div>\
        <table><tr><td>βeta</td><td>第二の値</td></tr></table></body>";

    /// Every shaped cluster advances exactly its BMUX display width in cells.
    fn mismatches(page: &BlitzPage) -> Vec<String> {
        let width = f32::from(page.cell.width);
        let mut found = Vec::new();
        let mut stack = vec![page.doc.root_node().id];
        while let Some(id) = stack.pop() {
            let Some(node) = page.doc.get_node(id) else {
                continue;
            };
            if let Some(tl) = node
                .element_data()
                .and_then(|data| data.inline_layout_data.as_deref())
            {
                for line in tl.layout.lines() {
                    for run in line.runs() {
                        for cluster in run.visual_clusters() {
                            let text = &tl.text[cluster.text_range()];
                            if text == "\n" || text == "\u{FFFC}" || cluster.is_space_or_nbsp() {
                                continue;
                            }
                            let cells = cluster.advance() / width;
                            #[allow(clippy::cast_precision_loss)]
                            let expected = bmux_cell_geometry::display_width(text) as f32;
                            if (cells - expected).abs() > 0.01 {
                                found.push(format!("{text:?}: {cells} cells, BMUX {expected}"));
                            }
                        }
                    }
                }
            }
            if let Some(children) = node.layout_children.borrow().as_ref() {
                stack.extend(children.iter().copied());
            }
        }
        found
    }

    #[test]
    fn shaped_widths_agree_with_bmux_cell_geometry() {
        let assets = AssetLoader::new(None, PagePolicy::default(), Arc::new(NoAssets)).unwrap();
        let mut page = BlitzPage::load(TEXT, assets).unwrap();
        for cols in [80, 40, 12] {
            let snapshot = page.layout(Viewport::new(cols, 24)).unwrap();
            assert!(snapshot.runs.len() > 10, "{}", snapshot.runs.len());
            assert_eq!(mismatches(&page), Vec::<String>::new(), "{cols} columns");
        }
    }

    #[test]
    fn cell_pixel_changes_keep_the_grid() {
        let assets = AssetLoader::new(None, PagePolicy::default(), Arc::new(NoAssets)).unwrap();
        let mut page = BlitzPage::load(TEXT, assets).unwrap();
        let small = page.layout(Viewport::new(40, 24)).unwrap();
        let large = page
            .layout(Viewport::new(40, 24).with_cell_px(CellPixels::new(10, 22)))
            .unwrap();
        assert_eq!(mismatches(&page), Vec::<String>::new());
        let text = |snapshot: &LayoutSnapshot| {
            snapshot
                .runs
                .iter()
                .map(|run| (run.origin, run.text.clone()))
                .collect::<Vec<_>>()
        };
        assert_eq!(text(&small), text(&large));
    }
}
