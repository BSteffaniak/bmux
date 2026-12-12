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
//!
//! Answer a resync with [`StreamedUi::resync`], passing the request's payload: it is the
//! client's hello ([`PresentationStreamHello`]), and the stream then carries the projected
//! pictures the UI's components paint ([`crate::tui::component_for`]) as picture draws beside
//! their fallback cells once a client that draws pictures itself said hello (clients whose
//! presenters draw only cells skip them). A client that sends an empty request reads version 1,
//! without them, and keeps the stream to cells from then on. Draws past a surface's or the
//! stream's bounds stay cells: no client refuses a frame for its pictures. See "Pictures across
//! process boundaries" in `docs/development/plane-foundation-plan.md`.

use std::collections::BTreeMap;

use bmux_plugin::layout::PluginLayoutRequest;
use bmux_plugin::surface::{
    MAX_STREAM_PICTURE_CELLS, MAX_STREAM_PICTURES, PluginSurfacePublication, PresentationFrame,
    PresentationFrameBody, PresentationStreamHello, PublishedPresentation,
    publication_picture_draws, surface_picture_draws,
};
use bmux_plugin::{AttachInputEvent, AttachInputResult};
use bmux_presentation_scene::picture::PictureId;
use bmux_tui::native_picture::PictureCapabilities;

use crate::runtime::{Mount, PluginUi, UiRuntime};

/// What the clients of a stream said they read and draw.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Demand {
    /// What the presenters that said hello draw besides cells, together.
    pictures: PictureCapabilities,
    /// A client asked without a hello: it reads version 1 only, and the stream is shared.
    version_one: bool,
}

impl Demand {
    fn hello(&mut self, payload: &[u8]) {
        match PresentationStreamHello::decode(payload) {
            Some(hello) if hello.version >= 2 => {
                let declared = hello.capabilities();
                self.pictures =
                    PictureCapabilities::native(self.pictures.native.max(declared.native))
                        .with_pixel_fallback(
                            self.pictures.pixel_fallback || declared.pixel_fallback,
                        );
            }
            _ => self.version_one = true,
        }
    }

    /// What the stream is published for.
    const fn capabilities(self) -> PictureCapabilities {
        if self.version_one {
            PictureCapabilities::CELLS_ONLY
        } else {
            self.pictures
        }
    }
}

/// A [`PluginUi`] published as a presentation stream.
pub struct StreamedUi<A: PluginUi> {
    runtime: UiRuntime<A>,
    /// The layout request when the app asks for none of its own.
    layout: Option<PluginLayoutRequest>,
    /// The layout requests the last frame carried.
    published_layouts: Option<Vec<PluginLayoutRequest>>,
    epoch: u64,
    sequence: u64,
    demand: Demand,
    /// The pictures whose cells the stream carried since its last snapshot, with their cell
    /// counts: later draws of them name them only.
    sent: BTreeMap<PictureId, usize>,
    /// Their cells together.
    sent_cells: usize,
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
            demand: Demand::default(),
            sent: BTreeMap::new(),
            sent_cells: 0,
        }
    }

    /// Answer a client's request for a snapshot: `payload` is the request's (its hello, or
    /// empty for a version 1 client), and the result the frame to publish.
    pub fn resync(&mut self, payload: &[u8]) -> Vec<u8> {
        self.demand.hello(payload);
        // The snapshot carries the whole UI: what this republishes needs no frame of its own.
        let _ = self
            .runtime
            .set_picture_capabilities(self.demand.capabilities());
        self.snapshot()
    }

    /// What the stream is published for: cells only until a client that reads pictures and
    /// draws them said hello, and for good once a version 1 client asked.
    #[must_use]
    pub const fn picture_capabilities(&self) -> PictureCapabilities {
        self.runtime.picture_capabilities()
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
        let mut surfaces: Vec<_> = self
            .runtime
            .whole_surfaces()
            .into_iter()
            .map(|mut surface| {
                surface.set_revision(revision);
                surface
            })
            .collect();
        // A snapshot carries every picture's cells: a client starts its pictures from it. The
        // runtime published them within one publisher's budget, half the stream's.
        self.sent.clear();
        self.sent_cells = 0;
        for draw in surface_picture_draws(&mut surfaces) {
            self.remember(draw);
        }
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

    fn changes(&mut self, mut publication: PluginSurfacePublication) -> Option<Vec<u8>> {
        let layouts =
            Some(self.layouts()).filter(|layouts| self.published_layouts.as_ref() != Some(layouts));
        if publication.is_empty() && layouts.is_none() {
            return None;
        }
        // A picture's cells go out once: later draws of it name it.
        for draw in publication_picture_draws(&mut publication) {
            if self.sent.contains_key(&draw.id) {
                draw.picture = None;
            } else {
                self.remember(draw);
            }
        }
        // Past what a client keeps: start it again from the pictures shown now.
        if self.sent.len() > MAX_STREAM_PICTURES || self.sent_cells > MAX_STREAM_PICTURE_CELLS {
            return Some(self.snapshot());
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

    /// `draw`'s picture, carried for the first time since the snapshot.
    fn remember(&mut self, draw: &bmux_presentation_scene::picture::PictureDraw) {
        // A draw that carries no picture was never sent: the client could not draw it.
        if let Some(picture) = &draw.picture
            && self.sent.insert(draw.id, picture.cells.len()).is_none()
        {
            self.sent_cells = self.sent_cells.saturating_add(picture.cells.len());
        }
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
