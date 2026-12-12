//! Painting through a frame while recording it, and painting components from the frame's
//! picture cache ([`crate::picture::cache`]).

use super::{LocalRect, PaintCx, translate_and_clip};
use crate::buffer::Buffer;
use crate::component::{ChildLayout, Component, LayoutNode};
use crate::frame::{READ_CLIP, READ_CLOCK, READ_STATE};
use crate::geometry::{Rect, Size};
use crate::picture::cache::{CacheAction, PictureKey, SourceAction};
use crate::picture::{Picture, PictureBudget, Recorder, ThroughDecline};

/// Why [`PaintCx::paint_through`] painted without recording.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotRecorded {
    /// Nothing of it was visible: nothing was painted, as a clipped-away child paints nothing.
    Clipped,
    /// Only part of it was visible, the frame already records a picture, or the frame paints
    /// over its committed cells (whose writes report only the cells they change).
    Unsuited,
}

/// What [`PaintCx::paint_through`] did besides painting.
pub type Through = Result<Result<Picture, ThroughDecline>, NotRecorded>;

impl<'buffer> PaintCx<'_, 'buffer> {
    /// Paint `paint` exactly as [`Self::with_child`] painting it at `(x, y)` clipped to the local
    /// rectangle `bounds` would, and record it as it paints: a cells-only picture whose cells are
    /// copied out of this frame afterwards (see [`crate::picture::cache`]). The frame ends up
    /// exactly as a plain paint leaves it, write tracking included.
    ///
    /// Records only when `bounds` is wholly visible, this frame records nothing else and does
    /// not paint over its committed cells; the picture is kept only when its cells path is exact
    /// anywhere and its paint read no staged metadata and no presentation clock (present or not).
    pub(crate) fn paint_through(
        &mut self,
        x: i32,
        y: i64,
        bounds: Rect,
        budget: PictureBudget,
        paint: impl FnOnce(&mut PaintCx<'_, 'buffer>),
    ) -> Through {
        let origin_x = self.origin_x.saturating_add(x);
        let origin_y = self.origin_y.saturating_add(y);
        let requested = translate_and_clip(
            origin_x,
            origin_y,
            LocalRect::terminal(bounds),
            self.frame.area(),
        );
        let clip = self.clip.intersection(requested);
        if clip.is_empty() {
            return Err(NotRecorded::Clipped);
        }
        let cells = usize::from(bounds.width) * usize::from(bounds.height);
        let whole = clip.width == bounds.width && clip.height == bounds.height;
        if !whole
            || self.frame.recorder.is_some()
            || self.frame.reports_changes_only()
            || cells > budget.max_cells
            || Recorder::base_bytes(cells) > budget.max_bytes
        {
            self.with_child(x, y, LocalRect::terminal(bounds), paint);
            return Err(NotRecorded::Unsuited);
        }
        let base = Buffer::region_of(self.frame.buffer(), clip, bounds);
        let outer_reads = self.frame.take_reads();
        let mut recorder = Recorder::new_through(clip, (origin_x, origin_y), budget);
        recorder.cells_only();
        self.frame.start_recording(recorder);
        {
            let mut child = PaintCx {
                frame: self.frame,
                origin_x,
                origin_y,
                clip,
                inherited_style: self.inherited_style,
            };
            paint(&mut child);
        }
        let recorder = self.frame.recorder.take();
        let reads = self.frame.take_reads();
        self.frame.note_read(outer_reads | reads);
        let Some(recorder) = recorder else {
            unreachable!("the frame records until finished");
        };
        // A paint that read the clock depends on it whether or not this frame has one (a clock
        // appearing later must not find a picture of the paint without it).
        if reads & (READ_STATE | READ_CLOCK) != 0 {
            return Ok(Err(ThroughDecline::ReadsFrameState));
        }
        let raster = Buffer::region_of(self.frame.buffer(), clip, bounds);
        Ok(recorder.finish_through(raster, &base, reads & READ_CLIP != 0))
    }

    /// Record `component`, laid out to exactly `size`, into a picture: exactly what
    /// [`Self::record_component`] records (a complete picture, for drawing through a projection
    /// with [`Self::draw_picture_projected`] and kin), but reusing the frame's picture cache's
    /// recording of it while its key is unchanged (see "Sources" in [`crate::picture::cache`]).
    /// Without a cache lent to the frame, or with an
    /// [undeclared](crate::component::ComponentRevision::is_declared) revision, it simply
    /// records.
    ///
    /// # Errors
    /// Returns a [`crate::picture::PictureError`] when the recording does not fit the default
    /// budget.
    pub fn record_component_retained(
        &mut self,
        component: &(impl Component + ?Sized),
        size: Size,
    ) -> Result<Picture, crate::picture::PictureError> {
        let recording = self.picture_recording(Rect::new(0, 0, size.width, size.height));
        if self.frame.picture_cache.is_none() {
            return recording.record_component(component);
        }
        // A revision can cost a component real work (a container combines its children's), so
        // it is asked for once.
        let revision = component.revision();
        let layout = recording.layout_component(component);
        let recording = recording.identity(crate::picture::PictureIdentity {
            id: layout.id.clone(),
            paint_revision: revision.paint,
        });
        if !revision.is_declared() {
            return recording.record_laid_out(component, &layout).0;
        }
        let key = PictureKey {
            revision,
            size,
            inherited: self.inherited_style,
            capabilities: self.frame.picture_capabilities(),
        };
        let Some(cache) = self.frame.picture_cache.as_deref_mut() else {
            return recording.record_component(component);
        };
        let (action, fingerprint) = cache.begin_source(&layout.id, key, &layout);
        let cached = match action {
            SourceAction::Reuse(picture) => return Ok(picture),
            SourceAction::Record => None,
            SourceAction::Confirm(picture) => Some(picture),
        };
        let (outcome, reads) = recording.record_laid_out(component, &layout);
        if reads & READ_CLOCK != 0 {
            // The picture depends on the clock, so whatever draws it does too.
            self.frame.note_read(READ_CLOCK);
        }
        let kept = outcome.as_ref().ok().filter(|_| reads & READ_CLOCK == 0);
        if let Some(cache) = self.frame.picture_cache.as_deref_mut() {
            cache.source_recorded(&layout.id, key, fingerprint, cached.as_ref(), kept);
        }
        outcome
    }

    /// Paint `component` from its resolved layout at its placement (as a composition container
    /// paints a child: clipped to its size), reusing a picture of its last paint from the frame's
    /// picture cache when that is exactly what painting it would produce. Without a cache lent to
    /// the frame, with an [undeclared](crate::component::ComponentRevision::is_declared)
    /// revision, or inside a recording other than the cache's own (where it may only draw, the
    /// picture flattened into that recording), it simply paints. See [`crate::picture::cache`].
    pub fn paint_retained(
        &mut self,
        component: &(impl Component + ?Sized),
        placement: &ChildLayout,
    ) {
        self.paint_retained_at(
            component,
            i32::try_from(placement.x).unwrap_or(i32::MAX),
            i64::try_from(placement.y).unwrap_or(i64::MAX),
            &placement.node,
        );
    }

    /// [`Self::paint_retained`] for a component resolved to `node` and placed at `(x, y)` in
    /// this context's local coordinates: exactly what painting it with [`Self::with_child_size`]
    /// at `(x, y)` with `node.size` paints, for a container whose placement of a child is not
    /// one of its layout's [`ChildLayout`]s.
    pub fn paint_retained_at(
        &mut self,
        component: &(impl Component + ?Sized),
        x: i32,
        y: i64,
        node: &LayoutNode,
    ) {
        let paint = |cx: &mut PaintCx<'_, 'buffer>| component.paint(node, cx);
        let size = (
            u16::try_from(node.size.width),
            u16::try_from(node.size.height),
        );
        let (Ok(width), Ok(height)) = size else {
            self.with_child_size(x, y, node.size, paint);
            return;
        };
        // Inside a recording only a cells-only one (the cache's own) may draw children from
        // their pictures, flattened into it; nothing else records there.
        let nested = self.frame.recorder.is_some();
        if self.frame.picture_cache.is_none() || (nested && !self.records_cells_only()) {
            self.with_child_size(x, y, node.size, paint);
            return;
        }
        let revision = component.revision();
        if !revision.is_declared() {
            self.with_child_size(x, y, node.size, paint);
            return;
        }
        let bounds = Rect::new(0, 0, width, height);
        let requested = translate_and_clip(
            self.origin_x.saturating_add(x),
            self.origin_y.saturating_add(y),
            LocalRect::terminal(bounds),
            self.frame.area(),
        );
        let clip = self.clip.intersection(requested);
        if clip.is_empty() {
            return;
        }
        let whole = clip.width == width && clip.height == height;
        let key = PictureKey {
            revision,
            size: Size::new(width, height),
            inherited: self.inherited_style,
            capabilities: self.frame.picture_capabilities(),
        };
        let Some(cache) = self.frame.picture_cache.as_deref_mut() else {
            return;
        };
        let (action, layout) = cache.begin(&node.id, key, node, whole, nested);
        let budget = cache.config().budget;
        match action {
            CacheAction::Paint => self.with_child_size(x, y, node.size, paint),
            CacheAction::Draw(picture) => {
                let drawn = self.draw_picture_cells(&picture, x, y).is_some();
                if let Some(cache) = self.frame.picture_cache.as_deref_mut() {
                    if drawn {
                        cache.drew(&node.id);
                    } else {
                        cache.replay_declined();
                    }
                }
                if !drawn {
                    self.with_child_size(x, y, node.size, paint);
                }
            }
            CacheAction::Record => {
                let outcome = self.paint_through(x, y, bounds, budget, paint).ok();
                if let Some(cache) = self.frame.picture_cache.as_deref_mut() {
                    cache.recorded(&node.id, key, layout, outcome);
                }
            }
            CacheAction::Confirm(cached) => {
                let outcome = self.paint_through(x, y, bounds, budget, paint).ok();
                if let Some(cache) = self.frame.picture_cache.as_deref_mut() {
                    cache.confirmed(&node.id, key, layout, &cached, outcome);
                }
            }
        }
    }
}
