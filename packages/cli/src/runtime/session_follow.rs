use bmux_error::{Context, Result};
use bmux_pane_runtime_plugin_api::attach_detach_clients_v1;
use bmux_session_models::SessionSelector;
use bmux_session_terminal::DetachRequest;
use switchy_uuid::Uuid;

use super::{ConnectionContext, ConnectionPolicyScope, connect_with_context};

/// `bmux detach`: the server detaches the attached client this command acts on
/// (or the others), never this command's own connection.
pub(super) async fn run_session_detach(
    request: &DetachRequest,
    connection_context: ConnectionContext<'_>,
) -> Result<u8> {
    let mut client = connect_with_context(
        ConnectionPolicyScope::Normal,
        "bmux-cli-detach",
        connection_context,
    )
    .await?;
    let outcome = attach_detach_clients_v1::client::detach_clients(
        &mut client,
        request.client,
        calling_pane(),
        request.others,
    )
    .await
    .map_err(|error| {
        if error.is_service_absent() {
            bmux_error::err!("the running server is older than this command; restart it")
        } else {
            bmux_error::err!("detach failed: {error}")
        }
    })?
    .map_err(|reason| bmux_error::err!("detach failed: {reason}"))?;
    let incomplete = !outcome.refused.is_empty() || !outcome.failed.is_empty();
    if outcome.detached.is_empty() && !incomplete {
        switchy_process::println!("no other attached clients");
    }
    for client in &outcome.detached {
        switchy_process::println!("detached client {client}");
    }
    for client in outcome.refused {
        switchy_process::eprintln!("client {client} may not detach");
    }
    for failure in outcome.failed {
        switchy_process::eprintln!(
            "detaching client {} failed: {}",
            failure.client_id,
            failure.reason
        );
    }
    Ok(u8::from(incomplete))
}

/// The pane this command runs in, if it runs in one.
fn calling_pane() -> Option<Uuid> {
    switchy_env::var("BMUX_PANE_ID").ok()?.parse().ok()
}

pub(super) fn parse_session_selector(target: &str) -> SessionSelector {
    Uuid::parse_str(target).map_or_else(
        |_| SessionSelector::ByName(target.to_string()),
        SessionSelector::ById,
    )
}

pub(super) fn parse_uuid_value(value: &str, label: &str) -> Result<Uuid> {
    Uuid::parse_str(value).with_context(|| format!("{label} must be a UUID, got '{value}'"))
}
