use crate::types::{
    ExtensionRetainedLayerCacheEntry, ExtensionRetainedLayerCacheKey, PaneRect, PaneRenderBuffer,
};
use bmux_plugin::{
    ExtensionRect, RenderDamage, RenderLayerItem, RenderLayerScene as PluginRenderLayerScene,
    RenderOp, RenderSceneItem as PluginRenderSceneItem, TerminalRenderCapabilities,
    render_text_width_u16,
};
use bmux_presentation_scene::scene::CellBlock;
use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use super::{DamageCoalescingPolicy, DamageRect, coalesce_render_damage};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct RenderSceneItemKey(Arc<str>);

impl RenderSceneItemKey {
    pub(super) fn new(key: impl Into<Arc<str>>) -> Self {
        Self(key.into())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct RenderLayerScene {
    pub(super) revision: Option<u64>,
    pub(super) items: Vec<RenderSceneItem>,
}

impl RenderLayerScene {
    pub(super) const fn new(revision: Option<u64>, items: Vec<RenderSceneItem>) -> Self {
        Self { revision, items }
    }
}

/// One retained item: the extension's keyed render item, with the bounds and fingerprint the
/// diff compares.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct RenderSceneItem {
    pub(super) key: RenderSceneItemKey,
    pub(super) z: i16,
    pub(super) bounds: ExtensionRect,
    pub(super) content_fingerprint: u64,
    pub(super) item: RenderLayerItem,
}

impl RenderSceneItem {
    /// Retain `item` under `key`; a terminal graphic's protocol key is derived from `key`, so
    /// one item keeps one terminal image across frames.
    pub(super) fn new(key: impl Into<Arc<str>>, z: i16, mut item: RenderLayerItem) -> Self {
        let key = RenderSceneItemKey::new(key);
        if let RenderLayerItem::Graphic(graphic) = &mut item {
            graphic.key = retained_graphic_key_from_item_key(&key);
        }
        let bounds = item_bounds(&item);
        let content_fingerprint = retained_item_content_fingerprint(z, bounds, &item);
        Self {
            key,
            z,
            bounds,
            content_fingerprint,
            item,
        }
    }

    const fn is_graphic(&self) -> bool {
        matches!(self.item, RenderLayerItem::Graphic(_))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtensionRetainedLayerSnapshot {
    pub(super) surface_rect: ExtensionRect,
    pub(super) revision: Option<u64>,
    pub(super) items: Vec<RenderSceneItem>,
}

impl ExtensionRetainedLayerSnapshot {
    pub(super) const fn new(
        surface_rect: ExtensionRect,
        revision: Option<u64>,
        items: Vec<RenderSceneItem>,
    ) -> Self {
        Self {
            surface_rect,
            revision,
            items,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ExtensionLayerDiffPlan {
    pub(super) update_damage: RenderDamage,
    pub(super) stale_cleanup_damage: RenderDamage,
    pub(super) content_replay_damage: Vec<DamageRect>,
    pub(super) unchanged_items: Vec<RenderSceneItemKey>,
    pub(super) changed_items: Vec<RenderSceneItemKey>,
    pub(super) added_items: Vec<RenderSceneItemKey>,
    pub(super) removed_items: Vec<RenderSceneItemKey>,
    /// Items of a reused scene: unchanged, without having been compared.
    pub(super) reused_items: usize,
}

impl ExtensionLayerDiffPlan {
    /// The plan of a layer whose extension answered with the very scene it emitted last: nothing
    /// to update or clean up, its `items` all unchanged.
    pub(super) const fn reused(items: usize) -> Self {
        Self {
            update_damage: RenderDamage::None,
            stale_cleanup_damage: RenderDamage::None,
            content_replay_damage: Vec::new(),
            unchanged_items: Vec::new(),
            changed_items: Vec::new(),
            added_items: Vec::new(),
            removed_items: Vec::new(),
            reused_items: items,
        }
    }
}

pub(super) fn retained_snapshot_from_plugin_scene(
    surface_rect: ExtensionRect,
    scene: &PluginRenderLayerScene,
) -> ExtensionRetainedLayerSnapshot {
    ExtensionRetainedLayerSnapshot::new(
        surface_rect,
        scene.revision,
        scene
            .items
            .iter()
            .map(retained_item_from_plugin_item)
            .collect(),
    )
}

/// `items` in paint order (by z, then key), lowered to render items.
pub(super) fn retained_scene_items_to_render_items<'a>(
    items: impl IntoIterator<Item = &'a RenderSceneItem>,
) -> Vec<RenderLayerItem> {
    let mut sorted_items = items.into_iter().collect::<Vec<_>>();
    sorted_items.sort_by(|lhs, rhs| (lhs.z, &lhs.key).cmp(&(rhs.z, &rhs.key)));
    sorted_items
        .into_iter()
        .map(|item| item.item.clone())
        .collect()
}

/// The items `damage` repaints: those it touches, and terminal graphics (declared every frame).
pub(super) fn retained_scene_items_for_render_damage<'a>(
    items: &'a [RenderSceneItem],
    damage: &RenderDamage,
) -> Vec<&'a RenderSceneItem> {
    match damage {
        RenderDamage::None => items.iter().filter(|item| item.is_graphic()).collect(),
        RenderDamage::FullSurface => items.iter().collect(),
        RenderDamage::Regions(regions) => items
            .iter()
            .filter(|item| {
                item.is_graphic() || regions.iter().any(|region| item.bounds.intersects(*region))
            })
            .collect(),
    }
}

const fn item_intersects_rect(item: &RenderSceneItem, rect: ExtensionRect) -> bool {
    if !item.bounds.intersects(rect) {
        return false;
    }
    if let RenderLayerItem::Op(RenderOp::Border { rect: border, .. }) = &item.item
        && border.w >= 2
        && border.h >= 2
    {
        // A border only paints its 1-cell perimeter; a damage rect strictly inside
        // its interior (e.g. pane content_rect) does not touch any border cell.
        let interior_x = border.x.saturating_add(1);
        let interior_y = border.y.saturating_add(1);
        let interior_right = border.right().saturating_sub(1);
        let interior_bottom = border.bottom().saturating_sub(1);
        if rect.x >= interior_x
            && rect.y >= interior_y
            && rect.right() <= interior_right
            && rect.bottom() <= interior_bottom
        {
            return false;
        }
    }
    true
}

pub(super) fn retained_scene_item_damage_for_render_damage(
    items: &[RenderSceneItem],
    damage: &RenderDamage,
    surface_rect: ExtensionRect,
    policy: DamageCoalescingPolicy,
) -> RenderDamage {
    let full = [surface_rect];
    let damaged_rects: &[ExtensionRect] = match damage {
        RenderDamage::None => return RenderDamage::None,
        RenderDamage::FullSurface => &full,
        RenderDamage::Regions(regions) => regions.as_slice(),
    };
    let mut item_rects = Vec::new();
    for item in items {
        if damaged_rects
            .iter()
            .any(|rect| item_intersects_rect(item, *rect))
        {
            item_rects.push(item.bounds);
        }
    }
    if item_rects.is_empty() {
        return RenderDamage::None;
    }
    coalesce_render_damage(RenderDamage::Regions(item_rects), surface_rect, policy)
}

fn retained_item_from_plugin_item(item: &PluginRenderSceneItem) -> RenderSceneItem {
    RenderSceneItem::new(item.key.0.as_str(), item.z, item.item.clone())
}

/// The rectangle that bounds what `item` paints.
fn item_bounds(item: &RenderLayerItem) -> ExtensionRect {
    match item {
        RenderLayerItem::Op(RenderOp::TextRun { x, y, text, .. }) => ExtensionRect::new(
            *x,
            *y,
            render_text_width_u16(text),
            u16::from(!text.is_empty()),
        ),
        RenderLayerItem::Op(RenderOp::StyledText { x, y, spans }) => {
            let width = spans
                .iter()
                .map(|span| render_text_width_u16(&span.text))
                .fold(0_u16, u16::saturating_add);
            ExtensionRect::new(*x, *y, width, u16::from(width > 0))
        }
        RenderLayerItem::Op(
            RenderOp::FillRect { rect, .. }
            | RenderOp::ClearRect { rect, .. }
            | RenderOp::Border { rect, .. },
        ) => *rect,
        RenderLayerItem::Op(RenderOp::EraseRowSegment { x, y, width, .. }) => {
            ExtensionRect::new(*x, *y, *width, 1)
        }
        RenderLayerItem::Op(RenderOp::CellGrid { x, y, rows }) => {
            let height = u16::try_from(rows.len()).unwrap_or(u16::MAX);
            let width = rows
                .iter()
                .map(|row| u16::try_from(row.len()).unwrap_or(u16::MAX))
                .max()
                .unwrap_or(0);
            ExtensionRect::new(*x, *y, width, height)
        }
        RenderLayerItem::Op(RenderOp::Cells(block)) => block.rect(),
        RenderLayerItem::Graphic(graphic) => graphic.cell_rect,
        RenderLayerItem::Embed(embed) => embed.rect,
        RenderLayerItem::Picture(draw) => {
            draw.shown
                .iter()
                .fold(ExtensionRect::new(0, 0, 0, 0), |bounds, run| {
                    if bounds.w == 0 {
                        *run
                    } else {
                        let x = bounds.x.min(run.x);
                        let y = bounds.y.min(run.y);
                        ExtensionRect::new(
                            x,
                            y,
                            bounds.right().max(run.right()) - x,
                            bounds.bottom().max(run.bottom()) - y,
                        )
                    }
                })
        }
    }
}

pub(super) fn retained_graphic_key_from_item_key(key: &RenderSceneItemKey) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut hasher);
    hasher.finish().max(1)
}

pub(super) fn retained_layer_cache_key(
    surface_id: switchy_uuid::Uuid,
    layer: bmux_plugin::RenderExtensionLayer,
    capabilities: TerminalRenderCapabilities,
) -> ExtensionRetainedLayerCacheKey {
    ExtensionRetainedLayerCacheKey {
        surface_id,
        layer,
        capabilities_key: capabilities.cache_key(),
    }
}

pub(super) fn load_retained_layer_snapshot<'a>(
    pane_buffer: Option<&'a PaneRenderBuffer>,
    key: ExtensionRetainedLayerCacheKey,
    extension_name: &str,
) -> Option<&'a ExtensionRetainedLayerCacheEntry> {
    pane_buffer?
        .extension_retained_layer_cache
        .get(&key)?
        .get(extension_name)
}

/// Retain `snapshot`, built from the extension's `scene`, as what the layer last emitted.
#[allow(
    clippy::too_many_arguments, // Commits one layer snapshot under its surface/layer/extension key.
)]
pub(super) fn commit_retained_layer_snapshot(
    pane_buffers: &mut BTreeMap<switchy_uuid::Uuid, PaneRenderBuffer>,
    pane_id: switchy_uuid::Uuid,
    key: ExtensionRetainedLayerCacheKey,
    extension_name: &str,
    surface_id: switchy_uuid::Uuid,
    layer: bmux_plugin::RenderExtensionLayer,
    snapshot: &Arc<ExtensionRetainedLayerSnapshot>,
    scene: Option<&Arc<PluginRenderLayerScene>>,
) {
    let Some(buffer) = pane_buffers.get_mut(&pane_id) else {
        return;
    };
    let entry = ExtensionRetainedLayerCacheEntry {
        surface_id,
        layer,
        scene: scene.cloned(),
        snapshot: snapshot.clone(),
    };
    let by_extension = buffer
        .extension_retained_layer_cache
        .entry(key)
        .or_default();
    if let Some(existing) = by_extension.get_mut(extension_name) {
        *existing = entry;
    } else {
        by_extension.insert(Arc::from(extension_name), entry);
    }
}

pub(super) fn evict_retained_layer_snapshots_for_surface(
    pane_buffers: &mut BTreeMap<switchy_uuid::Uuid, PaneRenderBuffer>,
    pane_id: switchy_uuid::Uuid,
    surface_id: switchy_uuid::Uuid,
) {
    let Some(buffer) = pane_buffers.get_mut(&pane_id) else {
        return;
    };
    buffer
        .extension_retained_layer_cache
        .retain(|key, _| key.surface_id != surface_id);
}

// Borders paint a perimeter, not their interior bounding box. Preserve that
// footprint for updates and cleanup before any downstream coalescing.
fn item_damage(item: &RenderSceneItem) -> Vec<ExtensionRect> {
    if let RenderLayerItem::Op(RenderOp::Border { rect, .. }) = &item.item
        && rect.w >= 2
        && rect.h >= 2
    {
        return vec![
            ExtensionRect::new(rect.x, rect.y, rect.w, 1),
            ExtensionRect::new(rect.x, rect.y.saturating_add(rect.h - 1), rect.w, 1),
            ExtensionRect::new(rect.x, rect.y.saturating_add(1), 1, rect.h - 2),
            ExtensionRect::new(
                rect.x.saturating_add(rect.w - 1),
                rect.y.saturating_add(1),
                1,
                rect.h - 2,
            ),
        ];
    }
    vec![item.bounds]
}

pub(super) fn build_extension_layer_diff_plan(
    previous: Option<&ExtensionRetainedLayerSnapshot>,
    current: Option<&ExtensionRetainedLayerSnapshot>,
    content_rect: PaneRect,
    policy: DamageCoalescingPolicy,
) -> ExtensionLayerDiffPlan {
    let mut update_rects = Vec::new();
    let mut cleanup_rects = Vec::new();
    let mut unchanged_items = Vec::new();
    let mut changed_items = Vec::new();
    let mut added_items = Vec::new();
    let mut removed_items = Vec::new();

    match (previous, current) {
        (None, None) => {}
        (None, Some(current)) => {
            update_rects.extend(current.items.iter().flat_map(item_damage));
            added_items.extend(current.items.iter().map(|item| item.key.clone()));
        }
        (Some(previous), None) => {
            cleanup_rects.extend(previous.items.iter().flat_map(item_damage));
            removed_items.extend(previous.items.iter().map(|item| item.key.clone()));
        }
        (Some(previous), Some(current)) if previous.surface_rect != current.surface_rect => {
            cleanup_rects.push(previous.surface_rect);
            update_rects.extend(current.items.iter().flat_map(item_damage));
            changed_items.extend(current.items.iter().map(|item| item.key.clone()));
            removed_items.extend(previous.items.iter().map(|item| item.key.clone()));
        }
        (Some(previous), Some(current)) => {
            let previous_items = previous
                .items
                .iter()
                .map(|item| (&item.key, item))
                .collect::<BTreeMap<_, _>>();
            let current_items = current
                .items
                .iter()
                .map(|item| (&item.key, item))
                .collect::<BTreeMap<_, _>>();

            for item in &current.items {
                match previous_items.get(&item.key) {
                    None => {
                        update_rects.extend(item_damage(item));
                        added_items.push(item.key.clone());
                    }
                    Some(previous_item) if retained_items_equivalent(previous_item, item) => {
                        unchanged_items.push(item.key.clone());
                    }
                    Some(previous_item) => {
                        update_rects.extend(item_damage(item));
                        if matches!(
                            previous_item.item,
                            RenderLayerItem::Op(RenderOp::Border { .. })
                        ) {
                            cleanup_rects.extend(item_damage(previous_item));
                        } else {
                            cleanup_rects.extend(no_longer_painted(previous_item, item));
                        }
                        changed_items.push(item.key.clone());
                    }
                }
            }

            for item in &previous.items {
                if !current_items.contains_key(&item.key) {
                    cleanup_rects.extend(item_damage(item));
                    removed_items.push(item.key.clone());
                }
            }
        }
    }

    let update_surface_rect = current
        .map_or_else(
            || previous.map(|snapshot| snapshot.surface_rect),
            |snapshot| Some(snapshot.surface_rect),
        )
        .unwrap_or_else(|| ExtensionRect::new(0, 0, 0, 0));
    let cleanup_surface_rect = previous
        .map_or_else(
            || current.map(|snapshot| snapshot.surface_rect),
            |snapshot| Some(snapshot.surface_rect),
        )
        .unwrap_or_else(|| ExtensionRect::new(0, 0, 0, 0));
    let update_damage = coalesce_render_damage(
        RenderDamage::from_rects(update_rects),
        update_surface_rect,
        policy,
    );
    let stale_cleanup_damage = coalesce_render_damage(
        RenderDamage::from_rects(cleanup_rects),
        cleanup_surface_rect,
        policy,
    );
    let content_replay_damage = render_damage_content_rects(&stale_cleanup_damage, content_rect);
    ExtensionLayerDiffPlan {
        update_damage,
        stale_cleanup_damage,
        content_replay_damage,
        unchanged_items,
        changed_items,
        added_items,
        removed_items,
        reused_items: 0,
    }
}

fn retained_items_equivalent(previous: &RenderSceneItem, current: &RenderSceneItem) -> bool {
    previous.z == current.z
        && previous.bounds == current.bounds
        && previous.content_fingerprint == current.content_fingerprint
}

/// Where `previous` painted and `current` does not. Within its bounds an item may let show what is
/// beneath it: a border does all inside it, and cells do where they are transparent.
fn no_longer_painted(previous: &RenderSceneItem, current: &RenderSceneItem) -> Vec<ExtensionRect> {
    // Most changes: a text that says something else where it was.
    if fills_its_bounds(&current.item) && rect_contains_rect(current.bounds, previous.bounds) {
        return Vec::new();
    }
    let mut left = painted_rects(&previous.item);
    let painted = painted_rects(&current.item);
    if left == painted {
        return Vec::new();
    }
    for rect in painted {
        if left.iter().any(|old| old.intersects(rect)) {
            left = left
                .into_iter()
                .flat_map(|old| rect_difference(old, rect))
                .collect();
        }
    }
    left
}

/// Whether `item` paints every cell within its bounds.
const fn fills_its_bounds(item: &RenderLayerItem) -> bool {
    !matches!(
        item,
        RenderLayerItem::Op(RenderOp::Border { .. } | RenderOp::Cells(_))
            | RenderLayerItem::Picture(_)
    )
}

/// The rectangles of the cells `item` paints.
fn painted_rects(item: &RenderLayerItem) -> Vec<ExtensionRect> {
    let RenderLayerItem::Op(RenderOp::Cells(block)) = item else {
        return item.painted_rects();
    };
    let mut rects: Vec<ExtensionRect> = Vec::new();
    // The rectangles that reach down to the row before.
    let mut open: Vec<usize> = Vec::new();
    for row in 0..block.height {
        let mut reached = Vec::new();
        for (x, w) in painted_runs(block, row) {
            let y = block.y.saturating_add(row);
            let above = open
                .iter()
                .copied()
                .find(|index| (rects[*index].x, rects[*index].w) == (x, w));
            reached.push(above.unwrap_or(rects.len()));
            match above {
                Some(index) => rects[index].h += 1,
                None => rects.push(ExtensionRect::new(x, y, w, 1)),
            }
        }
        open = reached;
    }
    rects
}

/// The columns, and how many, of each run of cells that `block` paints in its `row`.
fn painted_runs(block: &CellBlock, row: u16) -> Vec<(u16, u16)> {
    let mut runs: Vec<(u16, u16)> = Vec::new();
    // Where the last symbol ends: a wide one paints the transparent cells after it.
    let mut end = 0;
    for column in 0..block.width {
        if let Some(symbol) = block.get(column, row).and_then(|cell| cell.symbol.as_ref()) {
            end = column.saturating_add(symbol.width().max(1));
        }
        if column >= end {
            continue;
        }
        let x = block.x.saturating_add(column);
        match runs.last_mut() {
            Some((start, w)) if start.saturating_add(*w) == x => *w += 1,
            _ => runs.push((x, 1)),
        }
    }
    runs
}

fn rect_difference(old: ExtensionRect, new: ExtensionRect) -> Vec<ExtensionRect> {
    if old.is_empty() || rect_contains_rect(new, old) {
        return Vec::new();
    }
    if new.is_empty() || !old.intersects(new) {
        return vec![old];
    }
    let x1 = old.x.max(new.x);
    let y1 = old.y.max(new.y);
    let x2 = old.right().min(new.right());
    let y2 = old.bottom().min(new.bottom());
    let intersection = ExtensionRect::new(x1, y1, x2.saturating_sub(x1), y2.saturating_sub(y1));
    let candidates = [
        ExtensionRect::new(old.x, old.y, old.w, intersection.y.saturating_sub(old.y)),
        ExtensionRect::new(
            old.x,
            intersection.bottom(),
            old.w,
            old.bottom().saturating_sub(intersection.bottom()),
        ),
        ExtensionRect::new(
            old.x,
            intersection.y,
            intersection.x.saturating_sub(old.x),
            intersection.h,
        ),
        ExtensionRect::new(
            intersection.right(),
            intersection.y,
            old.right().saturating_sub(intersection.right()),
            intersection.h,
        ),
    ];
    candidates
        .into_iter()
        .filter(|rect| !rect.is_empty())
        .collect()
}

const fn rect_contains_rect(outer: ExtensionRect, inner: ExtensionRect) -> bool {
    inner.is_empty()
        || (!outer.is_empty()
            && inner.x >= outer.x
            && inner.y >= outer.y
            && inner.right() <= outer.right()
            && inner.bottom() <= outer.bottom())
}

fn render_damage_content_rects(damage: &RenderDamage, content: PaneRect) -> Vec<DamageRect> {
    let rects = match damage {
        RenderDamage::None => Vec::new(),
        RenderDamage::FullSurface => vec![ExtensionRect::new(
            content.x, content.y, content.w, content.h,
        )],
        RenderDamage::Regions(regions) => regions.clone(),
    };
    rects
        .into_iter()
        .filter_map(|rect| {
            let x1 = rect.x.max(content.x);
            let y1 = rect.y.max(content.y);
            let x2 = rect.right().min(content.x.saturating_add(content.w));
            let y2 = rect.bottom().min(content.y.saturating_add(content.h));
            (x1 < x2 && y1 < y2).then_some(DamageRect::new(
                x1.saturating_sub(content.x),
                y1.saturating_sub(content.y),
                x2.saturating_sub(x1),
                y2.saturating_sub(y1),
            ))
        })
        .collect()
}

fn retained_item_content_fingerprint(z: i16, bounds: ExtensionRect, item: &RenderLayerItem) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    z.hash(&mut hasher);
    hash_rect(&mut hasher, bounds);
    item.hash(&mut hasher);
    hasher.finish()
}

fn hash_rect(hasher: &mut impl Hasher, rect: ExtensionRect) {
    rect.x.hash(hasher);
    rect.y.hash(hasher);
    rect.w.hash(hasher);
    rect.h.hash(hasher);
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_plugin::RenderStyle;

    fn content_rect() -> PaneRect {
        PaneRect {
            x: 0,
            y: 0,
            w: 20,
            h: 10,
        }
    }

    fn surface_rect() -> ExtensionRect {
        ExtensionRect::new(0, 0, 20, 10)
    }

    fn text_item(key: &str, x: u16, y: u16, text: &str) -> RenderSceneItem {
        RenderSceneItem::new(
            key,
            0,
            RenderLayerItem::Op(RenderOp::text_run(x, y, text, RenderStyle::default())),
        )
    }

    fn snapshot(items: Vec<RenderSceneItem>) -> ExtensionRetainedLayerSnapshot {
        ExtensionRetainedLayerSnapshot::new(surface_rect(), Some(1), items)
    }

    fn diff(
        previous: Option<&ExtensionRetainedLayerSnapshot>,
        current: Option<&ExtensionRetainedLayerSnapshot>,
    ) -> ExtensionLayerDiffPlan {
        build_extension_layer_diff_plan(
            previous,
            current,
            content_rect(),
            DamageCoalescingPolicy::default(),
        )
    }

    fn damage_regions(damage: &RenderDamage) -> &[ExtensionRect] {
        match damage {
            RenderDamage::Regions(regions) => regions,
            RenderDamage::None => &[],
            RenderDamage::FullSurface => panic!("expected regional damage, got full surface"),
        }
    }

    #[test]
    fn retained_layer_cache_inserts_loads_updates_and_evicts_snapshots() {
        let pane_id = switchy_uuid::Uuid::from_u128(1);
        let surface_id = switchy_uuid::Uuid::from_u128(2);
        let extension_name = "test.extension";
        let key = retained_layer_cache_key(
            surface_id,
            bmux_plugin::RenderExtensionLayer::AfterPaneContent,
            TerminalRenderCapabilities::default(),
        );
        let initial = snapshot(vec![text_item("header", 1, 0, "HEAD")]);
        let mut pane_buffers = BTreeMap::from([(pane_id, PaneRenderBuffer::default())]);

        commit_retained_layer_snapshot(
            &mut pane_buffers,
            pane_id,
            key,
            extension_name,
            surface_id,
            bmux_plugin::RenderExtensionLayer::AfterPaneContent,
            &Arc::new(initial.clone()),
            None,
        );
        let loaded = &load_retained_layer_snapshot(pane_buffers.get(&pane_id), key, extension_name)
            .expect("retained snapshot should load from cache")
            .snapshot;
        assert_eq!(loaded.surface_rect, initial.surface_rect);
        assert_eq!(loaded.revision, initial.revision);
        assert_eq!(loaded.items.len(), 1);
        assert_eq!(loaded.items[0].key, RenderSceneItemKey::new("header"));
        assert_eq!(loaded.items[0].bounds, ExtensionRect::new(1, 0, 4, 1));

        let updated = ExtensionRetainedLayerSnapshot::new(
            surface_rect(),
            Some(2),
            vec![text_item("header", 1, 0, "HEADER")],
        );
        commit_retained_layer_snapshot(
            &mut pane_buffers,
            pane_id,
            key,
            extension_name,
            surface_id,
            bmux_plugin::RenderExtensionLayer::AfterPaneContent,
            &Arc::new(updated),
            None,
        );
        let loaded = &load_retained_layer_snapshot(pane_buffers.get(&pane_id), key, extension_name)
            .expect("updated retained snapshot should load from cache")
            .snapshot;
        assert_eq!(loaded.revision, Some(2));
        assert_eq!(loaded.items[0].bounds, ExtensionRect::new(1, 0, 6, 1));

        evict_retained_layer_snapshots_for_surface(&mut pane_buffers, pane_id, surface_id);
        assert!(
            load_retained_layer_snapshot(pane_buffers.get(&pane_id), key, extension_name).is_none()
        );
    }

    #[test]
    fn retained_items_report_bounds_and_content_fingerprints() {
        let text = text_item("text", 2, 3, "hello");
        assert_eq!(text.bounds, ExtensionRect::new(2, 3, 5, 1));

        let changed = text_item("text", 2, 3, "HELLO");
        assert_ne!(text.content_fingerprint, changed.content_fingerprint);

        let fill = RenderSceneItem::new(
            "fill",
            0,
            RenderLayerItem::Op(RenderOp::fill_rect(
                ExtensionRect::new(4, 1, 3, 2),
                '#',
                RenderStyle::default(),
            )),
        );
        assert_eq!(fill.bounds, ExtensionRect::new(4, 1, 3, 2));
    }

    #[test]
    fn diff_unchanged_item_has_no_damage() {
        let previous = snapshot(vec![text_item("header", 1, 0, "HEAD")]);
        let current = snapshot(vec![text_item("header", 1, 0, "HEAD")]);

        let plan = diff(Some(&previous), Some(&current));

        assert_eq!(plan.update_damage, RenderDamage::None);
        assert_eq!(plan.stale_cleanup_damage, RenderDamage::None);
        assert_eq!(
            plan.unchanged_items,
            vec![RenderSceneItemKey::new("header")]
        );
    }

    #[test]
    fn diff_added_item_updates_new_bounds() {
        let current = snapshot(vec![text_item("header", 1, 0, "HEAD")]);

        let plan = diff(None, Some(&current));

        assert_eq!(
            damage_regions(&plan.update_damage),
            &[ExtensionRect::new(1, 0, 4, 1)]
        );
        assert_eq!(plan.stale_cleanup_damage, RenderDamage::None);
        assert_eq!(plan.added_items, vec![RenderSceneItemKey::new("header")]);
    }

    #[test]
    fn diff_removed_item_cleans_old_bounds_and_replays_content() {
        let previous = snapshot(vec![text_item("header", 1, 0, "HEAD")]);

        let plan = diff(Some(&previous), None);

        assert_eq!(plan.update_damage, RenderDamage::None);
        assert_eq!(
            damage_regions(&plan.stale_cleanup_damage),
            &[ExtensionRect::new(1, 0, 4, 1)]
        );
        assert_eq!(
            plan.content_replay_damage,
            vec![DamageRect::new(1, 0, 4, 1)]
        );
        assert_eq!(plan.removed_items, vec![RenderSceneItemKey::new("header")]);
    }

    #[test]
    fn diff_moved_item_cleans_old_and_updates_new_bounds() {
        let previous = snapshot(vec![text_item("paddle", 1, 1, "▌")]);
        let current = snapshot(vec![text_item("paddle", 1, 3, "▌")]);

        let plan = diff(Some(&previous), Some(&current));

        assert_eq!(
            damage_regions(&plan.update_damage),
            &[ExtensionRect::new(1, 3, 1, 1)]
        );
        assert_eq!(
            damage_regions(&plan.stale_cleanup_damage),
            &[ExtensionRect::new(1, 1, 1, 1)]
        );
        assert_eq!(plan.changed_items, vec![RenderSceneItemKey::new("paddle")]);
    }

    #[test]
    fn diff_changed_same_bounds_updates_without_cleanup() {
        let previous = snapshot(vec![text_item("score", 2, 0, "1")]);
        let current = snapshot(vec![text_item("score", 2, 0, "2")]);

        let plan = diff(Some(&previous), Some(&current));

        assert_eq!(
            damage_regions(&plan.update_damage),
            &[ExtensionRect::new(2, 0, 1, 1)]
        );
        assert_eq!(plan.stale_cleanup_damage, RenderDamage::None);
        assert_eq!(plan.changed_items, vec![RenderSceneItemKey::new("score")]);
    }

    #[test]
    fn diff_changed_shrink_cleans_old_and_updates_new() {
        let previous = snapshot(vec![text_item("header", 1, 0, "HEADER")]);
        let current = snapshot(vec![text_item("header", 1, 0, "HEAD")]);

        let plan = diff(Some(&previous), Some(&current));

        assert_eq!(
            damage_regions(&plan.update_damage),
            &[ExtensionRect::new(1, 0, 4, 1)]
        );
        assert_eq!(
            damage_regions(&plan.stale_cleanup_damage),
            &[ExtensionRect::new(5, 0, 2, 1)]
        );
        assert_eq!(
            plan.content_replay_damage,
            vec![DamageRect::new(5, 0, 2, 1)]
        );
    }

    #[test]
    fn diff_changed_expansion_updates_new_without_cleanup() {
        let previous = snapshot(vec![text_item("header", 1, 0, "HEAD")]);
        let current = snapshot(vec![text_item("header", 1, 0, "HEADER")]);

        let plan = diff(Some(&previous), Some(&current));

        assert_eq!(
            damage_regions(&plan.update_damage),
            &[ExtensionRect::new(1, 0, 6, 1)]
        );
        assert_eq!(plan.stale_cleanup_damage, RenderDamage::None);
    }

    /// A border that reaches out of its pane is kept as the cells inside it (one side of it
    /// here). The border that follows covers those, but paints other cells.
    #[test]
    fn diff_changed_cells_clean_what_a_larger_border_does_not_paint() {
        let border = |rect| {
            RenderSceneItem::new(
                "frame",
                0,
                RenderLayerItem::Op(RenderOp::border(
                    rect,
                    bmux_plugin::BorderGlyphs::square(),
                    RenderStyle::default(),
                )),
            )
        };
        let mut side = CellBlock::transparent(0, 0, 8, 10);
        for row in 0..10 {
            side.set(
                7,
                row,
                bmux_presentation_scene::scene::SceneCell::new('│', RenderStyle::default()),
            );
        }
        let side = RenderSceneItem::new("frame", 0, RenderLayerItem::Op(RenderOp::Cells(side)));
        let previous = snapshot(vec![side.clone()]);
        let current = snapshot(vec![border(surface_rect())]);

        let plan = diff(Some(&previous), Some(&current));
        assert_eq!(
            damage_regions(&plan.stale_cleanup_damage),
            &[ExtensionRect::new(7, 1, 1, 8)]
        );
        assert_eq!(plan.content_replay_damage, [DamageRect::new(7, 1, 1, 8)]);

        // Cells painted where they were need nothing cleaned.
        let mut same = side;
        same.content_fingerprint += 1;
        let plan = diff(Some(&previous), Some(&snapshot(vec![same])));
        assert_eq!(plan.stale_cleanup_damage, RenderDamage::None);
    }

    #[test]
    fn a_wide_symbol_paints_the_transparent_cell_after_it() {
        let mut block = CellBlock::transparent(2, 3, 6, 2);
        let cell = |ch| bmux_presentation_scene::scene::SceneCell::new(ch, RenderStyle::default());
        block.set(1, 0, cell('中'));
        block.set(4, 0, cell('x'));
        block.set(4, 1, cell('x'));
        assert_eq!(
            painted_rects(&RenderLayerItem::Op(RenderOp::Cells(block))),
            [
                ExtensionRect::new(3, 3, 2, 1),
                ExtensionRect::new(6, 3, 1, 2)
            ]
        );
    }

    #[test]
    fn diff_surface_rect_change_cleans_previous_surface_and_updates_current_items() {
        let previous = snapshot(vec![text_item("header", 1, 0, "HEAD")]);
        let current = ExtensionRetainedLayerSnapshot::new(
            ExtensionRect::new(0, 0, 30, 10),
            Some(2),
            vec![text_item("header", 1, 0, "HEAD")],
        );

        let plan = diff(Some(&previous), Some(&current));

        assert_eq!(
            damage_regions(&plan.stale_cleanup_damage),
            &[surface_rect()]
        );
        assert_eq!(
            damage_regions(&plan.update_damage),
            &[ExtensionRect::new(1, 0, 4, 1)]
        );
    }

    #[test]
    fn diff_revision_only_change_with_unchanged_items_has_no_cleanup() {
        let previous = ExtensionRetainedLayerSnapshot::new(
            surface_rect(),
            Some(1),
            vec![text_item("header", 1, 0, "HEAD")],
        );
        let current = ExtensionRetainedLayerSnapshot::new(
            surface_rect(),
            Some(2),
            vec![text_item("header", 1, 0, "HEAD")],
        );

        let plan = diff(Some(&previous), Some(&current));

        assert_eq!(plan.update_damage, RenderDamage::None);
        assert_eq!(plan.stale_cleanup_damage, RenderDamage::None);
        assert_eq!(
            plan.unchanged_items,
            vec![RenderSceneItemKey::new("header")]
        );
    }
}
