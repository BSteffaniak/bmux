//! Running a [`PluginUi`]: views painted, diffed against what was published,
//! sent as change sets, and input turned back into the app's messages.

use std::collections::BTreeMap;

use bmux_plugin::AttachInputModifiers;
use bmux_plugin::layout::PluginLayoutRequest;
use bmux_plugin::surface::{
    PluginSurface, PluginSurfaceChange, PluginSurfaceId, PluginSurfaceItemChange,
    PluginSurfaceMetadata, PluginSurfacePatch, PluginSurfacePublication, PluginSurfaceRegion,
    PluginSurfaceTarget, PluginSurfaceTextCursor,
};
use bmux_plugin::{
    AttachInput, AttachInputEndpoint, AttachInputEvent, AttachInputResult,
    AttachInputServiceInvocation, AttachKeyPhase, AttachPointerButton, AttachPointerInput,
    AttachPointerPhase, ExtensionRect, RenderLayerItem, RenderLinks, RenderSceneItem,
    RenderSceneItemKey,
};
use bmux_presentation_scene::scene::{OverlayPlacement, Size};
use bmux_tui::native_picture::PictureCapabilities;

use crate::element::{
    Element, Handlers, Layer, LazyCache, LiveHandle, Painted, Placement, Pointer, offset_clipped,
};

/// What a view is drawn for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ViewCx {
    /// The cells the host gave the surface.
    pub width: u16,
    pub height: u16,
    /// Where they are on the terminal (zero until the host allocates them).
    pub x: u16,
    pub y: u16,
    /// What every presenter the UI reaches draws besides cells, as negotiated
    /// ([`UiRuntime::set_picture_capabilities`]): cells only unless a host asked for more.
    /// [`crate::tui::component_for`] publishes a component's projected pictures for them.
    pub pictures: PictureCapabilities,
}

impl ViewCx {
    /// `width` by `height` cells at the terminal's origin, for cells only.
    #[must_use]
    pub const fn sized(width: u16, height: u16) -> Self {
        Self {
            width,
            height,
            x: 0,
            y: 0,
            pictures: PictureCapabilities::CELLS_ONLY,
        }
    }
}

/// Who should get input next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Capture {
    /// Every key comes to this UI until released (an editor or menu is open).
    Keyboard,
    /// Keys and the pointer go back where they normally go.
    Release,
}

/// What an update asks of the runtime besides redrawing.
#[derive(Debug, Default)]
pub struct Effects {
    /// The size the view is drawn at.
    pub cx: ViewCx,
    pub status: Option<String>,
    pub skip_render: bool,
    /// A service to call (a plugin command: switch, rename, close...).
    pub invocation: Option<AttachInputServiceInvocation>,
    pub capture: Option<Capture>,
    /// Let the input go on to what is under the UI as well.
    pub pass_through: bool,
    /// Keep keyboard focus where it was.
    pub preserve_focus: bool,
}

impl Effects {
    /// Show `message` in the host's status line.
    pub fn status(&mut self, message: impl Into<String>) {
        self.status = Some(message.into());
    }

    /// The update changed nothing the view shows.
    pub const fn unchanged(&mut self) {
        self.skip_render = true;
    }

    /// Call a service once the input is handled.
    pub fn invoke(&mut self, invocation: Option<AttachInputServiceInvocation>) {
        if invocation.is_some() {
            self.invocation = invocation;
        }
    }

    /// Take every key until released (an editor or a menu is open).
    pub const fn capture_keyboard(&mut self) {
        self.capture = Some(Capture::Keyboard);
    }

    /// Give the keyboard and pointer back.
    pub const fn release_capture(&mut self) {
        self.capture = Some(Capture::Release);
    }

    /// The input was seen but not used: let it reach what is under the UI.
    pub const fn pass_through(&mut self) {
        self.pass_through = true;
    }

    /// Handle the input without moving keyboard focus.
    pub const fn preserve_focus(&mut self) {
        self.preserve_focus = true;
    }
}

/// A plugin UI: state, a view of it, and the messages that change it.
///
/// The runtime owns everything else: identities and revisions, publishing only
/// what changed, input routing, hover and focus styling, and copyable text.
pub trait PluginUi {
    type Msg: Clone + Send + 'static;

    fn view(&self, cx: &ViewCx) -> Element<Self::Msg>;

    fn update(&mut self, msg: Self::Msg, fx: &mut Effects);

    /// A key no element took: one with no focused element to go to, a key
    /// while the UI holds the keyboard, or a shortcut bound to the UI
    /// (`shortcut`). Menus and editors that capture the keyboard read keys here.
    fn key(&self, key: &str, modifiers: AttachInputModifiers, shortcut: bool) -> Option<Self::Msg> {
        let _ = (key, modifiers, shortcut);
        None
    }

    /// Text pasted while the UI had the keyboard and no focused element took it.
    fn paste(&self, text: &str) -> Option<Self::Msg> {
        let _ = text;
        None
    }

    /// The host gave the UI new space: `cx` is the size it will be drawn at
    /// (and where). Sizes the view depends on can be settled here.
    fn resized(&mut self, cx: ViewCx) {
        let _ = cx;
    }

    /// Whether the UI waits on the host's answer to space it asked for (a
    /// layout request it changed) to decide something: then the next
    /// allocation reaches [`Self::resized`] even when it is the space the
    /// surface already has. Otherwise an unchanged allocation is skipped.
    fn awaits_allocation(&self) -> bool {
        false
    }

    /// Keyboard focus moved onto (`focused`) or off the region `region`.
    /// Observing focus changes nothing about input; return a message to
    /// show it (light a heading, highlight the focused row).
    fn focus_changed(&self, region: &str, focused: bool) -> Option<Self::Msg> {
        let _ = (region, focused);
        None
    }

    /// Whether the mount's own surface is shown. A UI that hides it (a bar
    /// the user turned off) keeps its layers, such as toasts.
    fn visible(&self) -> bool {
        true
    }

    /// Content the view embeds ([`Element::embed`]) was laid out at a new
    /// size, `width` by `height` cells (or first shown): return a message that
    /// resizes the terminal showing it, which keeps its own size.
    ///
    /// [`Element::embed`]: crate::Element::embed
    fn embed_resized(
        &self,
        content: switchy_uuid::Uuid,
        width: u16,
        height: u16,
    ) -> Option<Self::Msg> {
        let _ = (content, width, height);
        None
    }

    /// The UI lost the keyboard (a click elsewhere, focus moved to a pane).
    fn focus_lost(&self) -> Option<Self::Msg> {
        None
    }

    /// The space the UI asks the host for, as its state now needs it (a bar
    /// that grows a row as its tabs wrap). Mounted UIs republish it whenever
    /// it changes.
    fn layout(&self, cx: &ViewCx) -> Option<PluginLayoutRequest> {
        let _ = cx;
        None
    }
}

/// Where a UI's surface is shown and how it stacks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    /// The publishing plugin.
    pub owner: String,
    /// Where input arrives, when not the UI's own endpoint (a plugin keeping
    /// the endpoint its services already answer at).
    pub input: Option<AttachInputEndpoint>,
    /// The surface's owner-local name.
    pub surface: String,
    pub target: PluginSurfaceTarget,
    pub layer: i16,
    pub z: i32,
    pub opaque: bool,
}

impl Mount {
    #[must_use]
    pub fn new(
        owner: impl Into<String>,
        surface: impl Into<String>,
        target: PluginSurfaceTarget,
    ) -> Self {
        Self {
            owner: owner.into(),
            input: None,
            surface: surface.into(),
            target,
            layer: 0,
            z: 0,
            opaque: true,
        }
    }

    /// Take input at `endpoint` instead of the UI's own.
    #[must_use]
    pub fn input(mut self, endpoint: AttachInputEndpoint) -> Self {
        self.input = Some(endpoint);
        self
    }

    #[must_use]
    pub const fn order(mut self, layer: i16, z: i32) -> Self {
        self.layer = layer;
        self.z = z;
        self
    }

    /// The endpoint input on this UI arrives at.
    #[must_use]
    pub fn endpoint(&self) -> AttachInputEndpoint {
        if let Some(endpoint) = &self.input {
            return endpoint.clone();
        }
        AttachInputEndpoint {
            capability: self.owner.clone(),
            interface_id: "bmux.plugin-ui".to_owned(),
            operation: self.surface.clone(),
        }
    }
}

/// One surface as the runtime last published it.
#[derive(Clone, PartialEq)]
struct Published {
    shape: Shape,
    items: BTreeMap<String, RenderLayerItem>,
    regions: Vec<PluginSurfaceRegion>,
    metadata: Option<PluginSurfaceMetadata>,
    text_cursor: Option<PluginSurfaceTextCursor>,
    /// The links the items' styles name, and no others: what the host keeps of what it is sent.
    links: RenderLinks,
}

impl Published {
    /// Hold only the links the items name, and leave none naming a link not held.
    fn settle_links(&mut self) {
        self.links.unlink_missing(
            self.items
                .values_mut()
                .filter_map(RenderLayerItem::as_op_mut),
        );
        self.retain_named_links();
    }

    fn retain_named_links(&mut self) {
        self.links
            .retain_named(self.items.values().filter_map(RenderLayerItem::as_op));
    }
}

/// What a surface change can only make with a whole new surface.
#[allow(clippy::struct_excessive_bools)] // Independent policies of a surface, as it has them.
#[derive(Clone, PartialEq, Eq)]
struct Shape {
    target: PluginSurfaceTarget,
    layer: i16,
    z: i32,
    opaque: bool,
    modal: bool,
    passive_focus: bool,
    visible: bool,
}

/// A [`PluginUi`] and everything published for it.
pub struct UiRuntime<A: PluginUi> {
    app: A,
    mount: Mount,
    cx: ViewCx,
    /// By owner-local surface id: the mount's surface, then its layers.
    published: BTreeMap<String, Published>,
    rendered: bool,
    handlers: BTreeMap<String, Handlers<A::Msg>>,
    lazy: LazyCache<A::Msg>,
    /// Live handles, with the surface each was placed in.
    live: Vec<(String, LiveHandle)>,
    focused: Option<String>,
    /// The region a press landed on: drags and the release go there.
    pressed: Option<String>,
    /// Regions on modal surfaces: input on them is this UI's, used or not.
    modal_regions: std::collections::BTreeSet<String>,
    /// The host refused the text selection: publish without it.
    selection_dropped: bool,
    /// Each embedded content's size as last laid out.
    embed_sizes: BTreeMap<switchy_uuid::Uuid, (u16, u16)>,
}

impl<A: PluginUi> UiRuntime<A> {
    #[must_use]
    pub fn new(app: A, mount: Mount) -> Self {
        Self {
            app,
            mount,
            cx: ViewCx::default(),
            published: BTreeMap::new(),
            rendered: false,
            handlers: BTreeMap::new(),
            lazy: LazyCache::default(),
            live: Vec::new(),
            focused: None,
            pressed: None,
            modal_regions: std::collections::BTreeSet::new(),
            selection_dropped: false,
            embed_sizes: BTreeMap::new(),
        }
    }

    #[must_use]
    pub const fn app(&self) -> &A {
        &self.app
    }

    /// The endpoint input on this UI arrives at.
    #[must_use]
    pub fn endpoint(&self) -> AttachInputEndpoint {
        self.mount.endpoint()
    }

    /// The app, taking the runtime apart.
    #[must_use]
    pub fn into_app(self) -> A {
        self.app
    }

    #[must_use]
    pub const fn mount(&self) -> &Mount {
        &self.mount
    }

    /// The size the view is drawn at.
    #[must_use]
    pub const fn cx(&self) -> ViewCx {
        self.cx
    }

    /// The owner-local ids of the surfaces currently published.
    pub fn surface_ids(&self) -> impl Iterator<Item = &str> {
        self.published.keys().map(String::as_str)
    }

    /// Change the app's state from outside its messages (data arriving), and
    /// return what to publish.
    pub fn with_app(&mut self, change: impl FnOnce(&mut A)) -> PluginSurfacePublication {
        change(&mut self.app);
        self.render()
    }

    /// Like [`Self::with_app`], drawing only when `change` says it changed
    /// something the view shows (a clock tick that may change nothing).
    pub fn with_app_if(&mut self, change: impl FnOnce(&mut A) -> bool) -> PluginSurfacePublication {
        if change(&mut self.app) {
            self.render()
        } else {
            PluginSurfacePublication::default()
        }
    }

    /// The host gave the surface `width` by `height` cells.
    pub fn resize(&mut self, width: u16, height: u16) -> PluginSurfacePublication {
        self.allocate(ExtensionRect::new(self.cx.x, self.cx.y, width, height))
    }

    /// The host allocated the surface `rect` of the terminal. An unchanged
    /// allocation is skipped unless the app [awaits one](PluginUi::awaits_allocation).
    pub fn allocate(&mut self, rect: ExtensionRect) -> PluginSurfacePublication {
        let cx = ViewCx {
            width: rect.w,
            height: rect.h,
            x: rect.x,
            y: rect.y,
            pictures: self.cx.pictures,
        };
        if cx == self.cx && self.rendered && !self.app.awaits_allocation() {
            return PluginSurfacePublication::default();
        }
        self.cx = cx;
        self.app.resized(cx);
        self.render()
    }

    /// Publish for presenters drawing pictures as `capabilities` says: projected pictures a
    /// view's components paint go out as picture draws beside their fallback cells
    /// ([`crate::Element::picture`]). Every presenter the publication reaches must be able to
    /// receive them: a host sets this only after negotiating it with all of them (as
    /// [`crate::StreamedUi`] does). Cells only by default; a change redraws the view.
    pub fn set_picture_capabilities(
        &mut self,
        capabilities: PictureCapabilities,
    ) -> PluginSurfacePublication {
        if self.cx.pictures == capabilities {
            return PluginSurfacePublication::default();
        }
        self.cx.pictures = capabilities;
        // Subtrees built for the old capabilities hold their pictures (or not).
        self.lazy = LazyCache::default();
        if self.rendered {
            self.render()
        } else {
            PluginSurfacePublication::default()
        }
    }

    /// What the view is published for ([`Self::set_picture_capabilities`]).
    #[must_use]
    pub const fn picture_capabilities(&self) -> PictureCapabilities {
        self.cx.pictures
    }

    /// Keyboard focus moved onto (`focused`) or off one of this UI's regions.
    pub fn focus_changed(&mut self, region: &str, focused: bool) -> PluginSurfacePublication {
        self.app
            .focus_changed(region, focused)
            .map_or_else(PluginSurfacePublication::default, |msg| self.send(msg))
    }

    /// Forget the text selection published, after the host refused a
    /// publication that carried it: the next render sends none.
    pub fn without_selection(&mut self) -> PluginSurfacePublication {
        self.selection_dropped = true;
        self.forget_published();
        self.render()
    }

    /// Run `msg` through the app and return what to publish.
    pub fn send(&mut self, msg: A::Msg) -> PluginSurfacePublication {
        self.run(msg).1
    }

    /// Run `msg` through the app: what it asked for, and what to publish.
    pub fn run(&mut self, msg: A::Msg) -> (Effects, PluginSurfacePublication) {
        let mut fx = Effects {
            cx: self.cx,
            ..Effects::default()
        };
        self.app.update(msg, &mut fx);
        let publication = if fx.skip_render {
            PluginSurfacePublication::default()
        } else {
            self.render()
        };
        (fx, publication)
    }

    /// The view, painted and compared with what was published: the change set
    /// that brings the published surfaces up to date (empty when nothing changed).
    pub fn render(&mut self) -> PluginSurfacePublication {
        self.rendered = true;
        let mut painted = self.paint_view();
        let layers = std::mem::take(&mut painted.layers);
        let main = self.mount.surface.clone();
        let mut surfaces = vec![(
            main,
            Some(Shape {
                target: self.mount.target.clone(),
                layer: self.mount.layer,
                z: self.mount.z,
                opaque: self.mount.opaque,
                modal: false,
                passive_focus: false,
                visible: self.app.visible(),
            }),
            painted,
        )];
        let mut placements = Vec::new();
        for layer in layers {
            let id = layer.layer.key.clone();
            placements.push((id.clone(), layer.layer, layer.size));
            surfaces.push((id, None, layer.painted));
        }
        // Region ids are unique across the UI: find the surface holding each.
        let holder = surfaces
            .iter()
            .flat_map(|(id, _, painted)| {
                painted
                    .regions
                    .iter()
                    .map(move |region| (region.local_id.clone(), id.clone()))
            })
            .collect::<BTreeMap<_, _>>();
        for ((id, shape, _), placement) in surfaces.iter_mut().skip(1).zip(placements) {
            debug_assert_eq!(*id, placement.0);
            *shape = layer_shape(&placement.1, placement.2, &holder);
        }
        self.handlers.clear();
        self.live.clear();
        self.modal_regions.clear();
        let mut next = BTreeMap::new();
        for (id, shape, painted) in surfaces {
            // A layer attached to an element that is not shown is not shown.
            let Some(shape) = shape else {
                continue;
            };
            if shape.modal {
                self.modal_regions
                    .extend(painted.regions.iter().map(|region| region.local_id.clone()));
            }
            self.handlers.extend(painted.handlers);
            // The host paints a surface's items in key order: key them in the
            // order they were painted, so what is drawn later shows on top.
            let mut items = painted
                .items
                .into_iter()
                .enumerate()
                .map(|(order, (key, op))| (format!("{order:06}{key}"), op))
                .collect::<BTreeMap<_, _>>();
            // Live content is keyed apart (its keys sort after every painted
            // item's), so patching it never disturbs the view's keys.
            let mut links = painted.links;
            for handle in painted.live {
                let mut live = live_items(&handle);
                let refused = handle
                    .inner
                    .lock()
                    .map_or_default(|state| links.join(&state.links));
                for op in live.iter_mut().filter_map(|(_, item)| item.as_op_mut()) {
                    op.unlink(|key| refused.contains(&key));
                }
                items.extend(live);
                self.live.push((id.clone(), handle));
            }
            next.insert(
                id,
                Published {
                    shape,
                    items,
                    regions: painted.regions,
                    metadata: if self.selection_dropped {
                        None
                    } else {
                        selection_metadata(&painted.text, &painted.roles, painted.metadata)
                    },
                    text_cursor: painted.caret.map(|(x, y)| PluginSurfaceTextCursor { x, y }),
                    links,
                },
            );
        }
        next.values_mut().for_each(Published::settle_links);
        if self
            .focused
            .as_ref()
            .is_some_and(|focused| !self.handlers.contains_key(focused))
        {
            self.focused = None;
        }
        admit_pictures(&mut next, &self.mount.surface);
        let resized = self.embeds_resized(&next);
        let mut publication = self.diff(next);
        // What the app makes of new sizes is published after the change that
        // laid them out.
        for msg in resized {
            publication.changes.extend(self.send(msg).changes);
        }
        publication
    }

    /// The app's messages for embeds `next` lays out at new sizes.
    fn embeds_resized(&mut self, next: &BTreeMap<String, Published>) -> Vec<A::Msg> {
        let sizes = next
            .values()
            .flat_map(|published| published.items.values())
            .filter_map(|item| match item {
                RenderLayerItem::Embed(embed) => {
                    Some((embed.content, (embed.rect.w, embed.rect.h)))
                }
                _ => None,
            })
            .collect::<BTreeMap<_, _>>();
        let resized = sizes
            .iter()
            .filter(|(content, size)| self.embed_sizes.get(*content) != Some(*size))
            .filter_map(|(content, (width, height))| {
                self.app.embed_resized(*content, *width, *height)
            })
            .collect::<Vec<_>>();
        self.embed_sizes = sizes;
        resized
    }

    /// Every surface as last published, whole: for transports that carry
    /// the whole UI each time (a retained state channel).
    #[must_use]
    pub fn whole_surfaces(&self) -> Vec<PluginSurface> {
        let main = &self.mount.surface;
        let mut surfaces = self
            .published
            .iter()
            .map(|(id, surface)| (id != main, whole_surface(&self.mount.owner, id, surface)))
            .collect::<Vec<_>>();
        // The mount's surface first: layers attach to its regions.
        surfaces.sort_by_key(|(layer, _)| *layer);
        surfaces.into_iter().map(|(_, surface)| surface).collect()
    }

    /// Take down every surface this UI published (its own and its layers'),
    /// leaving the owner's other surfaces.
    pub fn take_down(&mut self) -> PluginSurfacePublication {
        let changes = std::mem::take(&mut self.published)
            .into_keys()
            .map(|local_id| bmux_plugin::surface::PluginSurfaceChange::Remove { local_id })
            .collect();
        PluginSurfacePublication::new(changes)
    }

    /// Forget what was published, so the next render publishes every surface
    /// whole: after a change set was rejected (the registry no longer holds
    /// what it patches).
    pub fn forget_published(&mut self) {
        self.published.clear();
    }

    /// The view, painted at the surface's size. Before the host gives the
    /// surface a size, the view draws at the size it needs; the host clips it
    /// to what it allocates.
    fn paint_view(&mut self) -> Painted<A::Msg> {
        let mut view = self.app.view(&self.cx);
        view.expand(&self.lazy, "");
        let mut painted = Painted::default();
        self.lazy.used.clear();
        let natural = if self.cx.width == 0 || self.cx.height == 0 {
            view.measure(&self.lazy)
        } else {
            (0, 0)
        };
        let width = if self.cx.width == 0 {
            natural.0
        } else {
            self.cx.width
        };
        let height = if self.cx.height == 0 {
            natural.1
        } else {
            self.cx.height
        };
        view.paint(
            ExtensionRect::new(0, 0, width, height),
            "",
            &mut self.lazy,
            &mut painted,
        );
        let used = std::mem::take(&mut self.lazy.used);
        self.lazy.memos.retain(|path, _| used.contains(path));
        painted
    }

    /// Live handles' changes, without running the view.
    pub fn flush_live(&mut self) -> PluginSurfacePublication {
        let mut patches: BTreeMap<String, (Vec<PluginSurfaceItemChange>, RenderLinks)> =
            BTreeMap::new();
        for (surface, handle) in &self.live {
            let Some(published) = self.published.get_mut(surface) else {
                continue;
            };
            let Ok(mut state) = handle.inner.lock() else {
                continue;
            };
            if !state.dirty {
                continue;
            }
            state.dirty = false;
            let links = state.links.clone();
            drop(state);
            let prefix = live_prefix(handle);
            let mut next = live_items(handle).into_iter().collect::<BTreeMap<_, _>>();
            let (changes, sent) = patches.entry(surface.clone()).or_default();
            // The table without what only the replaced items named has room for the new links.
            let held = published.links.clone();
            published.links.retain_named(
                published
                    .items
                    .iter()
                    .filter(|(key, _)| !key.starts_with(&prefix))
                    .filter_map(|(_, item)| item.as_op()),
            );
            let refused = published.links.join(&links);
            for op in next.values_mut().filter_map(RenderLayerItem::as_op_mut) {
                op.unlink(|key| refused.contains(&key) || published.links.get(key).is_none());
            }
            let removed = published
                .items
                .keys()
                .filter(|key| key.starts_with(&prefix) && !next.contains_key(*key))
                .cloned()
                .collect::<Vec<_>>();
            for key in removed {
                published.items.remove(&key);
                changes.push(PluginSurfaceItemChange::Remove(RenderSceneItemKey::new(
                    key,
                )));
            }
            for (key, item) in next {
                if published.items.get(&key) != Some(&item) {
                    published.items.insert(key.clone(), item.clone());
                    changes.push(PluginSurfaceItemChange::Upsert(scene_item(&key, item)));
                }
            }
            published.retain_named_links();
            // One table holds both: the surface's own holds as many links as this can.
            let _ = sent.join(&published.links.since(&held));
        }
        PluginSurfacePublication::new(
            patches
                .into_iter()
                .filter(|(_, (items, links))| !items.is_empty() || !links.is_empty())
                .map(|(local_id, (items, links))| {
                    PluginSurfaceChange::Patch(PluginSurfacePatch {
                        local_id,
                        items,
                        links,
                        ..PluginSurfacePatch::default()
                    })
                })
                .collect(),
        )
    }

    /// The changes from what was published to `next`: removals first (so no
    /// surface is left attached to a region going away), then the mount's
    /// surface, then its layers.
    fn diff(&mut self, next: BTreeMap<String, Published>) -> PluginSurfacePublication {
        let mut changes = self
            .published
            .keys()
            .filter(|id| !next.contains_key(*id))
            .map(|id| PluginSurfaceChange::Remove {
                local_id: id.clone(),
            })
            .collect::<Vec<_>>();
        let main = self.mount.surface.clone();
        let mut ordered = next.into_iter().collect::<Vec<_>>();
        ordered.sort_by_key(|(id, _)| *id != main);
        // Every surface's input arrives at the mount's endpoint: region ids
        // are unique across the UI.
        let endpoint = self.mount.endpoint();
        let mut published = BTreeMap::new();
        for (id, mut surface) in ordered {
            for region in &mut surface.regions {
                region.endpoint = Some(endpoint.clone());
            }
            match self.published.get(&id) {
                Some(previous) if previous.shape == surface.shape => {
                    if let Some(patch) = patch(&id, previous, &surface) {
                        changes.push(PluginSurfaceChange::Patch(patch));
                    }
                }
                _ => changes.push(PluginSurfaceChange::Upsert(whole_surface(
                    &self.mount.owner,
                    &id,
                    &surface,
                ))),
            }
            published.insert(id, surface);
        }
        self.published = published;
        PluginSurfacePublication::new(changes)
    }

    /// The host's input on this UI: the app's message for it, run, and what to
    /// publish. Hover is the host's: it never reaches the app.
    pub fn input(
        &mut self,
        event: &AttachInputEvent,
    ) -> (AttachInputResult, PluginSurfacePublication) {
        // A host outside this process reports the space it gave the UI.
        if let AttachInput::Allocation(rect) = event.input() {
            let consumed = AttachInputResult {
                consumed: true,
                ..AttachInputResult::default()
            };
            return (consumed, self.allocate(rect));
        }
        let region = event
            .target
            .as_ref()
            .map(|target| target.region.clone())
            .or_else(|| event.hook_id.rsplit(':').next().map(str::to_owned));
        let modal = region
            .as_ref()
            .is_some_and(|region| self.modal_regions.contains(region));
        let mut pointer_capture = None;
        let msg = match event.input() {
            AttachInput::Pointer(pointer) => {
                let (msg, capture) = self.pointer_message(region, &pointer, event);
                pointer_capture = capture;
                msg
            }
            AttachInput::Key {
                key,
                phase: AttachKeyPhase::Press | AttachKeyPhase::Repeat,
            } => region
                .as_ref()
                .filter(|region| self.handlers.contains_key(*region))
                .or(self.focused.as_ref())
                .and_then(|region| self.handlers.get(region))
                .and_then(|handlers| handlers.key.as_ref())
                .and_then(|on_key| on_key(key))
                .or_else(|| self.app.key(key, event.modifiers, false)),
            AttachInput::Shortcut { key } => self.app.key(key, event.modifiers, true),
            _ => None,
        };
        let held = (pointer_capture.is_some() || modal) && msg.is_none();
        let (mut result, publication) = self.dispatch(msg);
        if held {
            // A press or release an element follows is taken even when it
            // sends nothing (a press on a button, a release off it), and so is
            // anything on a modal surface (a menu takes input while it is open).
            result.consumed = true;
        }
        match pointer_capture {
            // A press an element follows keeps the pointer while it is held,
            // across the republications its drag feedback makes.
            Some(true) if result.consumed && !result.release_capture => {
                result.capture_pointer = true;
                result.preserve_capture_across_revisions = true;
            }
            // The release ends the press's hold, unless the update took the
            // keyboard (a menu item that opens an editor).
            Some(false) if result.consumed && result.capture_keyboard.is_empty() => {
                result.release_capture = true;
            }
            _ => {}
        }
        (result, publication)
    }

    /// Text pasted while this UI had focus.
    pub fn paste(&mut self, text: &str) -> (AttachInputResult, PluginSurfacePublication) {
        let msg = self
            .focused
            .as_ref()
            .and_then(|region| self.handlers.get(region))
            .and_then(|handlers| handlers.paste.as_ref())
            .map(|on_paste| on_paste(text))
            .or_else(|| self.app.paste(text));
        self.dispatch(msg)
    }

    /// Keyboard focus left this UI.
    pub fn focus_lost(&mut self) -> PluginSurfacePublication {
        let msg = self
            .focused
            .take()
            .and_then(|region| self.handlers.get(&region))
            .and_then(|handlers| handlers.focus_lost.clone())
            .or_else(|| self.app.focus_lost());
        msg.map_or_else(PluginSurfacePublication::default, |msg| self.send(msg))
    }

    /// Run `msg` as input: what the host should do (capture, call a service,
    /// show a status) and what to publish. `None` declines the input.
    pub fn dispatch(
        &mut self,
        msg: Option<A::Msg>,
    ) -> (AttachInputResult, PluginSurfacePublication) {
        let Some(msg) = msg else {
            return (
                AttachInputResult::default(),
                PluginSurfacePublication::default(),
            );
        };
        let (fx, publication) = self.run(msg);
        let result = AttachInputResult {
            consumed: !fx.pass_through,
            preserve_focus: fx.preserve_focus,
            capture_keyboard: if fx.capture == Some(Capture::Keyboard) {
                vec!["*".to_owned()]
            } else {
                Vec::new()
            },
            release_capture: fx.capture == Some(Capture::Release),
            dirty: !publication.is_empty(),
            status_message: fx.status,
            service_invocation: fx.invocation,
            ..AttachInputResult::default()
        };
        (result, publication)
    }

    /// The message for a pointer event, and whether the pointer is now held by
    /// an element following it (`Some(true)`) or released (`Some(false)`).
    fn pointer_message(
        &mut self,
        region: Option<String>,
        pointer: &AttachPointerInput,
        event: &AttachInputEvent,
    ) -> (Option<A::Msg>, Option<bool>) {
        // A press captures the pointer: its drags and release go where it began.
        let region = match pointer.phase {
            AttachPointerPhase::Drag | AttachPointerPhase::Up => self.pressed.clone().or(region),
            _ => region,
        };
        let held = self.pressed.is_some();
        if pointer.phase == AttachPointerPhase::Up {
            self.pressed = None;
        }
        let Some(handlers) = region.as_ref().and_then(|region| self.handlers.get(region)) else {
            return (None, None);
        };
        if let Some(on_pointer) = &handlers.pointer {
            let local = Pointer {
                phase: pointer.phase,
                button: pointer.button,
                x: i32::from(pointer.col) - i32::from(handlers.rect.x),
                y: i32::from(pointer.row) - i32::from(handlers.rect.y),
                col: pointer.col,
                row: pointer.row,
                screen_x: pointer.screen_col,
                screen_y: pointer.screen_row,
                clicks: pointer.clicks,
                modifiers: event.modifiers,
            };
            if let Some(msg) = on_pointer(&local) {
                let capture = match pointer.phase {
                    AttachPointerPhase::Down => {
                        self.pressed.clone_from(&region);
                        Some(true)
                    }
                    AttachPointerPhase::Drag => Some(true),
                    AttachPointerPhase::Up => held.then_some(false),
                    _ => None,
                };
                return (Some(msg), capture);
            }
        }
        if handlers.activate.is_some()
            && pointer
                .button
                .is_none_or(|button| button == AttachPointerButton::Left)
        {
            return match pointer.phase {
                AttachPointerPhase::Down => {
                    self.pressed.clone_from(&region);
                    (None, Some(true))
                }
                AttachPointerPhase::Up => {
                    let rect = handlers.rect;
                    let inside = (rect.x..rect.right()).contains(&pointer.col)
                        && (rect.y..rect.bottom()).contains(&pointer.row);
                    (
                        inside.then(|| handlers.activate.clone()).flatten(),
                        Some(false),
                    )
                }
                _ => (None, None),
            };
        }
        let msg = match pointer.phase {
            AttachPointerPhase::Down => {
                self.pressed.clone_from(&region);
                if handlers.key.is_some() || handlers.paste.is_some() {
                    self.focused.clone_from(&region);
                }
                match pointer.button {
                    Some(AttachPointerButton::Right) => handlers.right_click.clone(),
                    Some(AttachPointerButton::Left) | None => {
                        if pointer.clicks >= 2 {
                            handlers
                                .double_click
                                .clone()
                                .or_else(|| handlers.click.clone())
                        } else {
                            handlers.click.clone()
                        }
                    }
                    _ => None,
                }
            }
            AttachPointerPhase::Wheel => handlers
                .scroll
                .as_ref()
                .map(|on_scroll| on_scroll(pointer.wheel_delta)),
            _ => None,
        };
        (msg, None)
    }
}

/// Where a layer goes and how it stacks, or `None` when what it is attached
/// to is not shown.
fn layer_shape(
    layer: &Layer,
    size: (u16, u16),
    holder: &BTreeMap<String, String>,
) -> Option<Shape> {
    let size = Size::cells(size.0, size.1);
    let placement = match &layer.placement {
        Placement::Attached {
            region,
            side,
            align,
            flip,
        } => OverlayPlacement::Attached {
            surface: holder.get(region)?.clone(),
            region: region.clone(),
            side: *side,
            align: *align,
            size,
            flip: *flip,
        },
        Placement::Anchored {
            area,
            anchor,
            margin,
        } => OverlayPlacement::Anchored {
            area: *area,
            anchor: *anchor,
            size,
            margin: *margin,
        },
    };
    Some(Shape {
        target: PluginSurfaceTarget::Overlay(placement),
        layer: layer.layer,
        z: layer.z,
        opaque: layer.opaque,
        modal: layer.modal,
        passive_focus: layer.passive_focus,
        visible: true,
    })
}

/// Leave to their fallback cells the picture draws a receiver would refuse: past
/// [`MAX_SURFACE_PICTURE_DRAWS`] on a surface, or past what one publisher's
/// [`PictureBudget`] admits (the mount's surface first, then its layers; each in paint order).
/// The cells are painted either way, so every presenter still shows them.
///
/// [`MAX_SURFACE_PICTURE_DRAWS`]: bmux_presentation_scene::picture::MAX_SURFACE_PICTURE_DRAWS
/// [`PictureBudget`]: bmux_presentation_scene::picture::PictureBudget
fn admit_pictures(next: &mut BTreeMap<String, Published>, main: &str) {
    use bmux_presentation_scene::picture::{MAX_SURFACE_PICTURE_DRAWS, PictureBudget};
    let mut budget = PictureBudget::default();
    let mut ordered = next.iter_mut().collect::<Vec<_>>();
    ordered.sort_by_key(|(id, _)| id.as_str() != main);
    for (_, published) in ordered {
        let mut drawn = 0_usize;
        published.items.retain(|_, item| match item {
            RenderLayerItem::Picture(draw) => {
                let admitted = drawn < MAX_SURFACE_PICTURE_DRAWS && budget.admit(draw);
                drawn += usize::from(admitted);
                admitted
            }
            _ => true,
        });
    }
}

/// The patch from `previous` to `next`, if they differ.
fn patch(id: &str, previous: &Published, next: &Published) -> Option<PluginSurfacePatch> {
    let mut patch = PluginSurfacePatch {
        local_id: id.to_owned(),
        ..PluginSurfacePatch::default()
    };
    for key in previous.items.keys() {
        if !next.items.contains_key(key) {
            patch
                .items
                .push(PluginSurfaceItemChange::Remove(RenderSceneItemKey::new(
                    key.clone(),
                )));
        }
    }
    for (key, item) in &next.items {
        if previous.items.get(key) != Some(item) {
            patch.items.push(PluginSurfaceItemChange::Upsert(scene_item(
                key,
                item.clone(),
            )));
        }
    }
    if previous.regions != next.regions {
        patch.interactive_regions = Some(next.regions.clone());
    }
    if previous.metadata != next.metadata {
        patch.metadata = Some(next.metadata.clone());
    }
    if previous.text_cursor != next.text_cursor {
        patch.text_cursor = Some(next.text_cursor);
    }
    // The host drops links as items stop naming them, so what it holds is `previous`'s. A link
    // that only replaces another of its key is a change too: the host still shows the other.
    patch.links = next.links.since(&previous.links);
    let unchanged = patch.items.is_empty()
        && patch.links.is_empty()
        && patch.interactive_regions.is_none()
        && patch.metadata.is_none()
        && patch.text_cursor.is_none();
    (!unchanged).then_some(patch)
}

fn whole_surface(owner: &str, id: &str, surface: &Published) -> PluginSurface {
    PluginSurface {
        id: PluginSurfaceId::keyed(owner, id),
        revision: 1,
        target: surface.shape.target.clone(),
        clip_rect: None,
        accepts_input: true,
        interactive_regions: surface.regions.clone(),
        layer: surface.shape.layer,
        z: surface.shape.z,
        opaque: surface.shape.opaque,
        modal: surface.shape.modal,
        visible: surface.shape.visible,
        ops: Vec::new(),
        items: surface
            .items
            .iter()
            .map(|(key, item)| scene_item(key, item.clone()))
            .collect(),
        metadata: surface.metadata.clone(),
        text_cursor: surface.text_cursor,
        passive_focus: surface.shape.passive_focus,
        links: surface.links.clone(),
    }
}

fn live_prefix(handle: &LiveHandle) -> String {
    handle
        .inner
        .lock()
        .map_or_default(|state| format!("live:{}#", state.key))
}

/// A live handle's items, placed where the view last put it.
fn scene_item(key: &str, item: RenderLayerItem) -> RenderSceneItem {
    RenderSceneItem {
        key: RenderSceneItemKey::new(key),
        z: 0,
        item,
    }
}

fn live_items(handle: &LiveHandle) -> Vec<(String, RenderLayerItem)> {
    let Ok(state) = handle.inner.lock() else {
        return Vec::new();
    };
    let Some((x, y)) = state.origin else {
        return Vec::new();
    };
    let area = ExtensionRect::new(x, y, u16::MAX - x, u16::MAX - y);
    state
        .ops
        .iter()
        .enumerate()
        .filter_map(|(index, op)| {
            offset_clipped(op.clone(), area).map(|op| {
                (
                    format!("live:{}#{index}", state.key),
                    RenderLayerItem::Op(op),
                )
            })
        })
        .collect()
}

/// Selection metadata for the text a view shows, so copying it just works.
fn selection_metadata(
    text: &[(String, ExtensionRect, String)],
    roles: &[(String, ExtensionRect, String)],
    painted: Vec<crate::element::PaintedMetadata>,
) -> Option<PluginSurfaceMetadata> {
    use bmux_tui::geometry::Rect;
    use bmux_tui::selection::{SelectionScene, SelectionScope, plain_text_fragments};
    if text.is_empty() && roles.is_empty() && painted.is_empty() {
        return None;
    }
    // Components painted their own metadata; the view's text adds to it.
    let mut selection = SelectionScene::new();
    let mut contents = BTreeMap::new();
    let mut painted_semantics = None::<bmux_tui::semantic::SemanticScene>;
    for painted in painted {
        for scope in painted.selection.scopes() {
            selection.push_scope(scope.clone());
        }
        for fragment in painted.selection.fragments() {
            selection.push_fragment(fragment.clone());
        }
        contents.extend(painted.text);
        match &mut painted_semantics {
            None => painted_semantics = Some(painted.semantics),
            Some(semantics) => {
                for region in painted.semantics.regions() {
                    semantics.push(region.clone());
                }
            }
        }
    }
    let semantics = (!roles.is_empty() || painted_semantics.is_some()).then(|| {
        let mut scene = painted_semantics.unwrap_or_default();
        for (id, area, role) in roles {
            scene.push(bmux_tui::semantic::SemanticRegion::new(
                id.clone(),
                Rect::new(area.x, area.y, area.w, area.h),
                role.clone(),
            ));
        }
        scene
    });
    for (order, (id, area, shown)) in text.iter().enumerate() {
        let area = Rect::new(area.x, area.y, area.w, area.h);
        selection.push_scope(SelectionScope::new(id.clone(), area));
        for fragment in plain_text_fragments(
            id.clone(),
            id.clone(),
            area,
            u64::try_from(order).unwrap_or(u64::MAX),
            shown,
            0,
            0,
        ) {
            selection.push_fragment(fragment);
        }
        contents.insert(id.clone().into(), shown.clone());
    }
    Some(PluginSurfaceMetadata {
        selection: Some(selection),
        semantics,
        text: contents,
    })
}
