//! The everyday cluster commands: `cluster create`, `cluster invite`,
//! `cluster join <invite>`, and `cluster workspace create|list|attach`.
//!
//! They run in the invoking process as the machine's owner and drive the
//! running server's typed services: connections for hosting, pairing and
//! transport identity, the cluster for membership and workspaces. The
//! low-level commands (`init`, `enrollment-token create`, `join <token>`)
//! stay available for automation.
#![allow(clippy::wildcard_imports)] // Private domain modules share crate-private models.

use super::*;
use crate::invite::Invite;
use crate::member_trust::Claim;
use bmux_cluster_plugin_api::cluster_types::{ControlCommandError, ControlServiceError};
use bmux_cluster_plugin_api::cluster_workspace_types::WorkspaceLaunch;
use bmux_cluster_plugin_api::{cluster_command, cluster_query, cluster_workspace_command};
use bmux_connections_plugin_api::hosting_types::{DeviceRole, PairingEventKind};
use bmux_connections_plugin_api::saved_host_types::PairingRedemption;
use bmux_connections_plugin_api::{hosting_commands, hosting_state, pairing_client_commands};
use bmux_plugin::{HostRuntimeApi, ServiceCallerDispatchClient, TypedServiceCaller};
use bmux_plugin_sdk::CoreCliCommandRequest;
use std::time::Duration;

/// How long an invite (its pairing session and enrollment token) stays valid.
const INVITE_TTL: Duration = Duration::from_mins(10);
/// One wait for the next pairing event; well inside a request timeout.
const PAIRING_EVENT_WAIT_MS: u64 = 5_000;

/// The first positional argument, skipping the values of `value_flags`.
pub fn positional<'a>(arguments: &'a [String], value_flags: &[&str]) -> Option<&'a str> {
    let mut index = 0;
    while index < arguments.len() {
        let argument = arguments[index].as_str();
        if value_flags.contains(&argument) {
            index += 2;
            continue;
        }
        if !argument.starts_with('-') {
            return Some(argument);
        }
        index += 1;
    }
    None
}

/// `--flag VALUE` or `--flag=VALUE`, every occurrence in order.
fn values<'a>(arguments: &'a [String], flag: &str) -> Vec<&'a str> {
    let mut found = Vec::new();
    let mut index = 0;
    while index < arguments.len() {
        let argument = arguments[index].as_str();
        if argument == flag {
            if let Some(value) = arguments.get(index + 1) {
                found.push(value.as_str());
            }
            index += 2;
            continue;
        }
        if let Some(value) = argument
            .strip_prefix(flag)
            .and_then(|rest| rest.strip_prefix('='))
        {
            found.push(value);
        }
        index += 1;
    }
    found
}

fn value<'a>(arguments: &'a [String], flag: &str) -> Option<&'a str> {
    values(arguments, flag).into_iter().next()
}

fn flag(arguments: &[String], flag: &str) -> bool {
    arguments.iter().any(|argument| argument == flag)
}

/// Run `future` on the host runtime from this blocking command.
pub fn block<T>(future: impl std::future::Future<Output = T>) -> Result<T, String> {
    let handle = tokio::runtime::Handle::try_current()
        .map_err(|error| format!("cluster commands require the host runtime: {error}"))?;
    Ok(tokio::task::block_in_place(|| handle.block_on(future)))
}

/// A node name: what other members save this machine under, so it follows
/// saved-host alias rules (1-64 letters, digits, `-` or `_`).
fn validate_node_name(name: &str) -> Result<&str, String> {
    let valid = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        && !name.starts_with('-');
    if valid {
        Ok(name)
    } else {
        Err(format!(
            "invalid node name '{name}': use 1-64 letters, digits, '-' or '_' (pass --node-name)"
        ))
    }
}

/// Turn remote hosting on so members can reach this machine. Says so when it
/// was off.
fn ensure_hosting(context: &NativeCommandContext) -> Result<(), String> {
    let mut client = ServiceCallerDispatchClient::new(context);
    let status = block(hosting_state::client::status(&mut client))?
        .map_err(|error| format!("reading remote hosting status failed: {error}"))?;
    if status.enabled {
        return Ok(());
    }
    block(hosting_commands::client::set_enabled(&mut client, true))?
        .map_err(|error| format!("turning remote hosting on failed: {error}"))?;
    println!(
        "Remote hosting is now on: cluster members and devices you pair can reach this machine."
    );
    Ok(())
}

/// This machine's node name: `--node-name`, or its host name.
fn node_name(context: &NativeCommandContext, host_name: String) -> Result<String, String> {
    let name = value(&context.arguments, "--node-name").map_or(host_name, ToString::to_string);
    validate_node_name(&name).map(ToString::to_string)
}

fn identity(context: &NativeCommandContext) -> Result<ClusterIdentityResponse, String> {
    let mut client = ServiceCallerDispatchClient::new(context);
    block(cluster_query::client::identity(&mut client))?
        .map_err(|error| format!("reading this node's cluster identity failed: {error}"))
}

/// How `cluster://` names this node's cluster: its name, or its id.
fn cluster_reference(identity: &ClusterIdentityResponse) -> Result<String, String> {
    identity
        .cluster_name
        .clone()
        .or_else(|| identity.cluster_id.clone())
        .ok_or_else(|| {
            "this machine is not in a cluster; run `bmux cluster create <name>` or `bmux cluster join <invite>`"
                .to_string()
        })
}

pub fn run_cluster_create(context: &NativeCommandContext) -> Result<i32, String> {
    let name = positional(&context.arguments, &["--node-name"])
        .ok_or_else(|| "cluster create requires a cluster name".to_string())?;
    let name = validate_cluster_name(name)?.to_string();
    ensure_hosting(context)?;
    let (_, host_name) = block(crate::member_trust::local_transport(context))??;
    let node = node_name(context, host_name)?;
    let mut client = ServiceCallerDispatchClient::new(context);
    let identity = block(cluster_command::client::init(
        &mut client,
        Some(node.clone()),
        Some(name.clone()),
    ))?
    .map_err(|error| format!("creating the cluster failed: {error}"))?;
    println!("Cluster '{name}' is ready; this machine ('{node}') is its first member.");
    println!();
    println!("Add a machine:       bmux cluster invite");
    println!("Create a workspace:  bmux cluster workspace create <name> --attach");
    switchy_log::debug!(cluster_id = ?identity.cluster_id, "cluster created");
    Ok(EXIT_OK)
}

/// This node's own member record, from authoritative membership.
fn local_member(context: &NativeCommandContext) -> Result<ClusterMember, String> {
    let identity = identity(context)?;
    let mut client = ServiceCallerDispatchClient::new(context);
    let members = block(cluster_query::client::members(&mut client))?
        .map_err(|error| format!("reading cluster membership failed: {error}"))?;
    members
        .members
        .into_iter()
        .find(|member| member.node_id == identity.node_id)
        .ok_or_else(|| {
            "this machine is not in a cluster; run `bmux cluster create <name>` first".to_string()
        })
}

#[allow(clippy::too_many_lines)] // One interactive workflow.
pub fn run_cluster_invite(context: &NativeCommandContext) -> Result<i32, String> {
    let member = local_member(context)?;
    let endpoint = member.endpoint.clone().ok_or_else(|| {
        "this member advertises no endpoint; create the cluster with `bmux cluster create`"
            .to_string()
    })?;
    let issuer_host_key = member
        .transport
        .as_ref()
        .map(|transport| transport.host_key.clone())
        .ok_or_else(|| {
            "this member records no transport identity; recreate it with `bmux cluster create`"
                .to_string()
        })?;
    ensure_hosting(context)?;
    let mut client = ServiceCallerDispatchClient::new(context);
    let session = block(hosting_commands::client::begin_pairing(
        &mut client,
        DeviceRole::Full,
        None,
        INVITE_TTL.as_secs(),
    ))?
    .map_err(|error| format!("opening a pairing session failed: {error}"))?;
    let token = block(cluster_command::client::enrollment_token_create(
        &mut client,
        switchy_uuid::Uuid::new_v4().to_string(),
        endpoint,
        Some(u64::try_from(INVITE_TTL.as_millis()).unwrap_or(u64::MAX)),
        Some(crate::membership::initializer_capabilities()),
    ));
    let token = match token {
        Ok(Ok(token)) => token,
        Ok(Err(error)) => {
            let _ = block(hosting_commands::client::end_pairing(
                &mut client,
                session.session_id,
            ));
            return Err(format!("creating the enrollment token failed: {error}"));
        }
        Err(error) => {
            let _ = block(hosting_commands::client::end_pairing(
                &mut client,
                session.session_id,
            ));
            return Err(error);
        }
    };
    let invite = Invite {
        link: session.link.clone(),
        issuer_host_key,
        token: decode_and_verify_enrollment_token(&token.token, now_unix_ms())?,
    }
    .encode()?;
    println!("On the machine to add, run (valid for 10 minutes, once):");
    println!();
    println!("  bmux cluster join {invite}");
    println!();
    println!("Waiting for it to join (Ctrl-C to stop)...");

    // The invite is the authority: approve the first device that proves its
    // pairing secret, then wait for that device's machine to join.
    let device_key = loop {
        let event = block(hosting_commands::client::next_pairing_event(
            &mut client,
            session.session_id.clone(),
            PAIRING_EVENT_WAIT_MS,
        ))?
        .map_err(|error| format!("waiting for the new machine failed: {error}"))?;
        match event.kind {
            PairingEventKind::Request => {
                let request_id = event
                    .request_id
                    .ok_or_else(|| "pairing request without an id".to_string())?;
                let device = block(hosting_commands::client::decide_pairing(
                    &mut client,
                    session.session_id,
                    request_id,
                    true,
                ))?
                .map_err(|error| format!("approving the new machine failed: {error}"))?
                .ok_or_else(|| "the new machine's pairing was not approved".to_string())?;
                println!("Paired with '{}'; joining...", device.name);
                break device.device_key;
            }
            PairingEventKind::Ended => {
                return Err(format!(
                    "the invite ended before a machine used it ({})",
                    event.reason.as_deref().unwrap_or("expired")
                ));
            }
            PairingEventKind::Withdrawn | PairingEventKind::Idle => {}
        }
    };
    let deadline = std::time::Instant::now() + INVITE_TTL;
    loop {
        let members = block(cluster_query::client::members(&mut client))?;
        if let Ok(members) = members
            && let Some(joined) = members.members.iter().find(|member| {
                member.state == ClusterMemberState::Active
                    && member
                        .transport
                        .as_ref()
                        .is_some_and(|transport| transport.device_key == device_key)
            })
        {
            // The approved device now belongs to the cluster: it is revoked
            // when that member leaves.
            crate::member_trust::claim(
                context,
                &joined.node_id,
                &Claim::Device {
                    device_key: &device_key,
                },
            )?;
            println!(
                "'{}' joined the cluster.",
                joined.endpoint.as_deref().unwrap_or(&joined.node_id)
            );
            return Ok(EXIT_OK);
        }
        if std::time::Instant::now() >= deadline {
            // The pairing exists only for the join; do not leave it behind.
            let undone = block(crate::member_trust::undo_pairing(
                context,
                &Claim::Device {
                    device_key: &device_key,
                },
            ))
            .and_then(|result| result);
            let note = undone
                .err()
                .map(|error| format!(" (revoking its pairing also failed: {error})"))
                .unwrap_or_default();
            return Err(format!(
                "the paired machine did not finish joining in time{note}"
            ));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

pub fn run_join_invite(context: &NativeCommandContext, text: &str) -> Result<i32, String> {
    if value(&context.arguments, "--issuer").is_some()
        || value(&context.arguments, "--endpoint").is_some()
    {
        return Err("--issuer and --endpoint apply to enrollment tokens, not invites".to_string());
    }
    let invite = Invite::decode(text)?;
    let token_text = invite.token_text()?;
    let token = decode_and_verify_enrollment_token(&token_text, now_unix_ms())?;
    let issuer = token.claims.issuer_endpoint.clone();
    ensure_hosting(context)?;
    let (transport, host_name) = block(crate::member_trust::local_transport(context))??;
    let node = node_name(context, host_name)?;
    if node == issuer {
        return Err(format!(
            "the cluster already has a member named '{node}'; pass --node-name"
        ));
    }
    // Reach the issuer: pair with it unless this machine already saved it.
    let saved = endpoint::saved_hosts(context)?;
    let paired = Claim::Host {
        alias: &issuer,
        host_key: &invite.issuer_host_key,
    };
    let mut paired_now = false;
    match saved.iter().find(|host| host.alias == issuer) {
        Some(host) if host.host_key == invite.issuer_host_key => {}
        Some(_) => {
            return Err(format!(
                "a saved host named '{issuer}' is a different machine; rename it first (`bmux remote rename {issuer} <new>`)"
            ));
        }
        None => {
            let mut client = ServiceCallerDispatchClient::new(context);
            block(pairing_client_commands::client::redeem_pairing(
                &mut client,
                PairingRedemption {
                    link: invite.link,
                    alias: Some(issuer.clone()),
                    device_name: Some(node.clone()),
                },
            ))?
            .map_err(|error| format!("pairing with '{issuer}' failed: {error}"))?;
            paired_now = true;
        }
    }
    let result = match join_with_token(
        context,
        &token_text,
        &issuer,
        Some(node.clone()),
        Some(transport),
    ) {
        Ok(result) => result,
        Err(error) if paired_now => {
            // The pairing exists only for the join; do not leave it behind.
            let undo_failure = block(crate::member_trust::undo_pairing(context, &paired))
                .and_then(|result| result)
                .err()
                .map(|undo| format!(" (forgetting the pairing also failed: {undo})"))
                .unwrap_or_default();
            return Err(format!("{error}{undo_failure}"));
        }
        Err(error) => return Err(error),
    };
    if paired_now {
        // The saved host now belongs to the cluster: it is forgotten when
        // this machine or the issuer leaves.
        crate::member_trust::claim(context, &token.claims.issuer_node_id, &paired)?;
    }
    let cluster = result
        .identity
        .cluster_name
        .clone()
        .or_else(|| token.claims.cluster_name.clone())
        .or_else(|| result.identity.cluster_id.clone())
        .unwrap_or_default();
    println!("Joined cluster '{cluster}' as '{node}'.");
    println!();
    println!("Create a workspace:  bmux cluster workspace create <name> --attach");
    Ok(EXIT_OK)
}

/// Run `bmux attach cluster://CLUSTER/WORKSPACE` in this process.
fn attach(context: &NativeCommandContext, cluster: &str, workspace: &str) -> Result<i32, String> {
    let caller = TypedServiceCaller::from_command_context(context);
    let target = format!("cluster://{cluster}/{workspace}");
    let response = tokio::task::block_in_place(|| {
        caller.core_cli_command_run_path(&CoreCliCommandRequest::new(
            vec!["attach".to_string()],
            vec![target],
        ))
    })
    .map_err(|error| format!("attach failed: {error}"))?;
    if let Some(error) = response.error {
        return Err(error);
    }
    Ok(response.exit_code)
}

fn describe(error: &ControlServiceError, name: &str) -> String {
    match error {
        ControlServiceError::Rejected {
            error: ControlCommandError::AlreadyExists { .. },
        } => format!(
            "workspace '{name}' already exists; attach with `bmux cluster workspace attach {name}`"
        ),
        ControlServiceError::Rejected {
            error: ControlCommandError::InvalidTransition { reason },
        }
        | ControlServiceError::RuntimeUnavailable { reason }
        | ControlServiceError::QuorumUnavailable { reason }
        | ControlServiceError::Internal { reason } => reason.clone(),
        other => format!("{other:?}"),
    }
}

pub fn run_cluster_workspace_create(context: &NativeCommandContext) -> Result<i32, String> {
    let arguments = &context.arguments;
    let name = positional(arguments, &["--on", "--program", "--arg"])
        .ok_or_else(|| "cluster workspace create requires a workspace name".to_string())?
        .to_string();
    let program = value(arguments, "--program").map(ToString::to_string);
    let args: Vec<String> = values(arguments, "--arg")
        .into_iter()
        .map(ToString::to_string)
        .collect();
    if program.is_none() && !args.is_empty() {
        return Err("--arg requires --program".to_string());
    }
    let identity = identity(context)?;
    let cluster = cluster_reference(&identity)?;
    let mut client = ServiceCallerDispatchClient::new(context);
    let created = block(cluster_workspace_command::client::create(
        &mut client,
        name.clone(),
        WorkspaceLaunch {
            node: value(arguments, "--on").map(ToString::to_string),
            program,
            args,
            // The attach resizes the pane to the viewer's terminal.
            cols: 80,
            rows: 24,
        },
    ))?
    .map_err(|error| format!("creating workspace '{name}' failed: {error}"))?
    .map_err(|error| describe(&error, &name))?;
    let node = created.endpoint.as_deref().unwrap_or(&created.node_id);
    if created.created {
        println!("Workspace '{name}' is running on '{node}'.");
    } else {
        println!("Finished creating workspace '{name}' on '{node}'.");
    }
    if flag(arguments, "--attach") {
        return attach(context, &cluster, &name);
    }
    println!(
        "Attach:  bmux cluster workspace attach {name}   (or bmux attach cluster://{cluster}/{name})"
    );
    Ok(EXIT_OK)
}

pub fn run_cluster_workspace_list(context: &NativeCommandContext) -> Result<i32, String> {
    let mut client = ServiceCallerDispatchClient::new(context);
    let workspaces =
        block(bmux_cluster_plugin_api::cluster_workspace_state::client::list(&mut client))?
            .map_err(|error| format!("listing workspaces failed: {error}"))?
            .map_err(|error| describe(&error, ""))?;
    if workspaces.is_empty() {
        println!("No workspaces yet. Create one: bmux cluster workspace create <name> --attach");
        return Ok(EXIT_OK);
    }
    println!("{:<24} {:>5} {:>5}  NODES", "NAME", "PANES", "READY");
    for workspace in workspaces {
        println!(
            "{:<24} {:>5} {:>5}  {}",
            workspace
                .name
                .unwrap_or_else(|| workspace.workspace_id.value.to_string()),
            workspace.panes,
            workspace.ready,
            if workspace.nodes.is_empty() {
                "-".to_string()
            } else {
                workspace.nodes.join(",")
            }
        );
    }
    Ok(EXIT_OK)
}

pub fn run_cluster_workspace_attach(context: &NativeCommandContext) -> Result<i32, String> {
    let name = positional(&context.arguments, &[])
        .ok_or_else(|| "cluster workspace attach requires a workspace name".to_string())?
        .to_string();
    let cluster = cluster_reference(&identity(context)?)?;
    attach(context, &cluster, &name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn positional_skips_flag_values() {
        let arguments = args(&["--on", "box", "--attach", "dev", "--arg", "x", "--arg=-c"]);
        assert_eq!(positional(&arguments, &["--on", "--arg"]), Some("dev"));
        assert_eq!(positional(&args(&["--attach"]), &[]), None);
        assert_eq!(values(&arguments, "--arg"), vec!["x", "-c"]);
        assert_eq!(value(&arguments, "--on"), Some("box"));
        assert!(flag(&arguments, "--attach"));
    }

    #[test]
    fn node_names_follow_saved_host_alias_rules() {
        assert!(validate_node_name("laptop_2-x").is_ok());
        for bad in ["", "-x", "a.b", "a b", &"x".repeat(65)] {
            assert!(validate_node_name(bad).is_err(), "{bad}");
        }
    }
}
