//! Guidance for arranging a changed input: the previous arrangement to stay
//! close to, and items placed by hand.

use std::collections::BTreeMap;

use crate::input::{Direction, Input};
use crate::output::Arrangement;

/// Where an item was in a previous arrangement.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Prior {
    /// Its layer.
    pub layer: usize,
    /// Its left edge.
    pub x: f64,
    /// Its top edge.
    pub y: f64,
    /// Its center.
    pub center: (f64, f64),
    /// Its size.
    pub size: (f64, f64),
}

/// Guidance for [`crate::arrange_with`]: a previous arrangement to stay close
/// to, and items pinned to positions chosen by hand.
///
/// # Stability
///
/// With a previous arrangement (in the same [`Direction`] as the input),
/// an input that only *adds* items and links is arranged so that:
///
/// * every item that was placed before keeps its layer, unless a new link
///   needs it further along the flow (then it moves just far enough: one
///   layer past its furthest upstream item);
/// * items that were placed before keep their relative order within each
///   layer (their order across the flow), except where keeping it would
///   split a zone that [`Options::contiguous_zones`] keeps together;
/// * components that were placed before stay where they were (each is
///   placed where most of its items were, and moved only as far as it must
///   to clear the components already placed), and new components and new
///   unlinked items are packed below them;
/// * a component whose items, sizes and links are all unchanged is placed
///   exactly as before, routes included (moved, whole, only to clear a
///   component that grew into it).
///
/// Positions across the flow within a component may still shift as items
/// join it (they are placed to keep links short); layers, order and
/// component positions are what stay. The result is deterministic, like
/// [`crate::arrange`]'s.
///
/// Items that disappear are simply not placed. A full re-arrange (without
/// any history) is [`crate::arrange`], or [`Hints::new`] with no previous
/// arrangement; without a previous arrangement and without pins,
/// [`crate::arrange_with`] arranges exactly as [`crate::arrange`] does.
///
/// # Pins
///
/// A pinned item ([`Hints::pin`]) is placed with its top-left corner at the
/// given world position, whatever the layout would choose. It still takes
/// part in layering and ordering (so the rest of its component does not
/// change around it), and links to and from it are routed as one gap pair
/// (a single curve) between the item's far and near sides. Pinning the
/// first member of a folded zone pins the fold. A pinned item without links
/// is left out of the grid of unlinked items.
///
/// [`Options::contiguous_zones`]: crate::Options::contiguous_zones
#[derive(Debug, Clone, PartialEq)]
pub struct Hints<Id> {
    prior: BTreeMap<Id, Prior>,
    /// Previous routes by (upstream, downstream) placement id.
    routes: BTreeMap<(Id, Id), Vec<(f64, f64)>>,
    direction: Direction,
    pins: BTreeMap<Id, (f64, f64)>,
}

impl<Id> Default for Hints<Id> {
    fn default() -> Self {
        Self {
            prior: BTreeMap::new(),
            routes: BTreeMap::new(),
            direction: Direction::default(),
            pins: BTreeMap::new(),
        }
    }
}

impl<Id: Ord + Clone> Hints<Id> {
    /// No previous arrangement and no pins.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Hints staying close to `previous`, without pins.
    #[must_use]
    pub fn from_previous<Z>(previous: &Arrangement<Id, Z>) -> Self {
        let mut hints = Self::new();
        hints.set_previous(previous);
        hints
    }

    /// The same hints staying close to `previous` instead.
    #[must_use]
    pub fn with_previous<Z>(mut self, previous: &Arrangement<Id, Z>) -> Self {
        self.set_previous(previous);
        self
    }

    /// Stay close to `previous` from now on. Items in a folded zone take the
    /// fold's placement. A component whose items, sizes and links are all
    /// unchanged is placed exactly as before, routes included.
    pub fn set_previous<Z>(&mut self, previous: &Arrangement<Id, Z>) {
        self.prior.clear();
        self.routes.clear();
        for c in &previous.connectors {
            if let (Some(a), Some(b)) = (previous.items.get(c.from), previous.items.get(c.to)) {
                self.routes
                    .insert((a.id.clone(), b.id.clone()), c.points.clone());
            }
        }
        self.direction = previous.direction;
        for (id, &position) in &previous.by_id {
            if let Some(p) = previous.items.get(position) {
                self.prior.insert(
                    id.clone(),
                    Prior {
                        layer: p.layer,
                        x: p.x,
                        y: p.y,
                        center: p.center(),
                        size: (p.size.width, p.size.height),
                    },
                );
            }
        }
    }

    /// Forget the previous arrangement (the next arrangement starts afresh;
    /// pins stay).
    pub fn clear_previous(&mut self) {
        self.prior.clear();
        self.routes.clear();
    }

    /// Whether there is a previous arrangement to stay close to.
    #[must_use]
    pub fn has_previous(&self) -> bool {
        !self.prior.is_empty()
    }

    /// Pin item `id`'s top-left corner at world `(x, y)`.
    pub fn pin(&mut self, id: Id, x: f64, y: f64) {
        self.pins.insert(id, (x, y));
    }

    /// The same hints with item `id` pinned at `(x, y)`.
    #[must_use]
    pub fn pinned(mut self, id: Id, x: f64, y: f64) -> Self {
        self.pin(id, x, y);
        self
    }

    /// Unpin item `id`; returns where it was pinned. The item is then laid
    /// out afresh, as a new item, rather than kept at its pinned position.
    pub fn unpin(&mut self, id: &Id) -> Option<(f64, f64)> {
        let pin = self.pins.remove(id);
        if pin.is_some() {
            self.prior.remove(id);
        }
        pin
    }

    /// Every pin: item id to top-left corner.
    #[must_use]
    pub const fn pins(&self) -> &BTreeMap<Id, (f64, f64)> {
        &self.pins
    }

    /// Where `id` was before, when the previous arrangement flowed in
    /// `direction`.
    pub(crate) fn prior(&self, id: &Id, direction: Direction) -> Option<Prior> {
        if self.direction == direction {
            self.prior.get(id).copied()
        } else {
            None
        }
    }

    /// Previous routes by (upstream, downstream) placement id.
    pub(crate) const fn routes(&self) -> &BTreeMap<(Id, Id), Vec<(f64, f64)>> {
        &self.routes
    }

    /// Whether any item has a usable previous placement in `direction`.
    pub(crate) fn stable_in(&self, direction: Direction) -> bool {
        self.direction == direction && !self.prior.is_empty()
    }
}

/// Arranges an input that changes over time, keeping each arrangement close
/// to the last one (see [`Hints`] for what stays put) and keeping pins.
///
/// ```
/// use bmux_arrange::{Arranger, Input, Item};
///
/// let mut input: Input<u32, ()> = Input::default();
/// input.items.push(Item::new(1, 20.0, 3.0));
/// input.items.push(Item::new(2, 20.0, 3.0));
/// input.links.push((1, 2));
///
/// let mut arranger = Arranger::new();
/// let before = arranger.arrange(&input).placement(&2).cloned().unwrap();
///
/// // A task graph grows: a new item downstream of 1.
/// input.items.push(Item::new(3, 20.0, 3.0));
/// input.links.push((1, 3));
/// let after = arranger.arrange(&input);
/// assert_eq!(after.placement(&2).unwrap().layer, before.layer);
/// assert_eq!(after.placement(&3).unwrap().layer, 1);
/// ```
#[derive(Debug, Clone)]
pub struct Arranger<Id, Z> {
    hints: Hints<Id>,
    last: Option<Arrangement<Id, Z>>,
}

impl<Id, Z> Default for Arranger<Id, Z> {
    fn default() -> Self {
        Self {
            hints: Hints::default(),
            last: None,
        }
    }
}

impl<Id: Ord + Clone, Z: Ord + Clone> Arranger<Id, Z> {
    /// An arranger with no history and no pins.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Arrange `input` close to the last arrangement (the first one from
    /// scratch), remember it, and return it.
    pub fn arrange<K: Ord>(&mut self, input: &Input<Id, Z, K>) -> &Arrangement<Id, Z> {
        let arrangement = crate::arrange_with(input, &self.hints);
        self.hints.set_previous(&arrangement);
        self.last.insert(arrangement)
    }

    /// Arrange `input` from scratch (keeping pins), remember it, and return
    /// it: a full re-arrange, after which arrangements stay close to this one.
    pub fn rearrange<K: Ord>(&mut self, input: &Input<Id, Z, K>) -> &Arrangement<Id, Z> {
        self.hints.clear_previous();
        self.arrange(input)
    }

    /// The last arrangement.
    #[must_use]
    pub const fn last(&self) -> Option<&Arrangement<Id, Z>> {
        self.last.as_ref()
    }

    /// Forget the history (the next arrangement starts afresh); pins stay.
    pub fn reset(&mut self) {
        self.hints.clear_previous();
        self.last = None;
    }

    /// The hints the next arrangement uses (the last arrangement, and pins).
    #[must_use]
    pub const fn hints(&self) -> &Hints<Id> {
        &self.hints
    }

    /// Pin item `id`'s top-left corner at world `(x, y)` from the next
    /// arrangement on.
    pub fn pin(&mut self, id: Id, x: f64, y: f64) {
        self.hints.pin(id, x, y);
    }

    /// Unpin item `id`; returns where it was pinned.
    pub fn unpin(&mut self, id: &Id) -> Option<(f64, f64)> {
        self.hints.unpin(id)
    }

    /// Every pin.
    #[must_use]
    pub const fn pins(&self) -> &BTreeMap<Id, (f64, f64)> {
        self.hints.pins()
    }
}
