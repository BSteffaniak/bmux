//! What [`crate::arrange`] produces, and queries over it.

use std::collections::{BTreeMap, BTreeSet};

use crate::input::{Direction, Flow, Size};

/// An axis-aligned rectangle by its edges.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Rect {
    /// Left.
    pub min_x: f64,
    /// Top.
    pub min_y: f64,
    /// Right.
    pub max_x: f64,
    /// Bottom.
    pub max_y: f64,
}

impl Rect {
    /// Width.
    #[must_use]
    pub fn width(&self) -> f64 {
        self.max_x - self.min_x
    }

    /// Height.
    #[must_use]
    pub fn height(&self) -> f64 {
        self.max_y - self.min_y
    }
}

/// A placed item (or a folded zone standing as one item).
#[derive(Debug, Clone, PartialEq)]
pub struct Placement<Id> {
    /// The item's id; for a folded zone, its first member's id.
    pub id: Id,
    /// Left edge.
    pub x: f64,
    /// Top edge.
    pub y: f64,
    /// Its size.
    pub size: Size,
    /// Its layer within its component (0 in the grid of unlinked items).
    pub layer: usize,
}

impl<Id> Placement<Id> {
    /// The rectangle it covers.
    #[must_use]
    pub fn rect(&self) -> Rect {
        Rect {
            min_x: self.x,
            min_y: self.y,
            max_x: self.x + self.size.width,
            max_y: self.y + self.size.height,
        }
    }

    /// Its center.
    #[must_use]
    pub fn center(&self) -> (f64, f64) {
        (
            self.x + self.size.width / 2.0,
            self.y + self.size.height / 2.0,
        )
    }
}

/// A routed link between two placements (positions in
/// [`Arrangement::items`]).
#[derive(Debug, Clone, PartialEq)]
pub struct Connector {
    /// Upstream placement.
    pub from: usize,
    /// Downstream placement.
    pub to: usize,
    /// Polyline from the upstream item's far side to the downstream item's
    /// near side. Consecutive pairs alternate between the gaps between
    /// layers (draw a curve) and layers (draw straight); see the crate
    /// docs.
    pub points: Vec<(f64, f64)>,
}

/// A folded zone, placed as one item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fold<Id, Z> {
    /// The zone's path, outermost first.
    pub zone: Vec<Z>,
    /// The items inside, by id (ascending).
    pub members: Vec<Id>,
}

/// A zone, as the spans its items cover in each layer.
#[derive(Debug, Clone, PartialEq)]
pub struct Region<Z> {
    /// Nesting depth: 0 for an outermost zone.
    pub depth: usize,
    /// The zone's path, outermost first (its last element is its id).
    pub zone: Vec<Z>,
    /// Index of its outermost zone among the outermost zones placed, in
    /// zone order (for colors).
    pub outermost: usize,
    /// One rectangle per layer the zone has items in, in flow order.
    pub spans: Vec<Rect>,
    /// Items in the zone (a fold counts its members).
    pub count: usize,
}

impl<Z> Region<Z> {
    /// The span that is longest across the flow (where a label reads
    /// best): the tallest when flowing left to right, the widest when
    /// flowing top to bottom. The last such span wins a tie.
    #[must_use]
    pub fn main_span(&self, direction: Direction) -> Rect {
        let across = |r: &Rect| match direction {
            Direction::LeftToRight => r.height(),
            Direction::TopToBottom => r.width(),
        };
        self.spans
            .iter()
            .copied()
            .max_by(|a, b| across(a).total_cmp(&across(b)))
            .unwrap_or_default()
    }
}

/// Which way to follow connectors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Reach {
    /// Toward upstream items.
    Upstream,
    /// Toward downstream items.
    Downstream,
}

/// The result of [`crate::arrange`].
#[derive(Debug, Clone, PartialEq)]
pub struct Arrangement<Id, Z> {
    /// Placed items, in id order (a folded zone at its first member).
    pub items: Vec<Placement<Id>>,
    /// Routed links, ordered by (upstream, downstream) position.
    pub connectors: Vec<Connector>,
    /// Connectors into each placement (indices into `connectors`).
    pub incoming: Vec<Vec<usize>>,
    /// Connectors out of each placement (indices into `connectors`).
    pub outgoing: Vec<Vec<usize>>,
    /// Everything placed (all zero when nothing is).
    pub bounds: Rect,
    /// Zones with placed items: by depth, then zone path. A folded zone
    /// adds to the zones around it, not its own (its item already names
    /// it), except that a fold always adds to its outermost zone, so every
    /// placement sits in an outermost region when it has zones at all.
    pub regions: Vec<Region<Z>>,
    /// Placements standing for a folded zone, by position.
    pub folds: BTreeMap<usize, Fold<Id, Z>>,
    /// The direction used.
    pub direction: Direction,
    /// Whether links run against [`Self::direction`] (see [`crate::Input::reversed`]).
    pub reversed: bool,
    /// Zones laid out in a flow of their own (see [`crate::Input::zone_flows`]): their
    /// regions, and the regions of zones inside them, have spans in that flow.
    pub zone_flows: BTreeMap<Vec<Z>, Flow>,
    pub(crate) by_id: BTreeMap<Id, usize>,
}

impl<Id, Z> Default for Arrangement<Id, Z> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            connectors: Vec::new(),
            incoming: Vec::new(),
            outgoing: Vec::new(),
            bounds: Rect::default(),
            regions: Vec::new(),
            folds: BTreeMap::new(),
            direction: Direction::default(),
            reversed: false,
            zone_flows: BTreeMap::new(),
            by_id: BTreeMap::new(),
        }
    }
}

impl<Id: Ord, Z> Arrangement<Id, Z> {
    /// Which way links flow: [`Self::direction`] with [`Self::reversed`].
    #[must_use]
    pub const fn flow(&self) -> Flow {
        Flow::new(self.direction, self.reversed)
    }

    /// Number of placements.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.items.len()
    }

    /// Whether nothing is placed.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// The position in [`Self::items`] of an item id (for an item in a
    /// folded zone, the fold's position).
    #[must_use]
    pub fn position(&self, id: &Id) -> Option<usize> {
        self.by_id.get(id).copied()
    }

    /// Where an item id is drawn (for an item in a folded zone, the fold).
    #[must_use]
    pub fn placement(&self, id: &Id) -> Option<&Placement<Id>> {
        self.position(id).map(|p| &self.items[p])
    }

    /// The center of a placement.
    ///
    /// # Panics
    ///
    /// If `position` is out of range.
    #[must_use]
    pub fn center(&self, position: usize) -> (f64, f64) {
        self.items[position].center()
    }

    /// Direct upstream neighbors of a placement (positions).
    ///
    /// # Panics
    ///
    /// If `position` is out of range.
    #[must_use]
    pub fn parents(&self, position: usize) -> Vec<usize> {
        self.incoming[position]
            .iter()
            .map(|c| self.connectors[*c].from)
            .collect()
    }

    /// Direct downstream neighbors of a placement (positions).
    ///
    /// # Panics
    ///
    /// If `position` is out of range.
    #[must_use]
    pub fn children(&self, position: usize) -> Vec<usize> {
        self.outgoing[position]
            .iter()
            .map(|c| self.connectors[*c].to)
            .collect()
    }

    /// Every placement reachable from `position` following connectors one
    /// way, excluding `position` itself.
    ///
    /// # Panics
    ///
    /// If `position` is out of range.
    #[must_use]
    pub fn reachable(&self, position: usize, reach: Reach) -> BTreeSet<usize> {
        let mut seen = BTreeSet::new();
        let mut stack = vec![position];
        while let Some(p) = stack.pop() {
            let next = match reach {
                Reach::Upstream => self.parents(p),
                Reach::Downstream => self.children(p),
            };
            for q in next {
                if q != position && seen.insert(q) {
                    stack.push(q);
                }
            }
        }
        seen
    }
}
