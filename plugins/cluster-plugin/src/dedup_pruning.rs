//! The leader forgets finished commands past their retry window (ADR-0008: at least 24 hours,
//! without unbounded growth).

use crate::consensus_runtime::ConsensusNode;
use bmux_cluster_plugin_api::cluster_types::{
    CommandId, ControlCommand, ControlCommandRequest, ControlServiceError,
};
use std::time::Duration;

const PRUNE_INTERVAL: Duration = Duration::from_mins(10);
pub const RETENTION_MS: u64 = 24 * 60 * 60 * 1_000;
const PRINCIPAL: &str = "principal:bmux-cluster-maintenance";

/// Prunes on a schedule while `node` leads; ends when it stops. Every node runs this, so the
/// next leader carries on.
pub async fn run(node: ConsensusNode) {
    let mut status = node.status_watch();
    let mut stopped = std::pin::pin!(async { while status.changed().await.is_ok() {} });
    loop {
        switchy_async::select! {
            () = &mut stopped => return,
            () = bmux_plugin_sdk::rt::time::sleep(PRUNE_INTERVAL) => {}
        }
        match prune(&node, crate::now_unix_ms()).await {
            Ok(None) => {}
            Ok(Some(cutoff_unix_ms)) => {
                switchy_log::info!(cutoff_unix_ms, "pruned finished control commands");
            }
            Err(error) => {
                switchy_log::warn!(?error, "pruning finished control commands deferred");
            }
        }
    }
}

/// Prunes once if `node` leads and there is something to prune; returns the cutoff.
///
/// # Errors
///
/// Returns leader, quorum, or runtime failures; pruning again later is safe.
pub async fn prune(node: &ConsensusNode, now_ms: u64) -> Result<Option<u64>, ControlServiceError> {
    if !node.is_leader() {
        return Ok(None);
    }
    let Some(cutoff) =
        node.with_applied(|state| state.dedup_prune_cutoff(now_ms.saturating_sub(RETENTION_MS)))
    else {
        return Ok(None);
    };
    node.mutate(ControlCommand {
        schema_version: crate::control_state::CONTROL_SCHEMA_VERSION,
        principal_id: PRINCIPAL.to_string(),
        command_id: CommandId {
            value: crate::ids::new_uuid(),
        },
        issued_at_unix_ms: now_ms,
        request: ControlCommandRequest::PruneDedup {
            completed_before_unix_ms: cutoff,
        },
    })
    .await?;
    Ok(Some(cutoff))
}

// The consensus runtime's test nodes stage snapshots, which is Unix only.
#[cfg(all(test, unix))]
mod tests;
