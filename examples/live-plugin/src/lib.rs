//! Reference for a plugin that a running host can replace.
//!
//! Everything it starts belongs to its activation, so the host's teardown
//! ends it, and nothing it holds outlives the instance: that is what
//! `live-reload` in its BPDL promises.
//!
//! It has two parts. The backend runs in the server; the frontend shows a
//! panel naming its edition in every attached client, which follows the
//! change of version on its own.
//!
//! `BMUX_LIVE_PLUGIN_EDITION`, read when the crate is built, names the
//! library, so tests can tell one build from another. Two names misbehave on
//! purpose: `broken` fails to activate and `stuck` never lets go.
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]

/// Plugin declaration and manifest generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::schema! {
        source: "bpdl/live.bpdl",
        manifest: true,
        imports: {
            attach_input: {
                schema: ::bmux_attach_input_protocol::export_schema,
                crate_path: ::bmux_attach_input_protocol,
            },
        },
    }
}

use bmux_attach_input_protocol::extension_points::presentation_v1;
use bmux_attach_input_protocol::kept::{KeptPresentation, KeptSlot, PresentationContributor};
use bmux_plugin::RenderStyle;
use bmux_plugin::layout::{LayoutEdge, LayoutExtent, PluginLayoutId, PluginLayoutRequest};
use bmux_plugin::surface::PluginSurfaceTarget;
use bmux_plugin_sdk::author::{self, Activation, Call, Deactivation, Declarations, Plugin};
use bmux_plugin_ui::{Effects, Element, Mount, MountedUi, PluginUi, ViewCx};
use declaration::commands::{EDITION as EDITION_COMMAND, EditionArgs};
use declaration::provides::{live_commands, live_events, live_state};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// The edition this library was built as.
pub const EDITION: &str = match option_env!("BMUX_LIVE_PLUGIN_EDITION") {
    Some(edition) => edition,
    None => "default",
};

/// What an attached client shows of the plugin.
pub struct Panel;

impl PluginUi for Panel {
    type Msg = ();

    fn view(&self, _cx: &ViewCx) -> Element<()> {
        Element::text(format!("panel {EDITION}"), RenderStyle::new().bold())
    }

    fn update(&mut self, (): (), _fx: &mut Effects) {}
}

impl Panel {
    fn mount(plugin_id: &str, presentation: &KeptPresentation) -> MountedUi<Self> {
        let layout = PluginLayoutId::new(plugin_id, "panel");
        MountedUi::mount(
            &presentation.scope(),
            Self,
            Mount::new(
                plugin_id,
                "panel",
                PluginSurfaceTarget::Layout(layout.clone()),
            )
            .input(bmux_attach_input_protocol::endpoint("example.live.input")),
            Some(PluginLayoutRequest::split(
                layout,
                0,
                LayoutEdge::Right,
                LayoutExtent::Cells(18),
            )),
        )
    }
}

#[derive(Default)]
pub struct Live {
    value: AtomicU64,
    /// The panel of the attachment that keeps this instance.
    panel: KeptSlot<MountedUi<Panel>>,
}

impl PresentationContributor for Live {
    fn kept_presentation(&self) -> Option<std::sync::Arc<KeptPresentation>> {
        self.panel.presentation()
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        eprintln!("live: {EDITION} is gone");
    }
}

impl live_state::v1::LiveState for Live {
    async fn edition(&self, _cx: &Call) -> author::Result<String> {
        Ok(EDITION.to_owned())
    }
}

impl live_commands::v1::LiveCommands for Live {
    async fn bump(&self, cx: &Call) -> author::Result<u64> {
        let value = self.value.fetch_add(1, Ordering::SeqCst) + 1;
        cx.emit(live_events::v1::Counted {
            edition: EDITION.to_owned(),
            value,
        })?;
        Ok(value)
    }

    async fn hold(&self, _cx: &Call, millis: u64) -> author::Result<String> {
        bmux_plugin_sdk::rt::time::sleep(Duration::from_millis(millis)).await;
        Ok(EDITION.to_owned())
    }
}

async fn edition(_cx: &Call, _args: EditionArgs) -> author::Result<()> {
    println!("live: {EDITION}");
    Ok(())
}

impl Plugin for Live {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn live_state::v1::LiveState>()
            .provide::<dyn live_commands::v1::LiveCommands>()
            .emits::<live_events::v1::Counted>()
            .command(EDITION_COMMAND, edition)
            .extend::<presentation_v1::Point>();
    }

    async fn activate(&self, cx: &mut Activation) -> author::Result<()> {
        if EDITION == "broken" {
            return Err(author::Error::failed("this edition does not start"));
        }
        if EDITION == "stuck" {
            // Blocking work cannot be cancelled, only waited for.
            drop(bmux_plugin_sdk::rt::spawn_blocking(|| {
                std::thread::sleep(Duration::from_secs(3600));
            }));
        }
        if let Some(presentation) =
            KeptPresentation::for_activation(cx.plugin_id(), cx.capabilities())
        {
            let panel = Panel::mount(cx.plugin_id(), &presentation);
            self.panel.set(presentation, panel);
        }
        // Work that would go on forever, but ends with the activation.
        cx.spawn("tick", async {
            loop {
                bmux_plugin_sdk::rt::time::sleep(Duration::from_millis(20)).await;
            }
        })
    }

    async fn deactivate(&self, _cx: &mut Deactivation) -> author::Result<()> {
        self.panel.clear();
        Ok(())
    }
}

bmux_plugin_sdk::plugin!(Live);
