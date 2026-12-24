#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! GitHub Actions runners as remote machines, through the `gh` command and its
//! sign-in.

/// Plugin declaration generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::schema! {
        source: "bpdl/github-machines-plugin.bpdl",
        manifest: true,
        imports: {
            machines: {
                schema: ::bmux_machines_plugin_api::export_schema,
                crate_path: ::bmux_machines_plugin_api,
            },
        },
    }
}

mod github;
mod pipe;

use bmux_machines_plugin_api::extension_points::provider_v1 as provider;
use bmux_machines_plugin_api::machine_types::{CreateRequest, Machine, MachineError, Reach};
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use bmux_plugin_sdk::prelude::NativeCommandContext;
use bmux_plugin_sdk::rt::io::HostIo;
use std::future::ready;

/// The provider of GitHub Actions runners.
#[derive(Default)]
pub struct GithubMachinesPlugin {
    github: github::Github,
}

impl Plugin for GithubMachinesPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.extend::<provider::Point>()
            .commands::<dyn declaration::Commands>()
            .host_io(HostIo::Process);
    }
}

impl provider::Behavior for GithubMachinesPlugin {
    async fn problem(&self, _cx: &Call) -> author::Result<Option<String>> {
        Ok(self.github.problem().await)
    }

    fn is_set_up(&self, _cx: &Call) -> impl Future<Output = author::Result<bool>> + Send {
        ready(Ok(self.github.is_set_up()))
    }

    fn add(
        &self,
        _cx: &Call,
        _name: String,
        _address: String,
    ) -> impl Future<Output = author::Result<Result<Machine, MachineError>>> + Send {
        ready(Ok(Err(MachineError::Unsupported {
            reason: "GitHub Actions makes its own machines; use `bmux machine create`".to_owned(),
        })))
    }

    async fn list_machines(
        &self,
        _cx: &Call,
    ) -> author::Result<Result<Vec<Machine>, MachineError>> {
        Ok(self.github.list().await)
    }

    async fn get(&self, _cx: &Call, id: String) -> author::Result<Result<Machine, MachineError>> {
        Ok(self.github.get(&id).await)
    }

    async fn create(
        &self,
        _cx: &Call,
        request: CreateRequest,
    ) -> author::Result<Result<Machine, MachineError>> {
        Ok(self.github.create(&request).await)
    }

    fn extend(
        &self,
        _cx: &Call,
        _id: String,
        _lifetime_seconds: u64,
    ) -> impl Future<Output = author::Result<Result<Machine, MachineError>>> + Send {
        ready(Ok(Err(github::unsupported(
            "a GitHub runner's time is set when it is created",
        ))))
    }

    fn start(
        &self,
        _cx: &Call,
        _id: String,
        _lifetime_seconds: u64,
    ) -> impl Future<Output = author::Result<Result<Machine, MachineError>>> + Send {
        ready(Ok(Err(nothing_kept())))
    }

    fn stop(
        &self,
        _cx: &Call,
        _id: String,
    ) -> impl Future<Output = author::Result<Result<Machine, MachineError>>> + Send {
        ready(Ok(Err(nothing_kept())))
    }

    async fn delete(&self, _cx: &Call, id: String) -> author::Result<Result<(), MachineError>> {
        Ok(self.github.delete(&id).await)
    }

    async fn reach(
        &self,
        _cx: &Call,
        id: String,
        terminal: bool,
    ) -> author::Result<Result<Reach, MachineError>> {
        Ok(self.github.reach(&id, terminal).await)
    }
}

fn nothing_kept() -> MachineError {
    github::unsupported(
        "a GitHub runner keeps nothing once it is off; delete it and create another",
    )
}

impl declaration::Commands for GithubMachinesPlugin {
    async fn init(&self, _cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        let [repository] = &*context.arguments else {
            return Err(author::Error::failed("give one OWNER/REPOSITORY"));
        };
        match self.github.init(repository).await {
            Ok(true) => println!("Added .github/workflows/machine.yml to {repository}."),
            Ok(false) => {
                println!("{repository} already has a machine workflow, which stays as it is.");
            }
            Err(MachineError::NotFound) => {
                return Err(author::Error::failed(format!(
                    "{repository} was not found, or you may not write to it"
                )));
            }
            Err(MachineError::Failed { reason } | MachineError::Unsupported { reason }) => {
                return Err(author::Error::failed(reason));
            }
        }
        println!("Create a machine with `bmux machine create NAME --provider github`.");
        Ok(0)
    }

    fn workflow(
        &self,
        _cx: &Call,
        _context: NativeCommandContext,
    ) -> impl Future<Output = author::Result<i32>> + Send {
        print!("{}", github::WORKFLOW);
        ready(Ok(0))
    }
}

bmux_plugin_sdk::plugin!(GithubMachinesPlugin);

#[cfg(test)]
mod tests {
    #[test]
    fn the_definition_matches_its_manifest() {
        super::plugin_definition().validate().unwrap();
    }
}
