use crate::render::{DamageCoalescingPolicy, DamageRect, FrameDamage};
use bmux_attach_layout_protocol::{AttachLayer, AttachRect, AttachScene};
use bmux_plugin::surface::{PluginSurface, PluginSurfaceRegionId, PluginSurfaceTarget};
use bmux_plugin::{ExtensionRect, RenderOp, render_text_width_u16};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use switchy_uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetainedOpacity {
    Opaque,
    Transparent,
    Unknown,
}

impl RetainedOpacity {
    #[must_use]
    pub const fn from_opaque(opaque: bool) -> Self {
        if opaque {
            Self::Opaque
        } else {
            Self::Transparent
        }
    }

    #[must_use]
    pub const fn is_opaque(self) -> bool {
        matches!(self, Self::Opaque)
    }
}

/// Pointer intent selected from the retained scene, before protocol mapping.
pub(crate) enum RetainedPointerTarget {
    Cursor(bmux_plugin::surface::PluginSurfaceCursor),
    Content(Uuid),
    Blocked,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RetainedSurfacePayload {
    RenderOps(Vec<RenderOp>),
    Content { content_id: Uuid },
    Unknown,
}

impl RetainedSurfacePayload {
    #[must_use]
    pub const fn is_unknown(&self) -> bool {
        matches!(self, Self::Unknown)
    }
}

#[allow(clippy::struct_excessive_bools)] // Independent input and interaction policies of one region.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetainedInteractiveRegion {
    pub id: Option<PluginSurfaceRegionId>,
    pub rect: DamageRect,
    pub focusable: bool,
    pub cursor: bmux_plugin::surface::PluginSurfaceCursor,
    pub endpoint: Option<bmux_plugin::AttachInputEndpoint>,
    /// The producer's typed key for this region.
    pub key: Option<bmux_presentation_scene::scene::HitKey>,
    /// Takes keyboard focus under the pointer when focus-on-hover is on.
    pub focus_on_hover: bool,
    /// The host paints this region's interaction states (hover, pressed,
    /// focused), so a change of them re-lowers its surface.
    pub paints_states: bool,
    /// Pointer enter, move and leave reach the producer.
    pub delivers_hover: bool,
}

impl PartialEq<DamageRect> for RetainedInteractiveRegion {
    fn eq(&self, other: &DamageRect) -> bool {
        self.rect == *other
    }
}

/// Original retained paint above one local content grid. This is output data,
/// not a second scene: ordering and clipping come exclusively from the compositor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContentPaintOverlay {
    pub surface_id: Uuid,
    pub owner: Option<bmux_plugin::surface::PluginSurfaceId>,
    pub revision: Option<u64>,
    pub operation_index: usize,
    pub operation: RenderOp,
    pub clip: DamageRect,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContentPaintPlan {
    pub clips: Vec<DamageRect>,
    pub overlays: Vec<ContentPaintOverlay>,
}

#[allow(clippy::struct_excessive_bools)] // Independent input, opacity, modal and focus policies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetainedSurface {
    pub id: Uuid,
    /// Owner identity captured atomically with this retained payload.
    pub owner: Option<bmux_plugin::surface::PluginSurfaceId>,
    pub metadata: Option<bmux_plugin::surface::PluginSurfaceMetadata>,
    pub rect: DamageRect,
    /// Absolute content bounds, independent of paint and interaction geometry.
    /// None means the whole surface; an empty rectangle means no content area.
    pub content_rect: Option<DamageRect>,
    /// Local cell geometry for content only; allocation and chrome remain unchanged.
    pub content_transform: Option<bmux_tui::grid_fragment::GridTransform>,
    /// Whether retained pointer intent may target this surface. Noninteractive
    /// surfaces still paint and occlude lower surfaces.
    pub accepts_input: bool,
    pub layer: i16,
    pub z: i32,
    pub opaque: bool,
    pub modal: bool,
    /// Whether the panes go on looking focused while it has the keyboard.
    pub passive_focus: bool,
    pub opacity: RetainedOpacity,
    pub clip_rect: Option<DamageRect>,
    pub revision: Option<u64>,
    pub interactive_regions: Vec<RetainedInteractiveRegion>,
    pub payload: RetainedSurfacePayload,
    /// Pictures a native presenter draws over the payload's cells, in paint order, in absolute
    /// cells (see `bmux_plugin::picture_draw`).
    pub pictures: Vec<RetainedPicture>,
    /// The terminal cursor's absolute cell while this surface has keyboard focus.
    pub text_cursor: Option<(u16, u16)>,
    /// The links the payload's styles name.
    pub links: bmux_plugin::RenderLinks,
}

/// A picture draw of a retained surface, staged after the first `after_ops` of its render ops
/// (which hold its fallback cells).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetainedPicture {
    pub after_ops: usize,
    pub draw: bmux_presentation_scene::picture::PictureDraw,
}

impl RetainedSurface {
    #[must_use]
    pub const fn builder(id: Uuid, rect: DamageRect) -> RetainedSurfaceBuilder {
        RetainedSurfaceBuilder::new(id, rect)
    }

    #[must_use]
    pub const fn new(
        id: Uuid,
        rect: DamageRect,
        layer: i16,
        z: i32,
        opaque: bool,
        ops: Vec<RenderOp>,
    ) -> Self {
        Self::with_payload(
            id,
            rect,
            layer,
            z,
            RetainedOpacity::from_opaque(opaque),
            RetainedSurfacePayload::RenderOps(ops),
        )
    }

    #[must_use]
    pub const fn with_payload(
        id: Uuid,
        rect: DamageRect,
        layer: i16,
        z: i32,
        opacity: RetainedOpacity,
        payload: RetainedSurfacePayload,
    ) -> Self {
        Self {
            id,
            owner: None,
            metadata: None,
            rect,
            content_rect: None,
            content_transform: None,
            accepts_input: true,
            layer,
            z,
            opaque: opacity.is_opaque(),
            modal: false,
            passive_focus: false,
            opacity,
            clip_rect: None,
            revision: None,
            interactive_regions: Vec::new(),
            payload,
            pictures: Vec::new(),
            text_cursor: None,
            links: bmux_plugin::RenderLinks::new(),
        }
    }

    /// Set authoritative absolute content bounds without clipping paint or input.
    #[must_use]
    pub const fn with_content_rect(mut self, content_rect: DamageRect) -> Self {
        self.content_rect = Some(content_rect);
        self
    }

    /// Set content-only geometry without changing this surface's allocation.
    #[must_use]
    pub const fn with_content_transform(
        mut self,
        transform: bmux_tui::grid_fragment::GridTransform,
    ) -> Self {
        self.content_transform = Some(transform);
        self
    }

    #[must_use]
    pub const fn with_accepts_input(mut self, accepts_input: bool) -> Self {
        self.accepts_input = accepts_input;
        self
    }

    #[must_use]
    pub const fn with_revision(mut self, revision: Option<u64>) -> Self {
        self.revision = revision;
        self
    }

    #[must_use]
    pub const fn with_clip_rect(mut self, clip_rect: Option<DamageRect>) -> Self {
        self.clip_rect = clip_rect;
        self
    }

    #[must_use]
    pub fn with_interactive_regions(mut self, interactive_regions: Vec<DamageRect>) -> Self {
        self.interactive_regions = interactive_regions
            .into_iter()
            .map(|rect| RetainedInteractiveRegion {
                key: None,
                id: None,
                rect,
                focusable: false,
                cursor: bmux_plugin::surface::PluginSurfaceCursor::Default,
                endpoint: None,
                focus_on_hover: false,
                paints_states: false,
                delivers_hover: true,
            })
            .collect();
        self
    }

    #[must_use]
    pub const fn z_key(&self) -> (i16, i32, Uuid) {
        (self.layer, self.z, self.id)
    }

    #[must_use]
    pub fn paint_rect(&self) -> Option<DamageRect> {
        self.clip_rect
            .map_or(Some(self.rect), |clip| intersect_rects(self.rect, clip))
    }
}

#[must_use]
pub fn retained_surfaces_from_plugin_surfaces<S: std::borrow::Borrow<PluginSurface>>(
    surfaces: &[S],
    allocations: &BTreeMap<bmux_plugin::layout::PluginLayoutId, ExtensionRect>,
    viewport: DamageRect,
) -> Vec<RetainedSurface> {
    let whole = ExtensionRect::new(viewport.x, viewport.y, viewport.w, viewport.h);
    retained_surfaces_from_plugin_surfaces_within(surfaces, allocations, whole, viewport)
}

/// Resolve every visible surface's absolute rect.
///
/// Layout, explicit and anchored targets resolve directly; anchored overlays
/// use `remaining` (the area left after layout splits) or the whole viewport.
/// Attached overlays resolve against a region of another surface of the same
/// owner once that surface is resolved, so chains work and cycles resolve to
/// nothing.
#[must_use]
pub fn resolve_plugin_surface_rects<S: std::borrow::Borrow<PluginSurface>>(
    surfaces: &[S],
    allocations: &BTreeMap<bmux_plugin::layout::PluginLayoutId, ExtensionRect>,
    remaining: ExtensionRect,
    viewport: DamageRect,
) -> BTreeMap<usize, ExtensionRect> {
    use bmux_presentation_scene::scene::{
        OverlayArea, OverlayPlacement, resolve_anchored, resolve_attached,
    };
    let whole = ExtensionRect::new(viewport.x, viewport.y, viewport.w, viewport.h);
    let mut resolved = BTreeMap::new();
    let mut pending = Vec::new();
    for (index, surface) in surfaces.iter().map(std::borrow::Borrow::borrow).enumerate() {
        if !surface.visible {
            continue;
        }
        let rect = match &surface.target {
            PluginSurfaceTarget::Layout(id) => allocations.get(id).copied(),
            PluginSurfaceTarget::Explicit(rect) => Some(*rect),
            PluginSurfaceTarget::Overlay(OverlayPlacement::Anchored {
                area,
                anchor,
                size,
                margin,
            }) => {
                let area = match area {
                    OverlayArea::Remaining => remaining,
                    OverlayArea::Viewport => whole,
                };
                resolve_anchored(area, *anchor, *size, *margin)
            }
            PluginSurfaceTarget::Overlay(OverlayPlacement::Attached { .. }) => {
                pending.push(index);
                None
            }
            // Pane-attached content is painted in the pane's own stages; embedded
            // surfaces never reach the attach client (publishing rejects them).
            PluginSurfaceTarget::Pane { .. } | PluginSurfaceTarget::Embedded => None,
        };
        if let Some(rect) = rect {
            resolved.insert(index, rect);
        }
    }
    // Each pass resolves every attachment whose target is resolved; a pass that
    // resolves nothing ends the loop (missing targets and cycles).
    while !pending.is_empty() {
        let before = pending.len();
        pending.retain(|&index| {
            let surface: &PluginSurface = surfaces[index].borrow();
            let PluginSurfaceTarget::Overlay(OverlayPlacement::Attached {
                surface: target,
                region,
                side,
                align,
                size,
                flip,
            }) = &surface.target
            else {
                return false;
            };
            let Some((target_index, target_surface)) = surfaces
                .iter()
                .map(std::borrow::Borrow::borrow)
                .enumerate()
                .find(|(_, candidate): &(usize, &PluginSurface)| {
                    candidate.id.owner_plugin_id == surface.id.owner_plugin_id
                        && candidate.id.local_id == *target
                })
            else {
                return false;
            };
            let Some(target_rect) = resolved.get(&target_index).copied() else {
                return true;
            };
            let Some(region) = target_surface
                .interactive_regions
                .iter()
                .find(|candidate| candidate.local_id == *region)
            else {
                return false;
            };
            let region_rect = ExtensionRect::new(
                target_rect.x.saturating_add(region.rect.x),
                target_rect.y.saturating_add(region.rect.y),
                region.rect.w,
                region.rect.h,
            );
            if let Some(rect) = resolve_attached(whole, region_rect, *side, *align, *size, *flip) {
                resolved.insert(index, rect);
            }
            false
        });
        if pending.len() == before {
            break;
        }
    }
    resolved
}

/// Live content a plugin surface embeds ([`bmux_plugin::ContentEmbed`]), placed
/// on the screen: shown by a scene surface of its own, stacked just above the
/// surface that embeds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlacedEmbed {
    /// The scene surface showing the content: stable for one embedding
    /// surface and item key, so moving an embed is not a new surface.
    pub id: Uuid,
    pub content: Uuid,
    /// Absolute cells, clipped to the embedding surface and the viewport.
    pub rect: DamageRect,
    pub layer: i16,
    pub z: i32,
    /// The content takes input as a pane does.
    pub interactive: bool,
    /// Where the content comes from.
    pub source: bmux_plugin::EmbedSource,
    /// The plugin that embeds it (and drives it, for a terminal it drives).
    pub owner: String,
}

/// Where the embeds of `surfaces` show, given each surface's resolved rect
/// (from [`resolve_plugin_surface_rects`]). An embed outside its surface or
/// the viewport shows nothing.
#[must_use]
pub fn place_embeds<S: std::borrow::Borrow<PluginSurface>>(
    surfaces: &[S],
    rects: &BTreeMap<usize, ExtensionRect>,
    viewport: DamageRect,
) -> Vec<PlacedEmbed> {
    let mut placed = Vec::new();
    for (index, surface) in surfaces.iter().map(std::borrow::Borrow::borrow).enumerate() {
        let Some(host) = rects.get(&index).copied() else {
            continue;
        };
        let host = DamageRect::new(host.x, host.y, host.w, host.h);
        let Some(mut bounds) = intersect_rects(host, viewport) else {
            continue;
        };
        if let Some(clip) = surface.clip_rect {
            let clip = DamageRect::new(
                host.x.saturating_add(clip.x),
                host.y.saturating_add(clip.y),
                clip.w,
                clip.h,
            );
            let Some(clipped) = intersect_rects(bounds, clip) else {
                continue;
            };
            bounds = clipped;
        }
        for item in &surface.items {
            let bmux_plugin::RenderLayerItem::Embed(embed) = &item.item else {
                continue;
            };
            let rect = DamageRect::new(
                host.x.saturating_add(embed.rect.x),
                host.y.saturating_add(embed.rect.y),
                embed.rect.w,
                embed.rect.h,
            );
            let Some(rect) = intersect_rects(rect, bounds) else {
                continue;
            };
            placed.push(PlacedEmbed {
                id: embed_surface_id(surface.id.retained_id, &item.key.0),
                content: embed.content,
                rect,
                layer: surface.layer,
                z: surface.z.saturating_add(1),
                interactive: embed.interactive,
                source: embed.source,
                owner: surface.id.owner_plugin_id.clone(),
            });
        }
    }
    placed
}

/// A stable id for the scene surface showing one embed (FNV-1a of the item key
/// mixed into the embedding surface's id).
fn embed_surface_id(host: Uuid, key: &str) -> Uuid {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in key.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    Uuid::from_u128(host.as_u128() ^ (u128::from(hash) << 64 | u128::from(hash.rotate_left(29))))
}

/// Show `embeds` in `scene` as content surfaces.
///
/// The host then composes them as it composes panes: their grids, damage,
/// graphics and output. Content the scene already shows is not shown again
/// (its size belongs to the layout), nor is the same content embedded twice.
pub fn inject_embeds(scene: &mut AttachScene, embeds: &[PlacedEmbed]) {
    let mut shown = scene
        .surfaces
        .iter()
        .filter(|surface| surface.visible)
        .filter_map(|surface| surface.pane_id)
        .collect::<BTreeSet<_>>();
    for embed in embeds {
        if !shown.insert(embed.content) {
            continue;
        }
        let rect = AttachRect {
            x: embed.rect.x,
            y: embed.rect.y,
            w: embed.rect.w,
            h: embed.rect.h,
        };
        scene
            .surfaces
            .push(bmux_attach_layout_protocol::AttachSurface {
                id: embed.id,
                kind: bmux_attach_layout_protocol::AttachSurfaceKind::Pane,
                layer: AttachLayer::Pane,
                z: embed.z,
                rect,
                content_rect: rect,
                interactive_regions: Vec::new(),
                opaque: true,
                visible: true,
                accepts_input: embed.interactive,
                cursor_owner: false,
                pane_id: Some(embed.content),
            });
    }
}

/// [`retained_surfaces_from_plugin_surfaces`] with the area left after layout
/// splits, which anchored overlays are placed in.
#[must_use]
pub fn retained_surfaces_from_plugin_surfaces_within<S: std::borrow::Borrow<PluginSurface>>(
    surfaces: &[S],
    allocations: &BTreeMap<bmux_plugin::layout::PluginLayoutId, ExtensionRect>,
    remaining: ExtensionRect,
    viewport: DamageRect,
) -> Vec<RetainedSurface> {
    let rects = resolve_plugin_surface_rects(surfaces, allocations, remaining, viewport);
    surfaces
        .iter()
        .map(std::borrow::Borrow::borrow)
        .enumerate()
        .filter_map(|(index, surface): (usize, &PluginSurface)| {
            lower_plugin_surface(
                surface,
                *rects.get(&index)?,
                viewport,
                SurfaceInteraction::default(),
                &bmux_presentation_scene::ThemeColors::default(),
            )
        })
        .collect()
}

/// Lower one plugin surface into the retained surface the compositor holds.
///
/// `rect` is where [`resolve_plugin_surface_rects`] placed it. The result depends
/// only on the surface, `rect` and `viewport`, so a caller may keep it while those
/// are unchanged.
#[must_use]
pub fn lower_plugin_surface(
    surface: &PluginSurface,
    rect: ExtensionRect,
    viewport: DamageRect,
    interaction: SurfaceInteraction<'_>,
    theme: &bmux_presentation_scene::ThemeColors,
) -> Option<RetainedSurface> {
    let rect = DamageRect::new(rect.x, rect.y, rect.w, rect.h);
    if rect.w == 0 || rect.h == 0 {
        return None;
    }
    let local_to_absolute = |local: ExtensionRect| {
        DamageRect::new(
            rect.x.saturating_add(local.x),
            rect.y.saturating_add(local.y),
            local.w,
            local.h,
        )
    };
    let base_clip = intersect_rects(rect, viewport)?;
    let clip_rect = match surface.clip_rect.map(local_to_absolute) {
        Some(clip) => {
            intersect_rects(clip, rect).and_then(|clip| intersect_rects(clip, viewport))?
        }
        None => base_clip,
    };
    let interactive_regions = if surface.accepts_input {
        surface
            .interactive_regions
            .iter()
            .filter_map(|region| {
                let rect = intersect_rects(local_to_absolute(region.rect), rect)
                    .and_then(|region| intersect_rects(region, clip_rect))?;
                Some(RetainedInteractiveRegion {
                    id: Some(PluginSurfaceRegionId::new(&surface.id, &region.local_id)),
                    rect,
                    focusable: region.focusable,
                    cursor: region.cursor,
                    endpoint: region.endpoint.clone(),
                    key: region.key,
                    focus_on_hover: region.focus_on_hover,
                    paints_states: region.states.paints(),
                    delivers_hover: region.states.delivers_hover(),
                })
            })
            .collect()
    } else {
        Vec::new()
    };
    let (mut render_ops, pictures) = lower_surface_paint(surface, rect, theme);
    // Interaction states the host paints: focus, then hover, then press, each
    // painted over what the surface draws inside its region.
    if surface.accepts_input && !interaction.is_empty() {
        let overlays = interaction_overlays(surface, &render_ops, interaction, theme, rect);
        render_ops.extend(overlays);
    }
    let mut builder = RetainedSurface::builder(surface.id.retained_id, rect)
        .layer(surface.layer)
        .z(surface.z)
        .modal(surface.modal)
        .revision(surface.revision)
        .render_ops(render_ops)
        .clip_rect(clip_rect)
        .retained_interactive_regions(interactive_regions);
    builder = if surface.opaque {
        builder.opaque()
    } else {
        builder.transparent()
    };
    let mut retained = builder.build();
    retained.pictures = pictures;
    retained.links.clone_from(&surface.links);
    retained.owner = Some(surface.id.clone());
    retained.accepts_input = surface.accepts_input;
    retained.passive_focus = surface.passive_focus;
    retained.metadata.clone_from(&surface.metadata);
    retained.text_cursor = surface
        .text_cursor
        .map(|cursor| {
            (
                rect.x.saturating_add(cursor.x),
                rect.y.saturating_add(cursor.y),
            )
        })
        .filter(|&(x, y)| x < clip_rect.right() && y < clip_rect.bottom());
    Some(retained)
}

/// `surface`'s plain ops, then its keyed op and picture items in (z, key) order, moved to
/// `rect` with theme tokens resolved: the ops, and the picture draws with the ops before each.
fn lower_surface_paint(
    surface: &PluginSurface,
    rect: DamageRect,
    theme: &bmux_presentation_scene::ThemeColors,
) -> (Vec<RenderOp>, Vec<RetainedPicture>) {
    // Plain ops first, then keyed op and picture items in (z, key) order. Graphics
    // items are rejected on publish for root surfaces.
    let mut keyed = surface
        .items
        .iter()
        .filter(|item| {
            matches!(
                item.item,
                bmux_plugin::RenderLayerItem::Op(_) | bmux_plugin::RenderLayerItem::Picture(_)
            )
        })
        .collect::<Vec<_>>();
    keyed.sort_by(|left, right| (left.z, &left.key).cmp(&(right.z, &right.key)));
    let lower = |op: &RenderOp| {
        let mut op = translate_surface_render_op(op, rect.x, rect.y);
        // Theme tokens resolve here, against the host's theme.
        if bmux_presentation_scene::ThemeColors::uses_tokens(&op) {
            theme.resolve(&mut op);
        }
        op
    };
    let mut render_ops = surface.ops.iter().map(lower).collect::<Vec<_>>();
    let mut pictures = Vec::new();
    for item in keyed {
        match &item.item {
            bmux_plugin::RenderLayerItem::Op(op) => render_ops.push(lower(op)),
            bmux_plugin::RenderLayerItem::Picture(draw) => {
                // A draw that leaves the terminal's coordinates shows only its fallback cells.
                if let Some(draw) = draw.offset(i32::from(rect.x), i32::from(rect.y)) {
                    pictures.push(RetainedPicture {
                        after_ops: render_ops.len(),
                        draw,
                    });
                }
            }
            // Embedded content is composed beside the surface, not lowered into it.
            bmux_plugin::RenderLayerItem::Graphic(_) | bmux_plugin::RenderLayerItem::Embed(_) => {}
        }
    }
    (render_ops, pictures)
}

/// What `surface`'s regions in an interaction state look like: `drawn` (its
/// lowered ops) restyled inside each region by the region's rules for its state.
fn interaction_overlays(
    surface: &PluginSurface,
    drawn: &[RenderOp],
    interaction: SurfaceInteraction<'_>,
    theme: &bmux_presentation_scene::ThemeColors,
    rect: DamageRect,
) -> Vec<RenderOp> {
    let mut overlays = Vec::new();
    for (state, rules) in [
        (interaction.focused, StateRules::Focused),
        (interaction.hovered, StateRules::Hover),
        (interaction.pressed, StateRules::Pressed),
    ] {
        let Some(region) = state.and_then(|local| {
            surface
                .interactive_regions
                .iter()
                .find(|region| region.local_id == local)
        }) else {
            continue;
        };
        let area = ExtensionRect::new(
            rect.x.saturating_add(region.rect.x),
            rect.y.saturating_add(region.rect.y),
            region.rect.w,
            region.rect.h,
        );
        // Rules are written in the producer's colors, tokens included.
        let rules = rules
            .of(&region.states)
            .iter()
            .map(|rule| bmux_presentation_scene::StateStyle {
                only: rule.only.map(|style| theme.style(style)),
                patch: bmux_presentation_scene::RenderStylePatch {
                    fg: rule.patch.fg.map(|color| theme.color(color)),
                    bg: rule.patch.bg.map(|color| theme.color(color)),
                    underline_color: rule.patch.underline_color.map(|color| theme.color(color)),
                    ..rule.patch
                },
            })
            .collect::<Vec<_>>();
        overlays.extend(bmux_presentation_scene::restyled_within(
            drawn, area, &rules,
        ));
    }
    overlays
}

/// Which of a surface's regions are in each interaction state, by owner-local
/// region id: what the host paints for regions declaring state styles.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SurfaceInteraction<'a> {
    pub hovered: Option<&'a str>,
    pub pressed: Option<&'a str>,
    pub focused: Option<&'a str>,
}

impl SurfaceInteraction<'_> {
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.hovered.is_none() && self.pressed.is_none() && self.focused.is_none()
    }
}

#[derive(Clone, Copy)]
enum StateRules {
    Hover,
    Pressed,
    Focused,
}

impl StateRules {
    fn of(
        self,
        states: &bmux_plugin::surface::PluginSurfaceRegionStates,
    ) -> &[bmux_presentation_scene::StateStyle] {
        match self {
            Self::Hover => &states.hover,
            Self::Pressed => &states.pressed,
            Self::Focused => &states.focused,
        }
    }
}

fn translate_surface_render_op(op: &RenderOp, origin_x: u16, origin_y: u16) -> RenderOp {
    let translate_rect = |rect: ExtensionRect| {
        ExtensionRect::new(
            origin_x.saturating_add(rect.x),
            origin_y.saturating_add(rect.y),
            rect.w,
            rect.h,
        )
    };
    match op {
        RenderOp::TextRun { x, y, text, style } => RenderOp::TextRun {
            x: origin_x.saturating_add(*x),
            y: origin_y.saturating_add(*y),
            text: text.clone(),
            style: *style,
        },
        RenderOp::StyledText { x, y, spans } => RenderOp::StyledText {
            x: origin_x.saturating_add(*x),
            y: origin_y.saturating_add(*y),
            spans: spans.clone(),
        },
        RenderOp::ClearRect { rect, style } => RenderOp::ClearRect {
            rect: translate_rect(*rect),
            style: *style,
        },
        RenderOp::EraseRowSegment { x, y, width, style } => RenderOp::EraseRowSegment {
            x: origin_x.saturating_add(*x),
            y: origin_y.saturating_add(*y),
            width: *width,
            style: *style,
        },
        RenderOp::FillRect { rect, ch, style } => RenderOp::FillRect {
            rect: translate_rect(*rect),
            ch: *ch,
            style: *style,
        },
        RenderOp::Border {
            rect,
            glyphs,
            style,
        } => RenderOp::Border {
            rect: translate_rect(*rect),
            glyphs: *glyphs,
            style: *style,
        },
        RenderOp::CellGrid { x, y, rows } => RenderOp::CellGrid {
            x: origin_x.saturating_add(*x),
            y: origin_y.saturating_add(*y),
            rows: rows.clone(),
        },
        RenderOp::Cells(block) => {
            let mut block = block.clone();
            block.x = origin_x.saturating_add(block.x);
            block.y = origin_y.saturating_add(block.y);
            RenderOp::Cells(block)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetainedSurfaceBuilder {
    surface: RetainedSurface,
}

impl RetainedSurfaceBuilder {
    #[must_use]
    pub const fn new(id: Uuid, rect: DamageRect) -> Self {
        Self {
            surface: RetainedSurface::with_payload(
                id,
                rect,
                0,
                0,
                RetainedOpacity::Unknown,
                RetainedSurfacePayload::Unknown,
            ),
        }
    }

    #[must_use]
    pub const fn layer(mut self, layer: i16) -> Self {
        self.surface.layer = layer;
        self
    }

    #[must_use]
    pub const fn z(mut self, z: i32) -> Self {
        self.surface.z = z;
        self
    }

    #[must_use]
    pub const fn modal(mut self, modal: bool) -> Self {
        self.surface.modal = modal;
        self
    }

    #[must_use]
    pub const fn opacity(mut self, opacity: RetainedOpacity) -> Self {
        self.surface.opacity = opacity;
        self.surface.opaque = opacity.is_opaque();
        self
    }

    #[must_use]
    pub const fn opaque(self) -> Self {
        self.opacity(RetainedOpacity::Opaque)
    }

    #[must_use]
    pub const fn transparent(self) -> Self {
        self.opacity(RetainedOpacity::Transparent)
    }

    #[must_use]
    pub fn render_ops(mut self, ops: Vec<RenderOp>) -> Self {
        self.surface.payload = RetainedSurfacePayload::RenderOps(ops);
        self
    }

    #[must_use]
    pub fn content(mut self, content_id: Uuid) -> Self {
        self.surface.payload = RetainedSurfacePayload::Content { content_id };
        self
    }

    #[must_use]
    pub fn unknown_payload(mut self) -> Self {
        self.surface.payload = RetainedSurfacePayload::Unknown;
        self
    }

    #[must_use]
    pub const fn revision(mut self, revision: u64) -> Self {
        self.surface.revision = Some(revision);
        self
    }

    #[must_use]
    pub const fn clip_rect(mut self, clip_rect: DamageRect) -> Self {
        self.surface.clip_rect = Some(clip_rect);
        self
    }

    #[must_use]
    pub fn interactive_region(mut self, region: DamageRect) -> Self {
        self.surface
            .interactive_regions
            .push(RetainedInteractiveRegion {
                key: None,
                id: None,
                rect: region,
                focusable: false,
                cursor: bmux_plugin::surface::PluginSurfaceCursor::Default,
                endpoint: None,
                focus_on_hover: false,
                paints_states: false,
                delivers_hover: true,
            });
        self
    }

    #[must_use]
    pub fn interactive_regions(mut self, regions: Vec<DamageRect>) -> Self {
        self.surface.interactive_regions = regions
            .into_iter()
            .map(|rect| RetainedInteractiveRegion {
                key: None,
                id: None,
                rect,
                focusable: false,
                cursor: bmux_plugin::surface::PluginSurfaceCursor::Default,
                endpoint: None,
                focus_on_hover: false,
                paints_states: false,
                delivers_hover: true,
            })
            .collect();
        self
    }

    #[must_use]
    pub fn retained_interactive_regions(mut self, regions: Vec<RetainedInteractiveRegion>) -> Self {
        self.surface.interactive_regions = regions;
        self
    }

    #[must_use]
    pub fn build(self) -> RetainedSurface {
        self.surface
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetainedSurfaceHit {
    pub surface_id: Uuid,
    pub surface_revision: Option<u64>,
    pub region_index: usize,
    pub region_id: Option<PluginSurfaceRegionId>,
    pub absolute_x: u16,
    pub absolute_y: u16,
    pub surface_x: u16,
    pub surface_y: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetainedPointerPhase {
    Enter,
    Move,
    Leave,
    Down,
    Up,
    Wheel,
    Drag,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetainedPointerButton {
    Primary,
    Secondary,
    Middle,
    Other(u8),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetainedPointerEvent {
    pub phase: RetainedPointerPhase,
    pub hit: RetainedSurfaceHit,
    pub button: Option<RetainedPointerButton>,
    pub wheel_delta: i16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetainedKeyboardEvent {
    pub target: PluginSurfaceRegionId,
    pub key: String,
    pub pressed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RetainedInputEvent {
    Pointer(RetainedPointerEvent),
    Keyboard(RetainedKeyboardEvent),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetainedInputDispatch {
    pub endpoint: bmux_plugin::AttachInputEndpoint,
    pub event: RetainedInputEvent,
}

impl RetainedInputEvent {
    #[must_use]
    pub const fn target(&self) -> Option<&PluginSurfaceRegionId> {
        match self {
            Self::Pointer(event) => event.hit.region_id.as_ref(),
            Self::Keyboard(event) => Some(&event.target),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetainedInputQueue {
    maximum_events: usize,
    events: Vec<RetainedInputEvent>,
}

impl Default for RetainedInputQueue {
    fn default() -> Self {
        Self::new(1_024)
    }
}

impl RetainedInputQueue {
    #[must_use]
    pub const fn new(maximum_events: usize) -> Self {
        Self {
            maximum_events,
            events: Vec::new(),
        }
    }

    const fn has_capacity(&self) -> bool {
        self.events.len() < self.maximum_events
    }

    pub fn push_pointer(&mut self, event: RetainedPointerEvent) -> bool {
        if event.hit.region_id.is_none() || !self.has_capacity() {
            return false;
        }
        self.events.push(RetainedInputEvent::Pointer(event));
        true
    }

    pub fn push_key(
        &mut self,
        focus: &RetainedFocusState,
        key: impl Into<String>,
        pressed: bool,
    ) -> bool {
        if !self.has_capacity() {
            return false;
        }
        let Some(target) = focus.focused().cloned() else {
            return false;
        };
        self.events
            .push(RetainedInputEvent::Keyboard(RetainedKeyboardEvent {
                target,
                key: key.into(),
                pressed,
            }));
        true
    }

    #[must_use]
    pub fn drain_for_dispatch(
        &mut self,
        compositor: &RetainedCompositor,
    ) -> Vec<RetainedInputDispatch> {
        self.events
            .drain(..)
            .filter_map(|event| {
                let endpoint = compositor.endpoint_for_region(event.target()?)?.clone();
                Some(RetainedInputDispatch { endpoint, event })
            })
            .collect()
    }

    #[must_use]
    pub fn drain(&mut self) -> Vec<RetainedInputEvent> {
        std::mem::take(&mut self.events)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RetainedPointerRouter {
    hovered: Option<RetainedSurfaceHit>,
    captured: Option<RetainedSurfaceHit>,
    preserve_capture_across_revisions: bool,
}

impl RetainedPointerRouter {
    #[must_use]
    pub const fn hovered(&self) -> Option<&RetainedSurfaceHit> {
        self.hovered.as_ref()
    }

    #[must_use]
    pub const fn captured(&self) -> Option<&RetainedSurfaceHit> {
        self.captured.as_ref()
    }

    pub fn capture(&mut self, hit: RetainedSurfaceHit) {
        self.captured = Some(hit);
        self.preserve_capture_across_revisions = false;
    }

    pub const fn preserve_capture_across_revisions(&mut self, preserve: bool) {
        self.preserve_capture_across_revisions = preserve;
    }

    pub const fn release_capture(&mut self) -> Option<RetainedSurfaceHit> {
        self.preserve_capture_across_revisions = false;
        self.captured.take()
    }

    /// Resolve capture metadata using the same revision and identity retargeting
    /// as drag/up delivery. Capture intentionally survives leaving its rectangle.
    pub(crate) fn captured_cursor(
        &self,
        compositor: &RetainedCompositor,
    ) -> Option<bmux_plugin::surface::PluginSurfaceCursor> {
        let captured = self.captured.as_ref()?;
        let hit = retarget_hit(
            compositor,
            captured,
            captured.absolute_x,
            captured.absolute_y,
            self.preserve_capture_across_revisions,
        )?;
        let surface = compositor.surfaces.get(&hit.surface_id)?;
        if !surface.accepts_input {
            return None;
        }
        let region = surface.interactive_regions.get(hit.region_index)?;
        region.id.as_ref()?;
        let visible = intersect_rects(surface.paint_rect()?, region.rect)?;
        if compositor.surfaces.values().any(|other| {
            other.z_key() > surface.z_key() && other.modal && other.paint_rect().is_some()
        }) {
            return None;
        }
        let occluders = compositor
            .surfaces
            .values()
            .filter(|other| {
                other.z_key() > surface.z_key() && other.opacity != RetainedOpacity::Transparent
            })
            .filter_map(|other| intersect_rects(visible, other.paint_rect()?))
            .collect::<Vec<_>>();
        let cursor = compositor.cursor_for_hit(&hit)?;
        // A resize handle sits on the boundary its own drag moves: the
        // surfaces it resizes cover it until they are laid out again, on
        // every step. The drag still owns the pointer, so keep its shape.
        if !rect_has_uncovered_area(visible, &occluders) && !is_resize_cursor(cursor) {
            return None;
        }
        Some(cursor)
    }

    #[must_use]
    pub fn route_terminal_mouse(
        &mut self,
        compositor: &RetainedCompositor,
        event: bmux_terminal::event::MouseEvent,
    ) -> Vec<RetainedPointerEvent> {
        use bmux_terminal::event::{MouseButton, MouseEventKind};

        let button = |button| match button {
            MouseButton::Left => RetainedPointerButton::Primary,
            MouseButton::Right => RetainedPointerButton::Secondary,
            MouseButton::Middle => RetainedPointerButton::Middle,
        };
        match event.kind {
            MouseEventKind::Moved => self.route_move(compositor, event.column, event.row),
            MouseEventKind::Down(next) => self
                .route_button(compositor, event.column, event.row, button(next), true)
                .into_iter()
                .collect(),
            MouseEventKind::Up(next) => self
                .route_button(compositor, event.column, event.row, button(next), false)
                .into_iter()
                .collect(),
            MouseEventKind::Drag(next) => self
                .route_drag(compositor, event.column, event.row, button(next))
                .into_iter()
                .collect(),
            MouseEventKind::ScrollUp | MouseEventKind::ScrollLeft => self
                .route_wheel(compositor, event.column, event.row, 1)
                .into_iter()
                .collect(),
            MouseEventKind::ScrollDown | MouseEventKind::ScrollRight => self
                .route_wheel(compositor, event.column, event.row, -1)
                .into_iter()
                .collect(),
        }
    }

    #[must_use]
    pub fn route_move(
        &mut self,
        compositor: &RetainedCompositor,
        x: u16,
        y: u16,
    ) -> Vec<RetainedPointerEvent> {
        let next = compositor.hit_test(x, y);
        let same_target =
            self.hovered
                .as_ref()
                .zip(next.as_ref())
                .is_some_and(|(current, next)| {
                    current.surface_id == next.surface_id
                        && current.surface_revision == next.surface_revision
                        && current.region_index == next.region_index
                        && current.region_id == next.region_id
                });
        if same_target {
            self.hovered.clone_from(&next);
            return next
                .into_iter()
                .map(|hit| RetainedPointerEvent {
                    phase: RetainedPointerPhase::Move,
                    hit,
                    button: None,
                    wheel_delta: 0,
                })
                .collect();
        }

        let mut events = Vec::with_capacity(2);
        if let Some(hit) = self.hovered.take() {
            events.push(RetainedPointerEvent {
                phase: RetainedPointerPhase::Leave,
                hit,
                button: None,
                wheel_delta: 0,
            });
        }
        if let Some(hit) = next {
            events.push(RetainedPointerEvent {
                phase: RetainedPointerPhase::Enter,
                hit: hit.clone(),
                button: None,
                wheel_delta: 0,
            });
            self.hovered = Some(hit);
        }
        events
    }

    #[must_use]
    pub fn route_button(
        &self,
        compositor: &RetainedCompositor,
        x: u16,
        y: u16,
        button: RetainedPointerButton,
        pressed: bool,
    ) -> Option<RetainedPointerEvent> {
        let hit = if pressed {
            compositor.hit_test(x, y)
        } else {
            self.captured
                .as_ref()
                .and_then(|captured| {
                    retarget_hit(
                        compositor,
                        captured,
                        x,
                        y,
                        self.preserve_capture_across_revisions,
                    )
                })
                .or_else(|| compositor.hit_test(x, y))
        }?;
        Some(RetainedPointerEvent {
            phase: if pressed {
                RetainedPointerPhase::Down
            } else {
                RetainedPointerPhase::Up
            },
            hit,
            button: Some(button),
            wheel_delta: 0,
        })
    }

    #[must_use]
    pub fn route_wheel(
        &self,
        compositor: &RetainedCompositor,
        x: u16,
        y: u16,
        delta: i16,
    ) -> Option<RetainedPointerEvent> {
        compositor.hit_test(x, y).map(|hit| RetainedPointerEvent {
            phase: RetainedPointerPhase::Wheel,
            hit,
            button: None,
            wheel_delta: delta,
        })
    }

    #[must_use]
    pub fn route_drag(
        &self,
        compositor: &RetainedCompositor,
        x: u16,
        y: u16,
        button: RetainedPointerButton,
    ) -> Option<RetainedPointerEvent> {
        self.captured
            .as_ref()
            .and_then(|captured| {
                retarget_hit(
                    compositor,
                    captured,
                    x,
                    y,
                    self.preserve_capture_across_revisions,
                )
            })
            .or_else(|| compositor.hit_test(x, y))
            .map(|hit| RetainedPointerEvent {
                phase: RetainedPointerPhase::Drag,
                hit,
                button: Some(button),
                wheel_delta: 0,
            })
    }

    #[must_use]
    pub fn reconcile(&mut self, compositor: &RetainedCompositor) -> Vec<RetainedPointerEvent> {
        let mut events = Vec::new();
        if let Some(hovered) = self.hovered.as_ref()
            && !hit_target_is_present(compositor, hovered, false)
            && let Some(hit) = self.hovered.take()
        {
            events.push(RetainedPointerEvent {
                phase: RetainedPointerPhase::Leave,
                hit,
                button: None,
                wheel_delta: 0,
            });
        }
        if self.captured.as_ref().is_some_and(|captured| {
            !hit_target_is_present(compositor, captured, self.preserve_capture_across_revisions)
        }) {
            self.captured = None;
        }
        events
    }
}

fn hit_target_is_present(
    compositor: &RetainedCompositor,
    hit: &RetainedSurfaceHit,
    preserve_across_revisions: bool,
) -> bool {
    compositor.surfaces().values().any(|surface| {
        surface.id == hit.surface_id
            && (preserve_across_revisions || surface.revision == hit.surface_revision)
            && surface
                .interactive_regions
                .iter()
                .any(|region| region.id == hit.region_id)
    })
}

/// Whether `cursor` marks a resize handle.
const fn is_resize_cursor(cursor: bmux_plugin::surface::PluginSurfaceCursor) -> bool {
    use bmux_plugin::surface::PluginSurfaceCursor;
    matches!(
        cursor,
        PluginSurfaceCursor::ResizeHorizontal
            | PluginSurfaceCursor::ResizeVertical
            | PluginSurfaceCursor::Tui {
                role: bmux_tui::hit::HitRole::ResizeHandle,
                ..
            }
    )
}

fn retarget_hit(
    compositor: &RetainedCompositor,
    captured: &RetainedSurfaceHit,
    x: u16,
    y: u16,
    preserve_across_revisions: bool,
) -> Option<RetainedSurfaceHit> {
    let surface = compositor.surfaces().get(&captured.surface_id)?;
    if !preserve_across_revisions && surface.revision != captured.surface_revision {
        return None;
    }
    let (region_index, _) = surface
        .interactive_regions
        .iter()
        .enumerate()
        .find(|(_, region)| region.id == captured.region_id)?;
    Some(RetainedSurfaceHit {
        surface_id: captured.surface_id,
        surface_revision: surface.revision,
        region_index,
        region_id: captured.region_id.clone(),
        absolute_x: x,
        absolute_y: y,
        surface_x: x.saturating_sub(surface.rect.x),
        surface_y: y.saturating_sub(surface.rect.y),
    })
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RetainedFocusState {
    focused: Option<PluginSurfaceRegionId>,
    suspended: Vec<PluginSurfaceRegionId>,
}

impl RetainedFocusState {
    #[must_use]
    pub const fn focused(&self) -> Option<&PluginSurfaceRegionId> {
        self.focused.as_ref()
    }

    /// Give the keyboard to what was hit: the region itself, or if it takes none, the one
    /// around it on the same surface, unless the surface has the keyboard already.
    pub fn focus_hit(&mut self, compositor: &RetainedCompositor, hit: &RetainedSurfaceHit) -> bool {
        let Some(surface) = compositor.surfaces().get(&hit.surface_id) else {
            return false;
        };
        let Some(region) = surface.interactive_regions.get(hit.region_index) else {
            return false;
        };
        let has_it = || {
            surface
                .interactive_regions
                .iter()
                .any(|region| region.id.is_some() && region.id == self.focused)
        };
        let region = if region.focusable {
            region
        } else if has_it() {
            return false;
        } else {
            let behind = surface.interactive_regions[..hit.region_index].iter().rev();
            let mut behind = behind.filter(|region| {
                region.focusable && rect_contains_point(region.rect, hit.absolute_x, hit.absolute_y)
            });
            let Some(region) = behind.next() else {
                return false;
            };
            region
        };
        let Some(id) = region.id.as_ref() else {
            return false;
        };
        self.focused = Some(id.clone());
        true
    }

    pub const fn clear(&mut self) -> Option<PluginSurfaceRegionId> {
        self.focused.take()
    }

    /// Give `target` the keyboard (a view the host opens holds it).
    pub fn focus(&mut self, target: PluginSurfaceRegionId) {
        self.focused = Some(target);
    }

    pub fn reconcile(&mut self, compositor: &RetainedCompositor) -> bool {
        let present = |target: &PluginSurfaceRegionId| {
            compositor.surfaces().values().any(|surface| {
                surface.paint_rect().is_some()
                    && surface
                        .interactive_regions
                        .iter()
                        .any(|region| region.focusable && region.id.as_ref() == Some(target))
            })
        };
        self.suspended.retain(&present);
        let previous = self.focused.clone();
        let removed = previous.as_ref().is_some_and(|target| !present(target));
        if removed {
            self.focused = None;
        }
        if let Some(target) = self.focused.as_ref()
            && compositor.focus_allowed(target)
        {
            return removed;
        }
        if let Some(target) = self.focused.take() {
            // Bound nested scope history; focus is attachment-local state.
            if self.suspended.len() == 32 {
                self.suspended.remove(0);
            }
            if !self.suspended.contains(&target) {
                self.suspended.push(target);
            }
        }
        if let Some(index) = self
            .suspended
            .iter()
            .rposition(|target| compositor.focus_allowed(target))
        {
            self.focused = Some(self.suspended.remove(index));
        } else {
            self.focused = compositor
                .ordered_surfaces()
                .into_iter()
                .rev()
                .filter(|surface| surface.modal)
                .flat_map(|surface| &surface.interactive_regions)
                .filter(|region| region.focusable)
                .filter_map(|region| region.id.as_ref())
                .find(|target| compositor.focus_allowed(target))
                .cloned();
        }
        // Suspension is not blur: notifying the old owner would destroy the
        // control that must be restored when the child modal disappears.
        removed
    }
}

/// The retained surfaces of a frame, keyed by id.
///
/// Surfaces are shared (`Arc`): taking a copy of the compositor, as each frame
/// does to keep the previous frame's state, copies no surface, and an unchanged
/// surface handed back to [`Self::replace_surfaces`] is recognised by identity
/// without comparing its contents.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RetainedCompositor {
    surfaces: BTreeMap<Uuid, Arc<RetainedSurface>>,
}

impl RetainedCompositor {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            surfaces: BTreeMap::new(),
        }
    }

    /// A compositor holding `surfaces`, as [`Self::replace_surfaces`] leaves one, without
    /// computing the damage of the change.
    #[must_use]
    pub fn from_surfaces(
        surfaces: impl IntoIterator<Item = impl Into<Arc<RetainedSurface>>>,
    ) -> Self {
        Self {
            surfaces: surfaces
                .into_iter()
                .map(|surface| {
                    let surface = surface.into();
                    (surface.id, surface)
                })
                .collect(),
        }
    }

    #[must_use]
    pub const fn surfaces(&self) -> &BTreeMap<Uuid, Arc<RetainedSurface>> {
        &self.surfaces
    }

    #[must_use]
    pub fn ordered_surfaces(&self) -> Vec<&RetainedSurface> {
        let mut surfaces = self
            .surfaces
            .values()
            .map(|surface| &**surface)
            .collect::<Vec<_>>();
        surfaces.sort_by_key(|surface| surface.z_key());
        surfaces
    }

    /// Resolve presentation intent in paint order. Unlike input hit testing,
    /// opaque padding must stop lookup even when it has no input region.
    pub(crate) fn pointer_target(&self, x: u16, y: u16) -> Option<RetainedPointerTarget> {
        for surface in self.ordered_surfaces().into_iter().rev() {
            let Some(rect) = surface.paint_rect() else {
                continue;
            };
            if !rect_contains_point(rect, x, y) {
                continue;
            }
            // Anonymous runtime regions describe content interaction, not an
            // explicit chrome cursor. Do not replace content intent with their
            // default-initialized metadata.
            if let Some(region) = surface.interactive_regions.iter().rev().find(|region| {
                surface.accepts_input
                    && (region.id.is_some()
                        || !matches!(surface.payload, RetainedSurfacePayload::Content { .. }))
                    && rect_contains_point(region.rect, x, y)
            }) {
                return Some(RetainedPointerTarget::Cursor(region.cursor));
            }
            if let RetainedSurfacePayload::Content { content_id } = &surface.payload {
                if surface.accepts_input
                    && rect_contains_point(surface.content_rect.unwrap_or(surface.rect), x, y)
                {
                    return Some(RetainedPointerTarget::Content(*content_id));
                }
                // Decoration and disabled content must not borrow an underlying
                // execution's shape, even when this surface is transparent.
                return Some(RetainedPointerTarget::Blocked);
            }
            if surface.modal || surface.opacity != RetainedOpacity::Transparent {
                return Some(RetainedPointerTarget::Blocked);
            }
        }
        None
    }

    /// Resolve content through retained clipping and z-order before inverting its
    /// transform. Fractional root coordinates must not be floored first: at zoom
    /// below one, several local cells can occupy a single root cell.
    #[must_use]
    pub fn content_cell_at(&self, point: [f64; 2]) -> Option<(Uuid, [f64; 2])> {
        if !point.iter().all(|value| value.is_finite() && *value >= 0.0) {
            return None;
        }
        let contains = |rect: DamageRect| {
            point[0] >= f64::from(rect.x)
                && point[1] >= f64::from(rect.y)
                && point[0] < f64::from(rect.x) + f64::from(rect.w)
                && point[1] < f64::from(rect.y) + f64::from(rect.h)
        };
        let ordered = self.ordered_surfaces();
        let modal_floor = ordered
            .iter()
            .rev()
            .find(|surface| surface.modal && surface.paint_rect().is_some())
            .map(|surface| surface.z_key());
        for surface in ordered.into_iter().rev() {
            if modal_floor.is_some_and(|floor| surface.z_key() < floor) {
                return None;
            }
            let Some(bounds) = surface.paint_rect() else {
                continue;
            };
            if !contains(bounds) {
                continue;
            }
            if let RetainedSurfacePayload::Content { content_id } = surface.payload
                && surface.accepts_input
                && contains(surface.content_rect.unwrap_or(surface.rect))
            {
                let local = if let Some(transform) = surface.content_transform {
                    transform.unproject(point)?
                } else {
                    let content = surface.content_rect.unwrap_or(surface.rect);
                    [
                        point[0] - f64::from(content.x),
                        point[1] - f64::from(content.y),
                    ]
                };
                return Some((content_id, local));
            }
            if surface.opaque
                || surface.modal
                || !surface.interactive_regions.is_empty()
                || matches!(&surface.payload, RetainedSurfacePayload::RenderOps(operations)
                    if operations.iter().any(|operation| contains(render_op_damage_bounds(operation))))
            {
                return None;
            }
        }
        None
    }

    /// Original ordered paint above local content, with bounded subtraction and
    /// payload work. Unknown intersecting paint is explicitly unsupported.
    // Keep ordered admission and subtraction together: separating the payload
    // charge from its clone makes this resource boundary harder to audit.
    #[allow(clippy::too_many_lines)]
    #[must_use]
    pub fn content_paint_plan(&self, id: Uuid, limit: usize) -> Option<ContentPaintPlan> {
        if self.surfaces.len() > 4096 {
            return None;
        }
        let limit = limit.min(4096);
        let source = self.surfaces.get(&id)?;
        if !matches!(source.payload, RetainedSurfacePayload::Content { .. }) || limit == 0 {
            return None;
        }
        let content = source.content_rect.unwrap_or(source.rect);
        let content_clip = intersect_rects(content, source.paint_rect()?)?;
        let mut clips = vec![content_clip];
        let mut overlays = Vec::new();
        let mut work = 0_usize;
        let mut bytes = 0_usize;
        for surface in self.ordered_surfaces() {
            if surface.z_key() <= source.z_key() {
                continue;
            }
            let Some(bounds) = surface.paint_rect() else {
                continue;
            };
            if surface.opaque {
                let mut next = Vec::new();
                for clip in clips {
                    work = work.checked_add(1)?;
                    if work > 1_000_000 {
                        return None;
                    }
                    next.extend(
                        crate::reconcile::subtract_damage_rect(clip, bounds)
                            .into_iter()
                            .flatten(),
                    );
                    if next.len() > limit {
                        return None;
                    }
                }
                clips = next;
                continue;
            }
            if !clips
                .iter()
                .any(|clip| intersect_rects(*clip, bounds).is_some())
            {
                continue;
            }
            let RetainedSurfacePayload::RenderOps(operations) = &surface.payload else {
                return None;
            };
            if operations.len() > 4096 {
                return None;
            }
            for (operation_index, operation) in operations.iter().enumerate() {
                match operation {
                    RenderOp::StyledText { spans, .. } if spans.len() > 4096 => return None,
                    RenderOp::CellGrid { rows, .. } => {
                        if rows.len() > 4096 {
                            return None;
                        }
                        let count = rows
                            .iter()
                            .try_fold(0_usize, |n, row| n.checked_add(row.len()))?;
                        work = work.checked_add(count)?;
                        if work > 1_000_000 {
                            return None;
                        }
                    }
                    _ => {}
                }
                work = work.checked_add(clips.len().max(1))?;
                if work > 1_000_000 {
                    return None;
                }
                // Charge original payload before cloning; geometric bounds alone
                // do not bound combining sequences or empty grid rows.
                let payload = match operation {
                    RenderOp::TextRun { text, .. } => text.len(),
                    RenderOp::StyledText { spans, .. } => {
                        spans.iter().try_fold(0_usize, |n, span| {
                            n.checked_add(span.text.len())
                                .and_then(|n| n.checked_add(std::mem::size_of_val(span)))
                        })?
                    }
                    RenderOp::CellGrid { rows, .. } => {
                        rows.iter().try_fold(0_usize, |n, row| {
                            row.iter()
                                .try_fold(n.checked_add(std::mem::size_of_val(row))?, |n, cell| {
                                    n.checked_add(std::mem::size_of_val(cell))
                                })
                        })?
                    }
                    _ => std::mem::size_of_val(operation),
                };
                bytes = bytes.checked_add(payload)?;
                if bytes > 16 * 1024 * 1024 || overlays.len() >= limit.min(4096) {
                    return None;
                }
                let paint_bounds = match operation {
                    // A grid's final character can be wide; retain its original
                    // advance rather than clipping it to the row's entry count.
                    RenderOp::CellGrid { .. } => bounds,
                    _ => render_op_damage_bounds(operation),
                };
                let Some(clip) = intersect_rects(paint_bounds, bounds)
                    .and_then(|clip| intersect_rects(clip, content_clip))
                else {
                    continue;
                };
                if !clips
                    .iter()
                    .any(|visible| intersect_rects(*visible, clip).is_some())
                {
                    continue;
                }
                overlays.push(ContentPaintOverlay {
                    surface_id: surface.id,
                    owner: surface.owner.clone(),
                    revision: surface.revision,
                    operation_index,
                    operation: operation.clone(),
                    clip,
                });
            }
        }
        Some(ContentPaintPlan { clips, overlays })
    }

    /// Winning content clips from this compositor, suitable for local-grid paint.
    /// A bounded caller can reject fragmentation instead of losing occlusion.
    #[must_use]
    pub fn visible_content_clips(&self, id: Uuid, limit: usize) -> Option<Vec<DamageRect>> {
        let source = self.surfaces.get(&id)?;
        let content = source.content_rect.unwrap_or(source.rect);
        let mut clips = vec![intersect_rects(content, source.paint_rect()?)?];
        let mut work = 0_usize;
        for surface in self.ordered_surfaces() {
            if surface.z_key() <= source.z_key() {
                continue;
            }
            let Some(bounds) = surface.paint_rect() else {
                continue;
            };
            let occluders = if surface.opaque {
                vec![bounds]
            } else if let RetainedSurfacePayload::RenderOps(operations) = &surface.payload {
                // Flattened root cells have lost transparent-paint provenance.
                // Reject overlap rather than cover locally reflowed content with
                // root cells containing the old underlying source presentation.
                if operations.len() > 4096
                    || operations.iter().any(|operation| {
                        intersect_rects(render_op_damage_bounds(operation), bounds).is_some_and(
                            |paint| {
                                clips
                                    .iter()
                                    .any(|clip| intersect_rects(*clip, paint).is_some())
                            },
                        )
                    })
                {
                    return None;
                }
                continue;
            } else {
                // Unknown paint cannot be safely placed below a local grid.
                if intersect_rects(content, bounds).is_some() {
                    return None;
                }
                continue;
            };
            for occluder in occluders {
                let mut next = Vec::new();
                for rect in clips {
                    work = work.checked_add(1)?;
                    if work > 1_000_000 {
                        return None;
                    }
                    next.extend(
                        crate::reconcile::subtract_damage_rect(rect, occluder)
                            .into_iter()
                            .flatten(),
                    );
                    if next.len() > limit {
                        return None;
                    }
                }
                clips = next;
            }
        }
        (clips.len() <= limit).then_some(clips)
    }

    #[must_use]
    pub fn hit_test(&self, x: u16, y: u16) -> Option<RetainedSurfaceHit> {
        let ordered = self.ordered_surfaces();
        let mut modal_floor = None;
        for (index, surface) in ordered.iter().enumerate() {
            if surface.modal
                && surface
                    .paint_rect()
                    .is_some_and(|rect| rect_contains_point(rect, x, y))
            {
                modal_floor = Some(index);
            }
        }
        let start = modal_floor.unwrap_or(0);
        ordered
            .into_iter()
            .enumerate()
            .rev()
            .take_while(|(index, _)| *index >= start)
            .find_map(|(_, surface)| {
                let paint_rect = surface.paint_rect()?;
                if !rect_contains_point(paint_rect, x, y) {
                    return None;
                }
                surface
                    .interactive_regions
                    .iter()
                    .enumerate()
                    .rev()
                    .find(|(_, region)| rect_contains_point(region.rect, x, y))
                    .map(|(region_index, region)| RetainedSurfaceHit {
                        surface_id: surface.id,
                        surface_revision: surface.revision,
                        region_index,
                        region_id: region.id.clone(),
                        absolute_x: x,
                        absolute_y: y,
                        surface_x: x.saturating_sub(surface.rect.x),
                        surface_y: y.saturating_sub(surface.rect.y),
                    })
            })
    }

    /// Whether an unhandled event is still owned by the retained scene.
    /// Modal allocations block fallthrough even in non-interactive padding.
    #[must_use]
    pub fn blocks_background_input(&self, x: u16, y: u16) -> bool {
        self.surfaces.values().any(|surface| {
            surface.modal
                && surface
                    .paint_rect()
                    .is_some_and(|rect| rect_contains_point(rect, x, y))
        }) || self
            .hit_test(x, y)
            .is_some_and(|hit| self.endpoint_for_hit(&hit).is_some())
    }

    /// Resolve a source-owned cursor against the same clipping and ordering as paint.
    #[must_use]
    pub fn point_visible_from(&self, source: Uuid, x: u16, y: u16) -> bool {
        let Some(source) = self.surfaces.get(&source) else {
            return false;
        };
        source
            .paint_rect()
            .is_some_and(|rect| rect_contains_point(rect, x, y))
            && !self.surfaces.values().any(|surface| {
                surface.z_key() > source.z_key()
                    && surface.opaque
                    && surface
                        .paint_rect()
                        .is_some_and(|rect| rect_contains_point(rect, x, y))
            })
    }

    /// The parts of `area` that a surface shows and nothing opaque above it covers, at most
    /// `limit` of them.
    #[must_use]
    pub fn uncovered(&self, source: Uuid, area: DamageRect, limit: usize) -> Vec<DamageRect> {
        let Some(source) = self.surfaces.get(&source) else {
            return Vec::new();
        };
        let mut parts: Vec<DamageRect> = source
            .paint_rect()
            .and_then(|painted| intersect_rects(area, painted))
            .into_iter()
            .collect();
        for above in self.surfaces.values() {
            if above.opaque
                && above.z_key() > source.z_key()
                && let Some(covered) = above.paint_rect()
            {
                parts = parts
                    .into_iter()
                    .flat_map(|part| crate::reconcile::subtract_damage_rect(part, covered))
                    .flatten()
                    .collect();
                parts.truncate(limit);
            }
        }
        parts
    }

    /// Clipped opaque overlays above runtime content, in paint order. This is
    /// shared by graphics lowering and overlay-coverage invalidation.
    #[must_use]
    pub fn content_occluders(&self) -> Vec<DamageRect> {
        let content = self
            .surfaces
            .values()
            .filter(|surface| matches!(surface.payload, RetainedSurfacePayload::Content { .. }))
            .collect::<Vec<_>>();
        self.ordered_surfaces()
            .into_iter()
            .filter(|surface| {
                surface.opaque
                    && !matches!(surface.payload, RetainedSurfacePayload::Content { .. })
                    && content.iter().any(|source| {
                        surface.z_key() > source.z_key()
                            && intersect_rects(surface.rect, source.rect).is_some()
                    })
            })
            .filter_map(RetainedSurface::paint_rect)
            .collect()
    }

    /// Clipped painted surfaces that are not pane content and sit above pane content they
    /// overlap, opaque or not. Moving rows inside any of these rects on the host terminal
    /// would move what is drawn over them.
    #[must_use]
    pub fn content_covering_rects(&self) -> Vec<DamageRect> {
        let content = self
            .surfaces
            .values()
            .filter(|surface| matches!(surface.payload, RetainedSurfacePayload::Content { .. }))
            .collect::<Vec<_>>();
        self.ordered_surfaces()
            .into_iter()
            .filter(|surface| !matches!(surface.payload, RetainedSurfacePayload::Content { .. }))
            .filter_map(|surface| {
                let rect = surface.paint_rect()?;
                content
                    .iter()
                    .any(|source| {
                        surface.z_key() > source.z_key()
                            && intersect_rects(rect, source.content_rect.unwrap_or(source.rect))
                                .is_some()
                    })
                    .then_some(rect)
            })
            .collect()
    }

    /// Whether any painted surface that is not pane content sits above pane content it
    /// overlaps, opaque or not, and intersects `rect`.
    #[must_use]
    pub fn covers_rect(&self, rect: DamageRect) -> bool {
        self.content_covering_rects()
            .into_iter()
            .any(|cover| intersect_rects(cover, rect).is_some())
    }

    /// Whether any painted surface that is not pane content sits above pane content it
    /// overlaps, opaque or not. While one does, pane rows must not be moved on the host terminal,
    /// since moving them would move what is drawn over them.
    #[must_use]
    pub fn covers_content(&self) -> bool {
        let content = self
            .surfaces
            .values()
            .filter(|surface| matches!(surface.payload, RetainedSurfacePayload::Content { .. }))
            .collect::<Vec<_>>();
        self.surfaces.values().any(|surface| {
            !matches!(surface.payload, RetainedSurfacePayload::Content { .. })
                && surface.paint_rect().is_some_and(|rect| {
                    content.iter().any(|source| {
                        surface.z_key() > source.z_key()
                            && intersect_rects(rect, source.content_rect.unwrap_or(source.rect))
                                .is_some()
                    })
                })
        })
    }

    /// A visible modal without a focusable child still excludes background keys.
    #[must_use]
    pub fn has_modal_scope(&self) -> bool {
        self.surfaces
            .values()
            .any(|surface| surface.modal && surface.paint_rect().is_some())
    }

    /// The surface `id` takes no more input from what is behind it, though it is painted until the
    /// next frame: what it asked was answered.
    pub fn end_modal(&mut self, id: Uuid) {
        if let Some(surface) = self.surfaces.get_mut(&id).filter(|surface| surface.modal) {
            Arc::make_mut(surface).modal = false;
        }
    }

    /// A modal may keep its originating control focused only within the same
    /// owner and declared input endpoint. Unrelated modal scopes exclude it.
    #[must_use]
    pub fn focus_allowed(&self, target: &PluginSurfaceRegionId) -> bool {
        let Some(endpoint) = self.endpoint_for_region(target) else {
            return false;
        };
        let top_modal = self
            .ordered_surfaces()
            .into_iter()
            .rev()
            .find(|surface| surface.modal && surface.paint_rect().is_some());
        top_modal.is_none_or(|surface| {
            surface.interactive_regions.iter().any(|region| {
                region
                    .id
                    .as_ref()
                    .is_some_and(|id| id.owner_plugin_id == target.owner_plugin_id)
                    && region.endpoint.as_ref() == Some(endpoint)
            })
        })
    }

    /// Whether a pointer hit belongs to the focused control's modal scope.
    #[must_use]
    pub fn hit_in_focus_scope(
        &self,
        target: &PluginSurfaceRegionId,
        hit: &RetainedSurfaceHit,
    ) -> bool {
        hit.region_id
            .as_ref()
            .is_some_and(|id| id.owner_plugin_id == target.owner_plugin_id)
            && self
                .surfaces
                .get(&hit.surface_id)
                .is_some_and(|surface| surface.modal)
            && self
                .endpoint_for_region(target)
                .is_some_and(|endpoint| self.endpoint_for_hit(hit) == Some(endpoint))
    }

    #[must_use]
    pub fn endpoint_for_region(
        &self,
        target: &PluginSurfaceRegionId,
    ) -> Option<&bmux_plugin::AttachInputEndpoint> {
        self.surfaces.values().find_map(|surface| {
            surface.interactive_regions.iter().find_map(|region| {
                (region.id.as_ref() == Some(target))
                    .then_some(region.endpoint.as_ref())
                    .flatten()
            })
        })
    }

    /// Whether the panes go on looking focused while `target` has the keyboard.
    #[must_use]
    pub fn focus_is_passive(&self, target: &PluginSurfaceRegionId) -> bool {
        self.surfaces.values().any(|surface| {
            surface.passive_focus
                && surface
                    .interactive_regions
                    .iter()
                    .any(|region| region.id.as_ref() == Some(target))
        })
    }

    /// The region an input event is addressed to, with the revision and key
    /// the producer published it with.
    #[must_use]
    pub fn input_target(
        &self,
        target: &PluginSurfaceRegionId,
    ) -> Option<bmux_plugin::AttachInputTarget> {
        self.surfaces.values().find_map(|surface| {
            surface.interactive_regions.iter().find_map(|region| {
                (region.id.as_ref() == Some(target)).then(|| bmux_plugin::AttachInputTarget {
                    surface: target.surface_local_id.clone(),
                    region: target.region_local_id.clone(),
                    revision: surface.revision.unwrap_or_default(),
                    key: region.key,
                })
            })
        })
    }

    #[must_use]
    pub fn endpoint_for_hit(
        &self,
        hit: &RetainedSurfaceHit,
    ) -> Option<&bmux_plugin::AttachInputEndpoint> {
        let surface = self.surfaces.get(&hit.surface_id)?;
        if surface.revision != hit.surface_revision {
            return None;
        }
        let region = surface.interactive_regions.get(hit.region_index)?;
        if region.id != hit.region_id {
            return None;
        }
        region.endpoint.as_ref()
    }

    #[must_use]
    pub fn cursor_for_hit(
        &self,
        hit: &RetainedSurfaceHit,
    ) -> Option<bmux_plugin::surface::PluginSurfaceCursor> {
        let surface = self.surfaces.get(&hit.surface_id)?;
        if surface.revision != hit.surface_revision {
            return None;
        }
        let region = surface.interactive_regions.get(hit.region_index)?;
        if region.id != hit.region_id {
            return None;
        }
        Some(region.cursor)
    }

    #[must_use]
    pub fn repaint_plan(&self, damage: &RetainedDamage) -> Vec<RetainedRepaintSurface> {
        let damage_rects = match damage {
            RetainedDamage::None => return Vec::new(),
            RetainedDamage::Full { viewport } => vec![*viewport],
            RetainedDamage::Regions(rects) => rects.clone(),
        };

        let ordered = self.ordered_surfaces();
        let mut by_surface: BTreeMap<Uuid, RetainedRepaintSurface> = BTreeMap::new();
        for damage_rect in damage_rects {
            let intersecting = ordered
                .iter()
                .enumerate()
                .filter_map(|(index, surface)| {
                    let paint_rect = surface.paint_rect()?;
                    let damage = intersect_rects(damage_rect, paint_rect)?;
                    Some((index, *surface, damage))
                })
                .collect::<Vec<_>>();
            if intersecting.is_empty() {
                continue;
            }

            let start_index = intersecting
                .iter()
                .rev()
                .find_map(|(index, surface, _)| {
                    let paint_rect = surface.paint_rect()?;
                    if surface.opacity != RetainedOpacity::Opaque
                        || !rect_contains(paint_rect, damage_rect)
                    {
                        return None;
                    }
                    let earliest_transparent_underlay = intersecting
                        .iter()
                        .take_while(|(under_index, _, _)| under_index < index)
                        .filter(|(_, under_surface, _)| {
                            under_surface.opacity != RetainedOpacity::Opaque
                        })
                        .map(|(under_index, _, _)| *under_index)
                        .min();
                    Some(earliest_transparent_underlay.unwrap_or(*index))
                })
                .unwrap_or(0);

            for (index, surface, surface_damage) in intersecting {
                if index < start_index {
                    continue;
                }
                by_surface
                    .entry(surface.id)
                    .and_modify(|entry| entry.damage.push(surface_damage))
                    .or_insert_with(|| RetainedRepaintSurface {
                        surface_id: surface.id,
                        rect: surface.rect,
                        layer: surface.layer,
                        z: surface.z,
                        opaque: surface.opaque,
                        modal: surface.modal,
                        opacity: surface.opacity,
                        clip_rect: surface.clip_rect,
                        interactive_regions: surface.interactive_regions.clone(),
                        damage: vec![surface_damage],
                    });
            }
        }

        let mut plan = by_surface.into_values().collect::<Vec<_>>();
        plan.sort_by_key(|surface| (surface.layer, surface.z, surface.surface_id));
        plan
    }

    pub fn replace_surfaces(
        &mut self,
        next_surfaces: impl IntoIterator<Item = impl Into<Arc<RetainedSurface>>>,
        viewport: DamageRect,
        policy: DamageCoalescingPolicy,
    ) -> RetainedDamage {
        let previous = std::mem::take(&mut self.surfaces);
        let next = next_surfaces
            .into_iter()
            .map(|surface| {
                let surface = surface.into();
                (surface.id, surface)
            })
            .collect::<BTreeMap<_, _>>();
        let damage = retained_scene_damage_between(&previous, &next, viewport, policy);
        self.surfaces = next;
        damage
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RetainedDamage {
    None,
    Full { viewport: DamageRect },
    Regions(Vec<DamageRect>),
}

impl RetainedDamage {
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        matches!(self, Self::None)
    }

    #[must_use]
    pub const fn is_full(&self) -> bool {
        matches!(self, Self::Full { .. })
    }

    #[must_use]
    pub fn rects(&self) -> &[DamageRect] {
        match self {
            Self::None | Self::Full { .. } => &[],
            Self::Regions(rects) => rects,
        }
    }
}

#[must_use]
pub fn retained_damage_from_absolute_rects(
    rects: impl IntoIterator<Item = DamageRect>,
    viewport: DamageRect,
    policy: DamageCoalescingPolicy,
) -> RetainedDamage {
    coalesce_absolute_damage(rects.into_iter().collect(), viewport, policy)
}

#[must_use]
pub fn merge_retained_damages(
    damages: impl IntoIterator<Item = RetainedDamage>,
    viewport: DamageRect,
    policy: DamageCoalescingPolicy,
) -> RetainedDamage {
    let mut rects = Vec::new();
    for damage in damages {
        match damage {
            RetainedDamage::None => {}
            RetainedDamage::Full { .. } => return RetainedDamage::Full { viewport },
            RetainedDamage::Regions(next) => rects.extend(next),
        }
    }
    coalesce_absolute_damage(rects, viewport, policy)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetainedRepaintSurface {
    pub surface_id: Uuid,
    pub rect: DamageRect,
    pub layer: i16,
    pub z: i32,
    pub opaque: bool,
    pub modal: bool,
    pub opacity: RetainedOpacity,
    pub clip_rect: Option<DamageRect>,
    pub interactive_regions: Vec<RetainedInteractiveRegion>,
    pub damage: Vec<DamageRect>,
}

#[must_use]
pub fn retained_frame_damage_from_frame_damage(
    scene: &AttachScene,
    frame_damage: &FrameDamage,
    viewport: DamageRect,
    policy: DamageCoalescingPolicy,
) -> RetainedDamage {
    if frame_damage.is_full_frame() {
        return RetainedDamage::Full { viewport };
    }
    let mut rects = Vec::new();
    if frame_damage.overlay_damaged() {
        rects.extend(layer_rects(scene, AttachLayer::Overlay));
        rects.extend(layer_rects(scene, AttachLayer::FloatingPane));
        rects.extend(layer_rects(scene, AttachLayer::Tooltip));
    }

    for surface in scene.surfaces.iter().filter(|surface| surface.visible) {
        if frame_damage.extension_surfaces().contains(&surface.id) {
            rects.push(damage_rect_from_attach_rect(surface.rect));
        }
        for rect in frame_damage.extension_surface_rects(surface.id) {
            rects.push(translate_damage_rect(
                *rect,
                damage_rect_from_attach_rect(surface.rect),
            ));
        }
        for rect in frame_damage.vacated_surface_rects(surface.id) {
            rects.push(translate_damage_rect(
                *rect,
                damage_rect_from_attach_rect(surface.rect),
            ));
        }
        let Some(pane_id) = surface.pane_id else {
            continue;
        };
        if frame_damage.content_surfaces().contains(&pane_id) {
            rects.push(damage_rect_from_attach_rect(surface.content_rect));
        }
        for rect in frame_damage.content_surface_rects(pane_id) {
            rects.push(translate_damage_rect(
                *rect,
                damage_rect_from_attach_rect(surface.content_rect),
            ));
        }
    }
    rects.extend(damage_above_queried_extensions(scene, frame_damage));
    coalesce_absolute_damage(rects, viewport, policy)
}

/// An extension asked for its changes to a surface, such as a pane's border, may draw anywhere on
/// it: what lies above it there is painted again.
fn damage_above_queried_extensions<'a>(
    scene: &'a AttachScene,
    frame_damage: &'a FrameDamage,
) -> impl Iterator<Item = DamageRect> + 'a {
    let order = |index: usize, surface: &bmux_attach_layout_protocol::AttachSurface| {
        (surface.layer, surface.z, index)
    };
    let visible = || {
        scene
            .surfaces
            .iter()
            .enumerate()
            .filter(|(_, surface)| surface.visible)
    };
    visible()
        .filter(|(_, surface)| frame_damage.extension_surface_queried(surface.id))
        .flat_map(move |(index, queried)| {
            visible()
                .filter(move |(above, surface)| order(*above, surface) > order(index, queried))
                .filter_map(|(_, surface)| {
                    intersect_rects(
                        damage_rect_from_attach_rect(surface.rect),
                        damage_rect_from_attach_rect(queried.rect),
                    )
                })
        })
}

#[must_use]
pub fn retained_repaint_plan_from_frame_damage(
    scene: &AttachScene,
    frame_damage: &FrameDamage,
    viewport: DamageRect,
    policy: DamageCoalescingPolicy,
) -> Vec<RetainedRepaintSurface> {
    if frame_damage.is_empty() || scene.surfaces.is_empty() {
        return Vec::new();
    }
    let mut compositor = RetainedCompositor::new();
    let damage = retained_frame_damage_from_frame_damage(scene, frame_damage, viewport, policy);
    // Lowered as the map is built: no intermediate list of surfaces.
    let _ = compositor.replace_surfaces(
        retained_surfaces_of_attach_scene(scene),
        viewport,
        DamageCoalescingPolicy {
            max_rects: usize::MAX,
            max_area_percent: 100,
            scroll_passthrough: false,
        },
    );
    compositor.repaint_plan(&damage)
}

#[must_use]
pub fn frame_damage_from_retained_repaint_plan(
    scene: &AttachScene,
    plan: &[RetainedRepaintSurface],
    policy: DamageCoalescingPolicy,
) -> FrameDamage {
    let mut frame_damage = FrameDamage::default();
    for repaint in plan {
        let Some(surface) = scene
            .surfaces
            .iter()
            .find(|surface| surface.id == repaint.surface_id && surface.visible)
        else {
            continue;
        };
        mark_retained_surface_repaint_damage(&mut frame_damage, surface, &repaint.damage, policy);
    }
    frame_damage
}

#[must_use]
pub fn retained_surfaces_from_attach_scene(scene: &AttachScene) -> Vec<RetainedSurface> {
    retained_surfaces_of_attach_scene(scene).collect()
}

/// [`retained_surfaces_from_attach_scene`], lowered one at a time: what keeps the surfaces in
/// another collection (a compositor's map, a list of `Arc`s) builds no intermediate list.
pub fn retained_surfaces_of_attach_scene(
    scene: &AttachScene,
) -> impl Iterator<Item = RetainedSurface> + '_ {
    scene
        .surfaces
        .iter()
        .filter(|surface| surface.visible)
        .map(|surface| {
            let payload = surface
                .pane_id
                .map_or(RetainedSurfacePayload::Unknown, |pane_id| {
                    RetainedSurfacePayload::Content {
                        content_id: pane_id,
                    }
                });
            RetainedSurface::with_payload(
                surface.id,
                damage_rect_from_attach_rect(surface.rect),
                retained_layer_order(surface.layer),
                surface.z,
                RetainedOpacity::from_opaque(surface.opaque),
                payload,
            )
            .with_content_rect(damage_rect_from_attach_rect(surface.content_rect))
            .with_accepts_input(surface.accepts_input)
            .with_interactive_regions(
                surface
                    .interactive_regions
                    .iter()
                    .map(|region| damage_rect_from_attach_rect(region.rect))
                    .collect(),
            )
        })
}

fn mark_retained_surface_repaint_damage(
    frame_damage: &mut FrameDamage,
    surface: &bmux_attach_layout_protocol::AttachSurface,
    absolute_damage: &[DamageRect],
    policy: DamageCoalescingPolicy,
) {
    let surface_rect = damage_rect_from_attach_rect(surface.rect);
    let content_rect = damage_rect_from_attach_rect(surface.content_rect);
    for rect in absolute_damage {
        if let Some(surface_damage) = intersect_rects(*rect, surface_rect) {
            frame_damage.mark_extension_surface_rect(
                surface.id,
                relative_damage_rect(surface_damage, surface_rect),
                (surface.rect.w, surface.rect.h),
                policy,
            );
        }
        let Some(pane_id) = surface.pane_id else {
            continue;
        };
        if let Some(content_damage) = intersect_rects(*rect, content_rect) {
            frame_damage.mark_content_surface_rect(
                pane_id,
                relative_damage_rect(content_damage, content_rect),
                (surface.content_rect.w, surface.content_rect.h),
                policy,
            );
        }
    }
}

const fn relative_damage_rect(rect: DamageRect, origin: DamageRect) -> DamageRect {
    DamageRect::new(
        rect.x.saturating_sub(origin.x),
        rect.y.saturating_sub(origin.y),
        rect.w,
        rect.h,
    )
}

fn layer_rects(scene: &AttachScene, layer: AttachLayer) -> impl Iterator<Item = DamageRect> + '_ {
    scene
        .surfaces
        .iter()
        .filter(move |surface| surface.visible && surface.layer == layer)
        .map(|surface| damage_rect_from_attach_rect(surface.rect))
}

const fn translate_damage_rect(rect: DamageRect, origin: DamageRect) -> DamageRect {
    DamageRect::new(
        origin.x.saturating_add(rect.x),
        origin.y.saturating_add(rect.y),
        rect.w,
        rect.h,
    )
}

#[must_use]
pub const fn retained_layer_order(layer: AttachLayer) -> i16 {
    match layer {
        AttachLayer::Pane => 10,
        AttachLayer::Overlay => 20,
        AttachLayer::FloatingPane => 30,
        AttachLayer::Tooltip => 40,
        AttachLayer::Cursor => 50,
    }
}

const fn damage_rect_from_attach_rect(rect: AttachRect) -> DamageRect {
    DamageRect::new(rect.x, rect.y, rect.w, rect.h)
}

fn retained_scene_damage_between(
    previous: &BTreeMap<Uuid, Arc<RetainedSurface>>,
    next: &BTreeMap<Uuid, Arc<RetainedSurface>>,
    viewport: DamageRect,
    policy: DamageCoalescingPolicy,
) -> RetainedDamage {
    let mut damaged = Vec::new();
    let surface_ids = previous
        .keys()
        .chain(next.keys())
        .copied()
        .collect::<BTreeSet<_>>();
    for surface_id in surface_ids {
        match (previous.get(&surface_id), next.get(&surface_id)) {
            // The same shared surface, or an equal one, changed nothing.
            (Some(prev), Some(next)) if Arc::ptr_eq(prev, next) || prev == next => {}
            (Some(prev), Some(next)) if retained_surface_metadata_equal(prev, next) => {
                damaged.extend(render_ops_damage_between(prev, next));
            }
            // Moved, resized or restyled: the new bounds repaint, and of the old
            // bounds only what the surface vacated.
            (Some(prev), Some(next)) => {
                damaged.extend(
                    crate::reconcile::subtract_damage_rect(prev.rect, next.rect)
                        .into_iter()
                        .flatten(),
                );
                damaged.push(next.rect);
            }
            (Some(prev), None) => damaged.push(prev.rect),
            (None, Some(next)) => damaged.push(next.rect),
            (None, None) => {}
        }
    }
    // Too much changed graph damage is the whole viewport: a frame clears and repaints the
    // regions of changed surfaces, which the bounds of scattered changes would overreach.
    coalesce_absolute_damage_escalating(damaged, viewport, policy, Escalation::Viewport)
}

fn retained_surface_metadata_equal(previous: &RetainedSurface, next: &RetainedSurface) -> bool {
    previous.id == next.id
        && previous.rect == next.rect
        && previous.layer == next.layer
        && previous.z == next.z
        && previous.opaque == next.opaque
        && previous.opacity == next.opacity
        && previous.clip_rect == next.clip_rect
        && previous.content_rect == next.content_rect
        && previous.content_transform == next.content_transform
        && previous.accepts_input == next.accepts_input
        && previous.interactive_regions == next.interactive_regions
}

fn render_ops_damage_between(
    previous: &RetainedSurface,
    next: &RetainedSurface,
) -> Vec<DamageRect> {
    let (
        RetainedSurfacePayload::RenderOps(previous_ops),
        RetainedSurfacePayload::RenderOps(next_ops),
    ) = (&previous.payload, &next.payload)
    else {
        return vec![previous.rect, next.rect];
    };
    let previous_rows = render_ops_row_signatures(previous_ops, previous.rect);
    let next_rows = render_ops_row_signatures(next_ops, next.rect);
    (previous.rect.y..previous.rect.bottom())
        .filter(|row| previous_rows.get(row) != next_rows.get(row))
        .filter_map(|row| {
            previous_rows
                .get(&row)
                .into_iter()
                .flatten()
                .chain(next_rows.get(&row).into_iter().flatten())
                .filter_map(|op| intersect_rects(render_op_damage_bounds(op), previous.rect))
                .map(|bounds| DamageRect::new(bounds.x, row, bounds.w, 1))
                .reduce(DamageRect::union)
        })
        .collect()
}

fn render_ops_row_signatures(
    ops: &[RenderOp],
    surface_rect: DamageRect,
) -> BTreeMap<u16, Vec<&RenderOp>> {
    let mut rows = BTreeMap::new();
    for op in ops {
        let bounds = render_op_damage_bounds(op);
        let Some(bounds) = intersect_rects(bounds, surface_rect) else {
            continue;
        };
        for row in bounds.y..bounds.bottom() {
            rows.entry(row).or_insert_with(Vec::new).push(op);
        }
    }
    rows
}

fn render_op_damage_bounds(op: &RenderOp) -> DamageRect {
    match op {
        RenderOp::TextRun { x, y, text, .. } => {
            DamageRect::new(*x, *y, render_text_width_u16(text), 1)
        }
        RenderOp::StyledText { x, y, spans } => DamageRect::new(
            *x,
            *y,
            spans.iter().fold(0_u16, |width, span| {
                width.saturating_add(render_text_width_u16(&span.text))
            }),
            1,
        ),
        RenderOp::ClearRect { rect, .. }
        | RenderOp::FillRect { rect, .. }
        | RenderOp::Border { rect, .. } => DamageRect::new(rect.x, rect.y, rect.w, rect.h),
        RenderOp::EraseRowSegment { x, y, width, .. } => DamageRect::new(*x, *y, *width, 1),
        RenderOp::CellGrid { x, y, rows } => DamageRect::new(
            *x,
            *y,
            rows.iter()
                .map(Vec::len)
                .max()
                .and_then(|width| u16::try_from(width).ok())
                .unwrap_or(u16::MAX),
            u16::try_from(rows.len()).unwrap_or(u16::MAX),
        ),
        RenderOp::Cells(block) => DamageRect::new(block.x, block.y, block.width, block.height),
    }
}

/// What damage past the coalescing policy's bounds becomes.
#[derive(Clone, Copy)]
enum Escalation {
    /// One rectangle around it all: what lies outside the damage (a status bar beside a pane
    /// that filled most of the screen) is not repainted with it.
    Bounds,
    /// The whole viewport.
    Viewport,
}

fn coalesce_absolute_damage(
    rects: Vec<DamageRect>,
    viewport: DamageRect,
    policy: DamageCoalescingPolicy,
) -> RetainedDamage {
    coalesce_absolute_damage_escalating(rects, viewport, policy, Escalation::Bounds)
}

fn coalesce_absolute_damage_escalating(
    rects: Vec<DamageRect>,
    viewport: DamageRect,
    policy: DamageCoalescingPolicy,
    escalation: Escalation,
) -> RetainedDamage {
    let mut merged: Vec<DamageRect> = Vec::new();
    for rect in rects {
        let Some(mut next) = intersect_rects(rect, viewport) else {
            continue;
        };
        let mut index = 0;
        while index < merged.len() {
            if merged[index].rectangular_union(next) {
                next = merged.swap_remove(index).union(next);
                index = 0;
            } else {
                index += 1;
            }
        }
        merged.push(next);
    }
    if merged.is_empty() {
        return RetainedDamage::None;
    }

    let viewport_area = viewport.area();
    if viewport_area == 0 {
        return RetainedDamage::None;
    }
    let damaged_area = merged
        .iter()
        .fold(0_u32, |area, rect| area.saturating_add(rect.area()));
    let area_percent = damaged_area.saturating_mul(100) / viewport_area;
    if merged.len() > policy.max_rects || area_percent >= u32::from(policy.max_area_percent) {
        let bounds = match escalation {
            Escalation::Bounds => merged
                .iter()
                .copied()
                .reduce(DamageRect::union)
                .unwrap_or(viewport),
            Escalation::Viewport => viewport,
        };
        if bounds == viewport {
            RetainedDamage::Full { viewport }
        } else {
            RetainedDamage::Regions(vec![bounds])
        }
    } else {
        RetainedDamage::Regions(merged)
    }
}

/// Sweep rectangle edges rather than terminal cells. Memory is linear in the
/// retained occluder count and independent of terminal dimensions.
fn rect_has_uncovered_area(rect: DamageRect, occluders: &[DamageRect]) -> bool {
    let mut edges = vec![rect.x, rect.right()];
    for cover in occluders {
        edges.extend([cover.x, cover.right()]);
    }
    edges.sort_unstable();
    edges.dedup();
    for slab in edges.windows(2) {
        let mut intervals = occluders
            .iter()
            .filter(|cover| cover.x <= slab[0] && cover.right() >= slab[1])
            .map(|cover| (cover.y, cover.bottom()))
            .collect::<Vec<_>>();
        intervals.sort_unstable();
        let mut bottom = rect.y;
        for (start, end) in intervals {
            if start > bottom {
                return true;
            }
            bottom = bottom.max(end);
        }
        if bottom < rect.bottom() {
            return true;
        }
    }
    false
}

const fn rect_contains_point(rect: DamageRect, x: u16, y: u16) -> bool {
    x >= rect.x
        && x < rect.x.saturating_add(rect.w)
        && y >= rect.y
        && y < rect.y.saturating_add(rect.h)
}

const fn rect_contains(outer: DamageRect, inner: DamageRect) -> bool {
    outer.x <= inner.x
        && outer.y <= inner.y
        && outer.right() >= inner.right()
        && outer.bottom() >= inner.bottom()
}

const fn intersect_rects(a: DamageRect, b: DamageRect) -> Option<DamageRect> {
    let x1 = if a.x > b.x { a.x } else { b.x };
    let y1 = if a.y > b.y { a.y } else { b.y };
    let x2 = if a.right() < b.right() {
        a.right()
    } else {
        b.right()
    };
    let y2 = if a.bottom() < b.bottom() {
        a.bottom()
    } else {
        b.bottom()
    };
    if x1 >= x2 || y1 >= y2 {
        None
    } else {
        Some(DamageRect::new(
            x1,
            y1,
            x2.saturating_sub(x1),
            y2.saturating_sub(y1),
        ))
    }
}

#[cfg(test)]
mod content_transform_tests {
    use super::*;
    use bmux_tui::{geometry::Point, grid_fragment::GridTransform};

    fn scene() -> (RetainedCompositor, Uuid) {
        let id = Uuid::from_u128(42);
        let surface = RetainedSurface::with_payload(
            id,
            DamageRect::new(2, 2, 10, 8),
            0,
            0,
            RetainedOpacity::Opaque,
            RetainedSurfacePayload::Content { content_id: id },
        )
        .with_content_rect(DamageRect::new(3, 3, 8, 6))
        .with_content_transform(GridTransform::new(Point::new(3, 3), 500).unwrap());
        let mut compositor = RetainedCompositor::new();
        compositor.replace_surfaces(
            vec![surface],
            DamageRect::new(0, 0, 20, 20),
            DamageCoalescingPolicy::default(),
        );
        (compositor, id)
    }

    #[test]
    fn fractional_content_mapping_preserves_subcell_precision() {
        let (compositor, id) = scene();
        assert_eq!(
            compositor.content_cell_at([3.75, 3.25]),
            Some((id, [1.5, 0.5]))
        );
        assert_eq!(compositor.content_cell_at([2.5, 3.0]), None);
        assert_eq!(compositor.content_cell_at([11.0, 3.0]), None);
        assert_eq!(compositor.content_cell_at([f64::NAN, 3.0]), None);
    }

    #[test]
    fn modal_excludes_background_zoom_even_outside_its_rectangle() {
        let (mut compositor, _) = scene();
        let mut surfaces = compositor
            .ordered_surfaces()
            .into_iter()
            .cloned()
            .collect::<Vec<_>>();
        let mut modal = RetainedSurface::new(
            Uuid::from_u128(44),
            DamageRect::new(15, 15, 2, 2),
            2,
            0,
            true,
            Vec::new(),
        );
        modal.modal = true;
        surfaces.push(modal);
        compositor.replace_surfaces(
            surfaces,
            DamageRect::new(0, 0, 20, 20),
            DamageCoalescingPolicy::default(),
        );
        assert_eq!(compositor.content_cell_at([3.5, 3.5]), None);
    }

    #[test]
    fn transparent_overlay_plan_keeps_original_order_and_provenance() {
        let (mut compositor, id) = scene();
        let mut surfaces = compositor
            .ordered_surfaces()
            .into_iter()
            .cloned()
            .collect::<Vec<_>>();
        let first = RenderOp::text_run(4, 4, "first", bmux_plugin::RenderStyle::new());
        let second = RenderOp::text_run(5, 4, "界", bmux_plugin::RenderStyle::new());
        surfaces.push(
            RetainedSurface::new(
                Uuid::from_u128(46),
                DamageRect::new(3, 3, 8, 6),
                2,
                0,
                false,
                vec![second.clone()],
            )
            .with_revision(Some(9)),
        );
        surfaces.push(RetainedSurface::new(
            Uuid::from_u128(45),
            DamageRect::new(3, 3, 8, 6),
            1,
            0,
            false,
            vec![first.clone()],
        ));
        compositor.replace_surfaces(
            surfaces,
            DamageRect::new(0, 0, 20, 20),
            DamageCoalescingPolicy::default(),
        );
        let plan = compositor.content_paint_plan(id, 8).unwrap();
        assert_eq!(plan.overlays.len(), 2);
        assert_eq!(plan.overlays[0].operation, first);
        assert_eq!(plan.overlays[1].operation, second);
        assert_eq!(plan.overlays[1].revision, Some(9));
        assert_eq!(plan.overlays[1].surface_id, Uuid::from_u128(46));
        assert_eq!(plan.overlays[1].operation_index, 0);
        assert_eq!(plan.clips, vec![DamageRect::new(3, 3, 8, 6)]);
        assert!(compositor.content_paint_plan(id, 1).is_none());
    }

    #[test]
    fn unknown_intersecting_paint_has_no_local_plan() {
        let (mut compositor, id) = scene();
        let mut surfaces = compositor
            .ordered_surfaces()
            .into_iter()
            .cloned()
            .collect::<Vec<_>>();
        surfaces.push(RetainedSurface::with_payload(
            Uuid::from_u128(47),
            DamageRect::new(3, 3, 8, 6),
            1,
            0,
            RetainedOpacity::Transparent,
            RetainedSurfacePayload::Unknown,
        ));
        compositor.replace_surfaces(
            surfaces,
            DamageRect::new(0, 0, 20, 20),
            DamageCoalescingPolicy::default(),
        );
        assert!(compositor.content_paint_plan(id, 8).is_none());
        assert!(compositor.content_paint_plan(id, 0).is_none());
    }

    #[test]
    fn transparent_overlay_rejects_lost_root_paint_provenance() {
        let (mut compositor, id) = scene();
        let mut surfaces = compositor
            .ordered_surfaces()
            .into_iter()
            .cloned()
            .collect::<Vec<_>>();
        surfaces.push(RetainedSurface::new(
            Uuid::from_u128(45),
            DamageRect::new(3, 3, 8, 6),
            1,
            0,
            false,
            vec![RenderOp::text_run(
                5,
                4,
                "hi",
                bmux_plugin::RenderStyle::new(),
            )],
        ));
        compositor.replace_surfaces(
            surfaces,
            DamageRect::new(0, 0, 20, 20),
            DamageCoalescingPolicy::default(),
        );
        assert_eq!(compositor.visible_content_clips(id, 8), None);
    }

    #[test]
    fn content_paint_and_inverse_mapping_obey_same_occlusion() {
        let (mut compositor, id) = scene();
        let mut surfaces = compositor
            .ordered_surfaces()
            .into_iter()
            .cloned()
            .collect::<Vec<_>>();
        surfaces.push(RetainedSurface::new(
            Uuid::from_u128(43),
            DamageRect::new(6, 3, 5, 6),
            1,
            0,
            true,
            Vec::new(),
        ));
        compositor.replace_surfaces(
            surfaces,
            DamageRect::new(0, 0, 20, 20),
            DamageCoalescingPolicy::default(),
        );
        assert_eq!(compositor.content_cell_at([6.25, 3.25]), None);
        assert_eq!(
            compositor.visible_content_clips(id, 4),
            Some(vec![DamageRect::new(3, 3, 3, 6)])
        );
        assert_eq!(compositor.visible_content_clips(id, 0), None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_attach_layout_protocol::{
        AttachFocusTarget, AttachLayer, AttachRect, AttachScene, AttachSurface, AttachSurfaceKind,
        InteractiveRegion,
    };
    use bmux_plugin::surface::{
        PluginSurface, PluginSurfaceId, PluginSurfaceRegion, PluginSurfaceTarget,
    };
    use bmux_plugin::{RenderOp, RenderStyle};

    #[test]
    fn neutral_independent_split_surface_renders_through_retained_compositor() {
        use bmux_plugin::layout::{
            LayoutEdge, LayoutExtent, PluginLayoutRequest, resolve_plugin_layout,
        };

        let owner = "example.presentation";
        let layout_id = bmux_plugin::layout::PluginLayoutId::new(owner, "leading");
        let viewport = DamageRect::new(0, 0, 80, 24);
        let resolution = resolve_plugin_layout(
            ExtensionRect::new(viewport.x, viewport.y, viewport.w, viewport.h),
            (1, 1),
            &[PluginLayoutRequest::split(
                layout_id.clone(),
                0,
                LayoutEdge::Left,
                LayoutExtent::Cells(12),
            )],
        )
        .unwrap();
        let allocations = resolution
            .allocations
            .into_iter()
            .map(|allocation| (allocation.id, allocation.rect))
            .collect::<BTreeMap<_, _>>();
        let surface = PluginSurface::layout(
            PluginSurfaceId::new(owner, "surface", Uuid::from_u128(621)),
            1,
            layout_id,
            vec![RenderOp::text_run(0, 0, "independent", RenderStyle::new())],
        )
        .opaque(true);
        let lowered = retained_surfaces_from_plugin_surfaces(&[surface], &allocations, viewport);

        assert_eq!(lowered.len(), 1);
        assert_eq!(lowered[0].rect, DamageRect::new(0, 0, 12, 24));
        let mut compositor = RetainedCompositor::new();
        let damage =
            compositor.replace_surfaces(lowered, viewport, DamageCoalescingPolicy::default());
        let repaint = compositor.repaint_plan(&damage);
        assert_eq!(repaint.len(), 1);
        assert_eq!(repaint[0].surface_id, Uuid::from_u128(621));
        assert_eq!(repaint[0].damage, vec![DamageRect::new(0, 0, 12, 24)]);
        assert_eq!(resolution.remaining, ExtensionRect::new(12, 0, 68, 24));
    }

    #[test]
    fn overlay_targets_resolve_anchored_and_attached_geometry() {
        use bmux_plugin::surface::PluginSurfaceRegion;
        use bmux_presentation_scene::scene::{
            Align, Anchor, Insets, OverlayArea, OverlayPlacement, Side, Size,
        };
        let owner = "example.overlays";
        let strip_id = bmux_plugin::layout::PluginLayoutId::new(owner, "strip");
        let allocations = BTreeMap::from([(strip_id.clone(), ExtensionRect::new(0, 23, 80, 1))]);
        let remaining = ExtensionRect::new(0, 0, 80, 23);
        let viewport = DamageRect::new(0, 0, 80, 24);
        let overlay = |local: &str, id: u128, placement| {
            PluginSurface::layout(
                PluginSurfaceId::new(owner, local, Uuid::from_u128(id)),
                1,
                strip_id.clone(),
                Vec::new(),
            )
            .opaque(true)
            .target_overlay(placement)
        };
        let strip = PluginSurface::layout(
            PluginSurfaceId::new(owner, "strip", Uuid::from_u128(1)),
            1,
            strip_id.clone(),
            Vec::new(),
        )
        .interactive_region(PluginSurfaceRegion::new(
            "tab:2",
            ExtensionRect::new(70, 0, 6, 1),
        ));
        let surfaces = [
            // Attached before its target in the list: still resolved.
            overlay(
                "menu",
                2,
                OverlayPlacement::Attached {
                    surface: "strip".to_string(),
                    region: "tab:2".to_string(),
                    side: Side::Below,
                    align: Align::Start,
                    size: Size::cells(12, 4),
                    flip: true,
                },
            ),
            strip,
            overlay(
                "toast",
                3,
                OverlayPlacement::Anchored {
                    area: OverlayArea::Remaining,
                    anchor: Anchor::TopRight,
                    size: Size::cells(16, 2),
                    margin: Insets {
                        right: 1,
                        ..Insets::default()
                    },
                },
            ),
            overlay(
                "backdrop",
                4,
                OverlayPlacement::Anchored {
                    area: OverlayArea::Viewport,
                    anchor: Anchor::Center,
                    size: Size {
                        width: bmux_presentation_scene::scene::Length::Fill,
                        height: bmux_presentation_scene::scene::Length::Fill,
                    },
                    margin: Insets::default(),
                },
            ),
            overlay(
                "orphan",
                5,
                OverlayPlacement::Attached {
                    surface: "strip".to_string(),
                    region: "missing".to_string(),
                    side: Side::Below,
                    align: Align::Start,
                    size: Size::cells(4, 4),
                    flip: true,
                },
            ),
        ];
        let rects = resolve_plugin_surface_rects(&surfaces, &allocations, remaining, viewport);
        // The tab is on the bottom row: the menu flips above it and is kept on screen.
        assert_eq!(rects.get(&0), Some(&ExtensionRect::new(68, 19, 12, 4)));
        assert_eq!(rects.get(&1), Some(&ExtensionRect::new(0, 23, 80, 1)));
        assert_eq!(rects.get(&2), Some(&ExtensionRect::new(63, 0, 16, 2)));
        assert_eq!(rects.get(&3), Some(&ExtensionRect::new(0, 0, 80, 24)));
        assert_eq!(rects.get(&4), None, "an unknown region resolves to nothing");
        let lowered = retained_surfaces_from_plugin_surfaces_within(
            &surfaces,
            &allocations,
            remaining,
            viewport,
        );
        assert_eq!(lowered.len(), 4);
    }

    #[test]
    fn plugin_surfaces_lower_through_layout_allocations_and_explicit_geometry() {
        let owner = "example.presentation";
        let layout_id = bmux_plugin::layout::PluginLayoutId::new(owner, "region");
        let layout_rect = ExtensionRect::new(4, 2, 20, 3);
        let allocations = BTreeMap::from([(layout_id.clone(), layout_rect)]);
        let surfaces = [
            PluginSurface {
                links: bmux_plugin::RenderLinks::new(),
                text_cursor: None,
                passive_focus: false,
                items: Vec::new(),
                id: PluginSurfaceId::new(owner, "layout", Uuid::from_u128(501)),
                revision: 1,
                target: PluginSurfaceTarget::Layout(layout_id),
                clip_rect: None,
                metadata: None,
                interactive_regions: Vec::new(),
                accepts_input: false,
                layer: 3,
                z: 4,
                opaque: true,
                modal: false,
                visible: true,
                ops: vec![RenderOp::text_run(0, 0, "layout", RenderStyle::new())],
            },
            PluginSurface {
                links: bmux_plugin::RenderLinks::new(),
                text_cursor: None,
                passive_focus: false,
                items: Vec::new(),
                id: PluginSurfaceId::new(owner, "overlay", Uuid::from_u128(502)),
                revision: 1,
                target: PluginSurfaceTarget::Explicit(ExtensionRect::new(30, 5, 10, 2)),
                clip_rect: None,
                metadata: None,
                interactive_regions: Vec::new(),
                accepts_input: false,
                layer: 5,
                z: 6,
                opaque: false,
                modal: false,
                visible: true,
                ops: vec![RenderOp::text_run(0, 0, "explicit", RenderStyle::new())],
            },
        ];

        let lowered = retained_surfaces_from_plugin_surfaces(
            &surfaces,
            &allocations,
            DamageRect::new(0, 0, 80, 24),
        );

        assert_eq!(lowered.len(), 2);
        assert_eq!(lowered[0].rect, DamageRect::new(4, 2, 20, 3));
        assert_eq!(
            lowered[0].payload,
            RetainedSurfacePayload::RenderOps(vec![RenderOp::text_run(
                4,
                2,
                "layout",
                RenderStyle::new(),
            )])
        );
        assert!(lowered[0].opaque);
        assert_eq!(lowered[1].rect, DamageRect::new(30, 5, 10, 2));
        assert_eq!(
            lowered[1].payload,
            RetainedSurfacePayload::RenderOps(vec![RenderOp::text_run(
                30,
                5,
                "explicit",
                RenderStyle::new(),
            )])
        );
        assert!(!lowered[1].opaque);
    }

    #[test]
    fn semantic_queue_resolves_typed_dispatch_and_drops_removed_targets() {
        let owner = "example.dispatch";
        let endpoint = bmux_plugin::AttachInputEndpoint {
            capability: "example.input".to_owned(),
            interface_id: "example-input".to_owned(),
            operation: "handle".to_owned(),
        };
        let mut compositor = RetainedCompositor::new();
        let surface = PluginSurface::layout(
            PluginSurfaceId::new(owner, "surface", Uuid::from_u128(620)),
            1,
            bmux_plugin::layout::PluginLayoutId::new(owner, "region"),
            Vec::new(),
        )
        .interactive_region(
            PluginSurfaceRegion::new("button", ExtensionRect::new(0, 0, 8, 4))
                .endpoint(endpoint.clone()),
        );
        let allocation = BTreeMap::from([(
            bmux_plugin::layout::PluginLayoutId::new(owner, "region"),
            ExtensionRect::new(2, 2, 8, 4),
        )]);
        compositor.replace_surfaces(
            retained_surfaces_from_plugin_surfaces(
                &[surface],
                &allocation,
                DamageRect::new(0, 0, 80, 24),
            ),
            DamageRect::new(0, 0, 80, 24),
            DamageCoalescingPolicy::default(),
        );
        let pointer = RetainedPointerRouter::default()
            .route_button(&compositor, 3, 3, RetainedPointerButton::Primary, true)
            .unwrap();
        let mut queue = RetainedInputQueue::default();
        assert!(queue.push_pointer(pointer.clone()));
        let dispatch = queue.drain_for_dispatch(&compositor);
        assert_eq!(dispatch.len(), 1);
        assert_eq!(dispatch[0].endpoint, endpoint);

        assert!(queue.push_pointer(pointer));
        compositor.replace_surfaces(
            [] as [RetainedSurface; 0],
            DamageRect::new(0, 0, 80, 24),
            DamageCoalescingPolicy::default(),
        );
        assert_eq!(
            queue.drain_for_dispatch(&compositor),
            [] as [crate::compositor::RetainedInputDispatch; 0]
        );
    }

    #[test]
    fn committed_hit_resolves_typed_endpoint_and_rejects_stale_revision() {
        let owner = "example.endpoint";
        let endpoint = bmux_plugin::AttachInputEndpoint {
            capability: "example.input".to_owned(),
            interface_id: "example-input".to_owned(),
            operation: "handle".to_owned(),
        };
        let mut compositor = RetainedCompositor::new();
        let surface = PluginSurface::layout(
            PluginSurfaceId::new(owner, "surface", Uuid::from_u128(619)),
            1,
            bmux_plugin::layout::PluginLayoutId::new(owner, "region"),
            Vec::new(),
        )
        .interactive_region(
            PluginSurfaceRegion::new("button", ExtensionRect::new(0, 0, 8, 4))
                .endpoint(endpoint.clone()),
        );
        let allocations = BTreeMap::from([(
            bmux_plugin::layout::PluginLayoutId::new(owner, "region"),
            ExtensionRect::new(2, 2, 8, 4),
        )]);
        let lowered = retained_surfaces_from_plugin_surfaces(
            &[surface],
            &allocations,
            DamageRect::new(0, 0, 80, 24),
        );
        compositor.replace_surfaces(
            lowered,
            DamageRect::new(0, 0, 80, 24),
            DamageCoalescingPolicy::default(),
        );
        let mut hit = compositor.hit_test(3, 3).unwrap();
        assert_eq!(compositor.endpoint_for_hit(&hit), Some(&endpoint));
        hit.surface_revision = Some(2);
        assert_eq!(compositor.endpoint_for_hit(&hit), None);
    }

    #[test]
    fn committed_hit_resolves_cursor_role_and_rejects_stale_revision() {
        let owner = "example.cursor";
        let mut compositor = RetainedCompositor::new();
        let surface = PluginSurface {
            links: bmux_plugin::RenderLinks::new(),
            text_cursor: None,
            passive_focus: false,
            items: Vec::new(),
            id: PluginSurfaceId::new(owner, "surface", Uuid::from_u128(618)),
            revision: 1,
            target: PluginSurfaceTarget::Explicit(ExtensionRect::new(2, 2, 8, 4)),
            clip_rect: None,
            metadata: None,
            interactive_regions: vec![PluginSurfaceRegion {
                key: None,
                interaction: None,
                local_id: "link".to_owned(),
                rect: ExtensionRect::new(0, 0, 8, 4),
                focusable: false,
                cursor: bmux_plugin::surface::PluginSurfaceCursor::Pointer,
                endpoint: None,
                focus_on_hover: false,
                states: bmux_plugin::surface::PluginSurfaceRegionStates::default(),
            }],
            accepts_input: true,
            layer: 0,
            z: 0,
            opaque: false,
            modal: false,
            visible: true,
            ops: Vec::new(),
        };
        let lowered = retained_surfaces_from_plugin_surfaces(
            &[surface],
            &BTreeMap::new(),
            DamageRect::new(0, 0, 80, 24),
        );
        compositor.replace_surfaces(
            lowered,
            DamageRect::new(0, 0, 80, 24),
            DamageCoalescingPolicy::default(),
        );
        let mut hit = compositor.hit_test(3, 3).unwrap();
        assert_eq!(
            compositor.cursor_for_hit(&hit),
            Some(bmux_plugin::surface::PluginSurfaceCursor::Pointer)
        );
        hit.surface_revision = Some(2);
        assert_eq!(compositor.cursor_for_hit(&hit), None);
    }

    #[test]
    fn retained_input_queue_is_bounded_without_evicting_committed_events() {
        let target = PluginSurfaceRegionId {
            owner_plugin_id: "owner".to_owned(),
            surface_local_id: "surface".to_owned(),
            region_local_id: "region".to_owned(),
        };
        let focus = RetainedFocusState {
            focused: Some(target),
            suspended: Vec::new(),
        };
        let mut queue = RetainedInputQueue::new(1);
        assert!(queue.push_key(&focus, "first", true));
        assert!(!queue.push_key(&focus, "second", true));
        let drained = queue.drain();
        assert!(matches!(
            drained.as_slice(),
            [RetainedInputEvent::Keyboard(RetainedKeyboardEvent { key, .. })] if key == "first"
        ));
    }

    #[test]
    fn retained_input_queue_accepts_semantic_pointer_and_focused_keyboard_events() {
        let owner = "example.queue";
        let mut compositor = RetainedCompositor::new();
        let surface = PluginSurface {
            links: bmux_plugin::RenderLinks::new(),
            text_cursor: None,
            passive_focus: false,
            items: Vec::new(),
            id: PluginSurfaceId::new(owner, "surface", Uuid::from_u128(617)),
            revision: 1,
            target: PluginSurfaceTarget::Explicit(ExtensionRect::new(2, 2, 8, 4)),
            clip_rect: None,
            metadata: None,
            interactive_regions: vec![PluginSurfaceRegion {
                key: None,
                interaction: None,
                local_id: "field".to_owned(),
                rect: ExtensionRect::new(0, 0, 8, 4),
                focusable: true,
                cursor: bmux_plugin::surface::PluginSurfaceCursor::Text,
                endpoint: None,
                focus_on_hover: false,
                states: bmux_plugin::surface::PluginSurfaceRegionStates::default(),
            }],
            accepts_input: true,
            layer: 0,
            z: 0,
            opaque: false,
            modal: false,
            visible: true,
            ops: Vec::new(),
        };
        let lowered = retained_surfaces_from_plugin_surfaces(
            &[surface],
            &BTreeMap::new(),
            DamageRect::new(0, 0, 80, 24),
        );
        compositor.replace_surfaces(
            lowered,
            DamageRect::new(0, 0, 80, 24),
            DamageCoalescingPolicy::default(),
        );
        let hit = compositor.hit_test(3, 3).unwrap();
        let mut focus = RetainedFocusState::default();
        assert!(focus.focus_hit(&compositor, &hit));
        let pointer = RetainedPointerRouter::default()
            .route_button(&compositor, 3, 3, RetainedPointerButton::Primary, true)
            .unwrap();
        let mut queue = RetainedInputQueue::default();
        assert!(queue.push_pointer(pointer));
        assert!(queue.push_key(&focus, "enter", true));

        assert!(matches!(queue.drain().as_slice(), [
            RetainedInputEvent::Pointer(_),
            RetainedInputEvent::Keyboard(RetainedKeyboardEvent { key, pressed: true, .. })
        ] if key == "enter"));
        assert_eq!(
            queue.drain(),
            [] as [crate::compositor::RetainedInputEvent; 0]
        );
    }

    #[test]
    fn stale_hit_and_capture_cannot_cross_surface_revision() {
        let mut compositor = RetainedCompositor::new();
        let viewport = DamageRect::new(0, 0, 80, 24);
        let make_surface = |revision| {
            RetainedSurface::builder(Uuid::from_u128(616), DamageRect::new(2, 2, 8, 4))
                .revision(revision)
                .interactive_region(DamageRect::new(2, 2, 8, 4))
                .build()
        };
        compositor.replace_surfaces(
            [make_surface(1)],
            viewport,
            DamageCoalescingPolicy::default(),
        );
        let stale = compositor.hit_test(3, 3).unwrap();
        let mut router = RetainedPointerRouter::default();
        router.capture(stale.clone());

        compositor.replace_surfaces(
            [make_surface(2)],
            viewport,
            DamageCoalescingPolicy::default(),
        );
        assert!(
            router
                .route_drag(&compositor, 20, 10, RetainedPointerButton::Primary)
                .is_none()
        );
        let _ = router.reconcile(&compositor);
        assert!(router.captured().is_none());
        assert_ne!(
            compositor.hit_test(3, 3).unwrap().surface_revision,
            stale.surface_revision
        );
    }

    #[test]
    fn a_control_gives_the_keyboard_to_the_panel_it_is_on() {
        let region = |local_id: &str, x: u16, width: u16, focusable: bool| PluginSurfaceRegion {
            key: None,
            interaction: None,
            local_id: local_id.to_owned(),
            rect: ExtensionRect::new(x, 0, width, 4),
            focusable,
            cursor: bmux_plugin::surface::PluginSurfaceCursor::Pointer,
            endpoint: None,
            focus_on_hover: false,
            states: bmux_plugin::surface::PluginSurfaceRegionStates::default(),
        };
        let surface = PluginSurface {
            links: bmux_plugin::RenderLinks::new(),
            text_cursor: None,
            items: Vec::new(),
            id: PluginSurfaceId::new("example.focus", "surface", Uuid::from_u128(616)),
            revision: 1,
            target: PluginSurfaceTarget::Explicit(ExtensionRect::new(2, 2, 12, 4)),
            clip_rect: None,
            metadata: None,
            interactive_regions: vec![
                region("panel", 0, 8, true),
                region("button", 2, 2, false),
                region("field", 4, 2, true),
                region("alone", 9, 2, false),
            ],
            accepts_input: true,
            layer: 0,
            z: 0,
            opaque: false,
            modal: false,
            passive_focus: false,
            visible: true,
            ops: Vec::new(),
        };
        let viewport = DamageRect::new(0, 0, 80, 24);
        let mut compositor = RetainedCompositor::new();
        compositor.replace_surfaces(
            retained_surfaces_from_plugin_surfaces(&[surface], &BTreeMap::new(), viewport),
            viewport,
            DamageCoalescingPolicy::default(),
        );
        let mut focus = RetainedFocusState::default();
        let mut click = |x| {
            focus.focus_hit(&compositor, &compositor.hit_test(x, 3).unwrap());
            focus.focused().map(|id| id.region_local_id.clone())
        };
        assert_eq!(click(11), None, "nothing around it takes keys");
        assert_eq!(click(4).as_deref(), Some("panel"));
        assert_eq!(click(6).as_deref(), Some("field"));
        assert_eq!(
            click(4).as_deref(),
            Some("field"),
            "a control leaves it there"
        );
    }

    #[test]
    fn retained_focus_accepts_only_focusable_semantic_regions_and_cleans_up() {
        let owner = "example.focus";
        let mut compositor = RetainedCompositor::new();
        let surface = PluginSurface {
            links: bmux_plugin::RenderLinks::new(),
            text_cursor: None,
            passive_focus: false,
            items: Vec::new(),
            id: PluginSurfaceId::new(owner, "surface", Uuid::from_u128(615)),
            revision: 1,
            target: PluginSurfaceTarget::Explicit(ExtensionRect::new(2, 2, 8, 4)),
            clip_rect: None,
            metadata: None,
            interactive_regions: vec![PluginSurfaceRegion {
                key: None,
                interaction: None,
                local_id: "field".to_owned(),
                rect: ExtensionRect::new(0, 0, 8, 4),
                focusable: true,
                cursor: bmux_plugin::surface::PluginSurfaceCursor::Text,
                endpoint: None,
                focus_on_hover: false,
                states: bmux_plugin::surface::PluginSurfaceRegionStates::default(),
            }],
            accepts_input: true,
            layer: 0,
            z: 0,
            opaque: false,
            modal: false,
            visible: true,
            ops: Vec::new(),
        };
        let lowered = retained_surfaces_from_plugin_surfaces(
            &[surface],
            &BTreeMap::new(),
            DamageRect::new(0, 0, 80, 24),
        );
        compositor.replace_surfaces(
            lowered,
            DamageRect::new(0, 0, 80, 24),
            DamageCoalescingPolicy::default(),
        );
        let hit = compositor.hit_test(3, 3).unwrap();
        let mut focus = RetainedFocusState::default();
        assert!(focus.focus_hit(&compositor, &hit));
        assert_eq!(focus.focused().unwrap().region_local_id, "field");
        assert_eq!(
            compositor.surfaces()[&Uuid::from_u128(615)].interactive_regions[0].cursor,
            bmux_plugin::surface::PluginSurfaceCursor::Text
        );

        compositor.replace_surfaces(
            [] as [RetainedSurface; 0],
            DamageRect::new(0, 0, 80, 24),
            DamageCoalescingPolicy::default(),
        );
        assert!(focus.reconcile(&compositor));
        assert!(focus.focused().is_none());
    }

    #[test]
    fn pointer_capture_continues_drag_routing_and_cleans_up_removed_target() {
        let mut compositor = RetainedCompositor::new();
        let viewport = DamageRect::new(0, 0, 80, 24);
        compositor.replace_surfaces(
            [
                RetainedSurface::builder(Uuid::from_u128(614), DamageRect::new(2, 2, 8, 4))
                    .interactive_region(DamageRect::new(2, 2, 8, 4))
                    .build(),
            ],
            viewport,
            DamageCoalescingPolicy::default(),
        );
        let mut router = RetainedPointerRouter::default();
        let hit = compositor.hit_test(4, 3).unwrap();
        router.capture(hit);

        let dragged = router
            .route_drag(&compositor, 40, 20, RetainedPointerButton::Primary)
            .unwrap();
        assert_eq!(dragged.hit.surface_id, Uuid::from_u128(614));
        let released = router
            .route_button(&compositor, 40, 20, RetainedPointerButton::Primary, false)
            .expect("release routes to captured gesture owner");
        assert_eq!(released.hit.surface_id, Uuid::from_u128(614));
        assert_eq!(released.hit.absolute_x, 40);
        assert_eq!(dragged.hit.absolute_x, 40);
        assert_eq!(dragged.hit.surface_x, 38);
        assert!(router.release_capture().is_some());
        assert!(
            router
                .route_drag(&compositor, 40, 20, RetainedPointerButton::Primary)
                .is_none()
        );

        router.capture(compositor.hit_test(4, 3).unwrap());
        router.preserve_capture_across_revisions(true);
        compositor.replace_surfaces(
            [
                RetainedSurface::builder(Uuid::from_u128(614), DamageRect::new(2, 2, 8, 4))
                    .revision(2)
                    .interactive_region(DamageRect::new(2, 2, 8, 4))
                    .build(),
            ],
            viewport,
            DamageCoalescingPolicy::default(),
        );
        let dragged = router
            .route_drag(&compositor, 30, 10, RetainedPointerButton::Primary)
            .expect("stable region capture survives surface revision");
        assert_eq!(dragged.hit.surface_revision, Some(2));

        router.capture(compositor.hit_test(4, 3).unwrap());
        compositor.replace_surfaces(
            [] as [RetainedSurface; 0],
            viewport,
            DamageCoalescingPolicy::default(),
        );
        assert_eq!(
            router.reconcile(&compositor),
            [] as [crate::compositor::RetainedPointerEvent; 0]
        );
        assert!(router.captured().is_none());
    }

    #[test]
    fn terminal_mouse_normalization_routes_into_semantic_pointer_phases() {
        use bmux_terminal::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

        let mut compositor = RetainedCompositor::new();
        compositor.replace_surfaces(
            [
                RetainedSurface::builder(Uuid::from_u128(624), DamageRect::new(2, 2, 8, 4))
                    .interactive_region(DamageRect::new(2, 2, 8, 4))
                    .build(),
            ],
            DamageRect::new(0, 0, 80, 24),
            DamageCoalescingPolicy::default(),
        );
        let mut router = RetainedPointerRouter::default();
        let event = |kind| MouseEvent {
            kind,
            column: 3,
            row: 3,
            modifiers: KeyModifiers::NONE,
        };
        assert_eq!(
            router.route_terminal_mouse(&compositor, event(MouseEventKind::Moved))[0].phase,
            RetainedPointerPhase::Enter
        );
        assert_eq!(
            router
                .route_terminal_mouse(&compositor, event(MouseEventKind::Down(MouseButton::Left)))
                [0]
            .phase,
            RetainedPointerPhase::Down
        );
        assert_eq!(
            router.route_terminal_mouse(&compositor, event(MouseEventKind::ScrollDown))[0]
                .wheel_delta,
            -1
        );
    }

    #[test]
    fn generic_surface_routes_complete_pointer_workflow_and_cleanup() {
        let owner = "example.interactive";
        let endpoint = bmux_plugin::AttachInputEndpoint {
            capability: "example.input".to_owned(),
            interface_id: "example-input".to_owned(),
            operation: "handle".to_owned(),
        };
        let surface = PluginSurface::layout(
            PluginSurfaceId::new(owner, "surface", Uuid::from_u128(625)),
            1,
            bmux_plugin::layout::PluginLayoutId::new(owner, "region"),
            Vec::new(),
        )
        .interactive_region(
            PluginSurfaceRegion::new("item", ExtensionRect::new(0, 0, 12, 6))
                .endpoint(endpoint.clone()),
        );
        let allocations = BTreeMap::from([(
            bmux_plugin::layout::PluginLayoutId::new(owner, "region"),
            ExtensionRect::new(2, 2, 12, 6),
        )]);
        let viewport = DamageRect::new(0, 0, 80, 24);
        let mut compositor = RetainedCompositor::new();
        compositor.replace_surfaces(
            retained_surfaces_from_plugin_surfaces(&[surface], &allocations, viewport),
            viewport,
            DamageCoalescingPolicy::default(),
        );
        let mut router = RetainedPointerRouter::default();

        let hover = router.route_move(&compositor, 4, 3);
        assert_eq!(hover.len(), 1);
        assert_eq!(hover[0].phase, RetainedPointerPhase::Enter);
        assert_eq!((hover[0].hit.surface_x, hover[0].hit.surface_y), (2, 1));

        let click = router
            .route_button(&compositor, 4, 3, RetainedPointerButton::Primary, true)
            .expect("click");
        assert_eq!(click.phase, RetainedPointerPhase::Down);
        router.capture(click.hit.clone());

        let wheel = router.route_wheel(&compositor, 4, 3, -1).expect("wheel");
        assert_eq!(wheel.phase, RetainedPointerPhase::Wheel);
        assert_eq!(wheel.wheel_delta, -1);

        let drag = router
            .route_drag(&compositor, 40, 20, RetainedPointerButton::Primary)
            .expect("captured drag");
        assert_eq!(drag.phase, RetainedPointerPhase::Drag);
        assert_eq!((drag.hit.absolute_x, drag.hit.absolute_y), (40, 20));

        let mut queue = RetainedInputQueue::default();
        assert!(queue.push_pointer(click));
        assert!(queue.push_pointer(wheel));
        assert!(queue.push_pointer(drag));
        assert!(
            queue
                .drain_for_dispatch(&compositor)
                .into_iter()
                .all(|dispatch| dispatch.endpoint == endpoint)
        );

        compositor.replace_surfaces(
            [] as [RetainedSurface; 0],
            viewport,
            DamageCoalescingPolicy::default(),
        );
        let cleanup = router.reconcile(&compositor);
        assert_eq!(cleanup.len(), 1);
        assert_eq!(cleanup[0].phase, RetainedPointerPhase::Leave);
        assert!(router.hovered().is_none());
        assert!(router.captured().is_none());
    }

    #[test]
    fn modal_surface_blocks_input_fallthrough_inside_its_scope() {
        let viewport = DamageRect::new(0, 0, 80, 24);
        let mut compositor = RetainedCompositor::new();
        compositor.replace_surfaces(
            [
                RetainedSurface::builder(Uuid::from_u128(622), DamageRect::new(0, 0, 20, 10))
                    .layer(0)
                    .interactive_region(DamageRect::new(0, 0, 20, 10))
                    .build(),
                RetainedSurface::builder(Uuid::from_u128(623), DamageRect::new(2, 2, 10, 5))
                    .layer(10)
                    .modal(true)
                    .build(),
            ],
            viewport,
            DamageCoalescingPolicy::default(),
        );

        assert_eq!(compositor.hit_test(3, 3), None);
        assert_eq!(
            compositor.hit_test(15, 3).unwrap().surface_id,
            Uuid::from_u128(622)
        );
    }

    #[test]
    #[ignore = "manual performance baseline; run with --release --ignored --nocapture"]
    fn pointer_move_routing_benchmark() {
        use std::hint::black_box;
        use std::time::Instant;

        const ITEM_COUNT: usize = 200;
        const ITERATIONS: u32 = 100_000;
        let viewport = DamageRect::new(0, 0, 80, 240);
        let retained = (0..ITEM_COUNT)
            .map(|index| {
                let y = u16::try_from(index).unwrap();
                RetainedSurface::builder(
                    Uuid::from_u128(u128::try_from(index + 1).unwrap()),
                    DamageRect::new(0, y, 40, 1),
                )
                .interactive_region(DamageRect::new(0, y, 40, 1))
                .build()
            })
            .collect::<Vec<_>>();
        let mut compositor = RetainedCompositor::new();
        let _ = compositor.replace_surfaces(retained, viewport, DamageCoalescingPolicy::default());
        let mut router = RetainedPointerRouter::default();
        let started = Instant::now();
        for iteration in 0..ITERATIONS {
            let row = u16::try_from(iteration as usize % ITEM_COUNT).unwrap();
            black_box(router.route_move(&compositor, 4, row));
        }
        let average_ns = started.elapsed().as_nanos() / u128::from(ITERATIONS);
        println!(
            "pointer regions={ITEM_COUNT} iterations={ITERATIONS} move_average_ns={average_ns}"
        );
    }

    #[test]
    fn pointer_router_routes_button_wheel_and_drag_phases() {
        let mut compositor = RetainedCompositor::new();
        compositor.replace_surfaces(
            [
                RetainedSurface::builder(Uuid::from_u128(613), DamageRect::new(2, 2, 8, 4))
                    .interactive_region(DamageRect::new(2, 2, 8, 4))
                    .build(),
            ],
            DamageRect::new(0, 0, 80, 24),
            DamageCoalescingPolicy::default(),
        );
        let router = RetainedPointerRouter::default();

        let down = router
            .route_button(&compositor, 4, 3, RetainedPointerButton::Primary, true)
            .unwrap();
        assert_eq!(down.phase, RetainedPointerPhase::Down);
        assert_eq!(down.button, Some(RetainedPointerButton::Primary));
        assert_eq!(
            router
                .route_button(&compositor, 4, 3, RetainedPointerButton::Primary, false)
                .unwrap()
                .phase,
            RetainedPointerPhase::Up
        );
        let wheel = router.route_wheel(&compositor, 4, 3, -3).unwrap();
        assert_eq!(wheel.phase, RetainedPointerPhase::Wheel);
        assert_eq!(wheel.wheel_delta, -3);
        assert_eq!(
            router
                .route_drag(&compositor, 4, 3, RetainedPointerButton::Primary)
                .unwrap()
                .phase,
            RetainedPointerPhase::Drag
        );
        assert!(router.route_wheel(&compositor, 40, 20, 1).is_none());
    }

    /// Up and left both show what comes earlier.
    #[test]
    fn a_surface_takes_a_sideways_wheel_as_one_up_or_down() {
        use bmux_terminal::event::{KeyModifiers, MouseEvent, MouseEventKind};
        let mut compositor = RetainedCompositor::new();
        compositor.replace_surfaces(
            [
                RetainedSurface::builder(Uuid::from_u128(614), DamageRect::new(2, 2, 8, 4))
                    .interactive_region(DamageRect::new(2, 2, 8, 4))
                    .build(),
            ],
            DamageRect::new(0, 0, 80, 24),
            DamageCoalescingPolicy::default(),
        );
        let mut router = RetainedPointerRouter::default();
        for (kind, delta) in [
            (MouseEventKind::ScrollUp, 1),
            (MouseEventKind::ScrollLeft, 1),
            (MouseEventKind::ScrollDown, -1),
            (MouseEventKind::ScrollRight, -1),
        ] {
            let event = MouseEvent {
                kind,
                column: 4,
                row: 3,
                modifiers: KeyModifiers::NONE,
            };
            let events = router.route_terminal_mouse(&compositor, event);
            assert_eq!(events.len(), 1, "{kind:?}");
            assert_eq!(events[0].wheel_delta, delta, "{kind:?}");
        }
    }

    #[test]
    fn pointer_router_replaces_hover_across_surface_revision() {
        let viewport = DamageRect::new(0, 0, 80, 24);
        let surface = |revision| {
            RetainedSurface::builder(Uuid::from_u128(625), DamageRect::new(2, 2, 8, 4))
                .revision(revision)
                .interactive_region(DamageRect::new(2, 2, 8, 4))
                .build()
        };
        let mut compositor = RetainedCompositor::new();
        compositor.replace_surfaces([surface(1)], viewport, DamageCoalescingPolicy::default());
        let mut router = RetainedPointerRouter::default();
        assert_eq!(
            router.route_move(&compositor, 3, 3)[0].phase,
            RetainedPointerPhase::Enter
        );

        compositor.replace_surfaces([surface(2)], viewport, DamageCoalescingPolicy::default());
        let events = router.route_move(&compositor, 3, 3);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].phase, RetainedPointerPhase::Leave);
        assert_eq!(events[0].hit.surface_revision, Some(1));
        assert_eq!(events[1].phase, RetainedPointerPhase::Enter);
        assert_eq!(events[1].hit.surface_revision, Some(2));
    }

    #[test]
    fn pointer_router_emits_enter_move_leave_and_cleans_up_removed_target() {
        let mut compositor = RetainedCompositor::new();
        let viewport = DamageRect::new(0, 0, 80, 24);
        compositor.replace_surfaces(
            [
                RetainedSurface::builder(Uuid::from_u128(610), DamageRect::new(5, 3, 10, 5))
                    .interactive_region(DamageRect::new(5, 3, 10, 5))
                    .build(),
            ],
            viewport,
            DamageCoalescingPolicy::default(),
        );
        let mut router = RetainedPointerRouter::default();

        let entered = router.route_move(&compositor, 7, 4);
        assert_eq!(entered.len(), 1);
        assert_eq!(entered[0].phase, RetainedPointerPhase::Enter);
        let moved = router.route_move(&compositor, 8, 4);
        assert_eq!(moved.len(), 1);
        assert_eq!(moved[0].phase, RetainedPointerPhase::Move);
        let left = router.route_move(&compositor, 30, 20);
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].phase, RetainedPointerPhase::Leave);

        let _ = router.route_move(&compositor, 7, 4);
        compositor.replace_surfaces(
            [] as [RetainedSurface; 0],
            viewport,
            DamageCoalescingPolicy::default(),
        );
        assert_eq!(
            router.reconcile(&compositor)[0].phase,
            RetainedPointerPhase::Leave
        );
        assert!(router.hovered().is_none());
    }

    #[test]
    fn pointer_router_orders_leave_before_enter_between_targets() {
        let mut compositor = RetainedCompositor::new();
        compositor.replace_surfaces(
            [
                RetainedSurface::builder(Uuid::from_u128(611), DamageRect::new(0, 0, 4, 2))
                    .interactive_region(DamageRect::new(0, 0, 4, 2))
                    .build(),
                RetainedSurface::builder(Uuid::from_u128(612), DamageRect::new(5, 0, 4, 2))
                    .interactive_region(DamageRect::new(5, 0, 4, 2))
                    .build(),
            ],
            DamageRect::new(0, 0, 80, 24),
            DamageCoalescingPolicy::default(),
        );
        let mut router = RetainedPointerRouter::default();
        let _ = router.route_move(&compositor, 1, 1);
        let events = router.route_move(&compositor, 6, 1);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].phase, RetainedPointerPhase::Leave);
        assert_eq!(events[1].phase, RetainedPointerPhase::Enter);
    }

    #[test]
    fn retained_hit_test_prefers_topmost_region_and_returns_local_coordinates() {
        let mut compositor = RetainedCompositor::new();
        let viewport = DamageRect::new(0, 0, 80, 24);
        compositor.replace_surfaces(
            [
                RetainedSurface::builder(Uuid::from_u128(600), DamageRect::new(5, 3, 10, 5))
                    .layer(1)
                    .z(0)
                    .interactive_region(DamageRect::new(5, 3, 10, 5))
                    .build(),
                RetainedSurface::builder(Uuid::from_u128(601), DamageRect::new(8, 4, 10, 5))
                    .layer(2)
                    .z(0)
                    .interactive_regions(vec![
                        DamageRect::new(8, 4, 6, 3),
                        DamageRect::new(10, 5, 2, 1),
                    ])
                    .build(),
            ],
            viewport,
            DamageCoalescingPolicy::default(),
        );

        assert_eq!(
            compositor.hit_test(10, 5),
            Some(RetainedSurfaceHit {
                surface_id: Uuid::from_u128(601),
                surface_revision: None,
                region_index: 1,
                region_id: None,
                absolute_x: 10,
                absolute_y: 5,
                surface_x: 2,
                surface_y: 1,
            })
        );
        assert_eq!(
            compositor.hit_test(6, 4).unwrap().surface_id,
            Uuid::from_u128(600)
        );
        assert_eq!(compositor.hit_test(30, 20), None);
    }

    #[test]
    fn modal_padding_blocks_input_and_opaque_coverage_hides_source_cursor() {
        let source = Uuid::from_u128(1);
        let overlay = Uuid::from_u128(2);
        let base = RetainedSurface::new(
            source,
            DamageRect::new(0, 0, 80, 24),
            0,
            0,
            true,
            Vec::new(),
        );
        let popup = RetainedSurface::builder(overlay, DamageRect::new(2, 2, 8, 4))
            .layer(100)
            .opaque()
            .modal(true)
            .build();
        let mut compositor = RetainedCompositor::new();
        compositor.replace_surfaces(
            [base.clone(), popup],
            DamageRect::new(0, 0, 80, 24),
            DamageCoalescingPolicy::default(),
        );
        assert!(compositor.blocks_background_input(3, 3));
        assert!(compositor.hit_test(3, 3).is_none());
        assert!(!compositor.point_visible_from(source, 3, 3));
        assert!(compositor.point_visible_from(source, 20, 3));
        compositor.replace_surfaces(
            [base],
            DamageRect::new(0, 0, 80, 24),
            DamageCoalescingPolicy::default(),
        );
        assert!(!compositor.blocks_background_input(3, 3));
        assert!(compositor.point_visible_from(source, 3, 3));
    }

    #[test]
    fn content_occluders_include_clipped_plugin_surfaces_not_underlays() {
        let source = RetainedSurface::with_payload(
            Uuid::from_u128(1),
            DamageRect::new(0, 0, 80, 24),
            10,
            0,
            RetainedOpacity::Opaque,
            RetainedSurfacePayload::Content {
                content_id: Uuid::from_u128(1),
            },
        );
        let overlay = RetainedSurface::builder(Uuid::from_u128(2), DamageRect::new(2, 2, 8, 4))
            .layer(100)
            .opaque()
            .build();
        let underlay = RetainedSurface::builder(Uuid::from_u128(3), DamageRect::new(0, 0, 80, 24))
            .opaque()
            .build();
        let mut compositor = RetainedCompositor::new();
        compositor.replace_surfaces(
            [source, overlay, underlay],
            DamageRect::new(0, 0, 80, 24),
            DamageCoalescingPolicy::default(),
        );
        assert_eq!(
            compositor.content_occluders(),
            vec![DamageRect::new(2, 2, 8, 4)]
        );
    }

    #[test]
    fn content_is_covered_only_by_surfaces_painted_over_it() {
        let pane = RetainedSurface::with_payload(
            Uuid::from_u128(1),
            DamageRect::new(0, 0, 80, 23),
            10,
            0,
            RetainedOpacity::Opaque,
            RetainedSurfacePayload::Content {
                content_id: Uuid::from_u128(1),
            },
        )
        .with_content_rect(DamageRect::new(1, 1, 78, 21));
        let compositor = |others: Vec<RetainedSurface>| {
            let mut compositor = RetainedCompositor::new();
            compositor.replace_surfaces(
                std::iter::once(pane.clone()).chain(others),
                DamageRect::new(0, 0, 80, 24),
                DamageCoalescingPolicy::default(),
            );
            compositor
        };
        assert!(!compositor(Vec::new()).covers_content());
        // A status line below the pane, and a surface on its border only.
        let status = RetainedSurface::builder(Uuid::from_u128(2), DamageRect::new(0, 23, 80, 1))
            .layer(100)
            .build();
        let border = RetainedSurface::builder(Uuid::from_u128(3), DamageRect::new(0, 0, 80, 1))
            .layer(100)
            .build();
        assert!(!compositor(vec![status.clone(), border]).covers_content());
        // A see-through popup over the content still covers it; one beneath it does not.
        let popup = RetainedSurface::builder(Uuid::from_u128(4), DamageRect::new(20, 5, 30, 8))
            .layer(100)
            .build();
        assert!(compositor(vec![status, popup]).covers_content());
        let underlay =
            RetainedSurface::builder(Uuid::from_u128(5), DamageRect::new(0, 0, 80, 24)).build();
        assert!(!compositor(vec![underlay]).covers_content());
    }

    #[test]
    fn covers_rect_isolates_uncovered_panes() {
        let left_content = DamageRect::new(1, 1, 38, 21);
        let right_content = DamageRect::new(41, 1, 38, 21);
        let left_pane = RetainedSurface::with_payload(
            Uuid::from_u128(1),
            DamageRect::new(0, 0, 40, 23),
            10,
            0,
            RetainedOpacity::Opaque,
            RetainedSurfacePayload::Content {
                content_id: Uuid::from_u128(1),
            },
        )
        .with_content_rect(left_content);
        let right_pane = RetainedSurface::with_payload(
            Uuid::from_u128(2),
            DamageRect::new(40, 0, 40, 23),
            10,
            0,
            RetainedOpacity::Opaque,
            RetainedSurfacePayload::Content {
                content_id: Uuid::from_u128(2),
            },
        )
        .with_content_rect(right_content);
        let popup_left = RetainedSurface::builder(Uuid::from_u128(3), DamageRect::new(5, 4, 20, 8))
            .layer(100)
            .build();
        let status = RetainedSurface::builder(Uuid::from_u128(4), DamageRect::new(0, 23, 80, 1))
            .layer(100)
            .build();
        let mut compositor = RetainedCompositor::new();
        compositor.replace_surfaces(
            vec![left_pane, right_pane, popup_left, status],
            DamageRect::new(0, 0, 80, 24),
            DamageCoalescingPolicy::default(),
        );
        assert!(compositor.covers_content());
        assert_eq!(
            compositor.content_covering_rects(),
            vec![DamageRect::new(5, 4, 20, 8)]
        );
        assert!(compositor.covers_rect(left_content));
        assert!(!compositor.covers_rect(right_content));
    }

    #[test]
    fn nested_modal_focus_transfers_and_restores_only_present_targets() {
        fn surface(id: u128, layer: i16) -> RetainedSurface {
            let mut surface =
                RetainedSurface::builder(Uuid::from_u128(id), DamageRect::new(0, 0, 10, 5))
                    .layer(layer)
                    .modal(layer > 0)
                    .build();
            surface.interactive_regions.push(RetainedInteractiveRegion {
                key: None,
                id: Some(PluginSurfaceRegionId {
                    owner_plugin_id: format!("owner-{id}"),
                    surface_local_id: "control".into(),
                    region_local_id: "field".into(),
                }),
                rect: surface.rect,
                focusable: true,
                cursor: bmux_plugin::surface::PluginSurfaceCursor::Default,
                endpoint: Some(bmux_plugin::AttachInputEndpoint {
                    capability: format!("input-{id}"),
                    interface_id: "input/v1".into(),
                    operation: "event".into(),
                }),
                focus_on_hover: false,
                paints_states: false,
                delivers_hover: true,
            });
            surface
        }
        let base = surface(1, 0);
        let parent = surface(2, 10);
        let child = surface(3, 20);
        let base_id = base.interactive_regions[0].id.clone();
        let parent_id = parent.interactive_regions[0].id.clone();
        let child_id = child.interactive_regions[0].id.clone();
        let mut compositor = RetainedCompositor::new();
        let mut focus = RetainedFocusState {
            focused: base_id.clone(),
            suspended: Vec::new(),
        };
        let viewport = DamageRect::new(0, 0, 80, 24);
        compositor.replace_surfaces(
            [base.clone(), parent.clone()],
            viewport,
            DamageCoalescingPolicy::default(),
        );
        assert!(!focus.reconcile(&compositor));
        assert_eq!(focus.focused, parent_id);
        compositor.replace_surfaces(
            [base.clone(), parent.clone(), child],
            viewport,
            DamageCoalescingPolicy::default(),
        );
        assert!(!focus.reconcile(&compositor));
        assert_eq!(focus.focused, child_id);
        compositor.replace_surfaces(
            [base.clone(), parent],
            viewport,
            DamageCoalescingPolicy::default(),
        );
        assert!(focus.reconcile(&compositor));
        assert_eq!(focus.focused, parent_id);
        compositor.replace_surfaces([base], viewport, DamageCoalescingPolicy::default());
        assert!(focus.reconcile(&compositor));
        assert_eq!(focus.focused, base_id);
        compositor.replace_surfaces(
            [] as [RetainedSurface; 0],
            viewport,
            DamageCoalescingPolicy::default(),
        );
        focus.reconcile(&compositor);
        assert!(focus.focused().is_none());
    }

    #[test]
    fn unrelated_modal_suspends_focus_without_destroying_it() {
        let target = PluginSurfaceRegionId {
            owner_plugin_id: "owner".into(),
            surface_local_id: "control".into(),
            region_local_id: "field".into(),
        };
        let endpoint = bmux_plugin::AttachInputEndpoint {
            capability: "input".into(),
            interface_id: "input/v1".into(),
            operation: "event".into(),
        };
        let mut source =
            RetainedSurface::builder(Uuid::from_u128(1), DamageRect::new(0, 0, 8, 4)).build();
        source.interactive_regions.push(RetainedInteractiveRegion {
            key: None,
            id: Some(target.clone()),
            rect: source.rect,
            focusable: true,
            cursor: bmux_plugin::surface::PluginSurfaceCursor::Default,
            endpoint: Some(endpoint),
            focus_on_hover: false,
            paints_states: false,
            delivers_hover: true,
        });
        let overlay = RetainedSurface::builder(Uuid::from_u128(2), DamageRect::new(0, 0, 80, 24))
            .layer(100)
            .modal(true)
            .build();
        let mut compositor = RetainedCompositor::new();
        compositor.replace_surfaces(
            [source.clone(), overlay],
            DamageRect::new(0, 0, 80, 24),
            DamageCoalescingPolicy::default(),
        );
        let mut focus = RetainedFocusState {
            focused: Some(target.clone()),
            suspended: Vec::new(),
        };
        assert!(!focus.reconcile(&compositor));
        assert!(focus.focused().is_none());
        assert!(!compositor.focus_allowed(&target));
        compositor.replace_surfaces(
            [source],
            DamageRect::new(0, 0, 80, 24),
            DamageCoalescingPolicy::default(),
        );
        assert!(compositor.focus_allowed(&target));
        assert!(!focus.reconcile(&compositor));
        assert_eq!(focus.focused(), Some(&target));
    }

    #[test]
    fn retained_hit_test_respects_surface_clip() {
        let mut compositor = RetainedCompositor::new();
        compositor.replace_surfaces(
            [
                RetainedSurface::builder(Uuid::from_u128(602), DamageRect::new(5, 3, 10, 5))
                    .clip_rect(DamageRect::new(7, 4, 2, 2))
                    .interactive_region(DamageRect::new(5, 3, 10, 5))
                    .build(),
            ],
            DamageRect::new(0, 0, 80, 24),
            DamageCoalescingPolicy::default(),
        );

        assert!(compositor.hit_test(7, 4).is_some());
        assert_eq!(compositor.hit_test(6, 4), None);
    }

    #[test]
    fn plugin_surface_lowering_clips_and_gates_local_input_regions() {
        let owner = "example.presentation";
        let surface = PluginSurface {
            links: bmux_plugin::RenderLinks::new(),
            text_cursor: None,
            passive_focus: false,
            items: Vec::new(),
            id: PluginSurfaceId::new(owner, "interactive", Uuid::from_u128(506)),
            revision: 1,
            target: PluginSurfaceTarget::Explicit(ExtensionRect::new(10, 4, 8, 4)),
            clip_rect: Some(ExtensionRect::new(2, 1, 4, 2)),
            metadata: None,
            interactive_regions: vec![
                bmux_plugin::surface::PluginSurfaceRegion {
                    key: None,
                    interaction: None,
                    local_id: "whole".to_owned(),
                    rect: ExtensionRect::new(0, 0, 8, 4),
                    focusable: false,
                    cursor: bmux_plugin::surface::PluginSurfaceCursor::Default,
                    endpoint: None,
                    focus_on_hover: false,
                    states: bmux_plugin::surface::PluginSurfaceRegionStates::default(),
                },
                bmux_plugin::surface::PluginSurfaceRegion {
                    key: None,
                    interaction: None,
                    local_id: "inner".to_owned(),
                    rect: ExtensionRect::new(3, 1, 2, 1),
                    focusable: false,
                    cursor: bmux_plugin::surface::PluginSurfaceCursor::Default,
                    endpoint: None,
                    focus_on_hover: false,
                    states: bmux_plugin::surface::PluginSurfaceRegionStates::default(),
                },
            ],
            accepts_input: true,
            layer: 0,
            z: 0,
            opaque: false,
            modal: false,
            visible: true,
            ops: Vec::new(),
        };

        let lowered = retained_surfaces_from_plugin_surfaces(
            &[surface],
            &BTreeMap::new(),
            DamageRect::new(0, 0, 80, 24),
        );

        assert_eq!(lowered[0].clip_rect, Some(DamageRect::new(12, 5, 4, 2)));
        assert_eq!(
            lowered[0].interactive_regions,
            vec![DamageRect::new(12, 5, 4, 2), DamageRect::new(13, 5, 2, 1)]
        );
        assert_eq!(
            lowered[0].interactive_regions[1].id,
            Some(PluginSurfaceRegionId {
                owner_plugin_id: owner.to_owned(),
                surface_local_id: "interactive".to_owned(),
                region_local_id: "inner".to_owned(),
            })
        );
        let mut compositor = RetainedCompositor::new();
        compositor.replace_surfaces(
            lowered,
            DamageRect::new(0, 0, 80, 24),
            DamageCoalescingPolicy::default(),
        );
        assert_eq!(
            compositor.hit_test(13, 5).unwrap().region_id,
            Some(PluginSurfaceRegionId {
                owner_plugin_id: owner.to_owned(),
                surface_local_id: "interactive".to_owned(),
                region_local_id: "inner".to_owned(),
            })
        );
    }

    #[test]
    fn plugin_surface_lowering_skips_hidden_unresolved_and_zero_area_surfaces() {
        let owner = "example.presentation";
        let surfaces = [
            PluginSurface {
                links: bmux_plugin::RenderLinks::new(),
                text_cursor: None,
                passive_focus: false,
                items: Vec::new(),
                id: PluginSurfaceId::new(owner, "hidden", Uuid::from_u128(503)),
                revision: 1,
                target: PluginSurfaceTarget::Explicit(ExtensionRect::new(1, 1, 4, 1)),
                clip_rect: None,
                metadata: None,
                interactive_regions: Vec::new(),
                accepts_input: false,
                layer: 0,
                z: 0,
                opaque: true,
                modal: false,
                visible: false,
                ops: Vec::new(),
            },
            PluginSurface {
                links: bmux_plugin::RenderLinks::new(),
                text_cursor: None,
                passive_focus: false,
                items: Vec::new(),
                id: PluginSurfaceId::new(owner, "missing", Uuid::from_u128(504)),
                revision: 1,
                target: PluginSurfaceTarget::Layout(bmux_plugin::layout::PluginLayoutId::new(
                    owner, "missing",
                )),
                clip_rect: None,
                metadata: None,
                interactive_regions: Vec::new(),
                accepts_input: false,
                layer: 0,
                z: 0,
                opaque: true,
                modal: false,
                visible: true,
                ops: Vec::new(),
            },
            PluginSurface {
                links: bmux_plugin::RenderLinks::new(),
                text_cursor: None,
                passive_focus: false,
                items: Vec::new(),
                id: PluginSurfaceId::new(owner, "empty", Uuid::from_u128(505)),
                revision: 1,
                target: PluginSurfaceTarget::Explicit(ExtensionRect::new(1, 1, 0, 1)),
                clip_rect: None,
                metadata: None,
                interactive_regions: Vec::new(),
                accepts_input: false,
                layer: 0,
                z: 0,
                opaque: true,
                modal: false,
                visible: true,
                ops: Vec::new(),
            },
        ];

        assert_eq!(
            retained_surfaces_from_plugin_surfaces(
                &surfaces,
                &BTreeMap::new(),
                DamageRect::new(0, 0, 80, 24),
            ),
            [] as [crate::compositor::RetainedSurface; 0]
        );
    }

    fn surface(id: u128, x: u16, y: u16, layer: i16, z: i32, opaque: bool) -> RetainedSurface {
        RetainedSurface::new(
            Uuid::from_u128(id),
            DamageRect::new(x, y, 4, 2),
            layer,
            z,
            opaque,
            vec![RenderOp::TextRun {
                x,
                y,
                text: format!("surface-{id}"),
                style: RenderStyle::default(),
            }],
        )
    }

    #[test]
    fn what_opaque_surfaces_above_cover_is_not_uncovered() {
        let mut compositor = RetainedCompositor::new();
        compositor.replace_surfaces(
            vec![
                surface(1, 0, 0, 0, 0, true),
                // Over its right half, over its left cell but see-through, and below it.
                surface(2, 2, 0, 1, 0, true),
                surface(3, 0, 0, 2, 0, false),
                surface(4, 0, 0, -1, 0, true),
            ],
            DamageRect::new(0, 0, 80, 24),
            DamageCoalescingPolicy::default(),
        );
        let whole = DamageRect::new(0, 0, 4, 2);
        let left = |id, area| compositor.uncovered(Uuid::from_u128(id), area, 8);
        assert_eq!(left(1, whole), [DamageRect::new(0, 0, 2, 2)]);
        assert_eq!(
            left(1, DamageRect::new(0, 1, 80, 1)),
            [DamageRect::new(0, 1, 2, 1)]
        );
        assert_eq!(left(4, whole), []);
        assert_eq!(left(9, whole), []);
    }

    #[test]
    #[ignore = "manual performance baseline; run with --release --ignored --nocapture"]
    fn plugin_surface_reconciliation_benchmark() {
        use std::hint::black_box;
        use std::time::Instant;

        const ITEM_COUNT: usize = 200;
        const ITERATIONS: u32 = 10_000;
        let viewport = DamageRect::new(0, 0, 240, 200);
        let build = |changed: Option<usize>| {
            (0..ITEM_COUNT)
                .map(|index| {
                    let y = u16::try_from(index).unwrap();
                    let text = if changed == Some(index) {
                        format!("changed-{index}")
                    } else {
                        format!("item-{index}")
                    };
                    RetainedSurface::builder(
                        Uuid::from_u128(u128::try_from(index + 1).unwrap()),
                        DamageRect::new(0, y, 40, 1),
                    )
                    .revision(1)
                    .render_ops(vec![RenderOp::text_run(0, y, text, RenderStyle::default())])
                    .build()
                })
                .collect::<Vec<_>>()
        };
        let stable = build(None);
        let changed = build(Some(ITEM_COUNT / 2));
        let mut compositor = RetainedCompositor::new();
        let _ = compositor.replace_surfaces(
            stable.clone(),
            viewport,
            DamageCoalescingPolicy::default(),
        );

        let started = Instant::now();
        for _ in 0..ITERATIONS {
            black_box(compositor.replace_surfaces(
                stable.clone(),
                viewport,
                DamageCoalescingPolicy::default(),
            ));
        }
        let no_op_ns = started.elapsed().as_nanos() / u128::from(ITERATIONS);

        let row_changed = (0..ITEM_COUNT)
            .map(|index| {
                let y = u16::try_from(index).unwrap();
                let text = if (80..120).contains(&index) {
                    format!("row-changed-{index}")
                } else {
                    format!("item-{index}")
                };
                RetainedSurface::builder(
                    Uuid::from_u128(u128::try_from(index + 1).unwrap()),
                    DamageRect::new(0, y, 40, 1),
                )
                .revision(1)
                .render_ops(vec![RenderOp::text_run(0, y, text, RenderStyle::default())])
                .build()
            })
            .collect::<Vec<_>>();
        let full_changed = (0..ITEM_COUNT)
            .map(|index| {
                let y = u16::try_from(index).unwrap();
                RetainedSurface::builder(
                    Uuid::from_u128(u128::try_from(index + 1).unwrap()),
                    DamageRect::new(0, y, 40, 1),
                )
                .revision(1)
                .render_ops(vec![RenderOp::text_run(
                    0,
                    y,
                    format!("full-changed-{index}"),
                    RenderStyle::default(),
                )])
                .build()
            })
            .collect::<Vec<_>>();
        let mut measure_alternating = |alternate: &[RetainedSurface]| {
            let started = Instant::now();
            for iteration in 0..ITERATIONS {
                let next = if iteration % 2 == 0 {
                    alternate.to_vec()
                } else {
                    stable.clone()
                };
                black_box(compositor.replace_surfaces(
                    next,
                    viewport,
                    DamageCoalescingPolicy::default(),
                ));
            }
            started.elapsed().as_nanos() / u128::from(ITERATIONS)
        };
        let incremental_ns = measure_alternating(&changed);
        let row_ns = measure_alternating(&row_changed);
        let full_ns = measure_alternating(&full_changed);
        println!(
            "plugin surfaces={ITEM_COUNT} iterations={ITERATIONS} no_op_average_ns={no_op_ns} one_item_average_ns={incremental_ns} one_row_average_ns={row_ns} full_surface_average_ns={full_ns}"
        );
    }

    #[test]
    fn plugin_surface_lowering_preserves_every_supported_retained_paint_item() {
        use bmux_plugin::{BorderGlyphs, RenderCell, RenderTextSpan};

        let owner = "example.paint-items";
        let surface_id = PluginSurfaceId::new(owner, "main", Uuid::from_u128(506));
        let style = RenderStyle::new().bold().underline();
        let ops = vec![
            RenderOp::text_run(1, 1, "text", style),
            RenderOp::styled_text(
                1,
                2,
                vec![
                    RenderTextSpan::new("first", style),
                    RenderTextSpan::new("second", RenderStyle::new()),
                ],
            ),
            RenderOp::clear_rect(ExtensionRect::new(1, 3, 4, 1), style),
            RenderOp::erase_row_segment(1, 4, 4, style),
            RenderOp::fill_rect(ExtensionRect::new(1, 5, 4, 1), 'x', style),
            RenderOp::border(
                ExtensionRect::new(0, 0, 10, 8),
                BorderGlyphs::rounded(),
                style,
            ),
            RenderOp::cell_grid(
                1,
                6,
                vec![vec![
                    RenderCell::new('a', style),
                    RenderCell::sparse(RenderStyle::new()),
                ]],
            ),
        ];
        let surface = PluginSurface {
            links: bmux_plugin::RenderLinks::new(),
            text_cursor: None,
            passive_focus: false,
            items: Vec::new(),
            id: surface_id,
            revision: 7,
            target: PluginSurfaceTarget::Explicit(ExtensionRect::new(5, 3, 10, 8)),
            clip_rect: Some(ExtensionRect::new(1, 1, 8, 6)),
            metadata: None,
            interactive_regions: Vec::new(),
            accepts_input: false,
            layer: 0,
            z: 0,
            opaque: true,
            modal: false,
            visible: true,
            ops: ops.clone(),
        };

        let lowered = retained_surfaces_from_plugin_surfaces(
            &[surface],
            &BTreeMap::new(),
            DamageRect::new(0, 0, 80, 24),
        );

        assert_eq!(lowered.len(), 1);
        assert_eq!(lowered[0].revision, Some(7));
        assert_eq!(lowered[0].opacity, RetainedOpacity::Opaque);
        assert_eq!(lowered[0].clip_rect, Some(DamageRect::new(6, 4, 8, 6)));
        let expected_ops = ops
            .iter()
            .map(|op| translate_surface_render_op(op, 5, 3))
            .collect();
        assert_eq!(
            lowered[0].payload,
            RetainedSurfacePayload::RenderOps(expected_ops)
        );
    }

    #[test]
    fn retained_surface_builder_sets_payload_opacity_clip_and_regions() {
        let surface = RetainedSurface::builder(Uuid::from_u128(42), DamageRect::new(1, 2, 3, 4))
            .layer(5)
            .z(6)
            .opaque()
            .content(Uuid::from_u128(7))
            .clip_rect(DamageRect::new(1, 2, 2, 2))
            .interactive_region(DamageRect::new(1, 2, 1, 1))
            .build();

        assert_eq!(surface.id, Uuid::from_u128(42));
        assert_eq!(surface.layer, 5);
        assert_eq!(surface.z, 6);
        assert!(surface.opaque);
        assert_eq!(surface.opacity, RetainedOpacity::Opaque);
        assert_eq!(
            surface.payload,
            RetainedSurfacePayload::Content {
                content_id: Uuid::from_u128(7),
            }
        );
        assert_eq!(surface.paint_rect(), Some(DamageRect::new(1, 2, 2, 2)));
        assert_eq!(
            surface.interactive_regions,
            vec![DamageRect::new(1, 2, 1, 1)]
        );
    }

    #[test]
    fn replace_surfaces_limits_render_op_changes_to_changed_rows() {
        let viewport = DamageRect::new(0, 0, 80, 24);
        let rect = DamageRect::new(10, 5, 12, 4);
        let rows = |middle: &str| {
            vec![
                RenderOp::text_run(10, 5, "top", RenderStyle::default()),
                RenderOp::text_run(10, 6, middle, RenderStyle::default()),
                RenderOp::text_run(10, 7, "bottom", RenderStyle::default()),
                RenderOp::text_run(10, 8, "footer", RenderStyle::default()),
            ]
        };
        let mut compositor = RetainedCompositor::new();
        let _ = compositor.replace_surfaces(
            [RetainedSurface::builder(Uuid::from_u128(1), rect)
                .opaque()
                .render_ops(rows("before"))
                .build()],
            viewport,
            DamageCoalescingPolicy::default(),
        );

        let damage = compositor.replace_surfaces(
            [RetainedSurface::builder(Uuid::from_u128(1), rect)
                .opaque()
                .render_ops(rows("after"))
                .build()],
            viewport,
            DamageCoalescingPolicy::default(),
        );

        assert_eq!(damage.rects(), &[DamageRect::new(10, 6, 6, 1)]);
    }

    #[test]
    fn identical_plugin_surface_frame_is_a_no_op() {
        let viewport = DamageRect::new(0, 0, 80, 24);
        let surface = RetainedSurface::builder(Uuid::from_u128(625), DamageRect::new(2, 2, 12, 2))
            .revision(1)
            .render_ops(vec![RenderOp::text_run(
                2,
                2,
                "unchanged",
                RenderStyle::new(),
            )])
            .build();
        let mut compositor = RetainedCompositor::new();
        let _ = compositor.replace_surfaces(
            [surface.clone()],
            viewport,
            DamageCoalescingPolicy::default(),
        );
        let damage =
            compositor.replace_surfaces([surface], viewport, DamageCoalescingPolicy::default());
        assert_eq!(damage, RetainedDamage::None);
        assert_eq!(
            compositor.repaint_plan(&damage),
            [] as [crate::compositor::RetainedRepaintSurface; 0]
        );
    }

    #[test]
    fn replace_surfaces_removal_damages_vacated_bounds_and_drops_state() {
        let viewport = DamageRect::new(0, 0, 80, 24);
        let mut compositor = RetainedCompositor::new();
        let _ = compositor.replace_surfaces(
            [surface(1, 7, 4, 0, 0, true)],
            viewport,
            DamageCoalescingPolicy::default(),
        );

        let removed = compositor.replace_surfaces(
            [] as [RetainedSurface; 0],
            viewport,
            DamageCoalescingPolicy::default(),
        );

        assert_eq!(removed.rects(), &[DamageRect::new(7, 4, 4, 2)]);
        assert!(compositor.surfaces().is_empty());
        assert_eq!(
            compositor.repaint_plan(&removed),
            [] as [crate::compositor::RetainedRepaintSurface; 0]
        );
    }

    #[test]
    fn replacement_damages_only_changed_retained_item_bounds() {
        let viewport = DamageRect::new(0, 0, 80, 24);
        let rect = DamageRect::new(0, 0, 40, 10);
        let first = vec![
            RenderOp::text_run(2, 2, "stable", RenderStyle::default()),
            RenderOp::text_run(2, 4, "before", RenderStyle::default()),
        ];
        let second = vec![
            RenderOp::text_run(2, 2, "stable", RenderStyle::default()),
            RenderOp::text_run(2, 4, "after", RenderStyle::default()),
        ];
        let mut compositor = RetainedCompositor::new();
        let _ = compositor.replace_surfaces(
            [RetainedSurface::builder(Uuid::from_u128(700), rect)
                .render_ops(first)
                .build()],
            viewport,
            DamageCoalescingPolicy::default(),
        );
        let damage = compositor.replace_surfaces(
            [RetainedSurface::builder(Uuid::from_u128(700), rect)
                .render_ops(second)
                .build()],
            viewport,
            DamageCoalescingPolicy::default(),
        );

        assert_eq!(damage.rects(), &[DamageRect::new(2, 4, 6, 1)]);
    }

    #[test]
    fn a_changed_link_damages_only_the_cells_it_links() {
        let viewport = DamageRect::new(0, 0, 80, 24);
        let show = |compositor: &mut RetainedCompositor, uri: &str| {
            let mut links = bmux_plugin::RenderLinks::new();
            let style = RenderStyle::new().linked(links.insert(uri, None));
            let surface = PluginSurface {
                target: bmux_plugin::surface::PluginSurfaceTarget::Explicit(ExtensionRect::new(
                    0, 0, 40, 10,
                )),
                ..PluginSurface::layout(
                    PluginSurfaceId::new("test.links", "main", Uuid::from_u128(701)),
                    1,
                    bmux_plugin::layout::PluginLayoutId::new("", ""),
                    vec![
                        RenderOp::text_run(2, 2, "stable", RenderStyle::new()),
                        RenderOp::text_run(2, 4, "docs", style),
                    ],
                )
            }
            .links(links);
            let retained = super::retained_surfaces_from_plugin_surfaces(
                &[surface],
                &BTreeMap::new(),
                viewport,
            );
            compositor.replace_surfaces(retained, viewport, DamageCoalescingPolicy::default())
        };
        let mut compositor = RetainedCompositor::new();
        show(&mut compositor, "https://example.com/a");
        assert_eq!(
            show(&mut compositor, "https://example.com/a"),
            RetainedDamage::None
        );
        assert_eq!(
            show(&mut compositor, "https://example.com/b").rects(),
            &[DamageRect::new(2, 4, 4, 1)]
        );
    }

    #[test]
    fn replace_surfaces_render_op_geometry_changes_damage_old_and_new_bounds() {
        let viewport = DamageRect::new(0, 0, 80, 24);
        let rect = DamageRect::new(10, 5, 12, 3);
        let mut compositor = RetainedCompositor::new();
        let _ = compositor.replace_surfaces(
            [RetainedSurface::builder(Uuid::from_u128(1), rect)
                .opaque()
                .render_ops(vec![RenderOp::text_run(
                    10,
                    5,
                    "before",
                    RenderStyle::default(),
                )])
                .build()],
            viewport,
            DamageCoalescingPolicy::default(),
        );

        let damage = compositor.replace_surfaces(
            [
                RetainedSurface::builder(Uuid::from_u128(1), DamageRect::new(20, 8, 12, 3))
                    .opaque()
                    .render_ops(vec![RenderOp::text_run(
                        20,
                        8,
                        "after",
                        RenderStyle::default(),
                    )])
                    .build(),
            ],
            viewport,
            DamageCoalescingPolicy::default(),
        );

        assert_eq!(
            damage.rects(),
            &[DamageRect::new(10, 5, 12, 3), DamageRect::new(20, 8, 12, 3)]
        );
    }

    #[test]
    fn replace_surfaces_damages_old_and_new_bounds_for_moves() {
        let viewport = DamageRect::new(0, 0, 80, 24);
        let mut compositor = RetainedCompositor::new();
        let initial = compositor.replace_surfaces(
            [surface(1, 1, 1, 0, 0, true)],
            viewport,
            DamageCoalescingPolicy::default(),
        );
        assert_eq!(initial.rects(), &[DamageRect::new(1, 1, 4, 2)]);

        let moved = compositor.replace_surfaces(
            [surface(1, 10, 5, 0, 0, true)],
            viewport,
            DamageCoalescingPolicy::default(),
        );

        assert_eq!(
            moved.rects(),
            &[DamageRect::new(1, 1, 4, 2), DamageRect::new(10, 5, 4, 2)]
        );
    }

    #[test]
    fn repaint_plan_is_bottom_to_top_and_keeps_transparent_underlays() {
        let viewport = DamageRect::new(0, 0, 80, 24);
        let mut compositor = RetainedCompositor::new();
        let _ = compositor.replace_surfaces(
            [
                surface(1, 0, 0, 0, 10, false),
                surface(2, 1, 0, 0, 20, true),
                surface(3, 20, 0, 0, 30, true),
            ],
            viewport,
            DamageCoalescingPolicy::default(),
        );

        let plan =
            compositor.repaint_plan(&RetainedDamage::Regions(vec![DamageRect::new(2, 0, 2, 1)]));

        assert_eq!(
            plan.iter()
                .map(|surface| surface.surface_id)
                .collect::<Vec<_>>(),
            vec![Uuid::from_u128(1), Uuid::from_u128(2)]
        );
        assert_eq!(plan[0].opacity, RetainedOpacity::Transparent);
        assert!(!plan[0].opaque);
        assert_eq!(plan[1].opacity, RetainedOpacity::Opaque);
        assert!(plan[1].opaque);
        assert_eq!(plan[0].damage, vec![DamageRect::new(2, 0, 2, 1)]);
    }

    #[test]
    fn repaint_plan_prunes_underlays_covered_by_opaque_surface() {
        let viewport = DamageRect::new(0, 0, 80, 24);
        let mut compositor = RetainedCompositor::new();
        let _ = compositor.replace_surfaces(
            [
                surface(1, 0, 0, 0, 10, true),
                surface(2, 0, 0, 0, 20, true),
                surface(3, 1, 0, 0, 30, false),
            ],
            viewport,
            DamageCoalescingPolicy::default(),
        );

        let plan =
            compositor.repaint_plan(&RetainedDamage::Regions(vec![DamageRect::new(1, 0, 2, 1)]));

        assert_eq!(
            plan.iter()
                .map(|surface| surface.surface_id)
                .collect::<Vec<_>>(),
            vec![Uuid::from_u128(2), Uuid::from_u128(3)]
        );
    }

    #[test]
    fn repaint_plan_respects_clip_rects_and_interactive_regions() {
        let viewport = DamageRect::new(0, 0, 80, 24);
        let mut compositor = RetainedCompositor::new();
        let clipped = RetainedSurface::with_payload(
            Uuid::from_u128(1),
            DamageRect::new(0, 0, 10, 5),
            0,
            0,
            RetainedOpacity::Unknown,
            RetainedSurfacePayload::Content {
                content_id: Uuid::from_u128(99),
            },
        )
        .with_clip_rect(Some(DamageRect::new(2, 0, 4, 5)))
        .with_interactive_regions(vec![DamageRect::new(2, 1, 2, 1)]);
        let _ = compositor.replace_surfaces([clipped], viewport, DamageCoalescingPolicy::default());

        let outside =
            compositor.repaint_plan(&RetainedDamage::Regions(vec![DamageRect::new(0, 0, 1, 1)]));
        assert_eq!(
            outside,
            [] as [crate::compositor::RetainedRepaintSurface; 0]
        );

        let inside =
            compositor.repaint_plan(&RetainedDamage::Regions(vec![DamageRect::new(3, 1, 1, 1)]));
        assert_eq!(inside.len(), 1);
        assert_eq!(inside[0].opacity, RetainedOpacity::Unknown);
        assert_eq!(inside[0].clip_rect, Some(DamageRect::new(2, 0, 4, 5)));
        assert_eq!(
            inside[0].interactive_regions,
            vec![DamageRect::new(2, 1, 2, 1)]
        );
    }

    fn embedding(
        target: PluginSurfaceTarget,
        clip: Option<ExtensionRect>,
        embeds: &[(&str, ExtensionRect, Uuid)],
    ) -> PluginSurface {
        let mut surface = PluginSurface::layout(
            PluginSurfaceId::new("test.embeds", "panel", Uuid::from_u128(5)),
            1,
            bmux_plugin::layout::PluginLayoutId::new("test.embeds", "panel"),
            Vec::new(),
        );
        surface.target = target;
        surface.clip_rect = clip;
        surface.layer = 3;
        surface.z = 7;
        surface.items = embeds
            .iter()
            .map(|(key, rect, content)| bmux_plugin::RenderSceneItem {
                key: bmux_plugin::RenderSceneItemKey::new(*key),
                z: 0,
                item: bmux_plugin::RenderLayerItem::Embed(bmux_plugin::ContentEmbed {
                    rect: *rect,
                    content: *content,
                    interactive: false,
                    source: bmux_plugin::EmbedSource::Pane,
                }),
            })
            .collect();
        surface
    }

    #[test]
    fn embeds_are_placed_in_their_surface_above_it_and_clipped_to_it() {
        let content = Uuid::from_u128(9);
        let other = Uuid::from_u128(10);
        let viewport = DamageRect::new(0, 0, 80, 24);
        let surface = embedding(
            PluginSurfaceTarget::Explicit(ExtensionRect::new(60, 2, 20, 10)),
            Some(ExtensionRect::new(0, 0, 20, 8)),
            &[
                ("inside", ExtensionRect::new(1, 1, 10, 4), content),
                ("overflowing", ExtensionRect::new(15, 6, 10, 10), other),
                ("outside", ExtensionRect::new(0, 9, 4, 1), other),
            ],
        );
        let rects = resolve_plugin_surface_rects(
            std::slice::from_ref(&surface),
            &BTreeMap::new(),
            ExtensionRect::new(0, 0, 80, 24),
            viewport,
        );
        let placed = place_embeds(std::slice::from_ref(&surface), &rects, viewport);
        assert_eq!(placed.len(), 2, "{placed:?}");
        assert_eq!(placed[0].rect, DamageRect::new(61, 3, 10, 4));
        assert_eq!(placed[0].content, content);
        assert_eq!(
            (placed[0].layer, placed[0].z),
            (3, 8),
            "just above the surface"
        );
        // Clipped by the surface's clip rect (8 rows) and the surface's width.
        assert_eq!(placed[1].rect, DamageRect::new(75, 8, 5, 2));
        assert_ne!(placed[0].id, placed[1].id);
        // Ids follow the surface and key, not the rect.
        let mut moved = surface;
        if let bmux_plugin::RenderLayerItem::Embed(embed) = &mut moved.items[0].item {
            embed.rect.x = 3;
        }
        let again = place_embeds(&[moved], &rects, viewport);
        assert_eq!(again[0].id, placed[0].id);
        assert_eq!(again[0].rect.x, 63);
    }

    #[test]
    fn injected_embeds_are_content_surfaces_once_per_content() {
        let shown = Uuid::from_u128(1);
        let content = Uuid::from_u128(2);
        let rect = AttachRect {
            x: 0,
            y: 0,
            w: 40,
            h: 24,
        };
        let mut scene = AttachScene {
            session_id: Uuid::from_u128(3),
            focus: AttachFocusTarget::None,
            surfaces: vec![AttachSurface {
                id: Uuid::from_u128(4),
                kind: AttachSurfaceKind::Pane,
                layer: AttachLayer::Pane,
                z: 0,
                rect,
                content_rect: rect,
                interactive_regions: Vec::new(),
                opaque: true,
                visible: true,
                accepts_input: true,
                cursor_owner: true,
                pane_id: Some(shown),
            }],
        };
        let placed = |id: u128, content: Uuid| PlacedEmbed {
            id: Uuid::from_u128(id),
            content,
            rect: DamageRect::new(50, 1, 10, 5),
            layer: 0,
            z: 1,
            interactive: false,
            source: bmux_plugin::EmbedSource::Pane,
            owner: "test".to_owned(),
        };
        inject_embeds(
            &mut scene,
            &[placed(10, shown), placed(11, content), placed(12, content)],
        );
        assert_eq!(
            scene.surfaces.len(),
            2,
            "shown content and repeats are skipped"
        );
        let embedded = &scene.surfaces[1];
        assert_eq!(embedded.id, Uuid::from_u128(11));
        assert_eq!(embedded.pane_id, Some(content));
        assert_eq!((embedded.rect.x, embedded.rect.w), (50, 10));
        assert_eq!(embedded.content_rect, embedded.rect);
        assert!(embedded.opaque && !embedded.accepts_input && !embedded.cursor_owner);
    }

    #[test]
    fn retained_surfaces_from_attach_scene_maps_visible_scene_surfaces() {
        let pane_id = Uuid::from_u128(7);
        let hidden_id = Uuid::from_u128(3);
        let scene = AttachScene {
            session_id: Uuid::from_u128(1),
            focus: AttachFocusTarget::None,
            surfaces: vec![
                AttachSurface {
                    id: Uuid::from_u128(2),
                    kind: AttachSurfaceKind::Pane,
                    layer: AttachLayer::Pane,
                    z: 4,
                    rect: AttachRect {
                        x: 1,
                        y: 2,
                        w: 10,
                        h: 5,
                    },
                    content_rect: AttachRect {
                        x: 2,
                        y: 3,
                        w: 8,
                        h: 3,
                    },
                    interactive_regions: vec![InteractiveRegion {
                        rect: AttachRect {
                            x: 1,
                            y: 2,
                            w: 10,
                            h: 1,
                        },
                        region_id: "title".to_owned(),
                        owning_plugin_id: "example".to_owned(),
                    }],
                    opaque: true,
                    visible: true,
                    accepts_input: true,
                    cursor_owner: false,
                    pane_id: Some(pane_id),
                },
                AttachSurface {
                    id: hidden_id,
                    kind: AttachSurfaceKind::Overlay,
                    layer: AttachLayer::Overlay,
                    z: 5,
                    rect: AttachRect {
                        x: 0,
                        y: 0,
                        w: 1,
                        h: 1,
                    },
                    content_rect: AttachRect {
                        x: 0,
                        y: 0,
                        w: 1,
                        h: 1,
                    },
                    interactive_regions: Vec::new(),
                    opaque: false,
                    visible: false,
                    accepts_input: false,
                    cursor_owner: false,
                    pane_id: None,
                },
            ],
        };

        let surfaces = retained_surfaces_from_attach_scene(&scene);

        assert_eq!(surfaces.len(), 1);
        assert_eq!(surfaces[0].id, Uuid::from_u128(2));
        assert_eq!(surfaces[0].layer, 10);
        assert_eq!(surfaces[0].z, 4);
        assert_eq!(surfaces[0].rect, DamageRect::new(1, 2, 10, 5));
        assert_eq!(surfaces[0].opacity, RetainedOpacity::Opaque);
        assert_eq!(
            surfaces[0].payload,
            RetainedSurfacePayload::Content {
                content_id: pane_id,
            }
        );
        assert_eq!(
            surfaces[0].interactive_regions,
            vec![DamageRect::new(1, 2, 10, 1)]
        );
    }

    #[test]
    fn frame_damage_from_retained_repaint_plan_marks_scene_surface_rects() {
        let pane_id = Uuid::from_u128(80);
        let surface_id = Uuid::from_u128(81);
        let scene = AttachScene {
            session_id: Uuid::from_u128(1),
            focus: AttachFocusTarget::None,
            surfaces: vec![AttachSurface {
                id: surface_id,
                kind: AttachSurfaceKind::Pane,
                layer: AttachLayer::Pane,
                z: 0,
                rect: AttachRect {
                    x: 10,
                    y: 5,
                    w: 20,
                    h: 10,
                },
                content_rect: AttachRect {
                    x: 12,
                    y: 7,
                    w: 16,
                    h: 6,
                },
                interactive_regions: Vec::new(),
                opaque: true,
                visible: true,
                accepts_input: true,
                cursor_owner: false,
                pane_id: Some(pane_id),
            }],
        };
        let plan = vec![RetainedRepaintSurface {
            surface_id,
            rect: DamageRect::new(10, 5, 20, 10),
            layer: retained_layer_order(AttachLayer::Pane),
            z: 0,
            opaque: true,
            modal: false,
            opacity: RetainedOpacity::Opaque,
            clip_rect: None,
            interactive_regions: Vec::new(),
            damage: vec![DamageRect::new(13, 9, 3, 1)],
        }];

        let damage = frame_damage_from_retained_repaint_plan(
            &scene,
            &plan,
            DamageCoalescingPolicy::default(),
        );

        assert_eq!(
            damage.extension_surface_rects(surface_id),
            &[DamageRect::new(3, 4, 3, 1)]
        );
        assert_eq!(
            damage.content_surface_rects(pane_id),
            &[DamageRect::new(1, 2, 3, 1)]
        );
        assert!(!damage.vacated_surface_damaged(surface_id));
    }

    #[test]
    fn retained_damage_helpers_merge_absolute_rects_and_full_damage() {
        let viewport = DamageRect::new(0, 0, 10, 5);
        let policy = DamageCoalescingPolicy::default();
        let rect_damage = retained_damage_from_absolute_rects(
            [DamageRect::new(1, 1, 2, 1), DamageRect::new(2, 1, 2, 1)],
            viewport,
            policy,
        );
        assert_eq!(rect_damage.rects(), &[DamageRect::new(1, 1, 3, 1)]);

        let merged = merge_retained_damages(
            [
                rect_damage,
                RetainedDamage::Regions(vec![DamageRect::new(9, 4, 1, 1)]),
            ],
            viewport,
            policy,
        );
        assert_eq!(
            merged.rects(),
            &[DamageRect::new(1, 1, 3, 1), DamageRect::new(9, 4, 1, 1)]
        );

        let full = merge_retained_damages(
            [merged, RetainedDamage::Full { viewport }],
            viewport,
            policy,
        );
        assert_eq!(full, RetainedDamage::Full { viewport });
    }

    #[test]
    fn retained_repaint_plan_from_frame_damage_translates_content_and_extension_rects() {
        let pane_id = Uuid::from_u128(70);
        let surface_id = Uuid::from_u128(71);
        let scene = AttachScene {
            session_id: Uuid::from_u128(1),
            focus: AttachFocusTarget::None,
            surfaces: vec![AttachSurface {
                id: surface_id,
                kind: AttachSurfaceKind::Pane,
                layer: AttachLayer::Pane,
                z: 0,
                rect: AttachRect {
                    x: 10,
                    y: 5,
                    w: 20,
                    h: 10,
                },
                content_rect: AttachRect {
                    x: 12,
                    y: 7,
                    w: 16,
                    h: 6,
                },
                interactive_regions: Vec::new(),
                opaque: false,
                visible: true,
                accepts_input: true,
                cursor_owner: false,
                pane_id: Some(pane_id),
            }],
        };
        let mut frame_damage = FrameDamage::default();
        frame_damage.mark_content_surface_rect(
            pane_id,
            DamageRect::new(1, 2, 3, 1),
            (16, 6),
            DamageCoalescingPolicy::default(),
        );
        frame_damage.mark_extension_surface_rect(
            surface_id,
            DamageRect::new(0, 0, 2, 1),
            (20, 10),
            DamageCoalescingPolicy::default(),
        );
        frame_damage.mark_vacated_surface_rect(
            surface_id,
            DamageRect::new(18, 8, 2, 1),
            (20, 10),
            DamageCoalescingPolicy::default(),
        );

        let plan = retained_repaint_plan_from_frame_damage(
            &scene,
            &frame_damage,
            DamageRect::new(0, 0, 80, 24),
            DamageCoalescingPolicy::default(),
        );

        assert_eq!(plan.len(), 1);
        assert_eq!(
            plan[0].damage,
            vec![
                DamageRect::new(10, 5, 2, 1),
                DamageRect::new(28, 13, 2, 1),
                DamageRect::new(13, 9, 3, 1),
            ]
        );
    }

    #[test]
    fn a_queried_border_repaints_the_panes_above_it_only() {
        let surface = |id: u128, z, x, w| AttachSurface {
            id: Uuid::from_u128(id),
            kind: AttachSurfaceKind::FloatingPane,
            layer: AttachLayer::FloatingPane,
            z,
            rect: AttachRect { x, y: 0, w, h: 10 },
            content_rect: AttachRect {
                x: x + 1,
                y: 1,
                w: w - 2,
                h: 8,
            },
            interactive_regions: Vec::new(),
            opaque: true,
            visible: true,
            accepts_input: true,
            cursor_owner: false,
            pane_id: Some(Uuid::from_u128(id + 100)),
        };
        // The second lies over the right half of the first; the third is beside both.
        let scene = AttachScene {
            session_id: Uuid::from_u128(1),
            focus: AttachFocusTarget::None,
            surfaces: vec![
                surface(1, 0, 0, 20),
                surface(2, 1, 10, 20),
                surface(3, 2, 40, 20),
            ],
        };
        let damage_of = |queried: u128| {
            let mut damage = FrameDamage::default();
            damage.mark_extension_surface_query(Uuid::from_u128(queried));
            retained_frame_damage_from_frame_damage(
                &scene,
                &damage,
                DamageRect::new(0, 0, 80, 24),
                DamageCoalescingPolicy::default(),
            )
        };
        assert_eq!(
            damage_of(1),
            RetainedDamage::Regions(vec![DamageRect::new(10, 0, 10, 10)])
        );
        assert_eq!(damage_of(2), RetainedDamage::None);
    }

    #[test]
    fn replace_surfaces_escalates_large_damage_to_full_viewport() {
        let viewport = DamageRect::new(0, 0, 10, 10);
        let mut compositor = RetainedCompositor::new();
        let damage = compositor.replace_surfaces(
            [RetainedSurface::new(
                Uuid::from_u128(1),
                DamageRect::new(0, 0, 10, 7),
                0,
                0,
                true,
                Vec::new(),
            )],
            viewport,
            DamageCoalescingPolicy {
                max_rects: 64,
                max_area_percent: 60,
                scroll_passthrough: false,
            },
        );

        assert_eq!(damage, RetainedDamage::Full { viewport });
    }

    /// Damage drawn this frame past the policy's bounds becomes one rectangle around it, not
    /// the viewport: what lies beside it (a status bar beside a pane filling most of the
    /// screen) is not repainted with it.
    #[test]
    fn large_frame_damage_collapses_to_its_bounds() {
        let viewport = DamageRect::new(0, 0, 10, 10);
        let policy = DamageCoalescingPolicy {
            max_rects: 64,
            max_area_percent: 60,
            scroll_passthrough: false,
        };
        assert_eq!(
            retained_damage_from_absolute_rects([DamageRect::new(0, 1, 10, 9)], viewport, policy),
            RetainedDamage::Regions(vec![DamageRect::new(0, 1, 10, 9)])
        );
        // Damage spread corner to corner is the whole viewport.
        assert_eq!(
            retained_damage_from_absolute_rects(
                [DamageRect::new(0, 0, 10, 4), DamageRect::new(0, 6, 10, 4)],
                viewport,
                policy,
            ),
            RetainedDamage::Full { viewport }
        );
    }
}
