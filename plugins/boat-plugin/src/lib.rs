#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Remote machines on [boat.dev](https://boat.dev), through its `boat` command
//! and the sign-in that command already has.

/// Plugin declaration generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::schema! {
        source: "bpdl/boat-plugin.bpdl",
        manifest: true,
        imports: {
            machines: {
                schema: ::bmux_machines_plugin_api::export_schema,
                crate_path: ::bmux_machines_plugin_api,
            },
        },
    }
}

mod boat;

use bmux_machines_plugin_api::extension_points::provider_v1 as provider;
use bmux_machines_plugin_api::machine_types::{CreateRequest, Machine, MachineError, Reach};
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use bmux_plugin_sdk::rt::io::HostIo;
use std::future::ready;

/// The boat.dev machine provider.
#[derive(Default)]
pub struct BoatPlugin {
    boat: boat::Boat,
}

impl Plugin for BoatPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.extend::<provider::Point>().host_io(HostIo::Process);
    }
}

impl provider::Behavior for BoatPlugin {
    async fn problem(&self, _cx: &Call) -> author::Result<Option<String>> {
        Ok(self.boat.problem().await)
    }

    async fn is_set_up(&self, _cx: &Call) -> author::Result<bool> {
        Ok(self.boat.is_installed().await)
    }

    fn add(
        &self,
        _cx: &Call,
        _name: String,
        _address: String,
    ) -> impl Future<Output = author::Result<Result<Machine, MachineError>>> + Send {
        ready(Ok(Err(MachineError::Unsupported {
            reason: "boat.dev makes its own machines; use `bmux machine create`".to_owned(),
        })))
    }

    async fn list_machines(
        &self,
        _cx: &Call,
    ) -> author::Result<Result<Vec<Machine>, MachineError>> {
        Ok(self.boat.list().await)
    }

    async fn get(&self, _cx: &Call, id: String) -> author::Result<Result<Machine, MachineError>> {
        Ok(self.boat.get(&id).await)
    }

    async fn create(
        &self,
        _cx: &Call,
        request: CreateRequest,
    ) -> author::Result<Result<Machine, MachineError>> {
        Ok(self.boat.create(&request).await)
    }

    async fn extend(
        &self,
        _cx: &Call,
        id: String,
        lifetime_seconds: u64,
    ) -> author::Result<Result<Machine, MachineError>> {
        Ok(self.boat.extend(&id, lifetime_seconds).await)
    }

    async fn start(
        &self,
        _cx: &Call,
        id: String,
        lifetime_seconds: u64,
    ) -> author::Result<Result<Machine, MachineError>> {
        Ok(self.boat.start(&id, lifetime_seconds).await)
    }

    async fn stop(&self, _cx: &Call, id: String) -> author::Result<Result<Machine, MachineError>> {
        Ok(self.boat.stop(&id).await)
    }

    async fn delete(&self, _cx: &Call, id: String) -> author::Result<Result<(), MachineError>> {
        Ok(self.boat.delete(&id).await)
    }

    async fn reach(
        &self,
        _cx: &Call,
        id: String,
        terminal: bool,
    ) -> author::Result<Result<Reach, MachineError>> {
        Ok(self.boat.reach(&id, terminal).await)
    }
}

bmux_plugin_sdk::plugin!(BoatPlugin);

#[cfg(test)]
mod tests {
    #[test]
    fn the_definition_matches_its_manifest() {
        super::plugin_definition().validate().unwrap();
    }
}
