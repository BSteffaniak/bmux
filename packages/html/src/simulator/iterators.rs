//! The places of the scripts' `NodeIterator`s, which move when nodes are removed.

use std::collections::BTreeMap;

use crate::models::NodeId;
use crate::seams::Dom as _;

use super::SimulatorPage;

#[derive(Debug, Clone, Copy)]
struct Place {
    root: NodeId,
    node: NodeId,
    before: bool,
}

/// All places, by their numbers.
#[derive(Debug, Default)]
pub(super) struct Iterators {
    places: BTreeMap<u64, Place>,
    last: u64,
}

impl Iterators {
    pub(super) fn add(&mut self, root: NodeId) -> u64 {
        self.last += 1;
        let place = Place {
            root,
            node: root,
            before: true,
        };
        self.places.insert(self.last, place);
        self.last
    }

    pub(super) fn at(&self, number: u64) -> Option<(NodeId, bool)> {
        self.places
            .get(&number)
            .map(|place| (place.node, place.before))
    }

    pub(super) fn move_to(&mut self, number: u64, node: NodeId, before: bool) {
        if let Some(place) = self.places.get_mut(&number) {
            place.node = node;
            place.before = before;
        }
    }

    pub(super) fn remove(&mut self, number: u64) {
        self.places.remove(&number);
    }
}

impl SimulatorPage {
    /// The pre-removing steps of a `NodeIterator` for all of them, before `removed` leaves its
    /// parent.
    pub(super) fn iterators_before_removal(&mut self, removed: NodeId) {
        if self.iterators.places.is_empty() {
            return;
        }
        let mut places = std::mem::take(&mut self.iterators.places);
        for place in places.values_mut() {
            if !self.holds(removed, place.node) || self.holds(removed, place.root) {
                continue;
            }
            if place.before {
                // The first node after all of `removed`.
                let after = std::iter::successors(Some(removed), |&at| self.parent(at))
                    .take_while(|&at| at != place.root)
                    .find_map(|at| self.next_sibling(at));
                if let Some(after) = after {
                    place.node = after;
                    continue;
                }
                place.before = false;
            }
            // The last node before it.
            place.node = match self.previous_sibling(removed) {
                Some(before) => std::iter::successors(Some(before), |&at| self.last_child(at))
                    .last()
                    .unwrap_or(before),
                None => self.parent(removed).unwrap_or(place.root),
            };
        }
        self.iterators.places = places;
    }

    /// Whether `node` is `outer` or in it.
    pub(super) fn holds(&self, outer: NodeId, node: NodeId) -> bool {
        std::iter::successors(Some(node), |&at| self.parent(at)).any(|at| at == outer)
    }
}
