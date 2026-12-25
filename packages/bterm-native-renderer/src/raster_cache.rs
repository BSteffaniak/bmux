//! Small renderer-private LRU with hashed lookup. Fingerprints accelerate lookup; equality
//! decides identity.
//!
//! Entries live in a slab and are linked twice: most recently used first, and with the other
//! entries of the same fingerprint. A lookup is one hash probe and a hit one relink, whatever
//! the number of entries.
use std::{
    collections::HashMap,
    hash::{BuildHasherDefault, Hasher},
};

/// No entry (the end of a list).
const NONE: u32 = u32::MAX;

/// Spread the bits of `hash` over the whole word (the finalizer of `MurmurHash3`): fingerprints
/// are used as hash table keys as they are.
pub(crate) const fn mix(hash: u64) -> u64 {
    let hash = (hash ^ (hash >> 33)).wrapping_mul(0xff51_afd7_ed55_8ccd);
    let hash = (hash ^ (hash >> 33)).wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    hash ^ (hash >> 33)
}

/// Fold `word` into the running hash `hash` (finish with [`mix`]).
pub(crate) const fn fold(hash: u64, word: u64) -> u64 {
    (hash.rotate_left(5) ^ word).wrapping_mul(0x517c_c1b7_2722_0a95)
}

/// Fold the bytes of `text` into `hash`, eight at a time.
pub(crate) fn fold_text(mut hash: u64, text: &str) -> u64 {
    for chunk in text.as_bytes().chunks(8) {
        let mut word = [0; 8];
        // One byte, most cells, without a copy call.
        if let [byte] = chunk {
            word[0] = *byte;
        } else {
            word[..chunk.len()].copy_from_slice(chunk);
        }
        hash = fold(hash, u64::from_le_bytes(word));
    }
    fold(hash, text.len() as u64)
}

/// Uses a fingerprint, already mixed, as its own hash.
#[derive(Default)]
pub(crate) struct FingerprintHasher(u64);

impl Hasher for FingerprintHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 = fold(self.0, u64::from(*byte));
        }
    }
    fn write_u64(&mut self, value: u64) {
        self.0 = value;
    }
}

struct Entry<K, V> {
    fingerprint: u64,
    key: K,
    value: V,
    bytes: usize,
    newer: u32,
    older: u32,
    /// The next entry with the same fingerprint.
    twin: u32,
}

/// The identity of a retained entry, valid until the next insertion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EntryId(u32);

pub(crate) struct Cache<K, V> {
    slab: Vec<Option<Entry<K, V>>>,
    free: Vec<u32>,
    /// The first entry with each fingerprint.
    index: HashMap<u64, u32, BuildHasherDefault<FingerprintHasher>>,
    newest: u32,
    oldest: u32,
    bytes: usize,
    limit: usize,
    capacity: usize,
}

impl<K, V> Cache<K, V> {
    /// What one entry costs besides its key's and value's own allocations: its slab slot, its
    /// free list slot and its index slot (kept at most seven eighths full, grown by doubling).
    pub(crate) const ENTRY_BYTES: usize = std::mem::size_of::<Option<Entry<K, V>>>()
        + std::mem::size_of::<u32>()
        + 2 * (std::mem::size_of::<(u64, u32)>() + 1);

    /// A cache holding at most `capacity` entries and `limit` bytes, allocating as it fills.
    pub(crate) fn new(limit: usize, capacity: usize) -> Self {
        Self {
            slab: Vec::new(),
            free: Vec::new(),
            index: HashMap::default(),
            newest: NONE,
            oldest: NONE,
            bytes: 0,
            limit,
            capacity: capacity.min(NONE as usize),
        }
    }

    /// Change the bounds, evicting what no longer fits.
    pub(crate) fn set_bounds(&mut self, limit: usize, capacity: usize) {
        self.limit = limit;
        self.capacity = capacity.min(NONE as usize);
        self.evict_to(self.limit, self.capacity);
    }

    fn entry(&self, id: u32) -> Option<&Entry<K, V>> {
        self.slab.get(id as usize).and_then(Option::as_ref)
    }

    fn entry_mut(&mut self, id: u32) -> Option<&mut Entry<K, V>> {
        self.slab.get_mut(id as usize).and_then(Option::as_mut)
    }

    /// Take entry `id` out of the use order.
    fn unlink(&mut self, id: u32) {
        let Some((newer, older)) = self.entry(id).map(|entry| (entry.newer, entry.older)) else {
            return;
        };
        match self.entry_mut(newer) {
            Some(entry) => entry.older = older,
            None => self.newest = older,
        }
        match self.entry_mut(older) {
            Some(entry) => entry.newer = newer,
            None => self.oldest = newer,
        }
    }

    /// Put entry `id` first in the use order.
    fn link_newest(&mut self, id: u32) {
        let older = self.newest;
        if let Some(entry) = self.entry_mut(id) {
            entry.newer = NONE;
            entry.older = older;
        }
        match self.entry_mut(older) {
            Some(entry) => entry.newer = id,
            None => self.oldest = id,
        }
        self.newest = id;
    }

    /// The entry with `fingerprint` whose key `equals` accepts, now the most recently used.
    pub(crate) fn find(
        &mut self,
        fingerprint: u64,
        equals: impl Fn(&K) -> bool,
    ) -> Option<EntryId> {
        let mut id = *self.index.get(&fingerprint)?;
        loop {
            let entry = self.entry(id)?;
            if equals(&entry.key) {
                break;
            }
            id = entry.twin;
        }
        self.touch(id);
        Some(EntryId(id))
    }

    /// The most recently used entry whose key `equals` accepts, found by scanning: for a test
    /// cheaper than a fingerprint, in a cache of few entries.
    pub(crate) fn scan(&mut self, equals: impl Fn(&K) -> bool) -> Option<EntryId> {
        let mut id = self.newest;
        while let Some(entry) = self.entry(id) {
            if equals(&entry.key) {
                self.touch(id);
                return Some(EntryId(id));
            }
            id = entry.older;
        }
        None
    }

    fn touch(&mut self, id: u32) {
        if self.newest != id {
            self.unlink(id);
            self.link_newest(id);
        }
    }

    /// The value of a retained entry.
    #[cfg(test)]
    pub(crate) fn value(&self, id: EntryId) -> Option<&V> {
        self.entry(id.0).map(|entry| &entry.value)
    }

    /// The value [`Self::insert`] just retained.
    ///
    /// # Panics
    /// When `id` is not retained, which an id fresh from [`Self::insert`] always is.
    pub(crate) fn retained(&mut self, id: EntryId) -> &mut V {
        &mut self.slab[id.0 as usize]
            .as_mut()
            .expect("the entry was just inserted")
            .value
    }

    /// The value of a retained entry, to update in place (its size must not change).
    pub(crate) fn value_mut(&mut self, id: EntryId) -> Option<&mut V> {
        self.entry_mut(id.0).map(|entry| &mut entry.value)
    }

    /// Entries held and the bytes charged for them.
    pub(crate) fn usage(&self) -> (usize, usize) {
        (self.slab.len() - self.free.len(), self.bytes)
    }

    fn evict_oldest(&mut self) -> bool {
        let id = self.oldest;
        self.unlink(id);
        let Some(entry) = self.slab.get_mut(id as usize).and_then(Option::take) else {
            return false;
        };
        self.free.push(id);
        self.bytes -= entry.bytes;
        // Out of the chain of entries sharing its fingerprint.
        if self.index.get(&entry.fingerprint) == Some(&id) {
            if entry.twin == NONE {
                self.index.remove(&entry.fingerprint);
            } else {
                self.index.insert(entry.fingerprint, entry.twin);
            }
        } else {
            let mut at = self.index.get(&entry.fingerprint).copied().unwrap_or(NONE);
            while let Some(other) = self.entry_mut(at) {
                if other.twin == id {
                    other.twin = entry.twin;
                    break;
                }
                at = other.twin;
            }
        }
        true
    }

    fn evict_to(&mut self, bytes: usize, entries: usize) {
        while self.bytes > bytes || self.usage().0 > entries {
            if !self.evict_oldest() {
                break;
            }
        }
    }

    /// Retain `value` under `key` (not already held), evicting the least recently used entries
    /// to make room. `heap_bytes` includes every owned key and value allocation. A value over
    /// the whole budget is given back, and displaces nothing.
    pub(crate) fn insert(
        &mut self,
        fingerprint: u64,
        key: K,
        value: V,
        heap_bytes: usize,
    ) -> Result<EntryId, V> {
        let bytes = heap_bytes.saturating_add(Self::ENTRY_BYTES);
        if self.capacity == 0 || bytes > self.limit {
            return Err(value);
        }
        self.evict_to(self.limit - bytes, self.capacity - 1);
        let entry = Entry {
            fingerprint,
            key,
            value,
            bytes,
            newer: NONE,
            older: NONE,
            twin: NONE,
        };
        let id = if let Some(id) = self.free.pop() {
            self.slab[id as usize] = Some(entry);
            id
        } else {
            // Below `capacity`, which fits.
            let id = u32::try_from(self.slab.len()).unwrap_or(NONE);
            self.slab.push(Some(entry));
            id
        };
        if let Some(twin) = self.index.insert(fingerprint, id)
            && let Some(entry) = self.entry_mut(id)
        {
            entry.twin = twin;
        }
        self.bytes += bytes;
        self.link_newest(id);
        Ok(EntryId(id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get<V: Copy>(cache: &mut Cache<u32, V>, fingerprint: u64, key: u32) -> Option<V> {
        let id = cache.find(fingerprint, |k| *k == key)?;
        cache.value(id).copied()
    }

    #[test]
    fn collisions_require_exact_equality_and_hits_refresh_lru() {
        let mut cache = Cache::new(4096, 2);
        cache.insert(7, 1, 10, 0).unwrap();
        cache.insert(7, 2, 20, 0).unwrap();
        assert_eq!(get(&mut cache, 7, 3), None);
        assert_eq!(get(&mut cache, 7, 1), Some(10));
        cache.insert(7, 3, 30, 0).unwrap();
        assert_eq!(get(&mut cache, 7, 2), None);
        assert_eq!(get(&mut cache, 7, 3), Some(30));
        assert_eq!(get(&mut cache, 7, 1), Some(10));
        // Evicting the last of a chain, its middle and its head keeps the others found.
        cache.set_bounds(4096, 3);
        cache.insert(7, 4, 40, 0).unwrap();
        assert_eq!(get(&mut cache, 7, 1), Some(10));
        cache.insert(7, 5, 50, 0).unwrap();
        assert_eq!(get(&mut cache, 7, 3), None);
        for (key, value) in [(1, 10), (4, 40), (5, 50)] {
            assert_eq!(get(&mut cache, 7, key), Some(value));
        }
        cache.set_bounds(4096, 1);
        assert_eq!(get(&mut cache, 7, 5), Some(50));
        assert_eq!(cache.usage().0, 1);
    }

    #[test]
    fn byte_and_entry_bounds_include_keys_and_oversize_does_not_flush() {
        let overhead = Cache::<u32, u8>::ENTRY_BYTES;
        let mut cache: Cache<u32, u8> = Cache::new(overhead + 8, 2);
        cache.insert(1, 1, 1, 8).unwrap();
        assert_eq!(cache.usage(), (1, overhead + 8));
        assert_eq!(cache.insert(2, 2, 2, 9), Err(2));
        assert_eq!(get(&mut cache, 1, 1), Some(1));
        cache.insert(2, 2, 2, 8).unwrap();
        assert_eq!(get(&mut cache, 1, 1), None);
        assert_eq!(cache.usage(), (1, overhead + 8));
        let mut disabled: Cache<u32, u8> = Cache::new(4096, 0);
        assert_eq!(disabled.insert(1, 1, 1, 0), Err(1));
        assert_eq!(disabled.usage(), (0, 0));
    }

    /// Against a plain list doing the same by scanning, over a long random run with colliding
    /// fingerprints: the same entries, the same evictions.
    #[test]
    fn matches_a_scanning_lru() {
        let mut cache: Cache<u32, u32> = Cache::new(usize::MAX, 13);
        let mut model: Vec<u32> = Vec::new();
        let mut random = 1_u64;
        for step in 0..20_000_u32 {
            random = mix(random.wrapping_add(0x9e37_79b9_7f4a_7c15));
            let key = (random % 40) as u32;
            let fingerprint = u64::from(key % 7);
            let found = get(&mut cache, fingerprint, key);
            assert_eq!(found, model.contains(&key).then_some(key), "step {step}");
            model.retain(|held| *held != key);
            model.push(key);
            if found.is_none() {
                cache.insert(fingerprint, key, key, 0).unwrap();
            }
            if model.len() > 13 {
                model.remove(0);
            }
            assert_eq!(cache.usage().0, model.len());
        }
        let scanned = cache.scan(|key| *key == model[0]).unwrap();
        assert_eq!(cache.value(scanned), Some(&model[0]));
        assert!(cache.scan(|key| *key == 1000).is_none());
    }

    #[test]
    fn text_fingerprints_tell_padding_and_length_apart() {
        let of = |text: &str| mix(fold_text(0, text));
        assert_eq!(of("abc"), of("abc"));
        assert_ne!(of("a"), of("a\0"));
        assert_ne!(of(""), of("\0"));
        assert_ne!(of("abcdefgh"), of("abcdefghi"));
    }
}
