//! Item motion: easing items between arrangements, fading them in and out, and a phase for
//! animated status (a pulse or a spinner).
//!
//! # Transitions
//!
//! [`ItemTransitions`] follows the item rectangles of successive arrangements. Give it each new
//! [`PlaneIndex`] with [`ItemTransitions::retarget`]: every item still present eases from where
//! it is drawn at that moment to its new rectangle, new items fade in at theirs, and items that
//! are gone fade out where they were. Retargeting mid-motion starts from what is drawn, so a
//! second change never jumps. Each frame, draw [`ItemTransitions::index`] (the rectangles as
//! drawn, departing items first so they sit underneath) with the caller's items wrapped in
//! [`ItemTransitions::items`] (which moves each item's rectangle and fades its tone), and bend
//! connector routes with [`ItemTransitions::route`].
//!
//! # Lifting an item
//!
//! [`ItemLift`] takes one item out of its arrangement for a while: its slot (its rectangle in
//! the caller's index) keeps its place and size, so nothing around it moves, while the item is
//! drawn at another rectangle that eases from the slot toward a target and, when landed, back.
//! Each frame, give [`ItemLift::lifted`] to [`Plane::lifted`](super::Plane::lifted), which
//! draws the item there on top of everything else (connectors, other items and labels), lays
//! its live content out at that size and reports its cells for hit testing, and give its id
//! to [`PlaneInputContext::lifted`](super::PlaneInputContext::lifted) so the controller hits
//! it where it is drawn. [`ItemLift::place`] moves it at once (a target re-derived after a
//! resize). Drive it with the same instants as the camera
//! ([`PlaneState::focus`](super::PlaneState::focus)) and both arrive together.
//!
//! # Time
//!
//! As with [`PlaneState::advance`](super::PlaneState::advance), BMUX never reads a clock here:
//! every method takes the caller's instant, and [`ItemTransitions::advance`] returns when the
//! next frame is due, or `None` once everything has arrived. Schedule that instant with a keyed
//! runtime timer.
//!
//! # Reduced motion
//!
//! [`TransitionConfig::REDUCED`] (zero durations) applies every change at once, through the same
//! code path, as `bmux_tui`'s transitions do for a zero duration; [`ActivityClock::REDUCED`]
//! keeps every phase at 0 and asks for no frames.
//!
//! # Activity phase
//!
//! [`ActivityClock`] turns the caller's instant into a repeating phase for items whose status
//! should move (a running task): a phase in `0..1`, a smooth [`ActivityClock::pulse`], a
//! spinner frame, or a tone pulsing toward another colour. Each item passes the instant its
//! activity began, so items started at different times pulse out of step.

use std::collections::BTreeMap;
use std::time::Duration;
#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;
#[cfg(target_arch = "wasm32")]
use web_time::Instant;

use bmux_tui::style::{Color, Easing};
use bmux_tui::text::Line;

use super::connectors::ItemBounds;
use super::geometry::{ItemId, WorldRect, WorldTransform};
use super::index::PlaneIndex;
use super::items::{CardInterior, PlaneItem, PlaneItems};
use super::live::ItemContent;
use super::overview::OverviewEmphasis;
use super::styles::blend;

/// How items move and fade between arrangements.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransitionConfig {
    /// How long an item takes to move to its new rectangle.
    pub duration: Duration,
    /// The curve it moves along.
    pub easing: Easing,
    /// How long an item takes to fade in or out.
    pub fade: Duration,
}

impl TransitionConfig {
    /// Moves of 240 ms easing out, fades of 180 ms.
    pub const DEFAULT: Self = Self {
        duration: Duration::from_millis(240),
        easing: Easing::EaseOut,
        fade: Duration::from_millis(180),
    };

    /// No motion: every change applies at once (for a reduced-motion preference).
    pub const REDUCED: Self = Self {
        duration: Duration::ZERO,
        easing: Easing::Linear,
        fade: Duration::ZERO,
    };
}

impl Default for TransitionConfig {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// One item's motion: from a rectangle and opacity to another, from an instant.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Track {
    from: WorldRect,
    to: WorldRect,
    from_opacity: f64,
    to_opacity: f64,
    start: Instant,
}

/// Eases items between arrangements and fades them in and out. See the [module docs](self).
#[derive(Debug, Clone, PartialEq)]
pub struct ItemTransitions {
    /// Durations and easing.
    pub config: TransitionConfig,
    tracks: BTreeMap<ItemId, Track>,
    /// Paint order: departing items first, then the latest index's order.
    order: Vec<ItemId>,
    started: bool,
}

impl Default for ItemTransitions {
    fn default() -> Self {
        Self::new(TransitionConfig::DEFAULT)
    }
}

impl ItemTransitions {
    /// Transitions with `config`, following nothing yet.
    #[must_use]
    pub const fn new(config: TransitionConfig) -> Self {
        Self {
            config,
            tracks: BTreeMap::new(),
            order: Vec::new(),
            started: false,
        }
    }

    fn progress(&self, track: &Track, now: Instant) -> (f64, f64) {
        let elapsed = now.saturating_duration_since(track.start);
        (
            self.config.easing.progress(elapsed, self.config.duration),
            Easing::Linear.progress(elapsed, self.config.fade),
        )
    }

    /// Where `track` is drawn at `now`, and how opaque.
    fn shown(&self, track: &Track, now: Instant) -> (WorldRect, f64) {
        let (t, f) = self.progress(track, now);
        let lerp = |a: f64, b: f64, t: f64| (b - a).mul_add(t, a);
        (
            WorldRect::new(
                lerp(track.from.x, track.to.x, t),
                lerp(track.from.y, track.to.y, t),
                lerp(track.from.width, track.to.width, t),
                lerp(track.from.height, track.to.height, t),
            ),
            lerp(track.from_opacity, track.to_opacity, f),
        )
    }

    /// Follow a new arrangement's rectangles from `now`: items in `index` move from where they
    /// are drawn to their rectangle there (new ones fade in at it), and items no longer in it
    /// fade out where they are drawn. The first index is shown as it is, without fading in.
    pub fn retarget(&mut self, now: Instant, index: &PlaneIndex) {
        let first = !self.started;
        self.started = true;
        let mut next: BTreeMap<ItemId, Track> = BTreeMap::new();
        let mut departing: Vec<ItemId> = Vec::new();
        for (&id, track) in &self.tracks {
            if !index.contains(id) {
                let (rect, opacity) = self.shown(track, now);
                if opacity > 0.0 && !self.config.fade.is_zero() {
                    next.insert(
                        id,
                        Track {
                            from: rect,
                            to: rect,
                            from_opacity: opacity,
                            to_opacity: 0.0,
                            start: now,
                        },
                    );
                    departing.push(id);
                }
            }
        }
        // Keep departing items in their previous paint order.
        departing.sort_by_key(|id| self.order.iter().position(|o| o == id));
        let mut order = departing;
        for (id, rect) in index.iter() {
            let track = self.tracks.get(&id).map_or(
                Track {
                    from: rect,
                    to: rect,
                    from_opacity: if first { 1.0 } else { 0.0 },
                    to_opacity: 1.0,
                    start: now,
                },
                |track| {
                    let (from, from_opacity) = self.shown(track, now);
                    Track {
                        from,
                        to: rect,
                        from_opacity,
                        to_opacity: 1.0,
                        start: now,
                    }
                },
            );
            next.insert(id, track);
            order.push(id);
        }
        self.tracks = next;
        self.order = order;
        self.settle_finished(now);
    }

    /// Collapse tracks that have arrived, and drop items that have faded out.
    fn settle_finished(&mut self, now: Instant) {
        let config = self.config;
        let done = |track: &Track| {
            let elapsed = now.saturating_duration_since(track.start);
            elapsed >= config.duration && elapsed >= config.fade
        };
        let mut gone = Vec::new();
        for (id, track) in &mut self.tracks {
            if done(track) {
                if track.to_opacity <= 0.0 {
                    gone.push(*id);
                }
                track.from = track.to;
                track.from_opacity = track.to_opacity;
            }
        }
        if !gone.is_empty() {
            for id in &gone {
                self.tracks.remove(id);
            }
            self.order.retain(|id| !gone.contains(id));
        }
    }

    /// Re-express every rectangle (where each item moves from and to) through `map`, with the
    /// [`PlaneState::rebase`](super::PlaneState::rebase) of the same transform, so motions under
    /// way carry on along the mapped path. Retarget with indexes in the new coordinates
    /// afterwards.
    pub fn rebase(&mut self, map: &WorldTransform) {
        if !map.is_valid() {
            return;
        }
        for track in self.tracks.values_mut() {
            track.from = map.apply_rect(&track.from);
            track.to = map.apply_rect(&track.to);
        }
    }

    /// Whether anything still moves or fades after `now`.
    #[must_use]
    pub fn is_animating(&self, now: Instant) -> bool {
        self.tracks.values().any(|track| {
            let elapsed = now.saturating_duration_since(track.start);
            (track.from != track.to && elapsed < self.config.duration)
                || ((track.from_opacity - track.to_opacity).abs() > f64::EPSILON
                    && elapsed < self.config.fade)
        })
    }

    /// Advance to `now` (dropping items that have faded out) and return when the next frame is
    /// due: `frame_interval` later while anything moves, `None` once everything has arrived.
    pub fn advance(&mut self, now: Instant, frame_interval: Duration) -> Option<Instant> {
        let animating = self.is_animating(now);
        self.settle_finished(now);
        animating.then(|| now.checked_add(frame_interval).unwrap_or(now))
    }

    /// Item `id`'s rectangle as drawn at `now`, or `None` when it is not followed.
    #[must_use]
    pub fn rect(&self, id: ItemId, now: Instant) -> Option<WorldRect> {
        self.tracks.get(&id).map(|track| self.shown(track, now).0)
    }

    /// Item `id`'s rectangle in the latest index (or, departing, where it fades out).
    #[must_use]
    pub fn target(&self, id: ItemId) -> Option<WorldRect> {
        self.tracks.get(&id).map(|track| track.to)
    }

    /// Item `id`'s opacity at `now`: 0 transparent to 1 opaque (1 when not followed).
    #[must_use]
    pub fn opacity(&self, id: ItemId, now: Instant) -> f64 {
        self.tracks
            .get(&id)
            .map_or(1.0, |track| self.shown(track, now).1)
    }

    /// Items fading out (no longer in the latest index), in paint order. Keep answering for
    /// them in [`PlaneItems`] until they are gone, or they are simply not drawn.
    pub fn departing(&self) -> impl Iterator<Item = ItemId> + '_ {
        self.order
            .iter()
            .copied()
            .filter(|id| self.tracks.get(id).is_some_and(|t| t.to_opacity <= 0.0))
    }

    /// Every followed item's rectangle as drawn at `now`, departing items first: the index to
    /// draw (and hit test) a frame with.
    #[must_use]
    pub fn index(&self, now: Instant) -> PlaneIndex {
        PlaneIndex::from_items(
            self.order
                .iter()
                .filter_map(|id| self.rect(*id, now).map(|rect| (*id, rect))),
        )
    }

    /// Item `id`'s bounds as drawn at `now`, for a connector's source or target.
    #[must_use]
    pub fn bounds(&self, id: ItemId, now: Instant) -> Option<ItemBounds> {
        self.rect(id, now)
            .map(|r| ItemBounds::new(r.x, r.y, r.width, r.height))
    }

    /// A route between `from` and `to` (as routed for their latest rectangles) bent to where
    /// they are drawn at `now`: each point moves with the two items, blended by how far along
    /// the route it is, so the ends stay on their items while they move.
    #[must_use]
    pub fn route(
        &self,
        points: &[(f64, f64)],
        from: ItemId,
        to: ItemId,
        now: Instant,
    ) -> Vec<(f64, f64)> {
        let shift = |id: ItemId| {
            self.tracks.get(&id).map_or((0.0, 0.0), |track| {
                let (shown, _) = self.shown(track, now);
                (shown.x - track.to.x, shown.y - track.to.y)
            })
        };
        let (a, b) = (shift(from), shift(to));
        if a == (0.0, 0.0) && b == (0.0, 0.0) {
            return points.to_vec();
        }
        let last = points.len().saturating_sub(1).max(1);
        points
            .iter()
            .enumerate()
            .map(|(i, &(x, y))| {
                // Route lengths are small.
                #[allow(clippy::cast_precision_loss)]
                let t = i as f64 / last as f64;
                (
                    (b.0 - a.0).mul_add(t, a.0) + x,
                    (b.1 - a.1).mul_add(t, a.1) + y,
                )
            })
            .collect()
    }

    /// `items` drawn as they move at `now`: each item's rectangle is its drawn rectangle, and
    /// an item fading in or out has its tone blended toward `canvas` (and is drawn faded while
    /// less than half opaque).
    #[must_use]
    pub const fn items<'a, I: PlaneItems + ?Sized>(
        &'a self,
        items: &'a I,
        canvas: Color,
        now: Instant,
    ) -> MovingItems<'a, I> {
        MovingItems {
            items,
            transitions: self,
            canvas,
            now,
        }
    }
}

/// An item drawn lifted out of its slot for one frame: where [`Plane::lifted`] draws it.
///
/// [`Plane::lifted`]: super::Plane::lifted
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LiftedItem {
    /// The item.
    pub id: ItemId,
    /// The world rectangle it is drawn at (its slot stays in the index).
    pub rect: WorldRect,
}

impl LiftedItem {
    /// `id` drawn at `rect`.
    #[must_use]
    pub const fn new(id: ItemId, rect: WorldRect) -> Self {
        Self { id, rect }
    }
}

/// The lift in progress: the drawn rectangle eases from `from` to `to` from `start`.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Lift {
    id: ItemId,
    slot: WorldRect,
    from: WorldRect,
    to: WorldRect,
    start: Instant,
    landing: bool,
}

/// One item lifted out of its arrangement, its drawn rectangle easing between its slot and
/// another rectangle on the caller's clock. See the [module docs](self#lifting-an-item).
#[derive(Debug, Clone, PartialEq)]
pub struct ItemLift {
    /// How long the drawn rectangle takes to reach a new target, and its curve
    /// ([`TransitionConfig::duration`] and [`TransitionConfig::easing`]; fades do not apply).
    pub config: TransitionConfig,
    lift: Option<Lift>,
}

impl Default for ItemLift {
    fn default() -> Self {
        Self::new(TransitionConfig::DEFAULT)
    }
}

impl ItemLift {
    /// Nothing lifted, easing with `config`.
    #[must_use]
    pub const fn new(config: TransitionConfig) -> Self {
        Self { config, lift: None }
    }

    fn shown(&self, lift: &Lift, now: Instant) -> WorldRect {
        let elapsed = now.saturating_duration_since(lift.start);
        let t = self.config.easing.progress(elapsed, self.config.duration);
        let lerp = |a: f64, b: f64| (b - a).mul_add(t, a);
        WorldRect::new(
            lerp(lift.from.x, lift.to.x),
            lerp(lift.from.y, lift.to.y),
            lerp(lift.from.width, lift.to.width),
            lerp(lift.from.height, lift.to.height),
        )
    }

    /// Re-express the slot and the rectangles the lifted item eases between through `map`,
    /// with the [`PlaneState::rebase`](super::PlaneState::rebase) of the same transform, so a
    /// lift under way carries on along the mapped path.
    pub fn rebase(&mut self, map: &WorldTransform) {
        if !map.is_valid() {
            return;
        }
        if let Some(lift) = self.lift.as_mut() {
            lift.slot = map.apply_rect(&lift.slot);
            lift.from = map.apply_rect(&lift.from);
            lift.to = map.apply_rect(&lift.to);
        }
    }

    /// Lift `id` out of its slot `slot` from `now`, easing its drawn rectangle toward `to`.
    /// Lifting the item already lifted (landing or not) eases from where it is drawn; lifting
    /// another item sets the first down in its slot at once.
    pub fn lift(&mut self, id: ItemId, slot: WorldRect, to: WorldRect, now: Instant) {
        let from = match &self.lift {
            Some(lift) if lift.id == id => self.shown(lift, now),
            _ => slot,
        };
        self.lift = Some(Lift {
            id,
            slot,
            from,
            to,
            start: now,
            landing: false,
        });
    }

    /// Ease the lifted item toward `to` from where it is drawn at `now` (it is no longer
    /// landing). Nothing when no item is lifted.
    pub fn retarget(&mut self, to: WorldRect, now: Instant) {
        if let Some(lift) = self.lift {
            let from = self.shown(&lift, now);
            self.lift = Some(Lift {
                from,
                to,
                start: now,
                landing: false,
                ..lift
            });
        }
    }

    /// Draw the lifted item at `to` at once, with no motion (a target re-derived after the
    /// viewport changed). Nothing when no item is lifted.
    pub const fn place(&mut self, to: WorldRect) {
        if let Some(lift) = &mut self.lift {
            lift.from = to;
            lift.to = to;
        }
    }

    /// The lifted item's slot moved (its arrangement changed) to `slot`: a landing item eases
    /// toward it from where it is drawn at `now`.
    pub fn set_slot(&mut self, slot: WorldRect, now: Instant) {
        let Some(lift) = self.lift else {
            return;
        };
        if lift.landing {
            let from = self.shown(&lift, now);
            self.lift = Some(Lift {
                slot,
                from,
                to: slot,
                start: now,
                ..lift
            });
        } else if let Some(lift) = &mut self.lift {
            lift.slot = slot;
        }
    }

    /// Ease the lifted item back into its slot from `now`; the lift ends once it is there
    /// ([`Self::advance`]).
    pub fn land(&mut self, now: Instant) {
        if let Some(lift) = self.lift {
            let from = self.shown(&lift, now);
            self.lift = Some(Lift {
                from,
                to: lift.slot,
                start: now,
                landing: true,
                ..lift
            });
        }
    }

    /// End the lift at once: the item is drawn in its slot again.
    pub const fn drop_now(&mut self) {
        self.lift = None;
    }

    /// The lifted item, if any.
    #[must_use]
    pub fn item(&self) -> Option<ItemId> {
        self.lift.map(|lift| lift.id)
    }

    /// The lifted item's slot.
    #[must_use]
    pub fn slot(&self) -> Option<WorldRect> {
        self.lift.map(|lift| lift.slot)
    }

    /// The rectangle the lifted item is heading for (its slot when landing).
    #[must_use]
    pub fn target(&self) -> Option<WorldRect> {
        self.lift.map(|lift| lift.to)
    }

    /// Whether the lifted item is easing back into its slot.
    #[must_use]
    pub fn is_landing(&self) -> bool {
        self.lift.is_some_and(|lift| lift.landing)
    }

    /// The lifted item's rectangle as drawn at `now`.
    #[must_use]
    pub fn rect(&self, now: Instant) -> Option<WorldRect> {
        self.lift.as_ref().map(|lift| self.shown(lift, now))
    }

    /// The lifted item as drawn at `now`, for [`Plane::lifted`](super::Plane::lifted).
    #[must_use]
    pub fn lifted(&self, now: Instant) -> Option<LiftedItem> {
        self.lift
            .as_ref()
            .map(|lift| LiftedItem::new(lift.id, self.shown(lift, now)))
    }

    /// Whether the drawn rectangle still moves after `now`.
    #[must_use]
    pub fn is_animating(&self, now: Instant) -> bool {
        self.lift.is_some_and(|lift| {
            lift.from != lift.to && now.saturating_duration_since(lift.start) < self.config.duration
        })
    }

    /// Advance to `now` (ending a lift that has landed) and return when the next frame is due:
    /// `frame_interval` later while the drawn rectangle moves, `None` once it has arrived.
    pub fn advance(&mut self, now: Instant, frame_interval: Duration) -> Option<Instant> {
        let animating = self.is_animating(now);
        if !animating && let Some(lift) = &mut self.lift {
            lift.from = lift.to;
            if lift.landing {
                self.lift = None;
            }
        }
        animating.then(|| now.checked_add(frame_interval).unwrap_or(now))
    }
}

/// A caller's items drawn as they move ([`ItemTransitions::items`]).
#[derive(Debug, Clone, Copy)]
pub struct MovingItems<'a, I: ?Sized> {
    items: &'a I,
    transitions: &'a ItemTransitions,
    canvas: Color,
    now: Instant,
}

impl<I: PlaneItems + ?Sized> PlaneItems for MovingItems<'_, I> {
    fn item(&self, id: ItemId) -> Option<PlaneItem<'_>> {
        let mut item = self.items.item(id)?;
        if let Some(rect) = self.transitions.rect(id, self.now) {
            item.rect = rect;
        }
        let opacity = self.transitions.opacity(id, self.now);
        if opacity < 1.0 {
            item.tone = blend(item.tone, self.canvas, 1.0 - opacity.max(0.0));
            if opacity < 0.5 {
                item.emphasis.faded = true;
            }
        }
        Some(item)
    }

    fn card_lines(&self, id: ItemId, interior: &CardInterior) -> Vec<Line> {
        self.items.card_lines(id, interior)
    }

    fn content(&self, id: ItemId) -> Option<ItemContent<'_>> {
        self.items.content(id)
    }

    fn overview_emphasis(&self, id: ItemId) -> OverviewEmphasis {
        self.items.overview_emphasis(id)
    }

    fn overview_tone(&self, id: ItemId) -> Option<Color> {
        self.items.overview_tone(id)
    }
}

/// A repeating phase for animated status. See the [module docs](self#activity-phase).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActivityClock {
    /// One cycle; zero keeps every phase at 0 (reduced motion).
    pub period: Duration,
}

impl ActivityClock {
    /// A 1.2 s cycle.
    pub const DEFAULT: Self = Self {
        period: Duration::from_millis(1200),
    };

    /// No motion: every phase stays 0 and no frames are asked for.
    pub const REDUCED: Self = Self {
        period: Duration::ZERO,
    };

    /// A clock cycling every `period`.
    #[must_use]
    pub const fn new(period: Duration) -> Self {
        Self { period }
    }

    /// The phase at `now` of an activity that began at `since`: `0..1`, 0 at `since` (and
    /// before it, and always with a zero period).
    #[must_use]
    pub fn phase(&self, since: Instant, now: Instant) -> f64 {
        let period = self.period.as_nanos();
        if period == 0 {
            return 0.0;
        }
        let elapsed = now.saturating_duration_since(since).as_nanos() % period;
        // Both are below 2^64 ns; the ratio needs no more precision than f64 has.
        #[allow(clippy::cast_precision_loss)]
        let phase = elapsed as f64 / period as f64;
        phase
    }

    /// A smooth pulse at `now`: 0 at the start of each cycle, 1 halfway, back to 0.
    #[must_use]
    pub fn pulse(&self, since: Instant, now: Instant) -> f64 {
        let phase = self.phase(since, now);
        0.5f64.mul_add(-libm::cos(std::f64::consts::TAU * phase), 0.5)
    }

    /// Which of `frames` spinner frames to show at `now` (0 with no frames).
    #[must_use]
    pub fn frame(&self, since: Instant, now: Instant, frames: usize) -> usize {
        if frames == 0 {
            return 0;
        }
        // The phase is below 1, so the product is below `frames`.
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss
        )]
        let frame = (self.phase(since, now) * frames as f64) as usize;
        frame.min(frames - 1)
    }

    /// `base` pulsing toward `toward`, at most `depth` of the way (0..=1), at `now`.
    #[must_use]
    pub fn tone(
        &self,
        base: Color,
        toward: Color,
        depth: f64,
        since: Instant,
        now: Instant,
    ) -> Color {
        blend(base, toward, depth * self.pulse(since, now))
    }

    /// When the next frame is due while something is animated by this clock: `frame_interval`
    /// after `now`, or `None` with a zero period.
    #[must_use]
    pub fn next_frame(&self, now: Instant, frame_interval: Duration) -> Option<Instant> {
        (!self.period.is_zero()).then(|| now.checked_add(frame_interval).unwrap_or(now))
    }
}

impl Default for ActivityClock {
    fn default() -> Self {
        Self::DEFAULT
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;
    #[cfg(not(target_arch = "wasm32"))]
    use std::time::Instant;
    #[cfg(target_arch = "wasm32")]
    use web_time::Instant;

    use bmux_tui::style::{Color, Easing};

    use super::{ActivityClock, ItemLift, ItemTransitions, LiftedItem, TransitionConfig};
    use crate::plane::{ItemId, PlaneIndex, PlaneItem, PlaneItems, WorldRect};

    const MS: Duration = Duration::from_millis(1);

    fn index(items: &[(u64, f64, f64)]) -> PlaneIndex {
        PlaneIndex::from_items(
            items
                .iter()
                .map(|(id, x, y)| (ItemId(*id), WorldRect::new(*x, *y, 10.0, 3.0))),
        )
    }

    fn linear() -> ItemTransitions {
        ItemTransitions::new(TransitionConfig {
            duration: 100 * MS,
            easing: Easing::Linear,
            fade: 100 * MS,
        })
    }

    #[test]
    fn items_ease_to_new_rectangles_and_settle() {
        let t0 = Instant::now();
        let mut t = linear();
        t.retarget(t0, &index(&[(1, 0.0, 0.0), (2, 20.0, 0.0)]));
        assert_eq!(t.rect(ItemId(1), t0).map(|r| r.x), Some(0.0));
        assert!(
            (t.opacity(ItemId(1), t0) - 1.0).abs() < 1e-12,
            "the first index is shown"
        );
        assert_eq!(t.advance(t0, 16 * MS), None);
        t.retarget(t0, &index(&[(1, 40.0, 10.0), (2, 20.0, 0.0)]));
        let half = t.rect(ItemId(1), t0 + 50 * MS).unwrap();
        assert!((half.x - 20.0).abs() < 1e-9 && (half.y - 5.0).abs() < 1e-9);
        assert_eq!(t.advance(t0 + 50 * MS, 16 * MS), Some(t0 + 66 * MS));
        assert_eq!(t.advance(t0 + 100 * MS, 16 * MS), None);
        assert_eq!(t.rect(ItemId(1), t0 + 200 * MS).map(|r| r.x), Some(40.0));
    }

    #[test]
    fn retargeting_mid_motion_starts_from_what_is_drawn() {
        let t0 = Instant::now();
        let mut t = linear();
        t.retarget(t0, &index(&[(1, 0.0, 0.0)]));
        t.retarget(t0, &index(&[(1, 100.0, 0.0)]));
        let mid = t0 + 50 * MS;
        t.retarget(mid, &index(&[(1, 0.0, 0.0)]));
        assert_eq!(t.rect(ItemId(1), mid).map(|r| r.x), Some(50.0));
        assert_eq!(t.rect(ItemId(1), mid + 50 * MS).map(|r| r.x), Some(25.0));
    }

    #[test]
    fn new_items_fade_in_and_gone_ones_fade_out_underneath() {
        let t0 = Instant::now();
        let mut t = linear();
        t.retarget(t0, &index(&[(1, 0.0, 0.0), (2, 20.0, 0.0)]));
        t.retarget(t0, &index(&[(1, 0.0, 0.0), (3, 40.0, 0.0)]));
        let mid = t0 + 50 * MS;
        assert!((t.opacity(ItemId(3), mid) - 0.5).abs() < 1e-9);
        assert!((t.opacity(ItemId(2), mid) - 0.5).abs() < 1e-9);
        assert_eq!(t.departing().collect::<Vec<_>>(), [ItemId(2)]);
        let drawn: Vec<ItemId> = t.index(mid).iter().map(|(id, _)| id).collect();
        assert_eq!(drawn, [ItemId(2), ItemId(1), ItemId(3)]);
        assert_eq!(t.advance(t0 + 100 * MS, 16 * MS), None);
        assert_eq!(t.departing().count(), 0);
        assert!(!t.index(t0 + 100 * MS).contains(ItemId(2)));
    }

    #[test]
    fn reduced_motion_applies_changes_at_once() {
        let t0 = Instant::now();
        let mut t = ItemTransitions::new(TransitionConfig::REDUCED);
        t.retarget(t0, &index(&[(1, 0.0, 0.0), (2, 9.0, 9.0)]));
        t.retarget(t0, &index(&[(1, 30.0, 0.0), (3, 1.0, 1.0)]));
        assert_eq!(t.rect(ItemId(1), t0).map(|r| r.x), Some(30.0));
        assert!((t.opacity(ItemId(3), t0) - 1.0).abs() < 1e-12);
        assert_eq!(t.rect(ItemId(2), t0), None);
        assert!(!t.is_animating(t0));
        assert_eq!(t.advance(t0, 16 * MS), None);
    }

    #[test]
    fn routes_bend_with_their_items() {
        let t0 = Instant::now();
        let mut t = linear();
        t.retarget(t0, &index(&[(1, 0.0, 0.0), (2, 30.0, 0.0)]));
        t.retarget(t0, &index(&[(1, 0.0, 10.0), (2, 30.0, 0.0)]));
        let points = [(10.0, 11.5), (20.0, 11.5), (25.0, 1.5), (30.0, 1.5)];
        let bent = t.route(&points, ItemId(1), ItemId(2), t0);
        // The source is still drawn 10 above its new place; the target has not moved.
        assert_eq!(bent[0], (10.0, 1.5));
        assert_eq!(bent[3], (30.0, 1.5));
        assert_eq!(
            t.route(&points, ItemId(1), ItemId(2), t0 + 100 * MS),
            points
        );
    }

    #[test]
    fn moving_items_take_drawn_rectangles_and_fade() {
        let t0 = Instant::now();
        let mut t = linear();
        t.retarget(t0, &index(&[(1, 0.0, 0.0)]));
        t.retarget(t0, &index(&[(1, 0.0, 0.0), (2, 20.0, 0.0)]));
        let mut items: BTreeMap<ItemId, PlaneItem<'_>> = BTreeMap::new();
        for (id, x) in [(1, 0.0), (2, 20.0)] {
            let mut item = PlaneItem::new(ItemId(id), WorldRect::new(x, 0.0, 10.0, 3.0), "x");
            item.tone = Color::Rgb(200, 100, 0);
            items.insert(ItemId(id), item);
        }
        let moving = t.items(&items, Color::Rgb(0, 0, 0), t0 + 25 * MS);
        let fading = moving.item(ItemId(2)).unwrap();
        assert!(fading.emphasis.faded);
        assert_eq!(fading.tone, Color::Rgb(50, 25, 0));
        assert_eq!(
            moving.item(ItemId(1)).unwrap().tone,
            Color::Rgb(200, 100, 0)
        );
    }

    #[test]
    fn activity_phases_pulse_and_spin() {
        let t0 = Instant::now();
        let clock = ActivityClock::new(1000 * MS);
        assert!(clock.phase(t0, t0).abs() < 1e-12);
        assert!((clock.phase(t0, t0 + 250 * MS) - 0.25).abs() < 1e-12);
        assert!((clock.pulse(t0, t0 + 500 * MS) - 1.0).abs() < 1e-12);
        assert!(clock.pulse(t0, t0 + 1000 * MS).abs() < 1e-12);
        assert_eq!(clock.frame(t0, t0 + 999 * MS, 4), 3);
        assert_eq!(
            clock.frame(t0 + 500 * MS, t0 + 999 * MS, 4),
            1,
            "per-item start"
        );
        assert_eq!(
            clock.tone(
                Color::Rgb(0, 0, 0),
                Color::Rgb(200, 200, 200),
                0.5,
                t0,
                t0 + 500 * MS
            ),
            Color::Rgb(100, 100, 100)
        );
        assert_eq!(clock.next_frame(t0, 16 * MS), Some(t0 + 16 * MS));
        let still = ActivityClock::REDUCED;
        assert!(still.pulse(t0, t0 + 500 * MS).abs() < 1e-12);
        assert_eq!(still.frame(t0, t0 + 500 * MS, 8), 0);
        assert_eq!(still.next_frame(t0, 16 * MS), None);
    }

    #[test]
    fn a_lifted_item_eases_out_of_its_slot_and_back() {
        let linear = TransitionConfig {
            duration: 100 * MS,
            easing: Easing::Linear,
            fade: Duration::ZERO,
        };
        let mut lift = ItemLift::new(linear);
        let t0 = Instant::now();
        let slot = WorldRect::new(0.0, 0.0, 10.0, 4.0);
        let to = WorldRect::new(-10.0, -8.0, 40.0, 20.0);
        assert_eq!(lift.lifted(t0), None);
        lift.lift(ItemId(7), slot, to, t0);
        assert_eq!(lift.item(), Some(ItemId(7)));
        assert_eq!(lift.rect(t0), Some(slot), "it starts in its slot");
        assert_eq!(
            lift.lifted(t0 + 50 * MS),
            Some(LiftedItem::new(
                ItemId(7),
                WorldRect::new(-5.0, -4.0, 25.0, 12.0)
            ))
        );
        assert_eq!(lift.advance(t0 + 50 * MS, 16 * MS), Some(t0 + 66 * MS));
        assert_eq!(lift.advance(t0 + 100 * MS, 16 * MS), None, "arrived");
        assert_eq!(lift.rect(t0 + 500 * MS), Some(to));
        // A target re-derived after a resize is placed at once.
        let resized = WorldRect::new(-12.0, -8.0, 44.0, 20.0);
        lift.place(resized);
        assert!(!lift.is_animating(t0 + 500 * MS));
        assert_eq!(lift.rect(t0 + 500 * MS), Some(resized));
        // Landing eases back into the slot, and the lift ends there.
        let t1 = t0 + 1000 * MS;
        lift.land(t1);
        assert!(lift.is_landing());
        assert_eq!(lift.target(), Some(slot));
        // Lifted again mid-landing: it eases from where it is drawn.
        let halfway = lift.rect(t1 + 50 * MS).unwrap();
        lift.lift(ItemId(7), slot, resized, t1 + 50 * MS);
        assert!(!lift.is_landing());
        assert_eq!(lift.rect(t1 + 50 * MS), Some(halfway));
        lift.land(t1 + 60 * MS);
        // Its slot moves while it lands: it heads for the new slot.
        let moved = WorldRect::new(5.0, 5.0, 10.0, 4.0);
        lift.set_slot(moved, t1 + 70 * MS);
        assert_eq!(lift.target(), Some(moved));
        assert!(lift.advance(t1 + 100 * MS, 16 * MS).is_some());
        assert_eq!(lift.advance(t1 + 170 * MS, 16 * MS), None);
        assert_eq!(lift.item(), None, "landed: the item is back in its slot");
        // Lifting another item sets the first down at once.
        lift.lift(ItemId(1), slot, to, t1);
        lift.lift(ItemId(2), moved, to, t1 + 10 * MS);
        assert_eq!(lift.item(), Some(ItemId(2)));
        assert_eq!(lift.rect(t1 + 10 * MS), Some(moved));
        // Reduced motion: every change applies at once.
        let mut reduced = ItemLift::new(TransitionConfig::REDUCED);
        reduced.lift(ItemId(3), slot, to, t0);
        assert_eq!(reduced.rect(t0), Some(to));
        assert_eq!(reduced.advance(t0, 16 * MS), None);
        reduced.land(t0);
        assert_eq!(reduced.advance(t0, 16 * MS), None);
        assert_eq!(reduced.item(), None);
    }
}
