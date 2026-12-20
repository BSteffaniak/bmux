//! What to arrange: items, links, zones, folds, direction and options.

use std::collections::{BTreeMap, BTreeSet};
use std::hash::{Hash, Hasher};

/// Which way links flow: the axis layers advance along.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Direction {
    /// Layers are columns; links run left to right.
    #[default]
    LeftToRight,
    /// Layers are rows; links run top to bottom.
    TopToBottom,
}

impl Direction {
    /// Whether layers are columns (links run along x).
    #[must_use]
    pub const fn is_horizontal(self) -> bool {
        matches!(self, Self::LeftToRight)
    }
}

/// Which way links flow, with the sense: a [`Direction`] (the axis) and whether links run
/// against it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Flow {
    /// Layers are columns; links run left to right.
    #[default]
    LeftToRight,
    /// Layers are columns; links run right to left.
    RightToLeft,
    /// Layers are rows; links run top to bottom.
    TopToBottom,
    /// Layers are rows; links run bottom to top.
    BottomToTop,
}

impl Flow {
    /// The flow along `direction`, against it when `reversed`.
    #[must_use]
    pub const fn new(direction: Direction, reversed: bool) -> Self {
        match (direction, reversed) {
            (Direction::LeftToRight, false) => Self::LeftToRight,
            (Direction::LeftToRight, true) => Self::RightToLeft,
            (Direction::TopToBottom, false) => Self::TopToBottom,
            (Direction::TopToBottom, true) => Self::BottomToTop,
        }
    }

    /// The axis layers advance along.
    #[must_use]
    pub const fn direction(self) -> Direction {
        match self {
            Self::LeftToRight | Self::RightToLeft => Direction::LeftToRight,
            Self::TopToBottom | Self::BottomToTop => Direction::TopToBottom,
        }
    }

    /// Whether links run against the axis (right to left or bottom to top).
    #[must_use]
    pub const fn is_reversed(self) -> bool {
        matches!(self, Self::RightToLeft | Self::BottomToTop)
    }

    /// Whether layers are columns (links run along x).
    #[must_use]
    pub const fn is_horizontal(self) -> bool {
        matches!(self, Self::LeftToRight | Self::RightToLeft)
    }
}

impl From<Direction> for Flow {
    fn from(direction: Direction) -> Self {
        Self::new(direction, false)
    }
}

/// How items get their layers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Ranking {
    /// Longest path: each item one layer after its furthest upstream item, then each source
    /// pulled right next to its first dependent.
    #[default]
    LongestPath,
    /// Network simplex (seeded by longest path): the total length of all links is as small
    /// as it can be, so long links shorten and items sit near everything they link to.
    /// Arranging close to a previous arrangement keeps previous layers instead (as floors,
    /// as [`Ranking::LongestPath`] does) for components holding items placed before.
    NetworkSimplex,
}

/// How each layer is ordered to reduce crossings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LayerOrdering {
    /// Alternating median sweeps, keeping the ordering with the fewest crossings seen.
    #[default]
    Median,
    /// Alternating barycenter sweeps, each followed by adjacent transposition (swapping
    /// neighbours in the same zones while that removes crossings), keeping the ordering with
    /// the fewest crossings seen.
    BarycenterTranspose,
}

/// How items are placed across the flow.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Coordinates {
    /// Repeated sweeps pull each item toward the mean position of its neighbours, and a
    /// weighted isotonic regression keeps the layer order and minimum gaps.
    #[default]
    Pull,
    /// Brandes–Köpf: four vertical alignments (type-1 conflicts resolved so long links stay
    /// straight), block-graph compaction, balanced by the median of the four.
    BrandesKopf,
}

/// Gaps and packing, in world units.
///
/// "Along the flow" is x for [`Direction::LeftToRight`] and y for
/// [`Direction::TopToBottom`]; "across the flow" is the other axis.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Options {
    /// Gap between consecutive layers, along the flow.
    pub layer_gap: f64,
    /// Gap between neighboring items in a layer, across the flow.
    pub item_gap: f64,
    /// Gap between connectors passing through the same layer.
    pub connector_gap: f64,
    /// Gap between packed components.
    pub component_gap: f64,
    /// Target overall width ÷ height when packing components. Terminal
    /// cells are about twice as tall as wide, so 4 fills a typical screen.
    pub aspect: f64,
    /// Keep every zone contiguous in each layer, so zones read as regions.
    pub contiguous_zones: bool,
    /// How items get their layers.
    pub ranking: Ranking,
    /// How each layer is ordered to reduce crossings.
    pub ordering: LayerOrdering,
    /// How items are placed across the flow.
    pub coordinates: Coordinates,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            layer_gap: 14.0,
            item_gap: 2.0,
            connector_gap: 1.0,
            component_gap: 6.0,
            aspect: 4.0,
            contiguous_zones: true,
            ranking: Ranking::LongestPath,
            ordering: LayerOrdering::Median,
            coordinates: Coordinates::Pull,
        }
    }
}

impl Options {
    /// The defaults with the refined stages: network simplex ranking, barycenter sweeps
    /// with transposition, and Brandes–Köpf placement (the stages Mermaid diagrams use).
    /// Slower than the defaults on large graphs, and laid out differently.
    #[must_use]
    pub fn refined() -> Self {
        Self::default().with_refined_stages()
    }

    /// The same options with the refined stages (see [`Options::refined`]).
    #[must_use]
    pub const fn with_refined_stages(mut self) -> Self {
        self.ranking = Ranking::NetworkSimplex;
        self.ordering = LayerOrdering::BarycenterTranspose;
        self.coordinates = Coordinates::BrandesKopf;
        self
    }
}

/// A width and height, in world units (finite, not negative).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Size {
    /// Width.
    pub width: f64,
    /// Height.
    pub height: f64,
}

impl Size {
    /// A size.
    #[must_use]
    pub const fn new(width: f64, height: f64) -> Self {
        Self { width, height }
    }
}

/// One thing to place.
#[derive(Debug, Clone, PartialEq)]
pub struct Item<Id, Z, K = ()> {
    /// The caller's stable id. Items are ordered by id; the first item
    /// wins when an id repeats.
    pub id: Id,
    /// Its size.
    pub size: Size,
    /// The zones it sits in, outermost first (`["location", "group"]`).
    /// Any depth; empty for none.
    pub zones: Vec<Z>,
    /// Orders items where nothing else decides: the initial order of each
    /// layer, the cycle-breaking walk, and the grid of unlinked items. Ties
    /// fall back to id order. With [`Options::contiguous_zones`] set, zones
    /// come first and the key orders items within a zone.
    pub sort_key: K,
}

impl<Id, Z> Item<Id, Z> {
    /// An item in no zone, with no sort key (see [`Item::sorted_by`]).
    #[must_use]
    pub const fn new(id: Id, width: f64, height: f64) -> Self {
        Self {
            id,
            size: Size::new(width, height),
            zones: Vec::new(),
            sort_key: (),
        }
    }
}

impl<Id, Z, K> Item<Id, Z, K> {
    /// The same item in `zones` (outermost first).
    #[must_use]
    pub fn in_zones(mut self, zones: Vec<Z>) -> Self {
        self.zones = zones;
        self
    }

    /// The same item with another sort key.
    #[must_use]
    pub fn sorted_by<K2>(self, sort_key: K2) -> Item<Id, Z, K2> {
        Item {
            id: self.id,
            size: self.size,
            zones: self.zones,
            sort_key,
        }
    }
}

/// Everything [`crate::arrange`] needs.
#[derive(Debug, Clone, PartialEq)]
pub struct Input<Id, Z, K = ()> {
    /// The items.
    pub items: Vec<Item<Id, Z, K>>,
    /// Links `(upstream, downstream)` by item id. Links naming an id that
    /// is not an item, links from an item to itself, and repeats are
    /// ignored.
    pub links: Vec<(Id, Id)>,
    /// Zones (by path, outermost first) drawn as one item each. An item is
    /// folded into the outermost folded zone on its path, so folding a zone
    /// replaces any folded zones inside it. The folded item stands at the
    /// position of the zone's first member (by id), and it has a link to
    /// another item when any member has.
    pub folded: BTreeSet<Vec<Z>>,
    /// The size of each folded zone's item; a zone missing here takes its
    /// first member's size.
    pub fold_sizes: BTreeMap<Vec<Z>, Size>,
    /// Which axis links flow along.
    pub direction: Direction,
    /// Links run against `direction`: right to left, or bottom to top. Layers are laid out
    /// in that sense (the first layer at the right or bottom of each component); packing
    /// and the grid of unlinked items stay left to right, top to bottom.
    pub reversed: bool,
    /// Zones (by path, outermost first) laid out in a flow of their own, as Mermaid lays
    /// out a subgraph with its own `direction`. A zone keeps its flow only when no link
    /// crosses its boundary (otherwise it flows with its surroundings) and it is not folded
    /// or inside a folded zone; it is then arranged on its own and packed like a component.
    /// The outermost such zone on an item's path wins; zones inside it may have flows of
    /// their own.
    pub zone_flows: BTreeMap<Vec<Z>, Flow>,
    /// Gaps and packing.
    pub options: Options,
}

impl<Id, Z, K> Default for Input<Id, Z, K> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            links: Vec::new(),
            folded: BTreeSet::new(),
            fold_sizes: BTreeMap::new(),
            direction: Direction::default(),
            reversed: false,
            zone_flows: BTreeMap::new(),
            options: Options::default(),
        }
    }
}

impl<Id, Z, K> Input<Id, Z, K> {
    /// Which way links flow: [`Input::direction`] with [`Input::reversed`].
    #[must_use]
    pub const fn flow(&self) -> Flow {
        Flow::new(self.direction, self.reversed)
    }

    /// Set [`Input::direction`] and [`Input::reversed`] from `flow`.
    pub const fn set_flow(&mut self, flow: Flow) {
        self.direction = flow.direction();
        self.reversed = flow.is_reversed();
    }
}

/// A digest of an [`Input`], for dropping superseded background results.
///
/// Equal inputs (up to item and link order, which do not change the
/// arrangement) have equal keys. Lay out in the background, keep the key of
/// the latest request, and drop any result whose key differs.
///
/// Keys are stable within one build on one platform (they hash through
/// [`Hash`], whose byte stream depends on pointer width and endianness);
/// do not persist them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct InputKey(pub u64);

impl<Id: Ord + Hash, Z: Ord + Hash, K: Hash> Input<Id, Z, K> {
    /// This input's [`InputKey`].
    #[must_use]
    pub fn key(&self) -> InputKey {
        let mut h = Fnv1a::default();
        // Items in id order, first occurrence winning (as arranged).
        let mut items: BTreeMap<&Id, &Item<Id, Z, K>> = BTreeMap::new();
        for item in &self.items {
            items.entry(&item.id).or_insert(item);
        }
        items.len().hash(&mut h);
        for (id, item) in items {
            id.hash(&mut h);
            hash_size(item.size, &mut h);
            item.zones.hash(&mut h);
            item.sort_key.hash(&mut h);
        }
        let links: BTreeSet<(&Id, &Id)> = self.links.iter().map(|(a, b)| (a, b)).collect();
        links.len().hash(&mut h);
        for link in links {
            link.hash(&mut h);
        }
        self.folded.hash(&mut h);
        self.fold_sizes.len().hash(&mut h);
        for (zone, size) in &self.fold_sizes {
            zone.hash(&mut h);
            hash_size(*size, &mut h);
        }
        self.direction.hash(&mut h);
        self.reversed.hash(&mut h);
        self.zone_flows.hash(&mut h);
        let o = self.options;
        for v in [
            o.layer_gap,
            o.item_gap,
            o.connector_gap,
            o.component_gap,
            o.aspect,
        ] {
            v.to_bits().hash(&mut h);
        }
        o.contiguous_zones.hash(&mut h);
        o.ranking.hash(&mut h);
        o.ordering.hash(&mut h);
        o.coordinates.hash(&mut h);
        InputKey(h.finish())
    }
}

fn hash_size(size: Size, h: &mut Fnv1a) {
    size.width.to_bits().hash(h);
    size.height.to_bits().hash(h);
}

/// 64-bit FNV-1a: fixed, seedless, and independent of the standard
/// library's hasher choice.
struct Fnv1a(u64);

impl Default for Fnv1a {
    fn default() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }
}

impl Hasher for Fnv1a {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.0 ^= u64::from(*b);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
}
