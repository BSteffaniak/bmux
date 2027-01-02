#![allow(clippy::wildcard_imports)] // Private domain modules share crate-private models.

use super::*;
use bmux_connections_plugin_api::peer_pairing_commands;
use bmux_plugin::ServiceCaller;

pub async fn run_cluster_init(context: &NativeCommandContext) -> Result<i32, String> {
    let endpoint = option_value(&context.arguments, "--endpoint").map(ToString::to_string);
    let mut client = bmux_plugin::ServiceCallerDispatchClient::new_async(context);
    let identity =
        bmux_cluster_plugin_api::cluster_command::client::init(&mut client, endpoint.clone(), None)
            .await
            .map_err(|error| format!("cluster init service dispatch failed: {error}"))?;
    switchy_process::println!(
        "cluster initialized: cluster_id={} node_id={} public_key={}",
        identity.cluster_id.as_deref().unwrap_or("-"),
        identity.node_id,
        identity.public_key
    );
    Ok(EXIT_OK)
}

pub async fn run_cluster_enrollment_token_create(
    context: &NativeCommandContext,
) -> Result<i32, String> {
    let endpoint = option_value(&context.arguments, "--endpoint").ok_or_else(|| {
        "cluster enrollment-token create requires --endpoint <target>".to_string()
    })?;
    let ttl_ms = option_value(&context.arguments, "--ttl-ms")
        .map(|value| {
            value
                .parse::<u64>()
                .map_err(|error| format!("invalid --ttl-ms '{value}': {error}"))
        })
        .transpose()?;
    let capabilities = parse_enrollment_capabilities(&context.arguments)?;
    let mut client = bmux_plugin::ServiceCallerDispatchClient::new_async(context);
    let result = bmux_cluster_plugin_api::cluster_command::client::enrollment_token_create(
        &mut client,
        crate::ids::new_uuid().to_string(),
        endpoint.to_string(),
        ttl_ms,
        Some(capabilities),
    )
    .await
    .map_err(|error| format!("enrollment token service dispatch failed: {error}"))?;
    switchy_process::println!("{}", result.token);
    switchy_process::eprintln!("expires_at_unix_ms={}", result.expires_at_unix_ms);
    Ok(EXIT_OK)
}

pub async fn run_cluster_enrollment_list(context: &NativeCommandContext) -> Result<i32, String> {
    let mut client = bmux_plugin::ServiceCallerDispatchClient::new_async(context);
    let result = bmux_cluster_plugin_api::cluster_query::client::enrollments(&mut client)
        .await
        .map_err(|error| format!("enrollment listing service dispatch failed: {error}"))?;
    for enrollment in result.enrollments {
        switchy_process::println!(
            "{} request_id={} state={:?} expires_at_unix_ms={} consumed_by={}",
            enrollment.enrollment_id,
            enrollment.request_id,
            enrollment.state,
            enrollment.expires_at_unix_ms,
            enrollment.consumed_by.as_deref().unwrap_or("-")
        );
    }
    Ok(EXIT_OK)
}

pub async fn run_cluster_enrollment_revoke(context: &NativeCommandContext) -> Result<i32, String> {
    let enrollment_id = positional_argument(&context.arguments)
        .ok_or_else(|| "cluster enrollment revoke requires an enrollment ID".to_string())?;
    let mut client = bmux_plugin::ServiceCallerDispatchClient::new_async(context);
    let result = bmux_cluster_plugin_api::cluster_command::client::enrollment_revoke(
        &mut client,
        enrollment_id.to_string(),
    )
    .await
    .map_err(|error| format!("enrollment revocation service dispatch failed: {error}"))?;
    switchy_process::println!(
        "enrollment {} {}",
        result.enrollment_id,
        if result.revoked {
            "revoked"
        } else {
            "already-revoked"
        }
    );
    Ok(EXIT_OK)
}

pub async fn run_cluster_join(context: &NativeCommandContext) -> Result<i32, String> {
    let token_text = crate::onboarding::positional(
        &context.arguments,
        &["--issuer", "--endpoint", "--node-name"],
    )
    .ok_or_else(|| "cluster join requires an invite or an enrollment token".to_string())?;
    if crate::invite::is_invite(token_text) {
        return crate::onboarding::run_join_invite(context, token_text).await;
    }
    let token = decode_and_verify_enrollment_token(token_text, now_unix_ms())?;
    let issuer = option_value(&context.arguments, "--issuer")
        .unwrap_or(&token.claims.issuer_endpoint)
        .trim()
        .to_string();
    let endpoint = option_value(&context.arguments, "--endpoint")
        .map(ToString::to_string)
        .or(configured_consensus_endpoint(context.settings.as_ref())?);
    // Members trust this machine's transport when it records one.
    let transport = crate::member_trust::local_transport(context)
        .await
        .ok()
        .map(|(transport, _)| transport);
    let result = join_with_token(context, token_text, &issuer, endpoint, transport)
        .await
        .map_err(|error| error.to_string())?;
    switchy_process::println!(
        "joined cluster: cluster_id={} node_id={}",
        result.identity.cluster_id.as_deref().unwrap_or("-"),
        result.member.node_id
    );
    Ok(EXIT_OK)
}

/// Join through issuer `issuer` (a saved host) with enrollment token
/// `token_text`, advertising `endpoint` and `transport`: redeem on the
/// issuer, commit locally, and for a voter, authenticate and be promoted.
///
/// A leadership change can interrupt a voter's promotion after it started
/// (an election under load or a leader failure): the authorization the issuer
/// signed may then name a membership epoch that no longer exists. A join is
/// retry-safe with the same token, so it starts again from redemption, which
/// signs a fresh authorization against the current membership, for as long as
/// [`StartsOver`] allows.
pub async fn join_with_token(
    context: &NativeCommandContext,
    token_text: &str,
    issuer: &str,
    endpoint: Option<String>,
    transport: Option<MemberTransport>,
) -> Result<ClusterJoinResult, JoinError> {
    let mut starts_over = StartsOver::new();
    let mut adopted = false;
    loop {
        match join_once(
            context,
            token_text,
            issuer,
            endpoint.clone(),
            transport.clone(),
        )
        .await
        {
            Err(JoinFailure::LeadershipChanged(reason)) if starts_over.allowed() => {
                switchy_log::info!(%reason, attempt = starts_over.attempt, "the voters or their leader changed during the voter promotion; joining again");
                starts_over.wait("joining").await;
                adopted = true;
            }
            Err(JoinFailure::Failed(reason)) if !adopted => return Err(JoinError::Failed(reason)),
            Err(
                JoinFailure::LeadershipChanged(reason)
                | JoinFailure::Unfinished(reason)
                | JoinFailure::Failed(reason),
            ) => return Err(JoinError::Unfinished(reason)),
            Ok(result) => return Ok(result),
        }
    }
}

/// Whether a join or a leave that a leadership change interrupted starts over.
///
/// On a slow or lossy line a cluster may elect every few seconds, about as long as one attempt
/// takes: each still has a fair chance, so a count of them says little. It goes on for
/// [`Self::FOR`] instead, and at least [`Self::ATTEMPTS`] times however long those took.
struct StartsOver {
    attempt: u32,
    until: bmux_plugin_sdk::rt::time::Instant,
}

impl StartsOver {
    const ATTEMPTS: u32 = 3;
    const FOR: std::time::Duration = std::time::Duration::from_mins(1);
    /// Before each attempt after those, so that one that is refused at once asks in no hurry.
    const PAUSE: std::time::Duration = std::time::Duration::from_secs(1);

    fn new() -> Self {
        Self {
            attempt: 1,
            until: bmux_plugin_sdk::rt::time::Instant::now() + Self::FOR,
        }
    }

    fn allowed(&self) -> bool {
        self.attempt < Self::ATTEMPTS || bmux_plugin_sdk::rt::time::Instant::now() < self.until
    }

    /// Wait for the next attempt, and say on standard error, once, why this takes longer.
    async fn wait(&mut self, doing: &str) {
        if self.attempt == 1 {
            switchy_process::eprintln!(
                "The cluster is choosing a new leader; still {doing}, which can take a minute..."
            );
        }
        if self.attempt >= Self::ATTEMPTS {
            bmux_plugin_sdk::rt::time::sleep(Self::PAUSE).await;
        }
        self.attempt += 1;
    }
}

/// Why a join did not succeed.
#[derive(Debug)]
pub enum JoinError {
    /// This machine is no part of the cluster.
    Failed(String),
    /// This machine recorded the cluster as its own, but was not seen to become a member. The
    /// voter change that makes it one may be proposed all the same, and then the cluster may
    /// need this machine for its quorum: neither side may forget the other.
    Unfinished(String),
}

impl std::fmt::Display for JoinError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failed(reason) => formatter.write_str(reason),
            Self::Unfinished(reason) => write!(
                formatter,
                "{reason}; this machine has not finished joining: run the same command again, \
                 with a new invite if this one expired"
            ),
        }
    }
}

/// Why one join attempt failed.
enum JoinFailure {
    /// The promotion met a leadership change; a fresh attempt may finish it.
    LeadershipChanged(String),
    /// It failed once this machine had recorded the cluster (see [`JoinError::Unfinished`]).
    Unfinished(String),
    Failed(String),
}

impl From<String> for JoinFailure {
    fn from(reason: String) -> Self {
        Self::Failed(reason)
    }
}

impl From<&str> for JoinFailure {
    fn from(reason: &str) -> Self {
        Self::Failed(reason.to_string())
    }
}

#[allow(clippy::too_many_lines)]
async fn join_once(
    context: &NativeCommandContext,
    token_text: &str,
    issuer: &str,
    endpoint: Option<String>,
    transport: Option<MemberTransport>,
) -> Result<ClusterJoinResult, JoinFailure> {
    let token = decode_and_verify_enrollment_token(token_text, now_unix_ms())?;
    let issuer = issuer.trim();
    if issuer.is_empty() {
        return Err("cluster join requires a non-empty issuer endpoint".into());
    }
    if token.claims.capabilities.consensus_role == ClusterConsensusRole::Voter
        && endpoint.as_deref().map(str::trim).is_none_or(str::is_empty)
    {
        return Err(
            "voter join requires --endpoint or plugins.settings.\"bmux.cluster\".consensus_endpoint"
                .into(),
        );
    }
    let mut local = bmux_plugin::ServiceCallerDispatchClient::new_async(context);
    let identity = bmux_cluster_plugin_api::cluster_query::client::identity(&mut local)
        .await
        .map_err(|error| format!("local identity service dispatch failed: {error}"))?;
    let possession_signature = create_enrollment_possession_proof(
        context,
        &token,
        endpoint.clone(),
        transport.clone(),
        &identity.protocol,
    )?;

    let mut remote = endpoint::EndpointDispatchClient::new(context, issuer);
    let enrollment = bmux_cluster_plugin_api::cluster_command::client::redeem_enrollment(
        &mut remote,
        token_text.to_string(),
        identity.node_id,
        identity.public_key,
        endpoint,
        transport,
        identity.protocol,
        possession_signature,
    )
    .await
    .map_err(|error| format!("remote enrollment redemption failed: {error}"))?;

    let joining_voter =
        enrollment.member.capabilities.consensus_role == ClusterConsensusRole::Voter;
    let prospective_members = enrollment.members.clone();
    // Only the currently committed issuer can authorize a new voter. A joining
    // node's possession proof is not authority to promote itself.
    let add_authorization = enrollment.voter_authorization.clone();
    if joining_voter && add_authorization.is_none() {
        return Err(
            "issuer lacks voter authorization v2; upgrade cluster peers before joining".into(),
        );
    }

    let mut local = bmux_plugin::ServiceCallerDispatchClient::new_async(context);
    let result = bmux_cluster_plugin_api::cluster_command::client::join(
        &mut local,
        token_text.to_string(),
        issuer.to_string(),
        enrollment,
    )
    .await
    .map_err(|error| format!("local cluster join commit failed: {error}"))?;
    if joining_voter {
        endpoint::mutually_authenticate_endpoint(
            context,
            issuer,
            &result.member.node_id,
            &result.identity.node_id,
        )
        .await
        .map_err(|error| {
            JoinFailure::Unfinished(format!(
                "pre-promotion mutual peer authentication failed: {error}"
            ))
        })?;
        let mut remote =
            endpoint::EndpointDispatchClient::for_membership_transition(context, issuer);
        bmux_cluster_plugin_api::cluster_command::client::consensus_reconcile_members(
            &mut remote,
            prospective_members,
            add_authorization.expect("voter authorization is present"),
        )
        .await
        .map_err(|error| {
            let reason = format!("joining voter promotion failed: {error}");
            // The issuer reports the interruption by its service error code.
            if reason.contains(crate::VOTER_CHANGE_LEADERSHIP_CHANGED) {
                JoinFailure::LeadershipChanged(reason)
            } else {
                JoinFailure::Unfinished(reason)
            }
        })?;
    }
    let authenticated = endpoint::mutually_authenticate_endpoint(
        context,
        issuer,
        &result.member.node_id,
        &result.identity.node_id,
    )
    .await
    .map_err(|error| {
        JoinFailure::Unfinished(format!(
            "post-join mutual peer authentication failed: {error}"
        ))
    })?;
    if authenticated.node_id != result.member.node_id {
        return Err(JoinFailure::Unfinished(
            "post-join peer authentication returned the wrong claimant".into(),
        ));
    }
    // A voter needs its pending join until its own copy of the cluster's state names it, which
    // the leader sends it after this: its runtime clears it then.
    if !joining_voter {
        clear_pending_join(context).map_err(JoinFailure::Unfinished)?;
    }
    Ok(result)
}

/// How long a membership read waits for an election in progress to settle.
const MEMBERSHIP_ELECTION_WAIT: std::time::Duration = std::time::Duration::from_secs(15);

async fn read_authoritative_members(
    context: &(impl ServiceCaller + Sync),
) -> Result<ClusterMemberList, String> {
    let mut client = bmux_plugin::ServiceCallerDispatchClient::new_async(context);
    async {
        // Wait out an election in progress (a voter that knows no leader yet)
        // rather than failing a read that would succeed moments later. Any other
        // answer is final: a known leader elsewhere, or `RuntimeUnavailable`,
        // which a process without the consensus runtime always answers.
        let deadline = bmux_plugin_sdk::rt::time::Instant::now() + MEMBERSHIP_ELECTION_WAIT;
        loop {
            let result = bmux_cluster_plugin_api::cluster_control_state::client::read_linearizable(
                &mut client,
            )
            .await;
            let electing = matches!(
                result,
                Ok(Err(
                    bmux_cluster_plugin_api::cluster_types::ControlServiceError::NotLeader {
                        leader_node_id: None,
                        ..
                    }
                ))
            );
            if !electing || bmux_plugin_sdk::rt::time::Instant::now() >= deadline {
                return result;
            }
            bmux_plugin_sdk::rt::time::sleep(std::time::Duration::from_millis(200)).await;
        }
    }
    .await
    .map_err(|error| format!("replicated membership dispatch failed: {error}"))?
    .map(|view| ClusterMemberList {
        cluster_id: Some(view.cluster_id),
        membership_epoch: view.membership_epoch,
        members: view.members,
    })
    .or_else(|error| {
        let local = list_members(context)?;
        let identity = current_node_identity(context)?;
        let observer_cache = identity.capabilities.is_some_and(|capabilities| {
            capabilities.consensus_role == ClusterConsensusRole::ObserverEdge
        });
        if local.cluster_id.is_none() || observer_cache {
            Ok(local)
        } else {
            Err(format!("replicated membership read failed: {error:?}"))
        }
    })
}

/// A member that is asked to take another one out of the cluster.
struct LeaveIssuer<'a> {
    node_id: &'a str,
    endpoint: &'a str,
}

/// The member that accepts the leave of `leaving`: the one that enrolled it while that is
/// active, as any other may be asked. None when no other member is left.
fn leave_through<'a>(
    members: &'a [ClusterMember],
    leaving: &str,
    enrolled_by: &str,
) -> Option<LeaveIssuer<'a>> {
    members
        .iter()
        .filter(|member| member.state == ClusterMemberState::Active && member.node_id != leaving)
        .filter_map(|member| {
            Some(LeaveIssuer {
                node_id: &member.node_id,
                endpoint: member.endpoint.as_deref()?,
            })
        })
        .min_by_key(|issuer| issuer.endpoint != enrolled_by)
}

pub async fn run_cluster_leave(context: &NativeCommandContext) -> Result<i32, String> {
    let mut local = bmux_plugin::ServiceCallerDispatchClient::new_async(context);
    let prepared = bmux_cluster_plugin_api::cluster_command::client::leave_prepare(&mut local)
        .await
        .map_err(|error| format!("cluster leave prepare failed: {error}"))?;
    let mut starts_over = StartsOver::new();
    loop {
        match leave_prepared(context, &prepared).await {
            // The authorization to remove it names a membership epoch that may be gone.
            Err(reason)
                if starts_over.allowed()
                    && reason.contains(crate::VOTER_CHANGE_LEADERSHIP_CHANGED) =>
            {
                switchy_log::info!(%reason, attempt = starts_over.attempt, "a leadership change interrupted leaving; asking again");
                starts_over.wait("leaving").await;
            }
            left => return left,
        }
    }
}

/// Have the members take this machine out of the cluster as `prepared` asks, and forget it here.
async fn leave_prepared(
    context: &(impl ServiceCaller + Sync),
    prepared: &ClusterLeaveRequest,
) -> Result<i32, String> {
    // The members answer one that left no more, when the leave was interrupted and is asked
    // for again: they still say so to a request to remove it.
    let (committed, unanswered) = match read_authoritative_members(context).await {
        Ok(committed) => (committed, None),
        Err(error) => (list_members(context)?, Some(error)),
    };
    let epoch = committed.membership_epoch.as_deref();
    let membership = committed.members;
    if unanswered.is_none()
        && membership.iter().any(|member| {
            member.node_id == prepared.node_id && member.state != ClusterMemberState::Active
        })
    {
        return finish_cluster_leave(context, prepared.leave_id.clone()).await;
    }
    let cluster_id = membership
        .first()
        .map(|member| member.cluster_id.as_str())
        .ok_or_else(|| "cluster membership is empty".to_string())?;
    let local_identity = load_node_identity(context)?
        .ok_or_else(|| "local node identity is not initialized".to_string())?;
    let active_voter_count = membership
        .iter()
        .filter(|member| {
            member.state == ClusterMemberState::Active
                && member.capabilities.consensus_role == ClusterConsensusRole::Voter
        })
        .count();
    let departing_voter = membership
        .iter()
        .find(|member| member.node_id == prepared.node_id)
        .is_some_and(|member| {
            member.state == ClusterMemberState::Active
                && member.capabilities.consensus_role == ClusterConsensusRole::Voter
                && active_voter_count > 1
        });

    let remove_authorization = if departing_voter {
        Some(consensus_membership::authorize_voter_change(
            cluster_id,
            bmux_cluster_plugin_api::cluster_types::ConsensusVoterChangeAction::Remove,
            &prepared.node_id,
            &local_identity,
            epoch
                .or_else(|| unanswered.is_some().then_some("unknown"))
                .ok_or("committed membership epoch unavailable")?,
            &membership,
            &consensus_membership::removal_plan(&membership, &prepared.node_id, &prepared.node_id)?,
        )?)
    } else {
        None
    };

    let through = prepared
        .issuer_endpoint
        .as_deref()
        .and_then(|issuer| leave_through(&membership, &prepared.node_id, issuer));
    if let Some(unanswered) = unanswered {
        let has_left = match (through, &remove_authorization) {
            (Some(issuer), Some(authorization)) => {
                let mut remote = endpoint::EndpointDispatchClient::for_membership_transition(
                    context,
                    issuer.endpoint,
                );
                bmux_cluster_plugin_api::cluster_command::client::consensus_remove_voter(
                    &mut remote,
                    authorization.clone(),
                )
                .await
                .is_ok()
            }
            _ => false,
        };
        return if has_left || is_forgotten(context, &membership, &prepared.node_id).await {
            finish_cluster_leave(context, prepared.leave_id.clone()).await
        } else {
            Err(unanswered)
        };
    }
    if let Some(issuer) = through {
        leave_at(context, &issuer, prepared, remove_authorization).await?;
    } else {
        leave_here(context, prepared, remove_authorization).await?;
    }
    finish_cluster_leave(context, prepared.leave_id.clone()).await
}

/// Whether most other `members` refuse the connection of this machine, `leaving`. They trust
/// each other's for as long as they are members, and a while longer: a machine that asked to
/// leave, and hears that, did. One of them alone may have been told to refuse it.
async fn is_forgotten(
    context: &(impl ServiceCaller + Sync),
    members: &[ClusterMember],
    leaving: &str,
) -> bool {
    let mut client = bmux_plugin::ServiceCallerDispatchClient::new_async(context);
    let mut others = 0_usize;
    let mut refusing = 0_usize;
    for member in members {
        if member.state != ClusterMemberState::Active || member.node_id == leaving {
            continue;
        }
        others += 1;
        if let Some(endpoint) = member.endpoint.clone()
            && peer_pairing_commands::client::refused_by(&mut client, endpoint)
                .await
                .unwrap_or(false)
        {
            refusing += 1;
        }
    }
    refusing > others / 2
}

/// Have `issuer` take this machine out of the cluster.
///
/// The members are not read again here. An earlier attempt that a leadership change interrupted
/// may be finished by the next leader at any time, and out of the voters this machine hears of no
/// leader that could answer. The issuer still answers it then, and publishes what is left to.
async fn leave_at(
    context: &(impl ServiceCaller + Sync),
    issuer: &LeaveIssuer<'_>,
    prepared: &ClusterLeaveRequest,
    remove_authorization: Option<
        bmux_cluster_plugin_api::cluster_types::ConsensusVoterChangeAuthorization,
    >,
) -> Result<(), String> {
    let authenticated = endpoint::mutually_authenticate_endpoint(
        context,
        issuer.endpoint,
        &prepared.node_id,
        issuer.node_id,
    )
    .await
    .map_err(|error| format!("pre-leave mutual peer authentication failed: {error}"))?;
    if authenticated.node_id != prepared.node_id {
        return Err("pre-leave peer authentication returned the wrong claimant".to_string());
    }
    if let Some(authorization) = remove_authorization {
        let mut remote =
            endpoint::EndpointDispatchClient::for_membership_transition(context, issuer.endpoint);
        bmux_cluster_plugin_api::cluster_command::client::consensus_remove_voter(
            &mut remote,
            authorization,
        )
        .await
        .map_err(|error| format!("departing voter removal failed: {error}"))?;
    }
    // It may have to wait for the next leader, when this machine led.
    let mut remote =
        endpoint::EndpointDispatchClient::for_membership_transition(context, issuer.endpoint);
    bmux_cluster_plugin_api::cluster_command::client::accept_leave(
        &mut remote,
        prepared.leave_id.clone(),
        prepared.cluster_id.clone(),
        prepared.node_id.clone(),
        prepared.signature.clone(),
    )
    .await
    .map_err(|error| format!("remote leave acceptance failed: {error}"))?;
    Ok(())
}

/// Have this machine take itself out of the cluster, whose last member it is.
async fn leave_here(
    context: &(impl ServiceCaller + Sync),
    prepared: &ClusterLeaveRequest,
    remove_authorization: Option<
        bmux_cluster_plugin_api::cluster_types::ConsensusVoterChangeAuthorization,
    >,
) -> Result<(), String> {
    if let Some(authorization) = remove_authorization {
        let mut local = bmux_plugin::ServiceCallerDispatchClient::new_async(context);
        bmux_cluster_plugin_api::cluster_command::client::consensus_remove_voter(
            &mut local,
            authorization,
        )
        .await
        .map_err(|error| format!("departing voter removal failed: {error}"))?;
    }
    let mut local = bmux_plugin::ServiceCallerDispatchClient::new_async(context);
    bmux_cluster_plugin_api::cluster_command::client::accept_leave(
        &mut local,
        prepared.leave_id.clone(),
        prepared.cluster_id.clone(),
        prepared.node_id.clone(),
        prepared.signature.clone(),
    )
    .await
    .map_err(|error| format!("local leave acceptance failed: {error}"))?;
    Ok(())
}

/// Have this machine forget the cluster, whose members count it as left.
async fn finish_cluster_leave(
    context: &(impl ServiceCaller + Sync),
    leave_id: String,
) -> Result<i32, String> {
    let mut local = bmux_plugin::ServiceCallerDispatchClient::new_async(context);
    let result = bmux_cluster_plugin_api::cluster_command::client::leave(&mut local, leave_id)
        .await
        .map_err(|error| format!("cluster leave commit failed: {error}"))?;
    switchy_process::println!("left cluster: node_id={}", result.node_id);
    Ok(EXIT_OK)
}

pub async fn run_cluster_credential_rotate(context: &NativeCommandContext) -> Result<i32, String> {
    let mut local = bmux_plugin::ServiceCallerDispatchClient::new_async(context);
    let request =
        bmux_cluster_plugin_api::cluster_command::client::credential_rotate_prepare(&mut local)
            .await
            .map_err(|error| format!("credential rotation preparation failed: {error}"))?;
    let issuer = request.issuer_endpoint.as_deref().unwrap_or("local");
    let rotated = if issuer == "local" {
        bmux_cluster_plugin_api::cluster_command::client::credential_rotate_accept(
            &mut local, request,
        )
        .await
    } else {
        let mut remote = endpoint::EndpointDispatchClient::new(context, issuer);
        bmux_cluster_plugin_api::cluster_command::client::credential_rotate_accept(
            &mut remote,
            request,
        )
        .await
    }
    .map_err(|error| format!("credential rotation acceptance failed: {error}"))?;
    let mut local = bmux_plugin::ServiceCallerDispatchClient::new_async(context);
    let committed = bmux_cluster_plugin_api::cluster_command::client::credential_rotate_commit(
        &mut local,
        rotated.member,
    )
    .await
    .map_err(|error| format!("credential rotation commit failed: {error}"))?;
    switchy_process::println!(
        "credential rotated: node_id={} serial={}",
        committed.member.node_id,
        committed.member.credential_serial
    );
    Ok(EXIT_OK)
}

pub async fn run_cluster_member_revoke(context: &NativeCommandContext) -> Result<i32, String> {
    let node_id = positional_argument(&context.arguments)
        .ok_or_else(|| "cluster member revoke requires a node ID".to_string())?;
    let mut client = bmux_plugin::ServiceCallerDispatchClient::new_async(context);
    let result = bmux_cluster_plugin_api::cluster_command::client::member_revoke(
        &mut client,
        node_id.to_string(),
    )
    .await
    .map_err(|error| format!("member revocation failed: {error}"))?;
    switchy_process::println!("member revoked: node_id={}", result.member.node_id);
    Ok(EXIT_OK)
}

pub async fn run_cluster_members(context: &NativeCommandContext) -> Result<i32, String> {
    let result = read_authoritative_members(context).await?;
    switchy_process::println!(
        "cluster {}",
        result.cluster_id.as_deref().unwrap_or("not-initialized")
    );
    for member in result.members {
        switchy_process::println!(
            "  {} state={:?} role={:?} worker={} ingress={} endpoint={}",
            member.node_id,
            member.state,
            member.capabilities.consensus_role,
            member.capabilities.worker,
            member.capabilities.ingress,
            member.endpoint.as_deref().unwrap_or("-")
        );
    }
    Ok(EXIT_OK)
}

pub fn parse_enrollment_capabilities(
    arguments: &[String],
) -> Result<ClusterNodeCapabilities, String> {
    let consensus_role = match option_value(arguments, "--role").unwrap_or("observer-edge") {
        "voter" => ClusterConsensusRole::Voter,
        "observer-edge" | "observer" | "edge" => ClusterConsensusRole::ObserverEdge,
        value => {
            return Err(format!(
                "invalid --role '{value}'; expected voter or observer-edge"
            ));
        }
    };
    let worker = boolean_capability_flag(arguments, "--worker", "--no-worker", true)?;
    let ingress = boolean_capability_flag(arguments, "--ingress", "--no-ingress", false)?;
    Ok(ClusterNodeCapabilities {
        consensus_role,
        worker,
        ingress,
    })
}

fn boolean_capability_flag(
    arguments: &[String],
    enabled: &str,
    disabled: &str,
    default: bool,
) -> Result<bool, String> {
    let has_enabled = arguments.iter().any(|argument| argument == enabled);
    let has_disabled = arguments.iter().any(|argument| argument == disabled);
    if has_enabled && has_disabled {
        return Err(format!("{enabled} conflicts with {disabled}"));
    }
    Ok(if has_enabled {
        true
    } else if has_disabled {
        false
    } else {
        default
    })
}

fn option_value<'a>(arguments: &'a [String], flag: &str) -> Option<&'a str> {
    arguments
        .iter()
        .position(|argument| argument == flag)
        .and_then(|index| arguments.get(index + 1))
        .map(String::as_str)
}

pub async fn run_cluster_hosts(context: &NativeCommandContext) -> Result<i32, String> {
    let inventory = load_cluster_inventory(context).await?;
    let selected = positional_argument(&context.arguments);

    if inventory.clusters.is_empty() {
        switchy_process::println!(
            "no clusters configured in [plugins.settings.\"bmux.cluster\"].clusters"
        );
        return Ok(EXIT_OK);
    }

    if let Some(cluster_name) = selected {
        let hosts = inventory
            .clusters
            .get(cluster_name)
            .ok_or_else(|| format!("unknown cluster '{cluster_name}'"))?;
        switchy_process::println!("cluster {cluster_name}");
        print_cluster_targets(hosts, &inventory.saved_hosts);
        return Ok(EXIT_OK);
    }

    for (cluster_name, hosts) in &inventory.clusters {
        switchy_process::println!("cluster {cluster_name}");
        print_cluster_targets(hosts, &inventory.saved_hosts);
    }

    Ok(EXIT_OK)
}

pub async fn run_cluster_status(context: &NativeCommandContext) -> Result<i32, String> {
    if load_cluster_id(context)?.is_some() {
        return run_membership_diagnostics(context, false).await;
    }
    let statuses = collect_statuses(context, HealthProbe::Test).await?;
    print_status_summary(&statuses, "status");
    Ok(EXIT_OK)
}

pub async fn run_cluster_doctor(context: &NativeCommandContext) -> Result<i32, String> {
    if load_cluster_id(context)?.is_some() {
        return run_membership_diagnostics(context, true).await;
    }
    let statuses = collect_statuses(context, HealthProbe::Doctor).await?;
    print_status_summary(&statuses, "doctor");
    Ok(
        if statuses
            .iter()
            .all(|entry| matches!(entry.state, ClusterHostState::Ready))
        {
            EXIT_OK
        } else {
            1
        },
    )
}

async fn run_membership_diagnostics(
    context: &NativeCommandContext,
    doctor: bool,
) -> Result<i32, String> {
    let mut local = bmux_plugin::ServiceCallerDispatchClient::new_async(context);
    let mut status = bmux_cluster_plugin_api::cluster_query::client::membership_status(&mut local)
        .await
        .map_err(|error| format!("membership status service dispatch failed: {error}"))?;
    if doctor {
        let local_node_id = status.identity.node_id.clone();
        status.members = async {
            let mut probed = Vec::with_capacity(status.members.len());
            for member in status.members {
                probed.push(
                    endpoint::probe_member_status(context, &local_node_id, member, None).await,
                );
            }
            probed
        }
        .await;
    }
    switchy_process::println!(
        "cluster {} identity cluster_id={} node_id={} role={} worker={} ingress={}",
        if doctor { "doctor" } else { "status" },
        status.identity.cluster_id.as_deref().unwrap_or("-"),
        status.identity.node_id,
        status.identity.capabilities.as_ref().map_or_else(
            || "-".to_string(),
            |capabilities| { format!("{:?}", capabilities.consensus_role) }
        ),
        status
            .identity
            .capabilities
            .as_ref()
            .is_some_and(|capabilities| capabilities.worker),
        status
            .identity
            .capabilities
            .as_ref()
            .is_some_and(|capabilities| capabilities.ingress),
    );
    for member in &status.members {
        switchy_process::println!(
            "  {} state={:?} liveness={:?} reachable={} compatible={} trusted={} role={:?} worker={} ingress={} endpoint={} reason={}",
            member.member.node_id,
            member.member.state,
            member.liveness,
            member
                .reachable
                .map_or_else(|| "unknown".to_string(), |value| value.to_string()),
            member.compatible,
            member.trusted,
            member.member.capabilities.consensus_role,
            member.member.capabilities.worker,
            member.member.capabilities.ingress,
            member.member.endpoint.as_deref().unwrap_or("-"),
            member.reason.as_deref().unwrap_or("-"),
        );
    }
    match crate::member_trust::refused_members(context) {
        Ok(refused) => {
            for (node_id, device_key) in &refused {
                switchy_process::println!(
                    "  trust conflict: member {node_id} is not trusted here: its device {} was revoked with `bmux remote revoke`. Remove it from the cluster with `bmux cluster member revoke {node_id}`, or pair it again to trust it.",
                    &device_key[..device_key.len().min(12)]
                );
            }
        }
        Err(error) => switchy_process::println!("  trust: unknown ({error})"),
    }
    Ok(
        if doctor
            && status.members.iter().any(|member| {
                member.member.state == ClusterMemberState::Active
                    && !matches!(
                        member.liveness,
                        MemberLivenessState::Local | MemberLivenessState::Reachable
                    )
            })
        {
            1
        } else {
            EXIT_OK
        },
    )
}

/// The refusal of `--on-failure prompt` where no attachment can ask.
pub const PROMPT_NEEDS_ATTACHMENT: &str = "--on-failure prompt asks in an attachment: run this command from one (a keybinding or the command palette), or choose --on-failure abort|continue";

/// `cluster up` outside an attachment: the launch runs before the command
/// returns, and its summary is printed.
pub async fn run_cluster_up(context: &NativeCommandContext) -> Result<i32, String> {
    let inventory = load_cluster_inventory(context).await?;
    let args = parse_cluster_up_args(&context.arguments)?;
    if args.on_failure == RetryFailurePolicy::Prompt {
        return Err(PROMPT_NEEDS_ATTACHMENT.to_string());
    }
    let result = execute_cluster_up(context, None, &inventory, args.clone()).await?;

    print_cluster_up_summary(&args.cluster, &result.session_id, &result.statuses);
    let launched_count = result
        .statuses
        .iter()
        .filter(|entry| entry.pane_id.is_some())
        .count();

    Ok(if launched_count > 0 { EXIT_OK } else { 1 })
}

/// A launch an attachment started: it runs after its command returned, on a
/// task of the attachment's kept activation, and asks through that
/// activation's prompt port under `--on-failure prompt`.
pub enum AttachedLaunchJob {
    Up {
        inventory: ClusterInventory,
        args: ClusterUpArgs,
    },
    PaneRetry {
        args: ClusterPaneRetryArgs,
    },
}

impl AttachedLaunchJob {
    /// The job of `context`'s command, with everything it needs from the
    /// command's own route gathered now.
    ///
    /// # Errors
    /// Invalid arguments or an unreadable cluster inventory.
    pub async fn plan(context: &NativeCommandContext) -> Result<Self, String> {
        if context.command == "cluster-up" {
            Ok(Self::Up {
                inventory: load_cluster_inventory(context).await?,
                args: parse_cluster_up_args(&context.arguments)?,
            })
        } else {
            Ok(Self::PaneRetry {
                args: parse_cluster_pane_retry_args(&context.arguments)?,
            })
        }
    }

    /// What the attachment shows once the command returned.
    #[must_use]
    pub fn started(&self) -> String {
        match self {
            Self::Up { args, .. } => format!("cluster up {}: launching", args.cluster),
            Self::PaneRetry { .. } => "cluster pane retry: probing".to_string(),
        }
    }

    /// Run the launch; the result is the line the attachment shows.
    pub async fn run(
        self,
        launch: &impl LaunchOps,
        prompts: &bmux_plugin::prompt::PromptPort,
    ) -> String {
        match self {
            Self::Up { inventory, args } => {
                let cluster = args.cluster.clone();
                match execute_cluster_up(launch, Some(prompts), &inventory, args).await {
                    Ok(result) => cluster_up_report(&cluster, &result.statuses),
                    Err(error) => format!("cluster up {cluster} failed: {error}"),
                }
            }
            Self::PaneRetry { args } => {
                match execute_cluster_pane_retry(launch, Some(prompts), &args).await {
                    Ok(result) => format!(
                        "cluster pane retry: {} relaunched as pane {}",
                        result.target, result.new_pane_id
                    ),
                    Err(error) => format!("cluster pane retry failed: {error}"),
                }
            }
        }
    }
}

/// One line for an attachment's status: each host's outcome.
fn cluster_up_report(cluster: &str, statuses: &[ClusterLaunchStatus]) -> String {
    let hosts: Vec<String> = statuses
        .iter()
        .map(|status| match (&status.state, &status.pane_id) {
            (ClusterHostState::Ready, Some(_)) => format!("{} launched", status.target),
            (ClusterHostState::Ready, None) => format!("{} ready", status.target),
            (ClusterHostState::Degraded, _) => format!(
                "{} degraded ({})",
                status.target,
                status.reason.as_deref().unwrap_or("unknown")
            ),
        })
        .collect();
    format!("cluster up {cluster}: {}", hosts.join(", "))
}

/// The action that shows `report` in the attachment that started a launch:
/// `cluster-report` records it as its command's status message.
#[must_use]
pub fn cluster_report_action(report: &str) -> String {
    let mut quoted = String::with_capacity(report.len() + 2);
    quoted.push('"');
    for ch in report.chars() {
        if matches!(ch, '"' | '\\') {
            quoted.push('\\');
        }
        if !ch.is_control() {
            quoted.push(ch);
        }
    }
    quoted.push('"');
    format!("plugin:bmux.cluster:cluster-report --message {quoted}")
}

/// `cluster-report --message M`: the line a launch an attachment started
/// reports.
#[must_use]
pub fn report_message(context: &NativeCommandContext) -> String {
    option_value(&context.arguments, "--message")
        .unwrap_or_default()
        .to_string()
}

pub fn run_cluster_events(context: &NativeCommandContext) -> Result<i32, String> {
    let args = parse_cluster_events_args(&context.arguments)?;
    let events = get_cluster_connection_events(context)?;
    let filtered = filter_cluster_events(events, &args);
    if matches!(args.format, ClusterEventsFormat::Json) {
        let json = serde_json::to_string_pretty(&filtered)
            .map_err(|error| format!("failed encoding cluster events as json: {error}"))?;
        switchy_process::println!("{json}");
        return Ok(EXIT_OK);
    }

    switchy_process::println!("cluster events");
    if filtered.is_empty() {
        switchy_process::println!("  (no events)");
        return Ok(EXIT_OK);
    }
    for event in filtered {
        switchy_process::println!(
            "  - ts={} state={} pane_id={} cluster={} target={} source={} message={}",
            event.ts_unix_ms,
            connection_state_label(event.state),
            event.pane_id.as_deref().unwrap_or("-"),
            event.cluster.as_deref().unwrap_or("-"),
            event.target.as_deref().unwrap_or("-"),
            event.source.as_deref().unwrap_or("-"),
            event.message
        );
    }
    Ok(EXIT_OK)
}

pub async fn run_cluster_pane_new(context: &NativeCommandContext) -> Result<i32, String> {
    let args = parse_cluster_pane_new_args(&context.arguments)?;
    let response = execute_cluster_pane_new(context, args).await?;

    switchy_process::println!(
        "cluster pane new: target={} pane_id={} session_id={}",
        response.target,
        response.new_pane_id,
        response.session_id
    );
    Ok(EXIT_OK)
}

/// `cluster pane retry` outside an attachment: the retry runs before the
/// command returns, and its summary is printed.
pub async fn run_cluster_pane_retry(context: &NativeCommandContext) -> Result<i32, String> {
    let args = parse_cluster_pane_retry_args(&context.arguments)?;
    if args.on_failure == RetryFailurePolicy::Prompt {
        return Err(PROMPT_NEEDS_ATTACHMENT.to_string());
    }
    let result = execute_cluster_pane_retry(context, None, &args).await?;

    switchy_process::println!(
        "cluster pane retry: target={} old_pane_id={} new_pane_id={} session_id={}",
        result.target,
        result.old_pane_id.as_deref().unwrap_or("unknown"),
        result.new_pane_id,
        result.session_id
    );
    Ok(EXIT_OK)
}

pub async fn run_cluster_pane_move(context: &NativeCommandContext) -> Result<i32, String> {
    let args = parse_cluster_pane_move_args(&context.arguments)?;
    let result = execute_cluster_pane_move(context, args).await?;

    switchy_process::println!(
        "cluster pane move: old_pane_id={} new_pane_id={} old_name={:?} new_target={} session_id={}",
        result.old_pane_id.as_deref().unwrap_or("unknown"),
        result.new_pane_id,
        result.old_name,
        result.target,
        result.session_id
    );
    Ok(EXIT_OK)
}

pub fn print_cluster_targets(targets: &[String], saved_hosts: &BTreeSet<String>) {
    if targets.is_empty() {
        switchy_process::println!("  (no hosts)");
        return;
    }
    for target in targets {
        let state = if saved_hosts.contains(target) {
            "saved_host"
        } else {
            "not_a_saved_host"
        };
        switchy_process::println!("  - {target} [{state}]");
    }
}

pub fn print_status_summary(statuses: &[ClusterHostStatus], mode: &str) {
    switchy_process::println!("cluster {mode}");
    for status in statuses {
        let state = match status.state {
            ClusterHostState::Ready => "ready",
            ClusterHostState::Degraded => "degraded",
        };
        if let Some(reason) = status.reason.as_deref() {
            switchy_process::println!(
                "  - cluster={} target={} state={} reason={}",
                status.cluster,
                status.target,
                state,
                reason
            );
        } else {
            switchy_process::println!(
                "  - cluster={} target={} state={}",
                status.cluster,
                status.target,
                state
            );
        }
    }
}

pub fn print_cluster_up_summary(cluster: &str, session_id: &str, statuses: &[ClusterLaunchStatus]) {
    switchy_process::println!("cluster up");
    switchy_process::println!("  cluster={cluster} session_id={session_id}");
    for status in statuses {
        let state = match status.state {
            ClusterHostState::Ready => {
                if status.pane_id.is_some() {
                    "launched"
                } else {
                    "ready"
                }
            }
            ClusterHostState::Degraded => "degraded",
        };
        if let Some(pane_id) = status.pane_id.as_deref() {
            switchy_process::println!(
                "  - target={} state={} pane_id={}",
                status.target,
                state,
                pane_id
            );
            continue;
        }
        if let Some(reason) = status.reason.as_deref() {
            switchy_process::println!(
                "  - target={} state={} reason={}",
                status.target,
                state,
                reason
            );
        } else {
            switchy_process::println!("  - target={} state={}", status.target, state);
        }
    }
}

pub fn positional_argument(arguments: &[String]) -> Option<&str> {
    arguments.iter().find_map(|argument| {
        if argument.starts_with('-') {
            None
        } else {
            Some(argument.as_str())
        }
    })
}

pub fn parse_cluster_up_args(arguments: &[String]) -> Result<ClusterUpArgs, String> {
    let mut positional = Vec::new();
    let mut hosts = Vec::new();
    let mut on_failure = RetryFailurePolicy::Continue;
    let mut retries = 0_u32;
    let mut index = 0;
    while index < arguments.len() {
        let argument = &arguments[index];
        if argument == "--host" || argument == "-h" {
            let value = arguments
                .get(index + 1)
                .ok_or_else(|| "--host requires a value".to_string())?;
            if !value.trim().is_empty() {
                hosts.push(value.trim().to_string());
            }
            index += 2;
            continue;
        }
        if let Some(value) = argument.strip_prefix("--host=") {
            if !value.trim().is_empty() {
                hosts.push(value.trim().to_string());
            }
            index += 1;
            continue;
        }
        if argument == "--on-failure" {
            let value = arguments
                .get(index + 1)
                .ok_or_else(|| "--on-failure requires a value".to_string())?;
            on_failure = parse_retry_failure_policy(value)?;
            index += 2;
            continue;
        }
        if let Some(value) = argument.strip_prefix("--on-failure=") {
            on_failure = parse_retry_failure_policy(value)?;
            index += 1;
            continue;
        }
        if argument == "--retries" {
            let value = arguments
                .get(index + 1)
                .ok_or_else(|| "--retries requires a value".to_string())?;
            retries = parse_retry_count(value)?;
            index += 2;
            continue;
        }
        if let Some(value) = argument.strip_prefix("--retries=") {
            retries = parse_retry_count(value)?;
            index += 1;
            continue;
        }
        if argument.starts_with('-') {
            index += 1;
            continue;
        }
        positional.push(argument.trim().to_string());
        index += 1;
    }

    let cluster = positional
        .first()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "cluster-up requires CLUSTER argument".to_string())?;
    for value in positional.iter().skip(1) {
        if !value.is_empty() {
            hosts.push(value.clone());
        }
    }

    Ok(ClusterUpArgs {
        cluster,
        hosts: dedupe_preserve_order(hosts),
        on_failure,
        retries,
    })
}

pub fn parse_cluster_pane_new_args(arguments: &[String]) -> Result<ClusterPaneNewArgs, String> {
    let mut host = None;
    let mut name = None;
    let mut positional = Vec::new();
    let mut index = 0;
    while index < arguments.len() {
        let argument = &arguments[index];
        if argument == "--host" || argument == "-h" {
            let value = arguments
                .get(index + 1)
                .ok_or_else(|| "--host requires a value".to_string())?;
            if !value.trim().is_empty() {
                host = Some(value.trim().to_string());
            }
            index += 2;
            continue;
        }
        if let Some(value) = argument.strip_prefix("--host=") {
            if !value.trim().is_empty() {
                host = Some(value.trim().to_string());
            }
            index += 1;
            continue;
        }
        if argument == "--name" || argument == "-n" {
            let value = arguments
                .get(index + 1)
                .ok_or_else(|| "--name requires a value".to_string())?;
            if !value.trim().is_empty() {
                name = Some(value.trim().to_string());
            }
            index += 2;
            continue;
        }
        if let Some(value) = argument.strip_prefix("--name=") {
            if !value.trim().is_empty() {
                name = Some(value.trim().to_string());
            }
            index += 1;
            continue;
        }
        if argument.starts_with('-') {
            index += 1;
            continue;
        }
        positional.push(argument.trim().to_string());
        index += 1;
    }

    if host.is_none() {
        host = positional.into_iter().find(|value| !value.is_empty());
    }

    let host = host.ok_or_else(|| "cluster-pane-new requires --host <TARGET>".to_string())?;
    Ok(ClusterPaneNewArgs { host, name })
}

pub fn parse_cluster_pane_retry_args(arguments: &[String]) -> Result<ClusterPaneRetryArgs, String> {
    let mut pane = None;
    let mut on_failure = RetryFailurePolicy::Abort;
    let mut retries = 0_u32;
    let mut positional = Vec::new();
    let mut index = 0;
    while index < arguments.len() {
        let argument = &arguments[index];
        if argument == "--pane" {
            let value = arguments
                .get(index + 1)
                .ok_or_else(|| "--pane requires a value".to_string())?;
            if !value.trim().is_empty() {
                pane = Some(value.trim().to_string());
            }
            index += 2;
            continue;
        }
        if let Some(value) = argument.strip_prefix("--pane=") {
            if !value.trim().is_empty() {
                pane = Some(value.trim().to_string());
            }
            index += 1;
            continue;
        }
        if argument == "--on-failure" {
            let value = arguments
                .get(index + 1)
                .ok_or_else(|| "--on-failure requires a value".to_string())?;
            on_failure = parse_retry_failure_policy(value)?;
            index += 2;
            continue;
        }
        if let Some(value) = argument.strip_prefix("--on-failure=") {
            on_failure = parse_retry_failure_policy(value)?;
            index += 1;
            continue;
        }
        if argument == "--retries" {
            let value = arguments
                .get(index + 1)
                .ok_or_else(|| "--retries requires a value".to_string())?;
            retries = parse_retry_count(value)?;
            index += 2;
            continue;
        }
        if let Some(value) = argument.strip_prefix("--retries=") {
            retries = parse_retry_count(value)?;
            index += 1;
            continue;
        }
        if argument.starts_with('-') {
            index += 1;
            continue;
        }
        positional.push(argument.trim().to_string());
        index += 1;
    }

    let raw = pane
        .or_else(|| positional.into_iter().find(|value| !value.is_empty()))
        .unwrap_or_else(|| "active".to_string());
    let pane = parse_pane_retry_ref(raw);
    Ok(ClusterPaneRetryArgs {
        pane,
        on_failure,
        retries,
    })
}

pub fn parse_retry_failure_policy(value: &str) -> Result<RetryFailurePolicy, String> {
    let normalized = value.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "abort" => Ok(RetryFailurePolicy::Abort),
        "continue" => Ok(RetryFailurePolicy::Continue),
        "prompt" => Ok(RetryFailurePolicy::Prompt),
        _ => Err(format!(
            "invalid --on-failure value '{value}' (expected: abort|continue|prompt)"
        )),
    }
}

pub fn parse_retry_count(value: &str) -> Result<u32, String> {
    value
        .trim()
        .parse::<u32>()
        .map_err(|_| format!("invalid --retries value '{value}' (expected non-negative integer)"))
}

pub fn parse_cluster_pane_move_args(arguments: &[String]) -> Result<ClusterPaneMoveArgs, String> {
    let mut pane = None;
    let mut host = None;
    let mut positional = Vec::new();
    let mut index = 0;
    while index < arguments.len() {
        let argument = &arguments[index];
        if argument == "--pane" {
            let value = arguments
                .get(index + 1)
                .ok_or_else(|| "--pane requires a value".to_string())?;
            if !value.trim().is_empty() {
                pane = Some(value.trim().to_string());
            }
            index += 2;
            continue;
        }
        if let Some(value) = argument.strip_prefix("--pane=") {
            if !value.trim().is_empty() {
                pane = Some(value.trim().to_string());
            }
            index += 1;
            continue;
        }
        if argument == "--host" {
            let value = arguments
                .get(index + 1)
                .ok_or_else(|| "--host requires a value".to_string())?;
            if !value.trim().is_empty() {
                host = Some(value.trim().to_string());
            }
            index += 2;
            continue;
        }
        if let Some(value) = argument.strip_prefix("--host=") {
            if !value.trim().is_empty() {
                host = Some(value.trim().to_string());
            }
            index += 1;
            continue;
        }
        if argument.starts_with('-') {
            index += 1;
            continue;
        }
        positional.push(argument.trim().to_string());
        index += 1;
    }

    if host.is_none() {
        if positional.len() >= 2 {
            pane = pane.or_else(|| positional.first().cloned());
            host = positional.get(1).cloned();
        } else if positional.len() == 1 {
            host = positional.first().cloned();
        }
    } else if pane.is_none() {
        pane = positional.first().cloned();
    }

    let host = host
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| "cluster-pane-move requires --host <TARGET>".to_string())?;
    let raw_pane = pane
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "active".to_string());
    let pane = parse_pane_retry_ref(raw_pane);

    Ok(ClusterPaneMoveArgs { pane, host })
}

#[cfg(all(test, unix))]
mod tests;
