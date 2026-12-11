//! Optional plugin-owned presentation commands and authoritative managed hosts.
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
/// Plugin declaration generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::plugin_manifest! {
        package: {
            schema: ::bmux_presenter_plugin_api::export_schema,
            crate_path: ::bmux_presenter_plugin_api,
        },
    }
}

mod broadcast;
mod cli;
mod commands;
mod demo;
mod gallery;
mod managed_input;
mod mirror;
mod owned_runtime;
mod owner;
pub mod playbook;
pub mod playbook_capture;
pub mod playbook_component;
pub mod playbook_controller;
mod playbook_live;
mod playbook_observer;
mod player;
mod player_evidence;
mod rich;
mod services;
mod source;
mod tls;
mod viewer;
mod web;
mod web_host;

pub use demo::linked_registry as linked_demo_registry;
pub use owner::LinkedOwner;

use bmux_plugin_sdk::NativeCommandContext;
use bmux_plugin_sdk::author::{self, Activation, Call, Deactivation, Declarations, Plugin};
use bmux_plugin_sdk::rt::io::HostIo;
use declaration::provides::{presenter_host_v1, presenter_host_v2, presenter_view_v2};

#[derive(Default)]
pub struct PresenterPlugin {
    managed: services::ManagedHosts,
}
impl Plugin for PresenterPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn presenter_view_v2::v1::PresenterViewV2>()
            .provide::<dyn presenter_host_v1::v1::PresenterHostV1>()
            .provide::<dyn presenter_host_v2::v1::PresenterHostV2>()
            .commands::<dyn declaration::Commands>()
            // Standalone TLS hosts and browser views listen; joining connects
            // to a TLS host; viewers, managed hosting from the CLI, broadcast
            // sources and playbook owners connect to the local server (its
            // Unix socket, or named pipe on Windows); owned playbook services
            // are child processes; hosts and players stop on an interrupt.
            .host_io(HostIo::TcpListen)
            .host_io(HostIo::TcpConnect)
            .host_io(HostIo::UnixConnect)
            .host_io(HostIo::NamedPipeConnect)
            .host_io(HostIo::Process)
            .host_io(HostIo::Signal);
    }

    fn activate(&self, cx: &mut Activation) -> impl Future<Output = author::Result<()>> + Send {
        self.managed.bind_environment(cx.native());
        std::future::ready(Ok(()))
    }

    fn deactivate(
        &self,
        _cx: &mut Deactivation,
    ) -> impl Future<Output = author::Result<()>> + Send {
        std::future::ready(self.managed.admit_retirement())
    }
}

// Every present command runs in the invoking CLI process on this instance.
impl declaration::Commands for PresenterPlugin {
    async fn present_play(&self, _cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        run(context).await
    }

    async fn present_host(&self, _cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        run(context).await
    }

    async fn present_join(&self, _cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        run(context).await
    }

    async fn present_check(
        &self,
        _cx: &Call,
        context: NativeCommandContext,
    ) -> author::Result<i32> {
        run(context).await
    }
}

async fn run(context: NativeCommandContext) -> author::Result<i32> {
    if !context.invocation_source.is_cli() {
        return Err(author::Error::failed(
            "present commands require standalone CLI invocation; attach terminal is already owned",
        ));
    }
    let command = cli::Command::parse(&context.command, &context.arguments)
        .map_err(|error| author::Error::failed(error.to_string()))?;
    commands::run(command, &context)
        .await
        .map(|()| bmux_plugin_sdk::EXIT_OK)
        .map_err(|error| author::Error::failed(format!("{error:#}")))
}

bmux_plugin_sdk::plugin!(PresenterPlugin);

#[cfg(test)]
mod tests {
    #[test]
    fn manifest_declares_packaged_mermaid_and_caller_owned_commands() {
        let manifest =
            bmux_plugin::PluginManifest::from_toml_str(crate::declaration::PLUGIN_MANIFEST)
                .unwrap();
        assert_eq!(manifest.commands.len(), 4);
        assert!(
            manifest
                .commands
                .iter()
                .all(|command| command.path.len() == 2 && command.path[0] == "present")
        );
        for name in [
            "present-play",
            "present-host",
            "present-join",
            "present-check",
        ] {
            let command = manifest
                .commands
                .iter()
                .find(|command| command.name == name)
                .unwrap();
            assert_eq!(
                command.execution,
                bmux_plugin_sdk::CommandExecutionKind::CallerProcess
            );
        }
    }
}

#[cfg(test)]
mod embedded_declaration_identity_tests {
    #[test]
    fn definition_and_selected_manifest_have_one_identity() {
        let definition = super::plugin_definition();
        definition.validate().expect("definition validates");
        let embedded = definition
            .metadata
            .manifest_toml
            .as_deref()
            .expect("embedded declaration");
        let manifest =
            bmux_plugin::PluginManifest::from_toml_str(embedded).expect("valid manifest");
        assert_eq!(definition.metadata.plugin_id, manifest.id);
        assert_eq!(definition.metadata.version, manifest.version);
        assert_eq!(definition.metadata.roles, manifest.component_roles);
        assert_eq!(definition.metadata.contracts, manifest.contracts);
        assert_eq!(
            definition.metadata.required_capabilities,
            manifest
                .required_capabilities
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        );

        // Deterministic verifier fixtures, not claims about built executable bytes.
        // Real selected artifact hashing remains the loader's responsibility.
        let expected_digest = "a".repeat(64);
        let wrong_digest = "b".repeat(64);
        let pinned = format!("artifact_sha256 = \"{expected_digest}\"\n{embedded}");
        let mut inventory = bmux_plugin::PluginCandidateInventory::new();
        inventory
            .add_bundled_manifest(&pinned)
            .expect("inventory declaration");
        for role in &manifest.component_roles {
            let selected = inventory
                .select(&bmux_plugin::PluginSelectionRequest {
                    plugin_id: manifest.id.clone(),
                    role: *role,
                    preference: bmux_plugin::PluginCandidatePreference::Bundled,
                    plugin_api: bmux_plugin_sdk::ApiVersion::new(1, 1),
                    native_abi: bmux_plugin_sdk::ApiVersion::new(1, 1),
                    contracts: manifest.contracts.clone(),
                })
                .expect("select declared role and contracts");
            selected
                .validate_embedded_metadata(&definition.metadata, &expected_digest)
                .expect("selected declaration and embedded identity match");
            assert!(
                selected
                    .validate_embedded_metadata(&definition.metadata, &wrong_digest)
                    .is_err()
            );
            let mut conflicting = definition.metadata.clone();
            conflicting.version.push_str("-conflict");
            assert!(
                selected
                    .validate_embedded_metadata(&conflicting, &expected_digest)
                    .is_err()
            );
        }
    }
}
