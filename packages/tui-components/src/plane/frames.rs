//! Nested worlds through a stack of frames: the camera always lives in one *anchor* frame, and
//! moves between frames (re-roots) by [`PlaneState::rebase`] so nothing visibly moves.
//!
//! One global coordinate space cannot hold unbounded nesting: twenty levels that each shrink
//! 8× need positions to 1e-18 of the outermost world, beyond an `f64`. A [`FrameStack`] keeps
//! world coordinates relative instead. Each [`Frame`] has its own coordinates and is placed
//! inside its parent by a [`WorldTransform`] (frame → parent). The plane's camera, and the
//! [`PlaneIndex`](super::PlaneIndex) the caller builds each frame, are expressed in the anchor
//! frame, which follows the camera:
//!
//! - **Inward**: once a child frame of the anchor is drawn at [`FrameStackConfig::enter_zoom`]
//!   cells per child unit or more and the camera's center lies in it, the child becomes the
//!   anchor.
//! - **Outward**: once the anchor is drawn at less than [`FrameStackConfig::exit_zoom`], or the
//!   camera's center leaves the anchor's bounds by more than [`FrameStackConfig::exit_margin`],
//!   its parent becomes the anchor.
//!
//! `exit_zoom < enter_zoom` is the hysteresis: a frame just entered is drawn at least at
//! `enter_zoom`, so it is not left at once, and one just left is drawn below `exit_zoom`, so it
//! is not entered again. [`FrameStack::update`] applies these rules (several levels at once if
//! the camera jumped), rebases the [`PlaneState`] and returns the transform it applied, which
//! the caller applies to anything else holding anchor coordinates (the controller's gesture,
//! item transitions, its own rectangles).
//!
//! [`FrameStack::window`] flattens the frames worth drawing into anchor coordinates: a bounded
//! number of [`FrameStackConfig::ancestors`] above the anchor, and below them every frame the
//! viewport touches, down to the frames drawn smaller than [`FrameStackConfig::min_cells`]
//! (included, as points, but not descended into). The caller maps each frame's items through
//! [`FrameView::to_anchor`] into one index.
//!
//! [`FrameStack::lock`] locks the camera onto a rectangle given in any frame's coordinates
//! ([`PlaneState::lock`]); every [`FrameStack::update`] re-derives it in the current anchor, so
//! a flight many levels deep lands exactly even though its destination is not representable in
//! the frame it started from.
//!
//! Zoom limits ([`ZoomLimits`](super::ZoomLimits)) apply to manual zooms in the anchor frame:
//! keep `max` above `enter_zoom / s` for the smallest child scale `s`, and `min` below
//! `exit_zoom`, or manual zoom cannot reach a re-root.

use std::collections::BTreeMap;

use bmux_tui::geometry::Rect;

use super::camera::{PlaneCamera, PlaneState};
use super::geometry::{WorldRect, WorldTransform};

/// A stable, caller-owned identity of a frame.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct FrameId(pub u64);

/// A frame: its parent, where it sits in the parent, and its extent in its own coordinates.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Frame {
    /// The frame it is nested in; `None` for a root.
    pub parent: Option<FrameId>,
    /// Frame coordinates → parent coordinates (ignored for a root).
    pub placement: WorldTransform,
    /// Its extent in its own coordinates.
    pub bounds: WorldRect,
}

impl Frame {
    /// A root frame of `bounds`.
    #[must_use]
    pub const fn root(bounds: WorldRect) -> Self {
        Self {
            parent: None,
            placement: WorldTransform::IDENTITY,
            bounds,
        }
    }

    /// A frame of `bounds` nested in `parent` through `placement`.
    #[must_use]
    pub const fn nested(parent: FrameId, placement: WorldTransform, bounds: WorldRect) -> Self {
        Self {
            parent: Some(parent),
            placement,
            bounds,
        }
    }
}

/// When a [`FrameStack`] re-roots, and how much it flattens.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrameStackConfig {
    /// Enter a child drawn at this many cells per child unit or more (with the camera's center
    /// in it).
    pub enter_zoom: f64,
    /// Leave the anchor when it is drawn at fewer cells per unit than this. Below
    /// `enter_zoom`.
    pub exit_zoom: f64,
    /// Leave the anchor when the camera's center is outside its bounds grown by this fraction
    /// of their size on every side.
    pub exit_margin: f64,
    /// Ancestors of the anchor [`FrameStack::window`] includes.
    pub ancestors: usize,
    /// Frames drawn smaller than this many cells (their larger side) are included but not
    /// descended into.
    pub min_cells: f64,
}

impl FrameStackConfig {
    /// Enter at 0.5 cells per unit, leave below 0.125 or a quarter outside the bounds, two
    /// ancestors, descend to one cell.
    pub const DEFAULT: Self = Self {
        enter_zoom: 0.5,
        exit_zoom: 0.125,
        exit_margin: 0.25,
        ancestors: 2,
        min_cells: 1.0,
    };
}

impl Default for FrameStackConfig {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// A frame flattened into anchor coordinates by [`FrameStack::window`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameView {
    /// The frame.
    pub id: FrameId,
    /// Levels below the anchor (negative above it, 0 for frames at the anchor's level).
    pub depth: i32,
    /// Frame coordinates → anchor coordinates.
    pub to_anchor: WorldTransform,
    /// Its bounds in anchor coordinates.
    pub rect: WorldRect,
    /// Cells per frame unit with the camera the window was taken from.
    pub zoom: f64,
}

/// Caller-supplied nested frames and the anchor frame the camera is expressed in. See the
/// [module docs](self).
#[derive(Debug, Clone, PartialEq)]
pub struct FrameStack {
    /// Re-rooting and flattening policy.
    pub config: FrameStackConfig,
    frames: BTreeMap<FrameId, Frame>,
    /// Children of each frame, in the order they were first set (paint order).
    children: BTreeMap<FrameId, Vec<FrameId>>,
    anchor: FrameId,
    lock: Option<(FrameId, WorldRect)>,
}

impl FrameStack {
    /// A stack of one root frame `root`, anchored there.
    #[must_use]
    pub fn new(config: FrameStackConfig, root: FrameId, bounds: WorldRect) -> Self {
        let mut frames = BTreeMap::new();
        frames.insert(root, Frame::root(bounds));
        Self {
            config,
            frames,
            children: BTreeMap::new(),
            anchor: root,
            lock: None,
        }
    }

    /// The anchor frame: the camera's coordinates are this frame's.
    #[must_use]
    pub const fn anchor(&self) -> FrameId {
        self.anchor
    }

    /// The frame `id`.
    #[must_use]
    pub fn frame(&self, id: FrameId) -> Option<&Frame> {
        self.frames.get(&id)
    }

    /// The children of `id`, in paint order.
    #[must_use]
    pub fn children(&self, id: FrameId) -> &[FrameId] {
        self.children.get(&id).map_or(&[], Vec::as_slice)
    }

    /// How many frames the stack holds.
    #[must_use]
    pub fn len(&self) -> usize {
        self.frames.len()
    }

    /// Whether the stack holds no frames (never: the root stays).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    /// Add `id` or change it (its parent, placement or bounds). A frame whose parent is
    /// unknown, or that would be its own ancestor, or with an invalid placement, is refused
    /// (`false`). Changing the anchor's placement or an ancestor's moves the frames around it;
    /// the anchor's own content stays where it is drawn.
    pub fn set_frame(&mut self, id: FrameId, frame: Frame) -> bool {
        if let Some(parent) = frame.parent {
            if !self.frames.contains_key(&parent)
                || !frame.placement.is_valid()
                || self.is_ancestor_or_self(id, parent)
            {
                return false;
            }
        } else if self.frames.contains_key(&id) && self.frames[&id].parent.is_some() {
            // A nested frame does not become a second root.
            return false;
        }
        let old_parent = self.frames.get(&id).and_then(|f| f.parent);
        if old_parent != frame.parent {
            if let Some(old) = old_parent
                && let Some(list) = self.children.get_mut(&old)
            {
                list.retain(|child| *child != id);
            }
            if let Some(parent) = frame.parent {
                self.children.entry(parent).or_default().push(id);
            }
        }
        self.frames.insert(id, frame);
        true
    }

    /// Whether `ancestor` is `id` or one of its ancestors.
    fn is_ancestor_or_self(&self, ancestor: FrameId, mut id: FrameId) -> bool {
        loop {
            if id == ancestor {
                return true;
            }
            match self.frames.get(&id).and_then(|f| f.parent) {
                Some(parent) => id = parent,
                None => return false,
            }
        }
    }

    /// Remove `id` and everything nested in it (a root is not removed). When the anchor was
    /// among them, the nearest surviving ancestor becomes the anchor: `state` is rebased and
    /// the transform returned, as [`Self::update`] does.
    pub fn remove(&mut self, id: FrameId, state: &mut PlaneState) -> Option<WorldTransform> {
        let parent = self.frames.get(&id)?.parent?;
        let map = if self.is_ancestor_or_self(id, self.anchor) {
            let map = self.between(self.anchor, parent)?;
            state.rebase(&map);
            self.anchor = parent;
            Some(map)
        } else {
            None
        };
        if let Some(list) = self.children.get_mut(&parent) {
            list.retain(|child| *child != id);
        }
        let mut pending = vec![id];
        while let Some(next) = pending.pop() {
            self.frames.remove(&next);
            pending.extend(self.children.remove(&next).unwrap_or_default());
        }
        if self
            .lock
            .is_some_and(|(frame, _)| !self.frames.contains_key(&frame))
        {
            self.lock = None;
        }
        map
    }

    /// The transform from `id`'s coordinates to `ancestor`'s, composing placements upward.
    fn up_to(&self, mut id: FrameId, ancestor: FrameId) -> Option<WorldTransform> {
        let mut map = WorldTransform::IDENTITY;
        while id != ancestor {
            let frame = self.frames.get(&id)?;
            map = map.then(&frame.placement);
            id = frame.parent?;
        }
        Some(map)
    }

    /// The transform from `from`'s coordinates to `to`'s, through their nearest common
    /// ancestor (never through a farther one, so nearby frames stay precise however deep they
    /// are). `None` when either is unknown or they share no root.
    #[must_use]
    pub fn between(&self, from: FrameId, to: FrameId) -> Option<WorldTransform> {
        let mut to_chain = BTreeMap::new();
        let mut id = to;
        let mut depth = 0_usize;
        loop {
            let frame = self.frames.get(&id)?;
            to_chain.insert(id, depth);
            depth += 1;
            match frame.parent {
                Some(parent) => id = parent,
                None => break,
            }
        }
        let mut common = from;
        while !to_chain.contains_key(&common) {
            common = self.frames.get(&common)?.parent?;
        }
        let up = self.up_to(from, common)?;
        let down = self.up_to(to, common)?;
        Some(if down == WorldTransform::IDENTITY {
            up
        } else {
            up.then(&down.inverse())
        })
    }

    /// The transform from `id`'s coordinates to the anchor's.
    #[must_use]
    pub fn to_anchor(&self, id: FrameId) -> Option<WorldTransform> {
        self.between(id, self.anchor)
    }

    /// `rect`, given in `id`'s coordinates, in the anchor's.
    #[must_use]
    pub fn rect_in_anchor(&self, id: FrameId, rect: &WorldRect) -> Option<WorldRect> {
        self.to_anchor(id).map(|map| map.apply_rect(rect))
    }

    /// Make `id` the anchor, rebasing `state`; returns the transform applied (`None` when `id`
    /// is unknown, already the anchor, or unrelated).
    pub fn set_anchor(&mut self, id: FrameId, state: &mut PlaneState) -> Option<WorldTransform> {
        if id == self.anchor {
            return None;
        }
        let map = self.between(self.anchor, id)?;
        state.rebase(&map);
        self.anchor = id;
        self.relock(state);
        Some(map)
    }

    /// Lock the camera onto `rect` in `frame`'s coordinates ([`PlaneState::lock`]); every
    /// [`Self::update`] re-derives the rectangle in the anchor, so a destination many levels
    /// deep lands exactly. Returns whether `frame` is known.
    pub fn lock(&mut self, state: &mut PlaneState, frame: FrameId, rect: WorldRect) -> bool {
        let Some(in_anchor) = self.rect_in_anchor(frame, &rect) else {
            return false;
        };
        self.lock = Some((frame, rect));
        state.lock(in_anchor);
        true
    }

    /// Move the locked rectangle (a rectangle that morphs) to `rect` in `frame`'s coordinates
    /// ([`PlaneState::set_lock_rect`]). Returns whether the plane was locked and `frame` known.
    pub fn set_lock_rect(
        &mut self,
        state: &mut PlaneState,
        frame: FrameId,
        rect: WorldRect,
    ) -> bool {
        if state.locked().is_none() {
            self.lock = None;
            return false;
        }
        let Some(in_anchor) = self.rect_in_anchor(frame, &rect) else {
            return false;
        };
        self.lock = Some((frame, rect));
        state.set_lock_rect(in_anchor)
    }

    /// The locked rectangle and its frame, while the plane stays locked.
    #[must_use]
    pub const fn locked(&self) -> Option<(FrameId, WorldRect)> {
        self.lock
    }

    /// Re-derive the locked rectangle in the anchor (dropping it once the state was unlocked).
    fn relock(&mut self, state: &mut PlaneState) {
        if state.locked().is_none() {
            self.lock = None;
            return;
        }
        if let Some((frame, rect)) = self.lock
            && let Some(in_anchor) = self.rect_in_anchor(frame, &rect)
        {
            state.set_lock_rect(in_anchor);
        }
    }

    /// The child of the anchor the camera should enter, if any: the last (topmost) one drawn
    /// at `enter_zoom` or more with the camera's center inside.
    fn child_to_enter(&self, camera: PlaneCamera) -> Option<(FrameId, WorldTransform)> {
        self.children(self.anchor)
            .iter()
            .rev()
            .filter_map(|id| self.frames.get(id).map(|frame| (*id, frame)))
            .find(|(_, frame)| {
                let rect = frame.placement.apply_rect(&frame.bounds);
                camera.zoom * frame.placement.scale >= self.config.enter_zoom
                    && camera.x >= rect.x
                    && camera.x <= rect.right()
                    && camera.y >= rect.y
                    && camera.y <= rect.bottom()
            })
            .map(|(id, frame)| (id, frame.placement.inverse()))
    }

    /// Whether the camera should leave the anchor for its parent, and the transform to it.
    fn parent_to_exit(&self, camera: PlaneCamera) -> Option<(FrameId, WorldTransform)> {
        let frame = self.frames.get(&self.anchor)?;
        let parent = frame.parent?;
        let b = frame.bounds;
        let (mx, my) = (
            b.width * self.config.exit_margin,
            b.height * self.config.exit_margin,
        );
        let outside = camera.x < b.x - mx
            || camera.x > b.right() + mx
            || camera.y < b.y - my
            || camera.y > b.bottom() + my;
        (camera.zoom < self.config.exit_zoom || outside).then_some((parent, frame.placement))
    }

    /// Re-root as the drawn camera asks (see the [module docs](self)), several levels at once
    /// if need be, rebasing `state`, and re-derive a [`Self::lock`]'s rectangle in the anchor.
    /// Returns the transform applied (old anchor coordinates → new), or `None` when the anchor
    /// stayed. Call it after each [`PlaneState::step`] and camera change, before building the
    /// frame's index.
    pub fn update(&mut self, state: &mut PlaneState) -> Option<WorldTransform> {
        let mut total: Option<WorldTransform> = None;
        // A bound on levels per call: a jump across more is finished on the next calls.
        for _ in 0..256 {
            let camera = state.camera();
            let step = self
                .child_to_enter(camera)
                .or_else(|| self.parent_to_exit(camera));
            let Some((next, map)) = step else {
                break;
            };
            state.rebase(&map);
            self.anchor = next;
            total = Some(total.map_or(map, |t| t.then(&map)));
        }
        self.relock(state);
        total
    }

    /// The frames worth drawing with `camera` (in anchor coordinates) in `viewport`, into
    /// `out` (cleared first), parents before their children (paint order): up to
    /// [`FrameStackConfig::ancestors`] ancestors of the anchor whatever their extent, and below
    /// the topmost of them every frame that touches the view, not descending into frames
    /// smaller than [`FrameStackConfig::min_cells`] on screen.
    ///
    /// The anchor and its ancestors take their exact transform; other frames compose their
    /// parent's.
    pub fn window(&self, camera: PlaneCamera, viewport: Rect, out: &mut Vec<FrameView>) {
        out.clear();
        let view = camera.visible_world(viewport);
        // The anchor's chain up to the window's top, with exact transforms.
        let mut chain: BTreeMap<FrameId, (i32, WorldTransform)> = BTreeMap::new();
        let mut top = self.anchor;
        let mut map = WorldTransform::IDENTITY;
        chain.insert(top, (0, map));
        let mut depth = 0_i32;
        for _ in 0..self.config.ancestors {
            let Some(frame) = self.frames.get(&top) else {
                break;
            };
            let Some(parent) = frame.parent else {
                break;
            };
            map = map.then(&frame.placement);
            depth -= 1;
            top = parent;
            chain.insert(top, (depth, map));
        }
        // Ancestors: their transform is the inverse of the chain up to them.
        let chain: BTreeMap<FrameId, (i32, WorldTransform)> = chain
            .into_iter()
            .map(|(id, (d, up))| (id, (d, if d == 0 { up } else { up.inverse() })))
            .collect();
        let mut pending = vec![(top, chain[&top].0, chain[&top].1)];
        while let Some((id, depth, to_anchor)) = pending.pop() {
            let Some(frame) = self.frames.get(&id) else {
                continue;
            };
            let rect = to_anchor.apply_rect(&frame.bounds);
            let on_chain = chain.contains_key(&id);
            if !on_chain && !rect.intersects(&view) {
                continue;
            }
            let zoom = camera.zoom * to_anchor.scale;
            out.push(FrameView {
                id,
                depth,
                to_anchor,
                rect,
                zoom,
            });
            let cells = rect.width.max(rect.height) * camera.zoom;
            if cells < self.config.min_cells {
                continue;
            }
            // Reversed onto the stack so children are visited in paint order.
            for child in self.children(id).iter().rev() {
                let Some(child_frame) = self.frames.get(child) else {
                    continue;
                };
                let (child_depth, child_map) = chain
                    .get(child)
                    .copied()
                    .unwrap_or_else(|| (depth + 1, child_frame.placement.then(&to_anchor)));
                pending.push((*child, child_depth, child_map));
            }
        }
    }
}
