//! Styling for the native backend: a `bmux_css` [`Stylist`] over the page's stylesheets, the
//! cascade into a [`StyleMap`] driven by `bmux_dom` invalidations, presentational hints, the
//! cell-grid normalization of box lengths, and computed values serialized for scripts.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;

use bmux_css::media::{ColorScheme as CssColorScheme, Device};
use bmux_css::properties::keywords::BorderStyle;
use bmux_css::properties::values::{
    Content, ContentItem, Display, FontStyle, Image, ListStyleType, Size, TextDecorationLine,
    ZIndex,
};
use bmux_css::properties::{ComputedValues, InheritedValues, PropertyDeclarationBlock};
use bmux_css::selectors::{Element, ElementState, PseudoElement};
use bmux_css::stylesheet::{ImportResolver, Origin, ParseOptions, Stylesheet};
use bmux_css::stylist::{NoContainers, StyleMap, StyledElement, Stylist};
use bmux_css::values::color::AbsoluteColor;
use bmux_css::values::length::ComputedLengthPercentage;
use bmux_dom::{Dom as Arena, ElementRef, NodeId as Id};

use crate::assets::AssetLoader;
use crate::models::{CellPixels, ColorScheme};
use bmux_paint::style::HOST_FOREGROUND;

/// Page border widths from this many pixels draw heavy lines (`thick` is 5px, `medium` 3px).
const HEAVY_BORDER_PX: f32 = 4.0;

/// Bars from this many pixels thick draw heavy lines.
const HEAVY_BAR_PX: f32 = 3.0;

/// Key bits marking generated nodes in layout keys (the top of a `bmux_dom` id's generation
/// half, which real ids never reach).
pub const PSEUDO_SHIFT: u32 = 61;
/// The mask of the generated-node bits.
pub const GENERATED_MASK: u64 = 0b111 << PSEUDO_SHIFT;

/// A generated node: a pseudo-element of an element or its text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Generated {
    /// `::before`.
    Before,
    /// `::after`.
    After,
    /// `::marker`.
    Marker,
    /// The text of `::before`.
    BeforeText,
    /// The text of `::after`.
    AfterText,
    /// The text of `::marker`.
    MarkerText,
    /// The text a replaced form control would show, as a layout child (unused for now).
    ControlText,
}

impl Generated {
    const fn code(self) -> u64 {
        match self {
            Self::Before => 1,
            Self::After => 2,
            Self::Marker => 3,
            Self::BeforeText => 4,
            Self::AfterText => 5,
            Self::MarkerText => 6,
            Self::ControlText => 7,
        }
    }

    const fn from_code(code: u64) -> Option<Self> {
        Some(match code {
            1 => Self::Before,
            2 => Self::After,
            3 => Self::Marker,
            4 => Self::BeforeText,
            5 => Self::AfterText,
            6 => Self::MarkerText,
            7 => Self::ControlText,
            _ => return None,
        })
    }

    /// The text node of this pseudo-element.
    pub const fn text(self) -> Self {
        match self {
            Self::Before | Self::BeforeText => Self::BeforeText,
            Self::After | Self::AfterText => Self::AfterText,
            Self::Marker | Self::MarkerText => Self::MarkerText,
            Self::ControlText => Self::ControlText,
        }
    }

    /// Whether this is a text node.
    pub const fn is_text(self) -> bool {
        matches!(
            self,
            Self::BeforeText | Self::AfterText | Self::MarkerText | Self::ControlText
        )
    }
}

/// The layout key of a generated node of `element`.
pub const fn generated_key(element: Id, kind: Generated) -> u64 {
    element.to_bits() | (kind.code() << PSEUDO_SHIFT)
}

/// Split a layout key into its element and generated part.
pub const fn split_key(key: u64) -> (Option<Id>, Option<Generated>) {
    let generated = Generated::from_code((key & GENERATED_MASK) >> PSEUDO_SHIFT);
    (Id::from_bits(key & !GENERATED_MASK), generated)
}

/// The computed styles of one element prepared for layout and paint.
#[derive(Debug, Clone)]
pub struct NodeStyle {
    /// The cascaded style the entry was built from (the page's values; script geometry
    /// lays out with it).
    pub source: Arc<ComputedValues>,
    /// The style layout uses: lengths normalized to whole cells.
    pub layout: ComputedValues,
    /// Per border edge (top, right, bottom, left): whether the page drew it thick.
    pub heavy: [bool; 4],
    /// For a thin filled box given one row: whether its line is heavy.
    pub bar: Option<bool>,
    /// `::before`, when it generates a box.
    pub before: Option<ComputedValues>,
    /// `::after`, when it generates a box.
    pub after: Option<ComputedValues>,
    /// `::marker`, for list items with a marker.
    pub marker: Option<ComputedValues>,
}

/// The page's stylesheets, cascade and prepared styles.
pub struct Styles {
    stylist: Stylist,
    map: StyleMap,
    cell: Option<CellPixels>,
    cell_sheet: Option<Arc<Stylesheet>>,
    /// Author sheets in document order, with what they were built from.
    sheets: Vec<(u64, Arc<Stylesheet>)>,
    /// Parsed linked stylesheets by URL, with whether they depend on the viewport.
    linked: BTreeMap<String, Option<(Arc<Stylesheet>, bool)>>,
    /// The DOM version and adopted sheet generation the sheets were collected at.
    version: Option<(u64, u64)>,
    /// Parsed shadow tree sheets by text fingerprint.
    scoped_parsed: BTreeMap<u64, Arc<Stylesheet>>,
    /// The DOM version styles were last prepared at.
    prepared: Option<u64>,
    /// Whether any author sheet may depend on the viewport size (media or container
    /// queries, viewport units, imports).
    viewport_dependent: bool,
    /// Prepared styles by element id bits.
    pub nodes: BTreeMap<u64, NodeStyle>,
    /// Generated content text by layout key.
    pub generated: BTreeMap<u64, String>,
    /// Bumped whenever a prepared style changes.
    pub generation: u64,
    /// What changed since the box tree last took it ([`Styles::take_changes`]).
    changes: StyleChanges,
    /// Counters of the latest restyle.
    pub restyle_stats: bmux_css::stylist::RestyleStats,
}

/// Prepared-style changes for incremental relayout.
#[derive(Debug, Clone, Default)]
pub struct StyleChanges {
    /// Elements (id bits) whose prepared styles were replaced.
    pub restyled: Vec<u64>,
    /// Generated text keys whose text changed.
    pub texts: Vec<u64>,
    /// Elements gained or lost a prepared style, or generated content appeared or
    /// disappeared: the box tree's shape may differ.
    pub structural: bool,
}

impl std::fmt::Debug for Styles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Styles")
            .field("nodes", &self.nodes.len())
            .field("sheets", &self.sheets.len())
            .finish_non_exhaustive()
    }
}

/// Fetches `@import`ed stylesheets through the page's asset loader.
struct Imports<'a> {
    assets: &'a AssetLoader,
    base: String,
}

impl ImportResolver for Imports<'_> {
    fn resolve(&mut self, url: &str) -> Option<String> {
        let resolved = url::Url::parse(&self.base)
            .and_then(|base| base.join(url))
            .map_or_else(|_| self.assets.resolve_href(url), |url| url.to_string());
        let bytes = self.assets.fetch(&resolved).ok()?;
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }
}

fn device(viewport: crate::models::Viewport) -> Device {
    let cell = viewport.cell_px;
    let mut device = Device::with_viewport(
        f64::from(viewport.cols) * f64::from(cell.width),
        f64::from(viewport.rows.max(1)) * f64::from(cell.height),
    );
    device.prefers_color_scheme = match viewport.color_scheme {
        ColorScheme::Light => CssColorScheme::Light,
        ColorScheme::Dark => CssColorScheme::Dark,
    };
    device.default_font_size = f64::from(cell.width) * 2.0;
    device
}

fn fingerprint(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::hash::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

impl Styles {
    /// Styles for a page, before its first viewport.
    pub fn new() -> Self {
        Self {
            stylist: Stylist::new(device(crate::models::Viewport::new(80, 24))),
            map: StyleMap::new(),
            cell: None,
            cell_sheet: None,
            sheets: Vec::new(),
            linked: BTreeMap::new(),
            version: None,
            scoped_parsed: BTreeMap::new(),
            viewport_dependent: false,
            prepared: None,
            nodes: BTreeMap::new(),
            generated: BTreeMap::new(),
            generation: 0,
            changes: StyleChanges::default(),
            restyle_stats: bmux_css::stylist::RestyleStats::default(),
        }
    }

    /// Take the changes recorded since the last call.
    pub fn take_changes(&mut self) -> StyleChanges {
        std::mem::take(&mut self.changes)
    }

    /// The prepared style of an element.
    pub fn get(&self, element: Id) -> Option<&NodeStyle> {
        self.nodes.get(&element.to_bits())
    }

    /// The cascaded (not normalized) style of an element.
    pub fn cascaded(&self, element: Id) -> Option<&Arc<ComputedValues>> {
        self.map.primary(element.to_bits())
    }

    /// Bring styles up to date with the DOM and the viewport. Returns whether any prepared
    /// style changed.
    pub fn update(
        &mut self,
        dom: &mut Arena,
        adopted: (&BTreeMap<u64, Vec<String>>, u64),
        assets: &AssetLoader,
        viewport: crate::models::Viewport,
    ) -> bool {
        let mut sheets_changed = false;
        // A new viewport size or colour scheme only matters to sheets that query it.
        let device = device(viewport);
        let current = self.stylist.device();
        let size_only = (current.prefers_color_scheme == device.prefers_color_scheme)
            && (current.default_font_size - device.default_font_size).abs() < f64::EPSILON;
        if (!size_only || self.viewport_dependent) && self.stylist.set_device(device) {
            self.map.invalidate_all();
        }
        if self.cell != Some(viewport.cell_px) {
            self.cell = Some(viewport.cell_px);
            self.cell_sheet = Some(Arc::new(Stylesheet::parse(
                &crate::cell_sheet::cell_stylesheet(viewport.cell_px, None, false),
                Origin::UserAgent,
                &mut ParseOptions::default(),
            )));
            sheets_changed = true;
        }
        if self.version != Some((dom.version(), adopted.1)) {
            self.version = Some((dom.version(), adopted.1));
            sheets_changed |= self.collect_sheets(dom, assets);
            let scoped = self.collect_scoped(dom, adopted.0);
            if self.stylist.set_scoped_stylesheets(scoped) {
                self.map.invalidate_all();
            }
        }
        if sheets_changed {
            let mut all: Vec<Arc<Stylesheet>> = self.cell_sheet.iter().cloned().collect();
            all.extend(self.sheets.iter().map(|(_, sheet)| Arc::clone(sheet)));
            self.stylist.set_stylesheets(all);
            self.map.invalidate_all();
        }
        dom.flush_invalidations_into(&self.stylist, &mut self.map);
        let document = dom.document();
        let Some(root) = dom.document_element(document) else {
            let changed = !self.nodes.is_empty();
            self.changes.structural |= changed;
            self.nodes.clear();
            self.generated.clear();
            return changed;
        };
        let restyle = self.map.has_pending() || self.map.primary(root.to_bits()).is_none();
        if restyle && let Some(element) = Hinted::new(dom, root) {
            self.restyle_stats = self.stylist.restyle(&element, &mut self.map, &NoContainers);
        }
        dom.clear_style_dirty(document);
        // Nothing to prepare when neither the styles nor the DOM changed since last time.
        if !restyle && self.prepared == Some(dom.version()) {
            return false;
        }
        self.prepared = Some(dom.version());
        self.prepare(dom, root)
    }

    /// The stylesheets of every shadow tree: its `<style>` elements in tree order, then its
    /// adopted sheets.
    fn collect_scoped(
        &mut self,
        dom: &Arena,
        adopted: &BTreeMap<u64, Vec<String>>,
    ) -> BTreeMap<u64, Vec<Arc<Stylesheet>>> {
        let mut out = BTreeMap::new();
        let mut parsed = BTreeMap::new();
        let mut parse = |text: &str, cache: &BTreeMap<u64, Arc<Stylesheet>>| {
            let key = fingerprint(text);
            let sheet = cache.get(&key).cloned().unwrap_or_else(|| {
                Arc::new(Stylesheet::parse(
                    text,
                    Origin::Author,
                    &mut ParseOptions::default(),
                ))
            });
            parsed.insert(key, Arc::clone(&sheet));
            sheet
        };
        for node in dom.shadow_including_inclusive_descendants(dom.document()) {
            let Some(shadow) = dom.shadow_root(node) else {
                continue;
            };
            let mut sheets = Vec::new();
            for child in dom.descendants(shadow) {
                if dom.is_html_element(child, "style") {
                    let text = dom.descendant_text_content(child);
                    sheets.push(parse(&text, &self.scoped_parsed));
                }
            }
            for text in adopted.get(&shadow.to_bits()).into_iter().flatten() {
                sheets.push(parse(text, &self.scoped_parsed));
            }
            if !sheets.is_empty() {
                out.insert(shadow.to_bits(), sheets);
            }
        }
        self.scoped_parsed = parsed;
        out
    }

    /// Collect `<style>` and `<link rel=stylesheet>` sheets in document order. Returns whether
    /// they changed.
    fn collect_sheets(&mut self, dom: &Arena, assets: &AssetLoader) -> bool {
        let document = dom.document();
        let mut found: Vec<(u64, Arc<Stylesheet>)> = Vec::new();
        let mut dependent = false;
        let base = assets.base().to_string();
        for node in dom.descendants(document) {
            if !dom.node(node).is_element() || !dom.is_html_namespace(node) {
                continue;
            }
            match dom.local_name(node) {
                Some("style") => {
                    dependent |= dom.get_attribute(node, "media").is_some();
                    if !media_matches(dom, node, &self.stylist) {
                        continue;
                    }
                    let text = dom.descendant_text_content(node);
                    dependent |= viewport_dependent(&text);
                    // Identical text shares one parsed sheet (the stylist then keeps only the
                    // last copy's rules).
                    let key = fingerprint(&text);
                    if let Some((_, sheet)) =
                        found.iter().chain(&self.sheets).find(|(k, _)| *k == key)
                    {
                        let sheet = Arc::clone(sheet);
                        found.push((key, sheet));
                        continue;
                    }
                    let mut imports = Imports {
                        assets,
                        base: base.clone(),
                    };
                    let sheet = Stylesheet::parse(
                        &text,
                        Origin::Author,
                        &mut ParseOptions {
                            import_resolver: Some(&mut imports),
                        },
                    );
                    found.push((key, Arc::new(sheet)));
                }
                Some("link") => {
                    let rel = dom.get_attribute(node, "rel").unwrap_or_default();
                    if !rel
                        .split_ascii_whitespace()
                        .any(|token| token.eq_ignore_ascii_case("stylesheet"))
                        || rel
                            .split_ascii_whitespace()
                            .any(|token| token.eq_ignore_ascii_case("alternate"))
                        || dom.get_attribute(node, "disabled").is_some()
                    {
                        continue;
                    }
                    dependent |= dom.get_attribute(node, "media").is_some();
                    if !media_matches(dom, node, &self.stylist) {
                        continue;
                    }
                    let Some(href) = dom.get_attribute(node, "href") else {
                        continue;
                    };
                    let url = assets.resolve_href(&href);
                    let sheet = self
                        .linked
                        .entry(url.clone())
                        .or_insert_with(|| {
                            let bytes = assets.fetch(&url).ok()?;
                            let text = String::from_utf8_lossy(&bytes);
                            let mut imports = Imports {
                                assets,
                                base: url.clone(),
                            };
                            let sheet = Arc::new(Stylesheet::parse(
                                &text,
                                Origin::Author,
                                &mut ParseOptions {
                                    import_resolver: Some(&mut imports),
                                },
                            ));
                            Some((sheet, viewport_dependent(&text)))
                        })
                        .clone();
                    if let Some((sheet, depends)) = sheet {
                        dependent |= depends;
                        found.push((fingerprint(&url), sheet));
                    }
                }
                _ => {}
            }
        }
        let changed = found.len() != self.sheets.len()
            || found
                .iter()
                .zip(&self.sheets)
                .any(|(a, b)| a.0 != b.0 || !Arc::ptr_eq(&a.1, &b.1));
        self.sheets = found;
        self.viewport_dependent = dependent;
        changed
    }

    /// Rebuild the prepared styles of every rendered element whose cascaded style changed.
    fn prepare(&mut self, dom: &Arena, root: Id) -> bool {
        let Some(cell) = self.cell else {
            return false;
        };
        let mut changed = false;
        let mut seen: Vec<u64> = Vec::new();
        let mut cache = MetricsCache::new();
        let mut stack = vec![root];
        while let Some(element) = stack.pop() {
            let bits = element.to_bits();
            let Some(styles) = self.map.get(bits) else {
                continue;
            };
            seen.push(bits);
            let primary = Arc::clone(&styles.primary);
            let fresh = self
                .nodes
                .get(&bits)
                .is_none_or(|entry| !Arc::ptr_eq(&entry.source, &primary));
            if fresh {
                let body = dom.is_html_element(element, "body");
                let (layout, heavy, bar) = normalize(&primary, cell, body, &mut cache);
                let mut pseudo = |kind: &PseudoElement| {
                    styles
                        .pseudos
                        .get(kind)
                        .map(|s| normalize_pseudo(s, cell, &mut cache))
                };
                let before = pseudo(&PseudoElement::Before);
                let after = pseudo(&PseudoElement::After);
                let marker = if primary.reset.display.is_list_item() {
                    Some(
                        pseudo(&PseudoElement::Marker)
                            .unwrap_or_else(|| normalize_pseudo(&primary, cell, &mut cache)),
                    )
                } else {
                    None
                };
                if self.nodes.contains_key(&bits) {
                    self.changes.restyled.push(bits);
                } else {
                    self.changes.structural = true;
                }
                self.nodes.insert(
                    bits,
                    NodeStyle {
                        source: primary.clone(),
                        layout,
                        heavy,
                        bar,
                        before,
                        after,
                        marker,
                    },
                );
                changed = true;
            }
            // Generated content can depend on attributes and siblings: recompute it.
            changed |= self.generate(dom, element);
            if primary.reset.display.is_none() {
                continue;
            }
            let children: Vec<Id> = if dom.shadow_root(element).is_some() || dom.is_slot(element) {
                dom.flat_tree_children(element)
            } else {
                dom.children(element).collect()
            };
            for child in children.into_iter().rev() {
                if dom.node(child).is_element() {
                    stack.push(child);
                }
            }
        }
        if seen.len() != self.nodes.len() {
            seen.sort_unstable();
            self.nodes
                .retain(|bits, _| seen.binary_search(bits).is_ok());
            self.changes.structural = true;
            changed = true;
        }
        if changed {
            self.generation += 1;
        }
        changed
    }

    /// Generated content text for an element's pseudo-elements. Returns whether it changed.
    fn generate(&mut self, dom: &Arena, element: Id) -> bool {
        let Some(entry) = self.nodes.get(&element.to_bits()) else {
            return false;
        };
        let mut texts: Vec<(Generated, Option<String>)> = Vec::new();
        for (kind, style) in [
            (Generated::BeforeText, entry.before.as_ref()),
            (Generated::AfterText, entry.after.as_ref()),
        ] {
            texts.push((
                kind,
                style.and_then(|style| content_string(dom, element, &style.reset.content)),
            ));
        }
        let marker = entry
            .marker
            .as_ref()
            .and_then(|style| match &style.reset.content {
                Content::Items(..) => content_string(dom, element, &style.reset.content),
                Content::None => None,
                Content::Normal => marker_text(dom, element, &entry.layout),
            });
        texts.push((Generated::MarkerText, marker));
        let mut changed = false;
        for (kind, text) in texts {
            let key = generated_key(element, kind);
            match text {
                Some(text) => match self.generated.get(&key) {
                    Some(old) if *old == text => {}
                    old => {
                        // Empty text generates no box, so a change to or from it is
                        // structural.
                        if old.is_none_or(String::is_empty) || text.is_empty() {
                            self.changes.structural = true;
                        } else {
                            self.changes.texts.push(key);
                        }
                        self.generated.insert(key, text);
                        changed = true;
                    }
                },
                None => {
                    if self.generated.remove(&key).is_some() {
                        self.changes.structural = true;
                        changed = true;
                    }
                }
            }
        }
        changed
    }
}

/// Whether a stylesheet's text may depend on the viewport size: media or container queries,
/// viewport-relative units, or imports (whose text is not checked).
fn viewport_dependent(text: &str) -> bool {
    [
        "@media",
        "@container",
        "@import",
        "vw",
        "vh",
        "vmin",
        "vmax",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

/// Whether a `<style>` / `<link>`'s `media` attribute matches the device.
fn media_matches(dom: &Arena, node: Id, stylist: &Stylist) -> bool {
    dom.get_attribute(node, "media").is_none_or(|media| {
        bmux_css::media::MediaQueryList::parse_str(&media).matches(stylist.device())
    })
}

/// The text `content` generates for a pseudo-element of `element`.
fn content_string(dom: &Arena, element: Id, content: &Content) -> Option<String> {
    let Content::Items(items, _) = content else {
        return None;
    };
    let mut out = String::new();
    for item in items.iter() {
        match item {
            ContentItem::String(text) => out.push_str(text),
            ContentItem::Attr(name) => {
                if let Some(value) = dom.get_attribute(element, name) {
                    out.push_str(&value);
                }
            }
            ContentItem::OpenQuote => out.push('\u{201c}'),
            ContentItem::CloseQuote => out.push('\u{201d}'),
            ContentItem::Counter(name, style) | ContentItem::Counters(name, _, style) => {
                if &**name == "list-item" {
                    let ordinal = list_ordinal(dom, element).unwrap_or(1);
                    out.push_str(&format_ordinal(ordinal, style).unwrap_or_default());
                }
            }
            ContentItem::Url(_) | ContentItem::NoOpenQuote | ContentItem::NoCloseQuote => {}
        }
    }
    Some(out)
}

/// A list item's marker text from its `list-style-type`: bullets, or its ordinal (from the
/// list's `start` and `reversed` and the items' `value`) in a numeric counter style.
fn marker_text(dom: &Arena, item: Id, style: &ComputedValues) -> Option<String> {
    match &style.inherited.list_style_type {
        ListStyleType::None => None,
        ListStyleType::String(text) => Some(text.to_string()),
        ListStyleType::Named(name) => Some(match &**name {
            "disc" => "\u{2022} ".to_string(),
            "circle" => "\u{25e6} ".to_string(),
            "square" => "\u{25aa} ".to_string(),
            "disclosure-open" => "\u{25be} ".to_string(),
            "disclosure-closed" => "\u{25b8} ".to_string(),
            other => {
                let ordinal = list_ordinal(dom, item).unwrap_or(1);
                format!(
                    "{}. ",
                    format_ordinal(ordinal, other).unwrap_or_else(|| ordinal.to_string())
                )
            }
        }),
    }
}

/// A list item's ordinal among its parent's list-item children.
fn list_ordinal(dom: &Arena, item: Id) -> Option<i64> {
    let list = dom.parent(item)?;
    let ordered = dom.is_html_element(list, "ol");
    let reversed = ordered && dom.get_attribute(list, "reversed").is_some();
    let items: Vec<Id> = dom
        .element_children(list)
        .filter(|&child| dom.local_name(child) == Some("li") || child == item)
        .collect();
    let count = i64::try_from(items.len()).unwrap_or(i64::MAX);
    let mut next = ordered
        .then(|| dom.get_attribute(list, "start"))
        .flatten()
        .and_then(|start| start.trim().parse::<i64>().ok())
        .unwrap_or(if reversed { count } else { 1 });
    for candidate in items {
        let ordinal = dom
            .get_attribute(candidate, "value")
            .and_then(|value| value.trim().parse::<i64>().ok())
            .unwrap_or(next);
        if candidate == item {
            return Some(ordinal);
        }
        next = if reversed { ordinal - 1 } else { ordinal + 1 };
    }
    None
}

/// `ordinal` in a numeric counter style, or `None` for styles that are not numeric or
/// ordinals they cannot show.
pub fn format_ordinal(ordinal: i64, style: &str) -> Option<String> {
    const LATIN: [char; 26] = [
        'a', 'b', 'c', 'd', 'e', 'f', 'g', 'h', 'i', 'j', 'k', 'l', 'm', 'n', 'o', 'p', 'q', 'r',
        's', 't', 'u', 'v', 'w', 'x', 'y', 'z',
    ];
    const GREEK: [char; 24] = [
        'α', 'β', 'γ', 'δ', 'ε', 'ζ', 'η', 'θ', 'ι', 'κ', 'λ', 'μ', 'ν', 'ξ', 'ο', 'π', 'ρ', 'σ',
        'τ', 'υ', 'φ', 'χ', 'ψ', 'ω',
    ];
    let alphabetic = |letters: &[char]| -> Option<String> {
        let mut value = u64::try_from(ordinal).ok().filter(|value| *value > 0)?;
        let base = letters.len() as u64;
        let mut out = Vec::new();
        while value > 0 {
            value -= 1;
            out.push(letters[usize::try_from(value % base).ok()?]);
            value /= base;
        }
        Some(out.into_iter().rev().collect())
    };
    Some(match style {
        "decimal-leading-zero" if (0..10).contains(&ordinal) => format!("0{ordinal}"),
        "decimal" | "decimal-leading-zero" => ordinal.to_string(),
        "lower-alpha" | "lower-latin" => alphabetic(&LATIN)?,
        "upper-alpha" | "upper-latin" => alphabetic(&LATIN)?.to_uppercase(),
        "lower-greek" => alphabetic(&GREEK)?,
        "lower-roman" => roman(ordinal)?,
        "upper-roman" => roman(ordinal)?.to_uppercase(),
        _ => return None,
    })
}

fn roman(ordinal: i64) -> Option<String> {
    let mut value = u32::try_from(ordinal)
        .ok()
        .filter(|value| (1..4000).contains(value))?;
    let mut out = String::new();
    for (step, digits) in [
        (1000, "m"),
        (900, "cm"),
        (500, "d"),
        (400, "cd"),
        (100, "c"),
        (90, "xc"),
        (50, "l"),
        (40, "xl"),
        (10, "x"),
        (9, "ix"),
        (5, "v"),
        (4, "iv"),
        (1, "i"),
    ] {
        while value >= step {
            out.push_str(digits);
            value -= step;
        }
    }
    Some(out)
}

// ---------------------------------------------------------------------------------------
// Cell normalization

/// Whole cells for an author length: horizontally any non-zero length is at least one cell;
/// vertically lengths round to the nearest row (half up). The same length always maps to
/// the same cells, wherever its box sits.
fn cells(px: f32, cell: f32, horizontal: bool) -> f32 {
    let count = px.abs() / cell;
    let whole = if horizontal && count > 0.0 && count < 1.0 {
        1.0
    } else {
        (count + 0.5).floor()
    };
    whole.copysign(px)
}

fn snap_length(value: &mut ComputedLengthPercentage, cell: f32, horizontal: bool) {
    if let ComputedLengthPercentage::Length(px) = value {
        *px = cells(*px, cell, horizontal) * cell;
    }
}

/// The layout copy of a style: padding, margins and gaps in whole cells, visible border
/// edges exactly one cell (remembering which the page drew thick), and thin filled boxes
/// one row tall (drawn as lines).
/// Inherited structs normalized to cell font metrics, by the address of the cascaded struct
/// (which the entry keeps alive), so elements sharing inherited values share the result.
type MetricsCache = BTreeMap<usize, (Arc<InheritedValues>, Arc<InheritedValues>)>;

/// Every font takes one row and whole cells per grapheme (the text measurer's metrics are
/// fixed); the cascade keeps the page's own values.
fn cell_metrics(style: &mut ComputedValues, cell: CellPixels, cache: &mut MetricsCache) {
    let line_height =
        bmux_css::properties::values::ComputedLineHeight::Length(f32::from(cell.height));
    let current = &style.inherited;
    if current.line_height == line_height
        && current.letter_spacing == 0.0
        && current.word_spacing == 0.0
    {
        return;
    }
    let key = Arc::as_ptr(current) as usize;
    if let Some((_, normalized)) = cache.get(&key) {
        style.inherited = Arc::clone(normalized);
        return;
    }
    let source = Arc::clone(current);
    let inherited = Arc::make_mut(&mut style.inherited);
    inherited.line_height = line_height;
    inherited.letter_spacing = 0.0;
    inherited.word_spacing = 0.0;
    cache.insert(key, (source, Arc::clone(&style.inherited)));
}

/// A pseudo-element's layout style: cell font metrics.
fn normalize_pseudo(
    style: &ComputedValues,
    cell: CellPixels,
    cache: &mut MetricsCache,
) -> ComputedValues {
    let mut out = style.clone();
    cell_metrics(&mut out, cell, cache);
    // Generated boxes draw one-cell borders.
    let r = &out.reset;
    let edges = [
        (r.border_top_style, r.border_top_width, cell.height),
        (r.border_right_style, r.border_right_width, cell.width),
        (r.border_bottom_style, r.border_bottom_width, cell.height),
        (r.border_left_style, r.border_left_width, cell.width),
    ];
    if edges
        .iter()
        .any(|&(line, px, cell)| !line.is_none_or_hidden() && (px - f32::from(cell)).abs() > 0.001)
    {
        let reset = Arc::make_mut(&mut out.reset);
        for (line, px, cell) in [
            (
                reset.border_top_style,
                &mut reset.border_top_width,
                cell.height,
            ),
            (
                reset.border_right_style,
                &mut reset.border_right_width,
                cell.width,
            ),
            (
                reset.border_bottom_style,
                &mut reset.border_bottom_width,
                cell.height,
            ),
            (
                reset.border_left_style,
                &mut reset.border_left_width,
                cell.width,
            ),
        ] {
            if !line.is_none_or_hidden() {
                *px = f32::from(cell);
            }
        }
    }
    out
}

fn off_grid(value: &ComputedLengthPercentage, cell: f32, horizontal: bool) -> bool {
    matches!(value, ComputedLengthPercentage::Length(px)
        if cells(*px, cell, horizontal).mul_add(cell, -*px).abs() > 0.001)
}

fn margin_off_grid(
    value: &bmux_css::properties::values::ComputedLengthPercentageOrAuto,
    cell: f32,
    horizontal: bool,
    body: bool,
) -> bool {
    match value {
        bmux_css::properties::values::ComputedLengthPercentageOrAuto::LengthPercentage(v) => {
            off_grid(v, cell, horizontal) || (body && v.resolve(1.0) != 0.0)
        }
        bmux_css::properties::values::ComputedLengthPercentageOrAuto::Auto => body,
    }
}

fn gap_off_grid(
    value: &bmux_css::properties::values::Gap<ComputedLengthPercentage>,
    cell: f32,
    horizontal: bool,
) -> bool {
    matches!(value, bmux_css::properties::values::Gap::LengthPercentage(v)
        if off_grid(v, cell, horizontal))
}

/// Whether a style's box lengths are already whole cells (nothing to normalize).
fn on_grid(style: &ComputedValues, cell: CellPixels, body: bool) -> bool {
    let (w, h) = (f32::from(cell.width), f32::from(cell.height));
    let r = &style.reset;
    let border_ok = |line: BorderStyle, px: f32, cell: f32| {
        line.is_none_or_hidden() || px <= 0.0 || ((px - cell).abs() < 0.001 && px < HEAVY_BORDER_PX)
    };
    !off_grid(&r.padding_top, h, false)
        && !off_grid(&r.padding_bottom, h, false)
        && !off_grid(&r.padding_left, w, true)
        && !off_grid(&r.padding_right, w, true)
        && !margin_off_grid(&r.margin_top, h, false, body)
        && !margin_off_grid(&r.margin_bottom, h, false, body)
        && !margin_off_grid(&r.margin_left, w, true, body)
        && !margin_off_grid(&r.margin_right, w, true, body)
        && !gap_off_grid(&r.row_gap, h, false)
        && !gap_off_grid(&r.column_gap, w, true)
        && border_ok(r.border_top_style, r.border_top_width, h)
        && border_ok(r.border_right_style, r.border_right_width, w)
        && border_ok(r.border_bottom_style, r.border_bottom_width, h)
        && border_ok(r.border_left_style, r.border_left_width, w)
        && !matches!(&r.height, Size::LengthPercentage(ComputedLengthPercentage::Length(px))
            if *px > 0.0 && *px < h / 2.0)
}

fn normalize(
    style: &ComputedValues,
    cell: CellPixels,
    body: bool,
    cache: &mut MetricsCache,
) -> (ComputedValues, [bool; 4], Option<bool>) {
    let (width, height) = (f32::from(cell.width), f32::from(cell.height));
    let mut out = style.clone();
    cell_metrics(&mut out, cell, cache);
    if on_grid(style, cell, body) {
        return (out, [false; 4], None);
    }
    let reset = Arc::make_mut(&mut out.reset);
    if body {
        // The terminal is the page's margin.
        for margin in [
            &mut reset.margin_top,
            &mut reset.margin_right,
            &mut reset.margin_bottom,
            &mut reset.margin_left,
        ] {
            *margin = bmux_css::properties::values::ComputedLengthPercentageOrAuto::ZERO;
        }
    }
    snap_length(&mut reset.padding_top, height, false);
    snap_length(&mut reset.padding_bottom, height, false);
    snap_length(&mut reset.padding_left, width, true);
    snap_length(&mut reset.padding_right, width, true);
    for (margin, cell, horizontal) in [
        (&mut reset.margin_top, height, false),
        (&mut reset.margin_bottom, height, false),
        (&mut reset.margin_left, width, true),
        (&mut reset.margin_right, width, true),
    ] {
        if let bmux_css::properties::values::ComputedLengthPercentageOrAuto::LengthPercentage(
            value,
        ) = margin
        {
            snap_length(value, cell, horizontal);
        }
    }
    if let bmux_css::properties::values::Gap::LengthPercentage(value) = &mut reset.row_gap {
        snap_length(value, height, false);
    }
    if let bmux_css::properties::values::Gap::LengthPercentage(value) = &mut reset.column_gap {
        snap_length(value, width, true);
    }
    let mut heavy = [false; 4];
    let edges = [
        (reset.border_top_style, &mut reset.border_top_width, height),
        (
            reset.border_right_style,
            &mut reset.border_right_width,
            width,
        ),
        (
            reset.border_bottom_style,
            &mut reset.border_bottom_width,
            height,
        ),
        (reset.border_left_style, &mut reset.border_left_width, width),
    ];
    let mut any_border = false;
    for (index, (line, px, cell)) in edges.into_iter().enumerate() {
        if line.is_none_or_hidden() || *px <= 0.0 {
            continue;
        }
        any_border = true;
        heavy[index] = *px >= HEAVY_BORDER_PX;
        *px = cell;
    }
    let background = !style
        .resolve_color(&style.reset.background_color)
        .alpha_value()
        .eq(&0.0)
        || matches!(
            style.reset.background_image.last(),
            Some(Image::Gradient(_))
        );
    let mut bar = None;
    if background
        && !any_border
        && let Size::LengthPercentage(ComputedLengthPercentage::Length(px)) = &mut reset.height
        && *px > 0.0
        && *px < height / 2.0
    {
        bar = Some(*px >= HEAVY_BAR_PX);
        *px = height;
    }
    (out, heavy, bar)
}

// ---------------------------------------------------------------------------------------
// Presentational hints

/// An element as the stylist sees it: `bmux_dom`'s element plus HTML presentational hints.
#[derive(Debug, Clone, Copy)]
pub struct Hinted<'a> {
    el: ElementRef<'a>,
    dom: &'a Arena,
    id: Id,
    /// A shadow host seen from inside its shadow tree.
    featureless: bool,
}

impl PartialEq for Hinted<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl<'a> Hinted<'a> {
    /// The element `id`, if it is one.
    pub fn new(dom: &'a Arena, id: Id) -> Option<Self> {
        dom.element_ref(id).map(|el| Self {
            el,
            dom,
            id,
            featureless: false,
        })
    }

    fn wrap(&self, el: Option<ElementRef<'a>>) -> Option<Self> {
        let el = el?;
        Some(Self {
            el,
            dom: self.dom,
            id: el.id(),
            featureless: false,
        })
    }

    fn element(&self, id: Option<Id>) -> Option<Self> {
        Self::new(self.dom, id?)
    }

    /// The shadow root this element's tree is rooted at, if any.
    fn containing_shadow_root(&self) -> Option<Id> {
        let root = self.dom.root(self.id);
        self.dom.shadow_host(root).map(|_| root)
    }

    fn attr(&self, name: &str) -> Option<String> {
        self.dom.get_attribute(self.id, name)
    }

    /// The presentational hints of the element as CSS declarations.
    #[allow(clippy::too_many_lines)]
    // One table of the HTML Standard's presentational hints, element by element.
    fn hint_css(&self) -> String {
        let mut css = String::new();
        let tag = self.dom.local_name(self.id).unwrap_or("");
        let svg_root = tag == "svg"
            && self
                .dom
                .parent(self.id)
                .is_none_or(|parent| self.dom.local_name(parent) != Some("svg"));
        if !self.dom.is_html_namespace(self.id) && !svg_root {
            return css;
        }
        let dimension = |value: &str| -> Option<String> {
            let value = value.trim();
            if let Some(percent) = value.strip_suffix('%') {
                return percent
                    .trim()
                    .parse::<f32>()
                    .ok()
                    .filter(|v| *v >= 0.0)
                    .map(|v| format!("{v}%"));
            }
            let digits: String = value
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '.')
                .collect();
            digits
                .parse::<f32>()
                .ok()
                .filter(|v| *v >= 0.0)
                .map(|v| format!("{v}px"))
        };
        if matches!(
            tag,
            "img"
                | "video"
                | "iframe"
                | "embed"
                | "object"
                | "table"
                | "td"
                | "th"
                | "col"
                | "hr"
                | "input"
                | "svg"
        ) {
            if let Some(width) = self.attr("width").as_deref().and_then(dimension) {
                let _ = write!(css, "width:{width};");
            }
            if tag != "hr"
                && let Some(height) = self.attr("height").as_deref().and_then(dimension)
            {
                let _ = write!(css, "height:{height};");
            }
        }
        if matches!(
            tag,
            "body" | "table" | "tr" | "td" | "th" | "thead" | "tbody" | "tfoot"
        ) && let Some(color) = self.attr("bgcolor")
        {
            let _ = write!(css, "background-color:{};", color.trim());
        }
        if tag == "font" {
            if let Some(color) = self.attr("color") {
                let _ = write!(css, "color:{};", color.trim());
            }
            if let Some(face) = self.attr("face") {
                let _ = write!(css, "font-family:{};", face.trim());
            }
        }
        if tag == "body"
            && let Some(color) = self.attr("text")
        {
            let _ = write!(css, "color:{};", color.trim());
        }
        if matches!(
            tag,
            "div"
                | "p"
                | "h1"
                | "h2"
                | "h3"
                | "h4"
                | "h5"
                | "h6"
                | "td"
                | "th"
                | "tr"
                | "thead"
                | "tbody"
                | "tfoot"
                | "caption"
                | "legend"
        ) && let Some(align) = self.attr("align")
        {
            let align = align.trim().to_ascii_lowercase();
            if matches!(align.as_str(), "left" | "right" | "center" | "justify") {
                let _ = write!(css, "text-align:{align};");
            }
        }
        if matches!(tag, "td" | "th" | "tr" | "thead" | "tbody" | "tfoot")
            && let Some(valign) = self.attr("valign")
        {
            let valign = valign.trim().to_ascii_lowercase();
            if matches!(valign.as_str(), "top" | "middle" | "bottom" | "baseline") {
                let _ = write!(css, "vertical-align:{valign};");
            }
        }
        if matches!(tag, "td" | "th") && self.attr("nowrap").is_some() {
            css.push_str("white-space:nowrap;");
        }
        if matches!(tag, "td" | "th")
            && let Some(table) = self
                .dom
                .ancestors(self.id)
                .find(|&a| self.dom.is_html_element(a, "table"))
            && let Some(padding) = self
                .dom
                .get_attribute(table, "cellpadding")
                .as_deref()
                .and_then(dimension)
        {
            let _ = write!(css, "padding:{padding};");
        }
        if tag == "table" {
            if let Some(spacing) = self.attr("cellspacing").as_deref().and_then(dimension) {
                let _ = write!(css, "border-spacing:{spacing};");
            }
            if let Some(border) = self.attr("border") {
                let width = border.trim().parse::<f32>().unwrap_or(1.0);
                if width > 0.0 {
                    let _ = write!(css, "border-width:{width}px;");
                }
            }
            if self
                .attr("align")
                .is_some_and(|a| a.trim().eq_ignore_ascii_case("center"))
            {
                css.push_str("margin-left:auto;margin-right:auto;");
            }
        }
        if matches!(tag, "img" | "object")
            && let Some(border) = self.attr("border")
            && let Ok(width) = border.trim().parse::<f32>()
        {
            let _ = write!(css, "border:{width}px solid;");
        }
        if matches!(tag, "ol" | "ul" | "li")
            && let Some(kind) = self.attr("type")
        {
            let style = match kind.trim() {
                "1" => Some("decimal"),
                "a" => Some("lower-alpha"),
                "A" => Some("upper-alpha"),
                "i" => Some("lower-roman"),
                "I" => Some("upper-roman"),
                other => match other.to_ascii_lowercase().as_str() {
                    "disc" => Some("disc"),
                    "circle" => Some("circle"),
                    "square" => Some("square"),
                    _ => None,
                },
            };
            if let Some(style) = style {
                let _ = write!(css, "list-style-type:{style};");
            }
        }
        css
    }
}

impl Element for Hinted<'_> {
    fn parent_element(&self) -> Option<Self> {
        if self.featureless {
            return None;
        }
        // Top-level elements of a shadow tree see its host (featureless) as their parent.
        self.wrap(self.el.parent_element()).or_else(|| {
            let parent = self.dom.parent(self.id)?;
            let host = self.dom.shadow_host(parent)?;
            self.element(Some(host))
                .map(|host| host.with_featureless(true))
        })
    }

    fn prev_sibling_element(&self) -> Option<Self> {
        if self.featureless {
            return None;
        }
        self.wrap(self.el.prev_sibling_element())
    }

    fn next_sibling_element(&self) -> Option<Self> {
        if self.featureless {
            return None;
        }
        self.wrap(self.el.next_sibling_element())
    }

    fn first_child_element(&self) -> Option<Self> {
        if self.featureless {
            return None;
        }
        self.wrap(self.el.first_child_element())
    }

    fn is_featureless(&self) -> bool {
        self.featureless
    }

    fn with_featureless(&self, featureless: bool) -> Self {
        Self {
            featureless,
            ..*self
        }
    }

    fn assigned_slot(&self) -> Option<Self> {
        self.element(self.dom.assigned_slot_of(self.id))
    }

    fn containing_shadow_host(&self) -> Option<Self> {
        let root = self.containing_shadow_root()?;
        self.element(self.dom.shadow_host(root))
    }

    fn has_part(&self, name: &str) -> bool {
        self.el
            .attribute(Some(""), "part")
            .is_some_and(|parts| parts.split_ascii_whitespace().any(|part| part == name))
    }

    fn local_name(&self) -> &str {
        self.el.local_name()
    }

    fn namespace(&self) -> &str {
        self.el.namespace()
    }

    fn id(&self) -> Option<&str> {
        Element::id(&self.el)
    }

    fn has_class(&self, class: &str, case_sensitive: bool) -> bool {
        self.el.has_class(class, case_sensitive)
    }

    fn for_each_class(&self, f: &mut dyn FnMut(&str)) {
        self.el.for_each_class(f);
    }

    fn attribute(&self, namespace: Option<&str>, local_name: &str) -> Option<&str> {
        self.el.attribute(namespace, local_name)
    }

    fn state(&self) -> ElementState {
        self.el.state()
    }

    fn is_html_element_in_html_document(&self) -> bool {
        self.el.is_html_element_in_html_document()
    }

    fn is_empty(&self) -> bool {
        Element::is_empty(&self.el)
    }

    fn is_root(&self) -> bool {
        self.el.is_root()
    }

    fn is_link(&self) -> bool {
        self.el.is_link()
    }

    fn lang(&self) -> Option<String> {
        self.el.lang()
    }

    fn direction(&self) -> bmux_css::selectors::Direction {
        self.el.direction()
    }
}

impl StyledElement for Hinted<'_> {
    fn opaque_id(&self) -> u64 {
        self.el.opaque_id()
    }

    fn style_children(&self, out: &mut Vec<Self>) {
        // The flat tree: a host's shadow tree, a slot's assigned (or fallback) elements.
        if self.dom.shadow_root(self.id).is_some() || self.dom.is_slot(self.id) {
            for child in self.dom.flat_tree_children(self.id) {
                if let Some(child) = self.element(Some(child)) {
                    out.push(child);
                }
            }
            return;
        }
        let mut child = self.first_child_element();
        while let Some(current) = child {
            child = current.next_sibling_element();
            out.push(current);
        }
    }

    fn shadow_scope(&self) -> Option<u64> {
        self.containing_shadow_root().map(Id::to_bits)
    }

    fn own_shadow_scope(&self) -> Option<u64> {
        self.dom.shadow_root(self.id).map(Id::to_bits)
    }

    fn style_attribute(&self) -> Option<Arc<PropertyDeclarationBlock>> {
        self.el.style_attribute()
    }

    fn presentational_hints(&self) -> Option<Arc<PropertyDeclarationBlock>> {
        let css = self.hint_css();
        (!css.is_empty()).then(|| Arc::new(PropertyDeclarationBlock::parse_style_attribute(&css)))
    }
}

// ---------------------------------------------------------------------------------------
// Facade mapping

/// A computed colour as CSS. The host-foreground sentinel the cell stylesheet gives unstyled
/// text is a paint signal, not a CSS value: it serializes as the initial `CanvasText`.
fn color_css(color: &AbsoluteColor) -> String {
    let [r, g, b, a] = color.to_rgba8();
    if [r, g, b] == HOST_FOREGROUND {
        return if a == u8::MAX {
            "rgb(0, 0, 0)".into()
        } else {
            AbsoluteColor::from_rgba8(0, 0, 0, f64::from(a) / 255.0).to_css()
        };
    }
    color.to_css()
}

fn px(value: f32) -> String {
    if (value - value.round()).abs() < 0.0005 {
        format!("{}px", value.round())
    } else {
        format!("{}px", (value * 1000.0).round() / 1000.0)
    }
}

fn length_percentage(value: &ComputedLengthPercentage) -> String {
    match value {
        ComputedLengthPercentage::Length(v) => px(*v),
        ComputedLengthPercentage::Percentage(p) => format!("{}%", p * 100.0),
        ComputedLengthPercentage::Calc(_) => px(value.resolve(0.0)),
    }
}

fn display(value: Display) -> String {
    use bmux_css::properties::values::{DisplayInside, DisplayOutside};
    match value {
        Display::None => "none".into(),
        Display::Contents => "contents".into(),
        Display::Normal {
            outside,
            inside,
            list_item,
        } => {
            let base = match (outside, inside) {
                (DisplayOutside::Inline, DisplayInside::Flow) => "inline",
                (DisplayOutside::Block, DisplayInside::FlowRoot) => "flow-root",
                (DisplayOutside::Inline, DisplayInside::FlowRoot) => "inline-block",
                (DisplayOutside::Block, DisplayInside::Flex) => "flex",
                (DisplayOutside::Inline, DisplayInside::Flex) => "inline-flex",
                (DisplayOutside::Block, DisplayInside::Grid) => "grid",
                (DisplayOutside::Inline, DisplayInside::Grid) => "inline-grid",
                (DisplayOutside::Block, DisplayInside::Table) => "table",
                (DisplayOutside::Inline, DisplayInside::Table) => "inline-table",
                // Block flow and anything else (ruby, math) reads as a block.
                _ => "block",
            };
            if list_item {
                if base == "block" {
                    "list-item".into()
                } else {
                    format!("{base} list-item")
                }
            } else {
                base.into()
            }
        }
        Display::Internal(internal) => {
            use bmux_css::properties::values::DisplayInternal;
            match internal {
                DisplayInternal::TableRowGroup => "table-row-group",
                DisplayInternal::TableHeaderGroup => "table-header-group",
                DisplayInternal::TableFooterGroup => "table-footer-group",
                DisplayInternal::TableRow => "table-row",
                DisplayInternal::TableCell => "table-cell",
                DisplayInternal::TableColumnGroup => "table-column-group",
                DisplayInternal::TableColumn => "table-column",
                DisplayInternal::TableCaption => "table-caption",
                _ => "inline",
            }
            .into()
        }
    }
}

/// The computed value of a property serialized as CSS, for `getComputedStyle`. `used`
/// supplies used sizes (`width`, `height`) from layout when known.
#[allow(clippy::too_many_lines)]
// One match over the supported properties.
pub fn serialize_property(
    style: &ComputedValues,
    property: &str,
    used: Option<(f32, f32)>,
) -> Option<String> {
    let r = &style.reset;
    let i = &style.inherited;
    let property = property.trim().to_ascii_lowercase();
    if let Some(name) = property.strip_prefix("--") {
        return style.custom_property(&format!("--{name}"));
    }
    Some(match property.as_str() {
        "display" => display(r.display),
        "position" => r.position.as_str().into(),
        "float" => r.float.as_str().into(),
        "clear" => r.clear.as_str().into(),
        "visibility" => i.visibility.as_str().into(),
        "color" => color_css(&i.color),
        "background-color" => color_css(&style.resolve_color(&r.background_color)),
        "border-top-color" => color_css(&style.resolve_color(&r.border_top_color)),
        "border-right-color" => color_css(&style.resolve_color(&r.border_right_color)),
        "border-bottom-color" => color_css(&style.resolve_color(&r.border_bottom_color)),
        "border-left-color" => color_css(&style.resolve_color(&r.border_left_color)),
        "border-top-style" => r.border_top_style.as_str().into(),
        "border-right-style" => r.border_right_style.as_str().into(),
        "border-bottom-style" => r.border_bottom_style.as_str().into(),
        "border-left-style" => r.border_left_style.as_str().into(),
        "border-top-width" => px(r.border_top_width),
        "border-right-width" => px(r.border_right_width),
        "border-bottom-width" => px(r.border_bottom_width),
        "border-left-width" => px(r.border_left_width),
        "opacity" => format!("{}", r.opacity),
        "z-index" => match r.z_index {
            ZIndex::Auto => "auto".into(),
            ZIndex::Integer(z) => z.to_string(),
        },
        "overflow-x" => r.overflow_x.as_str().into(),
        "overflow-y" => r.overflow_y.as_str().into(),
        "overflow" => {
            if r.overflow_x == r.overflow_y {
                r.overflow_x.as_str().into()
            } else {
                format!("{} {}", r.overflow_x.as_str(), r.overflow_y.as_str())
            }
        }
        "box-sizing" => r.box_sizing.as_str().into(),
        "font-size" => px(i.font_size),
        "font-weight" => format!("{}", i.font_weight),
        "font-style" => match i.font_style {
            FontStyle::Normal => "normal".into(),
            FontStyle::Italic => "italic".into(),
            FontStyle::Oblique(_) => "oblique".into(),
        },
        "line-height" => px(style.line_height_px()),
        "text-align" => i.text_align.as_str().into(),
        "white-space-collapse" => i.white_space_collapse.as_str().into(),
        "direction" => i.direction.as_str().into(),
        "list-style-position" => i.list_style_position.as_str().into(),
        "text-decoration-line" => {
            let d = r.text_decoration_line;
            let mut parts = Vec::new();
            if d.0 & TextDecorationLine::UNDERLINE.0 != 0 {
                parts.push("underline");
            }
            if d.0 & TextDecorationLine::OVERLINE.0 != 0 {
                parts.push("overline");
            }
            if d.0 & TextDecorationLine::LINE_THROUGH.0 != 0 {
                parts.push("line-through");
            }
            if parts.is_empty() {
                "none".into()
            } else {
                parts.join(" ")
            }
        }
        "padding-top" => length_percentage(&r.padding_top),
        "padding-right" => length_percentage(&r.padding_right),
        "padding-bottom" => length_percentage(&r.padding_bottom),
        "padding-left" => length_percentage(&r.padding_left),
        "margin-top" | "margin-right" | "margin-bottom" | "margin-left" => {
            use bmux_css::properties::values::ComputedLengthPercentageOrAuto as Lpa;
            let value = match property.as_str() {
                "margin-top" => &r.margin_top,
                "margin-right" => &r.margin_right,
                "margin-bottom" => &r.margin_bottom,
                _ => &r.margin_left,
            };
            match value {
                Lpa::Auto => "auto".into(),
                Lpa::LengthPercentage(value) => length_percentage(value),
            }
        }
        "width" | "height" => {
            let size = if property == "width" {
                &r.width
            } else {
                &r.height
            };
            match (used, size) {
                (Some((w, h)), _) => px(if property == "width" { w } else { h }),
                (None, Size::LengthPercentage(value)) => length_percentage(value),
                (None, _) => "auto".into(),
            }
        }
        _ => return None,
    })
}
