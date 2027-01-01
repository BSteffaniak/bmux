#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Changing the shaders of bterm windows while they run: commands and keys. Its panel is a section of the
//! Appearance panel.
//!
//! The windows know their shaders; this plugin knows the windows ([`registry`], [`server`]).

/// Plugin declaration generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::plugin_manifest! {
        package: {
            schema: ::bmux_shaders_plugin_api::export_schema,
            crate_path: ::bmux_shaders_plugin_api,
        },
    }
}

mod cli;
mod notices;
mod questions;
mod registry;
mod server;

use switchy_thread::sync::{Arc, OnceLock};

use bmux_plugin::wire_events::WireEventPort;
use bmux_plugin_sdk::NativeCommandContext;
use bmux_plugin_sdk::author::{self, Activation, Call, Declarations, Plugin};
use bmux_tab_bar_plugin_api::question_answers;
use declaration::provides::{
    shaders_control_v1, shaders_late_state_v1, shaders_late_v1, shaders_looks_v1, shaders_state_v1,
    shaders_watch_v1, shaders_window_v1,
};
use questions::Reply;
use server::Server;

#[derive(Default)]
pub struct ShadersPlugin {
    /// The windows of the server this instance runs in.
    server: OnceLock<Arc<Server>>,
}

impl ShadersPlugin {
    fn server(&self) -> author::Result<&Server> {
        self.server
            .get()
            .map(Arc::as_ref)
            .ok_or_else(|| author::Error::unavailable("the shaders plugin is not active"))
    }
}

macro_rules! commands {
    ($($name:ident = $id:literal),* $(,)?) => {
        impl declaration::Commands for ShadersPlugin {
            async fn panel(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
                cli::panel(cx, &context).await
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
            .provide::<dyn shaders_watch_v1::v1::ShadersWatchV1>()
            .provide::<dyn shaders_looks_v1::v1::ShadersLooksV1>()
            .provide::<dyn shaders_control_v1::v1::ShadersControlV1>()
            .provide::<dyn shaders_late_v1::v1::ShadersLateV1>()
            .provide::<dyn shaders_late_state_v1::v1::ShadersLateStateV1>()
            .subscribe::<question_answers::v1::Client>()
            .commands::<dyn declaration::Commands>();
    }

    // Lifecycle hooks are `async fn` by signature; there is nothing to await.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn activate(&self, cx: &mut Activation) -> author::Result<()> {
        let context = cx.native_with_capabilities();
        let sink =
            WireEventPort::for_activation(&context.capabilities).map(WireEventPort::into_sink);
        // Later than any epoch before it, which is all it has to be.
        let epoch = switchy_time::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(1, |since| {
                u64::try_from(since.as_millis()).unwrap_or(u64::MAX).max(1)
            });
        let server = Arc::new(Server::new(epoch, sink, notices::Notices::spawn(cx)?));
        let windows = Arc::clone(&server);
        let questions = questions::Questions::spawn(cx, move |window, reply| {
            let told = match reply {
                Reply::Command(command) => windows.send(Some(window), &command).map(drop),
                Reply::Answer(key, answer) => windows.answer(Some(window), &key, None, answer),
            };
            if let Err(error) = told {
                switchy_log::debug!(%error, "an answer about a shader does not reach its window");
            }
        });
        server.ask_with(questions?);
        let _ = self.server.set(server);
        Ok(())
    }
}

bmux_plugin_sdk::plugin!(ShadersPlugin);
