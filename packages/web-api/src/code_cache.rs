//! A process-wide cache of compiled scripts, one per engine (its bytes are
//! the engine's own serialized code).
//!
//! Large libraries take seconds to compile; pages that load the same bundle
//! again evaluate cached code instead. Entries are keyed by the exact source
//! text (a hash finds the entry; the stored source confirms it), so a hit
//! always runs the code of identical source. The stored source is the copy the
//! engine's code keeps too ([`CodeCache::store_shared`], [`CodeCache::lookup_shared`]),
//! so a script's text is held once however many documents run it. What an engine makes of an
//! entry's bytes for later loads (its decoded code) is kept with them ([`CodeCache::keep`]). A
//! cache holds at most [`MAX_CACHE_BYTES`] of code, sources and what is kept with them, and
//! evicts the least recently used.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

/// Sources shorter than this are compiled every time by `QuickJS`.
#[cfg(feature = "quickjs")]
pub const MIN_CACHED_SOURCE: usize = 16 * 1024;
/// Sources shorter than this are compiled every time by `bmux_js`: compiling costs some 300
/// instructions a byte and a cache hit a few (hashing and comparing the source), so only the
/// tiniest scripts are left out (an inline handler, a one-line bootstrap).
#[cfg(feature = "bmux_js")]
pub const MIN_CACHED_BMUX_JS_SOURCE: usize = 256;
/// The most code (with what is kept with it) and source, in bytes, a cache keeps.
pub const MAX_CACHE_BYTES: usize = 192 * 1024 * 1024;

struct Entry {
    source: Arc<str>,
    bytecode: Arc<[u8]>,
    used: u64,
    /// What the engine keeps with the bytes for later loads ([`CodeCache::keep`]). Declared
    /// after them, so it is dropped after them.
    #[cfg(any(feature = "bmux_js", test))]
    kept: Option<Box<dyn Kept>>,
    /// What the entry counts against the bound: its cost when last counted.
    counted: usize,
}

/// What an engine keeps with an entry's bytes ([`CodeCache::keep`]): it lives and goes with
/// them, and counts against the cache's bound.
pub trait Kept: Send + Sync {
    /// The bytes it takes now.
    fn bytes(&self) -> usize;
    /// The part that stays when the rest does not fit in the bound.
    #[cfg(any(feature = "bmux_js", test))]
    fn trimmed(&self) -> Box<dyn Kept>;
}

struct Inner {
    entries: BTreeMap<(u64, usize), Entry>,
    /// Each entry's key by the address of its copy of the source (which code loaded from it
    /// keeps): [`CodeCache::latest_shared`] finds an entry without reading the text.
    by_source: BTreeMap<usize, (u64, usize)>,
    bytes: usize,
    clock: u64,
    /// The most bytes it keeps ([`MAX_CACHE_BYTES`] unless made smaller for a test).
    limit: usize,
}

impl Inner {
    /// Evicts the least recently used entries until at most `bytes` remain, returning them to
    /// be freed once the lock is released (what they keep can be large).
    #[must_use]
    fn evict_to(&mut self, bytes: usize) -> Vec<Entry> {
        let mut evicted = Vec::new();
        while self.bytes > bytes {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.used)
                .map(|(key, _)| *key)
            else {
                break;
            };
            evicted.extend(self.remove(oldest));
        }
        evicted
    }

    fn remove(&mut self, key: (u64, usize)) -> Option<Entry> {
        let entry = self.entries.remove(&key)?;
        self.bytes -= entry.counted;
        self.by_source.remove(&address(&entry.source));
        Some(entry)
    }

    /// Counts the entry at `key` as it is now and keeps within the bound: what it keeps is
    /// trimmed when the entry alone would not fit (the entry goes when it still does not),
    /// then the least recently used entries go. Returns what to free outside the lock.
    #[cfg(any(feature = "bmux_js", test))]
    #[must_use]
    fn recount(&mut self, key: (u64, usize)) -> (Option<Box<dyn Kept>>, Vec<Entry>) {
        let limit = self.limit;
        let Some(entry) = self.entries.get_mut(&key) else {
            return (None, Vec::new());
        };
        let trimmed = if entry.cost() > limit
            && let Some(kept) = &entry.kept
        {
            let rest = kept.trimmed();
            entry.kept.replace(rest)
        } else {
            None
        };
        let cost = entry.cost();
        self.bytes = self.bytes - entry.counted + cost;
        entry.counted = cost;
        let mut freed = Vec::new();
        if cost > limit {
            freed.extend(self.remove(key));
        }
        freed.extend(self.evict_to(limit));
        (trimmed, freed)
    }
}

/// One engine's cache.
pub struct CodeCache(Mutex<Inner>);

impl Default for CodeCache {
    fn default() -> Self {
        Self::with_limit(MAX_CACHE_BYTES)
    }
}

/// The entry key of `source`: a fast hash of its bytes, and its length. The stored source
/// confirms every hit, so a collision costs only a miss; a cryptographic hash would cost
/// every document a full `SipHash` of the 250 KB prelude.
fn key(source: &str) -> (u64, usize) {
    const K: u64 = 0x517C_C1B7_2722_0A95;
    let bytes = source.as_bytes();
    let mix = |h: u64, word: u64| (h.rotate_left(5) ^ word).wrapping_mul(K);
    let (words, rest) = bytes.as_chunks::<8>();
    let mut h = words
        .iter()
        .fold(bytes.len() as u64, |h, w| mix(h, u64::from_le_bytes(*w)));
    let mut tail = [0u8; 8];
    tail[..rest.len()].copy_from_slice(rest);
    h = mix(h, u64::from_le_bytes(tail));
    (h, bytes.len())
}

impl CodeCache {
    /// A cache keeping at most `limit` bytes (see [`entry_cost`]).
    #[must_use]
    pub const fn with_limit(limit: usize) -> Self {
        Self(Mutex::new(Inner {
            entries: BTreeMap::new(),
            by_source: BTreeMap::new(),
            bytes: 0,
            clock: 0,
            limit,
        }))
    }

    /// Keeps at most `limit` bytes from now on, evicting the least recently used entries
    /// over it now.
    #[cfg(any(feature = "bmux_js", test))]
    pub fn set_limit(&self, limit: usize) {
        let mut cache = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        cache.limit = limit;
        let evicted = cache.evict_to(limit);
        drop(cache);
        drop(evicted);
    }

    /// The most bytes the cache keeps.
    #[cfg(any(feature = "bmux_js", test))]
    pub fn limit(&self) -> usize {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).limit
    }

    /// The cached code of `source`.
    pub fn lookup(&self, source: &str) -> Option<Arc<[u8]>> {
        self.lookup_shared(source).map(|(bytecode, _)| bytecode)
    }

    /// The cached code of `source` and the cache's copy of the source (which code loaded
    /// from it keeps instead of another copy).
    pub fn lookup_shared(&self, source: &str) -> Option<(Arc<[u8]>, Arc<str>)> {
        let mut cache = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        cache.clock += 1;
        let clock = cache.clock;
        let entry = cache.entries.get_mut(&key(source))?;
        if &*entry.source != source {
            return None;
        }
        entry.used = clock;
        let found = (Arc::clone(&entry.bytecode), Arc::clone(&entry.source));
        drop(cache);
        Some(found)
    }

    /// Caches `bytecode` as the compiled code of `source`.
    pub fn store(&self, source: &str, bytecode: Vec<u8>) {
        self.store_shared(&Arc::from(source), bytecode);
    }

    /// [`CodeCache::store`] keeping `source` itself (the runtime's copy) as the entry's source.
    pub fn store_shared(&self, source: &Arc<str>, bytecode: Vec<u8>) {
        self.store_blob(source, bytecode.into());
    }

    /// [`CodeCache::store_shared`] keeping `bytecode`'s buffer itself, which lookups hand out
    /// again (the engine may know things about that very buffer, such as what it checked).
    pub fn store_blob(&self, source: &Arc<str>, bytecode: Arc<[u8]>) {
        self.store_keeping(source, bytecode, None);
    }

    /// [`CodeCache::store_blob`] with what is kept with the bytes from the start.
    pub fn store_keeping(
        &self,
        source: &Arc<str>,
        bytecode: Arc<[u8]>,
        kept: Option<Box<dyn Kept>>,
    ) {
        let cost =
            entry_cost(source.len(), bytecode.len()) + kept.as_ref().map_or(0, |k| k.bytes());
        let mut cache = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if cost > cache.limit {
            drop(cache);
            // (The bytes first, see `Entry::kept`.)
            drop(bytecode);
            drop(kept);
            return;
        }
        cache.clock += 1;
        let clock = cache.clock;
        let keep = cache.limit - cost;
        let evicted = cache.evict_to(keep);
        cache.bytes += cost;
        // Code offered again for the same source keeps the stored copy of the source.
        let key = key(source);
        let shared = cache
            .entries
            .get(&key)
            .filter(|e| *e.source == **source)
            .map(|e| Arc::clone(&e.source));
        let source = shared.unwrap_or_else(|| Arc::clone(source));
        let at = address(&source);
        let old = cache.entries.insert(
            key,
            Entry {
                source,
                bytecode,
                used: clock,
                #[cfg(any(feature = "bmux_js", test))]
                kept,
                counted: cost,
            },
        );
        if let Some(old) = &old {
            cache.bytes -= old.counted;
            cache.by_source.remove(&address(&old.source));
        }
        cache.by_source.insert(at, key);
        drop(cache);
        // Freed outside the lock (kept code can be a large tree).
        drop((old, evicted));
    }

    /// The latest code stored for the source whose cache copy `source` is (handed out by
    /// [`CodeCache::lookup_shared`]), found by that copy's address: `None` once the entry is
    /// gone or holds another copy.
    #[cfg(any(feature = "bmux_js", test))]
    pub fn latest_shared(&self, source: &Arc<str>) -> Option<Arc<[u8]>> {
        let cache = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = cache
            .by_source
            .get(&address(source))
            .and_then(|key| cache.entries.get(key))
            .filter(|entry| Arc::ptr_eq(&entry.source, source))
            .map(|entry| Arc::clone(&entry.bytecode));
        drop(cache);
        entry
    }

    /// Keeps `kept` with the entry whose copy of the source `source` is
    /// ([`CodeCache::lookup_shared`]) while that entry holds `bytecode` (the buffer it was made
    /// from), replacing what was kept, and counts it against the bound.
    #[cfg(any(feature = "bmux_js", test))]
    pub fn keep(&self, source: &Arc<str>, bytecode: &Arc<[u8]>, kept: Box<dyn Kept>) {
        let mut cache = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(key) = cache.by_source.get(&address(source)).copied() else {
            return;
        };
        let Some(entry) = cache
            .entries
            .get_mut(&key)
            .filter(|e| Arc::ptr_eq(&e.bytecode, bytecode))
        else {
            return;
        };
        let old = entry.kept.replace(kept);
        let freed = cache.recount(key);
        drop(cache);
        // Freed outside the lock (kept code can be a large tree).
        drop((old, freed));
    }

    /// Counts again what is kept with the entry whose copy of the source `source` is
    /// ([`Kept::bytes`] may have grown).
    #[cfg(any(feature = "bmux_js", test))]
    pub fn recount(&self, source: &Arc<str>) {
        let mut cache = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(key) = cache.by_source.get(&address(source)).copied() else {
            return;
        };
        let freed = cache.recount(key);
        drop(cache);
        drop(freed);
    }

    /// The bytes the cache holds (code, sources and per-entry overhead, as its bound counts
    /// them).
    #[cfg(any(feature = "bmux_js", test))]
    pub fn bytes(&self) -> usize {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).bytes
    }
}

/// The address of a copy of a source (an entry's key in `Inner::by_source`).
fn address(source: &Arc<str>) -> usize {
    Arc::as_ptr(source).cast::<u8>().addr()
}

/// What an entry counts against [`MAX_CACHE_BYTES`] besides what is kept with it: its code,
/// its source (small scripts' sources are as big as their code) and its bookkeeping.
const fn entry_cost(source: usize, bytecode: usize) -> usize {
    const ENTRY_OVERHEAD: usize = 128;
    source + bytecode + ENTRY_OVERHEAD
}

#[cfg(any(feature = "bmux_js", test))]
impl Entry {
    /// What the entry takes now.
    fn cost(&self) -> usize {
        entry_cost(self.source.len(), self.bytecode.len())
            + self.kept.as_ref().map_or(0, |kept| kept.bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::CodeCache;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    fn page(i: usize) -> String {
        format!("var page{i} = {i}; /* {} */", "x".repeat(300))
    }

    #[test]
    fn many_distinct_small_scripts_stay_within_the_bound() {
        const LIMIT: usize = 64 * 1024;
        let cache = CodeCache::with_limit(LIMIT);
        for i in 0..1000 {
            cache.store(&page(i), vec![0; 400]);
            assert!(
                cache.bytes() <= LIMIT,
                "{} bytes after {i} pages",
                cache.bytes()
            );
        }
        // The least recently used went first.
        assert!(cache.lookup(&page(999)).is_some());
        assert!(cache.lookup(&page(0)).is_none());
        // Code offered again for a source replaces its entry instead of adding one.
        let before = cache.bytes();
        cache.store(&page(999), vec![0; 400]);
        assert!(cache.bytes() <= before);
    }

    /// What an engine keeps: its bytes now, how many stay when trimmed, and whether it lives.
    struct Tree(Arc<AtomicUsize>, usize);

    impl super::Kept for Tree {
        fn bytes(&self) -> usize {
            self.0.load(Relaxed)
        }

        fn trimmed(&self) -> Box<dyn super::Kept> {
            Box::new(Self(Arc::new(AtomicUsize::new(self.1)), self.1))
        }
    }

    /// A tree of `bytes`, of which `trimmed` stay when trimmed, and its size (its one other
    /// reference: the count tells whether the tree lives).
    fn tree(bytes: usize, trimmed: usize) -> (Box<dyn super::Kept>, Arc<AtomicUsize>) {
        let size = Arc::new(AtomicUsize::new(bytes));
        (Box::new(Tree(Arc::clone(&size), trimmed)), size)
    }

    fn lives(size: &Arc<AtomicUsize>) -> bool {
        Arc::strong_count(size) > 1
    }

    #[test]
    fn kept_code_counts_against_the_bound_and_goes_with_its_entry() {
        const LIMIT: usize = 64 * 1024;
        let cache = CodeCache::with_limit(LIMIT);
        cache.store(&page(0), vec![0; 400]);
        let (bytes, source) = cache.lookup_shared(&page(0)).unwrap();
        let before = cache.bytes();
        let (first, first_size) = tree(10_000, 0);
        cache.keep(&source, &bytes, first);
        assert_eq!(cache.bytes(), before + 10_000);
        // Grown since: counted as it is now once counted again, not twice.
        first_size.store(12_000, Relaxed);
        cache.recount(&source);
        assert_eq!(cache.bytes(), before + 12_000);
        // Kept again: the latest replaces it.
        let (second, second_size) = tree(11_000, 0);
        cache.keep(&source, &bytes, second);
        assert_eq!(cache.bytes(), before + 11_000);
        assert!(!lives(&first_size));
        // Bytes the entry does not hold keep nothing.
        let (other, other_size) = tree(1, 0);
        cache.keep(&source, &Arc::from(vec![1u8; 400]), other);
        assert_eq!(cache.bytes(), before + 11_000);
        assert!(!lives(&other_size));
        // Other bytes replace the entry's: what was kept goes with the old ones.
        cache.store(&page(0), vec![1; 400]);
        assert_eq!(cache.bytes(), before);
        assert!(!lives(&second_size));
        // Evicted with its entry.
        let (bytes, source) = cache.lookup_shared(&page(0)).unwrap();
        let (third, third_size) = tree(1_000, 0);
        cache.keep(&source, &bytes, third);
        assert!(lives(&third_size));
        for i in 1..200 {
            cache.store(&page(i), vec![0; 400]);
            assert!(cache.bytes() <= LIMIT);
        }
        assert!(cache.lookup(&page(0)).is_none());
        assert!(!lives(&third_size));
    }

    #[test]
    fn kept_code_over_the_bound_is_trimmed_and_growth_evicts_others() {
        const LIMIT: usize = 64 * 1024;
        let cache = CodeCache::with_limit(LIMIT);
        cache.store(&page(0), vec![0; 400]);
        let (bytes, source) = cache.lookup_shared(&page(0)).unwrap();
        let before = cache.bytes();
        // Too big to fit even alone: only the part that stays is kept.
        let (big, big_size) = tree(LIMIT, 100);
        cache.keep(&source, &bytes, big);
        assert_eq!(cache.bytes(), before + 100);
        assert!(!lives(&big_size));
        // Even that does not fit: the entry goes.
        let (huge, _) = tree(LIMIT, LIMIT);
        cache.keep(&source, &bytes, huge);
        assert_eq!(cache.bytes(), 0);
        assert!(cache.lookup(&page(0)).is_none());
        // Growing evicts the others, least recently used first.
        cache.store(&page(1), vec![0; 400]);
        cache.store(&page(2), vec![0; 400]);
        cache.store(&page(3), vec![0; 400]);
        let (bytes, source) = cache.lookup_shared(&page(3)).unwrap();
        let (grows, size) = tree(10, 0);
        cache.keep(&source, &bytes, grows);
        size.store(LIMIT - 2 * before, Relaxed);
        cache.recount(&source);
        assert!(cache.bytes() <= LIMIT);
        assert!(cache.lookup(&page(1)).is_none());
        assert!(cache.lookup(&page(2)).is_some());
        assert!(lives(&size));
        // A bound of nothing keeps nothing.
        cache.set_limit(0);
        assert_eq!(cache.bytes(), 0);
        assert!(!lives(&size));
        let (none, none_size) = tree(1, 0);
        cache.keep(&source, &bytes, none);
        cache.recount(&source);
        assert_eq!(cache.bytes(), 0);
        assert!(!lives(&none_size));
    }

    #[test]
    fn a_smaller_limit_evicts_down_to_it_and_bounds_later_stores() {
        let cache = CodeCache::with_limit(64 * 1024);
        for i in 0..50 {
            cache.store(&page(i), vec![0; 400]);
        }
        assert!(cache.bytes() > 8 * 1024);
        cache.set_limit(8 * 1024);
        assert_eq!(cache.limit(), 8 * 1024);
        assert!(cache.bytes() <= 8 * 1024);
        // The most recently used stayed.
        assert!(cache.lookup(&page(49)).is_some());
        assert!(cache.lookup(&page(0)).is_none());
        for i in 50..100 {
            cache.store(&page(i), vec![0; 400]);
            assert!(cache.bytes() <= 8 * 1024);
        }
        // Zero keeps nothing.
        cache.set_limit(0);
        assert_eq!(cache.bytes(), 0);
        cache.store(&page(1), vec![0; 400]);
        assert!(cache.lookup(&page(1)).is_none());
    }

    #[test]
    fn the_latest_code_is_found_by_the_shared_source() {
        let cache = CodeCache::with_limit(4096);
        cache.store(&page(1), vec![1; 100]);
        let (_, shared) = cache.lookup_shared(&page(1)).unwrap();
        // Offered again with another copy of the text: the entry keeps its own copy.
        cache.store(&page(1), vec![2; 100]);
        assert_eq!(cache.latest_shared(&shared).unwrap()[0], 2);
        // Another copy of the same text is not the entry's.
        let other: std::sync::Arc<str> = page(1).into();
        assert!(cache.latest_shared(&other).is_none());
        // An entry evicted is not found.
        for i in 2..20 {
            cache.store(&page(i), vec![0; 400]);
        }
        assert!(cache.lookup(&page(1)).is_none());
        assert!(cache.latest_shared(&shared).is_none());
    }
}
