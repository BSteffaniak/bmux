//! The attach client's own overlays (help and the prompt) as runtime views.
//!
//! Each is a modal layer of one `bmux_plugin_ui` view the client publishes into
//! its presentation registry, like any plugin's: the compositor stacks, clips,
//! damages and repaints it as it does every published surface, and the runtime
//! publishes only what changed (a prompt's edited row, a help page scrolled).
//! The client paints their content and keeps handling their input first.

use bmux_attach_pipeline::render::published_layers::local_op;
use bmux_plugin::surface::{
    PluginSurfaceId, PluginSurfacePublishError, PluginSurfaceRegistry, PluginSurfaceTarget,
};
use bmux_plugin::{ExtensionRect, RenderOp};
use bmux_plugin_ui::{Effects, Element, Layer, Length, Mount, PluginUi, UiRuntime, ViewCx};
use bmux_presentation_scene::scene::{Anchor, Insets, OverlayArea};
use switchy_uuid::Uuid;

/// The overlays' publisher in the presentation registry.
pub const OWNER: &str = "bmux.attach";
const HELP: &str = "help";
const PROMPT: &str = "prompt";
/// Above every plugin layer.
const LAYER: i16 = i16::MAX;

/// One overlay: where it is and what it paints (absolute ops).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Overlay {
    pub rect: ExtensionRect,
    pub ops: Vec<RenderOp>,
}

#[derive(Default)]
struct Overlays {
    help: Option<Overlay>,
    prompt: Option<Overlay>,
}

impl PluginUi for Overlays {
    type Msg = ();

    fn view(&self, _cx: &ViewCx) -> Element<()> {
        Element::stack(
            [(HELP, &self.help, 0), (PROMPT, &self.prompt, 1)]
                .into_iter()
                .filter_map(|(key, overlay, z)| Some(overlay_layer(key, overlay.as_ref()?, z)))
                .collect(),
        )
    }

    fn update(&mut self, (): (), fx: &mut Effects) {
        fx.unchanged();
    }
}

/// `overlay` as a modal layer at exactly its rect.
fn overlay_layer(key: &str, overlay: &Overlay, z: i32) -> Element<()> {
    let rect = overlay.rect;
    let ops = overlay
        .ops
        .iter()
        .map(|op| local_op(op.clone(), rect.x, rect.y))
        .collect();
    Element::layer(
        Layer::anchored(key, Anchor::TopLeft)
            .area(OverlayArea::Viewport)
            .margin(Insets {
                top: rect.y,
                left: rect.x,
                ..Insets::default()
            })
            .size(rect.w, rect.h)
            .layer(LAYER)
            .z(z)
            .modal(true),
        Element::canvas(ops)
            .width(Length::Cells(rect.w))
            .height(Length::Cells(rect.h)),
    )
}

/// The retained surface id of the help overlay.
#[must_use]
pub fn help_surface_id() -> Uuid {
    PluginSurfaceId::keyed(OWNER, HELP).retained_id
}

/// The retained surface id of the prompt overlay.
#[must_use]
pub fn prompt_surface_id() -> Uuid {
    PluginSurfaceId::keyed(OWNER, PROMPT).retained_id
}

/// The overlays' view, published into one registry.
pub struct HostOverlays {
    runtime: UiRuntime<Overlays>,
}

impl Default for HostOverlays {
    fn default() -> Self {
        Self {
            runtime: UiRuntime::new(
                Overlays::default(),
                Mount::new(
                    OWNER,
                    "overlays",
                    PluginSurfaceTarget::Explicit(ExtensionRect::new(0, 0, 0, 0)),
                ),
            ),
        }
    }
}

impl HostOverlays {
    /// Show `help` and `prompt` (either may be none) in `registry`. Returns
    /// whether anything was published.
    ///
    /// # Errors
    ///
    /// The registry rejected the publication.
    pub fn show(
        &mut self,
        help: Option<Overlay>,
        prompt: Option<Overlay>,
        registry: &PluginSurfaceRegistry,
    ) -> Result<bool, PluginSurfacePublishError> {
        let publication = self.runtime.with_app_if(|overlays| {
            let changed = overlays.help != help || overlays.prompt != prompt;
            overlays.help = help;
            overlays.prompt = prompt;
            changed
        });
        if publication.is_empty() {
            return Ok(false);
        }
        registry.apply(OWNER, publication)?;
        Ok(true)
    }
}
