//! Which attached client sizes the session this terminal shows.
//!
//! A session has one size. The pane runtime gives it to the client that last
//! used it (`attach-viewport-owner-v1`; see the plugin's `viewport_owner`).
//! This terminal reports its size on every resize and resync without taking
//! the session; it takes it when the terminal is resized while focused, or on
//! the `claim_viewport` action. When another terminal sizes the session, this
//! one shows who does in its status hint and dims the area the session does
//! not reach.
use super::state::AttachViewState;
use crate::pane_runtime_client::{
    ViewportOwnership, ViewportSizingPolicy, claim_attach_viewport, current_viewport_owner,
    set_attach_client_label,
};
use bmux_client::{ClientError, StreamingBmuxClient};
use bmux_ipc::ErrorCode;
use bmux_plugin::ExtensionRect;

/// Whether `error` says the server has no `attach-viewport-owner-v1`.
fn unsupported(error: &ClientError) -> bool {
    error.is_service_absent()
        || matches!(
            error,
            ClientError::ServerError {
                code: ErrorCode::NotFound
                    | ErrorCode::ServiceIncompatible
                    | ErrorCode::UnsupportedRepresentation,
                message,
            } if message.contains("typed dispatch failed")
        )
}

/// Report this terminal's size and take the session's size with it.
/// Falls back to only reporting it when the server cannot (an older server,
/// or a session policy that does not let this client resize).
pub(super) async fn claim_with_geometry(
    client: &mut StreamingBmuxClient,
    view_state: &mut AttachViewState,
    geometry: super::input::TerminalGeometry,
) -> Result<(), ClientError> {
    if view_state.viewport_ownership_unsupported
        || view_state.observation_only
        || geometry.cols == 0
        || geometry.rows == 0
        || view_state
            .viewport_guard
            .as_ref()
            .is_some_and(|guard| !guard())
    {
        return super::runtime::update_attach_viewport_with_geometry(client, view_state, geometry)
            .await;
    }
    let insets = super::runtime::attach_viewport_insets(geometry, view_state);
    match claim_attach_viewport(
        client,
        view_state.attached_id,
        geometry.cols,
        geometry.rows,
        insets.top,
        insets.right,
        insets.bottom,
        insets.left,
    )
    .await
    {
        Ok(ownership) => {
            set_ownership(view_state, Some(ownership));
            Ok(())
        }
        Err(error) => {
            if unsupported(&error) {
                view_state.viewport_ownership_unsupported = true;
            }
            switchy_log::debug!(%error, "attach.viewport.claim_fell_back");
            super::runtime::update_attach_viewport_with_geometry(client, view_state, geometry).await
        }
    }
}

/// Ask who sizes the attached session. Best effort: a failure forgets the
/// answer, and a server without the interface is not asked again.
pub(super) async fn refresh(client: &mut StreamingBmuxClient, view_state: &mut AttachViewState) {
    if view_state.viewport_ownership_unsupported || view_state.observation_only {
        return;
    }
    match current_viewport_owner(client, view_state.attached_id).await {
        Ok(ownership) => set_ownership(view_state, Some(ownership)),
        Err(error) => {
            if unsupported(&error) {
                view_state.viewport_ownership_unsupported = true;
            }
            set_ownership(view_state, None);
        }
    }
}

/// Who sizes a session, read in the background: the session asked about and the answer.
pub(super) type OwnerRead = (switchy_uuid::Uuid, Result<ViewportOwnership, String>);

/// [`refresh`] without holding the attach loop: the answer comes back through `call` and is
/// applied with [`refreshed`]. Keys typed after a focus change need not wait on it. A server
/// without the interface was found out by the first (direct) refresh, and is not asked.
pub(super) fn refresh_in_background(
    view_state: &AttachViewState,
    call: &mut super::background_call::BackgroundCall<OwnerRead>,
) {
    if view_state.viewport_ownership_unsupported || view_state.observation_only {
        return;
    }
    let Some(services) = view_state.async_services.as_ref() else {
        return;
    };
    let session_id = view_state.attached_id;
    call.start(services, move |mut services| async move {
        let ownership = current_viewport_owner(&mut services, session_id)
            .await
            .map_err(|error| error.to_string());
        (session_id, ownership)
    });
}

/// Apply who sizes the session, as a background [`refresh_in_background`] found; an answer
/// about a session no longer shown is dropped.
pub(super) fn refreshed(view_state: &mut AttachViewState, (session_id, ownership): OwnerRead) {
    if session_id != view_state.attached_id {
        return;
    }
    match ownership {
        Ok(ownership) => set_ownership(view_state, Some(ownership)),
        Err(error) => {
            switchy_log::debug!(%error, "attach.viewport.owner_refresh_failed");
            set_ownership(view_state, None);
        }
    }
}

/// How long the "now sizes this session" notice shows.
const OWNER_NOTICE_TTL: std::time::Duration = std::time::Duration::from_secs(4);

fn set_ownership(view_state: &mut AttachViewState, ownership: Option<ViewportOwnership>) {
    if view_state.viewport_ownership != ownership {
        let previous_owner = view_state
            .viewport_ownership
            .as_ref()
            .and_then(|previous| previous.owner_client_id);
        // Say so when another terminal takes the session's size: the session
        // may now be cut off here, with no margin to say who sized it.
        if let Some(current) = ownership.as_ref()
            && !current.caller_is_owner
            && current.owner_client_id.is_some()
            && current.owner_client_id != previous_owner
        {
            let who = current
                .owner_label
                .clone()
                .unwrap_or_else(|| "another client".to_string());
            view_state.set_transient_status(
                format!(
                    "{who} now sizes this session ({}x{})",
                    current.cols, current.rows
                ),
                switchy_time::instant_now(),
                OWNER_NOTICE_TTL,
            );
        }
        view_state.viewport_ownership = ownership;
        // The status hint and the margin fill follow ownership.
        view_state
            .dirty
            .mark_retained_surfaces_dirty(super::state::AttachDirtySource::SceneChanged);
        view_state.dirty.full_pane_redraw = true;
    }
}

/// Name this terminal for other clients' "sized by" hints: the host's label (a
/// device name), else `BMUX_CLIENT_NAME`, else the host name. Best effort.
pub(super) async fn announce_label(client: &mut StreamingBmuxClient, view_state: &AttachViewState) {
    if view_state.viewport_ownership_unsupported || view_state.observation_only {
        return;
    }
    let Some(label) = view_state.client_label.clone().or_else(client_label) else {
        return;
    };
    if let Err(error) = set_attach_client_label(client, label).await {
        switchy_log::debug!(%error, "attach.viewport.label_failed");
    }
}

fn client_label() -> Option<String> {
    switchy_env::var("BMUX_CLIENT_NAME")
        .ok()
        .filter(|name| !name.trim().is_empty())
        .or_else(host_name)
}

#[cfg(all(unix, not(feature = "simulator")))]
fn host_name() -> Option<String> {
    let mut buffer = [0_u8; 256];
    // SAFETY: the buffer is valid for its length; gethostname NUL-terminates
    // within it on success.
    let ok = unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) } == 0;
    let end = buffer.iter().position(|&b| b == 0)?;
    let name = String::from_utf8_lossy(&buffer[..end]).into_owned();
    (ok && !name.is_empty()).then_some(name)
}

#[cfg(any(not(unix), feature = "simulator"))]
fn host_name() -> Option<String> {
    switchy_env::var("COMPUTERNAME")
        .ok()
        .filter(|name| !name.is_empty())
}

/// The area this terminal shows the session in: what its own layout splits
/// (sidebars, bars) leave. The server places the session's scene at this
/// area's origin, whoever sizes it.
pub(super) fn content_area(
    view_state: &AttachViewState,
    geometry: super::input::TerminalGeometry,
) -> ExtensionRect {
    let screen = ExtensionRect::new(0, 0, geometry.cols, geometry.rows);
    bmux_plugin::layout::resolve_plugin_layout(
        screen,
        (1, 1),
        &view_state.presentation_layouts.requests(),
    )
    .map_or(screen, |layout| layout.remaining)
}

/// The session's content size: its viewport without the sizing client's
/// chrome.
fn session_content(ownership: &ViewportOwnership) -> (u16, u16) {
    (
        ownership
            .cols
            .saturating_sub(ownership.left_inset.saturating_add(ownership.right_inset))
            .max(1),
        ownership
            .rows
            .saturating_sub(ownership.top_inset.saturating_add(ownership.bottom_inset))
            .max(1),
    )
}

/// Another terminal sizes the session, and its content does not fit `area`
/// exactly.
fn sized_elsewhere(ownership: &ViewportOwnership, area: ExtensionRect) -> bool {
    ownership.cols > 0
        && ownership.rows > 0
        && !ownership.caller_is_owner
        && session_content(ownership) != (area.w, area.h)
}

/// The status hint when another terminal sizes the session: who does, at what
/// size, and the key that takes it.
pub(super) fn hint(
    view_state: &AttachViewState,
    area: ExtensionRect,
    claim_key: Option<&str>,
) -> Option<String> {
    let ownership = view_state.viewport_ownership.as_ref()?;
    if !sized_elsewhere(ownership, area) {
        return None;
    }
    let (cols, rows) = session_content(ownership);
    let by = match ownership.policy {
        ViewportSizingPolicy::Largest => "the largest client".to_string(),
        ViewportSizingPolicy::Smallest => "the smallest client".to_string(),
        ViewportSizingPolicy::Latest | ViewportSizingPolicy::First => {
            ownership.owner_label.clone().unwrap_or_else(|| {
                ownership.owner_client_id.map_or_else(
                    || "another client".to_string(),
                    |id| format!("client {}", &id.to_string()[..8]),
                )
            })
        }
    };
    let take = match (ownership.policy, claim_key) {
        (ViewportSizingPolicy::Latest, Some(key)) => format!(" | {key} take"),
        _ => String::new(),
    };
    Some(format!("sized by {by} ({cols}x{rows}){take}"))
}

/// The session's content on this screen (at `area`'s origin, where the server
/// places it), when another terminal sizes it and it does not fill `area`
/// exactly; `None` otherwise.
pub(super) fn foreign_content(
    view_state: &AttachViewState,
    area: ExtensionRect,
) -> Option<ExtensionRect> {
    let ownership = view_state.viewport_ownership.as_ref()?;
    if !sized_elsewhere(ownership, area) {
        return None;
    }
    let (w, h) = session_content(ownership);
    Some(ExtensionRect::new(area.x, area.y, w, h))
}

#[cfg(test)]
mod tests {
    use super::*;
    use switchy_uuid::Uuid;

    fn ownership(cols: u16, rows: u16, caller_is_owner: bool) -> ViewportOwnership {
        ViewportOwnership {
            session_id: Uuid::nil(),
            policy: ViewportSizingPolicy::Latest,
            cols,
            rows,
            top_inset: 0,
            right_inset: 0,
            bottom_inset: 1,
            left_inset: 0,
            owner_client_id: Some(Uuid::from_u128(0xabcd_ef01_0000_0000_0000_0000_0000_0000)),
            owner_label: Some("phone".to_string()),
            caller_is_owner,
        }
    }

    /// A background answer applies to the session it asked about only; a failed one forgets
    /// the owner, as a direct refresh does.
    #[test]
    fn background_answers_apply_to_their_session_only() {
        let mut view = view(ownership(80, 24, true));
        refreshed(
            &mut view,
            (Uuid::from_u128(5), Ok(ownership(10, 10, false))),
        );
        assert_eq!(view.viewport_ownership.as_ref().map(|o| o.cols), Some(80));
        refreshed(&mut view, (Uuid::nil(), Ok(ownership(100, 30, false))));
        assert_eq!(view.viewport_ownership.as_ref().map(|o| o.cols), Some(100));
        refreshed(&mut view, (Uuid::nil(), Err("gone".into())));
        assert!(view.viewport_ownership.is_none());
        assert!(!view.viewport_ownership_unsupported);
    }

    fn view(ownership: ViewportOwnership) -> AttachViewState {
        let mut view = AttachViewState::new(bmux_client::AttachOpenInfo {
            context_id: None,
            session_id: Uuid::nil(),
            can_write: true,
        });
        view.viewport_ownership = Some(ownership);
        view
    }

    #[test]
    fn a_terminal_sized_elsewhere_says_by_whom() {
        let view = view(ownership(60, 30, false));
        // This terminal has a 20-column sidebar on the left.
        let area = ExtensionRect::new(20, 0, 100, 40);
        assert_eq!(
            hint(&view, area, Some("C-a =")).as_deref(),
            Some("sized by phone (60x29) | C-a = take")
        );
        // The session sits beside the sidebar, not under it.
        assert_eq!(
            foreign_content(&view, area),
            Some(ExtensionRect::new(20, 0, 60, 29))
        );
    }

    #[test]
    fn the_owner_or_a_matching_terminal_shows_nothing() {
        // The session's content (60x29: its owner has a status row) fits.
        let area = ExtensionRect::new(0, 1, 60, 29);
        assert!(hint(&view(ownership(60, 30, false)), area, None).is_none());
        let area = ExtensionRect::new(0, 0, 120, 40);
        assert!(hint(&view(ownership(60, 30, true)), area, None).is_none());
        assert!(foreign_content(&view(ownership(60, 30, true)), area).is_none());
    }

    #[test]
    fn combined_policies_name_no_client() {
        let mut owned = ownership(60, 30, false);
        owned.policy = ViewportSizingPolicy::Smallest;
        owned.owner_client_id = None;
        let area = ExtensionRect::new(0, 0, 120, 40);
        assert_eq!(
            hint(&view(owned), area, Some("C-a =")).as_deref(),
            Some("sized by the smallest client (60x29)")
        );
    }
}
