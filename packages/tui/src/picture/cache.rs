//! The picture cache: recordings of component paints, replayed while nothing they depend on
//! changed.
//!
//! A frame driver (the terminal presenter's [`crate::presentation::PresentationState`], or any
//! code that owns frames) keeps a [`PictureCache`] across frames and lends it to each frame with
//! [`crate::frame::Frame::lend_picture_cache`]. Components painted through
//! [`crate::paint::PaintCx::paint_retained`] (every child a composition container paints, and
//! [`crate::paint::PaintCx::paint_component`]) then draw a recording of their last paint instead
//! of painting, when it is exactly what painting would produce. Applications and components
//! never read or write entries: they supply stable identities and honest revisions, as for
//! [`crate::component::LayoutCache`].
//!
//! # Key
//!
//! An entry is found by the component's [`LayoutId`] and matches only when all of these equal
//! the recording's:
//!
//! - the component's [`ComponentRevision`] (layout and paint), which must be
//!   [declared](ComponentRevision::is_declared) — an undeclared revision is never cached;
//! - a fingerprint of the resolved [`LayoutNode`] it paints from (identity, size, metadata and
//!   every child placement, recursively), so a layout resolved differently at the same size
//!   misses;
//! - its size, which must fit the terminal's coordinates;
//! - the inherited style it paints under;
//! - the frame's [`PictureCapabilities`](crate::native_picture::PictureCapabilities), since a
//!   paint under capabilities that cover a projection records a native draw where one under
//!   other capabilities records none (see [`crate::native_picture`]). A cache lent to frames
//!   with different capabilities therefore never replays one's pictures into the other.
//!
//! What else a paint can read from its frame is checked when it records:
//!
//! - **Clip** ([`crate::paint::PaintCx::area`], `clip`, `project_raster_rect`): a picture is
//!   recorded only while its component is wholly visible; one whose paint read its clip is
//!   reused only where it is wholly visible again.
//! - **Clock** ([`crate::paint::PaintCx::clock`], `layout_cx`): a paint that read a frame's
//!   presentation clock keeps no picture.
//! - **Staged metadata** (`cursor`, `logical_cursor`, `selection`, `focus_scope`): a paint that
//!   read what other paints staged keeps no picture.
//! - **The cells under it** are part of a picture only where it drew over or restyled them;
//!   such a picture is kept only when those cells were blank (see below), so it replays over
//!   anything.
//! - **The frame's link table**: the cells name link keys; a replay checks the frame gives the
//!   same keys and paints instead when it does not.
//!
//! Replays go through the exact cells path of [`crate::picture`] only; where it would not be
//! exact (a frame painting over its committed cells, wide graphemes under drawn-over cells,
//! links keyed differently) the component paints and the decline is counted.
//!
//! # Recording through the frame
//!
//! A picture is recorded while the component paints into the real frame, not into a scratch
//! frame: the cells it covered are copied out of the frame afterwards (a memory copy), with the
//! cells before the paint for the cells it only drew over, and only its metadata operations are
//! kept (the cells path replays nothing else). Painting with a recording attached writes exactly
//! the frame a plain paint writes. A paint that would not replay exactly through its cells
//! (wide graphemes, blends of unpainted cells, moves and copies, nested pictures) keeps no
//! picture, and is not recorded again until its key changes. One that drew over or restyled
//! cells that were not blank (whose patch the frame no longer shows) keeps those cells as its
//! underlay and is drawn only over the same cells; where they differ it declines, and the
//! picture is dropped and recorded again (a confirmation over other cells does the same: it says
//! nothing about the revision).
//!
//! # Warm-up and confirmation
//!
//! Content that changes every frame never pays for a recording: a key must be painted on
//! [`PictureCacheConfig::warmup_frames`] consecutive frames after the one it first appears in
//! before it is recorded, and the
//! recording must then be reproduced exactly by [`PictureCacheConfig::confirm_frames`] further
//! recordings before it is drawn.
//!
//! Content that changes every few frames (two damage sources taking turns, say) would otherwise
//! be recorded on most of its repeat frames and drawn on few. So the warm-up backs off: each
//! time an identity's key changes before its picture was drawn as many times as it was
//! recorded (the first recording and its confirmations), or a recording keeps no picture, the
//! streak its next recording needs doubles, up to [`MAX_BACKOFF`](PictureCache::MAX_BACKOFF)
//! doublings; drawing a picture as often as it was recorded resets it. Content
//! with any fixed period stops recording after a few periods; content that settles is still
//! cached, after at most `warmup_frames << MAX_BACKOFF` frames. A recording that differs for an unchanged key proves the
//! component's revisions incomplete: the identity is then never cached again while its entry
//! lives (counted in [`PictureCacheStats::revision_mismatches`]). With
//! [`PictureCacheConfig::verify`] (on in debug builds) every reuse is such a confirmation:
//! nothing is drawn from the cache, and every dishonest revision is reported.
//!
//! # Sources
//!
//! A component drawn through a projection rather than painted in place (a plane's thumbnail,
//! [`crate::paint::PaintCx::record_component_retained`]) is recorded into a complete picture in
//! a scratch frame every time it is drawn, so it needs no warm-up: its first recording is kept as
//! a *source* (keyed as above, the layout always fingerprinted), the next recording of the same
//! key confirms it, and from then on the source is handed out instead of recording, until its
//! key changes. A source whose paint read the presentation clock is not kept. Sources have
//! entries of their own beside the painted ones (an identity may have both), share the memory
//! bound and the eviction order, and count in the same counters: a source handed out is a hit.
//! With [`PictureCacheConfig::verify`] every reuse records and compares instead, as for painted
//! entries.
//!
//! # Memory
//!
//! Pictures are bounded by [`PictureCacheConfig::max_bytes`] (their charged bytes, see
//! [`crate::picture::Picture::bytes`]). When a frame ends, entries not painted for
//! [`PictureCacheConfig::max_idle_frames`] frames are dropped, then pictures are evicted, least
//! recently drawn first (ties in identity order), until the rest fit. Any picture may be dropped
//! at any time; no behaviour depends on a hit.

use std::hash::{Hash, Hasher};

use crate::fingerprint::Fingerprint;

use id_map::IdMap;

use super::{Picture, PictureBudget, ThroughDecline};
use crate::component::{ComponentRevision, LayoutId, LayoutNode};
use crate::geometry::Size;
use crate::style::Style;

/// How a [`PictureCache`] keeps pictures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PictureCacheConfig {
    /// Most bytes the cached pictures may hold together.
    pub max_bytes: usize,
    /// Consecutive frames a key must be painted with, after the frame it first appears in,
    /// before it is recorded (at least 1). Its layout is fingerprinted from the second frame
    /// on, so content that changes every frame never pays for that either.
    pub warmup_frames: u32,
    /// Recordings that must reproduce the first exactly before it is drawn.
    pub confirm_frames: u32,
    /// Frames an entry may go unpainted before it is dropped.
    pub max_idle_frames: u64,
    /// Never draw from the cache: re-record every reuse and compare (see the
    /// [module documentation](self)).
    pub verify: bool,
    /// The budget each recording must fit.
    pub budget: PictureBudget,
}

impl PictureCacheConfig {
    /// 32 MiB of pictures, recorded on a key's second consecutive frame, confirmed once (drawn
    /// from the fourth), dropped after 120 idle frames, verifying in debug builds, and
    /// recordings of at most 256 Ki cells.
    pub const DEFAULT: Self = Self {
        max_bytes: 32 << 20,
        warmup_frames: 1,
        confirm_frames: 1,
        max_idle_frames: 120,
        verify: cfg!(debug_assertions),
        budget: PictureBudget {
            max_cells: 1 << 18,
            max_operations: 1 << 16,
            max_bytes: 16 << 20,
        },
    };
}

impl Default for PictureCacheConfig {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Structural counters of a [`PictureCache`], cumulative since it was made or
/// [cleared](PictureCache::clear) (`entries` and `bytes` are current).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PictureCacheStats {
    /// Paints replaced by drawing a picture.
    pub hits: u64,
    /// Components painted with no picture to draw (new or changed keys, warm-up, undeclared
    /// revisions are not counted).
    pub misses: u64,
    /// Pictures recorded and kept.
    pub recorded: u64,
    /// Recordings that kept no picture (see [`crate::picture::cache`]).
    pub declined: u64,
    /// Pictures that could not be drawn exactly here, so the component painted.
    pub replay_declines: u64,
    /// Re-recordings that reproduced the cached picture exactly.
    pub confirmed: u64,
    /// Re-recordings that differed for an unchanged key: incomplete revisions.
    pub revision_mismatches: u64,
    /// Pictures evicted for memory or idleness.
    pub evicted: u64,
    /// Entries held now.
    pub entries: usize,
    /// Bytes the held pictures are charged now.
    pub bytes: usize,
}

/// What a component's paint is keyed by, besides its layout's fingerprint (computed only when
/// these match); see the [module documentation](self).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PictureKey {
    pub(crate) revision: ComponentRevision,
    pub(crate) size: Size,
    pub(crate) inherited: Style,
    pub(crate) capabilities: crate::native_picture::PictureCapabilities,
}

/// A deterministic fingerprint of everything in a resolved layout.
fn layout_fingerprint(layout: &LayoutNode) -> u64 {
    fn walk(node: &LayoutNode, state: &mut Fingerprint) {
        node.id.hash(state);
        node.size.hash(state);
        node.metadata.semantics.hash(state);
        match &node.metadata.text_rows {
            Some(rows) => {
                rows.len().hash(state);
                for row in rows.iter() {
                    row.source_line.hash(state);
                    row.source_range.hash(state);
                }
            }
            None => usize::MAX.hash(state),
        }
        node.children.len().hash(state);
        for child in &node.children {
            child.x.hash(state);
            child.y.hash(state);
            walk(&child.node, state);
        }
    }
    let mut state = Fingerprint::new();
    walk(layout, &mut state);
    state.finish()
}

/// What [`crate::paint::PaintCx::paint_retained`] does for one component.
#[derive(Debug)]
pub(crate) enum CacheAction {
    /// Paint it; nothing to record.
    Paint,
    /// Paint it, recording through the frame.
    Record,
    /// Paint it, recording through the frame, and compare with this picture.
    Confirm(Picture),
    /// Draw this picture (already counted as drawn; the second field is what
    /// [`PictureCache::replay_declined`] restores when it cannot be).
    Draw(Picture, u32),
}

#[derive(Debug)]
struct Entry {
    key: PictureKey,
    /// The fingerprint of the layout painted with `key`, once it has been painted twice with
    /// it (computed only then: content that changes every frame never pays for it).
    layout: Option<u64>,
    /// Consecutive frames painted with `key`.
    streak: u32,
    last_frame: u64,
    picture: Option<Picture>,
    /// Recordings that reproduced `picture`.
    confirmations: u32,
    /// Recording `key` kept no picture: not tried again until the key changes.
    declined: bool,
    /// Recordings made of `key` (the first and its confirmations).
    recordings: u32,
    /// Times `picture` has been drawn (or, verifying, would have been).
    draws: u32,
    /// Recordings wasted since a picture of this identity was last drawn (capped at
    /// [`PictureCache::MAX_BACKOFF`]): the warm-up streak is doubled this many times.
    wasted: u32,
    /// A recording differed for an unchanged key: never cached again.
    untrusted: bool,
}

impl Entry {
    /// Its picture was drawn: once draws have paid for the recordings, the warm-up no longer
    /// backs off.
    const fn note_draw(&mut self) {
        self.draws = self.draws.saturating_add(1);
        if self.draws >= self.recordings {
            self.wasted = 0;
        }
    }
}

/// What [`crate::paint::PaintCx::record_component_retained`] does for one component.
#[derive(Debug)]
pub(crate) enum SourceAction {
    /// Record it and keep the recording (nothing to compare with).
    Record,
    /// Record it and compare with this source.
    Confirm(Picture),
    /// Hand out this source instead of recording.
    Reuse(Picture),
}

/// A complete picture of a component recorded in a scratch frame (see "Sources" in the
/// [module documentation](self)).
#[derive(Debug)]
struct Source {
    key: PictureKey,
    layout: u64,
    last_frame: u64,
    picture: Option<Picture>,
    /// Recordings that reproduced `picture`.
    confirmations: u32,
    /// A recording differed for an unchanged key: never kept again.
    untrusted: bool,
}

/// Framework-owned pictures of component paints; see the [module documentation](self).
#[derive(Debug, Default)]
pub struct PictureCache {
    config: PictureCacheConfig,
    entries: IdMap<Entry>,
    sources: IdMap<Source>,
    frame: u64,
    bytes: usize,
    stats: PictureCacheStats,
}

impl PictureCache {
    /// Most doublings of the warm-up streak an identity's wasted recordings earn (see the
    /// [module documentation](self)).
    pub const MAX_BACKOFF: u32 = 6;

    /// An empty cache with the default configuration.
    #[must_use]
    pub fn new() -> Self {
        Self::with_config(PictureCacheConfig::DEFAULT)
    }

    /// An empty cache keeping pictures as `config` says.
    #[must_use]
    pub fn with_config(config: PictureCacheConfig) -> Self {
        Self {
            config,
            entries: IdMap::new(),
            sources: IdMap::new(),
            frame: 0,
            bytes: 0,
            stats: PictureCacheStats::default(),
        }
    }

    /// The configuration.
    #[must_use]
    pub const fn config(&self) -> PictureCacheConfig {
        self.config
    }

    /// Keep pictures as `config` says from now on (pictures over its memory bound are evicted
    /// when the next frame ends).
    pub const fn set_config(&mut self, config: PictureCacheConfig) {
        self.config = config;
    }

    /// The counters.
    #[must_use]
    pub const fn stats(&self) -> PictureCacheStats {
        let mut stats = self.stats;
        stats.entries = self.entries.len() + self.sources.len();
        stats.bytes = self.bytes;
        stats
    }

    /// Drop every entry and reset the counters.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.sources.clear();
        self.bytes = 0;
        self.stats = PictureCacheStats::default();
    }

    /// Drop the entries of `id` (painted and source), if any.
    pub fn invalidate(&mut self, id: &LayoutId) {
        if let Some(entry) = self.entries.remove(id) {
            self.bytes -= entry.picture.as_ref().map_or(0, Picture::bytes);
        }
        if let Some(source) = self.sources.remove(id) {
            self.bytes -= source.picture.as_ref().map_or(0, Picture::bytes);
        }
    }

    /// A frame starts painting with this cache.
    pub(crate) const fn begin_frame(&mut self) {
        self.frame += 1;
    }

    /// The frame painted with this cache ended: drop idle entries, then evict pictures until
    /// the rest fit the memory bound, least recently painted first, ties in identity order.
    pub(crate) fn end_frame(&mut self) {
        let frame = self.frame;
        let idle = self.config.max_idle_frames;
        let mut freed = 0;
        let mut evicted = 0;
        self.entries.retain(|_, entry| {
            let keep = frame.saturating_sub(entry.last_frame) <= idle;
            if !keep && let Some(picture) = &entry.picture {
                freed += picture.bytes();
                evicted += 1;
            }
            keep
        });
        self.sources.retain(|_, source| {
            let keep = frame.saturating_sub(source.last_frame) <= idle;
            if !keep && let Some(picture) = &source.picture {
                freed += picture.bytes();
                evicted += 1;
            }
            keep
        });
        self.bytes -= freed;
        self.stats.evicted += evicted;
        if self.bytes <= self.config.max_bytes {
            return;
        }
        // Least recently painted first; ties in identity order, a painted entry before its
        // identity's source.
        let painted = self
            .entries
            .iter()
            .filter_map(|(id, entry)| Some((entry.last_frame, id, false, entry.picture.as_ref()?)));
        let sources = self.sources.iter().filter_map(|(id, source)| {
            Some((source.last_frame, id, true, source.picture.as_ref()?))
        });
        let mut order: Vec<(u64, &LayoutId, bool, &Picture)> = painted.chain(sources).collect();
        order.sort_unstable_by(|a, b| (a.0, a.1, a.2).cmp(&(b.0, b.1, b.2)));
        let mut over = self.bytes - self.config.max_bytes;
        let victims: Vec<(LayoutId, bool)> = order
            .into_iter()
            .map_while(|(_, id, source, picture)| {
                (over > 0).then(|| {
                    over = over.saturating_sub(picture.bytes());
                    (id.clone(), source)
                })
            })
            .collect();
        for (id, source) in victims {
            let taken = if source {
                self.sources.get_mut(&id).and_then(|source| {
                    source.confirmations = 0;
                    source.picture.take()
                })
            } else {
                self.entries.get_mut(&id).and_then(|entry| {
                    entry.confirmations = 0;
                    entry.picture.take()
                })
            };
            if let Some(picture) = taken {
                self.bytes -= picture.bytes();
                self.stats.evicted += 1;
            }
        }
    }

    /// What to do for the source of the component `id` laid out to `layout` with `key` (see
    /// "Sources" in the [module documentation](self)), and the fingerprint of `layout` to pass
    /// back with the recording.
    pub(crate) fn begin_source(
        &mut self,
        id: &LayoutId,
        key: PictureKey,
        layout: &LayoutNode,
    ) -> (SourceAction, u64) {
        let frame = self.frame;
        let fingerprint = layout_fingerprint(layout);
        let Some(source) = self.sources.get_mut(id) else {
            self.stats.misses += 1;
            return (SourceAction::Record, fingerprint);
        };
        source.last_frame = frame;
        if source.key != key || source.layout != fingerprint {
            source.key = key;
            source.layout = fingerprint;
            source.confirmations = 0;
            if let Some(picture) = source.picture.take() {
                self.bytes -= picture.bytes();
            }
            self.stats.misses += 1;
            return (SourceAction::Record, fingerprint);
        }
        let action = match &source.picture {
            Some(picture)
                if !self.config.verify && source.confirmations >= self.config.confirm_frames =>
            {
                self.stats.hits += 1;
                SourceAction::Reuse(picture.clone())
            }
            Some(picture) => SourceAction::Confirm(picture.clone()),
            None => {
                self.stats.misses += 1;
                SourceAction::Record
            }
        };
        (action, fingerprint)
    }

    /// The recording [`Self::begin_source`] asked for (`None` when it is not to be kept: it did
    /// not fit its budget or read the presentation clock), compared with `cached` when it was
    /// a confirmation.
    pub(crate) fn source_recorded(
        &mut self,
        id: &LayoutId,
        key: PictureKey,
        layout: u64,
        cached: Option<&Picture>,
        outcome: Option<&Picture>,
    ) {
        let frame = self.frame;
        let max_bytes = self.config.max_bytes;
        let source = self.sources.get_or_insert_with(id, || Source {
            key,
            layout,
            last_frame: frame,
            picture: None,
            confirmations: 0,
            untrusted: false,
        });
        if source.key != key || source.layout != layout {
            return;
        }
        match (cached, outcome) {
            (Some(cached), Some(picture)) if picture.same_recording(cached) => {
                source.confirmations = source.confirmations.saturating_add(1);
                self.stats.confirmed += 1;
            }
            (_, None) => {
                // Not kept (over budget, or it read the clock): no evidence about revisions.
                if let Some(old) = source.picture.take() {
                    self.bytes -= old.bytes();
                }
                source.confirmations = 0;
                self.stats.declined += 1;
            }
            (Some(_), Some(_)) => {
                // The same key recorded something else: its revisions are incomplete.
                if let Some(old) = source.picture.take() {
                    self.bytes -= old.bytes();
                }
                source.untrusted = true;
                self.stats.revision_mismatches += 1;
            }
            (None, Some(picture)) => {
                if source.untrusted {
                    return;
                }
                if let Some(old) = source.picture.take() {
                    self.bytes -= old.bytes();
                }
                source.confirmations = 0;
                if picture.bytes() <= max_bytes {
                    self.bytes += picture.bytes();
                    source.picture = Some(picture.clone());
                    self.stats.recorded += 1;
                } else {
                    self.stats.declined += 1;
                }
            }
        }
    }

    /// What to do for the component `id` painted from `layout` with `key`, wholly visible or
    /// not, inside another component's recording or not, and the fingerprint of `layout` to pass back with the outcome (0 when not computed).
    pub(crate) fn begin(
        &mut self,
        id: &LayoutId,
        key: PictureKey,
        layout: &LayoutNode,
        whole: bool,
        nested: bool,
    ) -> (CacheAction, u64) {
        let frame = self.frame;
        let Some(entry) = self.entries.get_mut(id) else {
            self.entries.get_or_insert_with(id, || Entry {
                key,
                layout: None,
                streak: 1,
                last_frame: frame,
                picture: None,
                confirmations: 0,
                declined: false,
                recordings: 0,
                draws: 0,
                wasted: 0,
                untrusted: false,
            });
            self.stats.misses += 1;
            return (CacheAction::Paint, 0);
        };
        let mut fingerprint = 0;
        let changed = if entry.key == key {
            fingerprint = layout_fingerprint(layout);
            entry.layout != Some(fingerprint)
        } else {
            true
        };
        if changed {
            entry.key = key;
            entry.layout = (fingerprint != 0).then_some(fingerprint);
            entry.streak = 1;
            entry.confirmations = 0;
            entry.declined = false;
            if entry.draws < entry.recordings {
                entry.wasted = (entry.wasted + 1).min(Self::MAX_BACKOFF);
            }
            entry.recordings = 0;
            entry.draws = 0;
            if let Some(picture) = entry.picture.take() {
                self.bytes -= picture.bytes();
            }
        } else if entry.last_frame != frame {
            entry.streak = entry.streak.saturating_add(1);
        }
        entry.last_frame = frame;
        let action = if entry.untrusted {
            CacheAction::Paint
        } else if let Some(picture) = &entry.picture {
            if whole && (self.config.verify || entry.confirmations < self.config.confirm_frames) {
                CacheAction::Confirm(picture.clone())
            } else if entry.confirmations >= self.config.confirm_frames
                && !self.config.verify
                && (whole || !picture.inner().reads_clip)
            {
                // Counted as drawn now, so a draw needs no second lookup; the rare replay that
                // cannot be drawn exactly is taken back by `replay_declined`.
                let (picture, wasted) = (picture.clone(), entry.wasted);
                entry.note_draw();
                self.stats.hits += 1;
                CacheAction::Draw(picture, wasted)
            } else {
                self.stats.misses += 1;
                CacheAction::Paint
            }
        } else {
            self.stats.misses += 1;
            if whole
                && !entry.declined
                && entry.layout.is_some()
                && entry.streak
                    >= self
                        .config
                        .warmup_frames
                        .max(1)
                        .saturating_mul(1 << entry.wasted)
            {
                CacheAction::Record
            } else {
                CacheAction::Paint
            }
        };
        // Inside another component's recording only a draw is possible: one recording at a time.
        let action = match action {
            CacheAction::Record | CacheAction::Confirm(_) if nested => CacheAction::Paint,
            action => action,
        };
        (action, fingerprint)
    }

    /// The picture [`CacheAction::Draw`] handed out for `id` (counted as drawn, its entry's
    /// wasted recordings `wasted` before) could not be drawn exactly here; the component painted.
    /// A picture recorded over cells that were not blank (`over_underlay`) mostly declines
    /// because those cells changed: it is dropped, as if its key had changed.
    pub(crate) fn replay_declined(&mut self, id: &LayoutId, wasted: u32, over_underlay: bool) {
        self.stats.hits -= 1;
        self.stats.replay_declines += 1;
        if let Some(entry) = self.entries.get_mut(id) {
            entry.draws -= 1;
            entry.wasted = wasted;
            if over_underlay {
                self.bytes -= Self::underlay_changed(entry);
            }
        }
    }

    /// The cells under `entry`'s picture are no longer those it was recorded over: drop it and
    /// start its warm-up again, backing off as a changed key does. The bytes freed.
    fn underlay_changed(entry: &mut Entry) -> usize {
        entry.streak = 1;
        entry.confirmations = 0;
        if entry.draws < entry.recordings {
            entry.wasted = (entry.wasted + 1).min(Self::MAX_BACKOFF);
        }
        entry.recordings = 0;
        entry.draws = 0;
        entry.picture.take().map_or(0, |picture| picture.bytes())
    }

    /// The recording [`CacheAction::Record`] asked for: keep the picture, or note that the key
    /// records none (`None`: it was not recorded at all, as when it was not wholly visible).
    pub(crate) fn recorded(
        &mut self,
        id: &LayoutId,
        key: PictureKey,
        layout: u64,
        outcome: Option<Result<Picture, ThroughDecline>>,
    ) {
        let max_bytes = self.config.max_bytes;
        let Some(entry) = self
            .entries
            .get_mut(id)
            .filter(|entry| entry.key == key && entry.layout == Some(layout))
        else {
            return;
        };
        match outcome {
            Some(Ok(picture)) if picture.bytes() <= max_bytes => {
                if let Some(old) = entry.picture.take() {
                    self.bytes -= old.bytes();
                }
                self.bytes += picture.bytes();
                entry.picture = Some(picture);
                entry.confirmations = 0;
                entry.recordings = 1;
                entry.draws = 0;
                self.stats.recorded += 1;
            }
            Some(_) => {
                entry.declined = true;
                entry.wasted = (entry.wasted + 1).min(Self::MAX_BACKOFF);
                self.stats.declined += 1;
            }
            None => {}
        }
    }

    /// The re-recording [`CacheAction::Confirm`] asked for, compared with `cached`.
    pub(crate) fn confirmed(
        &mut self,
        id: &LayoutId,
        key: PictureKey,
        layout: u64,
        cached: &Picture,
        outcome: Option<Result<Picture, ThroughDecline>>,
    ) {
        let config = self.config;
        let Some(entry) = self
            .entries
            .get_mut(id)
            .filter(|entry| entry.key == key && entry.layout == Some(layout))
        else {
            return;
        };
        match outcome {
            // Recorded over other cells than the picture it confirms: no evidence about the
            // revisions, and the picture no longer draws here.
            Some(Ok(picture)) if !picture.same_underlay(cached) => {
                self.bytes -= Self::underlay_changed(entry);
            }
            Some(Ok(picture)) if picture.same_paint(cached) => {
                // Verifying, a confirmation stands for the draw it replaces, so the warm-up
                // backs off exactly as it would without verifying.
                if config.verify && entry.confirmations >= config.confirm_frames {
                    entry.note_draw();
                } else {
                    entry.recordings = entry.recordings.saturating_add(1);
                }
                entry.confirmations = entry.confirmations.saturating_add(1);
                self.stats.confirmed += 1;
            }
            // Whether cells it draws over are blank depends on what painted before it, not on
            // the component: no evidence either way.
            Some(Err(ThroughDecline::DrawsOverUnderlay)) | None => {}
            Some(_) => {
                // The same key painted something else (or something that no longer records):
                // the revisions do not cover everything the paint depends on.
                if let Some(old) = entry.picture.take() {
                    self.bytes -= old.bytes();
                }
                entry.untrusted = true;
                self.stats.revision_mismatches += 1;
            }
        }
    }
}

mod id_map;
#[cfg(test)]
mod tests;
