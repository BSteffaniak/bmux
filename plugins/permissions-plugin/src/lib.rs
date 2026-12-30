#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

/// Plugin declaration generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::plugin_manifest! {
        package: {
            schema: ::bmux_permissions_plugin_api::export_schema,
            crate_path: ::bmux_permissions_plugin_api,
        },
        imports: {
            host: {
                schema: ::bmux_plugin_sdk::export_host_schema,
                crate_path: ::bmux_plugin_sdk::host_points,
            },
        },
    }
}

use bmux_permissions_plugin_api::permissions_commands::CommandAck;
use bmux_permissions_plugin_api::permissions_commands::client::{GrantRequest, RevokeRequest};
use bmux_permissions_plugin_api::permissions_state::PermissionEntry;
use bmux_permissions_plugin_api::remote_role_types::{RemoteRole, RemoteRoleAck};
use bmux_permissions_plugin_api::session_policy_commands::client::{
    GrantHotPathOverrideRequest, RevokeHotPathOverrideRequest,
};
use bmux_permissions_plugin_api::session_policy_state::client::{
    CheckRequest as SessionPolicyCheckRequest, ListHotPathOverridesRequest,
    ResolveHotPathDecisionRequest as CheckHotPathDecisionRequest,
};
use bmux_permissions_plugin_api::session_policy_state::{
    HotPathDecisionResponse, HotPathOverrideEntry, SessionPolicyCheckResponse,
};
use bmux_plugin::{HostRuntimeApi, ServiceCaller};
use bmux_plugin_sdk::author::{self, Activation, Call, Deactivation, Declarations, Plugin};
use bmux_plugin_sdk::host_points::extension_points::remote_access_v1 as remote_access;
use bmux_plugin_sdk::prelude::*;
use bmux_plugin_sdk::{StorageGetRequest, StorageSetRequest, TypedDispatchClient};
use declaration::provides::{
    peer_role_commands, permissions_commands, permissions_state, remote_rights,
    remote_role_commands, remote_role_state, session_policy_commands, session_policy_state,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use switchy_thread::sync::{Arc, Mutex, RwLock};
use switchy_uuid::Uuid;

// ── Domain helpers ───────────────────────────────────────────────────
//
// permissions-plugin is a non-foundational plugin; it consumes domain
// data (sessions, contexts, clients) through the generated typed clients
// of their plugin APIs. These local wrappers keep individual permission
// logic sites to a one-line call.

/// The host services a body calls through: onward typed calls (generated
/// clients) and the synchronous host primitives (storage, caller origin) it
/// runs on the blocking pool. `PluginHostServices` in production; tests
/// supply fakes.
trait Host: ServiceCaller + TypedDispatchClient + Clone + Send + Sync + 'static {}

impl<T: ServiceCaller + TypedDispatchClient + Clone + Send + Sync + 'static> Host for T {}

/// Run a synchronous host primitive on the blocking pool from an async body
/// (a provider body holds its invocation's callback entry while it awaits),
/// as the blocking body it replaces did.
async fn on_host<H: Host, T: Send + 'static>(
    host: &H,
    name: &str,
    work: impl FnOnce(&H) -> T + Send + 'static,
) -> Result<T, String> {
    let host = host.clone();
    author::blocking(name, move || work(&host))
        .await
        .map_err(|error| error.to_string())
}

/// Selector for context-id resolution by either uuid or name.
#[derive(Debug, Clone)]
enum ContextSelector {
    ById(Uuid),
    ByName(String),
}

/// Minimal session-summary view — only the fields the permissions
/// plugin examines, plus the legacy fields the test mock constructs.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SessionSummary {
    id: Uuid,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    client_count: usize,
}

/// Minimal context-summary view.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ContextSummary {
    id: Uuid,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    attributes: BTreeMap<String, String>,
}

/// Current-client view reduced to the fields permissions-plugin uses.
#[derive(Debug, Clone, Copy)]
struct CurrentClientSnapshot {
    selected_session_id: Option<Uuid>,
}

async fn list_sessions(host: &impl Host) -> Result<Vec<SessionSummary>, String> {
    bmux_sessions_plugin_api::sessions_state::v1::Client::remote(host.clone())
        .list_sessions()
        .await
        .map(|entries| {
            entries
                .into_iter()
                .map(|entry| SessionSummary {
                    id: entry.id,
                    name: entry.name,
                    client_count: entry.client_count as usize,
                })
                .collect()
        })
        .map_err(|err| err.to_string())
}

async fn list_contexts(host: &impl Host) -> Result<Vec<ContextSummary>, String> {
    bmux_contexts_plugin_api::contexts_state::v1::Client::remote(host.clone())
        .list_contexts()
        .await
        .map(|entries| {
            entries
                .into_iter()
                .map(|entry| ContextSummary {
                    id: entry.id,
                    name: entry.name,
                    attributes: entry.attributes,
                })
                .collect()
        })
        .map_err(|err| err.to_string())
}

async fn current_context_id(host: &impl Host) -> Result<Option<Uuid>, String> {
    bmux_contexts_plugin_api::contexts_state::v1::Client::remote(host.clone())
        .current_context()
        .await
        .map(|context| context.map(|entry| entry.id))
        .map_err(|err| err.to_string())
}

async fn current_client_snapshot(host: &impl Host) -> Result<CurrentClientSnapshot, String> {
    match bmux_clients_plugin_api::clients_state::v1::Client::remote(host.clone())
        .current_client()
        .await
    {
        Ok(Ok(summary)) => Ok(CurrentClientSnapshot {
            selected_session_id: summary.selected_session_id,
        }),
        Ok(Err(_)) => Err("no current client".to_string()),
        Err(err) => Err(err.to_string()),
    }
}

mod remote_roles;

#[derive(Default)]
pub struct PermissionsPlugin {
    remote: Arc<remote_roles::RemoteRoles>,
    policy: Arc<PolicyStore>,
}

impl Plugin for PermissionsPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn permissions_state::v1::PermissionsState>()
            .provide::<dyn permissions_commands::v1::PermissionsCommands>()
            .provide::<dyn remote_role_commands::v1::RemoteRoleCommands>()
            .provide::<dyn peer_role_commands::v1::PeerRoleCommands>()
            .provide::<dyn remote_role_state::v1::RemoteRoleState>()
            .provide::<dyn remote_rights::v1::RemoteRights>()
            .provide::<dyn session_policy_state::v1::SessionPolicyState>()
            .provide::<dyn session_policy_commands::v1::SessionPolicyCommands>()
            .commands::<dyn declaration::Commands>()
            // The host asks remote roles about every request on an admitted
            // stream, in either packaging mode.
            .extend::<remote_access::Point>();
    }

    /// Load persisted remote roles and session permissions (synchronous
    /// storage reads through the activation's context); the plugin then
    /// answers remote access and policy checks from memory.
    async fn activate(&self, cx: &mut Activation) -> author::Result<()> {
        let native = cx.native_with_capabilities();
        let remote = Arc::clone(&self.remote);
        let policy = Arc::clone(&self.policy);
        author::blocking("permissions-activate", move || {
            remote.activate(&native);
            policy.activate(&native);
        })
        .await
    }

    // `Plugin::deactivate` is async by signature; withdrawing the grants is
    // synchronous and awaits nothing.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn deactivate(&self, _cx: &mut Deactivation) -> author::Result<()> {
        self.remote.deactivate();
        self.policy.deactivate();
        Ok(())
    }
}

// The behavior is async by signature; the answer reads the live role map
// and never waits.
#[allow(clippy::unused_async_trait_impl)]
impl remote_access::Behavior for PermissionsPlugin {
    async fn authorize(
        &self,
        _cx: &Call,
        subject: Uuid,
        access: bmux_plugin_sdk::host_points::host_remote_access_types::RouteAccess,
    ) -> author::Result<bool> {
        Ok(self.remote.allows(
            subject,
            bmux_plugin::host_remote_access::route_access(access),
        ))
    }
}

// Provider bodies run on the invocation that admitted them, inside its
// callback entry; onward calls use the invocation's own host services.
// Failures keep their messages (the generic `provider_failed` code replaces
// the hand-picked codes, which no caller inspects).

impl permissions_state::v1::PermissionsState for PermissionsPlugin {
    async fn list_permissions(
        &self,
        cx: &Call,
        session: String,
    ) -> author::Result<Vec<PermissionEntry>> {
        let host = cx.require_host("list-permissions")?;
        list_entries(&self.policy, host, &session)
            .await
            .map_err(author::Error::failed)
    }
}

impl permissions_commands::v1::PermissionsCommands for PermissionsPlugin {
    async fn grant(
        &self,
        cx: &Call,
        session: String,
        client_id: String,
        role: String,
    ) -> author::Result<CommandAck> {
        let host = cx.require_host("grant")?;
        require_local_owner(host)
            .await
            .map_err(author::Error::failed)?;
        let mutation = grant_entry(
            &self.policy,
            host,
            GrantRequest {
                session,
                client_id,
                role,
            },
        )
        .await
        .map_err(author::Error::failed)?;
        apply_permission_cache_mutation(&self.policy, host, mutation)
            .await
            .map_err(author::Error::failed)?;
        Ok(CommandAck { ok: true })
    }

    async fn revoke(
        &self,
        cx: &Call,
        session: String,
        client_id: String,
    ) -> author::Result<CommandAck> {
        let host = cx.require_host("revoke")?;
        require_local_owner(host)
            .await
            .map_err(author::Error::failed)?;
        let mutation = revoke_entry(&self.policy, host, &RevokeRequest { session, client_id })
            .await
            .map_err(author::Error::failed)?;
        apply_permission_cache_mutation(&self.policy, host, mutation)
            .await
            .map_err(author::Error::failed)?;
        Ok(CommandAck { ok: true })
    }
}

impl PermissionsPlugin {
    /// Set (`Some`) or clear (`None`) a remote principal's role, for the
    /// host-local owner only. The durable write runs on the blocking pool.
    async fn change_remote_role(
        &self,
        cx: &Call,
        operation: &str,
        principal_id: Uuid,
        role: Option<RemoteRole>,
    ) -> author::Result<RemoteRoleAck> {
        let host = cx.require_host(operation)?;
        require_local_owner(host)
            .await
            .map_err(author::Error::failed)?;
        let remote = Arc::clone(&self.remote);
        on_host(host, "permissions-set-remote-role", move |host| {
            remote.set(host, principal_id, role)
        })
        .await
        .and_then(|result| result)
        .map_err(author::Error::failed)?;
        Ok(RemoteRoleAck { ok: true })
    }
}

impl remote_role_commands::v1::RemoteRoleCommands for PermissionsPlugin {
    async fn set_remote_role(
        &self,
        cx: &Call,
        principal_id: Uuid,
        role: RemoteRole,
    ) -> author::Result<RemoteRoleAck> {
        self.change_remote_role(cx, "set-remote-role", principal_id, Some(role))
            .await
    }

    async fn clear_remote_role(
        &self,
        cx: &Call,
        principal_id: Uuid,
    ) -> author::Result<RemoteRoleAck> {
        self.change_remote_role(cx, "clear-remote-role", principal_id, None)
            .await
    }
}

impl peer_role_commands::v1::PeerRoleCommands for PermissionsPlugin {
    async fn grant_peer_role(
        &self,
        cx: &Call,
        principal_id: Uuid,
    ) -> author::Result<RemoteRoleAck> {
        let host = cx.require_host("grant-peer-role")?;
        require_local_or_internal(host)
            .await
            .map_err(author::Error::failed)?;
        let remote = Arc::clone(&self.remote);
        on_host(host, "permissions-grant-peer-role", move |host| {
            remote.grant_peer(host, principal_id)
        })
        .await
        .and_then(|result| result)
        .map_err(author::Error::failed)?;
        Ok(RemoteRoleAck { ok: true })
    }

    async fn clear_peer_role(
        &self,
        cx: &Call,
        principal_id: Uuid,
    ) -> author::Result<RemoteRoleAck> {
        let host = cx.require_host("clear-peer-role")?;
        require_local_or_internal(host)
            .await
            .map_err(author::Error::failed)?;
        let remote = Arc::clone(&self.remote);
        on_host(host, "permissions-clear-peer-role", move |host| {
            remote.clear_peer(host, principal_id)
        })
        .await
        .and_then(|result| result)
        .map_err(author::Error::failed)?;
        Ok(RemoteRoleAck { ok: true })
    }
}

impl remote_role_state::v1::RemoteRoleState for PermissionsPlugin {
    async fn remote_role(
        &self,
        cx: &Call,
        principal_id: Uuid,
    ) -> author::Result<Option<RemoteRole>> {
        let host = cx.require_host("remote-role")?;
        require_local_owner(host)
            .await
            .map_err(author::Error::failed)?;
        Ok(self.remote.get(principal_id))
    }
}

impl remote_rights::v1::RemoteRights for PermissionsPlugin {
    async fn may_run_commands(&self, cx: &Call, principal_id: Uuid) -> author::Result<bool> {
        let host = cx.require_host("may-run-commands")?;
        require_local_or_internal(host)
            .await
            .map_err(author::Error::failed)?;
        Ok(self.remote.may_run_commands(principal_id))
    }
}

impl session_policy_state::v1::SessionPolicyState for PermissionsPlugin {
    // The parameters are the BPDL `check` operation's.
    #[allow(clippy::too_many_arguments)]
    async fn check(
        &self,
        cx: &Call,
        session_id: Uuid,
        context_id: Option<Uuid>,
        client_id: Uuid,
        principal_id: Uuid,
        action: String,
        plugin_id: Option<String>,
        capability: Option<String>,
        execution_class: Option<String>,
    ) -> author::Result<SessionPolicyCheckResponse> {
        let host = cx.require_host("check")?;
        let request = SessionPolicyCheckRequest {
            session_id,
            context_id,
            client_id,
            principal_id,
            action,
            plugin_id,
            capability,
            execution_class,
        };
        evaluate_authoritative_policy(
            &self.remote,
            &self.policy,
            host,
            cx.caller_client_id(),
            &request,
        )
        .await
        .map_err(author::Error::failed)
    }

    async fn list_hot_path_overrides(
        &self,
        cx: &Call,
        session: Option<String>,
        context: Option<String>,
    ) -> author::Result<Vec<HotPathOverrideEntry>> {
        let host = cx.require_host("list-hot-path-overrides")?;
        list_hot_path_overrides(
            &self.policy,
            host,
            ListHotPathOverridesRequest { session, context },
        )
        .await
        .map_err(author::Error::failed)
    }

    async fn resolve_hot_path_decision(
        &self,
        cx: &Call,
        plugin_id: String,
        capability: String,
        execution_class: String,
        session: Option<String>,
        context: Option<String>,
    ) -> author::Result<HotPathDecisionResponse> {
        let host = cx.require_host("resolve-hot-path-decision")?;
        inspect_hot_path_decision(
            &self.policy,
            host,
            &CheckHotPathDecisionRequest {
                plugin_id,
                capability,
                execution_class,
                session,
                context,
            },
        )
        .await
        .map_err(author::Error::failed)
    }
}

impl session_policy_commands::v1::SessionPolicyCommands for PermissionsPlugin {
    async fn grant_hot_path_override(
        &self,
        cx: &Call,
        plugin_id: String,
        capability: String,
        execution_class: String,
        scope: String,
        session: Option<String>,
        context: Option<String>,
    ) -> author::Result<bmux_permissions_plugin_api::session_policy_commands::CommandAck> {
        let host = cx.require_host("grant-hot-path-override")?;
        require_local_owner(host)
            .await
            .map_err(author::Error::failed)?;
        grant_hot_path_override(
            &self.policy,
            host,
            GrantHotPathOverrideRequest {
                plugin_id,
                capability,
                execution_class,
                scope,
                session,
                context,
            },
        )
        .await
        .map_err(author::Error::failed)?;
        Ok(bmux_permissions_plugin_api::session_policy_commands::CommandAck { ok: true })
    }

    async fn revoke_hot_path_override(
        &self,
        cx: &Call,
        plugin_id: String,
        capability: String,
        execution_class: String,
        scope: String,
        session: Option<String>,
        context: Option<String>,
    ) -> author::Result<bmux_permissions_plugin_api::session_policy_commands::CommandAck> {
        let host = cx.require_host("revoke-hot-path-override")?;
        require_local_owner(host)
            .await
            .map_err(author::Error::failed)?;
        revoke_hot_path_override(
            &self.policy,
            host,
            &RevokeHotPathOverrideRequest {
                plugin_id,
                capability,
                execution_class,
                scope,
                session,
                context,
            },
        )
        .await
        .map_err(author::Error::failed)?;
        Ok(bmux_permissions_plugin_api::session_policy_commands::CommandAck { ok: true })
    }
}

impl PermissionsPlugin {
    /// Run one hand-declared command (`plugin.toml`) through the host services
    /// of its invocation, sharing this instance's in-memory policy cache.
    async fn run_command(&self, cx: &Call, context: &NativeCommandContext) -> author::Result<i32> {
        let host = cx.require_host(&context.command)?;
        handle_command(&self.policy, host, context).await?;
        Ok(EXIT_OK)
    }
}

// The generated handler trait has one method per hand-declared command; each
// runs on this instance and does not rely on holding the command's callback
// entry.
impl declaration::Commands for PermissionsPlugin {
    async fn permissions(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        self.run_command(cx, &context).await
    }

    async fn hot_path_policy(
        &self,
        cx: &Call,
        context: NativeCommandContext,
    ) -> author::Result<i32> {
        self.run_command(cx, &context).await
    }

    async fn permissions_current(
        &self,
        cx: &Call,
        context: NativeCommandContext,
    ) -> author::Result<i32> {
        self.run_command(cx, &context).await
    }

    async fn grant(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        self.run_command(cx, &context).await
    }

    async fn revoke(&self, cx: &Call, context: NativeCommandContext) -> author::Result<i32> {
        self.run_command(cx, &context).await
    }

    async fn grant_hot_path_override(
        &self,
        cx: &Call,
        context: NativeCommandContext,
    ) -> author::Result<i32> {
        self.run_command(cx, &context).await
    }

    async fn revoke_hot_path_override(
        &self,
        cx: &Call,
        context: NativeCommandContext,
    ) -> author::Result<i32> {
        self.run_command(cx, &context).await
    }

    async fn list_hot_path_overrides(
        &self,
        cx: &Call,
        context: NativeCommandContext,
    ) -> author::Result<i32> {
        self.run_command(cx, &context).await
    }
}

#[allow(clippy::too_many_lines)]
async fn handle_command(
    policy: &Arc<PolicyStore>,
    host: &impl Host,
    context: &NativeCommandContext,
) -> Result<(), String> {
    if matches!(
        context.command.as_str(),
        "grant" | "revoke" | "grant-hot-path-override" | "revoke-hot-path-override"
    ) {
        require_local_owner(host).await?;
    }
    // Gate stdout writes on invocation source: attach keybindings run
    // inside a raw-mode TUI, where `println!` would corrupt pane
    // rendering. The `permissions-current` command (bound to shift+p
    // in the default runtime keymap) is the one that can reach this
    // function from a keybinding; the others are CLI-only but
    // following the same rule uniformly is simpler and avoids future
    // drift.
    let emit_to_stdout = context.invocation_source.is_cli();
    match context.command.as_str() {
        "permissions" => {
            let session = required_option_value(&context.arguments, "tab")?;
            let as_json = has_flag(&context.arguments, "json");
            let entries = list_entries(policy, host, &session).await?;
            if emit_to_stdout {
                if as_json {
                    let output =
                        serde_json::to_string_pretty(&serde_json::json!({ "entries": entries }))
                            .map_err(|error| error.to_string())?;
                    switchy_process::println!("{output}");
                } else if entries.is_empty() {
                    switchy_process::println!("no explicit permissions for tab {session}");
                } else {
                    for entry in entries {
                        switchy_process::println!("{}\t{}", entry.client_id, entry.role);
                    }
                }
            }
            Ok(())
        }
        "permissions-current" => {
            let session = resolve_current_session(host).await?;
            let as_json = has_flag(&context.arguments, "json");
            let entries = list_entries(policy, host, &session).await?;
            if emit_to_stdout {
                if as_json {
                    let output =
                        serde_json::to_string_pretty(&serde_json::json!({ "entries": entries }))
                            .map_err(|error| error.to_string())?;
                    switchy_process::println!("{output}");
                } else if entries.is_empty() {
                    switchy_process::println!("no explicit permissions for tab {session}");
                } else {
                    for entry in entries {
                        switchy_process::println!("{}\t{}", entry.client_id, entry.role);
                    }
                }
            }
            Ok(())
        }
        "grant" => {
            let request = GrantRequest {
                session: required_option_value(&context.arguments, "tab")?,
                client_id: required_option_value(&context.arguments, "client")?,
                role: required_option_value(&context.arguments, "role")?,
            };
            let mutation = grant_entry(policy, host, request).await?;
            apply_permission_cache_mutation(policy, host, mutation).await?;
            if emit_to_stdout {
                switchy_process::println!("granted permission");
            }
            Ok(())
        }
        "revoke" => {
            let request = RevokeRequest {
                session: required_option_value(&context.arguments, "tab")?,
                client_id: required_option_value(&context.arguments, "client")?,
            };
            let mutation = revoke_entry(policy, host, &request).await?;
            apply_permission_cache_mutation(policy, host, mutation).await?;
            if emit_to_stdout {
                switchy_process::println!("revoked permission");
            }
            Ok(())
        }
        "grant-hot-path-override" => {
            let request = GrantHotPathOverrideRequest {
                plugin_id: required_option_value(&context.arguments, "plugin")?,
                capability: required_option_value(&context.arguments, "capability")?,
                execution_class: required_option_value(&context.arguments, "execution-class")?,
                scope: command_scope(&context.arguments)?,
                session: option_value(&context.arguments, "tab"),
                context: None,
            };
            grant_hot_path_override(policy, host, request).await?;
            if emit_to_stdout {
                switchy_process::println!("granted hot-path override");
            }
            Ok(())
        }
        "revoke-hot-path-override" => {
            let request = RevokeHotPathOverrideRequest {
                plugin_id: required_option_value(&context.arguments, "plugin")?,
                capability: required_option_value(&context.arguments, "capability")?,
                execution_class: required_option_value(&context.arguments, "execution-class")?,
                scope: command_scope(&context.arguments)?,
                session: option_value(&context.arguments, "tab"),
                context: None,
            };
            revoke_hot_path_override(policy, host, &request).await?;
            if emit_to_stdout {
                switchy_process::println!("revoked hot-path override");
            }
            Ok(())
        }
        "list-hot-path-overrides" => {
            let request = ListHotPathOverridesRequest {
                session: option_value(&context.arguments, "tab"),
                context: None,
            };
            let response = list_hot_path_overrides(policy, host, request).await?;
            if emit_to_stdout {
                if has_flag(&context.arguments, "json") {
                    let output = serde_json::to_string_pretty(&response)
                        .map_err(|error| error.to_string())?;
                    switchy_process::println!("{output}");
                } else if response.is_empty() {
                    switchy_process::println!("no hot-path overrides configured");
                } else {
                    for entry in response {
                        switchy_process::println!(
                            "{}\t{}\t{}\t{}\t{}\t{}",
                            entry.plugin_id,
                            entry.capability,
                            entry.execution_class,
                            entry.scope,
                            entry
                                .session_id
                                .map_or_else(|| "-".to_string(), |id| id.to_string()),
                            entry
                                .context_id
                                .map_or_else(|| "-".to_string(), |id| id.to_string())
                        );
                    }
                }
            }
            Ok(())
        }
        "hot-path-policy" => {
            let request = CheckHotPathDecisionRequest {
                plugin_id: required_option_value(&context.arguments, "plugin")?,
                capability: required_option_value(&context.arguments, "capability")?,
                execution_class: required_option_value(&context.arguments, "execution-class")?,
                session: option_value(&context.arguments, "tab"),
                context: None,
            };
            let as_json = has_flag(&context.arguments, "json");
            let requested_watch = has_flag(&context.arguments, "watch");
            let compact = has_flag(&context.arguments, "compact");
            if as_json && compact {
                return Err("--json and --compact cannot be used together".to_string());
            }
            let iterations_arg = option_value(&context.arguments, "iterations");
            let watch = requested_watch || (compact && iterations_arg.is_none());
            let interval_ms = option_value(&context.arguments, "interval-ms")
                .as_deref()
                .map(parse_interval_ms)
                .transpose()?
                .unwrap_or(1000);
            let iterations = iterations_arg
                .as_deref()
                .map(parse_iterations)
                .transpose()?
                .unwrap_or_else(|| usize::from(!watch));

            // `hot-path-policy` is CLI-only (no default keybinding).
            // Still guard to be safe if that changes in future — the
            // watch loop writes to stdout repeatedly.
            if emit_to_stdout {
                watch_hot_path_policy_decision(
                    policy,
                    host,
                    &request,
                    as_json,
                    compact,
                    watch,
                    interval_ms,
                    iterations,
                )
                .await?;
            }
            Ok(())
        }
        _ => Err(format!("unsupported command '{}'", context.command)),
    }
}

async fn resolve_current_session(host: &impl Host) -> Result<String, String> {
    let current_client = current_client_snapshot(host).await?;
    let sessions = list_sessions(host).await?;
    let preferred = current_client.selected_session_id.and_then(|selected_id| {
        sessions
            .iter()
            .find(|session| session.id == selected_id)
            .cloned()
    });
    let session = preferred
        .or_else(|| sessions.into_iter().next())
        .ok_or_else(|| "no active session available".to_string())?;
    Ok(session.name.unwrap_or_else(|| session.id.to_string()))
}

// Host-bound origin comes from the invocation itself, never from a domain
// service: asking the clients plugin here re-entered it during selection.
async fn caller_provenance(host: &impl Host) -> Result<bmux_plugin::StreamOrigin, String> {
    on_host(host, "permissions-caller-origin", |host| {
        host.current_stream_origin()
    })
    .await?
    .map_err(|error| format!("trusted provenance unavailable: {error}"))
}

/// The local owner or this host's own plugins; never a remote stream.
async fn require_local_or_internal(host: &impl Host) -> Result<(), String> {
    if matches!(
        caller_provenance(host).await?,
        bmux_plugin::StreamOrigin::Local | bmux_plugin::StreamOrigin::HostInternal
    ) {
        Ok(())
    } else {
        Err("this needs the local owner or a host plugin".into())
    }
}

async fn require_local_owner(host: &impl Host) -> Result<(), String> {
    if matches!(
        caller_provenance(host).await?,
        bmux_plugin::StreamOrigin::Local
    ) {
        Ok(())
    } else {
        Err("administration requires positively recorded host-local authority".into())
    }
}

async fn evaluate_authoritative_policy(
    remote: &remote_roles::RemoteRoles,
    policy: &Arc<PolicyStore>,
    host: &impl Host,
    caller_client_id: Option<Uuid>,
    request: &SessionPolicyCheckRequest,
) -> Result<SessionPolicyCheckResponse, String> {
    use bmux_plugin::StreamOrigin as StreamProvenance;
    match caller_provenance(host).await? {
        StreamProvenance::Local => {
            let mut request = request.clone();
            request.client_id = caller_client_id.ok_or("host-local caller identity unavailable")?;
            evaluate_policy(policy, host, &request).await
        }
        // A remote principal acts with its role; wire client/principal
        // claims never choose the subject.
        StreamProvenance::Admitted { subject_id, .. } => {
            remote.policy_role(subject_id).map_or_else(
                || Err("remote principal has no role".to_owned()),
                |role| Ok(evaluate_remote_role_action(role, &request.action)),
            )
        }
        StreamProvenance::Invalid | StreamProvenance::HostInternal => {
            Err("trusted caller provenance unavailable or revoked".into())
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StoredPermissions {
    by_session_id: BTreeMap<Uuid, Vec<PermissionEntry>>,
    hot_path_overrides: Vec<HotPathOverrideEntry>,
}

impl StoredPermissions {
    const fn with_default() -> Self {
        Self {
            by_session_id: BTreeMap::new(),
            hot_path_overrides: Vec::new(),
        }
    }
}

/// In-memory cache of `permissions-v1` storage owned by one plugin instance.
///
/// Preloaded on activation (or lazily populated on first access) so hot-path
/// policy checks evaluate synchronously in memory with zero disk reads and zero
/// blocking-pool hops. Mutations serialize on `mutation`, persist durably to
/// `permissions-v1` first, and update `cached` atomically before returning.
#[derive(Default)]
struct PolicyStore {
    cached: RwLock<Option<Arc<StoredPermissions>>>,
    mutation: Mutex<()>,
}

impl PolicyStore {
    fn storage_key() -> bmux_plugin_sdk::StorageKey {
        bmux_plugin_sdk::storage_key!("permissions-v1")
    }

    fn read_from_storage(
        caller: &(impl HostRuntimeApi + ?Sized),
    ) -> Result<StoredPermissions, String> {
        let response = caller
            .storage_get(&StorageGetRequest::new(Self::storage_key()))
            .map_err(|error| error.to_string())?;
        response.value.map_or_else(
            || Ok(StoredPermissions::with_default()),
            |value| decode_service_message(&value).map_err(|error| error.to_string()),
        )
    }

    fn write_to_storage(
        caller: &(impl HostRuntimeApi + ?Sized),
        state: &StoredPermissions,
    ) -> Result<(), String> {
        let value = encode_service_message(state).map_err(|error| error.to_string())?;
        caller
            .storage_set(&StorageSetRequest::new(Self::storage_key(), value))
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    fn cached_snapshot(&self) -> Option<Arc<StoredPermissions>> {
        self.cached.read().ok().and_then(|slot| slot.clone())
    }

    fn activate(&self, caller: &(impl HostRuntimeApi + ?Sized)) {
        let Ok(_guard) = self.mutation.lock() else {
            return;
        };
        match Self::read_from_storage(caller) {
            Ok(loaded) => {
                if let Ok(mut slot) = self.cached.write() {
                    *slot = Some(Arc::new(loaded));
                }
            }
            Err(error) => {
                if let Ok(mut slot) = self.cached.write() {
                    *slot = None;
                }
                switchy_log::warn!("session permissions unavailable on activation: {error}");
            }
        }
    }

    fn deactivate(&self) {
        if let Ok(mut slot) = self.cached.write() {
            *slot = None;
        }
    }

    async fn load(self: &Arc<Self>, host: &impl Host) -> Result<Arc<StoredPermissions>, String> {
        if let Some(state) = self.cached_snapshot() {
            return Ok(state);
        }
        let store = Arc::clone(self);
        on_host(host, "permissions-storage-get", move |host| {
            let _guard = store
                .mutation
                .lock()
                .map_err(|_| "permissions cache lock poisoned".to_string())?;
            if let Some(state) = store.cached_snapshot() {
                return Ok(state);
            }
            let loaded = Arc::new(Self::read_from_storage(host)?);
            *store
                .cached
                .write()
                .map_err(|_| "permissions cache lock poisoned".to_string())? =
                Some(Arc::clone(&loaded));
            Ok(loaded)
        })
        .await?
    }

    async fn mutate<R: Send + 'static>(
        self: &Arc<Self>,
        host: &impl Host,
        mutate: impl FnOnce(&mut StoredPermissions) -> R + Send + 'static,
    ) -> Result<(StoredPermissions, R), String> {
        let store = Arc::clone(self);
        on_host(host, "permissions-storage-set", move |host| {
            let _guard = store
                .mutation
                .lock()
                .map_err(|_| "permissions cache lock poisoned".to_string())?;
            let current = match store.cached_snapshot() {
                Some(state) => (*state).clone(),
                None => Self::read_from_storage(host)?,
            };
            let rollback = current.clone();
            let mut next = current;
            let output = mutate(&mut next);
            Self::write_to_storage(host, &next)?;
            *store
                .cached
                .write()
                .map_err(|_| "permissions cache lock poisoned".to_string())? = Some(Arc::new(next));
            Ok((rollback, output))
        })
        .await?
    }

    async fn restore(
        self: &Arc<Self>,
        host: &impl Host,
        state: StoredPermissions,
    ) -> Result<(), String> {
        let store = Arc::clone(self);
        on_host(host, "permissions-storage-set", move |host| {
            let _guard = store
                .mutation
                .lock()
                .map_err(|_| "permissions cache lock poisoned".to_string())?;
            Self::write_to_storage(host, &state)?;
            *store
                .cached
                .write()
                .map_err(|_| "permissions cache lock poisoned".to_string())? =
                Some(Arc::new(state));
            Ok(())
        })
        .await?
    }
}

async fn list_entries(
    policy: &Arc<PolicyStore>,
    host: &impl Host,
    session: &str,
) -> Result<Vec<PermissionEntry>, String> {
    let session_id = resolve_session_id(host, session).await?;
    let state = policy.load(host).await?;
    Ok(state
        .by_session_id
        .get(&session_id)
        .cloned()
        .unwrap_or_default())
}

#[derive(Debug, Clone, Copy)]
struct PermissionCacheUpdate {
    session_id: Uuid,
    client_id: Uuid,
    allowed: bool,
}

#[derive(Debug, Clone)]
struct PermissionMutation {
    cache_update: PermissionCacheUpdate,
    rollback_state: StoredPermissions,
}

fn parse_client_id(client_id: &str) -> Result<Uuid, String> {
    Uuid::parse_str(client_id).map_err(|_| "client-id must be a UUID".to_string())
}

async fn grant_entry(
    policy: &Arc<PolicyStore>,
    host: &impl Host,
    request: GrantRequest,
) -> Result<PermissionMutation, String> {
    validate_role(&request.role)?;
    let session_id = resolve_session_id(host, &request.session).await?;
    let client_id = parse_client_id(&request.client_id)?;
    let normalized_client_id = client_id.to_string();
    let allowed = evaluate_role_action(&request.role, "pane.direct_input").allowed;
    let role = request.role;
    let (rollback_state, ()) = policy
        .mutate(host, move |state| {
            let entries = state.by_session_id.entry(session_id).or_default();
            if let Some(entry) = entries
                .iter_mut()
                .find(|entry| entry.client_id == normalized_client_id)
            {
                entry.role = role;
            } else {
                entries.push(PermissionEntry {
                    client_id: normalized_client_id,
                    role,
                });
            }
        })
        .await?;
    Ok(PermissionMutation {
        cache_update: PermissionCacheUpdate {
            session_id,
            client_id,
            allowed,
        },
        rollback_state,
    })
}

async fn revoke_entry(
    policy: &Arc<PolicyStore>,
    host: &impl Host,
    request: &RevokeRequest,
) -> Result<PermissionMutation, String> {
    let session_id = resolve_session_id(host, &request.session).await?;
    let client_id = parse_client_id(&request.client_id)?;
    let normalized_client_id = client_id.to_string();
    let (rollback_state, ()) = policy
        .mutate(host, move |state| {
            if let Some(entries) = state.by_session_id.get_mut(&session_id) {
                entries.retain(|entry| entry.client_id != normalized_client_id);
            }
            // Explicit tombstone: removing the entry would restore the local default.
            state
                .by_session_id
                .entry(session_id)
                .or_default()
                .push(PermissionEntry {
                    client_id: normalized_client_id,
                    role: "revoked".into(),
                });
        })
        .await?;
    Ok(PermissionMutation {
        cache_update: PermissionCacheUpdate {
            session_id,
            client_id,
            allowed: false,
        },
        rollback_state,
    })
}

fn evaluate_policy_from_state(
    state: &StoredPermissions,
    request: &SessionPolicyCheckRequest,
) -> SessionPolicyCheckResponse {
    state
        .by_session_id
        .get(&request.session_id)
        .and_then(|entries| {
            let client_key = request.client_id.to_string();
            entries.iter().find(|entry| entry.client_id == client_key)
        })
        .map_or(
            SessionPolicyCheckResponse {
                allowed: true,
                reason: None,
            },
            |entry| evaluate_role_action(entry.role.as_str(), request.action.as_str()),
        )
}

async fn evaluate_policy(
    policy: &Arc<PolicyStore>,
    host: &impl Host,
    request: &SessionPolicyCheckRequest,
) -> Result<SessionPolicyCheckResponse, String> {
    if request.action == "hot_path_execution" {
        return evaluate_hot_path_execution_policy(policy, host, request).await;
    }

    let state = policy.load(host).await?;
    Ok(evaluate_policy_from_state(&state, request))
}

async fn evaluate_hot_path_execution_policy(
    policy: &Arc<PolicyStore>,
    host: &impl Host,
    request: &SessionPolicyCheckRequest,
) -> Result<SessionPolicyCheckResponse, String> {
    let Some(execution_class) = request.execution_class.as_deref() else {
        return Ok(SessionPolicyCheckResponse {
            allowed: false,
            reason: Some("missing execution_class for hot_path_execution".to_string()),
        });
    };
    if execution_class == "native_fast" {
        return Ok(SessionPolicyCheckResponse {
            allowed: true,
            reason: None,
        });
    }

    let Some(plugin_id) = request.plugin_id.as_deref() else {
        return Ok(SessionPolicyCheckResponse {
            allowed: false,
            reason: Some("missing plugin_id for hot_path_execution".to_string()),
        });
    };
    let Some(capability) = request.capability.as_deref() else {
        return Ok(SessionPolicyCheckResponse {
            allowed: false,
            reason: Some("missing capability for hot_path_execution".to_string()),
        });
    };

    let state = policy.load(host).await?;
    if hot_path_override_allows(
        &state.hot_path_overrides,
        plugin_id,
        capability,
        execution_class,
        request.session_id,
        request.context_id,
    ) {
        Ok(SessionPolicyCheckResponse {
            allowed: true,
            reason: None,
        })
    } else {
        Ok(SessionPolicyCheckResponse {
            allowed: false,
            reason: Some(format!(
                "hot-path execution denied for plugin '{plugin_id}' capability '{capability}' execution_class '{execution_class}'"
            )),
        })
    }
}

async fn list_hot_path_overrides(
    policy: &Arc<PolicyStore>,
    host: &impl Host,
    request: ListHotPathOverridesRequest,
) -> Result<Vec<HotPathOverrideEntry>, String> {
    let session_id = match request.session {
        Some(session) => Some(resolve_session_id(host, &session).await?),
        None => None,
    };
    let context_id = match request.context {
        Some(context) => Some(resolve_context_id(host, &context).await?),
        None => None,
    };

    let state = policy.load(host).await?;
    let entries = state
        .hot_path_overrides
        .iter()
        .filter(|entry| session_id.is_none_or(|id| entry.session_id == Some(id)))
        .filter(|entry| context_id.is_none_or(|id| entry.context_id == Some(id)))
        .cloned()
        .collect();
    Ok(entries)
}

async fn grant_hot_path_override(
    policy: &Arc<PolicyStore>,
    host: &impl Host,
    request: GrantHotPathOverrideRequest,
) -> Result<(), String> {
    validate_hot_path_override_fields(
        &request.plugin_id,
        &request.capability,
        &request.execution_class,
        &request.scope,
    )?;
    let (session_id, context_id) = resolve_override_scope(
        host,
        &request.scope,
        request.session.as_deref(),
        request.context.as_deref(),
    )
    .await?;
    let entry = HotPathOverrideEntry {
        plugin_id: request.plugin_id,
        capability: request.capability,
        execution_class: request.execution_class,
        scope: request.scope,
        session_id,
        context_id,
    };
    policy
        .mutate(host, move |state| {
            if !state
                .hot_path_overrides
                .iter()
                .any(|candidate| candidate == &entry)
            {
                state.hot_path_overrides.push(entry);
            }
        })
        .await?;
    Ok(())
}

async fn revoke_hot_path_override(
    policy: &Arc<PolicyStore>,
    host: &impl Host,
    request: &RevokeHotPathOverrideRequest,
) -> Result<(), String> {
    validate_hot_path_override_fields(
        &request.plugin_id,
        &request.capability,
        &request.execution_class,
        &request.scope,
    )?;
    let (session_id, context_id) = resolve_override_scope(
        host,
        &request.scope,
        request.session.as_deref(),
        request.context.as_deref(),
    )
    .await?;
    let plugin_id = request.plugin_id.clone();
    let capability = request.capability.clone();
    let execution_class = request.execution_class.clone();
    let scope = request.scope.clone();
    policy
        .mutate(host, move |state| {
            state.hot_path_overrides.retain(|entry| {
                !(entry.plugin_id == plugin_id
                    && entry.capability == capability
                    && entry.execution_class == execution_class
                    && entry.scope == scope
                    && entry.session_id == session_id
                    && entry.context_id == context_id)
            });
        })
        .await?;
    Ok(())
}

fn hot_path_override_allows(
    entries: &[HotPathOverrideEntry],
    plugin_id: &str,
    capability: &str,
    execution_class: &str,
    session_id: Uuid,
    context_id: Option<Uuid>,
) -> bool {
    matched_hot_path_override_scope(
        entries,
        plugin_id,
        capability,
        execution_class,
        session_id,
        context_id,
    )
    .is_some()
}

fn validate_hot_path_override_fields(
    plugin_id: &str,
    capability: &str,
    execution_class: &str,
    scope: &str,
) -> Result<(), String> {
    if plugin_id.trim().is_empty() {
        return Err("plugin_id must not be empty".to_string());
    }
    if capability.trim().is_empty() {
        return Err("capability must not be empty".to_string());
    }
    if !matches!(
        capability,
        "bmux.terminal.input_intercept" | "bmux.terminal.output_intercept"
    ) {
        return Err(format!(
            "invalid hot-path capability '{capability}'; expected bmux.terminal.input_intercept or bmux.terminal.output_intercept"
        ));
    }
    if !matches!(execution_class, "native_standard" | "interpreter") {
        return Err(format!(
            "invalid execution_class '{execution_class}'; expected native_standard or interpreter"
        ));
    }
    if !matches!(scope, "global" | "session" | "context" | "session_context") {
        return Err(format!(
            "invalid scope '{scope}'; expected global, session, context, or session_context"
        ));
    }
    Ok(())
}

async fn resolve_override_scope(
    host: &impl Host,
    scope: &str,
    session: Option<&str>,
    context: Option<&str>,
) -> Result<(Option<Uuid>, Option<Uuid>), String> {
    match scope {
        "global" => Ok((None, None)),
        "session" => {
            let session = session.ok_or_else(|| "--tab is required for scope=tab".to_string())?;
            Ok((Some(resolve_session_id(host, session).await?), None))
        }
        "context" => {
            let context =
                context.ok_or_else(|| "--context is required for scope=context".to_string())?;
            Ok((None, Some(resolve_context_id(host, context).await?)))
        }
        "session_context" => {
            let session = session
                .ok_or_else(|| "--session is required for scope=session_context".to_string())?;
            let context = context
                .ok_or_else(|| "--context is required for scope=session_context".to_string())?;
            Ok((
                Some(resolve_session_id(host, session).await?),
                Some(resolve_context_id(host, context).await?),
            ))
        }
        _ => Err(format!("unsupported scope '{scope}'")),
    }
}

async fn inspect_hot_path_decision(
    policy: &Arc<PolicyStore>,
    host: &impl Host,
    request: &CheckHotPathDecisionRequest,
) -> Result<HotPathDecisionResponse, String> {
    if request.plugin_id.trim().is_empty() {
        return Err("plugin_id must not be empty".to_string());
    }
    if request.capability.trim().is_empty() {
        return Err("capability must not be empty".to_string());
    }
    if !matches!(
        request.capability.as_str(),
        "bmux.terminal.input_intercept" | "bmux.terminal.output_intercept"
    ) {
        return Err(format!(
            "invalid hot-path capability '{}'; expected bmux.terminal.input_intercept or bmux.terminal.output_intercept",
            request.capability
        ));
    }
    if !matches!(
        request.execution_class.as_str(),
        "native_fast" | "native_standard" | "interpreter"
    ) {
        return Err(format!(
            "invalid execution_class '{}'; expected native_fast, native_standard, or interpreter",
            request.execution_class
        ));
    }

    let session_name = match request.session.as_deref() {
        Some(session) => session.to_string(),
        None => resolve_current_session(host).await?,
    };
    let session_id = resolve_session_id(host, &session_name).await?;
    let context_id = match request.context.as_deref() {
        Some(context) => Some(resolve_context_id(host, context).await?),
        None => current_context_id(host).await?,
    };

    let state = policy.load(host).await?;
    let matched_scope = matched_hot_path_override_scope(
        &state.hot_path_overrides,
        &request.plugin_id,
        &request.capability,
        &request.execution_class,
        session_id,
        context_id,
    );
    let allowed = request.execution_class == "native_fast" || matched_scope.is_some();
    let reason = if allowed {
        None
    } else {
        Some(format!(
            "no matching hot-path override for plugin '{}' capability '{}' execution_class '{}' in scope session={} context={}",
            request.plugin_id,
            request.capability,
            request.execution_class,
            session_id,
            context_id.map_or_else(|| "-".to_string(), |id| id.to_string())
        ))
    };

    Ok(HotPathDecisionResponse {
        allowed,
        reason,
        matched_scope,
        session_id: Some(session_id),
        context_id,
    })
}

#[allow(clippy::too_many_arguments)]
async fn watch_hot_path_policy_decision(
    policy: &Arc<PolicyStore>,
    host: &impl Host,
    request: &CheckHotPathDecisionRequest,
    as_json: bool,
    compact: bool,
    watch: bool,
    interval_ms: u64,
    iterations: usize,
) -> Result<(), String> {
    let mut printed = 0usize;
    let mut last: Option<HotPathDecisionResponse> = None;
    loop {
        let decision = inspect_hot_path_decision(policy, host, request).await?;
        if !watch || last.as_ref() != Some(&decision) {
            if as_json {
                let output =
                    serde_json::to_string_pretty(&decision).map_err(|error| error.to_string())?;
                switchy_process::println!("{output}");
            } else if compact {
                switchy_process::println!("{}", format_hot_path_decision_compact(&decision));
            } else {
                switchy_process::println!(
                    "allowed={} scope={} session={} context={} reason={}",
                    decision.allowed,
                    decision.matched_scope.as_deref().unwrap_or("none"),
                    decision
                        .session_id
                        .map_or_else(|| "-".to_string(), |id| id.to_string()),
                    decision
                        .context_id
                        .map_or_else(|| "-".to_string(), |id| id.to_string()),
                    decision.reason.as_deref().unwrap_or("-")
                );
            }
            printed = printed.saturating_add(1);
            last = Some(decision);
        }

        if !watch {
            break;
        }
        if iterations > 0 && printed >= iterations {
            break;
        }
        bmux_plugin_sdk::rt::time::sleep(std::time::Duration::from_millis(interval_ms)).await;
    }
    Ok(())
}

fn format_hot_path_decision_compact(decision: &HotPathDecisionResponse) -> String {
    let status = if decision.allowed { "allow" } else { "deny" };
    let scope = decision.matched_scope.as_deref().unwrap_or("none");
    let session = decision
        .session_id
        .map_or_else(|| "-".to_string(), |id| id.to_string());
    let context = decision
        .context_id
        .map_or_else(|| "-".to_string(), |id| id.to_string());
    if decision.allowed {
        format!("{status} scope={scope} session={session} context={context}")
    } else {
        format!(
            "{status} scope={scope} session={session} context={context} reason={}",
            decision.reason.as_deref().unwrap_or("-")
        )
    }
}

fn parse_interval_ms(value: &str) -> Result<u64, String> {
    let parsed = value
        .parse::<u64>()
        .map_err(|error| format!("invalid --interval-ms '{value}': {error}"))?;
    if parsed == 0 {
        Err("--interval-ms must be greater than 0".to_string())
    } else {
        Ok(parsed)
    }
}

fn parse_iterations(value: &str) -> Result<usize, String> {
    value
        .parse::<usize>()
        .map_err(|error| format!("invalid --iterations '{value}': {error}"))
}

fn matched_hot_path_override_scope(
    entries: &[HotPathOverrideEntry],
    plugin_id: &str,
    capability: &str,
    execution_class: &str,
    session_id: Uuid,
    context_id: Option<Uuid>,
) -> Option<String> {
    let mut best_rank = 0u8;
    let mut best_scope = None;
    for candidate in entries {
        if candidate.plugin_id != plugin_id
            || candidate.capability != capability
            || candidate.execution_class != execution_class
        {
            continue;
        }
        let (rank, scope_name) = match candidate.scope.as_str() {
            "session_context"
                if candidate.session_id == Some(session_id)
                    && candidate.context_id == context_id =>
            {
                (4, "session_context")
            }
            "context" if context_id.is_some() && candidate.context_id == context_id => {
                (3, "context")
            }
            "session" if candidate.session_id == Some(session_id) => (2, "session"),
            "global" => (1, "global"),
            _ => (0, ""),
        };
        if rank > best_rank {
            best_rank = rank;
            best_scope = Some(scope_name.to_string());
        }
    }
    best_scope
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PolicyActionKind {
    Admin,
    Mutation,
    Read,
    Unknown,
}

#[allow(clippy::match_same_arms)] // Role/action matrix intentionally lists each combination explicitly
/// A remote principal's role is runtime-wide and its routes are already
/// classed: whoever may attach (observe) may choose what its own connection
/// views. Selecting a session or context changes only the caller's view, so
/// a view-only device can attach; everything else follows the role.
fn evaluate_remote_role_action(role: &str, action: &str) -> SessionPolicyCheckResponse {
    match action.trim().to_ascii_lowercase().as_str() {
        "session.select" | "context.select" => SessionPolicyCheckResponse {
            allowed: true,
            reason: None,
        },
        _ => evaluate_role_action(role, action),
    }
}

fn evaluate_role_action(role: &str, action: &str) -> SessionPolicyCheckResponse {
    let action_kind = classify_action(action);
    match (role, action_kind) {
        (
            "owner",
            PolicyActionKind::Admin | PolicyActionKind::Mutation | PolicyActionKind::Read,
        )
        | ("writer", PolicyActionKind::Mutation | PolicyActionKind::Read)
        | ("observer", PolicyActionKind::Read) => SessionPolicyCheckResponse {
            allowed: true,
            reason: None,
        },
        ("writer" | "observer", PolicyActionKind::Admin)
        | ("observer", PolicyActionKind::Mutation) => SessionPolicyCheckResponse {
            allowed: false,
            reason: Some(format!(
                "session policy denied for action '{action}' with role '{role}'"
            )),
        },
        (_, PolicyActionKind::Unknown) => SessionPolicyCheckResponse {
            allowed: false,
            reason: Some(format!("invalid session policy action '{action}'")),
        },
        (_, _) => SessionPolicyCheckResponse {
            allowed: false,
            reason: Some(format!("invalid session policy role mapping '{role}'")),
        },
    }
}

// `session.create` authorizes creation of a new session and its initial
// execution before spawn. Like `context.create`, it is a mutation (owner/writer),
// not read access or session administration. Only explicitly modeled actions
// belong here; unknown strings must remain Unknown for role-based evaluation.
fn classify_action(action: &str) -> PolicyActionKind {
    let normalized = action.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "admin" | "session.kill" => PolicyActionKind::Admin,
        "mutation"
        | "attach.input"
        | "session.create"
        | "session.select"
        | "pane.split"
        | "pane.focus"
        | "pane.direct_input"
        | "pane.resize"
        | "pane.close"
        | "pane.launch"
        | "pane.restart"
        | "pane.zoom"
        | "pane.floating.create"
        | "pane.floating.focus"
        | "pane.floating.move"
        | "pane.floating.resize"
        | "pane.floating.raise"
        | "pane.floating.lower"
        | "pane.floating.set_z"
        | "pane.floating.set_layer"
        | "pane.floating.toggle"
        | "follow"
        | "unfollow"
        | "context.create"
        | "context.select"
        | "context.close" => PolicyActionKind::Mutation,
        "read" | "list" | "status" | "context.list" => PolicyActionKind::Read,
        _ => PolicyActionKind::Unknown,
    }
}

async fn sync_pane_runtime_write_permission(
    host: &impl Host,
    update: &PermissionCacheUpdate,
) -> Result<(), String> {
    let result = bmux_pane_runtime_plugin_api::pane_runtime_commands::v1::Client::remote(
        host.clone(),
    )
    .set_client_write_permission(update.session_id, update.client_id, update.allowed)
    .await
    .map_err(|error| {
        format!(
            "failed syncing pane-runtime write permission cache for session {} client {} allowed={}: {error}",
            update.session_id, update.client_id, update.allowed
        )
    })?;
    result.map(|_| ()).map_err(|error| {
        format!(
            "failed syncing pane-runtime write permission cache for session {} client {} allowed={}: {error:?}",
            update.session_id, update.client_id, update.allowed
        )
    })
}

async fn apply_permission_cache_mutation(
    policy: &Arc<PolicyStore>,
    host: &impl Host,
    mutation: PermissionMutation,
) -> Result<(), String> {
    if let Err(error) = sync_pane_runtime_write_permission(host, &mutation.cache_update).await {
        return match policy.restore(host, mutation.rollback_state).await {
            Ok(()) => Err(format!(
                "{error}; rolled back stored permissions to avoid stale direct-input authorization"
            )),
            Err(rollback_error) => Err(format!(
                "{error}; additionally failed rolling back stored permissions: {rollback_error}"
            )),
        };
    }
    Ok(())
}

/// The scope a command's `--scope` names, as overrides store it: a tab is
/// known by its runtime.
fn command_scope(arguments: &[String]) -> Result<String, String> {
    let scope = required_option_value(arguments, "scope")?;
    match scope.as_str() {
        "global" => Ok(scope),
        "tab" => Ok("session".to_string()),
        _ => Err(format!("invalid scope '{scope}'; expected global or tab")),
    }
}

async fn resolve_session_id(host: &impl Host, session: &str) -> Result<Uuid, String> {
    // When the input parses as a UUID we treat it as an authoritative
    // session id: further existence verification happens at the site
    // of actual mutation (grant_entry / list_entries / etc.).
    if let Ok(id) = Uuid::parse_str(session) {
        // `list-tabs` prints the ids of tabs, which each have a runtime.
        let bindings =
            bmux_contexts_plugin_api::contexts_bindings_v1::v1::Client::remote(host.clone())
                .list_session_bindings()
                .await
                .unwrap_or_default();
        return Ok(bindings
            .into_iter()
            .find(|binding| binding.context_id == id)
            .map_or(id, |binding| binding.session_id));
    }
    if session.trim().is_empty() {
        return Err("tab must not be empty".to_string());
    }
    // Name-based selection requires a live sessions-plugin typed
    // service to resolve. When that service is not reachable (e.g.
    // in isolated unit tests without a typed fixture) we fall back
    // to an empty list so the caller sees "session not found"
    // instead of a transport error.
    let sessions = list_sessions(host).await.unwrap_or_default();
    sessions
        .into_iter()
        .find(|entry| entry.name.as_deref() == Some(session))
        .map(|entry| entry.id)
        .ok_or_else(|| format!("tab '{session}' not found"))
}

async fn resolve_context_id(host: &impl Host, context: &str) -> Result<Uuid, String> {
    let selector = if let Ok(id) = Uuid::parse_str(context) {
        ContextSelector::ById(id)
    } else if context.trim().is_empty() {
        return Err("context must not be empty".to_string());
    } else {
        ContextSelector::ByName(context.to_string())
    };
    let contexts = list_contexts(host).await?;
    contexts
        .into_iter()
        .find(|entry| match &selector {
            ContextSelector::ById(id) => entry.id == *id,
            ContextSelector::ByName(name) => entry.name.as_deref() == Some(name.as_str()),
        })
        .map(|entry| entry.id)
        .ok_or_else(|| format!("context '{context}' not found"))
}

fn validate_role(role: &str) -> Result<(), String> {
    if matches!(role, "owner" | "writer" | "observer") {
        Ok(())
    } else {
        Err(format!(
            "invalid role '{role}'; expected one of: owner, writer, observer"
        ))
    }
}

fn required_option_value(arguments: &[String], long_name: &str) -> Result<String, String> {
    option_value(arguments, long_name)
        .ok_or_else(|| format!("missing required --{long_name} option"))
}

fn option_value(arguments: &[String], long_name: &str) -> Option<String> {
    let long_flag = format!("--{long_name}");
    arguments
        .windows(2)
        .find_map(|chunk| (chunk[0] == long_flag).then(|| chunk[1].clone()))
}

fn has_flag(arguments: &[String], long_name: &str) -> bool {
    let long_flag = format!("--{long_name}");
    arguments.iter().any(|argument| argument == &long_flag)
}

bmux_plugin_sdk::plugin!(PermissionsPlugin);

#[cfg(test)]
#[path = "tests.rs"]
mod tests;

#[cfg(test)]
mod definition_contract_tests {
    #[test]
    fn custom_instance_exposes_generated_contracts_without_alias_guessing() {
        use bmux_plugin_sdk::PluginContract;
        use bmux_plugin_sdk::definition::PluginInstance;
        let plugin = bmux_plugin_sdk::author::DeclaredInstance::new(
            super::PermissionsPlugin::default(),
            crate::declaration::PLUGIN_MANIFEST,
            crate::declaration::SERVICE_CONTRACTS,
        )
        .unwrap();
        let generated =
            bmux_permissions_plugin_api::Contract::service_contract_for("session-policy-state")
                .expect("modeled policy query must have a generated contract");
        assert_ne!(generated.len(), 0);
        assert_eq!(
            plugin.service_contract_for("session-policy-state"),
            Some(generated)
        );
        assert_eq!(
            plugin.service_contract_for("session-policy-state/v999"),
            None
        );
        assert_eq!(plugin.service_contract_for("unknown-interface"), None);
    }

    #[test]
    fn explicit_contract_versions_preserve_service_wire_routes() {
        let definition = super::plugin_definition();
        let manifest =
            bmux_plugin::PluginManifest::from_toml_str(crate::declaration::PLUGIN_MANIFEST)
                .unwrap();
        definition.validate().unwrap();
        assert_eq!(definition.metadata.plugin_id, manifest.id);
        assert_eq!(definition.metadata.version, manifest.version);
        assert_eq!(definition.metadata.roles, manifest.component_roles);
        let declared: std::collections::BTreeSet<_> = manifest
            .contracts
            .iter()
            .map(|contract| (&contract.interface_id, contract.major, contract.minor))
            .collect();
        let embedded: std::collections::BTreeSet<_> = definition
            .metadata
            .contracts
            .iter()
            .map(|contract| (&contract.interface_id, contract.major, contract.minor))
            .collect();
        assert_eq!(embedded, declared);
        let services = definition.declarations().unwrap().services;
        for service in services {
            let contract = definition
                .metadata
                .contracts
                .iter()
                .find(|contract| contract.interface_id == service.interface_id)
                .expect("every retained route requires explicit compatibility metadata");
            assert_eq!((contract.major, contract.minor), (1, 0));
        }
    }
}
