//! Running a [`PluginUi`]: views painted, diffed against what was published,
//! sent as change sets, and input turned back into the app's messages.

use std::collections::BTreeMap;

use bmux_plugin::surface::{
    PluginSurface, PluginSurfaceChange, PluginSurfaceId, PluginSurfaceItemChange,
    PluginSurfaceMetadata, PluginSurfacePatch, PluginSurfacePublication, PluginSurfaceRegion,
    PluginSurfaceTarget,
};
use bmux_plugin::{
    AttachInput, AttachInputEndpoint, AttachInputEvent, AttachInputResult, AttachKeyPhase,
    AttachPointerPhase, ExtensionRect, RenderOp, RenderSceneItem, RenderSceneItemKey,
};

use crate::element::{Element, Handlers, LazyCache, LiveHandle, Painted, offset_clipped};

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

/// What the runtime last published.
#[derive(Default)]
struct Published {
    items: BTreeMap<String, RenderOp>,
    regions: Vec<PluginSurfaceRegion>,
    metadata: Option<PluginSurfaceMetadata>,
}

/// A [`PluginUi`] and everything published for it.
pub struct UiRuntime<A: PluginUi> {
    app: A,
    mount: Mount,
    cx: ViewCx,
    published: Option<Published>,
    handlers: BTreeMap<String, Handlers<A::Msg>>,
    lazy: LazyCache<A::Msg>,
    live: Vec<LiveHandle>,
    focused: Option<String>,
    status: Option<String>,
}

impl<A: PluginUi> UiRuntime<A> {
    #[must_use]
    pub fn new(app: A, mount: Mount) -> Self {
        Self {
            app,
            mount,
            cx: ViewCx::default(),
            published: None,
            handlers: BTreeMap::new(),
            lazy: LazyCache::default(),
            live: Vec::new(),
            focused: None,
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

    /// Change the app's state from outside its messages (data arriving), and
    /// return what to publish.
    pub fn with_app(&mut self, change: impl FnOnce(&mut A)) -> PluginSurfacePublication {
        change(&mut self.app);
        self.render()
    }

    /// The host gave the surface `width` by `height` cells.
    pub fn resize(&mut self, width: u16, height: u16) -> PluginSurfacePublication {
        let cx = ViewCx { width, height };
        if cx == self.cx && self.published.is_some() {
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
    /// that brings the published surface up to date (empty when nothing changed).
    pub fn render(&mut self) -> PluginSurfacePublication {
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
        self.handlers = painted.handlers;
        self.live = painted.live;
        let mut items = painted.items;
        for handle in &self.live {
            items.extend(live_items(handle));
        }
        let metadata = selection_metadata(&painted.text);
        self.diff(items, painted.regions, metadata)
    }

    /// Live handles' changes, without running the view.
    pub fn flush_live(&mut self) -> PluginSurfacePublication {
        let Some(published) = self.published.as_mut() else {
            return PluginSurfacePublication::default();
        };
        let mut changes = Vec::new();
        for handle in &self.live {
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
        if changes.is_empty() {
            return PluginSurfacePublication::default();
        }
        PluginSurfacePublication::new(vec![PluginSurfaceChange::Patch(PluginSurfacePatch {
            local_id: self.mount.surface.clone(),
            items: changes,
            ..PluginSurfacePatch::default()
        })])
    }

    fn diff(
        &mut self,
        items: BTreeMap<String, RenderOp>,
        regions: Vec<PluginSurfaceRegion>,
        metadata: Option<PluginSurfaceMetadata>,
    ) -> PluginSurfacePublication {
        let endpoint = self.mount.endpoint();
        let regions = regions
            .into_iter()
            .map(|region| region.endpoint(endpoint.clone()))
            .collect::<Vec<_>>();
        let Some(published) = self.published.as_mut() else {
            let surface = self.surface(&items, regions.clone(), metadata.clone());
            self.published = Some(Published {
                items,
                regions,
                metadata,
            });
            return PluginSurfacePublication::new(vec![PluginSurfaceChange::Upsert(surface)]);
        };
        let mut patch = PluginSurfacePatch {
            local_id: self.mount.surface.clone(),
            ..PluginSurfacePatch::default()
        };
        for key in published.items.keys() {
            if !items.contains_key(key) {
                patch
                    .items
                    .push(PluginSurfaceItemChange::Remove(RenderSceneItemKey::new(
                        key.clone(),
                    )));
            }
        }
        for (key, op) in &items {
            if published.items.get(key) != Some(op) {
                patch
                    .items
                    .push(PluginSurfaceItemChange::Upsert(RenderSceneItem::op(
                        RenderSceneItemKey::new(key.clone()),
                        0,
                        op.clone(),
                    )));
            }
        }
        if published.regions != regions {
            patch.interactive_regions = Some(regions.clone());
            published.regions = regions;
        }
        if published.metadata != metadata {
            patch.metadata = Some(metadata.clone());
            published.metadata = metadata;
        }
        published.items = items;
        if patch
            == (PluginSurfacePatch {
                local_id: self.mount.surface.clone(),
                ..PluginSurfacePatch::default()
            })
        {
            return PluginSurfacePublication::default();
        }
        PluginSurfacePublication::new(vec![PluginSurfaceChange::Patch(patch)])
    }

    fn surface(
        &self,
        items: &BTreeMap<String, RenderOp>,
        regions: Vec<PluginSurfaceRegion>,
        metadata: Option<PluginSurfaceMetadata>,
    ) -> PluginSurface {
        PluginSurface {
            id: PluginSurfaceId::keyed(&self.mount.owner, &self.mount.surface),
            revision: 1,
            target: self.mount.target.clone(),
            clip_rect: None,
            accepts_input: true,
            interactive_regions: regions,
            layer: self.mount.layer,
            z: self.mount.z,
            opaque: self.mount.opaque,
            modal: false,
            visible: true,
            ops: Vec::new(),
            items: items
                .iter()
                .map(|(key, op)| {
                    RenderSceneItem::op(RenderSceneItemKey::new(key.clone()), 0, op.clone())
                })
                .collect(),
            metadata,
            text_cursor: None,
        }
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
            AttachInput::Pointer(pointer) => {
                let handlers = region.as_ref().and_then(|region| self.handlers.get(region));
                match pointer.phase {
                    AttachPointerPhase::Down => {
                        if handlers.is_some_and(|handlers| handlers.key.is_some()) {
                            self.focused.clone_from(&region);
                        }
                        handlers.and_then(|handlers| {
                            if pointer.clicks >= 2 {
                                handlers
                                    .double_click
                                    .clone()
                                    .or_else(|| handlers.click.clone())
                            } else {
                                handlers.click.clone()
                            }
                        })
                    }
                    AttachPointerPhase::Wheel => handlers
                        .and_then(|handlers| handlers.scroll.as_ref())
                        .map(|on_scroll| on_scroll(pointer.wheel_delta)),
                    _ => None,
                }
            }
            AttachInput::Key {
                key,
                phase: AttachKeyPhase::Press | AttachKeyPhase::Repeat,
            } => region
                .as_ref()
                .or(self.focused.as_ref())
                .and_then(|region| self.handlers.get(region))
                .and_then(|handlers| handlers.key.as_ref())
                .and_then(|on_key| on_key(key)),
            _ => None,
        };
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
