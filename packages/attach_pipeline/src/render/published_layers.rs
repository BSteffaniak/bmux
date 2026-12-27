//! A render extension's pane layers, published as pane-attached surfaces.
//!
//! A [`LayerPublisher`] asks an extension for each visible pane's under- and
//! over-content scene, as the pull path does each frame, and publishes what
//! changed as [`PluginSurfaceTarget::Pane`] surfaces. The attach pipeline then
//! paints them through [`super::published_pane_scenes::PublishedPaneScenes`],
//! the path every published producer takes. A layer whose inputs (the
//! extension's revision for it, the pane's rect, the terminal's capabilities
//! and the occluders over panes) are unchanged is neither rebuilt nor
//! republished.
//!
//! [`PluginSurfaceTarget::Pane`]: bmux_plugin::surface::PluginSurfaceTarget::Pane

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use bmux_attach_layout_protocol::AttachScene;
use bmux_plugin::RenderOp;
use bmux_plugin::surface::{
    PluginSurface, PluginSurfaceChange, PluginSurfaceId, PluginSurfacePublication,
    PluginSurfacePublishError, PluginSurfaceRegistry,
};
use bmux_plugin::{
    AttachRenderExtension, ExtensionRect, RenderExtensionContext, RenderExtensionLayer,
    RenderLayerItem, RenderLinks, RenderSceneItem, RenderSurfaceRole, TerminalRenderCapabilities,
};
use bmux_presentation_scene::scene::{CellBlock, PaneDepth, SceneCell, SceneSymbol};

use super::visible_segments::render_ops_to_cells;
use switchy_uuid::Uuid;

/// What one published layer was built from, and what it holds.
struct BuiltLayer {
    revision: Option<u64>,
    rect: ExtensionRect,
    capabilities: TerminalRenderCapabilities,
    occluders: Vec<ExtensionRect>,
    items: Vec<RenderSceneItem>,
    links: RenderLinks,
}

/// Publishes a render extension's pane layers into a surface registry.
pub struct LayerPublisher {
    renderer: Arc<dyn AttachRenderExtension>,
    surfaces: Arc<PluginSurfaceRegistry>,
    owner: String,
    revision: u64,
    built: BTreeMap<(Uuid, bool), BuiltLayer>,
}

impl LayerPublisher {
    #[must_use]
    pub fn new(
        renderer: Arc<dyn AttachRenderExtension>,
        surfaces: Arc<PluginSurfaceRegistry>,
        owner: impl Into<String>,
    ) -> Self {
        Self {
            renderer,
            surfaces,
            owner: owner.into(),
            revision: 0,
            built: BTreeMap::new(),
        }
    }

    /// Publish every visible scene surface's layers that changed, in
    /// pane-local coordinates, built with `capabilities` and the `occluders`
    /// over panes. Returns whether anything was published.
    ///
    /// # Errors
    ///
    /// The registry rejected the change set (it holds the previous one).
    pub fn publish(
        &mut self,
        scene: &AttachScene,
        capabilities: TerminalRenderCapabilities,
        occluders: &[ExtensionRect],
    ) -> Result<bool, PluginSurfacePublishError> {
        self.renderer.refresh_state();
        let context = RenderExtensionContext {
            capabilities,
            surface_role: RenderSurfaceRole::Content,
            opaque_occluders: occluders.to_vec(),
        };
        let mut changes = Vec::new();
        let mut present = BTreeSet::new();
        let mut upserts = Vec::new();
        for pane in scene.surfaces.iter().filter(|pane| pane.visible) {
            let rect = ExtensionRect::new(pane.rect.x, pane.rect.y, pane.rect.w, pane.rect.h);
            for (layer, depth) in [
                (
                    RenderExtensionLayer::BeforePaneContent,
                    PaneDepth::UnderContent,
                ),
                (
                    RenderExtensionLayer::AfterPaneContent,
                    PaneDepth::OverContent,
                ),
            ] {
                let key = (pane.id, layer == RenderExtensionLayer::BeforePaneContent);
                let revision = self.renderer.render_layer_revision(pane.id, layer);
                if let Some(built) = self.built.get(&key)
                    && revision.is_some()
                    && built.revision == revision
                    && built.rect == rect
                    && built.capabilities == capabilities
                    && built.occluders == occluders
                {
                    present.insert(key);
                    continue;
                }
                let (items, links) = self.layer_content(pane.id, rect, layer, &context);
                if items.is_empty() {
                    // Nothing to show: a layer published before is withdrawn.
                    if self.built.remove(&key).is_some() {
                        changes.push(PluginSurfaceChange::Remove {
                            local_id: layer_name(key),
                        });
                    }
                    continue;
                }
                present.insert(key);
                let unchanged = self
                    .built
                    .get(&key)
                    .is_some_and(|built| built.items == items && built.links == links);
                self.built.insert(
                    key,
                    BuiltLayer {
                        revision,
                        rect,
                        capabilities,
                        occluders: occluders.to_vec(),
                        items: items.clone(),
                        links: links.clone(),
                    },
                );
                if !unchanged {
                    upserts.push((key, pane.id, depth, items, links));
                }
            }
        }
        let gone = self
            .built
            .keys()
            .filter(|key| !present.contains(key))
            .copied()
            .collect::<Vec<_>>();
        for key in gone {
            self.built.remove(&key);
            changes.push(PluginSurfaceChange::Remove {
                local_id: layer_name(key),
            });
        }
        if changes.is_empty() && upserts.is_empty() {
            return Ok(false);
        }
        self.revision += 1;
        // Exactly: a change can hold a whole surface, and an animation changes one a frame.
        changes.reserve_exact(upserts.len());
        changes.extend(upserts.into_iter().map(|(key, pane, depth, items, links)| {
            PluginSurfaceChange::Upsert(
                PluginSurface::pane(
                    PluginSurfaceId::keyed(&self.owner, layer_name(key)),
                    self.revision,
                    pane,
                    depth,
                    items,
                )
                .links(links),
            )
        }));
        self.surfaces
            .apply(&self.owner, PluginSurfacePublication::new(changes))?;
        Ok(true)
    }

    /// What a pane's layer shows inside the pane, in pane-local coordinates, and the links its
    /// styles name.
    fn layer_content(
        &self,
        pane: Uuid,
        rect: ExtensionRect,
        layer: RenderExtensionLayer,
        context: &RenderExtensionContext,
    ) -> (Vec<RenderSceneItem>, RenderLinks) {
        self.renderer
            .render_layer_scene_with_context(pane, &rect, layer, context)
            .map_or_default(|scene| {
                let items = scene
                    .items
                    .into_iter()
                    .filter_map(|item| clipped_local_item(item, rect))
                    .collect();
                (items, scene.links)
            })
    }
}

/// The local id of a pane's layer surface.
fn layer_name((pane, under): (Uuid, bool)) -> String {
    format!("{pane}/{}", if under { "under" } else { "over" })
}

/// `item` clipped to `pane` (the pull path paints nothing outside a pane
/// either) and moved into its coordinates. An op reaching outside becomes the
/// cells it paints inside; a graphic reaching outside is dropped.
fn clipped_local_item(item: RenderSceneItem, pane: ExtensionRect) -> Option<RenderSceneItem> {
    let bounds = item.item.painted_rects();
    if bounds
        .iter()
        .all(|rect| rect.w == 0 || rect.h == 0 || contains(pane, *rect))
    {
        return local_item(item, pane.x, pane.y);
    }
    let RenderLayerItem::Op(op) = &item.item else {
        return None;
    };
    let area = bounds
        .iter()
        .filter_map(|rect| intersection(*rect, pane))
        .reduce(union)?;
    let mut block = CellBlock::transparent(area.x - pane.x, area.y - pane.y, area.w, area.h);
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
    Some(RenderSceneItem::op(
        item.key,
        item.z,
        RenderOp::Cells(block),
    ))
}

const fn contains(outer: ExtensionRect, inner: ExtensionRect) -> bool {
    inner.x >= outer.x
        && inner.y >= outer.y
        && inner.x as u32 + inner.w as u32 <= outer.x as u32 + outer.w as u32
        && inner.y as u32 + inner.h as u32 <= outer.y as u32 + outer.h as u32
}

fn intersection(a: ExtensionRect, b: ExtensionRect) -> Option<ExtensionRect> {
    let x = a.x.max(b.x);
    let y = a.y.max(b.y);
    let right = a.right().min(b.right());
    let bottom = a.bottom().min(b.bottom());
    (x < right && y < bottom).then(|| ExtensionRect::new(x, y, right - x, bottom - y))
}

fn union(a: ExtensionRect, b: ExtensionRect) -> ExtensionRect {
    let x = a.x.min(b.x);
    let y = a.y.min(b.y);
    ExtensionRect::new(
        x,
        y,
        a.right().max(b.right()) - x,
        a.bottom().max(b.bottom()) - y,
    )
}

/// `item` moved by (-x, -y): from absolute into pane-local coordinates (`None` for a picture
/// draw that cannot move).
fn local_item(mut item: RenderSceneItem, x: u16, y: u16) -> Option<RenderSceneItem> {
    item.item = match item.item {
        RenderLayerItem::Op(op) => RenderLayerItem::Op(local_op(op, x, y)),
        RenderLayerItem::Graphic(mut graphic) => {
            graphic.cell_rect.x -= x;
            graphic.cell_rect.y -= y;
            RenderLayerItem::Graphic(graphic)
        }
        RenderLayerItem::Embed(mut embed) => {
            embed.rect.x -= x;
            embed.rect.y -= y;
            RenderLayerItem::Embed(embed)
        }
        // Inside the pane, so it always moves; one that cannot is left to its cells.
        RenderLayerItem::Picture(draw) => {
            RenderLayerItem::Picture(Box::new(draw.offset(-i32::from(x), -i32::from(y))?))
        }
    };
    Some(item)
}

/// `op` moved by (-x, -y): from absolute into pane-local coordinates.
#[must_use]
pub fn local_op(op: bmux_plugin::RenderOp, x: u16, y: u16) -> bmux_plugin::RenderOp {
    use bmux_plugin::RenderOp;
    let rect = |rect: bmux_plugin::ExtensionRect| {
        bmux_plugin::ExtensionRect::new(rect.x - x, rect.y - y, rect.w, rect.h)
    };
    match op {
        RenderOp::TextRun {
            x: ox,
            y: oy,
            text,
            style,
        } => RenderOp::TextRun {
            x: ox - x,
            y: oy - y,
            text,
            style,
        },
        RenderOp::StyledText {
            x: ox,
            y: oy,
            spans,
        } => RenderOp::StyledText {
            x: ox - x,
            y: oy - y,
            spans,
        },
        RenderOp::ClearRect { rect: r, style } => RenderOp::ClearRect {
            rect: rect(r),
            style,
        },
        RenderOp::EraseRowSegment {
            x: ox,
            y: oy,
            width,
            style,
        } => RenderOp::EraseRowSegment {
            x: ox - x,
            y: oy - y,
            width,
            style,
        },
        RenderOp::FillRect { rect: r, ch, style } => RenderOp::FillRect {
            rect: rect(r),
            ch,
            style,
        },
        RenderOp::Border {
            rect: r,
            glyphs,
            style,
        } => RenderOp::Border {
            rect: rect(r),
            glyphs,
            style,
        },
        RenderOp::CellGrid { x: ox, y: oy, rows } => RenderOp::CellGrid {
            x: ox - x,
            y: oy - y,
            rows,
        },
        RenderOp::Cells(mut block) => {
            block.x -= x;
            block.y -= y;
            RenderOp::Cells(block)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_attach_layout_protocol::{
        AttachFocusTarget, AttachLayer, AttachRect, AttachSurface, AttachSurfaceKind,
    };
    use bmux_plugin::{RenderLayerScene, RenderStyle};

    /// Paints a run starting two cells left of each pane, and a graphic
    /// wholly outside it.
    struct Overhanging;

    impl AttachRenderExtension for Overhanging {
        fn name(&self) -> &'static str {
            "overhanging"
        }

        fn render_layer_scene_with_context(
            &self,
            _: Uuid,
            rect: &ExtensionRect,
            layer: RenderExtensionLayer,
            _: &RenderExtensionContext,
        ) -> Option<RenderLayerScene> {
            (layer == RenderExtensionLayer::AfterPaneContent).then(|| {
                RenderLayerScene::new(
                    Some(1),
                    vec![RenderSceneItem::text(
                        "label",
                        0,
                        rect.x - 2,
                        rect.y,
                        "abcd",
                        RenderStyle::new(),
                    )],
                )
            })
        }
    }

    #[test]
    fn layers_reaching_outside_their_pane_publish_only_what_is_inside() {
        let rect = AttachRect {
            x: 10,
            y: 3,
            w: 20,
            h: 5,
        };
        let scene = AttachScene {
            session_id: Uuid::from_u128(1),
            focus: AttachFocusTarget::None,
            surfaces: vec![AttachSurface {
                id: Uuid::from_u128(2),
                kind: AttachSurfaceKind::Pane,
                layer: AttachLayer::Pane,
                z: 0,
                rect,
                content_rect: rect,
                interactive_regions: Vec::new(),
                opaque: true,
                visible: true,
                accepts_input: true,
                cursor_owner: false,
                pane_id: Some(Uuid::from_u128(3)),
            }],
        };
        let registry = Arc::new(PluginSurfaceRegistry::new(8));
        let mut publisher = LayerPublisher::new(Arc::new(Overhanging), registry.clone(), "test");
        assert!(
            publisher
                .publish(&scene, TerminalRenderCapabilities::default(), &[])
                .unwrap()
        );
        let surfaces = registry.surface_arcs();
        assert_eq!(surfaces.len(), 1, "the over-content layer only");
        let RenderLayerItem::Op(RenderOp::Cells(block)) = &surfaces[0].items[0].item else {
            panic!("the run is clipped to cells: {:?}", surfaces[0].items);
        };
        assert_eq!((block.x, block.y, block.width, block.height), (0, 0, 2, 1));
        assert_eq!(
            block.get(0, 0).and_then(|cell| cell.symbol.clone()),
            Some(SceneSymbol::Char('c'))
        );
        // Unchanged inputs publish nothing.
        assert!(
            !publisher
                .publish(&scene, TerminalRenderCapabilities::default(), &[])
                .unwrap()
        );
    }
}
