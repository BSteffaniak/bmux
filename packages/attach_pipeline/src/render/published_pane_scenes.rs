//! Pane-attached published surfaces, painted through the retained extension
//! engine.
//!
//! A surface published with `PluginSurfaceTarget::Pane { surface, depth }` is
//! drawn in that pane's own stages: under its content (showing only through
//! transparent pane cells and keeping the pane's background) or over it. This
//! adapter presents every such surface to the retained extension pipeline, which
//! owns keyed diffing, stale cleanup, under-cell blending and terminal graphics,
//! so published producers get exactly the behaviour render extensions have,
//! without a per-frame callback.

use std::collections::BTreeMap;
use std::sync::Arc;
use switchy_thread::sync::RwLock;

use bmux_plugin::surface::{PluginSurface, PluginSurfaceRegistry, PluginSurfaceTarget};
use bmux_plugin::{
    AttachRenderExtension, ContentEmbed, ExtensionRect, RenderExtensionContext,
    RenderExtensionLayer, RenderLayerItem, RenderLayerScene, RenderLinks, RenderOp,
    RenderSceneItem, RenderSceneItemKey, RenderSurfaceRole,
};
use bmux_presentation_scene::scene::{CellBlock, PaneDepth, SceneCell, SceneSymbol};
use switchy_uuid::Uuid;

use super::visible_segments::render_ops_to_cells;

/// What one pane shows at one depth: the published surfaces in stacking order.
#[derive(Default)]
struct PaneLayer {
    revision: u64,
    surfaces: Vec<Arc<PluginSurface>>,
}

struct CachedLayerScene {
    revision: u64,
    surface_rect: ExtensionRect,
    occluders: Vec<ExtensionRect>,
    scene: Arc<RenderLayerScene>,
}

/// Adapter from a surface registry to the retained extension pipeline. Hosts
/// keep one per registry for the life of the view: the pipeline reuses what an
/// extension sampled by its identity.
pub struct PublishedPaneScenes {
    registry: Arc<PluginSurfaceRegistry>,
    /// The registry's change counter, read once per frame: nothing is rebuilt
    /// while it stands still.
    changes: switchy_thread::sync::Mutex<switchy_async::sync::watch::Receiver<u64>>,
    layers: RwLock<BTreeMap<(Uuid, bool), Arc<PaneLayer>>>,
    /// Cached built `RenderLayerScene` per `(surface_id, is_under)` so repeated
    /// samples at the same revision, rect, and occluders share one `Arc`.
    scene_cache: RwLock<BTreeMap<(Uuid, bool), CachedLayerScene>>,
    /// Source of layer revisions: a layer keeps its revision while its content
    /// is unchanged, so the pipeline reuses its sample.
    next_revision: switchy_thread::sync::atomic::AtomicU64,
}

impl PublishedPaneScenes {
    #[must_use]
    pub fn new(registry: Arc<PluginSurfaceRegistry>) -> Self {
        let mut changes = registry.subscribe();
        // Rebuild on the first frame.
        changes.mark_changed();
        Self {
            registry,
            changes: switchy_thread::sync::Mutex::new(changes),
            layers: RwLock::new(BTreeMap::new()),
            scene_cache: RwLock::new(BTreeMap::new()),
            next_revision: switchy_thread::sync::atomic::AtomicU64::new(1),
        }
    }

    /// Whether this adapter reads `registry`.
    #[must_use]
    pub fn reads(&self, registry: &Arc<PluginSurfaceRegistry>) -> bool {
        Arc::ptr_eq(&self.registry, registry)
    }

    fn layer_key(surface: Uuid, layer: RenderExtensionLayer) -> (Uuid, bool) {
        (surface, layer == RenderExtensionLayer::BeforePaneContent)
    }
}

/// Whether two stacks of surfaces draw the same thing (snapshot revisions aside).
fn same_content(previous: &[Arc<PluginSurface>], next: &[Arc<PluginSurface>]) -> bool {
    previous.len() == next.len()
        && previous.iter().zip(next).all(|(left, right)| {
            // A surface a change set left alone is the same shared surface.
            Arc::ptr_eq(left, right)
                || left.id == right.id
                    && left.layer == right.layer
                    && left.z == right.z
                    && left.ops == right.ops
                    && left.items == right.items
        })
}

const fn depth_is_under(depth: PaneDepth) -> bool {
    matches!(depth, PaneDepth::UnderContent)
}

impl AttachRenderExtension for PublishedPaneScenes {
    fn name(&self) -> &'static str {
        "bmux.presentation.pane-scenes"
    }

    fn refresh_state(&self) {
        let changed = self.changes.lock().is_ok_and(|mut changes| {
            let changed = changes.has_changed().unwrap_or(false);
            changes.borrow_and_update();
            changed
        });
        if !changed {
            return;
        }
        let mut grouped: BTreeMap<(Uuid, bool), Vec<Arc<PluginSurface>>> = BTreeMap::new();
        for surface in self.registry.surface_arcs() {
            let PluginSurfaceTarget::Pane {
                surface: pane,
                depth,
            } = surface.target
            else {
                continue;
            };
            if !surface.visible {
                continue;
            }
            grouped
                .entry((pane, depth_is_under(depth)))
                .or_default()
                .push(surface);
        }
        let Ok(mut current) = self.layers.write() else {
            return;
        };
        let mut layers = BTreeMap::new();
        for (key, mut surfaces) in grouped {
            surfaces.sort_by(|left, right| {
                (
                    left.layer,
                    left.z,
                    &left.id.owner_plugin_id,
                    &left.id.local_id,
                )
                    .cmp(&(
                        right.layer,
                        right.z,
                        &right.id.owner_plugin_id,
                        &right.id.local_id,
                    ))
            });
            // A layer whose surfaces only moved to a newer snapshot revision is
            // unchanged: keep it (and its revision) so its sample is reused.
            let layer = match current.get(&key) {
                Some(previous) if same_content(&previous.surfaces, &surfaces) => previous.clone(),
                _ => Arc::new(PaneLayer {
                    revision: self
                        .next_revision
                        .fetch_add(1, switchy_thread::sync::atomic::Ordering::Relaxed),
                    surfaces,
                }),
            };
            layers.insert(key, layer);
        }
        *current = layers;
        if let Ok(mut cache) = self.scene_cache.write() {
            cache.retain(|key, cached| {
                current
                    .get(key)
                    .is_some_and(|layer| layer.revision == cached.revision)
            });
        }
    }

    fn render_layer_revision(&self, surface_id: Uuid, layer: RenderExtensionLayer) -> Option<u64> {
        let layers = self.layers.read().ok()?;
        Some(
            layers
                .get(&Self::layer_key(surface_id, layer))
                .map_or(0, |layer| layer.revision),
        )
    }

    fn render_layer_scene_with_context(
        &self,
        surface_id: Uuid,
        surface_rect: &ExtensionRect,
        layer: RenderExtensionLayer,
        context: &RenderExtensionContext,
    ) -> Option<RenderLayerScene> {
        self.render_layer_scene_shared(surface_id, surface_rect, layer, context)
            .map(|scene| scene.as_ref().clone())
    }

    fn render_layer_scene_shared(
        &self,
        surface_id: Uuid,
        surface_rect: &ExtensionRect,
        layer: RenderExtensionLayer,
        context: &RenderExtensionContext,
    ) -> Option<Arc<RenderLayerScene>> {
        if context.surface_role != RenderSurfaceRole::Content {
            return None;
        }
        let layer_key = Self::layer_key(surface_id, layer);
        // Copy out the layer's surfaces (cheap `Arc`s) so the lock is released
        // before the scene is built.
        let (revision, surfaces) = self
            .layers
            .read()
            .ok()?
            .get(&layer_key)
            .map(|published| (published.revision, published.surfaces.clone()))?;
        let occluders = if layer == RenderExtensionLayer::AfterPaneContent {
            context.opaque_occluders.as_slice()
        } else {
            // Under-content cells are only shown through the pane's own cells.
            &[]
        };
        if let Ok(cache) = self.scene_cache.read()
            && let Some(cached) = cache.get(&layer_key)
            && cached.revision == revision
            && cached.surface_rect == *surface_rect
            && cached.occluders.as_slice() == occluders
        {
            return Some(cached.scene.clone());
        }
        let mut builder = RenderLayerScene::builder().revision(revision);
        let mut links = RenderLinks::new();
        for surface in &surfaces {
            // A key two producers' links share stays the first's: the other shows unlinked.
            let refused = links.join(&surface.links);
            let translate = |op: &RenderOp| {
                let mut op = translate_op(op, surface_rect.x, surface_rect.y);
                if !refused.is_empty() {
                    op.unlink(|key| refused.contains(&key));
                }
                op
            };
            let prefix = format!("{}/{}", surface.id.owner_plugin_id, surface.id.local_id);
            let z = i16::try_from(surface.z.clamp(i32::from(i16::MIN), i32::from(i16::MAX)))
                .unwrap_or_default();
            for (index, op) in surface.ops.iter().enumerate() {
                let op = translate(op);
                if let Some(item) = clip_item(
                    RenderSceneItem::op(
                        RenderSceneItemKey::new(format!("{prefix}/op/{index}")),
                        z,
                        op,
                    ),
                    occluders,
                ) {
                    builder = builder.item(item);
                }
            }
            for item in &surface.items {
                let translated = RenderSceneItem {
                    key: RenderSceneItemKey::new(format!("{prefix}/{}", item.key.0)),
                    z: item.z,
                    item: match &item.item {
                        RenderLayerItem::Op(op) => RenderLayerItem::Op(translate(op)),
                        RenderLayerItem::Graphic(graphic) => {
                            let mut graphic = graphic.clone();
                            graphic.cell_rect =
                                translate_rect(graphic.cell_rect, surface_rect.x, surface_rect.y);
                            RenderLayerItem::Graphic(graphic)
                        }
                        RenderLayerItem::Embed(embed) => RenderLayerItem::Embed(ContentEmbed {
                            rect: translate_rect(embed.rect, surface_rect.x, surface_rect.y),
                            ..*embed
                        }),
                        // One that leaves the terminal's cells is left to its fallback cells.
                        RenderLayerItem::Picture(draw) => {
                            let Some(draw) =
                                draw.offset(i32::from(surface_rect.x), i32::from(surface_rect.y))
                            else {
                                continue;
                            };
                            RenderLayerItem::Picture(Box::new(draw))
                        }
                    },
                };
                if let Some(item) = clip_item(translated, occluders) {
                    builder = builder.item(item);
                }
            }
        }
        let scene = Arc::new(builder.links(links).build());
        if let Ok(mut cache) = self.scene_cache.write() {
            cache.insert(
                layer_key,
                CachedLayerScene {
                    revision,
                    surface_rect: *surface_rect,
                    occluders: occluders.to_vec(),
                    scene: scene.clone(),
                },
            );
        }
        Some(scene)
    }
}

const fn translate_rect(rect: ExtensionRect, x: u16, y: u16) -> ExtensionRect {
    ExtensionRect::new(
        rect.x.saturating_add(x),
        rect.y.saturating_add(y),
        rect.w,
        rect.h,
    )
}

fn translate_op(op: &RenderOp, x: u16, y: u16) -> RenderOp {
    match op {
        RenderOp::TextRun {
            x: ox,
            y: oy,
            text,
            style,
        } => RenderOp::TextRun {
            x: ox.saturating_add(x),
            y: oy.saturating_add(y),
            text: text.clone(),
            style: *style,
        },
        RenderOp::StyledText {
            x: ox,
            y: oy,
            spans,
        } => RenderOp::StyledText {
            x: ox.saturating_add(x),
            y: oy.saturating_add(y),
            spans: spans.clone(),
        },
        RenderOp::ClearRect { rect, style } => RenderOp::ClearRect {
            rect: translate_rect(*rect, x, y),
            style: *style,
        },
        RenderOp::EraseRowSegment {
            x: ox,
            y: oy,
            width,
            style,
        } => RenderOp::EraseRowSegment {
            x: ox.saturating_add(x),
            y: oy.saturating_add(y),
            width: *width,
            style: *style,
        },
        RenderOp::FillRect { rect, ch, style } => RenderOp::FillRect {
            rect: translate_rect(*rect, x, y),
            ch: *ch,
            style: *style,
        },
        RenderOp::Border {
            rect,
            glyphs,
            style,
        } => RenderOp::Border {
            rect: translate_rect(*rect, x, y),
            glyphs: *glyphs,
            style: *style,
        },
        RenderOp::CellGrid { x: ox, y: oy, rows } => RenderOp::CellGrid {
            x: ox.saturating_add(x),
            y: oy.saturating_add(y),
            rows: rows.clone(),
        },
        RenderOp::Cells(block) => {
            let mut block = block.clone();
            block.x = block.x.saturating_add(x);
            block.y = block.y.saturating_add(y);
            RenderOp::Cells(block)
        }
    }
}

/// Keep an item off the cells overlays cover: the pipeline repaints pane items
/// independently of the overlays above them. An op that touches an occluder is
/// rasterized into a cell block whose covered cells are transparent; a graphic
/// that touches one is dropped (it cannot be partially shown).
fn clip_item(item: RenderSceneItem, occluders: &[ExtensionRect]) -> Option<RenderSceneItem> {
    let bounds = item.item.painted_rects();
    let touched = occluders
        .iter()
        .any(|occluder| bounds.iter().any(|rect| rect.intersects(*occluder)));
    if !touched {
        return Some(item);
    }
    let RenderLayerItem::Op(op) = &item.item else {
        return None;
    };
    let block = match op {
        RenderOp::Cells(block) => clip_block(block.clone(), occluders),
        op => {
            let area = op_bounds(op)?;
            let mut block = CellBlock::transparent(area.x, area.y, area.w, area.h);
            for ((x, y), cell) in render_ops_to_cells(area, std::slice::from_ref(op)) {
                block.set(
                    x - area.x,
                    y - area.y,
                    SceneCell {
                        symbol: Some(SceneSymbol::Char(cell.ch)),
                        style: cell.style,
                    },
                );
            }
            clip_block(block, occluders)
        }
    };
    Some(RenderSceneItem::op(
        item.key,
        item.z,
        RenderOp::Cells(block),
    ))
}

fn op_bounds(op: &RenderOp) -> Option<ExtensionRect> {
    let rects = op.painted_rects();
    let first = *rects.first()?;
    Some(rects.iter().skip(1).fold(first, |union, rect| {
        let x = union.x.min(rect.x);
        let y = union.y.min(rect.y);
        let right = union.right().max(rect.right());
        let bottom = union.bottom().max(rect.bottom());
        ExtensionRect::new(x, y, right - x, bottom - y)
    }))
}

fn clip_block(mut block: CellBlock, occluders: &[ExtensionRect]) -> CellBlock {
    for row in 0..block.height {
        for column in 0..block.width {
            let Some(width) = block
                .get(column, row)
                .and_then(|cell| cell.symbol.as_ref())
                .map(|symbol| symbol.width().max(1))
            else {
                continue;
            };
            let covered = ExtensionRect::new(
                block.x.saturating_add(column),
                block.y.saturating_add(row),
                width,
                1,
            );
            if occluders
                .iter()
                .any(|occluder| occluder.intersects(covered))
            {
                let style = block.get(column, row).map_or_default(|cell| cell.style);
                block.set(
                    column,
                    row,
                    SceneCell {
                        symbol: None,
                        style,
                    },
                );
            }
        }
    }
    block
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_plugin::RenderStyle;
    use bmux_plugin::surface::{PluginSurfaceId, PluginSurfaceSnapshot};

    const OWNER: &str = "test.pane-scenes";

    fn publish(registry: &PluginSurfaceRegistry, revision: u64, pane: Uuid, text: &str) {
        registry
            .publish(
                OWNER,
                PluginSurfaceSnapshot {
                    revision,
                    surfaces: vec![PluginSurface::pane(
                        PluginSurfaceId::new(OWNER, "badge", Uuid::from_u128(1)),
                        revision,
                        pane,
                        PaneDepth::OverContent,
                        vec![RenderSceneItem::op(
                            RenderSceneItemKey::new("text"),
                            0,
                            RenderOp::text_run(1, 1, text, RenderStyle::new()),
                        )],
                    )],
                },
            )
            .unwrap();
    }

    fn context(occluders: Vec<ExtensionRect>) -> RenderExtensionContext {
        RenderExtensionContext {
            surface_role: RenderSurfaceRole::Content,
            opaque_occluders: occluders,
            ..RenderExtensionContext::default()
        }
    }

    #[test]
    fn published_items_are_translated_revisioned_and_clipped_to_occluders() {
        let registry = Arc::new(PluginSurfaceRegistry::new(8));
        let scenes = PublishedPaneScenes::new(registry.clone());
        let pane = Uuid::from_u128(7);
        let other = Uuid::from_u128(8);
        let after = RenderExtensionLayer::AfterPaneContent;
        publish(&registry, 1, pane, "abcd");
        scenes.refresh_state();
        let first = scenes.render_layer_revision(pane, after).unwrap();
        assert_ne!(first, 0);
        assert_eq!(scenes.render_layer_revision(other, after), Some(0));
        assert_eq!(
            scenes.render_layer_revision(pane, RenderExtensionLayer::BeforePaneContent),
            Some(0)
        );
        let rect = ExtensionRect::new(10, 5, 20, 5);
        let scene = scenes
            .render_layer_scene_with_context(pane, &rect, after, &context(Vec::new()))
            .unwrap();
        assert_eq!(
            scene.items[0].item,
            RenderLayerItem::Op(RenderOp::text_run(11, 6, "abcd", RenderStyle::new()))
        );
        // Overlay surfaces are not painted by pane layers.
        let overlay = RenderExtensionContext {
            surface_role: RenderSurfaceRole::Overlay,
            ..context(Vec::new())
        };
        assert!(
            scenes
                .render_layer_scene_with_context(pane, &rect, after, &overlay)
                .is_none()
        );
        // An occluder over the middle two cells leaves them transparent.
        let scene = scenes
            .render_layer_scene_with_context(
                pane,
                &rect,
                after,
                &context(vec![ExtensionRect::new(12, 6, 2, 1)]),
            )
            .unwrap();
        let RenderLayerItem::Op(RenderOp::Cells(block)) = &scene.items[0].item else {
            panic!("an occluded op is clipped into cells: {:?}", scene.items[0]);
        };
        let shown = (0..block.width)
            .map(|column| block.get(column, 0).unwrap().symbol.is_some())
            .collect::<Vec<_>>();
        assert_eq!(shown, [true, false, false, true]);
        // A new publication changes the revision the pipeline sees.
        publish(&registry, 2, pane, "abce");
        scenes.refresh_state();
        assert_ne!(scenes.render_layer_revision(pane, after), Some(first));
    }

    /// Every producer's links come with the pane's scene; of two links with one key, the
    /// second's cells show none rather than the first's target.
    #[test]
    fn producers_links_are_joined_and_never_show_each_others() {
        let (first, second) = colliding();
        let registry = Arc::new(PluginSurfaceRegistry::new(8));
        let scenes = PublishedPaneScenes::new(registry.clone());
        let pane = Uuid::from_u128(7);
        for (owner, id, uri) in [
            ("test.a", 1, first.as_str()),
            ("test.b", 2, second.as_str()),
            ("test.c", 3, "https://example.com/c"),
        ] {
            let mut links = RenderLinks::new();
            let style = RenderStyle::new().linked(links.insert(uri, None));
            let surface = PluginSurface::pane(
                PluginSurfaceId::new(owner, "badge", Uuid::from_u128(id)),
                1,
                pane,
                PaneDepth::OverContent,
                vec![RenderSceneItem::op(
                    RenderSceneItemKey::new("text"),
                    0,
                    RenderOp::text_run(0, 0, owner, style),
                )],
            )
            .links(links);
            registry
                .publish(
                    owner,
                    PluginSurfaceSnapshot {
                        revision: 1,
                        surfaces: vec![surface],
                    },
                )
                .unwrap();
        }
        scenes.refresh_state();
        let scene = scenes
            .render_layer_scene_with_context(
                pane,
                &ExtensionRect::new(0, 0, 20, 5),
                RenderExtensionLayer::AfterPaneContent,
                &context(Vec::new()),
            )
            .unwrap();
        assert_eq!(scene.links.len(), 2);
        let mut shown = BTreeMap::new();
        for item in &scene.items {
            let Some(RenderOp::TextRun { text, style, .. }) = item.item.as_op() else {
                panic!("text only: {item:?}");
            };
            let link = style.link.and_then(|key| scene.links.get(key));
            shown.insert(text.as_str(), link.map(bmux_plugin::RenderLink::uri));
        }
        // Which of the two is painted first is the registry's order.
        let pair = (shown["test.a"], shown["test.b"]);
        assert!(
            pair == (Some(first.as_str()), None) || pair == (None, Some(second.as_str())),
            "{pair:?}"
        );
        assert_eq!(shown["test.c"], Some("https://example.com/c"));
    }

    /// Two different URIs with one key.
    fn colliding() -> (String, String) {
        let mut seen = BTreeMap::new();
        for index in 0..u32::MAX {
            let uri = format!("https://a/{index}");
            if let Some(other) = seen.insert(bmux_plugin::RenderLinkKey::of(&uri, None), index) {
                return (format!("https://a/{other}"), uri);
            }
        }
        unreachable!("32-bit keys collide long before");
    }
}
