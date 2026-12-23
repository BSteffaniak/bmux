//! A process-wide cache of compiled scripts, one per engine (its bytes are
//! the engine's own serialized code).
//!
//! Large libraries take seconds to compile; pages that load the same bundle
//! again evaluate cached code instead. Entries are keyed by the exact source
//! text (a hash finds the entry; the stored source confirms it), so a hit
//! always runs the code of identical source. The stored source is the copy the
//! engine's code keeps too ([`CodeCache::store_shared`], [`CodeCache::lookup_shared`]),
//! so a script's text is held once however many documents run it. A cache holds at most
//! [`MAX_CACHE_BYTES`] of code and sources and evicts the least recently used.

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
/// The most code and source, in bytes, a cache keeps.
pub const MAX_CACHE_BYTES: usize = 192 * 1024 * 1024;

struct Entry {
    source: Arc<str>,
    bytecode: Arc<[u8]>,
    used: u64,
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
    /// Evicts the least recently used entries until at most `bytes` remain.
    fn evict_to(&mut self, bytes: usize) {
        while self.bytes > bytes {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.used)
                .map(|(key, _)| *key)
            else {
                break;
            };
            if let Some(entry) = self.entries.remove(&oldest) {
                self.bytes -= entry.cost();
                self.by_source.remove(&address(&entry.source));
            }
        }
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
        cache.evict_to(limit);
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
        let cost = entry_cost(source.len(), bytecode.len());
        let mut cache = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if cost > cache.limit {
            return;
        }
        cache.clock += 1;
        let clock = cache.clock;
        let keep = cache.limit - cost;
        cache.evict_to(keep);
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
            },
        );
        if let Some(old) = old {
            cache.bytes -= old.cost();
            cache.by_source.remove(&address(&old.source));
        }
        cache.by_source.insert(at, key);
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

/// What an entry counts against [`MAX_CACHE_BYTES`]: its code, its source (small scripts'
/// sources are as big as their code) and its bookkeeping.
const fn entry_cost(source: usize, bytecode: usize) -> usize {
    const ENTRY_OVERHEAD: usize = 128;
    source + bytecode + ENTRY_OVERHEAD
}

impl Entry {
    fn cost(&self) -> usize {
        entry_cost(self.source.len(), self.bytecode.len())
    }
}

#[cfg(test)]
mod tests {
    use super::CodeCache;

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
