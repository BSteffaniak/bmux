//! Generated providers of `attach-runtime-commands` and
//! `attach-viewport-owner-v1`.
//!
//! The pane runtime owns each client's attach stream: which session it
//! shows, whether its client may detach, and (from the host's connections
//! point) which clients are connected. It reports a client's stream to the
//! clients plugin. A client's selection belongs to the clients plugin: attach
//! commands reserve and commit it there, and the clients plugin applies what
//! a commit changes (the context the client shows, its session membership).
//! Sessions and contexts are read through their owners' typed services.

use super::owners;
use bmux_attach_token_state::{AttachGrant, AttachTokenValidationError};
use bmux_pane_runtime_plugin_api::attach_client_images_v1 as images_api;
use bmux_pane_runtime_plugin_api::attach_client_restrictions_v1 as restrictions_api;
use bmux_pane_runtime_plugin_api::attach_detach_clients_v1 as detach_api;
use bmux_pane_runtime_plugin_api::attach_runtime_commands::{
    self as api, AttachCommandError, AttachGrant as AttachGrantRecord,
    AttachOutput as AttachOutputRecord, AttachReady, AttachRetargetReady, AttachViewportSet,
    ContextSelector, SessionSelector,
};
use bmux_pane_runtime_plugin_api::attach_terminal_colors_v1 as colors_api;
use bmux_pane_runtime_plugin_api::attach_viewport_owner_v1 as owner_api;
use bmux_pane_runtime_plugin_api::attach_viewport_owner_v1::client::{
    ClaimViewportRequest, CurrentViewportOwnerRequest, SetClientLabelRequest,
};
use bmux_pane_runtime_plugin_api::attach_viewport_owner_v1::{
    ViewportOwnership, ViewportSizingPolicy,
};
use bmux_pane_runtime_plugin_api::pane_runtime_events::PaneEvent;
use bmux_pane_runtime_state::{FloatingPaneScope, RuntimeStartPending, SessionRuntimeError};
use bmux_plugin_sdk::NativeServiceContext;
use bmux_plugin_sdk::author::{self, Call};
use bmux_plugin_sdk::host_points::extension_points::connections_v1 as connections;
use bmux_session_models::{ClientId, SessionId};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use switchy_uuid::Uuid;

// Observer identity is absorbing while its authenticated connection is live,
// including after detach. Only a disconnected connection's UUID (never reused
// by the transport) is reclaimed, when the host says it ended.
#[derive(Default)]
pub(crate) struct ObserverIdentities {
    clients: std::collections::BTreeMap<ClientId, (Uuid, SessionId)>,
    pending_expiry: std::collections::BTreeMap<ClientId, u64>,
}
impl ObserverIdentities {
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.clients.is_empty()
    }

    /// Reclaim a disconnected connection's identity; the session it observed.
    fn forget(&mut self, client: ClientId) -> Option<SessionId> {
        self.pending_expiry.remove(&client);
        self.clients.remove(&client).map(|(_, session)| session)
    }

    fn expire_pending(&mut self, now_epoch_ms: u64) {
        self.pending_expiry.retain(|client, expires| {
            if *expires > now_epoch_ms {
                return true;
            }
            if let Some((token, _)) = self.clients.get_mut(client) {
                *token = Uuid::nil();
            }
            false
        });
    }

    fn consume_grant(
        &mut self,
        client: ClientId,
        token: Uuid,
        session: SessionId,
        consume: impl FnOnce() -> Result<(), AttachTokenValidationError>,
    ) -> Result<(), AttachCommandError> {
        if token.is_nil() || self.clients.get(&client) != Some(&(token, session)) {
            return Err(AttachCommandError::InvalidGrant);
        }
        consume().map_err(|error| match error {
            AttachTokenValidationError::Expired => AttachCommandError::ExpiredGrant,
            _ => AttachCommandError::InvalidGrant,
        })?;
        self.pending_expiry.remove(&client);
        self.clients.insert(client, (Uuid::nil(), session));
        Ok(())
    }
}

/// This activation's client connections: which are live (as the host's
/// connections point tells it), which session each one's attach stream
/// shows, its authenticated stream origin, whether a selection transition is
/// in flight or diverged, and which may not detach.
#[derive(Default)]
pub(crate) struct AttachClients {
    connected: std::collections::BTreeSet<ClientId>,
    streams: std::collections::BTreeMap<ClientId, SessionId>,
    stream_origins: std::collections::BTreeMap<ClientId, bmux_plugin::StreamOrigin>,
    selection_transitioning: std::collections::BTreeSet<ClientId>,
    detach_disallowed: std::collections::BTreeSet<ClientId>,
}

/// Restrictions client connections put on themselves with
/// [`restrict_client`]. They only add up, and last until the connection ends
/// (the host never reuses a connection's id): nothing clears them early.
#[derive(Default)]
pub(crate) struct ClientRestrictions {
    /// Clients that may not write: no pane input, paste, mouse reports or
    /// capture suppression, whatever the session policy grants.
    input_denied: std::collections::BTreeSet<ClientId>,
    /// Clients whose attach stream stays on one session: `None` until the
    /// first session it opens, which it is then held to.
    pinned: std::collections::BTreeMap<ClientId, Option<SessionId>>,
}

fn with_restrictions<R>(
    host: &crate::runtime::PaneRuntimeHost,
    f: impl FnOnce(&mut ClientRestrictions) -> R,
) -> Option<R> {
    host.client_restrictions()
        .lock()
        .ok()
        .map(|mut r| f(&mut r))
}

/// Whether `client` may never write: an observer identity, or a connection
/// that denied itself input. Fails closed when the state is unavailable.
pub(crate) fn input_denied(host: &crate::runtime::PaneRuntimeHost, client: ClientId) -> bool {
    observer_identity(host, client)
        || with_restrictions(host, |r| r.input_denied.contains(&client)).unwrap_or(true)
}

/// Whether `client`'s attach stream may show `session`: always, unless the
/// client pinned itself to another session. Fails closed.
fn session_pin_allows(
    host: &crate::runtime::PaneRuntimeHost,
    client: ClientId,
    session: SessionId,
) -> Result<(), AttachCommandError> {
    let allowed = with_restrictions(host, |r| match r.pinned.get(&client) {
        Some(Some(pinned)) => *pinned == session,
        Some(None) | None => true,
    })
    .unwrap_or(false);
    if allowed {
        Ok(())
    } else {
        Err(AttachCommandError::Denied {
            reason: "this connection is pinned to another tab".to_string(),
        })
    }
}

/// A pinned client opened `session`: the first one it opens holds it.
fn note_pinned_session(
    host: &crate::runtime::PaneRuntimeHost,
    client: ClientId,
    session: SessionId,
) {
    with_restrictions(host, |r| {
        if let Some(pinned @ None) = r.pinned.get_mut(&client) {
            *pinned = Some(session);
        }
    });
}

fn with_clients<R>(
    host: &crate::runtime::PaneRuntimeHost,
    f: impl FnOnce(&mut AttachClients) -> R,
) -> R {
    let mut clients = host
        .attach_clients()
        .lock()
        .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner);
    f(&mut clients)
}

/// The session `client`'s attach stream shows.
pub(crate) fn attached_stream(
    host: &crate::runtime::PaneRuntimeHost,
    client: ClientId,
) -> Option<SessionId> {
    with_clients(host, |clients| clients.streams.get(&client).copied())
}

pub(crate) fn set_attached_stream(
    host: &crate::runtime::PaneRuntimeHost,
    client: ClientId,
    session: Option<SessionId>,
) {
    if let Some(session) = session {
        note_pinned_session(host, client, session);
    }
    with_clients(host, |clients| {
        if let Some(session) = session {
            clients.streams.insert(client, session);
        } else {
            clients.streams.remove(&client);
            clients.stream_origins.remove(&client);
            clients.selection_transitioning.remove(&client);
        }
    });
}

fn set_attached_stream_bound(
    host: &crate::runtime::PaneRuntimeHost,
    client: ClientId,
    session: SessionId,
    origin: Option<bmux_plugin::StreamOrigin>,
) {
    note_pinned_session(host, client, session);
    with_clients(host, |clients| {
        clients.streams.insert(client, session);
        match origin {
            Some(origin) => {
                clients.stream_origins.insert(client, origin);
            }
            None => {
                clients.stream_origins.remove(&client);
            }
        }
        clients.selection_transitioning.remove(&client);
    });
}

fn mark_selection_transitioning(host: &crate::runtime::PaneRuntimeHost, client: ClientId) {
    with_clients(host, |clients| {
        clients.selection_transitioning.insert(client);
    });
}

/// Mark `client`'s cached attach-stream selection stale when an out-of-band
/// client event moves its selection away from its currently attached session.
pub(crate) fn invalidate_stream_selection_if_mismatched(
    host: &crate::runtime::PaneRuntimeHost,
    client: ClientId,
    selected_session: Option<SessionId>,
) {
    with_clients(host, |clients| {
        if let Some(&attached) = clients.streams.get(&client)
            && selected_session != Some(attached)
        {
            clients.selection_transitioning.insert(client);
        }
    });
}

/// Conservatively invalidate every cached attach-stream selection if the
/// client-events stream lagged and may have dropped a selection change.
pub(crate) fn invalidate_all_stream_selections(host: &crate::runtime::PaneRuntimeHost) {
    with_clients(host, |clients| {
        let attached: Vec<ClientId> = clients.streams.keys().copied().collect();
        clients.selection_transitioning.extend(attached);
    });
}

/// Whether `client` holds an active, non-transitioning host-local attach
/// stream bound directly to `session`.
pub(crate) fn is_local_attached_stream(
    host: &crate::runtime::PaneRuntimeHost,
    client: ClientId,
    session: SessionId,
) -> bool {
    with_clients(host, |clients| {
        clients.streams.get(&client) == Some(&session)
            && !clients.selection_transitioning.contains(&client)
            && matches!(
                clients.stream_origins.get(&client),
                Some(bmux_plugin::StreamOrigin::Local)
            )
    })
}

/// Result of the hot-path local authorization check for interactive input.
pub(crate) enum FastInputDecision {
    /// Caller is an already-attached host-local client with current write
    /// permission and a non-cleared selection for this session.
    Allow,
    /// Caller is an observer connection (always denied at route admission).
    DenyObserver,
    /// Caller's stream is local and bound to this session, and local state
    /// already proves the input must be denied (cleared target or revoked
    /// write permission).
    Deny { reason: String },
}

/// Check whether `client` writing to `session` can be decided purely from
/// local in-memory state without nested selection, provenance, or permissions
/// RPCs. Returns `None` whenever the full fallback path must run (unattached,
/// transitioning/diverged selection, remote admitted stream, or missing
/// runtime).
pub(crate) fn fast_local_attach_input_check(
    host: &crate::runtime::PaneRuntimeHost,
    client: ClientId,
    session: SessionId,
) -> Option<FastInputDecision> {
    if observer_identity(host, client) {
        return Some(FastInputDecision::DenyObserver);
    }
    if input_denied(host, client) {
        return Some(FastInputDecision::Deny {
            reason: INPUT_DENIED.to_string(),
        });
    }
    if !is_local_attached_stream(host, client, session) {
        return None;
    }
    if host.cleared_selections().cleared(client.0) {
        return Some(FastInputDecision::Deny {
            reason: crate::runtime::NO_INPUT_TARGET.to_string(),
        });
    }
    let runtime = host.registered_session_runtime()?;
    if !runtime.0.client_can_write(session, client) {
        return Some(FastInputDecision::Deny {
            reason: "client does not have write permission for this attach stream".to_string(),
        });
    }
    Some(FastInputDecision::Allow)
}

/// The host bound a new connection.
pub(crate) fn client_connected(host: &crate::runtime::PaneRuntimeHost, client: ClientId) {
    with_clients(host, |clients| clients.connected.insert(client));
}

/// A connection ended: its attach stream (or observation) ends and its
/// observer identity is reclaimed.
pub(crate) fn client_disconnected(host: &crate::runtime::PaneRuntimeHost, client: ClientId) {
    super::output_push::forget_client(host, client.0);
    host.image_contents.forget_client(client);
    let stream = with_clients(host, |clients| {
        clients.connected.remove(&client);
        clients.detach_disallowed.remove(&client);
        clients.stream_origins.remove(&client);
        clients.selection_transitioning.remove(&client);
        clients.streams.remove(&client)
    });
    let observed = host
        .observers()
        .lock()
        .ok()
        .and_then(|mut observers| observers.forget(client));
    if let Some(runtime) = host.registered_session_runtime() {
        for session in stream
            .into_iter()
            .chain(observed.filter(|s| Some(*s) != stream))
        {
            runtime.0.end_attach(session, client);
            runtime
                .0
                .set_client_write_permission(session, client, false);
        }
        runtime.0.release_client_floating_panes(client);
    }
    // Last: a read-only client must not count as one that types on its way out.
    with_restrictions(host, |r| {
        r.input_denied.remove(&client);
        r.pinned.remove(&client);
    });
}

fn epoch_ms() -> u64 {
    switchy_time::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|duration| u64::try_from(duration.as_millis()).ok())
        .unwrap_or(u64::MAX)
}

#[cfg(test)]
pub(crate) fn mark_test_observer(
    host: &crate::runtime::PaneRuntimeHost,
    client: ClientId,
    session: SessionId,
) {
    host.observers()
        .lock()
        .unwrap()
        .clients
        .insert(client, (Uuid::nil(), session));
}

#[cfg(test)]
pub(crate) fn mark_test_local_attach_stream(
    host: &crate::runtime::PaneRuntimeHost,
    client: ClientId,
    session: SessionId,
) {
    set_attached_stream_bound(
        host,
        client,
        session,
        Some(bmux_plugin::StreamOrigin::Local),
    );
}

/// How `attach-open` and a retarget begin an attach, without the owners'
/// services around them.
#[cfg(test)]
pub(crate) async fn test_begin_attach(
    host: &crate::runtime::PaneRuntimeHost,
    client: ClientId,
    session: SessionId,
    open_with: Option<Uuid>,
) -> Result<(), AttachCommandError> {
    let deadline = CallerDeadline(None);
    let result = if let Some(attach_token) = open_with {
        let request = AttachOpenArgs {
            session_id: session.0,
            attach_token,
        };
        begin_open_attach(host, &request, client, deadline)
            .await
            .map(|_| ())
    } else {
        let runtime = host.registered_session_runtime().unwrap();
        retarget_attach_stream(
            host, &runtime, deadline, client, session, 80, 24, 0, 0, 0, 0, 8, 16,
        )
        .await
        .map(|_| ())
    };
    result.map_err(|stop| match stop {
        AttachStop::Rejected(error) => error,
        AttachStop::StillStarting(_) => panic!("nothing starts"),
    })
}

pub(crate) fn observer_identity(host: &crate::runtime::PaneRuntimeHost, client: ClientId) -> bool {
    host.observers()
        .lock()
        .map_or(true, |state| state.clients.contains_key(&client))
}

pub(crate) fn observer_operation_allowed(
    host: &crate::runtime::PaneRuntimeHost,
    client: ClientId,
    interface: &str,
    operation: &str,
) -> bool {
    if !observer_identity(host, client) {
        return true;
    }
    match interface {
        "attach-runtime-state/v3" | "pane-runtime-state" => true,
        // The grid reads an attachment's own replicas use. `frames` is how an
        // attach runtime pulls them when this interface is offered (it
        // replaced `deltas` in -v2), so an observer needs it to see output.
        "pane-runtime-pointer-grid-v3" => matches!(
            operation,
            "capabilities" | "snapshots" | "snapshot" | "frames" | "windows"
        ),
        "attach-runtime-commands" => matches!(
            operation,
            "observer-grant" | "observer-open" | "observe-viewport" | "attach-output" | "detach"
        ),
        _ => false,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObserverGrantArgs {
    pub selector: SessionSelector,
}

pub async fn observer_grant(
    host: &crate::runtime::PaneRuntimeHost,
    req: ObserverGrantArgs,
    ctx: &Arc<NativeServiceContext>,
) -> Result<AttachGrantRecord, AttachCommandError> {
    let client = caller_client_id(ctx)?;
    let selected = owners::caller_selection(ctx).await?.session_id.is_some();
    let session = owners::resolve_session(&owners::owners(host)?, &req.selector)
        .await?
        .ok_or(AttachCommandError::SessionNotFound)?;
    on_pool(host, ctx, move |host, _| {
        grant_observer(host, client, selected, session)
    })
    .await
}

fn grant_observer(
    host: &crate::runtime::PaneRuntimeHost,
    client: ClientId,
    selected: bool,
    session: SessionId,
) -> Result<AttachGrantRecord, AttachCommandError> {
    if host
        .observers()
        .lock()
        .map_err(|_| failed("observer identities unavailable"))?
        .clients
        .contains_key(&client)
    {
        return Err(failed("observer connection already granted"));
    }
    // Require a dedicated connection, not a downgrade of an interactive attach.
    if selected || attached_stream(host, client).is_some() {
        return Err(failed("observer requires a dedicated connection"));
    }
    let tokens = attach_token_handle(host)?;
    let connected = with_clients(host, |clients| clients.connected.contains(&client));
    let mut observers = host
        .observers()
        .lock()
        .map_err(|_| failed("observer identities unavailable"))?;
    observers.expire_pending(epoch_ms());
    if !connected {
        return Err(failed("observer requires a live authenticated connection"));
    }
    if observers.clients.contains_key(&client) {
        return Err(failed("observer connection already granted"));
    }
    if observers.clients.len() >= 4096 {
        return Err(failed("observer identity limit"));
    }
    // Same host capability authorization as attach-session. Existing normal
    // attach has no separate read-policy check; do not substitute write policy.
    let grant = issue_grant(&tokens, session)?;
    observers
        .pending_expiry
        .insert(client, grant.expires_at_epoch_ms);
    observers
        .clients
        .insert(client, (grant.attach_token, session));
    Ok(to_api_grant(&grant))
}

pub fn observer_open(
    host: &crate::runtime::PaneRuntimeHost,
    req: &AttachOpenArgs,
    ctx: &NativeServiceContext,
) -> Result<AttachReady, AttachCommandError> {
    let client = caller_client_id(ctx)?;
    let session = SessionId(req.session_id);
    let tokens = attach_token_handle(host)?;
    let mut observers = host
        .observers()
        .lock()
        .map_err(|_| failed("observer identities unavailable"))?;
    if observers
        .pending_expiry
        .get(&client)
        .is_some_and(|expires| *expires <= epoch_ms())
    {
        observers.expire_pending(epoch_ms());
        return Err(AttachCommandError::ExpiredGrant);
    }
    observers.consume_grant(client, req.attach_token, session, || {
        tokens.consume(session, req.attach_token)
    })?;
    // Keep the absorbing identity fence but destroy the grant binding on use.
    drop(observers);
    crate::runtime::begin_observer_attach(host, session, client)
        .map_err(|error| failed(format!("observer open failed: {error:?}")))?;
    // Deliberately no selection, membership, follow, focus, or layout events.
    let runtime = host
        .registered_session_runtime()
        .ok_or_else(|| failed("runtime unavailable"))?;
    runtime
        .0
        .set_client_write_permission(session, client, false);
    Ok(AttachReady {
        session_id: session.0,
        context_id: None,
        can_write: false,
    })
}

// ── Wire-format argument structs ─────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachSessionArgs {
    pub selector: SessionSelector,
    #[serde(default)]
    pub can_write: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachContextArgs {
    pub selector: ContextSelector,
    #[serde(default)]
    pub can_write: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachOpenArgs {
    pub session_id: Uuid,
    pub attach_token: Uuid,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachInputArgs {
    pub session_id: Uuid,
    #[serde(with = "bmux_plugin_sdk::codec::serde_bytes_vec")]
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachOutputArgs {
    pub session_id: Uuid,
    pub max_bytes: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachSetViewportArgs {
    pub session_id: Uuid,
    pub cols: u16,
    pub rows: u16,
    pub top_inset: u16,
    pub right_inset: u16,
    pub bottom_inset: u16,
    pub left_inset: u16,
    #[serde(alias = "cell_pixel_w")]
    pub cell_pixel_width: u16,
    #[serde(alias = "cell_pixel_h")]
    pub cell_pixel_height: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachRetargetContextArgs {
    pub context_id: Uuid,
    #[serde(default)]
    pub can_write: bool,
    pub cols: u16,
    pub rows: u16,
    pub top_inset: u16,
    pub right_inset: u16,
    pub bottom_inset: u16,
    pub left_inset: u16,
    #[serde(alias = "cell_pixel_w")]
    pub cell_pixel_width: u16,
    #[serde(alias = "cell_pixel_h")]
    pub cell_pixel_height: u16,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct SetClientAttachPolicyArgs {
    pub allow_detach: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct RestrictClientArgs {
    pub deny_input: bool,
    pub pin_session: bool,
}

/// Why a connection that denied itself input cannot write.
pub(crate) const INPUT_DENIED: &str = "this connection is read-only";

// ── Helpers ──────────────────────────────────────────────────────

fn failed(reason: impl Into<String>) -> AttachCommandError {
    AttachCommandError::Failed {
        reason: reason.into(),
    }
}

/// Why an attach handler that may start a session runtime stopped.
#[derive(Debug)]
pub enum AttachStop {
    /// A domain answer for the caller.
    Rejected(AttachCommandError),
    /// The caller's deadline passed while the session's runtime was starting.
    /// The start goes on, so a later attach (the client's resync) finds it.
    StillStarting(RuntimeStartPending),
}

impl From<AttachCommandError> for AttachStop {
    fn from(error: AttachCommandError) -> Self {
        Self::Rejected(error)
    }
}

/// A provider's answer: a deadline stop is a service-level timeout, never a
/// domain rejection, so the client retries instead of giving up.
pub type AttachOutcome<T> = author::Result<Result<T, AttachCommandError>>;

fn answer<T>(result: Result<T, AttachStop>) -> AttachOutcome<T> {
    match result {
        Ok(value) => Ok(Ok(value)),
        Err(AttachStop::Rejected(error)) => Ok(Err(error)),
        Err(AttachStop::StillStarting(pending)) => {
            Err(author::Error::deadline_exceeded(pending.to_string()))
        }
    }
}

/// When the caller of a handler stops waiting for its reply, read when the
/// handler starts (the host passes the time left).
#[derive(Debug, Clone, Copy)]
struct CallerDeadline(Option<switchy_time::Instant>);

impl CallerDeadline {
    fn of(ctx: &NativeServiceContext) -> Self {
        let now = switchy_time::Instant::now();
        Self(
            ctx.cancellation
                .deadline()
                .and_then(|budget| now.checked_add(budget)),
        )
    }

    fn remaining(self) -> Option<std::time::Duration> {
        self.0
            .map(|deadline| deadline.saturating_duration_since(switchy_time::Instant::now()))
    }
}

/// Start `session_id`'s runtime, waiting no longer than the caller does.
/// Only a start still running then stops the handler; any other failure is
/// left to the attach that follows (it reports the session missing).
async fn start_runtime_by(
    runtime: &bmux_pane_runtime_state::SessionRuntimeManagerHandle,
    session_id: SessionId,
    deadline: CallerDeadline,
) -> Result<bmux_error::Result<()>, AttachStop> {
    match runtime
        .0
        .start_runtime_within(session_id, deadline.remaining())
        .await
    {
        Err(error) => match error.downcast::<RuntimeStartPending>() {
            Ok(pending) => Err(AttachStop::StillStarting(pending)),
            Err(error) => Ok(Err(error)),
        },
        Ok(()) => Ok(Ok(())),
    }
}

fn caller_client_id(ctx: &NativeServiceContext) -> Result<ClientId, AttachCommandError> {
    ctx.caller_client_id
        .map(ClientId)
        .ok_or_else(|| failed("attach operation requires a caller client id"))
}

async fn session_write_allowed(
    host: &crate::runtime::PaneRuntimeHost,
    ctx: &NativeServiceContext,
    session_id: SessionId,
    client_id: ClientId,
) -> Result<bool, AttachCommandError> {
    session_action_allowed(host, ctx, session_id, client_id, "pane.direct_input").await
}

/// The session policy's answer for `action` by this caller, or `true` when no
/// permissions plugin is enabled (single-user behavior).
async fn session_action_allowed(
    host: &crate::runtime::PaneRuntimeHost,
    ctx: &NativeServiceContext,
    session_id: SessionId,
    client_id: ClientId,
    action: &str,
) -> Result<bool, AttachCommandError> {
    if !ctx
        .enabled_plugins
        .iter()
        .any(|id| id == "bmux.permissions")
    {
        return Ok(true);
    }
    let principal_id = host
        .principal(client_id)
        .ok_or_else(|| failed("session policy principal is unavailable"))?;

    let port = ctx
        .host_service_port
        .as_ref()
        .ok_or_else(|| failed("session policy check needs the invocation's host services"))?;
    let mut client = bmux_plugin::ServiceCallerDispatchClient::new_async(port);
    match bmux_permissions_plugin_api::session_policy_state::client::check(
        &mut client,
        session_id.0,
        None,
        client_id.0,
        principal_id,
        action.to_string(),
        None,
        None,
        None,
    )
    .await
    {
        Ok(response) => Ok(response.allowed),
        Err(err) => Err(failed(format!("session policy check failed: {err}"))),
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "handler forwards the wire retarget request's viewport dimensions to the runtime atomically"
)]
async fn retarget_attach_stream(
    host: &crate::runtime::PaneRuntimeHost,
    runtime: &bmux_pane_runtime_state::SessionRuntimeManagerHandle,
    deadline: CallerDeadline,
    client_id: ClientId,
    next_session_id: SessionId,
    cols: u16,
    rows: u16,
    top_inset: u16,
    right_inset: u16,
    bottom_inset: u16,
    left_inset: u16,
    cell_pixel_width: u16,
    cell_pixel_height: u16,
) -> Result<(u16, u16, u16, u16, u16, u16), AttachStop> {
    let previous_stream = attached_stream(host, client_id);
    let previous_to_detach = previous_stream.filter(|prev| *prev != next_session_id);
    let retarget_result = match runtime.0.retarget_attach_stream(
        previous_to_detach,
        next_session_id,
        client_id,
        cols,
        rows,
        top_inset,
        right_inset,
        bottom_inset,
        left_inset,
        cell_pixel_width,
        cell_pixel_height,
    ) {
        Ok(viewport) => Ok(viewport),
        Err(SessionRuntimeError::NotFound) => {
            let _ = start_runtime_by(runtime, next_session_id, deadline).await?;
            runtime.0.retarget_attach_stream(
                previous_to_detach,
                next_session_id,
                client_id,
                cols,
                rows,
                top_inset,
                right_inset,
                bottom_inset,
                left_inset,
                cell_pixel_width,
                cell_pixel_height,
            )
        }
        Err(err) => Err(err),
    };

    match retarget_result {
        Err(
            error @ (SessionRuntimeError::ResponseBudgetExceeded
            | SessionRuntimeError::FrozenScrollbackFull
            | SessionRuntimeError::FrozenScrollbackTooLarge
            | SessionRuntimeError::InputProducersFull
            | SessionRuntimeError::PaneExited { .. }),
        ) => Err(failed(error.to_string()).into()),
        Err(error @ SessionRuntimeError::PrivateInput) => Err(AttachCommandError::Denied {
            reason: error.to_string(),
        }
        .into()),
        Ok(viewport) => {
            if let Some(prev) = previous_to_detach {
                runtime
                    .0
                    .set_client_write_permission(prev, client_id, false);
                host.publish_pane_event(PaneEvent::ClientDetached { session_id: prev.0 });
            }
            set_attached_stream(host, client_id, Some(next_session_id));
            host.publish_pane_event(PaneEvent::ClientAttached {
                session_id: next_session_id.0,
            });
            // Retargeting changes which session's focused pane is relevant to
            // attach-local consumers (decoration, status bars). Republish the
            // full focus snapshot even when the pane focus itself did not
            // mutate so subscribers can reconcile after tab/window switches.
            super::publish_focus_state_snapshot(host);
            Ok(viewport)
        }
        Err(SessionRuntimeError::NotFound | SessionRuntimeError::Closed) => {
            Err(AttachCommandError::SessionNotFound.into())
        }
        Err(SessionRuntimeError::NotAttached) => Err(failed("failed opening attach stream").into()),
    }
}

fn attach_token_handle(
    host: &crate::runtime::PaneRuntimeHost,
) -> Result<bmux_attach_token_state::AttachTokenPort, AttachCommandError> {
    host.attach_tokens()
        .cloned()
        .ok_or_else(|| failed("the host offered no attach tokens"))
}

/// Issue an attach grant for `session` from the host's tokens.
fn issue_grant(
    tokens: &bmux_attach_token_state::AttachTokenPort,
    session: SessionId,
) -> Result<AttachGrant, AttachCommandError> {
    tokens
        .issue(session)
        .ok_or_else(|| failed("the host did not issue an attach token"))
}

fn to_api_grant(grant: &AttachGrant) -> AttachGrantRecord {
    AttachGrantRecord {
        token: grant.attach_token,
        session_id: grant.session_id,
        context_id: grant.context_id,
        expires_epoch_ms: grant.expires_at_epoch_ms,
    }
}

// ── Handler bodies ───────────────────────────────────────────────
//
// A handler runs its synchronous steps (runtime and tokens) on the host's
// blocking pool and awaits the typed services it calls between them: the
// session, context and selection state other plugins own (see `owners`).

/// Run one synchronous step of a handler on the host's blocking pool.
async fn blocking_step<T: Send + 'static>(
    host: &crate::runtime::PaneRuntimeHost,
    ctx: &Arc<NativeServiceContext>,
    step: impl FnOnce(&crate::runtime::PaneRuntimeHost, &NativeServiceContext) -> T + Send + 'static,
) -> author::Result<T> {
    let (host, ctx) = (host.clone(), Arc::clone(ctx));
    author::blocking("pane-runtime-attach-step", move || step(&host, &ctx)).await
}

/// A fallible synchronous step; a step the pool could not run fails it.
async fn on_pool<T: Send + 'static, E: From<AttachCommandError> + Send + 'static>(
    host: &crate::runtime::PaneRuntimeHost,
    ctx: &Arc<NativeServiceContext>,
    step: impl FnOnce(&crate::runtime::PaneRuntimeHost, &NativeServiceContext) -> Result<T, E>
    + Send
    + 'static,
) -> Result<T, E> {
    blocking_step(host, ctx, step)
        .await
        .map_err(|error| E::from(failed(error.message)))?
}

async fn reserve_selection<C: bmux_plugin::ServiceCaller + Sync + ?Sized>(
    caller: &C,
) -> Result<bmux_clients_plugin_api::clients_selection_state_v1::Selection, AttachCommandError> {
    let mut client = bmux_plugin::ServiceCallerDispatchClient::new_async(caller);
    let current = bmux_clients_plugin_api::clients_selection_state_v1::client::current(&mut client)
        .await
        .map_err(|error| failed(error.to_string()))?
        .map_err(|error| failed(format!("selection unavailable: {error:?}")))?;
    reserve_selection_from(caller, current.revision).await
}

async fn reserve_selection_from<C: bmux_plugin::ServiceCaller + Sync + ?Sized>(
    caller: &C,
    expected_revision: u64,
) -> Result<bmux_clients_plugin_api::clients_selection_state_v1::Selection, AttachCommandError> {
    let mut client = bmux_plugin::ServiceCallerDispatchClient::new_async(caller);
    let begun = bmux_clients_plugin_api::clients_selection_commands_v1::client::begin(
        &mut client,
        expected_revision,
    )
    .await;
    match begun {
        Ok(reserved) => reserved.map_err(|error| failed(format!("selection conflict: {error:?}"))),
        Err(error) => {
            // The begin may have applied without its reply reaching us (the host gave up
            // waiting). A reservation nobody owns would suspend this client's input and
            // refuse every later selection until it disconnects, so release it: recovery
            // only applies to a suspended selection at exactly the revision our begin made.
            if let Some(reserved_revision) = expected_revision.checked_add(1) {
                let _ = bmux_clients_plugin_api::clients_selection_commands_v1::client::recover(
                    &mut client,
                    reserved_revision,
                )
                .await;
            }
            Err(failed(error.to_string()))
        }
    }
}

/// Release the reservation at `revision` after `original` stopped the
/// selection; an error says the release did not complete.
async fn release_selection(
    ctx: &NativeServiceContext,
    revision: u64,
    original: &(dyn std::fmt::Debug + Sync),
) -> Result<(), AttachCommandError> {
    let mut client =
        bmux_plugin::ServiceCallerDispatchClient::new_async(owners::invocation_port(ctx)?);
    let recovery = bmux_clients_plugin_api::clients_selection_commands_v1::client::recover(
        &mut client,
        revision,
    )
    .await;
    match recovery {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(bmux_clients_plugin_api::clients_selection_state_v1::SelectionError::Conflict)) => {
            Err(failed(format!(
                "selection failed ({original:?}); recovery conflicted with newer selection"
            )))
        }
        other => Err(failed(format!(
            "selection failed ({original:?}); recovery incomplete, input may remain suspended: {other:?}"
        ))),
    }
}

/// Commit the caller's reserved selection to (`context`, `session`); the
/// clients plugin applies what it changes (the context the client shows,
/// its session membership) before answering.
async fn commit_selection(
    ctx: &NativeServiceContext,
    revision: u64,
    context: Option<Uuid>,
    session: SessionId,
) -> Result<(), AttachCommandError> {
    let mut client =
        bmux_plugin::ServiceCallerDispatchClient::new_async(owners::invocation_port(ctx)?);
    let result = bmux_clients_plugin_api::clients_selection_commands_v1::client::commit(
        &mut client,
        revision,
        context,
        Some(session.0),
    )
    .await
    .map_err(|error| failed(error.to_string()))
    .and_then(|result| {
        result.map_err(|error| failed(format!("selection commit failed: {error:?}")))
    })
    .map(|_| ());
    if let Err(original) = result {
        release_selection(ctx, revision, &original).await?;
        return Err(original);
    }
    Ok(())
}

/// Issue an attach grant for `session`, decorated with `context`.
async fn grant(
    host: &crate::runtime::PaneRuntimeHost,
    ctx: &Arc<NativeServiceContext>,
    tokens: bmux_attach_token_state::AttachTokenPort,
    session: SessionId,
    context: Option<Uuid>,
) -> Result<AttachGrantRecord, AttachCommandError> {
    on_pool(host, ctx, move |_, _| {
        let mut grant = issue_grant(&tokens, session)?;
        grant.context_id = context;
        Ok(to_api_grant(&grant))
    })
    .await
}

pub async fn attach_session(
    host: &crate::runtime::PaneRuntimeHost,
    req: AttachSessionArgs,
    ctx: &Arc<NativeServiceContext>,
) -> Result<AttachGrantRecord, AttachCommandError> {
    let client_id = caller_client_id(ctx)?;
    if observer_identity(host, client_id) {
        return Err(failed("observer connection is read-only"));
    }
    let owners = owners::owners(host)?;
    let next_session_id = owners::resolve_session(&owners, &req.selector)
        .await?
        .ok_or(AttachCommandError::SessionNotFound)?;
    session_pin_allows(host, client_id, next_session_id)?;
    // Resolve every fallible dependency before changing the selection.
    let tokens = attach_token_handle(host)?;
    let selected_context = owners::context_for_session(&owners, next_session_id).await?;
    mark_selection_transitioning(host, client_id);
    let reservation = reserve_selection(owners::invocation_port(ctx)?).await?;
    commit_selection(ctx, reservation.revision, selected_context, next_session_id).await?;
    grant(host, ctx, tokens, next_session_id, selected_context).await
}

pub async fn attach_context(
    host: &crate::runtime::PaneRuntimeHost,
    req: AttachContextArgs,
    ctx: &Arc<NativeServiceContext>,
) -> Result<AttachGrantRecord, AttachCommandError> {
    let client_id = caller_client_id(ctx)?;
    let owners = owners::owners(host)?;
    let context_id = owners::resolve_context(&owners, &req.selector).await?;
    let next_session_id = owners::session_for_context(&owners, context_id)
        .await?
        .ok_or_else(|| failed("context has no attached runtime"))?;
    session_pin_allows(host, client_id, next_session_id)?;
    let tokens = attach_token_handle(host)?;
    if !owners::session_exists(&owners, next_session_id).await? {
        return Err(AttachCommandError::SessionNotFound);
    }
    mark_selection_transitioning(host, client_id);
    let reservation = reserve_selection(owners::invocation_port(ctx)?).await?;
    commit_selection(ctx, reservation.revision, Some(context_id), next_session_id).await?;
    grant(host, ctx, tokens, next_session_id, Some(context_id)).await
}

pub async fn attach_open(
    host: &crate::runtime::PaneRuntimeHost,
    req: AttachOpenArgs,
    ctx: &Arc<NativeServiceContext>,
    origin: Option<bmux_plugin::StreamOrigin>,
) -> Result<AttachReady, AttachStop> {
    let deadline = CallerDeadline::of(ctx);
    let client_id = caller_client_id(ctx)?;
    let owners = owners::owners(host)?;
    if !owners::session_exists(&owners, SessionId(req.session_id)).await? {
        return Err(AttachCommandError::SessionNotFound.into());
    }
    let session_id = begin_open_attach(host, &req, client_id, deadline).await?;
    let can_write = session_write_allowed(host, ctx, session_id, client_id).await?;
    on_pool(host, ctx, move |host, _| {
        finish_open_attach(host, client_id, session_id, can_write, origin)
    })
    .await?;
    owners::report_attached_stream(&owners, client_id, Some(session_id)).await?;
    Ok(AttachReady {
        session_id: session_id.0,
        context_id: owners::current_context(&owners, client_id).await?,
        can_write,
    })
}

/// `attach-open` up to its begun attach.
async fn begin_open_attach(
    host: &crate::runtime::PaneRuntimeHost,
    req: &AttachOpenArgs,
    client_id: ClientId,
    deadline: CallerDeadline,
) -> Result<SessionId, AttachStop> {
    if observer_identity(host, client_id) {
        return Err(failed("observer connection is read-only").into());
    }
    let session_id = SessionId(req.session_id);
    session_pin_allows(host, client_id, session_id)?;
    let runtime = host
        .registered_session_runtime()
        .ok_or_else(|| failed("pane-runtime manager handle not registered"))?;
    let tokens = attach_token_handle(host)?;
    if host
        .observers()
        .lock()
        .map_err(|_| failed("observer identities unavailable"))?
        .clients
        .values()
        .any(|(token, _)| *token == req.attach_token)
    {
        return Err(AttachCommandError::InvalidGrant.into());
    }

    // Ensure the session runtime exists (start it if the sessions plugin
    // has the session but the runtime is missing).
    if !runtime.0.session_exists(session_id)
        && let Err(err) = start_runtime_by(&runtime, session_id, deadline).await?
    {
        return Err(failed(format!(
            "failed restarting missing session runtime {}: {err:#}",
            session_id.0
        ))
        .into());
    }

    match tokens.consume(session_id, req.attach_token) {
        Ok(()) => {}
        Err(AttachTokenValidationError::NotFound | AttachTokenValidationError::SessionMismatch) => {
            return Err(AttachCommandError::InvalidGrant.into());
        }
        Err(AttachTokenValidationError::Expired) => {
            return Err(AttachCommandError::ExpiredGrant.into());
        }
    }

    // Begin the attach, starting a session that has no runtime. One that is
    // there is never replaced because it refused this client: that would end
    // every program in it.
    let begin_result = match runtime.0.begin_attach(session_id, client_id) {
        Ok(()) => Ok(()),
        Err(SessionRuntimeError::NotFound) => {
            let _ = start_runtime_by(&runtime, session_id, deadline).await?;
            runtime.0.begin_attach(session_id, client_id)
        }
        Err(err) => Err(err),
    };

    match begin_result {
        Err(
            error @ (SessionRuntimeError::ResponseBudgetExceeded
            | SessionRuntimeError::FrozenScrollbackFull
            | SessionRuntimeError::FrozenScrollbackTooLarge
            | SessionRuntimeError::InputProducersFull
            | SessionRuntimeError::PaneExited { .. }),
        ) => Err(failed(error.to_string()).into()),
        Err(error @ SessionRuntimeError::PrivateInput) => Err(AttachCommandError::Denied {
            reason: error.to_string(),
        }
        .into()),
        Ok(()) => {
            // End this client's previous attach stream, now that it has the next: one that is
            // refused goes on showing (and writing to) the session it had.
            if let Some(prev) = attached_stream(host, client_id)
                && prev != session_id
            {
                runtime.0.end_attach(prev, client_id);
                runtime
                    .0
                    .set_client_write_permission(prev, client_id, false);
                host.publish_pane_event(PaneEvent::ClientDetached { session_id: prev.0 });
            }
            Ok(session_id)
        }
        Err(SessionRuntimeError::NotFound | SessionRuntimeError::Closed) => {
            Err(AttachCommandError::SessionNotFound.into())
        }
        Err(SessionRuntimeError::NotAttached) => Err(failed("failed opening attach stream").into()),
    }
}

/// `attach-open` once its attach began and the policy answered.
fn finish_open_attach(
    host: &crate::runtime::PaneRuntimeHost,
    client_id: ClientId,
    session_id: SessionId,
    can_write: bool,
    origin: Option<bmux_plugin::StreamOrigin>,
) -> Result<(), AttachCommandError> {
    let runtime = host
        .registered_session_runtime()
        .ok_or_else(|| failed("pane-runtime manager handle not registered"))?;
    runtime
        .0
        .set_client_write_permission(session_id, client_id, can_write);
    set_attached_stream_bound(host, client_id, session_id, origin);
    host.publish_pane_event(PaneEvent::ClientAttached {
        session_id: session_id.0,
    });
    // Publish focus state so the newly-attached client's
    // consumers (decoration, future status plugins) observe
    // the current focused pane without an extra round-trip.
    super::publish_focus_state_snapshot(host);
    Ok(())
}

fn validate_input_selection(
    selected: Option<SessionId>,
    requested: SessionId,
) -> Result<(), AttachCommandError> {
    if selected == Some(requested) {
        return Ok(());
    }
    Err(AttachCommandError::Denied {
        reason: "input target no longer matches the caller selection".to_string(),
    })
}

pub fn input_producer_barriers(
    host: &crate::runtime::PaneRuntimeHost,
    ctx: &NativeServiceContext,
) -> Result<
    Vec<bmux_pane_runtime_plugin_api::attach_runtime_commands::InputProducerBarrierV2>,
    AttachCommandError,
> {
    let client = caller_client_id(ctx)?;
    Ok(crate::private_input::pending_barriers(host, client.0))
}

#[derive(Deserialize)]
pub struct AcknowledgeInputProducerBarrierArgs {
    pub pane_id: Uuid,
    pub nonce: Uuid,
    pub generation: u64,
    pub supported: bool,
}

pub fn acknowledge_input_producer_barrier(
    host: &crate::runtime::PaneRuntimeHost,
    req: &AcknowledgeInputProducerBarrierArgs,
    ctx: &NativeServiceContext,
) -> Result<bool, AttachCommandError> {
    let client = caller_client_id(ctx)?;
    Ok(crate::private_input::acknowledge_producer(
        host,
        req.pane_id,
        req.nonce,
        req.generation,
        client.0,
        req.supported,
    ))
}

/// Public, secret-free capture suppression request.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SuppressPaneInputCaptureArgs {
    pub session_id: Uuid,
    pub pane_id: Uuid,
}

/// Acknowledge recording suppression under authenticated attach write ownership.
pub fn suppress_pane_input_capture(
    host: &crate::runtime::PaneRuntimeHost,
    req: &SuppressPaneInputCaptureArgs,
    ctx: &NativeServiceContext,
    selected: Option<SessionId>,
) -> Result<bool, AttachCommandError> {
    let client_id = caller_client_id(ctx)?;
    let session_id = SessionId(req.session_id);
    let runtime = host
        .registered_session_runtime()
        .ok_or_else(|| failed("pane-runtime manager handle not registered"))?;
    validate_input_selection(selected, session_id)?;
    if !runtime.0.client_can_write(session_id, client_id) {
        return Err(AttachCommandError::Denied {
            reason: "capture suppression requires attach write ownership".into(),
        });
    }
    let panes = runtime
        .0
        .list_panes(session_id)
        .map_err(|_| AttachCommandError::SessionNotFound)?;
    if !panes.iter().any(|pane| pane.id == req.pane_id) {
        return Err(AttachCommandError::SessionNotFound);
    }
    if !crate::private_input::suppress(host, req.pane_id) {
        return Err(failed("capture suppression barrier unavailable"));
    }
    Ok(true)
}

/// What `attach-input` read of its caller before writing: the session it
/// selected, and whether its input target was cleared on purpose.
#[derive(Debug, Clone, Copy)]
pub struct InputTarget {
    pub selected: Option<SessionId>,
    pub cleared: bool,
}

/// Read the caller's input target.
async fn input_target(
    host: &crate::runtime::PaneRuntimeHost,
    ctx: &NativeServiceContext,
) -> Result<InputTarget, AttachCommandError> {
    let client = caller_client_id(ctx)?;
    let selection = owners::caller_selection(ctx).await?;
    Ok(InputTarget {
        selected: selection.session_id.map(SessionId),
        cleared: host.cleared_selections().cleared(client.0),
    })
}

pub fn attach_input(
    host: &crate::runtime::PaneRuntimeHost,
    req: AttachInputArgs,
    ctx: &NativeServiceContext,
    target: InputTarget,
) -> Result<
    bmux_pane_runtime_plugin_api::attach_runtime_commands::AttachInputAccepted,
    AttachCommandError,
> {
    let client_id = caller_client_id(ctx)?;
    let session_id = SessionId(req.session_id);
    let runtime = host
        .registered_session_runtime()
        .ok_or_else(|| failed("pane-runtime manager handle not registered"))?;
    validate_input_selection(target.selected, session_id)?;
    // A client whose selection was cleared on purpose has no input target
    // until something selects one for it: its attach stream stays bound to
    // the last session, but it no longer shows it.
    if target.cleared {
        return Err(AttachCommandError::Denied {
            reason: crate::runtime::NO_INPUT_TARGET.to_string(),
        });
    }
    if !runtime.0.client_can_write(session_id, client_id) {
        return Err(AttachCommandError::Denied {
            reason: "client does not have write permission for this attach stream".to_string(),
        });
    }
    let data_len = req.data.len();
    match runtime.0.write_input(session_id, client_id, req.data) {
        Err(
            error @ (SessionRuntimeError::ResponseBudgetExceeded
            | SessionRuntimeError::FrozenScrollbackFull
            | SessionRuntimeError::FrozenScrollbackTooLarge
            | SessionRuntimeError::InputProducersFull),
        ) => Err(failed(error.to_string())),
        Err(error @ SessionRuntimeError::PrivateInput) => Err(AttachCommandError::Denied {
            reason: error.to_string(),
        }),
        Ok((bytes, _pane_id)) => Ok(
            bmux_pane_runtime_plugin_api::attach_runtime_commands::AttachInputAccepted {
                bytes: u32::try_from(bytes)
                    .unwrap_or_else(|_| u32::try_from(data_len).unwrap_or(u32::MAX)),
            },
        ),
        // As `pane-direct-input` answers: the session is there, and its pane says what became of
        // its program.
        Err(error @ SessionRuntimeError::PaneExited { session, pane }) => Err(failed(
            runtime
                .0
                .pane_state_reason(session, pane)
                .unwrap_or_else(|| error.to_string()),
        )),
        Err(SessionRuntimeError::NotFound | SessionRuntimeError::Closed) => {
            Err(AttachCommandError::SessionNotFound)
        }
        Err(SessionRuntimeError::NotAttached) => {
            Err(failed("client is not attached to session runtime"))
        }
    }
}

pub fn attach_output(
    host: &crate::runtime::PaneRuntimeHost,
    req: &AttachOutputArgs,
    ctx: &NativeServiceContext,
) -> Result<AttachOutputRecord, AttachCommandError> {
    let client_id = caller_client_id(ctx)?;
    let session_id = SessionId(req.session_id);
    let runtime = host
        .registered_session_runtime()
        .ok_or_else(|| failed("pane-runtime manager handle not registered"))?;
    match runtime
        .0
        .read_output(session_id, client_id, req.max_bytes as usize)
    {
        Ok(data) => Ok(AttachOutputRecord { data }),
        Err(
            error @ (SessionRuntimeError::ResponseBudgetExceeded
            | SessionRuntimeError::FrozenScrollbackFull
            | SessionRuntimeError::FrozenScrollbackTooLarge
            | SessionRuntimeError::InputProducersFull
            | SessionRuntimeError::PaneExited { .. }),
        ) => Err(failed(error.to_string())),
        Err(error @ SessionRuntimeError::PrivateInput) => Err(AttachCommandError::Denied {
            reason: error.to_string(),
        }),
        Err(SessionRuntimeError::NotFound | SessionRuntimeError::Closed) => {
            Err(AttachCommandError::SessionNotFound)
        }
        Err(SessionRuntimeError::NotAttached) => {
            Err(failed("client is not attached to session runtime"))
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObserveViewportArgs {
    pub session_id: Uuid,
    pub cols: u16,
    pub rows: u16,
}

pub fn observe_viewport(
    host: &crate::runtime::PaneRuntimeHost,
    req: &ObserveViewportArgs,
    ctx: &NativeServiceContext,
) -> Result<AttachViewportSet, AttachCommandError> {
    let client_id = caller_client_id(ctx)?;
    let viewport = crate::runtime::observe_viewport(
        host,
        SessionId(req.session_id),
        client_id,
        req.cols,
        req.rows,
    )
    .map_err(|error| failed(format!("viewport observation failed: {error:?}")))?;
    Ok(AttachViewportSet {
        session_id: req.session_id,
        cols: viewport.cols,
        rows: viewport.rows,
        top_inset: viewport.top_inset,
        right_inset: viewport.right_inset,
        bottom_inset: viewport.bottom_inset,
        left_inset: viewport.left_inset,
        context_id: None,
    })
}

/// A viewport answer decorated with the context the caller shows.
async fn with_current_context(
    host: &crate::runtime::PaneRuntimeHost,
    ctx: &NativeServiceContext,
    viewport: Result<AttachViewportSet, AttachCommandError>,
) -> Result<AttachViewportSet, AttachCommandError> {
    let mut viewport = viewport?;
    viewport.context_id =
        owners::current_context(&owners::owners(host)?, caller_client_id(ctx)?).await?;
    Ok(viewport)
}

pub async fn attach_set_viewport(
    host: &crate::runtime::PaneRuntimeHost,
    req: AttachSetViewportArgs,
    ctx: &Arc<NativeServiceContext>,
) -> Result<AttachViewportSet, AttachCommandError> {
    let client_id = caller_client_id(ctx)?;
    super::output_push::client_input(host, client_id.0);
    let session_id = SessionId(req.session_id);
    // Sizing the session's panes is input; an attached caller the session
    // policy does not let resize (a view-only device) observes the shared
    // geometry instead, exactly as `observe-viewport` does.
    let resize = session_action_allowed(host, ctx, session_id, client_id, "pane.resize").await?;
    let viewport = on_pool(host, ctx, move |host, ctx| {
        if resize {
            set_viewport(host, &req, ctx)
        } else {
            observe_viewport(
                host,
                &ObserveViewportArgs {
                    session_id: req.session_id,
                    cols: req.cols,
                    rows: req.rows,
                },
                ctx,
            )
        }
    })
    .await;
    with_current_context(host, ctx, viewport).await
}

fn set_viewport(
    host: &crate::runtime::PaneRuntimeHost,
    req: &AttachSetViewportArgs,
    ctx: &NativeServiceContext,
) -> Result<AttachViewportSet, AttachCommandError> {
    let client_id = caller_client_id(ctx)?;
    let session_id = SessionId(req.session_id);
    let runtime = host
        .registered_session_runtime()
        .ok_or_else(|| failed("pane-runtime manager handle not registered"))?;
    let (cols, rows, top, right, bottom, left) = runtime
        .0
        .set_attach_viewport(
            session_id,
            client_id,
            req.cols,
            req.rows,
            req.top_inset,
            req.right_inset,
            req.bottom_inset,
            req.left_inset,
            req.cell_pixel_width,
            req.cell_pixel_height,
        )
        .map_err(|e| failed(format!("failed setting attach viewport: {e:?}")))?;
    // The manager publishes a view change when the report changed the
    // session's size or owner; a report from a client that does not own the
    // session changes nothing others see.
    Ok(AttachViewportSet {
        session_id: req.session_id,
        cols,
        rows,
        top_inset: top,
        right_inset: right,
        bottom_inset: bottom,
        left_inset: left,
        context_id: None,
    })
}

/// Move `client_id`'s attach stream to `next_session_id` at the requested size.
async fn retarget_stream(
    host: &crate::runtime::PaneRuntimeHost,
    req: &AttachRetargetContextArgs,
    deadline: CallerDeadline,
    client_id: ClientId,
    next_session_id: SessionId,
) -> Result<(u16, u16, u16, u16, u16, u16), AttachStop> {
    let runtime = host
        .registered_session_runtime()
        .ok_or_else(|| failed("pane-runtime manager handle not registered"))?;
    retarget_attach_stream(
        host,
        &runtime,
        deadline,
        client_id,
        next_session_id,
        req.cols,
        req.rows,
        req.top_inset,
        req.right_inset,
        req.bottom_inset,
        req.left_inset,
        req.cell_pixel_width,
        req.cell_pixel_height,
    )
    .await
}

/// The session `context_id` runs, for a client retargeting to it: the one
/// its selection names when it already selected that context, else the
/// context's binding. Returns `(session_id, selection_revision)` so the
/// caller reuses the same selection read when reserving the transition.
async fn retarget_session(
    owners: &bmux_plugin_sdk::PluginHostServices,
    ctx: &NativeServiceContext,
    context_id: Uuid,
) -> Result<(SessionId, u64), AttachCommandError> {
    let selection = owners::caller_selection(ctx).await?;
    let revision = selection.revision;
    if selection.context_id == Some(context_id)
        && let Some(session) = selection.session_id
    {
        return Ok((SessionId(session), revision));
    }
    owners::resolve_context(
        owners,
        &ContextSelector {
            id: Some(context_id),
            name: None,
        },
    )
    .await?;
    let session = owners::session_for_context(owners, context_id)
        .await?
        .ok_or_else(|| failed("context has no attached runtime"))?;
    Ok((session, revision))
}

pub async fn attach_retarget_context(
    host: &crate::runtime::PaneRuntimeHost,
    req: AttachRetargetContextArgs,
    ctx: &Arc<NativeServiceContext>,
    origin: Option<bmux_plugin::StreamOrigin>,
) -> Result<AttachRetargetReady, AttachStop> {
    let deadline = CallerDeadline::of(ctx);
    let client_id = caller_client_id(ctx)?;
    let owners = owners::owners(host)?;
    let context_id = req.context_id;
    let (next_session_id, selection_revision) = retarget_session(&owners, ctx, context_id).await?;
    session_pin_allows(host, client_id, next_session_id)?;
    if !owners::session_exists(&owners, next_session_id).await? {
        return Err(AttachCommandError::SessionNotFound.into());
    }
    let write_allowed = session_write_allowed(host, ctx, next_session_id, client_id).await?;
    let can_write = req.can_write && write_allowed;

    mark_selection_transitioning(host, client_id);
    let reservation =
        reserve_selection_from(owners::invocation_port(ctx)?, selection_revision).await?;
    let retargeted = retarget_stream(host, &req, deadline, client_id, next_session_id).await;
    let (cols, rows, top, right, bottom, left) = match retargeted {
        Ok(viewport) => viewport,
        Err(stop) => {
            // Nothing was retargeted (a runtime still starting included): hand
            // the selection back; only a release that failed outranks `stop`.
            release_selection(ctx, reservation.revision, &stop).await?;
            return Err(stop);
        }
    };
    owners::report_attached_stream(&owners, client_id, Some(next_session_id)).await?;
    commit_selection(ctx, reservation.revision, Some(context_id), next_session_id).await?;
    on_pool(host, ctx, move |host, _| {
        let runtime = host
            .registered_session_runtime()
            .ok_or_else(|| failed("pane-runtime manager handle not registered"))?;
        runtime
            .0
            .set_client_write_permission(next_session_id, client_id, can_write);
        set_attached_stream_bound(host, client_id, next_session_id, origin);
        host.emit_attach_view_changed_for_layout(next_session_id);
        Ok::<_, AttachCommandError>(())
    })
    .await?;

    Ok(AttachRetargetReady {
        session_id: next_session_id.0,
        context_id: Some(context_id),
        can_write,
        cols,
        rows,
        top_inset: top,
        right_inset: right,
        bottom_inset: bottom,
        left_inset: left,
    })
}

pub fn set_client_attach_policy(
    host: &crate::runtime::PaneRuntimeHost,
    req: SetClientAttachPolicyArgs,
    ctx: &NativeServiceContext,
) -> Result<u8, AttachCommandError> {
    let client_id = caller_client_id(ctx)?;
    with_clients(host, |clients| {
        if req.allow_detach {
            clients.detach_disallowed.remove(&client_id);
        } else {
            clients.detach_disallowed.insert(client_id);
        }
    });
    Ok(u8::from(req.allow_detach))
}

/// Restrict the calling connection for the rest of its life. A restriction
/// once set stays: a later call can add one, never lift one. Denying input
/// also takes write permission from the stream the client has open now.
pub fn restrict_client(
    host: &crate::runtime::PaneRuntimeHost,
    req: RestrictClientArgs,
    ctx: &NativeServiceContext,
) -> Result<u8, AttachCommandError> {
    let client_id = caller_client_id(ctx)?;
    let current = attached_stream(host, client_id);
    with_restrictions(host, |r| {
        if req.deny_input {
            r.input_denied.insert(client_id);
        }
        if req.pin_session {
            r.pinned.entry(client_id).or_insert(current);
        }
    })
    .ok_or_else(|| failed("client restrictions unavailable"))?;
    if req.deny_input
        && let Some(session) = current
        && let Some(runtime) = host.registered_session_runtime()
    {
        runtime
            .0
            .set_client_write_permission(session, client_id, false);
    }
    if req.deny_input {
        crate::runtime::focus_events::client_restricted(host);
    }
    Ok(u8::from(req.deny_input) | (u8::from(req.pin_session) << 1))
}

pub async fn detach(
    host: &crate::runtime::PaneRuntimeHost,
    ctx: &Arc<NativeServiceContext>,
) -> Result<u8, AttachCommandError> {
    let client_id = caller_client_id(ctx)?;
    let ended = match on_pool(host, ctx, move |host, _| end_stream(host, client_id)).await? {
        // An observer's detach ends its observation and keeps its fence.
        Ended::Observation => return Ok(0),
        Ended::Stream(ended) => ended,
    };
    let owners = owners::owners(host)?;
    if ended.is_some() {
        owners::report_attached_stream(&owners, client_id, None).await?;
    }
    // Clear the selection, so later lookups (and the client's session
    // membership) see the detach.
    owners::clear_caller_selection(ctx).await?;
    Ok(0)
}

/// `attach-detach-clients-v1.detach-clients`. The clients plugin picks the
/// client, so that one of another principal is never detached.
async fn detach_clients(
    host: &crate::runtime::PaneRuntimeHost,
    ctx: &Arc<NativeServiceContext>,
    client: Option<Uuid>,
    pane: Option<Uuid>,
    others: bool,
) -> Result<detach_api::DetachedClients, String> {
    let (client, shown) = match pane {
        Some(pane) if client.is_none() => {
            on_pool(host, ctx, move |host, _| pane_viewer(host, pane))
                .await
                .map_err(reason)?
        }
        _ => (client, None),
    };
    let target = owners::command_target(ctx, client, shown)
        .await
        .map_err(reason)?
        .map_err(|why| {
            if others {
                format!("{why}; with --others, --client names the one to keep")
            } else {
                why
            }
        })?;
    let clients = if others {
        target.others
    } else {
        vec![target.client_id]
    };
    let owners = owners::owners(host).map_err(reason)?;
    let mut outcome = detach_api::DetachedClients {
        detached: Vec::new(),
        refused: Vec::new(),
        failed: Vec::new(),
    };
    for client in clients {
        let may_detach = with_clients(host, |clients| {
            !clients.detach_disallowed.contains(&ClientId(client))
        });
        if !may_detach {
            outcome.refused.push(client);
            continue;
        }
        let detached = async {
            on_pool(host, ctx, move |host, _| end_stream(host, ClientId(client)))
                .await
                .map_err(reason)?;
            owners::report_detached(&owners, client).await
        };
        match detached.await {
            Ok(()) => outcome.detached.push(client),
            Err(reason) => outcome.failed.push(detach_api::DetachFailure {
                client_id: client,
                reason,
            }),
        }
    }
    Ok(outcome)
}

/// Who looks at `pane`: the client whose own it is, or the session it shows in.
/// Neither for a pane of every session, or one this server does not have.
fn pane_viewer(
    host: &crate::runtime::PaneRuntimeHost,
    pane: Uuid,
) -> Result<(Option<Uuid>, Option<SessionId>), AttachCommandError> {
    let runtime = host
        .registered_session_runtime()
        .ok_or_else(|| failed("pane-runtime manager handle not registered"))?;
    let Some(session) = runtime
        .0
        .list_pane_processes()
        .into_iter()
        .find(|process| process.pane_id == pane)
        .map(|process| process.session_id)
    else {
        return Ok((None, None));
    };
    Ok(runtime
        .0
        .list_floating_panes(session)
        .map_err(|error| failed(error.to_string()))?
        .into_iter()
        .find(|surface| surface.pane_id == pane)
        .map_or((None, Some(session)), |surface| {
            match (surface.scope, surface.client_id) {
                (FloatingPaneScope::ServerGlobal, _) => (None, None),
                (FloatingPaneScope::ClientGlobal, Some(client)) => (Some(client.0), None),
                // One without a client shows in its own session only.
                _ => (None, Some(session)),
            }
        }))
}

fn reason(error: AttachCommandError) -> String {
    match error {
        AttachCommandError::Failed { reason } => reason,
        other => format!("{other:?}"),
    }
}

/// What a detach ended.
enum Ended {
    /// An observer's observation.
    Observation,
    /// An attach stream, with the session it showed (if it showed one).
    Stream(Option<SessionId>),
}

/// End `client_id`'s attach stream (or an observer's observation).
fn end_stream(
    host: &crate::runtime::PaneRuntimeHost,
    client_id: ClientId,
) -> Result<Ended, AttachCommandError> {
    if observer_identity(host, client_id) {
        let session = host
            .observers()
            .lock()
            .map_err(|_| failed("observer identities unavailable"))?
            .clients
            .get(&client_id)
            .map(|(_, session)| *session);
        if let Some(session) = session {
            let runtime = host
                .registered_session_runtime()
                .ok_or_else(|| failed("runtime unavailable"))?;
            runtime.0.end_attach(session, client_id);
        }
        return Ok(Ended::Observation);
    }
    if with_clients(host, |clients| {
        clients.detach_disallowed.contains(&client_id)
    }) {
        return Err(failed("detach is disabled for this connection"));
    }
    let runtime = host
        .registered_session_runtime()
        .ok_or_else(|| failed("pane-runtime manager handle not registered"))?;
    let stream = attached_stream(host, client_id);
    if let Some(stream_session) = stream {
        runtime.0.end_attach(stream_session, client_id);
        runtime
            .0
            .set_client_write_permission(stream_session, client_id, false);
        set_attached_stream(host, client_id, None);
        host.publish_pane_event(PaneEvent::ClientDetached {
            session_id: stream_session.0,
        });
    }
    Ok(Ended::Stream(stream))
}

// ── attach-viewport-owner-v1 ─────────────────────────────────────────────

fn viewport_owner_error(error: SessionRuntimeError) -> AttachCommandError {
    match error {
        SessionRuntimeError::NotFound => AttachCommandError::SessionNotFound,
        SessionRuntimeError::NotAttached => failed("client is not attached to session runtime"),
        other => failed(format!("viewport ownership failed: {other:?}")),
    }
}

fn viewport_ownership_record(
    session_id: SessionId,
    ownership: crate::runtime::ViewportOwnership,
) -> ViewportOwnership {
    use crate::runtime::viewport_owner::SizingPolicy;
    let (cols, rows, top_inset, right_inset, bottom_inset, left_inset) =
        ownership.viewport.map_or((0, 0, 0, 0, 0, 0), |viewport| {
            (
                viewport.cols,
                viewport.rows,
                viewport.top_inset,
                viewport.right_inset,
                viewport.bottom_inset,
                viewport.left_inset,
            )
        });
    ViewportOwnership {
        session_id: session_id.0,
        policy: match ownership.policy {
            SizingPolicy::Latest => ViewportSizingPolicy::Latest,
            SizingPolicy::First => ViewportSizingPolicy::First,
            SizingPolicy::Largest => ViewportSizingPolicy::Largest,
            SizingPolicy::Smallest => ViewportSizingPolicy::Smallest,
        },
        cols,
        rows,
        top_inset,
        right_inset,
        bottom_inset,
        left_inset,
        owner_client_id: ownership.owner.map(|owner| owner.0),
        owner_label: ownership.owner_label,
        caller_is_owner: ownership.caller_is_owner,
    }
}

pub async fn claim_viewport(
    host: &crate::runtime::PaneRuntimeHost,
    req: ClaimViewportRequest,
    ctx: &Arc<NativeServiceContext>,
) -> AttachOutcome<ViewportOwnership> {
    let client_id = match caller_client_id(ctx) {
        Ok(client_id) => client_id,
        Err(error) => return Ok(Err(error)),
    };
    super::output_push::client_input(host, client_id.0);
    let session_id = SessionId(req.session_id);
    // Sizing the session's panes is input, as for `attach-set-viewport`.
    match session_action_allowed(host, ctx, session_id, client_id, "pane.resize").await {
        Ok(true) => {}
        Ok(false) => {
            return Ok(Err(AttachCommandError::Denied {
                reason: "the policy does not let this client resize it".to_string(),
            }));
        }
        Err(error) => return Ok(Err(error)),
    }
    blocking_step(host, ctx, move |host, _| {
        claim_viewport_for(host, &req, client_id)
    })
    .await
}

fn claim_viewport_for(
    host: &crate::runtime::PaneRuntimeHost,
    req: &ClaimViewportRequest,
    client_id: ClientId,
) -> Result<ViewportOwnership, AttachCommandError> {
    let session_id = SessionId(req.session_id);
    let ownership = crate::runtime::claim_viewport(
        host,
        session_id,
        client_id,
        req.cols,
        req.rows,
        (
            req.top_inset,
            req.right_inset,
            req.bottom_inset,
            req.left_inset,
        ),
        (req.cell_pixel_w, req.cell_pixel_h),
    )
    .map_err(viewport_owner_error)?;
    Ok(viewport_ownership_record(session_id, ownership))
}

pub fn current_viewport_owner(
    host: &crate::runtime::PaneRuntimeHost,
    req: &CurrentViewportOwnerRequest,
    ctx: &NativeServiceContext,
) -> Result<ViewportOwnership, AttachCommandError> {
    let client_id = caller_client_id(ctx)?;
    let session_id = SessionId(req.session_id);
    let ownership = crate::runtime::viewport_ownership(host, session_id, client_id)
        .map_err(viewport_owner_error)?;
    Ok(viewport_ownership_record(session_id, ownership))
}

pub fn set_client_label(
    host: &crate::runtime::PaneRuntimeHost,
    req: &SetClientLabelRequest,
    ctx: &NativeServiceContext,
) -> Result<(), AttachCommandError> {
    let client_id = caller_client_id(ctx)?;
    crate::runtime::set_client_label(host, client_id, &req.label).map_err(viewport_owner_error)
}

// ── Generated providers ──────────────────────────────────────────────────

/// The checks every pane-runtime provider call passes first: an observer
/// connection only observes, and the caller's provenance admits the route.
fn admit(host: &crate::runtime::PaneRuntimeHost, ctx: &NativeServiceContext) -> author::Result<()> {
    admit_origin(host, ctx).map(|_| ())
}

fn admit_origin(
    host: &crate::runtime::PaneRuntimeHost,
    ctx: &NativeServiceContext,
) -> author::Result<bmux_plugin::StreamOrigin> {
    if let Some(client) = ctx.caller_client_id
        && !observer_operation_allowed(
            host,
            ClientId(client),
            &ctx.request.service.interface_id,
            &ctx.request.operation,
        )
    {
        return Err(author::Error::failed(
            "observer connection cannot mutate pane runtime",
        ));
    }
    super::execution::authorize_route_origin(ctx).map_err(|response| {
        author::Error::failed(
            response
                .error
                .map_or_else(|| "route not authorized".to_string(), |error| error.message),
        )
    })
}

impl crate::PaneRuntimePlugin {
    /// This activation's host and the host's context of an attach call.
    pub(super) fn attach_invocation(
        &self,
        cx: &Call,
    ) -> author::Result<(crate::runtime::PaneRuntimeHost, Arc<NativeServiceContext>)> {
        let ctx = cx.service_context().cloned().ok_or_else(|| {
            author::Error::unavailable("attach commands answer host-routed invocations")
        })?;
        Ok((self.host(), ctx))
    }

    /// An admitted attach call, for a handler that awaits typed services.
    pub(super) async fn admitted(
        &self,
        cx: &Call,
    ) -> author::Result<(crate::runtime::PaneRuntimeHost, Arc<NativeServiceContext>)> {
        let (host, ctx, _) = self.admitted_with_origin(cx).await?;
        Ok((host, ctx))
    }

    /// An admitted attach call together with its authenticated stream origin.
    async fn admitted_with_origin(
        &self,
        cx: &Call,
    ) -> author::Result<(
        crate::runtime::PaneRuntimeHost,
        Arc<NativeServiceContext>,
        bmux_plugin::StreamOrigin,
    )> {
        let (host, ctx) = self.attach_invocation(cx)?;
        let origin = blocking_step(&host, &ctx, admit_origin).await??;
        Ok((host, ctx, origin))
    }

    /// Admit an attach call and run its synchronous handler on the host's
    /// blocking pool.
    pub(super) async fn attach_sync<T: Send + 'static>(
        &self,
        cx: &Call,
        handler: impl FnOnce(&crate::runtime::PaneRuntimeHost, &NativeServiceContext) -> T
        + Send
        + 'static,
    ) -> author::Result<T> {
        let (host, ctx) = self.attach_invocation(cx)?;
        attach_sync(host, ctx, handler).await
    }
}

/// Run an admitted call's synchronous handler on the host's blocking pool
/// under the invocation's input authority (its queued PTY writes settle
/// before it answers).
pub(super) async fn settled_admitted<T: Send + 'static>(
    host: crate::runtime::PaneRuntimeHost,
    ctx: Arc<NativeServiceContext>,
    handler: impl FnOnce(&crate::runtime::PaneRuntimeHost, &NativeServiceContext) -> T + Send + 'static,
) -> author::Result<T> {
    blocking_step(&host, &ctx, move |host, ctx| {
        crate::runtime::input_authority::with_local_settled(host, ctx.clone(), || {
            handler(host, ctx)
        })
    })
    .await?
    .map_err(author::Error::failed)
}

/// Admit an attach call and run its synchronous handler on the host's
/// blocking pool.
async fn attach_sync<T: Send + 'static>(
    host: crate::runtime::PaneRuntimeHost,
    ctx: Arc<NativeServiceContext>,
    handler: impl FnOnce(&crate::runtime::PaneRuntimeHost, &NativeServiceContext) -> T + Send + 'static,
) -> author::Result<T> {
    blocking_step(&host, &ctx, move |host, ctx| {
        admit(host, ctx)?;
        Ok(handler(host, ctx))
    })
    .await?
}

impl api::v1::AttachRuntimeCommands for crate::PaneRuntimePlugin {
    async fn observer_grant(
        &self,
        cx: &Call,
        selector: SessionSelector,
    ) -> AttachOutcome<AttachGrantRecord> {
        let (host, ctx) = self.admitted(cx).await?;
        Ok(observer_grant(&host, ObserverGrantArgs { selector }, &ctx).await)
    }

    async fn observer_open(
        &self,
        cx: &Call,
        session_id: Uuid,
        attach_token: Uuid,
    ) -> AttachOutcome<AttachReady> {
        self.attach_sync(cx, move |host, ctx| {
            observer_open(
                host,
                &AttachOpenArgs {
                    session_id,
                    attach_token,
                },
                ctx,
            )
        })
        .await
    }

    async fn attach_session(
        &self,
        cx: &Call,
        selector: SessionSelector,
        can_write: bool,
    ) -> AttachOutcome<AttachGrantRecord> {
        let (host, ctx) = self.admitted(cx).await?;
        Ok(attach_session(
            &host,
            AttachSessionArgs {
                selector,
                can_write,
            },
            &ctx,
        )
        .await)
    }

    async fn attach_context(
        &self,
        cx: &Call,
        selector: ContextSelector,
        can_write: bool,
    ) -> AttachOutcome<AttachGrantRecord> {
        let (host, ctx) = self.admitted(cx).await?;
        Ok(attach_context(
            &host,
            AttachContextArgs {
                selector,
                can_write,
            },
            &ctx,
        )
        .await)
    }

    async fn attach_open(
        &self,
        cx: &Call,
        session_id: Uuid,
        attach_token: Uuid,
    ) -> AttachOutcome<AttachReady> {
        let (host, ctx, origin) = self.admitted_with_origin(cx).await?;
        answer(
            attach_open(
                &host,
                AttachOpenArgs {
                    session_id,
                    attach_token,
                },
                &ctx,
                Some(origin),
            )
            .await,
        )
    }

    async fn input_producer_barriers_v2(
        &self,
        cx: &Call,
    ) -> AttachOutcome<Vec<api::InputProducerBarrierV2>> {
        self.attach_sync(cx, input_producer_barriers).await
    }

    async fn acknowledge_input_producer_barrier_v2(
        &self,
        cx: &Call,
        pane_id: Uuid,
        nonce: Uuid,
        generation: u64,
        supported: bool,
    ) -> AttachOutcome<bool> {
        self.attach_sync(cx, move |host, ctx| {
            acknowledge_input_producer_barrier(
                host,
                &AcknowledgeInputProducerBarrierArgs {
                    pane_id,
                    nonce,
                    generation,
                    supported,
                },
                ctx,
            )
        })
        .await
    }

    async fn suppress_pane_input_capture_v1(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_id: Uuid,
    ) -> AttachOutcome<bool> {
        let (host, ctx) = self.attach_invocation(cx)?;
        let selected = match owners::caller_selection(&ctx).await {
            Ok(selection) => selection.session_id.map(SessionId),
            Err(error) => return Ok(Err(error)),
        };
        attach_sync(host, ctx, move |host, ctx| {
            suppress_pane_input_capture(
                host,
                &SuppressPaneInputCaptureArgs {
                    session_id,
                    pane_id,
                },
                ctx,
                selected,
            )
        })
        .await
    }

    async fn attach_input(
        &self,
        cx: &Call,
        session_id: Uuid,
        data: Vec<u8>,
    ) -> AttachOutcome<api::AttachInputAccepted> {
        let (host, ctx) = self.attach_invocation(cx)?;
        if ctx.cancellation.is_cancelled() {
            return Err(author::Error::failed("attach input cancelled"));
        }
        if let Some(client) = ctx.caller_client_id {
            super::output_push::client_input(&host, client);
            match fast_local_attach_input_check(&host, ClientId(client), SessionId(session_id)) {
                Some(FastInputDecision::Allow) => {
                    let target = InputTarget {
                        selected: Some(SessionId(session_id)),
                        cleared: false,
                    };
                    return crate::runtime::input_authority::with_local_settled_async(
                        &host,
                        Arc::clone(&ctx),
                        || attach_input(&host, AttachInputArgs { session_id, data }, &ctx, target),
                    )
                    .await
                    .map_err(author::Error::failed);
                }
                Some(FastInputDecision::DenyObserver) => {
                    return Err(author::Error::failed(
                        "observer connection cannot mutate pane runtime",
                    ));
                }
                Some(FastInputDecision::Deny { reason }) => {
                    return Ok(Err(AttachCommandError::Denied { reason }));
                }
                None => {}
            }
        }
        let target = match input_target(&host, &ctx).await {
            Ok(target) => target,
            Err(error) => return Ok(Err(error)),
        };
        // The input is written under the invocation's authority, and the
        // call answers once each queued PTY write settled.
        attach_sync(host, ctx, move |host, ctx| {
            crate::runtime::input_authority::with_local_settled(host, ctx.clone(), || {
                attach_input(host, AttachInputArgs { session_id, data }, ctx, target)
            })
        })
        .await?
        .map_err(author::Error::failed)
    }

    async fn attach_output(
        &self,
        cx: &Call,
        session_id: Uuid,
        max_bytes: u32,
    ) -> AttachOutcome<AttachOutputRecord> {
        self.attach_sync(cx, move |host, ctx| {
            attach_output(
                host,
                &AttachOutputArgs {
                    session_id,
                    max_bytes,
                },
                ctx,
            )
        })
        .await
    }

    async fn observe_viewport(
        &self,
        cx: &Call,
        session_id: Uuid,
        cols: u16,
        rows: u16,
    ) -> AttachOutcome<AttachViewportSet> {
        let (host, ctx) = self.admitted(cx).await?;
        let request = ObserveViewportArgs {
            session_id,
            cols,
            rows,
        };
        let viewport = on_pool(&host, &ctx, move |host, ctx| {
            observe_viewport(host, &request, ctx)
        })
        .await;
        Ok(with_current_context(&host, &ctx, viewport).await)
    }

    async fn attach_set_viewport(
        &self,
        cx: &Call,
        session_id: Uuid,
        cols: u16,
        rows: u16,
        top_inset: u16,
        right_inset: u16,
        bottom_inset: u16,
        left_inset: u16,
        cell_pixel_w: u16,
        cell_pixel_h: u16,
    ) -> AttachOutcome<AttachViewportSet> {
        let (host, ctx) = self.admitted(cx).await?;
        Ok(attach_set_viewport(
            &host,
            AttachSetViewportArgs {
                session_id,
                cols,
                rows,
                top_inset,
                right_inset,
                bottom_inset,
                left_inset,
                cell_pixel_width: cell_pixel_w,
                cell_pixel_height: cell_pixel_h,
            },
            &ctx,
        )
        .await)
    }

    async fn attach_retarget_context(
        &self,
        cx: &Call,
        context_id: Uuid,
        can_write: bool,
        cols: u16,
        rows: u16,
        top_inset: u16,
        right_inset: u16,
        bottom_inset: u16,
        left_inset: u16,
        cell_pixel_w: u16,
        cell_pixel_h: u16,
    ) -> AttachOutcome<AttachRetargetReady> {
        let (host, ctx, origin) = self.admitted_with_origin(cx).await?;
        answer(
            attach_retarget_context(
                &host,
                AttachRetargetContextArgs {
                    context_id,
                    can_write,
                    cols,
                    rows,
                    top_inset,
                    right_inset,
                    bottom_inset,
                    left_inset,
                    cell_pixel_width: cell_pixel_w,
                    cell_pixel_height: cell_pixel_h,
                },
                &ctx,
                Some(origin),
            )
            .await,
        )
    }

    async fn set_client_attach_policy(&self, cx: &Call, allow_detach: bool) -> AttachOutcome<u8> {
        self.attach_sync(cx, move |host, ctx| {
            set_client_attach_policy(host, SetClientAttachPolicyArgs { allow_detach }, ctx)
        })
        .await
    }

    async fn detach(&self, cx: &Call) -> AttachOutcome<u8> {
        let (host, ctx) = self.admitted(cx).await?;
        Ok(detach(&host, &ctx).await)
    }
}

impl restrictions_api::v1::AttachClientRestrictionsV1 for crate::PaneRuntimePlugin {
    async fn restrict_client(
        &self,
        cx: &Call,
        deny_input: bool,
        pin_session: bool,
    ) -> AttachOutcome<u8> {
        self.attach_sync(cx, move |host, ctx| {
            restrict_client(
                host,
                RestrictClientArgs {
                    deny_input,
                    pin_session,
                },
                ctx,
            )
        })
        .await
    }
}

impl images_api::v1::AttachClientImagesV1 for crate::PaneRuntimePlugin {
    async fn report_images(&self, cx: &Call, shown: bool) -> AttachOutcome<()> {
        self.attach_sync(cx, move |host, ctx| {
            host.image_viewers.report(caller_client_id(ctx)?, shown);
            Ok(())
        })
        .await
    }
}

impl detach_api::v1::AttachDetachClientsV1 for crate::PaneRuntimePlugin {
    async fn detach_clients(
        &self,
        cx: &Call,
        client_id: Option<Uuid>,
        pane_id: Option<Uuid>,
        others: bool,
    ) -> author::Result<Result<detach_api::DetachedClients, String>> {
        let (host, ctx) = self.admitted(cx).await?;
        Ok(detach_clients(&host, &ctx, client_id, pane_id, others).await)
    }
}

impl owner_api::v1::AttachViewportOwnerV1 for crate::PaneRuntimePlugin {
    async fn claim_viewport(
        &self,
        cx: &Call,
        session_id: Uuid,
        cols: u16,
        rows: u16,
        top_inset: u16,
        right_inset: u16,
        bottom_inset: u16,
        left_inset: u16,
        cell_pixel_w: u16,
        cell_pixel_h: u16,
    ) -> AttachOutcome<ViewportOwnership> {
        let (host, ctx) = self.admitted(cx).await?;
        claim_viewport(
            &host,
            ClaimViewportRequest {
                session_id,
                cols,
                rows,
                top_inset,
                right_inset,
                bottom_inset,
                left_inset,
                cell_pixel_w,
                cell_pixel_h,
            },
            &ctx,
        )
        .await
    }

    async fn current_viewport_owner(
        &self,
        cx: &Call,
        session_id: Uuid,
    ) -> AttachOutcome<ViewportOwnership> {
        self.attach_sync(cx, move |host, ctx| {
            current_viewport_owner(host, &CurrentViewportOwnerRequest { session_id }, ctx)
        })
        .await
    }

    async fn set_client_label(&self, cx: &Call, label: String) -> AttachOutcome<()> {
        self.attach_sync(cx, move |host, ctx| {
            set_client_label(host, &SetClientLabelRequest { label }, ctx)
        })
        .await
    }
}

impl colors_api::v1::AttachTerminalColorsV1 for crate::PaneRuntimePlugin {
    async fn report_colors(
        &self,
        cx: &Call,
        colors: colors_api::TerminalColors,
    ) -> AttachOutcome<()> {
        self.attach_sync(cx, move |host, ctx| {
            let mut reported = bmux_terminal_protocol::ReportedColors::parse(
                colors.foreground.as_deref(),
                colors.background.as_deref(),
                &colors.palette,
            )
            .map_err(failed)?;
            reported.cursor = colors
                .cursor
                .as_deref()
                .and_then(bmux_terminal_protocol::parse_hex_color);
            crate::runtime::focus_events::set_client_colors(
                host,
                caller_client_id(ctx)?,
                &reported,
                colors.chosen,
            )
            .map_err(|error| failed(format!("failed reporting colors: {error:?}")))
        })
        .await
    }
}

// ── Connections ──────────────────────────────────────────────────────────

// Behavior methods are `async fn` by signature; `connected` and `attached`
// change or read local state and await nothing.
#[allow(clippy::unused_async_trait_impl)]
impl connections::Behavior for crate::PaneRuntimePlugin {
    async fn connected(&self, _cx: &Call, client: Uuid, _principal: Uuid) -> author::Result<()> {
        client_connected(&self.host(), ClientId(client));
        Ok(())
    }

    async fn disconnected(&self, _cx: &Call, client: Uuid) -> author::Result<()> {
        let host = self.host();
        author::blocking("pane-runtime-disconnected", move || {
            client_disconnected(&host, ClientId(client));
        })
        .await
    }

    // Attachments are reported to the clients plugin, which answers this.
    async fn attached(&self, _cx: &Call, _client: Uuid) -> author::Result<bool> {
        Ok(false)
    }
}

#[cfg(test)]
mod selection_tests {
    use super::*;
    /// A clients-selection provider whose `begin` applies (the selection moves to revision 5)
    /// but, when `begin_lost`, its reply never arrives; records each `recover` revision.
    struct SelectionHost {
        begin_lost: bool,
        recovered: std::sync::Mutex<Vec<u64>>,
    }

    impl bmux_plugin::ServiceCaller for SelectionHost {
        fn call_service_async(
            &self,
            request: bmux_plugin_sdk::HostServiceOwnedRequest,
        ) -> bmux_plugin_sdk::definition::PluginFuture<'_, bmux_plugin_sdk::Result<Vec<u8>>>
        {
            let result = self.call_service_raw(
                &request.capability,
                request.kind,
                &request.interface,
                &request.operation,
                request.payload,
            );
            Box::pin(std::future::ready(result))
        }

        fn execute_kernel_request(
            &self,
            _: bmux_ipc::Request,
        ) -> bmux_plugin_sdk::Result<bmux_ipc::ResponsePayload> {
            panic!("selection uses generated services")
        }

        fn call_service_raw(
            &self,
            _: &str,
            _: bmux_plugin_sdk::ServiceKind,
            interface: &str,
            operation: &str,
            payload: Vec<u8>,
        ) -> bmux_plugin_sdk::Result<Vec<u8>> {
            use bmux_clients_plugin_api::{
                clients_selection_commands_v1 as commands, clients_selection_state_v1 as state,
            };
            let checked = bmux_plugin_sdk::service_contract::is_checked(&payload);
            let payload = if checked {
                let contract = <bmux_clients_plugin_api::Contract as bmux_plugin_sdk::PluginContract>::service_contract_for(interface).expect("generated contract");
                bmux_plugin_sdk::service_contract::decode_for(interface, contract, &payload)?
                    .to_vec()
            } else {
                payload
            };
            let selection = |revision, suspended| state::Selection {
                revision,
                context_id: None,
                session_id: None,
                suspended,
            };
            let response = match operation {
                "current" => {
                    bmux_plugin_sdk::encode_service_message(&Ok::<_, state::SelectionError>(
                        selection(4, false),
                    ))?
                }
                "begin" if self.begin_lost => {
                    return Err(bmux_plugin_sdk::PluginError::HostTimeout {
                        details: "reply unconfirmed".into(),
                    });
                }
                "begin" => bmux_plugin_sdk::encode_service_message(
                    &Ok::<_, state::SelectionError>(selection(5, true)),
                )?,
                "recover" => {
                    let request: commands::client::RecoverRequest =
                        bmux_plugin_sdk::decode_service_message(&payload)?;
                    self.recovered
                        .lock()
                        .unwrap()
                        .push(request.expected_revision);
                    bmux_plugin_sdk::encode_service_message(&Ok::<_, state::SelectionError>(
                        selection(6, false),
                    ))?
                }
                other => panic!("unexpected selection call {interface}/{other}"),
            };
            Ok(if checked {
                bmux_plugin_sdk::service_contract::encode_response(&response)
            } else {
                response
            })
        }
    }

    #[test]
    fn a_runtime_still_starting_answers_a_timeout_not_a_rejection() {
        let session_id = SessionId(Uuid::nil());
        let stopped = answer::<()>(Err(AttachStop::StillStarting(RuntimeStartPending {
            session_id,
        })))
        .unwrap_err();
        assert_eq!(stopped.code, bmux_plugin_sdk::EXIT_TEMPFAIL);
        assert!(
            author::error_response(&stopped)
                .error
                .unwrap()
                .is_deadline_exceeded()
        );
        assert_eq!(
            answer::<()>(Err(AttachCommandError::SessionNotFound.into())).unwrap(),
            Err(AttachCommandError::SessionNotFound)
        );
        let mut ctx = test_context();
        assert!(CallerDeadline::of(&ctx).remaining().is_none());
        ctx.cancellation = ctx
            .cancellation
            .with_remaining(Some(std::time::Duration::from_secs(5)));
        let remaining = CallerDeadline::of(&ctx).remaining().unwrap();
        assert!(remaining <= std::time::Duration::from_secs(5));
        assert!(remaining > std::time::Duration::from_secs(4));
    }

    #[switchy_async::test]
    async fn a_reservation_whose_reply_was_lost_is_released_not_left_suspended() {
        let lost = SelectionHost {
            begin_lost: true,
            recovered: std::sync::Mutex::new(Vec::new()),
        };
        assert!(reserve_selection(&lost).await.is_err());
        // Only the reservation this begin would have made (revision 4 + 1) is released.
        assert_eq!(*lost.recovered.lock().unwrap(), [5]);

        let confirmed = SelectionHost {
            begin_lost: false,
            recovered: std::sync::Mutex::new(Vec::new()),
        };
        assert_eq!(reserve_selection(&confirmed).await.unwrap().revision, 5);
        assert!(confirmed.recovered.lock().unwrap().is_empty());
    }

    #[test]
    fn restricted_clients_cannot_write_or_leave_their_session_until_they_disconnect() {
        let host = crate::runtime::PaneRuntimeHost::detached();
        let host = &host;
        let client = ClientId(crate::ids::new_uuid());
        let other = ClientId(crate::ids::new_uuid());
        let (first, second) = (
            SessionId(crate::ids::new_uuid()),
            SessionId(crate::ids::new_uuid()),
        );
        client_connected(host, client);
        assert!(!input_denied(host, client));
        with_restrictions(host, |r| {
            r.input_denied.insert(client);
            r.pinned.insert(client, None);
        });
        assert!(input_denied(host, client));
        assert!(!input_denied(host, other));
        // Pinned to the first session it opens, and only that one.
        assert!(session_pin_allows(host, client, second).is_ok());
        set_attached_stream(host, client, Some(first));
        set_attached_stream(host, client, Some(second));
        assert!(session_pin_allows(host, client, first).is_ok());
        assert!(session_pin_allows(host, client, second).is_err());
        assert!(session_pin_allows(host, other, second).is_ok());
        client_disconnected(host, client);
        assert!(!input_denied(host, client));
        assert!(session_pin_allows(host, client, second).is_ok());
    }

    #[test]
    fn a_disconnect_reclaims_its_observer_identity_and_detach_keeps_the_fence() {
        let host = crate::runtime::PaneRuntimeHost::detached();
        let host = &host;
        let (live, retired) = (
            ClientId(crate::ids::new_uuid()),
            ClientId(crate::ids::new_uuid()),
        );
        let session = SessionId(crate::ids::new_uuid());
        client_connected(host, live);
        client_connected(host, retired);
        mark_test_observer(host, live, session);
        mark_test_observer(host, retired, session);
        // Detaching is not disconnecting: the observer stays read-only (with
        // no runtime here the detach itself fails, after the same check).
        let _ = end_stream(host, live);
        assert!(observer_identity(host, live));
        client_disconnected(host, retired);
        assert!(observer_identity(host, live));
        assert!(!observer_identity(host, retired));
        assert!(!with_clients(host, |clients| clients
            .connected
            .contains(&retired)));
    }

    #[test]
    fn observer_teardown_reclaims_capacity_and_expiry_only_removes_pending_grant() {
        let live = ClientId(crate::ids::new_uuid());
        let session = SessionId(crate::ids::new_uuid());
        let mut identities = ObserverIdentities::default();
        let live_token = crate::ids::new_uuid();
        identities.clients.insert(live, (live_token, session));
        identities.pending_expiry.insert(live, 100);
        // More than the admission cap over time must not exhaust the registry.
        for _ in 0..5000 {
            let retired = ClientId(crate::ids::new_uuid());
            identities
                .clients
                .insert(retired, (crate::ids::new_uuid(), session));
            identities.pending_expiry.insert(retired, 100);
            assert_eq!(identities.forget(retired), Some(session));
            assert_eq!(identities.clients.len(), 1);
            assert_eq!(identities.pending_expiry.len(), 1);
        }
        identities.expire_pending(99);
        assert_eq!(identities.clients[&live].0, live_token);
        identities.expire_pending(100);
        assert!(identities.pending_expiry.is_empty());
        assert!(identities.clients.contains_key(&live));
        assert!(identities.clients[&live].0.is_nil());
        assert!(matches!(
            identities.consume_grant(live, live_token, session, || panic!("expired grant")),
            Err(AttachCommandError::InvalidGrant)
        ));
    }

    #[test]
    fn observer_grant_preserves_owner_session_expiry_and_single_use() {
        let owner = ClientId(crate::ids::new_uuid());
        let other = ClientId(crate::ids::new_uuid());
        let session = SessionId(crate::ids::new_uuid());
        let token = crate::ids::new_uuid();
        let mut identities = ObserverIdentities::default();
        identities.clients.insert(owner, (token, session));
        for (client, request_token, request_session) in [
            (other, token, session),
            (owner, crate::ids::new_uuid(), session),
            (owner, token, SessionId(crate::ids::new_uuid())),
        ] {
            assert!(matches!(
                identities.consume_grant(client, request_token, request_session, || panic!(
                    "invalid owner must not consume grant"
                )),
                Err(AttachCommandError::InvalidGrant)
            ));
        }
        assert!(matches!(
            identities.consume_grant(owner, token, session, || Err(
                AttachTokenValidationError::Expired
            )),
            Err(AttachCommandError::ExpiredGrant)
        ));
        assert!(matches!(
            identities.consume_grant(owner, token, session, || Err(
                AttachTokenValidationError::SessionMismatch
            )),
            Err(AttachCommandError::InvalidGrant)
        ));
        identities
            .consume_grant(owner, token, session, || Ok(()))
            .unwrap();
        assert!(identities.clients.contains_key(&owner));
        assert!(matches!(
            identities.consume_grant(owner, token, session, || panic!("replayed grant")),
            Err(AttachCommandError::InvalidGrant)
        ));
        assert!(matches!(
            identities.consume_grant(owner, Uuid::nil(), session, || panic!("nil grant")),
            Err(AttachCommandError::InvalidGrant)
        ));
    }

    #[test]
    fn observer_route_fence_is_absorbing_and_owner_specific() {
        let host = crate::runtime::PaneRuntimeHost::detached();
        let host = &host;
        let observer = ClientId(crate::ids::new_uuid());
        let ordinary = ClientId(crate::ids::new_uuid());
        mark_test_observer(host, observer, SessionId(crate::ids::new_uuid()));
        for (interface, operation) in [
            ("attach-runtime-commands", "attach-input"),
            ("attach-runtime-commands", "attach-set-viewport"),
            ("attach-runtime-commands", "attach-open"),
            ("attach-runtime-commands", "attach-session"),
            ("attach-runtime-commands", "attach-context"),
            ("attach-runtime-commands", "attach-retarget-context"),
            ("pane-runtime-commands", "focus-pane"),
            ("pane-runtime-commands", "pane-set-pty-size"),
        ] {
            assert!(!observer_operation_allowed(
                host, observer, interface, operation
            ));
            assert!(observer_operation_allowed(
                host, ordinary, interface, operation
            ));
        }
        assert!(observer_operation_allowed(
            host,
            observer,
            "attach-runtime-state/v3",
            "attach-snapshot"
        ));
        // An observer reads its replicas' grids the way any attachment does:
        // without `frames` it never sees a session no one else attached to.
        for operation in ["capabilities", "snapshots", "snapshot", "frames", "windows"] {
            assert!(observer_operation_allowed(
                host,
                observer,
                "pane-runtime-pointer-grid-v3",
                operation
            ));
        }
        assert!(observer_operation_allowed(
            host,
            observer,
            "attach-runtime-commands",
            "observe-viewport"
        ));
        assert!(observer_operation_allowed(
            host,
            observer,
            "attach-runtime-commands",
            "detach"
        ));
        // Detach/grant consumption must not erase the connection's fence.
        assert!(observer_identity(host, observer));
    }

    /// Input from an invocation whose caller reads no reply is queued,
    /// admitted and authorized as settled input is, but the invocation does
    /// not wait for it to be written (it would wait out the settlement
    /// timeout here: nothing writes it).
    #[switchy_async::test]
    async fn an_unanswered_invocation_queues_input_without_waiting_for_it() {
        use crate::runtime::PaneRuntimeCommand;
        use crate::runtime::input_authority::{
            WriteReceiptSender, settled_local_command, with_local_settled_async,
        };
        let host = crate::runtime::PaneRuntimeHost::detached();
        let mut ctx = test_context();
        ctx.cancellation = ctx.cancellation.with_reply_expected(false);
        let session = SessionId(crate::ids::new_uuid());
        let started = switchy_time::Instant::now();
        let command = with_local_settled_async(&host, ctx, || {
            settled_local_command(&host, b"typed".to_vec(), session)
        })
        .await
        .unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        match command {
            Ok(PaneRuntimeCommand::AdmittedInput(bytes, WriteReceiptSender::Discard, _, _)) => {
                assert_eq!(bytes, b"typed");
            }
            Ok(_) => panic!("expected admitted input nobody waits for"),
            Err(error) => panic!("input refused: {error:?}"),
        }
    }

    fn test_context() -> NativeServiceContext {
        use bmux_plugin_sdk::{
            ApiVersion, HostConnectionInfo, HostMetadata, HostScope, ProviderId, RegisteredService,
            ServiceKind, ServiceRequest,
        };
        NativeServiceContext {
            host_service_port: None,
            plugin_id: "bmux.pane_runtime".into(),
            request: ServiceRequest {
                caller_plugin_id: String::new(),
                service: RegisteredService {
                    capability: HostScope::new("bmux.pane_runtime.write").unwrap(),
                    kind: ServiceKind::Command,
                    interface_id: "attach-runtime-commands".into(),
                    provider: ProviderId::Plugin("bmux.pane_runtime".into()),
                },
                operation: "attach-open".into(),
                payload: vec![],
            },
            required_capabilities: [].into(),
            provided_capabilities: [].into(),
            services: [].into(),
            available_capabilities: [].into(),
            enabled_plugins: [].into(),
            plugin_search_roots: [].into(),
            host: HostMetadata {
                product_name: "bmux".into(),
                product_version: "test".into(),
                plugin_api_version: ApiVersion::new(1, 0),
                plugin_abi_version: ApiVersion::new(1, 0),
            },
            connection: HostConnectionInfo {
                config_dir: String::new(),
                config_dir_candidates: vec![],
                runtime_dir: String::new(),
                data_dir: String::new(),
                state_dir: String::new(),
            },
            settings: None,
            plugin_settings_map: std::collections::BTreeMap::new().into(),
            caller_client_id: None,
            cancellation: bmux_plugin_sdk::CancellationToken::default(),
            host_kernel_bridge: None,
        }
    }

    #[switchy_async::test]
    async fn absent_permissions_is_local_fallback_but_enabled_missing_principal_fails_closed() {
        let host = crate::runtime::PaneRuntimeHost::detached();
        let host = &host;
        let mut context = test_context();
        let session = SessionId(crate::ids::new_uuid());
        let client = ClientId(crate::ids::new_uuid());
        assert!(
            session_write_allowed(host, &context, session, client)
                .await
                .unwrap()
        );
        context.enabled_plugins = ["bmux.permissions".into()].into();
        assert!(
            session_write_allowed(host, &context, session, client)
                .await
                .is_err()
        );
    }

    #[test]
    fn stale_and_suspended_input_targets_are_rejected() {
        let old = SessionId(Uuid::from_u128(1));
        let current = SessionId(Uuid::from_u128(2));
        assert!(validate_input_selection(Some(current), current).is_ok());
        assert!(matches!(
            validate_input_selection(Some(current), old),
            Err(AttachCommandError::Denied { .. })
        ));
        assert!(matches!(
            validate_input_selection(None, old),
            Err(AttachCommandError::Denied { .. })
        ));
    }

    #[switchy_async::test]
    async fn retarget_session_reuses_single_selection_read_for_reservation() {
        use bmux_clients_plugin_api::{
            clients_selection_commands_v1 as commands, clients_selection_state_v1 as state,
        };
        use switchy_thread::sync::atomic::{AtomicUsize, Ordering};

        struct CountingDispatch {
            context_id: Uuid,
            session_id: Uuid,
            current_calls: Arc<AtomicUsize>,
            begin_revisions: Arc<switchy_thread::sync::Mutex<Vec<u64>>>,
        }

        impl CountingDispatch {
            #[allow(clippy::result_large_err)]
            fn handle(
                &self,
                interface: &str,
                operation: &str,
                payload: &[u8],
            ) -> bmux_plugin_sdk::Result<Vec<u8>> {
                let checked = bmux_plugin_sdk::service_contract::is_checked(payload);
                let payload = if checked {
                    let contract = <bmux_clients_plugin_api::Contract as bmux_plugin_sdk::PluginContract>::service_contract_for(interface).expect("generated contract");
                    bmux_plugin_sdk::service_contract::decode_for(interface, contract, payload)?
                        .to_vec()
                } else {
                    payload.to_vec()
                };
                let response = match operation {
                    "current" => {
                        self.current_calls.fetch_add(1, Ordering::SeqCst);
                        bmux_plugin_sdk::encode_service_message(&Ok::<_, state::SelectionError>(
                            state::Selection {
                                revision: 7,
                                context_id: Some(self.context_id),
                                session_id: Some(self.session_id),
                                suspended: false,
                            },
                        ))?
                    }
                    "begin" => {
                        let req: commands::client::BeginRequest =
                            bmux_plugin_sdk::decode_service_message(&payload)?;
                        self.begin_revisions
                            .lock()
                            .unwrap()
                            .push(req.expected_revision);
                        bmux_plugin_sdk::encode_service_message(&Ok::<_, state::SelectionError>(
                            state::Selection {
                                revision: req.expected_revision + 1,
                                context_id: Some(self.context_id),
                                session_id: Some(self.session_id),
                                suspended: true,
                            },
                        ))?
                    }
                    other => panic!("unexpected operation {other}"),
                };
                Ok(if checked {
                    bmux_plugin_sdk::service_contract::encode_response(&response)
                } else {
                    response
                })
            }
        }

        impl bmux_plugin_sdk::HostServiceDispatch for CountingDispatch {
            #[allow(clippy::result_large_err)]
            fn invoke(
                &self,
                _: &bmux_plugin_runtime::InvocationScope,
                request: bmux_plugin_sdk::HostServiceRequest<'_>,
            ) -> bmux_plugin_sdk::Result<Vec<u8>> {
                self.handle(request.interface, request.operation, request.payload)
            }

            fn invoke_async(
                &self,
                _: &bmux_plugin_runtime::InvocationScope,
                request: bmux_plugin_sdk::HostServiceOwnedRequest,
            ) -> bmux_plugin_sdk::definition::PluginFuture<'static, bmux_plugin_sdk::Result<Vec<u8>>>
            {
                let result = self.handle(&request.interface, &request.operation, &request.payload);
                Box::pin(std::future::ready(result))
            }
        }

        let context_id = crate::ids::new_uuid();
        let session_id = crate::ids::new_uuid();
        let current_calls = Arc::new(AtomicUsize::new(0));
        let begin_revisions = Arc::new(switchy_thread::sync::Mutex::new(Vec::<u64>::new()));

        let instance = bmux_plugin_runtime::InstanceScope::new(
            bmux_plugin_runtime::PluginRuntimeScopeId::from_uuid(crate::ids::new_uuid()),
        );
        let activation = instance
            .begin_activation(bmux_plugin_runtime::PluginConcurrencyConfig::Concurrent)
            .unwrap();
        activation.mark_active().unwrap();
        let invocation = activation.begin_invocation().unwrap();
        let port = bmux_plugin_sdk::PluginHostServices::from_bound(
            bmux_plugin_sdk::BoundHostServicePort::new(
                invocation,
                Arc::new(CountingDispatch {
                    context_id,
                    session_id,
                    current_calls: Arc::clone(&current_calls),
                    begin_revisions: Arc::clone(&begin_revisions),
                }),
            ),
        );

        let mut ctx = test_context();
        ctx.host_service_port = Some(port.clone());
        let (resolved_session, revision) = retarget_session(&port, &ctx, context_id).await.unwrap();
        assert_eq!(resolved_session, SessionId(session_id));
        assert_eq!(revision, 7);
        let reservation = reserve_selection_from(&port, revision).await.unwrap();
        assert_eq!(reservation.revision, 8);
        assert_eq!(
            current_calls.load(Ordering::SeqCst),
            1,
            "attach-retarget-context must read clients-selection-state-v1::current only once"
        );
        assert_eq!(*begin_revisions.lock().unwrap(), vec![7]);
    }
}
