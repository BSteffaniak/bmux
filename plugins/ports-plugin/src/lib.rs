#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Apps in panes, reached by name instead of port.
//!
//! Start a dev server in a pane and it is `http://<dir>.localhost:1355/`:
//! when a command starts or ends in a pane, the plugin looks for listening
//! ports in that pane's process tree ([`scan`]), names each after what it
//! serves, and serves a
//! gateway on loopback that routes by host name ([`gateway`]). `bmux ports
//! expose 3000 --name api` names a port by hand; `bmux ports list` lists them;
//! `bmux ports run --name api -- npm run dev` runs a command with a free
//! port in `PORT`, reachable as `api` while it runs.
//!
//! Paired devices reach the same apps through the connections plugin: this
//! plugin provides its `forward-targets` contract, answering a target name
//! with the app's address when the device's role is covered by the app's
//! sharing (full-role devices by default). The bytes never pass through
//! this plugin, so it runs as well bundled as from a dynamic library.
//!
//! Settings (`[plugins.settings."bmux.ports"]`):
//!
//! ```toml
//! [gateway]
//! enabled = true        # serve the local gateway
//! port = 1355           # its port on 127.0.0.1 and ::1
//! https = true          # serve HTTPS on the same port, from a local CA
//! prefer_https = false  # show https URLs (once `bmux ports trust` ran)
//! ```
//!
//! ```toml
//! [lan]
//! enabled = false       # serve apps shared with `network` to other machines
//! ```
//!
//! With the network served, an app exposed with `--sharing network` is
//! `http://<app>-<host>.local:<port>/` for devices on the same network (see
//! [`lan`]).
//!
//! HTTPS certificates come from a CA kept in `<state_dir>/ports/ca` (see
//! [`bmux_ports_tls`]); `bmux ports trust` makes this machine's browsers
//! trust it.
//!
//! Names given with `expose` last until `unexpose`, across server restarts
//! (see [`bmux_ports_model::exposed`]).

/// Plugin declaration generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::plugin_manifest! {
        package: {
            schema: ::bmux_ports_plugin_api::export_schema,
            crate_path: ::bmux_ports_plugin_api,
        },
        imports: {
            connections: {
                schema: ::bmux_connections_plugin_api::export_schema,
                crate_path: ::bmux_connections_plugin_api,
            },
            pane: {
                schema: ::bmux_pane_runtime_plugin_api::export_schema,
                crate_path: ::bmux_pane_runtime_plugin_api,
            },
            contexts: {
                schema: ::bmux_contexts_plugin_api::export_schema,
                crate_path: ::bmux_contexts_plugin_api,
            },
            workspaces: {
                schema: ::bmux_workspaces_plugin_api::export_schema,
                crate_path: ::bmux_workspaces_plugin_api,
            },
        },
    }
}

mod apps;
mod cli;
mod forward;
mod gateway;
mod lan;
mod registry;
mod scan;
mod shares;
mod trust;
mod workspaces;

use bmux_connections_plugin_api::forward_targets::{
    DeviceRole as WireRole, ForwardDevice, ForwardRefusal, ForwardTarget,
};
use bmux_plugin_sdk::ComponentRole;
use bmux_plugin_sdk::author::{self, Activation, Call, Declarations, Plugin};
use bmux_plugin_sdk::prelude::*;
use bmux_plugin_sdk::rt::io::HostIo;
use bmux_ports_model::exposed::Store;
use bmux_ports_model::{AppName, DeviceRole, Endpoint, Label, Origin, Sharing, Transport};
use declaration::provides::{
    forward_targets, ports_commands, ports_state, share_moves, share_targets,
};
use declaration::requires::{
    forward_tunnels, pane_runtime_events, pane_runtime_state, pane_runtime_terminal_events,
};
use registry::Registry;
use serde::Deserialize;
use std::net::SocketAddr;
use std::sync::{Arc, RwLock};

use bmux_ports_plugin_api::ports_types;

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Settings {
    gateway: GatewaySettings,
    lan: LanSettings,
    share: ShareSettings,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ShareSettings {
    /// The relay public links go through: `<endpoint-key>@<host>:<port>`
    /// (and `?relay=<iroh relay URL>` to reach it through that relay),
    /// as `bmux-share-relay` prints it. bmux's public relay (links on
    /// bmux.io) unless set; `""` turns sharing off.
    relay: String,
}

impl Default for ShareSettings {
    fn default() -> Self {
        Self {
            relay: shares::PUBLIC_RELAY.to_owned(),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct LanSettings {
    /// Serve apps shared with the network to other machines, and announce
    /// their `.local` names.
    enabled: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct GatewaySettings {
    enabled: bool,
    port: u16,
    /// Serve HTTPS on the same port, with certificates from the runtime's
    /// local CA.
    https: bool,
    /// Show `https` app URLs (after `bmux ports trust`).
    prefer_https: bool,
}

impl Default for GatewaySettings {
    fn default() -> Self {
        Self {
            enabled: true,
            port: 1355,
            https: true,
            prefer_https: false,
        }
    }
}

impl Settings {
    fn load(value: Option<&bmux_toml::Value>) -> author::Result<Self> {
        let settings: Self = value.cloned().map_or_else(
            || Ok(Self::default()),
            |value| {
                bmux_toml::from_value(value).map_err(|error| {
                    author::Error::failed(format!("invalid bmux.ports settings: {error}"))
                })
            },
        )?;
        Ok(settings)
    }
}

/// The ports plugin: one registry of named apps, a scanner feeding it and a
/// gateway reading it.
#[derive(Default)]
pub struct PortsPlugin {
    registry: Arc<Registry>,
    gateway: Arc<gateway::Shared>,
    /// The gateway's port, when it was configured to run.
    gateway_port: RwLock<Option<u16>>,
    /// The server instance's scanner, for lookups on demand.
    scanner: RwLock<Option<Arc<scan::Scanner>>>,
    /// Where the server instance keeps names given with `expose`.
    store: RwLock<Option<Store>>,
    /// The server instance's `ports-apps` publisher, kept alive with it.
    apps: RwLock<Option<Arc<apps::Publisher>>>,
    /// The server instance's mDNS registrations, when the network is served.
    announcer: RwLock<Option<Arc<lan::Announcer>>>,
    /// The server instance's share grants.
    shares: RwLock<Option<Arc<shares::Keeper>>>,
}

impl PortsPlugin {
    /// Save the names given by hand, when this is the server's instance.
    fn save_exposed(&self) {
        let store = self
            .store
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(store) = store
            && let Err(error) = store.save(&self.registry.exposed())
        {
            switchy_log::warn!(error = %error, "ports.store.save_failed");
        }
    }

    /// Keep the share grants: republish them and withdraw each as it expires.
    fn start_shares(&self, cx: &Activation, settings: &Settings) -> author::Result<()> {
        let Ok(host) = cx.host() else {
            return Ok(());
        };
        let keeper = shares::Keeper::new(
            Arc::clone(&self.registry),
            bmux_ports_model::grants::Store::new(std::path::Path::new(
                &cx.lifecycle().native.connection.state_dir,
            )),
            Some(settings.share.relay.clone()).filter(|relay| !relay.is_empty()),
            host,
        );
        *self
            .shares
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::clone(&keeper));
        cx.spawn("ports-shares", keeper.run())
    }

    fn keeper(&self) -> Option<Arc<shares::Keeper>> {
        self.shares
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The gateway's HTTPS, from the CA in `state_dir`, when it is enabled
    /// and the CA is usable.
    fn https(settings: &GatewaySettings, state_dir: &str) -> Option<gateway::Https> {
        if !settings.https {
            return None;
        }
        let directory = bmux_ports_tls::authority_dir(std::path::Path::new(state_dir));
        let config = bmux_ports_tls::Authority::load_or_create(&directory)
            .and_then(|authority| Arc::new(authority).server_config())
            .map_err(|error| {
                switchy_log::warn!(error = %error, "ports.gateway.https_unavailable");
            })
            .ok()?;
        Some(gateway::Https {
            config,
            preferred: settings.prefer_https,
        })
    }

    /// The network router, with its names announced, when the network is
    /// served and this machine has a name.
    fn lan(&self, settings: &Settings) -> Option<lan::Lan> {
        if !settings.lan.enabled {
            return None;
        }
        let host = gateway::this_host()?;
        let announcer = lan::Announcer::new(
            Arc::clone(&self.registry),
            host.clone(),
            settings.gateway.port,
        );
        let weak = Arc::downgrade(&announcer);
        self.registry.on_change(Arc::new(move || {
            if let Some(announcer) = weak.upgrade() {
                announcer.update();
            }
        }));
        announcer.update();
        *self
            .announcer
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(announcer);
        Some(lan::Lan {
            registry: Arc::clone(&self.registry),
            host,
        })
    }

    /// An endpoint as the contract describes it.
    fn wire(&self, endpoint: &Endpoint) -> ports_types::Endpoint {
        let gateway = self.gateway.get();
        ports_types::Endpoint {
            name: endpoint.name.to_string(),
            address: endpoint.address.to_string(),
            protocol: match endpoint.protocol {
                bmux_ports_model::AppProtocol::Http => ports_types::AppProtocol::Http,
                bmux_ports_model::AppProtocol::Unknown => ports_types::AppProtocol::Unknown,
            },
            origin: match &endpoint.origin {
                Origin::Pane {
                    session,
                    pane,
                    command,
                    ..
                } => ports_types::Origin::Pane {
                    session_id: *session,
                    pane_id: *pane,
                    command_line: command.clone(),
                },
                Origin::Process { .. } | Origin::Exposed => ports_types::Origin::Exposed,
            },
            sharing: wire_sharing(endpoint.sharing),
            transport: match endpoint.transport {
                Transport::Tcp => ports_types::Transport::Tcp,
                Transport::Udp => ports_types::Transport::Udp,
            },
            url: gateway.url(&endpoint.name),
        }
    }
}

const fn wire_sharing(sharing: Sharing) -> ports_types::Sharing {
    match sharing {
        Sharing::Local => ports_types::Sharing::Local,
        Sharing::FullDevices => ports_types::Sharing::FullDevices,
        Sharing::AllDevices => ports_types::Sharing::AllDevices,
        Sharing::Network => ports_types::Sharing::Network,
    }
}

const fn model_sharing(sharing: ports_types::Sharing) -> Sharing {
    match sharing {
        ports_types::Sharing::Local => Sharing::Local,
        ports_types::Sharing::FullDevices => Sharing::FullDevices,
        ports_types::Sharing::AllDevices => Sharing::AllDevices,
        ports_types::Sharing::Network => Sharing::Network,
    }
}

impl Plugin for PortsPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn ports_state::v1::PortsState>()
            .provide::<dyn ports_commands::v1::PortsCommands>()
            .provide::<dyn forward_targets::v1::ForwardTargets>()
            .provide::<dyn share_targets::v1::ShareTargets>()
            .provide::<dyn share_moves::v1::ShareMoves>()
            .require::<declaration::requires::share_links::v1::Client>()
            .require::<pane_runtime_state::v1::Client>()
            .require::<forward_tunnels::v1::Client>()
            .require::<declaration::requires::saved_hosts_state::v1::Client>()
            .subscribe::<pane_runtime_terminal_events::v1::Client>()
            .subscribe::<pane_runtime_events::v1::Client>()
            .require::<declaration::requires::workspaces_state::v1::Client>()
            .require::<declaration::requires::contexts_state::v1::Client>()
            .subscribe::<declaration::requires::workspaces_events::v1::Client>()
            .commands::<dyn declaration::Commands>()
            .host_io(HostIo::TcpListen)
            .host_io(HostIo::TcpConnect)
            .host_io(HostIo::Udp)
            .host_io(HostIo::Process);
    }

    fn activate(&self, cx: &mut Activation) -> impl Future<Output = author::Result<()>> + Send {
        let started = (|| {
            // Only the server's instance scans and serves; an instance made
            // to run a CLI command only runs it.
            let scope = &cx.lifecycle().scope;
            if scope.role != ComponentRole::Backend || scope.cli_command.is_some() {
                return Ok(());
            }
            let settings = Settings::load(cx.settings())?;
            let store = Store::new(std::path::Path::new(
                &cx.lifecycle().native.connection.state_dir,
            ));
            let (entries, problems) = store.load();
            for problem in problems {
                switchy_log::warn!(problem = %problem, "ports.store.skipped");
            }
            for entry in entries {
                if self
                    .registry
                    .expose(&entry.name, entry.address, entry.sharing, entry.transport)
                    .is_err()
                {
                    switchy_log::warn!(name = %entry.name, "ports.store.duplicate_entry");
                }
            }
            *self
                .store
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(store);
            self.start_shares(cx, &settings)?;
            let scanner = Arc::new(scan::Scanner::new(
                cx.service::<pane_runtime_state::v1::Client>()?,
                cx.host().ok(),
                Arc::clone(&self.registry),
            ));
            *self
                .scanner
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::clone(&scanner));
            cx.spawn(
                "ports-scan",
                scan::run(
                    Arc::clone(&scanner),
                    cx.events::<pane_runtime_terminal_events::v1::Client>()?,
                    cx.events::<pane_runtime_events::v1::Client>()?,
                    cx.events::<declaration::requires::workspaces_events::v1::Client>()
                        .ok(),
                ),
            )?;
            // Views show pane apps when the host has an event bus for them.
            match cx.host().and_then(|host| {
                apps::Publisher::start(host, &self.registry, Arc::clone(&self.gateway))
                    .map_err(|error| author::Error::failed(error.to_string()))
            }) {
                Ok(publisher) => {
                    *self
                        .apps
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(publisher);
                }
                Err(error) => switchy_log::debug!(error = %error, "ports.apps.unpublished"),
            }
            if settings.gateway.enabled {
                *self
                    .gateway_port
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Some(settings.gateway.port);
                let router = gateway::Local {
                    registry: Arc::clone(&self.registry),
                    scanner,
                    tunnels: cx.service::<forward_tunnels::v1::Client>()?,
                    this_host: gateway::this_host(),
                };
                let https = Self::https(
                    &settings.gateway,
                    &cx.lifecycle().native.connection.state_dir,
                );
                let lan = self.lan(&settings);
                cx.spawn(
                    "ports-gateway",
                    gateway::run(
                        settings.gateway.port,
                        router,
                        Arc::clone(&self.gateway),
                        https,
                        lan,
                    ),
                )?;
            }
            Ok(())
        })();
        std::future::ready(started)
    }
}

impl ports_state::v1::PortsState for PortsPlugin {
    async fn list_endpoints(&self, _cx: &Call) -> author::Result<Vec<ports_types::Endpoint>> {
        // A listing answers from fresh lookups, not the last event's.
        let scanner = self
            .scanner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(scanner) = scanner {
            scanner.refresh().await;
        }
        Ok(self
            .registry
            .endpoints()
            .iter()
            .map(|endpoint| self.wire(endpoint))
            .collect())
    }

    async fn list_shares(&self, cx: &Call) -> author::Result<Vec<ports_types::Share>> {
        // Links are bearer secrets: none for other devices, whatever their
        // role (`share-links` names them to those who may manage shares).
        let remote = remote_caller(cx).await;
        Ok(self
            .shares_with_links()
            .into_iter()
            .map(|mut share| {
                if remote {
                    share.url = None;
                }
                share
            })
            .collect())
    }

    fn gateway(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<ports_types::GatewayStatus>> + Send {
        let status = self.gateway.get();
        let configured = self
            .gateway_port
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some();
        std::future::ready(Ok(ports_types::GatewayStatus {
            address: status.address.map(|address| address.to_string()),
            error: status.error.or_else(|| {
                (!configured)
                    .then(|| "the gateway is disabled in the bmux.ports settings".to_owned())
            }),
        }))
    }
}

impl ports_commands::v1::PortsCommands for PortsPlugin {
    fn expose(
        &self,
        _cx: &Call,
        port: u16,
        name: String,
        sharing: Option<ports_types::Sharing>,
        transport: Option<ports_types::Transport>,
    ) -> impl Future<Output = author::Result<Result<ports_types::Endpoint, ports_types::PortsError>>>
    + Send {
        let result = (|| {
            let name = Label::new(&name).map_err(|error| ports_types::PortsError::InvalidName {
                reason: error.to_string(),
            })?;
            if port == 0 {
                return Err(ports_types::PortsError::InvalidName {
                    reason: "port 0 is not a port an app listens on".to_owned(),
                });
            }
            let sharing = sharing.map_or_else(Sharing::default, model_sharing);
            let transport = match transport {
                Some(ports_types::Transport::Udp) => Transport::Udp,
                Some(ports_types::Transport::Tcp) | None => Transport::Tcp,
            };
            let endpoint = self
                .registry
                .expose(
                    &name,
                    SocketAddr::from(([127, 0, 0, 1], port)),
                    sharing,
                    transport,
                )
                .map_err(|_| ports_types::PortsError::NameTaken {
                    name: name.to_string(),
                })?;
            self.save_exposed();
            Ok(self.wire(&endpoint))
        })();
        std::future::ready(Ok(result))
    }

    fn unexpose(
        &self,
        _cx: &Call,
        name: String,
    ) -> impl Future<Output = author::Result<Result<(), ports_types::PortsError>>> + Send {
        let result = Label::new(&name)
            .ok()
            .and_then(|label| self.registry.unexpose(&label).ok())
            .ok_or(ports_types::PortsError::NotFound { name });
        if result.is_ok() {
            self.save_exposed();
        }
        std::future::ready(Ok(result))
    }

    async fn share(
        &self,
        _cx: &Call,
        app: String,
        expiry: Option<ports_types::ShareExpiry>,
    ) -> author::Result<Result<ports_types::Share, ports_types::ShareError>> {
        let Ok(app) = app.parse::<AppName>() else {
            return Ok(Err(ports_types::ShareError::NoSuchApp { name: app }));
        };
        let Some(keeper) = self.keeper() else {
            return Ok(Err(ports_types::ShareError::Relay {
                reason: "shares run in the server".to_owned(),
            }));
        };
        Ok(keeper.share(&app, expiry).await)
    }

    fn share_links(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<Vec<ports_types::Share>>> + Send {
        std::future::ready(Ok(self.shares_with_links()))
    }

    async fn unshare(
        &self,
        _cx: &Call,
        app: String,
    ) -> author::Result<Result<(), ports_types::ShareError>> {
        let (Ok(name), Some(keeper)) = (app.parse::<AppName>(), self.keeper()) else {
            return Ok(Err(ports_types::ShareError::NotShared { name: app }));
        };
        Ok(keeper.unshare(&name).await)
    }
}

impl PortsPlugin {
    /// Every live share, with its link.
    fn shares_with_links(&self) -> Vec<ports_types::Share> {
        self.keeper()
            .map(|keeper| keeper.list().iter().map(shares::wire).collect())
            .unwrap_or_default()
    }
}

/// Whether the call came from another device (a stream the host admitted
/// for a paired device), not from this machine.
async fn remote_caller(cx: &Call) -> bool {
    let request = bmux_plugin_sdk::HostServiceOwnedRequest::new(
        bmux_plugin_sdk::CORE_INVOCATION_CAPABILITY,
        bmux_plugin_sdk::ServiceKind::Query,
        bmux_plugin_sdk::CORE_INVOCATION_INTERFACE_V1,
        bmux_plugin_sdk::CORE_INVOCATION_STREAM_ORIGIN_OPERATION_V1,
        Vec::new(),
    );
    let Some(host) = cx.host() else {
        return false;
    };
    let origin = host
        .call_service_async(request)
        .await
        .ok()
        .and_then(|payload| {
            bmux_plugin_sdk::decode_service_message::<bmux_ipc::StreamProvenance>(&payload).ok()
        });
    !matches!(
        origin,
        Some(bmux_ipc::StreamProvenance::Local | bmux_ipc::StreamProvenance::HostInternal) | None
    )
}

impl share_targets::v1::ShareTargets for PortsPlugin {
    fn resolve(
        &self,
        _cx: &Call,
        slug: String,
    ) -> impl Future<
        Output = author::Result<
            Result<bmux_connections_plugin_api::share_targets::ShareTarget, ForwardRefusal>,
        >,
    > + Send {
        let answer = self
            .keeper()
            .map_or(Err(ForwardRefusal::NotFound), |keeper| {
                keeper.resolve(&slug)
            });
        std::future::ready(Ok(answer))
    }
}

impl share_moves::v1::ShareMoves for PortsPlugin {
    fn moved(
        &self,
        _cx: &Call,
        _relay: String,
        old_slug: String,
        slug: String,
        url: String,
    ) -> impl Future<Output = author::Result<()>> + Send {
        if let Some(keeper) = self.keeper() {
            keeper.moved(&old_slug, slug, url);
        }
        std::future::ready(Ok(()))
    }
}

impl forward_targets::v1::ForwardTargets for PortsPlugin {
    fn resolve(
        &self,
        _cx: &Call,
        device: ForwardDevice,
        target: String,
    ) -> impl Future<Output = author::Result<Result<ForwardTarget, ForwardRefusal>>> + Send {
        let answer = resolve(&self.registry, &device, &target);
        std::future::ready(Ok(answer))
    }
}

/// What forward target `target` means for `device`: the app's address on
/// this machine when the app's sharing covers the device's role.
fn resolve(
    registry: &Registry,
    device: &ForwardDevice,
    target: &str,
) -> Result<ForwardTarget, ForwardRefusal> {
    let role = match device.role {
        WireRole::Full => DeviceRole::Full,
        WireRole::ViewOnly => DeviceRole::ViewOnly,
    };
    let name: AppName = target.parse().map_err(|_| ForwardRefusal::NotFound)?;
    let endpoint = match registry.find(&name) {
        registry::Lookup::Found(endpoint) => endpoint,
        registry::Lookup::Missing => return Err(ForwardRefusal::NotFound),
        registry::Lookup::Ambiguous(names) => {
            let names: Vec<String> = names.iter().map(ToString::to_string).collect();
            return Err(ForwardRefusal::Unavailable {
                reason: format!(
                    "several workspaces have an app named {name}: {}",
                    names.join(", ")
                ),
            });
        }
    };
    if endpoint.sharing.admits(role) {
        let address = endpoint.connect_address().to_string();
        Ok(match endpoint.transport {
            Transport::Tcp => ForwardTarget::Tcp { address },
            Transport::Udp => ForwardTarget::Udp { address },
        })
    } else {
        Err(ForwardRefusal::Forbidden)
    }
}

impl declaration::Commands for PortsPlugin {
    async fn list(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        cli::list(cx, &context).await
    }

    async fn expose(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        cli::expose(cx, &context).await
    }

    async fn unexpose(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        cli::unexpose(cx, &context).await
    }

    async fn open(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        cli::open(cx, &context).await
    }

    async fn share(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        cli::share(cx, &context).await
    }

    async fn unshare(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        cli::unshare(cx, &context).await
    }

    async fn shares(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        cli::shares(cx, &context).await
    }

    async fn forward(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        forward::forward(cx, &context).await
    }

    fn trust(
        &self,
        _cx: &Call,
        context: NativeCommandContext,
    ) -> impl Future<Output = author::Result<i32>> + Send {
        std::future::ready(trust::trust(&context))
    }

    fn run(
        &self,
        _cx: &Call,
        context: NativeCommandContext,
    ) -> impl Future<Output = author::Result<i32>> + Send {
        std::future::ready(cli::run(&context))
    }
}

bmux_plugin_sdk::plugin!(PortsPlugin);

#[cfg(test)]
mod tests;
