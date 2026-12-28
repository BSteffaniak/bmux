#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! The user's own computers as machines, through the installed `ssh` command.

/// Plugin declaration generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::schema! {
        source: "bpdl/ssh-plugin.bpdl",
        manifest: true,
        imports: {
            connections: {
                schema: ::bmux_connections_plugin_api::export_schema,
                crate_path: ::bmux_connections_plugin_api,
            },
            machines: {
                schema: ::bmux_machines_plugin_api::export_schema,
                crate_path: ::bmux_machines_plugin_api,
            },
        },
    }
}

mod ssh;

use bmux_connections_plugin_api::extension_points::host_source_v1 as host_source;
use bmux_connections_plugin_api::host_types::{HostProgram, KnownHost};
use bmux_machines_plugin_api::extension_points::provider_v1 as provider;
use bmux_machines_plugin_api::machine_types::{CreateRequest, Machine, MachineError, Reach};
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use bmux_plugin_sdk::rt::io::HostIo;
use std::future::ready;

/// The provider of the user's own computers.
#[derive(Default)]
pub struct SshPlugin {
    ssh: ssh::Ssh,
}

impl Plugin for SshPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.extend::<provider::Point>()
            .extend::<host_source::Point>()
            .host_io(HostIo::Process);
    }
}

impl provider::Behavior for SshPlugin {
    async fn problem(&self, _cx: &Call) -> author::Result<Option<String>> {
        Ok(self.ssh.problem().await)
    }

    fn is_set_up(&self, _cx: &Call) -> impl Future<Output = author::Result<bool>> + Send {
        ready(Ok(true))
    }

    async fn add(
        &self,
        _cx: &Call,
        name: String,
        address: String,
    ) -> author::Result<Result<Machine, MachineError>> {
        Ok(self.ssh.add(name, &address).await)
    }

    async fn list_machines(
        &self,
        _cx: &Call,
    ) -> author::Result<Result<Vec<Machine>, MachineError>> {
        Ok(self.ssh.list().await)
    }

    async fn get(&self, _cx: &Call, id: String) -> author::Result<Result<Machine, MachineError>> {
        Ok(self.ssh.get(&id).await)
    }

    fn create(
        &self,
        _cx: &Call,
        _request: CreateRequest,
    ) -> impl Future<Output = author::Result<Result<Machine, MachineError>>> + Send {
        ready(Ok(Err(ssh::unchangeable())))
    }

    fn extend(
        &self,
        _cx: &Call,
        _id: String,
        _lifetime_seconds: u64,
    ) -> impl Future<Output = author::Result<Result<Machine, MachineError>>> + Send {
        ready(Ok(Err(ssh::unchangeable())))
    }

    fn start(
        &self,
        _cx: &Call,
        _id: String,
        _lifetime_seconds: u64,
    ) -> impl Future<Output = author::Result<Result<Machine, MachineError>>> + Send {
        ready(Ok(Err(ssh::unchangeable())))
    }

    fn stop(
        &self,
        _cx: &Call,
        _id: String,
    ) -> impl Future<Output = author::Result<Result<Machine, MachineError>>> + Send {
        ready(Ok(Err(ssh::unchangeable())))
    }

    fn delete(
        &self,
        _cx: &Call,
        id: String,
    ) -> impl Future<Output = author::Result<Result<(), MachineError>>> + Send {
        ready(Ok(self.ssh.remove(&id)))
    }

    fn reach(
        &self,
        _cx: &Call,
        id: String,
        terminal: bool,
    ) -> impl Future<Output = author::Result<Result<Reach, MachineError>>> + Send {
        ready(Ok(self.ssh.reach(&id, terminal)))
    }
}

/// Commands run on the user's computers as on paired hosts.
impl host_source::Behavior for SshPlugin {
    fn list_hosts(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<Result<Vec<KnownHost>, String>>> + Send {
        let known = |name| KnownHost { name, online: None };
        ready(Ok(self
            .ssh
            .hosts()
            .map(|names| names.into_iter().map(known).collect())))
    }

    fn reach(
        &self,
        _cx: &Call,
        name: String,
    ) -> impl Future<Output = author::Result<Result<Option<HostProgram>, String>>> + Send {
        ready(Ok(self.ssh.reach_host(&name)))
    }
}

bmux_plugin_sdk::plugin!(SshPlugin);

#[cfg(test)]
mod tests {
    #[test]
    fn the_definition_matches_its_manifest() {
        super::plugin_definition().validate().unwrap();
    }
}
