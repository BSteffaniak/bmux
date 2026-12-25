//! [`KeyTable`]: the build memo's maps from layout keys.
//!
//! Display list builds look up what they derived per element and per text run for every
//! fragment of a new layout (tens of thousands per build). Layout keys come from hosts that
//! number their nodes densely (an arena slot in the low 32 bits), so the table is a vector
//! indexed by a key's low bits holding the key it maps, with an ordered map for keys whose
//! slot another key took, that lie past [`SLOTS`], or that are few and far down (one page of
//! a long document, which must not cost the whole document's vector): one step through warm memory instead of
//! a dozen through a `BTreeMap` per lookup. It is an exact map for any keys; only its speed
//! depends on their density.

use std::collections::BTreeMap;

use bmux_layout::input::NodeKey;

/// The largest slot index kept in the vector (keys past it go to the ordered map).
const SLOTS: usize = 1 << 20;

/// How many slots the vector may have per key held (at least [`FEW_SLOTS`]).
const SPARSE: usize = 8;

/// How many slots the vector may have however few keys are held.
const FEW_SLOTS: usize = 256;

/// A key the table can place by a slot index.
pub trait Slotted: Ord + Copy {
    /// The key's slot: dense for the keys of one document.
    fn slot(&self) -> usize;
}

impl Slotted for NodeKey {
    fn slot(&self) -> usize {
        // The low half: hosts put a node's arena slot there.
        usize::try_from(self.0 & u64::from(u32::MAX)).unwrap_or(usize::MAX)
    }
}

impl Slotted for (NodeKey, NodeKey, NodeKey) {
    fn slot(&self) -> usize {
        self.0.slot()
    }
}

/// A map from keys to values, by slot (see the module documentation).
#[derive(Debug, Clone)]
pub struct KeyTable<K, V> {
    slots: Vec<Option<(K, V)>>,
    /// How many of the slots hold a key.
    taken: usize,
    others: BTreeMap<K, V>,
}

impl<K, V> Default for KeyTable<K, V> {
    fn default() -> Self {
        Self {
            slots: Vec::new(),
            taken: 0,
            others: BTreeMap::new(),
        }
    }
}

impl<K: Slotted, V> KeyTable<K, V> {
    /// The value of `key`.
    pub fn get(&self, key: &K) -> Option<&V> {
        match self.slots.get(key.slot()) {
            Some(Some((held, value))) if held == key => Some(value),
            _ => self.others.get(key),
        }
    }

    /// Map `key` to `value`.
    pub fn insert(&mut self, key: K, value: V) {
        let slot = key.slot();
        let room = (self.taken + self.others.len()) * SPARSE + FEW_SLOTS;
        if slot < self.slots.len().max(room.min(SLOTS)) {
            if self.slots.len() <= slot {
                self.slots.resize_with(slot + 1, || None);
            }
            match &mut self.slots[slot] {
                entry @ None => {
                    *entry = Some((key, value));
                    self.taken += 1;
                    return;
                }
                Some((held, held_value)) if *held == key => {
                    *held_value = value;
                    return;
                }
                Some(_) => {}
            }
        }
        self.others.insert(key, value);
    }

    /// Forget every key.
    pub fn clear(&mut self) {
        self.slots.clear();
        self.taken = 0;
        self.others.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_sharing_a_slot_or_past_the_slots_map_exactly() {
        let mut table = KeyTable::default();
        let key = |bits: u64| NodeKey(bits);
        // Same low half (a pseudo-element of an element), and one past the vector.
        let (a, b, far) = (key(7), key((3 << 40) | 7), key(SLOTS as u64 + 5));
        table.insert(a, 1);
        table.insert(b, 2);
        table.insert(far, 3);
        table.insert(a, 4);
        assert_eq!(table.get(&a), Some(&4));
        assert_eq!(table.get(&b), Some(&2));
        assert_eq!(table.get(&far), Some(&3));
        assert_eq!(table.get(&key(8)), None);
        table.clear();
        assert_eq!(table.get(&a), None);
        assert_eq!(table.get(&b), None);
    }

    /// A few keys far down a long document take no room for those before them, and a key
    /// that moves to the vector once more are held keeps its latest value.
    #[test]
    fn a_few_far_keys_take_little_room() {
        let mut table = KeyTable::default();
        let far = 500_000..500_100_u64;
        for bits in (0..4).chain(far.clone()) {
            table.insert(NodeKey(bits), bits);
        }
        assert!(table.slots.len() <= FEW_SLOTS, "{}", table.slots.len());
        assert!(
            far.clone()
                .all(|bits| table.get(&NodeKey(bits)) == Some(&bits))
        );
        for bits in (0..100_000).chain(far.clone()) {
            table.insert(NodeKey(bits), bits + 1);
        }
        assert!(table.slots.len() >= 100_000);
        for bits in (0..100_000).chain(far) {
            assert_eq!(table.get(&NodeKey(bits)), Some(&(bits + 1)));
        }
    }
}
