//! A UI run by a plugin outside the attach client, published as a
//! presentation stream: the whole UI when a client asks for it, then only
//! what changed.
//!
//! The plugin publishes each frame [`StreamedUi`] returns, as is, on its
//! `<plugin id>/presentation-stream` channel (declared with `stream`
//! delivery). The bytes are a service-codec [`PresentationFrame`]. When an
//! attach client joins or misses a frame it asks for a snapshot on
//! `<stream>/resync`: answer with [`StreamedUi::snapshot`]. Input on the UI's
//! regions arrives as an invocation of the region's endpoint carrying the
//! [`AttachInputEvent`]; pass it to [`StreamedUi::input`].

use bmux_plugin::layout::PluginLayoutRequest;
use bmux_plugin::surface::{
    PluginSurfacePublication, PresentationFrame, PresentationFrameBody, PublishedPresentation,
};
use bmux_plugin::{AttachInputEvent, AttachInputResult};

use crate::runtime::{Mount, PluginUi, UiRuntime};

/// A [`PluginUi`] published as a presentation stream.
pub struct StreamedUi<A: PluginUi> {
    runtime: UiRuntime<A>,
    /// The layout request when the app asks for none of its own.
    layout: Option<PluginLayoutRequest>,
    /// The layout requests the last frame carried.
    published_layouts: Option<Vec<PluginLayoutRequest>>,
    epoch: u64,
    sequence: u64,
}

impl<A: PluginUi> StreamedUi<A> {
    /// Run `app` as `mount`'s surface, placed by `layout` unless the app's
    /// [`PluginUi::layout`] asks for its own. `epoch` must differ each time
    /// the plugin starts (a clock reading or a random number), so clients
    /// that followed an earlier run start again.
    #[must_use]
    pub fn new(app: A, mount: Mount, layout: Option<PluginLayoutRequest>, epoch: u64) -> Self {
        Self {
            runtime: UiRuntime::new(app, mount),
            layout,
            published_layouts: None,
            epoch,
            sequence: 0,
        }
    }

    #[must_use]
    pub const fn app(&self) -> &A {
        self.runtime.app()
    }

    /// The whole UI, as a frame to publish: what a joining client (or one that
    /// missed frames) starts from.
    pub fn snapshot(&mut self) -> Vec<u8> {
        let _ = self.runtime.render();
        let layouts = self.layouts();
        self.published_layouts = Some(layouts.clone());
        self.sequence = self.sequence.saturating_add(1);
        let revision = self.sequence;
        let surfaces = self
            .runtime
            .whole_surfaces()
            .into_iter()
            .map(|mut surface| {
                surface.set_revision(revision);
                surface
            })
            .collect();
        self.encode(PresentationFrameBody::Snapshot(PublishedPresentation {
            revision,
            layouts,
            surfaces,
            input: Some(self.runtime.endpoint()),
        }))
    }

    /// Change the app's state (data arriving): the frame to publish, or `None`
    /// when nothing the UI shows changed.
    pub fn update(&mut self, change: impl FnOnce(&mut A)) -> Option<Vec<u8>> {
        let publication = self.runtime.with_app(change);
        self.changes(publication)
    }

    /// An input event the host forwarded: what the host should do, and the
    /// frame to publish when the UI changed.
    pub fn input(&mut self, event: &AttachInputEvent) -> (AttachInputResult, Option<Vec<u8>>) {
        let (result, publication) = self.runtime.input(event);
        (result, self.changes(publication))
    }

    /// Draw the UI `width` by `height` cells: the frame to publish when that
    /// changed it. Attach clients report their allocation as an input event,
    /// which [`Self::input`] applies.
    pub fn resize(&mut self, width: u16, height: u16) -> Option<Vec<u8>> {
        let publication = self.runtime.resize(width, height);
        self.changes(publication)
    }

    fn layouts(&self) -> Vec<PluginLayoutRequest> {
        let cx = self.runtime.cx();
        self.runtime
            .app()
            .layout(&cx)
            .or_else(|| self.layout.clone())
            .into_iter()
            .collect()
    }

    fn changes(&mut self, publication: PluginSurfacePublication) -> Option<Vec<u8>> {
        let layouts =
            Some(self.layouts()).filter(|layouts| self.published_layouts.as_ref() != Some(layouts));
        if publication.is_empty() && layouts.is_none() {
            return None;
        }
        if layouts.is_some() {
            self.published_layouts.clone_from(&layouts);
        }
        self.sequence = self.sequence.saturating_add(1);
        Some(self.encode(PresentationFrameBody::Changes {
            layouts,
            publication,
        }))
    }

    fn encode(&self, body: PresentationFrameBody) -> Vec<u8> {
        let frame = PresentationFrame {
            epoch: self.epoch,
            sequence: self.sequence,
            body,
        };
        // A frame is plain data: encoding it cannot fail.
        bmux_plugin_sdk::encode_service_message(&frame).unwrap_or_default()
    }
}
