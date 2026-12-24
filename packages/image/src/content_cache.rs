//! Image contents kept for the clients that fetch them, each compressed once however many ask.
//!
//! A content is some image's raw bytes, and its [`ContentId`] is never given to other bytes, so
//! whoever holds a content under an id may keep using it. The cache keeps contents, raw and
//! compressed, up to a limit in bytes; past it the piece used longest ago goes first. An id
//! outlives what is kept of it: whoever still has the bytes hands them in again.

use bmux_attach_image_protocol::CompressionId;
use bmux_ipc::compression::{CompressionCodec, CompressionHint, compress_if_worthwhile};
use std::collections::BTreeMap;
use switchy_thread::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Names one content of one cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ContentId(pub u64);

/// How a client wants a content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ContentEncoding {
    Raw,
    Lz4,
    /// At this level.
    Zstd(i32),
}

impl ContentEncoding {
    fn codec(self) -> Option<Box<dyn CompressionCodec>> {
        match self {
            #[cfg(feature = "compression-lz4")]
            Self::Lz4 => Some(Box::new(bmux_ipc::compression::Lz4Codec::new())),
            #[cfg(feature = "compression-zstd")]
            Self::Zstd(level) => Some(Box::new(bmux_ipc::compression::ZstdCodec::with_level(
                level,
            ))),
            #[allow(unreachable_patterns)] // With both codecs compiled in, only `Raw` is left.
            _ => None,
        }
    }
}

/// A content as a client gets it: raw when compressing it saves nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedContent {
    pub compression: CompressionId,
    pub bytes: Arc<[u8]>,
}

/// What each kept piece counts at least, so pieces that hold no bytes are bounded too.
const PIECE_COST: usize = 256;

type PieceKey = (ContentId, ContentEncoding);

/// Compressed bytes once they are made; `Some(None)` when compressing saves nothing. Locked
/// while they are made, so whoever wants the same ones meanwhile waits for them.
type Slot = Arc<Mutex<Option<Option<EncodedContent>>>>;

#[derive(Debug)]
enum Piece {
    Raw { bytes: Arc<[u8]>, fingerprint: u64 },
    Compressed(Slot),
}

#[derive(Debug)]
struct Kept {
    piece: Piece,
    /// Bytes counted against the limit.
    cost: usize,
    /// The turn it was last used in.
    used: u64,
}

#[derive(Debug, Default)]
struct State {
    kept: BTreeMap<PieceKey, Kept>,
    /// The same pieces, the one used longest ago first.
    by_use: BTreeMap<u64, PieceKey>,
    /// Contents whose raw bytes are kept, by fingerprint and length.
    by_content: BTreeMap<(u64, usize), Vec<ContentId>>,
    cost: usize,
    turn: u64,
    last_id: u64,
}

/// See the [module documentation](self).
#[derive(Debug)]
pub struct ContentCache {
    limit: usize,
    state: Mutex<State>,
}

impl ContentCache {
    /// A cache that keeps at most `limit` bytes.
    #[must_use]
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            state: Mutex::default(),
        }
    }

    /// The id of `raw`: the one these bytes already have if they are kept, else a new one.
    ///
    /// `fingerprint` only finds candidates, whose bytes are compared: programs choose the
    /// images they show, so equal fingerprints prove nothing.
    #[must_use]
    pub fn intern(&self, raw: &Arc<[u8]>, fingerprint: u64) -> ContentId {
        let mut state = self.state();
        // Clones of the candidates' pointers: a long comparison must not hold the others up.
        let candidates = state.with_content(fingerprint, raw.len());
        drop(state);
        let known = candidates
            .iter()
            .find(|(_, bytes)| Arc::ptr_eq(bytes, raw) || **bytes == **raw)
            .map(|(id, _)| *id);
        state = self.state();
        let id = known.unwrap_or_else(|| {
            state.last_id += 1;
            ContentId(state.last_id)
        });
        state.keep_raw(id, raw, fingerprint, self.limit);
        id
    }

    /// Content `id` as `encoding`, or `None` when its raw bytes are neither kept nor supplied.
    /// Compresses it if nobody did yet, which takes a while: not for an async task's thread.
    ///
    /// `supply` gives the raw bytes and their fingerprint if the cache no longer has them.
    pub fn get(
        &self,
        id: ContentId,
        encoding: ContentEncoding,
        supply: impl FnOnce() -> Option<(Arc<[u8]>, u64)>,
    ) -> Option<EncodedContent> {
        let mut supply = Some(supply);
        let mut raw = || {
            if let Some(raw) = self.state().raw(id) {
                return Some(raw);
            }
            let (raw, fingerprint) = supply.take()?()?;
            self.state().keep_raw(id, &raw, fingerprint, self.limit);
            Some(raw)
        };
        let uncompressed = |bytes| EncodedContent {
            compression: CompressionId::None,
            bytes,
        };
        let Some(codec) = encoding.codec() else {
            return raw().map(uncompressed);
        };
        let key = (id, encoding);
        let slot = self.state().slot(key);
        let mut made = slot.lock().unwrap_or_else(PoisonError::into_inner);
        if made.is_none() {
            let Some(raw) = raw() else {
                drop(made);
                self.state().forget_unmade(key, &slot);
                return None;
            };
            let (bytes, compression) =
                compress_if_worthwhile(Some(&*codec), &raw, CompressionHint::BulkPayload);
            let compressed = (compression != CompressionId::None).then(|| EncodedContent {
                compression,
                bytes: bytes.into(),
            });
            let cost = compressed.as_ref().map_or(0, |it| it.bytes.len());
            *made = Some(compressed.clone());
            drop(made);
            self.state().charge(key, &slot, cost, self.limit);
            return Some(compressed.unwrap_or_else(|| uncompressed(raw)));
        }
        let compressed = made.clone().flatten();
        drop(made);
        compressed.or_else(|| raw().map(uncompressed))
    }

    /// Bytes counted against the limit now.
    #[must_use]
    pub fn cost(&self) -> usize {
        self.state().cost
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl State {
    fn with_content(&self, fingerprint: u64, len: usize) -> Vec<(ContentId, Arc<[u8]>)> {
        let ids = self.by_content.get(&(fingerprint, len));
        ids.into_iter()
            .flatten()
            .filter_map(
                |id| match &self.kept.get(&(*id, ContentEncoding::Raw))?.piece {
                    Piece::Raw { bytes, .. } => Some((*id, Arc::clone(bytes))),
                    Piece::Compressed(_) => None,
                },
            )
            .collect()
    }

    fn raw(&mut self, id: ContentId) -> Option<Arc<[u8]>> {
        let key = (id, ContentEncoding::Raw);
        self.touch(key);
        match &self.kept.get(&key)?.piece {
            Piece::Raw { bytes, .. } => Some(Arc::clone(bytes)),
            Piece::Compressed(_) => None,
        }
    }

    /// Keep `raw`, unless it alone is over the limit: nothing makes room for that.
    fn keep_raw(&mut self, id: ContentId, raw: &Arc<[u8]>, fingerprint: u64, limit: usize) {
        let key = (id, ContentEncoding::Raw);
        if self.kept.contains_key(&key) {
            self.touch(key);
            return;
        }
        let cost = raw.len().max(PIECE_COST);
        if cost > limit {
            return;
        }
        let piece = Piece::Raw {
            bytes: Arc::clone(raw),
            fingerprint,
        };
        self.by_content
            .entry((fingerprint, raw.len()))
            .or_default()
            .push(id);
        self.insert(key, piece, cost);
        self.make_room(limit);
    }

    fn slot(&mut self, key: PieceKey) -> Slot {
        self.touch(key);
        if let Some(Kept {
            piece: Piece::Compressed(slot),
            ..
        }) = self.kept.get(&key)
        {
            return Arc::clone(slot);
        }
        let slot = Slot::default();
        self.insert(key, Piece::Compressed(Arc::clone(&slot)), 0);
        slot
    }

    /// Count what was made in `slot`, or drop it when it alone is over the limit.
    fn charge(&mut self, key: PieceKey, slot: &Slot, bytes: usize, limit: usize) {
        if !self.holds(key, slot) {
            return;
        }
        let cost = bytes.max(PIECE_COST);
        if cost > limit {
            self.remove(key);
            return;
        }
        if let Some(kept) = self.kept.get_mut(&key) {
            kept.cost = cost;
            self.cost += cost;
        }
        self.touch(key);
        self.make_room(limit);
    }

    fn forget_unmade(&mut self, key: PieceKey, slot: &Slot) {
        if self.holds(key, slot) && self.kept.get(&key).is_some_and(|kept| kept.cost == 0) {
            self.remove(key);
        }
    }

    fn holds(&self, key: PieceKey, slot: &Slot) -> bool {
        matches!(
            self.kept.get(&key),
            Some(Kept { piece: Piece::Compressed(kept), .. }) if Arc::ptr_eq(kept, slot)
        )
    }

    fn insert(&mut self, key: PieceKey, piece: Piece, cost: usize) {
        self.turn += 1;
        self.cost += cost;
        self.by_use.insert(self.turn, key);
        let used = self.turn;
        self.kept.insert(key, Kept { piece, cost, used });
    }

    fn touch(&mut self, key: PieceKey) {
        if let Some(kept) = self.kept.get_mut(&key) {
            self.turn += 1;
            self.by_use.remove(&kept.used);
            kept.used = self.turn;
            self.by_use.insert(self.turn, key);
        }
    }

    /// Drop the pieces used longest ago until the rest fit. One still being made costs nothing
    /// yet and stays, or it would be made twice.
    fn make_room(&mut self, limit: usize) {
        while self.cost > limit {
            let oldest = self
                .by_use
                .values()
                .find(|key| self.kept.get(key).is_some_and(|kept| kept.cost > 0))
                .copied();
            let Some(oldest) = oldest else { return };
            self.remove(oldest);
        }
    }

    fn remove(&mut self, key: PieceKey) {
        let Some(kept) = self.kept.remove(&key) else {
            return;
        };
        self.by_use.remove(&kept.used);
        self.cost -= kept.cost;
        if let Piece::Raw { bytes, fingerprint } = kept.piece {
            let content = (fingerprint, bytes.len());
            if let Some(ids) = self.by_content.get_mut(&content) {
                ids.retain(|id| *id != key.0);
                if ids.is_empty() {
                    self.by_content.remove(&content);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(byte: u8, len: usize) -> Arc<[u8]> {
        vec![byte; len].into()
    }

    fn gone() -> Option<(Arc<[u8]>, u64)> {
        None
    }

    fn raw(cache: &ContentCache, id: ContentId) -> Option<Arc<[u8]>> {
        cache
            .get(id, ContentEncoding::Raw, gone)
            .map(|content| content.bytes)
    }

    #[test]
    fn equal_bytes_share_an_id_and_equal_fingerprints_do_not() {
        let cache = ContentCache::new(1 << 20);
        let first = cache.intern(&image(1, 5000), 7);
        assert_eq!(cache.intern(&image(1, 5000), 7), first);
        let collision = cache.intern(&image(2, 5000), 7);
        assert_ne!(collision, first);
        assert_eq!(raw(&cache, first), Some(image(1, 5000)));
        assert_eq!(raw(&cache, collision), Some(image(2, 5000)));
        assert_eq!(cache.cost(), 10_000);
    }

    #[test]
    fn the_content_used_longest_ago_goes_first_and_its_id_is_not_reused() {
        let cache = ContentCache::new(3000);
        let ids: Vec<_> = (0..3).map(|n| cache.intern(&image(n, 1000), 1)).collect();
        raw(&cache, ids[0]);
        let newest = cache.intern(&image(3, 1000), 1);
        assert_eq!(raw(&cache, ids[1]), None);
        for id in [ids[0], ids[2], newest] {
            assert!(raw(&cache, id).is_some());
        }
        assert_eq!(cache.cost(), 3000);
        assert!(!ids.contains(&cache.intern(&image(1, 1000), 1)));
    }

    #[test]
    fn a_content_over_the_limit_is_served_and_displaces_nothing() {
        let cache = ContentCache::new(3000);
        let small = cache.intern(&image(1, 1000), 1);
        let big = image(2, 3001);
        let id = cache.intern(&big, 2);
        assert_eq!(cache.cost(), 1000);
        assert_eq!(raw(&cache, id), None);
        let served = cache.get(id, ContentEncoding::Raw, || Some((Arc::clone(&big), 2)));
        assert_eq!(served.unwrap().bytes, big);
        assert!(raw(&cache, small).is_some());
    }

    #[test]
    fn a_dropped_content_comes_back_under_its_id() {
        let cache = ContentCache::new(1000);
        let id = cache.intern(&image(1, 1000), 1);
        let _ = cache.intern(&image(2, 1000), 2);
        assert_eq!(raw(&cache, id), None);
        let supplied = cache.get(id, ContentEncoding::Raw, || Some((image(1, 1000), 1)));
        assert_eq!(supplied.unwrap().bytes, image(1, 1000));
        assert_eq!(cache.intern(&image(1, 1000), 1), id);
    }

    #[cfg(feature = "compression-zstd")]
    mod compressed {
        use super::*;
        use switchy_thread::thread;

        const ZSTD: ContentEncoding = ContentEncoding::Zstd(3);

        #[test]
        fn a_content_is_compressed_once_for_everyone() {
            let cache = ContentCache::new(1 << 24);
            let id = cache.intern(&image(1, 8 << 20), 1);
            let contents: Vec<_> = thread::scope(|scope| {
                let threads: Vec<_> = (0..4)
                    .map(|_| scope.spawn(|| cache.get(id, ZSTD, gone).unwrap()))
                    .collect();
                threads.into_iter().map(|it| it.join().unwrap()).collect()
            });
            assert_eq!(contents[0].compression, CompressionId::Zstd);
            for content in &contents {
                assert!(Arc::ptr_eq(&content.bytes, &contents[0].bytes));
            }
            let compressed = contents[0].bytes.len().max(PIECE_COST);
            assert_eq!(cache.cost(), (8 << 20) + compressed);
        }

        #[test]
        fn the_compressed_bytes_outlive_the_raw_ones() {
            let cache = ContentCache::new(20_000);
            let id = cache.intern(&image(1, 10_000), 1);
            let content = cache.get(id, ZSTD, gone).unwrap();
            let _ = cache.intern(&image(2, 15_000), 2);
            assert_eq!(raw(&cache, id), None);
            assert_eq!(cache.get(id, ZSTD, gone), Some(content));
        }

        #[test]
        fn noise_is_sent_raw_and_tried_once() {
            let mut state = 1_u64;
            let noise: Arc<[u8]> = (0..10_000)
                .map(|_| {
                    state = state
                        .wrapping_mul(6_364_136_223_846_793_005)
                        .wrapping_add(1);
                    state.to_be_bytes()[0]
                })
                .collect();
            let cache = ContentCache::new(20_000);
            let id = cache.intern(&noise, 1);
            for _ in 0..2 {
                let content = cache.get(id, ZSTD, gone).unwrap();
                assert_eq!(content.compression, CompressionId::None);
                assert!(Arc::ptr_eq(&content.bytes, &noise));
            }
            assert_eq!(cache.cost(), 10_000 + PIECE_COST);
        }

        #[test]
        fn a_content_nobody_has_leaves_nothing_behind() {
            let cache = ContentCache::new(1000);
            assert_eq!(cache.get(ContentId(9), ZSTD, gone), None);
            assert!(cache.state().kept.is_empty() && cache.state().by_use.is_empty());
        }
    }
}
