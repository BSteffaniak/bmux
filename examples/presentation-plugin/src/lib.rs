//! Draws attach UI from outside the attach client, and takes its input.
//!
//! A step-by-step tutorial in three parts:
//!
//! 1. **The UI** ([`Counter`]) is a `bmux_plugin_ui` [`PluginUi`]: a `view` of
//!    its state and an `update` for its messages, as an in-process UI writes.
//! 2. **Publishing.** [`PublishedUi`] runs it and hands over the whole
//!    presentation to publish as retained state on
//!    `example.presentation/presentation` (declared `publish ... state forward`
//!    in the BPDL world). The server forwards it to every attach client, which
//!    draws it, including clients that attach later.
//! 3. **Input.** A click on the button, and the space an attach client
//!    allocates the panel, arrive through the shared attach input contract
//!    (`bmux_attach_input_protocol`, a `@provider-scoped` BPDL interface): the
//!    plugin provides `attach-input` under its own capability with a generated
//!    provider, and its presentation names that capability in its input
//!    endpoint. [`PublishedUi::input`] runs each event through the UI; the
//!    plugin publishes what changed and answers with the result.
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]

/// Plugin declaration generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::schema! {
        source: "bpdl/presentation-plugin.bpdl",
        manifest: true,
        imports: {
            attach_input: {
                schema: ::bmux_attach_input_protocol::export_schema,
                crate_path: ::bmux_attach_input_protocol,
            },
        },
    }
}

use std::sync::Mutex;

use bmux_attach_input_protocol::attach_input::{InputEvent, InputResult};
use bmux_plugin::layout::{LayoutEdge, LayoutExtent, PluginLayoutId, PluginLayoutRequest};
use bmux_plugin::surface::{PluginSurfaceTarget, PublishedPresentation};
use bmux_plugin::{AttachInputEvent, AttachInputResult, RenderStyle};
use bmux_plugin_sdk::PluginHostServices;
use bmux_plugin_sdk::author::{self, Activation, Call, Declarations, Plugin};
use bmux_plugin_ui::{Effects, Element, Length, Mount, PluginUi, PublishedUi, ViewCx};
use declaration::capabilities::PRESENTATION_INPUT;
use declaration::commands::PRESENTATION;
use declaration::provides::attach_input::v1::AttachInput;

const OWNER: &str = "example.presentation";

/// The retained state kind attach clients draw this plugin's presentation from.
pub const PRESENTATION_KIND: &str = "example.presentation/presentation";

/// Step 1: the UI. A title and a button counting its clicks.
#[derive(Default)]
pub struct Counter {
    clicks: u32,
}

#[derive(Clone)]
pub enum Msg {
    Click,
}

impl PluginUi for Counter {
    type Msg = Msg;

    fn view(&self, cx: &ViewCx) -> Element<Msg> {
        Element::column(vec![
            Element::text(" from a plugin", RenderStyle::new().bold()),
            Element::text(
                format!(" clicked {} ", self.clicks),
                RenderStyle::new().reverse(),
            )
            .id("button")
            .on_click(Msg::Click)
            .tooltip("count one more"),
        ])
        // The space the attach client allocated (or the layout's width
        // until it says).
        .width(Length::Cells(cx.width.max(18)))
    }

    fn update(&mut self, msg: Msg, _fx: &mut Effects) {
        match msg {
            Msg::Click => self.clicks += 1,
        }
    }
}

/// Step 2: the UI, published. Input reaches this plugin's `attach-input`
/// provider, guarded by `PRESENTATION_INPUT`.
#[must_use]
pub fn published_ui() -> PublishedUi<Counter> {
    let layout = PluginLayoutId::new(OWNER, "panel");
    PublishedUi::new(
        Counter::default(),
        Mount::new(OWNER, "panel", PluginSurfaceTarget::Layout(layout.clone())).input(
            bmux_attach_input_protocol::endpoint(PRESENTATION_INPUT.as_str()),
        ),
        Some(PluginLayoutRequest::split(
            layout,
            0,
            LayoutEdge::Right,
            LayoutExtent::Cells(18),
        )),
    )
}

/// The presentation as first published.
#[must_use]
pub fn presentation() -> PublishedPresentation {
    published_ui().presentation()
}

#[derive(Default)]
pub struct PresentationExample {
    ui: Mutex<Option<PublishedUi<Counter>>>,
    host: std::sync::OnceLock<PluginHostServices>,
}

impl PresentationExample {
    fn publish(&self, presentation: &PublishedPresentation) -> author::Result<()> {
        let Some(host) = self.host.get() else {
            return Ok(());
        };
        let json = serde_json::to_vec(presentation)
            .map_err(|error| author::Error::unavailable(error.to_string()))?;
        host.publish_event(PRESENTATION_KIND, &json)?;
        Ok(())
    }

    /// Step 3: input, run through the UI; what changed is published.
    fn input(&self, event: &AttachInputEvent) -> AttachInputResult {
        let Ok(mut ui) = self.ui.lock() else {
            return AttachInputResult::default();
        };
        let Some(ui) = ui.as_mut() else {
            return AttachInputResult::default();
        };
        let (result, presentation) = ui.input(event);
        if let Some(presentation) = presentation
            && let Err(error) = self.publish(&presentation)
        {
            eprintln!("presentation: not published: {}", error.message);
        }
        result
    }
}

/// Step 3, served: the generated provider of the attach input contract.
impl AttachInput for PresentationExample {
    async fn handle_input(&self, _cx: &Call, event: InputEvent) -> author::Result<InputResult> {
        Ok(self.input(&AttachInputEvent::from(event)).into())
    }
}

async fn print_presentation(
    _cx: &Call,
    _args: declaration::commands::PresentationArgs,
) -> author::Result<()> {
    println!(
        "{}",
        serde_json::to_string(&presentation()).unwrap_or_default()
    );
    Ok(())
}

impl Plugin for PresentationExample {
    fn declare(d: &mut Declarations<Self>) {
        d.command(PRESENTATION, print_presentation)
            .provide_scoped::<dyn AttachInput>();
    }

    /// Publish the presentation once; attach clients keep drawing the retained
    /// value, including clients that attach later, and input updates it.
    async fn activate(&self, cx: &mut Activation) -> author::Result<()> {
        let host = cx.host()?;
        host.register_event_channel(PRESENTATION_KIND, true)?;
        let _ = self.host.set(host);
        let mut ui = published_ui();
        self.publish(&ui.presentation())?;
        if let Ok(mut held) = self.ui.lock() {
            *held = Some(ui);
        }
        eprintln!("presentation: published");
        Ok(())
    }
}

bmux_plugin_sdk::plugin!(PresentationExample);
