//! Running a [`PluginUi`]: views painted, diffed against what was published,
//! sent as change sets, and input turned back into the app's messages.

use std::collections::BTreeMap;

use bmux_plugin::surface::{
    PluginSurface, PluginSurfaceChange, PluginSurfaceId, PluginSurfaceItemChange,
    PluginSurfaceMetadata, PluginSurfacePatch, PluginSurfacePublication, PluginSurfaceRegion,
    PluginSurfaceTarget, PluginSurfaceTextCursor,
};
use bmux_plugin::{
    AttachInput, AttachInputEndpoint, AttachInputEvent, AttachInputResult, AttachKeyPhase,
    AttachPointerButton, AttachPointerInput, AttachPointerPhase, ExtensionRect, RenderOp,
    RenderSceneItem, RenderSceneItemKey,
};
use bmux_presentation_scene::scene::{OverlayPlacement, Size};

use crate::element::{
    Element, Handlers, Layer, LazyCache, LiveHandle, Painted, Placement, Pointer, offset_clipped,
};

/// What a view is drawn for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ViewCx {
    /// The cells the host gave the surface.
    pub width: u16,
    pub height: u16,
}

/// What an update asks of the runtime besides redrawing.
#[derive(Debug, Default)]
pub struct Effects {
    pub status: Option<String>,
    pub skip_render: bool,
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
}

/// A plugin UI: state, a view of it, and the messages that change it.
///
/// The runtime owns everything else: identities and revisions, publishing only
/// what changed, input routing, hover and focus styling, and copyable text.
pub trait PluginUi {
    type Msg: Clone + Send + 'static;

    fn view(&self, cx: &ViewCx) -> Element<Self::Msg>;

    fn update(&mut self, msg: Self::Msg, fx: &mut Effects);
}

/// Where a UI's surface is shown and how it stacks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    /// The publishing plugin.
    pub owner: String,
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
            surface: surface.into(),
            target,
            layer: 0,
            z: 0,
            opaque: true,
        }
    }

    /// The endpoint input on this UI arrives at.
    #[must_use]
    pub fn endpoint(&self) -> AttachInputEndpoint {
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
    items: BTreeMap<String, RenderOp>,
    regions: Vec<PluginSurfaceRegion>,
    metadata: Option<PluginSurfaceMetadata>,
    text_cursor: Option<PluginSurfaceTextCursor>,
}

/// What a surface change can only make with a whole new surface.
#[derive(Clone, PartialEq, Eq)]
struct Shape {
    target: PluginSurfaceTarget,
    layer: i16,
    z: i32,
    opaque: bool,
    modal: bool,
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
    status: Option<String>,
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
            status: None,
        }
    }

    #[must_use]
    pub const fn app(&self) -> &A {
        &self.app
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

    /// The host gave the surface `width` by `height` cells.
    pub fn resize(&mut self, width: u16, height: u16) -> PluginSurfacePublication {
        let cx = ViewCx { width, height };
        if cx == self.cx && self.rendered {
            return PluginSurfacePublication::default();
        }
        self.cx = cx;
        self.render()
    }

    /// Run `msg` through the app and return what to publish.
    pub fn send(&mut self, msg: A::Msg) -> PluginSurfacePublication {
        let mut fx = Effects::default();
        self.app.update(msg, &mut fx);
        if fx.status.is_some() {
            self.status = fx.status;
        }
        if fx.skip_render {
            return PluginSurfacePublication::default();
        }
        self.render()
    }

    /// The view, painted and compared with what was published: the change set
    /// that brings the published surfaces up to date (empty when nothing changed).
    pub fn render(&mut self) -> PluginSurfacePublication {
        self.rendered = true;
        let mut view = self.app.view(&self.cx);
        view.expand(&self.lazy, "");
        let mut painted = Painted::default();
        self.lazy.used.clear();
        view.paint(
            ExtensionRect::new(0, 0, self.cx.width, self.cx.height),
            "",
            &mut self.lazy,
            &mut painted,
        );
        let used = std::mem::take(&mut self.lazy.used);
        self.lazy.memos.retain(|path, _| used.contains(path));
        let layers = std::mem::take(&mut painted.layers);
        let main = self.mount.surface.clone();
        let mut surfaces = vec![(
            main.clone(),
            Some(Shape {
                target: self.mount.target.clone(),
                layer: self.mount.layer,
                z: self.mount.z,
                opaque: self.mount.opaque,
                modal: false,
            }),
            painted,
        )];
        let mut placements = Vec::new();
        for layer in layers {
            let id = format!("{main}/{}", layer.layer.key);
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
        let mut next = BTreeMap::new();
        for (id, shape, painted) in surfaces {
            // A layer attached to an element that is not shown is not shown.
            let Some(shape) = shape else {
                continue;
            };
            self.handlers.extend(painted.handlers);
            let mut items = painted.items;
            for handle in painted.live {
                items.extend(live_items(&handle));
                self.live.push((id.clone(), handle));
            }
            next.insert(
                id,
                Published {
                    shape,
                    items,
                    regions: painted.regions,
                    metadata: selection_metadata(&painted.text),
                    text_cursor: painted.caret.map(|(x, y)| PluginSurfaceTextCursor { x, y }),
                },
            );
        }
        if self
            .focused
            .as_ref()
            .is_some_and(|focused| !self.handlers.contains_key(focused))
        {
            self.focused = None;
        }
        self.diff(next)
    }

    /// Live handles' changes, without running the view.
    pub fn flush_live(&mut self) -> PluginSurfacePublication {
        let mut patches: BTreeMap<String, Vec<PluginSurfaceItemChange>> = BTreeMap::new();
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
            drop(state);
            let prefix = live_prefix(handle);
            let next = live_items(handle).into_iter().collect::<BTreeMap<_, _>>();
            let changes = patches.entry(surface.clone()).or_default();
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
            for (key, op) in next {
                if published.items.get(&key) != Some(&op) {
                    published.items.insert(key.clone(), op.clone());
                    changes.push(PluginSurfaceItemChange::Upsert(RenderSceneItem::op(
                        RenderSceneItemKey::new(key),
                        0,
                        op,
                    )));
                }
            }
        }
        PluginSurfacePublication::new(
            patches
                .into_iter()
                .filter(|(_, items)| !items.is_empty())
                .map(|(local_id, items)| {
                    PluginSurfaceChange::Patch(PluginSurfacePatch {
                        local_id,
                        items,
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
        let region = event
            .target
            .as_ref()
            .map(|target| target.region.clone())
            .or_else(|| event.hook_id.rsplit(':').next().map(str::to_owned));
        let msg = match event.input() {
            AttachInput::Pointer(pointer) => self.pointer_message(region, &pointer),
            AttachInput::Key {
                key,
                phase: AttachKeyPhase::Press | AttachKeyPhase::Repeat,
            } => region
                .as_ref()
                .filter(|region| self.handlers.contains_key(*region))
                .or(self.focused.as_ref())
                .and_then(|region| self.handlers.get(region))
                .and_then(|handlers| handlers.key.as_ref())
                .and_then(|on_key| on_key(key)),
            _ => None,
        };
        self.dispatch(msg)
    }

    /// Text pasted while this UI had focus.
    pub fn paste(&mut self, text: &str) -> (AttachInputResult, PluginSurfacePublication) {
        let msg = self
            .focused
            .as_ref()
            .and_then(|region| self.handlers.get(region))
            .and_then(|handlers| handlers.paste.as_ref())
            .map(|on_paste| on_paste(text));
        self.dispatch(msg)
    }

    /// Keyboard focus left this UI.
    pub fn focus_lost(&mut self) -> PluginSurfacePublication {
        let msg = self
            .focused
            .take()
            .and_then(|region| self.handlers.get(&region))
            .and_then(|handlers| handlers.focus_lost.clone());
        msg.map_or_else(PluginSurfacePublication::default, |msg| self.send(msg))
    }

    fn dispatch(&mut self, msg: Option<A::Msg>) -> (AttachInputResult, PluginSurfacePublication) {
        let Some(msg) = msg else {
            return (
                AttachInputResult::default(),
                PluginSurfacePublication::default(),
            );
        };
        let publication = self.send(msg);
        let result = AttachInputResult {
            consumed: true,
            status_message: self.status.take(),
            ..AttachInputResult::default()
        };
        (result, publication)
    }

    fn pointer_message(
        &mut self,
        region: Option<String>,
        pointer: &AttachPointerInput,
    ) -> Option<A::Msg> {
        // A press captures the pointer: its drags and release go where it began.
        let region = match pointer.phase {
            AttachPointerPhase::Drag | AttachPointerPhase::Up => self.pressed.clone().or(region),
            _ => region,
        };
        if pointer.phase == AttachPointerPhase::Up {
            self.pressed = None;
        }
        let handlers = region
            .as_ref()
            .and_then(|region| self.handlers.get(region))?;
        if let Some(on_pointer) = &handlers.pointer {
            let local = Pointer {
                phase: pointer.phase,
                button: pointer.button,
                x: i32::from(pointer.col) - i32::from(handlers.rect.x),
                y: i32::from(pointer.row) - i32::from(handlers.rect.y),
                screen_x: pointer.screen_col,
                screen_y: pointer.screen_row,
                clicks: pointer.clicks,
            };
            if let Some(msg) = on_pointer(&local) {
                if pointer.phase == AttachPointerPhase::Down {
                    self.pressed.clone_from(&region);
                }
                return Some(msg);
            }
        }
        match pointer.phase {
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
        }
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
    })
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
    for (key, op) in &next.items {
        if previous.items.get(key) != Some(op) {
            patch
                .items
                .push(PluginSurfaceItemChange::Upsert(RenderSceneItem::op(
                    RenderSceneItemKey::new(key.clone()),
                    0,
                    op.clone(),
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
    let unchanged = patch.items.is_empty()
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
        visible: true,
        ops: Vec::new(),
        items: surface
            .items
            .iter()
            .map(|(key, op)| {
                RenderSceneItem::op(RenderSceneItemKey::new(key.clone()), 0, op.clone())
            })
            .collect(),
        metadata: surface.metadata.clone(),
        text_cursor: surface.text_cursor,
    }
}

fn live_prefix(handle: &LiveHandle) -> String {
    handle
        .inner
        .lock()
        .map(|state| format!("live:{}#", state.key))
        .unwrap_or_default()
}

/// A live handle's items, placed where the view last put it.
fn live_items(handle: &LiveHandle) -> Vec<(String, RenderOp)> {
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
            offset_clipped(op.clone(), area).map(|op| (format!("live:{}#{index}", state.key), op))
        })
        .collect()
}

/// Selection metadata for the text a view shows, so copying it just works.
fn selection_metadata(text: &[(String, ExtensionRect, String)]) -> Option<PluginSurfaceMetadata> {
    use bmux_tui::geometry::Rect;
    use bmux_tui::selection::{SelectionScene, SelectionScope, plain_text_fragments};
    if text.is_empty() {
        return None;
    }
    let mut selection = SelectionScene::new();
    let mut contents = BTreeMap::new();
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
        semantics: None,
        text: contents,
    })
}
