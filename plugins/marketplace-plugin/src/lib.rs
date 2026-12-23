#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Installing plugins from signed repositories, from a terminal or a screen.
//!
//! Repositories, signatures and the installed layout are
//! `bmux_plugin_repository`'s. This plugin decides who may ask, shows a person
//! what would happen, and has the running server use what was installed
//! ([`installer`]). The backend serves `bmux_marketplace_plugin_api`'s
//! contract for the machine the server runs on ([`server`]); `bmux plugin
//! search`, `install` and the rest ([`cli`]) are one interface to it, and
//! work on the files directly when no server runs ([`place`]).
//!
//! Plugins are native code with the user's full access, so only a person may
//! change which are installed: the service refuses other plugins' calls, and
//! the commands refuse to run on another plugin's behalf. In an attached
//! client the frontend shows the same as screens ([`ui`]).

/// Plugin declaration generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::plugin_manifest! {
        package: {
            schema: ::bmux_marketplace_plugin_api::export_schema,
            crate_path: ::bmux_marketplace_plugin_api,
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

use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use bmux_plugin::activation_ports::ActivationPorts;
use bmux_plugin_sdk::author::{self, Activation, Call, Deactivation, Declarations, Plugin};
use bmux_plugin_sdk::{HostAsyncHandle, NativeCommandContext, rt};
use declaration::provides::{marketplace_commands, marketplace_state};
use installer::{Installer, Places};

const PLUGIN_ID: &str = "bmux.marketplace";

#[derive(Default)]
pub struct MarketplacePlugin {
    /// The plugins of the server this instance runs in.
    installer: OnceLock<Arc<Installer>>,
    tasks: OnceLock<HostAsyncHandle>,
    /// The attached client this instance is kept by, if one keeps it.
    ports: ActivationPorts,
    client: OnceLock<Arc<Installer>>,
    /// The open screen.
    screen: Mutex<Option<rt::JoinHandle<()>>>,
}

impl MarketplacePlugin {
    async fn open(&self, cx: &Call) -> author::Result<i32> {
        let (prompt, _) = self.ports.ports().map_err(|_| {
            author::Error::unavailable(
                "open this in an attached bmux; `bmux plugin` lists the commands that work here",
            )
        })?;
        // The screen outlives this command, and with it the command's host.
        let route = cx
            .blocking_entered("marketplace-route", || {
                bmux_plugin::capture_async_command_route(bmux_plugin::ASYNC_SERVICE_ROUTE_V1)
            })
            .await?
            .map_err(author::Error::unavailable)?
            .with_backpressure();
        let client = self
            .client
            .get()
            .ok_or_else(|| author::Error::unavailable("the marketplace is not active"))?;
        let ui = ui::Ui {
            prompt,
            server: place::Place::server(place::Route::Attached(route)),
            client: Arc::clone(client),
        };
        let mut screen = self.screen.lock().unwrap_or_else(PoisonError::into_inner);
        if screen.as_ref().is_none_or(rt::JoinHandle::is_finished) {
            *screen = Some(rt::spawn_named("marketplace", ui.run()));
        }
        drop(screen);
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
            .commands::<dyn declaration::Commands>();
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
        let installer = |host| Arc::new(Installer::new(&places, &native.registered_plugins, host));
        // Only a client that keeps this instance hands it ports.
        if self.ports.activate(cx.lifecycle()).is_ok() {
            let _ = self
                .client
                .set(installer(Arc::new(ui::AttachedClient(host))));
        } else {
            let _ = self
                .installer
                .set(installer(Arc::new(server::Server(host))));
            let _ = self.tasks.set(tasks.clone());
        }
        Ok(())
    }

    async fn deactivate(&self, cx: &mut Deactivation) -> author::Result<()> {
        self.ports.close(cx.lifecycle())?;
        let screen = self
            .screen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(screen) = screen {
            screen.abort();
            let _ = screen.await;
        }
        self.ports.drained(cx.lifecycle())
    }
}

bmux_plugin_sdk::plugin!(MarketplacePlugin);
