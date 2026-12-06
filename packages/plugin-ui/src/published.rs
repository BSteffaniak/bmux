//! A UI run by a plugin outside the attach client (a process plugin, or a
//! backend dynamic library): the same [`PluginUi`], published as retained state.
//!
//! The plugin publishes [`PublishedUi::presentation`] (serialized as JSON) on its
//! `<plugin id>/presentation` state channel, which the server forwards to
//! every attach client and keeps for clients that attach later. That channel
//! keeps only the latest value, so each publication carries the whole UI;
//! attach clients lower it into their registries, which compare surfaces and
//! repaint only what changed. Input on the UI's regions arrives as an
//! invocation of the region's endpoint carrying the [`AttachInputEvent`]; pass
//! it to [`PublishedUi::input`] and publish what it returns.

use bmux_plugin::layout::PluginLayoutRequest;
use bmux_plugin::surface::PublishedPresentation;
use bmux_plugin::{AttachInputEvent, AttachInputResult};

use crate::runtime::{Mount, PluginUi, UiRuntime};

/// A [`PluginUi`] published as retained presentation state.
pub struct PublishedUi<A: PluginUi> {
    runtime: UiRuntime<A>,
    /// The layout request when the app asks for none of its own.
    layout: Option<PluginLayoutRequest>,
    revision: u64,
}

impl<A: PluginUi> PublishedUi<A> {
    /// Run `app` as `mount`'s surface, placed by `layout` unless the app's
    /// [`PluginUi::layout`] asks for its own.
    #[must_use]
    pub fn new(app: A, mount: Mount, layout: Option<PluginLayoutRequest>) -> Self {
        Self {
            runtime: UiRuntime::new(app, mount),
            layout,
            revision: 0,
        }
    }

    #[must_use]
    pub const fn app(&self) -> &A {
        self.runtime.app()
    }

    /// Draw the UI `width` by `height` cells. Attach clients report the space
    /// they allocate as an input event ([`Self::input`] applies it); until one
    /// does, the UI draws at the size it needs and the host clips it.
    pub fn resize(&mut self, width: u16, height: u16) -> Option<PublishedPresentation> {
        let changed = !self.runtime.resize(width, height).is_empty();
        self.publish_if(changed)
    }

    /// The whole UI as it is now, to publish.
    pub fn presentation(&mut self) -> PublishedPresentation {
        let changed = !self.runtime.render().is_empty();
        if changed || self.revision == 0 {
            self.revision = self.revision.saturating_add(1);
        }
        self.whole()
    }

    /// Change the app's state (data arriving): the presentation to publish,
    /// or `None` when nothing it shows changed.
    pub fn update(&mut self, change: impl FnOnce(&mut A)) -> Option<PublishedPresentation> {
        let changed = !self.runtime.with_app(change).is_empty();
        self.publish_if(changed)
    }

    /// An input event the host forwarded: what the host should do, and the
    /// presentation to publish when it changed.
    pub fn input(
        &mut self,
        event: &AttachInputEvent,
    ) -> (AttachInputResult, Option<PublishedPresentation>) {
        let (result, publication) = self.runtime.input(event);
        (result, self.publish_if(!publication.is_empty()))
    }

    fn publish_if(&mut self, changed: bool) -> Option<PublishedPresentation> {
        changed.then(|| {
            self.revision = self.revision.saturating_add(1);
            self.whole()
        })
    }

    /// Whatever changed, the retained channel carries the whole UI.
    fn whole(&self) -> PublishedPresentation {
        let cx = self.runtime.cx();
        PublishedPresentation {
            revision: self.revision,
            layouts: self
                .runtime
                .app()
                .layout(&cx)
                .or_else(|| self.layout.clone())
                .into_iter()
                .collect(),
            surfaces: self
                .runtime
                .whole_surfaces()
                .into_iter()
                .map(|mut surface| {
                    // A whole snapshot carries one revision throughout.
                    surface.set_revision(self.revision);
                    surface
                })
                .collect(),
            input: Some(self.runtime.endpoint()),
        }
    }
}
