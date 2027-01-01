#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Remote machines: `bmux machine create work`, then `bmux machine open work`
//! attaches to bmux on it.
//!
//! Machines come from provider plugins, which contribute to this plugin's
//! `provider` extension point. The server's instance forwards
//! `machine-commands` to them. The commands ([`cli`]) run in the invoking
//! process: they name machines, wait for them, and on the first `open` pair
//! this device with the machine ([`setup`]), which from then on is a saved
//! host of the connections plugin.

/// Plugin declaration generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::plugin_manifest! {
        package: {
            schema: ::bmux_machines_plugin_api::export_schema,
            crate_path: ::bmux_machines_plugin_api,
        },
    }
}

mod cli;
mod setup;

use bmux_machines_plugin_api::extension_points::provider_v1 as point;
use bmux_machines_plugin_api::machine_types::{
    CreateRequest, Machine, MachineError, Provider, Reach,
};
use bmux_machines_plugin_api::provider_types::ProviderStatus;
use bmux_machines_plugin_api::{machine_commands, provider_commands};
use bmux_plugin::owned_extensions::OwnedExtensions;
use bmux_plugin_sdk::author::{self, Activation, Call, Declarations, Plugin};
use bmux_plugin_sdk::prelude::NativeCommandContext;
use bmux_plugin_sdk::rt::io::HostIo;
use switchy_thread::sync::{PoisonError, RwLock};

/// The remote machines plugin.
#[derive(Default)]
pub struct MachinesPlugin {
    /// The providers, in the server's instance.
    providers: RwLock<Option<OwnedExtensions>>,
}

impl MachinesPlugin {
    fn port(&self) -> author::Result<OwnedExtensions> {
        self.providers
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| author::Error::unavailable("machine providers run in the bmux server"))
    }

    /// Ask the provider called `provider`.
    async fn ask<R: serde::de::DeserializeOwned + Send + 'static>(
        &self,
        provider: &str,
        request: point::Request,
    ) -> author::Result<Result<R, MachineError>> {
        let port = self.port()?;
        let contributions = port.contributions::<point::Point>().await.map_err(failed)?;
        let Some(owner) = contributions
            .into_iter()
            .find(|contribution| contribution.data.id == provider)
        else {
            return Ok(Err(MachineError::Failed {
                reason: format!("no machine provider is called {provider}"),
            }));
        };
        port.call::<point::Point, _>(&owner.plugin_id, &request)
            .await
            .map_err(failed)
    }
}

#[allow(clippy::needless_pass_by_value)] // Used as `map_err(failed)`.
fn failed(error: bmux_plugin_sdk::PluginError) -> author::Error {
    author::Error::failed(error.to_string())
}

impl Plugin for MachinesPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn machine_commands::v1::MachineCommands>()
            .provide::<dyn provider_commands::v1::ProviderCommands>()
            .commands::<dyn declaration::Commands>()
            // The commands run each provider's program and this bmux, and
            // talk to the local server.
            .host_io(HostIo::Process)
            .host_io(HostIo::UnixConnect)
            .host_io(HostIo::NamedPipeConnect);
    }

    fn activate(&self, cx: &mut Activation) -> impl Future<Output = author::Result<()>> + Send {
        *self
            .providers
            .write()
            .unwrap_or_else(PoisonError::into_inner) =
            bmux_plugin::owned_extensions::take(cx.capabilities());
        std::future::ready(Ok(()))
    }
}

impl machine_commands::v1::MachineCommands for MachinesPlugin {
    async fn providers(&self, _cx: &Call) -> author::Result<Vec<Provider>> {
        let port = self.port()?;
        let mut providers = Vec::new();
        for contribution in port.contributions::<point::Point>().await.map_err(failed)? {
            let problem = port
                .call::<point::Point, _>(&contribution.plugin_id, &point::Request::Problem {})
                .await
                .map_err(failed)?;
            providers.push(Provider {
                id: contribution.data.id,
                name: contribution.data.name,
                problem,
            });
        }
        Ok(providers)
    }

    async fn list_machines(
        &self,
        _cx: &Call,
        provider: String,
    ) -> author::Result<Result<Vec<Machine>, MachineError>> {
        self.ask(&provider, point::Request::ListMachines {}).await
    }

    async fn get(
        &self,
        _cx: &Call,
        provider: String,
        id: String,
    ) -> author::Result<Result<Machine, MachineError>> {
        self.ask(&provider, point::Request::Get { id }).await
    }

    async fn create(
        &self,
        _cx: &Call,
        provider: String,
        request: CreateRequest,
    ) -> author::Result<Result<Machine, MachineError>> {
        self.ask(&provider, point::Request::Create { request })
            .await
    }

    async fn extend(
        &self,
        _cx: &Call,
        provider: String,
        id: String,
        lifetime_seconds: u64,
    ) -> author::Result<Result<Machine, MachineError>> {
        let request = point::Request::Extend {
            id,
            lifetime_seconds,
        };
        self.ask(&provider, request).await
    }

    async fn start(
        &self,
        _cx: &Call,
        provider: String,
        id: String,
        lifetime_seconds: u64,
    ) -> author::Result<Result<Machine, MachineError>> {
        let request = point::Request::Start {
            id,
            lifetime_seconds,
        };
        self.ask(&provider, request).await
    }

    async fn stop(
        &self,
        _cx: &Call,
        provider: String,
        id: String,
    ) -> author::Result<Result<Machine, MachineError>> {
        self.ask(&provider, point::Request::Stop { id }).await
    }

    async fn delete(
        &self,
        _cx: &Call,
        provider: String,
        id: String,
    ) -> author::Result<Result<(), MachineError>> {
        self.ask(&provider, point::Request::Delete { id }).await
    }

    async fn reach(
        &self,
        _cx: &Call,
        provider: String,
        id: String,
        terminal: bool,
    ) -> author::Result<Result<Reach, MachineError>> {
        self.ask(&provider, point::Request::Reach { id, terminal })
            .await
    }
}

impl provider_commands::v1::ProviderCommands for MachinesPlugin {
    async fn statuses(&self, _cx: &Call) -> author::Result<Vec<ProviderStatus>> {
        let port = self.port()?;
        let mut statuses = Vec::new();
        for contribution in port.contributions::<point::Point>().await.map_err(failed)? {
            let set_up = port
                .call::<point::Point, _>(&contribution.plugin_id, &point::Request::IsSetUp {})
                .await
                .map_err(failed)?;
            statuses.push(ProviderStatus {
                provider: contribution.data.id,
                set_up,
                existing: contribution.data.existing,
            });
        }
        Ok(statuses)
    }

    async fn add(
        &self,
        _cx: &Call,
        provider: String,
        name: String,
        address: String,
    ) -> author::Result<Result<Machine, MachineError>> {
        self.ask(&provider, point::Request::Add { name, address })
            .await
    }
}

impl declaration::Commands for MachinesPlugin {
    async fn create(&self, _cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        exit(cli::create(&context).await)
    }

    async fn add(&self, _cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        exit(cli::add(&context).await)
    }

    async fn open(&self, _cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        exit(cli::open(&context).await)
    }

    async fn list(&self, _cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        exit(cli::list(&context).await)
    }

    async fn start(&self, _cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        exit(cli::start(&context).await)
    }

    async fn stop(&self, _cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        exit(cli::stop(&context).await)
    }

    async fn extend(&self, _cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        exit(cli::extend(&context).await)
    }

    async fn shell(&self, _cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        exit(cli::shell(&context).await)
    }

    async fn run(&self, _cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        exit(cli::run(&context).await)
    }

    async fn delete(&self, _cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        exit(cli::delete(&context).await)
    }
}

fn exit(result: bmux_error::Result<i32>) -> author::Result<i32> {
    result.map_err(|error| author::Error::failed(format!("{error:#}")))
}

bmux_plugin_sdk::plugin!(MachinesPlugin);

#[cfg(test)]
mod tests {
    #[test]
    fn the_definition_matches_its_manifest() {
        super::plugin_definition().validate().unwrap();
    }
}
