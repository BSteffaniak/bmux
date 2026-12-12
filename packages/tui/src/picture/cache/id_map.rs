//! A map keyed by [`LayoutId`] that finds an identity by a fixed-key hash of its text first, so
//! a lookup compares integers down the tree and the identity's text once, instead of comparing
//! texts at every level (the picture cache looks every painted component up each frame).
//!
//! Iteration is in hash order, which is the same in every process (the hash has a fixed key);
//! nothing the cache does depends on it (eviction sorts explicitly).

use std::collections::BTreeMap;
use std::hash::Hasher;

use crate::component::LayoutId;
use crate::fingerprint::Fingerprint;

/// Identities sharing one hash: almost always one.
#[derive(Debug)]
struct Bucket<V> {
    first: (LayoutId, V),
    rest: Vec<(LayoutId, V)>,
}

#[derive(Debug)]
pub(super) struct IdMap<V> {
    buckets: BTreeMap<u64, Bucket<V>>,
    len: usize,
}

impl<V> Default for IdMap<V> {
    fn default() -> Self {
        Self::new()
    }
}

fn hash(id: &LayoutId) -> u64 {
    let mut state = Fingerprint::new();
    state.write(id.as_str().as_bytes());
    state.finish()
}

impl<V> IdMap<V> {
    pub(super) const fn new() -> Self {
        Self {
            buckets: BTreeMap::new(),
            len: 0,
        }
    }

    pub(super) const fn len(&self) -> usize {
        self.len
    }

    pub(super) fn clear(&mut self) {
        self.buckets.clear();
        self.len = 0;
    }

    pub(super) fn get(&self, id: &LayoutId) -> Option<&V> {
        let bucket = self.buckets.get(&hash(id))?;
        if bucket.first.0 == *id {
            return Some(&bucket.first.1);
        }
        bucket
            .rest
            .iter()
            .find(|(other, _)| other == id)
            .map(|(_, value)| value)
    }

    pub(super) fn get_mut(&mut self, id: &LayoutId) -> Option<&mut V> {
        let bucket = self.buckets.get_mut(&hash(id))?;
        if bucket.first.0 == *id {
            return Some(&mut bucket.first.1);
        }
        bucket
            .rest
            .iter_mut()
            .find(|(other, _)| other == id)
            .map(|(_, value)| value)
    }

    /// The value of `id`, inserted with `make` when there is none.
    pub(super) fn get_or_insert_with(&mut self, id: &LayoutId, make: impl FnOnce() -> V) -> &mut V {
        let (bucket, inserted) = match self.buckets.entry(hash(id)) {
            std::collections::btree_map::Entry::Vacant(vacant) => (
                vacant.insert(Bucket {
                    first: (id.clone(), make()),
                    rest: Vec::new(),
                }),
                true,
            ),
            std::collections::btree_map::Entry::Occupied(occupied) => {
                let bucket = occupied.into_mut();
                if bucket.first.0 == *id {
                    return &mut bucket.first.1;
                }
                if let Some(index) = bucket.rest.iter().position(|(other, _)| other == id) {
                    return &mut bucket.rest[index].1;
                }
                bucket.rest.push((id.clone(), make()));
                self.len += 1;
                return &mut bucket.rest.last_mut().expect("just pushed").1;
            }
        };
        if inserted {
            self.len += 1;
        }
        &mut bucket.first.1
    }

    pub(super) fn remove(&mut self, id: &LayoutId) -> Option<V> {
        let key = hash(id);
        let bucket = self.buckets.get_mut(&key)?;
        let value = if bucket.first.0 == *id {
            match bucket.rest.pop() {
                Some(last) => std::mem::replace(&mut bucket.first, last).1,
                None => self.buckets.remove(&key)?.first.1,
            }
        } else {
            let index = bucket.rest.iter().position(|(other, _)| other == id)?;
            bucket.rest.swap_remove(index).1
        };
        self.len -= 1;
        Some(value)
    }

    /// Keep the values `keep` says to, dropping the rest.
    pub(super) fn retain(&mut self, mut keep: impl FnMut(&LayoutId, &mut V) -> bool) {
        let mut removed = 0;
        self.buckets.retain(|_, bucket| {
            let before = bucket.rest.len();
            bucket.rest.retain_mut(|(id, value)| keep(id, value));
            removed += before - bucket.rest.len();
            if keep(&bucket.first.0, &mut bucket.first.1) {
                return true;
            }
            removed += 1;
            match bucket.rest.pop() {
                Some(last) => {
                    bucket.first = last;
                    true
                }
                None => false,
            }
        });
        self.len -= removed;
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&LayoutId, &V)> {
        self.buckets.values().flat_map(|bucket| {
            std::iter::once((&bucket.first.0, &bucket.first.1))
                .chain(bucket.rest.iter().map(|(id, value)| (id, value)))
        })
    }
}

impl<V> std::ops::Index<&LayoutId> for IdMap<V> {
    type Output = V;

    fn index(&self, id: &LayoutId) -> &V {
        self.get(id).expect("an entry for the identity")
    }
}

#[cfg(test)]
mod tests {
    use super::IdMap;
    use crate::component::LayoutId;

    #[test]
    fn identities_sharing_a_bucket_are_kept_apart() {
        let mut map = IdMap::new();
        let ids: Vec<LayoutId> = (0..40).map(|i| LayoutId::new(format!("row/{i}"))).collect();
        for (value, id) in ids.iter().enumerate() {
            *map.get_or_insert_with(id, || 0) = value;
        }
        assert_eq!(map.len(), 40);
        // Force collisions through the bucket's overflow by hand.
        let bucket = map.buckets.values_mut().next().expect("a bucket");
        bucket.rest.push((LayoutId::new("extra"), 99));
        map.len += 1;
        let extra = LayoutId::new("extra");
        assert_eq!(map.iter().filter(|(id, _)| **id == extra).count(), 1);
        map.retain(|id, value| *id != ids[3] && *value != 5);
        assert_eq!(map.len(), 39);
        assert!(map.get(&ids[3]).is_none() && map.get(&ids[5]).is_none());
        for (value, id) in ids.iter().enumerate().filter(|(v, _)| *v != 3 && *v != 5) {
            assert_eq!(map.get(id), Some(&value));
        }
        assert_eq!(map.remove(&ids[7]), Some(7));
        assert_eq!(map.remove(&ids[7]), None);
        assert_eq!(map.len(), 38);
        assert_eq!(map.iter().count(), 38);
    }
}
