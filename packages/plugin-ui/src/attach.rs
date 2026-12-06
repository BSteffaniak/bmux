//! Mounting a UI in an attach client's presentation: the runtime publishes
//! into its registries, follows its allocation and takes its input, so the
//! author writes only `view` and `update`.

use std::sync::{Arc, Mutex};

use bmux_plugin::layout::PluginLayoutRequest;
use bmux_plugin::surface::{PluginSurfacePublication, PluginSurfaceTarget};
use bmux_plugin::{AttachInputResult, AttachPresentationResources};

use crate::runtime::{Mount, PluginUi, UiRuntime};

/// A UI and the registries it publishes into: everything a [`UiHandle`] and
/// the host's callbacks share.
struct Shared<A: PluginUi> {
    runtime: Mutex<UiRuntime<A>>,
    surfaces: Arc<bmux_plugin::surface::PluginSurfaceRegistry>,
    layouts: Arc<bmux_plugin::layout::PluginLayoutRegistry>,
    /// The layout request last published, so an unchanged one is not resent.
    layout: Mutex<Option<PluginLayoutRequest>>,
}

impl<A: PluginUi> Shared<A> {
    /// Do `work`, publish what it changed, and republish the layout request if
    /// the app now asks for different space.
    fn publish_with<T>(
        &self,
        work: impl FnOnce(&mut UiRuntime<A>) -> (T, PluginSurfacePublication),
    ) -> Option<T> {
        let mut ui = self.runtime.lock().ok()?;
        let owner = ui.mount().owner.clone();
        let (value, publication) = work(&mut ui);
        if !publication.is_empty() && self.surfaces.apply(&owner, publication).is_err() {
            // The registry no longer holds what the change set patches (an
            // owner's surfaces were replaced or removed): publish whole.
            ui.forget_published();
            let whole = ui.render();
            if self.surfaces.apply(&owner, whole).is_err() {
                // Text selection is the part that grows with what is shown:
                // drawing the UI without it beats drawing nothing.
                let bare = ui.without_selection();
                let _ = self.surfaces.apply(&owner, bare);
            }
        }
        let request = ui.app().layout(&ui.cx());
        drop(ui);
        self.republish_layout(request);
        Some(value)
    }

    fn republish_layout(&self, request: Option<PluginLayoutRequest>) {
        let Some(request) = request else {
            return;
        };
        let Ok(mut last) = self.layout.lock() else {
            return;
        };
        if last.as_ref() == Some(&request) {
            return;
        }
        // Only this mount's request: the owner's other mounts keep theirs.
        if self.layouts.upsert_request(request.clone()).is_ok() {
            if let Some(previous) = last.as_ref().filter(|previous| previous.id != request.id) {
                self.layouts.remove_request(&previous.id);
            }
            *last = Some(request);
        }
    }
}

/// A cloneable handle to a mounted UI, for the plugin's own tasks and
/// callbacks: data arriving, service answers, commands.
pub struct UiHandle<A: PluginUi> {
    shared: Arc<Shared<A>>,
}

impl<A: PluginUi> Clone for UiHandle<A> {
    fn clone(&self) -> Self {
        Self {
            shared: self.shared.clone(),
        }
    }
}

impl<A: PluginUi> UiHandle<A> {
    /// Change the app's state (data arriving) and publish what changed.
    pub fn update(&self, change: impl FnOnce(&mut A)) {
        self.shared.publish_with(|ui| ((), ui.with_app(change)));
    }

    /// Change the app's state, and draw and publish only when `change`
    /// returns that it changed something the view shows.
    pub fn update_if(&self, change: impl FnOnce(&mut A) -> bool) {
        self.shared.publish_with(|ui| ((), ui.with_app_if(change)));
    }

    /// Send the app a message and publish what changed.
    pub fn send(&self, msg: A::Msg) {
        self.shared.publish_with(|ui| ((), ui.send(msg)));
    }

    /// Run `msg` as input (a command or a service answer the host routed
    /// here): what the host should do, after publishing what changed.
    #[must_use]
    pub fn input(&self, msg: A::Msg) -> AttachInputResult {
        self.shared
            .publish_with(|ui| ui.dispatch(Some(msg)))
            .unwrap_or_default()
    }

    /// Handle an input event the host delivered some other way (a shortcut
    /// bound to the UI): what the host should do, after publishing.
    #[must_use]
    pub fn event(&self, event: &bmux_plugin::AttachInputEvent) -> AttachInputResult {
        self.shared
            .publish_with(|ui| ui.input(event))
            .unwrap_or_default()
    }

    /// Publish what live handles changed, without running the view.
    pub fn flush_live(&self) {
        self.shared.publish_with(|ui| ((), ui.flush_live()));
    }

    /// Read the app.
    pub fn read<T>(&self, read: impl FnOnce(&A) -> T) -> Option<T> {
        self.shared.runtime.lock().ok().map(|ui| read(ui.app()))
    }
}

/// A UI mounted in one attach presentation. Dropping it takes the UI down.
pub struct MountedUi<A: PluginUi> {
    handle: UiHandle<A>,
    allocations: Arc<bmux_plugin::layout::AllocationRegistry>,
    input: Arc<bmux_plugin::AttachPresentationInputRegistry>,
}

impl<A> MountedUi<A>
where
    A: PluginUi + Send + 'static,
{
    /// Show `app` as `mount`'s surface. With a `layout` (or one the app's
    /// [`PluginUi::layout`] asks for), the surface is placed by it (its target
    /// must name that layout) and sized by the allocation.
    pub fn mount(
        resources: &AttachPresentationResources,
        app: A,
        mount: Mount,
        layout: Option<PluginLayoutRequest>,
    ) -> Self {
        let endpoint = mount.endpoint();
        let target = mount.target.clone();
        let shared = Arc::new(Shared {
            runtime: Mutex::new(UiRuntime::new(app, mount)),
            surfaces: resources.surfaces.clone(),
            layouts: resources.layouts.clone(),
            layout: Mutex::new(None),
        });
        if let PluginSurfaceTarget::Layout(id) = target {
            let ui = Arc::downgrade(&shared);
            resources.allocations.register(
                id,
                Arc::new(move |rect| {
                    if let Some(ui) = ui.upgrade() {
                        ui.publish_with(|ui| ((), ui.allocate(rect)));
                    }
                }),
            );
        }
        if let Some(request) = layout {
            shared.republish_layout(Some(request));
        }
        let ui = Arc::downgrade(&shared);
        resources.input.register(
            endpoint.clone(),
            // Input nothing in the UI takes is declined, so the host can
            // route it elsewhere.
            Arc::new(move |event| {
                ui.upgrade()?
                    .publish_with(|ui| ui.input(event))
                    .filter(|result| *result != AttachInputResult::default())
            }),
        );
        let ui = Arc::downgrade(&shared);
        resources.input.register_paste(
            endpoint.clone(),
            Arc::new(move |_hook, text| {
                ui.upgrade()
                    .and_then(|ui| ui.publish_with(|ui| ui.paste(text)))
                    .unwrap_or_default()
            }),
        );
        let ui = Arc::downgrade(&shared);
        resources.input.register_focus_changed(
            endpoint.clone(),
            Arc::new(move |hook, focused| {
                // `owner:surface:region`, where the region id may have colons.
                let region = hook.splitn(3, ':').nth(2).unwrap_or(hook).to_owned();
                ui.upgrade()
                    .and_then(|ui| {
                        ui.publish_with(|ui| {
                            let publication = ui.focus_changed(&region, focused);
                            (!publication.is_empty(), publication)
                        })
                    })
                    .unwrap_or(false)
            }),
        );
        let ui = Arc::downgrade(&shared);
        resources.input.register_focus_lost(
            endpoint,
            Arc::new(move |_hook| {
                ui.upgrade()
                    .and_then(|ui| {
                        ui.publish_with(|ui| {
                            let publication = ui.focus_lost();
                            (!publication.is_empty(), publication)
                        })
                    })
                    .unwrap_or(false)
            }),
        );
        shared.publish_with(|ui| ((), ui.render()));
        Self {
            handle: UiHandle { shared },
            allocations: resources.allocations.clone(),
            input: resources.input.clone(),
        }
    }

    /// A handle for the plugin's tasks and callbacks.
    #[must_use]
    pub fn handle(&self) -> UiHandle<A> {
        self.handle.clone()
    }

    /// Change the app's state (data arriving) and publish what changed.
    pub fn update(&self, change: impl FnOnce(&mut A)) {
        self.handle.update(change);
    }

    /// Send the app a message and publish what changed.
    pub fn send(&self, msg: A::Msg) {
        self.handle.send(msg);
    }

    /// Publish what live handles changed, without running the view.
    pub fn flush_live(&self) {
        self.handle.flush_live();
    }

    /// Read the app.
    pub fn read<T>(&self, read: impl FnOnce(&A) -> T) -> Option<T> {
        self.handle.read(read)
    }
}

impl<A: PluginUi> Drop for MountedUi<A> {
    fn drop(&mut self) {
        let shared = &self.handle.shared;
        let Ok(mut ui) = shared.runtime.lock() else {
            return;
        };
        let mount = ui.mount().clone();
        // Only what this mount published: the owner's other mounts stay.
        let take_down = ui.take_down();
        drop(ui);
        self.input.remove(&mount.endpoint());
        let _ = shared.surfaces.apply(&mount.owner, take_down);
        // The owner's last mount leaves no trace.
        if shared
            .surfaces
            .owner_snapshot(&mount.owner)
            .is_some_and(|snapshot| snapshot.surfaces.is_empty())
        {
            shared.surfaces.remove_owner(&mount.owner);
        }
        if let PluginSurfaceTarget::Layout(id) = &mount.target {
            self.allocations.remove(id);
        }
        if let Some(request) = shared.layout.lock().ok().and_then(|layout| layout.clone()) {
            shared.layouts.remove_request(&request.id);
        }
    }
}
