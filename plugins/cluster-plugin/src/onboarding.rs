//! The everyday cluster commands: `cluster create`, `cluster invite`,
//! `cluster join <invite>`, and `cluster workspace create|list|attach|remove`.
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
use bmux_cluster_plugin_api::cluster_types::{
    ControlCommandError, ControlResourceKind, ControlServiceError,
};
use bmux_cluster_plugin_api::cluster_workspace_types::WorkspaceLaunch;
use bmux_cluster_plugin_api::{cluster_command, cluster_query, cluster_workspace_command_v2};
use bmux_connections_plugin_api::hosting_types::{DeviceRole, PairingEventKind};
use bmux_connections_plugin_api::saved_host_types::PairingRedemption;
use bmux_connections_plugin_api::{
    hosting_commands, hosting_state, pairing_client_commands, peer_pairing_commands,
};
use bmux_plugin::{HostRuntimeApi, ServiceCallerDispatchClient, TypedServiceCaller};
use bmux_plugin_sdk::CoreCliCommandRequest;
use std::time::Duration;

/// How long an invite (its pairing session and enrollment token) stays valid.
const INVITE_TTL: Duration = Duration::from_mins(10);
/// One wait for the next pairing event; well inside a request timeout.
const PAIRING_EVENT_WAIT_MS: u64 = 5_000;
/// How long an invite waits after a machine proves the invite before
/// approving it, so a second machine using a leaked invite at the same time
/// ends it instead of one of them being approved.
const INVITE_CONTEST_WINDOW_MS: u64 = 1_500;
/// How long past the invite's own join deadline its pending pairing is kept
/// before reconciliation revokes it.
const INVITE_CLAIM_MARGIN_MS: u64 = 60_000;

/// Why an invite ended before a machine joined.
fn invite_ended(reason: Option<&str>) -> String {
    if reason == Some("contested") {
        return "more than one machine used this invite, so it ended for all of them (it may have been seen by someone else); run `bmux cluster invite` again".to_string();
    }
    format!(
        "the invite ended before a machine used it ({})",
        reason.unwrap_or("expired")
    )
}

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
async fn ensure_hosting(context: &NativeCommandContext) -> Result<(), String> {
    let mut client = ServiceCallerDispatchClient::new_async(context);
    let status = hosting_state::client::status(&mut client)
        .await
        .map_err(|error| format!("reading remote hosting status failed: {error}"))?;
    if status.enabled {
        return Ok(());
    }
    hosting_commands::client::set_enabled(&mut client, true)
        .await
        .map_err(|error| format!("turning remote hosting on failed: {error}"))?;
    switchy_process::println!(
        "Remote hosting is now on: cluster members and devices you pair can reach this machine."
    );
    Ok(())
}

/// This machine's node name: `--node-name`, or its host name.
fn node_name(context: &NativeCommandContext, host_name: String) -> Result<String, String> {
    let name = value(&context.arguments, "--node-name").map_or(host_name, ToString::to_string);
    validate_node_name(&name).map(ToString::to_string)
}

async fn identity(context: &NativeCommandContext) -> Result<ClusterIdentityResponse, String> {
    let mut client = ServiceCallerDispatchClient::new_async(context);
    cluster_query::client::identity(&mut client)
        .await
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

pub async fn run_cluster_create(context: &NativeCommandContext) -> Result<i32, String> {
    let name = positional(&context.arguments, &["--node-name"])
        .ok_or_else(|| "cluster create requires a cluster name".to_string())?;
    let name = validate_cluster_name(name)?.to_string();
    ensure_hosting(context).await?;
    let (_, host_name) = crate::member_trust::local_transport(context).await?;
    let node = node_name(context, host_name)?;
    let mut client = ServiceCallerDispatchClient::new_async(context);
    let identity =
        cluster_command::client::init(&mut client, Some(node.clone()), Some(name.clone()))
            .await
            .map_err(|error| format!("creating the cluster failed: {error}"))?;
    switchy_process::println!(
        "Cluster '{name}' is ready; this machine ('{node}') is its first member."
    );
    switchy_process::println!();
    switchy_process::println!("Add a machine:       bmux cluster invite");
    switchy_process::println!("Create a workspace:  bmux cluster workspace create <name> --attach");
    switchy_log::debug!(cluster_id = ?identity.cluster_id, "cluster created");
    Ok(EXIT_OK)
}

/// This node's own member record, from authoritative membership.
async fn local_member(context: &NativeCommandContext) -> Result<ClusterMember, String> {
    let identity = identity(context).await?;
    let mut client = ServiceCallerDispatchClient::new_async(context);
    let members = cluster_query::client::members(&mut client)
        .await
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
pub async fn run_cluster_invite(context: &NativeCommandContext) -> Result<i32, String> {
    let member = local_member(context).await?;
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
    ensure_hosting(context).await?;
    let mut client = ServiceCallerDispatchClient::new_async(context);
    let session = hosting_commands::client::begin_pairing(
        &mut client,
        DeviceRole::Full,
        None,
        INVITE_TTL.as_secs(),
    )
    .await
    .map_err(|error| format!("opening a pairing session failed: {error}"))?;
    let token = cluster_command::client::enrollment_token_create(
        &mut client,
        crate::ids::new_uuid().to_string(),
        endpoint,
        Some(u64::try_from(INVITE_TTL.as_millis()).unwrap_or(u64::MAX)),
        Some(crate::membership::initializer_capabilities()),
    )
    .await;
    let token = match token {
        Ok(token) => token,
        Err(error) => {
            let _ = hosting_commands::client::end_pairing(&mut client, session.session_id).await;
            return Err(format!("creating the enrollment token failed: {error}"));
        }
    };
    let token = decode_and_verify_enrollment_token(&token.token, now_unix_ms())?;
    let enrollment = token.claims.request_id.clone();
    let invite = Invite {
        link: session.link.clone(),
        issuer_host_key,
        token,
    }
    .encode()?;
    switchy_process::println!("On the machine to add, run (valid for 10 minutes, once):");
    switchy_process::println!();
    switchy_process::println!("  bmux cluster join {invite}");
    #[cfg(feature = "simulator")]
    crate::simulator::printed(&invite);
    switchy_process::println!();
    switchy_process::println!("Waiting for it to join (Ctrl-C to stop)...");

    // The invite is the authority: approve the first device that proves its
    // pairing secret, then wait for that device's machine to join. A machine
    // still paired from before (its first join was interrupted, say) does not
    // pair again, and only redeems the invite's token.
    let mut cluster_owned = true;
    let device_key = loop {
        let event = hosting_commands::client::next_pairing_event(
            &mut client,
            session.session_id.clone(),
            PAIRING_EVENT_WAIT_MS,
        )
        .await
        .map_err(|error| format!("waiting for the new machine failed: {error}"))?;
        match event.kind {
            PairingEventKind::Request => {
                let request_id = event
                    .request_id
                    .ok_or_else(|| "pairing request without an id".to_string())?;
                let requester = event
                    .device_key
                    .ok_or_else(|| "pairing request without a device key".to_string())?;
                // A second machine using the invite meanwhile means it
                // leaked: pairing then ends for every machine (the host's
                // one-device rule), and nothing is approved.
                let raced = hosting_commands::client::next_pairing_event(
                    &mut client,
                    session.session_id.clone(),
                    INVITE_CONTEST_WINDOW_MS,
                )
                .await
                .map_err(|error| format!("waiting for the new machine failed: {error}"))?;
                match raced.kind {
                    PairingEventKind::Ended => return Err(invite_ended(raced.reason.as_deref())),
                    PairingEventKind::Withdrawn => continue,
                    PairingEventKind::Idle | PairingEventKind::Request => {}
                }
                // The cluster paired it before, for a join that came to nothing or a membership
                // it left, and it forgot this machine since. That pairing would refuse this one.
                if crate::member_trust::is_cluster_owned(context, &requester)? {
                    crate::member_trust::release_device(context, &requester)
                        .await
                        .map_err(|error| {
                            format!("revoking the new machine's earlier pairing failed: {error}")
                        })?;
                }
                // Recorded before approving: an invite interrupted from here
                // on leaves a pairing reconciliation revokes unless the
                // machine joins.
                crate::member_trust::note_pending_invite(
                    context,
                    &requester,
                    now_unix_ms()
                        .saturating_add(u64::try_from(INVITE_TTL.as_millis()).unwrap_or(u64::MAX))
                        .saturating_add(INVITE_CLAIM_MARGIN_MS),
                )?;
                // As a peer, so that a member that forgets this machine and trusts it again
                // (it left, and joined through another member) is still known here.
                let decided = peer_pairing_commands::client::approve_peer(
                    &mut client,
                    session.session_id.clone(),
                    request_id,
                )
                .await
                .map_err(|error| format!("approving the new machine failed: {error}"));
                let device = match decided {
                    Ok(device) => device,
                    Err(error) => {
                        let _ = crate::member_trust::forget_pending_invite(context, &requester);
                        return Err(error);
                    }
                };
                switchy_process::println!(
                    "Paired with '{}' (device {}); joining...",
                    device.name,
                    &device.device_key[..device.device_key.len().min(12)]
                );
                break device.device_key;
            }
            PairingEventKind::Ended => return Err(invite_ended(event.reason.as_deref())),
            PairingEventKind::Withdrawn | PairingEventKind::Idle => {}
        }
        if let Some(device_key) = enrolled_device(context, &enrollment)? {
            let _ = hosting_commands::client::end_pairing(&mut client, session.session_id).await;
            // One its owner paired is not the cluster's to revoke.
            cluster_owned = crate::member_trust::is_cluster_owned(context, &device_key)?;
            switchy_process::println!("The new machine is paired already; joining...");
            break device_key;
        }
    };
    let deadline = bmux_plugin_sdk::rt::time::Instant::now() + INVITE_TTL;
    loop {
        let members = cluster_query::client::members(&mut client).await;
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
            if cluster_owned {
                crate::member_trust::claim(
                    context,
                    &joined.node_id,
                    &Claim::Device {
                        device_key: &device_key,
                    },
                )?;
            }
            switchy_process::println!(
                "'{}' joined the cluster.",
                joined.endpoint.as_deref().unwrap_or(&joined.node_id)
            );
            return Ok(EXIT_OK);
        }
        if bmux_plugin_sdk::rt::time::Instant::now() >= deadline {
            if enrolled_devices(context)?.contains(&device_key) {
                // The cluster may count on it already (see `JoinError::Unfinished`). The
                // pairing stays noted, and is claimed once the machine is a member.
                return Err(
                    "the paired machine has not finished joining; run `bmux cluster join` there \
                     again, with a new invite"
                        .to_string(),
                );
            }
            if !cluster_owned {
                return Err("the paired machine did not finish joining in time".to_string());
            }
            // The pairing exists only for the join; do not leave it behind.
            let undone = crate::member_trust::undo_pairing(
                context,
                &Claim::Device {
                    device_key: &device_key,
                },
            )
            .await;
            let note = match undone {
                Ok(()) => {
                    let _ = crate::member_trust::forget_pending_invite(context, &device_key);
                    String::new()
                }
                // Still pending: reconciliation revokes it when it is due.
                Err(error) => format!(" (revoking its pairing also failed: {error})"),
            };
            return Err(format!(
                "the paired machine did not finish joining in time{note}"
            ));
        }
        bmux_plugin_sdk::rt::time::sleep(Duration::from_millis(500)).await;
    }
}

pub async fn run_join_invite(context: &NativeCommandContext, text: &str) -> Result<i32, String> {
    if value(&context.arguments, "--issuer").is_some()
        || value(&context.arguments, "--endpoint").is_some()
    {
        return Err("--issuer and --endpoint apply to enrollment tokens, not invites".to_string());
    }
    let invite = Invite::decode(text)?;
    let token_text = invite.token_text()?;
    let token = decode_and_verify_enrollment_token(&token_text, now_unix_ms())?;
    let issuer = token.claims.issuer_endpoint.clone();
    ensure_hosting(context).await?;
    let (transport, host_name) = crate::member_trust::local_transport(context).await?;
    let node = node_name(context, host_name)?;
    if node == issuer {
        return Err(format!(
            "the cluster already has a member named '{node}'; pass --node-name"
        ));
    }
    // Reach the issuer: pair with it unless this machine already saved it, and is known there.
    // One saved for a cluster may not know this machine: this one may have joined, and been told
    // of that member, without that member hearing of it, or the member may have forgotten it.
    let saved = endpoint::saved_hosts(context).await?;
    let paired = Claim::Host {
        alias: &issuer,
        host_key: &invite.issuer_host_key,
    };
    let mut paired_now = false;
    let mut client = ServiceCallerDispatchClient::new_async(context);
    let is_saved = match saved.iter().find(|host| host.alias == issuer) {
        Some(host) if host.host_key == invite.issuer_host_key => true,
        Some(_) => {
            return Err(format!(
                "a saved host named '{issuer}' is a different machine; rename it first (`bmux remote rename {issuer} <new>`)"
            ));
        }
        None => false,
    };
    if !is_saved
        || peer_pairing_commands::client::refused_by(&mut client, issuer.clone())
            .await
            .map_err(|error| format!("asking whether '{issuer}' knows this machine: {error}"))?
    {
        pairing_client_commands::client::redeem_pairing(
            &mut client,
            PairingRedemption {
                link: invite.link,
                alias: Some(issuer.clone()),
                device_name: Some(node.clone()),
            },
        )
        .await
        .map_err(|error| format!("pairing with '{issuer}' failed: {error}"))?;
        // One saved before stays whose it was.
        paired_now = !is_saved;
    }
    let result = match join_with_token(
        context,
        &token_text,
        &issuer,
        Some(node.clone()),
        Some(transport),
    )
    .await
    {
        Ok(result) => result,
        Err(error @ JoinError::Unfinished(_)) => {
            if paired_now {
                crate::member_trust::claim(context, &token.claims.issuer_node_id, &paired)?;
            }
            return Err(error.to_string());
        }
        Err(error) if paired_now => {
            // The pairing exists only for the join; do not leave it behind.
            let undo_failure = crate::member_trust::undo_pairing(context, &paired)
                .await
                .err()
                .map_or_default(|undo| format!(" (forgetting the pairing also failed: {undo})"));
            return Err(format!("{error}{undo_failure}"));
        }
        Err(error) => return Err(error.to_string()),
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
    switchy_process::println!("Joined cluster '{cluster}' as '{node}'.");
    switchy_process::println!();
    switchy_process::println!("Create a workspace:  bmux cluster workspace create <name> --attach");
    Ok(EXIT_OK)
}

/// Run `bmux attach cluster://CLUSTER/WORKSPACE` in this process. The attach
/// blocks for the whole session, so it runs on the blocking pool.
async fn attach(
    context: &NativeCommandContext,
    cluster: &str,
    workspace: &str,
) -> Result<i32, String> {
    let caller = TypedServiceCaller::from_command_context(context);
    let target = format!("cluster://{cluster}/{workspace}");
    let response = bmux_plugin_sdk::rt::spawn_blocking_named("bmux-cluster-attach", move || {
        caller.core_cli_command_run_path(&CoreCliCommandRequest::new(
            vec!["attach".to_string()],
            vec![target],
        ))
    })
    .await
    .map_err(|error| format!("attach failed: {error}"))?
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
            error:
                ControlCommandError::NotFound {
                    resource: ControlResourceKind::Workspace,
                    ..
                },
        } => format!("there is no workspace '{name}'"),
        ControlServiceError::Rejected {
            error: ControlCommandError::InvalidTransition { reason },
        }
        | ControlServiceError::RuntimeUnavailable { reason }
        | ControlServiceError::QuorumUnavailable { reason }
        | ControlServiceError::Internal { reason } => reason.clone(),
        other => format!("{other:?}"),
    }
}

pub async fn run_cluster_workspace_create(context: &NativeCommandContext) -> Result<i32, String> {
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
    let identity = identity(context).await?;
    let cluster = cluster_reference(&identity)?;
    let mut client = ServiceCallerDispatchClient::new_async(context);
    let placed = cluster_workspace_command_v2::client::create(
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
    )
    .await
    .map_err(|error| format!("creating workspace '{name}' failed: {error}"))?
    .map_err(|error| describe(&error, &name))?;
    if let Some(warning) = &placed.warning {
        switchy_process::eprintln!("warning: {warning}");
    }
    let created = placed.workspace;
    let node = created.endpoint.as_deref().unwrap_or(&created.node_id);
    if created.created {
        switchy_process::println!("Workspace '{name}' is running on '{node}'.");
    } else {
        switchy_process::println!("Finished creating workspace '{name}' on '{node}'.");
    }
    if flag(arguments, "--attach") {
        return attach(context, &cluster, &name).await;
    }
    switchy_process::println!(
        "Attach:  bmux cluster workspace attach {name}   (or bmux attach cluster://{cluster}/{name})"
    );
    Ok(EXIT_OK)
}

pub async fn run_cluster_workspace_list(context: &NativeCommandContext) -> Result<i32, String> {
    let mut client = ServiceCallerDispatchClient::new_async(context);
    let workspaces = bmux_cluster_plugin_api::cluster_workspace_state::client::list(&mut client)
        .await
        .map_err(|error| format!("listing workspaces failed: {error}"))?
        .map_err(|error| describe(&error, ""))?;
    if workspaces.is_empty() {
        switchy_process::println!(
            "No workspaces yet. Create one: bmux cluster workspace create <name> --attach"
        );
        return Ok(EXIT_OK);
    }
    switchy_process::println!("{:<24} {:>5} {:>5}  NODES", "NAME", "PANES", "READY");
    for workspace in workspaces {
        switchy_process::println!(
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

pub async fn run_cluster_workspace_attach(context: &NativeCommandContext) -> Result<i32, String> {
    let name = positional(&context.arguments, &[])
        .ok_or_else(|| "cluster workspace attach requires a workspace name".to_string())?
        .to_string();
    let cluster = cluster_reference(&identity(context).await?)?;
    attach(context, &cluster, &name).await
}

pub async fn run_cluster_workspace_remove(context: &NativeCommandContext) -> Result<i32, String> {
    let name = positional(&context.arguments, &[])
        .ok_or_else(|| "cluster workspace remove requires a workspace name".to_string())?
        .to_string();
    let mut client = ServiceCallerDispatchClient::new_async(context);
    let removed = cluster_workspace_command_v2::client::remove(&mut client, name.clone())
        .await
        .map_err(|error| format!("removing workspace '{name}' failed: {error}"))?
        .map_err(|error| describe(&error, &name))?;
    switchy_process::println!("Removed workspace '{name}'.");
    if let Some(node) = removed.unconfirmed_node {
        switchy_process::println!(
            "'{node}' never confirmed whether it started the program. If it did, the program still runs there."
        );
    }
    Ok(EXIT_OK)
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
