#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]
// `cli::client::connect` nests enough async state that laying out its future
// needs more query depth than the default 128.
#![recursion_limit = "256"]

//! Remote access for bmux: a paired device reaches this machine's runtime
//! over Iroh (QUIC), and `bmux connect <host>` attaches through a saved-host
//! transport connector. See `docs/remote-pairing.md`.
//!
//! Identity, trust, pairing and connecting live in [`bmux_remote_transport`];
//! this plugin hosts bmux sessions over them (the listener, ingress and
//! roles), and runs the `remote-*`, `connect` and `kiosk-*` commands.

/// Plugin declaration generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::plugin_manifest! {
        package: {
            schema: ::bmux_connections_plugin_api::export_schema,
            crate_path: ::bmux_connections_plugin_api,
        },
    }
}

mod cli;
mod commands;
mod forward;
mod host;
mod hosts;
mod invoke;
mod machine_name;
mod observe;
mod observe_links;
pub mod paired_hosts;
mod peer_trust;
mod roles;
mod service;
mod shares;
mod transport;
mod tunnels;

// Programs without this plugin built in connect to saved hosts too.
use bmux_connections_plugin_client::{config, connector, kiosk_attach::KioskAttachPort};
// Identity, trust, pairing and the connecting side of the transport are
// shared with every other user of remote access.
use bmux_remote_transport::{audit, identity, known_hosts, link, pairing, relay, storage, trust};

use bmux_connections_plugin_api::{
    connections_commands, forward_tunnels, hosting_admin_state, hosting_commands, hosting_identity,
    hosting_links, hosting_observe, hosting_state, hosts_state, pairing_client_commands,
    peer_pairing_commands, peer_trust_commands, peer_trust_state, pinned_tunnels,
    saved_hosts_state, share_links,
};
use bmux_plugin::owned_extensions::OwnedExtensions;
use bmux_plugin_sdk::author::{self, Activation, Call, Deactivation, Declarations, Plugin};
use bmux_plugin_sdk::prelude::*;
use switchy_thread::sync::{Arc, RwLock};

/// The connections plugin. In a server it hosts remote access (when
/// enabled); in a standalone CLI invocation it runs client and host commands.
pub struct ConnectionsInstance {
    /// Offered by a CLI to the instances of its own commands only.
    terminal: RwLock<Option<KioskAttachPort>>,
    host: RwLock<Option<Arc<host::Host>>>,
    /// The config paths: the activation's, or the invoking CLI's.
    paths: RwLock<Option<bmux_config::ConfigPaths>>,
    /// The server's share links, once it activated.
    shares: RwLock<Option<Arc<shares::Shares>>>,
    /// Plugins that know more hosts, in the server's instance.
    sources: RwLock<Option<OwnedExtensions>>,
}

impl ConnectionsInstance {
    // The simulated locks have no const constructor.
    #[allow(clippy::missing_const_for_fn)]
    fn new() -> Self {
        Self {
            terminal: RwLock::new(None),
            host: RwLock::new(None),
            paths: RwLock::new(None),
            shares: RwLock::new(None),
            sources: RwLock::new(None),
        }
    }

    fn host(&self) -> Option<Arc<host::Host>> {
        self.host
            .read()
            .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner)
            .clone()
    }

    fn shares(&self) -> Option<Arc<shares::Shares>> {
        self.shares
            .read()
            .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner)
            .clone()
    }

    fn sources(&self) -> hosts::Sources {
        hosts::Sources(
            self.sources
                .read()
                .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner)
                .clone(),
        )
    }

    fn paths(&self) -> Option<bmux_config::ConfigPaths> {
        self.paths
            .read()
            .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner)
            .clone()
    }

    /// Start hosting at activation when configured: the host key, the
    /// listener, and the server ingress the host offers this activation.
    /// Synchronous (key files, the trust store): run on the blocking pool.
    fn activate_host(
        context: &NativeLifecycleContext,
        services: Option<PluginHostServices>,
    ) -> bmux_error::Result<host::Host> {
        let settings = config::RemoteSettings::load(context.settings.as_ref())?;
        let commands_on = settings.commands;
        let host = host::Host::new(
            std::path::Path::new(&context.connection.state_dir),
            settings,
        )
        .map_err(|error| error.context("remote host key unavailable"))?;
        let commands = commands::host(std::path::Path::new(&context.connection.state_dir));
        host.set_forward(services.clone().map(|host| {
            Arc::new(forward::Targets {
                host,
                commands,
                commands_on,
            }) as Arc<dyn bmux_remote_transport::transport::forward::Resolver>
        }));
        host.set_ingress(bmux_plugin::stream_admission::IngressPort::for_activation(
            &context.capabilities,
        ));
        host.start_at_activation(&roles::PermissionsGrants::new(services))?;
        Ok(host)
    }

    /// Stop hosting with the activation: every remote connection closes.
    async fn deactivate_host(&self) {
        let host = self
            .host
            .write()
            .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner)
            .take();
        if let Some(host) = host {
            host.shutdown().await;
        }
    }

    /// Commands run in the invoking CLI process, on the host runtime. Terminal
    /// prompts and host calls that block go to the blocking pool.
    async fn command(&self, context: NativeCommandContext) -> Result<i32, PluginCommandError> {
        let failed =
            |error: bmux_error::Error| PluginCommandError::failed(format!("bmux error: {error:#}"));
        cli::require_local_process(&context).map_err(failed)?;
        let name = context.command.as_str();
        if let Some(leaf) = name.strip_prefix("kiosk-") {
            let terminal = self
                .terminal
                .read()
                .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner)
                .clone()
                .ok_or_else(|| {
                    PluginCommandError::failed("kiosk commands run from a local terminal")
                })?;
            let (leaf, arguments) = (leaf.to_owned(), context.arguments.clone());
            let done = cli::blocking(move || Ok(cli::kiosk::run(&leaf, &arguments)))
                .await
                .map_err(failed)??
                .map_err(failed)?;
            return match done {
                cli::kiosk::Done::Exit(code) => Ok(i32::from(code)),
                cli::kiosk::Done::Attach(grant) => {
                    terminal.attach(grant).await.map(i32::from).map_err(failed)
                }
            };
        }
        let result = match name {
            "connect" => cli::client::connect(&context).await,
            "remote-hosts" => cli::hosts::hosts(&context).await,
            "remote-exec" => cli::exec::exec(&context).await,
            "remote-result" => cli::exec::result(&context).await,
            "remote-serve-command" => cli::exec::serve(&context).await,
            "remote-rename" => cli::client::rename(&context),
            "remote-forget" => cli::client::forget(&context),
            "remote-status" => cli::status::status(&context).await,
            "remote-log" => cli::status::log(&context).await,
            "remote-doctor" => cli::doctor::run(&context).await,
            _ => cli::host::run(&cli::paths(&context), name, &context.arguments).await,
        };
        result.map_err(failed)
    }
}

fn run_command<'a>(
    instance: &'a ConnectionsInstance,
    _cx: &'a Call,
    context: NativeCommandContext,
) -> impl std::future::Future<Output = Result<i32, PluginCommandError>> + Send + 'a {
    instance.command(context)
}

impl Plugin for ConnectionsInstance {
    fn declare(d: &mut Declarations<Self>) {
        d.require::<declaration::requires::forward_targets::v1::Client>()
            .require::<declaration::requires::share_targets::v1::Client>()
            .require::<declaration::requires::share_moves::v1::Client>();
        // Remote access: QUIC endpoints, and TCP and UDP to forwarded streams' targets.
        d.host_io(bmux_plugin_sdk::rt::io::HostIo::Quic)
            .host_io(bmux_plugin_sdk::rt::io::HostIo::TcpConnect)
            .host_io(bmux_plugin_sdk::rt::io::HostIo::Udp)
            // Forward tunnels offer a loopback port.
            .host_io(bmux_plugin_sdk::rt::io::HostIo::TcpListen)
            // This machine's own server: calls to a saved host that is this
            // machine, and the commands that administer it.
            .host_io(bmux_plugin_sdk::rt::io::HostIo::UnixConnect)
            .host_io(bmux_plugin_sdk::rt::io::HostIo::NamedPipeConnect)
            // Commands devices run here, programs that reach other hosts, and
            // the interrupt that ends a command there.
            .host_io(bmux_plugin_sdk::rt::io::HostIo::Process)
            .host_io(bmux_plugin_sdk::rt::io::HostIo::Signal);
        d.provide::<dyn connections_commands::v1::ConnectionsCommands>()
            .provide::<dyn saved_hosts_state::v1::SavedHostsState>()
            .provide::<dyn hosts_state::v1::HostsState>()
            .provide::<dyn hosting_commands::v1::HostingCommands>()
            .provide::<dyn hosting_admin_state::v1::HostingAdminState>()
            .provide::<dyn hosting_observe::v1::HostingObserve>()
            .provide::<dyn hosting_links::v1::HostingLinks>()
            .provide::<dyn hosting_identity::v1::HostingIdentity>()
            .provide::<dyn hosting_state::v1::HostingState>()
            .provide::<dyn pairing_client_commands::v1::PairingClientCommands>()
            .provide::<dyn peer_pairing_commands::v1::PeerPairingCommands>()
            .provide::<dyn peer_trust_commands::v1::PeerTrustCommands>()
            .provide::<dyn peer_trust_state::v1::PeerTrustState>()
            .provide::<dyn forward_tunnels::v1::ForwardTunnels>()
            .provide::<dyn pinned_tunnels::v1::PinnedTunnels>()
            .provide::<dyn share_links::v1::ShareLinks>();
        for command in [
            "connect",
            "remote-enable",
            "remote-disable",
            "remote-pair",
            "remote-reset",
            "remote-list",
            "remote-revoke",
            "remote-role",
            "remote-status",
            "remote-log",
            "remote-doctor",
            "remote-hosts",
            "remote-exec",
            "remote-result",
            "remote-serve-command",
            "remote-rename",
            "remote-forget",
            "kiosk-status",
            "kiosk-init",
            "kiosk-issue-token",
            "kiosk-revoke-token",
            "kiosk-attach",
            "kiosk-ssh-print-config",
        ] {
            d.native_command(command, run_command);
        }
    }

    /// In a server, host remote access when configured; a standalone CLI
    /// instance never owns host identity or listeners.
    async fn activate(&self, cx: &mut Activation) -> Result<(), PluginCommandError> {
        let terminal = KioskAttachPort::take(cx.capabilities());
        let context = cx.native_with_capabilities();
        *self
            .paths
            .write()
            .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner) =
            Some(cli::paths_from(&context.connection));
        if terminal.is_some() {
            *self
                .terminal
                .write()
                .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner) = terminal;
            return Ok(());
        }
        *self
            .sources
            .write()
            .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner) =
            bmux_plugin::owned_extensions::take(cx.capabilities());
        let services = cx.host().ok();
        if let Some(services) = &services {
            *self
                .shares
                .write()
                .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner) = Some(
                shares::Shares::new(services.clone(), cli::paths_from(&context.connection)),
            );
        }
        let host = author::blocking("connections-activate", move || {
            Self::activate_host(&context, services)
        })
        .await?
        .map_err(|error| PluginCommandError::failed(format!("{error:#}")))?;
        *self
            .host
            .write()
            .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner) = Some(Arc::new(host));
        Ok(())
    }

    async fn deactivate(&self, _cx: &mut Deactivation) -> Result<(), PluginCommandError> {
        self.deactivate_host().await;
        Ok(())
    }
}

// The one definition both bundling and generated dynamic packaging use.
bmux_plugin_sdk::plugin!(
    ConnectionsInstance,
    create = |_| Ok(ConnectionsInstance::new())
);

#[cfg(test)]
mod canonical_metadata_tests {
    #[test]
    fn embedded_manifest_matches_definition_metadata() {
        super::plugin_definition()
            .validate()
            .expect("canonical embedded identity must validate");
    }
}
