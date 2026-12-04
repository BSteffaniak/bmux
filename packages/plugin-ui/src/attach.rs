//! Mounting a UI in an attach client's presentation: the runtime publishes
//! into its registries, follows its allocation and takes its input, so the
//! author writes only `view` and `update`.

use std::sync::{Arc, Mutex};

use bmux_plugin::AttachPresentationResources;
use bmux_plugin::layout::{PluginLayoutRequest, PluginLayoutSnapshot};
use bmux_plugin::surface::{PluginSurfacePublication, PluginSurfaceTarget};

use crate::runtime::{Mount, PluginUi, UiRuntime};

/// A UI mounted in one attach presentation. Dropping it takes the UI down.
pub struct MountedUi<A: PluginUi> {
    runtime: Arc<Mutex<UiRuntime<A>>>,
    surfaces: Arc<bmux_plugin::surface::PluginSurfaceRegistry>,
    layouts: Arc<bmux_plugin::layout::PluginLayoutRegistry>,
    allocations: Arc<bmux_plugin::layout::AllocationRegistry>,
    input: Arc<bmux_plugin::AttachPresentationInputRegistry>,
    has_layout: bool,
}

impl<A> MountedUi<A>
where
    A: PluginUi + Send + 'static,
{
    /// Show `app` as `mount`'s surface. With a `layout`, the surface is placed
    /// by it (its target must name that layout) and sized by the allocation.
    pub fn mount(
        resources: &AttachPresentationResources,
        app: A,
        mount: Mount,
        layout: Option<PluginLayoutRequest>,
    ) -> Self {
        let owner = mount.owner.clone();
        let endpoint = mount.endpoint();
        let target = mount.target.clone();
        let runtime = Arc::new(Mutex::new(UiRuntime::new(app, mount)));
        let has_layout = layout.is_some();
        if let (Some(request), PluginSurfaceTarget::Layout(id)) = (layout, target) {
            let surfaces = resources.surfaces.clone();
            let ui = runtime.clone();
            let publisher = owner.clone();
            resources.allocations.register(
                id,
                Arc::new(move |rect| {
                    let publication = ui
                        .lock()
                        .map(|mut ui| ui.resize(rect.w, rect.h))
                        .unwrap_or_default();
                    publish(&surfaces, &publisher, publication);
                }),
            );
            let revision = resources
                .layouts
                .owner_revision(&owner)
                .unwrap_or(0)
                .saturating_add(1);
            let _ = resources.layouts.publish(
                &owner,
                PluginLayoutSnapshot {
                    revision,
                    requests: vec![request],
                },
            );
        }
        let surfaces = resources.surfaces.clone();
        let ui = runtime.clone();
        let publisher = owner.clone();
        resources.input.register(
            endpoint.clone(),
            Arc::new(move |event| {
                let (result, publication) = ui.lock().ok()?.input(event);
                publish(&surfaces, &publisher, publication);
                Some(result)
            }),
        );
        let (surfaces, ui, publisher) =
            (resources.surfaces.clone(), runtime.clone(), owner.clone());
        resources.input.register_paste(
            endpoint.clone(),
            Arc::new(move |_hook, text| {
                let Ok(mut ui) = ui.lock() else {
                    return bmux_plugin::AttachInputResult::default();
                };
                let (result, publication) = ui.paste(text);
                drop(ui);
                publish(&surfaces, &publisher, publication);
                result
            }),
        );
        let (surfaces, ui, publisher) = (resources.surfaces.clone(), runtime.clone(), owner);
        resources.input.register_focus_lost(
            endpoint,
            Arc::new(move |_hook| {
                let Ok(mut ui) = ui.lock() else {
                    return false;
                };
                let publication = ui.focus_lost();
                drop(ui);
                let changed = !publication.is_empty();
                publish(&surfaces, &publisher, publication);
                changed
            }),
        );
        let mounted = Self {
            runtime,
            surfaces: resources.surfaces.clone(),
            layouts: resources.layouts.clone(),
            allocations: resources.allocations.clone(),
            input: resources.input.clone(),
            has_layout,
        };
        mounted.publish_with(UiRuntime::render);
        mounted
    }

    /// Change the app's state (data arriving) and publish what changed.
    pub fn update(&self, change: impl FnOnce(&mut A)) {
        self.publish_with(|ui| ui.with_app(change));
    }

    /// Send the app a message and publish what changed.
    pub fn send(&self, msg: A::Msg) {
        self.publish_with(|ui| ui.send(msg));
    }

    /// Publish what live handles changed, without running the view.
    pub fn flush_live(&self) {
        self.publish_with(UiRuntime::flush_live);
    }

    /// Read the app.
    pub fn read<T>(&self, read: impl FnOnce(&A) -> T) -> Option<T> {
        self.runtime.lock().ok().map(|ui| read(ui.app()))
    }

    fn publish_with(&self, work: impl FnOnce(&mut UiRuntime<A>) -> PluginSurfacePublication) {
        let Ok(mut ui) = self.runtime.lock() else {
            return;
        };
        let owner = ui.mount().owner.clone();
        let publication = work(&mut ui);
        drop(ui);
        publish(&self.surfaces, &owner, publication);
    }
}

impl<A: PluginUi> Drop for MountedUi<A> {
    fn drop(&mut self) {
        let Ok(ui) = self.runtime.lock() else {
            return;
        };
        let mount = ui.mount().clone();
        drop(ui);
        self.input.remove(&mount.endpoint());
        self.surfaces.remove_owner(&mount.owner);
        if self.has_layout {
            if let PluginSurfaceTarget::Layout(id) = &mount.target {
                self.allocations.remove(id);
            }
            self.layouts.remove_owner(&mount.owner);
        }
    }
}

fn publish(
    surfaces: &bmux_plugin::surface::PluginSurfaceRegistry,
    owner: &str,
    publication: PluginSurfacePublication,
) {
    if publication.is_empty() {
        return;
    }
    // A rejected change set leaves the last good surface up; the runtime
    // republishes on its next change.
    let _ = surfaces.apply(owner, publication);
}
