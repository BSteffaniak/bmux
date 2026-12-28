//! Retained plugin-owned surfaces independent of pane surfaces.
//!
//! Plugins publish complete owner-scoped snapshots. The attach host resolves
//! layout targets, converts retained paint operations into compositor surfaces,
//! and never calls the plugin from the frame path.
//!
//! # Interactive split example
//!
//! ```
//! use bmux_plugin::layout::{LayoutEdge, LayoutExtent, PluginLayoutId, PluginLayoutRequest};
//! use bmux_plugin::surface::{PluginSurface, PluginSurfaceId, PluginSurfaceRegion};
//! use bmux_plugin::{ExtensionRect, RenderOp, RenderStyle};
//! use switchy_uuid::Uuid;
//!
//! let owner = "example.presentation";
//! let layout_id = PluginLayoutId::new(owner, "leading");
//! let layout = PluginLayoutRequest::split(
//!     layout_id.clone(),
//!     0,
//!     LayoutEdge::Left,
//!     LayoutExtent::Cells(20),
//! );
//! let surface = PluginSurface::layout(
//!     PluginSurfaceId::new(owner, "main", Uuid::from_u128(1)),
//!     1,
//!     layout_id,
//!     vec![RenderOp::text_run(0, 0, "item", RenderStyle::new())],
//! )
//! .interactive_region(PluginSurfaceRegion::new(
//!     "item-0",
//!     ExtensionRect::new(0, 0, 20, 1),
//! ));
//! assert_eq!(layout.id.owner_plugin_id, owner);
//! assert!(surface.accepts_input);
//! ```
//!
//! To update one list item, republish the complete owner snapshot with the same
//! stable surface/region IDs and a higher revision, changing only that item's
//! retained operation. The compositor diffs retained operation bounds, so the
//! unchanged rows are not damaged.

use crate::layout::PluginLayoutId;
use crate::{ExtensionRect, RenderLinkKey, RenderLinks, RenderOp};
use std::collections::{BTreeMap, BTreeSet};
// simulation-safe: only names the type; every reading is `switchy_time`'s
use std::time::{Duration, Instant};
use switchy_thread::sync::atomic::{AtomicU64, Ordering};
use switchy_thread::sync::{Mutex, RwLock};
use switchy_uuid::Uuid;

pub mod embedded;

/// Stable namespaced identity for an independently composed surface.
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct PluginSurfaceId {
    pub owner_plugin_id: String,
    pub local_id: String,
    /// Stable compositor identity supplied once by the owning plugin.
    pub retained_id: Uuid,
}

impl PluginSurfaceId {
    /// A surface identified by its owner and owner-local name alone: the
    /// retained id is derived from both, so producers never allocate one and
    /// two owners' surfaces cannot collide.
    #[must_use]
    pub fn keyed(owner_plugin_id: impl Into<String>, local_id: impl Into<String>) -> Self {
        let owner_plugin_id = owner_plugin_id.into();
        let local_id = local_id.into();
        let retained_id = derived_retained_id(&owner_plugin_id, &local_id);
        Self {
            owner_plugin_id,
            local_id,
            retained_id,
        }
    }

    #[must_use]
    pub fn new(
        owner_plugin_id: impl Into<String>,
        local_id: impl Into<String>,
        retained_id: impl Into<Uuid>,
    ) -> Self {
        Self {
            owner_plugin_id: owner_plugin_id.into(),
            local_id: local_id.into(),
            retained_id: retained_id.into(),
        }
    }
}

/// Geometry source for a plugin-owned surface.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PluginSurfaceTarget {
    /// Follow one allocation from the generic plugin layout resolver.
    Layout(PluginLayoutId),
    /// Use explicit terminal-cell geometry.
    Explicit(ExtensionRect),
    /// A host-resolved overlay: anchored in an area, or attached to a region of
    /// another of the owner's surfaces. Producers never compute its position.
    Overlay(bmux_presentation_scene::scene::OverlayPlacement),
    /// Content attached to one pane surface of the attach scene, painted under
    /// its content (showing only through transparent pane cells) or over it.
    /// Coordinates are local to the pane surface.
    Pane {
        surface: Uuid,
        depth: bmux_presentation_scene::scene::PaneDepth,
    },
    /// The box an embedding host allocates, such as a panel of an application that
    /// shows plugin output inside its own layout. Coordinates are local to that box.
    /// Only embedding hosts show these (see [`embedded`]); the attach client rejects
    /// them.
    Embedded,
}

/// Stable namespaced identity for one input region.
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct PluginSurfaceRegionId {
    pub owner_plugin_id: String,
    pub surface_local_id: String,
    pub region_local_id: String,
}

impl PluginSurfaceRegionId {
    #[must_use]
    pub fn new(surface_id: &PluginSurfaceId, region_local_id: impl Into<String>) -> Self {
        Self {
            owner_plugin_id: surface_id.owner_plugin_id.clone(),
            surface_local_id: surface_id.local_id.clone(),
            region_local_id: region_local_id.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PluginSurfaceCursor {
    Default,
    Pointer,
    Text,
    Crosshair,
    ResizeHorizontal,
    ResizeVertical,
    Hidden,
    /// Neutral TUI metadata retained until hover or valid capture is resolved.
    /// Existing cursor variants retain their original meaning.
    Tui {
        intent: bmux_tui::pointer::PointerIntent,
        role: bmux_tui::hit::HitRole,
    },
}

/// Stable owner-local input region within one retained surface.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PluginSurfaceRegion {
    pub local_id: String,
    pub rect: ExtensionRect,
    pub focusable: bool,
    pub cursor: PluginSurfaceCursor,
    /// Typed generic service endpoint that owns input for this region.
    pub endpoint: Option<crate::AttachInputEndpoint>,
    /// Typed identity for input routing, resolved by the producer's hit table.
    pub key: Option<bmux_presentation_scene::scene::HitKey>,
    /// The full interaction a `bmux_tui` frame declared for the region, when it was
    /// captured from one. Embedding hosts replay it exactly; without it they derive
    /// the interaction from `focusable` and `cursor`.
    #[serde(default)]
    pub interaction: Option<PluginSurfaceRegionInteraction>,
    /// With focus-on-hover configured, the pointer resting on this region
    /// gives it keyboard focus, as it does a pane.
    #[serde(default)]
    pub focus_on_hover: bool,
    /// How the host paints this region while hovered, pressed or focused, and
    /// whether hover is still delivered to the producer.
    #[serde(default, skip_serializing_if = "PluginSurfaceRegionStates::is_empty")]
    pub states: PluginSurfaceRegionStates,
}

/// Interaction states the host paints for a region, without the producer republishing.
///
/// Hover is not delivered to a producer whose region declares hover styles unless
/// it asks for it (`notify_hover`).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct PluginSurfaceRegionStates {
    pub hover: Vec<bmux_presentation_scene::StateStyle>,
    pub pressed: Vec<bmux_presentation_scene::StateStyle>,
    pub focused: Vec<bmux_presentation_scene::StateStyle>,
    pub notify_hover: bool,
    /// Text the host shows beside the region while it is hovered.
    pub tooltip: Option<String>,
}

impl PluginSurfaceRegionStates {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }

    /// Whether the host paints any state for the region.
    #[must_use]
    pub const fn paints(&self) -> bool {
        !(self.hover.is_empty()
            && self.pressed.is_empty()
            && self.focused.is_empty()
            && self.tooltip.is_none())
    }

    /// Whether pointer enter, move and leave reach the producer.
    #[must_use]
    pub const fn delivers_hover(&self) -> bool {
        self.hover.is_empty() || self.notify_hover
    }
}

/// How a region behaves under the pointer and keyboard, as a `bmux_tui` hit region
/// declares it. Identity and geometry stay on the region itself.
#[allow(clippy::struct_excessive_bools)] // Independent interaction policies of one region.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PluginSurfaceRegionInteraction {
    pub layer: i16,
    pub role: bmux_tui::hit::HitRole,
    pub pointer_intent: bmux_tui::pointer::PointerIntent,
    pub visible: bool,
    pub pointer_events: bool,
    pub hoverable: bool,
    pub focusable: bool,
    pub enabled: bool,
    pub tab_order: i32,
    /// Owner-local id of the focus scope the region belongs to.
    pub focus_scope: Option<String>,
}

/// Optional caller-owned scene descriptions in surface-local cell geometry.
/// None is unavailable, while Some(empty) is an explicitly empty producer scene.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct PluginSurfaceMetadata {
    pub selection: Option<bmux_tui::selection::SelectionScene>,
    pub semantics: Option<bmux_tui::semantic::SemanticScene>,
    pub text: BTreeMap<bmux_tui::selection::SelectionContentId, String>,
}

/// Complete retained visual state for one independent surface.
#[allow(clippy::struct_excessive_bools)] // Independent visibility, opacity, modal, and input policies.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PluginSurface {
    pub id: PluginSurfaceId,
    /// Must match the containing owner snapshot revision.
    pub revision: u64,
    pub target: PluginSurfaceTarget,
    // Everything below is optional on the wire, so published presentations
    // state only what they use.
    /// Optional clip rectangle local to the resolved surface bounds.
    #[serde(default)]
    pub clip_rect: Option<ExtensionRect>,
    /// Input regions local to the resolved surface bounds.
    #[serde(default)]
    pub interactive_regions: Vec<PluginSurfaceRegion>,
    #[serde(default)]
    pub accepts_input: bool,
    #[serde(default)]
    pub layer: i16,
    #[serde(default)]
    pub z: i32,
    #[serde(default)]
    pub opaque: bool,
    /// When true, input cannot fall through to lower composed surfaces.
    #[serde(default)]
    pub modal: bool,
    /// Holding the keyboard, it leaves the panes looking as they do without it: for a surface
    /// that shows what the session will look like. By default no pane looks focused meanwhile.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub passive_focus: bool,
    #[serde(default = "visible_by_default")]
    pub visible: bool,
    #[serde(default)]
    pub ops: Vec<RenderOp>,
    /// Keyed, z-ordered items: ops and terminal graphics in one stream. The host
    /// diffs them by key, so unchanged items are not repainted. Graphics are
    /// drawn only by pane-attached surfaces.
    #[serde(default)]
    pub items: Vec<crate::RenderSceneItem>,
    #[serde(default)]
    pub metadata: Option<PluginSurfaceMetadata>,
    /// Where the terminal cursor shows (surface-local) while one of this
    /// surface's regions has keyboard focus: a real cursor for text input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_cursor: Option<PluginSurfaceTextCursor>,
    /// The links the ops' and items' styles name. The host keeps those they name.
    #[serde(default, skip_serializing_if = "RenderLinks::is_empty")]
    pub links: RenderLinks,
}

/// A surface's terminal cursor, in surface-local cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PluginSurfaceTextCursor {
    pub x: u16,
    pub y: u16,
}

const fn visible_by_default() -> bool {
    true
}

impl PluginSurface {
    /// Move the surface, and the selection metadata that names its revision,
    /// to `revision`: for a producer publishing whole snapshots it numbers itself.
    pub fn set_revision(&mut self, revision: u64) {
        stamp(self, revision);
    }

    #[must_use]
    pub const fn layout(
        id: PluginSurfaceId,
        revision: u64,
        layout_id: PluginLayoutId,
        ops: Vec<RenderOp>,
    ) -> Self {
        Self {
            text_cursor: None,
            passive_focus: false,
            links: RenderLinks::new(),
            id,
            revision,
            target: PluginSurfaceTarget::Layout(layout_id),
            clip_rect: None,
            interactive_regions: Vec::new(),
            accepts_input: false,
            layer: 0,
            z: 0,
            opaque: false,
            modal: false,
            visible: true,
            ops,
            items: Vec::new(),
            metadata: None,
        }
    }

    /// Keyed items attached to a pane surface at `depth`.
    #[must_use]
    pub fn pane(
        id: PluginSurfaceId,
        revision: u64,
        surface: Uuid,
        depth: bmux_presentation_scene::scene::PaneDepth,
        items: Vec<crate::RenderSceneItem>,
    ) -> Self {
        Self {
            target: PluginSurfaceTarget::Pane { surface, depth },
            items,
            ..Self::layout(id, revision, PluginLayoutId::new("", ""), Vec::new())
        }
    }

    /// The links the surface's ops and items name.
    #[must_use]
    pub fn links(mut self, links: RenderLinks) -> Self {
        self.links = links;
        self
    }

    /// Every operation the surface paints: its plain ops and its op items.
    fn painting(&self) -> impl Iterator<Item = &RenderOp> {
        self.ops
            .iter()
            .chain(self.items.iter().filter_map(|item| item.item.as_op()))
    }

    /// Unlink what the surface paints as part of the `refused` links.
    fn unlink(&mut self, refused: &[RenderLinkKey]) {
        for op in self.painting_mut() {
            op.unlink(|key| refused.contains(&key));
        }
    }

    fn painting_mut(&mut self) -> impl Iterator<Item = &mut RenderOp> {
        self.ops.iter_mut().chain(
            self.items
                .iter_mut()
                .filter_map(|item| item.item.as_op_mut()),
        )
    }

    /// Leave no style naming a link the surface does not carry, and no link no style names.
    pub(crate) fn settle_links(&mut self) {
        let mut links = std::mem::take(&mut self.links);
        links.unlink_missing(self.painting_mut());
        links.retain_named(self.painting());
        self.links = links;
    }

    #[must_use]
    pub fn interactive_region(mut self, region: PluginSurfaceRegion) -> Self {
        self.accepts_input = true;
        self.interactive_regions.push(region);
        self
    }

    #[must_use]
    pub const fn opaque(mut self, opaque: bool) -> Self {
        self.opaque = opaque;
        self
    }

    #[must_use]
    pub const fn modal(mut self, modal: bool) -> Self {
        self.modal = modal;
        self
    }

    #[must_use]
    pub const fn order(mut self, layer: i16, z: i32) -> Self {
        self.layer = layer;
        self.z = z;
        self
    }

    /// Place this surface as a host-resolved overlay.
    #[must_use]
    pub fn target_overlay(
        mut self,
        placement: bmux_presentation_scene::scene::OverlayPlacement,
    ) -> Self {
        self.target = PluginSurfaceTarget::Overlay(placement);
        self
    }
}

impl PluginSurfaceRegion {
    #[must_use]
    pub fn from_tui(region: &bmux_tui::hit::HitRegion) -> Self {
        let cursor = if region.enabled && region.visible {
            PluginSurfaceCursor::Tui {
                intent: region.pointer_intent,
                role: region.role,
            }
        } else {
            // Disabled visible controls still occlude lower pointer intents.
            PluginSurfaceCursor::Default
        };
        Self {
            local_id: region.id.as_str().to_owned(),
            rect: ExtensionRect::new(
                region.area.x,
                region.area.y,
                region.area.width,
                region.area.height,
            ),
            focusable: region.focusable && region.enabled && region.visible,
            cursor,
            endpoint: None,
            key: None,
            interaction: Some(PluginSurfaceRegionInteraction {
                layer: region.layer,
                role: region.role,
                pointer_intent: region.pointer_intent,
                visible: region.visible,
                pointer_events: region.pointer_events,
                hoverable: region.hoverable,
                focusable: region.focusable,
                enabled: region.enabled,
                tab_order: region.tab_order,
                focus_scope: region
                    .focus_scope
                    .as_ref()
                    .map(|scope| scope.as_str().to_owned()),
            }),
            focus_on_hover: false,
            states: PluginSurfaceRegionStates::default(),
        }
    }

    /// The `bmux_tui` hit region this region declares, under `id` and with any focus
    /// scope renamed by `scope`, at `rect` in the painting frame's coordinates.
    #[must_use]
    pub fn to_tui(
        &self,
        id: bmux_tui::hit::HitId,
        area: bmux_tui::geometry::Rect,
        scope: impl Fn(&str) -> bmux_tui::hit::HitId,
    ) -> bmux_tui::hit::HitRegion {
        let mut region = bmux_tui::hit::HitRegion::new(id, area);
        if let Some(interaction) = &self.interaction {
            region.layer = interaction.layer;
            region.role = interaction.role;
            region.pointer_intent = interaction.pointer_intent;
            region.visible = interaction.visible;
            region.pointer_events = interaction.pointer_events;
            region.hoverable = interaction.hoverable;
            region.focusable = interaction.focusable;
            region.enabled = interaction.enabled;
            region.tab_order = interaction.tab_order;
            region.focus_scope = interaction.focus_scope.as_deref().map(scope);
        } else {
            region.focusable = self.focusable;
            if let PluginSurfaceCursor::Tui { intent, role } = self.cursor {
                region.role = role;
                region.pointer_intent = intent;
            }
        }
        region
    }

    #[must_use]
    pub fn new(local_id: impl Into<String>, rect: ExtensionRect) -> Self {
        Self {
            local_id: local_id.into(),
            rect,
            focusable: false,
            cursor: PluginSurfaceCursor::Default,
            endpoint: None,
            key: None,
            interaction: None,
            focus_on_hover: false,
            states: PluginSurfaceRegionStates::default(),
        }
    }

    /// Take keyboard focus when the pointer rests on this region, where the
    /// user has focus-on-hover configured.
    /// Declare how the host paints this region's interaction states.
    #[must_use]
    pub fn states(mut self, states: PluginSurfaceRegionStates) -> Self {
        self.states = states;
        self
    }

    #[must_use]
    pub const fn focus_on_hover(mut self) -> Self {
        self.focus_on_hover = true;
        self
    }

    #[must_use]
    pub fn endpoint(mut self, endpoint: crate::AttachInputEndpoint) -> Self {
        self.endpoint = Some(endpoint);
        self
    }

    #[must_use]
    pub const fn focusable(mut self, cursor: PluginSurfaceCursor) -> Self {
        self.focusable = true;
        self.cursor = cursor;
        self
    }

    /// Give this region a typed key from the producer's hit table.
    #[must_use]
    pub const fn key(mut self, key: bmux_presentation_scene::scene::HitKey) -> Self {
        self.key = Some(key);
        self
    }
}

/// Suffix of the forwarded state event a plugin publishes its presentation on:
/// `<plugin id>/presentation`.
pub const PRESENTATION_EVENT_SUFFIX: &str = "/presentation";

/// The forwarded state event kind `plugin_id` publishes its presentation on.
#[must_use]
pub fn presentation_event_kind(plugin_id: &str) -> String {
    format!("{plugin_id}{PRESENTATION_EVENT_SUFFIX}")
}

/// The event kind a plugin's presentation stream is published on.
#[must_use]
pub fn presentation_stream_kind(plugin_id: &str) -> String {
    format!("{plugin_id}{PRESENTATION_EVENT_SUFFIX}-stream")
}

/// The event kind that asks a plugin to send its presentation stream's
/// whole presentation again (a client joined, or missed a frame).
#[must_use]
pub fn presentation_resync_kind(plugin_id: &str) -> String {
    format!("{}/resync", presentation_stream_kind(plugin_id))
}

/// The presentation stream version a client that says hello speaks.
///
/// Version 2 carries picture draws ([`crate::RenderLayerItem::Picture`]) to clients that asked
/// for them. Version 1 (an empty resync request) never does.
pub const PRESENTATION_STREAM_VERSION: u32 = 2;

/// The most picture identities a presentation stream keeps outstanding between snapshots.
///
/// A client keeps the cells of each. A producer starts again from a snapshot before it would
/// pass this; a client refuses a frame that does.
///
/// Twice what one publication draws ([`bmux_presentation_scene::picture::MAX_PUBLISHED_PICTURES`]),
/// so a snapshot always fits with room for the pictures that follow it.
pub const MAX_STREAM_PICTURES: usize = 2 * bmux_presentation_scene::picture::MAX_PUBLISHED_PICTURES;

/// The most cells the pictures a presentation stream keeps outstanding hold together, bounded
/// as [`MAX_STREAM_PICTURES`] is.
pub const MAX_STREAM_PICTURE_CELLS: usize =
    2 * bmux_presentation_scene::picture::MAX_PUBLISHED_PICTURE_CELLS;

/// Whether `kind` asks a presentation stream for a snapshot ([`presentation_resync_kind`]):
/// its payload is then the client's [`PresentationStreamHello`].
#[must_use]
pub fn is_presentation_resync_kind(kind: &str) -> bool {
    kind.strip_suffix("/resync")
        .is_some_and(|stream| stream.ends_with(&format!("{PRESENTATION_EVENT_SUFFIX}-stream")))
}

/// What an attach client says when it asks a presentation stream for a snapshot.
///
/// It is the payload of its request on [`presentation_resync_kind`]: which stream version it
/// reads and what its presenter draws besides cells. A client that sends an empty request reads
/// version 1 only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PresentationStreamHello {
    /// The newest stream version it reads.
    pub version: u32,
    /// The projections its presenter draws pictures through itself.
    pub native: HelloProjections,
    /// Its presenter rasterizes pictures beyond `native` itself.
    pub pixel_fallback: bool,
}

/// [`bmux_tui::native_picture::NativeProjections`] on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum HelloProjections {
    None,
    Affine,
    Projective,
}

impl PresentationStreamHello {
    /// The hello of a client whose presenter draws `capabilities`.
    #[must_use]
    pub const fn new(capabilities: bmux_tui::native_picture::PictureCapabilities) -> Self {
        use bmux_tui::native_picture::NativeProjections;
        Self {
            version: PRESENTATION_STREAM_VERSION,
            native: match capabilities.native {
                NativeProjections::None => HelloProjections::None,
                NativeProjections::Affine => HelloProjections::Affine,
                NativeProjections::Projective => HelloProjections::Projective,
            },
            pixel_fallback: capabilities.pixel_fallback,
        }
    }

    /// What the client's presenter draws besides cells.
    #[must_use]
    pub const fn capabilities(self) -> bmux_tui::native_picture::PictureCapabilities {
        use bmux_tui::native_picture::{NativeProjections, PictureCapabilities};
        PictureCapabilities::native(match self.native {
            HelloProjections::None => NativeProjections::None,
            HelloProjections::Affine => NativeProjections::Affine,
            HelloProjections::Projective => NativeProjections::Projective,
        })
        .with_pixel_fallback(self.pixel_fallback)
    }

    /// The request payload.
    #[must_use]
    pub fn encode(self) -> Vec<u8> {
        // Plain data: encoding it cannot fail.
        bmux_plugin_sdk::encode_service_message(&self).unwrap_or_default()
    }

    /// A request payload: `None` for an empty one (a version 1 client) or one that is not a
    /// hello, which is read as version 1 too.
    #[must_use]
    pub fn decode(payload: &[u8]) -> Option<Self> {
        if payload.is_empty() {
            return None;
        }
        bmux_plugin_sdk::decode_service_message(payload).ok()
    }
}

/// Every picture draw a publication carries, to change.
pub fn publication_picture_draws(
    publication: &mut PluginSurfacePublication,
) -> impl Iterator<Item = &mut bmux_presentation_scene::picture::PictureDraw> {
    publication
        .changes
        .iter_mut()
        .flat_map(
            |change| -> Box<dyn Iterator<Item = &mut crate::RenderSceneItem>> {
                match change {
                    PluginSurfaceChange::Upsert(surface) => Box::new(surface.items.iter_mut()),
                    PluginSurfaceChange::Patch(patch) => {
                        Box::new(patch.items.iter_mut().filter_map(|change| match change {
                            PluginSurfaceItemChange::Upsert(item) => Some(item),
                            PluginSurfaceItemChange::Remove(_) => None,
                        }))
                    }
                    PluginSurfaceChange::Remove { .. } => Box::new(std::iter::empty()),
                }
            },
        )
        .filter_map(|item| match &mut item.item {
            crate::RenderLayerItem::Picture(draw) => Some(&mut **draw),
            _ => None,
        })
}

/// Every picture draw of `surfaces`, to change.
pub fn surface_picture_draws(
    surfaces: &mut [PluginSurface],
) -> impl Iterator<Item = &mut bmux_presentation_scene::picture::PictureDraw> {
    surfaces
        .iter_mut()
        .flat_map(|surface| surface.items.iter_mut())
        .filter_map(|item| match &mut item.item {
            crate::RenderLayerItem::Picture(draw) => Some(&mut **draw),
            _ => None,
        })
}

/// The stream a plugin publishes the output of the terminals it drives on
/// ([`crate::EmbedSource::Output`] embeds), as [`TerminalBytes`] frames.
#[must_use]
pub fn terminal_output_kind(plugin_id: &str) -> String {
    format!("{plugin_id}/terminal-output")
}

/// Where attach clients send input for a stream's content (the keys typed
/// into a terminal a plugin drives), as [`TerminalBytes`] frames.
#[must_use]
pub fn stream_input_kind(stream: &str) -> String {
    format!("{stream}/input")
}

/// Bytes for one terminal a plugin drives: its output on
/// [`terminal_output_kind`], or input typed into it on [`stream_input_kind`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TerminalBytes {
    /// The embedded content the bytes are for.
    pub content: Uuid,
    #[serde(with = "bmux_codec::serde_bytes_vec")]
    pub data: Vec<u8>,
}

/// One frame of a plugin's presentation stream: the whole presentation, or
/// only what changed since the frame before it.
///
/// Frames are encoded with the service codec and delivered in order. A client
/// applies `Changes` only on top of the frame with the previous `sequence` in
/// the same `epoch`; otherwise it asks for a resync (on
/// [`presentation_resync_kind`]) and waits for the next `Snapshot`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PresentationFrame {
    /// New each time the publisher starts.
    pub epoch: u64,
    /// Counts frames within an epoch, from 1.
    pub sequence: u64,
    pub body: PresentationFrameBody,
}

/// What a [`PresentationFrame`] carries.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PresentationFrameBody {
    /// The whole presentation: what a client starts from.
    Snapshot(PublishedPresentation),
    /// What changed: the layout requests when they changed, and the surfaces'
    /// change set.
    Changes {
        layouts: Option<Vec<crate::layout::PluginLayoutRequest>>,
        publication: PluginSurfacePublication,
    },
}

/// A plugin's complete presentation, published as retained state.
///
/// It is published on [`presentation_event_kind`] and forwarded to every
/// attach client, which lowers it into the same layout and surface registries
/// in-process presentations use. Layout ids and surfaces must be owned by the
/// publishing plugin.
///
/// Input on a published region is delivered by invoking the region's
/// endpoint with the event encoded as a service message
/// (`bmux_plugin_sdk::encode_service_message(&AttachInputEvent)`); the service
/// returns an `AttachInputResult`. Pointer moves are not forwarded (enter and
/// leave are). The plugin reacts by publishing a new presentation.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PublishedPresentation {
    pub revision: u64,
    #[serde(default)]
    pub layouts: Vec<crate::layout::PluginLayoutRequest>,
    #[serde(default)]
    pub surfaces: Vec<PluginSurface>,
    /// Where the UI takes input that names no region: attach clients send it
    /// the space they allocate its layouts (an `allocation` event), since a
    /// UI outside the attach client cannot read them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<crate::AttachInputEndpoint>,
}

/// The retained id of `owner`'s surface `local`: a name-based (version 8) UUID of
/// both, stable across runs and hosts.
fn derived_retained_id(owner: &str, local: &str) -> Uuid {
    let mut input = Vec::with_capacity(owner.len() + local.len() + 16);
    input.extend_from_slice(b"bmux.surface\0");
    input.extend_from_slice(owner.as_bytes());
    input.push(0);
    input.extend_from_slice(local.as_bytes());
    let digest = switchy_digest::sha256(&input);
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_u128(u128::from_be_bytes(bytes))
}

/// An incremental publication: changes to an owner's retained surfaces.
///
/// They are applied together on top of what the owner last published
/// ([`PluginSurfaceRegistry::apply`]). Only the surfaces it names are rebuilt
/// and validated; every other surface is kept as it is, shared.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PluginSurfacePublication {
    pub changes: Vec<PluginSurfaceChange>,
}

impl PluginSurfacePublication {
    #[must_use]
    pub const fn new(changes: Vec<PluginSurfaceChange>) -> Self {
        Self { changes }
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }
}

/// One change to one of an owner's surfaces, named by its owner-local id.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PluginSurfaceChange {
    /// Add the surface, or replace the one with its local id (keeping its place
    /// in the owner's order).
    Upsert(PluginSurface),
    /// Take the surface down.
    Remove { local_id: String },
    /// Change parts of a surface, leaving the rest as published.
    Patch(PluginSurfacePatch),
}

/// The parts of one surface a [`PluginSurfaceChange::Patch`] replaces.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PluginSurfacePatch {
    pub local_id: String,
    /// Replace the plain ops.
    #[serde(default)]
    pub ops: Option<Vec<RenderOp>>,
    /// Keyed items to add, replace (by key) or remove.
    #[serde(default)]
    pub items: Vec<PluginSurfaceItemChange>,
    /// Replace the interactive regions.
    #[serde(default)]
    pub interactive_regions: Option<Vec<PluginSurfaceRegion>>,
    /// Replace the metadata (`Some(None)` removes it).
    #[serde(default)]
    pub metadata: Option<Option<PluginSurfaceMetadata>>,
    #[serde(default)]
    pub visible: Option<bool>,
    /// Replace the text cursor (`Some(None)` hides it).
    #[serde(default)]
    pub text_cursor: Option<Option<PluginSurfaceTextCursor>>,
    /// Links to add, for styles in the patch the surface does not carry yet. Those no style
    /// names once it is applied are dropped, so one that comes back is sent again.
    #[serde(default, skip_serializing_if = "RenderLinks::is_empty")]
    pub links: RenderLinks,
}

/// A keyed item added, replaced or removed by a patch.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PluginSurfaceItemChange {
    Upsert(crate::RenderSceneItem),
    Remove(crate::RenderSceneItemKey),
}

impl PluginSurfacePatch {
    fn apply_to(self, surface: &mut PluginSurface) {
        if let Some(ops) = self.ops {
            surface.ops = ops;
        }
        for change in self.items {
            match change {
                PluginSurfaceItemChange::Upsert(item) => {
                    match surface
                        .items
                        .iter_mut()
                        .find(|current| current.key == item.key)
                    {
                        Some(current) => *current = item,
                        None => surface.items.push(item),
                    }
                }
                PluginSurfaceItemChange::Remove(key) => {
                    surface.items.retain(|current| current.key != key);
                }
            }
        }
        if !self.links.is_empty() {
            // Room for the new ones: what the patch no longer names goes first.
            let mut links = std::mem::take(&mut surface.links);
            links.retain_named(surface.painting());
            let refused = links.join(&self.links);
            if !refused.is_empty() {
                surface.unlink(&refused);
            }
            surface.links = links;
        }
        if let Some(regions) = self.interactive_regions {
            surface.accepts_input = surface.accepts_input || !regions.is_empty();
            surface.interactive_regions = regions;
        }
        if let Some(metadata) = self.metadata {
            surface.metadata = metadata;
        }
        if let Some(visible) = self.visible {
            surface.visible = visible;
        }
        if let Some(text_cursor) = self.text_cursor {
            surface.text_cursor = text_cursor;
        }
    }
}

/// Atomic owner-scoped replacement of independent surfaces.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PluginSurfaceSnapshot {
    pub revision: u64,
    pub surfaces: Vec<PluginSurface>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginSurfacePublishOutcome {
    Applied,
    Unchanged,
    Stale,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginSurfacePublishError {
    EmptyOwner,
    TooManySurfaces {
        count: usize,
        maximum: usize,
    },
    TooManyRetainedItems {
        id: PluginSurfaceId,
        count: usize,
        maximum: usize,
    },
    TextTooLong {
        id: PluginSurfaceId,
        bytes: usize,
        maximum: usize,
    },
    SnapshotTooLarge {
        bytes: usize,
        maximum: usize,
    },
    OwnerMismatch {
        id: PluginSurfaceId,
    },
    DuplicateId {
        id: PluginSurfaceId,
    },
    DuplicateRetainedId {
        retained_id: Uuid,
    },
    EmptyRegionId {
        id: PluginSurfaceId,
    },
    DuplicateRegionId {
        id: PluginSurfaceId,
        local_id: String,
    },
    RegionsWithoutInput {
        id: PluginSurfaceId,
    },
    SurfaceRevisionMismatch {
        id: PluginSurfaceId,
        surface_revision: u64,
        snapshot_revision: u64,
    },
    UpdateTooFrequent {
        minimum_interval_ms: u64,
    },
    ForeignLayoutTarget {
        id: PluginLayoutId,
    },
    ConflictingRevision,
    /// A patch or removal names no surface the owner has.
    UnknownSurface {
        local_id: String,
    },
    InvalidMetadata {
        id: PluginSurfaceId,
    },
    /// A cell block whose cell count does not match its size.
    MalformedCells {
        id: PluginSurfaceId,
    },
    /// An attached overlay naming no surface of the same snapshot.
    UnknownAttachTarget {
        id: PluginSurfaceId,
        surface: String,
    },
    /// Two items of one surface share a key.
    DuplicateItemKey {
        id: PluginSurfaceId,
        key: String,
    },
    /// Terminal graphics on a surface that is not attached to a pane.
    GraphicsNeedPaneTarget {
        id: PluginSurfaceId,
    },
    /// Embedded content on a surface attached to a pane: content is composed
    /// beside panes, not inside one.
    EmbedInPane {
        id: PluginSurfaceId,
    },
    /// A picture draw over the bounds a receiver accepts, or malformed.
    InvalidPictureDraw {
        id: PluginSurfaceId,
        error: bmux_presentation_scene::picture::PictureDrawError,
    },
    /// More picture draws on one surface than
    /// [`bmux_presentation_scene::picture::MAX_SURFACE_PICTURE_DRAWS`].
    TooManyPictureDraws {
        id: PluginSurfaceId,
        count: usize,
    },
    /// An owner's surfaces draw more distinct pictures, or more picture cells, than a
    /// [`bmux_presentation_scene::picture::PictureBudget`] admits.
    PicturesOverBudget,
    /// A surface for an embedding host's box published where the attach client
    /// would place it.
    EmbeddedTargetOnScreen {
        id: PluginSurfaceId,
    },
    /// A surface given to an embedding host that targets the attach client's screen.
    NotEmbedded {
        id: PluginSurfaceId,
    },
}

impl std::fmt::Display for PluginSurfacePublishError {
    #[allow(clippy::too_many_lines)] // One message per rejection, in one match.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyOwner => formatter.write_str("plugin surface owner must not be empty"),
            Self::TooManySurfaces { count, maximum } => write!(
                formatter,
                "plugin surface snapshot has {count} surfaces; maximum is {maximum}"
            ),
            Self::TooManyRetainedItems { id, count, maximum } => write!(
                formatter,
                "surface '{}:{}' has {count} retained items; maximum is {maximum}",
                id.owner_plugin_id, id.local_id
            ),
            Self::TextTooLong { id, bytes, maximum } => write!(
                formatter,
                "surface '{}:{}' contains a {bytes}-byte text item; maximum is {maximum}",
                id.owner_plugin_id, id.local_id
            ),
            Self::SnapshotTooLarge { bytes, maximum } => write!(
                formatter,
                "plugin surface snapshot is {bytes} bytes; maximum is {maximum}"
            ),
            Self::OwnerMismatch { id } => write!(
                formatter,
                "surface '{}:{}' does not belong to the publishing owner",
                id.owner_plugin_id, id.local_id
            ),
            Self::DuplicateId { id } => write!(
                formatter,
                "surface identity '{}:{}' is duplicated",
                id.owner_plugin_id, id.local_id
            ),
            Self::DuplicateRetainedId { retained_id } => {
                write!(
                    formatter,
                    "retained compositor id {retained_id} is already owned"
                )
            }
            Self::EmptyRegionId { id } => write!(
                formatter,
                "surface '{}:{}' contains an empty input region id",
                id.owner_plugin_id, id.local_id
            ),
            Self::DuplicateRegionId { id, local_id } => write!(
                formatter,
                "surface '{}:{}' duplicates input region id '{local_id}'",
                id.owner_plugin_id, id.local_id
            ),
            Self::RegionsWithoutInput { id } => write!(
                formatter,
                "surface '{}:{}' publishes regions while input is disabled",
                id.owner_plugin_id, id.local_id
            ),
            Self::SurfaceRevisionMismatch {
                id,
                surface_revision,
                snapshot_revision,
            } => write!(
                formatter,
                "surface '{}:{}' revision {surface_revision} does not match snapshot revision {snapshot_revision}",
                id.owner_plugin_id, id.local_id
            ),
            Self::UpdateTooFrequent {
                minimum_interval_ms,
            } => write!(
                formatter,
                "plugin surface update arrived before the {minimum_interval_ms}ms minimum interval"
            ),
            Self::ForeignLayoutTarget { id } => write!(
                formatter,
                "layout target '{}:{}' belongs to another owner",
                id.owner_plugin_id, id.local_id
            ),
            Self::InvalidMetadata { id } => {
                write!(formatter, "invalid caller metadata for {}", id.local_id)
            }
            Self::MalformedCells { id } => {
                write!(formatter, "malformed cell block in {}", id.local_id)
            }
            Self::UnknownAttachTarget { id, surface } => write!(
                formatter,
                "{} is attached to unknown surface {surface}",
                id.local_id
            ),
            Self::DuplicateItemKey { id, key } => {
                write!(formatter, "{} has two items keyed {key}", id.local_id)
            }
            Self::GraphicsNeedPaneTarget { id } => write!(
                formatter,
                "{} draws terminal graphics but is not attached to a pane",
                id.local_id
            ),
            Self::EmbedInPane { id } => write!(
                formatter,
                "{} embeds content but is attached to a pane",
                id.local_id
            ),
            Self::InvalidPictureDraw { id, error } => {
                write!(formatter, "{}: {error}", id.local_id)
            }
            Self::TooManyPictureDraws { id, count } => write!(
                formatter,
                "{} draws {count} pictures (maximum {})",
                id.local_id,
                bmux_presentation_scene::picture::MAX_SURFACE_PICTURE_DRAWS
            ),
            Self::PicturesOverBudget => {
                formatter.write_str("surfaces draw more pictures than one publisher may")
            }
            Self::EmbeddedTargetOnScreen { id } => {
                write!(formatter, "{} targets an embedding host's box", id.local_id)
            }
            Self::NotEmbedded { id } => {
                write!(formatter, "{} targets the attach screen", id.local_id)
            }
            Self::ConflictingRevision => {
                formatter.write_str("surface revision conflicts with retained owner state")
            }
            Self::UnknownSurface { local_id } => {
                write!(formatter, "no surface '{local_id}' to change")
            }
        }
    }
}

impl std::error::Error for PluginSurfacePublishError {}

/// One owner's retained surfaces, each stored once and shared with readers,
/// with the retained bytes each accounts for (so a change set re-counts only
/// what it changes).
#[derive(Debug, Clone)]
struct StoredSnapshot {
    revision: u64,
    surfaces: Vec<switchy_thread::sync::Arc<PluginSurface>>,
    bytes: Vec<usize>,
}

impl StoredSnapshot {
    fn new(snapshot: PluginSurfaceSnapshot, bytes: Vec<usize>) -> Self {
        debug_assert_eq!(snapshot.surfaces.len(), bytes.len());
        Self {
            revision: snapshot.revision,
            surfaces: snapshot
                .surfaces
                .into_iter()
                .map(switchy_thread::sync::Arc::new)
                .collect(),
            bytes,
        }
    }

    /// Whether this is `snapshot`, surface for surface.
    fn equals(&self, snapshot: &PluginSurfaceSnapshot) -> bool {
        self.revision == snapshot.revision && self.has_surfaces(snapshot)
    }

    /// Whether this holds `snapshot`'s surfaces (revisions included).
    fn has_surfaces(&self, snapshot: &PluginSurfaceSnapshot) -> bool {
        self.surfaces.len() == snapshot.surfaces.len()
            && self
                .surfaces
                .iter()
                .zip(&snapshot.surfaces)
                .all(|(stored, surface)| **stored == *surface)
    }

    fn snapshot(&self) -> PluginSurfaceSnapshot {
        PluginSurfaceSnapshot {
            revision: self.revision,
            surfaces: self
                .surfaces
                .iter()
                .map(|surface| PluginSurface::clone(surface))
                .collect(),
        }
    }
}

/// The registry's state: each owner's surfaces, and which owner holds each retained id.
#[derive(Debug, Default)]
struct RegistryState {
    owners: BTreeMap<String, StoredSnapshot>,
    retained_owners: BTreeMap<Uuid, String>,
}

impl RegistryState {
    /// The first of `snapshot`'s retained ids another owner holds.
    fn foreign_retained_id(&self, owner: &str, snapshot: &PluginSurfaceSnapshot) -> Option<Uuid> {
        snapshot
            .surfaces
            .iter()
            .map(|surface| surface.id.retained_id)
            .find(|id| {
                self.retained_owners
                    .get(id)
                    .is_some_and(|holder| holder != owner)
            })
    }

    fn insert(&mut self, owner: &str, stored: StoredSnapshot) {
        self.remove(owner);
        for surface in &stored.surfaces {
            self.retained_owners
                .insert(surface.id.retained_id, owner.to_owned());
        }
        self.owners.insert(owner.to_owned(), stored);
    }

    fn remove(&mut self, owner: &str) -> bool {
        let Some(stored) = self.owners.remove(owner) else {
            return false;
        };
        for surface in &stored.surfaces {
            self.retained_owners.remove(&surface.id.retained_id);
        }
        true
    }
}

/// Thread-safe retained surface snapshots keyed by plugin owner.
///
/// Each surface is stored once, behind an `Arc` that readers share
/// ([`Self::surface_arcs`]): publishing and reading copy no surface.
/// Validation runs before the registry's lock is taken.
#[derive(Debug)]
pub struct PluginSurfaceRegistry {
    maximum_surfaces_per_owner: usize,
    maximum_retained_items_per_surface: usize,
    maximum_text_bytes: usize,
    maximum_snapshot_bytes: usize,
    state: RwLock<RegistryState>,
    revision_tx: switchy_async::sync::watch::Sender<u64>,
    /// The revision `revision_tx` holds, mirrored so reading it takes no lock.
    revision: AtomicU64,
}

/// What publishing applied: the outcome and the owner's revision after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PluginSurfacePublished {
    pub outcome: PluginSurfacePublishOutcome,
    /// The owner's revision once published: the one published, or the one
    /// it was rebased to.
    pub revision: u64,
}

/// A rejected publication, handed back so the producer can publish a
/// reduced one without having kept a copy.
pub struct PluginSurfacePublishRejected {
    pub error: PluginSurfacePublishError,
    pub snapshot: PluginSurfaceSnapshot,
}

impl std::fmt::Debug for PluginSurfacePublishRejected {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&self.error, formatter)
    }
}

impl std::fmt::Display for PluginSurfacePublishRejected {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.error, formatter)
    }
}

impl std::error::Error for PluginSurfacePublishRejected {}

/// Owner-bound retained surface publisher.
///
/// Dropping the publisher removes all retained surfaces for its owner, making
/// cleanup the default for in-process plugin companions.
#[derive(Debug)]
pub struct PluginSurfacePublisher<'a> {
    registry: &'a PluginSurfaceRegistry,
    owner_plugin_id: String,
    minimum_interval: Duration,
    last_applied: Mutex<Option<Instant>>,
}

impl PluginSurfacePublisher<'_> {
    /// Replace this owner's complete retained surface snapshot.
    ///
    /// # Errors
    ///
    /// Returns the same validation and revision failures as
    /// [`PluginSurfaceRegistry::publish`].
    pub fn publish(
        &self,
        snapshot: PluginSurfaceSnapshot,
    ) -> Result<PluginSurfacePublishOutcome, PluginSurfacePublishError> {
        let mut last_applied = self
            .last_applied
            .lock()
            .map_err(|_| PluginSurfacePublishError::ConflictingRevision)?;
        if last_applied.is_some_and(|last| last.elapsed() < self.minimum_interval) {
            return Err(PluginSurfacePublishError::UpdateTooFrequent {
                minimum_interval_ms: u64::try_from(self.minimum_interval.as_millis())
                    .unwrap_or(u64::MAX),
            });
        }
        let outcome = self.registry.publish(&self.owner_plugin_id, snapshot)?;
        if outcome == PluginSurfacePublishOutcome::Applied {
            *last_applied = Some(Instant::now());
        }
        drop(last_applied);
        Ok(outcome)
    }
}

impl Drop for PluginSurfacePublisher<'_> {
    fn drop(&mut self) {
        self.registry.remove_owner(&self.owner_plugin_id);
    }
}

impl PluginSurfaceRegistry {
    #[must_use]
    pub fn new(maximum_surfaces_per_owner: usize) -> Self {
        Self::with_limits(
            maximum_surfaces_per_owner,
            4_096,
            64 * 1_024,
            4 * 1_024 * 1_024,
        )
    }

    #[must_use]
    pub fn with_limits(
        maximum_surfaces_per_owner: usize,
        maximum_retained_items_per_surface: usize,
        maximum_text_bytes: usize,
        maximum_snapshot_bytes: usize,
    ) -> Self {
        let (revision_tx, _) = switchy_async::sync::watch::channel(0);
        Self {
            maximum_surfaces_per_owner,
            maximum_retained_items_per_surface,
            maximum_text_bytes,
            maximum_snapshot_bytes,
            state: RwLock::new(RegistryState::default()),
            revision_tx,
            revision: AtomicU64::new(0),
        }
    }

    /// Create an owner-bound publisher that cleans up retained state on drop.
    #[must_use]
    pub fn publisher(&self, owner_plugin_id: impl Into<String>) -> PluginSurfacePublisher<'_> {
        self.rate_limited_publisher(owner_plugin_id, Duration::ZERO)
    }

    /// Create an owner-bound publisher with a minimum applied-update interval.
    #[must_use]
    pub fn rate_limited_publisher(
        &self,
        owner_plugin_id: impl Into<String>,
        minimum_interval: Duration,
    ) -> PluginSurfacePublisher<'_> {
        PluginSurfacePublisher {
            registry: self,
            owner_plugin_id: owner_plugin_id.into(),
            minimum_interval,
            last_applied: Mutex::new(None),
        }
    }

    fn validate(
        &self,
        owner_plugin_id: &str,
        snapshot: &PluginSurfaceSnapshot,
    ) -> Result<Vec<usize>, PluginSurfacePublishError> {
        validate_snapshot(
            owner_plugin_id,
            snapshot,
            self.maximum_surfaces_per_owner,
            self.maximum_retained_items_per_surface,
            self.maximum_text_bytes,
            self.maximum_snapshot_bytes,
        )
    }

    /// Replace all retained surfaces owned by `owner_plugin_id`.
    ///
    /// # Errors
    ///
    /// Returns ownership, identity, resource-limit, or revision validation
    /// failures. A poisoned lock is reported as a conflicting revision.
    pub fn publish(
        &self,
        owner_plugin_id: &str,
        mut snapshot: PluginSurfaceSnapshot,
    ) -> Result<PluginSurfacePublishOutcome, PluginSurfacePublishError> {
        snapshot
            .surfaces
            .iter_mut()
            .for_each(PluginSurface::settle_links);
        let bytes = self.validate(owner_plugin_id, &snapshot)?;
        let mut state = self
            .state
            .write()
            .map_err(|_| PluginSurfacePublishError::ConflictingRevision)?;
        if let Some(current) = state.owners.get(owner_plugin_id) {
            if snapshot.revision < current.revision {
                return Ok(PluginSurfacePublishOutcome::Stale);
            }
            if snapshot.revision == current.revision {
                return if current.has_surfaces(&snapshot) {
                    Ok(PluginSurfacePublishOutcome::Unchanged)
                } else {
                    Err(PluginSurfacePublishError::ConflictingRevision)
                };
            }
        }
        if let Some(retained_id) = state.foreign_retained_id(owner_plugin_id, &snapshot) {
            return Err(PluginSurfacePublishError::DuplicateRetainedId { retained_id });
        }
        state.insert(owner_plugin_id, StoredSnapshot::new(snapshot, bytes));
        drop(state);
        self.notify_changed();
        Ok(PluginSurfacePublishOutcome::Applied)
    }

    /// Publish a complete owner snapshot, advancing its revision atomically when
    /// another producer for the same in-process companion has already moved it
    /// forward. Returns the revision applied, so producers need not read it back.
    ///
    /// # Errors
    ///
    /// Returns the same ownership, identity, and resource-limit failures as
    /// [`Self::publish`], with the rejected snapshot.
    pub fn publish_advancing(
        &self,
        owner_plugin_id: &str,
        mut snapshot: PluginSurfaceSnapshot,
    ) -> Result<PluginSurfacePublished, PluginSurfacePublishRejected> {
        snapshot
            .surfaces
            .iter_mut()
            .for_each(PluginSurface::settle_links);
        // Admit the producer's original revision and source ranges before rebasing
        // freshness. Advancing cannot turn invalid source metadata into valid input,
        // and rebasing moves every revision together, so the rebased snapshot is
        // valid too.
        let bytes = match self.validate(owner_plugin_id, &snapshot) {
            Ok(bytes) => bytes,
            Err(error) => return Err(PluginSurfacePublishRejected { error, snapshot }),
        };
        let Ok(mut state) = self.state.write() else {
            return Err(PluginSurfacePublishRejected {
                error: PluginSurfacePublishError::ConflictingRevision,
                snapshot,
            });
        };
        if let Some(current) = state.owners.get(owner_plugin_id) {
            if current.equals(&snapshot) {
                return Ok(PluginSurfacePublished {
                    outcome: PluginSurfacePublishOutcome::Unchanged,
                    revision: current.revision,
                });
            }
            if snapshot.revision <= current.revision {
                rebase(&mut snapshot, current.revision.saturating_add(1).max(1));
            }
        }
        if let Some(retained_id) = state.foreign_retained_id(owner_plugin_id, &snapshot) {
            return Err(PluginSurfacePublishRejected {
                error: PluginSurfacePublishError::DuplicateRetainedId { retained_id },
                snapshot,
            });
        }
        let revision = snapshot.revision;
        state.insert(owner_plugin_id, StoredSnapshot::new(snapshot, bytes));
        drop(state);
        self.notify_changed();
        Ok(PluginSurfacePublished {
            outcome: PluginSurfacePublishOutcome::Applied,
            revision,
        })
    }

    /// Apply an incremental publication on top of the owner's surfaces, as one
    /// new revision. Changed surfaces take that revision; unchanged ones keep
    /// theirs and stay shared. Only changed surfaces are validated, so the work
    /// under the lock is proportional to the change, not to the owner.
    ///
    /// # Errors
    ///
    /// Returns the per-surface validation failures of [`Self::publish`], owner
    /// limits for the result, and [`PluginSurfacePublishError::UnknownSurface`]
    /// for a patch or removal naming no surface.
    pub fn apply(
        &self,
        owner_plugin_id: &str,
        publication: PluginSurfacePublication,
    ) -> Result<PluginSurfacePublished, PluginSurfacePublishError> {
        if owner_plugin_id.is_empty() {
            return Err(PluginSurfacePublishError::EmptyOwner);
        }
        let mut state = self
            .state
            .write()
            .map_err(|_| PluginSurfacePublishError::ConflictingRevision)?;
        let base = state.owners.get(owner_plugin_id).cloned();
        if publication.is_empty() {
            return Ok(PluginSurfacePublished {
                outcome: PluginSurfacePublishOutcome::Unchanged,
                revision: base.map_or(0, |stored| stored.revision),
            });
        }
        let next = self.applied(owner_plugin_id, base, publication)?;
        if let Some(retained_id) = next
            .surfaces
            .iter()
            .map(|surface| surface.id.retained_id)
            .find(|id| {
                state
                    .retained_owners
                    .get(id)
                    .is_some_and(|holder| holder != owner_plugin_id)
            })
        {
            return Err(PluginSurfacePublishError::DuplicateRetainedId { retained_id });
        }
        let revision = next.revision;
        state.insert(owner_plugin_id, next);
        drop(state);
        self.notify_changed();
        Ok(PluginSurfacePublished {
            outcome: PluginSurfacePublishOutcome::Applied,
            revision,
        })
    }

    /// `publication` applied on `base`, its changed surfaces validated.
    fn applied(
        &self,
        owner: &str,
        base: Option<StoredSnapshot>,
        publication: PluginSurfacePublication,
    ) -> Result<StoredSnapshot, PluginSurfacePublishError> {
        let mut next = base.unwrap_or(StoredSnapshot {
            revision: 0,
            surfaces: Vec::new(),
            bytes: Vec::new(),
        });
        next.revision = next.revision.saturating_add(1).max(1);
        let revision = next.revision;
        let position = |next: &StoredSnapshot, local: &str| {
            next.surfaces
                .iter()
                .position(|surface| surface.id.local_id == local)
        };
        let mut changed = BTreeSet::new();
        for change in publication.changes {
            match change {
                PluginSurfaceChange::Upsert(mut surface) => {
                    stamp(&mut surface, revision);
                    changed.insert(surface.id.local_id.clone());
                    if let Some(index) = position(&next, &surface.id.local_id) {
                        next.surfaces[index] = switchy_thread::sync::Arc::new(surface);
                    } else {
                        next.surfaces.push(switchy_thread::sync::Arc::new(surface));
                        next.bytes.push(0);
                    }
                }
                PluginSurfaceChange::Remove { local_id } => {
                    let index = position(&next, &local_id)
                        .ok_or(PluginSurfacePublishError::UnknownSurface { local_id })?;
                    next.surfaces.remove(index);
                    next.bytes.remove(index);
                }
                PluginSurfaceChange::Patch(patch) => {
                    let index = position(&next, &patch.local_id).ok_or_else(|| {
                        PluginSurfacePublishError::UnknownSurface {
                            local_id: patch.local_id.clone(),
                        }
                    })?;
                    changed.insert(patch.local_id.clone());
                    let surface = switchy_thread::sync::Arc::make_mut(&mut next.surfaces[index]);
                    patch.apply_to(surface);
                    stamp(surface, revision);
                }
            }
        }
        if next.surfaces.len() > self.maximum_surfaces_per_owner {
            return Err(PluginSurfacePublishError::TooManySurfaces {
                count: next.surfaces.len(),
                maximum: self.maximum_surfaces_per_owner,
            });
        }
        for surface in &mut next.surfaces {
            if changed.contains(&surface.id.local_id) {
                switchy_thread::sync::Arc::make_mut(surface).settle_links();
            }
        }
        let mut ids = BTreeSet::new();
        let mut retained_ids = BTreeSet::new();
        for (index, surface) in next.surfaces.iter().enumerate() {
            if !ids.insert(&surface.id) {
                return Err(PluginSurfacePublishError::DuplicateId {
                    id: surface.id.clone(),
                });
            }
            if !retained_ids.insert(surface.id.retained_id) {
                return Err(PluginSurfacePublishError::DuplicateRetainedId {
                    retained_id: surface.id.retained_id,
                });
            }
            if !changed.contains(&surface.id.local_id) {
                continue;
            }
            next.bytes[index] = surface_retained_bytes(
                surface,
                self.maximum_retained_items_per_surface,
                self.maximum_text_bytes,
            )?;
            if surface.id.owner_plugin_id != owner {
                return Err(PluginSurfacePublishError::OwnerMismatch {
                    id: surface.id.clone(),
                });
            }
            validate_surface_regions(surface)?;
            validate_surface_target(SurfaceHost::Screen, owner, surface, |target| {
                next.surfaces
                    .iter()
                    .any(|candidate| candidate.id.local_id == target)
            })?;
        }
        let total = next
            .bytes
            .iter()
            .fold(0_usize, |sum, bytes| sum.saturating_add(*bytes));
        if total > self.maximum_snapshot_bytes {
            return Err(PluginSurfacePublishError::SnapshotTooLarge {
                bytes: total,
                maximum: self.maximum_snapshot_bytes,
            });
        }
        validate_owner_pictures(&next.surfaces)?;
        Ok(next)
    }

    pub fn remove_owner(&self, owner_plugin_id: &str) -> bool {
        let removed = self
            .state
            .write()
            .is_ok_and(|mut state| state.remove(owner_plugin_id));
        if removed {
            self.notify_changed();
        }
        removed
    }

    pub fn clear(&self) -> usize {
        let removed = self.state.write().map_or(0, |mut state| {
            let count = state.owners.len();
            *state = RegistryState::default();
            count
        });
        if removed > 0 {
            self.notify_changed();
        }
        removed
    }

    /// Return one owner's current retained snapshot for hydration/debugging.
    /// This copies every surface; [`Self::owner_revision`] and
    /// [`Self::surface_arcs`] do not.
    #[must_use]
    pub fn owner_snapshot(&self, owner_plugin_id: &str) -> Option<PluginSurfaceSnapshot> {
        self.state.read().ok().and_then(|state| {
            state
                .owners
                .get(owner_plugin_id)
                .map(StoredSnapshot::snapshot)
        })
    }

    /// One owner's current revision and shared handles to its surfaces.
    #[must_use]
    pub fn owner_surface_arcs(
        &self,
        owner_plugin_id: &str,
    ) -> Option<(u64, Vec<switchy_thread::sync::Arc<PluginSurface>>)> {
        self.state.read().ok().and_then(|state| {
            state
                .owners
                .get(owner_plugin_id)
                .map(|stored| (stored.revision, stored.surfaces.clone()))
        })
    }

    /// One owner's current revision.
    #[must_use]
    pub fn owner_revision(&self, owner_plugin_id: &str) -> Option<u64> {
        self.state.read().ok().and_then(|state| {
            state
                .owners
                .get(owner_plugin_id)
                .map(|stored| stored.revision)
        })
    }

    /// Every retained surface, copied. Prefer [`Self::surface_arcs`].
    #[must_use]
    pub fn surfaces(&self) -> Vec<PluginSurface> {
        self.surface_arcs()
            .iter()
            .map(|surface| PluginSurface::clone(surface))
            .collect()
    }

    /// Return shared handles to all currently retained surfaces without deep-cloning payloads.
    #[must_use]
    pub fn surface_arcs(&self) -> Vec<switchy_thread::sync::Arc<PluginSurface>> {
        self.state.read().map_or_default(|state| {
            state
                .owners
                .values()
                .flat_map(|stored| stored.surfaces.iter().cloned())
                .collect()
        })
    }

    #[must_use]
    pub fn subscribe(&self) -> switchy_async::sync::watch::Receiver<u64> {
        self.revision_tx.subscribe()
    }

    /// The revision [`Self::subscribe`] reports, read without subscribing or locking: a receiver
    /// made only to read it wakes the sender's waiters when it drops.
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    fn notify_changed(&self) {
        self.revision_tx.send_modify(|revision| {
            *revision = revision.wrapping_add(1);
            self.revision.store(*revision, Ordering::Release);
        });
    }
}

/// Move `snapshot` and everything in it that carries its revision to `revision`.
fn rebase(snapshot: &mut PluginSurfaceSnapshot, revision: u64) {
    snapshot.revision = revision;
    for surface in &mut snapshot.surfaces {
        stamp(surface, revision);
    }
}

/// Move `surface` and its selection metadata to `revision`.
fn stamp(surface: &mut PluginSurface, revision: u64) {
    surface.revision = revision;
    if let Some(metadata) = &mut surface.metadata
        && let Some(selection) = metadata.selection.take()
    {
        let mut rebased = bmux_tui::selection::SelectionScene::new();
        for scope in selection.scopes() {
            let mut scope = scope.clone();
            scope.revision = revision;
            rebased.push_scope(scope);
        }
        for fragment in selection.fragments() {
            let mut fragment = fragment.clone();
            fragment.revision = revision;
            rebased.push_fragment(fragment);
        }
        metadata.selection = Some(rebased);
    }
}

/// Which host a snapshot is validated for: the attach client's screen, or an
/// embedding host's box.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SurfaceHost {
    Screen,
    Embedded,
}

fn validate_snapshot(
    owner_plugin_id: &str,
    snapshot: &PluginSurfaceSnapshot,
    maximum_surfaces_per_owner: usize,
    maximum_retained_items_per_surface: usize,
    maximum_text_bytes: usize,
    maximum_snapshot_bytes: usize,
) -> Result<Vec<usize>, PluginSurfacePublishError> {
    validate_snapshot_for(
        SurfaceHost::Screen,
        owner_plugin_id,
        snapshot,
        maximum_surfaces_per_owner,
        maximum_retained_items_per_surface,
        maximum_text_bytes,
        maximum_snapshot_bytes,
    )
}

pub(crate) fn validate_snapshot_for(
    host: SurfaceHost,
    owner_plugin_id: &str,
    snapshot: &PluginSurfaceSnapshot,
    maximum_surfaces_per_owner: usize,
    maximum_retained_items_per_surface: usize,
    maximum_text_bytes: usize,
    maximum_snapshot_bytes: usize,
) -> Result<Vec<usize>, PluginSurfacePublishError> {
    if owner_plugin_id.is_empty() {
        return Err(PluginSurfacePublishError::EmptyOwner);
    }
    if snapshot.surfaces.len() > maximum_surfaces_per_owner {
        return Err(PluginSurfacePublishError::TooManySurfaces {
            count: snapshot.surfaces.len(),
            maximum: maximum_surfaces_per_owner,
        });
    }
    let mut ids = BTreeSet::new();
    let mut retained_ids = BTreeSet::new();
    let mut snapshot_bytes = 0_usize;
    let mut surface_bytes = Vec::with_capacity(snapshot.surfaces.len());
    for surface in &snapshot.surfaces {
        if surface.revision != snapshot.revision {
            return Err(PluginSurfacePublishError::SurfaceRevisionMismatch {
                id: surface.id.clone(),
                surface_revision: surface.revision,
                snapshot_revision: snapshot.revision,
            });
        }
        let bytes = surface_retained_bytes(
            surface,
            maximum_retained_items_per_surface,
            maximum_text_bytes,
        )?;
        surface_bytes.push(bytes);
        snapshot_bytes = snapshot_bytes.saturating_add(bytes);
        if snapshot_bytes > maximum_snapshot_bytes {
            return Err(PluginSurfacePublishError::SnapshotTooLarge {
                bytes: snapshot_bytes,
                maximum: maximum_snapshot_bytes,
            });
        }
        if surface.id.owner_plugin_id != owner_plugin_id {
            return Err(PluginSurfacePublishError::OwnerMismatch {
                id: surface.id.clone(),
            });
        }
        if !ids.insert(surface.id.clone()) {
            return Err(PluginSurfacePublishError::DuplicateId {
                id: surface.id.clone(),
            });
        }
        if !retained_ids.insert(surface.id.retained_id) {
            return Err(PluginSurfacePublishError::DuplicateRetainedId {
                retained_id: surface.id.retained_id,
            });
        }
        validate_surface_regions(surface)?;
        validate_surface_target(host, owner_plugin_id, surface, |target| {
            snapshot
                .surfaces
                .iter()
                .any(|candidate| candidate.id.local_id == target)
        })?;
    }
    validate_owner_pictures(&snapshot.surfaces)?;
    Ok(surface_bytes)
}

/// One surface's retained bytes, checking its ops, metadata and items against
/// the per-surface limits.
fn surface_retained_bytes(
    surface: &PluginSurface,
    maximum_retained_items_per_surface: usize,
    maximum_text_bytes: usize,
) -> Result<usize, PluginSurfacePublishError> {
    if surface.ops.len() > maximum_retained_items_per_surface {
        return Err(PluginSurfacePublishError::TooManyRetainedItems {
            id: surface.id.clone(),
            count: surface.ops.len(),
            maximum: maximum_retained_items_per_surface,
        });
    }
    let mut bytes =
        std::mem::size_of::<PluginSurface>().saturating_add(surface.links.retained_bytes());
    for op in &surface.ops {
        bytes = bytes.saturating_add(cell_block_bytes(surface, op)?);
        let text_bytes = render_op_text_bytes(op);
        if text_bytes > maximum_text_bytes {
            return Err(PluginSurfacePublishError::TextTooLong {
                id: surface.id.clone(),
                bytes: text_bytes,
                maximum: maximum_text_bytes,
            });
        }
        bytes = bytes
            .saturating_add(std::mem::size_of::<RenderOp>())
            .saturating_add(text_bytes);
    }
    Ok(bytes
        .saturating_add(validate_surface_metadata(
            surface,
            maximum_retained_items_per_surface,
            maximum_text_bytes,
        )?)
        .saturating_add(validate_surface_items(
            surface,
            maximum_retained_items_per_surface,
            maximum_text_bytes,
        )?))
}

/// Region ids are non-empty and unique, and only surfaces taking input have regions.
fn validate_surface_regions(surface: &PluginSurface) -> Result<(), PluginSurfacePublishError> {
    if surface.accepts_input {
        let mut region_ids = BTreeSet::new();
        for region in &surface.interactive_regions {
            if region.local_id.is_empty() {
                return Err(PluginSurfacePublishError::EmptyRegionId {
                    id: surface.id.clone(),
                });
            }
            if !region_ids.insert(region.local_id.as_str()) {
                return Err(PluginSurfacePublishError::DuplicateRegionId {
                    id: surface.id.clone(),
                    local_id: region.local_id.clone(),
                });
            }
        }
    } else if !surface.interactive_regions.is_empty() {
        return Err(PluginSurfacePublishError::RegionsWithoutInput {
            id: surface.id.clone(),
        });
    }
    Ok(())
}

/// Keyed items: bounded with the ops, keys unique, graphics only on panes and
/// embeds never on them.
/// Returns the retained bytes they account for.
fn validate_surface_items(
    surface: &PluginSurface,
    maximum_items: usize,
    maximum_text_bytes: usize,
) -> Result<usize, PluginSurfacePublishError> {
    let count = surface.ops.len().saturating_add(surface.items.len());
    if count > maximum_items {
        return Err(PluginSurfacePublishError::TooManyRetainedItems {
            id: surface.id.clone(),
            count,
            maximum: maximum_items,
        });
    }
    let pane = matches!(surface.target, PluginSurfaceTarget::Pane { .. });
    let mut keys = BTreeSet::new();
    let mut bytes = 0_usize;
    let mut pictures = 0_usize;
    for item in &surface.items {
        if !keys.insert(&item.key) {
            return Err(PluginSurfacePublishError::DuplicateItemKey {
                id: surface.id.clone(),
                key: item.key.0.clone(),
            });
        }
        bytes = bytes
            .saturating_add(std::mem::size_of::<crate::RenderSceneItem>())
            .saturating_add(item.key.0.len());
        match &item.item {
            crate::RenderLayerItem::Op(op) => {
                let text_bytes = render_op_text_bytes(op);
                if text_bytes > maximum_text_bytes {
                    return Err(PluginSurfacePublishError::TextTooLong {
                        id: surface.id.clone(),
                        bytes: text_bytes,
                        maximum: maximum_text_bytes,
                    });
                }
                bytes = bytes
                    .saturating_add(text_bytes)
                    .saturating_add(cell_block_bytes(surface, op)?);
            }
            crate::RenderLayerItem::Graphic(_) if !pane => {
                return Err(PluginSurfacePublishError::GraphicsNeedPaneTarget {
                    id: surface.id.clone(),
                });
            }
            crate::RenderLayerItem::Embed(_) if pane => {
                return Err(PluginSurfacePublishError::EmbedInPane {
                    id: surface.id.clone(),
                });
            }
            crate::RenderLayerItem::Picture(draw) => {
                pictures += 1;
                let invalid = |error| PluginSurfacePublishError::InvalidPictureDraw {
                    id: surface.id.clone(),
                    error,
                };
                if pictures > bmux_presentation_scene::picture::MAX_SURFACE_PICTURE_DRAWS {
                    return Err(PluginSurfacePublishError::TooManyPictureDraws {
                        id: surface.id.clone(),
                        count: pictures,
                    });
                }
                draw.validate().map_err(invalid)?;
                // The pictures' own cells are bounded per owner, by `validate_owner_pictures`.
                bytes = bytes
                    .saturating_add(draw.shown.len() * std::mem::size_of::<crate::ExtensionRect>());
            }
            crate::RenderLayerItem::Graphic(_) | crate::RenderLayerItem::Embed(_) => {}
        }
    }
    Ok(bytes)
}

/// The distinct pictures all of an owner's surfaces draw fit one
/// [`bmux_presentation_scene::picture::PictureBudget`]: their cells are kept once per picture,
/// apart from the snapshot's byte budget.
fn validate_owner_pictures<'a, S: std::borrow::Borrow<PluginSurface> + 'a>(
    surfaces: impl IntoIterator<Item = &'a S>,
) -> Result<(), PluginSurfacePublishError> {
    let mut budget = bmux_presentation_scene::picture::PictureBudget::default();
    let admitted = surfaces
        .into_iter()
        .flat_map(|surface| &surface.borrow().items)
        .filter_map(|item| match &item.item {
            crate::RenderLayerItem::Picture(draw) => Some(draw),
            _ => None,
        })
        .all(|draw| budget.admit(draw));
    if admitted {
        Ok(())
    } else {
        Err(PluginSurfacePublishError::PicturesOverBudget)
    }
}

/// Layouts must be the owner's own; attachments must name a surface of the
/// same snapshot.
fn validate_surface_target(
    host: SurfaceHost,
    owner_plugin_id: &str,
    surface: &PluginSurface,
    holds_surface: impl Fn(&str) -> bool,
) -> Result<(), PluginSurfacePublishError> {
    let embedded = matches!(surface.target, PluginSurfaceTarget::Embedded);
    match host {
        SurfaceHost::Screen if embedded => {
            return Err(PluginSurfacePublishError::EmbeddedTargetOnScreen {
                id: surface.id.clone(),
            });
        }
        SurfaceHost::Embedded if !embedded => {
            return Err(PluginSurfacePublishError::NotEmbedded {
                id: surface.id.clone(),
            });
        }
        SurfaceHost::Screen | SurfaceHost::Embedded => {}
    }
    match &surface.target {
        PluginSurfaceTarget::Layout(layout_id) if layout_id.owner_plugin_id != owner_plugin_id => {
            Err(PluginSurfacePublishError::ForeignLayoutTarget {
                id: layout_id.clone(),
            })
        }
        PluginSurfaceTarget::Overlay(
            bmux_presentation_scene::scene::OverlayPlacement::Attached {
                surface: target, ..
            },
        ) if !holds_surface(target) => Err(PluginSurfacePublishError::UnknownAttachTarget {
            id: surface.id.clone(),
            surface: target.clone(),
        }),
        _ => Ok(()),
    }
}

fn validate_surface_metadata(
    surface: &PluginSurface,
    maximum_retained_items_per_surface: usize,
    maximum_text_bytes: usize,
) -> Result<usize, PluginSurfacePublishError> {
    let Some(metadata) = &surface.metadata else {
        return Ok(0);
    };
    let selection = metadata.selection.as_ref();
    let count = selection
        .map_or(0, |scene| {
            scene.scopes().len().saturating_add(scene.fragments().len())
        })
        .saturating_add(
            metadata
                .semantics
                .as_ref()
                .map_or(0, |scene| scene.regions().len()),
        )
        .saturating_add(metadata.text.len());
    if count > maximum_retained_items_per_surface {
        return Err(PluginSurfacePublishError::TooManyRetainedItems {
            id: surface.id.clone(),
            count,
            maximum: maximum_retained_items_per_surface,
        });
    }
    if metadata.text.len() > 4096
        || metadata
            .text
            .iter()
            .any(|(id, text)| id.as_str().len() > 960 || text.len() > 65_536)
        || metadata.text.values().map(String::len).sum::<usize>() > 1_048_576
    {
        return Err(PluginSurfacePublishError::InvalidMetadata {
            id: surface.id.clone(),
        });
    }
    if selection.is_some_and(|scene| {
        // Scopes indexed once (the first of an id, as lookups find it), so
        // validation is linear in the scene, not scopes times fragments.
        let mut scopes = BTreeMap::new();
        for scope in scene.scopes() {
            scopes.entry(&scope.id).or_insert(scope);
        }
        scene.validate().is_err()
            || scene.scopes().iter().any(|scope| {
                scope.revision != surface.revision
                    || scope.parent.as_ref().is_some_and(|id| {
                        scopes
                            .get(id)
                            .is_none_or(|parent| scope.area.intersection(parent.area) != scope.area)
                    })
            })
            || scene.fragments().iter().any(|fragment| {
                metadata.text.get(&fragment.content_id).is_none_or(|text| {
                    fragment.revision != surface.revision
                        || scopes.get(&fragment.scope_id).is_none_or(|scope| {
                            fragment.area.intersection(scope.area) != fragment.area
                        })
                        || fragment.source_range.start > fragment.source_range.end
                        || !text.is_char_boundary(fragment.source_range.start)
                        || !text.is_char_boundary(fragment.source_range.end)
                        || fragment.word_range.as_ref().is_some_and(|range| {
                            !text.is_char_boundary(range.start) || !text.is_char_boundary(range.end)
                        })
                        || fragment.line_range.as_ref().is_some_and(|range| {
                            !text.is_char_boundary(range.start) || !text.is_char_boundary(range.end)
                        })
                })
            })
    }) {
        return Err(PluginSurfacePublishError::InvalidMetadata {
            id: surface.id.clone(),
        });
    }
    let bytes = metadata_bytes(metadata);
    if bytes > maximum_text_bytes {
        return Err(PluginSurfacePublishError::TextTooLong {
            id: surface.id.clone(),
            bytes,
            maximum: maximum_text_bytes,
        });
    }
    Ok(bytes.saturating_add(count.saturating_mul(256)))
}

fn metadata_bytes(metadata: &PluginSurfaceMetadata) -> usize {
    let selection = metadata.selection.as_ref();
    metadata
        .text
        .iter()
        .map(|(id, text)| id.as_str().len().saturating_add(text.len()))
        .sum::<usize>()
        .saturating_add(selection.map_or(0, |scene| {
            scene
                .scopes()
                .iter()
                .map(|scope| {
                    scope.id.as_str().len()
                        + scope.parent.as_ref().map_or(0, |id| id.as_str().len())
                })
                .sum::<usize>()
                + scene
                    .fragments()
                    .iter()
                    .map(|fragment| {
                        fragment.id.as_str().len()
                            + fragment.scope_id.as_str().len()
                            + fragment.content_id.as_str().len()
                    })
                    .sum::<usize>()
        }))
        .saturating_add(metadata.semantics.as_ref().map_or(0, |scene| {
            scene
                .regions()
                .iter()
                .map(|region| region.id.len() + region.role.len())
                .sum::<usize>()
        }))
}

/// Retained bytes of a cell block's cells; malformed blocks are rejected.
fn cell_block_bytes(
    surface: &PluginSurface,
    op: &RenderOp,
) -> Result<usize, PluginSurfacePublishError> {
    let RenderOp::Cells(block) = op else {
        return Ok(0);
    };
    if !block.is_well_formed() {
        return Err(PluginSurfacePublishError::MalformedCells {
            id: surface.id.clone(),
        });
    }
    Ok(block
        .cells
        .len()
        .saturating_mul(std::mem::size_of::<bmux_presentation_scene::scene::SceneCell>()))
}

fn render_op_text_bytes(op: &RenderOp) -> usize {
    match op {
        RenderOp::TextRun { text, .. } => text.len(),
        RenderOp::StyledText { spans, .. } => spans.iter().map(|span| span.text.len()).sum(),
        RenderOp::CellGrid { rows, .. } => rows
            .iter()
            .flatten()
            .filter_map(|cell| cell.ch)
            .map(char::len_utf8)
            .sum(),
        RenderOp::Cells(block) => block
            .cells
            .iter()
            .filter_map(|cell| cell.symbol.as_ref())
            .map(|symbol| match symbol {
                bmux_presentation_scene::scene::SceneSymbol::Char(ch) => ch.len_utf8(),
                bmux_presentation_scene::scene::SceneSymbol::Cluster(cluster) => cluster.len(),
            })
            .sum(),
        RenderOp::ClearRect { .. }
        | RenderOp::EraseRowSegment { .. }
        | RenderOp::FillRect { .. }
        | RenderOp::Border { .. } => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RenderStyle;

    /// Stream frames cross the wire with the service codec, surfaces and their
    /// selection metadata included.
    #[test]
    fn presentation_frames_round_trip_through_the_service_codec() {
        let mut surface = PluginSurface::layout(
            PluginSurfaceId::keyed("owner", "panel"),
            1,
            crate::layout::PluginLayoutId::new("owner", "panel"),
            vec![RenderOp::text_run(0, 0, "hello", RenderStyle::new())],
        );
        surface.text_cursor = Some(PluginSurfaceTextCursor { x: 1, y: 0 });
        let frames = [
            PresentationFrame {
                epoch: 7,
                sequence: 1,
                body: PresentationFrameBody::Snapshot(PublishedPresentation {
                    revision: 1,
                    layouts: Vec::new(),
                    surfaces: vec![surface],
                    input: None,
                }),
            },
            PresentationFrame {
                epoch: 7,
                sequence: 2,
                body: PresentationFrameBody::Changes {
                    layouts: None,
                    publication: PluginSurfacePublication::new(vec![PluginSurfaceChange::Patch(
                        PluginSurfacePatch {
                            local_id: "panel".to_owned(),
                            text_cursor: Some(None),
                            ..PluginSurfacePatch::default()
                        },
                    )]),
                },
            },
        ];
        for frame in frames {
            let bytes = bmux_plugin_sdk::encode_service_message(&frame).unwrap();
            let read: PresentationFrame = bmux_plugin_sdk::decode_service_message(&bytes).unwrap();
            assert_eq!(read, frame);
        }
        assert_eq!(presentation_stream_kind("a.b"), "a.b/presentation-stream");
        assert_eq!(
            presentation_resync_kind("a.b"),
            "a.b/presentation-stream/resync"
        );
    }

    /// A producer in another process, or in a separately built library, is asked for frames with
    /// a hello and answers with surfaces: neither can carry a GPU layer, only its fallback.
    #[test]
    fn a_gpu_layer_stays_in_its_process() {
        use super::embedded::EmbeddedSurface;
        use bmux_tui::{
            damage::Damage,
            geometry::Rect,
            gpu_layer::{GpuContextToken, GpuLayer},
            image::{ImageContribution, ImagePayload},
            native_picture::{NativeProjections, PictureCapabilities},
            presentation::PresentationState,
        };
        let context = GpuContextToken::new(1);
        let declared = PictureCapabilities::native(NativeProjections::Projective)
            .with_pixel_fallback(true)
            .with_shared_gpu(Some(context));
        let hello = PresentationStreamHello::new(declared).encode();
        let heard = PresentationStreamHello::decode(&hello).unwrap();
        assert_eq!(heard.capabilities(), declared.with_shared_gpu(None));

        let area = Rect::new(0, 0, 8, 4);
        let source: std::sync::Arc<dyn std::any::Any + Send + Sync> = std::sync::Arc::new(());
        let fallback = ImagePayload::Png {
            bytes: b"fallback".to_vec().into(),
            width: 1,
            height: 1,
        };
        let mut state = PresentationState::new(area);
        state.set_picture_capabilities(declared);
        let prepared = state
            .prepare(Damage::Full, |cx| {
                cx.push_gpu_layer(GpuLayer {
                    context,
                    key: "view".into(),
                    source: std::sync::Arc::clone(&source),
                    destination: area,
                    clip: area,
                    z: 0,
                    generation: 1,
                    fallback: Some(fallback.clone()),
                });
            })
            .unwrap();
        assert_eq!(prepared.gpu_layers().len(), 1);
        let id = PluginSurfaceId::keyed("owner", "panel");
        let surface = EmbeddedSurface::from_prepared(id, 1, &prepared);
        drop((prepared, state));
        assert_eq!(std::sync::Arc::strong_count(&source), 1, "not kept");
        let bytes = bmux_plugin_sdk::encode_service_message(&surface).unwrap();
        let read: EmbeddedSurface = bmux_plugin_sdk::decode_service_message(&bytes).unwrap();
        assert_eq!(read, surface);
        let [ImageContribution::Present(image)] = &read.frame.images[..] else {
            panic!(
                "the fallback, for whoever shows it: {:?}",
                read.frame.images
            );
        };
        assert_eq!((image.key.as_str(), &image.payload), ("view", &fallback));
    }

    #[test]
    fn metadata_distinguishes_unavailable_empty_and_validated_source_ranges() {
        use bmux_tui::selection::{SelectionScene, SelectionScope, plain_text_fragments};
        let mut surface = surface("metadata-owner", "label", Uuid::new_v4());
        assert_eq!(
            validate_surface_metadata(&surface, 4096, 65_536).unwrap(),
            0
        );
        surface.metadata = Some(PluginSurfaceMetadata {
            selection: Some(SelectionScene::new()),
            semantics: Some(bmux_tui::semantic::SemanticScene::new()),
            text: BTreeMap::new(),
        });
        assert!(validate_surface_metadata(&surface, 4096, 65_536).is_ok());
        let metadata = surface.metadata.as_mut().unwrap();
        let scene = metadata.selection.as_mut().unwrap();
        scene.push_scope(
            SelectionScope::new("scope", bmux_tui::geometry::Rect::new(0, 0, 2, 1)).revision(1),
        );
        for fragment in plain_text_fragments(
            "scope",
            "text",
            bmux_tui::geometry::Rect::new(0, 0, 2, 1),
            0,
            "界",
            0,
            1,
        ) {
            scene.push_fragment(fragment);
        }
        metadata.text.insert("text".into(), "界".to_owned());
        assert!(validate_surface_metadata(&surface, 4096, 65_536).is_ok());
        surface
            .metadata
            .as_mut()
            .unwrap()
            .text
            .insert("text".into(), "x".to_owned());
        assert!(matches!(
            validate_surface_metadata(&surface, 4096, 65_536),
            Err(PluginSurfacePublishError::InvalidMetadata { .. })
        ));
    }

    #[test]
    fn advancing_rebases_valid_metadata_without_repairing_invalid_source() {
        use bmux_tui::selection::{SelectionScene, SelectionScope, plain_text_fragments};
        let registry = PluginSurfaceRegistry::new(2);
        let mut label = surface("metadata-owner", "label", Uuid::new_v4());
        let mut selection = SelectionScene::new();
        selection.push_scope(
            SelectionScope::new("label", bmux_tui::geometry::Rect::new(0, 0, 2, 1)).revision(1),
        );
        for fragment in plain_text_fragments(
            "label",
            "source",
            bmux_tui::geometry::Rect::new(0, 0, 2, 1),
            0,
            "界",
            0,
            1,
        ) {
            selection.push_fragment(fragment);
        }
        label.metadata = Some(PluginSurfaceMetadata {
            selection: Some(selection),
            semantics: None,
            text: BTreeMap::from([("source".into(), "界".to_owned())]),
        });
        registry
            .publish(
                "metadata-owner",
                PluginSurfaceSnapshot {
                    revision: 1,
                    surfaces: vec![label.clone()],
                },
            )
            .unwrap();
        label.layer += 1;
        registry
            .publish_advancing(
                "metadata-owner",
                PluginSurfaceSnapshot {
                    revision: 1,
                    surfaces: vec![label.clone()],
                },
            )
            .unwrap();
        let committed = registry.owner_snapshot("metadata-owner").unwrap();
        assert_eq!(committed.revision, 2);
        let metadata = committed.surfaces[0].metadata.as_ref().unwrap();
        let selection = metadata.selection.as_ref().unwrap();
        assert!(selection.scopes().iter().all(|scope| scope.revision == 2));
        assert!(
            selection
                .fragments()
                .iter()
                .all(|fragment| fragment.revision == 2)
        );
        assert_eq!(selection.fragments()[0].source_range, 0..3);
        label
            .metadata
            .as_mut()
            .unwrap()
            .text
            .insert("source".into(), "x".to_owned());
        assert!(matches!(
            registry.publish_advancing(
                "metadata-owner",
                PluginSurfaceSnapshot {
                    revision: 1,
                    surfaces: vec![label],
                }
            ),
            Err(PluginSurfacePublishRejected {
                error: PluginSurfacePublishError::InvalidMetadata { .. },
                ..
            })
        ));
        assert_eq!(
            registry.owner_snapshot("metadata-owner").unwrap(),
            committed
        );
    }

    #[test]
    fn publishing_shares_surfaces_and_returns_the_applied_revision() {
        let registry = PluginSurfaceRegistry::new(4);
        let published = registry
            .publish_advancing(
                "owner",
                PluginSurfaceSnapshot {
                    revision: 1,
                    surfaces: vec![surface("owner", "a", Uuid::from_u128(1))],
                },
            )
            .unwrap();
        assert_eq!(
            published,
            PluginSurfacePublished {
                outcome: PluginSurfacePublishOutcome::Applied,
                revision: 1,
            }
        );
        // A producer behind the registry is rebased past it, and told so.
        let mut moved = surface("owner", "a", Uuid::from_u128(1));
        moved.z += 1;
        let rebased = registry
            .publish_advancing(
                "owner",
                PluginSurfaceSnapshot {
                    revision: 1,
                    surfaces: vec![moved],
                },
            )
            .unwrap();
        assert_eq!(rebased.revision, 2);
        assert_eq!(registry.owner_revision("owner"), Some(2));
        // Readers share the stored surface instead of copying it.
        let first = registry.surface_arcs();
        let second = registry.surface_arcs();
        assert!(std::sync::Arc::ptr_eq(&first[0], &second[0]));
        assert_eq!(
            registry
                .owner_surface_arcs("owner")
                .map(|(revision, _)| revision),
            Some(2)
        );
    }

    #[test]
    fn change_sets_rebuild_only_what_they_name() {
        let registry = PluginSurfaceRegistry::new(8);
        let keyed = |local: &str| PluginSurface {
            id: PluginSurfaceId::keyed("owner", local),
            ..surface("owner", local, Uuid::nil())
        };
        let first = registry
            .apply(
                "owner",
                PluginSurfacePublication::new(vec![
                    PluginSurfaceChange::Upsert(keyed("a")),
                    PluginSurfaceChange::Upsert(keyed("b")),
                ]),
            )
            .unwrap();
        assert_eq!(first.revision, 1);
        let before = registry.surface_arcs();
        let patched = registry
            .apply(
                "owner",
                PluginSurfacePublication::new(vec![PluginSurfaceChange::Patch(
                    PluginSurfacePatch {
                        local_id: "b".to_owned(),
                        ops: Some(vec![RenderOp::text_run(0, 0, "y", RenderStyle::new())]),
                        ..PluginSurfacePatch::default()
                    },
                )]),
            )
            .unwrap();
        assert_eq!(patched.revision, 2);
        let after = registry.surface_arcs();
        // The surface it did not name is the same shared surface, at its own revision.
        assert!(std::sync::Arc::ptr_eq(&before[0], &after[0]));
        assert_eq!(after[0].revision, 1);
        assert_eq!(after[1].revision, 2);
        assert_eq!(
            after[1].ops,
            [RenderOp::text_run(0, 0, "y", RenderStyle::new())]
        );
        registry
            .apply(
                "owner",
                PluginSurfacePublication::new(vec![PluginSurfaceChange::Remove {
                    local_id: "a".to_owned(),
                }]),
            )
            .unwrap();
        assert_eq!(registry.surface_arcs().len(), 1);
        assert_eq!(
            registry.apply(
                "owner",
                PluginSurfacePublication::new(vec![PluginSurfaceChange::Remove {
                    local_id: "a".to_owned(),
                }]),
            ),
            Err(PluginSurfacePublishError::UnknownSurface {
                local_id: "a".to_owned()
            })
        );
        // A whole snapshot is still a valid publication on top.
        assert_eq!(
            registry.publish(
                "owner",
                PluginSurfaceSnapshot {
                    revision: 9,
                    surfaces: vec![PluginSurface {
                        revision: 9,
                        ..keyed("c")
                    }],
                },
            ),
            Ok(PluginSurfacePublishOutcome::Applied)
        );
    }

    #[test]
    fn content_is_embedded_beside_panes_not_in_them() {
        let registry = PluginSurfaceRegistry::new(8);
        let embed = crate::RenderSceneItem {
            key: crate::RenderSceneItemKey::new("terminal"),
            z: 0,
            item: crate::RenderLayerItem::Embed(crate::ContentEmbed {
                rect: ExtensionRect::new(0, 1, 10, 4),
                content: Uuid::from_u128(9),
                interactive: false,
                source: crate::EmbedSource::Pane,
            }),
        };
        let in_pane = PluginSurface::pane(
            PluginSurfaceId::new("owner", "chrome", Uuid::from_u128(1)),
            1,
            Uuid::from_u128(5),
            bmux_presentation_scene::scene::PaneDepth::OverContent,
            vec![embed.clone()],
        );
        assert!(matches!(
            registry.apply(
                "owner",
                PluginSurfacePublication::new(vec![PluginSurfaceChange::Upsert(in_pane)]),
            ),
            Err(PluginSurfacePublishError::EmbedInPane { .. })
        ));
        let mut panel = surface("owner", "panel", Uuid::from_u128(2));
        panel.items.push(embed);
        assert!(
            registry
                .apply(
                    "owner",
                    PluginSurfacePublication::new(vec![PluginSurfaceChange::Upsert(panel)]),
                )
                .is_ok()
        );
    }

    #[test]
    fn change_sets_validate_what_they_change() {
        let registry = PluginSurfaceRegistry::new(8);
        let mut bad = surface("owner", "a", Uuid::from_u128(1));
        bad.interactive_regions.push(PluginSurfaceRegion::new(
            "r",
            ExtensionRect::new(0, 0, 1, 1),
        ));
        assert!(matches!(
            registry.apply(
                "owner",
                PluginSurfacePublication::new(vec![PluginSurfaceChange::Upsert(bad)]),
            ),
            Err(PluginSurfacePublishError::RegionsWithoutInput { .. })
        ));
        assert!(matches!(
            registry.apply(
                "owner",
                PluginSurfacePublication::new(vec![PluginSurfaceChange::Upsert(surface(
                    "other",
                    "a",
                    Uuid::from_u128(2),
                ))]),
            ),
            Err(PluginSurfacePublishError::OwnerMismatch { .. })
        ));
        assert_eq!(registry.owner_revision("owner"), None);
    }

    #[test]
    fn keyed_ids_are_stable_and_owner_scoped() {
        let id = PluginSurfaceId::keyed("owner", "side");
        assert_eq!(id, PluginSurfaceId::keyed("owner", "side"));
        assert_ne!(
            id.retained_id,
            PluginSurfaceId::keyed("other", "side").retained_id
        );
        assert_ne!(
            id.retained_id,
            PluginSurfaceId::keyed("owner", "sid").retained_id
        );
    }

    #[test]
    fn a_rejected_publication_comes_back_to_its_producer() {
        let registry = PluginSurfaceRegistry::new(1);
        let snapshot = PluginSurfaceSnapshot {
            revision: 1,
            surfaces: vec![
                surface("owner", "a", Uuid::from_u128(1)),
                surface("owner", "b", Uuid::from_u128(2)),
            ],
        };
        let rejected = registry
            .publish_advancing("owner", snapshot.clone())
            .unwrap_err();
        assert!(matches!(
            rejected.error,
            PluginSurfacePublishError::TooManySurfaces { .. }
        ));
        assert_eq!(rejected.snapshot, snapshot);
    }

    #[test]
    fn retained_ids_are_freed_with_their_owner() {
        let registry = PluginSurfaceRegistry::new(4);
        let shared = Uuid::from_u128(7);
        let publish = |owner: &str, revision| {
            registry.publish(
                owner,
                PluginSurfaceSnapshot {
                    revision,
                    surfaces: vec![PluginSurface {
                        revision,
                        ..surface(owner, "a", shared)
                    }],
                },
            )
        };
        assert_eq!(
            publish("first", 1),
            Ok(PluginSurfacePublishOutcome::Applied)
        );
        assert_eq!(
            publish("second", 1),
            Err(PluginSurfacePublishError::DuplicateRetainedId {
                retained_id: shared
            })
        );
        // Republishing keeps the owner's own id.
        assert_eq!(
            publish("first", 2),
            Ok(PluginSurfacePublishOutcome::Applied)
        );
        assert!(registry.remove_owner("first"));
        assert_eq!(
            publish("second", 1),
            Ok(PluginSurfacePublishOutcome::Applied)
        );
        // Replacing an owner's surfaces frees the ids it no longer uses.
        registry
            .publish(
                "second",
                PluginSurfaceSnapshot {
                    revision: 2,
                    surfaces: Vec::new(),
                },
            )
            .unwrap();
        assert_eq!(
            publish("first", 3),
            Ok(PluginSurfacePublishOutcome::Applied)
        );
    }

    fn surface(owner: &str, local: &str, retained_id: Uuid) -> PluginSurface {
        PluginSurface {
            links: crate::RenderLinks::new(),
            text_cursor: None,
            passive_focus: false,
            items: Vec::new(),
            id: PluginSurfaceId::new(owner, local, retained_id),
            revision: 1,
            target: PluginSurfaceTarget::Explicit(ExtensionRect::new(1, 2, 3, 4)),
            clip_rect: None,
            metadata: None,
            interactive_regions: Vec::new(),
            accepts_input: false,
            layer: 1,
            z: 2,
            opaque: true,
            modal: false,
            visible: true,
            ops: vec![RenderOp::text_run(1, 2, "x", RenderStyle::new())],
        }
    }

    #[test]
    fn tui_hit_region_lowers_to_semantic_plugin_region() {
        use bmux_tui::geometry::Rect;
        use bmux_tui::hit::{HitRegion, HitRole};

        let hit = HitRegion::new("field", Rect::new(2, 3, 8, 1))
            .role(HitRole::TextInput)
            .focusable(true);
        let region = PluginSurfaceRegion::from_tui(&hit);
        assert_eq!(region.local_id, "field");
        assert_eq!(region.rect, ExtensionRect::new(2, 3, 8, 1));
        assert!(region.focusable);
        assert_eq!(
            region.cursor,
            PluginSurfaceCursor::Tui {
                intent: bmux_tui::pointer::PointerIntent::Auto,
                role: HitRole::TextInput,
            }
        );
    }

    #[test]
    fn tui_pointer_overrides_and_role_survive_lowering() {
        use bmux_tui::geometry::Rect;
        use bmux_tui::hit::{HitRegion, HitRole};
        use bmux_tui::pointer::{PointerIntent, PointerShape};

        for intent in PointerShape::ALL
            .into_iter()
            .map(PointerIntent::Shape)
            .chain([PointerIntent::Auto, PointerIntent::Hidden])
        {
            let hit = HitRegion::new("drag", Rect::new(0, 0, 2, 1))
                .role(HitRole::DragHandle)
                .pointer_intent(intent);
            assert_eq!(
                PluginSurfaceRegion::from_tui(&hit).cursor,
                PluginSurfaceCursor::Tui {
                    intent,
                    role: HitRole::DragHandle
                }
            );
        }
    }

    #[test]
    fn disabled_tui_control_blocks_lower_pointer_intent_with_default() {
        use bmux_tui::geometry::Rect;
        use bmux_tui::hit::HitRegion;
        use bmux_tui::pointer::PointerIntent;

        let mut hit = HitRegion::new("disabled", Rect::new(0, 0, 2, 1))
            .focusable(true)
            .pointer_intent(PointerIntent::Hidden);
        hit.enabled = false;
        let region = PluginSurfaceRegion::from_tui(&hit);
        assert_eq!(region.cursor, PluginSurfaceCursor::Default);
        assert!(!region.focusable);
        assert_eq!(region.rect, ExtensionRect::new(0, 0, 2, 1));
    }

    #[test]
    fn owner_bound_publisher_enforces_configured_update_frequency() {
        let registry = PluginSurfaceRegistry::new(2);
        let publisher = registry.rate_limited_publisher("owner", Duration::from_secs(1));
        assert_eq!(
            publisher.publish(PluginSurfaceSnapshot {
                revision: 1,
                surfaces: vec![surface("owner", "main", Uuid::from_u128(17))],
            }),
            Ok(PluginSurfacePublishOutcome::Applied)
        );
        let mut next = surface("owner", "main", Uuid::from_u128(17));
        next.revision = 2;
        assert!(matches!(
            publisher.publish(PluginSurfaceSnapshot {
                revision: 2,
                surfaces: vec![next],
            }),
            Err(PluginSurfacePublishError::UpdateTooFrequent {
                minimum_interval_ms: 1_000
            })
        ));
        assert_eq!(registry.owner_snapshot("owner").unwrap().revision, 1);
    }

    #[test]
    fn publication_errors_are_actionable_and_identify_the_bad_resource() {
        let id = PluginSurfaceId::new("owner", "surface", Uuid::from_u128(16));
        assert_eq!(
            PluginSurfacePublishError::DuplicateRegionId {
                id: id.clone(),
                local_id: "button".to_owned(),
            }
            .to_string(),
            "surface 'owner:surface' duplicates input region id 'button'"
        );
        assert_eq!(
            PluginSurfacePublishError::SurfaceRevisionMismatch {
                id,
                surface_revision: 2,
                snapshot_revision: 3,
            }
            .to_string(),
            "surface 'owner:surface' revision 2 does not match snapshot revision 3"
        );
    }

    #[test]
    fn registry_clear_removes_all_owners_with_one_notification() {
        let registry = PluginSurfaceRegistry::new(2);
        for (owner, retained_id) in [("one", 18), ("two", 19)] {
            assert_eq!(
                registry.publish(
                    owner,
                    PluginSurfaceSnapshot {
                        revision: 1,
                        surfaces: vec![surface(owner, "main", Uuid::from_u128(retained_id))],
                    },
                ),
                Ok(PluginSurfacePublishOutcome::Applied)
            );
        }
        let mut changes = registry.subscribe();
        changes.borrow_and_update();
        assert_eq!(registry.clear(), 2);
        assert_eq!(
            registry.surfaces(),
            [] as [crate::surface::PluginSurface; 0]
        );
        assert!(changes.has_changed().unwrap());
        assert_eq!(registry.revision(), *changes.borrow_and_update());
        assert_eq!(registry.clear(), 0);
        assert!(!changes.has_changed().unwrap());
    }

    #[test]
    fn late_subscriber_and_snapshot_reader_receive_current_retained_state() {
        let registry = PluginSurfaceRegistry::new(2);
        let snapshot = PluginSurfaceSnapshot {
            revision: 4,
            surfaces: vec![{
                let mut surface = surface("owner", "main", Uuid::from_u128(15));
                surface.revision = 4;
                surface
            }],
        };
        assert_eq!(
            registry.publish("owner", snapshot.clone()),
            Ok(PluginSurfacePublishOutcome::Applied)
        );

        assert_eq!(registry.owner_snapshot("owner"), Some(snapshot));
        let receiver = registry.subscribe();
        assert_eq!(*receiver.borrow(), 1);
        assert_eq!(registry.revision(), 1);
        assert_eq!(registry.surfaces().len(), 1);
    }

    #[test]
    fn owner_bound_surface_publisher_removes_state_on_drop() {
        let registry = PluginSurfaceRegistry::new(2);
        let mut changes = registry.subscribe();
        {
            let publisher = registry.publisher("owner");
            assert_eq!(
                publisher.publish(PluginSurfaceSnapshot {
                    revision: 1,
                    surfaces: vec![surface("owner", "main", Uuid::from_u128(14))],
                }),
                Ok(PluginSurfacePublishOutcome::Applied)
            );
            changes.borrow_and_update();
            assert_eq!(registry.surfaces().len(), 1);
        }
        assert_eq!(
            registry.surfaces(),
            [] as [crate::surface::PluginSurface; 0]
        );
        assert!(changes.has_changed().unwrap());
    }

    #[test]
    fn ergonomic_builders_preserve_canonical_identity_revision_and_defaults() {
        let owner = "owner";
        let layout_id = PluginLayoutId::new(owner, "region");
        let surface = PluginSurface::layout(
            PluginSurfaceId::new(owner, "surface", Uuid::from_u128(13)),
            7,
            layout_id.clone(),
            vec![RenderOp::text_run(0, 0, "text", RenderStyle::new())],
        )
        .opaque(true)
        .order(2, 3)
        .interactive_region(
            PluginSurfaceRegion::new("button", ExtensionRect::new(0, 0, 4, 1))
                .focusable(PluginSurfaceCursor::Pointer),
        );
        assert_eq!(surface.revision, 7);
        assert_eq!(surface.target, PluginSurfaceTarget::Layout(layout_id));
        assert!(surface.opaque);
        assert!(surface.accepts_input);
        assert_eq!(surface.layer, 2);
        assert_eq!(surface.z, 3);
        assert_eq!(surface.interactive_regions[0].local_id, "button");
        assert!(surface.interactive_regions[0].focusable);
    }

    #[test]
    fn registry_replaces_and_removes_owner_surfaces() {
        let registry = PluginSurfaceRegistry::new(2);
        let id = Uuid::from_u128(1);
        let mut changes = registry.subscribe();
        let first = PluginSurfaceSnapshot {
            revision: 1,
            surfaces: vec![surface("owner", "main", id)],
        };
        assert_eq!(
            registry.publish("owner", first.clone()),
            Ok(PluginSurfacePublishOutcome::Applied)
        );
        assert!(changes.has_changed().unwrap());
        changes.borrow_and_update();
        assert_eq!(
            registry.publish("owner", first),
            Ok(PluginSurfacePublishOutcome::Unchanged)
        );
        assert!(!changes.has_changed().unwrap());
        assert!(registry.remove_owner("owner"));
        assert_eq!(
            registry.surfaces(),
            [] as [crate::surface::PluginSurface; 0]
        );
        assert!(changes.has_changed().unwrap());
    }

    #[test]
    fn registry_rejects_surface_revision_mismatch() {
        let registry = PluginSurfaceRegistry::new(2);
        let mut mismatched = surface("owner", "main", Uuid::from_u128(12));
        mismatched.revision = 2;
        assert!(matches!(
            registry.publish(
                "owner",
                PluginSurfaceSnapshot {
                    revision: 1,
                    surfaces: vec![mismatched],
                }
            ),
            Err(PluginSurfacePublishError::SurfaceRevisionMismatch { .. })
        ));
    }

    #[test]
    fn registry_rejects_invalid_region_identity_and_disabled_input_regions() {
        let retained_id = Uuid::from_u128(10);
        let mut duplicate = surface("owner", "regions", retained_id);
        duplicate.accepts_input = true;
        duplicate.interactive_regions = vec![
            PluginSurfaceRegion {
                key: None,
                interaction: None,
                local_id: "same".to_owned(),
                rect: ExtensionRect::new(0, 0, 1, 1),
                focusable: false,
                cursor: PluginSurfaceCursor::Default,
                endpoint: None,
                focus_on_hover: false,
                states: PluginSurfaceRegionStates::default(),
            },
            PluginSurfaceRegion {
                key: None,
                interaction: None,
                local_id: "same".to_owned(),
                rect: ExtensionRect::new(1, 0, 1, 1),
                focusable: false,
                cursor: PluginSurfaceCursor::Default,
                endpoint: None,
                focus_on_hover: false,
                states: PluginSurfaceRegionStates::default(),
            },
        ];
        let registry = PluginSurfaceRegistry::new(2);
        assert!(matches!(
            registry.publish(
                "owner",
                PluginSurfaceSnapshot {
                    revision: 1,
                    surfaces: vec![duplicate],
                }
            ),
            Err(PluginSurfacePublishError::DuplicateRegionId { .. })
        ));

        let mut disabled = surface("owner", "disabled", retained_id);
        disabled.interactive_regions = vec![PluginSurfaceRegion {
            key: None,
            interaction: None,
            local_id: "region".to_owned(),
            rect: ExtensionRect::new(0, 0, 1, 1),
            focusable: false,
            cursor: PluginSurfaceCursor::Default,
            endpoint: None,
            focus_on_hover: false,
            states: PluginSurfaceRegionStates::default(),
        }];
        assert!(matches!(
            registry.publish(
                "owner",
                PluginSurfaceSnapshot {
                    revision: 1,
                    surfaces: vec![disabled],
                }
            ),
            Err(PluginSurfacePublishError::RegionsWithoutInput { .. })
        ));
    }

    #[test]
    fn namespaced_region_identity_includes_owner_surface_and_region() {
        let surface_id = PluginSurfaceId::new("owner", "surface", Uuid::from_u128(11));
        assert_eq!(
            PluginSurfaceRegionId::new(&surface_id, "region"),
            PluginSurfaceRegionId {
                owner_plugin_id: "owner".to_owned(),
                surface_local_id: "surface".to_owned(),
                region_local_id: "region".to_owned(),
            }
        );
    }

    #[test]
    fn registry_enforces_retained_item_text_and_snapshot_limits() {
        let retained_id = Uuid::from_u128(9);
        let mut item_limited = surface("owner", "items", retained_id);
        item_limited.ops.push(RenderOp::clear_rect(
            ExtensionRect::new(0, 0, 1, 1),
            RenderStyle::new(),
        ));
        let registry = PluginSurfaceRegistry::with_limits(2, 1, 8, usize::MAX);
        assert!(matches!(
            registry.publish(
                "owner",
                PluginSurfaceSnapshot {
                    revision: 1,
                    surfaces: vec![item_limited],
                }
            ),
            Err(PluginSurfacePublishError::TooManyRetainedItems { .. })
        ));

        let mut text_limited = surface("owner", "text", retained_id);
        text_limited.ops = vec![RenderOp::text_run(0, 0, "too long!", RenderStyle::new())];
        assert!(matches!(
            registry.publish(
                "owner",
                PluginSurfaceSnapshot {
                    revision: 1,
                    surfaces: vec![text_limited],
                }
            ),
            Err(PluginSurfacePublishError::TextTooLong { .. })
        ));

        let registry = PluginSurfaceRegistry::with_limits(2, 2, 16, 1);
        assert!(matches!(
            registry.publish(
                "owner",
                PluginSurfaceSnapshot {
                    revision: 1,
                    surfaces: vec![surface("owner", "bytes", retained_id)],
                }
            ),
            Err(PluginSurfacePublishError::SnapshotTooLarge { .. })
        ));
    }

    /// A distinct picture of `side` by `side` cells drawn over one cell.
    fn picture_item(key: &str, id: u16, side: u16) -> crate::RenderSceneItem {
        use bmux_presentation_scene::picture::{PictureCell, PictureDraw, PictureId, ScenePicture};
        let mut bytes = [0; 32];
        bytes[..2].copy_from_slice(&id.to_le_bytes());
        crate::RenderSceneItem {
            key: crate::RenderSceneItemKey::new(key),
            z: 0,
            item: crate::RenderLayerItem::Picture(Box::new(PictureDraw {
                id: PictureId(bytes),
                picture: Some(std::sync::Arc::new(ScenePicture::new(
                    ExtensionRect::new(0, 0, side, side),
                    vec![PictureCell::transparent(); usize::from(side) * usize::from(side)],
                ))),
                matrix: PictureDraw::matrix_bits([1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]),
                shown: vec![ExtensionRect::new(1, 2, 1, 1)],
            })),
        }
    }

    /// Picture draws are bounded per surface, and the distinct pictures per owner, their cells
    /// kept once per picture apart from the byte budget.
    #[test]
    fn registry_bounds_picture_draws_per_surface_and_pictures_per_owner() {
        use bmux_presentation_scene::picture::{MAX_PUBLISHED_PICTURES, MAX_SURFACE_PICTURE_DRAWS};
        let registry = PluginSurfaceRegistry::new(8);
        let revision = std::cell::Cell::new(0);
        let publish = |mut surfaces: Vec<PluginSurface>| {
            revision.set(revision.get() + 1);
            for surface in &mut surfaces {
                surface.revision = revision.get();
            }
            registry.publish(
                "owner",
                PluginSurfaceSnapshot {
                    revision: revision.get(),
                    surfaces,
                },
            )
        };
        let mut full = surface("owner", "full", Uuid::new_v4());
        // One picture of the most cells, drawn the most times: its cells count once.
        full.items = (0..MAX_SURFACE_PICTURE_DRAWS)
            .map(|index| picture_item(&format!("{index:03}"), 0, 256))
            .collect();
        assert!(publish(vec![full.clone()]).is_ok());
        let mut over = full;
        over.items.push(picture_item("999", 0, 256));
        assert!(matches!(
            publish(vec![over]),
            Err(PluginSurfacePublishError::TooManyPictureDraws { count, .. })
                if count == MAX_SURFACE_PICTURE_DRAWS + 1
        ));
        let distinct = |local: &str, from: u16| {
            let mut surface = surface("owner", local, Uuid::new_v4());
            surface.items = (from..from + 64)
                .map(|id| picture_item(&format!("{id:03}"), id, 1))
                .collect();
            surface
        };
        assert_eq!(MAX_PUBLISHED_PICTURES, 128);
        publish(vec![distinct("a", 0), distinct("b", 64)]).unwrap();
        assert_eq!(
            publish(vec![
                distinct("a", 0),
                distinct("b", 64),
                distinct("c", 128)
            ]),
            Err(PluginSurfacePublishError::PicturesOverBudget)
        );
        // Changes are held to the owner's budget too.
        assert_eq!(
            registry.apply(
                "owner",
                PluginSurfacePublication::new(vec![PluginSurfaceChange::Upsert(distinct(
                    "c", 128
                ))]),
            ),
            Err(PluginSurfacePublishError::PicturesOverBudget)
        );
    }

    #[test]
    fn registry_enforces_owner_target_limit_and_compositor_identity() {
        let registry = PluginSurfaceRegistry::new(1);
        let shared_id = Uuid::from_u128(7);
        assert!(matches!(
            registry.publish(
                "owner",
                PluginSurfaceSnapshot {
                    revision: 1,
                    surfaces: vec![surface("other", "main", shared_id)],
                }
            ),
            Err(PluginSurfacePublishError::OwnerMismatch { .. })
        ));
        let mut foreign = surface("owner", "main", shared_id);
        foreign.target = PluginSurfaceTarget::Layout(PluginLayoutId::new("other", "region"));
        assert!(matches!(
            registry.publish(
                "owner",
                PluginSurfaceSnapshot {
                    revision: 1,
                    surfaces: vec![foreign],
                }
            ),
            Err(PluginSurfacePublishError::ForeignLayoutTarget { .. })
        ));
        assert_eq!(
            registry.publish(
                "owner",
                PluginSurfaceSnapshot {
                    revision: 1,
                    surfaces: vec![surface("owner", "main", shared_id)],
                }
            ),
            Ok(PluginSurfacePublishOutcome::Applied)
        );
        assert!(matches!(
            registry.publish(
                "second",
                PluginSurfaceSnapshot {
                    revision: 1,
                    surfaces: vec![surface("second", "main", shared_id)],
                }
            ),
            Err(PluginSurfacePublishError::DuplicateRetainedId { .. })
        ));
    }
}
