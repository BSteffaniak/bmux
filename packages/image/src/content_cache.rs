//! Image contents kept for the clients that fetch them, each compressed once however many ask.
//!
//! A content is some image's raw bytes, and its [`ContentId`] is never given to other bytes, so
//! whoever holds a content under an id may keep using it. The cache keeps contents, raw and
//! compressed, up to a limit in bytes; past it the piece used longest ago goes first. An id
//! outlives what is kept of it: whoever still has the bytes hands them in again.
//!
//! A content that no image has any more stays for a grace period, since a program that redraws
//! its picture hands in the same bytes, and goes at the first [`ContentCache::drop_unused`] after
//! that. [`ContentCache::when_unused`] tells when there is something to drop.

use crate::bytes::{ImageBytes, KeptBytes};
use bmux_attach_image_protocol::CompressionId;
use bmux_ipc::compression::{CompressionCodec, CompressionHint, compress_if_worthwhile};
use std::collections::BTreeMap;
use std::hash::Hasher;
use std::sync::OnceLock;
// simulation-safe: only names the type; every instant is read with `switchy_time`
use std::time::{Duration, Instant};
use switchy_thread::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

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
    pub bytes: ImageBytes,
}

/// What each kept piece counts at least, so pieces that hold no bytes are bounded too.
const PIECE_COST: usize = 256;

type PieceKey = (ContentId, ContentEncoding);

/// Compressed bytes once they are made; `Some(None)` when compressing saves nothing. Locked
/// while they are made, so whoever wants the same ones meanwhile waits for them.
type Slot = Arc<Mutex<Option<Option<EncodedContent>>>>;

enum Piece {
    Raw {
        bytes: Arc<KeptBytes>,
        length: usize,
        fingerprint: u64,
    },
    Compressed(Slot),
}

struct Kept {
    piece: Piece,
    /// Bytes counted against the limit.
    cost: usize,
    /// The turn it was last used in.
    used: u64,
}

#[derive(Default)]
struct State {
    kept: BTreeMap<PieceKey, Kept>,
    /// The same pieces, the one used longest ago first.
    by_use: BTreeMap<u64, PieceKey>,
    /// Contents whose raw bytes are kept, by fingerprint and length.
    by_content: BTreeMap<(u64, usize), Vec<ContentId>>,
    cost: usize,
    turn: u64,
    last_id: u64,
    /// What the images that show a content share.
    in_use: BTreeMap<ContentId, Weak<ContentUse>>,
    /// Since when no image shows a content that is kept.
    unused: BTreeMap<ContentId, Instant>,
    /// Whether [`Shared::when_unused`] was called and `drop_unused` has not emptied `unused`
    /// since.
    told: bool,
}

struct Shared {
    limit: usize,
    state: Mutex<State>,
    when_unused: OnceLock<Box<dyn Fn() + Send + Sync>>,
}

/// Held by the images that show a content: when the last one goes, its cache knows.
pub(crate) struct ContentUse {
    id: ContentId,
    cache: Weak<Shared>,
}

impl ContentUse {
    pub(crate) const fn id(&self) -> ContentId {
        self.id
    }
}

impl Drop for ContentUse {
    fn drop(&mut self) {
        if let Some(cache) = self.cache.upgrade() {
            cache.unused(self.id);
        }
    }
}

/// See the [module documentation](self).
pub struct ContentCache {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for ContentCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContentCache")
            .field("limit", &self.shared.limit)
            .field("cost", &self.cost())
            .finish_non_exhaustive()
    }
}

impl ContentCache {
    /// A cache that keeps at most `limit` bytes.
    #[must_use]
    pub fn new(limit: usize) -> Self {
        Self {
            shared: Arc::new(Shared {
                limit,
                state: Mutex::default(),
                when_unused: OnceLock::new(),
            }),
        }
    }

    /// The id of `raw`: the one these bytes already have, else a new one.
    ///
    /// Reads all of them the first time (their fingerprint, and a comparison when it is known).
    pub fn intern(&self, raw: &ImageBytes) -> ContentId {
        if let Some(id) = raw.content_id() {
            return id;
        }
        let fingerprint = fingerprint(raw);
        // Clones of the candidates' pointers: a long comparison must not hold the others up.
        // Programs choose the images they show, so equal fingerprints prove nothing.
        let candidates = self.state().with_content(fingerprint, raw.len());
        let known = candidates.iter().find(|(_, bytes)| bytes == raw);
        let id = known.map(|(id, _)| *id);
        let content = self.state().used(id, &self.shared);
        let id = content.id();
        // Whoever numbered them meanwhile wins, and this content is unused at once.
        let given = raw.set_content(content);
        if given == id {
            self.state()
                .keep_raw(id, raw, fingerprint, self.shared.limit);
        }
        given
    }

    /// Call `then` when images stopped showing contents that are still kept, once until
    /// [`Self::drop_unused`] has dropped them all. Only the first `then` is taken. It runs on
    /// whatever thread the last image went on, which may hold locks: it should only have
    /// `drop_unused` called later.
    pub fn when_unused(&self, then: impl Fn() + Send + Sync + 'static) {
        self.shared.when_unused.get_or_init(|| Box::new(then));
    }

    /// Drop the contents that no image had for `grace` by `now`. Returns how long after `now` to
    /// call this again, or `None` when nothing is left to drop.
    pub fn drop_unused(&self, now: Instant, grace: Duration) -> Option<Duration> {
        let mut state = self.state();
        let left = |since: &Instant| grace.saturating_sub(now.saturating_duration_since(*since));
        let due = state
            .unused
            .iter()
            .filter(|(_, since)| left(since).is_zero());
        for id in due.map(|(id, _)| *id).collect::<Vec<_>>() {
            for key in state.pieces(id).collect::<Vec<_>>() {
                state.remove(key);
            }
            state.unused.remove(&id);
        }
        let next = state.unused.values().map(left).min();
        state.told = next.is_some();
        next
    }

    /// Content `id` as `encoding`, or `None` when its raw bytes are neither kept nor supplied.
    /// Compresses it if nobody did yet, which takes a while: not for an async task's thread.
    ///
    /// `supply` gives the raw bytes if the cache no longer has them.
    pub fn get(
        &self,
        id: ContentId,
        encoding: ContentEncoding,
        supply: impl FnOnce() -> Option<ImageBytes>,
    ) -> Option<EncodedContent> {
        let mut supply = Some(supply);
        let mut raw = || {
            if let Some(raw) = self.state().raw(id) {
                return Some(raw);
            }
            let raw = supply.take()?()?;
            let fingerprint = fingerprint(&raw);
            self.state()
                .keep_raw(id, &raw, fingerprint, self.shared.limit);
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
            self.state().charge(key, &slot, cost, self.shared.limit);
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
        self.shared.state()
    }
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The last image with content `id` went.
    fn unused(&self, id: ContentId) {
        let mut state = self.state();
        let taken_again = state
            .in_use
            .get(&id)
            .is_some_and(|it| it.strong_count() > 0);
        if taken_again {
            return;
        }
        state.in_use.remove(&id);
        if state.pieces(id).next().is_none() {
            return;
        }
        state.unused.insert(id, switchy_time::instant_now());
        let tell = !std::mem::replace(&mut state.told, true);
        drop(state);
        if tell && let Some(then) = self.when_unused.get() {
            then();
        }
    }
}

fn fingerprint(raw: &ImageBytes) -> u64 {
    let mut hasher = bmux_fingerprint::Fingerprint::new();
    hasher.write(raw);
    hasher.finish()
}

impl State {
    /// The use of content `id`, or of a new one.
    fn used(&mut self, id: Option<ContentId>, cache: &Arc<Shared>) -> Arc<ContentUse> {
        let id = id.unwrap_or_else(|| {
            self.last_id += 1;
            ContentId(self.last_id)
        });
        self.unused.remove(&id);
        if let Some(used) = self.in_use.get(&id).and_then(Weak::upgrade) {
            return used;
        }
        let used = Arc::new(ContentUse {
            id,
            cache: Arc::downgrade(cache),
        });
        self.in_use.insert(id, Arc::downgrade(&used));
        used
    }

    fn pieces(&self, id: ContentId) -> impl Iterator<Item = PieceKey> {
        let first = (id, ContentEncoding::Raw);
        let kept = self.kept.range(first..).map(|(key, _)| *key);
        kept.take_while(move |key| key.0 == id)
    }

    fn with_content(&self, fingerprint: u64, len: usize) -> Vec<(ContentId, ImageBytes)> {
        let ids = self.by_content.get(&(fingerprint, len));
        ids.into_iter()
            .flatten()
            .filter_map(
                |id| match &self.kept.get(&(*id, ContentEncoding::Raw))?.piece {
                    Piece::Raw { bytes, .. } => Some((*id, Arc::clone(bytes).into())),
                    Piece::Compressed(_) => None,
                },
            )
            .collect()
    }

    fn raw(&mut self, id: ContentId) -> Option<ImageBytes> {
        let key = (id, ContentEncoding::Raw);
        self.touch(key);
        match &self.kept.get(&key)?.piece {
            Piece::Raw { bytes, .. } => Some(Arc::clone(bytes).into()),
            Piece::Compressed(_) => None,
        }
    }

    /// Keep `raw`, unless it alone is over the limit: nothing makes room for that.
    fn keep_raw(&mut self, id: ContentId, raw: &ImageBytes, fingerprint: u64, limit: usize) {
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
            bytes: raw.kept(),
            length: raw.len(),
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
        if self.pieces(key.0).next().is_none() {
            self.unused.remove(&key.0);
        }
        if let Piece::Raw {
            length,
            fingerprint,
            ..
        } = kept.piece
        {
            let content = (fingerprint, length);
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
    use switchy_thread::sync::atomic::{AtomicUsize, Ordering};

    fn image(byte: u8, len: usize) -> ImageBytes {
        vec![byte; len].into()
    }

    const fn gone() -> Option<ImageBytes> {
        None
    }

    fn raw(cache: &ContentCache, id: ContentId) -> Option<ImageBytes> {
        cache
            .get(id, ContentEncoding::Raw, gone)
            .map(|content| content.bytes)
    }

    #[test]
    fn equal_bytes_share_an_id_and_equal_fingerprints_do_not() {
        let cache = ContentCache::new(1 << 20);
        let shown = image(1, 5000);
        // Other bytes, kept as if they had the same fingerprint.
        let collision = image(2, 5000);
        let mut state = cache.state();
        state.last_id = 1;
        state.keep_raw(ContentId(1), &collision, fingerprint(&shown), 1 << 20);
        drop(state);
        let id = cache.intern(&shown);
        assert_ne!(id, ContentId(1));
        assert_eq!(cache.intern(&image(1, 5000)), id);
        assert_eq!(raw(&cache, id), Some(shown));
        assert_eq!(raw(&cache, ContentId(1)), Some(collision));
        assert_eq!(cache.cost(), 10_000);
    }

    #[test]
    fn an_image_keeps_its_id_after_the_cache_dropped_it() {
        let cache = ContentCache::new(1000);
        let shown = image(1, 1000);
        let id = cache.intern(&shown);
        cache.intern(&image(2, 1000));
        assert_eq!(raw(&cache, id), None);
        assert_eq!(cache.intern(&shown.clone()), id);
        let supplied = cache.get(id, ContentEncoding::Raw, || Some(shown.clone()));
        assert!(supplied.unwrap().bytes.ptr_eq(&shown));
        // Kept again, so equal bytes are recognised again.
        assert_eq!(cache.intern(&image(1, 1000)), id);
    }

    #[test]
    fn the_content_used_longest_ago_goes_first_and_its_id_is_not_reused() {
        let cache = ContentCache::new(3000);
        let ids: Vec<_> = (0..3).map(|n| cache.intern(&image(n, 1000))).collect();
        raw(&cache, ids[0]);
        let newest = cache.intern(&image(3, 1000));
        assert_eq!(raw(&cache, ids[1]), None);
        for id in [ids[0], ids[2], newest] {
            assert!(raw(&cache, id).is_some());
        }
        assert_eq!(cache.cost(), 3000);
        assert!(!ids.contains(&cache.intern(&image(1, 1000))));
    }

    #[test]
    fn a_content_over_the_limit_is_served_and_displaces_nothing() {
        let cache = ContentCache::new(3000);
        let small = cache.intern(&image(1, 1000));
        let big = image(2, 3001);
        let id = cache.intern(&big);
        assert_eq!(cache.cost(), 1000);
        assert_eq!(raw(&cache, id), None);
        let served = cache.get(id, ContentEncoding::Raw, || Some(big.clone()));
        assert_eq!(served.unwrap().bytes, big);
        assert!(raw(&cache, small).is_some());
    }

    #[test]
    fn a_content_goes_some_time_after_the_last_image_that_shows_it() {
        const GRACE: Duration = Duration::from_secs(30);
        let cache = ContentCache::new(1 << 20);
        let told = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&told);
        cache.when_unused(move || {
            count.fetch_add(1, Ordering::Relaxed);
        });
        let later = |seconds| switchy_time::instant_now() + Duration::from_secs(seconds);
        let (shown, redrawn) = (image(1, 1000), image(1, 1000));
        let id = cache.intern(&shown);
        assert_eq!(cache.intern(&redrawn), id);
        drop(shown);
        assert_eq!(told.load(Ordering::Relaxed), 0, "another image shows it");
        assert_eq!(cache.drop_unused(later(60), GRACE), None);
        assert_eq!(cache.cost(), 1000);

        drop(redrawn);
        assert_eq!(told.load(Ordering::Relaxed), 1);
        assert!(cache.drop_unused(later(20), GRACE).is_some());
        let redrawn = image(1, 1000);
        assert_eq!(
            cache.intern(&redrawn),
            id,
            "drawn again in time, it is the same content"
        );
        assert_eq!(cache.drop_unused(later(60), GRACE), None);
        assert_eq!(cache.cost(), 1000);

        drop(redrawn);
        assert_eq!(told.load(Ordering::Relaxed), 2);
        assert_eq!(cache.drop_unused(later(60), GRACE), None);
        assert_eq!(cache.cost(), 0);
    }

    /// Hundreds of pictures, shown and gone, leave nothing behind, whatever limit they met.
    #[test]
    fn pictures_that_are_gone_leave_nothing_behind() {
        for limit in [1 << 20, 5000] {
            let cache = ContentCache::new(limit);
            for shade in 0..=255 {
                let shown = image(shade, 1000);
                let id = cache.intern(&shown);
                cache.get(id, ContentEncoding::Raw, gone);
            }
            let later = switchy_time::instant_now() + Duration::from_secs(60);
            assert_eq!(cache.drop_unused(later, Duration::from_secs(30)), None);
            let state = cache.state();
            assert_eq!(
                (state.kept.len(), state.by_use.len(), state.by_content.len()),
                (0, 0, 0)
            );
            assert_eq!(
                (state.in_use.len(), state.unused.len(), state.cost),
                (0, 0, 0)
            );
        }
    }

    #[cfg(feature = "compression-zstd")]
    mod compressed {
        use super::*;
        use switchy_thread::thread;

        const ZSTD: ContentEncoding = ContentEncoding::Zstd(3);

        #[test]
        fn a_content_is_compressed_once_for_everyone() {
            let cache = ContentCache::new(1 << 24);
            let id = cache.intern(&image(1, 8 << 20));
            let contents: Vec<_> = thread::scope(|scope| {
                let threads: Vec<_> = (0..4)
                    .map(|_| scope.spawn(|| cache.get(id, ZSTD, gone).unwrap()))
                    .collect();
                threads.into_iter().map(|it| it.join().unwrap()).collect()
            });
            assert_eq!(contents[0].compression, CompressionId::Zstd);
            for content in &contents {
                assert!(content.bytes.ptr_eq(&contents[0].bytes));
            }
            let compressed = contents[0].bytes.len().max(PIECE_COST);
            assert_eq!(cache.cost(), (8 << 20) + compressed);
        }

        #[test]
        fn the_compressed_bytes_outlive_the_raw_ones() {
            let cache = ContentCache::new(20_000);
            let id = cache.intern(&image(1, 10_000));
            let content = cache.get(id, ZSTD, gone).unwrap();
            cache.intern(&image(2, 15_000));
            assert_eq!(raw(&cache, id), None);
            assert_eq!(cache.get(id, ZSTD, gone), Some(content));
        }

        #[test]
        fn noise_is_sent_raw_and_tried_once() {
            let mut state = 1_u64;
            let noise: Vec<u8> = (0..10_000)
                .map(|_| {
                    state = state
                        .wrapping_mul(6_364_136_223_846_793_005)
                        .wrapping_add(1);
                    state.to_be_bytes()[0]
                })
                .collect();
            let noise = ImageBytes::from(noise);
            let cache = ContentCache::new(20_000);
            let id = cache.intern(&noise);
            for _ in 0..2 {
                let content = cache.get(id, ZSTD, gone).unwrap();
                assert_eq!(content.compression, CompressionId::None);
                assert!(content.bytes.ptr_eq(&noise));
            }
            assert_eq!(cache.cost(), 10_000 + PIECE_COST);
        }

        #[test]
        fn a_content_nobody_has_leaves_nothing_behind() {
            let cache = ContentCache::new(1000);
            assert_eq!(cache.get(ContentId(9), ZSTD, gone), None);
            assert_eq!(cache.state().kept.len(), 0);
            assert_eq!(cache.state().by_use.len(), 0);
        }
    }
}
