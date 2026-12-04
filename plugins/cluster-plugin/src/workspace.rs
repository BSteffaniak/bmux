#![allow(clippy::wildcard_imports)] // Private domain modules share crate-private models.

use super::*;

#[derive(Debug, Clone)]
pub struct ClusterUpArgs {
    pub cluster: String,
    pub hosts: Vec<String>,
    pub on_failure: RetryFailurePolicy,
    pub retries: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClusterUpExecution {
    pub session_id: String,
    pub statuses: Vec<ClusterLaunchStatus>,
}

#[derive(Debug, Clone)]
pub struct ClusterLaunchOutcome {
    pub pane_id: String,
    pub degraded_reason: Option<String>,
}

/// `prompts` asks a person under the prompt failure policy.
pub async fn execute_cluster_up(
    caller: &impl LaunchOps,
    prompts: Option<&bmux_plugin::prompt::PromptPort>,
    inventory: &ClusterInventory,
    args: ClusterUpArgs,
) -> Result<ClusterUpExecution, String> {
    let configured_hosts = inventory
        .clusters
        .get(&args.cluster)
        .ok_or_else(|| format!("unknown cluster '{}'", args.cluster))?;

    let selected_hosts = if args.hosts.is_empty() {
        configured_hosts.clone()
    } else {
        dedupe_preserve_order(args.hosts)
    };
    if selected_hosts.is_empty() {
        return Err(format!(
            "cluster '{}' does not contain any hosts",
            args.cluster
        ));
    }

    let mut statuses =
        build_cluster_launch_statuses(caller, &selected_hosts, &inventory.saved_hosts).await;

    let session_name = format!("cluster-{}", args.cluster);
    let session_selector = ensure_cluster_session(caller, &session_name).await?;
    let session_id_text = match &session_selector {
        SessionSelector::ById(id) => id.to_string(),
        SessionSelector::ByName(name) => name.clone(),
    };
    caller
        .session_select(&SessionSelectRequest {
            selector: session_selector.clone(),
        })
        .await
        .map_err(|error| format!("failed selecting cluster session '{session_name}': {error}"))?;

    launch_ready_cluster_panes(
        caller,
        prompts,
        &session_selector,
        &args.cluster,
        args.on_failure,
        args.retries,
        &mut statuses,
    )
    .await?;

    Ok(ClusterUpExecution {
        session_id: session_id_text,
        statuses,
    })
}

pub async fn build_cluster_launch_statuses(
    caller: &impl LaunchOps,
    selected_hosts: &[String],
    saved_hosts: &BTreeSet<String>,
) -> Vec<ClusterLaunchStatus> {
    let mut statuses = Vec::new();
    for target in selected_hosts {
        if !saved_hosts.contains(target) {
            statuses.push(ClusterLaunchStatus {
                target: target.clone(),
                state: ClusterHostState::Degraded,
                reason: Some(crate::endpoint::not_a_saved_host(target)),
                pane_id: None,
            });
            continue;
        }
        match probe_launch_target(caller, target, HealthProbe::Test).await {
            Ok(()) => statuses.push(ClusterLaunchStatus {
                target: target.clone(),
                state: ClusterHostState::Ready,
                reason: None,
                pane_id: None,
            }),
            Err(error) => statuses.push(ClusterLaunchStatus {
                target: target.clone(),
                state: ClusterHostState::Degraded,
                reason: Some(error),
                pane_id: None,
            }),
        }
    }
    statuses
}

pub async fn launch_ready_cluster_panes(
    caller: &impl LaunchOps,
    prompts: Option<&bmux_plugin::prompt::PromptPort>,
    session_selector: &SessionSelector,
    cluster: &str,
    on_failure: RetryFailurePolicy,
    retries: u32,
    statuses: &mut [ClusterLaunchStatus],
) -> Result<(), String> {
    for status in statuses {
        if matches!(status.state, ClusterHostState::Degraded) {
            continue;
        }

        let target = status.target.clone();
        let mut retries_remaining = retries;
        loop {
            match launch_cluster_host(
                caller,
                prompts,
                session_selector,
                cluster,
                &target,
                on_failure,
                retries,
            )
            .await
            {
                Ok(outcome) => {
                    status.pane_id = Some(outcome.pane_id);
                    if let Some(reason) = outcome.degraded_reason {
                        status.state = ClusterHostState::Degraded;
                        status.reason = Some(reason);
                    } else {
                        status.state = ClusterHostState::Ready;
                        status.reason = None;
                    }
                    break;
                }
                Err(failure) => {
                    if retries_remaining > 0 {
                        retries_remaining -= 1;
                        continue;
                    }
                    match decide_failure_policy_action(on_failure, prompts, &target, &failure).await
                    {
                        RetryPromptDecision::Retry => {}
                        RetryPromptDecision::Continue => {
                            status.state = ClusterHostState::Degraded;
                            status.reason = Some(failure);
                            break;
                        }
                        RetryPromptDecision::Abort => return Err(failure),
                    }
                }
            }
        }
    }
    Ok(())
}

pub async fn launch_cluster_host(
    caller: &impl LaunchOps,
    prompts: Option<&bmux_plugin::prompt::PromptPort>,
    session_selector: &SessionSelector,
    cluster: &str,
    target: &str,
    on_failure: RetryFailurePolicy,
    retries: u32,
) -> Result<ClusterLaunchOutcome, String> {
    let response = caller
        .pane_launch(&PaneLaunchRequest {
            session: Some(session_selector.clone()),
            target: None,
            direction: PaneSplitDirection::Vertical,
            name: Some(format!("{cluster}:{target}")),
            command: PaneLaunchCommand {
                program: "bmux".to_string(),
                args: vec![
                    "connect".to_string(),
                    target.to_string(),
                    "--reconnect-forever".to_string(),
                ],
                cwd: None,
                env: BTreeMap::from([
                    ("BMUX_CLUSTER".to_string(), cluster.to_string()),
                    ("BMUX_CLUSTER_TARGET".to_string(), target.to_string()),
                ]),
            },
        })
        .await;
    let response = match response {
        Ok(response) => response,
        Err(error) => {
            let failure = format!("pane launch failed: {error}");
            let _ = append_cluster_connection_event(
                caller,
                ClusterConnectionEvent {
                    ts_unix_ms: now_unix_ms(),
                    pane_id: None,
                    cluster: Some(cluster.to_string()),
                    target: Some(target.to_string()),
                    source: Some("up".to_string()),
                    state: ClusterConnectionState::Failed,
                    message: failure.clone(),
                },
            );
            return Err(failure);
        }
    };

    let pane_id = response.id.to_string();
    let mut binding = ClusterPaneBinding {
        target: target.to_string(),
        cluster: Some(cluster.to_string()),
        source: "up".to_string(),
        state: ClusterConnectionState::Connecting,
        retry_count: 0,
        last_error: None,
        updated_at_unix_ms: now_unix_ms(),
    };
    if let Err(error) = set_cluster_pane_binding(caller, &pane_id, Some(&binding)) {
        let failure = format!("pane metadata write failed: {error}");
        let _ = append_cluster_connection_event(
            caller,
            ClusterConnectionEvent {
                ts_unix_ms: now_unix_ms(),
                pane_id: Some(pane_id),
                cluster: Some(cluster.to_string()),
                target: Some(target.to_string()),
                source: Some("up".to_string()),
                state: ClusterConnectionState::Failed,
                message: failure.clone(),
            },
        );
        return Err(failure);
    }

    let _ = append_cluster_connection_event(
        caller,
        ClusterConnectionEvent {
            ts_unix_ms: now_unix_ms(),
            pane_id: Some(pane_id.clone()),
            cluster: Some(cluster.to_string()),
            target: Some(target.to_string()),
            source: Some("up".to_string()),
            state: ClusterConnectionState::Connecting,
            message: "pane launched for cluster host".to_string(),
        },
    );
    let degraded_reason =
        verify_launched_binding(caller, prompts, &pane_id, &mut binding, on_failure, retries)
            .await?;
    Ok(ClusterLaunchOutcome {
        pane_id,
        degraded_reason,
    })
}

/// Probe `target` for a launch through its host.
pub async fn probe_launch_target(
    caller: &impl LaunchOps,
    target: &str,
    probe: HealthProbe,
) -> Result<(), String> {
    caller.probe_member(probe, target).await
}

pub async fn ensure_cluster_session(
    caller: &impl LaunchOps,
    session_name: &str,
) -> Result<SessionSelector, String> {
    let sessions = caller
        .session_list()
        .await
        .map_err(|error| format!("failed listing sessions: {error}"))?;
    if let Some(existing) = sessions
        .sessions
        .iter()
        .find(|session| session.name.as_deref() == Some(session_name))
    {
        return Ok(SessionSelector::ById(existing.id));
    }

    let created = caller
        .session_create(&SessionCreateRequest {
            name: Some(session_name.to_string()),
        })
        .await
        .map_err(|error| format!("failed creating cluster session '{session_name}': {error}"))?;
    Ok(SessionSelector::ById(created.id))
}
