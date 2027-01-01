#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Installing plugins from repositories and plain files, from a terminal or a
//! screen.
//!
//! Repositories, plain files, signatures and the installed layout are
//! `bmux_plugin_repository`'s. This plugin decides who may ask, shows a person
//! what would happen, and has the running server use what was installed
//! ([`installer`]). The backend serves `bmux_marketplace_plugin_api`'s
//! contract for the machine the server runs on ([`server`]); `bmux plugin
//! search`, `install` and the rest ([`cli`]) are one interface to it, and
//! work on the files directly when no server runs ([`place`]).
//!
//! Plugins are native code with the user's full access (but for packages that
//! bring only files, such as shaders, which run no program code), so only a person may
//! change which are installed: the service refuses other plugins' calls, and
//! the commands refuse to run on another plugin's behalf. In an attached
//! client the frontend shows the same on a screen of its own ([`ui`]).

/// Plugin declaration generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::plugin_manifest! {
        package: {
            schema: ::bmux_marketplace_plugin_api::export_schema,
            crate_path: ::bmux_marketplace_plugin_api,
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
mod convert;
mod installer;
mod official;
mod place;
mod publish;
mod server;
mod show;
mod ui;

use bmux_attach_input_protocol::extension_points::presentation_v1;
use bmux_attach_input_protocol::kept::{KeptPresentation, KeptSlot, PresentationContributor};
use bmux_plugin_sdk::author::{self, Activation, Call, Deactivation, Declarations, Plugin};
use bmux_plugin_sdk::{HostAsyncHandle, NativeCommandContext};
use declaration::provides::{
    marketplace_commands, marketplace_files, marketplace_plans, marketplace_resources,
    marketplace_state,
};
use installer::{Installer, Places, Settings};
pub use publish::set_resource_check;
use switchy_thread::sync::{Arc, OnceLock};

const PLUGIN_ID: &str = "bmux.marketplace";

#[derive(Default)]
pub struct MarketplacePlugin {
    /// The plugins of the server this instance runs in.
    installer: OnceLock<Arc<Installer>>,
    tasks: OnceLock<HostAsyncHandle>,
    /// The screen of the attached client that keeps this instance, if one does.
    screen: KeptSlot<ui::Shown>,
}

impl PresentationContributor for MarketplacePlugin {
    fn kept_presentation(&self) -> Option<Arc<KeptPresentation>> {
        self.screen.presentation()
    }
}

impl MarketplacePlugin {
    async fn open(&self, cx: &Call) -> author::Result<i32> {
        let unavailable = || {
            author::Error::unavailable(
                "open this in an attached bmux; `bmux plugin` lists the commands that work here",
            )
        };
        if self.screen.presentation().is_none() {
            return Err(unavailable());
        }
        // The screen outlives this command, and with it the command's host.
        let route = cx
            .blocking_entered("marketplace-route", || {
                bmux_plugin::capture_async_command_route(bmux_plugin::ASYNC_SERVICE_ROUTE_V1)
            })
            .await?
            .map_err(author::Error::unavailable)?
            .with_backpressure();
        let server = place::Place::server(place::Route::Attached(route));
        self.screen
            .with(|screen| screen.toggle(server))
            .ok_or_else(unavailable)?;
        Ok(0)
    }
}

macro_rules! commands {
    ($($name:ident),* $(,)?) => {
        impl declaration::Commands for MarketplacePlugin {
            async fn browse(&self, cx: &Call, _: NativeCommandContext) -> author::Result<i32> {
                self.open(cx).await
            }
            $(async fn $name(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
                cli::$name(cx, &context).await
            })*
        }
    };
}

commands!(
    search,
    info,
    install,
    update,
    remove,
    rollback,
    installed,
    repository_add,
    repository_list,
    repository_remove,
    repository_approve_key,
    repository_key,
    repository_publish,
);

impl Plugin for MarketplacePlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn marketplace_state::v1::MarketplaceState>()
            .provide::<dyn marketplace_commands::v1::MarketplaceCommands>()
            .provide::<dyn marketplace_files::v1::MarketplaceFiles>()
            .provide::<dyn marketplace_plans::v1::MarketplacePlans>()
            .provide::<dyn marketplace_resources::v1::MarketplaceResources>()
            .commands::<dyn declaration::Commands>()
            // Each attachment keeps an instance for its screen.
            .extend::<presentation_v1::Point>();
    }

    // Lifecycle hooks are `async fn` by signature; there is nothing to await.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn activate(&self, cx: &mut Activation) -> author::Result<()> {
        // A command-local instance has no server to work for.
        let (Ok(host), Some(tasks)) = (cx.host(), cx.tasks()) else {
            return Ok(());
        };
        let native = cx.native();
        let places = Places {
            data_dir: native.connection.data_dir.clone().into(),
            state_dir: native.connection.state_dir.clone().into(),
        };
        // bmux starts all the same, with the stricter rule until it is mended.
        let settings = Settings::parse(cx.settings()).unwrap_or_else(|error| {
            switchy_log::warn!(%error, "only signed plugins are installed until this is corrected");
            Settings { signed_only: true }
        });
        let installer = |host| {
            Arc::new(Installer::new(
                &places,
                settings,
                &native.registered_plugins,
                host,
            ))
        };
        if let Some(presentation) =
            KeptPresentation::for_activation(cx.plugin_id(), cx.capabilities())
        {
            let client = installer(Arc::new(ui::AttachedClient(host.clone())));
            let (screen, work) = ui::Shown::mount(&presentation, client);
            cx.spawn("marketplace", work)?;
            match screen.follow_theme(&host) {
                Ok(theme) => cx.spawn("marketplace theme", theme)?,
                Err(error) => switchy_log::warn!(%error, "the marketplace shows its own colors"),
            }
            self.screen.set(presentation, screen);
        } else {
            let _ = self
                .installer
                .set(installer(Arc::new(server::Server::new(host))));
            let _ = self.tasks.set(tasks.clone());
        }
        Ok(())
    }

    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)] // As above.
    async fn deactivate(&self, _cx: &mut Deactivation) -> author::Result<()> {
        self.screen.clear();
        Ok(())
    }
}

bmux_plugin_sdk::plugin!(MarketplacePlugin);
