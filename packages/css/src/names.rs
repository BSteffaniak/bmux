//! What is known by a name: classes, ids, types, attributes and custom properties.
//!
//! Styles look up several names per element, and those of a design system are long and begin
//! alike. A sorted map compares a dozen of them with each look, each somewhere else in memory: a
//! fifth of the time a page was styled in. So the map is one by hash, and what has to be in an
//! order (what a script lists) is sorted where it is asked for. The hash is the same in every
//! run, and only a page's own names are in a map of its styles.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::Arc;

/// Hashes names eight bytes at a time.
#[derive(Debug, Clone, Copy, Default)]
pub struct NameHasher(u64);

impl NameHasher {
    const fn mix(&mut self, word: u64) {
        let product = (self.0 ^ word).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        self.0 = product ^ (product >> 32);
    }
}

impl Hasher for NameHasher {
    fn write(&mut self, bytes: &[u8]) {
        let (words, rest) = bytes.as_chunks::<8>();
        for word in words {
            self.mix(u64::from_le_bytes(*word));
        }
        let mut last = [0; 8];
        last[..rest.len()].copy_from_slice(rest);
        self.mix(u64::from_le_bytes(last) ^ (bytes.len() as u64).rotate_left(56));
    }

    fn write_u8(&mut self, _: u8) {
        // (What ends a string: its length is in the hash.)
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

/// Values by name, in no order.
#[derive(Debug, Clone)]
pub struct NameMap<V>(HashMap<Arc<str>, V, BuildHasherDefault<NameHasher>>);

impl<V> Default for NameMap<V> {
    fn default() -> Self {
        Self(HashMap::default())
    }
}

impl<V> NameMap<V> {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn get(&self, name: &str) -> Option<&V> {
        self.0.get(name)
    }

    pub fn contains(&self, name: &str) -> bool {
        self.0.contains_key(name)
    }

    /// The name as it is in the map.
    pub fn name(&self, name: &str) -> Option<&Arc<str>> {
        self.0.get_key_value(name).map(|(name, _)| name)
    }

    pub fn insert(&mut self, name: Arc<str>, value: V) {
        self.0.insert(name, value);
    }

    pub fn remove(&mut self, name: &str) {
        self.0.remove(name);
    }

    pub fn iter(&self) -> impl Iterator<Item = (&Arc<str>, &V)> {
        self.0.iter()
    }

    pub fn into_iter(self) -> impl Iterator<Item = (Arc<str>, V)> {
        self.0.into_iter()
    }
}

impl<V: Default> NameMap<V> {
    /// The value of `name`, which is made if there is none.
    pub fn of(&mut self, name: &Arc<str>) -> &mut V {
        self.0.entry(Arc::clone(name)).or_default()
    }

    /// [`Self::of`], for a name that is most often there.
    pub fn of_str(&mut self, name: &str) -> &mut V {
        if !self.0.contains_key(name) {
            self.0.insert(name.into(), V::default());
        }
        self.0.get_mut(name).expect("it is there now")
    }
}
