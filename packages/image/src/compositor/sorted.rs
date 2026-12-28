//! A small map in one block of memory, in the order of its keys.
//!
//! Every frame is drawn on a copy of the host state, so its records are copied for every frame.
//! A `BTreeMap` copies whole nodes, each with room for eleven entries; this copies what is there.
//! The records are few (at most 128 images, 1024 owners), and walks have the same order in every
//! process, as simulations need.
//!
//! This order says nothing about what lies over what: see `bmux_tui`'s `ImageScene::placements`.

/// Values by key, sorted.
#[derive(Clone, Debug)]
pub(crate) struct SortedMap<K, V>(Vec<(K, V)>);

impl<K, V> Default for SortedMap<K, V> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

// Without kitty, only what repairs the host is left of the users.
#[cfg_attr(not(feature = "kitty"), allow(dead_code))]
impl<K: Ord + Copy, V> SortedMap<K, V> {
    fn place(&self, key: &K) -> Result<usize, usize> {
        self.0.binary_search_by(|(other, _)| other.cmp(key))
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn contains_key(&self, key: &K) -> bool {
        self.place(key).is_ok()
    }

    pub fn get(&self, key: &K) -> Option<&V> {
        self.place(key).ok().map(|place| &self.0[place].1)
    }

    /// Set `key`'s value, in place of any it had.
    pub fn insert(&mut self, key: K, value: V) {
        match self.place(&key) {
            Ok(place) => self.0[place].1 = value,
            Err(place) => self.0.insert(place, (key, value)),
        }
    }

    /// The value of `key`, which has the default one if it had none.
    pub fn or_default(&mut self, key: K) -> &mut V
    where
        V: Default,
    {
        let place = self.place(&key).unwrap_or_else(|place| {
            self.0.insert(place, (key, V::default()));
            place
        });
        &mut self.0[place].1
    }

    pub fn remove(&mut self, key: &K) {
        if let Ok(place) = self.place(key) {
            self.0.remove(place);
        }
    }

    pub fn retain(&mut self, mut keep: impl FnMut(&K, &mut V) -> bool) {
        self.0.retain_mut(|(key, value)| keep(key, value));
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }

    pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.0.iter().map(|(key, value)| (key, value))
    }

    pub fn keys(&self) -> impl Iterator<Item = &K> {
        self.0.iter().map(|(key, _)| key)
    }

    pub fn values(&self) -> impl Iterator<Item = &V> {
        self.0.iter().map(|(_, value)| value)
    }
}

impl<K: Ord + Copy, V> std::ops::Index<&K> for SortedMap<K, V> {
    type Output = V;

    fn index(&self, key: &K) -> &V {
        self.get(key).expect("the map has the key")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// Whatever is done to it, it holds what a `BTreeMap` would, in the same order.
    #[test]
    fn it_does_what_an_ordered_map_does() {
        let (mut map, mut expected) = (SortedMap::default(), BTreeMap::new());
        let mut state = 7_u64;
        for step in 0..4_000_u64 {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            let key = (state >> 33) % 40;
            match (state >> 45) % 8 {
                0..=2 => {
                    map.insert(key, step);
                    expected.insert(key, step);
                }
                3 => {
                    *map.or_default(key) += 1;
                    *expected.entry(key).or_default() += 1;
                }
                4 | 5 => {
                    map.remove(&key);
                    expected.remove(&key);
                }
                6 if key < 4 => {
                    map.retain(|key, value| (*key + *value) % 3 != 0);
                    expected.retain(|key, value| (*key + *value) % 3 != 0);
                }
                7 if key == 0 => {
                    map.clear();
                    expected.clear();
                }
                _ => {}
            }
            assert!(map.iter().eq(expected.iter()), "step {step}");
            assert!(map.keys().eq(expected.keys()));
            assert!(map.values().eq(expected.values()));
            assert_eq!(map.len(), expected.len());
            assert_eq!(map.is_empty(), expected.is_empty());
            assert_eq!(map.get(&key), expected.get(&key));
            assert_eq!(map.contains_key(&key), expected.contains_key(&key));
        }
    }
}
