#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Changing the shaders of bterm windows while they run: commands, keys and a panel.
//!
//! The windows know their shaders; this plugin knows the windows ([`registry`], [`server`]).

/// Plugin declaration generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::plugin_manifest! {
        package: {
            schema: ::bmux_shaders_plugin_api::export_schema,
            crate_path: ::bmux_shaders_plugin_api,
        },
        imports: {
            attach_input: {
                schema: ::bmux_attach_input_protocol::export_schema,
                crate_path: ::bmux_attach_input_protocol,
            },
        },
    }
}

mod cli;
mod notices;
mod panel;
mod registry;
mod server;

use std::sync::{Arc, OnceLock};

use bmux_attach_input_protocol::extension_points::presentation_v1;
use bmux_attach_input_protocol::kept::{KeptPresentation, KeptSlot, PresentationContributor};
use bmux_plugin::wire_events::WireEventPort;
use bmux_plugin_sdk::NativeCommandContext;
use bmux_plugin_sdk::author::{self, Activation, Call, Deactivation, Declarations, Plugin};
use declaration::provides::{shaders_control_v1, shaders_state_v1, shaders_window_v1};
use server::Server;

const PLUGIN_ID: &str = "bmux.shaders";

#[derive(Default)]
pub struct ShadersPlugin {
    /// The windows of the server this instance runs in.
    server: OnceLock<Server>,
    /// The panel of the attached client that keeps this instance, if one does.
    panel: KeptSlot<panel::Shown>,
}

impl PresentationContributor for ShadersPlugin {
    fn kept_presentation(&self) -> Option<Arc<KeptPresentation>> {
        self.panel.presentation()
    }
}

impl ShadersPlugin {
    fn server(&self) -> author::Result<&Server> {
        self.server
            .get()
            .ok_or_else(|| author::Error::unavailable("the shaders plugin is not active"))
    }

    async fn toggle_panel(&self, cx: &Call) -> author::Result<i32> {
        let unavailable = || {
            author::Error::unavailable(
                "the panel opens from a key: choose \"Tune the shaders\" in the command palette \
                 (Ctrl+Shift+P unless you changed it), or bind one to `plugin:bmux.shaders:panel`",
            )
        };
        if self.panel.presentation().is_none() {
            return Err(unavailable());
        }
        // The panel outlives this command, and with it the command's host.
        let route = cx
            .blocking_entered("shaders-route", || {
                bmux_plugin::capture_async_command_route(bmux_plugin::ASYNC_SERVICE_ROUTE_V1)
            })
            .await?
            .map_err(author::Error::unavailable)?
            .with_backpressure();
        self.panel
            .with(|panel| panel.toggle(route))
            .ok_or_else(unavailable)?;
        Ok(0)
    }
}

macro_rules! commands {
    ($($name:ident = $id:literal),* $(,)?) => {
        impl declaration::Commands for ShadersPlugin {
            async fn panel(&self, cx: &Call, _: NativeCommandContext) -> author::Result<i32> {
                self.toggle_panel(cx).await
            }
            async fn status(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
                cli::status(cx, &context).await
            }
            async fn preset_list(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
                cli::preset_list(cx, &context).await
            }
            $(async fn $name(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
                cli::change(cx, &context, $id).await
            })*
        }
    };
}

commands!(
    enable = "enable",
    disable = "disable",
    toggle = "toggle",
    on = "on",
    off = "off",
    set = "set",
    use_preset = "use-preset",
    animate = "animate",
    preset_load = "preset-load",
    preset_save = "preset-save",
    preset_next = "preset-next",
    reset = "reset",
);

impl Plugin for ShadersPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn shaders_window_v1::v1::ShadersWindowV1>()
            .provide::<dyn shaders_state_v1::v1::ShadersStateV1>()
            .provide::<dyn shaders_control_v1::v1::ShadersControlV1>()
            .commands::<dyn declaration::Commands>()
            // Each attachment keeps an instance for its panel.
            .extend::<presentation_v1::Point>();
    }

    // Lifecycle hooks are `async fn` by signature; there is nothing to await.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn activate(&self, cx: &mut Activation) -> author::Result<()> {
        if let Some(presentation) =
            KeptPresentation::for_activation(cx.plugin_id(), cx.capabilities())
        {
            let host = cx.host()?;
            let (panel, work) = panel::Shown::mount(&presentation);
            cx.spawn("shaders", work)?;
            match panel.follow_theme(&host) {
                Ok(theme) => cx.spawn("shaders theme", theme)?,
                Err(error) => switchy_log::warn!(%error, "the shaders panel shows its own colors"),
            }
            self.panel.set(presentation, panel);
            return Ok(());
        }
        let context = cx.native_with_capabilities();
        let sink =
            WireEventPort::for_activation(&context.capabilities).map(WireEventPort::into_sink);
        // Later than any epoch before it, which is all it has to be.
        let epoch = switchy_time::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(1, |since| {
                u64::try_from(since.as_millis()).unwrap_or(u64::MAX).max(1)
            });
        let _ = self
            .server
            .set(Server::new(epoch, sink, notices::Notices::spawn(cx)?));
        Ok(())
    }

    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)] // As above.
    async fn deactivate(&self, _cx: &mut Deactivation) -> author::Result<()> {
        self.panel.clear();
        Ok(())
    }
}

bmux_plugin_sdk::plugin!(ShadersPlugin);
