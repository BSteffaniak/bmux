//! Styling for the native backend: a `bmux_css` [`Stylist`] over the page's stylesheets, the
//! cascade into a [`StyleMap`] driven by `bmux_dom` invalidations, presentational hints, the
//! cell-grid normalization of box lengths, and computed values serialized for scripts.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::sync::{Arc, Mutex, PoisonError};

use bmux_css::media::{ColorScheme as CssColorScheme, Device};
use bmux_css::properties::keywords::BorderStyle;
use bmux_css::properties::values::{Content, ContentItem, Image, ListStyleType, Size};
use bmux_css::properties::{ComputedValues, InheritedValues, PropertyDeclarationBlock};
use bmux_css::selectors::{Element, ElementState, PseudoElement};
use bmux_css::stylesheet::{ImportResolver, Origin, ParseOptions, Stylesheet};
use bmux_css::stylist::{
    NoContainers, RestyleHint, SheetsChange, StyleMap, StyledElement, Stylist,
};
use bmux_css::values::color::AbsoluteColor;
use bmux_css::values::length::ComputedLengthPercentage;
use bmux_dom::{Dom as Arena, ElementRef, NodeId as Id};
use bmux_web_fetch::csp::{CspList, InlineType};

use crate::ahead::Awaited;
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
    /// `::backdrop`.
    Backdrop,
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
            Self::Backdrop => 7,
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
            7 => Self::Backdrop,
            _ => return None,
        })
    }

    /// The text node of this pseudo-element.
    pub const fn text(self) -> Self {
        match self {
            Self::Before | Self::BeforeText => Self::BeforeText,
            Self::After | Self::AfterText => Self::AfterText,
            Self::Marker | Self::MarkerText => Self::MarkerText,
            // (It has none.)
            Self::Backdrop => Self::Backdrop,
        }
    }

    /// Whether this is a text node.
    pub const fn is_text(self) -> bool {
        matches!(self, Self::BeforeText | Self::AfterText | Self::MarkerText)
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

/// Prepared styles by element (id bits), stored by the element's arena slot.
///
/// Layout, paint and every query read an element's style many times per frame (box tree
/// sources, display items, generated content), so this is a dense table instead of the
/// ordered maps used elsewhere: a slot index (the low half of an id's bits) leads to the
/// entry in one step, where a `BTreeMap` over tens of thousands of elements walks a dozen
/// nodes through cold memory per lookup. Entries are kept packed (removal moves the last
/// one into the hole), so iteration is over live styles only, in no particular order.
#[derive(Debug, Default)]
pub struct StyleSlots {
    /// Position in `entries` plus one, by slot index (0: none).
    slots: Vec<u32>,
    entries: Vec<(u64, NodeStyle)>,
}

/// An id's arena slot index (the low half of its bits).
#[allow(clippy::cast_possible_truncation)]
// The low 32 bits of an id are its slot index.
const fn slot_of(bits: u64) -> usize {
    bits as u32 as usize
}

impl StyleSlots {
    fn position(&self, bits: u64) -> Option<usize> {
        let at = (*self.slots.get(slot_of(bits))? as usize).checked_sub(1)?;
        (self.entries[at].0 == bits).then_some(at)
    }

    /// The style of the element with these id bits.
    #[must_use]
    pub fn get(&self, bits: u64) -> Option<&NodeStyle> {
        self.position(bits).map(|at| &self.entries[at].1)
    }

    /// Whether the element has a style.
    #[must_use]
    pub fn contains_key(&self, bits: u64) -> bool {
        self.position(bits).is_some()
    }

    /// Set the element's style; returns the one it replaced.
    pub fn insert(&mut self, bits: u64, style: NodeStyle) -> Option<NodeStyle> {
        if let Some(at) = self.position(bits) {
            return Some(std::mem::replace(&mut self.entries[at].1, style));
        }
        let slot = slot_of(bits);
        if self.slots.len() <= slot {
            self.slots.resize(slot + 1, 0);
        }
        // A stale entry of an older id in the same slot goes first.
        if let Some(at) = self.slots[slot].checked_sub(1) {
            let old = self.entries[at as usize].0;
            self.remove(old);
        }
        self.entries.push((bits, style));
        self.slots[slot] = u32::try_from(self.entries.len()).unwrap_or(u32::MAX);
        None
    }

    /// Drop the element's style; returns it.
    pub fn remove(&mut self, bits: u64) -> Option<NodeStyle> {
        let at = self.position(bits)?;
        self.slots[slot_of(bits)] = 0;
        let (_, style) = self.entries.swap_remove(at);
        if let Some(&(moved, _)) = self.entries.get(at) {
            self.slots[slot_of(moved)] = u32::try_from(at + 1).unwrap_or(u32::MAX);
        }
        Some(style)
    }

    /// How many elements have styles.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no element has a style.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Drop every style.
    pub fn clear(&mut self) {
        self.slots.clear();
        self.entries.clear();
    }

    /// Keep the styles `keep` says yes to.
    pub fn retain(&mut self, mut keep: impl FnMut(&u64, &mut NodeStyle) -> bool) {
        self.entries.retain_mut(|(bits, style)| keep(bits, style));
        self.slots.iter_mut().for_each(|slot| *slot = 0);
        for (at, (bits, _)) in self.entries.iter().enumerate() {
            self.slots[slot_of(*bits)] = u32::try_from(at + 1).unwrap_or(u32::MAX);
        }
    }

    /// The elements with styles (id bits).
    pub fn keys(&self) -> impl Iterator<Item = &u64> {
        self.entries.iter().map(|(bits, _)| bits)
    }

    /// The elements with their styles.
    pub fn iter(&self) -> impl Iterator<Item = (&u64, &NodeStyle)> {
        self.entries.iter().map(|(bits, style)| (bits, style))
    }
}

impl<'a> IntoIterator for &'a StyleSlots {
    type Item = (&'a u64, &'a NodeStyle);
    type IntoIter = std::iter::Map<
        std::slice::Iter<'a, (u64, NodeStyle)>,
        fn(&'a (u64, NodeStyle)) -> (&'a u64, &'a NodeStyle),
    >;

    fn into_iter(self) -> Self::IntoIter {
        self.entries.iter().map(|(bits, style)| (bits, style))
    }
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
    /// `::backdrop`, for what is in the top layer.
    pub backdrop: Option<Box<ComputedValues>>,
}

/// An invalidation as the restyle traversal (which visits elements only) sees it: one of a
/// document or shadow root becomes one of each element child (a restyle never consumes an
/// entry for a node it does not visit, which would leave the map pending forever).
fn element_invalidations(dom: &Arena, id: u64, hint: RestyleHint) -> Vec<(u64, RestyleHint)> {
    let Some(node) = Id::from_bits(id) else {
        return Vec::new();
    };
    if !dom.is_alive(node) {
        return Vec::new();
    }
    if dom.node(node).is_element() {
        // A disconnected element is styled when it is inserted.
        return if dom.is_connected(node) {
            vec![(id, hint)]
        } else {
            Vec::new()
        };
    }
    if !hint.intersects(
        RestyleHint::DESCENDANTS
            .union(RestyleHint::DOCUMENT)
            .union(RestyleHint::CHILDREN),
    ) {
        return Vec::new();
    }
    // Each element child restyles (with its subtree for `DESCENDANTS`).
    let children = RestyleHint(
        (hint.0 & (RestyleHint::DESCENDANTS.0 | RestyleHint::DOCUMENT.0)) | RestyleHint::SELF.0,
    );
    dom.children(node)
        .filter(|&child| dom.node(child).is_element())
        .map(|child| (child.to_bits(), children))
        .collect()
}

/// The page's stylesheets, cascade and prepared styles.
pub struct Styles {
    stylist: Stylist,
    /// The threads that whole documents are styled on, if any.
    pub pool: Option<super::pool::ScopedPool>,
    map: StyleMap,
    /// The page's own cascade (no cell sheet), for computed values scripts and hosts read:
    /// brought up to date lazily, from the same invalidations as `map`.
    page_map: StyleMap,
    /// The elements restyled in `map` since `page_map` was brought up to date, and those they
    /// are in: where it has something to do. (The DOM's own marks are gone by then.)
    page_dirty: BTreeSet<u64>,
    /// Elements known to be in the flat tree, at the version of its structure.
    in_flat_tree: (u64, BTreeSet<u64>),
    cell: Option<CellPixels>,
    cell_sheet: Option<Arc<Stylesheet>>,
    /// Author sheets in document order, with what they were built from.
    sheets: Vec<(u64, Arc<Stylesheet>)>,
    /// Parsed linked stylesheets by URL, with whether they depend on the viewport.
    linked: BTreeMap<String, Option<(Arc<Stylesheet>, bool)>>,
    /// The linked stylesheets that styles were made without.
    awaited: Awaited,
    /// The DOM stylesheet version and adopted sheet generation the sheets were collected at.
    version: Option<(u64, u64)>,
    /// The DOM stylesheet version [`Self::load_new_links`] last looked at.
    links_seen: Option<u64>,
    /// Parsed shadow tree sheets by text fingerprint.
    scoped_parsed: BTreeMap<u64, Arc<Stylesheet>>,
    /// The DOM version styles were last prepared at.
    prepared: Option<u64>,
    /// Elements (id bits) with pseudo-elements whose text reads counters or quotes.
    counter_readers: std::collections::BTreeSet<u64>,
    /// Whether any author sheet may depend on the viewport size (media or container
    /// queries, viewport units, imports).
    viewport_dependent: bool,
    /// What the stylist's device was last made for (or needs not be: no sheet depends on it).
    device_of: Option<(crate::models::Viewport, bmux_css::media::MediaType)>,
    /// Prepared styles by element id bits.
    pub nodes: StyleSlots,
    /// Generated content text by layout key.
    pub generated: BTreeMap<u64, String>,
    /// Bumped whenever a prepared style changes.
    pub generation: u64,
    /// What changed since the box tree last took it ([`Styles::take_changes`]).
    changes: StyleChanges,
    /// Counters of the latest restyle.
    pub restyle_stats: bmux_css::stylist::RestyleStats,
    /// CSP `style-src-attr` for style attributes.
    style_gate: StyleAttributeGate,
    /// CSP decisions on inline `<style>` text (by text and nonce) under
    /// `inline_generation`'s policies.
    inline_decisions: BTreeMap<(u64, String), bool>,
    inline_generation: u64,
    /// The media type styles apply for (`print` while a document is paginated).
    media: bmux_css::media::MediaType,
    /// How many styles are held when freed elements' are next dropped
    /// ([`Self::drop_freed`]).
    sweep_at: usize,
}

/// The fewest styles held before freed elements' are looked for.
const SWEEP_MIN: usize = 1024;

/// Whether style attributes apply under the document's CSP (`style-src-attr`): values a
/// script wrote through the CSSOM always do.
#[derive(Debug, Default)]
pub struct StyleAttributeGate {
    /// The CSP list, `None` without policies.
    list: Option<CspList>,
    /// The CSP generation `list` was taken at (`None` before the first refresh, so the
    /// response's own policies are picked up).
    generation: Option<u64>,
    /// The document's loader, which records CSSOM writes as scripts make them.
    assets: Option<AssetLoader>,
    decisions: Mutex<BTreeMap<String, bool>>,
    /// What the attributes of elements that are presentational hints say, by their text:
    /// elements that say the same share it, and it is the same whenever it is asked for.
    hints: Mutex<BTreeMap<String, Arc<PropertyDeclarationBlock>>>,
}

/// The most hints that are kept.
const MAX_HINTS: usize = 4096;

impl StyleAttributeGate {
    /// The declarations of presentational hints.
    fn hints(&self, css: String) -> Arc<PropertyDeclarationBlock> {
        let mut hints = self.hints.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(block) = hints.get(&css) {
            return Arc::clone(block);
        }
        if hints.len() >= MAX_HINTS {
            hints.clear();
        }
        let block = Arc::new(PropertyDeclarationBlock::parse_style_attribute(&css));
        hints.insert(css, Arc::clone(&block));
        block
    }

    fn allows(&self, element: u64, text: &str) -> bool {
        let Some(list) = &self.list else {
            return true;
        };
        if self
            .assets
            .as_ref()
            .is_some_and(|assets| assets.is_cssom_style(element, text))
        {
            return true;
        }
        *self
            .decisions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(text.to_string())
            .or_insert_with(|| {
                // Decided (and reported, at the element) once per value and policy set.
                self.assets.as_ref().map_or_else(
                    || {
                        !list
                            .check_inline(InlineType::StyleAttribute, "", text)
                            .blocked
                    },
                    |assets| {
                        assets.allows_inline_in(Some(element), InlineType::StyleAttribute, "", text)
                    },
                )
            })
    }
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
    /// Elements (id bits) that gained a prepared style: their own boxes may be new.
    pub styled: Vec<u64>,
    /// Elements (id bits) whose generated content appeared or disappeared: their
    /// children's boxes differ.
    pub generated: Vec<u64>,
    /// Elements (id bits) whose prepared style was dropped (removed from the tree, or
    /// inside a subtree that stopped rendering).
    pub removed: Vec<u64>,
    /// Every element was prepared again (the lists above may be incomplete).
    pub full: bool,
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
        let resolved = bmux_web_fetch::Url::parse(&self.base)
            .and_then(|base| base.join(url))
            .map_or_else(
                |_| self.assets.resolve_href(url),
                bmux_web_fetch::Url::into_string,
            );
        let bytes = self
            .assets
            .fetch_for(&resolved, bmux_web_fetch::Destination::Style)
            .ok()?;
        Some(crate::assets::text_of(&bytes).into_owned())
    }
}

fn device(viewport: crate::models::Viewport, media: bmux_css::media::MediaType) -> Device {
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
    device.media_type = media;
    device
}

pub fn fingerprint(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::hash::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

impl Styles {
    /// The media type styles apply for (the next [`Styles::update`] restyles everything when
    /// it changes).
    pub const fn set_media(&mut self, media: bmux_css::media::MediaType) {
        self.media = media;
    }

    /// What the styles were last made for.
    pub fn device(&self) -> Device {
        let (viewport, media) = self.device_of.unwrap_or((
            crate::models::Viewport::new(80, 24),
            bmux_css::media::MediaType::Screen,
        ));
        device(viewport, media)
    }

    /// Whether the media query list `query` matches in `viewport`.
    pub fn matches_media(&self, query: &str, viewport: crate::models::Viewport) -> bool {
        bmux_css::media::MediaQueryList::parse_str(query).matches(&device(viewport, self.media))
    }

    /// The `@page` box of `page` from the sheets whose media match (CSS Paged Media 3).
    pub fn page_box(
        &self,
        page: &bmux_css::page::PageContext<'_>,
        default_size: (f32, f32),
        default_margins: [f32; 4],
    ) -> bmux_css::page::PageBox {
        self.stylist.page_box(page, default_size, default_margins)
    }

    /// Styles for a page, before its first viewport.
    pub fn new() -> Self {
        Self {
            stylist: Stylist::new(device(
                crate::models::Viewport::new(80, 24),
                bmux_css::media::MediaType::Screen,
            )),
            pool: super::pool::scoped(None),
            map: StyleMap::new(),
            page_map: StyleMap::new(),
            page_dirty: BTreeSet::new(),
            in_flat_tree: (0, BTreeSet::new()),
            cell: None,
            cell_sheet: None,
            sheets: Vec::new(),
            linked: BTreeMap::new(),
            awaited: Awaited::default(),
            version: None,
            links_seen: None,
            scoped_parsed: BTreeMap::new(),
            viewport_dependent: false,
            device_of: None,
            prepared: None,
            counter_readers: std::collections::BTreeSet::new(),
            nodes: StyleSlots::default(),
            generated: BTreeMap::new(),
            generation: 0,
            changes: StyleChanges::default(),
            restyle_stats: bmux_css::stylist::RestyleStats::default(),
            style_gate: StyleAttributeGate::default(),
            inline_decisions: BTreeMap::new(),
            inline_generation: 0,
            media: bmux_css::media::MediaType::Screen,
            sweep_at: SWEEP_MIN,
        }
    }

    /// How many styles, pending restyles and generated texts are held.
    pub fn held(&self) -> usize {
        self.map.len()
            + self.page_map.len()
            + self.page_dirty.len()
            + self.nodes.len()
            + self.generated.len()
    }

    /// Drop what is held of elements the DOM freed: a page that keeps adding and removing
    /// elements would otherwise hold a style for every element it ever had. Looks only once
    /// twice as much is held as was left last time, so it costs little per element styled.
    fn drop_freed(&mut self, dom: &Arena) {
        if self.held() < self.sweep_at {
            return;
        }
        let alive = |bits: u64| Id::from_bits(bits).is_some_and(|id| dom.is_alive(id));
        self.map.retain(alive);
        self.page_map.retain(alive);
        self.page_dirty.retain(|&bits| alive(bits));
        self.nodes.retain(|&bits, _| alive(bits));
        self.generated
            .retain(|&key, _| alive(key & !GENERATED_MASK));
        self.sweep_at = (self.held() * 2).max(SWEEP_MIN);
    }

    /// Take the changes recorded since the last call.
    pub fn take_changes(&mut self) -> StyleChanges {
        std::mem::take(&mut self.changes)
    }

    /// The prepared style of an element.
    pub fn get(&self, element: Id) -> Option<&NodeStyle> {
        self.nodes.get(element.to_bits())
    }

    /// The page's computed style of an element: its own sheets and the user-agent sheet,
    /// without the cell sheet (what `getComputedStyle` and hosts read). Call
    /// [`Styles::update`] first.
    pub fn cascaded(&mut self, dom: &Arena, element: Id) -> Option<&Arc<ComputedValues>> {
        let root = dom.document_element(dom.document())?;
        // (Only what is noted is visited. An element that is pending and was not restyled is not
        // in the tree, and would keep this busy at every call.)
        let is_due = self.page_map.restyles_everything()
            || !self.page_dirty.is_empty()
            || self.page_map.primary(root.to_bits()).is_none();
        if is_due && let Some(mut root) = Hinted::new(dom, root, &self.style_gate) {
            root.dirty = Some(&self.page_dirty);
            let (map, styled) = (&mut self.page_map, &self.map);
            match &self.pool {
                Some(pool) => {
                    (self.stylist).restyle_without_host_on(pool, &root, map, styled, &NoContainers)
                }
                None => (self.stylist).restyle_without_host(&root, map, styled, &NoContainers),
            };
            self.page_dirty.clear();
        }
        // (One that is not in the tree any more has what it had when it was.)
        self.is_in_flat_tree(dom, element)
            .then(|| self.page_map.primary(element.to_bits()))?
    }

    /// Whether `element` is in the document's flat tree: neither it nor what it is in is a child
    /// of a shadow host without a slot. (No way up is walked twice: trees can be deep.)
    fn is_in_flat_tree(&mut self, dom: &Arena, element: Id) -> bool {
        if !dom.flat_tree_used() {
            return dom.is_connected(element);
        }
        let version = dom.structure_version();
        if self.in_flat_tree.0 != version {
            self.in_flat_tree = (version, BTreeSet::new());
        }
        let known = &mut self.in_flat_tree.1;
        let mut way = Vec::new();
        let mut at = element;
        while at != dom.document() && !known.contains(&at.to_bits()) {
            way.push(at.to_bits());
            let Some(parent) = dom.flat_tree_parent(at) else {
                return false;
            };
            at = parent;
        }
        known.extend(way);
        true
    }

    /// Notes that `page_map` has to follow the restyle of `restyled`.
    fn note_page_dirty(&mut self, dom: &Arena, restyled: &[u64]) {
        if self.page_map.is_empty() || self.page_map.restyles_everything() {
            // It visits every element.
            self.page_dirty.clear();
            return;
        }
        for &bits in restyled {
            self.page_dirty.insert(bits);
            let mut at = Id::from_bits(bits).and_then(|id| dom.flat_tree_parent(id));
            // (What an element that is noted is in is noted too: one that moved was restyled.)
            while let Some(parent) = at
                && self.page_dirty.insert(parent.to_bits())
            {
                at = dom.flat_tree_parent(parent);
            }
        }
    }

    /// Styles every element again, with the sheets there are now.
    const fn restyle_everything(&mut self) {
        self.map.invalidate_all();
        self.page_map.invalidate_all();
    }

    /// Notes what changes of the DOM have to be restyled for.
    fn take_invalidations(&mut self, dom: &mut Arena) {
        let mut changes_has = false;
        for (id, hint) in dom.flush_invalidations(&self.stylist) {
            changes_has |= hint.intersects(RestyleHint::HAS);
            let hint = RestyleHint(hint.0 & !RestyleHint::HAS.0);
            for (id, hint) in element_invalidations(dom, id, hint) {
                self.map.invalidate(id, hint);
                self.page_map.invalidate(id, hint);
            }
        }
        if !changes_has || self.map.restyles_everything() {
            return;
        }
        let reached = dom
            .document_element(dom.document())
            .and_then(|root| Hinted::new(dom, root, &self.style_gate))
            .map(|root| self.stylist.elements_of_has(&root));
        match reached {
            Some(Some(reached)) => self.restyle_these(dom, &reached),
            Some(None) => {
                self.map.invalidate_all();
                self.page_map.invalidate_all();
            }
            None => {}
        }
    }

    /// Restyles the elements `reached`.
    fn restyle_these(&mut self, dom: &mut Arena, reached: &[u64]) {
        for &bits in reached {
            self.map.invalidate(bits, RestyleHint::SELF);
            self.page_map.invalidate(bits, RestyleHint::SELF);
            if let Some(element) = Id::from_bits(bits) {
                dom.mark_for_restyle(element, false);
            }
        }
    }

    /// Styles shadow trees with `sheets` from now on: those whose sheets changed are restyled
    /// with their hosts and what is in their slots.
    fn replace_scoped_sheets(
        &mut self,
        dom: &mut Arena,
        sheets: BTreeMap<u64, Vec<Arc<Stylesheet>>>,
    ) {
        // (What changed before is told by the rules there were.)
        self.take_invalidations(dom);
        let changed = self.stylist.replace_scoped_stylesheets(sheets);
        let hosts = changed
            .into_iter()
            .filter_map(Id::from_bits)
            .filter(|&root| dom.is_alive(root))
            .filter_map(|root| dom.shadow_host(root))
            .filter(|&host| dom.is_alive(host) && dom.is_connected(host))
            .collect::<Vec<_>>();
        let hint = RestyleHint::SELF.union(RestyleHint::DESCENDANTS);
        for host in hosts {
            self.map.invalidate(host.to_bits(), hint);
            self.page_map.invalidate(host.to_bits(), hint);
            dom.mark_for_restyle(host, true);
        }
    }

    /// Styles with `sheets` from now on. Only elements that rules which came or went are for
    /// are restyled, where that can be told.
    fn replace_sheets(&mut self, dom: &mut Arena, sheets: Vec<Arc<Stylesheet>>) {
        // (What changed before is told by the rules there were.)
        if self.map.is_empty() {
            self.stylist.set_stylesheets(sheets);
            return self.restyle_everything();
        }
        self.take_invalidations(dom);
        let rules = match self.stylist.replace_stylesheets(sheets) {
            SheetsChange::Nothing => return,
            SheetsChange::Everything => return self.restyle_everything(),
            SheetsChange::Rules(rules) => rules,
        };
        if self.map.restyles_everything() {
            return;
        }
        let reached = dom
            .document_element(dom.document())
            .and_then(|root| Hinted::new(dom, root, &self.style_gate))
            .map_or_default(|root| {
                self.stylist
                    .invalidate_reached(&root, &rules, &mut self.map)
            });
        for bits in reached {
            self.page_map.invalidate(bits, RestyleHint::SELF);
            if let Some(element) = Id::from_bits(bits) {
                dom.mark_for_restyle(element, false);
            }
        }
    }

    /// Gets the rules of the stylesheets ready that came, for a document that nothing was styled
    /// of and that waits for others: those before the first that is missing, as rules that
    /// follow others are cheap to add.
    pub fn prepare_sheets(
        &mut self,
        dom: &mut Arena,
        adopted: (&BTreeMap<u64, Vec<String>>, u64),
        assets: &AssetLoader,
        viewport: crate::models::Viewport,
    ) {
        if self.map.is_empty() && (self.version.is_none() || self.has_arrivals(assets)) {
            self.update_sheets(dom, adopted, assets, viewport, true);
            self.version = None;
        }
    }

    /// Brings the rules up to date with the document's stylesheets and the viewport: `ahead`
    /// only with those before the first that is still missing.
    fn update_sheets(
        &mut self,
        dom: &mut Arena,
        adopted: (&BTreeMap<u64, Vec<String>>, u64),
        assets: &AssetLoader,
        viewport: crate::models::Viewport,
        ahead: bool,
    ) {
        let mut sheets_changed = false;
        // A new viewport size or colour scheme only matters to sheets that query it (and to
        // `media` attributes while the sheets are first collected).
        let is_new = self.device_of != Some((viewport, self.media)) || self.version.is_none();
        if is_new {
            self.device_of = Some((viewport, self.media));
            let device = device(viewport, self.media);
            let current = self.stylist.device();
            let size_only = current.media_type == device.media_type
                && (current.prefers_color_scheme == device.prefers_color_scheme)
                && (current.default_font_size - device.default_font_size).abs() < f64::EPSILON;
            if (!size_only || self.viewport_dependent || self.version.is_none())
                && self.stylist.set_device(device)
            {
                self.restyle_everything();
            }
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
        self.refresh_style_gate(assets);
        if self.has_arrivals(assets) {
            self.version = None;
        }
        let is_collected = self.version == Some((dom.sheet_version(), adopted.1));
        if !is_collected {
            self.version = Some((dom.sheet_version(), adopted.1));
            sheets_changed |= self.collect_sheets(dom, assets, ahead);
            // (With those of shadow trees, rules are not cheap to add to.)
            if !ahead {
                let scoped = self.collect_scoped(dom, adopted.0, assets);
                self.replace_scoped_sheets(dom, scoped);
            }
        }
        // Sheets that just turned out to query the viewport see the current one.
        if (is_new || !is_collected)
            && self.viewport_dependent
            && self.stylist.set_device(device(viewport, self.media))
        {
            self.restyle_everything();
        }
        if sheets_changed {
            let mut all: Vec<Arc<Stylesheet>> = self.cell_sheet.iter().cloned().collect();
            all.extend(self.sheets.iter().map(|(_, sheet)| Arc::clone(sheet)));
            self.replace_sheets(dom, all);
        }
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
        self.update_sheets(dom, adopted, assets, viewport, false);
        // The cell sheet's selectors are a superset of the page's, so its hints cover both
        // cascades.
        self.take_invalidations(dom);
        self.drop_freed(dom);
        let document = dom.document();
        let Some(root) = dom.document_element(document) else {
            let changed = !self.nodes.is_empty();
            self.changes.structural |= changed;
            self.nodes.clear();
            self.generated.clear();
            return changed;
        };
        let restyle = self.map.has_pending() || self.map.primary(root.to_bits()).is_none();
        let full = self.nodes.is_empty() || self.map.restyles_everything();
        if restyle && let Some(element) = Hinted::new(dom, root, &self.style_gate) {
            let map = &mut self.map;
            self.restyle_stats = match &self.pool {
                Some(pool) => (self.stylist).restyle_on(pool, &element, map, &NoContainers),
                None => self.stylist.restyle(&element, map, &NoContainers),
            };
        }
        let restyled = self.map.take_restyled();
        self.note_page_dirty(dom, &restyled);
        let removed = dom.take_removed();
        dom.clear_style_dirty(document);
        // Nothing to prepare when neither the styles nor the DOM changed since last time.
        if !restyle && self.prepared == Some(dom.version()) {
            return false;
        }
        self.prepared = Some(dom.version());
        let changed = match removed {
            Some(removed) if !full => self.prepare_changed(dom, &restyled, &removed),
            _ => self.prepare(dom, root),
        };
        self.resolve_counters(dom, root) || changed
    }

    /// Generated text reading counters or quotes depends on everything before it in the
    /// document: give it again from a pass over the document whenever anything was
    /// prepared. Returns whether any changed.
    fn resolve_counters(&mut self, dom: &Arena, root: Id) -> bool {
        self.counter_readers
            .retain(|bits| self.nodes.contains_key(*bits));
        if self.counter_readers.is_empty() {
            return false;
        }
        let texts = super::counters::resolve(dom, &self.nodes, root, |element, item, out| {
            content_item(dom, element, item, out);
        });
        let mut changed = false;
        let mut given = std::collections::BTreeSet::new();
        for (element, kind, text) in texts {
            given.insert(generated_key(element, kind));
            changed |= self.set_generated(element, kind, Some(text));
        }
        // Readers the pass did not reach (no box) generate nothing.
        let readers: Vec<u64> = self.counter_readers.iter().copied().collect();
        for bits in readers {
            let Some(element) = Id::from_bits(bits) else {
                continue;
            };
            for kind in [
                Generated::BeforeText,
                Generated::AfterText,
                Generated::MarkerText,
            ] {
                let key = generated_key(element, kind);
                if !given.contains(&key) && self.reads_counters(element, kind) {
                    changed |= self.set_generated(element, kind, None);
                }
            }
        }
        if changed {
            self.generation += 1;
        }
        changed
    }

    /// Whether a pseudo-element's text comes from [`Self::resolve_counters`].
    fn reads_counters(&self, element: Id, kind: Generated) -> bool {
        self.nodes.get(element.to_bits()).is_some_and(|entry| {
            let style = match kind {
                Generated::BeforeText => entry.before.as_ref(),
                Generated::AfterText => entry.after.as_ref(),
                Generated::MarkerText => entry.marker.as_ref(),
                _ => None,
            };
            style.is_some_and(|style| super::counters::reads_state(&style.reset.content))
        })
    }

    /// Whether invalidations are waiting for the next restyle.
    #[cfg(test)]
    pub fn restyle_pending(&self) -> bool {
        self.map.has_pending()
    }

    /// The stylesheets of every shadow tree: its `<style>` elements in tree order, then its
    /// adopted sheets.
    fn collect_scoped(
        &mut self,
        dom: &Arena,
        adopted: &BTreeMap<u64, Vec<String>>,
        assets: &AssetLoader,
    ) -> BTreeMap<u64, Vec<Arc<Stylesheet>>> {
        let mut out = BTreeMap::new();
        let mut parsed = BTreeMap::new();
        let mut parse = |text: &str, cache: &BTreeMap<u64, Arc<Stylesheet>>| {
            let key = fingerprint(text);
            let sheet = (cache.get(&key).cloned())
                .unwrap_or_else(|| super::sheets::parsed(text, None).sheet);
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
                    let nonce = dom.get_attribute(child, "nonce").unwrap_or_default();
                    if !self.allows_inline_style(assets, Some(child.to_bits()), &nonce, &text) {
                        continue;
                    }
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

    /// Bring the style attribute gate up to date with the document's CSP and the CSSOM's
    /// writes; a changed policy restyles everything.
    fn refresh_style_gate(&mut self, assets: &AssetLoader) {
        let generation = assets.csp_generation();
        if Some(generation) != self.style_gate.generation {
            let list = assets.csp_list();
            let list = (!list.is_empty()).then_some(list);
            self.style_gate.generation = Some(generation);
            if list != self.style_gate.list {
                self.style_gate.list = list;
                let decisions = self.style_gate.decisions.get_mut();
                decisions.unwrap_or_else(PoisonError::into_inner).clear();
                self.map.invalidate_all();
                self.page_map.invalidate_all();
                // Inline `<style>` decisions too: collect the sheets again.
                self.version = None;
            }
        }
        if self.style_gate.assets.is_none() {
            self.style_gate.assets = Some(assets.clone());
        }
    }

    /// Whether the document's CSP lets the inline `<style>` text `text` with `nonce` apply
    /// (`style-src-elem`; decided once per text and policy set, so a violation is reported
    /// once).
    fn allows_inline_style(
        &mut self,
        assets: &AssetLoader,
        element: Option<u64>,
        nonce: &str,
        text: &str,
    ) -> bool {
        let generation = assets.csp_generation();
        if generation != self.inline_generation {
            self.inline_generation = generation;
            self.inline_decisions.clear();
        }
        if self.style_gate.list.is_none() {
            return true;
        }
        *self
            .inline_decisions
            .entry((fingerprint(text), nonce.to_string()))
            .or_insert_with(|| assets.allows_inline_in(element, InlineType::Style, nonce, text))
    }

    /// The computed value of a property of an element with `style`, as CSS text (`used`: the
    /// size it was laid out with, if that is the value).
    pub fn property(
        &self,
        style: &ComputedValues,
        name: &str,
        used: Option<f32>,
    ) -> Option<String> {
        let name = name.trim();
        if name.starts_with("--") {
            return self.stylist.custom_property(style, name);
        }
        serialize_property(style, name, used)
    }

    /// Whether linked stylesheets came that the styles were made without.
    pub fn has_arrivals(&self, assets: &AssetLoader) -> bool {
        self.awaited.is_due(|key| assets.is_here(key))
    }

    /// Starts to load the stylesheets that scripts linked to since the document was styled,
    /// which does not have to wait until it is styled again.
    pub fn load_new_links(&mut self, dom: &Arena, assets: &AssetLoader) {
        let version = dom.sheet_version();
        if self.version.is_none_or(|(styled, _)| styled == version)
            || self.links_seen == Some(version)
        {
            return;
        }
        self.links_seen = Some(version);
        for node in dom.descendants(dom.document()) {
            if dom.is_html_element(node, "link")
                && links_stylesheet(dom, node)
                && media_matches(dom, node, &self.stylist)
                && let Some(href) = dom.get_attribute(node, "href")
            {
                let url = assets.resolve_href(&href);
                if !self.linked.contains_key(&url) {
                    let _ = assets.load_ahead(
                        &url,
                        bmux_web_fetch::Destination::Style,
                        dom.get_attribute(node, "crossorigin").as_deref(),
                    );
                }
            }
        }
    }

    /// Collect `<style>` and `<link rel=stylesheet>` sheets in document order (`ahead`: only
    /// those before the first that is missing). Returns whether they changed.
    fn collect_sheets(&mut self, dom: &Arena, assets: &AssetLoader, ahead: bool) -> bool {
        let document = dom.document();
        self.awaited.clear();
        let mut found: Vec<(u64, Arc<Stylesheet>)> = Vec::new();
        let mut dependent = false;
        let base = assets.document_base();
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
                    let nonce = dom.get_attribute(node, "nonce").unwrap_or_default();
                    if !self.allows_inline_style(assets, Some(node.to_bits()), &nonce, &text) {
                        continue;
                    }
                    // Identical text shares one parsed sheet (the stylist then keeps only the
                    // last copy's rules).
                    let key = fingerprint(&text);
                    if let Some((_, sheet)) =
                        found.iter().chain(&self.sheets).find(|(k, _)| *k == key)
                    {
                        dependent |= super::sheets::is_viewport_dependent(&text);
                        let sheet = Arc::clone(sheet);
                        found.push((key, sheet));
                        continue;
                    }
                    let mut imports = Imports {
                        assets,
                        base: base.clone(),
                    };
                    let parsed = super::sheets::parsed(&text, Some(&mut imports));
                    dependent |= parsed.is_viewport_dependent;
                    found.push((key, parsed.sheet));
                }
                Some("link") => {
                    if !links_stylesheet(dom, node) {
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
                    let crossorigin = dom.get_attribute(node, "crossorigin");
                    if !self.linked.contains_key(&url)
                        && !assets.load_ahead(
                            &url,
                            bmux_web_fetch::Destination::Style,
                            crossorigin.as_deref(),
                        )
                    {
                        self.awaited.add(assets.awaited(
                            &url,
                            bmux_web_fetch::Destination::Style,
                            crossorigin.as_deref(),
                        ));
                        if ahead {
                            break;
                        }
                        continue;
                    }
                    let sheet = self
                        .linked
                        .entry(url.clone())
                        .or_insert_with(|| linked_sheet(assets, &url, crossorigin.as_deref()))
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
        self.changes.full = true;
        let mut seen: Vec<u64> = Vec::new();
        let mut cache = MetricsCache::new();
        let mut stack = vec![root];
        while let Some(element) = stack.pop() {
            let Some(descend) = self.prepare_one(dom, element, cell, &mut cache, &mut changed)
            else {
                continue;
            };
            seen.push(element.to_bits());
            if descend {
                push_children(dom, element, &mut stack);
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

    /// Prepare one element's styles and generated content. Returns `None` when it has no
    /// cascaded style, else whether its children render (it is not `display: none`).
    fn prepare_one(
        &mut self,
        dom: &Arena,
        element: Id,
        cell: CellPixels,
        cache: &mut MetricsCache,
        changed: &mut bool,
    ) -> Option<bool> {
        let bits = element.to_bits();
        let styles = self.map.get(bits)?;
        let primary = Arc::clone(&styles.primary);
        let fresh = self
            .nodes
            .get(bits)
            .is_none_or(|entry| !Arc::ptr_eq(&entry.source, &primary));
        if fresh {
            let body = dom.is_html_element(element, "body");
            let (layout, heavy, bar) = normalize(&primary, cell, body, cache);
            let mut pseudo = |kind: &PseudoElement| {
                styles
                    .pseudos
                    .get(kind)
                    .map(|s| normalize_pseudo(s, cell, cache))
            };
            let before = pseudo(&PseudoElement::Before);
            let after = pseudo(&PseudoElement::After);
            let backdrop = if dom.in_top_layer(element) {
                pseudo(&PseudoElement::Backdrop).map(Box::new)
            } else {
                None
            };
            let marker = if primary.reset.display.is_list_item() {
                Some(pseudo(&PseudoElement::Marker).unwrap_or_else(|| {
                    let mut marker = normalize_pseudo(&primary, cell, cache);
                    without_outline(&mut marker);
                    marker
                }))
            } else {
                None
            };
            if self.nodes.contains_key(bits) {
                self.changes.restyled.push(bits);
            } else {
                self.changes.structural = true;
                self.changes.styled.push(bits);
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
                    backdrop,
                },
            );
            *changed = true;
            if self
                .nodes
                .get(bits)
                .is_some_and(super::counters::needs_resolve)
            {
                self.counter_readers.insert(bits);
            } else {
                self.counter_readers.remove(&bits);
            }
        }
        // Generated content can depend on attributes and siblings: recompute it.
        *changed |= self.generate(dom, element);
        Some(!primary.reset.display.is_none())
    }

    /// Bring the prepared styles up to date after a restyle that touched only `restyled`
    /// (in restyle order), with `removed` nodes taken out of the tree: prepare those and the
    /// elements whose generated content may have changed (attribute changes, list items
    /// among changed siblings), drop what left the tree or stopped rendering, and prepare
    /// whole subtrees that started rendering. Proportional to the change.
    fn prepare_changed(&mut self, dom: &Arena, restyled: &[u64], removed: &[(Id, Id)]) -> bool {
        let Some(cell) = self.cell else {
            return false;
        };
        let mut changed = false;
        for &(node, _) in removed {
            if !dom.is_alive(node) || dom.is_connected(node) {
                continue;
            }
            for gone in dom.descendants(node).chain(std::iter::once(node)) {
                if self.drop_style(gone) {
                    changed = true;
                }
            }
        }
        // What may have to be prepared again: restyled elements, elements whose attributes
        // changed (`attr()` in generated content), and the children of lists whose items'
        // ordinals may have changed (an item inserted, removed or given a `value`, a list's
        // `start` or `reversed`).
        let mut visit: Vec<u64> = restyled.to_vec();
        let item = |node: Id| dom.is_html_element(node, "li");
        let mut lists: Vec<Id> = restyled
            .iter()
            .filter_map(|&bits| Id::from_bits(bits))
            .filter(|&node| dom.is_alive(node) && item(node))
            .filter_map(|node| dom.parent(node))
            .collect();
        lists.extend(
            removed
                .iter()
                .filter(|&&(node, _)| dom.is_alive(node) && item(node))
                .map(|&(_, parent)| parent),
        );
        for node in dom.layout_dirty_nodes(dom.document()) {
            if dom
                .dirty_flags(node)
                .contains(bmux_dom::NodeFlags::ATTRIBUTES_DIRTY)
            {
                visit.push(node.to_bits());
                if item(node) {
                    lists.extend(dom.parent(node));
                } else if dom.is_html_element(node, "ol") {
                    lists.push(node);
                }
            }
        }
        lists.sort_unstable_by_key(|node| node.to_bits());
        lists.dedup();
        for list in lists {
            if dom.is_alive(list) {
                visit.extend(dom.element_children(list).map(Id::to_bits));
            }
        }
        visit.sort_unstable();
        visit.dedup();
        let mut cache = MetricsCache::new();
        let mut rendered = BTreeSet::new();
        for bits in visit {
            let Some(element) = Id::from_bits(bits).filter(|&id| dom.is_alive(id)) else {
                continue;
            };
            if !dom.is_connected(element) || !self.renders(dom, element, &mut rendered) {
                // Inside a `display: none` subtree (or out of the tree): no prepared style.
                if self.drop_style(element) {
                    changed = true;
                }
                continue;
            }
            let before = self
                .nodes
                .get(bits)
                .map(|entry| entry.layout.reset.display.is_none());
            let Some(descend) = self.prepare_one(dom, element, cell, &mut cache, &mut changed)
            else {
                continue;
            };
            // `before`: whether it did not render its children (`display: none`), when it had
            // a prepared style.
            match (before, descend) {
                // Newly rendered, or its children start rendering: prepare the subtree.
                (None | Some(true), true) => {
                    let mut stack = Vec::new();
                    push_children(dom, element, &mut stack);
                    while let Some(child) = stack.pop() {
                        if self.prepare_one(dom, child, cell, &mut cache, &mut changed)
                            == Some(true)
                        {
                            push_children(dom, child, &mut stack);
                        }
                    }
                }
                // Its children stop rendering.
                (None | Some(false), false) => {
                    rendered.clear();
                    for gone in dom.descendants(element) {
                        if self.drop_style(gone) {
                            changed = true;
                        }
                    }
                }
                (Some(false), true) | (Some(true), false) => {}
            }
        }
        if changed {
            self.generation += 1;
        }
        changed
    }

    /// Whether every flat-tree ancestor of `element` has a prepared style and renders its
    /// children (no `display: none` ancestor). `known` holds elements found so before, so
    /// that every element of a deep tree does not climb it all.
    fn renders(&self, dom: &Arena, element: Id, known: &mut BTreeSet<Id>) -> bool {
        // (Only past the levels that most trees have.)
        let mut climbed = Vec::new();
        let mut steps = 0_usize;
        let mut at = element;
        loop {
            steps += 1;
            if steps > 64 {
                if known.contains(&at) {
                    break;
                }
                climbed.push(at);
            }
            let Some(parent) = dom.flat_tree_parent(at).or_else(|| dom.parent(at)) else {
                break;
            };
            if !dom.node(parent).is_element() {
                break;
            }
            match self.nodes.get(parent.to_bits()) {
                Some(entry) if !entry.layout.reset.display.is_none() => at = parent,
                _ => return false,
            }
        }
        known.extend(climbed);
        true
    }

    /// Forget an element's prepared style and generated content. Returns whether it had
    /// any.
    fn drop_style(&mut self, element: Id) -> bool {
        let bits = element.to_bits();
        let mut had = self.nodes.remove(bits).is_some();
        for kind in [
            Generated::BeforeText,
            Generated::AfterText,
            Generated::MarkerText,
        ] {
            had |= self
                .generated
                .remove(&generated_key(element, kind))
                .is_some();
        }
        if had {
            self.changes.structural = true;
            self.changes.removed.push(bits);
        }
        had
    }

    /// Generated content text for an element's pseudo-elements (but those reading counters
    /// or quotes: [`Self::resolve_counters`]). Returns whether it changed.
    fn generate(&mut self, dom: &Arena, element: Id) -> bool {
        let Some(entry) = self.nodes.get(element.to_bits()) else {
            return false;
        };
        let reads = |style: &ComputedValues| super::counters::reads_state(&style.reset.content);
        let mut texts: Vec<(Generated, Option<String>)> = Vec::new();
        for (kind, style) in [
            (Generated::BeforeText, entry.before.as_ref()),
            (Generated::AfterText, entry.after.as_ref()),
        ] {
            if style.is_some_and(reads) {
                continue;
            }
            texts.push((
                kind,
                style.and_then(|style| content_string(dom, element, &style.reset.content)),
            ));
        }
        if !entry.marker.as_ref().is_some_and(reads) {
            let marker = entry
                .marker
                .as_ref()
                .and_then(|style| match &style.reset.content {
                    Content::Items(..) => content_string(dom, element, &style.reset.content),
                    Content::None => None,
                    Content::Normal => marker_text(dom, element, &entry.layout),
                });
            texts.push((Generated::MarkerText, marker));
        }
        let mut changed = false;
        for (kind, text) in texts {
            changed |= self.set_generated(element, kind, text);
        }
        changed
    }

    /// Set one generated text, noting the change. Returns whether it changed.
    fn set_generated(&mut self, element: Id, kind: Generated, text: Option<String>) -> bool {
        let key = generated_key(element, kind);
        if let Some(text) = text {
            let old = self.generated.get(&key);
            if old.is_some_and(|old| *old == text) {
                return false;
            }
            // Empty text generates no box, so a change to or from it is structural.
            if old.is_none_or(String::is_empty) || text.is_empty() {
                self.changes.structural = true;
                self.changes.generated.push(element.to_bits());
            } else {
                self.changes.texts.push(key);
            }
            self.generated.insert(key, text);
            true
        } else {
            let had = self.generated.remove(&key).is_some();
            if had {
                self.changes.structural = true;
                self.changes.generated.push(element.to_bits());
            }
            had
        }
    }
}

/// The element children of `element` in the flat tree, in order.
pub fn element_children_for_style(dom: &Arena, element: Id, out: &mut Vec<Id>) {
    let mut stack = Vec::new();
    push_children(dom, element, &mut stack);
    out.extend(stack.into_iter().rev());
}

/// Push an element's flat-tree element children onto a preorder stack (first child on
/// top).
fn push_children(dom: &Arena, element: Id, stack: &mut Vec<Id>) {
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

/// Whether a `<link>` is for a stylesheet that applies, as far as its medium is not concerned.
fn links_stylesheet(dom: &Arena, node: Id) -> bool {
    let rel = dom.get_attribute(node, "rel").unwrap_or_default();
    let says = |word: &str| {
        rel.split_ascii_whitespace()
            .any(|token| token.eq_ignore_ascii_case(word))
    };
    says("stylesheet") && !says("alternate") && dom.get_attribute(node, "disabled").is_none()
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
        content_item(dom, element, item, &mut out);
    }
    Some(out)
}

/// Write the text one `content` item generates for a pseudo-element of `element`, but for
/// counters other than `list-item` and quotes ([`super::counters`] gives those).
fn content_item(dom: &Arena, element: Id, item: &ContentItem, out: &mut String) {
    match item {
        ContentItem::String(text) => out.push_str(text),
        ContentItem::Attr(name) => {
            if let Some(value) = dom.get_attribute(element, name) {
                out.push_str(&value);
            }
        }
        ContentItem::Counter(name, style) | ContentItem::Counters(name, _, style) => {
            if &**name == "list-item" {
                let ordinal = list_ordinal(dom, element).unwrap_or(1);
                out.push_str(&format_ordinal(ordinal, style).unwrap_or_default());
            }
        }
        ContentItem::Url(_)
        | ContentItem::OpenQuote
        | ContentItem::CloseQuote
        | ContentItem::NoOpenQuote
        | ContentItem::NoCloseQuote => {}
    }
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

/// Outlines are not drawn on the cell grid.
fn without_outline(style: &mut ComputedValues) {
    if style.reset.outline_width != 0.0 {
        Arc::make_mut(&mut style.reset).outline_width = 0.0;
    }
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
    without_outline(&mut out);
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
    gate: &'a StyleAttributeGate,
    /// A shadow host seen from inside its shadow tree.
    featureless: bool,
    /// The elements that need a restyle or hold one that does, when the DOM's marks do not say.
    dirty: Option<&'a BTreeSet<u64>>,
}

impl PartialEq for Hinted<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl<'a> Hinted<'a> {
    /// The element `id`, if it is one.
    pub fn new(dom: &'a Arena, id: Id, gate: &'a StyleAttributeGate) -> Option<Self> {
        dom.element_ref(id).map(|el| Self {
            el,
            dom,
            id,
            gate,
            featureless: false,
            dirty: None,
        })
    }

    fn wrap(&self, el: Option<ElementRef<'a>>) -> Option<Self> {
        let el = el?;
        Some(Self {
            el,
            dom: self.dom,
            id: el.id(),
            gate: self.gate,
            featureless: false,
            dirty: self.dirty,
        })
    }

    fn element(&self, id: Option<Id>) -> Option<Self> {
        let mut element = Self::new(self.dom, id?, self.gate)?;
        element.dirty = self.dirty;
        Some(element)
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
    fn memo_key(&self) -> Option<u64> {
        if self.featureless {
            return None;
        }
        self.el.memo_key()
    }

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

    fn for_each_attribute_name(&self, f: &mut dyn FnMut(&str)) {
        self.el.for_each_attribute_name(f);
    }

    fn attribute(&self, namespace: Option<&str>, local_name: &str) -> Option<&str> {
        self.el.attribute(namespace, local_name)
    }

    fn state(&self) -> ElementState {
        self.el.state()
    }

    fn is_in_state(&self, flags: ElementState) -> bool {
        self.el.is_in_state(flags)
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

    fn subtree_needs_restyle(&self) -> bool {
        self.dirty.map_or_else(
            || self.dom.subtree_needs_restyle(self.id),
            |dirty| dirty.contains(&self.id.to_bits()) || self.dom.is_slot(self.id),
        )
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

    fn dirty_style_children(&self, out: &mut Vec<Self>) -> bool {
        // (`dirty` is asked for each child instead.)
        if self.featureless || self.dirty.is_some() {
            return false;
        }
        let Some(children) = self.dom.style_dirty_children(self.id) else {
            return false;
        };
        out.extend(
            children
                .into_iter()
                .filter_map(|child| self.element(Some(child))),
        );
        true
    }

    /// What policies refuse is reported in the order of the document.
    fn before_parallel_restyle(&self) {
        if self.gate.list.is_some()
            && let Some(text) = self.dom.get_attribute(self.id, "style")
        {
            self.gate.allows(self.id.to_bits(), &text);
        }
    }

    fn shadow_scope(&self) -> Option<u64> {
        self.containing_shadow_root().map(Id::to_bits)
    }

    fn own_shadow_scope(&self) -> Option<u64> {
        self.dom.shadow_root(self.id).map(Id::to_bits)
    }

    fn style_attribute(&self) -> Option<Arc<PropertyDeclarationBlock>> {
        let block = self.el.style_attribute()?;
        let text = self.dom.get_attribute(self.id, "style").unwrap_or_default();
        self.gate.allows(self.id.to_bits(), &text).then_some(block)
    }

    fn presentational_hints(&self) -> Option<Arc<PropertyDeclarationBlock>> {
        let css = self.hint_css();
        (!css.is_empty()).then(|| self.gate.hints(css))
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

/// The computed value of a property serialized as CSS, for `getComputedStyle`: every
/// longhand `bmux_css` computes (`ComputedValues::serialize_property`), `overflow`, and
/// the resolved values layout supplies in `used` (`width` / `height`, margins). The
/// host-foreground sentinel the cell stylesheet gives unstyled text serializes as the
/// initial `CanvasText`.
pub fn serialize_property(
    style: &ComputedValues,
    property: &str,
    used: Option<f32>,
) -> Option<String> {
    let r = &style.reset;
    let property = property.trim().to_ascii_lowercase();
    if let Some(used) = used {
        return Some(px(used));
    }
    let text = match property.as_str() {
        "overflow" => {
            if r.overflow_x == r.overflow_y {
                r.overflow_x.as_str().into()
            } else {
                format!("{} {}", r.overflow_x.as_str(), r.overflow_y.as_str())
            }
        }
        "color" => color_css(&style.inherited.color),
        _ => style.serialize_property(&property)?,
    };
    Some(without_host_foreground(text))
}

/// Colours of the host-foreground sentinel (through `currentcolor`) as the initial
/// `CanvasText`.
fn without_host_foreground(text: String) -> String {
    if !text.contains("rgb") {
        return text;
    }
    let [r, g, b] = HOST_FOREGROUND;
    let opaque = format!("rgb({r}, {g}, {b})");
    let translucent = format!("rgba({r}, {g}, {b}, ");
    if !text.contains(&opaque) && !text.contains(&translucent) {
        return text;
    }
    text.replace(&opaque, "rgb(0, 0, 0)")
        .replace(&translucent, "rgba(0, 0, 0, ")
}

/// Fetch and parse the stylesheet a `<link rel=stylesheet>` names (in its `crossorigin`
/// mode), with whether it depends on the viewport.
fn linked_sheet(
    assets: &AssetLoader,
    url: &str,
    crossorigin: Option<&str>,
) -> Option<(Arc<Stylesheet>, bool)> {
    let bytes = assets
        .fetch_element(url, bmux_web_fetch::Destination::Style, crossorigin)
        .ok()?;
    let text = crate::assets::text_of(&bytes);
    let mut imports = Imports {
        assets,
        base: url.to_string(),
    };
    let parsed = super::sheets::parsed(&text, Some(&mut imports));
    Some((parsed.sheet, parsed.is_viewport_dependent))
}
