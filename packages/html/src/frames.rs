//! Frame documents shown in their `<iframe>`s: a page's snapshot with its frames' content
//! composed in.
//!
//! A frame document is a page of its own ([`Subdocument`]): it lays itself out (incrementally,
//! with its own caches) for a viewport the size of its `<iframe>`'s content box, and scrolls
//! its own panes. Its parent page owns the frame's root scroll offset (the document scrolls
//! inside the `<iframe>` like a scroll container) and composes the frame's latest snapshot
//! into its own: items moved to the content box, scrolled by the root offset, clipped to
//! the box (and to the clips around the `<iframe>`), with node and island ids namespaced by
//! the frame's [`FrameId`] ([`NodeId::in_frame`]). Nothing of the parent's layout or paint
//! is redone when a frame changes: composition copies the frame's culled snapshot.
//!
//! The `<iframe>` itself is listed as a scroll container of its parent's snapshot (its node,
//! content box, root offset and the frame document's extent), so hosts route wheel input
//! over it the way they do for panes ([`crate::LayoutEngine::scroll_frame`]).

use bmux_html_models::{CellPoint, FrameId, NodeId};
#[cfg(feature = "native")]
use bmux_html_models::{CellRect, LayoutSnapshot, ScrollContainer};

use crate::seams::SharedPage;

/// A frame document attached to an `<iframe>` of a page
/// ([`crate::LayoutEngine::attach_frame`]).
#[derive(Clone)]
pub struct Subdocument {
    /// The frame's id among the page's frames (unique across nested frames too).
    pub id: FrameId,
    /// The frame document's page.
    pub page: SharedPage,
    /// What goes when the frame does (its part of the page's memory).
    pub held: Option<std::rc::Rc<dyn std::any::Any>>,
}

impl std::fmt::Debug for Subdocument {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Subdocument")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

/// What lies under a cell of a page's latest layout inside a frame
/// ([`crate::LayoutEngine::frame_at`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHit {
    /// The frame.
    pub frame: FrameId,
    /// Its `<iframe>` element in the page that shows it (namespaced when that page is itself
    /// a frame of the top-level page).
    pub element: NodeId,
    /// The cell in the frame document's own coordinates (its root scroll applied).
    pub point: CellPoint,
}

/// A frame attached to a page: its document, root scroll and where the latest layout put it.
#[cfg(feature = "native")]
pub(crate) struct FrameSlot {
    pub sub: Subdocument,
    /// The frame document's root scroll offset (columns, rows).
    pub scroll: CellPoint,
    /// The frame document's extent in cells at the latest composition.
    pub extent: CellPoint,
    /// The `<iframe>`'s content box and the part of it that shows, in the latest layout.
    pub place: Option<(CellRect, CellRect)>,
}

#[cfg(feature = "native")]
impl FrameSlot {
    pub const fn new(sub: Subdocument) -> Self {
        Self {
            sub,
            scroll: CellPoint::new(0, 0),
            extent: CellPoint::new(0, 0),
            place: None,
        }
    }

    /// The largest root scroll offset for a content box of `size`.
    pub const fn max_scroll(&self, size: CellRect) -> CellPoint {
        CellPoint::new(
            self.extent.col.saturating_sub(size.width),
            self.extent.row.saturating_sub(size.height),
        )
    }

    /// Scroll the frame's root by `cols` / `rows` within its extent; whether it moved.
    pub fn scroll_by(&mut self, cols: i32, rows: i32) -> bool {
        let Some((content, _)) = self.place else {
            return false;
        };
        let max = self.max_scroll(content);
        let step = |at: u32, by: i32, max: u32| at.saturating_add_signed(by).min(max);
        let next = CellPoint::new(
            step(self.scroll.col, cols, max.col),
            step(self.scroll.row, rows, max.row),
        );
        let moved = next != self.scroll;
        self.scroll = next;
        moved
    }

    /// The frame-document cell under `point` of the page, when the frame shows there.
    pub fn local_point(&self, point: CellPoint) -> Option<CellPoint> {
        let (content, visible) = self.place?;
        visible.contains(point).then(|| {
            CellPoint::new(
                point.col - content.col + self.scroll.col,
                point.row - content.row + self.scroll.row,
            )
        })
    }
}

/// Where a frame's snapshot goes in its page's: cells move by `offset` (the content box
/// origin less the root scroll) and, for a shown snapshot, are clipped to `visible`.
#[cfg(feature = "native")]
#[derive(Debug, Clone, Copy)]
pub(crate) struct Placement {
    pub frame: FrameId,
    pub offset: (i64, i64),
    /// `None` for whole-document snapshots (nothing hidden is left out).
    pub visible: Option<CellRect>,
    /// Where the frame's painted items go in the page's boxes, rules, runs and islands:
    /// right after the `<iframe>`'s own items in paint order (`None`: after everything).
    pub at: Option<[usize; 4]>,
}

#[cfg(feature = "native")]
impl Placement {
    fn point(&self, point: CellPoint) -> Option<CellPoint> {
        let col = u32::try_from(i64::from(point.col) + self.offset.0).ok()?;
        let row = u32::try_from(i64::from(point.row) + self.offset.1).ok()?;
        Some(CellPoint::new(col, row))
    }

    fn rect(&self, rect: CellRect) -> Option<CellRect> {
        let at = self.point(CellPoint::new(rect.col, rect.row))?;
        Some(CellRect::new(at.col, at.row, rect.width, rect.height))
    }

    /// An item's clip in the page: its own (moved) within what shows of the frame.
    fn clip(&self, clip: Option<CellRect>) -> Result<Option<CellRect>, ()> {
        let moved = match clip {
            Some(clip) => Some(self.rect(clip).ok_or(())?),
            None => None,
        };
        Ok(match (moved, self.visible) {
            (Some(clip), Some(visible)) => Some(clip.intersection(&visible)),
            (clip, visible) => clip.or(visible),
        })
    }

    /// Whether an item with `rect` and `clip` (in the page) shows at all.
    fn shows(&self, rect: CellRect, clip: Option<CellRect>) -> bool {
        self.visible.is_none()
            || clip.is_some_and(|clip| !clip.intersection(&rect).is_empty() || rect.is_empty())
    }

    const fn node(&self, node: NodeId) -> NodeId {
        node.in_frame(self.frame)
    }
}

/// Merge `child` (a frame document's snapshot) into `parent` as `place` says. Painted items
/// go where the `<iframe>` paints (`place.at`); links, anchors and scroll containers are
/// appended in the frame's order. Returns the frame's focus targets, for the caller to put
/// where the `<iframe>` is in sequential focus order.
#[cfg(feature = "native")]
pub(crate) fn merge(
    parent: &mut LayoutSnapshot,
    child: &LayoutSnapshot,
    place: Placement,
) -> Vec<bmux_html_models::Focusable> {
    let links = merge_links(parent, child, place);
    merge_painted(parent, child, place, &links);
    merge_targets(parent, child, place)
}

/// Put `items` into `list` at `at` (its end when `None` or past it).
#[cfg(feature = "native")]
fn splice_at<T>(list: &mut Vec<T>, at: Option<usize>, items: Vec<T>) {
    let at = at.map_or(list.len(), |at| at.min(list.len()));
    list.splice(at..at, items);
}

/// The frame's links that show, appended; returns each child link's index in `parent`.
#[cfg(feature = "native")]
fn merge_links(
    parent: &mut LayoutSnapshot,
    child: &LayoutSnapshot,
    place: Placement,
) -> Vec<Option<u32>> {
    // The frame's links that survive, by their index in the child.
    let mut link_map = vec![None; child.links.len()];
    for (index, link) in child.links.iter().enumerate() {
        let rects: Vec<CellRect> = link
            .rects
            .iter()
            .filter_map(|&rect| {
                let rect = place.rect(rect)?;
                Some(
                    place
                        .visible
                        .map_or(rect, |visible| rect.intersection(&visible)),
                )
            })
            .filter(|rect| !rect.is_empty())
            .collect();
        if rects.is_empty() {
            continue;
        }
        link_map[index] = Some(u32::try_from(parent.links.len()).unwrap_or(u32::MAX));
        let mut link = link.clone();
        link.node = place.node(link.node);
        link.rects = rects;
        parent.links.push(link);
    }
    link_map
}

/// The frame's boxes, rules, text runs and islands that show, appended.
#[cfg(feature = "native")]
fn merge_painted(
    parent: &mut LayoutSnapshot,
    child: &LayoutSnapshot,
    place: Placement,
    link_map: &[Option<u32>],
) {
    let link = |index: Option<u32>| index.and_then(|i| link_map.get(i as usize).copied().flatten());
    let (mut boxes, mut rules, mut runs, mut islands) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for item in &child.boxes {
        let (Some(rect), Ok(clip)) = (place.rect(item.rect), place.clip(item.clip)) else {
            continue;
        };
        if place.shows(rect, clip) {
            let mut item = item.clone();
            item.node = place.node(item.node);
            item.rect = rect;
            item.clip = clip;
            boxes.push(item);
        }
    }
    for rule in &child.rules {
        let (Some(start), Ok(clip)) = (place.point(rule.start), place.clip(rule.clip)) else {
            continue;
        };
        let span = match rule.axis {
            bmux_html_models::RuleAxis::Horizontal => {
                CellRect::new(start.col, start.row, rule.length, 1)
            }
            bmux_html_models::RuleAxis::Vertical => {
                CellRect::new(start.col, start.row, 1, rule.length)
            }
        };
        if place.shows(span, clip) {
            rules.push(bmux_html_models::Rule {
                start,
                clip,
                ..*rule
            });
        }
    }
    for run in &child.runs {
        let (Some(origin), Ok(clip)) = (place.point(run.origin), place.clip(run.clip)) else {
            continue;
        };
        let rect = CellRect::new(origin.col, origin.row, run.width().max(1), 1);
        if place.shows(rect, clip) {
            let mut run = run.clone();
            run.node = place.node(run.node);
            run.context = place.node(run.context);
            run.origin = origin;
            run.clip = clip;
            run.link = link(run.link);
            runs.push(run);
        }
    }
    for island in &child.islands {
        let (Some(rect), Ok(clip)) = (place.rect(island.rect), place.clip(island.clip)) else {
            continue;
        };
        if place.shows(rect, clip) {
            let mut island = island.clone();
            island.id = island.id.in_frame(place.frame);
            island.node = place.node(island.node);
            island.rect = rect;
            island.clip = clip;
            island.link = link(island.link);
            islands.push(island);
        }
    }
    let at = |kind: usize| place.at.map(|at| at[kind]);
    splice_at(&mut parent.boxes, at(0), boxes);
    splice_at(&mut parent.rules, at(1), rules);
    splice_at(&mut parent.runs, at(2), runs);
    splice_at(&mut parent.islands, at(3), islands);
}

/// The frame's anchors and scroll containers that show, appended; returns its focus targets
/// that show.
#[cfg(feature = "native")]
fn merge_targets(
    parent: &mut LayoutSnapshot,
    child: &LayoutSnapshot,
    place: Placement,
) -> Vec<bmux_html_models::Focusable> {
    let mut focusables = Vec::new();
    let shows = |rect: CellRect| {
        place
            .visible
            .is_none_or(|visible| !visible.intersection(&rect).is_empty())
    };
    for target in &child.focusables {
        if let Some(rect) = place.rect(target.rect).filter(|&rect| shows(rect)) {
            let mut target = target.clone();
            target.node = place.node(target.node);
            target.rect = rect;
            focusables.push(target);
        }
    }
    for anchor in &child.anchors {
        if let Some(rect) = place.rect(anchor.rect).filter(|&rect| shows(rect)) {
            let mut anchor = anchor.clone();
            anchor.node = place.node(anchor.node);
            anchor.rect = rect;
            parent.anchors.push(anchor);
        }
    }
    for pane in &child.scroll_containers {
        let (Some(rect), Ok(clip)) = (place.rect(pane.rect), place.clip(pane.clip)) else {
            continue;
        };
        if place.shows(rect, clip) {
            parent.scroll_containers.push(ScrollContainer {
                node: place.node(pane.node),
                rect,
                clip,
                ..pane.clone()
            });
        }
    }
    focusables
}

/// The `<iframe>` `element` as a scroll container of its page's snapshot: its content box,
/// what shows of it, the frame's root offset and its document's extent.
#[cfg(feature = "native")]
pub(crate) fn frame_pane(element: NodeId, slot: &FrameSlot) -> Option<ScrollContainer> {
    let (content, visible) = slot.place?;
    Some(ScrollContainer {
        node: element,
        rect: content,
        clip: (visible != content).then_some(visible),
        offset: slot.scroll,
        extent: CellPoint::new(
            slot.extent.col.max(content.width),
            slot.extent.row.max(content.height),
        ),
        scrolls_x: true,
        scrolls_y: true,
    })
}
